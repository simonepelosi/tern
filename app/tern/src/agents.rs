//! The window's snapshot of the ACP agents this machine can open chats with
//! (the palette's "New … block" rows, Settings › Agents), and the adapter
//! installs Settings starts.
//!
//! Detection waits for the login shell's `PATH` and may fetch the ACP
//! registry (the built-in adapters' versions), so it runs on a background
//! thread; its answers arrive over a channel, wake the window, and
//! [`Agents::poll`] takes them.

use std::{ffi::OsString, time::SystemTime};
#[cfg(unix)]
use std::{
	thread,
	time::{Duration, Instant},
};

use flume::{Receiver, Sender};
use stencil_acp::{
	Dirs,
	catalog::{self, Agent, Custom, Inputs},
	install::{self, Progress},
	registry::{self, STALE},
};
use stencil_thread::Wake;

use crate::settings::agents::AgentSettings;

/// How long detection waits for the login shell's `PATH` before it uses
/// the process's and the fallback's ([`with_fallback`]).
#[cfg(unix)]
const PATH_WAIT: Duration = Duration::from_secs(3);

/// How often detection looks for the login shell's `PATH` meanwhile.
#[cfg(unix)]
const PATH_POLL: Duration = Duration::from_millis(100);

/// What an agent block runs to chat with ACP agent `id` (the palette's
/// Agents rows, Settings › Agents › Default's choices).
pub fn acp_command(id: &str) -> String {
	stencil_i18n::tr!("cli.agents.tern_acp", id = stencil_i18n::Arg::display(&id))
}

/// An install or removal Settings started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
	/// The agent's id.
	pub id:    String,
	/// What it is doing now ("Installing @scope/name@1.2.3").
	pub step:  String,
	/// Why it failed; `None` while it runs.
	pub error: Option<String>,
}

impl Job {
	/// Whether it still runs.
	pub const fn running(&self) -> bool {
		self.error.is_none()
	}
}

/// What the background threads send.
enum Msg {
	/// A detection finished.
	Detected {
		/// The detection it answers ([`Agents::generation`]).
		generation: u64,
		/// Every agent found.
		agents:     Vec<Agent>,
		/// Whether omp is installed.
		omp:        bool,
		/// The search path used for this detection.
		path:       OsString,
	},
	/// A job started a step.
	Step {
		/// The agent's id.
		id:   String,
		/// The step.
		step: String,
	},
	/// A job ended.
	Done {
		/// The agent's id.
		id:    String,
		/// Why it failed.
		error: Option<String>,
	},
}

/// The agents found, kept current by background detection.
pub struct Agents {
	/// Where the background threads send.
	tx:         Sender<Msg>,
	/// What they sent.
	rx:         Receiver<Msg>,
	/// Wakes the window after a send; [`Wake::Noop`] until [`Self::start`].
	wake:       Wake,
	/// The settings the last detection ran with.
	settings:   AgentSettings,
	/// The latest detection started; older answers are dropped.
	generation: u64,
	/// The agents found.
	list:       Vec<Agent>,
	/// Whether omp is installed.
	omp:        bool,
	/// The detected path for installs. Refreshes check the login cache anew.
	path:       Option<OsString>,
	/// Installs and removals, running or failed.
	jobs:       Vec<Job>,
	/// Bumped whenever what the views show changes.
	rev:        u64,
}

impl Default for Agents {
	fn default() -> Self {
		let (tx, rx) = flume::unbounded();
		Self {
			tx,
			rx,
			wake: Wake::Noop,
			settings: AgentSettings::default(),
			generation: 0,
			list: Vec::new(),
			omp: false,
			path: None,
			jobs: Vec::new(),
			rev: 0,
		}
	}
}

impl Agents {
	/// Starts detecting under `settings`, waking the window with `wake`
	/// when the answer arrives.
	pub fn start(&mut self, wake: Wake, settings: &AgentSettings) {
		self.wake = wake;
		self.refresh(settings);
	}

	/// Detects again under `settings` (fetching the registry only when its
	/// cache is stale).
	pub fn refresh(&mut self, settings: &AgentSettings) {
		self.settings = settings.clone();
		let wake = self.wake.clone();
		self.generation += 1;
		let generation = self.generation;
		let wait_for_path = self.path.is_none();
		let custom: Vec<Custom> = settings.custom.iter().map(Custom::from).collect();
		let tx = self.tx.clone();
		let spawned =
			stencil_thread::Builder::new("acp-agents", stencil_thread::Qos::User).spawn(move || {
				let path = login_path(wait_for_path);
				let (agents, omp) = detect(&path, &custom);
				if tx
					.send(Msg::Detected { generation, agents, omp, path })
					.is_ok()
				{
					wake.wake();
				}
			});
		if let Err(error) = spawned {
			tracing::warn!(error = %error, "cannot start agent detection");
		}
	}

	/// Detects again when `settings` changed what detection reads (the
	/// custom agents).
	pub fn configure(&mut self, settings: &AgentSettings) {
		if self.settings.custom != settings.custom {
			self.refresh(settings);
		}
	}

	/// Takes what the background threads sent; whether anything shown
	/// changed.
	pub fn poll(&mut self) -> bool {
		let mut changed = false;
		let mut finished = false;
		while let Ok(msg) = self.rx.try_recv() {
			match msg {
				Msg::Detected { generation, agents, omp, path } => {
					if generation == self.generation {
						changed |= self.list != agents || self.omp != omp;
						self.list = agents;
						self.omp = omp;
						self.path = Some(path);
					} else {
						// A superseded detection also finished the initial wait,
						// but must not replace a newer list's install path.
						self.path.get_or_insert(path);
					}
				},
				Msg::Step { id, step } => {
					if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
						job.step = step;
						changed = true;
					}
				},
				Msg::Done { id, error } => {
					match error {
						Some(error) => {
							if let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) {
								job.error = Some(error);
							}
						},
						None => self.jobs.retain(|j| j.id != id),
					}
					changed = true;
					finished = true;
				},
			}
		}
		if finished {
			let settings = self.settings.clone();
			self.refresh(&settings);
		}
		if changed {
			self.rev += 1;
		}
		changed
	}

	/// The agents found: built-ins, then custom ones.
	pub fn list(&self) -> &[Agent] {
		&self.list
	}

	/// Whether omp is installed.
	pub const fn omp(&self) -> bool {
		self.omp
	}

	/// Bumped whenever what [`Self::list`] or [`Self::job`] answer changes.
	pub const fn rev(&self) -> u64 {
		self.rev
	}

	/// The install or removal of agent `id`, running or failed.
	pub fn job(&self, id: &str) -> Option<&Job> {
		self.jobs.iter().find(|j| j.id == id)
	}

	/// Installs (or updates) what agent `id` needs, on a thread.
	pub fn install(&mut self, id: &str) {
		let Some(agent) = self.list.iter().find(|a| a.id == id).cloned() else {
			return;
		};
		let path = self.path.clone().unwrap_or_default();
		self.spawn_job(
			id,
			stencil_i18n::tr!(
				"cli.agents.installing",
				value_1 = stencil_i18n::Arg::display(&agent.name),
			),
			move |dirs, progress| {
				install::ensure(&agent, dirs, &path, progress)
					.map(drop)
					.map_err(|e| e.to_string())
			},
		);
	}

	/// Removes what Tern installed for agent `id`, on a thread.
	pub fn remove(&mut self, id: &str) {
		let agent = id.to_owned();
		self.spawn_job(id, String::from("Removing…"), move |dirs, _| {
			install::remove(&agent, dirs).map_err(|e| e.to_string())
		});
	}

	/// Runs `work` for agent `id` on a thread as its [`Job`], unless one
	/// runs already.
	fn spawn_job(
		&mut self,
		id: &str,
		step: String,
		work: impl FnOnce(&Dirs, &mut dyn FnMut(Progress)) -> Result<(), String> + Send + 'static,
	) {
		if self.job(id).is_some_and(Job::running) {
			return;
		}
		let wake = self.wake.clone();
		self.jobs.retain(|j| j.id != id);
		self.jobs.push(Job { id: id.to_owned(), step, error: None });
		self.rev += 1;
		let tx = self.tx.clone();
		let id = id.to_owned();
		let spawned =
			stencil_thread::Builder::new("acp-install", stencil_thread::Qos::User).spawn(move || {
				let error = match crate::acp::dirs() {
					Some(dirs) => {
						let mut progress = |p: Progress| {
							if let Progress::Step(step) = p
								&& tx.send(Msg::Step { id: id.clone(), step }).is_ok()
							{
								wake.wake();
							}
						};
						work(&dirs, &mut progress).err()
					},
					None => {
						Some(stencil_i18n::tr!("cli.agents.no_state_directory_for_agents").into_owned())
					},
				};
				if tx.send(Msg::Done { id, error }).is_ok() {
					wake.wake();
				}
			});
		if let Err(error) = spawned {
			tracing::warn!(error = %error, "cannot start agent install");
		}
	}
}

/// Wait up to [`PATH_WAIT`] until a detection has finished. Later
/// refreshes check the login cache without waiting for its retry.
#[cfg(unix)]
fn login_path(wait_for_path: bool) -> OsString {
	let deadline = Instant::now() + PATH_WAIT;
	loop {
		if let Some(path) = stencil_login::env::shell_path() {
			return path.into();
		}
		if !wait_for_path || Instant::now() >= deadline {
			return with_fallback(std::env::var_os("PATH").unwrap_or_default());
		}
		thread::sleep(PATH_POLL);
	}
}

/// `process` followed by the directories of the `PATH` a program gets until
/// the login shell answers (the Nix profiles on Linux) that it lacks: a Tern
/// started from a desktop launcher may have neither.
#[cfg(unix)]
fn with_fallback(process: OsString) -> OsString {
	let fallback = stencil_login::env::fallback_path();
	tracing::debug!(fallback, "no login shell PATH for agents; the process's and the fallback");
	let mut dirs: Vec<_> = std::env::split_paths(&process).collect();
	for dir in std::env::split_paths(fallback) {
		if !dirs.contains(&dir) {
			dirs.push(dir);
		}
	}
	std::env::join_paths(dirs).unwrap_or(process)
}

/// There is no login shell to fall back from.
#[cfg(not(unix))]
fn login_path(_wait_for_path: bool) -> OsString {
	std::env::var_os("PATH").unwrap_or_default()
}

/// Every agent under `path` (loading the cached registry, fetched again
/// when stale), and whether omp is installed.
fn detect(path: &OsString, custom: &[Custom]) -> (Vec<Agent>, bool) {
	let omp = crate::omp::command().is_some();
	let Some(dirs) = crate::acp::dirs() else {
		return (Vec::new(), omp);
	};
	let mut cached = registry::load(&dirs);
	let stale = cached.as_ref().is_none_or(|(_, at)| {
		SystemTime::now()
			.duration_since(*at)
			.is_ok_and(|age| age >= STALE)
	});
	if stale {
		match registry::fetch(&dirs, &format!("Tern/{}", crate::VERSION)) {
			Ok(fresh) => cached = Some((fresh, SystemTime::now())),
			Err(error) => tracing::warn!(error = %error, "cannot fetch the ACP registry"),
		}
	}
	let agents = catalog::detect(&Inputs {
		path,
		dirs: &dirs,
		registry: cached.as_ref().map(|(r, _)| r),
		custom,
	});
	(agents, omp)
}

#[cfg(all(test, unix))]
#[test]
fn refresh_uses_a_late_login_path() {
	use std::{
		fs,
		os::unix::fs::{PermissionsExt as _, symlink},
		path::PathBuf,
		process::Command,
	};

	// The login environment is shared for the lifetime of a process.
	const CHILD: &str = "TERN_TEST_AGENT_HOME";
	let Some(root) = std::env::var_os(CHILD) else {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let shell = root.join("shell");
		fs::write(
			&shell,
			r#"#!/bin/sh
while [ ! -f "${0%/*}/ready" ]; do /bin/sleep 0.05; done
export PATH="${0%/*}:/bin:/usr/bin"
exec /bin/sh -c "$4"
"#,
		)
		.unwrap();
		fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
		symlink("/bin/sh", root.join("copilot")).unwrap();
		let status = Command::new(std::env::current_exe().unwrap())
			.args(["--exact", "agents::refresh_uses_a_late_login_path"])
			.env_clear()
			.env(CHILD, root)
			.env("HOME", root)
			.env("SHELL", shell)
			.env("PATH", "/bin:/usr/bin")
			.status()
			.unwrap();
		assert!(status.success() && root.join("ready").exists());
		return;
	};
	let root = PathBuf::from(root);
	let cache = crate::acp::dirs().unwrap().cache;
	fs::create_dir_all(&cache).unwrap();
	fs::write(cache.join("registry.json"), r#"{"agents":[]}"#).unwrap();
	let copilot = root.join("copilot");
	let found = |agents: &Agents| {
		agents
			.list()
			.iter()
			.any(|a| a.cli_path.as_ref() == Some(&copilot))
	};
	let mut agents = Agents::default();
	let (tx, rx) = flume::unbounded();
	let settings = AgentSettings::default();
	agents.start(Wake::Channel(tx), &settings);
	rx.recv_timeout(Duration::from_secs(15))
		.expect("initial detection");
	agents.poll();
	assert!(!found(&agents));

	// A new window opens while the login retry is still blocked. Refresh
	// before its first detection finishes: both reads should wait for it.
	let mut opening = Agents::default();
	let (wake, detected) = flume::unbounded();
	opening.start(Wake::Channel(wake), &settings);
	opening.refresh(&settings);
	let early = detected.recv_timeout(Duration::from_secs(1)).is_ok();
	fs::write(root.join("ready"), "").unwrap();
	for _ in usize::from(early)..2 {
		detected
			.recv_timeout(Duration::from_secs(15))
			.expect("opening detection");
	}
	opening.poll();
	assert!(found(&opening), "an overlapping refresh lost Copilot from the login PATH");
	let deadline = Instant::now() + Duration::from_secs(15);
	while stencil_login::env::shell_path().is_none() {
		assert!(Instant::now() < deadline, "login shell retry");
		thread::sleep(PATH_POLL);
	}
	agents.refresh(&settings);
	rx.recv_timeout(Duration::from_secs(15))
		.expect("refreshed detection");
	agents.poll();
	assert!(found(&agents), "Copilot is available on the login shell's PATH");
}

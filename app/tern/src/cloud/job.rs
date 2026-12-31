//! Sends a tab to an E2B sandbox on a background thread.
//!
//! The job ends the tab's omp panes first (asking when one is mid-turn) so
//! their conversations are final, packs every checkout and conversation,
//! starts and boots a machine from the focused project's ready environment
//! (or the base template), uploads snapshot-thin bundles where possible,
//! and runs `tern cloud apply`
//! there, then reads where everything landed ([`Landed`]) and marks the
//! local conversations moved. The job owns the sandbox until
//! [`Event::Ready`]. Every failure or cancellation before handoff
//! permanently discards it; the window resumes the omp panes it ended
//! ([`Event::End`]). Waiting and uploading observe cancellation and extend
//! the sandbox's timeout every minute.
//!
//! In [`Mode::Discover`] the job sends a discovery ([`super::discover`]):
//! the checkout's default branch tip alone, no conversations, the model
//! sign-ins and the rendered prompt, to a machine from the base template,
//! never an environment snapshot; the local tab stays.

use std::{
	env,
	ffi::OsStr,
	fs,
	io::{self, BufRead as _, BufReader, Read},
	path::{Path, PathBuf},
	process::Stdio,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use stencil_term::CaptureFormat;
use stencil_thread::Wake;

use super::{
	JOB_DIR, MACHINE_TERN, MANIFEST, NEEDS_HISTORY, SENT, SIGN_INS, TOKEN, WORK_WINDOW,
	archive_name, bundle_name,
	capture::Capture,
	discover::{self, Discovered},
	environment::{Definition, EnvironmentFile, ProjectKey},
	environments::{Env, Environments},
	github,
	machines::{Machine, Sent, SentCheckout, SentPane, SentTab},
	manifest::{Conversation, Discover, EnvPlan, Landed, Manifest, Pane},
	provider::Provider,
	tab::{self, Plan},
};
use crate::{
	daemon::{
		client::{Client, EventFeed, Update, Welcome},
		remote::{
			self, ConnectError, HostSpec, Options,
			boot::{Boot, Build, Builds, Keepalive, Mode as BootMode, Seed},
		},
		wire::{self, Events, PaneInfo, Spawn},
	},
	device,
	session::{
		Launch,
		hosts::{self, StartTab},
		shell_events,
	},
	update,
};

/// Development override for the x86-64 Linux distribution URL.
pub const BUILD_URL_X86_64_ENV: &str = "TERN_CLOUD_BUILD_URL_X86_64";
/// SHA-256 checksum accompanying [`BUILD_URL_X86_64_ENV`].
pub const BUILD_SHA256_X86_64_ENV: &str = "TERN_CLOUD_BUILD_SHA256_X86_64";
/// Development override for the ARM64 Linux distribution URL.
pub const BUILD_URL_ARM64_ENV: &str = "TERN_CLOUD_BUILD_URL_ARM64";
/// SHA-256 checksum accompanying [`BUILD_URL_ARM64_ENV`].
pub const BUILD_SHA256_ARM64_ENV: &str = "TERN_CLOUD_BUILD_SHA256_ARM64";

const EXTEND_EVERY: Duration = Duration::from_secs(60);
const BOOT_FILE: &str = "/home/user/.config/tern/boot.json";
const HOST_KEY_FILE: &str = "/home/user/.config/tern/host-key.json";
/// [`SENT`] in the machine user's home.
const SENT_FILE: &str = "/home/user/.config/tern/sent.json";

/// An omp pane that wrote output this recently is mid-turn.
const OMP_QUIET_MS: u64 = 2_000;

/// How long ended omp panes get to exit.
const END_LIMIT: Duration = Duration::from_secs(20);

/// How often a waiting job looks at the cancel flag.
const TICK: Duration = Duration::from_secs(1);

/// How often a starting machine is asked for its state.
const START_POLL: Duration = if cfg!(test) {
	Duration::from_millis(50)
} else {
	Duration::from_secs(2)
};

/// How long a machine gets to start.
const START_LIMIT: Duration = Duration::from_mins(10);

/// How long one connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a fresh machine may stay unreachable while its relay link comes up.
const CONNECT_LIMIT: Duration = Duration::from_secs(90);

/// The apply pane's columns.
const APPLY_COLS: u16 = 120;

/// The apply pane's rows.
const APPLY_ROWS: u16 = 40;

/// How many lines of a failed apply's output the warning keeps.
const WARNING_LINES: usize = 20;

/// What to send and which provider should run it.
#[derive(Clone)]
pub struct Order {
	/// The tab: its checkouts, panes and splits.
	pub plan:     Plan,
	/// The sandbox provider and template (sized for the tab).
	pub provider: Provider,
	/// The size the user picked for this send (the tab menu's size
	/// tiles), which the provider's template already carries; `None`: the
	/// size followed the tab's limits or the Machine size setting.
	pub picked:   Option<crate::settings::cloud::MachineSize>,
	/// Globs of ignored files that travel too.
	pub include:  Vec<String>,
	/// Whether the GitHub token goes along.
	pub github:   bool,
	/// Whether the model sign-ins (`omp auth export`) go along with the
	/// conversations.
	pub sign_ins: bool,
	/// The git executable the capture runs.
	pub git:      stencil_git::GitConfig,
	/// This machine's session daemon, which runs the tab's panes.
	pub local:    Client,
	/// What the machine is for.
	pub mode:     Mode,
}

/// What a job sends a machine for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
	/// The tab moves there: its checkouts as they are, its omp
	/// conversations, on its project's environment.
	Send,
	/// omp drafts the focused checkout's environment there
	/// ([`super::discover`]); the tab stays here.
	Discover {
		/// The saved environment's build failed: the prompt carries its
		/// definition and log and asks to fix `setup`.
		fix: bool,
	},
}

impl Mode {
	/// Whether the tab's omp panes end here and their conversations travel
	/// (a discovery carries none).
	pub const fn conversations(self) -> bool {
		matches!(self, Self::Send)
	}

	/// Whether the model sign-ins travel: always for a discovery, whose omp
	/// needs them, else as the setting `setting` says.
	pub const fn sign_ins(self, setting: bool) -> bool {
		setting || matches!(self, Self::Discover { .. })
	}

	/// Whether the projects' environments apply (a ready snapshot starts
	/// the machine, their scripts run there): never for a discovery, which
	/// starts from the base template to draft one.
	pub const fn environments(self) -> bool {
		matches!(self, Self::Send)
	}
}

/// Where a job stands, as the window shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
	/// Capturing the checkouts and conversations.
	Packing,
	/// Waiting for the tab's omp panes to finish their turns.
	Waiting,
	/// Creating the provider sandbox.
	Starting,
	/// Provisioning the sandbox's Tern daemon.
	Booting,
	/// Connecting to the machine's session daemon.
	Connecting,
	/// Sending the bundle: bytes so far of the bundle's size.
	Uploading {
		/// Bytes sent.
		sent:  u64,
		/// The bundle's size.
		total: u64,
	},
	/// `tern cloud apply` runs; its last output line.
	SettingUp(String),
}

/// A machine ready for the window to attach.
#[derive(Clone, Debug)]
pub struct Ready {
	/// The machine, running with its endpoint id.
	pub machine:     Machine,
	/// The host to add: the endpoint id as a [`HostSpec`] string.
	pub address:     String,
	/// The first checkout's directory on the machine.
	pub cwd:         String,
	/// The tab the machine's first session opens with.
	pub tab:         StartTab,
	/// Optional nonfatal handoff warning.
	pub warning:     Option<String>,
	/// Whether a GitHub token went along.
	pub github_sent: bool,
	/// The focused checkout here when a Send found no environment for its
	/// project (the window offers to set one up).
	pub missing:     Option<PathBuf>,
	/// A discovery's machine, whose draft the window reads.
	pub discovered:  Option<Discovered>,
	/// Primary environment and source root, for background refresh after
	/// adoption.
	pub environment: Option<(Env, PathBuf)>,
}

impl Ready {
	/// Refreshes an old self-hosted snapshot after the window has adopted the
	/// send.
	pub fn refresh_environment(&self, provider: Provider) {
		let Some((environment, root)) = self.environment.clone() else {
			return;
		};
		if !matches!(provider.id, super::machines::ProviderId::SelfHosted { .. }) {
			return;
		}
		let refresh =
			stencil_thread::Builder::new("tern-cloud-refresh", stencil_thread::Qos::Background).spawn(
				move || {
					let result = Environments::new(&provider).and_then(|environments| {
						if environments.stale(&environment, jiff::Timestamp::now()) {
							environments.rebuild(&environment.project, &root)?;
						}
						Ok(())
					});
					if let Err(error) = result {
						tracing::warn!(%error, "cannot refresh the cloud environment");
					}
				},
			);
		if let Err(error) = refresh {
			tracing::warn!(%error, "cannot start the cloud environment refresh");
		}
	}
}

/// The focused checkout, falling back to the first when focus is outside git.
fn primary_root(plan: &Plan) -> usize {
	plan
		.panes
		.get(plan.focus)
		.and_then(|pane| pane.root)
		.unwrap_or(0)
}

/// Snapshot selection is independent of the latest build's progress: an older
/// ready snapshot remains usable during a rebuild or after a failed rebuild.
/// A ready snapshot of another size than the one `picked` wins: its
/// warning names the picked size.
fn template_choice(
	base: &str,
	environment: Option<&Env>,
	limits: crate::limits::Limits,
	picked: Option<crate::settings::cloud::MachineSize>,
) -> (String, Option<String>) {
	let Some(environment) = environment.filter(|env| env.template.is_some()) else {
		return (base.to_owned(), None);
	};
	let size = environment.definition.size;
	let needed = tab::size_for(limits, size);
	let too_small = needed.vcpus() > size.vcpus()
		|| needed.memory_mib() > size.memory_mib()
		|| limits.cpus.is_some_and(|cpus| cpus.get() > size.vcpus())
		|| limits
			.memory_mib
			.is_some_and(|memory| memory.get() > size.memory_mib());
	let overridden = picked.filter(|picked| picked.wire() != size.wire());
	let warning = match overridden {
		Some(picked) => Some(format!(
			"This machine is {}, not the {} you picked — this project's environment snapshot sets \
			 its size in Cloud environment…",
			size.wire(),
			picked.wire()
		)),
		None => too_small.then(|| {
			format!(
				"This machine has {}; the tab asks for more — raise the environment's size in Cloud \
				 environment…",
				size.wire()
			)
		}),
	};
	(environment.template.clone().expect("ready environment"), warning)
}

/// Exclude the snapshot commit only when git can resolve it in the local repo.
fn thin_commit(environment: Option<&Env>, exists: bool) -> Option<&str> {
	environment
		.filter(|env| env.template.is_some() && exists)?
		.commit
		.as_deref()
}

/// An envd file is authoritative only for the environment build we selected.
fn snapshot_destination<'a>(environment: &Env, installed: &'a EnvironmentFile) -> Option<&'a str> {
	(environment.commit.as_deref() == Some(installed.commit.as_str())
		&& installed.project == environment.project
		&& (installed.dir.starts_with("~/") || installed.dir.starts_with('/'))
		&& installed
			.dir
			.strip_prefix("~/")
			.unwrap_or_else(|| installed.dir.trim_start_matches('/'))
			.split('/')
			.all(|part| !part.is_empty() && part != "." && part != ".." && !part.contains('\0')))
	.then_some(installed.dir.as_str())
}

/// Moves the primary root and all its panes under the snapshot's directory.
fn override_destination(plan: &mut Plan, primary: usize, dir: &str) {
	let dir = dir
		.strip_prefix("/home/user/")
		.map_or_else(|| dir.to_owned(), |relative| format!("~/{relative}"));
	plan.roots[primary].dir.clone_from(&dir);
	for pane in &mut plan.panes {
		if pane.root == Some(primary) {
			let relative = pane
				.cwd
				.strip_prefix(&plan.roots[primary].path)
				.unwrap_or_else(|_| Path::new(""));
			pane.dir = if relative.is_empty() {
				dir.clone()
			} else {
				format!("{}/{}", dir.trim_end_matches('/'), relative.display())
			};
		}
	}
}

/// An omp pane the job ended so its conversation is final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
	/// The pane (the window's id).
	pub pane: u64,
	/// Its session file here.
	pub file: String,
}

/// What the window answers [`Event::Busy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
	/// End the omp panes now, mid-turn.
	SendNow,
	/// Wait until none is mid-turn, then send.
	Wait,
}

/// What the job reports.
#[derive(Clone, Debug)]
pub enum Event {
	/// Progress.
	Step(Step),
	/// This many of the tab's omp panes are mid-turn: the window asks
	/// whether to send now or wait, and tells [`Job::answer`].
	Busy(usize),
	/// The window ends these omp panes (a shell takes each one's place);
	/// once their programs exit, their conversations are final. A send that
	/// stops short of [`Event::Ready`] resumes them there.
	End(Vec<Ended>),
	/// Done: the machine is the window's.
	Ready(Box<Ready>),
	/// Stopped with this message; a machine it created is released.
	Failed(String),
	/// Stopped on [`Job::cancel`]; a machine it created is released.
	Canceled,
}

/// A send under way: a thread reporting [`Event`]s and waking the
/// window. Dropping it cancels.
#[derive(Debug)]
pub struct Job {
	/// The project's name on the machine.
	name:    String,
	/// Set to stop.
	cancel:  Arc<AtomicBool>,
	/// What the thread reports.
	events:  Receiver<Event>,
	/// The window's answers to [`Event::Busy`].
	answers: Sender<Answer>,
}

impl Job {
	/// Starts `order`'s send: `wake` wakes the window at every event.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(order: Order, wake: Wake) -> io::Result<Self> {
		let name = order.plan.name();
		let cancel = Arc::new(AtomicBool::new(false));
		let (tx, events) = flume::unbounded();
		let (answers, answered) = flume::unbounded();
		let (flag, project) = (Arc::clone(&cancel), name.clone());
		stencil_thread::Builder::new("tern-cloud-send", stencil_thread::Qos::User)
			.spawn(move || run(order, &project, &flag, &tx, &answered, &wake))?;
		Ok(Self { name, cancel, events, answers })
	}

	/// Answers [`Event::Busy`].
	pub fn answer(&self, answer: Answer) {
		let _ = self.answers.send(answer);
	}

	/// The project's name on the machine (`~/<name>`, the session's name).
	pub fn name(&self) -> &str {
		&self.name
	}

	/// Stops the job at its next look (within a second); a machine it
	/// created is released, and [`Event::Canceled`] follows.
	pub fn cancel(&self) {
		self.cancel.store(true, Ordering::Relaxed);
	}

	/// The events reported since the last poll.
	pub fn poll(&self) -> Vec<Event> {
		let mut events = Vec::new();
		while let Ok(event) = self.events.try_recv() {
			events.push(event);
		}
		events
	}
}

impl Drop for Job {
	fn drop(&mut self) {
		self.cancel();
	}
}

/// Why the job stopped short of `Ready`.
#[derive(Debug, thiserror::Error)]
enum Halt {
	/// The cancel flag was set.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_job.send_canceled"))]
	Canceled,
	/// A step failed with this message.
	#[error("{0}")]
	Failed(String),
}

impl From<String> for Halt {
	fn from(why: String) -> Self {
		Self::Failed(why)
	}
}

impl From<stencil_e2b::Error> for Halt {
	fn from(error: stencil_e2b::Error) -> Self {
		Self::Failed(error.to_string())
	}
}

/// Cancellation and timeout extension for a sandbox owned by the job.
struct Watch<'a> {
	/// The provider.
	provider: &'a Provider,
	/// Set by [`Job::cancel`].
	cancel:   &'a AtomicBool,
	/// The machine created so far.
	machine:  Option<String>,
	/// When the sandbox timeout was last extended (or created).
	beat:     Instant,
}

impl Watch<'_> {
	/// The sandbox `id` exists from now on: extend it, discard it on a
	/// halt.
	fn created(&mut self, id: &str) {
		self.machine = Some(id.to_owned());
		self.beat = Instant::now();
	}

	/// Whether [`Job::cancel`] was called.
	fn canceled(&self) -> bool {
		self.cancel.load(Ordering::Relaxed)
	}

	/// Stops on cancellation or a failed timeout extension.
	fn check(&mut self) -> Result<(), Halt> {
		if self.canceled() {
			return Err(Halt::Canceled);
		}
		if let Some(id) = &self.machine
			&& self.beat.elapsed() >= EXTEND_EVERY
		{
			self
				.provider
				.client
				.set_timeout(id, u64::from(self.provider.pause_after_min) * 60)?;
			self.beat = Instant::now();
		}
		Ok(())
	}

	/// Waits `time`, looking every [`TICK`] ([`Watch::check`]).
	fn wait(&mut self, time: Duration) -> Result<(), Halt> {
		let until = Instant::now() + time;
		loop {
			self.check()?;
			let left = until.saturating_duration_since(Instant::now());
			if left.is_zero() {
				return Ok(());
			}
			thread::sleep(left.min(TICK));
		}
	}
}

/// A source whose every read looks at the watch first, so a long upload
/// stops when the job is canceled (as an upload error).
struct Watched<'a, 'w, R> {
	/// The bytes.
	inner: R,
	/// What stops the upload.
	watch: &'a mut Watch<'w>,
}

impl<R: Read> Read for Watched<'_, '_, R> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		// Not `Interrupted`: the client's chunk filler retries that kind.
		self.watch.check().map_err(|_| {
			io::Error::other(stencil_i18n::tr!("daemon.cloud_job.send_stopped",).into_owned())
		})?;
		self.inner.read(buf)
	}
}

/// The job thread: sends the tab and reports how it ended, discarding the
/// machine it created when it did not end in `Ready`.
fn run(
	order: Order,
	name: &str,
	cancel: &AtomicBool,
	events: &Sender<Event>,
	answers: &Receiver<Answer>,
	wake: &Wake,
) {
	let _span = tracing::info_span!("cloud_send", name).entered();
	let mut last = None;
	let mut emit = |event: Event| {
		if let Event::Step(step) = &event {
			if last.as_ref() == Some(step) {
				return;
			}
			last = Some(step.clone());
		}
		if events.send(event).is_ok() {
			wake.wake();
		}
	};
	let provider = order.provider.clone();
	let mut watch = Watch { provider: &provider, cancel, machine: None, beat: Instant::now() };
	match send_tab(order, name, &mut watch, &mut emit, answers) {
		Ok(ready) => {
			tracing::info!(sandbox = %ready.machine.sandbox, cwd = %ready.cwd, "sent to cloud");
			emit(Event::Ready(Box::new(ready)));
		},
		Err(halt) => emit(failed(&watch, halt)),
	}
}

/// Discards any created sandbox without replacing the original failure.
fn failed(watch: &Watch<'_>, halt: Halt) -> Event {
	if let Some(id) = &watch.machine
		&& let Err(error) = watch.provider.client.kill(id)
	{
		tracing::warn!(sandbox = %id, error = %error, "cannot discard the cloud sandbox");
	}
	match halt {
		Halt::Canceled => {
			tracing::info!("cloud send canceled");
			Event::Canceled
		},
		Halt::Failed(why) => {
			tracing::warn!(error = %why, "cloud send failed");
			Event::Failed(why)
		},
	}
}

/// The send, step by step; what the window attaches to.
fn send_tab(
	mut order: Order,
	name: &str,
	watch: &mut Watch<'_>,
	emit: &mut impl FnMut(Event),
	answers: &Receiver<Answer>,
) -> Result<Ready, Halt> {
	watch.check()?;
	// The machine would be reached through the relay alone: none is made
	// while the setting is off.
	remote::cloud_gate()?;
	let builds = builds()?;
	watch.check()?;
	let primary = primary_root(&order.plan);
	let mut found = Vec::with_capacity(order.plan.roots.len());
	if order.mode.environments() {
		let environments = Environments::new(&order.provider).map_err(|e| e.to_string())?;
		for root in &order.plan.roots {
			let environment = match ProjectKey::of(&root.path) {
				Ok(project) => environments.lookup(&project).map_err(|e| e.to_string())?,
				Err(error) => {
					tracing::warn!(%error, root = %root.path.display(), "checkout has no cloud project identity");
					None
				},
			};
			found.push(environment);
			watch.check()?;
		}
	} else {
		found.resize(order.plan.roots.len(), None);
	}
	let discovery = match order.mode {
		Mode::Send => None,
		Mode::Discover { fix } => {
			let root = &order.plan.roots[primary];
			let project = ProjectKey::of(&root.path).map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.checkout_has_no_project_identity",
					error = stencil_i18n::Arg::display(&error),
				)
			})?;
			let fix = if fix {
				Some(failed_build(&order.provider, &project)?)
			} else {
				None
			};
			watch.check()?;
			let fix = fix
				.as_ref()
				.map(|(definition, log)| (definition, log.as_str()));
			Some(discover::prepare(&root.path, &root.dir, project, fix, &order.git)?)
		},
	};
	let primary_environment = found[primary].as_ref();
	let (template, size_warning) = template_choice(
		&order.provider.template,
		primary_environment,
		order.plan.limits,
		order.picked,
	);
	if primary_environment.is_none_or(|env| env.template.is_none()) {
		order.provider.check().map_err(|error| error.to_string())?;
	}
	let plan = &order.plan;
	// 1. Packing: the omp panes end so their conversations are final, then
	// the checkouts as git objects, the conversations, the token and this
	// device's key.
	emit(Event::Step(Step::Packing));
	let ended = if order.mode.conversations() {
		end_conversations(&order.local, plan, watch, emit, answers)?
	} else {
		Vec::new()
	};
	let mut captures = Vec::with_capacity(plan.roots.len());
	for (index, root) in plan.roots.iter().enumerate() {
		let mut capture = match &discovery {
			Some(prepared) => {
				Capture::tip(&root.path, &prepared.branch, &prepared.commit, order.git.clone())?
			},
			None => Capture::new(&root.path, &order.include, order.git.clone())?,
		};
		capture.checkout.dir.clone_from(&root.dir);
		capture.checkout.bundle = bundle_name(index);
		capture.checkout.environment = found[index].as_ref().map(|env| EnvPlan {
			project:    env.project.clone(),
			version:    env.version,
			definition: env.definition.clone(),
			prepared:   false,
		});
		let commit = (index == primary)
			.then_some(primary_environment)
			.flatten()
			.and_then(|env| env.commit.as_deref());
		let exists = commit.is_some_and(|commit| {
			stencil_git::Repo::open(&root.path, order.git.clone()).is_ok_and(|repo| {
				repo
					.git(&["cat-file", "-e", &format!("{commit}^{{commit}}")])
					.is_ok()
			})
		});
		let against =
			thin_commit((index == primary).then_some(primary_environment).flatten(), exists);
		let bundle = match against {
			Some(commit) => capture.bundle_against(commit)?,
			None => capture.bundle(false)?,
		};
		captures.push((capture, bundle));
		watch.check()?;
	}
	let packed = pack(&ended, plan, order.mode.sign_ins(order.sign_ins), discovery.is_some())?;
	watch.check()?;
	let token = if order.github { github::token() } else { None };
	let mut manifest = Manifest {
		checkouts: captures.iter().map(|(c, _)| c.checkout.clone()).collect(),
		primary,
		github: token.is_some(),
		panes: plan
			.panes
			.iter()
			.enumerate()
			.map(|(n, pane)| Pane { key: n.to_string(), dir: pane.dir.clone() })
			.collect(),
		conversations: packed
			.archives
			.iter()
			.map(|a| a.conversation.clone())
			.collect(),
		sign_ins: packed.sign_ins.is_some(),
		discover: discovery
			.as_ref()
			.zip(packed.omp_version.as_ref())
			.map(|(prepared, version)| Discover {
				prompt:      prepared.prompt.clone(),
				omp_version: version.clone(),
			}),
	};
	let key =
		device::key(&stencil_secrets::secrets()).map_err(|error| device::unavailable(&error))?;
	let key_line = device::public_line(&key);
	watch.check()?;

	// 2–3. Create and boot the sandbox, then await its daemon's identity.
	let boot_seed = seed()?;
	let idempotency = idempotency_key()?;
	let (mut spec, mut sandbox_ref) = provision(
		&template,
		name,
		&crate::daemon::identity::hostname(),
		&key_line,
		builds,
		boot_seed,
		&idempotency,
		watch,
		emit,
	)?;

	if let Some(environment) = primary_environment.filter(|env| env.template.is_some()) {
		let installed = watch
			.provider
			.client
			.read_file(&sandbox_ref, "/home/user/.config/tern/environment.json")?
			.and_then(|bytes| serde_json::from_slice::<EnvironmentFile>(&bytes).ok());
		if let Some(dir) = installed
			.as_ref()
			.and_then(|file| snapshot_destination(environment, file))
		{
			override_destination(&mut order.plan, primary, dir);
			captures[primary]
				.0
				.checkout
				.dir
				.clone_from(&order.plan.roots[primary].dir);
			captures[primary]
				.0
				.checkout
				.environment
				.as_mut()
				.expect("primary environment")
				.prepared = true;
		} else {
			// A mismatched image cannot supply bundle prerequisites or a prepared
			// repo. Use a clean base machine rather than overwriting an unknown
			// repo.
			watch.provider.client.kill(&sandbox_ref.id)?;
			watch.machine = None;
			order.provider.check().map_err(|error| error.to_string())?;
			(spec, sandbox_ref) = provision(
				&order.provider.template,
				name,
				&crate::daemon::identity::hostname(),
				&key_line,
				self::builds()?,
				seed()?,
				&idempotency_key()?,
				watch,
				emit,
			)?;
			let (capture, bundle) = &mut captures[primary];
			*bundle = capture.bundle(false)?;
		}
	}
	let plan = &order.plan;
	manifest.checkouts = captures
		.iter()
		.map(|(capture, _)| capture.checkout.clone())
		.collect();
	for (pane, planned) in manifest.panes.iter_mut().zip(&plan.panes) {
		pane.dir.clone_from(&planned.dir);
	}

	// 4. Connecting: to its session daemon, by endpoint id.
	emit(Event::Step(Step::Connecting));
	let (client, welcome) = connect(&spec, watch)?;
	if welcome.version < wire::PUT {
		return Err(Halt::Failed(stencil_i18n::tr!(
			"daemon.cloud_job.machine_runs_protocol_send_needs_later",
			version = stencil_i18n::Arg::display(&welcome.version),
			value_2 = stencil_i18n::Arg::display(&wire::PUT),
		)));
	}

	// 5. Uploading: the job directory.
	let sandbox = watch
		.machine
		.as_ref()
		.expect("provision created a sandbox")
		.clone();
	let job = format!("{JOB_DIR}/{sandbox}");
	let files = |captures: &[(Capture, PathBuf)]| -> Vec<(String, PathBuf)> {
		let bundles = captures
			.iter()
			.map(|(c, path)| (c.checkout.bundle.clone(), path.clone()));
		let archives = packed
			.archives
			.iter()
			.map(|a| (a.conversation.archive.clone(), a.path.clone()));
		bundles.chain(archives).collect()
	};
	let secrets = Secrets { token: token.as_deref(), sign_ins: packed.sign_ins.as_deref() };
	upload_job(&client, &job, &secrets, &files(&captures), &manifest, watch, emit)?;

	// 6. Setting up: `tern cloud apply` in a hidden pane, once more with
	// the full history when a thin bundle could not be applied.
	emit(Event::Step(Step::SettingUp(String::new())));
	let feed = client.subscribe(Events::PANE_EXITED);
	let mut attempt = 0;
	loop {
		let pane = welcome.ids + attempt;
		client.start(Spawn {
			pane,
			cwd: String::from("~"),
			program: String::from(MACHINE_TERN),
			args: vec![String::from("cloud"), String::from("apply"), job.clone()],
			cols: APPLY_COLS,
			rows: APPLY_ROWS,
			theme: None,
			keep_open: true,
			prompt: None,
			plugin: None,
			limits: None,
			reopens: None,
			folder_of: None,
		});
		let status = applied(&client, &feed, pane, watch, emit)?;
		if attempt == 0 && status == i32::from(NEEDS_HISTORY) {
			client.kill(pane);
			tracing::info!("thin bundle not applicable; sending the full history");
			for (capture, bundle) in &mut captures {
				if !capture.checkout.full {
					*bundle = capture.bundle(true)?;
				}
			}
			manifest.checkouts = captures.iter().map(|(c, _)| c.checkout.clone()).collect();
			upload_job(&client, &job, &secrets, &files(&captures), &manifest, watch, emit)?;
			attempt = 1;
			continue;
		}
		if status != 0 {
			let what = stencil_term::Capture { scrollback: true, surfaces: false };
			let output = client
				.capture(pane, CaptureFormat::Text, what)
				.unwrap_or_default();
			let lines = tail(&output, WARNING_LINES);
			let warning = if lines.is_empty() {
				format!("tern cloud apply exited with status {status}")
			} else {
				lines
			};
			client.kill(pane);
			client.detach();
			return Err(Halt::Failed(warning));
		}
		client.kill(pane);
		break;
	}
	client.detach();
	watch.check()?;

	// 7. Adopting: where everything landed; the local conversations moved.
	let landed: Landed = watch
		.provider
		.client
		.read_file(&sandbox_ref, SENT_FILE)?
		.ok_or_else(|| {
			stencil_i18n::tr!("daemon.cloud_job.machine_said_nothing_about_where_tab",).into_owned()
		})
		.and_then(|bytes| {
			serde_json::from_slice(&bytes).map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.machine_s_unusable",
					SENT = stencil_i18n::Arg::display(&SENT),
					error = stencil_i18n::Arg::display(&error),
				)
			})
		})?;
	watch.check()?;
	let mut warnings = landed.warnings.clone();
	if captures[primary]
		.0
		.checkout
		.environment
		.as_ref()
		.is_some_and(|env| env.prepared)
	{
		warnings.extend(size_warning);
	}
	let label = format!("{name} (cloud)");
	for end in &ended {
		let args = [
			OsStr::new("session"),
			OsStr::new("moved"),
			OsStr::new(&end.file),
			OsStr::new("--to"),
			OsStr::new(&label),
		];
		let moved = omp(&args, "session moved");
		if let Err(why) = moved {
			tracing::warn!(file = %end.file, error = %why, "cannot mark the conversation moved");
			warnings.push(format!("The local copy of {} isn't marked moved: {why}", end.file));
		}
	}
	let machine = Machine {
		provider: order.provider.id.clone(),
		sandbox,
		host: spec.to_string(),
		name: name.to_owned(),
		checkouts: plan
			.roots
			.iter()
			.zip(&captures)
			.map(|(root, (capture, _))| SentCheckout {
				root: root.path.clone(),
				dir:  root.dir.clone(),
				sent: Sent {
					branch:   capture.checkout.branch.clone(),
					head:     capture.checkout.head.clone().unwrap_or_default(),
					index:    capture.checkout.index.clone(),
					worktree: capture.checkout.worktree.clone(),
				},
			})
			.collect(),
		tab: sent_tab(plan, &packed, &landed),
	};
	let cwd = landed
		.checkouts
		.first()
		.map_or_else(|| String::from("~"), |c| c.dir.clone());
	Ok(Ready {
		machine,
		address: spec.to_string(),
		cwd,
		tab: start_tab(plan, &landed),
		warning: (!warnings.is_empty()).then(|| warnings.join("\n")),
		github_sent: token.is_some(),
		missing: (order.mode.environments() && primary_environment.is_none())
			.then(|| plan.roots[primary].path.clone()),
		discovered: discovery.map(|prepared| Discovered {
			project: prepared.project,
			root:    plan.roots[primary].path.clone(),
			envd:    sandbox_ref.clone(),
		}),
		environment: primary_environment
			.cloned()
			.map(|env| (env, plan.roots[primary].path.clone())),
	})
}

/// Project `project`'s saved definition and its last build's log (empty
/// without one), which a discovery that fixes the build carries.
fn failed_build(provider: &Provider, project: &ProjectKey) -> Result<(Definition, String), String> {
	let environments = Environments::new(provider).map_err(|e| e.to_string())?;
	let environment = environments
		.lookup(project)
		.map_err(|e| e.to_string())?
		.ok_or_else(|| {
			stencil_i18n::tr!(
				"daemon.cloud_job.has_no_environment_fix",
				project = stencil_i18n::Arg::display(&project),
			)
		})?;
	let log = environments
		.log(project)
		.map_err(|e| e.to_string())?
		.unwrap_or_default();
	Ok((environment.definition, log))
}

/// The tab's omp panes (window ids `panes`) as this machine's daemon lists
/// them (`listed`): each running one that reported a session file this
/// machine's omp can pack (not one in WSL), and whether it is mid-turn (its
/// program says so, or wrote output within [`OMP_QUIET_MS`]).
fn omp_panes(panes: &[u64], listed: &[PaneInfo]) -> Vec<(Ended, bool)> {
	panes
		.iter()
		.filter_map(|&pane| {
			let info = listed
				.iter()
				.find(|info| info.pane == hosts::native(pane) && info.exited.is_none())?;
			let file = info.omp_session_file.clone()?;
			shell_events::host_omp_session(&file)?;
			Some((Ended { pane, file }, info.working || info.quiet_ms < OMP_QUIET_MS))
		})
		.collect()
}

/// Ends the tab's omp panes ([`Event::End`]) once none is mid-turn or the
/// window says to send now ([`Event::Busy`]), and waits for their programs
/// to exit: the panes ended.
fn end_conversations(
	local: &Client,
	plan: &Plan,
	watch: &mut Watch<'_>,
	emit: &mut impl FnMut(Event),
	answers: &Receiver<Answer>,
) -> Result<Vec<Ended>, Halt> {
	let ids: Vec<u64> = plan.panes.iter().map(|p| p.id).collect();
	let look = || -> Result<Vec<(Ended, bool)>, Halt> {
		let inspect = local.inspect().map_err(|error| {
			stencil_i18n::tr!(
				"daemon.cloud_job.machine_s_session_didn_answer",
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		Ok(omp_panes(&ids, &inspect.panes))
	};
	let mut omp = look()?;
	if omp.is_empty() {
		return Ok(Vec::new());
	}
	let busy = omp.iter().filter(|(_, busy)| *busy).count();
	if busy > 0 {
		emit(Event::Busy(busy));
		let answer = loop {
			watch.check()?;
			match answers.recv_timeout(TICK) {
				Ok(answer) => break answer,
				Err(RecvTimeoutError::Timeout) => {},
				Err(RecvTimeoutError::Disconnected) => return Err(Halt::Canceled),
			}
		};
		if answer == Answer::Wait {
			emit(Event::Step(Step::Waiting));
			while omp.iter().any(|(_, busy)| *busy) {
				watch.wait(TICK)?;
				omp = look()?;
			}
			emit(Event::Step(Step::Packing));
		}
	}
	// What runs there now, which must be gone before the files are read.
	let mut pids = Vec::new();
	for (end, _) in &omp {
		if let Ok(process) = local.process(hosts::native(end.pane)) {
			pids.extend(process.child.map(|p| p.pid));
			pids.extend(process.foreground.map(|p| p.pid));
		}
	}
	let ended: Vec<Ended> = omp.into_iter().map(|(end, _)| end).collect();
	emit(Event::End(ended.clone()));
	let deadline = Instant::now() + END_LIMIT;
	for pid in pids {
		while !stencil_os::process::exited_within(pid, TICK) {
			watch.check()?;
			if Instant::now() >= deadline {
				return Err(Halt::Failed(
					stencil_i18n::tr!("daemon.cloud_job.omp_didn_end_time_send_again",).into_owned(),
				));
			}
		}
	}
	tracing::info!(count = ended.len(), "omp panes ended for the cloud send");
	Ok(ended)
}

/// A packed conversation.
struct Archive {
	/// The archive here.
	path:         PathBuf,
	/// What the manifest says of it.
	conversation: Conversation,
	/// The conversation's id (its session file's header).
	id:           Option<String>,
	/// Its session file here.
	file:         String,
}

/// The conversations packed for the machine, and maybe the sign-ins, in a
/// private temporary folder removed when dropped.
#[derive(Default)]
struct Packed {
	/// The folder.
	dir:         Option<PathBuf>,
	/// An archive per ended omp pane.
	archives:    Vec<Archive>,
	/// `omp auth export`'s file (0600).
	sign_ins:    Option<PathBuf>,
	/// This computer's omp version (`omp --version`), once anything was
	/// packed.
	omp_version: Option<String>,
}

impl Drop for Packed {
	fn drop(&mut self) {
		if let Some(dir) = &self.dir
			&& let Err(error) = fs::remove_dir_all(dir)
		{
			tracing::debug!(dir = %dir.display(), %error, "cannot remove the packed conversations");
		}
	}
}

/// Packs each ended omp pane's conversation (`omp session pack`, the
/// version `omp --version` names recorded) and, with `sign_ins`, the model
/// sign-ins (`omp auth export`). Nothing goes without a conversation unless
/// `runs_omp` (a discovery, whose machine runs this omp version on the
/// sign-ins).
fn pack(ended: &[Ended], plan: &Plan, sign_ins: bool, runs_omp: bool) -> Result<Packed, String> {
	if ended.is_empty() && !runs_omp {
		return Ok(Packed::default());
	}
	let dir = super::capture::temp_dir()?;
	let mut packed = Packed {
		dir:         Some(dir.clone()),
		archives:    Vec::new(),
		sign_ins:    None,
		omp_version: None,
	};
	let out = omp(&[OsStr::new("--version")], "--version")?;
	let version = crate::omp::version_in(&out).ok_or_else(|| {
		stencil_i18n::tr!(
			"daemon.cloud_job.omp_version_said_which_names_no",
			value_1 = format!("{:?}", String::from_utf8_lossy(&out).trim()),
		)
	})?;
	packed.omp_version = Some(version.clone());
	for (index, end) in ended.iter().enumerate() {
		let key = plan
			.panes
			.iter()
			.position(|p| p.id == end.pane)
			.ok_or_else(|| stencil_i18n::tr!("daemon.cloud_job.omp_pane_left_tab").into_owned())?;
		let name = archive_name(index);
		let path = dir.join(&name);
		omp(
			&[OsStr::new("session"), OsStr::new("pack"), OsStr::new(&end.file), path.as_os_str()],
			"session pack",
		)?;
		packed.archives.push(Archive {
			path,
			conversation: Conversation {
				pane:        key.to_string(),
				archive:     name,
				omp_version: version.clone(),
			},
			id: session_id(Path::new(&end.file)),
			file: end.file.clone(),
		});
	}
	if sign_ins {
		let json = omp(&[OsStr::new("auth"), OsStr::new("export")], "auth export")?;
		let path = dir.join(SIGN_INS);
		stencil_os::fs::private_files()
			.write(true)
			.create_new(true)
			.open(&path)
			.and_then(|mut file| io::Write::write_all(&mut file, &json))
			.map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.write",
					path = stencil_i18n::Arg::display(&path.display()),
					error = stencil_i18n::Arg::display(&error),
				)
			})?;
		packed.sign_ins = Some(path);
	}
	Ok(packed)
}

/// Runs this machine's omp with `args` (`what` names the call): its
/// standard output.
fn omp(args: &[&OsStr], what: &str) -> Result<Vec<u8>, String> {
	let mut command = crate::omp::command().ok_or_else(|| {
		stencil_i18n::tr!("daemon.cloud_job.omp_isn_installed_computer",).into_owned()
	})?;
	command.args(args).stdin(Stdio::null());
	let output = command.output().map_err(|error| {
		stencil_i18n::tr!(
			"daemon.cloud_job.run_omp",
			what = stencil_i18n::Arg::display(&what),
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	if !output.status.success() {
		return Err(stencil_i18n::tr!(
			"daemon.cloud_job.omp_failed",
			what = stencil_i18n::Arg::display(&what),
			status = stencil_i18n::Arg::display(&output.status),
			value_2 = stencil_i18n::Arg::display(&(String::from_utf8_lossy(&output.stderr).trim())),
		));
	}
	Ok(output.stdout)
}

/// The id in omp session file `file`'s header (its first line,
/// `{"type":"session","id":…}`).
fn session_id(file: &Path) -> Option<String> {
	let mut line = String::new();
	BufReader::new(fs::File::open(file).ok()?)
		.read_line(&mut line)
		.ok()?;
	let header: serde_json::Value = serde_json::from_str(&line).ok()?;
	(header.get("type")?.as_str()? == "session")
		.then(|| header.get("id")?.as_str().map(str::to_owned))
		.flatten()
}

/// The tab the machine's first session opens with: each pane where it
/// landed, an omp pane typed its resume line.
fn start_tab(plan: &Plan, landed: &Landed) -> StartTab {
	let pane = |n: usize| landed.panes.get(&n.to_string());
	let spec = plan.layout.spec(plan.name.clone(), &mut |n| Launch {
		cwd: Some(pane(n).map_or_else(
			|| PathBuf::from(plan.panes.get(n).map_or("~", |p| p.dir.as_str())),
			|p| PathBuf::from(&p.cwd),
		)),
		..Launch::default()
	});
	StartTab {
		spec,
		typed: (0..plan.panes.len())
			.map(|n| pane(n).and_then(|p| p.typed.clone()))
			.collect(),
		focus: plan.focus,
		color: plan.color,
	}
}

/// The tab as `machines.json` keeps it.
fn sent_tab(plan: &Plan, packed: &Packed, landed: &Landed) -> SentTab {
	SentTab {
		name:   plan.name.clone(),
		color:  plan.color,
		layout: plan.layout.clone(),
		focus:  plan.focus,
		panes:  plan
			.panes
			.iter()
			.enumerate()
			.map(|(n, pane)| {
				let key = n.to_string();
				let archive = packed.archives.iter().find(|a| a.conversation.pane == key);
				SentPane {
					cwd:          pane.cwd.clone(),
					dir:          pane.dir.clone(),
					conversation: archive.and_then(|a| a.id.clone()),
					local_file:   archive.map(|a| a.file.clone()),
					remote_file:  landed.panes.get(&key).and_then(|p| p.session_file.clone()),
				}
			})
			.collect(),
	}
}

/// Creates and boots a sandbox up to the real daemon connection boundary:
/// its daemon's address and the sandbox's envd access.
fn provision(
	template: &str,
	name: &str,
	device: &str,
	authorized_key: &str,
	builds: Builds,
	seed: Seed,
	idempotency: &str,
	watch: &mut Watch<'_>,
	emit: &mut impl FnMut(Event),
) -> Result<(HostSpec, stencil_e2b::SandboxRef), Halt> {
	watch.check()?;
	emit(Event::Step(Step::Starting));
	let provider = watch.provider;
	let created = provider.client.create(
		&stencil_e2b::NewSandbox {
			template_id: template.to_owned(),
			timeout_s:   u64::from(provider.pause_after_min) * 60,
			auto_pause:  true,
			metadata:    [
				("tern".to_owned(), "1".to_owned()),
				("project".to_owned(), name.to_owned()),
				("device".to_owned(), device.to_owned()),
			]
			.into(),
		},
		idempotency,
	)?;
	watch.created(&created.sandbox_id);
	watch.check()?;
	let token = created
		.envd_access_token
		.filter(|token| !token.is_empty())
		.ok_or_else(|| {
			stencil_i18n::tr!("daemon.cloud_job.sandbox_has_no_envd_access_token",).into_owned()
		})?;
	let sandbox = stencil_e2b::SandboxRef { id: created.sandbox_id, envd_token: token };
	emit(Event::Step(Step::Booting));
	let boot = Boot {
		seed,
		builds,
		mode: BootMode::Send {
			authorized_key: authorized_key.to_owned(),
			keepalive:      Some(Keepalive {
				api:     provider.keepalive_api.clone(),
				sandbox: sandbox.id.clone(),
				token:   sandbox.envd_token.clone(),
			}),
		},
	};
	let json = serde_json::to_vec(&boot).map_err(|error| {
		stencil_i18n::tr!(
			"daemon.cloud_job.encode_boot_request",
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	provider
		.client
		.write_file(&sandbox, BOOT_FILE, json.as_slice())?;
	let deadline = Instant::now() + START_LIMIT;
	loop {
		watch.check()?;
		if Instant::now() >= deadline {
			return Err(Halt::Failed(
				stencil_i18n::tr!("daemon.cloud_job.sandbox_did_boot",).into_owned(),
			));
		}
		if let Some(bytes) = provider.client.read_file(&sandbox, HOST_KEY_FILE)? {
			#[derive(serde::Deserialize)]
			struct HostKey {
				endpoint_id: String,
				fingerprint: String,
			}
			let key: HostKey = serde_json::from_slice(&bytes).map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.sandbox_s_host_key_unusable",
					error = stencil_i18n::Arg::display(&error),
				)
			})?;
			let spec: HostSpec = key.endpoint_id.parse().map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.sandbox_s_endpoint_id_unusable",
					error = stencil_i18n::Arg::display(&error),
				)
			})?;
			let endpoint = spec.endpoint_id().ok_or_else(|| {
				stencil_i18n::tr!("daemon.cloud_job.sandbox_s_host_key_has_no",).into_owned()
			})?;
			if endpoint.fingerprint() != key.fingerprint {
				return Err(Halt::Failed(
					stencil_i18n::tr!("daemon.cloud_job.sandbox_s_host_key_fingerprint_differs",)
						.into_owned(),
				));
			}
			return Ok((spec, sandbox));
		}
		watch.wait(START_POLL.min(deadline.saturating_duration_since(Instant::now())))?;
	}
}

fn seed() -> Result<Seed, String> {
	let mut bytes = [0; 32];
	getrandom::fill(&mut bytes).map_err(|error| {
		stencil_i18n::tr!(
			"daemon.cloud_job.generate_boot_seed",
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	Ok(Seed(bytes))
}

fn idempotency_key() -> Result<String, String> {
	const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
	let mut key = String::with_capacity(32);
	while key.len() < 32 {
		let mut bytes = [0; 32];
		getrandom::fill(&mut bytes).map_err(|error| {
			stencil_i18n::tr!(
				"daemon.cloud_job.generate_sandbox_idempotency_key",
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		for byte in bytes {
			// Rejection sampling avoids modulo bias.
			if byte < 252 {
				key.push(char::from(ALPHABET[usize::from(byte % 36)]));
				if key.len() == 32 {
					break;
				}
			}
		}
	}
	Ok(key)
}

pub(crate) fn builds() -> Result<Builds, String> {
	let mut builds = Builds::new();
	for (target, url, sha) in [
		("linux-x86_64", BUILD_URL_X86_64_ENV, BUILD_SHA256_X86_64_ENV),
		("linux-arm64", BUILD_URL_ARM64_ENV, BUILD_SHA256_ARM64_ENV),
	] {
		let build = if let Some(build) = overridden(env::var(url).ok(), env::var(sha).ok()) {
			build
		} else {
			// The machine reads what this window writes: the same version
			// when it is published for the target.
			let offer = update::matching(target)?;
			Build { url: offer.download, sha256: offer.sha256 }
		};
		builds.insert(target.to_owned(), build);
	}
	Ok(builds)
}

/// Forms a development build override when both URL and checksum are nonempty.
pub(crate) fn overridden(url: Option<String>, sha256: Option<String>) -> Option<Build> {
	let (url, sha256) = (url?, sha256?);
	(!url.is_empty() && !sha256.is_empty()).then_some(Build { url, sha256 })
}

/// Connects to `spec` as the job's own window ([`WORK_WINDOW`]), trying
/// again while the host is unreachable until [`CONNECT_LIMIT`] passes.
///
/// # Errors
/// Any other [`ConnectError`], or the host still unreachable.
fn connect(spec: &HostSpec, watch: &mut Watch<'_>) -> Result<(Client, Welcome), Halt> {
	let options =
		Options { window: String::from(WORK_WINDOW), timeout: CONNECT_TIMEOUT, ..Options::default() };
	let deadline = Instant::now() + CONNECT_LIMIT;
	loop {
		watch.check()?;
		match remote::connect_with(spec, &options) {
			Ok(connected) => return Ok(connected),
			Err(ConnectError::Unreachable(why)) if Instant::now() < deadline => {
				tracing::debug!(error = %why, "cloud sandbox not reachable yet");
				watch.wait(TICK)?;
			},
			Err(error) => return Err(Halt::Failed(error.to_string())),
		}
	}
}

/// The secrets a job carries: the GitHub token and `omp auth export`'s file.
struct Secrets<'a> {
	/// The GitHub token.
	token:    Option<&'a str>,
	/// The sign-ins file here.
	sign_ins: Option<&'a Path>,
}

/// Uploads the job into `dir` on the machine: the secrets, then `files`
/// (each as its name: the bundles and the conversations, reporting
/// [`Step::Uploading`]), then the manifest, which apply reads first.
fn upload_job(
	client: &Client,
	dir: &str,
	secrets: &Secrets<'_>,
	files: &[(String, PathBuf)],
	manifest: &Manifest,
	watch: &mut Watch<'_>,
	emit: &mut impl FnMut(Event),
) -> Result<(), Halt> {
	let mut opened = Vec::with_capacity(files.len());
	let mut total = 0;
	for (name, path) in files {
		let file = fs::File::open(path).map_err(|error| {
			stencil_i18n::tr!(
				"daemon.cloud_job.read",
				name = stencil_i18n::Arg::display(&name),
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		let size = file
			.metadata()
			.map_err(|error| {
				stencil_i18n::tr!(
					"daemon.cloud_job.read",
					name = stencil_i18n::Arg::display(&name),
					error = stencil_i18n::Arg::display(&error),
				)
			})?
			.len();
		total += size;
		opened.push((name, file, size));
	}
	emit(Event::Step(Step::Uploading { sent: 0, total }));
	if let Some(token) = secrets.token {
		send(client, dir, TOKEN, token.as_bytes(), watch, &mut |_: u64| {})?;
	}
	if let Some(path) = secrets.sign_ins {
		let file = fs::File::open(path).map_err(|error| {
			stencil_i18n::tr!(
				"daemon.cloud_job.read_model_sign_ins",
				error = stencil_i18n::Arg::display(&error),
			)
		})?;
		send(client, dir, SIGN_INS, file, watch, &mut |_: u64| {})?;
	}
	let mut done = 0;
	for (name, file, size) in opened {
		send(client, dir, name, file, watch, &mut |sent| {
			emit(Event::Step(Step::Uploading { sent: done + sent, total }));
		})?;
		done += size;
	}
	let json = serde_json::to_vec_pretty(manifest).map_err(|error| {
		stencil_i18n::tr!(
			"daemon.cloud_job.encode_manifest",
			error = stencil_i18n::Arg::display(&error),
		)
	})?;
	send(client, dir, MANIFEST, json.as_slice(), watch, &mut |_: u64| {})
}

/// Copies `source` to `<dir>/<file>` on the machine, looking at `watch`
/// between chunks; `progress` hears the bytes sent.
fn send(
	client: &Client,
	dir: &str,
	file: &str,
	source: impl Read,
	watch: &mut Watch<'_>,
	progress: &mut dyn FnMut(u64),
) -> Result<(), Halt> {
	let path = format!("{dir}/{file}");
	let mut source = Watched { inner: source, watch: &mut *watch };
	match client.upload(&path, None, &mut source, progress) {
		Ok(_) => Ok(()),
		Err(_) if watch.canceled() => Err(Halt::Canceled),
		Err(error) => Err(Halt::Failed(stencil_i18n::tr!(
			"daemon.cloud_job.uploading_machine_failed",
			file = stencil_i18n::Arg::display(&file),
			error = stencil_i18n::Arg::display(&error),
		))),
	}
}

/// Waits for pane `pane`'s `tern cloud apply` to exit, reporting its last
/// output line every second; its exit status.
///
/// # Errors
/// The program could not start, or the connection is gone.
fn applied(
	client: &Client,
	feed: &EventFeed,
	pane: u64,
	watch: &mut Watch<'_>,
	emit: &mut impl FnMut(Event),
) -> Result<i32, Halt> {
	loop {
		watch.check()?;
		match feed.recv_timeout(TICK) {
			Some(wire::Event::PaneExited { pane: exited, status }) if exited == pane => {
				return Ok(status);
			},
			Some(_) => continue,
			None => {},
		}
		for update in client.updates() {
			match update {
				Update::Failed { pane: failed, error, .. } if failed == pane => {
					return Err(Halt::Failed(stencil_i18n::tr!(
						"daemon.cloud_job.machine_run",
						MACHINE_TERN = stencil_i18n::Arg::display(&MACHINE_TERN),
						error = stencil_i18n::Arg::display(&error),
					)));
				},
				Update::Lost => {
					return Err(Halt::Failed(
						stencil_i18n::tr!("daemon.cloud_job.connection_machine_lost",).into_owned(),
					));
				},
				_ => {},
			}
		}
		let what = stencil_term::Capture { scrollback: false, surfaces: false };
		match client.capture(pane, CaptureFormat::Text, what) {
			Ok(text) => {
				if let Some(line) = last_line(&text) {
					emit(Event::Step(Step::SettingUp(line.to_owned())));
				}
			},
			Err(error) => tracing::debug!(pane, error = %error, "apply pane capture failed"),
		}
	}
}

/// The last line of `text` with anything on it, trimmed.
fn last_line(text: &str) -> Option<&str> {
	text.lines().map(str::trim).rfind(|line| !line.is_empty())
}

/// The last `n` lines of `text` with anything on them, trimmed at the end,
/// one per line.
fn tail(text: &str, n: usize) -> String {
	let lines: Vec<&str> = text
		.lines()
		.map(str::trim_end)
		.filter(|line| !line.is_empty())
		.collect();
	lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(test)]
mod tests {
	use std::{
		io::{BufRead, BufReader, Write},
		net::{TcpListener, TcpStream},
	};

	use super::super::{
		environment::{Definition, Size},
		environments::{EnvSource, EnvStatus},
		tab::{Layout, PlanPane, Root},
	};
	use crate::limits::Limits;

	fn environment() -> Env {
		Env {
			project:    ProjectKey("github.com/owner/repo".into()),
			definition: Definition {
				dir:         "~/prepared".into(),
				size:        Size::Small,
				setup:       "setup".into(),
				maintenance: "maintenance".into(),
				start:       "start".into(),
				env:         Default::default(),
				notes:       "Project notes".into(),
			},
			version:    3,
			status:     EnvStatus::Failed { error: "new build failed".into() },
			template:   Some("snapshot-id".into()),
			commit:     Some("a".repeat(40)),
			source:     EnvSource::Local,
		}
	}

	#[test]
	fn template_choice_uses_active_snapshot_and_warns_when_limits_exceed_its_size() {
		let mut env = environment();
		assert_eq!(
			template_choice("tern-large", None, Limits::NONE, None),
			("tern-large".into(), None)
		);
		assert_eq!(
			template_choice("tern-large", Some(&env), Limits::NONE, None),
			("snapshot-id".into(), None)
		);
		let limits = Limits { cpus: std::num::NonZeroU16::new(4), memory_mib: None };
		let (template, warning) = template_choice("tern-default", Some(&env), limits, None);
		assert_eq!(template, "snapshot-id");
		assert!(warning.unwrap().contains("raise the environment's size"));
		env.template = None;
		assert_eq!(
			template_choice("tern-default", Some(&env), limits, None),
			("tern-default".into(), None)
		);
		env.template = Some("snapshot-id".into());
		env.definition.size = Size::Large;
		assert!(
			template_choice("tern-small", Some(&env), limits, None)
				.1
				.is_none()
		);
		assert!(
			template_choice(
				"tern-small",
				Some(&env),
				Limits { cpus: std::num::NonZeroU16::new(64), memory_mib: None },
				None,
			)
			.1
			.is_some()
		);
		let picked = Some(crate::settings::cloud::MachineSize::Small);
		let (template, warning) = template_choice("tern-small", Some(&env), Limits::NONE, picked);
		assert_eq!(template, "snapshot-id");
		assert!(warning.unwrap().contains("not the small you picked"));
		let picked = Some(crate::settings::cloud::MachineSize::Large);
		assert!(
			template_choice("tern-large", Some(&env), Limits::NONE, picked)
				.1
				.is_none()
		);
	}

	#[test]
	fn thin_bundles_require_a_ready_build_commit_present_locally() {
		let mut env = environment();
		assert_eq!(thin_commit(Some(&env), true), env.commit.as_deref());
		assert_eq!(thin_commit(Some(&env), false), None);
		assert_eq!(thin_commit(None, true), None);
		env.template = None;
		assert_eq!(thin_commit(Some(&env), true), None);
		env.template = Some("snapshot".into());
		env.commit = None;
		assert_eq!(thin_commit(Some(&env), true), None);
	}

	#[test]
	fn focused_root_and_verified_snapshot_move_only_that_roots_panes() {
		let mut plan = Plan {
			name:     None,
			color:    None,
			limits:   Limits::NONE,
			layout:   Layout::Pane(0),
			focus:    1,
			roots:    vec![Root { path: "/local/other".into(), dir: "~/other".into() }, Root {
				path: "/local/repo".into(),
				dir:  "~/repo".into(),
			}],
			panes:    vec![
				PlanPane {
					id:   1,
					cwd:  "/local/other".into(),
					root: Some(0),
					dir:  "~/other".into(),
				},
				PlanPane {
					id:   2,
					cwd:  "/local/repo/src".into(),
					root: Some(1),
					dir:  "~/repo/src".into(),
				},
				PlanPane { id: 3, cwd: "/local/repo".into(), root: Some(1), dir: "~/repo".into() },
				PlanPane { id: 4, cwd: "/local/notes".into(), root: None, dir: "~/notes".into() },
			],
			programs: Vec::new(),
		};
		assert_eq!(primary_root(&plan), 1);
		let env = environment();
		let mut installed = EnvironmentFile {
			project:         env.project.clone(),
			version:         env.version,
			definition_hash: env.definition.hash(),
			commit:          env.commit.clone().unwrap(),
			dir:             "/home/user/prepared".into(),
			maintenance:     "maintenance".into(),
			start:           "start".into(),
			env:             Default::default(),
			applied:         false,
		};
		assert_eq!(snapshot_destination(&env, &installed), Some("/home/user/prepared"));
		override_destination(&mut plan, 1, &installed.dir);
		assert_eq!(plan.roots[1].dir, "~/prepared");
		assert_eq!(
			plan
				.panes
				.iter()
				.map(|p| p.dir.as_str())
				.collect::<Vec<_>>(),
			["~/other", "~/prepared/src", "~/prepared", "~/notes"]
		);
		override_destination(&mut plan, 1, "/workspace/repo");
		assert_eq!(plan.panes[1].dir, "/workspace/repo/src");
		installed.commit = "wrong".into();
		assert_eq!(snapshot_destination(&env, &installed), None);
		installed.commit = env.commit.unwrap();
		installed.project = ProjectKey("other/project".into());
		assert_eq!(snapshot_destination(&environment(), &installed), None);
		plan.focus = 3;
		assert_eq!(primary_root(&plan), 0);
	}

	use super::*;

	/// Reads a fixture request, including envd's streaming chunked body.
	fn request(stream: &mut TcpStream) -> (String, Vec<u8>) {
		let mut reader = BufReader::new(stream);
		let mut headers = String::new();
		loop {
			let mut line = String::new();
			reader.read_line(&mut line).unwrap();
			assert!(!line.is_empty(), "request ended before its headers");
			headers.push_str(&line);
			if line == "\r\n" {
				break;
			}
		}
		let lower = headers.to_ascii_lowercase();
		let mut body = Vec::new();
		if lower.contains("transfer-encoding: chunked") {
			loop {
				let mut line = String::new();
				reader.read_line(&mut line).unwrap();
				let size = usize::from_str_radix(line.trim().split(';').next().unwrap(), 16).unwrap();
				if size == 0 {
					reader.read_line(&mut String::new()).unwrap();
					break;
				}
				let offset = body.len();
				body.resize(offset + size, 0);
				reader.read_exact(&mut body[offset..]).unwrap();
				let mut ending = [0; 2];
				reader.read_exact(&mut ending).unwrap();
				assert_eq!(&ending, b"\r\n");
			}
		} else if let Some(length) = lower
			.lines()
			.find_map(|line| line.strip_prefix("content-length: "))
		{
			body.resize(length.trim().parse().unwrap(), 0);
			reader.read_exact(&mut body).unwrap();
		}
		(headers, body)
	}

	fn response(stream: &mut TcpStream, status: u16, body: &[u8]) {
		write!(
			stream,
			"HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			body.len(),
		)
		.unwrap();
		stream.write_all(body).unwrap();
	}

	#[test]
	fn create_boot_and_missing_host_key_poll_reach_connect_boundary() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let base = format!("http://{}", listener.local_addr().unwrap());
		let provider = Provider {
			client:             stencil_e2b::Client::new(stencil_e2b::Config {
				api:     base.clone(),
				sandbox: stencil_e2b::Sandboxes::Base(base.clone()),
				auth:    stencil_e2b::Auth::ApiKey("lifecycle-secret".into()),
				timeout: Duration::from_secs(5),
			}),
			template:           "tern-default".into(),
			keepalive_api:      base.clone(),
			id:                 super::super::machines::ProviderId::SelfHosted { api: base.clone() },
			pause_after_min:    17,
			environment_auth:   None,
			rebuild_after_days: 7,
		};
		let distributions: Builds = [
			("linux-x86_64".into(), Build {
				url:    "https://build.test/x86.tar.gz".into(),
				sha256: "ab".repeat(32),
			}),
			("linux-arm64".into(), Build {
				url:    "https://build.test/arm.tar.gz".into(),
				sha256: "cd".repeat(32),
			}),
		]
		.into();
		let expected_boot = serde_json::to_vec(&Boot {
			seed:   Seed([7; 32]),
			builds: distributions.clone(),
			mode:   BootMode::Send {
				authorized_key: "ssh-ed25519 laptop".into(),
				keepalive:      Some(Keepalive {
					api:     base,
					sandbox: "sandbox123".into(),
					token:   "envd-secret".into(),
				}),
			},
		})
		.unwrap();
		// A fixed host key, without any network identity discovery.
		let node = stencil_net::NodeId::from_seed(&[0x66; 32]);
		let endpoint = node.to_string();
		let host_key = serde_json::to_vec(&serde_json::json!({
			"endpoint_id": endpoint,
			"fingerprint": node.fingerprint(),
		}))
		.unwrap();
		let server = stencil_thread::Builder::new("job-fixture", stencil_thread::Qos::User)
			.spawn(move || {
				for index in 0..4 {
					let (mut stream, _) = listener.accept().unwrap();
					let (headers, body) = request(&mut stream);
					let lower = headers.to_ascii_lowercase();
					match index {
						0 => {
							assert!(headers.starts_with("POST /v2/sandboxes HTTP/1.1\r\n"));
							assert!(lower.contains("x-api-key: lifecycle-secret\r\n"));
							assert!(lower.contains("idempotency-key: abcdefghijklmnopqrstuvwxyz012345\r\n",));
							assert!(!lower.contains("x-access-token:"));
							assert_eq!(
								serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
								serde_json::json!({
									"templateID": "tern-default", "timeout": 1020,
									"autoPause": true,
									"metadata": {"tern": "1", "project": "repo", "device": "laptop"},
								})
							);
							response(&mut stream, 201, br#"{"sandboxID":"sandbox123","templateID":"tern-default","clientID":"fixture","envdVersion":"1","envdAccessToken":"envd-secret"}"#);
						},
						1..=3 => {
							assert!(lower.contains("x-access-token: envd-secret\r\n"));
							assert!(lower.contains("e2b-sandbox-id: sandbox123\r\n"));
							assert!(lower.contains("e2b-sandbox-port: 49983\r\n"));
							assert!(!lower.contains("x-api-key:"));
							assert!(!lower.contains("authorization:"));
							if index == 1 {
								assert!(headers.starts_with(
									"POST /files?path=%2Fhome%2Fuser%2F.config%2Ftern%2Fboot.json&\
									 username=user HTTP/1.1\r\n",
								));
								assert_eq!(body, expected_boot);
								response(&mut stream, 200, b"");
							} else {
								assert!(headers.starts_with(
									"GET /files?path=%2Fhome%2Fuser%2F.config%2Ftern%2Fhost-key.json&\
									 username=user HTTP/1.1\r\n",
								));
								assert!(body.is_empty());
								if index == 2 {
									response(&mut stream, 404, b"");
								} else {
									response(&mut stream, 200, &host_key);
								}
							}
						},
						_ => unreachable!(),
					}
				}
			})
			.expect("fixture thread");
		let cancel = AtomicBool::new(false);
		let mut watch =
			Watch { provider: &provider, cancel: &cancel, machine: None, beat: Instant::now() };
		let mut steps = Vec::new();
		let (spec, _) = provision(
			&provider.template,
			"repo",
			"laptop",
			"ssh-ed25519 laptop",
			distributions,
			Seed([7; 32]),
			"abcdefghijklmnopqrstuvwxyz012345",
			&mut watch,
			&mut |event| {
				if let Event::Step(step) = event {
					steps.push(step);
				}
			},
		)
		.unwrap();
		assert_eq!(spec.to_string(), endpoint);
		assert_eq!(watch.machine.as_deref(), Some("sandbox123"));
		assert_eq!(steps, [Step::Starting, Step::Booting]);
		server.join().unwrap();
	}

	#[derive(Clone, Copy)]
	enum Failure {
		MissingToken,
		MalformedHostKey,
		CanceledAfterCreate,
	}

	/// Uses the production failure handler, with no window or daemon connection.
	fn failure_fixture(failure: Failure, discard_status: u16) {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let base = format!("http://{}", listener.local_addr().unwrap());
		let provider = Provider {
			client:             stencil_e2b::Client::new(stencil_e2b::Config {
				api:     base.clone(),
				sandbox: stencil_e2b::Sandboxes::Base(base.clone()),
				auth:    stencil_e2b::Auth::ApiKey("lifecycle-secret".into()),
				timeout: Duration::from_secs(5),
			}),
			template:           "tern-default".into(),
			keepalive_api:      base.clone(),
			id:                 super::super::machines::ProviderId::SelfHosted { api: base },
			pause_after_min:    17,
			environment_auth:   None,
			rebuild_after_days: 7,
		};
		let cancel = Arc::new(AtomicBool::new(false));
		let flag = Arc::clone(&cancel);
		let server = stencil_thread::Builder::new("job-fixture", stencil_thread::Qos::User)
			.spawn(move || {
				let (mut stream, _) = listener.accept().unwrap();
				let (headers, _) = request(&mut stream);
				assert!(headers.starts_with("POST /v2/sandboxes HTTP/1.1\r\n"));
				let mut created = serde_json::json!({
					"sandboxID": "sandbox123", "templateID": "tern-default",
					"clientID": "fixture", "envdVersion": "1",
				});
				if !matches!(failure, Failure::MissingToken) {
					created["envdAccessToken"] = "envd-secret".into();
				}
				if matches!(failure, Failure::CanceledAfterCreate) {
					// Set before delivering creation so cancellation is
					// deterministic.
					flag.store(true, Ordering::Relaxed);
				}
				response(&mut stream, 201, &serde_json::to_vec(&created).unwrap());
				drop(stream);
				if matches!(failure, Failure::MalformedHostKey) {
					let (mut stream, _) = listener.accept().unwrap();
					let (headers, _) = request(&mut stream);
					assert!(headers.starts_with(
						"POST /files?path=%2Fhome%2Fuser%2F.config%2Ftern%2Fboot.json&username=user \
						 HTTP/1.1\r\n",
					));
					response(&mut stream, 200, b"");
					drop(stream);
					let (mut stream, _) = listener.accept().unwrap();
					let (headers, _) = request(&mut stream);
					assert!(headers.starts_with(
						"GET /files?path=%2Fhome%2Fuser%2F.config%2Ftern%2Fhost-key.json&username=user \
						 HTTP/1.1\r\n",
					));
					response(&mut stream, 200, b"{not valid json");
				}
				let (mut stream, _) = listener.accept().unwrap();
				let (headers, body) = request(&mut stream);
				assert!(headers.starts_with("DELETE /sandboxes/sandbox123 HTTP/1.1\r\n"));
				assert!(
					headers
						.to_ascii_lowercase()
						.contains("x-api-key: lifecycle-secret\r\n")
				);
				assert!(!headers.to_ascii_lowercase().contains("x-access-token:"));
				assert!(body.is_empty());
				response(&mut stream, discard_status, b"");
			})
			.expect("fixture thread");
		let mut watch =
			Watch { provider: &provider, cancel: &cancel, machine: None, beat: Instant::now() };
		let halt = provision(
			&provider.template,
			"repo",
			"laptop",
			"ssh-ed25519 laptop",
			Builds::new(),
			Seed([7; 32]),
			"abcdefghijklmnopqrstuvwxyz012345",
			&mut watch,
			&mut |_| {},
		)
		.unwrap_err();
		assert_eq!(watch.machine.as_deref(), Some("sandbox123"));
		let event = failed(&watch, halt);
		match failure {
			Failure::MissingToken => assert!(matches!(
				&event, Event::Failed(why) if why == "The sandbox has no envd access token",
			)),
			Failure::MalformedHostKey => assert!(matches!(
				&event, Event::Failed(why) if why.starts_with("The sandbox's host key is unusable:"),
			)),
			Failure::CanceledAfterCreate => assert!(matches!(event, Event::Canceled)),
		}
		server.join().unwrap();
	}

	#[test]
	fn missing_envd_token_discards_the_created_sandbox() {
		failure_fixture(Failure::MissingToken, 204);
	}

	#[test]
	fn malformed_host_key_discards_the_created_sandbox() {
		failure_fixture(Failure::MalformedHostKey, 204);
	}

	#[test]
	fn cancellation_after_creation_discards_the_sandbox() {
		failure_fixture(Failure::CanceledAfterCreate, 204);
	}

	#[test]
	fn discard_failure_preserves_the_original_error() {
		failure_fixture(Failure::MissingToken, 500);
	}

	#[test]
	fn idempotency_is_exactly_lowercase_ascii_alphanumeric() {
		let key = idempotency_key().unwrap();
		assert_eq!(key.len(), 32);
		assert!(
			key.bytes()
				.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
		);
	}

	#[test]
	fn last_line_skips_blank_screen_rows() {
		assert_eq!(
			last_line("tern cloud: cloning\nReceiving objects: 40%  \n\n   \n"),
			Some("Receiving objects: 40%")
		);
		assert_eq!(last_line("\n  \n"), None);
		assert_eq!(last_line(""), None);
	}

	#[test]
	fn tail_keeps_the_last_lines_with_text() {
		let text = "one\n\ntwo  \nthree\n\n\nfour\n";
		assert_eq!(tail(text, 2), "three\nfour");
		assert_eq!(tail(text, 10), "one\ntwo\nthree\nfour");
		assert_eq!(tail("\n\n", 3), "");
	}

	fn listed(pane: u64, file: Option<&str>, quiet_ms: u64, working: bool) -> PaneInfo {
		PaneInfo {
			pane,
			program: String::from("/bin/zsh"),
			args: Vec::new(),
			cwd: String::from("/w"),
			cols: 80,
			rows: 24,
			width: 0,
			height: 0,
			exited: None,
			identity: crate::daemon::identity::Identity::local(),
			keep_open: false,
			title: String::new(),
			followed: false,
			omp_session_file: file.map(str::to_owned),
			acp_session: None,
			quiet_ms,
			working,
			hibernated: false,
			keep_awake: false,
			can_sleep: false,
			settled: false,
		}
	}

	/// A session file of this machine's own omp.
	const HOST_SESSION: &str = if cfg!(windows) {
		"C:/s/a.jsonl"
	} else {
		"/s/a.jsonl"
	};

	#[test]
	fn conversations_travel_only_from_the_tabs_omp_panes() {
		let tab = [hosts::tagged(0, 1), hosts::tagged(0, 2), hosts::tagged(0, 3)];
		let file = HOST_SESSION;
		let mut exited = listed(3, Some("/s/c.jsonl"), 60_000, false);
		exited.exited = Some(0);
		let daemon = [
			listed(1, Some(file), 60_000, false),
			// A shell: no session file.
			listed(2, None, 0, true),
			// Its omp ended.
			exited,
			// Another tab's omp.
			listed(4, Some("/s/d.jsonl"), 60_000, false),
		];
		assert_eq!(omp_panes(&tab, &daemon), [(
			Ended { pane: tab[0], file: file.to_owned() },
			false
		)]);
	}

	#[test]
	fn an_omp_pane_is_mid_turn_while_it_works_or_just_wrote() {
		let tab = [hosts::tagged(0, 1)];
		let busy = |quiet_ms, working| {
			omp_panes(&tab, &[listed(1, Some(HOST_SESSION), quiet_ms, working)])[0].1
		};
		assert!(busy(100, false));
		assert!(busy(60_000, true));
		assert!(!busy(OMP_QUIET_MS, false));
	}

	#[test]
	fn a_session_id_comes_from_the_header_line() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("s.jsonl");
		fs::write(
			&file,
			"{\"type\":\"session\",\"version\":3,\"id\":\"abc123\",\"cwd\":\"/w\"}\n{\"type\":\"\
			 message\"}\n",
		)
		.unwrap();
		assert_eq!(session_id(&file).as_deref(), Some("abc123"));
		fs::write(&file, "{\"type\":\"message\",\"id\":\"x\"}\n").unwrap();
		assert_eq!(session_id(&file), None);
		assert_eq!(session_id(&dir.path().join("missing.jsonl")), None);
	}

	#[test]
	fn the_machine_tab_resumes_each_conversation_where_it_landed() {
		use crate::{
			cloud::{
				manifest::LandedPane,
				tab::{self, Seen},
			},
			layout::{Axis, Node, Split},
			limits::Limits,
		};
		let (a, b) = (hosts::tagged(0, 1), hosts::tagged(0, 2));
		let tree = Node::Split(Split {
			id:    9,
			axis:  Axis::Row,
			ratio: 0.4,
			a:     Box::new(Node::Leaf(a)),
			b:     Box::new(Node::Leaf(b)),
		});
		let seen = [
			Seen {
				id:      a,
				cwd:     "/home/ada/pi".into(),
				root:    Some("/home/ada/pi".into()),
				program: None,
			},
			Seen { id: b, cwd: "/home/ada".into(), root: None, program: None },
		];
		let plan =
			tab::plan(&tree, b, None, None, Limits::NONE, Some(Path::new("/home/ada")), |id| {
				seen.iter().find(|s| s.id == id).cloned()
			})
			.unwrap();
		let mut landed = Landed::default();
		landed.panes.insert(String::from("0"), LandedPane {
			cwd:          String::from("/home/user/pi"),
			session_file: Some(String::from("/home/user/.omp/s.jsonl")),
			typed:        Some(String::from("omp --resume '/home/user/.omp/s.jsonl'")),
		});
		landed.panes.insert(String::from("1"), LandedPane {
			cwd:          String::from("/home/user"),
			session_file: None,
			typed:        None,
		});
		let start = start_tab(&plan, &landed);
		assert_eq!(start.typed, [Some(String::from("omp --resume '/home/user/.omp/s.jsonl'")), None]);
		assert_eq!(start.focus, 1);
		let (left, right) = *start.spec.sides.clone().unwrap();
		assert_eq!(left.launch.cwd, Some(PathBuf::from("/home/user/pi")));
		assert_eq!(right.launch.cwd, Some(PathBuf::from("/home/user")));
		assert_eq!(start.spec.ratio, Some(0.4));
		let packed = Packed {
			dir:         None,
			archives:    vec![Archive {
				path:         PathBuf::from("/tmp/conversation-0.tar"),
				conversation: Conversation {
					pane:        String::from("0"),
					archive:     String::from("conversation-0.tar"),
					omp_version: String::from("18.9.4"),
				},
				id:           Some(String::from("abc123")),
				file:         String::from("/home/ada/.omp/s.jsonl"),
			}],
			sign_ins:    None,
			omp_version: None,
		};
		let sent = sent_tab(&plan, &packed, &landed);
		assert_eq!(sent.panes[0].conversation.as_deref(), Some("abc123"));
		assert_eq!(sent.panes[0].local_file.as_deref(), Some("/home/ada/.omp/s.jsonl"));
		assert_eq!(sent.panes[0].remote_file.as_deref(), Some("/home/user/.omp/s.jsonl"));
		assert_eq!(sent.panes[0].dir, "~/pi");
		assert_eq!(sent.panes[1].conversation, None);
		assert_eq!(sent.layout, plan.layout);
	}

	#[test]
	fn build_override_needs_both_variables() {
		let url = Some(String::from("http://localhost:8000/tern.tar.gz"));
		let sha = Some("ab".repeat(32));
		let build = overridden(url.clone(), sha.clone()).unwrap();
		assert_eq!(build.url, url.clone().unwrap());
		assert_eq!(build.sha256, sha.clone().unwrap());
		assert!(overridden(url.clone(), None).is_none());
		assert!(overridden(None, sha.clone()).is_none());
		assert!(overridden(url, Some(String::new())).is_none());
		assert!(overridden(Some(String::new()), sha).is_none());
	}
}

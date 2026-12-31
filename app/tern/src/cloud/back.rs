//! Lands a cloud tab's snapshots without overwriting work done here since Send.
//!
//! An unchanged checkout takes back HEAD, the index and the working tree in
//! place. A changed checkout keeps all its work and receives a separate,
//! uniquely named `-cloud` worktree. The returned roots stay in checkout order
//! so both shell directories and unpacked conversations can be rebased.

use std::{
	collections::BTreeMap,
	fs,
	path::{Path, PathBuf},
};

use stencil_git::{GitConfig, GitError, Repo};

use super::{
	capture::Capture,
	machines::{Machine, Sent},
	pack,
};
use crate::session::{Launch, hosts::StartTab};

const BACK_REF: &str = "refs/tern/back";

/// Whether the active tab belongs to a recorded cloud machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabAvailability {
	/// No active tab.
	Missing,
	/// The active tab has no saved machine.
	Unrecorded,
	/// A saved cloud machine owns the tab.
	Recorded,
}

/// Why Bring back cannot start, in the order the window should explain it.
pub fn unavailable(running: bool, tab: TabAvailability) -> Option<String> {
	let why = if running {
		"A cloud job is already underway"
	} else if tab == TabAvailability::Missing {
		"There is no active tab"
	} else if tab == TabAvailability::Unrecorded {
		"This tab has no saved cloud machine"
	} else {
		return None;
	};
	Some(why.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Landing {
	Original,
	Worktree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disposition {
	Discard,
	KeepPaused,
}

const fn disposition(discard: bool) -> Disposition {
	if discard {
		Disposition::Discard
	} else {
		Disposition::KeepPaused
	}
}

/// Trees, not synthetic commit ids: another capture of the same checkout
/// need not have the same author timestamp or commit message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot<'a> {
	branch:   Option<&'a str>,
	head:     Option<&'a str>,
	index:    &'a str,
	worktree: &'a str,
}

fn landing_disposition(sent: Snapshot<'_>, local: Snapshot<'_>) -> Landing {
	if sent == local {
		Landing::Original
	} else {
		Landing::Worktree
	}
}

/// Imports each bundle in `dir` and restores its checkout.
///
/// An original checkout is reused only if its branch, HEAD, index tree and
/// worktree tree still match the exact state sent. Otherwise the original is
/// untouched and a new branch and sibling worktree receive the cloud state.
///
/// The roots returned are in `machine.checkouts` order. Imported snapshot
/// refs remain available locally, including if restoring a checkout fails.
pub fn integrate(
	machine: &Machine,
	back: &pack::Back,
	dir: &Path,
	git: GitConfig,
) -> Result<Vec<PathBuf>, String> {
	if machine.checkouts.len() != back.checkouts.len() {
		return Err(
			stencil_i18n::tr!("daemon.cloud_back.returned_tab_has_different_number_checkouts",)
				.into_owned(),
		);
	}
	for (sent, checkout) in machine.checkouts.iter().zip(&back.checkouts) {
		if sent.dir != checkout.dir {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_back.returned_checkout_does_match",
				dir = stencil_i18n::Arg::display(&sent.dir),
			));
		}
	}
	let mut landed = Vec::with_capacity(back.checkouts.len());
	for (sent, checkout) in machine.checkouts.iter().zip(&back.checkouts) {
		let repo = Repo::open(&sent.root, git.clone()).map_err(|e| e.to_string())?;
		let args = ["fetch", "--quiet", "--no-tags"];
		let mut fetch = repo.command(&args).map_err(|e| e.to_string())?;
		fetch
			.arg(dir.join(&checkout.bundle))
			.arg(format!("+{BACK_REF}:{BACK_REF}"));
		stencil_git::run(fetch, &repo.config.program, &args, None).map_err(|e| e.to_string())?;
		let dest = match local_disposition(&repo, &sent.sent, &checkout.worktree)? {
			Landing::Original => {
				match &sent.sent.branch {
					Some(branch) => {
						git_text(&repo, &[
							"update-ref",
							&format!("refs/heads/{branch}"),
							&checkout.head,
							&sent.sent.head,
						])?;
					},
					None => {
						git_text(&repo, &[
							"update-ref",
							"--no-deref",
							"HEAD",
							&checkout.head,
							&sent.sent.head,
						])?;
					},
				}
				restore(&repo, checkout)?;
				repo.root
			},
			Landing::Worktree => {
				let (branch, root) =
					unique_worktree(&repo, checkout.branch.as_deref().or(sent.sent.branch.as_deref()))?;
				let args = ["worktree", "add", "--quiet", "-b", branch.as_str()];
				let mut add = repo.command(&args).map_err(|e| e.to_string())?;
				add.arg(&root).arg(&checkout.head);
				stencil_git::run(add, &repo.config.program, &args, None).map_err(|e| e.to_string())?;
				restore(&Repo { root: root.clone(), config: repo.config }, checkout)?;
				root
			},
		};
		landed.push(dest);
	}
	Ok(landed)
}

fn restore(repo: &Repo, checkout: &pack::Checkout) -> Result<(), String> {
	git_text(repo, &["read-tree", "--reset", "-u", &checkout.worktree])?;
	// Ignored paths absent from the original index need an explicit checkout.
	// The index is restored separately below, preserving staged/unstaged state.
	let ignored = ignored_paths(repo, &checkout.worktree)?;
	if !ignored.is_empty() {
		let args = [
			"checkout",
			"--force",
			checkout.worktree.as_str(),
			"--pathspec-from-file=-",
			"--pathspec-file-nul",
		];
		let mut command = repo.command(&args).map_err(|e| e.to_string())?;
		command.env("GIT_LITERAL_PATHSPECS", "1");
		stencil_git::run(command, &repo.config.program, &args, Some(&ignored))
			.map_err(|e| e.to_string())?;
	}
	git_text(repo, &["read-tree", &checkout.index])?;
	Ok(())
}

fn local_disposition(repo: &Repo, sent: &Sent, returned: &str) -> Result<Landing, String> {
	let branch = optional(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
	let head = optional(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
	if branch.as_deref() != sent.branch.as_deref() || head.as_deref() != Some(sent.head.as_str()) {
		return Ok(Landing::Worktree);
	}
	let tree = |commit: &str| {
		optional(repo, &["rev-parse", "--verify", "--quiet", &format!("{commit}^{{tree}}")])
	};
	// The send's synthetic commits were loose objects. If git has since
	// collected them, no exact comparison is possible: keep the original.
	let (Some(index), Some(worktree)) = (tree(&sent.index)?, tree(&sent.worktree)?) else {
		return Ok(Landing::Worktree);
	};
	// A conflicted index cannot be captured, but it must not prevent a
	// separate worktree from receiving the cloud checkout.
	if !git_text(repo, &["ls-files", "--unmerged"])?.is_empty() {
		return Ok(Landing::Worktree);
	}
	let mut include = included_ignored(repo, &sent.worktree)?;
	// A newly returned ignored file must not overwrite one created locally
	// after Send, even though it was absent from the original snapshot.
	include.extend(included_ignored(repo, returned)?);
	include.sort_unstable();
	include.dedup();
	let captured = Capture::new(&repo.root, &include, repo.config.clone())?;
	let local_index =
		git_text(repo, &["rev-parse", "--verify", &format!("{}^{{tree}}", captured.checkout.index)])?;
	let local_worktree = git_text(repo, &[
		"rev-parse",
		"--verify",
		&format!("{}^{{tree}}", captured.checkout.worktree),
	])?;
	Ok(landing_disposition(
		Snapshot {
			branch:   sent.branch.as_deref(),
			head:     Some(&sent.head),
			index:    &index,
			worktree: &worktree,
		},
		Snapshot {
			branch:   captured.checkout.branch.as_deref(),
			head:     captured.checkout.head.as_deref(),
			index:    &local_index,
			worktree: &local_worktree,
		},
	))
}

/// Ignored paths carried in a snapshot, as a NUL-delimited git path list.
fn ignored_paths(repo: &Repo, worktree: &str) -> Result<Vec<u8>, String> {
	let listed = repo
		.git_bytes(&["ls-tree", "-r", "--name-only", "-z", worktree], None)
		.map_err(|e| e.to_string())?;
	if listed.is_empty() {
		return Ok(Vec::new());
	}
	let args = ["check-ignore", "--no-index", "-z", "--stdin"];
	let command = repo.command(&args).map_err(|e| e.to_string())?;
	match stencil_git::run(command, &repo.config.program, &args, Some(&listed)) {
		Ok(paths) => Ok(paths),
		Err(GitError::Failed { code: Some(1), .. }) => Ok(Vec::new()),
		Err(error) => Err(error.to_string()),
	}
}

/// Recaptures travelled ignored files using escaped literal glob patterns.
fn included_ignored(repo: &Repo, worktree: &str) -> Result<Vec<String>, String> {
	ignored_paths(repo, worktree)?
		.split(|&b| b == 0)
		.filter(|path| !path.is_empty())
		.map(|path| {
			let path = std::str::from_utf8(path).map_err(|e| e.to_string())?;
			let mut pattern = String::with_capacity(path.len());
			for ch in path.chars() {
				if matches!(ch, '\\' | '*' | '?' | '[' | ']') {
					pattern.push('\\');
				}
				pattern.push(ch);
			}
			Ok(pattern)
		})
		.collect()
}

fn unique_worktree(repo: &Repo, branch: Option<&str>) -> Result<(String, PathBuf), String> {
	let parent = repo.root.parent().ok_or_else(|| {
		stencil_i18n::tr!("daemon.cloud_back.checkout_has_no_parent_folder",).into_owned()
	})?;
	let name = repo.root.file_name().ok_or_else(|| {
		stencil_i18n::tr!("daemon.cloud_back.checkout_has_no_folder_name",).into_owned()
	})?;
	let branch = branch.unwrap_or("tern");
	for n in 1_u64.. {
		let suffix = if n == 1 {
			String::from("-cloud")
		} else {
			format!("-cloud-{n}")
		};
		let branch = format!("{branch}{suffix}");
		let mut folder = name.to_os_string();
		folder.push(&suffix);
		let root = parent.join(folder);
		let available = match fs::symlink_metadata(&root) {
			Ok(_) => false,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
			Err(error) => {
				return Err(stencil_i18n::tr!(
					"daemon.cloud_back.inspect",
					root = stencil_i18n::Arg::display(&root.display()),
					error = stencil_i18n::Arg::display(&error),
				));
			},
		};
		if available
			&& optional(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])?
				.is_none()
		{
			return Ok((branch, root));
		}
	}
	Err(stencil_i18n::tr!("daemon.cloud_back.no_unused_branch_worktree_name").into_owned())
}

fn git_text(repo: &Repo, args: &[&str]) -> Result<String, String> {
	repo
		.git(args)
		.map(|out| out.trim().to_owned())
		.map_err(|e| e.to_string())
}

fn optional(repo: &Repo, args: &[&str]) -> Result<Option<String>, String> {
	match repo.git(args) {
		Ok(out) => Ok(Some(out.trim().to_owned()).filter(|s| !s.is_empty())),
		Err(GitError::Failed { code: Some(1), .. }) => Ok(None),
		Err(error) => Err(error.to_string()),
	}
}

/// Rebases a machine or original local directory onto its landed root.
///
/// Home-relative cloud paths and `/home/user` paths describe the same machine
/// directory. Outside checkouts, a sent pane keeps its original local
/// directory.
pub fn map_cwd(machine: &Machine, landed: &[PathBuf], cwd: &str) -> PathBuf {
	let path = Path::new(cwd);
	for (checkout, root) in machine.checkouts.iter().zip(landed) {
		let remote = home_relative(path)
			.zip(home_relative(Path::new(&checkout.dir)))
			.and_then(|(cwd, dir)| cwd.strip_prefix(dir).ok());
		if let Some(relative) = remote.or_else(|| path.strip_prefix(&checkout.root).ok()) {
			// `join("")` would add a trailing separator to the checkout root.
			return if relative.is_empty() {
				root.clone()
			} else {
				root.join(relative)
			};
		}
	}
	if let Some(pane) = machine.tab.panes.iter().find(|pane| pane.dir == cwd) {
		return pane.cwd.clone();
	}
	home_relative(path)
		.map_or_else(|| path.to_path_buf(), |relative| crate::session::home_dir().join(relative))
}

fn home_relative(path: &Path) -> Option<&Path> {
	path
		.strip_prefix("~")
		.or_else(|_| path.strip_prefix("/home/user"))
		.ok()
}

/// Rebuilds the saved split shape with each pane's current cloud directory
/// mapped to its landed checkout. Only unpacked conversation panes receive
/// a resume line; the others start ordinary login shells.
pub fn start_tab(
	machine: &Machine,
	landed: &[PathBuf],
	sessions: &BTreeMap<usize, String>,
) -> StartTab {
	let spec = machine
		.tab
		.layout
		.spec(machine.tab.name.clone(), &mut |n| Launch {
			cwd: Some(
				machine
					.tab
					.panes
					.get(n)
					.map_or_else(crate::session::home_dir, |pane| map_cwd(machine, landed, &pane.dir)),
			),
			..Launch::default()
		});
	StartTab {
		spec,
		typed: (0..machine.tab.panes.len())
			.map(|n| {
				sessions
					.get(&n)
					.and_then(|file| super::resume_line(Some(""), file))
			})
			.collect(),
		focus: machine.tab.focus,
		color: machine.tab.color,
	}
}

/// Streams a remote artifact through sequential 1 MiB file-hub requests.
pub fn download(
	client: &crate::daemon::client::Client,
	replies: &flume::Receiver<crate::files::client::Inbound>,
	remote: &str,
	local: &Path,
	cancel: &std::sync::atomic::AtomicBool,
	progress: &mut dyn FnMut(u64, u64),
) -> Result<(), String> {
	use std::{
		io::Write,
		sync::atomic::{AtomicU64, Ordering},
		time::{Duration, Instant},
	};

	use crate::files::{
		client::Inbound,
		wire::{Reply, Request},
	};
	static NEXT: AtomicU64 = AtomicU64::new(1);
	const CHUNK: u64 = 1024 * 1024;
	let mut file = fs::File::create(local).map_err(|e| {
		stencil_i18n::tr!(
			"daemon.cloud_back.create",
			local = stencil_i18n::Arg::display(&local.display()),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	let mut offset = 0u64;
	let mut size = None;
	loop {
		if cancel.load(Ordering::Relaxed) {
			return Err(stencil_i18n::tr!("daemon.cloud_back.bring_back_cancelled").into_owned());
		}
		let id = NEXT.fetch_add(1, Ordering::Relaxed);
		let start = offset;
		client.file(Request::Bytes { id, path: remote.into(), offset, len: CHUNK });
		let deadline = Instant::now() + Duration::from_secs(120);
		loop {
			if cancel.load(Ordering::Relaxed) {
				return Err(stencil_i18n::tr!("daemon.cloud_back.bring_back_cancelled").into_owned());
			}
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return Err(stencil_i18n::tr!(
					"daemon.cloud_back.timed_out_downloading",
					remote = stencil_i18n::Arg::display(&remote),
				));
			}
			let inbound = match replies.recv_timeout(remaining.min(Duration::from_millis(100))) {
				Ok(inbound) => inbound,
				Err(flume::RecvTimeoutError::Timeout) => continue,
				Err(flume::RecvTimeoutError::Disconnected) => {
					return Err(stencil_i18n::tr!(
						"daemon.cloud_back.connection_lost_downloading",
						remote = stencil_i18n::Arg::display(&remote),
					));
				},
			};
			match inbound {
				Inbound::Lost => {
					return Err(stencil_i18n::tr!(
						"daemon.cloud_back.connection_lost_downloading",
						remote = stencil_i18n::Arg::display(&remote),
					));
				},
				Inbound::Reply(Reply::Failed { id: answer, error }) if answer == id => {
					return Err(stencil_i18n::tr!(
						"daemon.cloud_back.download",
						remote = stencil_i18n::Arg::display(&remote),
						error = format!("{:?}", error),
					));
				},
				Inbound::Reply(Reply::Bytes { id: answer, offset: at, bytes, size: total, last })
					if answer == id =>
				{
					if at != offset
						|| size.is_some_and(|previous| previous != total)
						|| bytes.len() as u64 > total.saturating_sub(offset)
						|| offset.saturating_add(bytes.len() as u64) > start.saturating_add(CHUNK)
					{
						return Err(stencil_i18n::tr!(
							"daemon.cloud_back.inconsistent_byte_range_downloading",
							remote = stencil_i18n::Arg::display(&remote),
						));
					}
					size = Some(total);
					file.write_all(&bytes).map_err(|e| {
						stencil_i18n::tr!(
							"daemon.cloud_back.write",
							local = stencil_i18n::Arg::display(&local.display()),
							e = stencil_i18n::Arg::display(&e),
						)
					})?;
					offset += bytes.len() as u64;
					progress(offset, total);
					if last {
						if offset == total {
							return Ok(());
						}
						if offset == start {
							return Err(stencil_i18n::tr!(
								"daemon.cloud_back.no_bytes_received_downloading",
								remote = stencil_i18n::Arg::display(&remote),
							));
						}
						break;
					}
				},
				_ => {},
			}
		}
	}
}

/// A whole-tab return, with lifecycle disposal delayed until the local tab
/// exists.
#[derive(Clone)]
pub struct Order {
	/// Recorded machine and the tab's original local destinations.
	pub machine:  Machine,
	/// Provider used to resume and dispose of the sandbox.
	pub provider: super::provider::Provider,
	/// Current cloud pane identifiers in reading order.
	pub panes:    Vec<u64>,
	/// Local git executable and configuration.
	pub git:      GitConfig,
	/// Ignored-file patterns carried by the snapshots.
	pub include:  Vec<String>,
}

/// Progress and handoff events delivered to the window.
#[derive(Clone, Debug)]
pub enum Event {
	/// Human-readable progress for the cloud pill.
	Step(String),
	/// Number of omp panes still working; asks whether to wait.
	Busy(usize),
	/// Panes the window must end before packing their session files.
	End(Vec<super::job::Ended>),
	/// Local tab specification, ready to open before machine disposal.
	Ready(crate::session::hosts::StartTab),
	/// The local tab exists and machine disposal succeeded.
	Complete,
	/// Failure diagnostic; the cloud tab and record remain available.
	Failed(String),
	/// The user canceled the return.
	Canceled,
}

/// Background return job with window-mediated omp and layout handoffs.
#[derive(Debug)]
pub struct Job {
	name:    String,
	cancel:  std::sync::Arc<std::sync::atomic::AtomicBool>,
	events:  flume::Receiver<Event>,
	answers: flume::Sender<super::job::Answer>,
	finish:  flume::Sender<bool>,
}

impl Job {
	/// Starts a return worker, waking the window whenever it emits an event.
	///
	/// # Errors
	/// The worker thread could not start.
	pub fn start(order: Order, wake: stencil_thread::Wake) -> std::io::Result<Self> {
		let name = order.machine.name.clone();
		let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let flag = cancel.clone();
		let (tx, events) = flume::unbounded();
		let (answers, rx) = flume::unbounded();
		let (finish, finished) = flume::unbounded();
		stencil_thread::Builder::new("tern-cloud-back", stencil_thread::Qos::User).spawn(
			move || {
				let emit = |event| {
					let _ = tx.send(event);
					wake.wake();
				};
				match return_run(order, &flag, &rx, &finished, &emit) {
					Ok(()) => emit(Event::Complete),
					Err(_) if flag.load(std::sync::atomic::Ordering::Relaxed) => emit(Event::Canceled),
					Err(why) => emit(Event::Failed(why)),
				}
			},
		)?;
		Ok(Self { name, cancel, events, answers, finish })
	}

	/// The recorded machine's display name.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// Drains currently queued window events without blocking.
	pub fn poll(&self) -> Vec<Event> {
		self.events.try_iter().collect()
	}

	/// Answers the question about omp panes that are still working.
	pub fn answer(&self, answer: super::job::Answer) {
		let _ = self.answers.send(answer);
	}

	/// Confirms the local tab exists and chooses discard or keep paused.
	pub fn finish(&self, discard: bool) {
		let _ = self.finish.send(discard);
	}

	/// Requests cancellation without discarding the machine.
	pub fn cancel(&self) {
		self
			.cancel
			.store(true, std::sync::atomic::Ordering::Relaxed);
	}
}
impl Drop for Job {
	fn drop(&mut self) {
		self.cancel();
	}
}

fn return_run(
	mut order: Order,
	cancel: &std::sync::atomic::AtomicBool,
	answers: &flume::Receiver<super::job::Answer>,
	finished: &flume::Receiver<bool>,
	emit: &impl Fn(Event),
) -> Result<(), String> {
	use std::time::{Duration, Instant};

	use crate::daemon::{
		client::Update,
		remote,
		wire::{self, Events, Spawn},
	};
	let check = || {
		if cancel.load(std::sync::atomic::Ordering::Relaxed) {
			Err(stencil_i18n::tr!("daemon.cloud_back.bring_back_canceled").into_owned())
		} else {
			Ok(())
		}
	};
	check()?;
	// The machine is reached through the relay alone: it is not resumed
	// while the setting is off.
	remote::cloud_gate()?;
	emit(Event::Step(stencil_i18n::tr!("daemon.cloud_back.resuming_machine").into_owned()));
	if order
		.provider
		.client
		.get(&order.machine.sandbox)
		.map_err(|e| e.to_string())?
		.state
		== stencil_e2b::State::Paused
	{
		order
			.provider
			.client
			.connect(&order.machine.sandbox, u64::from(order.provider.pause_after_min) * 60)
			.map_err(|e| e.to_string())?;
	}
	let spec: remote::HostSpec = order.machine.host.parse().map_err(|e| {
		stencil_i18n::tr!("daemon.cloud_back.invalid_host", e = stencil_i18n::Arg::display(&e),)
	})?;
	let options =
		remote::Options { window: String::from(super::WORK_WINDOW), ..remote::Options::default() };
	let deadline = Instant::now() + Duration::from_secs(90);
	let (client, welcome) = loop {
		check()?;
		match remote::connect_with(&spec, &options) {
			Ok(connection) => break connection,
			Err(remote::ConnectError::Unreachable(_)) if Instant::now() < deadline => {
				std::thread::sleep(Duration::from_secs(1));
			},
			Err(error) => return Err(error.to_string()),
		}
	};
	let look = || {
		client.inspect().map_err(|e| {
			stencil_i18n::tr!("daemon.cloud_back.didn_answer", e = stencil_i18n::Arg::display(&e),)
		})
	};
	let collect = |listed: &wire::Inspect| -> Vec<(usize, super::job::Ended, bool)> {
		order
			.panes
			.iter()
			.enumerate()
			.filter_map(|(index, id)| {
				let pane = listed
					.panes
					.iter()
					.find(|p| p.pane == crate::session::hosts::native(*id))?;
				let file = pane.omp_session_file.clone()?;
				Some((
					index,
					super::job::Ended { pane: *id, file },
					pane.working || pane.quiet_ms < 2_000,
				))
			})
			.collect()
	};
	let mut listed = look()?;
	let mut omp = collect(&listed);
	let busy = omp.iter().filter(|(_, _, busy)| *busy).count();
	if busy > 0 {
		emit(Event::Busy(busy));
		let answer = loop {
			check()?;
			match answers.recv_timeout(Duration::from_secs(1)) {
				Ok(answer) => break answer,
				Err(flume::RecvTimeoutError::Timeout) => {},
				Err(_) => {
					return Err(
						stencil_i18n::tr!("daemon.cloud_back.bring_back_question_closed",).into_owned(),
					);
				},
			}
		};
		if answer == super::job::Answer::Wait {
			emit(Event::Step(stencil_i18n::tr!("daemon.cloud_back.waiting_omp_finish").into_owned()));
			while omp.iter().any(|(_, _, busy)| *busy) {
				check()?;
				std::thread::sleep(Duration::from_secs(1));
				listed = look()?;
				omp = collect(&listed);
			}
		}
	}
	for (index, id) in order.panes.iter().enumerate() {
		if let Some(pane) = listed
			.panes
			.iter()
			.find(|p| p.pane == crate::session::hosts::native(*id))
			&& let Some(sent) = order.machine.tab.panes.get_mut(index)
		{
			sent.dir.clone_from(&pane.cwd);
		}
	}
	let conversations = omp
		.iter()
		.map(|(pane, end, _)| super::pack::ConversationRequest {
			pane: *pane,
			file: end.file.clone(),
		})
		.collect();
	if !omp.is_empty() {
		emit(Event::End(omp.iter().map(|(_, end, _)| end.clone()).collect()));
		let deadline = Instant::now() + Duration::from_secs(30);
		loop {
			check()?;
			let listed = look()?;
			if omp.iter().all(|(_, end, _)| {
				listed
					.panes
					.iter()
					.find(|p| p.pane == crate::session::hosts::native(end.pane))
					.is_none_or(|p| p.omp_session_file.is_none())
			}) {
				break;
			}
			if Instant::now() >= deadline {
				return Err(
					stencil_i18n::tr!("daemon.cloud_back.omp_didn_end_time_try_bring",).into_owned(),
				);
			}
			std::thread::sleep(Duration::from_millis(200));
		}
	}
	emit(Event::Step(
		stencil_i18n::tr!("daemon.cloud_back.packing_checkouts_conversations",).into_owned(),
	));
	let local = super::capture::temp_dir()?;
	struct Temp(PathBuf);
	impl Drop for Temp {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}
	let _temp = Temp(local.clone());
	let remote_dir = format!(
		"/home/user/{}/back-{}-{}",
		super::JOB_DIR,
		std::process::id(),
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map_or_default(|d| d.as_nanos())
	);
	let request = super::pack::Request {
		checkouts: order
			.machine
			.checkouts
			.iter()
			.map(|c| super::pack::CheckoutRequest { dir: c.dir.clone(), head: c.sent.head.clone() })
			.collect(),
		conversations,
		include: order.include,
	};
	let json = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
	client
		.upload(&format!("{remote_dir}/request.json"), None, &mut json.as_slice(), &mut |_| {})
		.map_err(|e| e.to_string())?;
	let feed = client.subscribe(Events::PANE_EXITED);
	let pane = welcome.ids;
	client.start(Spawn {
		pane,
		cwd: String::from("~"),
		program: String::from(super::MACHINE_TERN),
		args: vec![String::from("cloud"), String::from("pack"), remote_dir.clone()],
		cols: 120,
		rows: 40,
		theme: None,
		keep_open: true,
		prompt: None,
		plugin: None,
		limits: None,
		reopens: None,
		folder_of: None,
	});
	loop {
		check()?;
		if let Some(wire::Event::PaneExited { pane: exited, status }) =
			feed.recv_timeout(Duration::from_secs(1))
			&& exited == pane
		{
			if status != 0 {
				let text = client
					.capture(pane, stencil_term::CaptureFormat::Text, stencil_term::Capture {
						scrollback: true,
						surfaces:   false,
					})
					.unwrap_or_default();
				return Err(stencil_i18n::tr!(
					"daemon.cloud_back.packing_failed",
					status = stencil_i18n::Arg::display(&status),
					trim = stencil_i18n::Arg::display(&text.trim()),
				));
			}
			break;
		}
		for update in client.updates() {
			match update {
				Update::Lost => {
					return Err(stencil_i18n::tr!("daemon.cloud_back.connection_lost",).into_owned());
				},
				Update::Failed { pane: failed, error, .. } if failed == pane => return Err(error),
				_ => {},
			}
		}
	}
	client.kill(pane);
	let (tx, replies) = flume::unbounded();
	client.set_files(Some(std::sync::Arc::new(move |reply| {
		let _ = tx.send(reply);
	})));
	let download_file = |name: &str| -> Result<(), String> {
		if Path::new(name).components().count() != 1 || name == "." || name == ".." {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_back.invalid_artifact_name",
				name = stencil_i18n::Arg::display(&name),
			));
		}
		download(
			&client,
			&replies,
			&format!("{remote_dir}/{name}"),
			&local.join(name),
			cancel,
			&mut |done, size| {
				emit(Event::Step(stencil_i18n::tr!(
					"daemon.cloud_back.downloading_mb",
					name = stencil_i18n::Arg::display(&name),
					value_1 = stencil_i18n::Arg::display(&(done / 1_000_000)),
					value_2 = stencil_i18n::Arg::display(&(size / 1_000_000)),
				)));
			},
		)
	};
	download_file("back.json")?;
	let back: super::pack::Back =
		serde_json::from_slice(&std::fs::read(local.join("back.json")).map_err(|e| e.to_string())?)
			.map_err(|e| {
			stencil_i18n::tr!(
				"daemon.cloud_back.invalid_return_manifest",
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
	for checkout in &back.checkouts {
		download_file(&checkout.bundle)?;
	}
	for conversation in &back.conversations {
		download_file(&conversation.archive)?;
	}
	check()?;
	emit(Event::Step(
		stencil_i18n::tr!("daemon.cloud_back.restoring_checkouts_locally",).into_owned(),
	));
	let landed = integrate(&order.machine, &back, &local, order.git)?;
	let mut sessions = std::collections::BTreeMap::new();
	for conversation in &back.conversations {
		check()?;
		let pane = order
			.machine
			.tab
			.panes
			.get(conversation.pane)
			.ok_or_else(|| {
				stencil_i18n::tr!("daemon.cloud_back.conversation_names_unknown_pane",).into_owned()
			})?;
		let cwd = map_cwd(&order.machine, &landed, &pane.dir);
		let mut omp = crate::omp::command().ok_or_else(|| {
			stencil_i18n::tr!("daemon.cloud_back.omp_isn_installed_computer",).into_owned()
		})?;
		let output = omp
			.arg("session")
			.arg("unpack")
			.arg(local.join(&conversation.archive))
			.arg("--cwd")
			.arg(&cwd)
			.output()
			.map_err(|e| {
				stencil_i18n::tr!(
					"daemon.cloud_back.unpack_omp_conversation",
					e = stencil_i18n::Arg::display(&e),
				)
			})?;
		if !output.status.success() {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_back.omp_session_unpack_failed",
				value_1 = stencil_i18n::Arg::display(&(String::from_utf8_lossy(&output.stderr).trim())),
			));
		}
		let file = String::from_utf8(output.stdout)
			.map_err(|e| e.to_string())?
			.trim()
			.to_owned();
		if file.is_empty() {
			return Err(
				stencil_i18n::tr!("daemon.cloud_back.omp_session_unpack_returned_no_session",)
					.into_owned(),
			);
		}
		if super::resume_line(Some(""), &file).is_none() {
			return Err(stencil_i18n::tr!(
				"daemon.cloud_back.doesn_know_how_shell_quotes_resume",
				file = stencil_i18n::Arg::display(&file),
			));
		}
		sessions.insert(conversation.pane, file);
	}
	emit(Event::Ready(start_tab(&order.machine, &landed, &sessions)));
	let discard = loop {
		check()?;
		match finished.recv_timeout(Duration::from_secs(1)) {
			Ok(discard) => break discard,
			Err(flume::RecvTimeoutError::Timeout) => {},
			Err(_) => {
				return Err(stencil_i18n::tr!("daemon.cloud_back.local_tab_opened").into_owned());
			},
		}
	};
	match disposition(discard) {
		Disposition::Discard => order
			.provider
			.client
			.kill(&order.machine.sandbox)
			.map_err(|e| e.to_string())?,
		Disposition::KeepPaused => order
			.provider
			.client
			.pause(&order.machine.sandbox)
			.map_err(|e| e.to_string())?,
	}
	client.detach();
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::process::Command;

	use super::*;
	use crate::{
		cloud::{
			machines::{ProviderId, SentCheckout, SentPane, SentTab},
			tab::Layout,
		},
		layout::{Axis, Dir},
		session::TabColor,
	};

	#[test]
	fn only_an_exact_sent_state_reuses_the_original() {
		let sent = Snapshot {
			branch:   Some("main"),
			head:     Some("head"),
			index:    "index",
			worktree: "worktree",
		};
		assert_eq!(landing_disposition(sent, sent), Landing::Original);
		for changed in [
			Snapshot { branch: Some("other"), ..sent },
			Snapshot { branch: None, ..sent },
			Snapshot { head: Some("new"), ..sent },
			Snapshot { head: None, ..sent },
			Snapshot { index: "new", ..sent },
			Snapshot { worktree: "new", ..sent },
		] {
			assert_eq!(landing_disposition(sent, changed), Landing::Worktree);
		}
		let detached = Snapshot { branch: None, ..sent };
		assert_eq!(landing_disposition(detached, detached), Landing::Original);
	}

	#[test]
	fn returned_machine_is_discarded_only_when_requested() {
		assert_eq!(disposition(true), Disposition::Discard);
		assert_eq!(disposition(false), Disposition::KeepPaused);
	}

	#[test]
	fn availability_requires_every_prerequisite() {
		use TabAvailability::{Missing, Recorded, Unrecorded};
		assert!(unavailable(false, Recorded).is_none());
		for (running, tab) in [(true, Recorded), (false, Missing), (false, Unrecorded)] {
			assert!(unavailable(running, tab).is_some());
		}
		assert_eq!(unavailable(true, Missing), unavailable(true, Recorded));
	}

	fn command(root: &Path, args: &[&str]) -> String {
		let output = Command::new("git")
			.arg("-C")
			.arg(root)
			.args([
				"-c",
				"user.name=Tern",
				"-c",
				"user.email=tern@example.invalid",
				"-c",
				"commit.gpgsign=false",
			])
			.args(args)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
			.output()
			.unwrap();
		assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	fn sent(checkout: &super::super::manifest::Checkout) -> Sent {
		Sent {
			branch:   checkout.branch.clone(),
			head:     checkout.head.clone().unwrap(),
			index:    checkout.index.clone(),
			worktree: checkout.worktree.clone(),
		}
	}

	fn machine(root: PathBuf, sent: Sent) -> Machine {
		Machine {
			provider:  ProviderId::Stencil,
			sandbox:   String::from("sandbox"),
			host:      String::from("machine"),
			name:      String::from("project"),
			checkouts: vec![SentCheckout {
				root: root.clone(),
				dir: String::from("~/work/project"),
				sent,
			}],
			tab:       SentTab {
				name:   Some(String::from("My tab")),
				color:  Some(TabColor::Purple),
				layout: Layout::Pane(0),
				focus:  0,
				panes:  vec![SentPane {
					cwd:          root,
					dir:          String::from("~/work/project"),
					conversation: None,
					local_file:   None,
					remote_file:  None,
				}],
			},
		}
	}

	struct Fixture {
		_dir:    tempfile::TempDir,
		machine: Machine,
		back:    pack::Back,
		job:     PathBuf,
	}

	impl Fixture {
		fn new(detached: bool) -> Self {
			let dir = tempfile::tempdir().unwrap();
			let root = dir.path().join("project");
			let remote = dir.path().join("remote");
			let job = dir.path().join("job");
			for path in [&root, &remote, &job] {
				fs::create_dir(path).unwrap();
			}
			command(&root, &["init", "--initial-branch=main"]);
			fs::write(root.join(".gitignore"), "secrets/\n").unwrap();
			fs::write(root.join("tracked"), "base").unwrap();
			command(&root, &["add", "--all"]);
			command(&root, &["commit", "-m", "base"]);
			if detached {
				command(&root, &["checkout", "--detach"]);
			}
			let root = Repo::open(&root, GitConfig::default()).unwrap().root;
			fs::write(root.join("tracked"), "sent staged").unwrap();
			command(&root, &["add", "tracked"]);
			fs::write(root.join("tracked"), "sent unstaged").unwrap();
			fs::write(root.join("sent-only.txt"), "sent untracked").unwrap();
			fs::create_dir(root.join("secrets")).unwrap();
			fs::write(root.join("secrets/api[1].key"), "sent secret").unwrap();
			let include = vec![String::from("secrets/*.key")];
			let mut capture = Capture::new(&root, &include, GitConfig::default()).unwrap();
			let original = sent(&capture.checkout);
			let bundle = capture.bundle(true).unwrap();
			command(&remote, &["init", "--initial-branch=main"]);
			command(&remote, &["fetch", bundle.to_str().unwrap(), "refs/tern/cloud:refs/tern/cloud"]);
			command(&remote, &["update-ref", "refs/heads/main", &original.head]);
			command(&remote, &["read-tree", "--reset", "-u", &original.worktree]);
			command(&remote, &["read-tree", &original.index]);
			command(&remote, &["add", "tracked"]);
			command(&remote, &["commit", "-m", "cloud commit"]);
			fs::write(remote.join("tracked"), "cloud staged").unwrap();
			command(&remote, &["add", "tracked"]);
			fs::write(remote.join("tracked"), "cloud unstaged").unwrap();
			fs::write(remote.join("cloud-only.txt"), "cloud untracked").unwrap();
			fs::create_dir_all(remote.join("secrets")).unwrap();
			fs::write(remote.join("secrets/api[1].key"), "cloud secret").unwrap();
			fs::write(remote.join("secrets/new.key"), "new cloud secret").unwrap();
			let cloud = Capture::new(&remote, &include, GitConfig::default()).unwrap();
			command(&remote, &["update-ref", BACK_REF, &cloud.checkout.worktree]);
			let bundle = String::from("cloud-0.bundle");
			command(&remote, &[
				"bundle",
				"create",
				job.join(&bundle).to_str().unwrap(),
				BACK_REF,
				&format!("^{}", original.head),
			]);
			let back = pack::Back {
				checkouts:     vec![pack::Checkout {
					dir: String::from("~/work/project"),
					branch: cloud.checkout.branch.clone(),
					head: cloud.checkout.head.clone().unwrap(),
					index: cloud.checkout.index.clone(),
					worktree: cloud.checkout.worktree.clone(),
					bundle,
				}],
				conversations: Vec::new(),
			};
			Self { _dir: dir, machine: machine(root, original), back, job }
		}

		fn assert_cloud(&self, root: &Path) {
			assert_eq!(command(root, &["rev-parse", "HEAD"]), self.back.checkouts[0].head);
			assert_eq!(command(root, &["show", "HEAD:tracked"]), "sent unstaged");
			assert_eq!(command(root, &["show", ":tracked"]), "cloud staged");
			assert_eq!(fs::read_to_string(root.join("tracked")).unwrap(), "cloud unstaged");
			assert_eq!(fs::read_to_string(root.join("cloud-only.txt")).unwrap(), "cloud untracked");
			assert_eq!(fs::read_to_string(root.join("sent-only.txt")).unwrap(), "sent untracked");
			assert_eq!(fs::read_to_string(root.join("secrets/api[1].key")).unwrap(), "cloud secret");
			assert_eq!(fs::read_to_string(root.join("secrets/new.key")).unwrap(), "new cloud secret");
			assert!(command(root, &["ls-files", "secrets/api[1].key"]).is_empty());
			assert_eq!(command(root, &["diff", "--cached", "--name-only"]), "tracked");
			assert!(command(root, &["status", "--porcelain"]).contains("?? cloud-only.txt"));
		}
	}

	#[test]
	fn unchanged_checkout_restores_commits_staging_and_untracked_files_in_place() {
		let mut fixture = Fixture::new(false);
		let root = fixture.machine.checkouts[0].root.clone();
		// Different synthetic commit ids must still compare equal by trees.
		let state = &mut fixture.machine.checkouts[0].sent;
		let index = command(&root, &["rev-parse", &format!("{}^{{tree}}", state.index)]);
		let worktree = command(&root, &["rev-parse", &format!("{}^{{tree}}", state.worktree)]);
		state.index = command(&root, &[
			"commit-tree",
			&index,
			"-p",
			&state.head,
			"-m",
			"earlier index snapshot",
		]);
		state.worktree = command(&root, &[
			"commit-tree",
			&worktree,
			"-p",
			&state.index,
			"-m",
			"earlier worktree snapshot",
		]);
		let landed =
			integrate(&fixture.machine, &fixture.back, &fixture.job, GitConfig::default()).unwrap();
		assert_eq!(landed, std::slice::from_ref(&root));
		assert_eq!(command(&root, &["symbolic-ref", "--short", "HEAD"]), "main");
		fixture.assert_cloud(&root);
	}

	#[test]
	fn detached_unchanged_checkout_stays_detached() {
		let fixture = Fixture::new(true);
		let root = fixture.machine.checkouts[0].root.clone();
		let landed =
			integrate(&fixture.machine, &fixture.back, &fixture.job, GitConfig::default()).unwrap();
		assert_eq!(landed, std::slice::from_ref(&root));
		let repo = Repo::open(&root, GitConfig::default()).unwrap();
		assert!(
			optional(&repo, &["symbolic-ref", "--quiet", "HEAD"])
				.unwrap()
				.is_none()
		);
		fixture.assert_cloud(&root);
	}

	#[test]
	fn changed_custom_ignored_file_preserves_original_and_uses_unique_worktree() {
		let fixture = Fixture::new(false);
		let root = &fixture.machine.checkouts[0].root;
		fs::write(root.join("secrets/api[1].key"), "new local secret").unwrap();
		let head = command(root, &["rev-parse", "HEAD"]);
		let index = command(root, &["write-tree"]);
		let status = command(root, &["status", "--porcelain"]);
		let existing = root.with_file_name("project-cloud");
		fs::create_dir(&existing).unwrap();
		fs::write(existing.join("keep"), "existing folder").unwrap();
		command(root, &["branch", "main-cloud"]);
		let landed =
			integrate(&fixture.machine, &fixture.back, &fixture.job, GitConfig::default()).unwrap();
		assert_eq!(landed, [root.with_file_name("project-cloud-2")]);
		assert_eq!(command(root, &["rev-parse", "HEAD"]), head);
		assert_eq!(command(root, &["write-tree"]), index);
		assert_eq!(command(root, &["status", "--porcelain"]), status);
		assert_eq!(command(root, &["symbolic-ref", "--short", "HEAD"]), "main");
		assert_eq!(fs::read_to_string(root.join("tracked")).unwrap(), "sent unstaged");
		assert_eq!(fs::read_to_string(root.join("secrets/api[1].key")).unwrap(), "new local secret");
		assert_eq!(fs::read_to_string(existing.join("keep")).unwrap(), "existing folder");
		assert_eq!(command(&landed[0], &["symbolic-ref", "--short", "HEAD"]), "main-cloud-2");
		fixture.assert_cloud(&landed[0]);
	}

	#[test]
	fn newly_returned_ignored_file_cannot_overwrite_new_local_work() {
		let fixture = Fixture::new(false);
		let root = &fixture.machine.checkouts[0].root;
		fs::write(root.join("secrets/new.key"), "new local secret").unwrap();
		let landed =
			integrate(&fixture.machine, &fixture.back, &fixture.job, GitConfig::default()).unwrap();
		assert_ne!(&landed[0], root);
		assert_eq!(command(root, &["rev-parse", "HEAD"]), fixture.machine.checkouts[0].sent.head);
		assert_eq!(command(root, &["show", ":tracked"]), "sent staged");
		assert_eq!(fs::read_to_string(root.join("secrets/new.key")).unwrap(), "new local secret");
		fixture.assert_cloud(&landed[0]);
	}

	fn split_machine() -> Machine {
		let mut machine = machine(PathBuf::from("/local/project"), Sent {
			branch:   Some(String::from("main")),
			head:     String::from("head"),
			index:    String::from("index"),
			worktree: String::from("worktree"),
		});
		machine.checkouts.push(SentCheckout {
			root: PathBuf::from("/local/other"),
			dir:  String::from("~/other"),
			sent: machine.checkouts[0].sent.clone(),
		});
		let pane = machine.tab.panes[0].clone();
		machine.tab.panes[0].dir = String::from("/home/user/work/project/new/subdir");
		machine.tab.panes.push(SentPane {
			cwd: PathBuf::from("/local/other/old"),
			dir: String::from("~/other/current"),
			..pane.clone()
		});
		machine.tab.panes.push(SentPane {
			cwd: PathBuf::from("/outside/repositories"),
			dir: String::from("/home/user"),
			..pane
		});
		machine.tab.layout = Layout::Split {
			axis:  Axis::Row,
			ratio: 0.4,
			a:     Box::new(Layout::Pane(0)),
			b:     Box::new(Layout::Split {
				axis:  Axis::Column,
				ratio: 0.7,
				a:     Box::new(Layout::Pane(1)),
				b:     Box::new(Layout::Pane(2)),
			}),
		};
		machine.tab.focus = 2;
		machine
	}

	#[test]
	fn cwd_mapping_matches_path_components_and_every_checkout() {
		let machine = split_machine();
		let landed = [PathBuf::from("/landed/project-cloud"), PathBuf::from("/landed/other")];
		for cwd in ["~/work/project/src", "/home/user/work/project/src", "/local/project/src"] {
			assert_eq!(map_cwd(&machine, &landed, cwd), landed[0].join("src"));
		}
		// The checkout root itself maps to the landed root, with no trailing
		// separator.
		assert_eq!(map_cwd(&machine, &landed, "~/work/project").as_os_str(), landed[0].as_os_str());
		assert_eq!(map_cwd(&machine, &landed, "~/other/current"), landed[1].join("current"));
		assert_eq!(map_cwd(&machine, &landed, "/home/user"), PathBuf::from("/outside/repositories"));
		assert_eq!(
			map_cwd(&machine, &landed, "/home/user/work/project-neighbor/src"),
			crate::session::home_dir().join("work/project-neighbor/src")
		);
		assert_eq!(map_cwd(&machine, &landed, "/unrelated/place"), PathBuf::from("/unrelated/place"));
	}

	#[test]
	fn tab_restores_nested_splits_current_directories_focus_and_resume_panes() {
		let machine = split_machine();
		let landed = [PathBuf::from("/landed/project-cloud"), PathBuf::from("/landed/other")];
		let file = String::from("/sessions/it's a session.jsonl");
		let sessions = BTreeMap::from([(1, file.clone())]);
		let tab = start_tab(&machine, &landed, &sessions);
		assert_eq!(tab.spec.name, machine.tab.name);
		assert_eq!(tab.spec.split, Some(Dir::Right));
		assert_eq!(tab.spec.ratio, Some(0.4));
		let (left, right) = *tab.spec.sides.unwrap();
		assert_eq!(left.launch.cwd, Some(landed[0].join("new/subdir")));
		assert!(left.launch.command.is_none());
		assert_eq!(right.split, Some(Dir::Down));
		assert_eq!(right.ratio, Some(0.7));
		let (top, bottom) = *right.sides.unwrap();
		assert_eq!(top.launch.cwd, Some(landed[1].join("current")));
		assert_eq!(bottom.launch.cwd, Some(PathBuf::from("/outside/repositories")));
		assert_eq!(tab.typed, [None, super::super::resume_line(Some(""), &file), None]);
		assert_eq!(tab.focus, 2);
		assert_eq!(tab.color, Some(TabColor::Purple));
	}
}

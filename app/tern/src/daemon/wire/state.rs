//! Handoff and persisted daemon state, plus pane routing.

use super::*;

/// The first bytes of a daemon state file a build before the log wrote
/// ([`State::decode`]).
pub(super) const STATE_MAGIC: &[u8; 4] = b"TDS8";

/// The first bytes of a handoff file ([`Handoff::encode`]).
pub(super) const HANDOFF_MAGIC: &[u8; 4] = b"TDH1";

/// What a daemon replacing itself ([`Request::Upgrade`]) hands the build
/// after it.
///
/// In place ([`Handover::InPlace`]) the file is the magic `TDH1`,
/// then a `tern.daemon.Handoff`, and the descriptors stay open across the
/// `exec`, each field naming one by number. To a successor process
/// ([`Handover::Successor`]) the same bytes go over a socket after the
/// descriptors, each field naming one by its place among them.
#[derive(Clone, Debug, PartialEq)]
pub struct Handoff {
	/// The daemon's state, every scrollback whole.
	pub state:      State,
	/// Each pane's program, by [`PaneState::pane`].
	pub panes:      Vec<HandoffPane>,
	/// The listening socket.
	pub listener:   i32,
	/// The socket's lock file, still locked.
	pub lock:       i32,
	/// The lines of scrollback each pane keeps.
	pub scrollback: u64,
	/// The soft open-file limit programs get
	/// (`stencil_os::open_files::inherited`): the one the daemon found
	/// before it raised its own, which the `exec` keeps. `None` when none
	/// was recorded, or from a build before it.
	pub open_files: Option<u64>,
	/// The plugins' `tern.process.run` children, running or ended with no
	/// plugin VM there to hear it.
	pub children:   Vec<HandoffChild>,
}

/// A plugin's `tern.process.run` child as it crosses the `exec` of a
/// [`Handoff`]: running (its pipes, still open, and the time left before
/// its `timeout_ms`) or, with a `status`, ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffChild {
	/// The plugin that started it.
	pub plugin:      String,
	/// Its process: the daemon's child (in place, still while it runs).
	pub pid:         u32,
	/// The read end of its standard output's pipe, while it runs.
	pub stdout:      Option<i32>,
	/// The read end of its standard error's pipe, while it runs.
	pub stderr:      Option<i32>,
	/// Milliseconds left before its `timeout_ms` kills it.
	pub timeout_ms:  Option<u64>,
	/// The last bytes it wrote to standard output.
	pub stdout_tail: Bytes,
	/// The last bytes it wrote to standard error.
	pub stderr_tail: Bytes,
	/// Its exit status once it ended (`None`: it runs).
	pub status:      Option<i32>,
	/// Whether its `timeout_ms` killed it.
	pub timed_out:   bool,
}

/// A pane's program as it crosses the `exec` of a [`Handoff`].
#[derive(Clone, PartialEq, Eq)]
pub struct HandoffPane {
	/// The pane.
	pub pane:         u64,
	/// The pseudoterminal's controlling side.
	pub master:       i32,
	/// The program's process: the daemon's child (in place, still).
	pub pid:          u32,
	/// The window key whose windows show it.
	pub window:       String,
	/// Per-pane OSC 7577 authentication token, kept across a daemon upgrade so
	/// still-running processes on this PTY can keep reporting.
	pub resume_token: Option<String>,
}

impl std::fmt::Debug for HandoffPane {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("HandoffPane")
			.field("pane", &self.pane)
			.field("master", &self.master)
			.field("pid", &self.pid)
			.field("window", &self.window)
			.field("resume_token", &self.resume_token.as_ref().map(|_| "<redacted>"))
			.finish()
	}
}

impl Handoff {
	/// Every descriptor it names, in one fixed order: the lock, the
	/// listener, each pane's master, each running child's standard output
	/// then error.
	pub fn descriptors(&self) -> impl Iterator<Item = i32> + '_ {
		[self.lock, self.listener]
			.into_iter()
			.chain(self.panes.iter().map(|p| p.master))
			.chain(
				self
					.children
					.iter()
					.flat_map(|c| [c.stdout, c.stderr])
					.flatten(),
			)
	}

	/// Each descriptor field, in [`Handoff::descriptors`]' order: to name
	/// them otherwise (a successor process numbers them by their place
	/// among those passed).
	pub fn descriptors_mut(&mut self) -> impl Iterator<Item = &mut i32> {
		[&mut self.lock, &mut self.listener]
			.into_iter()
			.chain(self.panes.iter_mut().map(|p| &mut p.master))
			.chain(
				self
					.children
					.iter_mut()
					.flat_map(|c| [c.stdout.as_mut(), c.stderr.as_mut()])
					.flatten(),
			)
	}

	/// The handoff file's bytes.
	pub fn encode(&self) -> Vec<u8> {
		let children: usize = self
			.children
			.iter()
			.map(|c| 64 + c.plugin.len() + c.stdout_tail.len() + c.stderr_tail.len())
			.sum();
		let mut out = Vec::with_capacity(self.state.size() + 64 * self.panes.len() + children);
		out.extend_from_slice(HANDOFF_MAGIC);
		pb::Handoff {
			state:      Some(pb::State::from(&self.state)),
			panes:      self
				.panes
				.iter()
				.map(|p| pb::HandoffPane {
					pane:         p.pane,
					master:       p.master,
					pid:          p.pid,
					window:       p.window.clone(),
					resume_token: p.resume_token.clone(),
				})
				.collect(),
			listener:   self.listener,
			lock:       self.lock,
			scrollback: self.scrollback,
			open_files: self.open_files,
			children:   self
				.children
				.iter()
				.map(|c| pb::HandoffChild {
					plugin:      c.plugin.clone(),
					pid:         c.pid,
					stdout:      c.stdout,
					stderr:      c.stderr,
					timeout_ms:  c.timeout_ms,
					stdout_tail: c.stdout_tail.clone(),
					stderr_tail: c.stderr_tail.clone(),
					status:      c.status,
					timed_out:   c.timed_out,
				})
				.collect(),
		}
		.encode(&mut out)
		.expect("a Vec has room for any message");
		out
	}

	/// Reads a handoff file's bytes.
	///
	/// # Errors
	/// When they are not a handoff file.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		let Some((HANDOFF_MAGIC, rest)) = bytes.split_first_chunk::<4>() else {
			return Err(DecodeError::Malformed);
		};
		let pb = pb::Handoff::decode(rest).map_err(|_| DecodeError::Malformed)?;
		Ok(Self {
			state:      pb.state.ok_or(DecodeError::Malformed)?.try_into()?,
			panes:      pb
				.panes
				.into_iter()
				.map(|p| HandoffPane {
					pane:         p.pane,
					master:       p.master,
					pid:          p.pid,
					window:       p.window,
					resume_token: p.resume_token,
				})
				.collect(),
			listener:   pb.listener,
			lock:       pb.lock,
			scrollback: pb.scrollback,
			open_files: pb.open_files,
			children:   pb
				.children
				.into_iter()
				.map(|c| HandoffChild {
					plugin:      c.plugin,
					pid:         c.pid,
					stdout:      c.stdout,
					stderr:      c.stderr,
					timeout_ms:  c.timeout_ms,
					stdout_tail: c.stdout_tail,
					stderr_tail: c.stderr_tail,
					status:      c.status,
					timed_out:   c.timed_out,
				})
				.collect(),
		})
	}
}

/// Bytes [`State::size`] allows per pane besides its strings, screen and
/// scrollback (numbers, length prefixes, a short identity chain).
pub(super) const PANE_FRAMING: usize = 256;

/// What the daemon keeps on disk so that a daemon started after it ended
/// can offer its sessions again.
///
/// The next id block, each window key's structure, the theme, the surface
/// settings and every pane with its screen and scrollback as a welcome
/// would send them. The state file (`daemon/state/file.rs`) appends each
/// save to a log; builds before wrote it whole, as the magic `TDS8` and
/// then a `tern.daemon.State` ([`State::decode`]).
#[derive(Clone, Debug, PartialEq)]
pub struct State {
	/// The next window's id block (past every saved id).
	pub next_block: u64,
	/// The structure the last window of each window key sent (JSON), by
	/// key (empty: the first window).
	pub layouts:    BTreeMap<String, String>,
	/// The colors programs had.
	pub theme:      Theme,
	/// What the last window said about surfaces, lenses and completion
	/// ([`Request::Surfaces`]): the restored panes' environment. `None` in
	/// files from before it was kept.
	pub surfaces:   Option<SurfaceEnv>,
	/// Every pane.
	pub panes:      Vec<PaneState>,
	/// What each device's window showing every window showed last: its next
	/// one opens there. Empty in files from before it was kept.
	pub showing:    HashMap<Actor, Showing>,
}

/// What a window showing every window (a phone's) showed when it last
/// published. No window key's structure keeps it, and a phone keeps none of
/// its own: a relaunched one is welcomed with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Showing {
	/// The session.
	pub space:  u64,
	/// Its tab.
	pub active: Option<u64>,
	/// The tab each session showed last: `(session, tab)`.
	pub recent: Vec<(u64, u64)>,
}

/// One pane in a [`State`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneState {
	/// The pane.
	pub pane:               u64,
	/// The program it ran (a restart runs it again: as a login shell, or
	/// relaunching the omp session it had).
	pub program:            String,
	/// The program's arguments (an agent pane's login shell `-c` command).
	pub args:               Vec<String>,
	/// The session file the omp it runs reported (`omp_session_file`), which
	/// a restart resumes: its program's, or the command its shell was
	/// running or that ended without its user quitting it (`cut_off`; older
	/// daemons kept a shell's after any end).
	pub omp_session_file:   Option<String>,
	/// The `<agent>:<session>` the `tern acp` chat it runs reported
	/// (`tern_acp_session`), which a restart resumes with `tern acp`.
	pub acp_session:        Option<String>,
	/// The command line its shell was running (`OSC 133;C`), which a
	/// restart runs again at the new shell's first prompt when it is
	/// restartable (`state::restartable`).
	pub command:            Option<String>,
	/// `command` ended without its user quitting it (`state::quit`: a
	/// shutdown's SIGTERM, a crash) and its shell sat at its prompt since: a
	/// restart brings it back, with the chat it reported, as though it still
	/// ran.
	pub cut_off:            bool,
	/// Accepted OSC 7577 program resume records for this pane, newest last.
	pub resume:             Vec<ResumeRecord>,
	/// Unix milliseconds when this pane state was snapshotted, used to check
	/// the shutdown grace window for recently-exited resume owners.
	pub saved_at_ms:        Option<u64>,
	/// It sleeps: a restart keeps it asleep instead of running its program.
	pub hibernated:         bool,
	/// It is pinned awake: hibernation passes it by.
	pub keep_awake:         bool,
	/// The path of its hibernated surface snapshot on disk.
	pub hibernate_snapshot: Option<String>,
	/// The unsent prompt draft it had when it went to sleep.
	pub hibernate_draft:    Option<String>,
	/// Its working directory: the last one its shell reported, else where
	/// it started.
	pub cwd:                String,
	/// Pixel width of its grid (0: never reported).
	pub width:              u16,
	/// Pixel height of its grid (0: never reported).
	pub height:             u16,
	/// Who started it.
	pub identity:           Identity,
	/// Columns.
	pub cols:               u16,
	/// Rows.
	pub rows:               u16,
	/// Its program's exit status, if it had exited.
	pub exited:             Option<i32>,
	/// It stays after its program exits.
	pub keep_open:          bool,
	/// Its native prompt style ([`Spawn::prompt`]), kept when it restarts.
	pub prompt:             Option<PromptStyle>,
	/// Its screen (`stencil_term::Screen::save`).
	pub screen:             Bytes,
	/// Its scrollback at `cols` (`stencil_term::Screen::save_history`; empty:
	/// none).
	pub history:            Bytes,
	/// The plugin block type it runs instead of a program, with its state.
	pub plugin:             Option<PluginLaunch>,
	/// Its tab's resource ceilings it was started with ([`Spawn::limits`]),
	/// kept when it restarts.
	pub limits:             Option<TabLimits>,
}

/// One accepted OSC 7577 program resume record persisted on a [`PaneState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeRecord {
	/// Owning process id.
	pub pid:           u32,
	/// Resume command and arguments (`argv[0]` is a bare non-`-` name or an
	/// absolute path).
	pub argv:          Vec<String>,
	/// Explicit absolute working directory from the report's `cwd` key, if any.
	pub cwd:           Option<String>,
	/// Working directory of the owning process read from the OS at acceptance.
	pub process_cwd:   Option<String>,
	/// Whether the owning process was the first process on the pseudoterminal.
	pub first_process: bool,
	/// Ancestor pids up to the pane's initial child, for preferring ancestors
	/// over descendants when selecting a record on restore.
	pub ancestors:     Vec<u32>,
	/// OS user identity (`uid:<euid>` / `sid:<SID>`) that accepted the report.
	pub user:          String,
	/// OS process start stamp at acceptance to detect pid reuse.
	pub started:       Option<u64>,
	/// Unix milliseconds when the owning process was first observed dead;
	/// `None` while still running.
	pub exited_at_ms:  Option<u64>,
}

impl State {
	/// Reads a state file a build before the log wrote whole: `TDS8`, or
	/// the encoding before it (`legacy::state_v7`).
	///
	/// # Errors
	/// When they are not a state file of either format.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		let _span = tracing::debug_span!("daemon_state_decode", bytes = bytes.len()).entered();
		match bytes.split_first_chunk::<4>() {
			Some((STATE_MAGIC, rest)) => pb::State::decode(rest)
				.map_err(|_| DecodeError::Malformed)?
				.try_into(),
			Some((legacy::STATE_MAGIC_V7, _)) => legacy::state_v7(bytes),
			_ => Err(DecodeError::Malformed),
		}
	}

	/// About how many bytes the state takes encoded whole (for caps and
	/// capacity).
	pub fn size(&self) -> usize {
		let panes: usize = self
			.panes
			.iter()
			.map(|p| {
				let args: usize = p.args.iter().map(String::len).sum();
				let file = p.omp_session_file.as_ref().map_or_default(String::len);
				let acp = p.acp_session.as_ref().map_or_default(String::len);
				let command = p.command.as_ref().map_or_default(String::len);
				let snapshot = p.hibernate_snapshot.as_ref().map_or_default(String::len);
				let draft = p.hibernate_draft.as_ref().map_or_default(String::len);
				let resume: usize = p
					.resume
					.iter()
					.map(|r| {
						64 + r.argv.iter().map(String::len).sum::<usize>()
							+ r.cwd.as_ref().map_or_default(String::len)
							+ r.process_cwd.as_ref().map_or_default(String::len)
							+ r.user.len()
							+ r.ancestors.len() * 4
					})
					.sum();
				PANE_FRAMING
					+ p.program.len()
					+ args
					+ file
					+ acp
					+ command
					+ snapshot
					+ draft
					+ resume
					+ p.cwd.len()
					+ p.screen.len()
					+ p.history.len()
			})
			.sum();
		let layouts: usize = self.layouts.iter().map(|(k, v)| k.len() + v.len()).sum();
		let showing: usize = self
			.showing
			.iter()
			.map(|(who, s)| 48 + who.principal.len() + who.user.len() + s.recent.len() * 24)
			.sum();
		PANE_FRAMING + layouts + theme_size(&self.theme) + panes + showing
	}
}

/// About how many bytes a [`Theme`] takes on the wire: its palette and six
/// `fixed32` colors with their tags.
pub(super) const fn theme_size(theme: &Theme) -> usize {
	theme.palette.len() * 3 + 6 * 5 + 4
}

/// A stream of its own for some replies, so that they never wait behind
/// others on a network link ([`Reply::route`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Route {
	/// A pane's snapshot, output, exit, failure and keep-open.
	Pane(u64),
	/// A pane's scrollback ([`Reply::History`]): bulk that may run to
	/// megabytes, so it goes behind the pane's live output rather than in
	/// front of it — for windows of [`LATE_SNAPSHOTS`] on; an older window's
	/// goes as [`Self::Pane`].
	History(u64),
	/// A screen sharing session's frames and other events ([`Reply::Screen`]).
	Screen(u64),
	/// A screen sharing session's sound packets, ahead of its frames.
	Audio(u64),
}

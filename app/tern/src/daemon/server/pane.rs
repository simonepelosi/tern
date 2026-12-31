//! One pane's program as the daemon runs it ([`Pane`]).

use super::*;

/// How long keys typed into a pane wait for the command its shell is typed
/// ([`Typed`]): a shell that shows no marked prompt by then gets them.
pub(super) const HOLD_TYPING: Duration = Duration::from_secs(10);

/// What a pane's shell is typed at its first prompt ([`Pane::typed`]) and
/// the keys typed into the pane before that command starts, which go to it
/// once it runs instead of reaching the shell's prompt before the line.
pub(super) struct Typed {
	/// The line, until it is typed.
	pub(super) line:  Option<String>,
	/// When the pane began waiting for it.
	pub(super) since: Instant,
	/// The keys typed meanwhile.
	pub(super) held:  Vec<u8>,
}

impl Typed {
	/// Waiting to type `line`.
	pub(super) fn new(line: String) -> Self {
		Self { line: Some(line), since: Instant::now(), held: Vec::new() }
	}
}

/// One pane's program.
pub(super) struct Pane {
	/// The program and its authoritative screen.
	pub(super) term:          Terminal,
	/// Its pseudoterminal is still open: its program runs, or its output
	/// has not ended yet ([`Terminal::output_closed`]).
	pub(super) open:          bool,
	/// Its exit status once it ended.
	pub(super) exited:        Option<i32>,
	/// Who started it (`tern whoami`).
	pub(super) identity:      Identity,
	/// Where it started.
	pub(super) cwd:           PathBuf,
	/// The program started (a login shell resolved to its path).
	pub(super) program:       String,
	/// The pixel size of its grid, as the window last said (0: unknown).
	pub(super) pixels:        (u16, u16),
	/// The program's arguments.
	pub(super) args:          Vec<String>,
	/// It stays after its program exits, until killed.
	pub(super) keep_open:     bool,
	/// The native prompt style its shell started with.
	pub(super) prompt:        Option<PromptStyle>,
	/// When its program last wrote (or started).
	pub(super) wrote_at:      Instant,
	/// When the pane last accepted user, script, or plugin input (separate from
	/// [`Self::wrote_at`] so script idle waits are unaffected).
	pub(super) last_input_at: Instant,
	/// Connection that last typed, for shell completion and live audio.
	pub(super) typist:        Option<u64>,
	/// The widget waiting for a viewer to finish a Tab completion.
	pub(super) completion:    Option<completion::Pending>,
	/// The window key whose windows show it.
	pub(super) window:        String,
	/// Chat session handle tracked from OSC 1337 user variables across OSC 133
	/// command boundaries (`shell_events`).
	pub(super) handles:       HandleTracker,
	/// Accepted OSC 7577 program resume records for this pane, newest last.
	pub(super) resume:        Vec<ResumeRecord>,
	/// One-time `TERN_RESUME_FILE` created for this restored pane, removed on
	/// pane drop if the shell did not consume it.
	pub(super) resume_file:   Option<PathBuf>,
	/// What its shell is typed at its first prompt to open a chat session
	/// ([`state::typed_reopen`]) or run a program again
	/// ([`state::typed_rerun`]): a restored shell's, the chat or program it
	/// ran, or a fork's, the chat it forks; `None` once the command it
	/// typed (or one the shell ran first) starts. Keys typed into the pane
	/// meanwhile wait for that command ([`Pane::input`]).
	pub(super) typed:         Option<Typed>,
	/// The plugin block it runs in place of a program, with the state the
	/// block saved last.
	pub(super) plugin:        Option<PluginLaunch>,
	/// Where a plugin block's output goes (its terminal reads it).
	pub(super) inbox:         Option<Inbox>,
	/// The shell command it runs and when that began (hooks hear how long
	/// it took).
	pub(super) running:       Option<(String, Instant)>,
	/// The shell command that ended without its user quitting it
	/// ([`state::quit`]: a shutdown's SIGTERM, a crash), with the chat it
	/// reported; `None` once another starts. Saves keep both as though it
	/// still ran, so a restore brings it back.
	pub(super) cut_off:       Option<(String, Option<Handle>)>,
	/// Where its program works, as the system last said
	/// ([`Daemon::follow_dir`]; `None` until read): a pane running a
	/// command, whose shell reports no directory, follows its program
	/// (an agent resuming a session elsewhere moves there).
	pub(super) moved_to:      Option<PathBuf>,
	/// The tmux client in front of its shell ([`Daemon::follow_tmux`]).
	pub(super) tmux:          FollowedTmux,
	/// Whether its windows were last told its program waits for a password
	/// ([`Reply::PasswordInput`]); `None` until they were told at all.
	pub(super) password:      Option<bool>,
	/// The program in front of its terminal, as its windows were last told
	/// ([`Reply::Foreground`]).
	pub(super) front:         Option<String>,
	/// It wrote since [`Self::front`] was read: another program may have
	/// come in front ([`Daemon::check_fronts`]).
	#[cfg_attr(not(unix), expect(dead_code, reason = "only unix looks between sweeps"))]
	pub(super) front_due:     bool,
	/// The tmux pane it mirrors ([`watch`]): no user's pane, so no
	/// structure, state file, plugin or event names it, and only windows
	/// at [`wire::TMUX_LEVEL`] get it.
	pub(super) shadow:        Option<watch::Shadow>,
	/// The tmux pane of a `tmux -CC` client's session it shows ([`cc`]):
	/// a user's pane like any other, but for the state file, which leaves
	/// it out (tmux keeps the pane).
	pub(super) cc:            Option<cc::CcPane>,
	/// Its tab's resource ceilings, whose sandbox its program runs in
	/// ([`Spawn::limits`]).
	pub(super) limits:        Option<TabLimits>,
	/// Its outputs teed so far ([`Reply::Output`]'s `seq`).
	pub(super) seq:           u64,
	/// What windows that pull their screens got of it, for one resuming
	/// ([`Daemon::sync`]).
	pub(super) sent:          Replay,
	/// What its program asks of its user, for the clients following it
	/// ([`Request::Attention`]).
	pub(super) attention:     Attention,
	/// Whether any field serialized into [`PaneState`] changed since this pane
	/// was last snapshotted for incremental autosave.
	pub(super) state_dirty:   bool,
	/// Whether this pane has been sent to [`Store`] at least once since its
	/// writer last started ([`Daemon::unpack`]).
	pub(super) persisted:     bool,
	/// Whether it sleeps ([`hibernate`](super::hibernate)): asleep, its
	/// terminal is a one-cell stand-in and its output reaches nobody.
	pub(super) sleep:         Sleep,
	/// It is pinned awake: idling never puts it to sleep
	/// ([`Request::SetKeepAwake`]).
	pub(super) keep_awake:    bool,
	/// Monotonic per-pane lifecycle instance (starts at 1; incremented on
	/// restarts, hibernation completion, wake completion, and sleep cancel).
	pub(super) instance:      u64,
	/// Per-process `(pid, started, cpu_ns)` samples at the last idle scan and
	/// when they were read, to tell a quiet program from a busy one.
	pub(super) last_cpu:      Option<(Vec<(u32, u64, u64)>, Instant)>,
	/// Authoritative allowlisted graphical-session snapshot this local pane
	/// was started with ([`Request::SessionEnv`]), preserved on native wake,
	/// restart, and fork; `None` when started without a report, for remote
	/// panes, and for daemon-restored panes.
	pub(super) session_env:   Option<Vec<(String, String)>>,
}

/// What the daemon knows of a tmux client in front of a pane's shell,
/// which keeps the directories its own shells report (OSC 7) to itself.
#[derive(Debug, Default)]
pub(super) struct FollowedTmux {
	/// Where the tmux pane it shows works, as its server last said; `None`
	/// while no tmux client is in front, or before its server answered.
	pub(super) dir:         Option<PathBuf>,
	/// A question to its server is on its way ([`Note::Tmux`]).
	pub(super) asking:      bool,
	/// When the in-flight query started (promoted to `answered_at` only on a
	/// successful answer so failed queries retry at the next sweep).
	pub(super) started_at:  Option<Instant>,
	/// Start time of the last *successful* server observation, to back off
	/// quiet panes.
	pub(super) answered_at: Option<Instant>,
	/// Pid of the tmux client last queried.
	pub(super) client_pid:  Option<u32>,
}

impl Pane {
	/// Has its shell type `line` ([`Typed`]): at its first marked prompt, or
	/// right away when the shell has no integration to mark one (`sh`,
	/// `dash`): it reads the line once it reads input, where waiting would
	/// leave the pane at a bare prompt.
	pub(super) fn type_line(&mut self, line: String) {
		if self.term.integrated() {
			self.typed = Some(Typed::new(line));
		} else {
			self.term.write(format!("{line}\r").as_bytes());
		}
	}

	/// Writes the keys a window typed to its program, holding them while
	/// its shell is yet to run the line it is typed ([`Typed`]), at most
	/// [`HOLD_TYPING`]: past that the line is given up and the keys held
	/// go first.
	pub(super) fn input(&mut self, bytes: &[u8]) {
		self.last_input_at = Instant::now();
		if let Some(typed) = &mut self.typed {
			if typed.since.elapsed() < HOLD_TYPING {
				typed.held.extend_from_slice(bytes);
				return;
			}
			if let Some(typed) = self.typed.take()
				&& !typed.held.is_empty()
			{
				self.term.write(&typed.held);
			}
		}
		self.term.write(bytes);
	}
}

impl Pane {
	/// Its directory: where the tmux pane a tmux client in front of its
	/// shell shows works ([`Pane::tmux`]), else as its shell last reported
	/// it (OSC 7), else where its program works ([`Pane::moved_to`]), else
	/// where it started.
	pub(super) fn dir(&self) -> &Path {
		if let Some(h) = self.frozen() {
			return Path::new(&h.meta.cwd);
		}
		self
			.tmux
			.dir
			.as_deref()
			.or_else(|| self.term.screen().cwd())
			.or(self.moved_to.as_deref())
			.unwrap_or(self.cwd.as_path())
	}

	/// The live PTY child, not a proxy, plugin block, or frozen terminal.
	pub(super) fn live_child_pid(&self) -> Option<u32> {
		if self.exited.is_some() || !self.sleep.is_awake() {
			return None;
		}
		self.term.child_pid()
	}

	/// Whether its program, still running, waits for a password.
	pub(super) fn password_input(&self) -> bool {
		self.open && self.exited.is_none() && self.term.password_input()
	}

	/// Whether this pane can run a live password-input check at all.
	#[cfg(unix)]
	pub(super) const fn can_password_poll(&self) -> bool {
		self.shadow.is_none() && self.open && self.exited.is_none() && self.sleep.is_awake()
	}

	/// Whether this pane needs the fast 200 ms password check (its state is
	/// not yet known, it is currently waiting for a password, or it had recent
	/// output/input). Quiet hidden panes fall back to the 2 s sweep; panes
	/// shown in an attached window are kept on the fast cadence separately so
	/// silent `tcsetattr(~ECHO)` transitions still arm Secure Keyboard Entry.
	#[cfg(unix)]
	pub(super) fn needs_fast_password_poll(&self, now: Instant) -> bool {
		if !self.can_password_poll() {
			return false;
		}
		self.password != Some(false)
			|| now.saturating_duration_since(self.wrote_at.max(self.last_input_at))
				< FAST_PASSWORD_WINDOW
	}

	/// Whether this pane needs a 200 ms wake for either password or foreground
	/// checking.
	#[cfg(unix)]
	pub(super) fn needs_fast_terminal_poll(&self, now: Instant) -> bool {
		(self.front_due && self.reads_front()) || self.needs_fast_password_poll(now)
	}

	/// Whether the processes in front of its terminal are looked at: a user's
	/// pane running a program on this machine.
	pub(super) const fn reads_front(&self) -> bool {
		(process::FOLLOWS || cfg!(windows))
			&& self.plugin.is_none()
			&& self.shadow.is_none()
			&& self.exited.is_none()
	}

	/// Whether it follows where its program works ([`Pane::moved_to`]): it
	/// runs a command (`-c`: an agent), which still runs, and no shell
	/// reported a directory (OSC 7), which would say better.
	pub(super) fn follows_dir(&self) -> bool {
		self.sleep.is_awake()
			&& self.plugin.is_none()
			&& self.exited.is_none()
			&& self.args.iter().any(|a| a == "-c")
			&& self.term.screen().cwd().is_none()
	}

	/// Resizes its pseudoterminal to `cols`×`rows` over a `width`×`height`
	/// pixel grid (0: unknown); true when its columns or rows changed.
	pub(super) fn resize(&mut self, cols: u16, rows: u16, width: u16, height: u16) -> bool {
		let before = (self.term.screen().cols(), self.term.screen().rows());
		resize_term(&mut self.term, cols, rows, width, height);
		self.pixels = (width, height);
		before != (self.term.screen().cols(), self.term.screen().rows())
	}

	/// Whether it sleeps.
	pub(super) const fn is_hibernated(&self) -> bool {
		matches!(self.sleep, Sleep::Hibernated(_))
	}

	/// Whether it is waking.
	pub(super) const fn is_waking(&self) -> bool {
		matches!(self.sleep, Sleep::Waking(_))
	}

	/// What [`Request::Inspect`] tells about it.
	pub(super) fn info(&self, pane: u64, can_sleep: bool) -> PaneInfo {
		let hibernated = self.is_hibernated() || self.is_waking();
		if let Some(h) = self.frozen() {
			return PaneInfo {
				pane,
				program: self.program.clone(),
				args: self.args.clone(),
				cwd: h.meta.cwd.clone(),
				cols: h.meta.cols,
				rows: h.meta.rows,
				width: h.meta.pixels.0,
				height: h.meta.pixels.1,
				exited: None,
				identity: self.identity.clone(),
				keep_open: self.keep_open,
				title: h.meta.title.clone(),
				followed: false,
				omp_session_file: h.meta.omp_session_file.clone(),
				acp_session: h.meta.acp_session.clone(),
				quiet_ms: u64::try_from(self.wrote_at.elapsed().as_millis()).unwrap_or(u64::MAX),
				working: false,
				hibernated,
				can_sleep,
				keep_awake: self.keep_awake,
				settled: false,
			};
		}
		let screen = self.term.screen();
		PaneInfo {
			pane,
			program: self.program.clone(),
			args: self.args.clone(),
			cwd: self.dir().to_string_lossy().into_owned(),
			cols: screen.cols(),
			rows: screen.rows(),
			width: self.pixels.0,
			height: self.pixels.1,
			exited: self.exited,
			identity: self.identity.clone(),
			keep_open: self.keep_open,
			title: screen.title().to_owned(),
			followed: self.tmux.dir.is_some(),
			omp_session_file: match &self.handles.handle {
				Some(Handle::Omp(file)) => Some(file.clone()),
				_ => None,
			},
			acp_session: match &self.handles.handle {
				Some(Handle::Acp(session)) => Some(session.clone()),
				_ => None,
			},
			quiet_ms: u64::try_from(self.wrote_at.elapsed().as_millis()).unwrap_or(u64::MAX),
			working: screen
				.status()
				.iter()
				.any(|record| record.state.under_way()),
			hibernated,
			can_sleep,
			keep_awake: self.keep_awake,
			settled: self.attention.settled(screen, Instant::now()),
		}
	}

	/// Whether it meets `until`, `since` being when the wait began: `None`
	/// while it does not yet, the error when it never will.
	pub(super) fn meets(
		&self,
		until: Until,
		since: Instant,
	) -> Option<Result<Option<i32>, &'static str>> {
		match until {
			Until::Exit => self.exited.map(|status| Ok(Some(status))),
			// The nearest mark at or above the cursor: a prompt spanning
			// lines leaves the cursor on a row its `OSC 133;A` did not mark.
			Until::Prompt if state::at_prompt(self.term.screen()) => Some(Ok(None)),
			Until::Prompt => self
				.exited
				.map(|_| Err("the program exited without a prompt")),
			Until::Idle(ms) => {
				let quiet = self.wrote_at.max(since).elapsed();
				(self.exited.is_some() || quiet >= Duration::from_millis(u64::from(ms)))
					.then_some(Ok(None))
			},
		}
	}
}

/// Resizes `term`'s pseudoterminal to `cols`×`rows` over a `width`×`height`
/// pixel grid (0: unknown).
pub(super) fn resize_term(term: &mut Terminal, cols: u16, rows: u16, width: u16, height: u16) {
	if width > 0 && height > 0 {
		let cell = CellSize::new(
			u32::from(width) / u32::from(cols.max(1)),
			u32::from(height) / u32::from(rows.max(1)),
		);
		term.resize_pixels(cols, rows, cell);
	} else {
		term.resize(cols, rows);
	}
}

impl Daemon {
	/// Takes pane `pane` out of the daemon: the one exit path every removal
	/// site uses, so no window keeps a size, sync or credit for it and its
	/// prompts close. Marking the state dirty, events and syncing panes stay
	/// with the caller.
	pub(super) fn drop_pane(&mut self, pane: u64) -> Option<Pane> {
		// A gateway leaves control mode with it, its windows told while it
		// is still here.
		self.cc_end(pane);
		// Its recording ends with it, its windows told while it is still here.
		self.cast_ended(pane);
		// Its calls' media stops.
		self.live_dropped(pane);
		let mut dropped = self.panes.remove(&pane);
		// No program ever starts under a tmux mirror's id.
		if let Some(p) = dropped.as_ref().filter(|p| p.shadow.is_none()) {
			self.retired.insert(pane, (p.instance, p.seq));
		}
		self.sleep_states.remove(&pane);
		// A start in its place (a restart, a pane waiting for its folder
		// starting its program) or a close ends its wait.
		self.saves.awaiting.remove(&pane);
		if let Some(pending) = dropped.as_mut().and_then(|p| p.sleep.take_pending()) {
			self.resolve_input(pane, pending, Some("Input rejected: the pane closed or restarted"));
		}
		if let Some(path) = dropped.as_ref().and_then(|p| p.resume_file.as_deref()) {
			let _ = std::fs::remove_file(path);
		}
		if let Some(path) = dropped.as_ref().and_then(|p| p.sleep.snapshot_path()) {
			self.retire_snapshot(path.to_path_buf());
		}
		if let Some(Sleep::Waking(w)) = dropped.as_ref().map(|p| &p.sleep)
			&& let Some(path) = w.resume_file.as_deref()
		{
			let _ = std::fs::remove_file(path);
		}
		for client in self.clients.values_mut() {
			client.view.forget(pane);
		}
		self.windows.checkouts.remove(&pane);
		self.windows.terminals.remove(&pane);
		self.prompts.close(pane);
		dropped
	}

	/// The [`Pane::instance`], [`Pane::seq`] and [`Pane::sent`] a program
	/// starting as pane `pane` begins with. After another of that id in this
	/// run ([`Self::drop_pane`]) they go on from it, so windows tell the two
	/// apart and a mirror of the old one takes a fresh screen.
	pub(super) fn numbered(&mut self, pane: u64) -> (u64, u64, Replay) {
		let mut sent = Replay::default();
		let Some((instance, seq)) = self.retired.remove(&pane) else {
			return (1, 0, sent);
		};
		sent.invalidate(seq + 1);
		(instance + 1, seq + 1, sent)
	}
}

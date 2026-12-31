//! Saving the daemon's state and restoring it
//! ([`state`](crate::daemon::state)).

use super::*;

/// How a saved pane starts again ([`Daemon::restart_plan`]).
pub(super) struct Restart {
	/// The program: its own, a login shell in its place, or what its OSC
	/// 7577 record resumes.
	program:                String,
	/// The program's arguments.
	args:                   Vec<String>,
	/// Where it starts.
	cwd:                    String,
	/// It runs the pane's program again, not a login shell in its place.
	pub(super) relaunched:  bool,
	/// The line its login shell is typed at its first prompt.
	pub(super) typed:       Option<String>,
	/// The one-time resume file its login shell runs at its first prompt.
	pub(super) resume_file: Option<PathBuf>,
	/// The folder its program waits for ([`Launch::awaits`]).
	awaits:                 Option<PathBuf>,
}

impl Restart {
	/// Whether it runs the pane's program again rather than a bare shell.
	const fn resumes(&self) -> bool {
		self.relaunched || self.typed.is_some() || self.resume_file.is_some()
	}

	/// The folder the pane's program would start in when that is not there
	/// now; `None` when it is, or when nothing of the pane's runs again.
	fn missing_dir(&self) -> Option<PathBuf> {
		self
			.awaits
			.clone()
			.or_else(|| self.resumes().then(|| unavailable(&self.cwd)).flatten())
	}
}

/// A restored pane whose program's folder was not there or could not be
/// entered ([`Daemon::restore_pane`]; an unmounted network drive or checkout):
/// a login shell at home stands in for the program until the folder is back
/// ([`Daemon::resume_awaiting`]), rather than the program running anywhere
/// else or not at all.
pub(super) struct Awaiting {
	/// The folder its program starts in.
	pub(super) dir:   PathBuf,
	/// The pane as the state file kept it, which it keeps saving while it
	/// waits: a daemon starting meanwhile waits again.
	pub(super) saved: PaneState,
}

/// A saved pane read back, nothing of it running yet
/// ([`Daemon::prepare_pane`]).
struct Prepared {
	/// The pane as saved.
	saved:   PaneState,
	/// The window key it goes back to.
	window:  String,
	/// How its program starts; `None` for a plugin block.
	program: Option<PreparedProgram>,
}

/// The program of a [`Prepared`] pane.
struct PreparedProgram {
	/// How it starts again.
	restart: Restart,
	/// What its screen takes over; `None` when the saved one does not read.
	seed:    Option<state::Seed>,
	/// The folder its own program waits for, a login shell standing in.
	awaits:  Option<Awaiting>,
}

/// The folder `cwd` (a restart's: empty or `~` for the start folder) names
/// when it is not there now, or may not be entered.
fn unavailable(cwd: &str) -> Option<PathBuf> {
	if cwd.is_empty() || cwd == "~" {
		return None;
	}
	let dir = expand_home(cwd);
	(!enterable_dir(&dir)).then_some(dir)
}

/// The state file and when the state last went into it.
pub(super) struct Saves {
	/// The state file.
	pub(super) store:              Store,
	/// Panes changed (output, sizes, exits) since the last save.
	pub(super) dirty:              bool,
	/// A pane's OSC 7577 resume records changed and should be saved at once.
	pub(super) resume_dirty:       bool,
	/// A structure arrived since the last save.
	pub(super) relaid:             bool,
	/// The state file may hold a structure (one was saved, restored or
	/// handed over): [`Daemon::state`] empties it once none is left.
	pub(super) stored:             bool,
	/// When the state was last saved.
	pub(super) saved_at:           Option<Instant>,
	/// When a layout or pane autosave was last sent.
	pub(super) relaid_at:          Option<Instant>,
	/// Cold snapshot paths queued to unlink only after the next manifest save
	/// commits.
	pub(super) retire_snapshots:   Vec<PathBuf>,
	/// Cold snapshot filenames retained from GC after failed or panicked
	/// pane restores.
	pub(super) retained_snapshots: std::collections::HashSet<String>,
	/// Restored panes waiting for their program's folder, by pane.
	pub(super) awaiting:           HashMap<u64, Awaiting>,
}

impl Saves {
	/// Whether changed panes are due a save at `now`: immediately when OSC 7577
	/// resume records changed or cold snapshots await retirement, else every
	/// [`state::SAVE_EVERY`].
	fn panes_due(&self, now: Instant) -> bool {
		self.resume_dirty
			|| !self.retire_snapshots.is_empty()
			|| (self.dirty
				&& self
					.saved_at
					.is_none_or(|at| now.duration_since(at) >= state::SAVE_EVERY))
	}

	/// Whether a new structure is due a save at `now`: at once, at most
	/// every [`state::LAYOUT_GAP`].
	fn layout_due(&self, now: Instant) -> bool {
		self.relaid
			&& self
				.relaid_at
				.is_none_or(|at| now.duration_since(at) >= state::LAYOUT_GAP)
	}

	/// The structures went into the state file at `now`, and the changed
	/// `panes` too when true: neither is due again until it changes.
	const fn saved(&mut self, now: Instant, panes: bool) {
		self.relaid_at = Some(now);
		self.relaid = false;
		if panes {
			self.saved_at = Some(now);
			self.dirty = false;
			self.resume_dirty = false;
		}
	}

	/// The state file holds a structure from now on (saved, restored or
	/// handed over).
	pub(super) const fn hold(&mut self) {
		self.stored = true;
	}

	/// Whether the state file may still hold a structure, which it no
	/// longer will once the caller saves an empty state.
	fn release(&mut self) -> bool {
		std::mem::take(&mut self.stored)
	}
}

/// How a saved pane's program starts again ([`Daemon::plan_launch`]).
pub(super) struct Launch {
	/// The program.
	pub(super) program:     String,
	/// Its arguments.
	pub(super) args:        Vec<String>,
	/// Where it starts.
	pub(super) cwd:         String,
	/// It runs the pane's own program again, not a login shell.
	pub(super) relaunched:  bool,
	/// The line its login shell is typed at its first prompt.
	pub(super) typed:       Option<String>,
	/// The OSC 7577 command its login shell runs from a one-time
	/// `TERN_RESUME_FILE` ([`Daemon::resume_file_for`]).
	pub(super) resume_argv: Option<Vec<String>>,
	/// The folder its OSC 7577 record names, when that is not there now
	/// ([`state::ResumePlan::Blocked`]): the program runs again only once it
	/// is, and this launch is a login shell alone.
	awaits:                 Option<PathBuf>,
}

impl Launch {
	/// Whether it runs the pane's program again rather than a bare shell.
	pub(super) const fn resumes(&self) -> bool {
		self.relaunched || self.typed.is_some() || self.resume_argv.is_some()
	}
}

impl Daemon {
	/// Saves the state when due: a new structure at once (at most every
	/// [`state::LAYOUT_GAP`], serializing zero panes), and changed panes every
	/// [`state::SAVE_EVERY`] (serializing only panes marked `state_dirty`).
	pub(super) fn autosave(&mut self) {
		let now = Instant::now();
		let pane_due = self.saves.panes_due(now);
		if !pane_due && !self.saves.layout_due(now) {
			return;
		}
		// Coalesce before copying screens or consuming dirty flags and retired
		// files. Only this loop sends saves, so a free slot stays free.
		if self.saves.store.pending() {
			return;
		}
		if self.windows.layouts.is_empty() {
			if self.saves.release() {
				let retire = std::mem::take(&mut self.saves.retire_snapshots);
				self.saves.store.save(StateUpdate::full(
					State {
						next_block: self.windows.next_block,
						layouts:    BTreeMap::new(),
						theme:      self.defaults.looks.theme,
						surfaces:   self.defaults.told.then_some(self.defaults.looks.surfaces),
						panes:      Vec::new(),
						showing:    self.windows.showing.clone(),
					},
					retire,
				));
				self.saves.saved(now, true);
			} else {
				for path in self.saves.retire_snapshots.drain(..) {
					ColdSnapshot::remove(&path);
				}
			}
			// Nothing stored yet: clear `relaid` so the loop does not spin at
			// 50 ms, but keep `dirty` and per-pane `state_dirty` so the first
			// layout save snapshots panes spawned before it.
			self.saves.relaid = false;
			return;
		}
		self.saves.hold();
		// A pane waiting for its folder saves as it was kept.
		let awaiting = &self.saves.awaiting;
		let live_ids: Vec<u64> = self
			.panes
			.iter()
			.filter(|(_, p)| p.shadow.is_none() && p.cc.is_none())
			.map(|(&pane, _)| pane)
			.collect();
		let dirty_panes: Vec<_> = self
			.panes
			.iter_mut()
			.filter(|(_, p)| {
				p.shadow.is_none() && p.cc.is_none() && ((pane_due && p.state_dirty) || !p.persisted)
			})
			.map(|(&pane, p)| {
				p.state_dirty = false;
				p.persisted = true;
				awaiting.get(&pane).map_or_else(
					|| Self::snapshot_pane(pane, p, state::PANE_HISTORY_CAP),
					|waiting| waiting.saved.clone(),
				)
			})
			.collect();
		let retire = std::mem::take(&mut self.saves.retire_snapshots);
		self.saves.store.save(StateUpdate::delta(
			StateDelta {
				next_block: self.windows.next_block,
				layouts: self.windows.layouts.clone(),
				theme: self.defaults.looks.theme,
				surfaces: self.defaults.told.then_some(self.defaults.looks.surfaces),
				showing: self.windows.showing.clone(),
				live_ids,
				dirty_panes,
			},
			retire,
		));
		self.saves.saved(now, pane_due);
	}

	/// What the state file keeps now, for the caller to save: the
	/// structure, every pane's program and arguments, directory, sizes,
	/// screen and newest scrollback (up to [`state::PANE_HISTORY_CAP`]
	/// bytes), and the omp session file it reported (`None` until a window
	/// sent a structure: panes without one are nobody's to restore). Once
	/// the last structure is gone (windows closed for good), an empty state
	/// replaces the one saved before, which would restore them.
	pub(super) fn state(&mut self) -> Option<State> {
		if !self.windows.layouts.is_empty() {
			self.saves.hold();
			let mut kept = self.snapshot(state::PANE_HISTORY_CAP);
			// A pane waiting for its folder is kept as it was.
			for pane in &mut kept.panes {
				if let Some(waiting) = self.saves.awaiting.get(&pane.pane) {
					pane.clone_from(&waiting.saved);
				}
			}
			return Some(kept);
		}
		self.saves.release().then(|| State {
			next_block: self.windows.next_block,
			layouts:    BTreeMap::new(),
			theme:      self.defaults.looks.theme,
			surfaces:   self.defaults.told.then_some(self.defaults.looks.surfaces),
			panes:      Vec::new(),
			showing:    self.windows.showing.clone(),
		})
	}

	/// Serializes a single non-shadow pane `p` with at most `history_cap` bytes
	/// of newest scrollback.
	pub(super) fn snapshot_pane(pane: u64, p: &Pane, history_cap: usize) -> PaneState {
		// A sleeping pane keeps its screen in its snapshot, the state file
		// what windows show of it.
		if let Some(h) = p.frozen() {
			return Self::asleep_state(pane, p, h);
		}
		if let Sleep::Hibernating(h) = &p.sleep {
			return Self::asleep_state(pane, p, &h.cold);
		}
		let screen = p.term.screen();
		Self::pane_state(
			pane,
			p,
			Bytes::from(screen.save()),
			Bytes::from(screen.save_history_within(history_cap)),
		)
	}

	/// Pane `p` as the state file keeps it, with `screen` and `history`.
	pub(super) fn pane_state(pane: u64, p: &Pane, screen: Bytes, history: Bytes) -> PaneState {
		let grid = p.term.screen();
		// A chat its user did not quit is kept as though it still ran.
		let cut_off = p.cut_off.as_ref().and_then(|(_, handle)| handle.as_ref());
		let handle = p.handles.handle.as_ref().or(cut_off);
		PaneState {
			pane,
			program: p.program.clone(),
			args: p.args.clone(),
			omp_session_file: match handle {
				Some(Handle::Omp(file)) => Some(file.clone()),
				_ => None,
			},
			acp_session: match handle {
				Some(Handle::Acp(session)) => Some(session.clone()),
				_ => None,
			},
			command: p
				.running
				.as_ref()
				.map(|(line, _)| line)
				.or_else(|| p.cut_off.as_ref().map(|(line, _)| line))
				.cloned(),
			cut_off: p.cut_off.is_some(),
			resume: p.resume.clone(),
			saved_at_ms: (!p.resume.is_empty()).then(state::unix_now_ms),
			cwd: p.dir().to_string_lossy().into_owned(),
			width: p.pixels.0,
			height: p.pixels.1,
			identity: p.identity.clone(),
			cols: grid.cols(),
			rows: grid.rows(),
			exited: p.exited,
			keep_open: p.keep_open,
			prompt: p.prompt,
			screen,
			history,
			plugin: p.plugin.clone(),
			limits: p.limits,
			hibernated: false,
			keep_awake: p.keep_awake,
			hibernate_snapshot: None,
			hibernate_draft: None,
		}
	}

	/// Everything [`Daemon::state`] keeps, each scrollback's newest
	/// `history_cap` bytes (`usize::MAX`: whole), structure or not.
	pub(super) fn snapshot(&self, history_cap: usize) -> State {
		let _span = tracing::debug_span!("daemon_snapshot", count = self.panes.len()).entered();
		// Mirrors of tmux panes, and `tmux -CC` clients' panes, are made
		// again from tmux's output.
		let panes = self
			.panes
			.iter()
			.filter(|(_, p)| p.shadow.is_none() && p.cc.is_none())
			.map(|(&pane, p)| Self::snapshot_pane(pane, p, history_cap))
			.collect();
		State {
			next_block: self.windows.next_block,
			layouts: self.windows.layouts.clone(),
			theme: self.defaults.looks.theme,
			surfaces: self.defaults.told.then_some(self.defaults.looks.surfaces),
			panes,
			showing: self.windows.showing.clone(),
		}
	}

	/// Takes over what the daemon before it saved (it crashed, was stopped
	/// or idled out): its structure for the next
	/// window, and each pane afresh in its last directory at its last size,
	/// under its saved screen and scrollback (its surfaces closed, read-only
	/// there): an agent pane whose chat session is known resuming it
	/// ([`state::relaunch`]) or else, when restartable, running its command
	/// again ([`state::rerun`]), any other its program as a login shell
	/// (with its native prompt style), which resumes the chat it was
	/// running once its prompt shows ([`state::typed_reopen`]), else runs
	/// the restartable program it was running ([`state::typed_rerun`]);
	/// an omp that understands
	/// `--restore` restores it instead ([`Handle::reopen`]), going on with
	/// what the end cut off. A plugin block starts
	/// again from the state it saved last, on a blank screen. The structure
	/// marks the login shells restored so windows drop the agent commands
	/// they named ([`mark_restored`]).
	///
	/// Everything slow that needs no program comes first, for every pane
	/// ([`Self::prepare_pane`]); then the programs start one after another
	/// ([`Self::launch_pane`]), those already running answered in between
	/// ([`Self::answer_restored`]). So a program that asks its terminal
	/// something as it starts (omp's TSP `hello`, which it gives up on after
	/// a second) waits for the launch in progress at most, never for another
	/// pane's scrollback or for the rest of the panes. A launch itself runs
	/// on this thread and is not interrupted: one that hangs holds the
	/// answers back until it is through.
	pub(super) fn restore_with(&mut self, saved: State, settings: &Settings, wakeup: &mut Wakeup) {
		self.restore_panes(saved, settings, wakeup, |_| {});
	}

	/// Like [`Self::restore_with`] with the settings on disk, answering no
	/// program before the caller does.
	#[cfg(test)]
	pub(super) fn restore(&mut self, saved: State) {
		let (mut wakeup, _) = channel().expect("channel");
		self.restore_with(saved, &Settings::load(), &mut wakeup);
	}

	/// [`Self::restore_with`], running `before_launch` with each pane about
	/// to be launched, before the panes already running are answered.
	pub(super) fn restore_panes(
		&mut self,
		saved: State,
		settings: &Settings,
		wakeup: &mut Wakeup,
		mut before_launch: impl FnMut(u64),
	) {
		let _span = tracing::debug_span!("daemon_restore", count = saved.panes.len()).entered();
		tracing::info!(count = saved.panes.len(), "restoring daemon panes");
		if let Some(dir) = self.saves.store.resume_dir() {
			state::clean_resume_dir(&dir);
		}
		self.saves.hold();
		self.windows.skip_to(saved.next_block);
		self.defaults.looks.theme = saved.theme;
		// The restored shells get what the last window said.
		if let Some(surfaces) = saved.surfaces {
			self.defaults.looks.surfaces = surfaces;
			self.defaults.told = true;
		}
		let (mut restored, mut lost) = (Vec::new(), Vec::new());
		let mut seeded = saved.panes.clone();
		// Each pane goes back to the window key whose structure names it.
		let owners: HashMap<u64, &str> = saved
			.layouts
			.iter()
			.flat_map(|(window, layout)| pane_ids(layout).into_iter().map(|id| (id, window.as_str())))
			.collect();
		// Panes only hidden tabs show start once somebody looks.
		let lazy = if self.defaults.hibernate.enabled && self.defaults.hibernate.lazy_restore {
			background_panes(&saved.layouts)
		} else {
			std::collections::HashSet::new()
		};
		// A safe start (#113): a pane whose restore panics is left out, the
		// others restore. AssertUnwindSafe: a panic leaves at most that pane
		// half started, which goes ([`Self::lose_pane`]).
		let mut prepared = Vec::with_capacity(saved.panes.len());
		for pane in saved.panes {
			let id = pane.pane;
			let window = owners.get(&id).copied().unwrap_or_default().to_owned();
			let prepare =
				std::panic::AssertUnwindSafe(|| self.prepare_pane(pane, window, lazy.contains(&id)));
			if let Some(pane) = crate::unwind::isolate("daemon restore", id, prepare) {
				prepared.extend(pane);
			} else {
				self.lose_pane(id);
				lost.push(id);
			}
		}
		for pane in prepared {
			let id = pane.saved.pane;
			before_launch(id);
			// Outside the isolation: a panic here is not pane `id`'s.
			self.answer_restored(wakeup);
			let launch = std::panic::AssertUnwindSafe(|| self.launch_pane(pane, Some(settings)));
			match crate::unwind::isolate("daemon launch", id, launch) {
				Some(true) => restored.push(id),
				Some(false) => {},
				None => {
					self.lose_pane(id);
					lost.push(id);
				},
			}
		}
		for pane in &seeded {
			if !self.panes.contains_key(&pane.pane) {
				self.retain_snapshot_name(pane.hibernate_snapshot.as_deref());
			}
		}
		seeded.retain(|pane| !lost.contains(&pane.pane));
		self.saves.store.seed(seeded);
		// A pane left out leaves the structure too: no window keeps a leaf
		// naming it.
		self.windows.layouts = saved
			.layouts
			.iter()
			.map(|(window, layout)| {
				let marked = mark_restored(layout, &restored, &self.saves.awaiting);
				(window.clone(), without_panes(&marked, &lost))
			})
			.collect();
		self.consolidate_window_layouts();
		self.windows.showing = saved.showing;
		self.windows.revise_all();
		self.tell_notes();
	}

	/// Drops what a panicked restore left of pane `id`.
	fn lose_pane(&mut self, id: u64) {
		self.drop_pane(id);
		self.sync_panes();
	}

	/// Takes the output of the panes whose readers have said there is some,
	/// so their programs' questions are answered while others still launch.
	/// Only the notes waiting now: a program that never stops writing does
	/// not hold up the launches. What the notes of others ask must find every
	/// pane restored, so those wait for the loop, in their order
	/// ([`Wakeup::held`]).
	fn answer_restored(&mut self, wakeup: &mut Wakeup) {
		for note in wakeup.rx.drain() {
			match note {
				Note::Pane(id) => self.pane_wrote(id),
				note => wakeup.held.push_back(note),
			}
		}
	}

	/// Starts saved pane `pane` again in window key `window`
	/// ([`Self::restore_with`]); true when it runs a login shell in place of
	/// its program (the structure marks it restored).
	pub(super) fn restore_pane(&mut self, pane: PaneState, window: String) -> bool {
		self
			.prepare_pane(pane, window, false)
			.is_some_and(|prepared| self.launch_pane(prepared, None))
	}

	/// Does all of restoring saved pane `pane` in window key `window` that
	/// needs no program running: puts it back asleep (one of a hidden tab,
	/// `lazy`, too, when it can), or else reads its screen and scrollback and
	/// plans how its program starts. `None` when it sleeps.
	fn prepare_pane(&mut self, pane: PaneState, window: String, lazy: bool) -> Option<Prepared> {
		if pane.plugin.is_some() {
			return Some(Prepared { saved: pane, window, program: None });
		}
		if pane.hibernated {
			if self.restore_asleep(&pane, &window) {
				return None;
			}
			self.retain_snapshot_name(pane.hibernate_snapshot.as_deref());
		} else if lazy && self.restore_lazily(&pane, &window) {
			return None;
		}
		let seed = state::seed(
			&pane,
			profile::config(
				self.defaults.looks.theme,
				self.defaults.looks.scrollback,
				self.mirror_lenses(),
			),
		);
		let running = pane.cut_off || seed.as_ref().is_some_and(|s| s.running);
		let mut restart = self.restart_plan(&pane, running);
		// Its program runs again in its own folder or nowhere: while that is
		// not there, a login shell at home stands in for it.
		let awaits = restart
			.missing_dir()
			.map(|dir| Awaiting { dir, saved: pane.clone() });
		if awaits.is_some() {
			if let Some(path) = restart.resume_file.take() {
				let _ = std::fs::remove_file(path);
			}
			let shell = state::stand_in(&pane);
			restart = Restart {
				program:     shell.to_owned(),
				args:        profile::login_args(shell),
				cwd:         crate::session::home_dir().to_string_lossy().into_owned(),
				relaunched:  false,
				typed:       None,
				resume_file: None,
				awaits:      None,
			};
		}
		// The first program that is no login shell waits for the login shell
		// to tell its environment: here, not in the launch. The demo
		// computer's programs never use that environment.
		#[cfg(unix)]
		if !self.is_demo() {
			let args: Vec<&str> = restart.args.iter().map(String::as_str).collect();
			let _ = stencil_login::env::pane(&restart.program, &args);
		}
		Some(Prepared {
			saved: pane,
			window,
			program: Some(PreparedProgram { restart, seed, awaits }),
		})
	}

	/// Starts what `prepared` holds, with `settings` rather than those on
	/// disk when given; true when it runs a login shell in place of its
	/// program.
	fn launch_pane(&mut self, prepared: Prepared, settings: Option<&Settings>) -> bool {
		let Prepared { saved: pane, window, program } = prepared;
		let Some(PreparedProgram { restart, seed, awaits }) = program else {
			self.restore_block(pane, window);
			return false;
		};
		let relaunched = restart.relaunched;
		// Its program, arguments and folder are the restart's.
		let spawn = Spawn {
			pane:      pane.pane,
			cwd:       String::new(),
			program:   String::new(),
			args:      Vec::new(),
			cols:      pane.cols,
			rows:      pane.rows,
			theme:     None,
			keep_open: pane.keep_open,
			// The native prompt is the window's to give (a viewer
			// preference): a restored shell starts again with the one it had.
			prompt:    pane.prompt,
			plugin:    None,
			limits:    pane.limits,
			reopens:   None,
			folder_of: None,
		};
		if let Err(error) = self.start_restart(spawn, restart, pane.identity, window, None, settings)
		{
			tracing::warn!(id = pane.pane, error = %error, "cannot restore daemon pane");
			// A failed replacement leaves the stand-in shell running.
			return self.panes.contains_key(&pane.pane);
		}
		if !pane.resume.is_empty() {
			// Persist consumption immediately so a failed resume or startup
			// crash is never retried on the next restart.
			self.saves.resume_dirty = true;
		}
		if let Some(p) = self.panes.get_mut(&pane.pane) {
			p.keep_awake = pane.keep_awake;
			p.resize(pane.cols, pane.rows, pane.width, pane.height);
			if let Some(seed) = seed {
				let screen = p.term.screen_mut();
				screen.seed_surfaces(seed.surfaces.0, &seed.surfaces.1);
				if let Err(error) = screen.restore_history(&seed.history) {
					tracing::warn!(id = pane.pane, error = %error, "cannot restore pane history");
				}
				// The caption windows seed the pane's title from.
				let title: String = seed.title.chars().filter(|c| !c.is_control()).collect();
				if !title.is_empty() {
					screen.feed(format!("\x1b]2;{title}\x07").as_bytes());
				}
			}
			if let Some(waiting) = &awaits {
				let notice = stencil_i18n::tr!(
					"daemon.server_persist.waiting_for_folder",
					folder = waiting.dir.display().to_string(),
				);
				let screen = p.term.screen_mut();
				screen.feed(format!("\r\n\x1b[2m{notice}\x1b[0m\r\n").as_bytes());
			}
		}
		if let Some(waiting) = awaits {
			tracing::info!(
				id = pane.pane,
				dir = %waiting.dir.display(),
				"pane waits for its folder to start its program"
			);
			self.saves.awaiting.insert(pane.pane, waiting);
		}
		!relaunched
	}

	/// Starts each pane waiting for its folder ([`Awaiting`]) again as it
	/// was kept once the folder is back, in place of the login shell standing
	/// in for it; one whose user ran a command in that shell (or that ended)
	/// keeps the shell, and waits no more.
	pub(super) fn resume_awaiting(&mut self) {
		if self.saves.awaiting.is_empty() {
			return;
		}
		let ids: Vec<u64> = self.saves.awaiting.keys().copied().collect();
		for id in ids {
			let (taken, window) = match self.panes.get(&id) {
				Some(p) => {
					let taken = p.running.is_some() || p.cut_off.is_some() || p.exited.is_some();
					(taken, p.window.clone())
				},
				None => (true, String::new()),
			};
			if taken {
				self.saves.awaiting.remove(&id);
				if self.windows.terminals.remove(&id).is_some() {
					self.abandon_terminal(id);
				}
				if let Some(p) = self.panes.get_mut(&id) {
					p.state_dirty = true;
					self.saves.dirty = true;
				}
				continue;
			}
			if !self
				.saves
				.awaiting
				.get(&id)
				.is_some_and(|waiting| enterable_dir(&waiting.dir))
			{
				continue;
			}
			let Some(waiting) = self.saves.awaiting.remove(&id) else {
				continue;
			};
			tracing::info!(
				id,
				dir = %waiting.dir.display(),
				"folder back: pane's program starts again"
			);
			let terminal = self.windows.terminals.remove(&id);
			let shell = self.restore_pane(waiting.saved, window);
			if let Some(command) = terminal {
				if shell && !self.saves.awaiting.contains_key(&id) {
					self.abandon_terminal(id);
				} else {
					self.windows.terminals.insert(id, command);
				}
			}
			if let Some(p) = self.panes.get_mut(&id) {
				p.state_dirty = true;
			}
			self.saves.dirty = true;
		}
	}

	fn abandon_terminal(&mut self, id: u64) {
		if let Some(pane) = self.panes.get(&id)
			&& let Some(layout) = self.windows.layouts.get(&pane.window)
		{
			let marked = mark_restored(layout, &[id], &self.saves.awaiting);
			self.relay_layout(0, pane.window.clone(), marked);
		}
	}

	/// How saved pane `pane` starts again: as [`Self::plan_launch`] says,
	/// materializing any one-time `TERN_RESUME_FILE` for its shell.
	pub(super) fn restart_plan(&self, pane: &PaneState, running: bool) -> Restart {
		let Launch { program, args, cwd, relaunched, typed, resume_argv, awaits } =
			self.plan_launch(pane, running);
		let resume_file = resume_argv
			.as_deref()
			.and_then(|argv| self.resume_file_for(pane.pane, argv));
		Restart { program, args, cwd, relaunched, typed, resume_file, awaits }
	}

	/// Starts `spawn`'s pane (its size, looks and limits) for `identity` in
	/// window key `window` as `restart` says: its program, arguments and
	/// folder in place of `spawn`'s, its line typed and its resume file run
	/// at the first prompt.
	///
	/// # Errors
	/// As [`Self::start`]; the resume file is removed then.
	pub(super) fn start_restart(
		&mut self,
		spawn: Spawn,
		restart: Restart,
		identity: Identity,
		window: String,
		session_env: Option<&[(String, String)]>,
		settings: Option<&Settings>,
	) -> Result<(), String> {
		let Restart { program, args, cwd, typed, resume_file, .. } = restart;
		let spawn = Spawn { program, args, cwd, ..spawn };
		if let Err(error) = self.start_with(&spawn, identity, window, SpawnContext {
			resume_file: resume_file.as_deref(),
			extra_env: &[],
			session_env,
			settings,
		}) {
			if let Some(path) = resume_file {
				let _ = std::fs::remove_file(path);
			}
			return Err(error);
		}
		if let Some(p) = self.panes.get_mut(&spawn.pane) {
			p.resume_file = resume_file;
			if let Some(line) = typed {
				p.type_line(line);
			}
		}
		Ok(())
	}

	/// How saved pane `pane`'s program starts again, `running` when its
	/// shell was running a command: an accepted OSC 7577 record's command
	/// ([`state::plan_resume`]), else the chat it reported, relaunched
	/// ([`state::relaunch`]) or typed at its shell's first prompt
	/// ([`state::typed_reopen`]), or its restartable command run again
	/// ([`state::rerun`], [`state::typed_rerun`]); else its login shell.
	pub(super) fn plan_launch(&self, pane: &PaneState, running: bool) -> Launch {
		let resume_plan = (!stencil_os::user::is_elevated())
			.then(stencil_os::user::current_id)
			.flatten()
			.and_then(|user| state::plan_resume(pane, &user, self.reopen_hooked()));
		let login = || profile::login_args(&pane.program);
		match resume_plan {
			Some(
				state::ResumePlan::Direct { program, args, cwd }
				| state::ResumePlan::ShellExec { program, args, cwd },
			) => Launch {
				program,
				args,
				cwd,
				relaunched: true,
				typed: None,
				resume_argv: None,
				awaits: None,
			},
			Some(state::ResumePlan::ShellFile { argv, cwd }) => Launch {
				program: pane.program.clone(),
				args: login(),
				cwd,
				relaunched: false,
				typed: None,
				resume_argv: Some(argv),
				awaits: None,
			},
			Some(state::ResumePlan::Blocked { dir }) => Launch {
				program:     pane.program.clone(),
				args:        login(),
				cwd:         pane.cwd.clone(),
				relaunched:  false,
				typed:       None,
				resume_argv: None,
				awaits:      Some(dir),
			},
			plan @ (None | Some(state::ResumePlan::Filtered { .. })) => {
				let (handle, flags, cwd) =
					if let Some(state::ResumePlan::Filtered { session, flags, cwd }) = plan {
						(Some(Handle::Acp(session)), flags, cwd)
					} else {
						let handle = pane
							.acp_session
							.clone()
							.map(Handle::Acp)
							.or_else(|| pane.omp_session_file.clone().map(Handle::Omp));
						(handle, String::new(), pane.cwd.clone())
					};
				let handle = handle.as_ref();
				let reopen = Reopen::Resume;
				let filter = |opening: Opening<'_>| {
					// The flags belong to Tern's launcher, not to a replacement
					// command.
					let command = (!flags.is_empty()).then(|| [opening.command, &flags].concat());
					let opening =
						Opening { command: command.as_deref().unwrap_or(opening.command), ..opening };
					self
						.filter_reopen(pane.pane, &cwd, &pane.program, pane.command.as_deref(), opening)
						.or(command)
				};
				let relaunch = state::relaunch(&pane.program, &pane.args, &cwd, handle, reopen, filter)
					.or_else(|| {
						pane
							.exited
							.is_none()
							.then(|| state::rerun(&pane.program, &pane.args))
							.flatten()
					});
				let relaunched = relaunch.is_some();
				let args = relaunch.unwrap_or_else(login);
				let typed = (pane.cut_off || running)
					.then(|| {
						state::typed_reopen(&pane.program, &pane.args, &cwd, handle, reopen, filter)
							.or_else(|| state::typed_rerun(&pane.args, pane.command.as_deref()))
					})
					.flatten();
				Launch {
					program: pane.program.clone(),
					args,
					cwd,
					relaunched,
					typed,
					resume_argv: None,
					awaits: None,
				}
			},
		}
	}

	/// A one-time `TERN_RESUME_FILE` running `argv` for pane `pane`'s shell
	/// at its first prompt.
	pub(super) fn resume_file_for(&self, pane: u64, argv: &[String]) -> Option<PathBuf> {
		let dir = self
			.saves
			.store
			.resume_dir()
			.or_else(|| state::state_dir().map(|d| d.join("resume")))?;
		state::write_resume_file(&dir, pane, argv)
	}

	/// Starts saved plugin block pane `pane` again in window key `window`:
	/// its block with the state it saved last, at its last size, on a blank
	/// screen.
	pub(super) fn restore_block(&mut self, pane: PaneState, window: String) {
		let spawn = Spawn {
			pane:      pane.pane,
			cwd:       pane.cwd,
			program:   String::new(),
			args:      Vec::new(),
			cols:      pane.cols,
			rows:      pane.rows,
			theme:     None,
			keep_open: pane.keep_open,
			prompt:    None,
			plugin:    pane.plugin,
			limits:    None,
			reopens:   None,
			folder_of: None,
		};
		if let Err(error) = self.start(&spawn, pane.identity, window) {
			tracing::warn!(id = spawn.pane, error = %error, "cannot restore plugin block");
			return;
		}
		if let Some(p) = self.panes.get_mut(&spawn.pane) {
			p.resize(pane.cols, pane.rows, pane.width, pane.height);
		}
	}
}

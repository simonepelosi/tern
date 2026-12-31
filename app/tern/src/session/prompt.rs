//! Tern's prompt engine next to the pseudoterminals: the session daemon
//! keeps one for its panes, and a session for the panes whose programs run
//! in its own process (headless sessions, a window without a daemon).
//!
//! A pane whose shell starts with a native prompt
//! ([`ShellIntegration::NativePrompt`](stencil_term::ShellIntegration), any
//! style) is opened with the shown [`PromptConfig`]: its screen draws its
//! bars that way, the engine computes that config's elements, and its
//! control file ([`PROMPT_FILE`]) tells its shell which style to leave room
//! for from its next prompt on — so a pick, or a preview while the user
//! hovers one, reaches every terminal at once. Its directory changes
//! (OSC 7) and the shell state it reports at each prompt
//! ([`stencil_term::Event::PromptState`]) are observed; the values the
//! engine computes off the loop go back to its screen
//! ([`stencil_term::Screen::set_prompt_values`]) — and, in the daemon, to
//! every window's mirror of it.

use std::{
	collections::HashMap,
	io,
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use stencil_term::{PromptConfig, ShellState, Values, prompt_bar::design::Clock};
use tern_prompt::Engine;

use super::Session;

/// The environment variable telling a shell which variables to report in
/// its state (`ShellState::env`), colon-separated.
#[cfg(native)]
pub const PROMPT_ENV: &str = "TERN_PROMPT_ENV";

/// The environment variable naming a native-prompt shell's control file:
/// one line, [`control_line`], which the shell reads at every prompt and
/// whose style it leaves room for (falling back to its spawn's
/// `native-prompt=` style and `TERN_PROMPT_COLUMNS` when the file is
/// missing or unreadable). Replaced whole (a new file renamed over it) on
/// every change, removed when the pane ends.
#[cfg(native)]
pub const PROMPT_FILE: &str = "TERN_PROMPT_FILE";

/// `TERN_PROMPT_ENV` for a native-prompt shell: every variable any segment
/// of the catalog watches (plus `PATH` and `HOME`), so a later layout or
/// style change needs no new shell.
#[cfg(native)]
pub fn prompt_env() -> (String, String) {
	(String::from(PROMPT_ENV), Engine::env_keys().join(":"))
}

/// Periodic cadence for the `time` segment under `config`: 1 s when the clock
/// displays seconds, 60 s otherwise (aligned to minute boundaries by the
/// engine).
fn time_cadence(config: &PromptConfig) -> Duration {
	match config.resolve().clock {
		Clock::H24Seconds => Duration::from_secs(1),
		Clock::H24 | Clock::H12 => Duration::from_secs(60),
	}
}

/// A control file's content for `config`: `<style>\t<columns>\n`, the
/// style's name and the blank columns its prompt takes
/// ([`PromptConfig::prompt_columns`]: the frame's start and the prompt
/// character it picks; `0` for
/// [`PromptStyle::Imported`](stencil_term::PromptStyle): the shell draws its
/// own).
pub fn control_line(config: &PromptConfig) -> String {
	format!("{}\t{}\n", config.style.name(), config.prompt_columns())
}

/// Tells temp control directories of one process apart.
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

/// Where the control files go.
enum Dir {
	/// A directory the owner keeps (the daemon's: its panes outlive this
	/// process across an upgrade).
	#[cfg(native)]
	Kept(PathBuf),
	/// A private temp directory made on first use and removed with the
	/// [`Prompts`] (a session's).
	Temp(Option<PathBuf>),
}

/// Per-pane state tracked locally so hot paths (`output()`) skip locking the
/// prompt engine mutex unless `timers_active` actually changes.
struct TrackedPane {
	state:         ShellState,
	timers_active: bool,
}

impl Default for TrackedPane {
	fn default() -> Self {
		Self { state: ShellState::default(), timers_active: true }
	}
}

/// One engine, the panes it tracks and their control files.
///
/// The engine (its worker threads) starts with the first pane opened.
pub struct Prompts {
	/// The engine, once a pane was opened.
	engine:  Option<Engine>,
	/// The panes it tracks, with the shell state each last reported
	/// (default before its first prompt) and cached timer activity.
	panes:   HashMap<u64, TrackedPane>,
	/// Where the control files go.
	dir:     Dir,
	/// What each pane's control file says ([`control_line`]).
	written: HashMap<u64, String>,
}

impl Default for Prompts {
	/// Control files in a private temp directory of their own.
	fn default() -> Self {
		Self::with_dir(Dir::Temp(None))
	}
}

impl Drop for Prompts {
	fn drop(&mut self) {
		if let Dir::Temp(Some(dir)) = &self.dir {
			let _ = std::fs::remove_dir_all(dir);
		}
	}
}

impl Prompts {
	/// Control files in `dir`, which outlives it.
	#[cfg(native)]
	pub fn in_dir(dir: PathBuf) -> Self {
		Self::with_dir(Dir::Kept(dir))
	}

	/// No engine yet, control files in `dir`.
	fn with_dir(dir: Dir) -> Self {
		Self { engine: None, panes: HashMap::new(), dir, written: HashMap::new() }
	}

	/// Removes every control file a kept directory holds (a daemon
	/// starting: none of its panes runs yet).
	#[cfg(native)]
	pub fn clear_files(&self) {
		if let Dir::Kept(dir) = &self.dir {
			let _ = std::fs::remove_dir_all(dir);
		}
	}

	/// The control directory, made (private to the user) when missing.
	fn dir(&mut self) -> io::Result<&Path> {
		let dir = match &mut self.dir {
			#[cfg(native)]
			Dir::Kept(dir) => dir.clone(),
			Dir::Temp(Some(dir)) => dir.clone(),
			Dir::Temp(made @ None) => {
				let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
				let name = format!("tern-prompt-{}-{n}", std::process::id());
				made.insert(std::env::temp_dir().join(name)).clone()
			},
		};
		stencil_os::fs::private_dirs()
			.recursive(true)
			.create(&dir)?;
		Ok(match &self.dir {
			#[cfg(native)]
			Dir::Kept(dir) => dir,
			Dir::Temp(Some(dir)) => dir,
			Dir::Temp(None) => unreachable!("made above"),
		})
	}

	/// Pane `pane`'s control file.
	fn file(&mut self, pane: u64) -> io::Result<PathBuf> {
		Ok(self.dir()?.join(pane.to_string()))
	}

	/// Points pane `pane`'s control file at `config` unless it already
	/// says the same: a new file renamed over the old one, so a shell never
	/// reads half a line.
	fn write(&mut self, pane: u64, config: &PromptConfig) -> io::Result<PathBuf> {
		let file = self.file(pane)?;
		let line = control_line(config);
		if self.written.get(&pane) != Some(&line) {
			let part = file.with_extension("part");
			std::fs::write(&part, &line)?;
			std::fs::rename(&part, &file)?;
			self.written.insert(pane, line);
		}
		Ok(file)
	}

	/// Writes the control file of pane `pane`, about to start with
	/// `config` shown, and returns the environment its shell gets:
	/// [`PROMPT_ENV`] and (unless the file could not be written)
	/// [`PROMPT_FILE`].
	#[cfg(native)]
	pub fn prepare(&mut self, pane: u64, config: &PromptConfig) -> Vec<(String, String)> {
		let mut env = vec![prompt_env()];
		match self.write(pane, config) {
			Ok(file) => env.push((String::from(PROMPT_FILE), file.to_string_lossy().into_owned())),
			Err(error) => {
				tracing::warn!(id = pane, error = %error, "cannot write the pane's prompt control file");
			},
		}
		env
	}

	/// Starts tracking `pane`, which works in `cwd`, with `config` shown:
	/// its control file says its style and width, the engine computes its
	/// elements;
	/// `wake` is called (from a worker thread) whenever [`Prompts::drain`]
	/// has values. Opening a tracked pane again (its program restarted)
	/// starts it afresh.
	#[cfg(native)]
	pub fn open(
		&mut self,
		wake: stencil_thread::Wake,
		pane: u64,
		config: &PromptConfig,
		cwd: &Path,
	) {
		if let Err(error) = self.write(pane, config) {
			tracing::warn!(id = pane, error = %error, "cannot write the pane's prompt control file");
		}
		let engine = self.engine.get_or_insert_with(|| Engine::new(wake));
		if self.panes.insert(pane, TrackedPane::default()).is_some() {
			engine.close(pane);
		}
		engine.open(pane, config.elements());
		engine.set_time_cadence(pane, Some(time_cadence(config)));
		engine.observe(pane, cwd, &ShellState::default(), false);
	}

	/// Whether `pane` is tracked.
	pub fn tracks(&self, pane: u64) -> bool {
		self.panes.contains_key(&pane)
	}

	/// The panes tracked.
	pub fn panes(&self) -> impl Iterator<Item = u64> + '_ {
		self.panes.keys().copied()
	}

	/// `pane` works in `cwd` now, or (`state`) its shell reported its state
	/// — at a new prompt (`new_prompt`) or while one is up. Untracked panes
	/// are ignored.
	pub fn observe(&mut self, pane: u64, cwd: &Path, state: Option<ShellState>, new_prompt: bool) {
		let (Some(engine), Some(known)) = (&self.engine, self.panes.get_mut(&pane)) else {
			return;
		};
		if let Some(state) = state {
			known.state = state;
		}
		engine.observe(pane, cwd, &known.state, new_prompt);
	}

	/// `pane` shows `config` now: its shell leaves room for its prompt (style
	/// and width) from its next prompt on, and the engine computes its
	/// elements.
	pub fn set_config(&mut self, pane: u64, config: &PromptConfig) {
		if !self.panes.contains_key(&pane) {
			return;
		}
		if let Err(error) = self.write(pane, config) {
			tracing::warn!(id = pane, error = %error, "cannot write the pane's prompt control file");
		}
		if let Some(engine) = &self.engine {
			engine.set_elements(pane, config.elements());
			engine.set_time_cadence(pane, Some(time_cadence(config)));
		}
	}

	/// Sets whether periodic (`Watch::every`) prompt timers run for `pane`
	/// (paused when the pane is unseen or its prompt bar is down while a
	/// command runs). Checks tracked state before touching the engine mutex.
	pub fn set_timers_active(&mut self, pane: u64, active: bool) {
		let Some(tracked) = self.panes.get_mut(&pane) else {
			return;
		};
		if tracked.timers_active == active {
			return;
		}
		tracked.timers_active = active;
		if let Some(engine) = &self.engine {
			engine.set_timers_active(pane, active);
		}
	}

	/// Whether periodic prompt timers are currently active for tracked `pane`.
	#[cfg(test)]
	pub fn timers_active(&self, pane: u64) -> Option<bool> {
		self.panes.get(&pane).map(|t| t.timers_active)
	}

	/// Stops tracking `pane` (its program ended, it closed, or it never
	/// started) and removes its control file.
	pub fn close(&mut self, pane: u64) {
		if self.written.remove(&pane).is_some()
			&& let Ok(file) = self.file(pane)
		{
			let _ = std::fs::remove_file(file);
		}
		if self.panes.remove(&pane).is_some()
			&& let Some(engine) = &self.engine
		{
			engine.close(pane);
		}
	}

	/// Fresh values of the tracked panes whose values changed since the
	/// last call.
	pub fn drain(&self) -> Vec<(u64, Arc<Values>)> {
		let Some(engine) = &self.engine else {
			return Vec::new();
		};
		let mut fresh = engine.drain();
		fresh.retain(|(pane, _)| self.panes.contains_key(pane));
		fresh
	}
}

impl Session {
	/// How native prompts look on every terminal now: the preview while
	/// one is shown ([`Self::preview_prompt`]), else the settings'.
	pub(super) fn shown_prompt(&self) -> &PromptConfig {
		self.looks.preview.as_ref().unwrap_or(&self.looks.prompt)
	}

	/// Whether a prompt preview is shown ([`Self::preview_prompt`]).
	pub const fn prompt_previewing(&self) -> bool {
		self.looks.preview.is_some()
	}

	/// Shows native prompts as `preview` says on every terminal (every
	/// daemon's and those running here), without saving it: their bars
	/// re-render at once and their shells leave room for its style from
	/// their next prompt on. `None` goes back to the settings' config; so
	/// does saving the settings ([`Self::apply_prompt_config`]).
	pub fn preview_prompt(&mut self, preview: Option<PromptConfig>) {
		if preview == self.looks.preview {
			return;
		}
		self.looks.preview = preview;
		for client in self.clients() {
			client.prompt_preview(self.looks.preview.clone());
		}
		self.show_prompt();
	}

	/// Applies a changed
	/// [`Settings::prompt_config`](crate::settings::Settings::prompt_config),
	/// ending any preview: every native prompt (every daemon's and those
	/// running here) takes it at once, and so do those started from now
	/// on.
	pub(super) fn apply_prompt_config(&mut self) {
		let config = self.settings.prompt_config();
		if config == self.looks.prompt && self.looks.preview.is_none() {
			return;
		}
		self.looks.prompt = config;
		self.looks.preview = None;
		for client in self.clients() {
			client.prompt_config(self.looks.prompt.clone());
		}
		self.show_prompt();
	}

	/// Shows [`Self::shown_prompt`] on the native prompts running here.
	fn show_prompt(&mut self) {
		let shown = self.shown_prompt().clone();
		for pane in &mut self.panes {
			let Some(term) = pane.term.as_mut().filter(|_| self.prompts.tracks(pane.id)) else {
				continue;
			};
			term.screen_mut().set_prompt_config(shown.clone());
			self.prompts.set_config(pane.id, &shown);
		}
		self.touch();
	}

	/// Hands the engine's fresh values to the screens of the panes running
	/// here, and stops computing for those whose programs ended; true when
	/// a screen took values.
	pub(super) fn poll_prompts(&mut self) -> bool {
		let ended: Vec<u64> = self
			.prompts
			.panes()
			.filter(|&id| !self.panes.iter().any(|p| p.id == id && p.term.is_some()))
			.collect();
		for id in ended {
			self.prompts.close(id);
		}
		let mut changed = false;
		for (id, values) in self.prompts.drain() {
			let pane_term = self
				.panes
				.iter_mut()
				.find(|p| p.id == id)
				.and_then(|p| p.term.as_mut());
			if let Some(term) = pane_term {
				term.screen_mut().set_prompt_values(values);
				changed = true;
			}
		}
		changed
	}
}

#[cfg(all(test, native))]
mod tests {
	use stencil_term::{PromptStyle, prompt_bar::design::PromptChar};

	use super::*;

	#[test]
	fn a_control_file_says_the_shown_style_from_spawn_to_end_and_goes_with_its_pane() {
		let mut prompts = Prompts::default();
		let lean = PromptConfig { style: PromptStyle::Lean, ..PromptConfig::default() };
		let env = prompts.prepare(7, &lean);
		assert_eq!(env[0].0, PROMPT_ENV);
		assert!(env[0].1.split(':').any(|key| key == "PATH"), "{env:?}");
		let file = PathBuf::from(
			&env
				.iter()
				.find(|(key, _)| key == PROMPT_FILE)
				.expect("file")
				.1,
		);
		assert!(file.is_absolute());
		let read = || std::fs::read_to_string(&file).expect("control file");
		assert_eq!(read(), control_line(&lean));
		assert_eq!(read(), format!("lean\t{}\n", lean.prompt_columns()));

		prompts.open(stencil_thread::Wake::Noop, 7, &lean, Path::new("/"));
		// A wider prompt character takes more columns at the next prompt.
		let mut wide = lean.clone();
		wide.parts.char = Some(PromptChar::custom("λλ").expect("two columns"));
		assert!(wide.prompt_columns() > lean.prompt_columns());
		prompts.set_config(7, &wide);
		assert_eq!(read(), format!("lean\t{}\n", wide.prompt_columns()));
		// Imported leaves the room to the shell.
		prompts.set_config(7, &PromptConfig::default());
		assert_eq!(read(), "imported\t0\n");
		// An untracked pane's file is not written.
		prompts.set_config(8, &lean);
		assert!(!file.with_file_name("8").exists());

		prompts.close(7);
		assert!(!file.exists(), "removed with its pane");
		let dir = file.parent().expect("dir").to_path_buf();
		drop(prompts);
		assert!(!dir.exists(), "a session's directory goes with it");
	}
}

//! Offscreen session: a [`Harness`] app and its companion documents on a GPU
//! without a window, driven by scenario and control commands on a virtual
//! clock.
//!
//! Time only moves on `wait`, settles and the harness's implicit waits (page
//! load plus 900 ms after boot, 300 ms after a mid-scenario `size`, 12 ms per
//! typed key), in 120 Hz frames that advance every document and tick its
//! app when there is work, like a real display. Background work (workers
//! waking the app) is applied between frames. A command waiting for it
//! ([`Settle::Until`], [`Awaiting::Work`]) holds virtual time still
//! meanwhile, still drawing frames as results land, so how long the work
//! takes in real time never shows in a shot and the same script shoots the
//! same pixels; a recording films such a wait at its real pace instead. Only
//! waits on the app's own clock ([`Awaiting::Clock`]) move it, a frame at a
//! time. Work a frame's time coming due starts off the app's UI thread (a
//! plugin's timer on its worker:
//! [`Doc::clock_work`](stencil_window::Doc::clock_work)) holds virtual time
//! at that frame the same way until it is done, so it shows at the time it
//! came due.
//! Before the app boots, the session pins the process's wall clock and random
//! seed ([`stencil_time::clock::pin`]: [`PINNED_NOW`], [`PINNED_SEED`]), so
//! every run sees the same dates and randomness, and durations the app
//! measures on its thread follow virtual time
//! ([`stencil_time::clock::set_virtual`]).
//! Input commands synthesize the events Playwright sends; gestures (`pinch`,
//! `rotate`, `smart-magnify`, `swipe`, `force-click`, `touch`) send the
//! platform events a host would, through the window driver's translation,
//! their steps one frame apart on the virtual clock. `shot` renders the
//! target document to a PNG plus a layout dump; `record` films it
//! ([`crate::record`]), time stepping onto each of its frames.
//!
//! Native menus ([`Menus`]) are not drawn (shots never show them): after
//! every command and frame, a document's context-menu requests open (or
//! close) its headless context menu, which `menu <id>` chooses from and
//! `menu-close` or the next input command dismisses, like a real modal
//! menu; `menu <id>` reaches the menu bar, Dock and tray menus too. `a11y`
//! actions go to the document as a window's assistive-technology requests do.
//! The session keeps its own primary selection, as Linux hosts do: a
//! document's selected text replaces it, and a paste request (a middle
//! click in a code view or terminal, `click X Y middle`) pastes it as Edit ▸
//! Paste pastes the clipboard: the document's own paste first, else at the
//! focused caret.
//!
//! After every frame's settle the session lends each document to the app's
//! extensions with the headless clipboard
//! ([`Extension::synced`](stencil_window::Extension::synced); `stencil_window::system`
//! records the document's system requests there). Like a window, a session
//! splits `--open-url` / `--open-file` out of its arguments and hands them
//! to the main document's extensions as `OpenUrl` / `OpenFiles` host events
//! when each scenario opens
//! ([`Extension::host_event`](stencil_window::Extension::host_event)).
//!
//! With frame timing on ([`Session::set_perf`]), every frame the window would
//! draw is also painted and rendered offscreen exactly like a window frame,
//! and its phases are recorded ([`stencil_window::perf`]).
//!
//! The session lends itself to the main document's extensions as their
//! [`Driver`] ([`SessionDriver`]; `stencil-devtools`' `Devtools`, whose
//! `devtools` opens the companion `devtools`): it serves them after every
//! frame's update of the main document and lets them see input to the main
//! document first (the devtools' picking swallows what it takes), and they
//! run their own command words
//! ([`Extension::command`](stencil_window::Extension::command)). Their timeline
//! runs, pauses and seeks the main document's alone, and their media
//! emulation overrides the settings `appearance`, `reduce-motion`, … and
//! `window-focus` give the main document until released, when the latest
//! of those apply again. The documents they open ([`Driver::open`]) are
//! companions that sit out while their extensions are served.

use std::{
	fs,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use stencil_platform as platform;
use stencil_thread::Wake;
use stencil_trace::{errln, outln};
use stencil_ui::{
	Document, EventKind, HostRequest, InputEvent, Modifiers, NodeId, Pointer, PointerButton,
	a11y::accesskit::ActionRequest,
	gfx::{self, Gpu, Renderer},
};
use stencil_window::{
	ClipboardData, DocClock, Driver, Emulation, Extensions, FrameState, FrameTick, FrameTiming,
	GpuMemory, Lent, MAIN, Menus, Mode, Opening, Pane, Synced, SystemMedia, Timeline,
	grammar::tokenize,
	no_menus_json,
	perf::{self, Perf},
	swallowed_release,
};

use crate::{
	Awaiting, CommandError, Harness, Settle,
	capture::{Caret, capture, release_images},
	commands::{Commands, Owner},
	control::{self, Control, PerfCmd},
	dump,
	record::Recording,
	scenario::{
		self, ClickButton, ClickTarget, Command, Op, Record, ScenarioError, Step, World as _,
	},
	synth::{self, Script},
};

mod driver;
mod exec;
mod extensions;
#[cfg(desktop)]
pub(crate) mod film;
mod frames;
mod input;
mod run;

use driver::SessionDriver;
pub use run::{run_file, run_file_observed};
use stencil_math::Vec2;

/// The wall clock headless sessions pin ([`stencil_time::clock`]): the
/// reference harness's fixed `Date`, 2026-09-27T12:00:00Z.
pub const PINNED_NOW: jiff::Timestamp = jiff::Timestamp::constant(1_790_510_400, 0);
/// The random seed headless sessions pin ([`stencil_time::clock::seed`]).
pub const PINNED_SEED: u64 = 7;

/// One display frame at 120 Hz, in ms.
pub const FRAME_MS: f64 = 1000.0 / 120.0;
/// From the page's boot-time CSS animations starting (the document is built
/// ~30 ms into navigation) to `document.fonts.ready` resolving in the
/// harness's `openPage`, measured in headless Chromium: 140–170 ms.
const LOAD_MS: f64 = 150.0;
/// The harness lets the page settle this long after fonts are ready before
/// the first command (`openPage` in `tools/ref/capture.ts`).
const BOOT_MS: f64 = 900.0;

/// Virtual time a session lets pass after boot before its first command:
/// [`LOAD_MS`] + [`BOOT_MS`], unless `STENCIL_BOOT_SETTLE_MS` names another
/// non-negative duration. `0` starts the scenario on the app's first frame, so
/// `wait MS`, `freeze-anims`, `shot` shoots the frame MS ms into the app's run
/// (bench/friend's starter does).
fn boot_settle_ms() -> f64 {
	std::env::var("STENCIL_BOOT_SETTLE_MS")
		.ok()
		.and_then(|ms| ms.parse::<f64>().ok())
		.filter(|ms| *ms >= 0.0)
		.unwrap_or(LOAD_MS + BOOT_MS)
}
/// The harness's settle after a mid-scenario viewport change.
pub const RESIZE_MS: f64 = 300.0;
/// Playwright `keyboard.type` delay per key in the harness.
pub const TYPE_DELAY_MS: f64 = 12.0;
/// Playwright `mouse.move` steps in the harness.
pub const MOVE_STEPS: u32 = 4;
/// How long a wait for background work blocks for a result before it draws
/// a frame anyway (virtual time standing still).
const WORK_POLL: Duration = Duration::from_millis(20);
/// The most virtual time a `shot` lets motion under way take to finish
/// ([`Session::settle_motion`]), in ms.
const SETTLE_MS: f64 = 2000.0;
/// An app timer due this soon (ms) after the motion a shot waits for ends
/// still belongs to it: the timer ending a kit exit comes due as its fade
/// ends.
const SETTLE_TIMER_MS: f64 = 50.0;
/// The most a shot waits (ms) for the app's tick to stop asking for frames
/// while no finite style motion runs: long enough for its own motion (peek,
/// park, Mission Control), bounded for a tick that never idles (a
/// connecting spinner).
const SETTLE_TICK_MS: f64 = 600.0;

/// Viewport size in CSS px and device scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
	/// Width in CSS px.
	pub width:  f32,
	/// Height in CSS px.
	pub height: f32,
	/// Device px per CSS px.
	pub scale:  f32,
}

impl Viewport {
	/// `options`' content size at `scale`.
	pub const fn of(options: &platform::WindowOptions, scale: f32) -> Self {
		Self { width: options.size.w, height: options.size.h, scale }
	}
}

/// Wall time of the last frame's phases, in ms.
#[derive(Clone, Copy, Debug, Default)]
struct Timings {
	/// Document update.
	update: f64,
	/// Render + readback of the last shot.
	render: f64,
}

/// Milliseconds since `start`.
fn ms_since(start: Instant) -> f64 {
	start.elapsed().as_secs_f64() * 1000.0
}

/// Per-document driver state.
struct Slot<A: 'static> {
	/// `target` name.
	name:        &'static str,
	/// Its window's title: the accessibility tree's root name.
	title:       String,
	/// Offscreen renderer (pipelines, atlases and caches stay warm across
	/// scenarios; glyph keys are per document, so one per document).
	renderer:    Renderer,
	/// Current viewport.
	viewport:    Viewport,
	/// The app and document work due on the next display frame.
	frame_state: FrameState,
	/// Rendered without a white backdrop, keeping the alpha (vibrancy and
	/// bare windows, [`platform::WindowOptions::translucent`]).
	transparent: bool,
	/// Pointer position in viewport CSS px.
	pointer:     platform::Vec2,
	/// Fingers the scenario holds on its touch screen.
	touches:     synth::Touches,
	/// The modifier keys the scenario holds down (`keydown Meta` until
	/// `keyup Meta`): its pointer and key events report them, as a host's do.
	held:        Modifiers,
	/// The app's extensions around the document
	/// ([`App::extensions`](stencil_window::App::extensions); headless, only
	/// their [`Extension::updated`](stencil_window::Extension::updated)
	/// runs).
	extensions:  Extensions<A>,
}

/// One document the session drives: its pane, driver state and how it came.
struct Hosted<A: 'static> {
	/// Its pane.
	pane:   HostedPane,
	/// Its driver state.
	slot:   Slot<A>,
	/// An extension of the main document opened it ([`Driver::open`]): it
	/// sits out while they are served and closes on [`Driver::close`].
	opened: bool,
	/// It sits out while the main document's extensions are served
	/// ([`Session::serve_extensions`]): no frames, input or lookups reach it.
	parked: bool,
}

/// Whose pane a hosted document is.
enum HostedPane {
	/// The app's own ([`Session::app`]): the main document.
	App,
	/// A companion's.
	Companion(Box<dyn Pane>),
}

impl HostedPane {
	/// The pane, `app` standing in for the main document's.
	fn get<'a>(&'a mut self, app: &'a mut dyn Pane) -> &'a mut dyn Pane {
		match self {
			Self::App => app,
			Self::Companion(pane) => &mut **pane,
		}
	}
}

/// A headless app instance with its GPU, renderers and virtual clocks.
pub struct Session<A: Harness> {
	/// GPU device.
	gpu:      Gpu,
	/// What the app boots from.
	launch:   Launch,
	/// The app (the main document).
	app:      A,
	/// The app's command sets: which one reads a line.
	commands: Commands,
	/// Every document, main first, then its companions in the order they
	/// opened.
	docs:     Vec<Hosted<A>>,
	/// Index into [`Session::docs`] of the document input commands go to.
	target:   usize,
	/// Serving the main document's extensions.
	ext:      Serving,
	/// Wakes from worker threads.
	wake:     Wakes,
	/// The system settings the documents see.
	media:    Media,
	/// The virtual clocks.
	clock:    Clock,
	/// The headless clipboard, primary selection and host requests.
	host:     HostIo,
	/// Whether and why the window would draw the next frame.
	pacing:   Pacing,
	/// Frame timing, shot costs and the running recording.
	profile:  Profile,
	/// The running scenario and what every scenario plays with.
	scene:    Scene<A>,
}

/// What the app boots from: its launch split into arguments and open
/// requests.
struct Launch {
	/// Arguments the app boots from (without the launch's open requests).
	args:  Vec<String>,
	/// The launch's open requests, delivered when a scenario opens.
	opens: Vec<platform::Event>,
}

/// The state of serving the main document's extensions
/// ([`Session::serve_extensions`]).
#[derive(Default)]
struct Serving {
	/// The main document's extensions are being served.
	serving: bool,
	/// The running extension command changed documents
	/// ([`Driver::changed`]): a frame follows it.
	changed: bool,
}

/// The channel worker threads wake the session through.
struct Wakes {
	/// Wakes from worker threads.
	rx: flume::Receiver<()>,
	/// The sender behind [`Wakes::rx`].
	tx: flume::Sender<()>,
}

/// The system's settings and the extensions' overrides of them, as the
/// main document sees them.
#[derive(Default)]
struct Media {
	/// The system's appearance and accessibility settings (`appearance`,
	/// `reduce-motion`, …, `window-focus` of the main document).
	system:   SystemMedia,
	/// What the main document was last told of them.
	applied:  Option<SystemMedia>,
	/// The extensions' overrides of [`Media::system`] for the main
	/// document ([`Driver::emulate`]).
	emulated: Emulation,
	/// `battery on`: every document's endless animations sample at half the
	/// ambient rates ([`stencil_ui::anim::Pace::Saving`]).
	battery:  bool,
}

/// The virtual clocks and frame count.
struct Clock {
	/// Virtual app time in ms.
	now:      f64,
	/// Document timeline time in ms (stops while frozen).
	doc_now:  f64,
	/// `freeze-anims` is in effect.
	frozen:   bool,
	/// The clock moves under the stopped timeline (`advance`, `motion-at`):
	/// [`Clock::doc_now`] runs, app timers fire and the app ticks, while
	/// every document holds its style motion still
	/// ([`stencil_ui::Document::hold_animations`]).
	holding:  bool,
	/// [`Clock::doc_now`] of the last input or world command, which starts
	/// the app's own motion: `motion-at MS` moves the clock to `MS` past it.
	trigger:  f64,
	/// [`Clock::now`] of the last input: for
	/// [`stencil_window::INPUT_HOLD_MS`] after it the documents run their
	/// motion every frame, as a window's do
	/// ([`stencil_ui::anim::FramePolicy::interacting`]).
	input_at: f64,
	/// The main document's timeline over [`Clock::doc_now`]: the
	/// extensions' playback rate and pause ([`Driver::timeline`]).
	main:     DocClock,
	/// Frames run since the documents were created.
	frames:   u64,
}

/// The headless host's clipboard, primary selection and request queue.
#[derive(Default)]
struct HostIo {
	/// What the app copied, every flavor (the headless clipboard), or what
	/// the scenario's `clipboard` command put there.
	clipboard: ClipboardData,
	/// The primary selection a document set (the headless one), which a
	/// middle click pastes.
	primary:   Option<String>,
	/// The target's host requests, drained after each input (reused).
	requests:  Vec<HostRequest>,
}

/// Whether the window would draw the next frame, and the input cost
/// charged to it.
struct Pacing {
	/// The window would draw the next frame: input, a command or a resize
	/// since the last frame, or the last frame animated.
	wants:     bool,
	/// Input handling time (ms) since the last drawn frame.
	input_ms:  f64,
	/// Thread CPU time (ms) of that input handling.
	input_cpu: f64,
	/// `serve` between commands: when the documents were last brought up
	/// to date ([`Session::idle`]).
	idle_at:   Option<Instant>,
	/// The last idle frame animated.
	idle_more: bool,
	/// The main document's tick asked for another frame on the last display
	/// frame (the app's own motion under way: [`Session::settle_motion`]).
	ticking:   bool,
}

/// Timing of frames and shots, and the video being filmed.
#[derive(Default)]
struct Profile {
	/// Phase timings of the last frame / shot.
	timings:    Timings,
	/// Offscreen frame timing, when on.
	perf:       Option<Perf>,
	/// Scenario captures publish reproducible costs instead of wall time.
	shot_costs: bool,
	/// The video `record` is filming.
	recording:  Option<Recording>,
	/// A take being sampled for a native film.
	#[cfg(desktop)]
	take:       Option<Box<film::Recorder>>,
}

/// The running scenario's naming and the steps and sheets every scenario
/// plays with.
struct Scene<A: Harness> {
	/// Scenario name (layout dump header).
	name:    String,
	/// Where shots go.
	out_dir: PathBuf,
	/// Appended to shot names (`-dark`).
	suffix:  &'static str,
	/// Steps every scenario plays first, right after its leading `size`
	/// commands ([`Session::set_prelude`]).
	prelude: Vec<Step<A::World>>,
	/// Where every scenario's style sheets are read again from before it
	/// plays ([`Session::set_sheets`]).
	sheets:  Option<PathBuf>,
}

/// Why a scenario run failed.
#[derive(Debug)]
pub enum RunError {
	/// The scenario file could not be read.
	Read {
		/// The file.
		path:   PathBuf,
		/// The I/O error.
		source: std::io::Error,
	},
	/// The scenario does not parse.
	Parse(ScenarioError),
	/// A step failed.
	Step {
		/// The scenario file.
		file:    String,
		/// 1-based line.
		line:    usize,
		/// The step's source text.
		src:     String,
		/// What went wrong.
		message: String,
	},
}

impl std::fmt::Display for RunError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Read { path, source } => f.write_str(&stencil_i18n::tr!(
				"session.read_failed",
				path = path.to_string_lossy(),
				error = source.to_string(),
			)),
			Self::Parse(error) => std::fmt::Display::fmt(error, f),
			Self::Step { file, line, src, message } => f.write_str(&stencil_i18n::tr!(
				"session.step_failed",
				file = file,
				line = *line,
				source = src,
				message = message,
			)),
		}
	}
}

impl std::error::Error for RunError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::Read { source, .. } => Some(source),
			Self::Parse(error) => error.source(),
			Self::Step { .. } => None,
		}
	}
}

impl From<ScenarioError> for RunError {
	fn from(error: ScenarioError) -> Self {
		Self::Parse(error)
	}
}

/// Overrides for a scenario's viewport (`shot --size WxH@S`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SizeOverride {
	/// Forces the initial viewport size in CSS px, replacing leading `size`
	/// commands.
	pub size:  Option<platform::Size>,
	/// Default device scale (a `size W H S` command still overrides it).
	pub scale: Option<f32>,
}

/// Why a command failed: a message, an app command the app does not
/// implement (scenario files skip those), or the end of what applies
/// (scenario files stop there).
#[derive(Debug)]
pub enum ExecError {
	/// Not implemented by the app.
	Unsupported(&'static str),
	/// Failed.
	Failed(String),
	/// [`CommandError::Stop`].
	Stop(String),
}

impl From<String> for ExecError {
	fn from(message: String) -> Self {
		Self::Failed(message)
	}
}

impl From<CommandError> for ExecError {
	fn from(err: CommandError) -> Self {
		match err {
			CommandError::Unsupported(what) => Self::Unsupported(what),
			CommandError::Failed(message) => Self::Failed(message),
			CommandError::Stop(reason) => Self::Stop(reason),
		}
	}
}

impl std::fmt::Display for ExecError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Unsupported(what) => {
				write!(f, "{}", stencil_i18n::tr!("session.unsupported", what = *what))
			},
			Self::Failed(message) => f.write_str(message),
			Self::Stop(reason) => {
				write!(f, "{}", stencil_i18n::tr!("session.stopped", reason = reason))
			},
		}
	}
}

impl<A: Harness> Session<A> {
	/// Opens the GPU (the system's pick, under the GPU environment
	/// variables: [`stencil_window::gpu_options`]) and boots the app from
	/// `args` (not laid out yet; call [`Session::open`] before running
	/// commands).
	///
	/// # Errors
	/// A bad `STENCIL_GPU`, no GPU, a GPU whose driver refuses the renderer's
	/// pipelines, or the app does not boot.
	pub fn new(args: Vec<String>) -> Result<Self, String> {
		let options =
			stencil_window::gpu_options(gfx::GpuOptions::default()).map_err(|e| e.to_string())?;
		let gpu = Gpu::with_options(options).map_err(|e| e.to_string())?;
		// Pipelines the first renderer builds next anyway, plus the drawable
		// copies a first scroll needs, built off this thread (`Gpu::warm`),
		// and the effects a window would build after its first frame: every
		// headless frame draws them.
		gpu.warm().map_err(|e| e.to_string())?;
		gpu.warm_background();
		let launch = platform::split_launch(args);
		let cwd = std::env::current_dir().unwrap_or_default();
		let opens = stencil_window::opens(launch.urls, launch.files, &cwd);
		let args = launch.args;
		// Before boot: apps read the clock and seed while booting.
		stencil_time::clock::pin(PINNED_NOW, PINNED_SEED);
		stencil_i18n::pin(stencil_i18n::Locale::EN);
		stencil_i18n::set_harness_locale(None);
		// The host's numeric punctuation is no more reproducible than its
		// language.
		stencil_i18n::set_system_separators(None);
		// Durations the app measures follow virtual time from the start.
		stencil_time::clock::set_virtual(0.0);
		let app = A::boot(&args, Mode::Headless)?;
		let (wake, wakes) = flume::bounded(1);
		let window = A::window();
		let viewport = Viewport::of(&window, 2.0);
		let slot = Slot {
			name: MAIN,
			transparent: window.translucent(),
			title: window.title,
			renderer: Renderer::new(&gpu),
			viewport,
			frame_state: FrameState::default(),
			pointer: Vec2::new(viewport.width / 2.0, viewport.height / 2.0),
			touches: synth::Touches::default(),
			held: Modifiers::default(),
			extensions: A::extensions(),
		};
		let mut session = Self {
			gpu,
			launch: Launch { args, opens },
			app,
			commands: Commands::of::<A>(),
			docs: vec![Hosted { pane: HostedPane::App, slot, opened: false, parked: false }],
			target: 0,
			ext: Serving::default(),
			wake: Wakes { rx: wakes, tx: wake },
			media: Media::default(),
			clock: Clock {
				now:      0.0,
				doc_now:  0.0,
				frozen:   false,
				holding:  false,
				trigger:  0.0,
				input_at: f64::NEG_INFINITY,
				main:     DocClock::default(),
				frames:   0,
			},
			host: HostIo::default(),
			pacing: Pacing {
				wants:     true,
				input_ms:  0.0,
				input_cpu: 0.0,
				idle_at:   None,
				idle_more: false,
				ticking:   false,
			},
			profile: Profile::default(),
			scene: Scene {
				name:    String::new(),
				out_dir: PathBuf::new(),
				suffix:  "",
				prelude: Vec::new(),
				sheets:  None,
			},
		};
		session.attach();
		Ok(session)
	}

	/// Makes scenario source `source` (from `file`, for errors) play at the
	/// start of every scenario this session runs, after its leading `size`
	/// commands: a device to emulate, a plugin to load (`<app> shot
	/// --prelude`, `<app> audit --prelude`).
	///
	/// # Errors
	/// A line does not read.
	pub fn set_prelude(&mut self, source: &str, file: &str) -> Result<(), ScenarioError> {
		self.scene.prelude = scenario::parse::<A::World>(&self.commands, source, file)?;
		Ok(())
	}

	/// Makes every scenario this session runs read the style sheets of the
	/// app's documents (its own and its companions') again before it plays
	/// ([`Self::reload_sheets`]), each compiled sheet's file looked up from
	/// `dir` and its parents as `css reload DIR` does on a control endpoint:
	/// CSS edited after the build is shot without a rebuild (`<app> shot
	/// --css`, `<app> serve --css`). Sheets with no file there keep their
	/// compiled text, as do documents opened later (`DevTools`).
	pub fn set_sheets(&mut self, dir: PathBuf) {
		self.scene.sheets = Some(dir);
	}

	/// Reads the style sheets of every document the app opened (its own and
	/// its companions', parked ones included) again from
	/// [`Self::set_sheets`]'s directory, reporting parse errors: before each
	/// scenario of `shot --css`, and as `serve --css` starts.
	pub fn reload_sheets(&mut self) {
		let Some(dir) = self.scene.sheets.clone() else {
			return;
		};
		let mut read = 0;
		for i in 0..self.docs.len() {
			let reloads = control::reload_sheets(self.pane(i).doc(), &dir);
			for reload in &reloads {
				let Ok(errors) = &reload.outcome else {
					continue;
				};
				read += 1;
				for error in errors {
					errln!(
						"{}",
						stencil_i18n::tr!(
							"session.css_diagnostic",
							path = reload.file.to_string_lossy(),
							line = error.line,
							column = error.column,
							message = &error.message,
						),
					);
				}
			}
		}
		outln!(
			"{}",
			stencil_i18n::tr!("session.css_reloaded", read = read, path = dir.to_string_lossy()),
		);
	}

	/// Wires the documents to the wake channel and adopts the app's
	/// companions (keeping renderers of documents that already had one).
	fn attach(&mut self) {
		let wake = Wake::Channel(self.wake.tx.clone());
		Pane::gpu_opened(&mut self.app, &self.gpu.info);
		Pane::waker(&mut self.app, wake.clone());
		// What the extensions opened went with the old document.
		self.docs.truncate(1);
		// A rebooted app has a new document.
		self.docs[0].slot.extensions = A::extensions();
		for c in self.app.companions() {
			let mut doc = c.doc;
			doc.gpu_opened(&self.gpu.info);
			doc.waker(wake.clone());
			let viewport = Viewport::of(&c.options, self.docs[0].slot.viewport.scale);
			let slot = Slot {
				name: c.name,
				transparent: c.options.translucent(),
				title: c.options.title,
				renderer: Renderer::new(&self.gpu),
				viewport,
				frame_state: FrameState::default(),
				pointer: Vec2::new(viewport.width / 2.0, viewport.height / 2.0),
				touches: synth::Touches::default(),
				held: Modifiers::default(),
				extensions: A::extensions(),
			};
			let pane = HostedPane::Companion(doc);
			self
				.docs
				.push(Hosted { pane, slot, opened: false, parked: false });
		}
		self.apply_pace();
	}

	/// The pace a window would set: half rates on battery, every frame while
	/// the timeline stands still.
	const fn pace(&self) -> stencil_ui::anim::Pace {
		stencil_ui::anim::Pace::of(self.media.battery, self.clock.frozen)
	}

	/// Whether input came moments ago ([`Clock::input_at`]).
	fn interacting(&self) -> bool {
		self.clock.now - self.clock.input_at < stencil_window::INPUT_HOLD_MS
	}

	/// Has every document (the parked ones too) sample its animations at the
	/// session's pace ([`Session::pace`]), every frame for a moment after
	/// input ([`Clock::input_at`]).
	fn apply_pace(&mut self) {
		let (pace, interacting) = (self.pace(), self.interacting());
		set_pace(Pane::doc(&mut self.app), pace, interacting);
		for hosted in &mut self.docs {
			if let HostedPane::Companion(pane) = &mut hosted.pane {
				set_pace(pane.doc(), pace, interacting);
			}
		}
	}

	/// [`Pane::update`] of document `i` to `now`, then its extensions
	/// ([`Extension::updated`](stencil_window::Extension::updated)). A requested
	/// screen transition or screenshot captures its
	/// frame here, as the window's next paint would (headless frames do not
	/// paint otherwise), and so do requested fragment recordings unless
	/// `drawn`: a timed frame drawing the document right after records them
	/// there, as the window does. Returns whether another frame is needed.
	fn update_pane(&mut self, i: usize, now: f64, drawn: bool, tick: Option<FrameTick>) -> bool {
		let (pane, slot, gpu) = self.parts(i);
		let more = if let Some(tick) = tick {
			pane.finish_frame(&mut slot.frame_state, tick).more
		} else {
			slot.frame_state.invalidate();
			pane.update(now)
		};
		let doc = pane.doc();
		if doc.capture_pending() || (!drawn && doc.fragment_record_pending()) {
			doc.scene(gpu, &mut slot.renderer);
		}
		let changed = slot.extensions.updated(pane.doc());
		if changed {
			slot.frame_state.invalidate();
		}
		changed || more
	}

	/// Selects the app work for document `i`, before its layout update.
	fn tick_pane(&mut self, i: usize, doc_now: f64) -> FrameTick {
		let now = self.clock.now;
		let (pane, slot, _) = self.parts(i);
		pane.begin_frame(&mut slot.frame_state, now, doc_now)
	}

	/// Document `i` (0: the app).
	fn pane(&mut self, i: usize) -> &mut dyn Pane {
		self.docs[i].pane.get(&mut self.app)
	}

	/// Every document not parked (the app's, then its companions') with its
	/// `target` name, for inspection between commands.
	pub(crate) fn documents(&mut self) -> Vec<(&'static str, &mut stencil_ui::Document)> {
		let mut app = Some(Pane::doc(&mut self.app));
		self
			.docs
			.iter_mut()
			.filter(|hosted| !hosted.parked)
			.filter_map(|hosted| {
				let doc = match &mut hosted.pane {
					HostedPane::App => app.take()?,
					HostedPane::Companion(pane) => pane.doc(),
				};
				Some((hosted.slot.name, doc))
			})
			.collect()
	}

	/// Document `i`, its driver state and the GPU, borrowed side by side.
	fn parts(&mut self, i: usize) -> (&mut dyn Pane, &mut Slot<A>, &Gpu) {
		let hosted = &mut self.docs[i];
		(hosted.pane.get(&mut self.app), &mut hosted.slot, &self.gpu)
	}

	/// The document input commands go to.
	fn target(&mut self) -> &mut dyn Pane {
		self.pane(self.target)
	}

	/// The app.
	pub const fn app(&mut self) -> &mut A {
		&mut self.app
	}

	/// Turns offscreen frame timing on (fresh collection, GPU timestamps when
	/// the device has them) or off. Reports print every `STENCIL_PERF`
	/// frames.
	pub fn set_perf(&mut self, on: bool) {
		self.docs[0].slot.renderer.set_gpu_timing(&self.gpu, on);
		self.profile.perf = on.then(Perf::from_env);
		let traces = self.profile.perf.as_ref().is_some_and(Perf::traces_nodes);
		let doc = self.app.doc();
		doc.take_flush_times();
		doc.set_work_trace(traces);
		self.pacing.wants = true;
	}

	/// Starts scenario `name` with fresh documents at `viewport` (the harness
	/// opens a new page per scenario) in the `dark` appearance, writing shots
	/// named `<shot><suffix>` to `out_dir`, and lets it settle for the boot
	/// time.
	///
	/// # Errors
	/// The app does not boot again.
	pub fn open(
		&mut self,
		name: &str,
		out_dir: PathBuf,
		viewport: Viewport,
		dark: bool,
		suffix: &'static str,
	) -> Result<(), String> {
		// A recording the last scenario left running ends with it.
		self.profile.recording = None;
		// The next app boots at virtual time 0, as `now` restarts below.
		stencil_time::clock::set_virtual(0.0);
		if self.clock.frames > 0 {
			stencil_i18n::set_harness_locale(None);
			for i in 0..self.docs.len() {
				let (pane, slot, _) = self.parts(i);
				release_images(pane.doc(), &mut slot.renderer);
				// The new document's font system and node ids reuse glyph and
				// layer cache keys the old one minted.
				slot.renderer.reset_caches();
			}
			self.app = A::boot(&self.launch.args, Mode::Headless)?;
			self.attach();
		}
		name.clone_into(&mut self.scene.name);
		self.scene.out_dir = out_dir;
		self.scene.suffix = suffix;
		self.clock.now = 0.0;
		self.clock.doc_now = 0.0;
		self.clock.frozen = false;
		self.clock.trigger = 0.0;
		self.profile.shot_costs = false;
		self.clock.input_at = f64::NEG_INFINITY;
		self.clock.main = DocClock::default();
		self.host.clipboard = ClipboardData::default();
		self.host.primary = None;
		self.clock.frames = 0;
		self.target = 0;
		self.media.system = SystemMedia { dark, ..SystemMedia::default() };
		self.media.emulated = Emulation::default();
		self.media.applied = None;
		self.media.battery = false;
		self.apply_pace();
		self.push_media();
		let scale = viewport.scale;
		self.set_viewport(0, viewport);
		for i in 0..self.docs.len() {
			let v = self.docs[i].slot.viewport;
			self.set_viewport(i, Viewport { scale, ..v });
			self.docs[i].slot.pointer = platform::Vec2::new(v.width / 2.0, v.height / 2.0);
			self.docs[i].slot.touches = synth::Touches::default();
			if i > 0 {
				let system = self.media.system.preferences();
				self.pane(i).preferences(system, None);
			}
		}
		for open in self.launch.opens.clone() {
			let doc = Lent::new(&mut self.app);
			if self.docs[0]
				.slot
				.extensions
				.host_event(None, doc, open)
				.is_ok()
			{
				self.pacing.wants = true;
				self.frame();
			}
		}
		self.advance(boot_settle_ms());
		Ok(())
	}

	/// Applies a viewport to document `i`.
	fn set_viewport(&mut self, i: usize, viewport: Viewport) {
		self.docs[i].slot.viewport = viewport;
		self.pacing.wants = true;
		self
			.pane(i)
			.doc()
			.set_viewport(viewport.width, viewport.height, viewport.scale);
	}
}

/// Has `doc` sample its animations at `pace`, every frame while
/// `interacting`.
fn set_pace(doc: &mut Document, pace: stencil_ui::anim::Pace, interacting: bool) {
	let policy = doc.frame_policy();
	if policy.pace != pace || policy.interacting != interacting {
		doc.set_frame_policy(stencil_ui::anim::FramePolicy { pace, interacting, ..policy });
	}
}

/// A headless context menu of `pane` closed: releases the button it would
/// have swallowed, then tells the document.
fn popup_closed(pane: &mut dyn Pane) {
	if let Some(release) = swallowed_release(pane.doc()) {
		pane.input(release);
	}
	pane.menu_closed();
}

/// The class paths of the elements a frame restyled, laid out and wrote
/// (`trace`), as [`Perf::nodes`] takes them.
fn work_json(doc: &Document, trace: &stencil_ui::WorkTrace) -> Value {
	let paths = |ids: &[NodeId]| -> Vec<String> {
		ids.iter()
			.filter(|&&n| doc.contains(n))
			.map(|&n| dump::paths(doc, n).0)
			.collect()
	};
	json!({
		"restyled": paths(&trace.restyled),
		"laidOut": paths(&trace.laid_out),
		"emitted": paths(&trace.emitted),
	})
}

/// Writes a rendered frame to `<out_dir>/<shot>.png` plus its layout dump
/// `<shot>.layout.json`, named after `layout`'s shot; returns the paths and
/// sizes.
///
/// # Errors
/// Creating the directory or writing a file failed.
pub fn write_shot(
	layout: &dump::Layout<'_>,
	image: &gfx::Image,
	out_dir: &Path,
) -> Result<Value, String> {
	let write_err = |path: &Path| {
		let path = path.to_owned();
		move |err: std::io::Error| {
			stencil_i18n::tr!(
				"session.write_failed",
				path = path.to_string_lossy(),
				error = err.to_string(),
			)
		}
	};
	fs::create_dir_all(out_dir).map_err(write_err(out_dir))?;
	let name = &layout.header.shot;
	let png = out_dir.join(format!("{name}.png"));
	stencil_image::write_png(&png, image.width, image.height, &image.pixels)
		.map_err(write_err(&png))?;
	let path = out_dir.join(format!("{name}.layout.json"));
	fs::write(&path, layout.json()).map_err(write_err(&path))?;
	Ok(json!({
		"png": png,
		"layout": path,
		"elements": layout.elements.len(),
		"size": [image.width, image.height],
	}))
}

#[cfg(test)]
mod tests;

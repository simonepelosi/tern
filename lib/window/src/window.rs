//! [`DocWindow`]: a [`Doc`] in a platform window (the macOS window's
//! `CAMetalLayer`, the Windows window, or a web page's `<canvas>`), rendered
//! on the host's frame clock.

use std::rc::Rc;

#[cfg(target_os = "linux")]
use stencil_platform::ClipboardData;
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos", windows))]
use stencil_platform::menu;
#[cfg(any(target_os = "linux", target_os = "android"))]
use stencil_platform::menu::Target;
use stencil_platform::{
	App as PlatformApp, Backdrop, EditCommand, Event, FrameTime, Host, PowerEvent, Size,
	WindowOptions,
};
use stencil_thread::Wake;
#[cfg(target_os = "linux")]
use stencil_ui::WindowCorners;
use stencil_ui::{
	Document, InputEvent, PointerButton, PointerSample, Preferences, a11y,
	anim::{AnimClass, FramePolicy, grid_after, grid_cap},
	color::Rgba,
	css::Length,
	gfx::{ErrorScope, Gpu, Presented, RenderOptions, Renderer, Surface},
};
use web_time::{Duration, Instant};

#[cfg(native)]
use crate::channel::Channel;
#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::extension::Route;
#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::menus::Request;
use crate::{
	Doc, Extensions, FrameState, HostSync, Lent, Synced, clear_color, convert,
	menus::swallowed_release,
	perf,
	resample::{Report, Resampler},
	translate,
};

/// How long after a frame that got no drawable ([`Presented::Late`]) the
/// next one tries again (seconds): about a refresh.
const LATE_RETRY_SECS: f64 = 1.0 / 60.0;

/// How long after an unpaced frame that could not draw (no drawable free,
/// or the GPU behind) the next one looks again ([`RenderOptions::paced`] off).
#[cfg(any(target_os = "macos", target_os = "linux"))]
const UNPACED_RETRY_SECS: f64 = 0.000_3;

/// How long unpaced frames hold their tick while they cannot draw
/// ([`unpaced_hold`]): a frame later than that ticks anyway, so the app's
/// timers and animations run as often as on a 60 Hz display; it looks
/// again every [`UNPACED_RETRY_SECS`].
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
const UNPACED_HOLD_SECS: f64 = 1.0 / 60.0;

/// Whether an unpaced frame at `now` holds its tick: not when `ready` (a
/// drawable and the GPU are free), which ends the hold. Otherwise it holds,
/// counting from the first frame that could not draw (`since`), until it
/// held [`UNPACED_HOLD_SECS`]: that frame ticks anyway (and draws or defers
/// as a paced one would), and the next hold counts from it.
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn unpaced_hold(since: &mut Option<f64>, now: f64, ready: bool) -> bool {
	if ready {
		*since = None;
		return false;
	}
	match *since {
		Some(at) if now - at >= UNPACED_HOLD_SECS => {
			*since = Some(now);
			false
		},
		Some(_) => true,
		None => {
			*since = Some(now);
			true
		},
	}
}

/// How long after the user's last input the display keeps its full rate
/// (ms of app time).
///
/// The program output answering it (a shell's echo) draws at the next
/// refresh rather than on the document's motion grid or a capped display,
/// and element extensions' motion runs every frame
/// ([`stencil_ui::anim::FramePolicy::interacting`]). Headless sessions hold
/// it as long.
pub const INPUT_HOLD_MS: f64 = 1000.0;

/// A platform window showing a [`Doc`].
///
/// It owns the GPU surface, input, host sync, `-webkit-app-region` dragging,
/// the app's [`Extensions`] (a tooltip overlay, say), frame timing
/// (`STENCIL_PERF`), the `freeze-anims` timeline and, with a control
/// channel ([`set_channels`](crate::set_channels): `stencil-harness`'s live
/// control hub), control lines.
///
/// Host hover moves wait for the next frame, and host precise scrolls
/// (trackpads) go out with the frames that show them, resampled to each
/// frame's presentation time ([`crate::resample`]) so a steady swipe moves
/// evenly; any other event sends them first.
///
/// On Linux and Android, which have no native context menus, its
/// extensions draw the document's context menus in the document
/// ([`Extension::popup`](crate::Extension::popup)), and it keeps them modal
/// as the native ones are elsewhere
/// ([`Extension::route`](crate::Extension::route)).
///
/// While an assistive technology reads the window, every frame that changed
/// the document sends the host its AccessKit tree (complete on activation;
/// the root `Window` node is named by the window title), and the actions it
/// requests go to the document
/// ([`Document::accessibility_action`](stencil_ui::Document::accessibility_action)).
///
///
/// System drags over the window go to the document as its drag events, and
/// its answer
/// ([`InputState::drop_operation`](stencil_ui::input::InputState::drop_operation))
/// goes back to the host; the document's drags out
/// ([`Document::start_drag`](stencil_ui::Document::start_drag)) start on
/// the host after the event that requested them, and their end reaches the
/// source element as `DragEnd`.
///
/// Off the web, the window lends itself to its extensions as their
/// [`Driver`](crate::Driver) (`stencil-devtools`' `Inspect`, opening the
/// devtools on ⌥⌘I or F12): it serves them after every update and wake,
/// shows them keys and input first and feeds them frame timing; they may
/// override the document's media features, drive its timeline and open
/// windows of their own beside it, which close with it.
///
/// Its extensions keep the native views they own (`stencil-webview`'s web
/// views) in step with the document after every event, wake and frame
/// ([`Extension::synced`](crate::Extension::synced), after [`Doc::sync`] so
/// its policy applies first), and stage their geometry with each frame
/// ([`Extension::stage`](crate::Extension::stage)), which goes out in the
/// transaction the frame presents in.
///
/// After every event, wake and frame the window lends the document and its
/// host to the extensions ([`Extension::synced`](crate::Extension::synced);
/// `system` pushes the document's system requests), and host
/// events go to them before the window handles them
/// ([`Extension::host_event`](crate::Extension::host_event)). A second
/// launch's `--open-url` / `--open-file` requests arrive as
/// [`Event::OpenUrl`] / [`Event::OpenFiles`] after its
/// [`Event::SecondInstance`] ([`crate::second_instance`]).
pub struct DocWindow<D: Doc> {
	/// GPU device, shared by every window of the process.
	pub(crate) gpu:         Rc<Gpu>,
	/// This window's renderer.
	pub(crate) renderer:    Renderer,
	/// Swapchain on the window (from [`PlatformApp::attached`] on, or before
	/// it on Linux: `presenting`).
	surface:                Option<Surface>,
	/// The surface may not show the document's last frame: before the first
	/// frame, after a resize, and after a frame that did not present. While
	/// it does and nothing changed, frames neither paint nor render.
	pub(crate) stale:       bool,
	/// The first frame on a new backing must publish on the window thread.
	#[cfg(target_os = "macos")]
	sync_backing:           bool,
	/// A frame ran with the window on screen. Until then what it shows is
	/// the frame drawn ahead of it ([`Host::opening`]).
	#[cfg(target_os = "macos")]
	seen:                   bool,
	/// The render options and clear color of the last frame rendered.
	look:                   Option<(RenderOptions, stencil_ui::color::Rgba)>,
	/// The device's hung command buffers ([`Gpu::hangs`]) as of the last
	/// frame rendered: more after a frame reach
	/// [`GpuPolicy::hung`](crate::GpuPolicy::hung).
	hangs:                  u64,
	/// The device's failed command buffers ([`Gpu::failures`]) as of the last
	/// frame in sight: more start the renderer's caches over.
	failures:               u64,
	/// The system or its displays woke from sleep: the next frame in sight
	/// starts the renderer's caches over, as after failed GPU work, which
	/// waking can leave unreported until a later frame (an idle window has
	/// none).
	woke:                   bool,
	/// The system is short of memory ([`PowerEvent::LowMemory`]): the next
	/// frame lets go of what it does not draw (the renderer's
	/// `release_unseen`), after the app let go of what is out of sight.
	short_of_memory:        bool,
	/// The window left the screen and has yet to let go of the renderer's
	/// spares ([`Self::trim_unseen`]).
	left_screen:            bool,
	/// [`Self::trim_unseen`] waits for the courier or the GPU to finish.
	trim_waits:             bool,
	/// The app was told of device loss ([`GpuPolicy::lost`](crate::GpuPolicy::lost)).
	/// The GPU itself stops work even while its report is pending.
	loss_reported:          bool,
	/// Where the window's GPU setup stands: an error in it refuses the
	/// window ([`Self::refuse`]).
	setup:                  Setup,
	/// Its place among the windows told of refused ones, from attach.
	told:                   Option<Told>,
	/// A document update still eligible to paint if a drawable comes back
	/// in the same refresh ([`PlatformApp::frame`]). It owns no GPU work.
	held:                   Option<Held>,
	/// A scene already painted into `Document::last_frame`, waiting for
	/// the textures that paint handed to the renderer's courier.
	prepared:               Option<Prepared>,
	/// The app, on the heap: boxed once as it boots and never moved again.
	/// An app can be large (Tern's is some 90 KiB), and one held by value is
	/// copied onto the main thread's stack (1 MiB on iOS) by every frame that
	/// builds or hands on the window.
	pub(crate) doc:         Box<D>,
	/// The locale and catalog revision already applied to the document.
	locale_rev:             u64,
	/// Name for the control protocol's `target` (`main` for the first).
	pub(crate) name:        &'static str,
	/// The window title: the accessibility tree's root name.
	pub(crate) title:       String,
	/// An assistive technology just started reading the window: the next
	/// accessibility update is a complete tree.
	a11y_full:              bool,
	/// App time of a deferred accessibility update, independent of UI timers.
	a11y_due:               Option<f64>,
	/// App time (ms) of the last accessibility update sent: deferrable
	/// changes wait until [`a11y::DEFER_MS`] after it. While the user is
	/// interacting, they wait until [`a11y::INTERACTING_DEFER_MS`] instead.
	a11y_sent:              f64,
	/// The user or an assistive technology acted ([`echoed`]) since the last
	/// urgent accessibility update sent: a change at the focused element
	/// goes out at once, as its echo.
	a11y_acted:             bool,
	/// The window can show the desktop (vibrancy, or a bare window's)
	/// through transparent pixels: it opened translucent and its swapchain
	/// composites with alpha.
	translucent:            bool,
	/// It does: [`Self::translucent`], and its backdrop is not
	/// [`Backdrop::Opaque`].
	pub(crate) transparent: bool,
	/// The backdrop the document last asked for ([`Doc::backdrop`]).
	backdrop:               Backdrop,
	/// The traffic lights sit in the app's topbar (`--tl-inset` is synced).
	integrated:             bool,
	/// The host's window corner radius (pt) last seen (Linux client-side
	/// frames).
	#[cfg(target_os = "linux")]
	corners:                f64,
	/// The corner radius the document is clipped to: the host's, when the
	/// swapchain could turn translucent for the transparent corners, else 0.
	#[cfg(target_os = "linux")]
	rounded:                f32,
	/// Host clock (s) at attach; app time is ms since then.
	start:                  f64,
	/// App time (ms) of the last frame, kept monotonic.
	pub(crate) now:         f64,
	/// The document timeline over app time (`freeze-anims`, an extension's
	/// playback rate).
	pub(crate) timeline:    DocClock,
	/// The system's appearance and accessibility settings as the host last
	/// reported them.
	pub(crate) settings:    SystemMedia,
	/// What the document was last told of them.
	applied:                Option<SystemMedia>,
	/// The extensions' overrides of [`DocWindow::settings`]
	/// ([`Driver::emulate`](crate::Driver::emulate)).
	#[cfg(native)]
	pub(crate) emulated:    crate::Emulation,
	/// The windows the extensions opened beside this one
	/// ([`Driver::open`](crate::Driver::open)), by name: they close with it.
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	pub(crate) opened:      Vec<(&'static str, stencil_platform::Window)>,
	/// Host state last pushed.
	synced:                 HostSync,
	/// The app's extensions around the document (tooltip overlay, drawn
	/// context menus, devtools).
	pub(crate) extensions:  Extensions<D>,
	/// App and document work due on the next display frame.
	pub(crate) frame_state: FrameState,
	/// Traffic-light inset (pt) last written to `--tl-inset`.
	inset:                  Option<f64>,
	/// Frame timing.
	pub(crate) perf:        perf::Perf,
	/// Whether a profile recorded at the last frame: GPU timing follows it
	/// ([`DocWindow::follow_profile`]).
	#[cfg(native)]
	profiling:              bool,
	/// Input handling time (ms) since the last frame.
	input_ms:               f64,
	/// Thread CPU time (ms) of that input handling.
	input_cpu:              f64,
	/// An event is being injected by the control channel.
	injecting:              bool,
	/// This window's number for the input tap ([`crate::tap`]).
	tap:                    u64,
	/// The last pointer event was injected: its cursor shape is not pushed
	/// to the OS (the real pointer may be anywhere).
	synthetic_pointer:      bool,
	/// Whether the machine saves power as the control channel's `battery
	/// on|off` set it, over [`stencil_platform::saving_power`]'s answer,
	/// until the window closes.
	pub(crate) battery:     Option<bool>,
	/// Cached `(checked_at, saving_power)` from
	/// [`stencil_platform::saving_power`] so 165 Hz frames do not query OS power
	/// state on every refresh.
	battery_polled:         Option<(Instant, bool)>,
	/// App time (ms) of the user's last input ([`interactive`]).
	input_at:               f64,
	/// Document time (ms) of the last draw or out-of-sight tick
	/// ([`Self::paced`]).
	paced_at:               Option<f64>,
	/// The user's cap as last set on the host.
	frame_limit:            Option<u32>,
	/// [`RenderOptions::paced`] as last asked of the host.
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	paced_asked:            bool,
	/// Whether frames wait for the display, as the host answered (Wayland
	/// keeps them paced either way).
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	paced:                  bool,
	/// Since when (host seconds) unpaced frames hold their tick for a
	/// drawable or the GPU ([`unpaced_hold`]).
	#[cfg(any(target_os = "macos", target_os = "linux"))]
	unpaced_hold:           Option<f64>,
	/// The display link's cap as last set ([`Host::set_frame_rate`]).
	#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
	display_hz:             Option<f64>,
	/// The latest host pointer move not yet dispatched, with its host event
	/// time: moves arrive faster than frames and each one hit-tests, so only
	/// the last one before a frame or any other event reaches the document.
	pending_move:           Option<(Event, Option<f64>)>,
	/// Host precise scrolls waiting for the frames that show them
	/// ([`crate::resample`]).
	scrolls:                Resampler,
	/// The window's control channel, if the process has any
	/// ([`set_channels`](crate::set_channels)).
	#[cfg(native)]
	pub(crate) channel:     Option<Channel>,
	/// The app's `state` (the app's own windows only, [`DocWindow::app`]).
	#[cfg(native)]
	pub(crate) state:       Option<fn(&mut D) -> serde_json::Value>,
	/// The launch's open requests, delivered once the window attached.
	opens:                  Vec<Event>,
	/// The extension whose own context menu shows rather than the
	/// document's ([`Extension::menu`](crate::Extension::menu)): drawn by
	/// the extensions on Linux, the host's on macOS and Windows. Its row
	/// goes to it.
	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	extension_menu:         Option<usize>,
}

thread_local! {
	/// The GPU device of this process's windows (the first window's), held
	/// by them: dropping a device in a thread-local destructor at exit would
	/// touch other, already destroyed thread-locals.
	static GPU: std::cell::RefCell<std::rc::Weak<Gpu>> = const { std::cell::RefCell::new(std::rc::Weak::new()) };
	/// The process's windows the GPU refused, and the windows to tell.
	static REFUSED: std::cell::RefCell<Refused> = const {
		std::cell::RefCell::new(Refused { refusals: Vec::new(), windows: Vec::new(), issued: 0 })
	};
}

/// Why the GPU refused a window
/// ([`GpuPolicy::refused`](crate::GpuPolicy::refused)): it closed as it
/// opened, and the app runs on in its other windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// The GPU ran out of memory setting it up.
	OutOfMemory,
	/// Its surface or GPU setup failed otherwise (the log has the error).
	Failed,
}

impl Refusal {
	/// The refusal `error` makes.
	const fn of(error: &stencil_ui::gfx::Error) -> Self {
		if matches!(error, stencil_ui::gfx::Error::OutOfMemory(_)) {
			Self::OutOfMemory
		} else {
			Self::Failed
		}
	}
}

/// Where a window's GPU setup stands.
enum Setup {
	/// Under way: building its renderer, surface and swapchain and drawing
	/// its first frames run under the device's error scopes
	/// ([`Gpu::error_scope`]) until a frame presents.
	Pending,
	/// Building its renderer failed ([`DocWindow::new`], with no host to
	/// close it): it is refused as it attaches.
	Failed(stencil_ui::gfx::Error),
	/// The GPU refused it ([`DocWindow::refuse`]): it closes, doing nothing
	/// more.
	Refused,
	/// A frame presented: GPU errors go to the device's log.
	Done,
}

/// What the process's windows know of the ones the GPU refused.
struct Refused {
	/// Each refusal so far, in order.
	refusals: Vec<Refusal>,
	/// The attached windows' wakes, by [`Told`] number.
	windows:  Vec<(u64, stencil_platform::Proxy)>,
	/// The last [`Told`] number given.
	issued:   u64,
}

/// A window's place among the windows told of refused ones
/// ([`GpuPolicy::refused`](crate::GpuPolicy::refused)); dropping it (the
/// window closed) forgets it.
struct Told {
	/// Its number.
	id:   u64,
	/// The refusals it heard of, or that came before it attached.
	seen: usize,
}

impl Told {
	/// Registers a window woken through `proxy`.
	fn new(proxy: stencil_platform::Proxy) -> Self {
		REFUSED.with_borrow_mut(|r| {
			r.issued += 1;
			r.windows.push((r.issued, proxy));
			Self { id: r.issued, seen: r.refusals.len() }
		})
	}

	/// The next refusal it has not heard of.
	fn unheard(&mut self) -> Option<Refusal> {
		let refusal = REFUSED.with_borrow(|r| r.refusals.get(self.seen).copied())?;
		self.seen += 1;
		Some(refusal)
	}
}

impl Drop for Told {
	fn drop(&mut self) {
		let _ = REFUSED.try_with(|r| {
			if let Ok(mut r) = r.try_borrow_mut() {
				r.windows.retain(|(id, _)| *id != self.id);
			}
		});
	}
}

/// Opens another window showing `doc` with the app's `extensions`.
///
/// The extensions are from [`App::extensions`](crate::App::extensions); it is
/// named `name` for the control protocol's `target`, on the GPU device of the
/// process's windows; call from a [`Doc`] hook that has the [`Host`] (macOS,
/// Linux, Windows).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn open<D: Doc>(
	host: &mut Host,
	doc: D,
	extensions: Extensions<D>,
	options: &WindowOptions,
	name: &'static str,
) -> stencil_platform::Window {
	let options = shown(options);
	let window = DocWindow::new(shared_gpu(), Box::new(doc), extensions, &options).named(name);
	host.open_window(options, window)
}

/// [`open`] for another window of the app itself (a New Window command): its
/// world commands and `state` run on it, as on the main window, when its
/// document hands it a control line ([`Doc::control`]).
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn open_app<A: crate::App>(
	host: &mut Host,
	app: A,
	options: &WindowOptions,
	name: &'static str,
) -> stencil_platform::Window {
	let options = shown(options);
	let window = DocWindow::app(shared_gpu(), Box::new(app), &options).named(name);
	host.open_window(options, window)
}

/// `options` as this process can show the window: on Windows, a
/// translucent window (a material, bare chrome) of a process that draws
/// with Vulkan or OpenGL is [`opaque`](WindowOptions::opaque), since they
/// present only through the window's redirection surface
/// ([`stencil_ui::gfx::translucent_windows`]; asked only for translucent
/// windows, so others never wait for it). Elsewhere, and with Direct3D 11,
/// as given.
#[cfg(native)]
pub fn shown(options: &WindowOptions) -> WindowOptions {
	#[cfg(windows)]
	if options.translucent() && !stencil_ui::gfx::translucent_windows() {
		tracing::info!("drawing with Vulkan or OpenGL: the window is opaque, without its material");
		return WindowOptions { opaque: true, ..options.clone() };
	}
	options.clone()
}

/// The GPU device of the process's windows, for another one.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn shared_gpu() -> Rc<Gpu> {
	GPU.with_borrow(std::rc::Weak::upgrade)
		.expect("a window exists")
}

/// The document timeline over app time (ms): `freeze-anims` stops it, an
/// extension runs it slower or faster ([`crate::Timeline`]); it stays
/// continuous across both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DocClock {
	/// App time (ms) the current rate runs from.
	from:   f64,
	/// Document time (ms) at `from`.
	at:     f64,
	/// Document ms per app ms.
	rate:   f64,
	/// Stopped at `at`.
	frozen: bool,
}

impl Default for DocClock {
	fn default() -> Self {
		Self { from: 0.0, at: 0.0, rate: 1.0, frozen: false }
	}
}

impl DocClock {
	/// Document time at app time `now` (not before the last change).
	pub fn at(&self, now: f64) -> f64 {
		if self.frozen {
			self.at
		} else {
			self.at + (now - self.from) * self.rate
		}
	}

	/// Whether it stands still (`freeze-anims`).
	#[cfg(native)]
	pub const fn frozen(&self) -> bool {
		self.frozen
	}

	/// Restarts the timeline's span at app time `now`.
	#[cfg(native)]
	fn rebase(&mut self, now: f64) {
		self.at = self.at(now);
		self.from = now;
	}

	/// Stops it at app time `now`.
	#[cfg(native)]
	pub fn freeze(&mut self, now: f64) {
		self.rebase(now);
		self.frozen = true;
	}

	/// Runs it again from app time `now`.
	#[cfg(native)]
	pub fn thaw(&mut self, now: f64) {
		self.rebase(now);
		self.frozen = false;
	}

	/// Runs it at `rate` × app time from app time `now` (negative: 0).
	#[cfg(native)]
	pub fn set_rate(&mut self, now: f64, rate: f64) {
		self.rebase(now);
		self.rate = rate.max(0.0);
	}

	/// App ms until document time advances by `ms`: `None` while it stands
	/// still.
	pub fn app_ms(&self, ms: f64) -> Option<f64> {
		(!self.frozen && self.rate > 0.0).then_some(ms / self.rate)
	}
}

/// The system's appearance and accessibility settings as a driver last
/// heard of them: the document follows them, except where an extension
/// overrides one ([`SystemMedia::emulated`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemMedia {
	/// Dark appearance.
	pub dark: bool,
	/// Reduce Motion.
	pub reduce_motion: bool,
	/// Reduce Transparency; available with `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub reduce_transparency: bool,
	/// Increase Contrast.
	pub increase_contrast: bool,
	/// Differentiate Without Color.
	pub differentiate_without_color: bool,
	/// The window has key focus (input, never [`SystemMedia::apply`]'d).
	pub focused: bool,
}

impl Default for SystemMedia {
	fn default() -> Self {
		Self {
			dark: false,
			reduce_motion: false,
			#[cfg(feature = "reduce-transparency")]
			reduce_transparency: false,
			increase_contrast: false,
			differentiate_without_color: false,
			focused: true,
		}
	}
}

impl SystemMedia {
	/// The appearance and accessibility part (all but `focused`).
	pub const fn preferences(self) -> Preferences {
		Preferences {
			dark: self.dark,
			reduce_motion: self.reduce_motion,
			#[cfg(feature = "reduce-transparency")]
			reduce_transparency: self.reduce_transparency,
			increase_contrast: self.increase_contrast,
			differentiate_without_color: self.differentiate_without_color,
		}
	}

	/// Has `doc` follow these settings where they differ from `applied`
	/// (every one when `None`; see [`Doc::preferences`]), then remembers them
	/// there.
	pub fn apply<D: Doc>(self, doc: &mut D, applied: &mut Option<Self>) {
		let old = applied.replace(self);
		follow_preferences(doc, self.preferences(), old.map(Self::preferences));
	}

	/// These settings with an extension's overrides `media`.
	#[cfg(native)]
	pub fn emulated(self, media: crate::Emulation) -> Self {
		Self {
			dark: media.dark.unwrap_or(self.dark),
			reduce_motion: media.reduce_motion.unwrap_or(self.reduce_motion),
			#[cfg(feature = "reduce-transparency")]
			reduce_transparency: media
				.reduce_transparency
				.unwrap_or(self.reduce_transparency),
			increase_contrast: media.increase_contrast.unwrap_or(self.increase_contrast),
			differentiate_without_color: media
				.differentiate_without_color
				.unwrap_or(self.differentiate_without_color),
			focused: media.focused.unwrap_or(self.focused),
		}
	}
}

/// Asks `doc` for the preferences it follows under the system's `system`
/// ([`Doc::preferences`]) when they differ from `before` (the system's
/// last; `None` at start), and applies those whose system value changed:
/// the document's own changes to the others stand.
pub fn follow_preferences<D: Doc>(doc: &mut D, system: Preferences, before: Option<Preferences>) {
	if before == Some(system) {
		return;
	}
	let wanted = Doc::preferences(doc, system);
	let changed = |get: fn(&Preferences) -> bool| before.is_none_or(|b| get(&b) != get(&system));
	let ui = doc.ui();
	let mut now = ui.preferences();
	if changed(|p| p.dark) {
		now.dark = wanted.dark;
	}
	if changed(|p| p.reduce_motion) {
		now.reduce_motion = wanted.reduce_motion;
	}
	#[cfg(feature = "reduce-transparency")]
	if changed(|p| p.reduce_transparency) {
		now.reduce_transparency = wanted.reduce_transparency;
	}
	if changed(|p| p.increase_contrast) {
		now.increase_contrast = wanted.increase_contrast;
	}
	if changed(|p| p.differentiate_without_color) {
		now.differentiate_without_color = wanted.differentiate_without_color;
	}
	ui.set_preferences(now);
}

/// Whether presenting also needs to draw the current scene. Apple and
/// Android hosts with a drawable ready render the frame as they present it,
/// all of it in one submission.
#[derive(Clone, Copy)]
enum FrameSource {
	Drawn,
	Scene { scale: f32, clear: Rgba },
}

/// The document immediately after building (or reusing) the screen scene,
/// before native view staging, hover and app sync can change it again.
#[derive(Clone, Copy)]
struct ScenePass {
	drawn:      bool,
	generation: u64,
	dirty:      bool,
}

impl ScenePass {
	/// A paint may already owe a later, paced raster settle. Don't turn that
	/// into an unpaced redraw loop. A new paint request or a changed document
	/// with outstanding paint, on the other hand, missed this scene.
	fn changed(self, ui: &Document) -> bool {
		(!self.dirty || self.generation != ui.generation()) && ui.needs_paint()
	}
}

/// Inputs that must travel with an already painted scene, including the
/// geometry staged by the extensions. The document retains the scene itself.
struct Prepared {
	scale: f32,
	clear: Rgba,
	web:   bool,
	now:   f64,
}

/// A tick that updated the document but could not paint: if a drawable
/// returns before its target it can finish without ticking twice. Otherwise
/// the next refresh samples fresh content. No scene or GPU work is held.
struct Held {
	/// Its timing so far; presenting completes it.
	sample:     perf::Sample,
	/// Host time (s) of the refresh it was drawn in: its place among the
	/// frame gaps.
	at:         f64,
	/// Host time (s) of the vsync it was drawn for ([`FrameTime::target`]).
	target:     f64,
	/// Whether animations asked for the frame after it.
	more:       bool,
	/// Whether the frame after it is wanted at the next refresh (the
	/// request it made went to waiting for a drawable).
	next:       bool,
	/// Whether the app's tick asked for the frame after it.
	ticking:    bool,
	/// Document generation at the paint boundary. Intervening writes need
	/// a fresh document update, not the continuation of this tick.
	generation: u64,
	/// Options and background sampled by the update.
	options:    RenderOptions,
	clear:      Rgba,
	/// Its document time (ms).
	now:        f64,
}

/// A drawable returned for this update, not for the next refresh. Targets
/// are host timestamps in seconds, not guessed from a nominal refresh rate.
const fn same_refresh(time: FrameTime, target: f64) -> bool {
	// Both values are copies of one clock sample, not independently
	// calculated estimates of the same vsync.
	time.now < target && time.target.to_bits() == target.to_bits()
}

/// Whether the window shows on screen: macOS may run frames for a window
/// out of sight (covered by others, minimized, its app hidden), whose layer
/// then refuses them, and iOS for an app in the background, whose every
/// command buffer the GPU then refuses.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn on_screen(host: &Host) -> bool {
	host.visible()
}

/// Whether the window shows on screen: these hosts stop frames themselves
/// while it is minimized or suspended.
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const fn on_screen(_: &Host) -> bool {
	true
}

/// Lets go of what `renderer` keeps out of sight and unused too long, all of
/// it when the system is `short` of memory, and asks for the frame that does
/// so next. Turns that draw nothing run it too, in idle windows and in
/// hidden ones whose host still runs frames.
fn trim(
	renderer: &mut Renderer,
	gpu: &Gpu,
	surface: Option<&Surface>,
	short: &mut bool,
	host: &mut Host,
) {
	if std::mem::take(short) {
		renderer.release_unseen(gpu);
	}
	if let Some(due) = renderer.trim_fragments() {
		host.request_frame_after(due.as_secs_f64());
	}
	#[cfg(target_os = "macos")]
	if renderer.at_rest()
		&& let Some(surface) = surface
	{
		surface.release_spares();
	}
	#[cfg(not(target_os = "macos"))]
	let _ = surface;
}

/// Skip painting while the drawable pool or swap queue is full.
#[cfg(not(target_os = "ios"))]
fn drawable_ready(_: &Host, surface: Option<&Surface>) -> bool {
	surface.is_none_or(Surface::buffer_free)
}

/// Whether a frame drawn now can present without waiting: a drawable of the
/// layer is free, which iOS tracks without blocking in `nextDrawable`.
#[cfg(target_os = "ios")]
fn drawable_ready(host: &Host, _: Option<&Surface>) -> bool {
	host.can_present()
}

/// Whether the host calls back as soon as a drawable returns (iOS), so an
/// update that found none can still paint and present in its own refresh.
/// macOS surfaces free as the window server composites, with no callback:
/// the next refresh looks again.
const DRAWABLE_RETURNS: bool = cfg!(target_os = "ios");

/// Whether `event` is the user's input (pointer, wheel, gestures, Android's
/// Back, keys, text, a drag over the window), which keeps the display at its
/// full rate for [`INPUT_HOLD_MS`].
const fn interactive(event: &Event) -> bool {
	matches!(
		event,
		Event::PointerDown { .. }
			| Event::PointerUp { .. }
			| Event::PointerMove { .. }
			| Event::PointerCancel { .. }
			| Event::Scroll { .. }
			| Event::Magnify { .. }
			| Event::Rotate { .. }
			| Event::SmartMagnify { .. }
			| Event::Swipe { .. }
			| Event::FingerSwipe { .. }
			| Event::Pressure { .. }
			| Event::Pencil { .. }
			| Event::Back
			| Event::Key { .. }
			| Event::KeyUnclaimed
			| Event::Text(_)
			| Event::ReplaceText { .. }
			| Event::Preedit { .. }
			| Event::Command(_)
			| Event::DragEnter { .. }
			| Event::DragOver { .. }
			| Event::Drop { .. }
	)
}

/// Whether `event` is something the user or an assistive technology did
/// whose outcome at the focused element a screen reader echoes (a press, a
/// drag, a key, text, a command, a requested action), unlike hovering,
/// scrolling and what the document changes on its own: the accessibility
/// update after one is not held back ([`a11y::Pending::Urgent`]).
const fn echoed(event: &Event) -> bool {
	matches!(
		event,
		Event::PointerDown { .. }
			| Event::PointerUp { .. }
			| Event::PointerMove { pressed: true, .. }
			| Event::Pencil { .. }
			| Event::Back
			| Event::Key { down: true, .. }
			| Event::KeyUnclaimed
			| Event::Text(_)
			| Event::ReplaceText { .. }
			| Event::Preedit { .. }
			| Event::Command(_)
			| Event::SelectText { .. }
			| Event::FocusTextField { .. }
			| Event::Menu(_)
			| Event::AccessibilityAction(_)
			| Event::Drop { .. }
	)
}

/// The platform's current keyboard layout id, interned for
/// [`stencil_ui::HostCaps::keyboard_layout`].
fn keyboard_layout() -> Option<stencil_ui::Atom> {
	stencil_platform::keyboard_layout().map(|id| stencil_ui::Atom::new(&id))
}

/// A [`Wake`](Wake) over the page's proxy: workers, sockets and
/// timers wake a document on the web the way they do in a native window.
#[cfg(wasm)]
fn page_wake(proxy: stencil_platform::Proxy) -> Wake {
	/// The proxy, shareable the way a wake must be.
	struct PageProxy(stencil_platform::Proxy);
	// SAFETY: wasm32-unknown-unknown (no `atomics`) runs the page on one
	// thread, so the proxy never reaches another.
	#[expect(clippy::non_send_fields_in_send_ty, reason = "see the safety comment")]
	unsafe impl Send for PageProxy {}
	// SAFETY: as above: there is no second thread to share it with.
	unsafe impl Sync for PageProxy {}
	impl PageProxy {
		/// Schedules the app's wake.
		fn wake(&self) {
			self.0.wake();
		}
	}
	let proxy = PageProxy(proxy);
	Wake::new(move || proxy.wake())
}

impl<D: Doc> DocWindow<D> {
	/// Seconds the next frame waits when it shows only what the user did not
	/// ask for (output a wake delivered, the app's tick, a timer come due):
	/// [`INPUT_HOLD_MS`] after the last input such frames step on the
	/// document's motion grid ([`stencil_ui::anim::FramePolicy::pace`]) after
	/// the last draw or hidden tick, so streaming output redraws at 60 Hz rather
	/// than on every refresh of a 120 or 165 Hz display, each of which the
	/// system compositor composites too. `None`: the next refresh.
	fn paced(&mut self, app_now: f64) -> Option<f64> {
		if app_now - self.input_at < INPUT_HOLD_MS {
			return None;
		}
		let hz = self.doc.ui().frame_policy().hz(AnimClass::Motion)?;
		let due = grid_after(self.paced_at?, hz);
		let ms = self.timeline.app_ms(due - self.timeline.at(app_now))?;
		(ms > 0.0).then_some(ms / 1000.0)
	}

	/// Caps the display at `hz` (`None`: its full rate) when that changed.
	#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
	fn cap_display(&mut self, host: &mut Host, hz: Option<f64>) {
		if self.display_hz != hz {
			self.display_hz = hz;
			host.set_frame_rate(hz);
		}
	}

	/// Wraps `doc` for a window opened with `options` (a `material`, and on
	/// macOS, Linux and Windows
	/// [`Chrome::Bare`](stencil_platform::Chrome::Bare), makes the swapchain
	/// transparent), running the app's `extensions` around it
	/// ([`App::extensions`](crate::App::extensions)): another window
	/// ([`open`]) or the web build's canvas (`web::mount`). An app's main
	/// window boots through its `App` only.
	#[cfg(any(target_os = "macos", target_os = "linux", windows, wasm))]
	pub(crate) fn new(
		gpu: Rc<Gpu>,
		doc: Box<D>,
		extensions: Extensions<D>,
		options: &WindowOptions,
	) -> Self {
		Self::with_channel(gpu, doc, extensions, options, false)
	}

	/// [`DocWindow::new`] with the control channel of the app's own windows
	/// (`app`) or of others ([`set_channels`](crate::set_channels)).
	pub(crate) fn with_channel(
		gpu: Rc<Gpu>,
		doc: Box<D>,
		extensions: Extensions<D>,
		options: &WindowOptions,
		app: bool,
	) -> Self {
		#[cfg(wasm)]
		let _ = app;
		GPU.with_borrow_mut(|shared| {
			if shared.strong_count() == 0 {
				*shared = Rc::downgrade(&gpu);
				#[cfg(any(target_os = "macos", target_os = "linux", windows))]
				crate::cursors::install(&gpu);
			}
		});
		let scope = gpu.error_scope();
		let mut renderer = Renderer::new(&gpu);
		perf::launch_mark("renderer");
		let hangs = gpu.hangs();
		let failures = gpu.failures();
		tracing::info!(gpu = %gpu.info, "rendering");
		let perf = perf::Perf::from_env();
		if perf.printing() {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!("gpu.rendering_on", gpu = gpu.info.to_string()),
			);
			if !renderer.set_gpu_timing(&gpu, true) {
				stencil_trace::errln!("{}", stencil_i18n::tr!("gpu.timestamps_unavailable"));
			}
		}
		let setup = scope.end().map_or_else(Setup::Failed, |()| Setup::Pending);
		// macOS, Linux and Windows make a bare window translucent; elsewhere
		// it is a frameless opaque one.
		let translucent = if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
			options.translucent()
		} else {
			options.material.is_some()
		};
		Self {
			gpu,
			renderer,
			surface: None,
			stale: true,
			#[cfg(target_os = "macos")]
			sync_backing: false,
			#[cfg(target_os = "macos")]
			seen: false,
			look: None,
			hangs,
			failures,
			woke: false,
			short_of_memory: false,
			left_screen: false,
			trim_waits: false,
			loss_reported: false,
			setup,
			told: None,
			held: None,
			prepared: None,
			doc,
			locale_rev: stencil_i18n::revision(),
			name: crate::MAIN,
			title: options.title.clone(),
			a11y_full: false,
			a11y_due: None,
			a11y_sent: f64::NEG_INFINITY,
			a11y_acted: false,
			translucent,
			transparent: translucent,
			backdrop: Backdrop::Material,
			integrated: options.chrome.is_switchable(),
			#[cfg(target_os = "linux")]
			corners: 0.0,
			#[cfg(target_os = "linux")]
			rounded: 0.0,
			start: 0.0,
			now: 0.0,
			timeline: DocClock::default(),
			settings: SystemMedia::default(),
			applied: None,
			#[cfg(native)]
			emulated: crate::Emulation::default(),
			#[cfg(any(target_os = "macos", target_os = "linux", windows))]
			opened: Vec::new(),
			synced: HostSync::default(),
			extensions,
			frame_state: FrameState::default(),
			inset: None,
			perf,
			#[cfg(native)]
			profiling: false,
			input_ms: 0.0,
			input_cpu: 0.0,
			injecting: false,
			tap: crate::tap::window(),
			synthetic_pointer: false,
			battery: None,
			battery_polled: None,
			input_at: f64::NEG_INFINITY,
			paced_at: None,
			frame_limit: None,
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			paced_asked: true,
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			paced: true,
			#[cfg(any(target_os = "macos", target_os = "linux"))]
			unpaced_hold: None,
			#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
			display_hz: None,
			pending_move: None,
			scrolls: Resampler::default(),
			#[cfg(native)]
			channel: crate::channel::channel(app),
			#[cfg(native)]
			state: None,
			opens: Vec::new(),
			#[cfg(any(target_os = "linux", target_os = "macos", windows))]
			extension_menu: None,
		}
	}

	/// Handles `opens` (the launch's [`Event::OpenUrl`] /
	/// [`Event::OpenFiles`], [`crate::opens`]) as host events right after
	/// [`Doc::attached`].
	#[must_use]
	pub fn opening(mut self, opens: Vec<Event>) -> Self {
		self.opens = opens;
		self
	}

	/// Presents with `surface`, made on the window this attaches to with
	/// the window's device ([`checked_surface`]), instead of making its own
	/// as it attaches.
	#[cfg(target_os = "linux")]
	#[must_use]
	pub(crate) fn presenting(mut self, surface: Surface) -> Self {
		self.surface = Some(surface);
		self
	}

	/// Names the window for the control protocol's `target` command (a
	/// second window such as a `popup`).
	#[must_use]
	pub const fn named(mut self, name: &'static str) -> Self {
		self.name = name;
		self
	}

	/// Document timeline time (ms) at the current app time.
	pub(crate) fn doc_now(&self) -> f64 {
		self.timeline.at(self.now)
	}

	/// The document keeps this wake alive for its workers and the device.
	#[cfg(native)]
	fn set_waker(&mut self, wake: Wake) {
		#[cfg(windows)]
		if let Wake::Fn(post) = &wake {
			self.gpu.device.on_d3d11_loss(post);
		}
		crate::Pane::waker(&mut *self.doc, wake);
	}

	/// An error scope over GPU work of the window's setup while it is under
	/// way ([`Setup::Pending`]).
	fn setup_scope(&self) -> Option<ErrorScope> {
		matches!(self.setup, Setup::Pending).then(|| self.gpu.error_scope())
	}

	/// Ends `scope` ([`Self::setup_scope`]); whether the window goes on, as
	/// an error refuses it ([`Self::refuse`]).
	fn setup_ok(&mut self, host: &mut Host, scope: Option<ErrorScope>) -> bool {
		match scope.map(ErrorScope::end) {
			Some(Err(error)) => {
				self.refuse(host, &error);
				false
			},
			_ => true,
		}
	}

	/// The GPU failed setting the window up (`error`, out of memory with
	/// many windows opening at once): it closes, dropping its app, and does
	/// nothing more meanwhile; the app runs on in its other windows, which
	/// are told ([`GpuPolicy::refused`](crate::GpuPolicy::refused)). A window
	/// that can't close (iOS, Android, the web) stays, drawing nothing.
	#[cfg_attr(
		not(any(target_os = "macos", target_os = "linux", windows)),
		expect(clippy::needless_pass_by_ref_mut, reason = "only a desktop window closes")
	)]
	fn refuse(&mut self, host: &mut Host, error: &stencil_ui::gfx::Error) {
		tracing::error!(
			window = self.name,
			gpu = %self.gpu.info,
			%error,
			"the gpu refused the window; it closes"
		);
		self.setup = Setup::Refused;
		self.surface = None;
		self.held = None;
		self.told = None;
		let refusal = Refusal::of(error);
		#[cfg(target_os = "linux")]
		if refusal == Refusal::Failed {
			crate::gpu_recovery::failed_setup();
		}
		let wakes: Vec<stencil_platform::Proxy> = REFUSED.with_borrow_mut(|r| {
			r.refusals.push(refusal);
			r.windows.iter().map(|(_, proxy)| proxy.clone()).collect()
		});
		for wake in wakes {
			wake.wake();
		}
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		host.close();
		#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
		let _ = host;
	}

	/// Tells the app of the windows the GPU refused since it last heard.
	fn tell_refused(&mut self) {
		while let Some(refusal) = self.told.as_mut().and_then(Told::unheard) {
			if let Some(gpu) = self.doc.gpu() {
				gpu.refused(&self.gpu.info, refusal);
			}
		}
	}

	/// Tells the document the system settings, with the extensions'
	/// overrides, that changed since it last heard.
	pub(crate) fn sync_media(&mut self) {
		#[cfg(native)]
		let media = self.settings.emulated(self.emulated);
		#[cfg(wasm)]
		let media = self.settings;
		media.apply(&mut *self.doc, &mut self.applied);
	}

	/// Applies changes to the active locale or translation catalogs.
	pub(crate) fn sync_locale(&mut self) {
		let revision = stencil_i18n::revision();
		if self.locale_rev != revision {
			self.locale_rev = revision;
			self.doc.ui().sync_locale();
			self.doc.locale_changed();
			self.frame_state.invalidate();
			self.held = None;
		}
	}

	/// The document's frame at `now` ([`crate::update`]), then the
	/// extensions ([`Extension::updated`](crate::Extension::updated)).
	/// Returns whether another frame is needed.
	#[cfg(native)]
	pub(crate) fn update_doc(&mut self, now: f64) -> bool {
		self.frame_state.invalidate();
		let more = crate::update(&mut *self.doc, now);
		self.extensions.updated(self.doc.ui()) || more
	}

	/// Brings the app clock to the host's current time before handlers run,
	/// so animations and timers they start begin now rather than at the
	/// (possibly long past) last frame, like the DOM's `document.timeline`.
	fn catch_up(&mut self, host: &Host) {
		self.now = ((host.now() - self.start) * 1000.0).max(self.now);
		let now = self.doc_now();
		self.doc.ui().now = now;
	}

	/// Reads the platform's keyboard layout into the document's host config
	/// ([`stencil_ui::HostCaps::keyboard_layout`]) as a key goes down: no
	/// platform event reports a layout switch, so each press reads it.
	fn sync_keyboard_layout(&mut self) {
		let layout = keyboard_layout();
		let ui: &mut stencil_ui::Document = self.doc.ui();
		if ui.host_config().caps.keyboard_layout != layout {
			let mut config = *ui.host_config();
			config.caps.keyboard_layout = layout;
			ui.set_host_config(config);
		}
	}

	/// Publishes the traffic-light inset as `--tl-inset` on `:root` (0 in
	/// full screen and while the app draws its own) for topbars that pad
	/// their leading edge by it, and asks for the frame that shows a change.
	fn sync_inset(&mut self, host: &mut Host) {
		if !self.integrated {
			return;
		}
		let inset = host.traffic_lights_inset();
		if self.inset != Some(inset) {
			self.inset = Some(inset);
			let ui = self.doc.ui();
			let root = ui.root();
			ui.style(root).var("--tl-inset", Length::from(inset));
			host.request_frame();
		}
	}

	/// Follows the host's window corner radius (Linux client-side frames,
	/// 0 while square): rounded corners need a swapchain that composites
	/// with alpha, so it turns translucent while they are (and opaque again
	/// after, unless the window has a material). Without a translucent
	/// swapchain the corners stay square.
	#[cfg(target_os = "linux")]
	fn sync_corners(&mut self, host: &Host) {
		let radius = host.window_radius();
		if self.corners == radius {
			return;
		}
		self.corners = radius;
		let Some(surface) = &mut self.surface else {
			return;
		};
		let alpha = self.transparent || radius > 0.0;
		let applied = surface.set_opaque(&self.gpu, !alpha);
		self.rounded = if applied && radius > 0.0 {
			radius as f32
		} else {
			0.0
		};
	}

	/// The frame's clear color for `clear`, the window's background: with
	/// rounded corners the document fills and clips to the rounded viewport
	/// with it and the corners outside clear transparent.
	#[cfg(target_os = "linux")]
	fn round_corners(&mut self, host: &Host, clear: Rgba) -> Rgba {
		self.sync_corners(host);
		let corners =
			(self.rounded > 0.0).then_some(WindowCorners { radius: self.rounded, fill: clear });
		self.doc.ui().set_window_corners(corners);
		if corners.is_some() {
			Rgba::TRANSPARENT
		} else {
			clear
		}
	}

	/// Ends a turn that ran app code: delivers the events stencil-ui queued
	/// (Focus, Blur, Input, Scroll, …) that nothing delivered yet, and asks
	/// for a frame when handlers ran, as they may have changed the document.
	/// Input handling and a frame's update deliver what they queue; menu
	/// actions, system and host events, wakes and the post-update `sync`
	/// do not. Without this, a later input's handlers would run before the
	/// events an earlier turn queued, and a stale Focus would reach its
	/// handlers after focus moved on.
	fn deliver_queued(&mut self, host: &mut Host) {
		let delivered = self.doc.ui().dispatch_pending();
		self.doc.document_frame_done();
		if delivered {
			self.frame_state.invalidate();
			host.request_frame();
		}
	}

	/// Feeds one input event to the document.
	pub(crate) fn dispatch(&mut self, event: InputEvent) -> bool {
		self.frame_state.invalidate();
		self.doc.ui().handle_input(event)
	}

	/// Pushes document state (the cursor unless the pointer is injected), the
	/// app's queued effects, its input region, its web views and its menu
	/// changes to the host.
	/// A drag out requested by an injected event stays with the control
	/// channel (the host can only drag from a real press), which ends it with
	/// `drag-end`; on iOS and Android, which drag nothing out of the window,
	/// the document carries a real press's drag itself
	/// ([`Document::drag_inside`](stencil_ui::Document::drag_inside)).
	fn sync(&mut self, host: &mut Host) {
		self.sync_locale();
		// Elsewhere there is no primary selection to paste: `push` drops the
		// request.
		#[cfg(target_os = "linux")]
		self.paste_primary(host);
		// App sync drains actions deferred by document handlers. Collect the
		// resulting focus, IME and drag requests while this input is still
		// the host's current event, not on the following display refresh.
		self.doc.sync(host);
		self.sync_backdrop(host);
		let cursor = !self.synthetic_pointer;
		if self.injecting {
			self.synced.drop_drag(self.doc.ui());
		}
		#[cfg(not(hosts))]
		if self.doc.ui().drag_inside() {
			host.request_frame();
		}
		// A browser drags out only from the mouse or pen press it is
		// delivering; one asked for later (past a move threshold, as pane and
		// file drags are) or from a finger is carried inside the page.
		#[cfg(wasm)]
		if !host.drags_out() && self.doc.ui().drag_inside() {
			host.request_frame();
		}
		self.synced.push(host, self.doc.ui(), cursor);
		// After the document's own sync, which may move its region.
		self.synced.push_input_region(host, self.doc.ui());
		// The document may have traded the native traffic lights for its own.
		self.sync_inset(host);
		#[cfg(any(target_os = "linux", target_os = "android"))]
		self.sync_drawn_menu(host);
		if let Some(menus) = self.doc.menus() {
			menus.push(host);
		}
		#[cfg(any(target_os = "macos", windows))]
		self.show_extension_menu(host);
		let mut cx = Synced {
			host:      Some(&mut *host),
			doc:       Lent::new(&mut *self.doc),
			title:     &mut self.title,
			clipboard: None,
		};
		if self.extensions.synced(&mut cx) {
			host.request_frame();
		}
	}

	/// Shows the backdrop the document asks for ([`Doc::backdrop`]), and has
	/// the swapchain composite with alpha only while something shows through
	/// it (Linux: or its rounded corners need it).
	fn sync_backdrop(&mut self, host: &mut Host) {
		let backdrop = self.doc.backdrop();
		if self.backdrop == backdrop {
			return;
		}
		self.backdrop = backdrop;
		host.set_backdrop(backdrop);
		let transparent = self.translucent && backdrop != Backdrop::Opaque;
		if self.transparent == transparent {
			return;
		}
		self.transparent = transparent;
		#[cfg(target_os = "linux")]
		let alpha = transparent || self.corners > 0.0;
		#[cfg(not(target_os = "linux"))]
		let alpha = transparent;
		if let Some(surface) = &mut self.surface {
			surface.set_opaque(&self.gpu, !alpha);
		}
		self.stale = true;
		host.request_frame();
	}

	/// What the document and the surface were last sized for.
	#[cfg(target_os = "macos")]
	fn drawn_for(&mut self) -> DrawnFor {
		let ui = self.doc.ui();
		DrawnFor {
			viewport: (ui.viewport.w, ui.viewport.h),
			scale:    ui.scale,
			surface:  self.surface.as_ref().map(Surface::size),
		}
	}

	/// Pastes the primary selection where the document asked for it
	/// ([`HostRequest::PastePrimary`](stencil_ui::HostRequest::PastePrimary),
	/// a middle click) as Edit ▸ Paste pastes the clipboard: the document's
	/// own paste first ([`Doc::paste`], a terminal's), else its text into the
	/// focused element. Nothing, when the document's preference turned
	/// middle-click paste off
	/// ([`HostPrefs::middle_paste`](stencil_ui::HostPrefs::middle_paste)) or,
	/// without one, the desktop did ([`Host::middle_paste`]). The selection is
	/// read off the UI thread (another client's answers when it will): its
	/// text is pasted by the sync after it was read.
	#[cfg(target_os = "linux")]
	fn paste_primary(&mut self, host: &mut Host) {
		for text in crate::clipboard::take_primary(self.doc.ui()) {
			let primary = ClipboardData { text: Some(text), ..ClipboardData::default() };
			if self.doc.paste(&primary)
				|| primary
					.text
					.is_some_and(|text| self.dispatch(InputEvent::Paste(text)))
			{
				host.request_frame();
			}
		}
		if !self.synced.take_paste_primary(self.doc.ui()) {
			return;
		}
		let pref = self.doc.ui().host_config().prefs.middle_paste;
		if !pref.unwrap_or_else(|| host.middle_paste()) {
			return;
		}
		crate::clipboard::read_primary(self.doc.ui(), host.primary_reader());
	}

	/// Ends the drawn context menu that closed itself
	/// ([`Self::drawn_menu_ended`]), shows the one an extension asked for
	/// (Linux: a page's, [`Extension::menu`](crate::Extension::menu)), then
	/// shows or closes the one the document asks for, taking the
	/// request from [`crate::Menus::push`]. The extensions draw them
	/// ([`Extension::popup`](crate::Extension::popup)); with none drawing
	/// it, a menu ends at once without a choice.
	#[cfg(any(target_os = "linux", target_os = "android"))]
	fn sync_drawn_menu(&mut self, host: &mut Host) {
		if let Some(ended) = self.extensions.popup_ended(self.doc.ui()) {
			#[cfg(target_os = "linux")]
			self.drawn_menu_ended(host, ended.chosen);
			#[cfg(target_os = "android")]
			host.end_drawn_menu(ended.chosen);
		}
		#[cfg(target_os = "linux")]
		if let Some((owner, asked, at)) = self.extensions.menu() {
			let rows = menu::resolve(&asked, Target::Linux, &self.title);
			self.end_drawn_menu(host);
			if self.extensions.popup(self.doc.ui(), rows, at) {
				self.extension_menu = Some(owner);
				host.set_drawn_menu(true);
			}
			host.request_frame();
		}
		let Some(menus) = self.doc.menus() else {
			return;
		};
		let open = match menus.take_request() {
			None => return,
			// The document's menu is not the one showing.
			#[cfg(target_os = "linux")]
			Some(Request::Close) if self.extension_menu.is_some() => return,
			Some(Request::Close) => None,
			Some(Request::Open(popup)) => {
				Some((menu::resolve(&popup.menu, Target::Linux, &self.title), popup.at))
			},
		};
		self.end_drawn_menu(host);
		if let Some((rows, at)) = open {
			if self.extensions.popup(self.doc.ui(), rows, at) {
				#[cfg(target_os = "linux")]
				host.set_drawn_menu(true);
			} else {
				host.end_drawn_menu(None);
			}
		}
		host.request_frame();
	}

	/// Removes the drawn context menu, if one shows, and ends it without a
	/// choice: `MenuClosed` follows from the host (on Linux, for the
	/// document's menu: [`Self::drawn_menu_ended`]).
	#[cfg(any(target_os = "linux", target_os = "android"))]
	fn end_drawn_menu(&mut self, host: &mut Host) {
		if self.extensions.close_popup(self.doc.ui()) {
			#[cfg(target_os = "linux")]
			self.drawn_menu_ended(host, None);
			#[cfg(target_os = "android")]
			host.end_drawn_menu(None);
		}
	}

	/// The drawn context menu ended, with row `chosen` or none: the native
	/// views take input again, and an extension's menu ends with it
	/// ([`Extension::menu_ended`](crate::Extension::menu_ended)); the
	/// document's menu ends through the host, whose `MenuClosed` (and the
	/// row's action) follows.
	#[cfg(target_os = "linux")]
	fn drawn_menu_ended(&mut self, host: &mut Host, chosen: Option<menu::Command>) {
		host.set_drawn_menu(false);
		if let Some(owner) = self.extension_menu.take() {
			let doc = crate::Lent::new(&mut *self.doc);
			self
				.extensions
				.menu_ended(owner, host, doc, chosen.as_ref());
			return;
		}
		host.end_drawn_menu(chosen);
	}

	/// Closes the shown context menu (the host's, or on Linux and Android
	/// the drawn one); `MenuClosed` follows.
	#[cfg(native)]
	#[cfg_attr(
		not(any(target_os = "linux", target_os = "android")),
		expect(
			clippy::unused_self,
			clippy::needless_pass_by_ref_mut,
			reason = "only the drawn menu (Linux, Android) needs `self`"
		)
	)]
	pub(crate) fn close_popup(&mut self, host: &mut Host) {
		#[cfg(any(target_os = "linux", target_os = "android"))]
		self.end_drawn_menu(host);
		#[cfg(not(any(target_os = "linux", target_os = "android")))]
		host.close_popup_menu();
	}

	/// Offers host `event` to the extensions
	/// ([`Extension::host_event`](crate::Extension::host_event)): `Ok` with
	/// whether a handler took it once one consumed it.
	///
	/// # Errors
	/// No extension consumed `event`.
	fn extension_event(&mut self, host: &mut Host, event: Event) -> Result<bool, Event> {
		let doc = Lent::new(&mut *self.doc);
		self.extensions.host_event(Some(host), doc, event)
	}

	/// Shows the context menu an extension asked for (a page's whose engine
	/// shows none, [`Extension::menu`](crate::Extension::menu)) as the
	/// host's own, over the document's should both ask at once; its row
	/// comes back as [`Event::Menu`] ([`Self::extension_menu_ended`]).
	#[cfg(any(target_os = "macos", windows))]
	fn show_extension_menu(&mut self, host: &mut Host) {
		if let Some((owner, asked, at)) = self.extensions.menu() {
			host.popup_menu(&asked, at);
			self.extension_menu = Some(owner);
		}
	}

	/// Ends the host's context menu an extension asked for with row
	/// `chosen` (none when dismissed); `false` when the menu that ended is
	/// the document's.
	#[cfg(any(target_os = "macos", windows))]
	fn extension_menu_ended(&mut self, host: &mut Host, chosen: Option<menu::Command>) -> bool {
		let Some(owner) = self.extension_menu.take() else {
			return false;
		};
		let doc = Lent::new(&mut *self.doc);
		self
			.extensions
			.menu_ended(owner, host, doc, chosen.as_ref());
		true
	}

	/// The context menu closed: forgets it, releases the pointer button the
	/// menu's tracking loop swallowed, then tells the document.
	fn menu_closed(&mut self) {
		if let Some(menus) = self.doc.menus() {
			menus.forget_popup();
		}
		if let Some(release) = swallowed_release(self.doc.ui()) {
			self.dispatch(release);
		}
		self.doc.menu_closed();
	}

	/// The drag out of the window ended with `op`: releases the pointer
	/// button the drag loop swallowed, then tells the source element. The
	/// macOS and Windows hosts deliver that release themselves right before
	/// `DragEnded`, so this is a backstop for hosts that do not (it finds no
	/// button down otherwise).
	fn drag_ended(&mut self, op: Option<stencil_platform::DropOp>) -> bool {
		if let Some(release) = swallowed_release(self.doc.ui()) {
			self.dispatch(release);
		}
		translate(Event::DragEnded(op)).is_some_and(|end| self.dispatch(end))
	}

	/// Delivers an event through [`PlatformApp::event`] as injected by the
	/// control channel.
	#[cfg(native)]
	pub(crate) fn inject(&mut self, host: &mut Host, event: Event) -> bool {
		self.injecting = true;
		let handled = PlatformApp::event(self, host, event);
		self.injecting = false;
		handled
	}

	/// Hands the host the accessibility changes since the last update (the
	/// complete tree with `full`), if any.
	fn send_accessibility(&mut self, host: &mut Host, full: bool) {
		self.a11y_sent = self.now;
		self.a11y_due = None;
		let title = Some(self.title.as_str());
		let ui = self.doc.ui();
		if !full && !ui.accessibility_dirty(title) {
			return;
		}
		let _a11y = tracing::trace_span!("accessibility", full).entered();
		if let Some(update) = ui.accessibility_update(title, full) {
			host.update_accessibility(update);
		}
	}

	/// A client is about to read the accessibility tree
	/// ([`Event::AccessibilityRead`]): the tree it reads is the document as
	/// it is now, laid out first if it changed since the last frame.
	/// `focused_only` answers `AXFocusedUIElement` probes without hydrating
	/// the whole document or mutating incremental change tracking.
	fn read_accessibility(&mut self, host: &mut Host, full: bool, focused_only: bool) {
		let ui = crate::inspect_document(&mut *self.doc);
		if focused_only {
			let _a11y =
				tracing::trace_span!("accessibility", full = false, focused_only = true).entered();
			let update = ui.accessibility_focused(Some(self.title.as_str()));
			host.update_accessibility(update);
			return;
		}
		self.a11y_full &= !full;
		self.send_accessibility(host, full);
	}

	/// [`PlatformApp::event`] for events the document may handle: presses
	/// on `app-region: drag` areas move the window (a double click zooms it
	/// like a titlebar). `time` is the event's host time, when known.
	fn input(&mut self, host: &mut Host, event: Event, time: Option<f64>) -> bool {
		#[cfg(any(target_os = "linux", target_os = "android"))]
		match self.extensions.route(self.doc.ui(), &event) {
			Route::Pass => {},
			Route::Swallow => return true,
			Route::Dismiss { deliver } => {
				self.end_drawn_menu(host);
				if !deliver {
					return true;
				}
			},
		}
		if let Event::PointerDown { pos, button, mods, clicks, pointer } = event
			&& (button == PointerButton::Primary
				|| cfg!(target_os = "linux") && button == PointerButton::Secondary)
			&& self.doc.ui().drag_region_at(pos.x, pos.y)
		{
			let (x, y) = (pos.x, pos.y);
			#[cfg(native)]
			if self.intercept_chrome_extensions(host, &InputEvent::PointerDown {
				x,
				y,
				button,
				clicks,
				pointer,
				mods,
			}) {
				return true;
			}
			// Linux title bars drawn by the app: a right-click opens the
			// compositor's window menu.
			#[cfg(target_os = "linux")]
			if button == PointerButton::Secondary {
				host.show_window_menu(pos);
				return true;
			}
			if clicks == 2 {
				host.titlebar_double_click();
			} else {
				host.begin_window_drag();
			}
			// The native drag loop swallows the mouse-up.
			self.dispatch(InputEvent::PointerUp { x, y, button, pointer, mods });
			return true;
		}
		let time = time.filter(|_| !self.injecting);
		// Predictions belong to the contact move being delivered (deferred
		// hover moves would read a later event's).
		let predicted =
			if !self.injecting && matches!(event, Event::PointerMove { pressed: true, .. }) {
				host.predicted()
			} else {
				Vec::new()
			};
		#[cfg(not(hosts))]
		let touch_down = matches!(event, Event::PointerDown {
			pointer: stencil_platform::Pointer { kind: stencil_platform::PointerType::Touch, .. },
			..
		});
		let handled = translate(event).is_some_and(|input| {
			#[cfg(native)]
			if self.intercept_extensions(host, &input) {
				return true;
			}
			if let Some(secs) = time {
				let at = self.doc_time(secs);
				self.doc.ui().set_input_time(at);
			}
			if !predicted.is_empty() {
				let samples = predicted
					.iter()
					.map(|s| PointerSample {
						x:        s.pos.x,
						y:        s.pos.y,
						pressure: s.pressure,
						tilt:     s.tilt,
						time:     self.doc_time(s.time),
					})
					.collect();
				self.doc.ui().set_predicted(samples);
			}
			self.dispatch(input)
		});
		// iOS recognizes pinches itself: it hands further fingers over raw
		// where the document asks for them (`touch-action`).
		#[cfg(not(hosts))]
		if touch_down {
			host.set_raw_touches(self.doc.ui().input().raw_touches());
		}
		handled
	}

	/// Host time `secs` (the host clock, like [`Host::now`]) on the document
	/// timeline, in ms: frozen time while the timeline is frozen.
	fn doc_time(&self, secs: f64) -> f64 {
		self.timeline.at((secs - self.start) * 1000.0)
	}

	/// Presents the frame the renderer drew, sending the native view geometry
	/// the extensions staged with the frame (`web`,
	/// [`Extension::present`](crate::Extension::present)) in the Core
	/// Animation transaction it presents in, where the host has one, so a
	/// page never moves a frame ahead of its chrome. Keeps [`Self::stale`]
	/// and the next frame's request in step with what became of it. `now`:
	/// its document time (ms).
	fn present(&mut self, host: &mut Host, web: bool, now: f64, source: FrameSource) {
		// A device lost since the frame drew takes no more work. The open
		// setup scope may still refuse this window, and its question would
		// close with it: `frame` reports once the scope passes.
		let lost = if cfg!(windows) && matches!(self.setup, Setup::Pending) {
			self.gpu.lost()
		} else {
			self.device_lost()
		};
		if lost {
			return;
		}
		let Some(surface) = self.surface.as_mut() else {
			return;
		};
		#[cfg(target_os = "macos")]
		let sync = web || self.sync_backing || host.live_resizing();
		#[cfg(target_os = "macos")]
		surface.set_tiled(!self.transparent || host.tiled_backdrop());
		#[cfg(target_os = "ios")]
		let sync = web || host.live_resizing();
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		surface.set_presentation_mode(stencil_ui::gfx::PresentationMode::for_resize(sync));
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		if web {
			host.begin_geometry();
		}
		if web {
			self.extensions.present(host, now);
		}
		let presented = match source {
			FrameSource::Drawn => self.renderer.present_with(&self.gpu, surface, || {
				#[cfg(target_os = "linux")]
				if web {
					host.flush_webviews();
				}
			}),
			FrameSource::Scene { scale, clear } => {
				let (scene, glyphs) = self.doc.ui().last_frame();
				let _span = tracing::trace_span!("render").entered();
				self
					.renderer
					.render_surface(&self.gpu, surface, scene, glyphs, scale, clear)
			},
		};
		// Not on screen: the next frame renders again, changed or not.
		self.stale = presented != Presented::Shown;
		#[cfg(target_os = "macos")]
		if self.sync_backing && !self.stale {
			self.sync_backing = false;
			tracing::debug!("presented first frame on new window backing");
		}
		// The next turn can take input. A drawn but unpresented frame
		// must not mark the launch interactive or arm freeze reporting.
		if presented == Presented::Shown && matches!(self.setup, Setup::Pending) {
			self.setup = Setup::Done;
			#[cfg(native)]
			host.proxy().wake();
		}
		#[cfg(target_os = "android")]
		host.startup_frame(presented == Presented::Shown);
		if presented == Presented::Late {
			self.perf.deferred();
			// A frame callback may never come for a surface that committed
			// nothing: retry on a timer, a refresh later.
			host.request_frame_after(LATE_RETRY_SECS);
		}
		// Glyphs the atlas had no room for draw next frame, which makes
		// room, and fragment canvases held at a coarse raster scale through a
		// zoom draw at the exact one: render it even when nothing else
		// changes. A background shader (Direct3D 11, Metal) that finished
		// while this frame drew also asks for a redraw right away.
		#[cfg(native)]
		let landed = self.renderer.pipelines_landed();
		#[cfg(not(native))]
		let landed = false;
		if self.renderer.missing_glyphs() || self.renderer.settling() || landed {
			self.stale = true;
			host.request_frame();
		}
		if web {
			#[cfg(any(target_os = "macos", target_os = "ios"))]
			{
				host.commit_geometry();
				surface.set_presentation_mode(stencil_ui::gfx::PresentationMode::for_resize(
					host.live_resizing(),
				));
			}
			self
				.extensions
				.presented(host, presented == Presented::Shown);
		}
	}

	/// Whether the GPU device is lost; the first time its report is complete,
	/// logs it and tells the app's GPU policy. The window stops drawing on a
	/// lost device.
	fn device_lost(&mut self) -> bool {
		if self.loss_reported {
			return true;
		}
		if !self.gpu.lost() {
			return false;
		}
		let reason = self.gpu.lost_reason();
		// A courier stops the device before it asks the driver why. It wakes
		// us again once the reason is available, even after the last frame.
		#[cfg(windows)]
		if reason.is_none() && self.gpu.device.d3d11_stopped() {
			return true;
		}
		self.loss_reported = true;
		#[cfg(target_os = "linux")]
		crate::gpu_recovery::failed_setup();
		tracing::error!(
			gpu = %self.gpu.info,
			reason = reason.as_deref().unwrap_or("not given"),
			"the gpu device is lost; the window stops drawing"
		);
		if let Some(gpu) = self.doc.gpu() {
			gpu.lost(&self.gpu.info, reason.as_deref());
		}
		true
	}

	/// Paints and presents an updated document. Native geometry is staged
	/// after paint (it reads the paint order) and committed with the drawable,
	/// before hover or host sync can open, close or move any view.
	fn draw_updated(
		&mut self,
		host: &mut Host,
		now: f64,
		options: RenderOptions,
		clear: Rgba,
		sample: &mut perf::Sample,
	) -> Option<ScenePass> {
		let surface = self.surface.as_mut()?;
		// Failed or interrupted work can leave holes in otherwise clean caches.
		let failures = self.gpu.failures();
		let woke = std::mem::take(&mut self.woke);
		if failures != self.failures || woke {
			tracing::debug!(
				failed = failures - self.failures,
				woke,
				"gpu work failed or the system woke; redrawing with fresh caches"
			);
			self.failures = failures;
			self.renderer.reset_caches();
			self.prepared = None;
			self.stale = true;
		}
		let ui = self.doc.ui();
		let (scene, pass) = if let Some(prepared) = self.prepared.take() {
			// Painting the newer tick first could start another capture every
			// turn (an animated filter mask) and never show a frame. Finish
			// this one, then service any changes made while it was in flight.
			host.request_frame();
			let pass = ScenePass { drawn: true, generation: ui.generation(), dirty: false };
			(Some(prepared), pass)
		} else {
			surface.set_options(&self.gpu, &options);
			self.renderer.set_options(&self.gpu, &options);
			// Compare the sample count we can draw, not one still compiling.
			// The frame cap changes when we draw, not the pixels we show.
			let look = Some((
				RenderOptions { msaa: self.renderer.samples(), max_fps: None, ..options },
				clear,
			));
			let forced = std::mem::take(&mut self.stale) || self.look != look;
			self.look = look;
			let stale = forced || ui.needs_paint();
			let scale = ui.scale;
			if stale {
				let start = Instant::now();
				let _paint = tracing::trace_span!("paint").entered();
				ui.prepare_scene(&self.gpu, &mut self.renderer);
				sample.paint = start.elapsed().as_secs_f64() * 1000.0;
				sample.painted(ui.take_paint_counts());
			}
			let generation = ui.generation();
			let dirty = stale && ui.needs_paint();
			let web = self.extensions.stage(host, ui, now);
			if forced || web {
				self.renderer.forget_screen();
			}
			let drawn = stale || web;
			let scene = drawn.then_some(Prepared { scale, clear, web, now });
			if drawn && (self.renderer.submitting() || self.renderer.gpu_behind(&self.gpu)) {
				self.prepared = scene;
				self.perf.deferred();
				host.request_frame_after(LATE_RETRY_SECS);
				return Some(ScenePass { drawn: false, generation, dirty });
			}
			(scene, ScenePass { drawn, generation, dirty })
		};
		// Hidden canvases age even while idle. Trim before present: trimming
		// afterward would join the just-scheduled courier submission here.
		trim(&mut self.renderer, &self.gpu, Some(surface), &mut self.short_of_memory, host);
		if let Some(Prepared { scale, clear, web, now: painted_at }) = scene {
			let source = if cfg!(any(target_os = "android", target_os = "ios", target_os = "macos")) {
				FrameSource::Scene { scale, clear }
			} else {
				let (scene, glyphs) = ui.last_frame();
				let _span = tracing::trace_span!("render").entered();
				self
					.renderer
					.draw(&self.gpu, surface, scene, glyphs, scale, clear);
				FrameSource::Drawn
			};
			let redraw = self.stale;
			self.present(host, web, painted_at, source);
			self.stale |= redraw;
			self.paced_at = Some(now);
			// The trim above ran before this frame, perhaps the last for long.
			host.request_frame_after(Renderer::FIRST_TRIM.as_secs_f64());
			sample.web = web;
			sample.gfx = self.renderer.frame_timings();
		}
		Some(pass)
	}

	/// Sample deadlines again even when an earlier stage already requested
	/// a frame. Callbacks and fit can start delayed motion, and a painter's
	/// first request arrives only while building the scene.
	fn after_scene(&mut self, scene: Option<ScenePass>) -> bool {
		let ui = self.doc.ui();
		ui.schedule_motion() || ui.refresh_pending() || scene.is_some_and(|pass| pass.changed(ui))
	}

	/// Presents `held` now that the surface has a drawable free, and asks
	/// again for the frames it asked for: a timer it set may have come due
	/// while it waited, and the host ran this frame for it, so nothing else
	/// would bring the paced animations' next frame.
	fn present_held(&mut self, host: &mut Host, held: Held) {
		let _frame = tracing::trace_span!("present_held").entered();
		let Held { mut sample, at, more, next, ticking, options, clear, now, .. } = held;
		let scope = self.setup_scope();
		let cpu = perf::thread_cpu_ms();
		let scene = if self.device_lost() {
			None
		} else {
			self.draw_updated(host, now, options, clear, &mut sample)
		};
		let late = self.after_scene(scene);
		let more = more || late;
		sample.thread += perf::thread_cpu_ms() - cpu;
		if !self.setup_ok(host, scope) {
			return;
		}
		if scene.is_some_and(|pass| pass.drawn) {
			self.record(sample, at, more);
		} else {
			self.perf.idle(more, Some(at));
		}
		let paced = self.paced(self.now);
		// This callback consumed a frame request. Input that arrived while
		// waiting still needs its own refresh and scroll sample.
		let next = next || late || self.pending_move.is_some() || self.scrolls.pending();
		self.request_next(host, next, ticking, paced);
		self.doc.document_frame_done();
		if let Some(due) = self.a11y_due {
			host.request_frame_after(((due - self.now) / 1000.0).max(0.0));
		}
	}

	/// Output and app ticks follow the same motion grid. On a Mac the
	/// display link itself may already be ticking at that rate.
	fn request_paced(host: &mut Host, wait: f64) {
		#[cfg(target_os = "macos")]
		host.request_paced_frame(wait);
		#[cfg(not(target_os = "macos"))]
		host.request_frame_after(wait);
	}

	/// Asks for the frame after the one at [`Self::now`]: at the next refresh
	/// when `next`, else at the app's paced tick when it is `ticking`, else
	/// when the document's next timer comes due, no sooner than `paced`.
	fn request_next(&mut self, host: &mut Host, next: bool, ticking: bool, paced: Option<f64>) {
		if next {
			host.request_frame();
		} else if let Some(wait) = paced.filter(|_| ticking) {
			Self::request_paced(host, wait);
		} else if let Some(due) = self.doc.ui().next_timer_due()
			&& let Some(ms) = self.timeline.app_ms(due - self.doc_now())
		{
			let due = ms / 1000.0;
			host.request_frame_after(paced.map_or(due, |wait| wait.max(due)));
		}
	}

	/// [`perf::Perf::turn`]; the launch turning interactive tells the host
	/// (macOS installs the app icon then, off the first frame's path; macOS
	/// and Windows start the web views' host process a moment later) and, on
	/// the process's first launch with glibc's allocator, hands what the
	/// launch freed back to the system, off the main thread
	/// ([`stencil_os::memory::release_free_heap`]).
	#[cfg_attr(
		not(any(target_os = "macos", windows)),
		expect(
			clippy::needless_pass_by_ref_mut,
			reason = "macOS and Windows tell the host through it"
		)
	)]
	fn turn(&mut self, host: &mut Host) {
		// A window drawn before it shows gets its focus as it comes up.
		#[cfg(target_os = "macos")]
		if host.showing() {
			return;
		}
		if matches!(self.setup, Setup::Done) && self.perf.turn() {
			#[cfg(target_os = "linux")]
			crate::gpu_recovery::interactive();
			#[cfg(desktop)]
			stencil_trace::freeze::watch();
			#[cfg(all(target_os = "linux", target_env = "gnu"))]
			{
				// Once per process: the heap is the process's, not the window's.
				static TRIMMED: std::sync::Once = std::sync::Once::new();
				TRIMMED.call_once(|| {
					stencil_thread::pool(stencil_thread::Qos::Utility)
						.spawn(stencil_os::memory::release_free_heap);
				});
			}
			#[cfg(any(target_os = "macos", windows))]
			host.launched();
		}
		#[cfg(not(any(target_os = "macos", windows)))]
		let _ = host;
	}

	/// Records a presented frame's `sample` for the perf summary and the
	/// extensions: `at` is the host time (s) of the refresh it was drawn in,
	/// `more` whether it asked for the next.
	fn record(&mut self, sample: perf::Sample, at: f64, more: bool) {
		#[cfg(native)]
		self.follow_profile();
		let gpu = self.renderer.take_gpu_times();
		#[cfg(native)]
		self.frame_extensions(&sample, gpu.last().copied());
		self.perf.record(sample, &gpu, Some(at), more);
	}

	/// Times the GPU work of frames from when a profile starts recording, for
	/// its `frame gpu_ms` track ([`perf`]), until it ends; a window that
	/// times its frames anyway (`STENCIL_PERF`) is left as it is.
	#[cfg(native)]
	fn follow_profile(&mut self) {
		let recording = stencil_trace::profile::active();
		if recording == self.profiling {
			return;
		}
		self.profiling = recording;
		if !self.perf.printing() {
			self.renderer.set_gpu_timing(&self.gpu, recording);
		}
	}

	/// Dispatches the pointer move held back by [`PlatformApp::event`], if
	/// any, so it reaches the document before what follows it.
	fn flush_move(&mut self, host: &mut Host) {
		if let Some((event, time)) = self.pending_move.take() {
			self.timed(host, event, time);
		}
	}

	/// Dispatches the precise scrolls the current frame shows, or all of
	/// them after [`Resampler::flush`].
	fn send_scrolls(&mut self, host: &mut Host) {
		while let Some(report) = self.scrolls.next() {
			self.timed(host, report.event(), Some(report.time));
		}
	}

	/// [`Self::handle`], adding its wall and CPU time to the input time the
	/// next frame's sample reports.
	fn timed(&mut self, host: &mut Host, event: Event, time: Option<f64>) -> bool {
		let (start, cpu) = (Instant::now(), perf::thread_cpu_ms());
		let span = tracing::trace_span!("input").entered();
		let handled = self.handle(host, event, time);
		drop(span);
		self.input_ms += start.elapsed().as_secs_f64() * 1000.0;
		self.input_cpu += perf::thread_cpu_ms() - cpu;
		handled
	}

	/// An event or wake can retire another image long after the window
	/// left the screen. No frame need follow to hand it back.
	fn trim_after_turn(&mut self, host: &mut Host, pending: bool) {
		#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
		let pending = pending || self.doc.ui().has_removed_images();
		if pending {
			self.trim_unseen(host);
		}
	}

	/// Lets go of memory while the window is out of sight, where the frame
	/// that would do it may only run once it is back in view. Never waits for
	/// the renderer's courier thread, which the GPU or the window server can
	/// hold for long: while it still has a frame, its end wakes the window to
	/// do it ([`PlatformApp::wake`], which needs no frame).
	fn trim_unseen(&mut self, host: &mut Host) {
		self.trim_waits = false;
		// Android also runs none without a surface or with empty content.
		#[cfg(target_os = "android")]
		let frames = host.drawable();
		#[cfg(not(target_os = "android"))]
		let frames = on_screen(host);
		if frames || self.device_lost() {
			self.left_screen = false;
			return;
		}
		#[cfg(native)]
		{
			let proxy = host.proxy();
			self.trim_waits = self.renderer.when_landed(move || proxy.wake());
			if self.trim_waits {
				return;
			}
		}
		#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
		self.doc.ui().release_removed_images(&mut self.renderer);
		if std::mem::take(&mut self.left_screen) {
			self.renderer.release_spares(&self.gpu);
		}
		trim(&mut self.renderer, &self.gpu, self.surface.as_ref(), &mut self.short_of_memory, host);
		#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
		{
			let proxy = host.proxy();
			self.trim_waits = self.renderer.when_gpu_idle(move || proxy.wake());
		}
	}

	/// Dispatches one platform event (see [`PlatformApp::event`]) that
	/// happened at host time `time`, when known.
	fn handle(&mut self, host: &mut Host, event: Event, time: Option<f64>) -> bool {
		self.frame_state.invalidate();
		if matches!(
			event,
			Event::PointerMove { .. }
				| Event::PointerDown { .. }
				| Event::PointerUp { .. }
				| Event::PointerCancel { .. }
				| Event::Scroll { .. }
				| Event::Magnify { .. }
				| Event::Rotate { .. }
				| Event::SmartMagnify { .. }
				| Event::Swipe { .. }
				| Event::FingerSwipe { .. }
				| Event::Pressure { .. }
		) {
			self.synthetic_pointer = self.injecting;
		}
		self.catch_up(host);
		if matches!(event, Event::CloseRequested) {
			tracing::info!(window = self.name, "window close requested");
		} else if matches!(event, Event::QuitRequested) {
			tracing::info!(window = self.name, "quit requested");
		}
		// Ahead of the document's system, which takes the event as its own.
		// The event path requests the frame that makes up for it.
		match event {
			Event::Power(PowerEvent::Resume | PowerEvent::DisplayWake) => self.woke = true,
			Event::Power(PowerEvent::LowMemory) => self.short_of_memory = true,
			Event::AppPhase(stencil_platform::AppPhase::Background) => self.left_screen = true,
			_ => {},
		}
		// A forwarded launch: its arguments, then its open requests.
		let event = match event {
			Event::SecondInstance { args, cwd } => {
				let mut handled = false;
				for event in crate::second_instance(args, cwd) {
					handled |= match self.extension_event(host, event) {
						Ok(handled) => handled,
						Err(event) => self.doc.host_event(host, &event),
					};
				}
				return handled;
			},
			event => match self.extension_event(host, event) {
				Ok(handled) => return handled,
				Err(event) => event,
			},
		};
		if matches!(event, Event::Key { down: true, .. }) {
			self.sync_keyboard_layout();
		}
		#[cfg(native)]
		if matches!(event, Event::Key { .. }) && self.key_extensions(host, &event) {
			return true;
		}
		if let Event::WindowFocus(on) = event {
			self.settings.focused = on;
		}
		match event {
			#[cfg(wasm)]
			Event::LanguagesChanged => {
				crate::i18n::read_system_locale();
				self.doc.browser_languages_changed();
				self.sync_locale();
				true
			},
			Event::ReduceMotion(on) => {
				self.settings.reduce_motion = on;
				self.sync_media();
				true
			},
			#[cfg(feature = "reduce-transparency")]
			Event::ReduceTransparency(on) => {
				self.settings.reduce_transparency = on;
				self.sync_media();
				true
			},
			Event::IncreaseContrast(on) => {
				self.settings.increase_contrast = on;
				self.sync_media();
				true
			},
			Event::DifferentiateWithoutColor(on) => {
				self.settings.differentiate_without_color = on;
				self.sync_media();
				true
			},
			Event::Appearance { dark } => {
				self.settings.dark = dark;
				self.sync_media();
				true
			},
			// An extension holds the document's focus where it set it.
			#[cfg(native)]
			Event::WindowFocus(_) if self.emulated.focused.is_some() => true,
			Event::WindowFocus(on) => {
				self.doc.window_focus(on);
				self.input(host, event, time)
			},
			Event::Fullscreen(_) => {
				self.sync_inset(host);
				self.doc.host_event(host, &event)
			},
			#[cfg(target_os = "macos")]
			Event::MemoryPressure => {
				self.short_of_memory = true;
				true
			},
			#[cfg(target_os = "macos")]
			Event::OutOfSight => {
				self.left_screen = true;
				true
			},
			Event::Menu(id) => {
				tracing::debug!(%id, "menu action");
				#[cfg(any(target_os = "macos", windows))]
				if self.extension_menu.is_some() {
					return self.extension_menu_ended(host, Some(menu::Command::Id(id)));
				}
				self.doc.menu_action(&id);
				true
			},
			Event::MenuClosed => {
				#[cfg(any(target_os = "macos", windows))]
				if self.extension_menu_ended(host, None) {
					return true;
				}
				self.menu_closed();
				true
			},
			#[cfg(feature = "tray")]
			Event::TrayClick => {
				self.doc.tray_clicked();
				true
			},
			// The event path requests the frame that sends the tree.
			Event::AccessibilityActive(active) => {
				self.a11y_full = active;
				true
			},
			Event::AccessibilityAction(request) => self.doc.ui().accessibility_action(&request),
			ref other if self.doc.host_event(host, other) => true,
			Event::Command(EditCommand::Paste) => {
				if self.doc.paste(&*host) {
					return true;
				}
				self.frame_state.invalidate();
				crate::clipboard::paste_text(self.doc.ui(), &*host)
			},
			Event::DragEnter { .. } | Event::DragOver { .. } => {
				let handled = self.input(host, event, time);
				let op = self.doc.ui().input().drop_operation();
				host.set_drop_operation(op);
				handled
			},
			Event::DragEnded(op) => self.drag_ended(op),
			Event::FindTextFields { rect } => {
				let fields = convert::text_fields(self.doc.ui(), rect);
				host.set_text_fields(&fields);
				!fields.is_empty()
			},
			Event::TouchTextField { at } => self.doc.ui().host_takes_touch(at),
			Event::FocusTextField { id, at } => convert::text_field_node(self.doc.ui(), id)
				.is_some_and(|node| self.dispatch(InputEvent::FocusField { node, x: at.x, y: at.y })),
			// A key a handler holds for the menu bar comes back as
			// `KeyUnclaimed` if no item takes it.
			#[cfg(target_os = "macos")]
			Event::Key { down: true, .. } => {
				self.doc.ui().set_menus_next(host.menus_next());
				let handled = self.input(host, event, time);
				if self.doc.ui().holds_key() {
					host.hold_key();
				}
				handled
			},
			other => self.input(host, other, time),
		}
	}
}

/// A surface of `gpu` on the window `host` shows: its Wayland surface or X
/// window, unconfigured.
#[cfg(target_os = "linux")]
fn linux_surface(gpu: &Gpu, host: &Host) -> Result<Surface, stencil_ui::gfx::Error> {
	match host.gpu_surface() {
		// SAFETY: the connection lives for the process. The host's gate
		// pins this exact wl_surface through the last driver reference and
		// serializes commits, including on the presentation thread.
		stencil_platform::GpuSurface::Wayland { display, surface, commits } => unsafe {
			Surface::from_wayland(gpu, display, surface, commits)
		},
		// SAFETY: the connection lives for the process and closing the X
		// window drops the app and its GPU surface before destroying it.
		stencil_platform::GpuSurface::Xcb { connection, screen, window } => unsafe {
			Surface::from_xcb(gpu, connection, screen, window)
		},
	}
}

/// A surface of `gpu` on the window `host` shows, configured for the
/// window's size (compositing with alpha when `translucent` and it can):
/// whether the device can present to the window at all, asked before the
/// app's main window is built on it ([`DocWindow::presenting`]). Only the
/// surface's own failures answer: the device's worker builds pipelines
/// meanwhile, whose faults are not the surface's.
///
/// # Errors
/// The device's, when it cannot make the surface or its swapchain.
#[cfg(target_os = "linux")]
pub fn checked_surface(
	gpu: &Gpu,
	host: &Host,
	translucent: bool,
) -> Result<Surface, stencil_ui::gfx::Error> {
	let mut surface = linux_surface(gpu, host)?;
	// As the window will (`attached`), before the swapchain is made.
	if translucent {
		surface.set_opaque(gpu, false);
	}
	let (size, scale) = (host.size(), host.scale());
	let (width, height) = device_px(f64::from(size.w), f64::from(size.h), scale);
	surface.try_configure(gpu, width, height)?;
	Ok(surface)
}

/// `D`'s name without its path (`Tern`, `Pet`): which window a frame span
/// in a profile belongs to.
fn doc_name<D>() -> &'static str {
	let name = std::any::type_name::<D>();
	name.rsplit("::").next().unwrap_or(name)
}

impl<D: Doc> PlatformApp for DocWindow<D> {
	fn attached(&mut self, host: &mut Host) {
		#[cfg(desktop)]
		let _turn = stencil_trace::freeze::turn();
		crate::perf::launch_mark("attached");
		if matches!(self.setup, Setup::Failed(_)) {
			if let Setup::Failed(error) = std::mem::replace(&mut self.setup, Setup::Refused) {
				self.refuse(host, &error);
			}
			return;
		}
		let scope = self.setup_scope();
		#[cfg(any(target_os = "macos", target_os = "ios"))]
		// SAFETY: the host's CAMetalLayer lives until its window closes, which
		// ends this app and drops the surface first.
		let surface = unsafe { Surface::from_metal_layer(&self.gpu, host.metal_layer()) };
		#[cfg(windows)]
		// SAFETY: the host's window outlives this app, which owns the surface.
		let surface = unsafe { Surface::from_hwnd(&self.gpu, host.hwnd()) };
		// The app's main window comes with the surface its launch checked
		// (`crate::boot`).
		#[cfg(target_os = "linux")]
		let surface = match self.surface.take() {
			Some(surface) => Ok(surface),
			None => linux_surface(&self.gpu, host),
		};
		#[cfg(target_os = "android")]
		// SAFETY: the activity's window lives until `surface_destroyed`, which
		// drops the surface first.
		let surface = unsafe { Surface::from_android_window(&self.gpu, host.native_window()) };
		#[cfg(wasm)]
		let surface = Surface::from_canvas(&self.gpu, host.canvas());
		let surface = surface.map(|mut surface| {
			// An opaque swapchain ignores alpha: clearing it transparent
			// would show black, so the background composites over white.
			if self.transparent && !surface.set_opaque(&self.gpu, false) {
				tracing::warn!("no transparent swapchain; the window stays opaque");
				self.translucent = false;
				self.transparent = false;
			}
			surface
		});
		match scope.map_or(Ok(()), ErrorScope::end).and(surface) {
			Ok(surface) => self.surface = Some(surface),
			Err(error) => {
				self.refuse(host, &error);
				return;
			},
		}
		self.told = Some(Told::new(host.proxy()));
		self.start = host.now();
		self.settings = SystemMedia {
			dark: host.dark_appearance(),
			reduce_motion: host.reduce_motion(),
			#[cfg(feature = "reduce-transparency")]
			reduce_transparency: host.reduce_transparency(),
			increase_contrast: host.increase_contrast(),
			differentiate_without_color: host.differentiate_without_color(),
			focused: self.doc.ui().window_focused(),
		};
		let ui: &mut stencil_ui::Document = self.doc.ui();
		ui.sync_locale();
		let caps = stencil_ui::HostCaps {
			// Wayland ends touchpad scrolls at `axis_stop` without momentum,
			// and UIKit an iPad trackpad's when the fingers lift: the document
			// coasts them on.
			kinetic_wheel:     cfg!(any(target_os = "linux", target_os = "ios")),
			// Apple Pencil and Android styluses draw right on the screen: they
			// scroll and tap as fingers do.
			direct_pens:       cfg!(not(hosts)),
			// UIKit and Android's floating toolbar show the edit menu a long
			// press on text offers Copy in.
			edit_menus:        cfg!(not(hosts)),
			// iOS asks the user about a read of what another app copied,
			// unless its own Paste was chosen.
			guarded_clipboard: cfg!(target_os = "ios"),
			// UITextInteraction draws and drives the focused field's caret,
			// selection, handles and loupe.
			text_interaction:  cfg!(target_os = "ios"),
			// Windows apps and browsers scroll toward the pointer after a
			// middle click.
			middle_scroll:     cfg!(target_os = "windows"),
			keyboard_layout:   keyboard_layout(),
			// Touch selections elsewhere get the document's handles, in the
			// platform's look.
			selection_handles: if cfg!(target_os = "ios") {
				stencil_ui::SelectionHandles::Lollipop
			} else if cfg!(target_os = "android") {
				stencil_ui::SelectionHandles::Teardrop
			} else {
				stencil_ui::SelectionHandles::None
			},
		};
		ui.set_host_config(stencil_ui::HostConfig { caps, ..*ui.host_config() });
		self.sync_inset(host);
		if let Some(gpu) = self.doc.gpu() {
			gpu.opened(&self.gpu.info);
			if !self.translucent {
				gpu.surface_opaque();
			}
		}
		#[cfg(native)]
		{
			let proxy = host.proxy();
			let ready = proxy.clone();
			self.renderer.on_pipeline_ready(move || ready.wake());
			let wake = Wake::new(move || proxy.wake());
			// Headless sessions leave this off: their shots wait for the fonts.
			#[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
			self.doc.ui().fonts.defer_fallback(wake.clone());
			self.set_waker(wake);
			self.channel_attach(host);
		}
		#[cfg(wasm)]
		{
			let wake = page_wake(host.proxy());
			self.doc.ui().set_work_wake(wake.clone());
			self.doc.waker(wake);
		}
		self.sync_media();
		self.extensions.attached(host, Lent::new(&mut *self.doc));
		self.doc.attached(host);
		// The control sources the document added as it attached.
		#[cfg(native)]
		self.channel_adopt();
		for open in std::mem::take(&mut self.opens) {
			if let Err(open) = self.extension_event(host, open) {
				self.doc.host_event(host, &open);
			}
		}
		#[cfg(native)]
		self.pump(host);
		self.deliver_queued(host);
		crate::perf::launch_mark("hooks");
		host.request_frame();
	}

	#[cfg(target_os = "android")]
	fn surface_destroyed(&mut self, _host: &mut Host) {
		self.surface = None;
	}

	#[cfg(target_os = "android")]
	fn surface_created(&mut self, host: &mut Host) {
		if matches!(self.setup, Setup::Refused) {
			return;
		}
		// SAFETY: as in `attached`.
		match unsafe { Surface::from_android_window(&self.gpu, host.native_window()) } {
			Ok(surface) => {
				self.surface = Some(surface);
				self.stale = true;
			},
			Err(err) => tracing::error!(%err, "cannot create the window surface again"),
		}
	}

	fn resized(&mut self, host: &mut Host, size: Size, scale: f64) {
		#[cfg(desktop)]
		let _turn = stencil_trace::freeze::turn();
		if matches!(self.setup, Setup::Refused) {
			return;
		}
		crate::tap::send(self.tap, || crate::tap::Tapped::Resized { w: size.w, h: size.h, scale });
		#[cfg(target_os = "macos")]
		let backing = self.surface.is_some() && host.take_backing_change();
		// AppKit reports the size again as a window comes up: what is drawn
		// for it stays good.
		#[cfg(target_os = "macos")]
		if !backing && self.drawn_for().fits(size, scale) {
			self.sync_inset(host);
			return;
		}
		self.stale = true;
		// Drawn for the old size: the next frame draws for the new one.
		self.held = None;
		self.prepared = None;
		self.frame_state.invalidate();
		self.doc.ui().set_viewport(size.w, size.h, scale as f32);
		let scope = self.setup_scope();
		if let Some(surface) = &mut self.surface {
			#[cfg(target_os = "macos")]
			if backing {
				self.sync_backing = true;
				surface.reset_backing();
			}
			#[cfg(not(target_os = "android"))]
			{
				// The surface runs on under the right safe-area inset; the
				// viewport stops before it, so only what overflows the
				// window's right edge shows there.
				#[cfg(target_os = "ios")]
				let wide = f64::from(size.w) + host.overscan();
				#[cfg(not(target_os = "ios"))]
				let wide = f64::from(size.w);
				let (width, height) = device_px(wide, f64::from(size.h), scale);
				// On Linux the same size would only make the swapchain anew:
				// the window's state changed, or its launch configured it
				// ([`checked_surface`]).
				if !cfg!(target_os = "linux") || surface.size() != (width, height) {
					surface.configure(&self.gpu, width, height);
				}
			}
			#[cfg(target_os = "android")]
			{
				let [width, height] = host.surface_size();
				surface.set_content_rect(host.content_rect());
				if surface.size() != (width, height) {
					surface.configure(&self.gpu, width, height);
				}
			}
		}
		if !self.setup_ok(host, scope) {
			return;
		}
		#[cfg(target_os = "linux")]
		self.sync_corners(host);
		self.sync_inset(host);
	}

	fn frame(&mut self, host: &mut Host, time: FrameTime) {
		#[cfg(desktop)]
		let _turn = stencil_trace::freeze::turn();
		if matches!(self.setup, Setup::Refused) {
			return;
		}
		#[cfg(target_os = "macos")]
		if let Some(surface) = &self.surface {
			surface.observe_presentation(time.target - 1.0 / host.refresh_hz());
			self.perf.observe_display(
				host.refresh_hz(),
				|| Some(surface.display_monitor()),
				self.channel.is_some(),
			);
		}
		#[cfg(target_os = "ios")]
		self.perf.observe_display(
			host.refresh_hz(),
			|| host.display_monitor(),
			self.channel.is_some(),
		);
		#[cfg(target_os = "android")]
		self.perf.set_refresh_ms(1000.0 / host.refresh_hz());
		#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
		self.perf.set_refresh_ms((time.target - time.now) * 1000.0);
		self.sync_locale();
		let visible = on_screen(host);
		// Do not queue more work behind the GPU's backlog, which drawing would
		// end up waiting for. A full drawable pool alone does not imply the GPU
		// is behind: the display can be a refresh deeper even after all the GPU
		// work has finished.
		let behind = visible && self.renderer.gpu_behind(&self.gpu);
		if let Some(held) = self.held.take()
			&& visible
			&& !behind
			&& same_refresh(time, held.target)
			&& !self.frame_state.invalidated
			&& self.doc.ui().generation() == held.generation
			&& !self.doc.ui().needs_flush()
			// A resize may have drawn between the return and this callback.
			&& drawable_ready(host, self.surface.as_ref())
		{
			self.present_held(host, held);
			return;
		}
		let _frame = tracing::trace_span!("frame", doc = doc_name::<D>()).entered();
		self.flush_move(host);
		self.scrolls.frame(time.now, time.target);
		self.send_scrolls(host);
		self.turn(host);
		// Unpaced, a frame that cannot draw now (the GPU still runs the frame
		// before the last, or no drawable is free) holds its tick: the app
		// would advance a frame nobody sees. Input above went in, and the
		// render stays pending, not counted against the cap. It looks again
		// after `UNPACED_RETRY_SECS` (a surface the window server lets go
		// wakes nothing), and a frame that comes [`UNPACED_HOLD_SECS`] or
		// more after the hold began ticks anyway.
		#[cfg(any(target_os = "macos", target_os = "linux"))]
		if !self.paced && visible && !self.loss_reported && !self.gpu.lost() {
			let ready =
				!behind && drawable_ready(host, self.surface.as_ref()) && !self.renderer.submitting();
			if unpaced_hold(&mut self.unpaced_hold, time.now, ready) {
				self.perf.deferred();
				host.frame_held();
				host.request_frame_after(UNPACED_RETRY_SECS);
				return;
			}
		}
		let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0;
		let cpu = perf::thread_cpu_ms() - std::mem::take(&mut self.input_cpu);
		let mut sample =
			perf::Sample { input: std::mem::take(&mut self.input_ms), ..perf::Sample::default() };
		let start = Instant::now();
		self.now = ((time.target - self.start) * 1000.0).max(self.now);
		// The tick reads the frame's document time (and asks for its wake-ups
		// from there).
		let now = self.doc_now();
		// Out of sight, animations ask for no frames (the app's timers still
		// do) and nothing paints: the surface would refuse the frame; the
		// first one back in view paints afresh.
		self.doc.ui().set_occluded(!visible);
		// Endless animations sample on the document's pace: 60 Hz motion and
		// 30 Hz repaints, half that while the machine saves power, every frame
		// while the timeline stands still (`motion-at` shows its exact time).
		let saving = self.battery.unwrap_or_else(|| {
			const POWER_POLL: Duration = Duration::from_secs(2);
			match self.battery_polled {
				Some((at, value)) if start.saturating_duration_since(at) < POWER_POLL => value,
				_ => {
					let value = stencil_platform::saving_power();
					self.battery_polled = Some((start, value));
					value
				},
			}
		});
		#[cfg(native)]
		let frozen = self.timeline.frozen();
		#[cfg(wasm)]
		let frozen = false;
		let pace = stencil_ui::anim::Pace::of(saving, frozen);
		let interacting = self.now - self.input_at < INPUT_HOLD_MS;
		let options = crate::render_options(&mut *self.doc);
		if self.frame_limit != options.max_fps {
			self.frame_limit = options.max_fps;
			host.set_frame_limit(options.max_fps.map(f64::from));
		}
		// Unpaced, the host runs the next wanted frame as soon as this one
		// returns, not at the next refresh.
		#[cfg(any(target_os = "macos", target_os = "linux"))]
		if self.paced_asked != options.paced {
			self.paced_asked = options.paced;
			self.paced = host.set_paced(options.paced);
		}
		let ui = self.doc.ui();
		let policy = ui.frame_policy();
		let max_hz = options.max_fps.and_then(grid_cap);
		let updated = FramePolicy { pace, interacting, max_hz, ..policy };
		if policy != updated {
			ui.set_frame_policy(updated);
		}
		// The server lost what the window showed (X11 expose, shown again):
		// the last frame draws again even when nothing changed.
		#[cfg(target_os = "linux")]
		if host.take_exposed() {
			self.stale = true;
		}
		let span = tracing::trace_span!("tick").entered();
		let tick = self.frame_state.begin(&mut *self.doc, self.now, now);
		let ticking = tick.ticking;
		drop(span);
		sample.tick = ms(start);
		let start = Instant::now();
		let span = tracing::trace_span!("update").entered();
		let mut work = self.frame_state.finish_document(&mut *self.doc, tick);
		if work.updated || work.check {
			self.doc.document_frame_done();
		}
		let extension_updated = self.extensions.updated(self.doc.ui());
		if extension_updated {
			self.frame_state.invalidate();
		}
		let more = extension_updated || work.more;
		// What the extensions serve (the devtools agent's requests and
		// overlay) applies before this frame paints.
		#[cfg(native)]
		let served = self.serve_extensions(host);
		#[cfg(wasm)]
		let served = false;
		let more = if served {
			// The update applies it now; its resulting app work runs next.
			host.request_frame();
			self.frame_state.invalidate();
			let changed = crate::update_document(&mut *self.doc, now);
			self.doc.document_frame_done();
			self.extensions.updated(self.doc.ui()) || changed || more
		} else {
			more
		};
		drop(span);
		sample.update = ms(start);
		let clear = clear_color(self.doc.background(), self.transparent);
		#[cfg(target_os = "linux")]
		let clear = self.round_corners(host, clear);
		// Around the view (status bar, home indicator) shows the page's
		// color; on macOS, behind it while the window is opaque.
		#[cfg(any(not(hosts), target_os = "macos"))]
		host.set_background(clear);
		let was_reported = self.loss_reported;
		let lost = self.device_lost();
		let scope = self.setup_scope();
		// Check *after* input and document update: a presented handler
		// racing this tick often already ran. When still full, last shown
		// time alone cannot distinguish a delayed handler from a vsync with
		// no new drawable. Wait for the actual return rather than submitting
		// passes on that guess. Only a return before this target can finish
		// this update; afterward the next tick paints its own content.
		// A side render or unshown frame the renderer's courier still submits
		// defers the frame too: painting would wait for it here
		// (`Renderer::submitting`).
		let full = visible
			&& !lost
			&& self.surface.is_some()
			&& (!drawable_ready(host, self.surface.as_ref()) || self.renderer.submitting());
		let waiting = (full && DRAWABLE_RETURNS).then(|| self.doc.ui().generation());
		#[cfg(target_os = "macos")]
		if visible && !host.opening() {
			self.seen = true;
		}
		let scene = if !visible {
			// No draw advances the grid here. Without a fresh anchor every
			// subsequent wake or app tick is overdue, even on a fast display
			// or an unpaced host. Reveal requests its own immediate frame.
			self.paced_at = Some(now);
			// A window coming up counts as out of sight for a moment: the
			// frame drawn ahead of it stays good unless the document changed.
			#[cfg(target_os = "macos")]
			let outdated = hidden_outdates(self.seen, self.doc.ui().needs_paint());
			#[cfg(not(target_os = "macos"))]
			let outdated = true;
			self.stale |= outdated;
			self.trim_unseen(host);
			None
		} else if lost {
			None
		} else if full {
			self.perf.deferred();
			#[cfg(target_os = "macos")]
			host.request_frame();
			#[cfg(target_os = "ios")]
			host.request_frame_when_presentable(time.target);
			// Neither a GL swap nor a D3D fence completing wakes the host.
			#[cfg(not(any(target_os = "macos", target_os = "ios")))]
			host.request_frame_after(LATE_RETRY_SECS);
			None
		} else if behind && (self.prepared.is_some() || self.stale || self.doc.ui().needs_paint()) {
			self.perf.deferred();
			#[cfg(any(target_os = "macos", target_os = "ios"))]
			host.request_frame();
			// A GPU catching up wakes nothing.
			#[cfg(not(any(target_os = "macos", target_os = "ios")))]
			host.request_frame_after(LATE_RETRY_SECS);
			None
		} else {
			self.draw_updated(host, now, options, clear, &mut sample)
		};
		let drawn = scene.is_some_and(|pass| pass.drawn);
		// Exports (`Document::picture_for`) answer whether or not this frame
		// painted: offscreen while hidden, and `None` while the GPU is lost.
		#[cfg(native)]
		self.doc.ui().render_pictures(&self.gpu, &mut self.renderer);
		// Hit-test the final frame, not a provisional tree between fit and
		// display-list preparation. This also runs when no scene was needed:
		// cursor-only changes and scroll holds don't require painting.
		let start = Instant::now();
		self.frame_state.finish_hover(&mut *self.doc, &mut work);
		sample.update += ms(start);
		sample.flushed(self.doc.ui().take_flush_times());
		let more = more || work.more;
		if !self.setup_ok(host, scope) {
			return;
		}
		// A queue write can lose the device during draw, or Present itself
		// can fail. Push the policy's native dialog even on a motion-only
		// frame: another app update need not follow.
		#[cfg(windows)]
		if !lost && self.gpu.device.d3d11_stopped() {
			self.device_lost();
		}
		let mut sync =
			work.sync || extension_updated || served || (self.loss_reported && !was_reported);
		// Command buffers that hung since the last frame (the GPU was
		// reset): the app may move off the device.
		if drawn {
			let hangs = self.gpu.hangs();
			if hangs > self.hangs {
				sync = true;
				self.hangs = hangs;
				if let Some(gpu) = self.doc.gpu() {
					gpu.hung(&self.gpu.info, hangs);
				}
			}
		}
		sample.thread = perf::thread_cpu_ms() - cpu;
		sample.why = perf::Why::of(self.doc.ui(), ticking, more || ticking);
		if sync {
			self.sync(host);
		} else {
			let ui = self.doc.ui();
			// The app has nothing to push, but an animated box can still
			// move the IME's geometry or a native input region.
			let cursor = !self.synthetic_pointer;
			if work.updated
				&& (ui.focused().is_some() || cursor && self.synced.cursor != Some(ui.input().cursor()))
			{
				self.synced.push(host, ui, cursor);
			}
			if work.updated && ui.input_region().is_some() {
				self.synced.push_input_region(host, ui);
			}
			if work.check {
				let generation = ui.generation();
				let flushes = ui.flush_times().flushes;
				self.sync(host);
				crate::assert_frame_clean(self.doc.ui(), generation, flushes, "host sync");
			}
		}
		let a11y = sync
			|| work.accessibility(self.a11y_full, self.a11y_due.is_some_and(|due| due <= self.now));
		if (a11y || work.check) && host.accessibility_active() {
			let full = std::mem::take(&mut self.a11y_full);
			let title = Some(self.title.as_str());
			let ui = self.doc.ui();
			// Changes away from the focus coalesce: the platform pays per
			// updated node, and streaming content changes every frame. So do
			// those at the focus nobody acted for (a field following streamed
			// output, hover styles in a focused list): they are no echo.
			let pending = if full {
				a11y::Pending::Urgent
			} else {
				ui.accessibility_pending(title)
			};
			if !a11y && self.a11y_due.is_none() {
				assert!(matches!(pending, a11y::Pending::None), "skipped accessibility had changes");
			}
			self.a11y_due = None;
			let send = full
				|| match pending {
					a11y::Pending::None => false,
					a11y::Pending::Urgent if self.a11y_acted || !ui.accessibility_echo() => {
						self.a11y_acted = false;
						true
					},
					a11y::Pending::Urgent | a11y::Pending::Deferrable => {
						let due = if interacting && matches!(pending, a11y::Pending::Deferrable) {
							(self.a11y_sent + a11y::INTERACTING_DEFER_MS)
								.min((self.input_at + INPUT_HOLD_MS).max(self.a11y_sent + a11y::DEFER_MS))
						} else {
							self.a11y_sent + a11y::DEFER_MS
						};
						let wait = due - self.now;
						if wait > 0.0 {
							self.a11y_due = Some(due);
							host.request_frame_after(wait / 1000.0);
						}
						wait <= 0.0
					},
				};
			if send {
				self.send_accessibility(host, full);
			}
		} else if !host.accessibility_active() {
			self.a11y_due = None;
		} else if let Some(due) = self.a11y_due.filter(|due| *due > self.now) {
			host.request_frame_after((due - self.now) / 1000.0);
		}
		let more = self.after_scene(scene) || more;
		// Animations and scrolls want the next refresh, and so does the app's
		// tick unless it is paced ([`Self::paced`]), which holds back timers
		// come due too. Out of sight, only the tick keeps frames coming.
		let paced = self.paced(self.now);
		let next = (more && visible) || self.scrolls.pending() || (ticking && paced.is_none());
		// Hidden ticks pace app work, not independent timer deadlines.
		let paced = paced.filter(|_| visible || ticking);
		let more = more || ticking;
		// Only paced work (or nothing) pending and no input for a while: the
		// display may refresh at the motion rate (ProMotion on macOS/iOS,
		// LTPO/VRR surface vote on Android). When the first static frame lands
		// before `INPUT_HOLD_MS` has elapsed, schedule a one-shot wake at the
		// quiet deadline so a static screen steps down without another event.
		#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
		{
			let policy = self.doc.ui().frame_policy();
			let (hz, wake_in) =
				display_cap_plan(self.now, self.input_at, next, visible, policy.hz(AnimClass::Motion));
			self.cap_display(host, hz);
			if let Some(wait_s) = wake_in {
				host.request_frame_after(wait_s);
			}
		}
		if let Some(generation) = waiting {
			self.held = Some(Held {
				sample,
				at: time.now,
				target: time.target,
				more,
				next,
				ticking,
				generation,
				options,
				clear,
				now,
			});
		} else if drawn {
			self.record(sample, time.now, more);
		} else {
			self.perf.idle(more, Some(time.now));
		}
		#[cfg(native)]
		self.pump(host);
		self.request_next(host, next, ticking, paced);
		self.deliver_queued(host);
	}

	fn event(&mut self, host: &mut Host, event: Event) -> bool {
		#[cfg(desktop)]
		let _turn = stencil_trace::freeze::turn();
		if matches!(self.setup, Setup::Refused) {
			return false;
		}
		// A client reading the tree is no input: nothing else runs for it.
		if let Event::AccessibilityRead { full, focused_only } = event {
			self.read_accessibility(host, full, focused_only);
			return true;
		}
		let injected = self.injecting;
		crate::tap::send(self.tap, || crate::tap::Tapped::Event { event: event.clone(), injected });
		self.turn(host);
		self.perf.event();
		if interactive(&event) {
			self.input_at = (host.now() - self.start) * 1000.0;
			#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android"))]
			self.cap_display(host, None);
		}
		self.a11y_acted |= echoed(&event);
		// Host hover moves wait for the next frame (the latest one wins).
		// Moves with a button down apply at once: a drag out of the window
		// begins from the event being dispatched (macOS). Injected ones too,
		// as the control channel's next command expects.
		if matches!(event, Event::PointerMove { pressed: false, .. }) && !self.injecting {
			self.pending_move = Some((event, host.event_time()));
			host.request_frame();
			return true;
		}
		self.flush_move(host);
		// Host precise scrolls go out with the frames that show them; browsers
		// already pace wheel events and scroll the page by what the app leaves.
		if !cfg!(wasm)
			&& !self.injecting
			&& let Some(report) = host.event_time().and_then(|time| Report::of(&event, time))
		{
			self.scrolls.push(report, host.now());
			host.request_frame();
			return true;
		}
		// Nothing overtakes them.
		self.scrolls.flush();
		self.send_scrolls(host);
		let handled = self.timed(host, event, host.event_time());
		self.sync(host);
		self.deliver_queued(host);
		if !cfg!(target_os = "ios") || on_screen(host) {
			host.request_frame();
		} else {
			self.stale = true;
		}
		self.trim_after_turn(host, self.left_screen || self.short_of_memory);
		handled
	}

	fn wake(&mut self, host: &mut Host) {
		#[cfg(desktop)]
		let _turn = stencil_trace::freeze::turn();
		if matches!(self.setup, Setup::Refused) {
			return;
		}
		let _wake = tracing::trace_span!("wake").entered();
		self.frame_state.invalidate();
		self.turn(host);
		self.perf.woke();
		self.catch_up(host);
		self.tell_refused();
		// Wakes run while frames may not (macOS stops them out of sight): the
		// document learns whether it shows before it handles what woke it.
		self.doc.ui().set_occluded(!on_screen(host));
		self.doc.refresh();
		// Worker results land now, frames or not: the frame path drains the
		// same way first thing in `run_callbacks`.
		self.doc.ui().drain_work();
		#[cfg(native)]
		self.serve_extensions(host);
		#[cfg(native)]
		self.channel_woke();
		#[cfg(native)]
		self.pump(host);
		// The courier may have lost the device after the last frame. A
		// minimized window still gets wakes, but no display ticks.
		#[cfg(windows)]
		if !self.loss_reported && self.gpu.device.d3d11_stopped() {
			self.device_lost();
		}
		self.sync(host);
		#[cfg(native)]
		if self.renderer.pipelines_landed() {
			self.stale = true;
		}
		let now = ((host.now() - self.start) * 1000.0).max(self.now);
		let wait = self.paced(now).unwrap_or(0.0);
		self.deliver_queued(host);
		self.trim_after_turn(host, self.trim_waits);
		if !cfg!(target_os = "ios") || on_screen(host) {
			Self::request_paced(host, wait);
		} else {
			self.stale = true;
		}
	}
}

/// Decides the display refresh cap and optional one-shot wake delay (in
/// seconds) at app time `now` (ms) after input at `input_at` (ms).
///
/// While `now - input_at < INPUT_HOLD_MS`, returns `(None, Some(remaining_s))`
/// when a visible frame finishes with no further work (`!next`) and a target
/// `motion_hz` exists, so the display steps down as soon as the hold elapses
/// even without another event.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "android", test))]
fn display_cap_plan(
	now: f64,
	input_at: f64,
	next: bool,
	visible: bool,
	motion_hz: Option<f64>,
) -> (Option<f64>, Option<f64>) {
	let Some(target_hz) = motion_hz else {
		return (None, None);
	};
	if next {
		return (None, None);
	}
	let elapsed = now - input_at;
	if elapsed >= INPUT_HOLD_MS {
		(Some(target_hz), None)
	} else if visible {
		(None, Some(((INPUT_HOLD_MS - elapsed) / 1000.0).max(0.0)))
	} else {
		(None, None)
	}
}

/// The device pixels of a surface of `width` × `height` logical px.
#[cfg(any(not(target_os = "android"), test))]
fn device_px(width: f64, height: f64, scale: f64) -> (u32, u32) {
	let px = |v: f64| (v * scale).round() as u32;
	(px(width), px(height))
}

/// What a window's document and surface were last sized for.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy)]
struct DrawnFor {
	/// In logical px.
	viewport: (f32, f32),
	scale:    f32,
	/// In device px; `None` without a surface.
	surface:  Option<(u32, u32)>,
}

#[cfg(any(target_os = "macos", test))]
impl DrawnFor {
	/// Whether a frame drawn for this is right at `size` and `scale` too.
	fn fits(self, size: Size, scale: f64) -> bool {
		self.viewport == (size.w, size.h)
			&& self.scale == scale as f32
			&& self.surface == Some(device_px(f64::from(size.w), f64::from(size.h), scale))
	}
}

/// Whether a window out of sight must draw again before it shows. A window
/// not `seen` on screen yet is coming up with the frame drawn ahead of it,
/// which stays good unless the document `needs_paint`.
#[cfg(any(target_os = "macos", test))]
const fn hidden_outdates(seen: bool, needs_paint: bool) -> bool {
	seen || needs_paint
}

#[cfg(all(test, windows, feature = "system"))]
mod loss_tests {
	use std::cell::Cell;

	use stencil_gfx::GpuInfo;

	use super::*;
	use crate::{GpuPolicy, Service, system};

	#[derive(Default)]
	struct Probe {
		ui:      Document,
		system:  system::System,
		asked:   Rc<Cell<bool>>,
		reports: Vec<Option<String>>,
		ticks:   usize,
	}

	impl Doc for Probe {
		const SERVICES: &'static [Service] = &[system::service::<Self>()];

		fn ui(&mut self) -> &mut Document {
			&mut self.ui
		}

		fn tick(&mut self, _: f64) -> bool {
			self.ticks += 1;
			false
		}

		fn gpu(&mut self) -> Option<&mut dyn GpuPolicy> {
			Some(self)
		}
	}

	impl system::HasSystem for Probe {
		fn system(&mut self) -> &mut system::System {
			&mut self.system
		}
	}

	impl GpuPolicy for Probe {
		fn lost(&mut self, _: &GpuInfo, reason: Option<&str>) {
			self.reports.push(reason.map(str::to_owned));
			if !self.asked.replace(true) {
				self.system.message_box_then(
					system::MessageBox { detail: reason.map(str::to_owned), ..Default::default() },
					|_: &mut Self, _| {},
				);
			}
		}
	}

	impl Probe {
		/// Unlike the document queue, this counts only requests for which
		/// `Host::message_box` already returned a native dialog ID.
		fn native_dialogs(&self) -> usize {
			self
				.system
				.dialogs()
				.filter(|&id| self.system.dialog_pending(id))
				.count()
		}
	}

	fn window(gpu: &Rc<Gpu>, asked: &Rc<Cell<bool>>) -> DocWindow<Probe> {
		DocWindow::new(
			Rc::clone(gpu),
			Box::new(Probe { asked: Rc::clone(asked), ..Probe::default() }),
			Extensions::default().with(system::Integration::default()),
			&WindowOptions::default(),
		)
	}

	#[test]
	fn final_present_wakes_a_survivor_for_one_native_dialog_without_another_frame() {
		let gpu = Rc::new(Gpu::d3d11_for_test());
		let asked = Rc::new(Cell::new(false));
		let mut pending = window(&gpu, &asked);
		let mut survivor = window(&gpu, &asked);
		survivor.setup = Setup::Done;
		let mut secondary = Host::for_test();
		let mut primary = Host::for_test();
		let (first, pending_wake) = flume::bounded(1);
		let (second, survivor_wake) = flume::bounded(1);
		pending.set_waker(Wake::new(move || first.try_send(()).unwrap()));
		survivor.set_waker(Wake::new(move || second.try_send(()).unwrap()));
		let scope = pending.setup_scope();
		gpu.device.fail_d3d11_present();
		pending_wake.try_recv().unwrap();
		assert!(!pending.setup_ok(&mut secondary, scope));
		pending.wake(&mut secondary);
		survivor_wake.try_recv().unwrap();
		survivor.wake(&mut primary);
		assert_eq!((pending.doc.native_dialogs(), survivor.doc.native_dialogs()), (0, 1));
		assert!(pending.doc.reports.is_empty());
		assert_eq!(survivor.doc.reports, [gpu.lost_reason()]);
	}

	#[test]
	fn a_stopped_device_waits_for_its_reason_before_reporting() {
		let gpu = Rc::new(Gpu::d3d11_for_test());
		let mut window = window(&gpu, &Rc::default());
		window.setup = Setup::Done;
		let mut host = Host::for_test();
		let reason = "0x887A0005";
		window.frame_state.check = false;
		gpu.device.lose_d3d11_during(
			|| {
				assert!(window.device_lost());
				window.wake(&mut host);
				window.frame(&mut host, FrameTime { now: 0.0, target: 0.016 });
				assert_eq!(window.doc.native_dialogs(), 0);
			},
			reason,
		);
		// A motion-only frame beats the loss wake. Its app tier would
		// normally skip host sync: this report must reach the host anyway.
		let ticks = window.doc.ticks;
		window.frame(&mut host, FrameTime { now: 0.016, target: 0.032 });
		assert_eq!(window.doc.ticks, ticks);
		assert_eq!(window.doc.native_dialogs(), 1);
		window.wake(&mut host);
		assert_eq!(window.doc.reports, [Some(reason.to_owned())]);
		assert_eq!(window.doc.native_dialogs(), 1);
	}

	#[test]
	fn a_loss_before_the_first_present_still_offers_a_restart() {
		let gpu = Rc::new(Gpu::d3d11_for_test());
		let mut window = window(&gpu, &Rc::default());
		gpu.device.fail_d3d11_present();
		let mut host = Host::for_test();
		window.frame(&mut host, FrameTime { now: 0.0, target: 0.016 });
		assert!(window.device_lost());
		assert_eq!(window.doc.reports.len(), 1);
		assert_eq!(window.doc.native_dialogs(), 1);
	}
}

#[cfg(test)]
mod pacing_tests {
	use super::*;

	#[test]
	fn a_window_coming_up_keeps_its_first_frame_while_it_is_right() {
		assert!(!hidden_outdates(false, false), "drawn ahead, unchanged: kept");
		assert!(hidden_outdates(false, true), "the document changed");
		assert!(hidden_outdates(true, false), "out of sight after it showed");
	}

	#[test]
	fn a_frame_fits_only_the_size_and_scale_it_was_drawn_for() {
		let size = Size { w: 1280.5, h: 800.0 };
		let drawn =
			DrawnFor { viewport: (1280.5, 800.0), scale: 2.0, surface: Some((2561, 1600)) };
		assert!(drawn.fits(size, 2.0));
		assert!(!drawn.fits(size, 1.0), "another scale");
		assert!(!drawn.fits(Size { w: 1281.0, h: 800.0 }, 2.0), "another size");
		assert!(!DrawnFor { surface: Some((1281, 800)), ..drawn }.fits(size, 2.0), "a stale surface");
		assert!(!DrawnFor { surface: None, ..drawn }.fits(size, 2.0), "no surface");
	}

	#[test]
	fn unpaced_frames_hold_their_tick_at_most_a_60_hz_frame() {
		let mut since = None;
		assert!(!unpaced_hold(&mut since, 1.0, true), "ready: draws");
		assert!(unpaced_hold(&mut since, 1.0, false), "no drawable: holds");
		assert!(unpaced_hold(&mut since, 1.01, false), "still within the hold");
		assert!(!unpaced_hold(&mut since, 1.02, false), "held long enough: ticks");
		assert!(unpaced_hold(&mut since, 1.03, false), "the next hold counts from that tick");
		assert!(!unpaced_hold(&mut since, 1.031, true), "ready again: draws");
		assert_eq!(since, None);
		assert!(unpaced_hold(&mut since, 2.0, false), "a new hold starts afresh");
	}

	#[test]
	fn only_the_original_refresh_can_finish_a_waiting_update() {
		let target = 20.0;
		assert!(same_refresh(FrameTime { now: 19.995, target }, target));
		assert!(!same_refresh(FrameTime { now: target, target }, target));
		// A new target can arrive early, e.g. after changing displays.
		assert!(!same_refresh(FrameTime { now: 19.999, target: 20.006 }, target));
	}

	#[test]
	fn display_cap_schedules_one_shot_wake_at_quiet_deadline_on_static_frame() {
		// Static visible frame before INPUT_HOLD_MS: keep full refresh now and
		// arm a one-shot wake for the remaining hold duration.
		let (hz, wake) = display_cap_plan(300.0, 100.0, false, true, Some(30.0));
		assert_eq!(hz, None);
		assert_eq!(wake, Some((INPUT_HOLD_MS - 200.0) / 1000.0));

		// Once INPUT_HOLD_MS elapses on a static frame, step down immediately
		// with no further wake scheduled.
		let (hz, wake) = display_cap_plan(100.0 + INPUT_HOLD_MS, 100.0, false, true, Some(30.0));
		assert_eq!(hz, Some(30.0));
		assert_eq!(wake, None);

		// When another frame is already requested (`next == true`), when
		// hidden (`visible == false`), or when the policy imposes no cap, no
		// extra quiet timer is scheduled.
		assert_eq!(display_cap_plan(300.0, 100.0, true, true, Some(30.0)), (None, None));
		assert_eq!(display_cap_plan(300.0, 100.0, false, false, Some(30.0)), (None, None));
		assert_eq!(display_cap_plan(300.0, 100.0, false, true, None), (None, None));
	}
}

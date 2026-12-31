//! `NativeActivity` host: the activity's one window.
//!
//! Its `ANativeWindow` is the GPU surface, and the activity's looper the event
//! loop (`android-activity`). The app's `android_main` hands the activity over
//! ([`init`]) before [`run`](crate::run).
//!
//! The system destroys the window whenever the app leaves the screen and
//! creates a new one when it returns: the app hears
//! [`App::surface_destroyed`](crate::App::surface_destroyed) and
//! [`App::surface_created`](crate::App::surface_created) around it, and no
//! frame is drawn meanwhile. Frames run while the activity is visible
//! (started), focused or not: a paused activity beside another in split
//! screen, under a permission dialog or in picture-in-picture still
//! animates. `NativeActivity`'s surface includes the system
//! bars; its content rectangle defines the visible view inside that surface
//! and above the software keyboard (`adjustResize`), whose slide in and out
//! the view follows frame by frame from Android 13 on
//! (`WindowInsetsAnimation`).
//!
//! Input: fingers and styluses are touch and pen pointers through the iOS
//! host's gesture recognizer (a second finger pinches or swipes unless the
//! document asked for raw touches), a mouse is the mouse, its wheel
//! scrolls. Hardware keys arrive with their evdev scan codes mapped to
//! physical codes as on Linux, under the PC keymap; Back is navigation, with
//! Escape as the fallback when the app does not take it. The
//! `StencilActivity` `NativeActivity` subclass adds a non-drawing editor view
//! for IME commits, composition and editing actions. Over a field the host
//! reads ([`TextInput::field`](crate::TextInput::field)) its buffer mirrors
//! the field, and the input method's edits arrive as selections of the
//! range they replace (`field`); elsewhere (terminals) it mirrors only
//! uncommitted text, plus the tail of what it committed to measure the
//! input method's deletions in. The system's floating text toolbar is the
//! edit menu, and `Magnifier` the loupe. Touches that
//! begin in the system Back gesture's edge insets are held until the system
//! declines them (a lift, vertical movement, a second finger, a brief rest
//! that makes it a press, long presses included), then replayed
//! with their original times; the system taking Back drops them. The system
//! clipboard carries text, HTML and a copied picture through
//! `ClipboardManager` (`clipboard`), and haptics
//! play through `View.performHapticFeedback` (`haptics`). Notifications are
//! `NotificationManager`'s, posted by the activity's Java side, whose taps
//! and buttons come back as clicks (`notify`). What a remote host pushes
//! arrives through Firebase Cloud Messaging, shown by a Java service that
//! needs no native code, so also while the app does not run (`push`). A
//! host's live activity is an ongoing notification, a Live Update on
//! Android 16, which the app and that service both keep (`live`). The
//! activity's resume, pause and stop are the app's phases ([`AppPhase`]).
//! An open dialog is the system's photo picker, camera app or document
//! picker, answered with contents instead of paths (`picker`). There is no
//! native menu sheet, save dialog, message box or accessibility adapter
//! yet. Android `WebView`s sit above the native surface (`webview`). The
//! back camera streams through camera2 (`crate::camera`).

#[cfg(feature = "associations")]
pub mod associations;
mod boot;
#[cfg(feature = "camera")]
pub(crate) mod camera;
mod clipboard;
mod field;
mod frame;
#[path = "../ios/gesture.rs"]
#[allow(dead_code, reason = "Apple Pencil's helpers have no use on Android")]
mod gesture;
mod haptics;
mod hint;
mod host;
mod ime;
mod input;
#[cfg(feature = "notifications")]
mod live;
mod moves;
#[cfg(feature = "notifications")]
mod notify;
mod picker;
#[cfg(feature = "notifications")]
mod push;
mod refresh;
#[cfg(feature = "secrets")]
pub mod secrets;
#[cfg(feature = "share")]
mod share;
#[cfg(feature = "spelling")]
pub mod spelling;
pub mod storage;
#[cfg(feature = "webview")]
mod webview;

use std::{
	cell::{Cell, RefCell},
	ffi::CStr,
	rc::Rc,
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

/// The `NativeActivity` glue: what `android_main` receives.
pub use android_activity::AndroidApp;
use android_activity::{
	InputStatus, MainEvent, PollEvent, Rect,
	input::{InputEvent, Keycode, MetaState, MotionAction},
	ndk::native_window::NativeWindow,
};
pub use host::{Host, Proxy};
pub(crate) use ime::saving_power;
pub(crate) use input::MULTI_CLICK;
use jni::{JavaVM, jni_sig, jni_str, objects::JObject};
use parking_lot::Mutex;
use stencil_os::device::property;

use crate::{
	App, AppPhase, DSize, DVec2, DialogResult, Event, PowerEvent, Vec2, WindowOptions,
	conventions::Press, menu::Entry,
};

/// Whether Android runs in its emulator, by the name of the Vulkan driver.
pub fn emulator() -> bool {
	property(c"ro.hardware.vulkan").as_deref() == Some("ranchu")
}

/// The activity `android_main` received.
static ACTIVITY: OnceLock<AndroidApp> = OnceLock::new();

/// The command line [`init`] found.
static ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// Screen measures in dp from the activity's `Resources` configuration:
/// `[smallestScreenWidthDp, screenWidthDp, screenHeightDp]` (`0` when
/// undefined). Updated on launch and every configuration change.
static SCREEN_DP: Mutex<[i32; 3]> = Mutex::new([0; 3]);

/// Readies the process for the app and hands the host the activity
/// `android_main` received; call it first thing there, before
/// [`run`](crate::run).
///
/// An app has no home directory: `HOME` becomes the app's internal storage
/// (where `~/.config` and the like go) and `TMPDIR` its cache. Standard
/// output and error, which Android discards, go to logcat under `log_tag`.
/// HTTPS clients get Android's trust manager (`rustls-platform-verifier`).
///
/// A debuggable APK (`tools/android/build.sh --debuggable`) also takes a
/// developer's launch options from the system properties
/// `debug.<log_tag>.env` and `debug.<log_tag>.args`: environment variables
/// and the command line ([`args`]), as `adb shell setprop debug.tern.args
/// '--control 7878'` sets them.
///
/// The APK's activity must be `StencilActivity` (packaged by
/// `tools/android/build.sh`): besides the input method's editor, its
/// pre-draw gate holds the launch screen until the first native present,
/// without blocking Java layout or lifecycle callbacks.
///
/// # Panics
/// When the certificate verifier cannot reach the activity through JNI.
///
/// # Example
/// ```ignore
/// #[unsafe(no_mangle)]
/// fn android_main(activity: AndroidApp) {
/// 	stencil_platform::android::init(activity, c"example");
/// 	stencil_platform::run(options, app);
/// }
/// ```
pub fn init(activity: AndroidApp, log_tag: &'static CStr) {
	// SAFETY: `android_main` runs before the app starts any thread, and the
	// activity's Java threads leave the environment alone.
	let args = unsafe {
		if let Some(files) = activity.internal_data_path() {
			boot::set_home(&files);
		}
		boot::dev_options(&activity, log_tag)
	};
	let _ = ARGS.set(args);
	boot::log_to_logcat(log_tag);
	boot::init_certificate_verifier(&activity).expect("initialize Android's certificate verifier");
	if ACTIVITY.set(activity).is_err() {
		tracing::warn!("activity already set");
	}
}

/// The activity [`init`] handed over.
pub fn activity() -> Option<&'static AndroidApp> {
	ACTIVITY.get()
}

/// Whether the activity's screen is a large one: a tablet, an unfolded
/// foldable, or a monitor in desktop mode or `DeX`. Its smallest width is at
/// least 600 dp, Android's own line between phone and tablet layouts
/// (`sw600dp`), whichever way the device is turned.
pub fn large_screen() -> bool {
	SCREEN_DP.lock()[0] >= 600
}

/// Whether the software keyboard is up, as the system shows it: also down
/// once the user put it away from a field that keeps the focus. A change
/// wakes the app ([`App::wake`]).
pub fn keyboard_visible() -> bool {
	ime::keyboard_visible()
}

/// The screen as the activity's configuration measures it, in dp, none of it
/// changed by the software keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenDp {
	/// The screen's smallest width (`sw`), whichever way it is turned.
	pub smallest: i32,
	/// The window's width as the device is turned now (its part in split
	/// screen).
	pub width:    i32,
	/// The window's height as the device is turned now.
	pub height:   i32,
}

/// The screen's measures ([`ScreenDp`]): `None` before the activity is up or
/// while the system leaves one undefined.
pub fn screen_dp() -> Option<ScreenDp> {
	let [smallest, width, height] = *SCREEN_DP.lock();
	(smallest > 0 && width > 0 && height > 0).then_some(ScreenDp { smallest, width, height })
}

/// A launcher icon switch Android refused ([`Host::set_app_icon`]).
struct IconRefusal {
	/// The alternate icon that stayed (`None`: the app's default icon).
	active: Option<String>,
	/// Why the switch failed.
	error:  String,
}

/// Values read from the activity's live `Resources` configuration.
struct ActivityConfig {
	/// `Configuration.densityDpi` (`0` is `DENSITY_DPI_UNDEFINED`).
	dpi:      i32,
	/// `Configuration.uiMode`.
	ui_mode:  i32,
	/// `Configuration.smallestScreenWidthDp` (`0` when undefined).
	smallest: i32,
	/// `Configuration.screenWidthDp` (`0` when undefined).
	width:    i32,
	/// `Configuration.screenHeightDp` (`0` when undefined).
	height:   i32,
}

/// Reads density, night mode and screen dp measures from the activity's
/// `Resources` configuration.
///
/// Not [`AndroidApp::config`]: the glue reads that from the `AAssetManager`
/// `NativeActivity` captured at creation, and a change of the activity's own
/// configuration (moving to another display, as between a phone and `DeX` or
/// folding and unfolding a foldable) gives the activity's resources a new asset
/// manager, leaving the captured one on the first display's values.
fn read_activity_config(activity: &AndroidApp) -> jni::errors::Result<ActivityConfig> {
	// SAFETY: the activity's VM pointer stays valid for the process.
	let vm = unsafe { JavaVM::from_raw(activity.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| {
		// SAFETY: the glue owns this global reference for the activity's
		// lifetime; `JObject` borrows it without deleting it.
		let activity = unsafe { JObject::from_raw(env, activity.activity_as_ptr().cast()) };
		let resources = env
			.call_method(
				&activity,
				jni_str!("getResources"),
				jni_sig!("()Landroid/content/res/Resources;"),
				&[],
			)?
			.l()?;
		let config = env
			.call_method(
				&resources,
				jni_str!("getConfiguration"),
				jni_sig!("()Landroid/content/res/Configuration;"),
				&[],
			)?
			.l()?;
		let dpi = env
			.get_field(&config, jni_str!("densityDpi"), jni_sig!("I"))?
			.i()?;
		let ui_mode = env
			.get_field(&config, jni_str!("uiMode"), jni_sig!("I"))?
			.i()?;
		let smallest = env
			.get_field(&config, jni_str!("smallestScreenWidthDp"), jni_sig!("I"))?
			.i()?;
		let width = env
			.get_field(&config, jni_str!("screenWidthDp"), jni_sig!("I"))?
			.i()?;
		let height = env
			.get_field(&config, jni_str!("screenHeightDp"), jni_sig!("I"))?
			.i()?;
		Ok(ActivityConfig { dpi, ui_mode, smallest, width, height })
	})
}

/// The app's command line, without the program name: Android gives an app
/// none, so it is empty but in a debuggable build a developer handed one
/// ([`init`]).
pub fn args() -> Vec<String> {
	ARGS.get().cloned().unwrap_or_default()
}

/// Seconds on `CLOCK_MONOTONIC`, the clock of input events' times.
pub(crate) fn now() -> f64 {
	let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
	// SAFETY: `clock_gettime` writes a `timespec` through a valid pointer.
	unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut time) };
	time.tv_sec as f64 + time.tv_nsec as f64 / 1e9
}

/// What the host and the app's [`Host`] share.
pub(crate) struct State {
	/// The activity.
	activity:      AndroidApp,
	/// Its window, while it has one.
	window:        RefCell<Option<NativeWindow>>,
	/// The view's size in points.
	size:          Cell<DSize>,
	/// The full native surface's last measured size, in device pixels.
	surface_size:  Cell<[u32; 2]>,
	/// Visible content inside that surface, in device pixels.
	content:       Cell<[u32; 4]>,
	/// A content callback has supplied geometry for this surface size.
	content_valid: Cell<bool>,
	/// What the content's foot keeps clear of while the software keyboard
	/// slides, in device pixels, as [`Looper::take_slide`] last took it.
	foot:          Cell<Option<i32>>,
	/// Device pixels per point.
	scale:         Cell<f64>,
	/// The night theme is in effect.
	dark:          Cell<bool>,
	/// Icon contrast last requested for the system bars.
	light_bars:    Cell<Option<bool>>,
	/// A frame was requested.
	frame:         Cell<bool>,
	/// Display-synchronized, on-demand frame callbacks.
	frames:        frame::Frames,
	/// User frame ceiling.
	frame_gate:    crate::FrameGate,
	/// Ambient display rate cap while quiet (`Host::set_frame_rate`).
	frame_rate:    Cell<Option<f64>>,
	/// The first successful native present has not released the launch screen.
	starting:      Cell<bool>,
	/// When a timed frame is due ([`now`]'s clock).
	due:           Cell<Option<f64>>,
	/// The activity is started: visible, whether or not it is resumed.
	visible:       Cell<bool>,
	/// The activity's window has input focus.
	focused:       Cell<bool>,
	/// The app owns this Back press; repeats and its release stay consumed.
	back_taken:    Cell<bool>,
	/// The touch stream in progress began in a system Back gesture inset and
	/// is held until the system declines it.
	edge_touch:    RefCell<Option<input::EdgeTouch>>,
	/// The Java input connection and its ordered edits.
	ime:           ime::Ime,
	/// The system pickers' answers, as Java reports them.
	picker:        picker::Picker,
	/// How the share sheets ended, as Java reports them.
	#[cfg(feature = "share")]
	shares:        share::Shares,
	/// The clicks on the app's notifications, as Java reports them.
	#[cfg(feature = "notifications")]
	clicks:        notify::Clicks,
	/// The push service's registration tokens, as Java reports them.
	#[cfg(feature = "notifications")]
	tokens:        push::Tokens,
	/// The launcher icon switches Android refused, sent from the Java UI
	/// thread.
	icon_refusals: (flume::Sender<IconRefusal>, flume::Receiver<IconRefusal>),
	/// The focused input's element id while text input is on.
	text_input:    Cell<Option<u64>>,
	/// The software keyboard is shown.
	keyboard:      Cell<bool>,
	/// A finger tapped since text input last changed.
	touched:       Cell<bool>,
	/// The edit menu may be showing.
	edit_menu:     Cell<bool>,
	/// The window menu's resolved entries (accelerators).
	menu:          RefCell<Vec<Entry>>,
	/// Events posted during a callback, delivered after it.
	posted:        RefCell<Vec<Event>>,
	/// When the event being delivered happened.
	event_time:    Cell<Option<f64>>,
	/// Touch contacts and their gestures.
	fingers:       RefCell<gesture::Fingers>,
	/// What a frame waits for while a finger moves.
	moves:         moves::Moves,
	/// The last mouse, touch or pen press (multi-click counting).
	last_press:    Cell<Option<Press>>,
	/// Where the mouse is, while over the view.
	mouse:         Cell<Option<DVec2>>,
	/// The mouse buttons held at its last event (`AMOTION_EVENT_BUTTON_*`).
	buttons:       Cell<u32>,
	/// Set while a [`Proxy::wake`] waits for the loop.
	wake_queued:   Arc<AtomicBool>,
}

impl State {
	/// The state of `activity` before its window exists.
	fn new(activity: AndroidApp) -> Self {
		Self {
			ime: ime::Ime::new(&activity).expect("initialize Android's input connection"),
			picker: picker::Picker::new(&activity).expect("take Android's picker answers"),
			#[cfg(feature = "share")]
			shares: share::Shares::new(&activity).expect("take Android's share sheet answers"),
			#[cfg(feature = "notifications")]
			clicks: notify::Clicks::new(&activity).expect("take Android's notification clicks"),
			#[cfg(feature = "notifications")]
			tokens: push::Tokens::new(&activity).expect("take Android's push tokens"),
			icon_refusals: flume::unbounded(),
			activity,
			window: RefCell::new(None),
			size: Cell::new(DSize::default()),
			surface_size: Cell::new([0, 0]),
			content: Cell::new([0, 0, 0, 0]),
			content_valid: Cell::new(false),
			foot: Cell::new(None),
			scale: Cell::new(1.0),
			dark: Cell::new(false),
			light_bars: Cell::new(None),
			frame: Cell::new(false),
			frames: frame::Frames::new(),
			frame_gate: crate::FrameGate::default(),
			frame_rate: Cell::new(None),
			starting: Cell::new(true),
			due: Cell::new(None),
			visible: Cell::new(false),
			focused: Cell::new(false),
			back_taken: Cell::new(false),
			edge_touch: RefCell::new(None),
			text_input: Cell::new(None),
			keyboard: Cell::new(false),
			touched: Cell::new(false),
			edit_menu: Cell::new(false),
			menu: RefCell::new(Vec::new()),
			posted: RefCell::new(Vec::new()),
			event_time: Cell::new(None),
			fingers: RefCell::new(gesture::Fingers::default()),
			moves: moves::Moves::default(),
			last_press: Cell::new(None),
			mouse: Cell::new(None),
			buttons: Cell::new(0),
			wake_queued: Arc::new(AtomicBool::new(false)),
		}
	}

	/// Posts `event` for delivery after the running callback.
	pub(crate) fn post(&self, event: Event) {
		self.posted.borrow_mut().push(event);
	}

	/// Shows or hides the software keyboard as text input and taps ask:
	/// shown once a finger tapped while text input is on.
	fn sync_keyboard(&self, tapped: bool) {
		let input = self.text_input.get().filter(|_| self.focused.get());
		let show = input.is_some() && (self.keyboard.get() || self.touched.get());
		self.keyboard.set(show);
		if self.ime.sync(&self.activity, input, show, tapped) {
			self.post(Event::Preedit { text: String::new(), cursor: None });
		}
	}

	/// Closes the edit menu if it may be showing.
	fn hide_edit_menu(&self) {
		if self.edit_menu.replace(false) {
			ime::on_ui_thread(&self.activity, "hide the edit menu", |env, activity| {
				env.call_method(activity, jni::jni_str!("hideEditMenu"), jni::jni_sig!("()V"), &[])?;
				Ok(())
			});
		}
	}

	/// View point `(x, y)` in the window's device pixels, where the native
	/// surface and the activity's views both start.
	fn window_px(&self, x: f32, y: f32) -> Vec2 {
		let [left, top, ..] = self.content.get();
		let scale = self.scale.get();
		let x = f64::from(left) + f64::from(x) * scale;
		let y = f64::from(top) + f64::from(y) * scale;
		Vec2::new(x as f32, y as f32)
	}

	/// Refreshes density scale, night mode and [`SCREEN_DP`] from the
	/// activity's `Resources` configuration ([`read_activity_config`]). Keeps
	/// the last values when the activity does not answer.
	fn read_config(&self) {
		/// `Configuration.UI_MODE_NIGHT_MASK`.
		const NIGHT_MASK: i32 = 0x30;
		/// `Configuration.UI_MODE_NIGHT_YES`.
		const NIGHT_YES: i32 = 0x20;
		match read_activity_config(&self.activity) {
			Ok(config) => {
				// 0 is `DENSITY_DPI_UNDEFINED`.
				let scale = if config.dpi > 0 {
					f64::from(config.dpi) / 160.0
				} else {
					1.0
				};
				self.scale.set(scale.max(0.5));
				self.dark.set((config.ui_mode & NIGHT_MASK) == NIGHT_YES);
				*SCREEN_DP.lock() = [config.smallest, config.width, config.height];
			},
			Err(error) => tracing::warn!(%error, "cannot read the activity's configuration"),
		}
	}

	/// Only a visible activity with visible content runs animation frames.
	fn drawable(&self) -> bool {
		self.visible.get() && self.window.borrow().is_some() && !self.content.get()[2..].contains(&0)
	}

	/// Publishes content and surface geometry before app callbacks. A raw
	/// resize can arrive before the matching content rectangle: wait for
	/// that callback rather than showing the old viewport at the new size.
	fn measure(&self, mut rect: Rect, content_changed: bool) -> Option<(DSize, f64)> {
		let window = self.window.borrow();
		let Some(window) = window.as_ref() else {
			if content_changed {
				self.content_valid.set(true);
			}
			return None;
		};
		let surface = [window.width().max(0) as u32, window.height().max(0) as u32];
		let previous = self.surface_size.replace(surface);
		if content_changed {
			self.content_valid.set(true);
		} else if previous != [0, 0] && previous != surface {
			self.content_valid.set(false);
		}
		// While the keyboard slides, the rectangle already is the one for its
		// resting place.
		if let Some(foot) = self.foot.get() {
			rect.bottom = surface[1] as i32 - foot;
		}
		let valid = self.content_valid.get()
			&& rect.left >= 0
			&& rect.top >= 0
			&& rect.right > rect.left
			&& rect.bottom > rect.top
			&& rect.right <= surface[0] as i32
			&& rect.bottom <= surface[1] as i32;
		let content = if valid {
			[
				rect.left as u32,
				rect.top as u32,
				(rect.right - rect.left) as u32,
				(rect.bottom - rect.top) as u32,
			]
		} else {
			[0, 0, 0, 0]
		};
		self.content.set(content);
		let scale = self.scale.get();
		let size = DSize { w: f64::from(content[2]) / scale, h: f64::from(content[3]) / scale };
		self.size.set(size);
		Some((size, scale))
	}

	/// Window-local native input as content-local logical coordinates.
	fn point(&self, x: f32, y: f32) -> DVec2 {
		let [left, top, ..] = self.content.get();
		let scale = self.scale.get();
		DVec2 {
			x: (f64::from(x) - f64::from(left)) / scale,
			y: (f64::from(y) - f64::from(top)) / scale,
		}
	}
}

/// The host's event loop around the app.
struct Looper {
	/// The shared state.
	state:    Rc<State>,
	/// The app.
	app:      Box<dyn App>,
	/// The main thread's performance hint session, where the system has
	/// hints.
	hints:    Option<hint::Hints>,
	/// The app's handle.
	host:     Host,
	/// [`App::attached`] ran.
	attached: bool,
	/// The activity's latest phase, while the app has not attached to hear
	/// it.
	phase:    Option<AppPhase>,
	/// The surface, content rectangle and scale last reported.
	reported: Option<([u32; 2], [u32; 4], f64)>,
	/// The software keyboard was up when the app last heard
	/// ([`keyboard_visible`]).
	typing:   bool,
	/// The vsync whose frame waits for a finger's moves ([`moves`]).
	held:     Option<crate::FrameTime>,
	/// When the sliding software keyboard last moved; `None` while it rests.
	slide:    Option<f64>,
	/// The activity was not destroyed.
	running:  bool,
}

/// Runs `app` in the activity [`init`] handed over until the system
/// destroys it.
pub fn run(options: WindowOptions, app: Box<dyn App>) -> ! {
	let activity = ACTIVITY
		.get()
		.cloned()
		.expect("android_main must call stencil_platform::android::init before run");
	tracing::info!(title = %options.title, "app launched");
	let state = Rc::new(State::new(activity));
	state.read_config();
	let hints = hint::Hints::new(state.frames.period());
	let mut looper = Looper {
		host: Host::new(Rc::clone(&state)),
		state,
		app,
		hints,
		attached: false,
		phase: None,
		reported: None,
		typing: false,
		held: None,
		slide: None,
		running: true,
	};
	while looper.running {
		looper.turn();
	}
	#[cfg(feature = "sound")]
	crate::sound::stop_all();
	tracing::info!("activity destroyed");
	std::process::exit(0)
}

impl Looper {
	/// One turn: drains lifecycle, input and worker events before rendering
	/// a requested display callback. Further work waits for the next vsync.
	fn turn(&mut self) {
		let activity = self.state.activity.clone();
		activity.poll_events(self.timeout(), |event| self.poll_event(event));
		if self.take_slide() {
			self.measure(false);
		}
		// The looper may return for something else with a wake queued (the
		// camera's callbacks run on this thread); while the flag stays set,
		// no proxy wakes the looper again.
		if self.attached {
			let typing = keyboard_visible();
			let turned = std::mem::replace(&mut self.typing, typing) != typing;
			if self.state.wake_queued.swap(false, Ordering::AcqRel) || turned {
				self.app.wake(&mut self.host);
			}
		}
		self.input(&activity);
		self.release_edge();
		self.text_input();
		self.arrivals();
		#[cfg(feature = "webview")]
		while let Some(event) = self.host.webviews.next() {
			self.dispatch(event);
		}
		if self.state.ime.memory_short() {
			self.low_memory();
		}
		self.picked();
		#[cfg(feature = "share")]
		self.shared();
		self.icon_refused();
		#[cfg(feature = "notifications")]
		self.notification_clicks();
		#[cfg(feature = "notifications")]
		self.push_tokens();
		self.deliver_posted();
		if !self.drawable() {
			self.take_vsync();
			return;
		}
		if self.state.due.get().is_some_and(|due| due <= now()) {
			self.state.due.set(None);
			self.state.frame.set(true);
		}
		let vsync = self.take_vsync();
		if vsync.is_some_and(|time| self.awaited(time).is_some()) {
			self.state.frames.request();
			self.held = vsync;
		} else if let Some(time) = vsync
			&& self.state.frame.get()
			&& !self.sliding()
			&& self
				.state
				.frame_gate
				.allows(time.target, 1e9 / self.state.frames.period() as f64)
		{
			// Arm the following vsync before rendering: a slow frame must not
			// miss both its deadline and the chance to receive the next tick.
			// If drawing goes idle, that one extra callback is simply consumed.
			self.state.frames.request();
			self.draw(time);
		}
		if self.state.frame.get() {
			self.state.frames.request();
		}
	}

	/// The vsync to draw for, consumed: a new one replaces the one held.
	fn take_vsync(&mut self) -> Option<crate::FrameTime> {
		let held = self.held.take();
		self.state.frames.take().or(held)
	}

	/// How long the frame of the vsync `time` still waits for a finger's moves
	/// ([`moves::Moves::wait`]).
	fn awaited(&self, time: crate::FrameTime) -> Option<f64> {
		let period = self.state.frames.period() as f64 / 1e9;
		let asked = self.state.frame.get();
		self.state.moves.wait(time.now, period, asked, now())
	}

	/// Takes where the software keyboard is, if it set off, moved on or
	/// landed since the last call: the next [`Self::measure`] puts the
	/// content's foot there. The app hears of the first and the last
	/// ([`Host::keyboard_slides`]) on a turn of their own before that, as
	/// neither need move anything.
	fn take_slide(&mut self) -> bool {
		if !ime::keyboard_slid() {
			return false;
		}
		let foot = ime::keyboard_slide();
		let turned = foot.is_some() != self.state.foot.replace(foot).is_some();
		self.slide = foot.map(|_| now());
		if turned && self.attached {
			self.app.wake(&mut self.host);
		}
		true
	}

	/// The content rectangle, with the slide it was laid out for taken: as
	/// the keyboard sets off, the system lays the window out for where it
	/// comes to rest, just after it tells of the slide.
	fn content_rect(&mut self) -> Rect {
		loop {
			let rect = self.state.activity.content_rect();
			if !self.take_slide() {
				return rect;
			}
		}
	}

	/// The keyboard slides, and its steps draw the frames
	/// ([`Self::take_slide`]): a display callback would draw each of them
	/// twice. False once it rests or stands still under the user's finger.
	fn sliding(&self) -> bool {
		let frame = self.state.frames.period() as f64 / 1e9;
		self.slide.is_some_and(|at| now() - at < frame * 2.5)
	}

	/// No zero-timeout loop while a display callback is pending: the looper
	/// wakes for that callback or input. Timers only arm another display frame;
	/// a resting edge touch is released on time, frame pending or not, and so
	/// is a frame held for a finger's moves.
	fn timeout(&self) -> Option<Duration> {
		if !self.state.posted.borrow().is_empty() {
			return Some(Duration::ZERO);
		}
		let due = self
			.state
			.due
			.get()
			.filter(|_| self.drawable() && !self.state.frame.get());
		// Due now if its wait ran out since the last turn looked.
		let held = self
			.held
			.map(|time| now() + self.awaited(time).unwrap_or(0.0));
		let wake = [due, input::edge_due(&self.state), held]
			.into_iter()
			.flatten()
			.reduce(f64::min);
		// The looper waits whole milliseconds and android-activity truncates:
		// a wait under one would poll without blocking, spinning a core until
		// it is due. Round up instead.
		wake.map(|at| Duration::from_millis(((at - now()) * 1000.0).max(0.0).ceil() as u64))
	}

	/// Delivers a held edge touch that rested long enough to be a press
	/// ([`input::release_resting`]).
	fn release_edge(&mut self) {
		for (event, time) in input::release_resting(&self.state, now()) {
			self.state.event_time.set(Some(time));
			self.dispatch(event);
		}
		self.state.event_time.set(None);
	}

	/// Whether animation frames run ([`State::drawable`]) for an app attached
	/// to its window.
	fn drawable(&self) -> bool {
		self.attached && self.state.drawable()
	}

	/// Handles one event of the activity's looper.
	fn poll_event(&mut self, event: PollEvent<'_>) {
		if let PollEvent::Main(main) = event {
			self.main_event(main);
		}
	}

	/// Handles one lifecycle event.
	fn main_event(&mut self, event: MainEvent<'_>) {
		match event {
			MainEvent::InitWindow { .. } => self.window_created(),
			MainEvent::TerminateWindow { .. } => self.window_destroyed(),
			MainEvent::WindowResized { .. } | MainEvent::InsetsChanged { .. } => self.measure(false),
			MainEvent::ContentRectChanged { .. } => self.measure(true),
			MainEvent::ConfigChanged { .. } => {
				let dark = self.state.dark.get();
				let screen = *SCREEN_DP.lock();
				self.state.read_config();
				// Folding or another resolution may keep the surface.
				{
					let window = self.state.window.borrow();
					if let Some(window) = window.as_ref() {
						self.state.frames.configure(
							&self.state.activity,
							window,
							self.state.frame_gate.limit(),
						);
						if let Some(hz) = self.state.frame_rate.get() {
							let rate = refresh::surface_vote(
								self.state.frames.base_hz(),
								Some(hz),
								self.state.frame_gate.limit(),
							);
							self.state.frames.set_surface_rate(window, rate);
						}
					}
				}
				if self.attached && self.state.dark.get() != dark {
					let dark = self.state.dark.get();
					self.dispatch(Event::Appearance { dark });
				}
				if *SCREEN_DP.lock() != screen {
					self.host.request_frame();
				}
				self.measure(false);
			},
			MainEvent::RedrawNeeded { .. } => {
				if self.state.window.borrow().is_some() {
					self.frame();
				}
			},
			MainEvent::GainedFocus => {
				self.state.focused.set(true);
				self.state.sync_keyboard(false);
				self.dispatch(Event::WindowFocus(true));
			},
			MainEvent::LostFocus => {
				self.state.focused.set(false);
				self.state.sync_keyboard(false);
				self.dispatch(Event::WindowFocus(false));
			},
			MainEvent::LowMemory => self.low_memory(),
			MainEvent::Start => {
				tracing::debug!("activity started");
				self.state.visible.set(true);
				self.state.frames.read_refresh(&self.state.activity);
				self.host.request_frame();
			},
			MainEvent::Stop => {
				tracing::debug!("activity stopped");
				self.state.visible.set(false);
				self.take_vsync();
				self.app_phase(AppPhase::Background);
			},
			MainEvent::Pause => {
				tracing::debug!("activity paused");
				#[cfg(feature = "camera")]
				camera::lifecycle(true);
				self.app_phase(AppPhase::Inactive);
			},
			MainEvent::Resume { .. } => {
				tracing::debug!("activity resumed");
				#[cfg(feature = "camera")]
				camera::lifecycle(false);
				self.app_phase(AppPhase::Active);
			},
			MainEvent::Destroy => self.running = false,
			_ => {},
		}
	}

	/// The system is short of memory: the app lets go of what it can make
	/// again ([`PowerEvent::LowMemory`]). Before the app runs there is
	/// nothing to let go of.
	fn low_memory(&mut self) {
		tracing::warn!("low memory");
		self.dispatch(Event::Power(PowerEvent::LowMemory));
	}

	/// Tells the app where the activity now is for its user. The first
	/// resume comes before the first window: until the app is attached, the
	/// latest phase waits for it.
	fn app_phase(&mut self, phase: AppPhase) {
		if self.attached {
			self.dispatch(Event::AppPhase(phase));
		} else {
			self.phase = Some(phase);
		}
	}

	/// The activity has a (new) window: attaches the app to the first one,
	/// gives later ones to its surface, then sizes and draws.
	fn window_created(&mut self) {
		let Some(window) = self.state.activity.native_window() else {
			return;
		};
		tracing::debug!(width = window.width(), height = window.height(), "window created");
		self
			.state
			.frames
			.configure(&self.state.activity, &window, self.state.frame_gate.limit());
		self.state.window.replace(Some(window));
		let rect = self.content_rect();
		let _ = self.state.measure(rect, false);
		self.reported = None;
		if self.attached {
			self.app.surface_created(&mut self.host);
		} else {
			self.attached = true;
			self.app.attached(&mut self.host);
			if let Some(phase) = self.phase.take() {
				self.dispatch(Event::AppPhase(phase));
			}
		}
		if let Some(hz) = self.state.frame_rate.get() {
			let window = self.state.window.borrow();
			if let Some(window) = window.as_ref() {
				let rate = refresh::surface_vote(
					self.state.frames.base_hz(),
					Some(hz),
					self.state.frame_gate.limit(),
				);
				self.state.frames.set_surface_rate(window, rate);
			}
		}
		self.measure(false);
	}

	/// The window is going away: the app drops its surface before the host
	/// lets go of the window.
	fn window_destroyed(&mut self) {
		tracing::debug!("window destroyed");
		if self.attached {
			self.app.surface_destroyed(&mut self.host);
		}
		self.state.window.replace(None);
		self.take_vsync();
	}

	/// Reports changed content, backing surface or density, then draws the
	/// frame [`App::resized`] promises.
	fn measure(&mut self, content_changed: bool) {
		let rect = self.content_rect();
		let Some((size, scale)) = self.state.measure(rect, content_changed) else {
			return;
		};
		let geometry = (self.state.surface_size.get(), self.state.content.get(), scale);
		if !self.attached || self.reported == Some(geometry) {
			return;
		}
		#[cfg(feature = "webview")]
		if self
			.reported
			.is_none_or(|(_, old, density)| old[..2] != geometry.1[..2] || density != scale)
		{
			self.host.webviews.reposition(&self.state);
		}
		self.reported = Some(geometry);
		self.app.resized(&mut self.host, size.as_size(), scale);
		self.frame();
	}

	/// Lifecycle redraws are synchronous; animation frames use Choreographer.
	fn frame(&mut self) {
		self.take_vsync();
		let now = now();
		self.draw(crate::FrameTime { now, target: now });
	}

	/// Draws once, consuming requests made before this frame but keeping any
	/// requests the app makes during it.
	fn draw(&mut self, time: crate::FrameTime) {
		if !self.attached
			|| self.state.window.borrow().is_none()
			|| self.state.content.get()[2..].contains(&0)
		{
			return;
		}
		self.state.frame.set(false);
		self.state.frame_gate.ran(time.target);
		let start = now();
		self.app.frame(&mut self.host, time);
		if let Some(hints) = &self.hints {
			hints.frame(self.state.frames.period(), now() - start);
		}
		self.deliver_posted();
	}

	/// Delivers `event` to the app, then what it posted meanwhile.
	fn dispatch(&mut self, event: Event) -> bool {
		if !self.attached {
			return false;
		}
		let consumed = self.app.event(&mut self.host, event);
		self.deliver_posted();
		consumed
	}

	/// Delivers the events posted during callbacks, in order.
	fn deliver_posted(&mut self) {
		loop {
			let posted = std::mem::take(&mut *self.state.posted.borrow_mut());
			if posted.is_empty() {
				return;
			}
			for event in posted {
				self.app.event(&mut self.host, event);
			}
		}
	}

	/// The IME's commits, compositions and explicit keys, in one FIFO; then
	/// the field they left (or that they left it as it was) goes to the
	/// input connection.
	fn text_input(&mut self) {
		while let Some(edit) = self.state.ime.next() {
			match edit {
				ime::Edit::Text(text) => {
					if self.state.ime.composing.replace(false) {
						self.dispatch(Event::Preedit { text: String::new(), cursor: None });
					}
					// The software keyboard's Return in a multi-line field
					// commits a line break, alone or with the word it corrects
					// (Gboard's `call\n`): that text, then Enter, as on iOS.
					// Several lines are the keyboard's paste.
					let enter = text
						.strip_suffix('\n')
						.is_some_and(|line| !line.contains(['\n', '\r']));
					let mut text = text;
					if enter {
						text.pop();
					}
					if !text.is_empty() {
						self.dispatch(Event::Text(text));
					} else if !enter && self.state.ime.selected() {
						// Nothing replaces the field's selection: Backspace
						// deletes it in fields and in apps that keep the text
						// (a terminal's composer) alike.
						self.tap(Keycode::Del);
					}
					if enter {
						self.tap(Keycode::Enter);
					}
				},
				ime::Edit::Select { anchor, focus } => {
					if let Some((anchor, focus)) = self.state.ime.select(anchor, focus) {
						self.dispatch(Event::SelectText { anchor, focus });
					}
				},
				ime::Edit::Preedit { text, cursor } => {
					let composing = !text.is_empty();
					self.state.ime.composing.set(composing);
					self.dispatch(Event::Preedit { text, cursor: composing.then_some(cursor) });
				},
				ime::Edit::Delete { before, after } => {
					for (code, count) in [(Keycode::Del, before), (Keycode::ForwardDel, after)] {
						for _ in 0..count {
							self.tap(code);
						}
					}
				},
				ime::Edit::Command(command) => {
					self.dispatch(Event::Command(command));
				},
				ime::Edit::Key(key) => {
					let state = Rc::clone(&self.state);
					input::virtual_key(&state, key, |event| self.dispatch(event));
				},
			}
		}
		self.state.ime.push_field(&self.state.activity);
	}

	/// Delivers the links VIEW intents opened and the images SEND intents
	/// shared, once the app is attached (the launch intent's arrive before
	/// the window does).
	fn arrivals(&mut self) {
		if !self.attached {
			return;
		}
		while let Some(arrival) = self.state.ime.next_arrival() {
			let event = match arrival {
				ime::Arrival::Url(url) => Event::OpenUrl(url),
				ime::Arrival::Share(share) => Event::Received(share),
			};
			self.dispatch(event);
		}
	}

	/// Answers the system pickers' requests with what was picked.
	fn picked(&mut self) {
		while let Some((id, blobs)) = self.state.picker.next() {
			let result = DialogResult::Open { files: Vec::new(), blobs };
			self.dispatch(Event::Dialog { id, result });
		}
	}

	/// Delivers the launcher icon switches Android refused.
	fn icon_refused(&mut self) {
		while let Ok(IconRefusal { active, error }) = self.state.icon_refusals.1.try_recv() {
			self.dispatch(Event::AppIconFinished { active, error: Some(error) });
		}
	}

	/// Delivers how the share sheets shown ended.
	#[cfg(feature = "share")]
	fn shared(&mut self) {
		while let Some(target) = self.state.shares.next() {
			self.dispatch(Event::ShareFinished(target));
		}
	}

	/// Delivers the clicks on the app's notifications, once the app is
	/// attached (the tap that launched the activity arrives before the
	/// window does).
	#[cfg(feature = "notifications")]
	fn notification_clicks(&mut self) {
		if !self.attached {
			return;
		}
		while let Some(click) = self.state.clicks.next() {
			tracing::debug!("notification click delivered");
			self.dispatch(click.event());
		}
	}

	/// Delivers the push service's registration tokens, and its refusals.
	#[cfg(feature = "notifications")]
	fn push_tokens(&mut self) {
		while let Some(answer) = self.state.tokens.next() {
			self.dispatch(Event::PushToken(answer));
		}
	}

	/// Presses and releases the key of `code` for the IME, typing nothing.
	fn tap(&mut self, code: Keycode) {
		for down in [true, false] {
			let key = input::VirtualKey { code, meta: MetaState(0), typed: None, down, repeat: false };
			let state = Rc::clone(&self.state);
			input::virtual_key(&state, key, |event| self.dispatch(event));
		}
	}

	/// Handles the input events waiting in the activity's queue.
	fn input(&mut self, activity: &AndroidApp) {
		let Ok(mut events) = activity.input_events_iter() else {
			return;
		};
		while events.next(|event| self.input_event(activity, event)) {}
	}

	/// Handles one input event; whether the app took it (an untaken key
	/// goes on to the system: Back leaves the app).
	fn input_event(&mut self, activity: &AndroidApp, event: &InputEvent<'_>) -> InputStatus {
		self.text_input();
		let taken = match event {
			InputEvent::MotionEvent(motion) => {
				#[cfg(feature = "webview")]
				if self.host.webviews.takes_motion(&self.state, motion) {
					return InputStatus::Unhandled;
				}
				match motion.action() {
					MotionAction::Down => self.state.hide_edit_menu(),
					MotionAction::Move => self.state.moves.moved(now()),
					MotionAction::Up | MotionAction::Cancel => self.state.moves.ended(),
					_ => {},
				}
				for (event, time) in input::motion(&self.state, motion) {
					self.state.event_time.set(Some(time));
					self.dispatch(event);
				}
				self.state.event_time.set(None);
				true
			},
			InputEvent::KeyEvent(key) => {
				#[cfg(feature = "webview")]
				if self
					.host
					.webviews
					.takes_key(key.key_code(), key.meta_state())
				{
					return InputStatus::Unhandled;
				}
				let time = key.event_time() as f64 / 1e9;
				self.state.event_time.set(Some(time));
				let state = Rc::clone(&self.state);
				let taken = input::key(&state, activity, key, |event| self.dispatch(event));
				self.state.event_time.set(None);
				taken
			},
			_ => false,
		};
		if taken {
			InputStatus::Handled
		} else {
			InputStatus::Unhandled
		}
	}
}

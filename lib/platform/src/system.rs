//! System integration beyond the window (Electron's `shell`, `Notification`,
//! `app.dock`, `globalShortcut`, `powerMonitor`, `powerSaveBlocker`,
//! `screen`, `systemPreferences` and `clipboard`): the vocabulary of the
//! matching [`Host`](crate::Host) methods and events.
//!
//! Accessibility preferences are queried at window attach and observed on
//! change: macOS uses `NSWorkspace` and iOS uses `UIKit` for all four signals;
//! browsers use matchMedia for motion, transparency and contrast (no standard
//! Differentiate Without Color signal). Windows uses client-area animation,
//! High Contrast and Transparency Effects settings, but exposes no separate
//! Differentiate Without Color signal here. Linux uses the settings portal's
//! contrast and GNOME animation switch asynchronously; transparency and
//! Differentiate Without Color remain unavailable, not inferred from theme.
//! Missing signals read false, meaning no observed preference, not support.

use std::{borrow::Cow, fmt, time::Duration};

use stencil_i18n::tr;
use stencil_math::DRect;

use crate::{Clipboard, ClipboardData, Host, Rect};

/// How long ago the user last touched this login session's keyboard or
/// pointer.
///
/// It is [`Host::idle_seconds`] for a process without a window to ask
/// through: Tern's session daemon, which pushes nothing to a phone while its
/// user is at the machine. On macOS it asks the HID system, never the window
/// server: a windowless process running the app's executable that contacts
/// the window server checks in with Launch Services as the app, which then
/// sends the app's launches to it and lists it as not responding.
///
/// `None` where the system tells no such process: on Linux the display
/// server tells its clients only, and phones and browsers tell nobody.
#[must_use]
#[cfg_attr(
	not(any(target_os = "macos", windows)),
	expect(clippy::missing_const_for_fn, reason = "the macOS and Windows bodies ask the system")
)]
pub fn user_idle() -> Option<Duration> {
	#[cfg(target_os = "macos")]
	{
		crate::mac::hid_idle()
	}
	#[cfg(windows)]
	{
		crate::win::idle_seconds().and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
	}
	#[cfg(not(any(target_os = "macos", windows)))]
	{
		None
	}
}

/// The longest gap between the presses of a double click: the user's setting
/// on macOS and Windows, elsewhere the one this crate counts clicks by (iOS
/// counts taps itself and tells no interval).
#[must_use]
pub fn double_click_time() -> Duration {
	#[cfg(target_os = "macos")]
	{
		crate::mac::double_click_time()
	}
	#[cfg(windows)]
	{
		crate::win::double_click_time()
	}
	#[cfg(target_os = "linux")]
	{
		Duration::from_secs_f64(crate::linux::MULTI_CLICK.interval)
	}
	#[cfg(target_os = "android")]
	{
		Duration::from_secs_f64(crate::android::MULTI_CLICK.interval)
	}
	#[cfg(wasm)]
	{
		Duration::from_secs_f64(crate::web::MULTI_CLICK.interval)
	}
	#[cfg(target_os = "ios")]
	{
		Duration::from_secs_f64(0.5)
	}
}

/// An action's label naming the system's file manager.
///
/// It is the place `Host::reveal_path` and `Host::open_path` of a folder show:
/// `$action` in Finder on macOS, in File Explorer on Windows and in the File
/// Manager elsewhere (Linux desktops ship different ones). A `&'static str`, so
/// it also fits `const` items.
///
/// ```
/// // "Open in Finder" on macOS.
/// const OPEN: &str = stencil_platform::in_file_manager!("Open");
/// ```
#[macro_export]
macro_rules! in_file_manager {
	($action:literal) => {
		if cfg!(target_os = "macos") {
			concat!($action, " in Finder")
		} else if cfg!(windows) {
			concat!($action, " in File Explorer")
		} else {
			concat!($action, " in File Manager")
		}
	};
}

/// The label of the action that shows a file selected in the system's file
/// manager (`Host::reveal_path`): "Reveal in Finder" on macOS
/// ([`in_file_manager!`](crate::in_file_manager)).
pub const REVEAL: &str = in_file_manager!("Reveal");

/// The localized label of the action that selects a file in the system's
/// file manager ([`Host::reveal_path`]).
pub fn reveal_label() -> Cow<'static, str> {
	if cfg!(target_os = "macos") {
		tr!("file_manager.reveal_mac")
	} else if cfg!(windows) {
		tr!("file_manager.reveal_windows")
	} else {
		tr!("file_manager.reveal_other")
	}
}

/// A localized label such as “Open in Finder”, with `action` already localized.
pub fn in_file_manager_label(action: &str) -> String {
	if cfg!(target_os = "macos") {
		tr!("file_manager.action_mac", action = action)
	} else if cfg!(windows) {
		tr!("file_manager.action_windows", action = action)
	} else {
		tr!("file_manager.action_other", action = action)
	}
}

/// Why a host service did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostError {
	/// The platform (or this build of the app, e.g. an unbundled macOS
	/// binary for notifications) lacks the service.
	Unsupported,
	/// The system refused; its message.
	Failed(String),
	/// A secret store is locked and was not unlocked (its prompt dismissed,
	/// never shown or left unanswered), or it denied access; its message. A
	/// read failing so found the item: it exists, unlike after
	/// [`Self::Failed`].
	Locked(String),
}

impl fmt::Display for HostError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Unsupported => f.write_str(&tr!("system.unsupported")),
			Self::Failed(message) | Self::Locked(message) => f.write_str(message),
		}
	}
}

impl std::error::Error for HostError {}

/// A default-app launch or file manager reveal without a window owner.
/// [`Self::open`] blocks, so a worker can report the actual result without
/// borrowing a [`Host`].
#[cfg(any(target_os = "macos", windows))]
#[derive(Clone, Copy, Debug)]
pub enum OpenTarget<'a> {
	/// An external URL, not a path or command.
	Url(&'a str),
	/// A file or directory.
	Path(&'a std::path::Path),
	/// A file or directory to show selected in the file manager.
	Reveal(&'a std::path::Path),
}

/// The tactile feedback an app designs against, named for what happened
/// rather than how it feels (`UIKit`'s feedback generators are the
/// reference). Each host plays its closest public equivalent:
///
/// | Feedback | iOS | Android (`HapticFeedbackConstants`) | macOS (`NSHapticFeedbackPattern`) |
/// |---|---|---|---|
/// | [`Selection`](Self::Selection) | `UISelectionFeedbackGenerator` | `SEGMENT_TICK` (API 34+), else `CLOCK_TICK` | `LevelChange` |
/// | [`ImpactLight`](Self::ImpactLight) | `UIImpactFeedbackGenerator` `.light` | `CONTEXT_CLICK` | `Alignment` |
/// | [`ImpactMedium`](Self::ImpactMedium) | `.medium` | `VIRTUAL_KEY` | `Alignment` |
/// | [`ImpactHeavy`](Self::ImpactHeavy) | `.heavy` | `LONG_PRESS` | `Alignment` |
/// | [`ImpactSoft`](Self::ImpactSoft) | `.soft` | `CONTEXT_CLICK` | `Alignment` |
/// | [`ImpactRigid`](Self::ImpactRigid) | `.rigid` | `VIRTUAL_KEY` | `Alignment` |
/// | [`Success`](Self::Success) | `UINotificationFeedbackGenerator` `.success` | `CONFIRM` (API 30+), else `VIRTUAL_KEY` | `Generic` |
/// | [`Warning`](Self::Warning) | `.warning` | `LONG_PRESS` | `Generic` |
/// | [`Error`](Self::Error) | `.error` | `REJECT` (API 30+), else `LONG_PRESS` | `Generic` |
///
/// Android has fewer weights than iOS: soft folds into light and rigid into
/// medium. Windows, Linux and the web have no backend.
///
/// One per meaningful moment: a value stepping, a drag snapping or crossing
/// a threshold, an action's outcome; never continuous (scrolling, typing).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HapticFeedback {
	/// A discrete value changed: a picker, segment or slider stepped to the
	/// next choice.
	Selection,
	/// A small, light element collided with something: a light snap.
	ImpactLight,
	/// A medium collision: something snapped into place or crossed a
	/// threshold.
	ImpactMedium,
	/// A heavy collision: a large element landed, a commit threshold.
	ImpactHeavy,
	/// A collision between soft, flexible objects: a damped detent.
	ImpactSoft,
	/// A collision between rigid objects: a crisp detent.
	ImpactRigid,
	/// An action succeeded.
	Success,
	/// An action needs attention (it partly succeeded or was refused
	/// softly).
	Warning,
	/// An action failed.
	Error,
}

impl HapticFeedback {
	/// Stable name used by system request logs and inspection.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Selection => "selection",
			Self::ImpactLight => "impact-light",
			Self::ImpactMedium => "impact-medium",
			Self::ImpactHeavy => "impact-heavy",
			Self::ImpactSoft => "impact-soft",
			Self::ImpactRigid => "impact-rigid",
			Self::Success => "success",
			Self::Warning => "warning",
			Self::Error => "error",
		}
	}
}

/// What the feedback backend can truthfully report without playing anything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HapticCapability {
	/// There is no haptic backend, or the hardware has no haptic actuator
	/// (an iPad, the iOS simulator, an Android device without a vibrator).
	Unsupported,
	/// The backend accepts requests but cannot tell whether hardware will
	/// play them: macOS (AppKit has no hardware or delivery query; feedback
	/// needs a Force Touch trackpad and the user's trackpad setting), or a
	/// phone whose hardware query failed. This is not verified support.
	Unverified,
	/// The hardware reports a haptic actuator (iOS `CoreHaptics`'
	/// `supportsHaptics`, Android's `Vibrator.hasVibrator`). The system may
	/// still mute a request: the user's system or touch-feedback setting, Low
	/// Power Mode, or the camera recording.
	Available,
	/// A document not attached to a host; headless scenarios supply replies.
	#[default]
	Simulated,
}

impl HapticCapability {
	/// Stable name used by system inspection.
	pub const fn name(self) -> &'static str {
		match self {
			Self::Unsupported => "unsupported",
			Self::Unverified => "unverified",
			Self::Available => "available",
			Self::Simulated => "simulated",
		}
	}
}

/// The strongest acknowledgement the public haptic APIs can provide: none
/// of them reports physical delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HapticOutcome {
	/// Submitted to the system, not proof that hardware produced feedback.
	Submitted,
}

/// macOS (AppKit's three trackpad patterns) and the hosts without haptics;
/// the iOS and Android hosts define their own.
#[cfg(hosts)]
impl crate::Host {
	/// Reports backend capability without triggering haptics. AppKit cannot
	/// detect unavailable hardware through its public feedback API; other
	/// backends explicitly report unsupported, never simulated success.
	pub const fn haptic_capability(&self) -> HapticCapability {
		#[cfg(target_os = "macos")]
		{
			HapticCapability::Unverified
		}
		#[cfg(not(target_os = "macos"))]
		{
			HapticCapability::Unsupported
		}
	}

	/// Requests a semantic haptic (see [`HapticFeedback`] for what each
	/// plays). AppKit honors the user's trackpad feedback settings; this does
	/// not mutate preferences or play a sound.
	///
	/// # Errors
	/// [`HostError::Unsupported`] on backends without haptics.
	/// AppKit exposes neither a hardware-availability query nor a delivery
	/// result: its acknowledgement means submitted, not physically delivered.
	#[cfg_attr(
		not(target_os = "macos"),
		expect(
			clippy::missing_const_for_fn,
			reason = "the macOS body calls AppKit; one signature for every host"
		)
	)]
	pub fn haptic(&mut self, feedback: HapticFeedback) -> Result<HapticOutcome, HostError> {
		#[cfg(target_os = "macos")]
		{
			use objc2_app_kit::{
				NSHapticFeedbackManager, NSHapticFeedbackPattern, NSHapticFeedbackPerformanceTime,
				NSHapticFeedbackPerformer,
			};
			let pattern = match feedback {
				HapticFeedback::Selection => NSHapticFeedbackPattern::LevelChange,
				HapticFeedback::ImpactLight
				| HapticFeedback::ImpactMedium
				| HapticFeedback::ImpactHeavy
				| HapticFeedback::ImpactSoft
				| HapticFeedback::ImpactRigid => NSHapticFeedbackPattern::Alignment,
				HapticFeedback::Success | HapticFeedback::Warning | HapticFeedback::Error => {
					NSHapticFeedbackPattern::Generic
				},
			};
			NSHapticFeedbackManager::defaultPerformer().performFeedbackPattern_performanceTime(
				pattern,
				NSHapticFeedbackPerformanceTime::Default,
			);
			Ok(HapticOutcome::Submitted)
		}
		#[cfg(not(target_os = "macos"))]
		{
			let _ = feedback;
			Err(HostError::Unsupported)
		}
	}
}

/// A system notification (Notification Center, Windows toasts, the web
/// Notification API). Posting one with the same [`id`](Self::id) replaces
/// it.
#[cfg(feature = "notifications")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
	/// App-chosen identity: reported when clicked, used to replace or
	/// remove it.
	pub id:       String,
	/// Bold first line.
	pub title:    String,
	/// Second line (macOS).
	pub subtitle: Option<String>,
	/// Body text.
	pub body:     String,
	/// Its buttons (macOS, iOS, Android, Windows, Linux).
	pub actions:  Vec<NotificationAction>,
	/// Posts without a sound.
	pub silent:   bool,
	/// The category it is filed under (Android; ignored elsewhere).
	pub channel:  Option<NotificationChannel>,
}

/// A button on a notification.
///
/// Lets the user answer what the notification asks without opening the app;
/// pressing it arrives as
/// [`Event::NotificationClicked`](crate::Event::NotificationClicked) with
/// its [`id`](Self::id).
#[cfg(feature = "notifications")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationAction {
	/// App-chosen identity, reported when the button is pressed.
	pub id:     String,
	/// The button's text.
	pub label:  String,
	/// The device must be unlocked before the action is delivered, so an
	/// answer with consequences cannot be given from a lock screen by
	/// whoever holds the device (macOS, iOS and Android; ignored on Windows,
	/// Linux and the web, which have no such notion).
	pub unlock: bool,
}

/// The user-visible category a notification belongs to (an Android channel;
/// ignored elsewhere).
///
/// Android lets the user silence or restyle each channel in the system
/// settings, so notifications of different urgency need different ones.
#[cfg(feature = "notifications")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationChannel {
	/// Stable identity: the system keeps the user's choices under it.
	pub id:     String,
	/// The name the system settings show.
	pub name:   String,
	/// Interrupts (heads-up, sound) rather than arriving quietly.
	pub urgent: bool,
}

/// The system service that delivers remote notifications to this device.
///
/// A server that pushes to the device must know which service issued its
/// [`PushToken`], and for Apple's which of its two environments.
#[cfg(feature = "notifications")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PushService {
	/// Apple Push Notification service.
	Apns {
		/// The development environment (a build signed for development);
		/// production otherwise. A token works only in its own.
		sandbox: bool,
	},
	/// Firebase Cloud Messaging (Android).
	Fcm,
}

/// This device's address at its push service, the answer to
/// [`Host::register_push`](crate::Host::register_push)
/// ([`Event::PushToken`](crate::Event::PushToken)).
///
/// The app hands it to the server that pushes to it; the system may replace
/// it at any time.
#[cfg(feature = "notifications")]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PushToken {
	/// The service that issued it.
	pub service: PushService,
	/// APNs: the device token as lowercase hex. FCM: the registration
	/// token.
	pub token:   String,
}

/// A key the notification extension (iOS) or messaging service (Android)
/// opens pushed payloads with
/// ([`Host::set_push_keys`](crate::Host::set_push_keys)).
///
/// Pushed text is sealed end to end, and the code that shows it runs while
/// the app does not, so the app leaves the keys where that code reads them.
#[cfg(feature = "notifications")]
#[derive(Clone, PartialEq, Eq)]
pub struct PushKey {
	/// The grant whose payloads the key opens.
	pub grant: String,
	/// The AES-256-GCM key.
	pub key:   [u8; 32],
	/// The sender's name, shown as the notification's subtitle.
	pub host:  String,
}

#[cfg(feature = "notifications")]
impl std::fmt::Debug for PushKey {
	/// Leaves the key out, so it cannot reach a log.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("PushKey")
			.field("grant", &self.grant)
			.field("host", &self.host)
			.finish_non_exhaustive()
	}
}

/// One sender's live surface: an iOS Live Activity (Lock Screen and Dynamic
/// Island), an Android ongoing notification
/// ([`Host::live_activity`](crate::Host::live_activity)).
///
/// It stays in sight while something goes on that the user follows without
/// opening the app, and a push can update it while the app does not run.
#[cfg(feature = "notifications")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveActivity {
	/// Stable identity: the push grant it is for. Showing one with the id
	/// of a running one updates it.
	pub id:      String,
	/// What it shows, as the JSON its view decodes (the same shape a push
	/// carries).
	pub state:   String,
	/// Lights the screen and alerts the user (iOS expands the Dynamic
	/// Island, Android notifies again) instead of updating quietly.
	pub alert:   bool,
	/// Seconds until the view may call itself stale; 0: never.
	pub stale_s: u32,
}

/// When an ended live surface leaves the screen
/// ([`Host::end_live_activity`](crate::Host::end_live_activity)).
#[cfg(feature = "notifications")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveActivityEnd {
	/// At once.
	Now,
	/// After this many seconds, showing its final state until then.
	After(u32),
}

/// Why a live surface was not shown
/// ([`Host::live_activity`](crate::Host::live_activity)).
#[cfg(feature = "notifications")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveActivityError {
	/// The system has none (a desktop, the web, iOS before 17.2).
	Unsupported,
	/// The user turned them off for the app.
	Disabled,
	/// The app is not in front, where the system starts none.
	Background,
	/// The state is not what the view decodes.
	State,
	/// The system refused for a reason of its own.
	System,
}

#[cfg(feature = "notifications")]
impl fmt::Display for LiveActivityError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let key = match self {
			Self::Unsupported => "live_activity.unsupported",
			Self::Disabled => "live_activity.disabled",
			Self::Background => "live_activity.background",
			Self::State => "live_activity.invalid_state",
			Self::System => "live_activity.refused",
		};
		f.write_str(&tr!(key))
	}
}

#[cfg(feature = "notifications")]
impl std::error::Error for LiveActivityError {}

/// The Dock or taskbar icon's progress indicator.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Progress {
	/// No indicator.
	#[default]
	None,
	/// Determinate, `0.0..=1.0`.
	Normal(f64),
	/// Busy without a known amount.
	Indeterminate,
	/// Stopped by an error, at the given fraction (red on Windows).
	Error(f64),
	/// Paused at the given fraction (yellow on Windows).
	Paused(f64),
}

/// A power, session or memory change ([`Event::Power`](crate::Event::Power)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PowerEvent {
	/// The system is going to sleep.
	Suspend,
	/// The system woke up.
	Resume,
	/// The displays woke from sleep, the system with them or alone (macOS
	/// display sleep).
	DisplayWake,
	/// The session was locked (screen lock, fast user switch away).
	Lock,
	/// The session was unlocked.
	Unlock,
	/// The system is short of memory and ends apps that keep holding on
	/// (iOS's memory warning, Android's `onLowMemory` and `onTrimMemory`
	/// while running low or in the background): what can be made again
	/// should go.
	LowMemory,
}

/// Where a phone app is for its user
/// ([`Event::AppPhase`](crate::Event::AppPhase)).
///
/// A phone has one window whose focus says nothing about the app having
/// left the screen, so an app that must know whether its user is looking
/// (to notify them instead) follows this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AppPhase {
	/// On screen and receiving input.
	Active,
	/// On screen but interrupted (the app switcher, a system sheet, a call).
	Inactive,
	/// Off screen; the system may suspend the process soon.
	Background,
}

/// What [`Host::prevent_sleep`](crate::Host::prevent_sleep) keeps awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeepAwake {
	/// The system (the display may still sleep).
	System,
	/// The system and the display.
	Display,
}

/// A connected display.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Display {
	/// Frame in screen points (top-left origin of the primary display).
	pub frame:     Rect,
	/// Usable area without menu bar, Dock or taskbar.
	pub work_area: Rect,
	/// Device pixels per point.
	pub scale:     f64,
	/// Holds the menu bar / is the primary monitor.
	pub primary:   bool,
}

/// The location kept for a desktop window across launches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAnchor {
	/// The frame's top-left in screen points; also used by older Windows saves.
	ScreenPoints((i32, i32)),
	/// A Windows outer frame `[left, top, width, height]` in virtual-screen
	/// pixels.
	WindowsPixels([i32; 4]),
}

impl Display {
	/// Whether the work area exposes enough of a window's title bar to drag it.
	/// `frame` is in the same screen-point space as the display;
	/// `window_point` is how many of the display's points one of the window's
	/// own measures (1 unless they scale differently).
	pub fn shows_window_grip(&self, frame: DRect, window_point: f64) -> bool {
		let area = self.work_area.as_drect();
		// Below the invisible resize border, with enough room to grab.
		let grip_y = frame.y + 16.0 * window_point;
		let width = (frame.x + frame.w).min(area.x + area.w) - frame.x.max(area.x);
		(area.y..area.y + area.h).contains(&grip_y) && width >= 64.0 * window_point
	}
}

/// The host's clipboard: [`Host::clipboard_text`], [`Host::clipboard`],
/// [`Host::clipboard_types`] and [`Host::clipboard_flavors`]. On desktops a
/// paste reads it on a worker ([`Host::clipboard_reader`]).
impl Clipboard for Host {
	fn text(&self) -> Option<String> {
		self.clipboard_text()
	}

	fn data(&self) -> ClipboardData {
		self.clipboard()
	}

	fn data_undecoded(&self) -> ClipboardData {
		self.clipboard_undecoded()
	}

	fn types(&self) -> Vec<String> {
		self.clipboard_types()
	}

	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		self.clipboard_flavors(types)
	}

	#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
	fn detach(&self) -> Option<Box<dyn Clipboard + Send>> {
		Some(self.clipboard_reader())
	}
}

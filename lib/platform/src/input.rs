//! Events delivered to [`App::event`](crate::App::event), shared by every
//! host, in the vocabulary of `stencil-input`.

use std::path::PathBuf;

use stencil_color::Rgba;
use stencil_input::{
	Code, DragData, DragKinds, DragOps, DropOp, EditCommand, Key, Modifiers, PencilAction,
	PencilGesture, Pointer, PointerButton, ScrollPhase, SwipeDirection,
};

use crate::{Accelerator, AppPhase, DialogId, DialogResult, PowerEvent, Rect, Vec2};
#[cfg(feature = "webview")]
use crate::{WebViewEvent, WebViewId};

/// The active keyboard layout's input source id (`com.apple.keylayout.US`,
/// …), read from Text Input Sources on every call. `None` off macOS and off
/// the main thread, which the API requires.
#[cfg_attr(
	not(target_os = "macos"),
	expect(clippy::missing_const_for_fn, reason = "the macOS body reads Text Input Sources")
)]
pub fn keyboard_layout() -> Option<String> {
	#[cfg(target_os = "macos")]
	{
		crate::mac::keyboard_layout()
	}
	#[cfg(not(target_os = "macos"))]
	{
		None
	}
}

/// Where a pointer will probably be, beside the move being delivered: one
/// of [`Host::predicted`](crate::Host::predicted)'s samples (DOM
/// `PointerEvent.getPredictedEvents()`; iOS `predictedTouchesForTouch:`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerSample {
	/// Position in view points.
	pub pos:      Vec2,
	/// Normalized pressure `0..=1`, as [`Pointer::pressure`].
	pub pressure: f32,
	/// Pen tilt from vertical in degrees, as [`Pointer::tilt`].
	pub tilt:     Vec2,
	/// When, in seconds on [`Host::now`](crate::Host::now)'s clock (like
	/// [`Host::event_time`](crate::Host::event_time)).
	pub time:     f64,
}

/// Input and environment notifications delivered to
/// [`App::event`](crate::App::event). Positions are in view points with a
/// top-left origin.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
	/// A mouse button went down, or a pen or finger touched the surface
	/// (reported as [`PointerButton::Primary`]).
	PointerDown {
		/// Pointer position.
		pos:     Vec2,
		/// Button pressed.
		button:  PointerButton,
		/// Click count (1 single, 2 double, …): AppKit's, or counted by the
		/// web host with AppKit's default interval.
		clicks:  u32,
		/// Which pointer, and its contact details.
		pointer: Pointer,
		/// Modifier state.
		mods:    Modifiers,
	},
	/// A mouse button was released, or a pen or finger lifted.
	PointerUp {
		/// Pointer position.
		pos:     Vec2,
		/// Button released.
		button:  PointerButton,
		/// Which pointer, and its contact details.
		pointer: Pointer,
		/// Modifier state.
		mods:    Modifiers,
	},
	/// The pointer moved (hover or drag; a touch only moves while down).
	PointerMove {
		/// Pointer position.
		pos:     Vec2,
		/// Any mouse button is currently held (a pen or finger in contact).
		pressed: bool,
		/// Which pointer, and its contact details.
		pointer: Pointer,
		/// Modifier state.
		mods:    Modifiers,
	},
	/// The system took pen or touch contact `id` away (DOM `pointercancel`:
	/// an OS gesture, palm rejection, capture lost); no `PointerUp` follows.
	PointerCancel {
		/// The canceled [`Pointer::id`].
		id: u32,
	},
	/// The pointer left the view.
	PointerLeave,
	/// The mouse moved while the pointer is locked
	/// ([`Host::set_pointer_lock`](crate::Host::set_pointer_lock)): how far,
	/// in view points (as the pointer would have moved, acceleration
	/// included). Locked, the pointer stays hidden where it was and sends no
	/// [`Event::PointerMove`]; presses, releases and scrolls still come,
	/// at that place.
	PointerDelta {
		/// Horizontal travel (positive: right).
		dx:   f64,
		/// Vertical travel (positive: down).
		dy:   f64,
		/// Modifier state.
		mods: Modifiers,
	},
	/// The system ended the pointer lock (the window lost focus, the user
	/// pressed the browser's Escape, the compositor let go): the pointer
	/// moves and shows again.
	PointerUnlocked,
	/// Wheel or trackpad scroll, in points, DOM `WheelEvent` sign convention:
	/// positive `dy` scrolls toward the end (content moves up). Non-precise
	/// wheel line deltas are multiplied by 40 like Chrome.
	Scroll {
		/// Pointer position.
		pos:      Vec2,
		/// Horizontal delta.
		dx:       f64,
		/// Vertical delta.
		dy:       f64,
		/// Pixel-precise (trackpad / Magic Mouse) deltas.
		precise:  bool,
		/// Finger phase.
		phase:    ScrollPhase,
		/// Momentum (inertia) phase.
		momentum: ScrollPhase,
		/// Modifier state.
		mods:     Modifiers,
	},
	/// Trackpad pinch; `delta` is the `NSEvent.magnification` increment (on
	/// the web and Windows, derived from Ctrl+wheel, which browsers and
	/// precision touchpads report pinches as; without phases on the web and
	/// before Windows 11 24H2).
	Magnify {
		/// Pointer position.
		pos:   Vec2,
		/// Scale increment (0.1 = +10%).
		delta: f64,
		/// Gesture phase (`None`: a phaseless Ctrl+wheel step).
		phase: ScrollPhase,
	},
	/// Trackpad two-finger rotation (`rotateWithEvent:`).
	Rotate {
		/// Pointer position.
		pos:     Vec2,
		/// Rotation increment in degrees, positive clockwise on screen.
		degrees: f64,
		/// Gesture phase.
		phase:   ScrollPhase,
	},
	/// Trackpad two-finger double tap (`smartMagnifyWithEvent:`): zoom to
	/// or out of the content under the pointer.
	SmartMagnify {
		/// Pointer position.
		pos: Vec2,
	},
	/// Discrete trackpad swipe (`swipeWithEvent:`: three-finger swipes when
	/// the user set "swipe between pages" to them). Interactive two-finger
	/// navigation swipes arrive as horizontal [`Event::Scroll`] gestures the
	/// document turns into swipes itself.
	Swipe {
		/// Pointer position.
		pos:       Vec2,
		/// The way the fingers moved.
		direction: SwipeDirection,
	},
	/// Three fingers moving together on the trackpad (macOS: tracked from
	/// its `NSTouch`es), for gestures that follow the fingers: `Began` with
	/// no travel when the third finger lands, `Changed` steps, then `Ended`
	/// when one lifts or `Canceled` when a fourth lands, the system takes
	/// the touches or a mouse button goes down (three-finger drag: the
	/// fingers then move the pointer, and no swipe starts while one is down).
	FingerSwipe {
		/// Pointer position.
		pos:   Vec2,
		/// This step's travel across the trackpad in points (positive: the
		/// fingers moved right).
		dx:    f64,
		/// This step's travel in points (positive: the fingers moved down,
		/// toward the user).
		dy:    f64,
		/// Gesture phase.
		phase: ScrollPhase,
	},
	/// Force Touch trackpad pressure (`pressureChangeWithEvent:`) while the
	/// primary button is down: `stage` 1 is a click, 2 a force click.
	Pressure {
		/// Pointer position.
		pos:      Vec2,
		/// Pressure stage: 0 released, 1 click, 2 force click.
		stage:    u8,
		/// Pressure within the stage, `0..=1`.
		pressure: f32,
	},
	/// An Apple Pencil gesture (iOS `UIPencilInteraction`): a double tap on
	/// its side, or a squeeze of Apple Pencil Pro, with the action the user
	/// prefers for it.
	Pencil {
		/// What the user did.
		gesture:   PencilGesture,
		/// A squeeze's phase (`Began`, `Changed`, `Ended`, `Canceled`);
		/// `None` for a double tap.
		phase:     ScrollPhase,
		/// What the user chose the gesture to do in Settings.
		preferred: PencilAction,
		/// Where the Pencil hovered over the view when it happened (Apple
		/// Pencil hover), when the system knows.
		pos:       Option<Vec2>,
	},
	/// A completed system Back gesture or navigation-button press (Android).
	/// Unlike Escape, this is app navigation, not a key for a focused program.
	/// Returning false lets the host offer its usual dismissal fallback.
	Back,
	/// The menu bar left the key press the app held for it
	/// (`Host::hold_key`, macOS): delivered right after that press's
	/// [`Event::Key`], for the app to act on it.
	KeyUnclaimed,
	/// Raw key transition, delivered before text input and menus.
	Key {
		/// Logical key.
		key:       Key,
		/// The physical key (the key at that position of a US keyboard,
		/// whatever the layout); [`Code::Unidentified`] when the host cannot
		/// name it.
		code:      Code,
		/// What the key types with no modifier held on the active layout
		/// (`characters(byApplyingModifiers: [])`: `2` for the key whose
		/// Shift types `@` or `'`); `None` when it types no character (named,
		/// function and modifier keys) or the host cannot tell.
		unshifted: Option<char>,
		/// `NSEvent.characters` (empty for modifier-only transitions).
		chars:     String,
		/// Modifier state.
		mods:      Modifiers,
		/// Auto-repeat.
		repeat:    bool,
		/// `true` for key down, `false` for key up.
		down:      bool,
	},
	/// Committed text (typing or IME commit) for the focused text field.
	Text(String),
	/// Replace a committed suffix immediately before the caret. Return
	/// false for clients that take Backspace keys and ordinary text.
	ReplaceText {
		/// Expected text before the caret.
		suffix: String,
		/// New committed text.
		text:   String,
	},
	/// IME composition (marked) text; empty `text` ends the composition.
	/// `cursor` is the IME's selected range as UTF-8 byte offsets into `text`.
	Preedit {
		/// Marked text.
		text:   String,
		/// Selected byte range inside `text`.
		cursor: Option<(usize, usize)>,
	},
	/// Editing command from key bindings or the Edit menu.
	Command(EditCommand),
	/// The text system moved the focused text field's selection (Apple
	/// Pencil selecting words, or picking the range its next
	/// [`Event::Text`] replaces): byte offsets into the
	/// [`TextField::text`](crate::TextField::text) it last got.
	SelectText {
		/// Where the selection starts.
		anchor: usize,
		/// Where it ends (the caret).
		focus:  usize,
	},
	/// The system asks which text fields in `rect` (view points) take
	/// handwriting (Apple Pencil about to write there): answer with
	/// [`Host::set_text_fields`](crate::Host::set_text_fields) while
	/// handling it; no answer means none, and the pencil stays a pointer.
	FindTextFields {
		/// Where the pencil is.
		rect: Rect,
	},
	/// The system's text interaction is about to take a touch at `at` (view
	/// points), inside the focused text field's box: consume the event when
	/// the touch lands on the field. Unconsumed, something lies over the field
	/// there (a menu), and the touch stays a pointer.
	TouchTextField {
		/// Where the touch is.
		at: Vec2,
	},
	/// The user started writing in text field `id` (from the last answer to
	/// [`Event::FindTextFields`]): focus it, its caret nearest `at` unless it
	/// already had focus. The text follows as [`Event::Text`].
	FocusTextField {
		/// The field's [`TextFieldFrame::id`](crate::TextFieldFrame::id).
		id: u64,
		/// Where the writing started, view points.
		at: Vec2,
	},
	/// The window became (`true`) or stopped being (`false`) key; on the web,
	/// the canvas gained or lost keyboard focus.
	WindowFocus(bool),
	/// The window will enter (`true`) or exit (`false`) full screen; on the
	/// web, the canvas became or stopped being the fullscreen element.
	Fullscreen(bool),
	/// The window left the screen: covered, minimized or its app hidden. No
	/// frame may run until it is back (a display link stops with it), so
	/// what a frame would let go of goes now.
	#[cfg(target_os = "macos")]
	OutOfSight,
	/// The system is short of memory: the window lets go of the GPU caches it
	/// can make again. Not [`PowerEvent::LowMemory`](crate::PowerEvent), which
	/// asks apps to drop views: macOS swaps rather than ending apps, and warns
	/// often.
	#[cfg(target_os = "macos")]
	MemoryPressure,
	/// The browser's preferred languages changed (`languagechange`).
	#[cfg(target_arch = "wasm32")]
	LanguagesChanged,
	/// The effective appearance (web: `prefers-color-scheme`) changed.
	Appearance {
		/// Dark Aqua (web: the dark color scheme) is in effect.
		dark: bool,
	},
	/// The Reduce Motion accessibility setting changed.
	ReduceMotion(bool),
	/// The Reduce Transparency accessibility setting changed (requires
	/// `reduce-transparency`).
	#[cfg(feature = "reduce-transparency")]
	ReduceTransparency(bool),
	/// The Increase Contrast accessibility setting changed.
	IncreaseContrast(bool),
	/// The Differentiate Without Color accessibility setting changed.
	DifferentiateWithoutColor(bool),
	/// A Windows device with an integrated touchscreen entered or left tablet
	/// posture.
	TabletPosture(bool),
	/// The window's frame origin changed (macOS `windowDidMove:`).
	WindowMoved,
	/// The user asked to close the window: the compositor's close button or
	/// shortcut, or the Close role (Linux), the close button or `performClose:`
	/// (macOS `windowShouldClose:`), the close button, Alt+F4, the taskbar's
	/// Close window or the Close role (Windows `WM_CLOSE`). Unconsumed, the
	/// window closes after the event; consume it to keep the window open. The
	/// other hosts close their windows without asking.
	CloseRequested,
	/// The system asked the app to quit (macOS: the app menu's or the Dock's
	/// Quit, a script, logging out, restarting or shutting down). Each window
	/// is asked, the front one first, until one consumes it; the app ends when
	/// none does. The one that does answers with [`Host::quit`](crate::Host::quit)
	/// or `Host::cancel_quit`, now or later: a logout, restart or shutdown
	/// waits for it.
	QuitRequested,
	/// A menu [`Action`](crate::Action) was chosen (from the window's menu
	/// bar, a context menu, the Dock or tray menu, or by its accelerator):
	/// its [`id`](crate::Action::id).
	Menu(String),
	/// The context menu opened by
	/// [`Host::popup_menu`](crate::Host::popup_menu) closed, after its
	/// [`Event::Menu`] when an item was chosen.
	MenuClosed,
	/// The window's tray icon was clicked ([`Tray`](crate::Tray): any click
	/// without a menu; on Windows, a left click).
	#[cfg(feature = "tray")]
	TrayClick,
	/// An assistive technology started (`true`) or stopped (`false`) reading
	/// the window. While active, the app keeps the window's accessibility
	/// tree current through
	/// [`Host::update_accessibility`](crate::Host::update_accessibility);
	/// the first update after activation must be a complete tree.
	AccessibilityActive(bool),
	/// A client is about to read the window's accessibility tree (macOS):
	/// push what changed since the last update through
	/// [`Host::update_accessibility`](crate::Host::update_accessibility)
	/// before returning, so the read sees the window as it is. Between reads
	/// the host asks for updates every frame only briefly
	/// ([`Host::accessibility_active`](crate::Host::accessibility_active)).
	AccessibilityRead {
		/// The platform holds no tree of the app's yet: send a complete one.
		full:         bool,
		/// The client only asked for the focused element (`AXFocusedUIElement`),
		/// so the app may send just the ancestor chain to the focused element
		/// without hydrating the full tree or keeping per-frame updates active.
		focused_only: bool,
	},
	/// An assistive technology asked for an action on a node of the window's
	/// accessibility tree (press, focus, scroll, set value, …).
	AccessibilityAction(accesskit::ActionRequest),
	/// A system drag (files, text or URLs from another app, or this app's own
	/// [`Host::start_drag`](crate::Host::start_drag)) entered the view.
	/// Answer with [`Host::set_drop_operation`](crate::Host::set_drop_operation)
	/// while handling it; no answer rejects the drag here.
	DragEnter {
		/// Pointer position.
		pos:     Vec2,
		/// What the drag carries.
		kinds:   DragKinds,
		/// Operations the source allows.
		allowed: DragOps,
		/// Modifier state (⌥ asks for a copy, ⌘ a move, ⌥⌘ a link on macOS).
		mods:    Modifiers,
	},
	/// The drag moved over the view or its modifiers changed; answer as for
	/// [`Event::DragEnter`].
	DragOver {
		/// Pointer position.
		pos:     Vec2,
		/// Operations the source allows.
		allowed: DragOps,
		/// Modifier state.
		mods:    Modifiers,
	},
	/// The drag left the view or was canceled over it.
	DragLeave,
	/// The drag was dropped on the view with the operation last accepted.
	Drop {
		/// Pointer position.
		pos:  Vec2,
		/// What was dropped.
		data: DragData,
		/// The accepted operation.
		op:   DropOp,
	},
	/// A drag started with [`Host::start_drag`](crate::Host::start_drag)
	/// ended: the operation the target performed, `None` when it was
	/// canceled or rejected.
	DragEnded(Option<DropOp>),
	/// A dialog opened by this window closed with its answer.
	Dialog {
		/// The id its `Host` call returned.
		id:     DialogId,
		/// The answer.
		result: DialogResult,
	},
	/// A notification this window posted was clicked.
	#[cfg(feature = "notifications")]
	NotificationClicked {
		/// Its [`Notification::id`](crate::Notification::id).
		id:     String,
		/// The action button's id, `None` for the notification itself.
		action: Option<String>,
	},
	/// The device's push token, or why it has none: the answer to
	/// [`Host::register_push`](crate::Host::register_push), and again
	/// whenever the system replaces the token (iOS and Android; never sent
	/// on a desktop or the web).
	#[cfg(feature = "notifications")]
	PushToken(Result<crate::PushToken, String>),
	/// A push token of a live surface
	/// ([`Host::live_activity`](crate::Host::live_activity)), which a server
	/// updates it through while the app does not run (iOS; never sent
	/// elsewhere).
	#[cfg(feature = "notifications")]
	LiveActivityToken {
		/// The surface's [`LiveActivity::id`](crate::LiveActivity::id);
		/// `None`: the token that starts one by push.
		id:    Option<String>,
		/// The token as lowercase hex; `None`: it is gone (the surface
		/// ended, or the system starts none by push any more).
		token: Option<String>,
	},
	/// A button on a live surface was pressed. The system may have launched
	/// the app in the background just to deliver it.
	#[cfg(feature = "notifications")]
	LiveActivityAnswer {
		/// The surface's [`LiveActivity::id`](crate::LiveActivity::id).
		id:     String,
		/// The question the button answers, as the surface's state named
		/// it.
		ask:    String,
		/// The answer the button stands for.
		answer: String,
	},
	/// The system asked the app to open files (Finder "Open With", files
	/// dropped on the Dock icon, file associations on macOS); delivered to
	/// the key (or first) window.
	OpenFiles(Vec<PathBuf>),
	/// The system asked the app to open a URL of a scheme it registered
	/// (macOS `CFBundleURLTypes`); delivered to the key (or first) window.
	OpenUrl(String),
	/// Another app shared this with this one through the system's share
	/// sheet: Android's `ACTION_SEND` / `ACTION_SEND_MULTIPLE`, or what the
	/// app's iOS share extension left in its app group's inbox. Links arrive
	/// in its text. Each file is a copy in the app's own temporary storage,
	/// the app's to read and leave; a later share clears the ones over a day
	/// old. Delivered to the key (or first) window.
	Received(crate::ShareData),
	/// Another launch of the app handed over its command line
	/// ([`single_instance`](crate::single_instance)); delivered to the key
	/// (or first) window.
	SecondInstance {
		/// Its arguments, without the program name.
		args: Vec<String>,
		/// Its working directory.
		cwd:  PathBuf,
	},
	/// A global shortcut this window registered was pressed.
	GlobalShortcut(Accelerator),
	/// The user typed or scrolled anywhere on the system while this window
	/// had the global input monitor on (`Host::set_input_monitor`).
	#[cfg(feature = "global-input")]
	GlobalInput(crate::GlobalInput),
	/// The system slept, woke, locked or unlocked; delivered to every window.
	Power(PowerEvent),
	/// A phone app became active, was interrupted or left the screen (iOS
	/// scene and Android activity lifecycle; never sent on a desktop).
	AppPhase(AppPhase),
	/// The system accent color changed (straight-alpha sRGB); delivered to
	/// every window.
	AccentColor(Rgba),
	/// Displays were connected, removed, rearranged or rescaled; delivered to
	/// every window.
	DisplaysChanged,
	/// A share started by [`Host::share`](crate::Host::share) or a
	/// [`MenuItem::Share`](crate::MenuItem::Share) row ended: the service
	/// that shared (`com.apple.share.Mail.compose`, `Messages`, …; the web
	/// and Windows report `share`), `None` when canceled or failed. On iOS a
	/// canceled or failed activity sends nothing, and if the sheet closed with
	/// it, this event never arrives.
	#[cfg(feature = "share")]
	ShareFinished(Option<String>),
	/// A runtime app icon switch requested through
	/// [`Host::set_app_icon`](crate::Host::set_app_icon) finished. iOS reports
	/// every switch, Android only a refused one; elsewhere a switch takes
	/// effect at once and this event never arrives.
	AppIconFinished {
		/// Active alternate icon name reported by the platform (`None`:
		/// primary bundled icon).
		active: Option<String>,
		/// Failure reason when the platform rejected the switch.
		error:  Option<String>,
	},
	/// A web view of this window
	/// ([`Host::create_webview`](crate::Host::create_webview)) reported
	/// something.
	#[cfg(feature = "webview")]
	WebView {
		/// The id its `Host` call returned.
		id:    WebViewId,
		/// What happened.
		event: WebViewEvent,
	},
}

/// Chrome's pixels-per-line for non-precise wheel deltas on macOS.
#[cfg(any(target_os = "macos", wasm))]
pub const LINE_PIXELS: f64 = 40.0;

/// `key` as menu accelerators and the Edit-menu and clipboard chords read
/// it: where the layout types a letter of a non-Latin alphabet (Cyrillic,
/// Greek, …), the character US ANSI key `code` types alone (upper case
/// where Shift made the letter so), so Ctrl+С copies on a Russian layout;
/// any other key as is. Apps read their shortcuts the same way
/// (`stencil_ui::KeyPress::latin_key`).
pub fn latin_key(key: Key, code: Code) -> Key {
	let Key::Char(c) = key else {
		return key;
	};
	// Letters outside the Latin blocks; Latin letters with diacritics
	// (`é`, `ü`, `ı`) and dead keys' accents keep their own reading.
	let latin = matches!(
		c,
		'\0'..='\u{36f}'
			| '\u{1e00}'..='\u{1eff}'
			| '\u{2c60}'..='\u{2c7f}'
			| '\u{a720}'..='\u{a7ff}'
			| '\u{ab30}'..='\u{ab6f}'
			| '\u{ff21}'..='\u{ff5a}'
	);
	match code.us_char() {
		Some(us) if c.is_alphabetic() && !latin => Key::Char(if c.is_uppercase() {
			us.to_ascii_uppercase()
		} else {
			us
		}),
		_ => key,
	}
}

/// Byte offset in `text` of the UTF-16 code unit index `index` (clamped).
/// Wayland's input method speaks UTF-8 offsets: Linux has no use for it.
#[cfg(not(all(target_os = "linux", not(test))))]
pub fn utf16_to_byte(text: &str, index: usize) -> usize {
	let mut units = 0;
	for (byte, ch) in text.char_indices() {
		if units >= index {
			return byte;
		}
		units += ch.len_utf16();
	}
	text.len()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn non_latin_letters_read_as_their_us_keys_for_chords() {
		// Russian: Ctrl+С on US C copies, Ctrl+Shift+М on US V pastes.
		assert_eq!(latin_key(Key::Char('с'), Code::KeyC), Key::Char('c'));
		assert_eq!(latin_key(Key::Char('М'), Code::KeyV), Key::Char('V'));
		assert_eq!(latin_key(Key::Char('х'), Code::BracketLeft), Key::Char('['));
		// Latin layouts and keys without a US key keep their own reading.
		assert_eq!(latin_key(Key::Char('a'), Code::KeyQ), Key::Char('a'), "AZERTY A on US Q");
		assert_eq!(latin_key(Key::Char('ü'), Code::BracketLeft), Key::Char('ü'));
		assert_eq!(latin_key(Key::Char('с'), Code::Unidentified), Key::Char('с'));
		assert_eq!(latin_key(Key::Enter, Code::Enter), Key::Enter);
	}

	#[test]
	fn utf16_offsets_map_to_char_boundaries() {
		let text = "a😀b";
		assert_eq!(utf16_to_byte(text, 0), 0);
		assert_eq!(utf16_to_byte(text, 1), 1);
		assert_eq!(utf16_to_byte(text, 3), 5);
		assert_eq!(utf16_to_byte(text, 9), text.len());
	}
}

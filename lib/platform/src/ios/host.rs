//! [`Host`]: the app's handle to its view, the view's layer and host
//! services.

use std::{
	ffi::c_void,
	path::Path,
	ptr::NonNull,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{MainThreadMarker, MainThreadOnly, msg_send, rc::Retained};
use objc2_quartz_core::CACurrentMediaTime;

#[cfg(feature = "notifications")]
use super::live;
#[cfg(feature = "notifications")]
use super::notify;
#[cfg(feature = "notifications")]
use super::push;
#[cfg(feature = "share")]
use super::share;
#[cfg(feature = "webview")]
use super::webview::WebViews;
use super::{
	app::StencilViewController, clipboard, dialog, grace, haptics::Haptics, keyrow::RowKey, menu,
	shell, system, uikit, view::StencilView,
};
#[cfg(feature = "notifications")]
use crate::Notification;
#[cfg(feature = "notifications")]
use crate::PushKey;
#[cfg(any(feature = "share", feature = "webview"))]
use crate::Rect;
#[cfg(feature = "share")]
use crate::ShareData;
#[cfg(feature = "tray")]
use crate::Tray;
use crate::{
	Accelerator, Backdrop, ClipboardData, Contents, Cursor, DialogId, Display, DropOp,
	HapticCapability, HapticFeedback, HapticOutcome, HostError, KeepAwake, Menu, MessageBox,
	OpenDialog, Progress, SaveDialog, Size, TextFieldFrame, TextInput, Vec2,
};
#[cfg(feature = "notifications")]
use crate::{LiveActivity, LiveActivityEnd, LiveActivityError};
#[cfg(feature = "webview")]
use crate::{WebNav, WebViewId};

/// Handle passed to every [`App`](crate::App) callback: the view, its
/// `CAMetalLayer`, and host services (frame scheduling, text input and the
/// key row, clipboard, menus, dialogs, sharing, web views, system
/// services).
///
/// Main-thread only (it is only ever handed out on the main thread).
pub struct Host {
	/// The app's view.
	view:       Retained<StencilView>,
	/// The window's root view controller (presents sheets and alerts).
	controller: Retained<StencilViewController>,
	/// The view's embedded web views.
	#[cfg(feature = "webview")]
	webviews:   WebViews,
	/// One prepared feedback generator per haptic kind.
	haptics:    Haptics,
}

impl Host {
	/// Wraps the view and its controller.
	pub(crate) fn new(
		view: Retained<StencilView>,
		controller: Retained<StencilViewController>,
	) -> Self {
		Self {
			view,
			controller,
			haptics: Haptics::new(),
			#[cfg(feature = "webview")]
			webviews: WebViews::new(),
		}
	}

	/// The `CAMetalLayer*` backing the view, for
	/// `stencil_gfx::Surface::from_metal_layer`. Valid for the life of the
	/// process.
	pub fn metal_layer(&self) -> NonNull<c_void> {
		NonNull::from(&*self.view.metal_layer()).cast()
	}

	/// Refresh rate of the window's current display (not the app's frame cap).
	pub fn refresh_hz(&self) -> f64 {
		self.view.display_hz()
	}

	/// The window's observable Metal presentation stream, when available.
	pub fn display_monitor(&self) -> Option<stencil_gfx::presentation::DisplayMonitor> {
		crate::drawables::display_monitor(&self.view.metal_layer())
	}

	/// Whether a frame can be presented now without waiting for the display:
	/// false while Core Animation holds every drawable of the layer, when the
	/// frame should wait for the next refresh instead of blocking the main
	/// thread (see [`crate::drawables`]).
	pub fn can_present(&self) -> bool {
		crate::drawables::can_present(&self.view.metal_layer())
	}

	/// Whether the app is in the foreground, where its frames show. In the
	/// background frames may still run (the display link, the layouts of the
	/// system's snapshots, a background task), but the GPU refuses every
	/// command buffer the app commits there.
	pub fn visible(&self) -> bool {
		// SAFETY: `applicationState` takes nothing and returns the app's
		// `UIApplicationState` (an `NSInteger`).
		let state: isize = unsafe { msg_send![&*uikit::application(), applicationState] };
		state != uikit::APPLICATION_STATE_BACKGROUND
	}

	/// Current view size in points: the window without the safe-area
	/// insets (status bar, notch, home indicator) and the software keyboard.
	pub fn size(&self) -> Size {
		self.view.size().as_size()
	}

	/// How far the view's surface runs on past [`Self::size`] on the right,
	/// in points: the strip under the right safe-area inset (a landscape
	/// notch or Dynamic Island, iPhone Duo's vertical side bar). The window
	/// lays out beside it and draws into it: what overflows its right edge
	/// shows there under the system's chrome, and around that the page's
	/// color.
	pub fn overscan(&self) -> f64 {
		self.view.overscan()
	}

	/// Device pixels per point (the display's scale).
	pub fn scale(&self) -> f64 {
		self.view.scale()
	}

	/// Current time in seconds on the `CACurrentMediaTime` clock.
	pub fn now(&self) -> f64 {
		CACurrentMediaTime()
	}

	/// Requests a [`frame`](crate::App::frame) on the next display refresh.
	pub fn request_frame(&mut self) {
		self.view.request_frame();
	}

	/// Requests a [`frame`](crate::App::frame) for when [`Self::can_present`]
	/// says yes again: it runs as soon as Core Animation hands a drawable
	/// back before `target` (host seconds), or else at the next refresh.
	pub fn request_frame_when_presentable(&mut self, target: f64) {
		self.view.request_frame_when_presentable(target);
	}

	/// Runs requested frames on every n-th display refresh at most; `None`:
	/// every refresh. Synchronous resize frames and frames for a returned
	/// drawable are exempt.
	pub fn set_frame_limit(&mut self, hz: Option<f64>) {
		self.view.set_frame_limit(hz);
	}

	/// Caps the display link at `hz` frames a second while the app's frames
	/// need no more (paced ambient animation or idle), letting ProMotion
	/// refresh slower; `None` restores the display's full rate.
	pub fn set_frame_rate(&mut self, hz: Option<f64>) {
		self.view.set_frame_rate(hz);
	}

	/// Requests a frame after `seconds` (an earlier pending request wins).
	pub fn request_frame_after(&mut self, seconds: f64) {
		self.view.request_frame_after(seconds);
	}

	/// A handle other threads use to wake the app on the main thread
	/// ([`App::wake`](crate::App::wake)).
	pub fn proxy(&self) -> Proxy {
		Proxy::new(&self.view)
	}

	/// No-op: the system sizes an iOS app's window (the screen, or the
	/// iPad window the user arranged).
	pub const fn set_content_size(&mut self, _size: Size) {}

	/// No-op: iOS windows have no material to trade for a blur.
	pub const fn set_backdrop(&mut self, _backdrop: Backdrop) {}

	/// Whether the frame of a size change is drawing: it presents in the
	/// Core Animation transaction carrying the view's new size (iOS windows
	/// are not resized live by a pointer).
	pub fn live_resizing(&self) -> bool {
		self.view.resizing()
	}

	/// Always `false`: iOS windows have no full-screen mode of their own.
	pub const fn is_fullscreen(&self) -> bool {
		false
	}

	/// Always 0: there are no traffic lights.
	pub const fn traffic_lights_inset(&self) -> f64 {
		0.0
	}

	/// No-op: there is no titlebar.
	pub const fn set_titlebar_height(&mut self, _height: f64) {}

	/// No-op: touch screens show no cursor.
	pub const fn set_cursor(&mut self, _cursor: Cursor) {}

	/// No-op: the system decides when an iPad's pointer shows.
	pub const fn hide_pointer(&mut self) {}

	/// No-op: the system moves iOS windows.
	pub const fn begin_window_drag(&mut self) {}

	/// No-op: there is no titlebar.
	pub const fn titlebar_double_click(&mut self) {}

	/// Focuses (`Some`) or blurs (`None`) text input. While focused, typing,
	/// the software keyboard (shown once the user taps, [`Self::tapped`]), IMEs
	/// and Apple Pencil's handwriting arrive as
	/// [`Event::Text`](crate::Event::Text),
	/// [`Event::Preedit`](crate::Event::Preedit),
	/// [`Event::SelectText`](crate::Event::SelectText), keys and
	/// [`Event::Command`](crate::Event::Command)s; the caret places the IME
	/// candidates. Apple Pencil writes only inside [`TextInput::field`] (and
	/// the fields [`Self::set_text_fields`] names): call again whenever its
	/// value, selection or layout changes. The keyboard corrects words only
	/// in an input taking prose ([`TextInput::autocorrect`]); without a field
	/// there, its corrections and dictation's revisions of what it typed
	/// arrive as deletes and [`Event::Text`](crate::Event::Text). Hardware
	/// keys arrive either way.
	pub fn set_text_input(&mut self, input: Option<&TextInput>) {
		self.view.set_text_input(input);
	}

	/// Sets how far (points) a contact travels before the text input system's
	/// document counts it a pan rather than a tap or long press that may move
	/// the caret: the app document's touch slop, which `stencil-window`'s
	/// host sync pushes before it turns text input on and whenever it changes.
	pub fn set_touch_slop(&mut self, slop: f64) {
		self.view.set_touch_slop(slop);
	}

	/// A finger or Apple Pencil tapped (a press that clicked, reported after
	/// the text input it focused): brings the software keyboard up over a
	/// focused field. A pan or long press reports none, so it brings none;
	/// a pencil tap does nothing while the system expects handwriting.
	pub fn tapped(&mut self, kind: crate::PointerType) {
		self.view.tapped(kind);
	}

	/// Shows the system edit menu `menu` (Copy, Cut, Paste, Select All as it
	/// offers them; Paste only while the clipboard holds text) beside its
	/// rect, replacing one that shows; a chosen item arrives as its
	/// [`Event::Command`](crate::Event::Command). Nothing shows when it
	/// would offer nothing.
	pub fn show_edit_menu(&mut self, menu: &crate::EditMenu) {
		self.view.show_edit_menu(menu);
	}

	/// Shows the system loupe magnifying the view around `at` (view points)
	/// while the app drags a selection handle it draws, following each
	/// later `Some`; `None` hides it. Nothing before iOS 17
	/// (`UITextLoupeSession`).
	pub fn show_loupe(&mut self, at: Option<Vec2>) {
		self.view.show_loupe(at.map(Vec2::as_dvec2));
	}

	/// Always `true`: `UIKit`'s text system reads the focused field, which
	/// Apple Pencil writes into, scratches words out of and selects by its
	/// glyphs (Scribble).
	pub const fn reads_text_fields(&self) -> bool {
		true
	}

	/// Answers [`Event::FindTextFields`](crate::Event::FindTextFields): the
	/// text fields in its rect Apple Pencil may write into.
	pub fn set_text_fields(&mut self, fields: &[TextFieldFrame]) {
		self.view.set_text_fields(fields);
	}

	/// Turns input methods on (the default) or off for focused text input:
	/// off, the software keyboard offers only keyboards that type ASCII.
	pub fn set_ime(&mut self, on: bool) {
		self.view.set_ime(on);
	}

	/// Drops the composition the input system holds, committing nothing:
	/// the app committed it itself.
	pub fn end_composition(&mut self) {
		self.view.discard_composition();
	}

	/// Sets the row of keys shown above the software keyboard (`None`:
	/// none): keys a phone keyboard lacks, such as Escape, Tab, Control and
	/// the arrows. A [`RowKey::Key`] arrives as
	/// [`Event::Key`](crate::Event::Key) down and up, a [`RowKey::Text`] as
	/// [`Event::Text`](crate::Event::Text); [`RowKey::Control`] holds Control
	/// for the next key or character typed.
	pub fn set_key_row(&mut self, keys: Option<Vec<RowKey>>) {
		self.view.set_key_row(keys);
	}

	/// The color shown around the view: under the status bar, beside the
	/// notch and under the home indicator (the status bar's text contrasts
	/// with it). Call with the document's background; cheap when unchanged.
	pub fn set_background(&mut self, color: stencil_color::Rgba) {
		self.controller.set_background(color);
	}

	/// Whether the software keyboard is up over the window, which ends above
	/// it.
	pub fn keyboard_up(&self) -> bool {
		self.controller.keyboard_up()
	}

	/// Lets the view run under the home indicator, down to the screen's foot
	/// while the keyboard is down (`false`, the default: it stops above).
	/// Running under it, the app keeps what a finger needs out of the
	/// bottom [`Self::home_indicator`] points. Cheap when unchanged.
	pub fn set_under_home_indicator(&mut self, under: bool) {
		self.controller.set_under_home_indicator(under);
	}

	/// How far the home indicator's area reaches up into the view, in
	/// points: its safe-area inset while the view runs under it
	/// ([`Self::set_under_home_indicator`]) with the keyboard down, else 0.
	pub fn home_indicator(&self) -> f64 {
		self.controller.home_indicator()
	}

	/// Lets the view run under the status bar, up to the screen's top edge
	/// (`false`, the default: it starts below). Running under it, the app
	/// keeps its content out of the top [`Self::status_bar`] points; what it
	/// paints there (a page background, a card that shrinks with the rest of
	/// the view) shows behind the status bar instead of
	/// [`Self::set_background`]'s color. Cheap when unchanged.
	pub fn set_under_status_bar(&mut self, under: bool) {
		self.controller.set_under_status_bar(under);
	}

	/// How far the status bar's area reaches down into the view, in points:
	/// its safe-area inset while the view runs under it
	/// ([`Self::set_under_status_bar`]), else 0.
	pub fn status_bar(&self) -> f64 {
		self.controller.status_bar()
	}

	/// Plain text on the general pasteboard.
	pub fn clipboard_text(&self) -> Option<String> {
		clipboard::text()
	}

	/// Replaces the general pasteboard's contents with plain text.
	pub fn set_clipboard_text(&mut self, text: &str) {
		clipboard::set_text(text);
	}

	/// Every flavor on the general pasteboard: text, HTML (`public.html`),
	/// the image (`public.png`) and file URLs.
	pub fn clipboard(&self) -> ClipboardData {
		clipboard::read()
	}

	/// Every flavor on the clipboard but the image, left `None`: what a
	/// paste that hands the picture on as it was copied reads
	/// ([`Clipboard::data_undecoded`](crate::Clipboard::data_undecoded)).
	///
	/// iOS: [`Self::clipboard`] with `image` dropped.
	pub fn clipboard_undecoded(&self) -> ClipboardData {
		ClipboardData { image: None, ..self.clipboard() }
	}

	/// The type names present on the clipboard, distinct, in pasteboard
	/// order: what to look up prefixed types (`com.apple.freeform.CRLAsset.*`)
	/// in before [`Self::clipboard_flavors`].
	///
	/// iOS: the UTIs of every item of the general pasteboard
	/// (`pasteboardTypesForItemSet:nil`, flattened).
	pub fn clipboard_types(&self) -> Vec<String> {
		clipboard::types()
	}

	/// The raw bytes of each of `types` present on the clipboard, in
	/// pasteboard order (the first occurrence of each type wins; absent types
	/// are skipped).
	///
	/// iOS: walks the general pasteboard's items, each item's types in
	/// order, reading `dataForPasteboardType:inItemSet:` of the requested
	/// ones.
	pub fn clipboard_flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		clipboard::flavors(types)
	}

	/// Replaces the general pasteboard with `data`'s flavors, custom flavors
	/// (by UTI) included, as one item (empty data clears it).
	pub fn set_clipboard(&mut self, data: &ClipboardData) {
		clipboard::write(data);
	}

	/// Whether Reduce Motion is on (Settings → Accessibility → Motion);
	/// changes arrive as [`Event::ReduceMotion`](crate::Event::ReduceMotion).
	pub fn reduce_motion(&self) -> bool {
		self.view.reduce_motion()
	}

	/// The UIKit Reduce Transparency preference. Requires `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub fn reduce_transparency(&self) -> bool {
		self.view.reduce_transparency()
	}

	/// The UIKit Increase Contrast preference.
	pub fn increase_contrast(&self) -> bool {
		self.view.increase_contrast()
	}

	/// The UIKit Differentiate Without Color preference.
	pub fn differentiate_without_color(&self) -> bool {
		self.view.differentiate_without_color()
	}

	/// Whether the view's appearance is dark; changes arrive as
	/// [`Event::Appearance`](crate::Event::Appearance).
	pub fn dark_appearance(&self) -> bool {
		self.view.dark_appearance()
	}

	/// Always `false`: the host has no accessibility adapter on iOS, so
	/// [`Event::AccessibilityActive`](crate::Event::AccessibilityActive)
	/// never arrives.
	pub const fn accessibility_active(&self) -> bool {
		false
	}

	/// Ignored: see [`accessibility_active`](Self::accessibility_active).
	pub fn update_accessibility(&mut self, update: accesskit::TreeUpdate) {
		drop(update);
	}

	/// The window menu (`None` removes it): iOS shows no menu bar, but its
	/// accelerators apply to hardware keys the app leaves unconsumed.
	pub fn set_menu(&mut self, menu: Option<&Menu>) {
		self.view.set_menu(menu);
	}

	/// Shows `menu` as an action sheet pointing at `at` (view points; a
	/// popover there on iPad): its actions, submenus as sheets of their
	/// own, checked items marked, disabled ones dimmed. Delivers
	/// [`Event::Menu`](crate::Event::Menu) for a chosen action (Edit roles
	/// as [`Event::Command`](crate::Event::Command)), then
	/// [`Event::MenuClosed`](crate::Event::MenuClosed).
	pub fn popup_menu(&mut self, menu: &Menu, at: Vec2) {
		menu::popup(&self.view, &self.controller, menu, at.as_dvec2());
	}

	/// Dismisses the open menu sheet;
	/// [`Event::MenuClosed`](crate::Event::MenuClosed) follows. No-op without
	/// one.
	pub fn close_popup_menu(&mut self) {
		menu::close(&self.view);
	}

	/// No-op: iOS has no Dock.
	#[cfg(feature = "tray")]
	pub const fn set_dock_menu(&mut self, _menu: Option<&Menu>) {}

	/// No-op: the scene's one window always takes touches (macOS lets
	/// them pass through to the windows below).
	pub const fn set_click_through(&mut self, _on: bool) {}

	/// No-op: iOS has no status items.
	#[cfg(feature = "tray")]
	pub const fn set_tray(&mut self, _tray: Option<&Tray>) {}

	/// No-op: the view takes no system drops, so no drag is ever asked
	/// about.
	pub const fn set_drop_operation(&mut self, _op: Option<DropOp>) {}

	/// Shows a document picker (`UIDocumentPickerViewController`, copying
	/// the chosen items into the app's temporary directory; folders are
	/// opened in place). Answers with
	/// [`DialogResult::Open`](crate::DialogResult::Open) (empty when
	/// canceled); filters and hidden files do not apply. Asked to pick from
	/// the photo library or the camera ([`PickSource`](crate::PickSource)),
	/// it shows the Photos picker or the camera instead, answering with
	/// the pictures' contents as blobs.
	pub fn open_dialog(&mut self, dialog: &OpenDialog) -> DialogId {
		dialog::open(&self.view, &self.controller, dialog)
	}

	/// Answers [`DialogResult::Save`](crate::DialogResult::Save) with `None`
	/// at once: iOS has no dialog that names a path to write; use
	/// [`save_file`](Self::save_file).
	pub fn save_dialog(&mut self, dialog: &SaveDialog) -> DialogId {
		dialog::save(&self.view, dialog)
	}

	/// Writes `contents` under the proposed name to a temporary file and
	/// shows the export picker (`UIDocumentPickerViewController` exporting a
	/// copy) to put it where the user chooses; answers with
	/// [`DialogResult::Written`](crate::DialogResult::Written).
	pub fn save_file(&mut self, dialog: &SaveDialog, contents: Contents) -> DialogId {
		dialog::save_file(&self.view, &self.controller, dialog, contents)
	}

	/// Shows an alert (`UIAlertController`): the message as its title, the
	/// detail as its message, the buttons in order (the cancel button in the
	/// cancel style). A checkbox is not shown (its initial state is
	/// reported). Answers with
	/// [`DialogResult::Message`](crate::DialogResult::Message).
	pub fn message_box(&mut self, message: &MessageBox) -> DialogId {
		dialog::message(&self.view, &self.controller, message)
	}

	/// Opens `url` with the app that handles its scheme
	/// (`openURL:options:completionHandler:`); a failure to open arrives
	/// later as nothing (iOS answers asynchronously).
	///
	/// # Errors
	/// When `url` is not a URL.
	pub fn open_url(&mut self, url: &str) -> Result<(), HostError> {
		shell::open_url(url)
	}

	/// Shows `path` in the Files app (its folder, for a file).
	///
	/// # Errors
	/// When `path` does not exist.
	pub fn open_path(&mut self, path: &Path) -> Result<(), HostError> {
		shell::reveal(path)
	}

	/// Shows `path` in the Files app.
	///
	/// # Errors
	/// When `path` does not exist.
	pub fn reveal_path(&mut self, path: &Path) -> Result<(), HostError> {
		shell::reveal(path)
	}

	/// Moves `path` to the app's trash (`trashItemAtURL:`, the free
	/// [`trash`](stencil_os::trash::trash)).
	///
	/// # Errors
	/// When the file manager refuses.
	pub fn trash_path(&mut self, path: &Path) -> Result<(), HostError> {
		crate::host_trash::trash_path(path)
	}

	/// Shows the share sheet (`UIActivityViewController`) for `data`,
	/// pointing at `anchor` (a popover on iPad).
	/// [`Event::ShareFinished`](crate::Event::ShareFinished) follows with the
	/// activity type, or `None` when dismissed. An activity canceled or failed
	/// in the sheet sends nothing, and if the sheet closes with it, no event
	/// ever follows.
	///
	/// # Errors
	/// [`HostError::Failed`] for empty `data`.
	#[cfg(feature = "share")]
	pub fn share(&mut self, data: &ShareData, anchor: Rect) -> Result<(), HostError> {
		share::share(&self.view, &self.controller, data, anchor.as_drect())
	}

	/// A [`HapticFeedback::Warning`]: phones have no system beep.
	pub fn beep(&mut self) {
		if let Err(error) = self.haptic(HapticFeedback::Warning) {
			tracing::debug!(%error, "no haptic stands in for the beep");
		}
	}

	/// Whether the device has a Taptic Engine (CoreHaptics'
	/// `supportsHaptics`, read at launch), without playing anything:
	/// [`HapticCapability::Available`] on iPhones,
	/// [`HapticCapability::Unsupported`] on iPads and the simulator.
	pub const fn haptic_capability(&self) -> HapticCapability {
		self.haptics.capability()
	}

	/// Plays `feedback` on UIKit's selection, impact or notification
	/// feedback generator (see [`HapticFeedback`] for the mapping). The
	/// generators stay prepared, so the feedback lands with the touch that
	/// caused it. UIKit honors the user's System Haptics setting, Low Power
	/// Mode and camera recording on its own.
	///
	/// # Errors
	/// [`HostError::Unsupported`] on hardware without a Taptic Engine. UIKit
	/// reports no delivery: [`HapticOutcome::Submitted`] means submitted,
	/// not felt.
	pub fn haptic(&mut self, feedback: HapticFeedback) -> Result<HapticOutcome, HostError> {
		self.haptics.play(feedback)
	}

	/// No-op: an iOS app is in front whenever it can take input.
	pub const fn activate_app(&mut self) {}

	/// No-op: an iOS app cannot send itself to the background.
	pub const fn hide_app(&mut self) {}

	/// Posts a notification (`UNUserNotificationCenter`), replacing one with
	/// the same id; the first post asks for permission. Clicks arrive as
	/// [`Event::NotificationClicked`](crate::Event::NotificationClicked).
	///
	/// # Errors
	/// When the user turned notifications off for the app.
	#[cfg(feature = "notifications")]
	pub fn notify(&mut self, notification: &Notification) -> Result<(), HostError> {
		notify::notify(&self.view, notification)
	}

	/// Asks the user for permission to post notifications
	/// (`UNUserNotificationCenter`'s authorization alert) without posting
	/// one, so the first notification can arrive while the app is in the
	/// background. The system shows the alert once; later calls only refresh
	/// what [`notify`](Self::notify) knows of the answer.
	#[cfg(feature = "notifications")]
	pub fn request_notification_permission(&mut self) {
		notify::request_permission();
	}

	/// Removes the notification `id`, shown or pending.
	#[cfg(feature = "notifications")]
	pub fn remove_notification(&mut self, id: &str) {
		notify::remove(id);
	}

	/// Registers the device with the Apple Push Notification service
	/// (`registerForRemoteNotifications`). The answer arrives as
	/// [`Event::PushToken`](crate::Event::PushToken): the device token, or
	/// why there is none (no route to APNs, or a build without the
	/// `aps-environment` entitlement), and again whenever the system
	/// replaces the token. Needs no notification permission; showing what is
	/// pushed does.
	#[cfg(feature = "notifications")]
	pub fn register_push(&mut self) {
		push::register();
	}

	/// Replaces the keys the app's Notification Service Extension opens
	/// pushed payloads with (none removes them all). The extension runs
	/// while the app is suspended and the device locked, so the keys go to
	/// a keychain item it shares with the app through their app group,
	/// readable after the first unlock and kept on this device only (see
	/// `push`). A payload without a key shows the sender's fallback text.
	#[cfg(feature = "notifications")]
	pub fn set_push_keys(&mut self, keys: &[PushKey]) {
		push::set_keys(keys);
	}

	/// Replaces the grants whose hosts the app shows itself: while it is in
	/// front, what they push goes to Notification Center without a banner
	/// or a sound.
	#[cfg(feature = "notifications")]
	pub fn set_watched_grants(&mut self, grants: &[String]) {
		push::watch(grants);
	}

	/// Whether Live Activities can show now: the system has them (iOS 17.2
	/// and later) and the user has them turned on for the app. Asks the
	/// system each time, since the user may change it while the app runs.
	#[cfg(feature = "notifications")]
	pub fn live_activities(&self) -> bool {
		live::available()
	}

	/// Shows `activity` on the Lock Screen and in the Dynamic Island:
	/// updates the Live Activity of its grant when one runs, else starts
	/// one. An update is queued behind that activity's earlier ones and may
	/// come from the background; a state whose `seq` is below the one shown
	/// is dropped. The activity's push tokens arrive as
	/// [`Event::LiveActivityToken`](crate::Event::LiveActivityToken) and its
	/// buttons as
	/// [`Event::LiveActivityAnswer`](crate::Event::LiveActivityAnswer),
	/// for which the system may launch the app in the background.
	///
	/// # Errors
	/// [`LiveActivityError::Unsupported`] before iOS 17.2 or in a build
	/// without the activity, [`LiveActivityError::Disabled`] when the user
	/// turned Live Activities off, [`LiveActivityError::Background`] when
	/// none runs and the app is not in front (the system starts one only
	/// there), [`LiveActivityError::State`] when the state is not a content
	/// state, is too large or has a NUL inside (so has such an id), and
	/// [`LiveActivityError::System`] when the system refused otherwise.
	#[cfg(feature = "notifications")]
	pub fn live_activity(&mut self, activity: &LiveActivity) -> Result<(), LiveActivityError> {
		live::show(activity)
	}

	/// Ends the Live Activities of the grant `id`, leaving `state` (`None`,
	/// or one that does not decode: the state shown) on the Lock Screen
	/// until `end`; the system keeps an ended one at most four hours.
	/// Nothing happens when none runs.
	#[cfg(feature = "notifications")]
	pub fn end_live_activity(&mut self, id: &str, state: Option<&str>, end: LiveActivityEnd) {
		live::end(id, state, end);
	}

	/// While `on`, the app keeps running for a while after it leaves the
	/// screen: entering the background begins a UIKit background task,
	/// ended when the app returns to the foreground, when the system says
	/// its time is up, or when this is turned off. It exists because the
	/// system otherwise suspends the app a fraction of a second after it
	/// goes to the background (about 0.2 s), too soon to notice that
	/// something began waiting for the user just then and post a
	/// notification for it. The system grants on the order of 30 s, less
	/// when it is short of resources; it is no way to keep a connection.
	/// Turning it on while already in the background starts nothing.
	pub fn set_background_grace(&mut self, on: bool) {
		grace::set(on);
	}

	/// No-op: iOS apps cannot quit themselves (the system suspends and ends
	/// them).
	pub const fn quit(&mut self) {}

	/// No-op: the app's one window is the system's to close (devtools and
	/// other window docs call it on every host).
	pub const fn close(&mut self) {}

	/// Shows `text` as the app icon's badge when it is a number (other
	/// non-empty text shows 1; `None` or empty removes it). The badge needs
	/// notification permission, which the first [`notify`](Self::notify)
	/// asks for.
	pub fn set_badge(&mut self, text: Option<&str>) {
		system::set_badge(text);
	}

	/// Whether UIKit supports alternate Home Screen icons on this device.
	pub fn app_icon_supported(&self) -> bool {
		system::app_icon_supported()
	}

	/// Switches the iOS Home Screen icon to `choice`'s alternate icon name
	/// (`None` restores the primary app icon); the completion handler reports
	/// the outcome as [`Event::AppIconFinished`](crate::Event::AppIconFinished).
	pub fn set_app_icon(&mut self, choice: Option<&crate::AppIconChoice>) {
		system::set_app_icon(&self.view, choice);
	}

	/// No-op: iOS has no attention request.
	pub const fn request_attention(&mut self, _critical: bool) {}

	/// No-op: the app icon shows no progress.
	pub const fn set_progress(&mut self, _progress: Progress) {}

	/// Names the window (its scene's title: the iPad app switcher and window
	/// menus).
	pub fn set_title(&mut self, title: &str) {
		self.controller.set_title(title);
	}

	/// No-op: iOS has no proxy icon.
	pub const fn set_represented_path(&mut self, _path: Option<&Path>) {}

	/// No-op: iOS has no edited dot.
	pub const fn set_edited(&mut self, _edited: bool) {}

	/// No-op: iOS keeps no recent documents per app.
	pub const fn add_recent_document(&mut self, _path: &Path) {}

	/// No-op: see [`add_recent_document`](Self::add_recent_document).
	pub const fn clear_recent_documents(&mut self) {}

	/// Global shortcuts do not exist on iOS.
	///
	/// # Errors
	/// Always [`HostError::Unsupported`].
	pub const fn register_global_shortcut(
		&mut self,
		_accelerator: Accelerator,
	) -> Result<(), HostError> {
		Err(HostError::Unsupported)
	}

	/// No-op: see [`register_global_shortcut`](Self::register_global_shortcut).
	pub const fn unregister_global_shortcut(&mut self, _accelerator: Accelerator) {}

	/// Always `None`: iOS does not tell apps how long the user has been idle.
	pub const fn idle_seconds(&self) -> Option<f64> {
		None
	}

	/// The view's tint color (the app's accent).
	pub fn accent_color(&self) -> Option<stencil_color::Rgba> {
		system::accent_color(&self.view)
	}

	/// The display the view is on: its bounds in points, the safe area as
	/// the work area, and its scale.
	pub fn displays(&self) -> Vec<Display> {
		system::displays(&self.controller)
	}

	/// Always `None`: touch screens have no pointer between touches.
	pub const fn cursor_position(&self) -> Option<Vec2> {
		None
	}

	/// Keeps the display from dimming and locking while `Some`
	/// (`idleTimerDisabled`); `None` lets it sleep again.
	pub fn prevent_sleep(&mut self, keep: Option<KeepAwake>) {
		let disabled = keep.is_some();
		tracing::debug!(prevented = disabled, "display sleep prevention set");
		// SAFETY: `setIdleTimerDisabled:` takes a `BOOL`.
		let _: () = unsafe { msg_send![&*uikit::application(), setIdleTimerDisabled: disabled] };
	}

	/// Hides keystrokes from other processes while `on` (macOS Secure
	/// Keyboard Entry). No-op: iOS has no system-wide keyboard monitoring to
	/// guard against.
	pub const fn set_secure_input(&mut self, _on: bool) {}

	/// Embeds a web view (`WKWebView`) loading `url` (nothing while empty)
	/// at `rect` (view points) over the app's view; its changes arrive as
	/// [`Event::WebView`](crate::Event::WebView). iOS keeps every page in the
	/// app's default website data store (`store` is not honored) and loads
	/// it directly (nor is `proxy`); `WebKit` serves every page (`needs`
	/// changes nothing).
	#[cfg(feature = "webview")]
	pub fn create_webview(
		&mut self,
		url: &str,
		rect: Rect,
		_store: crate::WebStore<'_>,
		_proxy: Option<crate::WebProxy<'_>>,
		_needs: crate::WebNeeds,
	) -> WebViewId {
		self.webviews.create(&self.view, url, rect.as_drect())
	}

	/// Nothing: `WKWebView` offers apps no connecting to a server ahead of
	/// a page.
	#[cfg(feature = "webview")]
	pub const fn warm_web(&mut self, _store: crate::WebStore<'_>, _url: &str) {}

	/// No-op: iOS keeps every page in the app's default website data store
	/// ([`Self::create_webview`]), and apps offer no erasing of it there.
	#[cfg(feature = "webview")]
	pub const fn clear_web_data(&mut self, _store: crate::WebStore<'_>) {}

	/// iOS supports native Find, but not driving pages.
	#[cfg(feature = "webview-drive")]
	pub fn webview_call(
		&mut self,
		id: WebViewId,
		call: u64,
		op: crate::WebCall,
	) -> Option<Result<crate::WebAnswer, String>> {
		if let crate::WebCall::Find { text, backwards } = op {
			return self.webviews.find_text(id, call, &text, backwards);
		}
		Some(crate::webcall::unsupported())
	}

	/// Shows or hides web view `id` (a hidden one gives up focus).
	#[cfg(feature = "webview")]
	pub fn set_webview_visible(&mut self, id: WebViewId, visible: bool) {
		self.webviews.set_visible(id, visible);
	}

	/// Does nothing: this engine opens no popups of its own, every new window
	/// is the app's ([`WebViewEvent::NewWindow`](crate::WebViewEvent::NewWindow)).
	#[cfg(feature = "webview")]
	pub const fn set_webview_popups(&mut self, _id: WebViewId, _on: bool) {}

	/// Loads `url` in web view `id`.
	#[cfg(feature = "webview")]
	pub fn webview_navigate(&mut self, id: WebViewId, url: &str) {
		self.webviews.navigate(id, url);
	}

	/// Moves web view `id` through its history, reloads or stops it.
	#[cfg(feature = "webview")]
	pub fn webview_go(&mut self, id: WebViewId, nav: WebNav) {
		self.webviews.go(id, nav);
	}

	/// Gives web view `id` keyboard focus, or hands it back to the app.
	#[cfg(feature = "webview")]
	pub fn focus_webview(&mut self, id: WebViewId, on: bool) {
		self.webviews.focus(id, on);
	}

	/// Removes web view `id`.
	#[cfg(feature = "webview")]
	pub fn destroy_webview(&mut self, id: WebViewId) {
		self.webviews.destroy(id);
	}

	/// Moves web view `id` to `rect` (view points) and, with `look` (the CSS
	/// of the element it fills), restyles it in the same placement: a
	/// clipping container with `alpha` and `userInteractionEnabled` (off
	/// while the page takes no input, so touches reach the app's view), the
	/// web view's layer corners, a `CAShapeLayer` mask for uneven corners
	/// and holes, and a layer transform for a transformed page. iOS has no
	/// wheel apart from touches: `look.wheel` follows them.
	#[cfg(feature = "webview")]
	pub fn place_webview(&mut self, id: WebViewId, rect: Rect, look: Option<&crate::WebViewLook>) {
		self.webviews.update(id, rect.as_drect(), look);
	}

	/// Stacks the web views in `order`, back to front
	/// (`bringSubviewToFront:`; views it leaves out go behind).
	#[cfg(feature = "webview")]
	pub fn order_webviews(&mut self, order: &[WebViewId]) {
		self.webviews.order(&self.view, order);
	}

	/// Takes a still of web view `id`'s page, delivered as
	/// [`WebViewEvent::Snapshot`](crate::WebViewEvent::Snapshot).
	#[cfg(feature = "webview")]
	pub fn webview_snapshot(&mut self, id: WebViewId) {
		self.webviews.snapshot(id);
	}

	/// Opens web view `id`'s Web Inspector in a window of its own (`None`,
	/// also when there is no such view), or says where it is instead.
	///
	/// iOS: never in the app; Safari on a Mac inspects the page.
	#[cfg(feature = "webview")]
	pub fn inspect_webview(&mut self, id: WebViewId) -> Option<crate::WebInspector> {
		self.webviews.inspect(id)
	}

	/// Opens a Core Animation transaction without implicit animations for
	/// this frame's web view placements (see the macOS host's).
	pub fn begin_geometry(&mut self) {
		objc2_quartz_core::CATransaction::begin();
		objc2_quartz_core::CATransaction::setDisableActions(true);
	}

	/// Commits the transaction [`begin_geometry`](Self::begin_geometry)
	/// opened.
	pub fn commit_geometry(&mut self) {
		objc2_quartz_core::CATransaction::commit();
	}

	/// Whether web views move in the same displayed frame as what the app
	/// presents inside the geometry transaction: yes.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		true
	}

	/// Always `true`: a web view is made at once.
	#[cfg(feature = "webview")]
	pub const fn webviews_ready(&self) -> bool {
		true
	}

	/// Whether a web view can show transformed: yes (a layer transform).
	#[cfg(feature = "webview")]
	pub const fn webview_transforms(&self) -> bool {
		true
	}

	/// Whether a web view can show translucent: yes (`alpha`).
	#[cfg(feature = "webview")]
	pub const fn webview_alpha(&self) -> bool {
		true
	}

	/// Whether a web view takes stills of its page
	/// ([`webview_snapshot`](Self::webview_snapshot) answers): yes.
	#[cfg(feature = "webview")]
	pub const fn webview_stills(&self) -> bool {
		true
	}

	/// Whether web view `id`'s page shows in the app's own scene (its frames
	/// come as [`WebViewEvent::Frame`](crate::WebViewEvent::Frame), its view
	/// only takes input): no, every page here shows in a view of its own
	/// above the app's.
	#[cfg(feature = "webview")]
	pub const fn webview_in_scene(&self, _id: crate::WebViewId) -> bool {
		false
	}

	/// Whether web view `id`'s page stops being presented while it is kept
	/// live out of sight ([`WebViewLook::offstage`](crate::WebViewLook::offstage)),
	/// so that it must leave that state as soon as nothing keeps it live:
	/// no, a page here draws on, muted until it shows.
	#[cfg(feature = "webview")]
	pub const fn webview_suspends(&self, _id: crate::WebViewId) -> bool {
		false
	}

	/// When the event being delivered happened (seconds on
	/// [`now`](Self::now)'s clock): the `timestamp` of its touch, of its
	/// coalesced touch sample (each pointer move of a coalesced batch has its
	/// own) or of its Apple Pencil gesture; `None` outside them.
	pub fn event_time(&self) -> Option<f64> {
		self.view.event_time()
	}

	/// The predicted samples (`predictedTouchesForTouch:`) of the pen
	/// pointer move being delivered, oldest first; empty otherwise, and for
	/// fingers (DOM `getPredictedEvents()`).
	pub fn predicted(&self) -> Vec<crate::PointerSample> {
		self.view.predicted()
	}

	/// Raw touches: while `raw`, every further finger of the touch sequence
	/// in progress is delivered as a touch pointer of its own
	/// ([`PointerDown`](crate::Event::PointerDown) with `primary: false`,
	/// its moves, then [`PointerUp`](crate::Event::PointerUp) or
	/// [`PointerCancel`](crate::Event::PointerCancel)) instead of being
	/// recognized as a pinch ([`Magnify`](crate::Event::Magnify)) or a
	/// two-finger swipe ([`FingerSwipe`](crate::Event::FingerSwipe)). The
	/// document asks for it when the first finger landed on an element whose
	/// CSS `touch-action` does not allow `pinch-zoom` (e.g. `none`), see
	/// `stencil_ui::InputState::raw_touches`; call it while that finger's
	/// `PointerDown` is delivered. Once a further finger became a pointer the
	/// sequence stays raw; it resets when every finger lifted, and is ignored
	/// while no finger is down. Apple Pencil is never part of finger gestures.
	pub fn set_raw_touches(&mut self, raw: bool) {
		self.view.set_raw_touches(raw);
	}
}

/// Wakes the app on the main thread from any thread.
///
/// A [`wake`](Self::wake) schedules one [`App::wake`](crate::App::wake) on
/// the main dispatch queue unless one already waits there. The app drains
/// all of its pending work per wake, so that one covers it: a worker waking
/// per item costs one wake per main-queue turn, not a backlog.
#[derive(Clone)]
pub struct Proxy {
	/// The app's view, only touched on the main thread.
	view:   Arc<MainThreadBound<Retained<StencilView>>>,
	/// A wake waits on the main queue; shared by every proxy of the view.
	queued: Arc<AtomicBool>,
}

impl Proxy {
	/// The proxy of `view`.
	fn new(view: &Retained<StencilView>) -> Self {
		Self {
			view:   Arc::new(MainThreadBound::new(view.clone(), view.mtm())),
			queued: view.wake_queued(),
		}
	}

	/// Schedules [`App::wake`](crate::App::wake) on the main thread.
	pub fn wake(&self) {
		if self.queued.swap(true, Ordering::AcqRel) {
			return;
		}
		let view = Arc::clone(&self.view);
		let queued = Arc::clone(&self.queued);
		DispatchQueue::main().exec_async(move || {
			// Cleared before the app runs, so a wake posted meanwhile queues
			// the next one; acquiring makes the work posted before every
			// covered wake visible to this one.
			queued.swap(false, Ordering::AcqRel);
			if let Some(mtm) = MainThreadMarker::new() {
				view.get(mtm).wake();
			}
		});
	}
}

impl std::fmt::Debug for Proxy {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Proxy")
	}
}

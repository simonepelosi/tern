//! [`Host`]: the app's handle to the activity's window and host services.

use std::{
	ffi::c_void,
	path::Path,
	ptr::NonNull,
	rc::Rc,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use android_activity::{AndroidAppWaker, WindowManagerFlags};
use jni::{
	jni_sig, jni_str,
	objects::{JString, JValue},
};

use super::{IconRefusal, State, haptics, ime::on_ui_thread, now, refresh};
#[cfg(feature = "share")]
use crate::ShareData;
#[cfg(feature = "tray")]
use crate::Tray;
use crate::{
	Accelerator, Backdrop, ClipboardData, Contents, Cursor, DVec2, DialogId, DialogResult, Display,
	DropOp, Event, HapticCapability, HapticFeedback, HapticOutcome, HostError, KeepAwake, Menu,
	MessageBox, OpenDialog, Pick, PickSource, Progress, Rect, SaveDialog, Size, TextFieldFrame,
	TextInput, Vec2,
	menu::{self, Target},
};
#[cfg(feature = "notifications")]
use crate::{LiveActivity, LiveActivityEnd, LiveActivityError, Notification, PushKey};
#[cfg(feature = "webview")]
use crate::{WebNav, WebViewId};

/// Handle passed to every [`App`](crate::App) callback: the activity's
/// window and host services (frame scheduling, text input and the software
/// keyboard, menus' accelerators, system state).
///
/// Main-thread only (it is only ever handed out on the thread
/// [`run`](crate::run) runs on).
pub struct Host {
	/// What the host and the app share.
	state:               Rc<State>,
	/// Whether the device has a vibrator, asked once.
	haptic_capability:   HapticCapability,
	#[cfg(feature = "webview")]
	pub(super) webviews: super::webview::Views,
}

impl Host {
	/// The app's handle on `state`.
	pub(crate) fn new(state: Rc<State>) -> Self {
		let haptic_capability = haptics::capability(&state.activity);
		Self {
			#[cfg(feature = "webview")]
			webviews: super::webview::Views::new(&state.activity)
				.expect("register Android web view callbacks"),
			state,
			haptic_capability,
		}
	}

	/// The `ANativeWindow*` of the activity's window, for
	/// `stencil_gfx::Surface::from_android_window`: valid until
	/// [`App::surface_destroyed`](crate::App::surface_destroyed).
	///
	/// # Panics
	/// Outside [`App::attached`](crate::App::attached) and
	/// [`App::surface_created`](crate::App::surface_created), while the
	/// activity has no window.
	pub fn native_window(&self) -> NonNull<c_void> {
		self
			.state
			.window
			.borrow()
			.as_ref()
			.expect("the activity has a window while its surface is created")
			.ptr()
			.cast()
	}

	/// Refresh rate of the window's current display (not the app's frame cap).
	pub fn refresh_hz(&self) -> f64 {
		let period = self.state.frames.period();
		if period > 0 { 1e9 / period as f64 } else { 0.0 }
	}

	/// Whether animation frames run: false in the background, without a
	/// window and while its content is empty.
	pub fn drawable(&self) -> bool {
		self.state.drawable()
	}

	/// Always `true`: Choreographer paces frames; the swapchain owns its
	/// buffers.
	pub const fn can_present(&self) -> bool {
		true
	}

	/// Visible content size in points, inside the system bars and above
	/// the software keyboard; the native surface can be larger.
	pub fn size(&self) -> Size {
		self.state.size.get().as_size()
	}

	/// The full native swapchain extent in device pixels.
	pub fn surface_size(&self) -> [u32; 2] {
		self.state.surface_size.get()
	}

	/// Content placement `[left, top, width, height]` in device pixels
	/// inside the native surface. Pointer events are already relative to it.
	pub fn content_rect(&self) -> [u32; 4] {
		self.state.content.get()
	}

	/// Device pixels per point (the display's density over 160 dpi).
	pub fn scale(&self) -> f64 {
		self.state.scale.get()
	}

	/// Current time in seconds on `CLOCK_MONOTONIC`, input events' clock.
	pub fn now(&self) -> f64 {
		now()
	}

	/// Requests a [`frame`](crate::App::frame) at the next display refresh.
	pub fn request_frame(&mut self) {
		self.state.frame.set(true);
	}

	/// As [`Self::request_frame`]: [`Self::can_present`] never says no.
	pub fn request_frame_when_presentable(&mut self) {
		self.request_frame();
	}

	/// Releases the launch screen only after a successful native present: the
	/// window driver reports each frame until one presented. A skipped first
	/// frame retries at the next refresh, not after a fixed delay.
	pub fn startup_frame(&mut self, presented: bool) {
		if !self.state.starting.get() {
			return;
		}
		if !presented {
			self.request_frame();
			return;
		}
		self.state.starting.set(false);
		// StencilActivity's pre-draw gate lives on the Java UI thread.
		on_ui_thread(&self.state.activity, "release the launch screen", |env, activity| {
			env.call_method(activity, jni_str!("firstFramePresented"), jni_sig!("()V"), &[])?;
			Ok(())
		});
	}

	/// Runs requested frames on every n-th display refresh at most; `None`:
	/// every refresh. Synchronous resize frames and frames for a returned
	/// drawable are exempt.
	pub fn set_frame_limit(&mut self, hz: Option<f64>) {
		if self.state.frame_gate.set_limit(hz) {
			let window = self.state.window.borrow();
			if let Some(window) = window.as_ref() {
				self.state.frames.configure(
					&self.state.activity,
					window,
					self.state.frame_gate.limit(),
				);
				if let Some(frame_rate) = self.state.frame_rate.get() {
					let rate = refresh::surface_vote(
						self.state.frames.base_hz(),
						Some(frame_rate),
						self.state.frame_gate.limit(),
					);
					self.state.frames.set_surface_rate(window, rate);
				}
			}
		}
	}

	/// Hints the display's seamless refresh rate while the app needs no more
	/// (paced ambient animation or idle), letting an LTPO/120 Hz panel step
	/// down to 30 or 60 Hz; `None` restores the user's frame limit (or the
	/// display's configured baseline rate).
	pub fn set_frame_rate(&mut self, hz: Option<f64>) {
		if self.state.frame_rate.replace(hz) == hz {
			return;
		}
		let window = self.state.window.borrow();
		let Some(window) = window.as_ref() else {
			return;
		};
		let rate =
			refresh::surface_vote(self.state.frames.base_hz(), hz, self.state.frame_gate.limit());
		self.state.frames.set_surface_rate(window, rate);
	}

	/// Requests a frame after `seconds` (an earlier pending request wins).
	pub fn request_frame_after(&mut self, seconds: f64) {
		if seconds <= 0.0 {
			self.request_frame();
			return;
		}
		let due = now() + seconds;
		if self.state.due.get().is_none_or(|pending| due < pending) {
			self.state.due.set(Some(due));
		}
	}

	/// A handle other threads use to wake the app on the main thread
	/// ([`App::wake`](crate::App::wake)).
	pub fn proxy(&self) -> Proxy {
		Proxy {
			waker:  self.state.activity.create_waker(),
			queued: Arc::clone(&self.state.wake_queued),
		}
	}

	/// No-op: the system sizes the activity's window.
	pub const fn set_content_size(&mut self, _size: Size) {}

	/// No-op: the window has no material to trade for a blur.
	pub const fn set_backdrop(&mut self, _backdrop: Backdrop) {}

	/// Always `false`: the window is not resized live by a pointer.
	pub const fn live_resizing(&self) -> bool {
		false
	}

	/// Whether the software keyboard slides in or out: until it has landed,
	/// the window's height follows it frame by frame.
	pub fn keyboard_slides(&self) -> bool {
		self.state.foot.get().is_some()
	}

	/// Always `false`: the window has no full-screen mode of its own.
	pub const fn is_fullscreen(&self) -> bool {
		false
	}

	/// Always 0: there are no traffic lights.
	pub const fn traffic_lights_inset(&self) -> f64 {
		0.0
	}

	/// No-op: there is no titlebar.
	pub const fn set_titlebar_height(&mut self, _height: f64) {}

	/// No-op: the system draws the mouse pointer.
	pub const fn set_cursor(&mut self, _cursor: Cursor) {}

	/// No-op: see [`Self::set_cursor`].
	pub const fn hide_pointer(&mut self) {}

	/// No-op: the system places the window.
	pub const fn begin_window_drag(&mut self) {}

	/// No-op: there is no titlebar.
	pub const fn titlebar_double_click(&mut self) {}

	/// Focuses (`Some`) or blurs (`None`) the Android input connection.
	/// Keyboard commits arrive as [`Event::Text`](crate::Event::Text), and
	/// compositions as [`Event::Preedit`](crate::Event::Preedit). A finger
	/// tap shows the software keyboard; blurring hides it. Focus moving to
	/// another input ([`TextInput::element`]) restarts the connection.
	///
	/// The keyboard reads and edits the focused [`TextInput::field`]: its
	/// edits arrive as [`Event::SelectText`](crate::Event::SelectText)
	/// followed by the text, composition or Backspace that replaces the
	/// selection, and the app answers each with the field's new state before
	/// it returns. A prose field ([`TextInput::autocorrect`]) gets the
	/// keyboard's suggestions and autocorrection, a secret one
	/// ([`TextInput::secret`]) a password keyboard. Focus moving or the
	/// field's text or selection changing closes the edit menu.
	pub fn set_text_input(&mut self, input: Option<&TextInput>) {
		let edited = self.state.ime.set_field(
			input.and_then(|input| input.field.as_ref()),
			input.is_some_and(|input| input.autocorrect),
		);
		self
			.state
			.ime
			.set_secret(input.is_some_and(|input| input.secret));
		let element = input.map(|input| input.element);
		let was = self.state.text_input.replace(element);
		if element.is_none() || was.is_none() {
			self.state.touched.set(false);
		}
		self.state.sync_keyboard(false);
		self.state.ime.push_field(&self.state.activity);
		if edited || was != element {
			self.state.hide_edit_menu();
		}
	}

	/// A finger or pen tapped (a press that clicked, reported after the text
	/// input it focused): a finger's brings the software keyboard up over a
	/// focused field; a pan or long press reports none, so it brings none.
	pub fn tapped(&mut self, kind: crate::PointerType) {
		if kind == crate::PointerType::Touch {
			self.state.touched.set(true);
			self.state.sync_keyboard(true);
		}
	}

	/// Always `true`: the keyboard reads and edits the focused field
	/// ([`TextInput::field`]), so its suggestions replace the words it
	/// sees.
	pub const fn reads_text_fields(&self) -> bool {
		true
	}

	/// Shows the system's floating text toolbar beside `menu.rect` (view
	/// points) with the items it offers; a pick arrives as its
	/// [`Event::Command`](crate::Event::Command). The next touch closes it,
	/// as does a change of focus or of the field's text or selection
	/// ([`Self::set_text_input`]).
	pub fn show_edit_menu(&mut self, menu: &crate::EditMenu) {
		if !(menu.cut || menu.copy || menu.paste || menu.select_all) {
			self.state.hide_edit_menu();
			return;
		}
		let rect = menu.rect;
		let lo = self.state.window_px(rect.x, rect.y);
		let hi = self.state.window_px(rect.x + rect.w, rect.y + rect.h);
		let menu = *menu;
		self.state.edit_menu.set(true);
		on_ui_thread(&self.state.activity, "show the edit menu", move |env, activity| {
			env.call_method(activity, jni_str!("showEditMenu"), jni_sig!("(FFFFZZZZ)V"), &[
				JValue::Float(lo.x),
				JValue::Float(lo.y),
				JValue::Float(hi.x),
				JValue::Float(hi.y),
				JValue::Bool(menu.cut),
				JValue::Bool(menu.copy),
				JValue::Bool(menu.paste),
				JValue::Bool(menu.select_all),
			])?;
			Ok(())
		});
	}

	/// Magnifies the text around `at` (view points) above it, as a dragged
	/// selection handle does, or (`None`) stops: the system `Magnifier`,
	/// best effort (a window it cannot copy from shows none).
	pub fn show_loupe(&mut self, at: Option<crate::Vec2>) {
		let (shown, at) = match at {
			Some(at) => (true, self.state.window_px(at.x, at.y)),
			None => (false, crate::Vec2::ZERO),
		};
		on_ui_thread(&self.state.activity, "show the loupe", move |env, activity| {
			env.call_method(activity, jni_str!("showLoupe"), jni_sig!("(ZFF)V"), &[
				JValue::Bool(shown),
				JValue::Float(at.x),
				JValue::Float(at.y),
			])?;
			Ok(())
		});
	}

	/// No-op: nothing asks for handwriting targets
	/// ([`Event::FindTextFields`](crate::Event::FindTextFields)).
	pub const fn set_text_fields(&mut self, _fields: &[TextFieldFrame]) {}

	/// Whether the keyboard composes in the focused input (`on`), or types
	/// each key at once (raw keys: no word held back until it is finished,
	/// no suggestions), as terminals that read keys want. Only an input
	/// whose app owns its text (no [`TextInput::field`]: a terminal's cells)
	/// takes raw keys; a field the keyboard reads keeps its connection.
	/// A change starts a new connection, so the keyboard reads it.
	pub fn set_ime(&mut self, on: bool) {
		if self.state.ime.set_raw(!on) {
			self.state.sync_keyboard(false);
		}
	}

	/// Drops the composition the keyboard holds, committing nothing: the
	/// app committed it itself. The input connection starts again, the old
	/// one's composition going nowhere. So does the text it committed letter
	/// by letter, without a composition: a correction would replace whatever
	/// is before the cursor now.
	pub fn end_composition(&mut self) {
		self.state.ime.restart();
		self.state.sync_keyboard(false);
	}

	/// Keeps system-bar icons legible over the document's background.
	pub fn set_background(&mut self, color: stencil_color::Rgba) {
		let [r, g, b, _] = color.0;
		// Match iOS's status-bar contrast convention.
		let light = 0.2126 * r + 0.7152 * g + 0.0722 * b >= 0.5;
		if self.state.light_bars.replace(Some(light)) == Some(light) {
			return;
		}
		on_ui_thread(&self.state.activity, "set system-bar icon contrast", move |env, activity| {
			let window = env
				.call_method(activity, jni_str!("getWindow"), jni_sig!("()Landroid/view/Window;"), &[])?
				.l()?;
			let decor = env
				.call_method(&window, jni_str!("getDecorView"), jni_sig!("()Landroid/view/View;"), &[])?
				.l()?;
			let flags = env
				.call_method(&decor, jni_str!("getSystemUiVisibility"), jni_sig!("()I"), &[])?
				.i()?;
			// LIGHT_STATUS_BAR and LIGHT_NAVIGATION_BAR, supported on every
			// Android version we ship. Preserve layout/IME flags.
			const LIGHT_BARS: i32 = 0x2000 | 0x10;
			let flags = if light {
				flags | LIGHT_BARS
			} else {
				flags & !LIGHT_BARS
			};
			env.call_method(&decor, jni_str!("setSystemUiVisibility"), jni_sig!("(I)V"), &[
				JValue::Int(flags),
			])?;
			Ok(())
		});
	}

	/// Whether the software keyboard is up over the window, which ends above
	/// it. [`App::wake`](crate::App::wake) follows a change.
	pub fn keyboard_up(&self) -> bool {
		super::ime::keyboard_visible()
	}

	/// No-op: the window stops above the navigation bar.
	pub const fn set_under_home_indicator(&mut self, _under: bool) {}

	/// Always 0: see [`Self::set_under_home_indicator`].
	pub const fn home_indicator(&self) -> f64 {
		0.0
	}

	/// No-op: the window starts below the status bar.
	pub const fn set_under_status_bar(&mut self, _under: bool) {}

	/// Always 0: see [`Self::set_under_status_bar`].
	pub const fn status_bar(&self) -> f64 {
		0.0
	}

	/// The first Android clipboard item's coerced text. An empty string is
	/// distinct from an absent clip; unavailable or denied reads return
	/// `None`, as does an item that is only a copied picture.
	pub fn clipboard_text(&self) -> Option<String> {
		super::clipboard::text(&self.state.activity)
	}

	/// Replaces the Android primary clip with plain text, including empty text.
	pub fn set_clipboard_text(&mut self, text: &str) {
		super::clipboard::set_text(&self.state.activity, text);
	}

	/// The first Android clipboard item's text and HTML, and the first
	/// copied picture among the items (a `content://` URI of an image type)
	/// decoded as the image; an item that is only a picture has no text.
	/// Other files and arbitrary provider-backed formats are not transferred.
	pub fn clipboard(&self) -> ClipboardData {
		super::clipboard::read(&self.state.activity)
	}

	/// Every flavor on the clipboard but the image, left `None`: what a
	/// paste that hands the picture on as it was copied reads
	/// ([`Clipboard::data_undecoded`](crate::Clipboard::data_undecoded)).
	///
	/// Android: [`Self::clipboard`] with `image` dropped.
	pub fn clipboard_undecoded(&self) -> ClipboardData {
		ClipboardData { image: None, ..self.clipboard() }
	}

	/// The actual primary clip's MIME types, including unsupported formats.
	pub fn clipboard_types(&self) -> Vec<String> {
		super::clipboard::types(&self.state.activity)
	}

	/// Requested, advertised `text/plain` and `text/html` values as UTF-8,
	/// and the copied picture's bytes as they were copied under its own type
	/// (`image/png`, `image/jpeg`, `image/gif` or `image/webp`), in clipboard
	/// MIME order. Unsupported or unreadable values are omitted.
	pub fn clipboard_flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		super::clipboard::flavors(&self.state.activity, types)
	}

	/// Writes text and HTML together; equivalent UTF-8 custom flavors are
	/// accepted when the standard fields are absent. Empty data clears the
	/// primary clip. Images, files and other custom flavors are ignored and
	/// logged; unsupported-only data leaves the existing clip unchanged.
	pub fn set_clipboard(&mut self, data: &ClipboardData) {
		super::clipboard::write(&self.state.activity, data);
	}

	/// Always `false`: the system's animation scale is not read yet.
	pub const fn reduce_motion(&self) -> bool {
		false
	}

	/// Always `true`: surfaces draw opaque, without backdrop blur. A blurred
	/// surface blurs what scrolls under it again every frame, which costs a
	/// phone's GPU more than a refresh leaves it once the phone is warm.
	/// Requires `reduce-transparency`.
	#[cfg(feature = "reduce-transparency")]
	pub const fn reduce_transparency(&self) -> bool {
		true
	}

	/// Always `false`: the system's high-contrast text is not read yet.
	pub const fn increase_contrast(&self) -> bool {
		false
	}

	/// Always `false`.
	pub const fn differentiate_without_color(&self) -> bool {
		false
	}

	/// Whether the night theme is in effect; changes arrive as
	/// [`Event::Appearance`](crate::Event::Appearance).
	pub fn dark_appearance(&self) -> bool {
		self.state.dark.get()
	}

	/// Always `false`: the host has no accessibility adapter on Android.
	pub const fn accessibility_active(&self) -> bool {
		false
	}

	/// Ignored: see [`accessibility_active`](Self::accessibility_active).
	pub fn update_accessibility(&mut self, update: accesskit::TreeUpdate) {
		drop(update);
	}

	/// The window menu (`None` removes it): no menu shows, but its
	/// accelerators apply to the keys the app leaves unconsumed.
	pub fn set_menu(&mut self, menu: Option<&Menu>) {
		let entries = menu
			.map_or_default(|menu| menu::resolve(menu, Target::Linux, &crate::app_identity().name));
		self.state.menu.replace(entries);
	}

	/// Closes at once: Android has no native context menu (the app draws
	/// its own, see [`end_drawn_menu`](Self::end_drawn_menu));
	/// [`Event::MenuClosed`](crate::Event::MenuClosed) follows.
	pub fn popup_menu(&mut self, _menu: &Menu, _at: Vec2) {
		self.state.post(Event::MenuClosed);
	}

	/// No-op: no native context menu is ever open (see
	/// [`popup_menu`](Self::popup_menu)).
	pub const fn close_popup_menu(&mut self) {}

	/// Ends a context menu the app drew in its document as a native one
	/// ends, after the current callback: the chosen row's
	/// [`Event::Menu`](crate::Event::Menu), or its Edit role as
	/// [`Event::Command`](crate::Event::Command) (other roles do nothing),
	/// then [`Event::MenuClosed`](crate::Event::MenuClosed). `None` ends it
	/// without a choice.
	pub fn end_drawn_menu(&mut self, chosen: Option<menu::Command>) {
		match chosen {
			Some(menu::Command::Id(id)) => self.state.post(Event::Menu(id)),
			Some(menu::Command::Role(role)) => {
				if let Some(edit) = super::input::edit_role(role) {
					self.state.post(Event::Command(edit));
				}
			},
			None => {},
		}
		self.state.post(Event::MenuClosed);
	}

	/// No-op: Android has no Dock.
	#[cfg(feature = "tray")]
	pub const fn set_dock_menu(&mut self, _menu: Option<&Menu>) {}

	/// No-op: the window always takes touches.
	pub const fn set_click_through(&mut self, _on: bool) {}

	/// No-op: Android has no status items.
	#[cfg(feature = "tray")]
	pub const fn set_tray(&mut self, _tray: Option<&Tray>) {}

	/// No-op: the window takes no system drops.
	pub const fn set_drop_operation(&mut self, _op: Option<DropOp>) {}

	/// Opens the system picker of the dialog's [`source`](OpenDialog::source)
	/// (`picker`), answering with what was chosen as blobs, never paths: the
	/// photo picker's pictures, the one picture the system's camera app took
	/// (a JPEG, upright), or the document picker's files as they are, of the
	/// types `filters` name when each extension has a MIME type. Opening
	/// another answers one still open with nothing. Picking directories
	/// ([`Pick::Directories`] from [`PickSource::Files`]) answers
	/// [`DialogResult::Open`] with nothing at once: the system's folder
	/// picker is not reached yet.
	pub fn open_dialog(&mut self, dialog: &OpenDialog) -> DialogId {
		if dialog.source == PickSource::Files && dialog.pick == Pick::Directories {
			return self.answer(DialogResult::Open { files: Vec::new(), blobs: Vec::new() });
		}
		let id = DialogId::next();
		super::picker::open(&self.state.activity, id, dialog);
		id
	}

	/// Answers [`DialogResult::Save`] with `None` at once.
	pub fn save_dialog(&mut self, _dialog: &SaveDialog) -> DialogId {
		self.answer(DialogResult::Save(None))
	}

	/// Answers [`DialogResult::Written`] with an error at once.
	pub fn save_file(&mut self, _dialog: &SaveDialog, _contents: Contents) -> DialogId {
		self.answer(DialogResult::Written(Err(
			stencil_i18n::tr!("dialog.android_save_unsupported").into_owned(),
		)))
	}

	/// Answers [`DialogResult::Unshown`] so the caller can draw its own alert.
	pub fn message_box(&mut self, _message: &MessageBox) -> DialogId {
		self.answer(DialogResult::Unshown)
	}

	/// Posts the answer `result` to a new dialog.
	fn answer(&self, result: DialogResult) -> DialogId {
		let id = DialogId::next();
		self.state.post(Event::Dialog { id, result });
		id
	}

	/// Opens `url` in the app the system picks for it (`Intent.ACTION_VIEW`),
	/// on the UI thread; a link no app opens is only logged.
	///
	/// # Errors
	/// Never: the activity opens it later.
	pub fn open_url(&mut self, url: &str) -> Result<(), HostError> {
		let url = url.to_owned();
		on_ui_thread(&self.state.activity, "open a link", move |env, activity| {
			let url = env.new_string(&url)?;
			env.call_method(activity, jni_str!("openUrl"), jni_sig!("(Ljava/lang/String;)V"), &[
				JValue::Object(&url),
			])?;
			Ok(())
		});
		Ok(())
	}

	/// Opens the file at `path` in the app the system picks for its type
	/// (`Intent.ACTION_VIEW` over `StencilShareProvider`'s URI, which lends
	/// that app the file read-only), on the UI thread; a file no app opens is
	/// only logged.
	///
	/// # Errors
	/// [`HostError::Failed`] when `path` cannot be read;
	/// [`HostError::Unsupported`] for a folder, which Android has no app to
	/// show.
	pub fn open_path(&mut self, path: &Path) -> Result<(), HostError> {
		let meta = std::fs::metadata(path).map_err(|err| HostError::Failed(err.to_string()))?;
		if meta.is_dir() {
			return Err(HostError::Unsupported);
		}
		let path = path.to_string_lossy().into_owned();
		on_ui_thread(&self.state.activity, "open a file", move |env, activity| {
			let path = env.new_string(&path)?;
			env.call_method(activity, jni_str!("openPath"), jni_sig!("(Ljava/lang/String;)V"), &[
				JValue::Object(&path),
			])?;
			Ok(())
		});
		Ok(())
	}

	/// Revealing paths is not supported.
	///
	/// # Errors
	/// Always [`HostError::Unsupported`].
	pub const fn reveal_path(&mut self, _path: &Path) -> Result<(), HostError> {
		Err(HostError::Unsupported)
	}

	/// Fails: Android has no trash (the free
	/// [`trash`](stencil_os::trash::trash)).
	///
	/// # Errors
	/// Always.
	pub fn trash_path(&mut self, path: &Path) -> Result<(), HostError> {
		crate::host_trash::trash_path(path)
	}

	/// Shows the system's share sheet for `data` (`anchor` is unused: the
	/// sheet rises from the screen's foot).
	/// [`Event::ShareFinished`](crate::Event::ShareFinished) follows with the
	/// package of the app picked, or `None` when dismissed.
	///
	/// # Errors
	/// [`HostError::Failed`] for empty `data`.
	#[cfg(feature = "share")]
	pub fn share(&mut self, data: &ShareData, _anchor: Rect) -> Result<(), HostError> {
		if data.is_empty() {
			return Err(HostError::Failed(stencil_i18n::tr!("share.empty").into_owned()));
		}
		super::share::share(&self.state.activity, data);
		Ok(())
	}

	/// No-op: phones have no system beep.
	pub const fn beep(&mut self) {}

	/// Whether the device has a vibrator (`Vibrator.hasVibrator`, asked at
	/// launch), without playing anything: [`HapticCapability::Available`] or
	/// [`HapticCapability::Unsupported`], or
	/// [`HapticCapability::Unverified`] when the question failed.
	pub const fn haptic_capability(&self) -> HapticCapability {
		self.haptic_capability
	}

	/// Performs `feedback` through `View.performHapticFeedback` on the decor
	/// view, with the closest `HapticFeedbackConstants` value for the
	/// device's API level (see [`HapticFeedback`] for the mapping). The
	/// user's touch-feedback setting is honored, never overridden; a
	/// refusal is logged, since the call runs on the Java UI thread after
	/// this returns.
	///
	/// # Errors
	/// [`HostError::Unsupported`] on devices without a vibrator.
	/// [`HapticOutcome::Submitted`] means handed to the UI thread, not felt.
	pub fn haptic(&mut self, feedback: HapticFeedback) -> Result<HapticOutcome, HostError> {
		if self.haptic_capability == HapticCapability::Unsupported {
			return Err(HostError::Unsupported);
		}
		haptics::perform(&self.state.activity, feedback);
		Ok(HapticOutcome::Submitted)
	}

	/// No-op: the app is in front whenever it can take input.
	pub const fn activate_app(&mut self) {}

	/// No-op: Home sends the app to the background.
	pub const fn hide_app(&mut self) {}

	/// Posts `notification` to the system's shade (`NotificationManager`),
	/// replacing one with the same id, whether or not the activity is on
	/// screen.
	///
	/// The subtitle shows beside the app's name and the body expands. The
	/// notification goes to its [`channel`](Notification::channel), created
	/// when new (urgent ones interrupt), or to a default channel named
	/// after the app. A silent one makes no sound and shows no heads-up
	/// whatever its channel does. Its status bar icon is the app's drawable
	/// `ic_notification`, else the app's own icon.
	///
	/// A tap brings the activity forward and a button does not; both arrive
	/// as [`Event::NotificationClicked`](crate::Event::NotificationClicked)
	/// and take the notification out of the shade. A button that asks to
	/// [`unlock`](crate::NotificationAction::unlock) has the device
	/// unlocked first (Android 12+). When the system ended the process
	/// since the post, a tap launches the app, which hears the click once
	/// it is attached; a button's press is dropped and leaves the
	/// notification in place, as nothing native runs to hear it.
	///
	/// Android 13+ asks the user before the first one shows: the first post
	/// made while the activity has focus opens the dialog (as
	/// [`Self::request_notification_permission`] does ahead of it), and
	/// that post and those after it wait for the answer, dropped when it is
	/// no.
	///
	/// # Errors
	/// [`HostError::Failed`] when the user turned the app's notifications
	/// off or refused them, or when the system refuses the post.
	#[cfg(feature = "notifications")]
	pub fn notify(&mut self, notification: &Notification) -> Result<(), HostError> {
		super::notify::post(notification)
	}

	/// Asks the user to allow notifications ahead of the first post, so
	/// one posted while the app is off screen can show: the system's dialog
	/// on Android 13+, unless the user answered it before or notifications
	/// are allowed. No-op before Android 13, which has nothing to ask. The
	/// answer is not reported: a post after a refusal fails.
	#[cfg(feature = "notifications")]
	pub fn request_notification_permission(&mut self) {
		super::notify::request_permission();
	}

	/// Removes the notification `id` from the shade, or from those waiting
	/// for the permission answer. No-op without one.
	#[cfg(feature = "notifications")]
	pub fn remove_notification(&mut self, id: &str) {
		super::notify::remove(id);
	}

	/// Registers with Firebase Cloud Messaging and reports the registration
	/// token ([`PushService::Fcm`](crate::PushService::Fcm)) as
	/// [`Event::PushToken`](crate::Event::PushToken): the one the app has
	/// now, and again each one Firebase replaces it with while the app
	/// runs. A first registration can report its token twice. A token
	/// replaced while the app does not run is not reported: ask again at
	/// the next start.
	///
	/// A failure arrives as the event's error, worded for a settings
	/// screen: the APK was built without a Firebase project
	/// (`tools/android/build.sh` without `TERN_ANDROID_GOOGLE_SERVICES`)
	/// and has no push service, the device has no Google Play services,
	/// or Google's servers cannot be reached or refuse.
	#[cfg(feature = "notifications")]
	pub fn register_push(&mut self) {
		super::push::register();
	}

	/// Replaces the keys pushed notifications open with: one per grant,
	/// each with the name of its host. No keys forgets them all.
	///
	/// A pushed message reaches the APK's messaging service whether or not
	/// the app runs, often in a process the system started for the message
	/// alone, where no native code is loaded. So the keys go to a file of
	/// the app's own (written whole or not at all, in the directory the
	/// system keeps out of backups and device transfers), and the service
	/// does the rest in Java: it ignores a message whose id is not
	/// `<grant>.pane-<number>` for its grant (nothing pushed replaces a
	/// notification from [`Self::notify`]), opens it with the grant's key,
	/// drops one whose `seq` is not above the last it showed for that
	/// grant and id, and posts the text under the message's id with the
	/// key's [`host`](PushKey::host) as sub text, to the urgent channel
	/// `needs-you` for a pane that waits and to `turns` otherwise. The
	/// kind `clear`, sealed and numbered like the rest, takes that
	/// notification away. A message for a grant without a key, or one
	/// that does not open, shows and removes nothing; neither
	/// does any while the app's notifications are off, as only the
	/// activity can ask for them
	/// ([`Self::request_notification_permission`]).
	///
	/// A tap opens the app and arrives as
	/// [`Event::NotificationClicked`](crate::Event::NotificationClicked)
	/// with the message's id, as for a notification from [`Self::notify`].
	/// Pushed notifications carry no buttons.
	#[cfg(feature = "notifications")]
	pub fn set_push_keys(&mut self, keys: &[PushKey]) {
		super::push::set_keys(keys);
	}

	/// Whether a live activity would show: the user allows the app's
	/// notifications and did not turn the channel `live-update` off. Every
	/// supported Android has them; only Android 16 promotes them.
	#[cfg(feature = "notifications")]
	pub fn live_activities(&self) -> bool {
		super::live::enabled()
	}

	/// Shows `activity`'s content state as its grant's live activity,
	/// starting it or replacing what it showed: an ongoing notification
	/// tagged `<grant>.activity` on the high-importance channel
	/// `live-update`, which Android 16 promotes to a Live Update (a status
	/// bar chip with the elapsed time, or `Allow?` while an approval
	/// waits).
	///
	/// What it says comes from the state's sealed text, opened with the
	/// grant's key ([`Self::set_push_keys`], which must hold it first);
	/// the members beside it are not read. The title is the agent's
	/// label and the text the agent's message. The sub text is the key's
	/// [`host`](PushKey::host), the phone's own label for it as on pushed
	/// notifications, never the name the text gives the host. The
	/// notification is ongoing and counts the time while an agent works
	/// or waits. It sounds and peeks when
	/// [`alert`](LiveActivity::alert) is set, each time, and is silent
	/// otherwise. A state whose sealed `seq` is not above the last one
	/// shown for the grant, by the app or by a push, is not shown. Android
	/// has no stale view: [`stale_s`](LiveActivity::stale_s) is not used,
	/// and what shows stays until the next state.
	///
	/// A tap opens the app and arrives as
	/// [`Event::NotificationClicked`](crate::Event::NotificationClicked)
	/// with that tag. An approval the text carries, while it says the
	/// agent waits and until it expires, adds Allow and Deny, which open
	/// the app too, unlocking the device first, and arrive as
	/// [`Event::LiveActivityAnswer`](crate::Event::LiveActivityAnswer),
	/// also when the system had ended the process. There is no token:
	/// [`Event::LiveActivityToken`](crate::Event::LiveActivityToken) is
	/// never sent, and a host's pushes reach the messaging service, which
	/// shows them the same way unless the user is in the app.
	///
	/// # Errors
	/// [`LiveActivityError::Disabled`] while the user has the app's
	/// notifications or that channel off, [`LiveActivityError::State`]
	/// when the state's text does not open with the grant's key or is not
	/// one this build reads, [`LiveActivityError::System`] when the system
	/// refuses the post.
	#[cfg(feature = "notifications")]
	pub fn live_activity(&mut self, activity: &LiveActivity) -> Result<(), LiveActivityError> {
		super::live::show(activity)
	}

	/// Ends the live activity of the grant `id`: at once for
	/// [`LiveActivityEnd::Now`], else the notification stops being ongoing
	/// and counting and the system removes it after that many seconds.
	/// Until then it shows `state`, or what it showed when there is none
	/// (or its text does not open, or it is not newer). No-op without one.
	#[cfg(feature = "notifications")]
	pub fn end_live_activity(&mut self, id: &str, state: Option<&str>, end: LiveActivityEnd) {
		super::live::end(id, state, end);
	}

	/// No-op: the system ends the activity.
	pub const fn quit(&mut self) {}

	/// No-op: the activity's one window is the system's to close.
	pub const fn close(&mut self) {}

	/// No-op: launchers badge apps from their notifications.
	pub const fn set_badge(&mut self, _text: Option<&str>) {}

	/// Android supports runtime launcher icon switching via `<activity-alias>`.
	pub const fn app_icon_supported(&self) -> bool {
		true
	}

	/// Switches the active launcher `<activity-alias>` via
	/// `StencilActivity.setAppIcon`; a refusal arrives as
	/// [`Event::AppIconFinished`](crate::Event::AppIconFinished) with the icon
	/// that stayed.
	pub fn set_app_icon(&mut self, choice: Option<&crate::AppIconChoice>) {
		let name = choice.and_then(|c| c.alternate).unwrap_or("");
		let refused = self.state.icon_refusals.0.clone();
		let waker = self.state.activity.create_waker();
		on_ui_thread(&self.state.activity, "set the app icon", move |env, activity| {
			let name = env.new_string(name)?;
			let error = env
				.call_method(
					activity,
					jni_str!("setAppIcon"),
					jni_sig!("(Ljava/lang/String;)Ljava/lang/String;"),
					&[JValue::Object(&name)],
				)?
				.l()?;
			if error.is_null() {
				return Ok(());
			}
			let error = env.cast_local::<JString>(error)?.try_to_string(env)?;
			let active = env
				.call_method(
					activity,
					jni_str!("alternateAppIcon"),
					jni_sig!("()Ljava/lang/String;"),
					&[],
				)?
				.l()?;
			let active = if active.is_null() {
				None
			} else {
				Some(env.cast_local::<JString>(active)?.try_to_string(env)?)
			};
			if refused.send(IconRefusal { active, error }).is_ok() {
				waker.wake();
			}
			Ok(())
		});
	}

	/// No-op: Android has no attention request.
	pub const fn request_attention(&mut self, _critical: bool) {}

	/// No-op: the app icon shows no progress.
	pub const fn set_progress(&mut self, _progress: Progress) {}

	/// No-op: the task's label is the manifest's.
	pub const fn set_title(&mut self, _title: &str) {}

	/// No-op: Android has no proxy icon.
	pub const fn set_represented_path(&mut self, _path: Option<&Path>) {}

	/// No-op: Android has no edited dot.
	pub const fn set_edited(&mut self, _edited: bool) {}

	/// No-op: Android keeps no recent documents per app.
	pub const fn add_recent_document(&mut self, _path: &Path) {}

	/// No-op: see [`add_recent_document`](Self::add_recent_document).
	pub const fn clear_recent_documents(&mut self) {}

	/// Global shortcuts do not exist on Android.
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

	/// Always `None`: Android does not tell apps how long the user has been
	/// idle.
	pub const fn idle_seconds(&self) -> Option<f64> {
		None
	}

	/// Always `None`: the theme's accent is not read yet.
	pub const fn accent_color(&self) -> Option<stencil_color::Rgba> {
		None
	}

	/// The window's display: the window's bounds as its frame and work area,
	/// and its scale.
	pub fn displays(&self) -> Vec<Display> {
		let size = self.state.size.get();
		let frame = Rect::from_origin_size(Vec2::ZERO, size.as_size());
		vec![Display { frame, work_area: frame, scale: self.state.scale.get(), primary: true }]
	}

	/// Where the mouse is while over the window; `None` for touches.
	pub fn cursor_position(&self) -> Option<Vec2> {
		self.state.mouse.get().map(DVec2::as_vec2)
	}

	/// Keeps the screen on while `Some` (`FLAG_KEEP_SCREEN_ON`); `None` lets
	/// it sleep again.
	pub fn prevent_sleep(&mut self, keep: Option<KeepAwake>) {
		let flag = WindowManagerFlags::KEEP_SCREEN_ON;
		tracing::debug!(prevented = keep.is_some(), "display sleep prevention set");
		if keep.is_some() {
			self
				.state
				.activity
				.set_window_flags(flag, WindowManagerFlags::empty());
		} else {
			self
				.state
				.activity
				.set_window_flags(WindowManagerFlags::empty(), flag);
		}
	}

	/// No-op: Android has no system-wide keyboard monitoring to guard
	/// against.
	pub const fn set_secure_input(&mut self, _on: bool) {}

	/// Loads directly in Android's `WebView`. Named and private pages
	/// require a provider that supports separate profiles.
	#[cfg(feature = "webview")]
	pub fn create_webview(
		&mut self,
		url: &str,
		rect: Rect,
		store: crate::WebStore<'_>,
		_proxy: Option<crate::WebProxy<'_>>,
		_needs: crate::WebNeeds,
	) -> WebViewId {
		self.webviews.create(&self.state, url, rect, store)
	}

	/// Nothing: Android's `WebView` offers apps no connecting to a server
	/// ahead of a page.
	#[cfg(feature = "webview")]
	pub const fn warm_web(&mut self, _store: crate::WebStore<'_>, _url: &str) {}

	/// Clears only the requested store. Private pages own their data until
	/// close.
	#[cfg(feature = "webview")]
	pub fn clear_web_data(&mut self, store: crate::WebStore<'_>) {
		if store != crate::WebStore::Private {
			super::webview::Views::clear_data(&self.state, store);
		}
	}

	/// Answers at once that Android cannot drive pages
	/// ([`WebCall`](crate::WebCall)).
	#[cfg(feature = "webview-drive")]
	pub fn webview_call(
		&mut self,
		_id: WebViewId,
		_call: u64,
		_op: crate::WebCall,
	) -> Option<Result<crate::WebAnswer, String>> {
		Some(crate::webcall::unsupported())
	}

	/// Shows or hides the page and its input region together.
	#[cfg(feature = "webview")]
	pub fn set_webview_visible(&mut self, id: WebViewId, visible: bool) {
		self.webviews.visible(&self.state, id, visible);
	}

	/// No-op: a page here opens no windows of its own.
	#[cfg(feature = "webview")]
	pub const fn set_webview_popups(&mut self, _id: WebViewId, _on: bool) {}

	/// Loads `url` in the existing page.
	#[cfg(feature = "webview")]
	pub fn webview_navigate(&mut self, id: WebViewId, url: &str) {
		super::webview::Views::navigate(&self.state, id, url);
	}

	/// Moves through history, reloads or stops the page.
	#[cfg(feature = "webview")]
	pub fn webview_go(&mut self, id: WebViewId, nav: WebNav) {
		super::webview::Views::go(&self.state, id, nav);
	}

	/// Gives the page keyboard focus or returns it to the native content.
	#[cfg(feature = "webview")]
	pub fn focus_webview(&mut self, id: WebViewId, on: bool) {
		super::webview::Views::focus(&self.state, id, on);
	}

	/// Removes the page and stops accepting its callbacks.
	#[cfg(feature = "webview")]
	pub fn destroy_webview(&mut self, id: WebViewId) {
		self.webviews.destroy(&self.state, id);
	}

	/// Moves the page, retaining its previous style on a move alone.
	#[cfg(feature = "webview")]
	pub fn place_webview(&mut self, id: WebViewId, rect: Rect, look: Option<&crate::WebViewLook>) {
		self.webviews.place(&self.state, id, rect, look);
	}

	/// Stacks the pages back to front.
	#[cfg(feature = "webview")]
	pub fn order_webviews(&mut self, order: &[WebViewId]) {
		super::webview::Views::order(&self.state, order);
	}

	/// Asks the page for a still before a native overlay covers it.
	#[cfg(feature = "webview")]
	pub fn webview_snapshot(&mut self, id: WebViewId) {
		super::webview::Views::snapshot(&self.state, id);
	}

	/// Android has no in-app Web Inspector.
	#[cfg(feature = "webview")]
	pub fn inspect_webview(&mut self, _id: WebViewId) -> Option<crate::WebInspector> {
		Some(crate::WebInspector::Unavailable(stencil_i18n::tr!("system.unsupported").into_owned()))
	}

	/// No-op: there is no compositor transaction to open.
	pub const fn begin_geometry(&mut self) {}

	/// No-op: see [`Self::begin_geometry`].
	pub const fn commit_geometry(&mut self) {}

	/// Android composes the native surface and `WebView`s independently.
	#[cfg(feature = "webview")]
	pub const fn webviews_in_step(&self) -> bool {
		false
	}

	/// Always `true`: a web view is made at once.
	#[cfg(feature = "webview")]
	pub const fn webviews_ready(&self) -> bool {
		true
	}

	/// The Android layer supports zoom, not arbitrary CSS transforms.
	#[cfg(feature = "webview")]
	pub const fn webview_transforms(&self) -> bool {
		false
	}

	/// Android layers can fade over the native surface.
	#[cfg(feature = "webview")]
	pub const fn webview_alpha(&self) -> bool {
		true
	}

	/// Android `WebView`s can supply stills for previews and overlays.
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
	/// [`now`](Self::now)'s clock): its motion or key event's time; `None`
	/// outside them.
	pub fn event_time(&self) -> Option<f64> {
		self.state.event_time.get()
	}

	/// Always empty: Android predicts no samples.
	pub const fn predicted(&self) -> Vec<crate::PointerSample> {
		Vec::new()
	}

	/// Raw touches for the touch sequence in progress: while `raw`, every
	/// further finger is a touch pointer of its own instead of a pinch or a
	/// two-finger swipe (see the iOS host's).
	pub fn set_raw_touches(&mut self, raw: bool) {
		self.state.fingers.borrow_mut().set_raw(raw);
	}
}

/// Wakes the app on the main thread from any thread.
///
/// A [`wake`](Self::wake) wakes the activity's looper unless a wake already
/// waits there; the app drains all of its pending work per wake.
#[derive(Clone)]
pub struct Proxy {
	/// Wakes the activity's looper.
	waker:  AndroidAppWaker,
	/// A wake waits for the loop; shared by every proxy.
	queued: Arc<AtomicBool>,
}

impl Proxy {
	/// Schedules [`App::wake`](crate::App::wake) on the main thread.
	pub fn wake(&self) {
		if !self.queued.swap(true, Ordering::AcqRel) {
			self.waker.wake();
		}
	}
}

impl std::fmt::Debug for Proxy {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Proxy")
	}
}

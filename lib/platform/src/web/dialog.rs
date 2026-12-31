//! Dialogs in the browser: the open-file chooser is a hidden
//! `<input type=file>`, saving goes through the File System Access save
//! picker (else a download), and message boxes are an in-page modal drawn
//! like the context-menu overlay (see `menu`). Answers arrive as
//! [`Event::Dialog`] through the host's normal queue.

use std::{
	cell::{Cell, RefCell},
	collections::VecDeque,
	path::Path,
	rc::Weak,
};

use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{
	Blob, BlobPropertyBag, Document, File, HtmlAnchorElement, HtmlElement, HtmlInputElement,
	KeyboardEvent, Node,
};

use super::{
	drag,
	host::Host,
	menu::{PromisingElement, element, ensure_style},
	shared::{Handler, Listener, Shared, focus},
};
use crate::{
	Contents, DialogId, DialogResult, Event, FileFilter, MessageBox, MessageKind, OpenDialog, Pick,
	SaveDialog,
};

/// How long after the page regains focus with a file chooser open, and
/// neither a `change` nor a `cancel` event came, the chooser counts as
/// canceled, in ms (browsers without the `cancel` event).
const CANCEL_GRACE_MS: i32 = 1000;
/// How long a download's object URL stays valid after its click, in ms
/// (browsers fetch it after the click returns).
const DOWNLOAD_URL_MS: i32 = 60_000;
/// `id` of the injected message-box stylesheet.
const STYLE_ID: &str = "stencil-alert-style";
/// Class of a message-box button.
const BUTTON_CLASS: &str = "stencil-alert-button";

/// The message box's stylesheet, in the context menu's visual family:
/// system font at 13 px, a 12 px rounded translucent panel with backdrop
/// blur over a dimmed page, accent-colored default button, light and dark
/// schemes, no animation under Reduce Motion. The layer resets the UA
/// popover styles.
const STYLE: &str = include_str!("../../styles/dialog.css");

#[wasm_bindgen]
extern "C" {
	/// A window with the File System Access API's save picker.
	#[wasm_bindgen(extends = web_sys::Window)]
	type PickerWindow;

	/// `showSaveFilePicker(options)`: a promise of the chosen file's handle.
	#[wasm_bindgen(method, catch, js_name = showSaveFilePicker)]
	fn show_save_file_picker(this: &PickerWindow, options: &Object) -> Result<Promise, JsValue>;

	/// A `FileSystemFileHandle`.
	type FileHandle;

	/// `createWritable()`: a promise of a writable stream over the file.
	#[wasm_bindgen(method, catch, js_name = createWritable)]
	fn create_writable(this: &FileHandle) -> Result<Promise, JsValue>;

	/// A `FileSystemWritableFileStream`.
	type WritableFile;

	/// `write(data)`: a promise settled once the data is queued.
	#[wasm_bindgen(method, catch)]
	fn write(this: &WritableFile, data: &JsValue) -> Result<Promise, JsValue>;

	/// `close()`: a promise settled once the file is written.
	#[wasm_bindgen(method, catch)]
	fn close(this: &WritableFile) -> Result<Promise, JsValue>;

	/// `abort()`: discards what was written.
	#[wasm_bindgen(method, catch)]
	fn abort(this: &WritableFile) -> Result<Promise, JsValue>;
}

/// The page's dialogs.
#[derive(Default)]
pub struct Dialogs {
	/// The open file chooser.
	picker:    RefCell<Option<Picker>>,
	/// Message boxes waiting for the open one, in call order.
	waiting:   RefCell<VecDeque<(DialogId, MessageBox)>>,
	/// The open message box.
	alert:     RefCell<Option<Alert>>,
	/// Showing the next message box is scheduled.
	scheduled: Cell<bool>,
}

/// An open file chooser.
struct Picker {
	/// Its request.
	id:        DialogId,
	/// The hidden file input.
	input:     HtmlInputElement,
	/// Its `change` and `cancel` listeners and the window's `focus`.
	listeners: Vec<Listener>,
	/// The pending cancel timeout.
	timer:     Option<i32>,
	/// The cancel timeout's callback.
	on_timer:  Closure<dyn FnMut()>,
}

/// An open message box.
struct Alert {
	/// Its request.
	id:        DialogId,
	/// Full-viewport layer dimming the page, holding the panel.
	layer:     HtmlElement,
	/// Its buttons in reading order.
	buttons:   Vec<HtmlElement>,
	/// Its checkbox.
	checkbox:  Option<HtmlInputElement>,
	/// Index of the button Return chooses.
	default:   usize,
	/// Index of the button Escape and the backdrop choose.
	cancel:    Option<usize>,
	/// The canvas or its text-input element had focus when it opened.
	had_focus: bool,
	/// Another element that had focus when it opened.
	previous:  Option<HtmlElement>,
	/// Listeners on the layer and the document.
	listeners: Vec<Listener>,
}

impl Host {
	/// Shows the browser's file chooser (a hidden `<input type=file>`
	/// clicked now) for `dialog`'s files; the chosen files' contents arrive
	/// in [`DialogResult::Open`]'s `blobs` once read (pages see no paths, so
	/// `files` is empty). Filters combine into one `accept` list of
	/// extensions (none with a `*`); title, message, button, directory and
	/// hidden files do not apply.
	///
	/// Browsers open the chooser only during a user gesture (a press or
	/// key-down being handled); without one (`navigator.userActivation`),
	/// and for [`Pick::Directories`], the answer is empty. A canceled
	/// chooser answers empty through the input's `cancel` event; browsers
	/// without it are assumed to have canceled when the page regains focus
	/// and no file arrives within a second (a slow `change` after that is
	/// lost). A new request answers a still-open one as canceled.
	pub fn open_dialog(&mut self, dialog: &OpenDialog) -> DialogId {
		open(&self.shared, dialog)
	}

	/// Answers [`DialogResult::Save`] with `None` after the callback: pages
	/// cannot name paths. Use [`Self::save_file`].
	pub fn save_dialog(&mut self, _dialog: &SaveDialog) -> DialogId {
		let id = DialogId::next();
		answer(&self.shared, id, DialogResult::Save(None));
		id
	}

	/// Saves `contents` under a name the user picks: through the File
	/// System Access save picker where the browser has it (`dialog.name`
	/// suggested, the first filter's first extension appended when it has
	/// none, filters as file types; `Ok(false)` when canceled), else as a
	/// download named that way (`Ok(true)` once started: browsers do not
	/// report whether the user kept it). A picker refused outside a user
	/// gesture falls back to the download.
	pub fn save_file(&mut self, dialog: &SaveDialog, contents: Contents) -> DialogId {
		save(&self.shared, dialog, contents)
	}

	/// Shows `message` as an in-page modal after the callback returns (one
	/// at a time; later ones wait): its title, an icon for its kind, the
	/// message and detail, the checkbox and the buttons (`&` access keys
	/// removed; a single `OK` without any). The default button has focus
	/// and Return chooses it (or the focused button); Escape and a click on
	/// the dimmed page choose `cancel` when set and do nothing otherwise.
	/// Tab cycles through its controls and focus cannot leave it while it is
	/// open; afterwards focus returns where it was. The context menu closes
	/// when it opens.
	pub fn message_box(&mut self, message: &MessageBox) -> DialogId {
		let id = DialogId::next();
		let dialogs = &self.shared.dialogs;
		dialogs
			.waiting
			.borrow_mut()
			.push_back((id, message.clone()));
		if dialogs.alert.borrow().is_none() && !dialogs.scheduled.replace(true) {
			// A microtask runs once the DOM listener that called the app
			// returns.
			let shared = self.shared.weak();
			let task = Closure::once_into_js(move || {
				if let Some(shared) = shared.upgrade() {
					shared.dialogs.scheduled.set(false);
					show_next(&shared);
				}
			});
			self.shared.window.queue_microtask(task.unchecked_ref());
		}
		id
	}
}

/// Delivers `result` for dialog `id` (queued while a callback runs).
fn answer(shared: &Shared, id: DialogId, result: DialogResult) {
	shared.dispatch(Event::Dialog { id, result });
}

/// An empty [`DialogResult::Open`] (canceled).
const fn nothing_opened() -> DialogResult {
	DialogResult::Open { files: Vec::new(), blobs: Vec::new() }
}

/// Whether the page may open a chooser now: `navigator.userActivation`'s
/// transient activation (assumed in browsers without it).
fn activated(shared: &Shared) -> bool {
	Reflect::get(&shared.window.navigator(), &JsValue::from_str("userActivation"))
		.ok()
		.filter(JsValue::is_object)
		.and_then(|activation| Reflect::get(&activation, &JsValue::from_str("isActive")).ok())
		.is_none_or(|active| active.as_bool() != Some(false))
}

/// [`Host::open_dialog`].
fn open(shared: &Shared, dialog: &OpenDialog) -> DialogId {
	let id = DialogId::next();
	cancel_picker(shared);
	let body = shared.document.body();
	let input = body
		.as_ref()
		.filter(|_| dialog.pick != Pick::Directories && activated(shared))
		.and_then(|_| shared.document.create_element("input").ok())
		.map(JsCast::unchecked_into::<HtmlInputElement>);
	let (Some(body), Some(input)) = (body, input) else {
		tracing::debug!(directories = dialog.pick == Pick::Directories, "no file chooser opened");
		answer(shared, id, nothing_opened());
		return id;
	};
	input.set_type("file");
	input.set_multiple(dialog.multiple);
	input.set_accept(&accept(&dialog.filters));
	input.set_tab_index(-1);
	let _ = input.set_attribute("aria-hidden", "true");
	let style = input.style();
	for (property, value) in [
		("position", "fixed"),
		("left", "0"),
		("top", "0"),
		("width", "1px"),
		("height", "1px"),
		("opacity", "0"),
		("pointer-events", "none"),
	] {
		let _ = style.set_property(property, value);
	}
	let _ = body.append_child(&input);
	let target: &web_sys::EventTarget = &input;
	let window: &web_sys::EventTarget = &shared.window;
	let listeners: [(&web_sys::EventTarget, &'static str, Handler); 3] = [
		(target, "change", picked),
		(target, "cancel", chooser_canceled),
		(window, "focus", page_focused),
	];
	let listeners = listeners
		.into_iter()
		.filter_map(|(target, kind, handler)| shared.listener(target, kind, handler, false))
		.collect();
	let weak = shared.weak();
	let on_timer = Closure::new(move || {
		if let Some(shared) = Weak::upgrade(&weak)
			&& shared
				.dialogs
				.picker
				.borrow()
				.as_ref()
				.is_some_and(|picker| picker.id == id)
		{
			cancel_picker(&shared);
		}
	});
	shared.dialogs.picker.replace(Some(Picker {
		id,
		input: input.clone(),
		listeners,
		timer: None,
		on_timer,
	}));
	input.click();
	id
}

/// The `accept` list of `filters`: their extensions as `.ext`, empty (any
/// file) when one is `*`.
fn accept(filters: &[FileFilter]) -> String {
	let extensions = || filters.iter().flat_map(|filter| &filter.extensions);
	if extensions().any(|extension| extension == "*") {
		return String::new();
	}
	extensions()
		.map(|extension| format!(".{}", extension.trim_start_matches('.')))
		.collect::<Vec<_>>()
		.join(",")
}

impl Picker {
	/// Removes the input, its listeners and the cancel timeout.
	fn remove(self, shared: &Shared) {
		if let Some(timer) = self.timer {
			shared.window.clear_timeout_with_handle(timer);
		}
		for listener in self.listeners {
			listener.remove();
		}
		self.input.remove();
	}
}

/// Answers the open chooser, if any, as canceled and removes it.
fn cancel_picker(shared: &Shared) {
	let picker = shared.dialogs.picker.take();
	if let Some(picker) = picker {
		let id = picker.id;
		picker.remove(shared);
		answer(shared, id, nothing_opened());
	}
}

/// Files were chosen: reads them, then answers with their contents.
fn picked(shared: &Shared, _event: &web_sys::Event) {
	let Some(picker) = shared.dialogs.picker.take() else {
		return;
	};
	let id = picker.id;
	// Reads start now, while the input holds the files.
	let reads: Vec<(File, Promise)> = picker.input.files().map_or_default(|files| {
		(0..files.length())
			.filter_map(|index| files.get(index))
			.map(|file| {
				let read = file.array_buffer();
				(file, read)
			})
			.collect()
	});
	picker.remove(shared);
	if reads.is_empty() {
		answer(shared, id, nothing_opened());
		return;
	}
	let weak = shared.weak();
	wasm_bindgen_futures::spawn_local(async move {
		let mut blobs = Vec::with_capacity(reads.len());
		for (file, read) in reads {
			if let Ok(buffer) = wasm_bindgen_futures::JsFuture::from(read).await {
				blobs.push(drag::blob(&file, &buffer));
			} else {
				tracing::debug!("cannot read a chosen file");
			}
		}
		// Dispatching to an unmounted canvas does nothing.
		if let Some(shared) = weak.upgrade() {
			answer(&shared, id, DialogResult::Open { files: Vec::new(), blobs });
		}
	});
}

/// The chooser was dismissed (`cancel` event).
fn chooser_canceled(shared: &Shared, _event: &web_sys::Event) {
	cancel_picker(shared);
}

/// The page regained focus with the chooser open: it counts as canceled
/// unless its files arrive within [`CANCEL_GRACE_MS`].
fn page_focused(shared: &Shared, _event: &web_sys::Event) {
	let mut picker = shared.dialogs.picker.borrow_mut();
	let Some(picker) = picker.as_mut().filter(|picker| picker.timer.is_none()) else {
		return;
	};
	picker.timer = shared
		.window
		.set_timeout_with_callback_and_timeout_and_arguments_0(
			picker.on_timer.as_ref().unchecked_ref(),
			CANCEL_GRACE_MS,
		)
		.ok();
}

/// [`Host::save_file`].
fn save(shared: &Shared, dialog: &SaveDialog, contents: Contents) -> DialogId {
	let id = DialogId::next();
	let name = file_name(dialog);
	let has_picker =
		Reflect::has(&shared.window, &JsValue::from_str("showSaveFilePicker")).unwrap_or(false);
	let picking = if has_picker {
		shared
			.window
			.unchecked_ref::<PickerWindow>()
			.show_save_file_picker(&picker_options(name.as_deref(), &dialog.filters))
			.ok()
	} else {
		None
	};
	let Some(picking) = picking else {
		let result = download(shared, name.as_deref(), &contents).map(|()| true);
		if let Err(e) = &result {
			tracing::debug!(error = %e, "download failed");
		}
		answer(shared, id, DialogResult::Written(result));
		return id;
	};
	let weak = shared.weak();
	wasm_bindgen_futures::spawn_local(async move {
		let result = match wasm_bindgen_futures::JsFuture::from(picking).await {
			Ok(handle) => write_file(&handle.unchecked_into(), &contents)
				.await
				.map(|()| true)
				.map_err(|error| {
					tracing::debug!(error = ?error, "cannot write the picked file");
					message(&error)
				}),
			Err(error) => match error_name(&error).as_deref() {
				Some("AbortError") => Ok(false),
				// Refused outside a user gesture: downloads need none.
				Some("SecurityError" | "NotAllowedError") => {
					weak.upgrade().map_or(Ok(false), |shared| {
						download(&shared, name.as_deref(), &contents).map(|()| true)
					})
				},
				_ => Err(message(&error)),
			},
		};
		if let Some(shared) = weak.upgrade() {
			answer(&shared, id, DialogResult::Written(result));
		}
	});
	id
}

/// `dialog`'s proposed name with the first filter's first extension
/// appended when it has none.
fn file_name(dialog: &SaveDialog) -> Option<String> {
	let name = dialog.name.as_deref().filter(|name| !name.is_empty())?;
	let extension = dialog
		.filters
		.first()
		.and_then(|filter| filter.extensions.first())
		.map(|extension| extension.trim_start_matches('.'))
		.filter(|extension| !extension.is_empty() && *extension != "*");
	match extension {
		Some(extension) if Path::new(name).extension().is_none() => {
			Some(format!("{name}.{extension}"))
		},
		_ => Some(name.to_owned()),
	}
}

/// `showSaveFilePicker` options: the suggested name and one file type per
/// filter (extensions the picker accepts only; filters with `*` or none
/// left are skipped, the picker offering "all files" anyway).
fn picker_options(name: Option<&str>, filters: &[FileFilter]) -> Object {
	let options = Object::new();
	if let Some(name) = name {
		let _ = Reflect::set(&options, &JsValue::from_str("suggestedName"), &JsValue::from_str(name));
	}
	let types = Array::new();
	for filter in filters {
		if filter.extensions.iter().any(|extension| extension == "*") {
			continue;
		}
		let extensions: Array = filter
			.extensions
			.iter()
			.map(|extension| extension.trim_start_matches('.'))
			.filter(|extension| {
				// Chrome rejects the whole call over an invalid extension.
				(1..=15).contains(&extension.len())
					&& !extension.ends_with('.')
					&& extension
						.chars()
						.all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '.')
			})
			.map(|extension| JsValue::from_str(&format!(".{extension}")))
			.collect();
		if extensions.length() == 0 {
			continue;
		}
		let accept = Object::new();
		let _ = Reflect::set(
			&accept,
			&JsValue::from_str(stencil_filetype::mime::APPLICATION_OCTET_STREAM),
			&extensions,
		);
		let kind = Object::new();
		let _ =
			Reflect::set(&kind, &JsValue::from_str("description"), &JsValue::from_str(&filter.name));
		let _ = Reflect::set(&kind, &JsValue::from_str("accept"), &accept);
		types.push(&kind);
	}
	if types.length() > 0 {
		let _ = Reflect::set(&options, &JsValue::from_str("types"), &types);
	}
	options
}

/// Writes `contents` into the picked file, discarding a partial write.
#[expect(clippy::future_not_send, reason = "DOM objects belong to the page's thread")]
async fn write_file(handle: &FileHandle, contents: &[u8]) -> Result<(), JsValue> {
	let writable: WritableFile = wasm_bindgen_futures::JsFuture::from(handle.create_writable()?)
		.await?
		.unchecked_into();
	// A copy: the write reads it after this call returns.
	let bytes = Uint8Array::from(contents);
	let written = match writable.write(&bytes) {
		Ok(written) => wasm_bindgen_futures::JsFuture::from(written).await,
		Err(error) => Err(error),
	};
	if let Err(error) = written {
		if let Ok(aborted) = writable.abort() {
			let _ = wasm_bindgen_futures::JsFuture::from(aborted).await;
		}
		return Err(error);
	}
	wasm_bindgen_futures::JsFuture::from(writable.close()?).await?;
	Ok(())
}

/// The message of a thrown JS error (`name: message`).
pub(super) fn message(error: &JsValue) -> String {
	let field = |name: &str| {
		Reflect::get(error, &JsValue::from_str(name))
			.ok()
			.and_then(|value| value.as_string())
			.filter(|value| !value.is_empty())
	};
	match (field("name"), field("message")) {
		(Some(name), Some(message)) => format!("{name}: {message}"),
		(None, Some(text)) | (Some(text), None) => text,
		(None, None) => error
			.as_string()
			.unwrap_or_else(|| "unknown error".to_owned()),
	}
}

/// The `name` of a thrown `DOMException`.
fn error_name(error: &JsValue) -> Option<String> {
	Reflect::get(error, &JsValue::from_str("name"))
		.ok()?
		.as_string()
}

/// Starts a download of `contents` named `name` (`download` without one)
/// through a Blob URL and an `<a download>` click.
fn download(shared: &Shared, name: Option<&str>, contents: &[u8]) -> Result<(), String> {
	let failed = |error: JsValue| message(&error);
	let options = BlobPropertyBag::new();
	options.set_type(stencil_filetype::mime::APPLICATION_OCTET_STREAM);
	// SAFETY: the view is only read by the `Blob` constructor, which copies
	// it before returning; nothing allocates (and could move wasm memory)
	// while it exists.
	let view = unsafe { Uint8Array::view(contents) };
	let blob = Blob::new_with_u8_array_sequence_and_options(&Array::of1(&view), &options);
	drop(view);
	click_download(&shared.window, &shared.document, name, &blob.map_err(failed)?)
}

/// Gives a browser-owned Blob to the current page's download manager.
/// Success means the download was requested, not that the browser saved it.
pub fn download_blob(name: &str, blob: &Blob) -> Result<(), String> {
	let window =
		web_sys::window().ok_or_else(|| stencil_i18n::tr!("web_error.no_page_body").into_owned())?;
	let document = window
		.document()
		.ok_or_else(|| stencil_i18n::tr!("web_error.no_page_body").into_owned())?;
	click_download(&window, &document, Some(name), blob)
}

fn click_download(
	window: &web_sys::Window,
	document: &Document,
	name: Option<&str>,
	blob: &Blob,
) -> Result<(), String> {
	let failed = |error: JsValue| message(&error);
	let body = document
		.body()
		.ok_or_else(|| stencil_i18n::tr!("web_error.no_page_body").into_owned())?;
	let anchor = document
		.create_element("a")
		.map_err(failed)?
		.unchecked_into::<HtmlAnchorElement>();
	if let Some(name) = name {
		anchor.set_download(name);
	} else {
		anchor.set_download(&stencil_i18n::tr!("dialog.download"));
	}
	let _ = anchor.style().set_property("display", "none");
	let url = web_sys::Url::create_object_url_with_blob(blob).map_err(failed)?;
	anchor.set_href(&url);
	let revoke_url = url.clone();
	let revoke = Closure::once(move || {
		let _ = web_sys::Url::revoke_object_url(&revoke_url);
	});
	if let Err(error) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
		revoke.as_ref().unchecked_ref(),
		DOWNLOAD_URL_MS,
	) {
		let _ = web_sys::Url::revoke_object_url(&url);
		return Err(failed(error));
	}
	let _ = revoke.into_js_value();
	body.append_child(&anchor).map_err(failed)?;
	anchor.click();
	anchor.remove();
	tracing::debug!(bytes = blob.size(), "download requested");
	Ok(())
}

/// Opens the next waiting message box unless one is open.
fn show_next(shared: &Shared) {
	if shared.dialogs.alert.borrow().is_some() {
		return;
	}
	let Some((id, message)) = shared.dialogs.waiting.borrow_mut().pop_front() else {
		return;
	};
	shared.dismiss_popup(None);
	let had_focus = shared.has_focus();
	let previous = if had_focus {
		None
	} else {
		shared
			.document
			.active_element()
			.and_then(|active| active.dyn_into::<HtmlElement>().ok())
	};
	let Some(mut alert) = build_alert(&shared.document, id, &message, had_focus, previous) else {
		tracing::debug!("cannot build the message box");
		// Without a page to draw into, the box closes as if canceled.
		let buttons = message.buttons.len().max(1);
		let button = message
			.cancel
			.filter(|&cancel| cancel < buttons)
			.unwrap_or_else(|| message.default.min(buttons - 1));
		let checked = message
			.checkbox
			.as_ref()
			.is_some_and(|(_, checked)| *checked);
		answer(shared, id, DialogResult::Message { button, checked });
		show_next(shared);
		return;
	};
	ensure_style(&shared.document, STYLE_ID, STYLE);
	let layer: &web_sys::EventTarget = &alert.layer;
	let document: &web_sys::EventTarget = &shared.document;
	let listeners: [(&web_sys::EventTarget, &'static str, Handler, bool); 5] = [
		(layer, "keydown", alert_key_down, false),
		(layer, "click", alert_click, false),
		(layer, "mousedown", alert_mouse_down, false),
		(layer, "contextmenu", prevent_default, false),
		(document, "focusin", trap_focus, true),
	];
	alert.listeners = listeners
		.into_iter()
		.filter_map(|(target, kind, handler, capture)| {
			shared.listener(target, kind, handler, capture)
		})
		.collect();
	if let Some(body) = shared.document.body() {
		let _ = body.append_child(&alert.layer);
	}
	// The top layer shows over a fullscreen canvas; browsers without
	// popovers fall back to the z-index.
	let _ = alert
		.layer
		.unchecked_ref::<PromisingElement>()
		.show_popover();
	let initial = alert.buttons.get(alert.default).cloned();
	shared.dialogs.alert.replace(Some(alert));
	if let Some(button) = initial {
		focus(&button);
	}
}

/// The message box's elements for `message` (listeners not yet added).
fn build_alert(
	document: &Document,
	id: DialogId,
	message: &MessageBox,
	had_focus: bool,
	previous: Option<HtmlElement>,
) -> Option<Alert> {
	let layer = element(document, "div", "stencil-alert-layer")?;
	let _ = layer.set_attribute("popover", "manual");
	let _ = layer.set_attribute("role", "presentation");
	let panel = element(document, "div", "stencil-alert")?;
	let _ = panel.set_attribute(
		"role",
		if message.kind == MessageKind::None {
			"dialog"
		} else {
			"alertdialog"
		},
	);
	let _ = panel.set_attribute("aria-modal", "true");
	let _ = panel.set_attribute("tabindex", "-1");
	let _ = layer.append_child(&panel);
	let glyph = match message.kind {
		MessageKind::None => None,
		MessageKind::Info => Some(("info", "i")),
		MessageKind::Question => Some(("question", "?")),
		MessageKind::Warning => Some(("warning", "!")),
		MessageKind::Error => Some(("error", "✕")),
	};
	if let Some((kind, glyph)) = glyph
		&& let Some(icon) = element(document, "div", "stencil-alert-icon")
	{
		let _ = icon.set_attribute("data-kind", kind);
		let _ = icon.set_attribute("aria-hidden", "true");
		icon.set_text_content(Some(glyph));
		let _ = panel.append_child(&icon);
	}
	let text = |class: &str, name: &str, content: &str| {
		let part = element(document, "div", class)?;
		part.set_id(&format!("stencil-alert-{}-{name}", id.0));
		part.set_text_content(Some(content));
		let _ = panel.append_child(&part);
		Some(part)
	};
	let title = message
		.title
		.as_deref()
		.filter(|title| !title.is_empty())
		.and_then(|title| text("stencil-alert-title", "title", title));
	let body = text("stencil-alert-message", "message", &message.message);
	let detail = message
		.detail
		.as_deref()
		.filter(|detail| !detail.is_empty())
		.and_then(|detail| text("stencil-alert-detail", "detail", detail));
	if let Some(label) = title.as_ref().or(body.as_ref()) {
		let _ = panel.set_attribute("aria-labelledby", &label.id());
	}
	let described: Vec<String> = [title.as_ref().and(body.as_ref()), detail.as_ref()]
		.into_iter()
		.flatten()
		.map(|part| part.id())
		.collect();
	if !described.is_empty() {
		let _ = panel.set_attribute("aria-describedby", &described.join(" "));
	}
	let checkbox = message.checkbox.as_ref().and_then(|(label, checked)| {
		let row = element(document, "label", "stencil-alert-check")?;
		let input = document
			.create_element("input")
			.ok()?
			.unchecked_into::<HtmlInputElement>();
		input.set_type("checkbox");
		input.set_checked(*checked);
		let _ = row.append_child(&input);
		let caption = element(document, "span", "")?;
		caption.set_text_content(Some(label));
		let _ = row.append_child(&caption);
		let _ = panel.append_child(&row);
		Some(input)
	});
	let row = element(document, "div", "stencil-alert-buttons")?;
	let labels: Vec<String> = if message.buttons.is_empty() {
		vec![stencil_i18n::tr!("dialog.ok").into_owned()]
	} else {
		message
			.buttons
			.iter()
			.map(|label| strip_access_keys(label))
			.collect()
	};
	if labels.len() > 2 {
		let _ = row.set_attribute("data-stack", "");
	}
	let default = message.default.min(labels.len() - 1);
	let cancel = message.cancel.filter(|&cancel| cancel < labels.len());
	let mut buttons = Vec::with_capacity(labels.len());
	for (index, label) in labels.iter().enumerate() {
		let button = element(document, "button", BUTTON_CLASS)?;
		let _ = button.set_attribute("type", "button");
		let _ = button.set_attribute("data-index", &index.to_string());
		if index == default {
			let _ = button.set_attribute("data-default", "");
		}
		button.set_text_content(Some(label));
		let _ = row.append_child(&button);
		buttons.push(button);
	}
	let _ = panel.append_child(&row);
	Some(Alert {
		id,
		layer,
		buttons,
		checkbox,
		default,
		cancel,
		had_focus,
		previous,
		listeners: Vec::new(),
	})
}

/// `label` without Windows access-key markers (`&&` is a literal `&`).
fn strip_access_keys(label: &str) -> String {
	let mut out = String::with_capacity(label.len());
	let mut chars = label.chars();
	while let Some(c) = chars.next() {
		if c != '&' {
			out.push(c);
		} else if let Some(next) = chars.next() {
			out.push(next);
		}
	}
	out
}

/// Closes the message box choosing button `index`: focus goes back where
/// it was, [`DialogResult::Message`] follows, then the next waiting box
/// opens.
fn choose(shared: &Shared, index: usize) {
	let Some(alert) = shared.dialogs.alert.take() else {
		return;
	};
	let checked = alert
		.checkbox
		.as_ref()
		.is_some_and(HtmlInputElement::checked);
	let id = alert.id;
	alert.remove(shared);
	answer(shared, id, DialogResult::Message { button: index, checked });
	show_next(shared);
}

impl Alert {
	/// Removes the overlay and its listeners, returning focus to where it
	/// was when it opened (the text-input element if text input is on now,
	/// else the canvas).
	fn remove(self, shared: &Shared) {
		for listener in self.listeners {
			listener.remove();
		}
		let in_alert = shared.document.active_element().is_none_or(|active| {
			self.layer.contains(Some(&active))
				|| shared
					.document
					.body()
					.is_some_and(|body| body.is_same_node(Some(&active)))
		});
		self.layer.remove();
		if !in_alert {
			return;
		}
		if self.had_focus {
			shared.focus_input();
		} else if let Some(previous) = &self.previous {
			focus(previous);
		}
	}

	/// The index of the button `node` is (or is in).
	fn button_at(&self, node: &Node) -> Option<usize> {
		self
			.buttons
			.iter()
			.position(|button| button.contains(Some(node)))
	}

	/// The controls Tab cycles through: the checkbox, then the buttons.
	fn controls(&self) -> Vec<HtmlElement> {
		self
			.checkbox
			.iter()
			.map(|checkbox| checkbox.clone().unchecked_into())
			.chain(self.buttons.iter().cloned())
			.collect()
	}
}

/// Return chooses the focused button (else the default one); Escape the
/// cancel button when set; Tab and Shift+Tab cycle through the controls.
fn alert_key_down(shared: &Shared, event: &web_sys::Event) {
	let event: &KeyboardEvent = event.unchecked_ref();
	if event.is_composing() {
		return;
	}
	// `None`: handled without choosing (Tab; Escape without a cancel button).
	let chosen = {
		let alert = shared.dialogs.alert.borrow();
		let Some(alert) = alert.as_ref() else {
			return;
		};
		match event.key().as_str() {
			"Enter" => {
				let focused = shared
					.document
					.active_element()
					.and_then(|active| alert.button_at(&active));
				Some(focused.unwrap_or(alert.default))
			},
			"Escape" => alert.cancel,
			"Tab" => {
				let controls = alert.controls();
				let current = shared.document.active_element().and_then(|active| {
					controls
						.iter()
						.position(|control| control.is_same_node(Some(&active)))
				});
				let count = controls.len();
				let next = match current {
					Some(index) if event.shift_key() => (index + count - 1) % count,
					Some(index) => (index + 1) % count,
					None => 0,
				};
				if let Some(control) = controls.get(next) {
					focus(control);
				}
				None
			},
			_ => return,
		}
	};
	event.prevent_default();
	event.stop_propagation();
	if let Some(index) = chosen {
		choose(shared, index);
	}
}

/// A click on a button chooses it; on the dimmed page, the cancel button
/// when set.
fn alert_click(shared: &Shared, event: &web_sys::Event) {
	let Some(target) = event
		.target()
		.and_then(|target| target.dyn_into::<Node>().ok())
	else {
		return;
	};
	let chosen = shared.dialogs.alert.borrow().as_ref().and_then(|alert| {
		if alert.layer.is_same_node(Some(&target)) {
			alert.cancel
		} else {
			alert.button_at(&target)
		}
	});
	if let Some(index) = chosen {
		event.prevent_default();
		choose(shared, index);
	}
}

/// A press on the dimmed page keeps focus in the message box.
fn alert_mouse_down(shared: &Shared, event: &web_sys::Event) {
	let on_layer = event.target().is_some_and(|target| {
		shared
			.dialogs
			.alert
			.borrow()
			.as_ref()
			.is_some_and(|alert| alert.layer.is_same_node(target.dyn_ref::<Node>()))
	});
	if on_layer {
		event.prevent_default();
	}
}

/// Keeps the browser's context menu off the message box.
fn prevent_default(_shared: &Shared, event: &web_sys::Event) {
	event.prevent_default();
}

/// Focus moving outside the open message box goes back to its default
/// button.
fn trap_focus(shared: &Shared, event: &web_sys::Event) {
	let default = shared.dialogs.alert.borrow().as_ref().and_then(|alert| {
		let inside = event
			.target()
			.is_some_and(|target| alert.layer.contains(target.dyn_ref::<Node>()));
		if inside {
			None
		} else {
			alert.buttons.get(alert.default).cloned()
		}
	});
	if let Some(button) = default {
		focus(&button);
	}
}

/// Closes the open chooser and message box without answers and forgets
/// waiting boxes (unmount).
pub fn unmount(shared: &Shared) {
	let dialogs = &shared.dialogs;
	dialogs.waiting.take();
	if let Some(picker) = dialogs.picker.take() {
		picker.remove(shared);
	}
	if let Some(alert) = dialogs.alert.take() {
		for listener in alert.listeners {
			listener.remove();
		}
		alert.layer.remove();
	}
}

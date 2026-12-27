//! The clipboard and the global-memory blocks both it and drag and drop
//! exchange: plain text (`CF_UNICODETEXT`), HTML (`HTML Format`), images
//! (registered `PNG`, and `CF_DIBV5`/`CF_DIB` bitmaps), files (`CF_HDROP`)
//! and raw flavors of any registered format, by name. Windows text uses CRLF
//! line breaks; the app sees `\n` like on macOS.
//!
//! Opening the clipboard waits while another app holds it, reading a format
//! its owner renders on request (delayed rendering) waits on that app, and
//! emptying it sends the last owner `WM_DESTROYCLIPBOARD` and waits for its
//! answer, so the UI thread does none of it: a copy is stored on one
//! clipboard thread ([`THREAD`]) without waiting ([`set_text`], [`write`]),
//! and a paste reads from a worker through that thread
//! ([`GeneralClipboard`]), in line after the copies before it, so it reads
//! what they put there. The plain reads ([`text`], [`read`]) run where
//! they are called.

use std::{
	ptr, slice,
	sync::{Arc, LazyLock},
	thread,
	time::Duration,
};

use stencil_color::{Rgb8, Rgba8};
use stencil_thread::Qos;
use windows::Win32::UI::Shell::HDROP;
use windows_sys::Win32::{
	Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
	System::{
		DataExchange::{
			CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
			GetClipboardFormatNameW, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
		},
		Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
		Ole::{CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
	},
	UI::WindowsAndMessaging::IsWindow,
};

use super::drag;
use crate::{ClipboardData, Image};

/// Attempts to open the clipboard, which another process may hold briefly.
const OPEN_ATTEMPTS: u32 = 8;
/// The wait before the second attempt to open the clipboard; each later one
/// waits twice as long, up to [`OPEN_BACKOFF_MAX`] (about a quarter second
/// in all, on the clipboard thread).
const OPEN_BACKOFF: Duration = Duration::from_millis(2);
/// The longest wait between attempts to open the clipboard.
const OPEN_BACKOFF_MAX: Duration = Duration::from_millis(64);
/// The first registered (named) clipboard format; lower ones are predefined.
const FIRST_REGISTERED: u32 = 0xc000;
/// What starts the block of a custom flavor [`write`] put on the clipboard:
/// the payload's length (8 bytes, little-endian) and the payload follow. A
/// global memory block's size (`GlobalSize`) may run past what was stored,
/// so the length tells the payload from the rest.
const FRAMED: [u8; 8] = *b"StnclCF\x01";
/// `BI_RGB`: uncompressed DIB pixels.
const BI_RGB: u32 = 0;
/// `BI_BITFIELDS`: DIB pixels with explicit channel masks.
const BI_BITFIELDS: u32 = 3;
/// Size of a `BITMAPINFOHEADER`.
const INFO_HEADER: usize = 40;
/// Size of a `BITMAPV5HEADER`.
const V5_HEADER: usize = 124;
/// The `CF_HTML` markup around the fragment, before it.
const HTML_PREFIX: &str = "<html>\r\n<body>\r\n<!--StartFragment-->";
/// The `CF_HTML` markup around the fragment, after it.
const HTML_SUFFIX: &str = "<!--EndFragment-->\r\n</body>\r\n</html>";

/// The registered clipboard formats.
struct Formats {
	/// `HTML Format` (`CF_HTML`).
	html: u32,
	/// `PNG`.
	png:  u32,
}

/// The registered formats (0 when registration fails, which no data
/// matches).
static FORMATS: LazyLock<Formats> = LazyLock::new(|| {
	// SAFETY: registers (or looks up) named formats.
	let formats = unsafe {
		Formats {
			html: RegisterClipboardFormatW(windows_sys::core::w!("HTML Format")),
			png:  RegisterClipboardFormatW(windows_sys::core::w!("PNG")),
		}
	};
	if formats.html == 0 || formats.png == 0 {
		tracing::warn!(html = formats.html, png = formats.png, "cannot register clipboard formats");
	}
	formats
});

/// A clipboard call for [`THREAD`].
type Job = Box<dyn FnOnce() + Send>;

/// The thread every clipboard call runs on, in the order they were asked
/// (see the module docs); `None` when it could not start, and calls then
/// run where they are asked.
static THREAD: LazyLock<Option<flume::Sender<Job>>> = LazyLock::new(|| {
	let (tx, rx) = flume::unbounded::<Job>();
	let spawned = stencil_thread::Builder::new("clipboard", Qos::User).spawn(move || {
		for job in &rx {
			job();
		}
	});
	match spawned {
		Ok(_) => Some(tx),
		Err(error) => {
			tracing::warn!(%error, "cannot start the clipboard thread");
			None
		},
	}
});

/// Runs `job` on the clipboard thread without waiting for it: a copy.
fn post(job: impl FnOnce() + Send + 'static) {
	let job: Job = Box::new(job);
	match THREAD.as_ref() {
		Some(thread) => {
			if let Err(flume::SendError(job)) = thread.send(job) {
				job();
			}
		},
		None => job(),
	}
}

/// Runs `job` on the clipboard thread, after the calls asked before it, and
/// waits for its answer: from a worker only ([`GeneralClipboard`]). The
/// default when the thread died under it.
fn wait<T: Default + Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
	let (tx, rx) = flume::bounded(1);
	post(move || {
		let _ = tx.send(job());
	});
	rx.recv().unwrap_or_else(|_| {
		tracing::warn!("the clipboard thread is gone");
		T::default()
	})
}

/// The window a copy makes the clipboard's owner, carried to [`THREAD`].
#[derive(Clone, Copy)]
struct Owner(HWND);

// SAFETY: a window handle is a process-wide value, not tied to the thread
// that made it; the clipboard thread only passes it to `OpenClipboard`.
unsafe impl Send for Owner {}

impl Owner {
	/// `window`, or no window once it is gone (a copy asked just before
	/// its window closed): opening the clipboard for a destroyed window
	/// fails, and the copy must still land.
	fn live(self) -> HWND {
		// SAFETY: `IsWindow` accepts any value.
		if unsafe { IsWindow(self.0) } != 0 {
			self.0
		} else {
			ptr::null_mut()
		}
	}
}

/// The open clipboard; closes it when dropped.
struct Open;

impl Open {
	/// Opens the clipboard for `owner` (none: a read), retrying with a
	/// growing wait while another process holds it.
	fn new(owner: HWND) -> Option<Self> {
		let mut backoff = OPEN_BACKOFF;
		for attempt in 0..OPEN_ATTEMPTS {
			// SAFETY: `owner` is null or a live window of this process; the
			// clipboard is opened by (and closed on) the calling thread.
			if unsafe { OpenClipboard(owner) } != 0 {
				return Some(Self);
			}
			if attempt + 1 < OPEN_ATTEMPTS {
				thread::sleep(backoff);
				backoff = (backoff * 2).min(OPEN_BACKOFF_MAX);
			} else {
				tracing::warn!(
					attempts = OPEN_ATTEMPTS,
					error = %std::io::Error::last_os_error(),
					"cannot open the clipboard"
				);
			}
		}
		None
	}
}

impl Drop for Open {
	fn drop(&mut self) {
		// SAFETY: this thread opened the clipboard in `Open::new`.
		unsafe { CloseClipboard() };
	}
}

/// The system clipboard for a worker thread to read
/// ([`Clipboard::detach`](crate::Clipboard::detach)): each read waits its
/// turn on the clipboard thread, after the copies asked before it. Only a
/// worker waits there: emptying the clipboard sends its owner (a window of
/// the UI thread) `WM_DESTROYCLIPBOARD` and waits for the UI thread to
/// answer, so the UI thread must never wait on the clipboard thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct GeneralClipboard;

impl crate::Clipboard for GeneralClipboard {
	fn text(&self) -> Option<String> {
		wait(text)
	}

	fn data(&self) -> ClipboardData {
		wait(|| read(true))
	}

	fn data_undecoded(&self) -> ClipboardData {
		wait(|| read(false))
	}

	fn types(&self) -> Vec<String> {
		wait(types)
	}

	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		let types: Vec<String> = types.iter().map(|&kind| kind.to_owned()).collect();
		wait(move || flavors(&types.iter().map(String::as_str).collect::<Vec<_>>()))
	}

	fn detach(&self) -> Option<Box<dyn crate::Clipboard + Send>> {
		Some(Box::new(Self))
	}
}

/// The clipboard's text with CRLF normalized to `\n`, or `None` when it
/// holds no text or cannot be opened. Reads on the calling thread, which
/// waits on an owner that renders the text on request.
pub fn text() -> Option<String> {
	let _span = tracing::debug_span!("clipboard_text").entered();
	let _open = Open::new(ptr::null_mut())?;
	// SAFETY: the clipboard is open; the handle stays owned by it.
	let data = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
	global_text(data)
}

/// Replaces the clipboard's contents with `text` (`\n` written as CRLF),
/// making `owner` its owner, on the clipboard thread: returns at once.
/// Logged and dropped when the clipboard cannot be opened.
pub fn set_text(owner: HWND, text: &str) {
	let _span = tracing::debug_span!("clipboard_set_text", bytes = text.len()).entered();
	let mut blocks = Blocks::default();
	blocks.add(u32::from(CF_UNICODETEXT), bytemuck::cast_slice(&crlf_wide(text)));
	blocks.store(Owner(owner));
}

/// Every flavor on the clipboard: text, HTML (the fragment), the image (a
/// `PNG` when offered, else the `CF_DIBV5` bitmap the system provides for
/// any bitmap; only when `decode`, the rest is left `None` without paying
/// for the decode) and files. Empty when the clipboard cannot be opened.
/// Reads on the calling thread, like [`text`].
pub fn read(decode: bool) -> ClipboardData {
	let _span = tracing::debug_span!("clipboard_read").entered();
	let Some(_open) = Open::new(ptr::null_mut()) else {
		return ClipboardData::default();
	};
	// SAFETY: the clipboard is open; the handles stay owned by it and are
	// only used until it closes.
	let get = |format: u32| unsafe { GetClipboardData(format) };
	let files = get(u32::from(CF_HDROP));
	let files = if files.is_null() {
		Vec::new()
	} else {
		drag::files(HDROP(files))
	};
	// Copied files carry their icon: it is not a pasted image.
	let image = if decode && files.is_empty() {
		with_bytes(get(FORMATS.png), decode_png)
			.flatten()
			.or_else(|| with_bytes(get(u32::from(CF_DIBV5)), decode_dib).flatten())
			.map(|(width, height, pixels)| Image {
				width,
				height,
				scale: 1.0,
				pixels: Arc::from(pixels),
				template: false,
			})
	} else {
		None
	};
	let data = ClipboardData {
		text: global_text(get(u32::from(CF_UNICODETEXT))),
		html: with_bytes(get(FORMATS.html), parse_html).flatten(),
		image,
		svg_image: None,
		files,
		custom: Vec::new(),
	};
	tracing::debug!(
		text = data.text.is_some(),
		html = data.html.is_some(),
		image = data.image.is_some(),
		files = data.files.len(),
		"clipboard read"
	);
	data
}

/// The names of the registered formats on the clipboard, in the order its
/// owner offered them (predefined formats such as `CF_UNICODETEXT` have no
/// name and are left out). Empty when the clipboard cannot be opened.
/// Reads on the calling thread, like [`text`].
pub fn types() -> Vec<String> {
	let _span = tracing::debug_span!("clipboard_types").entered();
	let Some(_open) = Open::new(ptr::null_mut()) else {
		return Vec::new();
	};
	let mut names: Vec<String> = Vec::new();
	for name in formats().into_iter().filter_map(format_name) {
		if !names.contains(&name) {
			names.push(name);
		}
	}
	names
}

/// The bytes of each of `types` (registered format names, matched without
/// case like Windows does) on the clipboard, in the order its owner offered
/// them. SVG is raw XML, without the global block's zero padding. Private
/// flavors written here include their length ([`FRAMED`]); another app's
/// block may hold trailing bytes past what it stored (`GlobalSize` rounds
/// up). Empty when the clipboard cannot be opened. Reads on the calling
/// thread, like [`text`].
pub fn flavors(types: &[&str]) -> Vec<(String, Vec<u8>)> {
	let _span = tracing::debug_span!("clipboard_flavors", asked = types.len()).entered();
	let wanted: Vec<(u32, &str)> = types
		.iter()
		.map(|&name| (register(name), name))
		.filter(|&(format, _)| format != 0)
		.collect();
	let Some(_open) = Open::new(ptr::null_mut()) else {
		return Vec::new();
	};
	let mut found: Vec<(String, Vec<u8>)> = Vec::new();
	for format in formats() {
		let Some(&(_, name)) = wanted.iter().find(|&&(id, _)| id == format) else {
			continue;
		};
		if found.iter().any(|(k, _)| k == name) {
			continue;
		}
		// SAFETY: the clipboard is open; the handle stays owned by it and is
		// only used until it closes.
		let data = unsafe { GetClipboardData(format) };
		if let Some(bytes) = with_bytes(data, |block| flavor_payload(name, block).to_vec()) {
			found.push((name.to_owned(), bytes));
		}
	}
	tracing::debug!(found = found.len(), "clipboard flavors read");
	found
}

/// The formats on the open clipboard, in the order its owner offered them.
fn formats() -> Vec<u32> {
	let mut formats = Vec::new();
	let mut format = 0;
	loop {
		// SAFETY: the caller opened the clipboard; 0 starts the enumeration
		// and each format continues it.
		format = unsafe { EnumClipboardFormats(format) };
		if format == 0 {
			return formats;
		}
		formats.push(format);
	}
}

/// The name of registered format `format`; `None` for a predefined format.
fn format_name(format: u32) -> Option<String> {
	if format < FIRST_REGISTERED {
		return None;
	}
	let mut name = [0u16; 256];
	// SAFETY: `name` holds the units passed as its capacity.
	let len = unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
	let len = usize::try_from(len).ok().filter(|&len| len > 0)?;
	Some(String::from_utf16_lossy(&name[..len]))
}

/// The format registered as `name` (registering it when new); 0 when
/// registration fails, which no data matches.
fn register(name: &str) -> u32 {
	let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
	// SAFETY: `wide` is a NUL-terminated UTF-16 string.
	let format = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
	if format == 0 {
		tracing::warn!(
			name,
			error = %std::io::Error::last_os_error(),
			"cannot register a clipboard format"
		);
	}
	format
}

/// Replaces the clipboard's contents with `data`'s flavors (empty data
/// clears it): text, HTML as `CF_HTML`, the image as `PNG`, `CF_DIBV5` and
/// `CF_DIB` (straight alpha; the system derives `CF_BITMAP`), files as
/// `CF_HDROP`, custom flavors as formats registered by their names (the
/// first of each). SVG is raw XML offered before the bitmap fallback; other
/// custom formats store their length first ([`FRAMED`]). The blocks are
/// made here and stored on the clipboard thread, with `owner` as the
/// clipboard's owner: returns at once. Logged and dropped when the
/// clipboard cannot be opened.
pub fn write(owner: HWND, data: &ClipboardData) {
	let _span = tracing::debug_span!(
		"clipboard_write",
		text = data.text.is_some(),
		html = data.html.is_some(),
		image = data.image.is_some(),
		files = data.files.len(),
		custom = data.custom.len()
	)
	.entered();
	let mut blocks = Blocks::default();
	offer(data, |format, bytes| blocks.add(format, bytes));
	blocks.store(Owner(owner));
}

/// The global memory blocks of a copy by format, in clipboard enumeration
/// order: made where the copy is asked, handed to the clipboard on
/// [`THREAD`] ([`Blocks::store`]). Freed when dropped unstored.
#[derive(Default)]
struct Blocks(Vec<(u32, HGLOBAL)>);

// SAFETY: movable global memory belongs to the process, not to a thread;
// each block is owned by exactly one `Blocks` until the clipboard takes it.
unsafe impl Send for Blocks {}

impl Blocks {
	/// A copy of `bytes` as `format` (skipped for format 0, which failed to
	/// register, and when memory runs out).
	fn add(&mut self, format: u32, bytes: &[u8]) {
		if format == 0 {
			return;
		}
		if let Some(memory) = global(bytes) {
			self.0.push((format, memory));
		}
	}

	/// Empties the clipboard, making `owner` its owner, and puts the blocks
	/// on it, on the clipboard thread after the calls before.
	fn store(self, owner: Owner) {
		post(move || {
			let mut blocks = self;
			let Some(_open) = Open::new(owner.live()) else {
				tracing::warn!(formats = blocks.0.len(), "a copy could not open the clipboard");
				return;
			};
			// SAFETY: the clipboard is open on this thread.
			unsafe { EmptyClipboard() };
			for (format, memory) in blocks.0.drain(..) {
				put(format, memory);
			}
		});
	}
}

impl Drop for Blocks {
	fn drop(&mut self) {
		for (_, memory) in self.0.drain(..) {
			// SAFETY: the clipboard never took `memory`.
			unsafe { GlobalFree(memory) };
		}
	}
}

/// Presents the native blocks in clipboard enumeration order.
fn offer(data: &ClipboardData, mut put: impl FnMut(u32, &[u8])) {
	if let Some(text) = &data.text {
		put(u32::from(CF_UNICODETEXT), bytemuck::cast_slice(&crlf_wide(text)));
	}
	if let Some(html) = &data.html {
		let mut bytes = cf_html(html).into_bytes();
		bytes.push(0);
		put(FORMATS.html, &bytes);
	}
	if let Some((_, svg)) = data
		.custom
		.iter()
		.find(|(kind, _)| kind.eq_ignore_ascii_case(stencil_input::SVG_FLAVOR))
	{
		put(register(stencil_input::SVG_FLAVOR), svg);
	}
	if let Some(image) = &data.image {
		if let Some(png) = crate::clipboard_png::encode(image) {
			put(FORMATS.png, &png);
		}
		for (format, v5) in [(CF_DIBV5, true), (CF_DIB, false)] {
			if let Some(dib) = encode_dib(image, v5) {
				put(u32::from(format), &dib);
			}
		}
	}
	if !data.files.is_empty() {
		put(u32::from(CF_HDROP), bytemuck::cast_slice(&drag::drop_files(&data.files)));
	}
	for (index, (kind, bytes)) in data.custom.iter().enumerate() {
		if !kind.eq_ignore_ascii_case(stencil_input::SVG_FLAVOR)
			&& !data.custom[..index].iter().any(|(k, _)| k == kind)
		{
			put(register(kind), &frame(bytes));
		}
	}
}

/// Reads private frames or the public XML representation. `global` zeros
/// any surplus bytes, but a UTF-16/32 XML document itself can end in zero
/// bytes: keep the complete last code unit, including trailing whitespace.
fn flavor_payload<'a>(name: &str, block: &'a [u8]) -> &'a [u8] {
	if !name.eq_ignore_ascii_case(stencil_input::SVG_FLAVOR) {
		return unframe(block);
	}
	let end = block.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
	// A BOM or the first ASCII markup/whitespace character identifies a
	// multi-byte XML encoding; all other encodings use single bytes here.
	let unit = match block {
		[0, 0, ..] | [_, 0, 0, 0, ..] | [0xff, 0xfe, 0, 0, ..] => 4,
		[0, _, ..] | [_, 0, ..] | [0xff, 0xfe, ..] | [0xfe, 0xff, ..] => 2,
		_ => 1,
	};
	&block[..end.next_multiple_of(unit).min(block.len())]
}

/// `payload` as the block of a custom flavor holds it: [`FRAMED`], its
/// length, the payload.
fn frame(payload: &[u8]) -> Vec<u8> {
	let mut block = Vec::with_capacity(FRAMED.len() + 8 + payload.len());
	block.extend_from_slice(&FRAMED);
	block.extend_from_slice(&(payload.len() as u64).to_le_bytes());
	block.extend_from_slice(payload);
	block
}

/// The payload of custom flavor block `block`: one [`frame`] wrote, cut to
/// its length; any other (another app's) as it is.
fn unframe(block: &[u8]) -> &[u8] {
	let Some((&FRAMED, rest)) = block.split_first_chunk::<8>() else {
		return block;
	};
	let Some((len, payload)) = rest.split_first_chunk::<8>() else {
		return block;
	};
	match usize::try_from(u64::from_le_bytes(*len)) {
		Ok(len) if len <= payload.len() => &payload[..len],
		_ => block,
	}
}

/// Stores global memory block `memory` on the open clipboard as `format`.
fn put(format: u32, memory: HGLOBAL) {
	// SAFETY: the caller opened the clipboard, which owns `memory` once it
	// accepts it.
	if unsafe { SetClipboardData(format, memory as HANDLE) }.is_null() {
		tracing::warn!(
			format,
			error = %std::io::Error::last_os_error(),
			"cannot put data on the clipboard"
		);
		// SAFETY: the clipboard did not take `memory`.
		unsafe { GlobalFree(memory) };
	}
}

/// `f` of the bytes of global memory block `data`; `None` for a null or
/// unlockable handle.
fn with_bytes<R>(data: HANDLE, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
	if data.is_null() {
		return None;
	}
	// SAFETY: the caller passes a global memory handle.
	let locked = unsafe { GlobalLock(data) }.cast::<u8>();
	if locked.is_null() {
		tracing::warn!(
			error = %std::io::Error::last_os_error(),
			"cannot lock the clipboard memory"
		);
		return None;
	}
	// SAFETY: the handle is valid while its owner keeps it; the locked block
	// holds `GlobalSize` bytes.
	let result = f(unsafe { slice::from_raw_parts(locked, GlobalSize(data)) });
	// SAFETY: balances the `GlobalLock` above.
	unsafe { GlobalUnlock(data) };
	Some(result)
}

/// A `CF_HTML` document holding `fragment`: the `Version`/`StartHTML`/
/// `EndHTML`/`StartFragment`/`EndFragment` header (UTF-8 byte offsets, ten
/// digits each) and the fragment wrapped in `<html><body>` between the
/// fragment comments.
fn cf_html(fragment: &str) -> String {
	let header = |start_html: usize, end_html: usize, start: usize, end: usize| {
		format!(
			"Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:\
			 {start:010}\r\nEndFragment:{end:010}\r\n"
		)
	};
	let start_html = header(0, 0, 0, 0).len();
	let start = start_html + HTML_PREFIX.len();
	let end = start + fragment.len();
	let end_html = end + HTML_SUFFIX.len();
	format!("{}{HTML_PREFIX}{fragment}{HTML_SUFFIX}", header(start_html, end_html, start, end))
}

/// The fragment of a `CF_HTML` document (up to a NUL): the bytes between
/// `StartFragment` and `EndFragment`, else between `StartHTML` and
/// `EndHTML`, else everything after the header. `None` when it has no
/// header.
fn parse_html(bytes: &[u8]) -> Option<String> {
	let bytes = &bytes[..bytes
		.iter()
		.position(|&byte| byte == 0)
		.unwrap_or(bytes.len())];
	let header_end = bytes
		.iter()
		.position(|&byte| byte == b'<')
		.unwrap_or(bytes.len());
	let header = std::str::from_utf8(&bytes[..header_end]).ok()?;
	let offset = |key: &str| {
		header
			.lines()
			.find_map(|line| line.strip_prefix(key)?.trim().parse::<usize>().ok())
	};
	let range = |start: Option<usize>, end: Option<usize>| {
		let (start, end) = (start?, end?);
		(start <= end && end <= bytes.len()).then_some(start..end)
	};
	header.lines().find(|line| line.starts_with("Version:"))?;
	let range = range(offset("StartFragment:"), offset("EndFragment:"))
		.or_else(|| range(offset("StartHTML:"), offset("EndHTML:")))
		.unwrap_or(header_end..bytes.len());
	Some(String::from_utf8_lossy(&bytes[range]).into_owned())
}

/// A PNG's size and straight-alpha pixels.
fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<Rgba8>)> {
	let image =
		stencil_image::decode(stencil_image::Format::Png, bytes, stencil_image::Limits::NONE)
			.inspect_err(|e| tracing::warn!(error = %e, "cannot decode the clipboard PNG"))
			.ok()?;
	Some((image.width, image.height, image.pixels))
}

/// A packed DIB's size and straight-alpha pixels: 24-bit (`BI_RGB`) and
/// 32-bit (`BI_RGB` or `BI_BITFIELDS`) bitmaps, bottom-up or top-down,
/// after any color table. 32-bit alpha is taken as straight; a bitmap
/// whose alpha is zero everywhere (the reserved byte of plain `BI_RGB`) is
/// opaque. `None` for other formats or truncated data.
fn decode_dib(bytes: &[u8]) -> Option<(u32, u32, Vec<Rgba8>)> {
	let u32_at = |offset: usize| {
		bytes
			.get(offset..)
			.and_then(<[u8]>::first_chunk)
			.map(|&b| u32::from_le_bytes(b))
	};
	let header = u32_at(0)? as usize;
	let (width, height) = (u32_at(4)? as i32, u32_at(8)? as i32);
	let bits = u32_at(12)? >> 16;
	let compression = u32_at(16)?;
	let colors = u32_at(32)? as usize;
	if header < INFO_HEADER || width <= 0 || height == 0 {
		return None;
	}
	// Channel masks: inside V2+ headers, after a plain header's fields, or
	// the defaults (alpha in the top byte).
	let (masks, extra) = match (bits, compression) {
		(32, BI_BITFIELDS) if header >= INFO_HEADER + 12 => {
			let alpha = if header >= INFO_HEADER + 16 {
				u32_at(52)?
			} else {
				0
			};
			([u32_at(40)?, u32_at(44)?, u32_at(48)?, alpha], 0)
		},
		(32, BI_BITFIELDS) => ([u32_at(40)?, u32_at(44)?, u32_at(48)?, 0], 12),
		(32 | 24, BI_RGB) => ([0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000], 0),
		_ => return None,
	};
	let (width, rows) = (width as usize, height.unsigned_abs() as usize);
	let stride = (width * bits as usize).div_ceil(32) * 4;
	let start = header + extra + colors * 4;
	let data = bytes.get(start..start.checked_add(stride.checked_mul(rows)?)?)?;
	let channel = |pixel: u32, mask: u32| {
		if mask == 0 {
			return None;
		}
		let value = u64::from((pixel & mask) >> mask.trailing_zeros());
		let max = u64::from(mask >> mask.trailing_zeros());
		Some((value * 255 / max) as u8)
	};
	let mut pixels = Vec::with_capacity(width * rows);
	for y in 0..rows {
		let row = if height > 0 { rows - 1 - y } else { y };
		let row = &data[row * stride..][..width * bits as usize / 8];
		if bits == 24 {
			// 24-bit DIB pixels are stored blue, green, red.
			pixels.extend(
				row.as_chunks::<3>()
					.0
					.iter()
					.map(|&[b, g, r]| Rgb8::new(r, g, b).opaque()),
			);
		} else {
			pixels.extend(row.as_chunks::<4>().0.iter().map(|&pixel| {
				let pixel = u32::from_le_bytes(pixel);
				let [r, g, b] = [0, 1, 2].map(|i| channel(pixel, masks[i]).unwrap_or(0));
				Rgba8::new(r, g, b, channel(pixel, masks[3]).unwrap_or(255))
			}));
		}
	}
	if bits == 32 && pixels.iter().all(|pixel| pixel.a() == 0) {
		for pixel in &mut pixels {
			*pixel = pixel.rgb().opaque();
		}
	}
	Some((width as u32, rows as u32, pixels))
}

/// `image` as a packed bottom-up 32-bit DIB with straight alpha: a
/// `BITMAPV5HEADER` with `BI_BITFIELDS` masks and sRGB color space (`v5`),
/// else a `BITMAPINFOHEADER` with `BI_RGB` pixels (alpha in the reserved
/// byte). `None` when it is empty or has too few pixels.
fn encode_dib(image: &Image, v5: bool) -> Option<Vec<u8>> {
	let (width, height) = (image.width as usize, image.height as usize);
	let len = width.checked_mul(height).filter(|&len| len > 0)?;
	let pixels = image.pixels.get(..len)?;
	let header = if v5 { V5_HEADER } else { INFO_HEADER };
	let mut dib = Vec::with_capacity(header + pixels.len() * 4);
	let mut field = |value: u32| dib.extend(value.to_le_bytes());
	field(header as u32);
	field(image.width);
	field(image.height);
	// One plane, 32 bits per pixel.
	field(1 | (32 << 16));
	field(if v5 { BI_BITFIELDS } else { BI_RGB });
	field((pixels.len() * 4) as u32);
	// Signed X/Y pixels per metre, then colors used and important.
	let ppm = stencil_image::pixels_per_meter(image.scale).min(i32::MAX as u32);
	for value in [ppm, ppm, 0, 0] {
		field(value);
	}
	if v5 {
		// Red, green, blue and alpha masks, then `LCS_sRGB`.
		for value in [0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0xff00_0000, 0x7352_4742] {
			field(value);
		}
		// Endpoints (unused for sRGB) and gamma.
		for _ in 0..12 {
			field(0);
		}
		// `LCS_GM_IMAGES`, then no profile.
		for value in [4, 0, 0, 0] {
			field(value);
		}
	}
	// 32-bit DIB pixels are stored blue, green, red, alpha.
	for row in pixels.chunks_exact(width).rev() {
		dib.extend(row.iter().flat_map(|&Rgba8([r, g, b, a])| [b, g, r, a]));
	}
	Some(dib)
}

/// `text` as NUL-terminated UTF-16 with `\n` line breaks written as CRLF.
pub fn crlf_wide(text: &str) -> Vec<u16> {
	text
		.replace("\r\n", "\n")
		.replace('\n', "\r\n")
		.encode_utf16()
		.chain([0])
		.collect()
}

/// The UTF-16 text (up to its NUL) in global memory block `data`, with CRLF
/// normalized to `\n`; `None` for a null or unlockable handle.
pub fn global_text(data: HANDLE) -> Option<String> {
	if data.is_null() {
		return None;
	}
	// SAFETY: the caller passes a global memory handle.
	let locked = unsafe { GlobalLock(data) }.cast::<u16>();
	if locked.is_null() {
		tracing::warn!(
			error = %std::io::Error::last_os_error(),
			"cannot lock the text memory block"
		);
		return None;
	}
	// SAFETY: the handle is valid while its owner keeps it.
	let units = unsafe { GlobalSize(data) } / 2;
	// SAFETY: the locked block holds `units` UTF-16 code units.
	let wide = unsafe { slice::from_raw_parts(locked, units) };
	let len = wide.iter().position(|&unit| unit == 0).unwrap_or(units);
	let text = String::from_utf16_lossy(&wide[..len]).replace("\r\n", "\n");
	// SAFETY: balances the `GlobalLock` above.
	unsafe { GlobalUnlock(data) };
	Some(text)
}

/// A new movable global memory block holding a copy of `items` (the caller
/// owns it), or `None` when allocation fails.
pub fn global<T: Copy>(items: &[T]) -> Option<HGLOBAL> {
	let bytes = size_of_val(items);
	// SAFETY: plain allocation; checked for null below.
	let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.max(1)) };
	if memory.is_null() {
		tracing::warn!(bytes, error = %std::io::Error::last_os_error(), "cannot allocate memory");
		return None;
	}
	// SAFETY: `memory` is a fresh movable block of at least `bytes` bytes.
	let locked = unsafe { GlobalLock(memory) }.cast::<u8>();
	if locked.is_null() {
		tracing::warn!(bytes, error = %std::io::Error::last_os_error(), "cannot lock memory");
		// SAFETY: `memory` was never handed out.
		unsafe { GlobalFree(memory) };
		return None;
	}
	// SAFETY: the handle is the fresh block above.
	let size = unsafe { GlobalSize(memory) }.max(bytes);
	// SAFETY: the block holds `size` bytes (its size may run past `bytes`:
	// zeroed, so no stale memory leaves the process) and does not overlap
	// `items`; `GlobalUnlock` balances the `GlobalLock` above.
	unsafe {
		ptr::copy_nonoverlapping(items.as_ptr().cast::<u8>(), locked, bytes);
		ptr::write_bytes(locked.add(bytes), 0, size - bytes);
		GlobalUnlock(memory);
	}
	Some(memory)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_read_waits_for_the_copies_asked_before_it() {
		let (tx, rx) = flume::unbounded();
		let (unblock, blocked) = flume::bounded::<()>(0);
		let first = tx.clone();
		post(move || {
			// A copy stuck emptying the clipboard for another app.
			let _ = blocked.recv();
			let _ = first.send("copy");
		});
		let reader = stencil_thread::Builder::new("reader", Qos::User)
			.spawn(move || wait(move || tx.send("read").is_ok()))
			.unwrap();
		unblock.send(()).unwrap();
		assert!(reader.join().unwrap());
		assert_eq!(rx.try_iter().collect::<Vec<_>>(), ["copy", "read"]);
	}

	#[test]
	fn cf_html_offsets_point_at_the_fragment_and_markup() {
		let fragment = "<b>naïve</b> & more";
		let document = cf_html(fragment);
		let offset = |key: &str| -> usize {
			let line = document.lines().find(|line| line.starts_with(key)).unwrap();
			line[key.len()..].parse().unwrap()
		};
		let bytes = document.as_bytes();
		assert_eq!(&bytes[offset("StartFragment:")..offset("EndFragment:")], fragment.as_bytes());
		assert!(bytes[offset("StartHTML:")..].starts_with(b"<html>"));
		assert_eq!(offset("EndHTML:"), bytes.len());
		assert_eq!(parse_html(bytes).as_deref(), Some(fragment));
	}

	#[test]
	fn cf_html_parse_falls_back_and_stops_at_nul() {
		// A producer with StartHTML/EndHTML but no fragment offsets.
		let body = "<p>x</p>";
		let head = "Version:1.0\r\nStartHTML:0000000055\r\nEndHTML:0000000063\r\n";
		assert_eq!(head.len(), 55);
		let document = format!("{head}{body}\0garbage");
		assert_eq!(parse_html(document.as_bytes()).as_deref(), Some(body));
		// Offsets past the end fall back to everything after the header.
		let document =
			"Version:0.9\r\nStartFragment:0000000900\r\nEndFragment:0000000999\r\n<i>y</i>";
		assert_eq!(parse_html(document.as_bytes()).as_deref(), Some("<i>y</i>"));
		assert_eq!(parse_html(b"<p>no header</p>"), None);
	}

	#[test]
	fn bottom_up_24_bit_dib_rows_are_flipped_and_padded() {
		// 1×2 BI_RGB 24-bit: rows padded to 4 bytes, bottom row first.
		let mut dib = Vec::new();
		for value in [40, 1, 2, 1 | (24 << 16), BI_RGB, 0, 0, 0, 0, 0] {
			dib.extend(u32::to_le_bytes(value));
		}
		dib.extend([0x30, 0x20, 0x10, 0, 0x03, 0x02, 0x01, 0]);
		let (width, height, pixels) = decode_dib(&dib).unwrap();
		assert_eq!((width, height), (1, 2));
		assert_eq!(pixels, [Rgba8::from_u32(0x0102_03ff), Rgba8::from_u32(0x1020_30ff)]);
	}

	#[test]
	fn an_image_without_pixels_is_no_dib() {
		for (width, height) in [(0, 0), (0, 1), (1, 0), (1, 1), (u32::MAX, u32::MAX)] {
			let image = Image { width, height, scale: 1.0, pixels: Arc::default(), template: false };
			for v5 in [true, false] {
				assert_eq!(encode_dib(&image, v5), None, "{width}x{height}");
			}
		}
	}

	#[test]
	fn dib_encoding_preserves_density_and_straight_alpha() {
		let image = Image {
			width:    2,
			height:   2,
			scale:    2.0,
			pixels:   Arc::from(
				&[
					Rgba8::from_u32(0xff00_0080),
					Rgba8::from_u32(0x00ff_00ff),
					Rgba8::from_u32(0x0000_ff00),
					Rgba8::from_u32(0x0908_0706),
				][..],
			),
			template: false,
		};
		for v5 in [true, false] {
			let dib = encode_dib(&image, v5).unwrap();
			assert_eq!(&dib[24..28], &5669_i32.to_le_bytes());
			assert_eq!(&dib[28..32], &5669_i32.to_le_bytes());
			assert_eq!(decode_dib(&dib), Some((2, 2, image.pixels.to_vec())));
		}
	}

	#[test]
	fn svg_is_offered_as_xml_before_the_bitmap_and_other_flavors_stay_framed() {
		let svg = "<svg><!-- étoile --></svg>\r\n".as_bytes();
		let private = b"\x00payload\x00";
		let data = ClipboardData {
			image: Some(Image {
				width:    1,
				height:   1,
				scale:    1.0,
				pixels:   Arc::from([Rgba8::from_u32(0xff00_00ff)]),
				template: false,
			}),
			custom: vec![
				("stencil-test-private".into(), private.to_vec()),
				("Image/SVG+XML".into(), svg.to_vec()),
				("image/svg+xml".into(), b"<other/>".to_vec()),
			],
			..Default::default()
		};
		let svg_format = register("image/svg+xml");
		let private_format = register("stencil-test-private");
		let mut formats = Vec::new();
		offer(&data, |format, block| {
			formats.push(format);
			if format == svg_format {
				assert_eq!(block, svg);
				let mut padded = block.to_vec();
				padded.extend([0; 5]);
				assert_eq!(flavor_payload("IMAGE/SVG+XML", &padded), svg);
			} else if format == private_format {
				assert!(block.starts_with(&FRAMED));
				assert_eq!(flavor_payload("stencil-test-private", block), private);
			}
		});
		assert_eq!(formats, [
			svg_format,
			FORMATS.png,
			u32::from(CF_DIBV5),
			u32::from(CF_DIB),
			private_format
		]);
	}

	#[test]
	fn svg_reads_keep_the_last_xml_code_unit_but_not_global_memory_padding() {
		let xml = "<svg/>\n";
		for bytes in [
			xml.encode_utf16()
				.flat_map(u16::to_le_bytes)
				.collect::<Vec<_>>(),
			[0xfe, 0xff]
				.into_iter()
				.chain(xml.encode_utf16().flat_map(u16::to_be_bytes))
				.collect(),
			xml.chars()
				.flat_map(|ch| u32::from(ch).to_le_bytes())
				.collect(),
		] {
			for padding in 0..5 {
				let mut block = bytes.clone();
				block.resize(bytes.len() + padding, 0);
				assert_eq!(flavor_payload("image/svg+xml", &block), bytes);
			}
		}
	}

	#[test]
	fn a_custom_flavor_written_here_reads_back_without_block_padding() {
		let payload = br#"{"shapes":[]}"#;
		// The block as another process sees it: `GlobalSize` rounded up.
		for padding in [&[][..], &[0u8; 3][..], &b"\xff\xfe junk"[..]] {
			let mut block = frame(payload);
			block.extend_from_slice(padding);
			assert_eq!(unframe(&block), payload);
		}
		assert_eq!(unframe(&frame(b"")), b"");
		// Another app's block is its own business; so is one cut short.
		assert_eq!(unframe(b"<svg/>\0\0"), b"<svg/>\0\0");
		let short = &frame(payload)[..20];
		assert_eq!(unframe(short), short);
	}
}

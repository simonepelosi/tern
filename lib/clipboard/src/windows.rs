//! Win32 clipboard access shared by the window host and synchronous callers.
//! The host schedules copies on its clipboard thread; these operations all run
//! on the calling thread, including opening and closing the clipboard.

use std::{io, ptr, slice, sync::LazyLock, thread, time::Duration};

use windows_sys::{
	Win32::{
		Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
		System::{
			DataExchange::{
				CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
				GetClipboardFormatNameW, IsClipboardFormatAvailable, OpenClipboard,
				RegisterClipboardFormatW, SetClipboardData,
			},
			LibraryLoader::GetModuleHandleW,
			Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
			Ole::{CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT},
		},
		UI::WindowsAndMessaging::{
			CreateWindowExW, DestroyWindow, GetWindowThreadProcessId, HWND_MESSAGE,
		},
	},
	core::w,
};

/// The registered clipboard formats (zero when registration fails).
pub struct Formats {
	/// `HTML Format` (`CF_HTML`).
	pub html: u32,
	/// `PNG`.
	pub png:  u32,
}

/// The registered formats used for both reads and writes.
pub static FORMATS: LazyLock<Formats> = LazyLock::new(|| {
	// SAFETY: both names are NUL-terminated UTF-16.
	let formats = unsafe {
		Formats {
			html: RegisterClipboardFormatW(w!("HTML Format")),
			png:  RegisterClipboardFormatW(w!("PNG")),
		}
	};
	if formats.html == 0 || formats.png == 0 {
		tracing::warn!(html = formats.html, png = formats.png, "cannot register clipboard formats");
	}
	formats
});

/// The name of registered format `format`; `None` for a predefined format.
pub fn format_name(format: u32) -> Option<String> {
	if format < 0xc000 {
		return None;
	}
	let mut name = [0u16; 256];
	// SAFETY: `name` holds the units passed as its capacity.
	let len = unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
	let len = usize::try_from(len).ok().filter(|&len| len > 0)?;
	Some(String::from_utf16_lossy(&name[..len]))
}

/// Registers `name`, returning zero on failure.
pub fn register(name: &str) -> u32 {
	let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
	// SAFETY: `wide` is a NUL-terminated UTF-16 string.
	let format = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
	if format == 0 {
		tracing::warn!(name, error = %io::Error::last_os_error(), "cannot register a clipboard format");
	}
	format
}

/// Opening with a null HWND is fine for reads, but `EmptyClipboard` would
/// then leave no owner and `SetClipboardData` could fail. A message-only
/// window lives through `CloseClipboard` for copies without a host window.
struct MessageWindow(HWND);

impl MessageWindow {
	fn new() -> io::Result<Self> {
		// SAFETY: the predefined STATIC class needs no registration or creation
		// data. This thread destroys the window after publishing immediate data.
		let window = unsafe {
			CreateWindowExW(
				0,
				w!("STATIC"),
				ptr::null(),
				0,
				0,
				0,
				0,
				0,
				HWND_MESSAGE,
				ptr::null_mut(),
				GetModuleHandleW(ptr::null()),
				ptr::null(),
			)
		};
		if window.is_null() {
			return Err(io::Error::last_os_error());
		}
		Ok(Self(window))
	}
}

impl Drop for MessageWindow {
	fn drop(&mut self) {
		// SAFETY: this thread created and owns the message-only window.
		unsafe { DestroyWindow(self.0) };
	}
}

/// An open clipboard, closed on this thread when dropped.
pub struct Open {
	_temporary: Option<MessageWindow>,
}

impl Open {
	/// Opens the clipboard for reading.
	pub fn read() -> io::Result<Self> {
		Self::new(None)
	}

	fn new(mut owner: Option<HWND>) -> io::Result<Self> {
		let mut temporary = None;
		// Another process may hold the clipboard briefly. Wait about a quarter
		// second in all, checking a queued copy's window again after each wait.
		let mut backoff = Duration::from_millis(2);
		for attempt in 0..8 {
			if attempt != 0 {
				thread::sleep(backoff);
				backoff = (backoff * 2).min(Duration::from_millis(64));
			}
			if let Some(window) = owner
				&& temporary.is_none()
			{
				let mut process = 0;
				if !window.is_null() {
					// SAFETY: accepts any HWND and writes to a local DWORD.
					unsafe { GetWindowThreadProcessId(window, &mut process) };
				}
				if process != std::process::id() {
					let window = MessageWindow::new()?;
					owner = Some(window.0);
					temporary = Some(window);
				}
			}
			// SAFETY: reads pass null; a copy passes a window of this process.
			if unsafe { OpenClipboard(owner.unwrap_or(ptr::null_mut())) } != 0 {
				return Ok(Self { _temporary: temporary });
			}
		}
		Err(io::Error::last_os_error())
	}

	/// The formats in the order the clipboard owner offered them.
	pub fn formats(&self) -> impl Iterator<Item = u32> + '_ {
		std::iter::successors(Some(0), |&format| {
			// SAFETY: the clipboard is open; zero starts the enumeration.
			let next = unsafe { EnumClipboardFormats(format) };
			(next != 0).then_some(next)
		})
		.skip(1)
	}

	/// A borrowed clipboard handle (null if missing), valid only while open.
	pub fn get(&self, format: u32) -> HANDLE {
		// SAFETY: the clipboard is open on this thread.
		unsafe { GetClipboardData(format) }
	}

	/// Reads a registered format or a packed DIB without copying its block.
	pub fn bytes<T>(&self, format: u32, read: impl FnOnce(&[u8]) -> T) -> io::Result<T> {
		// Other predefined formats can hold GDI objects rather than HGLOBALs.
		if format < 0xc000 && format != u32::from(CF_DIB) && format != u32::from(CF_DIBV5) {
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let data = self.get(format);
		if data.is_null() {
			return Err(io::Error::last_os_error());
		}
		// SAFETY: the handle stays owned by the open clipboard throughout.
		unsafe { with_bytes(data, read) }
	}

	/// Reads Unicode text, normalizing Windows line endings to `\n`.
	pub fn text(&self) -> io::Result<Option<String>> {
		let format = u32::from(CF_UNICODETEXT);
		if !available(format) {
			return Ok(None);
		}
		// SAFETY: CF_UNICODETEXT is a global block owned by the open clipboard.
		unsafe { global_text(self.get(format)) }.map(Some)
	}

	/// Reads an image, preferring PNG to packed DIBs. `decode` receives the
	/// format id and bytes and can reject a flavor to try the next one.
	pub fn image<T>(
		&self,
		mut decode: impl FnMut(u32, &[u8]) -> io::Result<T>,
	) -> io::Result<Option<T>> {
		read_image(available, |format| self.bytes(format, |bytes| decode(format, bytes))?)
	}
}

impl Drop for Open {
	fn drop(&mut self) {
		// SAFETY: this thread opened the clipboard; `_temporary` drops after
		// this.
		unsafe { CloseClipboard() };
	}
}

fn available(format: u32) -> bool {
	// SAFETY: a query with no pointer arguments.
	unsafe { IsClipboardFormatAvailable(format) != 0 }
}

fn read_image<T>(
	available: impl Fn(u32) -> bool,
	mut read: impl FnMut(u32) -> io::Result<T>,
) -> io::Result<Option<T>> {
	// Explorer also offers an icon for copied files. It isn't a pasted image.
	if available(u32::from(CF_HDROP)) {
		return Ok(None);
	}
	let mut failure = None;
	for format in [FORMATS.png, u32::from(CF_DIBV5), u32::from(CF_DIB)] {
		if format != 0 && available(format) {
			match read(format) {
				Ok(image) => return Ok(Some(image)),
				Err(error) => failure = Some(error),
			}
		}
	}
	if let Some(error) = failure {
		return Err(error);
	}
	// The system normally synthesizes a DIB from CF_BITMAP. Distinguish a
	// failed conversion from an empty clipboard so callers can try another API.
	if available(u32::from(CF_BITMAP)) {
		return Err(io::Error::new(io::ErrorKind::InvalidData, "unreadable clipboard bitmap"));
	}
	Ok(None)
}

/// Global memory blocks for a copy, ordered as offered. A null host window
/// requests a temporary owner on the thread that calls [`Self::store`].
pub struct Blocks {
	owner:  HWND,
	blocks: Vec<(u32, HGLOBAL)>,
}

// SAFETY: HWNDs and unlocked global blocks are process-wide. Only `Blocks`
// owns the memory until `SetClipboardData` accepts it on the copying thread.
unsafe impl Send for Blocks {}

impl Blocks {
	/// Starts a copy for `owner`. Storing no blocks clears the clipboard.
	pub const fn new(owner: HWND) -> Self {
		Self { owner, blocks: Vec::new() }
	}

	/// Prepares a Unicode text copy before emptying the clipboard.
	pub fn text(owner: HWND, text: &str) -> io::Result<Self> {
		let memory = global_wide(&crlf_wide(text))?;
		Ok(Self { owner, blocks: vec![(u32::from(CF_UNICODETEXT), memory)] })
	}

	/// Adds a copy of `bytes` as `format`, skipping failed registrations.
	pub fn add(&mut self, format: u32, bytes: &[u8]) -> io::Result<()> {
		if format != 0 {
			self.blocks.push((format, global(bytes)?));
		}
		Ok(())
	}

	/// Replaces the clipboard synchronously. Independent flavors are still
	/// offered if one fails; any unaccepted blocks stay ours to free.
	pub fn store(mut self) -> io::Result<()> {
		let _open = Open::new(Some(self.owner))?;
		// SAFETY: the clipboard is open for writing on this thread.
		if unsafe { EmptyClipboard() } == 0 {
			return Err(io::Error::last_os_error());
		}
		let mut result = Ok(());
		for (format, memory) in &mut self.blocks {
			// SAFETY: each block is unlocked and not yet owned by the clipboard.
			if unsafe { SetClipboardData(*format, *memory) }.is_null() {
				result = Err(io::Error::last_os_error());
			} else {
				*memory = ptr::null_mut();
			}
		}
		result
	}
}

impl Drop for Blocks {
	fn drop(&mut self) {
		for &(_, memory) in &self.blocks {
			if !memory.is_null() {
				// SAFETY: the clipboard never took `memory`.
				unsafe { GlobalFree(memory) };
			}
		}
	}
}

/// NUL-terminated UTF-16 with lone `\n` line breaks written as CRLF.
pub fn crlf_wide(text: &str) -> Vec<u16> {
	let mut wide = Vec::with_capacity(text.len() + 1);
	for unit in text.encode_utf16() {
		if unit == 10 && wide.last() != Some(&13) {
			wide.push(13);
		}
		wide.push(unit);
	}
	wide.push(0);
	wide
}

/// Copies UTF-16 units into a movable global block. The caller must free
/// it with `GlobalFree` or transfer ownership to the clipboard or OLE.
pub fn global_wide(wide: &[u16]) -> io::Result<HGLOBAL> {
	// SAFETY: u16 has no padding; all bytes are initialized.
	global(unsafe { slice::from_raw_parts(wide.as_ptr().cast(), size_of_val(wide)) })
}

fn global(bytes: &[u8]) -> io::Result<HGLOBAL> {
	// SAFETY: plain allocation; checked for null below.
	let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) };
	if memory.is_null() {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: `memory` is a fresh movable block of at least `bytes.len()` bytes.
	let locked = unsafe { GlobalLock(memory) }.cast::<u8>();
	if locked.is_null() {
		let error = io::Error::last_os_error();
		// SAFETY: `memory` was never handed out.
		unsafe { GlobalFree(memory) };
		return Err(error);
	}
	// SAFETY: the fresh allocation does not overlap `bytes`. Zero any excess
	// from allocator rounding so no stale memory leaves this process.
	unsafe {
		ptr::copy_nonoverlapping(bytes.as_ptr(), locked, bytes.len());
		ptr::write_bytes(locked.add(bytes.len()), 0, GlobalSize(memory).saturating_sub(bytes.len()));
		GlobalUnlock(memory);
	}
	Ok(memory)
}

struct Locked(HGLOBAL);

impl Drop for Locked {
	fn drop(&mut self) {
		// SAFETY: balances the successful GlobalLock in `with_bytes`.
		unsafe { GlobalUnlock(self.0) };
	}
}

/// # Safety
/// `data` must be a live global memory block throughout `read`.
unsafe fn with_bytes<T>(data: HGLOBAL, read: impl FnOnce(&[u8]) -> T) -> io::Result<T> {
	// SAFETY: the caller keeps the handle valid.
	let locked = unsafe { GlobalLock(data) }.cast::<u8>();
	if locked.is_null() {
		return Err(io::Error::last_os_error());
	}
	let _lock = Locked(data);
	// SAFETY: the caller keeps the handle valid.
	let len = unsafe { GlobalSize(data) };
	if len > isize::MAX as usize {
		return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized clipboard block"));
	}
	// SAFETY: the lock keeps `len` bytes readable through the call.
	Ok(read(unsafe { slice::from_raw_parts(locked, len) }))
}

/// Reads a global UTF-16 block, normalizing CRLF to `\n`.
///
/// # Safety
/// `data` must be null or a live global memory block throughout the call.
pub unsafe fn global_text(data: HGLOBAL) -> io::Result<String> {
	if data.is_null() {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: the caller keeps the block alive; GlobalAlloc is aligned for
	// UTF-16 and the slice covers only complete units.
	unsafe {
		with_bytes(data, |bytes| {
			let wide = slice::from_raw_parts(bytes.as_ptr().cast::<u16>(), bytes.len() / 2);
			let len = wide
				.iter()
				.position(|&unit| unit == 0)
				.unwrap_or(wide.len());
			let text = String::from_utf16_lossy(&wide[..len]);
			if text.contains("\r\n") {
				text.replace("\r\n", "\n")
			} else {
				text
			}
		})
	}
}

/// Reads text on the calling thread.
pub fn text() -> io::Result<Option<String>> {
	Open::read()?.text()
}

/// Publishes text synchronously using a temporary message-only owner.
pub fn set_text(text: &str) -> io::Result<()> {
	Blocks::text(ptr::null_mut(), text)?.store()
}

/// Returns a validated PNG, converting DIBs with the clipboard image limits.
pub fn image_png() -> io::Result<Option<Vec<u8>>> {
	Open::read()?.image(|format, bytes| {
		if bytes.len() > crate::MAX_BYTES {
			return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized clipboard image"));
		}
		if format == FORMATS.png {
			crate::picture_png(bytes.to_vec())
		} else {
			crate::dib_to_png(bytes)
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unreadable_bitmap_is_distinct_from_no_image_and_file_icons() {
		let bitmap = u32::from(CF_BITMAP);
		let files = u32::from(CF_HDROP);
		let read = |formats: &[u32]| read_image(|id| formats.contains(&id), Ok);
		assert_eq!(read(&[]).unwrap(), None);
		assert_eq!(read(&[files, bitmap, FORMATS.png]).unwrap(), None);
		assert!(read(&[bitmap]).is_err());
	}

	#[test]
	fn a_bad_preferred_flavor_still_allows_the_plain_dib() {
		let mut tried = Vec::new();
		let result = read_image(
			|id| id != u32::from(CF_HDROP),
			|id| {
				tried.push(id);
				if id == u32::from(CF_DIB) {
					Ok(id)
				} else {
					Err(io::ErrorKind::InvalidData.into())
				}
			},
		);
		assert_eq!(result.unwrap(), Some(u32::from(CF_DIB)));
		assert_eq!(tried, [FORMATS.png, u32::from(CF_DIBV5), u32::from(CF_DIB)]);
	}
}

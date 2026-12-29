//! Desktop clipboard access for callers without a window or a running UI loop.
//! Reads distinguish an absent flavor from a failed transfer. Selection-based
//! hosts keep serving a copy until it is superseded or the process exits.

#![cfg(any(target_os = "macos", target_os = "linux", windows))]

use std::io;

use stencil_filetype::FileType;
pub use stencil_filetype::clipboard::PictureAs;
use stencil_image::{Bitmap, Limits};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(test)]
mod tests;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "macos")]
use mac as host;
#[cfg(windows)]
use windows as host;

const MAX_BYTES: usize = 512 << 20;
const LIMITS: Limits = Limits { pixels: (MAX_BYTES / 4) as u64, ..Limits::NONE };

// Win32 has one open clipboard per process. Serialize concurrent native text
// and picture requests, including callers running on different worker pools.
#[cfg(windows)]
static ACCESS: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Reads plain text, or `None` if the selection has no text flavor.
///
/// # Errors
/// Returns the host error if the clipboard is inaccessible or the transfer
/// fails.
pub fn text() -> io::Result<Option<String>> {
	#[cfg(windows)]
	let _guard = ACCESS.lock();
	host::text()
}

/// Replaces the selection with plain UTF-8 text on the calling thread.
///
/// # Errors
/// Returns the host error if it cannot claim the clipboard or write the text.
pub fn set_text(text: &str) -> io::Result<()> {
	#[cfg(windows)]
	let _guard = ACCESS.lock();
	host::set_text(text)
}

/// Reads a picture for a PNG-only receiver or preserves a supported original
/// encoding from a Linux selection. The type identifies the returned bytes.
///
/// # Errors
/// Fails if an advertised picture cannot be transferred, decoded or encoded.
pub fn image(representation: PictureAs) -> io::Result<Option<(FileType, Vec<u8>)>> {
	#[cfg(target_os = "linux")]
	let png = {
		let Some(bytes) = linux::picture()? else {
			return Ok(None);
		};
		if representation == PictureAs::Copied
			&& let Some(kind) = stencil_filetype::clipboard::sniff_picture(&bytes)
		{
			return Ok(Some((kind, bytes)));
		}
		Some(picture_png(bytes)?)
	};
	#[cfg(not(target_os = "linux"))]
	let png = {
		let _ = representation;
		#[cfg(windows)]
		let _guard = ACCESS.lock();
		host::image_png()?
	};
	Ok(png.map(|bytes| (FileType::Png, bytes)))
}

fn encode_png(bitmap: &Bitmap) -> io::Result<Vec<u8>> {
	let mut png = Vec::new();
	stencil_image::encode_png(bitmap.width, bitmap.height, &bitmap.pixels, &mut png)?;
	Ok(png)
}

#[cfg(any(target_os = "linux", windows))]
fn picture_png(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
	use stencil_image::Format;
	let format = Format::sniff(&bytes)
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unknown clipboard image"))?;
	let bitmap = stencil_image::decode(format, &bytes, LIMITS).map_err(io::Error::other)?;
	if format == Format::Png {
		Ok(bytes)
	} else {
		encode_png(&bitmap)
	}
}

#[cfg(any(windows, test))]
fn dib_to_png(dib: &[u8]) -> io::Result<Vec<u8>> {
	let bitmap = stencil_image::decode_dib(dib, LIMITS).map_err(io::Error::other)?;
	encode_png(&bitmap)
}

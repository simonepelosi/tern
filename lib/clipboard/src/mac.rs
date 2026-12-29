//! The macOS general pasteboard, usable from native worker threads. File
//! URLs have priority over Finder's synthesized icon representation.

use std::io;

use objc2::{
	AnyThread,
	rc::{Retained, autoreleasepool},
	runtime::ProtocolObject,
};
use objc2_app_kit::{
	NSBitmapImageRep, NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypePNG,
	NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardWriting,
};
use objc2_core_graphics::{
	CGBitmapContextCreate, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
	kCGColorSpaceSRGB,
};
use objc2_foundation::{NSArray, NSData, NSPoint, NSRect, NSSize, NSString, NSURL};
use stencil_color::PremulRgba8;
use stencil_image::Bitmap;

use crate::{LIMITS, MAX_BYTES, encode_png};

/// The POSIX path of a file-URL pasteboard item, resolving file reference URLs.
/// A string containing a URL is not itself a file selection.
pub fn file_path(item: &NSPasteboardItem) -> Option<String> {
	// SAFETY: immutable AppKit pasteboard-type constant.
	let file = unsafe { NSPasteboardTypeFileURL };
	let location = item.stringForType(file)?;
	let url = NSURL::URLWithString(&location)?;
	url.filePathURL()?.path().map(|path| path.to_string())
}

/// Returns every selected file in Finder order, preserving embedded newlines.
pub fn files() -> Vec<String> {
	autoreleasepool(|_| {
		let items = NSPasteboard::generalPasteboard()
			.pasteboardItems()
			.unwrap_or_default();
		items.iter().filter_map(|item| file_path(&item)).collect()
	})
}

pub(super) fn text() -> io::Result<Option<String>> {
	autoreleasepool(|_| {
		// SAFETY: immutable AppKit pasteboard-type constant.
		let kind = unsafe { NSPasteboardTypeString };
		let board = NSPasteboard::generalPasteboard();
		if board
			.availableTypeFromArray(&NSArray::from_slice(&[kind]))
			.is_none()
		{
			return Ok(None);
		}
		board
			.stringForType(kind)
			.map(|text| Some(text.to_string()))
			.ok_or_else(|| io::Error::other("could not read pasteboard text"))
	})
}

pub(super) fn set_text(text: &str) -> io::Result<()> {
	autoreleasepool(|_| {
		// Prepare the item before claiming the clipboard. Setting data on the
		// board after ownership has changed logs an AppKit warning to stderr.
		let item = NSPasteboardItem::new();
		// SAFETY: immutable AppKit pasteboard-type constant.
		let kind = unsafe { NSPasteboardTypeString };
		if !item.setString_forType(&NSString::from_str(text), kind) {
			return Err(io::Error::other("could not prepare pasteboard text"));
		}
		let writer: Retained<ProtocolObject<dyn NSPasteboardWriting>> =
			ProtocolObject::from_retained(item);
		let objects = NSArray::from_retained_slice(&[writer]);
		let board = NSPasteboard::generalPasteboard();
		board.clearContents();
		board
			.writeObjects(&objects)
			.then_some(())
			.ok_or_else(|| io::Error::other("could not write pasteboard text"))
	})
}

/// Decodes the general pasteboard's PNG or TIFF in straight-alpha sRGB.
///
/// # Errors
/// Fails when an offered image cannot be read, is corrupt or exceeds the pixel
/// budget.
pub fn bitmap() -> io::Result<Option<Bitmap>> {
	autoreleasepool(|_| {
		let board = NSPasteboard::generalPasteboard();
		// SAFETY: immutable AppKit pasteboard-type constants.
		let (png, tiff, file) =
			unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF, NSPasteboardTypeFileURL) };
		if board
			.availableTypeFromArray(&NSArray::from_slice(&[file]))
			.is_some()
			|| board
				.availableTypeFromArray(&NSArray::from_slice(&[png, tiff]))
				.is_none()
		{
			return Ok(None);
		}
		board
			.dataForType(png)
			.or_else(|| board.dataForType(tiff))
			.filter(|data| data.length() <= MAX_BYTES)
			.and_then(|data| decode(&data))
			.map(Some)
			.ok_or_else(|| {
				io::Error::new(io::ErrorKind::InvalidData, "could not decode pasteboard image")
			})
	})
}

pub(super) fn image_png() -> io::Result<Option<Vec<u8>>> {
	bitmap()?.as_ref().map(encode_png).transpose()
}

fn decode(data: &NSData) -> Option<Bitmap> {
	let rep = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), data)?;
	let image = rep.CGImage()?;
	let width = CGImage::width(Some(&image));
	let height = CGImage::height(Some(&image));
	let row = width.checked_mul(4)?;
	let (w, h) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
	if width == 0 || height == 0 || !LIMITS.allow(w, h) {
		return None;
	}
	let mut bitmap = Bitmap {
		width:  w,
		height: h,
		pixels: vec![PremulRgba8::default(); width.checked_mul(height)?],
	};
	// SAFETY: immutable CoreGraphics color-space name constant.
	let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
	let info = CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0;
	// SAFETY: the bitmap holds `height` rows of `row` bytes, and remains
	// allocated and exclusively borrowed until the context is dropped.
	let context = unsafe {
		CGBitmapContextCreate(
			bitmap.pixels.as_mut_ptr().cast(),
			width,
			height,
			8,
			row,
			Some(&space),
			info,
		)
	}?;
	let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(f64::from(w), f64::from(h)));
	CGContext::draw_image(Some(&context), bounds, Some(&image));
	drop(context);
	Some(bitmap.unpremultiply())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_real_file_items_resolve_paths() {
		autoreleasepool(|_| {
			let item = NSPasteboardItem::new();
			let url = NSString::from_str("file:///tmp/one%20two%0Athree.png");
			// SAFETY: immutable AppKit pasteboard-type constants.
			let (text, file) = unsafe { (NSPasteboardTypeString, NSPasteboardTypeFileURL) };
			assert!(item.setString_forType(&url, text));
			assert!(file_path(&item).is_none());
			assert!(item.setString_forType(&url, file));
			assert_eq!(file_path(&item).as_deref(), Some("/tmp/one two\nthree.png"));
		});
	}
}

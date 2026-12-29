//! The general pasteboard (Electron's `clipboard`): plain text
//! (`public.utf8-plain-text`), HTML (`public.html`), a bitmap (PNG or TIFF
//! read, PNG written), file URLs and raw flavors of any UTI.

use objc2::{
	rc::{Retained, autoreleasepool},
	runtime::ProtocolObject,
};
use objc2_app_kit::{
	NSPasteboard, NSPasteboardItem, NSPasteboardType, NSPasteboardTypeHTML, NSPasteboardTypePNG,
	NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSString, NSURL};

use super::drag;
use crate::{ClipboardData, Image};

/// A thread-safe view of macOS's general pasteboard (`NSPasteboard`),
/// usable from background worker threads so promised pasteboard data from a
/// slow or unresponsive source app never blocks the UI thread: what the
/// host's clipboard detaches ([`crate::Clipboard::detach`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct GeneralClipboard;

impl crate::Clipboard for GeneralClipboard {
	fn text(&self) -> Option<String> {
		text()
	}

	fn data(&self) -> ClipboardData {
		read()
	}

	fn data_undecoded(&self) -> ClipboardData {
		read_undecoded()
	}

	fn types(&self) -> Vec<String> {
		types()
	}

	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		flavors(types)
	}

	fn detach(&self) -> Option<Box<dyn crate::Clipboard + Send>> {
		Some(Box::new(Self))
	}
}

/// Every flavor on the general pasteboard, the image (PNG, else TIFF)
/// decoded.
pub fn read() -> ClipboardData {
	autoreleasepool(|_| {
		let mut data = read_undecoded();
		// Copied files carry their icon: it is not a pasted image.
		if data.files.is_empty() {
			data.image = stencil_clipboard::mac::bitmap()
				.ok()
				.flatten()
				.map(|bitmap| Image {
					width:    bitmap.width,
					height:   bitmap.height,
					scale:    1.0,
					pixels:   bitmap.pixels.into(),
					template: false,
				});
		}
		data
	})
}

/// Every flavor on the general pasteboard but the image, which is left
/// `None`: a paste that hands the picture on as it was copied decodes only
/// when it must.
pub fn read_undecoded() -> ClipboardData {
	autoreleasepool(|_| {
		let pasteboard = NSPasteboard::generalPasteboard();
		// SAFETY: immutable AppKit pasteboard-type constant.
		let html = unsafe { NSPasteboardTypeHTML };
		let _span = tracing::debug_span!("clipboard_read").entered();
		let dropped = drag::read(&pasteboard);
		let html = if pasteboard
			.availableTypeFromArray(&NSArray::from_slice(&[html]))
			.is_some()
		{
			pasteboard.stringForType(html).map(|html| html.to_string())
		} else {
			None
		};
		ClipboardData {
			text: dropped.text,
			html,
			image: None,
			svg_image: None,
			files: dropped.files,
			custom: Vec::new(),
		}
	})
}

/// The items on the general pasteboard, in order.
fn items() -> Vec<Retained<NSPasteboardItem>> {
	NSPasteboard::generalPasteboard()
		.pasteboardItems()
		.map_or_default(|items| items.to_vec())
}

/// The distinct types (UTIs) of every item on the general pasteboard, in
/// pasteboard order.
pub fn types() -> Vec<String> {
	autoreleasepool(|_| {
		let mut types: Vec<String> = Vec::new();
		for item in items() {
			for kind in &item.types() {
				let kind = kind.to_string();
				if !types.contains(&kind) {
					types.push(kind);
				}
			}
		}
		types
	})
}

/// The raw bytes of each of `types` present on the general pasteboard, in
/// pasteboard order (items in order, each item's types in order; the first
/// occurrence of a type wins).
pub fn flavors(types: &[&str]) -> Vec<(String, Vec<u8>)> {
	autoreleasepool(|_| {
		let mut found: Vec<(String, Vec<u8>)> = Vec::new();
		for item in items() {
			for kind in &item.types() {
				let name = kind.to_string();
				if !types.contains(&name.as_str()) || found.iter().any(|(k, _)| *k == name) {
					continue;
				}
				if let Some(data) = item.dataForType(&kind) {
					found.push((name, data.to_vec()));
				}
			}
		}
		tracing::debug!(asked = types.len(), found = found.len(), "clipboard flavors read");
		found
	})
}

/// Replaces the general pasteboard's contents with `data`: one item holding
/// the text, HTML, image (PNG) and custom flavors, then one item per file
/// URL.
pub fn write(data: &ClipboardData) {
	let pasteboard = NSPasteboard::generalPasteboard();
	pasteboard.clearContents();
	// SAFETY: immutable AppKit pasteboard-type constants.
	let (string, html, png) =
		unsafe { (NSPasteboardTypeString, NSPasteboardTypeHTML, NSPasteboardTypePNG) };
	let item = NSPasteboardItem::new();
	let mut filled = false;
	let mut set = |value: Option<&str>, kind: &NSPasteboardType| {
		if let Some(value) = value {
			filled |= item.setString_forType(&NSString::from_str(value), kind);
		}
	};
	set(data.text.as_deref(), string);
	set(data.html.as_deref(), html);
	if let Some(bytes) = data.image.as_ref().and_then(crate::clipboard_png::encode) {
		filled |= item.setData_forType(&NSData::from_vec(bytes), png);
	}
	for (index, (kind, bytes)) in data.custom.iter().enumerate() {
		if !data.custom[..index].iter().any(|(k, _)| k == kind) {
			filled |= item.setData_forType(&NSData::with_bytes(bytes), &NSString::from_str(kind));
		}
	}
	tracing::debug!(
		text = data.text.as_ref().map(String::len),
		html = data.html.as_ref().map(String::len),
		image = data.image.is_some(),
		files = data.files.len(),
		custom = data.custom.len(),
		"clipboard written"
	);
	let mut writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = Vec::new();
	if filled {
		writers.push(ProtocolObject::from_retained(item));
	}
	writers.extend(
		data
			.files
			.iter()
			.filter_map(NSURL::from_file_path)
			.map(ProtocolObject::from_retained),
	);
	if !writers.is_empty() {
		pasteboard.writeObjects(&NSArray::from_retained_slice(&writers));
	}
}

/// Plain text on the general pasteboard.
pub fn text() -> Option<String> {
	stencil_clipboard::text().ok().flatten()
}

/// Replaces the general pasteboard's contents with plain text.
pub fn set_text(text: &str) {
	if let Err(error) = stencil_clipboard::set_text(text) {
		tracing::warn!(%error, "could not write pasteboard text");
	}
}

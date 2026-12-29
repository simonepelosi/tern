//! Drag and drop with the system: the view's `NSDraggingDestination` state
//! (the app's answer to the drag over it), reading dropped pasteboards, and
//! the `NSDraggingItem`s [`Host::start_drag`](crate::Host::start_drag) hands
//! to an `NSDraggingSession`.
//!
//! Operations map like Chromium's: `NSDragOperationGeneric` counts as
//! [`DropOp::Move`] (Finder asks for it when moving), and a move the app
//! drags out allows `Move | Generic`. Promised files (`NSFilePromiseReceiver`:
//! Mail attachments, Photos) are not read: the view registers for file URLs,
//! URLs and plain text only, so promise-only drags do not enter.

use std::cell::Cell;

use objc2::{
	AnyThread,
	rc::Retained,
	runtime::{AnyObject, ProtocolObject},
};
use objc2_app_kit::{
	NSDragOperation, NSDraggingItem, NSEvent, NSEventType, NSImage, NSPasteboard, NSPasteboardType,
	NSPasteboardTypeFileURL, NSPasteboardTypeString, NSPasteboardTypeURL, NSPasteboardWriting,
	NSView, NSWorkspace,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString, NSURL};
use stencil_color::Rgba8;

use super::{input, menu};
use crate::{DVec2, DragData, DragKinds, DragOps, DropOp, Event, Image, Pointer, PointerButton};

/// The pasteboard types the view accepts drops of: file URLs, URLs and
/// plain text.
pub fn accepted_types() -> Retained<NSArray<NSPasteboardType>> {
	// SAFETY: immutable AppKit pasteboard-type constants.
	let types = unsafe { [NSPasteboardTypeFileURL, NSPasteboardTypeURL, NSPasteboardTypeString] };
	NSArray::from_slice(&types)
}

/// The drag over the view (`NSDraggingDestination`) and the app's answer to
/// it. Reset when the drag leaves, drops or ends.
pub struct DropTarget {
	/// Operations of the [`Event::DragEnter`]/[`Event::DragOver`] the app is
	/// handling; `Some` only during that `event` callback.
	answering: Cell<Option<DragOps>>,
	/// The app's last answer for this drag (`None` rejects).
	answer:    Cell<Option<DropOp>>,
	/// The source's operation mask (filtered by the held modifiers).
	mask:      Cell<NSDragOperation>,
	/// Between `DragEnter` and `DragLeave`/`Drop`.
	inside:    Cell<bool>,
}

impl DropTarget {
	/// No drag over the view.
	pub const fn new() -> Self {
		Self {
			answering: Cell::new(None),
			answer:    Cell::new(None),
			mask:      Cell::new(NSDragOperation::None),
			inside:    Cell::new(false),
		}
	}

	/// A drag entered with the source mask `mask`: no answer yet.
	pub fn enter(&self, mask: NSDragOperation) {
		self.inside.set(true);
		self.answer.set(None);
		self.mask.set(mask);
	}

	/// The drag moved or its modifiers changed the source mask.
	pub fn update(&self, mask: NSDragOperation) {
		self.mask.set(mask);
	}

	/// Whether the drag is over the view (entered, not left or dropped).
	pub const fn inside(&self) -> bool {
		self.inside.get()
	}

	/// Forgets the drag; returns whether it was inside (a `DragLeave` is
	/// due).
	pub fn leave(&self) -> bool {
		self.answer.set(None);
		self.mask.set(NSDragOperation::None);
		self.inside.replace(false)
	}

	/// Starts answering `event` if it is a drag query: until
	/// [`answered`](Self::answered), [`answer`](Self::answer) applies, and an
	/// unanswered query rejects.
	pub fn answering(&self, event: &Event) {
		if let Event::DragEnter { allowed, .. } | Event::DragOver { allowed, .. } = event {
			self.answering.set(Some(*allowed));
			self.answer.set(None);
		}
	}

	/// The app's callback for the query returned.
	pub fn answered(&self) {
		self.answering.set(None);
	}

	/// The app's answer to the query being handled (no-op otherwise); an
	/// operation outside its allowed set rejects.
	pub fn answer(&self, op: Option<DropOp>) {
		if let Some(allowed) = self.answering.get() {
			self.answer.set(op.filter(|op| allowed.contains(*op)));
		}
	}

	/// The operation last accepted, if any.
	pub const fn accepted(&self) -> Option<DropOp> {
		self.answer.get()
	}

	/// The last answer as AppKit's reply.
	pub fn reply(&self) -> NSDragOperation {
		self
			.answer
			.get()
			.map_or(NSDragOperation::None, |op| to_ns(op, self.mask.get()))
	}
}

/// The operations of a source mask.
pub fn ops(mask: NSDragOperation) -> DragOps {
	let mut ops = DragOps::NONE;
	if mask.contains(NSDragOperation::Copy) {
		ops = ops.with(DropOp::Copy);
	}
	if mask.intersects(NSDragOperation::Move | NSDragOperation::Generic) {
		ops = ops.with(DropOp::Move);
	}
	if mask.contains(NSDragOperation::Link) {
		ops = ops.with(DropOp::Link);
	}
	ops
}

/// The source mask allowing `ops`.
pub fn mask(ops: DragOps) -> NSDragOperation {
	let mut mask = NSDragOperation::None;
	if ops.contains(DropOp::Copy) {
		mask |= NSDragOperation::Copy;
	}
	if ops.contains(DropOp::Move) {
		mask |= NSDragOperation::Move | NSDragOperation::Generic;
	}
	if ops.contains(DropOp::Link) {
		mask |= NSDragOperation::Link;
	}
	mask
}

/// The reply for `op` under the source mask `mask`: a move is `Generic`
/// when the source allows only that.
const fn to_ns(op: DropOp, mask: NSDragOperation) -> NSDragOperation {
	match op {
		DropOp::Copy => NSDragOperation::Copy,
		DropOp::Move if !mask.contains(NSDragOperation::Move) => NSDragOperation::Generic,
		DropOp::Move => NSDragOperation::Move,
		DropOp::Link => NSDragOperation::Link,
	}
}

/// The operation a target performed on a finished drag; `None` for
/// `NSDragOperationNone` (canceled or rejected) and operations never
/// allowed (delete, private).
pub fn performed(op: NSDragOperation) -> Option<DropOp> {
	if op.contains(NSDragOperation::Copy) {
		Some(DropOp::Copy)
	} else if op.intersects(NSDragOperation::Move | NSDragOperation::Generic) {
		Some(DropOp::Move)
	} else if op.contains(NSDragOperation::Link) {
		Some(DropOp::Link)
	} else {
		None
	}
}

/// What a dragging pasteboard carries: its file-URL items, whether it has
/// plain text, and whether it has non-file URL items.
pub fn kinds(pasteboard: &NSPasteboard) -> DragKinds {
	// SAFETY: immutable AppKit pasteboard-type constants.
	let (file, url, string) =
		unsafe { (NSPasteboardTypeFileURL, NSPasteboardTypeURL, NSPasteboardTypeString) };
	let mut kinds = DragKinds::default();
	for item in pasteboard.pasteboardItems().unwrap_or_default() {
		let types = item.types();
		if types.containsObject(file) {
			kinds.files += 1;
		} else if types.containsObject(url) {
			kinds.urls = true;
		}
	}
	kinds.text = pasteboard
		.availableTypeFromArray(&NSArray::from_slice(&[string]))
		.is_some();
	kinds
}

/// The files (paths of file-URL items, file reference URLs resolved), web
/// URLs (other URL items) and plain text on a dropped pasteboard.
pub fn read(pasteboard: &NSPasteboard) -> DragData {
	// SAFETY: immutable AppKit pasteboard-type constants.
	let (file, url, string) =
		unsafe { (NSPasteboardTypeFileURL, NSPasteboardTypeURL, NSPasteboardTypeString) };
	let mut data = DragData::default();
	for item in pasteboard.pasteboardItems().unwrap_or_default() {
		let types = item.types();
		if types.containsObject(file) {
			if let Some(path) = stencil_clipboard::mac::file_path(&item) {
				data.files.push(path.into());
			}
		} else if types.containsObject(url)
			&& let Some(location) = item.stringForType(url)
		{
			data.urls.push(location.to_string());
		}
	}
	if pasteboard
		.availableTypeFromArray(&NSArray::from_slice(&[string]))
		.is_some()
	{
		data.text = pasteboard
			.stringForType(string)
			.map(|text| text.to_string());
	}
	data
}

/// A drag this app started ([`Host::start_drag`](crate::Host::start_drag)).
#[derive(Clone, Copy)]
pub struct Source {
	/// What targets may do with it.
	pub allowed: DragOps,
	/// The pressed button whose release the drag loop swallows (`None` for
	/// buttons the app never sees).
	pub button:  Option<PointerButton>,
	/// The pointer (mouse or pen) holding that button.
	pub pointer: Pointer,
}

/// A drag [`Host::start_drag`](crate::Host::start_drag) asked for, begun
/// with `beginDraggingSessionWithItems:event:source:` once the callback
/// returns.
pub struct Outgoing {
	/// One item per file, URL and the text.
	pub items:  Retained<NSArray<NSDraggingItem>>,
	/// The mouse-down or mouse-dragged event it starts from.
	pub event:  Retained<NSEvent>,
	/// What the session's source answers and reports.
	pub source: Source,
}

impl Outgoing {
	/// Items for `data` dragged from `view` with `image` held at its point
	/// under the pointer of `event` (a default image when `None`), or `None`
	/// when `event` is no mouse press or drag or `data` is empty.
	pub fn new(
		view: &NSView,
		event: Retained<NSEvent>,
		data: &DragData,
		image: Option<(&Image, DVec2)>,
		allowed: DragOps,
	) -> Option<Self> {
		let button = match event.r#type() {
			NSEventType::LeftMouseDown | NSEventType::LeftMouseDragged => Some(PointerButton::Primary),
			NSEventType::RightMouseDown | NSEventType::RightMouseDragged => {
				Some(PointerButton::Secondary)
			},
			NSEventType::OtherMouseDown | NSEventType::OtherMouseDragged => {
				input::other_button(&event)
			},
			_ => return None,
		};
		let held_by = input::pointer(&event);
		let writers = writers(data);
		if writers.is_empty() {
			return None;
		}
		let (picture, grab) = image
			.and_then(|(image, grab)| Some((menu::image(image)?, NSPoint::new(grab.x, grab.y))))
			.unwrap_or_else(|| default_image(data));
		let size = picture.size();
		// The view is flipped: the frame's origin is its top-left.
		let pointer = view.convertPoint_fromView(event.locationInWindow(), None);
		let frame = NSRect::new(NSPoint::new(pointer.x - grab.x, pointer.y - grab.y), size);
		let picture: &AnyObject = &picture;
		let items: Vec<_> = writers
			.iter()
			.enumerate()
			.map(|(index, writer)| {
				let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
				// The first item shows the image; the others ride along unseen.
				// SAFETY: the contents are an `NSImage` (or none), as required.
				unsafe { item.setDraggingFrame_contents(frame, (index == 0).then_some(picture)) };
				item
			})
			.collect();
		Some(Self {
			items: NSArray::from_retained_slice(&items),
			event,
			source: Source { allowed, button, pointer: held_by },
		})
	}
}

/// Pasteboard writers for `data`: a file URL per file, a URL per web URL,
/// then the text (blobs are web-only and ignored).
fn writers(data: &DragData) -> Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
	let files = data
		.files
		.iter()
		.map(|path| NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy())));
	let urls = data
		.urls
		.iter()
		.filter_map(|url| NSURL::URLWithString(&NSString::from_str(url)));
	let mut writers: Vec<_> = files
		.chain(urls)
		.map(ProtocolObject::from_retained)
		.collect();
	if let Some(text) = &data.text {
		writers.push(ProtocolObject::from_retained(NSString::from_str(text)));
	}
	writers
}

/// Side of the default drag image, in points.
const DEFAULT_SIDE: f64 = 32.0;

/// The default drag image and its grab point (its center): the Finder icon
/// of the files, else a translucent rounded square.
fn default_image(data: &DragData) -> (Retained<NSImage>, NSPoint) {
	let center = NSPoint::new(DEFAULT_SIDE / 2.0, DEFAULT_SIDE / 2.0);
	let paths: Vec<_> = data
		.files
		.iter()
		.map(|path| NSString::from_str(&path.to_string_lossy()))
		.collect();
	if !paths.is_empty()
		&& let Some(icon) =
			NSWorkspace::sharedWorkspace().iconForFiles(&NSArray::from_retained_slice(&paths))
	{
		icon.setSize(NSSize::new(DEFAULT_SIDE, DEFAULT_SIDE));
		return (icon, center);
	}
	let placeholder = menu::image(&placeholder()).unwrap_or_else(|| {
		NSImage::initWithSize(NSImage::alloc(), NSSize::new(DEFAULT_SIDE, DEFAULT_SIDE))
	});
	(placeholder, center)
}

/// A translucent gray rounded square, `DEFAULT_SIDE` points at 2×.
fn placeholder() -> Image {
	const SIDE: u32 = 64;
	const RADIUS: f64 = 12.0;
	let side = f64::from(SIDE);
	let mut pixels = Vec::with_capacity((SIDE * SIDE) as usize);
	for y in 0..SIDE {
		for x in 0..SIDE {
			// Distance past the corner circle's center, per axis.
			let past = |v: u32| {
				(RADIUS - (f64::from(v) + 0.5))
					.max(f64::from(v) + 0.5 - (side - RADIUS))
					.max(0.0)
			};
			let inside = past(x).hypot(past(y)) <= RADIUS;
			pixels.push(Rgba8::new(128, 128, 136, if inside { 160 } else { 0 }));
		}
	}
	Image { width: SIDE, height: SIDE, scale: 2.0, pixels: pixels.into(), template: false }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn generic_counts_as_move_both_ways() {
		// Finder's file drags allow every operation; Generic alone still moves.
		assert_eq!(ops(NSDragOperation::Every), DragOps::ALL);
		assert_eq!(ops(NSDragOperation::Generic), DragOps::MOVE);
		assert_eq!(ops(mask(DragOps::MOVE)), DragOps::MOVE);
		assert_eq!(performed(NSDragOperation::Generic), Some(DropOp::Move));
		assert_eq!(performed(NSDragOperation::None), None);
		assert_eq!(performed(NSDragOperation::Delete), None);
		// A move answered to a Generic-only source replies Generic.
		assert_eq!(to_ns(DropOp::Move, NSDragOperation::Generic), NSDragOperation::Generic);
		assert_eq!(to_ns(DropOp::Move, NSDragOperation::Every), NSDragOperation::Move);
	}

	#[test]
	fn answers_apply_only_to_the_query_being_handled() {
		let target = DropTarget::new();
		target.enter(NSDragOperation::Copy | NSDragOperation::Move);
		target.answer(Some(DropOp::Copy));
		assert_eq!(target.accepted(), None, "no query is being handled");
		let over = Event::DragOver {
			pos:     crate::Vec2::default(),
			allowed: DragOps::COPY,
			mods:    crate::Modifiers::default(),
		};
		target.answering(&over);
		target.answer(Some(DropOp::Move));
		assert_eq!(target.accepted(), None, "outside the allowed set rejects");
		target.answer(Some(DropOp::Copy));
		target.answered();
		assert_eq!(target.reply(), NSDragOperation::Copy);
		// The next query starts unanswered.
		target.answering(&over);
		target.answered();
		assert_eq!(target.reply(), NSDragOperation::None);
		assert!(target.leave() && !target.leave());
	}
}

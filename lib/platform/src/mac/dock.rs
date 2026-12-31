//! The Dock tile — the app icon of unbundled runs, badge, attention requests
//! and a progress bar drawn over the app icon — and the recent-documents list
//! the Dock menu shows. App-wide: the last call from any window wins.

use std::{
	cell::{Cell, RefCell},
	mem::ManuallyDrop,
	path::Path,
	ptr::NonNull,
	sync::Once,
};

use dispatch2::DispatchQueue;
use objc2::{AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained};
use objc2_app_kit::{
	NSApplication, NSBezierPath, NSColor, NSDockTile, NSDocumentController, NSGraphicsContext,
	NSImage, NSImageScaling, NSImageView, NSRequestUserAttentionType, NSResponder, NSView,
};
use objc2_foundation::{
	MainThreadMarker, NSData, NSObject, NSPoint, NSRect, NSSize, NSString, NSURL,
};

use super::Post as _;
use crate::Progress;

/// Left and right inset of the progress bar (fraction of the tile width).
const BAR_INSET_X: f64 = 0.1;
/// Bottom inset of the bar (fraction of the tile height).
const BAR_INSET_Y: f64 = 0.08;
/// Bar height (fraction of the tile height).
const BAR_HEIGHT: f64 = 0.1;

/// Stripe width of the indeterminate bar, in bar heights.
const STRIPE: f64 = 0.8;

thread_local! {
	/// The progress bar over the app icon while the tile shows one. Never
	/// dropped: the process exits with it.
	static BAR: ManuallyDrop<RefCell<Option<Retained<ProgressBar>>>> =
		const { ManuallyDrop::new(RefCell::new(None)) };
	/// Set once `set_app_icon` installed an explicit user choice so the
	/// deferred `after_launch` install does not overwrite it.
	static CUSTOM_ICON: Cell<bool> = const { Cell::new(false) };
}

define_class!(
	// SAFETY:
	// - NSView may be subclassed; it is main-thread-only, declared below.
	// - `ProgressBar` does not implement `Drop`.
	#[unsafe(super(NSView, NSResponder, NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = Cell<Progress>]
	struct ProgressBar;

	// SAFETY: `drawRect:` matches NSView's declaration.
	impl ProgressBar {
		#[unsafe(method(drawRect:))]
		fn draw_rect(&self, _dirty: NSRect) {
			self.draw();
		}
	}
);

impl ProgressBar {
	/// A bar of `frame` (tile points) showing nothing yet.
	fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(Cell::new(Progress::None));
		// SAFETY: `initWithFrame:` is NSView's designated initializer.
		unsafe { msg_send![super(this), initWithFrame: frame] }
	}

	/// Draws a rounded track and its fill: the accent color for normal and
	/// indeterminate progress (diagonal stripes across the whole bar for
	/// the latter), red for an error, yellow while paused.
	///
	/// Drawn by hand rather than with an `NSProgressIndicator`: the Dock
	/// shows a snapshot of the tile, so a stock indicator could neither be
	/// tinted nor animate.
	fn draw(&self) {
		let bounds = self.bounds();
		let radius = bounds.size.height / 2.0;
		let track = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, radius, radius);
		NSColor::colorWithWhite_alpha(0.1, 0.65).setFill();
		track.fill();
		let (fraction, color) = match self.ivars().get() {
			Progress::None => return,
			Progress::Normal(fraction) => (Some(fraction), NSColor::controlAccentColor()),
			Progress::Indeterminate => (None, NSColor::controlAccentColor()),
			Progress::Error(fraction) => (Some(fraction), NSColor::systemRedColor()),
			Progress::Paused(fraction) => (Some(fraction), NSColor::systemYellowColor()),
		};
		NSGraphicsContext::saveGraphicsState_class();
		track.addClip();
		color.setFill();
		if let Some(fraction) = fraction {
			let mut fill = bounds;
			fill.size.width = (bounds.size.width * fraction.clamp(0.0, 1.0)).round();
			NSBezierPath::fillRect(fill);
		} else {
			// Slanted stripes, one bar height wide at the base, from one
			// height left of the bar to its right end.
			let NSRect { origin, size } = bounds;
			let stripe = size.height * STRIPE;
			let count = ((size.width + size.height) / (stripe * 2.0)).ceil() as usize;
			for index in 0..count {
				let x = origin.x - size.height + index as f64 * stripe * 2.0;
				let path = NSBezierPath::bezierPath();
				path.moveToPoint(NSPoint::new(x, origin.y));
				path.lineToPoint(NSPoint::new(x + stripe, origin.y));
				path.lineToPoint(NSPoint::new(x + stripe + size.height, origin.y + size.height));
				path.lineToPoint(NSPoint::new(x + size.height, origin.y + size.height));
				path.closePath();
				path.fill();
			}
		}
		NSGraphicsContext::restoreGraphicsState_class();
	}
}

/// Installs the app's icon ([`install_app_icon`]) on the main queue once the
/// launch turned interactive; later calls do nothing. Rendering it for the
/// Dock takes tens of milliseconds, which would otherwise hold back the first
/// frame or the input after it.
pub fn after_launch() {
	static FIRST: Once = Once::new();
	FIRST.call_once(|| {
		DispatchQueue::main().post(|| {
			if let Some(mtm) = MainThreadMarker::new() {
				install_app_icon(mtm);
			}
		});
	});
}

/// Makes the app's icon ([`AppIdentity::icon`](crate::AppIdentity::icon),
/// its `.icns`) the application icon the Dock, the app switcher and the
/// progress bar show, unless the main bundle declares its own
/// (`CFBundleIconFile` / `CFBundleIconName`): unbundled runs (`cargo run`,
/// `target/release/<app>`) would show the generic executable icon.
pub fn install_app_icon(mtm: MainThreadMarker) {
	if CUSTOM_ICON.with(Cell::get) {
		return;
	}
	let Some(icon) = crate::app_identity().icon else {
		return;
	};
	let _span = tracing::debug_span!("install_app_icon", bytes = icon.icns.len()).entered();
	let declared = super::main_bundle().is_some_and(|bundle| {
		["CFBundleIconFile", "CFBundleIconName"]
			.into_iter()
			.any(|key| {
				bundle
					.objectForInfoDictionaryKey(&NSString::from_str(key))
					.is_some()
			})
	});
	if declared {
		return;
	}
	// SAFETY: the bytes are `'static` and only read; `freeWhenDone: false`
	// leaves them alone when the data goes.
	let data = unsafe {
		NSData::dataWithBytesNoCopy_length_freeWhenDone(
			NonNull::from(icon.icns).cast(),
			icon.icns.len(),
			false,
		)
	};
	let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
		tracing::warn!("cannot decode the app icon");
		return;
	};
	// SAFETY: the image is non-nil.
	unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
	// A progress bar shown before this drew over the generic icon: redraw it
	// over this one.
	let shown = BAR.with(|bar| bar.borrow_mut().take().map(|bar| bar.ivars().get()));
	if let Some(progress) = shown {
		set_progress(mtm, progress);
	}
}

/// Sets the running app's Dock and app-switcher icon to `choice` (`None` or
/// empty PNG restores the primary bundled icon).
pub fn set_app_icon(mtm: MainThreadMarker, choice: Option<&crate::AppIconChoice>) {
	let png = choice.filter(|c| !c.png.is_empty()).map(|c| c.png);
	let Some(bytes) = png else {
		CUSTOM_ICON.with(|c| c.set(false));
		let app = NSApplication::sharedApplication(mtm);
		// Passing `nil` restores the bundle's primary icon when bundled.
		// SAFETY: `nil` is explicitly documented to reset to the default icon.
		unsafe { app.setApplicationIconImage(None) };
		install_app_icon(mtm);
		refresh_progress(mtm);
		return;
	};
	CUSTOM_ICON.with(|c| c.set(true));
	// SAFETY: `bytes` is `'static` and read-only; `freeWhenDone: false` leaves
	// it untouched when `NSData` is released.
	let data = unsafe {
		NSData::dataWithBytesNoCopy_length_freeWhenDone(
			NonNull::from(bytes).cast(),
			bytes.len(),
			false,
		)
	};
	let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
		tracing::warn!("cannot decode the selected app icon");
		return;
	};
	// SAFETY: `image` is a valid non-nil `NSImage`.
	unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&image)) };
	refresh_progress(mtm);
}

/// Redraws an active Dock progress overlay over the current application icon.
fn refresh_progress(mtm: MainThreadMarker) {
	let shown = BAR.with(|bar| bar.borrow_mut().take().map(|bar| bar.ivars().get()));
	if let Some(progress) = shown {
		set_progress(mtm, progress);
	}
}

/// Sets (`Some`) or clears (`None`) the Dock tile's badge.
pub fn set_badge(mtm: MainThreadMarker, text: Option<&str>) {
	let label = text.map(NSString::from_str);
	NSApplication::sharedApplication(mtm)
		.dockTile()
		.setBadgeLabel(label.as_deref());
}

/// Bounces the Dock icon: until the app is activated (`critical`) or once.
/// No-op while the app is active.
pub fn request_attention(mtm: MainThreadMarker, critical: bool) {
	let kind = if critical {
		NSRequestUserAttentionType::CriticalRequest
	} else {
		NSRequestUserAttentionType::InformationalRequest
	};
	NSApplication::sharedApplication(mtm).requestUserAttention(kind);
}

/// Shows `progress` as a bar over the app icon (the tile's content view
/// becomes the icon plus the bar), or restores the plain icon for
/// [`Progress::None`], then redraws the tile.
pub fn set_progress(mtm: MainThreadMarker, progress: Progress) {
	let tile = NSApplication::sharedApplication(mtm).dockTile();
	BAR.with(|bar| {
		let mut bar = bar.borrow_mut();
		if progress == Progress::None {
			if bar.take().is_some() {
				tile.setContentView(None);
				tile.display();
			}
			return;
		}
		let bar = bar.get_or_insert_with(|| install_bar(mtm, &tile));
		bar.ivars().set(progress);
		bar.setNeedsDisplay(true);
		tile.display();
	});
}

/// Makes the app icon with a progress bar over its bottom the tile's
/// content view; returns the bar.
fn install_bar(mtm: MainThreadMarker, tile: &NSDockTile) -> Retained<ProgressBar> {
	let size = tile.size();
	let icon = NSImageView::initWithFrame(NSImageView::alloc(mtm), NSRect::new(NSPoint::ZERO, size));
	icon.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
	icon.setImage(
		NSApplication::sharedApplication(mtm)
			.applicationIconImage()
			.as_deref(),
	);
	let bar = ProgressBar::new(
		mtm,
		NSRect::new(
			NSPoint::new(size.width * BAR_INSET_X, size.height * BAR_INSET_Y),
			NSSize::new(size.width * (1.0 - 2.0 * BAR_INSET_X), size.height * BAR_HEIGHT),
		),
	);
	icon.addSubview(&bar);
	tile.setContentView(Some(&icon));
	bar
}

/// Adds `path` to the app's recent documents.
pub fn add_recent_document(mtm: MainThreadMarker, path: &Path) {
	if let Some(url) = NSURL::from_file_path(path) {
		NSDocumentController::sharedDocumentController(mtm).noteNewRecentDocumentURL(&url);
	}
}

/// Empties the app's recent documents.
pub fn clear_recent_documents(mtm: MainThreadMarker) {
	// SAFETY: a nil sender is allowed for this action method.
	unsafe { NSDocumentController::sharedDocumentController(mtm).clearRecentDocuments(None) };
}

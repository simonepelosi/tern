//! System state: the app icon's badge, the accent (tint) color and the
//! display.

use std::sync::Arc;

use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::{
	MainThreadMarker, MainThreadOnly, msg_send,
	rc::{Retained, Weak},
	runtime::AnyObject,
};
use objc2_core_foundation::{CGFloat, CGRect};
use objc2_foundation::NSString;

use super::{app::StencilViewController, uikit, view::StencilView};
use crate::{DRect, Display, Event};

/// Shows `text` as the icon badge: its number, 1 for other text, none for
/// `None` or empty text.
pub fn set_badge(text: Option<&str>) {
	let count: isize = match text.map(str::trim) {
		None | Some("") => 0,
		Some(text) => text.parse().unwrap_or(1),
	};
	// SAFETY: `setApplicationIconBadgeNumber:` takes an `NSInteger`.
	let _: () = unsafe { msg_send![&*uikit::application(), setApplicationIconBadgeNumber: count] };
}

/// Whether UIKit reports `UIApplication.supportsAlternateIcons`.
pub fn app_icon_supported() -> bool {
	let app = uikit::application();
	// SAFETY: `supportsAlternateIcons` takes no arguments and returns `BOOL`.
	unsafe { msg_send![&*app, supportsAlternateIcons] }
}

/// Active alternate icon name reported by `UIApplication.alternateIconName`
/// (`None` when the primary `AppIcon` is active).
fn active_alternate_icon() -> Option<String> {
	let app = uikit::application();
	// SAFETY: `alternateIconName` takes no arguments and returns `NSString*` or
	// nil.
	let current: Option<Retained<NSString>> = unsafe { msg_send![&*app, alternateIconName] };
	current.as_deref().map(NSString::to_string)
}

/// Switches the iOS Home Screen icon via
/// `UIApplication.setAlternateIconName:completionHandler:`. `None` (or
/// `choice.alternate == None`) restores the primary `AppIcon`.
///
/// The completion block dispatches [`Event::AppIconFinished`] back to `view` on
/// the main thread with the actual active icon name and any `NSError` message
/// so Settings only keeps switches UIKit accepted and can retry rejected ones.
pub fn set_app_icon(view: &StencilView, choice: Option<&crate::AppIconChoice>) {
	let app = uikit::application();
	// SAFETY: `supportsAlternateIcons` takes no arguments and returns `BOOL`.
	let supported: bool = unsafe { msg_send![&*app, supportsAlternateIcons] };
	if !supported {
		view.dispatch(Event::AppIconFinished {
			active: active_alternate_icon(),
			error:  Some(String::from("alternate app icons are not supported")),
		});
		return;
	}
	let want = choice.and_then(|c| c.alternate);
	let current = active_alternate_icon();
	if current.as_deref() == want {
		view.dispatch(Event::AppIconFinished { active: current, error: None });
		return;
	}
	let name = want.map(NSString::from_str);
	let target = Arc::new(MainThreadBound::new(Weak::from(view), view.mtm()));
	let done = RcBlock::new(move |err: *mut AnyObject| {
		// SAFETY: UIKit passes either nil or a valid `NSError*` whose
		// `localizedDescription` returns an `NSString*`.
		let error = unsafe { err.as_ref() }.map(|e| {
			// SAFETY: as above, `e` is a live `NSError`.
			let desc: Retained<NSString> = unsafe { msg_send![e, localizedDescription] };
			desc.to_string()
		});
		let target = Arc::clone(&target);
		// UIKit invokes the completion handler on an arbitrary queue.
		DispatchQueue::main().exec_async(move || {
			if let Some(mtm) = MainThreadMarker::new()
				&& let Some(view) = target.get(mtm).load()
			{
				view.dispatch(Event::AppIconFinished { active: active_alternate_icon(), error });
			}
		});
	});
	// SAFETY: `setAlternateIconName:completionHandler:` accepts a nullable
	// `NSString*` and a completion block taking `NSError * _Nullable`.
	let _: () =
		unsafe { msg_send![&*app, setAlternateIconName: name.as_deref(), completionHandler: &*done] };
}

/// `view`'s tint color in sRGB.
pub fn accent_color(view: &StencilView) -> Option<stencil_color::Rgba> {
	let (mut r, mut g, mut b, mut a): (CGFloat, CGFloat, CGFloat, CGFloat) = (0.0, 0.0, 0.0, 0.0);
	// SAFETY: `tintColor` returns the view's (inherited) tint;
	// `getRed:green:blue:alpha:` writes four components through valid
	// pointers and returns whether the color converts to RGB.
	let converted: bool = unsafe {
		let tint: Option<Retained<AnyObject>> = msg_send![view, tintColor];
		let Some(tint) = tint else {
			return None;
		};
		msg_send![&*tint, getRed: &mut r, green: &mut g, blue: &mut b, alpha: &mut a]
	};
	converted.then(|| {
		let clamp = |v: CGFloat| v.clamp(0.0, 1.0) as f32;
		stencil_color::Rgba::new(clamp(r), clamp(g), clamp(b), clamp(a))
	})
}

/// The screen the window is on: its bounds, the root view's safe area as
/// the work area, and its scale.
pub fn displays(controller: &StencilViewController) -> Vec<Display> {
	let root = controller.root();
	let screen = uikit::screen(&root);
	// SAFETY: `bounds` returns a `CGRect`, `scale` a `CGFloat`,
	// `safeAreaInsets` the root view's `UIEdgeInsets`.
	let (bounds, scale, insets): (CGRect, CGFloat, uikit::UIEdgeInsets) = unsafe {
		(msg_send![&*screen, bounds], msg_send![&*screen, scale], msg_send![&*root, safeAreaInsets])
	};
	let frame = DRect { x: 0.0, y: 0.0, w: bounds.size.width, h: bounds.size.height };
	let work_area = DRect {
		x: insets.left,
		y: insets.top,
		w: (frame.w - insets.left - insets.right).max(0.0),
		h: (frame.h - insets.top - insets.bottom).max(0.0),
	};
	vec![Display { frame: frame.as_rect(), work_area: work_area.as_rect(), scale, primary: true }]
}

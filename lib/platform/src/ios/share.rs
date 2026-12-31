//! The share sheet (`UIActivityViewController`).

use block2::RcBlock;
use objc2::{
	msg_send,
	rc::{Allocated, Retained, Weak},
	runtime::{AnyClass, AnyObject, Bool},
};
use objc2_foundation::{NSArray, NSString, NSURL};

use super::{app::StencilViewController, menu, share_end, text::ns, view::StencilView};
use crate::{DRect, HostError, ShareData};

/// Shows the share sheet for `data` from `controller`, pointing at `anchor`
/// in `view` (iPad popovers); [`Event::ShareFinished`](crate::Event::ShareFinished)
/// follows once an activity completes or the sheet is dismissed, but not when
/// a canceled or failed activity closes it ([`share_end`]).
pub fn share(
	view: &StencilView,
	controller: &StencilViewController,
	data: &ShareData,
	anchor: DRect,
) -> Result<(), HostError> {
	if data.is_empty() {
		return Err(HostError::Failed(stencil_i18n::tr!("share.empty").into_owned()));
	}
	let mut items: Vec<Retained<AnyObject>> = Vec::new();
	if let Some(text) = &data.text {
		items.push(Retained::into_super(Retained::into_super(ns(text))));
	}
	for url in &data.urls {
		if let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) {
			items.push(Retained::into_super(Retained::into_super(url)));
		}
	}
	for file in &data.files {
		if let Some(url) = NSURL::from_file_path(file) {
			items.push(Retained::into_super(Retained::into_super(url)));
		}
	}
	tracing::debug!(items = items.len(), "share sheet shown");
	let items = NSArray::from_retained_slice(&items);
	let class = AnyClass::get(c"UIActivityViewController").expect("UIKit defines sharing");
	let target = Weak::from(view);
	let done = RcBlock::new(
		move |activity: *mut NSString,
		      completed: Bool,
		      _items: *mut AnyObject,
		      _error: *mut AnyObject| {
			// SAFETY: UIKit passes the chosen activity type or null.
			let activity = unsafe { activity.as_ref() }.map(NSString::to_string);
			let completed = completed.as_bool();
			tracing::debug!(completed, picked = activity.is_some(), "share sheet answered");
			if let Some(event) = share_end::event(activity, completed)
				&& let Some(view) = target.load()
			{
				view.dispatch(event);
			}
		},
	);
	// SAFETY: `initWithActivityItems:applicationActivities:` takes the items
	// and no custom activities; the completion handler's block takes the
	// activity type, the completion flag, returned items and an error.
	unsafe {
		let sheet: Allocated<AnyObject> = msg_send![class, alloc];
		let sheet: Retained<AnyObject> = msg_send![
			sheet,
			initWithActivityItems: &*items,
			applicationActivities: std::ptr::null::<AnyObject>()
		];
		let _: () = msg_send![&*sheet, setCompletionWithItemsHandler: &*done];
		menu::anchor(&sheet, view, anchor);
		let _: () = msg_send![
			controller,
			presentViewController: &*sheet,
			animated: true,
			completion: std::ptr::null::<AnyObject>()
		];
	}
	Ok(())
}

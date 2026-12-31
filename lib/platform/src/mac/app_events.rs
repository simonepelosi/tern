//! App-level events: files and URLs the system asks the app to open
//! (`application:openURLs:`), folders Finder's "Open in <app>" service sends
//! ([`Services`]) and launches forwarded by
//! [`single_instance`](crate::single_instance). Each goes to the key window,
//! else the first open window; events arriving before the first window
//! opens wait for it.

use std::{
	cell::{OnceCell, RefCell},
	mem::ManuallyDrop,
	ptr::NonNull,
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject};
use objc2_app_kit::{NSApplication, NSEvent, NSEventMask, NSEventModifierFlags, NSPasteboard};
use objc2_foundation::{
	MainThreadMarker, NSArray, NSDictionary, NSObject, NSObjectProtocol, NSString, NSURL,
	NSUserDefaults, ns_string,
};

use super::{Post as _, drag, view::StencilView, window};
use crate::{Event, instance};

thread_local! {
	/// Events that arrived while no window was open.
	static PENDING: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };

	/// The services provider, installed once. Never dropped: AppKit holds
	/// it without retaining it until the process exits.
	static SERVICES: ManuallyDrop<OnceCell<Retained<Services>>> =
		const { ManuallyDrop::new(OnceCell::new()) };
}

/// Prepares app-level events before the event loop starts: keeps AppKit
/// from turning command-line arguments into open requests (the app reads
/// its own arguments; `NSTreatUnknownArgumentsAsOpen` must be the string
/// `NO`), has forwarded launches delivered on the main queue, sends views
/// the key releases AppKit keeps ([`deliver_command_key_ups`]), and serves
/// the `NSServices` the bundle declares ([`Services`]).
pub fn install(mtm: MainThreadMarker) {
	let no: &AnyObject = ns_string!("NO");
	let defaults = NSDictionary::from_slices(&[ns_string!("NSTreatUnknownArgumentsAsOpen")], &[no]);
	// SAFETY: string keys to property-list values, as `registerDefaults:`
	// expects.
	unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&defaults) };
	instance::set_waker(|| DispatchQueue::main().post(forward_launches));
	deliver_command_key_ups(mtm);
	SERVICES.with(|services| {
		let services = services.get_or_init(|| Services::new(mtm));
		let provider: &AnyObject = services;
		// SAFETY: the provider implements the messages the bundle's
		// `NSServices` name, and lives until the process exits.
		unsafe { NSApplication::sharedApplication(mtm).setServicesProvider(Some(provider)) };
	});
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `Services` does not implement `Drop`.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	struct Services;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for Services {}

	// SAFETY: every method takes the pasteboard, the user data and the error
	// out-parameter, as AppKit sends an `NSServices` message.
	impl Services {
		/// Finder's "Open in <app>" on selected folders (the `NSMessage`
		/// `crate::plist` declares for [`Associations::folders`](crate::Associations::folders)):
		/// their paths as one [`Event::OpenFiles`].
		#[unsafe(method(openFolders:userData:error:))]
		fn open_folders(
			&self,
			pasteboard: &NSPasteboard,
			_data: Option<&NSString>,
			_error: *mut *mut NSString,
		) {
			let folders = drag::read(pasteboard).files;
			tracing::debug!(folders = folders.len(), "folder service request");
			if !folders.is_empty() {
				deliver(self.mtm(), Event::OpenFiles(folders));
			}
		}
	}
);

impl Services {
	/// Creates the provider.
	fn new(mtm: MainThreadMarker) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(());
		// SAFETY: `init` is NSObject's designated initializer.
		unsafe { msg_send![super(this), init] }
	}
}

/// Delivers the launches forwarded by later instances.
fn forward_launches() {
	let Some(mtm) = MainThreadMarker::new() else {
		return;
	};
	tracing::debug!("forwarded launch delivered");
	for launch in instance::take()
		.into_iter()
		.filter_map(instance::Pending::accept)
	{
		deliver(mtm, Event::SecondInstance { args: launch.args, cwd: launch.cwd });
	}
}

/// Sends a [`StencilView`] with the keyboard the keys that come up while ⌘
/// is held, whether pressed before it or as its chord. `NSApplication` drops
/// those `keyUp:`s instead of sending them to the window, so the app would
/// take the key for held from then on.
fn deliver_command_key_ups(mtm: MainThreadMarker) {
	let deliver = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
		// SAFETY: AppKit passes a valid event for the call.
		let up = unsafe { event.as_ref() };
		if up.modifierFlags().contains(NSEventModifierFlags::Command)
			&& let Some(window) = up.window(mtm)
			// Not web views: WPE's ends a ⌘ chord's keys itself.
			&& window
				.firstResponder()
				.is_some_and(|view| view.downcast::<StencilView>().is_ok())
		{
			window.sendEvent(up);
		}
		// Passed on for `NSApplication` to drop.
		event.as_ptr()
	});
	// SAFETY: the block returns the valid event it was given.
	let monitor = unsafe {
		NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyUp, &deliver)
	};
	if monitor.is_none() {
		tracing::warn!("keys released with ⌘ held will seem to stay down");
	}
	// Never removed: AppKit keeps it until the process exits.
}

/// `application:openURLs:`: the file URLs as one [`Event::OpenFiles`], then
/// each other URL as an [`Event::OpenUrl`].
pub fn open_urls(mtm: MainThreadMarker, urls: &NSArray<NSURL>) {
	let mut files = Vec::new();
	let mut others = Vec::new();
	for url in urls {
		if url.isFileURL() {
			files.extend(url.filePathURL().and_then(|url| url.to_file_path()));
		} else if let Some(text) = url.absoluteString() {
			others.push(text.to_string());
		}
	}
	tracing::debug!(files = files.len(), urls = others.len(), "open request");
	if !files.is_empty() {
		deliver(mtm, Event::OpenFiles(files));
	}
	for url in others {
		deliver(mtm, Event::OpenUrl(url));
	}
}

/// Delivers `event` to the key (or first) window, or keeps it until a
/// window opens.
fn deliver(mtm: MainThreadMarker, event: Event) {
	match window::front_view(mtm) {
		Some(view) => {
			view.dispatch(event);
		},
		None => PENDING.with(|pending| pending.borrow_mut().push(event)),
	}
}

/// Delivers the events that arrived before a window was open (called once
/// the first window opened).
pub fn flush(mtm: MainThreadMarker) {
	let pending = PENDING.with(|pending| pending.take());
	for event in pending {
		deliver(mtm, event);
	}
}

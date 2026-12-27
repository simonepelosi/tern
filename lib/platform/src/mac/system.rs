//! System state: power and session changes, the accent color and the
//! displays (observed app-wide, delivered to every window), idle time, the
//! cursor position, and sleep prevention through `IOKit` power assertions
//! (one per window, released when it closes). App activation reaches
//! secure keyboard entry.

use std::{
	cell::{Cell, OnceCell, RefCell},
	ffi::c_void,
	mem::ManuallyDrop,
	ptr,
	time::Duration,
};

use dispatch2::{
	_dispatch_source_type_memorypressure, DispatchObject, DispatchQueue, DispatchRetained,
	DispatchSource, dispatch_source_memorypressure_flags_t,
};
use objc2::{MainThreadOnly, define_class, msg_send, rc::Retained, runtime::AnyObject, sel};
use objc2_app_kit::{
	NSApplication, NSApplicationDidBecomeActiveNotification,
	NSApplicationDidChangeScreenParametersNotification, NSApplicationDidResignActiveNotification,
	NSColor, NSColorSpace, NSEvent, NSScreen, NSSystemColorsDidChangeNotification, NSWorkspace,
	NSWorkspaceDidWakeNotification, NSWorkspaceScreensDidWakeNotification,
	NSWorkspaceWillSleepNotification,
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString};
use objc2_core_graphics::{CGEventSource, CGEventSourceStateID, CGEventType};
use objc2_foundation::{
	MainThreadMarker, NSDistributedNotificationCenter, NSNotification, NSNotificationCenter,
	NSNotificationSuspensionBehavior, NSObject, NSObjectProtocol, NSProcessInfo, NSRect, NSSize,
	NSString, ns_string,
};
use objc2_io_kit::{
	IOObjectRelease, IORegistryEntryCreateCFProperty, IOServiceGetMatchingService,
	IOServiceMatching, kIOMainPortDefault,
};
use stencil_color::Rgba;

use super::{secure_input, view::StencilView, window};
use crate::{DVec2, Display, Event, KeepAwake, PowerEvent, dispatch::contain};

/// `IOPMAssertionID`.
type AssertionId = u32;

/// `kIOPMAssertionLevelOn`.
const ASSERTION_LEVEL_ON: u32 = 255;
/// `kIOReturnSuccess`.
const IO_RETURN_SUCCESS: i32 = 0;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
	/// Creates a power assertion of `kind` (a `CFString` assertion type)
	/// named `name` (a `CFString` shown by `pmset -g assertions`).
	fn IOPMAssertionCreateWithName(
		kind: *const c_void,
		level: u32,
		name: *const c_void,
		id: *mut AssertionId,
	) -> i32;
	/// Releases a power assertion.
	fn IOPMAssertionRelease(id: AssertionId) -> i32;
}

/// A window's power assertion.
struct Assertion {
	/// Address of the view of the window that asked.
	owner: usize,
	/// What it keeps awake.
	keep:  KeepAwake,
	/// `IOKit`'s id.
	id:    AssertionId,
}

thread_local! {
	/// The notification observer, installed once. Never dropped: it
	/// observes until the process exits.
	static OBSERVER: ManuallyDrop<OnceCell<Retained<SystemObserver>>> =
		const { ManuallyDrop::new(OnceCell::new()) };

	/// The memory pressure source, installed with the observer and never
	/// dropped either.
	static MEMORY: ManuallyDrop<OnceCell<DispatchRetained<DispatchSource>>> =
		const { ManuallyDrop::new(OnceCell::new()) };

	/// Power assertions held for windows.
	static AWAKE: RefCell<Vec<Assertion>> = const { RefCell::new(Vec::new()) };

	/// The accent color last delivered (or read at startup).
	static ACCENT: Cell<Option<Rgba>> = const { Cell::new(None) };
}

define_class!(
	// SAFETY:
	// - NSObject has no subclassing requirements.
	// - `SystemObserver` does not implement `Drop`.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	struct SystemObserver;

	// SAFETY: `NSObjectProtocol` has no safety requirements.
	unsafe impl NSObjectProtocol for SystemObserver {}

	// SAFETY: every method takes the posted `NSNotification`, as registered
	// in `install`.
	impl SystemObserver {
		#[unsafe(method(stencilWillSleep:))]
		fn will_sleep(&self, _notification: &NSNotification) {
			tracing::debug!("system will sleep");
			self.broadcast(&Event::Power(PowerEvent::Suspend));
		}

		#[unsafe(method(stencilDidWake:))]
		fn did_wake(&self, _notification: &NSNotification) {
			tracing::debug!("system did wake");
			self.broadcast(&Event::Power(PowerEvent::Resume));
		}

		#[unsafe(method(stencilScreensDidWake:))]
		fn screens_did_wake(&self, _notification: &NSNotification) {
			tracing::debug!("displays did wake");
			self.broadcast(&Event::Power(PowerEvent::DisplayWake));
		}

		#[unsafe(method(stencilScreenLocked:))]
		fn screen_locked(&self, _notification: &NSNotification) {
			tracing::debug!("screen locked");
			self.broadcast(&Event::Power(PowerEvent::Lock));
		}

		#[unsafe(method(stencilScreenUnlocked:))]
		fn screen_unlocked(&self, _notification: &NSNotification) {
			tracing::debug!("screen unlocked");
			self.broadcast(&Event::Power(PowerEvent::Unlock));
		}

		#[unsafe(method(stencilSystemColorsChanged:))]
		fn system_colors_changed(&self, _notification: &NSNotification) {
			let Some(color) = accent_color() else { return };
			if ACCENT.replace(Some(color)) != Some(color) {
				tracing::debug!("accent color changed");
				self.broadcast(&Event::AccentColor(color));
			}
		}

		#[unsafe(method(stencilScreensChanged:))]
		fn screens_changed(&self, _notification: &NSNotification) {
			tracing::debug!("display changed");
			self.broadcast(&Event::DisplaysChanged);
		}

		#[unsafe(method(stencilDidBecomeActive:))]
		fn did_become_active(&self, _notification: &NSNotification) {
			secure_input::app_active(true);
		}

		#[unsafe(method(stencilDidResignActive:))]
		fn did_resign_active(&self, _notification: &NSNotification) {
			secure_input::app_active(false);
		}
	}
);

impl SystemObserver {
	/// Creates the observer.
	fn new(mtm: MainThreadMarker) -> Retained<Self> {
		let this = Self::alloc(mtm).set_ivars(());
		// SAFETY: `init` is NSObject's designated initializer.
		unsafe { msg_send![super(this), init] }
	}

	/// Delivers `event` to every open window, refreshing the shared web
	/// clock once rather than once per window.
	fn broadcast(&self, event: &Event) {
		#[cfg(feature = "webview")]
		if rebuilds_display_clock(event) {
			super::wpe::rebuild_display_link(self.mtm());
		}
		for view in window::open_views() {
			view.dispatch(event.clone());
		}
	}
}

/// Starts observing sleep and wake (`NSWorkspace`), screen lock and unlock
/// (the `com.apple.screenIsLocked`/`screenIsUnlocked` distributed
/// notifications, delivered even while the app is inactive), system color
/// changes, screen configuration changes, app activation and memory
/// pressure. Idempotent.
pub fn install(mtm: MainThreadMarker) {
	MEMORY.with(|cell| {
		cell.get_or_init(memory_pressure);
	});
	OBSERVER.with(|cell| {
		cell.get_or_init(|| {
			ACCENT.set(accent_color());
			let observer = SystemObserver::new(mtm);
			let target: &AnyObject = &observer;
			let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
			let local = NSNotificationCenter::defaultCenter();
			let distributed = NSDistributedNotificationCenter::defaultCenter();
			// SAFETY: the observer implements each selector taking an
			// `NSNotification` and is never deallocated (kept in `OBSERVER`);
			// the names are immutable AppKit constants or static strings.
			unsafe {
				workspace.addObserver_selector_name_object(
					target,
					sel!(stencilWillSleep:),
					Some(NSWorkspaceWillSleepNotification),
					None,
				);
				workspace.addObserver_selector_name_object(
					target,
					sel!(stencilDidWake:),
					Some(NSWorkspaceDidWakeNotification),
					None,
				);
				workspace.addObserver_selector_name_object(
					target,
					sel!(stencilScreensDidWake:),
					Some(NSWorkspaceScreensDidWakeNotification),
					None,
				);
				distributed.addObserver_selector_name_object_suspensionBehavior(
					target,
					sel!(stencilScreenLocked:),
					Some(ns_string!("com.apple.screenIsLocked")),
					None,
					NSNotificationSuspensionBehavior::DeliverImmediately,
				);
				distributed.addObserver_selector_name_object_suspensionBehavior(
					target,
					sel!(stencilScreenUnlocked:),
					Some(ns_string!("com.apple.screenIsUnlocked")),
					None,
					NSNotificationSuspensionBehavior::DeliverImmediately,
				);
				local.addObserver_selector_name_object(
					target,
					sel!(stencilSystemColorsChanged:),
					Some(NSSystemColorsDidChangeNotification),
					None,
				);
				local.addObserver_selector_name_object(
					target,
					sel!(stencilScreensChanged:),
					Some(NSApplicationDidChangeScreenParametersNotification),
					None,
				);
				local.addObserver_selector_name_object(
					target,
					sel!(stencilDidBecomeActive:),
					Some(NSApplicationDidBecomeActiveNotification),
					None,
				);
				local.addObserver_selector_name_object(
					target,
					sel!(stencilDidResignActive:),
					Some(NSApplicationDidResignActiveNotification),
					None,
				);
			}
			// Activation before the observers existed sends no notification.
			secure_input::app_active(NSApplication::sharedApplication(mtm).isActive());
			observer
		});
	});
}

/// Wake, unlock and display changes can leave display links bound to a
/// discarded display object, even if its display ID is unchanged.
pub(super) fn rebuilds_display_clock(event: &Event) -> bool {
	matches!(
		event,
		Event::Power(PowerEvent::Resume | PowerEvent::DisplayWake | PowerEvent::Unlock)
			| Event::DisplaysChanged
	)
}

/// A started dispatch source that reports the system running short of
/// memory (warning and critical, not the return to normal) on the main
/// queue.
fn memory_pressure() -> DispatchRetained<DispatchSource> {
	extern "C" fn short(_context: *mut c_void) {
		contain(|| {
			tracing::debug!("system is short of memory");
			for view in window::open_views() {
				view.dispatch(Event::MemoryPressure);
			}
		});
	}
	let levels = dispatch_source_memorypressure_flags_t::DISPATCH_MEMORYPRESSURE_WARN.0
		| dispatch_source_memorypressure_flags_t::DISPATCH_MEMORYPRESSURE_CRITICAL.0;
	// SAFETY: the type is a constant libdispatch exports; it takes no handle
	// (0) and these flags as its mask.
	let source = unsafe {
		DispatchSource::new(
			(&raw const _dispatch_source_type_memorypressure).cast_mut(),
			0,
			levels as usize,
			Some(DispatchQueue::main()),
		)
	};
	source.set_event_handler_f(short);
	source.activate();
	source
}

/// Seconds since the last keyboard, mouse or trackpad input in the login
/// session.
pub fn idle_seconds() -> f64 {
	// `kCGAnyInputEventType` is `~0`.
	CGEventSource::seconds_since_last_event_type(
		CGEventSourceStateID::CombinedSessionState,
		CGEventType(!0),
	)
}

/// The longest gap between the clicks of a double click (System Settings ›
/// Mouse › Double-click speed).
pub fn double_click_time() -> Duration {
	Duration::from_secs_f64(NSEvent::doubleClickInterval())
}

/// How long ago the last keyboard, mouse or trackpad input reached the HID
/// system: its `HIDIdleTime` in the `IORegistry`.
///
/// Unlike [`idle_seconds`] it never contacts the window server. A process
/// without windows running the app's executable (Tern's session daemon)
/// that does checks in with Launch Services as the app: macOS then sends
/// the app's launches to it and lists it as not responding, as it never
/// handles window server events. `None` when the registry has no HID
/// system or the property does not read.
pub fn hid_idle() -> Option<Duration> {
	// SAFETY: the class name is NUL-terminated.
	let matching = unsafe { IOServiceMatching(c"IOHIDSystem".as_ptr()) }?;
	// SAFETY: a mutable dictionary is a dictionary.
	let matching: CFRetained<CFDictionary> = unsafe { CFRetained::cast_unchecked(matching) };
	// SAFETY: the call consumes `matching`; the service it returns is
	// released below.
	let service = unsafe { IOServiceGetMatchingService(kIOMainPortDefault, Some(matching)) };
	if service == 0 {
		return None;
	}
	let key = CFString::from_static_str("HIDIdleTime");
	// SAFETY: `service` is a registry entry; `key` and the default allocator
	// are valid.
	let value = unsafe { IORegistryEntryCreateCFProperty(service, Some(&key), None, 0) };
	IOObjectRelease(service);
	let nanos = value?.downcast::<CFNumber>().ok()?.as_i64()?;
	u64::try_from(nanos).ok().map(Duration::from_nanos)
}

/// `NSColor.controlAccentColor` in sRGB.
#[expect(clippy::cast_possible_truncation, reason = "f32 is the color's storage precision")]
pub fn accent_color() -> Option<Rgba> {
	let color =
		NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
	Some(Rgba(
		[color.redComponent(), color.greenComponent(), color.blueComponent(), color.alphaComponent()]
			.map(|c| c as f32),
	))
}

/// Every screen in `NSScreen.screens` order; the first holds the menu bar
/// and is the primary one.
pub fn displays(mtm: MainThreadMarker) -> Vec<Display> {
	NSScreen::screens(mtm)
		.iter()
		.enumerate()
		.map(|(index, screen)| Display {
			frame:     window::rect_from_screen(mtm, screen.frame()).as_rect(),
			work_area: window::rect_from_screen(mtm, screen.visibleFrame()).as_rect(),
			scale:     screen.backingScaleFactor(),
			primary:   index == 0,
		})
		.collect()
}

/// The mouse location in screen points, top-left origin of the primary
/// screen.
pub fn cursor_position(mtm: MainThreadMarker) -> DVec2 {
	let at = window::rect_from_screen(mtm, NSRect::new(NSEvent::mouseLocation(), NSSize::ZERO));
	at.origin()
}

/// Holds (`Some`) or releases (`None`) `owner`'s power assertion, replacing
/// one of another kind.
pub fn prevent_sleep(owner: &StencilView, keep: Option<KeepAwake>) {
	let owner = ptr::from_ref(owner).addr();
	AWAKE.with(|awake| {
		let mut awake = awake.borrow_mut();
		if let Some(index) = awake.iter().position(|held| held.owner == owner) {
			if Some(awake[index].keep) == keep {
				return;
			}
			release(awake.swap_remove(index).id);
		}
		if let Some(keep) = keep
			&& let Some(id) = create(keep)
		{
			awake.push(Assertion { owner, keep, id });
		}
	});
}

/// Releases `owner`'s power assertion (its window is closing).
pub fn window_closed(owner: &StencilView) {
	prevent_sleep(owner, None);
}

/// Creates a `PreventUserIdleSystemSleep` or `PreventUserIdleDisplaySleep`
/// assertion named after the process; `None` if `IOKit` refused.
fn create(keep: KeepAwake) -> Option<AssertionId> {
	let kind = NSString::from_str(match keep {
		KeepAwake::System => "PreventUserIdleSystemSleep",
		KeepAwake::Display => "PreventUserIdleDisplaySleep",
	});
	let name = NSProcessInfo::processInfo().processName();
	let mut id = 0;
	// SAFETY: `NSString` is toll-free bridged to `CFString`; both strings
	// outlive the call and `id` is a valid out-pointer.
	let status = unsafe {
		IOPMAssertionCreateWithName(
			ptr::from_ref::<NSString>(&kind).cast(),
			ASSERTION_LEVEL_ON,
			ptr::from_ref::<NSString>(&name).cast(),
			&mut id,
		)
	};
	if status != IO_RETURN_SUCCESS {
		tracing::warn!(status, "cannot create the power assertion");
		return None;
	}
	Some(id)
}

/// Releases a power assertion.
fn release(id: AssertionId) {
	// SAFETY: `id` came from `IOPMAssertionCreateWithName` and is released
	// once (its entry just left `AWAKE`).
	unsafe { IOPMAssertionRelease(id) };
}

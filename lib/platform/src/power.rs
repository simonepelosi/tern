//! Whether the machine saves power: it runs on battery, or the user turned
//! on a power-saving mode (macOS and iOS Low Power Mode, Windows battery
//! saver, a `low-power` firmware platform profile on Linux). macOS asks
//! `IOKit` which power source provides (`IOPSGetProvidingPowerSourceType`)
//! and `NSProcessInfo` for Low Power Mode; iOS asks `NSProcessInfo` and,
//! on the main thread, `UIDevice` whether it is unplugged; Windows
//! `GetSystemPowerStatus`; Linux reads `/sys/class/power_supply`; Android
//! asks `PowerManager.isPowerSaveMode()` and `BatteryManager`
//! (`EXTRA_PLUGGED` via `StencilActivity.isSavingPower`) on the background
//! refresh worker. The web reports never saving.
//!
//! The window runtime asks on every frame of an animating window (to pace
//! endless repaint-only animations), so the answer is kept process-wide for
//! [`TTL`] and refreshed in the background after that (except iOS, whose
//! `UIDevice` query must run on the main thread): `IOPSCopyPowerSourcesInfo`
//! on macOS talks to `powerd` over Mach IPC and can block for seconds after
//! wake or while `powerd` is busy, so the UI thread never waits for it.

#[cfg(any(native, test))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(native)]
use std::{sync::LazyLock, time::Instant};

/// How long (ms) an answer stands before the system is asked again.
#[cfg(any(native, test))]
const TTL: u64 = 2_000;

/// Cached power-saving state with non-blocking refresh state transitions.
#[cfg(any(native, test))]
struct Cache {
	/// The app time (ms) the last answer expires at, shifted left one bit,
	/// with whether the machine saved power in the low bit. Zero until the
	/// first answer arrives.
	answer:     AtomicU64,
	/// A background refresh is in flight.
	refreshing: AtomicBool,
}

#[cfg(any(native, test))]
impl Cache {
	const fn new() -> Self {
		Self { answer: AtomicU64::new(0), refreshing: AtomicBool::new(false) }
	}

	/// The last known value (`false` before the first refresh finishes) and
	/// whether the caller claimed a refresh because the cached value expired
	/// at `now`.
	fn read_or_claim(&self, now: u64) -> (bool, bool) {
		let answer = self.answer.load(Ordering::Relaxed);
		let saving = answer & 1 == 1;
		if now < answer >> 1 {
			return (saving, false);
		}
		let claimed = !self.refreshing.swap(true, Ordering::AcqRel);
		(saving, claimed)
	}

	/// Stores a fresh `saving` reading valid for `TTL` ms past `now` and
	/// releases the in-flight refresh claim.
	fn finish(&self, now: u64, saving: bool) {
		let prev = self
			.answer
			.swap(((now + TTL) << 1) | u64::from(saving), Ordering::Relaxed);
		self.refreshing.store(false, Ordering::Release);
		if prev == 0 || (prev & 1 == 1) != saving {
			tracing::debug!(saving, "power saving");
		}
	}

	/// Releases an in-flight refresh claim when a worker could not be started.
	#[cfg(all(native, not(target_os = "ios")))]
	fn abort(&self) {
		self.refreshing.store(false, Ordering::Release);
	}
}

/// The process-wide cached power state.
#[cfg(native)]
static CACHE: Cache = Cache::new();

/// The first ask: [`CACHE`]'s clock starts there.
#[cfg(native)]
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

#[cfg(native)]
fn now_ms() -> u64 {
	u64::try_from(EPOCH.elapsed().as_millis()).unwrap_or(u64::MAX >> 2)
}

/// Whether the machine saves power: it runs on battery, or in a
/// power-saving mode (Low Power Mode, battery saver).
///
/// The window runtime calls it every frame to halve the rates endless
/// animations sample at (`stencil_ui::anim::Pace::Saving`). On desktop
/// platforms the call never blocks the caller: once [`TTL`] passes, a
/// single background refresh runs on the blocking pool (`Qos::Utility`) and
/// the last known answer is returned until it finishes.
#[cfg_attr(wasm, expect(clippy::missing_const_for_fn, reason = "native asks the system"))]
pub fn saving_power() -> bool {
	#[cfg(wasm)]
	{
		false
	}
	#[cfg(target_os = "ios")]
	{
		let now = now_ms();
		let (saving, claimed) = CACHE.read_or_claim(now);
		if !claimed {
			return saving;
		}
		let saving = imp::saving_power();
		CACHE.finish(now_ms(), saving);
		saving
	}
	#[cfg(all(native, not(target_os = "ios")))]
	{
		let (saving, claimed) = CACHE.read_or_claim(now_ms());
		if claimed
			&& let Err(error) = stencil_thread::blocking::run(stencil_thread::Qos::Utility, || {
				let saving = imp::saving_power();
				CACHE.finish(now_ms(), saving);
			}) {
			CACHE.abort();
			tracing::debug!(%error, "could not refresh power saving state");
		}
		saving
	}
}

/// One entry of `/sys/class/power_supply`, as read.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Default)]
struct Supply<'a> {
	/// `type`: `Mains`, `USB`, `Battery`, `UPS`, `Wireless`.
	kind:   &'a str,
	/// `online` is `1` (adapters).
	online: bool,
	/// `status` (batteries): `Charging`, `Discharging`, `Full`, `Not
	/// charging`, `Unknown`.
	status: &'a str,
	/// `scope` is `Device`: a peripheral's battery (a mouse's), not the
	/// machine's.
	device: bool,
}

/// Whether the machine runs on battery by its power supplies: none of its
/// adapters (`Mains`, `USB`, `Wireless`) is online and one of its own
/// batteries discharges.
#[cfg(any(target_os = "linux", test))]
fn on_battery<'a>(supplies: impl IntoIterator<Item = Supply<'a>>) -> bool {
	let mut discharging = false;
	for supply in supplies {
		match supply.kind {
			"Mains" | "USB" | "Wireless" if supply.online => return false,
			"Battery" if !supply.device => discharging |= supply.status == "Discharging",
			_ => {},
		}
	}
	discharging
}

#[cfg(target_os = "macos")]
mod imp {
	use std::ffi::c_void;

	use objc2_foundation::{NSProcessInfo, NSString, ns_string};

	#[link(name = "IOKit", kind = "framework")]
	unsafe extern "C" {
		/// A snapshot of the power sources (a `CFTypeRef` the caller
		/// releases), or null.
		fn IOPSCopyPowerSourcesInfo() -> *const c_void;
		/// The type of the source providing power in `snapshot` (a
		/// `CFString` the snapshot owns: `AC Power`, `Battery Power`, `UPS
		/// Power`), or null.
		fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> *const c_void;
	}

	#[link(name = "CoreFoundation", kind = "framework")]
	unsafe extern "C" {
		fn CFRelease(object: *const c_void);
	}

	/// Whether the battery provides power.
	fn on_battery() -> bool {
		// SAFETY: plain IOKit calls; the providing type (a CFString,
		// toll-free bridged to NSString) belongs to the snapshot and is read
		// before the snapshot is released.
		unsafe {
			let snapshot = IOPSCopyPowerSourcesInfo();
			if snapshot.is_null() {
				return false;
			}
			let battery = IOPSGetProvidingPowerSourceType(snapshot)
				.cast::<NSString>()
				.as_ref()
				.is_some_and(|kind| kind.isEqualToString(ns_string!("Battery Power")));
			CFRelease(snapshot);
			battery
		}
	}

	pub(super) fn saving_power() -> bool {
		objc2::rc::autoreleasepool(|_| {
			NSProcessInfo::processInfo().isLowPowerModeEnabled() || on_battery()
		})
	}
}

#[cfg(target_os = "ios")]
mod imp {
	use objc2::{MainThreadMarker, msg_send, rc::Retained, runtime::AnyObject};
	use objc2_foundation::NSProcessInfo;

	/// `UIDeviceBatteryStateUnplugged`.
	const UNPLUGGED: isize = 1;

	/// Whether the device runs on battery (UIKit answers on the main thread
	/// only; elsewhere: no).
	fn on_battery() -> bool {
		if MainThreadMarker::new().is_none() {
			return false;
		}
		// SAFETY: on the main thread; `currentDevice` returns the
		// singleton, `setBatteryMonitoringEnabled:` takes a BOOL (the state
		// reads unknown without it) and `batteryState` returns an
		// `NSInteger`.
		unsafe {
			let class = objc2::class!(UIDevice);
			let device: Retained<AnyObject> = msg_send![class, currentDevice];
			let _: () = msg_send![&*device, setBatteryMonitoringEnabled: true];
			let state: isize = msg_send![&*device, batteryState];
			state == UNPLUGGED
		}
	}

	pub(super) fn saving_power() -> bool {
		NSProcessInfo::processInfo().isLowPowerModeEnabled() || on_battery()
	}
}

#[cfg(windows)]
mod imp {
	use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

	pub(super) fn saving_power() -> bool {
		// SAFETY: SYSTEM_POWER_STATUS is plain old data; all zeros is a valid
		// value.
		let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
		// SAFETY: `status` is a valid, writable SYSTEM_POWER_STATUS.
		if unsafe { GetSystemPowerStatus(&raw mut status) } == 0 {
			return false;
		}
		// Offline AC (255: unknown), or battery saver on.
		status.ACLineStatus == 0 || status.SystemStatusFlag == 1
	}
}

#[cfg(target_os = "linux")]
mod imp {
	use std::{fs, path::Path};

	use super::Supply;

	/// The trimmed text of `dir/name`, empty when unreadable.
	fn attr(dir: &Path, name: &str) -> String {
		fs::read_to_string(dir.join(name)).map_or_else(|_| String::new(), |s| s.trim().to_owned())
	}

	/// Whether the power supplies say the machine runs on battery.
	///
	/// Reads only what [`super::on_battery`] weighs: `online` of adapters and
	/// `status` of the machine's own batteries. A peripheral's battery
	/// (`scope=Device`, e.g. a Bluetooth trackpad) is never read further: its
	/// `status` asks the device over HID and can block for a second.
	fn on_battery() -> bool {
		let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
			return false;
		};
		let read: Vec<[String; 4]> = entries
			.filter_map(Result::ok)
			.map(|entry| {
				let dir = entry.path();
				let kind = attr(&dir, "type");
				let scope = attr(&dir, "scope");
				let (online, status) = match kind.as_str() {
					"Mains" | "USB" | "Wireless" => (attr(&dir, "online"), String::new()),
					"Battery" if scope != "Device" => (String::new(), attr(&dir, "status")),
					_ => (String::new(), String::new()),
				};
				[kind, online, status, scope]
			})
			.collect();
		super::on_battery(read.iter().map(|[kind, online, status, scope]| Supply {
			kind,
			online: online == "1",
			status,
			device: scope == "Device",
		}))
	}

	/// Whether the firmware runs its `low-power` platform profile (what
	/// power-profiles-daemon's power saver sets where the firmware has one).
	fn low_power_profile() -> bool {
		attr(Path::new("/sys/firmware/acpi"), "platform_profile") == "low-power"
	}

	pub(super) fn saving_power() -> bool {
		low_power_profile() || on_battery()
	}
}

#[cfg(target_os = "android")]
mod imp {
	use jni::{JavaVM, jni_sig, jni_str, objects::JObject};

	/// Whether Android is in Battery Saver (`PowerManager.isPowerSaveMode`) or
	/// running unplugged on battery (`BatteryManager.EXTRA_PLUGGED == 0`).
	/// Runs on the background blocking pool (`Qos::Utility`), never blocking
	/// the main render loop.
	pub(super) fn saving_power() -> bool {
		let Some(app) = crate::android::activity() else {
			return false;
		};
		// SAFETY: the activity owns the VM for the process's lifetime.
		let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
		vm.attach_current_thread(|env| -> jni::errors::Result<bool> {
			// SAFETY: borrow the glue's global activity reference without deleting
			// it.
			let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
			env.call_method(&activity, jni_str!("isSavingPower"), jni_sig!("()Z"), &[])?
				.z()
		})
		.unwrap_or(false)
	}
}

#[cfg(test)]
mod tests {
	use super::{Cache, Supply, TTL, on_battery};

	#[test]
	fn cache_claims_one_refresh_per_expiry_and_serves_last_answer_while_in_flight() {
		let cache = Cache::new();
		// Cold cache starts non-saving and claims exactly one refresh.
		assert_eq!(cache.read_or_claim(0), (false, true));
		assert_eq!(cache.read_or_claim(10), (false, false));

		// Completing the refresh publishes the reading for TTL ms.
		cache.finish(50, true);
		assert_eq!(cache.read_or_claim(50), (true, false));
		assert_eq!(cache.read_or_claim(50 + TTL - 1), (true, false));

		// Once expired, callers still receive the last answer while one
		// refresh runs.
		assert_eq!(cache.read_or_claim(50 + TTL), (true, true));
		assert_eq!(cache.read_or_claim(50 + TTL + 500), (true, false));

		cache.finish(50 + TTL + 600, false);
		assert_eq!(cache.read_or_claim(50 + TTL + 600), (false, false));
	}

	const fn battery(status: &str) -> Supply<'_> {
		Supply { kind: "Battery", online: false, status, device: false }
	}

	const fn adapter(kind: &str, online: bool) -> Supply<'_> {
		Supply { kind, online, status: "", device: false }
	}

	#[test]
	fn battery_by_supplies() {
		// Unplugged laptop.
		assert!(on_battery([adapter("Mains", false), battery("Discharging")]));
		// Plugged in, through the barrel jack or USB-C, charged or not.
		assert!(!on_battery([adapter("Mains", true), battery("Discharging")]));
		assert!(!on_battery([battery("Not charging"), adapter("USB", true)]));
		assert!(!on_battery([adapter("Mains", false), battery("Full")]));
		// A desktop: no battery, or only a mouse's.
		assert!(!on_battery([adapter("Mains", false)]));
		assert!(!on_battery([Supply { device: true, ..battery("Discharging") }]));
	}
}

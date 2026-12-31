//! The phone or tablet this process runs on, as a diagnostic report names it.

use std::ffi::CStr;

/// The device's model: `Xiaomi 25062RN2DY` on Android (its maker and model),
/// Apple's identifier on iOS (`iPhone17,1`).
pub fn model() -> Option<String> {
	#[cfg(target_os = "android")]
	{
		let model = property(c"ro.product.model")?;
		Some(match property(c"ro.product.manufacturer") {
			Some(maker) => format!("{maker} {model}"),
			None => model,
		})
	}
	#[cfg(target_os = "ios")]
	sysctl(c"hw.machine")
}

/// The system's version: `Android 16`, `iOS 27.2`.
pub fn os_version() -> Option<String> {
	#[cfg(target_os = "android")]
	{
		property(c"ro.build.version.release").map(|version| format!("Android {version}"))
	}
	#[cfg(target_os = "ios")]
	sysctl(c"kern.osproductversion").map(|version| format!("iOS {version}"))
}

/// Physical memory in bytes.
pub fn memory() -> Option<u64> {
	// SAFETY: `sysconf` only reads a system constant.
	let (pages, size) =
		unsafe { (libc::sysconf(libc::_SC_PHYS_PAGES), libc::sysconf(libc::_SC_PAGESIZE)) };
	u64::try_from(pages)
		.ok()?
		.checked_mul(u64::try_from(size).ok()?)
}

/// System property `name`'s value, if it is set to anything.
#[cfg(target_os = "android")]
pub fn property(name: &CStr) -> Option<String> {
	let mut value = [0; libc::PROP_VALUE_MAX as usize];
	// SAFETY: `name` is NUL-terminated, and `value` holds `PROP_VALUE_MAX`
	// bytes, the most the call writes (its NUL included).
	let text = unsafe {
		libc::__system_property_get(name.as_ptr(), value.as_mut_ptr());
		CStr::from_ptr(value.as_ptr())
	};
	let text = text.to_string_lossy();
	(!text.is_empty()).then(|| text.into_owned())
}

/// The text of sysctl entry `name`.
#[cfg(target_os = "ios")]
fn sysctl(name: &CStr) -> Option<String> {
	let mut value = [0_u8; 64];
	let mut size = value.len();
	// SAFETY: `name` is NUL-terminated, and `value` has room for the `size`
	// bytes the call may write.
	let status = unsafe {
		libc::sysctlbyname(
			name.as_ptr(),
			value.as_mut_ptr().cast(),
			&raw mut size,
			std::ptr::null_mut(),
			0,
		)
	};
	if status != 0 {
		return None;
	}
	let text = CStr::from_bytes_until_nul(&value).ok()?.to_string_lossy();
	(!text.is_empty()).then(|| text.into_owned())
}

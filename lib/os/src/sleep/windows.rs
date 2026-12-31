use std::{
	io,
	os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
};

use windows_sys::Win32::{
	Foundation::INVALID_HANDLE_VALUE,
	System::{
		Power::{PowerClearRequest, PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest},
		SystemServices::POWER_REQUEST_CONTEXT_VERSION,
		Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0},
	},
};

pub(super) struct Inhibitor(OwnedHandle);

impl Drop for Inhibitor {
	fn drop(&mut self) {
		// SAFETY: the handle is still live and this guard made one system
		// request. The OS may already have cleared it on explicit sleep; either
		// way the owned handle closes after this call.
		unsafe { PowerClearRequest(self.0.as_raw_handle(), PowerRequestSystemRequired) };
	}
}

pub(super) fn inhibit(reason: &str) -> io::Result<Inhibitor> {
	let mut reason: Vec<u16> = reason.encode_utf16().chain([0]).collect();
	let context = REASON_CONTEXT {
		Version: POWER_REQUEST_CONTEXT_VERSION,
		Flags:   POWER_REQUEST_CONTEXT_SIMPLE_STRING,
		Reason:  REASON_CONTEXT_0 { SimpleReasonString: reason.as_mut_ptr() },
	};
	// SAFETY: the context selects the simple string union field, which points
	// to a live, NUL-terminated UTF-16 buffer for the duration of the call.
	let handle = unsafe { PowerCreateRequest(&context) };
	if handle == INVALID_HANDLE_VALUE {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: success returned a uniquely owned handle closed by CloseHandle.
	let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
	// SAFETY: this is a live power request handle, and the request type is
	// valid.
	if unsafe { PowerSetRequest(handle.as_raw_handle(), PowerRequestSystemRequired) } == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(Inhibitor(handle))
}

//! Shell services (Electron's `shell`): opening URLs and files with their
//! default apps (`ShellExecuteExW`), revealing files in Explorer
//! (`SHOpenFolderAndSelectItems`) and the default beep (the Recycle Bin is
//! [`stencil_os::trash`]).

use std::{
	io,
	os::windows::ffi::OsStrExt,
	path::{self, Path},
	ptr,
};

use windows::{
	Win32::{
		System::Com::{
			COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
		},
		UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems},
	},
	core::PCWSTR as WinPcwstr,
};
use windows_sys::{
	Win32::{
		Foundation::HWND,
		System::Diagnostics::Debug::MessageBeep,
		UI::{
			Shell::{
				SE_ERR_ASSOCINCOMPLETE, SE_ERR_DDEBUSY, SE_ERR_DDEFAIL, SE_ERR_DDETIMEOUT,
				SE_ERR_DLLNOTFOUND, SE_ERR_NOASSOC, SE_ERR_SHARE, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
				ShellExecuteExW,
			},
			WindowsAndMessaging::{MB_OK, SW_SHOWNORMAL},
		},
	},
	core::w,
};

use super::menu::wide;
use crate::{HostError, OpenTarget};

impl OpenTarget<'_> {
	/// Opens the target in this worker's own COM apartment. The host may
	/// already be closed, so shell dialogs must not borrow its window.
	pub fn open(self) -> Result<(), HostError> {
		// SAFETY: initializes this thread for shell extensions requiring an
		// STA; only successful calls (including S_FALSE) need balancing.
		unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
			.ok()
			.map_err(|error| HostError::Failed(error.message()))?;
		let result = match self {
			Self::Url(url) => open_url(ptr::null_mut(), url),
			Self::Path(path) => open_path(ptr::null_mut(), path),
			Self::Reveal(path) => reveal(path),
		};
		// SAFETY: balances the successful call above on this same thread.
		unsafe { CoUninitialize() };
		result
	}
}

/// Opens `url` with the app registered for its scheme. Only strings with a
/// URL scheme are opened: anything else (a path, a program name) is
/// refused rather than executed.
pub fn open_url(owner: HWND, url: &str) -> Result<(), HostError> {
	if !has_scheme(url) || url.contains('\0') {
		return Err(HostError::Failed(stencil_i18n::tr!("shell.not_url", url = url)));
	}
	execute(owner, &wide(url))
}

/// Opens `path` with its default app (a folder in Explorer; a program is
/// run).
pub fn open_path(owner: HWND, path: &Path) -> Result<(), HostError> {
	let file = wide_path(path);
	if file[..file.len() - 1].contains(&0) {
		return Err(HostError::Failed(stencil_i18n::tr!(
			"shell.invalid_path",
			path = path.to_string_lossy()
		)));
	}
	execute(owner, &file)
}

/// `ShellExecuteExW`'s `open` verb on `file` (NUL-terminated).
fn execute(owner: HWND, file: &[u16]) -> Result<(), HostError> {
	let _span = tracing::debug_span!("shell_execute").entered();
	let mut info = SHELLEXECUTEINFOW {
		cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
		// A worker has no message pump and may exit as soon as we return.
		fMask: if owner.is_null() { SEE_MASK_NOASYNC } else { 0 },
		hwnd: owner,
		lpVerb: w!("open"),
		lpFile: file.as_ptr(),
		nShow: SW_SHOWNORMAL,
		..Default::default()
	};
	// SAFETY: every string is NUL-terminated and outlives the call; COM is
	// initialized on this thread for shell extensions.
	if unsafe { ShellExecuteExW(&raw mut info) } != 0 {
		return Ok(());
	}
	let error = io::Error::last_os_error();
	let code = info.hInstApp as isize;
	let message = if (1..=32).contains(&code) || error.raw_os_error() == Some(0) {
		execute_error(code)
	} else {
		error.to_string()
	};
	Err(HostError::Failed(message))
}

/// The message for a failed `ShellExecuteExW`'s `hInstApp` (at most 32).
fn execute_error(code: isize) -> String {
	let code = u32::try_from(code).unwrap_or(0);
	match code {
		SE_ERR_NOASSOC => stencil_i18n::tr!("shell.no_file_association").into_owned(),
		SE_ERR_ASSOCINCOMPLETE => stencil_i18n::tr!("shell.incomplete_association").into_owned(),
		SE_ERR_SHARE => stencil_i18n::tr!("shell.sharing_violation").into_owned(),
		SE_ERR_DDETIMEOUT | SE_ERR_DDEFAIL | SE_ERR_DDEBUSY => {
			stencil_i18n::tr!("shell.app_unresponsive").into_owned()
		},
		SE_ERR_DLLNOTFOUND => stencil_i18n::tr!("shell.missing_library").into_owned(),
		0 => stencil_i18n::tr!("shell.out_of_resources").into_owned(),
		// The rest are Win32 error codes (`SE_ERR_FNF`, `SE_ERR_PNF`,
		// `SE_ERR_ACCESSDENIED`, `SE_ERR_OOM`, bad format, …).
		_ => io::Error::from_raw_os_error(code as i32).to_string(),
	}
}

/// Whether `text` starts with a URL scheme (`https:`, `mailto:`, …): a
/// letter, then letters, digits, `+`, `-` or `.`, then `:`. One-letter
/// schemes are drive letters (`C:\`), not URLs.
fn has_scheme(text: &str) -> bool {
	text.split_once(':').is_some_and(|(scheme, _)| {
		scheme.len() > 1
			&& scheme.starts_with(|c: char| c.is_ascii_alphabetic())
			&& scheme
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
	})
}

/// Opens Explorer on `path`'s folder with `path` selected.
pub fn reveal(path: &Path) -> Result<(), HostError> {
	let absolute = wide_path(&path::absolute(path).map_err(|error| failed(&error))?);
	// SAFETY: `absolute` is NUL-terminated; the list is freed below.
	let item = unsafe { ILCreateFromPathW(WinPcwstr(absolute.as_ptr())) };
	if item.is_null() {
		return Err(HostError::Failed(stencil_i18n::tr!(
			"shell.file_not_found",
			path = path.to_string_lossy()
		)));
	}
	// SAFETY: with no children the item itself is selected in its folder;
	// COM is initialized on this thread; `item` is freed exactly once.
	let shown = unsafe {
		let shown = SHOpenFolderAndSelectItems(item, None, 0);
		ILFree(Some(item));
		shown
	};
	shown.map_err(|error| HostError::Failed(error.message()))
}

/// Plays the default beep.
pub fn beep() {
	// SAFETY: plays a system sound asynchronously.
	unsafe { MessageBeep(MB_OK) };
}

/// A system error as a [`HostError`].
fn failed(error: &io::Error) -> HostError {
	HostError::Failed(error.to_string())
}

/// `path` as NUL-terminated UTF-16.
pub fn wide_path(path: &Path) -> Vec<u16> {
	path.as_os_str().encode_wide().chain([0]).collect()
}

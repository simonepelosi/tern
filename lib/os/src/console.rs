//! Consoles of a GUI-subsystem program on Windows.
//!
//! Such a program (`example.exe`) starts with no console, so every
//! console program it runs would open a console window of its own unless
//! started [`windowless`]; and its command-line modes borrow the console
//! they were typed in (`attach_parent`, Windows only). Elsewhere a program
//! has no console window to speak of and [`windowless`] leaves the command
//! as it is. Nothing reads such a program's standard error when Explorer or
//! the Start menu started it, nor an app's that the macOS Finder or Dock
//! did, so a failure that ends a window launch is [`alert`]ed. A process that
//! starts console programs may have inherited an ignored Ctrl+C, which they
//! would inherit in turn (`heed_ctrl_c`, Windows only, clears it).

use std::process::Command;

/// Sets `command` to start a console program without a console window.
///
/// `CREATE_NO_WINDOW` on Windows; nothing elsewhere. For helpers run in
/// the background (`git`, `tar`, `tailscale`) whose output is piped or
/// discarded. It replaces the command's creation flags, so it suits
/// commands that set none of their own.
#[cfg_attr(
	not(windows),
	expect(clippy::missing_const_for_fn, reason = "the Windows body sets creation flags")
)]
pub fn windowless(command: &mut Command) -> &mut Command {
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt as _;

		use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
		command.creation_flags(CREATE_NO_WINDOW);
	}
	command
}

/// Shows `message` in a message box titled `title` when this program has no
/// standard error anyone reads.
///
/// That is a program that Explorer, the Start menu, a shortcut, the Finder
/// or the Dock started, or whose caller sent standard error to `NUL` or
/// `/dev/null` (Windows and macOS). Otherwise does nothing: the caller
/// prints to standard error as it always did. For a failure that ends a
/// window launch with no window to show it in; command-line modes and the
/// session daemon must not call it, since a box waits for someone to close
/// it.
#[cfg_attr(
	not(any(windows, target_os = "macos")),
	expect(clippy::missing_const_for_fn, reason = "the Windows and macOS bodies call the system")
)]
pub fn alert(title: &str, message: &str) {
	#[cfg(any(windows, target_os = "macos"))]
	if !stderr_is_read() {
		message_box(title, message);
	}
	#[cfg(not(any(windows, target_os = "macos")))]
	let _ = (title, message);
}

/// Whether standard error reaches a terminal, a pipe or a file: something a
/// person reads or the caller collects. A closed descriptor and `/dev/null`,
/// which launchd gives apps, do not.
#[cfg(target_os = "macos")]
fn stderr_is_read() -> bool {
	use std::{
		fs::File,
		io::{IsTerminal as _, stderr},
		os::{fd::AsFd as _, unix::fs::FileTypeExt as _},
	};

	let stderr = stderr();
	stderr.is_terminal()
		|| stderr
			.as_fd()
			.try_clone_to_owned()
			.and_then(|fd| File::from(fd).metadata())
			.is_ok_and(|meta| !meta.file_type().is_char_device())
}

/// A modal error box without an owner window; returns when it is closed.
/// The system shows it from a process of its own, so any thread may call
/// this, whether or not an `NSApplication` runs.
#[cfg(target_os = "macos")]
fn message_box(title: &str, message: &str) {
	use objc2_core_foundation::{CFString, CFUserNotification, kCFUserNotificationStopAlertLevel};

	let (title, message) = (CFString::from_str(title), CFString::from_str(message));
	let mut response = 0;
	// SAFETY: every reference is optional or lives for the call, and
	// `response` is a valid out-parameter. No timeout; the system names the
	// one button.
	unsafe {
		CFUserNotification::display_alert(
			0.0,
			kCFUserNotificationStopAlertLevel,
			None,
			None,
			None,
			Some(&title),
			Some(&message),
			None,
			None,
			None,
			&raw mut response,
		);
	}
}

/// Whether standard error reaches a console, a pipe or a file: something a
/// person reads or the caller collects. A missing handle and `NUL` do not.
#[cfg(windows)]
fn stderr_is_read() -> bool {
	use windows_sys::Win32::{
		Foundation::INVALID_HANDLE_VALUE,
		Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType},
		System::Console::{GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE},
	};

	// SAFETY: no pointers; any id is answered.
	let handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
	if handle.is_null() || handle == INVALID_HANDLE_VALUE {
		return false;
	}
	// SAFETY: GetFileType takes any handle value, reporting a stale one as
	// unknown.
	match unsafe { GetFileType(handle) } {
		FILE_TYPE_DISK | FILE_TYPE_PIPE => true,
		// A console answers GetConsoleMode; `NUL`, also a character device,
		// does not.
		FILE_TYPE_CHAR => {
			let mut mode = 0;
			// SAFETY: a handle and an out-parameter.
			unsafe { GetConsoleMode(handle, &raw mut mode) != 0 }
		},
		_ => false,
	}
}

/// A modal error box without an owner window; returns when it is closed.
#[cfg(windows)]
fn message_box(title: &str, message: &str) {
	use windows_sys::Win32::UI::WindowsAndMessaging::{
		MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TASKMODAL, MessageBoxW,
	};

	let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
	let (title, message) = (wide(title), wide(message));
	// SAFETY: two NUL-terminated strings that outlive the call; no owner.
	unsafe {
		MessageBoxW(
			std::ptr::null_mut(),
			message.as_ptr(),
			title.as_ptr(),
			MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TASKMODAL,
		);
	}
}

/// Gives a GUI-subsystem program run from a console (`example.exe ls` typed in
/// PowerShell) that console's input and output.
///
/// When a standard handle is missing (or invalid), attaches to the parent
/// process's console and points each such handle at it (`CONIN$`,
/// `CONOUT$`). Handles the caller passed (pipes, files, the console handles
/// `example.com` hands down) are kept as they are, and without a parent
/// console nothing changes. Call it first thing in a command-line mode,
/// never in a windowed one.
#[cfg(windows)]
pub fn attach_parent() {
	use windows_sys::{
		Win32::{
			Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE},
			Storage::FileSystem::{
				CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_UNKNOWN, GetFileType,
				OPEN_EXISTING,
			},
			System::Console::{
				ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE,
				STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
			},
		},
		core::w,
	};

	let standard = [
		(STD_INPUT_HANDLE, w!("CONIN$")),
		(STD_OUTPUT_HANDLE, w!("CONOUT$")),
		(STD_ERROR_HANDLE, w!("CONOUT$")),
	];
	let usable = |id: STD_HANDLE| {
		// SAFETY: no pointers; any id is answered.
		let handle = unsafe { GetStdHandle(id) };
		if handle.is_null() || handle == INVALID_HANDLE_VALUE {
			return false;
		}
		// SAFETY: GetFileType takes any handle value, reporting a stale one
		// as unknown.
		unsafe { GetFileType(handle) != FILE_TYPE_UNKNOWN }
	};
	if standard.iter().all(|&(id, _)| usable(id)) {
		return;
	}
	// SAFETY: no pointers; fails when the parent has no console or this
	// process already has one.
	if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
		tracing::debug!(error = %std::io::Error::last_os_error(), "no parent console to attach");
		return;
	}
	tracing::debug!("attached to the parent console");
	for (id, device) in standard {
		if usable(id) {
			continue;
		}
		// SAFETY: `device` is a NUL-terminated static string; the handle
		// stays open for the process's life as its standard handle.
		unsafe {
			let handle = CreateFileW(
				device,
				GENERIC_READ | GENERIC_WRITE,
				FILE_SHARE_READ | FILE_SHARE_WRITE,
				std::ptr::null(),
				OPEN_EXISTING,
				0,
				std::ptr::null_mut(),
			);
			if handle != INVALID_HANDLE_VALUE {
				SetStdHandle(id, handle);
			}
		}
	}
}

/// Lets Ctrl+C reach this process and the console programs it starts again.
///
/// Whether a process ignores Ctrl+C is inherited, and a launcher may have
/// left it on; a pane's spawn (`stencil_term`, on `ConPTY`) clears it so a
/// Ctrl+C typed in the pane stops the programs there.
///
/// # Errors
/// When the system refuses (the process has no console to speak of).
#[cfg(windows)]
pub fn heed_ctrl_c() -> std::io::Result<()> {
	use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

	// SAFETY: no handler; FALSE only clears this process's ignore flag.
	if unsafe { SetConsoleCtrlHandler(None, 0) } == 0 {
		return Err(std::io::Error::last_os_error());
	}
	Ok(())
}

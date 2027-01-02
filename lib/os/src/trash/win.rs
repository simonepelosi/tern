//! The Recycle Bin through the shell's `IFileOperation`, with a progress
//! sink per item that learns where the item was recycled to.

use std::{
	cell::RefCell,
	ffi::OsString,
	fs, io,
	os::windows::ffi::{OsStrExt, OsStringExt},
	path::{Path, PathBuf},
	rc::Rc,
};

use windows::Win32::{
	Foundation::HWND as WinHwnd,
	System::Com::{
		CLSCTX_ALL, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
		CoInitializeEx, CoTaskMemFree, CoUninitialize,
	},
	UI::Shell::{
		FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
		FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IFileOperationProgressSink,
		IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
	},
};
use windows_core::{HRESULT, PCWSTR, Ref, implement};
use windows_sys::Win32::{
	Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, HWND},
	Storage::FileSystem::MoveFileExW,
	UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW},
};

use super::{Trashed, existing, occupied};

/// Where one item went: unset until the shell reports it.
type Slot = Rc<RefCell<Option<io::Result<PathBuf>>>>;

/// Recycles each path, with no owner window for the shell's prompts.
pub fn trash(paths: &[PathBuf]) -> Vec<io::Result<Trashed>> {
	trash_owned(None, paths)
}

/// Recycles each path in one `IFileOperation` without confirmation or
/// progress UI.
///
/// Items the Recycle Bin cannot hold (network drives, too
/// large) would be deleted permanently: the shell asks first
/// (`FOF_WANTNUKEWARNING`, owned by `owner`); declining fails that item,
/// accepting deletes it and reports that it cannot be put back.
pub fn trash_owned(owner: Option<HWND>, paths: &[PathBuf]) -> Vec<io::Result<Trashed>> {
	super::traced(paths, || recycle(owner, paths))
}

/// [`trash_owned`]'s operation.
fn recycle(owner: Option<HWND>, paths: &[PathBuf]) -> Vec<io::Result<Trashed>> {
	let _com = Com::enter();
	let mut results: Vec<Option<io::Result<Trashed>>> = Vec::with_capacity(paths.len());
	let mut pending: Vec<(usize, PathBuf, Slot)> = Vec::with_capacity(paths.len());
	// SAFETY: COM is initialized on this thread for the operation's lifetime.
	let operation = unsafe {
		CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL).and_then(
			|operation| {
				operation.SetOperationFlags(
					FOF_ALLOWUNDO
						| FOFX_RECYCLEONDELETE
						| FOF_NOCONFIRMATION
						| FOF_SILENT
						| FOF_NOERRORUI
						| FOF_WANTNUKEWARNING,
				)?;
				if let Some(owner) = owner {
					operation.SetOwnerWindow(WinHwnd(owner))?;
				}
				Ok(operation)
			},
		)
	};
	let operation = match operation {
		Ok(operation) => operation,
		Err(error) => {
			tracing::warn!(code = error.code().0, "cannot create the file operation");
			let message = error.message();
			return paths
				.iter()
				.map(|_| Err(io::Error::other(message.clone())))
				.collect();
		},
	};
	for path in paths {
		let queued = existing(path).and_then(|from| {
			// The shell refuses a verbatim path (`\\?\C:\…`).
			let wide = wide(dunce::simplified(&from));
			let slot = Slot::default();
			let sink: IFileOperationProgressSink = Progress { slot: Rc::clone(&slot) }.into();
			// SAFETY: `wide` is NUL-terminated and outlives the call.
			unsafe {
				SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(wide.as_ptr()), None)
					.and_then(|item| operation.DeleteItem(&item, &sink))
			}
			.map_err(|error| io::Error::other(format!("{}: {}", from.display(), error.message())))?;
			Ok((from, slot))
		});
		match queued {
			Ok((from, slot)) => {
				pending.push((results.len(), from, slot));
				results.push(None);
			},
			Err(error) => results.push(Some(Err(error))),
		}
	}
	if !pending.is_empty() {
		// SAFETY: runs the queued deletes; the sinks outlive it.
		let performed = unsafe { operation.PerformOperations() };
		for (index, from, slot) in pending {
			results[index] = Some(match slot.borrow_mut().take() {
				Some(Ok(to)) => Ok(Trashed { from, to }),
				Some(Err(error)) => Err(error),
				None => Err(match &performed {
					Err(error) => io::Error::other(format!("{}: {}", from.display(), error.message())),
					Ok(()) => io::Error::new(
						io::ErrorKind::Interrupted,
						stencil_i18n::tr!("trash.canceled", path = from.display().to_string()),
					),
				}),
			});
		}
	}
	results
		.into_iter()
		.map(|result| {
			result.unwrap_or_else(|| {
				Err(io::Error::other(stencil_i18n::tr!("trash.not_run").into_owned()))
			})
		})
		.collect()
}

/// Whether `path`'s drive has a Recycle Bin (`SHQueryRecycleBinW`
/// succeeds; network drives have none).
pub fn has_trash(path: &Path) -> bool {
	let wide = wide(path);
	let mut info = SHQUERYRBINFO {
		cbSize:      u32::try_from(size_of::<SHQUERYRBINFO>()).unwrap_or(0),
		i64Size:     0,
		i64NumItems: 0,
	};
	// SAFETY: `wide` is NUL-terminated; `info` is sized for the call.
	unsafe { SHQueryRecycleBinW(wide.as_ptr(), &raw mut info) >= 0 }
}

/// Renames `from` to `to`, failing when `to` exists (`MoveFileExW` without
/// `MOVEFILE_REPLACE_EXISTING`).
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
	let (source, target) = (wide(from), wide(to));
	// SAFETY: both are NUL-terminated and outlive the call.
	if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0) } != 0 {
		return Ok(());
	}
	let error = io::Error::last_os_error();
	match error
		.raw_os_error()
		.and_then(|code| u32::try_from(code).ok())
	{
		Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) => Err(occupied(to)),
		_ => Err(error),
	}
}

/// Deletes the Recycle Bin's `$I…` record beside a put-back `$R…` item.
pub fn forget(trashed: &Path) {
	let Some(name) = trashed.file_name() else {
		return;
	};
	let mut units: Vec<u16> = name.encode_wide().collect();
	if units.len() < 2 || units[..2] != [u16::from(b'$'), u16::from(b'R')] {
		return;
	}
	units[1] = u16::from(b'I');
	let record = trashed.with_file_name(OsString::from_wide(&units));
	if let Err(error) = fs::remove_file(&record)
		&& error.kind() != io::ErrorKind::NotFound
	{
		tracing::warn!(path = %record.display(), error = %error, "cannot remove the trash record");
	}
}

/// `path` as NUL-terminated UTF-16.
fn wide(path: &Path) -> Vec<u16> {
	path.as_os_str().encode_wide().chain([0]).collect()
}

/// This thread's COM apartment for the call (left again unless it was
/// entered before, in any mode).
struct Com(bool);

impl Com {
	/// Enters a single-threaded apartment unless the thread has one.
	fn enter() -> Self {
		// SAFETY: balanced by `CoUninitialize` in `drop` when it succeeds
		// (`S_FALSE` included); `RPC_E_CHANGED_MODE` leaves the thread's
		// existing apartment alone.
		Self(
			unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }.is_ok(),
		)
	}
}

impl Drop for Com {
	fn drop(&mut self) {
		if self.0 {
			// SAFETY: balances the successful `CoInitializeEx` above.
			unsafe { CoUninitialize() };
		}
	}
}

/// One item's progress sink: records where the Recycle Bin put it.
#[implement(IFileOperationProgressSink)]
struct Progress {
	/// The item's outcome.
	slot: Slot,
}

impl IFileOperationProgressSink_Impl for Progress_Impl {
	fn StartOperations(&self) -> windows_core::Result<()> {
		Ok(())
	}

	fn FinishOperations(&self, _result: HRESULT) -> windows_core::Result<()> {
		Ok(())
	}

	fn PreRenameItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_name: &PCWSTR,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PostRenameItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_name: &PCWSTR,
		_result: HRESULT,
		_created: Ref<IShellItem>,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PreMoveItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PostMoveItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
		_result: HRESULT,
		_created: Ref<IShellItem>,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PreCopyItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PostCopyItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
		_result: HRESULT,
		_created: Ref<IShellItem>,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PreDeleteItem(&self, _flags: u32, _item: Ref<IShellItem>) -> windows_core::Result<()> {
		Ok(())
	}

	fn PostDeleteItem(
		&self,
		_flags: u32,
		_item: Ref<IShellItem>,
		result: HRESULT,
		created: Ref<IShellItem>,
	) -> windows_core::Result<()> {
		let outcome = if result.is_err() {
			Err(io::Error::other(windows_core::Error::from_hresult(result).message()))
		} else if let Some(created) = created.as_ref() {
			// SAFETY: the shell's item for the recycled copy; the returned
			// string is the caller's to free.
			unsafe {
				created.GetDisplayName(SIGDN_FILESYSPATH).map_or_else(
					|error| Err(io::Error::other(error.message())),
					|name| {
						let path = PathBuf::from(OsString::from_wide(name.as_wide()));
						CoTaskMemFree(Some(name.0.cast_const().cast()));
						Ok(path)
					},
				)
			}
		} else {
			Err(io::Error::other(stencil_i18n::tr!("trash.permanent").into_owned()))
		};
		*self.slot.borrow_mut() = Some(outcome);
		Ok(())
	}

	fn PreNewItem(
		&self,
		_flags: u32,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn PostNewItem(
		&self,
		_flags: u32,
		_folder: Ref<IShellItem>,
		_name: &PCWSTR,
		_template: &PCWSTR,
		_attributes: u32,
		_result: HRESULT,
		_item: Ref<IShellItem>,
	) -> windows_core::Result<()> {
		Ok(())
	}

	fn UpdateProgress(&self, _total: u32, _done: u32) -> windows_core::Result<()> {
		Ok(())
	}

	fn ResetTimer(&self) -> windows_core::Result<()> {
		Ok(())
	}

	fn PauseTimer(&self) -> windows_core::Result<()> {
		Ok(())
	}

	fn ResumeTimer(&self) -> windows_core::Result<()> {
		Ok(())
	}
}

//! Shared libraries loaded at run time (`dlopen`, `LoadLibrary`) and tables
//! of their functions, so the host starts without the web engines installed.

#[cfg(unix)]
use std::ffi::CStr;
use std::ffi::c_void;
#[cfg(all(target_os = "linux", feature = "webview"))]
use std::{
	ffi::{OsStr, c_int},
	fs::File,
	io,
	os::unix::ffi::OsStrExt,
	path::PathBuf,
};

#[cfg(all(target_os = "linux", feature = "webview"))]
use stencil_hash::HashSet;

/// A library loaded for the rest of the process (never closed: the engines
/// keep threads and callbacks into it).
#[derive(Clone, Copy, Debug)]
pub struct Library(*mut c_void);

#[cfg(windows)]
mod win {
	//! `dlopen`'s behaviour on Windows: a library's dependencies load from
	//! its own folder, and a symbol is found in the library or in those.

	use std::{
		ffi::{CStr, OsString, c_void},
		os::windows::ffi::{OsStrExt, OsStringExt},
		path::{Path, PathBuf},
		sync::OnceLock,
	};

	use windows_sys::Win32::{
		Foundation::{CloseHandle, HMODULE, INVALID_HANDLE_VALUE, MAX_PATH},
		System::{
			Diagnostics::ToolHelp::{
				CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW,
				TH32CS_SNAPMODULE,
			},
			LibraryLoader::{
				GetModuleFileNameW, GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
			},
		},
	};

	use super::Library;

	/// The modules loaded from the first opened library's folder (its
	/// dependencies, shipped beside it), listed once.
	static SIBLINGS: OnceLock<Vec<usize>> = OnceLock::new();

	/// The file `module` was loaded from.
	fn path(module: HMODULE) -> Option<PathBuf> {
		let mut name = [0u16; MAX_PATH as usize];
		// SAFETY: a live module handle and a buffer of the length given.
		let len = unsafe { GetModuleFileNameW(module, name.as_mut_ptr(), MAX_PATH) } as usize;
		(len > 0 && len < name.len()).then(|| PathBuf::from(OsString::from_wide(&name[..len])))
	}

	/// The process's modules loaded from `folder`.
	fn siblings(folder: &Path) -> Vec<usize> {
		let mut found = Vec::new();
		// SAFETY: a snapshot of this process's modules, closed below.
		let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0) };
		if snapshot == INVALID_HANDLE_VALUE {
			return found;
		}
		// SAFETY: plain data, its size set as the API requires.
		let mut entry: MODULEENTRY32W = unsafe { std::mem::zeroed() };
		entry.dwSize = size_of::<MODULEENTRY32W>() as u32;
		// SAFETY: a live snapshot and an entry of the declared size.
		let mut more = unsafe { Module32FirstW(snapshot, &mut entry) } != 0;
		while more {
			if path(entry.hModule).is_some_and(|file| file.parent() == Some(folder)) {
				found.push(entry.hModule.expose_provenance());
			}
			// SAFETY: as above.
			more = unsafe { Module32NextW(snapshot, &mut entry) } != 0;
		}
		// SAFETY: the snapshot opened above.
		unsafe { CloseHandle(snapshot) };
		found
	}

	impl Library {
		/// The first of `names` (paths or file names) that loads, else
		/// `None`.
		pub fn open(names: &[&CStr]) -> Option<Self> {
			names.iter().find_map(|name| {
				let text = name.to_string_lossy();
				let file = Path::new(&*text);
				let wide: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
				// A full path searches the library's own folder for what it
				// links, where an engine's libraries are.
				let flags = if file.is_absolute() {
					LOAD_WITH_ALTERED_SEARCH_PATH
				} else {
					0
				};
				// SAFETY: a NUL-terminated path; the result is checked.
				let handle = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
				if handle.is_null() {
					let error = std::io::Error::last_os_error();
					tracing::debug!(library = ?name, %error, "cannot load the library");
					return None;
				}
				tracing::debug!(library = ?name, "library loaded");
				Some(Self(handle))
			})
		}

		/// The address of `name` in this library or the ones shipped beside
		/// it (which it depends on).
		pub fn symbol(self, name: &CStr) -> Option<*mut c_void> {
			let find = |module: HMODULE| {
				// SAFETY: a live module handle and a NUL-terminated name.
				unsafe { GetProcAddress(module, name.as_ptr().cast()) }
					.map(|function| function as *mut c_void)
			};
			find(self.0).or_else(|| {
				SIBLINGS
					.get_or_init(|| {
						path(self.0)
							.as_deref()
							.and_then(Path::parent)
							.map_or_default(siblings)
					})
					.iter()
					.find_map(|&module| find(std::ptr::with_exposed_provenance_mut(module)))
			})
		}
	}
}

#[cfg(unix)]
impl Library {
	/// The first of `names` (sonames) that loads, else `None`.
	pub fn open(names: &[&CStr]) -> Option<Self> {
		names.iter().find_map(|name| {
			// SAFETY: a NUL-terminated soname; the result is checked.
			let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
			if handle.is_null() {
				tracing::debug!(library = ?name, error = %last_error(), "cannot load the library");
			} else {
				tracing::debug!(library = ?name, "library loaded");
			}
			(!handle.is_null()).then_some(Self(handle))
		})
	}

	/// The address of `name` in this library or the ones it depends on.
	pub fn symbol(self, name: &CStr) -> Option<*mut c_void> {
		// SAFETY: a live handle and a NUL-terminated name.
		let symbol = unsafe { libc::dlsym(self.0, name.as_ptr()) };
		(!symbol.is_null()).then_some(symbol)
	}
}

#[cfg(all(target_os = "linux", feature = "webview"))]
impl Library {
	/// Loads `name` and reads it, and every library that loaded with it, from
	/// the disk to the end; returns whether it loaded.
	///
	/// `dlopen` only maps a library: each page of it is read when first
	/// touched, by whichever thread touches it. A web engine's libraries are
	/// over 100 MB, so a slow disk would hold up the UI thread throughout the
	/// engine's start; a worker calls this first. The pages stay in the
	/// system's file cache, and a later [`open`](Self::open) finds the library
	/// loaded.
	pub fn preload(name: &CStr) -> bool {
		let before = loaded_files();
		if Self::open(&[name]).is_none() {
			return false;
		}
		for path in loaded_files().difference(&before) {
			let read = File::open(path).and_then(|mut file| io::copy(&mut file, &mut io::sink()));
			if let Err(error) = read {
				tracing::debug!(path = %path.display(), %error, "cannot read a library ahead");
			}
		}
		true
	}
}

/// The files of the libraries this process has loaded.
#[cfg(all(target_os = "linux", feature = "webview"))]
fn loaded_files() -> HashSet<PathBuf> {
	/// Adds the library `info` describes to the set `files` points to.
	unsafe extern "C" fn add(
		info: *mut libc::dl_phdr_info,
		_size: libc::size_t,
		files: *mut c_void,
	) -> c_int {
		// SAFETY: the loader passes a live entry, whose name is null or
		// NUL-terminated, and the set given to `dl_iterate_phdr` below, which
		// nothing else uses meanwhile.
		let (name, files) = unsafe { ((*info).dlpi_name, &mut *files.cast::<HashSet<PathBuf>>()) };
		if !name.is_null() {
			// SAFETY: as above.
			let name = unsafe { CStr::from_ptr(name) };
			// The executable itself has an empty name.
			if !name.is_empty() {
				files.insert(PathBuf::from(OsStr::from_bytes(name.to_bytes())));
			}
		}
		0
	}

	let mut files = HashSet::default();
	// SAFETY: `add` matches the callback's signature and takes the set it is
	// given here, which outlives the call.
	unsafe { libc::dl_iterate_phdr(Some(add), (&raw mut files).cast()) };
	files
}

/// What the last failed `dlopen`/`dlsym` of this thread reported.
#[cfg(unix)]
fn last_error() -> String {
	// SAFETY: null or a NUL-terminated message, valid until the next `dl*`
	// call of this thread, and copied before.
	let message = unsafe { libc::dlerror() };
	if message.is_null() {
		return String::new();
	}
	// SAFETY: as above, not null.
	unsafe { CStr::from_ptr(message) }
		.to_string_lossy()
		.into_owned()
}

// SAFETY: a `dlopen` handle may be used from any thread.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// Declares a struct of C function pointers and its `load`, which looks
/// every one up by its field's name and fails naming the first missing.
macro_rules! api {
	(
		$(#[$meta:meta])*
		$vis:vis struct $name:ident {
			$(
				$(#[$field_meta:meta])*
				fn $field:ident($($arg:ty),* $(,)?) $(-> $ret:ty)?;
			)*
		}
	) => {
		$(#[$meta])*
		#[allow(
			non_snake_case,
			clippy::struct_field_names,
			reason = "fields are the C functions' names"
		)]
		$vis struct $name {
			$(
				$(#[$field_meta])*
				pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,
			)*
		}

		impl $name {
			/// Looks every function up in `lib`; the error names the first
			/// one missing.
			pub fn load(lib: $crate::dl::Library) -> Result<Self, String> {
				Ok(Self {
					$(
						$field: {
							let name = concat!(stringify!($field), "\0");
							let cname = std::ffi::CStr::from_bytes_with_nul(name.as_bytes())
								.expect("a NUL-terminated literal");
							let symbol = lib
								.symbol(cname)
								.ok_or_else(|| format!("missing {}", stringify!($field)))?;
							// SAFETY: the symbol is the C function of this name,
							// whose signature the field declares.
							unsafe {
								std::mem::transmute::<
									*mut std::ffi::c_void,
									unsafe extern "C" fn($($arg),*) $(-> $ret)?,
								>(symbol)
							}
						},
					)*
				})
			}
		}
	};
}

pub(crate) use api;

#[cfg(all(test, target_os = "linux", feature = "webview"))]
mod tests {
	use std::{ffi::CString, fs, os::fd::AsRawFd, path::Path};

	use super::*;

	/// How many of `file`'s pages the system's file cache lacks.
	fn uncached(file: &File) -> usize {
		let len = file.metadata().unwrap().len() as usize;
		// SAFETY: a plain query.
		let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
		let mut pages = vec![0u8; len.div_ceil(page)];
		// SAFETY: a new read-only mapping of the whole file, never read
		// through and unmapped before returning; `pages` holds a byte for each
		// of its pages.
		unsafe {
			let map = libc::mmap(
				std::ptr::null_mut(),
				len,
				libc::PROT_READ,
				libc::MAP_SHARED,
				file.as_raw_fd(),
				0,
			);
			assert_ne!(map, libc::MAP_FAILED);
			assert_eq!(libc::mincore(map, len, pages.as_mut_ptr()), 0);
			libc::munmap(map, len);
		}
		pages.iter().filter(|&&state| state & 1 == 0).count()
	}

	/// The first use of a preloaded library never waits for the disk: all of
	/// its file is in memory, which loading alone leaves to the thread that
	/// touches each page.
	#[test]
	fn a_preloaded_library_is_read_from_disk_to_its_end() {
		Library::open(&[c"libm.so.6"]).expect("the C library's math");
		let math = loaded_files()
			.into_iter()
			.find(|path| path.file_name() == Some(OsStr::new("libm.so.6")))
			.expect("its file");
		// A copy is a library of its own to the loader, and only its pages
		// leave the cache.
		let dir = tempfile::tempdir().unwrap();
		let copy = dir.path().join("engine.so");
		fs::write(&copy, fs::read(math).unwrap()).unwrap();
		let file = File::open(&copy).unwrap();
		file.sync_all().unwrap();
		// SAFETY: a plain call on an open file.
		unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };

		let name = |path: &Path| CString::new(path.as_os_str().as_bytes()).unwrap();
		assert!(Library::preload(&name(&copy)));
		assert_eq!(uncached(&file), 0);
		assert!(!Library::preload(&name(&dir.path().join("missing.so"))));
	}
}

//! Files on the context's machine. Relative paths resolve against the plugin
//! directory. `write` and `remove` complete through an awaitable; the other
//! calls run inline.

use std::{
	fs,
	io::{self, Read},
	path::{Path, PathBuf},
	rc::Rc,
};

use mlua::{Lua, LuaSerdeExt, Table};
use stencil_i18n::{active_locale, with_locale};
use stencil_thread::{Qos, blocking};

use crate::vm::State;

/// Bounded reads never open a FIFO in blocking mode or follow a final symlink.
/// Check the opened handle too: the path may have been replaced after the stat.
fn read_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
	#[cfg(windows)]
	{
		use std::path::{Component, Prefix};
		// Named pipes/devices live in object namespaces, not the disk tree.
		// Reject them before metadata can try to open an object handle.
		let object_namespace = path.components().any(|part| {
			matches!(
				part,
				Component::Prefix(prefix)
					if matches!(prefix.kind(), Prefix::DeviceNS(_) | Prefix::Verbatim(_))
			)
		});
		let name = path.file_name().unwrap_or_default().to_string_lossy();
		let stem = name
			.split(['.', ':'])
			.next()
			.unwrap_or_default()
			.trim_end_matches(' ')
			.to_uppercase();
		let device_name =
			matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
				|| ["COM", "LPT"].iter().any(|prefix| {
					stem.strip_prefix(*prefix).is_some_and(|suffix| {
						matches!(
							suffix,
							"1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
						)
					})
				});
		if object_namespace || device_name {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				stencil_i18n::tr!("fs.disk_file"),
			));
		}
	}
	let before = fs::symlink_metadata(path)?;
	read_bounded_checked(path, max_bytes, &before)
}

/// Reads a bounded regular file from a path whose namespace is already checked.
pub fn read_bounded_checked(
	path: &Path,
	max_bytes: usize,
	before: &fs::Metadata,
) -> io::Result<Vec<u8>> {
	let rejected =
		|| io::Error::new(io::ErrorKind::InvalidInput, stencil_i18n::tr!("fs.regular_file"));
	let oversized =
		|| io::Error::new(io::ErrorKind::InvalidData, stencil_i18n::tr!("fs.over_bound"));
	if !before.file_type().is_file() {
		return Err(rejected());
	}
	if before.len() > max_bytes as u64 {
		return Err(oversized());
	}
	// A raced-in link is opened as itself and refused, not followed.
	let mut file = stencil_os::fs::open_no_follow(path, fs::OpenOptions::new().read(true))?;
	let meta = file.metadata()?;
	if !meta.file_type().is_file() {
		return Err(rejected());
	}
	if meta.len() > max_bytes as u64 {
		return Err(oversized());
	}
	// Allocate at most the bound, even if the file grows after metadata.
	// Normally this is one allocation; grow only as actual bytes arrive.
	let mut bytes = Vec::with_capacity(meta.len() as usize);
	let mut chunk = [0_u8; 4096];
	while bytes.len() < max_bytes {
		let remaining = (max_bytes - bytes.len()).min(chunk.len());
		let n = file.read(&mut chunk[..remaining])?;
		if n == 0 {
			return Ok(bytes);
		}
		if bytes.capacity() < bytes.len() + n {
			bytes.reserve_exact(n);
		}
		bytes.extend_from_slice(&chunk[..n]);
	}
	if file.read(&mut chunk[..1])? != 0 {
		return Err(oversized());
	}
	Ok(bytes)
}

fn io_error(verb: &str, path: &Path, error: io::Error) -> String {
	stencil_i18n::tr!("fs.io", verb = verb, path = path.to_string_lossy(), error = error.to_string())
}

/// Installs `tern.fs`.
pub(super) fn install(lua: &Lua, tern: &Table, state: &Rc<State>) -> mlua::Result<()> {
	let t = lua.create_table()?;
	let path = |state: &Rc<State>| {
		let state = Rc::clone(state);
		move |p: &str| -> PathBuf { state.resolve(p) }
	};
	let fail = |verb| move |p: &Path, e| mlua::Error::runtime(io_error(verb, p, e));

	let at = path(state);
	t.set(
		"read",
		lua.create_function(move |lua, (p, max_bytes): (String, Option<f64>)| {
			let p = at(&p);
			let bytes = match max_bytes {
				Some(bound) => {
					if !bound.is_finite()
						|| bound < 0.0
						|| bound.fract() != 0.0
						|| bound >= usize::MAX as f64
					{
						return Err(mlua::Error::runtime(stencil_i18n::tr!("fs.invalid_bound")));
					}
					read_bounded(&p, bound as usize)
				},
				None => fs::read(&p),
			}
			.map_err(|e| fail("read")(&p, e))?;
			lua.create_string(bytes)
		})?,
	)?;
	let writer = Rc::clone(state);
	t.set(
		"write",
		lua.create_function(move |lua, (p, text): (String, mlua::LuaString)| {
			let p = writer.write_path(&p)?;
			let bytes = text.as_bytes().to_vec();
			let locale = active_locale();
			super::awaitable::run(
				lua,
				&writer,
				"fs.write",
				|job| blocking::run(Qos::User, job),
				move || {
					with_locale(locale, || {
						let p = p.checked().map_err(|e| e.to_string())?;
						fs::write(&p, bytes).map_err(|e| io_error("write", &p, e))?;
						Ok(None)
					})
				},
			)
		})?,
	)?;
	let at = path(state);
	t.set(
		"list",
		lua.create_function(move |lua, p: String| {
			let p = at(&p);
			let mut names: Vec<String> = fs::read_dir(&p)
				.map_err(|e| fail("list")(&p, e))?
				.filter_map(Result::ok)
				.map(|e| e.file_name().to_string_lossy().into_owned())
				.collect();
			names.sort();
			let list = lua.create_sequence_from(names)?;
			list.set_metatable(Some(lua.array_metatable()))?;
			Ok(list)
		})?,
	)?;
	let at = path(state);
	t.set("exists", lua.create_function(move |_, p: String| Ok(at(&p).exists()))?)?;
	let writer = Rc::clone(state);
	t.set(
		"mkdir",
		lua.create_function(move |_, p: String| {
			let p = writer.write_path(&p)?.checked()?;
			fs::create_dir_all(&p).map_err(|e| fail("mkdir")(&p, e))
		})?,
	)?;
	let writer = Rc::clone(state);
	t.set(
		"remove",
		lua.create_function(move |lua, p: String| {
			let p = writer.write_path(&p)?;
			let locale = active_locale();
			super::awaitable::run(
				lua,
				&writer,
				"fs.remove",
				|job| blocking::run(Qos::User, job),
				move || {
					with_locale(locale, || {
						let p = p.checked().map_err(|e| e.to_string())?;
						let result = match fs::symlink_metadata(&p) {
							Ok(meta) if meta.is_dir() => fs::remove_dir_all(&p),
							_ => fs::remove_file(&p),
						};
						result.map_err(|e| io_error("remove", &p, e))?;
						Ok(None)
					})
				},
			)
		})?,
	)?;
	tern.set("fs", t)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(target_os = "linux")]
	#[test]
	fn window_file_removal_completes_after_the_hook_returns() {
		use std::time::{Duration, Instant};

		use stencil_thread::Wake;

		use crate::vm::{Context, Owner, Profile, Setup, Vm};

		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("tern-remove-stall"), "delete me").unwrap();
		let (wake, ready) = flume::bounded(1);
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner { dir: tmp.path().to_owned(), ..Owner::default() },
			profile: Profile::Plugin,
			data:    tmp.path().join("data"),
			wake:    Wake::Channel(wake),
			clock:   crate::clock::Clock::default(),
		})
		.unwrap();
		let started = Instant::now();
		vm.call("fetch", Context::Window.budget(), |lua| {
			lua.load(
				r#"
				tern.fs.remove("tern-remove-stall"):next(function(_, err)
					assert(err == nil, err)
					assert(not tern.fs.exists("tern-remove-stall"))
					tern.fs.remove("missing"):next(function(_, err)
						assert(err ~= nil, "removing a missing file reported success")
						finished = true
					end)
				end)
				"#,
			)
			.exec()
		})
		.unwrap();
		assert!(started.elapsed() < Duration::from_secs(5), "the window waited for unlink");

		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			for call in vm.ready() {
				call
					.func
					.call::<()>(mlua::MultiValue::from_vec(call.args))
					.unwrap();
			}
			if vm.lua().globals().get::<Option<bool>>("finished").unwrap() == Some(true) {
				break;
			}
			ready
				.recv_timeout(deadline.saturating_duration_since(Instant::now()))
				.expect("file removal callback did not run");
		}
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn window_write_returns_before_the_destination_opens() {
		use std::{
			ffi::CString,
			os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
			time::{Duration, Instant},
		};

		use stencil_thread::{Builder, Qos, Wake};

		use crate::vm::{Awaitable, Context, Owner, Profile, Setup, Vm};

		let tmp = tempfile::tempdir().unwrap();
		let fifo = tmp.path().join("blocked");
		let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
		// SAFETY: `name` is a live NUL-terminated path.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

		let (wake, ready) = flume::bounded(1);
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner { dir: tmp.path().to_owned(), ..Owner::default() },
			profile: Profile::Plugin,
			data:    tmp.path().join("data"),
			wake:    Wake::Channel(wake),
			clock:   crate::clock::Clock::default(),
		})
		.unwrap();
		let api: Table = vm.api().get("fs").unwrap();
		let write: mlua::Function = api.get("write").unwrap();

		let bound = Duration::from_secs(2);
		let (returned, release) = flume::bounded(1);
		let reader = Builder::new("fs-test-reader", Qos::User)
			.spawn(move || {
				let returned_before_open = release.recv_timeout(bound).is_ok();
				// Open even on timeout so the synchronous implementation can exit.
				let reader = fs::OpenOptions::new()
					.read(true)
					.write(true)
					.custom_flags(libc::O_NONBLOCK)
					.open(fifo)
					.unwrap();
				(returned_before_open, reader)
			})
			.unwrap();

		let result = write.call::<mlua::AnyUserData>(("blocked", "a\0b"));
		let _ = returned.send(());
		let (returned_before_open, mut reader) = reader.join().unwrap();
		assert!(returned_before_open, "tern.fs.write waited for the destination to open");

		let value = result.unwrap();
		let id = value.borrow::<Awaitable>().unwrap().id;
		let deadline = Instant::now() + bound;
		loop {
			let _ = vm.ready();
			if let Some(result) = vm.outcome(id) {
				assert!(matches!(result, Ok(mlua::Value::Nil)), "{result:?}");
				break;
			}
			ready
				.recv_timeout(deadline.saturating_duration_since(Instant::now()))
				.unwrap();
		}
		let mut bytes = [0; 3];
		reader.read_exact(&mut bytes).unwrap();
		assert_eq!(&bytes, b"a\0b");
	}

	#[test]
	fn fs_read_optional_bound_is_enforced_by_the_lua_api() {
		use crate::vm::{Context, Owner, Profile, Setup, Vm};
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join("env"), b"safe").unwrap();
		let vm = Vm::new(Setup {
			context: Context::Host,
			owner:   Owner {
				id: "fs-test".into(),
				name: "FS Test".into(),
				dir: tmp.path().to_owned(),
				..Owner::default()
			},
			profile: Profile::Plugin,
			data:    tmp.path().join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   crate::clock::Clock::default(),
		})
		.unwrap();
		let api: Table = vm.api().get("fs").unwrap();
		let read: mlua::Function = api.get("read").unwrap();
		assert_eq!(read.call::<String>("env").unwrap(), "safe");
		assert_eq!(read.call::<String>(("env", 4)).unwrap(), "safe");
		assert!(read.call::<String>(("env", 3)).is_err());
		for bound in [-1.0, 1.5, f64::NAN, f64::INFINITY] {
			assert!(read.call::<String>(("env", bound)).is_err());
		}
	}

	#[test]
	fn bounded_read_accepts_exact_limit_and_rejects_oversize_and_directories() {
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("env");
		fs::write(&path, b"KEY=value\n").unwrap();
		assert_eq!(read_bounded(&path, 10).unwrap(), b"KEY=value\n");
		assert!(read_bounded(&path, 9).is_err());
		assert!(read_bounded(tmp.path(), 64 * 1024).is_err());
		fs::write(&path, []).unwrap();
		assert!(read_bounded(&path, 0).unwrap().is_empty());
		fs::write(&path, [0_u8]).unwrap();
		assert!(read_bounded(&path, 0).is_err());
	}

	#[cfg(unix)]
	#[test]
	fn bounded_read_rejects_fifo_devices_and_symlink_targets_without_reading() {
		use std::{
			ffi::CString,
			os::unix::{ffi::OsStrExt, fs::symlink},
		};
		let tmp = tempfile::tempdir().unwrap();
		let fifo = tmp.path().join("fifo");
		let name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
		// No writer is opened. A blocking open would strand this test.
		// SAFETY: `name` is a live, NUL-terminated path; mkfifo retains no
		// pointer.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		assert!(read_bounded(&fifo, 64 * 1024).is_err());
		assert!(read_bounded(Path::new("/dev/null"), 64 * 1024).is_err());
		let link = tmp.path().join("link");
		symlink(&fifo, &link).unwrap();
		assert!(read_bounded(&link, 64 * 1024).is_err());
		fs::remove_file(&link).unwrap();
		let regular = tmp.path().join("regular");
		fs::write(&regular, b"safe").unwrap();
		symlink(&regular, &link).unwrap();
		assert!(read_bounded(&link, 64 * 1024).is_err());
	}

	#[cfg(unix)]
	#[test]
	fn bounded_read_rejects_replacement_after_path_metadata() {
		use std::{
			ffi::CString,
			os::unix::{ffi::OsStrExt, fs::symlink},
		};
		let tmp = tempfile::tempdir().unwrap();
		let path = tmp.path().join("env");
		fs::write(&path, b"safe").unwrap();
		let before = fs::symlink_metadata(&path).unwrap();
		fs::remove_file(&path).unwrap();
		let name = CString::new(path.as_os_str().as_bytes()).unwrap();
		// SAFETY: `name` is a live, NUL-terminated path; mkfifo retains no
		// pointer.
		assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
		assert!(read_bounded_checked(&path, 64 * 1024, &before).is_err());
		fs::remove_file(&path).unwrap();
		symlink("/dev/null", &path).unwrap();
		assert!(read_bounded_checked(&path, 64 * 1024, &before).is_err());
		fs::remove_file(&path).unwrap();
		fs::write(&path, vec![0_u8; 64 * 1024 + 1]).unwrap();
		assert!(read_bounded_checked(&path, 64 * 1024, &before).is_err());
	}

	#[cfg(windows)]
	#[test]
	fn bounded_read_rejects_windows_nonregular_targets() {
		let tmp = tempfile::tempdir().unwrap();
		assert!(read_bounded(tmp.path(), 64 * 1024).is_err());
		assert!(read_bounded(Path::new("NUL"), 64 * 1024).is_err());
		assert!(read_bounded(Path::new(r"\\.\pipe\no-writer"), 64 * 1024).is_err());
		assert!(read_bounded(Path::new(r"\\?\GLOBALROOT\Device\Null"), 64 * 1024).is_err());
		// Junctions are reparse points and require no symlink privilege.
		let junction = tmp.path().join("junction");
		fs::write(&junction, b"safe").unwrap();
		let before = fs::symlink_metadata(&junction).unwrap();
		fs::remove_file(&junction).unwrap();
		let status = std::process::Command::new("cmd")
			.args(["/C", "mklink", "/J"])
			.arg(&junction)
			.arg(tmp.path())
			.status()
			.unwrap();
		assert!(status.success());
		assert!(read_bounded(&junction, 64 * 1024).is_err());
		assert!(read_bounded_checked(&junction, 64 * 1024, &before).is_err());
		fs::remove_dir(junction).unwrap();
	}
}

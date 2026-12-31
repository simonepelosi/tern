//! What an app's process lacks next to a desktop program's, made up for
//! before the app starts ([`init`](super::init)): a home directory, standard
//! output and error that go somewhere, HTTPS clients that can reach the
//! system's trust store and, in a developer's build, a command line and
//! environment ([`dev_options`]).

use std::{
	ffi::{CStr, CString},
	io::{BufRead, BufReader},
	os::fd::FromRawFd,
	path::Path,
};

use android_activity::AndroidApp;
use jni::{JavaVM, jni_sig, jni_str, objects::JObject};
use stencil_os::device::property;
use stencil_thread::{Builder, Qos};

/// `ANDROID_LOG_INFO`.
const LOG_INFO: libc::c_int = 4;
/// `ApplicationInfo.FLAG_DEBUGGABLE`.
const FLAG_DEBUGGABLE: i32 = 2;

#[link(name = "log")]
unsafe extern "C" {
	/// liblog's `__android_log_write`: one line to logcat.
	fn __android_log_write(
		priority: libc::c_int,
		tag: *const libc::c_char,
		text: *const libc::c_char,
	) -> libc::c_int;
}

/// Points `HOME` at the app's internal storage `files`, and `TMPDIR` and
/// `XDG_CACHE_HOME` at its cache beside it: what the app can build again
/// (compiled shaders, thumbnails) goes where Android does not back it up
/// and may reclaim it when storage runs short.
///
/// # Safety
/// No other thread may read or write the environment meanwhile.
pub(super) unsafe fn set_home(files: &Path) {
	let cache = files.parent().map(|data| data.join("cache"));
	// SAFETY: the caller's.
	unsafe {
		std::env::set_var("HOME", files);
		if let Some(cache) = cache {
			std::env::set_var("TMPDIR", &cache);
			std::env::set_var("XDG_CACHE_HOME", cache);
		}
	}
}

/// Gives HTTPS clients (`rustls-platform-verifier`) Android's trust manager
/// and the app's class loader.
pub(super) fn init_certificate_verifier(app: &AndroidApp) -> Result<(), jni::errors::Error> {
	// SAFETY: the activity's VM pointer stays valid for the process.
	let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| {
		// SAFETY: the glue owns this global reference for the activity's
		// lifetime; `JObject` borrows it without deleting it.
		let context = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
		rustls_platform_verifier::android::init_with_env(env, context)
	})
}

/// Whether the APK is debuggable (`tools/android/build.sh --debuggable`): a
/// developer's build, never a released one. `false` when the activity does
/// not say.
fn debuggable(app: &AndroidApp) -> bool {
	// SAFETY: the activity's VM pointer stays valid for the process.
	let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) };
	vm.attach_current_thread(|env| -> jni::errors::Result<bool> {
		// SAFETY: the glue owns this global reference for the activity's
		// lifetime; `JObject` borrows it without deleting it.
		let activity = unsafe { JObject::from_raw(env, app.activity_as_ptr().cast()) };
		let info = env
			.call_method(
				&activity,
				jni_str!("getApplicationInfo"),
				jni_sig!("()Landroid/content/pm/ApplicationInfo;"),
				&[],
			)?
			.l()?;
		let flags = env
			.get_field(&info, jni_str!("flags"), jni_sig!("I"))?
			.i()?;
		Ok(flags & FLAG_DEBUGGABLE != 0)
	})
	.unwrap_or(false)
}

/// A debuggable build's launch options, which a developer sets from a
/// computer with `adb shell setprop` (they last until the phone restarts; a
/// value holds 91 bytes): `debug.<tag>.env`, `NAME=VALUE` pairs that go into
/// the environment (`STENCIL_PERF=1`), and `debug.<tag>.args`, the command
/// line Android never gives an app (`--control 7878`, reached with `adb
/// forward tcp:7878 tcp:7878`), which is returned. Both split at
/// whitespace. Any other build has neither: only the shell and root set
/// `debug.` properties, but a released app takes no orders from them.
///
/// # Safety
/// No other thread may read or write the environment meanwhile.
pub(super) unsafe fn dev_options(app: &AndroidApp, tag: &CStr) -> Vec<String> {
	if !debuggable(app) {
		return Vec::new();
	}
	let option = |name: &str| {
		let name = CString::new(format!("debug.{}.{name}", tag.to_string_lossy())).ok()?;
		property(&name)
	};
	for pair in option("env").iter().flat_map(|env| env.split_whitespace()) {
		if let Some((name, value)) = pair.split_once('=') {
			// SAFETY: the caller's.
			unsafe { std::env::set_var(name, value) };
		}
	}
	option("args")
		.iter()
		.flat_map(|args| args.split_whitespace())
		.map(str::to_owned)
		.collect()
}

/// Sends standard output and error to logcat under `tag`, a line at a time,
/// from a thread reading the pipe they now write to.
pub(super) fn log_to_logcat(tag: &'static CStr) {
	let mut ends = [0; 2];
	// SAFETY: `pipe` writes two descriptors through a valid pointer;
	// `dup2` replaces descriptors 1 and 2 with its write end.
	let piped = unsafe {
		libc::pipe(ends.as_mut_ptr()) == 0
			&& libc::dup2(ends[1], libc::STDOUT_FILENO) != -1
			&& libc::dup2(ends[1], libc::STDERR_FILENO) != -1
	};
	if !piped {
		return;
	}
	// SAFETY: the read end is a fresh descriptor only this reader owns.
	let reader = BufReader::new(unsafe { std::fs::File::from_raw_fd(ends[0]) });
	let spawned = Builder::new("logcat", Qos::Background).spawn(move || {
		for line in reader.lines().map_while(Result::ok) {
			if let Ok(text) = CString::new(line) {
				// SAFETY: both strings are NUL-terminated and outlive the call.
				unsafe { __android_log_write(LOG_INFO, tag.as_ptr(), text.as_ptr()) };
			}
		}
	});
	drop(spawned);
}

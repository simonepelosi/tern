//! What a crash or user report says of this build and the system it runs on.
//!
//! [`build`] and [`system`] put their facts into the process's report context
//! ([`stencil_trace::crash_context`]), [`gpu`] the adapter a window picked.
//! Desktop processes gather them as their crash reports start
//! ([`crate::crash`]); a phone, which has none, as it files a report
//! ([`gather`]).

use stencil_trace::crash_context;

use crate::service;

/// Gathers [`build`] and [`system`] now, for a process whose crash reports
/// did not.
pub fn gather() {
	build();
	system();
}

/// This build and the user's locale.
pub fn build() {
	crash_context("version", crate::VERSION);
	if let Some(commit) = crate::commit() {
		crash_context("commit", commit);
	}
	crash_context("target", service::target());
	crash_context("os", std::env::consts::OS);
	crash_context("arch", std::env::consts::ARCH);
	#[cfg(desktop)]
	if let Some(locale) = locale() {
		crash_context("locale", &locale);
	}
}

/// The system's facts that take reading files or asking the system.
#[cfg(desktop)]
pub fn system() {
	let capacity = stencil_procs::capacity();
	crash_context("cpus", &capacity.cpus.to_string());
	crash_context("memory_mb", &(capacity.memory >> 20).to_string());
	#[cfg(target_os = "linux")]
	{
		let release = ["/etc/os-release", "/usr/lib/os-release"]
			.into_iter()
			.find_map(|path| std::fs::read_to_string(path).ok());
		if let Some(name) = release.as_deref().and_then(pretty_name) {
			crash_context("os_version", name);
		}
		for (key, var) in [("desktop", "XDG_CURRENT_DESKTOP"), ("session", "XDG_SESSION_TYPE")] {
			if let Ok(value) = std::env::var(var) {
				crash_context(key, &value);
			}
		}
	}
	#[cfg(not(target_os = "linux"))]
	if let Ok(version) = sysinfo::System::long_os_version() {
		crash_context("os_version", &version);
	}
	if let Ok(kernel) = sysinfo::System::kernel_version() {
		crash_context("kernel", &kernel);
	}
}

/// The phone or tablet: its model, system version, CPUs and memory.
#[cfg(not(desktop))]
pub fn system() {
	if let Ok(cpus) = std::thread::available_parallelism() {
		crash_context("cpus", &cpus.to_string());
	}
	if let Some(memory) = stencil_os::device::memory() {
		crash_context("memory_mb", &(memory >> 20).to_string());
	}
	if let Some(version) = stencil_os::device::os_version() {
		crash_context("os_version", &version);
	}
	if let Some(model) = stencil_os::device::model() {
		crash_context("device", &model);
	}
}

/// The GPU the window renders with.
pub fn gpu(info: &stencil_ui::gfx::GpuInfo) {
	crash_context("gpu", &info.name);
	crash_context("gpu_backend", info.backend);
	crash_context("gpu_driver", &info.driver);
	crash_context("gpu_software", if info.software { "true" } else { "false" });
}

/// `PRETTY_NAME` of an `os-release` file (`Ubuntu 24.04.1 LTS`).
#[cfg(any(target_os = "linux", test))]
fn pretty_name(os_release: &str) -> Option<&str> {
	os_release
		.lines()
		.find_map(|line| line.trim().strip_prefix("PRETTY_NAME="))
		.map(|value| value.trim().trim_matches(['"', '\'']))
		.filter(|value| !value.is_empty())
}

/// The user's locale: `LC_ALL`, `LC_MESSAGES` or `LANG`.
#[cfg(all(unix, desktop))]
fn locale() -> Option<String> {
	["LC_ALL", "LC_MESSAGES", "LANG"]
		.into_iter()
		.find_map(|var| std::env::var(var).ok().filter(|value| !value.is_empty()))
}

/// The user's locale name (`en-US`).
#[cfg(windows)]
fn locale() -> Option<String> {
	use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;

	// LOCALE_NAME_MAX_LENGTH.
	let mut name = [0u16; 85];
	// SAFETY: `name` is writable for the length passed.
	let len = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), name.len() as i32) };
	// The length counts the terminating NUL; 0 is a failure.
	let len = usize::try_from(len).ok().filter(|&len| len > 1)?;
	Some(String::from_utf16_lossy(&name[..len - 1]))
}

#[cfg(test)]
mod tests {
	use super::pretty_name;

	#[test]
	fn the_os_release_pretty_name_is_read() {
		let text = "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\n";
		assert_eq!(pretty_name(text), Some("Ubuntu 24.04.1 LTS"));
		assert_eq!(pretty_name("ID=arch\n"), None);
	}
}

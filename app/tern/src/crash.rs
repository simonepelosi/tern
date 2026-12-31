//! Crash and freeze reports: Tern tells build.stencil.so what happened.
//!
//! Tern processes with a log file write a report when they panic, except
//! developer harnesses and intentional injections. An unresponsive desktop
//! UI thread also leaves a report. Both live in the logs folder's
//! `crashes/` ([`stencil_trace::crash`]).
//!
//! [`hooks`] fills its context ([`facts`]): this build (version, commit,
//! target) as diagnostics start, the system (OS and its version, kernel, Linux
//! desktop and session type, CPUs, memory, locale) on a background thread, and
//! the window's GPU once its adapter is picked ([`facts::gpu`]).
//!
//! Sending (`send`): `POST {build_url}/api/products/tern/crashes`, the
//! report gzipped, with the account's access token when a window has one at
//! hand and anonymous otherwise. A report the build service took (202) or
//! will never take (400, 404, 413) is deleted; one it could not take now
//! (429, 5xx, no network) waits for the next run ([`service::keep`]). A desktop
//! window sends what is pending shortly after it starts ([`start`]); a crash
//! or freeze starts `tern crash-report send`, a detached sender that can
//! upload even if the UI thread never runs again.
//!
//! Only shipped builds send, and only with Settings › Advanced › Send crash
//! reports on ([`allowed`]); `TERN_CRASH_REPORTS=0` or `=1` overrides both.
//! Reports are written either way: the logs folder shows them.

use std::{
	borrow::Cow,
	fs::{self, File},
	io::{self, Write as _},
	path::{Path, PathBuf},
	process::{Command, ExitCode, Stdio},
	sync::atomic::{AtomicBool, Ordering},
	time::Duration,
};

use stencil_thread::{Builder, Qos};
use stencil_trace::CrashHooks;

use crate::{account, facts, service, settings::Settings};

/// `0` never sends, `1` always does (a development build too), whatever
/// the setting.
pub const ENV: &str = "TERN_CRASH_REPORTS";

/// `tern crash-report send`'s command word.
pub const COMMAND: &str = "crash-report";

/// How long after a window starts it sends (launch has the network and the
/// disk first).
const AFTER_LAUNCH: Duration = Duration::from_secs(20);

/// Reports one run sends at most.
const PER_RUN: usize = 5;

/// How long a window's sender waits for the account's access token.
const TOKEN_WAIT: Duration = Duration::from_secs(15);

/// The budget of one upload.
const API_TIMEOUT: Duration = Duration::from_secs(30);

/// A file larger than this is no report Tern wrote: deleted unsent.
const MAX_FILE: u64 = 1 << 20;

/// The lock file in the reports' folder: one sender at a time.
const LOCK: &str = "send.lock";

/// The product the reports are for.
const PRODUCT: &str = "tern";
/// Whether this process belongs to the developer harness, not a user session.
pub(crate) const fn qa_role(role: &str) -> bool {
	matches!(role.as_bytes(), b"tern-shot" | b"tern-serve" | b"tern-audit")
}

/// Tern's crash report hooks for [`stencil_trace::Config::with_crash_reports`].
pub const fn hooks() -> CrashHooks {
	CrashHooks { start: Some(context), written: Some(written) }
}

/// Fills the reports' context: this build now, the system on a background
/// thread.
fn context() {
	facts::build();
	if let Err(e) = Builder::new("tern-crash-facts", Qos::Background).spawn(facts::system) {
		tracing::debug!(error = %e, "cannot gather the system for crash reports");
	}
}

/// [`ENV`]'s verdict for this process.
fn forced_here() -> Option<bool> {
	service::forced(std::env::var(ENV).ok().as_deref())
}

/// Whether this Tern sends its reports: [`ENV`] when set, else a shipped
/// build with Send crash reports on (read from `settings.json`).
pub fn allowed() -> bool {
	forced_here().unwrap_or_else(|| cfg!(stencil_shipping) && Settings::saved_crash_reports())
}

/// Sends the pending reports shortly after a desktop window starts, once a
/// process, on a thread of its own; `access` gets the token for them.
pub fn start(access: account::Access) {
	static STARTED: AtomicBool = AtomicBool::new(false);
	if STARTED.swap(true, Ordering::Relaxed) {
		return;
	}
	let spawned = Builder::new("tern-crash-send", Qos::Utility).spawn(move || {
		std::thread::sleep(AFTER_LAUNCH);
		if !allowed() {
			return;
		}
		if let Some(dir) = stencil_trace::crash::folder() {
			send(&dir, false, || access.token(TOKEN_WAIT).ok());
		}
	});
	if let Err(e) = spawned {
		tracing::warn!(error = %e, "cannot start the crash report sender");
	}
}

/// A report was written: a shipped build, or one
/// [`ENV`] turns on, starts `tern crash-report send` detached, which reads
/// the setting and sends.
fn written(_report: &Path) {
	if !forced_here().unwrap_or(cfg!(stencil_shipping)) {
		return;
	}
	let Ok(exe) = std::env::current_exe() else {
		return;
	};
	let mut command = Command::new(exe);
	command
		.args([COMMAND, "send"])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		// Out of the terminal's job control: a shell's Ctrl+C or hangup
		// doesn't end it with the Tern that crashed.
		command.process_group(0);
	}
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt as _;

		use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, DETACHED_PROCESS};
		command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
	}
	let Ok(mut child) = command.spawn() else {
		return;
	};
	// Waited for, so one that ends before a Tern that goes on (a caught
	// panic) leaves no zombie.
	let _ = Builder::new("tern-crash-reap", Qos::Background).spawn(move || child.wait());
}

/// `tern crash-report send`: sends the pending reports when [`allowed`],
/// after any sender already running.
pub fn main() -> ExitCode {
	if std::env::args().nth(2).as_deref() != Some("send") {
		return ExitCode::from(2);
	}
	if allowed()
		&& let Some(dir) = stencil_trace::crash::folder()
	{
		send(&dir, true, || None);
	}
	ExitCode::SUCCESS
}

/// Sends up to [`PER_RUN`] reports of `dir`, newest first, to
/// [`service::build_url`], deleting each per [`service::keep`]; stops at the
/// first that stays. One sender runs at a time (`wait`s for one running, or
/// leaves it the reports); `token` is asked once, when there are reports.
fn send(dir: &Path, wait: bool, token: impl FnOnce() -> Option<String>) {
	let Ok(lock) = File::create(dir.join(LOCK)) else {
		return;
	};
	let locked = if wait {
		lock.lock().is_ok()
	} else {
		lock.try_lock().is_ok()
	};
	if !locked {
		return;
	}
	let reports = uploadable(dir);
	if reports.is_empty() {
		return;
	}
	let token = token();
	let url = format!("{}/api/products/{PRODUCT}/crashes", service::build_url());
	let agent = service::http_agent(Some(API_TIMEOUT));
	for (path, json) in reports {
		let status = upload(&agent, &url, token.as_deref(), &json);
		let name = path.file_name().unwrap_or_default();
		if service::keep(status) {
			tracing::info!(report = %name.display(), status, "crash report not sent; kept for later");
			break;
		}
		tracing::info!(report = %name.display(), status, "crash report sent");
		remove_report(&path);
	}
}

/// Reads up to one batch of eligible reports, newest first. Clears old QA
/// files even if real reports fill the batch or the network is unreachable.
fn uploadable(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
	#[derive(serde::Deserialize)]
	struct Origin<'a> {
		process: Option<&'a str>,
		#[serde(borrow)]
		message: Cow<'a, str>,
	}

	let mut reports = Vec::new();
	for path in stencil_trace::crash::pending(dir).into_iter().rev() {
		if fs::metadata(&path).is_ok_and(|meta| meta.len() <= MAX_FILE)
			&& let Ok(json) = fs::read(&path)
			&& let Ok(origin) = serde_json::from_slice::<Origin<'_>>(&json)
			&& !origin.process.is_some_and(qa_role)
			// Old live harness injections are indistinguishable by role.
			&& origin.message != "Developer-triggered pane crash"
		{
			if reports.len() < PER_RUN {
				reports.push((path, json));
			}
		} else {
			remove_report(&path);
		}
	}
	reports
}

fn remove_report(path: &Path) {
	if let Err(e) = fs::remove_file(path) {
		tracing::warn!(report = %path.display(), error = %e, "cannot delete a crash report");
	}
}

/// Posts `json` gzipped: the build service's status, `None` when unreachable.
fn upload(agent: &ureq::Agent, url: &str, token: Option<&str>, json: &[u8]) -> Option<u16> {
	let Ok(body) = gzip(json) else {
		return Some(413);
	};
	let mut request = agent
		.post(url)
		.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
		.header("Content-Encoding", "gzip")
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON);
	if let Some(token) = token {
		request = request.header("Authorization", &format!("Bearer {token}"));
	}
	match request.send(&body[..]) {
		Ok(response) => Some(response.status().as_u16()),
		Err(e) => {
			tracing::debug!(error = %e, "cannot reach the build service");
			None
		},
	}
}

/// `bytes` gzipped.
fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
	let mut encoder = flate2::write::GzEncoder::new(
		Vec::with_capacity(bytes.len() / 4),
		flate2::Compression::default(),
	);
	encoder.write_all(bytes)?;
	encoder.finish()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn queued_qa_panics_do_not_crowd_out_real_crash_reports() {
		let tmp = tempfile::tempdir().unwrap();
		let queued = |ms, process, message| {
			let path = tmp.path().join(format!("{ms}-1.json"));
			let json = serde_json::json!({ "process": process, "message": message });
			fs::write(&path, json.to_string()).unwrap();
			path
		};
		let real = queued(20, "tern-daemon", "genuine panic\nwith details");
		let qa = [
			queued(1, "tern-shot", "old QA panic"),
			queued(2, "tern", "Developer-triggered pane crash"),
			queued(3, "tern-shot", "uncaught QA panic"),
			queued(4, "tern-serve", "uncaught QA panic"),
			queued(5, "tern-audit", "uncaught QA panic"),
			queued(6, "tern-shot", "multiline\nQA panic"),
		];

		for ms in 11..11 + PER_RUN {
			queued(ms, "tern", "real panic");
		}
		let mut uploads = uploadable(tmp.path()).into_iter();
		let (path, bytes) = uploads.next().expect("real report is eligible");
		assert_eq!(path, real);
		assert_eq!(
			serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["message"],
			"genuine panic\nwith details",
		);
		assert_eq!(uploads.count(), PER_RUN - 1);
		assert!(qa.iter().all(|file| !file.exists()));
		assert!(tmp.path().join("11-1.json").is_file(), "the next real report stays queued");
		assert!(real.is_file());
	}
}

//! User reports: what someone using Tern sends the Tern team from the
//! palette (`view::report` is the window's side).
//!
//! Report performance issue records a profile of Tern while the user shows
//! what is slow; Report issue or feature request… takes their words and,
//! optionally, a screenshot of the window. Either becomes a [`Draft`], which
//! [`file`] (on a worker) writes into a folder of its own under
//! `<logs>/reports/` ([`folder`]): `report.json` (the build service's
//! `report` part), `trace.json.gz` and `screenshot.png`. The folder keeps
//! the newest [`KEEP`] reports.
//!
//! A shipped build sends it too ([`sends`]): `POST
//! {build_url}/api/products/tern/reports`, `multipart/form-data` with those
//! three parts, with the account's access token when it has one (a phone,
//! where nobody signs in, sends without). The build
//! service refuses a report with any part over its cap (413), so a report is
//! saved within them: the user's words cut at [`MAX_MESSAGE`], the log's
//! newest lines as many as fit [`MAX_FIELDS`] ([`fields`]), the screenshot
//! halved until it fits [`MAX_SCREENSHOT`] ([`screenshot_png`]); a profile
//! over [`MAX_TRACE`] stays in the folder but does not go. Until the
//! build service takes the report, or answers that it never will (400, 404,
//! 413), its folder holds a `pending` mark; then a `receipt.json` (status
//! and id) takes its place. A report the build service could not take now
//! (408, 429, 5xx, no network) goes again shortly after a later window
//! starts ([`start`]). A development build only saves: the window offers to
//! show the folder and, for a performance report, to start an agent on it in
//! the checkout ([`fix_prompt`]). `TERN_REPORTS=1` sends from any build, `=0`
//! from none.

use std::{
	fs::{self, File},
	io::{self, BufWriter, Read as _, Write as _},
	path::{Path, PathBuf},
	sync::atomic::{AtomicBool, Ordering},
	time::Duration,
};

use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use stencil_encoding::hex;
use stencil_thread::{Builder, Qos};
use stencil_trace::crash::Snapshot;

use crate::{daemon::open::Topic, service};

#[cfg(desktop)]
pub mod cli;

/// `0` never sends, `1` always does (a development build too).
pub const ENV: &str = "TERN_REPORTS";

/// The reports' folder inside the logs folder.
const DIR: &str = "reports";
/// A report's fields: the build service's `report` part.
const REPORT: &str = "report.json";
/// A performance report's profile, gzipped: the `trace` part.
const TRACE: &str = "trace.json.gz";
/// The window as it showed: the `screenshot` part.
const SCREENSHOT: &str = "screenshot.png";
/// In a report's folder while it waits to be sent.
const PENDING: &str = "pending";
/// In a report's folder once the build service answered for good.
const RECEIPT: &str = "receipt.json";
/// The lock file in the reports' folder: one sender at a time.
const LOCK: &str = "send.lock";
/// Reports the folder keeps; a new one deletes the oldest past it.
const KEEP: usize = 10;
/// Pending reports one launch sends at most.
const PER_RUN: usize = 3;
/// How long after a window starts the pending reports go.
const AFTER_LAUNCH: Duration = Duration::from_secs(30);
/// The budget of one upload: a report of 40 MiB on a slow link.
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(10);
/// How long a sender waits for the account's access token.
pub const TOKEN_WAIT: Duration = Duration::from_secs(15);
/// The most of the log a report carries, newest lines kept.
const MAX_LOG: usize = 192 << 10;
/// The build service's caps (its `apps/build/reports.go`): the `report`
/// part, in bytes.
const MAX_FIELDS: usize = 1 << 20;
/// The `trace` part.
const MAX_TRACE: u64 = 32 << 20;
/// The `screenshot` part.
const MAX_SCREENSHOT: usize = 8 << 20;
/// The largest image file a screenshot is read from.
const MAX_IMAGE: usize = 64 << 20;
/// The most of the user's words the build service keeps; it drops the rest.
pub(crate) const MAX_MESSAGE: usize = 16 << 10;
/// The product the reports are about.
const PRODUCT: &str = "tern";

/// What a report is about: the build service's `kind`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
	/// Tern is slow; a profile of it comes along.
	Performance,
	/// Something went wrong.
	Issue,
	/// Something Tern should do.
	Feature,
}

impl Kind {
	/// Its name on the wire and in its folder's name.
	pub const fn id(self) -> &'static str {
		match self {
			Self::Performance => "performance",
			Self::Issue => "issue",
			Self::Feature => "feature",
		}
	}
}

impl From<Topic> for Kind {
	fn from(topic: Topic) -> Self {
		match topic {
			Topic::Issue => Self::Issue,
			Topic::Feature => Self::Feature,
		}
	}
}

/// The screenshot in the file at `path` ([`decode_image`]).
pub(crate) fn load_image(path: &Path) -> io::Result<stencil_image::Bitmap> {
	let mut bytes = Vec::new();
	File::open(path)?
		.take(MAX_IMAGE as u64 + 1)
		.read_to_end(&mut bytes)?;
	decode_image(&bytes)
}

/// Decode a screenshot once, so the preview and the upload use the same
/// pixels. Never forward the source file's metadata or animation frames.
pub(crate) fn decode_image(bytes: &[u8]) -> io::Result<stencil_image::Bitmap> {
	use stencil_image::{Format, Limits};
	if bytes.len() > MAX_IMAGE {
		return Err(io::Error::other("Screenshot exceeds 64 MiB"));
	}
	let format = Format::sniff(bytes).ok_or_else(|| io::Error::other("Unknown image format"))?;
	let limits = Limits { side: 16_384, pixels: 40_000_000 };
	stencil_image::decode(format, bytes, limits).map_err(io::Error::other)
}

/// A report to [`file`].
pub struct Draft {
	/// What it is about.
	pub kind:       Kind,
	/// The user's words (empty when profiling).
	pub message:    String,
	/// The profile recorded for it (its finished trace file,
	/// [`stencil_trace::profile::Stopping::wait`]) and how long it recorded.
	pub trace:      Option<(PathBuf, Duration)>,
	/// The window as it showed.
	pub screenshot: Option<stencil_image::Bitmap>,
	/// What the window adds to the system's facts (`system`): its size and
	/// look, and for a performance report the frames it drew meanwhile.
	pub facts:      Vec<(&'static str, String)>,
	/// Whether the end of Tern's log comes along (the user may leave it out
	/// of an issue or feature request).
	pub log:        Log,
}

/// Which recent log the user agreed to include.
pub enum Log {
	/// Left out.
	None,
	/// This process's recent lines (a window).
	Window,
	/// The end of the window's log file (`tern report`, which has no window).
	Disk,
}

/// Where a report went ([`file`]).
#[derive(Debug, PartialEq, Eq)]
pub enum Filed {
	/// Saved in this folder; this build does not send ([`sends`]).
	Saved(PathBuf),
	/// Saved in this folder and taken by the build service.
	Sent(PathBuf, Option<String>),
	/// Saved in this folder, not sent now (why): it goes again at a later
	/// launch.
	Later(PathBuf, String),
	/// Saved in this folder; the build service answered this status and
	/// will never take it.
	Refused(PathBuf, u16),
	/// Not even saved: why.
	Lost(String),
}

/// The `report` part: the build service's report fields.
#[derive(Serialize)]
struct Body<'a> {
	/// [`Kind::id`].
	kind:        &'static str,
	/// The user's words.
	#[serde(skip_serializing_if = "str::is_empty")]
	message:     &'a str,
	/// When it was filed, RFC 3339 UTC.
	reported_at: String,
	/// How long the trace recorded.
	#[serde(skip_serializing_if = "Option::is_none")]
	trace_ms:    Option<u32>,
	/// The process: version, target, system, log.
	#[serde(flatten)]
	about:       Snapshot,
}

/// What the build service answered for good, kept in a sent report's
/// folder.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Receipt {
	/// Its status.
	#[serde(default)]
	status: u16,
	/// The report's id there, when it took it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	id:     Option<String>,
}

/// What sending a report came to.
enum Sent {
	/// The build service answered `status` (`id` when it took the report).
	Answered { status: u16, id: Option<String> },
	/// The build service was not reached: why.
	Unreached(String),
	/// The folder holds no report to send any more.
	Unreadable(io::Error),
}

/// Whether this Tern sends its reports: [`ENV`] when set, else whether it
/// is a shipped build.
pub fn sends() -> bool {
	service::forced(std::env::var(ENV).ok().as_deref()).unwrap_or(cfg!(stencil_shipping))
}

/// The reports' folder (`None` without a logs folder).
pub fn folder() -> Option<PathBuf> {
	stencil_trace::log_dir().map(|dir| dir.join(DIR))
}

/// Saves `draft` in a folder of its own and, where this build sends
/// ([`sends`]), sends it with the access token `token` gives, if any. Runs
/// on a worker: it compresses, encodes and uploads megabytes.
pub fn file(draft: Draft, token: impl FnOnce() -> Option<String>) -> Filed {
	let _span = tracing::debug_span!("report_file", kind = draft.kind.id()).entered();
	let Some(root) = folder() else {
		return Filed::Lost(
			stencil_i18n::tr!("cli.report.tern_keeps_no_logs_on_this_machine").into_owned(),
		);
	};
	let dir = match save(&root, draft) {
		Ok(dir) => dir,
		Err(e) => {
			tracing::warn!(error = %e, "cannot save a report");
			return Filed::Lost(e.to_string());
		},
	};
	prune(&root, KEEP);
	if !sends() {
		tracing::info!(dir = %dir.display(), "report saved");
		return Filed::Saved(dir);
	}
	// Marked under the lock, so a launch's sender never takes it too.
	let lock = File::create(root.join(LOCK)).and_then(|lock| lock.lock().map(|()| lock));
	if let Err(e) = File::create(dir.join(PENDING)) {
		tracing::warn!(error = %e, "cannot mark a report pending");
	}
	if let Err(e) = lock {
		return Filed::Later(dir, e.to_string());
	}
	let agent = service::http_agent(Some(UPLOAD_TIMEOUT));
	let sent = deliver(&agent, &url(), token().as_deref(), &dir);
	settle(dir, sent)
}

/// Sends the pending reports shortly after a window starts, once a process,
/// on a thread of its own; `token` gets the account's access token for them,
/// if any.
pub fn start(token: impl FnOnce() -> Option<String> + Send + 'static) {
	static STARTED: AtomicBool = AtomicBool::new(false);
	if STARTED.swap(true, Ordering::Relaxed) {
		return;
	}
	let spawned = Builder::new("tern-report-send", Qos::Utility).spawn(move || {
		std::thread::sleep(AFTER_LAUNCH);
		if !sends() {
			return;
		}
		if let Some(root) = folder() {
			send_pending(&root, token);
		}
	});
	if let Err(e) = spawned {
		tracing::warn!(error = %e, "cannot start the report sender");
	}
}

/// The first prompt of the agent Fix it starts on the performance report
/// saved in `dir` (a development build's toast, `view::report`), working
/// in Tern's checkout.
#[cfg(desktop)]
pub fn fix_prompt(dir: &Path) -> String {
	format!(
		"Tern was slow while I recorded a performance report, saved in {dir}: {TRACE} is a gzipped \
		 Chrome trace of Tern over that time (every thread's spans and events, as ui.perfetto.dev \
		 reads them), and {REPORT} holds the build, the system, the window, the frames it drew \
		 meanwhile and the end of Tern's log. Find what made Tern slow and fix it in this checkout, \
		 then tell me what it was and what you changed.",
		dir = dir.display(),
	)
}

/// The build service's report intake.
fn url() -> String {
	format!("{}/api/products/{PRODUCT}/reports", service::build_url())
}

/// Writes `draft` into a new folder of `root` (`<time>-<kind>`), its
/// fields last so a folder without them holds no report: the folder.
fn save(root: &Path, draft: Draft) -> io::Result<PathBuf> {
	fs::create_dir_all(root)?;
	let stamp = jiff::Zoned::now().strftime("%Y%m%d-%H%M%S").to_string();
	let kind = draft.kind.id();
	let mut dir = root.join(format!("{stamp}-{kind}"));
	let mut n = 1;
	loop {
		match fs::create_dir(&dir) {
			Ok(()) => break,
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => {
				n += 1;
				dir = root.join(format!("{stamp}-{kind}-{n}"));
			},
			Err(e) => return Err(e),
		}
	}
	let written = write(&dir, &draft);
	if let Err(e) = written {
		let _ = fs::remove_dir_all(&dir);
		return Err(e);
	}
	// The report holds the profile now.
	if let Some((trace, _)) = &draft.trace {
		let _ = fs::remove_file(trace);
	}
	Ok(dir)
}

/// Writes `draft`'s files into `dir`.
fn write(dir: &Path, draft: &Draft) -> io::Result<()> {
	if let Some((trace, _)) = &draft.trace {
		let mut input = File::open(trace)?;
		let mut out =
			GzEncoder::new(BufWriter::new(File::create(dir.join(TRACE))?), Compression::default());
		io::copy(&mut input, &mut out)?;
		out.finish()?.flush()?;
	}
	if let Some(shot) = &draft.screenshot {
		fs::write(dir.join(SCREENSHOT), screenshot_png(shot)?)?;
	}
	let mut about = stencil_trace::crash::snapshot(if matches!(draft.log, Log::Window) {
		MAX_LOG
	} else {
		0
	});
	if matches!(draft.log, Log::Disk) {
		about.log = stencil_trace::log_dir()
			.and_then(|root| stencil_trace::crash::log_tail(&root.join("tern.log"), MAX_LOG).ok())
			.filter(|text| !text.is_empty());
	}
	for (key, value) in &draft.facts {
		about.system.insert((*key).to_owned(), value.clone());
	}
	let message = draft.message.trim();
	let body = Body {
		kind: draft.kind.id(),
		message: &message[..message.floor_char_boundary(MAX_MESSAGE)],
		reported_at: jiff::Timestamp::now().to_string(),
		trace_ms: draft
			.trace
			.as_ref()
			.map(|(_, took)| u32::try_from(took.as_millis()).unwrap_or(u32::MAX)),
		about,
	};
	fs::write(dir.join(REPORT), fields(body)?)
}

/// `body` as the `report` part, within [`MAX_FIELDS`]: when its JSON is
/// over, the log loses its oldest lines (escaped, a log byte takes at least
/// one) until it fits.
fn fields(mut body: Body<'_>) -> io::Result<Vec<u8>> {
	loop {
		let json = serde_json::to_vec_pretty(&body).map_err(io::Error::other)?;
		let Some(over) = json.len().checked_sub(MAX_FIELDS).filter(|&over| over > 0) else {
			return Ok(json);
		};
		let Some(log) = body.about.log.as_mut() else {
			return Err(io::Error::other(format!(
				"the report's fields are {} bytes, over the build service's {MAX_FIELDS}",
				json.len()
			)));
		};
		let max = log.len().saturating_sub(over);
		keep_tail(log, max);
		if log.is_empty() {
			body.about.log = None;
		}
	}
}

/// Cuts `log` to its newest `max` bytes as the build service cuts a log:
/// at a character boundary, and without the partial line there when a
/// newer line follows it.
fn keep_tail(log: &mut String, max: usize) {
	let Some(cut) = log.len().checked_sub(max).filter(|&cut| cut > 0) else {
		return;
	};
	let cut = log.ceil_char_boundary(cut);
	let start = match log[cut..].find('\n') {
		Some(i) if log.as_bytes()[cut - 1] != b'\n' && cut + i + 1 < log.len() => cut + i + 1,
		_ => cut,
	};
	log.drain(..start);
}

/// `shot` as PNG within [`MAX_SCREENSHOT`]: halved until it fits.
pub(crate) fn screenshot_png(shot: &stencil_image::Bitmap) -> io::Result<Vec<u8>> {
	let mut png = Vec::new();
	stencil_image::encode_png(shot.width, shot.height, &shot.pixels, &mut png)?;
	let mut small: Option<stencil_image::Bitmap> = None;
	while png.len() > MAX_SCREENSHOT {
		let half = stencil_image::halve_premul(small.as_ref().unwrap_or(shot)).unpremultiply();
		png.clear();
		stencil_image::encode_png(half.width, half.height, &half.pixels, &mut png)?;
		small = Some(half);
	}
	Ok(png)
}

/// The report folders in `root`, oldest first.
fn reports(root: &Path) -> Vec<PathBuf> {
	let Ok(entries) = fs::read_dir(root) else {
		return Vec::new();
	};
	let mut dirs: Vec<PathBuf> = entries
		.filter_map(Result::ok)
		.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
		.map(|entry| entry.path())
		.collect();
	// `<time>-<kind>` names sort by time.
	dirs.sort_unstable();
	dirs
}

/// The reports in `root` waiting to be sent, oldest first.
fn pending(root: &Path) -> Vec<PathBuf> {
	reports(root)
		.into_iter()
		.filter(|dir| dir.join(PENDING).exists())
		.collect()
}

/// Deletes the oldest reports in `root` past `keep`.
fn prune(root: &Path, keep: usize) {
	let dirs = reports(root);
	for dir in &dirs[..dirs.len().saturating_sub(keep)] {
		if let Err(e) = fs::remove_dir_all(dir) {
			tracing::warn!(dir = %dir.display(), error = %e, "cannot delete an old report");
		}
	}
}

/// Sends up to [`PER_RUN`] pending reports of `root`, newest first,
/// stopping at the first that stays ([`service::keep`]). Leaves them to a
/// sender already running; `token` is asked once, when there are reports.
fn send_pending(root: &Path, token: impl FnOnce() -> Option<String>) {
	let Ok(lock) = File::create(root.join(LOCK)) else {
		return;
	};
	if lock.try_lock().is_err() {
		return;
	}
	let mut reports = pending(root);
	if reports.is_empty() {
		return;
	}
	reports.reverse();
	let token = token();
	let url = url();
	let agent = service::http_agent(Some(UPLOAD_TIMEOUT));
	for dir in reports.into_iter().take(PER_RUN) {
		let sent = deliver(&agent, &url, token.as_deref(), &dir);
		if matches!(settle(dir, sent), Filed::Later(..)) {
			break;
		}
	}
}

/// Posts the report in `dir` to `url`.
fn deliver(agent: &ureq::Agent, url: &str, token: Option<&str>, dir: &Path) -> Sent {
	let (content_type, body) = match form(dir) {
		Ok(form) => form.finish(),
		Err(e) => return Sent::Unreadable(e),
	};
	let mut request = agent
		.post(url)
		.header("Content-Type", &content_type)
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON);
	if let Some(token) = token {
		request = request.header("Authorization", &format!("Bearer {token}"));
	}
	match request.send(&body[..]) {
		Ok(mut response) => {
			let status = response.status().as_u16();
			let id = response
				.body_mut()
				.read_to_vec()
				.ok()
				.and_then(|body| serde_json::from_slice::<Receipt>(&body).ok())
				.and_then(|receipt| receipt.id);
			Sent::Answered { status, id }
		},
		Err(e) => Sent::Unreached(e.to_string()),
	}
}

/// The report in `dir` as the build service's form: its fields, then its
/// profile and screenshot when it has them within the build service's caps.
fn form(dir: &Path) -> io::Result<Form> {
	let mut form = Form::new()?;
	let report = &dir.join(REPORT);
	if !form.file("report", stencil_filetype::mime::APPLICATION_JSON, report, MAX_FIELDS as u64)? {
		return Err(io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("cli.report.the_report_has_no_fields").into_owned(),
		));
	}
	let trace = &dir.join(TRACE);
	form.file("trace", stencil_filetype::mime::APPLICATION_GZIP, trace, MAX_TRACE)?;
	let screenshot = &dir.join(SCREENSHOT);
	form.file("screenshot", stencil_filetype::mime::IMAGE_PNG, screenshot, MAX_SCREENSHOT as u64)?;
	Ok(form)
}

/// Records what came of sending the report in `dir`: once the build
/// service took it or never will, a receipt replaces its pending mark.
fn settle(dir: PathBuf, sent: Sent) -> Filed {
	let name = dir
		.file_name()
		.unwrap_or_default()
		.to_string_lossy()
		.into_owned();
	let (status, id) = match sent {
		Sent::Unreached(why) => {
			tracing::info!(report = %name, error = %why, "report not sent; kept for later");
			return Filed::Later(dir, why);
		},
		Sent::Unreadable(e) => {
			tracing::warn!(report = %name, error = %e, "cannot read a pending report");
			let _ = fs::remove_file(dir.join(PENDING));
			return Filed::Lost(e.to_string());
		},
		Sent::Answered { status, .. } if service::keep(Some(status)) => {
			tracing::info!(report = %name, status, "report not sent; kept for later");
			return Filed::Later(
				dir,
				stencil_i18n::tr!(
					"cli.report.answered",
					value_1 = stencil_i18n::Arg::display(&(service::build_url())),
					status = stencil_i18n::Arg::display(&status),
				),
			);
		},
		Sent::Answered { status, id } => (status, id),
	};
	let receipt = serde_json::to_vec(&Receipt { status, id: id.clone() });
	if let Err(e) = receipt
		.map_err(io::Error::other)
		.and_then(|json| fs::write(dir.join(RECEIPT), json))
	{
		tracing::warn!(report = %name, error = %e, "cannot write a report's receipt");
	}
	let _ = fs::remove_file(dir.join(PENDING));
	if (200..300).contains(&status) {
		tracing::info!(report = %name, id = id.as_deref().unwrap_or_default(), "report sent");
		Filed::Sent(dir, id)
	} else {
		tracing::warn!(report = %name, status, "report refused");
		Filed::Refused(dir, status)
	}
}

/// A `multipart/form-data` body under construction.
struct Form {
	/// The line between parts (without its leading `--`).
	boundary: String,
	/// The parts so far.
	body:     Vec<u8>,
}

impl Form {
	/// An empty form with a random boundary.
	fn new() -> io::Result<Self> {
		let mut bytes = [0; 16];
		getrandom::fill(&mut bytes).map_err(io::Error::other)?;
		Ok(Self::with_boundary(format!("tern-report-{}", hex::encode(&bytes))))
	}

	/// An empty form whose parts `boundary` separates.
	const fn with_boundary(boundary: String) -> Self {
		Self { boundary, body: Vec::new() }
	}

	/// Appends part `name` of type `kind` holding the file at `path`, named
	/// as it is: false when there is no such file, or it is over `max` bytes
	/// (the build service's cap on the part, which would refuse the report).
	fn file(&mut self, name: &str, kind: &str, path: &Path, max: u64) -> io::Result<bool> {
		let mut file = match File::open(path) {
			Ok(file) => file,
			Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
			Err(e) => return Err(e),
		};
		let bytes = file.metadata()?.len();
		if bytes > max {
			tracing::warn!(
				part = name,
				bytes,
				max,
				"report part over the build service's cap; left out"
			);
			return Ok(false);
		}
		let file_name = path.file_name().unwrap_or_default().to_string_lossy();
		write!(
			self.body,
			"--{}\r\nContent-Disposition: form-data; name=\"{name}\"; \
			 filename=\"{file_name}\"\r\nContent-Type: {kind}\r\n\r\n",
			self.boundary
		)?;
		file.read_to_end(&mut self.body)?;
		self.body.extend_from_slice(b"\r\n");
		Ok(true)
	}

	/// The request's `Content-Type` and the finished body.
	fn finish(mut self) -> (String, Vec<u8>) {
		self.body.extend_from_slice(b"--");
		self.body.extend_from_slice(self.boundary.as_bytes());
		self.body.extend_from_slice(b"--\r\n");
		(format!("multipart/form-data; boundary={}", self.boundary), self.body)
	}
}

#[cfg(test)]
mod tests {
	use flate2::read::GzDecoder;

	use super::*;

	/// A performance report of a two-byte trace, saved in `root`.
	fn saved(root: &Path) -> PathBuf {
		let trace = root.join("tern-1.trace.json");
		fs::write(&trace, "[]").unwrap();
		let draft = Draft {
			kind:       Kind::Performance,
			message:    String::new(),
			trace:      Some((trace, Duration::from_secs(20))),
			screenshot: None,
			log:        Log::Window,
			facts:      vec![("frames", String::from("1200"))],
		};
		save(&root.join(DIR), draft).unwrap()
	}

	#[test]
	fn a_saved_report_holds_its_fields_and_takes_the_profile() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = saved(tmp.path());
		let fields: serde_json::Value =
			serde_json::from_slice(&fs::read(dir.join(REPORT)).unwrap()).unwrap();
		assert_eq!(fields["kind"], "performance");
		assert_eq!(fields["trace_ms"], 20_000);
		assert_eq!(fields["system"]["frames"], "1200", "the window's facts join the system's");
		assert!(fields.get("message").is_none(), "no words, no message");
		assert!(fields["reported_at"].as_str().unwrap().ends_with('Z'));
		let mut trace = String::new();
		GzDecoder::new(File::open(dir.join(TRACE)).unwrap())
			.read_to_string(&mut trace)
			.unwrap();
		assert_eq!(trace, "[]");
		assert!(!tmp.path().join("tern-1.trace.json").exists(), "moved into the report");
	}

	#[test]
	fn a_report_stays_pending_until_the_build_service_answers_for_good() {
		let tmp = tempfile::tempdir().unwrap();
		let root = tmp.path().join(DIR);
		let dir = saved(tmp.path());
		File::create(dir.join(PENDING)).unwrap();
		for sent in
			[Sent::Unreached(String::from("offline")), Sent::Answered { status: 503, id: None }]
		{
			assert!(matches!(settle(dir.clone(), sent), Filed::Later(..)));
			assert_eq!(pending(&root), std::slice::from_ref(&dir));
		}
		let filed = settle(dir.clone(), Sent::Answered { status: 202, id: Some("ab12".into()) });
		assert_eq!(filed, Filed::Sent(dir.clone(), Some("ab12".into())));
		assert!(pending(&root).is_empty());
		let receipt: Receipt = serde_json::from_slice(&fs::read(dir.join(RECEIPT)).unwrap()).unwrap();
		assert_eq!(receipt, Receipt { status: 202, id: Some("ab12".into()) });
	}

	#[test]
	fn a_long_log_keeps_its_newest_whole_lines_within_the_fields_cap() {
		let line = "x".repeat(99) + "\n";
		let log = line.repeat(MAX_FIELDS / 50);
		let body = Body {
			kind:        Kind::Issue.id(),
			message:     "words",
			reported_at: String::from("2026-12-15T00:00:00Z"),
			trace_ms:    None,
			about:       Snapshot { log: Some(log.clone()), ..Snapshot::default() },
		};
		let json = fields(body).unwrap();
		assert!(json.len() <= MAX_FIELDS, "{} bytes", json.len());
		let fields: serde_json::Value = serde_json::from_slice(&json).unwrap();
		let kept = fields["log"].as_str().unwrap();
		// JSON escapes every newline, so the kept log sits a little under the
		// cap.
		assert!(kept.len() > MAX_FIELDS * 9 / 10, "as much as fits: {}", kept.len());
		assert!(log.ends_with(kept), "the newest lines");
		assert!(kept.starts_with(&line), "from a line's start");
		assert_eq!(fields["message"], "words");
	}

	#[test]
	fn a_log_cut_inside_its_newest_line_keeps_that_line_s_end() {
		let mut log = String::from("old line\nnewest é line");
		keep_tail(&mut log, 6);
		assert_eq!(log, " line", "past the cut é; no newer line follows, so the partial one stays");
		let mut log = String::from("old line\nmid line\nnew\n");
		keep_tail(&mut log, 6);
		assert_eq!(log, "new\n", "the partial line goes when a newer one follows");
		let mut log = String::from("é");
		keep_tail(&mut log, 1);
		assert_eq!(log, "", "never inside a character");
	}

	#[test]
	fn the_folder_keeps_the_newest_reports() {
		let tmp = tempfile::tempdir().unwrap();
		for i in 0..KEEP + 2 {
			fs::create_dir_all(tmp.path().join(format!("20261125-1200{i:02}-issue"))).unwrap();
		}
		prune(tmp.path(), KEEP);
		let kept = reports(tmp.path());
		assert_eq!(kept.len(), KEEP);
		assert!(kept[0].ends_with("20261125-120002-issue"), "the two oldest went: {kept:?}");
	}

	#[test]
	fn the_form_is_multipart_with_the_parts_present() {
		let tmp = tempfile::tempdir().unwrap();
		fs::write(tmp.path().join(REPORT), "{}").unwrap();
		fs::write(tmp.path().join(SCREENSHOT), "png").unwrap();
		fs::write(tmp.path().join(TRACE), "too big").unwrap();
		let mut form = Form::with_boundary(String::from("b"));
		assert!(
			form
				.file("report", "application/json", &tmp.path().join(REPORT), 2)
				.unwrap()
		);
		assert!(
			!form
				.file("trace", "application/gzip", &tmp.path().join(TRACE), 3)
				.unwrap(),
			"a part over its cap stays out"
		);
		assert!(
			!form
				.file("trace", "application/gzip", &tmp.path().join("missing"), 3)
				.unwrap()
		);
		assert!(
			form
				.file("screenshot", "image/png", &tmp.path().join(SCREENSHOT), 3)
				.unwrap()
		);
		let (kind, body) = form.finish();
		assert_eq!(kind, "multipart/form-data; boundary=b");
		assert_eq!(
			String::from_utf8(body).unwrap(),
			"--b\r\nContent-Disposition: form-data; name=\"report\"; \
			 filename=\"report.json\"\r\nContent-Type: \
			 application/json\r\n\r\n{}\r\n--b\r\nContent-Disposition: form-data; \
			 name=\"screenshot\"; filename=\"screenshot.png\"\r\nContent-Type: \
			 image/png\r\n\r\npng\r\n--b--\r\n"
		);
	}
}

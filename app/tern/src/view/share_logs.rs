//! Share logs…: Open logs and app state on a device that runs no shells of
//! its own (iOS, Android).
//!
//! There this device's files have nowhere to open: its own session shows the
//! welcome instead of panes ([`super::phone::greets`]). The window's log goes
//! to the system's share sheet instead, as copies made off the UI thread, so
//! the live log can grow and rotate while the sheet is up. The copies leave
//! out the addresses of links ([`strip_links`]).

use std::{
	borrow::Cow,
	fs::{self, File},
	io::{self, BufRead, BufReader, BufWriter, Read, Take, Write},
	path::{Path, PathBuf},
};

use stencil_code::work::{self, Budget, Handle, Task};
use stencil_ui::gfx::Rect;
use stencil_window::ShareData;

use super::{Tern, file};

/// The window's log and the one before it: right after a rotation the
/// current one holds next to nothing.
const LOGS: [&str; 2] = ["tern.log", "tern.1.log"];

/// The share under way (a field of the window).
#[derive(Default)]
pub struct ShareLogs {
	/// The copies being made.
	copying: Option<Handle<Result<Vec<PathBuf>, String>>>,
	/// The share sheet has them, once this many answers to earlier shares
	/// came.
	shown:   Option<usize>,
}

/// Copies the logs in `dir` and shows the share sheet once they are written
/// ([`tick`]).
///
/// Does nothing while a sheet offers the copies, which a second share would
/// write anew under it. An iOS sheet can close without an answer
/// ([`finished`]), so there an earlier share holds nothing up.
pub fn start(app: &mut Tern, dir: PathBuf) {
	let offered = !cfg!(target_os = "ios") && app.share_logs.shown.is_some();
	if offered || app.share_logs.copying.is_some() {
		return;
	}
	app.share_logs.shown = None;
	let task = CopyLogs { from: dir, to: folder(), open: None, copies: Vec::new() };
	app.share_logs.copying = Some(work::spawn(task, file::editor_host::waker(app)));
	app.render();
}

/// Shows the share sheet once the copies are written, or why they could not
/// be. True while they are being made.
pub fn tick(app: &mut Tern) -> bool {
	let Some(copying) = &app.share_logs.copying else {
		return false;
	};
	let mut copied = None;
	if !copying.drain(|result| copied = Some(result)) && copied.is_none() {
		return true;
	}
	app.share_logs.copying = None;
	match copied {
		Some(Ok(files)) => {
			// No control stays to point at (the search closed): an iPad's
			// popover points at the window's middle.
			let window = app.ui.viewport;
			let anchor = Rect::new(window.w / 2.0, window.h / 2.0, 1.0, 1.0);
			let earlier = app
				.system
				.share(ShareData { files, ..ShareData::default() }, anchor);
			app.share_logs.shown = Some(earlier);
		},
		Some(Err(why)) => {
			tracing::warn!(error = %why, "cannot copy the logs to share");
			stencil_kit::toast_level(
				&mut app.ui,
				stencil_kit::ToastLevel::Error,
				&stencil_i18n::tr!("core.command_feedback.could_not_share_the_logs"),
				&why,
			);
		},
		None => {},
	}
	app.render();
	false
}

/// A share sheet closed (`picked`: with a target chosen) or never showed: if
/// it offered the copies, they go.
///
/// Android's sheet closes as the target opens, before it read them: there
/// they stay until the next share or launch.
pub fn finished(app: &mut Tern, picked: bool) {
	match &mut app.share_logs.shown {
		None => return,
		// The answer to another share, which this one replaced.
		Some(earlier @ 1..) => {
			*earlier -= 1;
			return;
		},
		shown => *shown = None,
	}
	if !(picked && cfg!(target_os = "android")) {
		clear();
	}
}

/// Deletes the copies an earlier share left.
pub fn clear() {
	if let Err(error) = remove(&folder()) {
		tracing::warn!(%error, "cannot delete the shared log copies");
	}
}

/// Where the copies go.
fn folder() -> PathBuf {
	crate::session::scratch_dir().join("tern-share-logs")
}

/// Deletes folder `dir`, which may not exist.
fn remove(dir: &Path) -> io::Result<()> {
	match fs::remove_dir_all(dir) {
		Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
		_ => Ok(()),
	}
}

/// One log being copied.
struct Copy {
	/// The log, as long as it was when opened.
	from: Take<BufReader<File>>,
	/// Its copy.
	to:   BufWriter<File>,
}

/// Copies the logs line by line.
struct CopyLogs {
	/// The log folder.
	from:   PathBuf,
	/// The copies' folder.
	to:     PathBuf,
	/// The logs still to copy, the next one last (`None` before the first
	/// slice opened them).
	open:   Option<Vec<Copy>>,
	/// The copies.
	copies: Vec<PathBuf>,
}

impl CopyLogs {
	/// Opens every log at once, the current one first: a rotation in between
	/// repeats lines rather than losing them.
	fn open(&mut self) -> io::Result<Vec<Copy>> {
		stencil_trace::flush();
		remove(&self.to)?;
		fs::create_dir_all(&self.to)?;
		let mut open = Vec::with_capacity(LOGS.len());
		for name in LOGS {
			let log = match File::open(self.from.join(name)) {
				Ok(log) => log,
				Err(error) if !open.is_empty() && error.kind() == io::ErrorKind::NotFound => break,
				Err(error) => return Err(error),
			};
			let len = log.metadata()?.len();
			let copy = self.to.join(name);
			open.push(Copy {
				from: BufReader::new(log).take(len),
				to:   BufWriter::new(File::create(&copy)?),
			});
			self.copies.push(copy);
		}
		Ok(open)
	}

	/// Copies until done (true) or the slice is over.
	fn copy(&mut self, budget: &Budget) -> io::Result<bool> {
		let mut open = match self.open.take() {
			Some(open) => open,
			None => self.open()?,
		};
		let mut line = Vec::new();
		while let Some(log) = open.last_mut() {
			line.clear();
			if log.from.read_until(b'\n', &mut line)? == 0 {
				log.to.flush()?;
				open.pop();
				continue;
			}
			log.to
				.write_all(strip_links(&String::from_utf8_lossy(&line)).as_bytes())?;
			if budget.over() {
				self.open = Some(open);
				return Ok(false);
			}
		}
		Ok(true)
	}
}

impl Task for CopyLogs {
	type Out = Result<Vec<PathBuf>, String>;

	fn run(&mut self, budget: &Budget, out: &mut Vec<Self::Out>) -> bool {
		match self.copy(budget) {
			Ok(false) => return false,
			Ok(true) => out.push(Ok(std::mem::take(&mut self.copies))),
			Err(error) => {
				// A full disk gets back what the copies took.
				let _ = remove(&self.to);
				out.push(Err(error.to_string()));
			},
		}
		true
	}
}

/// `line` with each link cut to its scheme and host (`https://example.com`),
/// a plugin's (`tern-<plugin>:`) to its scheme.
fn strip_links(line: &str) -> Cow<'_, str> {
	let mut out = String::new();
	let mut copied = 0;
	let mut at = 0;
	while let Some(found) = line[at..].find(':') {
		let colon = at + found;
		at = colon + 1;
		let scheme = line[copied..colon]
			.bytes()
			.rev()
			.take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
			.count();
		let start = colon - scheme;
		let rest = &line[at..];
		let host = scheme > 0 && rest.starts_with("//");
		if !host && !super::plugin_scheme(&line[start..at]) {
			continue;
		}
		let end = link_end(rest, line[..start].chars().next_back());
		let kept = if host { 2 + host_end(&rest[2..end]) } else { 0 };
		out.push_str(&line[copied..at + kept]);
		at += end;
		copied = at;
	}
	if copied == 0 {
		return Cow::Borrowed(line);
	}
	out.push_str(&line[copied..]);
	Cow::Owned(out)
}

/// Where the link `rest` goes on with ends: at the quote closing the one
/// `before` it, else at a space, `"`, `<` or `>`.
fn link_end(rest: &str, before: Option<char>) -> usize {
	let quote = before.filter(|c| matches!(c, '"' | '\'' | '`'));
	let mut escaped = false;
	rest
		.find(|c: char| match quote {
			_ if c == '\n' => true,
			Some(_) if escaped => {
				escaped = false;
				false
			},
			Some(quote) => {
				escaped = c == '\\';
				c == quote
			},
			None => c.is_whitespace() || matches!(c, '"' | '<' | '>'),
		})
		.unwrap_or(rest.len())
}

/// Where the host ends in `link`, a link past its `://`; 0 when the link
/// names a user before it, whose part would have to stay.
fn host_end(link: &str) -> usize {
	let authority = &link[..link.find(['/', '?', '#', '\\']).unwrap_or(link.len())];
	if authority.contains('@') {
		return 0;
	}
	if authority.starts_with('[') {
		return authority.find(']').map_or(0, |at| at + 1);
	}
	authority.find(':').unwrap_or(authority.len())
}

#[cfg(test)]
mod tests {
	use super::strip_links;

	#[test]
	fn links_keep_only_their_scheme_and_host() {
		for (line, stripped) in [
			(
				"INFO tern::view::record: uploaded pane=3 url=https://live.omp.sh/c/AbCdEf12\n",
				"INFO tern::view::record: uploaded pane=3 url=https://live.omp.sh\n",
			),
			(
				"INFO tern::view: dropped url=\"tern-notes:open/a b?key=\\\"s3\\\" x\" id=4\n",
				"INFO tern::view: dropped url=\"tern-notes:\" id=4\n",
			),
			("a https://[::1]:80/x?y b http://h:8080/z", "a https://[::1] b http://h"),
			("ssh://me:secret@example.com/x failed", "ssh:// failed"),
			("tern-notes://open?key=1", "tern-notes://open"),
		] {
			assert_eq!(strip_links(line), stripped);
		}
	}

	#[test]
	fn lines_without_links_stay_as_they_are() {
		for line in [
			"2026-12-24T07:04:08.123+01:00 INFO tern::session: host=2 addr=10.0.0.4:7681 up\n",
			"WARN main tern-daemon: path=/a//b: No such file or directory\n",
			"Größe: 3 // größer: ja",
		] {
			assert_eq!(strip_links(line), line);
		}
	}
}

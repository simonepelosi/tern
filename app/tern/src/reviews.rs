//! What reviews (`view::git::review`) remember per repository across
//! restarts: the comments written on files or their lines, and the files
//! marked reviewed. Comments on a rendered document (`view::file::comments`)
//! are kept the same way, the document standing in for the repository.
//!
//! One JSON file per repository in `reviews/` beside `settings.json`, named
//! by a hash of the host's identity and the worktree root. A repository's
//! file is read when a review of it opens ([`Reviews::open`], again on
//! every opening: another window may have written it since) and written
//! whole after every change, atomically (temp file, then rename) and off
//! the UI thread: one shared writer serializes every window's saves,
//! coalescing queued ones for the same file; quitting drains it
//! ([`finish`]). A repository left with nothing loses its file. Headless
//! sessions keep everything in memory.
//!
//! Both belong to what the review read ([`Source`]): the working tree, a
//! branch (by name, so they stay as it gains commits), a commit or a range.
//! A comment sits on lines `start..=end` of one side of a file's diff (the
//! new side, or the old one for removed lines) and remembers the text of
//! its last line, so it finds that line again after edits above it moved
//! it ([`Lines::locate`]). A reviewed mark is on one change of a file
//! ([`Part`]: a working-tree side's, or a source's) and holds its stamp
//! when marked (`WorkingFile::stamp`, `FileChange::stamp`): once the change
//! is another, the mark goes ([`Notes::prune`]).

use std::{collections::HashMap, ops::Range, path::PathBuf};

use serde::{Deserialize, Serialize};
use stencil_git::{
	model::{Oid, ReviewSource, Scope},
	repos::Place,
};
use stencil_math::Rect;
use stencil_textbuf::Rope;

/// The file format's version.
const VERSION: u32 = 1;
/// How many lines away from where it was a comment's line is looked for
/// ([`Lines::locate`]).
const REACH: u32 = 2000;

/// The side of a diff a comment's lines are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
	/// The old side: removed lines.
	Old,
	/// The new side: added and unchanged lines.
	New,
}

/// A comment on a file, optionally anchored to a range of lines.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Comment {
	/// Its id in its repository.
	pub id:     u64,
	/// What the review it was written in read.
	#[serde(default)]
	pub source: Source,
	/// The file (repository-relative).
	pub path:   String,
	/// No range means the whole file. Keep existing line notes flat on disk.
	#[serde(flatten)]
	pub lines:  Option<Lines>,
	/// What it says.
	pub text:   String,
	/// When it was written or last edited (Unix seconds).
	pub at:     i64,
}

/// A comment on part of a rendered document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Remark {
	/// Its id in its document.
	pub id:   u64,
	/// What it is on.
	pub on:   Passage,
	/// What it says.
	pub text: String,
}

/// The part of a rendered document a [`Remark`] is on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Passage {
	/// Text of a document drawn from its source (rendered Markdown).
	Text {
		/// Its first byte in the source when it was written.
		start: usize,
		/// Its source then, which finds it again after edits
		/// ([`Self::locate`]).
		quote: String,
	},
	/// Part of a PDF's pages.
	Pages {
		/// Where, in page order.
		spans:  Vec<Span>,
		/// Its text (empty for a box around a picture).
		quote:  String,
		/// Whether it is a box drawn on the page rather than selected text.
		region: bool,
		/// The hash of the file's bytes: another version's pages may have it
		/// elsewhere.
		stamp:  u64,
	},
}

/// A rectangle on a PDF page.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Span {
	/// The page (0-based).
	pub page: usize,
	/// The rectangle in PDF page coordinates.
	pub rect: Rect,
}

impl Passage {
	/// Where a [`Self::Text`] passage is in `text` now: at its place while
	/// that still reads its quote, else the nearest place that does. `None`
	/// when none does, and for a PDF's.
	pub fn locate(&self, text: &Rope) -> Option<Range<usize>> {
		/// How far around its place it is looked for before the whole text is.
		const NEAR: usize = 1 << 16;
		let Self::Text { start, quote } = self else {
			return None;
		};
		let len = text.len();
		let within = |from: usize, to: usize| {
			let from = text.floor_char(from.min(len));
			let part = text.text(from..text.floor_char(to.min(len)));
			part
				.match_indices(quote.as_str())
				.map(|(at, _)| from + at)
				.min_by_key(|at| at.abs_diff(*start))
				.map(|at| at..at + quote.len())
		};
		within(*start, start + quote.len())
			.or_else(|| within(start.saturating_sub(NEAR), start + quote.len() + NEAR))
			.or_else(|| within(0, len))
	}
}

/// A line anchor on one side of the diff.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Lines {
	/// The side its lines are on.
	pub side:  Side,
	/// Its first line (1-based).
	pub start: u32,
	/// Its last line (1-based).
	pub end:   u32,
	/// Line `end`'s text when it was written.
	#[serde(default)]
	pub quote: String,
}

impl Lines {
	/// Where its lines are now, given `text(no)`, the text of line `no` on
	/// its side where known: `start..=end` while line `end` still reads its
	/// quote (or is not known), else moved by as many lines as the nearest
	/// line reading it is away; `None` when no known line does (it is
	/// outdated).
	pub fn locate<'a>(&self, text: impl Fn(u32) -> Option<&'a str>) -> Option<(u32, u32)> {
		Self::locate_quote(self.start, self.end, |no| text(no).map(|t| t == self.quote))
	}

	/// Shared by comments and plugin notes. `at` reports a match, a mismatch
	/// or a line outside the known part of the diff.
	pub(crate) fn locate_quote(
		start: u32,
		end: u32,
		at: impl Fn(u32) -> Option<bool>,
	) -> Option<(u32, u32)> {
		if at(end) != Some(false) {
			return Some((start, end));
		}
		for d in 1..=REACH {
			if let Some(next) = end.checked_add(d)
				&& at(next) == Some(true)
			{
				return Some((start + d, next));
			}
			if start > d && at(end - d) == Some(true) {
				return Some((start - d, end - d));
			}
		}
		None
	}

	/// `Line 4` or `Lines 4–9`.
	pub fn lines_label(start: u32, end: u32) -> String {
		if start == end {
			stencil_i18n::tr!("cli.reviews.line", end = stencil_i18n::Arg::display(&end))
		} else {
			stencil_i18n::tr!(
				"cli.reviews.lines",
				start = stencil_i18n::Arg::display(&start),
				end = stencil_i18n::Arg::display(&end),
			)
		}
	}
}

/// What a review reads, as its notes are kept: the working tree, a branch
/// (by name: its notes stay as it gains commits), a commit or a range.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Source {
	/// The working tree's changes.
	#[default]
	Worktree,
	/// A branch against its base (or a pull request's).
	Branch {
		/// The branch.
		name: String,
	},
	/// One commit.
	Commit {
		/// Its id.
		id: Oid,
	},
	/// Commits `oldest` through `newest`.
	Range {
		/// The oldest.
		oldest: Oid,
		/// The newest.
		newest: Oid,
	},
}

impl Source {
	/// What notes key a review reading `source` (`None`: the working tree)
	/// on.
	pub fn of(source: Option<&ReviewSource>) -> Self {
		match source {
			None => Self::Worktree,
			Some(ReviewSource::Branch { tip, .. }) => Self::Branch { name: tip.clone() },
			Some(ReviewSource::Commit(id)) => Self::Commit { id: id.clone() },
			Some(ReviewSource::Range { oldest, newest }) => {
				Self::Range { oldest: oldest.clone(), newest: newest.clone() }
			},
		}
	}
}

/// Which change of a file a reviewed mark is on: a working-tree side's, or
/// what a branch, commit or range holds.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Part {
	/// The unstaged change.
	Unstaged,
	/// The staged change.
	Staged,
	/// What this source (never the working tree) holds.
	Source(Source),
}

impl Part {
	/// The part a review reading `source` (`None`: the working tree) shows
	/// in `scope`: its side of the working tree, else the source's.
	pub fn of(source: Option<&ReviewSource>, scope: &Scope) -> Self {
		match (source, scope) {
			(None, Scope::Staged) => Self::Staged,
			(None, _) => Self::Unstaged,
			(Some(source), _) => Self::Source(Source::of(Some(source))),
		}
	}
}

/// A file marked reviewed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
	/// The file (repository-relative).
	pub path:  String,
	/// Which of its changes.
	pub part:  Part,
	/// The stamp of that change when marked.
	pub stamp: u64,
}

/// One repository's comments and reviewed files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Notes {
	/// Format version.
	#[serde(default)]
	v:            u32,
	/// The host's identity (`local`, or the remote host's).
	#[serde(default)]
	host:         String,
	/// The worktree root there.
	#[serde(default)]
	root:         String,
	/// The next comment's id.
	#[serde(default)]
	next:         u64,
	/// The comments, oldest first.
	#[serde(default)]
	pub comments: Vec<Comment>,
	/// The files marked reviewed.
	#[serde(default)]
	pub read:     Vec<Read>,
	/// The comments on the document itself, when these are a document's
	/// notes, oldest first.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub remarks:  Vec<Remark>,
}

impl Notes {
	/// The comments on file `path` read from `source`, oldest first.
	pub fn on(&self, source: &Source, path: &str) -> impl Iterator<Item = &Comment> {
		self
			.comments
			.iter()
			.filter(move |c| c.source == *source && c.path == path)
	}

	/// Comment `id`.
	pub fn comment(&self, id: u64) -> Option<&Comment> {
		self.comments.iter().find(|c| c.id == id)
	}

	/// Adds `comment` under a new id, which it returns.
	pub fn add(&mut self, mut comment: Comment) -> u64 {
		self.next = self
			.next
			.max(self.comments.iter().map(|c| c.id + 1).max().unwrap_or(0));
		comment.id = self.next;
		self.next += 1;
		self.comments.push(comment);
		self.next - 1
	}

	/// Rewrites comment `id` to `text` at Unix time `at`; false when it
	/// is gone or already says that.
	pub fn edit(&mut self, id: u64, text: &str, at: i64) -> bool {
		let Some(c) = self.comments.iter_mut().find(|c| c.id == id) else {
			return false;
		};
		if c.text == text {
			return false;
		}
		text.clone_into(&mut c.text);
		c.at = at;
		true
	}

	/// Deletes comment `id`; false when it is gone.
	pub fn remove(&mut self, id: u64) -> bool {
		let before = self.comments.len();
		self.comments.retain(|c| c.id != id);
		self.comments.len() != before
	}

	/// Adds a comment saying `text` on part `on` of the document; its id.
	pub fn remark(&mut self, on: Passage, text: String) -> u64 {
		let id = self.remarks.iter().map(|r| r.id + 1).max().unwrap_or(0);
		self.remarks.push(Remark { id, on, text });
		id
	}

	/// Whether `path` is marked reviewed on `part` with its change there
	/// stamped `stamp`.
	pub fn is_read(&self, path: &str, part: &Part, stamp: u64) -> bool {
		self
			.read
			.iter()
			.any(|r| r.path == path && r.part == *part && r.stamp == stamp)
	}

	/// Marks `path` reviewed on `part` with its change there stamped
	/// `stamp`, or (`on` false) not; false when it already was so.
	pub fn set_read(&mut self, path: &str, part: &Part, stamp: u64, on: bool) -> bool {
		if self.is_read(path, part, stamp) == on {
			return false;
		}
		self.read.retain(|r| r.path != path || r.part != *part);
		if on {
			self
				.read
				.push(Read { path: path.to_owned(), part: part.clone(), stamp });
		}
		true
	}

	/// Drops the reviewed marks on `part` whose change is gone or another
	/// one: `stamp(path)` is the stamp of that file's change there now
	/// (`None` without one). Says whether any went.
	pub fn prune(&mut self, part: &Part, stamp: impl Fn(&str) -> Option<u64>) -> bool {
		let before = self.read.len();
		self
			.read
			.retain(|r| r.part != *part || stamp(&r.path) == Some(r.stamp));
		self.read.len() != before
	}

	/// Whether it holds nothing worth a file.
	const fn is_empty(&self) -> bool {
		self.comments.is_empty() && self.read.is_empty() && self.remarks.is_empty()
	}
}

/// Every repository's notes the window has read.
#[derive(Debug, Default)]
pub struct Reviews {
	/// Where the files live (`None`: memory only).
	dir:   Option<PathBuf>,
	/// Notes by repository.
	repos: HashMap<Place, Notes>,
	/// Moves with every change to any of them.
	rev:   u64,
}

impl Reviews {
	/// Notes kept in `dir` (`None`: in memory only, headless).
	pub fn new(dir: Option<PathBuf>) -> Self {
		Self { dir, ..Self::default() }
	}

	/// The file of `root` on the host identified as `host`.
	#[cfg(native)]
	fn file(&self, host: &str, root: &Place) -> Option<PathBuf> {
		let key = format!("{host}\0{}", root.root.display());
		let name = format!("{:016x}.json", stencil_hash::stable_hash(key.as_bytes()));
		self.dir.as_ref().map(|dir| dir.join(name))
	}

	/// A browser tab keeps no files.
	#[cfg(wasm)]
	#[expect(clippy::unused_self, reason = "the native signature, which reads the directory")]
	const fn file(&self, _: &str, _: &Place) -> Option<PathBuf> {
		None
	}

	/// Reads repository `root`'s notes (its host identified as `host`)
	/// from its file, as a review of it opens (kept in memory only: what
	/// is there already).
	pub fn open(&mut self, root: &Place, host: &str) {
		// This window's own last change must be on disk before it is read.
		if self.dir.is_some() {
			finish();
		}
		let mut notes = match self.file(host, root) {
			Some(path) => read(&path),
			None => self.repos.remove(root),
		}
		.unwrap_or_default();
		notes.v = VERSION;
		host.clone_into(&mut notes.host);
		notes.root = root.root.to_string_lossy().into_owned();
		self.repos.insert(root.clone(), notes);
		self.rev += 1;
	}

	/// A number that moves with every change to any repository's notes.
	pub const fn rev(&self) -> u64 {
		self.rev
	}

	/// Repository `root`'s notes, once [opened](Self::open).
	pub fn get(&self, root: &Place) -> Option<&Notes> {
		self.repos.get(root)
	}

	/// Applies `change` to repository `root`'s notes (once
	/// [opened](Self::open)) and, when it says it changed them, saves
	/// them. Says whether they changed.
	pub fn change(&mut self, root: &Place, change: impl FnOnce(&mut Notes) -> bool) -> bool {
		let Some(notes) = self.repos.get_mut(root) else {
			return false;
		};
		if !change(notes) {
			return false;
		}
		self.rev += 1;
		let host = notes.host.clone();
		let text = if notes.is_empty() {
			None
		} else {
			match serde_json::to_vec_pretty(notes) {
				Ok(text) => Some(text),
				Err(error) => {
					tracing::warn!(error = %error, "cannot encode review notes");
					return true;
				},
			}
		};
		if let Some(path) = self.file(&host, root) {
			save(path, text);
		}
		true
	}
}

/// Reads the notes at `path`; `None` when there are none (or they do not
/// decode).
#[cfg(native)]
fn read(path: &std::path::Path) -> Option<Notes> {
	let _span = tracing::debug_span!("review_notes_load", path = %path.display()).entered();
	match std::fs::read(path) {
		Ok(bytes) => serde_json::from_slice(&bytes)
			.inspect_err(|error| {
				tracing::warn!(path = %path.display(), error = %error, "cannot decode review notes");
			})
			.ok(),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
		Err(error) => {
			tracing::warn!(path = %path.display(), error = %error, "cannot read review notes");
			None
		},
	}
}

/// A browser tab keeps no files.
#[cfg(wasm)]
const fn read(_: &std::path::Path) -> Option<Notes> {
	None
}

/// The shared writer: windows never race on one temporary file.
#[cfg(native)]
static WRITER: parking_lot::Mutex<Option<Writer>> = parking_lot::Mutex::new(None);

/// A file to write (`None`: to remove).
#[cfg(native)]
struct Write {
	/// The file.
	path: PathBuf,
	/// Its contents.
	text: Option<Vec<u8>>,
}

#[cfg(native)]
impl Write {
	/// Replaces (or removes) the file atomically.
	fn apply(self) {
		let Self { path, text } = self;
		let _span = tracing::debug_span!("review_notes_save", path = %path.display()).entered();
		let Some(text) = text else {
			if let Err(error) = std::fs::remove_file(&path)
				&& error.kind() != std::io::ErrorKind::NotFound
			{
				tracing::warn!(path = %path.display(), error = %error, "cannot remove review notes");
			}
			return;
		};
		if let Some(dir) = path.parent()
			&& let Err(error) = std::fs::create_dir_all(dir)
		{
			tracing::warn!(path = %dir.display(), error = %error, "cannot create the review notes directory");
		}
		let tmp = path.with_added_extension("tmp");
		if let Err(error) = std::fs::write(&tmp, &text) {
			tracing::warn!(path = %tmp.display(), error = %error, "cannot write review notes");
			return;
		}
		if let Err(error) = std::fs::rename(&tmp, &path) {
			tracing::warn!(path = %path.display(), error = %error, "cannot replace review notes");
		}
	}
}

/// One background thread writing queued files in order until its sender
/// closes.
#[cfg(native)]
struct Writer {
	/// Queues files.
	tx:     flume::Sender<Write>,
	/// The thread.
	thread: std::thread::JoinHandle<()>,
}

/// Queues writing `text` to `path` (`None`: removing it).
#[cfg(native)]
fn save(path: PathBuf, text: Option<Vec<u8>>) {
	let mut writer = WRITER.lock();
	if writer.is_none() {
		let (tx, rx) = flume::unbounded::<Write>();
		let started = stencil_thread::Builder::new("review-save", stencil_thread::Qos::Background)
			.spawn(move || {
				while let Ok(mut write) = rx.recv() {
					while let Ok(next) = rx.try_recv() {
						if next.path != write.path {
							write.apply();
						}
						write = next;
					}
					write.apply();
				}
			});
		match started {
			Ok(thread) => *writer = Some(Writer { tx, thread }),
			Err(error) => {
				tracing::warn!(error = %error, "cannot start the review notes writer");
				Write { path, text }.apply();
				return;
			},
		}
	}
	if let Some(w) = writer.as_ref()
		&& let Err(flume::SendError(write)) = w.tx.send(Write { path, text })
	{
		tracing::warn!("review notes writer stopped");
		write.apply();
	}
}

/// A browser tab keeps no files.
#[cfg(wasm)]
fn save(_: PathBuf, _: Option<Vec<u8>>) {}

/// Finishes every queued write (the window is closing).
#[cfg_attr(wasm, expect(clippy::missing_const_for_fn, reason = "native joins the writer thread"))]
pub fn finish() {
	#[cfg(native)]
	let writer = WRITER.lock().take();
	#[cfg(native)]
	if let Some(writer) = writer {
		drop(writer.tx);
		if writer.thread.join().is_err() {
			tracing::warn!("review notes writer panicked");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A comment on new lines `start..=end` of the working tree's
	/// changes, the last reading `quote`.
	fn comment(start: u32, end: u32, quote: &str) -> Comment {
		Comment {
			id:     0,
			source: Source::Worktree,
			path:   String::from("a.rs"),
			lines:  Some(Lines { side: Side::New, start, end, quote: quote.to_owned() }),
			text:   String::from("why?"),
			at:     0,
		}
	}

	#[test]
	fn a_comment_follows_its_line_when_lines_above_move_it() {
		let lines = ["fn a() {}", "", "let x = 1;", "", "let y = 2;"];
		let text = |no: u32| lines.get((no as usize).checked_sub(1)?).copied();
		assert_eq!(comment(3, 3, "let x = 1;").lines.unwrap().locate(text), Some((3, 3)));
		// Two lines went in above it.
		assert_eq!(comment(1, 3, "let y = 2;").lines.unwrap().locate(text), Some((3, 5)));
		// One went away above it.
		assert_eq!(comment(4, 4, "let x = 1;").lines.unwrap().locate(text), Some((3, 3)));
		// Its line is gone: outdated.
		assert_eq!(comment(3, 3, "let z = 3;").lines.unwrap().locate(text), None);
		// Unknown lines leave it where it was.
		assert_eq!(comment(40, 41, "far").lines.unwrap().locate(text), Some((40, 41)));
	}

	#[test]
	fn a_passage_follows_its_text_to_the_nearest_place_it_reads() {
		let on = Passage::Text { start: 10, quote: String::from("same") };
		let at = |text: &str| on.locate(&Rope::from(text));
		assert_eq!(at("0123456789same same"), Some(10..14));
		// Text before it grew by a multibyte character; the nearer one wins.
		assert_eq!(at("same 0123456789é same"), Some(18..22));
		assert_eq!(at("same"), Some(0..4));
		// Reworded: outdated.
		assert_eq!(at("0123456789other"), None);
		// Moved further than the first look around it.
		let far = format!("{}same", "é".repeat(100_000));
		assert_eq!(at(&far), Some(200_000..200_004));
	}

	#[test]
	fn a_document_s_comments_survive_a_restart_and_its_file_goes_with_the_last() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let place = Place::local("/docs/paper.pdf".into());
		let mut reviews = Reviews::new(Some(dir.path().to_owned()));
		reviews.open(&place, "local");
		let on = Passage::Pages {
			spans:  vec![Span { page: 2, rect: Rect::new(1.5, 2.0, 30.0, 4.25) }],
			quote:  String::from("E = mc²"),
			region: true,
			stamp:  u64::MAX,
		};
		reviews.change(&place, |n| {
			n.remark(on.clone(), String::from("Wrong sign"));
			true
		});
		let mut restarted = Reviews::new(Some(dir.path().to_owned()));
		restarted.open(&place, "local");
		let remarks = &restarted.get(&place).expect("opened").remarks;
		assert_eq!(remarks, &[Remark { id: 0, on, text: String::from("Wrong sign") }]);
		restarted.change(&place, |n| {
			n.remarks.clear();
			true
		});
		finish();
		assert_eq!(std::fs::read_dir(dir.path()).expect("the folder").count(), 0);
	}

	#[test]
	fn reviewed_marks_go_once_their_change_is_another() {
		let branch = Part::Source(Source::Branch { name: String::from("feature") });
		let mut notes = Notes::default();
		assert!(notes.set_read("a.rs", &Part::Unstaged, 7, true));
		assert!(notes.set_read("b.rs", &Part::Unstaged, 8, true));
		assert!(notes.set_read("b.rs", &Part::Staged, 9, true));
		assert!(notes.set_read("b.rs", &branch, 10, true));
		assert!(!notes.set_read("a.rs", &Part::Unstaged, 7, true));
		// a.rs changed again; b.rs left the staged side.
		let unstaged = |path: &str| match path {
			"a.rs" => Some(70),
			"b.rs" => Some(8),
			_ => None,
		};
		assert!(notes.prune(&Part::Unstaged, unstaged));
		assert!(notes.prune(&Part::Staged, |_| None));
		assert!(!notes.is_read("a.rs", &Part::Unstaged, 70));
		assert!(notes.is_read("b.rs", &Part::Unstaged, 8));
		assert!(!notes.is_read("b.rs", &Part::Staged, 9));
		// The branch's mark is judged by the branch's changes alone.
		assert!(notes.is_read("b.rs", &branch, 10));
		assert!(!notes.prune(&Part::Unstaged, unstaged));
	}

	#[test]
	fn line_comments_keep_their_format_and_file_comments_have_no_lines() {
		let old =
			r#"{"id":1,"path":"a.rs","side":"new","start":2,"end":3,"quote":"x","text":"t","at":0}"#;
		let line: Comment = serde_json::from_str(old).unwrap();
		assert_eq!(line.lines, Some(Lines { side: Side::New, start: 2, end: 3, quote: "x".into() }));
		let saved = serde_json::to_value(&line).unwrap();
		assert_eq!(saved["start"], 2, "line anchors stay flat on disk");
		let file = Comment { lines: None, ..line };
		let saved = serde_json::to_string(&file).unwrap();
		assert!(!saved.contains("side"));
		assert_eq!(serde_json::from_str::<Comment>(&saved).unwrap(), file);
	}

	#[test]
	fn comments_belong_to_what_their_review_read() {
		let mut notes = Notes::default();
		notes.add(comment(1, 1, "x"));
		let on_branch = Source::Branch { name: String::from("feature") };
		notes.add(Comment { source: on_branch.clone(), ..comment(2, 2, "y") });
		let lines = |source: &Source| {
			notes
				.on(source, "a.rs")
				.filter_map(|c| Some(c.lines.as_ref()?.end))
				.collect::<Vec<_>>()
		};
		assert_eq!(lines(&Source::Worktree), [1]);
		assert_eq!(lines(&on_branch), [2]);
		// A branch's notes are its name's: they stay as its tip moves.
		let tip = ReviewSource::Branch { tip: String::from("feature"), base: None };
		assert_eq!(Source::of(Some(&tip)), on_branch);
	}

	#[cfg(native)]
	#[test]
	fn notes_survive_reopening_and_an_emptied_repository_loses_its_file() {
		let dir = tempfile::tempdir().unwrap();
		let root = Place::local(PathBuf::from("/work/repo"));
		let mut reviews = Reviews::new(Some(dir.path().to_path_buf()));
		reviews.open(&root, "local");
		let mut id = 0;
		assert!(reviews.change(&root, |n| {
			id = n.add(comment(2, 3, "x"));
			n.set_read("a.rs", &Part::Staged, 5, true)
		}));
		finish();
		let mut again = Reviews::new(Some(dir.path().to_path_buf()));
		again.open(&root, "local");
		let notes = again.get(&root).unwrap();
		let lines = notes.comment(id).unwrap().lines.as_ref().unwrap();
		assert_eq!((lines.start, lines.end), (2, 3));
		assert!(notes.is_read("a.rs", &Part::Staged, 5));
		// Another repository has notes of its own.
		again.open(&Place::local(PathBuf::from("/work/other")), "local");
		assert!(
			again
				.get(&Place::local(PathBuf::from("/work/other")))
				.unwrap()
				.comments
				.is_empty()
		);

		assert!(again.change(&root, |n| n.remove(id) && n.set_read("a.rs", &Part::Staged, 5, false)));
		finish();
		assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
	}
}

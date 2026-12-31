//! Send Selection to Agent (⌥⌘L, Ctrl+Alt+Shift+L on PCs, and the text's
//! context menu).
//!
//! A file block's selected text, unsaved edits included,
//! goes into an agent block's prompt under its file's path and line range,
//! in a fenced block; from a git block's diff, the lines its text selection
//! covers or its gutter picked go as a patch of just those lines under the
//! file's path, the change and the lines on each side
//! ([`DiffSnippet`]).
//!
//! It is pasted the way Insert path types a path
//! ([`Session::paste_into`](crate::session::Session::paste_into)): omp and
//! the other agents read the paste into their composer's draft at the
//! caret, and nothing is submitted.
//!
//! The target is the session's only agent block; with several the picker
//! lists them, the one focused most recently first and highlighted, so ↵
//! sends there ([`super::super::picker::open_send`]). The agent block then
//! takes focus to finish the prompt. The window keeps the agent blocks in
//! the order they last had focus ([`note_focus`], each render).

use std::{ops::Range, path::Path, rc::Rc};

use stencil_textbuf::Rope;

use super::{FileRef, comments};
use crate::{
	pathlink,
	plugins::ops::agents::{AgentScope, agents},
	session::{Pane, hosts},
	view::{
		Tern,
		git::diff::{self, DiffSnippet},
		picker, stage,
	},
};

/// A file or folder as selected, without inspecting the agent's filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendPath {
	/// The selected entry's host and path.
	pub file:   FileRef,
	/// Whether the tree showed a folder when selected, not a check on the
	/// agent's host.
	pub folder: bool,
}

/// What goes to the agent picked for it ([`dispatch`]).
#[derive(Clone, Debug)]
pub enum Parcel {
	/// Pasted into its draft.
	Snippet(Snippet),
	/// The comments on this file, sent as a message ([`comments::deliver`]).
	Comments(FileRef),
}

/// A selection on its way to an agent: what [`Snippet::prompt`] writes into
/// the agent's draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Snippet {
	/// A file block's text.
	File(FileSnippet),
	/// Files and folders by path, in selection order.
	Paths(Rc<[SendPath]>),
	/// A git diff's lines.
	Diff(DiffSnippet),
}

impl Snippet {
	/// The text pasted into an agent running in `cwd` on `host`.
	pub fn prompt(&self, host: hosts::HostId, cwd: &Path) -> String {
		match self {
			Self::File(s) => s.prompt(host, cwd),
			Self::Paths(paths) => {
				let mut text = String::new();
				for SendPath { file, folder } in paths.iter() {
					let path = shown(&file.path, file.host, host, cwd).to_string_lossy();
					// A raw newline can act as Enter without bracketed paste.
					// Any other name stays as it is on disk, backslashes and all.
					let escape = path.contains(|c: char| c.is_control() || c == '"');
					let quote = escape || path.contains(char::is_whitespace);
					if quote {
						text.push('"');
					}
					if escape {
						text.extend(path.escape_debug());
					} else {
						text.push_str(&path);
					}
					if *folder {
						text.push('/');
					}
					if quote {
						text.push('"');
					}
					text.push(' ');
				}
				text
			},
			Self::Diff(s) => s.prompt(host, cwd),
		}
	}

	/// Only a single file gets the file-specific picker and toast wording.
	pub fn is_single_file(&self) -> bool {
		matches!(self, Self::Paths(paths) if matches!(&**paths, [SendPath { folder: false, .. }]))
	}
}

/// A file block's selection on its way to an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSnippet {
	/// The file it is from.
	pub file:  FileRef,
	/// Its first line, 1-based.
	pub first: usize,
	/// Its last line, 1-based.
	pub last:  usize,
	/// The selected text as the editor holds it (unsaved edits included).
	pub text:  String,
}

impl FileSnippet {
	/// The text pasted into an agent running in `cwd` on `host`: the file's
	/// path ([`shown`]) with the line range, then the text in a fence the
	/// text cannot close, its language the file's extension, and a line
	/// break to go on writing after.
	pub fn prompt(&self, host: hosts::HostId, cwd: &Path) -> String {
		let path = shown(&self.file.path, self.file.host, host, cwd);
		let lines = if self.first == self.last {
			self.first.to_string()
		} else {
			format!("{}-{}", self.first, self.last)
		};
		let fence = fence(&self.text);
		let lang = self
			.file
			.path
			.extension()
			.and_then(|e| e.to_str())
			.map_or_default(str::to_ascii_lowercase);
		let close = if self.text.ends_with('\n') { "" } else { "\n" };
		format!("{}:{lines}\n{fence}{lang}\n{}{close}{fence}\n", path.display(), self.text)
	}
}

/// `path` on host `on` as an agent running in `cwd` on `host` reads it:
/// relative to `cwd` when under it on the same machine
/// ([`pathlink::below`]), else whole.
pub(crate) fn shown<'a>(
	path: &'a Path,
	on: hosts::HostId,
	host: hosts::HostId,
	cwd: &Path,
) -> &'a Path {
	(host == on)
		.then(|| pathlink::below(path, cwd))
		.flatten()
		.filter(|rel| !rel.as_os_str().is_empty())
		.unwrap_or(path)
}

/// A code fence `text` cannot close: a backtick more than its longest run
/// of them, three at least.
pub(crate) fn fence(text: &str) -> String {
	"`".repeat(longest_run(text, '`').max(2) + 1)
}

/// The longest run of `ch` in `text`.
fn longest_run(text: &str, ch: char) -> usize {
	let (mut best, mut run) = (0, 0);
	for c in text.chars() {
		run = if c == ch { run + 1 } else { 0 };
		best = best.max(run);
	}
	best
}

/// File block `id`'s selection as a [`FileSnippet`]: its primary selection
/// in the text it shows (code, source or rendered Markdown); `None` without
/// one, or for a file shown as anything but text.
pub fn snippet(app: &Tern, id: u64) -> Option<FileSnippet> {
	let range = selected(app, id)?;
	let file = app.session.pane(id).and_then(Pane::file)?.file.clone();
	let doc = app.files.doc_of_block(id)?.text.as_ref()?.borrow();
	let (first, last) = lines(&doc.text, &range);
	Some(FileSnippet { file, first, last, text: doc.text.text(range).into_owned() })
}

/// The bytes of its text [`snippet`] takes from file block `id`.
pub(super) fn selected(app: &Tern, id: u64) -> Option<Range<usize>> {
	let block = app.session.pane(id).and_then(Pane::file)?;
	// A note is no file an agent could open.
	if !block.mode.is_text() || block.is_note() {
		return None;
	}
	let (selection, _) = super::file_handle(app, id)?
		.view(&app.ui)?
		.text_selection(&app.ui)?;
	let doc = app.files.doc_of_block(id)?.text.as_ref()?.borrow();
	let rope = &doc.text;
	let start = rope.floor_char(selection.start().min(rope.len()));
	let end = rope.floor_char(selection.end().min(rope.len()));
	(start < end).then_some(start..end)
}

/// The first and last line (1-based) of `range` in `rope`.
pub(super) fn lines(rope: &Rope, range: &Range<usize>) -> (usize, usize) {
	let first = rope.byte_to_line(range.start);
	// A selection ending at a line's start ends on the line before it.
	let last = rope.byte_to_line(range.end);
	let last = if last > first && rope.line_to_byte(last) == range.end {
		last - 1
	} else {
		last
	};
	(first + 1, last + 1)
}

/// The focused block's selection: a file block's ([`snippet`]), or the
/// lines selected or picked in a git block's diff ([`diff::snippet`]).
fn selection(app: &Tern) -> Option<Snippet> {
	if let Some(id) = super::focused(app) {
		return snippet(app, id).map(Snippet::File);
	}
	let git = app.session.focused().filter(|p| p.git().is_some())?;
	diff::snippet(app, git.id).map(Snippet::Diff)
}

/// Whether the focused file block or git diff has a selection to send.
pub fn available(app: &Tern) -> bool {
	selection(app).is_some()
}

/// The agent blocks of the current session that run, the one focused most
/// recently first.
pub fn targets(app: &Tern) -> Vec<u64> {
	let mut ids: Vec<u64> = agents(&app.session, AgentScope { all_sessions: false })
		.filter(|pane| pane.alive())
		.map(|pane| pane.id)
		.collect();
	ids.sort_by_key(|id| {
		app.agents_seen
			.iter()
			.position(|seen| seen == id)
			.unwrap_or(usize::MAX)
	});
	ids
}

/// Keeps the agent blocks in the order they last had focus: the focused
/// pane, when it is one, goes first (each render).
pub fn note_focus(app: &mut Tern) {
	let Some(id) = app
		.session
		.focus_id()
		.filter(|&id| app.session.pane(id).is_some_and(Pane::is_agent))
	else {
		return;
	};
	if app.agents_seen.first() == Some(&id) {
		return;
	}
	app.agents_seen.retain(|&seen| seen != id);
	app.agents_seen.insert(0, id);
	let session = &app.session;
	app.agents_seen.retain(|&seen| session.pane(seen).is_some());
}

/// Sends the focused block's selection to an agent: the only one at once,
/// else the picker's choice. Without an agent block a toast says so.
pub fn send(app: &mut Tern) {
	let Some(snippet) = selection(app) else {
		return;
	};
	dispatch(app, Parcel::Snippet(snippet));
}

/// Send the paths together so the user picks one agent and gets one paste.
pub fn send_paths(app: &mut Tern, paths: Rc<[SendPath]>) {
	dispatch(app, Parcel::Snippet(Snippet::Paths(paths)));
}

/// Hands `parcel` to the session's only agent block, else the picker's
/// choice; a toast says when there is none.
pub(super) fn dispatch(app: &mut Tern, parcel: Parcel) {
	let targets = targets(app);
	match targets.as_slice() {
		[] => {
			stencil_kit::toast(
				&mut app.ui,
				&stencil_i18n::tr!("files_carly.file_send.no_agent_block_to_send_to"),
				&match &parcel {
					Parcel::Snippet(snippet) if snippet.is_single_file() => stencil_i18n::tr!(
						"files_carly.file_send.start_one_with_new_agent_block_then_send_the_file"
					),
					Parcel::Snippet(_) => stencil_i18n::tr!(
						"files_carly.file_send.start_one_with_new_agent_block_then_send_the_selection"
					),
					Parcel::Comments(_) => stencil_i18n::tr!(
						"files_carly.file_send.start_one_with_new_agent_block_then_send_the_comments"
					),
				},
			);
		},
		[only] => deliver(app, *only, &parcel),
		_ => picker::open_send(app, parcel),
	}
}

/// Hands `parcel` to agent block `pane`.
pub fn deliver(app: &mut Tern, pane: u64, parcel: &Parcel) {
	match parcel {
		Parcel::Snippet(snippet) => paste(app, pane, snippet),
		Parcel::Comments(file) => comments::deliver(app, pane, file),
	}
}

/// Pastes `snippet` into agent block `pane`'s prompt and focuses it there.
fn paste(app: &mut Tern, pane: u64, snippet: &Snippet) {
	let Some(cwd) = app.session.pane(pane).map(|p| p.dir.path.clone()) else {
		return;
	};
	let text = snippet.prompt(hosts::host_of(pane), &cwd);
	match snippet {
		Snippet::File(s) => tracing::debug!(
			pane,
			path = %s.file.path.display(),
			first = s.first,
			last = s.last,
			"selection sent to an agent"
		),
		Snippet::Paths(paths) => {
			tracing::debug!(pane, count = paths.len(), "paths sent to an agent");
		},
		Snippet::Diff(s) => tracing::debug!(
			pane,
			path = %s.file.path.display(),
			hunks = s.runs.len(),
			"diff selection sent to an agent"
		),
	}
	app.session.paste_into(pane, &text, Vec::new());
	app.session.focus(pane);
	app.render();
	stage::focus_grid(app);
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	fn snippet(path: &str, first: usize, last: usize, text: &str) -> FileSnippet {
		FileSnippet {
			file: FileRef { host: hosts::LOCAL, path: PathBuf::from(path) },
			first,
			last,
			text: text.to_owned(),
		}
	}

	#[test]
	fn paths_use_the_chosen_agents_folder_and_keep_directories_distinct() {
		let path = |name: &str, folder| SendPath {
			file: FileRef { host: hosts::LOCAL, path: PathBuf::from(name) },
			folder,
		};
		let src = path("/repo/src", true);
		let readme = path("/repo/Read me.md", false);
		let cwd = Path::new("/repo");
		let folder = Snippet::Paths(Rc::new([src.clone()]));
		assert_eq!(folder.prompt(hosts::LOCAL, cwd), "src/ ");
		assert_eq!(folder.prompt(hosts::LOCAL + 1, cwd), "/repo/src/ ");
		let files = Snippet::Paths(Rc::new([readme.clone(), path("/repo/main.rs", false)]));
		assert_eq!(files.prompt(hosts::LOCAL, cwd), "\"Read me.md\" main.rs ");
		let mixed = Snippet::Paths(Rc::new([src, readme]));
		assert_eq!(mixed.prompt(hosts::LOCAL, cwd), "src/ \"Read me.md\" ");
	}

	#[test]
	fn paths_are_distinct_single_line_tokens_even_without_bracketed_paste() {
		let prompt = |names: &[&str]| {
			let paths = names
				.iter()
				.map(|&name| SendPath { file: FileRef::local(name), folder: false })
				.collect();
			Snippet::Paths(paths).prompt(hosts::LOCAL, Path::new("/repo"))
		};
		assert_eq!(prompt(&["a b", "c"]), r#""a b" c "#);
		assert_eq!(prompt(&["\"a", "b\"", "c"]), r#""\"a" "b\"" c "#);
		assert_eq!(prompt(&["a b"]), r#""a b" "#);
		assert_eq!(prompt(&["a\r\nb\t\u{1b}", r"a\nb"]), r#""a\r\nb\t\u{1b}" a\nb "#);
		assert_eq!(prompt(&["a\u{202f}b", "it's"]), "\"a\u{202f}b\" it's ");
	}

	#[test]
	fn prompts_name_the_file_and_lines_and_fence_the_text() {
		let s = snippet("/src/app/main.rs", 12, 14, "fn main() {\n\trun();\n}");
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/src/app")),
			"main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
		// Outside the agent's folder, or on another machine: the whole path.
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/elsewhere")),
			"/src/app/main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
		assert_eq!(
			s.prompt(hosts::LOCAL + 1, Path::new("/src/app")),
			"/src/app/main.rs:12-14\n```rs\nfn main() {\n\trun();\n}\n```\n"
		);
	}

	#[test]
	fn one_line_and_fences_inside_the_text() {
		let s = snippet("/notes/README.MD", 3, 3, "Use ```sh blocks```\n");
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/notes")),
			"README.MD:3\n````md\nUse ```sh blocks```\n````\n"
		);
	}
}

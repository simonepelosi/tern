//! The composer's draft: its text and caret, undo, the prompts sent before,
//! and the files attached to it. Tern draws the field and sends `edit`
//! events; offsets on the wire are UTF-16 units, here bytes.

use std::path::{Path, PathBuf};

use stencil_filetype::{Class, FileType};
use stencil_textbuf::segment::{next_grapheme, prev_grapheme, word_left, word_right};
use tern_sdk::{Key, wire::Edit};

/// Undo steps kept.
const UNDO: usize = 100;

/// A prompt as sent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Prompt {
	/// What the user wrote.
	pub(super) text:  String,
	/// The files attached to it.
	pub(super) files: Vec<Attached>,
}

impl Prompt {
	/// A prompt of `text` alone.
	pub(super) fn new(text: impl Into<String>) -> Self {
		Self { text: text.into(), files: Vec::new() }
	}

	/// Whether it says nothing.
	pub(super) fn is_empty(&self) -> bool {
		self.text.trim().is_empty() && self.files.is_empty()
	}
}

/// A file attached to a prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attached {
	/// Unique in the draft: its chip's key.
	pub(super) id:   u64,
	/// Where it is.
	pub(super) path: PathBuf,
	/// Its size in bytes.
	pub(super) size: u64,
	/// What it is, when its name says.
	pub(super) kind: Option<FileType>,
	/// The picture as Tern holds it, once uploaded.
	pub(super) blob: Option<String>,
}

impl Attached {
	/// Its file name.
	pub(super) fn name(&self) -> String {
		self
			.path
			.file_name()
			.map_or_default(|name| name.to_string_lossy().into_owned())
	}

	/// Whether it is a picture.
	pub(super) fn is_picture(&self) -> bool {
		self.kind.is_some_and(|kind| kind.class() == Class::Image)
	}
}

/// What a key did to the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keyed {
	/// The key is not the draft's.
	Ignored,
	/// The draft used it.
	Used,
	/// Enter: send the draft.
	Submit,
}

/// The text being written and what is attached to it.
#[derive(Default)]
pub(super) struct Draft {
	/// The text.
	pub(super) text:  String,
	/// The files attached.
	pub(super) files: Vec<Attached>,
	/// The caret's byte offset in the text.
	at:               usize,
	/// Texts and carets before each change, oldest first.
	undo:             Vec<(String, usize)>,
	/// Whether the last change was typing, which the next joins.
	typing:           bool,
	/// Prompts sent, oldest first.
	sent:             Vec<String>,
	/// The sent prompt shown while browsing them, and the draft it replaced.
	browsing:         Option<(usize, String)>,
	/// The next attachment's id.
	next:             u64,
}

impl Draft {
	/// The caret in UTF-16 units.
	pub(super) fn cursor(&self) -> usize {
		utf16_len(&self.text[..self.at])
	}

	/// The text before the caret.
	pub(super) fn before(&self) -> &str {
		&self.text[..self.at]
	}

	/// Replaces the text, the caret at its end.
	pub(super) fn set(&mut self, text: impl Into<String>) {
		self.save(false);
		self.text = text.into();
		self.at = self.text.len();
	}

	/// Replaces the `len` bytes before the caret with `with`.
	pub(super) fn complete(&mut self, len: usize, with: &str) {
		self.replace(self.at - len, self.at, with, false);
	}

	/// Takes the draft to send it, remembering its text.
	pub(super) fn take(&mut self) -> Prompt {
		let text = std::mem::take(&mut self.text);
		if !text.trim().is_empty() && self.sent.last() != Some(&text) {
			self.sent.push(text.clone());
		}
		self.at = 0;
		self.undo.clear();
		self.browsing = None;
		Prompt { text, files: std::mem::take(&mut self.files) }
	}

	/// Applies native editing; ignored when the text changed since Tern saw
	/// it.
	pub(super) fn edit(&mut self, edit: &Edit) {
		if edit.len != utf16_len(&self.text) || edit.from > edit.to {
			return;
		}
		let (from, to) = (byte_at(&self.text, edit.from), byte_at(&self.text, edit.to));
		if from == to && edit.text.is_empty() {
			self.at = byte_at(&self.text, edit.cursor);
			self.typing = false;
			return;
		}
		if let Some(paths) = files_in(&edit.text) {
			self.replace(from, to, "", false);
			self.attach(paths);
			return;
		}
		let typed = from == to && edit.text.chars().count() == 1;
		self.replace(from, to, &edit.text, typed);
		self.at = byte_at(&self.text, edit.cursor);
	}

	/// Takes back the last change.
	pub(super) fn undo(&mut self) {
		if let Some((text, at)) = self.undo.pop() {
			self.text = text;
			self.at = at;
			self.typing = false;
		}
	}

	/// Handles one editing key.
	pub(super) fn key(&mut self, key: &Key) -> Keyed {
		let Key { alt, ctrl, meta, shift, .. } = *key;
		let (text, at) = (self.text.as_str(), self.at);
		match key.name.as_str() {
			"paste" => {
				let pasted = key.text.as_deref().unwrap_or_default();
				if let Some(paths) = files_in(pasted) {
					self.attach(paths);
				} else {
					let pasted = pasted.replace("\r\n", "\n").replace('\r', "\n");
					self.replace(at, at, &pasted, false);
				}
			},
			"enter" if !(shift || alt) => return Keyed::Submit,
			"enter" => self.replace(at, at, "\n", false),
			"j" if ctrl => self.replace(at, at, "\n", false),
			"z" if ctrl || meta => self.undo(),
			"a" if ctrl => self.at = line_start(text, at),
			"e" if ctrl => self.at = line_end(text, at),
			"k" if ctrl => self.replace(at, line_end(text, at), "", false),
			"u" if ctrl => self.replace(line_start(text, at), at, "", false),
			"w" if ctrl => self.replace(word_left(text, at), at, "", false),
			"backspace" => {
				let from = if meta {
					line_start(text, at)
				} else if alt || ctrl {
					word_left(text, at)
				} else {
					prev_grapheme(text, at)
				};
				self.replace(from, at, "", false);
			},
			"delete" => {
				let to = if alt || ctrl {
					word_right(text, at)
				} else {
					next_grapheme(text, at)
				};
				self.replace(at, to, "", false);
			},
			"left" if alt || ctrl => self.at = word_left(text, at),
			"left" => self.at = prev_grapheme(text, at),
			"right" if alt || ctrl => self.at = word_right(text, at),
			"right" => self.at = next_grapheme(text, at),
			"home" => self.at = line_start(text, at),
			"end" => self.at = line_end(text, at),
			"up" => self.browse(true),
			"down" => self.browse(false),
			_ => match key.typed() {
				Some(typed) => {
					let typed = typed.to_owned();
					self.replace(at, at, &typed, true);
				},
				None => return Keyed::Ignored,
			},
		}
		Keyed::Used
	}

	/// Attaches the files at `paths`, each once.
	fn attach(&mut self, paths: Vec<PathBuf>) {
		for path in paths {
			if self.files.iter().any(|file| file.path == path) {
				continue;
			}
			self.next += 1;
			self.files.push(Attached {
				id: self.next,
				size: std::fs::metadata(&path).map_or(0, |meta| meta.len()),
				kind: FileType::from_path(&path),
				blob: None,
				path,
			});
		}
	}

	/// Shows the prompt sent before (`back`) or after the one shown.
	fn browse(&mut self, back: bool) {
		let (index, draft) = match self.browsing.take() {
			Some((index, draft)) => (index, draft),
			None if back => (self.sent.len(), self.text.clone()),
			None => return,
		};
		let to = if back {
			index.saturating_sub(1)
		} else {
			index + 1
		};
		if let Some(text) = self.sent.get(to) {
			self.text = text.clone();
			self.browsing = Some((to, draft));
		} else {
			self.text = draft;
		}
		self.at = self.text.len();
		self.typing = false;
	}

	/// Replaces the bytes `from..to` with `with`, the caret after it.
	fn replace(&mut self, from: usize, to: usize, with: &str, typing: bool) {
		if from == to && with.is_empty() {
			return;
		}
		self.save(typing);
		self.text.replace_range(from..to, with);
		self.at = from + with.len();
		self.browsing = None;
	}

	/// Keeps the text for [`Self::undo`], unless typing goes on.
	fn save(&mut self, typing: bool) {
		if !(typing && self.typing) {
			if self.undo.len() == UNDO {
				self.undo.remove(0);
			}
			self.undo.push((self.text.clone(), self.at));
		}
		self.typing = typing;
	}
}

/// `text`'s length in UTF-16 units.
pub(super) fn utf16_len(text: &str) -> usize {
	text.chars().map(char::len_utf16).sum()
}

/// The byte offset of UTF-16 offset `units` in `text`, its end when past it.
fn byte_at(text: &str, units: usize) -> usize {
	let mut seen = 0;
	for (at, c) in text.char_indices() {
		if seen >= units {
			return at;
		}
		seen += c.len_utf16();
	}
	text.len()
}

/// The start of the line holding `at`.
fn line_start(text: &str, at: usize) -> usize {
	text[..at].rfind('\n').map_or(0, |newline| newline + 1)
}

/// The end of the line holding `at`.
fn line_end(text: &str, at: usize) -> usize {
	text[at..]
		.find('\n')
		.map_or(text.len(), |newline| at + newline)
}

/// The files `text` names, when it is nothing but absolute paths of files
/// that are there: how Tern hands over an attachment.
fn files_in(text: &str) -> Option<Vec<PathBuf>> {
	if !text.trim_start().starts_with(['/', '\'', '"']) {
		return None;
	}
	let paths: Vec<PathBuf> = words(text).into_iter().map(PathBuf::from).collect();
	(!paths.is_empty() && paths.iter().all(|path| path.is_absolute() && is_file(path)))
		.then_some(paths)
}

/// Whether `path` is a file.
fn is_file(path: &Path) -> bool {
	std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// `text` split as a shell splits words: at blanks not quoted or escaped.
fn words(text: &str) -> Vec<String> {
	let mut words = Vec::new();
	let mut word = None::<String>;
	let mut quote = None;
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		match (c, quote) {
			(c, Some(open)) if c == open => quote = None,
			('\\', None | Some('"')) => word.get_or_insert_default().extend(chars.next()),
			('\'' | '"', None) => {
				quote = Some(c);
				word.get_or_insert_default();
			},
			(c, None) if c.is_whitespace() => words.extend(word.take()),
			(c, _) => word.get_or_insert_default().push(c),
		}
	}
	words.extend(word);
	words
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_pasted_path_becomes_an_attachment_and_other_text_stays_text() {
		let dir = tempfile::tempdir().unwrap();
		let photo = dir.path().join("my photo (1).png");
		std::fs::write(&photo, b"png").unwrap();
		let escaped = photo
			.to_string_lossy()
			.replace(' ', "\\ ")
			.replace('(', "\\(")
			.replace(')', "\\)");
		let mut draft = Draft::default();
		let paste = |text: &str| Key { text: Some(text.to_owned()), ..Key::named("paste") };
		draft.key(&paste(&escaped));
		draft.key(&paste(&escaped));
		draft.key(&paste("/no/such/file.png"));
		assert_eq!(draft.text, "/no/such/file.png");
		let sent = draft.take();
		assert_eq!(sent.files.len(), 1, "the same file attaches once");
		assert_eq!((sent.files[0].name(), sent.files[0].size), ("my photo (1).png".into(), 3));
		assert!(sent.files[0].is_picture());
	}

	#[test]
	fn browsing_sent_prompts_gives_the_draft_back() {
		let mut draft = Draft::default();
		for prompt in ["one", "two"] {
			draft.set(prompt);
			draft.take();
		}
		draft.set("half");
		let mut press = |name: &str| {
			draft.key(&Key::named(name));
			draft.text.clone()
		};
		assert_eq!(["up", "up", "up", "down", "down"].map(&mut press), [
			"two", "one", "one", "two", "half"
		]);
		assert_eq!(press("down"), "half");
	}
}

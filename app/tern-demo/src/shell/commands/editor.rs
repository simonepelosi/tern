//! The editor behind `nano`, `vim`, `code` and `open`.

use std::{fs, io, path::Path};

use super::{Cx, link, read_file};
use crate::shell::{
	io::Done,
	keys::Key,
	screen::{Screen, fit},
	vfs::why,
};

/// Columns between tab stops.
const TAB: usize = 4;

/// A file being edited.
struct Editor {
	/// What the user calls it; empty until it has a name.
	name:    String,
	/// Its lines without their ends.
	lines:   Vec<String>,
	/// Whether the last line ends in `\n`.
	ends:    bool,
	/// The cursor's line.
	row:     usize,
	/// The cursor's byte in it.
	at:      usize,
	/// The first line shown.
	top:     usize,
	/// The first column shown.
	left:    usize,
	/// Whether it changed since it was saved.
	changed: bool,
	/// What the bar says until the next key.
	message: String,
	/// Lines cut.
	cut:     Vec<String>,
	/// Whether the last key cut a line, so the next joins it.
	cutting: bool,
	/// What was looked for last.
	sought:  String,
}

/// What a key of vim's comes to.
enum Vim {
	/// Typing starts.
	Type,
	/// It is done.
	Done,
	/// What another key does.
	Press(Key),
}

/// Columns the start of `line` up to `at` takes.
fn columns(line: &str, at: usize) -> usize {
	xutf::graphemes_str(&line[..at]).fold(0, |width, cluster| {
		width
			+ if cluster == "\t" {
				TAB - width % TAB
			} else {
				xutf::width_str(cluster)
			}
	})
}

/// The byte of `line` at column `wanted`, or its end.
fn at_column(line: &str, wanted: usize) -> usize {
	xutf::grapheme_indices_str(line)
		.find(|(at, cluster)| columns(line, at + cluster.len()) > wanted)
		.map_or(line.len(), |(at, _)| at)
}

/// The part of `line` from column `left` that fits in `cols`.
fn window(line: &str, left: usize, cols: usize) -> String {
	let mut out = String::new();
	let mut column = 0;
	for cluster in xutf::graphemes_str(line) {
		let width = if cluster == "\t" {
			TAB - column % TAB
		} else {
			xutf::width_str(cluster)
		};
		let start = column;
		column += width;
		if column <= left {
			continue;
		}
		if column > left + cols {
			break;
		}
		if cluster == "\t" || start < left {
			// A wide character cut by the edge leaves blanks.
			out.extend(std::iter::repeat_n(' ', column - start.max(left)));
		} else if !cluster.starts_with(char::is_control) {
			out.push_str(cluster);
		}
	}
	out
}

impl Editor {
	/// The file `name` with `text` in it.
	fn new(name: String, text: &str) -> Self {
		let ends = text.ends_with('\n');
		let lines = text
			.strip_suffix('\n')
			.unwrap_or(text)
			.split('\n')
			.map(ToOwned::to_owned)
			.collect();
		Self {
			name,
			lines,
			ends,
			row: 0,
			at: 0,
			top: 0,
			left: 0,
			changed: false,
			message: String::new(),
			cut: Vec::new(),
			cutting: false,
			sought: String::new(),
		}
	}

	/// Its text.
	fn text(&self) -> String {
		let mut text = self.lines.join("\n");
		if self.ends {
			text.push('\n');
		}
		text
	}

	/// Moves the cursor to line `row`, as near its column as that line has.
	fn go(&mut self, row: usize) {
		let column = columns(&self.lines[self.row], self.at);
		self.row = row.min(self.lines.len() - 1);
		self.at = at_column(&self.lines[self.row], column);
	}

	/// Puts `text` in at the cursor.
	fn insert(&mut self, text: &str) {
		self.changed = true;
		let rest = self.lines[self.row].split_off(self.at);
		for (i, part) in text.split('\n').enumerate() {
			if i > 0 {
				self.row += 1;
				self.lines.insert(self.row, String::new());
			}
			self.lines[self.row].push_str(part);
		}
		self.at = self.lines[self.row].len();
		self.lines[self.row].push_str(&rest);
	}

	/// Takes out the character before the cursor, or the line's start.
	fn backspace(&mut self) {
		if self.at > 0 {
			let start = xutf::grapheme_indices_str(&self.lines[self.row][..self.at])
				.last()
				.map_or(0, |(at, _)| at);
			self.lines[self.row].replace_range(start..self.at, "");
			self.at = start;
		} else if self.row > 0 {
			let line = self.lines.remove(self.row);
			self.row -= 1;
			self.at = self.lines[self.row].len();
			self.lines[self.row].push_str(&line);
		} else {
			return;
		}
		self.changed = true;
	}

	/// Moves a character to the left, over the start of a line too.
	fn left(&mut self) {
		if self.at > 0 {
			self.at = xutf::grapheme_indices_str(&self.lines[self.row][..self.at])
				.last()
				.map_or(0, |(at, _)| at);
		} else if self.row > 0 {
			self.row -= 1;
			self.at = self.lines[self.row].len();
		}
	}

	/// Moves a character to the right, over the end of a line too; whether
	/// there was one.
	fn right(&mut self) -> bool {
		let line = &self.lines[self.row];
		if let Some(cluster) = xutf::graphemes_str(&line[self.at..]).next() {
			self.at += cluster.len();
		} else if self.row + 1 < self.lines.len() {
			self.row += 1;
			self.at = 0;
		} else {
			return false;
		}
		true
	}

	/// Goes to the next place `text` stands, from the start again after the
	/// end.
	fn find(&mut self, text: &str) {
		let wanted = text.to_lowercase();
		let count = self.lines.len();
		for step in 0..=count {
			let row = (self.row + step) % count;
			let line = &self.lines[row];
			let from = if step == 0 {
				xutf::graphemes_str(&line[self.at..])
					.next()
					.map_or(line.len(), |c| self.at + c.len())
			} else {
				0
			};
			// By character: lowercase may be longer than what it stands for.
			let found = line[from..]
				.char_indices()
				.map(|(at, _)| from + at)
				.find(|&at| {
					line[at..]
						.chars()
						.flat_map(char::to_lowercase)
						.take(wanted.chars().count())
						.eq(wanted.chars())
				});
			if let Some(at) = found {
				self.row = row;
				self.at = at;
				return;
			}
		}
		self.message = format!("\"{text}\" not found");
	}

	/// Does what the key `c` does in vim where keys are commands.
	fn vim(&mut self, c: char, screen: &Screen<'_>) -> Vim {
		let line = &self.lines[self.row];
		let (start, end) = (line.len() - line.trim_start().len(), line.len());
		match c {
			'i' => return Vim::Type,
			'I' | 'a' | 'A' => {
				self.at = match c {
					'I' => start,
					'A' => end,
					_ => {
						self.at
							+ xutf::graphemes_str(&line[self.at..])
								.next()
								.map_or(0, str::len)
					},
				};
				return Vim::Type;
			},
			'o' => {
				self.at = end;
				self.insert("\n");
				return Vim::Type;
			},
			'O' => {
				self.at = 0;
				self.insert("\n");
				self.row -= 1;
				self.at = 0;
				return Vim::Type;
			},
			'h' => return Vim::Press(Key::Left),
			'j' => return Vim::Press(Key::Down),
			'k' => return Vim::Press(Key::Up),
			'l' => return Vim::Press(Key::Right),
			'w' => return Vim::Press(Key::WordRight),
			'b' => return Vim::Press(Key::WordLeft),
			'0' => self.at = 0,
			'^' => self.at = start,
			'$' => self.at = end,
			'G' => self.go(self.lines.len() - 1),
			'x' if self.at < end => return Vim::Press(Key::Delete),
			'd' | 'y' | 'g' => match (c, screen.key()) {
				('d', Key::Char('d')) => {
					self.cutting = false;
					return Vim::Press(Key::Ctrl('k'));
				},
				('y', Key::Char('y')) => {
					self.cut = vec![line.clone()];
					"1 line copied; p puts it below".clone_into(&mut self.message);
				},
				('g', Key::Char('g')) => self.go(0),
				_ => "This small editor has dd, yy and gg".clone_into(&mut self.message),
			},
			'p' if !self.cut.is_empty() => {
				self.changed = true;
				self.row += 1;
				self
					.lines
					.splice(self.row..self.row, self.cut.iter().cloned());
				self.at = 0;
			},
			'/' | 'n' => {
				if c == '/'
					&& let Some(text) = screen.ask("/")
				{
					self.sought = text;
				}
				if !self.sought.is_empty() {
					let sought = self.sought.clone();
					self.find(&sought);
				}
			},
			_ => self.message = format!("{c} is not in this small editor; i types, :q leaves"),
		}
		Vim::Done
	}

	/// Draws it.
	fn draw(&mut self, screen: &Screen<'_>, hint: &str) {
		let (cols, height) = screen.size();
		// A title above, the hint and the bar below.
		let body = height.saturating_sub(3).max(1);
		self.top = self
			.top
			.clamp((self.row + 1).saturating_sub(body), self.row);
		let column = columns(&self.lines[self.row], self.at);
		if column < self.left || column >= self.left + cols {
			self.left = if column < cols {
				0
			} else {
				column + 1 - cols / 2
			};
		}
		let title = format!(
			" {}{}",
			if self.name.is_empty() {
				"New file"
			} else {
				&self.name
			},
			if self.changed { " (changed)" } else { "" }
		);
		let title = fit(&title, cols);
		let pad = cols - xutf::width_str(title);
		let mut rows = vec![format!("\x1b[7m{title}{:pad$}", "")];
		rows.extend((self.top..self.top + body).map(|row| {
			self
				.lines
				.get(row)
				.map_or_else(String::new, |line| window(line, self.left, cols))
		}));
		rows.push(format!("\x1b[2m{}", fit(&self.message, cols)));
		screen.draw(&rows, fit(hint, cols - 1), Some((column - self.left, 1 + self.row - self.top)));
		self.message.clear();
	}
}

/// Writes `editor`'s text to its file, asking for a name without one;
/// whether it is saved.
fn save(cx: &Cx<'_>, screen: &Screen<'_>, editor: &mut Editor) -> bool {
	if editor.name.is_empty() {
		match screen.ask("Save as: ") {
			Some(name) if !name.trim().is_empty() => name.trim().clone_into(&mut editor.name),
			_ => {
				"Not saved".clone_into(&mut editor.message);
				return false;
			},
		}
	}
	let text = editor.text();
	match cx.path(&editor.name).and_then(|path| fs::write(path, text)) {
		Ok(()) => {
			editor.changed = false;
			editor.message = format!("Saved {} lines", editor.lines.len());
			true
		},
		Err(error) => {
			editor.message = format!("Not saved: {}", why(&error));
			false
		},
	}
}

/// Whether to leave: asks about what is not saved.
fn leaves(cx: &Cx<'_>, screen: &Screen<'_>, editor: &mut Editor) -> bool {
	if !editor.changed {
		return true;
	}
	loop {
		match screen.ask("Save the changes? (y/n) ").as_deref() {
			Some("y" | "Y" | "yes") => return save(cx, screen, editor),
			Some("n" | "N" | "no") => return true,
			None => return false,
			Some(_) => {},
		}
	}
}

/// Does what vim does with the command `text`; whether to leave.
fn command(cx: &Cx<'_>, screen: &Screen<'_>, editor: &mut Editor, text: &str) -> bool {
	match text.trim() {
		"" => false,
		"w" => {
			save(cx, screen, editor);
			false
		},
		"wq" | "x" => save(cx, screen, editor),
		"q!" => true,
		"q" if !editor.changed => true,
		"q" => {
			"Not saved: :wq saves, :q! does not".clone_into(&mut editor.message);
			false
		},
		other => {
			match other.parse::<usize>() {
				Ok(line) => editor.go(line.saturating_sub(1)),
				Err(_) => editor.message = format!("Not in this small editor: {other}"),
			}
			false
		},
	}
}

/// Edits the file `name` until the user leaves; `modal` takes vim's `:`
/// commands after Escape.
fn edit(cx: &mut Cx<'_>, name: &str, modal: bool) -> Done {
	let Some(term) = cx.io.screen().filter(|_| cx.io.is_keyboard()) else {
		return cx.fail("needs a terminal to edit in");
	};
	let text = if name.is_empty() {
		Ok(String::new())
	} else {
		match cx.path(name).and_then(|path| read_file(&path)) {
			Ok(bytes) => String::from_utf8(bytes)
				.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Not a text file")),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
			Err(error) => Err(error),
		}
	};
	let text = match text {
		Ok(text) => text,
		Err(error) => return cx.trouble(name, &error),
	};
	let mut editor = Editor::new(name.to_owned(), &text);
	let screen = Screen::enter(term);
	// vim starts where keys are commands; nano has no such place.
	let mut commands = modal;
	let mut again = None;
	loop {
		let hint = match (modal, commands) {
			(true, true) => "i types  :wq saves and leaves  :q! leaves",
			(true, false) => "-- INSERT --  Esc ends typing",
			_ => "^S Save  ^X Leave  ^W Find  ^K Cut  ^U Paste",
		};
		editor.draw(&screen, hint);
		let page = screen.size().1.saturating_sub(4).max(1);
		let mut key = again.take().unwrap_or_else(|| screen.key());
		if modal {
			match key {
				// Escape and the next key may arrive as one.
				Key::Alt(c) => {
					commands = true;
					again = Some(Key::Char(c));
					continue;
				},
				Key::Escape => {
					commands = true;
					continue;
				},
				Key::Char(':') if commands => {
					if let Some(text) = screen.ask(":")
						&& command(cx, &screen, &mut editor, &text)
					{
						return Ok(0);
					}
					continue;
				},
				Key::Char(c) if commands => match editor.vim(c, &screen) {
					Vim::Type => {
						commands = false;
						continue;
					},
					Vim::Done => continue,
					Vim::Press(press) => key = press,
				},
				Key::Enter if commands => key = Key::Down,
				Key::Backspace if commands => key = Key::Left,
				_ => {},
			}
		}
		let cut = std::mem::take(&mut editor.cutting);
		match key {
			Key::Hangup => return Ok(1),
			Key::Ctrl('x' | 'q') => {
				if leaves(cx, &screen, &mut editor) {
					return Ok(0);
				}
			},
			Key::Ctrl('s' | 'o') => {
				save(cx, &screen, &mut editor);
			},
			Key::Ctrl('w' | 'f') => {
				let label = if editor.sought.is_empty() {
					"Find: ".to_owned()
				} else {
					format!("Find [{}]: ", editor.sought)
				};
				if let Some(text) = screen.ask(&label) {
					if !text.is_empty() {
						editor.sought = text;
					}
					let sought = editor.sought.clone();
					if !sought.is_empty() {
						editor.find(&sought);
					}
				}
			},
			Key::Ctrl('k') => {
				if !cut || modal {
					editor.cut.clear();
				}
				editor.cutting = true;
				editor.changed = true;
				let line = editor.lines.remove(editor.row);
				editor.cut.push(line);
				if editor.lines.is_empty() {
					editor.lines.push(String::new());
				}
				editor.row = editor.row.min(editor.lines.len() - 1);
				editor.at = 0;
			},
			Key::Ctrl('u') if !editor.cut.is_empty() => {
				editor.changed = true;
				let lines = editor.cut.clone();
				let count = lines.len();
				editor.lines.splice(editor.row..editor.row, lines);
				editor.row += count;
				if editor.row == editor.lines.len() {
					editor.lines.push(String::new());
				}
				editor.at = 0;
			},
			Key::Ctrl('c') => {
				let column = columns(&editor.lines[editor.row], editor.at) + 1;
				editor.message =
					format!("Line {} of {}, column {column}", editor.row + 1, editor.lines.len());
			},
			Key::Up | Key::Ctrl('p') => editor.go(editor.row.saturating_sub(1)),
			Key::Down | Key::Ctrl('n') => editor.go(editor.row + 1),
			Key::PageUp | Key::Ctrl('y') => editor.go(editor.row.saturating_sub(page)),
			Key::PageDown | Key::Ctrl('v') => editor.go(editor.row + page),
			Key::Left | Key::Ctrl('b') => editor.left(),
			Key::Right => {
				editor.right();
			},
			Key::WordLeft | Key::Alt('b') => {
				let line = &editor.lines[editor.row][..editor.at];
				let word = line.trim_end_matches(|c: char| !c.is_alphanumeric());
				editor.at = word.trim_end_matches(char::is_alphanumeric).len();
			},
			Key::WordRight | Key::Alt('f') => {
				let line = &editor.lines[editor.row][editor.at..];
				let rest = line.trim_start_matches(|c: char| !c.is_alphanumeric());
				let rest = rest.trim_start_matches(char::is_alphanumeric);
				editor.at += line.len() - rest.len();
			},
			Key::Home | Key::Ctrl('a') => editor.at = 0,
			Key::End | Key::Ctrl('e') => editor.at = editor.lines[editor.row].len(),
			Key::Enter => {
				// The next line starts where this one does.
				let line = &editor.lines[editor.row][..editor.at];
				let indent = &line[..line.len() - line.trim_start().len()];
				let text = format!("\n{indent}");
				editor.insert(&text);
			},
			Key::Tab => editor.insert("\t"),
			Key::Backspace => editor.backspace(),
			Key::Delete | Key::Ctrl('d') => {
				if editor.right() {
					editor.backspace();
				}
			},
			Key::Char(c) => editor.insert(c.encode_utf8(&mut [0; char::MAX_LEN_UTF8])),
			Key::Paste(text) => editor.insert(&text),
			_ => {},
		}
	}
}

pub(super) fn nano(cx: &mut Cx<'_>) -> Done {
	first(cx, false)
}

pub(super) fn vim(cx: &mut Cx<'_>) -> Done {
	first(cx, true)
}

/// Edits the first file named, at the line a `+N` before it names.
fn first(cx: &mut Cx<'_>, modal: bool) -> Done {
	let args = cx.args;
	let name = args.iter().find(|arg| !arg.starts_with(['-', '+']));
	edit(cx, name.map_or("", String::as_str), modal)
}

pub(super) fn open(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let Some(name) = args.iter().find(|arg| !arg.starts_with('-')) else {
		return cx.misused("name a file");
	};
	if name.starts_with("http://") || name.starts_with("https://") {
		write!(cx.io, "Tap to open: \x1b]8;;{name}\x1b\\{name}\x1b]8;;\x1b\\\n")?;
		return Ok(0);
	}
	let path = match cx.path(name) {
		Ok(path) if path.exists() || cx.command.name == "code" => path,
		Ok(_) => return cx.fail(&format!("The file {name} does not exist.")),
		Err(error) => return cx.trouble(name, &error),
	};
	if cx.io.is_screen() && !path.is_dir() && is_text(&path) {
		return edit(cx, name, false);
	}
	let shown = cx.shell.state.vfs.show(&path);
	write!(cx.io, "Tap to open in Tern: {}\n", link(&path, &shown))?;
	Ok(0)
}

/// Whether the file at `path` is text, or not there yet.
fn is_text(path: &Path) -> bool {
	fs::read(path).map_or(true, |bytes| std::str::from_utf8(&bytes).is_ok())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn editing_keeps_the_text_around_it() {
		let mut editor = Editor::new("x".to_owned(), "one\ntwo\n");
		editor.go(1);
		editor.at = 1;
		editor.insert("A\nB");
		assert_eq!(editor.text(), "one\ntA\nBwo\n");
		editor.at = 0;
		editor.backspace();
		assert_eq!(editor.text(), "one\ntABwo\n");
		for text in ["", "\n", "\n\n", "no end"] {
			assert_eq!(Editor::new(String::new(), text).text(), text);
		}
	}

	#[test]
	fn finding_goes_around_and_ignores_case() {
		let mut editor = Editor::new("x".to_owned(), "Ünder\nabc ü\n");
		editor.find("ü");
		assert_eq!((editor.row, editor.at), (1, 4));
		editor.find("ü");
		assert_eq!((editor.row, editor.at), (0, 0));
	}

	#[test]
	fn a_window_cuts_wide_characters_to_blanks() {
		assert_eq!(window("日本語", 1, 3), " 本");
		assert_eq!(window("\tx", 2, 9), "  x");
		assert_eq!(at_column("日本", 3), 3);
	}
}

//! The line editor: reads a line as zsh does ([`read`]).

use super::{
	complete::{Choice, Choices},
	keys::{Key, Term},
	screen::fit,
};

/// What stands before the line.
pub(super) struct Prompt {
	/// It as written, marks and colors included.
	pub(super) text:  String,
	/// Its columns, fewer than any terminal has.
	pub(super) width: usize,
}

/// How reading a line ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Line {
	/// The line.
	Typed(String),
	/// ⌃C.
	Interrupted,
	/// ⌃D on an empty line, or the terminal is gone.
	End,
}

/// Finds what could stand at the cursor: the line and the cursor's byte.
pub(super) type Complete<'a> = &'a dyn Fn(&str, usize) -> Choices;

/// A cell of the terminal, from the prompt's first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Place {
	/// Rows below the prompt's first.
	row: usize,
	/// Columns, up to the terminal's width: there, the next character wraps.
	col: usize,
}

impl Place {
	/// Where the cursor is after `cluster`, printed from here.
	fn after(self, cluster: &str, cols: usize) -> Self {
		if cluster == "\n" {
			return Self { row: self.row + 1, col: 0 };
		}
		let width = cells(cluster, self.col);
		if self.col + width > cols {
			Self { row: self.row + 1, col: width }
		} else {
			Self { row: self.row, col: self.col + width }
		}
	}

	/// The cell the cursor blinks in: past the last column, the next row's
	/// first.
	const fn cell(self, cols: usize) -> Self {
		if self.col >= cols {
			Self { row: self.row + 1, col: 0 }
		} else {
			self
		}
	}
}

/// Columns `cluster` takes at column `col`; a tab is drawn as blanks.
fn cells(cluster: &str, col: usize) -> usize {
	if cluster == "\t" {
		8 - col % 8
	} else {
		xutf::width_str(cluster)
	}
}

/// Choices shown below the line.
struct Menu {
	/// The choices.
	items:  Vec<Choice>,
	/// Where the word they replace starts.
	start:  usize,
	/// The one put in, once Tab goes through them.
	chosen: Option<usize>,
}

/// A line being edited.
struct Editor<'a> {
	/// The terminal.
	term:    &'a Term<'a>,
	/// What stands before the line.
	prompt:  &'a Prompt,
	/// The line.
	text:    String,
	/// The cursor's byte in it.
	at:      usize,
	/// The row the cursor was left in.
	row:     usize,
	/// Rows shown below the line.
	below:   Vec<String>,
	/// Text cut last.
	cut:     String,
	/// Whether the last key cut, so the next cut joins it.
	cutting: bool,
	/// Choices for the word at the cursor.
	menu:    Option<Menu>,
}

/// Whether `c` belongs to a word, as zsh has it.
fn in_word(c: char) -> bool {
	c.is_alphanumeric() || "*?_-.[]~=/&;!#$%^(){}<>".contains(c)
}

impl Editor<'_> {
	/// The byte where the word before the cursor starts.
	fn word_left(&self) -> usize {
		let text = self.text[..self.at].trim_end_matches(|c| !in_word(c));
		text.trim_end_matches(in_word).len()
	}

	/// The byte where the word after the cursor ends.
	fn word_right(&self) -> usize {
		let rest = self.text[self.at..].trim_start_matches(|c| !in_word(c));
		self.text.len() - rest.trim_start_matches(in_word).len()
	}

	/// The byte before the character before the cursor.
	fn before(&self) -> usize {
		xutf::grapheme_indices_str(&self.text[..self.at])
			.last()
			.map_or(0, |(at, _)| at)
	}

	/// The byte after the character at the cursor.
	fn after(&self) -> usize {
		self.at
			+ xutf::graphemes_str(&self.text[self.at..])
				.next()
				.map_or(0, str::len)
	}

	/// The bytes of the cursor's line in a text of several.
	fn line(&self) -> (usize, usize) {
		let start = self.text[..self.at].rfind('\n').map_or(0, |at| at + 1);
		let end = self.text[self.at..]
			.find('\n')
			.map_or(self.text.len(), |at| self.at + at);
		(start, end)
	}

	/// Takes `start..end` out and keeps it for ⌃Y, `joined` to a cut just
	/// before.
	fn cut(&mut self, start: usize, end: usize, joined: bool) {
		let cut: String = self.text.drain(start..end).collect();
		if !joined {
			self.cut = cut;
		} else if start < self.at {
			self.cut.insert_str(0, &cut);
		} else {
			self.cut.push_str(&cut);
		}
		self.at = start;
		self.cutting = true;
	}

	/// Puts `text` in at the cursor.
	fn insert(&mut self, text: &str) {
		self.text.insert_str(self.at, text);
		self.at += text.len();
	}

	/// Shows `text` with the cursor at its end.
	fn replace(&mut self, text: String) {
		self.at = text.len();
		self.text = text;
	}

	/// Columns of the terminal.
	fn cols(&self) -> usize {
		usize::from(self.term.tty.size().cols).max(2)
	}

	/// Draws the line again, the prompt too if `whole`.
	fn draw(&mut self, whole: bool) {
		let cols = self.cols();
		let start = Place { row: 0, col: self.prompt.width };
		let mut out = String::new();
		if self.row > 0 {
			out.push_str(&format!("\x1b[{}A", self.row));
		}
		out.push('\r');
		if whole {
			out.push_str("\x1b[J");
			out.push_str(&self.prompt.text);
		} else {
			if start.col > 0 {
				out.push_str(&format!("\x1b[{}C", start.col));
			}
			out.push_str("\x1b[J");
		}
		let (mut place, mut cursor) = (start, start);
		for (at, cluster) in xutf::grapheme_indices_str(&self.text) {
			if at == self.at {
				cursor = place;
			}
			match cluster {
				"\n" => out.push_str("\r\n"),
				"\t" => out.push_str(&" ".repeat(cells(cluster, place.col).min(cols))),
				_ => out.push_str(cluster),
			}
			place = place.after(cluster, cols);
		}
		if self.at == self.text.len() {
			cursor = place;
		}
		if place.col >= cols {
			// The terminal waits with the wrap until something follows.
			out.push_str(" \r");
			place = place.cell(cols);
		}
		for row in &self.below {
			out.push_str("\r\n");
			out.push_str(row);
		}
		let last = place.row + self.below.len();
		let cursor = cursor.cell(cols);
		if last > cursor.row {
			out.push_str(&format!("\x1b[{}A", last - cursor.row));
		}
		out.push('\r');
		if cursor.col > 0 {
			out.push_str(&format!("\x1b[{}C", cursor.col));
		}
		self.row = cursor.row;
		self.term.tty.write(out.as_bytes());
	}

	/// Leaves the line as it is and goes below it, after `end`.
	fn leave(&mut self, end: &str) {
		self.below.clear();
		self.at = self.text.len();
		self.draw(false);
		self.term.tty.write(format!("{end}\r\n").as_bytes());
		self.term.fresh.set(true);
	}

	/// Shows the menu's choices below the line, in columns.
	fn show_menu(&mut self) {
		self.below.clear();
		let Some(menu) = &self.menu else { return };
		let cols = self.cols();
		let widest = menu
			.items
			.iter()
			.map(|item| xutf::width_str(&item.label))
			.max()
			.unwrap_or(0);
		let width = (widest + 2).min(cols);
		let columns = ((cols + 2) / width).max(1);
		let rows = menu.items.len().div_ceil(columns);
		// Never so many that the line itself scrolls away.
		let most = (usize::from(self.term.tty.size().rows) / 2).max(2);
		// The page with the chosen one.
		let first = menu.chosen.map_or(0, |chosen| chosen % rows / most * most);
		for row in first..rows.min(first + most) {
			let mut text = String::new();
			for (i, item) in menu.items.iter().enumerate().skip(row).step_by(rows) {
				let label = fit(&item.label, cols - 1);
				let gap = " ".repeat(width.saturating_sub(xutf::width_str(label)));
				let color = if menu.chosen == Some(i) {
					"\x1b[7m"
				} else if label.ends_with('/') {
					"\x1b[34m"
				} else {
					""
				};
				text.push_str(&format!("{color}{label}\x1b[0m"));
				if i + rows < menu.items.len() {
					text.push_str(&gap);
				}
			}
			self.below.push(text);
		}
		if rows > most {
			let left = rows.saturating_sub(first + most) * columns;
			if left > 0 {
				self
					.below
					.push(format!("\x1b[2m… more: Tab goes on\x1b[0m"));
			}
		}
	}

	/// Tab: completes the word at the cursor, or goes on to the next choice
	/// (the one before with `back`).
	fn complete(&mut self, complete: Complete<'_>, back: bool) {
		if let Some(menu) = &mut self.menu {
			let count = menu.items.len();
			let next = match menu.chosen {
				None => {
					if back {
						count - 1
					} else {
						0
					}
				},
				Some(at) if back => (at + count - 1) % count,
				Some(at) => (at + 1) % count,
			};
			menu.chosen = Some(next);
			let (start, text) = (menu.start, menu.items[next].text.clone());
			self.text.replace_range(start..self.at, &text);
			self.at = start + text.len();
			self.show_menu();
			return;
		}
		let Choices { start, items } = complete(&self.text, self.at);
		match items.as_slice() {
			[] => self.term.tty.write(b"\x07"),
			[only] => {
				let end = if self.text[self.at..].starts_with(' ') {
					""
				} else {
					only.end.as_str()
				};
				let text = format!("{}{end}", only.text);
				self.text.replace_range(start..self.at, &text);
				self.at = start + text.len();
			},
			[first, rest @ ..] => {
				let mut len = first.text.len();
				for item in rest {
					let same = first
						.text
						.char_indices()
						.zip(item.text.chars())
						.find(|((_, a), b)| a != b);
					len = len.min(same.map_or(item.text.len(), |((at, _), _)| at));
				}
				let shared = first.text[..len].to_owned();
				if len > self.at - start {
					self.text.replace_range(start..self.at, &shared);
					self.at = start + len;
				}
				self.menu = Some(Menu { items, start, chosen: None });
				self.show_menu();
			},
		}
	}

	/// ⌃R: looks through `history` from the newest on; the key that ended
	/// it, still to be done.
	fn search(&mut self, history: &[String]) -> Option<Key> {
		let before = (self.text.clone(), self.at);
		let mut sought = String::new();
		// History before this line is still to be looked through.
		let mut from = history.len();
		loop {
			let found = |from: usize| {
				(!sought.is_empty())
					.then(|| {
						history[..from]
							.iter()
							.rposition(|line| line.contains(&sought))
					})
					.flatten()
			};
			let hit = found(from);
			if let Some(line) = hit {
				self.text.clone_from(&history[line]);
				self.at = self.text.find(&sought).unwrap_or(0);
			}
			let failed = if hit.is_none() && !sought.is_empty() {
				"failing "
			} else {
				""
			};
			let label = format!("{failed}bck-i-search: {sought}_");
			self.below = vec![fit(&label, self.cols() - 1).to_owned()];
			self.draw(false);
			let key = self.term.key();
			match key {
				Key::Ctrl('r') => {
					if let Some(line) = hit.filter(|&line| found(line).is_some()) {
						from = line;
					}
				},
				Key::Backspace => {
					sought.pop();
					from = history.len();
				},
				Key::Char(c) => {
					sought.push(c);
					from = hit.map_or(from, |line| line + 1);
				},
				Key::Ctrl('g' | 'c') | Key::Escape => {
					(self.text, self.at) = before;
					self.below.clear();
					return None;
				},
				key => {
					self.below.clear();
					return Some(key);
				},
			}
		}
	}
}

/// Reads a line at `prompt`, `history` a key away; without `complete` Tab
/// puts in blanks.
pub(super) fn read(
	term: &Term<'_>,
	prompt: &Prompt,
	history: &[String],
	complete: Option<Complete<'_>>,
) -> Line {
	/// Blanks for Tab where nothing completes.
	const INDENT: &str = "    ";
	let mut editor = Editor {
		term,
		prompt,
		text: String::new(),
		at: 0,
		row: 0,
		below: Vec::new(),
		cut: String::new(),
		cutting: false,
		menu: None,
	};
	// The history entry shown, and the line typed before going there.
	let mut place = history.len();
	let mut typed = String::new();
	editor.draw(true);
	let mut again: Option<Key> = None;
	loop {
		let key = again.take().unwrap_or_else(|| term.key());
		let cut_before = std::mem::take(&mut editor.cutting);
		if !matches!(key, Key::Tab | Key::BackTab) && editor.menu.take().is_some() {
			editor.below.clear();
			editor.draw(false);
		}
		match key {
			Key::Enter | Key::Ctrl('j' | 'm') => {
				editor.leave("");
				return Line::Typed(editor.text);
			},
			Key::Ctrl('c') => {
				editor.leave("^C");
				return Line::Interrupted;
			},
			Key::Hangup => return Line::End,
			Key::Ctrl('d') if editor.text.is_empty() => {
				editor.leave("");
				return Line::End;
			},
			Key::Resize => {
				editor.draw(true);
				continue;
			},
			Key::Ctrl('l') => {
				term.tty.write(b"\x1b[H\x1b[2J");
				editor.row = 0;
				editor.draw(true);
				continue;
			},
			Key::Char(c) => {
				let end = editor.at == editor.text.len();
				let column = Place { row: 0, col: prompt.width };
				editor.insert(c.encode_utf8(&mut [0; char::MAX_LEN_UTF8]));
				// Most typing is this: one more letter at the end of a short
				// line needs nothing drawn again.
				let cols = editor.cols();
				if end
					&& c.is_ascii()
					&& editor.text.len() + column.col < cols
					&& editor.text.is_ascii()
					&& !editor.text.contains(['\n', '\t'])
				{
					term.tty.write(&[c as u8]);
					continue;
				}
			},
			Key::Paste(text) => {
				// The line end a copied line brings along is no part of it.
				let text = text.strip_suffix('\n').unwrap_or(&text);
				editor.insert(text);
			},
			Key::Tab | Key::BackTab => match complete {
				Some(complete) => editor.complete(complete, key == Key::BackTab),
				None => editor.insert(INDENT),
			},
			Key::Left | Key::Ctrl('b') => editor.at = editor.before(),
			Key::Right | Key::Ctrl('f') => editor.at = editor.after(),
			Key::WordLeft | Key::Alt('b') => editor.at = editor.word_left(),
			Key::WordRight | Key::Alt('f') => editor.at = editor.word_right(),
			Key::Home | Key::Ctrl('a') => editor.at = editor.line().0,
			Key::End | Key::Ctrl('e') => editor.at = editor.line().1,
			Key::Backspace => {
				let start = editor.before();
				editor.text.replace_range(start..editor.at, "");
				editor.at = start;
			},
			Key::Delete | Key::Ctrl('d') => {
				let end = editor.after();
				editor.text.replace_range(editor.at..end, "");
			},
			Key::Ctrl('u') => editor.cut(0, editor.text.len(), cut_before),
			Key::Ctrl('k') => {
				let end = editor.line().1;
				editor.cut(editor.at, end, cut_before);
			},
			Key::Ctrl('w') => {
				let start = editor.word_left();
				editor.cut(start, editor.at, cut_before);
			},
			Key::Alt('d') => {
				let end = editor.word_right();
				editor.cut(editor.at, end, cut_before);
			},
			Key::Ctrl('y') => {
				let cut = editor.cut.clone();
				editor.insert(&cut);
			},
			Key::Ctrl('r') => again = editor.search(history),
			Key::Up | Key::Ctrl('p') => {
				let (start, _) = editor.line();
				if start > 0 {
					// A line up in a text of several.
					let column = editor.text[start..editor.at].chars().count();
					let above = editor.text[..start - 1].rfind('\n').map_or(0, |at| at + 1);
					editor.at = nth(&editor.text[above..start - 1], column) + above;
				} else if place > 0 {
					if place == history.len() {
						typed = std::mem::take(&mut editor.text);
					}
					place -= 1;
					editor.replace(history[place].clone());
				}
			},
			Key::Down | Key::Ctrl('n') => {
				let (start, end) = editor.line();
				if end < editor.text.len() {
					let column = editor.text[start..editor.at].chars().count();
					let next = &editor.text[end + 1..];
					let below = next.split('\n').next().unwrap_or(next);
					editor.at = nth(below, column) + end + 1;
				} else if place < history.len() {
					place += 1;
					editor.replace(match history.get(place) {
						Some(line) => line.clone(),
						None => std::mem::take(&mut typed),
					});
				}
			},
			_ => continue,
		}
		editor.draw(false);
	}
}

/// The byte of the character `count` of `line`, or its end.
fn nth(line: &str, count: usize) -> usize {
	line
		.char_indices()
		.nth(count)
		.map_or(line.len(), |(at, _)| at)
}

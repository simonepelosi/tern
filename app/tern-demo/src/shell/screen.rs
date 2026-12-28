//! What programs that take the whole terminal share ([`Screen`]).

use super::keys::{Key, Term};

/// The terminal taken over by a program; gives it back when dropped.
pub(super) struct Screen<'a> {
	/// The terminal.
	term: &'a Term<'a>,
}

impl<'a> Screen<'a> {
	/// Takes `term` over.
	pub(super) fn enter(term: &'a Term<'a>) -> Self {
		term.tty.write(b"\x1b[?1049h\x1b[H\x1b[2J");
		Self { term }
	}

	/// The next key.
	pub(super) fn key(&self) -> Key {
		self.term.key()
	}

	/// The size: columns and rows, at least one of each.
	pub(super) fn size(&self) -> (usize, usize) {
		let size = self.term.tty.size();
		(usize::from(size.cols).max(1), usize::from(size.rows).max(1))
	}

	/// Shows `rows` from the top, none wider than the screen, and `bar` in
	/// the last row; the cursor at `cursor`, a column and a row, or hidden.
	pub(super) fn draw(&self, rows: &[String], bar: &str, cursor: Option<(usize, usize)>) {
		let (_, height) = self.size();
		let mut out = String::from("\x1b[?25l\x1b[H");
		for i in 0..height.saturating_sub(1) {
			if let Some(row) = rows.get(i) {
				out.push_str(row);
			}
			out.push_str("\x1b[0m\x1b[K\r\n");
		}
		out.push_str(bar);
		out.push_str("\x1b[0m\x1b[K");
		if let Some((col, row)) = cursor {
			out.push_str(&format!("\x1b[{};{}H\x1b[?25h", row + 1, col + 1));
		}
		self.term.tty.write(out.as_bytes());
	}

	/// Asks for a line in the last row after `label`; `None` when the user
	/// leaves it.
	pub(super) fn ask(&self, label: &str) -> Option<String> {
		let mut text = String::new();
		loop {
			let (cols, rows) = self.size();
			let line = format!("{label}{text}");
			let line = fit_end(&line, cols - 1);
			self
				.term
				.tty
				.write(format!("\x1b[{rows};1H\x1b[0m{line}\x1b[K\x1b[?25h").as_bytes());
			match self.key() {
				Key::Enter => return Some(text),
				Key::Escape | Key::Ctrl('c' | 'g') | Key::Hangup => return None,
				Key::Backspace => {
					let at = xutf::grapheme_indices_str(&text).last()?.0;
					text.truncate(at);
				},
				Key::Char(c) => text.push(c),
				Key::Paste(more) => text.extend(more.chars().filter(|c| !c.is_control())),
				_ => {},
			}
		}
	}
}

impl Drop for Screen<'_> {
	fn drop(&mut self) {
		self.term.tty.write(b"\x1b[?25h\x1b[?1049l");
		self.term.fresh.set(true);
	}
}

/// The start of `text` that fits in `cols` columns.
pub(super) fn fit(text: &str, cols: usize) -> &str {
	let mut width = 0;
	for (at, cluster) in xutf::grapheme_indices_str(text) {
		width += xutf::width_str(cluster);
		if width > cols {
			return &text[..at];
		}
	}
	text
}

/// The end of `text` that fits in `cols` columns.
pub(super) fn fit_end(text: &str, cols: usize) -> &str {
	let mut width = 0;
	for (at, cluster) in xutf::grapheme_indices_str(text).rev() {
		width += xutf::width_str(cluster);
		if width > cols {
			return &text[at + cluster.len()..];
		}
	}
	text
}

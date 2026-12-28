//! What the user presses, read from the terminal's bytes ([`Term::key`]).

use std::{
	cell::{Cell, RefCell},
	time::Duration,
};

use crate::{Event, Tty};

/// How long the rest of an escape sequence may take before a lone Escape is
/// the Escape key.
const ESCAPE_WAIT: Duration = Duration::from_millis(40);

/// How long the rest of a bracketed paste may take.
const PASTE_WAIT: Duration = Duration::from_secs(2);

/// A key press, or what else a terminal tells its program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Key {
	/// A character.
	Char(char),
	/// Control with a letter, lowercase.
	Ctrl(char),
	/// Alt with a character.
	Alt(char),
	/// Return.
	Enter,
	/// Tab.
	Tab,
	/// Shift with Tab.
	BackTab,
	/// Backspace.
	Backspace,
	/// Forward delete.
	Delete,
	/// Up.
	Up,
	/// Down.
	Down,
	/// Left.
	Left,
	/// Right.
	Right,
	/// Left by a word.
	WordLeft,
	/// Right by a word.
	WordRight,
	/// Start of line.
	Home,
	/// End of line.
	End,
	/// A page up.
	PageUp,
	/// A page down.
	PageDown,
	/// Escape.
	Escape,
	/// Pasted text, its lines ending in `\n`.
	Paste(String),
	/// The terminal has a new size.
	Resize,
	/// The terminal is gone.
	Hangup,
}

/// The terminal as the shell and its commands use it.
pub(super) struct Term<'a> {
	/// The terminal.
	pub(super) tty:   &'a Tty,
	/// Whether the last thing written ended a line.
	pub(super) fresh: Cell<bool>,
	/// Bytes received and not read as keys yet.
	bytes:            RefCell<Vec<u8>>,
}

/// What the start of a run of bytes is.
#[derive(Debug, PartialEq, Eq)]
enum Read {
	/// A key and the bytes it took.
	Key(Key, usize),
	/// Bytes that are no key.
	Skip(usize),
	/// More bytes are needed.
	Partial,
}

impl<'a> Term<'a> {
	/// The terminal `tty`.
	pub(super) fn new(tty: &'a Tty) -> Self {
		Self { tty, fresh: Cell::new(true), bytes: RefCell::default() }
	}

	/// Prints `bytes` as a program's output, each `\n` starting a line.
	pub(super) fn print(&self, bytes: &[u8]) {
		let Some(&last) = bytes.last() else { return };
		let mut out = Vec::with_capacity(bytes.len() + bytes.len() / 16);
		for line in bytes.split_inclusive(|&b| b == b'\n') {
			match line.strip_suffix(b"\n") {
				Some(line) => {
					out.extend_from_slice(line);
					out.extend_from_slice(b"\r\n");
				},
				None => out.extend_from_slice(line),
			}
		}
		self.tty.write(&out);
		self.fresh.set(last == b'\n');
	}

	/// Waits for the next key.
	pub(super) fn key(&self) -> Key {
		loop {
			if let Some(key) = self.key_within(Duration::from_hours(24)) {
				return key;
			}
		}
	}

	/// Waits up to `wait` for the next key.
	pub(super) fn key_within(&self, wait: Duration) -> Option<Key> {
		loop {
			let read = {
				let mut bytes = self.bytes.borrow_mut();
				let read = read(&bytes);
				if let Read::Key(_, used) | Read::Skip(used) = read {
					bytes.drain(..used);
				}
				read
			};
			let (wait, waiting) = match read {
				Read::Key(key, _) => return Some(key),
				Read::Skip(_) => continue,
				Read::Partial => {
					let bytes = self.bytes.borrow();
					if bytes.is_empty() {
						(wait, false)
					} else if bytes.starts_with(b"\x1b[200~") {
						(PASTE_WAIT, true)
					} else {
						(ESCAPE_WAIT, true)
					}
				},
			};
			match self.tty.next_within(wait) {
				Some(Event::Input(more)) => self.bytes.borrow_mut().extend_from_slice(&more),
				Some(Event::Paste(text)) => return Some(Key::Paste(pasted(&text))),
				Some(Event::Resize(_)) => return Some(Key::Resize),
				Some(Event::Hangup) => return Some(Key::Hangup),
				None if waiting => {
					// The rest never came: take what is there for what it is.
					let mut bytes = self.bytes.borrow_mut();
					if bytes.starts_with(b"\x1b[200~") {
						let text = pasted(&String::from_utf8_lossy(&bytes[6..]));
						bytes.clear();
						return Some(Key::Paste(text));
					}
					if bytes.remove(0) == 0x1b {
						return Some(Key::Escape);
					}
				},
				None => return None,
			}
		}
	}
}

/// Pasted `text` with its line ends as `\n` and without control characters.
fn pasted(text: &str) -> String {
	text
		.replace("\r\n", "\n")
		.replace('\r', "\n")
		.chars()
		.filter(|&c| !c.is_control() || c == '\n' || c == '\t')
		.collect()
}

/// Reads the first key of `bytes`.
fn read(bytes: &[u8]) -> Read {
	let Some(&first) = bytes.first() else {
		return Read::Partial;
	};
	match first {
		b'\r' | b'\n' => Read::Key(Key::Enter, 1),
		b'\t' => Read::Key(Key::Tab, 1),
		0x7f | 0x08 => Read::Key(Key::Backspace, 1),
		0x1b => escape(bytes),
		0x01..=0x1a => Read::Key(Key::Ctrl(char::from(first | 0x60)), 1),
		0x00..=0x1f => Read::Key(Key::Ctrl(char::from(first | 0x40)), 1),
		_ => match character(bytes) {
			Ok(Some((c, used))) => Read::Key(Key::Char(c), used),
			Ok(None) => Read::Partial,
			Err(used) => Read::Skip(used),
		},
	}
}

/// The character `bytes` starts with and its length, `None` when it is cut
/// short; the length of what is no character as an error.
fn character(bytes: &[u8]) -> Result<Option<(char, usize)>, usize> {
	let start = &bytes[..bytes.len().min(char::MAX_LEN_UTF8)];
	let valid = match std::str::from_utf8(start) {
		Ok(text) => text,
		Err(error) if error.valid_up_to() > 0 => {
			std::str::from_utf8(&start[..error.valid_up_to()]).unwrap_or_default()
		},
		Err(error) => return error.error_len().map_or(Ok(None), Err),
	};
	Ok(valid.chars().next().map(|c| (c, c.len_utf8())))
}

/// Reads an escape sequence.
fn escape(bytes: &[u8]) -> Read {
	match bytes.get(1) {
		None => Read::Partial,
		Some(b'[') => control(bytes),
		Some(b'O') => match bytes.get(2) {
			None => Read::Partial,
			Some(&last) => arrow(last, 1).map_or(Read::Skip(3), |key| Read::Key(key, 3)),
		},
		Some(0x1b) => Read::Key(Key::Escape, 1),
		Some(0x7f | 0x08) => Read::Key(Key::Ctrl('w'), 2),
		Some(b) if *b < 0x20 => Read::Key(Key::Escape, 1),
		Some(_) => match character(&bytes[1..]) {
			Ok(Some((c, used))) => Read::Key(Key::Alt(c), used + 1),
			Ok(None) => Read::Partial,
			Err(used) => Read::Skip(used + 1),
		},
	}
}

/// Reads a control sequence (`ESC [`).
fn control(bytes: &[u8]) -> Read {
	const PASTE_END: &[u8] = b"\x1b[201~";
	let Some(end) = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
		return Read::Partial;
	};
	let used = end + 3;
	let params = std::str::from_utf8(&bytes[2..end + 2]).unwrap_or_default();
	let mut numbers = params.split(';').map(|n| n.parse::<u32>().unwrap_or(1));
	let (first, modifiers) = (numbers.next().unwrap_or(1), numbers.next().unwrap_or(1));
	let key = match (bytes[end + 2], first) {
		(b'~', 200) => {
			let body = &bytes[used..];
			return match body.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
				Some(at) => Read::Key(
					Key::Paste(pasted(&String::from_utf8_lossy(&body[..at]))),
					used + at + PASTE_END.len(),
				),
				None => Read::Partial,
			};
		},
		(b'~', 1 | 7) => Some(Key::Home),
		(b'~', 4 | 8) => Some(Key::End),
		(b'~', 3) => Some(Key::Delete),
		(b'~', 5) => Some(Key::PageUp),
		(b'~', 6) => Some(Key::PageDown),
		(b'Z', _) => Some(Key::BackTab),
		(last, _) => arrow(last, modifiers),
	};
	key.map_or(Read::Skip(used), |key| Read::Key(key, used))
}

/// The cursor key a sequence ending in `last` names.
const fn arrow(last: u8, modifiers: u32) -> Option<Key> {
	Some(match last {
		b'A' => Key::Up,
		b'B' => Key::Down,
		b'C' if modifiers > 2 => Key::WordRight,
		b'D' if modifiers > 2 => Key::WordLeft,
		b'C' => Key::Right,
		b'D' => Key::Left,
		b'H' => Key::Home,
		b'F' => Key::End,
		b'M' => Key::Enter,
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn keys(chunks: &[&[u8]]) -> Vec<Key> {
		let (tx, rx) = flume::unbounded();
		for chunk in chunks {
			tx.send(Event::Input(chunk.to_vec())).unwrap();
		}
		let tty = Tty::new(crate::Size { cols: 80, rows: 24 }, rx, |_| {});
		let term = Term::new(&tty);
		std::iter::from_fn(|| term.key_within(Duration::ZERO)).collect()
	}

	#[test]
	fn keys_split_between_reads_arrive_whole() {
		assert_eq!(
			keys(&[b"\xe6\x97", b"\xa5\x1b", b"[1;3", b"D\x1b[200~a\rb", b"\x1b[201~\x01"]),
			[Key::Char('日'), Key::WordLeft, Key::Paste("a\nb".to_owned()), Key::Ctrl('a'),]
		);
	}

	#[test]
	fn a_lone_escape_and_unknown_sequences_do_not_eat_what_follows() {
		assert_eq!(keys(&[b"\x1b[?62;c\x1bbx\x1b"]), [Key::Alt('b'), Key::Char('x'), Key::Escape]);
	}
}

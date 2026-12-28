//! The program's [`Tty`] as the terminal of a [`tern_sdk::Session`].

use std::{collections::VecDeque, io, time::Duration};

use tern_sdk::term::Terminal;

use crate::{Event, Tty};

/// A session's end of the terminal.
pub(super) struct Link {
	/// The terminal.
	tty:  Tty,
	/// Input the session has not read yet.
	rest: VecDeque<u8>,
}

impl Link {
	/// The session's end of `tty`.
	pub(super) const fn new(tty: Tty) -> Self {
		Self { tty, rest: VecDeque::new() }
	}
}

impl Terminal for Link {
	fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
		self.tty.write(bytes);
		Ok(())
	}

	fn read(&mut self, buf: &mut [u8], timeout: Option<Duration>) -> io::Result<Option<usize>> {
		if self.rest.is_empty() {
			let event = match timeout {
				Some(wait) => self.tty.next_within(wait),
				None => Some(self.tty.next()),
			};
			match event {
				None | Some(Event::Resize(_)) => return Ok(None),
				Some(Event::Hangup) => return Ok(Some(0)),
				Some(Event::Input(bytes)) => self.rest.extend(bytes),
				// Bracketed, so the key decoder tells it from typing.
				Some(Event::Paste(text)) => {
					self.rest.extend(b"\x1b[200~");
					self.rest.extend(text.into_bytes());
					self.rest.extend(b"\x1b[201~");
				},
			}
		}
		let count = self.rest.len().min(buf.len());
		for (to, byte) in buf.iter_mut().zip(self.rest.drain(..count)) {
			*to = byte;
		}
		// Nothing arrived in an empty write; 0 would mean the end of input.
		Ok((count > 0).then_some(count))
	}
}

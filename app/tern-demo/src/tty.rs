//! A program's side of its terminal ([`Tty`]).

use std::{
	cell::{Cell, RefCell},
	collections::VecDeque,
	rc::Rc,
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError};

/// A terminal's size in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
	/// Columns.
	pub cols: u16,
	/// Rows.
	pub rows: u16,
}

/// What a terminal tells its program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
	/// Bytes the user typed or the terminal answered with.
	Input(Vec<u8>),
	/// Text the user pasted.
	Paste(String),
	/// The terminal has a new size ([`Tty::size`] says it already).
	Resize(Size),
	/// The terminal is gone: the program should return.
	Hangup,
}

/// A program's terminal. Writing never blocks; reading blocks the program's
/// own thread. A clone is the same terminal.
#[derive(Clone)]
pub struct Tty(Rc<Inner>);

/// The terminal every clone of a [`Tty`] shares.
struct Inner {
	/// What the terminal said, oldest first.
	events: Receiver<Event>,
	/// Events read ahead while the program was busy ([`Tty::pause`]).
	ahead:  RefCell<VecDeque<Event>>,
	/// The size now.
	size:   Cell<Size>,
	/// Whether the terminal hung up.
	gone:   Cell<bool>,
	/// Takes the program's output.
	out:    Box<dyn Fn(&[u8]) + Send>,
}

impl Tty {
	/// A terminal of `size` whose events come from `events` and whose output
	/// goes to `out`.
	pub(crate) fn new(
		size: Size,
		events: Receiver<Event>,
		out: impl Fn(&[u8]) + Send + 'static,
	) -> Self {
		Self(Rc::new(Inner {
			events,
			ahead: RefCell::default(),
			size: Cell::new(size),
			gone: Cell::new(false),
			out: Box::new(out),
		}))
	}

	/// Writes `bytes` as they are; a new line is `\r\n`, as no line
	/// discipline stands between.
	pub fn write(&self, bytes: &[u8]) {
		if !bytes.is_empty() && !self.0.gone.get() {
			(self.0.out)(bytes);
		}
	}

	/// Writes `text` with each `\n` as a new line at the first column.
	pub fn print(&self, text: &str) {
		self.write(text.replace('\n', "\r\n").as_bytes());
	}

	/// The size now.
	pub fn size(&self) -> Size {
		self.0.size.get()
	}

	/// Whether the terminal hung up.
	pub fn is_gone(&self) -> bool {
		self.0.gone.get()
	}

	/// Waits for the next event; [`Event::Hangup`] for good once the
	/// terminal is gone.
	pub fn next(&self) -> Event {
		if let Some(event) = self.0.ahead.borrow_mut().pop_front() {
			return event;
		}
		if self.0.gone.get() {
			return Event::Hangup;
		}
		let event = self.0.events.recv().unwrap_or(Event::Hangup);
		self.note(&event);
		event
	}

	/// Waits up to `wait` for the next event.
	pub fn next_within(&self, wait: Duration) -> Option<Event> {
		if let Some(event) = self.0.ahead.borrow_mut().pop_front() {
			return Some(event);
		}
		self.receive(wait)
	}

	/// Spends `time` as a busy program does, keeping what is typed for
	/// later. `false` as soon as the user interrupts with ⌃C (taken) or the
	/// terminal is gone.
	#[must_use]
	pub fn pause(&self, time: Duration) -> bool {
		const INTERRUPT: u8 = 0x03;
		let end = Instant::now() + time;
		loop {
			match self.receive(end.saturating_duration_since(Instant::now())) {
				None if self.0.gone.get() => return false,
				None => return true,
				Some(Event::Hangup) => return false,
				Some(Event::Input(bytes)) if bytes.contains(&INTERRUPT) => return false,
				Some(event) => self.0.ahead.borrow_mut().push_back(event),
			}
		}
	}

	/// The next event from the terminal itself within `wait`.
	fn receive(&self, wait: Duration) -> Option<Event> {
		if self.0.gone.get() {
			return Some(Event::Hangup);
		}
		let event = match self.0.events.recv_timeout(wait) {
			Ok(event) => event,
			Err(RecvTimeoutError::Timeout) => return None,
			Err(RecvTimeoutError::Disconnected) => Event::Hangup,
		};
		self.note(&event);
		Some(event)
	}

	/// Takes in what `event` says about the terminal.
	fn note(&self, event: &Event) {
		match event {
			Event::Resize(size) => self.0.size.set(*size),
			Event::Hangup => self.0.gone.set(true),
			Event::Input(_) | Event::Paste(_) => {},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn tty() -> (flume::Sender<Event>, Tty) {
		let (tx, rx) = flume::unbounded();
		(tx, Tty::new(Size { cols: 80, rows: 24 }, rx, |_| {}))
	}

	#[test]
	fn a_pause_keeps_typing_for_later() {
		let (tx, tty) = tty();
		tx.send(Event::Input(b"ls".to_vec())).unwrap();
		tx.send(Event::Resize(Size { cols: 40, rows: 10 })).unwrap();
		assert!(tty.pause(Duration::from_millis(5)));
		assert_eq!(tty.size(), Size { cols: 40, rows: 10 });
		assert_eq!(tty.next(), Event::Input(b"ls".to_vec()));
	}

	#[test]
	fn an_interrupt_or_a_hangup_ends_a_pause() {
		let (tx, tty) = tty();
		tx.send(Event::Input(vec![0x03])).unwrap();
		assert!(!tty.pause(Duration::from_secs(60)));
		drop(tx);
		assert!(!tty.pause(Duration::from_secs(60)));
		assert_eq!(tty.next(), Event::Hangup);
		assert!(tty.is_gone());
	}
}

//! What a command reads and writes ([`Io`]), and what stops it ([`Halt`],
//! [`Cancel`]).

use std::{
	fmt, fs, io,
	io::{Read, Write},
	sync::Arc,
	time::{Duration, Instant},
};

use flume::{Receiver, RecvTimeoutError, Sender};
use parking_lot::{Condvar, Mutex};

use super::keys::{Key, Term};

/// Output kept back before it is written, unless the command waits or ends.
const BUFFER: usize = 8 * 1024;
/// Bytes a command sends the terminal before it rests for [`REST`]: the
/// terminal takes all it is sent, so a runaway command would fill memory.
const BURST: usize = 256 * 1024;
/// How long a command that floods the terminal rests.
const REST: Duration = Duration::from_millis(20);
/// How often a command that waits looks whether it was stopped.
const LOOK: Duration = Duration::from_millis(100);
/// How often a busy command looks whether the user interrupts it.
const BUSY_LOOK: Duration = Duration::from_millis(15);
/// Chunks a pipe holds before its writer waits.
pub(super) const PIPE: usize = 16;
/// The signal ⌃C sends.
pub(super) const INTERRUPT: i32 = 2;

/// Why a command stopped before its end.
#[derive(Debug)]
pub(super) enum Halt {
	/// A signal: ⌃C, `kill`, or a terminal that is gone.
	Signal(i32),
	/// Nothing reads what it writes any more.
	Closed,
	/// Writing failed.
	Write(io::Error),
}

/// A command's exit code, or why it stopped.
pub(super) type Done<T = i32> = Result<T, Halt>;

/// Stops every command of one command line.
#[derive(Default)]
pub(super) struct Cancel {
	/// The signal that stopped them.
	signal: Mutex<Option<i32>>,
	/// Wakes sleepers.
	sent:   Condvar,
}

impl Cancel {
	/// Sends `signal`.
	pub(super) fn send(&self, signal: i32) {
		self.signal.lock().get_or_insert(signal);
		self.sent.notify_all();
	}

	/// The signal sent, if any.
	pub(super) fn signal(&self) -> Option<i32> {
		*self.signal.lock()
	}

	/// Sleeps for `time` or until a signal comes.
	fn sleep(&self, time: Duration) {
		let end = Instant::now() + time;
		let mut signal = self.signal.lock();
		while signal.is_none() && !self.sent.wait_until(&mut signal, end).timed_out() {}
	}
}

/// Where a command reads from.
pub(super) enum Source {
	/// The keyboard.
	Keyboard,
	/// Nothing.
	Empty,
	/// Text of the command line itself.
	Text(Vec<u8>),
	/// A file.
	File(fs::File),
	/// The command before it.
	Pipe(Receiver<Vec<u8>>),
}

/// Where a command writes to.
#[derive(Clone)]
pub(super) enum Sink {
	/// The terminal.
	Screen,
	/// Nowhere.
	Null,
	/// A file; clones share its place in it.
	File(Arc<fs::File>),
	/// The command after it, or the terminal of the command line it is
	/// part of.
	Pipe(Sender<Vec<u8>>),
	/// Kept, for `$(…)`.
	Kept(Arc<Mutex<Vec<u8>>>),
}

/// A command's input and output.
pub(super) struct Io<'a> {
	/// The terminal, for a command that runs in front.
	term:              Option<&'a Term<'a>>,
	/// Input.
	source:            Source,
	/// Input received and not read yet.
	ahead:             Vec<u8>,
	/// Output.
	pub(super) out:    Sink,
	/// Error output.
	pub(super) err:    Sink,
	/// Output not written yet.
	buffer:            Vec<u8>,
	/// Bytes sent to the terminal since the last rest.
	burst:             usize,
	/// What stops the command.
	pub(super) cancel: &'a Arc<Cancel>,
	/// When it last looked for an interrupt.
	looked:            Instant,
}

impl<'a> Io<'a> {
	/// Input from `source`, output to `out` and `err`.
	pub(super) fn new(
		term: Option<&'a Term<'a>>,
		source: Source,
		out: Sink,
		err: Sink,
		cancel: &'a Arc<Cancel>,
	) -> Self {
		Self {
			term,
			source,
			ahead: Vec::new(),
			out,
			err,
			buffer: Vec::new(),
			burst: 0,
			cancel,
			looked: Instant::now(),
		}
	}

	/// Its input and output, for a command that runs instead.
	pub(super) fn into_parts(self) -> (Source, Sink, Sink) {
		(self.source, self.out, self.err)
	}

	/// The terminal when output goes to it.
	pub(super) fn screen(&self) -> Option<&'a Term<'a>> {
		self.term.filter(|_| self.is_screen())
	}

	/// Whether output goes to the terminal.
	pub(super) const fn is_screen(&self) -> bool {
		matches!(self.out, Sink::Screen)
	}

	/// Whether input comes from the keyboard.
	pub(super) const fn is_keyboard(&self) -> bool {
		matches!(self.source, Source::Keyboard)
	}

	/// Whether input is a file, a pipe or text, rather than typed or none.
	pub(super) const fn is_fed(&self) -> bool {
		!matches!(self.source, Source::Keyboard | Source::Empty)
	}

	/// Columns to lay output out in: the terminal's, or 80 elsewhere.
	pub(super) fn cols(&self) -> usize {
		self
			.screen()
			.map_or(80, |term| usize::from(term.tty.size().cols).max(1))
	}

	/// Writes `bytes` as output.
	pub(super) fn write(&mut self, bytes: &[u8]) -> Done<()> {
		self.buffer.extend_from_slice(bytes);
		if self.buffer.len() >= BUFFER {
			self.flush()?;
		}
		self.look()
	}

	/// Writes formatted text as output; makes `write!(io, …)` work.
	pub(super) fn write_fmt(&mut self, text: fmt::Arguments<'_>) -> Done<()> {
		self.buffer.write_fmt(text).map_err(Halt::Write)?;
		self.write(&[])
	}

	/// Sends what is kept back.
	pub(super) fn flush(&mut self) -> Done<()> {
		if self.buffer.is_empty() {
			return Ok(());
		}
		let bytes = std::mem::take(&mut self.buffer);
		if self.is_screen() {
			self.burst += bytes.len();
		}
		let out = self.out.clone();
		self.send(&out, bytes)?;
		if self.burst >= BURST {
			self.burst = 0;
			self.sleep(REST)?;
		}
		Ok(())
	}

	/// Writes `text` as error output, after the output before it.
	pub(super) fn error(&mut self, text: &str) -> Done<()> {
		self.flush()?;
		let err = self.err.clone();
		self.send(&err, text.as_bytes().to_vec())
	}

	/// Writes `bytes` to `sink`.
	fn send(&self, sink: &Sink, bytes: Vec<u8>) -> Done<()> {
		match sink {
			Sink::Screen => {
				if let Some(term) = self.term {
					term.print(&bytes);
				}
				Ok(())
			},
			Sink::Null => Ok(()),
			Sink::File(file) => (&**file).write_all(&bytes).map_err(Halt::Write),
			Sink::Pipe(next) => next.send(bytes).map_err(|_| Halt::Closed),
			Sink::Kept(kept) => {
				kept.lock().extend_from_slice(&bytes);
				Ok(())
			},
		}
	}

	/// Whether the command was stopped, for work that writes little: call it
	/// per file or per some lines.
	pub(super) fn look(&mut self) -> Done<()> {
		if self.looked.elapsed() < BUSY_LOOK {
			return Ok(());
		}
		self.wait(Duration::ZERO)
	}

	/// Rests for `time`, output so far shown.
	pub(super) fn sleep(&mut self, time: Duration) -> Done<()> {
		self.flush()?;
		let end = Instant::now() + time;
		loop {
			let left = end.saturating_duration_since(Instant::now());
			self.wait(left.min(LOOK))?;
			if left <= LOOK {
				return Ok(());
			}
		}
	}

	/// Waits for `time` unless stopped.
	fn wait(&mut self, time: Duration) -> Done<()> {
		if let Some(term) = self.term {
			if !term.tty.pause(time) {
				if !term.tty.is_gone() {
					term.print(b"^C\n");
				}
				self.cancel.send(INTERRUPT);
			}
		} else if !time.is_zero() {
			self.cancel.sleep(time);
		}
		self.looked = Instant::now();
		self
			.cancel
			.signal()
			.map_or(Ok(()), |signal| Err(Halt::Signal(signal)))
	}

	/// The next bytes of input; `None` at its end.
	pub(super) fn read(&mut self) -> Done<Option<Vec<u8>>> {
		if !self.ahead.is_empty() {
			return Ok(Some(std::mem::take(&mut self.ahead)));
		}
		self.flush()?;
		loop {
			match &mut self.source {
				Source::Empty => return Ok(None),
				Source::Text(text) => {
					let text = std::mem::take(text);
					self.source = Source::Empty;
					return Ok((!text.is_empty()).then_some(text));
				},
				Source::File(file) => {
					let mut bytes = vec![0; 64 * 1024];
					let read = file.read(&mut bytes).unwrap_or(0);
					bytes.truncate(read);
					self.look()?;
					return Ok((read > 0).then_some(bytes));
				},
				Source::Pipe(before) => match before.recv_timeout(LOOK) {
					Ok(bytes) => return Ok(Some(bytes)),
					Err(RecvTimeoutError::Disconnected) => {
						self.source = Source::Empty;
						return Ok(None);
					},
					Err(RecvTimeoutError::Timeout) => {},
				},
				Source::Keyboard => {
					let Some(term) = self.term else {
						return Ok(None);
					};
					let line = typed_line(term).inspect_err(|_| self.cancel.send(INTERRUPT))?;
					return Ok((!line.is_empty()).then(|| line.into_bytes()));
				},
			}
			self.wait(Duration::ZERO)?;
		}
	}

	/// The next line of input with its `\n`; `None` at its end.
	pub(super) fn read_line(&mut self) -> Done<Option<Vec<u8>>> {
		let mut line = Vec::new();
		while let Some(mut bytes) = self.read()? {
			if let Some(end) = bytes.iter().position(|&b| b == b'\n') {
				self.ahead = bytes.split_off(end + 1);
				line.append(&mut bytes);
				return Ok(Some(line));
			}
			line.append(&mut bytes);
		}
		Ok((!line.is_empty()).then_some(line))
	}

	/// All of the input left.
	pub(super) fn read_all(&mut self) -> Done<Vec<u8>> {
		let mut all = Vec::new();
		while let Some(mut bytes) = self.read()? {
			all.append(&mut bytes);
		}
		Ok(all)
	}
}

/// Reads a line typed at a running command, as a terminal in its normal mode
/// does: with its `\n`, empty at ⌃D.
pub(super) fn typed_line(term: &Term<'_>) -> Done<String> {
	let mut line = String::new();
	loop {
		match term.key() {
			Key::Enter => {
				term.print(b"\n");
				line.push('\n');
				return Ok(line);
			},
			Key::Ctrl('d') => return Ok(line),
			Key::Ctrl('c') => {
				term.print(b"^C\n");
				return Err(Halt::Signal(INTERRUPT));
			},
			Key::Hangup => return Err(Halt::Signal(INTERRUPT)),
			Key::Backspace => {
				if let Some((at, last)) = xutf::grapheme_indices_str(&line).last() {
					term
						.tty
						.write("\x08 \x08".repeat(xutf::width_str(last)).as_bytes());
					line.truncate(at);
				}
			},
			Key::Ctrl('u') => {
				term
					.tty
					.write("\x08 \x08".repeat(xutf::width_str(&line)).as_bytes());
				line.clear();
			},
			Key::Char(c) => {
				line.push(c);
				term.print(c.encode_utf8(&mut [0; char::MAX_LEN_UTF8]).as_bytes());
			},
			Key::Paste(text) => {
				term.print(text.as_bytes());
				line.push_str(&text);
				if text.ends_with('\n') {
					return Ok(line);
				}
			},
			_ => {},
		}
	}
}

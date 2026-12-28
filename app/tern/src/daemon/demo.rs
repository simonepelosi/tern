//! The demo computer's session daemon: [`tern_demo::Machine`] served by the
//! real daemon on a thread of this process, for a device that has no
//! computer to connect to yet.
//!
//! [`connect`] stands where a network connection to a host does
//! ([`remote::connect_with`](super::remote::connect_with) with
//! [`HostSpec::demo`](super::remote::HostSpec::demo)), so a window saves,
//! shows and reconnects to the demo computer as to any other host. The
//! daemon listens on no socket: each connection is one end of a socket pair
//! handed to it. It ends some time after its last window left, as every
//! daemon does, and the next connection starts another.

use std::{
	io,
	path::{Path, PathBuf},
	sync::Arc,
};

use flume::{Receiver, Sender};
use parking_lot::Mutex;
use stencil_term::{Config, Inbox, Link, Screen, Terminal};
use stencil_thread::Wake;
use tern_demo::{Launch, Machine, Process, Size};

use super::{
	client::{Client, Welcome},
	server,
	transport::Stream,
};

/// The daemon started last.
static RUNNING: Mutex<Option<Way>> = Mutex::new(None);

/// The way in to a running daemon.
struct Way {
	/// Where its computer is kept.
	dir:     PathBuf,
	/// Takes connections; sending fails once the daemon ended.
	windows: Sender<Stream>,
}

/// The home directory of the machine that was started last.
static HOME: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The home directory of the demo computer's user, once it ran.
pub fn home() -> Option<PathBuf> {
	HOME.lock().clone()
}

/// The demo computer as its daemon serves it.
pub(super) struct Demo {
	/// The machine.
	pub(super) machine: Arc<Machine>,
	/// Connections handed to the daemon.
	pub(super) windows: Receiver<Stream>,
}

/// Connects window `window` to the demo computer, starting it when it does
/// not run; `every` as [`super::remote::Options::every`].
///
/// # Errors
/// When the computer's home cannot be made, or its daemon does not start or
/// answer.
pub(super) fn connect(window: &str, every: bool) -> io::Result<(Client, Welcome)> {
	let (mine, theirs) = Stream::pair()?;
	hand(theirs)?;
	Client::in_process(mine, window, every)
}

/// Hands `stream` to the daemon of the computer kept in [`dir`], starting
/// one unless it runs.
fn hand(stream: Stream) -> io::Result<()> {
	let dir = dir()?;
	let mut running = RUNNING.lock();
	let stream = match running.as_ref().filter(|way| way.dir == dir) {
		Some(way) => match way.windows.send(stream) {
			Ok(()) => return Ok(()),
			Err(flume::SendError(stream)) => stream,
		},
		None => stream,
	};
	let machine = Arc::new(Machine::open(&dir)?);
	*HOME.lock() = Some(machine.home().to_path_buf());
	let (way, windows) = flume::unbounded();
	let kept = dir.clone();
	stencil_thread::Builder::new("tern-demo-daemon", stencil_thread::Qos::User).spawn(
		move || {
			if let Err(error) = server::serve_demo(&kept, &Demo { machine, windows }) {
				tracing::error!(error = %error, "the demo computer stopped");
			}
		},
	)?;
	// The daemon holds the other end until it ends.
	let _ = way.send(stream);
	*running = Some(Way { dir, windows: way });
	Ok(())
}

/// Where the demo computer is kept: `demo` in Tern's state directory, a
/// headless session's in its private temporary directory.
fn dir() -> io::Result<PathBuf> {
	let dir = match stencil_login::home::current() {
		// The demo computer's own, entered by the daemon that ran before.
		Some(home) if home.is_kept() => home.path().parent().map(Path::to_path_buf),
		Some(home) => Some(home.tmp().join("demo")),
		None => super::state::state_dir().map(|dir| dir.join("demo")),
	}
	.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no directory to keep state in"))?;
	stencil_os::fs::private_dirs()
		.recursive(true)
		.create(&dir)?;
	Ok(dir)
}

/// What a pane starts on the demo computer.
pub(super) struct Start<'a> {
	/// The program; empty for the shell.
	pub(super) program: &'a str,
	/// Its arguments.
	pub(super) args:    &'a [String],
	/// The directory it starts in.
	pub(super) cwd:     &'a Path,
	/// What the daemon adds to its environment.
	pub(super) env:     &'a [(String, String)],
	/// The terminal's size.
	pub(super) size:    Size,
	/// How its screen behaves.
	pub(super) config:  Config,
}

/// Starts `start` on `machine`; `wake` runs when it wrote or ended.
///
/// # Errors
/// When its thread cannot start.
pub(super) fn spawn(machine: &Machine, start: Start<'_>, wake: Wake) -> io::Result<Terminal> {
	let inbox = Inbox::new();
	let (output, wrote, ended) = (inbox.clone(), wake.clone(), wake);
	let process = machine.spawn(
		Launch {
			program: start.program.to_owned(),
			args:    start.args.to_vec(),
			cwd:     start.cwd.to_path_buf(),
			home:    machine.home().to_path_buf(),
			env:     start.env.to_vec(),
			size:    start.size,
		},
		move |bytes| {
			output.push(bytes);
			wrote.wake();
		},
		move || ended.wake(),
	)?;
	let screen = Screen::with_config(start.size.cols, start.size.rows, start.config);
	Ok(Terminal::remote(screen, Running { process, inbox: inbox.clone() }, &inbox))
}

/// A running program as its terminal's far end.
struct Running {
	/// The program.
	process: Process,
	/// Its terminal's output, for [`Link::clear`].
	inbox:   Inbox,
}

impl Link for Running {
	fn write(&mut self, bytes: &[u8]) {
		self.process.input(bytes);
	}

	fn resize(&mut self, cols: u16, rows: u16, _width: u16, _height: u16) {
		self.process.resize(Size { cols, rows });
	}

	fn paste(&mut self, text: &str, _flavors: Vec<(String, Vec<u8>)>) {
		self.process.paste(text);
	}

	fn exit_status(&mut self) -> Option<i32> {
		self.process.exit_status()
	}

	fn clear(&mut self) {
		// The program draws its prompt again at ⌃L.
		self.inbox.push(b"\x1b[H\x1b[2J\x1b[3J");
		self.process.input(b"\x0c");
	}

	fn answers_surfaces(&self) -> bool {
		// The program is the end of the line: surface answers go to it.
		true
	}
}

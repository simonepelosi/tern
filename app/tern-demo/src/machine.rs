//! The machine: its home directory and the programs running on it.

use std::{
	io,
	path::{Path, PathBuf},
	sync::{Arc, OnceLock},
};

use flume::Sender;

use crate::{
	Event, Program, Size, Tty,
	agent::Agent,
	files, seed,
	shell::{self, Shell},
};

/// Exit code of a program that is not on the machine, as a shell reports it.
const NOT_FOUND: i32 = 127;

/// The demo computer.
pub struct Machine {
	/// Its user's home directory.
	home: PathBuf,
}

/// What to start and where.
#[derive(Clone, Debug)]
pub struct Launch {
	/// The program's name or path; empty for the shell.
	pub program: String,
	/// Its arguments.
	pub args:    Vec<String>,
	/// The directory it starts in.
	pub cwd:     PathBuf,
	/// Its user's home directory.
	pub home:    PathBuf,
	/// Its environment.
	pub env:     Vec<(String, String)>,
	/// Its terminal's size.
	pub size:    Size,
}

impl Machine {
	/// The machine kept in `dir`, its home filled with the sample files the
	/// first time.
	///
	/// # Errors
	/// When the home cannot be made or filled.
	pub fn open(dir: &Path) -> io::Result<Self> {
		let home = dir.join("home");
		if !home.is_dir() {
			// Filled beside its place, so a launch cut short leaves none half
			// made.
			let draft = dir.join("home.new");
			let _ = std::fs::remove_dir_all(&draft);
			stencil_os::fs::private_dirs()
				.recursive(true)
				.create(&draft)?;
			seed::fill(&draft)?;
			files::fill(&draft)?;
			std::fs::rename(&draft, &home)?;
		}
		Ok(Self { home: home.canonicalize()? })
	}

	/// The home directory of the machine's user.
	pub fn home(&self) -> &Path {
		&self.home
	}

	/// Starts `launch` on a thread of its own; `out` takes what it writes.
	///
	/// # Errors
	/// When the thread cannot start.
	pub fn spawn(
		&self,
		launch: Launch,
		out: impl Fn(&[u8]) + Send + 'static,
		ended: impl FnOnce() + Send + 'static,
	) -> io::Result<Process> {
		let (events, received) = flume::unbounded();
		let status = Arc::new(OnceLock::new());
		let done = Arc::clone(&status);
		stencil_thread::Builder::new("tern-demo-program", stencil_thread::Qos::User).spawn(
			move || {
				let tty = Tty::new(launch.size, received, out);
				let code = if let Some(mut program) = program(&launch.program) {
					program.run(&tty, &launch)
				} else {
					tty.print(&format!("{}: command not found\n", launch.program));
					NOT_FOUND
				};
				let _ = done.set(code);
				ended();
			},
		)?;
		Ok(Process { events, status })
	}
}

/// The program called `name`, by its name or a path to it.
pub(crate) fn program(name: &str) -> Option<Box<dyn Program>> {
	let name = Path::new(name)
		.file_name()
		.map_or(name, |leaf| leaf.to_str().unwrap_or(name));
	match name {
		"omp" | "claude" | "codex" => Some(Box::new(Agent::new(name))),
		"" | "sh" | "bash" | "zsh" => Some(Box::new(Shell)),
		_ if shell::has_command(name) => Some(Box::new(Shell)),
		_ => None,
	}
}

/// A running program. Dropping it hangs up on the program.
pub struct Process {
	/// To the program's [`Tty`].
	events: Sender<Event>,
	/// Its exit code once it returned.
	status: Arc<OnceLock<i32>>,
}

impl Process {
	/// Types `bytes`.
	pub fn input(&self, bytes: &[u8]) {
		let _ = self.events.send(Event::Input(bytes.to_vec()));
	}

	/// Pastes `text`.
	pub fn paste(&self, text: &str) {
		let _ = self.events.send(Event::Paste(text.to_owned()));
	}

	/// Tells the program its terminal's new size.
	pub fn resize(&self, size: Size) {
		let _ = self.events.send(Event::Resize(size));
	}

	/// The exit code once the program ended.
	pub fn exit_status(&self) -> Option<i32> {
		self.status.get().copied()
	}
}

impl Drop for Process {
	fn drop(&mut self) {
		let _ = self.events.send(Event::Hangup);
	}
}

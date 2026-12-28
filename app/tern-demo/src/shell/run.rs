//! Runs command lines ([`Runner`]).

use std::{fs, io, path::Path, sync::Arc, time::Duration};

use parking_lot::Mutex;

use super::{
	commands::{self, Cx},
	expand::Failed,
	io::{Cancel, Done, Halt, INTERRUPT, Io, PIPE, Sink, Source},
	keys::Term,
	parse::{self, Command, Piece, Problem, Step, Target, When},
	state::State,
	vfs::why,
};
use crate::{Launch, Program, Size, Tty};

/// Exit code of a command that is not there.
const NOT_FOUND: i32 = 127;
/// Exit code of a file that cannot be run.
const NOT_RUNNABLE: i32 = 126;
/// Added to a signal's number for the code of what it ended.
const SIGNALED: i32 = 128;
/// How often a pipeline's last end looks at the others and the keyboard.
const LOOK: Duration = Duration::from_millis(20);
/// Where a real computer keeps its programs; a path there names one of ours.
const BINARIES: &[&str] = &["/bin/", "/usr/bin/", "/usr/local/bin/", "/opt/homebrew/bin/"];

/// Runs commands on a shell's state.
pub(super) struct Runner<'a> {
	/// The shell.
	pub(super) state:  &'a mut State,
	/// The terminal, for commands in front.
	pub(super) term:   Option<&'a Term<'a>>,
	/// What stops the commands.
	pub(super) cancel: &'a Arc<Cancel>,
	/// Where errors go.
	pub(super) err:    Sink,
}

/// The exit code of what `halt` ended.
pub(super) const fn halted(halt: &Halt) -> i32 {
	/// The signal for writing where nothing reads.
	const PIPE: i32 = 13;
	match halt {
		Halt::Signal(signal) => SIGNALED + *signal,
		Halt::Closed => SIGNALED + PIPE,
		Halt::Write(_) => 1,
	}
}

/// The name of the program a path in [`BINARIES`] or a bare `name` is.
pub(super) fn program_name(name: &str) -> Option<&str> {
	let name = BINARIES
		.iter()
		.find_map(|dir| name.strip_prefix(dir))
		.unwrap_or(name);
	(!name.contains('/')).then_some(name)
}

/// The words of `error` as zsh starts a message with them.
fn lower(error: &io::Error) -> String {
	why(error).to_lowercase()
}

impl Runner<'_> {
	/// Reads and runs the command line `source`; the exit code.
	///
	/// # Errors
	/// When it was stopped.
	pub(super) fn line(&mut self, source: &str, out: &Sink) -> Done {
		match parse::parse(source, &self.state.aliases) {
			Ok(steps) => self.steps(&steps, out),
			Err(problem) => {
				let problem = match problem {
					Problem::Wrong(problem) => problem,
					Problem::Open(_) => "parse error near `\\n'".to_owned(),
				};
				self.complain(&problem);
				Ok(1)
			},
		}
	}

	/// Runs `steps`; the exit code of the last that ran.
	///
	/// # Errors
	/// When they were stopped.
	pub(super) fn steps(&mut self, steps: &[Step], out: &Sink) -> Done {
		for step in steps {
			let runs = match step.when {
				When::Always => true,
				When::Success => self.state.code == 0,
				When::Failure => self.state.code != 0,
			};
			if !runs {
				continue;
			}
			let code = self.step(step, out)?;
			self.state.code = if step.not { i32::from(code == 0) } else { code };
			if self.state.exit.is_some() {
				break;
			}
		}
		Ok(self.state.code)
	}

	/// Runs a pipeline.
	fn step(&mut self, step: &Step, out: &Sink) -> Done {
		let first = if self.term.is_some() {
			Source::Keyboard
		} else {
			Source::Empty
		};
		let Some((last, before)) = step.commands.split_last() else {
			return Ok(0);
		};
		if before.is_empty() {
			return self.command(last, first, out.clone());
		}
		// The last command runs here, as in zsh; the others on threads, whose
		// errors come through `said` as only this one has the terminal.
		let (say, said) = flume::unbounded();
		let cancel = self.cancel;
		std::thread::scope(|scope| {
			let mut source = Source::Empty;
			for command in before {
				let (writer, reader) = flume::bounded(PIPE);
				let from = std::mem::replace(&mut source, Source::Pipe(reader));
				let mut state = self.state.clone();
				let say = say.clone();
				let started = stencil_thread::Builder::new("tern-demo-pipe", stencil_thread::Qos::User)
					.spawn_scoped(scope, move || {
						let mut runner =
							Runner { state: &mut state, term: None, cancel, err: Sink::Pipe(say) };
						// Its end shows in the pipe; its code counts for nothing.
						let _ = runner.command(command, from, Sink::Pipe(writer));
					});
				if let Err(error) = started {
					self.complain(&format!("fork failed: {}", lower(&error)));
					self.cancel.send(INTERRUPT);
					return Ok(1);
				}
			}
			drop(say);
			let done = self.command(last, source, out.clone());
			loop {
				match said.recv_timeout(LOOK) {
					Ok(bytes) => self.say(&bytes),
					Err(flume::RecvTimeoutError::Disconnected) => return done,
					Err(flume::RecvTimeoutError::Timeout) => {
						if self
							.term
							.is_some_and(|term| !term.tty.pause(Duration::ZERO))
						{
							self.cancel.send(INTERRUPT);
						}
					},
				}
			}
		})
	}

	/// Prints `bytes` where errors go.
	pub(super) fn say(&self, bytes: &[u8]) {
		let mut io = Io::new(self.term, Source::Empty, Sink::Null, self.err.clone(), self.cancel);
		// Nowhere to report that the report failed.
		let _ = io.error(&String::from_utf8_lossy(bytes));
	}

	/// Prints `problem` as the shell's.
	pub(super) fn complain(&self, problem: &str) {
		self.say(format!("zsh: {problem}\n").as_bytes());
	}

	/// Runs one command reading `source` and writing `out`.
	fn command(&mut self, command: &Command, source: Source, out: Sink) -> Done {
		match self.try_command(command, source, out) {
			Ok(code) => Ok(code),
			Err(Failed::Halt(halt)) => self.settle(Err(halt)),
			Err(Failed::Because(problem)) => {
				self.complain(&problem);
				Ok(1)
			},
		}
	}

	/// `done` with everything but a signal as an exit code.
	fn settle(&self, done: Done) -> Done {
		match done {
			Err(halt @ Halt::Signal(_)) => Err(halt),
			Err(halt) => {
				if let Halt::Write(error) = &halt {
					self.complain(&format!("write error: {}", lower(error)));
				}
				Ok(halted(&halt))
			},
			Ok(code) => Ok(code),
		}
	}

	/// Expands, redirects and runs `command`.
	fn try_command(
		&mut self,
		command: &Command,
		mut source: Source,
		mut out: Sink,
	) -> Result<i32, Failed> {
		let args = self.arguments(&command.words)?;
		let mut sets = Vec::with_capacity(command.sets.len());
		for (name, word) in &command.sets {
			sets.push((name, self.text(word)?));
		}
		let mut err = self.err.clone();
		for redirect in &command.redirects {
			let sink = match &redirect.to {
				Target::Read(word) => {
					let name = self.text(word)?;
					source = self.open_source(&name)?;
					continue;
				},
				Target::Text(word) => {
					source = Source::Text(self.text(word)?.into_bytes());
					continue;
				},
				Target::Write(word) => {
					let name = self.text(word)?;
					self.open_sink(&name, false)?
				},
				Target::Append(word) => {
					let name = self.text(word)?;
					self.open_sink(&name, true)?
				},
				Target::Same(1) => out.clone(),
				Target::Same(_) => err.clone(),
			};
			if redirect.from == 2 {
				err = sink;
			} else {
				out = sink;
			}
		}
		if args.is_empty() {
			for (name, value) in sets {
				self.state.set(name, &value);
			}
			// `x=$(cmd)` ends as `cmd` did.
			let ran = command
				.sets
				.iter()
				.flat_map(|(_, word)| word)
				.any(|piece| matches!(piece, Piece::Output { .. }));
			return Ok(if ran { self.state.code } else { 0 });
		}
		// Variables before a command are the command's alone.
		let before: Vec<_> = sets
			.iter()
			.map(|(name, _)| (*name, self.state.value(name), self.state.is_exported(name)))
			.collect();
		for (name, value) in &sets {
			self.state.export(name, value);
		}
		let done = self.start(args, source, out, err);
		for (name, value, exported) in before {
			match value {
				Some(value) if exported => self.state.export(name, &value),
				Some(value) => {
					self.state.unset(name);
					self.state.set(name, &value);
				},
				None => self.state.unset(name),
			}
		}
		Ok(done?)
	}

	/// The file `name` to read from.
	fn open_source(&self, name: &str) -> Result<Source, Failed> {
		if name == "/dev/null" {
			return Ok(Source::Empty);
		}
		let file = self
			.state
			.vfs
			.resolve(&self.state.cwd, name)
			.and_then(fs::File::open);
		match file {
			Ok(file) => Ok(Source::File(file)),
			Err(error) => Err(Failed::Because(format!("{}: {name}", lower(&error)))),
		}
	}

	/// The file `name` to write to.
	fn open_sink(&self, name: &str, append: bool) -> Result<Sink, Failed> {
		match name {
			"/dev/null" => return Ok(Sink::Null),
			"/dev/tty" | "/dev/stdout" if self.term.is_some() => return Ok(Sink::Screen),
			"/dev/stderr" => return Ok(self.err.clone()),
			_ => {},
		}
		let file = self
			.state
			.vfs
			.resolve(&self.state.cwd, name)
			.and_then(|path| {
				fs::OpenOptions::new()
					.write(true)
					.create(true)
					.append(append)
					.truncate(!append)
					.open(path)
			});
		match file {
			Ok(file) => Ok(Sink::File(Arc::new(file))),
			Err(error) => Err(Failed::Because(format!("{}: {name}", lower(&error)))),
		}
	}

	/// Runs the program `args` names with them.
	///
	/// # Errors
	/// When it was stopped.
	pub(super) fn start(&mut self, args: Vec<String>, source: Source, out: Sink, err: Sink) -> Done {
		let Some(name) = args.first() else {
			return Ok(0);
		};
		let mut io = Io::new(self.term, source, out, err.clone(), self.cancel);
		if let Some(program) = program_name(name) {
			if let Some(command) = commands::find(program) {
				let runner =
					Runner { state: &mut *self.state, term: self.term, cancel: self.cancel, err };
				let done = commands::run(Cx { command, shell: runner, io, args: &args[1..] });
				return self.settle(done);
			}
			if let Some(program) = crate::machine::program(program) {
				let done = self.program(program, &args, &mut io);
				return self.settle(done);
			}
			io.error(&format!("zsh: command not found: {name}\n"))?;
			if let Some(reason) = commands::absent(program) {
				io.error(&format!("{reason}\n"))?;
			}
			return Ok(NOT_FOUND);
		}
		self.file(args, io)
	}

	/// Runs the file `args` names: a Python script or one for this shell.
	fn file(&mut self, args: Vec<String>, mut io: Io<'_>) -> Done {
		let name = &args[0];
		let path = match self.state.vfs.resolve(&self.state.cwd, name) {
			Ok(path) => path,
			Err(error) => {
				io.error(&format!("zsh: {}: {name}\n", lower(&error)))?;
				return Ok(NOT_FOUND);
			},
		};
		if !path.exists() {
			io.error(&format!("zsh: no such file or directory: {name}\n"))?;
			return Ok(NOT_FOUND);
		}
		if path.is_dir() || !is_runnable(&path) {
			io.error(&format!("zsh: permission denied: {name}\n"))?;
			return Ok(NOT_RUNNABLE);
		}
		let bytes = fs::read(&path).unwrap_or_default();
		let first = String::from_utf8_lossy(bytes.split(|&b| b == b'\n').next().unwrap_or_default())
			.into_owned();
		let runner = match first.strip_prefix("#!") {
			Some(line) if line.contains("python") => "python3",
			Some(line) if line.contains("sh") => "sh",
			None if std::str::from_utf8(&bytes).is_ok() => "sh",
			_ => {
				io.error(&format!("zsh: exec format error: {name}\n"))?;
				return Ok(NOT_RUNNABLE);
			},
		};
		let mut line = vec![runner.to_owned()];
		line.extend(args);
		let (source, out, err) = io.into_parts();
		self.start(line, source, out, err)
	}

	/// Runs a program of the machine that is not the shell's own.
	pub(super) fn program(
		&self,
		mut program: Box<dyn Program>,
		args: &[String],
		io: &mut Io<'_>,
	) -> Done {
		let size = self
			.term
			.map_or(Size { cols: 80, rows: 24 }, |term| term.tty.size());
		let launch = Launch {
			program: args[0].clone(),
			args: args[1..].to_vec(),
			cwd: self.state.cwd.clone(),
			home: self.state.vfs.home().to_path_buf(),
			env: self.state.environment(),
			size,
		};
		if let Some(term) = io.screen().filter(|_| io.is_keyboard()) {
			let code = program.run(term.tty, &launch);
			term.fresh.set(true);
			return if term.tty.is_gone() {
				Err(Halt::Signal(INTERRUPT))
			} else {
				Ok(code)
			};
		}
		// It writes to a terminal of its own, whose text goes on from here.
		let (events, received) = flume::unbounded();
		let (print, printed) = flume::unbounded();
		let code = Arc::new(Mutex::new(0));
		let left = Arc::clone(&code);
		stencil_thread::Builder::new("tern-demo-program", stencil_thread::Qos::User)
			.spawn(move || {
				let tty = Tty::new(size, received, move |bytes| {
					let _ = print.send(bytes.to_vec());
				});
				*left.lock() = program.run(&tty, &launch);
			})
			.map_err(Halt::Write)?;
		// Dropping `events` hangs up on the program, whatever ends this.
		let done = loop {
			match printed.recv_timeout(LOOK) {
				Ok(bytes) => {
					let bytes: Vec<u8> = bytes.into_iter().filter(|&b| b != b'\r').collect();
					if let Err(halt) = io.write(&bytes) {
						break Err(halt);
					}
				},
				Err(flume::RecvTimeoutError::Timeout) => {
					if let Err(halt) = io.look() {
						break Err(halt);
					}
				},
				Err(flume::RecvTimeoutError::Disconnected) => break Ok(*code.lock()),
			}
		};
		drop(events);
		io.flush()?;
		done
	}
}

/// Whether the file at `path` may be run.
pub(super) fn is_runnable(path: &Path) -> bool {
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
	}
	#[cfg(not(unix))]
	path.is_file()
}

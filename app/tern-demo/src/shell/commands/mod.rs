//! The commands of the demo computer: their table ([`find`], [`all`]) and
//! what they run with ([`Cx`]).

mod diff;
mod editor;
mod files;
mod grep;
mod pager;
mod project;
mod sed;
mod serve;
mod shell;
mod system;
mod text;
mod walk;

use std::{
	fs, io,
	path::{Path, PathBuf},
};

use super::{
	io::{Done, Io},
	run::Runner,
	vfs::why,
};

/// Exit code of a command used wrongly.
pub(super) const USAGE: i32 = 2;

/// A command.
pub(super) struct Command {
	/// Its name.
	pub(super) name:    &'static str,
	/// What it does, in a few words.
	pub(super) about:   &'static str,
	/// Its arguments, as a manual writes them.
	pub(super) usage:   &'static str,
	/// Its options and what each does.
	pub(super) options: &'static [(&'static str, &'static str)],
	/// Runs it.
	run:                fn(&mut Cx<'_>) -> Done,
}

/// Commands that belong together.
pub(super) struct Group {
	/// What they are for.
	pub(super) title:    &'static str,
	/// The commands.
	pub(super) commands: &'static [Command],
}

/// Every command, in the order `help` lists them.
static GROUPS: &[Group] = &[
	Group { title: "Files", commands: files::COMMANDS },
	Group { title: "Finding", commands: walk::COMMANDS },
	Group { title: "Reading and editing", commands: pager::COMMANDS },
	Group { title: "Text", commands: text::COMMANDS },
	Group { title: "Projects", commands: project::COMMANDS },
	Group { title: "Shell", commands: shell::COMMANDS },
	Group { title: "System", commands: system::COMMANDS },
];

/// Programs of the machine that have a table of their own.
pub(super) const PROGRAMS: &[(&str, &str)] = &[
	("omp", "a coding agent that follows a script"),
	("claude", "the same agent, by another name"),
	("codex", "the same agent, by another name"),
];

/// Every group of commands.
pub(super) fn all() -> &'static [Group] {
	GROUPS
}

/// The command called `name`.
pub(super) fn find(name: &str) -> Option<&'static Command> {
	let name = match name {
		"more" => "less",
		"logout" => "exit",
		"bash" | "zsh" => "sh",
		"." => "source",
		"egrep" => "grep",
		"vi" | "edit" => "vim",
		"python" => "python3",
		"[" => "test",
		_ => name,
	};
	GROUPS
		.iter()
		.flat_map(|group| group.commands)
		.find(|command| command.name == name)
}

/// Why a program many computers have is not on this one; `None` for a name
/// that means nothing here.
pub(super) fn absent(name: &str) -> Option<String> {
	let reason = match name {
		"curl" | "wget" | "ssh" | "scp" | "sftp" | "ping" | "dig" | "nc" | "telnet" | "gh" => {
			"it needs the network, which the demo computer does not have"
		},
		"brew" | "apt" | "apt-get" | "yum" | "dnf" | "pip" | "pip3" | "uv" | "gem" | "port" => {
			"nothing can be installed on the demo computer"
		},
		"sudo" | "su" | "doas" => "the demo computer has no administrator",
		"node" | "npx" | "bun" | "deno" | "yarn" | "pnpm" | "rustc" | "go" | "ruby" | "java"
		| "javac" | "gcc" | "cc" | "clang" | "make" | "cmake" | "swift" | "perl" | "php" | "lua"
		| "docker" | "podman" | "kubectl" | "tmux" | "screen" | "emacs" | "awk" | "jq" => {
			"it is not on the demo computer"
		},
		_ => return None,
	};
	Some(format!(
		"{name}: {reason}. `help` lists what is here; connect your own computer to use {name}."
	))
}

/// What a command runs with.
pub(super) struct Cx<'a> {
	/// The command.
	pub(super) command: &'static Command,
	/// The shell it runs in.
	pub(super) shell:   Runner<'a>,
	/// Its input and output.
	pub(super) io:      Io<'a>,
	/// Its arguments.
	pub(super) args:    &'a [String],
}

/// Runs `cx`'s command.
pub(super) fn run(mut cx: Cx<'_>) -> Done {
	if let [only] = cx.args
		&& only == "--help"
	{
		cx.io.write(manual(cx.command).as_bytes())?;
		cx.io.flush()?;
		return Ok(0);
	}
	let done = (cx.command.run)(&mut cx);
	// What it wrote before it was stopped still shows.
	let flushed = if matches!(done, Err(super::io::Halt::Closed)) {
		Ok(())
	} else {
		cx.io.flush()
	};
	let code = done?;
	flushed?;
	Ok(code)
}

/// The manual page of `command`.
pub(super) fn manual(command: &Command) -> String {
	let title = format!("{}(1)", command.name.to_uppercase());
	let mut page = format!(
		"{title}          Demo Computer Manual          {title}\n\nNAME\n     {} - {}\n\nSYNOPSIS\n     \
		 {} {}\n",
		command.name, command.about, command.name, command.usage
	);
	if !command.options.is_empty() {
		page.push_str("\nOPTIONS\n");
		for (option, about) in command.options {
			page.push_str(&format!("     {option}\n             {about}\n\n"));
		}
	}
	page
}

/// A command's options as given.
#[derive(Default)]
pub(super) struct Options {
	/// Options without a value.
	flags:           String,
	/// Options with theirs.
	values:          Vec<(char, String)>,
	/// The other arguments.
	pub(super) rest: Vec<String>,
}

impl Options {
	/// Whether `flag` was given.
	pub(super) fn has(&self, flag: char) -> bool {
		self.flags.contains(flag)
	}

	/// The last value given to `flag`.
	pub(super) fn value(&self, flag: char) -> Option<&str> {
		self.values(flag).last()
	}

	/// Every value given to `flag`.
	pub(super) fn values(&self, flag: char) -> impl DoubleEndedIterator<Item = &str> {
		self
			.values
			.iter()
			.filter(move |(name, _)| *name == flag)
			.map(|(_, value)| value.as_str())
	}
}

impl Cx<'_> {
	/// Reads the arguments: `flags` take no value and `valued` one, each by
	/// its letter or by a name in `long`. `None` when one is unknown, which
	/// the user was told.
	pub(super) fn options(
		&mut self,
		flags: &str,
		valued: &str,
		long: &[(&str, char)],
	) -> Done<Option<Options>> {
		self.options_of(self.args, flags, valued, long)
	}

	/// As [`Cx::options`], of `args`.
	pub(super) fn options_of(
		&mut self,
		args: &[String],
		flags: &str,
		valued: &str,
		long: &[(&str, char)],
	) -> Done<Option<Options>> {
		let mut options = Options::default();
		let mut args = args.iter();
		while let Some(arg) = args.next() {
			if arg == "--" {
				options.rest.extend(args.cloned());
				break;
			}
			if let Some(name) = arg.strip_prefix("--") {
				let (name, value) = name
					.split_once('=')
					.map_or((name, None), |(name, value)| (name, Some(value)));
				let Some(&(_, flag)) = long.iter().find(|(known, _)| *known == name) else {
					self.misused(&format!("unrecognized option `--{name}'"))?;
					return Ok(None);
				};
				if !valued.contains(flag) {
					options.flags.push(flag);
				} else if let Some(value) = value
					.map(ToOwned::to_owned)
					.or_else(|| args.next().cloned())
				{
					options.values.push((flag, value));
				} else {
					self.misused(&format!("option `--{name}' requires an argument"))?;
					return Ok(None);
				}
				continue;
			}
			let Some(letters) = arg.strip_prefix('-').filter(|letters| !letters.is_empty()) else {
				options.rest.push(arg.clone());
				continue;
			};
			for (at, flag) in letters.char_indices() {
				if valued.contains(flag) {
					let rest = &letters[at + flag.len_utf8()..];
					let value = if rest.is_empty() {
						args.next().cloned()
					} else {
						Some(rest.to_owned())
					};
					let Some(value) = value else {
						self.misused(&format!("option requires an argument -- {flag}"))?;
						return Ok(None);
					};
					options.values.push((flag, value));
					break;
				}
				if !flags.contains(flag) {
					self.misused(&format!("invalid option -- {flag}"))?;
					return Ok(None);
				}
				options.flags.push(flag);
			}
		}
		Ok(Some(options))
	}

	/// Prints `problem` as the command's.
	pub(super) fn say(&mut self, problem: &str) -> Done<()> {
		let name = self.command.name;
		self.io.error(&format!("{name}: {problem}\n"))
	}

	/// Prints `problem`; the exit code of a command that failed.
	pub(super) fn fail(&mut self, problem: &str) -> Done {
		self.say(problem)?;
		Ok(1)
	}

	/// Prints `problem` and how the command is used.
	pub(super) fn misused(&mut self, problem: &str) -> Done {
		self.say(problem)?;
		let Command { name, usage, .. } = self.command;
		self.io.error(&format!("usage: {name} {usage}\n"))?;
		Ok(USAGE)
	}

	/// Prints what went wrong with the file the user calls `name`.
	pub(super) fn trouble(&mut self, name: &str, error: &io::Error) -> Done {
		self.fail(&format!("{name}: {}", why(error)))
	}

	/// The real path of the file the user calls `name`.
	pub(super) fn path(&self, name: &str) -> io::Result<PathBuf> {
		self.shell.state.vfs.resolve(&self.shell.state.cwd, name)
	}

	/// As [`Cx::path`], a link itself rather than what it leads to.
	pub(super) fn link_path(&self, name: &str) -> io::Result<PathBuf> {
		self
			.shell
			.state
			.vfs
			.resolve_link(&self.shell.state.cwd, name)
	}

	/// The bytes of the file `name`, or of the input for `-`.
	pub(super) fn contents(&mut self, name: &str) -> Done<io::Result<Vec<u8>>> {
		match name {
			"-" | "/dev/stdin" => self.io.read_all().map(Ok),
			"/dev/null" => Ok(Ok(Vec::new())),
			_ => Ok(self.path(name).and_then(|path| read_file(&path))),
		}
	}

	/// Runs `words` as a command with this one's output; its exit code.
	pub(super) fn start(&mut self, words: Vec<String>) -> Done {
		self.io.flush()?;
		let source = if self.shell.term.is_some() {
			super::io::Source::Keyboard
		} else {
			super::io::Source::Empty
		};
		self
			.shell
			.start(words, source, self.io.out.clone(), self.io.err.clone())
	}
}

/// The bytes of the file at `path`, a directory as the error it is
/// everywhere.
pub(super) fn read_file(path: &Path) -> io::Result<Vec<u8>> {
	if path.is_dir() {
		return Err(io::ErrorKind::IsADirectory.into());
	}
	fs::read(path)
}

/// The lines of files, one after the other, or of the input.
pub(super) struct Feed {
	/// Files left.
	names:             std::vec::IntoIter<String>,
	/// The file being read; `-` for the input.
	pub(super) name:   String,
	/// Its bytes, unless it is the input.
	bytes:             Option<Vec<u8>>,
	/// Where the next line starts.
	at:                usize,
	/// Whether a file could not be read.
	pub(super) failed: bool,
}

impl Feed {
	/// The lines of `names`; of the input without any.
	pub(super) fn new(mut names: Vec<String>) -> Self {
		if names.is_empty() {
			names.push("-".to_owned());
		}
		Self {
			names:  names.into_iter(),
			name:   String::new(),
			bytes:  None,
			at:     0,
			failed: false,
		}
	}

	/// Goes to the next file that can be read; whether there is one.
	pub(super) fn next_file(&mut self, cx: &mut Cx<'_>) -> Done<bool> {
		while let Some(name) = self.names.next() {
			self.name = name;
			self.at = 0;
			if self.name == "-" {
				self.bytes = None;
				return Ok(true);
			}
			match cx.contents(&self.name)? {
				Ok(bytes) => {
					self.bytes = Some(bytes);
					return Ok(true);
				},
				Err(error) => {
					self.failed = true;
					cx.trouble(&self.name, &error)?;
				},
			}
		}
		Ok(false)
	}

	/// The next line of the file with its `\n`.
	pub(super) fn line(&mut self, cx: &mut Cx<'_>) -> Done<Option<Vec<u8>>> {
		let Some(bytes) = &self.bytes else {
			return cx.io.read_line();
		};
		let rest = &bytes[self.at..];
		if rest.is_empty() {
			return Ok(None);
		}
		let len = rest
			.iter()
			.position(|&b| b == b'\n')
			.map_or(rest.len(), |end| end + 1);
		self.at += len;
		Ok(Some(rest[..len].to_vec()))
	}

	/// The next line of any file, without its `\n`, as text.
	pub(super) fn text(&mut self, cx: &mut Cx<'_>) -> Done<Option<String>> {
		loop {
			if !self.name.is_empty()
				&& let Some(mut line) = self.line(cx)?
			{
				if line.last() == Some(&b'\n') {
					line.pop();
				}
				return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
			}
			if !self.next_file(cx)? {
				return Ok(None);
			}
		}
	}

	/// The exit code: 1 when a file could not be read.
	pub(super) fn code(&self) -> i32 {
		i32::from(self.failed)
	}
}

/// `bytes` as people read sizes: `1.2K`.
pub(super) fn human(bytes: u64) -> String {
	const UNITS: &[&str] = &["B", "K", "M", "G", "T"];
	let mut size = bytes as f64;
	let mut unit = 0;
	while size >= 1000.0 && unit + 1 < UNITS.len() {
		size /= 1024.0;
		unit += 1;
	}
	if unit > 0 && size < 9.95 {
		format!("{size:.1}{}", UNITS[unit])
	} else {
		format!("{size:.0}{}", UNITS[unit])
	}
}

/// The file at `path` shown under `name`, as a link Tern opens beside the
/// terminal.
pub(super) fn link(path: &Path, name: &str) -> String {
	format!("\x1b]8;;{}\x1b\\{name}\x1b]8;;\x1b\\", file_url(path))
}

/// The real `path` as a URL.
pub(super) fn file_url(path: &Path) -> String {
	use std::fmt::Write;
	let mut url = String::from("file://");
	for byte in path.to_string_lossy().bytes() {
		if byte.is_ascii_alphanumeric() || b"/._~-".contains(&byte) {
			url.push(char::from(byte));
		} else {
			// Writing to a string cannot fail.
			let _ = write!(url, "%{byte:02X}");
		}
	}
	url
}

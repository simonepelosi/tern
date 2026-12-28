//! What a shell remembers from command to command ([`State`]).

use std::{
	collections::BTreeMap,
	fs,
	io::Write,
	path::{Path, PathBuf},
	sync::Arc,
};

use parking_lot::Mutex;

use super::vfs::{HOME, Vfs};
use crate::Launch;

/// The user of the demo computer.
pub(super) const USER: &str = "demo";
/// Its name on a network it is not on.
pub(super) const HOST: &str = "demo-computer";
/// Where the shell keeps the lines typed, in the home.
const HISTORY: &str = ".zsh_history";
/// Lines of history kept.
const HISTORY_MOST: usize = 1000;

/// A variable.
#[derive(Clone, Debug)]
struct Variable {
	/// Its value.
	value:    String,
	/// Whether programs see it.
	exported: bool,
}

/// A shell's state. A clone is a shell of its own, as `$(…)` runs in; only
/// the history is shared.
#[derive(Clone)]
pub(super) struct State {
	/// The files.
	pub(super) vfs:     Vfs,
	/// The directory, really.
	pub(super) cwd:     PathBuf,
	/// The directory before it, for `cd -`.
	pub(super) before:  PathBuf,
	/// Variables.
	variables:          BTreeMap<String, Variable>,
	/// Aliases.
	pub(super) aliases: BTreeMap<String, String>,
	/// Arguments of a script: `$1` and on.
	pub(super) args:    Vec<String>,
	/// The exit code of the last command: `$?`.
	pub(super) code:    i32,
	/// The code to leave with, once `exit` ran.
	pub(super) exit:    Option<i32>,
	/// The shell's process.
	pub(super) pid:     u32,
	/// Lines typed, oldest first.
	pub(super) history: Arc<Mutex<Vec<String>>>,
	/// The environment the terminal gave, for the programs that read it.
	given:              Arc<Vec<(String, String)>>,
}

/// Whether a variable the terminal gave is for the user to see: not one of
/// Tern's own, a secret, or a path of the device the demo computer runs on.
fn is_shown(name: &str, value: &str) -> bool {
	!["TERN_", "KITTY_", "OSC", "HOME", "PWD", "OLDPWD"]
		.iter()
		.any(|own| name.starts_with(own))
		&& !["TOKEN", "SECRET", "KEY"]
			.iter()
			.any(|secret| name.contains(secret))
		&& (!value.contains('/') || value.starts_with(HOME))
}

impl State {
	/// The state of a shell started by `launch` as process `pid`.
	pub(super) fn new(launch: &Launch, pid: u32) -> Self {
		let vfs = Vfs::new(&launch.home);
		let cwd = launch
			.cwd
			.canonicalize()
			.ok()
			.filter(|cwd| cwd.starts_with(vfs.home()) && cwd.is_dir())
			.unwrap_or_else(|| vfs.home().to_path_buf());
		let mut state = Self {
			before: cwd.clone(),
			cwd,
			variables: BTreeMap::new(),
			aliases: [("ll", "ls -l"), ("la", "ls -la")]
				.map(|(name, value)| (name.to_owned(), value.to_owned()))
				.into(),
			args: Vec::new(),
			code: 0,
			exit: None,
			pid,
			history: Arc::new(Mutex::new(load_history(vfs.home()))),
			given: Arc::new(launch.env.clone()),
			vfs,
		};
		for (name, value) in [
			("EDITOR", "nano"),
			("LANG", "en_US.UTF-8"),
			("LOGNAME", USER),
			("PAGER", "less"),
			("PATH", "/usr/local/bin:/usr/bin:/bin"),
			("SHELL", "/bin/zsh"),
			("TERM", "xterm-256color"),
			("USER", USER),
		] {
			state.export(name, value);
		}
		for (name, value) in launch
			.env
			.iter()
			.filter(|(name, value)| is_shown(name, value))
		{
			state.export(name, value);
		}
		state.export("HOME", HOME);
		let shown = state.vfs.show(&state.cwd);
		state.export("PWD", &shown);
		state
	}

	/// Makes the real directory `dir` the current one.
	pub(super) fn enter(&mut self, dir: PathBuf) {
		self.before = std::mem::replace(&mut self.cwd, dir);
		let (now, before) = (self.vfs.show(&self.cwd), self.vfs.show(&self.before));
		self.export("PWD", &now);
		self.export("OLDPWD", &before);
	}

	/// The value of variable or parameter `name`.
	pub(super) fn value(&self, name: &str) -> Option<String> {
		Some(match name {
			"?" => self.code.to_string(),
			"$" => self.pid.to_string(),
			"#" => self.args.len().to_string(),
			"@" | "*" => self.args.join(" "),
			"0" => "zsh".to_owned(),
			_ => {
				return match name.parse::<usize>() {
					Ok(at) => self.args.get(at - 1).cloned(),
					Err(_) => self
						.variables
						.get(name)
						.map(|variable| variable.value.clone()),
				};
			},
		})
	}

	/// Sets variable `name`, exported as it was.
	pub(super) fn set(&mut self, name: &str, value: &str) {
		let exported = self.is_exported(name);
		self
			.variables
			.insert(name.to_owned(), Variable { value: value.to_owned(), exported });
	}

	/// Whether programs see variable `name`.
	pub(super) fn is_exported(&self, name: &str) -> bool {
		self
			.variables
			.get(name)
			.is_some_and(|variable| variable.exported)
	}

	/// Sets variable `name` for programs to see.
	pub(super) fn export(&mut self, name: &str, value: &str) {
		self
			.variables
			.insert(name.to_owned(), Variable { value: value.to_owned(), exported: true });
	}

	/// Forgets variable `name`.
	pub(super) fn unset(&mut self, name: &str) {
		self.variables.remove(name);
	}

	/// The names of all variables.
	pub(super) fn names(&self) -> impl Iterator<Item = &str> {
		self.variables.keys().map(String::as_str)
	}

	/// The variables programs see, by name.
	pub(super) fn exported(&self) -> impl Iterator<Item = (&str, &str)> {
		self
			.variables
			.iter()
			.filter(|(_, variable)| variable.exported)
			.map(|(name, variable)| (name.as_str(), variable.value.as_str()))
	}

	/// The environment a program of the machine starts with: what the
	/// terminal gave and what the shell exports.
	pub(super) fn environment(&self) -> Vec<(String, String)> {
		self
			.given
			.iter()
			.filter(|(name, _)| !self.is_exported(name))
			.cloned()
			.chain(
				self
					.exported()
					.map(|(name, value)| (name.to_owned(), value.to_owned())),
			)
			.collect()
	}

	/// Remembers `line` as typed, in the history file too.
	pub(super) fn remember(&self, line: &str) {
		let line = line.trim_end();
		let mut history = self.history.lock();
		// As zsh: not twice in a row, nor what starts with a blank.
		if line.is_empty() || line.starts_with(' ') || history.last().is_some_and(|l| l == line) {
			return;
		}
		history.push(line.to_owned());
		let file = fs::OpenOptions::new()
			.append(true)
			.create(true)
			.open(self.vfs.home().join(HISTORY));
		let written = file.and_then(|mut file| {
			file.write_all(format!("{}\n", line.replace('\n', "\\\n")).as_bytes())
		});
		if let Err(error) = written {
			tracing::debug!(%error, "the demo shell's history is not kept");
		}
	}
}

/// The lines typed in shells before this one.
fn load_history(home: &Path) -> Vec<String> {
	let text = fs::read_to_string(home.join(HISTORY)).unwrap_or_default();
	let mut lines: Vec<String> = Vec::new();
	let mut open = false;
	for line in text.lines() {
		let (line, goes_on) = line
			.strip_suffix('\\')
			.map_or((line, false), |line| (line, true));
		match lines.last_mut().filter(|_| open) {
			Some(last) => {
				last.push('\n');
				last.push_str(line);
			},
			None => lines.push(line.to_owned()),
		}
		open = goes_on;
	}
	lines.split_off(lines.len().saturating_sub(HISTORY_MOST))
}

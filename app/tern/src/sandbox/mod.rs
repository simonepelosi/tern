//! `tern sandbox`: runs a pane's program held to its tab's resource ceilings
//! ([`crate::limits`]).
//!
//! `tern sandbox --name NAME [--cpus N] [--memory MIB] -- PROGRAM [ARG…]` is
//! what the session daemon starts on a limited tab's pane
//! ([`crate::limits::Sandbox::launcher`]), on its pseudoterminal and with its
//! environment. Every pane of the tab names the same sandbox, so the
//! ceilings hold for the tab as a whole. How depends on the host:
//! - macOS: a governor process per tab that holds the tab's processes to its
//!   ceilings (`macos`; `tern sandbox --govern NAME`, started by the first
//!   launcher): through the kernel's per-process caps, which Tern's root helper
//!   sets (`helper`; `tern sandbox --helper`, launch daemon
//!   [`crate::limits::HELPER`]), else by stopping them briefly and killing the
//!   largest;
//! - Linux: a systemd user scope per tab, its cgroup holding the program
//!   (`linux`);
//! - Windows: a named job object per tab holding the launcher and the program
//!   (`windows`).
//!
//! An unset ceiling is the host's whole capacity. The launcher fails closed:
//! when the sandbox can't be made it says why on the pane and exits
//! nonzero, never running the program outside it.

#[cfg(target_os = "macos")]
mod helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use std::{
	ffi::OsString,
	num::{NonZeroU16, NonZeroU32},
	process::ExitCode,
};

#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "macos")]
use macos as host;
use stencil_trace::errln;
#[cfg(windows)]
use windows as host;

use crate::limits::Limits;

/// Runs `tern sandbox …`: the program in its sandbox, exiting as it exits
/// (on macOS also a tab's governor, `--govern NAME`, and the root helper,
/// `--helper`).
///
/// 128 + the signal on Unix when one ended it; 2 for a usage error, nonzero
/// with a message when the sandbox can't be made.
pub fn main() -> ExitCode {
	#[cfg(target_os = "macos")]
	{
		if std::env::args_os().skip(2).eq([helper::HELPER_FLAG]) {
			return helper::serve();
		}
		if let Some(name) = governor(std::env::args_os().skip(2)) {
			return macos::govern(&name);
		}
	}
	let args = match parse(std::env::args_os().skip(2)) {
		Ok(args) => args,
		Err(usage) => {
			errln!(
				"{}",
				stencil_i18n::tr!(
					"cli.sandbox_mod.tern_sandbox",
					usage = stencil_i18n::Arg::display(&usage),
					USAGE = stencil_i18n::tr!("cli.sandbox_mod.usage").into_owned(),
				)
			);
			return ExitCode::from(2);
		},
	};
	run(args)
}

/// Runs `args` in this host's sandbox.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn run(args: Args) -> ExitCode {
	host::run(args).unwrap_or_else(|error| {
		errln!(
			"{}",
			stencil_i18n::tr!(
				"cli.sandbox_mod.tern_sandbox_2",
				error = stencil_i18n::Arg::display(&error),
			)
		);
		ExitCode::from(error.code())
	})
}

/// Runs `args` in this host's sandbox: none here.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn run(_args: Args) -> ExitCode {
	errln!("{}", stencil_i18n::tr!("cli.sandbox_mod.unsupported"));
	ExitCode::FAILURE
}

/// What `tern sandbox` was asked to run.
#[derive(Debug, PartialEq, Eq)]
struct Args {
	/// The sandbox, shared by a tab's panes (`--name`).
	name:      String,
	/// Its ceilings (`--cpus`, `--memory`).
	limits:    Limits,
	/// The program after `--`.
	program:   OsString,
	/// Its arguments.
	arguments: Vec<OsString>,
	/// Linux: this run is already in the sandbox's scope; the descriptor of
	/// the lock its launcher held while making it (`--joined FD`, passed by
	/// the launcher alone).
	#[cfg(target_os = "linux")]
	joined:    Option<i32>,
}

/// Why `tern sandbox`'s command line is wrong.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
enum Usage {
	/// An option this command doesn't take.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_unknown", detail = _0.as_str()))]
	Unknown(String),
	/// An option at the end, without its value.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_no_value", detail = *_0))]
	NoValue(&'static str),
	/// An option given twice.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_twice", detail = *_0))]
	Twice(&'static str),
	/// A ceiling that isn't a whole number from 1 (or is too large).
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_number", flag = stencil_i18n::Arg::display(flag), value = stencil_i18n::Arg::display(value)))]
	Number {
		/// The option.
		flag:  &'static str,
		/// What it was given.
		value: String,
	},
	/// Not a descriptor above standard input, output and error.
	#[cfg(target_os = "linux")]
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_joined", detail = _0.as_str()))]
	Joined(String),
	/// A name that isn't ASCII letters, digits and `-`.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_name", detail = _0.as_str()))]
	Name(String),
	/// No `--name`.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_no_name"))]
	NoName,
	/// No `--`, or nothing after it.
	#[error("{}", stencil_i18n::tr!("cli.sandbox_mod.error_no_program"))]
	NoProgram,
}

/// The options `tern sandbox` takes, each with a value.
#[cfg(target_os = "linux")]
const FLAGS: [&str; 4] = ["--name", "--cpus", "--memory", "--joined"];
/// The options `tern sandbox` takes, each with a value.
#[cfg(not(target_os = "linux"))]
const FLAGS: [&str; 3] = ["--name", "--cpus", "--memory"];

/// Parses `tern sandbox`'s arguments (those after `sandbox`): options until
/// `--`, then the program and its arguments, taken as they are.
fn parse(words: impl IntoIterator<Item = OsString>) -> Result<Args, Usage> {
	let mut words = words.into_iter();
	let mut name = None;
	let mut limits = Limits::default();
	#[cfg(target_os = "linux")]
	let mut joined = None;
	loop {
		let Some(word) = words.next() else {
			return Err(Usage::NoProgram);
		};
		if word == "--" {
			break;
		}
		let Some(&flag) = FLAGS.iter().find(|&&flag| word == flag) else {
			return Err(Usage::Unknown(word.to_string_lossy().into_owned()));
		};
		let value = words.next().ok_or(Usage::NoValue(flag))?;
		let value = value.to_string_lossy();
		let number = || Usage::Number { flag, value: value.clone().into_owned() };
		match flag {
			"--name" => {
				if name.is_some() {
					return Err(Usage::Twice(flag));
				}
				if !valid_name(&value) {
					return Err(Usage::Name(value.into_owned()));
				}
				name = Some(value.into_owned());
			},
			"--cpus" => {
				if limits.cpus.is_some() {
					return Err(Usage::Twice(flag));
				}
				limits.cpus = Some(value.parse::<NonZeroU16>().map_err(|_| number())?);
			},
			"--memory" => {
				if limits.memory_mib.is_some() {
					return Err(Usage::Twice(flag));
				}
				limits.memory_mib = Some(value.parse::<NonZeroU32>().map_err(|_| number())?);
			},
			_ => {
				#[cfg(target_os = "linux")]
				{
					if joined.is_some() {
						return Err(Usage::Twice(flag));
					}
					let invalid = || Usage::Joined(value.clone().into_owned());
					let fd = value.parse::<i32>().map_err(|_| invalid())?;
					if fd < 3 {
						return Err(invalid());
					}
					joined = Some(fd);
				}
			},
		}
	}
	let name = name.ok_or(Usage::NoName)?;
	let program = words.next().ok_or(Usage::NoProgram)?;
	Ok(Args {
		name,
		limits,
		program,
		arguments: words.collect(),
		#[cfg(target_os = "linux")]
		joined,
	})
}

/// Whether `name` can name a sandbox: ASCII letters, digits and `-` (never
/// first).
fn valid_name(name: &str) -> bool {
	!name.is_empty()
		&& !name.starts_with('-')
		&& name
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The sandbox a governor's command line (`--govern NAME`, after `sandbox`)
/// names; `None` for any other command line.
#[cfg(target_os = "macos")]
fn governor(mut words: impl Iterator<Item = OsString>) -> Option<String> {
	if words.next()? != macos::GOVERN {
		return None;
	}
	let name = words
		.next()?
		.into_string()
		.ok()
		.filter(|name| valid_name(name))?;
	words.next().is_none().then_some(name)
}

/// The directory a sandbox keeps its launchers' lock (and on macOS its
/// panes' notes and governor's lock) in: `<cache>/sandbox/<name>`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn state_dir(name: &str) -> Option<std::path::PathBuf> {
	stencil_os::user::Env::current()
		.cache_dir("Tern")
		.map(|cache| cache.join("sandbox").join(name))
}

/// Takes the exclusive lock in `dir` (made when missing) that serializes a
/// sandbox's launchers while one makes it; held until the file closes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn lock(dir: &std::path::Path) -> std::io::Result<std::fs::File> {
	std::fs::create_dir_all(dir)?;
	let file = std::fs::OpenOptions::new()
		.create(true)
		.truncate(false)
		.write(true)
		.open(dir.join("lock"))?;
	file.lock()?;
	Ok(file)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Parses `words` as `tern sandbox`'s arguments.
	fn parse_words(words: &[&str]) -> Result<Args, Usage> {
		parse(words.iter().map(OsString::from))
	}

	/// Options end at the first `--`; what follows is the program's, even
	/// when it looks like an option.
	#[test]
	fn the_program_starts_after_the_first_separator() {
		let args =
			parse_words(&["--cpus", "2", "--name", "tern-1-2", "--", "--memory", "--"]).unwrap();
		assert_eq!(args.name, "tern-1-2");
		assert_eq!(args.limits, Limits { cpus: NonZeroU16::new(2), memory_mib: None });
		assert_eq!(args.program, "--memory");
		assert_eq!(args.arguments, ["--"]);
	}

	/// Only a descriptor above standard error can be the launcher's lock.
	#[cfg(target_os = "linux")]
	#[test]
	fn joined_requires_a_descriptor_above_stdio() {
		let joined = |fd: &str| parse_words(&["--name", "a", "--joined", fd, "--", "sh"]);
		for fd in ["-2", "-1", "0", "1", "2", "2147483648", "x"] {
			assert!(joined(fd).is_err(), "{fd}");
		}
		assert_eq!(joined("3").unwrap().joined, Some(3));
	}

	/// A wrong command line is refused, never guessed at.
	#[test]
	fn wrong_command_lines_are_refused() {
		let cases: [(&[&str], Usage); 9] = [
			(&["--name", "a", "bash"], Usage::Unknown(String::from("bash"))),
			(&["--name", "a", "--cpu", "2", "--", "sh"], Usage::Unknown(String::from("--cpu"))),
			(&["--name", "a"], Usage::NoProgram),
			(&["--name", "a", "--"], Usage::NoProgram),
			(&["--cpus", "2", "--", "sh"], Usage::NoName),
			(&["--name", "a", "--memory"], Usage::NoValue("--memory")),
			(&["--name", "a", "--name", "b", "--", "sh"], Usage::Twice("--name")),
			(&["--name", "-a", "--", "sh"], Usage::Name(String::from("-a"))),
			(&["--name", "a/b", "--", "sh"], Usage::Name(String::from("a/b"))),
		];
		for (words, error) in cases {
			assert_eq!(parse_words(words), Err(error), "{words:?}");
		}
		for (flag, value) in
			[("--cpus", "0"), ("--cpus", "70000"), ("--memory", "-1"), ("--memory", "1g")]
		{
			assert_eq!(
				parse_words(&["--name", "a", flag, value, "--", "sh"]),
				Err(Usage::Number {
					flag:  if flag == "--cpus" {
						"--cpus"
					} else {
						"--memory"
					},
					value: String::from(value),
				}),
			);
		}
	}

	/// What the launcher line [`crate::limits::Sandbox::launcher`] makes
	/// parses back to the same sandbox.
	#[test]
	fn the_launcher_line_parses_back() {
		let sandbox = crate::limits::Sandbox {
			name:   String::from("tern-0a1b2c3d-7"),
			limits: Limits { cpus: NonZeroU16::new(3), memory_mib: NonZeroU32::new(1536) },
		};
		let mut line = sandbox.launcher("/t");
		line.extend([String::from("bash"), String::from("-l")]);
		let args = parse_words(&line.iter().skip(2).map(String::as_str).collect::<Vec<_>>()).unwrap();
		assert_eq!((args.name, args.limits), (sandbox.name, sandbox.limits));
		assert_eq!(
			(args.program, args.arguments),
			(OsString::from("bash"), vec![OsString::from("-l")])
		);
	}
}

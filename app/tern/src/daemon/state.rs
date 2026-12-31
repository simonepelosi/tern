//! The daemon's state on disk, so that a daemon started after it ended can
//! offer its sessions again ([`State`] is the format).
//!
//! The manifest is `daemon.state` in the user's state directory ([`path`];
//! `%LOCALAPPDATA%\Tern` on Windows, whose profile ACL keeps it the user's),
//! `0600`, paired with one incremental compressed shard per pane in `panes/`
//! beside it ([`file`]). The loop
//! captures the state right after a window sends its structure and, while
//! panes write output, every [`SAVE_EVERY`]; the [`Store`]'s thread caps
//! and saves it, so the loop never waits on the disk. A daemon told to stop
//! (on Unix SIGTERM, SIGHUP or SIGINT, or a window's
//! [`Request::Stop`](super::wire::Request::Stop)) or idling out (no window
//! and nothing running: a host shutting down may have killed its programs)
//! writes it one last time; every daemon keeps it. Windows closed for good
//! leave it empty.
//!
//! A daemon that finds the file as it starts (holding the lock, so no other
//! daemon runs) starts every saved pane afresh in its last directory at its
//! last size, with the saved screen and scrollback ([`seed`]) as scrollback
//! above what the new program shows. A shell that sat at its prompt leaves
//! that prompt (and what was half typed on it) out, as the new shell prints
//! its own; a shell running a command keeps every row, the command's line
//! included. Native TSP surfaces on it stay surfaces: the screen snapshot
//! carries their last documents, and they come back closed, read-only in
//! that scrollback where their anchor rows went (not flattened to text),
//! where the new shell's prompts leave them.
//!
//! Programs that speak the Program Resume Protocol (OSC 7577) report their
//! own resume command and working directory ([`plan_resume`]). When a pane
//! carries an accepted OSC 7577 record from the same OS user (still alive or
//! exited within [`RESUME_EXIT_GRACE_MS`] before the daemon ended), the daemon
//! resumes it directly—passing `argv` verbatim without shell parsing (only a
//! `tern acp` chat's launcher becomes the running Tern's: [`resume_argv`];
//! its arguments and directory stay as recorded), either
//! via a private one-time file at the integrated shell's first prompt, via a
//! login shell positional-argument exec for `-c` panes, or as the first
//! process on the pseudoterminal.
//!
//! For programs without OSC 7577, an agent pane (a login shell running
//! `-c COMMAND`) whose chat reported its session ([`Handle`]: an omp's
//! session file, the OSC 1337 user variable [`OMP_SESSION_VAR`], still on
//! disk; or a `tern acp` chat's `<agent>:<session>`, the user variable
//! [`ACP_SESSION_VAR`]) runs again resuming that session ([`relaunch`]): an
//! omp its command without the task it was started on ([`task`]), an ACP chat
//! `tern acp`. An agent pane whose chat reported
//! no session runs its command again as it was when that is a `tern acp` chat
//! or an interactive program safe to start again ([`rerun`], [`restartable`]:
//! Claude Code's own interface, an editor).
//! Every other pane runs its program as a login shell (with the native
//! prompt style it had), and the structure the next window's welcome offers
//! marks it `"restored": true` (its window drops the agent command it
//! named). A shell that was running an omp gets `omp --resume FILE` typed at
//! its first prompt ([`typed_reopen`]; an ACP chat
//! `tern acp --resume AGENT:SESSION`); a shell that was running another
//! restartable program gets that command line typed again ([`typed_rerun`]:
//! `claude`, `nvim notes.md`). A command its user did not quit counts as still
//! running ([`quit`]): a host shutting down stops every program, often before
//! the daemon, whose last save then finds the shell back at its prompt, and a
//! crash may end one at any time. The daemon's own saves replace the file from
//! then on.
//!
//! The same relaunch starts the pane a chat forks into, with `--fork` in
//! place of `--resume` ([`Reopen`]).
//!
//! Before either opens a session, the plugins' `reopen` filters may name the
//! command to open it with in place of Tern's (`omp`, the agent command,
//! `tern acp`), so a wrapper Tern cannot tell from the program it runs
//! (`sandbox -k omp`) comes back with it ([`Opening`]).

mod file;
mod task;
use std::{
	borrow::Cow,
	collections::BTreeMap,
	io::{self, Write as _},
	path::{Path, PathBuf},
	thread::JoinHandle,
	time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use flume::{Receiver, Sender};
use stencil_hash::{HashMap, HashSet};
use stencil_os::{path::enterable_dir, user::Env};
use stencil_term::{Config, Prompt, Screen, SurfaceEnv, Theme};

use self::file::Log;
use super::{
	identity::Actor,
	wire::{PaneState, ResumeRecord, Showing, State},
};
pub use crate::session::shell_events::parse_omp_session as session_file;
#[cfg(doc)]
use crate::session::shell_events::{ACP_SESSION_VAR, OMP_SESSION_VAR, command_was_quit as quit};
pub(super) use crate::session::shell_events::{
	SessionHandle as Handle, parse_acp_session as acp_session,
};
use crate::{pathlink::wsl_at, profile::command_args};
/// Grace window after an OSC 7577 owning process exits during which its record
/// still counts as running if the terminal shuts down (protocol guidance:
/// 1–2s).
pub(super) const RESUME_EXIT_GRACE_MS: u64 = 2_000;
/// Maximum OSC 7577 records kept per pane.
pub(super) const MAX_RESUME_RECORDS: usize = 64;
/// How often output is saved at most (a new structure is saved at once).
pub(super) const SAVE_EVERY: Duration = Duration::from_secs(10);
/// The least time between two saves a run of structure changes (a split
/// being dragged) causes.
pub(super) const LAYOUT_GAP: Duration = Duration::from_secs(1);
/// Most bytes of (compressed) scrollback kept per pane; older lines go. The
/// daemon snapshots no more than this ([`Screen::save_history_within`]),
/// so a save costs the same however long the scrollback.
pub(super) const PANE_HISTORY_CAP: usize = 2 << 20;
/// Most bytes a save keeps; past it the biggest scrollbacks lose their
/// oldest lines first.
const STATE_CAP: usize = 64 << 20;
/// The file's name in the state directory.
const FILE: &str = "daemon.state";
/// The first argument after `-c COMMAND` in a POSIX shell's (its `$0`) or
/// fish's (`$argv[1]`) relaunched agent command.
const RELAUNCHED: &str = "tern";

impl Handle {
	/// The command a relaunch runs in place of the pane's own: none for an
	/// omp (its command runs again, [`Flavor::without_task`]); `tern acp` for
	/// an ACP chat, whatever command started it, as the chat may have switched
	/// agents since.
	pub(super) const fn launcher(&self) -> Option<&'static str> {
		match self {
			Self::Omp(_) => None,
			Self::Acp(_) => Some("tern acp"),
		}
	}

	/// The command a [`typed_reopen`] types in `shell` before its flag.
	fn typed_prefix(&self, shell: Flavor) -> Cow<'static, str> {
		match self {
			Self::Omp(_) => Cow::Borrowed("omp"),
			Self::Acp(_) => Cow::Owned(acp_launcher(shell)),
		}
	}

	/// Whether the session, reported in a pane running `shell` in `cwd`, can
	/// still be reopened: an omp's file is on disk; an ACP agent keeps its own
	/// sessions. An omp's file in WSL is looked for where Windows reaches it
	/// ([`wsl_at`]), and taken to be there when Windows can't say.
	pub(super) fn exists(&self, shell: Option<Flavor>, cwd: &str) -> bool {
		match self {
			Self::Omp(file) if shell == Some(Flavor::Wsl) => {
				posix_path(file)
					&& wsl_at(Path::new(file), Path::new(cwd), true)
						.is_none_or(|file| file.try_exists().unwrap_or(true))
			},
			Self::Omp(file) => {
				crate::session::shell_events::host_omp_session(file).is_some_and(Path::is_file)
			},
			Self::Acp(_) => true,
		}
	}

	/// Whether `shell`, working in `cwd`, can be handed the session: it is
	/// well formed and still there, and no ACP chat in WSL, where the
	/// `tern acp` that reopens it is not this executable.
	fn opens_in(&self, shell: Flavor, cwd: &str) -> bool {
		self.valid()
			&& !(shell == Flavor::Wsl && matches!(self, Self::Acp(_)))
			&& self.exists(Some(shell), cwd)
	}

	/// The chat it is, as the plugins' `reopen` filters name it: `omp` or
	/// `acp`.
	pub(super) const fn agent(&self) -> &'static str {
		match self {
			Self::Omp(_) => "omp",
			Self::Acp(_) => "acp",
		}
	}

	/// The session file or `<agent>:<session>`.
	pub(super) fn text(&self) -> &str {
		match self {
			Self::Omp(text) | Self::Acp(text) => text,
		}
	}

	/// Whether its text is well formed for its kind ([`session_file`],
	/// [`acp_session`]), so every quoting a relaunch uses keeps it whole.
	fn valid(&self) -> bool {
		match self {
			Self::Omp(file) => session_file(file).is_some(),
			Self::Acp(session) => acp_session(session).is_some(),
		}
	}
}

/// How a relaunched chat opens the session it is handed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reopen {
	/// `--resume`: it goes on with that session (a restored pane).
	Resume,
	/// `--fork`: it goes on with a copy of that session under an id of its
	/// own (the pane an omp forks into: `fork` in [`super::json`]).
	Fork,
}

impl Reopen {
	/// Every way, to recognize the relaunches each made.
	const ALL: [Self; 2] = [Self::Resume, Self::Fork];

	/// What a POSIX shell's relaunched agent command gets appended: the
	/// session file is the shell's first positional parameter, never spliced
	/// into the command.
	const fn posix(self) -> &'static str {
		match self {
			Self::Resume => " --resume \"$1\"",
			Self::Fork => " --fork \"$1\"",
		}
	}

	/// What a fish relaunched agent command gets appended: fish puts every
	/// argument after `-c COMMAND` in `$argv`, so the file is its second.
	const fn fish(self) -> &'static str {
		match self {
			Self::Resume => " --resume \"$argv[2]\"",
			Self::Fork => " --fork \"$argv[2]\"",
		}
	}

	/// Its name for the plugins' `reopen` filters.
	pub(super) const fn name(self) -> &'static str {
		match self {
			Self::Resume => "resume",
			Self::Fork => "fork",
		}
	}

	/// The flag a chat's command opens its session with.
	pub(super) const fn flag(self) -> &'static str {
		match self {
			Self::Resume => "--resume",
			Self::Fork => "--fork",
		}
	}
}

/// The shell a pane runs in ([`crate::profile::shell`]), which decides how
/// a relaunch of its `-c COMMAND` passes it the session file, and how a
/// [`typed_reopen`] quotes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Flavor {
	/// A POSIX shell (`zsh`, `bash`, `sh`): the file is its first positional
	/// parameter.
	Posix,
	/// fish: the file is `$argv[2]`.
	Fish,
	/// PowerShell: the file is a single-quoted literal in the command.
	PowerShell,
	/// nu, which ignores the arguments after `-c COMMAND`: the file is a
	/// quoted literal in the command, single-quoted unless it holds a `'`.
	Nu,
	/// wsl.exe, whose command goes through the distribution's login shell
	/// ([`command_args`]): the file is a literal in it, quoted as POSIX shells
	/// and fish read.
	Wsl,
}

impl Flavor {
	/// The flavor of `program` (a pane's program; empty: this host's
	/// [`crate::profile::shell`]), by its file name; `None` for a shell Tern
	/// can't pass the file to (xonsh, elvish, cmd, …).
	pub(super) fn of(program: &str) -> Option<Self> {
		let program = if program.is_empty() {
			crate::profile::shell()
		} else {
			program
		};
		match crate::profile::shell_name(program).as_str() {
			"sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "yash" => Some(Self::Posix),
			"fish" => Some(Self::Fish),
			"pwsh" | "powershell" => Some(Self::PowerShell),
			"nu" => Some(Self::Nu),
			"wsl" => Some(Self::Wsl),
			_ => None,
		}
	}

	/// Splits this shell's `args` before the command they run: the options up
	/// to its flag, and the command with any arguments after it. wsl.exe's is
	/// one command whose words are arguments of their own. `None` when they
	/// run no command, or a wsl.exe's not as [`command_args`] writes it.
	fn split_command(self, args: &[String]) -> Option<(&[String], Cow<'_, [String]>)> {
		if self == Self::Wsl {
			let at = args.iter().position(|a| a == "--")?;
			let (options, words) = args.split_at(at + 1);
			return (options == ["--shell-type", "login", "--"])
				.then(|| (options, Cow::Owned(vec![words.join(" ")])));
		}
		let at = args.iter().position(|a| a == "-c")?;
		let (options, run) = args.split_at(at + 1);
		Some((options, Cow::Borrowed(run)))
	}

	/// What a command relaunched to `reopen` its session file gets appended
	/// before the file argument, in the shells that pass it as one.
	const fn suffix(self, reopen: Reopen) -> &'static str {
		match self {
			Self::Fish => reopen.fish(),
			Self::Posix | Self::PowerShell | Self::Nu | Self::Wsl => reopen.posix(),
		}
	}

	/// What calls a program named by a quoted word, which this shell would
	/// otherwise read as a string: PowerShell's `& `, nu's `^`.
	const fn call(self) -> &'static str {
		match self {
			Self::PowerShell => "& ",
			Self::Nu => "^",
			Self::Posix | Self::Fish | Self::Wsl => "",
		}
	}

	/// `words` as one command line for this shell: a single word as it is
	/// (`make -j8 | tee log`), several quoted where they need it, with
	/// [`Self::call`] before a quoted program (`& 'C:\a b\x.exe' arg`).
	pub(super) fn command_line(self, words: &[String]) -> Option<String> {
		match words {
			[one] => Some(one.clone()),
			_ => self.argv_line(words),
		}
	}

	/// Quotes an argv as a command, even when it names just one executable.
	pub(super) fn argv_line(self, words: &[String]) -> Option<String> {
		let (first, rest) = words.split_first()?;
		let mut line = String::new();
		if self.needs_quotes(first) {
			line.push_str(self.call());
		}
		self.word_into(first, &mut line);
		for word in rest {
			line.push(' ');
			self.word_into(word, &mut line);
		}
		Some(line)
	}

	/// Runs `line` in this shell with environment variable `key=value` scoped
	/// to that command alone.
	pub(super) fn with_env(self, key: &str, value: &str, line: &str) -> String {
		let mut command = String::new();
		match self {
			Self::Posix | Self::Wsl => {
				command.push_str(key);
				command.push('=');
				self.word_into(value, &mut command);
				command.push(' ');
				command.push_str(line);
			},
			Self::Fish => {
				command.push_str("env ");
				command.push_str(key);
				command.push('=');
				self.word_into(value, &mut command);
				command.push(' ');
				command.push_str(line);
			},
			Self::Nu => {
				command.push_str("with-env {");
				command.push_str(key);
				command.push_str(": ");
				self.quoted_into(value, &mut command);
				command.push_str("} { ");
				command.push_str(line);
				command.push_str(" }");
			},
			Self::PowerShell => {
				command.push_str("$__tern_prev = $env:");
				command.push_str(key);
				command.push_str("; $env:");
				command.push_str(key);
				command.push_str(" = ");
				self.quoted_into(value, &mut command);
				command.push_str("; try { ");
				command.push_str(line);
				command.push_str(" } finally { if ($null -eq $__tern_prev) { Remove-Item Env:");
				command.push_str(key);
				command.push_str(" -ErrorAction SilentlyContinue } else { $env:");
				command.push_str(key);
				command.push_str(" = $__tern_prev } }");
			},
		}
		command
	}

	/// Runs a resume line from `cwd` in a retained shell, never from a
	/// different directory if the change of directory fails.
	pub(super) fn in_dir(self, cwd: &str, line: &str) -> Option<String> {
		if !Path::new(cwd).is_absolute() || cwd.chars().any(char::is_control) {
			return None;
		}
		let mut command = String::from(match self {
			Self::PowerShell => "Set-Location -ErrorAction Stop -LiteralPath ",
			_ => "cd ",
		});
		self.quoted_into(cwd, &mut command);
		command.push_str(match self {
			Self::Posix | Self::Wsl => " && ",
			Self::Fish => "; and ",
			Self::PowerShell | Self::Nu => "; ",
		});
		command.push_str(line);
		Some(command)
	}

	/// Whether `word` must be quoted to reach a command as itself.
	fn needs_quotes(self, word: &str) -> bool {
		let safe = match self {
			Self::Posix | Self::Fish | Self::Wsl => "@%+=:,./_-",
			// `@`, `%`, `,` and `+` mean something to PowerShell; `\` doesn't.
			Self::PowerShell => ":./_-\\",
			// `@` and `%` start a nu attribute or sigil; `\` means nothing.
			Self::Nu => "+=:,./_-\\",
		};
		word.is_empty()
			|| !word
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || safe.contains(c))
	}

	/// Appends `word` to `line`, quoted when it [`Self::needs_quotes`].
	fn word_into(self, word: &str, line: &mut String) {
		if self.needs_quotes(word) {
			self.quoted_into(word, line);
		} else {
			line.push_str(word);
		}
	}

	/// Appends `text` to `line` as one of this shell's quoted words:
	/// single-quoted, or in nu double-quoted when `text` holds a `'` (nu's
	/// single-quoted strings escape nothing).
	fn quoted_into(self, text: &str, line: &mut String) {
		if matches!(self, Self::Nu) && text.contains('\'') {
			line.push('"');
			for c in text.chars() {
				if matches!(c, '"' | '\\') {
					line.push('\\');
				}
				line.push(c);
			}
			line.push('"');
			return;
		}
		line.push('\'');
		for c in text.chars() {
			match self {
				Self::Posix | Self::Wsl if c == '\'' => line.push_str("'\\''"),
				Self::Fish if matches!(c, '\'' | '\\') => {
					line.push('\\');
					line.push(c);
				},
				Self::PowerShell if powershell_quote(c) => {
					line.push(c);
					line.push(c);
				},
				_ => line.push(c),
			}
		}
		line.push('\'');
	}

	/// The text of `literal` when it is one whole quoted word as
	/// [`Self::quoted_into`] writes it in PowerShell (two quotes in a row
	/// are one, a lone quote closes it), nu (single-quoted, or double-quoted
	/// with `\"` and `\\`) or WSL (single-quoted, each quote in it `'\''`);
	/// `None` otherwise, and in the shells that pass the file as an argument.
	fn unquote(self, literal: &str) -> Option<String> {
		let mut text = String::with_capacity(literal.len());
		match self {
			Self::PowerShell => {
				let mut chars = literal.chars();
				if !powershell_quote(chars.next()?) {
					return None;
				}
				loop {
					let c = chars.next()?;
					if !powershell_quote(c) {
						text.push(c);
						continue;
					}
					match chars.next() {
						None => return Some(text),
						Some(quote) if powershell_quote(quote) => text.push(quote),
						Some(_) => return None,
					}
				}
			},
			Self::Nu => {
				if let Some(inside) = literal.strip_circumfix('\'', '\'') {
					return (!inside.contains('\'')).then(|| inside.to_owned());
				}
				let mut chars = literal.strip_prefix('"')?.chars();
				loop {
					match chars.next()? {
						'"' => return chars.next().is_none().then_some(text),
						'\\' => text.push(chars.next().filter(|c| matches!(c, '"' | '\\'))?),
						c => text.push(c),
					}
				}
			},
			Self::Wsl => {
				let inside = literal.strip_circumfix('\'', '\'')?;
				let whole = !inside.split(r"'\''").any(|part| part.contains('\''));
				whole.then(|| inside.replace(r"'\''", "'"))
			},
			Self::Posix | Self::Fish => None,
		}
	}

	/// `command` as a relaunch in a shell that quotes the session into it
	/// (PowerShell, nu, WSL) left it: the command it ran again, the session it
	/// opened and how, when it ends in a [`Reopen::flag`] and one whole
	/// quoted word ([`Self::unquote`]).
	fn relaunched(self, command: &str) -> Option<(&str, String, Reopen)> {
		command.rmatch_indices(" --").find_map(|(at, _)| {
			let (reopen, literal) = Reopen::ALL.into_iter().find_map(|reopen| {
				let literal = command[at + 1..]
					.strip_prefix(reopen.flag())?
					.strip_prefix(' ')?;
				Some((reopen, literal))
			})?;
			Some((&command[..at], self.unquote(literal)?, reopen))
		})
	}
}

/// How a `shell` command line runs `tern acp`: this executable
/// ([`crate::exe`]) quoted for the shell (`'/…/tern' acp`; PowerShell
/// `& '…' acp`, nu `^'…' acp`), so the chat needs no `tern` on the pane's
/// `PATH` and is this build; `tern acp` when the executable is unknown.
fn acp_launcher(shell: Flavor) -> String {
	launcher(shell, crate::exe())
}

/// [`acp_launcher`] with executable `exe`.
fn launcher(shell: Flavor, exe: Option<&str>) -> String {
	let Some(exe) = exe else {
		return String::from("tern acp");
	};
	let mut line = String::from(shell.call());
	shell.quoted_into(exe, &mut line);
	line.push_str(" acp");
	line
}

/// `args` of shell `program` with their `tern acp` command run through
/// [`acp_launcher`].
///
/// The command is the `-c` one as Tern writes it: an agent block's
/// `tern acp <id>`, a relaunch's [`Handle::launcher`]. `None` when they run
/// no such command or `program` is a shell of no known [`Flavor`]. Applied
/// as a pane starts, never to the arguments it keeps, which a restore reads
/// back.
pub fn own_acp(program: &str, args: &[String]) -> Option<Vec<String>> {
	let shell = Flavor::of(program)?;
	let at = args.iter().position(|a| a == "-c")?;
	let rest = args.get(at + 1)?.strip_prefix("tern acp")?;
	if !(rest.is_empty() || rest.starts_with(' ')) {
		return None;
	}
	let mut own = args.to_vec();
	own[at + 1] = format!("{}{rest}", acp_launcher(shell));
	Some(own)
}

/// `args` of shell `program` with their `omp` command told it runs inside
/// Tern: `--append-system-prompt` [`crate::omp::SYSTEM_NOTE`] after the
/// `omp` it starts with, quoted for the shell.
///
/// The command is the `-c` one: an agent block's (Settings' agent command,
/// `omp` unless changed), a relaunch's `omp --resume`. `None` when it starts
/// with no `omp` word or `program` is a shell of no known [`Flavor`].
/// Applied as a pane starts, as [`own_acp`] is.
#[cfg(desktop)]
pub fn omp_note(program: &str, args: &[String]) -> Option<Vec<String>> {
	let shell = Flavor::of(program)?;
	let at = args.iter().position(|a| a == "-c")?;
	let rest = args.get(at + 1)?.strip_prefix("omp")?;
	if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
		return None;
	}
	let mut line = String::from("omp --append-system-prompt ");
	shell.quoted_into(crate::omp::SYSTEM_NOTE, &mut line);
	line.push_str(rest);
	let mut own = args.to_vec();
	own[at + 1] = line;
	Some(own)
}

/// Whether PowerShell reads `c` as a single quote: `'` and the typographic
/// `‘`, `’`, `‚`, `‛`.
const fn powershell_quote(c: char) -> bool {
	matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}')
}

/// `value` when it can name a fork's handoff (`--handoff TOKEN`).
///
/// The handoff is a file in the forked `tern acp` chat's cache: 1 to 64 of
/// `[a-z0-9-]`, starting with a letter or digit, so it needs no quoting in
/// any shell and stays one file name.
pub fn handoff_token(value: &str) -> Option<&str> {
	let ok = (1..=64).contains(&value.len())
		&& value
			.bytes()
			.enumerate()
			.all(|(i, b)| b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && b == b'-'));
	ok.then_some(value)
}

/// What a forked `tern acp` chat's command gets appended, before its
/// handoff token and a closing `'`.
const HANDOFF: &str = " --handoff '";

/// Hands the `tern acp` chat a fork opens the handoff `token` its fork left
/// ([`handoff_token`]): appends ` --handoff 'TOKEN'` to `command`, a
/// [`relaunch`]'s `-c` command or a [`typed_reopen`] line; the same in
/// every shell, as a token needs no escaping. A later relaunch drops it
/// ([`relaunch_in`]): the handoff is the fork's first start only.
pub(super) fn hand_over(command: &mut String, token: &str) {
	command.push_str(HANDOFF);
	command.push_str(token);
	command.push('\'');
}

/// `command` without the ` --handoff 'TOKEN'` a [`hand_over`] appended, if
/// it ends in one.
fn without_handoff(command: &str) -> &str {
	command
		.rsplit_once(HANDOFF)
		.filter(|(_, rest)| rest.strip_suffix('\'').and_then(handoff_token).is_some())
		.map_or(command, |(command, _)| command)
}

/// A chat session a [`relaunch`] or [`typed_reopen`] is about to open, as
/// its `filter` (the plugins' `reopen` filters) hears of it.
pub(super) struct Opening<'a> {
	/// The session.
	pub(super) handle:  &'a Handle,
	/// How it opens.
	pub(super) reopen:  Reopen,
	/// What Tern runs before the flag and the session: `omp` typed at a
	/// prompt, the agent pane's own command without its first prompt,
	/// `tern acp`.
	pub(super) command: &'a str,
}

/// The arguments that run a saved agent pane's chat again, opening the
/// session it reported (`handle`) as `reopen` says, in its shell `program`
/// working in `cwd` ([`relaunch_in`]); `None` in a shell of no known
/// [`Flavor`].
pub(super) fn relaunch(
	program: &str,
	args: &[String],
	cwd: &str,
	handle: Option<&Handle>,
	reopen: Reopen,
	filter: impl FnOnce(Opening<'_>) -> Option<String>,
) -> Option<Vec<String>> {
	relaunch_in(Flavor::of(program)?, args, cwd, handle, reopen, filter)
}

/// The arguments that run a saved agent pane's chat again in a `shell`
/// shell, opening the session it reported (`handle`) as `reopen` says: the
/// command is what `filter` names in place of the handle's
/// [`Handle::launcher`], else of the pane's own without the task it was
/// started on, which the session holds ([`Flavor::without_task`]); `args`
/// a login shell's `[FLAGS…, "-c", COMMAND]` become
/// `[FLAGS…, "-c", COMMAND --resume "$1", "tern", SESSION]` in a POSIX shell
/// (`"$argv[2]"` in fish; `--restore` or `--fork` as `reopen` says),
/// `[FLAGS…, "-c", "COMMAND --resume 'SESSION'"]` in PowerShell (each quote
/// in SESSION doubled) and nu (SESSION double-quoted when it holds a `'`);
/// wsl.exe's `["--shell-type", "login", "--", COMMAND's words…]` get that
/// flag and quoted SESSION as words too. `args` may be such a relaunch: its
/// command runs again, without the handoff a [`hand_over`] gave its first
/// start, and with no session reported since, it opens its own the way it did
/// (an ACP chat's when it is an `<agent>:<session>`, else an omp's file).
/// `None` (restore a login shell) when `args` run no command or more than
/// it, `shell` can't open the session ([`Handle::opens_in`]), or a wsl.exe's
/// command line can't carry its file.
fn relaunch_in(
	shell: Flavor,
	args: &[String],
	cwd: &str,
	handle: Option<&Handle>,
	reopen: Reopen,
	filter: impl FnOnce(Opening<'_>) -> Option<String>,
) -> Option<Vec<String>> {
	let (options, run) = shell.split_command(args)?;
	let (command, opened) = match (shell, run.as_ref()) {
		(Flavor::Posix | Flavor::Fish, [command]) => (command.as_str(), None),
		(Flavor::Posix | Flavor::Fish, [command, name, opened]) if name == RELAUNCHED => {
			let command = without_handoff(command);
			Reopen::ALL.into_iter().find_map(|was| {
				let command = command.strip_suffix(shell.suffix(was))?;
				Some((command, Some((Cow::Borrowed(opened.as_str()), was))))
			})?
		},
		(Flavor::PowerShell | Flavor::Nu | Flavor::Wsl, [command]) => {
			match shell.relaunched(without_handoff(command)) {
				Some((command, opened, was)) => (command, Some((Cow::Owned(opened), was))),
				None => (command.as_str(), None),
			}
		},
		_ => return None,
	};
	let reopened;
	let (handle, reopen) = match (handle, opened) {
		(Some(handle), _) => (handle, reopen),
		(None, Some((opened, was))) => {
			let opened = opened.into_owned();
			// By its form: a `reopen` filter may have wrapped `tern acp`.
			reopened = if acp_session(&opened).is_some() {
				Handle::Acp(opened)
			} else {
				Handle::Omp(opened)
			};
			(&reopened, was)
		},
		(None, None) => return None,
	};
	if command.trim().is_empty() || !handle.opens_in(shell, cwd) {
		return None;
	}
	let own = handle
		.launcher()
		.map_or_else(|| shell.without_task(command), Cow::Borrowed);
	let filtered = filter(Opening { handle, reopen, command: &own });
	let command = filtered.as_deref().unwrap_or(&own);
	let text = handle.text();
	let quoted_line = || {
		let mut line = format!("{command} {} ", reopen.flag());
		shell.quoted_into(text, &mut line);
		line
	};
	let mut relaunched = options.to_vec();
	match shell {
		Flavor::Posix | Flavor::Fish => relaunched.extend([
			format!("{command}{}", shell.suffix(reopen)),
			RELAUNCHED.to_owned(),
			text.to_owned(),
		]),
		Flavor::PowerShell | Flavor::Nu => relaunched.push(quoted_line()),
		Flavor::Wsl => {
			// The words are joined by single spaces, and wsl.exe leaves the
			// escape of a `"` in what the shell reads.
			if text.contains('"') || !text.split_whitespace().eq(text.split(' ')) {
				return None;
			}
			return Some(command_args("wsl", &quoted_line()));
		},
	}
	Some(relaunched)
}

/// What a login shell `program` working in `cwd` (its `args` run no command)
/// is typed at its first prompt to open the chat session `handle` as `reopen`
/// says, quoted for the shell: `omp --resume 'FILE'` (`omp --restore 'FILE'`,
/// `tern acp --resume 'AGENT:SESSION'`) in a restored shell whose saved pane
/// was running that chat, so it comes back as if typed again; `--fork` in a
/// shell a chat forks into. `filter` may name the command typed in place of
/// `omp` (or of `tern acp`). `None` when `args` run a command (`-c`:
/// [`relaunch`] runs it again) or are any at all for wsl.exe (a restored one
/// starts without them, maybe in another distribution), the shell is of no
/// known [`Flavor`], or it can't open the session ([`Handle::opens_in`]).
pub(super) fn typed_reopen(
	program: &str,
	args: &[String],
	cwd: &str,
	handle: Option<&Handle>,
	reopen: Reopen,
	filter: impl FnOnce(Opening<'_>) -> Option<String>,
) -> Option<String> {
	let shell = Flavor::of(program)?;
	let runs_command = match shell {
		Flavor::Wsl => !args.is_empty(),
		_ => args.iter().any(|a| a == "-c"),
	};
	let handle = handle?;
	if runs_command || !handle.opens_in(shell, cwd) {
		return None;
	}
	let own = handle.typed_prefix(shell);
	let filtered = filter(Opening { handle, reopen, command: &own });
	let mut line = format!("{} {} ", filtered.as_deref().unwrap_or(&own), reopen.flag());
	shell.quoted_into(handle.text(), &mut line);
	Some(line)
}

/// What login shell `shell` is typed to resume omp session `file`.
///
/// `shell` is a program path or name (empty: this host's
/// [`crate::profile::shell`]; `None`: one Tern can't name, a remote host's
/// default). The line is `omp --resume 'FILE'` quoted for the shell's
/// [`Flavor`], as [`typed_reopen`] quotes. A shell Tern can't name is taken
/// for a POSIX one where the file is a POSIX path ([`posix_path`]): its host
/// is not Windows, and the login shells there read those quotes. In a named
/// shell of no known flavor (cmd.exe, xonsh), or one Tern can't name on a
/// Windows host, the file goes bare when it holds nothing any shell reads
/// as syntax ([`plain_in_every_shell`]). `None` otherwise, and for a file
/// that is no [`session_file`]. The file may be on another host: whether it
/// is on disk is the caller's to check.
#[cfg(hosts)]
pub fn typed_resume(shell: Option<&str>, file: &str) -> Option<String> {
	let handle = Handle::Omp(session_file(file)?.to_owned());
	let reopen = Reopen::Resume;
	let flavor = match shell {
		Some(shell) => Flavor::of(shell),
		None => posix_path(file).then_some(Flavor::Posix),
	};
	let Some(shell) = flavor else {
		return plain_in_every_shell(file).then(|| format!("omp {} {file}", reopen.flag()));
	};
	let mut line = format!("{} {} ", handle.typed_prefix(shell), reopen.flag());
	shell.quoted_into(handle.text(), &mut line);
	Some(line)
}

/// Whether `file` is a path as hosts other than Windows write them: rooted
/// at `/`, and no drive in a `file:` URL's form (`/C:/x`).
fn posix_path(file: &str) -> bool {
	file.starts_with('/') && crate::pathlink::windows_absolute(file).is_none()
}

/// Whether `word` reaches a command as itself unquoted in every shell:
/// only ASCII letters, digits and `/ \ : . _ -`.
#[cfg(hosts)]
fn plain_in_every_shell(word: &str) -> bool {
	word
		.chars()
		.all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '\\' | ':' | '.' | '_' | '-'))
}

/// The arguments a restore starts agent pane `program` (a login shell
/// running `args`, `[FLAGS…, "-c", COMMAND]` or wsl.exe's) with when it
/// relaunches no chat session ([`relaunch`]): its own, so its program starts
/// again, when COMMAND is a `tern acp` chat (one that reported no session:
/// Claude Code's own interface, say) or [`restartable`]. `None` (a login shell)
/// otherwise, and in a shell of no known [`Flavor`].
pub(super) fn rerun(program: &str, args: &[String]) -> Option<Vec<String>> {
	let (_, run) = Flavor::of(program)?.split_command(args)?;
	let [command] = run.as_ref() else {
		return None;
	};
	let acp = command
		.strip_prefix("tern acp")
		.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
	(acp || restartable(command)).then(|| args.to_vec())
}

/// How an accepted OSC 7577 record on a saved pane should be resumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ResumePlan {
	/// Run the command as the first process on the pseudoterminal (owning
	/// process was the first process, or the pane's shell has no integration).
	Direct { program: String, args: Vec<String>, cwd: String },
	/// Run the user's login shell with a `-c` script that resolves `argv[0]`
	/// on `$PATH` (bypassing builtins/functions/aliases) and runs it with all
	/// `argv` elements passed verbatim ([`shell_exec_args`]).
	ShellExec { program: String, args: Vec<String>, cwd: String },
	/// Start the interactive integrated login shell and hand `argv` via a
	/// one-time `0600` file (`TERN_RESUME_FILE`) executed at its first prompt.
	ShellFile { argv: Vec<String>, cwd: String },
	/// Reopen `tern acp` chat `session` through the plugins' `reopen` filters.
	/// Tern's command includes the record's `flags`, quoted for the pane's
	/// shell.
	Filtered { session: String, flags: String, cwd: String },
	/// The selected record's explicit `cwd` key names `dir`, which is not
	/// there now; per protocol, do not resume it anywhere else or fall back to
	/// heuristics. A restored pane waits for it (`server::persist`).
	Blocked { dir: PathBuf },
}

/// Current Unix wall-clock time in milliseconds.
pub(super) fn unix_now_ms() -> u64 {
	SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.ok()
		.and_then(|d| u64::try_from(d.as_millis()).ok())
		.unwrap_or(0)
}

/// Selects the highest-priority valid OSC 7577 record on `pane` accepted by
/// `current_user`:
///
/// 1. Same OS user (`record.user == current_user`).
/// 2. Valid `argv` and optional `cwd` (defense in depth on disk load).
/// 3. Still running at snapshot time, or exited within [`RESUME_EXIT_GRACE_MS`]
///    before `pane.saved_at_ms`.
/// 4. Prefers ancestors over descendants (drops any record whose `ancestors`
///    names another surviving record's `pid`).
/// 5. Among remaining records, prefers `first_process`, else the most recent.
pub(super) fn select_resume<'a>(
	pane: &'a PaneState,
	current_user: &str,
) -> Option<&'a ResumeRecord> {
	let surviving: Vec<&ResumeRecord> = pane
		.resume
		.iter()
		.filter(|r| {
			r.user == current_user
				&& stencil_term::resume::valid_argv(&r.argv)
				&& r.cwd.as_deref().is_none_or(stencil_term::resume::valid_cwd)
				&& match r.exited_at_ms {
					None => true,
					Some(exited) => pane
						.saved_at_ms
						.is_some_and(|saved| saved.saturating_sub(exited) <= RESUME_EXIT_GRACE_MS),
				}
		})
		.collect();
	if surviving.is_empty() {
		return None;
	}
	let roots: Vec<&ResumeRecord> = surviving
		.iter()
		.copied()
		.filter(|candidate| {
			!surviving
				.iter()
				.any(|other| other.pid != candidate.pid && candidate.ancestors.contains(&other.pid))
		})
		.collect();
	roots
		.iter()
		.rev()
		.find(|r| r.first_process)
		.or_else(|| roots.last())
		.copied()
}

/// Plans how to resume `pane`'s selected OSC 7577 record for `current_user`,
/// or `None` when the pane has no eligible OSC 7577 record.
/// With a plugin's `reopen` hook (`reopen_hooked`), a record of the pane's
/// own agent chat (it reported an omp session file or a `tern acp` session)
/// is left to the chat's reopening, which runs the hook (wrappers such as
/// `sandbox -k omp`); only the record knows the flags a chat's agent was
/// given, so they go along ([`ResumePlan::Filtered`]).
pub(super) fn plan_resume(
	pane: &PaneState,
	current_user: &str,
	reopen_hooked: bool,
) -> Option<ResumePlan> {
	let record = select_resume(pane, current_user)?;
	if reopen_hooked && pane.omp_session_file.is_some() && runs_omp(&record.argv) {
		return None;
	}
	let filtered = if reopen_hooked && pane.acp_session.is_some() && runs_acp(&record.argv) {
		let [_, _, flags @ .., option, session] = record.argv.as_slice() else {
			return None;
		};
		if flags.is_empty() || option != Reopen::Resume.flag() {
			return None;
		}
		let shell = Flavor::of(&pane.program)?;
		let mut line = String::new();
		for flag in flags {
			line.push(' ');
			shell.quoted_into(flag, &mut line);
		}
		Some((session.clone(), line))
	} else {
		None
	};
	let argv = resume_argv(&record.argv);
	// Working directory priority: explicit `cwd` key (must be enterable or do
	// not resume!), else OS process cwd at acceptance (if it still is), else
	// the pane's start directory (never untrusted OSC 7).
	let cwd = if let Some(explicit) = &record.cwd {
		let dir = Path::new(explicit);
		if !enterable_dir(dir) {
			tracing::info!(
				pane = pane.pane,
				cwd = %explicit,
				"not resuming an OSC 7577 record while its explicit cwd is unavailable"
			);
			return Some(ResumePlan::Blocked { dir: dir.to_owned() });
		}
		explicit.clone()
	} else if let Some(pcwd) = record
		.process_cwd
		.as_deref()
		.filter(|d| enterable_dir(Path::new(d)))
	{
		pcwd.to_owned()
	} else {
		pane.cwd.clone()
	};
	if let Some((session, flags)) = filtered {
		return Some(ResumePlan::Filtered { session, flags, cwd });
	}

	let is_c_pane = pane.args.iter().any(|a| a == "-c");
	let direct =
		|cwd| ResumePlan::Direct { program: argv[0].clone(), args: argv[1..].to_vec(), cwd };
	if record.first_process && !is_c_pane {
		return Some(direct(cwd));
	}
	if is_c_pane {
		return Some(match shell_exec_args(&pane.program, &pane.args, &argv) {
			Some(args) => ResumePlan::ShellExec { program: pane.program.clone(), args, cwd },
			None => direct(cwd),
		});
	}
	if supports_resume_file(&pane.program) {
		Some(ResumePlan::ShellFile { argv: argv.into_owned(), cwd })
	} else {
		Some(direct(cwd))
	}
}

/// The shell standing in for saved pane `pane`'s program while that waits
/// for its folder: the pane's own, or empty (this host's) when its program
/// ran as the pane's first process, with no shell to go back to.
pub(super) fn stand_in(pane: &PaneState) -> &str {
	let bare = pane.resume.iter().any(|r| r.first_process) && !pane.args.iter().any(|a| a == "-c");
	if bare { "" } else { &pane.program }
}

/// The command that runs a record's `argv` now, for its launch and for
/// telling that it is back: a chat's launcher is this Tern's ([`own_argv`]),
/// everything else is as recorded.
pub(super) fn resume_argv(argv: &[String]) -> Cow<'_, [String]> {
	own_argv(argv, crate::exe())
}

/// `argv` with the program of the running Tern, `exe`, when it is a Tern
/// launcher's `acp`. A chat reports the path of the Tern it ran in: after an
/// update that installs to a new path that is the previous version, or gone.
/// A package's wrapped binary (Nix's `.tern-wrapped`) counts as a launcher:
/// it is named as `exe` is.
///
/// Windows shells neither wait for the GUI-subsystem `tern.exe` nor hand it
/// their console, so where `exe` is that, the `tern.com` console launcher
/// recorded, or beside a recorded `tern.exe`, runs instead while it is there.
fn own_argv<'a>(argv: &'a [String], exe: Option<&str>) -> Cow<'a, [String]> {
	let named = |path: &str, names: &[&str]| {
		Path::new(path)
			.file_name()
			.is_some_and(|name| names.iter().any(|n| name.eq_ignore_ascii_case(n)))
	};
	let (Some(exe), [recorded, command, ..]) = (exe, argv) else {
		return Cow::Borrowed(argv);
	};
	let same_name = Path::new(recorded).file_name() == Path::new(exe).file_name();
	if command != "acp" || !(same_name || named(recorded, &["tern", "tern.exe", "tern.com"])) {
		return Cow::Borrowed(argv);
	}
	let console = Some(Path::new(recorded).with_file_name("tern.com"))
		.filter(|launcher| named(exe, &["tern.exe"]) && launcher.is_file())
		.and_then(|launcher| launcher.into_os_string().into_string().ok());
	let mut argv = argv.to_vec();
	argv[0] = console.unwrap_or_else(|| exe.to_owned());
	Cow::Owned(argv)
}

/// Whether the foreground program is omp itself or its script interpreter.
/// An arbitrary wrapper that takes `omp` as an argument does not own the chat.
pub(super) fn runs_omp(argv: &[String]) -> bool {
	let stem = |i: usize| Path::new(argv.get(i)?).file_stem()?.to_str();
	match stem(0) {
		Some("omp") => true,
		Some("bun" | "node" | "nodejs") => stem(1) == Some("omp"),
		_ => false,
	}
}

/// Whether the foreground program is the ACP chat host.
pub(super) fn runs_acp(argv: &[String]) -> bool {
	argv
		.first()
		.and_then(|arg| Path::new(arg).file_stem()?.to_str())
		.is_some_and(|name| name.eq_ignore_ascii_case("tern"))
		&& argv.get(1).is_some_and(|arg| arg == "acp")
}

/// Whether `program` (empty: host default shell) is a shell whose integration
/// reads and executes `TERN_RESUME_FILE` at its first prompt.
fn supports_resume_file(program: &str) -> bool {
	let program = if program.is_empty() {
		crate::profile::shell()
	} else {
		program
	};
	matches!(
		crate::profile::shell_name(program).as_str(),
		"zsh" | "bash" | "fish" | "pwsh" | "powershell" | "nu" | "xonsh"
	)
}

/// Builds login-shell `-c` arguments that load startup files and execute
/// `resume_argv` verbatim: from positional parameters, never shell source
/// text built from user data, in POSIX shells and fish; as quoted literals
/// in PowerShell, which passes no positional parameters
/// ([`powershell_exec`]).
fn shell_exec_args(
	program: &str,
	orig_args: &[String],
	resume_argv: &[String],
) -> Option<Vec<String>> {
	let at = orig_args.iter().position(|a| a == "-c")?;
	let shell = if program.is_empty() {
		crate::profile::shell()
	} else {
		program
	};
	let name = crate::profile::shell_name(shell);
	// fish rejects a command substitution in command position (after `exec`)
	// at parse time, so the resolved path goes through a variable.
	let script = match name.as_str() {
		"zsh" => {
			r#"if [[ $1 == /* ]]; then r=$1; else r=$(builtin whence -p -- "$1" 2>/dev/null); fi; [[ -n $r ]] && builtin exec -a "$1" -- "$r" "${@:2}""#
		},
		"bash" => {
			r#"if [[ $1 == /* ]]; then r=$1; else r=$(builtin type -P -- "$1" 2>/dev/null); fi; [[ -n $r ]] && builtin exec -a "$1" -- "$r" "${@:2}""#
		},
		"sh" | "dash" | "ksh" | "mksh" | "ash" | "yash" => {
			r#"p=$1; shift; case $p in /*) r=$p ;; *) r=; IFS=:; for d in $PATH; do [ -z "$d" ] && d=.; if [ -f "$d/$p" ] && [ -x "$d/$p" ]; then r="$d/$p"; break; fi; done ;; esac; [ -n "$r" ] && exec "$r" "$@""#
		},
		"fish" => {
			r"set p $argv[2]; set rest; if test (count $argv) -gt 2; set rest $argv[3..-1]; end; if string match -q '/*' -- $p; and test -x $p; exec $p $rest; else if command -q -- $p; set -l r (command -s -- $p); exec $r $rest; end"
		},
		"pwsh" | "powershell" => {
			let mut out = orig_args[..=at].to_vec();
			out.push(powershell_exec(resume_argv)?);
			return Some(out);
		},
		_ => return None,
	};
	let mut out = orig_args[..=at].to_vec();
	out.push(script.to_owned());
	out.push(RELAUNCHED.to_owned());
	out.extend_from_slice(resume_argv);
	Some(out)
}

/// The PowerShell `-c` command that runs `argv` verbatim: PowerShell reads
/// every argument after `-c` as command text and passes none on, so each
/// word is a quoted literal ([`Flavor::quoted_into`]), and the program
/// resolves as an application only (never an alias, function or cmdlet),
/// as the shell's resume-file runner resolves it.
fn powershell_exec(argv: &[String]) -> Option<String> {
	let (program, args) = argv.split_first()?;
	let shell = Flavor::PowerShell;
	let mut line = String::from("& (Get-Command -CommandType Application -TotalCount 1 -Name ");
	shell.quoted_into(program, &mut line);
	line.push(')');
	for arg in args {
		line.push(' ');
		shell.quoted_into(arg, &mut line);
	}
	Some(line)
}

/// Writes a private `0600` one-time resume file containing `argv` (one
/// LF-terminated argument per line) inside `dir`.
pub(super) fn write_resume_file(dir: &Path, pane: u64, argv: &[String]) -> Option<PathBuf> {
	let contents = stencil_term::resume::encode_resume_file(argv)?;
	if let Err(error) = stencil_os::fs::private_dirs().recursive(true).create(dir) {
		tracing::warn!(path = %dir.display(), %error, "cannot create resume directory");
		return None;
	}
	let mut nonce = [0u8; 8];
	let _ = getrandom::fill(&mut nonce);
	let tag = stencil_encoding::hex::encode(&nonce);
	let path = dir.join(format!("pane-{pane}-{tag}"));
	let mut file = match stencil_os::fs::private_files()
		.write(true)
		.create_new(true)
		.open(&path)
	{
		Ok(file) => file,
		Err(error) => {
			tracing::warn!(path = %path.display(), %error, "cannot create resume file");
			return None;
		},
	};
	if let Err(error) = file.write_all(contents.as_bytes()) {
		let _ = std::fs::remove_file(&path);
		tracing::warn!(path = %path.display(), %error, "cannot write resume file");
		return None;
	}
	Some(path)
}

/// Removes stale one-time resume files left behind by a previous run.
pub(super) fn clean_resume_dir(dir: &Path) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let _ = std::fs::remove_file(entry.path());
	}
}

/// What a restored login shell (its `args` run no command) is typed at its
/// first prompt to run again `command`, the command line it was running:
/// the line as it was, when [`restartable`]. `None` when `args` run a
/// command (`-c`: [`rerun`] runs it again) or the line is not restartable.
pub(super) fn typed_rerun(args: &[String], command: Option<&str>) -> Option<String> {
	if args.iter().any(|a| a == "-c") {
		return None;
	}
	command.filter(|line| restartable(line)).map(str::to_owned)
}

/// Whether shell command line `line` runs again safely in a restored pane:
/// one simple command (no list, pipe, redirection, substitution, variable
/// or control character, which could do more than start it) whose program
/// is interactive and does nothing until asked: an agent CLI, a terminal
/// editor, a monitor, a pager, lazygit. Builds, servers and scripts are
/// not: running them again unasked could repeat what they did.
pub(super) fn restartable(line: &str) -> bool {
	use crate::program::Program;
	if line.trim().is_empty()
		|| line.chars().any(|c| {
			c.is_control() || matches!(c, ';' | '&' | '|' | '<' | '>' | '`' | '$' | '(' | ')')
		}) {
		return false;
	}
	let Some(name) = tern_lens::command::program_name(line) else {
		return false;
	};
	let name = name.to_lowercase();
	let name = crate::program::strip_exe(&name);
	match Program::named(name) {
		Program::Claude
		| Program::Codex
		| Program::Omp
		| Program::Hermes
		| Program::Gemini
		| Program::CursorAgent
		| Program::Opencode
		| Program::Agent
		| Program::Vim
		| Program::Helix
		| Program::Btop
		| Program::Htop
		| Program::Top
		| Program::Monitor
		| Program::Lazygit
		| Program::Pager => true,
		// Not with a first prompt, which would be sent again.
		Program::Copilot | Program::Antigravity => {
			!tern_lens::command::words(line).iter().skip(1).any(|word| {
				matches!(
					word.split('=').next(),
					Some(
						"-i" | "--i" | "--interactive" | "-prompt-interactive" | "--prompt-interactive"
					)
				)
			})
		},
		// Not the GUI editors' launchers, which open windows of their own.
		Program::Editor => !matches!(name, "zed" | "code" | "cursor" | "subl" | "windsurf"),
		// Not emacsclient, which may open a frame of the server's.
		Program::Emacs => name == "emacs",
		_ => false,
	}
}

/// Where the daemon on `socket` keeps its state: `daemon.state` in the
/// user's state directory for the user's own daemon (the socket
/// [`super::socket_path`] names without `$TERN_DAEMON_SOCKET`), else beside
/// the socket as `<socket>.state` (tests, daemons side by side; on Windows,
/// where a pipe has no directory, `<pipe name>.state` in the state
/// directory).
pub(super) fn path(socket: &Path) -> Option<PathBuf> {
	let own = super::default_socket_path_in(Env::current());
	if own.as_deref() == Some(socket) {
		return state_dir().map(|dir| dir.join(FILE));
	}
	if cfg!(windows) {
		let pipe = socket.file_name()?.to_string_lossy();
		return state_dir().map(|dir| dir.join(format!("{pipe}.state")));
	}
	let mut name = socket.as_os_str().to_owned();
	name.push(".state");
	Some(PathBuf::from(name))
}

/// The user's state directory.
///
/// The settings directory when
/// `$TERN_CONFIG_DIR` relocates it, else the platform's state directory
/// for Tern ([`Env::state_dir`]; it stays on this machine, unlike roaming
/// settings on Windows).
pub fn state_dir() -> Option<PathBuf> {
	let env = Env::current();
	if env.path(crate::settings::CONFIG_DIR_ENV).is_some() {
		return crate::settings::config_dir_in(env);
	}
	env.state_dir("Tern")
}

/// Where a window with no daemon keeps its in-process file hub's hot-exit
/// journals.
///
/// `window-buffers/` in the user's state directory, apart from
/// the daemon's `buffers/` so the two hubs never journal one file twice.
pub fn window_journals() -> Option<PathBuf> {
	state_dir().map(|dir| dir.join("window-buffers"))
}

/// Where the daemon on `socket` says its user stopped its sessions (the
/// held marker, see the [module docs](super#tray)): beside its state file
/// ([`path`], [`marker_beside`]).
pub(super) fn held_marker(socket: &Path) -> Option<PathBuf> {
	path(socket).map(|state| marker_beside(&state))
}

/// Where the daemon on `socket` leaves its handoff while it upgrades in
/// place ([`Store::handoff`]), for a client telling whether that upgrade
/// is stuck (`super::rescue`).
#[cfg(unix)]
pub(super) fn handoff(socket: &Path) -> Option<PathBuf> {
	path(socket).map(|state| handoff_beside(&state))
}

/// The handoff file of the daemon keeping its state in `state`:
/// `<state file>.handoff`.
#[cfg(unix)]
fn handoff_beside(state: &Path) -> PathBuf {
	state.with_added_extension("handoff")
}

/// The held marker of the daemon keeping its state in `state`: `held`
/// beside `daemon.state` in the state directory, else `<name>.held` beside
/// the state file (tests, daemons side by side), so that each daemon's
/// marker holds only its own socket.
fn marker_beside(state: &Path) -> PathBuf {
	if state.file_name().is_some_and(|name| name == FILE) {
		state.with_file_name("held")
	} else {
		state.with_extension("held")
	}
}

/// Writes the held marker `marker`: the Unix time now, in seconds.
///
/// # Errors
/// When the file cannot be written.
pub(super) fn hold(marker: &Path) -> io::Result<()> {
	let now = SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or(0, |since| since.as_secs());
	write(marker, now.to_string().as_bytes())
}

/// Whether the held marker `marker` is there.
pub(super) fn is_held(marker: &Path) -> bool {
	check_held(marker).unwrap_or(false)
}

/// A remote login must distinguish a missing marker from a failed lookup.
pub(super) fn check_held(marker: &Path) -> io::Result<bool> {
	match std::fs::symlink_metadata(marker) {
		Ok(_) => Ok(true),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
		Err(error) => Err(error),
	}
}

/// Removes the held marker `marker`, if it is there.
pub(super) fn release(marker: &Path) {
	match std::fs::remove_file(marker) {
		Ok(()) => tracing::info!(path = %marker.display(), "sessions no longer held"),
		Err(error) if error.kind() == io::ErrorKind::NotFound => {},
		Err(error) => {
			tracing::warn!(path = %marker.display(), error = %error, "cannot remove the held marker");
		},
	}
}

/// Incremental daemon state update applied by the state writer thread
/// (`write_all`) onto its cached map of pane snapshots.
#[derive(Debug)]
pub(super) struct StateDelta {
	/// Next block id allocator value.
	pub(super) next_block:  u64,
	/// Per-window layout JSON map.
	pub(super) layouts:     BTreeMap<String, String>,
	/// Daemon terminal theme.
	pub(super) theme:       Theme,
	/// Last surface environment reported by a window.
	pub(super) surfaces:    Option<SurfaceEnv>,
	/// Live non-shadow pane ids in deterministic order.
	pub(super) live_ids:    Vec<u64>,
	/// What each device's window showing every window showed last.
	pub(super) showing:     HashMap<Actor, Showing>,
	/// Snapshots only for panes whose state changed since the last save.
	pub(super) dirty_panes: Vec<PaneState>,
}

/// The payload of a [`StateUpdate`]: a complete snapshot or an incremental
/// delta.
#[derive(Debug)]
pub(super) enum StateUpdateKind {
	/// A complete state snapshot (shutdown, handoff, or clearing an empty
	/// state).
	Full(State),
	/// A delta updating only changed panes and pruning removed ones.
	Delta(StateDelta),
}

/// An update handed to [`Store::save`], with any cold snapshot files that must
/// only be unlinked once the manifest save commits.
#[derive(Debug)]
pub(super) struct StateUpdate {
	/// Complete state snapshot or incremental delta.
	pub(super) kind:             StateUpdateKind,
	/// Cold snapshot paths retired once the manifest save succeeds.
	pub(super) retire_snapshots: Vec<PathBuf>,
}

impl StateUpdate {
	/// A complete state snapshot update.
	pub(super) const fn full(state: State, retire_snapshots: Vec<PathBuf>) -> Self {
		Self { kind: StateUpdateKind::Full(state), retire_snapshots }
	}

	/// An incremental delta update.
	pub(super) const fn delta(delta: StateDelta, retire_snapshots: Vec<PathBuf>) -> Self {
		Self { kind: StateUpdateKind::Delta(delta), retire_snapshots }
	}
}

/// Top-level metadata and live pane ordering for an assembled [`State`].
struct StateMeta {
	next_block: u64,
	layouts:    BTreeMap<String, String>,
	theme:      Theme,
	surfaces:   Option<SurfaceEnv>,
	showing:    HashMap<Actor, Showing>,
	live_ids:   Vec<u64>,
}

/// A dirty pane's bulk screen and scrollback payloads pending a shard write.
pub(super) struct PaneBulk {
	pub(super) pane:    u64,
	pub(super) cols:    u16,
	pub(super) screen:  Bytes,
	pub(super) history: Bytes,
}

/// Metadata-only entry held by [`Assembler`] for a live pane so idle screens
/// and scrollbacks do not stay pinned in memory while preserving [`STATE_CAP`]
/// accounting.
struct PaneEntry {
	/// Pane metadata with empty `screen` and `history`.
	meta:        PaneState,
	/// Byte length of the pane's screen as last seen.
	screen_len:  usize,
	/// Byte length of the pane's scrollback as last seen (post-trim).
	history_len: usize,
}

/// Maintains the writer thread's live pane metadata and pending dirty pane
/// payloads across incremental [`StateUpdate`]s so coalesced deltas never drop
/// dirty updates and never re-touch idle panes.
#[derive(Default)]
struct Assembler {
	panes: HashMap<u64, PaneEntry>,
	dirty: HashMap<u64, PaneBulk>,
}

impl Assembler {
	/// Creates an assembler pre-populated with `seed` pane snapshots.
	fn with_seed(seed: Vec<PaneState>) -> Self {
		let mut this = Self::default();
		for pane in seed {
			this.insert(pane);
		}
		this
	}

	/// Splits `pane` into metadata (kept in [`Self::panes`]) and bulk bytes
	/// (queued in [`Self::dirty`] until the next successful flush).
	fn insert(&mut self, mut pane: PaneState) {
		let id = pane.pane;
		let cols = pane.cols;
		let screen = std::mem::take(&mut pane.screen);
		let history = std::mem::take(&mut pane.history);
		let entry =
			PaneEntry { screen_len: screen.len(), history_len: history.len(), meta: pane };
		self.panes.insert(id, entry);
		self
			.dirty
			.insert(id, PaneBulk { pane: id, cols, screen, history });
	}

	/// Applies `update` in arrival order and returns the latest metadata.
	fn apply(&mut self, update: StateUpdateKind) -> StateMeta {
		match update {
			StateUpdateKind::Full(state) => {
				self.panes.clear();
				self.dirty.clear();
				let mut live_ids = Vec::with_capacity(state.panes.len());
				for pane in state.panes {
					live_ids.push(pane.pane);
					self.insert(pane);
				}
				StateMeta {
					next_block: state.next_block,
					layouts: state.layouts,
					theme: state.theme,
					surfaces: state.surfaces,
					showing: state.showing,
					live_ids,
				}
			},
			StateUpdateKind::Delta(delta) => {
				for pane in delta.dirty_panes {
					self.insert(pane);
				}
				if delta.live_ids.is_empty() {
					self.panes.clear();
					self.dirty.clear();
				} else {
					let live: HashSet<u64> = delta.live_ids.iter().copied().collect();
					self.panes.retain(|id, _| live.contains(id));
					self.dirty.retain(|id, _| live.contains(id));
				}
				StateMeta {
					next_block: delta.next_block,
					layouts:    delta.layouts,
					theme:      delta.theme,
					surfaces:   delta.surfaces,
					showing:    delta.showing,
					live_ids:   delta.live_ids,
				}
			},
		}
	}

	/// Builds the metadata-only manifest [`State`] in `meta.live_ids` order.
	fn manifest(&self, meta: &StateMeta) -> State {
		let panes = meta
			.live_ids
			.iter()
			.filter_map(|id| self.panes.get(id).map(|entry| entry.meta.clone()))
			.collect();
		State {
			next_block: meta.next_block,
			layouts: meta.layouts.clone(),
			theme: meta.theme,
			surfaces: meta.surfaces,
			panes,
			showing: meta.showing.clone(),
		}
	}

	/// Estimated full encoded size of `manifest` plus every live pane's bulk
	/// bytes (matches [`State::size`]).
	fn total_size(&self, manifest: &State) -> usize {
		let bulk: usize = manifest
			.panes
			.iter()
			.filter_map(|pane| self.panes.get(&pane.pane))
			.map(|entry| entry.screen_len + entry.history_len)
			.sum();
		manifest.size() + bulk
	}

	/// Caps scrollbacks: each dirty pane at `pane_cap` bytes, then, while the
	/// whole state exceeds `total_cap`, trims the biggest scrollback (loading an
	/// idle pane via `load_pane` only when needed).
	fn fit(
		&mut self,
		manifest: &State,
		pane_cap: usize,
		total_cap: usize,
		mut load_pane: impl FnMut(u64) -> Option<(Bytes, Bytes)>,
	) {
		for (&id, bulk) in &mut self.dirty {
			trim(&mut bulk.history, bulk.cols, pane_cap);
			if let Some(entry) = self.panes.get_mut(&id) {
				entry.history_len = bulk.history.len();
			}
		}
		loop {
			let excess = self.total_size(manifest).saturating_sub(total_cap);
			if excess == 0 {
				return;
			}
			let Some((id, cols, len)) = manifest
				.panes
				.iter()
				.filter_map(|pane| {
					let entry = self.panes.get(&pane.pane)?;
					(entry.history_len > 0).then_some((pane.pane, entry.meta.cols, entry.history_len))
				})
				.max_by_key(|&(_, _, len)| len)
			else {
				return;
			};
			if !self.dirty.contains_key(&id) {
				match load_pane(id) {
					Some((screen, history)) if !history.is_empty() => {
						if let Some(entry) = self.panes.get_mut(&id) {
							entry.screen_len = screen.len();
							entry.history_len = history.len();
						}
						self
							.dirty
							.insert(id, PaneBulk { pane: id, cols, screen, history });
					},
					_ => {
						if let Some(entry) = self.panes.get_mut(&id) {
							entry.history_len = 0;
						}
						continue;
					},
				}
			}
			let Some(bulk) = self.dirty.get_mut(&id) else {
				return;
			};
			let before = bulk.history.len();
			let target = len.saturating_sub(excess).max(len / 2);
			trim(&mut bulk.history, bulk.cols, target);
			let after = bulk.history.len();
			if let Some(entry) = self.panes.get_mut(&id) {
				entry.history_len = after;
			}
			if after >= before {
				return;
			}
		}
	}
}

/// The state file and the thread writing it.
pub(super) struct Store {
	/// The file (`None`: nowhere to keep it).
	path:   Option<PathBuf>,
	/// One snapshot may wait behind the one being written. Further changes
	/// stay dirty in the daemon until the writer takes the queued snapshot.
	tx:     Option<Sender<(Instant, StateUpdate)>>,
	/// The thread.
	thread: Option<JoinHandle<()>>,
	/// Initial pane snapshots loaded on restore or handoff, moved into the
	/// writer thread when it starts so an early layout-only delta keeps them.
	seed:   Vec<PaneState>,
}

impl Store {
	/// A store keeping its state in `path`.
	pub(super) const fn new(path: Option<PathBuf>) -> Self {
		Self { path, tx: None, thread: None, seed: Vec::new() }
	}

	/// Seeds the writer thread's pane cache with restored or handed-over panes
	/// before the first save so a layout-only delta never drops untouched panes.
	pub(super) fn seed(&mut self, panes: Vec<PaneState>) {
		if self.tx.is_none() {
			self.seed = panes;
		}
	}

	/// Where this daemon says its user stopped its sessions
	/// ([`held_marker`]); `None` without a state file.
	pub(super) fn marker(&self) -> Option<PathBuf> {
		self.path.as_deref().map(marker_beside)
	}

	/// Where the file hub keeps its hot-exit journals (`crate::files`):
	/// `buffers/` beside `daemon.state` in the state directory, else
	/// `<name>.buffers` beside the state file. Like it they outlive every
	/// exit: a quit keeps unsaved work.
	pub(super) fn journals(&self) -> Option<PathBuf> {
		let path = self.path.as_ref()?;
		Some(if path.file_name().is_some_and(|name| name == FILE) {
			path.with_file_name("buffers")
		} else {
			path.with_extension("buffers")
		})
	}

	/// Where sleeping panes' cold snapshots live
	/// (`server::hibernate::ColdSnapshot`): `hibernated/` beside
	/// `daemon.state` in the state directory, else `<name>.hibernated`
	/// beside the state file, so a test's daemon keeps its own.
	pub(super) fn hibernate_dir(&self) -> Option<PathBuf> {
		let path = self.path.as_ref()?;
		Some(if path.file_name().is_some_and(|name| name == FILE) {
			path.with_file_name("hibernated")
		} else {
			path.with_extension("hibernated")
		})
	}

	/// Where one-time OSC 7577 resume argument files live while restored
	/// shells start up: `resume/` beside `daemon.state`, else `<name>.resume`.
	pub(super) fn resume_dir(&self) -> Option<PathBuf> {
		let path = self.path.as_ref()?;
		Some(if path.file_name().is_some_and(|name| name == FILE) {
			path.with_file_name("resume")
		} else {
			path.with_extension("resume")
		})
	}

	/// Where a daemon upgrading in place leaves the image after it its
	/// handoff ([`wire::Handoff`](super::wire::Handoff)): [`handoff_beside`]
	/// its state file.
	#[cfg(unix)]
	pub(super) fn handoff(&self) -> Option<PathBuf> {
		self.path.as_deref().map(handoff_beside)
	}

	/// Where the daemon keeps the grants phones gave it to push to them
	/// (`super::push`), with their secrets: `<state file>.push`, a file of
	/// its own because the state file is rewritten whole, comes and goes
	/// with the panes and may be read by other tools ([`read_state`]).
	#[cfg(hosts)]
	pub(super) fn push_grants(&self) -> Option<PathBuf> {
		Some(self.path.as_ref()?.with_added_extension("push"))
	}

	/// The state a daemon before this one left: `Ok(Some(state))` when read,
	/// `Ok(None)` when absent, and `Err(error)` when unreadable or corrupt.
	pub(super) fn load(&self) -> io::Result<Option<State>> {
		let Some(path) = self.path.as_ref() else {
			return Ok(None);
		};
		let _span = tracing::debug_span!("daemon_state_load", path = %path.display()).entered();
		match read_state(path) {
			Ok(state) => {
				tracing::info!(count = state.panes.len(), "daemon state loaded");
				Ok(Some(state))
			},
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
			Err(error) => {
				tracing::warn!(path = %path.display(), error = %error, "cannot load daemon state");
				Err(error)
			},
		}
	}

	/// Whether the next autosave would have to wait for the writer.
	/// A full slot can outlive the writer. Let `save` report its exit.
	pub(super) fn pending(&self) -> bool {
		self
			.tx
			.as_ref()
			.is_some_and(|tx| tx.is_full() && !tx.is_disconnected())
	}

	/// Connects the single producer to its writer.
	pub(super) fn connect_writer(&mut self) -> Receiver<(Instant, StateUpdate)> {
		let (tx, rx) = flume::bounded(1);
		self.tx = Some(tx);
		rx
	}

	/// Autosaves check [`Self::pending`] before snapshotting. Only a final
	/// save (shutdown or handoff) may wait here: it must flush before closing.
	pub(super) fn save(&mut self, update: StateUpdate) {
		let Some(path) = &self.path else {
			return;
		};
		if self.tx.is_none() {
			let path = path.clone();
			let rx = self.connect_writer();
			let seed = std::mem::take(&mut self.seed);
			let thread =
				match stencil_thread::Builder::new("tern-daemon-state", stencil_thread::Qos::Utility)
					.spawn(move || write_all(&path, &rx, seed))
				{
					Ok(thread) => thread,
					Err(error) => {
						self.tx = None;
						tracing::error!(error = %error, "cannot start daemon state writer");
						return;
					},
				};
			self.thread = Some(thread);
		}
		if let Some(tx) = &self.tx
			&& tx.send((Instant::now(), update)).is_err()
		{
			tracing::error!("daemon state writer stopped");
		}
	}

	/// Waits for the last write. The writer the next save starts knows none
	/// of the panes saved before: each is saved whole again, or leaves the
	/// state file.
	pub(super) fn close(&mut self) {
		self.tx = None;
		if let Some(thread) = self.thread.take()
			&& thread.join().is_err()
		{
			tracing::error!("daemon state writer panicked");
		}
	}
}

/// The state the daemon left in its state file at `path`, whichever build
/// wrote it.
///
/// # Errors
/// When the file cannot be read, or holds no state
/// ([`io::ErrorKind::InvalidData`]).
pub fn read_state(path: &Path) -> io::Result<State> {
	file::read(path)
}

/// How long the state writer sits idle before shedding cached comparison
/// buffers and shrinking its compression scratch buffer.
const WRITER_IDLE_TRIM: Duration = Duration::from_secs(30);

/// The writing thread: merges incoming updates in order (coalescing any queued
/// updates without dropping dirty pane snapshots), then caps and saves only the
/// dirty pane shards and the manifest off the daemon event loop.
fn write_all(path: &Path, rx: &Receiver<(Instant, StateUpdate)>, seed: Vec<PaneState>) {
	let mut log = Log::new(path);
	let mut assembler = Assembler::with_seed(seed);
	let mut retire = Vec::new();
	let mut trimmed = true;
	loop {
		let received = if trimmed {
			rx.recv().map_err(|_| flume::RecvTimeoutError::Disconnected)
		} else {
			rx.recv_timeout(WRITER_IDLE_TRIM)
		};
		let (queued, update) = match received {
			Ok(pair) => {
				trimmed = false;
				pair
			},
			Err(flume::RecvTimeoutError::Timeout) => {
				log.trim_idle();
				trimmed = true;
				continue;
			},
			Err(flume::RecvTimeoutError::Disconnected) => break,
		};
		let started = Instant::now();
		let wait_ms = started.duration_since(queued).as_millis();
		retire.extend(update.retire_snapshots);
		let mut meta = assembler.apply(update.kind);
		if let Ok((_, newer)) = rx.try_recv() {
			retire.extend(newer.retire_snapshots);
			meta = assembler.apply(newer.kind);
		}
		let manifest = assembler.manifest(&meta);
		let _span = tracing::debug_span!(
			"daemon_state_save",
			wait_ms,
			count = manifest.panes.len(),
			dirty = assembler.dirty.len()
		)
		.entered();
		assembler.fit(&manifest, PANE_HISTORY_CAP, STATE_CAP, |id| log.read_pane(id));
		match log.save_delta(&manifest, &assembler.dirty) {
			Ok(bytes) => {
				assembler.dirty.clear();
				for snap in retire.drain(..) {
					match std::fs::remove_file(&snap) {
						Ok(()) => {},
						Err(error) if error.kind() == io::ErrorKind::NotFound => {},
						Err(error) => {
							tracing::warn!(
								path = %snap.display(),
								%error,
								"cannot remove retired cold pane snapshot"
							);
						},
					}
				}
				tracing::debug!(
					bytes,
					wait_ms,
					write_ms = started.elapsed().as_millis(),
					pending = rx.len(),
					"daemon state saved"
				);
			},
			Err(error) => {
				tracing::error!(path = %path.display(), error = %error, "cannot save daemon state");
			},
		}
	}
}

/// Replaces `path` with `bytes` atomically, readable by this user only (on
/// Windows through the ACL the file inherits from the user's profile).
///
/// # Errors
/// When the directory or the file cannot be written.
pub(super) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
	if let Some(dir) = path.parent().filter(|d| !d.is_empty()) {
		stencil_os::fs::private_dirs().recursive(true).create(dir)?;
	}
	let tmp = path.with_added_extension("tmp");
	// A dead writer's leftover may have other permissions.
	let _ = std::fs::remove_file(&tmp);
	let mut file = stencil_os::fs::private_files()
		.write(true)
		.create_new(true)
		.open(&tmp)?;
	file.write_all(bytes)?;
	file.sync_data()?;
	std::fs::rename(&tmp, path)
}

/// Keeps the newest lines of the scrollback snapshot `history` (at width
/// `cols`) that fit in `cap` bytes; none when not one line does or the
/// snapshot does not read.
fn trim(history: &mut Bytes, cols: u16, cap: usize) {
	if history.len() <= cap {
		return;
	}
	let mut lines = kept(history, cols, usize::MAX).map_or_default(|s| s.history_len());
	let mut size = history.len();
	loop {
		// Lines in proportion to the bytes allowed, a tenth under, so a pass
		// or two settles it.
		lines = lines.saturating_mul(cap) / size * 9 / 10;
		if lines == 0 {
			break;
		}
		let Some(screen) = kept(history, cols, lines) else {
			break;
		};
		let bytes = screen.save_history();
		if bytes.len() <= cap {
			*history = Bytes::from(bytes);
			return;
		}
		size = bytes.len();
	}
	*history = Bytes::new();
}

/// A one-row screen holding the newest `lines` lines of the scrollback
/// snapshot `history`.
fn kept(history: &[u8], cols: u16, lines: usize) -> Option<Screen> {
	let config = Config { scrollback_lines: lines, ..Config::default() };
	let mut screen = Screen::with_config(cols, 1, config);
	screen.restore_history(history).ok()?;
	Some(screen)
}

/// What a restored pane's fresh screen takes from its saved one.
pub(super) struct Seed {
	/// The inline surfaces, closed ([`Screen::history_surfaces`]), for
	/// [`Screen::seed_surfaces`] before the history.
	pub surfaces: (u32, Vec<u8>),
	/// The scrollback with the screen below it, for
	/// [`Screen::restore_history`].
	pub history:  Vec<u8>,
	/// The title its program last set (the pane's caption until the new
	/// shell sets one).
	pub title:    String,
	/// Its shell was running a command (`OSC 133;C` without its end), not
	/// waiting at a prompt: an omp it reported was still that command.
	pub running:  bool,
}

/// Pane `saved`'s scrollback with its screen below it, as one scrollback
/// snapshot for a fresh screen to take ([`Screen::restore_history`]): the
/// main grid, down to its last line with text or a surface's anchor (the
/// row an omp transcript hangs on has no text of its own), above the prompt
/// its shell sat at if it did ([`prompt_start`]), scrolled up under the
/// saved scrollback; with its inline surfaces, closed. `None` when the
/// screen does not read.
pub(super) fn seed(saved: &PaneState, config: Config) -> Option<Seed> {
	let mut screen = Screen::restore(&saved.screen, config).ok()?;
	if !saved.history.is_empty() {
		let _ = screen.restore_history(&saved.history);
	}
	let running = screen.command_running();
	let prompt = prompt_start(&screen);
	// Back on the main grid with the margins reset, each line feed on the
	// last row scrolls the top line into the scrollback.
	screen.feed(b"\x1b[?1049l\x1b[r");
	let rows = screen.rows();
	let anchored: Vec<u16> = screen
		.anchors()
		.into_iter()
		.filter_map(|(row, _)| u16::try_from(row).ok())
		.collect();
	let used = (0..prompt.unwrap_or(rows))
		.rev()
		.find(|&row| anchored.contains(&row) || !screen.runs(row).is_empty())
		.map_or_default(|row| usize::from(row) + 1);
	screen.feed(format!("\x1b[{rows};1H").as_bytes());
	screen.feed(&b"\n".repeat(used));
	Some(Seed {
		surfaces: screen.history_surfaces(),
		history: screen.save_history(),
		title: screen.title().to_owned(),
		running,
	})
}

/// Whether `screen`'s shell waits at its prompt ([`prompt_start`]).
pub(super) fn at_prompt(screen: &Screen) -> bool {
	prompt_start(screen).is_some()
}

/// The row the prompt starts on (its `OSC 133;A` mark: a native prompt's
/// bar sits on it) when `screen`'s shell waits at it on the main grid: the
/// nearest mark at or above the cursor (a prompt's later lines have none,
/// or a continuation mark) is that start, not a command's output (`OSC
/// 133;C`). `None` without one in the grid, and while a command runs: its
/// output may have covered the row its `OSC 133;C` marked (an inline
/// surface's anchor), leaving its prompt's mark the nearest.
fn prompt_start(screen: &Screen) -> Option<u16> {
	if screen.alt_screen() || screen.command_running() {
		return None;
	}
	let (cursor, _) = screen.cursor_cell()?;
	(0..=cursor)
		.rev()
		.find_map(|row| match screen.prompt_mark(row) {
			Prompt::Start => Some(Some(row)),
			Prompt::Output => Some(None),
			Prompt::None | Prompt::Secondary => None,
		})
		.flatten()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::daemon::identity::Identity;
	fn words(words: &[&str]) -> Vec<String> {
		words.iter().map(|&w| w.to_owned()).collect()
	}

	#[test]
	fn the_held_marker_sits_beside_the_state_file_and_is_written_and_removed() {
		let dir = tempfile::tempdir().expect("temp dir");
		let own = Store::new(Some(dir.path().join(FILE)));
		assert_eq!(own.marker(), Some(dir.path().join("held")));
		let beside = Store::new(Some(dir.path().join("x.sock.state")));
		assert_eq!(beside.marker(), Some(dir.path().join("x.sock.held")), "one per socket");
		assert_eq!(Store::new(None).marker(), None);

		let marker = dir.path().join("held");
		assert!(!is_held(&marker));
		release(&marker);
		hold(&marker).expect("writes");
		assert!(is_held(&marker));
		let written = std::fs::read_to_string(&marker).expect("reads");
		assert!(written.parse::<u64>().is_ok_and(|secs| secs > 0), "Unix time: {written}");
		release(&marker);
		assert!(!is_held(&marker));
	}

	/// A socket that is not the user's own keeps its marker beside it, so
	/// the test holds nobody's sessions.
	#[test]
	#[cfg(all(unix, desktop))]
	fn no_daemon_starts_for_another_machine_while_its_sessions_are_held() {
		use crate::daemon::held_refusal;

		let dir = tempfile::tempdir().expect("temp dir");
		let socket = dir.path().join("daemon.sock");
		assert_eq!(held_refusal(&socket, "desk"), None, "one may start");
		let marker = held_marker(&socket).expect("a marker");
		assert!(marker.starts_with(dir.path()), "{}", marker.display());
		hold(&marker).expect("writes");
		assert!(held_refusal(&socket, "desk").is_some_and(|why| why.contains("desk")));
		release(&marker);
		assert_eq!(held_refusal(&socket, "desk"), None);
	}

	#[test]
	fn powershell_command_lines_call_a_quoted_program() {
		let line = |w: &[&str]| Flavor::PowerShell.command_line(&words(w));
		assert_eq!(
			line(&[r"C:\Program Files\x\y.exe", "arg"]).as_deref(),
			Some(r"& 'C:\Program Files\x\y.exe' arg")
		);
		assert_eq!(
			line(&[r"C:\bin\y.exe", "it's", "a,b", r"D:\p"]).as_deref(),
			Some(r"C:\bin\y.exe 'it''s' 'a,b' D:\p")
		);
		assert_eq!(line(&["make -j8 | tee log"]).as_deref(), Some("make -j8 | tee log"));
		assert_eq!(line(&[]), None);
	}

	#[test]
	fn posix_command_lines_quote_as_shlex() {
		assert_eq!(
			Flavor::Posix
				.command_line(&words(&["/a b/x", "it's", ""]))
				.as_deref(),
			Some(r"'/a b/x' 'it'\''s' ''")
		);
	}

	/// Pane `id` with `lines` numbered lines of scrollback at 80 columns.
	pub(super) fn pane(id: u64, lines: usize) -> PaneState {
		let config = Config { scrollback_lines: lines + 10, ..Config::default() };
		let mut screen = Screen::with_config(80, 5, config);
		for n in 0..lines {
			// Varied text, so the pages do not deflate to nothing.
			let noise = n.wrapping_mul(2_654_435_761) % 1_000_003;
			screen.feed(format!("pane {id} line {n} {noise:x}\r\n").as_bytes());
		}
		saved(id, &screen)
	}

	/// Pane `id` as the daemon saves it with `screen`.
	pub(super) fn saved(id: u64, screen: &Screen) -> PaneState {
		PaneState {
			pane:               id,
			program:            String::from("/bin/sh"),
			args:               Vec::new(),
			omp_session_file:   None,
			acp_session:        None,
			command:            None,
			cut_off:            false,
			resume:             Vec::new(),
			saved_at_ms:        None,
			cwd:                String::from("/"),
			width:              0,
			height:             0,
			identity:           Identity::local(),
			cols:               screen.cols(),
			rows:               screen.rows(),
			exited:             None,
			keep_open:          false,
			prompt:             None,
			screen:             Bytes::from(screen.save()),
			history:            Bytes::from(screen.save_history()),
			plugin:             None,
			limits:             None,
			hibernated:         false,
			keep_awake:         false,
			hibernate_snapshot: None,
			hibernate_draft:    None,
		}
	}

	/// The non-blank lines of the scrollback snapshot `history` at `cols`.
	fn text(history: &[u8], cols: u16) -> Vec<String> {
		let screen = kept(history, cols, usize::MAX).expect("a scrollback snapshot");
		screen
			.scrollback_text()
			.lines()
			.filter(|l| !l.trim().is_empty())
			.map(|l| l.trim_end().to_owned())
			.collect()
	}

	/// The non-blank lines of pane `p`'s scrollback.
	fn lines(p: &PaneState) -> Vec<String> {
		text(&p.history, p.cols)
	}

	/// An omp's session file `file` as a handle.
	fn omp(file: &str) -> Handle {
		Handle::Omp(file.to_owned())
	}

	#[test]
	fn a_restored_shell_leaves_out_the_prompt_it_sat_at() {
		let mut screen = Screen::with_config(40, 8, Config::default());
		screen.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07");
		// A two-line prompt, half an `echo x` typed on it.
		screen.feed("\x1b]133;A\x07~/src\r\n❯ \x1b]133;B\x07ech".as_bytes());
		let seeded = |screen: &Screen| {
			let seed = seed(&saved(1, screen), Config::default()).expect("seeds");
			text(&seed.history, 40)
		};
		assert_eq!(seeded(&screen), ["$ echo hi", "hi"]);
		// While a command runs, the screen stays whole.
		screen.feed(b"o x\r\n\x1b]133;C\x07x\r\n");
		assert_eq!(seeded(&screen), ["$ echo hi", "hi", "~/src", "❯ echo x", "x"]);
	}

	#[test]
	fn a_running_omp_keeps_its_command_line_and_its_transcript() {
		let config = || Config { surfaces: true, ..Config::default() };
		let mut screen = Screen::with_config(40, 8, config());
		screen.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07a\r\n\x1b]133;D;0\x07");
		// omp's transcript is an inline surface on the row its `133;C` marked.
		screen.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07omp\r\n\x1b]133;C\x07");
		screen.feed(b"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"inline\"}\x1b\\");
		screen.feed(
			b"\x1b_tsp;f;{\"sf\":\"s1\",\"s\":1,\"ops\":[[\"add\",\"t\",\"s1\",null,{\"id\":\"t\",\"k\":\"text\",\"p\":{\"text\":\"hi\"}}]]}\x1b\\",
		);
		assert_eq!(screen.anchors().len(), 1, "omp's surface is anchored");
		let seed = seed(&saved(1, &screen), config()).expect("seeds");
		assert_eq!(text(&seed.history, 40), ["$ ls", "a", "$ omp"]);
		// The restored pane shows the transcript, closed, in its scrollback,
		// past the new shell's prompt, and so does a window it reaches
		// through a snapshot.
		let mut restored = Screen::with_config(40, 8, config());
		restored.seed_surfaces(seed.surfaces.0, &seed.surfaces.1);
		restored.restore_history(&seed.history).expect("restores");
		restored.feed(b"\x1b]133;A\x07$ \x1b]133;B\x07");
		let mut window = Screen::restore(&restored.save(), config()).expect("restores");
		window
			.restore_history(&restored.save_history())
			.expect("restores");
		window.feed(b"\r\n\x1b]133;A\x07$ \x1b]133;B\x07");
		for screen in [&restored, &window] {
			let anchors = screen.anchors();
			assert_eq!(anchors.len(), 1, "{anchors:?}");
			assert!(anchors[0].0 < 0, "in the scrollback: {anchors:?}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn a_relaunch_resumes_an_existing_session_file_passed_as_one_argument() {
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("it's a \"session\" $HOME `x`.jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let agent = own(&["-l", "-c", "printf '%s\\n'"]);
		let fork = |args: &[String], file: Option<&str>| {
			relaunch("/bin/sh", args, "/", file.map(omp).as_ref(), Reopen::Fork, |_| None)
		};
		let relaunch = |args: &[String], file: Option<&str>| {
			relaunch("/bin/sh", args, "/", file.map(omp).as_ref(), Reopen::Resume, |_| None)
		};
		let args = relaunch(&agent, Some(file)).expect("relaunches");
		let run = |args: &[String]| {
			let out = std::process::Command::new("/bin/sh")
				.args(&args[1..])
				.output()
				.expect("runs");
			String::from_utf8(out.stdout).expect("UTF-8")
		};
		assert_eq!(run(&args), format!("--resume\n{file}\n"));
		// Relaunched again, it resumes the file omp reported since, else its own.
		let other = dir.path().join("next.jsonl");
		std::fs::write(&other, b"{}\n").expect("writes");
		let other = other.to_str().expect("UTF-8");
		assert_eq!(relaunch(&args, Some(other)), relaunch(&agent, Some(other)));
		assert_eq!(relaunch(&args, None), Some(args.clone()));
		// A fork hands the file to `--fork`. Restored, the fork resumes the
		// file its omp reported, else forks its own again.
		let forked = fork(&agent, Some(file)).expect("forks");
		assert_eq!(run(&forked), format!("--fork\n{file}\n"));
		assert_eq!(relaunch(&forked, Some(other)), relaunch(&agent, Some(other)));
		assert_eq!(relaunch(&forked, None), Some(forked.clone()));
		assert_eq!(fork(&args, Some(other)), fork(&agent, Some(other)));
		// A fork's handoff token reaches its command as one argument; a
		// restore drops it, the handoff taken.
		let mut handed = forked.clone();
		hand_over(&mut handed[2], "000123-45-6");
		assert_eq!(run(&handed), format!("--fork\n{file}\n--handoff\n000123-45-6\n"));
		assert_eq!(relaunch(&handed, None), relaunch(&forked, None));
		assert_eq!(relaunch(&handed, Some(other)), relaunch(&agent, Some(other)));
		// Else the pane restores as a login shell.
		let missing = dir.path().join("gone.jsonl");
		for file in [
			missing.to_str().expect("UTF-8"),
			"relative/session.jsonl",
			"/tmp/session.json",
			"/tmp/a\nb.jsonl",
		] {
			assert_eq!(relaunch(&agent, Some(file)), None, "{file:?}");
		}
		assert_eq!(relaunch(&agent, None), None);
		assert_eq!(relaunch(&own(&["-l"]), Some(other)), None, "a shell runs no command");
		assert_eq!(relaunch(&own(&["-l", "-c", "omp", "x"]), Some(other)), None);
	}

	#[test]
	fn handoff_tokens_need_no_quoting_and_name_one_file() {
		for token in ["000123-45-6", "a", "z".repeat(64).as_str()] {
			assert_eq!(handoff_token(token), Some(token), "{token:?}");
		}
		for bad in ["", "-1", "A1", "a/b", "../x", "a'b", "a b", "z".repeat(65).as_str()] {
			assert_eq!(handoff_token(bad), None, "{bad:?}");
		}
		// Only a whole token ends a relaunched command's handoff.
		let handed = "tern acp --fork \"$1\" --handoff '1-2-3'";
		assert_eq!(without_handoff(handed), "tern acp --fork \"$1\"");
		let kept = "tern acp --fork \"$1\" --handoff 'A b'";
		assert_eq!(without_handoff(kept), kept);
	}

	#[cfg(unix)]
	#[test]
	fn a_fish_relaunch_passes_the_file_in_argv_and_other_shells_restore_a_login_shell() {
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("it's a \"session\" $HOME (x).jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let agent = own(&["-l", "-c", "printf '%s\\n'"]);
		let resume = |shell, args: &[String], file: Option<&str>| {
			relaunch(shell, args, "/", file.map(omp).as_ref(), Reopen::Resume, |_| None)
		};
		let args = resume("/usr/bin/fish", &agent, Some(file)).expect("relaunches");
		assert_eq!(args, own(&["-l", "-c", "printf '%s\\n' --resume \"$argv[2]\"", "tern", file]));
		assert_eq!(resume("fish", &args, None), Some(args.clone()));
		let forked =
			relaunch("fish", &agent, "/", Some(&omp(file)), Reopen::Fork, |_| None).expect("forks");
		assert_eq!(forked[2], "printf '%s\\n' --fork \"$argv[2]\"");
		assert_eq!(resume("fish", &forked, Some(file)), Some(args.clone()));
		// Where fish is installed, it prints the file whole.
		if let Ok(out) = std::process::Command::new("fish").args(&args[1..]).output() {
			assert_eq!(String::from_utf8(out.stdout).expect("UTF-8"), format!("--resume\n{file}\n"));
		}
		for shell in ["xonsh", "elvish"] {
			assert_eq!(resume(shell, &agent, Some(file)), None, "{shell}");
		}
		assert!(resume("/bin/bash", &agent, Some(file)).is_some());
	}

	#[test]
	fn a_powershell_relaunch_resumes_an_existing_session_file_as_one_quoted_literal() {
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("it's ‘a’ $HOME `x` --resume 'y'.jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let fork = |args: &[String], file: Option<&str>| {
			relaunch_in(Flavor::PowerShell, args, "/", file.map(omp).as_ref(), Reopen::Fork, |_| None)
		};
		let relaunch = |args: &[String], file: Option<&str>| {
			relaunch_in(Flavor::PowerShell, args, "/", file.map(omp).as_ref(), Reopen::Resume, |_| {
				None
			})
		};
		let agent = own(&["-NoLogo", "-c", "omp"]);
		let args = relaunch(&agent, Some(file)).expect("relaunches");
		let quoted = file
			.replace('\'', "''")
			.replace('‘', "‘‘")
			.replace('’', "’’");
		assert_eq!(args, own(&["-NoLogo", "-c", &format!("omp --resume '{quoted}'")]));
		// Relaunched again, it resumes the file omp reported since, else its own.
		let other = dir.path().join("next.jsonl");
		std::fs::write(&other, b"{}\n").expect("writes");
		let other = other.to_str().expect("UTF-8");
		assert_eq!(relaunch(&args, Some(other)), relaunch(&agent, Some(other)));
		assert_eq!(relaunch(&args, None), Some(args.clone()));
		// A fork forks its file; restored without a file reported since, it
		// forks it again.
		let forked = fork(&agent, Some(file)).expect("forks");
		assert_eq!(forked, own(&["-NoLogo", "-c", &format!("omp --fork '{quoted}'")]));
		assert_eq!(relaunch(&forked, None), Some(forked.clone()));
		assert_eq!(relaunch(&forked, Some(other)), relaunch(&agent, Some(other)));
		let mut handed = forked.clone();
		hand_over(&mut handed[2], "7-8-9");
		assert_eq!(handed[2], format!("omp --fork '{quoted}' --handoff '7-8-9'"));
		assert_eq!(relaunch(&handed, None), Some(forked));
		// A `--resume` of the command's own, or one not ending in a whole
		// quoted literal, stays part of the command.
		for command in ["omp --resume 'a.jsonl' --model x", "omp --resume 'a'b.jsonl'"] {
			let expected = own(&["-NoLogo", "-c", &format!("{command} --resume '{other}'")]);
			let args = own(&["-NoLogo", "-c", command]);
			assert_eq!(relaunch(&args, Some(other)), Some(expected), "{command:?}");
		}
		// Else the pane restores as a login shell.
		let missing = dir.path().join("gone.jsonl");
		let missing = missing.to_str().expect("UTF-8");
		assert_eq!(relaunch(&agent, Some(missing)), None);
		let gone = own(&["-NoLogo", "-c", &format!("omp --resume '{missing}'")]);
		assert_eq!(relaunch(&gone, None), None);
		assert_eq!(relaunch(&agent, None), None);
		assert_eq!(relaunch(&own(&["-NoLogo"]), Some(other)), None, "a shell runs no command");
		assert_eq!(relaunch(&own(&["-NoLogo", "-c", " "]), Some(other)), None);
		assert_eq!(relaunch(&own(&["-NoLogo", "-c", "omp", "x"]), Some(other)), None);
	}

	#[cfg(unix)]
	#[test]
	fn a_nu_relaunch_passes_the_session_as_one_quoted_literal() {
		let nu = r"C:\Program Files\nu\bin\nu.exe";
		// What nu prints running `line`, where it is installed.
		let printed = |line: &str| {
			let out = std::process::Command::new("nu")
				.args(["-n", "-c", line])
				.output()
				.ok()?;
			Some(String::from_utf8(out.stdout).expect("UTF-8"))
		};
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let dir = tempfile::tempdir().expect("tmp");
		let other = dir.path().join("next.jsonl");
		std::fs::write(&other, b"{}\n").expect("writes");
		let other = other.to_str().expect("UTF-8");
		let agent = own(&["-l", "-c", "^printf '%s\\n'"]);
		let reopen = |args: &[String], file: Option<&str>, how| {
			relaunch(nu, args, "/", file.map(omp).as_ref(), how, |_| None)
		};
		// Single-quoted, and double-quoted once the file holds a `'`.
		for name in ["a $HOME (x) \\n.jsonl", "it's a \"session\" \\n `x`.jsonl"] {
			let file = dir.path().join(name);
			std::fs::write(&file, b"{}\n").expect("writes");
			let file = file.to_str().expect("UTF-8");
			let resumed = reopen(&agent, Some(file), Reopen::Resume).expect("relaunches");
			let forked = reopen(&agent, Some(file), Reopen::Fork).expect("forks");
			let mut handed = forked.clone();
			hand_over(&mut handed[2], "7-8-9");
			// Restored with no session reported since, each opens its file
			// again the way it did, the handoff taken; with one since, that.
			for (args, again) in [(&resumed, &resumed), (&forked, &forked), (&handed, &forked)] {
				assert_eq!(reopen(args, None, Reopen::Resume).as_ref(), Some(again), "{args:?}");
				assert_eq!(
					reopen(args, Some(other), Reopen::Resume),
					reopen(&agent, Some(other), Reopen::Resume)
				);
			}
			let typed = typed_reopen(nu, &own(&["-l"]), "/", Some(&omp(file)), Reopen::Fork, |_| None)
				.expect("typed");
			let stub = "def --wrapped omp [...rest] { ^printf '%s\\n' ...$rest }; ";
			for (line, expected) in [
				(resumed[2].clone(), format!("--resume\n{file}\n")),
				(forked[2].clone(), format!("--fork\n{file}\n")),
				(handed[2].clone(), format!("--fork\n{file}\n--handoff\n7-8-9\n")),
				(format!("{stub}{typed}"), format!("--fork\n{file}\n")),
			] {
				if let Some(out) = printed(&line) {
					assert_eq!(out, expected, "{line}");
				}
			}
		}
		// A command line calls a quoted program with `^`, and quotes the
		// words nu would read otherwise.
		let line = |w: &[&str]| Flavor::Nu.command_line(&words(w));
		assert_eq!(
			line(&[r"C:\Program Files\x\y.exe", "arg"]).as_deref(),
			Some(r"^'C:\Program Files\x\y.exe' arg")
		);
		let printf = line(&["printf", "%s|", "it's", "@a", "a,b", r"C:\p", ""]).expect("a line");
		assert_eq!(printf, r#"printf '%s|' "it's" '@a' a,b C:\p ''"#);
		if let Some(out) = printed(&printf) {
			assert_eq!(out, r"it's|@a|a,b|C:\p||");
		}
	}

	#[test]
	fn a_wsl_pane_reopens_its_omp_by_the_path_wsl_knows() {
		let wsl = r"C:\Windows\System32\wsl.exe";
		let agent = |command: &str| command_args(wsl, command);
		let reopen = |args: &[String], file: Option<&str>, how| {
			relaunch(wsl, args, r"C:\Users\me", file.map(omp).as_ref(), how, |_| None)
		};
		let typed = |args: &[String], cwd, handle: &Handle, how| {
			typed_reopen(wsl, args, cwd, Some(handle), how, |_| None)
		};
		let file = "/home/me/.omp/agent/sessions/-tmp/a.jsonl";
		// At a prompt, and forked.
		for (how, line) in [
			(Reopen::Resume, format!("omp --resume '{file}'")),
			(Reopen::Fork, format!("omp --fork '{file}'")),
		] {
			assert_eq!(typed(&[], r"C:\Users\me", &omp(file), how), Some(line));
		}
		// A pane whose command is omp, each word an argument of wsl.exe's.
		let omp_id = agent("omp --session-id x");
		let resumed = reopen(&omp_id, Some(file), Reopen::Resume).expect("relaunches");
		assert_eq!(resumed, agent(&format!("omp --session-id x --resume '{file}'")));
		let forked = reopen(&omp_id, Some(file), Reopen::Fork).expect("forks");
		assert_eq!(forked, agent(&format!("omp --session-id x --fork '{file}'")));
		// Restored again, it opens what its omp reported since, else its own.
		for spaced in ["/home/me/my dir/b.jsonl", "/home/it's/b.jsonl"] {
			let next = reopen(&resumed, Some(spaced), Reopen::Resume).expect("relaunches");
			assert_eq!(Some(&next), reopen(&omp_id, Some(spaced), Reopen::Resume).as_ref());
			assert_eq!(reopen(&next, None, Reopen::Resume), Some(next));
		}
		assert_eq!(reopen(&forked, None, Reopen::Resume), Some(forked));
		// wsl.exe's command line would change these; a prompt takes them.
		for changed in ["/home/a  b/c.jsonl", "/home/a\"b/c.jsonl"] {
			assert_eq!(reopen(&omp_id, Some(changed), Reopen::Resume), None, "{changed}");
			assert!(typed(&[], "/", &omp(changed), Reopen::Resume).is_some(), "{changed}");
		}
		// Without a session, its agent command runs again as it was.
		assert_eq!(rerun(wsl, &omp_id), Some(omp_id.clone()));
		assert_eq!(rerun(wsl, &agent("make -j8")), None);
		assert_eq!(rerun(wsl, &[]), None);
		// Nothing is typed into a pane with a command or options of its own,
		// nor for a chat WSL can't open: a Windows path, one whose file the
		// distribution its directory names lacks, or Tern's own ACP chat.
		let options = ["-d", "Debian"].map(str::to_owned);
		assert_eq!(typed(&omp_id, "/", &omp(file), Reopen::Resume), None);
		assert_eq!(typed(&options, "/", &omp(file), Reopen::Resume), None);
		let gone = r"\\wsl.localhost\no-such-distribution\home\me";
		let acp = Handle::Acp(String::from("claude:abc"));
		for (cwd, handle) in [("/", &omp(r"C:\s.jsonl")), (gone, &omp(file)), ("/", &acp)] {
			assert_eq!(typed(&[], cwd, handle, Reopen::Resume), None, "{handle:?} in {cwd}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn a_typed_reopen_reaches_omp_as_one_argument_in_each_shell() {
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("it's a \"session\" $HOME `x` \\n.jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let login = [String::from("-l")];
		// `omp` stands in as a function printing its arguments.
		let shells = [
			("/bin/sh", "omp() { printf '%s\\n' \"$@\"; }; "),
			("fish", "function omp; printf '%s\\n' $argv; end; "),
		];
		let typed = |shell, args: &[String], file: Option<&str>| {
			typed_reopen(shell, args, "/", file.map(omp).as_ref(), Reopen::Resume, |_| None)
		};
		for (shell, stub) in shells {
			for (reopen, flag) in [(Reopen::Resume, "--resume"), (Reopen::Fork, "--fork")] {
				let line =
					typed_reopen(shell, &login, "/", Some(&omp(file)), reopen, |_| None).expect("typed");
				// Where the shell is installed, omp gets the file whole.
				if let Ok(out) = std::process::Command::new(shell)
					.args(["-c", &format!("{stub}{line}")])
					.output()
				{
					let out = String::from_utf8(out.stdout).expect("UTF-8");
					assert_eq!(out, format!("{flag}\n{file}\n"), "{shell}: {line}");
				}
			}
		}
		let quoted = file.replace('\'', "''");
		assert_eq!(
			typed("pwsh", &[String::from("-NoLogo")], Some(file)),
			Some(format!("omp --resume '{quoted}'"))
		);
		// An agent pane relaunches its command instead; nothing is typed
		// without a session file to resume, or in a shell Tern can't quote
		// for.
		let agent = [String::from("-l"), String::from("-c"), String::from("omp")];
		assert_eq!(typed("/bin/sh", &agent, Some(file)), None);
		let missing = dir.path().join("gone.jsonl");
		assert_eq!(typed("/bin/sh", &login, missing.to_str()), None);
		assert_eq!(typed("/bin/sh", &login, None), None);
		assert_eq!(typed("/usr/bin/xonsh", &login, Some(file)), None);
	}

	#[test]
	fn osc7577_selection_enforces_user_hierarchy_grace_and_cwd() {
		let dir = tempfile::tempdir().expect("tmp");
		let mut p = saved(1, &Screen::new(80, 24));
		p.program = String::from("/bin/zsh");
		p.saved_at_ms = Some(10_000);
		let rec = |pid, argv: &[&str], user: &str| ResumeRecord {
			pid,
			argv: argv.iter().map(|s| (*s).to_owned()).collect(),
			cwd: None,
			process_cwd: None,
			first_process: false,
			ancestors: Vec::new(),
			user: user.to_owned(),
			started: Some(1),
			exited_at_ms: None,
		};

		// Mismatched user is discarded.
		p.resume = vec![rec(10, &["nvim"], "uid:999")];
		assert_eq!(select_resume(&p, "uid:501"), None);

		// Ancestor wins over descendant even when descendant reported later.
		let mut child = rec(20, &["child-tool"], "uid:501");
		child.ancestors = vec![10];
		p.resume = vec![rec(10, &["parent-tool"], "uid:501"), child];
		assert_eq!(select_resume(&p, "uid:501").map(|r| r.pid), Some(10));

		// Exit grace window: within 2s survives, past 2s is skipped.
		let mut recent = rec(30, &["nvim"], "uid:501");
		recent.exited_at_ms = Some(8_500);
		p.resume = vec![recent];
		assert_eq!(select_resume(&p, "uid:501").map(|r| r.pid), Some(30));

		p.resume[0].exited_at_ms = Some(7_999);
		assert_eq!(select_resume(&p, "uid:501"), None);

		// Missing explicit cwd blocks resumption rather than falling back.
		let mut missing_cwd = rec(40, &["lazygit"], "uid:501");
		let gone = dir.path().join("gone");
		missing_cwd.cwd = Some(gone.to_string_lossy().into_owned());
		p.resume = vec![missing_cwd];
		assert_eq!(plan_resume(&p, "uid:501", false), Some(ResumePlan::Blocked { dir: gone }));

		// Existing explicit cwd plans ShellFile for integrated login shells.
		p.resume[0].cwd = Some(dir.path().to_string_lossy().into_owned());
		assert_eq!(
			plan_resume(&p, "uid:501", false),
			Some(ResumePlan::ShellFile {
				argv: vec![String::from("lazygit")],
				cwd:  dir.path().to_string_lossy().into_owned(),
			})
		);

		// First-process record plans Direct execution.
		p.resume[0].first_process = true;
		assert_eq!(
			plan_resume(&p, "uid:501", false),
			Some(ResumePlan::Direct {
				program: String::from("lazygit"),
				args:    Vec::new(),
				cwd:     dir.path().to_string_lossy().into_owned(),
			})
		);

		// With a `reopen` hook, the pane's own chat reopens as a chat (the
		// hook runs), not from the record; without one, or for another
		// program's record, the record resumes.
		p.omp_session_file = Some(String::from("/tmp/s.jsonl"));
		p.resume = vec![rec(50, &["/usr/local/bin/omp", "--resume", "x"], "uid:501")];
		assert_eq!(plan_resume(&p, "uid:501", true), None);
		assert!(plan_resume(&p, "uid:501", false).is_some());
		p.resume = vec![rec(51, &["lazygit"], "uid:501")];
		assert!(plan_resume(&p, "uid:501", true).is_some());
		p.omp_session_file = None;
		p.acp_session = Some(String::from("claude:abc"));
		p.resume = vec![rec(52, &["tern", "acp", "claude"], "uid:501")];
		assert_eq!(plan_resume(&p, "uid:501", true), None);
		p.resume = vec![rec(53, &["tern", "acp", "--resume", "copilot:abc"], "uid:501")];
		assert_eq!(plan_resume(&p, "uid:501", true), None);
		// The flags of the chat's agent go with the hook's command, for the
		// session and in the folder the record names.
		let argv =
			["tern", "acp", "--sandbox", "--deny-tool", "shell(it's)", "--resume", "copilot:abc"];
		p.resume = vec![rec(54, &argv, "uid:501")];
		p.resume[0].cwd = Some(dir.path().to_string_lossy().into_owned());
		p.program = String::from("pwsh");
		assert_eq!(
			plan_resume(&p, "uid:501", true),
			Some(ResumePlan::Filtered {
				session: String::from("copilot:abc"),
				flags:   String::from(" '--sandbox' '--deny-tool' 'shell(it''s)'"),
				cwd:     dir.path().to_string_lossy().into_owned(),
			})
		);
	}

	#[cfg(unix)]
	#[test]
	fn shell_exec_passes_tricky_argv_verbatim_and_blocks_builtins() {
		let args = shell_exec_args(
			"/bin/sh",
			&words(&["-l", "-c", "omp"]),
			&words(&[
				"/bin/sh",
				"-c",
				"printf '%s|%s|%s\\n' \"$1\" \"$2\" \"$3\"",
				"x",
				"",
				"$(echo PWNED)",
				"a; echo PWNED",
			]),
		)
		.expect("builds args");
		let out = std::process::Command::new("/bin/sh")
			.args(&args[1..])
			.output()
			.expect("runs");
		assert!(out.status.success(), "{out:?}");
		assert_eq!(String::from_utf8_lossy(&out.stdout), "|$(echo PWNED)|a; echo PWNED\n");

		// Builtin `eval` must not execute as a shell builtin.
		let eval_args =
			shell_exec_args("/bin/sh", &words(&["-l", "-c", "omp"]), &words(&["eval", "echo PWNED"]))
				.expect("builds args");
		let out = std::process::Command::new("/bin/sh")
			.args(&eval_args[1..])
			.output()
			.expect("runs");
		assert!(!out.status.success());
		assert!(out.stdout.is_empty());
	}

	#[test]
	fn a_chat_resumes_in_this_tern_and_other_programs_as_recorded() {
		let program = |recorded: &str, exe: &str| {
			let argv = words(&[recorded, "acp", "--resume", "agy:abc"]);
			let resumed = own_argv(&argv, Some(exe));
			assert_eq!(resumed[1..], argv[1..], "the arguments stay");
			resumed[0].clone()
		};
		let own = "/opt/tern-1.0.6/tern";
		assert_eq!(program("/opt/tern-1.0.5/tern", own), own);
		assert_eq!(program("/opt/tern-1.0.5/Tern", own), own);
		let wrapped = "/nix/store/1-tern-1.0.6/bin/.tern-wrapped";
		assert_eq!(program("/nix/store/0-tern-1.0.5/bin/.tern-wrapped", wrapped), wrapped);
		for other in ["/opt/bin/other", "/opt/bin/tern.sh", "/opt/bin/tern-dev"] {
			assert_eq!(program(other, own), other);
		}
		let list = words(&["/opt/tern-1.0.5/tern", "list"]);
		assert_eq!(*own_argv(&list, Some(own)), list[..], "only chats");
	}

	#[test]
	fn a_chat_keeps_a_console_launcher_where_this_tern_has_none() {
		let dir = tempfile::tempdir().expect("tmp");
		let at = |name: &str| dir.path().join(name).to_str().expect("UTF-8").to_owned();
		let program = |recorded: &str, exe: &str| {
			own_argv(&words(&[&at(recorded), "acp", "--resume", "agy:abc"]), Some(exe))[0].clone()
		};
		let (gui, console) = ("/new/tern.exe", "/new/tern.com");
		// What was recorded is gone: this Tern is all there is.
		assert_eq!(program("tern.com", gui), gui);
		std::fs::write(at("tern.com"), b"").expect("writes");
		assert_eq!(program("tern.com", gui), at("tern.com"));
		assert_eq!(program("tern.exe", gui), at("tern.com"), "beside an earlier build's");
		assert_eq!(program("tern.com", console), console, "this Tern's own is preferred");
	}

	#[test]
	fn a_powershell_resume_passes_every_word_as_a_literal() {
		let command =
			powershell_exec(&words(&["agy", "it's", "\u{2018}q\u{2019}", "$(pwned)", "", "a b"]));
		assert_eq!(
			command.as_deref(),
			Some(
				"& (Get-Command -CommandType Application -TotalCount 1 -Name 'agy') 'it''s' \
				 '\u{2018}\u{2018}q\u{2019}\u{2019}' '$(pwned)' '' 'a b'"
			)
		);
	}

	#[test]
	fn a_reopen_filter_wraps_the_command_a_restore_runs() {
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("s.jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let sandbox = |opening: Opening<'_>| {
			assert_eq!(opening.handle.text(), file);
			(opening.command == "omp").then(|| String::from("sandbox -k omp"))
		};
		// A shell that ran omp gets the wrapper typed before the flag.
		let typed =
			typed_reopen("/bin/sh", &own(&["-l"]), "/", Some(&omp(file)), Reopen::Resume, sandbox);
		assert_eq!(typed, Some(format!("sandbox -k omp --resume '{file}'")));
		// An agent pane relaunches in it and keeps it: a restore with no
		// session reported since runs the wrapper again.
		let agent = own(&["-l", "-c", "omp"]);
		let relaunched = relaunch("/bin/sh", &agent, "/", Some(&omp(file)), Reopen::Resume, sandbox)
			.expect("relaunches");
		assert_eq!(relaunched, own(&["-l", "-c", "sandbox -k omp --resume \"$1\"", "tern", file]));
		assert_eq!(
			relaunch("/bin/sh", &relaunched, "/", None, Reopen::Resume, |_| None),
			Some(relaunched.clone())
		);
		// A wrapped ACP chat stays one, its filter asked again with `tern acp`.
		let acp = Handle::Acp(String::from("claude:abc"));
		let wrap = |opening: Opening<'_>| Some(format!("sandbox -k {}", opening.command));
		let wrapped = relaunch(
			"/bin/sh",
			&own(&["-l", "-c", "tern acp claude"]),
			"/",
			Some(&acp),
			Reopen::Resume,
			wrap,
		)
		.expect("relaunches");
		assert_eq!(wrapped[2], "sandbox -k tern acp --resume \"$1\"");
		assert_eq!(
			relaunch("/bin/sh", &wrapped, "/", None, Reopen::Resume, wrap),
			Some(wrapped.clone())
		);
	}

	#[test]
	fn an_acp_chat_relaunches_tern_acp_resuming_its_session_in_each_shell() {
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let handle = Handle::Acp(String::from("claude:abc"));
		let agent = own(&["-l", "-c", "tern acp claude"]);
		let resume = |shell, args: &[String], handle: Option<&Handle>| {
			relaunch_in(shell, args, "/", handle, Reopen::Resume, |_| None)
		};
		for (shell, expected) in [
			(Flavor::Posix, own(&["-l", "-c", "tern acp --resume \"$1\"", "tern", "claude:abc"])),
			(Flavor::Fish, own(&["-l", "-c", "tern acp --resume \"$argv[2]\"", "tern", "claude:abc"])),
			(Flavor::PowerShell, own(&["-l", "-c", "tern acp --resume 'claude:abc'"])),
			(Flavor::Nu, own(&["-l", "-c", "tern acp --resume 'claude:abc'"])),
		] {
			let args = resume(shell, &agent, Some(&handle)).expect("relaunches");
			assert_eq!(args, expected);
			// Relaunched again with no session reported since, it stays ACP.
			assert_eq!(resume(shell, &args, None), Some(args.clone()));
			// A session reported since replaces it.
			let next = Handle::Acp(String::from("codex:def"));
			assert_eq!(resume(shell, &args, Some(&next)), resume(shell, &agent, Some(&next)));
		}
		// An omp pane's relaunch runs its own command.
		let dir = tempfile::tempdir().expect("tmp");
		let file = dir.path().join("s.jsonl");
		std::fs::write(&file, b"{}\n").expect("writes");
		let file = file.to_str().expect("UTF-8");
		let args = own(&["-l", "-c", "omp"]);
		let omp = omp(file);
		let relaunched = resume(Flavor::Posix, &args, Some(&omp)).expect("relaunches");
		assert_eq!(relaunched, own(&["-l", "-c", "omp --resume \"$1\"", "tern", file]));
		assert_eq!(resume(Flavor::Posix, &relaunched, None), Some(relaunched.clone()));
		assert_eq!(
			typed_reopen("/bin/sh", &own(&["-l"]), "/", Some(&handle), Reopen::Resume, |_| None),
			Some(format!("{} --resume 'claude:abc'", acp_launcher(Flavor::Posix)))
		);
	}

	#[cfg(unix)]
	#[test]
	fn an_acp_chat_runs_this_executable_wherever_it_is() {
		use std::os::unix::fs::PermissionsExt as _;
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let dir = tempfile::tempdir().expect("tmp");
		// Stands in for tern, printing its arguments.
		let exe = dir.path().join("it's \"tern\" $HOME \\n");
		std::fs::write(&exe, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").expect("writes");
		std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		let exe = exe.to_str().expect("UTF-8");
		for (shell, flags, flavor) in [
			("/bin/sh", &["-c"][..], Flavor::Posix),
			("fish", &["-c"], Flavor::Fish),
			("nu", &["-n", "-c"], Flavor::Nu),
		] {
			let line = format!("{} --resume 'claude:abc'", launcher(flavor, Some(exe)));
			// Where the shell is installed, the executable runs whole.
			if let Ok(out) = std::process::Command::new(shell)
				.args(flags)
				.arg(&line)
				.output()
			{
				let out = String::from_utf8(out.stdout).expect("UTF-8");
				assert_eq!(out, "acp\n--resume\nclaude:abc\n", "{shell}: {line}");
			}
		}
		assert_eq!(launcher(Flavor::Posix, None), "tern acp");
		// Only the `tern acp` Tern writes moves to it, in shells it quotes for.
		let block = own(&["-l", "-c", "tern acp gemini"]);
		let ran = own_acp("/bin/zsh", &block).expect("runs this executable");
		assert_eq!(ran, own(&["-l", "-c", &format!("{} gemini", acp_launcher(Flavor::Posix))]));
		for command in ["tern acpx", "omp", "tern open", " tern acp"] {
			assert_eq!(own_acp("/bin/zsh", &own(&["-l", "-c", command])), None, "{command:?}");
		}
		assert_eq!(own_acp("/usr/bin/xonsh", &own(&["-c", "tern acp gemini"])), None);
	}

	#[cfg(unix)]
	#[cfg(desktop)]
	#[test]
	fn an_omp_block_hears_it_runs_inside_tern_in_each_shell() {
		use std::os::unix::fs::PermissionsExt as _;
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		let dir = tempfile::tempdir().expect("tmp");
		// Stands in for omp, printing its arguments.
		let omp = dir.path().join("omp");
		std::fs::write(&omp, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").expect("writes");
		std::fs::set_permissions(&omp, std::fs::Permissions::from_mode(0o755)).expect("chmod");
		let path = format!("{}:{}", dir.path().display(), stencil_login::env::DEFAULT_PATH);
		let want = format!("--append-system-prompt\n{}\n--model\nx\n", crate::omp::SYSTEM_NOTE);
		for (shell, flags) in
			[("/bin/sh", &["-c"][..]), ("fish", &["--no-config", "-c"]), ("nu", &["-n", "-c"])]
		{
			let args = own(&[flags, &["omp --model x"]].concat());
			let ran = omp_note(shell, &args).expect("an omp block");
			// Where the shell is installed, omp gets the note whole.
			if let Ok(out) = std::process::Command::new(shell)
				.args(&ran)
				.env("PATH", &path)
				.output()
			{
				assert_eq!(String::from_utf8(out.stdout).expect("UTF-8"), want, "{shell}: {ran:?}");
			}
		}
		// A relaunch's resume keeps its positional file.
		let relaunched = own(&["-l", "-c", "omp --resume \"$1\"", "tern", "/s.jsonl"]);
		let ran = omp_note("/bin/sh", &relaunched).expect("a relaunch");
		let out = std::process::Command::new("/bin/sh")
			.args(&ran[1..])
			.env("PATH", &path)
			.output()
			.expect("sh");
		let want =
			format!("--append-system-prompt\n{}\n--resume\n/s.jsonl\n", crate::omp::SYSTEM_NOTE);
		assert_eq!(String::from_utf8(out.stdout).expect("UTF-8"), want);
		assert_eq!(ran[3..], relaunched[3..]);
		for command in ["ompx", "FOO=1 omp", "tern acp omp", "claude"] {
			assert_eq!(omp_note("/bin/zsh", &own(&["-l", "-c", command])), None, "{command:?}");
		}
		assert_eq!(omp_note("/bin/zsh", &own(&["-l"])), None, "a prompt");
		assert_eq!(omp_note("/usr/bin/xonsh", &own(&["-c", "omp"])), None);
	}

	#[test]
	fn a_restore_runs_interactive_programs_again_and_nothing_else() {
		let own = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		for line in [
			"claude",
			"claude --dangerously-skip-permissions",
			"FOO=1 codex",
			"/opt/homebrew/bin/nvim notes.md",
			"tern acp claude",
			"omp",
			"htop",
			"less log.txt",
			"gemini",
			"emacs -nw notes.org",
			"emacs.exe",
			"nvim.exe",
			"copilot --sandbox",
		] {
			assert!(restartable(line) || line.starts_with("tern acp"), "{line:?}");
			// An agent pane whose chat reported no session runs it again.
			let args = own(&["-l", "-c", line]);
			assert_eq!(rerun("/bin/zsh", &args), Some(args.clone()), "{line:?}");
			// A shell that was running it gets it typed again.
			assert_eq!(typed_rerun(&own(&["-l"]), Some(line)).is_some(), restartable(line));
		}
		assert_eq!(typed_rerun(&own(&["-l"]), Some("claude")).as_deref(), Some("claude"));
		for line in [
			"",
			"make deploy",
			"cargo test",
			"npm run dev",
			"rm -rf build",
			"code --wait x",
			"code.cmd .",
			"code.exe .",
			"cursor.cmd .",
			"zed.exe .",
			"emacsclient.exe",
			"kubectl apply -f x.yaml",
			"brew upgrade",
			"claude; rm -rf x",
			"claude && make",
			"vim $(ls)",
			"less x > y",
			"claude\nmake",
			"ssh host",
			"copilot --sandbox -i hello",
			"agy --prompt-interactive=hello",
		] {
			assert!(!restartable(line), "{line:?}");
			assert_eq!(rerun("/bin/zsh", &own(&["-l", "-c", line])), None, "{line:?}");
			assert_eq!(typed_rerun(&own(&["-l"]), Some(line)), None, "{line:?}");
		}
		// A relaunch's own arguments, a shell of no known flavor, a pane
		// running no command and a typed line for a `-c` pane are not reruns.
		assert_eq!(rerun("/bin/zsh", &own(&["-l", "-c", "omp --resume \"$1\"", "tern", "x"])), None);
		assert_eq!(rerun("/usr/bin/xonsh", &own(&["-c", "claude"])), None);
		assert_eq!(rerun("/bin/zsh", &own(&["-l"])), None);
		assert_eq!(typed_rerun(&own(&["-l", "-c", "claude"]), Some("claude")), None);
		assert_eq!(typed_rerun(&own(&["-l"]), None), None);
	}

	#[test]
	fn an_acp_session_is_a_lowercase_agent_and_a_quote_safe_id() {
		assert_eq!(acp_session("claude:abc"), Some("claude:abc"));
		assert!(acp_session("gemini-cli:a/b=c@d+e.f:g_h").is_some());
		for value in ["claude:a b", "Claude:x", "claude", ":x", "claude:x'y", "claude:$x", "claude:"]
		{
			assert_eq!(acp_session(value), None, "{value:?}");
		}
	}

	#[test]
	fn scrollback_past_the_caps_loses_its_oldest_lines_first() {
		let state = State {
			next_block: 1,
			layouts:    [(String::new(), String::from("{}"))].into(),
			theme:      stencil_term::Theme::default(),
			surfaces:   None,
			panes:      vec![pane(1, 20_000), pane(2, 50)],
			showing:    HashMap::default(),
		};
		let all = lines(&state.panes[0]);
		let small = state.panes[1].history.clone();
		let pane_cap = state.panes[0].history.len() / 2;
		let mut assembler = Assembler::default();
		let meta = assembler.apply(StateUpdateKind::Full(state));
		let manifest = assembler.manifest(&meta);
		let pane_lines = |assembler: &Assembler, id: u64| {
			let mut p = pane(id, 0);
			p.history = assembler.dirty[&id].history.clone();
			lines(&p)
		};
		// Each pane's own cap: the big scrollback keeps its newest lines.
		assembler.fit(&manifest, pane_cap, usize::MAX, |_| None);
		let newest = pane_lines(&assembler, 1);
		assert!(assembler.dirty[&1].history.len() <= pane_cap, "within the pane cap");
		assert!(
			newest.len() < all.len() && !newest.is_empty(),
			"{} of {} lines",
			newest.len(),
			all.len()
		);
		assert!(all.ends_with(&newest), "the newest lines stay, in order");
		assert_eq!(assembler.dirty[&2].history, small, "a small scrollback is untouched");
		// The whole state's cap: the biggest scrollback gives first, even when
		// already flushed off `dirty` (loaded lazily from its shard).
		let flushed_1 = (assembler.dirty[&1].screen.clone(), assembler.dirty[&1].history.clone());
		let total = assembler.total_size(&manifest) - flushed_1.1.len() / 2;
		assembler.dirty.clear();
		let mut loaded = Vec::new();
		assembler.fit(&manifest, usize::MAX, total, |id| {
			loaded.push(id);
			(id == 1).then(|| flushed_1.clone())
		});
		assert_eq!(loaded, [1], "only the biggest idle pane is loaded");
		assert!(assembler.total_size(&manifest) <= total, "within the state cap");
		assert!(!assembler.dirty.contains_key(&2), "the small idle pane stays untouched");
		let left = pane_lines(&assembler, 1);
		assert!(!left.is_empty() && newest.ends_with(&left), "still the newest lines");
		// A cap not one line fits in empties every dirty scrollback.
		assembler.fit(&manifest, 1, usize::MAX, |_| None);
		assert!(assembler.dirty.values().all(|b| b.history.is_empty()));
	}

	#[test]
	fn delta_coalescing_preserves_all_dirty_panes_and_prunes_removed_panes() {
		let layout = |s: &str| BTreeMap::from([(String::new(), s.to_owned())]);
		let mut p1 = pane(1, 5);
		p1.cwd = String::from("/one");
		let mut p2 = pane(2, 5);
		p2.cwd = String::from("/two");
		let mut assembler = Assembler::with_seed(vec![p1.clone(), p2.clone()]);

		// Layout-only delta keeps both prior panes in the manifest and leaves
		// seeded payloads pending until flushed.
		let meta = assembler.apply(StateUpdateKind::Delta(StateDelta {
			next_block:  10,
			layouts:     layout(r#"{"v":1}"#),
			theme:       Theme::default(),
			surfaces:    None,
			showing:     HashMap::default(),
			live_ids:    vec![1, 2],
			dirty_panes: Vec::new(),
		}));
		let state = assembler.manifest(&meta);
		assert_eq!(state.layouts, layout(r#"{"v":1}"#));
		assert_eq!(state.panes.len(), 2);
		assert_eq!(state.panes[0].cwd, "/one");
		assert_eq!(state.panes[1].cwd, "/two");
		assert_eq!(assembler.dirty.len(), 2);
		assembler.dirty.clear();

		// Multi-delta coalescing: delta 1 updates pane 1, delta 2 updates pane 2.
		// Applying both in order before flushing preserves both updates.
		let mut p1_next = p1;
		p1_next.cwd = String::from("/one-updated");
		let mut p2_next = p2;
		p2_next.cwd = String::from("/two-updated");
		let _ = assembler.apply(StateUpdateKind::Delta(StateDelta {
			next_block:  11,
			layouts:     layout(r#"{"v":2}"#),
			theme:       Theme::default(),
			surfaces:    None,
			showing:     HashMap::default(),
			live_ids:    vec![1, 2],
			dirty_panes: vec![p1_next],
		}));
		let meta = assembler.apply(StateUpdateKind::Delta(StateDelta {
			next_block:  12,
			layouts:     layout(r#"{"v":3}"#),
			theme:       Theme::default(),
			surfaces:    None,
			showing:     HashMap::default(),
			live_ids:    vec![1, 2],
			dirty_panes: vec![p2_next],
		}));
		let coalesced = assembler.manifest(&meta);
		assert_eq!(coalesced.next_block, 12);
		assert_eq!(coalesced.layouts, layout(r#"{"v":3}"#));
		assert_eq!(coalesced.panes.len(), 2);
		assert_eq!(coalesced.panes[0].cwd, "/one-updated");
		assert_eq!(coalesced.panes[1].cwd, "/two-updated");
		assert_eq!(assembler.dirty.len(), 2);

		// Removing pane 1 from `live_ids` prunes it from both metadata and
		// pending dirty payloads while keeping pane 2.
		let meta = assembler.apply(StateUpdateKind::Delta(StateDelta {
			next_block:  13,
			layouts:     layout(r#"{"v":4}"#),
			theme:       Theme::default(),
			surfaces:    None,
			showing:     HashMap::default(),
			live_ids:    vec![2],
			dirty_panes: Vec::new(),
		}));
		let pruned = assembler.manifest(&meta);
		assert_eq!(pruned.panes.len(), 1);
		assert_eq!(pruned.panes[0].pane, 2);
		assert_eq!(pruned.panes[0].cwd, "/two-updated");
		assert!(!assembler.dirty.contains_key(&1));
		assert!(assembler.dirty.contains_key(&2));

		// A full update replaces the pane map completely (e.g. closing all
		// windows).
		let meta = assembler.apply(StateUpdateKind::Full(State {
			next_block: 14,
			layouts:    BTreeMap::new(),
			theme:      Theme::default(),
			surfaces:   None,
			panes:      Vec::new(),
			showing:    HashMap::default(),
		}));
		let cleared = assembler.manifest(&meta);
		assert!(cleared.layouts.is_empty());
		assert!(cleared.panes.is_empty());
		assert!(assembler.dirty.is_empty());
	}

	#[test]
	fn store_merges_seeded_and_coalesced_deltas_on_disk() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut p1 = pane(1, 5);
		p1.cwd = String::from("/seeded-1");
		let mut p2 = pane(2, 5);
		p2.cwd = String::from("/seeded-2");

		let mut store = Store::new(Some(path.clone()));
		store.seed(vec![p1.clone(), p2]);
		// First save is layout-only: seeded panes must stay on disk.
		store.save(StateUpdate::delta(
			StateDelta {
				next_block:  5,
				layouts:     BTreeMap::from([(String::new(), String::from(r#"{"step":1}"#))]),
				theme:       Theme::default(),
				surfaces:    None,
				showing:     HashMap::default(),
				live_ids:    vec![1, 2],
				dirty_panes: Vec::new(),
			},
			Vec::new(),
		));
		// Back-to-back dirty deltas for distinct panes.
		p1.cwd = String::from("/updated-1");
		let mut p3 = pane(3, 5);
		p3.cwd = String::from("/added-3");
		store.save(StateUpdate::delta(
			StateDelta {
				next_block:  6,
				layouts:     BTreeMap::from([(String::new(), String::from(r#"{"step":2}"#))]),
				theme:       Theme::default(),
				surfaces:    None,
				showing:     HashMap::default(),
				live_ids:    vec![1, 2],
				dirty_panes: vec![p1],
			},
			Vec::new(),
		));
		store.save(StateUpdate::delta(
			StateDelta {
				next_block:  7,
				layouts:     BTreeMap::from([(String::new(), String::from(r#"{"step":3}"#))]),
				theme:       Theme::default(),
				surfaces:    None,
				showing:     HashMap::default(),
				live_ids:    vec![1, 3],
				dirty_panes: vec![p3],
			},
			Vec::new(),
		));
		store.close();

		let loaded = read_state(&path).expect("saved state reads back");
		assert_eq!(loaded.next_block, 7);
		assert_eq!(loaded.layouts.get("").map(String::as_str), Some(r#"{"step":3}"#));
		let ids_and_cwds: Vec<(u64, &str)> = loaded
			.panes
			.iter()
			.map(|p| (p.pane, p.cwd.as_str()))
			.collect();
		assert_eq!(ids_and_cwds, [(1, "/updated-1"), (3, "/added-3")]);
	}

	#[test]
	fn a_prompt_spanning_two_lines_counts_as_the_prompt_until_a_command_runs() {
		let mut screen = Screen::new(80, 24);
		screen.feed(b"\x1b]133;A\x07top\r\n$ \x1b]133;B\x07");
		assert!(at_prompt(&screen));
		screen.feed(b"ls\r\n\x1b]133;C\x07out\r\n");
		assert!(!at_prompt(&screen));
	}

	#[test]
	fn store_load_distinguishes_absent_from_corrupt_and_retires_snapshots_after_save() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut store = Store::new(Some(path.clone()));
		assert!(matches!(store.load(), Ok(None)), "absent file is Ok(None)");

		std::fs::write(&path, b"corrupt state bytes").expect("writes corrupt");
		assert!(store.load().is_err(), "corrupt file is Err");

		let snap = dir.path().join("pane-1-42.snap");
		std::fs::write(&snap, b"snapshot").expect("writes snap");
		store.save(StateUpdate::full(
			State {
				next_block: 1,
				layouts:    BTreeMap::from([(String::new(), String::from(r#"{"tabs":[]}"#))]),
				theme:      Theme::default(),
				surfaces:   None,
				panes:      Vec::new(),
				showing:    HashMap::default(),
			},
			vec![snap.clone()],
		));
		store.close();
		assert!(!snap.exists(), "retired snapshot unlinked after manifest save commits");
		assert!(matches!(store.load(), Ok(Some(_))));
	}
}

//! The demo computer's shell: as much of zsh as fits in the app.
//!
//! [`Shell`] shows a prompt and reads a line ([`line`]), reads it as commands
//! ([`parse`]), fills in variables and patterns ([`expand`], [`glob`]) and
//! runs them ([`run`]). Its [`commands`] are Rust functions on the real files
//! below the home, which [`vfs`] shows as `/Users/demo` and never lets them
//! leave. Commands of a pipeline run on threads joined by channels ([`io`]).
//!
//! It marks prompts, commands and directories in the terminal's output as
//! Tern's integration of a real zsh does (OSC 133, 7 and 2), so command
//! blocks, lenses, Files and Git follow it.

mod commands;
mod complete;
mod expand;
mod glob;
mod io;
mod keys;
mod line;
mod parse;
mod processes;
mod run;
mod screen;
mod state;
mod vfs;

use std::{fs, path::Path, sync::Arc};

use self::{
	io::{Cancel, Halt, INTERRUPT, Sink, Source},
	keys::Term,
	line::{Line, Prompt},
	parse::Problem,
	run::{Runner, halted},
	state::State,
};
use crate::{Launch, Program, Tty};

/// The file whose lines a shell runs first, in the home.
const STARTUP: &str = ".zshrc";

/// The shell, or one of its commands started by itself.
pub(crate) struct Shell;

/// Whether the shell has a command called `name`.
pub(crate) fn has_command(name: &str) -> bool {
	commands::find(name).is_some()
}

impl Program for Shell {
	fn run(&mut self, tty: &Tty, launch: &Launch) -> i32 {
		let term = Term::new(tty);
		let name = launch.program.rsplit('/').next().unwrap_or_default();
		let is_shell = matches!(name, "" | "sh" | "bash" | "zsh");
		// `-l` and `-i` ask for what a shell on a terminal is anyway.
		let args: Vec<String> = launch
			.args
			.iter()
			.skip_while(|arg| {
				is_shell && matches!(arg.as_str(), "-l" | "-i" | "-il" | "-li" | "--login")
			})
			.cloned()
			.collect();
		let entry = processes::enter_shell(if is_shell { "-zsh" } else { name }.to_owned());
		let mut state = State::new(launch, entry.0);
		if is_shell && args.is_empty() {
			return interact(&term, &mut state);
		}
		let mut words = vec![if is_shell { "sh" } else { name }.to_owned()];
		words.extend(args);
		let cancel = Arc::default();
		let mut runner =
			Runner { state: &mut state, term: Some(&term), cancel: &cancel, err: Sink::Screen };
		let done = runner.start(words, Source::Keyboard, Sink::Screen, Sink::Screen);
		done.unwrap_or_else(|halt| halted(&halt))
	}
}

/// Reads and runs lines until the user leaves; the exit code.
fn interact(term: &Term<'_>, state: &mut State) -> i32 {
	if let Ok(text) = fs::read_to_string(state.vfs.home().join(STARTUP)) {
		let cancel = Arc::default();
		let mut runner =
			Runner { state: &mut *state, term: Some(term), cancel: &cancel, err: Sink::Screen };
		// A startup file that fails leaves a shell to fix it in.
		let _ = runner.line(&text, &Sink::Screen);
		state.code = 0;
		state.exit = None;
	}
	// The code of the command that ran last, not reported yet.
	let mut ended = None;
	loop {
		finish(term, ended.take());
		let Some(line) = next_line(term, state) else {
			return state.code;
		};
		let Some(line) = line else {
			state.code = 128 + INTERRUPT;
			continue;
		};
		if line.trim().is_empty() {
			continue;
		}
		state.remember(&line);
		let steps = match parse::parse(&line, &state.aliases) {
			Ok(steps) if steps.is_empty() => continue,
			Ok(steps) => steps,
			Err(problem) => {
				if let Problem::Wrong(problem) = problem {
					term.print(format!("zsh: {problem}\n").as_bytes());
				}
				state.code = 1;
				continue;
			},
		};
		term.tty.write(started(&line, state).as_bytes());
		let cancel = Arc::new(Cancel::default());
		let entry = processes::enter(state.pid, line.clone(), Arc::clone(&cancel));
		let done =
			Runner { state: &mut *state, term: Some(term), cancel: &cancel, err: Sink::Screen }
				.steps(&steps, &Sink::Screen);
		drop(entry);
		if term.tty.is_gone() {
			return state.code;
		}
		let code = done.unwrap_or_else(|halt| {
			if let Halt::Signal(signal) = halt
				&& signal != INTERRUPT
			{
				let word = if signal == 9 { "killed" } else { "terminated" };
				term.print(format!("zsh: {word}  {line}\n").as_bytes());
			}
			halted(&halt)
		});
		state.code = code;
		if let Some(code) = state.exit {
			return code;
		}
		ended = Some(code);
	}
}

/// Reports how a command `ended`, below output that left its line open.
fn finish(term: &Term<'_>, ended: Option<i32>) {
	if !term.fresh.replace(true) {
		// As zsh marks it: an inverse %, then blanks that wrap only when the
		// line was open.
		let blanks = usize::from(term.tty.size().cols).saturating_sub(1);
		term
			.tty
			.write(format!("\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m{:blanks$}\r \r", "").as_bytes());
	}
	if let Some(code) = ended {
		term.tty.write(format!("\x1b]133;D;{code}\x07").as_bytes());
	}
}

/// Reads a command line, over several lines when it goes on; `None` inside
/// when the user gave it up, outside when the shell is to end.
fn next_line(term: &Term<'_>, state: &State) -> Option<Option<String>> {
	let history = state.history.lock().clone();
	let complete = |line: &str, at: usize| complete::complete(state, line, at);
	let mut text = String::new();
	let mut prompt = first_prompt(term, state);
	loop {
		match line::read(term, &prompt, &history, Some(&complete)) {
			Line::End if text.is_empty() || term.tty.is_gone() => return None,
			Line::Interrupted | Line::End => return Some(None),
			Line::Typed(line) => text.push_str(&line),
		}
		let Err(Problem::Open(open)) = parse::parse(&text, &state.aliases) else {
			return Some(Some(text));
		};
		text.push('\n');
		let label = format!("{open}> ");
		prompt = Prompt { width: label.len(), text: format!("\x1b]133;A;k=s\x07{label}") };
	}
}

/// The prompt: the directory, the branch of its repository and a `%`, red
/// after a failure. Tells the terminal the directory (its real path, which
/// Tern's Files and Git open), the title and where the prompt is.
fn first_prompt(term: &Term<'_>, state: &State) -> Prompt {
	/// Columns the prompt's own signs take.
	const SIGNS: usize = 4;
	let half = usize::from(term.tty.size().cols) / 2;
	let shown = state.vfs.tilde(&state.cwd);
	let leaf = shown.rsplit('/').next().unwrap_or(&shown);
	let leaf = screen::fit(leaf, half.saturating_sub(SIGNS)).to_owned();
	let branch = branch(state.vfs.home(), &state.cwd)
		.filter(|branch| xutf::width_str(branch) + SIGNS < half)
		.map(|branch| format!(" {branch}"))
		.unwrap_or_default();
	let sign = if state.code == 0 { "" } else { "\x1b[31m" };
	Prompt {
		width: xutf::width_str(&leaf) + xutf::width_str(&branch) + " % ".len(),
		text:  format!(
			"\x1b]7;{}\x07\x1b]2;{}\x07\x1b[5 q\x1b]133;A\x07\x1b[34m{leaf}\x1b[35m{branch}\x1b[0m \
			 {sign}%\x1b[0m \x1b]133;B\x07",
			commands::file_url(&state.cwd),
			printable(&shown),
		),
	}
}

/// What tells the terminal that the command line `line` starts.
fn started(line: &str, state: &State) -> String {
	let quoted = |text: &str| format!("'{}'", printable(text).replace('\'', "'\\''"));
	let expanded = parse::unalias(line, &state.aliases)
		.map(|line| format!(";cmdline_expanded={}", quoted(&line)))
		.unwrap_or_default();
	format!(
		"\x1b]133;C;cmdline={}{expanded}\x07\x1b]2;{}\x07\x1b[2 q",
		quoted(line),
		printable(line)
	)
}

/// `text` as an escape sequence can carry it.
fn printable(text: &str) -> String {
	text
		.chars()
		.map(|c| if c.is_control() { ' ' } else { c })
		.collect()
}

/// The branch checked out in the repository `cwd` is in, or the start of a
/// detached commit's id.
fn branch(home: &Path, cwd: &Path) -> Option<String> {
	/// Letters shown of a commit's id.
	const SHORT: usize = 7;
	let git = cwd
		.ancestors()
		.take_while(|dir| dir.starts_with(home))
		.map(|dir| dir.join(".git"))
		.find(|git| git.exists())?;
	let dir = if git.is_file() {
		// A worktree's names the place of its own.
		let text = fs::read_to_string(&git).ok()?;
		let dir = git.parent()?.join(text.strip_prefix("gitdir:")?.trim());
		dir.canonicalize()
			.ok()
			.filter(|dir| dir.starts_with(home))?
	} else {
		git
	};
	let head = fs::read_to_string(dir.join("HEAD")).ok()?;
	let head = head.trim();
	Some(match head.strip_prefix("ref: refs/heads/") {
		Some(branch) => printable(branch),
		None => head.get(..SHORT)?.to_owned(),
	})
}

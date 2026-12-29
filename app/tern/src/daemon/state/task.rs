//! What an omp command line was started on: its first prompt
//! (`omp "PROMPT"`, `@FILE`s included) or its `--goal`.
//!
//! The session a relaunch opens holds that task already, so the command runs
//! again without it ([`Flavor::without_task`]). Only a plain `omp` command
//! loses it: one with syntax this module does not read (a list, a pipe, a
//! substitution, a variable outside quotes), or whose program is a wrapper,
//! stays as it is.

use std::{borrow::Cow, iter::Peekable, ops::Range, path::Path, str::CharIndices};

use super::{Flavor, powershell_quote};

/// omp's long flags that take no value. After any other one, an extension's
/// or a newer omp's included, omp reads a word that is no flag as its value.
const SWITCHES: &[&str] = &[
	"--advisor",
	"--allow-home",
	"--auto-approve",
	"--continue",
	"--external-thinking",
	"--from-agy",
	"--from-claude",
	"--from-codex",
	"--help",
	"--hide-thinking",
	"--no-context-files",
	"--no-extensions",
	"--no-judge",
	"--no-lsp",
	"--no-prewalk",
	"--no-pty",
	"--no-rules",
	"--no-session",
	"--no-skills",
	"--no-spotlight",
	"--no-title",
	"--no-tools",
	"--no-ui",
	"--offline",
	"--plan-yolo",
	"--prewalk",
	"--print",
	"--print-thoughts",
	"--untrusted-project",
	"--version",
	"--wait-async",
	"--yolo",
];

/// omp's short flags that take a value (`--extension`, `--resume`).
const SHORT_VALUED: &[&str] = &["-e", "-r"];

/// One word of a command line.
struct Word {
	/// Where it is in the line, quotes included.
	at:   Range<usize>,
	/// What the program gets, but for escapes that stand for another
	/// character (fish's `\n`), read as that letter.
	text: String,
}

/// The characters of a command line still to read.
type Chars<'a> = Peekable<CharIndices<'a>>;

impl Flavor {
	/// `command` without the task its omp was started on ([module docs](self));
	/// itself when it is no plain `omp` command.
	pub(super) fn without_task(self, command: &str) -> Cow<'_, str> {
		self
			.taskless(command)
			.map_or(Cow::Borrowed(command), Cow::Owned)
	}

	/// The flags of omp command line `command` with their values, after its
	/// program; `None` when it is no plain `omp` command.
	fn taskless(self, command: &str) -> Option<String> {
		let words = self.words(command)?;
		let program = words.iter().position(|word| !assigns(&word.text))?;
		let (before, args) = words.split_at(program + 1);
		let omp = before.last()?;
		let name = Path::new(&omp.text).file_name()?.to_str()?;
		if !matches!(name, "omp" | "omp.exe" | "omp.cmd" | "omp.bat" | "omp.ps1") {
			return None;
		}
		let mut line = command[..omp.at.end].to_owned();
		let mut keep = |word: &Word| {
			line.push(' ');
			line.push_str(&command[word.at.clone()]);
		};
		let mut args = args.iter().peekable();
		while let Some(word) = args.next() {
			let flag = word.text.as_str();
			if flag == "--" {
				break;
			}
			if flag == "--goal" {
				args.next();
				continue;
			}
			if !flag.starts_with('-') || flag.starts_with("--goal=") {
				continue;
			}
			keep(word);
			if takes_value(flag)
				&& let Some(value) = args.next_if(|next| !next.text.starts_with('-'))
			{
				keep(value);
			}
		}
		Some(line)
	}

	/// The words this shell splits `command` into, past its [`Self::call`];
	/// `None` when it is more than one command of plain and quoted words.
	fn words(self, command: &str) -> Option<Vec<Word>> {
		let called = command.strip_prefix(self.call()).unwrap_or(command);
		let start = command.len() - called.len();
		let mut chars = called.char_indices().peekable();
		let mut words = Vec::new();
		let mut word: Option<Word> = None;
		while let Some((at, c)) = chars.next() {
			if matches!(c, ' ' | '\t') {
				words.extend(word.take());
				continue;
			}
			let at = start + at;
			let word = word.get_or_insert_with(|| Word { at: at..at, text: String::new() });
			match c {
				'"' => self.double_quoted(&mut chars, &mut word.text)?,
				_ if self.single_quote(c) => self.single_quoted(&mut chars, &mut word.text)?,
				'\\' if matches!(self, Self::Posix | Self::Fish | Self::Wsl) => {
					let (_, escaped) = chars.next().filter(|&(_, c)| c != '\n')?;
					word.text.push(escaped);
				},
				_ if self.syntax(c) => return None,
				_ => word.text.push(c),
			}
			word.at.end = chars
				.peek()
				.map_or(command.len(), |&(next, _)| start + next);
		}
		words.extend(word);
		Some(words)
	}

	/// Whether an unquoted `c` can make a command line more than words.
	const fn syntax(self, c: char) -> bool {
		c.is_control()
			|| matches!(c, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}' | '$' | '`' | '#')
			|| match self {
				// A list goes on past a space after its comma.
				Self::PowerShell => c == ',' || powershell_double_quote(c),
				Self::Nu => c == '[',
				Self::Posix | Self::Fish | Self::Wsl => false,
			}
	}

	/// Whether `c` opens and closes this shell's single-quoted strings.
	fn single_quote(self, c: char) -> bool {
		c == '\'' || (self == Self::PowerShell && powershell_quote(c))
	}

	/// Reads the rest of a single-quoted string into `text`; `None` when it
	/// does not end.
	fn single_quoted(self, chars: &mut Chars<'_>, text: &mut String) -> Option<()> {
		loop {
			let (_, c) = chars.next()?;
			if self.single_quote(c) {
				// Two in a row are one in PowerShell.
				match chars.next_if(|&(_, next)| self == Self::PowerShell && self.single_quote(next)) {
					Some((_, quote)) => text.push(quote),
					None => return Some(()),
				}
			} else if c == '\\' && self == Self::Fish {
				text.push(chars.next()?.1);
			} else {
				text.push(c);
			}
		}
	}

	/// Reads the rest of a double-quoted string into `text`; `None` when it
	/// does not end, or holds a substitution, whose own quotes don't end it.
	fn double_quoted(self, chars: &mut Chars<'_>, text: &mut String) -> Option<()> {
		loop {
			let (_, c) = chars.next()?;
			match (self, c) {
				(Self::PowerShell, '"') => {
					if chars.next_if(|&(_, next)| next == '"').is_none() {
						return Some(());
					}
					text.push('"');
				},
				(_, '"') => return Some(()),
				(Self::PowerShell, '`') => text.push(chars.next()?.1),
				(Self::PowerShell, _) if powershell_double_quote(c) => return None,
				(Self::Posix | Self::Wsl, '`') => return None,
				(Self::Posix | Self::Fish | Self::Wsl | Self::Nu, '\\') => text.push(chars.next()?.1),
				(Self::Posix | Self::Fish | Self::Wsl | Self::PowerShell, '$')
					// A word a variable starts may be a flag (`"$OPT"`).
					if text.is_empty()
						|| chars
							.peek()
							.is_some_and(|&(_, next)| matches!(next, '(' | '{')) =>
				{
					return None;
				},
				_ => text.push(c),
			}
		}
	}
}

/// Whether PowerShell reads `c`, a typographic quote, as a `"`.
const fn powershell_double_quote(c: char) -> bool {
	matches!(c, '\u{201c}' | '\u{201d}' | '\u{201e}')
}

/// Whether `word` before a program sets a variable for it (`NAME=value`).
fn assigns(word: &str) -> bool {
	word.split_once('=').is_some_and(|(name, _)| {
		name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
			&& name.starts_with(|c: char| !c.is_ascii_digit())
	})
}

/// Whether omp reads the word after `flag` as its value.
fn takes_value(flag: &str) -> bool {
	if flag.starts_with("--") {
		!flag.contains('=') && !SWITCHES.contains(&flag)
	} else {
		SHORT_VALUED.contains(&flag)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_omp_command_loses_its_task_and_keeps_its_flags() {
		for (command, expected) in [
			("omp 'Reply with exactly: HELLO.'", "omp"),
			("omp fix the bug", "omp"),
			("omp 'it'\\''s broken' @shot.png --model opus", "omp --model opus"),
			("omp --model 'a b' \"say \\\"hi\\\" to $USER\"", "omp --model 'a b'"),
			("omp 'first line\nsecond; line'", "omp"),
			("OMP_PROFILE=work '/opt/my omp/omp' -c go", "OMP_PROFILE=work '/opt/my omp/omp' -c"),
			// A switch takes no value; any other flag does, spelled with `=` or
			// not.
			("omp --no-lsp go", "omp --no-lsp"),
			("omp --theirs value go", "omp --theirs value"),
			("omp --thinking=high go", "omp --thinking=high"),
			("omp -e a.ts go -r abc go", "omp -e a.ts -r abc"),
			("omp --resume --yolo go", "omp --resume --yolo"),
			// Past `--` all is the prompt, and `--resume` would be too.
			("omp --yolo -- --not-a-flag", "omp --yolo"),
			// omp refuses a goal with a session to resume.
			("omp --goal '- ship it' --yolo", "omp --yolo"),
			("omp --goal=ship --yolo", "omp --yolo"),
			("omp --session-id x", "omp --session-id x"),
		] {
			assert_eq!(Flavor::Posix.without_task(command), expected, "{command:?}");
			assert_eq!(Flavor::Posix.without_task(expected), expected, "{expected:?}");
		}
	}

	#[test]
	fn each_shells_quoting_ends_the_task_where_the_shell_does() {
		let task = r#"it's "50%" \ ‘done’, ok?"#;
		let words = ["omp", "--model", "a b", task, "--yolo"].map(str::to_owned);
		for (shell, expected) in [
			(Flavor::Posix, "omp --model 'a b' --yolo"),
			(Flavor::Fish, "omp --model 'a b' --yolo"),
			(Flavor::PowerShell, "omp --model 'a b' --yolo"),
			(Flavor::Nu, "omp --model 'a b' --yolo"),
			(Flavor::Wsl, "omp --model 'a b' --yolo"),
		] {
			let line = shell.command_line(&words).expect("a line");
			assert_eq!(shell.without_task(&line), expected, "{shell:?}: {line}");
		}
		for (shell, command, expected) in [
			(Flavor::Fish, r"omp 'a\' b' --yolo", "omp --yolo"),
			(Flavor::PowerShell, "omp \"a `\" b\"\" c\" --yolo", "omp --yolo"),
			(Flavor::PowerShell, "& '/a b/omp' go", "& '/a b/omp'"),
			(Flavor::Nu, r#"^'/a b/omp' "say \"hi\" $x" --yolo"#, "^'/a b/omp' --yolo"),
		] {
			assert_eq!(shell.without_task(command), expected, "{shell:?}: {command}");
		}
	}

	#[test]
	fn a_command_that_is_not_plainly_omp_stays_whole() {
		for command in [
			"sandbox -k omp go",
			"ompx go",
			"/opt/omp.team work",
			"omp \"$OPT\"",
			"omp go; echo done",
			"omp go | tee log",
			"omp $FLAGS go",
			"omp \"$(cat \"a b\")\"",
			"omp `cat task`",
			"omp 'unended",
			"FOO=1",
			"",
		] {
			assert_eq!(Flavor::Posix.without_task(command), command, "{command:?}");
		}
		let list = "omp --tools read, bash";
		assert_eq!(Flavor::PowerShell.without_task(list), list);
	}
}

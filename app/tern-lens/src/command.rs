//! Shell command lines read as simple commands.
//!
//! [`Command::parse`] reads the line a shell reported at OSC 133;C the way
//! the shell would split it (quotes, escapes, `$'…'`), skips leading
//! `VAR=value` assignments and wrapper programs (`sudo`, `env`, `npx`, …),
//! and declines anything whose terminal output isn't the recognized
//! program's: pipelines, lists, stdout redirections, subshells, heredocs
//! and command substitution in the program word. [`words`] is the tolerant
//! reading tab titles use: it never declines.

use std::path::Path;

use stencil_term::Invocation;

/// Programs that run another program, skipped to find the one whose output
/// the terminal shows.
const WRAPPERS: &[&str] = &[
	"sudo",
	"doas",
	"exec",
	"time",
	"nice",
	"nohup",
	"env",
	"command",
	"builtin",
	"caffeinate",
	"npx",
	"bunx",
	"pnpx",
	"uvx",
	"pipx",
];

/// Options of wrapper `name` that take the next word as their value
/// (`sudo -u root`).
fn wrapper_values(name: &str) -> &'static [&'static str] {
	match name {
		"sudo" => &["-u", "-g", "-p", "-C", "-D", "-r", "-t", "-U", "-R", "-T"],
		"doas" => &["-u", "-C"],
		"nice" => &["-n"],
		"env" => &["-u", "-C", "--unset", "--chdir"],
		"time" => &["-f", "-o", "--format", "--output"],
		"caffeinate" => &["-t", "-w"],
		"exec" => &["-a"],
		"npx" | "pnpx" | "bunx" => &["-p", "--package", "-c", "--call"],
		"uvx" => &["--from", "--with", "-p", "--python", "--with-requirements", "--with-editable"],
		"pipx" => &["--spec", "--python", "--pip-args"],
		_ => &[],
	}
}

/// A simple command read from a shell line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command<'a> {
	/// The program without directories (`git` for `/usr/bin/git`).
	pub program: String,
	/// Its arguments, unquoted, redirections removed.
	pub args:    Vec<String>,
	/// Leading `VAR=value` assignments and those given to `env`.
	pub env:     Vec<(String, String)>,
	/// The shell's working directory, when known.
	pub cwd:     Option<&'a Path>,
	/// The line the command was read from.
	pub line:    &'a str,
	/// Whether an argument holds a parameter the shell expands (`$name`,
	/// `${…}`): the words the program got are not the ones in `args`.
	pub expands: bool,
	/// Indices in `args` containing unquoted shell glob metacharacters.
	pub globs:   Vec<usize>,
}

impl<'a> Command<'a> {
	/// The simple command `run` runs, or `None` for pipelines, lists,
	/// redirections of stdout, subshells, heredocs and substituted programs.
	#[must_use]
	pub fn parse(run: &Invocation<'a>) -> Option<Self> {
		let words = Lexer::new(run.line, true).words()?;
		let texts: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
		let mut env = Vec::new();
		let at = program_index(&texts, |word| {
			if let Some((k, v)) = assignment(word) {
				env.push((k.to_owned(), v.to_owned()));
			}
		});
		let word = words.get(at)?;
		let program = basename(&word.text);
		if word.subst || program.is_empty() {
			return None;
		}
		Some(Self {
			program: program.to_owned(),
			args: words[at + 1..].iter().map(|w| w.text.clone()).collect(),
			env,
			cwd: run.cwd,
			line: run.line,
			expands: words[at + 1..].iter().any(|w| w.param),
			globs: words[at + 1..]
				.iter()
				.enumerate()
				.filter_map(|(i, w)| w.glob.then_some(i))
				.collect(),
		})
	}
}

impl Command<'_> {
	/// First argument that isn't an option, skipping options listed in
	/// `valued` together with their value (`-C dir`).
	#[must_use]
	pub fn sub(&self, valued: &[&str]) -> Option<&str> {
		self.sub_index(valued).map(|i| self.args[i].as_str())
	}

	/// Arguments after the subcommand `sub(valued)`.
	#[must_use]
	pub fn rest(&self, valued: &[&str]) -> &[String] {
		self
			.sub_index(valued)
			.map_or_default(|i| &self.args[i + 1..])
	}

	/// Whether any of `flags` is present: `--long`, `--long=…`, `-x`, and
	/// single letters inside bundled `-la`.
	#[must_use]
	pub fn flag(&self, flags: &[&str]) -> bool {
		self
			.options()
			.any(|arg| flags.iter().any(|f| matches_flag(arg, f)))
	}

	/// Value of an option: `--name v`, `--name=v`, `-n v`, `-nv`; the last
	/// one given wins.
	#[must_use]
	pub fn value(&self, names: &[&str]) -> Option<&str> {
		let end = self
			.args
			.iter()
			.position(|a| a == "--")
			.unwrap_or(self.args.len());
		let args = &self.args[..end];
		let mut found = None;
		for (i, arg) in args.iter().enumerate() {
			for name in names {
				if arg == name {
					if let Some(v) = args.get(i + 1) {
						found = Some(v.as_str());
					}
				} else if let Some(v) = arg.strip_prefix(name) {
					if let Some(v) = v.strip_prefix('=') {
						found = Some(v);
					} else if is_short(name) && !arg.starts_with("--") {
						found = Some(v);
					}
				}
			}
		}
		found
	}

	/// Non-option arguments (all of them after `--`).
	pub fn positional(&self) -> impl Iterator<Item = &str> {
		let mut after = false;
		self.args.iter().map(String::as_str).filter(move |a| {
			if after {
				return true;
			}
			if *a == "--" {
				after = true;
				return false;
			}
			!is_option(a)
		})
	}

	/// Index of the subcommand `sub(valued)` in `args`.
	fn sub_index(&self, valued: &[&str]) -> Option<usize> {
		let mut i = 0;
		while let Some(arg) = self.args.get(i) {
			if arg == "--" {
				return (i + 1 < self.args.len()).then_some(i + 1);
			}
			if !is_option(arg) {
				return Some(i);
			}
			i += if valued.contains(&arg.as_str()) { 2 } else { 1 };
		}
		None
	}

	/// Option words before `--`.
	fn options(&self) -> impl Iterator<Item = &str> {
		self
			.args
			.iter()
			.map(String::as_str)
			.take_while(|a| *a != "--")
			.filter(|a| is_option(a))
	}
}

/// Command-line words from the program on (env assignments and wrappers
/// skipped) up to the first control operator (`|`, `&&`, `;`, …).
///
/// Tern's `program.rs` uses it. Tolerant: quotes are honored, leading status
/// glyphs (`✳`, spinner dots) are stripped, and it never declines.
#[must_use]
pub fn words(line: &str) -> Vec<String> {
	let mut words: Vec<String> = Lexer::new(line, false)
		.words()
		.unwrap_or_default()
		.into_iter()
		.map(|w| w.text)
		.filter(|w| !w.is_empty())
		.take_while(|w| !matches!(w.as_str(), "|" | "|&" | "||" | "&&" | ";" | "&"))
		.skip_while(|w| unglyph(w).is_empty())
		.collect();
	if let Some(first) = words.first_mut() {
		*first = unglyph(first).to_owned();
	}
	let texts: Vec<&str> = words.iter().map(String::as_str).collect();
	let at = program_index(&texts, |_| {});
	words.into_iter().skip(at).collect()
}

/// The program a command line runs, without directories (`nvim`).
#[must_use]
pub fn program_name(line: &str) -> Option<String> {
	words(line)
		.first()
		.map(|w| basename(w).to_owned())
		.filter(|p| !p.is_empty())
}

/// `word` without leading status glyphs (`✳`, spinner dots, bullets).
fn unglyph(word: &str) -> &str {
	word.trim_start_matches(|c: char| {
		!c.is_alphanumeric() && !matches!(c, '/' | '~' | '.' | '-' | '_')
	})
}

/// `word` without directories.
fn basename(word: &str) -> &str {
	word.rsplit(['/', '\\']).next().unwrap_or(word)
}

/// Whether `prefix` is already inside an unquoted Windows drive path (`C:` or
/// `C:\...`).
const fn is_windows_drive_prefix(prefix: &str) -> bool {
	let b = prefix.as_bytes();
	b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\')
}

/// `word` as a shell assignment `NAME=value`.
fn assignment(word: &str) -> Option<(&str, &str)> {
	let (name, value) = word.split_once('=')?;
	let mut chars = name.chars();
	let first = chars.next()?;
	((first.is_ascii_alphabetic() || first == '_')
		&& chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
	.then_some((name, value))
}

/// Whether `arg` is an option word (`-` alone is stdin, not an option).
fn is_option(arg: &str) -> bool {
	arg.len() > 1 && arg.starts_with('-')
}

/// Whether `name` is a one-letter option (`-n`).
fn is_short(name: &str) -> bool {
	let mut chars = name.chars();
	chars.next() == Some('-') && chars.next().is_some_and(|c| c != '-') && chars.next().is_none()
}

/// Whether option word `arg` gives `flag`.
fn matches_flag(arg: &str, flag: &str) -> bool {
	if arg == flag {
		return true;
	}
	if flag.starts_with("--") {
		return arg
			.strip_prefix(flag)
			.is_some_and(|rest| rest.starts_with('='));
	}
	if !is_short(flag) || arg.starts_with("--") {
		return false;
	}
	let letter = &flag[1..];
	let bundle = &arg[1..];
	bundle.chars().all(|c| c.is_ascii_alphabetic()) && bundle.contains(letter)
}

/// Index of the program word in `words`: leading assignments (reported to
/// `assign`) and wrappers with their options skipped. A wrapper with nothing
/// after it (`env`, `sudo -l`) is the program itself.
fn program_index(words: &[&str], mut assign: impl FnMut(&str)) -> usize {
	let mut i = 0;
	while let Some(&word) = words.get(i).filter(|w| assignment(w).is_some()) {
		assign(word);
		i += 1;
	}
	let mut last_wrapper = None;
	while let Some(&word) = words.get(i) {
		let name = basename(word);
		let lookup = matches!(name, "command" | "builtin")
			&& words.get(i + 1).is_some_and(|w| matches!(*w, "-v" | "-V"));
		if !WRAPPERS.contains(&name) || lookup {
			break;
		}
		last_wrapper = Some(i);
		let valued = wrapper_values(name);
		i += 1;
		while let Some(&word) = words.get(i) {
			if word == "--" {
				i += 1;
				break;
			}
			if is_option(word) {
				i += if valued.contains(&word) { 2 } else { 1 };
			} else if name == "env" && assignment(word).is_some() {
				assign(word);
				i += 1;
			} else if name == "pipx" && word == "run" {
				i += 1;
			} else {
				break;
			}
		}
	}
	match last_wrapper {
		Some(wrapper) if i >= words.len() => wrapper,
		_ => i,
	}
}

/// One shell word.
#[derive(Default)]
struct Word {
	/// The word after quote removal.
	text:   String,
	/// Whether any part of it was quoted or escaped.
	quoted: bool,
	/// Whether it holds a command substitution (`$(…)`, backticks).
	subst:  bool,
	/// Whether it holds a parameter expansion (`$name`, `${…}`), unquoted or
	/// in double quotes.
	param:  bool,
	/// Whether an unquoted part of the word can expand to paths.
	glob:   bool,
}

/// Whether `$` followed by `next` starts a parameter expansion.
fn parameter(next: Option<char>) -> bool {
	next.is_some_and(|c| {
		c.is_ascii_alphanumeric() || matches!(c, '_' | '{' | '@' | '*' | '#' | '?' | '$' | '!' | '-')
	})
}

/// Splits a line into shell words.
struct Lexer {
	/// The line's characters.
	chars:  Vec<char>,
	/// Next character to read.
	at:     usize,
	/// Whether operators end words and decline the line (else they are
	/// ordinary text and unterminated quotes run to the end).
	strict: bool,
}

impl Lexer {
	/// A lexer over `line`.
	fn new(line: &str, strict: bool) -> Self {
		Self { chars: line.trim_end().chars().collect(), at: 0, strict }
	}

	/// The character `n` ahead.
	fn peek(&self, n: usize) -> Option<char> {
		self.chars.get(self.at + n).copied()
	}

	/// Reads one character.
	fn bump(&mut self) -> Option<char> {
		let c = self.peek(0)?;
		self.at += 1;
		Some(c)
	}

	/// The outcome of reaching the end inside a quote or substitution.
	const fn eof(&self) -> Option<()> {
		if self.strict { None } else { Some(()) }
	}

	/// Whether `c` ends a word in strict mode.
	const fn operator(c: char) -> bool {
		matches!(c, '|' | ';' | '&' | '(' | ')' | '<' | '>' | '\n')
	}

	/// Every word, or `None` when a strict line isn't a simple command.
	fn words(mut self) -> Option<Vec<Word>> {
		let mut out = Vec::new();
		loop {
			self.skip_blanks();
			let Some(c) = self.peek(0) else { break };
			if self.strict {
				match c {
					'#' => break,
					'>' | '<' => {
						self.redirect(None)?;
						continue;
					},
					c if Self::operator(c) => return None,
					_ => {},
				}
			}
			let word = self.word()?;
			if self.strict
				&& matches!(self.peek(0), Some('>' | '<'))
				&& !word.quoted
				&& !word.text.is_empty()
				&& word.text.bytes().all(|b| b.is_ascii_digit())
			{
				self.redirect(word.text.parse().ok())?;
				continue;
			}
			out.push(word);
		}
		Some(out)
	}

	/// Skips blanks and line continuations (in strict mode a newline is an
	/// operator, not a blank).
	fn skip_blanks(&mut self) {
		while let Some(c) = self.peek(0) {
			if c == '\\' && self.peek(1) == Some('\n') {
				self.at += 2;
			} else if c.is_whitespace() && !(self.strict && c == '\n') {
				self.at += 1;
			} else {
				break;
			}
		}
	}

	/// Reads a redirection at `>`/`<` for file descriptor `fd`: declines
	/// stdout redirections, heredocs and process substitution, and skips
	/// the rest (`2>&1`, `2>/dev/null`, `< input`).
	fn redirect(&mut self, fd: Option<u32>) -> Option<()> {
		if self.bump()? == '<' {
			match self.peek(0) {
				Some('<' | '(') => return None,
				Some('&') => {
					self.at += 1;
					self.skip_fd();
					return Some(());
				},
				Some('>') => self.at += 1,
				_ => {},
			}
		} else {
			if fd.is_none_or(|fd| fd == 1) {
				return None;
			}
			match self.peek(0) {
				Some('(') => return None,
				Some('>' | '|') => self.at += 1,
				_ => {},
			}
			if self.peek(0) == Some('&') {
				self.at += 1;
				self.skip_fd();
				return Some(());
			}
		}
		self.skip_blanks();
		match self.peek(0) {
			Some(c) if !Self::operator(c) => self.word().map(drop),
			_ => None,
		}
	}

	/// Skips a duplicated descriptor (`1`, `-`).
	fn skip_fd(&mut self) {
		while self.peek(0).is_some_and(|c| c.is_ascii_digit() || c == '-') {
			self.at += 1;
		}
	}

	/// Reads one word.
	fn word(&mut self) -> Option<Word> {
		let mut w = Word::default();
		// Byte after `[` and its optional negation. A closing `]` must
		// follow at least one member in the same pathname component.
		let mut bracket = None;
		while let Some(c) = self.peek(0) {
			let at = w.text.len();
			match c {
				'*' | '?' => w.glob = true,
				'[' if bracket.is_none() => {
					let negated = matches!(self.peek(1), Some('!' | '^'));
					bracket = Some(at + 1 + usize::from(negated));
				},
				']' if bracket.is_some_and(|start| at > start) => w.glob = true,
				_ => {},
			}
			match c {
				c if c.is_whitespace() => break,
				c if self.strict && Self::operator(c) => break,
				'\'' => {
					self.at += 1;
					w.quoted = true;
					self.single(&mut w.text)?;
				},
				'"' => {
					self.at += 1;
					w.quoted = true;
					self.double(&mut w)?;
				},
				'\\' => {
					self.at += 1;
					if !self.strict && is_windows_drive_prefix(&w.text) && self.peek(0) != Some('\n') {
						w.text.push('\\');
					} else {
						w.quoted = true;
						match self.bump() {
							Some('\n') | None => {},
							Some(c) => w.text.push(c),
						}
					}
				},
				'$' if self.peek(1) == Some('\'') => {
					self.at += 2;
					w.quoted = true;
					self.ansi_c(&mut w.text)?;
				},
				'$' if self.peek(1) == Some('(') => {
					w.subst = true;
					self.subst(&mut w.text)?;
				},
				'`' => {
					w.subst = true;
					self.backtick(&mut w.text)?;
				},
				'$' if parameter(self.peek(1)) => {
					w.param = true;
					w.text.push(c);
					self.at += 1;
				},
				_ => {
					w.text.push(c);
					self.at += 1;
				},
			}
			// Even a quoted or escaped slash separates path components.
			if bracket.is_some() && w.text[at..].contains('/') {
				bracket = None;
			}
		}
		Some(w)
	}

	/// The rest of a `'…'` quote.
	fn single(&mut self, out: &mut String) -> Option<()> {
		loop {
			match self.bump() {
				Some('\'') => return Some(()),
				Some(c) => out.push(c),
				None => return self.eof(),
			}
		}
	}

	/// The rest of a `"…"` quote: `\` escapes `$`, `` ` ``, `"`, `\` and a
	/// newline; substitutions are kept as written.
	fn double(&mut self, w: &mut Word) -> Option<()> {
		loop {
			let Some(c) = self.bump() else {
				return self.eof();
			};
			match c {
				'"' => return Some(()),
				'\\' => match self.peek(0) {
					Some(n @ ('$' | '`' | '"' | '\\')) => {
						self.at += 1;
						w.text.push(n);
					},
					Some('\n') => self.at += 1,
					_ => w.text.push('\\'),
				},
				'$' if self.peek(0) == Some('(') => {
					self.at -= 1;
					w.subst = true;
					self.subst(&mut w.text)?;
				},
				'`' => {
					self.at -= 1;
					w.subst = true;
					self.backtick(&mut w.text)?;
				},
				'$' if parameter(self.peek(0)) => {
					w.param = true;
					w.text.push(c);
				},
				_ => w.text.push(c),
			}
		}
	}

	/// The rest of an ANSI-C `$'…'` quote with its escapes decoded.
	fn ansi_c(&mut self, out: &mut String) -> Option<()> {
		loop {
			let Some(c) = self.bump() else {
				return self.eof();
			};
			match c {
				'\'' => return Some(()),
				'\\' => {
					let Some(e) = self.bump() else {
						return self.eof();
					};
					match e {
						'n' => out.push('\n'),
						't' => out.push('\t'),
						'r' => out.push('\r'),
						'e' | 'E' => out.push('\x1b'),
						'a' => out.push('\x07'),
						'b' => out.push('\x08'),
						'f' => out.push('\x0c'),
						'v' => out.push('\x0b'),
						'0' => out.push('\0'),
						'x' => {
							let mut code = 0;
							let mut digits = 0;
							while digits < 2
								&& let Some(d) = self.peek(0).and_then(|c| c.to_digit(16))
							{
								code = code * 16 + d;
								digits += 1;
								self.at += 1;
							}
							out.extend(char::from_u32(code).filter(|_| digits > 0));
						},
						'\\' | '\'' | '"' | '?' => out.push(e),
						_ => {
							out.push('\\');
							out.push(e);
						},
					}
				},
				_ => out.push(c),
			}
		}
	}

	/// A `$(…)` substitution copied as written, nested parentheses and
	/// quotes inside it honored.
	fn subst(&mut self, out: &mut String) -> Option<()> {
		out.push_str("$(");
		self.at += 2;
		let mut depth = 1;
		let mut quote: Option<char> = None;
		while let Some(c) = self.bump() {
			out.push(c);
			match (quote, c) {
				(Some(q), c) if c == q => quote = None,
				(None | Some('"'), '\\') => out.extend(self.bump()),
				(Some(_), _) => {},
				(None, '\'' | '"') => quote = Some(c),
				(None, '(') => depth += 1,
				(None, ')') => {
					depth -= 1;
					if depth == 0 {
						return Some(());
					}
				},
				_ => {},
			}
		}
		self.eof()
	}

	/// A `` `…` `` substitution copied as written.
	fn backtick(&mut self, out: &mut String) -> Option<()> {
		out.push('`');
		self.at += 1;
		while let Some(c) = self.bump() {
			out.push(c);
			match c {
				'`' => return Some(()),
				'\\' => out.extend(self.bump()),
				_ => {},
			}
		}
		self.eof()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(line: &str) -> Option<Command<'_>> {
		Command::parse(&Invocation { line, typed: line, cwd: None })
	}

	fn args(line: &str) -> (String, Vec<String>) {
		let cmd = parse(line).expect(line);
		(cmd.program, cmd.args)
	}

	#[test]
	fn quotes_escapes_and_ansi_c_strings_unquote() {
		let (program, args) =
			args(r#"git commit -m "fix: \"quoted\" $x" 'it''s' a\ b $'tab\there\x41'"#);
		assert_eq!(program, "git");
		assert_eq!(args, ["commit", "-m", r#"fix: "quoted" $x"#, "its", "a b", "tab\thereA"]);
		assert_eq!(args_of("echo ''"), [""]);
		assert!(parse("echo 'unterminated").is_none());
	}

	fn args_of(line: &str) -> Vec<String> {
		args(line).1
	}

	#[test]
	fn assignments_and_wrappers_are_skipped() {
		let cmd = parse("RUST_LOG=debug PATH=/x:$PATH sudo -E -u root env -i FOO=1 /usr/bin/ls -la")
			.unwrap();
		assert_eq!(cmd.program, "ls");
		assert_eq!(cmd.args, ["-la"]);
		assert_eq!(cmd.env, [
			("RUST_LOG".to_owned(), "debug".to_owned()),
			("PATH".to_owned(), "/x:$PATH".to_owned()),
			("FOO".to_owned(), "1".to_owned()),
		]);
		assert_eq!(
			args("nice -n 10 time -p cargo build"),
			("cargo".to_owned(), vec!["build".to_owned()])
		);
		assert_eq!(args("npx -p typescript tsc --noEmit").0, "tsc");
		assert_eq!(args("pipx run black .").0, "black");
		assert_eq!(args("uvx --from ruff ruff check").1, ["check"]);
	}

	#[test]
	fn a_wrapper_alone_or_a_lookup_is_the_program() {
		assert_eq!(args("env"), ("env".to_owned(), vec![]));
		assert_eq!(args("FOO=1 env -0").0, "env");
		assert_eq!(
			args("command -v git"),
			("command".to_owned(), vec!["-v".to_owned(), "git".to_owned()])
		);
		assert_eq!(args("command git status").0, "git");
		assert!(parse("FOO=1").is_none());
		assert!(parse("   ").is_none());
	}

	#[test]
	fn pipelines_lists_and_stdout_redirections_decline() {
		for line in [
			"ls | wc -l",
			"ls; pwd",
			"make && make install",
			"make || true",
			"sleep 1 &",
			"ls > out.txt",
			"ls >> out.txt",
			"ls &> out.txt",
			"ls 1> out.txt",
			"ls >&2",
			"echo a>b",
			"(cd x && ls)",
			"cat <<EOF",
			"diff <(ls a) <(ls b)",
			"$(which git) status",
			"`which git` status",
			"ls\npwd",
		] {
			assert!(parse(line).is_none(), "{line:?} should decline");
		}
	}

	#[test]
	fn stderr_redirections_input_and_escaped_operators_are_fine() {
		assert_eq!(args_of("cargo build 2>&1"), ["build"]);
		assert_eq!(args_of("cargo build 2> /dev/null --release"), ["build", "--release"]);
		assert_eq!(args_of("sort < in.txt"), Vec::<String>::new());
		assert_eq!(args_of(r"find . -name '*.rs' -exec wc -l {} \;"), [
			".", "-name", "*.rs", "-exec", "wc", "-l", "{}", ";"
		]);
		assert_eq!(args_of("echo 'a | b' \"c; d\" # comment | here"), ["a | b", "c; d"]);
		assert_eq!(args_of("git log $(git merge-base HEAD main)..HEAD"), [
			"log",
			"$(git merge-base HEAD main)..HEAD"
		]);
		assert_eq!(args_of("echo \"$(date; echo ')')\""), ["$(date; echo ')')"]);
		assert_eq!(args_of("git \\\n  status"), ["status"]);
	}

	#[test]
	fn options_flags_and_values_read_like_getopt() {
		let cmd = parse("ls -la --color=auto --sort time -- -weird").unwrap();
		assert!(cmd.flag(&["-l"]));
		assert!(cmd.flag(&["-a"]));
		assert!(cmd.flag(&["--color"]));
		assert!(!cmd.flag(&["-R", "--recursive"]));
		assert!(!cmd.flag(&["-w"]), "arguments after -- are not options");
		assert_eq!(cmd.value(&["--color"]), Some("auto"));
		assert_eq!(cmd.value(&["--sort"]), Some("time"));
		assert_eq!(cmd.positional().collect::<Vec<_>>(), ["time", "-weird"]);

		let cmd = parse("git log -n5 -n 3 --author=me").unwrap();
		assert_eq!(cmd.value(&["-n", "--max-count"]), Some("3"));
		assert_eq!(cmd.value(&["--author"]), Some("me"));
		assert!(!cmd.flag(&["-a"]), "a bundle holds letters only");
	}

	#[test]
	fn subcommands_skip_valued_global_options() {
		let valued = ["-C", "-c", "--git-dir"];
		let cmd = parse("git -C dir -c k=v --no-pager --git-dir=.git log --oneline -3").unwrap();
		assert_eq!(cmd.sub(&valued), Some("log"));
		assert_eq!(cmd.rest(&valued), ["--oneline", "-3"]);
		assert_eq!(cmd.sub(&[]), Some("dir"), "without `valued` the value reads as the subcommand");
		let bare = parse("git --version").unwrap();
		assert_eq!(bare.sub(&valued), None);
		assert!(bare.rest(&valued).is_empty());
	}

	#[test]
	fn pathname_globs_need_complete_unquoted_brackets() {
		let globs = |line: &str| {
			let cmd = parse(line).expect(line);
			cmd.globs
				.iter()
				.map(|&i| cmd.args[i].clone())
				.collect::<Vec<_>>()
		};
		assert_eq!(globs("ls [ab]"), ["[ab]"]);
		assert_eq!(globs("ls [!!] [!^] [^^]"), ["[!!]", "[!^]", "[^^]"]);
		assert_eq!(globs("ls foo[a-z]?*"), ["foo[a-z]?*"]);
		assert_eq!(globs(r"ls []ab] [!x] [[ab] [ab]["), ["[]ab]", "[!x]", "[[ab]", "[ab]["]);
		assert_eq!(globs(r"ls [a\]]"), ["[a]]"]);
		assert_eq!(globs(r#"ls [a"b"]"#), ["[ab]"]);
		for line in [
			"ls data[",
			"ls data[/archive]",
			"ls data['/']",
			r"ls data[\/]",
			"ls [ab",
			"ls []",
			"ls [!]",
			r"ls \[ab]",
			"ls '[ab]' \"[ab]\"",
			r"ls [ab\]",
			"ls [ab']'",
			"ls [ab\"]\"",
			r"ls $'[ab]'",
		] {
			assert!(globs(line).is_empty(), "{line:?} should not be a glob");
		}
		assert_eq!(args_of("ls [ab']' [ab\"]\""), ["[ab]", "[ab]"]);
		assert_eq!(globs("ls * ?"), ["*", "?"]);
		assert_eq!(globs(r"ls '*' \? '[ab]'"), Vec::<String>::new());
	}

	#[test]
	fn parameter_expansions_leave_the_arguments_unknown() {
		assert!(parse("command ls ${colorflag}").unwrap().expands);
		assert!(parse("ls \"$dir\"").unwrap().expands);
		assert!(parse("ls $HOME").unwrap().expands);
		assert!(!parse("ls '$x' \\$y").unwrap().expands);
		// Quoted or escaped, a `$` is text.
		assert_eq!(args("ls '$x' \\$y"), ("ls".to_owned(), vec!["$x".to_owned(), "$y".to_owned()]));
		assert_eq!(
			args("echo cost: $"),
			("echo".to_owned(), vec!["cost:".to_owned(), "$".to_owned()])
		);
	}

	#[test]
	fn words_are_tolerant_and_strip_glyphs() {
		assert_eq!(words("✳ Claude Code"), ["Claude", "Code"]);
		assert_eq!(words("sudo -E nano /etc/hosts"), ["nano", "/etc/hosts"]);
		assert_eq!(words("ls -la | wc"), ["ls", "-la"]);
		assert_eq!(words("git log 'unterminated"), ["git", "log", "unterminated"]);
		assert_eq!(
			program_name("RUST_LOG=debug /opt/homebrew/bin/lazygit"),
			Some("lazygit".to_owned())
		);
		assert_eq!(program_name("npx codex --full-auto"), Some("codex".to_owned()));
		assert_eq!(program_name("⠋ "), None);
		assert_eq!(words(r"C:\Windows\System32\pwsh.exe -NoLogo"), [
			r"C:\Windows\System32\pwsh.exe",
			"-NoLogo",
		]);
		assert_eq!(
			program_name(r"C:\Windows\System32\pwsh.exe -NoLogo"),
			Some("pwsh.exe".to_owned())
		);
		assert_eq!(
			program_name(r#""C:\Program Files\nodejs\node.exe" app.js"#),
			Some("node.exe".to_owned())
		);
	}
}

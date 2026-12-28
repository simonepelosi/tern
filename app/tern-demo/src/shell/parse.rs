//! The shell's language: a command line read into [`Step`]s.

use std::collections::BTreeMap;

/// Part of a word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Piece {
	/// Text; quoted text matches itself, other text may hold `*`, `?`, `[…]`,
	/// `{…}` and a leading `~`.
	Text {
		/// The text.
		text:   String,
		/// Whether it was quoted.
		quoted: bool,
	},
	/// `$NAME`, `${NAME}` and `${NAME:-word}`.
	Variable {
		/// The name, or one of `?`, `$`, `#`, `@`, `0`–`9`.
		name:   String,
		/// Whether it stands in double quotes.
		quoted: bool,
		/// What `${…}` does with it.
		change: Change,
	},
	/// `$(…)` or backquotes.
	Output {
		/// The command line inside.
		source: String,
		/// Whether it stands in double quotes.
		quoted: bool,
	},
	/// `$((…))`.
	Sum(String),
}

/// What `${NAME…}` does with a variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Change {
	/// Its value.
	None,
	/// `${#NAME}`: its length.
	Length,
	/// `${NAME:-word}`: the word when it is empty.
	Or(Word),
	/// `${NAME:=word}`: as `Or`, setting it.
	Set(Word),
	/// `${NAME:+word}`: the word unless it is empty.
	Then(Word),
}

/// A word: its pieces, which join.
pub(super) type Word = Vec<Piece>;

/// Where a redirection leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
	/// `< file`.
	Read(Word),
	/// `> file`.
	Write(Word),
	/// `>> file`.
	Append(Word),
	/// `2>&1`: where that output goes now.
	Same(u8),
	/// `<<END` and `<<< word`: text of the command line.
	Text(Word),
}

/// A redirection of input 0, output 1 or error output 2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Redirect {
	/// What is redirected.
	pub(super) from: u8,
	/// Where to.
	pub(super) to:   Target,
}

/// One command with its assignments and redirections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Command {
	/// `NAME=word` before the command.
	pub(super) sets:      Vec<(String, Word)>,
	/// The command and its arguments.
	pub(super) words:     Vec<Word>,
	/// Its redirections, in order.
	pub(super) redirects: Vec<Redirect>,
}

/// When a pipeline runs, after the one before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum When {
	/// Always (`;`).
	Always,
	/// When it succeeded (`&&`).
	Success,
	/// When it failed (`||`).
	Failure,
}

/// A pipeline of a command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Step {
	/// When it runs.
	pub(super) when:     When,
	/// Whether `!` turns its result around.
	pub(super) not:      bool,
	/// Its commands, each reading what the one before writes.
	pub(super) commands: Vec<Command>,
}

/// Why a command line cannot run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Problem {
	/// It goes on in the next line; the name is what zsh's second prompt
	/// calls the open part.
	Open(&'static str),
	/// It is wrong; the text is what zsh prints after its name.
	Wrong(String),
}

/// Words that start something this shell does not do.
const UNSUPPORTED: &[&str] = &[
	"for", "while", "until", "if", "case", "select", "repeat", "function", "{", "[[", "time",
	"coproc",
];

/// Reads the command line `source`, replacing `aliases`.
///
/// # Errors
/// When it is wrong or goes on.
pub(super) fn parse(
	source: &str,
	aliases: &BTreeMap<String, String>,
) -> Result<Vec<Step>, Problem> {
	let mut parser = Parser {
		source: source.chars().collect(),
		at: 0,
		aliases,
		replaced: Vec::new(),
		texts: Vec::new(),
	};
	parser.steps()
}

/// The command line with the alias it starts with replaced; `None` without
/// one.
pub(super) fn unalias(source: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
	let source = source.trim_start();
	let end = source
		.find(|c: char| c.is_whitespace() || ";|&<>()".contains(c))
		.unwrap_or(source.len());
	let value = aliases.get(&source[..end])?;
	Some(format!("{value}{}", &source[end..]))
}

/// A here-document whose text is still to be read.
struct Pending {
	/// The line that ends it.
	end:     String,
	/// Whether tabs before lines are dropped (`<<-`).
	tabs:    bool,
	/// Whether its text is taken as it stands.
	literal: bool,
	/// Step, command and redirection it belongs to.
	place:   usize,
}

/// Reads a command line.
struct Parser<'a> {
	/// The line, aliases replaced so far.
	source:   Vec<char>,
	/// The next character.
	at:       usize,
	/// The aliases.
	aliases:  &'a BTreeMap<String, String>,
	/// Aliases replaced, each until only so many characters are left.
	replaced: Vec<(String, usize)>,
	/// Texts of here-documents, by the number their redirections hold.
	texts:    Vec<Pending>,
}

impl Parser<'_> {
	/// The next character.
	fn peek(&self) -> Option<char> {
		self.source.get(self.at).copied()
	}

	/// The character `ahead` of the next.
	fn look(&self, ahead: usize) -> Option<char> {
		self.source.get(self.at + ahead).copied()
	}

	/// Takes `text` if it comes next.
	fn take(&mut self, text: &str) -> bool {
		let found = text
			.chars()
			.enumerate()
			.all(|(i, c)| self.look(i) == Some(c));
		if found {
			self.at += text.chars().count();
		}
		found
	}

	/// Skips blanks and escaped line ends.
	fn blanks(&mut self) {
		while self.take(" ") || self.take("\t") || self.take("\\\n") {}
	}

	/// zsh's words for something wrong at the next character.
	fn wrong(&self) -> Problem {
		let near: String = match self.peek() {
			None | Some('\n') => "\\n".to_owned(),
			Some(c) => {
				let doubled = self.look(1) == Some(c) && ";|&<>".contains(c);
				std::iter::repeat_n(c, if doubled { 2 } else { 1 }).collect()
			},
		};
		Problem::Wrong(format!("parse error near `{near}'"))
	}

	/// The whole line.
	fn steps(&mut self) -> Result<Vec<Step>, Problem> {
		let mut steps: Vec<Step> = Vec::new();
		let mut when = When::Always;
		loop {
			self.blanks();
			match self.peek() {
				Some('\n') => {
					self.at += 1;
					self.read_texts(&mut steps)?;
					continue;
				},
				Some('#') => {
					self.comment();
					continue;
				},
				None if when != When::Always => {
					return Err(Problem::Open(if when == When::Success {
						"cmdand"
					} else {
						"cmdor"
					}));
				},
				None => break,
				Some(_) => {},
			}
			steps.push(self.pipeline(when)?);
			when = When::Always;
			self.blanks();
			if self.take("&&") {
				when = When::Success;
			} else if self.take("||") {
				when = When::Failure;
			} else if self.peek() == Some('&') {
				return Err(Problem::Wrong(
					"the demo computer runs one command at a time, not in the background (&)".to_owned(),
				));
			} else if self.peek() == Some(';') && self.look(1) != Some(';') {
				self.at += 1;
			} else if !matches!(self.peek(), None | Some('\n' | '#')) {
				return Err(self.wrong());
			}
		}
		if self.texts.is_empty() {
			Ok(steps)
		} else {
			Err(Problem::Open("heredoc"))
		}
	}

	/// Skips a comment.
	fn comment(&mut self) {
		while !matches!(self.peek(), None | Some('\n')) {
			self.at += 1;
		}
	}

	/// Commands joined by `|`.
	fn pipeline(&mut self, when: When) -> Result<Step, Problem> {
		let mut not = false;
		while self.peek() == Some('!') && matches!(self.look(1), Some(' ' | '\t')) {
			not = !not;
			self.at += 1;
			self.blanks();
		}
		let mut commands = vec![self.command()?];
		loop {
			self.blanks();
			if self.peek() != Some('|') || self.look(1) == Some('|') {
				return Ok(Step { when, not, commands });
			}
			self.at += 1;
			let both = self.take("&");
			if both && let Some(command) = commands.last_mut() {
				command
					.redirects
					.push(Redirect { from: 2, to: Target::Same(1) });
			}
			self.blanks();
			while self.take("\n") {
				self.blanks();
			}
			if self.peek().is_none() {
				return Err(Problem::Open("pipe"));
			}
			commands.push(self.command()?);
		}
	}

	/// One command.
	fn command(&mut self) -> Result<Command, Problem> {
		let mut command = Command::default();
		loop {
			self.blanks();
			let start = self.at;
			match self.peek() {
				None | Some('\n' | ';' | '|' | '#') => break,
				Some('&') if self.look(1) == Some('>') => {
					self.at += 2;
					let append = self.take(">");
					let file = self.target()?;
					let to = if append {
						Target::Append(file)
					} else {
						Target::Write(file)
					};
					command.redirects.push(Redirect { from: 1, to });
					command
						.redirects
						.push(Redirect { from: 2, to: Target::Same(1) });
					continue;
				},
				Some('&') => break,
				Some('(') if command.words.is_empty() => {
					return Err(Problem::Wrong(
						"commands in parentheses are not on the demo computer".to_owned(),
					));
				},
				Some('(' | ')') => return Err(self.wrong()),
				Some(c @ '0'..='2') if matches!(self.look(1), Some('<' | '>')) => {
					self.at += 1;
					self.redirect(c as u8 - b'0', &mut command)?;
					continue;
				},
				Some('<') => {
					self.redirect(0, &mut command)?;
					continue;
				},
				Some('>') => {
					self.redirect(1, &mut command)?;
					continue;
				},
				Some(_) => {},
			}
			if command.words.is_empty() {
				if let Some(name) = self.assigned() {
					let word = if matches!(self.peek(), None | Some(' ' | '\t' | '\n' | ';' | '|' | '&'))
					{
						Word::new()
					} else {
						self.word()?
					};
					command.sets.push((name, word));
					continue;
				}
				if self.replace_alias() {
					continue;
				}
			}
			let word = self.word()?;
			if self.at == start {
				return Err(self.wrong());
			}
			if command.words.is_empty()
				&& let [Piece::Text { text, quoted: false }] = word.as_slice()
				&& UNSUPPORTED.contains(&text.as_str())
			{
				return Err(Problem::Wrong(format!("`{text}` is not on the demo computer")));
			}
			command.words.push(word);
		}
		if command == Command::default() {
			Err(self.wrong())
		} else {
			Ok(command)
		}
	}

	/// Takes `NAME=` if it comes next.
	fn assigned(&mut self) -> Option<String> {
		let name: String = self.source[self.at..]
			.iter()
			.take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
			.collect();
		if name.is_empty()
			|| name.starts_with(|c: char| c.is_ascii_digit())
			|| self.look(name.len()) != Some('=')
		{
			return None;
		}
		self.at += name.len() + 1;
		Some(name)
	}

	/// Replaces an alias if one comes next.
	fn replace_alias(&mut self) -> bool {
		let len = self.source[self.at..]
			.iter()
			.take_while(|c| !c.is_whitespace() && !";|&<>()'\"\\$`".contains(**c))
			.count();
		let end = self.at + len;
		if matches!(self.source.get(end), Some('\'' | '"' | '\\' | '$' | '`')) {
			return false;
		}
		let name: String = self.source[self.at..end].iter().collect();
		let left = self.source.len() - self.at;
		self.replaced.retain(|(_, until)| left > *until);
		if self.replaced.iter().any(|(done, _)| *done == name) {
			return false;
		}
		let Some(value) = self.aliases.get(&name) else {
			return false;
		};
		self.replaced.push((name, self.source.len() - end));
		self.source.splice(self.at..end, value.chars());
		true
	}

	/// The file name of a redirection.
	fn target(&mut self) -> Result<Word, Problem> {
		self.blanks();
		let start = self.at;
		let word = self.word()?;
		if self.at == start {
			Err(self.wrong())
		} else {
			Ok(word)
		}
	}

	/// A redirection of `from`, at its `<` or `>`.
	fn redirect(&mut self, from: u8, command: &mut Command) -> Result<(), Problem> {
		let to = if self.take("<<<") {
			let mut word = self.target()?;
			word.push(Piece::Text { text: "\n".to_owned(), quoted: true });
			Target::Text(word)
		} else if self.take("<<") {
			let tabs = self.take("-");
			let word = self.target()?;
			let literal = word
				.iter()
				.any(|piece| matches!(piece, Piece::Text { quoted: true, .. }));
			let end = word
				.iter()
				.filter_map(|piece| match piece {
					Piece::Text { text, .. } => Some(text.as_str()),
					_ => None,
				})
				.collect();
			let place = self.texts.len();
			self.texts.push(Pending { end, tabs, literal, place });
			// Its text follows after this line: see `read_texts`.
			Target::Text(vec![Piece::Sum(place.to_string())])
		} else if self.take("<") {
			Target::Read(self.target()?)
		} else if self.take(">>") {
			Target::Append(self.target()?)
		} else if self.take(">&") {
			match self.peek() {
				Some(c @ '0'..='2') => {
					self.at += 1;
					Target::Same(c as u8 - b'0')
				},
				_ => return Err(self.wrong()),
			}
		} else {
			self.at += 1;
			let _ = self.take("|");
			Target::Write(self.target()?)
		};
		command.redirects.push(Redirect { from, to });
		Ok(())
	}

	/// Reads the here-documents that start at this line into the commands
	/// that asked for them.
	fn read_texts(&mut self, steps: &mut [Step]) -> Result<(), Problem> {
		for pending in std::mem::take(&mut self.texts) {
			let mut text = String::new();
			loop {
				if self.at >= self.source.len() {
					return Err(Problem::Open("heredoc"));
				}
				let end = self.source[self.at..]
					.iter()
					.position(|&c| c == '\n')
					.map_or(self.source.len(), |len| self.at + len);
				let line: String = self.source[self.at..end].iter().collect();
				self.at = (end + 1).min(self.source.len());
				let line = if pending.tabs {
					line.trim_start_matches('\t')
				} else {
					&line
				};
				if line == pending.end {
					break;
				}
				text.push_str(line);
				text.push('\n');
			}
			let word = if pending.literal {
				vec![Piece::Text { text, quoted: true }]
			} else {
				let mut inner = Parser {
					source:   text.chars().collect(),
					at:       0,
					aliases:  self.aliases,
					replaced: Vec::new(),
					texts:    Vec::new(),
				};
				inner.double(None)?
			};
			let mark = vec![Piece::Sum(pending.place.to_string())];
			let target = steps
				.iter_mut()
				.flat_map(|step| &mut step.commands)
				.flat_map(|command| &mut command.redirects)
				.find_map(|redirect| match &mut redirect.to {
					Target::Text(text) if *text == mark => Some(text),
					_ => None,
				});
			if let Some(target) = target {
				*target = word;
			}
		}
		Ok(())
	}

	/// A word, empty when none comes next.
	fn word(&mut self) -> Result<Word, Problem> {
		let mut word = Word::new();
		let mut plain = String::new();
		let close = |plain: &mut String, word: &mut Word| {
			if !plain.is_empty() {
				word.push(Piece::Text { text: std::mem::take(plain), quoted: false });
			}
		};
		while let Some(c) = self.peek() {
			match c {
				_ if c.is_whitespace() || ";|&<>()".contains(c) => break,
				'\\' => {
					self.at += 1;
					match self.peek() {
						None => return Err(Problem::Open("")),
						Some('\n') => {},
						Some(c) => {
							close(&mut plain, &mut word);
							word.push(Piece::Text { text: c.to_string(), quoted: true });
						},
					}
					self.at += 1;
				},
				'\'' => {
					close(&mut plain, &mut word);
					self.at += 1;
					let start = self.at;
					while self.peek() != Some('\'') {
						if self.peek().is_none() {
							return Err(Problem::Open("quote"));
						}
						self.at += 1;
					}
					let text = self.source[start..self.at].iter().collect();
					self.at += 1;
					word.push(Piece::Text { text, quoted: true });
				},
				'"' => {
					close(&mut plain, &mut word);
					self.at += 1;
					let mut inside = self.double(Some('"'))?;
					if inside.is_empty() {
						inside.push(Piece::Text { text: String::new(), quoted: true });
					}
					word.append(&mut inside);
				},
				'$' if self.look(1) == Some('\'') => {
					close(&mut plain, &mut word);
					self.at += 2;
					let start = self.at;
					while self.peek() != Some('\'') {
						match self.peek() {
							None => return Err(Problem::Open("quote")),
							Some('\\') => self.at += 2,
							Some(_) => self.at += 1,
						}
					}
					let text: String = self.source[start..self.at].iter().collect();
					self.at += 1;
					word.push(Piece::Text { text: unescape(&text).0, quoted: true });
				},
				'$' | '`' => match self.dollar(false)? {
					Some(piece) => {
						close(&mut plain, &mut word);
						word.push(piece);
					},
					None => plain.push(c),
				},
				_ => {
					plain.push(c);
					self.at += 1;
				},
			}
		}
		close(&mut plain, &mut word);
		Ok(word)
	}

	/// The inside of double quotes up to `end`, or the rest without one.
	fn double(&mut self, end: Option<char>) -> Result<Word, Problem> {
		let mut word = Word::new();
		let mut text = String::new();
		loop {
			let Some(c) = self.peek() else {
				if end.is_some() {
					return Err(Problem::Open("dquote"));
				}
				break;
			};
			match c {
				_ if Some(c) == end => {
					self.at += 1;
					break;
				},
				'\\' => match self.look(1) {
					Some(next) if "$`\\".contains(next) || Some(next) == end => {
						text.push(next);
						self.at += 2;
					},
					Some('\n') => self.at += 2,
					_ => {
						text.push(c);
						self.at += 1;
					},
				},
				'$' | '`' => match self.dollar(true)? {
					Some(piece) => {
						if !text.is_empty() {
							word.push(Piece::Text { text: std::mem::take(&mut text), quoted: true });
						}
						word.push(piece);
					},
					None => text.push(c),
				},
				_ => {
					text.push(c);
					self.at += 1;
				},
			}
		}
		if !text.is_empty() {
			word.push(Piece::Text { text, quoted: true });
		}
		Ok(word)
	}

	/// What `$` or a backquote starts, passed over; `None` for a `$` that
	/// stands for itself.
	fn dollar(&mut self, quoted: bool) -> Result<Option<Piece>, Problem> {
		if self.take("`") {
			let mut source = String::new();
			loop {
				match self.peek() {
					None => return Err(Problem::Open("bquote")),
					Some('`') => break,
					Some('\\') if matches!(self.look(1), Some('`' | '\\' | '$')) => self.at += 1,
					Some(_) => {},
				}
				source.extend(self.peek());
				self.at += 1;
			}
			self.at += 1;
			return Ok(Some(Piece::Output { source, quoted }));
		}
		self.at += 1;
		if self.take("((") {
			let start = self.at;
			let mut depth = 0;
			loop {
				match self.peek() {
					None => return Err(Problem::Open("mathsubst")),
					Some('(') => depth += 1,
					Some(')') if depth == 0 && self.look(1) == Some(')') => break,
					Some(')') if depth == 0 => return Err(self.wrong()),
					Some(')') => depth -= 1,
					Some(_) => {},
				}
				self.at += 1;
			}
			let sum = self.source[start..self.at].iter().collect();
			self.at += 2;
			return Ok(Some(Piece::Sum(sum)));
		}
		if self.take("(") {
			let start = self.at;
			let mut depth = 0;
			loop {
				match self.peek() {
					None => return Err(Problem::Open("cmdsubst")),
					Some(')') if depth == 0 => break,
					Some(')') => depth -= 1,
					Some('(') => depth += 1,
					Some('\\') => self.at += 1,
					Some(quote @ ('\'' | '"')) => {
						self.at += 1;
						while self.peek() != Some(quote) {
							if self.peek().is_none() {
								return Err(Problem::Open("cmdsubst"));
							}
							self.at += 1 + usize::from(quote == '"' && self.peek() == Some('\\'));
						}
					},
					Some(_) => {},
				}
				self.at += 1;
			}
			let source = self.source[start..self.at].iter().collect();
			self.at += 1;
			return Ok(Some(Piece::Output { source, quoted }));
		}
		if self.take("{") {
			return self.braced(quoted).map(Some);
		}
		let name = self.name();
		Ok((!name.is_empty()).then_some(Piece::Variable { name, quoted, change: Change::None }))
	}

	/// The name of a variable, passed over; empty when none comes next.
	fn name(&mut self) -> String {
		let special = self
			.peek()
			.is_some_and(|c| "?$#@*!".contains(c) || c.is_ascii_digit());
		let len = if special {
			1
		} else {
			self.source[self.at..]
				.iter()
				.take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
				.count()
		};
		self.at += len;
		self.source[self.at - len..self.at].iter().collect()
	}

	/// The rest of `${…}`.
	fn braced(&mut self, quoted: bool) -> Result<Piece, Problem> {
		let bad = || Problem::Wrong("bad substitution".to_owned());
		let length = self.peek() == Some('#') && self.look(1) != Some('}') && self.take("#");
		let name = self.name();
		if name.is_empty() {
			return Err(bad());
		}
		if length {
			return if self.take("}") {
				Ok(Piece::Variable { name, quoted, change: Change::Length })
			} else {
				Err(bad())
			};
		}
		if self.take("}") {
			return Ok(Piece::Variable { name, quoted, change: Change::None });
		}
		let _ = self.take(":");
		let make = match self.peek() {
			Some('-') => Change::Or,
			Some('=') => Change::Set,
			Some('+') => Change::Then,
			_ => return Err(bad()),
		};
		self.at += 1;
		let word = self.double(Some('}'))?;
		Ok(Piece::Variable { name, quoted, change: make(word) })
	}
}

/// `text` with its backslash escapes (`\n`, `\t`, `\e`, `\x41`, `\033`,
/// `\u00e9`) replaced, and whether a `\c` cut it short.
pub(super) fn unescape(text: &str) -> (String, bool) {
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars().peekable();
	let number = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>, radix, most| {
		let mut value = None;
		for _ in 0..most {
			let Some(digit) = chars.peek().and_then(|c| c.to_digit(radix)) else {
				break;
			};
			chars.next();
			value = Some(value.unwrap_or(0) * radix + digit);
		}
		value.and_then(char::from_u32)
	};
	while let Some(c) = chars.next() {
		if c != '\\' {
			out.push(c);
			continue;
		}
		match chars.next() {
			Some('n') => out.push('\n'),
			Some('t') => out.push('\t'),
			Some('r') => out.push('\r'),
			Some('a') => out.push('\x07'),
			Some('b') => out.push('\x08'),
			Some('f') => out.push('\x0c'),
			Some('v') => out.push('\x0b'),
			Some('e' | 'E') => out.push('\x1b'),
			Some('c') => return (out, true),
			Some('0') => out.push(number(&mut chars, 8, 3).unwrap_or('\0')),
			Some('x') => out.extend(number(&mut chars, 16, 2)),
			Some('u') => out.extend(number(&mut chars, 16, 4)),
			Some('U') => out.extend(number(&mut chars, 16, 8)),
			Some(c @ ('\\' | '\'' | '"')) => out.push(c),
			Some(c) => out.extend(['\\', c]),
			None => out.push('\\'),
		}
	}
	(out, false)
}

/// `text` quoted so that the shell reads it back as one word.
pub(super) fn quote(text: &str) -> String {
	let plain = |c: char| c.is_alphanumeric() || "/._-+:,@%=".contains(c);
	if !text.is_empty() && text.chars().all(plain) {
		return text.to_owned();
	}
	format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn problem(source: &str) -> Problem {
		parse(source, &BTreeMap::new()).unwrap_err()
	}

	#[test]
	fn an_open_line_asks_for_more_and_a_wrong_one_does_not() {
		for (source, open) in [
			("echo 'a", "quote"),
			("echo \"a $(ls", "cmdsubst"),
			("echo \"a", "dquote"),
			("ls |", "pipe"),
			("ls &&", "cmdand"),
			("cat <<END\nx", "heredoc"),
			("ls \\", ""),
		] {
			assert_eq!(problem(source), Problem::Open(open), "{source}");
		}
		assert_eq!(problem("| ls"), Problem::Wrong("parse error near `|'".to_owned()));
		assert_eq!(problem("ls >"), Problem::Wrong("parse error near `\\n'".to_owned()));
		assert_eq!(problem("ls ;; ls"), Problem::Wrong("parse error near `;;'".to_owned()));
	}

	#[test]
	fn an_alias_of_itself_is_replaced_once() {
		let aliases = BTreeMap::from([("ls".to_owned(), "ls -a".to_owned())]);
		let steps = parse("ls x && 'ls'", &aliases).unwrap();
		assert_eq!(steps[0].commands[0].words.len(), 3);
		assert_eq!(steps[1].commands[0].words.len(), 1);
	}
}

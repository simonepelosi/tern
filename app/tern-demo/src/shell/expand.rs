//! Words into arguments: `~`, variables, `$(…)`, sums, `{a,b}` and patterns.

use std::sync::Arc;

use parking_lot::Mutex;

use super::{
	glob,
	io::{Halt, Sink},
	parse::{Change, Piece, Word},
	run::Runner,
	vfs::HOME,
};

/// Why words have no arguments.
#[derive(Debug)]
pub(super) enum Failed {
	/// What the shell prints after its name.
	Because(String),
	/// A command inside was stopped.
	Halt(Halt),
}

impl From<Halt> for Failed {
	fn from(halt: Halt) -> Self {
		Self::Halt(halt)
	}
}

/// An argument being put together.
#[derive(Default)]
struct Field {
	/// The argument if it is no pattern.
	text:       String,
	/// It as a pattern, quoted parts standing for themselves.
	pattern:    String,
	/// Whether an unquoted part holds a pattern.
	is_pattern: bool,
	/// Whether it stays an argument when it is empty.
	kept:       bool,
}

impl Field {
	/// Adds text that stands for itself.
	fn push(&mut self, text: &str) {
		self.text.push_str(text);
		self.pattern.push_str(&glob::literal(text));
	}
}

impl Runner<'_> {
	/// The arguments `words` give.
	///
	/// # Errors
	/// When a pattern matches nothing, a sum is wrong or a command inside is
	/// stopped.
	pub(super) fn arguments(&mut self, words: &[Word]) -> Result<Vec<String>, Failed> {
		let mut out = Vec::with_capacity(words.len());
		for word in words {
			let mut alternatives = Vec::new();
			braces(word.clone(), &mut alternatives);
			for word in &alternatives {
				for field in self.fields(word, true)? {
					if !field.kept && field.text.is_empty() {
						continue;
					}
					if !field.is_pattern {
						out.push(field.text);
						continue;
					}
					let files = glob::files(&self.state.vfs, &self.state.cwd, &field.pattern);
					if files.is_empty() {
						return Err(Failed::Because(format!("no matches found: {}", field.text)));
					}
					out.extend(files);
				}
			}
		}
		Ok(out)
	}

	/// The one string `word` gives, as an assignment or a redirection takes
	/// it.
	///
	/// # Errors
	/// As [`Runner::arguments`].
	pub(super) fn text(&mut self, word: &Word) -> Result<String, Failed> {
		let fields = self.fields(word, false)?;
		Ok(fields.into_iter().map(|field| field.text).collect())
	}

	/// The fields of `word`; `split` splits what commands print at blanks.
	fn fields(&mut self, word: &Word, split: bool) -> Result<Vec<Field>, Failed> {
		let mut done = Vec::new();
		let mut field = Field::default();
		for (i, piece) in word.iter().enumerate() {
			match piece {
				Piece::Text { text, quoted: true } => {
					field.kept = true;
					field.push(text);
				},
				Piece::Text { text, quoted: false } => {
					let mut rest = text.as_str();
					if i == 0
						&& let Some(after) = text.strip_prefix('~')
						&& (after.is_empty() || after.starts_with('/'))
					{
						field.push(HOME);
						rest = after;
					}
					field.text.push_str(rest);
					field.pattern.push_str(rest);
					field.is_pattern |= glob::is_pattern(rest);
				},
				Piece::Variable { name, quoted, change } => {
					field.kept |= quoted;
					let value = self.changed(name, change)?;
					field.push(&value);
				},
				Piece::Sum(sum) => {
					let value = self.sum(sum).map_err(Failed::Because)?;
					field.push(&value.to_string());
				},
				Piece::Output { source, quoted } => {
					let output = self.output(source)?;
					let output = output.trim_end_matches('\n');
					if *quoted || !split {
						field.kept |= quoted;
						field.push(output);
						continue;
					}
					if output.starts_with(char::is_whitespace) && !field.text.is_empty() {
						done.push(std::mem::take(&mut field));
					}
					let mut words = output.split_whitespace();
					if let Some(first) = words.next() {
						field.push(first);
					}
					for word in words {
						done.push(std::mem::take(&mut field));
						field.push(word);
					}
				},
			}
		}
		done.push(field);
		Ok(done)
	}

	/// The value of `name` as `change` changes it.
	fn changed(&mut self, name: &str, change: &Change) -> Result<String, Failed> {
		let value = self.state.value(name).unwrap_or_default();
		Ok(match change {
			Change::None => value,
			Change::Length => value.chars().count().to_string(),
			Change::Or(word) | Change::Set(word) if value.is_empty() => {
				let text = self.text(word)?;
				if matches!(change, Change::Set(_)) {
					self.state.set(name, &text);
				}
				text
			},
			Change::Then(word) if !value.is_empty() => self.text(word)?,
			Change::Then(_) => String::new(),
			Change::Or(_) | Change::Set(_) => value,
		})
	}

	/// What the command line `source` prints.
	fn output(&mut self, source: &str) -> Result<String, Failed> {
		let kept = Arc::new(Mutex::new(Vec::new()));
		// As in a shell of its own: what it changes ends with it.
		let mut state = self.state.clone();
		let mut inner = Runner {
			state:  &mut state,
			term:   self.term,
			cancel: self.cancel,
			err:    self.err.clone(),
		};
		self.state.code = inner.line(source, &Sink::Kept(Arc::clone(&kept)))?;
		let bytes = std::mem::take(&mut *kept.lock());
		Ok(String::from_utf8_lossy(&bytes).into_owned())
	}

	/// The value of the sum `text`, its variables taken first.
	fn sum(&self, text: &str) -> Result<i64, String> {
		let mut sum = Sum {
			text:   text.chars().filter(|c| !c.is_whitespace()).collect(),
			at:     0,
			runner: self,
		};
		let value = sum.level(0)?;
		if sum.at == sum.text.len() {
			Ok(value)
		} else {
			Err(format!("bad math expression: operator expected at `{}'", sum.rest()))
		}
	}
}

/// Reads a sum.
struct Sum<'a, 'r> {
	/// The sum without blanks.
	text:   Vec<char>,
	/// The next character.
	at:     usize,
	/// Has the variables.
	runner: &'a Runner<'r>,
}

impl Sum<'_, '_> {
	/// Operators from the loosest, by level.
	const LEVELS: &'static [&'static [&'static str]] =
		&[&["=="], &["<=", ">=", "<", ">"], &["+", "-"], &["*", "/", "%"]];

	/// What is left.
	fn rest(&self) -> String {
		self.text[self.at..].iter().collect()
	}

	/// A chain of the operators of `level`.
	fn level(&mut self, level: usize) -> Result<i64, String> {
		let Some(operators) = Self::LEVELS.get(level) else {
			return self.term();
		};
		let mut left = self.level(level + 1)?;
		loop {
			let rest = self.rest();
			let Some(operator) = operators.iter().find(|o| rest.starts_with(**o)) else {
				return Ok(left);
			};
			self.at += operator.len();
			let right = self.level(level + 1)?;
			left = match *operator {
				"==" => i64::from(left == right),
				"<=" => i64::from(left <= right),
				">=" => i64::from(left >= right),
				"<" => i64::from(left < right),
				">" => i64::from(left > right),
				"+" => left.wrapping_add(right),
				"-" => left.wrapping_sub(right),
				"*" => left.wrapping_mul(right),
				_ if right == 0 => return Err("division by zero".to_owned()),
				"/" => left.wrapping_div(right),
				_ => left.wrapping_rem(right),
			};
		}
	}

	/// A number, variable, sign or parentheses.
	fn term(&mut self) -> Result<i64, String> {
		let c = self.text.get(self.at).copied();
		match c {
			Some('-') => {
				self.at += 1;
				Ok(self.term()?.wrapping_neg())
			},
			Some('+') => {
				self.at += 1;
				self.term()
			},
			Some('(') => {
				self.at += 1;
				let value = self.level(0)?;
				if self.text.get(self.at) != Some(&')') {
					return Err("bad math expression: `)' expected".to_owned());
				}
				self.at += 1;
				Ok(value)
			},
			_ => {
				self.at += usize::from(c == Some('$'));
				let start = self.at;
				while self
					.text
					.get(self.at)
					.is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
				{
					self.at += 1;
				}
				let word: String = self.text[start..self.at].iter().collect();
				if word.is_empty() {
					return Err(format!("bad math expression: operand expected at `{}'", self.rest()));
				}
				if word.starts_with(|c: char| c.is_ascii_digit()) {
					return word
						.parse()
						.map_err(|_| format!("bad math expression: `{word}' is no number"));
				}
				Ok(self
					.runner
					.state
					.value(&word)
					.and_then(|value| value.parse().ok())
					.unwrap_or(0))
			},
		}
	}
}

/// Adds the words `word` gives with each `{a,b}` and `{1..9}` replaced.
fn braces(word: Word, out: &mut Vec<Word>) {
	for (i, piece) in word.iter().enumerate() {
		let Piece::Text { text, quoted: false } = piece else {
			continue;
		};
		for (open, _) in text.match_indices('{') {
			let Some((len, choices)) = choices(&text[open + 1..]) else {
				continue;
			};
			for choice in choices {
				let mut next = word[..i].to_vec();
				let text = format!("{}{choice}{}", &text[..open], &text[open + 1 + len..]);
				next.push(Piece::Text { text, quoted: false });
				next.extend_from_slice(&word[i + 1..]);
				braces(next, out);
			}
			return;
		}
	}
	out.push(word);
}

/// The choices of a brace whose inside starts `text`, and the length up to
/// after its `}`; `None` when it is no choice.
fn choices(text: &str) -> Option<(usize, Vec<String>)> {
	/// More numbers than a command line holds.
	const MOST: u64 = 10_000;
	let mut depth = 0;
	let mut start = 0;
	let mut choices = Vec::new();
	for (at, c) in text.char_indices() {
		match c {
			'{' => depth += 1,
			',' if depth == 0 => {
				choices.push(text[start..at].to_owned());
				start = at + 1;
			},
			'}' if depth > 0 => depth -= 1,
			'}' => {
				if !choices.is_empty() {
					choices.push(text[start..at].to_owned());
					return Some((at + 1, choices));
				}
				let (from, to) = text[..at].split_once("..")?;
				let (from, to): (i64, i64) = (from.parse().ok()?, to.parse().ok()?);
				if from.abs_diff(to) > MOST {
					return None;
				}
				let numbers = if from <= to {
					(from..=to).map(|n| n.to_string()).collect()
				} else {
					(to..=from).rev().map(|n| n.to_string()).collect()
				};
				return Some((at + 1, numbers));
			},
			_ => {},
		}
	}
	None
}

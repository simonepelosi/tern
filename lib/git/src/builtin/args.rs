//! Command-line arguments the way git's own commands read them.

use super::{Die, Res};

/// One argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg<'a> {
	/// `-x`, alone or in a cluster.
	Short(char),
	/// `--name` (any `=value` is taken by [`Args::value`]).
	Long(&'a str),
	/// An operand.
	Value(&'a str),
	/// The first `--`; everything after it is an operand.
	Dashes,
}

/// The arguments of a command, read front to back.
pub struct Args<'a> {
	args:    &'a [String],
	at:      usize,
	/// What is left of the last option: a cluster's further letters, or a
	/// long option's `=value`.
	rest:    Option<&'a str>,
	/// Whether `rest` is more letters rather than a value.
	letters: bool,
	/// No options from here (`--end-of-options`).
	plain:   bool,
	/// `--` was seen: only operands follow.
	dashed:  bool,
	/// The last option as typed, for errors.
	last:    &'a str,
}

impl<'a> Args<'a> {
	/// Reads `args`.
	pub const fn new(args: &'a [String]) -> Self {
		Self { args, at: 0, rest: None, letters: false, plain: false, dashed: false, last: "" }
	}

	/// The next argument.
	pub fn next(&mut self) -> Option<Arg<'a>> {
		if self.letters
			&& let Some(rest) = self.rest.take()
			&& let Some(letter) = rest.chars().next()
		{
			self.rest = Some(&rest[letter.len_utf8()..]).filter(|rest| !rest.is_empty());
			return Some(Arg::Short(letter));
		}
		self.rest = None;
		let arg = self.args.get(self.at)?.as_str();
		self.at += 1;
		if self.dashed {
			return Some(Arg::Value(arg));
		}
		if arg == "--" {
			self.dashed = true;
			return Some(Arg::Dashes);
		}
		if self.plain || arg == "-" || !arg.starts_with('-') {
			return Some(Arg::Value(arg));
		}
		if arg == "--end-of-options" {
			self.plain = true;
			return self.next();
		}
		self.last = arg;
		if let Some(long) = arg.strip_prefix("--") {
			self.letters = false;
			let (name, value) = match long.split_once('=') {
				Some((name, value)) => (name, Some(value)),
				None => (long, None),
			};
			self.rest = value;
			return Some(Arg::Long(name));
		}
		self.letters = true;
		self.rest = Some(&arg[1..]);
		self.next()
	}

	/// The value of the option just read: attached (`-n5`, `--max=5`) or the
	/// next argument.
	pub fn value(&mut self) -> Res<&'a str> {
		if let Some(value) = self.rest.take() {
			return Ok(value);
		}
		let value = self.args.get(self.at).ok_or_else(|| {
			let name = self.last.trim_start_matches('-');
			let kind = if self.last.starts_with("--") {
				"option"
			} else {
				"switch"
			};
			Die { code: 129, text: format!("error: {kind} `{name}' requires a value\n") }
		})?;
		self.at += 1;
		Ok(value)
	}

	/// The value attached to the option just read, if any.
	pub const fn attached(&mut self) -> Option<&'a str> {
		self.rest.take()
	}

	/// [`Self::value`] as a number.
	pub fn number(&mut self) -> Res<usize> {
		let name = self.last;
		let value = self.value()?;
		value.parse().map_err(|_| Die {
			code: 129,
			text: format!(
				"error: option `{}' expects a numerical value\n",
				name.trim_start_matches('-')
			),
		})
	}

	/// Whether `--` is among the arguments still to read.
	pub fn dashes_ahead(&self) -> bool {
		!self.dashed
			&& self.args[self.at.min(self.args.len())..]
				.iter()
				.any(|arg| arg == "--")
	}

	/// The refusal of the option just read.
	pub fn unknown(&self) -> Die {
		let text = if let Some(long) = self.last.strip_prefix("--") {
			format!("error: unknown option `{long}'\n")
		} else {
			format!("error: unknown switch `{}'\n", self.last.trim_start_matches('-'))
		};
		Die { code: 129, text }
	}

	/// The option just read is one this git leaves out: `why`.
	pub fn refused(&self, why: &str) -> Die {
		super::fatal(format_args!("{}: {why}", self.last))
	}
}

/// `text` split as git splits an alias: on blanks, with quotes and
/// backslashes; `None` when a quote stays open.
pub fn words(text: &str) -> Option<Vec<String>> {
	let mut words = Vec::new();
	let mut word: Option<String> = None;
	let mut quote = None;
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		match (quote, c) {
			(Some(q), c) if c == q => quote = None,
			(None, '\'' | '"') => {
				quote = Some(c);
				word.get_or_insert_default();
			},
			(None | Some('"'), '\\') => word.get_or_insert_default().push(chars.next()?),
			(None, c) if c.is_ascii_whitespace() => words.extend(word.take()),
			(_, c) => word.get_or_insert_default().push(c),
		}
	}
	words.extend(word);
	quote.is_none().then_some(words)
}

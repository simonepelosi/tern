//! `sed`.

use std::fs;

use regex::{Regex, RegexBuilder};

use super::{Cx, Feed, USAGE, grep::basic};
use crate::shell::io::Done;

/// Which line a command is for.
#[derive(Debug)]
enum Address {
	/// By number, from 1.
	Line(usize),
	/// The last.
	Last,
	/// One that matches.
	Match(Regex),
}

/// What a command does.
#[derive(Debug)]
enum Action {
	/// `s`.
	Replace {
		/// What to replace.
		pattern: Regex,
		/// What with, `&` and `\1` not filled in.
		text:    String,
		/// From which match on.
		from:    usize,
		/// Every match from there.
		all:     bool,
		/// Whether to print the line when something was replaced.
		print:   bool,
	},
	/// `p`.
	Print,
	/// `d`.
	Delete,
	/// `q`.
	Quit,
	/// `=`.
	Number,
}

/// A command.
#[derive(Debug)]
struct Step {
	/// The line, or the first of a range.
	from:   Option<Address>,
	/// The last of a range.
	to:     Option<Address>,
	/// Whether `!` turns the lines around.
	not:    bool,
	/// What it does.
	action: Action,
	/// Whether the range is open.
	open:   bool,
}

/// Reads a script.
struct Reader<'a> {
	/// What is left of it.
	rest:     &'a str,
	/// Whether patterns are extended (`-E`).
	extended: bool,
}

impl Reader<'_> {
	/// Takes the next character if `wanted` has it.
	fn take(&mut self, wanted: impl Fn(char) -> bool) -> Option<char> {
		let c = self.rest.chars().next().filter(|c| wanted(*c))?;
		self.rest = &self.rest[c.len_utf8()..];
		Some(c)
	}

	/// The text up to an unescaped `end`, which is passed over.
	fn until(&mut self, end: char) -> Option<String> {
		let mut out = String::new();
		while let Some(c) = self.take(|_| true) {
			if c == end {
				return Some(out);
			}
			out.push(c);
			if c == '\\' {
				let next = self.take(|_| true)?;
				if next == end {
					out.pop();
				}
				out.push(next);
			}
		}
		None
	}

	/// `source` as a pattern.
	fn pattern(&self, source: &str, any_case: bool) -> Result<Regex, String> {
		let source = if self.extended {
			source.to_owned()
		} else {
			basic(source)
		};
		RegexBuilder::new(&source)
			.case_insensitive(any_case)
			.build()
			.map_err(|_| format!("RE error: `{source}' is no pattern this computer knows"))
	}

	/// A number.
	fn number(&mut self) -> Option<usize> {
		let end = self
			.rest
			.find(|c: char| !c.is_ascii_digit())
			.unwrap_or(self.rest.len());
		let (digits, rest) = self.rest.split_at(end);
		self.rest = rest;
		digits.parse().ok()
	}

	/// An address, if one comes next.
	fn address(&mut self) -> Result<Option<Address>, String> {
		if self.take(|c| c == '$').is_some() {
			return Ok(Some(Address::Last));
		}
		if self.take(|c| c == '/').is_some() {
			let source = self.until('/').ok_or("unterminated regular expression")?;
			return Ok(Some(Address::Match(self.pattern(&source, false)?)));
		}
		Ok(self.number().map(Address::Line))
	}

	/// Every command.
	fn steps(&mut self) -> Result<Vec<Step>, String> {
		let mut steps = Vec::new();
		loop {
			while self.take(|c| c.is_whitespace() || c == ';').is_some() {}
			if self.rest.is_empty() {
				return Ok(steps);
			}
			let from = self.address()?;
			let to = if from.is_some() && self.take(|c| c == ',').is_some() {
				Some(self.address()?.ok_or("expected an address after ,")?)
			} else {
				None
			};
			while self.take(|c| c == ' ').is_some() {}
			let not = self.take(|c| c == '!').is_some();
			let action = match self.take(|_| true) {
				Some('s') => self.replace()?,
				Some('p') => Action::Print,
				Some('d') => Action::Delete,
				Some('q') => Action::Quit,
				Some('=') => Action::Number,
				Some(c) => {
					return Err(format!("`{c}' is not on the demo computer; s, p, d, q and = are"));
				},
				None => return Err("command expected".to_owned()),
			};
			while self.take(|c| c == ' ').is_some() {}
			if !self.rest.is_empty() && !self.rest.starts_with([';', '\n']) {
				return Err(format!("extra characters at the end of a command: {}", self.rest));
			}
			steps.push(Step { from, to, not, action, open: false });
		}
	}

	/// The rest of an `s` command.
	fn replace(&mut self) -> Result<Action, String> {
		const OPEN: &str = "unterminated substitute pattern";
		let end = self.take(|c| !c.is_whitespace() && c != '\\').ok_or(OPEN)?;
		let source = self.until(end).ok_or(OPEN)?;
		let text = self
			.until(end)
			.ok_or("unterminated substitute replacement")?;
		let (mut from, mut all, mut print, mut any_case) = (1, false, false, false);
		loop {
			if self.rest.starts_with(|c: char| c.is_ascii_digit()) {
				from = self.number().unwrap_or(1).max(1);
			}
			match self.take(|c| matches!(c, 'g' | 'p' | 'i' | 'I')) {
				Some('g') => all = true,
				Some('p') => print = true,
				Some(_) => any_case = true,
				None => break,
			}
		}
		Ok(Action::Replace { pattern: self.pattern(&source, any_case)?, text, from, all, print })
	}
}

/// `text` for a match: `&` and `\0` are all of it, `\1` its first group.
fn filled(text: &str, found: &regex::Captures<'_>) -> String {
	let mut out = String::new();
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		match c {
			'&' => out.push_str(&found[0]),
			'\\' => match chars.next() {
				Some(c) if c.is_ascii_digit() => {
					let group = c as usize - '0' as usize;
					out.push_str(found.get(group).map_or("", |group| group.as_str()));
				},
				Some('n') => out.push('\n'),
				Some('t') => out.push('\t'),
				c => out.extend(c),
			},
			_ => out.push(c),
		}
	}
	out
}

/// `line` with matches of `pattern` replaced, `None` when there are none.
fn replaced(line: &str, pattern: &Regex, text: &str, from: usize, all: bool) -> Option<String> {
	let mut out = String::new();
	let mut at = 0;
	let mut hit = false;
	for (i, found) in pattern.captures_iter(line).enumerate() {
		let Some(whole) = found.get(0).filter(|_| i + 1 >= from) else {
			continue;
		};
		hit = true;
		out.push_str(&line[at..whole.start()]);
		out.push_str(&filled(text, &found));
		at = whole.end();
		if !all {
			break;
		}
	}
	hit.then(|| out + &line[at..])
}

impl Address {
	/// Whether this is line `number`, the last if `last`.
	fn is(&self, line: &str, number: usize, last: bool) -> bool {
		match self {
			Self::Line(wanted) => *wanted == number,
			Self::Last => last,
			Self::Match(pattern) => pattern.is_match(line),
		}
	}
}

impl Step {
	/// Whether it is for this line.
	fn applies(&mut self, line: &str, number: usize, last: bool) -> bool {
		let within = match (&self.from, &self.to) {
			(None, _) => true,
			(Some(from), None) => from.is(line, number, last),
			(Some(_), Some(to)) if self.open => {
				self.open = match to {
					Address::Line(end) => number < *end,
					to => !to.is(line, number, last),
				};
				true
			},
			(Some(from), Some(to)) => {
				let starts = from.is(line, number, last);
				self.open = starts && !matches!(to, Address::Line(end) if *end <= number);
				starts
			},
		};
		within != self.not
	}
}

/// Runs `steps` on a line; adds what they print to `out`. Whether to stop.
fn apply(
	steps: &mut [Step],
	mut line: String,
	number: usize,
	last: bool,
	quiet: bool,
	out: &mut String,
) -> bool {
	let mut stops = false;
	for step in steps {
		if !step.applies(&line, number, last) {
			continue;
		}
		match &step.action {
			Action::Replace { pattern, text, from, all, print } => {
				if let Some(new) = replaced(&line, pattern, text, *from, *all) {
					line = new;
					if *print {
						out.push_str(&line);
						out.push('\n');
					}
				}
			},
			Action::Print => {
				out.push_str(&line);
				out.push('\n');
			},
			Action::Delete => return false,
			Action::Number => out.push_str(&format!("{number}\n")),
			Action::Quit => {
				stops = true;
				break;
			},
		}
	}
	if !quiet {
		out.push_str(&line);
		out.push('\n');
	}
	stops
}

pub(super) fn sed(cx: &mut Cx<'_>) -> Done {
	let mut args = cx.args.to_vec();
	// `-i ''` (macOS), `-i` (GNU) or `-i.bak`: `options` knows no option
	// whose value may be missing.
	let mut in_place = None;
	if let Some(at) = args.iter().position(|arg| arg.starts_with("-i")) {
		let suffix = args.remove(at)[2..].to_owned();
		if suffix.is_empty() && args.get(at).is_some_and(String::is_empty) {
			args.remove(at);
		}
		in_place = Some(suffix);
	}
	let Some(mut options) = cx.options_of(&args, "Enru", "e", &[("quiet", 'n')])? else {
		return Ok(USAGE);
	};
	let mut script: String = options.values('e').flat_map(|part| [part, "\n"]).collect();
	if script.is_empty() {
		if options.rest.is_empty() {
			return cx.misused("a script is missing");
		}
		script = options.rest.remove(0);
	}
	let extended = options.has('E') || options.has('r');
	let read = || Reader { rest: &script, extended }.steps();
	let mut steps = match read() {
		Ok(steps) => steps,
		Err(problem) => return cx.fail(&problem),
	};
	let quiet = options.has('n');
	if let Some(suffix) = in_place {
		if options.rest.is_empty() {
			return cx.fail("-i may not be used with stdin");
		}
		let mut code = 0;
		for name in &options.rest {
			let edited = cx.path(name).and_then(|path| {
				let text = super::read_file(&path)?;
				let text = String::from_utf8(text).map_err(|_| {
					std::io::Error::new(std::io::ErrorKind::InvalidData, "Not a text file")
				})?;
				Ok((path, text))
			});
			let (path, text) = match edited {
				Ok(edited) => edited,
				Err(error) => {
					code = cx.trouble(name, &error)?;
					continue;
				},
			};
			// Each file is read by a script that starts over.
			let mut steps = read().unwrap_or_default();
			let mut out = String::with_capacity(text.len());
			let count = text.lines().count();
			for (i, line) in text.lines().enumerate() {
				if apply(&mut steps, line.to_owned(), i + 1, i + 1 == count, quiet, &mut out) {
					out.extend(text.lines().skip(i + 1).flat_map(|line| [line, "\n"]));
					break;
				}
			}
			if !text.ends_with('\n') && out.ends_with('\n') {
				out.pop();
			}
			let kept = if suffix.is_empty() {
				Ok(())
			} else {
				cx.path(&format!("{name}{suffix}"))
					.and_then(|kept| fs::write(kept, &text))
			};
			if let Err(error) = kept.and_then(|()| fs::write(path, out)) {
				code = cx.trouble(name, &error)?;
			}
		}
		return Ok(code);
	}
	let mut feed = Feed::new(options.rest);
	let mut number = 0;
	// One line ahead, to know the last.
	let mut next = feed.text(cx)?;
	while let Some(line) = next {
		next = feed.text(cx)?;
		number += 1;
		let mut out = String::new();
		let stops = apply(&mut steps, line, number, next.is_none(), quiet, &mut out);
		cx.io.write(out.as_bytes())?;
		if stops {
			break;
		}
	}
	Ok(feed.code())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn run(script: &str, quiet: bool, text: &str) -> String {
		let mut steps = Reader { rest: script, extended: false }.steps().unwrap();
		let mut out = String::new();
		let count = text.lines().count();
		for (i, line) in text.lines().enumerate() {
			if apply(&mut steps, line.to_owned(), i + 1, i + 1 == count, quiet, &mut out) {
				break;
			}
		}
		out
	}

	#[test]
	fn scripts_change_the_lines_they_name() {
		assert_eq!(run("s/a/b/", false, "aa\na"), "ba\nb\n");
		assert_eq!(run("s/a/b/2g", false, "aaa"), "abb\n");
		assert_eq!(run(r"s|\(x\)/\(y\)|\2-\1 &|", false, "x/y"), "y-x x/y\n");
		assert_eq!(run("s/A/[&]/gI", false, "aA"), "[a][A]\n");
		assert_eq!(run("2,/c/d", false, "a\nb\nc\nd"), "a\nd\n");
		assert_eq!(run("$!d;s/$/!/", false, "a\nb"), "b!\n");
		assert_eq!(run("/b/p", true, "a\nb"), "b\n");
		assert_eq!(run("2q", false, "a\nb\nc"), "a\nb\n");
	}
}

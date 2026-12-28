//! `grep` and `rg`.

use std::{collections::VecDeque, path::Path};

use regex::bytes::{Regex, RegexBuilder};

use super::{Cx, Feed, Options, USAGE, walk::entries};
use crate::shell::{glob::wild, io::Done};

/// Exit code of a search that could not be done.
const FAILED: i32 = 2;

/// What a search prints and how.
struct Search {
	/// What a line must match.
	pattern:  Regex,
	/// Lines that do not match instead.
	invert:   bool,
	/// Only how many lines match.
	count:    bool,
	/// Only the names of files that match.
	list:     bool,
	/// Only the names of files that do not.
	list_not: bool,
	/// Only what matched.
	only:     bool,
	/// Nothing.
	quiet:    bool,
	/// Line numbers.
	numbers:  bool,
	/// The file's name before each line.
	names:    bool,
	/// The file's name above its lines instead.
	heading:  bool,
	/// Colors.
	color:    bool,
	/// Lines shown before a match.
	before:   usize,
	/// Lines shown after a match.
	after:    usize,
	/// Matching lines after which a file is left.
	most:     usize,
	/// A file showed something already.
	started:  bool,
	/// Names below the directory searched go without its `./`: it was not
	/// named.
	bare:     bool,
	/// Something matched.
	found:    bool,
	/// A file could not be read.
	failed:   bool,
}

/// `pattern` as grep writes basic patterns, in the syntax of the regex
/// crate: there `\(`, `\{`, `\|`, `\+` and `\?` are special and the bare
/// characters are not.
pub(super) fn basic(pattern: &str) -> String {
	let mut out = String::with_capacity(pattern.len());
	let mut chars = pattern.chars().peekable();
	let mut start = true;
	while let Some(c) = chars.next() {
		match c {
			'\\' => match chars.next() {
				Some(c @ ('(' | ')' | '{' | '}' | '|' | '+' | '?')) => {
					out.push(c);
					start = matches!(c, '(' | '|');
					continue;
				},
				Some(c) => out.extend(['\\', c]),
				None => out.push_str("\\\\"),
			},
			'(' | ')' | '{' | '}' | '|' | '+' | '?' => out.extend(['\\', c]),
			// A star that repeats nothing is a star.
			'*' if start => out.push_str("\\*"),
			'[' => {
				out.push('[');
				if chars.peek() == Some(&'^') {
					out.extend(chars.next());
				}
				// `]` first in a set belongs to it; `[` in one is itself.
				if chars.peek() == Some(&']') {
					chars.next();
					out.push_str("\\]");
				}
				while let Some(c) = chars.next() {
					match c {
						']' => {
							out.push(']');
							break;
						},
						'[' if chars.peek() == Some(&':') => {
							out.push('[');
							for c in chars.by_ref() {
								out.push(c);
								if c == ']' {
									break;
								}
							}
						},
						'[' | '\\' => out.extend(['\\', c]),
						c => out.push(c),
					}
				}
			},
			_ => out.push(c),
		}
		start = c == '^' && start;
	}
	out
}

/// Which of a pattern's syntaxes to read it in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
	/// `grep`.
	Basic,
	/// `grep -E` and `rg`.
	Extended,
	/// `-F`.
	Plain,
}

/// The patterns `sources` as one, or what is wrong with them.
fn compile(sources: &[&str], syntax: Syntax, options: &Options) -> Result<Regex, String> {
	let sources: Vec<String> = sources
		.iter()
		.flat_map(|source| source.split('\n'))
		.map(|source| match syntax {
			Syntax::Basic => basic(source),
			Syntax::Extended => source.to_owned(),
			Syntax::Plain => regex::escape(source),
		})
		.collect();
	let any_case = options.has('i')
		|| options.has('S')
			&& !sources
				.iter()
				.any(|source| source.contains(char::is_uppercase));
	let mut source = sources.join("|");
	if options.has('x') {
		source = format!("^(?:{source})$");
	} else if options.has('w') {
		source = format!(r"\b(?:{source})\b");
	}
	RegexBuilder::new(&source)
		.case_insensitive(any_case)
		.build()
		.map_err(|error| match error {
			regex::Error::Syntax(text) => {
				let last = text.lines().last().unwrap_or_default();
				last.trim_start_matches("error: ").to_owned()
			},
			error => error.to_string(),
		})
}

impl Search {
	/// Searches the current file of `feed`, shown as `name`.
	fn file(&mut self, cx: &mut Cx<'_>, feed: &mut Feed, name: &str) -> Done<()> {
		let mut kept: VecDeque<(usize, Vec<u8>)> = VecDeque::new();
		let (mut matches, mut shown, mut left, mut number) = (0, 0, 0, 0);
		let mut binary = false;
		while let Some(mut line) = feed.line(cx)? {
			number += 1;
			if line.last() == Some(&b'\n') {
				line.pop();
			}
			binary |= line.contains(&0);
			if self.pattern.is_match(&line) == self.invert {
				if left > 0 {
					left -= 1;
					shown = number;
					self.print(cx, name, number, &line, false)?;
				} else if self.before > 0 {
					if kept.len() == self.before {
						kept.pop_front();
					}
					kept.push_back((number, line));
				}
				continue;
			}
			matches += 1;
			self.found = true;
			if self.quiet || self.list || self.list_not {
				break;
			}
			if !self.count {
				if binary {
					write!(cx.io, "Binary file {name} matches\n")?;
					self.started = true;
					return Ok(());
				}
				if matches == 1 && self.heading {
					if self.started {
						cx.io.write(b"\n")?;
					}
					let title = self.painted(name, "35");
					write!(cx.io, "{title}\n")?;
				} else if self.before + self.after > 0
					&& (shown > 0 || (self.started && !self.heading))
					&& kept.front().map_or(number, |(number, _)| *number) > shown + 1
				{
					cx.io.write(b"--\n")?;
				}
				self.started = true;
				for (number, line) in std::mem::take(&mut kept) {
					self.print(cx, name, number, &line, false)?;
				}
				self.print(cx, name, number, &line, true)?;
				shown = number;
				left = self.after;
			}
			if matches >= self.most {
				break;
			}
		}
		if self.count && (matches > 0 || !self.heading) {
			let name = if self.names {
				format!("{}:", self.painted(name, "35"))
			} else {
				String::new()
			};
			write!(cx.io, "{name}{matches}\n")?;
		}
		if self.list && matches > 0 || self.list_not && matches == 0 {
			let name = self.painted(name, "35");
			write!(cx.io, "{name}\n")?;
		}
		Ok(())
	}

	/// `text` in the color `code`, if colors are wanted.
	fn painted(&self, text: &str, code: &str) -> String {
		if self.color {
			format!("\x1b[{code}m{text}\x1b[0m")
		} else {
			text.to_owned()
		}
	}

	/// Prints a line: one that `matched`, or one around it.
	fn print(
		&self,
		cx: &mut Cx<'_>,
		name: &str,
		number: usize,
		line: &[u8],
		matched: bool,
	) -> Done<()> {
		let sign = if matched { ':' } else { '-' };
		let mut head = String::new();
		if self.names && !self.heading {
			head = format!("{}{sign}", self.painted(name, "35"));
		}
		if self.numbers {
			head = format!("{head}{}{sign}", self.painted(&number.to_string(), "32"));
		}
		if self.only && matched && !self.invert {
			for found in self
				.pattern
				.find_iter(line)
				.filter(|found| !found.is_empty())
			{
				cx.io.write(head.as_bytes())?;
				let text = self.painted(&String::from_utf8_lossy(found.as_bytes()), "1;31");
				write!(cx.io, "{text}\n")?;
			}
			return Ok(());
		}
		if self.only {
			return Ok(());
		}
		cx.io.write(head.as_bytes())?;
		let mut at = 0;
		if self.color && matched && !self.invert {
			for found in self
				.pattern
				.find_iter(line)
				.filter(|found| !found.is_empty())
			{
				cx.io.write(&line[at..found.start()])?;
				cx.io.write(b"\x1b[1;31m")?;
				cx.io.write(found.as_bytes())?;
				cx.io.write(b"\x1b[0m")?;
				at = found.end();
			}
		}
		cx.io.write(&line[at..])?;
		cx.io.write(b"\n")
	}

	/// Searches the file `name` names, or all below it.
	fn tree(&mut self, cx: &mut Cx<'_>, name: &str, wanted: &dyn Fn(&str) -> bool) -> Done<()> {
		let path = match cx.path(name).and_then(|path| Ok((path.metadata()?, path))) {
			Ok((meta, path)) => {
				if !meta.is_dir() {
					return self.one(cx, name, name);
				}
				path
			},
			Err(error) => {
				self.failed = true;
				cx.trouble(name, &error)?;
				return Ok(());
			},
		};
		self.dir(cx, &path, name, wanted)
	}

	/// Searches every file in the directory at `path`, called `name`.
	fn dir(
		&mut self,
		cx: &mut Cx<'_>,
		path: &Path,
		name: &str,
		wanted: &dyn Fn(&str) -> bool,
	) -> Done<()> {
		for (leaf, path) in entries(path) {
			cx.io.look()?;
			let name = format!("{}/{leaf}", name.trim_end_matches('/'));
			if path.is_symlink() {
				continue;
			}
			if path.is_dir() {
				// A directory left out by name alone.
				if wanted(&format!("{leaf}/")) {
					self.dir(cx, &path, &name, wanted)?;
				}
			} else if wanted(&leaf) {
				let shown = if self.bare {
					name.strip_prefix("./").unwrap_or(&name)
				} else {
					&name
				};
				self.one(cx, &name, shown)?;
			}
		}
		Ok(())
	}

	/// Searches the one file `name`, shown as `shown`.
	fn one(&mut self, cx: &mut Cx<'_>, name: &str, shown: &str) -> Done<()> {
		let mut feed = Feed::new(vec![name.to_owned()]);
		if feed.next_file(cx)? {
			self.file(cx, &mut feed, shown)?;
		}
		self.failed |= feed.failed;
		Ok(())
	}

	/// The exit code.
	const fn code(&self) -> i32 {
		if self.found {
			0
		} else if self.failed {
			FAILED
		} else {
			1
		}
	}
}

/// The numbers of `-A`, `-B`, `-C` and `-m`; `None` when one is no number,
/// which the user was told.
fn counts(cx: &mut Cx<'_>, options: &Options) -> Done<Option<[Option<usize>; 4]>> {
	let mut counts = [None; 4];
	for (count, flag) in counts.iter_mut().zip(['B', 'A', 'C', 'm']) {
		if let Some(value) = options.value(flag) {
			let Ok(value) = value.parse() else {
				cx.fail(&format!("{value}: invalid number"))?;
				return Ok(None);
			};
			*count = Some(value);
		}
	}
	Ok(Some(counts))
}

/// Whether `leaf` is a file `globs` want: one that matches any, if there are
/// any, and none that starts with `!`. A directory's name ends in `/`.
fn is_wanted(globs: &[&str], leaf: &str) -> bool {
	let dir = leaf.ends_with('/');
	let name = leaf.trim_end_matches('/');
	let out = globs
		.iter()
		.filter_map(|glob| glob.strip_prefix('!'))
		.any(|glob| wild(glob.trim_end_matches("/**").trim_end_matches('/'), name));
	let mut only = globs
		.iter()
		.filter(|glob| !glob.starts_with('!'))
		.peekable();
	!out && (dir || only.peek().is_none() || only.any(|glob| wild(glob, name)))
}

pub(super) fn grep(cx: &mut Cx<'_>) -> Done {
	let long = [
		("ignore-case", 'i'),
		("recursive", 'r'),
		("line-number", 'n'),
		("invert-match", 'v'),
		("count", 'c'),
		("files-with-matches", 'l'),
		("only-matching", 'o'),
		("word-regexp", 'w'),
		("extended-regexp", 'E'),
		("fixed-strings", 'F'),
		("quiet", 'q'),
		("color", 'K'),
		("colour", 'K'),
		("include", 'I'),
		("exclude", 'X'),
		("exclude-dir", 'X'),
	];
	let Some(mut options) = cx.options("EFGHLKPRchilnoqrsvwx", "ABCeImX", &long)? else {
		return Ok(FAILED);
	};
	let Some([before, after, around, most]) = counts(cx, &options)? else {
		return Ok(FAILED);
	};
	let sources: Vec<String> = if options.value('e').is_some() {
		options.values('e').map(str::to_owned).collect()
	} else if options.rest.is_empty() {
		return cx.misused("a pattern is missing");
	} else {
		vec![options.rest.remove(0)]
	};
	let syntax = if options.has('F') {
		Syntax::Plain
	} else if options.has('E') || options.has('P') {
		Syntax::Extended
	} else {
		Syntax::Basic
	};
	let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
	let pattern = match compile(&sources, syntax, &options) {
		Ok(pattern) => pattern,
		Err(problem) => {
			cx.fail(&problem)?;
			return Ok(FAILED);
		},
	};
	let deep = options.has('r') || options.has('R');
	let mut search = Search {
		pattern,
		invert: options.has('v'),
		count: options.has('c'),
		list: options.has('l'),
		list_not: options.has('L'),
		only: options.has('o'),
		quiet: options.has('q'),
		numbers: options.has('n'),
		names: options.has('H') || (deep || options.rest.len() > 1) && !options.has('h'),
		heading: false,
		color: cx.io.is_screen(),
		before: before.or(around).unwrap_or(0),
		after: after.or(around).unwrap_or(0),
		most: most.unwrap_or(usize::MAX),
		started: false,
		bare: false,
		found: false,
		failed: false,
	};
	if deep {
		search.bare = options.rest.is_empty();
		if search.bare {
			options.rest.push(".".to_owned());
		}
		let out: Vec<String> = options.values('X').map(|glob| format!("!{glob}")).collect();
		let globs: Vec<&str> = options
			.values('I')
			.chain(out.iter().map(String::as_str))
			.collect();
		for name in &options.rest {
			search.tree(cx, name, &|leaf| is_wanted(&globs, leaf))?;
		}
		return Ok(search.code());
	}
	let mut feed = Feed::new(options.rest);
	while feed.next_file(cx)? {
		let name = if feed.name == "-" {
			"(standard input)".to_owned()
		} else {
			feed.name.clone()
		};
		search.file(cx, &mut feed, &name)?;
	}
	search.failed |= feed.failed;
	Ok(search.code())
}

pub(super) fn rg(cx: &mut Cx<'_>) -> Done {
	let long = [
		("ignore-case", 'i'),
		("smart-case", 'S'),
		("fixed-strings", 'F'),
		("line-number", 'n'),
		("no-line-number", 'N'),
		("invert-match", 'v'),
		("count", 'c'),
		("files-with-matches", 'l'),
		("only-matching", 'o'),
		("word-regexp", 'w'),
		("quiet", 'q'),
		("glob", 'g'),
		("hidden", '.'),
		("files", 'f'),
		("no-heading", 'H'),
	];
	let Some(mut options) = cx.options("FHNScilnoqvwx.f", "ABCegm", &long)? else {
		return Ok(USAGE);
	};
	let Some([before, after, around, most]) = counts(cx, &options)? else {
		return Ok(FAILED);
	};
	let mut sources: Vec<String> = options.values('e').map(str::to_owned).collect();
	if sources.is_empty() && !options.has('f') {
		if options.rest.is_empty() {
			return cx.misused("a pattern is missing");
		}
		sources.push(options.rest.remove(0));
	}
	let syntax = if options.has('F') {
		Syntax::Plain
	} else {
		Syntax::Extended
	};
	let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
	let pattern = match compile(&sources, syntax, &options) {
		Ok(pattern) => pattern,
		Err(problem) => {
			cx.fail(&problem)?;
			return Ok(FAILED);
		},
	};
	let globs: Vec<&str> = options.values('g').collect();
	let hidden = options.has('.');
	let wanted =
		|leaf: &str| (hidden && leaf != ".git/" || !leaf.starts_with('.')) && is_wanted(&globs, leaf);
	if options.has('f') {
		return list_files(cx, &options.rest, &wanted);
	}
	let screen = cx.io.is_screen();
	let one_file =
		matches!(options.rest.as_slice(), [name] if cx.path(name).is_ok_and(|p| p.is_file()));
	// Without a path it reads what is piped in, as ripgrep does.
	let piped = options.rest.is_empty() && cx.io.is_fed()
		|| matches!(options.rest.as_slice(), [name] if name == "-");
	let mut search = Search {
		pattern,
		invert: options.has('v'),
		count: options.has('c'),
		list: options.has('l'),
		list_not: false,
		only: options.has('o'),
		quiet: options.has('q'),
		numbers: (screen && !piped || options.has('n')) && !options.has('N'),
		names: !one_file && !piped,
		heading: screen && !one_file && !piped && !options.has('H'),
		color: screen,
		before: before.or(around).unwrap_or(0),
		after: after.or(around).unwrap_or(0),
		most: most.unwrap_or(usize::MAX),
		started: false,
		bare: false,
		found: false,
		failed: false,
	};
	if piped {
		search.one(cx, "-", "-")?;
	} else if options.rest.is_empty() {
		search.bare = true;
		search.tree(cx, ".", &wanted)?;
	}
	for name in options.rest.iter().filter(|_| !piped) {
		search.tree(cx, name, &wanted)?;
	}
	Ok(search.code())
}

/// `rg --files`: the files a search would go through.
fn list_files(cx: &mut Cx<'_>, places: &[String], wanted: &dyn Fn(&str) -> bool) -> Done {
	let here = [".".to_owned()];
	let mut code = 0;
	for place in if places.is_empty() { &here } else { places } {
		match cx.path(place) {
			Ok(path) => {
				let mut left = vec![(place.clone(), path)];
				while let Some((name, path)) = left.pop() {
					cx.io.look()?;
					if !path.is_dir() {
						write!(cx.io, "{}\n", name.strip_prefix("./").unwrap_or(&name))?;
						continue;
					}
					for (leaf, path) in entries(&path).into_iter().rev() {
						let label = if path.is_dir() {
							format!("{leaf}/")
						} else {
							leaf.clone()
						};
						if !path.is_symlink() && wanted(&label) {
							left.push((format!("{}/{leaf}", name.trim_end_matches('/')), path));
						}
					}
				}
			},
			Err(error) => code = cx.trouble(place, &error)?,
		}
	}
	Ok(code)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn basic_patterns_keep_their_meaning() {
		for (pattern, text, matches) in [
			(r"f(x)", "f(x)", true),
			(r"\(ab\)\{2\}", "abab", true),
			(r"a\|b", "b", true),
			(r"a|b", "b", false),
			(r"*x", "*x", true),
			(r"[]a]b", "]b", true),
			(r"[[:digit:]]x", "7x", true),
			(r"a\.b", "axb", false),
		] {
			let regex = Regex::new(&basic(pattern)).unwrap();
			assert_eq!(regex.is_match(text.as_bytes()), matches, "{pattern}");
		}
	}
}

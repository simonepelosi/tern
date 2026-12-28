//! Commands to read and edit files: `cat`, `less`, `head`, `tail`, and the
//! table's rows of the editor.

use std::{
	collections::VecDeque,
	fs::File,
	io::{Read, Seek, SeekFrom},
	path::PathBuf,
	time::Duration,
};

use regex::{Regex, RegexBuilder};

use super::{Command, Cx, Feed, USAGE, editor};
use crate::shell::{io::Done, keys::Key, screen::Screen};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "cat",
		about:   "print files",
		usage:   "[-n] [file ...]",
		options: &[("-n", "Number the lines.")],
		run:     cat,
	},
	Command {
		name:    "less",
		about:   "read a file page by page",
		usage:   "[file ...]",
		options: &[
			("space, b", "A page down or up; d and u half a page."),
			("arrows, j, k", "A line down or up."),
			("g, G", "The start; the end."),
			("/pattern, n, N", "Find; the next; the one before."),
			("q", "Leave."),
		],
		run:     less,
	},
	Command {
		name:    "head",
		about:   "print the start of files",
		usage:   "[-n lines | -c bytes] [file ...]",
		options: &[("-n lines", "So many lines; 10 without it."), ("-c bytes", "So many bytes.")],
		run:     head,
	},
	Command {
		name:    "tail",
		about:   "print the end of files",
		usage:   "[-f] [-n lines | -c bytes] [file ...]",
		options: &[
			("-n lines", "So many lines; +n starts at line n."),
			("-c bytes", "So many bytes."),
			("-f", "Go on as the file grows, until ⌃C."),
		],
		run:     tail,
	},
	Command {
		name:    "nano",
		about:   "edit a file",
		usage:   "[file]",
		options: &[
			("⌃S, ⌃X", "Save; leave."),
			("⌃W", "Find; the same again finds the next."),
			("⌃K, ⌃U", "Cut a line; put what was cut back."),
			("⌃C", "Say where the cursor is."),
		],
		run:     editor::nano,
	},
	Command {
		name:    "vim",
		about:   "edit a file with vim's first few keys",
		usage:   "[file]",
		options: &[
			("i, a, o, Escape", "Type here, after, on a new line; end typing."),
			(":w, :q, :wq, :q!", "Save; leave; both; leave without saving."),
			("h j k l, w b, 0 $, gg G", "Move, as the arrows do too."),
			("x, dd, yy, p", "Remove a character; cut or copy a line; put it back."),
			("/text, n", "Find; find the next."),
		],
		run:     editor::vim,
	},
	Command {
		name:    "code",
		about:   "edit a file",
		usage:   "file",
		options: &[],
		run:     editor::open,
	},
	Command {
		name:    "open",
		about:   "edit a file; show a link to anything else",
		usage:   "file | directory | url",
		options: &[],
		run:     editor::open,
	},
];

fn cat(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("nu", "", &[("number", 'n')])? else {
		return Ok(USAGE);
	};
	let mut feed = Feed::new(options.rest.clone());
	let mut number = 0;
	while feed.next_file(cx)? {
		while let Some(line) = feed.line(cx)? {
			if options.has('n') {
				number += 1;
				write!(cx.io, "{number:>6}\t")?;
			}
			cx.io.write(&line)?;
		}
	}
	Ok(feed.code())
}

/// A count as `head` and `tail` take it, or `None` when it is none; whether
/// it started with `+`.
fn count(text: &str) -> Option<(usize, bool)> {
	let from_start = text.starts_with('+');
	let count = text.trim_start_matches(['+', '-']).parse().ok()?;
	Some((count, from_start))
}

/// The arguments with an old `-5` as `-n 5`.
fn modern(args: &[String]) -> Vec<String> {
	let mut out = Vec::with_capacity(args.len());
	for (i, arg) in args.iter().enumerate() {
		let is_value = i > 0 && matches!(args[i - 1].as_str(), "-n" | "-c");
		match arg.strip_prefix('-') {
			Some(digits)
				if !is_value && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
			{
				out.push(format!("-n{digits}"));
			},
			_ => out.push(arg.clone()),
		}
	}
	out
}

/// Prints the name of the file above its text, when there are more.
fn title(cx: &mut Cx<'_>, name: &str, first: bool) -> Done<()> {
	write!(cx.io, "{}==> {name} <==\n", if first { "" } else { "\n" })
}

fn head(cx: &mut Cx<'_>) -> Done {
	let long = [("lines", 'n'), ("bytes", 'c')];
	let Some(options) = cx.options_of(&modern(cx.args), "", "nc", &long)? else {
		return Ok(USAGE);
	};
	let bytes = options.value('c');
	let text = bytes.or_else(|| options.value('n')).unwrap_or("10");
	let Some((count, _)) = count(text) else {
		return cx.fail(&format!("illegal count -- {text}"));
	};
	let many = options.rest.len() > 1;
	let mut feed = Feed::new(options.rest.clone());
	let mut first = true;
	while feed.next_file(cx)? {
		if many {
			title(cx, &feed.name, first)?;
		}
		first = false;
		let mut left = count;
		while left > 0
			&& let Some(line) = feed.line(cx)?
		{
			if bytes.is_some() {
				let len = line.len().min(left);
				cx.io.write(&line[..len])?;
				left -= len;
			} else {
				cx.io.write(&line)?;
				left -= 1;
			}
		}
	}
	Ok(feed.code())
}

fn tail(cx: &mut Cx<'_>) -> Done {
	/// How often a followed file is looked at.
	const LOOK: Duration = Duration::from_millis(250);
	let long = [("lines", 'n'), ("bytes", 'c'), ("follow", 'f')];
	let Some(options) = cx.options_of(&modern(cx.args), "fF", "nc", &long)? else {
		return Ok(USAGE);
	};
	let bytes = options.value('c');
	let text = bytes.or_else(|| options.value('n')).unwrap_or("10");
	let Some((count, from_start)) = count(text) else {
		return cx.fail(&format!("illegal offset -- {text}"));
	};
	let many = options.rest.len() > 1;
	let mut feed = Feed::new(options.rest.clone());
	let mut followed: Vec<(PathBuf, u64)> = Vec::new();
	let mut first = true;
	while feed.next_file(cx)? {
		if many {
			title(cx, &feed.name, first)?;
		}
		first = false;
		if options.has('f')
			&& feed.name != "-"
			&& let Ok(path) = cx.path(&feed.name)
		{
			let len = path.metadata().map_or(0, |meta| meta.len());
			followed.push((path, len));
		}
		let mut kept: VecDeque<Vec<u8>> = VecDeque::new();
		let mut seen = 0;
		while let Some(line) = feed.line(cx)? {
			let pieces: Vec<Vec<u8>> = if bytes.is_some() {
				line.into_iter().map(|byte| vec![byte]).collect()
			} else {
				vec![line]
			};
			for piece in pieces {
				seen += 1;
				if from_start {
					if seen >= count.max(1) {
						cx.io.write(&piece)?;
					}
					continue;
				}
				if kept.len() == count {
					kept.pop_front();
				}
				if count > 0 {
					kept.push_back(piece);
				}
			}
		}
		for piece in kept {
			cx.io.write(&piece)?;
		}
	}
	while !followed.is_empty() {
		cx.io.sleep(LOOK)?;
		for (path, seen) in &mut followed {
			let len = path.metadata().map_or(0, |meta| meta.len());
			if len < *seen {
				// Cut short or replaced: it starts over.
				*seen = 0;
			}
			if len == *seen {
				continue;
			}
			let mut more = Vec::new();
			let read = File::open(&*path).and_then(|mut file| {
				file.seek(SeekFrom::Start(*seen))?;
				file.read_to_end(&mut more)
			});
			if let Ok(read) = read {
				*seen += read as u64;
				cx.io.write(&more)?;
			}
		}
	}
	Ok(feed.code())
}

/// A text being read page by page.
struct Pager {
	/// Its lines.
	lines:   Vec<String>,
	/// The lines cut to the screen's width.
	rows:    Vec<String>,
	/// The first row shown.
	top:     usize,
	/// What was looked for last.
	pattern: Option<Regex>,
	/// What the bar says instead of its usual text.
	message: String,
}

impl Pager {
	/// Cuts the lines to `cols` columns.
	fn lay_out(&mut self, cols: usize) {
		self.rows.clear();
		for line in &self.lines {
			let mut row = String::new();
			// The colors in force, taken along to the next row.
			let mut style = String::new();
			let mut width = 0;
			let mut rest = line.as_str();
			while !rest.is_empty() {
				if rest.starts_with("\x1b[")
					&& let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic())
				{
					let (code, after) = rest.split_at(end + 1);
					if code.ends_with('m') {
						if matches!(code, "\x1b[m" | "\x1b[0m") {
							style.clear();
						}
						style.push_str(code);
						row.push_str(code);
					}
					rest = after;
					continue;
				}
				let cluster = xutf::graphemes_str(rest).next().unwrap_or(rest);
				rest = &rest[cluster.len()..];
				let (shown, cells) = match cluster {
					"\t" => ("        ", 8 - width % 8),
					_ if cluster.starts_with(char::is_control) => ("", 0),
					_ => (cluster, xutf::width_str(cluster)),
				};
				if width + cells > cols {
					self.rows.push(std::mem::replace(&mut row, style.clone()));
					width = 0;
				}
				row.push_str(if shown.len() == 8 && cluster == "\t" {
					&shown[..cells]
				} else {
					shown
				});
				width += cells;
			}
			self.rows.push(row);
		}
	}

	/// The first row at or after `from`, or before it going `back`, that
	/// matches what was looked for.
	fn found(&self, from: usize, back: bool) -> Option<usize> {
		let pattern = self.pattern.as_ref()?;
		let matches = |row: &usize| pattern.is_match(&plain(&self.rows[*row]));
		if back {
			(0..from.min(self.rows.len())).rev().find(matches)
		} else {
			(from..self.rows.len()).find(matches)
		}
	}
}

/// `row` without its colors.
fn plain(row: &str) -> String {
	let mut out = String::with_capacity(row.len());
	let mut rest = row;
	while let Some((before, after)) = rest.split_once("\x1b[") {
		out.push_str(before);
		rest = after.split_once('m').map_or("", |(_, rest)| rest);
	}
	out + rest
}

/// What the user types after `/` as a pattern: in any case unless it holds
/// capitals, and as it stands when it is no pattern.
fn pattern(text: &str) -> Option<Regex> {
	let any_case = !text.contains(char::is_uppercase);
	let build = |text: &str| RegexBuilder::new(text).case_insensitive(any_case).build();
	build(text).or_else(|_| build(&regex::escape(text))).ok()
}

fn less(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("RSFXNinr", "", &[])? else {
		return Ok(USAGE);
	};
	let Some(term) = cx.io.screen() else {
		let mut feed = Feed::new(options.rest);
		while feed.next_file(cx)? {
			while let Some(line) = feed.line(cx)? {
				cx.io.write(&line)?;
			}
		}
		return Ok(feed.code());
	};
	if options.rest.is_empty() && cx.io.is_keyboard() {
		return cx.fail("missing filename; pipe something in, or name a file");
	}
	let name = options.rest.join(" ");
	let mut feed = Feed::new(options.rest);
	let mut pager = Pager {
		lines:   Vec::new(),
		rows:    Vec::new(),
		top:     0,
		pattern: None,
		message: String::new(),
	};
	while let Some(line) = feed.text(cx)? {
		pager.lines.push(line);
	}
	if feed.failed && pager.lines.is_empty() {
		return Ok(1);
	}
	let screen = Screen::enter(term);
	pager.lay_out(screen.size().0);
	loop {
		let (cols, height) = screen.size();
		let page = (height - 1).max(1);
		let last = pager.rows.len().saturating_sub(page);
		pager.top = pager.top.min(last);
		let rows: Vec<String> = pager.rows[pager.top..]
			.iter()
			.take(page)
			.map(|row| match &pager.pattern {
				Some(pattern) if pattern.is_match(&plain(row)) => pattern
					.replace_all(&plain(row), "\x1b[7m$0\x1b[27m")
					.into_owned(),
				_ => row.clone(),
			})
			.collect();
		let bar = if !pager.message.is_empty() {
			std::mem::take(&mut pager.message)
		} else if pager.top >= last {
			"(END)".to_owned()
		} else if pager.top == 0 && !name.is_empty() {
			name.clone()
		} else {
			format!("{}%", (pager.top + page) * 100 / pager.rows.len())
		};
		let bar = crate::shell::screen::fit(&bar, cols.saturating_sub(12)).to_owned();
		screen.draw(&rows, &format!("\x1b[7m{bar}\x1b[27m  q leaves"), None);
		let top = pager.top;
		pager.top = match screen.key() {
			Key::Char('q' | 'Q') | Key::Ctrl('c') | Key::Hangup | Key::Escape => break,
			Key::Char(' ' | 'f') | Key::PageDown | Key::Ctrl('f' | 'v') => top + page,
			Key::Char('b') | Key::PageUp | Key::Ctrl('b') => top.saturating_sub(page),
			Key::Char('d') | Key::Ctrl('d') => top + page / 2,
			Key::Char('u') | Key::Ctrl('u') => top.saturating_sub(page / 2),
			Key::Char('j' | 'e') | Key::Down | Key::Enter | Key::Ctrl('n') => top + 1,
			Key::Char('k' | 'y') | Key::Up | Key::Ctrl('p') => top.saturating_sub(1),
			Key::Char('g' | '<') | Key::Home => 0,
			Key::Char('G' | '>') | Key::End => last,
			Key::Resize => {
				// The line at the top stays there.
				let part = top as f64 / pager.rows.len().max(1) as f64;
				pager.lay_out(screen.size().0);
				(part * pager.rows.len() as f64) as usize
			},
			key @ Key::Char('/' | 'n' | 'N') => {
				if key == Key::Char('/') {
					match screen.ask("/") {
						Some(text) if !text.is_empty() => pager.pattern = pattern(&text),
						_ => {
							pager.pattern = None;
							continue;
						},
					}
				}
				let back = key == Key::Char('N');
				let from = if key == Key::Char('n') { top + 1 } else { top };
				pager.found(from, back).unwrap_or_else(|| {
					"Pattern not found".clone_into(&mut pager.message);
					top
				})
			},
			_ => top,
		};
	}
	Ok(feed.code())
}

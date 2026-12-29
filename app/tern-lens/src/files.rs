//! Files family: `ls`-likes, `tree`, `find`/`fd`, `du`/`dust`, `wc`,
//! `stat`/`file` and `which`-likes, read from their terminal output.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	ffi::OsStr,
	ops::Range,
	path::{Path, PathBuf},
};

use jiff::{SignedDuration, civil::DateTime};
use serde_json::json;
use stencil_term::{Color, Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family, Incremental,
	build::{self, Align, Cell, Col, Item, MAX_ROWS, Node, NodeExt, Span, TreeNode, Truncate, span},
	collect, collect_done,
	command::Command,
	parse, stream,
};

mod long;

/// Listings, trees, sizes and file details.
pub const FAMILY: Family = Family {
	title_key: "families.files",
	lenses: &[
		Builtin {
			id:           "files.ls",
			name_key:     "builtins.files_ls_name",
			commands_key: "builtins.files_ls_commands",
		},
		Builtin {
			id:           "files.tree",
			name_key:     "builtins.files_tree_name",
			commands_key: "builtins.files_tree_commands",
		},
		Builtin {
			id:           "files.find",
			name_key:     "builtins.files_find_name",
			commands_key: "builtins.files_find_commands",
		},
		Builtin {
			id:           "files.du",
			name_key:     "builtins.files_du_name",
			commands_key: "builtins.files_du_commands",
		},
		Builtin {
			id:           "files.wc",
			name_key:     "builtins.files_wc_name",
			commands_key: "builtins.files_wc_commands",
		},
		Builtin {
			id:           "files.stat",
			name_key:     "builtins.files_stat_name",
			commands_key: "builtins.files_stat_commands",
		},
		Builtin {
			id:           "files.which",
			name_key:     "builtins.files_which_name",
			commands_key: "builtins.files_which_commands",
		},
	],
	open,
};

/// A lens for a files-family command, or `None` when the program isn't one or
/// its flags change the output into a shape the views don't read.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let a = cmd.args.as_slice();
	// The paths it lists resolve against arguments the shell had yet to
	// expand (`ls ${colorflag}` from an alias would open `${colorflag}/a`).
	if cmd.expands || has(a, "", &["help", "version"]) {
		return None;
	}
	let ctx = Ctx::of(cmd);
	match cmd.program.as_str() {
		"ls" | "gls" | "ll" | "la" | "eza" | "exa" | "lsd" => ls_open(cmd, ctx),
		"tree" if !has(a, "JXHi", &["fromfile", "json", "xml", "html"]) => Some(tree_lens(ctx)),
		"find" if !a.iter().any(|w| FIND_ACTIONS.contains(&w.as_str())) => {
			Some(stream("files.find", FindStream::new(ctx)))
		},
		"fd" | "fdfind"
			if !has(a, "0xXl", &["print0", "exec", "exec-batch", "list-details", "format"]) =>
		{
			Some(stream("files.find", FindStream::new(ctx)))
		},
		"du" if !has(a, "0", &["null", "time"]) => Some(stream("files.du", DuStream::new(ctx))),
		"dust" if !has(a, "j", &["output-json"]) => Some(collect("files.du", dust_view, ctx)),
		"wc" => Some(collect_done("files.wc", wc_view, ctx)),
		"stat" if !has(a, "cfsrl", &["format", "printf", "terse", "file-system"]) => {
			Some(collect_done("files.stat", stat_view, ctx))
		},
		"file" if !has(a, "b0F", &["brief", "print0", "separator"]) => {
			Some(collect_done("files.stat", file_view, ctx))
		},
		"which" | "whereis" | "type" => Some(collect_done("files.which", which_view, ctx)),
		"command" if has(a, "vV", &[]) => Some(collect_done("files.which", which_view, ctx)),
		_ => None,
	}
}

/// eza's arguments with each short option that takes a value written long
/// (`-ls=age` → `-l --sort=age`), so the value's letters are not read as flags.
fn spell_out_eza(ctx: &mut Ctx) {
	let mut out = Vec::with_capacity(ctx.args.len());
	let mut globs = Vec::new();
	let mut words = ctx.args.iter().enumerate();
	let mut options = true;
	while let Some((i, word)) = words.next() {
		if word == "--" {
			options = false;
		}
		let Some(short) = word
			.strip_prefix('-')
			.filter(|s| options && !s.starts_with('-'))
		else {
			// Rewriting option bundles and their values moves later operands.
			if ctx.globs.binary_search(&i).is_ok() {
				globs.push(out.len());
			}
			out.push(word.clone());
			continue;
		};
		// `=` starts the value of an option that may take one (`-F=never`).
		let Some((at, c)) = short.char_indices().find(|(_, c)| "LwIst=".contains(*c)) else {
			out.push(word.clone());
			continue;
		};
		if at > 0 {
			out.push(format!("-{}", &short[..at]));
		}
		let long = match c {
			'L' => "level",
			'w' => "width",
			'I' => "ignore-glob",
			's' => "sort",
			't' => "time",
			_ => continue,
		};
		let rest = &short[at + 1..];
		let value = if rest.is_empty() {
			words.next().map_or("", |(_, word)| word.as_str())
		} else {
			rest.strip_prefix('=').unwrap_or(rest)
		};
		out.push(format!("--{long}={value}"));
	}
	ctx.args = out;
	ctx.globs = globs;
}

/// Opens a `files.tree` lens: incremental for standard trees, collected for
/// long-column trees (`eza -lT`, `lsd -l --tree`).
fn tree_lens(ctx: Ctx) -> Box<dyn Lens> {
	if long::Layout::of(&ctx).is_some() {
		collect("files.tree", tree_view, ctx)
	} else {
		stream("files.tree", TreeStream::new(ctx))
	}
}

/// `find` primaries that print something other than one path per line.
const FIND_ACTIONS: &[&str] = &[
	"-print0", "-printf", "-fprint", "-fprint0", "-fprintf", "-ls", "-fls", "-exec", "-execdir",
	"-ok", "-okdir", "-delete",
];

/// The lens an `ls`-like invocation gets: a tree for `eza -T` and `lsd
/// --tree`, else a listing. `None` when the output isn't a listing (eza
/// `--code`'s summary, `ls --zero`'s NULs) or lsd's blocks don't end with the
/// name.
fn ls_open(cmd: &Command<'_>, mut ctx: Ctx) -> Option<Box<dyn Lens>> {
	if matches!(cmd.program.as_str(), "eza" | "exa") {
		spell_out_eza(&mut ctx);
	}
	let a = ctx.args.as_slice();
	let (tree, listing) = match cmd.program.as_str() {
		"eza" | "exa" => (has(a, "T", &["tree"]), !has(a, "", &["code"])),
		"lsd" => (has(a, "", &["tree"]), !has(a, "l", &["long"]) || long::Layout::of(&ctx).is_some()),
		_ => {
			let format = value(a, "format").is_none_or(|f| {
				matches!(
					f,
					"long"
						| "verbose"
						| "commas"
						| "single-column"
						| "vertical"
						| "across"
						| "horizontal"
				)
			});
			(false, format && !has(a, "", &["zero"]))
		},
	};
	if !listing {
		return None;
	}
	Some(if tree {
		tree_lens(ctx)
	} else {
		collect_done("files.ls", ls_view, ctx)
	})
}

/// Whether the `ls`-like command prints a long listing, so its rows must read
/// as one (`-l`, `ls -n`/`-o`, `--format=long`, an unexpanded `ll`).
fn long_only(ctx: &Ctx) -> bool {
	let a = ctx.args.as_slice();
	match ctx.program.as_str() {
		"eza" | "exa" | "lsd" => has(a, "l", &["long"]),
		"ll" => true,
		_ => has(a, "lno", &[]) || matches!(value(a, "format"), Some("long" | "verbose")),
	}
}

/// Whether `args` (up to `--`) carry one of the short `letters` (bundles
/// too) or one of the `longs` (`--name`, `--name=…`).
fn has(args: &[String], letters: &str, longs: &[&str]) -> bool {
	args.iter().take_while(|a| *a != "--").any(|a| {
		if let Some(long) = a.strip_prefix("--") {
			longs.contains(&long.split('=').next().unwrap_or(long))
		} else {
			a.strip_prefix('-')
				.is_some_and(|short| short.chars().any(|c| letters.contains(c)))
		}
	})
}

/// Value of long option `--name=v` / `--name v`.
fn value<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
	let flag = format!("--{name}");
	args.iter().enumerate().find_map(|(i, a)| {
		if *a == flag {
			args.get(i + 1).map(String::as_str)
		} else {
			a.strip_prefix(flag.as_str())
				.and_then(|r| r.strip_prefix('='))
		}
	})
}

/// Operands, whether `-d`/`--directory` lists them directly, and whether
/// any operand is a glob. Option values may have the same text as a path.
fn ls_operands<'a>(ctx: &'a Ctx, valued: &str, longs: &[&str]) -> (Vec<&'a str>, bool, bool) {
	let mut glob = false;
	let mut out = Vec::new();
	let mut directory = false;
	let mut words = ctx.args.iter().enumerate().peekable();
	while let Some((i, a)) = words.next() {
		if a == "--" {
			glob |= ctx.globs.last().is_some_and(|&j| j > i);
			out.extend(words.by_ref().map(|(_, word)| word.as_str()));
			break;
		} else if a == "--directory" {
			directory = true;
		} else if a.strip_prefix("--").is_some_and(|l| longs.contains(&l)) {
			words.next();
		} else if let Some(short) = a
			.strip_prefix('-')
			.filter(|s| !s.is_empty() && !s.starts_with('-'))
		{
			let flags = short.find(|c| valued.contains(c)).map_or(short, |at| {
				if at + 1 == short.len() {
					// BSD -T and -w take no value. Only consume a GNU tab
					// size or width, not the following pathname pattern.
					words.next_if(|(_, v)| {
						!matches!(&short[at..], "T" | "w") || v.bytes().all(|b| b.is_ascii_digit())
					});
				}
				&short[..at]
			});
			directory |= flags.contains('d');
		} else if !a.starts_with("--") {
			glob |= ctx.globs.binary_search(&i).is_ok();
			out.push(a);
		}
	}
	(out, directory, glob)
}

/// What a listed path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	/// A directory.
	Dir,
	/// Anything else: a file, link, device, pipe or socket.
	File,
}

impl Kind {
	/// The generic icon before a path of this kind. A path link the view
	/// finds wears the Files pane's icon of it instead (the surface's
	/// `.sf-entry-icon`).
	const fn icon(self) -> &'static str {
		match self {
			Self::Dir => "folder",
			Self::File => "file",
		}
	}

	/// The kind an `ls -F` indicator names.
	const fn of_suffix(c: char) -> Option<Self> {
		match c {
			'/' => Some(Self::Dir),
			'@' | '*' | '|' | '=' | '%' | '>' => Some(Self::File),
			_ => None,
		}
	}
}

/// The kind the `ls`/`tree` color at byte `at` suggests: blue directories.
fn pen_kind(line: &OutputLine, at: usize) -> Option<Kind> {
	let i = line.styles.partition_point(|(range, _)| range.end <= at);
	let (range, pen) = line.styles.get(i)?;
	if range.start > at {
		return None;
	}
	match pen.fg {
		Color::Indexed(4 | 12) => Some(Kind::Dir),
		_ => None,
	}
}

/// The kind a mode string (`drwxr-xr-x@`, eza's `.rw-r--r--`) names, or
/// `None` when `mode` isn't one.
fn mode_kind(mode: &str) -> Option<Kind> {
	let b = mode.as_bytes();
	let perms_ok = b.len() >= 10 && b[1..10].iter().all(|c| b"rwxsStTl-".contains(c));
	if !perms_ok || (b.len() == 11 && !b"@+.".contains(&b[10])) || b.len() > 11 {
		return None;
	}
	Some(match b[0] {
		b'd' => Kind::Dir,
		b'l' | b'-' | b'.' | b'b' | b'c' | b'p' | b's' | b'D' | b'w' => Kind::File,
		_ => return None,
	})
}

/// A listed path.
struct Entry {
	/// Name as listed (quotes, icons and indicators removed).
	name:   String,
	/// What it is.
	kind:   Kind,
	/// Symlink target from ` -> target`.
	target: Option<String>,
	/// Long-listing columns.
	meta:   Option<long::Meta>,
}

/// `name` without a leading Nerd Font icon (eza/lsd `--icons`).
fn strip_icon(name: &str) -> &str {
	match name.chars().next() {
		Some(c) if is_pua(c) => name[c.len_utf8()..].trim_start(),
		_ => name,
	}
}

/// Whether `c` is a Private Use Area codepoint (a Nerd Font icon).
const fn is_pua(c: char) -> bool {
	matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
}

/// `name` without GNU/eza shell quoting: `'my notes.txt'`, `'it'\''s'`,
/// `"it's"`, `$'tab\there'` and backslash escapes (`my\ notes.txt`). A name
/// whose quotes don't close is returned as printed.
fn unquote(name: &str) -> String {
	// GNU `--quoting-style=locale`/`clocale`: ‘my notes.txt’, “my notes.txt”
	let curly = name
		.strip_circumfix('‘', '’')
		.or_else(|| name.strip_circumfix('“', '”'));
	if let Some(inner) = curly {
		return inner.to_owned();
	}
	if name.starts_with(['\'', '"']) || name.starts_with("$'") {
		shell_word(name).unwrap_or_else(|| name.to_owned())
	} else if name.contains('\\') {
		let mut out = String::with_capacity(name.len());
		let mut chars = name.chars();
		while let Some(c) = chars.next() {
			out.push(if c == '\\' {
				chars.next().unwrap_or(c)
			} else {
				c
			});
		}
		out
	} else {
		name.to_owned()
	}
}

/// The value of the shell word `word` (quoted segments, `$'…'` and backslash
/// escapes concatenated), or `None` when a quote doesn't close.
fn shell_word(word: &str) -> Option<String> {
	let mut out = String::with_capacity(word.len());
	let mut chars = word.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'\'' => loop {
				match chars.next()? {
					'\'' => break,
					c => out.push(c),
				}
			},
			'"' => loop {
				match chars.next()? {
					'"' => break,
					'\\'
						if chars
							.peek()
							.is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) =>
					{
						out.extend(chars.next());
					},
					c => out.push(c),
				}
			},
			'$' if chars.peek() == Some(&'\'') => {
				chars.next();
				loop {
					match chars.next()? {
						'\'' => break,
						'\\' => out.push(c_escape(&mut chars)?),
						c => out.push(c),
					}
				}
			},
			'\\' => out.push(chars.next().unwrap_or(c)),
			c => out.push(c),
		}
	}
	Some(out)
}

/// The character of an ANSI-C escape (`\n`, `\t`, `\'`, `\033`, `\x1b`) whose
/// backslash was just read from `chars`.
fn c_escape(chars: &mut std::iter::Peekable<std::str::Chars>) -> Option<char> {
	let digits = |chars: &mut std::iter::Peekable<std::str::Chars>, mut v: u32, radix, max| {
		for _ in 0..max {
			let Some(d) = chars.next_if_map(|c| c.to_digit(radix).ok_or(c)) else {
				break;
			};
			v = v * radix + d;
		}
		char::from_u32(v)
	};
	Some(match chars.next()? {
		'n' => '\n',
		't' => '\t',
		'r' => '\r',
		'a' => '\x07',
		'b' => '\x08',
		'e' | 'E' => '\x1b',
		'f' => '\x0c',
		'v' => '\x0b',
		'x' => digits(chars, 0, 16, 2)?,
		c @ '0'..='7' => digits(chars, c.to_digit(8)?, 8, 2)?,
		c => c,
	})
}

/// An entry from a listed `raw` name: icon, quotes and (with `classify`) the
/// `-F` indicator removed; kind from the indicator, else `pen`, else a file.
fn entry(raw: &str, pen: Option<Kind>, classify: bool) -> Entry {
	let (name, target) = match raw.split_once(" -> ").or_else(|| raw.split_once(" ⇒ ")) {
		Some((n, t)) => (n, Some(unquote(t))),
		None => (raw, None),
	};
	let mut name = unquote(strip_icon(name));
	let suffix = if classify && name.len() > 1 {
		name.chars().last().and_then(Kind::of_suffix)
	} else {
		None
	};
	if suffix.is_some() {
		name.pop();
	}
	let kind = suffix.or(pen).unwrap_or(Kind::File);
	Entry { name, kind, target, meta: None }
}

/// Words of `text` with their byte offsets.
fn words(text: &str) -> Vec<(usize, &str)> {
	let mut out = Vec::new();
	let mut start = None;
	for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
		match (c.is_whitespace(), start) {
			(true, Some(s)) => {
				out.push((s, &text[s..i]));
				start = None;
			},
			(false, None) => start = Some(i),
			_ => {},
		}
	}
	out
}

/// The entry a long-listing row names: kind from its mode, else its color.
fn long_entry(row: long::Row<'_>, classify: bool) -> Entry {
	let text = &row.line.text[row.at..row.end];
	let name = text.trim_start();
	let mut e = entry(name, pen_kind(row.line, row.at + text.len() - name.len()), classify);
	if let Some(kind) = row.kind {
		e.kind = kind;
	}
	e.meta = Some(row.meta);
	e
}

/// Bytes of a printed size: plain counts, `4.0K`, eza's `307k`, dust's `4.0Ki`,
/// `4,0K`, lsd's `300 KB`, thousands grouped (`307,200`).
fn bytes(s: &str) -> Option<u64> {
	let mut groups = s.split(',');
	let grouped = groups.next().is_some_and(|g| (1..=3).contains(&g.len()))
		&& s.contains(',')
		&& groups.all(|g| g.len() == 3)
		&& s.bytes().all(|b| b.is_ascii_digit() || b == b',');
	if grouped {
		return s.replace(',', "").parse().ok();
	}
	parse::size(s).or_else(|| s.parse().ok()).or_else(|| {
		let t = s
			.strip_suffix("iB")
			.or_else(|| s.strip_suffix('i'))
			.unwrap_or(s);
		if !t.ends_with(char::is_alphabetic) {
			return None;
		}
		parse::size(&t.replace(',', ".").to_ascii_uppercase())
	})
}

/// A grapheme cluster of a listing row that takes cells.
#[derive(Clone, Copy)]
struct Glyph {
	/// Its first column.
	col:   usize,
	/// Its byte offset in the row.
	byte:  usize,
	/// Whitespace between names (not a quoted or escaped space).
	blank: bool,
	/// The first character of a shell word (a name).
	start: bool,
}

/// Grapheme clusters of `text` that take cells (each read by its first
/// character), grouped into shell words: a word starting with a quote
/// (`'my notes.txt'`, `"it's"`, `$'a\tb'`) runs over spaces until its quotes
/// close, and `\ ` escapes a space; an icon (eza and lsd `--icons`) heads the
/// name one space after it. A row whose quotes don't close is read with
/// quotes as plain characters.
fn layout(text: &str) -> Vec<Glyph> {
	let out = if text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
		text
			.bytes()
			.enumerate()
			.map(|(i, b)| (i, i, char::from(b)))
			.collect::<Vec<_>>()
	} else {
		let mut col = 0;
		let mut out = Vec::with_capacity(text.len());
		for (b, cluster) in xutf::grapheme_indices_str(text) {
			let w = xutf::width_str(cluster);
			if let Some(c) = cluster.chars().next()
				&& w > 0
			{
				out.push((col, b, c));
				col += w;
			}
		}
		out
	};
	let mut glyphs =
		words_of(&out, true).unwrap_or_else(|| words_of(&out, false).unwrap_or_default());
	for k in 2..glyphs.len() {
		if glyphs[k - 2].start && is_pua(out[k - 2].2) && glyphs[k - 1].blank && glyphs[k].start {
			glyphs[k - 1].blank = false;
			glyphs[k].start = false;
		}
	}
	glyphs
}

/// `chars` (`(column, byte, char)`) as glyphs, honoring shell quoting when
/// `quotes`; `None` when a quote doesn't close.
fn words_of(chars: &[(usize, usize, char)], quotes: bool) -> Option<Vec<Glyph>> {
	let mut out = Vec::with_capacity(chars.len());
	// `quoting`: the current word started with a quote, so quotes in it pair up.
	let (mut word, mut quoting, mut escape, mut ansi) = (false, false, false, false);
	let mut quote: Option<char> = None;
	for (i, &(col, byte, c)) in chars.iter().enumerate() {
		let start = !word && !c.is_whitespace();
		if start {
			word = true;
			let next = chars.get(i + 1).map(|x| x.2);
			quoting = quotes && (matches!(c, '\'' | '"') || (c == '$' && next == Some('\'')));
		}
		if !word {
			// Whitespace between words.
		} else if escape {
			escape = false;
		} else if let Some(q) = quote {
			if c == '\\' && (q == '"' || ansi) {
				escape = true;
			} else if c == q {
				quote = None;
			}
		} else if c == '\\' {
			escape = true;
		} else if quoting && matches!(c, '\'' | '"') {
			ansi = c == '\'' && i > 0 && chars[i - 1].2 == '$';
			quote = Some(c);
		} else if c.is_whitespace() {
			word = false;
		}
		out.push(Glyph { col, byte, blank: !word, start });
	}
	quote.is_none().then_some(out)
}

/// Where a cell starting at column `c` begins in `row`: its glyph index and the
/// blank columns before it. With `quoted` a cell may start one column later
/// (GNU pads unquoted names by one to align them with quoted ones).
fn cell_start(row: &[Glyph], c: usize, quoted: bool) -> Option<(usize, usize)> {
	let at = |c: usize| {
		let i = row.partition_point(|x| x.col < c);
		row.get(i).filter(|x| x.col == c && x.start)?;
		let gap = row[..i].iter().rev().take_while(|x| x.blank).count();
		Some((i, gap))
	};
	at(c).or_else(|| {
		let blank = row
			.get(row.partition_point(|x| x.col < c))
			.is_some_and(|x| x.col == c && x.blank);
		(quoted && blank)
			.then(|| at(c + 1).map(|(b, g)| (b, g + 1)))
			.flatten()
	})
}

/// Cells of a column listing, row by row: each row's cell ranges by column,
/// `None` where a row has no name in that column.
type Table = Vec<Vec<Option<Range<usize>>>>;

/// Entries of a column listing in listing order (`across` = row-major), or
/// `None` when column starts aren't consistent over the rows or a cell
/// looks like two names run together.
fn grid<'l>(
	lines: &[&'l OutputLine],
	across: bool,
	dir: Option<&Path>,
) -> Option<Vec<(&'l OutputLine, Range<usize>)>> {
	// A printable ASCII row without whitespace occupies exactly one cell:
	// there are no column boundaries to infer or glyph widths to measure.
	if lines
		.iter()
		.all(|l| !l.text.is_empty() && l.text.bytes().all(|b| b.is_ascii_graphic()))
	{
		return Some(lines.iter().map(|l| (*l, 0..l.text.len())).collect());
	}
	let rows: Vec<_> = lines.iter().map(|l| layout(&l.text)).collect();
	let quoted = lines.iter().zip(&rows).any(|(l, r)| {
		r.iter().any(|x| {
			x.start
				&& ["'", "\"", "$'"]
					.iter()
					.any(|q| l.text[x.byte..].starts_with(q))
		})
	});
	// BSD never quotes; a quoted listing is GNU's, with columns of their own
	// widths.
	if !quoted && let Some(table) = uniform(&rows, lines, dir) {
		return Some(in_order(lines, &table, across));
	}
	let ended = |row: &[Glyph], c: usize| row.last().is_none_or(|x| x.col < c);
	// Every accepted column must start on the first row (possibly with
	// GNU's one-cell quoting pad). Other rows can only rule it out.
	let starts: Vec<usize> = rows[0]
		.iter()
		.filter(|g| g.start || (quoted && g.blank))
		.map(|g| g.col)
		.filter(|&c| {
			cell_start(&rows[0], c, quoted).is_some()
				&& rows
					.iter()
					.all(|r| ended(r, c) || cell_start(r, c, quoted).is_some())
				&& (c == 0
					|| rows
						.iter()
						.any(|r| cell_start(r, c, quoted).is_some_and(|(_, gap)| gap >= 2)))
		})
		.collect();
	if starts.first() != Some(&0) {
		return None;
	}
	let mut table: Vec<Vec<Option<Range<usize>>>> = Vec::with_capacity(rows.len());
	for (row, line) in rows.iter().zip(lines) {
		let at: Vec<Option<usize>> = starts
			.iter()
			.map(|&c| cell_start(row, c, quoted).map(|s| s.0))
			.collect();
		let mut cells = Vec::with_capacity(starts.len());
		for (k, start) in at.iter().enumerate() {
			let Some(start) = *start else {
				cells.push(None);
				continue;
			};
			// A missing start means this row ended; the later columns are
			// missing too. Inspect only this cell for run-together names.
			let next = at.get(k + 1).copied().flatten().unwrap_or(row.len());
			let end = row.get(next).map_or(line.text.len(), |g| g.byte);
			let glyphs = &row[start..next];
			let start = row[start].byte;
			let cell = line.text[start..end].trim_end();
			let run_together = glyphs
				.array_windows()
				.any(|[a, b, c]| c.start && a.blank && b.blank);
			if run_together {
				return None;
			}
			cells.push((!cell.is_empty()).then(|| start..start + cell.len()));
		}
		table.push(cells);
	}
	Some(in_order(lines, &table, across))
}

/// The cells of a BSD `ls` column listing, whose columns all share one width
/// `w`: without colors names are padded with tabs (`w` is the longest name
/// plus one, rounded up to a tab stop), with colors (`-G`, `CLICOLOR`) with
/// spaces to exactly the longest name plus one. Either way the longest names
/// may be followed by a single blank, which [`grid`]'s two-blank rule takes
/// for a space in a name (`projects Research` read as one name). `None`
/// unless some width puts every name of every row at a multiple of it, each
/// narrower than it, and fits the longest name as one of those two paddings.
fn uniform(rows: &[Vec<Glyph>], lines: &[&OutputLine], dir: Option<&Path>) -> Option<Table> {
	let mut candidates = rows
		.first()?
		.iter()
		.filter(|g| g.start && g.col > 0)
		.filter_map(|g| uniform_cells(rows, lines, g.col));
	let first = candidates.next()?;
	let Some(dir) = dir else { return Some(first) };
	// A missing entry alone is not evidence against a split: the directory
	// may have changed since ls ran. Require a wider reading or whole rows
	// on disk first. Usually the first combined name rules that out.
	let wider = candidates.find(|table| table_on_disk(table, lines, dir));
	if (wider.is_some() || lines.iter().all(|l| listed_on_disk(dir, &l.text)))
		&& !table_on_disk(&first, lines, dir)
	{
		return wider;
	}
	Some(first)
}

/// Whether every cell of `table` names an entry in `dir`.
fn table_on_disk(table: &Table, lines: &[&OutputLine], dir: &Path) -> bool {
	table.iter().zip(lines).all(|(row, line)| {
		row.iter()
			.flatten()
			.all(|range| listed_on_disk(dir, &line.text[range.clone()]))
	})
}

/// Whether a listed name (with optional icons, quoting and `-F` indicator)
/// exists under `dir`.
fn listed_on_disk(dir: &Path, raw: &str) -> bool {
	let name = unquote(strip_icon(raw));
	let exists = |name: &str| !name.is_empty() && dir.join(name).symlink_metadata().is_ok();
	if exists(&name) {
		return true;
	}
	let Some((at, last)) = name.char_indices().next_back() else {
		return false;
	};
	at > 0 && Kind::of_suffix(last).is_some() && exists(&name[..at])
}

/// [`uniform`]'s cells for column width `w`.
fn uniform_cells(rows: &[Vec<Glyph>], lines: &[&OutputLine], w: usize) -> Option<Table> {
	let mut widest = 0;
	let mut table: Table = Vec::with_capacity(rows.len());
	for (row, line) in rows.iter().zip(lines) {
		let mut cells = Vec::new();
		let mut i = 0;
		while let Some(g) = row.get(i) {
			if g.blank {
				i += 1;
				continue;
			}
			// A name starts each column, with no column skipped.
			if !g.start || g.col != cells.len() * w {
				return None;
			}
			let next = row[i..]
				.iter()
				.position(|x| x.col >= g.col + w)
				.map_or(row.len(), |n| i + n);
			let end = row.get(next).map_or(line.text.len(), |x| x.byte);
			let cell = line.text[g.byte..end].trim_end();
			let width = xutf::width_str(cell);
			// Two blanks before a word: two names in one column.
			let run_together = row[i..next]
				.array_windows()
				.any(|[a, b, c]| c.start && a.blank && b.blank);
			if width >= w || run_together {
				return None;
			}
			widest = widest.max(width);
			cells.push(Some(g.byte..g.byte + cell.len()));
			i = next;
		}
		table.push(cells);
	}
	(widest + 1 == w || (w.is_multiple_of(8) && widest + 8 >= w)).then_some(table)
}

/// The cells of `table` in listing order (`across` = row-major).
fn in_order<'l>(
	lines: &[&'l OutputLine],
	table: &Table,
	across: bool,
) -> Vec<(&'l OutputLine, Range<usize>)> {
	let cols = table.iter().map(Vec::len).max().unwrap_or(0);
	let cell = |r: usize, k: usize| {
		table[r]
			.get(k)
			.cloned()
			.flatten()
			.map(|range| (lines[r], range))
	};
	if across {
		(0..table.len())
			.flat_map(|r| (0..cols).filter_map(move |k| cell(r, k)))
			.collect()
	} else {
		(0..cols)
			.flat_map(|k| (0..table.len()).filter_map(move |r| cell(r, k)))
			.collect()
	}
}

/// Whether `text` is `program`'s own diagnostic (`ls: x: No such file or
/// directory`).
fn is_error(text: &str, program: &str) -> bool {
	let program = if matches!(program, "ll" | "la") {
		"ls"
	} else {
		program
	};
	text
		.strip_prefix(program)
		.is_some_and(|r| r.starts_with(": "))
}

/// Diagnostic lines as one passage of error-toned text; `None` without any.
fn error_lines(errs: &[&str]) -> Option<Node> {
	(!errs.is_empty()).then(|| {
		build::lines(
			errs
				.iter()
				.map(|e| build::text(vec![span(*e, "error")]))
				.collect(),
		)
	})
}

/// `name` inside `dir` (`None`: as is).
fn join(dir: Option<&str>, name: &str) -> String {
	match dir {
		Some(d) if !name.starts_with('/') => {
			if d == "/" {
				format!("/{name}")
			} else {
				format!("{}/{name}", d.trim_end_matches('/'))
			}
		},
		_ => name.to_owned(),
	}
}

/// A path span for `full` showing `label`, bold for directories.
fn path_label(full: &str, label: &str, kind: Kind, cwd: Option<&Path>) -> Span {
	let mut s = build::path(full, cwd);
	s["t"] = json!(label);
	if kind == Kind::Dir {
		s["s"] = json!("path strong");
	}
	s
}

/// A chip mounts a row, icon and label even offscreen; larger listings use
/// the table's viewport-sized row pool instead.
const MAX_CHIPS: usize = 200;

/// `ls`-like listings: chips for small short listings, a table otherwise,
/// and a section per directory for `-R` and multi-directory listings.
fn ls_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	let a = &ctx.args;
	let headers = has(a, "R", &["recursive"]) || lines.iter().any(|l| l.text.is_empty());
	let mut sections: Vec<(Option<&str>, Vec<&OutputLine>)> = vec![(None, Vec::new())];
	let mut errs = Vec::new();
	let mut after_blank = true;
	for line in lines {
		let t = line.text.as_str();
		if t.is_empty() {
			after_blank = true;
			continue;
		}
		if is_error(t, &ctx.program) {
			errs.push(t);
		} else if headers && after_blank && t.len() > 1 && t.ends_with(':') {
			sections.push((Some(&t[..t.len() - 1]), Vec::new()));
		} else if let Some(last) = sections.last_mut() {
			last.1.push(line);
		}
		after_blank = false;
	}
	if sections[0].1.is_empty() && sections.len() > 1 {
		sections.remove(0);
	}
	// Options whose value is the next word, not a listed path.
	let (args, directory, glob) = match ctx.program.as_str() {
		"eza" | "exa" => ls_operands(ctx, "LsItwX", &[
			"sort",
			"time",
			"time-style",
			"level",
			"ignore-glob",
			"width",
			"color-scale-mode",
		]),
		"lsd" => ls_operands(ctx, "I", &[
			"color",
			"icon",
			"icon-theme",
			"size",
			"date",
			"sort",
			"group-dirs",
			"blocks",
			"permission",
			"depth",
			"ignore-glob",
			"hyperlink",
			"truncate-owner-after",
			"truncate-owner-marker",
			"config-file",
		]),
		_ => {
			// BSD `-D FORMAT` (GNU's `-D` takes no value).
			let bsd_d = long::short_value(a, 'D').is_some_and(|f| f.contains('%'));
			ls_operands(ctx, if bsd_d { "IwTD" } else { "IwT" }, &[
				"block-size",
				"format",
				"hide",
				"ignore",
				"indicator-style",
				"quoting-style",
				"sort",
				"tabsize",
				"time",
				"time-style",
				"width",
			])
		},
	};
	let single = sections.len() == 1 && args.len() == 1;
	let mut body: Vec<Node> = Vec::new();
	let titled = sections.len() > 1;
	for (dir, rows) in &sections {
		// What a pattern matched is printed relative to the cwd.
		let root = (*dir).or_else(|| (single && !glob).then(|| args[0]));
		let mut entries = ls_entries(rows, ctx, root)?;
		let base = match dir {
			Some(d) => Some(*d),
			None if glob => {
				// An unheaded section before a directory header lists direct
				// operands, as does -d. Without either, a printed path with a
				// directory component distinguishes operands from bare children.
				// A pattern match alone cannot: `ls *.pdf` could list a.pdf
				// inside the sole matching directory reports.pdf/.
				if !titled
					&& !directory
					&& !entries.is_empty()
					&& !entries
						.iter()
						.any(|e| e.name.trim_end_matches('/').contains('/'))
				{
					return None;
				}
				None
			},
			None if single && !(entries.len() == 1 && entries[0].name == args[0]) => Some(args[0]),
			None => None,
		};
		let hidden = entries.len().saturating_sub(MAX_ROWS);
		let dirs_first = !has(a, "tSUfvXc", &["sort", "time", "reverse"]);
		if !dirs_first {
			entries.truncate(MAX_ROWS);
		}
		// `-F` indicators already name the kind; else what exists locally beats
		// the color.
		if let Some(cwd) = ctx.cwd.as_deref()
			&& !has(a, "Fp", &["classify", "indicator-style", "file-type"])
		{
			stat_kinds(&mut entries, &cwd.join(base.unwrap_or(".")));
		}
		if dirs_first {
			entries.sort_by_key(|e| e.kind != Kind::Dir);
			entries.truncate(MAX_ROWS);
		}
		let cwd = ctx.cwd.as_deref();
		let mut c = vec![if entries.len() > MAX_CHIPS || entries.iter().any(|e| e.meta.is_some()) {
			listing_table(&entries, base, cwd)
		} else {
			chips(&entries, base, cwd)
		}];
		if hidden > 0 {
			c.push(build::overflow(hidden));
		}
		if titled {
			let head = match dir {
				Some(d) => vec![
					path_label(d, d, Kind::Dir, cwd),
					span(format!("  {}", entries.len() + hidden), "muted"),
				],
				None => vec![span(
					stencil_i18n::tr!("files.entries", count = entries.len() + hidden),
					"muted",
				)],
			};
			body.push(build::section(head, c));
		} else {
			body.extend(c);
		}
	}
	body.extend(error_lines(&errs));
	Some(if body.len() == 1 {
		body.remove(0)
	} else {
		build::col(body)
	})
}

/// Short-listing kinds from the file system under `dir`: listing colors
/// follow the user's `LSCOLORS`/`LS_COLORS` (cyan directories, blue files),
/// so what exists there wins over the color. A link is no directory.
fn stat_kinds(entries: &mut [Entry], dir: &Path) {
	let unmoded = |e: &Entry| e.meta.as_ref().is_none_or(|m| m.mode.is_none());
	let Some(first) = entries.iter().position(unmoded) else {
		return;
	};
	let entries = &mut entries[first..];
	// Directory enumeration normally supplies file types without a syscall
	// per name. For a filtered listing, don't walk more entries than it lists.
	// Fall back for paths, dot entries, missing type information and unreadable
	// directories. A readable but unsearchable directory can't be statted.
	let mut types = HashMap::new();
	if entries.iter().filter(|e| unmoded(e)).nth(63).is_some()
		&& dir.join(".").try_exists().unwrap_or(false)
		&& let Ok(children) = std::fs::read_dir(dir)
	{
		for child in children.take(entries.len()).flatten() {
			if let Ok(ty) = child.file_type() {
				types.insert(child.file_name(), ty);
			}
		}
	}
	for e in entries.iter_mut().filter(|e| unmoded(e)) {
		let ty = types.get(OsStr::new(&e.name)).copied().or_else(|| {
			std::fs::symlink_metadata(dir.join(&e.name))
				.ok()
				.map(|m| m.file_type())
		});
		let Some(ty) = ty else { continue };
		e.kind = if ty.is_dir() { Kind::Dir } else { Kind::File };
	}
}

/// The entries of one listing section, or `None` when a line can't be read.
fn ls_entries(rows: &[&OutputLine], ctx: &Ctx, dir: Option<&str>) -> Option<Vec<Entry>> {
	let a = &ctx.args;
	let classify = has(a, "Fp", &["classify", "indicator-style", "file-type"]);
	let read = long::Layout::of(ctx)
		.and_then(|layout| long::rows(rows, &layout))
		.or_else(|| long::aliased_rows(rows, classify));
	if let Some(rows) = read {
		return Some(rows.into_iter().map(|r| long_entry(r, classify)).collect());
	}
	// An alias the shell didn't expand may print a long listing without the
	// typed command asking for one: its columns are no names.
	let moded = |l: &&OutputLine| l.text.split_whitespace().any(|w| mode_kind(w).is_some());
	if long_only(ctx) || rows.iter().any(moded) {
		return None;
	}
	let rows: Vec<&OutputLine> = rows
		.iter()
		.copied()
		.filter(|l| !l.text.starts_with("total "))
		.collect();
	if rows.is_empty() {
		return Some(Vec::new());
	}
	let ls = !matches!(ctx.program.as_str(), "eza" | "exa" | "lsd");
	// GNU and BSD print inode, blocks and (GNU) context before short-listed
	// names too.
	let prefix = if ls {
		[has(a, "i", &["inode"]), has(a, "s", &["size"]), has(a, "Z", &["context"])]
			.iter()
			.filter(|on| **on)
			.count()
	} else {
		0
	};
	let one = has(a, "1", &["oneline"]) || value(a, "format") == Some("single-column");
	let across =
		has(a, "x", &["across"]) || matches!(value(a, "format"), Some("across" | "horizontal"));
	let cells: Vec<(&OutputLine, Range<usize>)> =
		if ls && (has(a, "m", &[]) || value(a, "format") == Some("commas")) {
			commas(&rows, prefix)?
		} else if prefix > 0 {
			prefixed(&rows, prefix, across || one)?
		} else if one {
			rows.iter().map(|l| (*l, 0..l.text.len())).collect()
		} else {
			// A single operand printed as-is (a file or `ls -d`) is itself
			// relative to the cwd, not a directory holding the listed names.
			let cwd = ctx.cwd.as_deref();
			let subdir = cwd
				.zip(dir)
				.filter(|(_, d)| {
					let raw = rows[0].text.as_str();
					let name = raw
						.strip_suffix(|c| classify && Kind::of_suffix(c).is_some())
						.unwrap_or(raw);
					rows.len() != 1 || name.trim_end_matches('/') != d.trim_end_matches('/')
				})
				.map(|(cwd, d)| cwd.join(d));
			grid(&rows, across, subdir.as_deref().or(cwd))?
		};
	Some(
		cells
			.into_iter()
			.map(|(l, r)| entry(&l.text[r.clone()], pen_kind(l, r.start), classify))
			.collect(),
	)
}

/// Shell words of `text` (quotes and escapes kept whole) as byte ranges.
fn shell_words(text: &str) -> Vec<Range<usize>> {
	let glyphs = layout(text);
	glyphs
		.iter()
		.enumerate()
		.filter(|(_, g)| g.start)
		.map(|(k, g)| {
			let end = glyphs[k..]
				.iter()
				.find(|x| x.blank)
				.map_or(text.len(), |x| x.byte);
			g.byte..end
		})
		.collect()
}

/// Whether `t` is what `ls -i`/`-s`/`-Z` print before a name: an inode, a
/// block count (`4.0K` with `-h`), a security context (`?`, `u:r:t:s0`).
fn is_prefix(t: &str) -> bool {
	t == "?" || t.matches(':').count() >= 2 || bytes(t).is_some()
}

/// The names of `ls -m`'s comma-separated listing (wrapped over lines), each
/// after `prefix` inode, block or context words.
fn commas<'l>(
	rows: &[&'l OutputLine],
	prefix: usize,
) -> Option<Vec<(&'l OutputLine, Range<usize>)>> {
	let mut out = Vec::new();
	for line in rows {
		let mut item: Vec<Range<usize>> = Vec::new();
		let words = shell_words(&line.text);
		for (k, w) in words.iter().enumerate() {
			let last = k + 1 == words.len();
			let comma = line.text[w.clone()].ends_with(',');
			item.push(w.start..w.end - usize::from(comma));
			if comma || last {
				let name = item.get(prefix..)?;
				if !item[..prefix]
					.iter()
					.all(|p| is_prefix(&line.text[p.clone()]))
				{
					return None;
				}
				out.push((*line, name.first()?.start..name.last()?.end));
				item.clear();
			}
		}
	}
	Some(out)
}

/// The names of a short listing with `prefix` inode, block or context words
/// before each, in listing order: down the columns unless `across` (or one
/// name a line). A name runs over spaces (BSD doesn't quote them) up to the
/// next entry's prefix.
fn prefixed<'l>(
	rows: &[&'l OutputLine],
	prefix: usize,
	across: bool,
) -> Option<Vec<(&'l OutputLine, Range<usize>)>> {
	let mut table: Table = Vec::with_capacity(rows.len());
	for line in rows {
		let text = line.text.as_str();
		let words = shell_words(text);
		let mut cells = Vec::new();
		let mut k = 0;
		while k < words.len() {
			let lead = words.get(k..k + prefix)?;
			if !lead.iter().all(|w| is_prefix(&text[w.clone()])) {
				return None;
			}
			k += prefix;
			let start = words.get(k)?.start;
			let mut end = words[k].end;
			k += 1;
			while k < words.len() && !is_prefix(&text[words[k].clone()]) {
				end = words[k].end;
				k += 1;
			}
			cells.push(Some(start..end));
		}
		table.push(cells);
	}
	Some(in_order(rows, &table, across))
}

/// Short listing: a wrapping row of icon + name chips.
fn chips(entries: &[Entry], dir: Option<&str>, cwd: Option<&Path>) -> Node {
	let chips = entries
		.iter()
		.map(|e| {
			let label = path_label(&join(dir, &e.name), &e.name, e.kind, cwd);
			build::row(vec![build::icon(e.kind.icon()), build::text(vec![label])])
				.prop("gap", "xs")
				.prop("align", "center")
		})
		.collect();
	build::row(chips).prop("wrap", true).prop("gap", "md")
}

/// Month abbreviations as listings print them (matched on their first three
/// letters).
const MONTHS: [&str; 12] =
	["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// The local time a listing date ([`long::date_len`]'s forms) names. A date
/// without a year (`Sep 30 00:53`, `09-30 00:53`, the last six months) is in
/// `now`'s year unless that is more than a day ahead, then in the year before.
fn listing_time(date: &str, now: DateTime) -> Option<DateTime> {
	let clock = |t: &str| -> Option<(i8, i8, i8)> {
		let mut p = t.split(':');
		let h = p.next()?.parse().ok()?;
		let m = p.next()?.parse().ok()?;
		let s = p
			.next()
			.map_or(Some(0), |s| s.split('.').next()?.parse().ok())?;
		Some((h, m, s))
	};
	let mut w: Vec<&str> = date.split_whitespace().collect();
	// lsd's `Thu Oct 29 00:18:41 2026`
	if long::WEEKDAYS
		.iter()
		.any(|d| w.first().is_some_and(|f| f.eq_ignore_ascii_case(d)))
	{
		w.remove(0);
	}
	let first = *w.first()?;
	if first.len() == 10 && first.as_bytes()[4] == b'-' {
		let mut ymd = first.split('-').map(str::parse::<i16>);
		let (y, m, d) = (ymd.next()?.ok()?, ymd.next()?.ok()?, ymd.next()?.ok()?);
		let (h, mi, s) = w.get(1).map_or(Some((0, 0, 0)), |c| clock(c))?;
		return DateTime::new(y, i8::try_from(m).ok()?, i8::try_from(d).ok()?, h, mi, s, 0).ok();
	}
	let month = |t: &str| {
		MONTHS
			.iter()
			.position(|m| t.get(..3).is_some_and(|p| p.eq_ignore_ascii_case(m)))
	};
	let (mon, day, rest) = match (first.split_once('-'), month(first), month(w.get(1)?)) {
		// `iso`'s `09-30 00:53`
		(Some((m, d)), ..) => (m.parse::<usize>().ok()?.checked_sub(1)?, d, &w[1..]),
		(None, Some(m), _) => (m, w[1], &w[2..]),
		(None, None, Some(m)) => (m, first, &w[2..]),
		_ => return None,
	};
	let mon = i8::try_from(mon + 1).ok()?;
	let day: i8 = day.trim_end_matches('.').parse().ok()?;
	let ((h, mi, s), year) = match rest {
		[c] if c.contains(':') => (clock(c)?, None),
		[y] => ((0, 0, 0), Some(y.parse::<i16>().ok()?)),
		[c, y] => (clock(c)?, Some(y.parse::<i16>().ok()?)),
		_ => return None,
	};
	let at = |y: i16| DateTime::new(y, mon, day, h, mi, s, 0).ok();
	match year {
		Some(y) => at(y),
		None => match at(now.year()) {
			Some(t) if now.duration_until(t) <= SignedDuration::from_hours(24) => Some(t),
			_ => at(now.year() - 1),
		},
	}
}

/// A listing date as `ls -l` readers skim it, relative to `now` (both local):
/// `now`, `5m`, `3h`, `2d`, `3w`, `4mo` within about six months, else the day
/// (`Sep 12`, or `Sep 2024` in another year). A date that doesn't parse, or
/// lies ahead, shows as printed.
fn modified(date: &str, now: DateTime) -> String {
	const DAY: i64 = 86_400;
	let Some(t) = listing_time(date, now) else {
		return date.to_owned();
	};
	let secs = t.duration_until(now).as_secs();
	let month = MONTHS[usize::try_from(t.month() - 1).unwrap_or(0)];
	if secs < -59 {
		return date.to_owned();
	}
	if secs >= 183 * DAY {
		return if t.year() == now.year() {
			format!("{month} {}", t.day())
		} else {
			format!("{month} {}", t.year())
		};
	}
	let max = if secs < 14 * DAY {
		stencil_time::Unit::Day
	} else if secs < 60 * DAY {
		stencil_time::Unit::Week
	} else {
		stencil_time::Unit::Month
	};
	stencil_time::ago(secs, 0, stencil_time::Format { max, ..stencil_time::Format::COMPACT })
}

/// A windowed listing of linked names, with size, git status, modification
/// time, mode and owner columns when the listing supplied them.
fn listing_table(entries: &[Entry], dir: Option<&str>, cwd: Option<&Path>) -> Node {
	let max = entries
		.iter()
		.filter(|e| e.kind != Kind::Dir)
		.filter_map(|e| e.meta.as_ref()?.bytes)
		.max()
		.unwrap_or(0);
	let any = |f: fn(&long::Meta) -> bool| entries.iter().filter_map(|e| e.meta.as_ref()).any(f);
	let sized = any(|m| m.size.is_some());
	let git = any(|m| m.git.is_some() || m.repo.is_some());
	let now = any(|m| m.date.is_some()).then(|| stencil_time::clock::zoned().datetime());
	let moded = any(|m| m.mode.is_some());
	let owned = any(|m| m.owner.is_some() || m.group.is_some());
	let mut cols =
		vec![Col { grow: 1.0, priority: 5, ..Col::new("name", stencil_i18n::tr!("files.name")) }];
	if sized {
		cols.push(Col {
			align: Align::End,
			priority: 4,
			..Col::new("size", stencil_i18n::tr!("files.size"))
		});
		cols.push(Col { priority: 1, ..Col::new("bar", "") });
	}
	if git {
		cols.push(Col { priority: 2, ..Col::new("git", stencil_i18n::tr!("files.git")) });
	}
	if now.is_some() {
		cols.push(Col { priority: 3, ..Col::new("modified", stencil_i18n::tr!("files.modified")) });
	}
	if moded {
		cols.push(Col { priority: 0, ..Col::new("mode", stencil_i18n::tr!("files.mode")) });
	}
	if owned {
		cols.push(Col { priority: -1, ..Col::new("owner", stencil_i18n::tr!("files.owner")) });
	}
	let width = cols.len();
	let rows = entries
		.iter()
		.map(|e| {
			let mut name = vec![path_label(&join(dir, &e.name), &e.name, e.kind, cwd)];
			if let Some(t) = &e.target {
				name.push(span(" → ", "muted"));
				name.push(build::path(join(dir, t), cwd));
			}
			let mut row = vec![build::text_cell(name).icon(e.kind.icon())];
			let Some(m) = &e.meta else {
				row.resize_with(width, || Cell::from(Vec::new()));
				return row;
			};
			if sized {
				row.push(
					m.size
						.iter()
						.map(|s| span(s.as_str(), "num"))
						.collect::<Vec<_>>()
						.into(),
				);
				row.push(match m.bytes {
					Some(b) if max > 0 && e.kind != Kind::Dir => {
						build::meter_cell(b as f64 / max as f64, None)
					},
					_ => Vec::new().into(),
				});
			}
			if git {
				row.push(git_spans(m).into());
			}
			if let Some(now) = now {
				let date = m.date.iter().map(|d| span(modified(d, now), "muted"));
				row.push(date.collect::<Vec<_>>().into());
			}
			if moded {
				row.push(
					m.mode
						.iter()
						.map(|d| span(d.as_str(), "muted"))
						.collect::<Vec<_>>()
						.into(),
				);
			}
			if owned {
				let mut owner: Vec<Span> = m.owner.iter().map(|o| span(o.as_str(), "")).collect();
				owner.extend(m.group.iter().map(|g| span(format!(" {g}"), "muted")));
				row.push(owner.into());
			}
			row
		})
		.collect::<Vec<Vec<Cell>>>();
	build::table(cols, rows)
}

/// A long-listing row's git columns: status letters toned as `git status`
/// tones them (new green, modified yellow, deleted red), then a repository's
/// branch toned by its state (`+` dirty, `|` clean).
fn git_spans(m: &long::Meta) -> Vec<Span> {
	let tone = |c: char| match c {
		'N' | 'A' | '?' => "success",
		'M' | 'R' | 'T' => "warning",
		'D' | 'U' | '!' => "error",
		_ => "muted",
	};
	let mut out: Vec<Span> = m
		.git
		.iter()
		.flat_map(|g| g.chars())
		.map(|c| span(c.to_string(), tone(c)))
		.collect();
	if let Some(repo) = &m.repo {
		let (state, branch) = repo.split_once(' ').unwrap_or(("", repo));
		if !out.is_empty() {
			out.push(span(" ", ""));
		}
		let style = match state {
			"+" | "!" => "warning",
			"|" => "success",
			_ => "muted",
		};
		out.push(span(branch, style));
	}
	out
}

/// One line of a `tree` drawing.
struct Flat {
	/// 0 for a root, 1 for its children, …
	depth: usize,
	/// The entry.
	entry: Entry,
}

/// Depth and name offset of a `tree` line (`├── `, `│   `, ASCII `|-- `,
/// `` `-- ``); a line without guides is a root (depth 0). `None` for guides
/// that lead to no branch.
fn tree_prefix(text: &str) -> Option<(usize, usize)> {
	let chars: Vec<(usize, char)> = text.char_indices().collect();
	let blank = |c: char| c == ' ' || c == '\u{a0}';
	let dash = |c: char| c == '─' || c == '-';
	let mut depth = 0;
	let mut i = 0;
	while let Some(q) = chars.get(i..i + 4) {
		let (a, b, c, d) = (q[0].1, q[1].1, q[2].1, q[3].1);
		if matches!(a, '├' | '└' | '|' | '`') && dash(b) && dash(c) && blank(d) {
			return Some((depth + 1, chars.get(i + 4).map_or(text.len(), |x| x.0)));
		}
		if (matches!(a, '│' | '|') || blank(a)) && blank(b) && blank(c) && blank(d) {
			depth += 1;
			i += 4;
		} else {
			break;
		}
	}
	(depth == 0).then_some((0, 0))
}

/// Counts from `tree`'s report (`4 directories, 11 files`).
fn tree_summary(text: &str) -> Option<Vec<&str>> {
	let parts: Vec<&str> = text.split(", ").collect();
	parts
		.iter()
		.all(|p| {
			p.split_once(' ').is_some_and(|(n, w)| {
				n.bytes().all(|b| b.is_ascii_digit())
					&& (w.starts_with("director") || w.starts_with("file"))
			})
		})
		.then_some(parts)
}

/// `tree`/`eza -T`/`lsd --tree`: a disclosure tree (open to depth 2) with icons
/// and the directory/file counts; long trees (`eza -lT`) add git status.
fn tree_view(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let classify = has(&ctx.args, "F", &["classify"]);
	// Each line from where its guides start, with a long tree's columns.
	let drawn: Vec<(&OutputLine, Range<usize>, Option<long::Row<'_>>)> = match long::Layout::of(ctx)
	{
		Some(layout) => {
			let rows: Vec<&OutputLine> = lines.iter().filter(|l| !l.text.trim().is_empty()).collect();
			let rows = long::rows(&rows, &layout)?;
			rows
				.into_iter()
				.map(|r| (r.line, r.at..r.end, Some(r)))
				.collect()
		},
		None => lines.iter().map(|l| (l, 0..l.text.len(), None)).collect(),
	};
	let mut flat: Vec<Flat> = Vec::new();
	let mut summary = None;
	for (line, range, row) in drawn {
		let from = range.start;
		let t = &line.text[range];
		if t.trim().is_empty() {
			continue;
		}
		if row.is_none()
			&& let Some(s) = tree_summary(t)
		{
			summary = Some(s);
			continue;
		}
		let (depth, at) = tree_prefix(t)?;
		if depth > flat.last().map_or_default(|f| f.depth + 1) {
			return None;
		}
		let raw = &t[at..];
		let raw = match raw.strip_prefix('[').and_then(|r| r.split_once("]  ")) {
			Some((_, name)) if !name.trim().is_empty() => name.trim_start(),
			_ => raw,
		};
		let mut e = entry(&raw.replace("\\ ", " "), pen_kind(line, from + at), classify);
		if let Some(row) = row {
			e.kind = row.kind.unwrap_or(e.kind);
			e.meta = Some(row.meta);
		}
		if depth == 0 && e.name == "." {
			e.kind = Kind::Dir;
		}
		// Whatever has children is a directory, whatever its color says (eza
		// prints no counts, and `LS_COLORS` may paint directories bold cyan).
		if let Some(parent) = flat.last_mut().filter(|p| p.depth < depth) {
			parent.entry.kind = Kind::Dir;
		}
		flat.push(Flat { depth, entry: e });
	}
	if flat.is_empty() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let mut i = 0;
	let mut shown = 0;
	let nodes = nest(&flat, &mut i, 0, None, cwd, &mut shown);
	let counts: Vec<String> = summary.map_or_else(
		|| {
			let dirs = flat
				.iter()
				.filter(|f| f.depth > 0 && f.entry.kind == Kind::Dir)
				.count();
			vec![
				stencil_i18n::tr!("files.directories", count = dirs),
				stencil_i18n::tr!(
					"files.files",
					count = flat.iter().filter(|f| f.depth > 0).count() - dirs
				),
			]
		},
		|parts| parts.into_iter().map(str::to_owned).collect(),
	);
	let mut out = vec![
		build::row(
			counts
				.into_iter()
				.map(|c| build::badge(c, "neutral"))
				.collect(),
		)
		.prop("gap", "xs"),
		build::tree(nodes),
	];
	if flat.len() > shown {
		out.push(build::overflow(flat.len() - shown));
	}
	Some(build::col(out))
}

/// Tree nodes of the `flat` lines at `depth` from `*i` on (at most
/// `MAX_ROWS` in total, counted in `shown`).
fn nest(
	flat: &[Flat],
	i: &mut usize,
	depth: usize,
	dir: Option<&str>,
	cwd: Option<&Path>,
	shown: &mut usize,
) -> Vec<TreeNode> {
	let mut out = Vec::new();
	while let Some(f) = flat.get(*i).filter(|f| f.depth == depth) {
		// Rows go to parents before their children, so a cut tree keeps its top.
		if *shown >= MAX_ROWS {
			*i = flat.len();
			break;
		}
		*shown += 1;
		*i += 1;
		let full = join(dir, &f.entry.name);
		let children = nest(flat, i, depth + 1, Some(&full), cwd, shown);
		let kind = f.entry.kind;
		let mut label = vec![path_label(&full, &f.entry.name, kind, cwd)];
		if let Some(t) = &f.entry.target {
			label.push(span(" → ", "muted"));
			label.push(span(t.as_str(), "path"));
		}
		if let Some(m) = &f.entry.meta
			&& (m.git.is_some() || m.repo.is_some())
		{
			label.push(span("  ", ""));
			label.extend(git_spans(m));
		}
		out.push(TreeNode { label, icon: Some(kind.icon().to_owned()), open: depth < 2, children });
	}
	out
}

/// Borrowed view over committed [`Flat`] rows plus an optional live tail slice,
/// optionally promoting the last committed row to [`Kind::Dir`] when the first
/// tail row is nested beneath it.
struct FlatSlice<'a> {
	committed:    &'a [Flat],
	tail:         &'a [Flat],
	promote_last: bool,
}

impl<'a> FlatSlice<'a> {
	const fn len(&self) -> usize {
		self.committed.len() + self.tail.len()
	}

	fn get(&self, i: usize) -> Option<(&'a Flat, Kind)> {
		if let Some(f) = self.committed.get(i) {
			let kind = if self.promote_last && i + 1 == self.committed.len() {
				Kind::Dir
			} else {
				f.entry.kind
			};
			Some((f, kind))
		} else {
			self
				.tail
				.get(i - self.committed.len())
				.map(|f| (f, f.entry.kind))
		}
	}

	fn iter(&self) -> impl Iterator<Item = (&'a Flat, Kind)> + '_ {
		(0..self.len()).filter_map(|i| self.get(i))
	}
}

/// Tree nodes of `flat` at `depth` from `*i` on (at most `MAX_ROWS` in total).
fn nest_slice(
	flat: &FlatSlice<'_>,
	i: &mut usize,
	depth: usize,
	dir: Option<&str>,
	cwd: Option<&Path>,
	shown: &mut usize,
) -> Vec<TreeNode> {
	let mut out = Vec::new();
	while let Some((f, kind)) = flat.get(*i).filter(|(f, _)| f.depth == depth) {
		if *shown >= MAX_ROWS {
			*i = flat.len();
			break;
		}
		*shown += 1;
		*i += 1;
		let full = join(dir, &f.entry.name);
		let children = nest_slice(flat, i, depth + 1, Some(&full), cwd, shown);
		let mut label = vec![path_label(&full, &f.entry.name, kind, cwd)];
		if let Some(t) = &f.entry.target {
			label.push(span(" → ", "muted"));
			label.push(span(t.as_str(), "path"));
		}
		if let Some(m) = &f.entry.meta
			&& (m.git.is_some() || m.repo.is_some())
		{
			label.push(span("  ", ""));
			label.extend(git_spans(m));
		}
		out.push(TreeNode { label, icon: Some(kind.icon().to_owned()), open: depth < 2, children });
	}
	out
}

/// Parses one non-long `tree` line into a [`Flat`] entry given `prev_depth`.
fn parse_tree_line(line: &OutputLine, prev_depth: Option<usize>, classify: bool) -> Option<Flat> {
	let t = line.text.as_str();
	let (depth, at) = tree_prefix(t)?;
	if depth > prev_depth.map_or_default(|d| d + 1) {
		return None;
	}
	let raw = &t[at..];
	let raw = match raw.strip_prefix('[').and_then(|r| r.split_once("]  ")) {
		Some((_, name)) if !name.trim().is_empty() => name.trim_start(),
		_ => raw,
	};
	let mut e = entry(&raw.replace("\\ ", " "), pen_kind(line, at), classify);
	if depth == 0 && e.name == "." {
		e.kind = Kind::Dir;
	}
	Some(Flat { depth, entry: e })
}

/// Incremental state for non-long `tree`/`eza -T`/`lsd --tree` output.
struct TreeStream {
	classify:     bool,
	cwd:          Option<PathBuf>,
	flat:         Vec<Flat>,
	summary:      Option<Vec<String>>,
	valid:        bool,
	#[cfg(test)]
	parsed_lines: usize,
}

impl TreeStream {
	fn new(ctx: Ctx) -> Self {
		Self {
			classify: has(&ctx.args, "F", &["classify"]),
			cwd: ctx.cwd,
			flat: Vec::new(),
			summary: None,
			valid: true,
			#[cfg(test)]
			parsed_lines: 0,
		}
	}
}

impl Incremental for TreeStream {
	fn push(&mut self, line: &OutputLine) {
		if !self.valid {
			return;
		}
		let t = line.text.as_str();
		if t.trim().is_empty() {
			return;
		}
		#[cfg(test)]
		{
			self.parsed_lines += 1;
		}
		if let Some(parts) = tree_summary(t) {
			self.summary = Some(parts.into_iter().map(str::to_owned).collect());
			return;
		}
		let prev_depth = self.flat.last().map(|f| f.depth);
		let Some(item) = parse_tree_line(line, prev_depth, self.classify) else {
			self.valid = false;
			return;
		};
		if let Some(parent) = self.flat.last_mut().filter(|p| p.depth < item.depth) {
			parent.entry.kind = Kind::Dir;
		}
		self.flat.push(item);
	}

	fn view(&mut self, tail: &[OutputLine], _status: Option<i32>) -> Option<Node> {
		if !self.valid {
			return None;
		}
		let mut tail_flat: Vec<Flat> = Vec::new();
		let mut tail_summary: Option<Vec<String>> = None;
		let mut promote_last = false;
		for line in tail {
			let t = line.text.as_str();
			if t.trim().is_empty() {
				continue;
			}
			if let Some(parts) = tree_summary(t) {
				tail_summary = Some(parts.into_iter().map(str::to_owned).collect());
				continue;
			}
			let prev_depth = tail_flat
				.last()
				.or_else(|| self.flat.last())
				.map(|f| f.depth);
			let item = parse_tree_line(line, prev_depth, self.classify)?;
			if let Some(parent) = tail_flat.last_mut() {
				if parent.depth < item.depth {
					parent.entry.kind = Kind::Dir;
				}
			} else if self.flat.last().is_some_and(|p| p.depth < item.depth) {
				promote_last = true;
			}
			tail_flat.push(item);
		}
		let slice = FlatSlice { committed: &self.flat, tail: &tail_flat, promote_last };
		if slice.len() == 0 {
			return None;
		}
		let cwd = self.cwd.as_deref();
		let mut i = 0;
		let mut shown = 0;
		let nodes = nest_slice(&slice, &mut i, 0, None, cwd, &mut shown);
		let counts: Vec<String> = tail_summary
			.as_ref()
			.or(self.summary.as_ref())
			.cloned()
			.unwrap_or_else(|| {
				let dirs = slice
					.iter()
					.filter(|(f, kind)| f.depth > 0 && *kind == Kind::Dir)
					.count();
				let total = slice.iter().filter(|(f, _)| f.depth > 0).count();
				vec![
					stencil_i18n::tr!("files.directories", count = dirs),
					stencil_i18n::tr!("files.files", count = total - dirs),
				]
			});
		let mut out = vec![
			build::row(
				counts
					.into_iter()
					.map(|c| build::badge(c, "neutral"))
					.collect(),
			)
			.prop("gap", "xs"),
			build::tree(nodes),
		];
		if slice.len() > shown {
			out.push(build::overflow(slice.len() - shown));
		}
		Some(build::col(out))
	}
}

/// Paths nested by component.
#[derive(Default)]
struct Trie {
	/// Children by name.
	kids: BTreeMap<String, Self>,
	/// Listed as a directory (`fd`'s trailing `/`, `-type d`).
	dir:  bool,
}

impl Trie {
	/// Adds `path` (relative, or absolute under a `/` node).
	fn insert(&mut self, path: &str, dir: bool) {
		let (head, rest) = match path.strip_prefix('/') {
			Some(r) => (Some("/"), r),
			None => (None, path),
		};
		let mut node = self;
		for part in head
			.into_iter()
			.chain(rest.split('/').filter(|p| !p.is_empty()))
		{
			node = node.kids.entry(part.to_owned()).or_default();
		}
		node.dir |= dir;
	}

	/// Whether this is a directory.
	const fn is_dir(&self) -> bool {
		self.dir || !self.kids.is_empty()
	}

	/// Tree nodes of the children, directories first, single-directory chains
	/// merged (`app/tern-lens/src`), open to depth 2.
	fn nodes(&self, prefix: Option<&str>, depth: usize, cwd: Option<&Path>) -> Vec<TreeNode> {
		let mut kids: Vec<(&String, &Self)> = self.kids.iter().collect();
		kids.sort_by_key(|(_, t)| !t.is_dir());
		kids
			.into_iter()
			.map(|(name, mut t)| {
				let mut label = name.clone();
				while t.kids.len() == 1
					&& let Some((next, child)) = t.kids.iter().next()
					&& !child.kids.is_empty()
				{
					label = join(Some(&label), next);
					t = child;
				}
				let full = join(prefix, &label);
				let kind = if t.is_dir() { Kind::Dir } else { Kind::File };
				TreeNode {
					label:    vec![path_label(&full, &label, kind, cwd)],
					icon:     Some(kind.icon().to_owned()),
					open:     depth < 2,
					children: t.nodes(Some(&full), depth + 1, cwd),
				}
			})
			.collect()
	}
}

/// Tree nodes of `base` merged with optional `extra` overlay without cloning
/// `base`, directories first, single-directory chains merged, open to depth 2.
fn trie_nodes(
	base: Option<&Trie>,
	extra: Option<&Trie>,
	prefix: Option<&str>,
	depth: usize,
	cwd: Option<&Path>,
) -> Vec<TreeNode> {
	if extra.is_none() {
		return base.map_or_default(|t| t.nodes(prefix, depth, cwd));
	}
	let mut names: BTreeSet<&str> = BTreeSet::new();
	if let Some(b) = base {
		names.extend(b.kids.keys().map(String::as_str));
	}
	if let Some(e) = extra {
		names.extend(e.kids.keys().map(String::as_str));
	}
	let is_dir = |b: Option<&Trie>, e: Option<&Trie>| {
		b.is_some_and(Trie::is_dir) || e.is_some_and(Trie::is_dir)
	};
	let has_kids = |b: Option<&Trie>, e: Option<&Trie>| {
		b.is_some_and(|t| !t.kids.is_empty()) || e.is_some_and(|t| !t.kids.is_empty())
	};
	fn only_kid<'a>(
		b: Option<&'a Trie>,
		e: Option<&'a Trie>,
	) -> Option<(&'a str, Option<&'a Trie>, Option<&'a Trie>)> {
		let mut found: Option<&str> = None;
		for k in b
			.into_iter()
			.flat_map(|t| t.kids.keys())
			.chain(e.into_iter().flat_map(|t| t.kids.keys()))
		{
			match found {
				None => found = Some(k.as_str()),
				Some(prev) if prev == k.as_str() => {},
				Some(_) => return None,
			}
		}
		let name = found?;
		Some((name, b.and_then(|t| t.kids.get(name)), e.and_then(|t| t.kids.get(name))))
	}
	let mut kids: Vec<(&str, Option<&Trie>, Option<&Trie>)> = names
		.into_iter()
		.map(|name| (name, base.and_then(|t| t.kids.get(name)), extra.and_then(|t| t.kids.get(name))))
		.collect();
	kids.sort_by_key(|&(_, b, e)| !is_dir(b, e));
	kids
		.into_iter()
		.map(|(name, mut b, mut e)| {
			let mut label = name.to_owned();
			while let Some((next, nb, ne)) = only_kid(b, e)
				&& has_kids(nb, ne)
			{
				label = join(Some(&label), next);
				b = nb;
				e = ne;
			}
			let full = join(prefix, &label);
			let kind = if is_dir(b, e) { Kind::Dir } else { Kind::File };
			TreeNode {
				label:    vec![path_label(&full, &label, kind, cwd)],
				icon:     Some(kind.icon().to_owned()),
				open:     depth < 2,
				children: trie_nodes(b, e, Some(&full), depth + 1, cwd),
			}
		})
		.collect()
}

/// Incremental state for `find`/`fd`: inserts each committed path into the
/// directory [`Trie`] once in [`Incremental::push`].
struct FindStream {
	program:      String,
	cwd:          Option<PathBuf>,
	dirs_only:    bool,
	root_prefix:  Option<String>,
	trie:         Trie,
	errs:         Vec<String>,
	count:        usize,
	#[cfg(test)]
	parsed_lines: usize,
}

impl FindStream {
	fn new(ctx: Ctx) -> Self {
		let a = &ctx.args;
		let dirs_only = a
			.array_windows()
			.any(|[flag, value]| matches!(flag.as_str(), "-type" | "-t" | "--type") && value == "d")
			|| a.iter().any(|w| w == "-td" || w == "--type=d");
		let root_prefix = ctx
			.cwd
			.as_deref()
			.and_then(Path::to_str)
			.map(|c| format!("{}/", c.trim_end_matches('/')));
		Self {
			program: ctx.program,
			cwd: ctx.cwd,
			dirs_only,
			root_prefix,
			trie: Trie::default(),
			errs: Vec::new(),
			count: 0,
			#[cfg(test)]
			parsed_lines: 0,
		}
	}

	/// Normalizes one `find`/`fd` path line, or `None` when skipped.
	fn normalize<'a>(&self, t: &'a str) -> Option<(&'a str, bool)> {
		let (p, dir) = match t.strip_suffix('/') {
			Some(p) if !p.is_empty() => (p, true),
			_ => (t, false),
		};
		let p = p.strip_prefix("./").unwrap_or(p);
		let p = self
			.root_prefix
			.as_deref()
			.and_then(|r| p.strip_prefix(r))
			.unwrap_or(p);
		(p != "." && !p.is_empty()).then_some((p, dir || self.dirs_only))
	}
}

impl Incremental for FindStream {
	fn push(&mut self, line: &OutputLine) {
		let t = line.text.as_str();
		if t.is_empty() {
			return;
		}
		#[cfg(test)]
		{
			self.parsed_lines += 1;
		}
		if is_error(t, &self.program) || is_error(t, "fd") {
			self.errs.push(t.to_owned());
			return;
		}
		if let Some((p, dir)) = self.normalize(t) {
			self.count += 1;
			if self.count <= MAX_ROWS {
				self.trie.insert(p, dir);
			}
		}
	}

	fn view(&mut self, tail: &[OutputLine], _status: Option<i32>) -> Option<Node> {
		let mut extra_trie = Trie::default();
		let mut has_extra = false;
		let mut extra_errs = Vec::new();
		let mut count = self.count;
		for line in tail {
			let t = line.text.as_str();
			if t.is_empty() {
				continue;
			}
			if is_error(t, &self.program) || is_error(t, "fd") {
				extra_errs.push(t);
				continue;
			}
			if let Some((p, dir)) = self.normalize(t) {
				count += 1;
				if count <= MAX_ROWS {
					extra_trie.insert(p, dir);
					has_extra = true;
				}
			}
		}
		if count == 0 && self.errs.is_empty() && extra_errs.is_empty() {
			return None;
		}
		let cwd = self.cwd.as_deref();
		let extra = has_extra.then_some(&extra_trie);
		let mut out = vec![
			build::row(vec![build::badge(
				stencil_i18n::tr!("counts.paths", count = count),
				"neutral",
			)]),
			build::tree(trie_nodes(Some(&self.trie), extra, None, 0, cwd)),
		];
		if count > MAX_ROWS {
			out.push(build::overflow(count - MAX_ROWS));
		}
		let errs: Vec<&str> = self
			.errs
			.iter()
			.map(String::as_str)
			.chain(extra_errs)
			.collect();
		out.extend(error_lines(&errs));
		Some(build::col(out))
	}
}

/// A `du`/`dust` row.
#[derive(Clone)]
struct Usage {
	/// Size as printed.
	size:  String,
	/// Size in comparable units.
	bytes: u64,
	/// Path (or `dust`'s name).
	path:  String,
}

/// Incremental state for `du`: parses each committed row once in
/// [`Incremental::push`].
struct DuStream {
	program:      String,
	cwd:          Option<PathBuf>,
	rows:         Vec<Usage>,
	errs:         Vec<String>,
	valid:        bool,
	#[cfg(test)]
	parsed_lines: usize,
}

impl DuStream {
	fn new(ctx: Ctx) -> Self {
		Self {
			program: ctx.program,
			cwd: ctx.cwd,
			rows: Vec::new(),
			errs: Vec::new(),
			valid: true,
			#[cfg(test)]
			parsed_lines: 0,
		}
	}
}

impl Incremental for DuStream {
	fn push(&mut self, line: &OutputLine) {
		if !self.valid {
			return;
		}
		let t = line.text.trim_start();
		if t.is_empty() {
			return;
		}
		#[cfg(test)]
		{
			self.parsed_lines += 1;
		}
		if is_error(t, &self.program) {
			self.errs.push(t.to_owned());
			return;
		}
		let Some((size, path)) = t.split_once(char::is_whitespace) else {
			self.valid = false;
			return;
		};
		let Some(b) = bytes(size) else {
			self.valid = false;
			return;
		};
		self.rows.push(Usage {
			bytes: b,
			size:  size.to_owned(),
			path:  path.trim_start().to_owned(),
		});
	}

	fn view(&mut self, tail: &[OutputLine], _status: Option<i32>) -> Option<Node> {
		if !self.valid {
			return None;
		}
		let mut rows = self.rows.clone();
		let mut extra_errs = Vec::new();
		for line in tail {
			let t = line.text.trim_start();
			if t.is_empty() {
				continue;
			}
			if is_error(t, &self.program) {
				extra_errs.push(t);
				continue;
			}
			let (size, path) = t.split_once(char::is_whitespace)?;
			rows.push(Usage {
				bytes: bytes(size)?,
				size:  size.to_owned(),
				path:  path.trim_start().to_owned(),
			});
		}
		let under = |child: &str, parent: &str| {
			if parent == "." {
				!child.starts_with('/') && child != "."
			} else {
				child
					.strip_prefix(parent)
					.is_some_and(|r| r.starts_with('/'))
			}
		};
		let total = rows.iter().position(|r| r.path == "total").or_else(|| {
			(rows.len() > 1)
				.then(|| {
					rows.iter().position(|r| {
						rows
							.iter()
							.all(|o| std::ptr::eq(o, r) || under(&o.path, &r.path))
					})
				})
				.flatten()
		});
		let total = total.map(|i| rows.remove(i));
		let errs: Vec<&str> = self
			.errs
			.iter()
			.map(String::as_str)
			.chain(extra_errs)
			.collect();
		usage(rows, total, &errs, self.cwd.as_deref())
	}
}

/// A `dust` row.
struct Branch<'a> {
	/// Column its name starts at, right of its parent's.
	col:   usize,
	/// Its size and name.
	usage: Usage,
	/// Its share of the total as printed (`77%`; none under `-b`).
	share: Option<&'a str>,
}

/// `dust`: its tree as a disclosure tree, children largest first, each name
/// with its size and share of the total; the lone root (the scanned path or
/// `(total)`) as the total.
fn dust_view(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let glyph = |c: char| c == ' ' || "─┌┐└┘├┤┬┴│╭╮╰╯".contains(c);
	let mut rows = Vec::new();
	let mut top_down = false;
	for line in lines {
		let text = line.text.as_str();
		let t = text.trim_start();
		if t.is_empty() {
			continue;
		}
		let (size, rest) = t.split_once(' ')?;
		let name_part = rest.trim_start_matches(glyph);
		// `name│bar│ 77%`, or the bare name under `-b`.
		let mut parts = name_part.split('│');
		let name = parts.next()?.trim();
		if name.is_empty() {
			return None;
		}
		let share = parts.nth(1).map(str::trim).filter(|s| s.ends_with('%'));
		// `-r` hangs children below their parent (`└─┬`), the default above it
		// (`┌─┴`).
		top_down |= rest[..rest.len() - name_part.len()].contains(['┬', '└']);
		let col = text[..text.len() - name_part.len()].chars().count();
		let usage = Usage { bytes: bytes(size)?, size: size.to_owned(), path: name.to_owned() };
		rows.push(Branch { col, usage, share });
	}
	if !top_down {
		rows.reverse();
	}
	// Preorder now: a row's subtree is the rows after it right of its column.
	let least = rows.iter().map(|r| r.col).min()?;
	let roots = rows.iter().filter(|r| r.col == least).count();
	let total = (roots == 1 && rows[0].col == least).then(|| rows.remove(0).usage);
	let hidden = rows.len().saturating_sub(MAX_ROWS);
	rows.truncate(MAX_ROWS);
	let nodes = dust_nodes(&rows, &mut 0, None);
	let mut out = Vec::with_capacity(3);
	out.extend(total.map(total_line));
	if !nodes.is_empty() {
		out.push(build::tree(nodes));
	}
	if hidden > 0 {
		out.push(build::overflow(hidden));
	}
	Some(build::col(out))
}

/// Tree nodes of `dust`'s preorder `rows` from `*i` on while they sit right of
/// `col`, largest first, open, each labeled with its size and share.
fn dust_nodes(rows: &[Branch<'_>], i: &mut usize, col: Option<usize>) -> Vec<TreeNode> {
	let mut out = Vec::new();
	while let Some(r) = rows.get(*i).filter(|r| col.is_none_or(|c| r.col > c)) {
		*i += 1;
		let children = dust_nodes(rows, i, Some(r.col));
		let u = &r.usage;
		let mut label = vec![span(u.path.as_str(), "path"), span(format!("  {}", u.size), "num")];
		if let Some(s) = r.share {
			label.push(span(format!("  {s}"), "muted"));
		}
		out.push((u.bytes, TreeNode { label, icon: None, open: true, children }));
	}
	out.sort_by_key(|(b, _)| std::cmp::Reverse(*b));
	out.into_iter().map(|(_, n)| n).collect()
}

/// The "Total SIZE  PATH" line heading a `du`/`dust` view.
fn total_line(t: Usage) -> Node {
	build::text(vec![
		span(stencil_i18n::tr!("files.total"), "muted"),
		span(t.size, "num strong"),
		span(format!("  {}", t.path), "muted"),
	])
}

/// `du` rows as a table sorted by size, largest first, under the total:
/// path, size and a meter relative to the largest.
fn usage(
	mut rows: Vec<Usage>,
	total: Option<Usage>,
	errs: &[&str],
	cwd: Option<&Path>,
) -> Option<Node> {
	if rows.is_empty() && total.is_none() {
		return None;
	}
	rows.sort_by_key(|r| std::cmp::Reverse(r.bytes));
	let max = rows.first().map_or_default(|r| r.bytes);
	let hidden = rows.len().saturating_sub(MAX_ROWS);
	rows.truncate(MAX_ROWS);
	let mut out = Vec::with_capacity(rows.len() + 3);
	out.extend(total.map(total_line));
	if !rows.is_empty() {
		let cols = vec![
			Col { grow: 1.0, priority: 3, truncate: Truncate::Start, ..Col::new("path", "") },
			Col { align: Align::End, priority: 2, ..Col::new("size", "") },
			Col { grow: 0.5, priority: 1, ..Col::new("bar", "") },
		];
		let cells: Vec<Vec<Cell>> = rows
			.into_iter()
			.map(|r| {
				let frac = if max == 0 {
					0.0
				} else {
					r.bytes as f64 / max as f64
				};
				vec![
					vec![build::path(r.path, cwd)].into(),
					vec![span(r.size, "num")].into(),
					build::meter_cell(frac, None),
				]
			})
			.collect();
		out.push(build::table(cols, cells));
	}
	if hidden > 0 {
		out.push(build::overflow(hidden));
	}
	out.extend(error_lines(errs));
	Some(build::col(out))
}

/// `wc`: a table of the counted columns per file with the total row.
fn wc_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	const COUNTS: [(&str, &str, &str); 5] = [
		("l", "lines", "Lines"),
		("w", "words", "Words"),
		("m", "chars", "Chars"),
		("c", "bytes", "Bytes"),
		("L", "max-line-length", "Longest"),
	];
	let a = &ctx.args;
	let mut picked: Vec<&(&str, &str, &str)> =
		COUNTS.iter().filter(|(s, l, _)| has(a, s, &[l])).collect();
	if picked.is_empty() {
		picked = vec![&COUNTS[0], &COUNTS[1], &COUNTS[3]];
	}
	let k = picked.len();
	let mut errs = Vec::new();
	let mut rows: Vec<(Vec<&str>, &str)> = Vec::new();
	for line in lines {
		let t = line.text.as_str();
		if t.is_empty() {
			continue;
		}
		if is_error(t, &ctx.program) {
			errs.push(t);
			continue;
		}
		let w = words(t);
		let nums: Vec<&str> = w.iter().take(k).map(|w| w.1).collect();
		if nums.len() < k || !nums.iter().all(|n| n.bytes().all(|b| b.is_ascii_digit())) {
			return None;
		}
		let (at, last) = w[k - 1];
		rows.push((nums, t[at + last.len()..].trim_start()));
	}
	if rows.is_empty() {
		return None;
	}
	let total_at =
		(rows.len() > 2 && rows.last().is_some_and(|r| r.1 == "total")).then(|| rows.len() - 1);
	let mut cols =
		vec![Col { grow: 1.0, priority: 5, ..Col::new("path", stencil_i18n::tr!("files.file")) }];
	cols.extend(picked.iter().map(|(_, id, head)| Col {
		align: Align::End,
		priority: 4,
		..Col::new(id, *head)
	}));
	let cwd = ctx.cwd.as_deref();
	let cells = rows
		.iter()
		.enumerate()
		.map(|(i, (nums, path))| {
			let total = Some(i) == total_at;
			let head = if total {
				vec![span(stencil_i18n::tr!("files.total_2"), "strong")]
			} else {
				vec![build::path(*path, cwd)]
			};
			let num = if total { "num strong" } else { "num" };
			std::iter::once(head)
				.chain(nums.iter().map(|n| vec![span(*n, num)]))
				.collect()
		})
		.collect();
	let mut out = vec![build::table(cols, cells)];
	out.extend(error_lines(&errs));
	Some(if out.len() == 1 {
		out.remove(0)
	} else {
		build::col(out)
	})
}

/// Keys of `stat`'s verbose layouts (GNU, macOS `-x`), longest first where
/// one prefixes another.
const STAT_KEYS: &[&str] = &[
	"File",
	"Size",
	"Blocks",
	"IO Block",
	"FileType",
	"Device type",
	"Device",
	"Inode",
	"Links",
	"Mode",
	"Access",
	"Uid",
	"Gid",
	"Context",
	"Modify",
	"Change",
	"Birth",
];

/// `key: value` pairs of a verbose `stat` line.
fn stat_pairs(text: &str) -> Vec<(String, String)> {
	let mut hits: Vec<(usize, &str, usize)> = Vec::new();
	for (i, _) in text.char_indices() {
		if i > 0 && !text[..i].ends_with(char::is_whitespace) {
			continue;
		}
		let key = STAT_KEYS
			.iter()
			.filter(|k| {
				text[i..]
					.strip_prefix(**k)
					.is_some_and(|r| r.starts_with(": "))
			})
			.max_by_key(|k| k.len());
		if let Some(k) = key {
			hits.push((i, k, i + k.len() + 2));
		}
	}
	let mut out = Vec::new();
	for (n, &(_, key, from)) in hits.iter().enumerate() {
		let to = hits.get(n + 1).map_or(text.len(), |h| h.0);
		let v = text[from..to].trim();
		let (v, extra) = match v.split_once("  ") {
			Some((v, rest)) if !v.contains('(') => (v, Some(rest.trim())),
			_ => (v, None),
		};
		let v = squeeze_parens(v);
		let key = if key == "Access" && v.starts_with('(') {
			"Mode"
		} else {
			key
		};
		let v = if key == "File" { unquote(&v) } else { v };
		out.push((key.to_owned(), v));
		if let Some(x) = extra.filter(|x| !x.is_empty()) {
			out.push(("Type".to_owned(), x.to_owned()));
		}
	}
	out
}

/// `v` with the padding inside parentheses removed (`(  501/   can)` →
/// `(501/can)`).
fn squeeze_parens(v: &str) -> String {
	let mut depth = 0u32;
	v.chars()
		.filter(|&c| {
			match c {
				'(' => depth += 1,
				')' => depth = depth.saturating_sub(1),
				_ => {},
			}
			!(depth > 0 && c == ' ')
		})
		.collect()
}

/// Words of `text`, `"…"` groups kept whole (quotes dropped), with byte
/// offsets.
fn quoted_words(text: &str) -> Vec<(usize, &str)> {
	let mut out = Vec::new();
	let mut rest = text;
	let mut at = 0;
	loop {
		let trimmed = rest.trim_start();
		at += rest.len() - trimmed.len();
		rest = trimmed;
		if rest.is_empty() {
			return out;
		}
		let (word, len) = rest
			.strip_prefix('"')
			.and_then(|r| r.find('"').map(|e| (&r[..e], e + 2)))
			.unwrap_or_else(|| {
				let e = rest.find(char::is_whitespace).unwrap_or(rest.len());
				(&rest[..e], e)
			});
		out.push((at, word));
		at += len;
		rest = &rest[len..];
	}
}

/// macOS `stat`'s default one-line record (`dev ino mode nlink user group rdev
/// size "atime" "mtime" "ctime" "btime" blksize blocks flags name`).
fn stat_record(text: &str) -> Option<(String, Vec<(String, String)>)> {
	let w = quoted_words(text);
	if w.len() < 16 || mode_kind(w[2].1).is_none() {
		return None;
	}
	const KEYS: [(usize, &str); 13] = [
		(2, "Mode"),
		(3, "Links"),
		(4, "Owner"),
		(5, "Group"),
		(7, "Size"),
		(8, "Access"),
		(9, "Modify"),
		(10, "Change"),
		(11, "Birth"),
		(0, "Device"),
		(1, "Inode"),
		(12, "IO Block"),
		(13, "Blocks"),
	];
	let pairs = KEYS
		.iter()
		.map(|(i, k)| ((*k).to_owned(), w[*i].1.to_owned()))
		.collect();
	Some((text[w[15].0..].to_owned(), pairs))
}

/// `stat`: a card of key/values per file (GNU, macOS `-x` and default formats).
fn stat_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	let mut files: Vec<(String, Vec<(String, String)>)> = Vec::new();
	let mut errs = Vec::new();
	for line in lines {
		let t = line.text.as_str();
		if t.trim().is_empty() {
			continue;
		}
		if is_error(t, &ctx.program) {
			errs.push(t);
		} else if let Some(record) = stat_record(t) {
			files.push(record);
		} else {
			let pairs = stat_pairs(t);
			if pairs.is_empty() {
				return None;
			}
			for (k, v) in pairs {
				if k == "File" {
					files.push((v, Vec::new()));
				} else {
					files.last_mut()?.1.push((k, v));
				}
			}
		}
	}
	if files.is_empty() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let mut out: Vec<Node> = files
		.into_iter()
		.take(MAX_ROWS)
		.map(|(name, pairs)| {
			let path = name.split(" -> ").next().unwrap_or(&name).to_owned();
			let items = pairs
				.into_iter()
				.map(|(k, v)| (vec![span(k, "muted")], vec![span(v, "")]))
				.collect();
			build::card(vec![build::path(path, cwd)], vec![build::kv(items)])
		})
		.collect();
	out.extend(error_lines(&errs));
	Some(if out.len() == 1 {
		out.remove(0)
	} else {
		build::col(out)
	})
}

/// `file`: path → description key/values.
fn file_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	let cwd = ctx.cwd.as_deref();
	let mut items = Vec::new();
	for line in lines.iter().filter(|l| !l.text.is_empty()) {
		let (name, desc) = line.text.split_once(": ")?;
		let key = match name.split_once(" (for architecture ") {
			Some((_, arch)) => vec![span(format!("  {}", arch.trim_end_matches(')')), "muted")],
			None => vec![build::path(name, cwd)],
		};
		items.push((key, vec![span(desc.trim_start(), "")]));
	}
	(!items.is_empty()).then(|| build::kv(items))
}

/// `which`/`whereis`/`type`/`command -v`: resolved paths (later ones of the
/// same name marked shadowed), aliases, builtins, functions and misses.
fn which_view(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	let cwd = ctx.cwd.as_deref();
	let mut seen: Vec<String> = Vec::new();
	let mut items = Vec::new();
	let mut add_path = |items: &mut Vec<Item>, p: &str| {
		let base = p.rsplit('/').next().unwrap_or(p).to_owned();
		let shadowed = seen.contains(&base);
		if !shadowed {
			seen.push(base);
		}
		items.push(Item {
			label: vec![build::path(p, cwd)],
			detail: if shadowed {
				vec![span(stencil_i18n::tr!("files.shadowed"), "muted")]
			} else {
				Vec::new()
			},
			icon: Some(Kind::File.icon().to_owned()),
			tone: shadowed.then_some("muted"),
			..Item::default()
		});
	};
	let named =
		|name: &str, what: &str, icon: &str, value: Vec<Span>, tone: Option<&'static str>| Item {
			label: vec![span(name, "strong")],
			detail: vec![span(what, "muted")],
			value,
			icon: Some(icon.to_owned()),
			tone,
		};
	for line in lines {
		let t = line.text.trim();
		if t.is_empty() {
			continue;
		}
		if t.starts_with('/') && !t.contains(' ') {
			add_path(&mut items, t);
			continue;
		}
		if let Some(def) = t.strip_prefix("alias ") {
			let (name, v) = def.split_once('=')?;
			items.push(named(name, "alias", "link", vec![span(unquote(v), "code")], None));
			continue;
		}
		if let Some((name, rest)) = t.split_once(" is ") {
			if let Some(p) = rest
				.strip_prefix("hashed (")
				.and_then(|r| r.strip_suffix(')'))
				.or_else(|| rest.starts_with('/').then_some(rest))
			{
				add_path(&mut items, p);
			} else if let Some(v) = rest
				.strip_prefix("an alias for ")
				.or_else(|| rest.strip_prefix("aliased to "))
			{
				let v = v.trim_start_matches('`').trim_end_matches('\'');
				items.push(named(name, "alias", "link", vec![span(v, "code")], None));
			} else if rest.contains("function") {
				items.push(named(name, "function", "code", Vec::new(), None));
			} else if rest.contains("builtin")
				|| rest.contains("keyword")
				|| rest.contains("reserved word")
			{
				items.push(named(name, "builtin", "terminal", Vec::new(), None));
			} else {
				return None;
			}
			continue;
		}
		if let Some(name) = t.strip_suffix(" not found").or_else(|| {
			t.strip_prefix("which: no ")
				.and_then(|r| r.split(" in ").next())
		}) {
			let name = name.rsplit(": ").next().unwrap_or(name);
			items.push(named(name, "not found", "x-circle", Vec::new(), Some("error")));
			continue;
		}
		if let Some((name, rest)) = t.split_once(':')
			&& !name.contains(' ')
			&& !name.contains('/')
		{
			let rest = rest.trim();
			if let Some(v) = rest.strip_prefix("aliased to ") {
				items.push(named(name, "alias", "link", vec![span(v, "code")], None));
			} else if rest.contains("built-in") || rest.contains("reserved word") {
				items.push(named(name, "builtin", "terminal", Vec::new(), None));
			} else if rest.is_empty() {
				items.push(named(name, "not found", "x-circle", Vec::new(), Some("error")));
			} else if rest.split_whitespace().all(|p| p.starts_with('/')) {
				rest
					.split_whitespace()
					.for_each(|p| add_path(&mut items, p));
			} else {
				return None;
			}
			continue;
		}
		if !t.contains(char::is_whitespace) {
			items.push(named(t, "", "terminal", Vec::new(), None));
			continue;
		}
		return None;
	}
	items.truncate(MAX_ROWS);
	(!items.is_empty()).then(|| build::list(items))
}

#[cfg(test)]
mod tests {
	use std::{fmt::Write, path::Path};

	use serde_json::Value;
	use stencil_term::Invocation;

	use super::*;
	use crate::testing::{find, view};

	/// The files lens for `line` run in the fixture directory.
	fn lens(line: &str) -> Option<Box<dyn Lens>> {
		let run = Invocation { line, typed: line, cwd: Some(Path::new("/tmp/lensdemo")) };
		open(&Command::parse(&run).expect("simple command"))
	}

	/// The final view of `line` over `output`.
	fn run(line: &str, output: &str) -> Option<Node> {
		view(lens(line).expect("recognized"), output, 0)
	}

	/// The plain text of a span list.
	fn plain(spans: &Value) -> String {
		spans
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s["t"].as_str())
			.collect()
	}

	/// Texts of every `text` node, depth-first.
	fn texts(node: &Node) -> Vec<String> {
		find(node, "text")
			.iter()
			.map(|t| plain(&t["p"]["spans"]))
			.collect()
	}

	/// The table's cell text in column `col`, row by row.
	fn column(node: &Node, col: &str) -> Vec<String> {
		let table = find(node, "table")[0];
		table["p"]["rows"]
			.as_array()
			.unwrap()
			.iter()
			.map(|r| {
				let cell = &r["cells"][col];
				plain(cell.get("text").unwrap_or(cell))
			})
			.collect()
	}

	/// Icon names of the short-listing chips, with their labels.
	fn chip_icons(node: &Node) -> Vec<(String, String)> {
		find(node, "icon")
			.iter()
			.map(|i| i["p"]["name"].as_str().unwrap().to_owned())
			.zip(texts(node))
			.map(|(i, t)| (t, i))
			.collect()
	}

	/// Top-level tree node labels and each node's children labels by label.
	fn tree_labels(nodes: &Value) -> Vec<String> {
		nodes
			.as_array()
			.unwrap()
			.iter()
			.map(|n| plain(&n["label"]))
			.collect()
	}

	/// The tree node labeled `label` among `nodes`.
	fn child<'a>(nodes: &'a Value, label: &str) -> &'a Value {
		nodes
			.as_array()
			.unwrap()
			.iter()
			.find(|n| plain(&n["label"]) == label)
			.unwrap_or_else(|| panic!("no {label}"))
	}

	#[test]
	fn short_listing_keeps_spaced_names_whole_and_puts_colored_dirs_first() {
		let node = run("gls --color=always", include_str!("../tests/fixtures/files/gls_short.txt"))
			.expect("view");
		let names = texts(&node);
		assert_eq!(&names[..2], ["docs", "src"]);
		assert!(names.contains(&"my notes.txt".to_owned()));
		assert_eq!(names.len(), 10);
	}

	#[test]
	fn large_short_listing_keeps_late_files_linked_in_the_windowed_view() {
		let mut listing = String::new();
		for i in 0..512 {
			writeln!(listing, "session-{i:04}.log").unwrap();
		}
		let node = run("ls logs", &listing).expect("listing");
		let rows = node["p"]["rows"].as_array().expect("windowed table");
		let last = &rows.last().expect("last file")["cells"]["name"]["text"][0];
		assert_eq!(last["t"], "session-0511.log");
		assert_eq!(last["href"], "file:///tmp/lensdemo/logs/session-0511.log");
	}

	#[test]
	fn glob_listings_link_printed_paths_without_prefixing_the_pattern() {
		for (command, output, expected) in [
			("ls", "a.pdf\n", "a.pdf"),
			("ls data[", "child.pdf\n", "data%5B/child.pdf"),
			("ls data[/archive]", "child.pdf\n", "data%5B/archive%5D/child.pdf"),
			("gls -T 8 -w 80 docs", "child.pdf\n", "docs/child.pdf"),
			("ls notes/?.pdf", "notes/a.pdf\n", "notes/a.pdf"),
			("ls -d [ab].pdf", "a.pdf\nb.pdf\n", "a.pdf"),
			("ls -d docs*", "docs-one\n", "docs-one"),
			("ls 'report[final]'/*.pdf", "report[final]/a.pdf\n", "report%5Bfinal%5D/a.pdf"),
			(r"ls ./report\[final\]*.pdf", "./report[final]-1.pdf\n", "report%5Bfinal%5D-1.pdf"),
			("ls 'docs*'", "a.pdf\n", "docs%2A/a.pdf"),
			("gls -I [a] '[a]'", "child.pdf\n", "%5Ba%5D/child.pdf"),
			(r"ls docs\*", "a.pdf\n", "docs%2A/a.pdf"),
		] {
			let node = run(command, output).expect(command);
			let first = &find(&node, "text")[0]["p"]["spans"][0];
			assert_eq!(first["href"], format!("file:///tmp/lensdemo/{expected}"), "{command}");
		}
		let node =
			run("ls -l notes/*.pdf", "-rw-r--r--  1 sam staff  940 Dec 22 19:41 notes/a.pdf\n")
				.expect("long listing");
		assert_eq!(
			find(&node, "table")[0]["p"]["rows"][0]["cells"]["name"]["text"][0]["href"],
			"file:///tmp/lensdemo/notes/a.pdf"
		);
	}

	#[test]
	fn glob_listings_use_directory_headers_when_present() {
		let node = run("ls *.pdf", "a.pdf\n\nreports.pdf:\nchild.pdf\n").expect("listing");
		let names = find(&node, "text");
		assert_eq!(names[0]["p"]["spans"][0]["href"], "file:///tmp/lensdemo/a.pdf");
		assert_eq!(names[1]["p"]["spans"][0]["href"], "file:///tmp/lensdemo/reports.pdf/child.pdf");
	}

	#[test]
	fn ambiguous_glob_listings_keep_the_terminal_output() {
		// reports.pdf/ could be the sole expansion, and its children can
		// themselves match the glob, with no indication of their parent.
		for (command, output) in [
			("ls *.pdf", "a.pdf\n"),
			("ls *.pdf", "a.pdf\nb.pdf\n"),
			("ls docs*", "child.pdf\n"),
			("eza -I ignore docs*", "child.pdf\n"),
			("ls -- docs*", "child.pdf\n"),
			("ls [!!].pdf", "child.pdf\n"),
			("ls -w *.pdf", "child.pdf\n"),
			("ls -lT *.pdf", "-rw-r--r--  1 can  wheel  2 Oct 29 00:18:00 2026 child.pdf\n"),
			("ls -p *.pdf", "a.pdf/\n"),
			("ls -I -d *.pdf", "a.pdf\n"),
			("ls -I-d *.pdf", "a.pdf\n"),
		] {
			assert!(run(command, output).is_none(), "{command}: {output:?}");
		}
	}

	#[test]
	fn shell_quoted_names_stay_whole() {
		let names = |fixture: &str| {
			let mut names = texts(&run("gls --color=always", fixture).expect("view"));
			names.sort();
			names
		};
		assert_eq!(names(include_str!("../tests/fixtures/files/gls_short_quoted.txt")), [
			"Paradox Interactive",
			"docs",
			"package.json",
			"readme-link",
			"src"
		]);
		assert_eq!(names(include_str!("../tests/fixtures/files/gls_short_quoted_rows.txt")), [
			"Paradox Interactive",
			"big.bin",
			"docs",
			"my notes.txt",
			"readme-link",
			"src"
		]);
		assert_eq!(names(include_str!("../tests/fixtures/files/gls_short_escape.txt")), [
			"Paradox Interactive",
			"docs",
			"package.json",
			"src"
		]);
		assert_eq!(names(include_str!("../tests/fixtures/files/gls_short_apostrophe.txt")), [
			"Bob's notes",
			"a\"b'c",
			"docs",
			"tab\there"
		]);
	}

	#[test]
	fn tab_aligned_bsd_columns_are_recovered() {
		let node = run("ls", include_str!("../tests/fixtures/files/ls_short.txt")).expect("view");
		let mut names = texts(&node);
		names.sort();
		assert_eq!(names, [
			"Cargo.toml",
			"README.md",
			"big.bin",
			"docs",
			"my notes.txt",
			"package.json",
			"photo.png",
			"readme-link",
			"run.sh",
			"src"
		]);
	}

	#[test]
	fn bsd_columns_one_blank_apart_split() {
		let names = |line: &str, fixture: &str| texts(&run(line, fixture).expect("view"));
		// Colors pad to the longest name plus one space: a lone row of two
		// equally long names is one blank apart.
		assert_eq!(names("ls", include_str!("../tests/fixtures/files/ls_short_G_row.txt")), [
			"projects", "Research"
		]);
		let mut rows = names("ls -G", include_str!("../tests/fixtures/files/ls_short_G.txt"));
		rows.sort();
		assert_eq!(rows, [
			"Applications",
			"Desktop",
			"Documents",
			"Downloads",
			"Research",
			"abcdefghijklmno",
			"my file.txt",
			"notes.txt",
			"projects"
		]);
		// Without colors a name one short of a tab stop is one tab cell from the
		// next.
		assert_eq!(names("ls", include_str!("../tests/fixtures/files/ls_short_tab_row.txt")), [
			"abcdefghijklmno",
			"xx",
			"my notes.txt"
		]);
		// A lone name with a space stays whole.
		assert_eq!(names("ls", "my notes.txt\n"), ["my notes.txt"]);
		assert_eq!(names("ls", "ab cd  xyz\n"), ["ab cd", "xyz"]);
	}

	fn view_in(cwd: &Path, line: &str, output: &str) -> Option<Node> {
		let run = Invocation { line, typed: line, cwd: Some(cwd) };
		let lens = open(&Command::parse(&run).expect("simple command")).expect("recognized");
		view(lens, output, 0)
	}

	#[test]
	fn bsd_split_directories_read_as_directories() {
		let dir = std::env::temp_dir().join(format!("stencil-lens-ls-{}", std::process::id()));
		for d in ["projects", "Research"] {
			std::fs::create_dir_all(dir.join(d)).expect("mkdir");
		}
		let line = "ls";
		let run = Invocation { line, typed: line, cwd: Some(&dir) };
		let lens = open(&Command::parse(&run).expect("simple command")).expect("recognized");
		let node = view(lens, include_str!("../tests/fixtures/files/ls_short_G_row.txt"), 0);
		std::fs::remove_dir_all(&dir).expect("cleanup");
		assert_eq!(chip_icons(&node.expect("view")), [
			("projects".into(), "folder".into()),
			("Research".into(), "folder".into())
		]);
	}

	#[test]
	fn bsd_spaced_names_on_disk_stay_whole() {
		let dir =
			std::env::temp_dir().join(format!("stencil-lens-ls775-spaced-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		for name in ["Waypoint Demo Vault", "Application Support", "hello world"] {
			std::fs::create_dir_all(dir.join(name)).expect("mkdir");
		}
		let names = |line: &str, output: &str| texts(&view_in(&dir, line, output).expect("view"));
		assert_eq!(names("ls", "Waypoint Demo Vault\n"), ["Waypoint Demo Vault"]);
		assert_eq!(names("ls -F", "Waypoint Demo Vault/\n"), ["Waypoint Demo Vault"]);
		assert_eq!(names("ls -dF 'Application Support'", "Application Support/\n"), [
			"Application Support"
		]);
		assert_eq!(names("ls -d App*", "Application Support\n"), ["Application Support"]);
		assert_eq!(names("ls -G", "Application Support\n"), ["Application Support"]);
		assert_eq!(names("ls -G", concat!("hello world", "          ", "Waypoint Demo Vault\n"),), [
			"hello world",
			"Waypoint Demo Vault"
		]);
		assert_eq!(names("ls", "Waypoint Demo Vault\nhello world\n"), [
			"Waypoint Demo Vault",
			"hello world"
		]);
		std::fs::remove_dir_all(&dir).expect("cleanup");
	}

	#[test]
	fn bsd_listing_dir_from_args_and_headers_resolves_splits() {
		let dir =
			std::env::temp_dir().join(format!("stencil-lens-ls775-paths-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		let sub = dir.join("Waypoint Demo Vault");
		for name in ["projects", "Research"] {
			std::fs::create_dir_all(sub.join(name)).expect("mkdir");
		}
		assert_eq!(
			texts(&view_in(&dir, "ls \"Waypoint Demo Vault\"", "projects Research\n").expect("view"),),
			["projects", "Research"]
		);
		assert_eq!(
			texts(
				&view_in(&dir, "ls -R", "Waypoint Demo Vault:\nprojects Research\n",).expect("view"),
			),
			["projects", "Research"]
		);
		assert_eq!(
			texts(&view_in(&dir.join("missing"), "ls", "projects Research\n").expect("view")),
			["projects", "Research"]
		);
		// One entry disappeared before the command finished. Neither the
		// surviving directory nor the stale name is a single spaced name.
		std::fs::remove_dir(sub.join("Research")).expect("remove entry");
		assert_eq!(texts(&view_in(&sub, "ls -G", "projects Research\n").expect("view")), [
			"projects", "Research"
		]);
		std::fs::remove_dir_all(&dir).expect("cleanup");
	}

	#[cfg(unix)]
	#[test]
	fn file_types_override_colors_but_missing_names_keep_theirs() {
		let dir = std::env::temp_dir().join(format!("stencil-lens-ls-types-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("nested/subdir")).unwrap();
		std::os::unix::fs::symlink("nested", dir.join("link")).unwrap();
		let mut entries = Vec::new();
		for i in 0..64 {
			let name = format!("file-{i}");
			std::fs::write(dir.join(&name), []).unwrap();
			entries.push(entry(&name, Some(Kind::Dir), false));
		}
		entries.extend([
			entry("nested", None, false),
			entry("link", Some(Kind::Dir), false),
			entry("missing", Some(Kind::Dir), false),
			entry("nested/subdir", None, false),
		]);
		stat_kinds(&mut entries, &dir);
		std::fs::remove_dir_all(dir).unwrap();
		assert!(entries[..64].iter().all(|e| e.kind == Kind::File));
		assert_eq!(entries[64..].iter().map(|e| e.kind).collect::<Vec<_>>(), [
			Kind::Dir,
			Kind::File,
			Kind::Dir,
			Kind::Dir
		]);
	}

	#[test]
	fn classify_indicators_set_kinds_and_are_stripped() {
		let node =
			run("ls -aF", include_str!("../tests/fixtures/files/ls_short_F.txt")).expect("view");
		let icons = chip_icons(&node);
		assert_eq!(&icons[..4], [
			(".".into(), "folder".into()),
			("..".into(), "folder".into()),
			("docs".into(), "folder".into()),
			("src".into(), "folder".into())
		]);
		assert!(icons.contains(&("run.sh".into(), "file".into())));
		assert!(icons.contains(&("readme-link".into(), "file".into())));
	}

	#[test]
	fn inconsistent_columns_decline() {
		assert!(run("ls", "alpha  beta gamma\ndelta epsilon  zeta\n").is_none());
	}

	#[test]
	fn long_listing_reads_symlinks_sizes_and_puts_dirs_first() {
		let node = run("ls -la", include_str!("../tests/fixtures/files/ls_la.txt")).expect("view");
		let names = column(&node, "name");
		assert_eq!(names.len(), 13);
		assert!(
			names[..4]
				.iter()
				.all(|n| [".", "..", "docs", "src"].iter().any(|d| n.ends_with(d)))
		);
		assert!(names.iter().any(|n| n.ends_with("readme-link → README.md")));
		let sizes = column(&node, "size");
		let big = names.iter().position(|n| n.ends_with("big.bin")).unwrap();
		assert_eq!(sizes[big], "307200");
		let rows = find(&node, "table")[0]["p"]["rows"].as_array().unwrap();
		assert_eq!(
			rows[big]["cells"]["bar"],
			json!({ "meter": { "value": 1.0 } }),
			"the largest file fills its meter"
		);
		let small = names.iter().position(|n| n.ends_with("README.md")).unwrap();
		let share = rows[small]["cells"]["bar"]["meter"]["value"]
			.as_f64()
			.unwrap();
		assert!(share > 0.0 && share < 0.01, "sizes scale to the largest file: {share}");
		assert_eq!(rows[0]["cells"]["bar"], json!([]), "directories get no meter");
		assert_ne!(column(&node, "modified")[big], "Sep 30 00:53", "dates read relative to now");
		assert!(column(&node, "mode")[big].starts_with("-rw-r--r--"));
		assert_eq!(rows[big]["cells"]["mode"][0]["s"], "muted");

		let node = run("gls -la --color=always", include_str!("../tests/fixtures/files/gls_la.txt"))
			.expect("view");
		let names = column(&node, "name");
		assert_eq!(names.len(), 13);
		assert!(names.iter().any(|n| n.ends_with("readme-link → README.md")));
	}

	/// The name of each table row, chip and tree node (its first path span),
	/// with the row or label it heads.
	fn listed(node: &Node) -> Vec<(String, Value)> {
		fn named(spans: &Value) -> Option<String> {
			let path = spans
				.as_array()?
				.iter()
				.find(|s| s["s"].as_str().is_some_and(|s| s.starts_with("path")))?;
			path["t"].as_str().map(str::to_owned)
		}
		fn walk(nodes: &Value, out: &mut Vec<(String, Value)>) {
			for n in nodes.as_array().into_iter().flatten() {
				out.extend(named(&n["label"]).map(|name| (name, n["label"].clone())));
				walk(&n["children"], out);
			}
		}
		let mut out = Vec::new();
		for table in find(node, "table") {
			for row in table["p"]["rows"].as_array().into_iter().flatten() {
				let name = &row["cells"]["name"]["text"];
				out.extend(named(name).map(|name| (name, row["cells"].clone())));
			}
		}
		for tree in find(node, "tree") {
			walk(&tree["p"]["nodes"], &mut out);
		}
		for text in find(node, "text") {
			out.extend(named(&text["p"]["spans"]).map(|name| (name, text.clone())));
		}
		out
	}

	/// Every case `listings.sh` captured in `listings.txt` (`$ TAGS COMMAND`
	/// and what it printed): recognized, every entry listed once, and, in long
	/// listings, directories from the mode (unless `nomode`), sizes (unless
	/// `nosize`), dates (unless `nodate`) and git status (with `git`) read.
	/// TAGS also name the entries: `base` (the directory), `all` (with dot
	/// files), `dots` (with `.` and `..`), `dirs`, `pair` (two listed
	/// directories), `rec` and `tree` (with the subdirectories' entries).
	#[test]
	fn listing_corpus() {
		const BASE: [&str; 11] = [
			"app.log",
			"big.bin",
			"docs",
			"my notes.txt",
			"new.txt",
			"readme-link",
			"README.md",
			"run.sh",
			"src",
			"staged.txt",
			"sub",
		];
		let corpus = include_str!("../tests/fixtures/files/listings.txt");
		let mut cases: Vec<(&str, String)> = Vec::new();
		for l in corpus.lines() {
			match (l.strip_prefix("$ "), cases.last_mut()) {
				(Some(head), _) => cases.push((head, String::new())),
				(None, Some((_, out))) => {
					out.push_str(l);
					out.push('\n');
				},
				(None, None) => panic!("output before the first case"),
			}
		}
		assert!(cases.len() > 100, "{} cases", cases.len());
		let check = |tags: &[&str], line: &str, output: &str| -> Result<(), String> {
			let on = |t: &str| tags.contains(&t);
			let lens = lens(line).ok_or("not recognized")?;
			let want_id = if on("tree") { "files.tree" } else { "files.ls" };
			if lens.id() != want_id {
				return Err(format!("lens {}", lens.id()));
			}
			let node = view(lens, output, 0).ok_or("no view")?;
			let rows = listed(&node);
			let mut names: Vec<&str> = rows.iter().map(|(n, _)| n.as_str()).collect();
			names.sort_unstable();
			let mut want: Vec<&str> = match () {
				() if on("dirs") => vec!["docs", "src", "sub"],
				() if on("pair") => vec!["docs", "src"],
				() if on("tree") => [&BASE[..], &[".", "main.rs", "deep"]].concat(),
				() if on("rec") => [&BASE[..], &["main.rs", "deep"]].concat(),
				() if on("all") => [&BASE[..], &[".git", ".gitignore"]].concat(),
				() if on("dots") => [&BASE[..], &[".git", ".gitignore", ".", ".."]].concat(),
				() => BASE.to_vec(),
			};
			want.sort_unstable();
			if names != want {
				return Err(format!("names {names:?}"));
			}
			let row = |name: &str| {
				let found = rows.iter().find(|(n, _)| n == name).map(|r| r.1.clone());
				found.ok_or_else(|| format!("no {name} row"))
			};
			let text = |v: &Value| plain(v);
			if on("git") {
				let (readme, staged) = if on("tree") {
					(text(&row("README.md")?), text(&row("staged.txt")?))
				} else {
					(text(&row("README.md")?["git"]), text(&row("staged.txt")?["git"]))
				};
				let read = if line.contains("git-repos") {
					!readme.is_empty()
				} else {
					readme.contains('M') && staged.contains('N')
				};
				if !read {
					return Err(format!("git column {readme:?} {staged:?}"));
				}
			}
			if find(&node, "table").is_empty() {
				return Ok(());
			}
			let cell = |name: &str, col: &str| row(name).map(|r| r[col].clone());
			if !on("nomode") {
				let docs = cell("docs", "name")?;
				let dir = docs["text"]
					.as_array()
					.into_iter()
					.flatten()
					.any(|s| s["s"] == "path strong");
				if !dir {
					return Err("docs isn't a directory".into());
				}
			}
			let fullest = json!({ "meter": { "value": 1.0 } });
			if names.contains(&"big.bin") && !on("nosize") && cell("big.bin", "bar")? != fullest {
				return Err(format!("size {:?}", text(&cell("big.bin", "size")?)));
			}
			if !on("nodate") && text(&cell("docs", "modified")?) != "Jan 2024" {
				return Err(format!("date {:?}", text(&cell("docs", "modified")?)));
			}
			Ok(())
		};
		let failures: Vec<String> = cases
			.iter()
			.filter_map(|(head, output)| {
				let (tags, line) = head.split_once(' ').expect("tags and command");
				let tags: Vec<&str> = tags.split(',').collect();
				check(&tags, line, output)
					.err()
					.map(|e| format!("{line}: {e}"))
			})
			.collect();
		assert!(failures.is_empty(), "{} failing:\n{}", failures.len(), failures.join("\n"));
	}

	#[test]
	fn human_sizes_and_eza_long_layout_parse() {
		let node = run("ls -lah", include_str!("../tests/fixtures/files/ls_lah.txt")).expect("view");
		assert!(column(&node, "size").contains(&"300K".to_owned()));
		let node = run("eza -l", include_str!("../tests/fixtures/files/eza_long.txt")).expect("view");
		let names = column(&node, "name");
		assert!(names[0].ends_with("docs") && names[1].ends_with("src"));
		assert!(names.iter().any(|n| n.ends_with("my notes.txt")));
		assert!(column(&node, "owner")[0].starts_with("can"));
	}

	#[test]
	fn a_long_listing_whose_names_cannot_line_up_prints_raw() {
		let output = concat!(
			".rw-r--r-- 1 a 1 Jan 00:00 x\n",
			".rw-r--r-- 100000000000000 verylongusername unk foo\n"
		);
		assert_eq!(run("eza -l", output), None);
	}

	#[test]
	fn eza_long_rows_under_another_command_read_as_a_table() {
		let dirs = concat!(
			"drwxr-xr-x - me 21 Dec 17:26 alpha\n",
			"drwxr-xr-x - me 21 Dec 17:26 beta\n",
			"drwxr-xr-x - me 21 Dec 17:26 delta\n",
			"drwxr-xr-x - me 21 Dec 17:26 gamma\n",
		);
		let mixed = concat!(
			"drwxr-xr-x   - me  3 Dec 17:26 docs\n",
			".rw-r--r-- 940 me 21 Dec 17:26 'my notes.txt'\n",
			"lrwxrwxrwx   - me 21 Dec 17:26 link -> my notes.txt\n",
		);
		// Sizes without a unit, which `ls`'s link count could be taken for.
		let files = ".rw-r--r-- 940 me 21 Dec 17:26 a.txt\n.rw-r--r--  12 me 21 Dec 17:26 b.txt\n";
		let icons = concat!(
			"drwxr-xr-x - me 21 Dec 17:26 \u{e5ff} alpha\n",
			".rw-r--r-- 2 me 21 Dec 17:26 \u{f15b} b.txt\n",
		);
		for line in ["ls", "ls -l", "ls -1", "ll", "la", "eza"] {
			for (output, names, sizes) in [
				(dirs, &["alpha", "beta", "delta", "gamma"][..], &["-", "-", "-", "-"][..]),
				(mixed, &["docs", "my notes.txt", "link → my notes.txt"], &["-", "940", "-"]),
				(files, &["a.txt", "b.txt"], &["940", "12"]),
				(icons, &["alpha", "b.txt"], &["-", "2"]),
			] {
				let node = run(line, output).unwrap_or_else(|| panic!("{line}: printed raw\n{output}"));
				let read = column(&node, "name");
				assert_eq!(read.len(), names.len(), "{line}: {read:?}");
				for (read, name) in read.iter().zip(names) {
					assert!(read.ends_with(name), "{line}: {read:?} isn't {name:?}");
				}
				assert_eq!(column(&node, "size"), sizes, "{line}");
				assert!(column(&node, "owner").iter().all(|o| o == "me"), "{line}");
			}
		}
	}

	#[test]
	fn long_rows_with_columns_the_command_does_not_name_print_raw() {
		for output in [
			// eza --git, --group, --links, --header, --inode, --tree, --grid
			"drwxr-xr-x - me 21 Dec 17:26 -- alpha\ndrwxr-xr-x - me 21 Dec 17:26 -- beta\n",
			"drwxr-xr-x - me users 21 Dec 17:26 alpha\ndrwxr-xr-x - me users 21 Dec 17:26 beta\n",
			"drwxr-xr-x 2 - me 21 Dec 17:26 alpha\ndrwxr-xr-x 2 - me 21 Dec 17:26 beta\n",
			".rw-r--r-- 1 940 me 21 Dec 17:26 a.txt\n.rw-r--r-- 1  12 me 21 Dec 17:26 b.txt\n",
			"Permissions Size User Date Modified Name\ndrwxr-xr-x     - me   21 Dec 17:26  alpha\n",
			"1234 drwxr-xr-x - me 21 Dec 17:26 alpha\n1235 drwxr-xr-x - me 21 Dec 17:26 beta\n",
			"drwxr-xr-x - me 21 Dec 17:26 .\ndrwxr-xr-x - me 21 Dec 17:26 └── alpha\n",
			"drwxr-xr-x - me 21 Dec 17:26 alpha    drwxr-xr-x - me 21 Dec 17:26 beta\n",
			// eza --group --no-filesize, -F, a name with an arrow, a warning
			"drwxr-xr-x alice staff 21 Dec 17:26 docs\n",
			".rwxr-xr-x 940 me 21 Dec 17:26 run.sh*\n",
			".rw-r--r-- 940 me 21 Dec 17:26 'A -> B'\n",
			".rw-r--r-- 940 me 21 Dec 17:26 'A ⇒ B'\n",
			"drwxr-xr-x - me 21 Dec 17:26 docs\n  warning: incomplete results\n",
			// lsd -l
			"drwxr-xr-x me me 4.0 KB Mon Dec 21 17:26:00 2026 alpha\n",
		] {
			for line in ["ls", "ls -1", "ls -l", "eza"] {
				assert_eq!(run(line, output), None, "{line}: {output}");
			}
		}
	}

	#[test]
	fn eza_short_option_values_are_not_read_as_flags() {
		let output =
			".rw-r--r--  940 sam 22 Dec 19:41 notes.md\ndrwxr-xr-x    - sam 19 Dec 15:33 docs\n";
		for line in [
			"eza -l -s=age",
			"eza -l -s=size",
			"eza -l -ssize",
			"eza -ls size",
			"eza -l -s age",
			"eza -l -I=skip",
		] {
			let node = run(line, output).unwrap_or_else(|| panic!("{line}: printed raw"));
			assert_eq!(column(&node, "owner"), ["sam", "sam"], "{line}");
			let names = column(&node, "name");
			let sorted = !line.contains("-I");
			assert_eq!(names[0].ends_with("notes.md"), sorted, "{line}: {names:?}");
		}
	}

	#[test]
	fn listing_dates_read_relative_to_now() {
		let now = DateTime::new(2026, 9, 30, 12, 0, 0, 0).unwrap();
		let at = |d: &str| modified(d, now);
		assert_eq!(at("Sep 30 12:00"), "now");
		assert_eq!(at("Sep 30 11:59"), "1m");
		assert_eq!(at("Sep 30 11:55"), "5m");
		assert_eq!(at("Sep 30 09:00"), "3h");
		assert_eq!(at("30 Sep 00:53"), "11h", "day-first locales");
		assert_eq!(at("Sep 28 12:00"), "2d");
		assert_eq!(at("Sep 30 11:10:15 2026"), "49m", "BSD -T");
		assert_eq!(at("2026-09-02 12:00:00.000000000 +0200"), "4w", "ISO / --full-time");
		assert_eq!(at("Jun 1 08:00"), "4mo");
		assert_eq!(at("Feb 12 2026"), "Feb 12", "beyond six months: the day");
		assert_eq!(at("Sep 12  2024"), "Sep 2024", "another year: month and year");
		// No year: a date more than a day ahead is last year's (ls shows the
		// clock within six months).
		assert_eq!(listing_time("Dec 24 10:00", now).map(|t| t.year()), Some(2025));
		assert_eq!(at("Oct 1 11:00"), "Oct 1 11:00", "ahead of now: as printed");
		assert_eq!(at("30 sept. 2026"), "12h");
		assert_eq!(at("gestern"), "gestern");
	}

	#[test]
	fn recursive_listing_gets_a_section_per_directory() {
		let node = run("gls -R --color=always", include_str!("../tests/fixtures/files/ls_R.txt"))
			.expect("view");
		let heads: Vec<String> = find(&node, "section")
			.iter()
			.map(|s| plain(&s["p"]["head"]))
			.collect();
		assert_eq!(heads, [".  10", "./docs  1", "./src  2", "./src/nested  1"]);
	}

	#[test]
	fn format_changing_flags_decline() {
		for line in [
			"ls --zero",
			"gls -l --format=commas --zero",
			"eza --code",
			"lsd -l --blocks name,size",
			"find . -print0",
			"find . -name x -exec rm {} \\;",
			"fd -0 x",
			"stat -c %s x",
			"tree -J",
		] {
			assert!(lens(line).is_none(), "{line}");
		}
		assert!(lens("ls -la").is_some() && lens("ll").is_some() && lens("command -v git").is_some());
	}

	#[test]
	fn tree_nests_unicode_and_ascii_guides() {
		let node = run("tree -C", include_str!("../tests/fixtures/files/tree.txt")).expect("view");
		let roots = &find(&node, "tree")[0]["p"]["nodes"];
		assert_eq!(tree_labels(roots), ["."]);
		let top = &child(roots, ".")["children"];
		assert_eq!(top.as_array().unwrap().len(), 10);
		let src = child(top, "src");
		assert_eq!(src["open"], true);
		let nested = child(&src["children"], "nested");
		assert_eq!(nested["open"], false);
		assert_eq!(nested["icon"], "folder");
		assert_eq!(tree_labels(&nested["children"]), ["lib.rs"]);
		assert!(tree_labels(top).contains(&"readme-link → README.md".to_owned()));
		let badges: Vec<&str> = find(&node, "badge")
			.iter()
			.map(|b| b["p"]["text"].as_str().unwrap())
			.collect();
		assert_eq!(badges, ["4 directories", "11 files"]);

		let node =
			run("tree -L 1 -a", include_str!("../tests/fixtures/files/tree_L.txt")).expect("view");
		let top = &child(&find(&node, "tree")[0]["p"]["nodes"], ".")["children"];
		assert_eq!(top.as_array().unwrap().len(), 11);
		assert_eq!(child(top, "my notes.txt")["icon"], "file");
		assert_eq!(child(top, "docs")["icon"], "folder");
	}

	#[test]
	fn long_tree_keeps_its_top_and_counts_directories_by_their_children() {
		// eza: no counts line, no colors here; 60 directories of 99 files each.
		use std::fmt::Write as _;
		let mut out = String::from(".\n");
		for d in 0..60 {
			let _ = writeln!(out, "├── d{d:02}");
			for f in 0..99 {
				let _ = writeln!(out, "│   ├── f{f:02}.txt");
			}
		}
		let node = run("eza --tree", &out).expect("view");
		let roots = &find(&node, "tree")[0]["p"]["nodes"];
		assert_eq!(tree_labels(roots), ["."]);
		let top = &child(roots, ".")["children"];
		assert_eq!(child(top, "d00")["icon"], "folder");
		assert_eq!(tree_labels(&child(top, "d00")["children"]).len(), 99);
		let shown = top
			.as_array()
			.unwrap()
			.iter()
			.map(|d| 1 + d["children"].as_array().unwrap().len())
			.sum::<usize>();
		assert_eq!(1 + shown, MAX_ROWS);
		assert!(texts(&node).contains(&format!("… {} more (Raw shows everything)", 6001 - MAX_ROWS)));
		let badges: Vec<&str> = find(&node, "badge")
			.iter()
			.map(|b| b["p"]["text"].as_str().unwrap())
			.collect();
		assert_eq!(badges, ["60 directories", "5940 files"]);
	}

	#[test]
	fn find_results_group_by_directory() {
		let node = run("find . -name '*.rs'", include_str!("../tests/fixtures/files/find.txt"))
			.expect("view");
		assert_eq!(find(&node, "badge")[0]["p"]["text"], "4 paths");
		let nodes = &find(&node, "tree")[0]["p"]["nodes"];
		assert_eq!(tree_labels(nodes), ["docs", "src", "README.md"]);
		assert_eq!(tree_labels(&child(nodes, "src")["children"]), ["nested", "main.rs"]);
	}

	#[test]
	fn fd_marks_directories_and_merges_single_directory_chains() {
		let node = run("fd", include_str!("../tests/fixtures/files/fd.txt")).expect("view");
		let nodes = &find(&node, "tree")[0]["p"]["nodes"];
		assert_eq!(child(nodes, "docs")["icon"], "folder");
		let node =
			run("find /tmp/lensdemo", "/tmp/lensdemo/a/b/c/d.rs\n/tmp/lensdemo/e.md\n").expect("view");
		assert_eq!(tree_labels(&find(&node, "tree")[0]["p"]["nodes"]), ["a/b/c", "e.md"]);
	}

	#[test]
	fn du_sorts_by_size_and_lifts_the_parent_as_total() {
		let node = run("du -sh *", include_str!("../tests/fixtures/files/du_sh.txt")).expect("view");
		assert_eq!(&column(&node, "path")[..2], ["big.bin", "src"]);
		assert_eq!(&column(&node, "size")[..2], ["300K", "8.0K"]);
		let rows = find(&node, "table")[0]["p"]["rows"].as_array().unwrap();
		assert_eq!(rows.len(), 10);
		assert_eq!(rows[0]["cells"]["bar"]["meter"]["value"], 1.0);
		let src = rows[1]["cells"]["bar"]["meter"]["value"].as_f64().unwrap();
		assert!((src - 8.0 / 300.0).abs() < 1e-3, "meters scale to the largest: {src}");
		assert!(!texts(&node).iter().any(|t| t.starts_with("Total")));

		let node =
			run("du -h -d 1 .", include_str!("../tests/fixtures/files/du_d1.txt")).expect("view");
		assert_eq!(texts(&node)[0], "Total 324K  .");
		assert_eq!(column(&node, "path"), ["./src", "./docs"]);
		assert_eq!(column(&node, "size"), ["8.0K", "0B"]);
	}

	#[test]
	fn dust_keeps_its_tree_largest_first_either_way_up() {
		let node = run("dust", include_str!("../tests/fixtures/files/dust.txt")).expect("view");
		assert_eq!(texts(&node)[0], "Total 312Ki  .");
		let nodes = &find(&node, "tree")[0]["p"]["nodes"];
		assert_eq!(tree_labels(nodes), [
			"big.bin  300Ki  96%",
			"src  8.0Ki  3%",
			"README.md  4.0Ki  1%"
		]);
		let src = &child(nodes, "src  8.0Ki  3%")["children"];
		assert_eq!(tree_labels(src), ["nested  4.0Ki  1%", "main.rs  4.0Ki  1%"]);
		assert_eq!(tree_labels(&child(src, "nested  4.0Ki  1%")["children"]), ["lib.rs  4.0Ki  1%"]);

		let reversed =
			run("dust -r", include_str!("../tests/fixtures/files/dust_r.txt")).expect("view");
		assert_eq!(find(&reversed, "tree")[0], find(&node, "tree")[0]);
		assert_eq!(texts(&reversed)[0], "Total 312Ki  .");
	}

	#[test]
	fn wc_columns_follow_flags_and_mark_the_total() {
		let node =
			run("wc src/main.rs", include_str!("../tests/fixtures/files/wc.txt")).expect("view");
		assert_eq!(column(&node, "path"), [
			"src/main.rs",
			"src/nested/lib.rs",
			"README.md",
			"my notes.txt",
			"total"
		]);
		assert_eq!(column(&node, "bytes"), ["13", "2", "10", "4", "29"]);
		let node =
			run("wc -l src/main.rs README.md", include_str!("../tests/fixtures/files/wc_l.txt"))
				.expect("view");
		let cols: Vec<&str> = find(&node, "table")[0]["p"]["cols"]
			.as_array()
			.unwrap()
			.iter()
			.map(|c| c["id"].as_str().unwrap())
			.collect();
		assert_eq!(cols, ["path", "lines"]);
		assert_eq!(column(&node, "lines"), ["1", "2", "3"]);
	}

	/// Key/value text pairs of every `kv` node.
	fn pairs(node: &Node) -> Vec<(String, String)> {
		find(node, "kv")
			.iter()
			.flat_map(|kv| kv["p"]["items"].as_array().unwrap().iter())
			.map(|i| (plain(&i["k"]), plain(&i["v"])))
			.collect()
	}

	#[test]
	fn stat_reads_gnu_macos_verbose_and_record_formats() {
		let gnu = run("stat README.md big.bin", include_str!("../tests/fixtures/files/stat_gnu.txt"))
			.expect("view");
		assert_eq!(find(&gnu, "card").len(), 2);
		let p = pairs(&gnu);
		assert!(p.contains(&("Size".into(), "10".into())));
		assert!(p.contains(&("Type".into(), "regular file".into())));
		assert!(p.contains(&("Mode".into(), "(0644/-rw-r--r--)".into())));
		assert!(p.contains(&("Uid".into(), "(501/can)".into())));

		let x = run("stat -x README.md", include_str!("../tests/fixtures/files/stat_x.txt"))
			.expect("view");
		assert_eq!(plain(&find(&x, "card")[0]["p"]["head"]), "README.md");
		assert!(pairs(&x).contains(&("FileType".into(), "Regular File".into())));

		let mac = run("stat README.md big.bin", include_str!("../tests/fixtures/files/stat_mac.txt"))
			.expect("view");
		let heads: Vec<String> = find(&mac, "card")
			.iter()
			.map(|c| plain(&c["p"]["head"]))
			.collect();
		assert_eq!(heads, ["README.md", "big.bin"]);
		assert!(pairs(&mac).contains(&("Modify".into(), "Sep 30 00:53:56 2026".into())));
	}

	#[test]
	fn file_pairs_paths_with_descriptions() {
		let node =
			run("file README.md", include_str!("../tests/fixtures/files/file.txt")).expect("view");
		assert!(pairs(&node).contains(&("docs".into(), "directory".into())));
	}

	#[test]
	fn which_marks_shadowed_paths_and_reads_type_and_whereis() {
		let node =
			run("which -a git ls", include_str!("../tests/fixtures/files/which.txt")).expect("view");
		let items = find(&node, "item");
		assert_eq!(items.len(), 4);
		assert_eq!(plain(&items[1]["p"]["detail"]), "shadowed");
		assert_eq!(plain(&items[3]["p"]["detail"]), "");
		let node =
			run("type -a git ls", include_str!("../tests/fixtures/files/type.txt")).expect("view");
		assert_eq!(find(&node, "item").len(), 5);
		let node =
			run("whereis ls git", include_str!("../tests/fixtures/files/whereis.txt")).expect("view");
		assert_eq!(plain(&find(&node, "item")[1]["p"]["label"]), "/usr/share/man/man1/ls.1");
		let node = run(
			"type ll cd nope",
			"ll is an alias for ls -lh\ncd is a shell builtin\nnope not found\n",
		)
		.expect("view");
		let details: Vec<String> = find(&node, "item")
			.iter()
			.map(|i| plain(&i["p"]["detail"]))
			.collect();
		assert_eq!(details, ["alias", "builtin", "not found"]);
		assert!(run("type f", "f is a function\nf () {\n  echo hi\n}\n").is_none());
	}
	#[test]
	fn finish_only_files_lenses_skip_live_ticks() {
		for cmd in ["ls -la", "wc -l a.txt", "stat a.txt", "file a.txt", "which ls"] {
			let mut l = lens(cmd).expect("recognized");
			assert!(!l.live(), "{cmd} should be non-live");
			assert!(!l.dirty(), "{cmd} should not be dirty while running");
			assert!(l.view().is_none(), "{cmd} should return None while running");
		}
	}

	#[test]
	fn streaming_tree_find_du_match_batch_and_parse_once() {
		let cases = [
			("tree", include_str!("../tests/fixtures/files/tree.txt")),
			("find .", include_str!("../tests/fixtures/files/find.txt")),
			("fd", include_str!("../tests/fixtures/files/fd.txt")),
			("du -sh *", include_str!("../tests/fixtures/files/du_sh.txt")),
			("du -d 1 -h", include_str!("../tests/fixtures/files/du_d1.txt")),
		];
		for (cmd, fixture) in cases {
			let all = crate::testing::lines(fixture);
			let batch = run(cmd, fixture).expect("batch view");
			let mut l = lens(cmd).expect("recognized");
			assert!(l.live(), "{cmd} should be live");
			for (i, line) in all.iter().enumerate() {
				l.line(line);
				let tail = all[i + 1..(i + 4).min(all.len())].to_vec();
				l.tail(tail);
				let _ = l.view();
			}
			l.finish(0);
			assert_eq!(l.view().expect("streamed view"), batch, "{cmd}");
		}

		let tree_lines = crate::testing::lines(include_str!("../tests/fixtures/files/tree.txt"));
		let mut ts = TreeStream::new(Ctx::default());
		for (i, line) in tree_lines.iter().enumerate() {
			ts.push(line);
			let _ = ts.view(&tree_lines[i + 1..(i + 3).min(tree_lines.len())], None);
		}
		assert_eq!(
			ts.parsed_lines,
			tree_lines
				.iter()
				.filter(|l| !l.text.trim().is_empty())
				.count()
		);

		let find_lines = crate::testing::lines(include_str!("../tests/fixtures/files/find.txt"));
		let mut fs = FindStream::new(Ctx { program: "find".into(), ..Ctx::default() });
		for (i, line) in find_lines.iter().enumerate() {
			fs.push(line);
			let _ = fs.view(&find_lines[i + 1..(i + 3).min(find_lines.len())], None);
		}
		assert_eq!(fs.parsed_lines, find_lines.iter().filter(|l| !l.text.is_empty()).count());

		let du_lines = crate::testing::lines(include_str!("../tests/fixtures/files/du_d1.txt"));
		let mut ds = DuStream::new(Ctx { program: "du".into(), ..Ctx::default() });
		for (i, line) in du_lines.iter().enumerate() {
			ds.push(line);
			let _ = ds.view(&du_lines[i + 1..(i + 3).min(du_lines.len())], None);
		}
		assert_eq!(
			ds.parsed_lines,
			du_lines
				.iter()
				.filter(|l| !l.text.trim().is_empty())
				.count()
		);
	}
}

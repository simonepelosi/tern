//! Long listings (`ls -l`, `eza -l`, `lsd -l`): the columns before each name
//! read into [`Meta`], whichever columns flags add, drop or reorder.
//!
//! A row reads left to right along its [`Layout`]: columns by position, a
//! timestamp by its printed shape, then the name. A timestamp of a shape
//! nothing here reads (a locale's `%c`, a style set in the environment or a
//! config file) has the row read from the right instead: these programs
//! quote names with spaces, so the name is the last shell word, or the one
//! before the link arrow. Each program pads every column before the name, so
//! all names of a listing start in one column, which [`rows`] holds each row
//! to: that mends names a right-to-left read split (BSD `ls` doesn't quote)
//! and gives tree guides their indentation.

use stencil_term::OutputLine;

use super::{Kind, bytes, has, mode_kind, shell_words, value, words};
use crate::Ctx;

/// Words of a row with their byte offsets in its line.
type Words<'t> = [(usize, &'t str)];

/// The columns a long listing prints before each name, by program and flags.
pub(super) struct Layout {
	/// The columns in order.
	cols:   Vec<Col>,
	/// How a timestamp reads.
	style:  Style,
	/// Entries side by side (`eza -lG`), each starting with its permissions.
	grid:   bool,
	/// A header line names the columns (eza `-h`, lsd `--header`).
	header: bool,
	/// A tree (`eza -lT`, `lsd -l --tree`): guides lead each name.
	tree:   bool,
}

/// A column before the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
	/// One word the view doesn't show: inode, octal mode, links, blocks,
	/// flags, line counts.
	Skip,
	/// Up to two words before the permissions (`ls -is`'s inode and blocks).
	Prefix,
	/// Permissions: `drwxr-xr-x`, eza's `.rw-r--r--`, lsd's `d0755`.
	Mode,
	/// Size: one word (`4.0K`, `307,200`, eza's `-` for a directory and `3,2`
	/// for a device), with `unit` also lsd's number and unit (`300 KB`).
	Size { unit: bool },
	/// Owner.
	User,
	/// Group, blank when `optional` (eza `--smart-group` beside an owner of
	/// the same name).
	Group { optional: bool },
	/// Security context, which only some systems print (`?`,
	/// `user:role:type:level`).
	Context,
	/// eza `--loc`'s language: words up to its line count (`Plain Text`).
	Language,
	/// `ls`: links, owner, group and whatever else the platform or flags add,
	/// then the size and the timestamp.
	Fields,
	/// A timestamp.
	Time,
	/// Git status (`-M`, lsd's `.?`); eza prints it only inside a repository.
	Git,
	/// eza `--git-repos`'s status and branch (2 words), or
	/// `--git-repos-no-status`'s branch (1).
	Repo(usize),
}

/// How a listing prints its timestamps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
	/// The dates [`date_len`] reads.
	Dates,
	/// `now`, `7 minutes`, `2 hours ago`.
	Relative,
	/// A `+FORMAT` printing this many words.
	Words(usize),
	/// A shape none of these read: rows read from the right.
	Unknown,
}

/// The columns of a long-listing row the view shows.
#[derive(Debug, Default)]
pub(super) struct Meta {
	/// Mode string, unless the listing leaves it out.
	pub mode:  Option<String>,
	/// Owner.
	pub owner: Option<String>,
	/// Group, with whatever `ls` prints between it and the size (author,
	/// context, flags).
	pub group: Option<String>,
	/// Size as printed (`4.0K`, `3, 2` for a device, `-` for an eza
	/// directory, lsd's `300 KB`).
	pub size:  Option<String>,
	/// Size in bytes, when it is one.
	pub bytes: Option<u64>,
	/// The first timestamp as printed.
	pub date:  Option<String>,
	/// Git status (`-M`, `N-`, `.?`).
	pub git:   Option<String>,
	/// Repository status and branch (`+ main`), or the branch alone.
	pub repo:  Option<String>,
}

/// A long-listing row read.
pub(super) struct Row<'l> {
	/// Its line.
	pub line: &'l OutputLine,
	/// The columns before the name.
	pub meta: Meta,
	/// What the mode says it is.
	pub kind: Option<Kind>,
	/// Byte where the name column starts: icon, tree guides, name and link
	/// target.
	pub at:   usize,
	/// Byte where it ends (the next entry of a long grid starts after).
	pub end:  usize,
	/// Whether `at` was read left to right (a right-to-left read may split a
	/// name).
	exact:    bool,
}

impl Layout {
	/// The long-listing layout of an `ls`-like command, or `None` when it
	/// doesn't print one (eza and lsd without `-l`, lsd blocks that put the
	/// name before another column, programs that aren't `ls`-likes).
	pub(super) fn of(ctx: &Ctx) -> Option<Self> {
		let a = ctx.args.as_slice();
		match ctx.program.as_str() {
			"ls" | "gls" | "ll" | "la" => Some(ls(a)),
			"eza" | "exa" if has(a, "l", &["long"]) => Some(eza(a)),
			"lsd" if has(a, "l", &["long"]) => lsd(a),
			_ => None,
		}
	}

	/// The size of a timestamp starting `w` in this listing's style, when a
	/// name follows it.
	fn stamp(&self, w: &Words<'_>) -> Option<usize> {
		let n = match self.style {
			Style::Dates => date_len(w)?,
			Style::Relative => relative_len(w)?,
			Style::Words(n) => n,
			Style::Unknown => return None,
		};
		(w.len() > n).then_some(n)
	}

	/// Whether `t` is the header line (`Permissions Size User Date Modified
	/// Name`) or `ls` bookkeeping (`total 324`, `//DIRED// 58 65`).
	fn bookkeeping(&self, t: &str) -> bool {
		let t = t.trim_start();
		t.starts_with("total ")
			|| t.starts_with("//DIRED")
			|| t.starts_with("//SUBDIRED//")
			|| (self.header && t.split_whitespace().last() == Some("Name"))
	}

	/// Whether rows start with their permissions, so an indented line without
	/// any is one of the attribute lines a row may carry (`ls -le@`'s ACL and
	/// extended attributes, `eza -l@`'s).
	fn led_by_mode(&self) -> bool {
		self.cols.iter().any(|c| matches!(c, Col::Mode))
	}

	/// The entries of a long-grid line (`eza -lG`): one at each permissions
	/// word, behind the columns that come before it.
	fn grid_row<'l>(&self, line: &'l OutputLine) -> Option<Vec<Row<'l>>> {
		let lead = self.cols.iter().position(|c| *c == Col::Mode)?;
		let text = line.text.as_str();
		let w = words(text);
		let starts: Vec<usize> = (lead..w.len())
			.filter(|&j| mode(w[j].1).is_some())
			.map(|j| w[j - lead].0)
			.collect();
		if starts.first() != Some(&w.first()?.0) {
			return None;
		}
		starts
			.iter()
			.enumerate()
			.map(|(k, &from)| {
				let end = starts.get(k + 1).copied().unwrap_or(text.len());
				self.row(line, from, text[..end].trim_end().len(), None)
			})
			.collect()
	}

	/// The row in `line`'s bytes `from..to`, its name starting at byte `name`
	/// if a right-to-left read is needed and that is known.
	fn row<'l>(
		&self,
		line: &'l OutputLine,
		from: usize,
		to: usize,
		name: Option<usize>,
	) -> Option<Row<'l>> {
		let text = &line.text[..to];
		let w: Vec<(usize, &str)> = words(&text[from..])
			.into_iter()
			.map(|(b, s)| (b + from, s))
			.collect();
		let mut row = Row { line, meta: Meta::default(), kind: None, at: 0, end: to, exact: true };
		let meta = &mut row.meta;
		let mut i = 0;
		for (c, &col) in self.cols.iter().enumerate() {
			let rest = &w[i..];
			i += match col {
				Col::Skip => rest.first().map(|_| 1)?,
				Col::Prefix => rest
					.iter()
					.take(2)
					.take_while(|x| mode(x.1).is_none())
					.count(),
				Col::Mode => {
					let m = rest.first()?.1;
					row.kind = Some(mode(m)?);
					meta.mode = Some(m.to_owned());
					1
				},
				Col::Size { unit } => {
					let n = if unit && rest.get(1).is_some_and(|x| is_unit(x.1)) {
						2
					} else {
						1
					};
					set_size(meta, join(rest.get(..n)?));
					n
				},
				Col::User => {
					meta.owner = Some(rest.first()?.1.to_owned());
					1
				},
				Col::Group { optional } => {
					if optional && self.stamp(rest).is_some() {
						0
					} else {
						meta.group = Some(rest.first()?.1.to_owned());
						1
					}
				},
				Col::Context => usize::from(rest.first().is_some_and(|x| is_context(x.1))),
				Col::Language => 1 + rest.get(1..)?.iter().take_while(|x| !is_count(x.1)).count(),
				Col::Fields => {
					let at = (self.style == Style::Dates)
						.then(|| (2..rest.len()).find_map(|j| self.stamp(&rest[j..]).map(|n| (j, n))))
						.flatten();
					let Some((j, n)) = at else {
						return self.right_to_left(row, &w, i, &self.cols[c..], name);
					};
					fields(&rest[..j], meta)?;
					meta.date = Some(join(&rest[j..j + n]));
					j + n
				},
				Col::Time => {
					let Some(n) = self.stamp(rest) else {
						return self.right_to_left(row, &w, i, &self.cols[c..], name);
					};
					meta.date.get_or_insert_with(|| join(&rest[..n]));
					n
				},
				Col::Git => match rest.first() {
					Some(g) if rest.len() > 1 && is_git(g.1) => {
						meta.git = Some(g.1.to_owned());
						1
					},
					_ => 0,
				},
				Col::Repo(n) => {
					// `--git-repos-no-status` prints a file's `- -` as wide as a
					// status and branch.
					let blank = n == 1 && rest.len() > 2 && rest[0].1 == "-" && rest[1].1 == "-";
					let n = n + usize::from(blank);
					meta.repo = Some(join(rest.get(..n)?));
					n
				},
			};
		}
		row.at = w.get(i)?.0;
		Some(row)
	}

	/// `row` read so far up to its words' `w[i]`, finished with its name read
	/// from the right (unless it is known to start at byte `name`) and the
	/// words between fitted to `cols` (from the first column a left-to-right
	/// read couldn't place: a timestamp or `ls`'s fields): the columns after
	/// the last timestamp from the right, the timestamps (and `ls`'s fields)
	/// before them.
	fn right_to_left<'l>(
		&self,
		mut row: Row<'l>,
		w: &Words<'_>,
		i: usize,
		cols: &[Col],
		name: Option<usize>,
	) -> Option<Row<'l>> {
		let meta = &mut row.meta;
		row.at = match name {
			Some(at) => at,
			None => name_start(&row.line.text[..row.end], w.get(i)?.0, self.tree)?,
		};
		row.exact = false;
		// A name given by the rows around may start inside this row's columns.
		let mut end = w.iter().position(|x| x.0 >= row.at).filter(|&e| e >= i)?;
		let last = cols
			.iter()
			.rposition(|c| matches!(c, Col::Time | Col::Fields))?;
		for col in cols[last + 1..].iter().rev() {
			match *col {
				Col::Git => {
					if end > i && is_git(w[end - 1].1) {
						end -= 1;
						meta.git = Some(w[end].1.to_owned());
					}
				},
				Col::Context => {},
				Col::Skip => end = end.checked_sub(1).filter(|&e| e >= i)?,
				Col::Repo(n) => {
					end = end.checked_sub(n).filter(|&e| e >= i)?;
					meta.repo = Some(join(&w[end..end + n]));
				},
				_ => return None,
			}
		}
		let mid = &w[i..end];
		if cols[0] == Col::Fields {
			let t = match self.style {
				Style::Words(n) => mid.len().checked_sub(n)?,
				_ => time_start(mid)?,
			};
			fields(&mid[..t], meta)?;
			meta.date = Some(join(&mid[t..]));
		} else {
			// Unread timestamps split evenly when they can be (`8 minutes 8
			// minutes`).
			let times = cols[..=last].iter().filter(|c| **c == Col::Time).count();
			if mid.is_empty() || times != last + 1 {
				return None;
			}
			let each = if mid.len().is_multiple_of(times) {
				mid.len() / times
			} else {
				mid.len()
			};
			meta.date.get_or_insert_with(|| join(&mid[..each]));
		}
		Some(row)
	}
}

/// GNU and BSD `ls`: inode and blocks before the mode, then fields only the
/// timestamp's shape delimits (owner and group come and go with `-g`, `-o`,
/// `-G`, `-n`; author, context and flags join them).
fn ls(a: &[String]) -> Layout {
	let style = match value(a, "time-style") {
		Some(s) => time_style(s.strip_prefix("posix-").unwrap_or(s)),
		None if has(a, "", &["full-time"]) => Style::Dates,
		// BSD `-D FORMAT`; GNU's `-D` (`--dired`) takes no value.
		None => short_value(a, 'D')
			.filter(|f| f.contains('%'))
			.map_or(Style::Dates, format_style),
	};
	Layout {
		cols: vec![Col::Prefix, Col::Mode, Col::Fields],
		style,
		grid: false,
		header: false,
		tree: false,
	}
}

/// eza's columns, in its table's order.
fn eza(a: &[String]) -> Layout {
	let on = |letters: &str, longs: &[&str]| has(a, letters, longs);
	let mut cols = Vec::new();
	let mut add = |yes: bool, col: Col| {
		if yes {
			cols.push(col);
		}
	};
	add(on("i", &["inode"]), Col::Skip);
	add(on("o", &["octal-permissions"]), Col::Skip);
	add(!on("", &["no-permissions"]), Col::Mode);
	add(on("H", &["links"]), Col::Skip);
	add(!on("", &["no-filesize"]), Col::Size { unit: false });
	let loc = loc_columns(a);
	add(loc > 0, Col::Language);
	for _ in 0..loc {
		add(true, Col::Skip);
	}
	add(on("S", &["blocksize"]), Col::Skip);
	add(!on("", &["no-user"]), Col::User);
	add(on("g", &["group"]), Col::Group { optional: on("", &["smart-group"]) });
	add(on("O", &["flags", "file-flags"]), Col::Skip);
	add(on("Z", &["context", "security-context"]), Col::Context);
	let picked =
		[on("m", &["modified"]), on("", &["changed"]), on("u", &["accessed"]), on("U", &["created"])];
	let times = if on("", &["no-time"]) {
		0
	} else {
		picked.iter().filter(|p| **p).count().max(1)
	};
	for _ in 0..times {
		add(true, Col::Time);
	}
	let git = !on("", &["no-git"]);
	add(git && on("", &["git"]), Col::Git);
	add(git && on("", &["git-repos"]), Col::Repo(2));
	add(git && on("", &["git-repos-no-status"]), Col::Repo(1));
	Layout {
		cols,
		style: value(a, "time-style").map_or(Style::Dates, time_style),
		grid: on("G", &["grid"]),
		header: on("h", &["header"]),
		tree: on("T", &["tree"]),
	}
}

/// How many of eza `--loc`'s count columns follow its language column.
fn loc_columns(a: &[String]) -> usize {
	a.iter()
		.take_while(|w| *w != "--")
		.find_map(|w| match w.strip_prefix("--loc")? {
			"" | "=both" => Some(2),
			"=lines" | "=percent" => Some(1),
			_ => None,
		})
		.unwrap_or(0)
}

/// lsd's blocks (`--blocks`, else its defaults with `-i`, `-Z` and `-g`), or
/// `None` when the name isn't the last.
fn lsd(a: &[String]) -> Option<Layout> {
	let blocks: Vec<&str> = if let Some(b) = value(a, "blocks") {
		b.split(',').map(str::trim).collect()
	} else {
		let mut b = vec!["permission", "user", "group", "size", "date", "name"];
		if has(a, "Z", &["context"]) {
			b.insert(3, "context");
		}
		if has(a, "i", &["inode"]) {
			b.insert(0, "inode");
		}
		if has(a, "g", &["git"]) {
			b.insert(b.len() - 1, "git");
		}
		b
	};
	let (name, blocks) = blocks.split_last()?;
	if *name != "name" || blocks.contains(&"name") {
		return None;
	}
	let cols = blocks
		.iter()
		.filter_map(|b| {
			Some(match *b {
				"permission" if value(a, "permission") == Some("disable") => return None,
				"permission" => Col::Mode,
				"user" => Col::User,
				"group" => Col::Group { optional: false },
				"context" => Col::Context,
				"size" => Col::Size { unit: true },
				"date" => Col::Time,
				"git" => Col::Git,
				_ => Col::Skip,
			})
		})
		.collect();
	let style = match value(a, "date") {
		Some("relative") => Style::Relative,
		Some("locale") => Style::Unknown,
		Some(f) if f.starts_with('+') => format_style(&f[1..]),
		_ => Style::Dates,
	};
	Some(Layout {
		cols,
		style,
		grid: false,
		header: has(a, "", &["header"]),
		tree: has(a, "", &["tree"]),
	})
}

/// A `--time-style` value (eza's or GNU's, `posix-` already dropped).
fn time_style(s: &str) -> Style {
	match s.strip_prefix('+') {
		Some(f) => format_style(f),
		None if s == "relative" => Style::Relative,
		None => Style::Dates,
	}
}

/// The style of strftime format `f` (GNU's `FMT1\nFMT2` holds two, for old
/// and recent files): how many words it prints, when every form agrees and
/// no conversion's word count depends on the locale or the date.
fn format_style(f: &str) -> Style {
	let counts: Vec<Option<usize>> = f.split('\n').map(format_words).collect();
	if let [Some(n), rest @ ..] = counts.as_slice()
		&& rest.iter().all(|c| *c == Some(*n))
	{
		Style::Words(*n)
	} else {
		Style::Unknown
	}
}

/// The words strftime format `f` prints, or `None` when that depends on the
/// locale (`%c`, `%x`) or the date (a space-padded `%e` inside a word).
fn format_words(f: &str) -> Option<usize> {
	const LOCALE: [&str; 7] = ["%c", "%r", "%x", "%X", "%+", "%E", "%O"];
	const PADDED: [&str; 3] = ["%e", "%k", "%l"];
	if LOCALE.iter().any(|c| f.contains(c)) {
		return None;
	}
	let words: Vec<&str> = f.split_whitespace().collect();
	let padded_inside = words
		.iter()
		.any(|w| PADDED.iter().any(|p| w.find(p).is_some_and(|at| at > 0)));
	(!words.is_empty() && !padded_inside).then_some(words.len())
}

/// Value of short option `-x VALUE` / `-xVALUE` (bundles too: `-lD %s`).
pub(super) fn short_value(args: &[String], x: char) -> Option<&str> {
	args
		.iter()
		.take_while(|a| *a != "--")
		.enumerate()
		.find_map(|(i, a)| {
			let short = a.strip_prefix('-').filter(|s| !s.starts_with('-'))?;
			let at = short.find(x)?;
			let rest = &short[at + x.len_utf8()..];
			if rest.is_empty() {
				args.get(i + 1).map(String::as_str)
			} else {
				Some(rest)
			}
		})
}

/// The rows of one long-listing section, or `None` unless every line reads,
/// or is bookkeeping (a header, `ls`'s `total` and `--dired` lines) or an
/// attribute line under a row (a section of bookkeeping alone, such as an
/// empty directory's `total 0`, has no rows). In a tree every name column
/// starts where the root's does, guides included.
pub(super) fn rows<'l>(lines: &[&'l OutputLine], layout: &Layout) -> Option<Vec<Row<'l>>> {
	let mut out = Vec::new();
	for line in lines {
		let t = line.text.as_str();
		let read = if layout.grid {
			layout.grid_row(line)
		} else {
			layout.row(line, 0, t.len(), None).map(|r| vec![r])
		};
		match read {
			Some(r) => out.extend(r),
			None if layout.bookkeeping(t) => {},
			None if !out.is_empty() && layout.led_by_mode() && t.starts_with(char::is_whitespace) => {
			},
			None => return None,
		}
	}
	if !layout.grid {
		layout.align(&mut out)?;
	}
	Some(out)
}

/// The rows of a section eza printed for a command that doesn't say so
/// (`alias ls='eza -al'`, which fish reports as `ls`), or `None` unless they
/// hold eza's default long columns. The alias's flags are unknown, so every row
/// must read left to right up to a single name: words left before it are
/// columns the default layout doesn't have (`--git`'s status). Nor may a line
/// be left out, a size be a word, a name hold an arrow without being a link,
/// or one end in an `-F` indicator the command didn't ask for (`classify`).
pub(super) fn aliased_rows<'l>(lines: &[&'l OutputLine], classify: bool) -> Option<Vec<Row<'l>>> {
	let rows = rows(lines, &eza(&[]))?;
	let named = |r: &Row<'_>| {
		let sized = r
			.meta
			.size
			.as_deref()
			.is_some_and(|s| s == "-" || s.starts_with(|c: char| c.is_ascii_digit()));
		let raw = &r.line.text[r.at..r.end];
		let link = r.meta.mode.as_deref().is_some_and(|m| m.starts_with('l'));
		let name = match raw.split_once(" -> ") {
			Some((name, _)) if link => name,
			Some(_) => return false,
			None if raw.contains(" ⇒ ") => return false,
			None => raw,
		};
		r.exact
			&& sized
			&& (classify || !name.ends_with(|c| Kind::of_suffix(c).is_some()))
			&& shell_words(raw)
				.first()
				.is_some_and(|w| *w == (0..name.len()))
	};
	(!rows.is_empty() && rows.len() == lines.len() && rows.iter().all(named)).then_some(rows)
}

impl Layout {
	/// Starts every row's name column in one column: where rows read left to
	/// right put it (one apart at most: GNU pads unquoted names to line up
	/// with quoted ones), else the leftmost a row read from the right found;
	/// in a tree, the root's. A row read from the right whose name moves is
	/// read again around it. `None` when left-to-right reads disagree, or a
	/// row's name would start inside another column.
	fn align(&self, rows: &mut [Row<'_>]) -> Option<()> {
		let col = |r: &Row<'_>| xutf::width_str(&r.line.text[..r.at]);
		let exact: Vec<usize> = rows.iter().filter(|r| r.exact).map(col).collect();
		let start = match (exact.iter().copied().min(), exact.iter().copied().max()) {
			(Some(lo), Some(hi)) if !self.tree && hi > lo + 1 => return None,
			(Some(lo), _) if !self.tree => lo,
			_ => match rows.iter().map(col).min() {
				Some(start) => start,
				None => return Some(()),
			},
		};
		for r in rows.iter_mut() {
			if col(r) < start {
				return None;
			}
			if self.tree || (!r.exact && col(r) > start) {
				let text = r.line.text.as_str();
				let at = byte_at(text, start)?;
				if !text[..at].ends_with(char::is_whitespace) || text[at..r.end].trim().is_empty() {
					return None;
				}
				if self.tree {
					r.at = at;
				} else {
					*r = self.row(r.line, 0, r.end, Some(at))?;
				}
			}
		}
		Some(())
	}
}

/// Byte of `text` where display column `col` starts, or `None` inside a
/// wide character.
fn byte_at(text: &str, col: usize) -> Option<usize> {
	let mut c = 0;
	for (b, g) in xutf::grapheme_indices_str(text) {
		if c == col {
			return Some(b);
		}
		c += xutf::width_str(g);
		if c > col {
			return None;
		}
	}
	(c == col).then_some(text.len())
}

/// Byte where the name starts in `text` read from the right of `from`: the
/// last shell word (an icon heads it), or the one before a link arrow (` ->
/// `, lsd's ` ⇒ `), with, in a `tree`, the guides before it.
fn name_start(text: &str, from: usize, tree: bool) -> Option<usize> {
	let toks: Vec<(usize, &str)> = shell_words(text)
		.into_iter()
		.filter(|w| w.start >= from)
		.map(|w| (w.start, &text[w]))
		.collect();
	let arrow = toks.iter().skip(1).position(|t| matches!(t.1, "->" | "⇒"));
	let mut k = arrow.unwrap_or(toks.len().checked_sub(1)?);
	while tree
		&& k > 0
		&& toks[k - 1]
			.1
			.chars()
			.all(|c| matches!(c, '│' | '├' | '└' | '─'))
	{
		k -= 1;
	}
	Some(toks[k].0)
}

/// The kind permissions `m` name: [`mode_kind`]'s strings, or lsd's octal
/// `d0755`.
fn mode(m: &str) -> Option<Kind> {
	mode_kind(m).or_else(|| {
		let b = m.as_bytes();
		if b.len() != 5 || !b[1..].iter().all(|d| (b'0'..=b'7').contains(d)) {
			return None;
		}
		Some(match b[0] {
			b'd' => Kind::Dir,
			b'l' | b'.' | b'-' | b'b' | b'c' | b'p' | b's' => Kind::File,
			_ => return None,
		})
	})
}

/// `ls`'s columns from links through the size: links, owner, the group with
/// whatever follows it, the size (`3, 2` for a device). `None` for the columns
/// eza prints when `ls` is an alias for it: a file's mode starts with `.`, and
/// the owner stands where `ls` has the size.
fn fields(f: &Words<'_>, meta: &mut Meta) -> Option<()> {
	let k = f.len();
	if k < 2
		|| !f[0].1.bytes().all(|b| b.is_ascii_digit())
		|| !f[k - 1]
			.1
			.starts_with(|c: char| c == '-' || c.is_ascii_digit())
		|| meta.mode.as_ref().is_some_and(|m| m.starts_with('.'))
	{
		return None;
	}
	let (size, names) = if k >= 3 && f[k - 2].1.ends_with(',') {
		(join(&f[k - 2..]), &f[1..k - 2])
	} else {
		(f[k - 1].1.to_owned(), &f[1..k - 1])
	};
	meta.owner = names.first().map(|n| n.1.to_owned());
	meta.group = (names.len() > 1).then(|| join(&names[1..]));
	set_size(meta, size);
	Some(())
}

/// Where the timestamp starts in `ls` fields `w` when its shape is unknown:
/// after the last size before it (links lead, so not before the second).
fn time_start(w: &Words<'_>) -> Option<usize> {
	let size = |t: &str| t == "-" || t.starts_with("0x") || bytes(t).is_some();
	(1..w.len().checked_sub(1)?)
		.rev()
		.find(|&s| size(w[s].1))
		.map(|s| s + 1)
}

/// Sets the size as printed and in bytes (none for a device's `3, 2`).
fn set_size(meta: &mut Meta, size: String) {
	meta.bytes = if size.contains(", ") {
		None
	} else {
		bytes(&size)
	};
	meta.size = Some(size);
}

/// Words joined by single spaces.
fn join(w: &Words<'_>) -> String {
	w.iter().map(|x| x.1).collect::<Vec<_>>().join(" ")
}

/// Whether `t` is the unit of lsd's sizes (`B`, `KB`, `MiB`).
fn is_unit(t: &str) -> bool {
	const UNITS: [&str; 15] =
		["B", "K", "M", "G", "T", "P", "KB", "MB", "GB", "TB", "PB", "KIB", "MIB", "GIB", "TIB"];
	UNITS.contains(&t.to_ascii_uppercase().as_str())
}

/// Whether `t` is a security context: `?` or an `SELinux`
/// `user:role:type:level`.
fn is_context(t: &str) -> bool {
	t == "?" || t.matches(':').count() >= 2
}

/// Whether `t` is a count or `-` for none (eza `--loc`'s lines).
fn is_count(t: &str) -> bool {
	t == "-" || t.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `t` is a two-letter git status (eza's `-M`, `N-`, `-I`; lsd's
/// `.?`, `NM`).
fn is_git(t: &str) -> bool {
	t.chars().count() == 2 && t.chars().all(|c| "-.NMDRTUIAC?!".contains(c))
}

/// Day names that lead lsd's dates (`Thu Oct 29 00:18:41 2026`).
pub(super) const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

/// How many words of `w` form a listing date: `Sep 30 00:53`, `30 Sep 2025`,
/// BSD `-T` `Sep 30 00:53:56 2026`, lsd's `Thu Sep 30 00:53:56 2026`, ISO
/// `2026-09-30 00:53[:56.123 +0200]`, `iso`'s `09-30 00:53`, CJK `9月 30`.
pub(super) fn date_len(w: &Words<'_>) -> Option<usize> {
	let at = |i: usize| w.get(i).map(|w| w.1);
	let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
	let year = |t: &str| t.len() == 4 && digits(t);
	let clock = |t: &str| {
		let mut parts = t.split(':');
		parts.next().is_some_and(digits)
			&& parts
				.next()
				.is_some_and(|m| digits(m.split('.').next().unwrap_or(m)))
	};
	let first = at(0)?;
	if WEEKDAYS.iter().any(|d| first.eq_ignore_ascii_case(d)) {
		return date_len(&w[1..]).map(|n| n + 1);
	}
	let iso = first.len() == 10 && first.split('-').count() == 3 && first.split('-').all(digits);
	if iso {
		let mut n = 1;
		while at(n).is_some_and(|t| {
			clock(t) || (t.len() == 5 && t.starts_with(['+', '-']) && digits(&t[1..]))
		}) {
			n += 1;
		}
		return Some(n);
	}
	let month_day =
		first.len() == 5 && first.split('-').count() == 2 && first.split('-').all(digits);
	if month_day {
		return at(1).is_some_and(clock).then_some(2);
	}
	let month = |t: &str| {
		let cjk = t.strip_suffix(['月', '월']).is_some_and(digits);
		cjk || (t.chars().next().is_some_and(char::is_alphabetic) && t.chars().count() <= 6)
	};
	let day = |t: &str| {
		let t = t.trim_end_matches(['.', '日', '일']);
		(1..=2).contains(&t.len()) && digits(t)
	};
	let (a, b, c) = (first, at(1)?, at(2)?);
	if !((month(a) && day(b)) || (day(a) && month(b))) || !(clock(c) || year(c)) {
		return None;
	}
	Some(if c.matches(':').count() == 2 && at(3).is_some_and(year) {
		4
	} else {
		3
	})
}

/// How many words of `w` form a relative time: `now`, `7 minutes`, eza's
/// `1 day`, lsd's `2 hours ago`, `a few seconds ago`.
fn relative_len(w: &Words<'_>) -> Option<usize> {
	const UNITS: [&str; 7] = ["second", "minute", "hour", "day", "week", "month", "year"];
	let at = |i: usize| w.get(i).map(|w| w.1);
	let first = at(0)?;
	if first == "now" {
		return Some(1);
	}
	if !(first.bytes().all(|b| b.is_ascii_digit()) || first == "a" || first == "an") {
		return None;
	}
	let unit = 1 + usize::from(at(1) == Some("few"));
	if !at(unit).is_some_and(|u| UNITS.contains(&u.trim_end_matches('s'))) {
		return None;
	}
	Some(unit + 1 + usize::from(at(unit + 1) == Some("ago")))
}

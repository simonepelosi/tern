//! Documentation and service readers, asked last: `docs.man` (manual pages as
//! sections with option tables), `docs.help` (`--help` output as usage, option
//! and command tables), `docs.tldr` (example lists) and `docs.systemd`
//! (`systemctl status`/`list-units`/`list-unit-files` and `journalctl`).

use stencil_term::{Attrs, Color, Lens, OutputLine, Underline};

#[cfg(test)]
use crate::collect;
use crate::{
	Builtin, Ctx, Family, Incremental,
	build::{self, Col, MAX_ROWS, Node, NodeExt, Span, TreeNode},
	collect_done,
	command::Command,
	stream,
};

/// Programs whose help opens a pager or a manual instead of printing.
const PAGED_HELP: &[&str] =
	&["git", "man", "info", "perldoc", "npm", "less", "more", "most", "pinfo"];

/// Programs where `-h` means "human-readable" rather than help.
const HUMAN_H: &[&str] =
	&["ls", "gls", "ll", "la", "df", "gdf", "du", "gdu", "free", "sort", "gsort"];

/// Options of `systemctl` that take a separate value, so `systemctl -t service
/// list-units` finds `list-units`.
const SYSTEMCTL_VALUED: &[&str] = &[
	"-t",
	"--type",
	"-p",
	"--property",
	"-H",
	"--host",
	"-M",
	"--machine",
	"--state",
	"-n",
	"--lines",
	"-o",
	"--output",
	"--root",
	"-s",
	"--signal",
	"--kill-whom",
	"--job-mode",
	"--what",
];

/// `journalctl` options that print something other than journal lines.
const JOURNAL_OTHER: &[&str] = &[
	"--list-boots",
	"--disk-usage",
	"--vacuum-size",
	"--vacuum-time",
	"--vacuum-files",
	"--verify",
	"--header",
	"-F",
	"--field",
	"-N",
	"--fields",
	"--list-catalog",
	"--dump-catalog",
	"--update-catalog",
	"--setup-keys",
	"--flush",
	"--rotate",
	"--sync",
	"--relinquish-var",
	"--smart-relinquish-var",
	"--new-id128",
];

/// Manual pages, help and services; asked last.
pub const FAMILY: Family = Family {
	title_key: "families.documentation",
	lenses: &[
		Builtin {
			id:           "docs.man",
			name_key:     "builtins.docs_man_name",
			commands_key: "builtins.docs_man_commands",
		},
		Builtin {
			id:           "docs.tldr",
			name_key:     "builtins.docs_tldr_name",
			commands_key: "builtins.docs_tldr_commands",
		},
		Builtin {
			id:           "docs.help",
			name_key:     "builtins.docs_help_name",
			commands_key: "builtins.docs_help_commands",
		},
		Builtin {
			id:           "docs.systemd",
			name_key:     "builtins.docs_systemd_name",
			commands_key: "builtins.docs_systemd_commands",
		},
	],
	open,
};

/// Opens the docs lens a command line asks for.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let (id, f): (&'static str, View) = match cmd.program.as_str() {
		"man" if man_page(cmd) => ("docs.man", man),
		"tldr" | "tealdeer" | "tlrc"
			if cmd.positional().next().is_some() && !cmd.args.iter().any(|a| a.starts_with('-')) =>
		{
			("docs.tldr", tldr)
		},
		"systemctl" if !cmd.flag(&["--help", "-h"]) => match cmd.sub(SYSTEMCTL_VALUED) {
			Some("status") => ("docs.systemd", systemctl_status),
			None | Some("list-units") => ("docs.systemd", systemctl_units),
			Some("list-unit-files") => ("docs.systemd", systemctl_files),
			_ => return None,
		},
		"journalctl" if journal_lines(cmd) => {
			return Some(stream("docs.systemd", JournalStream::default()));
		},
		_ if help_request(cmd) => ("docs.help", help),
		_ => return None,
	};
	Some(collect_done(id, f, Ctx::of(cmd)))
}
/// A view builder handed to [`collect_done`].
type View = fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>;

/// `man <page>` or `man <section> <page>`, without options (`-k`, `-f`, `-w`
/// print other things).
fn man_page(cmd: &Command<'_>) -> bool {
	!cmd.args.iter().any(|a| a.starts_with('-')) && matches!(cmd.args.len(), 1 | 2)
}

/// `journalctl` printing journal lines in one of the `short*` formats.
fn journal_lines(cmd: &Command<'_>) -> bool {
	!cmd.flag(JOURNAL_OTHER)
		&& cmd
			.value(&["-o", "--output"])
			.is_none_or(|o| o.starts_with("short"))
}

/// `<cmd> [sub…] --help`, `<cmd> [sub…] -h`, or `<cmd> help [sub]`, from a
/// program that prints its help.
fn help_request(cmd: &Command<'_>) -> bool {
	if PAGED_HELP.contains(&cmd.program.as_str()) {
		return false;
	}
	let Some((last, before)) = cmd.args.split_last() else {
		return false;
	};
	let words = |args: &[String]| !args.iter().any(|a| a.starts_with('-'));
	match last.as_str() {
		"--help" => words(before),
		"-h" => words(before) && !HUMAN_H.contains(&cmd.program.as_str()),
		_ => cmd.args[0] == "help" && cmd.args.len() <= 2 && words(&cmd.args[..]),
	}
}

/// One character of a manual line with the emphasis it was printed with.
#[derive(Clone, Copy)]
struct Ch {
	c:     char,
	bold:  bool,
	under: bool,
}

/// A manual line as styled characters: bold and underline from the pen, or from
/// overstrike (`x\bx`, `_\bx`).
struct Styled {
	chars: Vec<Ch>,
	plain: String,
}

impl Styled {
	/// Reads `line`, resolving any overstrike left in its text.
	fn of(line: &OutputLine) -> Self {
		let mut chars: Vec<Ch> = Vec::with_capacity(line.text.len());
		let mut backspace = false;
		for (at, c) in line.text.char_indices() {
			if c == '\u{8}' {
				backspace = true;
				continue;
			}
			let pen = line
				.styles
				.iter()
				.find(|(r, _)| r.contains(&at))
				.map(|(_, p)| p);
			let mut ch = Ch {
				c,
				bold: pen.is_some_and(|p| p.attrs.contains(Attrs::BOLD)),
				under: pen
					.is_some_and(|p| p.underline != Underline::None || p.attrs.contains(Attrs::ITALIC)),
			};
			if std::mem::take(&mut backspace)
				&& let Some(prev) = chars.pop()
			{
				if prev.c == '_' && c != '_' {
					ch.under = true;
					ch.bold |= prev.bold;
				} else if prev.c == c {
					ch.bold = true;
					ch.under |= prev.under;
				}
			}
			chars.push(ch);
		}
		let plain = chars.iter().map(|c| c.c).collect();
		Self { chars, plain }
	}

	/// Leading spaces.
	fn indent(&self) -> usize {
		self.chars.iter().take_while(|c| c.c == ' ').count()
	}

	/// Whether the line holds only spaces.
	fn blank(&self) -> bool {
		self.chars.iter().all(|c| c.c.is_whitespace())
	}

	/// The first gap of two or more spaces after `from` that has text after it:
	/// (end of text before, start after).
	fn gap(&self, from: usize) -> Option<(usize, usize)> {
		let mut i = from;
		while i + 1 < self.chars.len() {
			if self.chars[i].c == ' ' && self.chars[i + 1].c == ' ' {
				let end = i;
				while i < self.chars.len() && self.chars[i].c == ' ' {
					i += 1;
				}
				return (i < self.chars.len()).then_some((end, i));
			}
			i += 1;
		}
		None
	}

	/// Runs of equal emphasis over `range` of the characters.
	fn runs(&self, range: std::ops::Range<usize>) -> Vec<(String, bool, bool)> {
		let mut runs: Vec<(String, bool, bool)> = Vec::new();
		for ch in &self.chars[range.start.min(self.chars.len())..range.end.min(self.chars.len())] {
			match runs.last_mut() {
				Some((t, b, u)) if *b == ch.bold && *u == ch.under => t.push(ch.c),
				_ => runs.push((ch.c.to_string(), ch.bold, ch.under)),
			}
		}
		runs
	}

	/// Runs from `from` to the end of the line.
	fn rest(&self, from: usize) -> Vec<(String, bool, bool)> {
		self.runs(from..self.chars.len())
	}
}

/// The manual's view: title from the header line, one collapsible section per
/// heading, the first three open.
fn man(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let lines: Vec<Styled> = lines.iter().map(Styled::of).collect();
	let header = lines
		.iter()
		.find(|l| !l.blank())
		.and_then(|l| man_header(&l.plain));
	let mut sections: Vec<(String, Vec<&Styled>)> = Vec::new();
	for line in &lines {
		if let Some((page, _)) = &header
			&& cells(&line.plain).last() == Some(&page.as_str())
		{
			continue;
		}
		if heading(&line.plain) {
			sections.push((line.plain.trim().to_owned(), Vec::new()));
		} else if let Some((_, body)) = sections.last_mut() {
			body.push(line);
		}
	}
	if sections.is_empty() {
		return None;
	}
	let mut c = Vec::with_capacity(sections.len() + 1);
	if let Some((page, center)) = header {
		c.push(build::text(vec![
			build::span(page, "strong"),
			build::span("  ", ""),
			build::span(center, "muted"),
		]));
	}
	for (i, (name, body)) in sections.into_iter().enumerate() {
		let blocks = if name == "SYNOPSIS" {
			vec![build::code(dedent(&body), None, None)]
		} else {
			man_blocks(&body)
		};
		c.push(
			build::section(vec![build::span(name, "strong")], blocks)
				.prop("collapsible", true)
				.collapsed(i >= 3),
		);
	}
	Some(build::col(c))
}

/// `LS(1)   General Commands Manual   LS(1)`: the page and the center title.
fn man_header(line: &str) -> Option<(String, String)> {
	match cells(line).as_slice() {
		[left, center, right] if left == right && left.ends_with(')') => {
			Some(((*left).to_owned(), (*center).to_owned()))
		},
		[left, right] if left == right && left.ends_with(')') => {
			Some(((*left).to_owned(), String::new()))
		},
		_ => None,
	}
}

/// Pieces of `line` separated by two or more spaces.
fn cells(line: &str) -> Vec<&str> {
	line
		.split("  ")
		.map(str::trim)
		.filter(|c| !c.is_empty())
		.collect()
}

/// A manual section heading: at column 0, capitals only (`NAME`, `EXIT STATUS`,
/// `SEE ALSO`).
fn heading(line: &str) -> bool {
	!line.starts_with(' ')
		&& line.chars().any(char::is_uppercase)
		&& !line.chars().any(char::is_lowercase)
		&& !line.contains("  ")
}

/// Lines with their common indent removed, blank lines kept inside, trimmed at
/// both ends.
fn dedent(lines: &[&Styled]) -> String {
	let min = lines
		.iter()
		.filter(|l| !l.blank())
		.map(|l| l.indent())
		.min()
		.unwrap_or(0);
	let text: Vec<String> = lines
		.iter()
		.map(|l| {
			l.plain
				.chars()
				.skip(min)
				.collect::<String>()
				.trim_end()
				.to_owned()
		})
		.collect();
	text.join("\n").trim_matches('\n').to_owned()
}

/// A section body as paragraphs (markdown), tagged entries (a table) and
/// more-indented blocks (code).
fn man_blocks(body: &[&Styled]) -> Vec<Node> {
	let base = body
		.iter()
		.filter(|l| !l.blank())
		.map(|l| l.indent())
		.min()
		.unwrap_or(0);
	let mut out = Vec::new();
	let mut tags: Vec<(Vec<Span>, Vec<Span>)> = Vec::new();
	let mut dash = false;
	let mut i = 0;
	while i < body.len() {
		let line = body[i];
		if line.blank() {
			i += 1;
			continue;
		}
		let next = body.get(i + 1).filter(|l| !l.blank()).map(|l| l.indent());
		let indent = line.indent();
		if indent > base {
			flush_tags(&mut out, &mut tags, &mut dash);
			let start = i;
			while i < body.len()
				&& (body[i].indent() > base || body[i].blank() && deeper(body, i, base))
			{
				i += 1;
			}
			out.push(build::code(dedent(&body[start..i]), None, None));
			continue;
		}
		let gap = line.gap(indent);
		let starts_dash = line.plain[indent..].starts_with('-');
		let tagged = starts_dash
			|| gap.is_some_and(|(_, at)| next == Some(at))
			|| gap.is_none()
				&& next.is_some_and(|n| n > base)
				&& line.plain.trim().chars().count() <= 24;
		if tagged {
			let (tag_end, desc_at) = gap.unwrap_or((line.chars.len(), line.chars.len()));
			let tag = line.runs(indent..tag_end);
			let mut desc = spans(&line.rest(desc_at));
			i += 1;
			while i < body.len()
				&& (body[i].indent() > base || body[i].blank() && deeper(body, i, base))
			{
				if !body[i].blank() {
					if !desc.is_empty() {
						desc.push(build::span(" ", ""));
					}
					desc.extend(spans(&body[i].rest(body[i].indent())));
				}
				i += 1;
			}
			dash |= starts_dash;
			let tag = tag
				.into_iter()
				.map(|(t, _, u)| build::span(t, if u { "mono em" } else { "mono accent" }))
				.collect();
			tags.push((tag, desc));
			continue;
		}
		flush_tags(&mut out, &mut tags, &mut dash);
		let mut md = String::new();
		while i < body.len() && !body[i].blank() && body[i].indent() == base {
			if !md.is_empty() {
				md.push(' ');
			}
			markdown(&mut md, &body[i].rest(base));
			i += 1;
		}
		out.push(build::md(md));
	}
	flush_tags(&mut out, &mut tags, &mut dash);
	out
}

/// Whether the blank line at `i` is followed by a line indented past `base`
/// (the entry or block goes on).
fn deeper(body: &[&Styled], i: usize, base: usize) -> bool {
	body[i..]
		.iter()
		.find(|l| !l.blank())
		.is_some_and(|l| l.indent() > base)
}

/// Emits the pending tagged entries as an option (or name) / description table.
fn flush_tags(out: &mut Vec<Node>, tags: &mut Vec<(Vec<Span>, Vec<Span>)>, dash: &mut bool) {
	if tags.is_empty() {
		return;
	}
	let head = if std::mem::take(dash) {
		stencil_i18n::tr!("docs.option")
	} else {
		stencil_i18n::tr!("docs.name")
	};
	out.push(two_cols(head, std::mem::take(tags)));
}

/// A two-column name / description table.
fn two_cols(head: impl Into<String>, rows: Vec<(Vec<Span>, Vec<Span>)>) -> Node {
	let cols = vec![Col { priority: 1, ..Col::new("name", head) }, Col {
		grow: 1.0,
		..Col::new("desc", stencil_i18n::tr!("docs.description"))
	}];
	build::table(cols, rows.into_iter().map(|(a, b)| vec![a, b]).collect())
}

/// Emphasis runs as spans: bold strong, underline em.
fn spans(runs: &[(String, bool, bool)]) -> Vec<Span> {
	runs
		.iter()
		.map(|(t, b, u)| {
			let s = match (b, u) {
				(true, true) => "strong em",
				(true, false) => "strong",
				(false, true) => "em",
				(false, false) => "",
			};
			build::span(t.clone(), s)
		})
		.collect()
}

/// Appends emphasis runs as markdown: bold `**…**`, underline `_…_`, the rest
/// escaped.
fn markdown(out: &mut String, runs: &[(String, bool, bool)]) {
	for (t, bold, under) in runs {
		let body = t.trim();
		if body.is_empty() || !bold && !under {
			escape(out, t);
			continue;
		}
		out.push_str(&t[..t.len() - t.trim_start().len()]);
		let mark = match (bold, under) {
			(true, true) => "**_",
			(true, false) => "**",
			_ => "_",
		};
		out.push_str(mark);
		escape(out, body);
		out.extend(mark.chars().rev());
		out.push_str(&t[t.trim_end().len()..]);
	}
}

/// Appends `text` with markdown's inline syntax characters escaped.
fn escape(out: &mut String, text: &str) {
	for c in text.chars() {
		if matches!(c, '\\' | '*' | '_' | '`' | '[' | ']' | '<' | '>' | '#' | '|') {
			out.push('\\');
		}
		out.push(c);
	}
}

/// A piece of `--help` output.
enum Help {
	Text(String),
	Usage(String),
	Options(Vec<(String, String)>),
	Entries(Vec<(String, String)>),
}

/// A heading of `--help` output and what follows it.
struct Part {
	head:     Option<String>,
	commands: bool,
	blocks:   Vec<Help>,
}

/// `--help` output: usage as code, options and commands as tables, other
/// paragraphs as text; `None` when fewer than two options or commands were
/// found (the output unwraps).
fn help(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
	let mut parts = vec![Part { head: None, commands: false, blocks: Vec::new() }];
	let mut para = String::new();
	let mut found = 0;
	let mut i = 0;
	while i < text.len() {
		let line = text[i];
		let t = line.trim_start();
		let indent = line.len() - t.len();
		let part = parts.last_mut().expect("parts start with one");
		if t.is_empty() {
			flush_para(part, &mut para);
			i += 1;
			continue;
		}
		if indent <= 2
			&& let Some(rest) = usage(t)
		{
			flush_para(part, &mut para);
			let mut usage: Vec<&str> = Vec::new();
			if !rest.is_empty() {
				usage.push(rest);
			}
			i += 1;
			while i < text.len()
				&& text[i].starts_with(' ')
				&& !text[i].trim().is_empty()
				&& option(text[i]).is_none()
			{
				usage.push(text[i].trim());
				i += 1;
			}
			part.blocks.push(Help::Usage(usage.join("\n")));
			continue;
		}
		if indent == 0 && help_heading(t) {
			flush_para(part, &mut para);
			let head = t.trim_end_matches(':').to_owned();
			let commands = head.to_lowercase().contains("command");
			parts.push(Part { head: Some(head), commands, blocks: Vec::new() });
			i += 1;
			continue;
		}
		if let Some((flag, desc)) = option(line) {
			flush_para(part, &mut para);
			let mut desc = desc.to_owned();
			i += 1;
			while i < text.len() {
				let next = text[i];
				let nt = next.trim_start();
				let deeper = |l: &str| l.len() - l.trim_start().len() > indent && option(l).is_none();
				if nt.is_empty() {
					match text[i..].iter().find(|l| !l.trim().is_empty()) {
						Some(l) if deeper(l) => i += 1,
						_ => break,
					}
				} else if deeper(next) {
					if !desc.is_empty() {
						desc.push(' ');
					}
					desc.push_str(nt);
					i += 1;
				} else {
					break;
				}
			}
			found += 1;
			match part.blocks.last_mut() {
				Some(Help::Options(rows)) => rows.push((flag.to_owned(), desc)),
				_ => part
					.blocks
					.push(Help::Options(vec![(flag.to_owned(), desc)])),
			}
			continue;
		}
		if indent > 0
			&& part.head.is_some()
			&& let Some((name, desc)) = entry(t)
		{
			flush_para(part, &mut para);
			let mut desc = desc.to_owned();
			i += 1;
			while i < text.len() {
				let next = text[i];
				let nt = next.trim_start();
				if nt.is_empty()
					|| next.len() - nt.len() <= indent
					|| entry(nt).is_some()
					|| option(next).is_some()
				{
					break;
				}
				desc.push(' ');
				desc.push_str(nt);
				i += 1;
			}
			if part.commands {
				found += 1;
			}
			match part.blocks.last_mut() {
				Some(Help::Entries(rows)) => rows.push((name.to_owned(), desc)),
				_ => part
					.blocks
					.push(Help::Entries(vec![(name.to_owned(), desc)])),
			}
			continue;
		}
		if !para.is_empty() {
			para.push(' ');
		}
		para.push_str(t.trim_end());
		i += 1;
	}
	flush_para(parts.last_mut().expect("parts start with one"), &mut para);
	if found < 2 {
		return None;
	}
	let mut c = Vec::new();
	for part in parts {
		let blocks: Vec<Node> = part
			.blocks
			.into_iter()
			.map(|b| help_block(b, part.commands))
			.collect();
		match part.head {
			None => c.extend(blocks),
			Some(_) if blocks.is_empty() => {},
			Some(head) => c.push(build::section(vec![build::span(head, "strong")], blocks)),
		}
	}
	Some(build::col(c))
}

/// Moves the paragraph being gathered into `part`.
fn flush_para(part: &mut Part, para: &mut String) {
	if !para.is_empty() {
		part.blocks.push(Help::Text(std::mem::take(para)));
	}
}

/// A piece of help as a node.
fn help_block(block: Help, commands: bool) -> Node {
	match block {
		Help::Text(t) => build::text(vec![build::span(t, "")]).prop("wrap", true),
		Help::Usage(u) => build::code(u, Some("sh"), None),
		Help::Options(rows) => {
			let rows = rows
				.into_iter()
				.map(|(f, d)| (flag_spans(&f), vec![build::span(d, "")]))
				.collect();
			two_cols(stencil_i18n::tr!("docs.option"), rows)
		},
		Help::Entries(rows) => {
			let rows = rows
				.into_iter()
				.map(|(n, d)| (vec![build::span(n, "mono accent")], vec![build::span(d, "")]))
				.collect();
			two_cols(
				if commands {
					stencil_i18n::tr!("docs.command")
				} else {
					stencil_i18n::tr!("docs.name")
				},
				rows,
			)
		},
	}
}

/// The rest of a `Usage:`/`USAGE:`/`usage:` line.
fn usage(t: &str) -> Option<&str> {
	let (word, rest) = t.split_once(':')?;
	word.eq_ignore_ascii_case("usage").then(|| rest.trim())
}

/// A short, unindented help heading. Some CLIs omit the colon on command lists.
fn help_heading(t: &str) -> bool {
	if t.eq_ignore_ascii_case("COMMANDS") || t.eq_ignore_ascii_case("SUBCOMMANDS") {
		return true;
	}
	t.ends_with(':')
		&& t.len() <= 40
		&& t.starts_with(|c: char| c.is_alphabetic())
		&& !t[..t.len() - 1].contains(": ")
}

/// An option line (`  -a, --all   description`, indented at most 8): the flags
/// and the description after the gap.
fn option(line: &str) -> Option<(&str, &str)> {
	let t = line.trim_start();
	let indent = line.len() - t.len();
	let mut chars = t.chars();
	if indent > 8 || chars.next() != Some('-') || chars.next().is_none_or(char::is_whitespace) {
		return None;
	}
	Some(match t.find("  ") {
		Some(at) => (&t[..at], t[at..].trim()),
		None => (t.trim_end(), ""),
	})
}

/// An entry line (`build, b    Compile the current package`): the name and the
/// description after the last gap.
fn entry(t: &str) -> Option<(&str, &str)> {
	let at = t.find("  ")?;
	let name = t[..at].trim();
	let desc = t[at..].rsplit("  ").next()?.trim();
	(!name.starts_with('-') && name.chars().any(char::is_alphanumeric) && !desc.is_empty())
		.then_some((name, desc))
}

/// Flag text as spans: option names mono accent, their value placeholders mono
/// muted.
fn flag_spans(flags: &str) -> Vec<Span> {
	let mut out = Vec::new();
	for (i, part) in flags.split(", ").enumerate() {
		if i > 0 {
			out.push(build::span(", ", "muted"));
		}
		let end = if part.starts_with('-') {
			part.find([' ', '=', '[', '<']).unwrap_or(part.len())
		} else {
			0
		};
		if end > 0 {
			out.push(build::span(&part[..end], "mono accent"));
		}
		if end < part.len() {
			out.push(build::span(&part[end..], "mono muted"));
		}
	}
	out
}

/// A tldr page: title, summary, and one entry per example (description, command
/// as shell code).
fn tldr(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let text: Vec<&str> = lines.iter().map(|l| l.text.trim_end()).collect();
	let indent = |l: &str| l.len() - l.trim_start().len();
	let example = |i: usize| {
		let t = text[i].trim();
		t.ends_with(':')
			&& text[i + 1..]
				.iter()
				.find(|l| !l.is_empty())
				.is_some_and(|l| indent(l) > indent(text[i]))
	};
	let first = (0..text.len()).find(|&i| example(i))?;
	let mut c = Vec::new();
	let mut summary: Vec<&str> = text[..first]
		.iter()
		.map(|l| l.trim())
		.filter(|l| !l.is_empty())
		.collect();
	if let Some(&title) = summary.first().filter(|t| !t.contains(' ')) {
		c.push(build::text(vec![build::span(title, "strong")]));
		summary.remove(0);
	}
	if !summary.is_empty() {
		c.push(build::lines(
			summary
				.into_iter()
				.map(|line| {
					build::text(vec![build::span(line.trim_start_matches("> "), "muted")])
						.prop("wrap", true)
				})
				.collect(),
		));
	}
	let mut i = first;
	while i < text.len() {
		if !example(i) {
			i += 1;
			continue;
		}
		let desc = text[i]
			.trim()
			.trim_start_matches("- ")
			.trim_end_matches(':');
		let at = indent(text[i]);
		i += 1;
		let mut command = Vec::new();
		while i < text.len()
			&& (text[i].is_empty() && command.is_empty()
				|| indent(text[i]) > at && !text[i].is_empty())
		{
			if !text[i].is_empty() {
				command.push(text[i].trim());
			}
			i += 1;
		}
		c.push(build::col(vec![
			build::text(vec![build::span(desc, "")]),
			build::code(command.join("\n"), Some("sh"), None),
		]));
	}
	Some(build::col(c).prop("gap", "md"))
}

/// Tone of a unit's active state (`active`, `failed`, `activating`, `inactive`,
/// …).
fn state_tone(state: &str) -> &'static str {
	match state {
		"active" | "running" | "listening" | "waiting" | "plugged" | "mounted" | "enabled"
		| "enabled-runtime" => "success",
		"failed" | "bad" | "not-found" | "error" => "error",
		"activating" | "deactivating" | "reloading" | "refreshing" | "start" | "stop"
		| "auto-restart" => "pending",
		"maintenance" | "masked" | "masked-runtime" => "warning",
		"inactive" | "dead" | "exited" | "disabled" | "static" => "muted",
		"generated" | "transient" | "indirect" | "alias" | "linked" | "linked-runtime" => "info",
		_ => "neutral",
	}
}

/// A tone as a span style token (`pending` has none of its own).
fn span_tone(tone: &str) -> &'static str {
	match tone {
		"success" => "success",
		"error" => "error",
		"warning" => "warning",
		"muted" => "muted",
		"pending" | "info" => "info",
		_ => "",
	}
}

/// Whether `line` starts a unit's block in `systemctl status`
/// (`● nginx.service - …`, `○`, `×`, `↻`).
fn unit_head(line: &str) -> Option<(&str, &str)> {
	let mut chars = line.chars();
	let glyph = chars.next()?;
	let rest = chars.as_str().strip_prefix(' ')?;
	if !matches!(glyph, '●' | '○' | '×' | '↻' | '*') {
		return None;
	}
	let (unit, desc) = rest.split_once(" - ").unwrap_or((rest, ""));
	unit.contains('.').then_some((unit.trim(), desc.trim()))
}

/// `systemctl status`: a card per unit with its state badge, properties, cgroup
/// tree and journal tail.
fn systemctl_status(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let starts: Vec<usize> = (0..lines.len())
		.filter(|&i| unit_head(&lines[i].text).is_some())
		.collect();
	let cards: Vec<Node> = starts
		.iter()
		.enumerate()
		.map(|(n, &at)| unit_card(&lines[at..starts.get(n + 1).copied().unwrap_or(lines.len())]))
		.collect();
	match cards.len() {
		0 => None,
		1 => cards.into_iter().next(),
		_ => Some(build::col(cards)),
	}
}

/// One unit of `systemctl status`, from its `●` line up to the next unit.
fn unit_card(lines: &[OutputLine]) -> Node {
	let (unit, desc) = unit_head(&lines[0].text).expect("unit blocks start at a unit line");
	let mut kv: Vec<(Vec<Span>, Vec<Span>)> = Vec::new();
	let mut state = ("", "neutral", "");
	let mut cgroup: Option<(String, Vec<&str>)> = None;
	let mut col = None;
	let mut i = 1;
	while i < lines.len() && !lines[i].text.trim().is_empty() {
		let t = lines[i].text.as_str();
		i += 1;
		let key = t
			.find(": ")
			.or_else(|| t.ends_with(':').then(|| t.len() - 1))
			.filter(|&at| {
				let k = t[..at].trim_start();
				col.is_none_or(|c| c == at)
					&& k.starts_with(|c: char| c.is_ascii_uppercase())
					&& k.chars().all(|c| c.is_alphanumeric() || c == ' ')
			});
		let Some(at) = key else {
			match &mut cgroup {
				Some((_, tree)) => tree.push(t),
				None => kv.push((Vec::new(), vec![build::span(t.trim(), "")])),
			}
			continue;
		};
		col = Some(at);
		let (k, v) = (t[..at].trim(), t[at + 1..].trim());
		match k {
			"Active" => {
				let (word, since) = v.split_once(" since ").map_or((v, ""), |(w, s)| (w, s));
				let tone = state_tone(word.split([' ', '(']).next().unwrap_or(word));
				state = (word, tone, since);
			},
			"CGroup" => cgroup = Some((v.to_owned(), Vec::new())),
			_ => kv.push((vec![build::span(k, "muted")], vec![build::span(v, "")])),
		}
	}
	let (word, tone, since) = state;
	let mut c = Vec::new();
	if !word.is_empty() {
		let mut badge = vec![build::badge(word, tone)];
		if !since.is_empty() {
			badge.push(build::text(vec![build::span(
				stencil_i18n::tr!("docs.since", since = since),
				"muted",
			)]));
		}
		c.push(build::row(badge));
	}
	if !kv.is_empty() {
		c.push(build::kv(kv));
	}
	if let Some((path, tree)) = cgroup {
		let head =
			vec![build::span(stencil_i18n::tr!("docs.cgroup"), "muted"), build::span(path, "")];
		c.push(build::section(head, vec![build::tree(cgroup_tree(&tree))]));
	}
	let logs: Vec<&OutputLine> = lines[i..]
		.iter()
		.filter(|l| !l.text.trim().is_empty())
		.collect();
	if !logs.is_empty() {
		c.push(log_view(&logs));
	}
	let mut head = vec![build::span(unit, "strong")];
	if !desc.is_empty() {
		head.push(build::span(format!(" — {desc}"), "muted"));
	}
	build::card(head, c).tone(tone)
}

/// The `CGroup:` tree lines (`├─845 nginx: master`, `│ └─…`) as nested nodes.
fn cgroup_tree(lines: &[&str]) -> Vec<TreeNode> {
	let base = lines
		.first()
		.map_or_default(|l| l.len() - l.trim_start().len());
	let mut roots = Vec::new();
	let mut stack: Vec<TreeNode> = Vec::new();
	for line in lines {
		let mut s = line.get(base..).unwrap_or("");
		let mut depth = 0;
		while let Some(rest) = s.strip_prefix("│ ").or_else(|| s.strip_prefix("  ")) {
			depth += 1;
			s = rest;
		}
		let label = s
			.strip_prefix("├─")
			.or_else(|| s.strip_prefix("└─"))
			.unwrap_or(s)
			.trim();
		let label = match label.split_once(' ') {
			Some((pid, rest)) if pid.chars().all(|c| c.is_ascii_digit()) => {
				vec![build::span(pid, "num"), build::span(" ", ""), build::span(rest, "mono")]
			},
			_ => vec![build::span(label, "")],
		};
		while stack.len() > depth {
			close(&mut stack, &mut roots);
		}
		stack.push(TreeNode { label, icon: None, open: true, children: Vec::new() });
	}
	while !stack.is_empty() {
		close(&mut stack, &mut roots);
	}
	roots
}

/// Pops the innermost open tree node into its parent (or the roots).
fn close(stack: &mut Vec<TreeNode>, roots: &mut Vec<TreeNode>) {
	let node = stack.pop().expect("closing an open node");
	match stack.last_mut() {
		Some(parent) => parent.children.push(node),
		None => roots.push(node),
	}
}

/// `systemctl list-units`: unit, load, active, sub, description, toned by
/// state; failed units marked.
fn systemctl_units(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let head = lines
		.iter()
		.position(|l| l.text.trim_start().starts_with("UNIT ") && l.text.contains("ACTIVE"))?;
	let mut rows = Vec::new();
	let mut hidden = 0;
	let mut end = lines.len();
	for (n, line) in lines[head + 1..].iter().enumerate() {
		let t = line.text.as_str();
		if t.trim().is_empty() {
			end = head + 1 + n;
			break;
		}
		let t = t.trim_start_matches(|c: char| c == '●' || c == '*' || c.is_whitespace());
		let mut words = t.split_whitespace();
		let (Some(unit), Some(load), Some(active), Some(sub)) =
			(words.next(), words.next(), words.next(), words.next())
		else {
			continue;
		};
		if rows.len() == MAX_ROWS {
			hidden += 1;
			continue;
		}
		let desc = words.collect::<Vec<_>>().join(" ");
		rows.push(vec![
			vec![build::span(unit, "")],
			vec![build::span(load, span_tone(state_tone(load)))],
			vec![build::span(active, span_tone(state_tone(active)))],
			vec![build::span(sub, span_tone(state_tone(sub)))],
			vec![build::span(desc, "")],
		]);
	}
	if rows.is_empty() {
		return None;
	}
	let cols = vec![
		Col { priority: 2, ..Col::new("unit", stencil_i18n::tr!("docs.unit")) },
		Col::new("load", stencil_i18n::tr!("docs.load")),
		Col { priority: 1, ..Col::new("active", stencil_i18n::tr!("docs.active")) },
		Col { priority: 1, ..Col::new("sub", stencil_i18n::tr!("docs.sub")) },
		Col { grow: 1.0, ..Col::new("desc", stencil_i18n::tr!("docs.description")) },
	];
	Some(table_with_footer(build::table(cols, rows), hidden, &lines[end..]))
}

/// `systemctl list-unit-files`: unit file, state (toned), preset.
fn systemctl_files(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	status?;
	let head = lines.iter().position(|l| l.text.starts_with("UNIT FILE"))?;
	let mut rows = Vec::new();
	let mut hidden = 0;
	let mut end = lines.len();
	for (n, line) in lines[head + 1..].iter().enumerate() {
		let mut words = line.text.split_whitespace();
		let (Some(unit), Some(state)) = (words.next(), words.next()) else {
			end = head + 1 + n;
			break;
		};
		if rows.len() == MAX_ROWS {
			hidden += 1;
			continue;
		}
		let preset = words.next().unwrap_or("");
		rows.push(vec![
			vec![build::span(unit, "")],
			vec![build::span(state, span_tone(state_tone(state)))],
			vec![build::span(preset, "muted")],
		]);
	}
	if rows.is_empty() {
		return None;
	}
	let cols = vec![
		Col { grow: 1.0, priority: 2, ..Col::new("unit", stencil_i18n::tr!("docs.unit_file")) },
		Col { priority: 1, ..Col::new("state", stencil_i18n::tr!("docs.state")) },
		Col::new("preset", stencil_i18n::tr!("docs.preset")),
	];
	Some(table_with_footer(build::table(cols, rows), hidden, &lines[end..]))
}

/// A table followed by its overflow line and the command's summary (`7 loaded
/// units listed.`), legend skipped.
fn table_with_footer(table: Node, hidden: usize, rest: &[OutputLine]) -> Node {
	let mut c = vec![table];
	if hidden > 0 {
		c.push(build::overflow(hidden));
	}
	if let Some(summary) = rest.iter().find(|l| l.text.contains(" listed.")) {
		c.push(build::text(vec![build::span(summary.text.trim(), "muted")]));
	}
	build::col(c)
}

/// Owned form of [`LogLine`] accumulated incrementally as journal lines arrive.
enum OwnedLogLine {
	Entry { time: String, host: String, unit: String, msg: String, tone: &'static str },
	Boot(String),
	Note(String),
}

impl LogLine<'_> {
	fn into_owned(self) -> OwnedLogLine {
		match self {
			Self::Entry { time, host, unit, msg, tone } => OwnedLogLine::Entry {
				time: time.to_owned(),
				host: host.to_owned(),
				unit: unit.to_owned(),
				msg: msg.to_owned(),
				tone,
			},
			Self::Boot(id) => OwnedLogLine::Boot(id.to_owned()),
			Self::Note(note) => OwnedLogLine::Note(note.to_owned()),
		}
	}
}

/// Incremental state for `journalctl` (`docs.systemd`): parses each committed
/// journal line once in [`Incremental::push`].
#[derive(Default)]
struct JournalStream {
	entries:    Vec<OwnedLogLine>,
	first_host: Option<String>,
	many_hosts: bool,
}

impl Incremental for JournalStream {
	fn push(&mut self, line: &OutputLine) {
		if line.text.trim().is_empty() {
			return;
		}
		let parsed = log_line(line).into_owned();
		if let OwnedLogLine::Entry { host, .. } = &parsed
			&& !host.is_empty()
		{
			match &self.first_host {
				None => self.first_host = Some(host.clone()),
				Some(first) if first != host => self.many_hosts = true,
				Some(_) => {},
			}
		}
		self.entries.push(parsed);
	}

	fn view(&mut self, tail: &[OutputLine], _status: Option<i32>) -> Option<Node> {
		let mut extra = Vec::new();
		let mut many = self.many_hosts;
		let mut first = self.first_host.as_deref();
		for line in tail {
			if line.text.trim().is_empty() {
				continue;
			}
			let parsed = log_line(line);
			if let LogLine::Entry { host, .. } = parsed
				&& !host.is_empty()
			{
				match first {
					None => first = Some(host),
					Some(f) if f != host => many = true,
					Some(_) => {},
				}
			}
			extra.push(parsed.into_owned());
		}
		if self.entries.is_empty() && extra.is_empty() {
			return None;
		}
		Some(render_journal(&self.entries, &extra, many))
	}
}

/// `journalctl`: journal lines as a log table, one per boot; shown while it
/// runs (`-f`).
/// Renders journal lines attached to a `systemctl status` unit card.
fn log_view(lines: &[&OutputLine]) -> Node {
	let mut s = JournalStream::default();
	for line in lines {
		s.push(line);
	}
	render_journal(&s.entries, &[], s.many_hosts)
}

#[cfg(test)]
fn journal(lines: &[OutputLine], status: Option<i32>, _: &Ctx) -> Option<Node> {
	let mut s = JournalStream::default();
	for line in lines {
		s.push(line);
	}
	s.view(&[], status)
}
/// One line of journal output.
enum LogLine<'a> {
	/// `time host unit[pid]: message` (the time and unit empty for continuation
	/// lines).
	Entry { time: &'a str, host: &'a str, unit: &'a str, msg: &'a str, tone: &'static str },
	/// `-- Boot abc --`.
	Boot(&'a str),
	/// Another `-- … --` marker (`-- No entries --`).
	Note(&'a str),
}

/// Reads a journal line in the `short`, `short-iso`, `short-precise` or
/// `short-monotonic` formats.
fn log_line(line: &OutputLine) -> LogLine<'_> {
	let t = line.text.as_str();
	if let Some(inner) = t.strip_circumfix("-- ", " --") {
		return match inner.strip_prefix("Boot ") {
			Some(id) => LogLine::Boot(id),
			None if inner == "Reboot" => LogLine::Boot(""),
			None => LogLine::Note(inner),
		};
	}
	let tone = priority(line);
	let words: Vec<(usize, &str)> = t
		.split(' ')
		.scan(0, |at, w| {
			let start = *at;
			*at += w.len() + 1;
			Some((start, w))
		})
		.filter(|(_, w)| !w.is_empty())
		.take(3)
		.collect();
	let stamp = match words.as_slice() {
		_ if t.starts_with('[') => t.find(']').map(|at| at + 1),
		[(_, mon), (_, day), (at, clock)]
			if mon.len() == 3
				&& mon.chars().all(char::is_alphabetic)
				&& day.parse::<u8>().is_ok()
				&& clock.contains(':') =>
		{
			Some(at + clock.len())
		},
		[(at, iso), ..]
			if iso.starts_with(|c: char| c.is_ascii_digit())
				&& iso.contains('T')
				&& iso.contains(':') =>
		{
			Some(at + iso.len())
		},
		_ => None,
	};
	let Some(end) = stamp else {
		return LogLine::Entry { time: "", host: "", unit: "", msg: t.trim(), tone };
	};
	let rest = t[end..].trim_start();
	let (host, rest) = rest.split_once(' ').unwrap_or((rest, ""));
	let (unit, msg) = rest.split_once(": ").unwrap_or(("", rest));
	LogLine::Entry { time: &t[..end], host, unit, msg, tone }
}

/// The priority journalctl's colors show: red error, yellow warning, else
/// none.
fn priority(line: &OutputLine) -> &'static str {
	let mut tone = "";
	for (_, pen) in &line.styles {
		match color_tone(pen.fg) {
			"error" => return "error",
			"warning" => tone = "warning",
			_ => {},
		}
	}
	tone
}

/// Whether a color reads as red (error) or yellow (warning).
const fn color_tone(c: Color) -> &'static str {
	match c {
		Color::Indexed(1 | 9 | 52 | 88 | 124 | 160 | 196) => "error",
		Color::Indexed(3 | 11 | 136 | 142 | 178 | 184 | 185 | 214 | 220 | 226) => "warning",
		Color::Rgb(rgb) => match rgb.0 {
			[r, g, b] if r > 170 && g < 110 && b < 110 => "error",
			[r, g, b] if r > 170 && g > 140 && b < 110 => "warning",
			_ => "",
		},
		_ => "",
	}
}

/// Journal lines as a table per boot (time, unit, message toned by priority),
/// hosts shown when they differ.
fn render_journal(committed: &[OwnedLogLine], extra: &[OwnedLogLine], many: bool) -> Node {
	let mut c = Vec::new();
	let mut rows: Vec<Vec<Vec<Span>>> = Vec::new();
	let mut shown = 0;
	let mut hidden = 0;
	for line in committed.iter().chain(extra) {
		match line {
			OwnedLogLine::Boot(id) => {
				flush_log(&mut c, &mut rows, many);
				let label = if id.is_empty() {
					stencil_i18n::tr!("docs.boot").into_owned()
				} else {
					stencil_i18n::tr!("docs.boot_id", id = id)
				};
				c.push(build::rule(vec![build::span(label, "muted")]));
			},
			OwnedLogLine::Note(note) => {
				flush_log(&mut c, &mut rows, many);
				c.push(build::text(vec![build::span(note.as_str(), "muted")]));
			},
			OwnedLogLine::Entry { .. } if shown == MAX_ROWS => hidden += 1,
			OwnedLogLine::Entry { time, host, unit, msg, tone } => {
				shown += 1;
				let mut row = vec![vec![build::span(time.as_str(), "muted")]];
				if many {
					row.push(vec![build::span(host.as_str(), "muted")]);
				}
				row.push(vec![build::span(unit.as_str(), "accent")]);
				row.push(vec![build::span(msg.as_str(), tone)]);
				rows.push(row);
			},
		}
	}
	flush_log(&mut c, &mut rows, many);
	if hidden > 0 {
		c.push(build::overflow(hidden));
	}
	if c.len() == 1 {
		c.pop().expect("one node")
	} else {
		build::col(c)
	}
}
/// Emits the pending journal rows as a table.
fn flush_log(out: &mut Vec<Node>, rows: &mut Vec<Vec<Vec<Span>>>, hosts: bool) {
	if rows.is_empty() {
		return;
	}
	let mut cols = vec![Col::new("time", stencil_i18n::tr!("docs.time"))];
	if hosts {
		cols.push(Col::new("host", stencil_i18n::tr!("docs.host")));
	}
	cols.push(Col { priority: 1, ..Col::new("unit", stencil_i18n::tr!("docs.unit")) });
	cols.push(Col { grow: 1.0, priority: 2, ..Col::new("msg", stencil_i18n::tr!("docs.message")) });
	out.push(build::table(cols, std::mem::take(rows)).role("log"));
}

#[cfg(test)]
mod tests {
	use serde_json::Value;
	use stencil_term::Invocation;

	use super::*;
	use crate::testing::{find, view};

	/// The lens id `open` picks for `line`.
	fn opened(line: &str) -> Option<String> {
		let run = Invocation { line, typed: line, cwd: None };
		open(&Command::parse(&run)?).map(|l| l.id().to_owned())
	}

	/// The final view of `f` over `ansi`.
	fn run(id: &'static str, f: View, ansi: &str) -> Option<Node> {
		view(collect(id, f, Ctx::default()), ansi, 0)
	}

	/// Plain text of every span in `node`.
	fn texts(node: &Node) -> String {
		let mut out = String::new();
		walk(node, &mut out);
		out
	}

	/// Collects span texts (`t`) and `text` props depth-first.
	fn walk(v: &Value, out: &mut String) {
		match v {
			Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
			Value::Object(o) => {
				for (k, v) in o {
					match v {
						Value::String(s) if k == "t" || k == "text" => {
							out.push_str(s);
							out.push('\n');
						},
						_ => walk(v, out),
					}
				}
			},
			_ => {},
		}
	}

	/// The style token of the first span of `cell` in row `row` of `table`
	/// (empty when unstyled).
	fn style<'a>(table: &'a Node, row: usize, cell: &str) -> &'a str {
		table["p"]["rows"][row]["cells"][cell][0]["s"]
			.as_str()
			.unwrap_or("")
	}

	/// Rows of a table node as the plain text of each cell.
	fn rows(table: &Node) -> Vec<Vec<String>> {
		let cols: Vec<&str> = table["p"]["cols"]
			.as_array()
			.expect("cols")
			.iter()
			.map(|c| c["id"].as_str().expect("id"))
			.collect();
		table["p"]["rows"]
			.as_array()
			.expect("rows")
			.iter()
			.map(|r| {
				cols
					.iter()
					.map(|c| {
						r["cells"][*c]
							.as_array()
							.map_or(String::new(), |s| s.iter().filter_map(|s| s["t"].as_str()).collect())
					})
					.collect()
			})
			.collect()
	}

	/// The heads of every section, as text.
	fn heads(node: &Node) -> Vec<String> {
		find(node, "section")
			.iter()
			.map(|s| {
				s["p"]["head"]
					.as_array()
					.expect("head")
					.iter()
					.filter_map(|s| s["t"].as_str())
					.collect()
			})
			.collect()
	}

	#[test]
	fn recognizes_docs_commands() {
		assert_eq!(opened("man ls").as_deref(), Some("docs.man"));
		assert_eq!(opened("man 5 crontab").as_deref(), Some("docs.man"));
		assert_eq!(opened("man -k socket").as_deref(), None);
		assert_eq!(opened("cargo --help").as_deref(), Some("docs.help"));
		assert_eq!(opened("cargo build --help").as_deref(), Some("docs.help"));
		assert_eq!(opened("rg -h").as_deref(), Some("docs.help"));
		assert_eq!(opened("go help build").as_deref(), Some("docs.help"));
		assert_eq!(opened("git --help").as_deref(), None);
		assert_eq!(opened("curl --help -v").as_deref(), None);
		assert_eq!(opened("df -h").as_deref(), None);
		assert_eq!(opened("tldr tar").as_deref(), Some("docs.tldr"));
		assert_eq!(opened("tldr --update").as_deref(), None);
		assert_eq!(opened("systemctl status nginx").as_deref(), Some("docs.systemd"));
		assert_eq!(opened("systemctl").as_deref(), Some("docs.systemd"));
		assert_eq!(opened("systemctl restart nginx").as_deref(), None);
		assert_eq!(opened("journalctl -u nginx -o short-iso").as_deref(), Some("docs.systemd"));
		assert_eq!(opened("journalctl -o json").as_deref(), None);
		assert_eq!(opened("journalctl --list-boots").as_deref(), None);
	}

	#[test]
	fn man_page_sections_and_options() {
		for fixture in [
			include_str!("../tests/fixtures/docs/man_ls.txt"),
			include_str!("../tests/fixtures/docs/man_ls_sgr.txt"),
		] {
			let node = run("docs.man", man, fixture).expect("man view");
			let title = texts(find(&node, "text")[0]);
			assert!(title.contains("LS(1)") && title.contains("General Commands Manual"), "{title}");
			let heads = heads(&node);
			assert_eq!(heads[..3], ["NAME", "SYNOPSIS", "DESCRIPTION"]);
			assert!(heads.contains(&"SEE ALSO".to_owned()));
			assert!(!texts(&node).contains("macOS 27.0"), "footer skipped");
			let sections = find(&node, "section");
			assert_ne!(sections[2]["p"]["collapsed"], true);
			assert_eq!(sections[3]["p"]["collapsed"], true);
			assert!(
				texts(find(sections[1], "code")[0])
					.starts_with("ls [-@ABCFGHILOPRSTUWabcdefghiklmnopqrstuvwxy1%,]")
			);
			let options = rows(find(sections[2], "table")[0]);
			let flags: Vec<&str> = options.iter().map(|r| r[0].as_str()).collect();
			assert_eq!(flags[..3], ["-@", "-A", "-B"]);
			assert!(flags.contains(&"-D format") && flags.contains(&"--color=when"));
			let a = options.iter().find(|r| r[0] == "-A").expect("-A");
			assert!(
				a[1].starts_with("Include directory entries") && a[1].ends_with("-I is specified."),
				"{}",
				a[1]
			);
			let examples = find(find(&node, "section")[4], "code")
				.iter()
				.map(|c| texts(c))
				.collect::<String>();
			assert!(examples.contains("$ ls -lt /var/log"), "{examples}");
		}
	}

	#[test]
	fn man_keeps_emphasis_as_markdown() {
		let node = run("docs.man", man, include_str!("../tests/fixtures/docs/man_ls_sgr.txt"))
			.expect("man view");
		let md = find(&node, "md")
			.iter()
			.map(|m| m["p"]["text"].as_str().unwrap_or("").to_owned())
			.collect::<String>();
		assert!(md.contains("names a _file_ of a type other than directory, **ls**"), "{md}");
	}

	#[test]
	fn man_resolves_overstrike_in_text() {
		let line = OutputLine {
			text:   "N\u{8}NA\u{8}AM\u{8}ME\u{8}E _\u{8}f_\u{8}i".into(),
			styles: Vec::new(),
			links:  Vec::new(),
		};
		let s = Styled::of(&line);
		assert_eq!(s.plain, "NAME fi");
		let runs = [
			(String::from("NAME"), true, false),
			(String::from(" "), false, false),
			(String::from("fi"), false, true),
		];
		assert_eq!(s.runs(0..s.chars.len()), runs);
	}

	#[test]
	fn man_without_sections_unwraps() {
		assert!(run("docs.man", man, "No manual entry for frobnicate\n").is_none());
	}

	#[test]
	fn clap_help() {
		let node = run("docs.help", help, include_str!("../tests/fixtures/docs/help_cargo.txt"))
			.expect("help view");
		let usage = texts(find(&node, "code")[0]);
		assert!(
			usage.contains(
				"cargo [+toolchain] [OPTIONS] [COMMAND]\ncargo [+toolchain] [OPTIONS] -Zscript"
			),
			"{usage}"
		);
		assert_eq!(heads(&node), ["Options", "Commands"]);
		let tables = find(&node, "table");
		let options = rows(tables[0]);
		assert_eq!(options[0], ["-V, --version", "Print version info and exit"]);
		assert!(options.iter().any(|r| r[0] == "-C <DIRECTORY>"));
		let z = options.iter().find(|r| r[0] == "-Z <FLAG>").expect("-Z");
		assert_eq!(z[1], "Unstable (nightly-only) flags to Cargo, see 'cargo -Z help' for details");
		let commands = rows(tables[1]);
		assert_eq!(commands[0], ["build, b", "Compile the current package"]);
		assert!(!commands.iter().any(|r| r[0] == "..."));
		let flag = &tables[0]["p"]["rows"][0]["cells"]["name"][0];
		assert_eq!((flag["t"].as_str(), flag["s"].as_str()), (Some("-V"), Some("mono accent")));
	}

	#[test]
	fn clap_help_wrapped_descriptions() {
		let node = run("docs.help", help, include_str!("../tests/fixtures/docs/help_rg.txt"))
			.expect("help view");
		let options = rows(find(&node, "table").into_iter().last().expect("options"));
		let engine = options
			.iter()
			.find(|r| r[0] == "--engine <ENGINE>")
			.expect("--engine");
		assert!(engine[1].ends_with("[possible values: default, pcre2, auto]"), "{}", engine[1]);
		assert!(options.iter().any(|r| r[0] == "-., --hidden"));
		assert_eq!(heads(&node), ["Arguments", "Options"]);
	}

	#[test]
	fn gnu_help() {
		let node = run("docs.help", help, include_str!("../tests/fixtures/docs/help_gls.txt"))
			.expect("help view");
		assert_eq!(texts(find(&node, "code")[0]).trim(), "gls [OPTION]... [FILE]...");
		let options = rows(find(&node, "table")[0]);
		assert_eq!(options[0], ["-a, --all", "do not ignore entries starting with ."]);
		let c = options.iter().find(|r| r[0] == "-c").expect("-c");
		assert!(
			c[1].starts_with("with -lt: sort by, and show, ctime")
				&& c[1].ends_with("otherwise: sort by ctime, newest first")
		);
		assert!(options.iter().any(|r| r[0] == "--color[=WHEN]"));
		let exit = rows(find(&node, "table")[1]);
		assert_eq!(exit[0], ["0", "if OK,"]);
		assert!(
			texts(&node)
				.contains("Mandatory arguments to long options are mandatory for short options too.")
		);
	}

	#[test]
	fn help_commands_with_examples() {
		let node = run("docs.help", help, include_str!("../tests/fixtures/docs/help_bun.txt"))
			.expect("help view");
		let commands = rows(find(&node, "table")[0]);
		assert_eq!(commands[0], ["run", "Execute a file with Bun"]);
		assert!(
			commands
				.iter()
				.any(|r| r[0] == "patch <pkg>" && r[1] == "Prepare a package for patching")
		);
	}

	#[test]
	fn help_commands_without_a_colon() {
		let ansi = concat!(
			"FLAGS\n",
			"  --auto      Auto-approve permissions\n",
			"  --continue  Continue the last session\n\n",
			"SUBCOMMANDS\n",
			"  upgrade, update    Upgrade OpenCode\n",
			"  session            Manage sessions\n",
		);
		let node = run("docs.help", help, ansi).expect("help view");
		let index = heads(&node)
			.iter()
			.position(|head| *head == "SUBCOMMANDS")
			.unwrap();
		let section = find(&node, "section")[index];
		let expected = [["upgrade, update", "Upgrade OpenCode"], ["session", "Manage sessions"]];
		assert_eq!(rows(find(section, "table")[0]), expected);
	}

	#[test]
	fn help_with_only_commands() {
		let ansi = "commands\n  init  Create a project\n  run   Run a project\n";
		let node = run("docs.help", help, ansi).expect("help view");
		let expected = [["init", "Create a project"], ["run", "Run a project"]];
		assert_eq!(rows(find(&node, "table")[0]), expected);
	}

	#[test]
	fn sparse_help_unwraps() {
		assert!(
			run("docs.help", help, include_str!("../tests/fixtures/docs/help_which.txt")).is_none()
		);
		assert!(run("docs.help", help, "Usage: tool [-v]\n  -v  verbose\n").is_none());
	}

	#[test]
	fn tldr_examples() {
		for (fixture, count) in [
			(include_str!("../tests/fixtures/docs/tldr_tar.txt"), 4),
			(include_str!("../tests/fixtures/docs/tldr_tealdeer.txt"), 2),
		] {
			let node = run("docs.tldr", tldr, fixture).expect("tldr view");
			let code = find(&node, "code");
			assert_eq!(code.len(), count);
			assert_eq!(code[0]["p"]["lang"], "sh");
			assert!(
				code[0]["p"]["text"]
					.as_str()
					.is_some_and(|t| t.starts_with("tar cf path/to/target.tar"))
			);
			assert!(texts(&node).contains("[c]reate an archive and write it to a [f]ile\n"));
			assert!(!texts(&node).contains("- [c]reate"));
		}
		assert!(run("docs.tldr", tldr, "`frob` page not found.\n").is_none());
	}

	#[test]
	fn systemctl_status_cards() {
		let node = run(
			"docs.systemd",
			systemctl_status,
			include_str!("../tests/fixtures/docs/systemctl_status.txt"),
		)
		.expect("status view");
		let cards = find(&node, "card");
		assert_eq!(cards.len(), 2);
		assert_eq!(cards[0]["p"]["tone"], "success");
		assert_eq!(cards[1]["p"]["tone"], "error");
		let badges = find(&node, "badge");
		assert_eq!(
			(badges[0]["p"]["text"].as_str(), badges[0]["p"]["tone"].as_str()),
			(Some("active (running)"), Some("success"))
		);
		assert_eq!(badges[1]["p"]["text"], "failed (Result: exit-code)");
		let kv = texts(find(cards[0], "kv")[0]);
		assert!(kv.contains("Main PID\n845 (nginx)") && kv.contains("Memory\n9.8M"), "{kv}");
		assert!(!kv.contains("CGroup"));
		let tree = find(cards[0], "tree");
		assert_eq!(tree[0]["p"]["nodes"].as_array().map(Vec::len), Some(3));
		let logs = rows(find(cards[0], "table")[0]);
		assert_eq!(logs.len(), 4);
		assert_eq!(logs[3][1], "nginx[847]");
		let logs = find(cards[1], "table")[0];
		let tones: Vec<&str> = (0..4).map(|r| style(logs, r, "msg")).collect();
		assert_eq!(tones, ["", "error", "error", "warning"]);
	}

	#[test]
	fn cgroup_nesting() {
		let tree = cgroup_tree(&[
			"  ├─user.slice",
			"  │ └─1300 -bash",
			"  └─system.slice",
			"    ├─cron.service",
			"    │ └─700 /usr/sbin/cron -f",
		]);
		assert_eq!(tree.len(), 2);
		assert_eq!(tree[0].children.len(), 1);
		assert_eq!(tree[1].children[0].children[0].label[0]["t"], "700");
	}

	#[test]
	fn systemctl_units_table() {
		let node = run(
			"docs.systemd",
			systemctl_units,
			include_str!("../tests/fixtures/docs/systemctl_units.txt"),
		)
		.expect("units view");
		let units = rows(find(&node, "table")[0]);
		assert_eq!(units.len(), 7);
		assert_eq!(units[2][..4], ["backup.service", "loaded", "failed", "failed"]);
		assert_eq!(units[6][4], "Create Volatile Files and Directories");
		assert_eq!(style(find(&node, "table")[0], 2, "active"), "error");
		assert!(texts(&node).contains("7 loaded units listed."));
		assert!(!texts(&node).contains("LOAD   ="));
	}

	#[test]
	fn journal_lines_and_boots() {
		let node =
			run("docs.systemd", journal, include_str!("../tests/fixtures/docs/journalctl.txt"))
				.expect("journal view");
		let tables = find(&node, "table");
		assert_eq!(tables.len(), 2);
		assert!(texts(find(&node, "rule")[0]).contains("Boot 3f1c2a9d8e7b4c6a9f0e1d2c3b4a5968"));
		let first = rows(tables[0]);
		assert_eq!(first[0][..2], ["Sep 29 23:58:01", "CRON[4411]"]);
		assert_eq!(style(tables[0], 3, "msg"), "warning");
		assert_eq!(style(tables[1], 2, "msg"), "error");
		assert_eq!(style(tables[1], 1, "msg"), "");
	}

	#[test]
	fn journal_iso_and_continuations() {
		let ansi = "2026-09-29T10:12:03+0000 web1 app[9]: first\n    second line\n[    1.204518] \
		            web1 kernel: booted\n-- No entries --\n";
		let node = run("docs.systemd", journal, ansi).expect("journal view");
		let log = rows(find(&node, "table")[0]);
		assert_eq!(log, [
			["2026-09-29T10:12:03+0000", "app[9]", "first"],
			["", "", "second line"],
			["[    1.204518]", "kernel", "booted"]
		]);
		assert!(texts(&node).contains("No entries"));
	}
}

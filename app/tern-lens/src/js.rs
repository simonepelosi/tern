//! JavaScript and TypeScript tooling: `tsc` diagnostics, linters and
//! formatter checks, test runners, and package managers (installs, outdated
//! tables, dependency and `why` trees, script lists).

use std::{collections::HashSet, path::Path};

use stencil_term::{Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family,
	build::{self, Col, Diag, Item, MAX_ROWS, Node, NodeExt, Severity, Span, TreeNode, span},
	collect, collect_done,
	command::Command,
	parse::{self, Branch, Forest},
};

/// A view builder handed to [`collect`].
type Viewer = fn(&[OutputLine], Option<i32>, &Ctx) -> Option<Node>;

/// `tsc` options that print something other than diagnostics or never finish.
const TSC_DECLINE: &[&str] = &[
	"--watch",
	"-w",
	"--init",
	"--version",
	"-v",
	"--help",
	"-h",
	"--all",
	"--showConfig",
	"--listFilesOnly",
];
/// Linter options that print help, versions, configs or rule lists.
const LINT_DECLINE: &[&str] =
	&["--help", "-h", "--version", "-v", "-V", "--init", "--print-config", "--rules", "--env-info"];
/// `jest` options that watch or print machine output.
const JEST_DECLINE: &[&str] =
	&["--watch", "--watchAll", "--json", "--help", "--version", "--listTests", "--showConfig"];
/// `mocha` options that watch or list instead of running.
const MOCHA_DECLINE: &[&str] =
	&["--watch", "-w", "--help", "-h", "--version", "-V", "--list-reporters"];
/// Package-manager options that print help, versions or machine output.
const PM_DECLINE: &[&str] = &["--help", "-h", "--version", "-v", "--json", "--parseable"];
/// Reporter/format names whose output these lenses read.
const READABLE: &[&str] = &["stylish", "default", "unix", "pretty", "spec", "tap", "verbose"];
/// `bun` options that take a value before the subcommand.
const BUN_VALUED: &[&str] = &["--cwd", "-c", "--config"];
/// `npm` options that take a value before the subcommand.
const NPM_VALUED: &[&str] = &["--prefix", "-C", "--workspace", "-w", "--loglevel"];
/// `pnpm` options that take a value before the subcommand.
const PNPM_VALUED: &[&str] = &["-C", "--dir", "--filter", "-F"];
/// `yarn` options that take a value before the subcommand.
const YARN_VALUED: &[&str] = &["--cwd", "--modules-folder"];
/// Column ids for outdated-table columns beyond package/current/wanted/latest.
const EXTRA: [&str; 8] = ["x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7"];

/// JavaScript and TypeScript tooling.
pub const FAMILY: Family = Family {
	title_key: "families.javascript",
	lenses: &[
		Builtin {
			id:           "js.tsc",
			name_key:     "builtins.js_tsc_name",
			commands_key: "builtins.js_tsc_commands",
		},
		Builtin {
			id:           "js.lint",
			name_key:     "builtins.js_lint_name",
			commands_key: "builtins.js_lint_commands",
		},
		Builtin {
			id:           "js.test",
			name_key:     "builtins.js_test_name",
			commands_key: "builtins.js_test_commands",
		},
		Builtin {
			id:           "js.install",
			name_key:     "builtins.js_install_name",
			commands_key: "builtins.js_install_commands",
		},
		Builtin {
			id:           "js.pkg",
			name_key:     "builtins.js_pkg_name",
			commands_key: "builtins.js_pkg_commands",
		},
	],
	open,
};

/// A lens for the JavaScript tool the command line runs.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let (id, view): (&'static str, Viewer) = match cmd.program.as_str() {
		"tsc" | "vue-tsc" if !cmd.flag(TSC_DECLINE) => ("js.tsc", diagnostics),
		"eslint" | "oxlint" if !cmd.flag(LINT_DECLINE) && readable(cmd, &["--format", "-f"]) => {
			("js.lint", diagnostics)
		},
		"biome"
			if matches!(cmd.sub(&[]), Some("check" | "lint" | "format" | "ci"))
				&& readable(cmd, &["--reporter"]) =>
		{
			("js.lint", diagnostics)
		},
		"prettier" if cmd.flag(&["--check", "-c", "--list-different", "-l"]) => ("js.lint", prettier),
		"jest" if !cmd.flag(JEST_DECLINE) => ("js.test", jest),
		"vitest"
			if (cmd.sub(&[]) == Some("run") || cmd.flag(&["--run"]))
				&& !cmd.flag(&["--watch"])
				&& readable(cmd, &["--reporter"]) =>
		{
			("js.test", jest)
		},
		"node"
			if cmd.flag(&["--test"])
				&& !cmd.flag(&["--watch"])
				&& readable(cmd, &["--test-reporter"]) =>
		{
			("js.test", node_test)
		},
		"mocha" if !cmd.flag(MOCHA_DECLINE) && readable(cmd, &["--reporter", "-R"]) => {
			("js.test", mocha)
		},
		"bun" | "npm" | "pnpm" | "yarn" if !cmd.flag(PM_DECLINE) => package_manager(cmd)?,
		_ => return None,
	};
	Some(if id == "js.pkg" {
		collect_done(id, view, Ctx::of(cmd))
	} else {
		collect(id, view, Ctx::of(cmd))
	})
}

/// Whether the output format chosen with any of `names` (if any) is one these
/// lenses read.
fn readable(cmd: &Command<'_>, names: &[&str]) -> bool {
	cmd.value(names).is_none_or(|f| READABLE.contains(&f))
}

/// The lens for a `bun`/`npm`/`pnpm`/`yarn` subcommand; `run <script>` and
/// other arbitrary-output subcommands decline.
fn package_manager(cmd: &Command<'_>) -> Option<(&'static str, Viewer)> {
	let install: (&'static str, Viewer) = ("js.install", install);
	let outdated: (&'static str, Viewer) = ("js.pkg", outdated);
	let tree: (&'static str, Viewer) = ("js.pkg", dependencies);
	let why: (&'static str, Viewer) = ("js.pkg", why);
	let scripts: (&'static str, Viewer) = ("js.pkg", scripts);
	let test: (&'static str, Viewer) = ("js.test", bun_test);
	match cmd.program.as_str() {
		"bun" => {
			let rest = cmd.rest(BUN_VALUED);
			match cmd.sub(BUN_VALUED)? {
				"test" if !cmd.flag(&["--watch"]) => Some(test),
				"install" | "i" | "add" | "a" | "remove" | "rm" | "update" => Some(install),
				"outdated" => Some(outdated),
				"pm" if first_word(rest) == Some("ls") => Some(tree),
				"pm" if first_word(rest) == Some("why") => Some(why),
				"list" => Some(tree),
				"why" => Some(why),
				"run" if first_word(rest).is_none() => Some(scripts),
				_ => None,
			}
		},
		"npm" => {
			let rest = cmd.rest(NPM_VALUED);
			match cmd.sub(NPM_VALUED)? {
				"install" | "i" | "in" | "add" | "ci" | "clean-install" | "uninstall" | "un"
				| "remove" | "rm" | "r" | "update" | "up" | "upgrade" => Some(install),
				"outdated" => Some(outdated),
				"ls" | "list" | "ll" | "la" => Some(tree),
				"explain" | "why" => Some(("js.pkg", explain)),
				"run" | "run-script" | "rum" | "urn" if first_word(rest).is_none() => Some(scripts),
				_ => None,
			}
		},
		"pnpm" => {
			let rest = cmd.rest(PNPM_VALUED);
			match cmd.sub(PNPM_VALUED)? {
				"install" | "i" | "add" | "remove" | "rm" | "uninstall" | "un" | "update" | "up"
				| "upgrade" => Some(install),
				"outdated" => Some(outdated),
				"ls" | "list" | "ll" | "la" => Some(tree),
				"why" => Some(why),
				"run" if first_word(rest).is_none() => Some(scripts),
				_ => None,
			}
		},
		"yarn" => match cmd.sub(YARN_VALUED) {
			None | Some("install" | "add" | "remove" | "upgrade" | "up") => Some(install),
			Some("outdated") => Some(outdated),
			Some("list") => Some(tree),
			_ => None,
		},
		_ => None,
	}
}

/// The first argument that isn't an option.
fn first_word(args: &[String]) -> Option<&str> {
	args
		.iter()
		.map(String::as_str)
		.find(|a| !a.starts_with('-'))
}

/// Leading whitespace of `line` in bytes.
fn indent(line: &str) -> usize {
	line.len() - line.trim_start().len()
}

/// Leading ASCII digits of `s` as a number and the text after them.
fn digits(s: &str) -> Option<(u32, &str)> {
	let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
	Some((s[..end].parse().ok()?, &s[end..]))
}

/// `path:line[:col]` at the start of `s` and the text after it; the path must
/// look like one (contain `.` or `/`, no whitespace).
fn location(s: &str) -> Option<(&str, u32, Option<u32>, &str)> {
	let (path, rest) = s.split_once(':')?;
	if path.is_empty() || path.contains(char::is_whitespace) || !path.contains(['.', '/']) {
		return None;
	}
	let (line, rest) = digits(rest)?;
	match rest.strip_prefix(':').and_then(digits) {
		Some((col, rest)) => Some((path, line, Some(col), rest)),
		None => Some((path, line, None, rest)),
	}
}

/// The severity a tool's word names.
fn severity(word: &str) -> Option<Severity> {
	match word {
		"error" | "fatal" => Some(Severity::Error),
		"warning" | "warn" => Some(Severity::Warning),
		"info" | "message" | "note" => Some(Severity::Note),
		"help" | "hint" => Some(Severity::Help),
		_ => None,
	}
}

/// A leading `rule-id: ` (`eslint(no-debugger)`, `lint/style/useConst`) split
/// off a message.
fn split_code(s: &str) -> (Option<String>, &str) {
	match s.split_once(": ") {
		Some((code, message))
			if !code.is_empty() && !code.contains(' ') && code.contains(['(', '/']) =>
		{
			(Some(code.to_owned()), message)
		},
		_ => (None, s),
	}
}

/// How the diagnostic being read continues on the lines after its header.
enum Shape {
	/// `tsc`: message continuation, numbered source lines, `~~~` squiggles.
	Tsc,
	/// oxlint's miette report: `╭─[path:line:col]`, `N │ code`, `help:`.
	Miette,
	/// Biome: glyph message, `> N │ code` snippet, `i` notes and fix diffs.
	Biome,
	/// A block to skip (Biome's closing command summary).
	Skip,
}

/// A diagnostic whose body is still arriving.
struct Open {
	/// What has been read so far.
	diag:    Diag,
	/// How its body reads.
	shape:   Shape,
	/// Source lines seen, with their numbers.
	snippet: Vec<(u32, String)>,
	/// The message is complete (tsc: a blank line or source followed; Biome: a
	/// note followed).
	settled: bool,
}

impl Open {
	/// Starts a diagnostic of `shape`.
	const fn new(diag: Diag, shape: Shape) -> Self {
		Self { diag, shape, snippet: Vec::new(), settled: false }
	}

	/// Takes `line` (trimmed `t`) into the body; `false` when it doesn't belong.
	fn feed(&mut self, line: &str, t: &str) -> bool {
		match self.shape {
			Shape::Tsc => {
				if t.is_empty() {
					self.settled = true;
				} else if !self.settled && line.starts_with(char::is_whitespace) {
					self.diag.message.push('\n');
					self.diag.message.push_str(t);
				} else if let Some((n, code)) =
					digits(line).and_then(|(n, r)| Some((n, r.strip_prefix(' ')?)))
				{
					self.snippet.push((n, code.to_owned()));
					self.settled = true;
				} else if line.starts_with(char::is_whitespace) {
					if !t.chars().all(|c| c == '~') {
						self.diag.notes.push(t.to_owned());
					}
				} else {
					return false;
				}
				true
			},
			Shape::Miette => {
				if let Some(at) = t.strip_circumfix("╭─[", ']') {
					match location(at) {
						Some((path, l, c, _)) => {
							self.diag.path = Some(path.to_owned());
							self.diag.line = Some(l);
							self.diag.col = c;
						},
						None => self.diag.path = Some(at.to_owned()),
					}
				} else if let Some(note) = t
					.strip_prefix("help: ")
					.or_else(|| t.strip_prefix("note: "))
				{
					self.diag.notes.push(note.to_owned());
				} else if let Some((n, code)) = bar_line(t) {
					self.snippet.push((n, code.to_owned()));
				} else if !(t.is_empty() || t.starts_with(['·', '╰', '│', ':'])) {
					return false;
				}
				true
			},
			Shape::Biome => {
				if let Some((sev, message)) = biome_glyph(t) {
					if self.diag.message.is_empty() {
						self.diag.severity = sev;
						message.clone_into(&mut self.diag.message);
					} else {
						self.settled = true;
						self.diag.notes.push(message.to_owned());
					}
				} else if !self.settled
					&& let Some((n, code)) = bar_line(t)
				{
					self.snippet.push((n, code.to_owned()));
				}
				true
			},
			Shape::Skip => true,
		}
	}

	/// The finished diagnostic, `None` for skipped blocks and empty headers.
	fn close(self) -> Option<Diag> {
		if matches!(self.shape, Shape::Skip) || self.diag.message.is_empty() {
			return None;
		}
		let mut diag = self.diag;
		if let Some(&(start, _)) = self.snippet.first() {
			let text: Vec<&str> = self.snippet.iter().map(|(_, l)| l.as_str()).collect();
			diag.snippet = Some((start, text.join("\n")));
		}
		Some(diag)
	}
}

/// A numbered source line `N │ code` (Biome marks the reported one `> N │`).
fn bar_line(t: &str) -> Option<(u32, &str)> {
	let t = t.strip_prefix('>').map_or(t, str::trim_start);
	let (n, rest) = digits(t)?;
	let rest = rest.trim_start().strip_prefix('│')?;
	Some((n, rest.strip_prefix(' ').unwrap_or(rest)))
}

/// Biome's message glyph line: `× error`, `! warning`, `i info`.
fn biome_glyph(t: &str) -> Option<(Severity, &str)> {
	let mut chars = t.chars();
	let sev = match chars.next()? {
		'×' | '✖' => Severity::Error,
		'!' | '⚠' => Severity::Warning,
		'i' | 'ℹ' => Severity::Note,
		_ => return None,
	};
	Some((sev, chars.as_str().strip_prefix(' ')?.trim_start()))
}

/// A `tsc` diagnostic header: pretty `path:l:c - error TS1: msg`, plain
/// `path(l,c): error TS1: msg`, or a bare `error TS1: msg`.
fn tsc_header(line: &str) -> Option<Diag> {
	if let Some((at, rest)) = line.split_once(" - ")
		&& let Some((path, l, c, "")) = location(at)
		&& let Some(d) = tsc_message(rest)
	{
		return Some(Diag { path: Some(path.to_owned()), line: Some(l), col: c, ..d });
	}
	if let Some((head, rest)) = line.split_once("): ")
		&& let Some((path, pos)) = head.rsplit_once('(')
		&& let Some((l, c)) = pos.split_once(',')
		&& let (Ok(l), Ok(c)) = (l.parse(), c.parse())
		&& let Some(d) = tsc_message(rest)
	{
		return Some(Diag { path: Some(path.to_owned()), line: Some(l), col: Some(c), ..d });
	}
	tsc_message(line)
}

/// `error TS2322: message` as a diagnostic without a location.
fn tsc_message(s: &str) -> Option<Diag> {
	let (word, rest) = s.split_once(' ')?;
	let severity = severity(word)?;
	let (code, message) = rest.split_once(": ")?;
	let number = code.strip_prefix("TS")?;
	if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	Some(Diag {
		severity,
		code: Some(code.to_owned()),
		message: message.to_owned(),
		..Diag::default()
	})
}

/// Biome's `path:l:c category  TAGS  ━━━` header; a lone word (`lint ━━━`) is
/// its closing summary, skipped.
fn biome_header(line: &str) -> Option<Open> {
	let head = line.strip_suffix('━')?.trim_end_matches('━').trim_end();
	let mut words = head.split_whitespace();
	let first = words.next()?;
	let Some(code) = words.next() else {
		return Some(Open::new(Diag::default(), Shape::Skip));
	};
	let mut diag = Diag { code: Some(code.to_owned()), ..Diag::default() };
	match location(first) {
		Some((path, l, c, "")) => {
			diag.path = Some(path.to_owned());
			diag.line = Some(l);
			diag.col = c;
		},
		_ => diag.path = Some(first.to_owned()),
	}
	Some(Open::new(diag, Shape::Biome))
}

/// oxlint's `× rule: message` / `⚠ rule: message` header.
fn miette_header(t: &str) -> Option<Diag> {
	let mut chars = t.chars();
	let severity = match chars.next()? {
		'×' => Severity::Error,
		'⚠' => Severity::Warning,
		'☞' | 'ℹ' => Severity::Note,
		_ => return None,
	};
	let (code, message) = split_code(chars.as_str().strip_prefix(' ')?.trim_start());
	Some(Diag { severity, code, message: message.to_owned(), ..Diag::default() })
}

/// An eslint stylish row `12:5  error  message  rule-id` (under a path header).
fn stylish_item(t: &str) -> Option<Diag> {
	let (pos, rest) = t.split_once(char::is_whitespace)?;
	let (l, c) = pos.split_once(':')?;
	let (l, c) = (l.parse().ok()?, c.parse().ok()?);
	let (word, rest) = rest.trim_start().split_once(char::is_whitespace)?;
	let severity = severity(word)?;
	let rest = rest.trim();
	let (message, code) = match rest.rsplit_once("  ") {
		Some((m, rule)) if !rule.trim().is_empty() && !rule.trim().contains(' ') => {
			(m.trim_end(), Some(rule.trim().to_owned()))
		},
		_ => (rest, None),
	};
	Some(Diag {
		severity,
		code,
		message: message.to_owned(),
		line: Some(l),
		col: Some(c),
		..Diag::default()
	})
}

/// A one-line `path:l:c: warning rule: message help: …` report.
fn unix_line(t: &str) -> Option<Diag> {
	let (path, l, c, rest) = location(t)?;
	let (word, rest) = rest.strip_prefix(':')?.trim_start().split_once(' ')?;
	let severity = severity(word.trim_end_matches(':'))?;
	let (code, rest) = split_code(rest.trim_start());
	let (message, notes) = match rest.split_once(" help: ") {
		Some((m, help)) => (m, vec![help.to_owned()]),
		None => (rest, Vec::new()),
	};
	Some(Diag {
		severity,
		code,
		message: message.to_owned(),
		path: Some(path.to_owned()),
		line: Some(l),
		col: c,
		notes,
		..Diag::default()
	})
}

/// A closing count line (`Found 3 errors in 2 files.`, `✖ 6 problems`, `Checked
/// 2 files in 20ms.`).
fn is_summary(t: &str) -> bool {
	(t.starts_with("Found ")
		&& (t.contains(" error") || t.contains(" warning") || t.contains(" info")))
		|| (t.starts_with("✖ ") && t.contains(" problem"))
		|| (t.starts_with("Checked ") && t.contains(" file"))
		|| t.starts_with("Finished in ")
		|| t.contains("potentially fixable")
}

/// Files away the diagnostic being read, if any.
fn close(open: &mut Option<Open>, diags: &mut Vec<Diag>) {
	if let Some(d) = open.take().and_then(Open::close) {
		diags.push(d);
	}
}

/// Diagnostics in any of the formats above, and the tool's summary lines.
fn read_diagnostics(lines: &[OutputLine]) -> (Vec<Diag>, Vec<String>) {
	let mut diags = Vec::new();
	let mut summary = Vec::new();
	let mut open: Option<Open> = None;
	let mut file: Option<String> = None;
	let mut table = false;
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim_start();
		if is_summary(t) {
			close(&mut open, &mut diags);
			table = t.starts_with("Found ");
			summary.push(t.to_owned());
			continue;
		}
		if table
			&& (t.is_empty() || t.starts_with("Errors") || t.starts_with(|c: char| c.is_ascii_digit()))
		{
			continue;
		}
		table = false;
		if let Some(d) = tsc_header(line) {
			close(&mut open, &mut diags);
			open = Some(Open::new(d, Shape::Tsc));
			continue;
		}
		if let Some(o) = biome_header(line) {
			close(&mut open, &mut diags);
			open = Some(o);
			continue;
		}
		let quoted = matches!(open, Some(Open { shape: Shape::Biome | Shape::Skip, .. }));
		if !quoted && let Some(d) = miette_header(t) {
			close(&mut open, &mut diags);
			open = Some(Open::new(d, Shape::Miette));
			continue;
		}
		if line.starts_with(char::is_whitespace)
			&& let Some(d) = stylish_item(t)
		{
			close(&mut open, &mut diags);
			diags.push(Diag { path: file.clone(), ..d });
			continue;
		}
		if let Some(d) = unix_line(t) {
			close(&mut open, &mut diags);
			diags.push(d);
			continue;
		}
		if let Some(o) = open.as_mut()
			&& o.feed(line, t)
		{
			continue;
		}
		close(&mut open, &mut diags);
		if !t.is_empty() && !line.starts_with(char::is_whitespace) {
			file = Some(t.to_owned());
		}
	}
	close(&mut open, &mut diags);
	(diags, summary)
}

/// `js.tsc` / `js.lint`: diagnostic cards grouped by file under error/warning
/// counts.
fn diagnostics(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let (diags, summary) = read_diagnostics(lines);
	if diags.is_empty() && summary.is_empty() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let errors = diags
		.iter()
		.filter(|d| d.severity == Severity::Error)
		.count();
	let warnings = diags
		.iter()
		.filter(|d| d.severity == Severity::Warning)
		.count();
	let mut chips = Vec::new();
	if errors > 0 {
		chips.push(build::badge(stencil_i18n::tr!("counts.errors", count = errors), "error"));
	}
	if warnings > 0 {
		chips.push(build::badge(stencil_i18n::tr!("counts.warnings", count = warnings), "warning"));
	}
	if diags.is_empty() {
		chips.push(build::badge(stencil_i18n::tr!("js.no_problems"), "success"));
	}
	let mut out = vec![build::row(chips)];
	if !summary.is_empty() {
		out.push(build::text(vec![span(summary.join(" · "), "muted")]));
	}
	out.extend(by_file(&diags, cwd));
	Some(build::col(out))
}

/// One section per file (in order of first appearance) holding its diagnostic
/// cards.
fn by_file(diags: &[Diag], cwd: Option<&Path>) -> Vec<Node> {
	let mut groups: Vec<(Option<&str>, Vec<&Diag>)> = Vec::new();
	for d in diags.iter().take(MAX_ROWS) {
		let path = d.path.as_deref();
		match groups.iter_mut().find(|(p, _)| *p == path) {
			Some((_, group)) => group.push(d),
			None => groups.push((path, vec![d])),
		}
	}
	let mut out: Vec<Node> = groups
		.into_iter()
		.map(|(path, group)| {
			let mut head = match path {
				Some(p) => vec![build::path(p, cwd)],
				None => vec![span(stencil_i18n::tr!("js.general"), "strong")],
			};
			head.push(span(
				format!("  {}", stencil_i18n::tr!("counts.problems", count = group.len())),
				"muted",
			));
			let card = |d: &&Diag| {
				if path.is_some() {
					build::file_diagnostic(d, cwd)
				} else {
					build::diagnostic(d, cwd)
				}
			};
			build::section(head, group.iter().map(card).collect())
		})
		.collect();
	if diags.len() > MAX_ROWS {
		out.push(build::overflow(diags.len() - MAX_ROWS));
	}
	out
}

/// `prettier --check` / `--list-different`: the files that need formatting.
fn prettier(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let cwd = ctx.cwd.as_deref();
	let mut items = Vec::new();
	let mut summary = None;
	let mut unformatted = 0;
	for l in lines {
		let t = l.text.trim();
		if let Some(rest) = t.strip_prefix("[warn] ") {
			if rest.contains(' ') {
				summary = Some(rest.to_owned());
			} else {
				unformatted += 1;
				items.push(Item {
					label: vec![build::path(rest, cwd)],
					tone: Some("warning"),
					..Item::default()
				});
			}
		} else if let Some(rest) = t.strip_prefix("[error] ") {
			if let Some((path, message)) = rest.split_once(": ")
				&& !path.contains(' ')
			{
				items.push(Item {
					label: vec![build::path(path, cwd)],
					detail: vec![span(message, "error")],
					tone: Some("error"),
					..Item::default()
				});
			}
		} else if t.starts_with("All matched files") {
			summary = Some(t.to_owned());
		} else if !t.is_empty() && !t.contains(' ') && t.contains(['.', '/']) {
			unformatted += 1;
			items.push(Item {
				label: vec![build::path(t, cwd)],
				tone: Some("warning"),
				..Item::default()
			});
		}
	}
	if items.is_empty() && summary.is_none() {
		return None;
	}
	let chip = if unformatted > 0 {
		build::badge(stencil_i18n::tr!("js.files_to_format", count = unformatted), "warning")
	} else if items.is_empty() {
		build::badge(stencil_i18n::tr!("js.formatted"), "success")
	} else {
		build::badge(stencil_i18n::tr!("counts.errors", count = items.len()), "error")
	};
	let mut out = vec![build::row(vec![chip])];
	if let Some(s) = summary {
		out.push(build::text(vec![span(s, "muted")]));
	}
	out.extend(capped_list(items));
	Some(build::col(out))
}

/// `items` as a list of at most [`MAX_ROWS`], with an overflow line.
fn capped_list(mut items: Vec<Item>) -> Vec<Node> {
	if items.is_empty() {
		return Vec::new();
	}
	let hidden = items.len().saturating_sub(MAX_ROWS);
	items.truncate(MAX_ROWS);
	let mut out = vec![build::list(items)];
	if hidden > 0 {
		out.push(build::overflow(hidden));
	}
	out
}

/// How a test ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
	/// Passed.
	Pass,
	/// Failed.
	Fail,
	/// Skipped or todo.
	Skip,
}

impl Outcome {
	/// Slot in `[passed, failed, skipped]`.
	const fn slot(self) -> usize {
		match self {
			Self::Pass => 0,
			Self::Fail => 1,
			Self::Skip => 2,
		}
	}
}

/// One test result.
struct Case {
	/// Name, suites joined with ` › `.
	name:    String,
	/// How it ended.
	outcome: Outcome,
	/// Duration as printed.
	took:    Option<String>,
}

/// A test file (or the unnamed file of runners that don't print one).
#[derive(Default)]
struct Suite {
	/// Path as printed; empty when the runner names none.
	path:   String,
	/// The runner marked the whole file failed.
	failed: bool,
	/// Its results.
	cases:  Vec<Case>,
}

/// A failed test's report.
struct Failure {
	/// Test name.
	title: String,
	/// Where it failed, `path:line:col`, when the runner says so apart from the
	/// trace.
	at:    Option<String>,
	/// Report lines (assertion, diff, source excerpt, trace).
	body:  Vec<String>,
}

impl Failure {
	/// A failure titled `title` with no body yet.
	fn new(title: impl Into<String>) -> Self {
		Self { title: title.into(), at: None, body: Vec::new() }
	}
}

/// A describe block or node subtest that encloses later results.
struct Group {
	/// Its indentation.
	indent: usize,
	/// Its name.
	name:   String,
	/// A result was reported inside it.
	nested: bool,
}

/// A test run as read so far.
#[derive(Default)]
struct Run {
	/// Files in order.
	suites:   Vec<Suite>,
	/// Failure reports in order.
	failures: Vec<Failure>,
	/// `[passed, failed, skipped]` from the runner's summary.
	counts:   Option<[u32; 3]>,
	/// Total duration as printed.
	took:     Option<String>,
}

impl Run {
	/// Starts file `path`.
	fn suite(&mut self, path: &str, failed: bool) {
		self
			.suites
			.push(Suite { path: path.to_owned(), failed, cases: Vec::new() });
	}

	/// Records a result in the current file.
	fn case(&mut self, name: String, outcome: Outcome, took: Option<String>) {
		let case = Case { name, outcome, took };
		match self.suites.last_mut() {
			Some(s) => s.cases.push(case),
			None => self
				.suites
				.push(Suite { cases: vec![case], ..Suite::default() }),
		}
	}

	/// Adds `n` to the summary count of `outcome`.
	fn add(&mut self, outcome: Outcome, n: u32) {
		self.counts.get_or_insert([0; 3])[outcome.slot()] += n;
	}

	/// Files away the failure being read, if any.
	fn flush(&mut self, failure: &mut Option<Failure>) {
		if let Some(f) = failure.take() {
			self.failures.push(f);
		}
	}
}

/// `name` inside the groups that enclose `indent` (deeper or equal ones end);
/// marks them nested.
fn qualified(groups: &mut Vec<Group>, indent: usize, name: &str) -> String {
	groups.retain(|g| g.indent < indent);
	let mut out = String::new();
	for g in groups.iter_mut() {
		g.nested = true;
		out.push_str(&g.name);
		out.push_str(" › ");
	}
	out.push_str(name);
	out
}

/// Whether `t` is a duration (`1ms`, `0.3 s`, `12µs`).
fn is_duration(t: &str) -> bool {
	let t = t.trim();
	let num = t.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.');
	!num.is_empty()
		&& num.parse::<f64>().is_ok()
		&& matches!(t[num.len()..].trim(), "ms" | "s" | "m" | "µs" | "ns")
}

/// A test name and its trailing duration: `(1 ms)`, `[0.12ms]`, or a bare
/// `2ms`.
fn split_took(s: &str) -> (&str, Option<String>) {
	for (open, close) in [(" (", ')'), (" [", ']')] {
		if let Some((name, took)) = s.strip_suffix(close).and_then(|r| r.rsplit_once(open))
			&& is_duration(took)
		{
			return (name, Some(took.to_owned()));
		}
	}
	match s.rsplit_once(' ') {
		Some((name, took)) if is_duration(took) => (name, Some(took.to_owned())),
		_ => (s, None),
	}
}

/// A result line's glyph and the rest: `✓`/`✔` pass, `✕`/`×`/`✖`/`✗` fail,
/// `○`/`↓`/`»`/`﹣` skip.
fn case_mark(t: &str) -> Option<(Outcome, &str)> {
	let mut chars = t.chars();
	let glyph = chars.next()?;
	let outcome = match glyph {
		'✓' | '✔' | '√' => Outcome::Pass,
		'✕' | '×' | '✖' | '✗' => Outcome::Fail,
		'○' | '↓' | '»' | '﹣' | '✎' => Outcome::Skip,
		_ => return None,
	};
	let rest = chars.as_str().strip_prefix(' ')?.trim_start();
	let rest = match glyph {
		'○' | '✎' => rest
			.strip_prefix("skipped ")
			.or_else(|| rest.strip_prefix("todo "))
			.unwrap_or(rest),
		_ => rest,
	};
	Some((outcome, rest))
}

/// `path:line:col` a failure report points at: a stack frame or vitest's `❯
/// path:l:c`, outside `node_modules`.
fn trace_location(body: &[String]) -> Option<String> {
	body.iter().find_map(|l| {
		let t = l.trim();
		let at = t.strip_prefix("at ").or_else(|| t.strip_prefix("❯ "))?;
		let inner = match at.rfind('(') {
			Some(i) => at[i + 1..].trim_end_matches(')'),
			None => at,
		};
		let inner = inner.strip_prefix("file://").unwrap_or(inner);
		(location(inner).is_some() && !inner.starts_with("node:") && !inner.contains("node_modules/"))
			.then(|| inner.to_owned())
	})
}

/// `lines` with blank edges dropped and their common indentation removed.
fn dedent(lines: &[String]) -> String {
	let start = lines.iter().position(|l| !l.trim().is_empty());
	let end = lines.iter().rposition(|l| !l.trim().is_empty());
	let (Some(start), Some(end)) = (start, end) else {
		return String::new();
	};
	let lines = &lines[start..=end];
	let cut = lines
		.iter()
		.filter(|l| !l.trim().is_empty())
		.map(|l| indent(l))
		.min()
		.unwrap_or(0);
	let out: Vec<&str> = lines
		.iter()
		.map(|l| l.get(cut..).unwrap_or("").trim_end())
		.collect();
	out.join("\n")
}

/// `[passed, failed, skipped]` counted from the results.
fn tally(suites: &[Suite]) -> [u32; 3] {
	let mut counts = [0; 3];
	for c in suites.iter().flat_map(|s| &s.cases) {
		counts[c.outcome.slot()] += 1;
	}
	counts
}

/// A result as a list row.
fn case_item(c: &Case) -> Item {
	let (glyph, tone) = match c.outcome {
		Outcome::Pass => ("✓", "success"),
		Outcome::Fail => ("✗", "error"),
		Outcome::Skip => ("○", "muted"),
	};
	let name = if c.outcome == Outcome::Fail {
		"strong"
	} else {
		""
	};
	Item {
		label: vec![span(format!("{glyph} "), tone), span(c.name.clone(), name)],
		value: c.took.iter().map(|t| span(t.clone(), "muted")).collect(),
		tone: Some(tone),
		..Item::default()
	}
}

/// A failure report as an error card: title, location link, report as code.
fn failure_card(f: &Failure, cwd: Option<&Path>) -> Node {
	let mut head = vec![span(f.title.clone(), "strong")];
	if let Some(at) = f.at.clone().or_else(|| trace_location(&f.body))
		&& let Some((path, l, c, _)) = location(&at)
	{
		head.push(span("  ", ""));
		head.push(build::path(path, cwd));
		let place = c.map_or_else(|| format!(":{l}"), |c| format!(":{l}:{c}"));
		head.push(span(place, "muted"));
	}
	let text = dedent(&f.body);
	let body = if text.is_empty() {
		Vec::new()
	} else {
		vec![build::code(text, None, None)]
	};
	build::card(head, body).tone("error")
}

/// `js.test` view: summary meter, failure cards, then one section per file.
fn test_view(run: Run, ctx: &Ctx) -> Option<Node> {
	if run.suites.is_empty() && run.failures.is_empty() && run.counts.is_none() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let [passed, failed, skipped] = run.counts.unwrap_or_else(|| tally(&run.suites));
	let mut out = vec![build::test_summary(passed, failed, skipped, run.took.as_deref())];
	out.extend(
		run.failures
			.iter()
			.take(MAX_ROWS)
			.map(|f| failure_card(f, cwd)),
	);
	let single = run.suites.len() == 1;
	let mut budget = MAX_ROWS;
	let mut hidden = 0;
	for s in &run.suites {
		let shown = s.cases.len().min(budget);
		budget -= shown;
		hidden += s.cases.len() - shown;
		let items: Vec<Item> = s.cases[..shown].iter().map(case_item).collect();
		if s.path.is_empty() {
			if !items.is_empty() {
				out.push(build::list(items));
			}
			continue;
		}
		let [p, f, k] = tally(std::slice::from_ref(s));
		let failed = s.failed || f > 0;
		let (word, tone) = if failed {
			(stencil_i18n::tr!("js.fail"), "error")
		} else {
			(stencil_i18n::tr!("js.pass"), "success")
		};
		let mut head = vec![span(word, &format!("strong {tone}")), build::path(s.path.clone(), cwd)];
		if !s.cases.is_empty() {
			let mut counts = vec![stencil_i18n::tr!("js.passed", count = p)];
			if f > 0 {
				counts.push(stencil_i18n::tr!("js.failed", f = f));
			}
			if k > 0 {
				counts.push(stencil_i18n::tr!("js.skipped", k = k));
			}
			head.push(span(format!("  {}", counts.join(" · ")), "muted"));
		}
		let body = if items.is_empty() {
			Vec::new()
		} else {
			vec![build::list(items)]
		};
		out.push(
			build::section(head, body)
				.tone(tone)
				.collapsed(!failed && !single),
		);
	}
	if hidden > 0 {
		out.push(build::overflow(hidden));
	}
	Some(build::col(out))
}

/// `bun test`: `path:` file headers, `✓`/`(pass)` results, error reports
/// printed before their `✗`/`(fail)` line, ` N pass` counts, `Ran N tests …
/// [took]`.
fn bun_test(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let mut run = Run::default();
	let mut pending: Vec<String> = Vec::new();
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim();
		if t.starts_with("bun test ") {
			continue;
		}
		if t.starts_with("Ran ") && t.contains(" across ") {
			run.took = t
				.rsplit_once('[')
				.map(|(_, r)| r.trim_end_matches(']').to_owned());
			continue;
		}
		if let Some((n, word)) = t.split_once(' ')
			&& let Ok(n) = n.parse::<u32>()
		{
			match word {
				"pass" => run.add(Outcome::Pass, n),
				"fail" => run.add(Outcome::Fail, n),
				"skip" | "todo" => run.add(Outcome::Skip, n),
				_ if word.starts_with("expect() call") => {},
				_ => {
					pending.push(line.to_owned());
					continue;
				},
			}
			continue;
		}
		if !line.starts_with(char::is_whitespace) && t.ends_with(':') && !t.contains(' ') {
			run.suite(t.trim_end_matches(':'), false);
			pending.clear();
			continue;
		}
		let mark = [
			("(pass) ", Outcome::Pass),
			("(fail) ", Outcome::Fail),
			("(skip) ", Outcome::Skip),
			("(todo) ", Outcome::Skip),
		]
		.into_iter()
		.find_map(|(p, o)| t.strip_prefix(p).map(|r| (o, r)))
		.or_else(|| case_mark(t));
		if let Some((outcome, rest)) = mark {
			let (name, took) = split_took(rest);
			if outcome == Outcome::Fail {
				let mut f = Failure::new(name);
				f.body = std::mem::take(&mut pending);
				run.failures.push(f);
			}
			pending.clear();
			run.case(name.to_owned(), outcome, took);
			continue;
		}
		pending.push(line.to_owned());
	}
	test_view(run, ctx)
}

/// `Tests: 1 failed, 2 passed, 3 total` (jest) or `Tests  1 failed | 2 passed
/// (3)` (vitest) counts.
fn summary_counts(s: &str) -> [u32; 3] {
	let mut counts = [0; 3];
	for part in s.split([',', '|']) {
		let Some((n, word)) = part.trim().split_once(' ') else {
			continue;
		};
		let Ok(n) = n.parse::<u32>() else { continue };
		let slot = if word.starts_with("passed") {
			0
		} else if word.starts_with("failed") {
			1
		} else if word.starts_with("skipped")
			|| word.starts_with("pending")
			|| word.starts_with("todo")
		{
			2
		} else {
			continue;
		};
		counts[slot] += n;
	}
	counts
}

/// jest and vitest: `PASS`/`FAIL path` files (vitest `✓ file (N tests)`),
/// nested results, `● Suite › test` / `FAIL file > suite > test` failure
/// reports, summary counts.
fn jest(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let mut run = Run::default();
	let mut failure: Option<Failure> = None;
	let mut console = false;
	let mut groups: Vec<Group> = Vec::new();
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim_start();
		let ind = indent(line);
		if let Some(rest) = t.strip_prefix("Tests:").or_else(|| {
			t.strip_prefix("Tests ")
				.filter(|r| r.contains(" passed") || r.contains(" failed"))
		}) {
			run.flush(&mut failure);
			run.counts = Some(summary_counts(rest));
			continue;
		}
		if let Some(rest) = t.strip_prefix("Time:") {
			run.took = rest.split(',').next().map(|s| s.trim().to_owned());
			continue;
		}
		if let Some(rest) = t.strip_prefix("Duration ") {
			run.took = rest.split(" (").next().map(|s| s.trim().to_owned());
			continue;
		}
		if ["Test Suites:", "Test Files ", "Snapshots:", "Ran all test suites", "Start at ", "RUN "]
			.iter()
			.any(|p| t.starts_with(*p))
		{
			run.flush(&mut failure);
			continue;
		}
		let status = t
			.strip_prefix("FAIL ")
			.map(|r| (true, r))
			.or_else(|| t.strip_prefix("PASS ").map(|r| (false, r)));
		if let Some((failed, rest)) = status {
			run.flush(&mut failure);
			console = false;
			let rest = rest.trim();
			if let Some((_, title)) = rest.split_once(" > ") {
				failure = Some(Failure::new(title));
			} else {
				run.suite(rest.split(" (").next().unwrap_or(rest), failed);
				groups.clear();
			}
			continue;
		}
		if let Some(title) = t.strip_prefix("● ") {
			run.flush(&mut failure);
			console = title.starts_with("Console");
			if !console {
				failure = Some(Failure::new(title.trim()));
			}
			continue;
		}
		if t.starts_with('⎯') {
			run.flush(&mut failure);
			console = false;
			continue;
		}
		if let Some(f) = failure.as_mut() {
			f.body.push(line.to_owned());
			continue;
		}
		if console || t.is_empty() {
			continue;
		}
		let suite_mark = t.strip_prefix("❯ ").map(|r| (Outcome::Fail, r));
		if let Some((outcome, rest)) = suite_mark.or_else(|| case_mark(t)) {
			if let Some(file) = vitest_file(rest) {
				run.suite(file, outcome == Outcome::Fail);
				groups.clear();
				continue;
			}
			if let Some(name) = group_count(rest) {
				groups.retain(|g| g.indent < ind);
				groups.push(Group { indent: ind, name: name.to_owned(), nested: false });
				continue;
			}
			let (name, took) = split_took(rest);
			let name = qualified(&mut groups, ind, name);
			run.case(name, outcome, took);
			continue;
		}
		if ind > 0 && !run.suites.is_empty() {
			groups.retain(|g| g.indent < ind);
			groups.push(Group { indent: ind, name: t.to_owned(), nested: false });
		}
	}
	run.flush(&mut failure);
	test_view(run, ctx)
}

/// vitest's file line `name (3 tests | 1 failed) 4ms`: the file name.
fn vitest_file(rest: &str) -> Option<&str> {
	let (name, info) = rest.split_once(" (")?;
	let (_, after) = digits(info)?;
	after.trim_start().starts_with("test").then_some(name)
}

/// A describe line with a result count, `math (3)`: its name.
fn group_count(rest: &str) -> Option<&str> {
	let (name, n) = rest.strip_suffix(')')?.rsplit_once(" (")?;
	(!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(name)
}

/// `node --test`: spec reporter (`▶ group`, `✔`/`✖`/`﹣ … # SKIP`, `ℹ pass 2`,
/// `✖ failing tests:` reports) and TAP (`# Subtest:`, `ok`/`not ok`, YAML
/// blocks, `# pass 2`).
fn node_test(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let mut run = Run::default();
	let mut groups: Vec<Group> = Vec::new();
	let mut failing = false;
	let mut yaml = false;
	let mut failure: Option<Failure> = None;
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim_start();
		let ind = indent(line);
		if yaml {
			if t == "..." {
				yaml = false;
				run.flush(&mut failure);
			} else if let Some(f) = failure.as_mut() {
				f.body.push(line.to_owned());
			}
			continue;
		}
		if let Some(rest) = t.strip_prefix("ℹ ").or_else(|| t.strip_prefix("# ")) {
			if let Some(name) = rest.strip_prefix("Subtest: ") {
				groups.retain(|g| g.indent < ind);
				groups.push(Group { indent: ind, name: name.to_owned(), nested: false });
			} else if let Some((key, value)) = rest.split_once(' ') {
				let n = value.trim().parse::<u32>().unwrap_or(0);
				match key {
					"pass" => run.add(Outcome::Pass, n),
					"fail" | "cancelled" => run.add(Outcome::Fail, n),
					"skipped" | "todo" => run.add(Outcome::Skip, n),
					"duration_ms" => {
						run.took = value
							.trim()
							.parse::<f64>()
							.ok()
							.map(|ms| format!("{ms:.0}ms"));
					},
					_ => {},
				}
			}
			continue;
		}
		if t.starts_with("✖ failing tests") {
			run.flush(&mut failure);
			failing = true;
			continue;
		}
		if failing {
			if let Some(at) = t.strip_prefix("test at ") {
				run.flush(&mut failure);
				failure = Some(Failure { at: Some(at.to_owned()), ..Failure::new("") });
			} else if let Some(f) = failure.as_mut() {
				match case_mark(t) {
					Some((Outcome::Fail, rest)) if f.title.is_empty() => {
						split_took(rest).0.clone_into(&mut f.title);
					},
					_ => f.body.push(line.to_owned()),
				}
			}
			continue;
		}
		if let Some(name) = t.strip_prefix("▶ ") {
			groups.retain(|g| g.indent < ind);
			groups.push(Group { indent: ind, name: name.to_owned(), nested: false });
			continue;
		}
		let tap = tap_result(t);
		let result = tap.or_else(|| case_mark(t).map(|(o, r)| (o, r, false)));
		let Some((outcome, rest, tap)) = result else {
			if t == "---" && failure.is_some() {
				yaml = true;
			}
			continue;
		};
		run.flush(&mut failure);
		let (rest, directive) = match rest.split_once(" # ") {
			Some((r, d)) => (r, Some(d)),
			None => (rest, None),
		};
		let skipped = directive.is_some_and(|d| d.starts_with("SKIP") || d.starts_with("TODO"));
		let (name, took) = split_took(rest);
		if let Some(pos) = groups
			.iter()
			.position(|g| g.indent == ind && g.name == name)
		{
			let nested = groups[pos].nested;
			groups.truncate(pos);
			if nested {
				continue;
			}
		}
		let outcome = if skipped { Outcome::Skip } else { outcome };
		let full = qualified(&mut groups, ind, name);
		if tap && outcome == Outcome::Fail {
			failure = Some(Failure::new(full.clone()));
		}
		run.case(full, outcome, took);
	}
	run.flush(&mut failure);
	test_view(run, ctx)
}

/// A TAP result `ok 1 - name` / `not ok 2 - name`: outcome, the rest, and
/// `true` (TAP).
fn tap_result(t: &str) -> Option<(Outcome, &str, bool)> {
	let (outcome, rest) = match t.strip_prefix("not ok ") {
		Some(rest) => (Outcome::Fail, rest),
		None => (Outcome::Pass, t.strip_prefix("ok ")?),
	};
	let (_, rest) = digits(rest)?;
	Some((outcome, rest.strip_prefix(" - ").unwrap_or(rest).trim_start(), true))
}

/// mocha's spec reporter: nested describe lines, `✔ name`, `N) name` failures,
/// `- name` pending, `N passing (took)` counts, then numbered failure reports.
fn mocha(lines: &[OutputLine], _status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let mut run = Run::default();
	let mut groups: Vec<Group> = Vec::new();
	let mut reports = false;
	let mut titling = false;
	let mut failure: Option<Failure> = None;
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim_start();
		let ind = indent(line);
		if let Some((n, word)) = t.split_once(' ')
			&& let Ok(n) = n.parse::<u32>()
			&& let Some(outcome) =
				[("passing", Outcome::Pass), ("failing", Outcome::Fail), ("pending", Outcome::Skip)]
					.into_iter()
					.find_map(|(w, o)| word.starts_with(w).then_some(o))
		{
			run.add(outcome, n);
			if outcome == Outcome::Pass {
				run.took = word
					.split_once('(')
					.map(|(_, r)| r.trim_end_matches(')').to_owned());
			}
			reports = true;
			continue;
		}
		let numbered = digits(t).and_then(|(_, r)| r.strip_prefix(") "));
		if reports {
			if let Some(title) = numbered {
				run.flush(&mut failure);
				failure = Some(Failure::new(title));
				titling = true;
			} else if let Some(f) = failure.as_mut() {
				if titling && !t.is_empty() {
					f.title.push_str(" › ");
					f.title.push_str(t.trim_end_matches(':'));
				} else {
					titling = false;
					f.body.push(line.to_owned());
				}
			}
			continue;
		}
		if t.is_empty() {
			continue;
		}
		let result = numbered
			.map(|r| (Outcome::Fail, r))
			.or_else(|| case_mark(t))
			.or_else(|| t.strip_prefix("- ").map(|r| (Outcome::Skip, r)));
		if let Some((outcome, rest)) = result {
			let (name, took) = split_took(rest);
			let name = qualified(&mut groups, ind, name);
			run.case(name, outcome, took);
		} else {
			groups.retain(|g| g.indent < ind);
			groups.push(Group { indent: ind, name: t.to_owned(), nested: false });
		}
	}
	run.flush(&mut failure);
	test_view(run, ctx)
}

/// A package added or removed by an install.
struct Pkg {
	/// Package name.
	name:    String,
	/// Version, when printed.
	version: String,
	/// Trailing note (`v4.4.3 available`, `deprecated`).
	note:    String,
	/// pnpm's dependency group (`devDependencies`).
	group:   Option<String>,
}

/// What an install printed.
#[derive(Default)]
struct Install {
	/// Packages added.
	added:    Vec<Pkg>,
	/// Packages removed.
	removed:  Vec<Pkg>,
	/// Warnings (deprecations, config).
	warnings: Vec<String>,
	/// Errors.
	errors:   Vec<String>,
	/// Summary figures (`Added 47`, `Audited 312`).
	facts:    Vec<(String, String)>,
	/// Vulnerability counts by severity; `(0, "")` for a clean audit.
	vulns:    Vec<(u32, String)>,
	/// Duration as printed.
	took:     Option<String>,
}

/// `name@1.2.3 note` / `name 1.2.3 note` / `name`.
fn pkg(spec: &str, group: Option<String>) -> Pkg {
	let (id, rest) = spec.split_once(' ').unwrap_or((spec, ""));
	let (name, version, rest) = match id.rfind('@') {
		Some(i) if i > 0 => (&id[..i], &id[i + 1..], rest),
		_ => match rest.split_once(' ').unwrap_or((rest, "")) {
			(v, more) if v.starts_with(|c: char| c.is_ascii_digit()) => (id, v, more),
			_ => (id, "", rest),
		},
	};
	let note = rest.trim().trim_start_matches('(').trim_end_matches(')');
	Pkg { name: name.to_owned(), version: version.to_owned(), note: note.to_owned(), group }
}

/// The text after a leading word from `words` followed by whitespace.
fn after_word<'a>(t: &'a str, words: &[&str]) -> Option<&'a str> {
	words.iter().find_map(|w| {
		t.strip_prefix(*w)
			.filter(|r| r.starts_with(char::is_whitespace))
			.map(str::trim_start)
	})
}

/// npm's `added 47 packages, removed 3 packages, … and audited 312 packages in
/// 3s`.
fn npm_summary(t: &str, r: &mut Install) -> bool {
	let Some((body, took)) = t.rsplit_once(" in ") else {
		return false;
	};
	let mut facts = Vec::new();
	for part in body.split(", ") {
		let part = part.strip_prefix("and ").unwrap_or(part);
		if part == "up to date" {
			facts.push((stencil_i18n::tr!("js.status").into_owned(), part.to_owned()));
			continue;
		}
		let mut words = part.split(' ');
		let (Some(verb), Some(n), Some(noun)) = (words.next(), words.next(), words.next()) else {
			return false;
		};
		let label = match verb {
			"added" => stencil_i18n::tr!("js.added"),
			"removed" => stencil_i18n::tr!("js.removed"),
			"changed" => stencil_i18n::tr!("js.changed"),
			"audited" => stencil_i18n::tr!("js.audited"),
			_ => return false,
		};
		if n.parse::<u32>().is_err() || !noun.starts_with("package") {
			return false;
		}
		facts.push((label.into_owned(), n.to_owned()));
	}
	r.facts.extend(facts);
	r.took = Some(took.to_owned());
	true
}

/// bun's `9 packages installed [295.00ms]`, `1 package removed [2ms]`, `Checked
/// … [5ms]`.
fn bun_summary(t: &str, r: &mut Install) -> bool {
	let Some((body, took)) = t.strip_suffix(']').and_then(|s| s.rsplit_once(" [")) else {
		return false;
	};
	if !is_duration(took) {
		return false;
	}
	r.took = Some(took.to_owned());
	match body.split_once(' ') {
		Some((n, what)) if n.parse::<u32>().is_ok() => {
			let verb = what.rsplit(' ').next().unwrap_or(what);
			let mut label = verb.to_owned();
			if let Some(first) = label.get_mut(..1) {
				first.make_ascii_uppercase();
			}
			r.facts.push((label, n.to_owned()));
		},
		_ => r
			.facts
			.push((stencil_i18n::tr!("js.status").into_owned(), body.to_owned())),
	}
	true
}

/// npm's `3 vulnerabilities (1 low, 2 high)`, `1 high severity vulnerability`,
/// `found 0 vulnerabilities`.
fn vulnerabilities(t: &str, r: &mut Install) -> bool {
	if !t.contains("vulnerabilit")
		|| !(t.starts_with(|c: char| c.is_ascii_digit()) || t.starts_with("found "))
	{
		return false;
	}
	if let Some((_, inner)) = t.split_once('(') {
		for part in inner.trim_end_matches(')').split(", ") {
			if let Some((n, sev)) = part.split_once(' ')
				&& let Ok(n) = n.parse()
			{
				r.vulns.push((n, sev.to_owned()));
			}
		}
		return true;
	}
	let words: Vec<&str> = t.split_whitespace().collect();
	match words.as_slice() {
		["found", "0", ..] => r.vulns.push((0, String::new())),
		[n, sev, "severity", ..] if n.parse::<u32>().is_ok() => {
			r.vulns.push((n.parse().unwrap_or(0), (*sev).to_owned()));
		},
		_ => return false,
	}
	true
}

/// Reads bun, npm, pnpm and yarn install output.
fn read_install(lines: &[OutputLine]) -> Install {
	let mut r = Install::default();
	let mut group: Option<String> = None;
	let mut yarn_direct = false;
	for l in lines {
		let t = l.text.trim();
		if t.is_empty() {
			continue;
		}
		if let Some(w) =
			after_word(t, &["npm warn", "npm WARN", "warn:", "warning", "warning:", "WARN"])
		{
			r.warnings.push(w.to_owned());
			continue;
		}
		if let Some(e) = after_word(t, &["npm error", "npm ERR!", "error:", "error", "ERR!", "ERROR"])
		{
			r.errors.push(e.to_owned());
			continue;
		}
		if t.starts_with("ERR_PNPM_") {
			r.errors.push(t.to_owned());
			continue;
		}
		if let Some(rest) = t.strip_prefix("+ ") {
			r.added.push(pkg(rest, group.clone()));
			continue;
		}
		if let Some(rest) = t.strip_prefix("installed ") {
			r.added
				.push(pkg(rest.split(" with binaries").next().unwrap_or(rest), None));
			continue;
		}
		if let Some(rest) = t.strip_prefix("- ") {
			r.removed.push(pkg(rest, group.clone()));
			continue;
		}
		if yarn_direct && let Some(rest) = t.strip_prefix("├─ ").or_else(|| t.strip_prefix("└─ "))
		{
			r.added.push(pkg(rest, None));
			continue;
		}
		if t.starts_with("info ") {
			yarn_direct = t == "info Direct dependencies";
			continue;
		}
		if matches!(
			t,
			"dependencies:" | "devDependencies:" | "optionalDependencies:" | "peerDependencies:"
		) {
			group = Some(t.trim_end_matches(':').to_owned());
			continue;
		}
		if let Some(rest) = t.strip_prefix("Packages: ") {
			r.facts
				.push((stencil_i18n::tr!("js.packages").into_owned(), rest.to_owned()));
			continue;
		}
		if t.starts_with("Already up to date") || (t.starts_with("up to date") && !t.contains(" in "))
		{
			r.facts.push((
				stencil_i18n::tr!("js.status").into_owned(),
				stencil_i18n::tr!("js.up_to_date").into_owned(),
			));
			continue;
		}
		if let Some(rest) = t
			.trim_start_matches(|c: char| !c.is_ascii_alphabetic())
			.strip_prefix("Done in ")
		{
			r.took = rest
				.split_whitespace()
				.next()
				.map(|s| s.trim_end_matches('.').to_owned());
			continue;
		}
		if !vulnerabilities(t, &mut r) && !npm_summary(t, &mut r) {
			bun_summary(t, &mut r);
		}
	}
	r
}

/// A package as a list row: name, version in `ins`/`del`, group and note.
fn pkg_item(p: &Pkg, added: bool) -> Item {
	let mut detail = Vec::new();
	if let Some(g) = &p.group {
		detail.push(span(g.clone(), "muted"));
	}
	if !p.note.is_empty() {
		if !detail.is_empty() {
			detail.push(span(" · ", "muted"));
		}
		let tone = if p.note.contains("deprecated") {
			"warning"
		} else {
			"muted"
		};
		detail.push(span(p.note.clone(), tone));
	}
	let value = if p.version.is_empty() {
		Vec::new()
	} else {
		vec![span(p.version.clone(), if added { "ins" } else { "del" })]
	};
	Item {
		label: vec![
			span(if added { "+ " } else { "− " }, if added { "success" } else { "error" }),
			span(p.name.clone(), "strong"),
		],
		detail,
		value,
		tone: Some(if added { "success" } else { "error" }),
		..Item::default()
	}
}

/// Tone of a vulnerability severity.
fn vuln_tone(sev: &str) -> &'static str {
	match sev {
		"critical" | "high" => "error",
		"moderate" => "warning",
		_ => "info",
	}
}

/// `js.install`: summary figures, vulnerability badges, errors, added/removed
/// packages, warnings.
fn install(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let r = read_install(lines);
	if r.added.is_empty()
		&& r.removed.is_empty()
		&& r.warnings.is_empty()
		&& r.errors.is_empty()
		&& r.facts.is_empty()
		&& r.vulns.is_empty()
	{
		return None;
	}
	let mut out = Vec::new();
	let mut facts: Vec<(Vec<Span>, Vec<Span>)> = r
		.facts
		.iter()
		.map(|(k, v)| (vec![span(k.clone(), "muted")], vec![span(v.clone(), "num")]))
		.collect();
	if let Some(took) = &r.took {
		facts.push((vec![span(stencil_i18n::tr!("js.took"), "muted")], vec![span(
			took.clone(),
			"num",
		)]));
	}
	if !facts.is_empty() {
		out.push(build::kv(facts));
	}
	if !r.vulns.is_empty() {
		let chips = r
			.vulns
			.iter()
			.map(|(n, sev)| match (*n, sev.as_str()) {
				(0, "") => build::badge(stencil_i18n::tr!("js.no_vulnerabilities"), "success"),
				(n, sev) => build::badge(format!("{n} {sev}"), vuln_tone(sev)),
			})
			.collect();
		out.push(build::row(chips));
	}
	let notes = |items: &[String], tone: &'static str| -> Vec<Item> {
		items
			.iter()
			.map(|w| Item { label: vec![span(w.clone(), "")], tone: Some(tone), ..Item::default() })
			.collect()
	};
	if !r.errors.is_empty() {
		let head =
			vec![span(stencil_i18n::tr!("counts.errors", count = r.errors.len()), "strong error")];
		out.push(build::section(head, capped_list(notes(&r.errors, "error"))).tone("error"));
	}
	for (pkgs, added, word) in [
		(&r.added, true, stencil_i18n::tr!("js.added")),
		(&r.removed, false, stencil_i18n::tr!("js.removed")),
	] {
		if !pkgs.is_empty() {
			let head = vec![span(word, "strong"), span(format!("  {}", pkgs.len()), "muted")];
			out.push(build::section(
				head,
				capped_list(pkgs.iter().map(|p| pkg_item(p, added)).collect()),
			));
		}
	}
	if !r.warnings.is_empty() {
		let head = vec![span(
			stencil_i18n::tr!("counts.warnings", count = r.warnings.len()),
			"strong warning",
		)];
		let many = r.warnings.len() > 5;
		out.push(
			build::section(head, capped_list(notes(&r.warnings, "warning")))
				.tone("warning")
				.collapsed(many),
		);
	}
	Some(build::col(out))
}

/// `major.minor.patch` of a version (`^1.2.3`, `v4`, `2.0.0-beta.1`).
fn semver(v: &str) -> Option<[u64; 3]> {
	let v = v.trim_start_matches(['^', '~', 'v', '=']);
	let mut parts = v.split(['.', '-', '+']).map(|p| p.parse::<u64>().ok());
	Some([parts.next()??, parts.next().flatten().unwrap_or(0), parts.next().flatten().unwrap_or(0)])
}

/// Span style of an update from `from` to `to`: major `error`, minor `warning`,
/// patch `muted`.
fn bump(from: &str, to: &str) -> &'static str {
	match (semver(from), semver(to)) {
		(Some(a), Some(b)) if a == b => "",
		(Some(a), Some(b)) if a[0] != b[0] => "error",
		(Some(a), Some(b)) if a[1] != b[1] => "warning",
		(Some(_), Some(_)) => "muted",
		_ if to.is_empty() || to == from => "",
		_ => "warning",
	}
}

/// A table drawn with `|`/`│` borders (bun, pnpm): header and rows.
fn bordered(text: &[&str]) -> Option<(Vec<String>, Vec<Vec<String>>)> {
	let mut rows = text
		.iter()
		.map(|l| l.trim())
		.filter(|l| l.starts_with(['│', '|']) && !l.chars().all(|c| "│|-─━┼+├┤ ".contains(c)))
		.map(|l| {
			l.trim_matches(['│', '|'])
				.split(['│', '|'])
				.map(|c| c.trim().to_owned())
				.collect::<Vec<_>>()
		});
	let head = rows.next()?;
	Some((head, rows.collect()))
}

/// A whitespace-aligned table whose header starts with `Package` (npm, yarn).
fn spaced(text: &[&str]) -> Option<(Vec<String>, Vec<Vec<String>>)> {
	let start = text
		.iter()
		.position(|l| l.split_whitespace().next() == Some("Package"))?;
	let block: Vec<&str> = text[start..]
		.iter()
		.copied()
		.take_while(|l| !l.trim().is_empty())
		.collect();
	let c = parse::columns(&block)?;
	Some((c.head, c.rows))
}

/// `outdated`: Package / Current / Wanted / Latest with update tones, and bump
/// counts.
fn outdated(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let text: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
	let (head, rows) = bordered(&text).or_else(|| spaced(&text))?;
	let find = |names: &[&str]| {
		head
			.iter()
			.position(|h| names.iter().any(|n| h.eq_ignore_ascii_case(n)))
	};
	let name = find(&["Package"]).unwrap_or(0);
	let current = find(&["Current"])?;
	let latest = find(&["Latest"])?;
	let wanted = find(&["Wanted", "Update"]);
	let main = [Some(name), Some(current), wanted, Some(latest)];
	let extra: Vec<usize> = (0..head.len())
		.filter(|i| !main.contains(&Some(*i)))
		.take(EXTRA.len())
		.collect();
	let mut cols =
		vec![Col { grow: 1.0, priority: 3, ..Col::new("pkg", head[name].clone()) }, Col {
			priority: 2,
			..Col::new("current", head[current].clone())
		}];
	if let Some(w) = wanted {
		cols.push(Col { priority: 1, ..Col::new("wanted", head[w].clone()) });
	}
	cols.push(Col { priority: 3, ..Col::new("latest", head[latest].clone()) });
	cols.extend(
		extra
			.iter()
			.zip(EXTRA)
			.map(|(&i, id)| Col::new(id, head[i].clone())),
	);
	let mut bumps = [0usize; 3];
	let body: Vec<Vec<Vec<Span>>> = rows
		.iter()
		.take(MAX_ROWS)
		.map(|row| {
			let cur = cell(row, current);
			let lat = cell(row, latest);
			let tone = bump(&cur, &lat);
			match tone {
				"error" => bumps[0] += 1,
				"warning" => bumps[1] += 1,
				"muted" => bumps[2] += 1,
				_ => {},
			}
			let mut cells =
				vec![vec![span(cell(row, name), "strong")], vec![span(cur.clone(), "muted")]];
			if let Some(w) = wanted {
				let want = cell(row, w);
				cells.push(vec![span(want.clone(), bump(&cur, &want))]);
			}
			cells.push(vec![span(lat, tone)]);
			cells.extend(extra.iter().map(|&i| vec![span(cell(row, i), "muted")]));
			cells
		})
		.collect();
	let chips: Vec<Node> = [
		(bumps[0], "js.major", "error"),
		(bumps[1], "js.minor", "warning"),
		(bumps[2], "js.patch", "muted"),
	]
	.into_iter()
	.filter(|(n, ..)| *n > 0)
	.map(|(n, key, tone)| build::badge(stencil_i18n::tr!(key, count = n), tone))
	.collect();
	let mut out = Vec::new();
	if !chips.is_empty() {
		out.push(build::row(chips));
	}
	out.push(build::table(cols, body));
	if rows.len() > MAX_ROWS {
		out.push(build::overflow(rows.len() - MAX_ROWS));
	}
	Some(build::col(out))
}

/// Cell `i` of `row`, empty when the row is short.
fn cell(row: &[String], i: usize) -> String {
	row.get(i).cloned().unwrap_or_default()
}

/// A dependency label `name@1.2.3 deduped` / `name 1.2.3`: name, muted version,
/// flag tones.
fn dep_label(label: &str) -> Vec<Span> {
	let (id, rest) = label.split_once(' ').unwrap_or((label, ""));
	let (name, version, rest) = match id.rfind('@') {
		Some(i) if i > 0 => (&id[..i], format!("@{}", &id[i + 1..]), rest),
		_ => match rest.split_once(' ').unwrap_or((rest, "")) {
			(v, more) if v.starts_with(|c: char| c.is_ascii_digit()) => (id, format!(" {v}"), more),
			_ => (id, String::new(), rest),
		},
	};
	let mut spans = vec![span(name, "")];
	if !version.is_empty() {
		spans.push(span(version, "muted"));
	}
	let rest = rest.trim();
	if !rest.is_empty() {
		let bad = ["invalid", "UNMET", "extraneous", "missing"]
			.iter()
			.any(|w| rest.contains(w));
		spans.push(span(format!(" {rest}"), if bad { "error" } else { "muted" }));
	}
	spans
}

/// Package-manager chatter around a dependency tree: legends, version banners,
/// config warnings, yarn's step lines, Node deprecation notices.
fn tree_chatter(t: &str) -> bool {
	["Legend:", "npm ", "yarn ", "warning ", "(node:", "(Use `node", "Done in", "info "]
		.iter()
		.any(|p| t.starts_with(p))
		|| t.starts_with(['[', '✨'])
}

/// A count the manager prints under its tree (`17 packages`, `7 packages in
/// 3 projects`, `Found 2 versions of ms`).
fn tree_count(t: &str) -> bool {
	t.starts_with("Found ") || digits(t).is_some_and(|(_, rest)| rest.starts_with(" package"))
}

/// `name@version` / `name version` of a package label, when the version is
/// an exact one (not yarn's `^2.0.1` ranges).
fn package_id(label: &str) -> Option<&str> {
	let mut words = label.split(' ');
	let first = words.next()?;
	let (id, version) = match first.rfind('@') {
		Some(i) if i > 0 => (first, &first[i + 1..]),
		_ => {
			let version = words.next()?;
			(&label[..first.len() + 1 + version.len()], version)
		},
	};
	version
		.starts_with(|c: char| c.is_ascii_digit())
		.then_some(id)
}

/// A package tree as `npm ls`, `pnpm ls`/`why`, `bun pm ls`/`why` and
/// `yarn list` draw it: each root (the project, or the package asked about)
/// open, group headers under it (`dependencies:`) open, every package below
/// closed, with the manager's counts (or, for `listed`, a count of the
/// distinct packages) above.
fn package_tree(lines: &[OutputLine], listed: bool) -> Option<Node> {
	let mut counts = Vec::new();
	let mut ids = HashSet::new();
	let mut installed = false;
	let mut forest = Forest::default();
	let mut rows = 0;
	// pnpm 9 and earlier print a group's packages flush left with their
	// dependencies drawn under them; nest those one column in.
	let (mut grouped, mut shift) = (false, 0);
	for l in lines {
		let t = l.text.trim_end();
		if t.trim().is_empty() {
			(grouped, shift) = (false, 0);
			continue;
		}
		if tree_chatter(t) {
			continue;
		}
		if tree_count(t) {
			counts.push(t.to_owned());
			continue;
		}
		let Some(mut branch) = parse::branch(t) else {
			continue;
		};
		match branch {
			Branch::Group { .. } => (grouped, shift) = (true, 0),
			Branch::Root(label) if grouped => {
				branch = Branch::Node { column: 0, label };
				shift = 1;
			},
			Branch::Node { column, label } => branch = Branch::Node { column: column + shift, label },
			Branch::Root(label) => installed |= label.ends_with(" installed)"),
		}
		let label = branch.label();
		if matches!(branch, Branch::Node { .. })
			&& let Some(id) = package_id(label)
		{
			ids.insert(id);
		}
		rows += 1;
		if rows > MAX_ROWS {
			continue;
		}
		let (spans, group) = match branch {
			Branch::Group { label, .. } => (vec![span(label.trim_end_matches(':'), "muted")], true),
			Branch::Root(label) => {
				let mut spans = dep_label(label);
				spans[0]["s"] = "strong".into();
				(spans, false)
			},
			Branch::Node { label, .. } => (dep_label(label), false),
		};
		forest.push(&branch, |depth| TreeNode {
			label: spans,
			open: depth == 0 || (group && depth == 1),
			..TreeNode::default()
		});
	}
	if forest.is_empty() {
		return None;
	}
	if listed && counts.is_empty() && !installed && !ids.is_empty() {
		counts.push(stencil_i18n::tr!("counts.packages", count = ids.len()));
	}
	let mut out = Vec::new();
	if !counts.is_empty() {
		out.push(build::text(vec![span(counts.join(" · "), "muted")]));
	}
	out.push(build::tree(forest.finish()));
	if rows > MAX_ROWS {
		out.push(build::overflow(rows - MAX_ROWS));
	}
	Some(build::col(out))
}

/// `npm ls` / `pnpm ls` / `bun pm ls` / `yarn list`: the dependency tree under
/// each project.
fn dependencies(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	package_tree(lines, true)
}

/// `pnpm why` / `bun why`: each version of the package asked about over the
/// packages that depend on it.
fn why(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	package_tree(lines, false)
}

/// `npm explain` / `npm why`: each copy of the package (with its location)
/// over the packages that require it, nested by indent.
fn explain(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut forest = Forest::default();
	let mut rows = 0;
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim_start();
		if t.is_empty() || line.starts_with("npm ") {
			continue;
		}
		let column = indent(line);
		if !t.contains('@') || t.starts_with("node_modules/") {
			if let Some(node) = forest.last() {
				node.label.push(span(format!(" {t}"), "muted"));
			}
			continue;
		}
		rows += 1;
		if rows > MAX_ROWS {
			continue;
		}
		let (branch, spans) = if column == 0 {
			let mut spans = dep_label(t);
			spans[0]["s"] = "strong".into();
			(Branch::Root(t), spans)
		} else {
			let spans = match t.split_once(" from ") {
				Some((spec, "the root project")) => {
					vec![
						span(stencil_i18n::tr!("js.root_project"), ""),
						span(stencil_i18n::tr!("js.requires", spec = spec), "muted"),
					]
				},
				Some((spec, from)) => {
					let mut spans = dep_label(from);
					spans.push(span(stencil_i18n::tr!("js.requires", spec = spec), "muted"));
					spans
				},
				None => vec![span(t, "muted")],
			};
			(Branch::Node { column, label: t }, spans)
		};
		forest.push(&branch, |depth| TreeNode {
			label: spans,
			open: depth == 0,
			..TreeNode::default()
		});
	}
	if forest.is_empty() {
		return None;
	}
	let mut out = vec![build::tree(forest.finish())];
	if rows > MAX_ROWS {
		out.push(build::overflow(rows - MAX_ROWS));
	}
	Some(build::col(out))
}

/// `npm run` / `pnpm run` / `bun run` without a script: the scripts by section,
/// with their commands.
fn scripts(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut sections: Vec<(String, Vec<Item>)> = Vec::new();
	let mut inside = false;
	for l in lines {
		let line = l.text.trim_end();
		let t = line.trim();
		if t.is_empty() {
			continue;
		}
		if !line.starts_with(char::is_whitespace) {
			inside = t.ends_with(':') && (t.contains("script") || t.contains("available via"));
			if inside {
				sections.push((t.trim_end_matches(':').to_owned(), Vec::new()));
			}
			continue;
		}
		let Some((_, items)) = sections.last_mut().filter(|_| inside) else {
			continue;
		};
		match indent(line) {
			..=2 => {
				let name = t
					.strip_prefix("$ ")
					.map_or(t, |r| r.rsplit(' ').next().unwrap_or(r));
				items.push(Item { label: vec![span(name, "strong")], ..Item::default() });
			},
			_ => {
				if let Some(item) = items.last_mut()
					&& item.detail.is_empty()
				{
					item.detail = vec![span(t, "code")];
				}
			},
		}
	}
	sections.retain(|(_, items)| !items.is_empty());
	if sections.is_empty() {
		return None;
	}
	let out = sections
		.into_iter()
		.map(|(head, items)| build::section(vec![span(head, "strong")], capped_list(items)))
		.collect();
	Some(build::col(out))
}

#[cfg(test)]
mod tests {
	use stencil_term::Invocation;

	use super::*;
	use crate::testing::{find, lines, recognize, view};

	/// Fixture `name` from `tests/fixtures/js`.
	macro_rules! fixture {
		($name:literal) => {
			include_str!(concat!("../tests/fixtures/js/", $name))
		};
	}

	/// `view` over `ansi` with no cwd.
	fn run(view: Viewer, ansi: &str, status: i32) -> Node {
		view(&lines(ansi), Some(status), &Ctx::default()).expect("a view")
	}

	/// The `key` prop of every diagnostic card.
	fn keys(node: &Node) -> Vec<String> {
		find(node, "card")
			.iter()
			.filter_map(|c| c["p"]["key"].as_str().map(str::to_owned))
			.collect()
	}

	/// Plain text of every span in `spans`.
	fn joined(spans: &Node) -> String {
		spans
			.as_array()
			.map_or_default(|a| a.iter().filter_map(|s| s["t"].as_str()).collect())
	}

	/// Labels of every list item.
	fn labels(node: &Node) -> Vec<String> {
		find(node, "item")
			.iter()
			.map(|i| joined(&i["p"]["label"]))
			.collect()
	}

	/// Texts of every section head.
	fn heads(node: &Node) -> Vec<String> {
		find(node, "section")
			.iter()
			.map(|s| joined(&s["p"]["head"]))
			.collect()
	}

	/// Text of every text node.
	fn texts(node: &Node) -> Vec<String> {
		find(node, "text")
			.iter()
			.map(|t| joined(&t["p"]["spans"]))
			.collect()
	}

	#[test]
	fn recognizes_tools_and_declines_arbitrary_or_interactive_runs() {
		assert_eq!(recognize("tsc --noEmit").as_deref(), Some("js.tsc"));
		assert_eq!(recognize("npx vue-tsc --noEmit").as_deref(), Some("js.tsc"));
		assert_eq!(recognize("tsc --watch").as_deref(), None);
		assert_eq!(recognize("eslint src").as_deref(), Some("js.lint"));
		assert_eq!(recognize("eslint -f json src").as_deref(), None);
		assert_eq!(recognize("bunx oxlint src").as_deref(), Some("js.lint"));
		assert_eq!(recognize("biome check .").as_deref(), Some("js.lint"));
		assert_eq!(recognize("biome start").as_deref(), None);
		assert_eq!(recognize("prettier --check src").as_deref(), Some("js.lint"));
		assert_eq!(recognize("prettier --write src").as_deref(), None);
		assert_eq!(recognize("bun test").as_deref(), Some("js.test"));
		assert_eq!(recognize("jest --watch").as_deref(), None);
		assert_eq!(recognize("vitest run").as_deref(), Some("js.test"));
		assert_eq!(recognize("vitest").as_deref(), None);
		assert_eq!(recognize("node --test").as_deref(), Some("js.test"));
		assert_eq!(recognize("node server.js").as_deref(), None);
		assert_eq!(recognize("bun add left-pad").as_deref(), Some("js.install"));
		assert_eq!(recognize("npm ci").as_deref(), Some("js.install"));
		assert_eq!(recognize("yarn").as_deref(), Some("js.install"));
		assert_eq!(recognize("pnpm outdated").as_deref(), Some("js.pkg"));
		assert_eq!(recognize("npm ls --all").as_deref(), Some("js.pkg"));
		assert_eq!(recognize("npm ls --json").as_deref(), None);
		assert_eq!(recognize("bun pm ls").as_deref(), Some("js.pkg"));
		assert_eq!(recognize("npm run").as_deref(), Some("js.pkg"));
		assert_eq!(recognize("bun run").as_deref(), Some("js.pkg"));
		assert_eq!(recognize("npm run build").as_deref(), None);
		assert_eq!(recognize("bun run typecheck").as_deref(), None);
		assert_eq!(recognize("pnpm run dev").as_deref(), None);
		assert_eq!(recognize("yarn dev").as_deref(), None);
	}

	#[test]
	fn tsc_pretty_groups_errors_by_file_with_snippets() {
		let view = run(diagnostics, fixture!("tsc_pretty.txt"), 2);
		assert_eq!(keys(&view), [
			"src/a.ts:1:7:TS2322",
			"src/a.ts:5:3:TS2345",
			"src/b.ts:1:22:TS2307"
		]);
		let sections = heads(&view);
		assert_eq!(sections.len(), 2);
		assert!(sections[0].starts_with("src/a.ts") && sections[0].contains("2 problems"));
		let snippets = find(&view, "code");
		assert_eq!(snippets[0]["p"]["text"], "const x: number = \"hello\";");
		assert_eq!(snippets[0]["p"]["start"], 1);
		assert_eq!(snippets[1]["p"]["start"], 5);
		assert!(
			texts(&view)
				.iter()
				.any(|t| t.contains("Found 3 errors in 2 files."))
		);
		assert_eq!(find(&view, "badge")[0]["p"]["text"], "3 errors");
	}

	#[test]
	fn tsc_plain_reads_parenthesized_locations_and_continuations() {
		let view = run(diagnostics, fixture!("tsc_plain.txt"), 2);
		assert_eq!(keys(&view), [
			"src/a.ts:1:7:TS2322",
			"src/a.ts:5:3:TS2345",
			"src/b.ts:1:22:TS2307"
		]);
		let (diags, _) = read_diagnostics(&lines(
			"src/x.ts(3,5): error TS2322: Type '{ a: number; }' is not assignable.\n  Property 'b' \
			 is missing.\nerror TS5023: Unknown compiler option 'foo'.\n",
		));
		assert_eq!(diags.len(), 2);
		assert_eq!(
			diags[0].message,
			"Type '{ a: number; }' is not assignable.\nProperty 'b' is missing."
		);
		assert_eq!((diags[1].path.as_deref(), diags[1].code.as_deref()), (None, Some("TS5023")));
	}

	#[test]
	fn eslint_stylish_attaches_rows_to_their_file_header() {
		let view = run(diagnostics, fixture!("eslint.txt"), 1);
		let keys = keys(&view);
		assert_eq!(keys.len(), 6);
		assert_eq!(keys[0], "/private/tmp/jsl/src/app.js:1:7:no-unused-vars");
		assert_eq!(keys[5], "/private/tmp/jsl/src/util.js:3:6:no-unused-vars");
		let (diags, summary) = read_diagnostics(&lines(fixture!("eslint.txt")));
		assert_eq!(diags[1].message, "Expected '===' and instead saw '=='");
		assert_eq!(diags[2].severity, Severity::Warning);
		assert!(summary[0].starts_with("✖ 6 problems"));
	}

	#[test]
	fn oxlint_reports_read_as_miette_blocks_and_unix_lines() {
		let (diags, summary) = read_diagnostics(&lines(fixture!("oxlint.txt")));
		assert_eq!(diags.len(), 3);
		let debugger = &diags[2];
		assert_eq!(debugger.severity, Severity::Error);
		assert_eq!(debugger.code.as_deref(), Some("eslint(no-debugger)"));
		assert_eq!(
			(debugger.path.as_deref(), debugger.line, debugger.col),
			(Some("src/app.js"), Some(4), Some(5))
		);
		assert_eq!(debugger.snippet.as_ref().map(|s| s.0), Some(3));
		assert_eq!(debugger.notes, ["Remove the debugger statement"]);
		assert!(summary.iter().any(|s| s == "Found 2 warnings and 1 error."));
		let (unix, _) = read_diagnostics(&lines(fixture!("oxlint_unix.txt")));
		assert_eq!(unix.len(), 3);
		assert_eq!(unix[0].notes, ["Consider removing this declaration."]);
		assert_eq!(
			unix[0].message,
			"Variable 'z' is declared but never used. Unused variables should start with a '_'."
		);
	}

	#[test]
	fn biome_blocks_keep_the_marked_snippet_and_skip_fix_diffs() {
		let (diags, summary) = read_diagnostics(&lines(fixture!("biome_lint.txt")));
		let debugger = diags
			.iter()
			.find(|d| d.code.as_deref() == Some("lint/suspicious/noDebugger"))
			.expect("noDebugger");
		assert_eq!(debugger.severity, Severity::Error);
		assert_eq!(debugger.message, "This is an unexpected use of the debugger statement.");
		let (start, text) = debugger.snippet.clone().expect("snippet");
		assert_eq!(start, 2);
		assert_eq!(text.lines().count(), 5, "fix diff lines stay out of the snippet");
		assert!(debugger.notes.iter().any(|n| n.starts_with("Unsafe fix")));
		assert!(
			diags
				.iter()
				.all(|d| !d.message.contains("Some errors were emitted"))
		);
		assert!(summary.iter().any(|s| s.starts_with("Checked 2 files")));
	}

	#[test]
	fn prettier_lists_unformatted_files() {
		let view = run(prettier, fixture!("prettier_check.txt"), 1);
		assert_eq!(labels(&view), ["src/app.js", "src/util.js"]);
		assert_eq!(find(&view, "badge")[0]["p"]["text"], "2 files to format");
		let clean =
			run(prettier, "Checking formatting...\nAll matched files use Prettier code style!\n", 0);
		assert_eq!(find(&clean, "badge")[0]["p"]["tone"], "success");
	}

	#[test]
	fn bun_test_ties_reports_printed_before_the_fail_line_to_it() {
		for fixture in [fixture!("bun_test_color.txt"), fixture!("bun_test_plain.txt")] {
			let view = run(bun_test, fixture, 1);
			let cards = find(&view, "card");
			assert_eq!(cards.len(), 1);
			assert!(joined(&cards[0]["p"]["head"]).starts_with("math > multiplies"));
			let report = find(cards[0], "code")[0]["p"]["text"]
				.as_str()
				.unwrap_or_default()
				.to_owned();
			assert!(report.contains("Expected: 7") && report.contains("Received: 6"));
			assert!(!report.contains("(pass)"), "the passing test before it isn't part of the report");
			assert!(joined(&find(&view, "text")[0]["p"]["spans"]).contains("3 passed"));
			assert_eq!(heads(&view).len(), 2);
			assert!(heads(&view)[0].starts_with("FAIL t/math.test.ts"));
			assert_eq!(labels(&view), [
				"✓ math > adds",
				"✗ math > multiplies",
				"○ math > divides",
				"✓ upper",
				"✓ trim"
			]);
		}
	}

	#[test]
	fn jest_reads_failure_blocks_and_summary_counts() {
		let view = run(jest, fixture!("jest_verbose.txt"), 1);
		let cards = find(&view, "card");
		assert_eq!(cards.len(), 1);
		let head = joined(&cards[0]["p"]["head"]);
		assert!(
			head.starts_with("math › multiplies") && head.contains("__tests__/math.test.js:3:44")
		);
		let report = find(cards[0], "code")[0]["p"]["text"]
			.as_str()
			.unwrap_or_default()
			.to_owned();
		assert!(report.starts_with("expect(received).toBe(expected)"));
		assert!(report.contains("> 3 |"));
		assert_eq!(labels(&view), [
			"✓ upper",
			"✓ math › adds",
			"✗ math › multiplies",
			"○ math › divides"
		]);
		let summary = joined(&find(&view, "text")[0]["p"]["spans"]);
		assert!(
			summary.contains("2 passed")
				&& summary.contains("1 failed")
				&& summary.contains("1 skipped")
		);
		assert!(summary.contains("0.335 s"));
		let terse = run(jest, fixture!("jest.txt"), 1);
		assert_eq!(find(&terse, "card").len(), 1);
		assert_eq!(heads(&terse), ["FAIL __tests__/math.test.js"]);
	}

	#[test]
	fn vitest_reads_file_lines_nested_results_and_failed_tests() {
		let view = run(jest, fixture!("vitest.txt"), 1);
		assert_eq!(labels(&view), ["✓ math › adds", "✗ math › multiplies", "○ math › divides"]);
		let heads = heads(&view);
		assert!(
			heads[0].starts_with("PASS str.test.js") && heads[1].starts_with("FAIL math.test.js")
		);
		let cards = find(&view, "card");
		assert_eq!(cards.len(), 1);
		assert!(joined(&cards[0]["p"]["head"]).starts_with("math > multiplies"));
		let summary = joined(&find(&view, "text")[0]["p"]["spans"]);
		assert!(summary.contains("2 passed") && summary.contains("133ms"));
	}

	#[test]
	fn node_test_spec_skips_suite_lines_and_reads_failing_section() {
		let view = run(node_test, fixture!("node_test.txt"), 1);
		assert_eq!(labels(&view), ["✓ adds", "✗ fails", "✓ group › inner ok", "○ group › skipped"]);
		let cards = find(&view, "card");
		assert_eq!(cards.len(), 1);
		let head = joined(&cards[0]["p"]["head"]);
		assert!(head.starts_with("fails") && head.contains("t/n.test.mjs:4:1"));
		assert!(joined(&find(&view, "text")[0]["p"]["spans"]).contains("41ms"));
	}

	#[test]
	fn node_test_tap_tells_subtests_from_suites() {
		let tap = "TAP version 13\n# Subtest: adds\nok 1 - adds\n  ---\n  duration_ms: 0.3\n  \
		           ...\n# Subtest: group\n    # Subtest: inner\n    not ok 1 - inner\n      ---\n      \
		           error: 'boom'\n      ...\n    1..1\nnot ok 2 - group\n# tests 2\n# pass 1\n# \
		           fail 1\n";
		let view = run(node_test, tap, 1);
		assert_eq!(labels(&view), ["✓ adds", "✗ group › inner"]);
		let cards = find(&view, "card");
		assert_eq!(cards.len(), 1);
		assert_eq!(find(cards[0], "code")[0]["p"]["text"], "error: 'boom'");
	}

	#[test]
	fn mocha_reads_results_and_numbered_reports() {
		let view = run(mocha, fixture!("mocha.txt"), 1);
		assert_eq!(labels(&view), ["✓ math › adds", "✗ math › multiplies", "○ math › divides"]);
		let cards = find(&view, "card");
		assert_eq!(cards.len(), 1);
		let head = joined(&cards[0]["p"]["head"]);
		assert!(head.starts_with("math › multiplies") && head.contains("test/a.spec.js:4:33"));
		assert!(joined(&find(&view, "text")[0]["p"]["spans"]).contains("3ms"));
	}

	#[test]
	fn npm_install_reads_summary_vulnerabilities_and_deprecations() {
		let r = read_install(&lines(fixture!("npm_install.txt")));
		let facts: Vec<(&str, &str)> = r
			.facts
			.iter()
			.map(|(k, v)| (k.as_str(), v.as_str()))
			.collect();
		assert_eq!(facts, [("Added", "47"), ("Removed", "3"), ("Changed", "2"), ("Audited", "312")]);
		assert_eq!(r.took.as_deref(), Some("3s"));
		assert_eq!(r.warnings.len(), 3);
		assert!(r.warnings[2].starts_with("deprecated request@2.88.2"));
		let view = run(install, fixture!("npm_install.txt"), 0);
		let badges: Vec<(&str, &str)> = find(&view, "badge")
			.iter()
			.map(|b| {
				(
					b["p"]["text"].as_str().unwrap_or_default(),
					b["p"]["tone"].as_str().unwrap_or_default(),
				)
			})
			.collect();
		assert_eq!(badges, [("1 low", "info"), ("1 moderate", "warning"), ("1 high", "error")]);
	}

	#[test]
	fn bun_pnpm_and_yarn_installs_list_packages_with_tones() {
		let bun = run(install, fixture!("bun_install.txt"), 0);
		assert_eq!(labels(&bun), ["+ chalk", "+ debug", "+ ms"]);
		let items = find(&bun, "item");
		assert_eq!(items[1]["p"]["value"][0]["t"], "3.2.7");
		assert_eq!(items[1]["p"]["value"][0]["s"], "ins");
		assert_eq!(joined(&items[1]["p"]["detail"]), "v4.4.3 available");
		let removed = run(install, fixture!("bun_remove.txt"), 0);
		assert_eq!(labels(&removed), ["− left-pad"]);
		assert_eq!(find(&removed, "item")[0]["p"]["tone"], "error");
		let pnpm = read_install(&lines(fixture!("pnpm_install.txt")));
		let added: Vec<(&str, &str, Option<&str>)> = pnpm
			.added
			.iter()
			.map(|p| (p.name.as_str(), p.version.as_str(), p.group.as_deref()))
			.collect();
		assert_eq!(added, [
			("debug", "3.2.7", Some("dependencies")),
			("ms", "2.0.0", Some("dependencies")),
			("left-pad", "1.3.0", Some("devDependencies"))
		]);
		assert_eq!(pnpm.took.as_deref(), Some("1.8s"));
		assert!(pnpm.warnings[0].starts_with("deprecated left-pad@1.3.0"));
		let yarn = read_install(&lines(fixture!("yarn_add.txt")));
		let names: Vec<&str> = yarn.added.iter().map(|p| p.name.as_str()).collect();
		assert_eq!(names, ["debug", "ms"], "only direct dependencies, once");
		assert_eq!(yarn.took.as_deref(), Some("0.58s"));
	}

	#[test]
	fn outdated_tables_tone_by_bump_size() {
		for fixture in
			[fixture!("npm_outdated.txt"), fixture!("bun_outdated.txt"), fixture!("pnpm_outdated.txt")]
		{
			let view = run(outdated, fixture, 1);
			let table = find(&view, "table")[0];
			let rows = table["p"]["rows"].as_array().expect("rows");
			let tone = |pkg: &str| {
				rows
					.iter()
					.find(|r| r["cells"]["pkg"][0]["t"] == pkg)
					.map(|r| r["cells"]["latest"][0]["s"].clone())
					.expect("row")
			};
			assert_eq!(tone("debug"), "error");
			assert_eq!(tone("ms"), "warning");
		}
		assert_eq!(bump("1.2.3", "1.2.4"), "muted");
		assert_eq!(bump("^1.2.3", "1.3.0"), "warning");
		assert_eq!(bump("1.2.3", "1.2.3"), "");
		assert_eq!(bump("1.3.0", "Deprecated"), "warning");
	}

	/// The final view of `line` (opened as the registry would) over `ansi`.
	fn ran(line: &str, ansi: &str) -> Node {
		let cmd = Command::parse(&Invocation { line, typed: line, cwd: None }).expect(line);
		view(open(&cmd).expect(line), ansi, 0).expect("a view")
	}

	/// The top-level nodes of `view`'s tree.
	fn roots(view: &Node) -> Vec<Node> {
		find(view, "tree")[0]["p"]["nodes"]
			.as_array()
			.expect("nodes")
			.clone()
	}

	/// Plain text of a tree node's label.
	fn label(node: &Node) -> String {
		joined(&node["label"])
	}

	/// Labels of `node`'s children.
	fn kids(node: &Node) -> Vec<String> {
		node["children"]
			.as_array()
			.map_or_default(|c| c.iter().map(label).collect())
	}

	/// The child of `node` whose label starts with `prefix`.
	fn kid<'a>(node: &'a Node, prefix: &str) -> &'a Node {
		node["children"]
			.as_array()
			.and_then(|c| c.iter().find(|n| label(n).starts_with(prefix)))
			.unwrap_or_else(|| panic!("no child {prefix} under {}", label(node)))
	}

	#[test]
	fn dependency_and_why_commands_are_recognized() {
		for line in [
			"npm ls",
			"npm ls --all",
			"pnpm ls --depth Infinity",
			"pnpm -r ls",
			"bun pm ls --all",
			"bun list",
			"yarn list",
			"npm explain ms",
			"npm why ms",
			"pnpm why ms",
			"pnpm why -r ms",
			"bun why ms",
			"bun pm why ms",
		] {
			assert_eq!(recognize(line).as_deref(), Some("js.pkg"), "{line}");
		}
		assert_eq!(recognize("pnpm why --json ms"), None);
		assert_eq!(recognize("npm explain --json ms"), None);
	}

	#[test]
	fn package_trees_open_each_project_and_close_its_packages() {
		let npm = ran("npm ls", fixture!("npm_ls.txt"));
		let root = &roots(&npm)[0];
		assert_eq!(label(root), "x@1.0.0 /private/tmp/jsinst");
		assert_eq!(root["label"][0]["s"], "strong");
		assert_eq!(root["open"], true);
		let chalk = kid(root, "chalk@4.1.0");
		assert_eq!(chalk["open"], false);
		assert_eq!(kids(kid(kid(chalk, "ansi-styles"), "color-convert")), ["color-name@1.1.4"]);
		assert_eq!(kids(kid(root, "debug")), ["ms@2.1.3"]);
		assert_eq!(dep_label("form-data@2.3.3 deduped")[2]["s"], "muted");
		assert_eq!(dep_label("@scope/pkg@1.0.0")[0]["t"], "@scope/pkg");

		let all = ran("npm ls --all", fixture!("npm_ls_all.txt"));
		assert_eq!(texts(&all)[0], "16 packages", "deduped repeats count once");
		let roots_all = roots(&all);
		assert_eq!(roots_all.len(), 1, "npm's config warning is no root");
		assert_eq!(kids(&roots_all[0]).len(), 6);

		let pnpm9 = ran("pnpm ls", fixture!("pnpm_ls.txt"));
		let root = &roots(&pnpm9)[0];
		assert_eq!(label(root), "p@1.0.0 /private/tmp/jsp");
		assert_eq!(kids(root), ["dependencies", "devDependencies"]);
		let deps = kid(root, "dependencies");
		assert_eq!(deps["open"], true, "groups under a project start open");
		assert_eq!(deps["label"][0]["s"], "muted");
		assert_eq!(kids(deps), ["debug 3.2.7", "ms 2.0.0"]);
		assert_eq!(kids(kid(deps, "debug")), ["ms 2.1.3"]);
		assert_eq!(kids(kid(root, "devDependencies")), ["left-pad 1.3.0"]);
		assert_eq!(texts(&pnpm9)[0], "4 packages");

		let pnpm = ran("pnpm ls --depth Infinity", fixture!("pnpm_ls_depth.txt"));
		assert_eq!(texts(&pnpm)[0], "17 packages");
		let root = &roots(&pnpm)[0];
		assert_eq!(kids(root), ["dependencies", "devDependencies"]);
		let chalk = kid(kid(root, "dependencies"), "chalk");
		assert_eq!(chalk["open"], false);
		assert_eq!(kids(kid(kid(chalk, "ansi-styles"), "color-convert")), ["color-name@1.1.4"]);
		assert_eq!(kids(kid(root, "devDependencies")), ["left-pad@1.3.0"]);

		let workspace = ran("pnpm ls -r --depth 1", fixture!("pnpm_ls_r.txt"));
		assert_eq!(texts(&workspace)[0], "14 packages in 3 projects");
		let projects = roots(&workspace);
		assert_eq!(projects.iter().map(label).collect::<Vec<_>>(), [
			"ws@1.0.0 /private/tmp/jsx/ws (PRIVATE)",
			"a@0.1.0 /private/tmp/jsx/ws/packages/a",
			"b@0.2.0 /private/tmp/jsx/ws/packages/b",
		]);
		assert!(projects.iter().all(|p| p["open"] == true));
		let a = kid(&projects[1], "dependencies");
		assert_eq!(kids(a), ["b@link:../b", "debug@3.2.7"]);
		assert_eq!(kids(kid(a, "b@link")), ["chalk@4.1.2", "ms@2.0.0"]);
	}

	#[test]
	fn bun_and_yarn_lists_keep_every_package() {
		let bun = ran("bun pm ls", fixture!("bun_pm_ls.txt"));
		assert!(texts(&bun).is_empty(), "the root line already counts what's installed");
		assert_eq!(kids(&roots(&bun)[0]).len(), 4);
		let all = ran("bun pm ls --all", fixture!("bun_pm_ls_all.txt"));
		assert_eq!(texts(&all)[0], "16 packages");
		let root = &roots(&all)[0];
		assert_eq!(label(root), "/private/tmp/jsx/bun node_modules");
		assert_eq!(kids(root).len(), 15);
		assert_eq!(kids(kid(root, "debug")), ["ms@2.1.3"]);

		let yarn = ran("yarn list", fixture!("yarn_list.txt"));
		let top = roots(&yarn);
		assert_eq!(top.len(), 15, "banners, warnings and Node notices are no packages");
		assert_eq!(label(&top[0]), "ansi-styles@4.3.0");
		assert_eq!(kids(&top[6]), ["ms@^2.1.1", "ms@2.1.3"]);
		assert_eq!(texts(&yarn)[0], "16 packages", "ranges aren't packages");
	}

	#[test]
	fn why_trees_put_each_version_over_its_dependents() {
		let pnpm = ran("pnpm why has-flag", fixture!("pnpm_why.txt"));
		assert_eq!(texts(&pnpm)[0], "Found 1 version of has-flag");
		let root = &roots(&pnpm)[0];
		assert_eq!(label(root), "has-flag@4.0.0");
		assert_eq!(root["open"], true);
		assert_eq!(kids(root), ["demo@1.0.0 (dependencies)", "supports-color@7.2.0"]);
		let via = kid(root, "supports-color");
		assert_eq!(via["open"], false);
		assert_eq!(kids(kid(via, "chalk")), ["demo@1.0.0 (dependencies)"]);
		let versions = ran("pnpm why -r ms", fixture!("pnpm_why_r.txt"));
		assert_eq!(roots(&versions).iter().map(label).collect::<Vec<_>>(), ["ms@2.0.0", "ms@2.1.3"]);
		assert_eq!(texts(&versions)[0], "Found 2 versions of ms");

		let bun = ran("bun why has-flag", fixture!("bun_why.txt"));
		let root = &roots(&bun)[0];
		assert_eq!(kids(root), ["demo (requires 4.0.0)", "supports-color@7.2.0 (requires ^4.0.0)"]);
		assert_eq!(kids(kid(kid(root, "supports-color"), "chalk")), ["demo (requires 4.1.2)"]);
		assert!(texts(&bun).is_empty());
		let pm = ran("bun pm why ms", fixture!("bun_pm_why.txt"));
		let roots_pm = roots(&pm);
		assert_eq!(roots_pm.iter().map(label).collect::<Vec<_>>(), ["ms@2.0.0", "ms@2.1.3"]);
		assert_eq!(kids(kid(&roots_pm[1], "debug")), ["demo (requires 3.2.7)"]);

		let npm = ran("npm why has-flag", fixture!("npm_why.txt"));
		let root = &roots(&npm)[0];
		assert_eq!(label(root), "has-flag@4.0.0 node_modules/has-flag");
		assert_eq!(kids(root), [
			"root project requires has-flag@\"4.0.0\"",
			"supports-color@7.2.0 requires has-flag@\"^4.0.0\" node_modules/supports-color",
		]);
		let chalk = kid(kid(root, "supports-color"), "chalk");
		assert_eq!(kids(chalk), ["root project requires chalk@\"4.1.2\""]);
		let explain = ran("npm explain ms", fixture!("npm_explain.txt"));
		let copies = roots(&explain);
		assert_eq!(copies.len(), 2);
		assert_eq!(kids(&copies[1]), ["root project requires ms@\"2.0.0\""]);
	}

	#[test]
	fn run_without_script_lists_scripts_with_commands() {
		let npm = run(scripts, fixture!("npm_run.txt"), 0);
		assert_eq!(labels(&npm), ["test", "build", "lint"]);
		assert_eq!(find(&npm, "item")[1]["p"]["detail"][0]["t"], "tsc -p .");
		assert_eq!(heads(&npm).len(), 2);
		let bun = run(scripts, fixture!("bun_run.txt"), 0);
		assert_eq!(labels(&bun), ["build", "test", "lint"]);
		assert_eq!(find(&bun, "item")[2]["p"]["detail"][0]["t"], "eslint src");
	}

	#[test]
	fn unrecognized_output_has_no_view() {
		assert!(diagnostics(&lines("hello\n"), Some(0), &Ctx::default()).is_none());
		assert!(bun_test(&lines(""), Some(0), &Ctx::default()).is_none());
		assert!(outdated(&lines("nothing here\n"), Some(0), &Ctx::default()).is_none());
		assert!(install(&lines("\n"), Some(0), &Ctx::default()).is_none());
	}
}

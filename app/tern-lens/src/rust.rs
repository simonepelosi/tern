//! Build and test output: cargo progress and rustc diagnostics (`rust.cargo`),
//! libtest and nextest runs (`rust.test`), C-family and Swift compiler
//! diagnostics (`build.diag`), make/just/ninja step lists and `just --list`
//! (`build.make`), `swift build`/`swift test`/`xcodebuild` (`build.swift`),
//! and `cargo tree` dependency trees (`rust.tree`).

use std::{
	collections::{HashMap, HashSet},
	fmt::Write as _,
	path::Path,
};

use stencil_term::{Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family,
	build::{self, Diag, Item, MAX_ROWS, Node, NodeExt, Severity, Span, TreeNode, span},
	collect, collect_done,
	command::Command,
	parse::{self, Branch, Forest},
};

/// Cargo options that take a separate value, so `cargo --color always test`
/// finds `test`.
const CARGO_VALUED: &[&str] = &[
	"--color",
	"--config",
	"-C",
	"-Z",
	"--manifest-path",
	"--target-dir",
	"-p",
	"--package",
	"-P",
	"--profile",
];

/// `swift` options before the subcommand that take a value.
const SWIFT_VALUED: &[&str] = &["--package-path", "--scratch-path", "-C", "-c", "--configuration"];

/// Programs whose echoed command lines are build steps rather than a step's
/// output.
const TOOLS: &[&str] = &[
	"ar", "as", "bash", "bison", "bun", "cargo", "cango", "cmake", "codesign", "cp", "flex", "go",
	"install", "javac", "ld", "ld.lld", "libtool", "lipo", "ln", "make", "mkdir", "mv", "nasm",
	"ninja", "node", "npm", "npx", "protoc", "python", "python3", "ranlib", "rm", "rustc", "sh",
	"strip", "tar", "touch", "xcrun", "yacc", "zip",
];

/// Builds and tests: cargo, compilers, build runners, Swift.
pub const FAMILY: Family = Family {
	title_key: "families.builds",
	lenses: &[
		Builtin {
			id:           "rust.cargo",
			name_key:     "builtins.rust_cargo_name",
			commands_key: "builtins.rust_cargo_commands",
		},
		Builtin {
			id:           "rust.test",
			name_key:     "builtins.rust_test_name",
			commands_key: "builtins.rust_test_commands",
		},
		Builtin {
			id:           "rust.tree",
			name_key:     "builtins.rust_tree_name",
			commands_key: "builtins.rust_tree_commands",
		},
		Builtin {
			id:           "build.diag",
			name_key:     "builtins.build_diag_name",
			commands_key: "builtins.build_diag_commands",
		},
		Builtin {
			id:           "build.make",
			name_key:     "builtins.build_make_name",
			commands_key: "builtins.build_make_commands",
		},
		Builtin {
			id:           "build.swift",
			name_key:     "builtins.build_swift_name",
			commands_key: "builtins.build_swift_commands",
		},
	],
	open,
};

/// Opens the build/test lens for cargo, compilers, build runners and Swift
/// tooling.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let own = own(&cmd.args);
	let ctx = Ctx::of(cmd);
	match cmd.program.as_str() {
		"cargo" | "cango" => {
			if has(own, &["-h", "--help", "-V", "--version", "--list"])
				|| cmd
					.value(&["--message-format"])
					.is_some_and(|f| f.starts_with("json"))
			{
				return None;
			}
			match positionals(own, CARGO_VALUED).as_slice() {
				["build" | "b" | "check" | "c" | "clippy" | "doc" | "d", ..] => {
					Some(collect("rust.cargo", cargo_view, ctx))
				},
				["run" | "r", ..] => Some(collect("rust.cargo", run_view, ctx)),
				["test" | "t" | "bench", ..] | ["nextest", "run" | "r", ..] => {
					Some(collect("rust.test", test_view, ctx))
				},
				// `--prefix none|depth` drop the rails and the dependency-kind
				// headers.
				["tree", ..] if !matches!(cmd.value(&["--prefix"]), Some("none" | "depth")) => {
					Some(collect("rust.tree", tree_view, ctx))
				},
				_ => None,
			}
		},
		"rustc" => {
			let info = has(own, &["-V", "--version", "-vV", "-h", "--help", "-E"])
				|| own
					.iter()
					.any(|a| a.starts_with("--print") || a.starts_with("--explain"));
			(!info).then(|| collect("build.diag", diag_view, ctx))
		},
		"make" | "gmake" => {
			let info = has(own, &[
				"-v",
				"--version",
				"-h",
				"--help",
				"-p",
				"--print-data-base",
				"-q",
				"--question",
			]);
			(!info).then(|| collect("build.make", make_view, ctx))
		},
		"ninja" => (!has(own, &["--version", "-h", "--help", "-t"]))
			.then(|| collect("build.make", make_view, ctx)),
		"cmake" => (has(own, &["--build"]) && !has(own, &["--help", "--version"]))
			.then(|| collect("build.make", make_view, ctx)),
		"just" => {
			let info = has(own, &[
				"-h",
				"--help",
				"-V",
				"--version",
				"--summary",
				"--dump",
				"--evaluate",
				"--show",
				"-s",
				"--variables",
				"--choose",
				"--edit",
				"-e",
				"--init",
				"--fmt",
				"--groups",
				"--completions",
				"--changelog",
				"--man",
			]);
			if info {
				None
			} else if has(own, &["-l", "--list"]) {
				Some(collect_done("build.make", just_list_view, ctx))
			} else {
				Some(collect("build.make", make_view, ctx))
			}
		},
		"swift" => {
			let words = positionals(own, SWIFT_VALUED);
			let run = matches!(words.as_slice(), ["build" | "test", ..])
				&& words.get(1) != Some(&"list")
				&& !has(own, &["-h", "--help", "--show-bin-path", "--list-tests", "--version"]);
			run.then(|| collect("build.swift", swift_view, ctx))
		},
		"xcodebuild" => {
			let info = has(own, &[
				"-list",
				"-version",
				"-showsdks",
				"-showBuildSettings",
				"-help",
				"-usage",
				"-showdestinations",
				"-showTestPlans",
				"-json",
			]);
			(!info).then(|| collect("build.swift", swift_view, ctx))
		},
		p if compiler(p) => {
			let info = has(own, &[
				"--version",
				"-v",
				"--help",
				"-E",
				"-###",
				"-dumpversion",
				"-dumpmachine",
				"-M",
				"-MM",
			]) || own
				.iter()
				.any(|a| a.starts_with("-print-") || a.starts_with("--print"));
			(!info).then(|| collect("build.diag", diag_view, ctx))
		},
		_ => None,
	}
}

/// Arguments that belong to the program itself: everything before a `--`.
fn own(args: &[String]) -> &[String] {
	&args[..args.iter().position(|a| a == "--").unwrap_or(args.len())]
}

/// Whether any argument is exactly one of `names`.
fn has(args: &[String], names: &[&str]) -> bool {
	args.iter().any(|a| names.contains(&a.as_str()))
}

/// Non-option words, skipping `+toolchain` and the values of `valued` options.
fn positionals<'a>(args: &'a [String], valued: &[&str]) -> Vec<&'a str> {
	let mut out = Vec::new();
	let mut skip = false;
	for a in args {
		if std::mem::take(&mut skip) {
			continue;
		}
		if a.starts_with('-') || a.starts_with('+') {
			skip = valued.contains(&a.as_str());
			continue;
		}
		out.push(a.as_str());
	}
	out
}

/// Whether `program` is a C-family or Swift compiler driver (`cc`, `clang++`,
/// `gcc-13`, `x86_64-linux-gnu-gcc`).
fn compiler(program: &str) -> bool {
	let base = program
		.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')
		.trim_end_matches('-');
	let base = base.rsplit('-').next().unwrap_or(base);
	matches!(base, "clang" | "clang++" | "gcc" | "g++" | "cc" | "c++" | "swiftc")
}

/// The plain text of every line.
fn texts(lines: &[OutputLine]) -> Vec<&str> {
	lines.iter().map(|l| l.text.as_str()).collect()
}

/// Cargo's right-aligned status verb (`   Compiling foo v0.1.0`, `        PASS
/// [ 0.01s] …`) and the rest.
fn verb(line: &str) -> Option<(&str, &str)> {
	let t = line.trim_start();
	let (word, rest) = t.split_once(' ')?;
	let aligned = line.len() - t.len() + word.len() == 12;
	let shaped = word.starts_with(|c: char| c.is_ascii_uppercase())
		&& word.chars().all(|c| c.is_ascii_alphabetic() || c == '-');
	(aligned && shaped).then(|| (word, rest.trim_start()))
}

/// Output read as diagnostics and the lines between them.
enum Piece<'a> {
	/// A whole diagnostic with its snippet and notes.
	Diag(Diag),
	/// Any other line.
	Line(&'a str),
}

/// Reads rustc-style and gcc-style diagnostics out of `lines`, keeping the
/// other lines in order.
fn pieces<'a>(lines: &[&'a str]) -> Vec<Piece<'a>> {
	let mut out = Vec::new();
	let mut i = 0;
	while let Some(&line) = lines.get(i) {
		if !trailer(line)
			&& let Some((severity, code, message)) = rustc_head(line)
		{
			let mut d = Diag { severity, code, message: message.to_owned(), ..Diag::default() };
			i = rustc_body(lines, i + 1, &mut d);
			out.push(Piece::Diag(d));
		} else if let Some(mut d) = gcc_head(line) {
			i = gcc_body(lines, i + 1, &mut d);
			if matches!(d.severity, Severity::Note | Severity::Help)
				&& let Some(Piece::Diag(prev)) = out.last_mut()
			{
				prev.notes.push(note_of(&d));
			} else {
				out.push(Piece::Diag(d));
			}
		} else {
			out.push(Piece::Line(line));
			i += 1;
		}
	}
	out
}

/// Cargo/rustc/just closing lines that look like diagnostics but only summarize
/// (`error: could not compile`).
fn trailer(line: &str) -> bool {
	let Some(rest) = line
		.strip_prefix("error: ")
		.or_else(|| line.strip_prefix("warning: "))
	else {
		return false;
	};
	[
		"could not compile ",
		"aborting due to ",
		"build failed",
		"test failed, to rerun",
		"doctest failed, to rerun",
		"test run failed",
	]
	.iter()
	.any(|p| rest.starts_with(p))
		|| just_failure(line).is_some()
		|| (rest.starts_with('`') && rest.contains(" generated "))
		|| rest.ends_with(" targets failed:")
		|| rest.ends_with(" warning emitted")
		|| rest.ends_with(" warnings emitted")
		|| rest == "Build failed"
		|| rest == "fatalError"
}

/// `error[E0308]: msg` / `warning: msg` at column 0.
fn rustc_head(line: &str) -> Option<(Severity, Option<String>, &str)> {
	let (severity, rest) = if let Some(r) = line.strip_prefix("error") {
		(Severity::Error, r)
	} else {
		(Severity::Warning, line.strip_prefix("warning")?)
	};
	let (code, rest) = match rest.strip_prefix('[') {
		Some(r) => {
			let (c, r) = r.split_once(']')?;
			(Some(c.to_owned()), r)
		},
		None => (None, rest),
	};
	Some((severity, code, rest.strip_prefix(": ")?))
}

/// Source lines of a diagnostic, kept as one contiguous run around the primary
/// (`^`) line.
#[derive(Default)]
struct Snippet {
	start:   u32,
	lines:   Vec<String>,
	primary: bool,
	done:    bool,
}

impl Snippet {
	/// Adds source line `n`; a jump starts a new run unless the current one
	/// already holds the primary line.
	fn push(&mut self, n: u32, code: &str) {
		if self.done {
			return;
		}
		if self.lines.is_empty() || n != self.start + self.lines.len() as u32 {
			if !self.lines.is_empty() && self.primary {
				self.done = true;
				return;
			}
			self.start = n;
			self.lines.clear();
		}
		self.lines.push(code.to_owned());
	}

	fn finish(self) -> Option<(u32, String)> {
		(!self.lines.is_empty()).then(|| (self.start, self.lines.join("\n")))
	}
}

/// A gutter line (`12 |     code`, `   |     ^^^ label`): its line number and
/// the text after `| `.
fn gutter(line: &str) -> Option<(Option<u32>, &str)> {
	let t = line.trim_start();
	let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
	let after = t[digits..].trim_start_matches(' ').strip_prefix('|')?;
	let n = if digits == 0 {
		None
	} else {
		t[..digits].parse().ok()
	};
	Some((n, after.strip_prefix(' ').unwrap_or(after)))
}

/// A line of a rustc suggestion diff (`12 + added`, `12 ~ changed`, `12 -
/// removed`): number, marker, text.
fn suggestion_line(line: &str) -> Option<(u32, char, &str)> {
	let t = line.trim_start();
	let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
	let n = t[..digits].parse().ok()?;
	let mut rest = t[digits..].trim_start_matches(' ').chars();
	let mark = rest.next().filter(|c| matches!(c, '+' | '~' | '-'))?;
	let after = rest.as_str();
	Some((n, mark, after.strip_prefix(' ').unwrap_or(after)))
}

/// The label after the markers of a rustc annotation line (`---   ^^^ expected
/// i32` → `expected i32`).
fn marker_label(content: &str) -> Option<&str> {
	let label = content.trim_start_matches([' ', '^', '-', '|', '_', '/', '\\', '+', '~']);
	(!label.is_empty()).then_some(label)
}

/// Adds `note` unless it's already there.
fn add_note(d: &mut Diag, note: &str) {
	if !d.notes.iter().any(|n| n == note) {
		d.notes.push(note.to_owned());
	}
}

/// Reads a rustc diagnostic's body from `i`: location, snippet, labels, `=
/// note:`s and `note:`/`help:` sub-diagnostics, up to its blank line. Returns
/// the index after it.
fn rustc_body(lines: &[&str], mut i: usize, d: &mut Diag) -> usize {
	let mut snippet = Snippet::default();
	let mut sub: Option<usize> = None;
	// The suggestion the current `help:` sub-diagnostic became once it showed
	// source lines.
	let mut sugg: Option<usize> = None;
	let mut last: Option<usize> = None;
	// A `help:` note turns into a suggestion at its first source line; then
	// lines append to it.
	let suggest =
		|d: &mut Diag, sub: Option<usize>, sugg: &mut Option<usize>, n: u32, content: &str| {
			match *sugg {
				Some(s) => {
					let code = &mut d.suggestions[s].2;
					code.push('\n');
					code.push_str(content);
				},
				None
					if sub.is_some_and(|k| k + 1 == d.notes.len() && d.notes[k].starts_with("help")) =>
				{
					let message = d.notes.pop().expect("sub is the last note");
					d.suggestions.push((message, n, content.to_owned()));
					*sugg = Some(d.suggestions.len() - 1);
				},
				None => {},
			}
		};
	while let Some(&line) = lines.get(i) {
		if line.is_empty() {
			i += 1;
			break;
		}
		if verb(line).is_some() {
			break;
		}
		let t = line.trim_start();
		if t == "..." {
			i += 1;
			continue;
		}
		if let Some((n, content)) = gutter(line) {
			match (n, sub) {
				(Some(n), None) => snippet.push(n, content),
				(Some(n), Some(_)) => suggest(d, sub, &mut sugg, n, content),
				(None, None) => {
					snippet.primary |= content.contains('^');
					if let Some(label) = marker_label(content) {
						add_note(d, label);
					}
				},
				_ => {},
			}
		} else if let (Some(_), Some((n, mark, content))) = (sub, suggestion_line(line)) {
			if mark != '-' {
				suggest(d, sub, &mut sugg, n, content);
			}
		} else if let Some(loc) = t.strip_prefix("--> ").or_else(|| t.strip_prefix("::: ")) {
			let (path, l, c) = split_loc(loc);
			match sub {
				Some(k) if sugg.is_none() => {
					if let Some(l) = l {
						let _ = write!(d.notes[k], " ({path}:{l})");
					}
				},
				None if d.path.is_none() && t.starts_with("-->") => {
					d.path = Some(path.to_owned());
					d.line = l;
					d.col = c;
				},
				_ => {},
			}
		} else if let Some(note) = t.strip_prefix("= ") {
			d.notes.push(note.to_owned());
			last = Some(d.notes.len() - 1);
		} else if line.starts_with(' ') {
			if let Some(k) = last {
				d.notes[k].push('\n');
				d.notes[k].push_str(t);
			}
		} else if line.starts_with("note: ") || line.starts_with("help: ") {
			d.notes.push(line.to_owned());
			sub = Some(d.notes.len() - 1);
			sugg = None;
			last = None;
		} else {
			break;
		}
		i += 1;
	}
	d.snippet = snippet.finish();
	lint_code(d);
	future_incompat(d);
	i
}

/// Cargo's future-incompatibility summary (`the following packages contain
/// code that will be rejected by a future version of Rust: nix v0.28.0` with a
/// note on the two ways to see the problems) cut to the packages and the
/// report command.
fn future_incompat(d: &mut Diag) {
	const HEAD: &str =
		"the following packages contain code that will be rejected by a future version of Rust: ";
	let Some(packages) = d.message.strip_prefix(HEAD) else {
		return;
	};
	let verb = if packages.contains(", ") {
		"contain"
	} else {
		"contains"
	};
	d.message = stencil_i18n::tr!("rust.future_rust_rejects_code", packages = packages, verb = verb);
	for note in &mut d.notes {
		if let Some(report) = note
			.split('`')
			.find(|s| s.starts_with("cargo report future-incompatibilities"))
		{
			*note = stencil_i18n::tr!("rust.details", report = report);
		}
	}
}

/// Lifts the lint name out of rustc's "`#[warn(unused_mut)]` on by default"
/// note into the code.
fn lint_code(d: &mut Diag) {
	if d.code.is_some() {
		return;
	}
	let Some(k) = d
		.notes
		.iter()
		.position(|n| n.starts_with("note: `#[") && n.contains(")]`"))
	else {
		return;
	};
	let lint = d.notes[k]
		.split_once('(')
		.and_then(|(_, r)| r.split_once(')'))
		.map(|(l, _)| l.to_owned());
	if let Some(lint) = lint {
		d.code = Some(lint);
		d.notes.remove(k);
	}
}

/// `path:line:col` (or `path:line`, or no position at all).
fn split_loc(loc: &str) -> (&str, Option<u32>, Option<u32>) {
	let Some((head, last)) = loc.rsplit_once(':') else {
		return (loc, None, None);
	};
	let Ok(n) = last.parse::<u32>() else {
		return (loc, None, None);
	};
	match head
		.rsplit_once(':')
		.and_then(|(p, l)| l.parse::<u32>().ok().map(|l| (p, l)))
	{
		Some((path, l)) => (path, Some(l), Some(n)),
		None => (head, Some(n), None),
	}
}

/// `path:line:col: error: msg [-Wflag]` (clang, gcc, swiftc), or `tool: error:
/// msg` without a location.
fn gcc_head(line: &str) -> Option<Diag> {
	if line.starts_with(char::is_whitespace) {
		return None;
	}
	let (at, needle, severity) = [
		(": fatal error: ", Severity::Error),
		(": error: ", Severity::Error),
		(": warning: ", Severity::Warning),
		(": note: ", Severity::Note),
		(": remark: ", Severity::Note),
	]
	.into_iter()
	.filter_map(|(n, s)| line.find(n).map(|at| (at, n, s)))
	.min_by_key(|(at, ..)| *at)?;
	let loc = &line[..at];
	let rest = &line[at + needle.len()..];
	let (path, l, col) = split_loc(loc);
	let (message, code) = match rest.strip_suffix(']').and_then(|r| r.rsplit_once(" [")) {
		Some((m, c)) if c.starts_with('-') || c.starts_with('#') => (m, Some(c.to_owned())),
		_ => (rest, None),
	};
	let (path, message) = if l.is_some() {
		if path.is_empty() {
			return None;
		}
		(Some(path.to_owned()), message.to_owned())
	} else {
		let tool = loc.rsplit(": ").next().unwrap_or(loc);
		if tool.is_empty() || tool.contains(char::is_whitespace) {
			return None;
		}
		(None, format!("{tool}: {message}"))
	};
	Some(Diag { severity, code, message, path, line: l, col, ..Diag::default() })
}

/// Whether `line` holds only caret/tilde markers.
fn is_caret(line: &str) -> bool {
	let t = line.trim();
	t.contains('^') && t.chars().all(|c| matches!(c, '^' | '~' | ' '))
}

/// Reads a gcc-style diagnostic's source excerpt from `i` (gutter lines, or an
/// old-style source line with its caret line under it). Returns the index after
/// it.
fn gcc_body(lines: &[&str], mut i: usize, d: &mut Diag) -> usize {
	let mut snippet = Snippet::default();
	if let (Some(n), Some(&src), Some(&caret)) = (d.line, lines.get(i), lines.get(i + 1))
		&& gutter(src).is_none()
		&& is_caret(caret)
	{
		snippet.push(n, src);
		snippet.primary = true;
		i += 2;
	}
	let heading = format!("{}: {}", d.severity.label(), d.message);
	while let Some((n, content)) = lines.get(i).and_then(|l| gutter(l)) {
		if let Some(n) = n {
			snippet.push(n, content);
		} else {
			let t = content.trim_start();
			if let Some(label) = t.strip_prefix("`- ").or_else(|| t.strip_prefix("|- ")) {
				snippet.primary = true;
				if !label.starts_with(&heading) {
					add_note(d, label);
				}
			} else {
				snippet.primary |= t.contains('^');
			}
		}
		i += 1;
	}
	d.snippet = snippet.finish();
	i
}

/// A note-level diagnostic folded into the one before it.
fn note_of(d: &Diag) -> String {
	let mut s = format!("{}: {}", d.severity.label(), d.message);
	if let (Some(p), Some(l)) = (&d.path, d.line) {
		let _ = write!(s, " ({p}:{l})");
	}
	s
}

/// The diagnostics of `pieces`, first occurrence only (cargo repeats them per
/// target).
fn diags<'p>(pieces: &'p [Piece<'_>]) -> Vec<&'p Diag> {
	let mut seen = HashSet::new();
	pieces
		.iter()
		.filter_map(|p| match p {
			Piece::Diag(d) => Some(d),
			Piece::Line(_) => None,
		})
		.filter(|d| {
			seen.insert((
				d.severity.label(),
				d.code.clone(),
				d.message.clone(),
				d.path.clone(),
				d.line,
				d.col,
			))
		})
		.collect()
}

/// Error and warning counts.
fn tally(diags: &[&Diag]) -> (usize, usize) {
	let errors = diags
		.iter()
		.filter(|d| d.severity == Severity::Error)
		.count();
	let warnings = diags
		.iter()
		.filter(|d| d.severity == Severity::Warning)
		.count();
	(errors, warnings)
}

/// Error/warning count badges for a summary row, only when the diagnostics
/// fall into more than one group of [`diag_sections`]: a lone file section
/// carries its own counts, and a lone card speaks for itself.
fn count_badges(diags: &[&Diag]) -> Vec<Node> {
	if groups(diags) < 2 {
		return Vec::new();
	}
	let (errors, warnings) = tally(diags);
	let mut out = Vec::new();
	if errors > 0 {
		out.push(build::badge(stencil_i18n::tr!("counts.errors", count = errors), "error"));
	}
	if warnings > 0 {
		out.push(build::badge(stencil_i18n::tr!("counts.warnings", count = warnings), "warning"));
	}
	out
}

/// How many groups [`diag_sections`] draws: a section per file, a card per
/// unlocated diagnostic.
fn groups(diags: &[&Diag]) -> usize {
	let mut files = HashSet::new();
	diags
		.iter()
		.filter(|d| d.path.as_deref().is_none_or(|p| files.insert(p)))
		.count()
}

/// Diagnostic cards grouped into one section per file (keyed by path) with its
/// counts; unlocated ones stand alone.
fn diag_sections(diags: &[&Diag], cwd: Option<&Path>) -> Vec<Node> {
	let mut files: Vec<(Option<&str>, Vec<&Diag>)> = Vec::new();
	for &d in diags {
		let path = d.path.as_deref();
		match files.iter_mut().find(|(p, _)| *p == path) {
			Some((_, ds)) => ds.push(d),
			None => files.push((path, vec![d])),
		}
	}
	let mut out = Vec::new();
	let mut room = MAX_ROWS;
	for (path, ds) in &files {
		let card = |d: &&Diag| {
			if path.is_some() {
				build::file_diagnostic(d, cwd)
			} else {
				build::diagnostic(d, cwd)
			}
		};
		let cards: Vec<Node> = ds.iter().take(room).map(card).collect();
		if cards.is_empty() {
			break;
		}
		room -= cards.len();
		match path {
			Some(p) => {
				let (errors, warnings) = tally(ds);
				let mut parts = Vec::new();
				if errors > 0 {
					parts.push(stencil_i18n::tr!("counts.errors", count = errors));
				}
				if warnings > 0 {
					parts.push(stencil_i18n::tr!("counts.warnings", count = warnings));
				}
				if parts.is_empty() {
					parts.push(stencil_i18n::tr!("counts.notes", count = ds.len()));
				}
				let head =
					vec![build::path(*p, cwd), span(format!("  {}", parts.join(" · ")), "muted")];
				out.push(build::section(head, cards).key(*p));
			},
			None => out.extend(cards),
		}
	}
	if diags.len() > MAX_ROWS {
		out.push(build::overflow(diags.len() - MAX_ROWS));
	}
	out
}

/// Issue rows in output order. Open the first error with useful detail, not
/// every warning.
fn inline_diagnostics(diags: &[&Diag], cwd: Option<&Path>) -> impl Iterator<Item = Node> {
	let open = diags.iter().position(|d| {
		d.severity == Severity::Error
			&& (d.snippet.is_some() || !d.notes.is_empty() || !d.suggestions.is_empty())
	});
	diags
		.iter()
		.take(MAX_ROWS)
		.enumerate()
		.map(move |(i, d)| build::inline_diagnostic(d, cwd, open == Some(i)))
		.chain((diags.len() > MAX_ROWS).then(|| build::overflow(diags.len() - MAX_ROWS)))
}

/// Identifies build results that use the frameless status and issue layout.
fn build_result(nodes: Vec<Node>) -> Node {
	build::col(nodes).role("lens.build.result")
}

/// What cargo's own status lines said.
#[derive(Default)]
struct Cargo<'a> {
	/// Any status line at all.
	seen:      bool,
	/// Crates from `Compiling`/`Checking`/`Documenting`, in order.
	compiled:  Vec<&'a str>,
	/// The latest `Building [==>  ] n/m: current` line.
	building:  Option<(u32, u32, &'a str)>,
	/// `Finished` profile and duration.
	finished:  Option<(&'a str, &'a str)>,
	/// `cargo doc`'s generated entry page.
	generated: Option<&'a str>,
	/// `could not compile`.
	failed:    bool,
}

impl<'a> Cargo<'a> {
	fn read(pieces: &[Piece<'a>]) -> Self {
		let mut c = Self::default();
		for p in pieces {
			let &Piece::Line(line) = p else { continue };
			if line.starts_with("error: could not compile ")
				|| line.starts_with("error: aborting due to ")
			{
				c.failed = true;
				continue;
			}
			let Some((word, rest)) = verb(line) else {
				continue;
			};
			c.seen = true;
			match word {
				"Compiling" | "Checking" | "Documenting" => {
					c.compiled.push(rest.split(' ').next().unwrap_or(rest));
				},
				"Building" => c.building = building(rest).or(c.building),
				"Finished" => c.finished = Some(finished(rest)),
				"Generated" => c.generated = rest.split(' ').next(),
				_ => {},
			}
		}
		c
	}

	/// Progress while compiling: `n/m` and the current crates from the progress
	/// bar, else the crates so far.
	fn progress(&self) -> Node {
		if let Some((n, m, current)) = self.building {
			let mut label = vec![span(format!("{n}/{m}"), "num")];
			if !current.is_empty() {
				label.push(span(format!("  {current}"), "muted"));
			}
			build::progress((m > 0).then(|| f64::from(n) / f64::from(m)), label)
		} else {
			let mut label =
				vec![span(stencil_i18n::tr!("rust.compiled", count = self.compiled.len()), "num")];
			if let Some(last) = self.compiled.last() {
				label.push(span(format!("  {last}"), "muted"));
			}
			build::progress(None, label)
		}
	}

	/// Build metadata; the command's own status already reports a failed exit.
	/// A successful build before `cargo run` is distinct from the program's
	/// exit.
	fn summary(&self, exit: Option<i32>, ran: bool) -> Option<Node> {
		if !ran && exit != Some(0) && self.finished.is_none() {
			return None;
		}
		let mut detail = self.detail(ran);
		if self.finished.is_some() || ran {
			detail.insert(0, span(stencil_i18n::tr!("rust.done"), "muted"));
			if detail.len() > 1 {
				detail.insert(1, span(" · ", "muted"));
			}
		}
		(!detail.is_empty()).then(|| build::text(detail).role("lens.build.summary"))
	}

	/// Profile, cargo's duration (with `took`) and crate count as muted
	/// spans: `release profile · 4 compiled`.
	fn detail(&self, took: bool) -> Vec<Span> {
		let mut detail = Vec::new();
		if let Some((profile, t)) = self.finished {
			detail.push(span(profile, "code"));
			detail.push(span(stencil_i18n::tr!("rust.profile"), "muted"));
			if took && !t.is_empty() {
				detail.push(span(format!(" · {t}"), "muted"));
			}
		}
		if !self.compiled.is_empty() {
			let sep = if detail.is_empty() { "" } else { " · " };
			detail.push(span(
				stencil_i18n::tr!("rust.compiled_detail", separator = sep, count = self.compiled.len()),
				"muted",
			));
		}
		detail
	}

	/// Whether the run compiled anything (or got as far as `Finished`), so one
	/// row can stand for it.
	const fn built(&self) -> bool {
		self.finished.is_some() || self.building.is_some() || !self.compiled.is_empty()
	}

	/// One row standing for a whole cargo run inside a build runner's output
	/// (`build.make`): its state word, profile and crate count. `live` while
	/// it is the last thing a still-running command printed.
	fn item(&self, live: bool) -> Item {
		let (word, tone) = if self.failed {
			(stencil_i18n::tr!("rust.failed"), "error")
		} else if self.finished.is_some() {
			(stencil_i18n::tr!("rust.finished"), "success")
		} else if live {
			(stencil_i18n::tr!("rust.compiling"), "info")
		} else {
			(stencil_i18n::tr!("rust.compiled_label"), "muted")
		};
		Item {
			label: vec![span(word, &format!("strong {tone}"))],
			detail: self.detail(false),
			tone: Some(tone),
			..Item::default()
		}
	}
}

/// `[=====>   ] 11/12: lensok(bin)` → (11, 12, `lensok(bin)`).
fn building(rest: &str) -> Option<(u32, u32, &str)> {
	let after = rest.split_once("] ")?.1;
	let (counts, current) = after.split_once(": ").unwrap_or((after, ""));
	let (n, m) = counts.trim().split_once('/')?;
	Some((n.parse().ok()?, m.parse().ok()?, current.trim()))
}

/// ``` `dev` profile [unoptimized + debuginfo] target(s) in 1.80s``` → (`dev`,
/// `1.80s`).
fn finished(rest: &str) -> (&str, &str) {
	let profile = rest
		.split('`')
		.nth(1)
		.or_else(|| rest.split_whitespace().next())
		.unwrap_or("");
	let took = rest.rsplit_once(" in ").map_or_default(|(_, t)| t);
	(profile, took)
}

/// `rust.cargo` for build/check/clippy/doc.
fn cargo_view(lines: &[OutputLine], exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	cargo_build(&texts(lines), exit, ctx, None)
}

/// `rust.cargo` for `cargo run`: the build phase natively, the program's own
/// output after ``Running `…` `` as a plain terminal tail.
fn run_view(lines: &[OutputLine], exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let at = texts
		.iter()
		.position(|l| verb(l).is_some_and(|(w, r)| w == "Running" && r.starts_with('`')));
	match at {
		Some(at) => cargo_build(&texts[..at], exit, ctx, Some((texts[at], &texts[at + 1..]))),
		None => cargo_build(&texts, exit, ctx, None),
	}
}

fn cargo_build(
	lines: &[&str],
	exit: Option<i32>,
	ctx: &Ctx,
	tail: Option<(&str, &[&str])>,
) -> Option<Node> {
	let pieces = pieces(lines);
	let cargo = Cargo::read(&pieces);
	let diags = diags(&pieces);
	if !cargo.seen && diags.is_empty() && tail.is_none() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let mut c: Vec<_> = cargo.summary(exit, tail.is_some()).into_iter().collect();
	if exit.is_none() && cargo.finished.is_none() && tail.is_none() {
		c.push(cargo.progress());
	}
	c.extend(inline_diagnostics(&diags, cwd));
	if let Some(page) = cargo.generated {
		c.push(build::text(vec![
			span(stencil_i18n::tr!("rust.generated"), "muted"),
			build::path(page, cwd),
		]));
	}
	if let Some((running, out)) = tail {
		let program = running.split('`').nth(1).unwrap_or(running);
		c.push(build::rule(vec![
			span(stencil_i18n::tr!("rust.running"), "muted"),
			span(program, "code"),
		]));
		let hidden = out.len().saturating_sub(MAX_ROWS);
		if hidden > 0 {
			c.push(build::overflow(hidden));
		}
		if out.len() > hidden {
			c.push(build::ansi(out[hidden..].join("\n")).prop("follow", exit.is_none()));
		}
	}
	Some(build_result(c))
}

/// How a test ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
	Pass = 0,
	Fail = 1,
	Skip = 2,
}

/// One test row.
struct Case<'a> {
	name:    &'a str,
	outcome: Outcome,
	/// Duration, bench figures or skip reason.
	note:    &'a str,
}

/// A test binary (libtest/nextest) or class (`XCTest`) with its rows.
struct Suite<'a> {
	name:  String,
	cases: Vec<Case<'a>>,
}

/// A failed test with its captured output.
struct Failure<'a> {
	name:   &'a str,
	suite:  String,
	output: Vec<&'a str>,
}

/// A test run as read so far.
#[derive(Default)]
struct Run<'a> {
	suites:   Vec<Suite<'a>>,
	failures: Vec<Failure<'a>>,
	/// Passed/failed/skipped from the runner's own summary lines.
	counts:   Option<[u32; 3]>,
	took:     Option<String>,
}

impl<'a> Run<'a> {
	const fn is_empty(&self) -> bool {
		self.suites.is_empty() && self.failures.is_empty() && self.counts.is_none()
	}

	/// Adds a row unless `suite` already has `name`; whether it was new.
	fn case(&mut self, suite: &str, name: &'a str, outcome: Outcome, note: &'a str) -> bool {
		let i = self
			.suites
			.iter()
			.position(|s| s.name == suite)
			.unwrap_or_else(|| {
				self
					.suites
					.push(Suite { name: suite.to_owned(), cases: Vec::new() });
				self.suites.len() - 1
			});
		let cases = &mut self.suites[i].cases;
		if cases.iter().any(|c| c.name == name) {
			return false;
		}
		cases.push(Case { name, outcome, note });
		true
	}

	/// Passed/failed/skipped counted from the rows.
	fn rows(&self) -> [u32; 3] {
		let mut t = [0; 3];
		for c in self.suites.iter().flat_map(|s| &s.cases) {
			t[c.outcome as usize] += 1;
		}
		t
	}

	/// The runner's summary once it exited, else the rows seen so far.
	fn totals(&self, exit: Option<i32>) -> [u32; 3] {
		match (exit, self.counts) {
			(Some(_), Some(c)) => c,
			_ => self.rows(),
		}
	}

	/// The summary meter, failure cards and one collapsible section per suite
	/// (open when it failed).
	fn nodes(&self, exit: Option<i32>, cwd: Option<&Path>) -> Vec<Node> {
		let [passed, failed, skipped] = self.totals(exit);
		let mut out = vec![build::test_summary(passed, failed, skipped, self.took.as_deref())];
		out.extend(
			self
				.failures
				.iter()
				.take(MAX_ROWS)
				.map(|f| failure_card(f, cwd)),
		);
		let total: usize = self.suites.iter().map(|s| s.cases.len()).sum();
		let mut room = MAX_ROWS;
		for s in &self.suites {
			let items: Vec<Item> = s.cases.iter().take(room).map(case_item).collect();
			if items.is_empty() {
				break;
			}
			room -= items.len();
			let mut t = [0usize; 3];
			for c in &s.cases {
				t[c.outcome as usize] += 1;
			}
			let parts: Vec<String> = [(t[0], "passed"), (t[1], "failed"), (t[2], "skipped")]
				.into_iter()
				.filter(|(n, _)| *n > 0)
				.map(|(n, w)| format!("{n} {w}"))
				.collect();
			let head =
				vec![span(s.name.clone(), "strong"), span(format!("  {}", parts.join(" · ")), "muted")];
			let section = build::section(head, vec![build::list(items)]).key(s.name.clone());
			out.push(section.collapsed(t[1] == 0));
		}
		if total > MAX_ROWS {
			out.push(build::overflow(total - MAX_ROWS));
		}
		out
	}
}

/// A test row toned by its outcome.
fn case_item(c: &Case<'_>) -> Item {
	let (word, tone) = match c.outcome {
		Outcome::Pass => ("ok", "success"),
		Outcome::Fail => ("failed", "error"),
		Outcome::Skip => ("skipped", "muted"),
	};
	let detail = if c.note.is_empty() {
		Vec::new()
	} else {
		vec![span(c.note, "muted")]
	};
	Item {
		label: vec![span(c.name, "code")],
		detail,
		value: vec![span(word, tone)],
		tone: Some(tone),
		..Item::default()
	}
}

/// `lines` without leading and trailing blank lines.
fn trim_blank<'s, 'a>(lines: &'s [&'a str]) -> &'s [&'a str] {
	let start = lines
		.iter()
		.position(|l| !l.trim().is_empty())
		.unwrap_or(lines.len());
	let end = lines
		.iter()
		.rposition(|l| !l.trim().is_empty())
		.map_or(start, |e| e + 1);
	&lines[start..end]
}

/// A failed test as an error card: name, suite, the panic location, and its
/// output.
fn failure_card(f: &Failure<'_>, cwd: Option<&Path>) -> Node {
	let output = trim_blank(&f.output);
	let mut head = vec![span(f.name, "strong"), span(format!("  {}", f.suite), "muted")];
	let at = output.iter().find_map(|l| {
		let (path, line, _) = split_loc(l.split_once("panicked at ")?.1.trim_end_matches(':'));
		Some((path, line?))
	});
	if let Some((path, line)) = at {
		head.push(span("  ", ""));
		head.push(build::path(path, cwd));
		head.push(span(format!(":{line}"), "muted"));
	}
	let body = if output.is_empty() {
		Vec::new()
	} else {
		vec![build::ansi(output.join("\n"))]
	};
	build::card(head, body).tone("error")
}

/// `test path::name ... ok|FAILED|ignored[, reason]|bench: …`.
fn libtest_case(line: &str) -> Option<(&str, Outcome, &str)> {
	let (name, result) = line.strip_prefix("test ")?.split_once(" ... ")?;
	if let Some(b) = result.strip_prefix("bench:") {
		return Some((name, Outcome::Pass, b.trim()));
	}
	if let Some(reason) = result.strip_prefix("ignored") {
		return Some((name, Outcome::Skip, reason.trim_start_matches([',', ' '])));
	}
	let outcome = if result.starts_with("ok") {
		Outcome::Pass
	} else if result.starts_with("FAILED") {
		Outcome::Fail
	} else {
		return None;
	};
	Some((name, outcome, ""))
}

/// Adds the counts of a libtest `test result:` line to `sums`; returns its
/// duration in seconds.
fn libtest_result(rest: &str, sums: &mut [u32; 3]) -> f64 {
	let rest = rest.split_once(". ").map_or(rest, |(_, r)| r);
	let mut took = 0.0;
	for part in rest.split("; ") {
		if let Some(t) = part.strip_prefix("finished in ") {
			took = t.trim_end_matches('s').parse().unwrap_or(0.0);
			continue;
		}
		let Some((n, what)) = part.split_once(' ') else {
			continue;
		};
		let Ok(n) = n.parse::<u32>() else { continue };
		match what {
			"passed" => sums[0] += n,
			"failed" => sums[1] += n,
			"ignored" => sums[2] += n,
			_ => {},
		}
	}
	took
}

/// Reads libtest output: per-binary `Running`/`Doc-tests` sections, test rows,
/// `---- name stdout ----` failure blocks and `test result:` counts.
fn libtest<'a>(lines: &[&'a str], run: &mut Run<'a>) {
	#[derive(PartialEq, Eq)]
	enum Mode {
		Tests,
		Blocks,
		Output,
		Names,
	}
	let mut mode = Mode::Tests;
	let mut suite = String::from("tests");
	let mut sums = [0; 3];
	let mut took = 0.0;
	let mut results = false;
	for &line in lines {
		match verb(line) {
			Some(("Running", rest)) => {
				rest
					.split(" (")
					.next()
					.unwrap_or(rest)
					.clone_into(&mut suite);
				mode = Mode::Tests;
				continue;
			},
			Some(("Doc-tests", rest)) => {
				suite = stencil_i18n::tr!("rust.doc_tests", name = rest);
				mode = Mode::Tests;
				continue;
			},
			_ => {},
		}
		if let Some(rest) = line.strip_prefix("test result: ") {
			took += libtest_result(rest, &mut sums);
			results = true;
			mode = Mode::Tests;
			continue;
		}
		if line == "failures:" {
			mode = if mode == Mode::Tests {
				Mode::Blocks
			} else {
				Mode::Names
			};
			continue;
		}
		if matches!(mode, Mode::Blocks | Mode::Output)
			&& let Some(name) = line.strip_prefix("---- ").and_then(|r| {
				r.strip_suffix(" stdout ----")
					.or_else(|| r.strip_suffix(" stderr ----"))
			}) {
			run.failures
				.push(Failure { name, suite: suite.clone(), output: Vec::new() });
			mode = Mode::Output;
			continue;
		}
		match mode {
			Mode::Output => {
				if let Some(f) = run.failures.last_mut() {
					f.output.push(line);
				}
			},
			Mode::Names => {},
			Mode::Tests | Mode::Blocks => {
				if let Some((name, outcome, note)) = libtest_case(line) {
					run.case(&suite, name, outcome, note);
				}
			},
		}
	}
	if results {
		run.counts = Some(sums);
		run.took = Some(format!("{took:.2}s"));
	}
}

/// A nextest status word as an outcome; `None` for `START`, `SLOW`, `RETRY` and
/// the like.
fn nextest_outcome(word: &str) -> Option<Outcome> {
	match word {
		"PASS" | "LEAK" | "FLAKY" => Some(Outcome::Pass),
		"FAIL" | "LEAK-FAIL" | "TIMEOUT" | "ABORT" => Some(Outcome::Fail),
		"SKIP" => Some(Outcome::Skip),
		w if w.starts_with("SIG") && w.chars().all(|c| c.is_ascii_uppercase()) => Some(Outcome::Fail),
		_ => None,
	}
}

/// `[   0.007s] (1/4) lensfix tests::adds_small` → (`0.007s`, `lensfix`,
/// `tests::adds_small`).
fn nextest_case(rest: &str) -> Option<(&str, &str, &str)> {
	let (took, rest) = rest.strip_prefix('[')?.split_once(']')?;
	let mut rest = rest.trim_start();
	if rest.starts_with('(') {
		rest = rest.split_once(") ")?.1;
	}
	let (suite, name) = rest.split_once(' ')?;
	Some((took.trim(), suite, name.trim()))
}

/// `[   0.009s] 4 tests run: 2 passed, 2 failed, 1 skipped` → (duration,
/// counts).
fn nextest_summary(rest: &str) -> (&str, [u32; 3]) {
	let (took, rest) = rest
		.strip_prefix('[')
		.and_then(|r| r.split_once(']'))
		.map_or(("", rest), |(t, r)| (t.trim(), r));
	let mut c = [0; 3];
	for part in rest.split_once(": ").map_or(rest, |(_, r)| r).split(", ") {
		let mut w = part.split_whitespace();
		let (Some(n), Some(what)) = (w.next().and_then(|n| n.parse::<u32>().ok()), w.next()) else {
			continue;
		};
		match what {
			"passed" => c[0] += n,
			"failed" | "timed" => c[1] += n,
			"skipped" => c[2] += n,
			_ => {},
		}
	}
	(took, c)
}

/// Reads nextest output: status rows (the repeat after `Summary` deduplicated),
/// `stdout ───`/`--- STDOUT:` blocks under the latest failure, and the
/// `Summary` counts.
fn nextest<'a>(lines: &[&'a str], run: &mut Run<'a>) {
	let mut capture = false;
	for &line in lines {
		if let Some((word, rest)) = verb(line) {
			capture = false;
			if word == "Summary" {
				let (took, counts) = nextest_summary(rest);
				run.counts = Some(counts);
				run.took = (!took.is_empty()).then(|| took.to_owned());
			} else if let Some(outcome) = nextest_outcome(word)
				&& let Some((took, suite, name)) = nextest_case(rest)
				&& run.case(suite, name, outcome, took)
				&& outcome == Outcome::Fail
			{
				run.failures
					.push(Failure { name, suite: suite.to_owned(), output: Vec::new() });
			}
			continue;
		}
		let t = line.trim();
		if ["stdout ─", "stderr ─", "--- STDOUT:", "--- STDERR:"]
			.iter()
			.any(|h| t.starts_with(h))
		{
			capture = true;
			if let Some(f) = run.failures.last_mut() {
				f.output.push(t);
			}
			continue;
		}
		let rule = !t.is_empty() && t.chars().all(|c| c == '─');
		if capture
			&& !rule
			&& let Some(f) = run.failures.last_mut()
		{
			f.output.push(line.strip_prefix("    ").unwrap_or(line));
		}
	}
}

/// `rust.test`: cargo test / nextest with the build phase read like
/// `rust.cargo`.
fn test_view(lines: &[OutputLine], exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let split = texts
		.iter()
		.position(|l| verb(l).is_some_and(|(w, _)| matches!(w, "Running" | "Doc-tests" | "Starting")))
		.unwrap_or(texts.len());
	let (compile, tests) = texts.split_at(split);
	let pieces = pieces(compile);
	let cargo = Cargo::read(&pieces);
	let diags = diags(&pieces);
	let mut run = Run::default();
	if tests
		.first()
		.is_some_and(|l| verb(l).is_some_and(|(w, _)| w == "Starting"))
	{
		nextest(tests, &mut run);
	} else {
		libtest(tests, &mut run);
	}
	if !cargo.seen && diags.is_empty() && run.is_empty() {
		return None;
	}
	let cwd = ctx.cwd.as_deref();
	let mut c = Vec::new();
	if run.is_empty() {
		c.extend(cargo.summary(exit, false));
		if exit.is_none() && cargo.finished.is_none() {
			c.push(cargo.progress());
		}
		c.extend(inline_diagnostics(&diags, cwd));
	} else {
		let mut nodes = run.nodes(exit, cwd).into_iter();
		c.extend(nodes.next());
		c.extend(inline_diagnostics(&diags, cwd));
		c.extend(nodes);
	}
	Some(build_result(c))
}

/// Name and version of a `cargo tree` entry (`syn v2.0.119 (proc-macro)`);
/// `None` for feature lines (`serde feature "derive"`) and headers.
fn crate_id(label: &str) -> Option<(&str, &str)> {
	let mut words = label.split(' ');
	let name = words.next()?;
	let version = words.next()?;
	let numbered = version
		.strip_prefix('v')
		.is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit()));
	numbered.then_some((name, version))
}

/// `rust.tree`: `cargo tree` with each tree's root open (the package, or the
/// crates `-i`/`-d` invert) and every dependency closed under it, crate names
/// strong, versions/sources/`(*)` muted, `[build-dependencies]`-style
/// headers as groups; above it, the crate count, how many crates come in
/// more than one version, and cargo's warnings.
fn tree_view(lines: &[OutputLine], _exit: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut warnings = Vec::new();
	let mut crates: HashSet<(&str, &str)> = HashSet::new();
	let mut forest = Forest::default();
	let mut rows = 0;
	for t in texts(lines) {
		if t.starts_with("warning:") {
			warnings.push(t);
			continue;
		}
		if ["error:", "error[", "help:", "note:"]
			.iter()
			.any(|p| t.starts_with(p))
		{
			continue;
		}
		let Some(branch) = parse::branch(t) else {
			continue;
		};
		let label = branch.label();
		let group = matches!(branch, Branch::Group { .. });
		if !group && let Some(id) = crate_id(label) {
			crates.insert(id);
		}
		rows += 1;
		if rows > MAX_ROWS {
			continue;
		}
		let spans = match label.split_once(' ') {
			_ if group => vec![span(label, "muted")],
			Some((name, rest)) => vec![span(name, "strong"), span(format!(" {rest}"), "muted")],
			None => vec![span(label, "strong")],
		};
		forest.push(&branch, |depth| TreeNode {
			label: spans,
			open: depth == 0 || (group && depth == 1),
			..TreeNode::default()
		});
	}
	if crates.is_empty() {
		return None;
	}
	let mut versions: HashMap<&str, usize> = HashMap::new();
	for &(name, _) in &crates {
		*versions.entry(name).or_default() += 1;
	}
	let mut summary = vec![stencil_i18n::tr!("counts.crates", count = crates.len())];
	let several = versions.values().filter(|n| **n > 1).count();
	if several > 0 {
		summary.push(stencil_i18n::tr!("rust.with_more_than_one_version", several = several));
	}
	summary.extend(warnings.iter().map(|w| (*w).to_owned()));
	let mut c =
		vec![build::text(vec![span(summary.join(" · "), "muted")]), build::tree(forest.finish())];
	if rows > MAX_ROWS {
		c.push(build::overflow(rows - MAX_ROWS));
	}
	Some(build::col(c))
}

/// `rustc`/`clang`/`gcc`/`cc`/`swiftc`: inline compiler diagnostics.
fn diag_view(lines: &[OutputLine], _exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let pieces = pieces(&texts);
	let diags = diags(&pieces);
	if diags.is_empty() {
		return None;
	}
	Some(build_result(inline_diagnostics(&diags, ctx.cwd.as_deref()).collect()))
}

/// `[12/40] Building foo.o` (ninja, `SwiftPM`; spaces around `/` allowed) →
/// (12, 40, `Building foo.o`).
fn step_progress(t: &str) -> Option<(u32, u32, &str)> {
	let (counts, what) = t.strip_prefix('[')?.split_once(']')?;
	let (n, m) = counts.split_once('/')?;
	Some((n.trim().parse().ok()?, m.trim().parse().ok()?, what.trim()))
}

/// Compiler chatter that the diagnostic cards already say (`3 errors
/// generated.`, `In function 'main':`).
fn noise(t: &str) -> bool {
	(t.ends_with(" generated.") && (t.contains("error") || t.contains("warning")))
		|| t.starts_with("In file included from")
		|| t.ends_with("': In function")
		|| t.contains(": In function '")
		|| t.ends_with(": At top level:")
		|| t.starts_with("For more information about this error")
		|| t.starts_with("Some errors have detailed explanations")
		|| t.starts_with("[#")
		|| (t.starts_with("make") && t.contains(": Leaving directory"))
}

/// Whether `t` is an echoed tool invocation (`cc -c foo.c`, `/usr/bin/ar rcs
/// …`).
fn echo(t: &str) -> bool {
	let first = t.split_whitespace().next().unwrap_or("");
	let base = first.rsplit('/').next().unwrap_or(first);
	TOOLS.contains(&base) || compiler(base)
}

/// Just's recipe failure is a command result, not a compiler diagnostic.
fn just_failure(t: &str) -> Option<&str> {
	let text = t.strip_prefix("error: ")?;
	let (word, _) = text.split_once(" `")?;
	matches!(word, "Recipe" | "recipe").then_some(text)
}

/// Whether `t` is a build runner's failure line.
fn runner_error(t: &str) -> bool {
	(t.starts_with("make") && t.contains(": *** "))
		|| t.starts_with("FAILED: ")
		|| t.starts_with("ninja: build stopped")
}

/// Whether piece `p` belongs to a cargo run inside a build runner's output:
/// cargo's status lines (up to a `Running` that hands over to a program), its
/// summary trailers, the diagnostics it printed, blank lines.
fn cargo_part(p: &Piece<'_>) -> bool {
	match *p {
		Piece::Diag(_) => true,
		Piece::Line(line) => {
			let t = line.trim();
			t.is_empty()
				|| noise(t)
				|| (trailer(t) && just_failure(t).is_none())
				|| verb(line).is_some_and(|(w, _)| !matches!(w, "Running" | "Doc-tests"))
		},
	}
}

/// Output rows a `build.make` view shows open under diagnostics; more fold
/// into a collapsed Output section.
const OPEN_STEPS: usize = 10;

/// `build.make`: inline diagnostics, live progress and build steps. A failed
/// Cargo run leaves its diagnostics and the command's exit rather than a second
/// failed status. Declines output with no build structure.
fn make_view(lines: &[OutputLine], exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let pieces = pieces(&texts);
	let diags = diags(&pieces);
	let mut steps = Vec::new();
	let mut progress = None;
	let mut compiling = None;
	let mut structured = !diags.is_empty();
	let mut i = 0;
	while let Some(p) = pieces.get(i) {
		i += 1;
		let &Piece::Line(line) = p else { continue };
		let t = line.trim();
		if t.is_empty() || noise(t) {
			continue;
		}
		if cargo_part(p) && verb(line).is_some() {
			let end = (i..pieces.len())
				.find(|&j| !cargo_part(&pieces[j]))
				.unwrap_or(pieces.len());
			let cargo = Cargo::read(&pieces[i - 1..end]);
			if cargo.built() {
				let live = exit.is_none() && end == pieces.len() && cargo.finished.is_none();
				if !cargo.failed || exit.is_none_or(|status| status == 0) {
					steps.push(cargo.item(live));
				}
				compiling = live.then_some(cargo);
				structured = true;
				i = end;
				continue;
			}
		}
		let item = if let Some((n, m, what)) = step_progress(t) {
			progress = Some((n, m, what));
			structured = true;
			let s = if echo(what) { "code" } else { "" };
			Item {
				label: vec![span(what, s)],
				value: vec![span(format!("{n}/{m}"), "num")],
				..Item::default()
			}
		} else if let Some(failure) = just_failure(t) {
			structured = true;
			let text = failure
				.rsplit_once(" with exit code ")
				.filter(|(_, code)| exit.is_some_and(|exit| code.parse::<i32>() == Ok(exit)))
				.map_or(failure, |(message, _)| message);
			Item { label: vec![span(text, "muted")], ..Item::default() }
		} else if runner_error(t) {
			structured = true;
			Item { label: vec![span(t, "error")], tone: Some("error"), ..Item::default() }
		} else if (t.starts_with("make")
			&& (t.contains(": Entering directory") || t.contains("Nothing to be done")))
			|| t.ends_with(" is up to date.")
			|| t == "ninja: no work to do."
		{
			structured = true;
			Item { label: vec![span(t, "muted")], tone: Some("info"), ..Item::default() }
		} else if let Some((word, rest)) = verb(line) {
			structured = true;
			let label = vec![span(word, "strong"), span(format!(" {rest}"), "muted")];
			Item { label, tone: Some("muted"), ..Item::default() }
		} else if echo(t) {
			structured = true;
			Item { label: vec![span(t, "code")], tone: Some("muted"), ..Item::default() }
		} else {
			Item { label: vec![span(t, "")], ..Item::default() }
		};
		steps.push(item);
	}
	if !structured {
		return None;
	}
	let mut c = Vec::new();
	if let Some(cargo) = compiling {
		c.push(cargo.progress());
	} else if exit.is_none()
		&& let Some((n, m, what)) = progress
	{
		let label = vec![span(format!("{n}/{m}"), "num"), span(format!("  {what}"), "muted")];
		c.push(build::progress((m > 0).then(|| f64::from(n) / f64::from(m)), label));
	}
	c.extend(inline_diagnostics(&diags, ctx.cwd.as_deref()));
	if !steps.is_empty() {
		let total = steps.len();
		let rows = build::list(steps.into_iter().take(MAX_ROWS).collect()).role("output");
		let mut body = vec![rows];
		if total > MAX_ROWS {
			body.push(build::overflow(total - MAX_ROWS));
		}
		if diags.is_empty() || total <= OPEN_STEPS {
			c.extend(body);
		} else {
			let head = vec![
				span(stencil_i18n::tr!("rust.output"), "strong"),
				span(format!("  {total}"), "muted"),
			];
			c.push(build::section(head, body).key("output").collapsed(true));
		}
	}
	Some(build_result(c))
}

/// `just --list`: recipes (name bold, parameters muted, doc comment as detail)
/// grouped by `[group]`.
fn just_list_view(lines: &[OutputLine], _exit: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut groups: Vec<(Option<&str>, Vec<Item>)> = vec![(None, Vec::new())];
	let mut doc: Vec<&str> = Vec::new();
	for l in lines {
		let line = l.text.as_str();
		if !line.starts_with(' ') {
			continue;
		}
		let t = line.trim();
		if let Some(g) = t.strip_circumfix('[', ']') {
			groups.push((Some(g), Vec::new()));
			doc.clear();
			continue;
		}
		if let Some(d) = t.strip_prefix("# ") {
			doc.push(d);
			continue;
		}
		let (sig, comment) = t
			.split_once(" # ")
			.map_or((t, None), |(s, c)| (s.trim_end(), Some(c.trim())));
		let (name, params) = sig
			.split_once(' ')
			.map_or((sig, ""), |(n, p)| (n, p.trim()));
		let mut label = vec![span(name, "strong")];
		if !params.is_empty() {
			label.push(span(format!(" {params}"), "muted"));
		}
		doc.extend(comment);
		let detail = if doc.is_empty() {
			Vec::new()
		} else {
			vec![span(doc.join(" "), "")]
		};
		doc.clear();
		if let Some((_, items)) = groups.last_mut() {
			items.push(Item { label, detail, ..Item::default() });
		}
	}
	if groups.iter().all(|(_, items)| items.is_empty()) {
		return None;
	}
	let mut c = Vec::new();
	for (group, items) in groups {
		if items.is_empty() {
			continue;
		}
		match group {
			None => c.push(build::list(items)),
			Some(g) => {
				let head = vec![span(g, "strong"), span(format!("  {}", items.len()), "muted")];
				c.push(build::section(head, vec![build::list(items)]).key(g));
			},
		}
	}
	Some(build::col(c))
}

/// Reads an `XCTest` line (`Test Case '-[Mod.Class testA]' passed (0.001
/// seconds).`, `Executed N tests, …`).
fn xctest<'a>(t: &'a str, run: &mut Run<'a>) -> Option<()> {
	if let Some(rest) = t.strip_prefix("Executed ") {
		let (n, rest) = rest.split_once(' ')?;
		let total: u32 = n.parse().ok()?;
		let before = |word: &str| {
			rest
				.find(word)
				.and_then(|at| rest[..at].split_whitespace().last())
				.and_then(|n| n.parse::<u32>().ok())
		};
		let failed = before(" failure").unwrap_or(0);
		let skipped = before(" test skipped")
			.or_else(|| before(" tests skipped"))
			.unwrap_or(0);
		run.counts = Some([total.saturating_sub(failed + skipped), failed, skipped]);
		if let Some((_, r)) = rest.split_once(" in ") {
			let secs = r.split_whitespace().next().unwrap_or(r);
			run.took = Some(format!("{secs}s"));
		}
		return Some(());
	}
	if t.starts_with("Test Suite '") {
		return Some(());
	}
	let (name, rest) = t.strip_prefix("Test Case '")?.split_once("' ")?;
	let outcome = if rest.starts_with("passed") {
		Outcome::Pass
	} else if rest.starts_with("failed") {
		Outcome::Fail
	} else if rest.starts_with("skipped") {
		Outcome::Skip
	} else {
		return Some(());
	};
	let took = rest
		.split_once('(')
		.and_then(|(_, r)| r.split_once(')'))
		.map_or_default(|(d, _)| d);
	let bare = name.strip_circumfix("-[", ']');
	let (class, test) = match bare {
		Some(n) => n.split_once(' ')?,
		None => name.rsplit_once('.')?,
	};
	run.case(class, test, outcome, took);
	Some(())
}

/// Reads a swift-testing line (`✔ Test adds() passed after 0.001 seconds.`, `✘
/// Test run with 3 tests …`); `issue` tracks whether `↳` detail lines belong to
/// the latest recorded issue.
fn swift_testing<'a>(t: &'a str, run: &mut Run<'a>, issue: &mut bool) -> Option<()> {
	let (mark, rest) = t.split_once(' ')?;
	if mark == "↳" {
		if *issue && let Some(f) = run.failures.last_mut() {
			f.output.push(rest);
		}
		return Some(());
	}
	*issue = false;
	let rest = rest.strip_prefix("Test ")?;
	if let Some(r) = rest.strip_prefix("run with ") {
		if let Some((_, after)) = r.split_once(" after ") {
			let secs = after.split_whitespace().next().unwrap_or(after);
			run.took = Some(format!("{secs}s"));
		}
		return Some(());
	}
	const SUITE: &str = "Swift Testing";
	if let Some((name, r)) = rest.split_once(" recorded an issue") {
		if run.failures.last().is_none_or(|f| f.name != name) {
			run.failures
				.push(Failure { name, suite: SUITE.to_owned(), output: Vec::new() });
		}
		if let Some(f) = run.failures.last_mut() {
			f.output.push(r.trim_start_matches(" at "));
		}
		*issue = true;
		return Some(());
	}
	let (name, outcome, note) = if let Some((name, r)) = rest.split_once(" passed after ") {
		(name, Outcome::Pass, r)
	} else if let Some((name, r)) = rest.split_once(" failed after ") {
		(name, Outcome::Fail, r)
	} else if let Some((name, r)) = rest.split_once(" skipped") {
		(name, Outcome::Skip, r.trim_start_matches([':', ' ']))
	} else {
		return Some(());
	};
	let note = note.trim_end_matches('.');
	run.case(SUITE, name, outcome, note);
	Some(())
}

/// `build.swift`: `swift build`/`swift test`/`xcodebuild` as a state row,
/// progress, diagnostics, and the XCTest/swift-testing summary with failures
/// and per-class sections.
fn swift_view(lines: &[OutputLine], exit: Option<i32>, ctx: &Ctx) -> Option<Node> {
	let texts = texts(lines);
	let pieces = pieces(&texts);
	let diags = diags(&pieces);
	let mut run = Run::default();
	let mut progress = None;
	let mut outcome: Option<(std::borrow::Cow<'_, str>, &str)> = None;
	let mut took: Option<&str> = None;
	let mut issue = false;
	for p in &pieces {
		let &Piece::Line(line) = p else { continue };
		let t = line.trim();
		if let Some(pr) = step_progress(t) {
			progress = Some(pr);
		} else if let Some(r) = t.strip_prefix("Build complete!") {
			took = r.trim().strip_circumfix('(', ')');
			outcome = Some((stencil_i18n::tr!("rust.build_complete"), "success"));
		} else if let Some(r) = t.strip_circumfix("** ", " **") {
			outcome = Some((
				r.into(),
				if r.ends_with("SUCCEEDED") {
					"success"
				} else {
					"error"
				},
			));
		} else if xctest(t, &mut run).is_none() {
			swift_testing(t, &mut run, &mut issue);
		}
	}
	if diags.is_empty() && run.is_empty() && progress.is_none() && outcome.is_none() {
		return None;
	}
	let (errors, _) = tally(&diags);
	let has_outcome = outcome.is_some();
	let (state, tone) = match outcome {
		Some(o) => o,
		None if errors > 0 || exit.is_some_and(|s| s != 0) => {
			(stencil_i18n::tr!("rust.failed"), "error")
		},
		None if exit.is_some() => (stencil_i18n::tr!("rust.done"), "success"),
		None => (stencil_i18n::tr!("rust.building"), "pending"),
	};
	let mut head = vec![build::badge(state, tone)];
	if let Some(took) = took {
		head.push(build::text(vec![span(took, "muted")]));
	}
	head.extend(count_badges(&diags));
	let mut c = vec![build::row(head)];
	if exit.is_none()
		&& run.is_empty()
		&& !has_outcome
		&& let Some((n, m, what)) = progress
	{
		let mut label = vec![span(format!("{n}/{m}"), "num")];
		if !what.is_empty() {
			label.push(span(format!("  {what}"), "muted"));
		}
		c.push(build::progress((m > 0).then(|| f64::from(n) / f64::from(m)), label));
	}
	let cwd = ctx.cwd.as_deref();
	if run.is_empty() {
		c.extend(diag_sections(&diags, cwd));
	} else {
		let mut nodes = run.nodes(exit, cwd).into_iter();
		c.extend(nodes.next());
		c.extend(diag_sections(&diags, cwd));
		c.extend(nodes);
	}
	Some(build::col(c))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::testing::{find, lines, recognize, view};

	fn ctx() -> Ctx {
		Ctx { cwd: Some("/tmp/lensfix".into()), ..Ctx::default() }
	}

	fn read(ansi: &str) -> Vec<Diag> {
		let lines = lines(ansi);
		let texts = texts(&lines);
		diags(&pieces(&texts)).into_iter().cloned().collect()
	}

	fn keys<'a>(node: &'a Node, kind: &str) -> Vec<&'a str> {
		find(node, kind)
			.iter()
			.filter_map(|n| n["p"]["key"].as_str())
			.collect()
	}

	#[test]
	fn recognizes_build_runs_and_declines_machine_output() {
		assert_eq!(recognize("cargo build").as_deref(), Some("rust.cargo"));
		assert_eq!(recognize("cango +nightly c -p stencil-color").as_deref(), Some("rust.cargo"));
		assert_eq!(recognize("cargo run -- --help").as_deref(), Some("rust.cargo"));
		assert_eq!(recognize("cargo t -p foo").as_deref(), Some("rust.test"));
		assert_eq!(recognize("cargo nextest run --no-fail-fast").as_deref(), Some("rust.test"));
		assert_eq!(recognize("cargo build --message-format=json").as_deref(), None);
		assert_eq!(
			recognize("cargo check --message-format json-diagnostic-rendered-ansi").as_deref(),
			None
		);
		assert_eq!(recognize("cargo nextest list").as_deref(), None);
		assert_eq!(recognize("gcc-13 -Wall -shared -o x.so x.c").as_deref(), Some("build.diag"));
		assert_eq!(recognize("rustc --print cfg").as_deref(), None);
		assert_eq!(recognize("just -l").as_deref(), Some("build.make"));
		assert_eq!(recognize("cmake --build build").as_deref(), Some("build.make"));
		assert_eq!(recognize("cmake -S . -B build").as_deref(), None);
		assert_eq!(recognize("swift test").as_deref(), Some("build.swift"));
		assert_eq!(recognize("swift package init").as_deref(), None);
		assert_eq!(recognize("xcodebuild -list").as_deref(), None);
	}

	#[test]
	fn rustc_diagnostics_keep_snippets_labels_and_sub_diagnostics() {
		let diags = read(include_str!("../tests/fixtures/rust/cargo_build_multi.txt"));
		assert_eq!(diags.len(), 4);
		let moved = diags
			.iter()
			.find(|d| d.code.as_deref() == Some("E0382"))
			.unwrap();
		assert_eq!(moved.severity, Severity::Error);
		assert_eq!(
			(moved.path.as_deref(), moved.line, moved.col),
			(Some("src/main.rs"), Some(11), Some(17))
		);
		let (start, code) = moved.snippet.as_ref().unwrap();
		assert_eq!(*start, 9);
		assert_eq!(code.lines().collect::<Vec<_>>(), [
			"    let name = String::from(\"x\");",
			"    takes(name);",
			"    println!(\"{}\", name);"
		]);
		assert!(
			moved
				.notes
				.iter()
				.any(|n| n == "value borrowed here after move")
		);
		assert!(
			moved
				.notes
				.iter()
				.any(|n| n.starts_with("note: consider changing") && n.ends_with("(src/main.rs:15)"))
		);
		let (message, start, code) = &moved.suggestions[0];
		assert!(message.starts_with("help: consider cloning"));
		assert_eq!((*start, code.trim()), (10, "takes(name.clone());"));
		assert!(
			!moved
				.notes
				.iter()
				.any(|n| n.starts_with("help: consider cloning")),
			"suggestions aren't notes too"
		);
		assert!(
			!moved
				.notes
				.iter()
				.any(|n| n.contains("this parameter takes ownership")),
			"sub-diagnostic labels stay out"
		);

		let mutable = diags
			.iter()
			.find(|d| d.message == "variable does not need to be mutable")
			.unwrap();
		assert_eq!(mutable.code.as_deref(), Some("unused_mut"));
		assert_eq!(mutable.notes, ["help: remove this `mut`"]);
		assert_eq!(mutable.snippet, Some((3, "    let mut y = 4;".to_owned())));
	}

	#[test]
	fn cargo_opens_the_first_error_and_keeps_each_source_link() {
		let v = view(
			collect("rust.cargo", cargo_view, ctx()),
			include_str!("../tests/fixtures/rust/cargo_build_multi.txt"),
			101,
		)
		.unwrap();
		let issues = find(&v, "card");
		let open: Vec<_> = issues
			.iter()
			.filter(|n| n["p"]["collapsed"] == false)
			.collect();
		assert_eq!(open.len(), 1);
		assert_eq!(open[0]["p"]["meta"][0]["href"], "file:///tmp/lensfix/src/main.rs#L11C17");
		assert_eq!(issues.len(), 4);
		assert!(issues.iter().all(|n| n["p"]["meta"][0]["href"].is_string()));
		assert!(find(&v, "progress").is_empty());
		assert!(find(&v, "badge").is_empty(), "the command reports its own outcome");
	}

	#[test]
	fn cargo_labels_on_their_own_line_become_notes() {
		let diags = read(include_str!("../tests/fixtures/rust/cargo_build_errors.txt"));
		assert_eq!(diags.len(), 1);
		assert_eq!(diags[0].notes, ["expected `i32`, found `&str`", "expected due to this"]);
	}

	#[test]
	fn cargo_progress_shows_the_resolved_bar_until_finished() {
		let fixture = include_str!("../tests/fixtures/rust/cargo_check_progress.txt");
		let running = &fixture[..fixture.rfind("\x1b[K").unwrap()];
		let lines = lines(running);
		let texts = texts(&lines);
		let cargo = Cargo::read(&pieces(&texts));
		assert_eq!(cargo.building, Some((11, 12, "lensok(bin)")));
		assert_eq!(cargo.compiled, ["serde_core", "zmij", "serde_json", "itoa", "memchr", "lensok"]);
		let live = cargo_view(&lines, None, &ctx()).unwrap();
		let bar = find(&live, "progress");
		assert_eq!(bar.len(), 1);
		assert!((bar[0]["p"]["value"].as_f64().unwrap() - 11.0 / 12.0).abs() < 1e-9);

		let done = view(collect("rust.cargo", cargo_view, ctx()), fixture, 0).unwrap();
		assert!(find(&done, "progress").is_empty());
		assert_eq!(find(&done, "card")[0]["p"]["meta"][0]["t"], "Cargo.toml:7:1");
	}

	#[test]
	fn cargo_run_keeps_program_output_out_of_the_parser() {
		let v = view(
			collect("rust.cargo", run_view, ctx()),
			include_str!("../tests/fixtures/rust/cargo_run.txt"),
			0,
		)
		.unwrap();
		let tail = find(&v, "ansi");
		assert_eq!(tail.len(), 1);
		assert_eq!(tail[0]["p"]["text"], "hello from lensfix\nsum is 5");
		assert!(find(&v, "card").is_empty());
	}

	#[test]
	fn libtest_counts_failures_and_binaries() {
		let fixture = include_str!("../tests/fixtures/rust/cargo_test_failed.txt");
		let lines = lines(fixture);
		let texts = texts(&lines);
		let at = texts
			.iter()
			.position(|l| verb(l).is_some_and(|(w, _)| w == "Running"))
			.unwrap();
		let mut run = Run::default();
		libtest(&texts[at..], &mut run);
		assert_eq!(run.counts, Some([3, 3, 1]));
		assert_eq!(run.rows(), [3, 3, 1]);
		let suites: Vec<&str> = run.suites.iter().map(|s| s.name.as_str()).collect();
		assert_eq!(suites, ["unittests src/lib.rs", "tests/api.rs", "Doc-tests lensfix"]);
		let failed: Vec<&str> = run.failures.iter().map(|f| f.name).collect();
		assert_eq!(failed, [
			"tests::overflow_panics",
			"tests::adds_negative",
			"src/lib.rs - add (line 7)"
		]);
		assert!(run.failures[1].output.contains(&"checking negatives"));
		assert!(
			!run.failures[1]
				.output
				.iter()
				.any(|l| l.contains("tests::overflow_panics"))
		);

		let v = view(collect("rust.test", test_view, ctx()), fixture, 101).unwrap();
		assert_eq!(find(&v, "card").len(), 3);
		let sections = find(&v, "section");
		let collapsed: Vec<bool> = sections
			.iter()
			.map(|s| s["p"]["collapsed"].as_bool().unwrap())
			.collect();
		assert_eq!(collapsed, [false, true, false]);
	}

	#[test]
	fn nextest_reads_summary_and_output_blocks_once() {
		let fixture = include_str!("../tests/fixtures/rust/nextest_failed.txt");
		let lines = lines(fixture);
		let texts = texts(&lines);
		let at = texts
			.iter()
			.position(|l| verb(l).is_some_and(|(w, _)| w == "Starting"))
			.unwrap();
		let mut run = Run::default();
		nextest(&texts[at..], &mut run);
		assert_eq!(run.counts, Some([2, 2, 1]));
		assert_eq!(run.took.as_deref(), Some("0.009s"));
		assert_eq!(run.rows(), [2, 2, 0]);
		assert_eq!(run.failures.len(), 2);
		assert!(run.failures[0].output.contains(&"boom at the edge"));
		assert!(!run.failures[1].output.iter().any(|l| l.starts_with('─')));
		assert_eq!(
			keys(&view(collect("rust.test", test_view, ctx()), fixture, 100).unwrap(), "section"),
			["lensfix::api", "lensfix"]
		);
	}

	#[test]
	fn clang_diagnostics_carry_flags_and_gutter_snippets() {
		let diags = read(include_str!("../tests/fixtures/rust/clang_errors.txt"));
		assert_eq!(diags.len(), 4);
		assert_eq!(diags[0].severity, Severity::Warning);
		assert_eq!(diags[0].code.as_deref(), Some("-Wunused-variable"));
		assert_eq!(diags[0].message, "unused variable 'spare'");
		assert_eq!((diags[0].line, diags[0].col), (Some(4), Some(6)));
		assert_eq!(
			diags[3].snippet.as_ref().map(|(s, c)| (*s, c.trim())),
			Some((11, "return helper(count)"))
		);
		assert!(diags[3].notes.is_empty(), "fix-it lines aren't labels");
	}

	#[test]
	fn swift_labels_repeating_the_message_are_dropped() {
		let diags = read(include_str!("../tests/fixtures/rust/swiftc_errors.txt"));
		assert_eq!(diags.len(), 1);
		assert_eq!(
			diags[0]
				.snippet
				.as_ref()
				.map(|(s, c)| (*s, c.lines().count())),
			Some((1, 3))
		);
		assert!(diags[0].notes.is_empty());
	}

	#[test]
	fn make_and_ninja_lift_diagnostics_out_of_the_steps() {
		let v = view(
			collect("build.make", make_view, ctx()),
			include_str!("../tests/fixtures/rust/make_errors.txt"),
			2,
		)
		.unwrap();
		assert_eq!(find(&v, "card")[0]["p"]["meta"][0]["t"], "broken.c:4:6");
		let steps: Vec<&Node> = find(&v, "item");
		assert_eq!(steps.len(), 2);
		assert_eq!(steps[1]["p"]["tone"], "error");

		let fixture = include_str!("../tests/fixtures/rust/ninja_errors.txt");
		let lines = lines(fixture);
		let texts = texts(&lines);
		let running = make_view(
			&lines[..=texts.iter().position(|l| l.starts_with("[2/2]")).unwrap()],
			None,
			&ctx(),
		)
		.unwrap();
		assert_eq!(find(&running, "progress")[0]["p"]["value"], 1.0);
		let done = view(collect("build.make", make_view, ctx()), fixture, 1).unwrap();
		let tones: Vec<&str> = find(&done, "item")
			.iter()
			.filter_map(|i| i["p"]["tone"].as_str())
			.collect();
		assert_eq!(tones, ["error", "muted", "error"]);
	}

	/// The text of an item's `label` or `detail` spans.
	fn spans(item: &Node, prop: &str) -> String {
		item["p"][prop]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|s| s["t"].as_str())
			.collect()
	}

	#[test]
	fn just_folds_a_cargo_build_into_one_row_and_keeps_the_output_open() {
		let fixture = include_str!("../tests/fixtures/rust/just_install.txt");
		let diags = read(fixture);
		assert_eq!(diags.len(), 1);
		assert_eq!(diags[0].message, "nix v0.28.0 contains code a future Rust will reject");
		assert_eq!(diags[0].notes, ["details: `cargo report future-incompatibilities --id 1`"]);

		let done = view(collect("build.make", make_view, ctx()), fixture, 0).unwrap();
		assert_eq!(find(&done, "card")[0]["p"]["collapsed"], true, "the warning is collapsed");
		let items = find(&done, "item");
		let labels: Vec<String> = items.iter().map(|i| spans(i, "label")).collect();
		assert_eq!(labels, [
			"Finished",
			"tern: wrote /var/folders/06/v170cl6d5gjftkvfr7hzxynw0000gn/T/tmp.Xk2vQ1/Tern.app \
			 (so.stencil.tern 0.1.0)",
			"/var/folders/06/v170cl6d5gjftkvfr7hzxynw0000gn/T/tmp.Xk2vQ1/Tern.app: replacing \
			 existing signature",
			"installed /Applications/Tern.app",
		]);
		assert_eq!(spans(items[0], "detail"), "release profile · 4 compiled");

		let lines = lines(fixture);
		let running = make_view(&lines[..3], None, &ctx()).unwrap();
		assert_eq!(find(&running, "progress").len(), 1);
		assert_eq!(spans(find(&running, "item")[0], "label"), "Compiling");
	}

	#[test]
	fn just_recipe_failures_are_reported_as_results_not_extra_issues() {
		for word in ["Recipe", "recipe"] {
			let output = format!(
				"{}\nerror: {word} `install` failed on line 3 with exit code 101\n",
				include_str!("../tests/fixtures/rust/cargo_build_errors.txt")
			);
			let v = view(collect("build.make", make_view, ctx()), &output, 101).unwrap();
			assert_eq!(find(&v, "card").len(), 1, "{word} is not a second issue");
			let labels: Vec<_> = find(&v, "item").iter().map(|n| spans(n, "label")).collect();
			assert_eq!(labels, [format!("{word} `install` failed on line 3")]);
		}
	}

	#[test]
	fn plain_output_under_make_stays_in_the_grid() {
		assert!(view(collect("build.make", make_view, ctx()), "hello\nworld\n", 0).is_none());
	}

	#[test]
	fn just_list_groups_recipes_with_their_docs() {
		let v = view(
			collect("build.make", just_list_view, ctx()),
			include_str!("../tests/fixtures/rust/just_list.txt"),
			0,
		)
		.unwrap();
		let lists = find(&v, "list");
		let first = &find(lists[0], "item")[0]["p"];
		assert_eq!(first["label"][0]["t"], "default");
		assert_eq!(first["detail"][0]["t"], "List available recipes.");
		let groups = keys(&v, "section");
		assert_eq!(groups.first(), Some(&"build & check"));
		assert!(groups.contains(&"demo"));
		let demo = find(&v, "section")
			.into_iter()
			.find(|s| s["p"]["key"] == "demo")
			.unwrap();
		let shots = find(demo, "item")
			.into_iter()
			.find(|i| i["p"]["label"][0]["t"] == "demo-shots")
			.unwrap();
		assert_eq!(
			shots["p"]["label"][1]["t"],
			" dir=invocation_directory() out=\"target/shots/demo\""
		);
		assert!(
			shots["p"]["detail"][0]["t"]
				.as_str()
				.unwrap()
				.starts_with("light and -dark)")
		);
	}

	#[test]
	fn swift_test_reads_swift_testing_and_linker_warnings() {
		let v = view(
			collect("build.swift", swift_view, ctx()),
			include_str!("../tests/fixtures/rust/swift_test.txt"),
			1,
		)
		.unwrap();
		let badges: Vec<&str> = find(&v, "badge")
			.iter()
			.filter_map(|b| b["p"]["text"].as_str())
			.collect();
		assert_eq!(badges, ["Build complete", "4 warnings"]);
		let failure = find(&v, "card")
			.into_iter()
			.find(|c| c["p"]["tone"] == "error")
			.unwrap();
		assert_eq!(failure["p"]["head"][0]["t"], "broken()");
		assert!(
			find(failure, "ansi")[0]["p"]["text"]
				.as_str()
				.unwrap()
				.contains("add(1, 1) → 2")
		);

		let failed = view(
			collect("build.swift", swift_view, ctx()),
			include_str!("../tests/fixtures/rust/swift_build_failed.txt"),
			1,
		)
		.unwrap();
		let badges: Vec<&str> = find(&failed, "badge")
			.iter()
			.filter_map(|b| b["p"]["text"].as_str())
			.collect();
		assert_eq!(badges, ["Failed", "2 errors", "2 warnings"]);
	}

	/// `cargo tree` fixture `name` through `rust.tree`.
	fn tree(name: &str) -> Node {
		let ansi = match name {
			"full" => include_str!("../tests/fixtures/rust/cargo_tree.txt"),
			"ascii" => include_str!("../tests/fixtures/rust/cargo_tree_ascii.txt"),
			"multi" => include_str!("../tests/fixtures/rust/cargo_tree_multi.txt"),
			"duplicates" => include_str!("../tests/fixtures/rust/cargo_tree_duplicates.txt"),
			"invert" => include_str!("../tests/fixtures/rust/cargo_tree_invert.txt"),
			"features" => include_str!("../tests/fixtures/rust/cargo_tree_features.txt"),
			_ => unreachable!("no fixture {name}"),
		};
		view(collect("rust.tree", tree_view, ctx()), ansi, 0).expect("a tree")
	}

	/// Plain text of `spans`.
	fn plain(spans: &Node) -> String {
		spans
			.as_array()
			.map_or_default(|a| a.iter().filter_map(|s| s["t"].as_str()).collect())
	}

	/// Plain text of a tree node's label.
	fn label(node: &Node) -> String {
		plain(&node["label"])
	}

	/// The top-level nodes of `view`'s tree.
	fn roots(view: &Node) -> Vec<Node> {
		find(view, "tree")[0]["p"]["nodes"]
			.as_array()
			.expect("nodes")
			.clone()
	}

	/// The child of `node` whose label starts with `prefix`.
	fn child<'a>(node: &'a Node, prefix: &str) -> &'a Node {
		node["children"]
			.as_array()
			.and_then(|c| c.iter().find(|n| label(n).starts_with(prefix)))
			.unwrap_or_else(|| panic!("no child {prefix} under {}", label(node)))
	}

	/// Labels of `node`'s children.
	fn children(node: &Node) -> Vec<String> {
		node["children"]
			.as_array()
			.map_or_default(|c| c.iter().map(label).collect())
	}

	/// Plain text of every text line in `view`.
	fn lines_of(view: &Node) -> Vec<String> {
		find(view, "text")
			.iter()
			.map(|t| plain(&t["p"]["spans"]))
			.collect()
	}

	/// The muted summary line above the tree.
	fn summary(view: &Node) -> String {
		assert_eq!(find(view, "text")[0]["p"]["spans"][0]["s"], "muted");
		lines_of(view).remove(0)
	}

	#[test]
	fn cargo_tree_is_recognized_unless_the_rails_are_dropped() {
		assert_eq!(recognize("cargo tree").as_deref(), Some("rust.tree"));
		assert_eq!(recognize("cango +nightly tree -p stencil-acp").as_deref(), Some("rust.tree"));
		assert_eq!(
			recognize("cargo --color always tree -i syn -e features").as_deref(),
			Some("rust.tree")
		);
		assert_eq!(recognize("cargo tree --charset ascii --depth 2").as_deref(), Some("rust.tree"));
		assert_eq!(recognize("cargo tree --prefix depth").as_deref(), None);
		assert_eq!(recognize("cargo tree --prefix=none").as_deref(), None);
		assert_eq!(recognize("cargo tree -h").as_deref(), Some("docs.help"));
		assert_eq!(recognize("cargo tree -V").as_deref(), None);
	}

	#[test]
	fn cargo_tree_opens_the_root_and_groups_dependency_kinds() {
		let v = tree("full");
		assert_eq!(summary(&v), "217 crates · 8 with more than one version");
		let roots = roots(&v);
		assert_eq!(roots.len(), 1);
		let root = &roots[0];
		assert_eq!(root["open"], true);
		assert_eq!(root["label"][0], serde_json::json!({ "t": "stencil-acp", "s": "strong" }));
		assert_eq!(root["label"][1]["s"], "muted");
		let schema = child(root, "agent-client-protocol-schema");
		assert_eq!(schema["open"], false, "dependencies start closed");
		let derive = child(child(schema, "derive_more "), "derive_more-impl");
		assert_eq!(label(derive), "derive_more-impl v2.1.1 (proc-macro)");
		assert_eq!(derive["label"][1]["t"], " v2.1.1 (proc-macro)");
		let build = child(derive, "[build-dependencies]");
		assert_eq!(build["label"][0]["s"], "muted");
		assert_eq!(build["open"], false, "only groups right under a root start open");
		assert_eq!(children(build), ["rustc_version v0.4.1"]);
		assert_eq!(children(child(build, "rustc_version")), ["semver v1.0.28"]);
		assert_eq!(children(derive).last().map(String::as_str), Some("[build-dependencies]"));

		let platform = child(root, "stencil-platform");
		let dev = child(platform, "[dev-dependencies]");
		assert_eq!(children(dev), [
			"quick-xml v0.42.0",
			"serde_json v1.0.154 (*)",
			"stencil-gfx v0.1.0 (/work/stencil/crates/gfx)",
			"tempfile v3.27.0",
		]);
		let gfx = child(dev, "stencil-gfx");
		let groups = serde_json::to_string(gfx)
			.unwrap()
			.matches("[build-dependencies]")
			.count();
		assert_eq!(groups, 4, "build groups nest inside the dev group");

		let top = child(root, "[dev-dependencies]");
		assert_eq!(top["open"], true, "a group under a root starts open");
		assert_eq!(children(top), ["tempfile v3.27.0 (*)"]);
		assert!(child(top, "tempfile")["children"].is_null(), "(*) repeats have no children");
		assert_eq!(children(root).last().map(String::as_str), Some("[dev-dependencies]"));
	}

	#[test]
	fn cargo_tree_reads_ascii_features_and_several_roots() {
		let ascii = roots(&tree("ascii"));
		assert_eq!(ascii.len(), 1);
		assert_eq!(children(child(&ascii[0], "agent-client-protocol-schema")).len(), 6);
		assert_eq!(children(&ascii[0]).last().map(String::as_str), Some("[dev-dependencies]"));
		assert_eq!(summary(&tree("ascii")), "70 crates");

		let features = tree("features");
		assert_eq!(summary(&features), "7 crates");
		let root = &roots(&features)[0];
		assert_eq!(children(child(root, "flume feature \"async\"")), [
			"flume v0.12.0",
			"flume feature \"futures-core\"",
			"flume feature \"futures-sink\"",
		]);

		let multi = tree("multi");
		assert_eq!(summary(&multi), "50 crates · 1 with more than one version");
		let roots = roots(&multi);
		assert_eq!(roots.iter().map(label).collect::<Vec<_>>(), [
			"stencil-color v0.1.0 (/work/stencil/crates/color)",
			"stencil-thread v0.1.0 (/work/stencil/crates/thread)",
		]);
		assert!(roots.iter().all(|r| r["open"] == true));
	}

	#[test]
	fn cargo_tree_inverted_and_duplicate_trees_open_each_inverted_crate() {
		let dupes = tree("duplicates");
		assert_eq!(summary(&dupes), "30 crates · 2 with more than one version");
		let inverted = roots(&dupes);
		assert_eq!(inverted.iter().map(label).collect::<Vec<_>>(), [
			"getrandom v0.2.17",
			"getrandom v0.4.3",
			"miniz_oxide v0.8.9",
			"miniz_oxide v0.9.1",
		]);
		assert!(inverted.iter().all(|r| r["open"] == true));
		let tempfile = child(&inverted[1], "tempfile");
		assert_eq!(children(tempfile), ["[dev-dependencies]"]);
		assert_eq!(child(tempfile, "[dev")["open"], false);
		assert_eq!(children(child(tempfile, "[dev")).len(), 2);

		let invert = tree("invert");
		assert_eq!(summary(&invert), "57 crates · 4 with more than one version");
		let syn = roots(&invert);
		assert_eq!(syn.len(), 1);
		assert_eq!(label(&syn[0]), "syn v2.0.119");
		assert_eq!(children(&syn[0]).len(), 10);
	}

	#[test]
	fn cargo_tree_errors_stay_plain_and_long_trees_overflow() {
		let ctx = Ctx::default();
		let missing =
			"error: could not find `Cargo.toml` in `/private/tmp` or any parent directory\n";
		assert!(tree_view(&lines(missing), Some(101), &ctx).is_none());
		let spec = "error: package ID specification `nope` did not match any packages\n\nhelp: a \
		            package with a similar name exists: `nom`\n";
		assert!(tree_view(&lines(spec), Some(101), &ctx).is_none());

		let long = (0..MAX_ROWS)
			.fold(String::from("warning: unused manifest key: foo\na v1.0.0\n"), |acc, i| {
				acc + &format!("├── b{i} v1.0.0\n")
			});
		let v = tree_view(&lines(&long), Some(0), &ctx).unwrap();
		let texts = lines_of(&v);
		assert_eq!(texts[0], "5001 crates · warning: unused manifest key: foo");
		assert_eq!(texts[1], "… 1 more (Raw shows everything)");
	}
}

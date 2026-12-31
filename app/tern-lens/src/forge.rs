//! Forge and VCS-host tools: `gh` lists and views, `jj` log, status and
//! git-format diff.

use stencil_term::{Lens, OutputLine};

use crate::{
	Builtin, Ctx, Family,
	build::{self, Col, Item, MAX_ROWS, Node, NodeExt, Span, span},
	collect, collect_done,
	command::Command,
	git_tree, parse,
};

/// Options that switch `gh` to machine or browser output.
const GH_DECLINE: &[&str] = &["--json", "--jq", "-q", "--template", "-t", "--web", "-w"];
/// `gh` options that take a value before the command group.
const GH_VALUED: &[&str] = &["-R", "--repo", "--hostname"];
/// `jj` global options that take a value.
const JJ_VALUED: &[&str] =
	&["-R", "--repository", "--at-op", "--at-operation", "--config", "--config-file", "--color"];
/// Static column ids for tables whose headers come from the output.
const IDS: [&str; 12] = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7", "c8", "c9", "c10", "c11"];
/// Characters `jj log` draws its graph with.
const GRAPH: &str = "@○◆●◉×◌│├┤┬┴┼─╭╮╯╰~ ";

/// GitHub's CLI and Jujutsu.
pub const FAMILY: Family = Family {
	title_key: "families.github_and_jujutsu",
	lenses: &[
		Builtin {
			id:           "gh.list",
			name_key:     "builtins.gh_list_name",
			commands_key: "builtins.gh_list_commands",
		},
		Builtin {
			id:           "gh.view",
			name_key:     "builtins.gh_view_name",
			commands_key: "builtins.gh_view_commands",
		},
		Builtin {
			id:           "jj.log",
			name_key:     "builtins.jj_log_name",
			commands_key: "builtins.jj_log_commands",
		},
		Builtin {
			id:           "jj.status",
			name_key:     "builtins.jj_status_name",
			commands_key: "builtins.jj_status_commands",
		},
		Builtin {
			id:           "jj.diff",
			name_key:     "builtins.jj_diff_name",
			commands_key: "builtins.jj_diff_commands",
		},
	],
	open,
};

/// A lens for `gh` and `jj` command lines this family reads.
pub fn open(cmd: &Command<'_>) -> Option<Box<dyn Lens>> {
	let ctx = || Ctx::of(cmd);
	match cmd.program.as_str() {
		"gh" => {
			if cmd.flag(GH_DECLINE) {
				return None;
			}
			let group = cmd.sub(GH_VALUED)?;
			let action = cmd
				.rest(GH_VALUED)
				.iter()
				.find(|a| !a.starts_with('-'))?
				.as_str();
			match (group, action) {
				("pr" | "issue" | "run" | "repo" | "release", "list") => {
					Some(collect("gh.list", gh_list, ctx()))
				},
				("pr", "checks") => Some(collect_done("gh.view", gh_checks, ctx())),
				("run", "view") => Some(collect_done("gh.view", gh_run, ctx())),
				("pr" | "issue", "view") => Some(collect_done("gh.view", gh_view, ctx())),
				_ => None,
			}
		},
		"jj" => match cmd.sub(JJ_VALUED)? {
			"log"
				if !cmd.flag(&[
					"-T",
					"--template",
					"-p",
					"--patch",
					"--stat",
					"-s",
					"--summary",
					"--git",
					"--color-words",
					"--types",
					"--name-only",
				]) =>
			{
				Some(collect("jj.log", jj_log, ctx()))
			},
			"st" | "status" => Some(collect_done("jj.status", jj_status, ctx())),
			"diff"
				if cmd.flag(&["--git"])
					&& !cmd.flag(&[
						"--stat",
						"-s",
						"--summary",
						"--types",
						"--name-only",
						"--color-words",
					]) =>
			{
				Some(collect_done("jj.diff", jj_diff, ctx()))
			},
			_ => None,
		},
		_ => None,
	}
}

/// Span style for a state word or check mark, or `None` when it carries no
/// state.
fn state_style(word: &str) -> Option<&'static str> {
	Some(match word.trim().to_ascii_lowercase().as_str() {
		"open" | "success" | "pass" | "completed success" | "✓" | "latest" => "success",
		"merged" => "accent",
		"closed" | "failure" | "fail" | "completed failure" | "x" | "✗" | "startup_failure" => {
			"error"
		},
		"pending" | "in_progress" | "queued" | "waiting" | "*" | "requested" => "warning",
		"draft" | "skipping" | "skipped" | "cancelled" | "neutral" | "-" | "pre-release" => "muted",
		_ => return None,
	})
}

/// Tone matching a span style from [`state_style`].
fn tone(style: &str) -> &'static str {
	match style {
		"success" => "success",
		"error" => "error",
		"warning" => "pending",
		"accent" => "accent",
		_ => "muted",
	}
}

/// Rows past [`MAX_ROWS`] cut off, with the overflow line appended to `out`.
fn capped<T>(mut rows: Vec<T>, out: &mut Vec<Node>) -> Vec<T> {
	if rows.len() > MAX_ROWS {
		let hidden = rows.len() - MAX_ROWS;
		rows.truncate(MAX_ROWS);
		out.push(build::overflow(hidden));
	}
	rows
}

/// Spans for one `gh` table cell, styled by its column header.
fn gh_cell(head: &str, cell: &str) -> Vec<Span> {
	let cell = cell.trim();
	if head == "LABELS" {
		let mut out = Vec::new();
		for (i, label) in cell.split(", ").filter(|l| !l.is_empty()).enumerate() {
			if i > 0 {
				out.push(span(" ", ""));
			}
			out.push(span(label, "mark"));
		}
		return out;
	}
	if cell.starts_with('#') || head == "ID" {
		return vec![span(cell, "accent")];
	}
	if let Some(style) = state_style(cell) {
		return vec![span(cell, style)];
	}
	if cell.ends_with(" ago")
		|| head.contains("AT")
		|| head == "AGE"
		|| head == "ELAPSED"
		|| head == "UPDATED"
	{
		return vec![span(cell, "muted")];
	}
	vec![span(cell, "")]
}

/// `gh … list`: the "Showing N of M" line above a table with state-toned cells
/// and label chips.
fn gh_list(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
	let start = texts.iter().position(|t| !t.trim().is_empty())?;
	let (note, body) = if texts[start].starts_with("Showing ") {
		(Some(texts[start]), &texts[start + 1..])
	} else {
		(None, &texts[start..])
	};
	let body: Vec<&str> = body
		.iter()
		.copied()
		.filter(|t| !t.trim().is_empty())
		.collect();
	let table = parse::columns(&body)?;
	if table.rows.is_empty() || table.head.len() > IDS.len() {
		return None;
	}
	let cols = table
		.head
		.iter()
		.enumerate()
		.map(|(i, h)| Col {
			grow: if h == "TITLE" || h == "NAME" || h == "DESCRIPTION" {
				1.0
			} else {
				0.0
			},
			priority: i32::from(h == "TITLE" || h == "ID" || h == "NAME"),
			..Col::new(IDS[i], h.clone())
		})
		.collect();
	let mut out = Vec::new();
	if let Some(note) = note {
		out.push(build::text(vec![span(note, "muted")]));
	}
	let mut tail = Vec::new();
	let rows = capped(table.rows, &mut tail);
	let rows = rows
		.iter()
		.map(|r| {
			r.iter()
				.zip(&table.head)
				.map(|(c, h)| gh_cell(h, c))
				.collect()
		})
		.collect();
	out.push(build::table(cols, rows));
	out.extend(tail);
	Some(build::col(out))
}

/// Splits a leading check mark (`✓`, `X`, `*`, `-`) off a line.
fn mark(line: &str) -> Option<(&'static str, &str)> {
	let t = line.trim_start();
	let (head, rest) = t.split_once(char::is_whitespace)?;
	let style = match head {
		"✓" => "success",
		"X" | "✗" => "error",
		"*" => "warning",
		"-" => "muted",
		_ => return None,
	};
	Some((style, rest.trim()))
}

/// `gh pr checks`: every check as a toned list item plus a summary badge.
fn gh_checks(lines: &[OutputLine], status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	status?;
	let mut items = Vec::new();
	let mut summary = None;
	let mut counts = [0u32; 3];
	for line in lines {
		let t = line.text.as_str();
		if t.trim().is_empty() || t.trim_start().starts_with("NAME") {
			continue;
		}
		let (style, name, rest): (&str, String, Vec<&str>) = if let Some((style, rest)) = mark(t) {
			let parts: Vec<&str> = rest
				.split("  ")
				.map(str::trim)
				.filter(|p| !p.is_empty())
				.collect();
			let Some((name, more)) = parts.split_first() else {
				continue;
			};
			(style, name.to_string(), more.to_vec())
		} else {
			if summary.is_none() && items.is_empty() {
				summary = Some(t.trim().to_string());
			}
			continue;
		};
		match style {
			"success" => counts[0] += 1,
			"error" => counts[1] += 1,
			"warning" => counts[2] += 1,
			_ => {},
		}
		let url = rest.iter().find(|p| p.starts_with("http")).copied();
		let detail: Vec<Span> = rest
			.iter()
			.filter(|p| !p.starts_with("http") && !p.is_empty())
			.map(|p| span(format!("{p} "), "muted"))
			.collect();
		let label = match url {
			Some(u) => vec![build::link(name, u, "")],
			None => vec![span(name, "")],
		};
		items.push(Item {
			label,
			detail,
			icon: Some(
				if style == "success" {
					"check"
				} else if style == "error" {
					"x"
				} else {
					"clock"
				}
				.into(),
			),
			tone: Some(tone(style)),
			..Item::default()
		});
	}
	if items.is_empty() {
		return None;
	}
	let (text, t) = match counts {
		[_, f, _] if f > 0 => (stencil_i18n::tr!("forge.failing", count = f), "error"),
		[_, 0, p] if p > 0 => (stencil_i18n::tr!("forge.pending", count = p), "pending"),
		[s, ..] => (stencil_i18n::tr!("forge.passed", count = s), "success"),
	};
	let head = vec![span(
		summary.unwrap_or_else(|| stencil_i18n::tr!("forge.checks").into_owned()),
		"strong",
	)];
	let mut out = Vec::new();
	let items = capped(items, &mut out);
	out.insert(0, build::list(items));
	out.insert(0, build::badge(text, t));
	Some(build::card(head, out).tone(t))
}

/// `gh run view`: the run title and its jobs/annotations as toned items.
fn gh_run(lines: &[OutputLine], status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	status?;
	let mut texts = lines
		.iter()
		.map(|l| l.text.as_str())
		.filter(|t| !t.trim().is_empty());
	let title = texts.next()?;
	let (style, title) = mark(title).unwrap_or_else(|| ("muted", title.trim()));
	let mut sections: Vec<(String, Vec<Item>)> = Vec::new();
	let mut meta = Vec::new();
	for t in texts {
		let s = t.trim();
		if s.chars().all(|c| c.is_ascii_uppercase() || c == ' ') {
			sections.push((s.to_string(), Vec::new()));
		} else if let (Some((st, rest)), Some(sec)) = (mark(t), sections.last_mut()) {
			sec.1
				.push(Item { label: vec![span(rest, "")], tone: Some(tone(st)), ..Item::default() });
		} else if let Some(sec) = sections.last_mut().filter(|s| !s.1.is_empty()) {
			let last = sec.1.last_mut().expect("non-empty");
			last.detail.push(span(format!("{s} "), "muted"));
		} else {
			meta.push(build::text(vec![span(s, "muted")]));
		}
	}
	if sections.is_empty() {
		return None;
	}
	let mut body = meta;
	for (head, items) in sections {
		body.push(build::section(vec![span(head, "strong")], vec![build::list(items)]));
	}
	Some(build::card(vec![span(title, "strong")], body).tone(tone(style)))
}

/// `gh pr view` / `gh issue view`: title, state badge, meta, labels, body as
/// markdown, comment count.
fn gh_view(lines: &[OutputLine], status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	status?;
	let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
	let start = texts.iter().position(|t| !t.trim().is_empty())?;
	let title = texts[start].trim();
	let (name, number) = match title.rsplit_once(" #") {
		Some((n, num)) if num.chars().all(|c| c.is_ascii_digit()) && !num.is_empty() => {
			(n, Some(num))
		},
		_ => (title, None),
	};
	let state_line = texts.get(start + 1)?.trim();
	let state = state_line.split(" • ").next()?.trim();
	let style = state_style(state)?;
	let mut head = vec![span(name, "strong")];
	if let Some(n) = number {
		head.push(span(format!(" #{n}"), "accent"));
	}
	let mut out = vec![build::row(vec![
		build::badge(state, tone(style)),
		build::text(vec![span(
			state_line[state.len()..]
				.trim_start_matches(" • ")
				.to_string(),
			"muted",
		)]),
	])];
	let mut meta = Vec::new();
	let mut i = start + 2;
	while let Some(t) = texts.get(i).filter(|t| !t.trim().is_empty()) {
		match t.split_once(": ") {
			Some(("Labels", v)) => {
				out.push(build::row(
					v.split(", ")
						.map(|l| build::badge(l.trim(), "accent"))
						.collect(),
				));
			},
			Some((k, v)) if !k.contains(' ') || k.len() < 20 => {
				meta.push((vec![span(k, "info")], vec![span(v, "")]));
			},
			_ => meta.push((vec![], vec![span(t.trim(), "")])),
		}
		i += 1;
	}
	if !meta.is_empty() {
		out.push(build::kv(meta));
	}
	let mut body = Vec::new();
	let mut comments = None;
	let mut url = None;
	for t in &texts[i..] {
		let s = t.trim();
		if let Some(rest) = s
			.strip_prefix("View this ")
			.and_then(|r| r.split_once(": "))
		{
			url = Some(rest.1.to_string());
		} else if s.starts_with('—') || s.starts_with("──") {
			comments = Some(
				s.trim_matches(|c| c == '—' || c == '─' || c == ' ')
					.to_string(),
			);
		} else if comments.is_none() {
			body.push(t.strip_prefix("  ").unwrap_or(t));
		}
	}
	let body = body.join("\n");
	if !body.trim().is_empty() && body.trim() != "No description provided" {
		out.push(build::md(body.trim().to_string()));
	}
	if let Some(c) = comments {
		out.push(build::text(vec![span(c, "muted")]));
	}
	if let Some(u) = url {
		out.push(build::text(vec![build::link(u.clone(), u, "link")]));
	}
	Some(build::card(head, out).tone(tone(style)))
}

/// A `jj log` line split into its graph lanes and the text after them.
fn lanes(line: &str) -> (&str, &str) {
	let end = line
		.find(|c: char| !GRAPH.contains(c))
		.unwrap_or(line.len());
	let graph = &line[..end];
	(graph.trim_end(), &line[end..])
}

/// Whether a graph prefix holds a node glyph rather than only lanes.
fn is_node(graph: &str) -> bool {
	graph.chars().any(|c| "@○◆●◉×◌".contains(c))
}

/// `jj log`: one table row per change with its graph lanes, ids, author, time,
/// bookmarks and description.
fn jj_log(lines: &[OutputLine], _status: Option<i32>, _ctx: &Ctx) -> Option<Node> {
	let mut rows: Vec<Vec<Vec<Span>>> = Vec::new();
	for line in lines {
		let (graph, rest) = lanes(&line.text);
		let rest = rest.trim();
		if is_node(graph) && !rest.is_empty() {
			let words: Vec<&str> = rest.split_whitespace().collect();
			let change = words[0];
			let root = words.get(1) == Some(&"root()");
			let commit = if words.len() > 1 { *words.last()? } else { "" };
			let author = words
				.iter()
				.find(|w| w.contains('@'))
				.copied()
				.unwrap_or(if root { "root()" } else { "" });
			let date = words
				.iter()
				.position(|w| w.len() == 10 && w.as_bytes().get(4) == Some(&b'-'));
			let time = date.map_or_default(|d| words[d..(d + 2).min(words.len() - 1)].join(" "));
			let marks_from = date.map_or(if root { 2 } else { 1 }, |d| (d + 2).min(words.len() - 1));
			let marks: Vec<Span> = words
				.get(marks_from..words.len().saturating_sub(1))
				.unwrap_or_default()
				.iter()
				.filter(|w| **w != author)
				.flat_map(|b| [span(*b, "mark"), span(" ", "")])
				.collect();
			let at = graph.contains('@');
			rows.push(vec![
				vec![span(graph, if at { "accent" } else { "muted" })],
				vec![span(change, if at { "accent" } else { "strong" })],
				vec![],
				vec![span(author, "muted")],
				vec![span(time, "muted")],
				marks,
				vec![span(commit, "code")],
			]);
		} else if let Some(row) = rows
			.last_mut()
			.filter(|r| r[2].is_empty() && !rest.is_empty())
		{
			let style = if rest.contains("(no description set)") || rest.starts_with("(empty)") {
				"muted"
			} else {
				""
			};
			row[2] = vec![span(rest, style)];
		} else if !rest.is_empty() && graph.contains('~') {
			rows.push(vec![
				vec![span(graph, "muted")],
				vec![],
				vec![span(rest, "muted")],
				vec![],
				vec![],
				vec![],
				vec![],
			]);
		}
	}
	if rows.is_empty() {
		return None;
	}
	let cols = vec![
		Col::new("graph", ""),
		Col { priority: 1, ..Col::new("change", stencil_i18n::tr!("forge.change")) },
		Col { grow: 1.0, priority: 1, ..Col::new("desc", stencil_i18n::tr!("forge.description")) },
		Col::new("author", stencil_i18n::tr!("forge.author")),
		Col::new("time", stencil_i18n::tr!("forge.time")),
		Col::new("bookmarks", stencil_i18n::tr!("forge.bookmarks")),
		Col::new("commit", stencil_i18n::tr!("forge.commit")),
	];
	let mut tail = Vec::new();
	let rows = capped(rows, &mut tail);
	let mut out = vec![build::table(cols, rows)];
	out.extend(tail);
	Some(build::col(out))
}

/// `jj st`: changed paths by kind with count badges, conflicts, and the
/// working-copy/parent commits.
fn jj_status(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	let cwd = ctx.cwd.as_deref();
	let mut changes = Vec::new();
	let mut conflicts = Vec::new();
	let mut commits = Vec::new();
	let mut notes = Vec::new();
	let mut in_conflicts = false;
	let mut seen = false;
	for line in lines {
		let t = line.text.trim_end();
		if t.is_empty() {
			continue;
		}
		if t == "Working copy changes:" {
			seen = true;
			in_conflicts = false;
		} else if t.starts_with("There are unresolved conflicts") {
			seen = true;
			in_conflicts = true;
		} else if let Some((k, v)) = t
			.split_once(':')
			.filter(|(k, _)| k.starts_with("Working copy") || k.starts_with("Parent commit"))
		{
			seen = true;
			commits.push((vec![span(k.trim(), "info")], jj_commit(v.trim())));
		} else if let Some((kind, path)) = t
			.split_once(' ')
			.filter(|(k, _)| k.len() == 1 && "MADRC".contains(*k))
		{
			changes.push((kind, path.to_string()));
		} else if in_conflicts {
			let conflict = t.trim_start();
			let (path, detail) = conflict
				.split_once(char::is_whitespace)
				.unwrap_or((conflict, ""));
			conflicts.push(Item {
				label: vec![build::path(path, cwd)],
				detail: vec![span(detail.trim_start(), "muted")],
				tone: Some("error"),
				icon: Some("alert".into()),
				..Item::default()
			});
		} else {
			seen |= t.starts_with("The working copy has no changes")
				|| t.starts_with("The working copy is clean");
			notes.push(build::text(vec![span(t, "muted")]));
		}
	}
	if !seen {
		return None;
	}
	let mut out = Vec::new();
	if !changes.is_empty() {
		let mut badges = Vec::new();
		for (k, key, t) in [
			("M", "forge.modified", "warning"),
			("A", "forge.added", "success"),
			("D", "forge.deleted", "error"),
			("R", "forge.renamed", "info"),
			("C", "forge.copied", "info"),
		] {
			let n = changes.iter().filter(|(c, _)| *c == k).count();
			if n > 0 {
				badges.push(build::badge(stencil_i18n::tr!(key, count = n), t));
			}
		}
		let mut tail = Vec::new();
		let items = capped(changes, &mut tail)
			.into_iter()
			.map(|(k, p)| {
				let (tone, style) = match k {
					"A" => ("success", "ins"),
					"D" => ("error", "del"),
					"M" => ("warning", "warning"),
					_ => ("info", "info"),
				};
				let label = if p.contains(" => ") {
					vec![span(p, "path")]
				} else {
					vec![build::path(p, cwd)]
				};
				Item { label, value: vec![span(k, style)], tone: Some(tone), ..Item::default() }
			})
			.collect();
		let mut body = vec![build::row(badges), build::list(items)];
		body.extend(tail);
		out.push(build::section(
			vec![span(stencil_i18n::tr!("forge.working_copy_changes"), "strong")],
			body,
		));
	}
	if !conflicts.is_empty() {
		out.push(
			build::section(vec![span(stencil_i18n::tr!("forge.conflicts"), "strong")], vec![
				build::list(conflicts),
			])
			.tone("error"),
		);
	}
	if !notes.is_empty() {
		out.push(build::lines(notes));
	}
	if !commits.is_empty() {
		out.push(build::kv(commits));
	}
	Some(build::col(out))
}

/// Spans for a `change commit bookmarks | description` fragment from `jj st`.
fn jj_commit(v: &str) -> Vec<Span> {
	let (ids, desc) = v.split_once(" | ").map_or_else(
		|| match v.find(" (") {
			Some(i) => (&v[..i], &v[i + 1..]),
			None => (v, ""),
		},
		|(a, b)| (a, b),
	);
	let mut out = Vec::new();
	for (i, w) in ids.split_whitespace().enumerate() {
		out.push(span(w, ["accent", "code"].get(i).copied().unwrap_or("mark")));
		out.push(span(" ", ""));
	}
	if !desc.is_empty() {
		out.push(span(desc, if desc.starts_with('(') { "muted" } else { "" }));
	}
	out
}

/// `jj diff --git`: its patch, as `git diff`'s reads.
fn jj_diff(lines: &[OutputLine], status: Option<i32>, ctx: &Ctx) -> Option<Node> {
	status?;
	git_tree::patch(lines, ctx.cwd.as_deref())
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;
	use crate::testing::{find, view};

	fn cmd(line: &str) -> Command<'_> {
		let words = crate::command::words(line);
		Command {
			program: words[0].clone(),
			args: words[1..].to_vec(),
			env: Vec::new(),
			cwd: Some(Path::new("/tmp")),
			line,
			expands: false,
			globs: Vec::new(),
		}
	}

	fn run(line: &str, out: &str) -> Node {
		view(open(&cmd(line)).expect("lens"), out, 0).expect("view")
	}

	fn text(node: &Node) -> String {
		node.to_string()
	}

	#[test]
	fn declines_machine_and_browser_output() {
		for line in [
			"gh pr list --json number",
			"gh pr view 12 --web",
			"gh issue list -w",
			"gh pr list --jq .x",
			"gh run list --template x",
			"gh pr create",
			"jj diff",
			"jj diff --stat --git",
			"jj log -T builtin_log_oneline",
			"jj log -p",
		] {
			assert!(open(&cmd(line)).is_none(), "{line}");
		}
		for (line, id) in [
			("gh -R o/r pr list", "gh.list"),
			("gh pr checks 12", "gh.view"),
			("jj st", "jj.status"),
			("jj --no-pager diff --git", "jj.diff"),
			("jj log -r ::@", "jj.log"),
		] {
			assert_eq!(open(&cmd(line)).map(|l| l.id().to_owned()).as_deref(), Some(id), "{line}");
		}
	}

	#[test]
	fn pr_list_table_with_note() {
		let v = run("gh pr list", include_str!("../tests/fixtures/forge/gh_pr_list.txt"));
		let table = find(&v, "table")[0];
		let rows = table["p"]["rows"].as_array().unwrap();
		assert_eq!(rows.len(), 3);
		assert!(text(&rows[0]).contains("#128") && text(&rows[0]).contains("accent"));
		assert!(text(&rows[0]).contains("Add dark mode toggle"));
		assert!(text(&v).contains("Showing 3 of 3 open pull requests"));
	}

	#[test]
	fn issue_list_labels_as_chips() {
		let v = run("gh issue list", include_str!("../tests/fixtures/forge/gh_issue_list.txt"));
		let rows = find(&v, "table")[0]["p"]["rows"]
			.as_array()
			.unwrap()
			.clone();
		assert_eq!(rows.len(), 2);
		let labels = text(&rows[0]);
		assert!(
			labels.contains(r#""mark""#) && labels.contains(r#""bug""#) && labels.contains(r#""ui""#)
		);
		assert!(!labels.contains("bug, ui"));
	}

	#[test]
	fn run_list_marks_are_toned() {
		let v = run("gh run list", include_str!("../tests/fixtures/forge/gh_run_list.txt"));
		let s = text(find(&v, "table")[0]);
		assert!(
			s.contains(r#""s":"error""#)
				&& s.contains(r#""s":"success""#)
				&& s.contains(r#""s":"warning""#)
		);
	}

	#[test]
	fn empty_list_unwraps() {
		assert!(
			view(open(&cmd("gh pr list")).unwrap(), "no pull requests match your search in o/r\n", 0)
				.is_none()
		);
	}

	#[test]
	fn pr_view_is_a_card_with_markdown_body() {
		let v = run("gh pr view 128", include_str!("../tests/fixtures/forge/gh_pr_view.txt"));
		assert_eq!(v["k"], "card");
		assert_eq!(find(&v, "badge")[0]["p"]["tone"], "success");
		let md = find(&v, "md");
		assert!(
			md[0]["p"]["text"]
				.as_str()
				.unwrap()
				.starts_with("## Summary")
		);
		assert_eq!(
			find(&v, "badge")
				.iter()
				.filter(|b| b["p"]["text"] == "enhancement")
				.count(),
			1
		);
		assert!(text(&v).contains("Not showing 2 comments"));
		assert!(text(&v).contains("https://github.com/acme/widgets/pull/128"));
	}

	#[test]
	fn issue_view_closed_state() {
		let v = run(
			"gh issue view 7",
			"Crash on empty input #7\nClosed • bob opened about 3 days ago • 0 comments\n\n  Steps: \
			 run it.\n",
		);
		assert_eq!(find(&v, "badge")[0]["p"]["tone"], "error");
		assert_eq!(find(&v, "md")[0]["p"]["text"], "Steps: run it.");
	}

	#[test]
	fn checks_list_and_summary_badge() {
		let v = run("gh pr checks 128", include_str!("../tests/fixtures/forge/gh_pr_checks.txt"));
		let items = find(&v, "item");
		assert_eq!(items.len(), 4);
		assert_eq!(items[0]["p"]["tone"], "error");
		assert_eq!(find(&v, "badge")[0]["p"]["text"], "1 failing");
		let pending = run(
			"gh pr checks 1",
			"   NAME   ELAPSED  URL\n✓  build  1m2s     https://x/1\n*  lint   0        https://x/2\n",
		);
		assert_eq!(find(&pending, "badge")[0]["p"]["text"], "1 pending");
	}

	#[test]
	fn run_view_jobs() {
		let v = run(
			"gh run view 42",
			"X main CI · 42\nTriggered via push about 1 hour ago\n\nJOBS\n✓ build in 1m2s (ID 1)\nX \
			 test in 30s (ID 2)\n  ✓ Set up job\n",
		);
		assert_eq!(v["p"]["tone"], "error");
		assert_eq!(find(&v, "item").len(), 3);
	}

	#[test]
	fn jj_log_rows_per_change() {
		let v = run("jj log", include_str!("../tests/fixtures/forge/jj_log.txt"));
		let rows = find(&v, "table")[0]["p"]["rows"]
			.as_array()
			.unwrap()
			.clone();
		assert_eq!(rows.len(), 5);
		let s = text(&rows[0]);
		assert!(
			s.contains("qpvuntsm") && s.contains("(no description set)") && s.contains("1a2b3c4d")
		);
		assert!(text(&rows[1]).contains(r#""main""#) && text(&rows[1]).contains("Add parser"));
		assert!(text(&rows[3]).contains("elided"));
		assert!(text(&rows[4]).contains("root()"));
	}

	#[test]
	fn jj_status_sections() {
		let v = run("jj st", include_str!("../tests/fixtures/forge/jj_status.txt"));
		let badges: Vec<_> = find(&v, "badge")
			.iter()
			.map(|b| b["p"]["text"].as_str().unwrap().to_string())
			.collect();
		assert_eq!(badges, ["2 modified", "1 added", "1 deleted"]);
		assert_eq!(find(&v, "item").len(), 4);
		assert!(text(find(&v, "kv")[0]).contains("Add parser"));
		let clean = run(
			"jj st",
			"The working copy has no changes.\nWorking copy  (@) : qpvuntsm 1a2b3c4d (empty) (no \
			 description set)\n",
		);
		assert!(find(&clean, "list").is_empty());
		assert!(
			view(open(&cmd("jj st")).unwrap(), "Error: There is no jj repo in \".\"\n", 1).is_none()
		);
	}

	#[test]
	fn jj_status_conflict_path_without_detail() {
		let view = run("jj st", "There are unresolved conflicts at these paths:\n café\n");
		let item = &find(&view, "item")[0]["p"];
		assert_eq!(item["label"][0]["t"], "café");
		assert_eq!(item["detail"][0]["t"], "");
	}

	#[test]
	fn jj_status_conflict_detail_excludes_the_path() {
		let view = run(
			"jj status",
			concat!(
				"There are unresolved conflicts at these paths:\n",
				"café   2-sided conflict\n",
				"  foo   2-sided conflict\n",
			),
		);
		let items = find(&view, "item");
		assert_eq!(items[0]["p"]["label"][0]["t"], "café");
		assert_eq!(items[0]["p"]["detail"][0]["t"], "2-sided conflict");
		assert_eq!(items[1]["p"]["label"][0]["t"], "foo");
		assert_eq!(items[1]["p"]["detail"][0]["t"], "2-sided conflict");
	}

	#[test]
	fn jj_git_diff_is_a_card_per_file_naming_it() {
		let v = run("jj diff --git", include_str!("../tests/fixtures/forge/jj_diff_git.txt"));
		let cards = find(&v, "card");
		let heads: Vec<String> = cards
			.iter()
			.map(|c| {
				c["p"]["head"]
					.as_array()
					.into_iter()
					.flatten()
					.filter_map(|s| s["t"].as_str())
					.collect()
			})
			.collect();
		assert_eq!(heads, ["modified src/lib.rs  +1 −0", "added hello.txt  +1 −0"]);
		assert!(cards.iter().all(|c| find(c, "diff").len() == 1));
	}
}

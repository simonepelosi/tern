//! A diff's selected lines as a patch for an agent ([`DiffSnippet`], Send
//! Selection to Agent from a git diff, [`crate::view::file::send`]): just
//! those lines, `-` on the old side's numbers and `+` on the new side's,
//! the unchanged ones among them as context, a `@@` header per stretch the
//! patch has in a row, the text as the patch has it (tabs kept).

use std::{
	collections::BTreeMap,
	fmt::Write as _,
	path::{Path, PathBuf},
};

use stencil_git::model::{DiffDoc, Line, RowKind, Scope, short};
use stencil_i18n::tr;

use crate::{
	session::hosts::HostId,
	view::{
		diff::model,
		file::{
			FileRef,
			send::{fence, shown},
		},
	},
};

/// The sides of a diff row a selection covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Picked {
	/// Its old line (removed, or context).
	pub old: bool,
	/// Its new line (added, or context).
	pub new: bool,
}

/// A stretch of selected lines the patch has in a row: a hunk of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Run {
	/// First old line (the one before it when the run has none, as git
	/// writes it).
	pub old_start: u32,
	/// Old lines (context and removed).
	pub old_lines: u32,
	/// First new line (the one before it when the run has none).
	pub new_start: u32,
	/// New lines (context and added).
	pub new_lines: u32,
	/// Its lines, each after its ` `, `-` or `+` and ending in a line break.
	pub body:      String,
}

impl Run {
	/// Its `@@ -a,b +c,d @@` header.
	fn header(&self) -> String {
		format!("@@ -{},{} +{},{} @@", self.old_start, self.old_lines, self.new_start, self.new_lines)
	}
}

/// Lines `start`.. (`lines` of them) as `a` or `a-b`; `None` for none.
fn span(start: u32, lines: u32) -> Option<String> {
	match lines {
		0 => None,
		1 => Some(start.to_string()),
		_ => Some(format!("{start}-{}", start + lines - 1)),
	}
}

/// A diff selection on its way to an agent: what [`DiffSnippet::prompt`]
/// writes into its draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSnippet {
	/// The file (its path after the change) on the repository's host.
	pub file:  FileRef,
	/// Its path before a rename, on the same host.
	pub old:   Option<PathBuf>,
	/// The change it is from ([`scope_label`]).
	pub scope: String,
	/// The selected lines' runs, in order.
	pub runs:  Vec<Run>,
}

impl DiffSnippet {
	/// The text pasted into an agent running in `cwd` on `host`: the file's
	/// path (old → new for a rename; relative to `cwd` when under it on the
	/// same machine), the change and the lines on each side, then the runs
	/// in a `diff` fence the text cannot close, and a line break to go on
	/// writing after.
	pub fn prompt(&self, host: HostId, cwd: &Path) -> String {
		let on = self.file.host;
		let mut out = String::new();
		if let Some(old) = &self.old {
			let _ = write!(out, "{} → ", shown(old, on, host, cwd).display());
		}
		let path = shown(&self.file.path, on, host, cwd);
		let _ = write!(out, "{} ({}):", path.display(), self.scope);
		let old: Vec<String> = self
			.runs
			.iter()
			.filter_map(|r| span(r.old_start, r.old_lines))
			.collect();
		let new: Vec<String> = self
			.runs
			.iter()
			.filter_map(|r| span(r.new_start, r.new_lines))
			.collect();
		let mut sep = " ";
		for (side, spans) in [("old", old), ("new", new)] {
			if spans.is_empty() {
				continue;
			}
			let lines = if spans.len() == 1 && !spans[0].contains('-') {
				"line"
			} else {
				"lines"
			};
			let _ = write!(out, "{sep}{side} {lines} {}", spans.join(", "));
			sep = "; ";
		}
		out.push('\n');
		let mut body = String::new();
		for run in &self.runs {
			body.push_str(&run.header());
			body.push('\n');
			body.push_str(&run.body);
		}
		let fence = fence(&body);
		let _ = write!(out, "{fence}diff\n{body}{fence}\n");
		out
	}
}

/// How a prompt names the change `scope` shows: `unstaged changes`,
/// `staged changes`, `commit <short id> <subject>` (the subject when
/// known), or the range.
pub fn scope_label(scope: &Scope, subject: Option<&str>) -> String {
	match scope {
		Scope::Unstaged => tr!("git.diff_snippet.unstaged_changes").into_owned(),
		Scope::Staged => tr!("git.diff_snippet.staged_changes").into_owned(),
		Scope::Commit(id) => {
			if let Some(subject) = subject.filter(|s| !s.is_empty()) {
				tr!("git.diff_snippet.commit_value_subject", value = short(id), subject = subject)
			} else {
				tr!("git.diff_snippet.commit_value", value = short(id))
			}
		},
		Scope::Range { oldest, newest } => {
			tr!("git.diff_snippet.range_value_value2", value = short(oldest), value2 = short(newest))
		},
		Scope::Compare { base, tip } => {
			tr!("git.diff_snippet.range_value_value2_2", value = short(base), value2 = short(tip))
		},
	}
}

/// The runs of `doc`'s lines that `picked` covers (by diff row), in the
/// patch's order: within each hunk its context lines, and each change's
/// removed lines before its added ones. A context row counts when either
/// side is picked. Each stretch of covered lines in a row is one run, so
/// picks apart stay apart and every run's lines are consecutive on both
/// sides.
pub fn runs(doc: &DiffDoc, picked: &BTreeMap<usize, Picked>) -> Vec<Run> {
	let mut b = Builder::default();
	let side = |row: usize| picked.get(&row).copied().unwrap_or_default();
	for hunk in &doc.hunks {
		// A side without lines in the hunk starts after the line its header
		// names, as git writes it.
		b.old = hunk.old_start + u32::from(hunk.old_lines == 0);
		b.new = hunk.new_start + u32::from(hunk.new_lines == 0);
		let rows = model::hunk_rows(doc, hunk.row);
		let mut at = rows.start;
		while at < rows.end {
			let row = &doc.rows[at];
			if row.kind == RowKind::Context {
				let p = side(at);
				// Ignoring whitespace, git prints the new side's text.
				if let Some(line) = row.new.as_ref().or(row.old.as_ref()) {
					let nos = (row.old.as_ref().map(|l| l.no), row.new.as_ref().map(|l| l.no));
					b.line(' ', nos, line, p.old || p.new);
				}
				at += 1;
				continue;
			}
			let end = (at..rows.end)
				.find(|&i| doc.rows[i].kind == RowKind::Context)
				.unwrap_or(rows.end);
			for (i, row) in doc.rows[at..end].iter().enumerate() {
				if let Some(line) = &row.old {
					b.line('-', (Some(line.no), None), line, side(at + i).old);
				}
			}
			for (i, row) in doc.rows[at..end].iter().enumerate() {
				if let Some(line) = &row.new {
					b.line('+', (None, Some(line.no)), line, side(at + i).new);
				}
			}
			at = end;
		}
		b.close();
	}
	b.out
}

/// A patch line's old and new numbers (`None` on a side it is not on).
type Nos = (Option<u32>, Option<u32>);

/// Gathers [`runs`]: the run under way and the next line on each side.
#[derive(Default)]
struct Builder {
	/// Finished runs.
	out: Vec<Run>,
	/// The run under way.
	run: Option<Run>,
	/// The next old line.
	old: u32,
	/// The next new line.
	new: u32,
}

impl Builder {
	/// The patch's next line: `line` after `sign`, numbered `old` and `new`
	/// on the sides it is on; it joins the run under way when `picked`,
	/// else ends it.
	fn line(&mut self, sign: char, (old, new): Nos, line: &Line, picked: bool) {
		// Follow the numbers the rows carry.
		self.old = old.unwrap_or(self.old);
		self.new = new.unwrap_or(self.new);
		if picked {
			let (old_start, new_start) = (self.old, self.new);
			let run = self
				.run
				.get_or_insert_with(|| Run { old_start, new_start, ..Run::default() });
			run.old_lines += u32::from(old.is_some());
			run.new_lines += u32::from(new.is_some());
			run.body.push(sign);
			run.body.push_str(line.source());
			run.body.push('\n');
		} else {
			self.close();
		}
		self.old += u32::from(old.is_some());
		self.new += u32::from(new.is_some());
	}

	/// Ends the run under way: a side without lines names the line before
	/// it, as git writes it.
	fn close(&mut self) {
		if let Some(mut run) = self.run.take() {
			if run.old_lines == 0 {
				run.old_start = run.old_start.saturating_sub(1);
			}
			if run.new_lines == 0 {
				run.new_start = run.new_start.saturating_sub(1);
			}
			self.out.push(run);
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_git::model::{DiffRequest, DiffRow, Hunk};

	use super::*;
	use crate::session::hosts;

	/// Line `no` reading `text`.
	fn line(no: u32, text: &str) -> Line {
		Line {
			no,
			text: text.replace('\t', "    "),
			mark: None,
			marks: Vec::new(),
			raw: Some(text.into()),
		}
	}

	/// A row of `kind` with lines `old` and `new`.
	fn row(kind: RowKind, old: Option<Line>, new: Option<Line>) -> DiffRow {
		DiffRow { kind, old, new }
	}

	/// A one-hunk diff of `rows` (after its header row) under a header of
	/// `(old start, old lines, new start, new lines)`.
	fn doc(header: (u32, u32, u32, u32), rows: Vec<DiffRow>) -> DiffDoc {
		let (old_start, old_lines, new_start, new_lines) = header;
		DiffDoc {
			request:     DiffRequest {
				path:       "src/new.rs".into(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			},
			old_label:   "index".into(),
			new_label:   "worktree".into(),
			rows:        std::iter::once(row(RowKind::Hunk, None, None))
				.chain(rows)
				.collect(),
			hunks:       vec![Hunk {
				row: 0,
				header: format!("@@ -{old_start},{old_lines} +{new_start},{new_lines} @@"),
				old_start,
				old_lines,
				new_start,
				new_lines,
			}],
			binary:      false,
			adds:        0,
			dels:        0,
			patchable:   true,
			assets:      None,
			mode_change: None,
			submodule:   None,
		}
	}

	/// Context a, b → B, context c, d → D, context e (lines 1-5 each side).
	fn two_changes() -> DiffDoc {
		doc((1, 5, 1, 5), vec![
			row(RowKind::Context, Some(line(1, "a")), Some(line(1, "a"))),
			row(RowKind::Changed, Some(line(2, "b")), Some(line(2, "B"))),
			row(RowKind::Context, Some(line(3, "c")), Some(line(3, "c"))),
			row(RowKind::Changed, Some(line(4, "d")), Some(line(4, "D"))),
			row(RowKind::Context, Some(line(5, "e")), Some(line(5, "e"))),
		])
	}

	const BOTH: Picked = Picked { old: true, new: true };

	/// The runs as patch text.
	fn patch(runs: &[Run]) -> String {
		runs.iter().fold(String::new(), |mut out, r| {
			out.push_str(&r.header());
			out.push('\n');
			out.push_str(&r.body);
			out
		})
	}

	#[test]
	fn a_deletion_keeps_its_old_numbers() {
		let d = doc((10, 4, 10, 3), vec![
			row(RowKind::Context, Some(line(10, "a")), Some(line(10, "a"))),
			row(RowKind::Deleted, Some(line(11, "\tgone();")), None),
			row(RowKind::Context, Some(line(12, "c")), Some(line(11, "c"))),
			row(RowKind::Context, Some(line(13, "d")), Some(line(12, "d"))),
		]);
		let picked = BTreeMap::from([(2, Picked { old: true, new: false })]);
		assert_eq!(patch(&runs(&d, &picked)), "@@ -11,1 +10,0 @@\n-\tgone();\n");
	}

	#[test]
	fn picks_apart_are_hunks_apart() {
		let picked = BTreeMap::from([(2, BOTH), (4, BOTH)]);
		assert_eq!(
			patch(&runs(&two_changes(), &picked)),
			"@@ -2,1 +2,1 @@\n-b\n+B\n@@ -4,1 +4,1 @@\n-d\n+D\n"
		);
		// Only the added side of a replacement: an insertion after line 2.
		let picked = BTreeMap::from([(2, Picked { old: false, new: true })]);
		assert_eq!(patch(&runs(&two_changes(), &picked)), "@@ -2,0 +2,1 @@\n+B\n");
	}

	#[test]
	fn unchanged_lines_inside_stay_as_context() {
		let picked = BTreeMap::from([(2, BOTH), (3, Picked { old: true, new: false }), (4, BOTH)]);
		assert_eq!(patch(&runs(&two_changes(), &picked)), "@@ -2,3 +2,3 @@\n-b\n+B\n c\n-d\n+D\n");
	}

	#[test]
	fn a_rename_names_both_paths_and_the_lines() {
		let picked = BTreeMap::from([(2, BOTH), (4, BOTH)]);
		let s = DiffSnippet {
			file:  FileRef { host: hosts::LOCAL, path: PathBuf::from("/repo/src/new.rs") },
			old:   Some(PathBuf::from("/repo/src/old.rs")),
			scope: scope_label(&Scope::Commit("1a2b3c4d5e".into()), Some("Rename the parser")),
			runs:  runs(&two_changes(), &picked),
		};
		assert_eq!(
			s.prompt(hosts::LOCAL, Path::new("/repo")),
			"src/old.rs → src/new.rs (commit 1a2b3c4 Rename the parser): old lines 2, 4; new lines \
			 2, 4\n```diff\n@@ -2,1 +2,1 @@\n-b\n+B\n@@ -4,1 +4,1 @@\n-d\n+D\n```\n"
		);
	}
}

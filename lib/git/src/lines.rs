//! Line staging: stage, unstage or discard picked lines of a file (staging
//! takes several files at once).
//!
//! Each call builds a partial patch from the files' current diff and hands
//! it to the in-process applier ([`stencil_vcs`]; `git apply` for patches
//! that are not UTF-8). Staging keeps the diff's old side (the index) intact:
//! unpicked removals become context, unpicked additions are dropped, and the
//! patch applies forward to the index. Unstaging and discarding keep the new
//! side (the index, or the worktree) intact instead: unpicked additions
//! become context, unpicked removals are dropped, and the patch applies in
//! reverse. Hunk headers are recounted, so no `--recount` or
//! `--unidiff-zero` is needed.
//!
//! A [`LineSel`] names a removed line, an added line, or both; picking
//! either half of a `Changed` pair (the i-th removal and i-th addition of a
//! change run, as [`crate::diff::align`] shows them) picks the whole pair.

use stencil_diff::patch::{FilePatch, LineKind, PatchHunk, PatchLine};
use stencil_i18n::tr;

use crate::{
	Encoding, GitError, Repo,
	diff::{self, Block},
	model::{FileHunks, HunkLines, LineSel},
};

/// Which side of the source diff a partial patch leaves intact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
	/// The old side: the patch applies forward (stage).
	Old,
	/// The new side: the patch applies in reverse (unstage, discard).
	New,
}

/// One line of a partial hunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Out<'a> {
	/// Its side(s).
	kind:   LineKind,
	/// Content without prefix and newline.
	text:   &'a [u8],
	/// Followed by `\ No newline at end of file`.
	no_eol: bool,
}

/// Stages the picked lines of each path's unstaged changes as one patch, so
/// the index takes every file's lines or none (an untracked file is staged
/// as a new file holding just the picked lines).
pub fn stage<'a>(
	repo: &Repo,
	picks: impl IntoIterator<Item = (&'a str, &'a [LineSel])>,
) -> Result<(), GitError> {
	let mut patch = Vec::new();
	for (path, lines) in picks {
		let source = diff::unstaged_patch(repo, path, &["--no-renames"], &[path])?;
		patch.extend(partial(&source, path, lines, Anchor::Old)?);
	}
	apply(repo, &patch, true, false)
}

/// Unstages the picked lines of `path`'s staged changes, leaving the
/// worktree alone.
pub fn unstage(repo: &Repo, path: &str, lines: &[LineSel]) -> Result<(), GitError> {
	let source = diff::git_diff(repo, &["--no-renames", "--cached"], &[path])?;
	let patch = partial(&source, path, lines, Anchor::New)?;
	apply(repo, &patch, true, true)
}

/// Reverts the picked lines of `path`'s unstaged changes in the worktree
/// (for an untracked file: removes them; all of them deletes the file).
pub fn discard(repo: &Repo, path: &str, lines: &[LineSel]) -> Result<(), GitError> {
	let source = diff::unstaged_patch(repo, path, &["--no-renames"], &[path])?;
	let patch = partial(&source, path, lines, Anchor::New)?;
	apply(repo, &patch, false, true)
}

/// Stages one unified-diff `hunk` of `path` against its index entry (the
/// code view's hunk hover bar, while the file is edited).
pub fn stage_hunk(repo: &Repo, path: &str, hunk: &str) -> Result<(), GitError> {
	let patch = format!("diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n{hunk}");
	apply(repo, patch.as_bytes(), true, false)
}

/// Applies `patch` to the index (`cached`) or the worktree, optionally in
/// reverse: in process, or through `git apply -` when it is not UTF-8.
fn apply(repo: &Repo, patch: &[u8], cached: bool, reverse: bool) -> Result<(), GitError> {
	if let Ok(text) = std::str::from_utf8(patch) {
		let options =
			stencil_vcs::ApplyOptions { cached, index_path: None, reverse, three_way: false };
		return Ok(repo.vcs()?.apply_patch(text, &options)?);
	}
	let mut args = vec!["apply", "--whitespace=nowarn"];
	if cached {
		args.push("--cached");
	}
	if reverse {
		args.push("--reverse");
	}
	args.push("-");
	repo.git_bytes(&args, Some(patch)).map(drop)
}

/// The partial patch of `path`'s section of `source` holding the picked
/// changes, keeping `anchor` intact; `Invalid` when nothing is picked or
/// the file is binary.
fn partial(
	source: &[u8],
	path: &str,
	sel: &[LineSel],
	anchor: Anchor,
) -> Result<Vec<u8>, GitError> {
	let sections = diff::sections(source);
	let patch = diff::parse(diff::pick(&sections, path));
	if patch.binary {
		return Err(GitError::Invalid(tr!("error.binary-lines", path = path)));
	}
	if !sel.iter().all(|pick| still_there(&patch, pick)) {
		return Err(GitError::Invalid(tr!("error.diff-changed", path = path)));
	}
	let picked: Vec<Vec<bool>> = patch.hunks.iter().map(|hunk| picks(hunk, sel)).collect();
	if !picked.iter().flatten().any(|&pick| pick) {
		return Err(GitError::Invalid(tr!("error.no-selected-lines", path = path)));
	}
	let whole = patch.hunks.iter().zip(&picked).all(|(hunk, picked)| {
		hunk
			.lines
			.iter()
			.zip(picked)
			.all(|(line, &pick)| pick || line.kind == LineKind::Context)
	});
	let mut out = header(&patch, anchor, whole);
	let mut delta = 0_i64;
	for (hunk, picked) in patch.hunks.iter().zip(&picked) {
		if picked.contains(&true) {
			let lines = fix_eol(&hunk_lines(hunk, picked, anchor));
			write_hunk(&mut out, hunk, &lines, anchor, &mut delta);
		}
	}
	Ok(out)
}

/// Whether `patch` still changes the line `pick` was made of. The file may
/// have changed since it was shown, and its line numbers name others now.
fn still_there(patch: &FilePatch<'_>, pick: &LineSel) -> bool {
	let Some(shown) = &pick.text else {
		return true;
	};
	let same_text = |bytes: &[u8]| {
		let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
		// It was shown in the file's own encoding, which only the view knows.
		bytes == shown.as_bytes() || Encoding::ALL.iter().any(|enc| enc.decode(bytes) == *shown)
	};
	patch.hunks.iter().flat_map(|hunk| &hunk.lines).any(|line| {
		let named = match (pick.new, line.kind) {
			(Some(no), LineKind::Added) => line.new == Some(no),
			(None, LineKind::Removed) => line.old.is_some() && line.old == pick.old,
			_ => false,
		};
		named && same_text(line.text)
	})
}

/// Per body line of `hunk`: whether `sel` picks it, directly or through
/// its pair partner.
fn picks(hunk: &PatchHunk<'_>, sel: &[LineSel]) -> Vec<bool> {
	let hits = |line: &PatchLine<'_>| match line.kind {
		LineKind::Removed => sel
			.iter()
			.any(|pick| pick.old.is_some() && pick.old == line.old),
		LineKind::Added => sel
			.iter()
			.any(|pick| pick.new.is_some() && pick.new == line.new),
		LineKind::Context => false,
	};
	let mut picked = vec![false; hunk.lines.len()];
	for block in diff::blocks(&hunk.lines) {
		if let Block::Change { removed, added } = block {
			for pair in 0..removed.len().max(added.len()) {
				let halves = [removed.get(pair), added.get(pair)];
				if halves.iter().flatten().any(|&&at| hits(&hunk.lines[at])) {
					for &at in halves.into_iter().flatten() {
						picked[at] = true;
					}
				}
			}
		}
	}
	picked
}

/// The source header, turned from a creation or deletion into a plain
/// modification when only part of the file's lines are picked and the
/// result would otherwise wrongly create or remove the file.
fn header(patch: &FilePatch<'_>, anchor: Anchor, whole: bool) -> Vec<u8> {
	let rewrite = !whole
		&& match anchor {
			Anchor::Old => patch.deletes(),
			Anchor::New => patch.creates(),
		};
	let named = |prefix: &[u8]| {
		patch
			.header
			.iter()
			.find_map(|line| line.strip_prefix(prefix))
			.unwrap_or_default()
	};
	let mut out = Vec::new();
	for &line in &patch.header {
		if rewrite && anchor == Anchor::Old && line.starts_with(b"deleted file mode") {
			continue;
		}
		if rewrite && anchor == Anchor::New && line.starts_with(b"new file mode") {
			continue;
		}
		if rewrite && anchor == Anchor::Old && line.starts_with(b"+++ ") {
			out.extend_from_slice(b"+++ ");
			out.extend(swap_prefix(named(b"--- "), b'a', b'b'));
		} else if rewrite && anchor == Anchor::New && line.starts_with(b"--- ") {
			out.extend_from_slice(b"--- ");
			out.extend(swap_prefix(named(b"+++ "), b'b', b'a'));
		} else {
			out.extend_from_slice(line);
		}
		out.push(b'\n');
	}
	out
}

/// `name` (possibly quoted) with its leading `from/` turned into `to/`.
fn swap_prefix(name: &[u8], from: u8, to: u8) -> Vec<u8> {
	let mut name = name.to_vec();
	let at = usize::from(name.first() == Some(&b'"'));
	if name.get(at) == Some(&from) && name.get(at + 1) == Some(&b'/') {
		name[at] = to;
	}
	name
}

/// The body of `hunk` with only `picked` changes, in pair order so a picked
/// addition lands where its partner was.
fn hunk_lines<'a>(hunk: &PatchHunk<'a>, picked: &[bool], anchor: Anchor) -> Vec<Out<'a>> {
	let mut out = Vec::with_capacity(hunk.lines.len());
	let mut push = |at: usize, unpicked_kept_on: Anchor| {
		let line = &hunk.lines[at];
		let kind = if picked[at] {
			line.kind
		} else if anchor == unpicked_kept_on {
			LineKind::Context
		} else {
			return;
		};
		out.push(Out { kind, text: line.text, no_eol: line.no_eol });
	};
	for block in diff::blocks(&hunk.lines) {
		match block {
			Block::Context(at) => push(at, anchor),
			Block::Change { removed, added } => {
				for pair in 0..removed.len().max(added.len()) {
					if let Some(&at) = removed.get(pair) {
						push(at, Anchor::Old);
					}
					if let Some(&at) = added.get(pair) {
						push(at, Anchor::New);
					}
				}
			},
		}
	}
	out
}

/// Keeps `\ No newline at end of file` only on each side's last line: a
/// marked line that stopped being last gains its newline, and a marked
/// context line followed by lines on one side only splits into a removal
/// and an addition that differ just in that newline.
fn fix_eol<'a>(lines: &[Out<'a>]) -> Vec<Out<'a>> {
	let mut fixed = Vec::with_capacity(lines.len() + 1);
	let (mut later_old, mut later_new) = (false, false);
	for &line in lines.iter().rev() {
		match line.kind {
			LineKind::Removed => fixed.push(Out { no_eol: line.no_eol && !later_old, ..line }),
			LineKind::Added => fixed.push(Out { no_eol: line.no_eol && !later_new, ..line }),
			LineKind::Context if !line.no_eol || later_old == later_new => {
				fixed.push(Out { no_eol: line.no_eol && !later_old, ..line });
			},
			LineKind::Context => {
				fixed.push(Out { kind: LineKind::Added, no_eol: !later_new, ..line });
				fixed.push(Out { kind: LineKind::Removed, no_eol: !later_old, ..line });
			},
		}
		later_old |= line.kind != LineKind::Added;
		later_new |= line.kind != LineKind::Removed;
	}
	fixed.reverse();
	fixed
}

/// Appends a recounted hunk of `lines`: the anchor side keeps its start,
/// the other side's start shifts by `delta`, the net line change of the
/// hunks written before (updated here).
fn write_hunk(
	out: &mut Vec<u8>,
	hunk: &PatchHunk<'_>,
	lines: &[Out<'_>],
	anchor: Anchor,
	delta: &mut i64,
) {
	let old_count = count(lines, LineKind::Added);
	let new_count = count(lines, LineKind::Removed);
	let (old_start, new_start) = match anchor {
		Anchor::Old => {
			let first = first_line(hunk.old_start, old_count) + *delta;
			(i64::from(hunk.old_start), start(first, new_count))
		},
		Anchor::New => {
			let first = first_line(hunk.new_start, new_count) - *delta;
			(start(first, old_count), i64::from(hunk.new_start))
		},
	};
	*delta += new_count - old_count;
	out.extend_from_slice(
		format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@").as_bytes(),
	);
	out.extend_from_slice(hunk.context());
	out.push(b'\n');
	for line in lines {
		out.push(match line.kind {
			LineKind::Context => b' ',
			LineKind::Removed => b'-',
			LineKind::Added => b'+',
		});
		out.extend_from_slice(line.text);
		out.push(b'\n');
		if line.no_eol {
			out.extend_from_slice(b"\\ No newline at end of file\n");
		}
	}
}

/// Lines of `lines` on the side that `other` is not on.
fn count(lines: &[Out<'_>], other: LineKind) -> i64 {
	lines
		.iter()
		.fold(0, |sum, line| sum + i64::from(line.kind != other))
}

/// The first line a hunk side covers (a header start names the line before
/// an empty side).
fn first_line(start: u32, count: i64) -> i64 {
	i64::from(start) + i64::from(count == 0)
}

/// The header start for a side whose first covered line is `first`.
fn start(first: i64, count: i64) -> i64 {
	first - i64::from(count == 0)
}

/// The unstaged changes of the tracked `paths` (one `git diff` call),
/// hunk by hunk; paths without an unstaged diff are left out.
pub fn unstaged_hunks(repo: &Repo, paths: &[String]) -> Result<Vec<FileHunks>, GitError> {
	if paths.is_empty() {
		return Ok(Vec::new());
	}
	let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
	let out = diff::git_diff(repo, &["--no-renames"], &refs)?;
	let sections = diff::sections(&out);
	Ok(paths
		.iter()
		.filter_map(|path| {
			let section = section_of(&sections, path)?;
			Some(file_hunks(path, &diff::parse(section)))
		})
		.collect())
}

/// The section whose `diff --git` line names `path` (plain or quoted).
fn section_of<'a>(sections: &[&'a [u8]], path: &str) -> Option<&'a [u8]> {
	let plain = format!("b/{path}");
	let quoted = format!("b/{path}\"");
	sections.iter().copied().find(|section| {
		let line = section
			.split(|&byte| byte == b'\n')
			.next()
			.unwrap_or_default();
		line.ends_with(plain.as_bytes()) || line.ends_with(quoted.as_bytes())
	})
}

/// `patch` as a [`FileHunks`] of `path`.
fn file_hunks(path: &str, patch: &FilePatch<'_>) -> FileHunks {
	let hunks = patch
		.hunks
		.iter()
		.filter_map(|hunk| {
			let changed: Vec<&PatchLine<'_>> = hunk
				.lines
				.iter()
				.filter(|line| line.kind != LineKind::Context)
				.collect();
			if changed.is_empty() {
				return None;
			}
			let lines = changed
				.iter()
				.map(|line| {
					let text = line.text.strip_suffix(b"\r").unwrap_or(line.text);
					let text = Some(String::from_utf8_lossy(text).into_owned());
					match line.kind {
						LineKind::Removed => LineSel { old: line.old, new: None, text },
						_ => LineSel { old: None, new: line.new, text },
					}
				})
				.collect();
			let change = changed
				.iter()
				.map(|line| {
					let sign = if line.kind == LineKind::Removed {
						'-'
					} else {
						'+'
					};
					format!("{sign}{}", String::from_utf8_lossy(line.text))
				})
				.collect::<Vec<_>>()
				.join("\n");
			Some(HunkLines { lines, change })
		})
		.collect();
	FileHunks { path: path.to_owned(), binary: patch.binary, deleted: patch.deletes(), hunks }
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::diff::tests::TempRepo;

	/// Picks the removed line `old`.
	const fn old(no: u32) -> LineSel {
		LineSel { old: Some(no), new: None, text: None }
	}

	/// Picks the added line `new`.
	const fn new(no: u32) -> LineSel {
		LineSel { old: None, new: Some(no), text: None }
	}

	/// The partial patch as text.
	fn build(source: &str, sel: &[LineSel], anchor: Anchor) -> String {
		String::from_utf8(partial(source.as_bytes(), "f", sel, anchor).unwrap()).unwrap()
	}

	/// The status lines of `temp`.
	fn status(temp: &TempRepo) -> String {
		temp.git(&["status", "--porcelain"])
	}

	/// Stages the picked `lines` of one `path`.
	fn stage_file(repo: &Repo, path: &str, lines: &[LineSel]) -> Result<(), GitError> {
		stage(repo, [(path, lines)])
	}

	const SOURCE: &str = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,4 @@ \
	                      ctx\n-a\n-b\n+A\n+B\n+C\n c\n@@ -20,1 +21,1 @@\n-x\n+y\n";

	#[test]
	fn forward_patch_keeps_old_side_and_pairs_halves() {
		let patch = build(SOURCE, &[new(2)], Anchor::Old);
		assert_eq!(
			patch,
			"diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@ ctx\n a\n-b\n+B\n c\n"
		);
		let patch = build(SOURCE, &[old(20)], Anchor::Old);
		assert!(patch.ends_with("@@ -20,1 +20,1 @@\n-x\n+y\n"), "{patch}");
	}

	#[test]
	fn reverse_patch_keeps_new_side_and_shifts_later_hunks() {
		let patch = build(SOURCE, &[new(3), new(21)], Anchor::New);
		assert!(
			patch.ends_with("@@ -1,3 +1,4 @@ ctx\n A\n B\n+C\n c\n@@ -20,1 +21,1 @@\n-x\n+y\n"),
			"{patch}"
		);
	}

	#[test]
	fn no_selection_is_invalid() {
		for sel in [&[][..], &[old(2), new(9)][..]] {
			let err = partial(b"@@ -1 +1 @@\n a\n", "f", sel, Anchor::Old).unwrap_err();
			assert!(matches!(err, GitError::Invalid(_)));
		}
		let err = partial(
			SOURCE.as_bytes(),
			"f",
			&[LineSel { old: Some(3), new: Some(4), text: None }],
			Anchor::Old,
		);
		assert!(matches!(err, Err(GitError::Invalid(_))));
	}

	#[test]
	fn eol_markers_stay_on_last_lines() {
		let source =
			"--- a/f\n+++ b/f\n@@ -1,2 +1,3 @@\n x\n-y\n\\ No newline at end of file\n+y\n+z\n";
		assert!(
			build(source, &[new(3)], Anchor::Old)
				.ends_with("@@ -1,2 +1,3 @@\n x\n-y\n\\ No newline at end of file\n+y\n+z\n")
		);
		let source = "--- a/f\n+++ b/f\n@@ -1,2 +1,1 @@\n-p\n-q\n+P\n\\ No newline at end of file\n";
		assert!(build(source, &[old(1)], Anchor::Old).ends_with("@@ -1,2 +1,2 @@\n-p\n+P\n q\n"));
	}

	#[test]
	fn stage_a_single_added_line() {
		let temp = TempRepo::new();
		temp.write("f", "a\nb\nc\n");
		temp.commit("base");
		temp.write("f", "a\nX\nb\nY\nc\nZ\n");
		stage_file(&temp.repo(), "f", &[new(4)]).unwrap();
		assert_eq!(temp.index("f"), "a\nb\nY\nc\n");
		assert_eq!(temp.read("f"), "a\nX\nb\nY\nc\nZ\n");
	}

	#[test]
	fn staging_one_half_of_a_replacement_stages_the_pair() {
		let temp = TempRepo::new();
		temp.write("f", "one\ntwo\nthree\n");
		temp.commit("base");
		temp.write("f", "one\nTWO\nthree\nfour\n");
		stage_file(&temp.repo(), "f", &[old(2)]).unwrap();
		assert_eq!(temp.index("f"), "one\nTWO\nthree\n");
	}

	#[test]
	fn unstage_one_line_keeps_the_rest_staged() {
		let temp = TempRepo::new();
		temp.write("f", "a\nb\nc\n");
		temp.commit("base");
		temp.write("f", "a\n1\nb\n2\nc\n3\n");
		temp.git(&["add", "f"]);
		unstage(&temp.repo(), "f", &[new(4)]).unwrap();
		assert_eq!(temp.index("f"), "a\n1\nb\nc\n3\n");
		assert_eq!(temp.read("f"), "a\n1\nb\n2\nc\n3\n");
	}

	#[test]
	fn discard_reverts_only_the_range() {
		let temp = TempRepo::new();
		let text = |edits: &[(usize, &str)]| -> String {
			(1..=12)
				.map(|n| {
					let edit = edits.iter().find(|(at, _)| *at == n);
					edit.map_or_else(|| format!("{n}\n"), |(_, text)| format!("{text}\n"))
				})
				.collect()
		};
		temp.write("f", text(&[]));
		temp.commit("base");
		temp.write("f", text(&[(2, "two"), (3, "three"), (11, "eleven")]));
		let range = [LineSel { old: Some(2), new: Some(2), text: None }, LineSel {
			old:  Some(3),
			new:  Some(3),
			text: None,
		}];
		discard(&temp.repo(), "f", &range).unwrap();
		assert_eq!(temp.read("f"), text(&[(11, "eleven")]));
		assert_eq!(temp.index("f"), text(&[]));
	}

	/// A pick made of an older diff touches nothing: its numbers name other
	/// lines now.
	#[test]
	fn a_pick_the_file_moved_under_is_refused() {
		let temp = TempRepo::new();
		temp.write("f", "a\nb\n");
		temp.commit("base");
		temp.write("f", "a\nmine\nb\n");
		let pick = [LineSel { old: None, new: Some(2), text: Some(String::from("mine")) }];
		temp.write("f", "a\nother\nmine\nb\n");
		let repo = temp.repo();
		for refused in [discard(&repo, "f", &pick), stage_file(&repo, "f", &pick)] {
			assert!(matches!(refused, Err(GitError::Invalid(_))), "{refused:?}");
		}
		assert_eq!(temp.read("f"), "a\nother\nmine\nb\n");
		assert_eq!(temp.index("f"), "a\nb\n");
		temp.write("f", "a\nmine\nb\n");
		discard(&repo, "f", &pick).unwrap();
		assert_eq!(temp.read("f"), "a\nb\n");
	}

	#[test]
	fn unstaged_hunks_stage_one_hunk_of_several_files() {
		let temp = TempRepo::new();
		let numbered = |edits: &[(usize, &str)]| -> String {
			(1..=20)
				.map(|n| {
					let edit = edits.iter().find(|(at, _)| *at == n);
					edit.map_or_else(|| format!("{n}\n"), |(_, text)| format!("{text}\n"))
				})
				.collect()
		};
		temp.write("a", numbered(&[]));
		temp.write("gone", "bye\n");
		temp.commit("base");
		temp.write("a", numbered(&[(2, "two"), (18, "eighteen")]));
		std::fs::remove_file(temp.dir.join("gone")).unwrap();
		let paths = [String::from("a"), String::from("gone"), String::from("clean")];
		let files = unstaged_hunks(&temp.repo(), &paths).unwrap();
		assert_eq!(files.len(), 2, "clean paths are left out");
		let (a, gone) = (&files[0], &files[1]);
		assert_eq!((a.path.as_str(), a.deleted, a.hunks.len()), ("a", false, 2));
		assert_eq!(a.hunks[1].change, "-18\n+eighteen");
		assert!(gone.deleted);
		assert_eq!(gone.hunks[0].change, "-bye");
		// Staging the second hunk's picks stages exactly that hunk.
		stage_file(&temp.repo(), "a", &a.hunks[1].lines).unwrap();
		assert_eq!(temp.index("a"), numbered(&[(18, "eighteen")]));
	}

	#[test]
	fn staging_several_files_takes_every_files_lines_or_none() {
		let temp = TempRepo::new();
		temp.write("a", "a\n");
		temp.write("b", "b\n");
		temp.commit("base");
		temp.write("a", "a\nA\n");
		temp.write("b", "b\nB\n");
		let repo = temp.repo();
		// `b` picks nothing it changed: `a`'s lines stay unstaged too.
		let refused = stage(&repo, [("a", &[new(2)][..]), ("b", &[new(9)][..])]);
		assert!(matches!(refused, Err(GitError::Invalid(_))), "{refused:?}");
		assert_eq!(status(&temp), " M a\n M b\n");
		stage(&repo, [("a", &[new(2)][..]), ("b", &[new(2)][..])]).unwrap();
		assert_eq!(status(&temp), "M  a\nM  b\n");
	}

	#[test]
	fn stage_lines_of_an_untracked_file() {
		let temp = TempRepo::new();
		temp.write("base", "x\n");
		temp.commit("base");
		temp.write("dir/new.txt", "l1\nl2\nl3\n");
		stage_file(&temp.repo(), "dir/new.txt", &[new(1), new(3)]).unwrap();
		assert_eq!(temp.index("dir/new.txt"), "l1\nl3\n");
		assert_eq!(status(&temp), "AM dir/new.txt\n");
	}

	#[test]
	fn line_staging_works_before_the_first_commit() {
		let temp = TempRepo::new();
		temp.write("n", "a\nb\n");
		let repo = temp.repo();
		stage_file(&repo, "n", &[new(2)]).unwrap();
		assert_eq!(temp.index("n"), "b\n");
		let req = crate::model::DiffRequest {
			path:       String::from("n"),
			old_path:   None,
			scope:      crate::model::Scope::Staged,
			whitespace: Default::default(),
		};
		assert_eq!(crate::diff::diff(&repo, &req).unwrap().adds, 1);
		unstage(&repo, "n", &[new(1)]).unwrap();
		assert_eq!(status(&temp), "?? n\n");
	}

	#[test]
	fn discard_part_of_an_untracked_file_keeps_it_untracked() {
		let temp = TempRepo::new();
		temp.write("base", "x\n");
		temp.commit("base");
		temp.write("n", "a\nb\nc\n");
		discard(&temp.repo(), "n", &[new(2)]).unwrap();
		assert_eq!(temp.read("n"), "a\nc\n");
		assert_eq!(status(&temp), "?? n\n");
	}

	#[test]
	fn stage_part_of_a_deletion_keeps_the_file() {
		let temp = TempRepo::new();
		temp.write("f", "a\nb\nc\n");
		temp.commit("base");
		std::fs::remove_file(temp.dir.join("f")).unwrap();
		stage_file(&temp.repo(), "f", &[old(2)]).unwrap();
		assert_eq!(temp.index("f"), "a\nc\n");
		stage_file(&temp.repo(), "f", &[old(1), old(2)]).unwrap();
		assert_eq!(status(&temp), "D  f\n");
	}

	#[test]
	fn unstage_part_of_a_new_file_keeps_it_added() {
		let temp = TempRepo::new();
		temp.write("base", "x\n");
		temp.commit("base");
		temp.write("n", "x\ny\n");
		temp.git(&["add", "n"]);
		unstage(&temp.repo(), "n", &[new(1)]).unwrap();
		assert_eq!(temp.index("n"), "y\n");
		unstage(&temp.repo(), "n", &[new(1)]).unwrap();
		assert_eq!(status(&temp), "?? n\n");
	}

	#[test]
	fn stage_after_a_line_without_newline() {
		let temp = TempRepo::new();
		temp.write("f", "x\ny");
		temp.commit("base");
		temp.write("f", "x\ny\nz\n");
		stage_file(&temp.repo(), "f", &[new(3)]).unwrap();
		assert_eq!(temp.index("f"), "x\ny\nz\n");
	}
}

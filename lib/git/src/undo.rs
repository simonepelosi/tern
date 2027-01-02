//! The undo journal: what an undoable [`crate::ops::Op`] changed, enough
//! to reverse it ([`undo`]) and to replay it ([`redo`]).
//!
//! | op | record | undo | redo |
//! |---|---|---|---|
//! | commit, amend, reword | `Head` soft | `reset --soft before` | `reset --soft after` |
//! | merge, fast-forward, pull, rebase, cherry-pick, revert | `Head` hard | `reset --keep before` | `reset --keep after` |
//! | reset | `Head` with its mode, `--keep` for `--hard` | `reset --<mode> before` | `reset --<mode> after` |
//! | checkout | `Checkout` | check out `previous` | check out `target` |
//! | create branch | `BranchCreate` | back to `previous`, delete the branch if it still points at `target` | recreate and check out |
//! | delete branches | `BranchDelete` | recreate each at its tip, all or none, tracking its upstream again | delete again |
//! | rename branch | `BranchRename` | rename back | rename again |
//! | discard | `Discard` | put the files back | discard them again |
//!
//! Neither direction overwrites uncommitted changes or commits made since:
//! they refuse with what is in the way.

#[cfg(native)]
use std::fmt::Write as _;

#[cfg(native)]
use stencil_hash::HashSet;
use stencil_i18n::tr;

use crate::model::{Record, short};
#[cfg(native)]
use crate::{
	GitError, Repo,
	model::ResetMode,
	ops::{
		capture_discard_backup, current_branch, delete_branches, git, git_input, in_progress,
		operand, reset_keep, rev, staged_paths, switch_to,
	},
};

/// Commit subject used for hidden backup commits created by
/// [`crate::ops::Op::UnstageAndDiscard`] so [`undo`] restores both staged index
/// entries (`<stash>^2`) and worktree files (`<stash>`).
#[cfg(native)]
pub(crate) const UNSTAGE_DISCARD_BACKUP_SUBJECT: &str = "Unstage and discard backup";

/// Whether `stash` is a hidden backup commit written by
/// [`crate::ops::Op::UnstageAndDiscard`].
#[cfg(native)]
fn is_unstage_discard_backup(repo: &Repo, stash: &str) -> bool {
	git(repo, &["log", "-n1", "--format=%s", "--end-of-options", stash, "--"])
		.is_ok_and(|subject| subject.trim() == UNSTAGE_DISCARD_BACKUP_SUBJECT)
}

/// Conditions guarding whether Git undo and redo may run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoGuard {
	/// The repository has finished loading and is open for mutations.
	pub repo_open: bool,
	/// A merge, rebase, cherry-pick or revert is stopped half way.
	pub operation_in_progress: bool,
	/// An interactive rebase is running.
	pub interactive_rebase_in_progress: bool,
	/// A destructive batch operation (such as multi-branch deletion or an
	/// in-flight undo/redo) is currently running.
	pub destructive_batch_in_progress: bool,
}

impl UndoGuard {
	/// Whether undo and redo are permitted under the current repository state.
	#[must_use]
	pub const fn allows_undo_redo(self) -> bool {
		self.repo_open
			&& !self.operation_in_progress
			&& !self.interactive_rebase_in_progress
			&& !self.destructive_batch_in_progress
	}

	/// Whether a rebase or another stopped operation blocks undo and redo.
	#[must_use]
	pub const fn rebase_in_progress(self) -> bool {
		self.operation_in_progress || self.interactive_rebase_in_progress
	}
}

/// Concise human-readable description of undoing `record`, suitable for toolbar
/// tooltips (`Undo commit (a1b2c3d)`).
#[must_use]
pub fn preview_undo(record: &Record) -> String {
	preview(record, false)
}

/// Concise human-readable description of redoing `record`, suitable for toolbar
/// tooltips (`Redo commit (d4e5f6a)`).
#[must_use]
pub fn preview_redo(record: &Record) -> String {
	preview(record, true)
}

fn preview(record: &Record, redo: bool) -> String {
	match record {
		Record::Head { before, after, label, .. } => {
			let name = match label.as_str() {
				"amend" => tr!("record.amend"),
				"commit" => tr!("record.commit"),
				"reword" => tr!("record.reword"),
				"fast-forward" => tr!("record.fast-forward"),
				"merge" => tr!("operation.merge"),
				"rebase" => tr!("operation.rebase"),
				"cherry-pick" => tr!("operation.cherry-pick"),
				"revert" => tr!("operation.revert"),
				"reset" => tr!("record.reset"),
				"pull" => tr!("record.pull"),
				other => std::borrow::Cow::Borrowed(other),
			};
			let target = if redo { after } else { before };
			if target.is_empty() {
				tr!("undo.preview-head-plain", redo = redo, name = name)
			} else {
				tr!("undo.preview-head", redo = redo, name = name, target = short_ref(target))
			}
		},
		Record::Checkout { target, .. } => {
			tr!("undo.preview-checkout", redo = redo, target = short_ref(target))
		},
		Record::BranchCreate { branch, .. } => {
			tr!("undo.preview-create-branch", redo = redo, branch = branch)
		},
		Record::BranchDelete { branches, .. } => match branches.as_slice() {
			[(branch, _)] => tr!("undo.preview-delete-branch", redo = redo, branch = branch),
			all => tr!("undo.preview-delete-branches", redo = redo, count = all.len()),
		},
		Record::BranchRename { from, to } => {
			tr!("undo.preview-rename", redo = redo, from = from, to = to)
		},
		Record::Discard { paths, .. } => match paths.as_slice() {
			[path] => tr!("undo.preview-discard-file", redo = redo, path = path),
			all => tr!("undo.preview-discard-files", redo = redo, count = all.len()),
		},
	}
}

/// Abbreviates full hex commit object ids to 7 characters while keeping branch
/// names intact.
fn short_ref(value: &str) -> &str {
	if value.len() >= 40 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
		short(value)
	} else {
		value
	}
}

/// Reverses `record`.
///
/// # Errors
/// The git error; a branch that moved since the record refuses deletion.
#[cfg(native)]
pub fn undo(repo: &Repo, record: &Record) -> Result<(), GitError> {
	match record {
		Record::Head { before, after, mode, .. } => move_head(repo, *mode, after, before),
		Record::Checkout { previous, .. } => switch_to(repo, previous),
		Record::BranchCreate { branch, target, previous } => {
			let branch = operand(branch)?;
			if current_branch(repo)?.as_deref() == Some(branch) {
				switch_to(repo, previous)?;
			}
			match rev(repo, &format!("refs/heads/{branch}"))? {
				None => Ok(()),
				Some(tip) if tip == *target => delete(repo, branch),
				Some(_) => Err(GitError::Invalid(tr!("error.undo-moved-branch", branch = branch))),
			}
		},
		Record::BranchDelete { branches, upstreams } => {
			// One transaction: a branch recreated since fails the lot. NUL
			// separates each protocol field, not just each command.
			let mut script = String::new();
			for (branch, target) in branches {
				if branch.contains(['\n', '\r', '\0']) || target.contains(['\n', '\r', '\0']) {
					return Err(GitError::Invalid(tr!("error.invalid-undo-ref").into_owned()));
				}
				let _ = write!(script, "create refs/heads/{branch}\0{target}\0");
			}
			git_input(repo, &["update-ref", "--stdin", "-z"], Some(script.as_bytes()))?;
			// Deleting dropped what each tracked: it tracks it again.
			for up in upstreams {
				git(repo, &["config", "--", &format!("branch.{}.remote", up.branch), &up.remote])?;
				git(repo, &["config", "--", &format!("branch.{}.merge", up.branch), &up.merge])?;
			}
			Ok(())
		},
		Record::BranchRename { from, to } => rename(repo, to, from),
		Record::Discard { stash, paths } => {
			let stash = stash.trim();
			if stash.len() < 4 || !stash.bytes().all(|b| b.is_ascii_hexdigit()) {
				return Err(GitError::Invalid(tr!("error.invalid-undo-stash").into_owned()));
			}
			if paths.is_empty() {
				git(repo, &["stash", "apply", stash])?;
				return Ok(());
			}
			// Verify the hidden backup commit still exists, then restore only
			// the recorded worktree paths directly from `<stash>` / `<stash>^3`
			// without touching the index (unless the backup came from
			// `UnstageAndDiscard`, which also restores `<stash>^2` to the index).
			let commit_spec = format!("{stash}^{{commit}}");
			git(repo, &["rev-parse", "--verify", "-q", &commit_spec])?;
			let restore_index = is_unstage_discard_backup(repo, stash);
			refuse_edited(repo, stash, paths, restore_index)?;
			let index_tree = format!("{stash}^2");
			let has_index_tree = restore_index
				&& git(repo, &["rev-parse", "--verify", "-q", &format!("{index_tree}^{{commit}}")])
					.is_ok();
			let parent_tree = format!("{stash}^1");
			let untracked_tree = format!("{stash}^3");
			let has_untracked_tree =
				git(repo, &["rev-parse", "--verify", "-q", &format!("{untracked_tree}^{{commit}}")])
					.is_ok();

			let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
			let index_paths = if has_index_tree {
				ls_tree_paths(repo, &index_tree, &path_refs)?
			} else {
				TreePaths::default()
			};
			let stash_paths = ls_tree_paths(repo, stash, &path_refs)?;

			let missing_from_stash: Vec<&str> = path_refs
				.iter()
				.copied()
				.filter(|p| !stash_paths.matches(p))
				.collect();
			let untracked_paths = if has_untracked_tree && !missing_from_stash.is_empty() {
				ls_tree_paths(repo, &untracked_tree, &missing_from_stash)?
			} else {
				TreePaths::default()
			};
			let need_parent_check: Vec<&str> = missing_from_stash
				.iter()
				.copied()
				.filter(|p| !untracked_paths.matches(p) && !index_paths.matches(p))
				.collect();
			let parent_paths = if need_parent_check.is_empty() {
				TreePaths::default()
			} else {
				ls_tree_paths(repo, &parent_tree, &need_parent_check)?
			};

			if has_index_tree {
				let mut restore_staged = Vec::new();
				let mut rm_cached = Vec::new();
				for &p in &path_refs {
					if index_paths.matches(p) {
						restore_staged.push(p);
					} else {
						rm_cached.push(p);
					}
				}
				run_chunked_paths(
					repo,
					&["--literal-pathspecs", "restore", "--source", &index_tree, "--staged", "--"],
					&restore_staged,
				)?;
				run_chunked_paths(
					repo,
					&["--literal-pathspecs", "rm", "--cached", "-q", "--ignore-unmatch", "--"],
					&rm_cached,
				)?;
			}

			let mut restore_stash = Vec::new();
			let mut restore_untracked = Vec::new();
			let mut remove_worktree = Vec::new();
			for &p in &path_refs {
				if stash_paths.matches(p) {
					restore_stash.push(p);
				} else if has_untracked_tree && untracked_paths.matches(p) {
					restore_untracked.push(p);
				} else if index_paths.matches(p) || parent_paths.matches(p) {
					remove_worktree.push(p);
				}
			}

			run_chunked_paths(
				repo,
				&["--literal-pathspecs", "restore", "--source", stash, "--worktree", "--"],
				&restore_stash,
			)?;
			run_chunked_paths(
				repo,
				&["--literal-pathspecs", "restore", "--source", &untracked_tree, "--worktree", "--"],
				&restore_untracked,
			)?;
			for p in remove_worktree {
				match repo.abs(p) {
					Ok(abs) => match std::fs::symlink_metadata(&abs) {
						Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&abs)?,
						Ok(_) => std::fs::remove_file(&abs)?,
						Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
						Err(error) => return Err(error.into()),
					},
					Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
					Err(error) => return Err(error.into()),
				}
			}
			Ok(())
		},
	}
}

/// Replays `record`.
///
/// # Errors
/// The git error.
#[cfg(native)]
pub fn redo(repo: &Repo, record: &Record) -> Result<(), GitError> {
	match record {
		Record::Head { before, after, mode, .. } => move_head(repo, *mode, before, after),
		Record::Checkout { target, .. } => switch_to(repo, target),
		Record::BranchCreate { branch, target, .. } => {
			git(repo, &["switch", "-c", operand(branch)?, "--", operand(target)?])?;
			Ok(())
		},
		Record::BranchDelete { branches, .. } => {
			delete_branches(repo, branches.iter().map(|(branch, _)| branch.as_str()))?;
			Ok(())
		},
		Record::BranchRename { from, to } => rename(repo, from, to),
		Record::Discard { stash, paths } => {
			let stash = operand(stash.trim())?;
			let staged_too = is_unstage_discard_backup(repo, stash);
			// Only what the first discard backed up: later edits have no copy.
			let current = capture_discard_backup(repo, paths, staged_too)?;
			let same = |old: &str, new: &str| {
				let mut args = vec!["--literal-pathspecs", "diff", "--quiet", old, new, "--"];
				args.extend(paths.iter().map(String::as_str));
				git(repo, &args).is_ok()
			};
			let unchanged = current.is_some_and(|current| {
				same(stash, &current)
					&& (!staged_too || same(&format!("{stash}^2"), &format!("{current}^2")))
			});
			if !unchanged {
				return Err(GitError::Invalid(tr!("error.redo-discard-changed").into_owned()));
			}
			let mut no_stash = repo.clone();
			no_stash.config.auto_stash = false;
			let op = if staged_too {
				crate::ops::Op::UnstageAndDiscard(paths.clone())
			} else {
				crate::ops::Op::Discard(paths.clone())
			};
			crate::ops::execute(&no_stash, &op)?;
			Ok(())
		},
	}
}

/// Maximum pathspecs passed per batched `git ls-tree` / `git restore` / `git
/// rm` invocation when undoing [`Record::Discard`], staying safely below OS
/// command-line length limits.
#[cfg(native)]
const DISCARD_PATH_CHUNK: usize = 256;

/// Paths present in a git tree, supporting O(1) lookup for both exact files
/// and directory pathspecs.
#[cfg(native)]
#[derive(Default)]
struct TreePaths {
	files: HashSet<String>,
	dirs:  HashSet<String>,
}

#[cfg(native)]
impl TreePaths {
	fn matches(&self, path: &str) -> bool {
		let norm = path.trim_end_matches('/');
		self.files.contains(path) || self.files.contains(norm) || self.dirs.contains(norm)
	}
}

/// Lists all paths under `tree` matching `paths` using at most one
/// `git ls-tree -r -z --name-only` call per [`DISCARD_PATH_CHUNK`] paths.
#[cfg(native)]
fn ls_tree_paths(repo: &Repo, tree: &str, paths: &[&str]) -> Result<TreePaths, GitError> {
	let mut out_paths = TreePaths::default();
	if paths.is_empty() {
		return Ok(out_paths);
	}
	for chunk in paths.chunks(DISCARD_PATH_CHUNK) {
		let mut args = Vec::with_capacity(7 + chunk.len());
		args.extend(["--literal-pathspecs", "ls-tree", "-r", "-z", "--name-only", tree, "--"]);
		args.extend_from_slice(chunk);
		let raw = git(repo, &args)?;
		for entry in raw.split('\0').filter(|s| !s.is_empty()) {
			out_paths.files.insert(entry.to_owned());
			let mut cur = entry;
			while let Some((dir, _)) = cur.rsplit_once('/') {
				if !out_paths.dirs.insert(dir.to_owned()) {
					break;
				}
				cur = dir;
			}
		}
	}
	Ok(out_paths)
}

/// Runs `prefix` followed by chunked `paths` (at most [`DISCARD_PATH_CHUNK`]
/// per invocation); no-op when `paths` is empty.
#[cfg(native)]
fn run_chunked_paths(repo: &Repo, prefix: &[&str], paths: &[&str]) -> Result<(), GitError> {
	for chunk in paths.chunks(DISCARD_PATH_CHUNK) {
		let mut args = Vec::with_capacity(prefix.len() + chunk.len());
		args.extend_from_slice(prefix);
		args.extend_from_slice(chunk);
		git(repo, &args)?;
	}
	Ok(())
}

/// Refuses to restore the discarded `paths` over changes made to them since.
#[cfg(native)]
fn refuse_edited(
	repo: &Repo,
	stash: &str,
	paths: &[String],
	staged_too: bool,
) -> Result<(), GitError> {
	for chunk in paths.chunks(DISCARD_PATH_CHUNK) {
		let mut args = vec!["--literal-pathspecs", "status", "--porcelain", "-z", "--no-renames"];
		args.extend(["--untracked-files=all", "--ignored", "--"]);
		args.extend(chunk.iter().map(String::as_str));
		let status = git(repo, &args)?;
		for entry in status.split('\0') {
			let Some((state, path)) = entry.split_at_checked(3) else {
				continue;
			};
			let clean =
				matches!(state.as_bytes(), [staged, b' ', _] if !staged_too || *staged == b' ');
			if !clean {
				return Err(GitError::Invalid(tr!(
					"error.undo-discard-changed",
					path = path,
					id = short(stash)
				)));
			}
		}
	}
	Ok(())
}

/// Moves `HEAD` from the commit `from`, where the recorded change left it, to
/// `to`; `Hard` takes the worktree along but no uncommitted change.
#[cfg(native)]
fn move_head(repo: &Repo, mode: ResetMode, from: &str, to: &str) -> Result<(), GitError> {
	let (from, to) = (operand(from)?, operand(to)?);
	if in_progress(repo)?.is_some() {
		return Err(GitError::Invalid(tr!("error.undo-during-operation").into_owned()));
	}
	if rev(repo, "HEAD")?.as_deref() != Some(from) {
		return Err(GitError::Invalid(tr!("error.undo-moved-head").into_owned()));
	}
	match mode {
		ResetMode::Soft => {},
		// Unstages everything: refused when that loses a staged version.
		ResetMode::Mixed => {
			staged_paths(repo)?;
		},
		ResetMode::Hard => return reset_keep(repo, to),
	}
	git(repo, &["reset", "-q", &format!("--{}", mode.as_str()), to, "--"])?;
	Ok(())
}

/// Force-deletes local branch `branch`.
#[cfg(native)]
fn delete(repo: &Repo, branch: &str) -> Result<(), GitError> {
	git(repo, &["branch", "-D", "--", branch])?;
	Ok(())
}

/// Renames local branch `from` to `to`.
#[cfg(native)]
fn rename(repo: &Repo, from: &str, to: &str) -> Result<(), GitError> {
	git(repo, &["branch", "-m", "--", operand(from)?, operand(to)?])?;
	Ok(())
}

#[cfg(test)]
mod guard_and_preview_tests {
	use stencil_i18n::{Locale, with_locale};

	use super::*;
	use crate::model::ResetMode;

	#[test]
	fn undo_guard_enforces_all_safety_rules() {
		let open = UndoGuard {
			repo_open: true,
			operation_in_progress: false,
			interactive_rebase_in_progress: false,
			destructive_batch_in_progress: false,
		};
		assert!(open.allows_undo_redo());
		assert!(!open.rebase_in_progress());

		assert!(!UndoGuard { repo_open: false, ..open }.allows_undo_redo());
		let stopped = UndoGuard { operation_in_progress: true, ..open };
		assert!(!stopped.allows_undo_redo());
		assert!(stopped.rebase_in_progress());

		let interactive = UndoGuard { interactive_rebase_in_progress: true, ..open };
		assert!(!interactive.allows_undo_redo());
		assert!(interactive.rebase_in_progress());

		assert!(!UndoGuard { destructive_batch_in_progress: true, ..open }.allows_undo_redo());
	}

	#[test]
	fn preview_labels_format_all_record_variants_cleanly() {
		let before = "1111111222222222222222222222222222222222".to_owned();
		let after = "aaaaaaa999999999999999999999999999999999".to_owned();
		with_locale(Locale::EN, || {
			let head = Record::Head {
				before: before.clone(),
				after:  after.clone(),
				mode:   ResetMode::Soft,
				label:  String::from("commit"),
			};
			assert_eq!(preview_undo(&head), "Undo commit (1111111)");
			assert_eq!(preview_redo(&head), "Redo commit (aaaaaaa)");

			let head_empty = Record::Head {
				before: String::new(),
				after:  String::new(),
				mode:   ResetMode::Hard,
				label:  String::from("merge"),
			};
			assert_eq!(preview_undo(&head_empty), "Undo merge");
			assert_eq!(preview_redo(&head_empty), "Redo merge");

			let checkout_branch = Record::Checkout {
				previous: String::from("main"),
				target:   String::from("feature/long-branch-name"),
			};
			assert_eq!(preview_undo(&checkout_branch), "Undo checkout feature/long-branch-name");
			assert_eq!(preview_redo(&checkout_branch), "Redo checkout feature/long-branch-name");

			let checkout_sha =
				Record::Checkout { previous: String::from("main"), target: after.clone() };
			assert_eq!(preview_undo(&checkout_sha), "Undo checkout aaaaaaa");
			assert_eq!(preview_redo(&checkout_sha), "Redo checkout aaaaaaa");

			let create = Record::BranchCreate {
				branch:   String::from("topic/nav"),
				target:   after.clone(),
				previous: String::from("main"),
			};
			assert_eq!(preview_undo(&create), "Undo create branch topic/nav");
			assert_eq!(preview_redo(&create), "Redo create branch topic/nav");

			let del_one = Record::BranchDelete {
				branches:  vec![(String::from("old"), before.clone())],
				upstreams: Vec::new(),
			};
			assert_eq!(preview_undo(&del_one), "Undo delete branch old");
			assert_eq!(preview_redo(&del_one), "Redo delete branch old");

			let del_many = Record::BranchDelete {
				branches:  vec![(String::from("a"), before.clone()), (String::from("b"), after)],
				upstreams: Vec::new(),
			};
			assert_eq!(preview_undo(&del_many), "Undo delete 2 branches");
			assert_eq!(preview_redo(&del_many), "Redo delete 2 branches");

			let rename = Record::BranchRename { from: String::from("old"), to: String::from("new") };
			assert_eq!(preview_undo(&rename), "Undo rename old → new");
			assert_eq!(preview_redo(&rename), "Redo rename old → new");

			let discard_one =
				Record::Discard { stash: before.clone(), paths: vec![String::from("src/lib.rs")] };
			assert_eq!(preview_undo(&discard_one), "Undo discard src/lib.rs");
			assert_eq!(preview_redo(&discard_one), "Redo discard src/lib.rs");

			let discard_many = Record::Discard {
				stash: before,
				paths: vec![String::from("a.rs"), String::from("b.rs")],
			};
			assert_eq!(preview_undo(&discard_many), "Undo discard 2 files");
			assert_eq!(preview_redo(&discard_many), "Redo discard 2 files");
		});
	}
}

#[cfg(all(test, native))]
mod tests {
	use super::*;
	use crate::ops::{Op, execute, local_exists, tests::TempRepo};

	/// The record `op` returns.
	fn record_of(t: &TempRepo, op: Op) -> Record {
		t.exec(op).record.expect("undoable op records")
	}

	#[test]
	fn commit_round_trip() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("b.txt", "b\n");
		t.exec(Op::StageAll);
		let op = Op::Commit {
			summary:   String::from("b"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		let record = record_of(&t, op);
		let second = t.head();

		// Through `execute`, as the worker runs it.
		assert_eq!(t.exec(Op::Undo(record.clone())).message, "Undid commit");
		assert_eq!(t.head(), first);
		assert_eq!(t.staged(), ["b.txt"]);
		redo(&t.repo, &record).unwrap();
		assert_eq!(t.head(), second);
		assert!(t.staged().is_empty());
	}

	#[test]
	fn checkout_round_trip() {
		let t = TempRepo::with_commit();
		t.git(&["branch", "feature"]);
		let record = record_of(&t, Op::Checkout(String::from("feature")));
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.branch().as_deref(), Some("main"));
		redo(&t.repo, &record).unwrap();
		assert_eq!(t.branch().as_deref(), Some("feature"));

		// A detached checkout goes back to the branch and forward to the commit.
		let first = t.head();
		let record = record_of(&t, Op::CheckoutDetached(first.clone()));
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.branch().as_deref(), Some("feature"));
		redo(&t.repo, &record).unwrap();
		assert_eq!(t.branch(), None);
		assert_eq!(t.head(), first);
	}

	#[test]
	fn reset_hard_round_trip() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		let second = t.commit("second");
		let record = record_of(&t, Op::Reset { to: first.clone(), mode: ResetMode::Hard });
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.head(), second);
		assert_eq!(t.read("a.txt").as_deref(), Some("two\n"));
		redo(&t.repo, &record).unwrap();
		assert_eq!(t.head(), first);
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
	}

	#[test]
	fn undoing_a_merge_keeps_uncommitted_changes() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("mine.txt", "mine\n");
		t.write("staged.txt", "s\n");
		let before = t.commit("files");
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "side\n");
		t.commit("side");
		t.git(&["switch", "-q", "main"]);
		t.write("mine.txt", "work in progress\n");
		t.write("staged.txt", "staged work\n");
		t.exec(Op::Stage(vec![String::from("staged.txt")]));
		let record = record_of(&t, Op::Merge(String::from("side")));
		let merged = t.head();

		t.exec(Op::Undo(record.clone()));
		assert_eq!(t.head(), before);
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("mine.txt").as_deref(), Some("work in progress\n"));
		assert_eq!(t.staged(), ["staged.txt"]);

		// A change to a file the merge touched is in the way.
		t.write("a.txt", "precious\n");
		let refused = execute(&t.repo, &Op::Redo(record.clone()));
		assert!(matches!(refused, Err(GitError::Invalid(_))), "{refused:?}");
		assert_eq!(t.head(), before);
		assert_eq!(t.read("a.txt").as_deref(), Some("precious\n"));
		assert_eq!(t.staged(), ["staged.txt"]);

		t.git(&["checkout", "--", "a.txt"]);
		t.exec(Op::Redo(record));
		assert_eq!(t.head(), merged);
		assert_eq!(t.read("mine.txt").as_deref(), Some("work in progress\n"));
	}

	#[test]
	fn undo_refuses_to_drop_later_commits_and_staged_versions() {
		let t = TempRepo::with_commit();
		t.write("b.txt", "b\n");
		t.commit("b");
		let first = t.rev("HEAD~1");
		let record = record_of(&t, Op::Reset { to: first, mode: ResetMode::Hard });

		t.write("a.txt", "staged\n");
		t.git(&["add", "a.txt"]);
		t.write("a.txt", "staged and more\n");
		assert!(matches!(undo(&t.repo, &record), Err(GitError::Invalid(_))));
		assert_eq!(t.git(&["show", ":a.txt"]), "staged\n");

		// Committed in a terminal since.
		let later = t.commit("later");
		assert!(matches!(undo(&t.repo, &record), Err(GitError::Invalid(_))));
		assert_eq!(t.head(), later);
	}

	#[test]
	fn undo_and_redo_of_a_discard_keep_later_edits() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("a.txt", "first\n");
		let record = record_of(&t, Op::Discard(vec![String::from("a.txt")]));

		t.write("a.txt", "second\n");
		assert!(matches!(undo(&t.repo, &record), Err(GitError::Invalid(_))));
		assert_eq!(t.read("a.txt").as_deref(), Some("second\n"));

		t.git(&["checkout", "--", "a.txt"]);
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.read("a.txt").as_deref(), Some("first\n"));
		t.write("a.txt", "third\n");
		assert!(matches!(redo(&t.repo, &record), Err(GitError::Invalid(_))));
		assert_eq!(t.read("a.txt").as_deref(), Some("third\n"));
	}

	#[test]
	fn create_branch_round_trip() {
		let t = TempRepo::with_commit();
		let record = record_of(&t, Op::CreateBranch { name: String::from("x"), at: None });
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert!(!local_exists(&t.repo, "x").unwrap());
		redo(&t.repo, &record).unwrap();
		assert_eq!(t.branch().as_deref(), Some("x"));

		// Once the branch has moved, undo returns to `previous` but keeps it.
		t.write("x.txt", "x\n");
		let tip = t.commit("on x");
		let moved = undo(&t.repo, &record);
		assert!(matches!(moved, Err(GitError::Invalid(_))));
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert_eq!(t.rev("x"), tip);
	}

	#[test]
	fn delete_branches_round_trip() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.git(&["branch", "feature/a"]);
		t.write("a.txt", "two\n");
		let second = t.commit("second");
		t.git(&["branch", "feature/b"]);
		let names = vec![String::from("feature/a"), String::from("feature/b")];
		let record = record_of(&t, Op::DeleteBranches(names));
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.rev("feature/a"), first);
		assert_eq!(t.rev("feature/b"), second);
		assert_eq!(t.branch().as_deref(), Some("main"));
		redo(&t.repo, &record).unwrap();
		assert!(!local_exists(&t.repo, "feature/a").unwrap());
		assert!(!local_exists(&t.repo, "feature/b").unwrap());

		// One branch recreated since: undo restores none of them.
		t.git(&["branch", "feature/b"]);
		assert!(undo(&t.repo, &record).is_err());
		assert!(!local_exists(&t.repo, "feature/a").unwrap());
	}

	#[test]
	fn undo_rejects_malformed_ref_fields_before_restoring_any_branch() {
		let t = TempRepo::with_commit();
		let head = t.head();
		for byte in ['\n', '\r', '\0'] {
			for invalid in [
				(format!("topic{byte}"), head.clone()),
				(String::from("topic"), format!("{head}{byte}")),
			] {
				let record = Record::BranchDelete {
					branches:  vec![(String::from("valid"), head.clone()), invalid],
					upstreams: Vec::new(),
				};
				let result = undo(&t.repo, &record);
				assert!(matches!(result, Err(GitError::Invalid(_))), "{record:?}: {result:?}");
				assert!(!local_exists(&t.repo, "valid").unwrap());
				assert!(!local_exists(&t.repo, "topic").unwrap());
			}
		}
	}

	#[test]
	fn undo_and_redo_reject_options_in_journal_revisions() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "local edit\n");
		let reset = Record::Head {
			before: "--hard".into(),
			after:  "--hard".into(),
			mode:   ResetMode::Mixed,
			label:  "reset".into(),
		};
		let branch = Record::BranchCreate {
			branch:   "topic".into(),
			target:   "--quiet".into(),
			previous: "main".into(),
		};
		assert!(matches!(undo(&t.repo, &reset), Err(GitError::Invalid(_))));
		assert!(matches!(redo(&t.repo, &reset), Err(GitError::Invalid(_))));
		assert!(matches!(redo(&t.repo, &branch), Err(GitError::Invalid(_))));
		assert_eq!(t.read("a.txt").as_deref(), Some("local edit\n"));
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert!(!local_exists(&t.repo, "topic").unwrap());
	}

	#[test]
	fn deleted_branches_track_their_upstreams_again_on_undo() {
		let t = TempRepo::with_commit();
		t.git(&["branch", "tracked"]);
		t.git(&["branch", "plain"]);
		t.git(&["config", "branch.tracked.remote", "origin"]);
		t.git(&["config", "branch.tracked.merge", "refs/heads/main"]);
		let names = vec![String::from("tracked"), String::from("plain")];
		let record = record_of(&t, Op::DeleteBranches(names));
		let Record::BranchDelete { upstreams, .. } = &record else {
			panic!("{record:?}");
		};
		assert_eq!(upstreams, &[crate::model::Upstream {
			branch: String::from("tracked"),
			remote: String::from("origin"),
			merge:  String::from("refs/heads/main"),
		}]);
		let config = |key: &str| {
			t.repo
				.git(&["config", "--get", key])
				.map_or_default(|v| v.trim().to_owned())
		};
		assert_eq!(config("branch.tracked.remote"), "", "git drops it with the branch");

		undo(&t.repo, &record).unwrap();
		assert_eq!(config("branch.tracked.remote"), "origin");
		assert_eq!(config("branch.tracked.merge"), "refs/heads/main");
		assert_eq!(config("branch.plain.remote"), "", "an untracked branch stays so");

		// A record from an older Tern reads with none, and one without any
		// writes as an older Tern reads it.
		let old: Record =
			serde_json::from_str(r#"{"BranchDelete":{"branches":[["x","abc"]]}}"#).unwrap();
		let none = Record::BranchDelete {
			branches:  vec![(String::from("x"), String::from("abc"))],
			upstreams: Vec::new(),
		};
		assert_eq!(old, none);
		assert!(!serde_json::to_string(&none).unwrap().contains("upstreams"));
	}

	#[test]
	fn rename_branch_round_trip() {
		let t = TempRepo::with_commit();
		t.git(&["branch", "old"]);
		let record =
			record_of(&t, Op::RenameBranch { from: String::from("old"), to: String::from("new") });
		undo(&t.repo, &record).unwrap();
		assert!(local_exists(&t.repo, "old").unwrap());
		assert!(!local_exists(&t.repo, "new").unwrap());
		redo(&t.repo, &record).unwrap();
		assert!(local_exists(&t.repo, "new").unwrap());
		assert!(!local_exists(&t.repo, "old").unwrap());
	}

	#[test]
	fn merge_round_trip() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("side.txt", "s\n");
		t.commit("side");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "m\n");
		let before = t.commit("main");
		let record = record_of(&t, Op::Merge(String::from("side")));
		let merged = t.head();
		undo(&t.repo, &record).unwrap();
		assert_eq!(t.head(), before);
		assert_eq!(t.read("side.txt"), None);
		assert!(execute(&t.repo, &Op::Redo(record)).is_ok());
		assert_eq!(t.head(), merged);
		assert_eq!(t.read("side.txt").as_deref(), Some("s\n"));
	}

	#[test]
	fn discard_round_trip() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("a.txt", "dirty tracked\n");
		t.write("untracked.txt", "brand new\n");
		let record =
			record_of(&t, Op::Discard(vec![String::from("a.txt"), String::from("untracked.txt")]));
		assert!(matches!(record, Record::Discard { .. }));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("untracked.txt"), None);
		assert!(t.git(&["stash", "list"]).trim().is_empty(), "backup stash stays hidden");

		undo(&t.repo, &record).unwrap();
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty tracked\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("brand new\n"));

		redo(&t.repo, &record).unwrap();
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("untracked.txt"), None);
	}

	#[test]
	fn unstage_and_discard_round_trip() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("a.txt", "staged\n");
		t.git(&["add", "a.txt"]);
		t.write("a.txt", "staged\nunstaged\n");
		t.write("added.txt", "new staged\n");
		t.git(&["add", "added.txt"]);
		t.write("added.txt", "new unstaged\n");
		t.write("untracked.txt", "fresh\n");

		let record = record_of(
			&t,
			Op::UnstageAndDiscard(vec![
				String::from("a.txt"),
				String::from("added.txt"),
				String::from("untracked.txt"),
			]),
		);
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "one\n");
		assert_eq!(t.read("added.txt"), None);
		assert_eq!(t.read("untracked.txt"), None);
		assert!(t.staged().is_empty());

		undo(&t.repo, &record).unwrap();
		assert_eq!(t.git(&["show", ":a.txt"]), "staged\n");
		assert_eq!(t.read("a.txt").as_deref(), Some("staged\nunstaged\n"));
		assert_eq!(t.git(&["show", ":added.txt"]), "new staged\n");
		assert_eq!(t.read("added.txt").as_deref(), Some("new unstaged\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("fresh\n"));

		redo(&t.repo, &record).unwrap();
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "one\n");
		assert_eq!(t.read("added.txt"), None);
		assert_eq!(t.read("untracked.txt"), None);
		assert!(t.staged().is_empty());
	}
}

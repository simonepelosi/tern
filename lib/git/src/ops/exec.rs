//! Running [`Op`]s, creating repositories and the git calls they share.
//! Native only ([`crate::IN_PROCESS`]).

use std::{
	cell::RefCell,
	collections::hash_map::RandomState,
	fmt::Write as _,
	fs::{DirBuilder, OpenOptions},
	hash::BuildHasher as _,
	io::{Read as _, Write as _},
	path::{Path, PathBuf},
	process::Command,
	sync::atomic::{AtomicU64, AtomicUsize, Ordering},
	time::SystemTime,
};

use serde::{Deserialize, Serialize};
use stencil_hash::HashSet;
use stencil_i18n::tr;

use super::{AuthInput, AuthPromptKind, CommitOutcome, Op, Outcome, StashVerb};
use crate::{
	GitConfig, GitError, Repo, base_command,
	merge::{ConflictSide, ConflictStamp},
	model::{
		LfsOp, LineSel, Oid, OperationKind, PullMode, Record, ResetMode, Scope, Upstream, short,
	},
	rebase::{RebaseOperation, RebasePlanStep},
	run, undo,
};

/// Runs `op` in `repo`, optionally supplying ephemeral credentials or a
/// signing passphrase for this single execution only.
///
/// # Errors
/// The git error, with git's own message; invalid operands and attempts to
/// delete a checked-out branch are [`GitError::Invalid`].
pub fn execute_with_auth(
	repo: &Repo,
	op: &Op,
	auth: Option<&AuthInput>,
) -> Result<Outcome, GitError> {
	let _guard = match auth {
		Some(input) => Some(ScopedAuth::install(input)?),
		None => None,
	};
	execute(repo, op)
}

/// Runs `op` in `repo`.
///
/// # Errors
/// The git error, with git's own message; invalid operands and attempts to
/// delete a checked-out branch are [`GitError::Invalid`].
pub fn execute(repo: &Repo, op: &Op) -> Result<Outcome, GitError> {
	let _span = tracing::debug_span!("git_op", kind = kind(op)).entered();
	match op {
		Op::Stage(paths) => stage(repo, paths),
		Op::Unstage(paths) => unstage(repo, paths),
		Op::StageAll => {
			reject_conflict_markers(repo, &unmerged_paths(repo, None)?)?;
			simple(repo, &["add", "-A"], tr!("outcome.staged-all"))
		},
		Op::UnstageAll => simple(repo, &["reset", "-q"], tr!("outcome.unstaged-all")),
		Op::StageLines { path, lines } => {
			crate::lines::stage(repo, [(path.as_str(), lines.as_slice())])?;
			Ok(toast(tr!("outcome.staged-lines", count = lines.len(), path = path)))
		},
		Op::StageHunk { path, hunk } => {
			crate::lines::stage_hunk(repo, path, hunk)?;
			Ok(toast(tr!("outcome.staged-hunk", path = path)))
		},
		Op::UnstageLines { path, lines } => {
			crate::lines::unstage(repo, path, lines)?;
			Ok(toast(tr!("outcome.unstaged-lines", count = lines.len(), path = path)))
		},
		Op::DiscardLines { path, lines } => {
			crate::lines::discard(repo, path, lines)?;
			Ok(toast(tr!("outcome.discarded-lines-no-undo", count = lines.len(), path = path)))
		},
		Op::StageSelection { lines, files } => stage_selection(repo, lines, files),
		Op::Discard(paths) => discard(repo, paths),
		Op::DeleteFile(path) => delete_file(repo, path),
		Op::StashFile(path) => stash_file(repo, path),
		Op::StashFiles { paths, message } => stash_files(repo, paths, message.as_deref()),
		Op::Ignore(pattern) => ignore(repo, std::slice::from_ref(pattern)),
		Op::Commit { summary, body, amend, push, no_verify, gpg_sign } => {
			commit(repo, summary, body, *amend, *push, *no_verify, *gpg_sign)
		},
		Op::Reword { summary, body } => reword(repo, summary, body),
		Op::RewordCommit { sha, summary, body } => reword_commit(repo, sha, summary, body),
		Op::Checkout(name) => checkout(repo, name),
		Op::CheckoutDetached(rev) => checkout_detached(repo, rev),
		Op::CreateBranch { name, at } => create_branch(repo, name, at.as_deref()),
		Op::RenameBranch { from, to } => rename_branch(repo, from, to),
		Op::DeleteBranches(names) => {
			let (deleted, upstreams) = delete_branches(repo, names.iter().map(String::as_str))?;
			let message = match deleted.as_slice() {
				[] => tr!("outcome.nothing-to-delete").into_owned(),
				[(name, _)] => tr!("outcome.deleted-item", name = name),
				all => tr!("outcome.deleted-branches", count = all.len()),
			};
			let record =
				(!deleted.is_empty()).then_some(Record::BranchDelete { branches: deleted, upstreams });
			Ok(Outcome { message, record, commit: None, unchanged: false })
		},
		Op::DeleteRemoteBranch { remote, name } => {
			// The full name: a tag of the same name is not the branch.
			let full = format!("refs/heads/{}", operand(name)?);
			git(repo, &["push", "--delete", "--", operand(remote)?, &full])?;
			Ok(toast(tr!("outcome.deleted-remote-branch", remote = remote, name = name)))
		},
		Op::FastForward(to) => {
			let to = operand(to)?;
			stash_if_blocked(repo, "fast-forward", || {
				head_move(
					repo,
					&["merge", "--ff-only", "--", to],
					HeadMove::FastForward,
					ResetMode::Hard,
				)
			})
		},
		Op::FastForwardTo { source, target } => fast_forward_to(repo, source, target),
		Op::Merge(from) => {
			let from = operand(from)?;
			with_auto_stash(repo, "merge", || {
				signed_move(repo, &["merge", "--no-edit"], from, HeadMove::Merge)
			})
		},
		Op::MergeInto { source, target } => merge_into(repo, source, target),
		Op::Rebase(onto) => {
			let onto = operand(onto)?;
			with_auto_stash(repo, "rebase", || signed_move(repo, &["rebase"], onto, HeadMove::Rebase))
		},
		Op::RebaseOnto { source, target } => {
			let target = operand(target)?;
			let source = operand(source)?;
			with_auto_stash(repo, "rebase", || {
				git(repo, &["rebase", "--", target, source])?;
				Ok(toast(tr!("outcome.rebased-onto", source = source, target = target)))
			})
		},
		Op::InteractiveRebase { base, steps, auto_stash, expected_head } => {
			let count = steps.iter().filter(|s| !s.operation.is_drop()).count();
			let message = tr!("outcome.interactive-rebase", count = count);
			interactive_rebase(
				repo,
				base.as_deref(),
				steps,
				*auto_stash,
				expected_head.as_deref(),
				message,
			)
		},
		Op::CherryPick(id) => {
			let id = operand(id)?;
			with_auto_stash(repo, "cherry-pick", || {
				if in_progress(repo)?.is_none()
					&& let Ok(git_dir) = repo.git_dir()
				{
					cleanup_cp_seq(&git_dir);
				}
				signed_move(repo, &["cherry-pick"], id, HeadMove::CherryPick)
			})
		},
		Op::CherryPickMany(ids) => cherry_pick_many(repo, ids),
		Op::Squash { oldest, newest, summary, body } => squash(repo, oldest, newest, summary, body),
		Op::InteractiveCherryPick { steps } => interactive_cherry_pick(repo, steps),
		Op::Revert(id) => {
			let id = operand(id)?;
			with_auto_stash(repo, "revert", || {
				signed_move(repo, &["revert", "--no-edit"], id, HeadMove::Revert)
			})
		},
		Op::Reset { to, mode } => {
			let git_dir = repo.git_dir()?;
			let paused = paused_operation(repo, &git_dir)?;
			let result = head_move(
				repo,
				&["reset", &format!("--{}", mode.as_str()), operand(to)?, "--"],
				HeadMove::Reset,
				*mode,
			);
			// A reset ends a paused merge or cherry-pick as an abort does.
			match paused {
				Some(paused) => settle_auto_stash(repo, &git_dir, &paused, result),
				None => result,
			}
		},
		Op::CreateTag { name, at, message } => create_tag(repo, name, at, message.as_deref()),
		Op::DeleteTag(name) => {
			simple(repo, &["tag", "-d", "--", operand(name)?], tr!("outcome.deleted-tag", name = name))
		},
		Op::PushTag { remote, name } => {
			let refspec = format!("refs/tags/{}", operand(name)?);
			simple(
				repo,
				&["push", "--", operand(remote)?, &refspec],
				tr!("outcome.pushed-tag", name = name, remote = remote),
			)
		},
		Op::Stash(message) => stash(repo, message.as_deref()),
		Op::StashPop(index) => stash_entry(repo, "pop", *index, "outcome.stash-pop"),
		Op::StashApply(index) => stash_entry(repo, "apply", *index, "outcome.stash-apply"),
		Op::StashDrop(index) => stash_entry(repo, "drop", *index, "outcome.stash-drop"),
		Op::StashEntry { verb, index: _, target } => {
			let index = known_stash(repo, target)?;
			match verb {
				StashVerb::Pop => stash_entry(repo, "pop", index, "outcome.stash-pop"),
				StashVerb::Apply => stash_entry(repo, "apply", index, "outcome.stash-apply"),
				StashVerb::Drop => stash_entry(repo, "drop", index, "outcome.stash-drop"),
			}
		},
		Op::StashDropMany(targets) => stash_drop_many(repo, targets),
		Op::Fetch { prune } => fetch(repo, *prune),
		Op::Pull(mode) => pull(repo, *mode),
		Op::Push { force } => push(repo, *force),
		Op::PushBranch { local, remote, remote_branch } => {
			push_branch(repo, local, remote, remote_branch)
		},
		Op::AddRemote { name, url, push_url } => add_remote(repo, name, url, push_url.as_deref()),
		Op::RemoveRemote(name) => simple(
			repo,
			&["remote", "remove", operand(name)?],
			tr!("outcome.removed-remote", name = name),
		),
		Op::SavePatch { id, dest } => save_patch(repo, id, dest),
		Op::SaveChanges { scope, path, dest } => save_changes(repo, scope, path, dest),
		Op::Continue => resume(repo, true),
		Op::Skip => skip_rebase(repo),
		Op::Abort => resume(repo, false),
		Op::SaveConflictResolution { path, content, stage, expected } => {
			save_conflict_resolution(repo, path, content, *stage, expected)
		},
		Op::TakeConflictSide { path, side } => take_conflict_side(repo, path, *side),
		Op::MarkAllResolved => mark_all_resolved(repo),
		Op::Lfs(op) => lfs(repo, *op),
		Op::LfsTrack(pattern) => lfs_pattern(repo, "track", pattern, "outcome.lfs-track"),
		Op::LfsUntrack(pattern) => lfs_pattern(repo, "untrack", pattern, "outcome.lfs-untrack"),
		Op::Untrack(paths) => untrack(repo, paths),
		Op::SparseSet(paths) => sparse_set(repo, paths),
		Op::SparseDisable => {
			simple(repo, &["sparse-checkout", "disable"], tr!("outcome.disabled-sparse"))
		},
		Op::SubmoduleUseHead(path) => {
			git(repo, &["add", "--", operand(path)?])?;
			Ok(toast(tr!("outcome.submodule-use-head", path = path)))
		},
		Op::InitialCommit { summary } => initial_commit(repo, summary),
		Op::Maintenance => maintenance(repo),
		Op::Deepen(depth) => deepen(repo, *depth),
		Op::Unshallow => unshallow(repo),
		Op::SubmoduleAdd { url, path } => submodule_add(repo, url, path),
		Op::SubmoduleInit(path) => submodule_init(repo, path.as_deref()),
		Op::SubmoduleUpdate { path, init, recursive } => {
			submodule_update(repo, path.as_deref(), *init, *recursive)
		},
		Op::SubmoduleSync(path) => submodule_sync(repo, path.as_deref()),
		Op::WorktreeAdd { path, target, new_branch } => {
			worktree_add(repo, path, target, new_branch.as_deref())
		},
		Op::WorktreeLock { path, reason } => worktree_lock(repo, path, reason.as_deref()),
		Op::WorktreeUnlock(path) => worktree_unlock(repo, path),
		Op::WorktreePrune => simple(repo, &["worktree", "prune"], tr!("outcome.worktree-pruned")),
		Op::WorktreeRemove { path, force } => worktree_remove(repo, path, *force),
		Op::WorktreeRemoveWithBranch { path, branch, delete_remote, force } => {
			worktree_remove_with_branch(repo, path, branch, delete_remote.as_ref(), *force)
		},
		Op::FetchRemote(remote) => fetch_remote(repo, remote),
		Op::EditRemote { name, url, push_url } => edit_remote(repo, name, url, push_url.as_deref()),
		Op::SetUpstream { branch, upstream } => set_upstream(repo, branch, upstream.as_deref()),
		Op::DeleteBranchBoth { name, remote, remote_branch } => {
			delete_branch_both(repo, name, remote, remote_branch)
		},
		Op::PushTagAll(name) => push_tag_all(repo, name),
		Op::DeleteTagRemote { remote, name } => delete_tag_remote(repo, remote, name),
		Op::DeleteTagAllRemotes(name) => delete_tag_all_remotes(repo, name),
		Op::AnnotateTag { name, message } => annotate_tag(repo, name, message),
		Op::EditStashMessage { target, message } => edit_stash_message(repo, target, message),
		Op::CreateBranchFromStash { target, name } => create_branch_from_stash(repo, target, name),
		Op::DropCommits(ids) => drop_commits(repo, ids),
		Op::SubmoduleDiscard(path) => submodule_discard(repo, path),
		Op::SubmoduleRemove(path) => submodule_remove(repo, path),
		Op::ApplyPatch(path) => apply_patch(repo, path),
		Op::DeleteFiles(paths) => delete_files(repo, paths),
		Op::IgnoreMany(patterns) => ignore(repo, patterns),
		Op::RestoreFilesFromCommit { commit, paths } => {
			restore_files_from_commit(repo, commit, paths)
		},
		Op::UnstageAndDiscard(paths) => unstage_and_discard(repo, paths),
		Op::MarkConflicted(paths) => mark_conflicted(repo, paths),
		Op::SubmoduleEditUrl { path, url } => submodule_edit_url(repo, path, url),
		Op::SubmoduleCommit { path, message } => submodule_commit(repo, path, message),
		Op::Undo(record) => {
			undo::undo(repo, record)?;
			Ok(toast(record.undo_label()))
		},
		Op::Redo(record) => {
			undo::redo(repo, record)?;
			Ok(toast(record.redo_label()))
		},
	}
}

/// The name of `op`'s kind, for logs and profiles (its fields hold messages
/// and paths).
pub const fn kind(op: &Op) -> &'static str {
	match op {
		Op::Stage(_) => "stage",
		Op::Unstage(_) => "unstage",
		Op::StageAll => "stage_all",
		Op::UnstageAll => "unstage_all",
		Op::StageLines { .. } => "stage_lines",
		Op::StageHunk { .. } => "stage_hunk",
		Op::UnstageLines { .. } => "unstage_lines",
		Op::DiscardLines { .. } => "discard_lines",
		Op::StageSelection { .. } => "stage_selection",
		Op::Discard(_) => "discard",
		Op::DeleteFile(_) => "delete_file",
		Op::StashFile(_) => "stash_file",
		Op::StashFiles { .. } => "stash_files",
		Op::Ignore(_) => "ignore",
		Op::Commit { .. } => "commit",
		Op::Reword { .. } => "reword",
		Op::RewordCommit { .. } => "reword_commit",
		Op::Checkout(_) => "checkout",
		Op::CheckoutDetached(_) => "checkout_detached",
		Op::CreateBranch { .. } => "create_branch",
		Op::RenameBranch { .. } => "rename_branch",
		Op::DeleteBranches(_) => "delete_branches",
		Op::DeleteRemoteBranch { .. } => "delete_remote_branch",
		Op::FastForward(_) => "fast_forward",
		Op::FastForwardTo { .. } => "fast_forward_to",
		Op::Merge(_) => "merge",
		Op::MergeInto { .. } => "merge_into",
		Op::Rebase(_) => "rebase",
		Op::RebaseOnto { .. } => "rebase_onto",
		Op::InteractiveRebase { .. } => "interactive_rebase",
		Op::CherryPick(_) => "cherry_pick",
		Op::CherryPickMany(_) => "cherry_pick_many",
		Op::Squash { .. } => "squash",
		Op::InteractiveCherryPick { .. } => "interactive_cherry_pick",
		Op::Revert(_) => "revert",
		Op::Reset { .. } => "reset",
		Op::CreateTag { .. } => "create_tag",
		Op::DeleteTag(_) => "delete_tag",
		Op::PushTag { .. } => "push_tag",
		Op::Stash(_) => "stash",
		Op::StashPop(_) => "stash_pop",
		Op::StashApply(_) => "stash_apply",
		Op::StashDrop(_) => "stash_drop",
		Op::StashEntry { .. } => "stash_entry",
		Op::StashDropMany(_) => "stash_drop_many",
		Op::Fetch { .. } => "fetch",
		Op::Pull(_) => "pull",
		Op::Push { .. } => "push",
		Op::PushBranch { .. } => "push_branch",
		Op::AddRemote { .. } => "add_remote",
		Op::RemoveRemote(_) => "remove_remote",
		Op::SavePatch { .. } => "save_patch",
		Op::SaveChanges { .. } => "save_changes",
		Op::Continue => "continue",
		Op::Skip => "skip",
		Op::Abort => "abort",
		Op::SaveConflictResolution { .. } => "save_conflict_resolution",
		Op::TakeConflictSide { .. } => "take_conflict_side",
		Op::MarkAllResolved => "mark_all_resolved",
		Op::Lfs(_) => "lfs",
		Op::LfsTrack(_) => "lfs_track",
		Op::LfsUntrack(_) => "lfs_untrack",
		Op::Untrack(_) => "untrack",
		Op::SparseSet(_) => "sparse_set",
		Op::SparseDisable => "sparse_disable",
		Op::SubmoduleUseHead(_) => "submodule_use_head",
		Op::InitialCommit { .. } => "initial_commit",
		Op::Maintenance => "maintenance",
		Op::Deepen(_) => "deepen",
		Op::Unshallow => "unshallow",
		Op::SubmoduleAdd { .. } => "submodule_add",
		Op::SubmoduleInit(_) => "submodule_init",
		Op::SubmoduleUpdate { .. } => "submodule_update",
		Op::SubmoduleSync(_) => "submodule_sync",
		Op::WorktreeAdd { .. } => "worktree_add",
		Op::WorktreeLock { .. } => "worktree_lock",
		Op::WorktreeUnlock(_) => "worktree_unlock",
		Op::WorktreePrune => "worktree_prune",
		Op::WorktreeRemove { .. } => "worktree_remove",
		Op::WorktreeRemoveWithBranch { .. } => "worktree_remove_with_branch",
		Op::FetchRemote(_) => "fetch_remote",
		Op::EditRemote { .. } => "edit_remote",
		Op::SetUpstream { .. } => "set_upstream",
		Op::DeleteBranchBoth { .. } => "delete_branch_both",
		Op::PushTagAll(_) => "push_tag_all",
		Op::DeleteTagRemote { .. } => "delete_tag_remote",
		Op::DeleteTagAllRemotes(_) => "delete_tag_all_remotes",
		Op::AnnotateTag { .. } => "annotate_tag",
		Op::EditStashMessage { .. } => "edit_stash_message",
		Op::CreateBranchFromStash { .. } => "create_branch_from_stash",
		Op::DropCommits(_) => "drop_commits",
		Op::SubmoduleDiscard(_) => "submodule_discard",
		Op::SubmoduleRemove(_) => "submodule_remove",
		Op::ApplyPatch(_) => "apply_patch",
		Op::DeleteFiles(_) => "delete_files",
		Op::IgnoreMany(_) => "ignore_many",
		Op::RestoreFilesFromCommit { .. } => "restore_files_from_commit",
		Op::UnstageAndDiscard(_) => "unstage_and_discard",
		Op::MarkConflicted(_) => "mark_conflicted",
		Op::SubmoduleEditUrl { .. } => "submodule_edit_url",
		Op::SubmoduleCommit { .. } => "submodule_commit",
		Op::Undo(_) => "undo",
		Op::Redo(_) => "redo",
	}
}

/// Adds `path` to git's global `safe.directory` allow-list so git permits
/// opening a repository owned by another OS user.
pub fn trust_repository(config: &GitConfig, path: &Path) -> Result<(), GitError> {
	let Some(path_str) = path.to_str() else {
		return Err(GitError::Invalid(tr!("error.invalid-trust-path").into_owned()));
	};
	if path_str.trim().is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-trust-path").into_owned()));
	}
	if !crate::model::is_valid_safe_directory_path(path) {
		return Err(GitError::Invalid(tr!("error.invalid-trust-path").into_owned()));
	}
	let args = ["config", "--global", "--add", "--", "safe.directory", path_str];
	let mut command = base_command(config)?;
	command.args(args);
	run(command, &config.program, &args, None)?;
	Ok(())
}

/// Creates a repository in `dir` (created when missing) on `default_branch`
/// (git's default when empty); returns its worktree root.
pub fn init(config: &GitConfig, dir: &Path, default_branch: &str) -> Result<PathBuf, GitError> {
	std::fs::create_dir_all(dir)?;
	let dir_arg = dir.to_string_lossy();
	let branch = default_branch.trim();
	let mut args = vec!["init"];
	if !branch.is_empty() {
		args.extend(["-b", branch]);
	}
	args.extend(["--", &dir_arg]);
	let mut command = base_command(config)?;
	command.args(&args);
	run(command, &config.program, &args, None)?;
	Ok(Repo::open(dir, config.clone())?.root)
}

/// Builds the `git clone` argument vector, with optional shallow `--depth`.
fn clone_args(url: &str, dest: &str, depth: Option<u32>) -> Vec<String> {
	let mut args = vec![String::from("clone")];
	if let Some(d) = depth.filter(|&d| d > 0) {
		args.push(String::from("--depth"));
		args.push(d.to_string());
	}
	args.push(String::from("--"));
	args.push(url.to_owned());
	args.push(dest.to_owned());
	args
}

/// Clones `url` into `dest`; returns the new worktree root.
pub fn clone(config: &GitConfig, url: &str, dest: &Path) -> Result<PathBuf, GitError> {
	clone_with_depth(config, url, dest, None)
}

/// Clones `url` into `dest`, optionally as a shallow clone of `depth` commits;
/// returns the new worktree root.
pub fn clone_with_depth(
	config: &GitConfig,
	url: &str,
	dest: &Path,
	depth: Option<u32>,
) -> Result<PathBuf, GitError> {
	let url = required(url, "error.empty-clone-url")?;
	let dest_arg = dest.to_string_lossy();
	let owned = clone_args(url, &dest_arg, depth);
	let args: Vec<&str> = owned.iter().map(String::as_str).collect();
	let mut command = base_command(config)?;
	command.args(&args);
	run(command, &config.program, &args, None)?;
	Ok(Repo::open(dest, config.clone())?.root)
}

/// The commit `spec` resolves to (tags peeled), `None` when it does not
/// resolve (a missing ref, an unborn `HEAD`).
pub fn rev(repo: &Repo, spec: &str) -> Result<Option<Oid>, GitError> {
	let peeled = format!("{spec}^{{commit}}");
	match repo.git(&["rev-parse", "--verify", "-q", "--end-of-options", &peeled]) {
		Ok(out) => Ok(Some(out.trim().to_owned())),
		Err(GitError::Failed { .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// The checked-out branch (also when unborn), `None` when detached.
pub fn current_branch(repo: &Repo) -> Result<Option<String>, GitError> {
	match repo.git(&["symbolic-ref", "-q", "--short", "HEAD"]) {
		Ok(out) => Ok(Some(out.trim().to_owned()).filter(|name| !name.is_empty())),
		Err(GitError::Failed { .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// What `HEAD` names: the branch, or the commit id when detached.
pub fn head_ref(repo: &Repo) -> Result<String, GitError> {
	if let Some(branch) = current_branch(repo)? {
		return Ok(branch);
	}
	rev(repo, "HEAD")?.ok_or_else(|| GitError::Invalid(tr!("error.unresolved-head").into_owned()))
}

/// What `HEAD` named before a change, for its undo record; `None` (and no
/// undo) when it cannot be read.
fn previous_head(repo: &Repo) -> Option<String> {
	head_ref(repo)
		.inspect_err(|error| {
			tracing::warn!(error = %error, "cannot read HEAD; this change cannot be undone");
		})
		.ok()
}

/// Whether local branch `name` exists.
pub fn local_exists(repo: &Repo, name: &str) -> Result<bool, GitError> {
	let full = format!("refs/heads/{name}");
	exists(repo, &full)
}

/// Checks out local branch `name`, or detaches at `name` when no such branch
/// exists (a commit id recorded from a detached `HEAD`).
pub fn switch_to(repo: &Repo, name: &str) -> Result<(), GitError> {
	let name = operand(name)?;
	if local_exists(repo, name)? {
		git(repo, &["switch", "--", name])?;
	} else {
		git(repo, &["switch", "--detach", "--", name])?;
	}
	Ok(())
}

/// Runs `git <args>` with editors disabled (continue, merge commits take
/// git's prepared message).
pub fn git(repo: &Repo, args: &[&str]) -> Result<String, GitError> {
	git_input(repo, args, None)
}

/// [`git`] with `input` on stdin.
pub fn git_input(repo: &Repo, args: &[&str], input: Option<&[u8]>) -> Result<String, GitError> {
	let mut command = repo.command(args)?;
	command.env("GIT_EDITOR", "true");
	let out = run(command, &repo.config.program, args, input)?;
	Ok(String::from_utf8_lossy_owned(out))
}

/// Whether the full ref `name` exists.
fn exists(repo: &Repo, name: &str) -> Result<bool, GitError> {
	match repo.git(&["show-ref", "--verify", "-q", name]) {
		Ok(_) => Ok(true),
		Err(GitError::Failed { .. }) => Ok(false),
		Err(error) => Err(error),
	}
}

/// The value of config `key`, `None` when unset.
fn config_value(repo: &Repo, key: &str) -> Result<Option<String>, GitError> {
	match repo.git(&["config", "--get", key]) {
		Ok(out) => Ok(Some(out.trim().to_owned()).filter(|value| !value.is_empty())),
		Err(GitError::Failed { code: Some(1), .. }) => Ok(None),
		Err(error) => Err(error),
	}
}

/// An outcome without an undo record.
fn toast(message: impl Into<String>) -> Outcome {
	Outcome { message: message.into(), record: None, commit: None, unchanged: false }
}

/// Runs `args` and reports `message`.
fn simple(repo: &Repo, args: &[&str], message: impl Into<String>) -> Result<Outcome, GitError> {
	git(repo, args)?;
	Ok(toast(message))
}

/// `value` trimmed, or [`GitError::Invalid`] formatted from `message` when
/// empty.
fn required<'a>(value: &'a str, message: &str) -> Result<&'a str, GitError> {
	let value = value.trim();
	if value.is_empty() {
		return Err(GitError::Invalid(tr!(message).into_owned()));
	}
	Ok(value)
}

/// Rejects a revision or name shaped like a Git option, even on subcommands
/// where `--` starts a path list rather than ending option parsing.
pub fn operand(value: &str) -> Result<&str, GitError> {
	if value.starts_with('-') {
		return Err(GitError::Invalid(tr!("error.option-like-operand").into_owned()));
	}
	Ok(value)
}

/// Rejects names git would not accept as `refs/<kind>/<name>`.
fn ref_name<'a>(repo: &Repo, name: &'a str, kind: &str) -> Result<&'a str, GitError> {
	let (empty, invalid) = if kind == "tag" {
		("error.empty-tag-name", "error.invalid-tag-name")
	} else {
		("error.empty-branch-name", "error.invalid-branch-name")
	};
	let name = required(name, empty)?;
	let full = format!("refs/{kind}s/{name}");
	if repo.git(&["check-ref-format", &full]).is_err() || name.starts_with('-') {
		return Err(GitError::Invalid(tr!(invalid, name = name)));
	}
	Ok(name)
}

/// `summary`, a blank line and `body`: the message fed to `commit -F -`.
fn commit_message(summary: &str, body: &str) -> Result<String, GitError> {
	let summary = required(summary, "error.empty-commit-summary")?;
	let body = body.trim();
	Ok(if body.is_empty() {
		format!("{summary}\n")
	} else {
		format!("{summary}\n\n{body}\n")
	})
}

/// `args` then `--` and `paths`, with pathspec magic off so names are
/// literal.
fn with_paths<'a>(args: &[&'a str], paths: &'a [String]) -> Vec<&'a str> {
	let mut all = vec!["--literal-pathspecs"];
	all.extend_from_slice(args);
	all.push("--");
	all.extend(paths.iter().map(String::as_str));
	all
}

/// `git add -A` for `paths`, refusing to stage any currently unmerged path
/// whose working-tree file still contains unresolved Git conflict markers.
fn stage(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-stage")));
	}
	let unmerged = unmerged_paths(repo, Some(paths))?;
	if !unmerged.is_empty() {
		reject_conflict_markers(repo, &unmerged)?;
	}
	git(repo, &with_paths(&["add", "-A"], paths))?;
	Ok(toast(tr!("outcome.staged-files", count = paths.len())))
}

/// Stages the whole `files`, then every file's picked lines as one patch.
///
/// `git add` goes first because it fails at once while another git process
/// holds the index lock, and so leaves nothing staged; the lines then wait
/// for the lock and land together or not at all.
fn stage_selection(
	repo: &Repo,
	lines: &[(String, Vec<LineSel>)],
	files: &[String],
) -> Result<Outcome, GitError> {
	if !files.is_empty() {
		stage(repo, files)?;
	}
	if !lines.is_empty() {
		crate::lines::stage(
			repo,
			lines
				.iter()
				.map(|(path, picks)| (path.as_str(), picks.as_slice())),
		)?;
	}
	let touched = lines.len() + files.len();
	Ok(toast(tr!("outcome.staged-selection", count = touched)))
}

/// Resets the index entries of `paths` to `HEAD` (to nothing while unborn).
fn unstage(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-unstage")));
	}
	if rev(repo, "HEAD")?.is_some() {
		git(repo, &with_paths(&["reset", "-q"], paths))?;
	} else {
		git(repo, &with_paths(&["rm", "--cached", "-r", "-q", "--ignore-unmatch"], paths))?;
	}
	Ok(toast(tr!("outcome.unstaged-files", count = paths.len())))
}

/// Whether `git status --porcelain` shows stashable changes (non-empty and
/// containing no unmerged conflict entries).
fn has_stashable_changes(repo: &Repo) -> Result<bool, GitError> {
	let status = repo.git(&["status", "--porcelain"])?;
	let mut any = false;
	for line in status.lines() {
		if line.is_empty() {
			continue;
		}
		let bytes = line.as_bytes();
		if bytes.len() >= 2
			&& matches!((bytes[0], bytes[1]), (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D'))
		{
			return Ok(false);
		}
		any = true;
	}
	Ok(any)
}

/// Whether a `git stash pop --index` failure specifically indicates that the
/// saved index state conflicted with the current tree (as opposed to a lock or
/// filesystem error mentioning `.git/index.lock`).
fn is_stash_index_conflict(error: &str) -> bool {
	let lower = error.to_ascii_lowercase();
	lower.contains("conflicts in index")
		|| lower.contains("try without --index")
		|| lower.contains("failed to restore index")
		|| lower.contains("index was not unstashed")
}

/// Pops stash `entry`, trying `--index` first to preserve staged changes and
/// falling back to plain `git stash pop` if `--index` fails cleanly on index
/// conflicts without leaving unmerged worktree entries.
fn pop_auto_stash(repo: &Repo, entry: &str) -> Result<(), GitError> {
	match git(repo, &["stash", "pop", "--index", entry]) {
		Ok(_) => Ok(()),
		Err(err) => {
			let unmerged = !repo
				.git(&["ls-files", "-u"])
				.unwrap_or_default()
				.trim()
				.is_empty();
			if !unmerged && is_stash_index_conflict(&err.to_string()) {
				return git(repo, &["stash", "pop", entry]).map(|_| ());
			}
			Err(err)
		},
	}
}

/// Filename inside `.git` recording the OID (and owning operation metadata) of
/// an auto-stash pushed before an operation that paused on conflicts, so
/// `Op::Continue`, `Op::Abort`, `Op::Skip`, or `Op::Commit` (finishing a
/// merge) can restore it once that operation finishes.
const PENDING_AUTO_STASH_FILE: &str = "stencil-auto-stash";

/// Bound metadata persisted in `.git/stencil-auto-stash`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingAutoStash {
	oid:       String,
	op_kind:   Option<OperationKind>,
	orig_head: Option<String>,
}

/// Parses a persisted [`OperationKind::as_str`] value.
fn parse_operation_kind(raw: &str) -> Option<OperationKind> {
	match raw.trim() {
		"merge" => Some(OperationKind::Merge),
		"rebase" => Some(OperationKind::Rebase),
		"cherry-pick" => Some(OperationKind::CherryPick),
		"revert" => Some(OperationKind::Revert),
		_ => None,
	}
}

/// Persists `oid`, `op_kind`, and `orig_head` to `.git/stencil-auto-stash`
/// with private permissions (3-line format: `oid\nop_kind\norig_head\n`).
fn save_pending_auto_stash(
	git_dir: &Path,
	oid: &str,
	op_kind: Option<OperationKind>,
	orig_head: Option<&str>,
) {
	let path = git_dir.join(PENDING_AUTO_STASH_FILE);
	let _ = std::fs::remove_file(&path);
	let kind_str = op_kind.map_or("", OperationKind::as_str);
	let head_str = orig_head.unwrap_or("");
	let text = format!("{oid}\n{kind_str}\n{head_str}\n");
	if let Err(error) = create_private_file(&path, text.as_bytes(), 0o600) {
		tracing::warn!(error = %error, "cannot note the auto-stash; it stays in the stash list");
	}
}

/// Reads pending auto-stash metadata from `.git/stencil-auto-stash`, if any
/// (tolerant of legacy 1-line `oid`-only files).
fn load_pending_auto_stash(git_dir: &Path) -> Option<PendingAutoStash> {
	let text = std::fs::read_to_string(git_dir.join(PENDING_AUTO_STASH_FILE)).ok()?;
	let mut lines = text.lines();
	let oid = lines.next()?.trim();
	if oid.is_empty() {
		return None;
	}
	let op_kind = lines.next().and_then(parse_operation_kind);
	let orig_head = lines
		.next()
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(str::to_owned);
	Some(PendingAutoStash { oid: oid.to_owned(), op_kind, orig_head })
}

/// Removes `.git/stencil-auto-stash` if present.
fn clear_pending_auto_stash(git_dir: &Path) {
	let _ = std::fs::remove_file(git_dir.join(PENDING_AUTO_STASH_FILE));
}

/// The stash list's commits, newest first.
fn stash_oids(repo: &Repo) -> Result<Vec<Oid>, GitError> {
	let out = repo.git(&["stash", "list", "--format=%H"])?;
	Ok(out
		.lines()
		.map(str::trim)
		// `log.showSignature` prints lines of its own.
		.filter(|line| line.len() >= 40 && line.bytes().all(|b| b.is_ascii_hexdigit()))
		.map(str::to_owned)
		.collect())
}

/// The present index of the stash entry whose commit is `target`.
///
/// # Errors
/// [`GitError::Invalid`] when it is no longer in the list; the git error.
fn known_stash(repo: &Repo, target: &str) -> Result<usize, GitError> {
	stash_oids(repo)?
		.iter()
		.position(|oid| oid == target)
		.ok_or_else(|| GitError::Invalid(tr!("error.stash-gone").into_owned()))
}

/// `stash@{index}`.
fn stash_name(index: usize) -> String {
	format!("stash@{{{index}}}")
}

/// Reads `orig-head` from an in-progress `rebase-merge` or `rebase-apply`
/// directory, if present.
fn read_rebase_orig_head(git_dir: &Path) -> Option<String> {
	for rel in ["rebase-merge/orig-head", "rebase-apply/orig-head"] {
		if let Ok(text) = std::fs::read_to_string(git_dir.join(rel)) {
			let oid = text.trim();
			if !oid.is_empty() {
				return Some(oid.to_owned());
			}
		}
	}
	None
}

/// Returns the active operation's anchor `orig_head` OID (used to bind
/// `.git/stencil-auto-stash` to the actual branch/ref paused on conflict, even
/// for operations like `MergeInto` or `RebaseOnto` that switch branches before
/// conflicting).
fn active_op_orig_head(repo: &Repo, git_dir: &Path, kind: OperationKind) -> Option<String> {
	match kind {
		OperationKind::Merge | OperationKind::Revert => rev(repo, "HEAD").ok().flatten(),
		OperationKind::Rebase => read_rebase_orig_head(git_dir),
		OperationKind::CherryPick => load_cp_seq(git_dir)
			.filter(|s| cp_seq_matches_active(repo, s))
			.and_then(|s| s.orig_head),
	}
}

/// Appends a user-visible note to `err` without dropping its message.
fn append_error_note(err: GitError, note: &str) -> GitError {
	match err {
		GitError::Failed { args, code, mut message } => {
			if !message.is_empty() {
				message.push('\n');
			}
			message.push_str(note);
			GitError::Failed { args, code, message }
		},
		GitError::Invalid(mut message) => {
			if !message.is_empty() {
				message.push('\n');
			}
			message.push_str(note);
			GitError::Invalid(message)
		},
		other => {
			let existing = other.to_string();
			let message = if existing.is_empty() {
				note.to_owned()
			} else {
				format!("{existing}\n{note}")
			};
			GitError::Failed { args: String::new(), code: None, message }
		},
	}
}

/// Adds `note` to what an operation reports, whether it worked or not.
fn with_note(result: Result<Outcome, GitError>, note: Option<String>) -> Result<Outcome, GitError> {
	let Some(note) = note else {
		return result;
	};
	match result {
		Ok(mut outcome) => {
			outcome.message = format!("{} {note}", outcome.message);
			Ok(outcome)
		},
		Err(error) => Err(append_error_note(error, &note)),
	}
}

/// Where the auto-stash `oid` is kept, to tell the user; `None` once it is no
/// longer in the stash list (the user took it).
fn kept_note(repo: &Repo, oid: &str) -> Option<String> {
	let entry = match stash_oids(repo) {
		Ok(oids) => stash_name(oids.iter().position(|known| known == oid)?),
		Err(_) => short(oid).to_owned(),
	};
	Some(tr!("outcome.auto-stash-kept", entry = entry))
}

/// Puts the auto-stashed changes of `oid` back; what to tell the user when
/// they stay in the stash list.
fn put_back_auto_stash(repo: &Repo, oid: &str) -> Option<String> {
	let Ok(index) = known_stash(repo, oid) else {
		return kept_note(repo, oid);
	};
	let error = pop_auto_stash(repo, &stash_name(index)).err()?;
	tracing::warn!(error = %error, "cannot put the auto-stashed changes back");
	let entry = stash_name(known_stash(repo, oid).unwrap_or(index));
	Some(tr!("outcome.auto-stash-pop-conflict", entry = entry))
}

/// A merge, rebase, cherry-pick or revert git stopped in the middle of.
struct Paused {
	kind:      OperationKind,
	/// The commit it started from, when known.
	orig_head: Option<String>,
}

/// The operation the repository is in the middle of.
fn paused_operation(repo: &Repo, git_dir: &Path) -> Result<Option<Paused>, GitError> {
	Ok(in_progress(repo)?
		.map(|kind| Paused { kind, orig_head: active_op_orig_head(repo, git_dir, kind) }))
}

/// Once the operation that was `paused` is over (continued, aborted, skipped,
/// committed or reset, also when that failed half way), puts the changes
/// auto-stashed before it back. Changes stashed for another operation, which
/// ended outside this app, stay in the stash list, and the user is told.
fn settle_auto_stash(
	repo: &Repo,
	git_dir: &Path,
	paused: &Paused,
	result: Result<Outcome, GitError>,
) -> Result<Outcome, GitError> {
	if !matches!(in_progress(repo), Ok(None)) {
		return result;
	}
	let Some(pending) = load_pending_auto_stash(git_dir) else {
		return result;
	};
	let same_kind = pending.op_kind.is_none_or(|kind| kind == paused.kind);
	let same_head = match (&pending.orig_head, &paused.orig_head) {
		(Some(stashed), Some(paused)) => stashed == paused,
		_ => true,
	};
	let note = if same_kind && same_head {
		put_back_auto_stash(repo, &pending.oid)
	} else {
		kept_note(repo, &pending.oid)
	};
	clear_pending_auto_stash(git_dir);
	with_note(result, note)
}

/// Runs `f` with automatic stash-and-pop around working-tree mutations when
/// `repo.config.auto_stash` is enabled, `HEAD` is born, no conflict/rebase
/// operation is in progress, and the worktree has stashable changes.
fn with_auto_stash<F>(repo: &Repo, label: &str, f: F) -> Result<Outcome, GitError>
where
	F: FnOnce() -> Result<Outcome, GitError>,
{
	if in_progress(repo)?.is_some() {
		return f();
	}
	let git_dir = repo.git_dir()?;
	// Left by an operation that ended outside this app.
	let stale = load_pending_auto_stash(&git_dir).and_then(|pending| {
		clear_pending_auto_stash(&git_dir);
		kept_note(repo, &pending.oid)
	});
	let result = if repo.config.auto_stash {
		run_auto_stashed(repo, &git_dir, label, f)
	} else {
		f()
	};
	with_note(result, stale)
}

/// Runs `f`, a git command that changes nothing when uncommitted changes are
/// in its way: plainly first, so files it leaves alone stay where they are,
/// then under [`with_auto_stash`] once git refuses because of them.
fn stash_if_blocked<F>(repo: &Repo, label: &str, f: F) -> Result<Outcome, GitError>
where
	F: Fn() -> Result<Outcome, GitError>,
{
	match f() {
		Err(err) if repo.config.auto_stash && is_dirty_checkout_error(&err) => {
			with_auto_stash(repo, label, f)
		},
		result => result,
	}
}

/// [`with_auto_stash`] with the setting on and no operation in progress.
fn run_auto_stashed<F>(repo: &Repo, git_dir: &Path, label: &str, f: F) -> Result<Outcome, GitError>
where
	F: FnOnce() -> Result<Outcome, GitError>,
{
	let Some(head) = rev(repo, "HEAD")? else {
		return f();
	};
	if !has_stashable_changes(repo)? {
		return f();
	}
	let before = rev(repo, "refs/stash")?;
	let message = format!("Auto-stash before {label}");
	let pushed = git(repo, &["stash", "push", "--include-untracked", "-m", &message]);
	let after = rev(repo, "refs/stash")?;
	let Some(oid) = after.filter(|after| Some(after) != before.as_ref()) else {
		pushed?;
		return f();
	};
	if let Err(error) = pushed {
		// Stashed, but git could not clear every file from the worktree.
		return with_note(Err(error), put_back_auto_stash(repo, &oid));
	}
	// Noted before the operation: if the app dies during it, Continue or Abort
	// still find the changes.
	save_pending_auto_stash(git_dir, &oid, None, None);
	let result = f();
	let note = match paused_operation(repo, git_dir) {
		Ok(None) => {
			let note = put_back_auto_stash(repo, &oid);
			clear_pending_auto_stash(git_dir);
			note
		},
		Ok(Some(paused)) => {
			let orig_head = paused.orig_head.unwrap_or(head);
			save_pending_auto_stash(git_dir, &oid, Some(paused.kind), Some(&orig_head));
			kept_note(repo, &oid)
		},
		Err(_) => kept_note(repo, &oid),
	};
	with_note(result, note)
}

/// Runs `git <args>` with `GIT_INDEX_FILE` pointed at `index_path` so the
/// repository's real `.git/index` is never modified.
fn git_with_index(repo: &Repo, index_path: &Path, args: &[&str]) -> Result<String, GitError> {
	let mut command = repo.command(args)?;
	command
		.env("GIT_EDITOR", "true")
		.env("GIT_INDEX_FILE", index_path);
	let out = run(command, &repo.config.program, args, None)?;
	Ok(String::from_utf8_lossy_owned(out))
}

/// Captures an unreachable backup commit of the pre-discard worktree state for
/// `paths` (and, when `include_index` is true, the staged index state as a
/// second parent) without touching `.git/index` or `refs/stash`; `None` when
/// they hold no such changes, during an operation and on the builtin git.
pub fn capture_discard_backup(
	repo: &Repo,
	paths: &[String],
	include_index: bool,
) -> Result<Option<Oid>, GitError> {
	if crate::builtin::selected(&repo.config.program) || in_progress(repo)?.is_some() {
		return Ok(None);
	}
	let Some(head) = rev(repo, "HEAD")? else {
		return Ok(None);
	};
	let git_dir = repo.git_dir()?;
	let temp_dir = TempDirGuard::new()?;
	let tmp_index = temp_dir.path().join("index");
	let real_index = git_dir.join("index");
	if real_index.is_file() {
		std::fs::copy(&real_index, &tmp_index)?;
	} else {
		git_with_index(repo, &tmp_index, &["read-tree", &head])?;
	}
	let idx_tree = git_with_index(repo, &tmp_index, &["write-tree"])?
		.trim()
		.to_owned();
	let listed = git_with_index(repo, &tmp_index, &with_paths(&["ls-files", "-z"], paths))?;
	let indexed: HashSet<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
	let add_paths: Vec<String> = paths
		.iter()
		.map(|p| p.trim_end_matches('/').to_owned())
		.filter(|p| {
			!p.is_empty()
				&& (indexed.contains(p.as_str())
					|| repo
						.abs(p)
						.is_ok_and(|abs| std::fs::symlink_metadata(&abs).is_ok()))
		})
		.collect();
	if !add_paths.is_empty() {
		git_with_index(repo, &tmp_index, &with_paths(&["add", "-f", "-A"], &add_paths))?;
	}
	let worktree_tree = git_with_index(repo, &tmp_index, &["write-tree"])?
		.trim()
		.to_owned();
	if !include_index && worktree_tree == idx_tree {
		return Ok(None);
	}
	if include_index {
		let head_tree = repo
			.git(&["rev-parse", "--verify", "-q", &format!("{head}^{{tree}}")])?
			.trim()
			.to_owned();
		if worktree_tree == head_tree && idx_tree == head_tree {
			return Ok(None);
		}
	}
	let idx_commit = git(repo, &[
		"-c",
		"user.name=Backup",
		"-c",
		"user.email=backup@local",
		"-c",
		"commit.gpgsign=false",
		"commit-tree",
		&idx_tree,
		"-p",
		&head,
		"-m",
		"Discard index snapshot",
	])?
	.trim()
	.to_owned();
	let backup_oid = if include_index {
		git(repo, &[
			"-c",
			"user.name=Backup",
			"-c",
			"user.email=backup@local",
			"-c",
			"commit.gpgsign=false",
			"commit-tree",
			&worktree_tree,
			"-p",
			&head,
			"-p",
			&idx_commit,
			"-m",
			undo::UNSTAGE_DISCARD_BACKUP_SUBJECT,
		])?
	} else {
		git(repo, &[
			"-c",
			"user.name=Backup",
			"-c",
			"user.email=backup@local",
			"-c",
			"commit.gpgsign=false",
			"commit-tree",
			&worktree_tree,
			"-p",
			&idx_commit,
			"-m",
			"Discard worktree backup",
		])?
	}
	.trim()
	.to_owned();
	if backup_oid.is_empty() {
		return Ok(None);
	}
	Ok(Some(backup_oid))
}

/// Restores tracked `paths` from the index and removes untracked ones.
/// When `repo.config.auto_stash` is enabled, captures a hidden backup commit
/// via a private temporary `GIT_INDEX_FILE` so even mixed staged+unstaged
/// (`MM`/`AM`) batches record an undoable [`Record::Discard`] without touching
/// staged index entries or `refs/stash`.
fn discard(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-discard")));
	}
	let listed = git(repo, &with_paths(&["ls-files", "-z"], paths))?;
	let indexed: HashSet<&str> = listed.split('\0').filter(|p| !p.is_empty()).collect();
	let (tracked, untracked): (Vec<String>, Vec<String>) = paths
		.iter()
		.cloned()
		.partition(|path| indexed.contains(path.trim_end_matches('/')));
	// All checked first: a refused path leaves every file as it was.
	for path in &untracked {
		refuse_repository(&repo.abs(path)?, path)?;
	}
	let mut backup_stash = None;
	let mut stashed_via_builtin = false;
	if repo.config.auto_stash && rev(repo, "HEAD")?.is_some() && in_progress(repo)?.is_none() {
		if crate::builtin::selected(&repo.config.program) {
			let has_staged_tracked = !tracked.is_empty()
				&& git(repo, &with_paths(&["diff", "--cached", "--quiet"], &tracked)).is_err();
			if !has_staged_tracked {
				let stash_before = rev(repo, "refs/stash")?;
				git(
					repo,
					&with_paths(
						&["stash", "push", "--include-untracked", "-m", "Discard backup"],
						paths,
					),
				)?;
				let stash_after = rev(repo, "refs/stash")?;
				if let Some(stash_oid) =
					stash_after.filter(|after| Some(after) != stash_before.as_ref())
				{
					let _ = git(repo, &["stash", "drop", "-q", "stash@{0}"]);
					backup_stash = Some(stash_oid);
					stashed_via_builtin = true;
				}
			}
		} else {
			backup_stash = capture_discard_backup(repo, paths, false)?;
		}
	}
	if !stashed_via_builtin {
		if !tracked.is_empty() {
			git(repo, &with_paths(&["checkout", "-q"], &tracked))?;
		}
		for path in &untracked {
			// Checking out a symlink replaces the folder standing in its place,
			// and the untracked files in it: what the link leads to stays.
			match repo.abs(path) {
				Ok(path) => remove_path(&path)?,
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
				Err(error) => return Err(error.into()),
			}
		}
	}
	Ok(discarded(paths, backup_stash))
}

/// What a discard of `paths` reports: undoable with a backup, else that it
/// cannot be undone.
fn discarded(paths: &[String], backup: Option<Oid>) -> Outcome {
	let message = if backup.is_some() {
		tr!("outcome.discarded-files", count = paths.len())
	} else {
		tr!("outcome.discarded-files-no-undo", count = paths.len())
	};
	let record = backup.map(|stash| Record::Discard { stash, paths: paths.to_vec() });
	Outcome { message, record, commit: None, unchanged: false }
}

/// Whether `dir` is or holds a git repository of its own.
fn holds_repository(dir: &Path) -> std::io::Result<bool> {
	if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
		return Ok(true);
	}
	for entry in std::fs::read_dir(dir)? {
		let entry = entry?;
		if entry.file_type()?.is_dir() && holds_repository(&entry.path())? {
			return Ok(true);
		}
	}
	Ok(false)
}

/// Fails when worktree `path` (at `abs`) is a folder with another repository
/// (a clone, a linked worktree): its commits may exist nowhere else, and no
/// backup holds them.
fn refuse_repository(abs: &Path, path: &str) -> Result<(), GitError> {
	if std::fs::symlink_metadata(abs).is_ok_and(|meta| meta.is_dir()) && holds_repository(abs)? {
		return Err(GitError::Invalid(tr!("error.nested-repository", path = path)));
	}
	Ok(())
}

/// Unstages `paths` and discards both staged and unstaged/untracked changes
/// (removing newly added files cleanly without following symlinks), capturing
/// an undoable [`Record::Discard`] backup commit when `repo.config.auto_stash`
/// is enabled.
fn unstage_and_discard(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-discard")));
	}
	for path in paths {
		let path = required(path, "error.empty-path")?;
		repo.abs(path)?;
	}
	let head_born = rev(repo, "HEAD")?.is_some();
	let in_head: HashSet<String> = if head_born {
		git(repo, &with_paths(&["ls-tree", "-r", "--name-only", "-z", "HEAD"], paths))?
			.split('\0')
			.filter(|p| !p.is_empty())
			.map(str::to_owned)
			.collect()
	} else {
		HashSet::default()
	};
	let (tracked_in_head, not_in_head): (Vec<String>, Vec<String>) =
		paths.iter().cloned().partition(|path| {
			let norm = path.trim_end_matches('/');
			in_head.contains(norm)
				|| in_head.iter().any(|h| {
					h.strip_prefix(norm)
						.is_some_and(|rest| rest.starts_with('/'))
				})
		});
	for path in &not_in_head {
		refuse_repository(&repo.abs(path)?, path)?;
	}
	let backup_stash = if repo.config.auto_stash {
		capture_discard_backup(repo, paths, true)?
	} else {
		None
	};
	if head_born {
		git(repo, &with_paths(&["reset", "-q", "HEAD"], paths))?;
	} else {
		git(repo, &with_paths(&["rm", "--cached", "-r", "-q", "--ignore-unmatch"], paths))?;
	}
	if !tracked_in_head.is_empty() {
		git(repo, &with_paths(&["checkout", "-q", "HEAD"], &tracked_in_head))?;
	}
	for path in &not_in_head {
		match repo.abs(path) {
			Ok(abs) => remove_path(&abs)?,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
			Err(error) => return Err(error.into()),
		}
	}
	Ok(discarded(paths, backup_stash))
}

/// The first of `paths` whose uncommitted content is stored nowhere but in the
/// worktree and the index. A staged version some commit holds (an earlier
/// restore put it there) does not count.
fn unsaved_path(repo: &Repo, paths: &[String]) -> Result<Option<String>, GitError> {
	let args = ["status", "--porcelain", "-z", "--no-renames", "--untracked-files=all", "--ignored"];
	let status = repo.git(&with_paths(&args, paths))?;
	for entry in status.split('\0') {
		let Some((state, path)) = entry.split_at_checked(3) else {
			continue;
		};
		// A deleted file has nothing to lose; an ignored one only counts when it
		// is asked for itself, not below a folder.
		if matches!(state, " D " | "D  ") || state == "!! " && !paths.iter().any(|p| p == path) {
			continue;
		}
		if state.as_bytes()[1] == b' ' {
			let blob = repo.git(&["rev-parse", "--verify", "-q", &format!(":{path}")]);
			let committed = blob.is_ok_and(|blob| {
				let find = format!("--find-object={}", blob.trim());
				let only = [path.to_owned()];
				repo
					.git(&with_paths(&["log", "--all", "-n1", "--format=%H", &find], &only))
					.is_ok_and(|found| !found.trim().is_empty())
			});
			if committed {
				continue;
			}
		}
		return Ok(Some(path.to_owned()));
	}
	Ok(None)
}

/// Restores `paths` from `commit` (or stash commit) into the working tree
/// (`git checkout <commit> -- <paths>`), refusing to overwrite uncommitted
/// changes.
fn restore_files_from_commit(
	repo: &Repo,
	commit: &str,
	paths: &[String],
) -> Result<Outcome, GitError> {
	let commit = operand(required(commit, "error.empty-commit")?)?;
	if commit.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0')) || rev(repo, commit)?.is_none() {
		return Err(GitError::Invalid(tr!("error.no-commit", id = commit)));
	}
	if paths.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-path").into_owned()));
	}
	for path in paths {
		let path = required(path, "error.empty-path")?;
		repo.abs(path)?;
	}
	if let Some(path) = unsaved_path(repo, paths)? {
		return Err(GitError::Invalid(tr!("error.restore-over-changes", path = &path)));
	}
	git(repo, &with_paths(&["checkout", commit], paths))?;
	Ok(toast(match paths {
		[path] => tr!("outcome.restored-file", path = path, id = short(commit)),
		_ => tr!("outcome.restored-files", count = paths.len(), id = short(commit)),
	}))
}

/// Re-marks resolved `paths` as conflicted during an active merge, rebase,
/// cherry-pick, or revert (`git checkout -m -- <paths>`).
fn mark_conflicted(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if in_progress(repo)?.is_none() {
		return Err(GitError::Invalid(tr!("error.no-operation").into_owned()));
	}
	if paths.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-path").into_owned()));
	}
	for path in paths {
		let path = required(path, "error.empty-path")?;
		repo.abs(path)?;
	}
	git(repo, &with_paths(&["checkout", "-m"], paths))?;
	Ok(toast(match paths {
		[path] => tr!("outcome.marked-conflicted", path = path),
		_ => tr!("outcome.marked-conflicted-many", count = paths.len()),
	}))
}

/// Removes a file, symlink or directory tree; a missing path is fine.
fn remove_path(path: &Path) -> Result<(), GitError> {
	let result = match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
		Ok(_) => std::fs::remove_file(path),
		Err(error) => Err(error),
	};
	match result {
		Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
		_ => Ok(()),
	}
}

/// Deletes a worktree file.
fn delete_file(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	std::fs::remove_file(repo.abs(path)?)?;
	Ok(toast(tr!("outcome.deleted-item", name = path)))
}

/// Stashes one path, tracked or untracked, leaving every other change.
fn stash_file(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	let paths = [path.to_owned()];
	git(repo, &with_paths(&["stash", "push", "--include-untracked"], &paths))?;
	Ok(toast(tr!("outcome.stashed-file", path = path)))
}

/// Stashes selected `paths` (tracked or untracked) with an optional message.
fn stash_files(repo: &Repo, paths: &[String], message: Option<&str>) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-stash")));
	}
	let mut prefix = vec!["stash", "push", "--include-untracked"];
	let message = message.map(str::trim).filter(|m| !m.is_empty());
	if let Some(m) = message {
		prefix.extend(["-m", m]);
	}
	let out = git(repo, &with_paths(&prefix, paths))?;
	if out.contains("No local changes to save") {
		return Ok(toast(tr!("outcome.nothing-to-stash")));
	}
	Ok(toast(tr!("outcome.stashed-files", count = paths.len())))
}

/// `git rm --cached -r -- <paths>`: the files leave the index and stay on
/// disk.
fn untrack(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.iter().all(|path| path.trim().is_empty()) {
		return Err(GitError::Invalid(tr!("error.empty-path").into_owned()));
	}
	git(repo, &untrack_args(paths))?;
	Ok(toast(tr!("outcome.untracked-files", count = paths.len())))
}

/// The arguments of [`untrack`].
fn untrack_args(paths: &[String]) -> Vec<&str> {
	with_paths(&["rm", "--cached", "-r", "-q"], paths)
}

/// Builds the `git commit` arguments for [`commit`].
fn commit_args(
	amend: bool,
	no_verify: bool,
	gpg_sign: Option<bool>,
	config_sign: bool,
) -> Vec<&'static str> {
	let mut args = vec!["commit", "-F", "-"];
	if amend {
		args.push("--amend");
	}
	if no_verify {
		args.push("--no-verify");
	}
	match gpg_sign {
		Some(true) => args.push("-S"),
		Some(false) => args.push("--no-gpg-sign"),
		None if config_sign => args.push("-S"),
		None => {},
	}
	args
}

/// Commits (or amends) the index, then pushes when asked.
fn commit(
	repo: &Repo,
	summary: &str,
	body: &str,
	amend: bool,
	push_after: bool,
	no_verify: bool,
	gpg_sign: Option<bool>,
) -> Result<Outcome, GitError> {
	let message = commit_message(summary, body)?;
	let git_dir = repo.git_dir()?;
	let paused = paused_operation(repo, &git_dir)?;
	if paused
		.as_ref()
		.is_some_and(|paused| paused.kind == OperationKind::CherryPick)
		&& let Some(state) = load_cp_seq(&git_dir)
		&& cp_seq_matches_active(repo, &state)
		&& state.needs_continue()
	{
		// A plain commit would end the cherry-pick and lose the later steps.
		return Err(GitError::Invalid(tr!("error.commit-during-sequence").into_owned()));
	}
	let before = rev(repo, "HEAD")?;
	let args = commit_args(amend, no_verify, gpg_sign, repo.config.sign_commits);
	git_input(repo, &args, Some(message.as_bytes()))?;
	let label = if amend { "amend" } else { "commit" };
	let record = head_record(repo, before, label, ResetMode::Soft)?;
	let head = rev(repo, "HEAD")?;
	let id = head.as_deref().map_or_default(short);
	let pushed = push_after.then(|| push(repo, false));
	let message = if let Some(result) = &pushed {
		match (amend, result) {
			(false, Ok(_)) => tr!("outcome.committed-and-pushed", id = id),
			(true, Ok(_)) => tr!("outcome.amended-and-pushed", id = id),
			(false, Err(error)) => {
				tr!("outcome.committed-push-failed", id = id, error = stencil_i18n::Arg::display(error))
			},
			(true, Err(error)) => {
				tr!("outcome.amended-push-failed", id = id, error = stencil_i18n::Arg::display(error))
			},
		}
	} else if amend {
		tr!("outcome.amended", id = id)
	} else {
		tr!("outcome.committed", id = id)
	};
	let result = Ok(Outcome {
		message,
		record,
		commit: head.map(|id| CommitOutcome { id, amend, push: pushed.map(|result| result.is_ok()) }),
		unchanged: false,
	});
	match paused {
		// The commit may have finished it.
		Some(paused) => settle_auto_stash(repo, &git_dir, &paused, result),
		None => result,
	}
}

/// Rewrites `HEAD`'s message only: `--only` without paths keeps staged
/// changes out of the amended commit.
fn reword(repo: &Repo, summary: &str, body: &str) -> Result<Outcome, GitError> {
	let message = commit_message(summary, body)?;
	let before = rev(repo, "HEAD")?;
	if before.is_none() {
		return Err(GitError::Invalid(tr!("error.no-reword-commit").into_owned()));
	}
	let mut args = vec!["commit", "--amend", "--only", "--allow-empty", "-F", "-"];
	if repo.config.sign_commits {
		args.push("-S");
	}
	git_input(repo, &args, Some(message.as_bytes()))?;
	let record = head_record(repo, before, "reword", ResetMode::Soft)?;
	Ok(Outcome {
		message: tr!("outcome.reworded").into_owned(),
		record,
		commit: None,
		unchanged: false,
	})
}

/// Rewrites any ancestor commit's message (amending directly when `sha` is
/// `HEAD`, else rebasing its descendants onto it via the sequence driver).
fn reword_commit(repo: &Repo, sha: &str, summary: &str, body: &str) -> Result<Outcome, GitError> {
	let sha = operand(required(sha, "error.empty-commit")?)?;
	let message = commit_message(summary, body)?;
	let target =
		rev(repo, sha)?.ok_or_else(|| GitError::Invalid(tr!("error.no-commit", id = sha)))?;
	let head = rev(repo, "HEAD")?
		.ok_or_else(|| GitError::Invalid(tr!("error.no-reword-commit").into_owned()))?;
	if target == head {
		return reword(repo, summary, body);
	}
	if repo
		.git(&["merge-base", "--is-ancestor", &target, "HEAD"])
		.is_err()
	{
		return Err(GitError::Invalid(tr!("error.reword-not-ancestor").into_owned()));
	}
	let parents = repo.git(&["rev-list", "--parents", "-n1", &target])?;
	let has_merge_above = !repo
		.git(&["rev-list", "--merges", "-n1", &format!("{target}..HEAD")])?
		.trim()
		.is_empty();
	if parents.split_whitespace().count() > 2 || has_merge_above {
		return Err(GitError::Invalid(tr!("error.reword-merge-history").into_owned()));
	}
	let base = rev(repo, &format!("{target}^"))?;
	let history = crate::read::rebase_steps(repo, base.as_deref())?;
	let plan: Vec<RebasePlanStep> = history
		.into_iter()
		.map(|step| {
			if step.sha == target {
				RebasePlanStep::reword(step.sha, message.clone())
			} else {
				RebasePlanStep::pick(step.sha)
			}
		})
		.collect();
	let message = tr!("outcome.reworded-commit", id = short(&target));
	interactive_rebase(repo, base.as_deref(), &plan, repo.config.auto_stash, None, message)
}

/// Counter distinguishing concurrent sequence-editor directories.
static SEQ_NEXT: AtomicUsize = AtomicUsize::new(0);

/// Directory prefix inside `.git` for persisted interactive-rebase scripts.
const SEQ_DIR_PREFIX: &str = "stencil-rebase-seq-";

/// Pointer file inside `.git` recording the active sequence directory name.
const SEQ_ACTIVE_FILE: &str = "stencil-rebase-seq-active";

/// Removes the sequence-editor directory and pointer file on drop unless
/// disarmed (e.g., when a rebase pauses on a conflict and needs `msg.sh` for
/// `git rebase --continue`).
struct SeqDirGuard {
	git_dir:         PathBuf,
	dir:             PathBuf,
	armed:           bool,
	pointer_written: bool,
}

impl SeqDirGuard {
	const fn disarm(&mut self) {
		self.armed = false;
	}
}

impl Drop for SeqDirGuard {
	fn drop(&mut self) {
		if self.armed {
			let _ = std::fs::remove_dir_all(&self.dir);
			if self.pointer_written {
				let _ = std::fs::remove_file(self.git_dir.join(SEQ_ACTIVE_FILE));
			}
		}
	}
}

/// Validates `sha` as a raw ASCII-hex commit hash (rejecting empty strings,
/// whitespace/newlines, option prefixes, and non-hex characters) and resolves
/// it via `rev` to a canonical hex commit OID.
fn resolve_commit_oid(repo: &Repo, sha: &str) -> Result<Oid, GitError> {
	if sha.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-commit").into_owned()));
	}
	if sha.len() < 4 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
		return Err(GitError::Invalid(tr!("error.no-commit", id = sha)));
	}
	let oid = rev(repo, sha)?.ok_or_else(|| GitError::Invalid(tr!("error.no-commit", id = sha)))?;
	if oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
		return Err(GitError::Invalid(tr!("error.no-commit", id = sha)));
	}
	Ok(oid)
}

/// Strips Windows verbatim path prefixes (`\\?\UNC\` → `\\`, `\\?\` → empty)
/// before formatting paths for Git editor scripts.
fn strip_verbatim_prefix(path: &Path) -> String {
	let raw = path.to_string_lossy();
	if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
		format!(r"\\{unc}")
	} else if let Some(rest) = raw.strip_prefix(r"\\?\") {
		rest.to_owned()
	} else {
		raw.into_owned()
	}
}

/// Single-quotes a path for POSIX `sh` (Git invokes `GIT_EDITOR` and
/// `GIT_SEQUENCE_EDITOR` via POSIX `sh`, including Git Bash on Windows,
/// avoiding `cmd.exe` `%VAR%` expansion).
fn sh_quote(path: &Path) -> String {
	let text = if cfg!(windows) {
		strip_verbatim_prefix(path).replace('\\', "/")
	} else {
		path.to_string_lossy().into_owned()
	};
	format!("'{}'", text.replace('\'', "'\\''"))
}

/// Atomically creates a new file with private permissions on Unix (`mode`:
/// `0o700` for scripts, `0o600` for data/message files).
fn create_private_file(path: &Path, content: &[u8], mode: u32) -> std::io::Result<()> {
	let mut opts = OpenOptions::new();
	opts.write(true).create_new(true);
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt as _;
		opts.mode(mode);
	}
	#[cfg(not(unix))]
	let _ = mode;
	let mut file = opts.open(path)?;
	file.write_all(content)
}

/// Atomically creates a private (`0o700` on Unix) randomly-named sequence
/// directory inside `git_dir`, retrying on collision and never deleting an
/// existing path beforehand.
fn create_rebase_seq_dir(git_dir: &Path) -> Result<(String, PathBuf), GitError> {
	for attempt in 0u32..64 {
		let entropy = RandomState::new().hash_one((
			std::process::id(),
			SEQ_NEXT.fetch_add(1, Ordering::Relaxed),
			SystemTime::now(),
			attempt,
		));
		let name = format!("{SEQ_DIR_PREFIX}{entropy:016x}");
		let dir = git_dir.join(&name);
		let mut builder = DirBuilder::new();
		#[cfg(unix)]
		{
			use std::os::unix::fs::DirBuilderExt as _;
			builder.mode(0o700);
		}
		match builder.create(&dir) {
			Ok(()) => return Ok((name, dir)),
			Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {},
			Err(err) => return Err(err.into()),
		}
	}
	Err(
		std::io::Error::new(
			std::io::ErrorKind::AlreadyExists,
			"could not allocate unique rebase sequence directory",
		)
		.into(),
	)
}

/// Resolves the active persisted sequence directory recorded in `git_dir`, if
/// valid and present.
fn active_rebase_seq_dir(git_dir: &Path) -> Option<PathBuf> {
	let raw = std::fs::read_to_string(git_dir.join(SEQ_ACTIVE_FILE)).ok()?;
	let name = raw.trim();
	if !name.starts_with(SEQ_DIR_PREFIX)
		|| name.len() <= SEQ_DIR_PREFIX.len()
		|| name.contains('/')
		|| name.contains('\\')
		|| name.contains("..")
	{
		return None;
	}
	let dir = git_dir.join(name);
	dir.is_dir().then_some(dir)
}

/// Removes the persisted sequence directory and pointer file inside `git_dir`.
fn cleanup_rebase_seq(git_dir: &Path) {
	if let Some(dir) = active_rebase_seq_dir(git_dir) {
		let _ = std::fs::remove_dir_all(dir);
	}
	let _ = std::fs::remove_file(git_dir.join(SEQ_ACTIVE_FILE));
}

/// Builds the `GIT_EDITOR` command for a persisted sequence directory's
/// message script, when present.
fn rebase_msg_editor_cmd(dir: &Path) -> Option<String> {
	let msg_sh = dir.join("msg.sh");
	msg_sh
		.is_file()
		.then(|| format!("sh {}", sh_quote(&msg_sh)))
}

/// Reads commit `sha`'s full message (`%B`), trimmed of trailing newlines.
fn read_commit_message(repo: &Repo, sha: &str) -> Result<String, GitError> {
	let out = repo.git(&["log", "-n1", "--no-show-signature", "--format=%B", sha, "--"])?;
	Ok(out.trim_end_matches(['\r', '\n']).to_owned())
}

/// Builds the `git-rebase-todo` script and the `(oid, message)` map of
/// replacement commit messages consumed by `GIT_EDITOR` (keyed by each
/// `reword` step's canonical OID so conflict pauses on `pick`/`fixup` steps
/// never shift or consume a later `reword`'s message).
fn build_rebase_todo(
	repo: &Repo,
	steps: &[&RebasePlanStep],
) -> Result<(String, Vec<(Oid, String)>), GitError> {
	let mut todo = String::new();
	let mut messages = Vec::new();
	let mut i = 0;
	while i < steps.len() {
		let step = steps[i];
		let sha = resolve_commit_oid(repo, &step.sha)?;
		match step.operation {
			RebaseOperation::Drop => {
				i += 1;
			},
			RebaseOperation::Squash => {
				return Err(GitError::Invalid(tr!("error.invalid-rebase-plan").into_owned()));
			},
			RebaseOperation::Reword => {
				let msg = match step
					.message
					.as_deref()
					.map(str::trim_end)
					.filter(|m| !m.is_empty())
				{
					Some(m) => m.to_owned(),
					None => read_commit_message(repo, &sha)?,
				};
				let _ = writeln!(todo, "reword {sha}");
				messages.push((sha, format!("{msg}\n")));
				i += 1;
				// Fold following squash steps with `fixup` so the reworded base
				// keeps its combined/custom message without extra editor prompts.
				while i < steps.len() && steps[i].operation == RebaseOperation::Squash {
					let child = resolve_commit_oid(repo, &steps[i].sha)?;
					let _ = writeln!(todo, "fixup {child}");
					i += 1;
				}
			},
			RebaseOperation::Pick => {
				// If a `Pick` is directly followed by `Squash` steps (e.g. a
				// programmatic caller), promote it to `reword` with joined
				// messages + `fixup` children so `GIT_EDITOR` stays 1-to-1.
				let mut end = i + 1;
				while end < steps.len() && steps[end].operation == RebaseOperation::Squash {
					end += 1;
				}
				if end > i + 1 {
					let mut children = Vec::with_capacity(end - i - 1);
					let mut parts = vec![read_commit_message(repo, &sha)?];
					for child_step in &steps[i + 1..end] {
						let child = resolve_commit_oid(repo, &child_step.sha)?;
						parts.push(read_commit_message(repo, &child)?);
						children.push(child);
					}
					let parts: Vec<Option<&str>> =
						parts.iter().map(|part| Some(part.as_str())).collect();
					let combined = crate::rebase::join_commit_messages(&parts);
					let _ = writeln!(todo, "reword {sha}");
					messages.push((sha, format!("{combined}\n")));
					for child in children {
						let _ = writeln!(todo, "fixup {child}");
					}
					i = end;
				} else {
					let _ = writeln!(todo, "pick {sha}");
					i += 1;
				}
			},
		}
	}
	Ok((todo, messages))
}

/// The comment character of a rebase this app drives. Git strips comment lines
/// from every message that passes its editor, and with the usual `#` that
/// loses issue references (`#123: …`) and Markdown headings.
const REBASE_COMMENT_CHAR: &str = "core.commentChar=;";

/// Runs a non-interactive `git rebase -i` driven by `GIT_SEQUENCE_EDITOR` and
/// `GIT_EDITOR`, using [`with_auto_stash`] (covering tracked + untracked
/// worktree changes) with `--no-autostash` passed to `git rebase`, and
/// persisting sequence metadata in `.git` across conflict pauses for
/// `Op::Continue` and `Op::Abort`; reports `message`.
///
/// Refuses a range with merge commits: the plan is a list, so replaying it
/// would drop them and how their conflicts were resolved.
fn interactive_rebase(
	repo: &Repo,
	base: Option<&str>,
	steps: &[RebasePlanStep],
	auto_stash: bool,
	expected_head: Option<&str>,
	message: String,
) -> Result<Outcome, GitError> {
	let active: Vec<&RebasePlanStep> = steps.iter().filter(|s| !s.operation.is_drop()).collect();
	if active.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-rebase-plan").into_owned()));
	}
	if let Some(expected) = expected_head.map(str::trim).filter(|e| !e.is_empty())
		&& rev(repo, "HEAD")?.as_deref() != Some(expected)
	{
		return Err(GitError::Invalid(tr!("error.rebase-head-moved").into_owned()));
	}
	let base = match base.map(str::trim).filter(|b| !b.is_empty()) {
		Some(b) => Some(operand(b)?),
		None => None,
	};
	let range = base.map_or_else(|| String::from("HEAD"), |base| format!("{base}..HEAD"));
	if !repo
		.git(&["rev-list", "--merges", "-n1", &range, "--"])?
		.trim()
		.is_empty()
	{
		return Err(GitError::Invalid(tr!("error.rebase-merge-history").into_owned()));
	}
	let (todo, messages) = build_rebase_todo(repo, &active)?;

	let mut stash_repo = repo.clone();
	stash_repo.config.auto_stash = auto_stash;

	with_auto_stash(&stash_repo, "interactive rebase", || {
		let git_dir = repo.git_dir()?;
		let already_in_progress = in_progress(repo)?.is_some();
		if !already_in_progress {
			cleanup_rebase_seq(&git_dir);
		}
		let (seq_name, dir) = create_rebase_seq_dir(&git_dir)?;
		let mut guard = SeqDirGuard {
			git_dir:         git_dir.clone(),
			dir:             dir.clone(),
			armed:           true,
			pointer_written: false,
		};

		let todo_path = dir.join("todo");
		let seq_sh = dir.join("seq.sh");
		let msg_sh = dir.join("msg.sh");
		create_private_file(&todo_path, todo.as_bytes(), 0o600)?;
		for (sha, msg) in &messages {
			create_private_file(&dir.join(format!("msg-{sha}.txt")), msg.as_bytes(), 0o600)?;
		}
		create_private_executable_file(
			&seq_sh,
			format!("#!/bin/sh\nset -eu\ncat {} > \"$1\"\n", sh_quote(&todo_path)).as_bytes(),
		)?;
		create_private_executable_file(
			&msg_sh,
			format!(
				"#!/bin/sh\nset -eu\ndir={}\ngit_dir={}\ndone_file=\"$git_dir/rebase-merge/done\"\nif \
				 [ -f \"$done_file\" ]; then\n  last=$(awk 'NF {{ line = $0 }} END {{ print line }}' \
				 \"$done_file\")\n  cmd=${{last%% *}}\n  rest=${{last#* }}\n  sha=${{rest%% *}}\n  \
				 case \"$sha\" in *[!0-9a-fA-F]*) sha=\"\";; esac\n  if [ \"$cmd\" = \"reword\" ] && \
				 [ -n \"$sha\" ]; then\n    if [ -f \"$dir/msg-$sha.txt\" ]; then\n      cat \
				 \"$dir/msg-$sha.txt\" > \"$1\"\n    else\n      for f in \"$dir\"/msg-\"$sha\"*.txt; \
				 do\n        if [ -f \"$f\" ]; then\n          cat \"$f\" > \"$1\"\n          break\n  \
				 fi\n      done\n    fi\n  fi\nfi\n",
				sh_quote(&dir),
				sh_quote(&git_dir)
			)
			.as_bytes(),
		)?;
		if !already_in_progress {
			let pointer = git_dir.join(SEQ_ACTIVE_FILE);
			let _ = std::fs::remove_file(&pointer);
			create_private_file(&pointer, format!("{seq_name}\n").as_bytes(), 0o600)?;
			guard.pointer_written = true;
		}

		let before = rev(repo, "HEAD")?;
		let mut args = vec![
			"-c",
			"rebase.missingCommitsCheck=ignore",
			"-c",
			REBASE_COMMENT_CHAR,
			"rebase",
			"-i",
			"--no-autosquash",
			"--no-autostash",
			"--no-rebase-merges",
		];
		if repo.config.sign_commits {
			args.push("-S");
		}
		if let Some(base) = base {
			args.push(base);
		} else {
			args.push("--root");
		}
		let mut command = repo.command(&args)?;
		command
			.env("GIT_SEQUENCE_EDITOR", format!("sh {}", sh_quote(&seq_sh)))
			.env("GIT_EDITOR", format!("sh {}", sh_quote(&msg_sh)));
		if let Err(error) = run(command, &repo.config.program, &args, None) {
			if !already_in_progress && in_progress(repo)?.is_some() {
				guard.disarm();
			}
			return Err(error);
		}

		let record = head_record(repo, before, "rebase", ResetMode::Hard)?;
		Ok(Outcome { message, record, commit: None, unchanged: false })
	})
}

/// Runs `git rebase --continue` or `--skip` with the editor of the plan the
/// paused rebase was started with, if this app started it.
fn resume_rebase(repo: &Repo, git_dir: &Path, verb: &str) -> Result<(), GitError> {
	let planned = active_rebase_seq_dir(git_dir);
	let mut args = Vec::new();
	if planned.is_some() {
		args.extend(["-c", REBASE_COMMENT_CHAR]);
	}
	args.extend(["rebase", verb]);
	let mut command = repo.command(&args)?;
	let editor = planned
		.as_deref()
		.and_then(rebase_msg_editor_cmd)
		.unwrap_or_else(|| String::from("true"));
	command.env("GIT_EDITOR", editor);
	let result = run(command, &repo.config.program, &args, None);
	if in_progress(repo)?.is_none() {
		cleanup_rebase_seq(git_dir);
	}
	result.map(|_| ())
}

/// Directory inside `.git` persisting an interactive cherry-pick sequence
/// across conflict pauses (`Op::Continue` / `Op::Abort`).
const CP_SEQ_DIR: &str = "stencil-cp-seq";
/// Plan filename inside [`CP_SEQ_DIR`].
const CP_SEQ_PLAN_FILE: &str = "plan.json";

/// One resolved step of a persisted interactive cherry-pick plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CherryPickSeqStep {
	oid:       Oid,
	operation: RebaseOperation,
	message:   Option<String>,
}

/// Persisted state of an interactive cherry-pick paused on a conflict.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CherryPickSeqState {
	orig_head:        Option<Oid>,
	#[serde(default)]
	paused_head:      Option<Oid>,
	paused_index:     usize,
	chain_has_reword: bool,
	steps:            Vec<CherryPickSeqStep>,
}

impl CherryPickSeqState {
	/// Whether only [`Op::Continue`] finishes the sequence: steps follow the
	/// paused one, or it goes into the commit before it.
	fn needs_continue(&self) -> bool {
		self.paused_index + 1 < self.steps.len()
			|| self
				.steps
				.get(self.paused_index)
				.is_some_and(|step| step.operation == RebaseOperation::Squash)
	}
}

fn cp_seq_dir(git_dir: &Path) -> PathBuf {
	git_dir.join(CP_SEQ_DIR)
}

fn load_cp_seq(git_dir: &Path) -> Option<CherryPickSeqState> {
	let bytes = std::fs::read(cp_seq_dir(git_dir).join(CP_SEQ_PLAN_FILE)).ok()?;
	serde_json::from_slice(&bytes).ok()
}

fn save_cp_seq(git_dir: &Path, state: &CherryPickSeqState) -> Result<(), GitError> {
	let dir = cp_seq_dir(git_dir);
	if !dir.is_dir() {
		let mut builder = DirBuilder::new();
		#[cfg(unix)]
		{
			use std::os::unix::fs::DirBuilderExt as _;
			builder.mode(0o700);
		}
		builder.create(&dir)?;
	}
	let json = serde_json::to_vec(state).map_err(std::io::Error::other)?;
	let dest = dir.join(CP_SEQ_PLAN_FILE);
	let tmp = dir.join(format!("{CP_SEQ_PLAN_FILE}.tmp"));
	let _ = std::fs::remove_file(&tmp);
	create_private_file(&tmp, &json, 0o600)?;
	#[cfg(windows)]
	let _ = std::fs::remove_file(&dest);
	std::fs::rename(&tmp, &dest)?;
	Ok(())
}

fn cleanup_cp_seq(git_dir: &Path) {
	let _ = std::fs::remove_dir_all(cp_seq_dir(git_dir));
}

/// Amends `HEAD` with a custom `Reword` message when non-empty, returning
/// whether a custom reword message is now active for subsequent `Squash` steps.
fn apply_reword_amend(repo: &Repo, message: Option<&str>) -> Result<bool, GitError> {
	if let Some(msg) = message.map(str::trim_end).filter(|m| !m.is_empty()) {
		let mut amend = vec!["commit", "--amend", "--only", "--allow-empty", "-F", "-"];
		if repo.config.sign_commits {
			amend.push("-S");
		}
		let text = format!("{msg}\n");
		git_input(repo, &amend, Some(text.as_bytes()))?;
		Ok(true)
	} else {
		Ok(false)
	}
}

/// Completes a `Squash` step by amending `HEAD` with staged changes, keeping
/// the active reword message if `chain_has_reword` is true or joining `HEAD`'s
/// message with `oid`'s message otherwise.
fn finish_squash_amend(repo: &Repo, oid: &str, chain_has_reword: bool) -> Result<(), GitError> {
	if chain_has_reword {
		let mut amend = vec!["commit", "--amend", "--no-edit", "--allow-empty"];
		if repo.config.sign_commits {
			amend.push("-S");
		}
		git(repo, &amend)?;
	} else {
		let head_msg = read_commit_message(repo, "HEAD")?;
		let child_msg = read_commit_message(repo, oid)?;
		let combined =
			crate::rebase::join_commit_messages(&[Some(head_msg.as_str()), Some(child_msg.as_str())]);
		let mut amend = vec!["commit", "--amend", "--allow-empty", "-F", "-"];
		if repo.config.sign_commits {
			amend.push("-S");
		}
		let text = format!("{combined}\n");
		git_input(repo, &amend, Some(text.as_bytes()))?;
	}
	Ok(())
}

/// Executes interactive cherry-pick steps starting at `start_index`, persisting
/// `state` inside `.git/stencil-cp-seq/` if any step stops on a conflict,
/// rolling back `HEAD` and cleaning up on non-conflict failures, and cleaning
/// up once all steps finish.
fn run_cp_seq_from(
	repo: &Repo,
	git_dir: &Path,
	state: &mut CherryPickSeqState,
	start_index: usize,
) -> Result<(), GitError> {
	if let Err(err) = run_cp_seq_steps(repo, git_dir, state, start_index) {
		if in_progress(repo).ok().flatten().is_none() {
			cleanup_cp_seq(git_dir);
			if let Some(orig) = state.orig_head.as_deref()
				&& rev(repo, "HEAD").ok().flatten().as_deref() != Some(orig)
			{
				let _ = git(repo, &["reset", "--merge", "-q", orig, "--"]);
			}
		}
		return Err(err);
	}
	cleanup_cp_seq(git_dir);
	Ok(())
}

fn run_cp_seq_steps(
	repo: &Repo,
	git_dir: &Path,
	state: &mut CherryPickSeqState,
	start_index: usize,
) -> Result<(), GitError> {
	for idx in start_index..state.steps.len() {
		let step = state.steps[idx].clone();
		match step.operation {
			RebaseOperation::Drop => {},
			RebaseOperation::Pick => {
				let mut args = vec!["cherry-pick", "--allow-empty", "--keep-redundant-commits"];
				if repo.config.sign_commits {
					args.push("-S");
				}
				args.push("--end-of-options");
				args.push(step.oid.as_str());
				if let Err(err) = git(repo, &args) {
					if in_progress(repo)? == Some(OperationKind::CherryPick) {
						state.paused_index = idx;
						state.paused_head = rev(repo, "CHERRY_PICK_HEAD").ok().flatten();
						let _ = save_cp_seq(git_dir, state);
					}
					return Err(err);
				}
				state.chain_has_reword = false;
			},
			RebaseOperation::Reword => {
				let mut args = vec!["cherry-pick", "--allow-empty", "--keep-redundant-commits"];
				if repo.config.sign_commits {
					args.push("-S");
				}
				args.push("--end-of-options");
				args.push(step.oid.as_str());
				if let Err(err) = git(repo, &args) {
					if in_progress(repo)? == Some(OperationKind::CherryPick) {
						state.paused_index = idx;
						state.paused_head = rev(repo, "CHERRY_PICK_HEAD").ok().flatten();
						let _ = save_cp_seq(git_dir, state);
					}
					return Err(err);
				}
				state.chain_has_reword = apply_reword_amend(repo, step.message.as_deref())?;
			},
			RebaseOperation::Squash => {
				if let Err(err) = git(repo, &[
					"cherry-pick",
					"--no-commit",
					"--allow-empty",
					"--keep-redundant-commits",
					"--end-of-options",
					step.oid.as_str(),
				]) {
					// `cherry-pick --no-commit` omits `CHERRY_PICK_HEAD` on
					// conflict; write it (and `MERGE_MSG` when absent) so
					// `Op::Abort` and `Op::Continue` recognize the paused state.
					if in_progress(repo)?.is_none()
						&& !repo
							.git(&["ls-files", "-u"])
							.unwrap_or_default()
							.trim()
							.is_empty()
					{
						let _ =
							std::fs::write(git_dir.join("CHERRY_PICK_HEAD"), format!("{}\n", step.oid));
						let merge_msg = git_dir.join("MERGE_MSG");
						if !merge_msg.is_file()
							&& let Ok(msg) = read_commit_message(repo, &step.oid)
						{
							let _ = std::fs::write(merge_msg, format!("{msg}\n"));
						}
					}
					if in_progress(repo)? == Some(OperationKind::CherryPick) {
						state.paused_index = idx;
						state.paused_head = rev(repo, "CHERRY_PICK_HEAD").ok().flatten();
						let _ = save_cp_seq(git_dir, state);
					}
					return Err(err);
				}
				finish_squash_amend(repo, &step.oid, state.chain_has_reword)?;
			},
		}
	}
	Ok(())
}

/// Replays `steps` onto `HEAD` as an interactive cherry-pick sequence
/// supporting pick, reword, squash and drop, with automatic stash-and-pop when
/// `repo.config.auto_stash` is enabled and persisted conflict recovery across
/// `Op::Continue` / `Op::Abort`.
fn interactive_cherry_pick(repo: &Repo, steps: &[RebasePlanStep]) -> Result<Outcome, GitError> {
	let active: Vec<&RebasePlanStep> = steps.iter().filter(|s| !s.operation.is_drop()).collect();
	if active.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-rebase-plan").into_owned()));
	}
	if active[0].operation == RebaseOperation::Squash {
		return Err(GitError::Invalid(tr!("error.invalid-rebase-plan").into_owned()));
	}
	let resolved: Vec<CherryPickSeqStep> = active
		.iter()
		.map(|&step| {
			Ok(CherryPickSeqStep {
				oid:       resolve_commit_oid(repo, step.sha.trim())?,
				operation: step.operation,
				message:   step.message.clone(),
			})
		})
		.collect::<Result<_, GitError>>()?;
	for step in &resolved {
		let parents =
			repo.git(&["log", "-n1", "--no-show-signature", "--format=%P", &step.oid, "--"])?;
		if parents.split_whitespace().count() > 1 {
			return Err(GitError::Invalid(tr!(
				"error.cherry-pick-merge-commit",
				id = short(&step.oid)
			)));
		}
	}
	with_auto_stash(repo, "interactive cherry-pick", || {
		let git_dir = repo.git_dir()?;
		if in_progress(repo)?.is_none() {
			cleanup_cp_seq(&git_dir);
		}
		let before = rev(repo, "HEAD")?;
		let mut state = CherryPickSeqState {
			orig_head:        before.clone(),
			paused_head:      None,
			paused_index:     0,
			chain_has_reword: false,
			steps:            resolved,
		};
		run_cp_seq_from(repo, &git_dir, &mut state, 0)?;
		let record = head_record(repo, before, "cherry-pick", ResetMode::Hard)?;
		Ok(Outcome {
			message: tr!("outcome.interactive-cherry-pick", count = active.len()),
			record,
			commit: None,
			unchanged: false,
		})
	})
}

/// Records `HEAD`'s move from `before` when it moved.
fn head_record(
	repo: &Repo,
	before: Option<Oid>,
	label: &str,
	mode: ResetMode,
) -> Result<Option<Record>, GitError> {
	let after = rev(repo, "HEAD")?;
	Ok(match (before, after) {
		(Some(before), Some(after)) if before != after => {
			Some(Record::Head { before, after, mode, label: label.to_owned() })
		},
		_ => None,
	})
}

#[derive(Clone, Copy)]
enum HeadMove {
	FastForward,
	Merge,
	Rebase,
	CherryPick,
	Revert,
	Reset,
	Pull,
}

impl HeadMove {
	const fn record_label(self) -> &'static str {
		match self {
			Self::FastForward => "fast-forward",
			Self::Merge => "merge",
			Self::Rebase => "rebase",
			Self::CherryPick => "cherry-pick",
			Self::Revert => "revert",
			Self::Reset => "reset",
			Self::Pull => "pull",
		}
	}
}

/// Runs `args`, recording `HEAD`'s move under `kind` with `mode`.
fn head_move(
	repo: &Repo,
	args: &[&str],
	kind: HeadMove,
	mode: ResetMode,
) -> Result<Outcome, GitError> {
	let before = rev(repo, "HEAD")?;
	git(repo, args)?;
	let record = head_record(repo, before, kind.record_label(), mode)?;
	let message = match (kind, &record) {
		(HeadMove::FastForward, Some(Record::Head { after, .. })) => {
			tr!("outcome.fast-forward-moved", id = short(after))
		},
		(HeadMove::FastForward, _) => tr!("outcome.fast-forward-current").into_owned(),
		(HeadMove::Merge, Some(Record::Head { after, .. })) => {
			tr!("outcome.merge-moved", id = short(after))
		},
		(HeadMove::Merge, _) => tr!("outcome.merge-current").into_owned(),
		(HeadMove::Rebase, Some(Record::Head { after, .. })) => {
			tr!("outcome.rebase-moved", id = short(after))
		},
		(HeadMove::Rebase, _) => tr!("outcome.rebase-current").into_owned(),
		(HeadMove::CherryPick, Some(Record::Head { after, .. })) => {
			tr!("outcome.cherry-pick-moved", id = short(after))
		},
		(HeadMove::CherryPick, _) => tr!("outcome.cherry-pick-current").into_owned(),
		(HeadMove::Revert, Some(Record::Head { after, .. })) => {
			tr!("outcome.revert-moved", id = short(after))
		},
		(HeadMove::Revert, _) => tr!("outcome.revert-current").into_owned(),
		(HeadMove::Reset, Some(Record::Head { after, .. })) => {
			tr!("outcome.reset-moved", id = short(after))
		},
		(HeadMove::Reset, _) => tr!("outcome.reset-current").into_owned(),
		(HeadMove::Pull, Some(Record::Head { after, .. })) => {
			tr!("outcome.pull-moved", id = short(after))
		},
		(HeadMove::Pull, _) => tr!("outcome.pull-current").into_owned(),
	};
	Ok(Outcome { message, record, commit: None, unchanged: false })
}

/// [`head_move`] (hard) for `args`, `-S` when signing commits, then `rev`.
fn signed_move(repo: &Repo, args: &[&str], rev: &str, kind: HeadMove) -> Result<Outcome, GitError> {
	let mut all = args.to_vec();
	if repo.config.sign_commits {
		all.push("-S");
	}
	all.push(operand(rev)?);
	head_move(repo, &all, kind, ResetMode::Hard)
}

/// Cherry-picks multiple commits in order (oldest first), recording `HEAD`'s
/// move for undo.
fn cherry_pick_many(repo: &Repo, ids: &[Oid]) -> Result<Outcome, GitError> {
	if ids.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-commit").into_owned()));
	}
	let mut args = vec!["cherry-pick"];
	if repo.config.sign_commits {
		args.push("-S");
	}
	for id in ids {
		args.push(operand(id)?);
	}
	with_auto_stash(repo, "cherry-pick", || {
		if in_progress(repo)?.is_none()
			&& let Ok(git_dir) = repo.git_dir()
		{
			cleanup_cp_seq(&git_dir);
		}
		head_move(repo, &args, HeadMove::CherryPick, ResetMode::Hard)
	})
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant`.
fn is_ancestor(repo: &Repo, ancestor: &str, descendant: &str) -> Result<bool, GitError> {
	match repo.git(&["merge-base", "--is-ancestor", ancestor, descendant]) {
		Ok(_) => Ok(true),
		Err(GitError::Failed { code: Some(1), .. }) => Ok(false),
		Err(error) => Err(error),
	}
}

/// Squashes a linear commit range (`oldest..=newest` ending at `HEAD`) into a
/// single commit with `summary` and `body`.
fn squash(
	repo: &Repo,
	oldest: &str,
	newest: &str,
	summary: &str,
	body: &str,
) -> Result<Outcome, GitError> {
	let oldest = operand(required(oldest, "error.empty-commit")?)?;
	let newest = operand(required(newest, "error.empty-commit")?)?;
	let message = commit_message(summary, body)?;
	let before = rev(repo, "HEAD")?;
	if before.as_deref() != Some(newest) {
		return Err(GitError::Invalid(tr!("error.squash-requires-head").into_owned()));
	}
	if !is_ancestor(repo, oldest, newest)? {
		return Err(GitError::Invalid(tr!("error.squash-requires-head").into_owned()));
	}
	let parent_spec = format!("{oldest}^");
	let Some(parent) = rev(repo, &parent_spec)? else {
		return Err(GitError::Invalid(tr!("error.squash-requires-parent").into_owned()));
	};
	// Across a merge the other side's commits would go into the squash too.
	if !repo
		.git(&["rev-list", "--merges", "-n1", &format!("{parent}..HEAD")])?
		.trim()
		.is_empty()
	{
		return Err(GitError::Invalid(tr!("error.squash-merge-history").into_owned()));
	}
	with_auto_stash(repo, "squash", || {
		let dirty = !repo.git(&["status", "--porcelain"])?.trim().is_empty();
		if dirty {
			return Err(GitError::Invalid(tr!("error.squash-requires-clean").into_owned()));
		}
		git(repo, &["reset", "--soft", &parent, "--"])?;
		let mut args = vec!["commit", "-F", "-"];
		if repo.config.sign_commits {
			args.push("-S");
		}
		if let Err(err) = git_input(repo, &args, Some(message.as_bytes())) {
			if let Some(before) = before.as_deref() {
				let _ = git(repo, &["reset", "--soft", before, "--"]);
			}
			return Err(err);
		}
		let record = head_record(repo, before, "squash", ResetMode::Soft)?;
		let id = rev(repo, "HEAD")?.unwrap_or_default();
		Ok(Outcome {
			message: tr!("outcome.squashed", id = short(&id)),
			record,
			commit: None,
			unchanged: false,
		})
	})
}

/// Whether a failed `git switch` error was caused by local working-tree or
/// untracked changes blocking checkout (eligible for [`with_auto_stash`]
/// retry).
fn is_dirty_checkout_error(err: &GitError) -> bool {
	let GitError::Failed { message, .. } = err else {
		return false;
	};
	let lower = message.to_ascii_lowercase();
	lower.contains("would be overwritten")
		|| lower.contains("would be removed")
		|| lower.contains("commit your changes or stash them")
		|| lower.contains("you have local changes")
		|| lower.contains("uncommitted changes")
}

/// Whether a fast-forward failed because both sides have commits of their own.
fn is_diverged_error(err: &GitError) -> bool {
	matches!(err, GitError::Failed { message, .. } if message.contains("Not possible to fast-forward"))
}

/// Checks out a local branch, or the local branch tracking remote branch
/// `name` (created when missing).
fn checkout(repo: &Repo, name: &str) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-branch-name")?)?;
	let is_local = local_exists(repo, name)?;
	let remote_local = if is_local {
		None
	} else {
		let Some(local) = remote_branch_local(repo, name)? else {
			return Err(GitError::Invalid(tr!("error.unknown-branch", name = name)));
		};
		let _ = operand(&local)?;
		Some(local)
	};
	let previous = previous_head(repo);
	let run_switch = || -> Result<Outcome, GitError> {
		let target = if is_local {
			git(repo, &["switch", "--", name])?;
			name.to_owned()
		} else if let Some(local) = &remote_local {
			if local_exists(repo, local)? {
				git(repo, &["switch", "--", local])?;
			} else {
				git(repo, &["switch", "-c", local, "--track", "--", name])?;
			}
			local.clone()
		} else {
			unreachable!()
		};
		let message = tr!("outcome.checkout", target = &target);
		let record = previous
			.clone()
			.map(|previous| Record::Checkout { previous, target });
		Ok(Outcome { message, record, commit: None, unchanged: false })
	};
	stash_if_blocked(repo, "checkout", run_switch)
}

/// The local name for remote-tracking branch `name` (`origin/x` → `x`),
/// `None` when `name` is not one.
fn remote_branch_local(repo: &Repo, name: &str) -> Result<Option<String>, GitError> {
	if !exists(repo, &format!("refs/remotes/{name}"))? {
		return Ok(None);
	}
	let remotes = repo.git(&["remote"])?;
	let local = remotes
		.lines()
		.map(str::trim)
		.filter_map(|remote| name.strip_prefix(remote)?.strip_prefix('/'))
		.min_by_key(|local| local.len())
		.map(str::to_owned);
	Ok(local)
}

/// Detaches `HEAD` at `rev`.
fn checkout_detached(repo: &Repo, rev_spec: &str) -> Result<Outcome, GitError> {
	let rev_spec = operand(required(rev_spec, "error.empty-commit")?)?;
	let previous = previous_head(repo);
	let run_switch = || -> Result<Outcome, GitError> {
		git(repo, &["switch", "--detach", "--", rev_spec])?;
		let target = head_ref(repo)?;
		let message = tr!("outcome.checkout-detached", target = short(&target));
		let record = previous
			.clone()
			.map(|previous| Record::Checkout { previous, target });
		Ok(Outcome { message, record, commit: None, unchanged: false })
	};
	stash_if_blocked(repo, "checkout", run_switch)
}

/// Creates branch `name` at `at` (or `HEAD`) and checks it out, auto-stashing
/// dirty worktree changes when checking out a different start point `at`.
fn create_branch(repo: &Repo, name: &str, at: Option<&str>) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "branch")?;
	let previous = previous_head(repo);
	if let Some(at) = at {
		let at = operand(at)?;
		return with_auto_stash(repo, "create branch", || {
			git(repo, &["switch", "-c", name, "--", at])?;
			let record = match (previous, rev(repo, "HEAD")?) {
				(Some(previous), Some(target)) => {
					Some(Record::BranchCreate { branch: name.to_owned(), target, previous })
				},
				_ => None,
			};
			Ok(Outcome {
				message: tr!("outcome.created-branch", name = name),
				record,
				commit: None,
				unchanged: false,
			})
		});
	}
	git(repo, &["switch", "-c", name])?;
	let record = match (previous, rev(repo, "HEAD")?) {
		(Some(previous), Some(target)) => {
			Some(Record::BranchCreate { branch: name.to_owned(), target, previous })
		},
		_ => None,
	};
	Ok(Outcome {
		message: tr!("outcome.created-branch", name = name),
		record,
		commit: None,
		unchanged: false,
	})
}

/// Renames local branch `from` to `to`.
fn rename_branch(repo: &Repo, from: &str, to: &str) -> Result<Outcome, GitError> {
	let from = operand(required(from, "error.empty-branch-name")?)?;
	let to = ref_name(repo, to, "branch")?;
	git(repo, &["branch", "-m", "--", from, to])?;
	Ok(Outcome {
		message:   tr!("outcome.renamed", from = from, to = to),
		record:    Some(Record::BranchRename { from: from.to_owned(), to: to.to_owned() }),
		commit:    None,
		unchanged: false,
	})
}

/// What [`delete_branches`] deleted: each branch with its tip, then the
/// upstreams of those that had one.
type Deleted = (Vec<(String, Oid)>, Vec<Upstream>);

/// Deletes local branches `names` (merged or not) in one `git branch -D`;
/// returns each deleted branch with its tip, in `names` order, and the
/// upstreams of those that had one (git drops them with the branch).
///
/// Every name is checked first, so a refusal deletes nothing (git itself
/// would delete the others and fail on the refused one).
///
/// # Errors
/// [`GitError::Invalid`] for an empty name, a missing branch, or one checked
/// out in any worktree (this one included); the git error.
pub fn delete_branches<'a>(
	repo: &Repo,
	names: impl IntoIterator<Item = &'a str>,
) -> Result<Deleted, GitError> {
	let names = names
		.into_iter()
		.map(|name| operand(required(name, "error.empty-branch-name")?))
		.collect::<Result<Vec<_>, _>>()?;
	if names.is_empty() {
		return Ok((Vec::new(), Vec::new()));
	}
	let held = crate::read::checked_out(repo)?;
	if let Some(name) = names.iter().find(|name| held.iter().any(|h| h == *name)) {
		return Err(GitError::Invalid(tr!("error.delete-checked-out", name = *name)));
	}
	// One `for-each-ref` for every tip: a pattern also matches the refs under
	// it (`refs/heads/a` → `refs/heads/a/b`), so lookups are exact.
	let patterns: Vec<String> = names
		.iter()
		.map(|name| format!("refs/heads/{name}"))
		.collect();
	let mut args = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
	args.extend(patterns.iter().map(String::as_str));
	let out = repo.git(&args)?;
	let tips: Vec<(&str, &str)> = out
		.lines()
		.filter_map(|line| line.strip_prefix("refs/heads/")?.split_once(' '))
		.collect();
	let deleted = names
		.iter()
		.map(|&name| {
			tips
				.iter()
				.find(|(branch, _)| *branch == name)
				.map(|(_, tip)| (name.to_owned(), (*tip).to_owned()))
				.ok_or_else(|| GitError::Invalid(tr!("error.unknown-branch", name = name)))
		})
		.collect::<Result<Vec<_>, _>>()?;
	let upstreams = upstreams(repo, &names);
	let mut args = vec!["branch", "-D", "--"];
	args.extend(&names);
	git(repo, &args)?;
	Ok((deleted, upstreams))
}

/// The upstreams (`branch.<name>.remote` and `.merge`) of the local
/// branches `names` that have both, in `names` order. Best effort: config
/// git cannot read records none (exit 1 also means none is set).
fn upstreams(repo: &Repo, names: &[&str]) -> Vec<Upstream> {
	let config = repo
		.git(&["config", "--get-regexp", r"^branch\..*\.(remote|merge)$"])
		.unwrap_or_default();
	// `branch.<name>.<key> <value>`: the name keeps its case and may hold dots.
	let value = |name: &str, key: &str| {
		let want = format!("branch.{name}.{key}");
		config.lines().find_map(|line| {
			let (k, v) = line.split_once(' ')?;
			(k == want).then(|| v.to_owned())
		})
	};
	names
		.iter()
		.filter_map(|&name| {
			Some(Upstream {
				branch: name.to_owned(),
				remote: value(name, "remote")?,
				merge:  value(name, "merge")?,
			})
		})
		.collect()
}

/// Fast-forwards local branch `target` to `source`: a merge when `target` is
/// checked out, else an in-place `git fetch . source:target`.
fn fast_forward_to(repo: &Repo, source: &str, target: &str) -> Result<Outcome, GitError> {
	let source = operand(required(source, "error.empty-source")?)?;
	let target = operand(required(target, "error.empty-branch-name")?)?;
	if current_branch(repo)?.as_deref() == Some(target) {
		return stash_if_blocked(repo, "fast-forward", || {
			head_move(
				repo,
				&["merge", "--ff-only", "--", source],
				HeadMove::FastForward,
				ResetMode::Hard,
			)
		});
	}
	let full = repo.git(&["rev-parse", "--symbolic-full-name", source])?;
	let full = Some(full.trim())
		.filter(|full| !full.is_empty())
		.unwrap_or(source);
	let refspec = format!("{full}:refs/heads/{target}");
	git(repo, &["fetch", "--", ".", &refspec])?;
	Ok(toast(tr!("outcome.fast-forward-to", target = target, source = source)))
}

/// Merges `source` into local branch `target`, switching to `target` first
/// when it is not currently checked out (auto-stashing once around the switch
/// and merge when enabled). Refuses when `target` is checked out in another
/// linked worktree.
fn merge_into(repo: &Repo, source: &str, target: &str) -> Result<Outcome, GitError> {
	let source = operand(required(source, "error.empty-source")?)?;
	let target = operand(required(target, "error.empty-branch-name")?)?;
	if !local_exists(repo, target)? {
		return Err(GitError::Invalid(tr!("error.unknown-branch", name = target)));
	}
	if rev(repo, source)?.is_none() {
		return Err(GitError::Invalid(tr!("error.no-branch-or-commit", reference = source)));
	}
	let need_switch = current_branch(repo)?.as_deref() != Some(target);
	if need_switch {
		let held = crate::read::checked_out(repo)?;
		if held.iter().any(|b| b == target) {
			return Err(GitError::Invalid(tr!("error.checked-out-elsewhere", branch = target)));
		}
	}
	let previous = need_switch.then(|| previous_head(repo)).flatten();
	with_auto_stash(repo, "merge", || {
		if need_switch {
			git(repo, &["switch", "--", target])?;
		}
		match signed_move(repo, &["merge", "--no-edit"], source, HeadMove::Merge) {
			Ok(outcome) => Ok(outcome),
			Err(err) => {
				if need_switch
					&& in_progress(repo).ok().flatten().is_none()
					&& let Some(prev) = previous.as_deref()
				{
					let _ = switch_to(repo, prev);
				}
				Err(err)
			},
		}
	})
}

/// Creates a lightweight, annotated or (per [`GitConfig::sign_tags`])
/// signed tag.
fn create_tag(
	repo: &Repo,
	name: &str,
	at: &str,
	message: Option<&str>,
) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "tag")?;
	let at = operand(required(at, "error.empty-commit")?)?;
	let message = message.map(str::trim).filter(|message| !message.is_empty());
	let mut args = vec!["tag"];
	if repo.config.sign_tags {
		args.extend(["-s", "-m", message.unwrap_or(name)]);
	} else if let Some(message) = message {
		args.extend(["-a", "-m", message]);
	}
	args.extend(["--", name, at]);
	git(repo, &args)?;
	Ok(toast(tr!("outcome.created-tag", name = name)))
}

/// Stashes tracked and untracked changes.
fn stash(repo: &Repo, message: Option<&str>) -> Result<Outcome, GitError> {
	let mut args = vec!["stash", "push", "--include-untracked"];
	let message = message.map(str::trim).filter(|message| !message.is_empty());
	if let Some(message) = message {
		args.extend(["-m", message]);
	}
	let out = git(repo, &args)?;
	if out.contains("No local changes to save") {
		return Ok(toast(tr!("outcome.nothing-to-stash")));
	}
	Ok(toast(tr!("outcome.stashed")))
}

/// `git stash <verb> stash@{index}`.
fn stash_entry(repo: &Repo, verb: &str, index: usize, message: &str) -> Result<Outcome, GitError> {
	let entry = stash_name(index);
	git(repo, &["stash", verb, &entry])?;
	Ok(toast(tr!(message, entry = entry)))
}

/// Drops the stash entries `targets`, all found first, from highest index to
/// lowest so indices never shift.
fn stash_drop_many(repo: &Repo, targets: &[Oid]) -> Result<Outcome, GitError> {
	let known = stash_oids(repo)?;
	let mut ordered = targets
		.iter()
		.map(|target| {
			known
				.iter()
				.position(|oid| oid == target)
				.ok_or_else(|| GitError::Invalid(tr!("error.stash-gone").into_owned()))
		})
		.collect::<Result<Vec<usize>, _>>()?;
	ordered.sort_unstable_by(|a, b| b.cmp(a));
	ordered.dedup();
	for &index in &ordered {
		git(repo, &["stash", "drop", &stash_name(index)])?;
	}
	match ordered.as_slice() {
		[] => Ok(toast(tr!("outcome.nothing-to-delete"))),
		[only] => Ok(toast(tr!("outcome.stash-drop", entry = stash_name(*only)))),
		all => Ok(toast(tr!("outcome.dropped-stashes", count = all.len()))),
	}
}

/// Pushes local branch `local` to `remote`/`remote_branch`.
fn push_branch(
	repo: &Repo,
	local: &str,
	remote: &str,
	remote_branch: &str,
) -> Result<Outcome, GitError> {
	let local = operand(required(local, "error.empty-branch-name")?)?;
	let remote = operand(required(remote, "error.empty-remote-name")?)?;
	let remote_branch = operand(required(remote_branch, "error.empty-branch-name")?)?;
	let refspec = format!("refs/heads/{local}:refs/heads/{remote_branch}");
	simple(
		repo,
		&["push", "--", remote, &refspec],
		tr!("outcome.pushed", branch = local, remote = remote),
	)
}

/// `git fetch --all [--prune]`.
fn fetch(repo: &Repo, prune: bool) -> Result<Outcome, GitError> {
	let mut args = vec!["fetch", "--all"];
	if prune {
		args.push("--prune");
	}
	simple(repo, &args, tr!("outcome.fetched"))
}

/// Integrates the upstream per `mode`.
fn pull(repo: &Repo, mode: PullMode) -> Result<Outcome, GitError> {
	let flags: &[&str] = match mode {
		PullMode::FetchAll => return fetch(repo, false),
		PullMode::FastForward => &["--ff", "--no-edit"],
		PullMode::FastForwardOnly => &["--ff-only"],
		PullMode::Merge => &["--no-rebase", "--no-ff", "--no-edit"],
		PullMode::Rebase => &["--rebase"],
	};
	let mut args = vec!["pull"];
	args.extend_from_slice(flags);
	if repo.config.sign_commits && mode != PullMode::FastForwardOnly {
		args.push("-S");
	}
	// Most pulls only fast-forward: that leaves uncommitted files in place, and
	// refuses before it changes anything when they are in the way.
	if repo.config.auto_stash
		&& matches!(mode, PullMode::FastForward | PullMode::FastForwardOnly)
		&& has_stashable_changes(repo)?
	{
		let args = ["pull", "--no-rebase", "--ff-only"];
		match head_move(repo, &args, HeadMove::Pull, ResetMode::Hard) {
			Err(err) if is_dirty_checkout_error(&err) => {},
			Err(err) if mode == PullMode::FastForward && is_diverged_error(&err) => {},
			result => return result,
		}
	}
	with_auto_stash(repo, "pull", || head_move(repo, &args, HeadMove::Pull, ResetMode::Hard))
}

/// Pushes the current branch to its upstream, or to the default remote
/// under the same name, setting the upstream.
fn push(repo: &Repo, force: bool) -> Result<Outcome, GitError> {
	let branch = current_branch(repo)?
		.ok_or_else(|| GitError::Invalid(tr!("error.detached-push").into_owned()))?;
	let remote = config_value(repo, &format!("branch.{branch}.remote"))?;
	let merge = config_value(repo, &format!("branch.{branch}.merge"))?;
	let mut args = vec!["push"];
	if force {
		args.push("--force-with-lease");
	}
	let (remote, refspec) = match (remote, merge) {
		(Some(remote), Some(merge)) if remote != "." => (remote, format!("HEAD:{merge}")),
		_ => {
			args.push("-u");
			(default_remote(repo)?, format!("HEAD:refs/heads/{branch}"))
		},
	};
	args.extend(["--", operand(&remote)?, &refspec]);
	simple(repo, &args, tr!("outcome.pushed", branch = &branch, remote = &remote))
}

/// `origin`, else the only remote.
fn default_remote(repo: &Repo) -> Result<String, GitError> {
	let remotes = repo.git(&["remote"])?;
	let remotes: Vec<&str> = remotes
		.lines()
		.map(str::trim)
		.filter(|r| !r.is_empty())
		.collect();
	match remotes.as_slice() {
		_ if remotes.contains(&"origin") => Ok(String::from("origin")),
		[only] => Ok((*only).to_owned()),
		[] => Err(GitError::Invalid(tr!("error.no-remote").into_owned())),
		_ => Err(GitError::Invalid(tr!("error.no-upstream").into_owned())),
	}
}

/// The current branch's upstream remote, else [`default_remote`].
fn upstream_remote(repo: &Repo) -> Result<String, GitError> {
	if let Some(branch) = current_branch(repo)?
		&& let Some(remote) = config_value(repo, &format!("branch.{branch}.remote"))?
		&& remote != "."
	{
		return Ok(remote);
	}
	default_remote(repo)
}

/// Adds remote `name` (with a distinct push URL when given) and fetches it.
fn add_remote(
	repo: &Repo,
	name: &str,
	url: &str,
	push_url: Option<&str>,
) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-remote-name")?)?;
	let url = required(url, "error.empty-remote-url")?;
	git(repo, &["remote", "add", "--", name, url])?;
	if let Some(push_url) = push_url.map(str::trim).filter(|url| !url.is_empty()) {
		git(repo, &["remote", "set-url", "--push", "--", name, push_url])?;
	}
	git(repo, &["fetch", "--", name])?;
	Ok(toast(tr!("outcome.added-remote", name = name)))
}

/// Writes commit `id` as a mailbox patch to `dest`.
fn save_patch(repo: &Repo, id: &str, dest: &Path) -> Result<Outcome, GitError> {
	let id = operand(required(id, "error.empty-commit")?)?;
	let patch = repo.git_bytes(&["format-patch", "-1", "--stdout", id, "--"], None)?;
	std::fs::write(dest, patch)?;
	Ok(toast(tr!("outcome.saved-patch", path = stencil_i18n::Arg::display(&dest.display()))))
}

/// Writes the changes of `scope` under `path` to `dest`
/// ([`crate::diff::patch_under`]).
fn save_changes(repo: &Repo, scope: &Scope, path: &str, dest: &Path) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	std::fs::write(dest, crate::diff::patch_under(repo, scope, path)?)?;
	Ok(toast(tr!("outcome.saved-patch", path = stencil_i18n::Arg::display(&dest.display()))))
}

/// The operation git is in the middle of ([`crate::read::operation_kind`]).
pub fn in_progress(repo: &Repo) -> Result<Option<OperationKind>, GitError> {
	Ok(crate::read::operation_kind(&repo.git_dir()?))
}

/// Returns whether a persisted `CherryPickSeqState` matches the currently
/// active `CHERRY_PICK_HEAD` (guarding against stale `stencil-cp-seq/` files
/// left behind by an external CLI `git cherry-pick --continue/--abort`).
fn cp_seq_matches_active(repo: &Repo, state: &CherryPickSeqState) -> bool {
	let Some(active) = rev(repo, "CHERRY_PICK_HEAD").ok().flatten() else {
		return false;
	};
	if let Some(paused) = state.paused_head.as_deref() {
		return active == paused;
	}
	state
		.steps
		.get(state.paused_index)
		.is_some_and(|step| step.oid == active)
}

/// Continues a paused cherry-pick, falling back to `git commit --allow-empty
/// --no-edit` when conflict resolution produced an empty commit so the user is
/// never trapped by an empty cherry-pick.
fn continue_cherry_pick_allow_empty(repo: &Repo) -> Result<(), GitError> {
	match git(repo, &["cherry-pick", "--continue"]) {
		Ok(_) => Ok(()),
		Err(err) => {
			if in_progress(repo)? == Some(OperationKind::CherryPick)
				&& repo
					.git(&["ls-files", "-u"])
					.unwrap_or_default()
					.trim()
					.is_empty()
				&& repo
					.git(&["diff", "--cached", "--name-only"])
					.unwrap_or_default()
					.trim()
					.is_empty()
			{
				let mut args = vec!["commit", "--allow-empty", "--no-edit"];
				if repo.config.sign_commits {
					args.push("-S");
				}
				git(repo, &args)?;
				Ok(())
			} else {
				Err(err)
			}
		},
	}
}

/// Continues (`proceed`) or aborts the in-progress operation, then puts the
/// changes auto-stashed before it back.
fn resume(repo: &Repo, proceed: bool) -> Result<Outcome, GitError> {
	let git_dir = repo.git_dir()?;
	let paused = paused_operation(repo, &git_dir)?
		.ok_or_else(|| GitError::Invalid(tr!("error.no-operation").into_owned()))?;
	let kind = paused.kind;
	let result = if proceed {
		continue_operation(repo, &git_dir, kind)
			.map(|()| toast(tr!("outcome.continued", operation = kind.label())))
	} else {
		abort_operation(repo, &git_dir, kind)
			.map(|()| toast(tr!("outcome.aborted", operation = kind.label())))
	};
	settle_auto_stash(repo, &git_dir, &paused, result)
}

/// Aborts the in-progress operation of `kind`.
fn abort_operation(repo: &Repo, git_dir: &Path, kind: OperationKind) -> Result<(), GitError> {
	// Where an interactive cherry-pick started: git knows only its last step.
	let start = (kind == OperationKind::CherryPick)
		.then(|| load_cp_seq(git_dir))
		.flatten()
		.filter(|state| cp_seq_matches_active(repo, state))
		.and_then(|state| state.orig_head);
	git(repo, &[kind.as_str(), "--abort"])?;
	match kind {
		OperationKind::Rebase => cleanup_rebase_seq(git_dir),
		OperationKind::CherryPick => cleanup_cp_seq(git_dir),
		OperationKind::Merge | OperationKind::Revert => {},
	}
	if let Some(start) = start
		&& rev(repo, "HEAD")?.as_deref() != Some(start.as_str())
	{
		git(repo, &["reset", "--merge", "-q", &start, "--"])?;
	}
	Ok(())
}

/// Continues the in-progress operation of `kind`.
fn continue_operation(repo: &Repo, git_dir: &Path, kind: OperationKind) -> Result<(), GitError> {
	match kind {
		OperationKind::Merge => {
			let mut args = vec!["commit", "--no-edit"];
			if repo.config.sign_commits {
				args.push("-S");
			}
			git(repo, &args)?;
			return Ok(());
		},
		OperationKind::Rebase => return resume_rebase(repo, git_dir, "--continue"),
		OperationKind::CherryPick | OperationKind::Revert => {},
	}
	if kind == OperationKind::CherryPick
		&& let Some(mut state) = load_cp_seq(git_dir)
	{
		if let Some(paused) = state.steps.get(state.paused_index).cloned()
			&& cp_seq_matches_active(repo, &state)
		{
			continue_cp_step(repo, git_dir, &mut state, &paused)?;
			let next = state.paused_index + 1;
			return run_cp_seq_from(repo, git_dir, &mut state, next);
		}
		cleanup_cp_seq(git_dir);
	}
	git(repo, &[kind.as_str(), "--continue"])?;
	Ok(())
}

/// Finishes the step an interactive cherry-pick paused at.
fn continue_cp_step(
	repo: &Repo,
	git_dir: &Path,
	state: &mut CherryPickSeqState,
	paused: &CherryPickSeqStep,
) -> Result<(), GitError> {
	match paused.operation {
		RebaseOperation::Drop => {},
		RebaseOperation::Pick => {
			continue_cherry_pick_allow_empty(repo)?;
			state.chain_has_reword = false;
		},
		RebaseOperation::Reword => {
			continue_cherry_pick_allow_empty(repo)?;
			state.chain_has_reword = apply_reword_amend(repo, paused.message.as_deref())?;
		},
		RebaseOperation::Squash => {
			if let Some(path) = unmerged_paths(repo, None)?.first() {
				return Err(GitError::Invalid(tr!("error.unresolved-conflict", path = path)));
			}
			let cp_head_path = git_dir.join("CHERRY_PICK_HEAD");
			let merge_msg_path = git_dir.join("MERGE_MSG");
			let saved_cp_head = std::fs::read(&cp_head_path).ok();
			let saved_merge_msg = std::fs::read(&merge_msg_path).ok();
			let _ = std::fs::remove_file(&cp_head_path);
			let _ = std::fs::remove_file(&merge_msg_path);
			if let Err(err) = finish_squash_amend(repo, &paused.oid, state.chain_has_reword) {
				if let Some(bytes) = saved_cp_head {
					let _ = std::fs::write(&cp_head_path, bytes);
				}
				if let Some(bytes) = saved_merge_msg {
					let _ = std::fs::write(&merge_msg_path, bytes);
				}
				return Err(err);
			}
		},
	}
	Ok(())
}

/// Skips the current commit during an in-progress rebase (`git rebase --skip`),
/// then puts the changes auto-stashed before it back if that finished it.
fn skip_rebase(repo: &Repo) -> Result<Outcome, GitError> {
	let git_dir = repo.git_dir()?;
	let paused = paused_operation(repo, &git_dir)?
		.ok_or_else(|| GitError::Invalid(tr!("error.no-operation").into_owned()))?;
	if paused.kind != OperationKind::Rebase {
		return Err(GitError::Invalid(tr!("error.skip-requires-rebase").into_owned()));
	}
	let result =
		resume_rebase(repo, &git_dir, "--skip").map(|()| toast(tr!("outcome.skipped-commit")));
	settle_auto_stash(repo, &git_dir, &paused, result)
}

/// Git index mode for regular files.
const MODE_FILE: u32 = 0o100_644;
/// Git index mode for submodules (gitlinks).
const MODE_GITLINK: u32 = 0o160_000;

/// Fails when a folder stands where conflicted file `path` goes: writing the
/// file would delete what is in it.
fn refuse_folder(abs: &Path, path: &str) -> Result<(), GitError> {
	if std::fs::symlink_metadata(abs).is_ok_and(|meta| meta.is_dir()) {
		return Err(GitError::Invalid(tr!("error.folder-in-the-way", path = path)));
	}
	Ok(())
}

/// Writes `bytes` to worktree file `abs`, replacing a symlink rather than
/// following it out of the repository.
fn write_worktree_file(abs: &Path, bytes: &[u8]) -> Result<(), GitError> {
	if let Some(parent) = abs.parent() {
		std::fs::create_dir_all(parent)?;
	}
	if std::fs::symlink_metadata(abs).is_ok_and(|meta| meta.is_symlink()) {
		std::fs::remove_file(abs)?;
	}
	std::fs::write(abs, bytes)?;
	Ok(())
}

/// Makes blob `oid` the resolved version of `path`: in the index, and in the
/// worktree through git's own filters (line endings, encoding, LFS), mode and
/// links included.
fn check_out_resolved(repo: &Repo, path: &str, mode: u32, oid: &str) -> Result<(), GitError> {
	let entry = format!("{mode:o},{oid},{path}");
	git(repo, &["update-index", "--add", "--cacheinfo", &entry])?;
	if mode != MODE_GITLINK {
		git(repo, &["checkout-index", "-f", "-u", "--", path])?;
	}
	Ok(())
}

/// The mode of a resolved text file: the one side's that changed it, else
/// ours; never a link's.
fn resolved_mode(repo: &Repo, path: &str) -> Result<u32, GitError> {
	let mode = |stage| Ok::<_, GitError>(stage_entry(repo, path, stage)?.map(|(mode, _)| mode));
	let (base, ours, theirs) = (mode("1")?, mode("2")?, mode("3")?);
	let picked = if ours.is_some() && ours != base {
		ours
	} else {
		theirs.or(ours)
	};
	Ok(picked
		.filter(|mode| mode & 0o170_000 == 0o100_000)
		.unwrap_or(MODE_FILE))
}

/// Writes resolved bytes to `path` and optionally stages `path`; refused when
/// the conflict or the file is no longer the one they were made from.
fn save_conflict_resolution(
	repo: &Repo,
	path: &str,
	content: &[u8],
	stage: bool,
	expected: &ConflictStamp,
) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	if stage && crate::merge::has_conflict_markers(content) {
		return Err(GitError::Invalid(tr!(
			"error.conflict-markers-remain",
			count = 1usize,
			path = path
		)));
	}
	let abs = repo.abs(path)?;
	if crate::merge::conflict_stamp(repo, path)? != *expected {
		return Err(GitError::Invalid(tr!("error.conflict-file-changed", path = path)));
	}
	refuse_folder(&abs, path)?;
	if crate::builtin::selected(&repo.config.program) {
		// No plumbing there: its own `add` turns the file into the blob.
		write_worktree_file(&abs, content)?;
		if stage {
			git(repo, &["--literal-pathspecs", "add", "--", path])?;
		}
	} else {
		let oid = git_input(repo, &["hash-object", "-w", "--stdin"], Some(content))?;
		let oid = oid.trim();
		if stage {
			check_out_resolved(repo, path, resolved_mode(repo, path)?, oid)?;
		} else {
			let filter = format!("--path={path}");
			let bytes = repo.git_bytes(&["cat-file", "--filters", &filter, oid], None)?;
			write_worktree_file(&abs, &bytes)?;
		}
	}
	Ok(toast(if stage {
		tr!("outcome.resolved-conflict", path = path)
	} else {
		tr!("outcome.saved-conflict", path = path)
	}))
}

/// Reads `(mode, oid)` for unmerged index stage `stage_num` (`"1"`, `"2"`, or
/// `"3"`) of `path` via `git ls-files -u -z`.
fn stage_entry(
	repo: &Repo,
	path: &str,
	stage_num: &str,
) -> Result<Option<(u32, String)>, GitError> {
	let out = repo.git(&["--literal-pathspecs", "ls-files", "-u", "-z", "--", path])?;
	for entry in out.split('\0') {
		let Some((meta, entry_path)) = entry.split_once('\t') else {
			continue;
		};
		if entry_path != path {
			continue;
		}
		let parts: Vec<&str> = meta.split_whitespace().collect();
		if parts.len() == 3 && parts[2] == stage_num {
			let mode = u32::from_str_radix(parts[0], 8).unwrap_or(MODE_FILE);
			return Ok(Some((mode, parts[1].to_owned())));
		}
	}
	Ok(None)
}

/// Resolves an unmerged path by taking one side (`Ours`, `Theirs`, `Base`) or
/// deleting it (`Delete`, or a side that deleted it), preserving file mode,
/// symlinks, and submodules, then staging the result.
fn take_conflict_side(repo: &Repo, path: &str, side: ConflictSide) -> Result<Outcome, GitError> {
	let path = required(path, "error.empty-path")?;
	let abs = repo.abs(path)?;
	if unmerged_paths(repo, Some(&[path.to_owned()]))?.is_empty() {
		return Err(GitError::Invalid(tr!("error.not-conflicted", path = path)));
	}
	let entry = match side {
		ConflictSide::Delete => None,
		ConflictSide::Base => stage_entry(repo, path, "1")?,
		ConflictSide::Ours => stage_entry(repo, path, "2")?,
		ConflictSide::Theirs => stage_entry(repo, path, "3")?,
	};
	let Some((mode, oid)) = entry else {
		let _ = std::fs::remove_file(&abs);
		git(repo, &["--literal-pathspecs", "rm", "-f", "--ignore-unmatch", "--", path])?;
		return Ok(toast(tr!("outcome.deleted-conflict", path = path)));
	};
	if mode != MODE_GITLINK {
		refuse_folder(&abs, path)?;
	}
	if crate::builtin::selected(&repo.config.program) {
		if mode & 0o170_000 != 0o100_000 {
			return Err(GitError::Invalid(tr!("error.builtin-conflict-side", path = path)));
		}
		write_worktree_file(&abs, &repo.git_bytes(&["cat-file", "blob", &oid], None)?)?;
		git(repo, &["--literal-pathspecs", "add", "--", path])?;
	} else {
		check_out_resolved(repo, path, mode, &oid)?;
	}
	Ok(toast(tr!("outcome.resolved-conflict", path = path)))
}

/// Unique currently unmerged paths (optionally restricted to literal `filter`
/// paths).
fn unmerged_paths(repo: &Repo, filter: Option<&[String]>) -> Result<Vec<String>, GitError> {
	let out = match filter {
		Some(paths) => repo.git(&with_paths(&["ls-files", "-u", "-z"], paths))?,
		None => repo.git(&["--literal-pathspecs", "ls-files", "-u", "-z"])?,
	};
	let mut paths: Vec<String> = Vec::new();
	let mut seen: HashSet<String> = HashSet::default();
	for entry in out.split('\0').filter(|e| !e.is_empty()) {
		if let Some((_, p)) = entry.split_once('\t')
			&& seen.insert(p.to_owned())
		{
			paths.push(p.to_owned());
		}
	}
	Ok(paths)
}

/// Fails with [`GitError::Invalid`] if any regular file in `paths` still
/// contains unresolved Git conflict markers on disk.
fn reject_conflict_markers(repo: &Repo, paths: &[String]) -> Result<(), GitError> {
	let mut with_markers: Vec<&str> = Vec::new();
	for path in paths {
		if let Ok(abs) = repo.abs(path)
			&& std::fs::symlink_metadata(&abs).is_ok_and(|meta| meta.is_file())
			&& let Ok(bytes) = std::fs::read(&abs)
			&& crate::merge::has_conflict_markers(&bytes)
		{
			with_markers.push(path.as_str());
		}
	}
	if let Some(&first) = with_markers.first() {
		return Err(GitError::Invalid(tr!(
			"error.conflict-markers-remain",
			count = with_markers.len(),
			path = first
		)));
	}
	Ok(())
}

/// Stages every currently unmerged path (`git ls-files -u`), refusing to stage
/// anything when any unmerged file on disk still contains Git conflict markers.
fn mark_all_resolved(repo: &Repo) -> Result<Outcome, GitError> {
	let paths = unmerged_paths(repo, None)?;
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.no-conflicts-to-resolve")));
	}
	reject_conflict_markers(repo, &paths)?;
	let count = paths.len();
	git(repo, &with_paths(&["add"], &paths))?;
	Ok(toast(tr!("outcome.marked-all-resolved", count = count)))
}

/// RAII private temporary directory (`0o700` on Unix) cleaned up on drop.
struct TempDirGuard(PathBuf);

impl TempDirGuard {
	fn new() -> Result<Self, GitError> {
		use std::sync::atomic::{AtomicU64, Ordering};
		static COUNTER: AtomicU64 = AtomicU64::new(0);

		let base = std::env::temp_dir();
		let pid = std::process::id();
		let nanos = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map_or(0, |d| d.as_nanos());

		for attempt in 0..32u32 {
			let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
			let dir = base.join(format!("stencil-git-merge-{pid}-{seq}-{nanos:x}-{attempt}"));
			let mut builder = std::fs::DirBuilder::new();
			#[cfg(unix)]
			{
				use std::os::unix::fs::DirBuilderExt as _;
				builder.mode(0o700);
			}
			match builder.create(&dir) {
				Ok(()) => return Ok(Self(dir)),
				Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {},
				Err(err) => return Err(err.into()),
			}
		}
		Err(
			std::io::Error::new(
				std::io::ErrorKind::AlreadyExists,
				"could not allocate private merge temp directory",
			)
			.into(),
		)
	}

	fn path(&self) -> &Path {
		&self.0
	}
}

impl Drop for TempDirGuard {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

/// Single-pass placeholder substitution for `$BASE`, `$LOCAL`, `$REMOTE`, and
/// `$MERGED` (never double-expands substituted paths).
fn expand_merge_placeholders(
	token: &str,
	base: &str,
	local: &str,
	remote: &str,
	merged: &str,
) -> (String, bool) {
	let mut out = String::with_capacity(token.len());
	let mut matched = false;
	let mut i = 0usize;
	while i < token.len() {
		let rest = &token[i..];
		let replaced = if rest.starts_with("$BASE") {
			Some(("$BASE".len(), base))
		} else if rest.starts_with("$LOCAL") {
			Some(("$LOCAL".len(), local))
		} else if rest.starts_with("$REMOTE") {
			Some(("$REMOTE".len(), remote))
		} else if rest.starts_with("$MERGED") {
			Some(("$MERGED".len(), merged))
		} else {
			None
		};
		if let Some((len, val)) = replaced {
			out.push_str(val);
			i += len;
			matched = true;
		} else if let Some(ch) = rest.chars().next() {
			out.push(ch);
			i += ch.len_utf8();
		} else {
			break;
		}
	}
	(out, matched)
}

/// Running external merge tool process plus its temporary stage snapshots.
///
/// Spawned non-blockingly via [`spawn_external_merge_tool`] so desktop callers
/// can wait on a detached thread without stalling the repository's git worker.
pub struct SpawnedMergeTool {
	child:               std::process::Child,
	waited:              bool,
	temp_dir:            Option<TempDirGuard>,
	repo:                Repo,
	path:                String,
	abs:                 PathBuf,
	before:              Option<Vec<u8>>,
	orig_existed_before: bool,
	tool:                String,
	program:             String,
	delete_orig:         bool,
}

impl Drop for SpawnedMergeTool {
	fn drop(&mut self) {
		if !self.waited {
			let _ = self.child.try_wait();
		}
	}
}

impl SpawnedMergeTool {
	/// Waits for the spawned merge tool to exit, cleans up temporary stage
	/// snapshots, verifies exit status and absence of remaining conflict
	/// markers, stages the file if cleanly resolved, and removes `<file>.orig`
	/// when `delete_orig` is true and it did not exist beforehand.
	///
	/// # Errors
	/// Returns [`GitError::Failed`] if waiting fails or the tool exits
	/// non-zero, or [`GitError::Invalid`] if conflict markers remain in the
	/// resolved or modified file.
	pub fn finish(mut self) -> Result<Outcome, GitError> {
		let status = self.child.wait();
		self.waited = true;
		drop(self.temp_dir.take());

		let status = status.map_err(|err| GitError::Failed {
			args:    self.tool.clone(),
			code:    Some(127),
			message: tr!("error.merge-tool-not-found", tool = &self.program, error = err.to_string()),
		})?;
		if !status.success() {
			return Err(GitError::Failed {
				args:    self.tool.clone(),
				code:    status.code(),
				message: tr!("error.merge-tool-failed", tool = &self.program),
			});
		}

		let still_unmerged = !self
			.repo
			.git(&["--literal-pathspecs", "ls-files", "-u", "-z", "--", &self.path])?
			.is_empty();
		let after = std::fs::read(&self.abs).ok();
		if !still_unmerged {
			if let Some(bytes) = &after
				&& crate::merge::has_conflict_markers(bytes)
			{
				return Err(GitError::Invalid(tr!(
					"error.conflict-markers-remain",
					count = 1usize,
					path = &self.path
				)));
			}
			if !self.orig_existed_before {
				cleanup_conflict_artifacts(&self.abs, self.delete_orig);
			}
			return Ok(toast(tr!("outcome.resolved-conflict", path = &self.path)));
		}
		if after != self.before {
			if let Some(bytes) = &after {
				if crate::merge::has_conflict_markers(bytes) {
					return Err(GitError::Invalid(tr!(
						"error.conflict-markers-remain",
						count = 1usize,
						path = &self.path
					)));
				}
				git(&self.repo, &["--literal-pathspecs", "add", "--", &self.path])?;
			} else {
				git(&self.repo, &[
					"--literal-pathspecs",
					"rm",
					"-f",
					"--ignore-unmatch",
					"--",
					&self.path,
				])?;
			}
			if !self.orig_existed_before {
				cleanup_conflict_artifacts(&self.abs, self.delete_orig);
			}
			return Ok(toast(tr!("outcome.resolved-conflict", path = &self.path)));
		}
		if !self.orig_existed_before {
			cleanup_conflict_artifacts(&self.abs, self.delete_orig);
		}
		Ok(Outcome {
			message:   tr!("outcome.merge-tool-unchanged", path = &self.path),
			record:    None,
			commit:    None,
			unchanged: true,
		})
	}
}

/// Spawns the configured external merge tool (or `git mergetool`) for `path`
/// without waiting for it to exit, writing stage snapshots into a private temp
/// directory owned by the returned [`SpawnedMergeTool`].
///
/// # Errors
/// Returns [`GitError::Invalid`] if `path` is empty or `tool` is malformed, or
/// [`GitError::Failed`] if the merge tool binary cannot be spawned.
pub fn spawn_external_merge_tool(
	repo: &Repo,
	path: &str,
	tool: &str,
	delete_orig: bool,
) -> Result<SpawnedMergeTool, GitError> {
	let path = required(path, "error.empty-path")?;
	let abs = repo.abs(path)?;
	let tool = tool.trim();
	let before = std::fs::read(&abs).ok();
	let orig_existed_before = std::fs::symlink_metadata(suffixed_path(&abs, ".orig")).is_ok();

	if tool.is_empty() {
		let args = ["--literal-pathspecs", "mergetool", "--no-prompt", "--", path];
		let (mut cmd, program) = if crate::builtin::selected(&repo.config.program) {
			let real_git = stencil_vcs::git::program::program().map_err(GitError::NoGit)?;
			let program = real_git.to_string_lossy().into_owned();
			let mut config = repo.config.clone();
			config.program = String::from("git");
			let mut cmd = base_command(&config)?;
			cmd.arg("-C").arg(&repo.root).args(args);
			(cmd, program)
		} else {
			(repo.command(&args)?, repo.config.program.clone())
		};
		cmd.stdin(std::process::Stdio::null());
		let child = cmd.spawn().map_err(|err| GitError::Failed {
			args:    String::from("mergetool --no-prompt"),
			code:    Some(127),
			message: tr!("error.merge-tool-not-found", tool = &program, error = err.to_string()),
		})?;
		return Ok(SpawnedMergeTool {
			child,
			waited: false,
			temp_dir: None,
			repo: repo.clone(),
			path: path.to_owned(),
			abs,
			before,
			orig_existed_before,
			tool: String::from("mergetool --no-prompt"),
			program,
			delete_orig,
		});
	}

	let tokens = split_command_line(tool);
	let Some((program, rest)) = tokens.split_first() else {
		return Err(GitError::Invalid(tr!("error.empty-merge-tool").into_owned()));
	};

	let temp_dir = TempDirGuard::new()?;
	let ext = Path::new(path)
		.extension()
		.and_then(|e| e.to_str())
		.filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
	let stage_file = |label: &str| match ext {
		Some(ext) => temp_dir.path().join(format!("{label}.{ext}")),
		None => temp_dir.path().join(label),
	};
	let base_tmp = stage_file("base");
	let ours_tmp = stage_file("ours");
	let theirs_tmp = stage_file("theirs");
	let write_stage = |stage: &str, dest: &Path| {
		let bytes = match stage_entry(repo, path, stage).ok().flatten() {
			Some((MODE_GITLINK, oid)) => oid.into_bytes(),
			Some((_, oid)) => repo
				.git_bytes(&["cat-file", "blob", &oid], None)
				.unwrap_or_default(),
			None => {
				let spec = format!(":{stage}:{path}");
				repo.git_bytes(&["show", &spec], None).unwrap_or_default()
			},
		};
		let _ = std::fs::write(dest, bytes);
	};
	write_stage("1", &base_tmp);
	write_stage("2", &ours_tmp);
	write_stage("3", &theirs_tmp);

	let base_s = base_tmp.to_string_lossy();
	let ours_s = ours_tmp.to_string_lossy();
	let theirs_s = theirs_tmp.to_string_lossy();
	let merged_s = abs.to_string_lossy();

	let mut has_placeholder = false;
	let mut args: Vec<String> = Vec::with_capacity(rest.len() + 4);
	for tok in rest {
		let (expanded, matched) =
			expand_merge_placeholders(tok, &base_s, &ours_s, &theirs_s, &merged_s);
		has_placeholder |= matched;
		args.push(expanded);
	}
	if !has_placeholder {
		args.push(ours_s.into_owned());
		args.push(base_s.into_owned());
		args.push(theirs_s.into_owned());
		args.push(merged_s.into_owned());
	}

	let mut cmd = std::process::Command::new(program);
	cmd.current_dir(&repo.root)
		.args(&args)
		.stdin(std::process::Stdio::null());
	stencil_vcs::git::program::with_login_path(&mut cmd);
	stencil_os::console::windowless(&mut cmd);
	let child = cmd.spawn().map_err(|err| GitError::Failed {
		args:    tool.to_owned(),
		code:    Some(127),
		message: tr!("error.merge-tool-not-found", tool = program, error = err.to_string()),
	})?;

	Ok(SpawnedMergeTool {
		child,
		waited: false,
		temp_dir: Some(temp_dir),
		repo: repo.clone(),
		path: path.to_owned(),
		abs,
		before,
		orig_existed_before,
		tool: tool.to_owned(),
		program: program.clone(),
		delete_orig,
	})
}

/// Launches the configured external merge tool (or `git mergetool`) for `path`
/// and waits for it to finish, staging clean resolutions and refusing files
/// that still contain conflict markers.
///
/// # Errors
/// Returns [`GitError::Invalid`] if `path` is empty, `tool` is malformed, or
/// conflict markers remain in the modified file; [`GitError::Failed`] if the
/// merge tool cannot be launched or exits non-zero.
pub fn launch_external_merge_tool(
	repo: &Repo,
	path: &str,
	tool: &str,
	delete_orig: bool,
) -> Result<Outcome, GitError> {
	spawn_external_merge_tool(repo, path, tool, delete_orig)?.finish()
}

/// Appends `suffix` directly to `path`'s file name (e.g. `foo.rs` ->
/// `foo.rs-base`).
fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
	let mut os = path.as_os_str().to_os_string();
	os.push(suffix);
	PathBuf::from(os)
}

/// Removes `<file>.orig` backup created by an external merge tool when
/// requested.
fn cleanup_conflict_artifacts(abs: &Path, delete_orig: bool) {
	if delete_orig {
		let _ = std::fs::remove_file(suffixed_path(abs, ".orig"));
	}
}

/// Splits a simple shell-like command line respecting single and double quotes.
fn split_command_line(input: &str) -> Vec<String> {
	let mut out = Vec::new();
	let mut cur = String::new();
	let mut quote: Option<char> = None;
	for ch in input.chars() {
		match quote {
			Some(q) if ch == q => quote = None,
			Some(_) => cur.push(ch),
			None if ch == '\'' || ch == '"' => quote = Some(ch),
			None if ch.is_whitespace() => {
				if !cur.is_empty() {
					out.push(std::mem::take(&mut cur));
				}
			},
			None => cur.push(ch),
		}
	}
	if !cur.is_empty() {
		out.push(cur);
	}
	out
}

/// `git lfs <op>` (`push --all` to the upstream remote).
fn lfs(repo: &Repo, op: LfsOp) -> Result<Outcome, GitError> {
	let command = match op {
		LfsOp::Checkout => "git lfs checkout",
		LfsOp::Pull => "git lfs pull",
		LfsOp::Push => "git lfs push",
		LfsOp::Prune => "git lfs prune",
	};
	let message = tr!("outcome.lfs-finished", command = command);
	if op == LfsOp::Push {
		let remote = upstream_remote(repo)?;
		return simple(repo, &["lfs", "push", "--all", "--", operand(&remote)?], message);
	}
	simple(repo, &["lfs", op.as_str()], message)
}

/// `git lfs track|untrack <pattern>`.
fn lfs_pattern(repo: &Repo, verb: &str, pattern: &str, message: &str) -> Result<Outcome, GitError> {
	let pattern = required(pattern, "error.empty-lfs-pattern")?;
	simple(repo, &["lfs", verb, "--", pattern], tr!(message, pattern = pattern))
}

/// `git sparse-checkout set` with whitespace-separated paths (disables when
/// there are none).
fn sparse_set(repo: &Repo, paths: &str) -> Result<Outcome, GitError> {
	let mut paths = paths.split_whitespace();
	let Some(first) = paths.next() else {
		return simple(repo, &["sparse-checkout", "disable"], tr!("outcome.disabled-sparse"));
	};
	let mut args = vec!["sparse-checkout", "set", "--", first];
	args.extend(paths);
	simple(repo, &args, tr!("outcome.updated-sparse"))
}

/// Creates the initial commit on an unborn `HEAD` (`--allow-empty` so both an
/// empty repository and one with staged files succeed cleanly).
fn initial_commit(repo: &Repo, summary: &str) -> Result<Outcome, GitError> {
	let summary = summary.trim();
	let summary = if summary.is_empty() {
		"Initial commit"
	} else {
		summary
	};
	let mut args = vec!["commit", "--allow-empty", "-F", "-"];
	if repo.config.sign_commits {
		args.push("-S");
	}
	git_input(repo, &args, Some(summary.as_bytes()))?;
	let head = rev(repo, "HEAD")?;
	let id = head.as_deref().map_or_default(short);
	Ok(Outcome {
		message:   tr!("outcome.committed", id = id),
		record:    None,
		commit:    head.map(|id| CommitOutcome { id, amend: false, push: None }),
		unchanged: false,
	})
}

/// Optimizes repository objects and commit-graph caches using
/// `git maintenance run`, falling back to `git gc --auto` when git lacks the
/// `maintenance` subcommand.
fn maintenance(repo: &Repo) -> Result<Outcome, GitError> {
	match git(repo, &["maintenance", "run"]) {
		Ok(_) => Ok(toast(tr!("outcome.maintenance-finished"))),
		Err(GitError::Failed { message, .. }) if is_missing_maintenance(&message) => {
			git(repo, &["gc", "--auto"])?;
			Ok(toast(tr!("outcome.maintenance-finished")))
		},
		Err(error) => Err(error),
	}
}

/// Whether `message` says git does not recognize the `maintenance` subcommand.
fn is_missing_maintenance(message: &str) -> bool {
	let lower = message.to_ascii_lowercase();
	lower.contains("is not a git command") || lower.contains("unknown subcommand")
}

/// Unique counter for ephemeral askpass / GPG helper script filenames.
static AUTH_SCRIPT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Thread-local active credentials for the single operation currently running
/// inside [`execute_with_auth`].
struct ActiveAuth {
	kind:            AuthPromptKind,
	/// What ssh or git runs to ask for the passphrase; credentials go through
	/// a credential helper instead.
	script:          Option<PathBuf>,
	/// The credential helper setting (`key=value`) that answers with them.
	helper:          Option<String>,
	passphrase_file: Option<PathBuf>,
	username:        String,
	secret:          String,
}

/// Inline git credential helper that answers `get` with username and password
/// from environment variables and ignores `store`/`erase`.
const CREDENTIAL_HELPER_USER_PASS: &str =
	"!f() { if [ \"$1\" = get ]; then printf 'username=%s\\npassword=%s\\n' \
	 \"$STENCIL_GIT_ASKPASS_USER\" \"$STENCIL_GIT_ASKPASS_SECRET\"; fi; }; f";

/// Inline git credential helper that answers `get` with password only from
/// environment variables and ignores `store`/`erase`.
const CREDENTIAL_HELPER_PASS_ONLY: &str = "!f() { if [ \"$1\" = get ]; then printf \
                                           'password=%s\\n' \"$STENCIL_GIT_ASKPASS_SECRET\"; fi; \
                                           }; f";

/// The helper setting that gives `auth` to the server `host` asked for it
/// (`https://example.com/…`) and to no other one the same command talks to:
/// another remote of `fetch --all`, a submodule's.
fn credential_helper(host: Option<&str>, auth: &AuthInput) -> Result<String, GitError> {
	let AuthPromptKind::Credentials { password_only, .. } = auth.kind else {
		return Err(GitError::Invalid(tr!("error.invalid-auth-input").into_owned()));
	};
	let helper = if password_only {
		CREDENTIAL_HELPER_PASS_ONLY
	} else {
		CREDENTIAL_HELPER_USER_PASS
	};
	let Some(host) = host else {
		return Ok(format!("credential.helper={helper}"));
	};
	let server = host.split_once("://").and_then(|(scheme, rest)| {
		let server = rest.split('/').next()?;
		let plain = !server.is_empty()
			&& server.bytes().all(|b| {
				b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':' | b'[' | b']')
			});
		(plain && matches!(scheme, "http" | "https")).then(|| format!("{scheme}://{server}"))
	});
	match server {
		Some(server) => Ok(format!("credential.{server}.helper={helper}")),
		None => Err(GitError::Invalid(tr!("error.invalid-auth-input").into_owned())),
	}
}

impl Drop for ActiveAuth {
	fn drop(&mut self) {
		super::wipe_string(&mut self.username);
		super::wipe_string(&mut self.secret);
		if let Some(path) = self.passphrase_file.take() {
			wipe_and_remove_file(&path);
		}
		if let Some(script) = self.script.take() {
			let _ = std::fs::remove_file(script);
		}
	}
}

thread_local! {
	static ACTIVE_AUTH: RefCell<Option<ActiveAuth>> = const { RefCell::new(None) };
}

/// RAII guard installing [`ActiveAuth`] for one operation and cleaning up the
/// ephemeral helper script and secret memory on drop.
struct ScopedAuth {
	previous: Option<ActiveAuth>,
}

impl ScopedAuth {
	fn install(auth: &AuthInput) -> Result<Self, GitError> {
		if auth.username.contains(['\r', '\n', '\0']) || auth.secret.contains(['\r', '\n', '\0']) {
			return Err(GitError::Invalid(tr!("error.invalid-auth-input").into_owned()));
		}
		let (name, body) = match &auth.kind {
			AuthPromptKind::Credentials { host, .. } => {
				let helper = credential_helper(host.as_deref(), auth)?;
				return Ok(Self::activate(auth, None, Some(helper), None));
			},
			AuthPromptKind::SshPassphrase { .. } => {
				// Only passphrases: ssh asks a host key question again until it
				// likes the answer, and sends one to a password prompt to the
				// server.
				#[cfg(unix)]
				let body = "#!/bin/sh\ncase \"$1\" in\n[Ee]nter\\ passphrase*) printf '%s\\n' \
				            \"$STENCIL_GIT_ASKPASS_SECRET\" ;;\n*) exit 1 ;;\nesac\n";
				#[cfg(windows)]
				let body = "@echo off\r\nsetlocal \
				            EnableDelayedExpansion\r\necho(!STENCIL_GIT_ASKPASS_SECRET!\r\n";
				#[cfg(not(any(unix, windows)))]
				let body = "";
				("askpass", body)
			},
			AuthPromptKind::GpgPassphrase => {
				#[cfg(unix)]
				#[expect(
					clippy::literal_string_with_formatting_args,
					reason = "POSIX sh `${VAR:-default}` parameter expansion, not a Rust format string"
				)]
				let body = "#!/bin/sh\nexec 4<&0\nprintf '%s\\n' \"$STENCIL_GIT_GPG_PASSPHRASE\" | \
				            {\n\texec 3<&0\n\texec 0<&4\n\texec 4<&-\n\texec \
				            \"${STENCIL_GIT_GPG_PROGRAM:-gpg}\" --batch --yes --pinentry-mode \
				            loopback --passphrase-fd 3 \"$@\"\n}\n";
				#[cfg(windows)]
				let body = "@echo off\r\nsetlocal \
				            EnableDelayedExpansion\r\n\"!STENCIL_GIT_GPG_PROGRAM!\" --batch --yes \
				            --pinentry-mode loopback --passphrase-file \
				            \"!STENCIL_GIT_GPG_PASSPHRASE_FILE!\" %*\r\n";
				#[cfg(not(any(unix, windows)))]
				let body = "";
				("gpg-wrap", body)
			},
		};
		#[cfg(windows)]
		let passphrase_file = if matches!(auth.kind, AuthPromptKind::GpgPassphrase) {
			Some(write_private_secret_file("gpg-pass", &auth.secret)?)
		} else {
			None
		};
		#[cfg(not(windows))]
		let passphrase_file: Option<PathBuf> = None;
		let script = match write_executable_script(name, body) {
			Ok(script) => script,
			Err(err) => {
				if let Some(path) = passphrase_file {
					wipe_and_remove_file(&path);
				}
				return Err(err);
			},
		};
		Ok(Self::activate(auth, Some(script), None, passphrase_file))
	}

	/// Makes `auth` the active one of this thread.
	fn activate(
		auth: &AuthInput,
		script: Option<PathBuf>,
		helper: Option<String>,
		passphrase_file: Option<PathBuf>,
	) -> Self {
		let active = ActiveAuth {
			kind: auth.kind.clone(),
			script,
			helper,
			passphrase_file,
			username: auth.username.clone(),
			secret: auth.secret.clone(),
		};
		let previous = ACTIVE_AUTH.with(|slot| slot.borrow_mut().replace(active));
		Self { previous }
	}
}

impl Drop for ScopedAuth {
	fn drop(&mut self) {
		let previous = self.previous.take();
		ACTIVE_AUTH.with(|slot| {
			// Dropping the returned ActiveAuth zeroes its buffers and deletes
			// the ephemeral helper script immediately.
			drop(std::mem::replace(&mut *slot.borrow_mut(), previous));
		});
	}
}

/// Writes an owner-restricted temporary secret file (used on Windows for
/// `gpg --passphrase-file` so stdin remains untouched for git's payload).
#[cfg(any(windows, test))]
fn write_private_secret_file(name: &str, secret: &str) -> Result<PathBuf, GitError> {
	let pid = std::process::id();
	let mut last_err = None;
	for _ in 0..16 {
		let seq = AUTH_SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
		let rand = RandomState::new().hash_one((pid, seq));
		let path =
			std::env::temp_dir().join(format!("stencil-git-{name}-{pid}-{seq}-{rand:016x}.tmp"));
		let mut opts = stencil_os::fs::private_files();
		opts.write(true).create_new(true);
		match opts.open(&path) {
			Ok(mut file) => {
				if let Err(err) = file
					.write_all(secret.as_bytes())
					.and_then(|()| file.flush())
				{
					drop(file);
					wipe_and_remove_file(&path);
					return Err(err.into());
				}
				return Ok(path);
			},
			Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
				last_err = Some(err);
			},
			Err(err) => return Err(err.into()),
		}
	}
	Err(
		last_err
			.unwrap_or_else(|| {
				std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temp secret collision")
			})
			.into(),
	)
}

/// Overwrites an ephemeral secret file with zeroes and deletes it.
fn wipe_and_remove_file(path: &Path) {
	if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(path)
		&& let Ok(meta) = file.metadata()
	{
		let len = usize::try_from(meta.len().min(64 * 1024)).unwrap_or(64 * 1024);
		if len > 0 {
			let zeroes = vec![0u8; len];
			let _ = file.write_all(&zeroes).and_then(|()| file.flush());
		}
	}
	let _ = std::fs::remove_file(path);
}

/// Formats `path` for `-c gpg.program=...` (forward slashes on Windows so
/// git's config/shell parser never unescapes backslashes).
fn git_config_path(path: &Path) -> String {
	let raw = path.to_string_lossy();
	#[cfg(windows)]
	{
		raw.replace('\\', "/")
	}
	#[cfg(not(windows))]
	{
		raw.into_owned()
	}
}

/// Atomically creates a new owner-only executable script at `path` (`0o700` on
/// Unix).
///
/// On Unix, writes through a short-lived `/bin/sh` child process with
/// `LC_ALL=C` so the multi-threaded parent never holds a write FD to the script
/// inode (which would otherwise be inherited across a concurrent `fork()` and
/// cause `ETXTBSY` on `execve`).
fn create_private_executable_file(path: &Path, body: &[u8]) -> std::io::Result<()> {
	#[cfg(unix)]
	{
		let mut child = Command::new("/bin/sh")
			.env("LC_ALL", "C")
			.args(["-c", "umask 077 && set -C && cat > \"$1\" && chmod 700 \"$1\"", "sh"])
			.arg(path)
			.stdin(std::process::Stdio::piped())
			.stdout(std::process::Stdio::null())
			.stderr(std::process::Stdio::piped())
			.spawn()?;
		let write_res = child
			.stdin
			.take()
			.map_or(Ok(()), |mut stdin| stdin.write_all(body));
		let output = child.wait_with_output()?;
		if output.status.success() {
			if let Err(err) = write_res {
				let _ = std::fs::remove_file(path);
				return Err(err);
			}
			return Ok(());
		}
		let stderr = String::from_utf8_lossy(&output.stderr);
		let lower = stderr.to_ascii_lowercase();
		if lower.contains("file exists") || lower.contains("cannot overwrite") {
			return Err(std::io::Error::new(
				std::io::ErrorKind::AlreadyExists,
				stderr.trim().to_owned(),
			));
		}
		let _ = std::fs::remove_file(path);
		write_res?;
		Err(std::io::Error::other(format!("failed to write helper script: {}", stderr.trim())))
	}
	#[cfg(not(unix))]
	{
		let mut opts = OpenOptions::new();
		opts.write(true).create_new(true);
		let mut file = opts.open(path)?;
		if let Err(err) = file.write_all(body).and_then(|()| file.flush()) {
			drop(file);
			let _ = std::fs::remove_file(path);
			return Err(err);
		}
		Ok(())
	}
}

/// Writes an owner-only executable script to the system temp directory.
/// Scripts only read environment variables and never contain secret bytes.
///
/// Uses [`create_private_executable_file`] so Unix writes avoid `ETXTBSY`.
fn write_executable_script(name: &str, body: &str) -> Result<PathBuf, GitError> {
	#[cfg(windows)]
	let ext = "cmd";
	#[cfg(not(windows))]
	let ext = "sh";

	let pid = std::process::id();
	let mut last_err = None;
	for _ in 0..16 {
		let seq = AUTH_SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
		let rand = RandomState::new().hash_one((pid, seq));
		let path =
			std::env::temp_dir().join(format!("stencil-git-{name}-{pid}-{seq}-{rand:016x}.{ext}"));
		match create_private_executable_file(&path, body.as_bytes()) {
			Ok(()) => return Ok(path),
			Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
				last_err = Some(err);
			},
			Err(err) => return Err(err.into()),
		}
	}
	Err(
		last_err
			.unwrap_or_else(|| {
				std::io::Error::new(std::io::ErrorKind::AlreadyExists, "temp script collision")
			})
			.into(),
	)
}

/// Applies the current thread's [`ActiveAuth`] (when inside
/// [`execute_with_auth`]) to `command` via environment variables and ephemeral
/// helper script paths.
pub fn apply_active_auth(command: &mut Command, config: &GitConfig) {
	ACTIVE_AUTH.with(|slot| {
		let borrow = slot.borrow();
		let Some(active) = borrow.as_ref() else {
			return;
		};
		match active.kind {
			AuthPromptKind::Credentials { .. } => {
				// Clear any configured credential helpers so stale helpers are
				// bypassed and persistent helpers (e.g. `store`) never save
				// this ephemeral secret, then supply our in-memory env helper.
				// It is always asked before git would prompt, so prompts stay off.
				command.args(["-c", "credential.helper="]);
				if let Some(helper) = &active.helper {
					command.args(["-c", helper]);
				}
				// Servers that take a token alone accept any user name with it.
				let user = if active.username.is_empty() {
					"git"
				} else {
					active.username.as_str()
				};
				command
					.env("STENCIL_GIT_ASKPASS_USER", user)
					.env("STENCIL_GIT_ASKPASS_SECRET", &active.secret);
			},
			AuthPromptKind::SshPassphrase { .. } => {
				if let Some(script) = &active.script {
					command.env("SSH_ASKPASS", script);
				}
				command
					.env("SSH_ASKPASS_REQUIRE", "force")
					.env("STENCIL_GIT_ASKPASS_SECRET", &active.secret);
				if std::env::var_os("DISPLAY").is_none() {
					command.env("DISPLAY", "stencil:0");
				}
			},
			AuthPromptKind::GpgPassphrase => {
				let gpg = if config.gpg_program.trim().is_empty() {
					"gpg"
				} else {
					config.gpg_program.trim()
				};
				if let Some(script) = &active.script {
					command.args(["-c", &format!("gpg.program={}", git_config_path(script))]);
				}
				command.env("STENCIL_GIT_GPG_PROGRAM", gpg);
				if let Some(passphrase_file) = &active.passphrase_file {
					command.env("STENCIL_GIT_GPG_PASSPHRASE_FILE", passphrase_file);
				} else {
					command.env("STENCIL_GIT_GPG_PASSPHRASE", &active.secret);
				}
			},
		}
	});
}

/// Builds `git fetch --deepen=<n>` args.
fn deepen_args(depth: u32) -> Result<Vec<String>, GitError> {
	if depth == 0 {
		return Err(GitError::Invalid(tr!("error.invalid-depth").into_owned()));
	}
	Ok(vec![String::from("fetch"), format!("--deepen={depth}")])
}

/// `git fetch --deepen=<depth>`.
fn deepen(repo: &Repo, depth: u32) -> Result<Outcome, GitError> {
	let owned = deepen_args(depth)?;
	let args: Vec<&str> = owned.iter().map(String::as_str).collect();
	simple(repo, &args, tr!("outcome.deepened", count = depth))
}

/// `git fetch --unshallow`.
fn unshallow(repo: &Repo) -> Result<Outcome, GitError> {
	simple(repo, &["fetch", "--unshallow"], tr!("outcome.unshallowed"))
}

/// `git submodule add -- <url> <path>`.
fn submodule_add(repo: &Repo, url: &str, path: &str) -> Result<Outcome, GitError> {
	let url = required(url, "error.empty-submodule-url")?;
	let path = operand(required(path, "error.empty-path")?)?;
	simple(repo, &["submodule", "add", "--", url, path], tr!("outcome.submodule-added", path = path))
}

/// `git submodule init [-- <path>]`.
fn submodule_init(repo: &Repo, path: Option<&str>) -> Result<Outcome, GitError> {
	let mut args = vec!["submodule", "init"];
	if let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) {
		args.extend(["--", operand(p)?]);
	}
	simple(repo, &args, tr!("outcome.submodule-inited"))
}

/// Builds `git submodule update` args.
fn submodule_update_args(
	path: Option<&str>,
	init: bool,
	recursive: bool,
) -> Result<Vec<String>, GitError> {
	let mut args = vec![String::from("submodule"), String::from("update")];
	if init {
		args.push(String::from("--init"));
	}
	if recursive {
		args.push(String::from("--recursive"));
	}
	if let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) {
		args.push(String::from("--"));
		args.push(operand(p)?.to_owned());
	}
	Ok(args)
}

/// `git submodule update [--init] [--recursive] [-- <path>]`.
fn submodule_update(
	repo: &Repo,
	path: Option<&str>,
	init: bool,
	recursive: bool,
) -> Result<Outcome, GitError> {
	let owned = submodule_update_args(path, init, recursive)?;
	let args: Vec<&str> = owned.iter().map(String::as_str).collect();
	simple(repo, &args, tr!("outcome.submodule-updated"))
}

/// `git submodule sync [-- <path>]`.
fn submodule_sync(repo: &Repo, path: Option<&str>) -> Result<Outcome, GitError> {
	let mut args = vec!["submodule", "sync"];
	if let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) {
		args.extend(["--", operand(p)?]);
	}
	simple(repo, &args, tr!("outcome.submodule-synced"))
}

/// Builds `git worktree add` args.
fn worktree_add_args(
	path: &Path,
	target: &str,
	new_branch: Option<&str>,
) -> Result<Vec<String>, GitError> {
	let path_str = path.to_string_lossy();
	let path_str = required(&path_str, "error.empty-path")?;
	let target = operand(required(target, "error.empty-commit")?)?;
	let mut args = vec![String::from("worktree"), String::from("add")];
	if let Some(branch) = new_branch.map(str::trim).filter(|b| !b.is_empty()) {
		args.push(String::from("-b"));
		args.push(operand(branch)?.to_owned());
	}
	args.push(String::from("--"));
	args.push(path_str.to_owned());
	args.push(target.to_owned());
	Ok(args)
}

/// `git worktree add [-b <new_branch>] -- <path> <target>`.
fn worktree_add(
	repo: &Repo,
	path: &Path,
	target: &str,
	new_branch: Option<&str>,
) -> Result<Outcome, GitError> {
	let owned = worktree_add_args(path, target, new_branch)?;
	let args: Vec<&str> = owned.iter().map(String::as_str).collect();
	simple(
		repo,
		&args,
		tr!("outcome.worktree-added", path = stencil_i18n::Arg::display(&path.display())),
	)
}

/// `git worktree lock [--reason <reason>] -- <path>`.
fn worktree_lock(repo: &Repo, path: &Path, reason: Option<&str>) -> Result<Outcome, GitError> {
	let path_str = path.to_string_lossy();
	let path_str = required(&path_str, "error.empty-path")?;
	let mut args = vec!["worktree", "lock"];
	if let Some(r) = reason.map(str::trim).filter(|r| !r.is_empty()) {
		args.extend(["--reason", r]);
	}
	args.extend(["--", path_str]);
	simple(
		repo,
		&args,
		tr!("outcome.worktree-locked", path = stencil_i18n::Arg::display(&path.display())),
	)
}

/// `git worktree unlock -- <path>`.
fn worktree_unlock(repo: &Repo, path: &Path) -> Result<Outcome, GitError> {
	let path_str = path.to_string_lossy();
	let path_str = required(&path_str, "error.empty-path")?;
	simple(
		repo,
		&["worktree", "unlock", "--", path_str],
		tr!("outcome.worktree-unlocked", path = stencil_i18n::Arg::display(&path.display())),
	)
}

/// `git worktree remove [--force] -- <path>`.
fn worktree_remove(repo: &Repo, path: &Path, force: bool) -> Result<Outcome, GitError> {
	let path_str = path.to_string_lossy();
	let path_str = required(&path_str, "error.empty-path")?;
	let mut args = vec!["worktree", "remove"];
	if force {
		args.push("--force");
	}
	args.extend(["--", path_str]);
	simple(
		repo,
		&args,
		tr!("outcome.worktree-removed", path = stencil_i18n::Arg::display(&path.display())),
	)
}

/// All configured remote names, or [`GitError::Invalid`] when none exist.
fn configured_remotes(repo: &Repo) -> Result<Vec<String>, GitError> {
	let out = repo.git(&["remote"])?;
	let remotes: Vec<String> = out
		.lines()
		.map(str::trim)
		.filter(|r| !r.is_empty())
		.map(str::to_owned)
		.collect();
	if remotes.is_empty() {
		return Err(GitError::Invalid(tr!("error.no-remote").into_owned()));
	}
	Ok(remotes)
}

/// Fails unless [`worktree_remove_with_branch`] can go through: `path` is a
/// linked worktree with `branch` checked out, unlocked, without changes unless
/// `force`, and no other worktree holds the branch.
fn check_removable_worktree(
	repo: &Repo,
	path: &Path,
	branch: &str,
	force: bool,
) -> Result<(), GitError> {
	let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
	let wanted = real(path);
	let head = format!("branch refs/heads/{branch}");
	let list = repo.git(&["worktree", "list", "--porcelain"])?;
	let mut found = false;
	// The first block is the main worktree.
	for (at, block) in list.split("\n\n").enumerate() {
		let Some(root) = block
			.lines()
			.find_map(|line| line.strip_prefix("worktree "))
		else {
			continue;
		};
		let holds = block.lines().any(|line| line == head);
		if real(Path::new(root)) == wanted {
			if at == 0 || !holds {
				return Err(GitError::Invalid(tr!("error.worktree-other-branch", branch = branch)));
			}
			if block
				.lines()
				.any(|line| line == "locked" || line.starts_with("locked "))
			{
				return Err(GitError::Invalid(tr!("error.worktree-locked").into_owned()));
			}
			found = true;
		} else if holds {
			return Err(GitError::Invalid(tr!("error.checked-out-elsewhere", branch = branch)));
		}
	}
	if !found {
		return Err(GitError::Invalid(tr!("error.worktree-other-branch", branch = branch)));
	}
	if !force && path.exists() {
		let worktree = Repo { root: path.to_path_buf(), config: repo.config.clone() };
		if !worktree.git(&["status", "--porcelain"])?.trim().is_empty() {
			return Err(GitError::Invalid(tr!("error.worktree-dirty").into_owned()));
		}
	}
	Ok(())
}

/// Removes linked worktree `path`, deletes its local `branch`, and optionally
/// deletes `(remote, remote_branch)` on the remote.
///
/// Checks first that nothing local stands in the way, then deletes the remote
/// branch, so neither a refusal nor a network error leaves half of it done.
fn worktree_remove_with_branch(
	repo: &Repo,
	path: &Path,
	branch: &str,
	delete_remote: Option<&(String, String)>,
	force: bool,
) -> Result<Outcome, GitError> {
	let path_str = path.to_string_lossy();
	let _ = required(&path_str, "error.empty-path")?;
	let branch = operand(required(branch, "error.empty-branch-name")?)?;
	let remote_target = match delete_remote {
		Some((remote, rb)) => {
			let remote = operand(required(remote, "error.empty-remote-name")?)?;
			let rb = operand(required(rb, "error.empty-branch-name")?)?;
			Some((remote, rb))
		},
		None => None,
	};
	if !local_exists(repo, branch)? {
		return Err(GitError::Invalid(tr!("error.unknown-branch", name = branch)));
	}
	check_removable_worktree(repo, path, branch, force)?;
	if let Some((remote, rb)) = remote_target {
		let refspec = format!("refs/heads/{rb}");
		git(repo, &["push", "--delete", "--", remote, &refspec])?;
	}
	worktree_remove(repo, path, force)?;
	let (deleted, upstreams) = delete_branches(repo, [branch])?;
	let record =
		(!deleted.is_empty()).then_some(Record::BranchDelete { branches: deleted, upstreams });
	let message = if let Some((remote, _)) = remote_target {
		tr!(
			"outcome.worktree-removed-with-branch-remote",
			path = stencil_i18n::Arg::display(&path.display()),
			branch = branch,
			remote = remote
		)
	} else {
		tr!(
			"outcome.worktree-removed-with-branch",
			path = stencil_i18n::Arg::display(&path.display()),
			branch = branch
		)
	};
	Ok(Outcome { message, record, commit: None, unchanged: false })
}

/// `git fetch -- <remote>`.
fn fetch_remote(repo: &Repo, remote: &str) -> Result<Outcome, GitError> {
	let remote = operand(required(remote, "error.empty-remote-name")?)?;
	simple(repo, &["fetch", "--", remote], tr!("outcome.fetched-remote", remote = remote))
}

/// Updates a remote's fetch URL and optional distinct push URL.
fn edit_remote(
	repo: &Repo,
	name: &str,
	url: &str,
	push_url: Option<&str>,
) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-remote-name")?)?;
	let url = required(url, "error.empty-remote-url")?;
	git(repo, &["remote", "set-url", "--", name, url])?;
	let push_url = push_url.map(str::trim).filter(|u| !u.is_empty());
	if let Some(push_url) = push_url {
		git(repo, &["remote", "set-url", "--push", "--", name, push_url])?;
	} else {
		let key = format!("remote.{name}.pushurl");
		if config_value(repo, &key)?.is_some() {
			git(repo, &["config", "--unset-all", "--", &key])?;
		}
	}
	Ok(toast(tr!("outcome.edited-remote", name = name)))
}

/// Sets or unsets local `branch`'s upstream tracking ref.
fn set_upstream(repo: &Repo, branch: &str, upstream: Option<&str>) -> Result<Outcome, GitError> {
	let branch = operand(required(branch, "error.empty-branch-name")?)?;
	if let Some(upstream) = upstream.map(str::trim).filter(|u| !u.is_empty()) {
		let upstream = operand(upstream)?;
		let flag = format!("--set-upstream-to={upstream}");
		simple(
			repo,
			&["branch", &flag, "--", branch],
			tr!("outcome.set-upstream", branch = branch, upstream = upstream),
		)
	} else {
		simple(
			repo,
			&["branch", "--unset-upstream", "--", branch],
			tr!("outcome.unset-upstream", branch = branch),
		)
	}
}

/// Deletes local branch `name` and remote branch `remote/remote_branch`,
/// verifying first that `name` exists locally and is not checked out in any
/// worktree so a failure never leaves a half-deleted state.
fn delete_branch_both(
	repo: &Repo,
	name: &str,
	remote: &str,
	remote_branch: &str,
) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-branch-name")?)?;
	let remote = operand(required(remote, "error.empty-remote-name")?)?;
	let remote_branch = operand(required(remote_branch, "error.empty-branch-name")?)?;
	let held = crate::read::checked_out(repo)?;
	if held.iter().any(|h| h == name) {
		return Err(GitError::Invalid(tr!("error.delete-checked-out", name = name)));
	}
	if !local_exists(repo, name)? {
		return Err(GitError::Invalid(tr!("error.unknown-branch", name = name)));
	}
	let refspec = format!("refs/heads/{remote_branch}");
	git(repo, &["push", "--delete", "--", remote, &refspec])?;
	let (deleted, upstreams) = delete_branches(repo, [name])?;
	let record =
		(!deleted.is_empty()).then_some(Record::BranchDelete { branches: deleted, upstreams });
	Ok(Outcome {
		message: tr!("outcome.deleted-branch-both", name = name, remote = remote),
		record,
		commit: None,
		unchanged: false,
	})
}

/// Runs `git push <args> -- <remote> <refspec>` for every one of `remotes`,
/// also after one failed; then reports the first failure.
fn push_to_all(
	repo: &Repo,
	args: &[&str],
	remotes: &[String],
	refspec: &str,
) -> Result<(), GitError> {
	let mut result = Ok(());
	for remote in remotes {
		let mut all = vec!["push"];
		all.extend_from_slice(args);
		let pushed = operand(remote).and_then(|remote| {
			all.extend(["--", remote, refspec]);
			git(repo, &all).map(|_| ())
		});
		result = result.and(pushed);
	}
	result
}

/// Pushes tag `refs/tags/<name>` to every configured remote.
fn push_tag_all(repo: &Repo, name: &str) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-tag-name")?)?;
	let refspec = format!("refs/tags/{name}");
	if !exists(repo, &refspec)? {
		return Err(GitError::Invalid(tr!("error.unknown-tag", name = name)));
	}
	let remotes = configured_remotes(repo)?;
	push_to_all(repo, &[], &remotes, &refspec)?;
	Ok(toast(tr!("outcome.pushed-tag-all", name = name, count = remotes.len())))
}

/// Deletes `refs/tags/<name>` on `remote`.
fn delete_tag_remote(repo: &Repo, remote: &str, name: &str) -> Result<Outcome, GitError> {
	let remote = operand(required(remote, "error.empty-remote-name")?)?;
	let name = operand(required(name, "error.empty-tag-name")?)?;
	let refspec = format!("refs/tags/{name}");
	simple(
		repo,
		&["push", "--delete", "--", remote, &refspec],
		tr!("outcome.deleted-tag-remote", name = name, remote = remote),
	)
}

/// Deletes `refs/tags/<name>` on every configured remote.
fn delete_tag_all_remotes(repo: &Repo, name: &str) -> Result<Outcome, GitError> {
	let name = operand(required(name, "error.empty-tag-name")?)?;
	let remotes = configured_remotes(repo)?;
	let refspec = format!("refs/tags/{name}");
	push_to_all(repo, &["--delete"], &remotes, &refspec)?;
	Ok(toast(tr!("outcome.deleted-tag-all-remotes", name = name, count = remotes.len())))
}

/// Converts or re-annotates local tag `name` with `message` (honoring
/// [`GitConfig::sign_tags`]).
fn annotate_tag(repo: &Repo, name: &str, message: &str) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "tag")?;
	let message = required(message, "error.empty-tag-message")?;
	let full = format!("refs/tags/{name}");
	if !exists(repo, &full)? {
		return Err(GitError::Invalid(tr!("error.unknown-tag", name = name)));
	}
	let commit =
		rev(repo, &full)?.ok_or_else(|| GitError::Invalid(tr!("error.unknown-tag", name = name)))?;
	let mut args = vec!["tag", "-f"];
	if repo.config.sign_tags {
		args.push("-s");
	} else {
		args.push("-a");
	}
	args.extend(["-m", message, "--", name, &commit]);
	git(repo, &args)?;
	Ok(toast(tr!("outcome.annotated-tag", name = name)))
}

/// Puts commit `oid` on top of the stash list as `message`.
fn store_stash(repo: &Repo, oid: &str, message: &str) -> Result<(), GitError> {
	let message = if message.trim().is_empty() {
		"stash"
	} else {
		message
	};
	git(repo, &["stash", "store", "-m", message, oid])?;
	Ok(())
}

/// Rewrites the reflog message of the stash entry `target` while keeping every
/// stash's exact commit OID and position in the stack.
fn edit_stash_message(repo: &Repo, target: &str, message: &str) -> Result<Outcome, GitError> {
	let message = required(message, "error.empty-stash-message")?;
	if message.contains(['\n', '\r', '\0']) {
		return Err(GitError::Invalid(tr!("error.multiline-stash-message").into_owned()));
	}
	let raw = repo.git(&["stash", "list", "-z", "--no-show-signature", "--format=%H%x1f%gs"])?;
	let mut top: Vec<(&str, &str)> = Vec::new();
	for (oid, text) in raw
		.split('\0')
		.filter_map(|record| record.split_once('\x1f'))
	{
		let (oid, text) = (oid.trim(), text.trim_end_matches(['\r', '\n']));
		top.push((oid, text));
		if oid == target {
			break;
		}
	}
	let Some(&(_, old)) = top.last().filter(|(oid, _)| *oid == target) else {
		return Err(GitError::Invalid(tr!("error.stash-gone").into_owned()));
	};
	let index = top.len() - 1;
	if index == 0 {
		// Storing the commit already on top changes nothing: it goes first.
		git(repo, &["stash", "drop", "-q", "stash@{0}"])?;
		if let Err(error) = store_stash(repo, target, message) {
			let _ = store_stash(repo, target, old);
			return Err(error);
		}
	} else {
		// The new copies first, then the old ones go: whatever stops this, no
		// entry is missing.
		for (stored, &(oid, text)) in top.iter().rev().enumerate() {
			let text = if stored == 0 { message } else { text };
			if let Err(error) = store_stash(repo, oid, text) {
				for _ in 0..stored {
					git(repo, &["stash", "drop", "-q", "stash@{0}"])?;
				}
				return Err(error);
			}
		}
		let first_old = stash_name(top.len());
		for _ in 0..top.len() {
			git(repo, &["stash", "drop", "-q", &first_old])?;
		}
	}
	Ok(toast(tr!("outcome.edited-stash-message", entry = stash_name(index))))
}

/// Creates and checks out branch `name` from the stash entry `target` (`git
/// stash branch`), auto-stashing any dirty worktree changes first.
fn create_branch_from_stash(repo: &Repo, target: &str, name: &str) -> Result<Outcome, GitError> {
	let name = ref_name(repo, name, "branch")?;
	let shown = stash_name(known_stash(repo, target)?);
	with_auto_stash(repo, "create branch from stash", || {
		// Looked up again: the auto-stash moved it.
		let entry = stash_name(known_stash(repo, target)?);
		git(repo, &["stash", "branch", name, &entry])?;
		Ok(toast(tr!("outcome.created-branch-from-stash", name = name, entry = shown)))
	})
}

/// Drops one or more non-merge ancestor commits from the current branch's
/// linear history (rebasing descendants on top with auto-stash, or resetting
/// to `oldest^` when every commit in `oldest..=HEAD` is dropped).
fn drop_commits(repo: &Repo, ids: &[Oid]) -> Result<Outcome, GitError> {
	if ids.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-commit").into_owned()));
	}
	let head = rev(repo, "HEAD")?
		.ok_or_else(|| GitError::Invalid(tr!("error.unresolved-head").into_owned()))?;
	let mut drop_set: HashSet<Oid> = HashSet::default();
	let mut ordered: Vec<Oid> = Vec::with_capacity(ids.len());
	for raw in ids {
		let oid = resolve_commit_oid(repo, raw.trim())?;
		if drop_set.insert(oid.clone()) {
			ordered.push(oid);
		}
	}
	for oid in &ordered {
		if !is_ancestor(repo, oid, &head)? {
			return Err(GitError::Invalid(tr!("error.drop-not-ancestor").into_owned()));
		}
		let parents = repo.git(&["rev-list", "--parents", "-n1", oid])?;
		let parent_count = parents.split_whitespace().count();
		if parent_count > 2 {
			return Err(GitError::Invalid(tr!("error.drop-merge-history").into_owned()));
		}
		if parent_count < 2 || rev(repo, &format!("{oid}^"))?.is_none() {
			return Err(GitError::Invalid(tr!("error.drop-requires-parent").into_owned()));
		}
	}
	let mut oldest = ordered[0].as_str();
	for oid in &ordered[1..] {
		if is_ancestor(repo, oid, oldest)? {
			oldest = oid.as_str();
		}
	}
	for oid in &ordered {
		if oid != oldest && !is_ancestor(repo, oldest, oid)? {
			return Err(GitError::Invalid(tr!("error.drop-merge-history").into_owned()));
		}
	}
	let has_merge_above = !repo
		.git(&["rev-list", "--merges", "-n1", &format!("{oldest}..HEAD")])?
		.trim()
		.is_empty();
	if has_merge_above {
		return Err(GitError::Invalid(tr!("error.drop-merge-history").into_owned()));
	}
	let base = rev(repo, &format!("{oldest}^"))?
		.ok_or_else(|| GitError::Invalid(tr!("error.drop-requires-parent").into_owned()))?;
	let history = crate::read::rebase_steps(repo, Some(&base))?;
	let plan: Vec<RebasePlanStep> = history
		.into_iter()
		.map(|step| {
			if drop_set.contains(&step.sha) {
				RebasePlanStep::drop_step(step.sha)
			} else {
				RebasePlanStep::pick(step.sha)
			}
		})
		.collect();
	let message = tr!("outcome.dropped-commits", count = drop_set.len());
	if plan.iter().all(|step| step.operation.is_drop()) {
		return with_auto_stash(repo, "drop commits", || {
			reset_keep(repo, &base)?;
			let record = head_record(repo, Some(head), "reset", ResetMode::Hard)?;
			Ok(Outcome { message, record, commit: None, unchanged: false })
		});
	}
	interactive_rebase(repo, Some(&base), &plan, repo.config.auto_stash, None, message)
}

/// The paths with staged changes, all of which the worktree has too.
///
/// # Errors
/// [`GitError::Invalid`] when a staged version differs from the file in the
/// worktree, so that a reset would lose it, or a path is unmerged; the git
/// error.
pub fn staged_paths(repo: &Repo) -> Result<Vec<String>, GitError> {
	let status =
		repo.git(&["status", "--porcelain", "-z", "--no-renames", "--untracked-files=no"])?;
	let mut staged = Vec::new();
	for entry in status.split('\0') {
		let Some((state, path)) = entry.split_at_checked(3) else {
			continue;
		};
		match state.as_bytes() {
			[b' ', ..] => {},
			[_, b' ', _] => staged.push(path.to_owned()),
			[b'U', _, _] | [_, b'U', _] | b"AA " | b"DD " => {
				return Err(GitError::Invalid(tr!("error.unresolved-conflict", path = path)));
			},
			_ => return Err(GitError::Invalid(tr!("error.partly-staged", path = path))),
		}
	}
	Ok(staged)
}

/// Moves `HEAD` and its branch to `to`, taking the files that differ along and
/// keeping every uncommitted change, staged ones staged.
///
/// # Errors
/// [`GitError::Invalid`] when a change is in the way; nothing moved then.
pub fn reset_keep(repo: &Repo, to: &str) -> Result<(), GitError> {
	let to = operand(to)?;
	let staged = staged_paths(repo)?;
	if !crate::builtin::selected(&repo.config.program) {
		// `--keep` takes a file that only has a new date for a changed one.
		let _ = git(repo, &["update-index", "-q", "--refresh"]);
	}
	git(repo, &["reset", "-q", "--keep", to, "--"]).map_err(|error| match error {
		GitError::Failed { message, .. } => {
			GitError::Invalid(tr!("error.changes-in-the-way", error = &message))
		},
		other => other,
	})?;
	// `--keep` unstages; the worktree has the same content (checked above).
	let (present, deleted): (Vec<String>, Vec<String>) = staged
		.into_iter()
		.partition(|path| std::fs::symlink_metadata(repo.root.join(path)).is_ok());
	for paths in present.chunks(256) {
		git(repo, &with_paths(&["add", "-f"], paths))?;
	}
	for paths in deleted.chunks(256) {
		git(repo, &with_paths(&["rm", "--cached", "-q", "--ignore-unmatch"], paths))?;
	}
	Ok(())
}

/// Discards uncommitted modifications (and untracked files) inside submodule
/// `path`.
fn submodule_discard(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = operand(required(path, "error.empty-path")?)?;
	let abs = repo.abs(path)?;
	git(repo, &["submodule", "update", "--force", "--checkout", "--", path])?;
	if abs.is_dir() && abs.join(".git").exists() {
		let sub_repo = Repo { root: abs, config: repo.config.clone() };
		git(&sub_repo, &["clean", "-fd"])?;
	}
	Ok(toast(tr!("outcome.submodule-discarded", path = path)))
}

/// Deinitializes and removes submodule `path`.
fn submodule_remove(repo: &Repo, path: &str) -> Result<Outcome, GitError> {
	let path = operand(required(path, "error.empty-path")?)?;
	repo.abs(path)?;
	git(repo, &["submodule", "deinit", "-f", "--", path])?;
	git(repo, &["--literal-pathspecs", "rm", "-f", "--", path])?;
	Ok(toast(tr!("outcome.submodule-removed", path = path)))
}

/// Updates submodule `path`'s configured remote URL (`git submodule set-url`).
fn submodule_edit_url(repo: &Repo, path: &str, url: &str) -> Result<Outcome, GitError> {
	let path = operand(required(path, "error.empty-path")?)?;
	repo.abs(path)?;
	let url = operand(required(url, "error.empty-submodule-url")?)?;
	if url.bytes().any(|b| b < 0x20 || b == 0x7f) {
		return Err(GitError::Invalid(tr!("error.invalid-submodule-url").into_owned()));
	}
	git(repo, &["submodule", "set-url", "--", path, url])?;
	Ok(toast(tr!("outcome.submodule-url-updated", path = path)))
}

/// Stages submodule `path`'s current HEAD pointer and commits it in the
/// superproject (`git add -- <path>` + `git commit -m <message> -- <path>`).
fn submodule_commit(repo: &Repo, path: &str, message: &str) -> Result<Outcome, GitError> {
	let path = operand(required(path, "error.empty-path")?)?;
	repo.abs(path)?;
	let message = required(message, "error.empty-commit-summary")?;
	git(repo, &["--literal-pathspecs", "add", "--", path])?;
	let before = rev(repo, "HEAD")?;
	let mut args = vec!["--literal-pathspecs", "commit"];
	if repo.config.sign_commits {
		args.push("-S");
	}
	args.extend(["-m", message, "--", path]);
	git(repo, &args)?;
	let record = head_record(repo, before, "commit", ResetMode::Soft)?;
	Ok(Outcome {
		message: tr!("outcome.submodule-committed", path = path),
		record,
		commit: None,
		unchanged: false,
	})
}

/// Applies patch file `path` to the working tree (`git apply`), reading its
/// bytes before auto-stashing so even an untracked patch file inside the
/// worktree applies cleanly. Relative paths resolve against `repo.root`, and
/// input is restricted to regular files up to 64 MiB.
fn apply_patch(repo: &Repo, path: &Path) -> Result<Outcome, GitError> {
	const MAX_PATCH_BYTES: u64 = 64 * 1024 * 1024;
	let path_str = path.to_string_lossy();
	let _ = required(&path_str, "error.empty-path")?;
	let abs = if path.is_absolute() {
		path.to_path_buf()
	} else {
		repo.root.join(path)
	};
	let meta = std::fs::metadata(&abs)?;
	if !meta.is_file() {
		return Err(GitError::Invalid(tr!("error.patch-not-a-file", path = &*path_str)));
	}
	let mut patch = Vec::new();
	std::fs::File::open(&abs)?
		.take(MAX_PATCH_BYTES + 1)
		.read_to_end(&mut patch)?;
	if patch.len() as u64 > MAX_PATCH_BYTES {
		return Err(GitError::Invalid(tr!(
			"error.patch-too-large",
			path = &*path_str,
			max = MAX_PATCH_BYTES >> 20
		)));
	}
	with_auto_stash(repo, "apply patch", || {
		git_input(repo, &["apply"], Some(&patch))?;
		Ok(toast(tr!("outcome.applied-patch", path = stencil_i18n::Arg::display(&path.display()))))
	})
}

/// Deletes multiple working-tree files or untracked directories in one batch,
/// validating every path before removing any entry.
fn delete_files(repo: &Repo, paths: &[String]) -> Result<Outcome, GitError> {
	if paths.is_empty() {
		return Ok(toast(tr!("outcome.nothing-to-delete")));
	}
	let mut resolved = Vec::with_capacity(paths.len());
	for raw in paths {
		let p = required(raw, "error.empty-path")?;
		match repo.abs(p) {
			Ok(abs) => {
				refuse_repository(&abs, p)?;
				resolved.push(abs);
			},
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
			Err(error) => return Err(error.into()),
		}
	}
	for abs in &resolved {
		remove_path(abs)?;
	}
	let message = match paths {
		[only] => tr!("outcome.deleted-item", name = only),
		all => tr!("outcome.deleted-files", count = all.len()),
	};
	Ok(toast(message))
}

/// Appends those of `patterns` that are not in the root `.gitignore` yet.
fn ignore(repo: &Repo, patterns: &[String]) -> Result<Outcome, GitError> {
	let mut cleaned = Vec::with_capacity(patterns.len());
	for raw in patterns {
		let trimmed = raw.trim();
		if trimmed.is_empty() {
			continue;
		}
		if trimmed.contains(['\r', '\n', '\0']) {
			return Err(GitError::Invalid(tr!("error.invalid-ignore-pattern").into_owned()));
		}
		cleaned.push(trimmed);
	}
	if cleaned.is_empty() {
		return Err(GitError::Invalid(tr!("error.empty-ignore-pattern").into_owned()));
	}
	let file = repo.root.join(".gitignore");
	let mut content = match std::fs::read_to_string(&file) {
		Ok(content) => content,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
		Err(error) => return Err(error.into()),
	};
	let mut existing: HashSet<String> = content.lines().map(|line| line.trim().to_owned()).collect();
	let mut added = Vec::new();
	for &pattern in &cleaned {
		if existing.insert(pattern.to_owned()) {
			added.push(pattern);
		}
	}
	if added.is_empty() {
		let message = match cleaned.as_slice() {
			[only] => tr!("outcome.already-ignored", pattern = *only),
			_ => tr!("outcome.already-ignored-many").into_owned(),
		};
		return Ok(toast(message));
	}
	if !content.is_empty() && !content.ends_with('\n') {
		content.push('\n');
	}
	for pattern in &added {
		content.push_str(pattern);
		content.push('\n');
	}
	std::fs::write(&file, content)?;
	let message = match added.as_slice() {
		[only] => tr!("outcome.ignored", pattern = *only),
		all => tr!("outcome.ignored-many", count = all.len()),
	};
	Ok(toast(message))
}

#[cfg(test)]
pub mod tests {
	use std::{
		path::{Path, PathBuf},
		sync::atomic::{AtomicUsize, Ordering},
	};

	use super::*;
	use crate::GitConfig;

	/// Distinguishes temp repositories created by one test process.
	static NEXT: AtomicUsize = AtomicUsize::new(0);

	/// A throwaway repository on `main` under the temp dir, removed on drop.
	pub struct TempRepo {
		/// The directory holding the worktree (and any bare remotes).
		pub dir:  PathBuf,
		/// The worktree.
		pub repo: Repo,
	}

	impl TempRepo {
		/// An empty repository with a test identity and signing off.
		pub fn new() -> Self {
			let dir = std::env::temp_dir().join(format!(
				"git-ops-{}-{}",
				std::process::id(),
				NEXT.fetch_add(1, Ordering::Relaxed)
			));
			let _ = std::fs::remove_dir_all(&dir);
			let work = dir.join("work tree");
			let root = init(&GitConfig::default(), &work, "main").unwrap();
			let repo = Repo { root, config: GitConfig::default() };
			let this = Self { dir, repo };
			configure(&this.repo.root);
			this
		}

		/// A repository with one commit of `a.txt`.
		pub fn with_commit() -> Self {
			let this = Self::new();
			this.write("a.txt", "one\n");
			this.commit("first");
			this
		}

		/// Runs git in the worktree, panicking on failure.
		pub fn git(&self, args: &[&str]) -> String {
			self
				.repo
				.git(args)
				.unwrap_or_else(|e| panic!("git {args:?}: {e}"))
		}

		/// Writes a worktree file (creating directories).
		pub fn write(&self, path: &str, content: &str) {
			let file = self.repo.root.join(path);
			std::fs::create_dir_all(file.parent().unwrap()).unwrap();
			std::fs::write(file, content).unwrap();
		}

		/// Reads a worktree file.
		pub fn read(&self, path: &str) -> Option<String> {
			std::fs::read_to_string(self.repo.root.join(path)).ok()
		}

		/// Stages everything and commits; returns the new id.
		pub fn commit(&self, message: &str) -> Oid {
			self.git(&["add", "-A"]);
			self.git(&["commit", "-q", "-m", message]);
			self.head()
		}

		/// The commit `spec` resolves to.
		pub fn rev(&self, spec: &str) -> Oid {
			self.git(&["rev-parse", spec]).trim().to_owned()
		}

		/// `HEAD`'s commit.
		pub fn head(&self) -> Oid {
			self.rev("HEAD")
		}

		/// The checked-out branch (`None` when detached).
		pub fn branch(&self) -> Option<String> {
			current_branch(&self.repo).unwrap()
		}

		/// What a conflict resolver opened now on `path` would send along.
		fn stamp(&self, path: &str) -> ConflictStamp {
			crate::merge::conflict_stamp(&self.repo, path).unwrap()
		}

		/// Two branches that changed `a.txt` differently, on `main`; `side`
		/// conflicts with it.
		fn conflicting() -> Self {
			let this = Self::with_commit();
			this.write("other.txt", "base other\n");
			this.commit("add other");
			this.git(&["switch", "-q", "-c", "side"]);
			this.write("a.txt", "theirs\n");
			this.commit("theirs");
			this.git(&["switch", "-q", "main"]);
			this.write("a.txt", "ours\n");
			this.commit("ours");
			this
		}

		/// Paths in `git diff --cached`.
		pub fn staged(&self) -> Vec<String> {
			self
				.git(&["diff", "--cached", "--name-only"])
				.lines()
				.map(str::to_owned)
				.collect()
		}

		/// Runs `op`, panicking on failure.
		pub fn exec(&self, op: Op) -> Outcome {
			execute(&self.repo, &op).unwrap_or_else(|e| panic!("{op:?}: {e}"))
		}

		/// A bare repository added as `origin`, with `main` pushed and
		/// tracked.
		pub fn with_origin(&self) -> PathBuf {
			let bare = self.dir.join("origin.git");
			let bare_arg = bare.to_string_lossy().into_owned();
			let mut command = base_command(&self.repo.config).unwrap();
			command.args(["init", "-q", "--bare", "-b", "main", &bare_arg]);
			run(command, "git", &[], None).unwrap();
			self.git(&["remote", "add", "origin", &bare_arg]);
			self.git(&["push", "-q", "-u", "origin", "main"]);
			bare
		}

		/// A second clone of `origin` (another developer).
		pub fn other_clone(&self, origin: &Path) -> Self {
			let dir = self
				.dir
				.join(format!("other-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
			let root = clone(&GitConfig::default(), &origin.to_string_lossy(), &dir).unwrap();
			configure(&root);
			// The clone lives inside `self.dir`; an empty `dir` keeps drop from
			// removing anything twice.
			Self { dir: PathBuf::new(), repo: Repo { root, config: GitConfig::default() } }
		}
	}

	impl Drop for TempRepo {
		fn drop(&mut self) {
			if !self.dir.is_empty() {
				let _ = std::fs::remove_dir_all(&self.dir);
			}
		}
	}

	/// Test identity, no signing, hooks or line ending conversion, whatever the
	/// user's global config says.
	fn configure(root: &Path) {
		let repo = Repo { root: root.to_path_buf(), config: GitConfig::default() };
		for (key, value) in [
			("user.name", "Test"),
			("user.email", "test@example.com"),
			("commit.gpgsign", "false"),
			("tag.gpgsign", "false"),
			("core.hooksPath", "/dev/null"),
			("pull.rebase", "false"),
			("fetch.prune", "false"),
			("core.autocrlf", "false"),
		] {
			repo.git(&["config", key, value]).unwrap();
		}
	}

	#[test]
	fn commit_amend_and_reword() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("b.txt", "b\n");
		t.exec(Op::Stage(vec![String::from("b.txt")]));
		let op = Op::Commit {
			summary:   String::from("add b"),
			body:      String::from("why\n"),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		let outcome = t.exec(op);
		let second = t.head();
		assert_eq!(t.git(&["log", "-1", "--format=%B"]).trim_end(), "add b\n\nwhy");
		assert_eq!(
			outcome.record,
			Some(Record::Head {
				before: first.clone(),
				after:  second,
				mode:   ResetMode::Soft,
				label:  String::from("commit"),
			})
		);

		t.write("c.txt", "c\n");
		t.exec(Op::Stage(vec![String::from("c.txt")]));
		let op = Op::Commit {
			summary:   String::from("add b and c"),
			body:      String::new(),
			amend:     true,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		let amended = t.exec(op);
		assert_eq!(t.rev("HEAD^"), first);
		assert!(t.git(&["ls-tree", "--name-only", "HEAD"]).contains("c.txt"));
		assert!(matches!(amended.record, Some(Record::Head { ref label, .. }) if label == "amend"));

		// Staged changes stay staged and out of the reworded commit.
		t.write("a.txt", "changed\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		let tree = t.rev(concat!("HEAD^", "{tree}"));
		t.exec(Op::Reword { summary: String::from("reworded"), body: String::from("body") });
		assert_eq!(t.git(&["log", "-1", "--format=%B"]).trim_end(), "reworded\n\nbody");
		assert_eq!(t.rev(concat!("HEAD^", "{tree}")), tree);
		assert_eq!(t.staged(), ["a.txt"]);
	}

	#[test]
	fn empty_summary_is_rejected() {
		let t = TempRepo::with_commit();
		let op = Op::Commit {
			summary:   String::from("  "),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		assert!(matches!(execute(&t.repo, &op), Err(GitError::Invalid(_))));
	}

	#[test]
	fn untrack_removes_from_the_index_only() {
		let paths = [String::from("a.txt"), String::from("-dir/x*")];
		assert_eq!(untrack_args(&paths), [
			"--literal-pathspecs",
			"rm",
			"--cached",
			"-r",
			"-q",
			"--",
			"a.txt",
			"-dir/x*"
		]);

		let t = TempRepo::with_commit();
		t.write("dir/b.txt", "b\n");
		t.exec(Op::StageAll);
		t.commit("b");
		t.exec(Op::Untrack(vec![String::from("a.txt"), String::from("dir")]));
		assert_eq!(t.git(&["ls-files"]).trim(), "");
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("dir/b.txt").as_deref(), Some("b\n"));
		assert!(matches!(
			execute(&t.repo, &Op::Untrack(vec![String::from(" ")])),
			Err(GitError::Invalid(_))
		));
	}

	#[test]
	fn first_commit_has_no_record() {
		let t = TempRepo::new();
		t.write("a.txt", "a\n");
		t.exec(Op::StageAll);
		let op = Op::Commit {
			summary:   String::from("root"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		assert_eq!(t.exec(op).record, None);
		assert_eq!(t.git(&["log", "--format=%s"]).trim(), "root");
	}

	#[test]
	fn commit_and_push() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		t.write("b.txt", "b\n");
		t.exec(Op::StageAll);
		let op = Op::Commit {
			summary:   String::from("b"),
			body:      String::new(),
			amend:     false,
			push:      true,
			no_verify: false,
			gpg_sign:  None,
		};
		let outcome = t.exec(op);
		assert!(outcome.message.ends_with("and pushed"), "{}", outcome.message);
		assert_eq!(
			outcome.commit,
			Some(crate::ops::CommitOutcome { id: t.head(), amend: false, push: Some(true) })
		);
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert_eq!(bare.git(&["rev-parse", "main"]).unwrap().trim(), t.head());
	}

	#[test]
	fn stage_unstage_on_unborn_and_born_head() {
		let t = TempRepo::new();
		t.write("new file.txt", "x\n");
		t.exec(Op::Stage(vec![String::from("new file.txt")]));
		assert_eq!(t.staged(), ["new file.txt"]);
		t.exec(Op::Unstage(vec![String::from("new file.txt")]));
		assert!(t.staged().is_empty());
		t.exec(Op::StageAll);
		t.exec(Op::UnstageAll);
		assert!(t.staged().is_empty());

		let t = TempRepo::with_commit();
		std::fs::remove_file(t.repo.root.join("a.txt")).unwrap();
		t.write("b*.txt", "literal\n");
		t.write("bb.txt", "other\n");
		t.exec(Op::Stage(vec![String::from("a.txt"), String::from("b*.txt")]));
		assert_eq!(t.staged(), ["a.txt", "b*.txt"]);
		t.exec(Op::Unstage(vec![String::from("a.txt")]));
		assert_eq!(t.staged(), ["b*.txt"]);
	}

	#[test]
	fn checkout_local_remote_and_detached() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.git(&["branch", "feature"]);
		let outcome = t.exec(Op::Checkout(String::from("feature")));
		assert_eq!(t.branch().as_deref(), Some("feature"));
		assert_eq!(
			outcome.record,
			Some(Record::Checkout {
				previous: String::from("main"),
				target:   String::from("feature"),
			})
		);

		t.with_origin();
		t.git(&["push", "-q", "origin", "feature:topic"]);
		t.git(&["fetch", "-q", "origin"]);
		t.exec(Op::Checkout(String::from("origin/topic")));
		assert_eq!(t.branch().as_deref(), Some("topic"));
		assert_eq!(t.git(&["rev-parse", "--abbrev-ref", "topic@{u}"]).trim(), "origin/topic");
		// Again: the existing local branch is reused.
		t.exec(Op::Checkout(String::from("main")));
		t.exec(Op::Checkout(String::from("origin/topic")));
		assert_eq!(t.branch().as_deref(), Some("topic"));

		t.write("a.txt", "two\n");
		t.commit("second");
		let outcome = t.exec(Op::CheckoutDetached(first.clone()));
		assert_eq!(t.branch(), None);
		assert_eq!(t.head(), first);
		assert_eq!(
			outcome.record,
			Some(Record::Checkout { previous: String::from("topic"), target: first })
		);

		let missing = execute(&t.repo, &Op::Checkout(String::from("nope")));
		assert!(matches!(missing, Err(GitError::Invalid(_))));
	}

	#[test]
	fn option_shaped_operands_are_rejected_without_changing_the_repository() {
		let t = TempRepo::with_commit();
		let head = t.head();
		let origin = t.with_origin();
		t.git(&["branch", "feature"]);
		t.git(&["tag", "v1"]);
		let flag = || String::from("--quiet");
		let ops = [
			Op::RebaseOnto { source: "feature".into(), target: flag() },
			Op::RebaseOnto { source: flag(), target: "main".into() },
			Op::Rebase(flag()),
			Op::FastForward(flag()),
			Op::FastForwardTo { source: flag(), target: "feature".into() },
			Op::Merge(flag()),
			Op::CherryPick("--continue".into()),
			Op::Revert("--abort".into()),
			Op::Reset { to: "--hard".into(), mode: ResetMode::Soft },
			Op::CheckoutDetached(" --quiet".into()),
			Op::CreateBranch { name: "new".into(), at: Some(flag()) },
			Op::RenameBranch { from: "-f".into(), to: "new".into() },
			Op::CreateTag { name: "new".into(), at: flag(), message: None },
			Op::DeleteTag(flag()),
			Op::DeleteRemoteBranch { remote: flag(), name: "main".into() },
			Op::DeleteRemoteBranch { remote: "origin".into(), name: flag() },
			Op::PushTag { remote: flag(), name: "v1".into() },
			Op::AddRemote {
				name:     flag(),
				url:      origin.to_string_lossy().into(),
				push_url: None,
			},
			Op::SavePatch { id: flag(), dest: t.dir.join("out.patch") },
		];
		t.write("a.txt", "keep this edit\n");
		for op in ops {
			let result = execute(&t.repo, &op);
			assert!(matches!(result, Err(GitError::Invalid(_))), "{op:?}: {result:?}");
		}
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert_eq!(t.head(), head);
		assert_eq!(t.read("a.txt").as_deref(), Some("keep this edit\n"));
		assert_eq!(
			t.git(&["for-each-ref", "--format=%(refname)", "refs/heads", "refs/tags"]),
			"refs/heads/feature\nrefs/heads/main\nrefs/tags/v1\n"
		);
		assert!(!t.dir.join("out.patch").exists());
	}

	#[test]
	fn create_rename_delete_branch() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		t.commit("second");
		let outcome = t.exec(Op::CreateBranch { name: String::from("x"), at: Some(first.clone()) });
		assert_eq!(t.branch().as_deref(), Some("x"));
		assert_eq!(t.head(), first);
		assert_eq!(
			outcome.record,
			Some(Record::BranchCreate {
				branch:   String::from("x"),
				target:   first.clone(),
				previous: String::from("main"),
			})
		);
		let bad = execute(&t.repo, &Op::CreateBranch { name: String::from("a..b"), at: None });
		assert!(matches!(bad, Err(GitError::Invalid(_))));

		t.exec(Op::RenameBranch { from: String::from("x"), to: String::from("y") });
		assert_eq!(t.branch().as_deref(), Some("y"));
		let current = execute(&t.repo, &Op::DeleteBranches(vec![String::from("y")]));
		assert!(matches!(current, Err(GitError::Invalid(_))));
		t.exec(Op::Checkout(String::from("main")));
		let outcome = t.exec(Op::DeleteBranches(vec![String::from("y")]));
		assert!(!local_exists(&t.repo, "y").unwrap());
		assert_eq!(outcome.message, "Deleted y");
		assert_eq!(
			outcome.record,
			Some(Record::BranchDelete {
				branches:  vec![(String::from("y"), first)],
				upstreams: Vec::new(),
			})
		);
	}

	#[test]
	fn delete_branches_all_or_none() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		let second = t.commit("second");
		t.git(&["branch", "feature/a", &first]);
		t.git(&["branch", "feature/ab"]);
		let wt = t.dir.join("linked");
		t.git(&["worktree", "add", "-q", "-b", "feature/wt", &wt.to_string_lossy()]);

		// A branch checked out in a linked worktree, or a missing one, refuses
		// the whole batch before git deletes the rest. `feature` is only a
		// folder: its `for-each-ref` pattern matches the branches under it.
		for refused in ["feature/wt", "feature"] {
			let names = vec![String::from("feature/ab"), String::from(refused)];
			let result = execute(&t.repo, &Op::DeleteBranches(names));
			assert!(matches!(result, Err(GitError::Invalid(_))), "{refused}: {result:?}");
			assert!(local_exists(&t.repo, "feature/ab").unwrap(), "{refused}");
		}

		let names = vec![String::from("feature/a"), String::from("feature/ab")];
		let outcome = t.exec(Op::DeleteBranches(names));
		assert_eq!(outcome.message, "Deleted 2 branches");
		assert_eq!(
			outcome.record,
			Some(Record::BranchDelete {
				branches:  vec![
					(String::from("feature/a"), first),
					(String::from("feature/ab"), second),
				],
				upstreams: Vec::new(),
			})
		);
		assert!(!local_exists(&t.repo, "feature/a").unwrap());
		assert!(!local_exists(&t.repo, "feature/ab").unwrap());
	}

	#[test]
	fn fast_forward_merge_and_rebase() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.git(&["switch", "-q", "-c", "f"]);
		t.write("f.txt", "f\n");
		let f = t.commit("f");
		t.git(&["switch", "-q", "main"]);
		let outcome = t.exec(Op::FastForward(String::from("f")));
		assert_eq!(t.head(), f);
		assert!(matches!(outcome.record, Some(Record::Head { ref before, .. }) if *before == base));

		// In place: `g` is not checked out.
		t.git(&["branch", "g", &base]);
		assert_eq!(
			t.exec(Op::FastForwardTo { source: String::from("main"), target: String::from("g") })
				.record,
			None
		);
		assert_eq!(t.rev("g"), f);
		assert_eq!(t.branch().as_deref(), Some("main"));

		// A real merge of diverged branches.
		t.git(&["switch", "-q", "-c", "m"]);
		t.write("m.txt", "m\n");
		t.commit("m");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "main\n");
		let main = t.commit("main");
		let merged = t.exec(Op::Merge(String::from("m")));
		assert_eq!(t.rev("HEAD^1"), main);
		assert_eq!(t.rev("HEAD^2"), t.rev("m"));
		assert!(matches!(merged.record, Some(Record::Head { mode: ResetMode::Hard, .. })));

		// Rebase the current branch.
		t.git(&["switch", "-q", "-c", "r", &base]);
		t.write("r.txt", "r\n");
		t.commit("r");
		t.exec(Op::Rebase(String::from("main")));
		assert_eq!(t.rev("HEAD^"), t.rev("main"));

		// Rebase another branch onto main: leaves it checked out.
		t.git(&["switch", "-q", "-c", "s", &base]);
		t.write("s.txt", "s\n");
		t.commit("s");
		t.git(&["switch", "-q", "main"]);
		t.exec(Op::RebaseOnto { source: String::from("s"), target: String::from("main") });
		assert_eq!(t.branch().as_deref(), Some("s"));
		assert_eq!(t.rev("s^"), t.rev("main"));
	}

	#[test]
	fn cherry_pick_and_revert() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "other"]);
		t.write("pick.txt", "pick\n");
		let pick = t.commit("pick");
		t.git(&["switch", "-q", "main"]);
		let outcome = t.exec(Op::CherryPick(pick));
		assert_eq!(t.read("pick.txt").as_deref(), Some("pick\n"));
		assert!(
			matches!(outcome.record, Some(Record::Head { ref label, .. }) if label == "cherry-pick")
		);

		t.write("a.txt", "changed\n");
		let change = t.commit("change");
		t.exec(Op::Revert(change));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert!(t.git(&["log", "-1", "--format=%s"]).starts_with("Revert"));
	}

	#[test]
	fn reset_modes() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		let second = t.commit("second");

		let soft = t.exec(Op::Reset { to: first.clone(), mode: ResetMode::Soft });
		assert_eq!(t.head(), first);
		assert_eq!(t.staged(), ["a.txt"]);
		assert!(
			matches!(soft.record, Some(Record::Head { mode: ResetMode::Soft, ref after, .. }) if *after == first)
		);

		t.git(&["reset", "-q", "--hard", &second]);
		t.exec(Op::Reset { to: first.clone(), mode: ResetMode::Mixed });
		assert!(t.staged().is_empty());
		assert_eq!(t.read("a.txt").as_deref(), Some("two\n"));

		t.git(&["reset", "-q", "--hard", &second]);
		t.exec(Op::Reset { to: first, mode: ResetMode::Hard });
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert!(t.git(&["status", "--porcelain"]).is_empty());
	}

	#[test]
	fn tags_create_delete_push() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let head = t.head();
		t.exec(Op::CreateTag {
			name:    String::from("light"),
			at:      head.clone(),
			message: None,
		});
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/light"]).trim(), "commit");
		let op = Op::CreateTag {
			name:    String::from("v1"),
			at:      head,
			message: Some(String::from("Release 1")),
		};
		t.exec(op);
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/v1"]).trim(), "tag");
		assert_eq!(
			t.git(&["tag", "-l", "--format=%(contents:subject)", "v1"])
				.trim(),
			"Release 1"
		);

		t.exec(Op::PushTag { remote: String::from("origin"), name: String::from("v1") });
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert!(bare.git(&["tag", "-l"]).unwrap().contains("v1"));

		t.exec(Op::DeleteTag(String::from("light")));
		assert!(!t.git(&["tag", "-l"]).contains("light"));
	}

	#[test]
	fn stash_apply_pop_drop_and_file() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "dirty\n");
		t.write("new.txt", "untracked\n");
		t.exec(Op::Stash(Some(String::from("wip"))));
		assert!(t.git(&["status", "--porcelain"]).is_empty());
		assert!(t.git(&["stash", "list"]).contains("wip"));

		t.exec(Op::StashApply(0));
		assert_eq!(t.read("new.txt").as_deref(), Some("untracked\n"));
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);
		t.git(&["reset", "-q", "--hard"]);
		t.git(&["clean", "-qfd"]);

		t.exec(Op::StashPop(0));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty\n"));
		assert!(t.git(&["stash", "list"]).is_empty());

		t.exec(Op::Stash(None));
		t.exec(Op::StashDrop(0));
		assert!(t.git(&["stash", "list"]).is_empty());
		assert_eq!(t.exec(Op::Stash(None)).message, tr!("outcome.nothing-to-stash"));

		t.write("u1.txt", "1\n");
		t.write("u2.txt", "2\n");
		t.exec(Op::StashFile(String::from("u1.txt")));
		assert_eq!(t.read("u1.txt"), None);
		assert_eq!(t.read("u2.txt").as_deref(), Some("2\n"));
	}

	#[test]
	fn fetch_prunes_deleted_remote_branches() {
		let t = TempRepo::with_commit();
		t.with_origin();
		t.git(&["push", "-q", "origin", "main:gone"]);
		t.git(&["fetch", "-q", "origin"]);
		assert!(exists(&t.repo, "refs/remotes/origin/gone").unwrap());
		t.exec(Op::DeleteRemoteBranch {
			remote: String::from("origin"),
			name:   String::from("gone"),
		});
		t.git(&["update-ref", "refs/remotes/origin/gone", "HEAD"]);
		t.exec(Op::Fetch { prune: false });
		assert!(exists(&t.repo, "refs/remotes/origin/gone").unwrap());
		t.exec(Op::Fetch { prune: true });
		assert!(!exists(&t.repo, "refs/remotes/origin/gone").unwrap());
	}

	#[test]
	fn pull_fast_forward_only_and_rebase() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let other = t.other_clone(&origin);
		other.write("remote.txt", "r\n");
		let remote = other.commit("remote");
		other.git(&["push", "-q", "origin", "main"]);

		let before = t.head();
		let outcome = t.exec(Op::Pull(PullMode::FastForwardOnly));
		assert_eq!(t.head(), remote);
		assert_eq!(
			outcome.record,
			Some(Record::Head {
				before,
				after: remote,
				mode: ResetMode::Hard,
				label: String::from("pull")
			})
		);

		other.write("remote2.txt", "r\n");
		let remote2 = other.commit("remote 2");
		other.git(&["push", "-q", "origin", "main"]);
		t.write("local.txt", "l\n");
		t.commit("local");
		assert!(execute(&t.repo, &Op::Pull(PullMode::FastForwardOnly)).is_err());
		t.exec(Op::Pull(PullMode::Rebase));
		assert_eq!(t.rev("HEAD^"), remote2);
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "local");
	}

	#[test]
	fn push_sets_upstream_then_uses_it() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		t.git(&["switch", "-q", "-c", "feat"]);
		t.write("f.txt", "f\n");
		t.commit("f");
		t.exec(Op::Push { force: false });
		assert_eq!(t.git(&["rev-parse", "--abbrev-ref", "feat@{u}"]).trim(), "origin/feat");
		let bare = Repo { root: origin, config: GitConfig::default() };
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());

		t.write("f.txt", "g\n");
		t.commit("g");
		t.exec(Op::Push { force: false });
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());

		t.git(&["reset", "-q", "--hard", "HEAD^"]);
		t.write("f.txt", "h\n");
		t.commit("h");
		assert!(execute(&t.repo, &Op::Push { force: false }).is_err());
		t.git(&["fetch", "-q", "origin"]);
		t.exec(Op::Push { force: true });
		assert_eq!(bare.git(&["rev-parse", "feat"]).unwrap().trim(), t.head());
	}

	#[test]
	fn add_and_remove_remote() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let op = Op::AddRemote {
			name:     String::from("up"),
			url:      origin.to_string_lossy().into_owned(),
			push_url: Some(String::from("/elsewhere.git")),
		};
		t.exec(op);
		assert_eq!(t.git(&["remote", "get-url", "--push", "up"]).trim(), "/elsewhere.git");
		assert!(exists(&t.repo, "refs/remotes/up/main").unwrap());
		t.exec(Op::RemoveRemote(String::from("up")));
		assert!(!t.git(&["remote"]).contains("up"));
	}

	#[test]
	fn save_patch_writes_mailbox() {
		let t = TempRepo::with_commit();
		let dest = t.dir.join("out.patch");
		t.exec(Op::SavePatch { id: t.head(), dest: dest.clone() });
		let patch = std::fs::read_to_string(dest).unwrap();
		assert!(patch.starts_with("From "));
		assert!(patch.contains("Subject: [PATCH] first"));
	}

	#[test]
	fn save_changes_writes_the_folder_with_its_untracked_files() {
		let t = TempRepo::new();
		t.write("dir/kept.txt", "one\n");
		t.write("other/b.txt", "one\n");
		t.commit("first");
		t.write("dir/kept.txt", "two\n");
		t.write("dir/sub/new.txt", "new\n");
		t.write("other/b.txt", "two\n");
		t.write("other/new.txt", "new\n");
		let dest = t.dir.join("dir.patch");
		let save = |scope: Scope| {
			t.exec(Op::SaveChanges { scope, path: String::from("dir"), dest: dest.clone() });
			std::fs::read_to_string(&dest).unwrap()
		};

		let unstaged = save(Scope::Unstaged);
		assert!(unstaged.contains("+++ b/dir/kept.txt"));
		assert!(unstaged.contains("+++ b/dir/sub/new.txt"));
		assert!(!unstaged.contains("other/"));
		// The patch recreates the changes on a clean tree.
		t.git(&["stash", "push", "-q", "--include-untracked"]);
		t.git(&["apply", &dest.to_string_lossy()]);
		assert_eq!(t.read("dir/kept.txt").as_deref(), Some("two\n"));
		assert_eq!(t.read("dir/sub/new.txt").as_deref(), Some("new\n"));
		assert_eq!(t.read("other/b.txt").as_deref(), Some("one\n"));

		t.git(&["add", "dir/kept.txt"]);
		let staged = save(Scope::Staged);
		assert!(staged.contains("+++ b/dir/kept.txt"));
		assert!(!staged.contains("new.txt"));

		let id = t.commit("second");
		let committed = save(Scope::Commit(id));
		assert!(committed.contains("+++ b/dir/kept.txt"));
		assert!(committed.contains("+++ b/dir/sub/new.txt"));
		assert!(!committed.contains("other/"));
	}

	#[test]
	fn ignore_appends_once() {
		let t = TempRepo::with_commit();
		t.write(".gitignore", "target");
		t.exec(Op::Ignore(String::from("*.log")));
		t.exec(Op::Ignore(String::from(" *.log ")));
		assert_eq!(t.read(".gitignore").as_deref(), Some("target\n*.log\n"));

		let fresh = TempRepo::with_commit();
		fresh.exec(Op::Ignore(String::from("build/")));
		assert_eq!(fresh.read(".gitignore").as_deref(), Some("build/\n"));
	}

	#[test]
	fn discard_tracked_and_untracked() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "changed\n");
		t.write("dir/new.txt", "new\n");
		t.write("keep.txt", "keep\n");
		t.exec(Op::Discard(vec![String::from("a.txt"), String::from("dir/new.txt")]));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("dir/new.txt"), None);
		assert_eq!(t.read("keep.txt").as_deref(), Some("keep\n"));

		t.exec(Op::DeleteFile(String::from("keep.txt")));
		assert_eq!(t.read("keep.txt"), None);
	}

	#[test]
	fn deleting_and_discarding_refuse_paths_outside_the_worktree() {
		let t = TempRepo::with_commit();
		let outside = t.dir.join("outside.txt");
		std::fs::write(&outside, "outside\n").unwrap();
		for path in ["../outside.txt", "sub/../../outside.txt", outside.to_str().unwrap(), "."] {
			for op in [Op::DeleteFile(path.to_owned()), Op::Discard(vec![path.to_owned()])] {
				assert!(execute(&t.repo, &op).is_err(), "{op:?}");
				assert!(outside.exists(), "{op:?}");
				assert_eq!(t.read("a.txt").as_deref(), Some("one\n"), "{op:?}");
			}
		}
	}

	#[cfg(unix)]
	#[test]
	fn deleting_a_file_of_a_folder_replaced_by_a_symlink_keeps_the_targets_file() {
		let t = TempRepo::new();
		t.write("dir/a.txt", "one\n");
		t.commit("first");
		let target = t.dir.join("target");
		std::fs::rename(t.repo.root.join("dir"), &target).unwrap();
		std::os::unix::fs::symlink(&target, t.repo.root.join("dir")).unwrap();
		// What the Changes list offers Delete and Discard on.
		assert!(t.git(&["status", "--porcelain"]).contains(" D dir/a.txt"));

		assert!(execute(&t.repo, &Op::DeleteFile(String::from("dir/a.txt"))).is_err());
		assert!(target.join("a.txt").exists());
	}

	#[cfg(unix)]
	#[test]
	fn discarding_never_follows_a_symlink() {
		let t = TempRepo::with_commit();
		let target = t.dir.join("target");
		let victim = target.join("victim");
		std::fs::create_dir_all(&victim).unwrap();
		let link = t.repo.root.join("link");
		std::os::unix::fs::symlink(&target, &link).unwrap();
		t.write("a.txt", "changed\n");

		let paths = vec![String::from("a.txt"), String::from("link/victim")];
		assert!(execute(&t.repo, &Op::Discard(paths)).is_err());
		assert!(victim.exists());
		assert_eq!(
			t.read("a.txt").as_deref(),
			Some("changed\n"),
			"a refused discard changes nothing"
		);

		// The link itself goes, also when named like a folder.
		t.exec(Op::Discard(vec![String::from("link/")]));
		assert!(link.symlink_metadata().is_err());
		assert!(victim.exists());
	}

	#[cfg(unix)]
	#[test]
	fn discarding_restores_a_symlink_a_folder_replaced_and_keeps_its_target() {
		let t = TempRepo::with_commit();
		let target = t.dir.join("target");
		std::fs::create_dir_all(&target).unwrap();
		let kept = target.join("notes.txt");
		std::fs::write(&kept, "outside\n").unwrap();
		let link = t.repo.root.join("link");
		std::os::unix::fs::symlink(&target, &link).unwrap();
		t.commit("link");
		std::fs::remove_file(&link).unwrap();
		std::fs::create_dir(&link).unwrap();
		std::fs::write(link.join("notes.txt"), "inside\n").unwrap();

		t.exec(Op::Discard(vec![String::from("link"), String::from("link/notes.txt")]));
		assert!(link.symlink_metadata().unwrap().is_symlink());
		assert_eq!(std::fs::read_to_string(&kept).unwrap(), "outside\n");
	}

	#[test]
	fn a_path_with_a_dot_part_deletes_nothing() {
		let t = TempRepo::with_commit();
		for path in ["a.txt/.", "./a.txt"] {
			let deleted = execute(&t.repo, &Op::DeleteFile(path.to_owned()));
			assert!(deleted.is_err(), "{path}");
		}
		assert!(t.read("a.txt").is_some());
	}

	#[test]
	fn abort_and_continue_conflicted_merge() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "other"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		let ours = t.commit("ours");

		assert!(matches!(execute(&t.repo, &Op::Abort), Err(GitError::Invalid(_))));
		assert!(execute(&t.repo, &Op::Merge(String::from("other"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.head(), ours);
		assert!(t.git(&["status", "--porcelain"]).is_empty());

		assert!(execute(&t.repo, &Op::Merge(String::from("other"))).is_err());
		t.write("a.txt", "both\n");
		t.exec(Op::StageAll);
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.rev("HEAD^1"), ours);
		assert_eq!(t.rev("HEAD^2"), t.rev("other"));
	}

	#[test]
	fn sparse_set_and_disable() {
		let t = TempRepo::new();
		t.write("keep/a.txt", "a\n");
		t.write("drop/b.txt", "b\n");
		t.write("--stdin/c.txt", "c\n");
		t.commit("tree");
		t.exec(Op::SparseSet(String::from("keep\n--stdin")));
		assert_eq!(t.read("keep/a.txt").as_deref(), Some("a\n"));
		assert_eq!(t.read("--stdin/c.txt").as_deref(), Some("c\n"));
		assert_eq!(t.read("drop/b.txt"), None);
		t.exec(Op::SparseSet(String::from(" \n")));
		assert_eq!(t.read("drop/b.txt").as_deref(), Some("b\n"));
	}

	#[test]
	fn squash_combines_linear_range_checks_ancestry_and_rolls_back_on_commit_error() {
		let t = TempRepo::with_commit();
		let base = t.head();

		// Create an unrelated commit on another branch to test ancestry
		// rejection.
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("side.txt", "side\n");
		let side = t.commit("side");
		t.git(&["switch", "-q", "main"]);

		t.write("b.txt", "b\n");
		let second = t.commit("second");
		t.write("c.txt", "c\n");
		let third = t.commit("third");

		// Non-ancestor `oldest` is rejected without moving HEAD.
		assert!(matches!(
			execute(&t.repo, &Op::Squash {
				oldest:  side,
				newest:  third.clone(),
				summary: String::from("bad"),
				body:    String::new(),
			}),
			Err(GitError::Invalid(_))
		));
		assert_eq!(t.head(), third);

		// Commit failure after soft reset rolls HEAD back to `before`.
		let signing_repo = Repo {
			root:   t.repo.root.clone(),
			config: GitConfig {
				sign_commits: true,
				gpg_program: String::from("/nonexistent-gpg-for-squash-test"),
				..GitConfig::default()
			},
		};
		assert!(
			execute(&signing_repo, &Op::Squash {
				oldest:  second.clone(),
				newest:  third.clone(),
				summary: String::from("will fail"),
				body:    String::new(),
			})
			.is_err()
		);
		assert_eq!(t.head(), third);
		assert!(t.git(&["status", "--porcelain"]).is_empty());

		// Valid squash combines second..=third onto base.
		let outcome = t.exec(Op::Squash {
			oldest:  second,
			newest:  third.clone(),
			summary: String::from("squashed summary"),
			body:    String::from("squashed body"),
		});
		let squashed = t.head();
		assert_ne!(squashed, third);
		assert_eq!(t.rev("HEAD^"), base);
		assert_eq!(
			t.git(&["log", "-1", "--format=%B"]).trim_end(),
			"squashed summary\n\nsquashed body"
		);
		assert_eq!(t.read("b.txt").as_deref(), Some("b\n"));
		assert_eq!(t.read("c.txt").as_deref(), Some("c\n"));
		assert_eq!(
			outcome.record,
			Some(Record::Head {
				before: third,
				after:  squashed,
				mode:   ResetMode::Soft,
				label:  String::from("squash"),
			})
		);
	}

	#[test]
	fn init_and_clone() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let root = init(&GitConfig::default(), &t.dir.join("fresh"), "trunk").unwrap();
		let fresh = Repo { root, config: GitConfig::default() };
		assert_eq!(current_branch(&fresh).unwrap().as_deref(), Some("trunk"));

		let root =
			clone(&GitConfig::default(), &origin.to_string_lossy(), &t.dir.join("copy")).unwrap();
		let copy = Repo { root, config: GitConfig::default() };
		assert_eq!(rev(&copy, "HEAD").unwrap(), Some(t.head()));
		assert!(clone(&GitConfig::default(), " ", &t.dir.join("x")).is_err());
	}

	#[test]
	fn commit_args_handles_amend_no_verify_and_gpg_sign() {
		assert_eq!(commit_args(false, false, None, false), ["commit", "-F", "-"]);
		assert_eq!(commit_args(true, false, None, false), ["commit", "-F", "-", "--amend"]);
		assert_eq!(commit_args(false, true, None, false), ["commit", "-F", "-", "--no-verify"]);
		assert_eq!(commit_args(false, false, Some(true), false), ["commit", "-F", "-", "-S"]);
		assert_eq!(commit_args(false, false, Some(false), true), [
			"commit",
			"-F",
			"-",
			"--no-gpg-sign"
		]);
		assert_eq!(commit_args(false, false, None, true), ["commit", "-F", "-", "-S"]);
		assert_eq!(commit_args(true, true, Some(true), false), [
			"commit",
			"-F",
			"-",
			"--amend",
			"--no-verify",
			"-S"
		]);
	}

	#[test]
	fn auth_stderr_classification_covers_credentials_ssh_and_gpg() {
		use super::super::classify_auth_error;

		assert_eq!(
			classify_auth_error(
				"remote: Invalid username or password.\nfatal: Authentication failed for \
				 'https://github.com/org/repo.git/'\n"
			),
			Some(AuthPromptKind::Credentials {
				host:          Some(String::from("https://github.com/org/repo.git/")),
				password_only: false,
			})
		);
		assert_eq!(
			classify_auth_error(
				"fatal: could not read Username for 'https://github.com': terminal prompts disabled\n"
			),
			Some(AuthPromptKind::Credentials {
				host:          Some(String::from("https://github.com")),
				password_only: false,
			})
		);
		assert_eq!(
			classify_auth_error(
				"fatal: could not read Password for 'https://alice:secret@github.com': terminal \
				 prompts disabled\n"
			),
			Some(AuthPromptKind::Credentials {
				host:          Some(String::from("https://github.com")),
				password_only: true,
			})
		);
		assert_eq!(
			classify_auth_error("Enter passphrase for key '/Users/me/.ssh/id_ed25519':\n"),
			Some(AuthPromptKind::SshPassphrase {
				key: Some(String::from("/Users/me/.ssh/id_ed25519")),
			})
		);
		assert_eq!(
			classify_auth_error("git@github.com: Permission denied (publickey).\n"),
			Some(AuthPromptKind::SshPassphrase { key: None })
		);
		assert_eq!(
			classify_auth_error(
				"error: gpg failed to sign the data\nfatal: failed to write commit object\n"
			),
			Some(AuthPromptKind::GpgPassphrase)
		);
		assert_eq!(
			classify_auth_error("fatal: repository 'https://github.com/org/missing.git' not found"),
			None
		);
		assert_eq!(classify_auth_error("error: failed to push some refs to 'origin'"), None);
	}

	#[test]
	fn auth_input_debug_redacts_secrets_and_scoped_auth_cleans_up_script() {
		let input = AuthInput {
			kind:     AuthPromptKind::Credentials {
				host:          Some(String::from("https://github.com")),
				password_only: false,
			},
			username: String::from("octocat"),
			secret:   String::from("ghp_super_secret_token"),
		};
		let debug = format!("{input:?}");
		assert!(!debug.contains("octocat"), "debug must not leak username: {debug}");
		assert!(!debug.contains("ghp_super_secret_token"), "debug must not leak secret: {debug}");

		let script_path = {
			let credentials = ScopedAuth::install(&input).expect("install scoped auth");
			let config =
				GitConfig { program: String::from("/usr/local/bin/git"), ..GitConfig::default() };
			let cmd = base_command(&config).expect("command");
			let env = |name: &str| {
				cmd.get_envs()
					.find(|(k, _)| *k == name)
					.and_then(|(_, v)| v?.to_str())
			};
			assert_eq!(env("STENCIL_GIT_ASKPASS_SECRET"), Some("ghp_super_secret_token"));
			assert_eq!(env("GIT_TERMINAL_PROMPT"), Some("0"), "git must never wait for a terminal");
			let args: Vec<&str> = cmd.get_args().filter_map(std::ffi::OsStr::to_str).collect();
			assert!(
				args
					.iter()
					.any(|arg| arg.starts_with("credential.https://github.com.helper=")),
				"only the server that asked gets the credentials: {args:?}"
			);
			assert!(
				!args
					.iter()
					.any(|arg| arg.contains("ghp_super_secret_token"))
			);
			assert!(
				args
					.windows(2)
					.any(|pair| pair == ["-c", "credential.helper="]),
				"credentials auth must clear configured credential helpers: {args:?}"
			);
			drop(credentials);
			let ssh = AuthInput {
				kind:     AuthPromptKind::SshPassphrase { key: None },
				username: String::from("octocat"),
				secret:   String::from("ghp_super_secret_token"),
			};
			let _guard = ScopedAuth::install(&ssh).expect("install ssh auth");
			let cmd = base_command(&config).expect("command");
			let script = cmd
				.get_envs()
				.find(|(k, _)| *k == "SSH_ASKPASS")
				.and_then(|(_, v)| v.map(PathBuf::from))
				.expect("SSH_ASKPASS set");
			let on_disk = std::fs::read_to_string(&script).expect("script exists");
			assert!(
				!on_disk.contains("ghp_super_secret_token"),
				"secret must never be written to disk"
			);
			assert!(!on_disk.contains("octocat"), "username must never be written to disk");
			script
		};
		assert!(!script_path.exists(), "ephemeral script deleted on drop");
	}

	#[cfg(unix)]
	#[test]
	fn commit_no_verify_bypasses_failing_pre_commit_hook() {
		use std::os::unix::fs::PermissionsExt as _;

		let t = TempRepo::with_commit();
		t.git(&["config", "--unset", "core.hooksPath"]);
		let hook = t.repo.git_dir().unwrap().join("hooks/pre-commit");
		std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
		std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
		std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

		t.write("b.txt", "b\n");
		t.exec(Op::StageAll);
		let blocked = Op::Commit {
			summary:   String::from("blocked"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		};
		assert!(execute(&t.repo, &blocked).is_err());

		let bypassed = Op::Commit {
			summary:   String::from("blocked"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: true,
			gpg_sign:  Some(false),
		};
		t.exec(bypassed);
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "blocked");
	}

	#[cfg(unix)]
	#[test]
	fn askpass_script_answers_passphrase_prompts_only() {
		let run_askpass = |input: &AuthInput, prompt: &str| -> Option<String> {
			let _guard = ScopedAuth::install(input).expect("install scoped auth");
			let config =
				GitConfig { program: String::from("/usr/local/bin/git"), ..GitConfig::default() };
			let cmd = base_command(&config).expect("command");
			let mut script = None;
			let mut envs = Vec::new();
			for (k, v) in cmd.get_envs() {
				if let Some(val) = v {
					if k == "SSH_ASKPASS" {
						script = Some(PathBuf::from(val));
					}
					envs.push((k.to_os_string(), val.to_os_string()));
				}
			}
			let script = script.expect("SSH_ASKPASS set");
			let mut child = Command::new(&script);
			child.arg(prompt);
			for (k, v) in envs {
				child.env(k, v);
			}
			let out = child.output().expect("run askpass");
			out.status.success().then(|| {
				String::from_utf8_lossy(&out.stdout)
					.trim_end_matches('\n')
					.to_owned()
			})
		};

		let ssh = AuthInput {
			kind:     AuthPromptKind::SshPassphrase {
				key: Some(String::from("/Users/alice/.ssh/id_ed25519")),
			},
			username: String::from("ignored-user"),
			secret:   String::from("ssh-passphrase"),
		};
		assert_eq!(
			run_askpass(&ssh, "Enter passphrase for key '/Users/alice/.ssh/id_ed25519':").as_deref(),
			Some("ssh-passphrase")
		);
		// ssh repeats this question until it gets a yes or no.
		assert_eq!(
			run_askpass(&ssh, "Are you sure you want to continue connecting (yes/no/[fingerprint])?"),
			None
		);
		assert_eq!(run_askpass(&ssh, "alice@example.com's password:"), None);
	}

	#[test]
	fn scoped_auth_rejects_newline_and_nul_injection() {
		for (user, secret) in [
			("alice\npassword=evil", "ok"),
			("alice\rpassword=evil", "ok"),
			("alice\0", "ok"),
			("alice", "pass\nhost=evil.example"),
			("alice", "pass\r\nhost=evil.example"),
			("alice", "pass\0"),
		] {
			let input = AuthInput {
				kind:     AuthPromptKind::Credentials {
					host:          Some(String::from("https://github.com")),
					password_only: false,
				},
				username: String::from(user),
				secret:   String::from(secret),
			};
			assert!(
				matches!(ScopedAuth::install(&input), Err(GitError::Invalid(_))),
				"expected invalid auth input for ({user:?}, {secret:?})"
			);
		}
	}

	#[test]
	fn private_secret_file_is_written_and_wiped_on_cleanup() {
		let path = write_private_secret_file("test-pass", "top-secret-pass").expect("secret file");
		assert_eq!(std::fs::read_to_string(&path).expect("read"), "top-secret-pass");
		wipe_and_remove_file(&path);
		assert!(!path.exists(), "secret file removed");
	}

	#[cfg(unix)]
	#[test]
	fn gpg_wrapper_preserves_stdin_payload_and_passes_passphrase_on_fd_3() {
		use std::io::Write as _;

		let fake_gpg = write_executable_script(
			"fake-gpg",
			"#!/bin/sh\npass=$(cat <&3)\npayload=$(cat)\nprintf 'PASS=%s|PAYLOAD=%s|ARGS=%s\\n' \
			 \"$pass\" \"$payload\" \"$*\"\n",
		)
		.expect("fake gpg");

		let input = AuthInput {
			kind:     AuthPromptKind::GpgPassphrase,
			username: String::new(),
			secret:   String::from("my-gpg-secret"),
		};
		let output = {
			let _guard = ScopedAuth::install(&input).expect("install gpg auth");
			let config = GitConfig {
				program: String::from("/usr/local/bin/git"),
				gpg_program: fake_gpg.to_string_lossy().into_owned(),
				..GitConfig::default()
			};
			let cmd = base_command(&config).expect("command");
			let mut wrapper = None;
			let args: Vec<&str> = cmd.get_args().filter_map(std::ffi::OsStr::to_str).collect();
			for pair in args.windows(2) {
				if pair[0] == "-c"
					&& let Some(path) = pair[1].strip_prefix("gpg.program=")
				{
					wrapper = Some(PathBuf::from(path));
				}
			}
			let wrapper = wrapper.expect("gpg.program wrapper");
			let mut child = Command::new(&wrapper);
			child
				.arg("-bsau")
				.arg("KEYID")
				.stdin(std::process::Stdio::piped())
				.stdout(std::process::Stdio::piped())
				.stderr(std::process::Stdio::piped());
			for (k, v) in cmd.get_envs() {
				if let Some(val) = v {
					child.env(k, val);
				}
			}
			let mut proc = child.spawn().expect("spawn wrapper");
			proc
				.stdin
				.take()
				.expect("stdin")
				.write_all(b"commit-tree-payload")
				.expect("write payload");
			proc.wait_with_output().expect("wait wrapper")
		};
		let _ = std::fs::remove_file(&fake_gpg);
		assert!(
			output.status.success(),
			"wrapper failed: {}",
			String::from_utf8_lossy(&output.stderr)
		);
		let stdout = String::from_utf8_lossy(&output.stdout);
		assert!(stdout.contains("PASS=my-gpg-secret|"), "passphrase missing on fd 3: {stdout}");
		assert!(
			stdout.contains("|PAYLOAD=commit-tree-payload|"),
			"commit payload lost from stdin: {stdout}"
		);
		assert!(stdout.contains("--passphrase-fd 3 -bsau KEYID"), "gpg args: {stdout}");
	}

	#[test]
	fn trust_repository_rejects_wildcards_relative_flags_and_control_chars() {
		let cfg = GitConfig::default();
		for bad in [
			"  ",
			"*",
			"relative/repo",
			"-flag",
			"--unset-all",
			"/tmp/repo\nnewline",
			"/tmp/repo\rcarriage",
			"/tmp/repo\0nul",
		] {
			assert!(
				matches!(trust_repository(&cfg, Path::new(bad)), Err(GitError::Invalid(_))),
				"expected invalid trust path for {bad:?}"
			);
		}
	}

	#[test]
	fn initial_commit_creates_root_commit_on_unborn_repo() {
		let t = TempRepo::new();
		assert_eq!(rev(&t.repo, "HEAD").unwrap(), None);
		let out = t.exec(Op::InitialCommit { summary: String::new() });
		assert!(out.commit.is_some());
		let head = rev(&t.repo, "HEAD")
			.unwrap()
			.expect("HEAD exists after initial commit");
		assert_eq!(t.git(&["log", "-1", "--format=%s", &head]).trim(), "Initial commit");
	}

	#[test]
	fn maintenance_runs_on_temp_repo_and_detects_missing_subcommand() {
		let t = TempRepo::with_commit();
		let out = t.exec(Op::Maintenance);
		assert!(!out.message.is_empty());
		assert!(is_missing_maintenance("git: 'maintenance' is not a git command. See 'git --help'."));
		assert!(is_missing_maintenance("fatal: unknown subcommand: maintenance"));
		assert!(!is_missing_maintenance("fatal: Unable to create '.git/gc.pid.lock': File exists."));
		assert!(matches!(
			trust_repository(&GitConfig::default(), Path::new("  ")),
			Err(GitError::Invalid(_))
		));
	}

	#[test]
	fn interactive_rebase_reorder_squash_reword_drop_and_auto_stash() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.write("f1.txt", "one\n");
		let c1 = t.commit("commit one");
		t.write("f2.txt", "two\n");
		let c2 = t.commit("commit two");
		t.write("f3.txt", "three\n");
		let c3 = t.commit("commit three");
		t.write("f4.txt", "four\n");
		let c4 = t.commit("commit four");

		// Verify chronological enumeration `<base>..HEAD` is oldest-first.
		let enumerated = crate::read::rebase_steps(&t.repo, Some(&base)).unwrap();
		assert_eq!(
			enumerated
				.iter()
				.map(|s| s.sha.as_str())
				.collect::<Vec<_>>(),
			vec![c1.as_str(), c2.as_str(), c3.as_str(), c4.as_str()]
		);

		// Leave dirty tracked + untracked worktree files to exercise auto-stash +
		// pop.
		t.write("a.txt", "wip edit\n");
		t.write("untracked.txt", "keep me\n");

		// Plan: reorder c4 before c1, squash c1 into c4 with custom message,
		// drop c2, and reword c3.
		let plan = vec![
			RebasePlanStep::reword(c4, "combined four and one\n\nsquashed body"),
			RebasePlanStep::squash(c1),
			RebasePlanStep::drop_step(c2),
			RebasePlanStep::reword(c3, "renamed three"),
		];
		let outcome = t.exec(Op::InteractiveRebase {
			base:          Some(base.clone()),
			steps:         plan,
			auto_stash:    true,
			expected_head: None,
		});
		assert!(outcome.record.is_some());

		// Resulting history above `base` has 2 commits with exact messages and
		// trees.
		let subjects: Vec<String> = t
			.git(&["log", "--reverse", "--format=%s", &format!("{base}..HEAD")])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["combined four and one", "renamed three"]);
		assert_eq!(
			t.git(&["log", "-1", "--format=%B", "HEAD~1"]).trim_end(),
			"combined four and one\n\nsquashed body"
		);
		assert_eq!(t.read("f1.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("f2.txt"), None);
		assert_eq!(t.read("f3.txt").as_deref(), Some("three\n"));
		assert_eq!(t.read("f4.txt").as_deref(), Some("four\n"));

		// Auto-stash restored both tracked and untracked changes.
		assert_eq!(t.read("a.txt").as_deref(), Some("wip edit\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("keep me\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn interactive_rebase_auto_stash_pop_conflict_is_handled_cleanly() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.write("conflict.txt", "line from commit\n");
		let c1 = t.commit("add conflict file");
		t.write("other.txt", "keep\n");
		let c2 = t.commit("add other file");

		// Modify `conflict.txt` in the working tree while dropping `c1` (which
		// introduced `conflict.txt`), guaranteeing a stash-pop conflict.
		t.write("conflict.txt", "dirty worktree edit\n");
		let outcome = t.exec(Op::InteractiveRebase {
			base:          Some(base),
			steps:         vec![RebasePlanStep::drop_step(c1), RebasePlanStep::pick(c2)],
			auto_stash:    true,
			expected_head: None,
		});
		// Rebase succeeded and left a clear warning rather than losing the stash.
		assert!(outcome.record.is_some());
		assert!(
			outcome.message.contains("conflict") || outcome.message.contains("stash"),
			"unexpected outcome message: {}",
			outcome.message
		);
		assert!(!t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn interactive_cherry_pick_reword_squash_and_drop() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "topic"]);
		t.write("t1.txt", "1\n");
		let t1 = t.commit("topic 1");
		t.write("t2.txt", "2\n");
		let t2 = t.commit("topic 2");
		t.write("t3.txt", "3\n");
		let t3 = t.commit("topic 3");
		t.git(&["switch", "-q", "main"]);

		let loaded =
			crate::read::cherry_pick_steps(&t.repo, &[t1.clone(), t2.clone(), t3.clone()]).unwrap();
		assert_eq!(loaded.len(), 3);

		let outcome = t.exec(Op::InteractiveCherryPick {
			steps: vec![
				RebasePlanStep::reword(t1, "squashed topic 1+2"),
				RebasePlanStep::squash(t2),
				RebasePlanStep::drop_step(t3),
			],
		});
		assert!(outcome.record.is_some());
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "squashed topic 1+2");
		assert_eq!(t.read("t1.txt").as_deref(), Some("1\n"));
		assert_eq!(t.read("t2.txt").as_deref(), Some("2\n"));
		assert_eq!(t.read("t3.txt"), None);
	}

	#[test]
	fn reword_historical_and_root_commit() {
		let t = TempRepo::with_commit();
		let root_sha = t.head();
		t.write("b.txt", "b\n");
		let mid_sha = t.commit("middle");
		t.write("c.txt", "c\n");
		t.commit("top");

		// Reword the middle ancestor commit.
		t.exec(Op::RewordCommit {
			sha:     mid_sha,
			summary: String::from("middle reworded"),
			body:    String::from("extra context"),
		});
		let subjects: Vec<String> = t
			.git(&["log", "--reverse", "--format=%s"])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["first", "middle reworded", "top"]);
		assert_eq!(
			t.git(&["log", "-1", "--format=%B", "HEAD~1"]).trim_end(),
			"middle reworded\n\nextra context"
		);

		// Reword the root commit itself (`--root` path).
		t.exec(Op::RewordCommit {
			sha:     root_sha,
			summary: String::from("initial root"),
			body:    String::new(),
		});
		let subjects: Vec<String> = t
			.git(&["log", "--reverse", "--format=%s"])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["initial root", "middle reworded", "top"]);
	}

	#[test]
	fn build_rebase_todo_rejects_injected_sha() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.write("b.txt", "b\n");
		let c1 = t.commit("commit one");

		let injected = format!("{c1}\nexec touch /tmp/pwn");
		let step = RebasePlanStep::pick(injected.clone());
		assert!(matches!(build_rebase_todo(&t.repo, &[&step]), Err(GitError::Invalid(_))));
		assert!(matches!(
			execute(&t.repo, &Op::InteractiveRebase {
				base:          Some(base),
				steps:         vec![RebasePlanStep::pick(injected)],
				auto_stash:    false,
				expected_head: None,
			}),
			Err(GitError::Invalid(_))
		));
	}

	#[test]
	fn reword_commit_rejects_merge_commits_and_merge_descendants() {
		let t = TempRepo::with_commit();
		let before_branch = t.head();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("side.txt", "side\n");
		t.commit("side commit");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "main\n");
		let main_c = t.commit("main commit");
		t.git(&["merge", "--no-ff", "-m", "merge side", "side"]);
		let merge_sha = t.head();
		t.write("after.txt", "after\n");
		let top = t.commit("after merge");

		// Reject rewording the merge commit itself.
		assert!(matches!(
			execute(&t.repo, &Op::RewordCommit {
				sha:     merge_sha,
				summary: String::from("new merge msg"),
				body:    String::new(),
			}),
			Err(GitError::Invalid(_))
		));
		// Reject rewording an ancestor below a merge commit.
		assert!(matches!(
			execute(&t.repo, &Op::RewordCommit {
				sha:     main_c,
				summary: String::from("new main msg"),
				body:    String::new(),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(matches!(
			execute(&t.repo, &Op::RewordCommit {
				sha:     before_branch,
				summary: String::from("new base msg"),
				body:    String::new(),
			}),
			Err(GitError::Invalid(_))
		));
		assert_eq!(t.head(), top);
	}

	#[test]
	fn interactive_rebase_conflict_continue_and_abort_preserve_reword_and_autostash() {
		let t = TempRepo::with_commit();
		t.write("f.txt", "base\n");
		let base = t.commit("base");
		t.write("f.txt", "c1\n");
		let c1 = t.commit("c1");
		t.write("f.txt", "c2\n");
		let c2 = t.commit("c2");
		t.write("g.txt", "g\n");
		let c3 = t.commit("c3");
		let orig_head = t.head();

		// Dirty tracked AND untracked files to exercise with_auto_stash across
		// conflict pauses (kept in stash@{0} with the auto-stash-kept notice).
		t.write("a.txt", "dirty worktree\n");
		t.write("untracked_wip.txt", "keep untracked\n");

		let plan = vec![
			RebasePlanStep::drop_step(c1),
			RebasePlanStep::pick(c2),
			RebasePlanStep::reword(c3, "reworded after conflict"),
		];
		let conflict_err = execute(&t.repo, &Op::InteractiveRebase {
			base:          Some(base.clone()),
			steps:         plan.clone(),
			auto_stash:    true,
			expected_head: None,
		})
		.unwrap_err();
		assert!(
			conflict_err.to_string().contains("stash@{0}"),
			"conflict error notes kept auto-stash: {conflict_err}"
		);
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Rebase));
		let git_dir = t.repo.git_dir().unwrap();
		assert!(active_rebase_seq_dir(&git_dir).is_some());
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);

		// Abort restores original HEAD, cleans up sequence dir, and
		// automatically pops the pending auto-stash.
		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.head(), orig_head);
		assert!(active_rebase_seq_dir(&git_dir).is_none());
		assert!(t.git(&["stash", "list"]).trim().is_empty());
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty worktree\n"));
		assert_eq!(t.read("untracked_wip.txt").as_deref(), Some("keep untracked\n"));

		// Re-run into conflict, resolve, and Continue: remaining reword runs
		// non-interactively with custom message, and pending auto-stash is
		// automatically restored once the rebase completes.
		let conflict_err = execute(&t.repo, &Op::InteractiveRebase {
			base:          Some(base),
			steps:         plan,
			auto_stash:    true,
			expected_head: None,
		})
		.unwrap_err();
		assert!(conflict_err.to_string().contains("stash@{0}"));
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Rebase));
		t.write("f.txt", "resolved\n");
		t.exec(Op::StageAll);
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "reworded after conflict");
		assert!(active_rebase_seq_dir(&git_dir).is_none());
		assert!(t.git(&["stash", "list"]).trim().is_empty());
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty worktree\n"));
		assert_eq!(t.read("untracked_wip.txt").as_deref(), Some("keep untracked\n"));
	}

	#[test]
	fn sh_quote_strips_windows_verbatim_prefix() {
		assert_eq!(
			strip_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\repo\.git\seq")),
			r"C:\Users\dev\repo\.git\seq"
		);
		assert_eq!(
			strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\repo")),
			r"\\server\share\repo"
		);
		assert_eq!(sh_quote(Path::new("/tmp/o'reilly/%TEMP%/seq")), "'/tmp/o'\\''reilly/%TEMP%/seq'");
		#[cfg(not(windows))]
		assert_eq!(sh_quote(Path::new(r"/tmp/a\b/seq")), r"'/tmp/a\b/seq'");
		#[cfg(windows)]
		assert_eq!(
			sh_quote(Path::new(r"\\?\C:\Users\dev\repo\.git\seq")),
			"'C:/Users/dev/repo/.git/seq'"
		);
	}

	#[test]
	fn shallow_clone_deepen_submodule_and_worktree_arg_builders() {
		assert_eq!(clone_args("https://example.com/r.git", "/tmp/r", None), vec![
			"clone",
			"--",
			"https://example.com/r.git",
			"/tmp/r"
		]);
		assert_eq!(clone_args("https://example.com/r.git", "/tmp/r", Some(0)), vec![
			"clone",
			"--",
			"https://example.com/r.git",
			"/tmp/r"
		]);
		assert_eq!(clone_args("https://example.com/r.git", "/tmp/r", Some(5)), vec![
			"clone",
			"--depth",
			"5",
			"--",
			"https://example.com/r.git",
			"/tmp/r"
		]);

		assert!(deepen_args(0).is_err());
		assert_eq!(deepen_args(25).unwrap(), vec!["fetch", "--deepen=25"]);

		assert_eq!(submodule_update_args(None, true, true).unwrap(), vec![
			"submodule",
			"update",
			"--init",
			"--recursive"
		]);
		assert_eq!(submodule_update_args(Some("vendor/lib"), false, false).unwrap(), vec![
			"submodule",
			"update",
			"--",
			"vendor/lib"
		]);
		assert!(submodule_update_args(Some("-evil"), false, false).is_err());

		assert_eq!(worktree_add_args(Path::new("/tmp/wt"), "main", None).unwrap(), vec![
			"worktree", "add", "--", "/tmp/wt", "main"
		]);
		assert_eq!(
			worktree_add_args(Path::new("/tmp/wt"), "abc1234", Some("feat/wt")).unwrap(),
			vec!["worktree", "add", "-b", "feat/wt", "--", "/tmp/wt", "abc1234"]
		);
		assert!(worktree_add_args(Path::new("/tmp/wt"), "-bad", None).is_err());
	}

	#[test]
	fn a_fast_forward_pull_moves_uncommitted_files_only_when_they_are_in_the_way() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		let origin = t.with_origin();
		let other = t.other_clone(&origin);
		let push = |path: &str, content: &str| {
			other.write(path, content);
			other.commit(path);
			other.git(&["push", "-q", "origin", "main"]);
		};
		t.write("a.txt", "local\n");
		t.write("scratch.txt", "mine\n");
		let old = std::time::UNIX_EPOCH + std::time::Duration::from_hours(24);
		let times = std::fs::FileTimes::new().set_modified(old);
		let modified = |path: &str| {
			let file = t.repo.root.join(path);
			std::fs::metadata(file).unwrap().modified().unwrap()
		};
		for path in ["a.txt", "scratch.txt"] {
			std::fs::set_times(t.repo.root.join(path), times).unwrap();
		}

		// Neither an up-to-date pull nor one of other files touches them.
		t.exec(Op::Pull(PullMode::FastForward));
		push("remote.txt", "theirs\n");
		t.exec(Op::Pull(PullMode::FastForward));
		assert_eq!(t.read("remote.txt").as_deref(), Some("theirs\n"));
		assert_eq!([modified("a.txt"), modified("scratch.txt")], [old; 2]);

		// In the way, they are set aside, and what conflicts stays stashed.
		push("scratch.txt", "theirs\n");
		t.exec(Op::Pull(PullMode::FastForward));
		assert_eq!(t.git(&["show", "HEAD:scratch.txt"]), "theirs\n");
		assert_eq!(t.git(&["show", "stash@{0}^3:scratch.txt"]), "mine\n");
	}

	#[test]
	fn auto_stash_wraps_pull_checkout_merge_rebase_cherry_pick_revert_and_squash() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		let origin = t.with_origin();

		// 1. Pull with dirty tracked + untracked files.
		let other = t.other_clone(&origin);
		other.write("remote.txt", "from remote\n");
		other.commit("remote commit");
		other.git(&["push", "-q", "origin", "main"]);
		t.write("a.txt", "local dirty\n");
		t.write("scratch.txt", "untracked wip\n");
		t.exec(Op::Pull(PullMode::FastForward));
		assert_eq!(t.read("remote.txt").as_deref(), Some("from remote\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("local dirty\n"));
		assert_eq!(t.read("scratch.txt").as_deref(), Some("untracked wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 2. Checkout to another branch with dirty tree, then back.
		t.git(&["branch", "topic"]);
		t.exec(Op::Checkout(String::from("topic")));
		assert_eq!(t.branch().as_deref(), Some("topic"));
		assert_eq!(t.read("a.txt").as_deref(), Some("local dirty\n"));
		assert_eq!(t.read("scratch.txt").as_deref(), Some("untracked wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Commit on topic (resetting dirty first), switch to main, add commit,
		// test Merge/Rebase/CherryPick/Revert/Squash.
		t.git(&["checkout", "--", "a.txt"]);
		let _ = std::fs::remove_file(t.repo.root.join("scratch.txt"));
		t.write("topic.txt", "t1\n");
		let t1 = t.commit("topic 1");
		t.write("topic2.txt", "t2\n");
		let t2 = t.commit("topic 2");

		t.exec(Op::Checkout(String::from("main")));
		t.write("main_only.txt", "m1\n");
		t.commit("main 1");

		// 3. CherryPick with dirty tree.
		t.write("a.txt", "dirty cp\n");
		t.exec(Op::CherryPick(t1));
		assert_eq!(t.read("topic.txt").as_deref(), Some("t1\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty cp\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 4. Revert with dirty tree.
		let cp_head = t.head();
		t.exec(Op::Revert(cp_head));
		assert_eq!(t.read("topic.txt"), None);
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty cp\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 5. Merge with dirty tree.
		t.git(&["branch", "side"]);
		t.exec(Op::Checkout(String::from("side")));
		t.git(&["checkout", "--", "a.txt"]);
		t.write("side_file.txt", "side\n");
		t.commit("side commit");
		t.exec(Op::Checkout(String::from("main")));
		t.write("a.txt", "dirty merge\n");
		t.exec(Op::Merge(String::from("side")));
		assert_eq!(t.read("side_file.txt").as_deref(), Some("side\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty merge\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 6. Rebase with dirty tree.
		t.git(&["checkout", "--", "a.txt"]);
		t.exec(Op::Checkout(String::from("topic")));
		t.write("a.txt", "dirty rebase\n");
		t.exec(Op::Rebase(String::from("main")));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty rebase\n"));
		assert_eq!(t.read("topic2.txt").as_deref(), Some("t2\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 7. Squash with dirty tree (succeeds when auto_stash=true, rejects when
		//    auto_stash=false).
		t.git(&["checkout", "--", "a.txt"]);
		t.write("sq1.txt", "1\n");
		let sq1 = t.commit("sq1");
		t.write("sq2.txt", "2\n");
		let sq2 = t.commit("sq2");
		t.write("a.txt", "dirty squash\n");

		let mut no_stash_repo = t.repo.clone();
		no_stash_repo.config.auto_stash = false;
		assert!(matches!(
			execute(&no_stash_repo, &Op::Squash {
				oldest:  sq1.clone(),
				newest:  sq2.clone(),
				summary: String::from("squashed"),
				body:    String::new(),
			}),
			Err(GitError::Invalid(_))
		));

		let _ = t2;
		t.exec(Op::Squash {
			oldest:  sq1,
			newest:  sq2,
			summary: String::from("squashed with auto-stash"),
			body:    String::new(),
		});
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "squashed with auto-stash");
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty squash\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn auto_stash_rolls_back_on_failed_op_and_preserves_stash_on_conflict() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;

		// 1. Failed op (no conflict pause): auto-stash is cleanly restored.
		t.write("a.txt", "wip before fail\n");
		t.write("untracked.txt", "keep me\n");
		assert!(execute(&t.repo, &Op::FastForward(String::from("nonexistent-ref"))).is_err());
		assert_eq!(t.read("a.txt").as_deref(), Some("wip before fail\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("keep me\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// 2. Op paused on conflict: auto-stash stays safely in stash@{0}.
		t.git(&["checkout", "--", "a.txt"]);
		let _ = std::fs::remove_file(t.repo.root.join("untracked.txt"));
		t.git(&["switch", "-q", "-c", "conflict-side"]);
		t.write("c.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("c.txt", "ours\n");
		t.commit("ours");

		t.write("a.txt", "precious wip\n");
		let err = execute(&t.repo, &Op::Merge(String::from("conflict-side"))).unwrap_err();
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		assert!(err.to_string().contains("stash@{0}"), "error mentions preserved stash: {err}");
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);

		// Abort merge automatically pops the pending auto-stash -> precious wip
		// is intact and stash list is empty.
		t.exec(Op::Abort);
		assert!(t.git(&["stash", "list"]).trim().is_empty());
		assert_eq!(t.read("a.txt").as_deref(), Some("precious wip\n"));

		// 3. Pop conflict after successful op keeps stash@{0} and notes it in
		//    outcome.message.
		t.git(&["checkout", "--", "a.txt"]);
		t.git(&["switch", "-q", "-c", "other"]);
		t.write("a.txt", "branch version\n");
		t.commit("change a on other");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "dirty conflicting version\n");
		let outcome = t.exec(Op::Checkout(String::from("other")));
		assert_eq!(t.branch().as_deref(), Some("other"));
		assert!(
			outcome.message.contains("stash@{0}"),
			"outcome notes pop conflict: {}",
			outcome.message
		);
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);
	}

	#[test]
	fn discard_creates_hidden_backup_stash_and_undo_restores_tracked_and_untracked() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("a.txt", "modified\n");
		t.write("new.txt", "untracked\n");
		let outcome = t.exec(Op::Discard(vec![String::from("a.txt"), String::from("new.txt")]));
		let record = outcome.record.expect("discard emits Record::Discard");
		assert!(matches!(record, Record::Discard { .. }));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("new.txt"), None);
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		t.exec(Op::Undo(record.clone()));
		assert_eq!(t.read("a.txt").as_deref(), Some("modified\n"));
		assert_eq!(t.read("new.txt").as_deref(), Some("untracked\n"));

		t.exec(Op::Redo(record));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("new.txt"), None);
	}

	#[test]
	fn discard_mm_and_am_preserves_staged_changes_without_corruption() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		// MM: staged modification + further unstaged modification.
		t.write("a.txt", "staged\n");
		t.git(&["add", "a.txt"]);
		t.write("a.txt", "staged\nunstaged\n");
		// AM: newly staged file + further unstaged modification.
		t.write("added.txt", "added staged\n");
		t.git(&["add", "added.txt"]);
		t.write("added.txt", "added unstaged\n");
		// Mixed batch also includes an untracked file.
		t.write("extra.txt", "untracked\n");

		let outcome = t.exec(Op::Discard(vec![
			String::from("a.txt"),
			String::from("added.txt"),
			String::from("extra.txt"),
		]));
		let record = outcome
			.record
			.expect("discarding MM/AM files captures undoable Record::Discard via temp index");
		assert_eq!(t.read("a.txt").as_deref(), Some("staged\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "staged\n");
		assert_eq!(t.read("added.txt").as_deref(), Some("added staged\n"));
		assert_eq!(t.git(&["show", ":added.txt"]), "added staged\n");
		assert_eq!(t.read("extra.txt"), None);
		assert!(t.git(&["ls-files", "-u"]).trim().is_empty());
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Undo restores unstaged edits and untracked file while leaving staged
		// index entries completely intact.
		t.exec(Op::Undo(record.clone()));
		assert_eq!(t.read("a.txt").as_deref(), Some("staged\nunstaged\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "staged\n");
		assert_eq!(t.read("added.txt").as_deref(), Some("added unstaged\n"));
		assert_eq!(t.git(&["show", ":added.txt"]), "added staged\n");
		assert_eq!(t.read("extra.txt").as_deref(), Some("untracked\n"));

		// Redo discards only the unstaged worktree edits again.
		t.exec(Op::Redo(record));
		assert_eq!(t.read("a.txt").as_deref(), Some("staged\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "staged\n");
		assert_eq!(t.read("added.txt").as_deref(), Some("added staged\n"));
		assert_eq!(t.git(&["show", ":added.txt"]), "added staged\n");
		assert_eq!(t.read("extra.txt"), None);
	}

	#[test]
	fn pop_auto_stash_index_conflict_matcher_ignores_index_lock() {
		assert!(is_stash_index_conflict("error: Conflicts in index. Try without --index."));
		assert!(is_stash_index_conflict("Index was not unstashed."));
		assert!(is_stash_index_conflict("failed to restore index"));
		assert!(!is_stash_index_conflict(
			"fatal: Unable to create '/repo/.git/index.lock': File exists."
		));
	}

	#[test]
	fn fetch_edit_remote_and_set_upstream() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();

		// FetchRemote fetches new commits from a single remote.
		let other = t.other_clone(&origin);
		other.write("r.txt", "r\n");
		let remote_tip = other.commit("remote tip");
		other.git(&["push", "-q", "origin", "main"]);
		t.exec(Op::FetchRemote(String::from("origin")));
		assert_eq!(t.rev("origin/main"), remote_tip);

		// EditRemote updates fetch URL, sets distinct push URL, and clears push
		// URL.
		let push_bare = t.dir.join("push.git");
		let mut cmd = base_command(&t.repo.config).unwrap();
		cmd.args(["init", "-q", "--bare", &push_bare.to_string_lossy()]);
		run(cmd, "git", &[], None).unwrap();

		t.exec(Op::EditRemote {
			name:     String::from("origin"),
			url:      origin.to_string_lossy().into_owned(),
			push_url: Some(push_bare.to_string_lossy().into_owned()),
		});
		assert_eq!(
			config_value(&t.repo, "remote.origin.pushurl")
				.unwrap()
				.as_deref(),
			Some(push_bare.to_string_lossy().as_ref())
		);

		t.exec(Op::EditRemote {
			name:     String::from("origin"),
			url:      origin.to_string_lossy().into_owned(),
			push_url: None,
		});
		assert_eq!(config_value(&t.repo, "remote.origin.pushurl").unwrap(), None);

		// SetUpstream sets and unsets tracking upstream.
		t.git(&["branch", "feat"]);
		t.exec(Op::SetUpstream {
			branch:   String::from("feat"),
			upstream: Some(String::from("origin/main")),
		});
		assert_eq!(
			config_value(&t.repo, "branch.feat.remote")
				.unwrap()
				.as_deref(),
			Some("origin")
		);
		assert_eq!(
			config_value(&t.repo, "branch.feat.merge")
				.unwrap()
				.as_deref(),
			Some("refs/heads/main")
		);

		t.exec(Op::SetUpstream { branch: String::from("feat"), upstream: None });
		assert_eq!(config_value(&t.repo, "branch.feat.remote").unwrap(), None);
	}

	#[test]
	fn delete_branch_both_checks_worktree_before_deleting_remote() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let bare = Repo { root: origin, config: GitConfig::default() };

		// Refuses deleting currently checked-out branch without touching remote.
		assert!(matches!(
			execute(&t.repo, &Op::DeleteBranchBoth {
				name:          String::from("main"),
				remote:        String::from("origin"),
				remote_branch: String::from("main"),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(
			bare
				.git(&["show-ref", "--verify", "refs/heads/main"])
				.is_ok()
		);

		// Deletes non-checked-out branch both locally and on remote.
		t.git(&["branch", "feature/cleanup"]);
		t.git(&["push", "-q", "origin", "feature/cleanup"]);
		assert!(
			bare
				.git(&["show-ref", "--verify", "refs/heads/feature/cleanup"])
				.is_ok()
		);

		let outcome = t.exec(Op::DeleteBranchBoth {
			name:          String::from("feature/cleanup"),
			remote:        String::from("origin"),
			remote_branch: String::from("feature/cleanup"),
		});
		assert!(!local_exists(&t.repo, "feature/cleanup").unwrap());
		assert!(
			bare
				.git(&["show-ref", "--verify", "refs/heads/feature/cleanup"])
				.is_err()
		);
		assert!(matches!(outcome.record, Some(Record::BranchDelete { .. })));
	}

	#[test]
	fn tag_remote_ops_and_annotate_tag() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let mirror = t.dir.join("mirror.git");
		let mut cmd = base_command(&t.repo.config).unwrap();
		cmd.args(["init", "-q", "--bare", &mirror.to_string_lossy()]);
		run(cmd, "git", &[], None).unwrap();
		t.git(&["remote", "add", "mirror", &mirror.to_string_lossy()]);

		let head = t.head();
		t.exec(Op::CreateTag { name: String::from("v1.0"), at: head, message: None });
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/v1.0"]).trim(), "commit");

		// AnnotateTag converts lightweight tag into annotated tag.
		t.exec(Op::AnnotateTag {
			name:    String::from("v1.0"),
			message: String::from("Release 1.0"),
		});
		assert_eq!(t.git(&["cat-file", "-t", "refs/tags/v1.0"]).trim(), "tag");
		assert!(t.git(&["tag", "-n1", "v1.0"]).contains("Release 1.0"));

		// PushTagAll pushes to both origin and mirror.
		t.exec(Op::PushTagAll(String::from("v1.0")));
		let bare_origin = Repo { root: origin, config: GitConfig::default() };
		let bare_mirror = Repo { root: mirror, config: GitConfig::default() };
		assert!(
			bare_origin
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_ok()
		);
		assert!(
			bare_mirror
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_ok()
		);

		// DeleteTagRemote deletes from origin only.
		t.exec(Op::DeleteTagRemote { remote: String::from("origin"), name: String::from("v1.0") });
		assert!(
			bare_origin
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_err()
		);
		assert!(
			bare_mirror
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_ok()
		);

		// PushTagAll again, then DeleteTagAllRemotes removes from all remotes.
		t.exec(Op::PushTagAll(String::from("v1.0")));
		t.exec(Op::DeleteTagAllRemotes(String::from("v1.0")));
		assert!(
			bare_origin
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_err()
		);
		assert!(
			bare_mirror
				.git(&["show-ref", "--verify", "refs/tags/v1.0"])
				.is_err()
		);
	}

	#[test]
	fn edit_stash_message_preserves_stack_order_and_oids() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "v1\n");
		t.exec(Op::Stash(Some(String::from("oldest"))));
		let oid_oldest = t.rev("stash@{0}");

		t.write("a.txt", "v2\n");
		t.exec(Op::Stash(Some(String::from("middle"))));
		let oid_middle = t.rev("stash@{0}");

		t.write("a.txt", "v3\n");
		t.exec(Op::Stash(Some(String::from("newest"))));
		let oid_newest = t.rev("stash@{0}");

		t.exec(Op::EditStashMessage {
			target:  oid_middle.clone(),
			message: String::from("renamed middle"),
		});
		assert_eq!(t.rev("stash@{0}"), oid_newest);
		assert_eq!(t.rev("stash@{1}"), oid_middle);
		assert_eq!(t.rev("stash@{2}"), oid_oldest);

		let list = t.git(&["stash", "list", "--format=%gs"]);
		let msgs: Vec<&str> = list.lines().collect();
		assert_eq!(msgs.len(), 3);
		assert!(msgs[0].contains("newest"), "{msgs:?}");
		assert_eq!(msgs[1], "renamed middle");
		assert!(msgs[2].contains("oldest"), "{msgs:?}");

		t.exec(Op::EditStashMessage {
			target:  oid_newest.clone(),
			message: String::from("renamed newest"),
		});
		assert_eq!(t.rev("stash@{0}"), oid_newest);
		let list = t.git(&["stash", "list", "--format=%gs"]);
		assert_eq!(list.lines().next(), Some("renamed newest"));
		assert_eq!(list.lines().count(), 3);

		// Unknown entries and multi-line messages are rejected cleanly.
		for (target, message) in
			[(t.head(), "nope"), (oid_newest.clone(), "line1\nline2"), (oid_newest.clone(), "1\r2")]
		{
			assert!(matches!(
				execute(&t.repo, &Op::EditStashMessage { target, message: message.to_owned() }),
				Err(GitError::Invalid(_))
			));
		}
		assert_eq!(t.rev("stash@{0}"), oid_newest);
	}

	#[test]
	fn stash_entries_are_found_by_commit_after_the_list_shifted() {
		let t = TempRepo::with_commit();
		t.write("a.txt", "old\n");
		t.exec(Op::Stash(Some(String::from("old"))));
		let old = t.rev("stash@{0}");
		t.write("a.txt", "new\n");
		t.exec(Op::Stash(Some(String::from("new"))));
		let new = t.rev("stash@{0}");

		// Chosen while it was `stash@{0}`.
		let drop_old = Op::StashEntry { verb: StashVerb::Drop, index: 0, target: old.clone() };
		t.exec(drop_old.clone());
		assert_eq!(t.rev("stash@{0}"), new);
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);

		assert!(matches!(execute(&t.repo, &drop_old), Err(GitError::Invalid(_))));
		let both = Op::StashDropMany(vec![new.clone(), old]);
		assert!(matches!(execute(&t.repo, &both), Err(GitError::Invalid(_))));
		assert_eq!(t.rev("stash@{0}"), new, "a list with a gone entry drops nothing");
	}

	#[test]
	fn create_branch_from_stash_works_clean_and_with_auto_stash() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("stashed.txt", "from stash\n");
		t.exec(Op::Stash(Some(String::from("feature wip"))));

		// Dirty worktree triggers auto-stash, adjusts target stash index, and
		// pops dirty work back.
		t.write("dirty.txt", "local edit\n");
		let target = t.rev("stash@{0}");
		t.exec(Op::CreateBranchFromStash { target, name: String::from("from-stash") });
		assert_eq!(t.branch().as_deref(), Some("from-stash"));
		assert_eq!(t.read("stashed.txt").as_deref(), Some("from stash\n"));
		assert_eq!(t.read("dirty.txt").as_deref(), Some("local edit\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn drop_commits_removes_interior_and_head_commits_with_validation() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		let root = t.head();
		t.write("b.txt", "b\n");
		let c1 = t.commit("c1");
		t.write("c.txt", "c\n");
		let c2 = t.commit("c2");
		t.write("d.txt", "d\n");
		let c3 = t.commit("c3");

		// Root commit cannot be dropped.
		assert!(matches!(execute(&t.repo, &Op::DropCommits(vec![root])), Err(GitError::Invalid(_))));

		// Drop interior commit c2 while worktree is dirty (auto-stash preserves
		// dirty file).
		t.write("a.txt", "dirty during drop\n");
		t.exec(Op::DropCommits(vec![c2]));
		assert_eq!(t.read("c.txt"), None);
		assert_eq!(t.read("d.txt").as_deref(), Some("d\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty during drop\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Drop HEAD itself (all commits in oldest..=HEAD dropped -> resets
		// cleanly).
		let new_head = t.head();
		assert_ne!(new_head, c3);
		t.exec(Op::DropCommits(vec![new_head]));
		assert_eq!(t.head(), c1);
		assert_eq!(t.read("d.txt"), None);
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty during drop\n"));
	}

	#[test]
	fn apply_patch_works_with_dirty_worktree_and_untracked_patch() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("patched.txt", "hello patch\n");
		let c = t.commit("add patched");
		let patch_path = t.repo.root.join("change.patch");
		t.exec(Op::SavePatch { id: c, dest: patch_path.clone() });
		t.git(&["reset", "--hard", "HEAD^"]);
		assert_eq!(t.read("patched.txt"), None);

		// Even with an untracked patch inside the worktree + dirty tracked file,
		// ApplyPatch succeeds using a path relative to repo.root.
		t.write("a.txt", "dirty alongside patch\n");
		t.exec(Op::ApplyPatch(PathBuf::from("change.patch")));
		assert_eq!(t.read("patched.txt").as_deref(), Some("hello patch\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty alongside patch\n"));
		assert!(patch_path.exists());
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Directories are rejected as non-regular files.
		assert!(matches!(
			execute(&t.repo, &Op::ApplyPatch(t.repo.root.clone())),
			Err(GitError::Invalid(_))
		));
	}

	#[test]
	fn delete_files_validates_all_paths_before_removing_any() {
		let t = TempRepo::with_commit();
		t.write("x.txt", "x\n");
		t.write("y.txt", "y\n");
		t.write("untracked_dir/nested.txt", "nested\n");
		assert!(
			execute(
				&t.repo,
				&Op::DeleteFiles(vec![String::from("x.txt"), String::from("../escape.txt"),])
			)
			.is_err()
		);
		assert_eq!(t.read("x.txt").as_deref(), Some("x\n"), "validation failure deletes nothing");

		// Handles already-missing files and untracked directories in the same
		// batch.
		t.exec(Op::DeleteFiles(vec![
			String::from("already-gone.txt"),
			String::from("x.txt"),
			String::from("y.txt"),
			String::from("untracked_dir"),
		]));
		assert_eq!(t.read("x.txt"), None);
		assert_eq!(t.read("y.txt"), None);
		assert!(!t.repo.root.join("untracked_dir").exists());
	}

	#[test]
	fn ignore_many_adds_each_pattern_once() {
		let t = TempRepo::with_commit();
		t.write(".gitignore", "target/\n");
		t.exec(Op::IgnoreMany(vec![
			String::from("target/"),
			String::from("*.log"),
			String::from("*.log"),
			String::from("dist/"),
		]));
		assert_eq!(t.read(".gitignore").as_deref(), Some("target/\n*.log\ndist/\n"));

		let again = t.exec(Op::IgnoreMany(vec![String::from("target/"), String::from("dist/")]));
		assert_eq!(again.message, tr!("outcome.already-ignored-many"));

		// Embedded newlines are rejected without mutating `.gitignore`.
		assert!(matches!(
			execute(&t.repo, &Op::IgnoreMany(vec![String::from("foo\nbar")])),
			Err(GitError::Invalid(_))
		));
		assert_eq!(t.read(".gitignore").as_deref(), Some("target/\n*.log\ndist/\n"));
	}

	#[test]
	fn worktree_remove_with_branch_removes_tree_local_and_remote_branch() {
		let t = TempRepo::with_commit();
		let origin = t.with_origin();
		let bare = Repo { root: origin, config: GitConfig::default() };

		let wt_path = t.dir.join("linked-wt");
		t.exec(Op::WorktreeAdd {
			path:       wt_path.clone(),
			target:     String::from("main"),
			new_branch: Some(String::from("wt-branch")),
		});
		t.git(&["push", "-q", "origin", "wt-branch"]);
		assert!(wt_path.is_dir());
		assert!(local_exists(&t.repo, "wt-branch").unwrap());
		assert!(
			bare
				.git(&["show-ref", "--verify", "refs/heads/wt-branch"])
				.is_ok()
		);

		// A failing remote delete leaves both the worktree and local branch
		// intact.
		assert!(
			execute(&t.repo, &Op::WorktreeRemoveWithBranch {
				path:          wt_path.clone(),
				branch:        String::from("wt-branch"),
				delete_remote: Some((String::from("missing-remote"), String::from("wt-branch"))),
				force:         false,
			})
			.is_err()
		);
		assert!(wt_path.is_dir());
		assert!(local_exists(&t.repo, "wt-branch").unwrap());

		t.exec(Op::WorktreeRemoveWithBranch {
			path:          wt_path.clone(),
			branch:        String::from("wt-branch"),
			delete_remote: Some((String::from("origin"), String::from("wt-branch"))),
			force:         false,
		});
		assert!(!wt_path.exists());
		assert!(!local_exists(&t.repo, "wt-branch").unwrap());
		assert!(
			bare
				.git(&["show-ref", "--verify", "refs/heads/wt-branch"])
				.is_err()
		);
	}

	#[test]
	fn merge_into_switches_merges_rejects_worktree_held_and_records_undo() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.git(&["switch", "-q", "-c", "feature"]);
		t.write("feat.txt", "from feature\n");
		t.commit("feature commit");

		// Option-like refs and unknown branches are rejected before touching
		// HEAD.
		assert!(matches!(
			execute(&t.repo, &Op::MergeInto {
				source: String::from("--evil"),
				target: String::from("main"),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(matches!(
			execute(&t.repo, &Op::MergeInto {
				source: String::from("feature"),
				target: String::from("--evil"),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(matches!(
			execute(&t.repo, &Op::MergeInto {
				source: String::from("feature"),
				target: String::from("no-such-branch"),
			}),
			Err(GitError::Invalid(_))
		));

		// Branch held by another linked worktree is refused cleanly.
		let wt_path = t.dir.join("other-wt");
		t.exec(Op::WorktreeAdd {
			path:       wt_path,
			target:     String::from("main"),
			new_branch: Some(String::from("held-target")),
		});
		let held_err = execute(&t.repo, &Op::MergeInto {
			source: String::from("feature"),
			target: String::from("held-target"),
		})
		.unwrap_err();
		assert!(
			held_err.to_string().contains("worktree"),
			"expected worktree error, got: {held_err}"
		);
		assert_eq!(t.branch().as_deref(), Some("feature"));

		// Merge `feature` into non-HEAD `main` while dirty (tracked + untracked):
		// auto-stashes once, switches to `main`, merges `feature`, pops dirty
		// edits, and records an undoable Head move.
		t.write("a.txt", "dirty tracked\n");
		t.write("scratch.txt", "dirty untracked\n");
		let main_before = t.rev("main");
		let outcome =
			t.exec(Op::MergeInto { source: String::from("feature"), target: String::from("main") });
		let record = outcome
			.record
			.expect("MergeInto records undoable Head move");
		assert_eq!(t.branch().as_deref(), Some("main"));
		assert_eq!(t.read("feat.txt").as_deref(), Some("from feature\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty tracked\n"));
		assert_eq!(t.read("scratch.txt").as_deref(), Some("dirty untracked\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Clean worktree then undo the merge back to main's pre-merge tip.
		t.exec(Op::Discard(vec![String::from("a.txt"), String::from("scratch.txt")]));
		t.exec(Op::Undo(record));
		assert_eq!(t.head(), main_before);
		assert_eq!(t.read("feat.txt"), None);
	}

	#[test]
	fn restore_files_from_commit_restores_and_validates_inputs() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("a.txt", "two\n");
		t.write("b.txt", "new in second\n");
		let second = t.commit("second");
		t.write("a.txt", "three\n");
		t.commit("third");

		// Option-like commit, unknown commit, empty paths, and outside paths
		// fail.
		assert!(matches!(
			execute(&t.repo, &Op::RestoreFilesFromCommit {
				commit: String::from("--all"),
				paths:  vec![String::from("a.txt")],
			}),
			Err(GitError::Invalid(_))
		));
		assert!(matches!(
			execute(&t.repo, &Op::RestoreFilesFromCommit {
				commit: second.clone(),
				paths:  Vec::new(),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(
			execute(&t.repo, &Op::RestoreFilesFromCommit {
				commit: second.clone(),
				paths:  vec![String::from("../escape.txt")],
			})
			.is_err()
		);

		t.exec(Op::RestoreFilesFromCommit { commit: first, paths: vec![String::from("a.txt")] });
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));

		t.exec(Op::RestoreFilesFromCommit {
			commit: second,
			paths:  vec![String::from("a.txt"), String::from("b.txt")],
		});
		assert_eq!(t.read("a.txt").as_deref(), Some("two\n"));
		assert_eq!(t.read("b.txt").as_deref(), Some("new in second\n"));
	}

	#[test]
	fn unstage_and_discard_cleans_staged_unstaged_untracked_and_undoes() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		// MM file
		t.write("a.txt", "staged a\n");
		t.git(&["add", "a.txt"]);
		t.write("a.txt", "staged a\nunstaged a\n");
		// AM file
		t.write("added.txt", "staged added\n");
		t.git(&["add", "added.txt"]);
		t.write("added.txt", "unstaged added\n");
		// Untracked file
		t.write("untracked.txt", "untracked\n");
		// Unrelated dirty file must remain untouched.
		t.write("keep.txt", "keep me\n");

		// Reject traversal path before mutating anything.
		assert!(
			execute(&t.repo, &Op::UnstageAndDiscard(vec![String::from("../outside.txt")])).is_err()
		);
		assert_eq!(t.read("a.txt").as_deref(), Some("staged a\nunstaged a\n"));

		let outcome = t.exec(Op::UnstageAndDiscard(vec![
			String::from("a.txt"),
			String::from("added.txt"),
			String::from("untracked.txt"),
		]));
		let record = outcome
			.record
			.expect("UnstageAndDiscard records undoable Record::Discard");
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "one\n");
		assert_eq!(t.read("added.txt"), None);
		assert_eq!(t.read("untracked.txt"), None);
		assert_eq!(t.read("keep.txt").as_deref(), Some("keep me\n"));
		assert!(t.staged().is_empty());
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		// Undo restores BOTH staged index entries and worktree contents.
		t.exec(Op::Undo(record.clone()));
		assert_eq!(t.git(&["show", ":a.txt"]), "staged a\n");
		assert_eq!(t.read("a.txt").as_deref(), Some("staged a\nunstaged a\n"));
		assert_eq!(t.git(&["show", ":added.txt"]), "staged added\n");
		assert_eq!(t.read("added.txt").as_deref(), Some("unstaged added\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("untracked\n"));
		assert_eq!(t.read("keep.txt").as_deref(), Some("keep me\n"));

		// Redo unstages and discards them again cleanly.
		t.exec(Op::Redo(record));
		assert_eq!(t.read("a.txt").as_deref(), Some("one\n"));
		assert_eq!(t.read("added.txt"), None);
		assert_eq!(t.read("untracked.txt"), None);
		assert!(t.staged().is_empty());
	}

	#[test]
	fn mark_conflicted_recreates_conflict_markers_and_requires_operation() {
		let t = TempRepo::with_commit();
		// Outside an active merge/rebase/cherry-pick/revert, MarkConflicted is
		// refused.
		assert!(matches!(
			execute(&t.repo, &Op::MarkConflicted(vec![String::from("a.txt")])),
			Err(GitError::Invalid(_))
		));

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("side change");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("main change");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		// Resolve & stage the conflict, then re-mark it conflicted.
		t.write("a.txt", "resolved\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		assert!(t.git(&["ls-files", "-u"]).trim().is_empty());

		t.exec(Op::MarkConflicted(vec![String::from("a.txt")]));
		assert!(!t.git(&["ls-files", "-u"]).trim().is_empty());
		let contents = t.read("a.txt").unwrap();
		assert!(contents.contains("<<<<<<<"), "expected conflict markers: {contents}");
	}

	#[test]
	fn submodule_edit_url_and_commit_update_gitmodules_and_superproject() {
		let t = TempRepo::with_commit();
		let sub_upstream = TempRepo::with_commit();
		let sub_url = sub_upstream.repo.root.to_string_lossy().into_owned();
		t.git(&["-c", "protocol.file.allow=always", "submodule", "add", &sub_url, "deps/sub"]);
		t.commit("add submodule");

		// Reject option-like path/url and control characters in URL.
		assert!(matches!(
			execute(&t.repo, &Op::SubmoduleEditUrl {
				path: String::from("-bad"),
				url:  String::from("https://example.com/sub.git"),
			}),
			Err(GitError::Invalid(_))
		));
		assert!(matches!(
			execute(&t.repo, &Op::SubmoduleEditUrl {
				path: String::from("deps/sub"),
				url:  String::from("https://example.com/sub\n.git"),
			}),
			Err(GitError::Invalid(_))
		));

		let new_url = "https://example.com/updated-sub.git";
		t.exec(Op::SubmoduleEditUrl { path: String::from("deps/sub"), url: String::from(new_url) });
		assert_eq!(
			config_value(&t.repo, "submodule.deps/sub.url")
				.unwrap()
				.as_deref(),
			Some(new_url)
		);
		assert!(t.read(".gitmodules").unwrap().contains(new_url));

		// Advance the submodule HEAD and leave an unrelated dirty file in the
		// superproject.
		let mut sub_config = t.repo.config.clone();
		sub_config.identity = Some(crate::Identity {
			name:  String::from("Test"),
			email: String::from("test@example.com"),
		});
		let sub_repo = Repo { root: t.repo.root.join("deps/sub"), config: sub_config };
		std::fs::write(sub_repo.root.join("sub.txt"), "v2\n").unwrap();
		git(&sub_repo, &["add", "sub.txt"]).unwrap();
		git(&sub_repo, &["commit", "-q", "-m", "sub v2"]).unwrap();
		let sub_head = rev(&sub_repo, "HEAD").unwrap().unwrap();
		t.write("unrelated.txt", "do not commit\n");

		assert!(matches!(
			execute(&t.repo, &Op::SubmoduleCommit {
				path:    String::from("deps/sub"),
				message: String::from("   "),
			}),
			Err(GitError::Invalid(_))
		));

		let outcome = t.exec(Op::SubmoduleCommit {
			path:    String::from("deps/sub"),
			message: String::from("Bump deps/sub pointer"),
		});
		assert!(outcome.record.is_some());
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "Bump deps/sub pointer");
		let diff_tree = t.git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"]);
		let changed: Vec<&str> = diff_tree.lines().collect();
		assert_eq!(changed, vec!["deps/sub"]);
		let tree_line = t.git(&["ls-tree", "HEAD", "deps/sub"]);
		assert!(tree_line.contains(&sub_head), "expected {sub_head} in {tree_line}");
	}

	#[test]
	fn interactive_cherry_pick_auto_stashes_tracked_and_untracked() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.git(&["switch", "-q", "-c", "topic"]);
		t.write("t1.txt", "1\n");
		let t1 = t.commit("topic 1");
		t.git(&["switch", "-q", "main"]);

		// Dirty tracked + untracked changes should be preserved via
		// with_auto_stash.
		t.write("a.txt", "dirty tracked\n");
		t.write("wip.txt", "dirty untracked\n");
		let outcome = t.exec(Op::InteractiveCherryPick { steps: vec![RebasePlanStep::pick(t1)] });
		assert!(outcome.record.is_some());
		assert_eq!(t.read("t1.txt").as_deref(), Some("1\n"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty tracked\n"));
		assert_eq!(t.read("wip.txt").as_deref(), Some("dirty untracked\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn create_branch_at_commit_auto_stashes_tracked_and_untracked() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		let first = t.head();
		t.write("a.txt", "second\n");
		t.commit("second");

		// Dirty tracked edit on `a.txt` would otherwise block switching back to
		// `first`, plus an untracked file that must survive untouched.
		t.write("b.txt", "new tracked-later\n");
		t.git(&["add", "b.txt"]);
		t.write("untracked.txt", "keep me\n");
		let outcome =
			t.exec(Op::CreateBranch { name: String::from("from-first"), at: Some(first.clone()) });
		assert!(outcome.record.is_some());
		assert_eq!(t.branch().as_deref(), Some("from-first"));
		assert_eq!(t.head(), first);
		assert_eq!(t.read("b.txt").as_deref(), Some("new tracked-later\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("keep me\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn skip_rebase_preserves_subsequent_reword_and_cleans_seq_dir() {
		let t = TempRepo::with_commit();
		t.write("f.txt", "base\n");
		let base = t.commit("base");
		t.write("f.txt", "c1\n");
		let c1 = t.commit("c1");
		t.write("f.txt", "c2\n");
		let c2 = t.commit("c2");
		t.write("g.txt", "g\n");
		let c3 = t.commit("c3");

		let plan = vec![
			RebasePlanStep::drop_step(c1),
			RebasePlanStep::pick(c2),
			RebasePlanStep::reword(c3, "reworded after skip"),
		];
		assert!(
			execute(&t.repo, &Op::InteractiveRebase {
				base:          Some(base),
				steps:         plan,
				auto_stash:    false,
				expected_head: None,
			})
			.is_err()
		);
		let git_dir = t.repo.git_dir().unwrap();
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Rebase));
		assert!(active_rebase_seq_dir(&git_dir).is_some());

		t.exec(Op::Skip);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.git(&["log", "-1", "--format=%s"]).trim(), "reworded after skip");
		assert!(active_rebase_seq_dir(&git_dir).is_none());
	}

	#[test]
	fn interactive_cherry_pick_conflict_continue_and_abort_preserve_steps_and_squash() {
		let t = TempRepo::with_commit();
		t.write("f.txt", "base\n");
		t.commit("base");
		t.git(&["switch", "-q", "-c", "topic"]);
		t.write("f.txt", "topic 1\n");
		let t1 = t.commit("topic 1");
		t.write("f.txt", "topic 2\n");
		let t2 = t.commit("topic 2");
		t.write("tail.txt", "tail\n");
		let t3 = t.commit("topic 3");

		t.git(&["switch", "-q", "main"]);
		t.write("f.txt", "main edit\n");
		let main_head = t.commit("main edit");
		let git_dir = t.repo.git_dir().unwrap();

		// 1. Conflicting Reword followed by Pick: Continue preserves custom
		//    message AND replays the trailing Pick step.
		let plan_reword =
			vec![RebasePlanStep::reword(t1, "custom reworded t1"), RebasePlanStep::pick(t3.clone())];
		assert!(execute(&t.repo, &Op::InteractiveCherryPick { steps: plan_reword }).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::CherryPick));
		assert!(load_cp_seq(&git_dir).is_some());

		t.write("f.txt", "resolved t1\n");
		t.exec(Op::StageAll);
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_cp_seq(&git_dir).is_none());
		assert_eq!(t.read("tail.txt").as_deref(), Some("tail\n"));
		let subjects: Vec<String> = t
			.git(&["log", "-2", "--format=%s"])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["topic 3", "custom reworded t1"]);

		// Reset back to main_head and test conflicting Squash followed by Pick.
		t.git(&["reset", "--hard", "-q", &main_head]);
		let plan_squash = vec![
			RebasePlanStep::pick(t3.clone()),
			RebasePlanStep::squash(t2.clone()),
			RebasePlanStep::pick(t3.clone()),
		];
		// First step (`t3`) succeeds, second step (`t2` squash) conflicts.
		assert!(execute(&t.repo, &Op::InteractiveCherryPick { steps: plan_squash }).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::CherryPick));
		assert!(load_cp_seq(&git_dir).is_some());

		// Abort rolls back even the already-applied first step to main_head.
		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_cp_seq(&git_dir).is_none());
		assert_eq!(t.head(), main_head);

		// Re-run conflicting Squash + trailing step and Continue: Squash amends
		// into the prior commit (combining messages) and trailing step runs.
		t.git(&["switch", "-q", "topic"]);
		t.write("extra.txt", "extra\n");
		let t4 = t.commit("topic 4");
		t.git(&["switch", "-q", "main"]);
		let plan_squash_continue =
			vec![RebasePlanStep::pick(t3), RebasePlanStep::squash(t2), RebasePlanStep::pick(t4)];
		assert!(
			execute(&t.repo, &Op::InteractiveCherryPick { steps: plan_squash_continue }).is_err()
		);
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::CherryPick));
		t.write("f.txt", "squashed resolved\n");
		t.exec(Op::StageAll);
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_cp_seq(&git_dir).is_none());
		assert_eq!(t.read("extra.txt").as_deref(), Some("extra\n"));
		assert_eq!(t.read("f.txt").as_deref(), Some("squashed resolved\n"));
		// Only 2 commits added on top of main_head: (t3 + squashed t2), then t4.
		let count = t.git(&["rev-list", "--count", &format!("{main_head}..HEAD")]);
		assert_eq!(count.trim(), "2");
		let squashed_msg = t.git(&["log", "-1", "--format=%B", "HEAD~1"]);
		assert!(squashed_msg.contains("topic 3"), "missing base msg: {squashed_msg}");
		assert!(squashed_msg.contains("topic 2"), "missing squashed msg: {squashed_msg}");
	}

	#[test]
	fn checkout_skips_auto_stash_when_non_conflicting_and_falls_back_on_conflict() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.git(&["branch", "clean-side"]);
		t.git(&["switch", "-q", "-c", "conflict-side"]);
		t.write("a.txt", "conflict-side version\n");
		t.commit("modify a.txt");
		t.git(&["switch", "-q", "main"]);

		// 1. Non-conflicting dirty tracked + untracked files: plain `git switch`
		//    succeeds directly without touching `refs/stash` at all.
		t.write("a.txt", "dirty local\n");
		t.write("untracked.txt", "untouched\n");
		let git_dir = t.repo.git_dir().unwrap();
		assert!(!git_dir.join("logs/refs/stash").exists());
		t.exec(Op::Checkout(String::from("clean-side")));
		assert_eq!(t.branch().as_deref(), Some("clean-side"));
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty local\n"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("untouched\n"));
		assert!(
			!git_dir.join("logs/refs/stash").exists(),
			"non-conflicting checkout must not churn refs/stash"
		);

		// 2. Conflicting switch (`a.txt` differs on `conflict-side`): falls back
		//    to `with_auto_stash` and succeeds cleanly.
		t.exec(Op::Checkout(String::from("conflict-side")));
		assert_eq!(t.branch().as_deref(), Some("conflict-side"));
		assert_eq!(t.read("untracked.txt").as_deref(), Some("untouched\n"));
	}

	#[test]
	fn interactive_cherry_pick_abort_preserves_unrelated_dirty_file() {
		let t = TempRepo::with_commit();
		assert!(!t.repo.config.auto_stash);
		t.write("other.txt", "original\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "topic"]);
		t.write("t1.txt", "from t1\n");
		let t1 = t.commit("topic 1");
		t.write("a.txt", "theirs\n");
		let t2 = t.commit("topic 2");

		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		let orig_head = t.commit("main change");

		// Unrelated tracked dirty file must survive InteractiveCherryPick abort.
		t.write("other.txt", "MY WORK");
		assert!(
			execute(&t.repo, &Op::InteractiveCherryPick {
				steps: vec![RebasePlanStep::pick(t1), RebasePlanStep::pick(t2)],
			})
			.is_err()
		);
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::CherryPick));
		assert_ne!(t.head(), orig_head);

		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert_eq!(t.head(), orig_head);
		assert_eq!(t.read("other.txt").as_deref(), Some("MY WORK"));
		assert_eq!(t.read("t1.txt"), None);
	}

	#[test]
	fn save_conflict_resolution_and_take_conflict_side_preserve_backup_files() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		t.write("a.txt~", "emacs backup\n");
		t.write("a.txt.orig", "orig backup\n");

		t.exec(Op::SaveConflictResolution {
			path:     String::from("a.txt"),
			content:  b"draft\n".to_vec(),
			stage:    false,
			expected: t.stamp("a.txt"),
		});
		assert_eq!(t.read("a.txt~").as_deref(), Some("emacs backup\n"));
		assert_eq!(t.read("a.txt.orig").as_deref(), Some("orig backup\n"));

		t.exec(Op::TakeConflictSide { path: String::from("a.txt"), side: ConflictSide::Ours });
		assert_eq!(t.read("a.txt~").as_deref(), Some("emacs backup\n"));
		assert_eq!(t.read("a.txt.orig").as_deref(), Some("orig backup\n"));

		// Even when cleanup_conflict_artifacts runs after an external merge tool
		// with delete_orig=true, `<file>~` must never be deleted.
		cleanup_conflict_artifacts(&t.repo.root.join("a.txt"), true);
		assert_eq!(t.read("a.txt~").as_deref(), Some("emacs backup\n"));
		assert_eq!(t.read("a.txt.orig"), None);
	}

	#[test]
	fn auto_stash_restored_on_conflict_abort() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "base other\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		t.write("other.txt", "dirty wip\n");
		let err = execute(&t.repo, &Op::Merge(String::from("side"))).unwrap_err();
		assert!(err.to_string().contains("stash@{0}"), "unexpected error: {err}");
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		let git_dir = t.repo.git_dir().unwrap();
		assert!(load_pending_auto_stash(&git_dir).is_some());
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);

		t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn auto_stash_restored_on_conflict_continue() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "base other\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		t.write("other.txt", "dirty wip\n");
		let err = execute(&t.repo, &Op::Merge(String::from("side"))).unwrap_err();
		assert!(err.to_string().contains("stash@{0}"), "unexpected error: {err}");
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		let git_dir = t.repo.git_dir().unwrap();
		assert!(load_pending_auto_stash(&git_dir).is_some());

		t.write("a.txt", "resolved\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("a.txt").as_deref(), Some("resolved\n"));
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn auto_stash_error_branch_reports_pop_failure() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;

		// 1. Failed operation whose rollback `pop_auto_stash` fails surfaces the
		//    pop-conflict stash note in the returned error.
		t.write("a.txt", "dirty local\n");
		let err = with_auto_stash(&t.repo, "failing op", || {
			t.write("a.txt", "blocking local edit\n");
			Err(GitError::Failed {
				args:    String::from("failing"),
				code:    Some(1),
				message: String::from("operation failed"),
			})
		})
		.unwrap_err();
		let msg = err.to_string();
		assert!(msg.contains("operation failed"), "missing original error: {msg}");
		assert!(msg.contains("stash@{0}"), "missing pop-conflict stash note: {msg}");
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);

		// Clean up worktree and stash before testing stash-mismatch reporting.
		t.git(&["checkout", "--", "a.txt"]);
		t.git(&["stash", "drop", "-q"]);

		// 2. Another stash pushed meanwhile stays; the changes come back.
		t.write("a.txt", "dirty local 2\n");
		let err = with_auto_stash(&t.repo, "mismatch op", || {
			t.write("extra.txt", "unrelated\n");
			t.git(&["stash", "push", "--include-untracked", "-m", "unrelated stash"]);
			Err(GitError::Invalid(String::from("bad operand")))
		})
		.unwrap_err();
		let msg = err.to_string();
		assert!(msg.contains("bad operand"), "missing original error: {msg}");
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty local 2\n"));
		assert!(t.git(&["stash", "list"]).contains("unrelated stash"));
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);
	}

	#[test]
	fn discard_during_in_progress_merge_reports_no_undo_when_auto_stash_enabled() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("b.txt", "clean b\n");
		t.commit("add b");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		t.write("b.txt", "dirty b\n");
		let outcome = t.exec(Op::Discard(vec![String::from("b.txt")]));
		assert_eq!(t.read("b.txt").as_deref(), Some("clean b\n"));
		assert!(outcome.record.is_none());
		assert_eq!(outcome.message, tr!("outcome.discarded-files-no-undo", count = 1usize));
	}

	#[test]
	fn has_conflict_markers_detects_markers_and_ignores_binary_and_headings() {
		use crate::merge::has_conflict_markers;
		assert!(has_conflict_markers(b"foo\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n"));
		assert!(has_conflict_markers(b"<<<<<<<\r\nours\r\n=======\r\ntheirs\r\n>>>>>>>\r\n"));
		// diff3 / zdiff3 style with `|||||||` base section.
		assert!(has_conflict_markers(
			b"<<<<<<< HEAD\nours\n||||||| base\ncommon\n=======\ntheirs\n>>>>>>> side\n"
		));
		assert!(has_conflict_markers(b"||||||| merged common ancestors\nbase\n=======\ntheirs\n"));
		// Custom conflict-marker-size (10 chars).
		assert!(has_conflict_markers(
			b"<<<<<<<<<< HEAD\nours\n|||||||||| base\ncommon\n==========\ntheirs\n>>>>>>>>>> side\n"
		));
		assert!(has_conflict_markers(b"==========\ntheirs\n>>>>>>>>>> feature\n"));
		// Lone Markdown blockquotes, horizontal rules, or single markers must not
		// false-positive.
		assert!(!has_conflict_markers(b"line\n>>>>>>> quote\n"));
		assert!(!has_conflict_markers(b"line\n<<<<<<< heading\n"));
		assert!(!has_conflict_markers(b"Heading\n=======\nbody\n"));
		assert!(!has_conflict_markers(b"Heading\n==========\nbody\n"));
		assert!(!has_conflict_markers(b"clean text\n"));
		assert!(!has_conflict_markers(b"\x00<<<<<<< HEAD\n=======\n>>>>>>> side\n"));
	}

	#[test]
	fn auto_stash_restored_when_commit_completes_conflicted_merge() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "base other\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		let main_head = t.commit("ours");

		t.write("other.txt", "dirty wip\n");
		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));
		let git_dir = t.repo.git_dir().unwrap();
		let pending = load_pending_auto_stash(&git_dir).expect("pending auto-stash recorded");
		assert_eq!(pending.op_kind, Some(OperationKind::Merge));
		assert_eq!(pending.orig_head.as_deref(), Some(main_head.as_str()));

		t.write("a.txt", "resolved\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		t.exec(Op::Commit {
			summary:   String::from("Merge side with custom message"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		});
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("a.txt").as_deref(), Some("resolved\n"));
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn manually_popped_auto_stash_before_continue_emits_no_kept_notice() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "base other\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		t.write("other.txt", "dirty wip\n");
		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		t.write("a.txt", "resolved\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		// User manually pops the auto-stash before continuing.
		t.git(&["stash", "pop", "-q"]);
		assert!(t.git(&["stash", "list"]).trim().is_empty());

		let outcome = t.exec(Op::Continue);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		let git_dir = t.repo.git_dir().unwrap();
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert_eq!(
			outcome.message,
			tr!("outcome.continued", operation = OperationKind::Merge.label())
		);
	}

	#[test]
	fn stale_auto_stash_from_prior_op_is_not_popped_on_unrelated_later_op() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "base other\n");
		t.commit("add other");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		let side_head = t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		// 1. Conflicted merge records `.git/stencil-auto-stash` bound to Merge.
		t.write("other.txt", "dirty wip\n");
		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		let git_dir = t.repo.git_dir().unwrap();
		assert_eq!(
			load_pending_auto_stash(&git_dir).and_then(|p| p.op_kind),
			Some(OperationKind::Merge)
		);

		// Simulate CLI abort that leaves `.git/stencil-auto-stash` orphaned on
		// disk.
		t.git(&["merge", "--abort"]);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_some());

		// 2. Start an unrelated CLI cherry-pick conflict on another branch and
		//    abort it via Stencil: the stale Merge auto-stash MUST NOT be popped.
		t.git(&["switch", "-q", "-c", "unrelated"]);
		assert!(t.repo.git(&["cherry-pick", &side_head]).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::CherryPick));

		let outcome = t.exec(Op::Abort);
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("other.txt").as_deref(), Some("base other\n"));
		assert_eq!(t.git(&["stash", "list"]).lines().count(), 1);
		assert!(outcome.message.contains("stash@{0}"), "tells where they are: {}", outcome.message);

		// 3. Stale 1-line legacy `.git/stencil-auto-stash` is tolerated on load
		//    and cleared when `with_auto_stash` starts with no op in progress or
		//    when `Op::Reset` clears an in-progress op.
		let stash_oid = rev(&t.repo, "refs/stash").unwrap().unwrap();
		std::fs::write(git_dir.join(PENDING_AUTO_STASH_FILE), format!("{stash_oid}\n")).unwrap();
		let legacy = load_pending_auto_stash(&git_dir).expect("legacy 1-line file loads");
		assert_eq!(legacy.oid, stash_oid);
		assert_eq!(legacy.op_kind, None);
		assert_eq!(legacy.orig_head, None);

		let mut no_stash_repo = t.repo.clone();
		no_stash_repo.config.auto_stash = false;
		let noop = with_auto_stash(&no_stash_repo, "noop", || Ok(toast("ok"))).unwrap();
		assert!(noop.message.contains("stash@{0}"), "tells where they are: {}", noop.message);
		assert!(load_pending_auto_stash(&git_dir).is_none());

		// `Op::Reset` ends a conflicted merge as an abort does.
		t.git(&["switch", "-q", "main"]);
		assert!(t.repo.git(&["merge", "side"]).is_err());
		save_pending_auto_stash(&git_dir, &stash_oid, Some(OperationKind::Merge), None);
		t.exec(Op::Reset { to: String::from("HEAD"), mode: ResetMode::Hard });
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_pending_auto_stash(&git_dir).is_none());
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn auto_stash_comes_back_when_the_app_died_during_the_operation() {
		let mut t = TempRepo::conflicting();
		t.repo.config.auto_stash = true;
		t.write("other.txt", "dirty wip\n");
		let git_dir = t.repo.git_dir().unwrap();
		let mut noted = None;
		let _ = with_auto_stash(&t.repo, "merge", || {
			noted = load_pending_auto_stash(&git_dir);
			assert!(t.repo.git(&["merge", "side"]).is_err());
			Ok(toast("ok"))
		});
		// What was on disk had the app died while git merged.
		let noted = noted.expect("noted before the merge starts");
		save_pending_auto_stash(&git_dir, &noted.oid, noted.op_kind, noted.orig_head.as_deref());
		t.exec(Op::Abort);
		assert_eq!(t.read("other.txt").as_deref(), Some("dirty wip\n"));
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn interactive_rebase_refuses_to_flatten_merges() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("side.txt", "side\n");
		let side = t.commit("side");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "main\n");
		let main = t.commit("main");
		t.git(&["merge", "-q", "--no-edit", "side"]);
		let head = t.head();
		let op = Op::InteractiveRebase {
			base:          Some(base),
			steps:         vec![RebasePlanStep::pick(main), RebasePlanStep::pick(side)],
			auto_stash:    true,
			expected_head: Some(head.clone()),
		};
		assert!(matches!(execute(&t.repo, &op), Err(GitError::Invalid(_))));
		assert_eq!(t.head(), head);
	}

	#[test]
	fn rebase_messages_keep_lines_starting_with_a_hash() {
		let t = TempRepo::with_commit();
		t.write("b.txt", "b\n");
		let commit = t.commit("b");
		t.write("c.txt", "c\n");
		t.commit("c");
		t.exec(Op::RewordCommit {
			sha:     commit,
			summary: String::from("#12: fix"),
			body:    String::from("# Why\ntext"),
		});
		assert_eq!(
			t.git(&["log", "-1", "--format=%B", "HEAD~1"]).trim_end(),
			"#12: fix\n\n# Why\ntext"
		);
	}

	#[test]
	fn dropping_the_newest_commits_keeps_uncommitted_changes() {
		let t = TempRepo::with_commit();
		let first = t.head();
		t.write("b.txt", "b\n");
		let second = t.commit("b");
		t.write("a.txt", "wip\n");
		t.exec(Op::DropCommits(vec![second.clone()]));
		assert_eq!(t.head(), first);
		assert_eq!(t.read("a.txt").as_deref(), Some("wip\n"));

		// In the way: refused, nothing lost.
		t.git(&["reset", "-q", "--keep", &second]);
		t.write("b.txt", "wip b\n");
		let refused = execute(&t.repo, &Op::DropCommits(vec![second.clone()]));
		assert!(matches!(refused, Err(GitError::Invalid(_))));
		assert_eq!(t.head(), second);
		assert_eq!(t.read("b.txt").as_deref(), Some("wip b\n"));
	}

	#[test]
	fn deleting_and_discarding_refuse_folders_with_a_repository() {
		let t = TempRepo::with_commit();
		let nested = t.repo.root.join("tools/clone");
		init(&GitConfig::default(), &nested, "main").unwrap();
		t.write("tools/clone/work.txt", "only here\n");
		for op in [
			Op::Discard(vec![String::from("tools/clone/")]),
			Op::UnstageAndDiscard(vec![String::from("tools/clone/")]),
			Op::DeleteFiles(vec![String::from("tools")]),
		] {
			assert!(matches!(execute(&t.repo, &op), Err(GitError::Invalid(_))), "{op:?}");
			assert_eq!(t.read("tools/clone/work.txt").as_deref(), Some("only here\n"));
		}
	}

	#[test]
	fn committing_does_not_end_a_cherry_pick_with_steps_left() {
		let t = TempRepo::conflicting();
		t.git(&["switch", "-q", "side"]);
		let first = t.head();
		t.write("tail.txt", "tail\n");
		let second = t.commit("tail");
		t.git(&["switch", "-q", "main"]);
		let steps = vec![RebasePlanStep::pick(first), RebasePlanStep::pick(second)];
		assert!(execute(&t.repo, &Op::InteractiveCherryPick { steps }).is_err());
		t.write("a.txt", "resolved\n");
		t.exec(Op::StageAll);
		let commit = Op::Commit {
			summary:   String::from("resolved"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		};
		assert!(matches!(execute(&t.repo, &commit), Err(GitError::Invalid(_))));
		t.exec(Op::Continue);
		assert_eq!(t.read("tail.txt").as_deref(), Some("tail\n"));
	}

	#[cfg(unix)]
	#[test]
	fn launch_external_merge_tool_preserves_preexisting_orig_and_orig_on_failure() {
		let t = TempRepo::with_commit();
		t.write("b.txt", "base b\n");
		t.commit("add b");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs a\n");
		t.write("b.txt", "theirs b\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours a\n");
		t.write("b.txt", "ours b\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		// 1. Pre-existing `<file>.orig` is preserved even when `delete_orig=true`
		//    and the merge tool resolves cleanly.
		t.write("a.txt.orig", "preexisting user backup\n");
		let resolve_tool = "sh -c 'printf \"resolved a\\n\" > \"$1\"' _ $MERGED";
		launch_external_merge_tool(&t.repo, "a.txt", resolve_tool, true).unwrap();
		assert_eq!(t.read("a.txt").as_deref(), Some("resolved a\n"));
		assert!(!t.git(&["ls-files", "-u"]).contains("a.txt"));
		assert_eq!(t.read("a.txt.orig").as_deref(), Some("preexisting user backup\n"));

		// 2. `.orig` created by the tool is preserved when the tool exits
		//    non-zero.
		let fail_tool = "sh -c 'printf \"tool backup\\n\" > \"$1.orig\"; exit 1' _ $MERGED";
		let err = launch_external_merge_tool(&t.repo, "b.txt", fail_tool, true).unwrap_err();
		assert!(matches!(err, GitError::Failed { .. }), "expected Failed error, got {err:?}");
		assert_eq!(t.read("b.txt.orig").as_deref(), Some("tool backup\n"));

		// 3. Newly created `.orig` IS removed when `delete_orig=true`, no `.orig`
		//    existed beforehand, and resolution succeeds cleanly.
		std::fs::remove_file(t.repo.root.join("b.txt.orig")).unwrap();
		let ok_with_orig = "sh -c 'printf \"tool backup\\n\" > \"$1.orig\"; printf \"resolved \
		                    b\\n\" > \"$1\"' _ $MERGED";
		launch_external_merge_tool(&t.repo, "b.txt", ok_with_orig, true).unwrap();
		assert_eq!(t.read("b.txt").as_deref(), Some("resolved b\n"));
		assert!(!t.git(&["ls-files", "-u"]).contains("b.txt"));
		assert_eq!(t.read("b.txt.orig"), None);
	}

	#[test]
	fn mark_all_resolved_and_merge_tool_refuse_remaining_conflict_markers() {
		let t = TempRepo::with_commit();
		t.write("b.txt", "base b\n");
		t.commit("add b");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs a\n");
		t.write("b.txt", "theirs b\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours a\n");
		t.write("b.txt", "ours b\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		// Resolve b.txt cleanly while leaving conflict markers in a.txt.
		t.write("b.txt", "resolved b\n");
		let err = execute(&t.repo, &Op::MarkAllResolved).unwrap_err();
		assert!(matches!(err, GitError::Invalid(_)), "expected Invalid error, got {err:?}");
		assert!(err.to_string().contains("a.txt"), "error should name file: {err}");
		// Nothing should have been staged (both a.txt and b.txt remain unmerged).
		let unmerged = t.git(&["ls-files", "-u"]);
		assert!(unmerged.contains("a.txt"), "a.txt must remain unmerged");
		assert!(unmerged.contains("b.txt"), "b.txt must remain unmerged when batch refused");

		// External merge tool that modifies a.txt but leaves conflict markers
		// must also refuse to stage it.
		#[cfg(unix)]
		{
			let tool = "sh -c 'printf \"partial\\n<<<<<<< HEAD\\nstill conflicted\\n>>>>>>> \
			            side\\n\" > \"$1\"' _ $MERGED";
			let err = launch_external_merge_tool(&t.repo, "a.txt", tool, false).unwrap_err();
			assert!(matches!(err, GitError::Invalid(_)), "expected Invalid error, got {err:?}");
			assert!(err.to_string().contains("a.txt"), "error should name file: {err}");
			assert!(
				t.git(&["ls-files", "-u"]).contains("a.txt"),
				"a.txt must remain unmerged after partial merge tool save"
			);
		}

		// Once markers are removed, MarkAllResolved stages everything cleanly.
		t.write("a.txt", "resolved a\n");
		t.exec(Op::MarkAllResolved);
		assert!(t.git(&["ls-files", "-u"]).trim().is_empty());
	}

	#[test]
	fn merge_into_conflict_commit_and_abort_restore_auto_stash() {
		let mut t = TempRepo::with_commit();
		t.repo.config.auto_stash = true;
		t.write("a.txt", "base\n");
		t.commit("base");
		t.git(&["switch", "-q", "-c", "feature"]);
		t.write("a.txt", "feature\n");
		t.commit("feature change");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "main\n");
		t.commit("main change");

		// Start from `feature`, dirty an unrelated file, and MergeInto `main`
		// so HEAD switches from `feature` -> `main` before the merge conflicts.
		t.git(&["switch", "-q", "feature"]);
		t.write("wip.txt", "keep across merge_into\n");
		let err = execute(&t.repo, &Op::MergeInto {
			source: String::from("feature"),
			target: String::from("main"),
		})
		.unwrap_err();
		assert!(err.to_string().contains("stash@{0}"), "expected auto-stash note: {err}");
		assert_eq!(in_progress(&t.repo).unwrap(), Some(OperationKind::Merge));

		// Resolve conflict and finish merge via Op::Commit: auto-stash must
		// restore.
		t.write("a.txt", "resolved\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		t.exec(Op::Commit {
			summary:   String::from("merge feature into main"),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		});
		assert_eq!(t.read("wip.txt").unwrap(), "keep across merge_into\n");
		assert!(t.git(&["stash", "list"]).trim().is_empty());
	}

	#[test]
	fn interactive_rebase_rejects_stale_expected_head_without_mutating_or_stashing() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.write("f1.txt", "one\n");
		let c1 = t.commit("commit one");
		t.write("f2.txt", "two\n");
		let c2 = t.commit("commit two");
		let current_head = t.head();
		t.write("a.txt", "dirty worktree\n");

		let err = execute(&t.repo, &Op::InteractiveRebase {
			base:          Some(base),
			steps:         vec![RebasePlanStep::pick(c1), RebasePlanStep::drop_step(c2)],
			auto_stash:    true,
			expected_head: Some("0".repeat(40)),
		})
		.unwrap_err();
		assert!(matches!(err, GitError::Invalid(_)), "expected Invalid, got {err:?}");
		assert_eq!(t.head(), current_head);
		assert!(t.git(&["stash", "list"]).trim().is_empty(), "must not stash on stale HEAD");
		assert_eq!(t.read("a.txt").as_deref(), Some("dirty worktree\n"));
	}

	#[test]
	fn interactive_rebase_drop_succeeds_with_missing_commits_check_error() {
		let t = TempRepo::with_commit();
		let base = t.head();
		t.write("f1.txt", "one\n");
		let c1 = t.commit("commit one");
		t.write("f2.txt", "two\n");
		let c2 = t.commit("commit two");
		t.git(&["config", "rebase.missingCommitsCheck", "error"]);

		let outcome = t.exec(Op::InteractiveRebase {
			base:          Some(base.clone()),
			steps:         vec![RebasePlanStep::drop_step(c1), RebasePlanStep::pick(c2)],
			auto_stash:    false,
			expected_head: Some(t.head()),
		});
		assert!(outcome.record.is_some());
		assert_eq!(t.read("f1.txt"), None);
		assert_eq!(t.read("f2.txt").as_deref(), Some("two\n"));
		let subjects: Vec<String> = t
			.git(&["log", "--reverse", "--format=%s", &format!("{base}..HEAD")])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["commit two"]);
	}

	#[test]
	fn interactive_cherry_pick_allows_empty_and_already_applied_commits() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "topic"]);
		t.git(&["commit", "--allow-empty", "-m", "empty topic commit"]);
		let empty_oid = t.head();
		t.write("shared.txt", "same\n");
		let dup_oid = t.commit("shared change");
		t.write("tail.txt", "tail\n");
		let tail_oid = t.commit("tail change");

		t.git(&["switch", "-q", "main"]);
		t.write("shared.txt", "same\n");
		t.commit("already on main");

		let outcome = t.exec(Op::InteractiveCherryPick {
			steps: vec![
				RebasePlanStep::pick(empty_oid),
				RebasePlanStep::pick(dup_oid),
				RebasePlanStep::pick(tail_oid),
			],
		});
		assert!(outcome.record.is_some());
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_cp_seq(&t.repo.git_dir().unwrap()).is_none());
		assert_eq!(t.read("tail.txt").as_deref(), Some("tail\n"));
		let subjects: Vec<String> = t
			.git(&["log", "-3", "--format=%s"])
			.lines()
			.map(str::to_owned)
			.collect();
		assert_eq!(subjects, vec!["tail change", "shared change", "empty topic commit"]);
	}

	#[test]
	fn interactive_cherry_pick_rejects_merge_commit_without_mutating_head() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("side.txt", "side\n");
		let side_oid = t.commit("side commit");
		t.git(&["switch", "-q", "main"]);
		t.write("main.txt", "main\n");
		let main_oid = t.commit("main commit");
		t.git(&["merge", "--no-ff", "--no-edit", "side"]);
		let merge_oid = t.head();

		t.git(&["switch", "-q", "-c", "dest", &main_oid]);
		let orig_head = t.head();
		let err = execute(&t.repo, &Op::InteractiveCherryPick {
			steps: vec![RebasePlanStep::pick(side_oid), RebasePlanStep::pick(merge_oid)],
		})
		.unwrap_err();
		assert!(matches!(err, GitError::Invalid(_)), "expected Invalid, got {err:?}");
		assert_eq!(t.head(), orig_head, "HEAD must not move when a merge commit is rejected");
		assert_eq!(in_progress(&t.repo).unwrap(), None);
		assert!(load_cp_seq(&t.repo.git_dir().unwrap()).is_none());
	}

	#[test]
	fn save_conflict_resolution_rejects_staged_markers_and_allows_unstaged_markers() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		let before = t.read("a.txt").expect("conflicted file");
		let tainted = b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n";

		// stage: true must reject markers before writing or staging.
		let err = execute(&t.repo, &Op::SaveConflictResolution {
			path:     String::from("a.txt"),
			content:  tainted.to_vec(),
			stage:    true,
			expected: t.stamp("a.txt"),
		})
		.unwrap_err();
		assert!(matches!(err, GitError::Invalid(_)), "expected Invalid error, got {err:?}");
		assert_eq!(t.read("a.txt").as_deref(), Some(before.as_str()));
		assert!(t.git(&["ls-files", "-u"]).contains("a.txt"));

		// stage: false writes conflict markers without staging.
		let custom_markers = b"<<<<<<< A\nours\n=======\ntheirs\n>>>>>>> B\n";
		t.exec(Op::SaveConflictResolution {
			path:     String::from("a.txt"),
			content:  custom_markers.to_vec(),
			stage:    false,
			expected: t.stamp("a.txt"),
		});
		assert_eq!(t.read("a.txt").as_deref(), Some("<<<<<<< A\nours\n=======\ntheirs\n>>>>>>> B\n"));
		assert!(t.git(&["ls-files", "-u"]).contains("a.txt"));
	}

	#[test]
	fn conflict_ops_use_literal_pathspecs_for_glob_like_filenames() {
		let t = TempRepo::with_commit();
		t.write("a[1].txt", "base bracket\n");
		t.write("a1.txt", "base plain\n");
		t.commit("add files");

		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a[1].txt", "theirs bracket\n");
		t.write("a1.txt", "theirs plain\n");
		t.commit("theirs");

		t.git(&["switch", "-q", "main"]);
		t.write("a[1].txt", "ours bracket\n");
		t.write("a1.txt", "ours plain\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());

		// save_conflict_resolution on literal `a[1].txt` must not touch `a1.txt`.
		t.exec(Op::SaveConflictResolution {
			path:     String::from("a[1].txt"),
			content:  b"resolved bracket\n".to_vec(),
			stage:    true,
			expected: t.stamp("a[1].txt"),
		});
		let unmerged = t.git(&["ls-files", "-u"]);
		assert!(!unmerged.contains("a[1].txt"), "a[1].txt should be staged");
		assert!(unmerged.contains("a1.txt"), "a1.txt must remain unmerged");

		// Re-create conflict on both and verify take_conflict_side on `a[1].txt`
		// only touches `a[1].txt` (leaving `a1.txt` untouched and unmerged).
		t.exec(Op::Abort);
		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		t.exec(Op::TakeConflictSide { path: String::from("a[1].txt"), side: ConflictSide::Ours });
		let unmerged = t.git(&["ls-files", "-u"]);
		assert!(!unmerged.contains("a[1].txt"), "a[1].txt should be staged");
		assert!(unmerged.contains("a1.txt"), "a1.txt must remain unmerged");
		assert_eq!(t.read("a[1].txt").as_deref(), Some("ours bracket\n"));
	}

	#[test]
	fn resolutions_keep_line_endings_and_refuse_a_file_edited_since() {
		let t = TempRepo::conflicting();
		t.write(".gitattributes", "*.txt eol=crlf\n");
		t.commit("attributes");
		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());
		let save = |expected| Op::SaveConflictResolution {
			path: String::from("a.txt"),
			content: b"resolved\n".to_vec(),
			stage: true,
			expected,
		};
		let opened = t.stamp("a.txt");
		t.write("a.txt", "edited elsewhere\n");
		assert!(matches!(execute(&t.repo, &save(opened)), Err(GitError::Invalid(_))));
		assert_eq!(t.read("a.txt").as_deref(), Some("edited elsewhere\n"));

		t.exec(save(t.stamp("a.txt")));
		assert_eq!(t.read("a.txt").as_deref(), Some("resolved\r\n"));
		assert_eq!(t.git(&["show", ":a.txt"]), "resolved\n");
	}

	#[test]
	fn stage_rejects_unmerged_conflict_markers_but_allows_normal_files() {
		let t = TempRepo::with_commit();
		t.git(&["switch", "-q", "-c", "side"]);
		t.write("a.txt", "theirs\n");
		t.commit("theirs");
		t.git(&["switch", "-q", "main"]);
		t.write("a.txt", "ours\n");
		t.commit("ours");

		assert!(execute(&t.repo, &Op::Merge(String::from("side"))).is_err());

		// Staging a currently unmerged path with conflict markers fails.
		let err = execute(&t.repo, &Op::Stage(vec![String::from("a.txt")])).unwrap_err();
		assert!(matches!(err, GitError::Invalid(_)), "expected Invalid error, got {err:?}");
		assert!(t.git(&["ls-files", "-u"]).contains("a.txt"));

		// Staging an unrelated non-unmerged file that contains conflict markers
		// succeeds.
		t.write("doc.md", "<<<<<<< HEAD\nexample\n=======\nother\n>>>>>>> side\n");
		t.exec(Op::Stage(vec![String::from("doc.md")]));

		// Once markers are removed from the unmerged file, Stage succeeds.
		t.write("a.txt", "clean\n");
		t.exec(Op::Stage(vec![String::from("a.txt")]));
		assert!(t.git(&["ls-files", "-u"]).trim().is_empty());
	}
}

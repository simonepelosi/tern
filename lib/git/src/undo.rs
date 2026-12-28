//! The undo journal: what an undoable [`crate::ops::Op`] changed, enough
//! to reverse it ([`undo`]) and to replay it ([`redo`]).
//!
//! | op | record | undo | redo |
//! |---|---|---|---|
//! | commit, amend, reword | `Head` soft | `reset --soft before` | `reset --soft after` |
//! | merge, fast-forward, pull, rebase, cherry-pick, revert | `Head` hard | `reset --hard before` | `reset --hard after` |
//! | reset | `Head` with its mode | `reset --<mode> before` | `reset --<mode> after` |
//! | checkout | `Checkout` | check out `previous` | check out `target` |
//! | create branch | `BranchCreate` | back to `previous`, delete the branch if it still points at `target` | recreate and check out |
//! | delete branches | `BranchDelete` | recreate each at its tip, all or none, tracking its upstream again | delete again |
//! | rename branch | `BranchRename` | rename back | rename again |

use std::fmt::Write as _;

use stencil_i18n::tr;

use crate::{
	GitError, Repo,
	model::{Record, ResetMode},
	ops::{current_branch, delete_branches, git, git_input, operand, rev, switch_to},
};

/// Reverses `record`.
///
/// # Errors
/// The git error; a branch that moved since the record refuses deletion.
pub fn undo(repo: &Repo, record: &Record) -> Result<(), GitError> {
	match record {
		Record::Head { before, mode, .. } => reset(repo, *mode, before),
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
	}
}

/// Replays `record`.
///
/// # Errors
/// The git error.
pub fn redo(repo: &Repo, record: &Record) -> Result<(), GitError> {
	match record {
		Record::Head { after, mode, .. } => reset(repo, *mode, after),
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
	}
}

/// `git reset --<mode> <to>`.
fn reset(repo: &Repo, mode: ResetMode, to: &str) -> Result<(), GitError> {
	git(repo, &["reset", "-q", &format!("--{}", mode.as_str()), operand(to)?, "--"])?;
	Ok(())
}

/// Force-deletes local branch `branch`.
fn delete(repo: &Repo, branch: &str) -> Result<(), GitError> {
	git(repo, &["branch", "-D", "--", branch])?;
	Ok(())
}

/// Renames local branch `from` to `to`.
fn rename(repo: &Repo, from: &str, to: &str) -> Result<(), GitError> {
	git(repo, &["branch", "-m", "--", operand(from)?, operand(to)?])?;
	Ok(())
}

#[cfg(test)]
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
			summary: String::from("b"),
			body:    String::new(),
			amend:   false,
			push:    false,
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
}

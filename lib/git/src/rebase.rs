//! Interactive rebase and interactive cherry-pick state machine.
//!
//! Pure data structures and state transitions for visual rebase planning:
//! modes, operations, per-step availability rules, squash-chain message
//! transitions, reword validation, visual-to-chronological reordering and
//! descendant counting for historical commit reword.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use stencil_hash::{HashMap, HashSet};

use crate::model::{Commit, Oid};

/// Two modes served by the unified interactive rebase panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RebaseMode {
	/// Interactive Cherry-Pick: pick, reword, squash, drop or reorder commits.
	CherryPick,
	/// Interactive Rebase: rewrite a branch's commits onto a base revision.
	Rebase,
}

/// The four operations the visual composer supports (`edit` and `fixup` are
/// absent; `Squash` promotes its base to `Reword` with the merged message).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RebaseOperation {
	/// Omit the commit from the replayed history.
	Drop,
	/// Replay the commit unchanged.
	Pick,
	/// Replay the commit with a custom message.
	Reword,
	/// Fold the commit into the previous non-dropped commit.
	Squash,
}

impl RebaseOperation {
	/// All four operations in selector display order.
	pub const ALL: [Self; 4] = [Self::Pick, Self::Reword, Self::Squash, Self::Drop];

	/// Wire / git-rebase-todo keyword for this operation.
	pub const fn value(self) -> &'static str {
		match self {
			Self::Drop => "drop",
			Self::Pick => "pick",
			Self::Reword => "reword",
			Self::Squash => "squash",
		}
	}

	/// Single-key shortcut for this operation.
	pub const fn shortcut(self) -> char {
		match self {
			Self::Pick => 'p',
			Self::Reword => 'r',
			Self::Squash => 's',
			Self::Drop => 'd',
		}
	}

	/// Whether this operation drops the commit.
	pub const fn is_drop(self) -> bool {
		matches!(self, Self::Drop)
	}
}

/// One commit row in the interactive rebase plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebaseStep {
	/// Full commit OID (or synthetic id for AI-proposed commits).
	pub sha:              Oid,
	/// Original full commit message (`subject` or `subject\n\nbody`).
	pub original_message: String,
	/// Custom message for a `Reword` step (or the combined message for a
	/// `Reword` base of a squash chain).
	pub message:          Option<String>,
	/// Selected operation.
	pub operation:        RebaseOperation,
	/// Author display name (for row avatars).
	#[serde(default)]
	pub author:           String,
	/// Author email address (for avatar lookup).
	#[serde(default)]
	pub email:            String,
	/// Graph lane index (0..10) for streak and avatar ring coloring.
	#[serde(default)]
	pub lane:             u8,
}

impl RebaseStep {
	/// Creates a `Pick` step with no custom message.
	pub fn new(sha: impl Into<String>, message: impl Into<String>) -> Self {
		Self {
			sha:              sha.into(),
			original_message: message.into(),
			message:          None,
			operation:        RebaseOperation::Pick,
			author:           String::new(),
			email:            String::new(),
			lane:             0,
		}
	}

	/// Creates a `Pick` step carrying author metadata for row rendering.
	pub fn with_meta(
		sha: impl Into<String>,
		message: impl Into<String>,
		author: impl Into<String>,
		email: impl Into<String>,
		lane: u8,
	) -> Self {
		Self {
			sha: sha.into(),
			original_message: message.into(),
			message: None,
			operation: RebaseOperation::Pick,
			author: author.into(),
			email: email.into(),
			lane,
		}
	}

	/// Effective full commit message rendered for this row.
	pub fn displayed_message(&self) -> &str {
		match self.operation {
			RebaseOperation::Reword => self.message.as_deref().unwrap_or(&self.original_message),
			_ => &self.original_message,
		}
	}

	/// Effective first-line summary rendered in the row.
	pub fn displayed_summary(&self) -> &str {
		self.displayed_message().lines().next().unwrap_or_default()
	}

	/// Converts this step to an executable [`RebasePlanStep`].
	pub fn to_plan_step(&self) -> RebasePlanStep {
		RebasePlanStep {
			sha:       self.sha.clone(),
			operation: self.operation,
			message:   match self.operation {
				RebaseOperation::Reword => self.message.clone(),
				_ => None,
			},
		}
	}
}

/// Minimal serializable step passed to `Op::InteractiveRebase` and
/// `Op::InteractiveCherryPick`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebasePlanStep {
	/// Full commit OID to replay.
	pub sha:       Oid,
	/// Operation to execute.
	pub operation: RebaseOperation,
	/// Replacement message when `operation` is [`RebaseOperation::Reword`].
	pub message:   Option<String>,
}

impl RebasePlanStep {
	/// Builds a `Pick` plan step.
	pub fn pick(sha: impl Into<String>) -> Self {
		Self { sha: sha.into(), operation: RebaseOperation::Pick, message: None }
	}

	/// Builds a `Reword` plan step.
	pub fn reword(sha: impl Into<String>, message: impl Into<String>) -> Self {
		Self {
			sha:       sha.into(),
			operation: RebaseOperation::Reword,
			message:   Some(message.into()),
		}
	}

	/// Builds a `Squash` plan step.
	pub fn squash(sha: impl Into<String>) -> Self {
		Self { sha: sha.into(), operation: RebaseOperation::Squash, message: None }
	}

	/// Builds a `Drop` plan step.
	pub fn drop_step(sha: impl Into<String>) -> Self {
		Self { sha: sha.into(), operation: RebaseOperation::Drop, message: None }
	}
}

/// Joins non-empty commit message parts as paragraphs, so the first one's
/// subject stays the subject.
pub fn join_commit_messages(parts: &[Option<&str>]) -> String {
	parts
		.iter()
		.flatten()
		.copied()
		.map(|s| s.trim_end_matches('\n'))
		.filter(|s| !s.is_empty())
		.collect::<Vec<_>>()
		.join("\n\n")
}

/// Splits a full commit message into `(summary, body)`.
pub fn split_commit_message(message: &str) -> (String, String) {
	let trimmed = message.trim_end_matches(['\r', '\n']);
	let mut lines = trimmed.lines();
	let summary = lines.next().unwrap_or_default().to_owned();
	let rest: Vec<&str> = lines.collect();
	let start = rest
		.iter()
		.position(|line| !line.trim().is_empty())
		.unwrap_or(rest.len());
	let body = rest[start..].join("\n");
	(summary, body)
}

/// Joins a summary and optional description into a commit message.
pub fn join_summary_body(summary: &str, body: &str) -> String {
	let summary = summary.trim();
	let body = body.trim_end();
	if body.trim().is_empty() {
		summary.to_owned()
	} else if summary.is_empty() {
		body.trim_start().to_owned()
	} else {
		format!("{summary}\n\n{body}")
	}
}

/// Finds the next (`direction = +1`) or previous (`direction = -1`) step whose
/// operation is not [`RebaseOperation::Drop`].
///
/// `steps` is chronological (index `0` = oldest/bottom, `len - 1` =
/// newest/top).
pub const fn next_non_drop_index(
	steps: &[RebaseStep],
	index: usize,
	direction: isize,
) -> Option<usize> {
	let len = steps.len();
	if len == 0 || index >= len {
		return None;
	}
	let mut cur = index as isize + direction;
	while cur >= 0 && (cur as usize) < len {
		let idx = cur as usize;
		if !steps[idx].operation.is_drop() {
			return Some(idx);
		}
		cur += direction;
	}
	None
}

/// Whether at least two steps are non-drop.
pub fn multiple_non_drops_exist(steps: &[RebaseStep]) -> bool {
	steps.iter().filter(|s| !s.operation.is_drop()).count() >= 2
}

/// Per-commit operation availability at a chronological index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OperationAvailability {
	/// Whether [`RebaseOperation::Pick`] is permitted.
	pub pick:   bool,
	/// Whether [`RebaseOperation::Reword`] is permitted.
	pub reword: bool,
	/// Whether [`RebaseOperation::Squash`] is permitted.
	pub squash: bool,
	/// Whether [`RebaseOperation::Drop`] is permitted.
	pub drop:   bool,
}

impl OperationAvailability {
	/// Whether `op` is permitted.
	pub const fn allows(self, op: RebaseOperation) -> bool {
		match op {
			RebaseOperation::Pick => self.pick,
			RebaseOperation::Reword => self.reword,
			RebaseOperation::Squash => self.squash,
			RebaseOperation::Drop => self.drop,
		}
	}
}

/// Computes per-row operation availability rules for `steps[index]`.
pub fn available_operations(steps: &[RebaseStep], index: usize) -> OperationAvailability {
	let next_newer = next_non_drop_index(steps, index, 1);
	let prev_older = next_non_drop_index(steps, index, -1);
	let current = steps.get(index).map(|s| s.operation);

	let drop = multiple_non_drops_exist(steps) || current == Some(RebaseOperation::Drop);
	let pick = !matches!(next_newer.map(|i| steps[i].operation), Some(RebaseOperation::Squash));
	let squash = prev_older.is_some();
	OperationAvailability { pick, reword: true, squash, drop }
}

/// Reword inline popover soft character limit (`72 - len` countdown).
pub const COMMIT_MESSAGE_SOFT_LIMIT: usize = 72;

/// Remaining characters shown in the counter (`72 - summary_len`); negative
/// values trigger an orange warning and are never hard-capped.
pub const fn reword_chars_left(summary_len: usize) -> isize {
	COMMIT_MESSAGE_SOFT_LIMIT as isize - summary_len as isize
}

/// The `Update Message` button is disabled when both summary and description
/// are empty or whitespace-only.
pub fn update_message_enabled(summary: &str, description: &str) -> bool {
	!summary.trim().is_empty() || !description.trim().is_empty()
}

// ---- Row geometry ----

/// Height of one interactive rebase row (px).
pub const REBASE_ROW_HEIGHT: f32 = 32.0;
/// Pointer travel distance required before row drag-and-drop engages (px).
pub const REBASE_DRAG_DISTANCE: f32 = 20.0;

/// Maps a newest-at-top visual index to an oldest-first chronological index.
pub const fn visual_to_chronological(visual_index: usize, len: usize) -> usize {
	len.saturating_sub(1).saturating_sub(visual_index)
}

/// Maps an oldest-first chronological index to a newest-at-top visual index.
pub const fn chronological_to_visual(chron_index: usize, len: usize) -> usize {
	len.saturating_sub(1).saturating_sub(chron_index)
}

/// Resets the squash/reword chain around `steps[idx]` in place.
///
/// Walks forward across consecutive non-drop `Squash` commits and then
/// backward accumulating original messages oldest-first onto the chain's
/// `Reword` base step.
pub fn reset_reword_or_squash_chain(steps: &mut [RebaseStep], idx: usize) {
	if steps.is_empty() || idx >= steps.len() {
		return;
	}
	let mut cur = idx;
	if steps[cur].operation.is_drop() {
		match next_non_drop_index(steps, cur, -1) {
			Some(prev) => cur = prev,
			None => return,
		}
	}
	// Walk forward across consecutive non-drop squash steps.
	let mut newest = cur;
	while let Some(next) = next_non_drop_index(steps, newest, 1) {
		if steps[next].operation == RebaseOperation::Squash {
			newest = next;
		} else {
			break;
		}
	}
	// Walk backward accumulating messages until the chain's base reword step.
	// Stop at a `Reword` base and only continue backward across `Squash` steps,
	// so a preceding unrelated `Reword` commit's custom message is never
	// clobbered.
	let mut msg: Option<String> = None;
	let mut i = newest;
	loop {
		let original = steps[i].original_message.clone();
		msg = Some(match msg {
			None => original,
			Some(m) => join_commit_messages(&[Some(original.as_str()), Some(m.as_str())]),
		});
		if steps[i].operation == RebaseOperation::Reword {
			steps[i].message = msg;
			return;
		}
		if steps[i].operation != RebaseOperation::Squash {
			return;
		}
		match next_non_drop_index(steps, i, -1) {
			Some(prev) => i = prev,
			None => return,
		}
	}
}

/// Turns `steps[idx]` (a `Pick`, or a `Reword` with any chain above it) into a
/// `Squash` of the chain ending at `prev`, appending its message to the chain's
/// so that a message typed for either stays.
fn fold_into_chain(steps: &mut [RebaseStep], prev: usize, idx: usize) {
	let mut base = prev;
	while steps[base].operation == RebaseOperation::Squash
		&& let Some(older) = next_non_drop_index(steps, base, -1)
	{
		base = older;
	}
	let message = join_commit_messages(&[
		Some(steps[base].displayed_message()),
		Some(steps[idx].displayed_message()),
	]);
	steps[base].operation = RebaseOperation::Reword;
	steps[base].message = Some(message);
	steps[idx].operation = RebaseOperation::Squash;
}

/// Pure operation change with squash-chain side effects.
///
/// Returns `Err("INVALID_INTERACTIVE_REBASE_STEPS")` when a validation guard
/// rejects the transition.
pub fn change_step_operation(
	steps: &mut [RebaseStep],
	idx: usize,
	new_type: RebaseOperation,
) -> Result<(), &'static str> {
	if idx >= steps.len() {
		return Err("INVALID_INTERACTIVE_REBASE_STEPS");
	}
	let old_type = steps[idx].operation;
	if old_type == new_type {
		return Ok(());
	}
	let next_non_drop = next_non_drop_index(steps, idx, 1);
	let prev_non_drop = next_non_drop_index(steps, idx, -1);
	let next_non_drop_type = next_non_drop.map(|i| steps[i].operation);
	let prev_non_drop_type = prev_non_drop.map(|i| steps[i].operation);

	match new_type {
		RebaseOperation::Squash => {
			if prev_non_drop.is_none() {
				return Err("INVALID_INTERACTIVE_REBASE_STEPS");
			}
		},
		RebaseOperation::Pick => {
			if next_non_drop_type == Some(RebaseOperation::Squash) {
				return Err("INVALID_INTERACTIVE_REBASE_STEPS");
			}
		},
		RebaseOperation::Drop => {
			let remaining = steps
				.iter()
				.enumerate()
				.filter(|(i, s)| *i != idx && !s.operation.is_drop())
				.count();
			if remaining == 0 {
				return Err("INVALID_INTERACTIVE_REBASE_STEPS");
			}
		},
		RebaseOperation::Reword => {},
	}

	match new_type {
		RebaseOperation::Reword => {
			steps[idx].operation = RebaseOperation::Reword;
			reset_reword_or_squash_chain(steps, idx);
			if (old_type == RebaseOperation::Squash
				|| (old_type == RebaseOperation::Drop
					&& next_non_drop_type == Some(RebaseOperation::Squash)))
				&& let Some(prev) = prev_non_drop_index_before(steps, idx)
			{
				reset_reword_or_squash_chain(steps, prev);
			}
		},
		RebaseOperation::Squash => {
			let prev = prev_non_drop.ok_or("INVALID_INTERACTIVE_REBASE_STEPS")?;
			if !old_type.is_drop() {
				fold_into_chain(steps, prev, idx);
				return Ok(());
			}
			if prev_non_drop_type == Some(RebaseOperation::Pick) {
				steps[prev].operation = RebaseOperation::Reword;
				steps[prev].message = Some(steps[prev].original_message.clone());
			}
			steps[idx].operation = RebaseOperation::Squash;
			reset_reword_or_squash_chain(steps, prev);
		},
		RebaseOperation::Pick => {
			steps[idx].operation = RebaseOperation::Pick;
			if old_type == RebaseOperation::Squash
				&& matches!(prev_non_drop_type, Some(RebaseOperation::Squash | RebaseOperation::Reword))
				&& let Some(prev) = prev_non_drop
			{
				reset_reword_or_squash_chain(steps, prev);
			}
		},
		RebaseOperation::Drop => {
			steps[idx].operation = RebaseOperation::Drop;
			if old_type == RebaseOperation::Reword
				&& next_non_drop_type == Some(RebaseOperation::Squash)
			{
				if let Some(next) = next_non_drop {
					let following_is_squash = next_non_drop_index(steps, next, 1)
						.map(|i| steps[i].operation)
						== Some(RebaseOperation::Squash);
					if prev_non_drop.is_none() {
						steps[next].operation = if following_is_squash {
							RebaseOperation::Reword
						} else {
							RebaseOperation::Pick
						};
						if following_is_squash {
							reset_reword_or_squash_chain(steps, next);
						}
					} else if let Some(prev) = prev_non_drop {
						if prev_non_drop_type == Some(RebaseOperation::Pick) {
							steps[prev].operation = RebaseOperation::Reword;
						}
						reset_reword_or_squash_chain(steps, prev);
					}
				}
			} else if old_type == RebaseOperation::Squash
				&& let Some(prev) = prev_non_drop
			{
				reset_reword_or_squash_chain(steps, prev);
			}
		},
	}
	Ok(())
}

/// Moves a step from `visual_old_index` to `visual_new_index` while preserving
/// squash-chain invariants and standalone custom reword messages.
pub fn move_step_with_chains(
	steps: &mut Vec<RebaseStep>,
	visual_old_index: usize,
	visual_new_index: usize,
) {
	let len = steps.len();
	if len <= 1
		|| visual_old_index >= len
		|| visual_new_index >= len
		|| visual_old_index == visual_new_index
	{
		return;
	}
	let old_chron = visual_to_chronological(visual_old_index, len);
	let new_chron = visual_to_chronological(visual_new_index, len);
	let old_op = steps[old_chron].operation;
	let old_custom_msg = steps[old_chron].message.clone();

	// Fast path: moving a drop or crossing only drop commits (including the
	// destination slot) alters no chains.
	let crosses_only_drops = (old_chron.min(new_chron)..=old_chron.max(new_chron))
		.filter(|&i| i != old_chron)
		.all(|i| steps[i].operation.is_drop());
	if old_op.is_drop() || crosses_only_drops {
		let item = steps.remove(old_chron);
		steps.insert(new_chron.min(steps.len()), item);
		return;
	}

	let old_next_is_squash = next_non_drop_index(steps, old_chron, 1).map(|i| steps[i].operation)
		== Some(RebaseOperation::Squash);

	// Detach from the old position by temporarily marking as Drop (which
	// cleanly reattaches or promotes any orphaned squash commits).
	if multiple_non_drops_exist(steps) {
		let _ = change_step_operation(steps, old_chron, RebaseOperation::Drop);
	}

	let item = steps.remove(old_chron);
	let insert_at = new_chron.min(steps.len());
	steps.insert(insert_at, item);

	let new_next_is_squash = next_non_drop_index(steps, insert_at, 1).map(|i| steps[i].operation)
		== Some(RebaseOperation::Squash);
	let new_prev = next_non_drop_index(steps, insert_at, -1);

	let target_op = match old_op {
		RebaseOperation::Pick if new_next_is_squash => RebaseOperation::Reword,
		RebaseOperation::Squash if new_prev.is_none() => {
			if new_next_is_squash {
				RebaseOperation::Reword
			} else {
				RebaseOperation::Pick
			}
		},
		other => other,
	};

	let _ = change_step_operation(steps, insert_at, target_op);

	// Preserve standalone custom reword message when not part of a squash chain.
	if old_op == RebaseOperation::Reword
		&& target_op == RebaseOperation::Reword
		&& !old_next_is_squash
		&& !new_next_is_squash
		&& let Some(custom) = old_custom_msg
	{
		steps[insert_at].message = Some(custom);
	}

	if new_next_is_squash
		&& let Some(prev) = new_prev
		&& matches!(steps[prev].operation, RebaseOperation::Reword | RebaseOperation::Squash)
	{
		reset_reword_or_squash_chain(steps, prev);
	}
}

const fn prev_non_drop_index_before(steps: &[RebaseStep], idx: usize) -> Option<usize> {
	next_non_drop_index(steps, idx, -1)
}

/// Strips all [`RebaseOperation::Drop`] steps to produce the executable plan.
pub fn final_rebase_plan(steps: &[RebaseStep]) -> Vec<&RebaseStep> {
	steps.iter().filter(|s| !s.operation.is_drop()).collect()
}

/// Counts how many commits in `commits` are strictly after `target` on the
/// ancestry path from `head` down to `target`.
///
/// Returns `Some(0)` when `target == head`, `Some(n)` when `target` is a
/// strict ancestor of `head` with `n` commits above it that would be rebased,
/// or `None` when `target` is not reachable from `head` within `commits`.
pub fn descendants_of(commits: &[Commit], head: &str, target: &str) -> Option<usize> {
	if head == target {
		return Some(0);
	}
	let by_id: HashMap<&str, &Commit> = commits.iter().map(|c| (c.id.as_str(), c)).collect();
	if !by_id.contains_key(head) {
		return None;
	}
	// Collect commits reachable from `head` within `by_id`, stopping at
	// `target`.
	let mut visited: HashSet<&str> = HashSet::default();
	let mut queue: VecDeque<&str> = VecDeque::new();
	let mut found = false;
	visited.insert(head);
	queue.push_back(head);
	while let Some(id) = queue.pop_front() {
		if let Some(commit) = by_id.get(id) {
			for parent in &commit.parents {
				let p = parent.as_str();
				if p == target {
					found = true;
					continue;
				}
				if by_id.contains_key(p) && visited.insert(p) {
					queue.push_back(p);
				}
			}
		}
	}
	if !found {
		return None;
	}
	// Walk ancestors of `target` within `visited` so commits on side branches
	// unrelated to `target` are not miscounted without walking history past
	// `visited` down to the root commit.
	let mut target_ancestors: HashSet<&str> = HashSet::default();
	let mut tq: VecDeque<&str> = VecDeque::new();
	target_ancestors.insert(target);
	tq.push_back(target);
	while let Some(id) = tq.pop_front() {
		if let Some(commit) = by_id.get(id) {
			for parent in &commit.parents {
				let p = parent.as_str();
				if visited.contains(p) && target_ancestors.insert(p) {
					tq.push_back(p);
				}
			}
		}
	}
	Some(
		visited
			.into_iter()
			.filter(|id| !target_ancestors.contains(id))
			.count(),
	)
}

/// Returns the number of descendant commits above `target` on `head`'s history.
///
/// Returns `Some` only when `target` is eligible for single-commit reword:
/// either `target == head` (amended in place), or `target` has at most one
/// parent and no descendant strictly above `target` on `head`'s ancestry path
/// is a merge commit.
pub fn reword_descendants(commits: &[Commit], head: &str, target: &str) -> Option<usize> {
	if head == target {
		return Some(0);
	}
	let by_id: HashMap<&str, &Commit> = commits.iter().map(|c| (c.id.as_str(), c)).collect();
	if by_id.get(target)?.parents.len() > 1 {
		return None;
	}
	let mut visited: HashSet<&str> = HashSet::default();
	let mut queue: VecDeque<&str> = VecDeque::new();
	let mut found = false;
	visited.insert(head);
	queue.push_back(head);
	while let Some(id) = queue.pop_front() {
		if id == target {
			found = true;
			continue;
		}
		if let Some(commit) = by_id.get(id) {
			for parent in &commit.parents {
				let p = parent.as_str();
				if visited.insert(p) {
					queue.push_back(p);
				}
			}
		}
	}
	if !found {
		return None;
	}
	let mut target_ancestors: HashSet<&str> = HashSet::default();
	let mut tq: VecDeque<&str> = VecDeque::new();
	target_ancestors.insert(target);
	tq.push_back(target);
	while let Some(id) = tq.pop_front() {
		if let Some(commit) = by_id.get(id) {
			for parent in &commit.parents {
				let p = parent.as_str();
				if visited.contains(p) && target_ancestors.insert(p) {
					tq.push_back(p);
				}
			}
		}
	}
	let mut count = 0usize;
	for id in visited {
		if target_ancestors.contains(id) {
			continue;
		}
		if by_id.get(id).is_some_and(|c| c.parents.len() > 1) {
			return None;
		}
		count += 1;
	}
	Some(count)
}

/// Active interactive rebase or cherry-pick session owned by
/// [`crate::repo::RepoSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RebaseSession {
	/// Monotonic identifier distinguishing replaced sessions.
	pub session_id:     u64,
	/// Active panel mode.
	pub mode:           RebaseMode,
	/// Base commit OID or ref (`""` for root rebase).
	pub base:           String,
	/// `HEAD` OID captured when starting a [`RebaseMode::Rebase`] session.
	pub head_oid:       Option<Oid>,
	/// Checked-out branch name when on a branch (for header branch chip).
	pub head_branch:    Option<String>,
	/// Display label for `base` (branch name or short SHA).
	pub base_label:     String,
	/// Lane color index for the head branch chip.
	pub head_lane:      u8,
	/// Lane color index for the base branch chip.
	pub base_lane:      u8,
	/// Current plan steps (oldest-first chronological storage).
	pub steps:          Vec<RebaseStep>,
	/// Snapshot of initial steps for the `Reset` button.
	pub original_steps: Vec<RebaseStep>,
	/// Currently selected commit SHA (synced with right Commit Detail panel).
	pub selected_sha:   Option<Oid>,
	/// Commit SHA currently open in the inline Reword popover, if any.
	pub rewording_sha:  Option<Oid>,
	/// Live summary draft in the inline Reword popover.
	pub reword_summary: String,
	/// Live description draft in the inline Reword popover.
	pub reword_body:    String,
	/// Bumped whenever the inline Reword popover opens with a fresh draft.
	pub reword_stamp:   u64,
	/// Stash dirty working-tree changes before rebase and pop afterwards.
	pub auto_stash:     bool,
	/// True while enumerating commits for the rebase or cherry-pick plan.
	pub loading:        bool,
	/// Monotonic revision counter for UI memoization.
	pub version:        u64,
}

impl RebaseSession {
	/// Creates a new loading session for `mode`.
	#[expect(clippy::too_many_arguments, reason = "explicit session construction fields")]
	pub const fn new_loading(
		session_id: u64,
		mode: RebaseMode,
		base: String,
		head_oid: Option<Oid>,
		head_branch: Option<String>,
		base_label: String,
		head_lane: u8,
		base_lane: u8,
		auto_stash: bool,
	) -> Self {
		Self {
			session_id,
			mode,
			base,
			head_oid,
			head_branch,
			base_label,
			head_lane,
			base_lane,
			steps: Vec::new(),
			original_steps: Vec::new(),
			selected_sha: None,
			rewording_sha: None,
			reword_summary: String::new(),
			reword_body: String::new(),
			reword_stamp: 0,
			auto_stash,
			loading: true,
			version: 1,
		}
	}

	/// Hydrates loaded chronological steps, auto-selecting the oldest commit.
	pub fn set_steps(&mut self, steps: Vec<RebaseStep>) {
		self.selected_sha = steps.first().map(|s| s.sha.clone());
		self.original_steps.clone_from(&steps);
		self.steps = steps;
		self.loading = false;
		self.rewording_sha = None;
		self.version += 1;
	}

	/// Restores steps to `original_steps` and clears any open reword popover.
	pub fn reset(&mut self) {
		self.steps = self.original_steps.clone();
		self.rewording_sha = None;
		if let Some(first) = self.steps.first() {
			self.selected_sha = Some(first.sha.clone());
		}
		self.version += 1;
	}

	/// Whether steps differ from `original_steps`.
	pub fn is_modified(&self) -> bool {
		self.steps != self.original_steps
	}

	/// Chronological index of `selected_sha`.
	pub fn selected_index(&self) -> Option<usize> {
		let sha = self.selected_sha.as_deref()?;
		self.steps.iter().position(|s| s.sha == sha)
	}

	/// Selects `sha` if present in `steps`.
	pub fn select_sha(&mut self, sha: &str) -> bool {
		if self.steps.iter().any(|s| s.sha == sha) {
			self.selected_sha = Some(sha.to_owned());
			self.version += 1;
			true
		} else {
			false
		}
	}

	/// Steps selection visually down (`delta > 0`, older) or up (`delta < 0`,
	/// newer), returning the newly selected SHA.
	pub fn step_selection(&mut self, visual_delta: isize) -> Option<Oid> {
		let len = self.steps.len();
		if len == 0 {
			return None;
		}
		let cur_vis = self
			.selected_index()
			.map_or(0, |chron| chronological_to_visual(chron, len));
		let next_vis = (cur_vis as isize + visual_delta).clamp(0, len as isize - 1) as usize;
		let next_chron = visual_to_chronological(next_vis, len);
		let sha = self.steps[next_chron].sha.clone();
		self.selected_sha = Some(sha.clone());
		self.version += 1;
		Some(sha)
	}

	/// Changes the operation at chronological `idx`.
	pub fn change_operation(&mut self, idx: usize, op: RebaseOperation) -> Result<(), &'static str> {
		change_step_operation(&mut self.steps, idx, op)?;
		if op == RebaseOperation::Reword {
			self.open_reword_at(idx);
		} else {
			self.rewording_sha = None;
		}
		self.version += 1;
		Ok(())
	}

	/// Opens the inline reword popover for chronological `idx`.
	pub fn open_reword_at(&mut self, idx: usize) {
		let Some(step) = self.steps.get(idx) else {
			return;
		};
		let (summary, body) = split_commit_message(step.displayed_message());
		self.selected_sha = Some(step.sha.clone());
		self.rewording_sha = Some(step.sha.clone());
		self.reword_summary = summary;
		self.reword_body = body;
		self.reword_stamp += 1;
		self.version += 1;
	}

	/// Cancels the inline reword popover without reverting step operation.
	pub fn cancel_reword(&mut self) {
		if self.rewording_sha.take().is_some() {
			self.version += 1;
		}
	}

	/// Confirms the inline reword popover if enabled.
	pub fn confirm_reword(&mut self) -> bool {
		if !update_message_enabled(&self.reword_summary, &self.reword_body) {
			return false;
		}
		let Some(sha) = self.rewording_sha.take() else {
			return false;
		};
		if let Some(step) = self.steps.iter_mut().find(|s| s.sha == sha) {
			step.operation = RebaseOperation::Reword;
			step.message = Some(join_summary_body(&self.reword_summary, &self.reword_body));
		}
		self.version += 1;
		true
	}

	/// Reorders steps using visual indices (newest-at-top).
	pub fn move_visual(&mut self, visual_old: usize, visual_new: usize) {
		if visual_old == visual_new {
			return;
		}
		self.rewording_sha = None;
		move_step_with_chains(&mut self.steps, visual_old, visual_new);
		self.version += 1;
	}

	/// Moves the selected commit visually upward (toward newer commits).
	pub fn move_selected_up(&mut self) -> bool {
		let len = self.steps.len();
		let Some(chron) = self.selected_index() else {
			return false;
		};
		let vis = chronological_to_visual(chron, len);
		if vis == 0 {
			return false;
		}
		self.move_visual(vis, vis - 1);
		true
	}

	/// Moves the selected commit visually downward (toward older commits).
	pub fn move_selected_down(&mut self) -> bool {
		let len = self.steps.len();
		let Some(chron) = self.selected_index() else {
			return false;
		};
		let vis = chronological_to_visual(chron, len);
		if vis + 1 >= len {
			return false;
		}
		self.move_visual(vis, vis + 1);
		true
	}

	/// The plan to run, `Drop` steps included: a commit the plan does not name
	/// is refused, not dropped.
	pub fn plan_steps(&self) -> Vec<RebasePlanStep> {
		self.steps.iter().map(RebaseStep::to_plan_step).collect()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn plan(ops: &[RebaseOperation]) -> Vec<RebaseStep> {
		ops.iter()
			.enumerate()
			.map(|(i, &op)| {
				let mut s = RebaseStep::new(format!("sha{i}"), format!("msg{i}"));
				s.operation = op;
				s
			})
			.collect()
	}

	fn commit(id: &str, parents: &[&str]) -> Commit {
		Commit {
			id:         id.to_owned(),
			parents:    parents.iter().map(|&p| p.to_owned()).collect(),
			author:     String::new(),
			email:      String::new(),
			time:       0,
			subject:    String::new(),
			summary:    String::new(),
			refs:       Vec::new(),
			local:      true,
			signature:  None,
			co_authors: Vec::new(),
		}
	}

	#[test]
	fn an_empty_message_cannot_be_confirmed() {
		assert_eq!(reword_chars_left(80), -8);
		assert!(update_message_enabled("", "desc"));
		assert!(!update_message_enabled("   \t", " \n "));
		assert!(update_message_enabled("  ok  ", ""));
	}

	#[test]
	fn availability_rules() {
		// [pick, pick, pick]
		let steps = plan(&[RebaseOperation::Pick, RebaseOperation::Pick, RebaseOperation::Pick]);
		// Oldest cannot squash; middle/newest can. Any row can drop because 3
		// non-drops exist.
		assert!(!available_operations(&steps, 0).squash);
		assert!(available_operations(&steps, 1).squash);
		assert!(available_operations(&steps, 2).squash);
		assert!(available_operations(&steps, 0).drop);

		// A commit below a squash must stay reword (pick disabled).
		let steps = plan(&[
			RebaseOperation::Pick,
			RebaseOperation::Squash,
			RebaseOperation::Drop,
			RebaseOperation::Pick,
		]);
		assert!(!available_operations(&steps, 0).pick);
		assert!(available_operations(&steps, 1).reword);

		// If only one non-drop remains, drop is disabled for non-drop rows but
		// enabled for an already-dropped row.
		let steps = plan(&[RebaseOperation::Drop, RebaseOperation::Pick, RebaseOperation::Drop]);
		assert!(!available_operations(&steps, 1).drop);
		assert!(available_operations(&steps, 0).drop);
	}

	#[test]
	fn squash_promotes_base_to_reword_and_merges_messages() {
		let mut steps = plan(&[RebaseOperation::Pick, RebaseOperation::Pick, RebaseOperation::Pick]);
		change_step_operation(&mut steps, 2, RebaseOperation::Squash).unwrap();
		change_step_operation(&mut steps, 1, RebaseOperation::Squash).unwrap();
		assert_eq!(steps[0].operation, RebaseOperation::Reword);
		assert_eq!(steps[1].operation, RebaseOperation::Squash);
		assert_eq!(steps[2].operation, RebaseOperation::Squash);
		// Base message is joined oldest-first (msg0, msg1, msg2).
		assert_eq!(steps[0].message.as_deref(), Some("msg0\n\nmsg1\n\nmsg2"));
	}

	/// Squashing into (or from) a reworded commit keeps the typed messages.
	#[test]
	fn squash_keeps_typed_messages() {
		let mut steps = plan(&[RebaseOperation::Pick, RebaseOperation::Pick, RebaseOperation::Pick]);
		for (i, text) in [(0, "typed 0"), (2, "typed 2")] {
			change_step_operation(&mut steps, i, RebaseOperation::Reword).unwrap();
			steps[i].message = Some(String::from(text));
		}
		change_step_operation(&mut steps, 1, RebaseOperation::Squash).unwrap();
		change_step_operation(&mut steps, 2, RebaseOperation::Squash).unwrap();
		assert_eq!(steps[0].message.as_deref(), Some("typed 0\n\nmsg1\n\ntyped 2"));
	}

	#[test]
	fn changing_oldest_to_squash_is_rejected() {
		let mut steps = plan(&[RebaseOperation::Pick, RebaseOperation::Pick]);
		assert_eq!(
			change_step_operation(&mut steps, 0, RebaseOperation::Squash),
			Err("INVALID_INTERACTIVE_REBASE_STEPS")
		);
	}

	#[test]
	fn cannot_drop_every_commit() {
		let mut steps = plan(&[RebaseOperation::Pick, RebaseOperation::Drop]);
		assert_eq!(
			change_step_operation(&mut steps, 0, RebaseOperation::Drop),
			Err("INVALID_INTERACTIVE_REBASE_STEPS")
		);
	}

	#[test]
	fn cannot_pick_below_a_squash() {
		let mut steps = plan(&[RebaseOperation::Reword, RebaseOperation::Squash]);
		assert_eq!(
			change_step_operation(&mut steps, 0, RebaseOperation::Pick),
			Err("INVALID_INTERACTIVE_REBASE_STEPS")
		);
	}

	#[test]
	fn visual_and_chronological_indices_are_reversed() {
		assert_eq!(visual_to_chronological(0, 5), 4);
		assert_eq!(visual_to_chronological(4, 5), 0);
		assert_eq!(chronological_to_visual(0, 5), 4);
	}

	#[test]
	fn start_strips_drop_steps() {
		let steps = plan(&[RebaseOperation::Pick, RebaseOperation::Drop, RebaseOperation::Reword]);
		let final_plan = final_rebase_plan(&steps);
		assert_eq!(final_plan.len(), 2);
		assert!(final_plan.iter().all(|s| !s.operation.is_drop()));
		assert_eq!(join_commit_messages(&[Some("a\n"), None, Some(""), Some("b")]), "a\n\nb");
	}

	#[test]
	fn move_with_chains_demotes_squash_moved_to_bottom_and_preserves_custom_reword() {
		let mut steps = plan(&[RebaseOperation::Pick, RebaseOperation::Pick, RebaseOperation::Pick]);
		change_step_operation(&mut steps, 1, RebaseOperation::Squash).unwrap();
		// Chronological: [Reword(sha0, "msg0\n\nmsg1"), Squash(sha1), Pick(sha2)]
		// Visual: [0: sha2, 1: sha1, 2: sha0]
		// Move sha1 (visual 1) to bottom (visual 2): becomes oldest so demotes to
		// Pick.
		move_step_with_chains(&mut steps, 1, 2);
		assert_eq!(steps[0].sha, "sha1");
		assert_eq!(steps[0].operation, RebaseOperation::Pick);

		// Custom reword message survives a standalone move.
		let mut standalone = plan(&[RebaseOperation::Pick, RebaseOperation::Pick]);
		change_step_operation(&mut standalone, 1, RebaseOperation::Reword).unwrap();
		standalone[1].message = Some(String::from("custom subject"));
		move_step_with_chains(&mut standalone, 0, 1);
		assert_eq!(standalone[0].sha, "sha1");
		assert_eq!(standalone[0].operation, RebaseOperation::Reword);
		assert_eq!(standalone[0].message.as_deref(), Some("custom subject"));
	}

	#[test]
	fn descendants_of_counts_commits_above_target() {
		let commits = vec![
			commit("c3", &["c2"]),
			commit("c2", &["c1"]),
			commit("c1", &["c0"]),
			commit("c0", &[]),
			commit("other", &["c0"]),
		];
		assert_eq!(descendants_of(&commits, "c3", "c3"), Some(0));
		assert_eq!(descendants_of(&commits, "c3", "c2"), Some(1));
		assert_eq!(descendants_of(&commits, "c3", "c0"), Some(3));
		assert_eq!(descendants_of(&commits, "c3", "other"), None);

		// Truncated history: parent OIDs absent from `commits` must not be
		// counted as descendants above `target`.
		let truncated = vec![
			commit("m", &["c1", "side"]),
			commit("c1", &["c0"]),
			commit("side", &["missing_side_parent"]),
			commit("c0", &["missing_root"]),
		];
		assert_eq!(descendants_of(&truncated, "m", "c0"), Some(3));
		assert_eq!(descendants_of(&truncated, "missing_head", "c0"), None);
	}

	#[test]
	fn session_lifecycle_auto_selects_oldest_rewords_and_resets() {
		let mut session = RebaseSession::new_loading(
			1,
			RebaseMode::Rebase,
			String::from("main"),
			Some(String::from("sha1")),
			Some(String::from("feat")),
			String::from("main"),
			1,
			0,
			false,
		);
		session.set_steps(plan(&[RebaseOperation::Pick, RebaseOperation::Pick]));
		assert_eq!(session.selected_sha.as_deref(), Some("sha0"));
		assert!(!session.loading);

		session
			.change_operation(0, RebaseOperation::Reword)
			.unwrap();
		assert_eq!(session.rewording_sha.as_deref(), Some("sha0"));
		session.reword_summary = String::from("refined subject");
		session.reword_body = String::from("details here");
		assert!(session.confirm_reword());
		assert_eq!(session.steps[0].displayed_summary(), "refined subject");
		assert_eq!(session.steps[0].displayed_message(), "refined subject\n\ndetails here");
		assert!(session.is_modified());

		session.reset();
		assert!(!session.is_modified());
		assert_eq!(session.steps[0].operation, RebaseOperation::Pick);
	}

	#[test]
	fn reopening_reword_preserves_custom_message() {
		let mut session = RebaseSession::new_loading(
			2,
			RebaseMode::Rebase,
			String::from("main"),
			Some(String::from("sha1")),
			Some(String::from("feat")),
			String::from("main"),
			1,
			0,
			false,
		);
		session.set_steps(plan(&[RebaseOperation::Pick, RebaseOperation::Pick]));
		session
			.change_operation(1, RebaseOperation::Squash)
			.unwrap();
		assert_eq!(session.steps[0].operation, RebaseOperation::Reword);

		// Edit the squashed base commit's message and confirm.
		session
			.change_operation(0, RebaseOperation::Reword)
			.unwrap();
		session.reword_summary = String::from("my custom summary");
		session.reword_body = String::from("custom body line 1\ncustom body line 2");
		assert!(session.confirm_reword());
		assert_eq!(
			session.steps[0].message.as_deref(),
			Some("my custom summary\n\ncustom body line 1\ncustom body line 2")
		);

		// Re-opening Reword on the already-reworded commit must preserve the
		// user's custom text rather than resetting to original messages.
		session
			.change_operation(0, RebaseOperation::Reword)
			.unwrap();
		assert_eq!(session.rewording_sha.as_deref(), Some("sha0"));
		assert_eq!(session.reword_summary, "my custom summary");
		assert_eq!(session.reword_body, "custom body line 1\ncustom body line 2");
		assert_eq!(
			session.steps[0].message.as_deref(),
			Some("my custom summary\n\ncustom body line 1\ncustom body line 2")
		);
	}
}

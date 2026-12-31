//! 3-way merge conflict state machine, diff3 stage parser and conflict
//! metadata.
//!
//! Pure types and state transitions work on every target; reading unmerged
//! index stages (`:1:` ancestor/base, `:2:` ours/left, `:3:` theirs/right)
//! and resolving commit metadata run where git runs (`#[cfg(native)]`).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{Encoding, model::Oid};

// ---- Layout & geometry constants ----

/// Minimum height of each half of the outer vertical split pane (px).
pub const VERTICAL_SPLIT_MIN_SIZE: f32 = 200.0;
/// Initial width share of the Output pane beside the AI Merge Summary (%).
pub const BOTTOM_OUTPUT_INITIAL_SIZE_PERCENT: f32 = 60.0;
/// Images `<= 10,000,000` bytes load into the image resolver; larger/non-images
/// use binary view.
pub const MAX_IMAGE_CONFLICT_BYTES: u64 = 10_000_000;

/// Returns whether `line` starts with at least 7 repetitions of `marker`,
/// followed immediately by end-of-line (or, when `allow_label` is true, an
/// ASCII space).
pub(crate) fn is_conflict_marker_line(line: &[u8], marker: u8, allow_label: bool) -> bool {
	let count = line.iter().take_while(|&&b| b == marker).count();
	if count < 7 {
		return false;
	}
	match line.get(count) {
		None => true,
		Some(b' ') if allow_label => true,
		_ => false,
	}
}

/// Returns whether `bytes` appears to be a text file containing unresolved Git
/// conflict markers (standard 2-way, `diff3`/`zdiff3`, or custom
/// `conflict-marker-size >= 7`). Binary files (containing a NUL byte) always
/// return `false`.
#[cfg(native)]
pub(crate) fn has_conflict_markers(bytes: &[u8]) -> bool {
	if bytes.contains(&0) {
		return false;
	}
	let mut has_open = false;
	let mut has_diff3 = false;
	let mut has_sep = false;
	let mut has_close = false;
	for raw_line in bytes.split(|&b| b == b'\n') {
		let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
		if is_conflict_marker_line(line, b'<', true) {
			has_open = true;
		} else if is_conflict_marker_line(line, b'|', true) {
			has_diff3 = true;
		} else if is_conflict_marker_line(line, b'=', false) {
			has_sep = true;
		} else if is_conflict_marker_line(line, b'>', true) {
			has_close = true;
		}
		if (has_open && (has_sep || has_close || has_diff3))
			|| (has_diff3 && (has_sep || has_close))
			|| (has_sep && has_close)
		{
			return true;
		}
	}
	false
}

/// Which side to take when resolving a conflicted path in one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConflictSide {
	/// Current / `HEAD` / stage `:2:` (Left, A).
	Ours,
	/// Incoming / `MERGE_HEAD` / stage `:3:` (Right, B).
	Theirs,
	/// Common ancestor / stage `:1:`.
	Base,
	/// Remove the file from the working tree and index.
	Delete,
}

/// The three frames of the diff3 editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Diff3Side {
	/// Left (A / Current / Ours).
	Left,
	/// Right (B / Incoming / Theirs).
	Right,
	/// Bottom merged Output frame.
	Output,
}

impl Diff3Side {
	/// Compact letter badge for the pane header (`A`, `B`, or `None` for
	/// Output).
	pub const fn badge(self) -> Option<&'static str> {
		match self {
			Self::Left => Some("A"),
			Self::Right => Some("B"),
			Self::Output => None,
		}
	}

	/// Human-readable frame name.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Left => "Left",
			Self::Right => "Right",
			Self::Output => "Output",
		}
	}
}

/// A conflict line picked into the Output pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickedLine {
	/// Origin pane (`Left`, `Right`, or `Output` for manually synthesized
	/// lines).
	pub side:       Diff3Side,
	/// Zero-based index within the origin side's chunk lines.
	pub line_index: usize,
	/// Line text (without trailing line ending).
	pub content:    String,
	/// True when edited directly in Output or synthesized by AI.
	pub modified:   bool,
}

/// One conflict chunk between Left and Right, with an ordered Output selection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ConflictChunk {
	/// Stage `:2:` (ours / current) lines for this conflict region.
	pub left_lines:      Vec<String>,
	/// Stage `:3:` (theirs / incoming) lines for this conflict region.
	pub right_lines:     Vec<String>,
	/// Stage `:1:` (ancestor / base) lines for this conflict region.
	pub ancestor_lines:  Vec<String>,
	/// Ordered picks; appending preserves the order in which the user picked
	/// sides/lines.
	pub output:          Vec<PickedLine>,
	/// True once Output is edited directly or AI-resolved.
	pub has_been_edited: bool,
	/// Explicitly selected empty side (e.g. taking a deletion on Left or
	/// Right), tracked separately from direct edits.
	#[serde(default)]
	pub empty_selected:  Option<Diff3Side>,
}

impl ConflictChunk {
	/// Whether `side` has zero lines in this conflict chunk and therefore
	/// renders a synthetic toggleable empty-side sentinel in the UI (stripped on
	/// save).
	pub const fn has_empty_sentinel(&self, side: Diff3Side) -> bool {
		match side {
			Diff3Side::Left => self.left_lines.is_empty(),
			Diff3Side::Right => self.right_lines.is_empty(),
			Diff3Side::Output => false,
		}
	}

	/// Number of visual rows this side occupies in the pane (at least 1 for
	/// empty sentinels).
	pub fn visual_len(&self, side: Diff3Side) -> usize {
		match side {
			Diff3Side::Left => self.left_lines.len().max(1),
			Diff3Side::Right => self.right_lines.len().max(1),
			Diff3Side::Output => (if self.has_unresolved_conflict() {
				self.ancestor_lines.len()
			} else {
				self.output.len()
			})
			.max(1),
		}
	}

	/// Every line of `side` (excluding synthetic empty sentinel) is present in
	/// Output.
	pub fn is_side_fully_taken(&self, side: Diff3Side) -> bool {
		let len = self.side_len(side);
		if len == 0 {
			return false;
		}
		if len <= 64 {
			let full = if len == 64 {
				u64::MAX
			} else {
				(1u64 << len) - 1
			};
			let mut mask = 0u64;
			for p in &self.output {
				if p.side == side && !p.modified && p.line_index < len {
					mask |= 1u64 << p.line_index;
					if mask == full {
						return true;
					}
				}
			}
			return false;
		}
		let mut seen = vec![false; len];
		let mut count = 0usize;
		for p in &self.output {
			if p.side == side && !p.modified && p.line_index < len && !seen[p.line_index] {
				seen[p.line_index] = true;
				count += 1;
				if count == len {
					return true;
				}
			}
		}
		false
	}

	/// Whether an empty side has been explicitly selected (taking empty
	/// deletion).
	pub fn is_empty_side_taken(&self, side: Diff3Side) -> bool {
		self.has_empty_sentinel(side) && self.empty_selected == Some(side) && self.output.is_empty()
	}

	const fn side_len(&self, side: Diff3Side) -> usize {
		match side {
			Diff3Side::Left => self.left_lines.len(),
			Diff3Side::Right => self.right_lines.len(),
			Diff3Side::Output => self.output.len(),
		}
	}

	/// Chunk-level checkbox state in a side pane: every line in that side's
	/// chunk is in Output.
	pub fn chunk_checkbox(&self, side: Diff3Side) -> bool {
		if self.has_empty_sentinel(side) {
			self.is_empty_side_taken(side)
		} else {
			self.is_side_fully_taken(side)
		}
	}

	/// Check a chunk: removes any existing picks from the same side, then
	/// appends all lines of this side in order (order-preserving multi-side
	/// picking: A then B -> A above B). Taking an empty side clears opposite
	/// picks cleanly and records `empty_selected`.
	pub fn take_chunk(&mut self, side: Diff3Side) {
		let lines = match side {
			Diff3Side::Left => &self.left_lines,
			Diff3Side::Right => &self.right_lines,
			Diff3Side::Output => return,
		};
		if lines.is_empty() {
			self.output.clear();
			self.has_been_edited = false;
			self.empty_selected = Some(side);
			return;
		}
		self.empty_selected = None;
		self.output.retain(|p| p.side != side || p.modified);
		for (i, line) in lines.iter().enumerate() {
			self.output.push(PickedLine {
				side,
				line_index: i,
				content: line.clone(),
				modified: false,
			});
		}
	}

	/// Uncheck a chunk: removes every line from that side in this chunk.
	pub fn untake_chunk(&mut self, side: Diff3Side) {
		if self.empty_selected == Some(side) {
			self.empty_selected = None;
		}
		self.output.retain(|p| p.side != side || p.modified);
		if self.output.is_empty() && self.empty_selected.is_none() {
			self.has_been_edited = false;
		}
	}

	/// Toggle a single line in/out of Output.
	pub fn toggle_line(&mut self, side: Diff3Side, line_index: usize) {
		let lines = match side {
			Diff3Side::Left => &self.left_lines,
			Diff3Side::Right => &self.right_lines,
			Diff3Side::Output => return,
		};
		if lines.is_empty() {
			if self.is_empty_side_taken(side) {
				self.untake_chunk(side);
			} else {
				self.take_chunk(side);
			}
			return;
		}
		if let Some(pos) = self
			.output
			.iter()
			.position(|p| p.side == side && p.line_index == line_index && !p.modified)
		{
			self.output.remove(pos);
			if self.output.is_empty() && self.empty_selected.is_none() {
				self.has_been_edited = false;
			}
		} else if let Some(content) = lines.get(line_index) {
			self.empty_selected = None;
			self.output.push(PickedLine {
				side,
				line_index,
				content: content.clone(),
				modified: false,
			});
		}
	}

	/// Un-picks the line at `output_index` from Output (gutter `-` button on
	/// Output).
	pub fn unpick_output_index(&mut self, output_index: usize) {
		if output_index < self.output.len() {
			self.output.remove(output_index);
			if self.output.is_empty() && self.empty_selected.is_none() {
				self.has_been_edited = false;
			}
		}
	}

	/// Replaces the chunk's Output with directly edited lines (marks
	/// `has_been_edited` and `modified = true` on changed lines).
	pub fn edit_output(&mut self, lines: Vec<String>) {
		self.empty_selected = None;
		self.has_been_edited = true;
		self.output = lines
			.into_iter()
			.enumerate()
			.map(|(idx, content)| PickedLine {
				side: Diff3Side::Output,
				line_index: idx,
				content,
				modified: true,
			})
			.collect();
	}

	/// Applies AI-resolved lines, matching back to Left/Right when identical and
	/// marking synthesized lines as `modified`.
	pub fn apply_ai_resolution(&mut self, resolved_lines: &[String]) {
		self.output.clear();
		self.empty_selected = None;
		let mut left_used = vec![false; self.left_lines.len()];
		let mut right_used = vec![false; self.right_lines.len()];
		let mut synthesized = false;
		for (idx, line) in resolved_lines.iter().enumerate() {
			if let Some(li) = self
				.left_lines
				.iter()
				.enumerate()
				.position(|(i, l)| !left_used[i] && l == line)
			{
				left_used[li] = true;
				self.output.push(PickedLine {
					side:       Diff3Side::Left,
					line_index: li,
					content:    line.clone(),
					modified:   false,
				});
			} else if let Some(ri) = self
				.right_lines
				.iter()
				.enumerate()
				.position(|(i, r)| !right_used[i] && r == line)
			{
				right_used[ri] = true;
				self.output.push(PickedLine {
					side:       Diff3Side::Right,
					line_index: ri,
					content:    line.clone(),
					modified:   false,
				});
			} else {
				synthesized = true;
				self.output.push(PickedLine {
					side:       Diff3Side::Output,
					line_index: idx,
					content:    line.clone(),
					modified:   true,
				});
			}
		}
		self.has_been_edited = synthesized || resolved_lines.is_empty();
	}

	/// Resets this conflict chunk back to its untouched unresolved state.
	pub fn reset(&mut self) {
		self.output.clear();
		self.has_been_edited = false;
		self.empty_selected = None;
	}

	/// Unresolved when Output has no picks (and ancestor fallback is not
	/// considered resolved, unless the user explicitly edited or took an empty
	/// side).
	pub const fn has_unresolved_conflict(&self) -> bool {
		self.output.is_empty() && !self.has_been_edited && self.empty_selected.is_none()
	}

	/// Output display lines: untouched conflicts show the ancestor text (purple
	/// fallback); otherwise the ordered picks.
	pub fn output_display(&self) -> Vec<String> {
		if self.has_unresolved_conflict() {
			self.ancestor_lines.clone()
		} else {
			self.output.iter().map(|p| p.content.clone()).collect()
		}
	}

	/// Midpoint row indices inside `self.output` for each contiguous run of
	/// lines picked from `Left` (`'A'`) or `Right` (`'B'`), for gutter badges.
	pub fn midpoint_side_runs(&self) -> Vec<(usize, Diff3Side)> {
		let mut out = Vec::new();
		let mut i = 0;
		while i < self.output.len() {
			let side = self.output[i].side;
			if self.output[i].modified || side == Diff3Side::Output {
				i += 1;
				continue;
			}
			let start = i;
			while i < self.output.len() && !self.output[i].modified && self.output[i].side == side {
				i += 1;
			}
			let mid = start + (i - start) / 2;
			out.push((mid, side));
		}
		out
	}

	/// Lines written to disk for this chunk under `choice`.
	pub fn render_output(
		&self,
		choice: SaveChoice,
		left_label: &str,
		right_label: &str,
	) -> Vec<String> {
		if !self.has_unresolved_conflict() {
			return self.output.iter().map(|p| p.content.clone()).collect();
		}
		match choice {
			SaveChoice::SaveOutput => self.ancestor_lines.clone(),
			SaveChoice::CreateConflictChunks => {
				let mut out = Vec::with_capacity(self.left_lines.len() + self.right_lines.len() + 3);
				out.push(format!("<<<<<<< {left_label}"));
				out.extend(self.left_lines.iter().cloned());
				out.push(String::from("======="));
				out.extend(self.right_lines.iter().cloned());
				out.push(format!(">>>>>>> {right_label}"));
				out
			},
		}
	}
}

/// Wrap-around conflict navigation: `((current + offset) % N + N) % N`.
pub const fn wrap_conflict_index(current: usize, offset: isize, total: usize) -> Option<usize> {
	if total == 0 {
		return None;
	}
	let n = total as isize;
	let cur = current as isize;
	Some((((cur + offset) % n + n) % n) as usize)
}

/// Map a normalized vertical position (0..=1, viewport center relative) from
/// one pane's distribution of hunk lengths to another's — proportional
/// hunk-aligned scroll sync.
///
/// `source_hunks`/`target_hunks` are line counts per hunk; returns
/// `(target_hunk_index, intra_hunk_fraction)`.
pub fn map_scroll_position(
	source_hunks: &[usize],
	target_hunks: &[usize],
	position: f32,
) -> (usize, f32) {
	let source_total: usize = source_hunks.iter().sum();
	let target_total: usize = target_hunks.iter().sum();
	if source_hunks.is_empty() || target_hunks.is_empty() || source_total == 0 || target_total == 0 {
		return (0, 0.0);
	}
	let p = position.clamp(0.0, 1.0);
	let mut acc = 0.0f32;
	let mut source_idx = source_hunks.len() - 1;
	let mut in_hunk = 1.0f32;
	for (i, &len) in source_hunks.iter().enumerate() {
		let share = len as f32 / source_total as f32;
		if p <= acc + share || i == source_hunks.len() - 1 {
			source_idx = i;
			in_hunk = if share > 0.0 {
				((p - acc) / share).clamp(0.0, 1.0)
			} else {
				0.0
			};
			break;
		}
		acc += share;
	}
	let target_idx = source_idx.min(target_hunks.len() - 1);
	(target_idx, in_hunk)
}

// ---- Save & resolve behavior ----

/// How unresolved text conflict chunks are persisted when saving anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveChoice {
	/// Writes ancestor lines for untouched conflict hunks.
	SaveOutput,
	/// Writes Git conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`) for
	/// untouched hunks.
	CreateConflictChunks,
}

/// Precondition failure preventing in-app merge resolution or saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveError {
	/// Image/binary with no selection and no ancestor.
	CannotSaveWithConflicts,
	/// The text has characters the file's encoding cannot hold.
	Unencodable,
	/// Mixed binary/text combination cannot be resolved in-app.
	CannotSolveWithInAppMerge,
}

/// What prompt (if any) appears on Save (`Cmd+S` / Save button).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SavePrompt {
	/// Save directly with no confirmation prompt.
	None,
	/// Ask whether to save the ancestor image/binary when neither A nor B is
	/// picked.
	ImageAncestorPrompt,
	/// Ask whether to write ancestor output or Git conflict markers for
	/// unresolved hunks.
	TextUnresolvedPrompt,
}

/// Decide the save prompt for a document.
#[expect(
	clippy::fn_params_excessive_bools,
	reason = "public save-prompt predicate called from merge UI"
)]
pub const fn save_prompt(
	has_unresolved: bool,
	is_image_or_binary: bool,
	has_selection: bool,
	has_ancestor: bool,
) -> SavePrompt {
	if is_image_or_binary {
		if !has_selection && !has_ancestor {
			return SavePrompt::None; // caller raises CannotSaveWithConflicts
		}
		if !has_selection && has_ancestor {
			return SavePrompt::ImageAncestorPrompt;
		}
		return SavePrompt::None;
	}
	if has_unresolved {
		SavePrompt::TextUnresolvedPrompt
	} else {
		SavePrompt::None
	}
}

/// Validate save preconditions; returns `Err(CannotSaveWithConflicts)` for
/// image/binary with no selection and no ancestor.
pub const fn validate_save(
	is_image_or_binary: bool,
	has_selection: bool,
	has_ancestor: bool,
) -> Result<(), SaveError> {
	if is_image_or_binary && !has_selection && !has_ancestor {
		Err(SaveError::CannotSaveWithConflicts)
	} else {
		Ok(())
	}
}

/// Modify/Delete ("impossible conflict") prompt choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModifyDeleteChoice {
	/// Keep the surviving modified version.
	KeepModifiedVersion,
	/// Delete the file and stage its removal.
	DeleteTheFile,
	/// Restore the common ancestor (base) version.
	KeepBaseVersion,
	/// Keep the newly added version (when no ancestor exists).
	KeepNewVersion,
	/// Cancel without resolving.
	Cancel,
}

/// Available choices when an ancestor exists vs not.
pub const fn modify_delete_choices(has_ancestor: bool) -> &'static [ModifyDeleteChoice] {
	if has_ancestor {
		&[
			ModifyDeleteChoice::KeepModifiedVersion,
			ModifyDeleteChoice::DeleteTheFile,
			ModifyDeleteChoice::KeepBaseVersion,
			ModifyDeleteChoice::Cancel,
		]
	} else {
		&[
			ModifyDeleteChoice::KeepNewVersion,
			ModifyDeleteChoice::DeleteTheFile,
			ModifyDeleteChoice::Cancel,
		]
	}
}

/// Available choices for a both-deleted (`DD`) conflict where only stage `:1:`
/// (ancestor/base) remains.
pub const fn both_deleted_choices() -> &'static [ModifyDeleteChoice] {
	&[
		ModifyDeleteChoice::DeleteTheFile,
		ModifyDeleteChoice::KeepBaseVersion,
		ModifyDeleteChoice::Cancel,
	]
}

/// Image/binary conflict selection: exclusive single side (unchecking clears to
/// ancestor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BinarySelection {
	/// Side A (ours / left) selected.
	Left,
	/// Side B (theirs / right) selected.
	Right,
	/// Neither side selected (falls back to ancestor when present).
	#[default]
	None,
}

/// Exclusive selection behavior (checking Left sets Left, Right sets Right,
/// unchecking clears).
pub const fn select_binary_side(
	current: BinarySelection,
	clicked: Diff3Side,
	checked: bool,
) -> BinarySelection {
	if !checked {
		return BinarySelection::None;
	}
	match clicked {
		Diff3Side::Left => BinarySelection::Left,
		Diff3Side::Right => BinarySelection::Right,
		Diff3Side::Output => current,
	}
}

/// Whether a binary/image conflict still has no side selected.
pub const fn binary_has_unresolved(selection: BinarySelection) -> bool {
	matches!(selection, BinarySelection::None)
}

// ---- Diff3 document, metadata & classification ----

/// Detected line ending style preserved when writing resolved text to disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineEnding {
	/// Unix `\n`.
	#[default]
	Lf,
	/// Windows `\r\n`.
	CrLf,
	/// Classic Mac `\r`.
	Cr,
}

impl LineEnding {
	/// Separator bytes for this line ending.
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Lf => "\n",
			Self::CrLf => "\r\n",
			Self::Cr => "\r",
		}
	}

	/// The terminator every line of `texts` shares. Texts mixing terminators
	/// split at `\n` alone, as git does, so a line's `\r` stays part of its
	/// content and is merged and written back unchanged.
	#[cfg(native)]
	fn shared(texts: [&str; 3]) -> Self {
		let mut any_lf = false;
		for text in texts {
			let mut prev = 0u8;
			for &b in text.as_bytes() {
				if b == b'\n' {
					if prev != b'\r' {
						return Self::Lf;
					}
					any_lf = true;
				}
				prev = b;
			}
		}
		if any_lf {
			Self::CrLf
		} else if texts.iter().any(|t| t.contains('\r')) {
			Self::Cr
		} else {
			Self::Lf
		}
	}

	/// The lines of `text` without this terminator.
	#[cfg(native)]
	fn split(self, text: &str) -> Vec<String> {
		if text.is_empty() {
			return Vec::new();
		}
		let sep = self.as_str();
		text
			.strip_suffix(sep)
			.unwrap_or(text)
			.split(sep)
			.map(str::to_owned)
			.collect()
	}
}

/// Commit and branch metadata for one conflict side (Left = A, Right = B).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideMeta {
	/// Full 40-char commit SHA, if known (`None` for patch/stash apply without
	/// commit ref).
	pub oid:     Option<Oid>,
	/// Branch name if known (e.g. `main`, `feature/x`).
	pub branch:  Option<String>,
	/// Commit author display name.
	pub author:  String,
	/// Commit author email.
	pub email:   String,
	/// Commit author Unix timestamp (seconds).
	pub time:    i64,
	/// Commit subject line.
	pub subject: String,
	/// Concise header label (`Commit abc1234 on main`, or fallback).
	pub label:   String,
}

impl SideMeta {
	/// Short 7-character SHA, if a commit id is known.
	pub fn short_sha(&self) -> Option<&str> {
		self.oid.as_deref().map(crate::model::short)
	}

	/// Label suitable for Git conflict markers (`<<<<<<< <marker>`).
	pub fn marker_label(&self, fallback: &str) -> String {
		if let Some(branch) = &self.branch {
			return branch.clone();
		}
		if let Some(sha) = self.short_sha() {
			return sha.to_owned();
		}
		if !self.label.is_empty() {
			return self.label.clone();
		}
		fallback.to_owned()
	}
}

/// One aligned hunk of a text diff3 merge document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeHunk {
	/// Unchanged or cleanly auto-merged lines common to all three panes.
	Common(Vec<String>),
	/// Conflicting region with Left, Right, Ancestor and Output selections.
	Conflict(ConflictChunk),
}

/// Non-text (image or binary) stage payload for one side of a conflict.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinarySide {
	/// Byte length of the stage blob.
	pub size:  u64,
	/// Git index file mode (e.g. `0o100644`, `0o100755`).
	pub mode:  u32,
	/// MIME type when classified as a displayable image (`image/png`,
	/// `image/svg+xml`, …).
	pub mime:  Option<String>,
	/// Raw blob bytes (empty for oversized binary blobs when not needed for
	/// display).
	#[serde(default, with = "crate::wire::bytes")]
	pub bytes: Arc<[u8]>,
}

impl std::fmt::Debug for BinarySide {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BinarySide")
			.field("size", &self.size)
			.field("mode", &self.mode)
			.field("mime", &self.mime)
			.field("bytes_len", &self.bytes.len())
			.finish()
	}
}

/// Classification of an unmerged index entry for the 3-way resolver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
	/// 3-way text merge produced zero overlapping conflict hunks.
	AutoResolvableText {
		/// Cleanly merged text ready to write and stage.
		resolved: String,
	},
	/// Standard 3-way text conflict with one or more conflict hunks.
	Text {
		/// Ordered common and conflict hunks.
		hunks: Vec<MergeHunk>,
	},
	/// Modify/Delete, Add/Delete, or Both-Deleted (`DD`) conflict: at least one
	/// side deleted/absent.
	ModifyDelete {
		/// True when stage `:1:` (ancestor) exists.
		has_ancestor:  bool,
		/// Which side still has a surviving file (`Left` = ours, `Right` =
		/// theirs); ignored when `both_deleted` is `true`.
		modified_side: Diff3Side,
		/// File mode of the surviving side (or ancestor when `both_deleted`).
		modified_mode: u32,
		/// File mode of the ancestor, if present.
		ancestor_mode: Option<u32>,
		/// True for a `DD` (both deleted) conflict where only the base exists.
		#[serde(default)]
		both_deleted:  bool,
	},
	/// Displayable image conflict (`<= MAX_IMAGE_CONFLICT_BYTES` on all present
	/// sides).
	Image {
		/// Stage `:1:` (ancestor), if present.
		ancestor: Option<BinarySide>,
		/// Stage `:2:` (ours / A), if present.
		left:     Option<BinarySide>,
		/// Stage `:3:` (theirs / B), if present.
		right:    Option<BinarySide>,
	},
	/// Non-image binary conflict (or image exceeding
	/// [`MAX_IMAGE_CONFLICT_BYTES`]).
	Binary {
		/// Stage `:1:` (ancestor), if present.
		ancestor: Option<BinarySide>,
		/// Stage `:2:` (ours / A), if present.
		left:     Option<BinarySide>,
		/// Stage `:3:` (theirs / B), if present.
		right:    Option<BinarySide>,
	},
	/// One side is binary and another is text (cannot be solved in-app).
	MixedBinaryText,
}

/// A loaded conflicted file ready for the 3-way desktop merge resolver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeDoc {
	/// Repository-relative path.
	pub path:          String,
	/// Active repository operation (merge, rebase, cherry-pick, revert), if any.
	pub operation:     Option<crate::model::OperationKind>,
	/// Left (A / Current / Ours) commit and branch metadata.
	pub left:          SideMeta,
	/// Right (B / Incoming / Theirs) commit and branch metadata.
	pub right:         SideMeta,
	/// Preserved line ending style.
	pub eol:           LineEnding,
	/// Whether the original file ended with a trailing newline.
	pub final_newline: bool,
	/// Blob encoding used to decode/encode text.
	pub encoding:      Encoding,
	/// Classified conflict payload.
	pub kind:          ConflictKind,
	/// What the document was read from; a save refuses when it changed since.
	#[serde(default)]
	pub stamp:         ConflictStamp,
	/// The working-tree file holds text found neither in git's own merge output
	/// nor on either side: work done in another editor, which a save replaces.
	#[serde(default)]
	pub edited:        bool,
}

/// Identity of a conflicted path: its unmerged stages and the working-tree
/// file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictStamp {
	/// Object ids of the ancestor, ours and theirs stages that exist.
	pub stages:   [Option<Oid>; 3],
	/// Hash of the working-tree file's content, `None` when nothing is there.
	pub worktree: Option<u64>,
}

impl MergeDoc {
	/// Total number of conflict chunks (1 for image/binary/modify-delete/mixed,
	/// N for text).
	pub fn conflict_count(&self) -> usize {
		match &self.kind {
			ConflictKind::AutoResolvableText { .. } => 0,
			ConflictKind::Text { hunks } => hunks
				.iter()
				.filter(|h| matches!(h, MergeHunk::Conflict(_)))
				.count(),
			ConflictKind::ModifyDelete { .. }
			| ConflictKind::Image { .. }
			| ConflictKind::Binary { .. }
			| ConflictKind::MixedBinaryText => 1,
		}
	}

	/// Number of unresolved conflict chunks (for text; callers use
	/// `binary_has_unresolved` for media).
	pub fn unresolved_count(&self, binary_selection: BinarySelection) -> usize {
		match &self.kind {
			ConflictKind::AutoResolvableText { .. } => 0,
			ConflictKind::Text { hunks } => hunks
				.iter()
				.filter(|h| matches!(h, MergeHunk::Conflict(c) if c.has_unresolved_conflict()))
				.count(),
			ConflictKind::Image { .. } | ConflictKind::Binary { .. } => {
				usize::from(binary_has_unresolved(binary_selection))
			},
			ConflictKind::ModifyDelete { .. } | ConflictKind::MixedBinaryText => 1,
		}
	}

	/// Whether every text conflict hunk has `side` completely taken into Output.
	pub fn is_whole_side_in_output(&self, side: Diff3Side) -> bool {
		let ConflictKind::Text { hunks } = &self.kind else {
			return false;
		};
		let mut any_conflict = false;
		for hunk in hunks {
			if let MergeHunk::Conflict(chunk) = hunk {
				any_conflict = true;
				if !chunk.chunk_checkbox(side) {
					return false;
				}
			}
		}
		any_conflict
	}

	/// Toggles taking/untaking all conflict hunks from `side`.
	pub fn toggle_whole_side(&mut self, side: Diff3Side) {
		let take = !self.is_whole_side_in_output(side);
		if let ConflictKind::Text { hunks } = &mut self.kind {
			for hunk in hunks {
				if let MergeHunk::Conflict(chunk) = hunk {
					if take {
						chunk.take_chunk(side);
					} else {
						chunk.untake_chunk(side);
					}
				}
			}
		}
	}

	/// Mutable reference to the `conflict_idx`-th [`ConflictChunk`].
	pub fn conflict_mut(&mut self, conflict_idx: usize) -> Option<&mut ConflictChunk> {
		let ConflictKind::Text { hunks } = &mut self.kind else {
			return None;
		};
		hunks
			.iter_mut()
			.filter_map(|h| match h {
				MergeHunk::Conflict(c) => Some(c),
				MergeHunk::Common(_) => None,
			})
			.nth(conflict_idx)
	}

	/// Immutable reference to the `conflict_idx`-th [`ConflictChunk`].
	pub fn conflict(&self, conflict_idx: usize) -> Option<&ConflictChunk> {
		let ConflictKind::Text { hunks } = &self.kind else {
			return None;
		};
		hunks
			.iter()
			.filter_map(|h| match h {
				MergeHunk::Conflict(c) => Some(c),
				MergeHunk::Common(_) => None,
			})
			.nth(conflict_idx)
	}

	/// Per-hunk visual line counts for `side`, used by [`map_scroll_position`].
	pub fn hunk_lengths(&self, side: Diff3Side) -> Vec<usize> {
		let ConflictKind::Text { hunks } = &self.kind else {
			return Vec::new();
		};
		hunks
			.iter()
			.map(|h| match h {
				MergeHunk::Common(lines) => lines.len(),
				MergeHunk::Conflict(chunk) => chunk.visual_len(side),
			})
			.collect()
	}

	/// Resets every conflict hunk back to untouched unresolved state.
	pub fn reset_all(&mut self) {
		if let ConflictKind::Text { hunks } = &mut self.kind {
			for hunk in hunks {
				if let MergeHunk::Conflict(chunk) = hunk {
					chunk.reset();
				}
			}
		}
	}

	/// Resets a single conflict hunk back to untouched unresolved state.
	pub fn reset_conflict(&mut self, conflict_idx: usize) {
		if let Some(chunk) = self.conflict_mut(conflict_idx) {
			chunk.reset();
		}
	}

	/// Serializes text merge output with preserved EOL and trailing newline.
	pub fn render_text(&self, choice: SaveChoice) -> Option<String> {
		match &self.kind {
			ConflictKind::AutoResolvableText { resolved } => Some(resolved.clone()),
			ConflictKind::Text { hunks } => {
				let left_label = self.left.marker_label("HEAD");
				let right_label = self.right.marker_label("MERGE_HEAD");
				let mut lines = Vec::new();
				for hunk in hunks {
					match hunk {
						MergeHunk::Common(common) => lines.extend(common.iter().cloned()),
						MergeHunk::Conflict(chunk) => {
							lines.extend(chunk.render_output(choice, &left_label, &right_label));
						},
					}
				}
				Some(join_lines(&lines, self.eol, self.final_newline))
			},
			_ => None,
		}
	}

	/// Serializes text or selected binary/image payload to raw bytes for writing
	/// to disk.
	pub fn render_bytes(
		&self,
		choice: SaveChoice,
		binary_selection: BinarySelection,
	) -> Result<Vec<u8>, SaveError> {
		match &self.kind {
			ConflictKind::AutoResolvableText { .. } | ConflictKind::Text { .. } => {
				let text = self.render_text(choice).unwrap_or_default();
				encode_text(&text, self.encoding).ok_or(SaveError::Unencodable)
			},
			ConflictKind::Image { ancestor, left, right }
			| ConflictKind::Binary { ancestor, left, right } => {
				let picked = match binary_selection {
					BinarySelection::Left => left.as_ref(),
					BinarySelection::Right => right.as_ref(),
					BinarySelection::None => ancestor.as_ref(),
				};
				match picked {
					Some(side) if side.size > 0 && side.bytes.is_empty() => {
						Err(SaveError::CannotSaveWithConflicts)
					},
					Some(side) => Ok(side.bytes.to_vec()),
					None => Err(SaveError::CannotSaveWithConflicts),
				}
			},
			ConflictKind::MixedBinaryText => Err(SaveError::CannotSolveWithInAppMerge),
			ConflictKind::ModifyDelete { .. } => Err(SaveError::CannotSaveWithConflicts),
		}
	}

	/// Whether this conflict is an image or binary file.
	pub const fn is_image_or_binary(&self) -> bool {
		matches!(self.kind, ConflictKind::Image { .. } | ConflictKind::Binary { .. })
	}

	/// Whether an ancestor payload exists for image/binary/modify-delete
	/// conflicts.
	pub const fn has_ancestor(&self) -> bool {
		match &self.kind {
			ConflictKind::Image { ancestor, .. } | ConflictKind::Binary { ancestor, .. } => {
				ancestor.is_some()
			},
			ConflictKind::ModifyDelete { has_ancestor, .. } => *has_ancestor,
			ConflictKind::Text { .. } | ConflictKind::AutoResolvableText { .. } => true,
			ConflictKind::MixedBinaryText => false,
		}
	}
}

/// Splits text into lines without trailing line terminators.
pub fn split_lines(text: &str) -> Vec<String> {
	if text.is_empty() {
		return Vec::new();
	}
	let mut lines = Vec::new();
	let bytes = text.as_bytes();
	let mut start = 0usize;
	let mut i = 0usize;
	while i < bytes.len() {
		if bytes[i] == b'\r' {
			lines.push(text[start..i].to_owned());
			if bytes.get(i + 1) == Some(&b'\n') {
				i += 2;
			} else {
				i += 1;
			}
			start = i;
		} else if bytes[i] == b'\n' {
			lines.push(text[start..i].to_owned());
			i += 1;
			start = i;
		} else {
			i += 1;
		}
	}
	if start < bytes.len() {
		lines.push(text[start..].to_owned());
	}
	lines
}

/// Joins lines with `eol` and optional trailing newline.
pub fn join_lines(lines: &[String], eol: LineEnding, final_newline: bool) -> String {
	if lines.is_empty() {
		return String::new();
	}
	let mut out = lines.join(eol.as_str());
	if final_newline {
		out.push_str(eol.as_str());
	}
	out
}

/// Encodes `text` back to raw bytes under `encoding`, `None` when it has
/// characters the encoding lacks.
pub fn encode_text(text: &str, encoding: Encoding) -> Option<Vec<u8>> {
	match encoding {
		Encoding::Utf8 => Some(text.as_bytes().to_vec()),
		Encoding::Latin1 => text.chars().map(|c| u8::try_from(c).ok()).collect(),
		Encoding::Windows1252 => {
			let (bytes, _, unmappable) = stencil_textbuf::encoding::WINDOWS_1252.encode(text);
			(!unmappable).then(|| bytes.into_owned())
		},
		Encoding::Utf16Le => Some(text.encode_utf16().flat_map(u16::to_le_bytes).collect()),
		Encoding::Utf16Be => Some(text.encode_utf16().flat_map(u16::to_be_bytes).collect()),
	}
}

// ---- Pure 3-way diff3 algorithm ----

/// Edit replacing `base_start..base_end` in ancestor with
/// `side_start..side_end` in a side.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Edit {
	base_start: usize,
	base_end:   usize,
	side_start: usize,
	side_end:   usize,
}

/// Maximum combined trimmed interior lines attempted with bounded Myers diff.
const MAX_MYERS_COMBINED: usize = 40_000;

/// Maximum Myers edit distance explored before falling back to a single
/// coarse edit, keeping trace memory bounded (~4 MiB worst case) while
/// resolving sparse edits cleanly on large files.
const MAX_MYERS_D: usize = 1_024;

/// Computes minimal line edits transforming `base` into `side` via Myers/LCS
/// diff (with common-prefix/suffix trimming and bounded edit-distance fallback
/// for huge or heavily rewritten files).
fn diff_edits(base: &[String], side: &[String]) -> Vec<Edit> {
	let mut prefix = 0usize;
	let min_len = base.len().min(side.len());
	while prefix < min_len && base[prefix] == side[prefix] {
		prefix += 1;
	}
	let mut suffix = 0usize;
	while suffix < min_len - prefix && base[base.len() - 1 - suffix] == side[side.len() - 1 - suffix]
	{
		suffix += 1;
	}
	let b = &base[prefix..base.len() - suffix];
	let s = &side[prefix..side.len() - suffix];
	if b.is_empty() && s.is_empty() {
		return Vec::new();
	}
	let fallback = || {
		vec![Edit {
			base_start: prefix,
			base_end:   base.len() - suffix,
			side_start: prefix,
			side_end:   side.len() - suffix,
		}]
	};
	if b.is_empty() || s.is_empty() {
		return fallback();
	}

	let m = b.len();
	let n = s.len();
	if m.saturating_add(n) > MAX_MYERS_COMBINED || m.abs_diff(n) > MAX_MYERS_D {
		return fallback();
	}

	// Bounded Myers O((N+M)D) shortest edit script on the trimmed interior.
	let Some(matches) = myers_matches(b, s) else {
		return fallback();
	};
	let mut edits = Vec::new();
	let mut bi = 0usize;
	let mut si = 0usize;
	for (mb, ms) in matches {
		if mb > bi || ms > si {
			edits.push(Edit {
				base_start: prefix + bi,
				base_end:   prefix + mb,
				side_start: prefix + si,
				side_end:   prefix + ms,
			});
		}
		bi = mb + 1;
		si = ms + 1;
	}
	if bi < m || si < n {
		edits.push(Edit {
			base_start: prefix + bi,
			base_end:   prefix + m,
			side_start: prefix + si,
			side_end:   prefix + n,
		});
	}
	edits
}

/// Returns matching `(base_idx, side_idx)` pairs in ascending order via
/// bounded Myers diff (`D <= MAX_MYERS_D`), pre-hashing lines to `(hash, len)`
/// and storing only the active `2 * d + 1` diagonals per trace step.
///
/// Returns `None` if no edit script exists within [`MAX_MYERS_D`] edits.
fn myers_matches(a: &[String], b: &[String]) -> Option<Vec<(usize, usize)>> {
	let n = a.len();
	let m = b.len();
	let max = n.saturating_add(m);
	if n == 0 || m == 0 || max > MAX_MYERS_COMBINED || n.abs_diff(m) > MAX_MYERS_D {
		return None;
	}
	let a_hashes: Vec<(u64, usize)> = a
		.iter()
		.map(|s| (stencil_hash::stable_hash(s.as_bytes()), s.len()))
		.collect();
	let b_hashes: Vec<(u64, usize)> = b
		.iter()
		.map(|s| (stencil_hash::stable_hash(s.as_bytes()), s.len()))
		.collect();
	let max_d = max.min(MAX_MYERS_D);
	let offset = max_d as i32;
	let mut v = vec![0i32; 2 * max_d + 1];
	let mut trace: Vec<Vec<i32>> = Vec::new();
	let mut found = false;

	'outer: for d in 0..=max_d {
		let d_i = d as i32;
		let lo = (offset - d_i) as usize;
		let hi = (offset + d_i) as usize;
		trace.push(v[lo..=hi].to_vec());
		let mut k = -d_i;
		while k <= d_i {
			let idx = (k + offset) as usize;
			let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
				v[idx + 1]
			} else {
				v[idx - 1] + 1
			};
			let mut y = x - k;
			while (x as usize) < n
				&& (y as usize) < m
				&& a_hashes[x as usize] == b_hashes[y as usize]
				&& a[x as usize] == b[y as usize]
			{
				x += 1;
				y += 1;
			}
			v[idx] = x;
			if (x as usize) >= n && (y as usize) >= m {
				found = true;
				break 'outer;
			}
			k += 2;
		}
	}

	if !found {
		return None;
	}

	let mut matches = Vec::new();
	let mut x = n as i32;
	let mut y = m as i32;
	for d in (0..trace.len()).rev() {
		let v_prev = &trace[d];
		let d_i = d as i32;
		let k = x - y;
		let idx = (k + d_i) as usize;
		let prev_k = if d == 0 {
			0
		} else if k == -d_i || (k != d_i && v_prev[idx - 1] < v_prev[idx + 1]) {
			k + 1
		} else {
			k - 1
		};
		let prev_x = if d == 0 {
			0
		} else {
			v_prev[(prev_k + d_i) as usize]
		};
		let prev_y = prev_x - prev_k;

		while x > prev_x && y > prev_y {
			x -= 1;
			y -= 1;
			matches.push((x as usize, y as usize));
		}
		if d > 0 {
			x = prev_x;
			y = prev_y;
		}
	}
	matches.reverse();
	Some(matches)
}

/// Computes aligned 3-way diff3 hunks from `ancestor`, `left` (ours), and
/// `right` (theirs).
///
/// Returns `(hunks, auto_resolved)` where `auto_resolved` is `true` iff every
/// edit merged cleanly with zero overlapping conflicts.
pub fn compute_diff3(
	ancestor: &[String],
	left: &[String],
	right: &[String],
) -> (Vec<MergeHunk>, bool) {
	// Special-case both-added (`AA`) with empty ancestor: keep common
	// prefix/suffix as Common.
	if ancestor.is_empty() {
		if left == right {
			let hunks = if left.is_empty() {
				Vec::new()
			} else {
				vec![MergeHunk::Common(left.to_vec())]
			};
			return (hunks, true);
		}
		let min_len = left.len().min(right.len());
		let mut prefix = 0usize;
		while prefix < min_len && left[prefix] == right[prefix] {
			prefix += 1;
		}
		let mut suffix = 0usize;
		while suffix < min_len - prefix
			&& left[left.len() - 1 - suffix] == right[right.len() - 1 - suffix]
		{
			suffix += 1;
		}
		let mut hunks = Vec::new();
		if prefix > 0 {
			hunks.push(MergeHunk::Common(left[..prefix].to_vec()));
		}
		hunks.push(MergeHunk::Conflict(ConflictChunk {
			left_lines:      left[prefix..left.len() - suffix].to_vec(),
			right_lines:     right[prefix..right.len() - suffix].to_vec(),
			ancestor_lines:  Vec::new(),
			output:          Vec::new(),
			has_been_edited: false,
			empty_selected:  None,
		}));
		if suffix > 0 {
			hunks.push(MergeHunk::Common(left[left.len() - suffix..].to_vec()));
		}
		return (hunks, false);
	}

	let left_edits = diff_edits(ancestor, left);
	let right_edits = diff_edits(ancestor, right);

	let mut hunks: Vec<MergeHunk> = Vec::new();
	fn push_common(hunks: &mut Vec<MergeHunk>, lines: &[String]) {
		if lines.is_empty() {
			return;
		}
		if let Some(MergeHunk::Common(prev)) = hunks.last_mut() {
			prev.extend_from_slice(lines);
		} else {
			hunks.push(MergeHunk::Common(lines.to_vec()));
		}
	}

	let mut base_pos = 0usize;
	let mut li = 0usize;
	let mut ri = 0usize;
	let mut has_conflict = false;

	while li < left_edits.len() || ri < right_edits.len() {
		let next_l = left_edits.get(li);
		let next_r = right_edits.get(ri);

		let start = match (next_l, next_r) {
			(Some(l), Some(r)) => l.base_start.min(r.base_start),
			(Some(l), None) => l.base_start,
			(None, Some(r)) => r.base_start,
			(None, None) => break,
		};

		if start > base_pos {
			push_common(&mut hunks, &ancestor[base_pos..start]);
		}

		// Collect the minimal cluster of overlapping/touching edits across both
		// sides.
		let mut end = start;
		let li_start = li;
		let ri_start = ri;
		loop {
			let mut grew = false;
			while let Some(l) = left_edits.get(li) {
				let overlaps = if end == start && li == li_start && ri == ri_start {
					l.base_start == start
				} else {
					l.base_start <= end
				};
				if overlaps {
					end = end.max(l.base_end);
					li += 1;
					grew = true;
				} else {
					break;
				}
			}
			while let Some(r) = right_edits.get(ri) {
				let overlaps = if end == start && li == li_start && ri == ri_start {
					r.base_start == start
				} else {
					r.base_start <= end
				};
				if overlaps {
					end = end.max(r.base_end);
					ri += 1;
					grew = true;
				} else {
					break;
				}
			}
			if !grew {
				break;
			}
		}

		let l_changed = li > li_start;
		let r_changed = ri > ri_start;
		let l_lines = reconstruct_region(ancestor, left, start, end, &left_edits[li_start..li]);
		let r_lines = reconstruct_region(ancestor, right, start, end, &right_edits[ri_start..ri]);

		match (l_changed, r_changed) {
			(true, false) => push_common(&mut hunks, &l_lines),
			(false, true) => push_common(&mut hunks, &r_lines),
			(true, true) if l_lines == r_lines => push_common(&mut hunks, &l_lines),
			(true, true) => {
				has_conflict = true;
				hunks.push(MergeHunk::Conflict(ConflictChunk {
					left_lines:      l_lines,
					right_lines:     r_lines,
					ancestor_lines:  ancestor[start..end].to_vec(),
					output:          Vec::new(),
					has_been_edited: false,
					empty_selected:  None,
				}));
			},
			(false, false) => {},
		}
		base_pos = end;
	}

	if base_pos < ancestor.len() {
		push_common(&mut hunks, &ancestor[base_pos..]);
	}

	(hunks, !has_conflict)
}

/// Applies `edits` covering sub-ranges of `ancestor[start..end]` to extract
/// that side's lines.
fn reconstruct_region(
	ancestor: &[String],
	side: &[String],
	start: usize,
	end: usize,
	edits: &[Edit],
) -> Vec<String> {
	let mut out = Vec::new();
	let mut pos = start;
	for edit in edits {
		if edit.base_start > pos {
			out.extend_from_slice(&ancestor[pos..edit.base_start]);
		}
		out.extend_from_slice(&side[edit.side_start..edit.side_end]);
		pos = edit.base_end;
	}
	if pos < end {
		out.extend_from_slice(&ancestor[pos..end]);
	}
	out
}

// ---- Native Git stage parser & metadata reader ----

#[cfg(native)]
mod native {
	use std::{io::ErrorKind, path::Path};

	use stencil_i18n::tr;
	use stencil_image::Format;

	use super::*;
	use crate::{GitError, Repo, model::OperationKind};

	/// Leading bytes scanned for NUL to classify content as binary (matches
	/// git).
	const BINARY_PROBE: usize = 8000;
	/// Git index mode for symbolic links.
	const MODE_SYMLINK: u32 = 0o120_000;
	/// Git index mode for submodules (gitlinks).
	const MODE_GITLINK: u32 = 0o160_000;

	/// Raw stage entry parsed from `git ls-files -u -z`.
	struct StageEntry {
		oid:       Oid,
		mode:      u32,
		size:      u64,
		bytes:     Vec<u8>,
		oversized: bool,
	}

	/// Reads unmerged index stages (`:1:`, `:2:`, `:3:`) and commit metadata for
	/// `path`, returning a classified [`MergeDoc`].
	pub fn read_conflict(repo: &Repo, path: &str) -> Result<MergeDoc, GitError> {
		let _span = tracing::debug_span!("read_conflict", path = %path).entered();
		let stages = read_stages(repo, path)?;
		let operation = crate::read::operation_kind(&repo.git_dir()?);
		let (left, right) = resolve_side_metadata(repo, operation)?;

		// Missing ours (:2:) or theirs (:3:) -> Modify/Delete or Both-Deleted
		// (`DD`).
		let modify_delete =
			|modified_side, modified_mode, ancestor: Option<&StageEntry>, both_deleted| Classified {
				kind:          ConflictKind::ModifyDelete {
					has_ancestor: ancestor.is_some(),
					modified_side,
					modified_mode,
					ancestor_mode: ancestor.map(|a| a.mode),
					both_deleted,
				},
				eol:           LineEnding::Lf,
				final_newline: true,
				encoding:      repo.config.encoding,
			};
		let (ancestor, ours, theirs) = &stages;
		let ancestor = ancestor.as_ref();
		let Classified { kind, eol, final_newline, encoding } = match (ancestor, ours, theirs) {
			(_, None, Some(theirs)) => modify_delete(Diff3Side::Right, theirs.mode, ancestor, false),
			(_, Some(ours), None) => modify_delete(Diff3Side::Left, ours.mode, ancestor, false),
			(Some(anc), None, None) => modify_delete(Diff3Side::Left, anc.mode, ancestor, true),
			(None, None, None) => {
				return Err(GitError::Invalid(tr!("error.not-conflicted", path = path)));
			},
			(_, Some(ours), Some(theirs)) => {
				classify_stages(path, ancestor, ours, theirs, repo.config.encoding)
			},
		};
		let worktree = read_worktree(repo, path)?;
		let edited = worktree.as_deref().is_some_and(|bytes| {
			worktree_edited(bytes, encoding, &kind, [ours.as_ref(), theirs.as_ref()])
		});
		let oid = |stage: Option<&StageEntry>| stage.map(|s| s.oid.clone());
		let stamp = ConflictStamp {
			stages:   [oid(ancestor), oid(ours.as_ref()), oid(theirs.as_ref())],
			worktree: worktree.as_deref().map(stencil_hash::stable_hash),
		};
		Ok(MergeDoc {
			path: path.to_owned(),
			operation,
			left,
			right,
			eol,
			final_newline,
			encoding,
			kind,
			stamp,
			edited,
		})
	}

	/// The [`ConflictStamp`] of `path` as it is now.
	pub(crate) fn conflict_stamp(repo: &Repo, path: &str) -> Result<ConflictStamp, GitError> {
		Ok(ConflictStamp {
			stages:   list_stages(repo, path)?.map(|stage| stage.map(|(_, oid)| oid)),
			worktree: read_worktree(repo, path)?
				.as_deref()
				.map(stencil_hash::stable_hash),
		})
	}

	/// The bytes of the file (or the target of the link) at `path`, `None`
	/// when there is neither.
	fn read_worktree(repo: &Repo, path: &str) -> Result<Option<Vec<u8>>, GitError> {
		let abs = repo.abs(path)?;
		let read = match std::fs::symlink_metadata(&abs) {
			Ok(meta) if meta.is_symlink() => {
				std::fs::read_link(&abs).map(|target| target.into_os_string().into_encoded_bytes())
			},
			Ok(meta) if meta.is_file() => std::fs::read(&abs),
			Ok(_) => return Ok(None),
			Err(err) => Err(err),
		};
		match read {
			Ok(bytes) => Ok(Some(bytes)),
			Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
				Ok(None)
			},
			Err(err) => Err(err.into()),
		}
	}

	/// Where a line of a file with conflict markers stands.
	#[derive(Clone, Copy)]
	enum In {
		Both,
		Left,
		Base,
		Right,
	}

	/// Whether the working-tree file has text that neither git's own merge of
	/// `sides` nor one of the sides explains.
	fn worktree_edited(
		bytes: &[u8],
		encoding: Encoding,
		kind: &ConflictKind,
		sides: [Option<&StageEntry>; 2],
	) -> bool {
		let hunks = match kind {
			ConflictKind::Text { hunks } => Some(hunks),
			ConflictKind::AutoResolvableText { .. } | ConflictKind::ModifyDelete { .. } => None,
			ConflictKind::Image { .. }
			| ConflictKind::Binary { .. }
			| ConflictKind::MixedBinaryText => {
				return false;
			},
		};
		let is_text =
			|s: &StageEntry| !s.oversized && s.mode != MODE_SYMLINK && s.mode != MODE_GITLINK;
		if bytes.contains(&0) || !sides.into_iter().flatten().all(is_text) {
			return false;
		}
		// The two readings of the file: its conflicts taken as ours, and as
		// theirs. Markers inside a nested base section are longer than the ones
		// around it.
		let text = encoding.decode(bytes);
		let (mut left, mut right) = (Vec::new(), Vec::new());
		let mut at = In::Both;
		let mut width = None::<usize>;
		for line in text.lines() {
			let raw = line.as_bytes();
			let marker = |byte, label| {
				let len = raw.iter().take_while(|&&b| b == byte).count();
				is_conflict_marker_line(raw, byte, label) && width.is_none_or(|w| w == len)
			};
			match at {
				In::Both if marker(b'<', true) => {
					width = Some(raw.iter().take_while(|&&b| b == b'<').count());
					at = In::Left;
				},
				In::Left if marker(b'|', true) => at = In::Base,
				In::Left | In::Base if marker(b'=', false) => at = In::Right,
				In::Right if marker(b'>', true) => at = In::Both,
				In::Both => {
					left.push(line);
					right.push(line);
				},
				In::Left => left.push(line),
				In::Right => right.push(line),
				In::Base => {},
			}
		}
		if width.is_none() {
			return !sides
				.into_iter()
				.flatten()
				.any(|side| encoding.decode(&side.bytes).lines().eq(text.lines()));
		}
		let Some(hunks) = hunks else {
			return false;
		};
		let taken = |side: Diff3Side| {
			hunks
				.iter()
				.flat_map(move |hunk| match hunk {
					MergeHunk::Common(lines) => lines,
					MergeHunk::Conflict(chunk) if side == Diff3Side::Left => &chunk.left_lines,
					MergeHunk::Conflict(chunk) => &chunk.right_lines,
				})
				.map(|line| line.strip_suffix('\r').unwrap_or(line))
		};
		!taken(Diff3Side::Left).eq(left) || !taken(Diff3Side::Right).eq(right)
	}

	/// What the stages of one path amount to.
	struct Classified {
		kind:          ConflictKind,
		eol:           LineEnding,
		final_newline: bool,
		encoding:      Encoding,
	}

	/// Stage 1 (ancestor), stage 2 (ours), and stage 3 (theirs) index entries.
	type StageTriple = (Option<StageEntry>, Option<StageEntry>, Option<StageEntry>);

	/// Mode and object id of each unmerged stage (1, 2, 3) of `path`.
	fn list_stages(repo: &Repo, path: &str) -> Result<[Option<(u32, Oid)>; 3], GitError> {
		let out = repo.git(&["--literal-pathspecs", "ls-files", "-u", "-z", "--", path])?;
		let mut stages = [None, None, None];
		for entry in out.split('\0') {
			// Format: `<mode> <oid> <stage>\t<path>`
			let Some((meta, entry_path)) = entry.split_once('\t') else {
				continue;
			};
			if entry_path != path {
				continue;
			}
			let mut parts = meta.split_ascii_whitespace();
			if let (Some(mode), Some(oid), Some(stage)) = (parts.next(), parts.next(), parts.next())
				&& let Ok(mode) = u32::from_str_radix(mode, 8)
				&& let Ok(stage) = stage.parse::<usize>()
				&& let Some(slot) = stage.checked_sub(1).and_then(|i| stages.get_mut(i))
			{
				*slot = Some((mode, oid.to_owned()));
			}
		}
		Ok(stages)
	}

	/// Reads the unmerged stage blobs of `path`, checking their sizes with
	/// `git cat-file -s` before reading full payloads.
	fn read_stages(repo: &Repo, path: &str) -> Result<StageTriple, GitError> {
		let read = |stage: Option<(u32, Oid)>| -> Result<Option<StageEntry>, GitError> {
			let Some((mode, oid)) = stage else {
				return Ok(None);
			};
			let oid_arg = oid.as_str();
			let (size, bytes, oversized) = if mode == MODE_GITLINK {
				// Submodule/gitlink: OID is a commit, never a blob.
				(oid.len() as u64, Vec::new(), false)
			} else if mode == MODE_SYMLINK {
				let size = repo
					.git(&["cat-file", "-s", oid_arg])
					.ok()
					.and_then(|s| s.trim().parse::<u64>().ok())
					.unwrap_or(0);
				(size, Vec::new(), false)
			} else {
				let size = repo
					.git(&["cat-file", "-s", oid_arg])?
					.trim()
					.parse::<u64>()
					.unwrap_or(0);
				if size > MAX_IMAGE_CONFLICT_BYTES {
					(size, Vec::new(), true)
				} else {
					let bytes = repo.git_bytes(&["cat-file", "blob", oid_arg], None)?;
					(bytes.len() as u64, bytes, false)
				}
			};
			Ok(Some(StageEntry { oid, mode, size, bytes, oversized }))
		};
		let [ancestor, ours, theirs] = list_stages(repo, path)?;
		Ok((read(ancestor)?, read(ours)?, read(theirs)?))
	}

	/// Classifies present `(ancestor, ours, theirs)` stages into
	/// [`ConflictKind`].
	fn classify_stages(
		path: &str,
		ancestor: Option<&StageEntry>,
		ours: &StageEntry,
		theirs: &StageEntry,
		configured: Encoding,
	) -> Classified {
		let whole =
			|kind| Classified { kind, eol: LineEnding::Lf, final_newline: true, encoding: configured };
		let to_special = |s: &StageEntry| BinarySide {
			size:  s.size,
			mode:  s.mode,
			mime:  None,
			bytes: Arc::from(&[][..]),
		};
		let whole_files = || {
			whole(ConflictKind::Binary {
				ancestor: ancestor.map(to_special),
				left:     Some(to_special(ours)),
				right:    Some(to_special(theirs)),
			})
		};
		let is_special = |m: u32| m == MODE_GITLINK || m == MODE_SYMLINK;
		let any_special = is_special(ours.mode)
			|| is_special(theirs.mode)
			|| ancestor.is_some_and(|a| is_special(a.mode));
		let any_oversized =
			ours.oversized || theirs.oversized || ancestor.is_some_and(|a| a.oversized);
		if any_special || any_oversized {
			return whole_files();
		}

		let ours_bin = is_non_text(path, &ours.bytes);
		let theirs_bin = is_non_text(path, &theirs.bytes);
		let anc_bin = ancestor.map(|a| is_non_text(path, &a.bytes));

		// Check mixed binary/text across present non-empty sides.
		let any_bin = ours_bin || theirs_bin || anc_bin == Some(true);
		let any_text = (!ours_bin && !ours.bytes.is_empty())
			|| (!theirs_bin && !theirs.bytes.is_empty())
			|| ancestor.is_some_and(|a| anc_bin == Some(false) && !a.bytes.is_empty());
		if any_bin && any_text {
			return whole(ConflictKind::MixedBinaryText);
		}

		if any_bin {
			let anc_img = ancestor.map(|a| image_mime(&a.bytes));
			let ours_img = image_mime(&ours.bytes);
			let theirs_img = image_mime(&theirs.bytes);
			let all_within_limit = ours.size <= MAX_IMAGE_CONFLICT_BYTES
				&& theirs.size <= MAX_IMAGE_CONFLICT_BYTES
				&& ancestor.is_none_or(|a| a.size <= MAX_IMAGE_CONFLICT_BYTES);
			let all_images = ours_img.is_some()
				&& theirs_img.is_some()
				&& anc_img.as_ref().is_none_or(Option::is_some);

			let to_side = |s: &StageEntry, mime: Option<String>| BinarySide {
				size: s.size,
				mode: s.mode,
				mime,
				bytes: Arc::from(s.bytes.as_slice()),
			};

			if all_within_limit && all_images {
				return whole(ConflictKind::Image {
					ancestor: ancestor.map(|a| to_side(a, anc_img.flatten())),
					left:     Some(to_side(ours, ours_img)),
					right:    Some(to_side(theirs, theirs_img)),
				});
			}
			// Binary conflicts save via `Op::TakeConflictSide` directly from git
			// index stages, so never ship raw binary payloads through `MergeDoc`.
			return whole_files();
		}

		// Text conflict. Every byte must survive the trip through the resolver,
		// so text no candidate encoding can write back unchanged is a whole-file
		// choice.
		let empty: &[u8] = &[];
		let stages = [ancestor.map_or(empty, |a| &a.bytes), &ours.bytes, &theirs.bytes];
		let Some((encoding, texts)) = decode_exact(stages, configured) else {
			return whole_files();
		};
		let [anc_text, ours_text, theirs_text] = texts.each_ref().map(String::as_str);
		let eol = LineEnding::shared([anc_text, ours_text, theirs_text]);
		let ends = |text: &str| (!text.is_empty()).then(|| text.ends_with(eol.as_str()));
		let final_newline = match (ends(ours_text), ends(theirs_text)) {
			// The side that changed it wins, like any other change.
			(Some(ours), Some(theirs)) if ours != theirs => ends(anc_text).is_none_or(|base| !base),
			(ours, theirs) => ours.or(theirs).unwrap_or(true),
		};
		let mode_diverges = ours.mode != theirs.mode
			&& ancestor.is_none_or(|a| a.mode != ours.mode && a.mode != theirs.mode);

		let anc_lines = eol.split(anc_text);
		let ours_lines = eol.split(ours_text);
		let theirs_lines = eol.split(theirs_text);
		let (mut hunks, auto_resolved) = compute_diff3(&anc_lines, &ours_lines, &theirs_lines);
		let kind = if auto_resolved && !mode_diverges {
			let mut merged = Vec::new();
			for hunk in hunks {
				if let MergeHunk::Common(lines) = hunk {
					merged.extend(lines);
				}
			}
			ConflictKind::AutoResolvableText { resolved: join_lines(&merged, eol, final_newline) }
		} else {
			if auto_resolved {
				hunks = vec![MergeHunk::Conflict(ConflictChunk {
					left_lines:      ours_lines,
					right_lines:     theirs_lines,
					ancestor_lines:  anc_lines,
					output:          Vec::new(),
					has_been_edited: false,
					empty_selected:  None,
				})];
			}
			ConflictKind::Text { hunks }
		};
		Classified { kind, eol, final_newline, encoding }
	}

	/// Decodes `stages` with the encoding that writes every one of them back
	/// byte for byte: UTF-8 when they are UTF-8 beyond ASCII, else the
	/// configured one, else Windows-1252.
	fn decode_exact(stages: [&[u8]; 3], configured: Encoding) -> Option<(Encoding, [String; 3])> {
		let single_byte = matches!(configured, Encoding::Latin1 | Encoding::Windows1252);
		let utf8 = stages.iter().all(|b| std::str::from_utf8(b).is_ok());
		let encoding = if utf8 && !(single_byte && stages.iter().all(|b| b.is_ascii())) {
			Encoding::Utf8
		} else if single_byte {
			configured
		} else {
			Encoding::Windows1252
		};
		let texts = stages.map(|bytes| encoding.decode(bytes));
		texts
			.iter()
			.zip(stages)
			.all(|(text, bytes)| encode_text(text, encoding).is_some_and(|back| back == bytes))
			.then_some((encoding, texts))
	}

	/// Whether `bytes` is binary (contains a NUL byte in the probe prefix) or a
	/// raster image format. `.svg` files are XML text and resolve in the 3-way
	/// text editor, and so does any UTF-8 text that merely starts like an image
	/// (`BM…`).
	fn is_non_text(path: &str, bytes: &[u8]) -> bool {
		if bytes.is_empty() {
			return false;
		}
		if bytes[..bytes.len().min(BINARY_PROBE)].contains(&0) {
			return true;
		}
		if std::str::from_utf8(bytes).is_ok() || is_svg(path, bytes) {
			return false;
		}
		Format::sniff(bytes).is_some()
	}

	/// Recognizes displayable raster image formats via `stencil_image`.
	fn image_mime(bytes: &[u8]) -> Option<String> {
		let fmt = Format::sniff(bytes)?;
		let mime = match fmt {
			Format::Png => "image/png",
			Format::Jpeg => "image/jpeg",
			Format::Gif => "image/gif",
			Format::Webp => "image/webp",
			Format::Bmp => "image/bmp",
			Format::Ico => "image/x-icon",
			Format::Avif => "image/avif",
			Format::Tiff => "image/tiff",
			Format::Hdr => "image/vnd.radiance",
			_ => "application/octet-stream",
		};
		Some(mime.to_owned())
	}

	pub(super) fn is_svg(path: &str, bytes: &[u8]) -> bool {
		Path::new(path)
			.extension()
			.and_then(|e| e.to_str())
			.is_some_and(|ext| ext.eq_ignore_ascii_case("svg"))
			&& String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]).contains("<svg")
	}

	/// Resolves Left (`HEAD`) and Right
	/// (`MERGE_HEAD`/`REBASE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD`)
	/// commit metadata and branch labels for pane headers & hover cards.
	fn resolve_side_metadata(
		repo: &Repo,
		operation: Option<OperationKind>,
	) -> Result<(SideMeta, SideMeta), GitError> {
		let dir = repo.git_dir()?;
		let head_branch = crate::ops::current_branch(repo)?;
		let left_branch = match operation {
			Some(OperationKind::Rebase) => read_rebase_onto_label(repo, &dir).or(head_branch),
			_ => head_branch,
		};
		let left = commit_meta(repo, "HEAD", left_branch)?;

		let right = match operation {
			Some(OperationKind::Merge) => {
				let branch = read_merge_branch(&dir);
				commit_meta(repo, "MERGE_HEAD", branch)?
			},
			Some(OperationKind::Rebase) => {
				let branch = read_rebase_head_name(&dir);
				let rev = read_rebase_stopped_sha(&dir).unwrap_or_else(|| String::from("REBASE_HEAD"));
				commit_meta(repo, &rev, branch)?
			},
			Some(OperationKind::CherryPick) => commit_meta(repo, "CHERRY_PICK_HEAD", None)?,
			Some(OperationKind::Revert) => commit_meta(repo, "REVERT_HEAD", None)?,
			None => SideMeta {
				label: tr!("merge.applied-patch-or-stash").into_owned(),
				..SideMeta::default()
			},
		};
		Ok((left, right))
	}

	/// Reads commit metadata for `rev` via `git log -1`.
	fn commit_meta(repo: &Repo, rev: &str, branch: Option<String>) -> Result<SideMeta, GitError> {
		let out = match repo.git(&[
			"log",
			"-1",
			"--format=%H%x00%an%x00%ae%x00%at%x00%s",
			"--end-of-options",
			rev,
		]) {
			Ok(out) => out,
			Err(GitError::Failed { .. }) => {
				return Ok(SideMeta {
					branch: branch.clone(),
					label: branch.unwrap_or_else(|| tr!("merge.applied-patch-or-stash").into_owned()),
					..SideMeta::default()
				});
			},
			Err(err) => return Err(err),
		};
		let trimmed = out.trim_end_matches(['\r', '\n']);
		let mut parts = trimmed.split('\0');
		let oid = parts.next().map(str::to_owned).filter(|s| !s.is_empty());
		let author = parts.next().unwrap_or_default().to_owned();
		let email = parts.next().unwrap_or_default().to_owned();
		let time = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
		let subject = parts.next().unwrap_or_default().to_owned();
		let label = format_side_label(oid.as_deref(), branch.as_deref());
		Ok(SideMeta { oid, branch, author, email, time, subject, label })
	}

	fn format_side_label(oid: Option<&str>, branch: Option<&str>) -> String {
		match (oid.map(crate::model::short), branch) {
			(Some(sha), Some(branch)) => {
				tr!("merge.commit-on-branch", sha = sha, branch = branch)
			},
			(Some(sha), None) => tr!("merge.commit-sha", sha = sha),
			(None, Some(branch)) => branch.to_owned(),
			(None, None) => tr!("merge.applied-patch-or-stash").into_owned(),
		}
	}

	/// Parses branch name from `.git/MERGE_MSG` (e.g. `Merge branch 'feature'
	/// into main`).
	fn read_merge_branch(git_dir: &Path) -> Option<String> {
		let msg = std::fs::read_to_string(git_dir.join("MERGE_MSG")).ok()?;
		let first = msg.lines().next()?.trim();
		for prefix in ["Merge branch '", "Merge remote-tracking branch '", "Merge tag '"] {
			if let Some(rest) = first.strip_prefix(prefix)
				&& let Some((name, _)) = rest.split_once('\'')
			{
				return Some(name.to_owned());
			}
		}
		None
	}

	/// Reads the rebased branch name from `rebase-merge/head-name` or
	/// `rebase-apply/head-name`.
	fn read_rebase_head_name(git_dir: &Path) -> Option<String> {
		for rel in ["rebase-merge/head-name", "rebase-apply/head-name"] {
			if let Ok(raw) = std::fs::read_to_string(git_dir.join(rel)) {
				let trimmed = raw.trim();
				if !trimmed.is_empty() {
					return Some(
						trimmed
							.strip_prefix("refs/heads/")
							.unwrap_or(trimmed)
							.to_owned(),
					);
				}
			}
		}
		None
	}

	/// Reads the commit SHA currently being replayed during a rebase conflict.
	fn read_rebase_stopped_sha(git_dir: &Path) -> Option<String> {
		for rel in ["rebase-merge/stopped-sha", "rebase-apply/original-commit", "REBASE_HEAD"] {
			if let Ok(raw) = std::fs::read_to_string(git_dir.join(rel)) {
				let trimmed = raw.trim();
				if !trimmed.is_empty() {
					return Some(trimmed.to_owned());
				}
			}
		}
		None
	}

	/// Resolves the branch name pointing at `rebase-merge/onto` when available.
	fn read_rebase_onto_label(repo: &Repo, git_dir: &Path) -> Option<String> {
		let onto = std::fs::read_to_string(git_dir.join("rebase-merge/onto"))
			.or_else(|_| std::fs::read_to_string(git_dir.join("rebase-apply/onto")))
			.ok()?;
		let onto = onto.trim();
		if onto.is_empty() {
			return None;
		}
		let out = repo
			.git(&["name-rev", "--name-only", "--refs=refs/heads/*", onto])
			.ok()?;
		let name = out.trim();
		(!name.is_empty() && name != "undefined" && !name.contains('~') && !name.contains('^'))
			.then(|| name.to_owned())
	}
}

#[cfg(native)]
pub(crate) use native::conflict_stamp;
#[cfg(native)]
pub use native::read_conflict;

#[cfg(test)]
mod tests {
	use super::*;

	fn chunk() -> ConflictChunk {
		ConflictChunk {
			left_lines:      vec!["A1".into(), "A2".into()],
			right_lines:     vec!["B1".into()],
			ancestor_lines:  vec!["BASE".into()],
			output:          vec![],
			has_been_edited: false,
			empty_selected:  None,
		}
	}

	#[test]
	fn order_preserving_chunk_and_line_picking() {
		let mut c = chunk();
		assert!(c.has_unresolved_conflict());
		assert!(!c.chunk_checkbox(Diff3Side::Left));
		assert_eq!(c.output_display(), vec!["BASE".to_string()]);

		// Pick A then B -> A above B.
		c.take_chunk(Diff3Side::Left);
		c.take_chunk(Diff3Side::Right);
		assert_eq!(
			c.output
				.iter()
				.map(|p| p.content.as_str())
				.collect::<Vec<_>>(),
			vec!["A1", "A2", "B1"]
		);
		assert!(c.chunk_checkbox(Diff3Side::Left));
		assert!(c.chunk_checkbox(Diff3Side::Right));
		assert!(c.chunk_checkbox(Diff3Side::Left));
		assert!(!c.has_unresolved_conflict());

		// Pick B then A -> B above A.
		let mut c2 = chunk();
		c2.take_chunk(Diff3Side::Right);
		c2.take_chunk(Diff3Side::Left);
		assert_eq!(
			c2.output
				.iter()
				.map(|p| p.content.as_str())
				.collect::<Vec<_>>(),
			vec!["B1", "A1", "A2"]
		);

		// Line toggles.
		c.toggle_line(Diff3Side::Left, 0);
		assert!(!c.chunk_checkbox(Diff3Side::Left));
		assert!(!c.chunk_checkbox(Diff3Side::Left));
		c.toggle_line(Diff3Side::Left, 0);
		assert!(c.chunk_checkbox(Diff3Side::Left));

		// Taking a chunk again replaces existing picks from the same side (does
		// not duplicate).
		c.take_chunk(Diff3Side::Left);
		assert_eq!(
			c.output
				.iter()
				.filter(|p| p.side == Diff3Side::Left)
				.count(),
			2
		);
		// Untake clears that side.
		c.untake_chunk(Diff3Side::Left);
		assert!(c.output.iter().all(|p| p.side != Diff3Side::Left));
	}

	#[test]
	fn conflict_navigation_wraps() {
		assert_eq!(wrap_conflict_index(0, -1, 3), Some(2));
		assert_eq!(wrap_conflict_index(2, 1, 3), Some(0));
		assert_eq!(wrap_conflict_index(1, 1, 3), Some(2));
		assert_eq!(wrap_conflict_index(0, 1, 0), None);
	}

	#[test]
	fn proportional_scroll_mapping_tracks_hunks() {
		let (idx, frac) = map_scroll_position(&[10, 20, 10], &[5, 5], 0.125);
		assert_eq!(idx, 0);
		assert!((frac - 0.5).abs() < 1e-4);
		let (idx2, frac2) = map_scroll_position(&[10, 20, 10], &[5, 5], 0.625);
		assert_eq!(idx2, 1);
		assert!((frac2 - 0.75).abs() < 1e-4);
		assert_eq!(map_scroll_position(&[], &[1], 0.5), (0, 0.0));
	}

	#[test]
	fn save_prompts_and_validation() {
		assert_eq!(save_prompt(true, false, true, true), SavePrompt::TextUnresolvedPrompt);
		assert_eq!(save_prompt(false, false, true, true), SavePrompt::None);
		assert_eq!(save_prompt(false, true, false, true), SavePrompt::ImageAncestorPrompt);
		assert_eq!(save_prompt(false, true, true, true), SavePrompt::None);
		assert_eq!(validate_save(true, false, false), Err(SaveError::CannotSaveWithConflicts));
		assert_eq!(validate_save(true, false, true), Ok(()));
		assert_eq!(validate_save(false, false, false), Ok(()));
		assert_eq!(modify_delete_choices(true).len(), 4);
		assert_eq!(modify_delete_choices(false).len(), 3);
	}

	#[test]
	fn binary_selection_exclusive() {
		assert_eq!(
			select_binary_side(BinarySelection::None, Diff3Side::Left, true),
			BinarySelection::Left
		);
		assert_eq!(
			select_binary_side(BinarySelection::Left, Diff3Side::Right, true),
			BinarySelection::Right
		);
		assert_eq!(
			select_binary_side(BinarySelection::Right, Diff3Side::Right, false),
			BinarySelection::None
		);
		assert!(binary_has_unresolved(BinarySelection::None));
		assert!(!binary_has_unresolved(BinarySelection::Left));
	}

	#[test]
	fn layout_constants_match() {
		assert_eq!(VERTICAL_SPLIT_MIN_SIZE, 200.0);
		assert_eq!(BOTTOM_OUTPUT_INITIAL_SIZE_PERCENT, 60.0);
		assert_eq!(MAX_IMAGE_CONFLICT_BYTES, 10_000_000);
		assert_eq!(Diff3Side::Left.badge(), Some("A"));
		assert_eq!(Diff3Side::Right.badge(), Some("B"));
		assert_eq!(Diff3Side::Output.badge(), None);
	}

	#[test]
	fn diff3_clean_and_conflicting_regions() {
		let base = split_lines("a\nb\nc\nd\ne\n");
		let left = split_lines("a\nB_LEFT\nc\nd\ne\n");
		let right = split_lines("a\nb\nc\nD_RIGHT\ne\n");
		let (hunks, auto) = compute_diff3(&base, &left, &right);
		assert!(auto);
		assert_eq!(hunks, vec![MergeHunk::Common(split_lines("a\nB_LEFT\nc\nD_RIGHT\ne\n"))]);

		let right_clash = split_lines("a\nB_RIGHT\nc\nd\ne\n");
		let (hunks, auto) = compute_diff3(&base, &left, &right_clash);
		assert!(!auto);
		assert_eq!(hunks.len(), 3);
		assert_eq!(hunks[0], MergeHunk::Common(vec!["a".into()]));
		assert_eq!(hunks[2], MergeHunk::Common(vec!["c".into(), "d".into(), "e".into()]));
		let MergeHunk::Conflict(c) = &hunks[1] else {
			panic!("expected conflict hunk");
		};
		assert_eq!(c.ancestor_lines, vec!["b"]);
		assert_eq!(c.left_lines, vec!["B_LEFT"]);
		assert_eq!(c.right_lines, vec!["B_RIGHT"]);
	}

	#[test]
	fn render_output_markers_and_ai_resolution() {
		let mut c = chunk();
		assert_eq!(c.render_output(SaveChoice::SaveOutput, "main", "feat"), vec!["BASE".to_string()]);
		assert_eq!(c.render_output(SaveChoice::CreateConflictChunks, "main", "feat"), vec![
			"<<<<<<< main",
			"A1",
			"A2",
			"=======",
			"B1",
			">>>>>>> feat"
		]);

		c.apply_ai_resolution(&["A1".into(), "B1".into(), "CUSTOM".into()]);
		assert!(!c.has_unresolved_conflict());
		assert_eq!(c.output[0].side, Diff3Side::Left);
		assert!(!c.output[0].modified);
		assert_eq!(c.output[1].side, Diff3Side::Right);
		assert!(!c.output[1].modified);
		assert_eq!(c.output[2].side, Diff3Side::Output);
		assert!(c.output[2].modified);
		assert_eq!(c.midpoint_side_runs(), vec![(0, Diff3Side::Left), (1, Diff3Side::Right)]);
	}

	#[cfg(native)]
	#[test]
	fn temp_repo_conflict_extraction_and_resolution() {
		use crate::ops::{Op, execute, tests::TempRepo};

		let t = TempRepo::new();
		t.write("doc.txt", "line1\r\nbase\r\nline3\r\n");
		t.commit("base");

		t.git(&["checkout", "-q", "-b", "feature"]);
		t.write("doc.txt", "line1\r\nfeature\r\nline3\r\n");
		let feat_oid = t.commit("feature change");

		t.git(&["checkout", "-q", "main"]);
		t.write("doc.txt", "line1\r\nmain\r\nline3\r\n");
		let main_oid = t.commit("main change");

		// Trigger merge conflict.
		assert!(t.repo.git(&["merge", "feature"]).is_err());

		let mut doc = read_conflict(&t.repo, "doc.txt").unwrap();
		assert_eq!(doc.eol, LineEnding::CrLf);
		assert!(doc.final_newline);
		assert_eq!(doc.left.oid.as_deref(), Some(main_oid.as_str()));
		assert_eq!(doc.right.oid.as_deref(), Some(feat_oid.as_str()));
		assert_eq!(doc.left.branch.as_deref(), Some("main"));
		assert_eq!(doc.conflict_count(), 1);
		assert_eq!(doc.unresolved_count(BinarySelection::None), 1);

		// Pick A then B -> order-preserving resolution.
		doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Left);
		doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Right);
		assert_eq!(doc.unresolved_count(BinarySelection::None), 0);

		let bytes = doc
			.render_bytes(SaveChoice::SaveOutput, BinarySelection::None)
			.unwrap();
		assert_eq!(
			String::from_utf8(bytes.clone()).unwrap(),
			"line1\r\nmain\r\nfeature\r\nline3\r\n"
		);

		// Create user backup and .orig files and verify SaveConflictResolution
		// leaves both untouched while staging the resolved file.
		t.write("doc.txt~", "backup");
		t.write("doc.txt.orig", "orig");
		execute(&t.repo, &Op::SaveConflictResolution {
			path:     String::from("doc.txt"),
			content:  bytes,
			stage:    true,
			expected: doc.stamp.clone(),
		})
		.unwrap();
		assert!(t.repo.root.join("doc.txt~").exists());
		assert!(t.repo.root.join("doc.txt.orig").exists());
		assert!(t.repo.git(&["ls-files", "-u"]).unwrap().trim().is_empty());
		assert_eq!(t.read("doc.txt").unwrap(), "line1\r\nmain\r\nfeature\r\nline3\r\n");
	}

	#[cfg(native)]
	#[test]
	fn temp_repo_modify_delete_and_take_side_and_mark_all() {
		use crate::ops::{Op, execute, tests::TempRepo};

		let t = TempRepo::new();
		t.write("a.txt", "base\n");
		t.write("b.txt", "base\n");
		t.commit("base");

		t.git(&["checkout", "-q", "-b", "branch-del"]);
		std::fs::remove_file(t.repo.root.join("a.txt")).unwrap();
		t.write("b.txt", "theirs\n");
		t.commit("delete a and edit b");

		t.git(&["checkout", "-q", "main"]);
		t.write("a.txt", "modified on main\n");
		t.write("b.txt", "ours\n");
		t.commit("edit a and b");

		assert!(t.repo.git(&["merge", "branch-del"]).is_err());

		// a.txt is Modify/Delete with ancestor.
		let doc_a = read_conflict(&t.repo, "a.txt").unwrap();
		assert!(matches!(doc_a.kind, ConflictKind::ModifyDelete {
			has_ancestor: true,
			modified_side: Diff3Side::Left,
			..
		}));

		// Resolve a.txt by taking Base, b.txt by taking Theirs.
		execute(&t.repo, &Op::TakeConflictSide {
			path: String::from("a.txt"),
			side: ConflictSide::Base,
		})
		.unwrap();
		assert_eq!(t.read("a.txt").unwrap(), "base\n");

		execute(&t.repo, &Op::TakeConflictSide {
			path: String::from("b.txt"),
			side: ConflictSide::Theirs,
		})
		.unwrap();
		assert_eq!(t.read("b.txt").unwrap(), "theirs\n");
		assert!(t.repo.git(&["ls-files", "-u"]).unwrap().trim().is_empty());
	}

	#[cfg(native)]
	#[test]
	fn temp_repo_image_and_binary_conflict_classification() {
		use crate::ops::tests::TempRepo;

		// Minimal valid 1x1 PNG header + bytes.
		let png_a: Vec<u8> = vec![
			0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
			b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
			0x77, 0x53, 0xde,
		];
		let mut png_b = png_a.clone();
		png_b[29] = 0x91;

		let t = TempRepo::new();
		std::fs::write(t.repo.root.join("pic.png"), &png_a).unwrap();
		std::fs::write(t.repo.root.join("data.bin"), b"\x00\x01\x02base").unwrap();
		t.commit("base");

		t.git(&["checkout", "-q", "-b", "other"]);
		std::fs::write(t.repo.root.join("pic.png"), &png_b).unwrap();
		std::fs::write(t.repo.root.join("data.bin"), b"\x00\x01\x02theirs").unwrap();
		t.commit("other");

		t.git(&["checkout", "-q", "main"]);
		let mut png_c = png_a;
		png_c[29] = 0x92;
		std::fs::write(t.repo.root.join("pic.png"), &png_c).unwrap();
		std::fs::write(t.repo.root.join("data.bin"), b"\x00\x01\x02ours").unwrap();
		t.commit("main");

		assert!(t.repo.git(&["merge", "other"]).is_err());

		let img_doc = read_conflict(&t.repo, "pic.png").unwrap();
		assert!(matches!(img_doc.kind, ConflictKind::Image { .. }));

		let bin_doc = read_conflict(&t.repo, "data.bin").unwrap();
		assert!(matches!(bin_doc.kind, ConflictKind::Binary { .. }));
	}

	#[test]
	fn asymmetric_large_diff_does_not_oom() {
		let base = vec![String::from("base-line")];
		let left = vec![String::from("left-line")];
		let right: Vec<String> = (0..20_000).map(|i| format!("right-line-{i}")).collect();
		let (hunks, auto) = compute_diff3(&base, &left, &right);
		assert!(!auto);
		assert_eq!(hunks.len(), 1);
		let MergeHunk::Conflict(chunk) = &hunks[0] else {
			panic!("expected whole-file fallback conflict chunk");
		};
		assert_eq!(chunk.left_lines.len(), 1);
		assert_eq!(chunk.right_lines.len(), 20_000);
	}

	#[test]
	fn empty_side_and_unpick_state_machine() {
		let mut c = ConflictChunk {
			left_lines:      vec!["A1".into()],
			right_lines:     vec![],
			ancestor_lines:  vec!["BASE".into()],
			output:          vec![],
			has_been_edited: false,
			empty_selected:  None,
		};
		// Pick Left, then pick empty Right -> clears Left and resolves empty.
		c.take_chunk(Diff3Side::Left);
		assert!(!c.has_unresolved_conflict());
		assert!(c.chunk_checkbox(Diff3Side::Left));
		assert!(!c.chunk_checkbox(Diff3Side::Right));

		c.take_chunk(Diff3Side::Right);
		assert!(c.output.is_empty());
		assert_eq!(c.empty_selected, Some(Diff3Side::Right));
		assert!(!c.has_been_edited);
		assert!(c.chunk_checkbox(Diff3Side::Right));
		assert!(c.chunk_checkbox(Diff3Side::Right));
		assert!(!c.has_unresolved_conflict());
		assert!(c.output_display().is_empty());

		// Untaking empty Right restores unresolved state.
		c.untake_chunk(Diff3Side::Right);
		assert_eq!(c.empty_selected, None);
		assert!(c.has_unresolved_conflict());
		assert_eq!(c.output_display(), vec!["BASE".to_string()]);

		// Unpicking the last picked line clears has_been_edited unless
		// explicitly empty-selected.
		c.has_been_edited = true;
		c.toggle_line(Diff3Side::Left, 0);
		c.unpick_output_index(0);
		assert!(!c.has_been_edited);
		assert!(c.has_unresolved_conflict());
	}

	#[test]
	fn render_bytes_rejects_omitted_binary_payload() {
		let doc = MergeDoc {
			path:          String::from("huge.bin"),
			operation:     None,
			left:          SideMeta::default(),
			right:         SideMeta::default(),
			eol:           LineEnding::Lf,
			final_newline: true,
			encoding:      Encoding::Utf8,
			kind:          ConflictKind::Binary {
				ancestor: None,
				left:     Some(BinarySide {
					size:  100_000_000,
					mode:  0o100_644,
					mime:  None,
					bytes: Arc::from(&[][..]),
				}),
				right:    None,
			},
			stamp:         ConflictStamp::default(),
			edited:        false,
		};
		assert_eq!(
			doc.render_bytes(SaveChoice::SaveOutput, BinarySelection::Left),
			Err(SaveError::CannotSaveWithConflicts)
		);
	}

	/// Untouched lines come back byte for byte: mixed terminators, bytes that
	/// are no UTF-8, and the final newline the changing side dropped.
	#[cfg(native)]
	#[test]
	fn resolved_text_keeps_untouched_bytes() {
		use crate::ops::tests::TempRepo;

		let t = TempRepo::new();
		let write = |bytes: &[u8]| std::fs::write(t.repo.root.join("a.txt"), bytes).unwrap();
		write(b"caf\xe9\r\nlf\nbase\ntail\n");
		t.commit("base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		write(b"caf\xe9\r\nlf\ntheirs\ntail");
		t.commit("theirs");
		t.git(&["checkout", "-q", "main"]);
		write(b"caf\xe9\r\nlf\nours\ntail\n");
		t.commit("ours");
		assert!(t.repo.git(&["merge", "feature"]).is_err());

		let mut doc = read_conflict(&t.repo, "a.txt").unwrap();
		assert_eq!(doc.conflict_count(), 1);
		doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Right);
		let render = |doc: &MergeDoc| doc.render_bytes(SaveChoice::SaveOutput, BinarySelection::None);
		assert_eq!(render(&doc).unwrap(), b"caf\xe9\r\nlf\ntheirs\ntail");
		doc.conflict_mut(0)
			.unwrap()
			.edit_output(vec![String::from("\u{4e00}")]);
		assert_eq!(render(&doc), Err(SaveError::Unencodable));
	}

	/// A file stored with CRLF keeps it in the index and on disk, whatever
	/// `core.autocrlf` would do to a newly added one.
	#[cfg(native)]
	#[test]
	fn saving_keeps_stored_crlf_under_any_autocrlf() {
		use crate::ops::{Op, execute, tests::TempRepo};

		for autocrlf in ["false", "input", "true"] {
			let t = TempRepo::new();
			t.write("a.txt", "one\r\nbase\r\n");
			t.commit("base");
			t.git(&["checkout", "-q", "-b", "feature"]);
			t.write("a.txt", "one\r\ntheirs\r\n");
			t.commit("theirs");
			t.git(&["checkout", "-q", "main"]);
			t.write("a.txt", "one\r\nours\r\n");
			t.commit("ours");
			t.git(&["config", "core.autocrlf", autocrlf]);
			assert!(t.repo.git(&["merge", "feature"]).is_err());

			let mut doc = read_conflict(&t.repo, "a.txt").unwrap();
			assert_eq!((doc.eol, doc.edited), (LineEnding::CrLf, false), "{autocrlf}");
			doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Right);
			execute(&t.repo, &Op::SaveConflictResolution {
				path:     String::from("a.txt"),
				content:  doc
					.render_bytes(SaveChoice::SaveOutput, BinarySelection::None)
					.unwrap(),
				stage:    true,
				expected: doc.stamp.clone(),
			})
			.unwrap();
			let stored = t.repo.git(&["show", ":0:a.txt"]).unwrap();
			assert_eq!(stored, "one\r\ntheirs\r\n", "{autocrlf}");
			assert_eq!(t.read("a.txt").as_deref(), Some("one\r\ntheirs\r\n"), "{autocrlf}");
		}
	}

	/// A file resolved in another editor is told apart from git's own merge
	/// output, and changes its stamp.
	#[cfg(native)]
	#[test]
	fn work_done_outside_the_resolver_is_noticed() {
		use crate::ops::tests::TempRepo;

		let t = TempRepo::new();
		t.write("a.txt", "one\nbase\nthree\n");
		t.commit("base");
		t.git(&["checkout", "-q", "-b", "feature"]);
		t.write("a.txt", "one\ntheirs\nthree\n");
		t.commit("theirs");
		t.git(&["checkout", "-q", "main"]);
		t.write("a.txt", "one\nours\nthree\n");
		t.commit("ours");
		assert!(t.repo.git(&["merge", "feature"]).is_err());

		let doc = read_conflict(&t.repo, "a.txt").unwrap();
		assert!(!doc.edited);
		assert_eq!(conflict_stamp(&t.repo, "a.txt").unwrap(), doc.stamp);

		let merged = t.read("a.txt").unwrap();
		t.write("a.txt", &merged.replace("three", "three, by hand"));
		assert!(read_conflict(&t.repo, "a.txt").unwrap().edited);
		t.write("a.txt", "one\nboth\nthree\n");
		assert!(read_conflict(&t.repo, "a.txt").unwrap().edited);
		assert_ne!(conflict_stamp(&t.repo, "a.txt").unwrap(), doc.stamp);
	}

	#[cfg(native)]
	#[test]
	fn svg_classified_as_text_and_handles_multibyte_utf8() {
		use crate::ops::tests::TempRepo;

		// Multibyte UTF-8 right across byte 1024 must never panic in `is_svg`.
		let mut svg = String::from("<svg><!-- ");
		while svg.len() < 1023 {
			svg.push('a');
		}
		svg.push('é'); // 2-byte UTF-8 spanning byte 1023..1025
		svg.push_str(" --></svg>\n");
		assert!(native::is_svg("icon.svg", svg.as_bytes()));

		let t = TempRepo::new();
		t.write("icon.svg", "<svg><rect width=\"1\"/></svg>\n");
		t.commit("base");

		t.git(&["checkout", "-q", "-b", "other"]);
		t.write("icon.svg", "<svg><rect width=\"2\"/></svg>\n");
		t.commit("other");

		t.git(&["checkout", "-q", "main"]);
		t.write("icon.svg", "<svg><rect width=\"3\"/></svg>\n");
		t.commit("main");

		assert!(t.repo.git(&["merge", "other"]).is_err());
		let doc = read_conflict(&t.repo, "icon.svg").unwrap();
		assert!(matches!(doc.kind, ConflictKind::Text { .. }));
	}
}

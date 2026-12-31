//! Pure ref-panel geometry, filtering, Slot-1 icon resolution, indentation,
//! and multi-select eligibility rules.

/// Horizontal indentation step per folder nesting level (px).
pub const REF_ROW_INDENT: f32 = 15.0;
/// Base left padding of a depth-0 ref row (px).
pub const REF_ROW_BASE_PADDING: f32 = 10.0;
/// Panel width cutoff below which section headers switch to short titles (px).
pub const REF_SECTION_SHORT_TITLE_WIDTH: f32 = 235.0;
/// Counts `>= 100` render as `"99+"` in ahead/behind indicators and upstream
/// chips.
pub const AHEAD_BEHIND_CAP: u32 = 100;

/// Kinds of rows rendered inside ref-panel sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefRowKind {
	/// Local branch row.
	LocalBranch,
	/// Remote-tracking branch row.
	RemoteBranch,
	/// Collapsible slash-delimited folder row.
	Folder,
	/// Collapsible remote header row.
	RemoteHeader,
	/// Tag row or chip.
	Tag,
	/// Stash entry row.
	Stash,
	/// Linked worktree or checkout row.
	Worktree,
	/// Submodule row.
	Submodule,
	/// Saved filter row.
	Filter,
}

/// Seven-state submodule status encoded by Slot 1's icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum SubmoduleStatus {
	/// Newly added and not yet initialized.
	AddedUninitialized,
	/// Newly added and initialized.
	AddedInitialized,
	/// Submodule working directory was deleted on disk.
	DeletedFolder,
	/// Registered submodule is not initialized (`-`).
	Uninitialized,
	/// Submodule has local uncommitted changes or merge conflicts.
	Dirty,
	/// Submodule HEAD differs from the commit recorded in the superproject
	/// (`+`).
	OutOfSync,
	/// Submodule matches the recorded commit and is clean (` `).
	InSync,
}

/// Strict Slot-1 icon resolution output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot1Icon {
	/// Submodule status icon (7 possible states).
	Submodule(SubmoduleStatus),
	/// Drag-over target crosshairs.
	DragTarget,
	/// Inert 15px spacer.
	Blank,
	/// Solo indicator (soloed or in soloing mode).
	SoloDotCircle,
	/// Checked-out branch or worktree indicator.
	CheckedOut,
	/// No icon.
	None,
	/// Hidden-in-graph eye-slash.
	HiddenEyeSlash,
	/// Visible default: eye shown on hover.
	VisibleEye,
}

/// State inputs used to resolve the strict Slot-1 icon priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot1State {
	/// Submodule status when the row represents a submodule.
	pub submodule:             Option<SubmoduleStatus>,
	/// Whether a ref drag is currently hovering this row as a valid drop target.
	pub is_over_drag_target:   bool,
	/// Whether the row is a saved filter row.
	pub is_filter:             bool,
	/// Whether the ref panel is currently in soloing mode.
	pub is_left_panel_soloing: bool,
	/// Whether an ancestor folder or remote is hidden.
	pub is_parent_hidden:      bool,
	/// Whether an ancestor folder or remote is soloed.
	pub is_parent_soloed:      bool,
	/// Whether the row represents a pull request.
	pub is_pull_request:       bool,
	/// Whether this row itself is soloed.
	pub is_soloed:             bool,
	/// Whether this row is the active checked-out branch/worktree.
	pub is_checked_out:        bool,
	/// Whether this row kind supports hiding in the graph.
	pub can_be_hidden:         bool,
	/// Whether this row is currently hidden in the graph.
	pub is_hidden:             bool,
}

impl Default for Slot1State {
	fn default() -> Self {
		Self {
			submodule:             None,
			is_over_drag_target:   false,
			is_filter:             false,
			is_left_panel_soloing: false,
			is_parent_hidden:      false,
			is_parent_soloed:      false,
			is_pull_request:       false,
			is_soloed:             false,
			is_checked_out:        false,
			can_be_hidden:         true,
			is_hidden:             false,
		}
	}
}

/// Resolves the strict Slot-1 icon priority for a ref row.
pub const fn slot1_icon(state: Slot1State) -> Slot1Icon {
	// 1. Submodule status icon.
	if let Some(status) = state.submodule {
		return Slot1Icon::Submodule(status);
	}
	// 2. Drag-over target.
	if state.is_over_drag_target && !state.is_filter {
		return Slot1Icon::DragTarget;
	}
	// 3. Inert spacer: parent hidden while not soloing, parent soloed, or pull
	//    request rows.
	if (!state.is_left_panel_soloing && state.is_parent_hidden)
		|| state.is_parent_soloed
		|| state.is_pull_request
	{
		return Slot1Icon::Blank;
	}
	// 4. Soloed.
	if state.is_soloed {
		return Slot1Icon::SoloDotCircle;
	}
	// 5. In soloing mode but not soloed.
	if state.is_left_panel_soloing {
		return Slot1Icon::SoloDotCircle;
	}
	// 6. Checked out (cannot be hidden through Slot 1).
	if state.is_checked_out {
		return Slot1Icon::CheckedOut;
	}
	// 7. Row cannot be hidden.
	if !state.can_be_hidden {
		return Slot1Icon::None;
	}
	// 8. Hidden in graph.
	if state.is_hidden {
		return Slot1Icon::HiddenEyeSlash;
	}
	// 9. Default visible (eye appears on hover).
	Slot1Icon::VisibleEye
}

/// Ahead/behind display text (caps at `"99+"` for counts `>= 100`).
pub fn ahead_behind_label(count: u32) -> String {
	if count >= AHEAD_BEHIND_CAP {
		String::from("99+")
	} else {
		count.to_string()
	}
}

/// Linear row indentation (px): `base + depth * 15 + (is_in_remote ? 15 : 0)`.
pub fn row_indent_px(depth: usize, is_in_remote: bool, base_override: Option<f32>) -> f32 {
	base_override.unwrap_or(REF_ROW_BASE_PADDING)
		+ depth as f32 * REF_ROW_INDENT
		+ if is_in_remote { REF_ROW_INDENT } else { 0.0 }
}

/// Result of parsing a remote-qualified filter query (`<remote>/query` or
/// `<remote>:query`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualifiedQuery<'a> {
	/// Candidate remote prefix (callers union remote-scoped matches with global
	/// fuzzy matches).
	pub remote: Option<&'a str>,
	/// The query portion after the delimiter.
	pub needle: &'a str,
}

/// Splits `<remote>/query` or `<remote>:query`; anything else returns
/// `remote: None` with the trimmed global `needle`.
pub fn parse_qualified_query(query: &str) -> QualifiedQuery<'_> {
	let q = query.trim();
	if let Some(pos) = q.find(['/', ':']) {
		let (remote, rest) = q.split_at(pos);
		let needle = &rest[1..];
		if !remote.is_empty() && !needle.is_empty() {
			return QualifiedQuery { remote: Some(remote), needle };
		}
	}
	QualifiedQuery { remote: None, needle: q }
}

/// Fuzzy subsequence match score and matched character indices / byte ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
	/// Consecutive-streak score (`sum(2^k - 1)`).
	pub score:   i64,
	/// Zero-based character indices matched in the original haystack.
	pub indices: Vec<usize>,
	/// Merged contiguous UTF-8 byte ranges matched in the original haystack.
	pub ranges:  Vec<(usize, usize)>,
}

/// Zero-allocation case-insensitive subsequence check: returns `true` iff
/// `needle` is a case-insensitive subsequence of `haystack`.
#[must_use]
pub fn matches_fuzzy(haystack: &str, needle: &str) -> bool {
	if needle.is_empty() {
		return true;
	}
	if haystack.is_ascii() && needle.is_ascii() {
		let hb = haystack.as_bytes();
		let nb = needle.as_bytes();
		if nb.len() > hb.len() {
			return false;
		}
		let mut qi = 0usize;
		for &b in hb {
			if b.eq_ignore_ascii_case(&nb[qi]) {
				qi += 1;
				if qi == nb.len() {
					return true;
				}
			}
		}
		return false;
	}
	let mut needle_lower = needle.chars().flat_map(char::to_lowercase);
	let Some(mut want) = needle_lower.next() else {
		return true;
	};
	for ch in haystack.chars() {
		for lower in ch.to_lowercase() {
			if lower == want {
				match needle_lower.next() {
					Some(next) => want = next,
					None => return true,
				}
			}
		}
	}
	false
}

/// Case-insensitive subsequence fuzzy match returning both score and matched
/// character indices / UTF-8 byte ranges.
///
/// Returns `None` if `needle` is not a subsequence of `haystack`.
pub fn fuzzy_match_indices(haystack: &str, needle: &str) -> Option<FuzzyMatch> {
	if needle.is_empty() {
		return Some(FuzzyMatch { score: 0, indices: Vec::new(), ranges: Vec::new() });
	}
	if !matches_fuzzy(haystack, needle) {
		return None;
	}
	if haystack.is_ascii() && needle.is_ascii() {
		let hb = haystack.as_bytes();
		let nb = needle.as_bytes();
		let mut qi = 0usize;
		let mut last_match: Option<usize> = None;
		let mut streak: u32 = 0;
		let mut score: i64 = 0;
		let mut indices = Vec::with_capacity(nb.len());
		let mut ranges: Vec<(usize, usize)> = Vec::new();
		for (hi, &b) in hb.iter().enumerate() {
			if b.eq_ignore_ascii_case(&nb[qi]) {
				streak = if last_match == Some(hi.wrapping_sub(1)) {
					streak + 1
				} else {
					1
				};
				score += 1i64 << (streak - 1).min(30);
				last_match = Some(hi);
				indices.push(hi);
				if let Some(last) = ranges.last_mut()
					&& last.1 == hi
				{
					last.1 = hi + 1;
				} else {
					ranges.push((hi, hi + 1));
				}
				qi += 1;
				if qi == nb.len() {
					return Some(FuzzyMatch { score, indices, ranges });
				}
			}
		}
		return None;
	}
	let mut needle_lower = needle.chars().flat_map(char::to_lowercase);
	let Some(mut want) = needle_lower.next() else {
		return Some(FuzzyMatch { score: 0, indices: Vec::new(), ranges: Vec::new() });
	};
	let mut hi = 0usize;
	let mut last_match: Option<usize> = None;
	let mut streak: u32 = 0;
	let mut score: i64 = 0;
	let mut indices = Vec::with_capacity(needle.len());
	let mut ranges: Vec<(usize, usize)> = Vec::new();
	for (char_idx, (byte_start, ch)) in haystack.char_indices().enumerate() {
		let byte_end = byte_start + ch.len_utf8();
		for lower in ch.to_lowercase() {
			if lower == want {
				streak = if last_match == Some(hi.wrapping_sub(1)) {
					streak + 1
				} else {
					1
				};
				score += 1i64 << (streak - 1).min(30);
				last_match = Some(hi);
				if indices.last().copied() != Some(char_idx) {
					indices.push(char_idx);
				}
				if let Some(last) = ranges.last_mut()
					&& last.1 >= byte_start
				{
					last.1 = last.1.max(byte_end);
				} else {
					ranges.push((byte_start, byte_end));
				}
				match needle_lower.next() {
					Some(next) => want = next,
					None => return Some(FuzzyMatch { score, indices, ranges }),
				}
			}
			hi += 1;
		}
	}
	None
}

/// Case-insensitive subsequence fuzzy match with exponential consecutive-streak
/// scoring (`sum(2^k - 1)` over consecutive-match streaks).
///
/// Returns `None` if `needle` is not a subsequence of `haystack`.
pub fn fuzzy_match(haystack: &str, needle: &str) -> Option<i64> {
	if needle.is_empty() {
		return Some(0);
	}
	if haystack.is_ascii() && needle.is_ascii() {
		let hb = haystack.as_bytes();
		let nb = needle.as_bytes();
		if nb.len() > hb.len() {
			return None;
		}
		let mut qi = 0usize;
		let mut last_match: Option<usize> = None;
		let mut streak: u32 = 0;
		let mut score: i64 = 0;
		for (hi, &b) in hb.iter().enumerate() {
			if b.eq_ignore_ascii_case(&nb[qi]) {
				streak = if last_match == Some(hi.wrapping_sub(1)) {
					streak + 1
				} else {
					1
				};
				score += 1i64 << (streak - 1).min(30);
				last_match = Some(hi);
				qi += 1;
				if qi == nb.len() {
					return Some(score);
				}
			}
		}
		return None;
	}
	let mut needle_lower = needle.chars().flat_map(char::to_lowercase);
	let Some(mut want) = needle_lower.next() else {
		return Some(0);
	};
	let mut hi = 0usize;
	let mut last_match: Option<usize> = None;
	let mut streak: u32 = 0;
	let mut score: i64 = 0;
	for ch in haystack.chars() {
		for lower in ch.to_lowercase() {
			if lower == want {
				streak = if last_match == Some(hi.wrapping_sub(1)) {
					streak + 1
				} else {
					1
				};
				score += 1i64 << (streak - 1).min(30);
				last_match = Some(hi);
				match needle_lower.next() {
					Some(next) => want = next,
					None => return Some(score),
				}
			}
			hi += 1;
		}
	}
	None
}

/// Splits `haystack` into contiguous `(slice, matched)` highlight spans from a
/// fuzzy match against `needle`.
pub fn fuzzy_match_runs<'a>(
	haystack: &'a str,
	needle: &str,
) -> Option<(i64, Vec<(&'a str, bool)>)> {
	let matched = fuzzy_match_indices(haystack, needle)?;
	let mut runs = Vec::new();
	let mut cursor = 0usize;
	for (start, end) in matched.ranges {
		if start > cursor {
			runs.push((&haystack[cursor..start], false));
		}
		if end > start {
			runs.push((&haystack[start..end], true));
		}
		cursor = end;
	}
	if cursor < haystack.len() {
		runs.push((&haystack[cursor..], false));
	}
	Some((matched.score, runs))
}

/// Soloing overrides hiding in graph rev-walk: `is_soloing ? is_soloed :
/// !is_hidden`.
pub const fn ref_visible_in_graph(is_soloing: bool, is_soloed: bool, is_hidden: bool) -> bool {
	if is_soloing { is_soloed } else { !is_hidden }
}

/// Multi-select capability per row kind (`Cmd/Ctrl+Click` toggles;
/// `Shift+Click` range-selects).
pub const fn supports_multi_select(kind: RefRowKind) -> bool {
	matches!(kind, RefRowKind::LocalBranch | RefRowKind::Stash)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn slot1_priority_is_strict() {
		// Submodule status wins over everything.
		let s = Slot1State {
			submodule: Some(SubmoduleStatus::Dirty),
			is_over_drag_target: true,
			is_checked_out: true,
			..Default::default()
		};
		assert_eq!(slot1_icon(s), Slot1Icon::Submodule(SubmoduleStatus::Dirty));

		// Drag target wins over solo/checked-out, unless filter mode.
		let s = Slot1State { is_over_drag_target: true, is_checked_out: true, ..Default::default() };
		assert_eq!(slot1_icon(s), Slot1Icon::DragTarget);
		let s_filtered = Slot1State { is_filter: true, ..s };
		assert_eq!(slot1_icon(s_filtered), Slot1Icon::CheckedOut);

		// Parent hidden while not soloing -> inert Blank.
		let s = Slot1State { is_parent_hidden: true, is_hidden: true, ..Default::default() };
		assert_eq!(slot1_icon(s), Slot1Icon::Blank);

		// Soloed beats checked-out.
		let s = Slot1State { is_soloed: true, is_checked_out: true, ..Default::default() };
		assert_eq!(slot1_icon(s), Slot1Icon::SoloDotCircle);

		// Checked-out branch cannot show hide eye.
		let s = Slot1State { is_checked_out: true, is_hidden: true, ..Default::default() };
		assert_eq!(slot1_icon(s), Slot1Icon::CheckedOut);

		// Hidden vs visible.
		let hidden = Slot1State { is_hidden: true, ..Default::default() };
		assert_eq!(slot1_icon(hidden), Slot1Icon::HiddenEyeSlash);
		assert_eq!(slot1_icon(Slot1State::default()), Slot1Icon::VisibleEye);

		// cannot-be-hidden (e.g. worktree/team) -> None.
		let non_hideable = Slot1State { can_be_hidden: false, ..Default::default() };
		assert_eq!(slot1_icon(non_hideable), Slot1Icon::None);
	}

	#[test]
	fn ahead_behind_caps_at_99_plus() {
		assert_eq!(ahead_behind_label(0), "0");
		assert_eq!(ahead_behind_label(99), "99");
		assert_eq!(ahead_behind_label(100), "99+");
		assert_eq!(ahead_behind_label(5000), "99+");
	}

	#[test]
	fn fuzzy_match_is_subsequence_with_streak_bonus() {
		assert_eq!(fuzzy_match("", ""), Some(0));
		assert!(fuzzy_match("main", "mn").is_some());
		assert!(fuzzy_match("main", "xyz").is_none());
		assert_eq!(fuzzy_match("a", "a"), Some(1));
		let consecutive = fuzzy_match("ab", "ab").unwrap();
		let scattered = fuzzy_match("axb", "ab").unwrap();
		assert_eq!(consecutive, 3);
		assert_eq!(scattered, 2);
		assert_eq!(fuzzy_match("abcd", "abcd"), Some(15));
		assert!(
			consecutive > scattered,
			"consecutive {consecutive} should beat scattered {scattered}"
		);
		assert!(fuzzy_match("Feature/Login", "fl").is_some());

		let m = fuzzy_match_indices("feature/login", "fl").unwrap();
		assert_eq!(m.indices, vec![0, 8]);
		assert_eq!(m.ranges, vec![(0, 1), (8, 9)]);

		let (score, runs) = fuzzy_match_runs("feature/login", "feat").unwrap();
		assert_eq!(score, 15);
		assert_eq!(runs, vec![("feat", true), ("ure/login", false)]);
	}

	#[test]
	fn qualified_query_and_visibility_precedence() {
		let q = parse_qualified_query("origin/feature");
		assert_eq!(q.remote, Some("origin"));
		assert_eq!(q.needle, "feature");
		let q = parse_qualified_query("upstream:fix");
		assert_eq!(q.remote, Some("upstream"));
		assert_eq!(q.needle, "fix");
		let q = parse_qualified_query("plain");
		assert_eq!(q.remote, None);
		assert_eq!(q.needle, "plain");

		// Solo overrides hide.
		assert!(!ref_visible_in_graph(false, false, true));
		assert!(ref_visible_in_graph(false, false, false));
		assert!(ref_visible_in_graph(true, true, true));
		assert!(!ref_visible_in_graph(true, false, false));
	}

	#[test]
	fn row_indent_and_multi_select_rules() {
		assert_eq!(row_indent_px(0, false, None), 10.0);
		assert_eq!(row_indent_px(2, false, None), 40.0);
		assert_eq!(row_indent_px(5, false, None), 85.0);
		assert_eq!(row_indent_px(0, true, Some(40.0)), 55.0);
		assert!(supports_multi_select(RefRowKind::LocalBranch));
		assert!(supports_multi_select(RefRowKind::Stash));
		assert!(!supports_multi_select(RefRowKind::Tag));
	}
}

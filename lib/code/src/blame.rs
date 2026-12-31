//! Editor git blame state, incremental edit remapping, inline & gutter
//! formatting, and the gutter hover card.
//!
//! When the host feeds parsed blame entries ([`CodeView::set_blame`]), edits
//! to the document update those line entries incrementally via
//! [`BlameState::apply_splices`] (marking edited or inserted lines as
//! `"You · Uncommitted"` without re-running `git blame` on every keystroke).

use std::rc::Rc;

use stencil_textbuf::{ChangeSet, Rope};
use stencil_ui::{EventKind, NodeId, Tag, css::Property as P, ui};
use web_time::{SystemTime, UNIX_EPOCH};

use crate::{CodeAction, CodeView, Document, document::Splice, host};

/// Width of the blame gutter lane in cells (when gutter blame mode is active).
pub const BLAME_GUTTER_COLS: u32 = 20;

/// Maximum characters shown for the commit summary in an inline blame note.
const INLINE_SUMMARY_MAX: usize = 60;

/// Blame metadata for one document line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlameEntry {
	/// Full 40-char commit SHA (empty when uncommitted).
	pub sha:         Rc<str>,
	/// Author display name (`"You"` for uncommitted edits).
	pub author:      Rc<str>,
	/// Author email address (empty when uncommitted).
	pub author_mail: Rc<str>,
	/// Author timestamp (Unix seconds).
	pub author_time: i64,
	/// Commit summary (`"Uncommitted"` for uncommitted edits).
	pub summary:     Rc<str>,
	/// Whether this line is uncommitted / locally modified.
	pub uncommitted: bool,
}

impl BlameEntry {
	/// Entry synthesized for locally edited, inserted, or uncommitted lines.
	#[must_use]
	pub fn uncommitted(now_secs: i64) -> Self {
		Self {
			sha:         Rc::from(""),
			author:      Rc::from("You"),
			author_mail: Rc::from(""),
			author_time: now_secs,
			summary:     Rc::from("Uncommitted"),
			uncommitted: true,
		}
	}

	/// Short 7-character commit hash (empty when uncommitted).
	#[must_use]
	pub fn short_sha(&self) -> &str {
		if self.uncommitted {
			""
		} else {
			let end = self.sha.len().min(7);
			&self.sha[..end]
		}
	}

	/// Whether two adjacent lines belong to the same blame hunk.
	#[must_use]
	pub fn same_hunk(&self, other: &Self) -> bool {
		if self.uncommitted && other.uncommitted {
			true
		} else if self.uncommitted != other.uncommitted {
			false
		} else {
			self.sha == other.sha
		}
	}
}

/// Current wall-clock Unix seconds (works on native and wasm32 via `web_time`).
#[must_use]
pub fn now_unix_secs() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs().cast_signed())
}

/// Blame data and UI state owned by a [`CodeView`].
#[derive(Default)]
pub(crate) struct BlameState {
	/// Per-line blame entries (0-based document line).
	pub entries:   Vec<BlameEntry>,
	/// Show inline blame at the end of the primary caret's line.
	pub inline:    bool,
	/// Show the age-tinted blame lane in the gutter.
	pub gutter:    bool,
	/// Oldest committed timestamp in `entries` (for age tinting).
	pub min_time:  i64,
	/// Newest committed timestamp in `entries` (for age tinting).
	pub max_time:  i64,
	/// Currently open hover card: `(document line, card root NodeId)`.
	pub card:      Option<(usize, NodeId)>,
	/// Pointer is currently over the open hover card (keep it open).
	pub card_over: bool,
}

impl BlameState {
	/// Replaces the blame entries and recomputes the age tint range.
	pub fn set(&mut self, entries: Vec<BlameEntry>) {
		let mut min_t = i64::MAX;
		let mut max_t = i64::MIN;
		for e in &entries {
			if !e.uncommitted && e.author_time > 0 {
				min_t = min_t.min(e.author_time);
				max_t = max_t.max(e.author_time);
			}
		}
		if min_t > max_t {
			self.min_time = 0;
			self.max_time = 0;
		} else {
			self.min_time = min_t;
			self.max_time = max_t;
		}
		self.entries = entries;
	}

	/// Clears all blame data.
	pub fn clear(&mut self) {
		self.entries.clear();
		self.min_time = 0;
		self.max_time = 0;
	}

	/// Returns the blame entry for 0-based `line`.
	#[must_use]
	pub fn line(&self, line: usize) -> Option<&BlameEntry> {
		self.entries.get(line)
	}

	/// Incrementally maps blame entries through document line `splices`.
	///
	/// Lines replaced or inserted by an edit become `"You · Uncommitted"`
	/// while untouched lines above and below shift cleanly without re-running
	/// `git blame`.
	pub fn apply_splices(&mut self, splices: &[Splice], now_secs: i64) {
		if self.entries.is_empty() || splices.is_empty() {
			return;
		}
		let uncommitted = BlameEntry::uncommitted(now_secs);
		for s in splices {
			let start = s.at.min(self.entries.len());
			let end = s.at.saturating_add(s.removed).min(self.entries.len());
			self
				.entries
				.splice(start..end, std::iter::repeat_n(uncommitted.clone(), s.inserted));
		}
	}

	/// Computes normalized recency in `0.0..=1.0` (`1.0` = newest commit in
	/// file, `0.0` = oldest commit in file).
	#[must_use]
	pub fn heat(&self, entry: &BlameEntry) -> f32 {
		if entry.uncommitted {
			return 1.0;
		}
		age_heat(entry.author_time, self.min_time, self.max_time)
	}
}

/// Maps `entries` directly through a `ChangeSet` applied to `before` text,
/// marking touched/inserted lines as `"You · Uncommitted"`.
pub fn map_through_changeset(
	entries: &mut Vec<BlameEntry>,
	before: &Rope,
	changes: &ChangeSet,
	now_secs: i64,
) {
	if entries.is_empty() || changes.is_empty() {
		return;
	}
	let mut splices: Vec<Splice> = Vec::new();
	let mut delta: isize = 0;
	for edit in changes.edits() {
		let start_line = before.byte_to_line(edit.range.start.min(before.len()));
		let end_line = before.byte_to_line(edit.range.end.min(before.len()));
		let removed = end_line - start_line + 1;
		let added_newlines = edit.text.bytes().filter(|&b| b == b'\n').count();
		let inserted = 1 + added_newlines;
		let at = (start_line as isize + delta).max(0) as usize;
		splices.push(Splice { at, removed, inserted });
		delta += inserted as isize - removed as isize;
	}
	let uncommitted = BlameEntry::uncommitted(now_secs);
	for s in splices {
		let start = s.at.min(entries.len());
		let end = s.at.saturating_add(s.removed).min(entries.len());
		entries.splice(start..end, std::iter::repeat_n(uncommitted.clone(), s.inserted));
	}
}

/// Normalized age heat in `0.0..=1.0` (`1.0` = newest, `0.0` = oldest).
#[must_use]
pub fn age_heat(author_time: i64, min_time: i64, max_time: i64) -> f32 {
	if max_time <= min_time {
		return 0.5;
	}
	let span = (max_time - min_time) as f64;
	let pos = (author_time.saturating_sub(min_time)) as f64;
	(pos / span).clamp(0.0, 1.0) as f32
}

/// Formats an inline blame annotation for the end of the primary caret's line:
/// `"You · Uncommitted"` or `"Can · 3 days ago · Fix frame pacing"`.
#[must_use]
pub fn format_inline(entry: &BlameEntry, now_secs: i64) -> String {
	if entry.uncommitted {
		return String::from("You · Uncommitted");
	}
	let rel = format_relative_time(entry.author_time, now_secs);
	let author = if entry.author.is_empty() {
		"Unknown"
	} else {
		&entry.author
	};
	let summary = truncate_chars(entry.summary.trim(), INLINE_SUMMARY_MAX);
	if summary.is_empty() {
		format!("{author} · {rel}")
	} else {
		format!("{author} · {rel} · {summary}")
	}
}

/// Formats a compact gutter blame label fitting in `max_cols` cells
/// (e.g. `"Can · 3d"` or `"You · now"`).
#[must_use]
pub fn format_gutter(entry: &BlameEntry, now_secs: i64, max_cols: usize) -> String {
	if max_cols < 4 {
		return String::new();
	}
	let (author, rel) = if entry.uncommitted {
		("You", String::from("now"))
	} else {
		let name = first_name(if entry.author.is_empty() {
			"Unknown"
		} else {
			&entry.author
		});
		(name, format_relative_short(entry.author_time, now_secs))
	};
	let suffix_len = rel.chars().count() + 1; // space + rel
	let author_budget = max_cols.saturating_sub(suffix_len);
	let name = truncate_chars(author, author_budget);
	let name_len = name.chars().count();
	let gap = max_cols
		.saturating_sub(name_len + rel.chars().count())
		.max(1);
	let mut out = String::with_capacity(max_cols);
	out.push_str(&name);
	for _ in 0..gap {
		out.push(' ');
	}
	out.push_str(&rel);
	out
}

/// Returns the first whitespace-delimited token of an author name for compact
/// gutter labels.
fn first_name(author: &str) -> &str {
	author.split_whitespace().next().unwrap_or(author)
}

/// Truncates `s` to at most `max_chars` Unicode scalar values, adding `…` when
/// shortened.
fn truncate_chars(s: &str, max_chars: usize) -> String {
	if max_chars == 0 {
		return String::new();
	}
	let count = s.chars().count();
	if count <= max_chars {
		return s.to_owned();
	}
	if max_chars == 1 {
		return String::from("…");
	}
	let mut out: String = s.chars().take(max_chars - 1).collect();
	out.push('…');
	out
}

/// Human-readable relative time (`"just now"`, `"3 days ago"`, …).
#[must_use]
pub fn format_relative_time(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("just now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return if mins == 1 {
			String::from("1 min ago")
		} else {
			format!("{mins} mins ago")
		};
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return if hours == 1 {
			String::from("1 hour ago")
		} else {
			format!("{hours} hours ago")
		};
	}
	let days = delta / 86_400;
	if days < 30 {
		return if days == 1 {
			String::from("1 day ago")
		} else {
			format!("{days} days ago")
		};
	}
	let months = days / 30;
	if months < 12 {
		return if months == 1 {
			String::from("1 month ago")
		} else {
			format!("{months} months ago")
		};
	}
	let years = days / 365;
	if years <= 1 {
		String::from("1 year ago")
	} else {
		format!("{years} years ago")
	}
}

/// Compact relative time (`"now"`, `"5m"`, `"2h"`, `"3d"`, `"2mo"`, `"1y"`).
#[must_use]
pub fn format_relative_short(author_time: i64, now_secs: i64) -> String {
	let delta = now_secs.saturating_sub(author_time);
	if delta < 60 {
		return String::from("now");
	}
	let mins = delta / 60;
	if mins < 60 {
		return format!("{mins}m");
	}
	let hours = delta / 3_600;
	if hours < 24 {
		return format!("{hours}h");
	}
	let days = delta / 86_400;
	if days < 30 {
		return format!("{days}d");
	}
	let months = days / 30;
	if months < 12 {
		return format!("{months}mo");
	}
	let years = (days / 365).max(1);
	format!("{years}y")
}

/// Formats Unix timestamp `secs` as `YYYY-MM-DD HH:MM UTC` using Howard
/// Hinnant's civil-from-days algorithm (no external calendar dependency).
#[must_use]
pub fn format_utc_timestamp(secs: i64) -> String {
	let days = secs.div_euclid(86_400);
	let rem = secs.rem_euclid(86_400);
	let hour = rem / 3_600;
	let minute = (rem % 3_600) / 60;
	let z = days + 719_468;
	let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
	let doe = (z - era * 146_097) as u64;
	let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
	let y = yoe as i64 + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let m = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = y + i64::from(m <= 2);
	format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02} UTC")
}

impl CodeView {
	/// Feeds per-line git blame entries from the host.
	pub fn set_blame(&mut self, ui: &mut stencil_ui::Document, entries: Vec<BlameEntry>) {
		self.blame.set(entries);
		self.rows.stale = true;
		ui.mark_paint(self.nodes.text);
	}

	/// Clears any git blame data on this view.
	pub fn clear_blame(&mut self, ui: &mut stencil_ui::Document) {
		self.blame.clear();
		self.close_blame_card(ui);
		self.rows.stale = true;
		ui.mark_paint(self.nodes.text);
	}

	/// Whether inline git blame is enabled on this view.
	pub const fn blame_inline(&self) -> bool {
		self.blame.inline
	}

	/// Turns inline git blame (at the end of the primary caret's line) on or
	/// off.
	pub fn set_blame_inline(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if self.blame.inline != on {
			self.blame.inline = on;
			self.rows.stale = true;
			ui.mark_paint(self.nodes.text);
		}
	}

	/// Whether the gutter blame lane is enabled on this view.
	pub const fn blame_gutter(&self) -> bool {
		self.blame.gutter
	}

	/// Turns the gutter blame lane on or off.
	pub fn set_blame_gutter(&mut self, ui: &mut stencil_ui::Document, doc: &Document, on: bool) {
		if self.blame.gutter != on {
			self.blame.gutter = on;
			if !on {
				self.close_blame_card(ui);
			}
			self.apply_wrap(doc);
			self.rows.stale = true;
			self.layout(ui, doc);
		}
	}

	/// Width of the blame gutter lane in cells (`0` when gutter blame is off
	/// or hidden).
	pub(crate) fn blame_gutter_cols(&self) -> u32 {
		if self.blame.gutter && !self.text.glance && self.layout == crate::Layout::Block {
			BLAME_GUTTER_COLS
		} else {
			0
		}
	}

	/// Shows or hides the blame hover card for `line` (`None` closes unless
	/// the pointer is currently inside the card).
	pub(crate) fn hover_blame(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		line: Option<usize>,
	) {
		let line = line.filter(|&l| self.blame.gutter && self.blame.line(l).is_some());
		if line.is_none() && self.blame.card_over {
			return;
		}
		if self.blame.card.map(|(l, _)| l) == line {
			return;
		}
		self.close_blame_card(ui);
		let Some(line) = line else {
			return;
		};
		let Some(entry) = self.blame.line(line).cloned() else {
			return;
		};
		let root = self.nodes.root;
		let now = now_unix_secs();
		let rel = if entry.uncommitted {
			String::from("Uncommitted changes")
		} else {
			format!(
				"{} · {}",
				format_relative_time(entry.author_time, now),
				format_utc_timestamp(entry.author_time)
			)
		};
		let author_line = if entry.author_mail.is_empty() {
			entry.author.to_string()
		} else {
			format!("{} <{}>", entry.author, entry.author_mail)
		};
		let summary = entry.summary.to_string();
		let full_sha = entry.sha.to_string();
		let short = entry.short_sha().to_owned();
		let uncommitted = entry.uncommitted;

		let (mut head, mut author, mut time_el, mut summary_el) =
			(NodeId::default(), NodeId::default(), NodeId::default(), NodeId::default());
		let card_root = ui.create(Tag::Div);
		ui.append(root, card_root);
		ui!(patch ui, card_root =>
			<div class="ed-blame-card" role="dialog" aria-label={stencil_i18n::tr!("blame.commit")}>
				<div ref={&mut head} class="ed-blame-head">
					<span ref={&mut author} class="ed-blame-author"/>
				</div>
				<div ref={&mut time_el} class="ed-blame-time"/>
				<div ref={&mut summary_el} class="ed-blame-summary"/>
			</div>
		);
		ui.append_text(author, &author_line);
		ui.append_text(time_el, &rel);
		ui.append_text(summary_el, &summary);
		ui.on_event(card_root, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(card_root, EventKind::PointerEnter, move |ui, _| {
			host::run_view(ui, root, |_, view, _| view.blame.card_over = true);
		});
		ui.on_event(card_root, EventKind::PointerLeave, move |ui, _| {
			host::run_view(ui, root, |ui, view, _| {
				view.blame.card_over = false;
				view.close_blame_card(ui);
			});
		});
		if uncommitted {
			let span = ui.create(Tag::Span);
			ui.add_class(span, "ed-blame-sha");
			ui.add_class(span, "uncommitted");
			ui.append_text(span, "local");
			ui.append(head, span);
		} else {
			let span = ui.create(Tag::Span);
			ui.add_class(span, "ed-blame-sha");
			ui.set_attr(span, "title", full_sha.clone());
			ui.append_text(span, &short);
			ui.append(head, span);

			let actions = ui.create(Tag::Div);
			ui.add_class(actions, "ed-blame-actions");
			let open_btn = ui.create(Tag::Button);
			ui.add_class(open_btn, "ed-hb");
			ui.append_text(open_btn, &stencil_i18n::tr!("blame.open_commit"));
			ui.append(actions, open_btn);
			let sha_open = full_sha.clone();
			ui.on_event(open_btn, EventKind::Click, move |ui, _| {
				let sha = sha_open.clone();
				host::run_view(ui, root, move |ui, view, out| {
					view.blame.card_over = false;
					view.close_blame_card(ui);
					out.push(CodeAction::OpenCommit(sha));
				});
			});

			let copy_btn = ui.create(Tag::Button);
			ui.add_class(copy_btn, "ed-hb");
			ui.add_class(copy_btn, "quiet");
			ui.append_text(copy_btn, &stencil_i18n::tr!("blame.copy_sha"));
			ui.append(actions, copy_btn);
			let sha_copy = full_sha;
			ui.on_event(copy_btn, EventKind::Click, move |ui, _| {
				let sha = sha_copy.clone();
				host::run_view(ui, root, move |ui, view, _| {
					ui.copy(sha);
					view.blame.card_over = false;
					view.close_blame_card(ui);
				});
			});
			ui.append(card_root, actions);
		}
		self.blame.card = Some((line, card_root));
		self.place_blame_card(ui, doc);
	}

	/// Closes the blame hover card if open.
	pub(crate) fn close_blame_card(&mut self, ui: &mut stencil_ui::Document) {
		self.blame.card_over = false;
		if let Some((_, node)) = self.blame.card.take() {
			ui.remove(node);
		}
	}

	/// Positions the open blame hover card beside its hovered gutter line.
	pub(crate) fn place_blame_card(&self, ui: &mut stencil_ui::Document, doc: &Document) {
		let Some((line, node)) = self.blame.card else {
			return;
		};
		let Some(m) = self.font.metrics else {
			return;
		};
		let last = doc.text.len_lines().saturating_sub(1);
		let row = self.text.map.row_of(line.min(last));
		let y = (row as f64).mul_add(f64::from(m.h), -self.offset()) + f64::from(m.h) + 4.0;
		let left = f64::from(self.blame_gutter_cols()) * f64::from(m.w) + 6.0;
		let z = f64::from(ui.current_zoom(node)).max(0.01);
		// Flip above the row when near the bottom of the viewport.
		let max_y = (f64::from(self.text.size[1]) - 130.0 * z).max(4.0);
		let top = if y > max_y {
			((row as f64).mul_add(f64::from(m.h), -self.offset()) - 116.0 * z).max(4.0)
		} else {
			y.max(4.0)
		};
		ui.style(node).set(P::Left, left / z).set(P::Top, top / z);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_entry(sha: &str, author: &str, time: i64, summary: &str) -> BlameEntry {
		BlameEntry {
			sha:         Rc::from(sha),
			author:      Rc::from(author),
			author_mail: Rc::from("dev@example.com"),
			author_time: time,
			summary:     Rc::from(summary),
			uncommitted: false,
		}
	}

	#[test]
	fn splices_mark_edited_and_inserted_lines_uncommitted_without_shifting_untouched() {
		let mut state = BlameState::default();
		let a = sample_entry("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "Alice", 1_700_000_000, "A");
		let b = sample_entry("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "Bob", 1_700_100_000, "B");
		let c = sample_entry("cccccccccccccccccccccccccccccccccccccccc", "Carol", 1_700_200_000, "C");
		state.set(vec![a.clone(), b, c.clone()]);

		// Replace line 1 with two newly typed lines.
		state.apply_splices(&[Splice { at: 1, removed: 1, inserted: 2 }], 1_700_300_000);
		assert_eq!(state.entries.len(), 4);
		assert_eq!(state.entries[0], a);
		assert!(state.entries[1].uncommitted);
		assert_eq!(&*state.entries[1].author, "You");
		assert_eq!(&*state.entries[1].summary, "Uncommitted");
		assert!(state.entries[2].uncommitted);
		assert_eq!(state.entries[3], c);
	}

	#[test]
	fn changeset_remaps_edits_and_deletions() {
		let rope = Rope::from("line 0\nline 1\nline 2\nline 3");
		let mut entries = vec![
			sample_entry("1111111111111111111111111111111111111111", "A", 1_700_000_000, "s0"),
			sample_entry("2222222222222222222222222222222222222222", "B", 1_700_000_100, "s1"),
			sample_entry("3333333333333333333333333333333333333333", "C", 1_700_000_200, "s2"),
			sample_entry("4444444444444444444444444444444444444444", "D", 1_700_000_300, "s3"),
		];
		// Insert a newline and new text on line 1 (offset 7..13 is "line 1").
		let cs = ChangeSet::replace(rope.len(), 7..13, "edited\ninserted");
		map_through_changeset(&mut entries, &rope, &cs, 1_700_500_000);
		assert_eq!(entries.len(), 5);
		assert!(!entries[0].uncommitted);
		assert!(entries[1].uncommitted);
		assert!(entries[2].uncommitted);
		assert_eq!(&*entries[3].author, "C");
		assert_eq!(&*entries[4].author, "D");
	}

	#[test]
	fn inline_and_gutter_formatting() {
		let now = 1_700_259_200; // 3 days after 1_700_000_000
		let e = sample_entry(
			"1111111111111111111111111111111111111111",
			"Can",
			1_700_000_000,
			"Fix frame pacing",
		);
		assert_eq!(format_inline(&e, now), "Can · 3 days ago · Fix frame pacing");

		let un = BlameEntry::uncommitted(now);
		assert_eq!(format_inline(&un, now), "You · Uncommitted");

		let g = format_gutter(&e, now, 16);
		assert!(g.starts_with("Can"));
		assert!(g.ends_with("3d"));
		assert_eq!(g.chars().count(), 16);

		let ug = format_gutter(&un, now, 16);
		assert!(ug.starts_with("You"));
		assert!(ug.ends_with("now"));
	}

	#[test]
	fn utc_timestamp_and_age_heat() {
		assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00 UTC");
		assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14 22:13 UTC");
		assert!((age_heat(100, 100, 200) - 0.0).abs() < 1e-6);
		assert!((age_heat(150, 100, 200) - 0.5).abs() < 1e-6);
		assert!((age_heat(200, 100, 200) - 1.0).abs() < 1e-6);
	}
}

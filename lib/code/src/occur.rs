//! The selection's other occurrences: while the view holds one selection
//! of text on one line — not only blanks, at most [`limits::OCCUR_BYTES`] —
//! and find marks nothing, every other place that exact text appears is
//! tinted (case-sensitive; whole words only when the selection is a whole
//! word, [`query`]).
//!
//! The visible rows' occurrences come at once, from a scan of the rows'
//! bytes kept until the rows, the selection or the document change. Once
//! the selection has rested [`QUIET_MS`], a worker counts every occurrence
//! (`Full` tier, block views; at most [`limits::FIND_CAP`]) for the
//! scrollbar's ticks, and the visible ones come from that count from then
//! on. A new selection, an edit or find taking over drops both.

use std::ops::Range;

use stencil_textbuf::{
	Rope, Selections,
	search::{Matcher, Query},
	segment::is_word_char,
};
use stencil_thread::Wake;

use super::{CodeView, Layout};
use crate::{Document, find, limits, work::Handle};

/// Quiet time after the selection last changed before every occurrence is
/// counted (ms).
const QUIET_MS: f64 = 100.0;
/// Most occurrences kept for the visible rows (as find keeps).
const VISIBLE_CAP: usize = 4_096;

/// The query for the other occurrences of the selections `sels` of
/// `text`: the exact text of a lone selection on one line that is not only
/// blanks and at most [`limits::OCCUR_BYTES`], whole words only when it is
/// a whole word; `None` otherwise.
fn query(text: &Rope, sels: &Selections) -> Option<Query> {
	if sels.len() != 1 {
		return None;
	}
	let r = sels.primary().range();
	if r.is_empty()
		|| r.len() > limits::OCCUR_BYTES
		|| text.byte_to_line(r.start) != text.byte_to_line(r.end)
	{
		return None;
	}
	let pattern = text.text(r.clone()).into_owned();
	if pattern.chars().all(char::is_whitespace) {
		return None;
	}
	let word = whole_word(text, &r);
	Some(Query { pattern, case: true, word, regex: false, within: None })
}

/// Whether `r` of `text` is a whole word: word characters at both of its
/// ends and none just outside.
pub(super) fn whole_word(text: &Rope, r: &Range<usize>) -> bool {
	let word = |c: Option<char>| c.is_some_and(is_word_char);
	word(text.chars_at(r.start).next())
		&& word(text.chars_before(r.end).next())
		&& !word(text.chars_before(r.start).next())
		&& !word(text.chars_at(r.end).next())
}

/// What the occurrences are for.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
	/// The document's version.
	version: u64,
	/// The primary selection.
	range:   Range<usize>,
	/// The view holds one selection.
	single:  bool,
	/// Find marks a query's matches.
	find:    bool,
}

/// The occurrences of the selection (see the module docs).
#[derive(Default)]
pub struct Occur {
	/// What they are for; `None` before the first look.
	key:      Option<Key>,
	/// The selected text's matcher; `None`: nothing to mark.
	matcher:  Option<Matcher>,
	/// Length of the selected text (bytes).
	len:      usize,
	/// Occurrences in `span`, in order (the selection's own among them).
	visible:  Vec<Range<usize>>,
	/// The bytes `visible` covers.
	span:     Option<Range<usize>>,
	/// When the count starts (ms; 0: not waiting).
	due:      f64,
	/// The count running.
	counting: Option<Handle<(Vec<usize>, bool)>>,
	/// Every occurrence's start the count found, in order.
	starts:   Vec<usize>,
	/// The count finished.
	done:     bool,
	/// The count stopped at [`limits::FIND_CAP`].
	capped:   bool,
}

impl Occur {
	/// Starts over for `key` with `query` (`None`: nothing to mark); the
	/// count starts at `count_at` (`None`: never). True when ticks showed.
	fn reset(&mut self, key: Key, query: Option<&Query>, count_at: Option<f64>) -> bool {
		let ticked = self.done && !self.starts.is_empty();
		self.key = Some(key);
		self.matcher = query.and_then(|q| Matcher::new(q).ok());
		self.len = query.map_or_default(|q| q.pattern.len());
		self.visible.clear();
		self.span = None;
		self.counting = None;
		self.starts.clear();
		self.done = false;
		self.capped = false;
		self.due = count_at.filter(|_| self.matcher.is_some()).unwrap_or(0.0);
		ticked
	}

	/// Finds the occurrences in `span` of `text`, unless they are known
	/// (the same span, or a complete count).
	fn scan(&mut self, text: &Rope, span: Range<usize>) {
		if self.span.as_ref() == Some(&span) {
			return;
		}
		self.visible.clear();
		if let Some(m) = &self.matcher {
			if self.done && !self.capped {
				let len = self.len;
				let from = self.starts.partition_point(|&s| s < span.start);
				let starts = self.starts[from..].iter().take_while(|&&s| s < span.end);
				self
					.visible
					.extend(starts.take(VISIBLE_CAP).map(|&s| s..s + len));
			} else {
				self
					.visible
					.extend(m.matches(text, span.clone()).take(VISIBLE_CAP));
			}
		}
		self.span = Some(span);
	}

	/// Starts the count over `text` once due by `now`; the time to wake
	/// for it while it waits.
	fn start(&mut self, text: &Rope, now: f64, wake: Wake) -> Option<f64> {
		if self.due <= 0.0 {
			return None;
		}
		if now < self.due {
			return Some(self.due);
		}
		self.due = 0.0;
		if let Some(m) = &self.matcher {
			self.counting = Some(find::count(text, m.clone(), 0..text.len(), wake));
		}
		None
	}

	/// Pulls counted occurrences; true when the count finished (its ticks
	/// show).
	fn pull(&mut self) -> bool {
		let Some(handle) = &self.counting else {
			return false;
		};
		let (starts, capped) = (&mut self.starts, &mut self.capped);
		let done = handle.drain(|(batch, cap)| {
			starts.extend_from_slice(&batch);
			*capped |= cap;
		});
		if done {
			self.counting = None;
			self.done = true;
		}
		done
	}

	/// The occurrences in the visible rows, in order (the selection's own
	/// among them).
	pub(super) fn visible(&self) -> &[Range<usize>] {
		&self.visible
	}

	/// Occurrence starts for scrollbar ticks once counted, sampled evenly to
	/// at most `n`.
	pub(super) fn tick_starts(&self, n: usize) -> impl Iterator<Item = usize> + '_ {
		let starts: &[usize] = if self.done { &self.starts } else { &[] };
		let step = starts.len().div_ceil(n.max(1)).max(1);
		starts.iter().step_by(step).copied()
	}
}

impl CodeView {
	/// Brings the occurrences up to the selection, the document and find
	/// (starting over when any changed); true when they started over.
	fn refresh_occur(&mut self, ui: &mut stencil_ui::Document, doc: &Document) -> bool {
		let key = Key {
			version: doc.version,
			range:   self.sels.primary().range(),
			single:  self.sels.len() == 1,
			find:    self.search.find.marks_shown(),
		};
		if self.search.occur.key.as_ref() == Some(&key) {
			return false;
		}
		let q = (!key.find).then(|| query(&doc.text, &self.sels)).flatten();
		let count = (doc.meta.tier().occurrences() && self.layout == Layout::Block)
			.then_some(ui.now + QUIET_MS);
		if self.search.occur.reset(key, q.as_ref(), count) {
			self.sync_marks(ui, doc);
		}
		if self.search.occur.due > 0.0 {
			ui.wake_at(self.search.occur.due);
		}
		true
	}

	/// Finds the occurrences in `span` (the rows' bytes), first catching up
	/// with the selection and the document.
	pub(super) fn scan_occur(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		span: Range<usize>,
	) {
		self.refresh_occur(ui, doc);
		self.search.occur.scan(&doc.text, span);
	}

	/// Catches a change no layout saw, starts the count once the selection
	/// has rested and puts a finished count on the scrollbar.
	pub(super) fn step_occur(&mut self, ui: &mut stencil_ui::Document, doc: &Document, now: f64) {
		if self.refresh_occur(ui, doc) {
			self.layout(ui, doc);
		}
		if let Some(due) = self.search.occur.start(&doc.text, now, doc.waker().clone()) {
			ui.wake_at(due);
		}
		if self.search.occur.pull() {
			self.sync_marks(ui, doc);
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_textbuf::Selection;

	use super::*;

	/// The query for the selection `a..b` of `text`.
	fn of(text: &str, a: usize, b: usize) -> Option<Query> {
		query(&Rope::from(text), &Selections::single(Selection::new(a, b)))
	}

	#[test]
	fn a_whole_word_matches_whole_words_and_part_of_one_substrings() {
		let text = "let tags = tags_of(x); // tags";
		let q = of(text, 4, 8).expect("a word");
		assert_eq!((q.pattern.as_str(), q.word, q.case, q.regex), ("tags", true, true, false));
		let q = of(text, 5, 8).expect("part of a word");
		assert_eq!((q.pattern.as_str(), q.word), ("ags", false));
		// Punctuation at an end, or a word character just outside: not a
		// whole word.
		assert!(!of(text, 8, 11).expect("blank and `=`").word);
		assert!(!of(text, 11, 16).expect("runs into `_of`").word);
		assert!(of("tags", 0, 4).expect("the whole text").word, "the text's ends are boundaries");
		assert!(of("é_x é_x", 0, 4).expect("accents and `_`").word);
	}

	#[test]
	fn blanks_lines_carets_and_several_selections_mark_nothing() {
		let text = "fn a() {\n\t  \n}\nfn a() {}\n";
		assert!(of(text, 3, 3).is_none(), "a caret");
		assert!(of(text, 9, 12).is_none(), "only blanks");
		assert!(of(text, 0, 9).is_none(), "the line break");
		assert!(of(text, 0, 14).is_none(), "several lines");
		assert!(of(text, 0, 8).is_some(), "a whole line without its break");
		let two = Selections::new([Selection::new(0, 2), Selection::new(15, 17)], 0);
		assert!(query(&Rope::from(text), &two).is_none(), "several selections");
		let long = "x".repeat(limits::OCCUR_BYTES + 1);
		assert!(of(&long, 0, limits::OCCUR_BYTES).is_some(), "at the limit");
		assert!(of(&long, 0, limits::OCCUR_BYTES + 1).is_none(), "past it");
	}

	#[test]
	fn counted_starts_stand_in_for_the_scan_and_reset_drops_them() {
		let text = Rope::from("ab ab\nab\n");
		let q = of("ab ab\nab\n", 0, 2).expect("a word");
		let key = |version| Key { version, range: 0..2, single: true, find: false };
		let mut occ = Occur::default();
		assert!(!occ.reset(key(1), Some(&q), Some(5.0)));
		occ.scan(&text, 0..5);
		assert_eq!(occ.visible(), &[0..2, 3..5]);
		assert_eq!(occ.tick_starts(8).count(), 0, "no ticks before the count");
		(occ.starts, occ.done, occ.due) = (vec![0, 3, 6], true, 0.0);
		occ.scan(&text, 0..5);
		assert_eq!(occ.visible(), &[0..2, 3..5], "the same span is kept");
		occ.scan(&text, 3..8);
		assert_eq!(occ.visible(), &[3..5, 6..8], "from the count");
		assert_eq!(occ.tick_starts(2).collect::<Vec<_>>(), [0, 6], "sampled");
		assert!(occ.reset(key(2), Some(&q), None), "the ticks go");
		assert_eq!((occ.visible().len(), occ.due), (0, 0.0), "nothing until scanned, no count");
	}
}

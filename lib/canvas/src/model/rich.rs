//! Which words of a text are bold.
//!
//! A text is bold as a whole ([`TextStyle::bold`]) or in some of its words
//! ([`BoldSpans`], stored beside the text). [`Bold`] is both while the text
//! is edited: it follows what is typed and toggles what is selected.

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::TextStyle;

/// The byte ranges of a text set in bold: in order, apart, on char
/// boundaries. Serialized as `[[start, end], …]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<[usize; 2]>", into = "Vec<[usize; 2]>")]
pub struct BoldSpans(Vec<Range<usize>>);

impl From<Vec<[usize; 2]>> for BoldSpans {
	fn from(spans: Vec<[usize; 2]>) -> Self {
		Self::joined(spans.into_iter().map(|[start, end]| start..end).collect())
	}
}

impl From<BoldSpans> for Vec<[usize; 2]> {
	fn from(spans: BoldSpans) -> Self {
		spans.0.into_iter().map(|r| [r.start, r.end]).collect()
	}
}

impl BoldSpans {
	/// No bold words.
	pub const NONE: Self = Self(Vec::new());

	/// `spans` in order, empty ones dropped and touching ones made one.
	fn joined(mut spans: Vec<Range<usize>>) -> Self {
		spans.retain(|r| !r.is_empty());
		spans.sort_unstable_by_key(|r| r.start);
		spans.dedup_by(|next, last| {
			let touch = next.start <= last.end;
			if touch {
				last.end = last.end.max(next.end);
			}
			touch
		});
		Self(spans)
	}

	/// The ranges.
	#[must_use]
	pub fn ranges(&self) -> &[Range<usize>] {
		&self.0
	}

	/// Whether every byte of `range` is bold.
	fn covers(&self, range: &Range<usize>) -> bool {
		self
			.0
			.iter()
			.any(|r| r.start <= range.start && range.end <= r.end)
	}

	/// The spans outside `range`, those after it moved so it is `len` long,
	/// with all of that bold when `bold`.
	fn replaced(&self, range: &Range<usize>, len: usize, bold: bool) -> Self {
		let mut out = Vec::with_capacity(self.0.len() + 2);
		for r in &self.0 {
			out.push(r.start..r.end.min(range.start));
			if r.end > range.end {
				let moved = |at: usize| at - range.end + range.start + len;
				out.push(moved(r.start.max(range.end))..moved(r.end));
			}
		}
		if bold {
			out.push(range.start..range.start + len);
		}
		Self::joined(out)
	}

	/// Brings spans from outside into `text`, whose `style` turns bold when
	/// they are all of it.
	pub(super) fn sanitize(&mut self, text: &str, style: &mut TextStyle) {
		if self.0.is_empty() {
			return;
		}
		let inside = self
			.0
			.iter()
			.map(|r| text.floor_char_boundary(r.start)..text.floor_char_boundary(r.end))
			.collect();
		let bold = Bold { all: style.bold, spans: Self::joined(inside) };
		(style.bold, *self) = bold.settled(text);
	}
}

/// What of a text being edited is bold: all of it, whatever is typed
/// included, or some words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bold {
	/// All of it.
	all:   bool,
	/// The words, unless all of it is.
	spans: BoldSpans,
}

impl Bold {
	/// What `text` has bold.
	#[must_use]
	pub fn of(text: Styled<'_>) -> Self {
		Self { all: text.style.bold, spans: BoldSpans(text.bold.to_vec()) }
	}

	/// The bold words; none when all of the text is.
	#[must_use]
	pub fn ranges(&self) -> &[Range<usize>] {
		self.spans.ranges()
	}

	/// Whether every byte of `range` is bold.
	#[must_use]
	pub fn covers(&self, range: &Range<usize>) -> bool {
		self.all || self.spans.covers(range)
	}

	/// Makes `range` of a text `len` bytes long bold, or plain when all of
	/// it is bold. The whole text (an empty one too) turns bold as a whole.
	pub fn toggle(&mut self, range: Range<usize>, len: usize) {
		let whole = 0..len;
		let on = !self.covers(&range);
		if range == whole {
			*self = Self { all: on, spans: BoldSpans::NONE };
			return;
		}
		if self.all {
			*self = Self { all: false, spans: BoldSpans::joined(vec![whole.clone()]) };
		}
		self.spans = self.spans.replaced(&range, range.len(), on);
		if self.spans.covers(&whole) {
			*self = Self { all: true, spans: BoldSpans::NONE };
		}
	}

	/// Follows an edit replacing bytes `from..to` by `inserted` bytes: they
	/// are bold as the first char they replace was, else as the one before
	/// them is.
	pub fn edited(&mut self, from: usize, to: usize, inserted: usize) {
		let like = if from < to {
			from..from + 1
		} else {
			from.saturating_sub(1)..from
		};
		let bold = !like.is_empty() && self.spans.covers(&like);
		self.spans = self.spans.replaced(&(from..to), inserted, bold);
	}

	/// Follows the text from `old` to `new`, taken for one edit of what
	/// differs between them.
	pub fn follow(&mut self, old: &str, new: &str) {
		let same = |a: &str, b: &str, back: bool| -> usize {
			let same = |(a, b): &(char, char)| a == b;
			let len = |(c, _): (char, char)| c.len_utf8();
			if back {
				let pairs = a.chars().rev().zip(b.chars().rev());
				pairs.take_while(same).map(len).sum()
			} else {
				a.chars().zip(b.chars()).take_while(same).map(len).sum()
			}
		};
		let start = same(old, new, false);
		let tail = same(&old[start..], &new[start..], true);
		self.edited(start, old.len() - tail, new.len() - tail - start);
	}

	/// How `text` stores this: whether its style is bold, and its bold
	/// words when that does not say it all.
	#[must_use]
	pub fn settled(self, text: &str) -> (bool, BoldSpans) {
		let all = self.all || !text.is_empty() && self.spans.covers(&(0..text.len()));
		(all, if all { BoldSpans::NONE } else { self.spans })
	}
}

/// Text to lay out: what it says, its bold words and its style.
#[derive(Clone, Copy, Debug)]
pub struct Styled<'a> {
	/// The text.
	pub text:  &'a str,
	/// The bytes of it set in bold ([`BoldSpans::ranges`]).
	pub bold:  &'a [Range<usize>],
	/// How it looks.
	pub style: &'a TextStyle,
}

impl<'a> Styled<'a> {
	/// `text` in one style.
	#[must_use]
	pub const fn plain(text: &'a str, style: &'a TextStyle) -> Self {
		Self { text, bold: &[], style }
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const TEXT: &str = "Submit the report by Friday";
	const FRIDAY: Range<usize> = 21..27;

	/// `text` with its bold words between stars.
	fn shown(text: &str, bold: &Bold) -> String {
		let mut out = text.to_owned();
		for r in bold.ranges().iter().rev() {
			out.insert(r.end, '*');
			out.insert(r.start, '*');
		}
		out
	}

	#[test]
	fn toggling_makes_words_bold_and_plain_again() {
		let mut bold = Bold::default();
		bold.toggle(FRIDAY, TEXT.len());
		assert_eq!(shown(TEXT, &bold), "Submit the report by *Friday*");
		bold.toggle(0..6, TEXT.len());
		assert_eq!(shown(TEXT, &bold), "*Submit* the report by *Friday*");
		// Partly bold turns bold; a part of a bold run turns plain alone.
		bold.toggle(18..TEXT.len(), TEXT.len());
		assert_eq!(shown(TEXT, &bold), "*Submit* the report *by Friday*");
		bold.toggle(18..21, TEXT.len());
		bold.toggle(0..6, TEXT.len());
		assert_eq!(shown(TEXT, &bold), "Submit the report by *Friday*");
		bold.toggle(FRIDAY, TEXT.len());
		assert_eq!(bold, Bold::default());
	}

	#[test]
	fn a_word_of_an_all_bold_text_turns_plain_and_back() {
		let mut bold = Bold::default();
		bold.toggle(0..TEXT.len(), TEXT.len());
		assert_eq!(bold.clone().settled(TEXT), (true, BoldSpans::NONE));
		bold.toggle(FRIDAY, TEXT.len());
		assert_eq!(shown(TEXT, &bold), "*Submit the report by *Friday");
		bold.toggle(FRIDAY, TEXT.len());
		assert_eq!(bold.settled(TEXT), (true, BoldSpans::NONE));
	}

	#[test]
	fn bold_follows_what_is_typed() {
		let words = |text: &str, r: Range<usize>| {
			let mut bold = Bold::default();
			bold.toggle(r, text.len());
			bold
		};
		let edit = |from: usize, to: usize, by: &str| {
			let mut bold = words("by Friday, ok", 3..9);
			bold.edited(from, to, by.len());
			let mut text = String::from("by Friday, ok");
			text.replace_range(from..to, by);
			shown(&text, &bold)
		};
		assert_eq!(edit(0, 0, "due "), "due by *Friday*, ok", "before it");
		assert_eq!(edit(3, 3, "x"), "by x*Friday*, ok", "at its start: like the space before");
		assert_eq!(edit(5, 5, "é"), "by *Fréiday*, ok", "inside it");
		assert_eq!(edit(9, 9, "s"), "by *Fridays*, ok", "at its end: like the word");
		assert_eq!(edit(3, 9, "Monday"), "by *Monday*, ok", "over it");
		assert_eq!(edit(0, 5, "Sat"), "Sat*iday*, ok", "over its start from plain text");
		assert_eq!(edit(3, 9, ""), "by , ok");

		// Told only the texts, it finds what changed.
		let mut bold = words("by Friday", 3..9);
		bold.follow("by Friday", "due by Friday");
		assert_eq!(shown("due by Friday", &bold), "due by *Friday*");
		bold.follow("due by Friday", "due by Friday!");
		assert_eq!(shown("due by Friday!", &bold), "due by *Friday!*");
	}

	#[test]
	fn spans_from_outside_are_brought_into_the_text() {
		let read = |json: &str, text: &str| {
			let mut spans: BoldSpans = serde_json::from_str(json).expect("spans");
			let mut style = TextStyle::default();
			spans.sanitize(text, &mut style);
			(style.bold, Vec::from(spans))
		};
		assert_eq!(read("[[4,900],[2,3],[1,3],[9,5]]", "abcdef"), (false, vec![[1, 3], [4, 6]]));
		assert_eq!(read("[[2,3]]", "aéb"), (false, vec![[1, 3]]), "whole chars");
		assert_eq!(read("[[0,2],[2,99]]", "abcd"), (true, vec![]), "all of it");
		assert_eq!(read("[[0,2]]", ""), (false, vec![]));
	}
}

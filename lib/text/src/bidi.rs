//! UAX #9 bidirectional text over grapheme clusters: the paragraph's
//! embedding levels (resolved by `unicode-bidi`, rules P to I), and the line
//! rules L1 (white space and separators back to the paragraph level) and L2
//! (reversing runs from the highest level down to the lowest odd one).
//!
//! A left-to-right paragraph without a right-to-left character never gets
//! here: [`base_level`] returns `None` and layout keeps its plain
//! left-to-right path.

use unicode_bidi::{BidiClass, BidiInfo, Level};

/// Base direction of a paragraph (CSS `direction`, HTML `dir`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Direction {
	/// Left to right.
	#[default]
	Ltr,
	/// Right to left.
	Rtl,
	/// HTML `dir=auto`: the direction of the text's first strong character
	/// (left to right without one).
	Auto,
	/// CSS `unicode-bidi: bidi-override` left to right: logical order, every
	/// run shaped left to right (cell grids such as terminals).
	LtrOverride,
}

impl Direction {
	/// Whether a paragraph of `text` in this direction reads right to left
	/// (`Auto`: whether its first strong character is right to left), for
	/// mapping `text-align: start` / `end`.
	pub fn resolves_rtl(self, text: &str) -> bool {
		base_level(text, self).is_some_and(|level| level.is_rtl())
	}
}

/// How rule L1 treats a cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
	/// Keeps its resolved level.
	Keep,
	/// White space or isolate formatting: back to the paragraph level before
	/// a separator and at the line end.
	White,
	/// Segment or paragraph separator (tab, line break): always back to the
	/// paragraph level.
	Separator,
}

/// Whether original bidi class `class` is white space for rule L1 (white
/// space and isolate formatting characters).
pub const fn is_white(class: BidiClass) -> bool {
	matches!(
		class,
		BidiClass::WS | BidiClass::FSI | BidiClass::LRI | BidiClass::RLI | BidiClass::PDI
	)
}

/// Whether `text` holds a character that can open a right-to-left level in
/// a left-to-right paragraph: a right-to-left letter, an Arabic number, or a
/// right-to-left (or first-strong) embedding, override or isolate.
fn has_rtl(text: &str) -> bool {
	use BidiClass::{AL, AN, FSI, R, RLE, RLI, RLO};
	// Every such character is U+0590 or above, whose UTF-8 lead byte is 0xD6
	// or more (continuation bytes stay below): plain text skips the lookups.
	text.bytes().any(|b| b >= 0xd6)
		&& text.chars().any(|c| {
			c >= '\u{590}'
				&& matches!(unicode_bidi::bidi_class(c), R | AL | AN | RLE | RLO | RLI | FSI)
		})
}

/// The paragraph embedding level of `text` laid out in `direction`; `None`
/// when it lays out left to right as it is (no bidi work at all).
pub fn base_level(text: &str, direction: Direction) -> Option<Level> {
	match direction {
		Direction::Rtl => Some(Level::rtl()),
		Direction::LtrOverride => None,
		_ if !has_rtl(text) => None,
		Direction::Ltr => Some(Level::ltr()),
		Direction::Auto => {
			Some(if unicode_bidi::get_base_direction_full(text) == unicode_bidi::Direction::Rtl {
				Level::rtl()
			} else {
				Level::ltr()
			})
		},
	}
}

/// The direction of `c` when it is a strong character: a letter, not a digit,
/// a mark or punctuation.
pub fn strong(c: char) -> Option<Direction> {
	match unicode_bidi::bidi_class(c) {
		BidiClass::L => Some(Direction::Ltr),
		BidiClass::R | BidiClass::AL => Some(Direction::Rtl),
		_ => None,
	}
}

/// The embedding level of each cluster of `text` in a paragraph of level
/// `base` (rules P to I) and whether it is white space for rule L1. The
/// clusters lie between consecutive `starts`; an empty one takes `base`.
pub fn resolve(text: &str, starts: &[u32], base: Level) -> impl Iterator<Item = (u8, bool)> {
	let info = BidiInfo::new(text, Some(base));
	starts.array_windows().map(move |&[start, end]| {
		let at = start as usize;
		match info.levels.get(at) {
			Some(level) if end > start => (level.number(), is_white(info.original_classes[at])),
			_ => (base.number(), false),
		}
	})
}

/// How a line that is laid out on cells of its own, not by
/// [`layout`](crate::layout), reads: a terminal's row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CellOrder {
	/// The embedding level of each cell: right to left when odd.
	pub levels: Vec<u8>,
	/// The cells from left to right.
	pub visual: Vec<u32>,
}

/// Orders the cells of line `text`, which lie between consecutive `starts`
/// (byte offsets, the last one its end), as a paragraph read `rtl` or not.
pub fn order_cells(text: &str, starts: &[u32], rtl: bool) -> CellOrder {
	let base = if rtl { Level::rtl() } else { Level::ltr() };
	let (mut levels, white): (Vec<u8>, Vec<bool>) = resolve(text, starts, base).unzip();
	let class = |at: usize| if white[at] { Reset::White } else { Reset::Keep };
	reset(&mut levels, class, base.number());
	let mut visual = Vec::new();
	visual_order(&levels, &mut visual);
	CellOrder { levels, visual }
}

/// Rule L1 over one line's `levels` (logical order): separators, and the
/// white space before them or at the line's end, go back to paragraph level
/// `para`. `class(i)` classifies the line's `i`-th cluster.
pub fn reset(levels: &mut [u8], class: impl Fn(usize) -> Reset, para: u8) {
	let mut trailing = true;
	for (index, level) in levels.iter_mut().enumerate().rev() {
		match class(index) {
			Reset::Separator => {
				*level = para;
				trailing = true;
			},
			Reset::White if trailing => *level = para,
			Reset::White => {},
			Reset::Keep => trailing = false,
		}
	}
}

/// Rule L2: the visual order (left to right) of clusters at `levels`
/// (logical order) into `order`, as indices into `levels`.
pub fn visual_order(levels: &[u8], order: &mut Vec<u32>) {
	order.clear();
	order.extend(0..levels.len() as u32);
	let Some(lowest_odd) = levels.iter().copied().filter(|level| level % 2 == 1).min() else {
		// Even levels only: every reversal is undone by the next one down.
		return;
	};
	let highest = levels.iter().copied().max().unwrap_or(0);
	for level in (lowest_odd..=highest).rev() {
		let mut index = 0;
		while index < order.len() {
			if levels[order[index] as usize] < level {
				index += 1;
				continue;
			}
			let start = index;
			while index < order.len() && levels[order[index] as usize] >= level {
				index += 1;
			}
			order[start..index].reverse();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn order(levels: &[u8]) -> Vec<u32> {
		let mut out = Vec::new();
		visual_order(levels, &mut out);
		out
	}

	#[test]
	fn reorders_right_to_left_runs_and_nested_left_to_right_ones() {
		// "ab CDE f" with CDE right to left in a left-to-right paragraph.
		assert_eq!(order(&[0, 0, 1, 1, 1, 0]), [0, 1, 4, 3, 2, 5]);
		// A right-to-left paragraph "ab CD e" holding a left-to-right "CD":
		// the paragraph reads right to left, "CD" stays in reading order.
		assert_eq!(order(&[1, 1, 2, 2, 1]), [4, 2, 3, 1, 0]);
		// Even levels only (a left-to-right embedding) change nothing.
		assert_eq!(order(&[0, 2, 2, 0]), [0, 1, 2, 3]);
		assert_eq!(order(&[]), [] as [u32; 0]);
	}

	#[test]
	fn line_end_white_space_and_separators_take_the_paragraph_level() {
		use Reset::{Keep, Separator, White};
		let classes = [Keep, White, Separator, Keep, White, White];
		let mut levels = [2, 2, 2, 2, 2, 2];
		reset(&mut levels, |i| classes[i], 1);
		// The space before the tab, the tab and the trailing spaces reset; the
		// letters and nothing else keep their level.
		assert_eq!(levels, [2, 1, 1, 2, 1, 1]);
		let mut inner = [1, 1, 1];
		reset(&mut inner, |i| [Keep, White, Keep][i], 0);
		assert_eq!(inner, [1, 1, 1], "white space between letters keeps its level");
	}

	#[test]
	fn plain_left_to_right_text_skips_bidi() {
		assert_eq!(base_level("Canvas 日本語 🙂", Direction::Ltr), None);
		assert_eq!(base_level("Canvas", Direction::Auto), None);
		assert_eq!(base_level("Canvas", Direction::Rtl), Some(Level::rtl()));
		assert_eq!(base_level("abc שלום", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("مرحبا abc", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("abc \u{202b}x", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("abc שלום", Direction::LtrOverride), None);
	}

	#[test]
	fn cells_order_as_a_line_of_text_does() {
		// "ab CD " with CD right to left: the space at the end stays there.
		let starts = [0, 1, 2, 3, 5, 7, 8];
		let ltr = order_cells("ab אב ", &starts, false);
		assert_eq!((ltr.levels, ltr.visual), (vec![0, 0, 0, 1, 1, 0], vec![0, 1, 2, 4, 3, 5]));
		let rtl = order_cells("ab אב ", &starts, true);
		assert_eq!((rtl.levels, rtl.visual), (vec![2, 2, 1, 1, 1, 1], vec![5, 4, 3, 2, 0, 1]));
	}

	#[test]
	fn auto_takes_the_first_strong_character() {
		assert_eq!(base_level("12 שלום abc", Direction::Auto), Some(Level::rtl()));
		assert_eq!(base_level("abc שלום", Direction::Auto), Some(Level::ltr()));
		assert_eq!(base_level("مرحبا", Direction::Auto), Some(Level::rtl()));
	}

	#[test]
	fn strong_and_base_level_trigger_on_right_to_left_characters() {
		for c in ['a', '日'] {
			assert_eq!(strong(c), Some(Direction::Ltr), "{c:?}");
		}
		for c in ['א', 'ا', 'پ'] {
			assert_eq!(strong(c), Some(Direction::Rtl), "{c:?}");
		}
		for c in ['1', '١', '\u{064e}', '،', '\u{200d}'] {
			assert_eq!(strong(c), None, "{c:?}");
		}
		assert_eq!(base_level("abc", Direction::Ltr), None);
		assert_eq!(base_level("abc", Direction::Auto), None);
		assert_eq!(base_level("abc", Direction::Rtl), Some(Level::rtl()));
		assert_eq!(base_level("abc", Direction::LtrOverride), None);
		assert_eq!(base_level("مرحبا", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("مرحبا", Direction::Auto), Some(Level::rtl()));
		assert_eq!(base_level("abc שלום", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("١٢٣", Direction::Ltr), Some(Level::ltr()));
		assert_eq!(base_level("١٢٣", Direction::Rtl), Some(Level::rtl()));
		for text in ["\u{202b}x", "\u{202e}x", "\u{2067}x", "\u{2068}x"] {
			assert_eq!(base_level(text, Direction::Ltr), Some(Level::ltr()), "{text:?}");
		}
		for text in ["\u{202a}x", "\u{202d}x", "\u{2066}x"] {
			assert_eq!(base_level(text, Direction::Ltr), None, "{text:?}");
		}
	}

	#[test]
	fn visual_order_reverses_nested_levels() {
		assert_eq!(order(&[0, 1, 1, 0]), [0, 2, 1, 3]);
		assert_eq!(order(&[2, 2]), [0, 1]);
		assert_eq!(order(&[1, 3, 1]), [2, 1, 0]);
		assert_eq!(order(&[1, 1, 2, 2, 1]), [4, 2, 3, 1, 0]);
		assert_eq!(order(&[]), [] as [u32; 0]);
	}

	#[test]
	fn order_cells_keeps_numbers_and_empty_clusters() {
		let starts = |text: &str| {
			let mut starts: Vec<u32> = text.char_indices().map(|(at, _)| at as u32).collect();
			starts.push(text.len() as u32);
			starts
		};
		let order = order_cells("אב 1", &starts("אב 1"), true);
		assert_eq!(order.levels, [1, 1, 1, 2]);
		assert_eq!(order.visual, [3, 2, 1, 0]);
		let order = order_cells("אב ١٢", &starts("אב ١٢"), true);
		assert_eq!(order.visual, [3, 4, 2, 1, 0]);
		// An empty first cluster takes the paragraph base level.
		let order = order_cells("אב", &[0, 0, 4], true);
		assert_eq!(order.levels, [1, 1]);
		let order = order_cells("אב", &[0, 0, 4], false);
		assert_eq!(order.levels, [0, 1]);
		let empty = order_cells("", &[0], false);
		assert!(empty.levels.is_empty());
		assert!(empty.visual.is_empty());
	}

	#[test]
	fn reset_handles_inner_and_repeated_white_space() {
		use Reset::{Keep, Separator, White};
		let classes = [White, Separator, White, Keep];
		let mut levels = [2, 2, 2, 2];
		reset(&mut levels, |i| classes[i], 1);
		assert_eq!(levels, [1, 1, 2, 2]);
		reset(&mut [], |_| Keep, 1);
	}
}

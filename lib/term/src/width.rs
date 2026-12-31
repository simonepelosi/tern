//! Character and grapheme-cluster cell widths, kitty rules.
//!
//! Three questions decide how printed text reaches the grid:
//!
//! * [`char_width`] — how many cells one code point takes on its own: zero for
//!   combining marks, format characters, default-ignorables, controls and
//!   noncharacters; two for East Asian wide/fullwidth characters, emoji
//!   presentation and regional indicators; one otherwise. Ambiguous-width
//!   characters, private use and unassigned code points are all one cell wide,
//!   which is kitty's non-CJK default.
//! * [`Segmenter`] — whether a character joins the cell being built or starts a
//!   new one, i.e. UAX #29 extended grapheme clusters as kitty implements them:
//!   Hangul syllables, regional-indicator pairs, emoji ZWJ sequences, Indic
//!   conjuncts and the CR LF pair.
//! * [`cluster_width`] — the cells the finished cluster takes: the width of its
//!   first character, with U+FE0F adding a cell to a narrow emoji presentation
//!   base, U+FE0E removing one from a wide one, and Thai and Lao AM adding one
//!   to a narrow base ([`widens_narrow_cell`]).
//!
//! Widths are kitty's, from [`xutf::width_char`] and [`xutf::simple_width`].
//! Clustering uses xutf's extended grapheme clusters
//! ([`xutf::grapheme_indices_str`]), with kitty's own regional-indicator rule
//! on top: see [`Segmenter::step`].
//!
//! The integrator drives this per printed character, in this order:
//!
//! 1. `let continues = segmenter.step(c)`.
//! 2. If `continues` and the previous cell holds text, append `c` to that
//!    cell's cluster (the segmenter's answer decides *which* cell, the append
//!    is capped at [`MAX_CLUSTER_CHARS`]).
//! 3. Otherwise take `let width = char_width(c)`. A zero width character
//!    (`continues` may well be false: a soft hyphen or a lone combining mark
//!    breaks the cluster but still occupies no cell) is appended to the
//!    previous cell's cluster when there is one, and dropped when there is not.
//! 4. A width of one or two writes a new cell, whose cluster is the characters
//!    gathered since the last break; [`cluster_width`] gives the cells that
//!    cluster reserved, which differs from the first character's width only for
//!    the two variation selectors and Thai and Lao AM.

use std::cmp::Ordering;

/// The most code points one cell stores, a denial-of-service limit on how
/// many combining characters can be appended to a cell.
pub(crate) const MAX_CLUSTER_CHARS: usize = 24;

/// The cells a lone code point occupies: 0, 1 or 2.
///
/// Zero covers combining marks and format characters (including the variation
/// selectors), default-ignorable code points, controls and noncharacters, all
/// of which kitty treats as adding nothing to a cell.
#[must_use]
#[inline]
pub(crate) fn char_width(c: char) -> u8 {
	xutf::width_char(c) as u8
}

/// The cells `c` occupies when it is *simple* ([`xutf::simple_width`]), 0 when
/// it is not.
///
/// Simple characters never join each other, and after one the segmenter is in
/// the state the character alone would leave it in, so a run of them is
/// written a cell (or two) per character with no segmentation at all
/// ([`Segmenter::breaks_before_simple`]).
#[must_use]
#[inline]
pub(crate) fn simple_width(c: char) -> u8 {
	xutf::simple_width(c) as u8
}

/// Byte length of the marks after a simple `base` that can be stored with it
/// without changing its width or joining the next simple base. Stop *before*
/// a doubtful mark, or at the cell's length cap: the scalar loop will step the
/// remaining input, including characters the cap prevents it from storing.
#[inline]
pub(crate) fn neutral_marks(base: char, tail: &str) -> usize {
	let bytes = tail.as_bytes();
	let mut end = 0;
	let mut left = MAX_CLUSTER_CHARS - 1;
	// The Combining Diacritical Marks block (U+0300..U+036F) is all
	// zero-width Extend, with no Indic linkers or variation selectors. Its
	// UTF-8 pairs need neither decoding nor segmentation.
	while left > 0 {
		match bytes.get(end..) {
			Some([0xcc, _, ..] | [0xcd, 0x80..=0xaf, ..]) => {
				end += 2;
				left -= 1;
			},
			Some([0x80..=0xff, ..]) => return other_marks(base, tail, end, left),
			_ => break,
		}
	}
	end
}

/// Less common marks: ask the actual cluster, not just the character's
/// width. A virama or emoji joiner can admit the next base and needs the
/// full terminal segmentation path.
fn other_marks(base: char, tail: &str, mut end: usize, left: usize) -> usize {
	let mut chars = tail[end..].chars();
	let first = chars.next().expect("nonempty tail");
	if !width_neutral(first) {
		return end;
	}
	let mut cluster = xutf::Cluster::new(base);
	for mark in tail[..end].chars() {
		cluster.push(mark);
	}
	if cluster.push(first) && !cluster.joins_simple() {
		end += first.len_utf8();
		for mark in chars.take(left - 1) {
			if !width_neutral(mark) || !cluster.push(mark) || cluster.joins_simple() {
				break;
			}
			end += mark.len_utf8();
		}
	}
	end
}

/// Whether `c`, joining a one-cell cluster, widens it to two cells: Thai and
/// Lao AM (U+0E33, U+0EB3), the spacing marks with a width of their own, whose
/// SARA AA half takes the column the program printing them counts for it
/// (kitty's rule). xutf decides, as for the widths it measures: `c` is joined
/// to a plain one-cell base.
#[must_use]
#[inline]
pub(crate) fn widens_narrow_cell(c: char) -> bool {
	if c.is_ascii() {
		return false;
	}
	char_width(c) != 0 && {
		let mut cluster = xutf::Cluster::new('a');
		cluster.push(c) && cluster.width() == 2
	}
}

/// A mark still needs a grapheme check, but neither presentation selector may
/// be batched even when it joins: the terminal can change the cell's width.
#[inline]
pub(crate) fn width_neutral(c: char) -> bool {
	!matches!(c, '\u{fe0e}' | '\u{fe0f}') && char_width(c) == 0
}

/// Whether `c` is one of the 26 regional indicator symbols (U+1F1E6…U+1F1FF),
/// which kitty pairs into flag clusters.
fn is_regional_indicator(c: char) -> bool {
	('\u{1f1e6}'..='\u{1f1ff}').contains(&c)
}

/// Whether `c` is a control character for segmentation, one of kitty's CR, LF
/// and Control classes: clusters break on both sides of these (UAX #29 GB4,
/// GB5, GB3).
fn in_control_class(c: char) -> bool {
	in_ranges(&CONTROL_CLASS, c as u32)
}

/// What the previous character left for kitty's regional-indicator rule; see
/// [`Segmenter::step`].
#[derive(Clone, Copy)]
enum Ri {
	/// The previous character was not a regional indicator.
	Other,
	/// The previous character was a regional indicator that started a cluster
	/// (its pair, if any, was already taken), so the next one starts a cluster
	/// too.
	Plain,
	/// The previous character was a regional indicator waiting for its pair.
	Pending,
}

/// Splits the text printed at the cursor into cells.
///
/// One instance follows the cell currently being built: [`step`](Self::step)
/// is called for every character, including ones that break the cluster, and
/// the answer says whether the character continues the previous one's cell.
/// [`reset`](Self::reset) starts a new cell (a cursor move, an erase, …).
///
/// xutf's incremental [`xutf::Cluster`] follows the last UAX #29 cluster of
/// the characters stepped, so a character costs one table lookup and no
/// allocation.
pub(crate) struct Segmenter {
	cluster: Option<xutf::Cluster>,
	prev:    Option<char>,
	ri:      Ri,
}

impl Segmenter {
	/// A segmenter at the start of a cell.
	pub(crate) const fn new() -> Self {
		Self { cluster: None, prev: None, ri: Ri::Other }
	}

	/// Forget the cluster, ready for the first character of the next cell.
	pub(crate) const fn reset(&mut self) {
		self.cluster = None;
		self.prev = None;
		self.ri = Ri::Other;
	}

	/// Add `c`, returning whether it continues the cell being built (false:
	/// it starts a new one).
	///
	/// The first character of a cell always continues it: there is no break
	/// before the character that starts a cell.
	#[inline]
	pub(crate) fn step(&mut self, c: char) -> bool {
		// A later character continues the cluster unless xutf starts a new
		// one with it: the last cluster of what was stepped, which kitty's
		// attaching a character that starts one anyway can leave behind a
		// few others.
		let base = match &mut self.cluster {
			None => {
				self.cluster = Some(xutf::Cluster::new(c));
				true
			},
			Some(cluster) => {
				cluster.push(c) || {
					*cluster = xutf::Cluster::new(c);
					false
				}
			},
		};
		let continues = if is_regional_indicator(c) {
			self.regional_indicator(base)
		} else {
			self.ri = Ri::Other;
			base
		};
		self.prev = Some(c);
		continues
	}

	/// kitty's regional-indicator rule, which its own segmenter implements by
	/// rewriting the indicator to a "waiting for its pair" state *inside* the
	/// branch that reacts to an indicator. A break caused earlier — by a
	/// control character before the indicator, or by a prepend character that
	/// the indicator joins — skips that branch, so the indicator starts the run
	/// unpaired and the pair forms one indicator later. UAX #29 instead counts
	/// the indicators of a run regardless of what opened it, which is what xutf
	/// implements, so the indicator decisions are made here instead.
	fn regional_indicator(&mut self, base: bool) -> bool {
		let (continues, next) = match self.ri {
			// The previous indicator waited for its pair.
			Ri::Pending => (true, Ri::Plain),
			// That pair was this one: a new pair starts after it.
			Ri::Plain => (false, Ri::Pending),
			// The first character of the cell waits for a pair (an
			// indicator at the start is made pending).
			Ri::Other if self.prev.is_none() => (true, Ri::Pending),
			// A prepend character joins the indicator without pairing it.
			Ri::Other if base => (true, Ri::Plain),
			// A control character before it breaks the run but leaves it
			// unpaired.
			Ri::Other if self.prev.is_some_and(in_control_class) => (false, Ri::Plain),
			// Anything else starts a run that pairs from here.
			Ri::Other => (false, Ri::Pending),
		};
		self.ri = next;
		continues
	}

	/// Whether a [`simple_width`] character steps as the start of a new cell:
	/// no simple character can join the cluster
	/// ([`xutf::Cluster::joins_simple`]), as after another simple character
	/// or a base and its combining marks. False for a segmenter nothing was
	/// stepped into, which takes any character as its cell's first.
	#[inline]
	pub(crate) fn breaks_before_simple(&self) -> bool {
		self.cluster.is_some_and(|cluster| !cluster.joins_simple())
	}

	/// Whether `c` would continue the cell being built, without adding it.
	pub(crate) fn peek(&mut self, c: char) -> bool {
		let (cluster, prev, ri) = (self.cluster, self.prev, self.ri);
		let continues = self.step(c);
		self.cluster = cluster;
		self.prev = prev;
		self.ri = ri;
		continues
	}
}

/// The cells the grapheme cluster `cluster` occupies: 0, 1 or 2.
///
/// This is the width of the cluster's first character — later characters of a
/// cluster never add a cell — except that U+FE0F turns a one-cell emoji
/// presentation base into a two-cell one, U+FE0E turns a two-cell one back
/// into a one-cell one, and Thai or Lao AM turns a one-cell base into a
/// two-cell one ([`widens_narrow_cell`]). `cluster` is expected to be a single
/// cluster, as delimited by [`Segmenter`]; anything longer is reported as at
/// most two cells.
#[must_use]
pub(crate) fn cluster_width(cluster: &str) -> u8 {
	let mut segmenter = Segmenter::new();
	let mut prev = None;
	let mut prev_width = 0;
	let mut can_combine = false;
	let mut total: u8 = 0;
	for c in cluster.chars() {
		if segmenter.step(c) && can_combine {
			// A character that continues the cell adds nothing, but the two
			// variation selectors change the width of the base before them,
			// and Thai and Lao AM widen a narrow one.
			match c {
				'\u{fe0f}' if prev.is_some_and(xutf::is_emoji_presentation_base) && prev_width == 1 => {
					total = (total + 1).min(2);
					prev_width = 2;
				},
				'\u{fe0e}' if prev.is_some_and(xutf::is_emoji_presentation_base) && prev_width == 2 => {
					total = total.saturating_sub(1);
					prev_width = 1;
				},
				'\u{fe0f}' | '\u{fe0e}' => prev_width = 0,
				_ if prev_width == 1 && widens_narrow_cell(c) => {
					total = (total + 1).min(2);
					prev_width = 2;
				},
				_ => {},
			}
		} else {
			prev_width = char_width(c);
			total = (total + prev_width).min(2);
			can_combine = true;
		}
		prev = Some(c);
	}
	total.min(2)
}

/// Whether `cp` falls inside a range of the sorted, disjoint table.
fn in_ranges(table: &[(u32, u32)], cp: u32) -> bool {
	let cmp = |&(first, last)| {
		if cp < first {
			Ordering::Greater
		} else if cp > last {
			Ordering::Less
		} else {
			Ordering::Equal
		}
	};
	table.binary_search_by(cmp).is_ok()
}

/// kitty's CR, LF and Control grapheme break classes, as sorted, disjoint
/// `(first, last)` ranges: the C0 and C1 controls (CR and LF among them), the
/// `Cf` format characters, the line and paragraph separators, and the tag and
/// other default-ignorable ranges — without U+200C and U+200D (which extend a
/// cluster) and the prepend characters. Only kitty's regional-indicator rule
/// needs them.
const CONTROL_CLASS: [(u32, u32); 17] = [
	(0x0, 0x1f),
	(0x7f, 0x9f),
	(0xad, 0xad),
	(0x61c, 0x61c),
	(0x180e, 0x180e),
	(0x200b, 0x200b),
	(0x200e, 0x200f),
	(0x2028, 0x202e),
	(0x2060, 0x206f),
	(0xfeff, 0xfeff),
	(0xfff0, 0xfffb),
	(0x13430, 0x1343f),
	(0x1bca0, 0x1bca3),
	(0x1d173, 0x1d17a),
	(0xe0000, 0xe001f),
	(0xe0080, 0xe00ff),
	(0xe01f0, 0xe0fff),
];

#[cfg(test)]
mod tests {
	use super::*;

	/// The characters the tests build clusters from, spelled out.
	const A: char = 'a';
	const COMBINING_ACUTE: char = '\u{301}';
	const SOFT_HYPHEN: char = '\u{ad}';
	const VS15: char = '\u{fe0e}';
	const VS16: char = '\u{fe0f}';
	const ZWJ: char = '\u{200d}';
	const HEART: char = '\u{2764}';
	const GRINNING: char = '\u{1f600}';

	/// The ASCII fast paths write printable ASCII a cell per byte.
	#[test]
	fn printable_ascii_is_simple() {
		for c in (0x20..0x7f).map(char::from) {
			assert_eq!(simple_width(c), 1, "{c:?}");
		}
	}

	#[test]
	fn simple_characters_never_join_a_cell() {
		// Letters, CJK, Hangul syllables, an Indic consonant, emoji, private
		// use and unassigned code points are simple.
		let simple = ['a', 'é', '中', '가', '각', 'क', GRINNING, '\u{e000}', '\u{50000}', 'ア'];
		for c in simple {
			assert_ne!(simple_width(c), 0, "{c:?}");
		}
		// Joiners, marks, controls, prepend characters, conjoining jamo and
		// regional indicators are not.
		for c in [
			COMBINING_ACUTE,
			ZWJ,
			VS16,
			'\u{85}',
			'\u{600}',
			'\u{d4e}',
			'\u{1100}',
			'\u{1161}',
			'\u{11a8}',
			'\u{1f1e6}',
			'\u{903}',
		] {
			assert_eq!(simple_width(c), 0, "{c:?}");
		}
		// Every pair breaks, whatever joined the first one's cluster.
		for prefix in ["", "\u{600}", "\u{1f600}\u{200d}", "\u{1100}"] {
			for &a in &simple {
				for &b in &simple {
					let mut segmenter = Segmenter::new();
					for c in prefix.chars() {
						segmenter.step(c);
					}
					segmenter.step(a);
					assert!(segmenter.breaks_before_simple());
					assert!(!segmenter.step(b), "{prefix:?} {a:?} {b:?}");
				}
			}
		}
		let mut segmenter = Segmenter::new();
		assert!(!segmenter.breaks_before_simple());
		segmenter.step('\u{600}');
		assert!(!segmenter.breaks_before_simple());
	}

	/// The cells `s` takes, after checking that it is a single cluster.
	fn cells(s: &str) -> u8 {
		assert_eq!(clusters(s).len(), 1, "{s:?} is not one cluster");
		cluster_width(s)
	}

	/// The clusters `s` splits into.
	fn clusters(s: &str) -> Vec<String> {
		let mut segmenter = Segmenter::new();
		let mut out: Vec<String> = Vec::new();
		for c in s.chars() {
			if !segmenter.step(c) || out.is_empty() {
				out.push(String::new());
			}
			out.last_mut().unwrap().push(c);
		}
		out
	}

	/// Whether `c` continues the grapheme cluster `cluster` rather than
	/// starting a new cell, per kitty's segmentation: the cluster is replayed
	/// through [`Segmenter::step`] so the state the decisions depend on is
	/// rebuilt. An empty cluster is the state before a cell's first character,
	/// which always continues.
	fn continues_cluster(cluster: &str, c: char) -> bool {
		if cluster.is_empty() {
			return true;
		}
		let mut segmenter = Segmenter::new();
		for ch in cluster.chars() {
			segmenter.step(ch);
		}
		segmenter.step(c)
	}

	#[test]
	fn single_character_widths() {
		assert_eq!(char_width(A), 1);
		assert_eq!(char_width(' '), 1);
		// Combining marks, format characters and the variation selectors take
		// no cell.
		assert_eq!(char_width(COMBINING_ACUTE), 0);
		assert_eq!(char_width(SOFT_HYPHEN), 0);
		assert_eq!(char_width(VS16), 0);
		assert_eq!(char_width(VS15), 0);
		assert_eq!(char_width('\u{200b}'), 0); // zero width space
		// Controls and delete.
		assert_eq!(char_width('\0'), 0);
		assert_eq!(char_width('\u{1b}'), 0);
		assert_eq!(char_width('\u{7f}'), 0);
		assert_eq!(char_width('\u{85}'), 0);
		// Noncharacters are invalid, not one cell.
		assert_eq!(char_width('\u{fdd0}'), 0);
		assert_eq!(char_width('\u{fffe}'), 0);
		assert_eq!(char_width('\u{1fffe}'), 0);
		// CJK ideographs and fullwidth forms.
		assert_eq!(char_width('\u{4e00}'), 2);
		assert_eq!(char_width('\u{ff21}'), 2);
		assert_eq!(char_width('\u{3000}'), 2);
		// Ambiguous width is one cell outside a CJK context.
		assert_eq!(char_width('\u{a1}'), 1);
		assert_eq!(char_width('\u{2018}'), 1);
		// Private use (including kitty's image placeholder) and unassigned.
		assert_eq!(char_width('\u{e000}'), 1);
		assert_eq!(char_width('\u{10eeee}'), 1);
		assert_eq!(char_width('\u{378}'), 1);
	}

	#[test]
	fn emoji_widths() {
		assert_eq!(char_width(GRINNING), 2);
		assert_eq!(char_width(HEART), 1); // text presentation until U+FE0F
		assert_eq!(char_width('\u{a9}'), 1); // © stays narrow
		assert_eq!(char_width('9'), 1); // a keycap base
		assert_eq!(char_width('\u{261d}'), 2); // emoji presentation, East Asian neutral
		assert_eq!(char_width('\u{1f3fb}'), 2); // a skin tone modifier alone
		assert_eq!(char_width('\u{1f1e6}'), 2); // a regional indicator alone
	}

	#[test]
	fn hangul_and_indic_widths() {
		// The Hangul jamo vowels and trailing consonants are one cell wide on
		// their own (wcwidth counts them as zero).
		assert_eq!(char_width('\u{1161}'), 1);
		assert_eq!(char_width('\u{11a8}'), 1);
		assert_eq!(char_width('\u{1100}'), 2);
		// Spacing combining marks and the Indic virama take no cell.
		assert_eq!(char_width('\u{93e}'), 0);
		assert_eq!(char_width('\u{94d}'), 0);
	}

	#[test]
	fn ascii_and_combining_clusters() {
		assert_eq!(cells(&A.to_string()), 1);
		assert_eq!(cells(&format!("{A}{COMBINING_ACUTE}")), 1); // á
		assert_eq!(cells(&COMBINING_ACUTE.to_string()), 0); // a lone combining mark
		assert!(continues_cluster(&A.to_string(), COMBINING_ACUTE));
		assert!(!continues_cluster(&A.to_string(), 'b'));
		assert!(continues_cluster("", 'b')); // the first character of a cell
	}

	#[test]
	fn zwj_family_emoji_is_one_cluster() {
		let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
		let man = '\u{1f468}';
		let woman = '\u{1f469}';
		assert_eq!(cells(family), 2);
		assert!(continues_cluster(&format!("{man}{ZWJ}"), ZWJ));
		assert!(continues_cluster(&format!("{man}{ZWJ}"), woman));
		// A pictograph after a ZWJ only joins when a pictograph leads it.
		assert!(!continues_cluster(&format!("{A}{ZWJ}"), woman));
	}

	#[test]
	fn regional_indicator_pairs() {
		let (u, s, a) = ('\u{1f1fa}', '\u{1f1f8}', '\u{1f1e6}');
		let flag = format!("{u}{s}");
		assert_eq!(cells(&flag), 2);
		assert!(continues_cluster(&u.to_string(), s));
		// A third regional indicator starts a new cluster.
		assert!(!continues_cluster(&flag, a));
		let mut segmenter = Segmenter::new();
		for c in flag.chars() {
			segmenter.step(c);
		}
		assert!(!segmenter.step(a));
		assert!(segmenter.peek(a)); // the pair after the odd one begins again
	}

	#[test]
	fn variation_selectors() {
		// Emoji presentation makes a narrow emoji base two cells wide.
		assert_eq!(cells(&format!("{HEART}{VS16}")), 2);
		assert_eq!(cells(&format!("#{VS16}")), 2); // a keycap base
		// Text presentation takes a wide emoji back to one cell.
		assert_eq!(cells(&format!("{GRINNING}{VS15}")), 1);
		// Neither selector changes a base that is not an emoji base…
		assert_eq!(cells(&format!("{A}{VS16}")), 1);
		assert_eq!(cells(&format!("{A}{VS15}")), 1);
		// …nor widens an already wide emoji base.
		assert_eq!(cells(&format!("{GRINNING}{VS16}")), 2);
		// A lone selector takes no cell of its own.
		assert_eq!(cells(&VS16.to_string()), 0);
		assert!(continues_cluster(&HEART.to_string(), VS16));
		assert!(continues_cluster(&GRINNING.to_string(), VS15));
	}

	#[test]
	fn regional_indicator_runs_follow_kitty() {
		let (u, s, a) = ('\u{1f1fa}', '\u{1f1f8}', '\u{1f1e6}');
		// A run starting a cell pairs from its first indicator.
		let run = clusters(&format!("{u}{s}{a}"));
		assert_eq!(run, [format!("{u}{s}"), a.to_string()]);
		assert_eq!(cluster_width(&run[0]), 2);
		// A run opening after a control character starts unpaired: kitty breaks
		// before the second indicator and pairs the second with the third.
		let after_cr = clusters(&format!("\r{u}{s}{a}"));
		assert_eq!(after_cr, ["\r".to_string(), u.to_string(), format!("{s}{a}")]);
		assert_eq!(cluster_width(&after_cr[1]), 2);
		assert_eq!(cluster_width(&after_cr[2]), 2);
		// A prepend character joins the first indicator without pairing it.
		let after_prepend = clusters(&format!("\u{600}{u}{s}"));
		assert_eq!(after_prepend, [format!("\u{600}{u}"), s.to_string()]);
	}

	#[test]
	fn thai_and_lao_am_widen_a_narrow_cluster() {
		assert!(continues_cluster("ค", '\u{e33}'));
		assert_eq!(cells("คำ"), 2);
		assert_eq!(cells("น\u{e49}ำ"), 2); // a tone mark before AM
		assert_eq!(cells("ຄຳ"), 2);
		// Widening happens once, and never past two cells.
		assert_eq!(cells("คำำ"), 2);
		assert_eq!(cells("\u{4e00}ำ"), 2);
		// Other characters that join with a width of their own add nothing.
		assert_eq!(cells("\u{1161}\u{11a8}"), 1); // Hangul V T
		assert_eq!(cells("\u{ff76}\u{ff9e}"), 1); // halfwidth ka, voiced mark
	}

	#[test]
	fn skin_tone_modifier_stays_in_the_cluster() {
		let (thumbs_up, tone) = ('\u{1f44d}', '\u{1f3fb}');
		assert_eq!(cells(&format!("{thumbs_up}{tone}")), 2);
		assert!(continues_cluster(&thumbs_up.to_string(), tone));
	}

	#[test]
	fn hangul_syllable_cluster() {
		let (l, v, t) = ('\u{1100}', '\u{1161}', '\u{11a8}');
		assert_eq!(cells(&format!("{l}{v}{t}")), 2);
		assert!(continues_cluster(&l.to_string(), v));
		assert!(continues_cluster(&format!("{l}{v}"), t));
		// A vowel after a trailing consonant starts a new cluster.
		assert!(!continues_cluster(&t.to_string(), v));
	}

	#[test]
	fn devanagari_conjuncts() {
		let (ka, virama, ssa) = ('\u{915}', '\u{94d}', '\u{937}');
		let conjunct = format!("{ka}{virama}{ssa}");
		assert_eq!(cells(&conjunct), 1);
		assert!(continues_cluster(&format!("{ka}{virama}"), ssa));
		// The linker needs a consonant before it.
		assert!(!continues_cluster(&format!("{A}{virama}"), ssa));
		// An independent vowel starts a new cluster.
		assert!(!continues_cluster(&conjunct, '\u{905}'));
	}

	#[test]
	fn crlf_prepend_and_zero_width_breaks() {
		// CR LF is one cluster.
		assert!(continues_cluster("\r", '\n'));
		assert!(!continues_cluster("\n", '\r'));
		assert_eq!(cells("\r\n"), 0);
		// A soft hyphen is a control character for segmentation: it breaks the
		// cluster on both sides, then takes no cell.
		assert!(!continues_cluster(" ", SOFT_HYPHEN));
		assert!(!continues_cluster(&SOFT_HYPHEN.to_string(), ' '));
		assert_eq!(char_width(SOFT_HYPHEN), 0);
		// A prepend character joins what follows it, but not what precedes it,
		// and takes no cell.
		assert!(continues_cluster("\u{600}", A));
		assert!(!continues_cluster(&A.to_string(), '\u{600}'));
		assert_eq!(char_width('\u{600}'), 0);
	}

	#[test]
	fn segmenter_splits_a_run_like_the_free_function() {
		let text = format!("{A}{COMBINING_ACUTE}\u{301}{GRINNING}{ZWJ}\u{1f469}\u{1f1fa}\u{1f1f8}");
		let parts = clusters(&text);
		// The two acutes, the couple, then the flag.
		assert_eq!(parts.len(), 3);
		assert_eq!(parts[0], format!("{A}{COMBINING_ACUTE}\u{301}"));
		assert_eq!(cluster_width(&parts[0]), 1);
		assert_eq!(parts[1], format!("{GRINNING}{ZWJ}\u{1f469}"));
		assert_eq!(cluster_width(&parts[1]), 2);
		assert_eq!(parts[2], "\u{1f1fa}\u{1f1f8}");
		assert_eq!(cluster_width(&parts[2]), 2);
		// The free function finds the same breaks.
		let mut cluster = String::new();
		let mut breaks = 0;
		for c in text.chars() {
			if !cluster.is_empty() && !continues_cluster(&cluster, c) {
				breaks += 1;
			}
			cluster.push(c);
		}
		assert_eq!(breaks, parts.len() - 1);
		// reset() starts a new cluster even in the middle of one.
		let mut segmenter = Segmenter::new();
		assert!(segmenter.step(A));
		assert!(!segmenter.step(A));
		segmenter.reset();
		assert!(segmenter.step(A));
		assert!(continues_cluster("", A));
	}

	#[test]
	fn cluster_char_limit() {
		// The per-cell code-point cap.
		assert_eq!(MAX_CLUSTER_CHARS, 24);
		// A whole cell's worth of combining marks is one cluster; a character
		// beyond the cap continues it as well, since the cap belongs to
		// whoever appends to the cell.
		let mut cluster = A.to_string();
		for _ in 1..MAX_CLUSTER_CHARS {
			assert!(continues_cluster(&cluster, COMBINING_ACUTE));
			cluster.push(COMBINING_ACUTE);
		}
		assert_eq!(cluster.chars().count(), MAX_CLUSTER_CHARS);
		assert_eq!(cluster_width(&cluster), 1);
		assert!(continues_cluster(&cluster, COMBINING_ACUTE));
	}
}

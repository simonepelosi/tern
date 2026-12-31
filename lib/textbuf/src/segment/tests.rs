use super::*;
use crate::testutil::Rng;

#[test]
fn clusters_keep_marks_modifiers_and_flags_together() {
	let s = "ae\u{301}👍🏽🇫🇷👩\u{200D}💻\r\nz";
	let mut stops = vec![0];
	while *stops.last().unwrap() < s.len() {
		stops.push(next_grapheme(s, *stops.last().unwrap()));
	}
	let clusters: Vec<&str> = stops.array_windows().map(|&[a, b]| &s[a..b]).collect();
	assert_eq!(clusters, ["a", "e\u{301}", "👍🏽", "🇫🇷", "👩\u{200D}💻", "\r\n", "z"]);
	assert_eq!(prev_grapheme(s, s.len()), s.len() - 1);
	assert_eq!(prev_grapheme(s, 4), 1);
	assert_eq!(snap(s, 2), 1);
	assert_eq!(next_grapheme(s, s.len()), s.len());
	assert_eq!(prev_grapheme(s, 0), 0);
}

#[test]
fn flag_pairs_hold_from_the_middle_of_a_run() {
	// No ASCII around the run: pairing depends on every indicator before `at`.
	let s = "é🇫🇷🇩🇪🇯🇵é";
	let ri = |n: usize| 2 + 4 * n;
	assert_eq!(snap(s, ri(3)), ri(2));
	assert_eq!(next_grapheme(s, ri(3)), ri(4));
	assert_eq!(prev_grapheme(s, ri(4)), ri(2));
	assert_eq!(prev_grapheme(s, ri(5)), ri(4));
}

#[test]
fn words_move_like_option_arrows() {
	let s = "don't stop, now";
	assert_eq!(word_right(s, 0), 5);
	assert_eq!(word_right(s, 5), 10);
	assert_eq!(word_left(s, s.len()), 12);
	assert_eq!(word_left(s, 12), 6);
	assert_eq!(word_at(s, 2), (0, 5));
	assert_eq!(word_at(s, 10), (6, 10));
	assert_eq!(word_at(s, 11), (11, 12));
	assert_eq!(word_starts(s), [0, 6, 12]);
	assert_eq!(word_at("", 0), (0, 0));
}

#[test]
fn subwords_split_humps_acronyms_digits_and_separators() {
	let right = |s: &str| {
		let mut stops = Vec::new();
		let mut at = 0;
		while at < s.len() {
			at = subword_right(s, at);
			stops.push(at);
		}
		stops
	};
	let left = |s: &str| {
		let mut stops = Vec::new();
		let mut at = s.len();
		while at > 0 {
			at = subword_left(s, at);
			stops.push(at);
		}
		stops
	};
	assert_eq!(right("parseHTTPServer"), [5, 9, 15]);
	assert_eq!(left("parseHTTPServer"), [9, 5, 0]);
	assert_eq!(right("XMLHttpRequest2"), [3, 7, 14, 15]);
	assert_eq!(right("HTTP"), [4], "an acronym alone is one subword");
	assert_eq!(right("snake_case_name"), [5, 10, 15]);
	assert_eq!(left("snake_case_name"), [11, 6, 0]);
	assert_eq!(right("kebab-case"), [5, 10]);
	assert_eq!(left("kebab-case"), [6, 0]);
	assert_eq!(right("x86_64"), [1, 3, 6]);
	assert_eq!(left("x86_64"), [4, 1, 0]);
	assert_eq!(right("__init__"), [6, 8]);
	assert_eq!(left("__init__"), [2, 0]);
	assert_eq!(right("foo.barBaz qux"), [3, 7, 10, 14]);
	assert_eq!(right("don'tStop"), [5, 9], "an in-word apostrophe joins");
	assert_eq!(right("e\u{301}Xy"), [3, 5], "a mark stays with its letter");
	// From the middle of a subword: its own end and start.
	assert_eq!(subword_right("camelCase", 2), 5);
	assert_eq!(subword_left("camelCase", 7), 5);
}

#[test]
fn subword_at_prefers_the_one_starting_at_the_caret() {
	assert_eq!(subword_at("camelCase", 2), Some((0, 5)));
	assert_eq!(subword_at("camelCase", 5), Some((5, 9)));
	assert_eq!(subword_at("camelCase", 9), Some((5, 9)));
	assert_eq!(subword_at("a_b", 1), Some((0, 1)));
	assert_eq!(subword_at("a__b", 2), Some((0, 4)), "on a separator: the word");
	assert_eq!(subword_at("foo bar", 3), Some((0, 3)));
	assert_eq!(subword_at("a  b", 2), None);
	assert_eq!(subword_at("", 0), None);
}

#[test]
fn lines_break_at_every_terminator() {
	let s = "ab\r\ncd\ref\ngh";
	assert_eq!(line_at(s, 0), (0, 2));
	assert_eq!(line_at(s, 3), (0, 2), "between \\r and \\n is still the first line");
	assert_eq!(line_at(s, 5), (4, 6));
	assert_eq!(line_at(s, 8), (7, 9));
	assert_eq!(line_at(s, s.len()), (10, 12));
}

#[test]
fn widths_count_cells() {
	assert_eq!(width("abc"), 3);
	assert_eq!(width("中文"), 4);
	assert_eq!(width("e\u{301}"), 1);
	assert_eq!(width("😀"), 2);
	assert_eq!(width("a\u{0}b"), 3, "controls draw as one-cell pictures");
	assert_eq!(columns("\tx", 0, 4), 5);
	assert_eq!(columns("ab\tc", 0, 4), 5);
	assert_eq!(columns("中\t", 1, 4), 4);
	assert_eq!(advance(3, '\t', 4), 4);
	assert_eq!(advance(4, '\t', 4), 8);
}

#[test]
fn rope_boundaries_equal_str_boundaries_across_leaves() {
	const PIECES: [&str; 14] = [
		"a",
		" ",
		"'",
		"e\u{301}",
		"👍🏽",
		"🇫🇷",
		"🇩",
		"👩\u{200D}💻",
		"\r\n",
		"\r",
		"\n",
		"한",
		"क्षि",
		".",
	];
	let mut rng = Rng::new(21);
	for _ in 0..4 {
		let mut s = String::new();
		while s.len() < 30_000 {
			if rng.one_in(2) {
				s.push_str(PIECES[rng.below(PIECES.len())]);
			} else {
				s.push(char::from(b'a' + rng.below(26) as u8));
			}
		}
		let rope = Rope::from(s.as_str());
		for _ in 0..3000 {
			let at = rng.below(s.len() + 1);
			assert_eq!(next_grapheme(&rope, at), next_grapheme(s.as_str(), at), "next at {at}");
			assert_eq!(prev_grapheme(&rope, at), prev_grapheme(s.as_str(), at), "prev at {at}");
			assert_eq!(snap(&rope, at), snap(s.as_str(), at), "snap at {at}");
			assert_eq!(word_left(&rope, at), word_left(s.as_str(), at), "word_left at {at}");
			assert_eq!(word_right(&rope, at), word_right(s.as_str(), at), "word_right at {at}");
			assert_eq!(word_at(&rope, at), word_at(s.as_str(), at), "word_at {at}");
			assert_eq!(subword_left(&rope, at), subword_left(s.as_str(), at), "subword_left {at}");
			assert_eq!(subword_right(&rope, at), subword_right(s.as_str(), at), "subword_right {at}");
			assert_eq!(line_at(&rope, at), line_at(s.as_str(), at), "line_at {at}");
		}
		// Every seam: walking clusters forward and back visits the same stops.
		let mut fwd = vec![0];
		while *fwd.last().unwrap() < rope.len() {
			fwd.push(next_grapheme(&rope, *fwd.last().unwrap()));
		}
		let mut back = vec![rope.len()];
		while *back.last().unwrap() > 0 {
			back.push(prev_grapheme(&rope, *back.last().unwrap()));
		}
		back.reverse();
		assert_eq!(fwd, back);
	}
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_cjk {
	use super::*;

	fn forward_stops(s: &str) -> Vec<usize> {
		let mut stops = Vec::new();
		let mut at = 0;
		while at < s.len() {
			let next = word_right(s, at);
			assert!(next > at, "word_right must advance from {at} in {s:?}");
			stops.push(next);
			at = next;
		}
		stops
	}

	fn backward_stops(s: &str) -> Vec<usize> {
		let mut stops = Vec::new();
		let mut at = s.len();
		while at > 0 {
			let prev = word_left(s, at);
			assert!(prev < at, "word_left must retreat from {at} in {s:?}");
			stops.push(prev);
			at = prev;
		}
		stops.reverse();
		stops
	}

	#[test]
	fn chinese_sentences_segment_into_words() {
		for s in ["今天天气真不错", "中文分词跳转测试"] {
			let fwd = forward_stops(s);
			let back = backward_stops(s);
			let starts = word_starts(s);
			assert!(fwd.len() > 1, "expected multiple word stops in {s:?}, got {fwd:?}");
			assert_eq!(*fwd.last().unwrap(), s.len());
			assert_eq!(back, starts, "word_left stops and word_starts agree for {s:?}");
			assert_eq!(starts[0], 0);
			assert_eq!(starts[1..], fwd[..fwd.len() - 1]);
			let (a, b) = word_at(s, 0);
			assert_eq!(a, 0);
			assert!(b < s.len(), "word_at should not select whole sentence {s:?}");
			assert_eq!(b, fwd[0]);
			for (i, _) in s.char_indices() {
				let (start, end) = word_at(s, i);
				assert!(start <= i && i < end, "word_at({i}) = ({start}, {end}) in {s:?}");
				assert!(s.is_char_boundary(start) && s.is_char_boundary(end));
			}
			// Mid-token caret jumps to the enclosing token's start and end.
			if let Some((a, b)) = fwd
				.windows(2)
				.map(|w| (w[0], w[1]))
				.find(|&(a, b)| s[a..b].chars().count() >= 2)
			{
				let mid = a + s[a..b].chars().next().unwrap().len_utf8();
				assert_eq!(word_left(s, mid), a);
				assert_eq!(word_right(s, mid), b);
				assert_eq!(word_at(s, mid), (a, b));
			}
		}
	}

	#[test]
	fn mixed_latin_and_chinese_splits_scripts_and_words() {
		let s = "hello中文世界world";
		let cjk_start = "hello".len();
		let cjk_end = "hello中文世界".len();
		assert_eq!(word_right(s, 0), cjk_start);
		assert_eq!(word_left(s, s.len()), cjk_end);
		assert!(word_right(s, cjk_start) < cjk_end);
		assert!(word_left(s, cjk_end) > cjk_start);
		let starts = word_starts(s);
		assert_eq!(starts[0], 0);
		assert!(starts.contains(&cjk_start));
		assert!(starts.contains(&cjk_end));
		assert!(starts.iter().any(|&p| p > cjk_start && p < cjk_end));
		assert_eq!(backward_stops(s), starts);
	}

	#[test]
	fn chinese_with_punctuation_skips_separators() {
		let s = "你好，世界！";
		// Whether 你好 is one word or two depends on the system's dictionary.
		let starts = word_starts(s);
		assert!(starts.contains(&0) && starts.contains(&9), "{starts:?}");
		assert!(
			!starts.contains(&6) && !starts.contains(&15),
			"punctuation starts no word: {starts:?}"
		);
		assert!(word_right(s, 6) > 9, "the comma is skipped with the word after it");
		assert!(word_left(s, s.len()) < 15, "and the mark with the one before it");
		assert!(word_left(s, 9) < 6);
	}

	#[test]
	fn rope_cjk_boundaries_equal_str_boundaries_across_leaves() {
		const PIECES: [&str; 9] =
			["今天", "天气", "真不错", "中文", "测试", "hello", "，", " ", "\n"];
		let mut rng = Rng::new(42);
		let mut s = String::new();
		while s.len() < 20_000 {
			s.push_str(PIECES[rng.below(PIECES.len())]);
		}
		let rope = Rope::from(s.as_str());
		for _ in 0..1000 {
			let at = rng.below(s.len() + 1);
			assert_eq!(word_left(&rope, at), word_left(s.as_str(), at), "word_left at {at}");
			assert_eq!(word_right(&rope, at), word_right(s.as_str(), at), "word_right at {at}");
			assert_eq!(word_at(&rope, at), word_at(s.as_str(), at), "word_at at {at}");
		}
	}
}

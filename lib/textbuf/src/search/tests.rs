use super::*;
use crate::{
	rope::LEAF_CAP,
	testutil::{Rng, naive_lines},
};

/// Whether `s[m]` has word boundaries at both edges.
fn whole_word(s: &str, m: &Range<usize>) -> bool {
	let edge = |out: Option<char>, inside: Option<char>| {
		!(out.is_some_and(is_word_char) && inside.is_some_and(is_word_char))
	};
	edge(s[..m.start].chars().next_back(), s[m.start..].chars().next())
		&& edge(s[m.end..].chars().next(), s[..m.end].chars().next_back())
}

/// Greedy scan with a "find at or after" primitive.
fn greedy(
	s: &str,
	range: Range<usize>,
	word: bool,
	mut find: impl FnMut(usize) -> Option<Range<usize>>,
) -> Vec<Range<usize>> {
	let mut out = Vec::new();
	let mut pos = range.start;
	while let Some(m) = find(pos) {
		if m.end > range.end {
			break;
		}
		if word && !whole_word(s, &m) {
			pos = m.start + s[m.start..].chars().next().unwrap().len_utf8();
			continue;
		}
		pos = m.end;
		out.push(m);
	}
	out
}

/// Naive literal search (ASCII case folding when `!case`).
fn naive_literal(
	s: &str,
	pat: &str,
	case: bool,
	word: bool,
	range: Range<usize>,
) -> Vec<Range<usize>> {
	let (hay, needle) = if case {
		(s.to_owned(), pat.to_owned())
	} else {
		(s.to_ascii_lowercase(), pat.to_ascii_lowercase())
	};
	greedy(s, range, word, |pos| {
		(pos..=hay.len().saturating_sub(needle.len()))
			.find(|&i| s.is_char_boundary(i) && hay.as_bytes()[i..].starts_with(needle.as_bytes()))
			.map(|i| i..i + needle.len())
	})
}

/// Naive per-line regex search.
fn naive_regex(s: &str, re: &Regex, word: bool, range: Range<usize>) -> Vec<Range<usize>> {
	let lines = naive_lines(s);
	greedy(s, range.clone(), word, |pos| {
		for &(start, end, _) in &lines {
			if end < pos || start >= range.end {
				continue;
			}
			let mut at = pos.saturating_sub(start);
			while at <= end - start {
				match re.find_at(&s[start..end], at) {
					Some(m) if m.is_empty() => {
						at = m.start()
							+ s[start + m.start()..]
								.chars()
								.next()
								.map_or(1, char::len_utf8);
					},
					Some(m) => return Some(start + m.start()..start + m.end()),
					None => break,
				}
			}
		}
		None
	})
}

fn all(rope: &Rope, q: &Query) -> Vec<Range<usize>> {
	let mut out = Vec::new();
	let found = find_all(rope, q, usize::MAX, &AtomicBool::new(false), |b| {
		assert!(b.len() <= BATCH);
		out.extend_from_slice(b);
	})
	.unwrap();
	assert_eq!(found.count, out.len());
	assert!(!found.capped && !found.canceled);
	out
}

/// A random substring of `s` on char boundaries, sometimes long.
fn pattern(s: &str, rng: &mut Rng) -> String {
	let at = rng.boundary(s);
	let len = if rng.one_in(10) {
		rng.below(5000)
	} else {
		rng.below(12) + 1
	};
	s[at..s.floor_char_boundary((at + len).min(s.len()))].to_owned()
}

#[test]
fn literal_search_equals_naive_across_leaf_seams() {
	let mut rng = Rng::new(61);
	for round in 0..40 {
		let s = rng.text_below(60_000);
		let rope = Rope::from(s.as_str());
		for _ in 0..6 {
			let mut pat = pattern(&s, &mut rng);
			if pat.is_empty() {
				continue;
			}
			let case = rng.one_in(2);
			if !case {
				pat = pat
					.chars()
					.map(|c| {
						if rng.one_in(2) {
							c.to_ascii_uppercase()
						} else {
							c
						}
					})
					.collect();
			}
			let word = rng.one_in(4);
			let within = rng.one_in(4).then(|| {
				let r = rng.range(&s);
				r.start..s.ceil_char_boundary(r.end + rng.below(s.len() + 1))
			});
			let range = within.clone().unwrap_or(0..s.len());
			let q = Query { pattern: pat.clone(), case, word, regex: false, within };
			assert_eq!(
				all(&rope, &q),
				naive_literal(&s, &pat, case, word, range),
				"round {round} {q:?}"
			);
		}
	}
	// A match straddling each seam of a built rope.
	let s = "ab".repeat(LEAF_CAP * 3);
	let rope = Rope::from(s.as_str());
	let q = Query { pattern: "bab".into(), case: true, ..Query::default() };
	assert_eq!(all(&rope, &q), naive_literal(&s, "bab", true, false, 0..s.len()));
}

#[test]
fn regex_search_equals_naive_per_line() {
	let patterns =
		[r"[a-c]+x", r"\b[a-z]{3}\b", "^a", "b$", "(é|中)+", "a*", "Ab", r"\s+", "😀.", r"(\w)\1"];
	let mut rng = Rng::new(62);
	for _ in 0..10 {
		let s = rng.text_below(40_000);
		let rope = Rope::from(s.as_str());
		for p in patterns {
			let Ok(case_re) = Regex::new(p) else {
				assert!(
					Matcher::new(&Query { pattern: p.into(), regex: true, ..Query::default() }).is_err()
				);
				continue;
			};
			for (case, word) in [(true, false), (false, false), (true, true)] {
				let re = if case {
					case_re.clone()
				} else {
					RegexBuilder::new(p).case_insensitive(true).build().unwrap()
				};
				let within = rng.one_in(3).then(|| rng.range(&s));
				let range = within.clone().unwrap_or(0..s.len());
				let q = Query { pattern: p.into(), case, word, regex: true, within };
				assert_eq!(all(&rope, &q), naive_regex(&s, &re, word, range), "{q:?}");
			}
		}
	}
	let q = Query { pattern: r"a\nb".into(), regex: true, ..Query::default() };
	assert_eq!(Matcher::new(&q).unwrap_err(), SearchError::Multiline);
	assert!(matches!(
		Matcher::new(&Query { pattern: "(".into(), regex: true, ..Query::default() }),
		Err(SearchError::Regex(_))
	));
}

#[test]
fn a_regex_never_matches_part_of_a_char() {
	let query = |pattern: &str, word| Query {
		pattern: pattern.into(),
		word,
		regex: true,
		..Query::default()
	};
	for pattern in ["(?-u).", r"(?-u)\xc3|", r"(?-u:\W)"] {
		for word in [false, true] {
			let made = Matcher::new(&query(pattern, word));
			assert!(matches!(made, Err(SearchError::Regex(_))), "{pattern}");
		}
	}
	// ASCII classes only match whole chars, so they still work.
	let rope = Rope::from("é a1 é");
	assert_eq!(all(&rope, &query(r"(?-u)\w+", true)), vec![Range { start: 3, end: 5 }]);
}

#[test]
fn find_next_steps_and_wraps_both_ways() {
	let mut rng = Rng::new(63);
	for _ in 0..40 {
		let s = rng.text_below(20_000);
		let rope = Rope::from(s.as_str());
		let pat = pattern(&s, &mut rng);
		if pat.is_empty() {
			continue;
		}
		let q = Query { pattern: pat.clone(), case: true, ..Query::default() };
		let m = Matcher::new(&q).unwrap();
		let naive = naive_literal(&s, &pat, true, false, 0..s.len());
		for _ in 0..20 {
			let from = rng.boundary(&s);
			let fwd = m.find_next(&rope, from, false);
			let expected = naive
				.iter()
				.find(|r| r.start >= from)
				.or_else(|| naive.first())
				.cloned();
			assert_eq!(fwd, expected);
			let back = m.find_next(&rope, from, true).expect("the pattern occurs");
			assert_eq!(&s[back.clone()], pat, "an occurrence");
			if let Some(last) = naive.iter().rev().find(|r| r.end <= from) {
				assert!(back.end <= from && back.start >= last.start, "no later occurrence is skipped");
			} else {
				assert!(back.start >= naive.last().unwrap().start, "wraps to the last");
			}
		}
	}
}

/// The last regex match ending at or before `at`, reading one line at a time
/// from `at`'s line up to `lo`'s.
fn naive_regex_before(
	s: &str,
	re: &Regex,
	word: bool,
	lo: usize,
	at: usize,
) -> Option<Range<usize>> {
	naive_lines(s)
		.iter()
		.rev()
		.filter(|&&(start, end, term)| start <= at && end + term >= lo)
		.find_map(|&(start, end, _)| naive_regex(s, re, word, start.max(lo)..end.min(at)).pop())
}

#[test]
fn regex_find_previous_equals_a_naive_line_scan() {
	// The last pattern never matches: the scan walks up to the range's start
	// and wraps.
	let patterns = [r"[a-c]+x", r"\b[a-z]{3}\b", "^a", "b$", "(é|中)+", r"\s+", "😀.", "\u{1}\u{2}"];
	let mut rng = Rng::new(64);
	for _ in 0..10 {
		let s = rng.text_below(4_000);
		let rope = Rope::from(s.as_str());
		for p in patterns {
			let re = Regex::new(p).unwrap();
			for word in [false, true] {
				let within = rng.one_in(3).then(|| rng.range(&s));
				let limit = within.clone().unwrap_or(0..s.len());
				let q = Query { pattern: p.into(), case: true, word, regex: true, within };
				let m = Matcher::new(&q).unwrap();
				for _ in 0..8 {
					let from = rng.boundary(&s);
					let expected = naive_regex_before(&s, &re, word, limit.start, from.min(limit.end))
						.or_else(|| naive_regex_before(&s, &re, word, limit.start, limit.end));
					assert_eq!(m.find_next(&rope, from, true), expected, "{q:?} from {from}");
				}
			}
		}
	}
}

#[test]
fn replacement_expands_groups_and_shares_literal_text() {
	let rope = Rope::from("mail ann@home and bob@work\nann@x");
	let q = Query { pattern: r"(\w+)@(\w+)".into(), case: true, regex: true, ..Query::default() };
	let m = Matcher::new(&q).unwrap();
	let cancel = AtomicBool::new(false);
	let cs = m.replace_all(&rope, "$2 at $1", &cancel).unwrap();
	let mut out = String::from(&rope);
	cs.apply_to_string(&mut out);
	assert_eq!(out, "mail home at ann and work at bob\nx at ann");

	let q = Query { pattern: "o".into(), case: true, ..Query::default() };
	let cs = Matcher::new(&q)
		.unwrap()
		.replace_all(&rope, "0", &cancel)
		.unwrap();
	assert!(
		cs.edits()
			.array_windows()
			.all(|[a, b]| Arc::ptr_eq(&a.text, &b.text))
	);
	let mut out = String::from(&rope);
	cs.apply_to_string(&mut out);
	assert_eq!(out, String::from(&rope).replace('o', "0"));
}

#[test]
fn a_set_cancel_flag_stops_the_scan() {
	let s = "x".repeat(4 << 20);
	let rope = Rope::from(s.as_str());
	let cancel = AtomicBool::new(true);
	for regex in [false, true] {
		let q = Query { pattern: "y".into(), case: true, regex, ..Query::default() };
		let found = find_all(&rope, &q, MAX_MATCHES, &cancel, |_| {}).unwrap();
		assert!(found.canceled);
	}
	let q = Query { pattern: "x".into(), case: true, ..Query::default() };
	let found = find_all(&rope, &q, 2500, &AtomicBool::new(false), |_| {}).unwrap();
	assert_eq!(found, Found { count: 2500, capped: true, canceled: false });
}

//! Tern's book, built in, looked up by path or title ([`page`]) and
//! searched ([`search`]).
//!
//! The pages are those `docs/src/SUMMARY.md` links, in its order, with
//! mdBook's `{{#include FILE}}`s expanded (`build.rs`). `tern docs` prints
//! them, and omp reads them when it answers a `?` line.
//!
//! The search splits each page into heading sections (headings inside code
//! blocks are code) and finds those holding every word of the query,
//! case-insensitively (ASCII case: the book is English) and at the start of
//! a word (`update` finds `updates`, not `outdated`); a page holding them
//! only across sections is a match of its own. The more of the words a
//! section's heading or its page's title holds, the higher it ranks, then
//! sections before pages, then how often its text holds them. Each hit points
//! at the line holding the most of the words.

use std::{cmp::Reverse, fmt, ops::Range};

/// One page of the book.
#[derive(Debug)]
pub struct Page {
	/// Its file under `docs/src`, without `.md`: `guide/remote`.
	pub path:  &'static str,
	/// Its title, the text `SUMMARY.md` links it with.
	pub title: &'static str,
	/// The `SUMMARY.md` part it is listed under (`User Guide`); empty for
	/// the chapters before the first.
	pub part:  &'static str,
	/// Its Markdown, includes expanded.
	pub text:  &'static str,
}

/// Every page, in `SUMMARY.md`'s order.
static PAGES: &[Page] = include!(concat!(env!("OUT_DIR"), "/pages.rs"));

/// Every page of the book, in reading order.
#[must_use]
pub fn pages() -> &'static [Page] {
	PAGES
}

/// Looks a page up by path ("guide/remote", "guide/remote.md",
/// "docs/src/guide/remote.md"; a directory names its `index` page) or
/// title, case-insensitively.
#[must_use]
pub fn page(name: &str) -> Option<&'static Page> {
	let name = name.trim();
	let slashed;
	let mut path = if name.contains('\\') {
		slashed = name.replace('\\', "/");
		slashed.as_str()
	} else {
		name
	};
	path = path.trim_start_matches("./").trim_start_matches('/');
	path = strip_prefix_ci(path, "docs/src/").unwrap_or(path);
	path = strip_suffix_ci(path, ".md")
		.unwrap_or(path)
		.trim_end_matches('/');
	PAGES
		.iter()
		.find(|page| page.path.eq_ignore_ascii_case(path))
		.or_else(|| {
			PAGES.iter().find(|page| {
				page
					.path
					.strip_suffix("/index")
					.is_some_and(|dir| dir.eq_ignore_ascii_case(path))
			})
		})
		.or_else(|| {
			PAGES
				.iter()
				.find(|page| page.title.eq_ignore_ascii_case(name))
		})
}

/// One search match.
#[derive(Clone, Debug)]
pub struct Hit {
	/// The page it is on.
	pub page:    &'static Page,
	/// The line of [`Hit::excerpt`] in the page's text, from 1.
	pub line:    usize,
	/// The heading of the section holding that line (`None` before the
	/// page's first heading).
	pub heading: Option<&'static str>,
	/// That line, leading whitespace trimmed, cut to about
	/// [`EXCERPT`] characters around the first word it holds.
	pub excerpt: String,
}

impl fmt::Display for Hit {
	/// One line: `guide/remote:42  Updating hosts — …excerpt…`; the page's
	/// title stands in for a missing heading.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let heading = self.heading.unwrap_or(self.page.title);
		write!(f, "{}:{}  {heading} — {}", self.page.path, self.line, self.excerpt)
	}
}

/// About how many characters an excerpt keeps.
pub const EXCERPT: usize = 160;

/// How many characters of a long line an excerpt keeps before the first
/// word it holds.
const LEAD: usize = 40;

/// How many times one word counts towards a section's rank: a section
/// repeating a word all over doesn't drown out the rest.
const COUNT_CAP: u32 = 10;

/// The manual searches synchronously as the palette query changes. Limit
/// both the bytes considered for deduplication and the passes over the book.
const MAX_QUERY_BYTES: usize = 4096;
const MAX_WORDS: usize = 16;

/// Ranked full-text search over every page: the sections (else pages)
/// holding every word of `query`, case-insensitively, best first;
/// headings and titles weigh more. At most `limit` hits. Queries over 4096
/// bytes or 16 distinct words return no hits rather than matching a prefix.
#[must_use]
pub fn search(query: &str, limit: usize) -> Vec<Hit> {
	if limit == 0 || query.len() > MAX_QUERY_BYTES {
		return Vec::new();
	}
	let mut words: Vec<&str> = Vec::new();
	for word in query.split_whitespace() {
		// At most MAX_WORDS comparisons per word, without allocating folded
		// copies.
		if words.iter().any(|seen| seen.eq_ignore_ascii_case(word)) {
			continue;
		}
		if words.len() == MAX_WORDS {
			return Vec::new();
		}
		words.push(word);
	}
	if words.is_empty() {
		return Vec::new();
	}
	let mut found: Vec<Found> = Vec::new();
	'pages: for (order, page) in PAGES.iter().enumerate() {
		// Only multi-word queries can match across sections. Rule a page
		// out on its first missing word before scanning its sections.
		let mut page_frequency = 0;
		if words.len() > 1 {
			for word in &words {
				let n = occurrences(page.text, word);
				if n == 0 {
					continue 'pages;
				}
				page_frequency += n;
			}
		}
		let in_title = |word: &str| find(page.title, word).is_some();
		let mut sectioned = false;
		'sections: for section in sections(page.text) {
			let body = &page.text[section.text.clone()];
			let mut frequency = 0;
			for word in &words {
				let n = occurrences(body, word);
				if n == 0 {
					continue 'sections;
				}
				frequency += n;
			}
			sectioned = true;
			let in_heading = |word: &str| {
				section
					.heading
					.is_some_and(|heading| find(heading, word).is_some())
			};
			let named = count(
				words
					.iter()
					.filter(|word| in_heading(word) || in_title(word)),
			);
			let headed = count(words.iter().filter(|word| in_heading(word)));
			found.push(Found { rank: (named, true, frequency, headed), order, section });
		}
		if !sectioned && page_frequency > 0 {
			found.push(Found {
				rank: (count(words.iter().filter(|word| in_title(word))), false, page_frequency, 0),
				order,
				section: Section { heading: None, line: 1, text: 0..page.text.len() },
			});
		}
	}
	found.sort_by_key(|found| (Reverse(found.rank), found.order, found.section.line));
	found.truncate(limit);
	found.into_iter().map(|found| found.hit(&words)).collect()
}

/// A match before its excerpt is cut.
struct Found {
	/// What orders it: how many of the words its heading or its page's
	/// title holds, whether one section holds them all, how often its text
	/// holds them, how many its heading holds.
	rank:    (u32, bool, u32, u32),
	/// Its page's index in [`PAGES`].
	order:   usize,
	/// The text it covers.
	section: Section,
}

impl Found {
	/// The hit at this match's line holding the most of `words`.
	fn hit(self, words: &[&str]) -> Hit {
		let page = &PAGES[self.order];
		let text = &page.text[self.section.text];
		let mut best: Option<(Line, (usize, bool, u32))> = None;
		for line in lines(text, self.section.line, self.section.heading) {
			let held = words
				.iter()
				.filter(|word| find(line.text, word).is_some())
				.count();
			if held == 0 || line.fence {
				continue;
			}
			let key = (held, !line.is_heading, count_all(line.text, words));
			if best.as_ref().is_none_or(|(_, best)| key > *best) {
				best = Some((line, key));
			}
		}
		let line = best.map_or(
			Line { number: self.section.line, text: "", heading: self.section.heading, ..Line::NONE },
			|(line, _)| line,
		);
		Hit { page, line: line.number, heading: line.heading, excerpt: excerpt(line.text, words) }
	}
}

/// `words` in `text`, each counted up to [`COUNT_CAP`] times.
fn count_all(text: &str, words: &[&str]) -> u32 {
	words.iter().map(|word| occurrences(text, word)).sum()
}

/// How many of `items` there are.
fn count<T>(items: impl Iterator<Item = T>) -> u32 {
	u32::try_from(items.count()).unwrap_or(u32::MAX)
}

/// Line `text` without its leading whitespace, cut to about [`EXCERPT`]
/// characters: starting a little before the first of `words` it holds,
/// with `…` where it was cut.
fn excerpt(text: &str, words: &[&str]) -> String {
	let text = text.trim();
	if text.chars().count() <= EXCERPT {
		return text.to_owned();
	}
	let first = words
		.iter()
		.filter_map(|word| find(text, word))
		.min()
		.unwrap_or(0);
	let lead_chars = text[..first].chars().count();
	let skip = lead_chars.saturating_sub(LEAD);
	let start = text.char_indices().nth(skip).map_or(0, |(at, _)| at);
	let end = text[start..]
		.char_indices()
		.nth(EXCERPT)
		.map_or(text.len(), |(at, _)| start + at);
	let mut out = String::with_capacity(end - start + 2 * '…'.len_utf8());
	if start > 0 {
		out.push('…');
	}
	out.push_str(text[start..end].trim());
	if end < text.len() {
		out.push('…');
	}
	out
}

/// Where `word` first starts a word of `text` (follows no ASCII letter,
/// digit or `_`), ASCII case ignored.
fn find(text: &str, word: &str) -> Option<usize> {
	starts(text, word).next()
}

/// Where `word` (not empty: a query's words never are) starts words of
/// `text`, as [`find`] matches them.
fn starts<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
	let (text, word) = (text.as_bytes(), word.as_bytes());
	let (lower, upper) = (word[0].to_ascii_lowercase(), word[0].to_ascii_uppercase());
	text
		.windows(word.len())
		.enumerate()
		.filter_map(move |(index, at)| {
			let begins = index == 0 || !is_word_byte(text[index - 1]);
			((at[0] == lower || at[0] == upper) && begins && at.eq_ignore_ascii_case(word))
				.then_some(index)
		})
}

/// Whether `byte` continues a word: an ASCII letter, digit or `_`.
const fn is_word_byte(byte: u8) -> bool {
	byte.is_ascii_alphanumeric() || byte == b'_'
}

/// How many words of `text` `word` starts ([`find`]), up to [`COUNT_CAP`].
fn occurrences(text: &str, word: &str) -> u32 {
	count(starts(text, word).take(COUNT_CAP as usize))
}

/// A heading section of a page's text.
#[derive(Clone, Debug)]
struct Section {
	/// Its heading's text (`None` before the first heading).
	heading: Option<&'static str>,
	/// Its first line, from 1.
	line:    usize,
	/// Its bytes in the page's text, heading included.
	text:    Range<usize>,
}

/// The heading sections of `text`.
fn sections(text: &'static str) -> impl Iterator<Item = Section> {
	let mut current = Section { heading: None, line: 1, text: 0..0 };
	let mut offset = 0;
	let mut lines = lines(text, 1, None);
	std::iter::from_fn(move || {
		loop {
			let Some(line) = lines.next() else {
				if current.text.start >= text.len() {
					return None;
				}
				let mut last = current.clone();
				last.text.end = text.len();
				current.text.start = text.len();
				return Some(last);
			};
			let start = offset;
			offset += line.text.len() + line.ending;
			if !line.is_heading {
				continue;
			}
			let mut done = std::mem::replace(&mut current, Section {
				heading: line.heading,
				line:    line.number,
				text:    start..start,
			});
			done.text.end = start;
			if !done.text.is_empty() {
				return Some(done);
			}
		}
	})
}

/// A line of a page's text.
#[derive(Clone, Copy, Debug)]
struct Line {
	/// Its number, from 1.
	number:     usize,
	/// Its text, without its line break.
	text:       &'static str,
	/// The bytes of its line break.
	ending:     usize,
	/// The heading of the section it is in (its own, for a heading).
	heading:    Option<&'static str>,
	/// It is a heading.
	is_heading: bool,
	/// It opens or closes a code block.
	fence:      bool,
}

impl Line {
	/// No line.
	const NONE: Self = Self {
		number:     0,
		text:       "",
		ending:     0,
		heading:    None,
		is_heading: false,
		fence:      false,
	};
}

/// The lines of `text`, numbered from `first`, in the section headed
/// `heading`.
fn lines(
	text: &'static str,
	first: usize,
	mut heading: Option<&'static str>,
) -> impl Iterator<Item = Line> {
	let mut fence: Option<u8> = None;
	text
		.split_inclusive('\n')
		.enumerate()
		.map(move |(index, raw)| {
			let body = raw.strip_suffix('\n').unwrap_or(raw);
			let body = body.strip_suffix('\r').unwrap_or(body);
			let trimmed = body.trim_start();
			let marker = trimmed.as_bytes().first().copied();
			let fenced = matches!(marker, Some(b'`' | b'~'))
				&& trimmed
					.as_bytes()
					.get(..3)
					.is_some_and(|run| run.iter().all(|b| Some(*b) == marker));
			let mut is_heading = false;
			if fenced {
				match fence {
					None => fence = marker,
					Some(open) if Some(open) == marker => fence = None,
					Some(_) => {},
				}
			} else if fence.is_none()
				&& let Some(title) = heading_text(trimmed)
			{
				heading = Some(title);
				is_heading = true;
			}
			Line {
				number: first + index,
				text: body,
				ending: raw.len() - body.len(),
				heading,
				is_heading,
				fence: fenced,
			}
		})
}

/// The text of ATX heading `line` (`## Adding a host`), if it is one.
fn heading_text(line: &'static str) -> Option<&'static str> {
	let hashes = line.bytes().take_while(|b| *b == b'#').count();
	if !(1..=6).contains(&hashes) {
		return None;
	}
	let rest = &line[hashes..];
	if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
		return None;
	}
	Some(rest.trim().trim_end_matches('#').trim_end()).filter(|text| !text.is_empty())
}

/// `text` without `prefix`, ASCII case ignored.
fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
	text
		.get(..prefix.len())
		.filter(|head| head.eq_ignore_ascii_case(prefix))
		.map(|_| &text[prefix.len()..])
}

/// `text` without `suffix`, ASCII case ignored.
fn strip_suffix_ci<'a>(text: &'a str, suffix: &str) -> Option<&'a str> {
	let at = text.len().checked_sub(suffix.len())?;
	text
		.get(at..)
		.filter(|tail| tail.eq_ignore_ascii_case(suffix))
		.map(|_| &text[..at])
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_page_is_found_by_path_file_or_title() {
		let remote = page("guide/remote").expect("guide/remote");
		assert_eq!(remote.title, "Remote Hosts and Phones");
		assert_eq!(remote.part, "User Guide");
		for name in [
			"guide/remote.md",
			"docs/src/guide/remote.md",
			"Guide/Remote.MD",
			"docs\\src\\guide\\remote.md",
			"remote hosts and phones",
		] {
			assert!(page(name).is_some_and(|found| std::ptr::eq(found, remote)), "{name}");
		}
		assert_eq!(page("guide").map(|page| page.path), Some("guide/index"));
		assert!(page("guide/nowhere").is_none());
	}

	#[test]
	fn every_word_must_match_and_the_best_section_comes_first() {
		let hits = search("unattended boot", 5);
		let first = hits.first().expect("a hit");
		assert_eq!(first.page.path, "guide/remote");
		assert_eq!(first.heading, Some("Starting an unattended Mac at boot"));
		assert!(
			first
				.page
				.text
				.lines()
				.nth(first.line - 1)
				.is_some_and(|line| { line.contains(first.excerpt.trim_matches('…')) })
		);
		assert!(search("unattended zqxjvw", 5).is_empty());
		assert!(search("", 5).is_empty());
	}

	#[test]
	fn search_limits_apply_to_whole_queries_and_distinct_words() {
		let query = format!("{} boot", "unattended UNATTENDED ".repeat(MAX_WORDS));
		let hits = search(&query, 1);
		assert_eq!(hits[0].page.path, "guide/remote");
		assert!(search(&format!("{query} zqxjvw"), 1).is_empty());
		assert!(search(&format!("remote{}", " ".repeat(MAX_QUERY_BYTES)), 1).is_empty());

		// Take distinct words that really do occur on one page. Adding a
		// word beyond the limit must not return a partial match.
		let mut words: Vec<&str> = Vec::new();
		for word in page("guide/remote").unwrap().text.split_whitespace() {
			if word.starts_with(|c: char| c.is_ascii_alphabetic())
				&& !words.iter().any(|seen| seen.eq_ignore_ascii_case(word))
			{
				words.push(word);
				if words.len() > MAX_WORDS {
					break;
				}
			}
		}
		assert!(!search(&words[..MAX_WORDS].join(" "), 1).is_empty());
		assert!(search(&words.join(" "), 1).is_empty());
	}

	#[test]
	fn words_match_where_words_start() {
		assert_eq!(occurrences("Updates, outdated, update_x, (update)", "update"), 3);
		assert_eq!(find("re-update", "UPDATE"), Some(3));
	}

	#[test]
	fn long_lines_are_cut_around_the_first_word() {
		let line = format!("{} needle {}", "a".repeat(300), "b".repeat(300));
		let cut = excerpt(&line, &["NEEDLE"]);
		assert!(cut.starts_with('…') && cut.ends_with('…'), "{cut}");
		assert!(cut.contains("needle"));
		assert!(cut.chars().count() <= EXCERPT + 2);
	}

	#[test]
	fn includes_are_expanded() {
		let page = page("examples/terraform").expect("examples/terraform");
		assert!(!page.text.contains("{{#include"));
		let manifest = include_str!("../../../sdk/plugins/examples/terraform/plugin.toml");
		assert!(page.text.contains(manifest.trim_end()));
	}

	#[test]
	fn headings_in_code_blocks_are_code() {
		let text: &'static str = "# Title\n\n```sh\n# a comment\n```\n\n## Next\nbody\n";
		let headings: Vec<_> = sections(text)
			.map(|section| (section.heading, section.line))
			.collect();
		assert_eq!(headings, [(Some("Title"), 1), (Some("Next"), 7)]);
	}
}

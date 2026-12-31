//! [`Whitespace::IgnoreFormatting`](crate::model::Whitespace) demotes
//! whitespace-only and import-only change blocks to context.
//!
//! An exact diff's blocks that only reflow whitespace (indentation, line
//! splits and joins, blank lines) or only touch import statements are
//! demoted, and hunks left without changes disappear.

use std::sync::LazyLock;

use regex::Regex;

use crate::model::{DiffDoc, DiffRow, RowKind};

/// Import-statement recognition for one language.
struct Imports {
	/// A line that begins an import statement.
	starter:      Regex,
	/// An inner or closing line of a multi-line import block.
	continuation: Regex,
	/// A self-contained import line that may be dropped before comparing a
	/// mixed block as a pure reflow.
	removable:    Regex,
}

/// Compiles a pattern known to be valid.
fn re(pattern: &str) -> Regex {
	Regex::new(pattern).expect("valid import pattern")
}

/// TypeScript / JavaScript.
static TS: LazyLock<Imports> = LazyLock::new(|| Imports {
	starter:      re(
		r#"^import\b|^export\s+(?:type\s+)?(?:\*(?:\s+as\s+[\w$]+)?|\{[^}]*\})\s*from\s*["']"#,
	),
	continuation: re(
		r#"^(?:type\s+)?[\w$]+(?:\s+as\s+[\w$]+)?\s*,?$|^\}\s*from\s*["'][^"']*["'](?:\s*with\s*\{[^}]*\})?\s*;?$"#,
	),
	removable:    re(
		r#"^import\b[^"']*["'][^"']*["'][^"']*$|^export\s+(?:type\s+)?(?:\*(?:\s+as\s+[\w$]+)?|\{[^}]*\})\s*from\s*["'][^"']*["']\s*;?$|^\}\s*from\s*["'][^"']*["'](?:\s*with\s*\{[^}]*\})?\s*;?$"#,
	),
});

/// Rust.
static RUST: LazyLock<Imports> = LazyLock::new(|| Imports {
	starter:      re(r"^(?:pub(?:\([^)]*\))?\s+)?use\b|^extern\s+crate\b"),
	continuation: re(r"^[\w:*{},\s]+;?$"),
	removable:    re(r"^(?:pub(?:\([^)]*\))?\s+)?use\b[^;]*;$|^extern\s+crate\s+[^;]+;$"),
});

/// Go.
static GO: LazyLock<Imports> = LazyLock::new(|| Imports {
	starter:      re(r"^import\b"),
	continuation: re(r#"^(?:[\w.]+\s+)?"[^"]+"\s*,?$|^[()]$"#),
	removable:    re(r#"^import\b.*$|^(?:[\w.]+\s+)?"[^"]+"$|^\)$"#),
});

/// The import rules for `path`'s extension.
fn imports_for(path: &str) -> Option<&'static Imports> {
	let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
	match ext.as_str() {
		"ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some(&TS),
		"rs" => Some(&RUST),
		"go" => Some(&GO),
		_ => None,
	}
}

/// The lines concatenated without any whitespace, skipping lines that
/// `removable` matches (trimmed).
fn squash(lines: &[&str], removable: Option<&Regex>) -> String {
	lines
		.iter()
		.filter(|line| !removable.is_some_and(|r| r.is_match(line.trim())))
		.flat_map(|line| line.chars().filter(|c| !c.is_whitespace()))
		.collect()
}

/// Whether a change block (`old` removed lines, `new` added lines) is only
/// formatting or import churn for a file at `path`.
pub fn is_noise(old: &[&str], new: &[&str], path: &str) -> bool {
	if squash(old, None) == squash(new, None) {
		return true;
	}
	let Some(rules) = imports_for(path) else {
		return false;
	};
	let mut saw_import = false;
	let mut importish = |lines: &[&str]| {
		lines
			.iter()
			.map(|l| l.trim())
			.filter(|l| !l.is_empty())
			.all(|line| {
				if rules.starter.is_match(line) {
					saw_import = true;
					true
				} else {
					rules.continuation.is_match(line)
				}
			})
	};
	let (old_ok, new_ok) = (importish(old), importish(new));
	if old_ok && new_ok && saw_import {
		return true;
	}
	// Mixed block: whole-line imports dropped, the rest must be a reflow.
	squash(old, Some(&rules.removable)) == squash(new, Some(&rules.removable))
}

/// Demotes noise blocks of `doc` to context, drops hunks left without
/// changes and recounts additions and deletions.
pub fn demote(doc: &mut DiffDoc) {
	let path = doc.request.path.clone();
	let rows = &mut doc.rows;
	let mut i = 0;
	while i < rows.len() {
		if !is_change(rows[i].kind) {
			i += 1;
			continue;
		}
		let end = rows[i..]
			.iter()
			.position(|r| !is_change(r.kind))
			.map_or(rows.len(), |n| i + n);
		let block = &rows[i..end];
		let old: Vec<&str> = block
			.iter()
			.filter_map(|r| r.old.as_ref().map(|l| l.text.as_str()))
			.collect();
		let new: Vec<&str> = block
			.iter()
			.filter_map(|r| r.new.as_ref().map(|l| l.text.as_str()))
			.collect();
		if is_noise(&old, &new, &path) {
			for row in &mut rows[i..end] {
				row.kind = RowKind::Context;
				for line in [&mut row.old, &mut row.new].into_iter().flatten() {
					line.mark = None;
				}
			}
		}
		i = end;
	}

	// Drop hunks whose rows are all context now, re-indexing the rest.
	let mut kept_rows: Vec<DiffRow> = Vec::with_capacity(rows.len());
	let mut kept_hunks = Vec::with_capacity(doc.hunks.len());
	let starts: Vec<usize> = doc.hunks.iter().map(|h| h.row).collect();
	for (n, hunk) in doc.hunks.drain(..).enumerate() {
		let end = starts.get(n + 1).copied().unwrap_or(rows.len());
		let body = &rows[hunk.row..end];
		if body.iter().any(|r| is_change(r.kind)) {
			let mut hunk = hunk;
			hunk.row = kept_rows.len();
			kept_rows.extend_from_slice(body);
			kept_hunks.push(hunk);
		}
	}
	doc.rows = kept_rows;
	doc.hunks = kept_hunks;
	let count = |pick: fn(&DiffRow) -> bool| {
		u32::try_from(doc.rows.iter().filter(|r| pick(r)).count()).unwrap_or(u32::MAX)
	};
	doc.adds = count(|r| matches!(r.kind, RowKind::Changed | RowKind::Added) && r.new.is_some());
	doc.dels = count(|r| matches!(r.kind, RowKind::Changed | RowKind::Deleted) && r.old.is_some());
}

/// Whether a row kind is a change.
const fn is_change(kind: RowKind) -> bool {
	matches!(kind, RowKind::Changed | RowKind::Added | RowKind::Deleted)
}

/// Sorted table of standard Git / GitHub / Gitmoji `:shortcode:` names
/// (without colons) mapped to Unicode emojis.
const EMOJI_SHORTCODES: &[(&str, &str)] = &[
	("+1", "👍"),
	("-1", "👎"),
	("100", "💯"),
	("adhesive_bandage", "🩹"),
	("alembic", "⚗️"),
	("alien", "👽"),
	("ambulance", "🚑"),
	("arrow_down", "⬇️"),
	("arrow_up", "⬆️"),
	("art", "🎨"),
	("beers", "🍻"),
	("bento", "🍱"),
	("bookmark", "🔖"),
	("boom", "💥"),
	("bricks", "🧱"),
	("bug", "🐛"),
	("building_construction", "🏗️"),
	("bulb", "💡"),
	("busts_in_silhouette", "👥"),
	("camera_flash", "📸"),
	("card_file_box", "🗃️"),
	("chart_with_upwards_trend", "📈"),
	("checkered_flag", "🏁"),
	("children_crossing", "🚸"),
	("clown_face", "🤡"),
	("coffin", "⚰️"),
	("construction", "🚧"),
	("construction_worker", "👷"),
	("dizzy", "💫"),
	("egg", "🥚"),
	("eyes", "👀"),
	("fire", "🔥"),
	("gear", "⚙️"),
	("globe_with_meridians", "🌐"),
	("goal_net", "🥅"),
	("hammer", "🔨"),
	("heart", "❤️"),
	("heavy_minus_sign", "➖"),
	("heavy_plus_sign", "➕"),
	("iphone", "📱"),
	("key", "🔑"),
	("label", "🏷️"),
	("lipstick", "💄"),
	("lock", "🔒"),
	("loud_sound", "🔊"),
	("mag", "🔍"),
	("memo", "📝"),
	("money_with_wings", "💸"),
	("monocle_face", "🧐"),
	("mute", "🔇"),
	("necktie", "👔"),
	("package", "📦"),
	("passport_control", "🛂"),
	("pencil2", "✏️"),
	("poop", "💩"),
	("pushpin", "📌"),
	("recycle", "♻️"),
	("rewind", "⏪"),
	("rocket", "🚀"),
	("safety_vest", "🦺"),
	("see_no_evil", "🙈"),
	("seedling", "🌱"),
	("shield", "🛡️"),
	("sparkles", "✨"),
	("speech_balloon", "💬"),
	("star", "⭐"),
	("stethoscope", "🩺"),
	("tada", "🎉"),
	("technologist", "🧑‍💻"),
	("test_tube", "🧪"),
	("thread", "🧵"),
	("thumbsdown", "👎"),
	("thumbsup", "👍"),
	("triangular_flag_on_post", "🚩"),
	("truck", "🚚"),
	("twisted_rightwards_arrows", "🔀"),
	("warning", "⚠️"),
	("wastebasket", "🗑️"),
	("wheelchair", "♿"),
	("white_check_mark", "✅"),
	("wrench", "🔧"),
	("zap", "⚡"),
];

/// One piece of a string split around recognized `:shortcode:` emoji tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmojiSegment<'a> {
	/// Plain literal text.
	Text(&'a str),
	/// A recognized shortcode (`raw`, e.g. `":sparkles:"`) and its emoji glyph.
	Emoji {
		/// Original `:shortcode:` slice preserved when copying.
		raw:   &'a str,
		/// Unicode emoji glyph for display.
		glyph: &'static str,
	},
}

/// Looks up a Git/GitHub emoji shortcode name (without surrounding colons).
pub fn emoji_shortcode(name: &str) -> Option<&'static str> {
	EMOJI_SHORTCODES
		.binary_search_by_key(&name, |&(k, _)| k)
		.ok()
		.map(|i| EMOJI_SHORTCODES[i].1)
}

/// Calls `visit` for each plain-text or recognized `:shortcode:` segment in
/// `text`, returning `true` if at least one shortcode matched.
pub fn scan_emoji_shortcodes<'a>(text: &'a str, mut visit: impl FnMut(EmojiSegment<'a>)) -> bool {
	if !text.contains(':') {
		if !text.is_empty() {
			visit(EmojiSegment::Text(text));
		}
		return false;
	}
	let bytes = text.as_bytes();
	let mut matched = false;
	let mut emitted = 0;
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b':' {
			let mut j = i + 1;
			while j < bytes.len()
				&& (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'+' | b'-'))
			{
				j += 1;
			}
			if j > i + 1
				&& j < bytes.len()
				&& bytes[j] == b':'
				&& let Some(glyph) = emoji_shortcode(&text[i + 1..j])
			{
				if emitted < i {
					visit(EmojiSegment::Text(&text[emitted..i]));
				}
				visit(EmojiSegment::Emoji { raw: &text[i..=j], glyph });
				matched = true;
				emitted = j + 1;
				i = j + 1;
				continue;
			}
		}
		i += 1;
	}
	if emitted < text.len() {
		visit(EmojiSegment::Text(&text[emitted..]));
	}
	matched
}

/// Replaces recognized `:shortcode:` tokens in `text` with Unicode emojis,
/// returning borrowed text when nothing matches.
pub fn replace_emoji_shortcodes(text: &str) -> std::borrow::Cow<'_, str> {
	if !text.contains(':') {
		return std::borrow::Cow::Borrowed(text);
	}
	let mut out = String::new();
	let mut any = false;
	scan_emoji_shortcodes(text, |seg| match seg {
		EmojiSegment::Text(s) => out.push_str(s),
		EmojiSegment::Emoji { glyph, .. } => {
			any = true;
			out.push_str(glyph);
		},
	});
	if any {
		std::borrow::Cow::Owned(out)
	} else {
		std::borrow::Cow::Borrowed(text)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn emoji_table_is_sorted_and_unique() {
		for pair in EMOJI_SHORTCODES.windows(2) {
			assert!(
				pair[0].0 < pair[1].0,
				"emoji table out of order: {:?} >= {:?}",
				pair[0].0,
				pair[1].0
			);
		}
	}

	#[test]
	fn replaces_known_emoji_shortcodes_and_leaves_unknown_intact() {
		assert_eq!(replace_emoji_shortcodes(":sparkles: add feature"), "✨ add feature");
		assert_eq!(
			replace_emoji_shortcodes(":bug: fix crash :fire: remove dead code"),
			"🐛 fix crash 🔥 remove dead code"
		);
		assert_eq!(
			replace_emoji_shortcodes(":rocket::tada: release :white_check_mark:"),
			"🚀🎉 release ✅"
		);
		assert_eq!(
			replace_emoji_shortcodes("fix: handle foo::bar and :not_an_emoji:"),
			"fix: handle foo::bar and :not_an_emoji:"
		);
		let plain = "plain commit message";
		assert!(matches!(replace_emoji_shortcodes(plain), std::borrow::Cow::Borrowed(_)));
	}

	#[test]
	fn scans_emoji_segments_preserving_raw_shortcodes() {
		let mut parts = Vec::new();
		let found = scan_emoji_shortcodes("feat: :zap: faster :lock: auth", |seg| parts.push(seg));
		assert!(found);
		assert_eq!(parts, vec![
			EmojiSegment::Text("feat: "),
			EmojiSegment::Emoji { raw: ":zap:", glyph: "⚡" },
			EmojiSegment::Text(" faster "),
			EmojiSegment::Emoji { raw: ":lock:", glyph: "🔒" },
			EmojiSegment::Text(" auth"),
		]);
	}

	#[test]
	fn reflows_are_noise() {
		// Re-indentation, a split call and a removed blank line.
		assert!(is_noise(&["  foo(a, b);", ""], &["foo(", "    a,", "    b);"], "x.c"));
		assert!(!is_noise(&["foo(a, b);"], &["foo(a, c);"], "x.c"));
	}

	#[test]
	fn import_only_blocks_are_noise_per_language() {
		assert!(is_noise(&["use std::fs;"], &["use std::{fs, io};"], "lib.rs"));
		assert!(is_noise(
			&["import { a } from \"x\";"],
			&["import {", "  a,", "  b,", "} from \"x\";"],
			"m.ts"
		));
		assert!(is_noise(
			&["import \"fmt\""],
			&["import (", "\t\"fmt\"", "\t\"os\"", ")"],
			"main.go"
		));
		// Not recognized for other languages, and a real change stays.
		assert!(!is_noise(&["use std::fs;"], &["use std::{fs, io};"], "notes.txt"));
		assert!(!is_noise(&["use std::fs;"], &["use std::fs;", "fn main() {}"], "lib.rs"));
		// Mixed: an import added beside a pure reflow.
		assert!(is_noise(&["let x = f(1,2);"], &["use a::b;", "let x = f(1, 2);"], "lib.rs"));
	}
}

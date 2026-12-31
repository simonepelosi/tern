//! Display formatting shared by the views: relative and absolute dates,
//! path splitting and counts (initials and mark colors are kit's
//! [`stencil_kit::initials`] / [`stencil_kit::avatar_background`]).

use std::fmt::Write as _;

use jiff::{Timestamp, Zoned, tz::TimeZone};
pub use stencil_git::formatting::{
	EmojiSegment, emoji_shortcode, replace_emoji_shortcodes, scan_emoji_shortcodes,
};
use stencil_git::settings::DateFormat;

/// Uppercases a label's first character, if present.
pub(super) fn capitalize(s: &str) -> String {
	let mut chars = s.chars();
	chars
		.next()
		.map_or_default(|c| c.to_uppercase().chain(chars).collect())
}

/// Unix time `secs` in the local zone: `Mar 4, 2026 · 14:07`.
pub fn date(secs: i64) -> String {
	let Ok(ts) = Timestamp::from_second(secs) else {
		return String::new();
	};
	ts.to_zoned(zone())
		.strftime("%b %-d, %Y · %H:%M")
		.to_string()
}

/// Unix time `secs` compactly for graph rows: `14:07` today, `Mar 4` this
/// year, `Mar 4, 2024` before.
pub fn short_date(secs: i64, now: i64) -> String {
	let (Ok(ts), Ok(now)) = (Timestamp::from_second(secs), Timestamp::from_second(now)) else {
		return String::new();
	};
	let zone = zone();
	let (at, today) = (ts.to_zoned(zone.clone()), now.to_zoned(zone));
	if at.date() == today.date() {
		at.strftime("%H:%M").to_string()
	} else if at.year() == today.year() {
		at.strftime("%b %-d").to_string()
	} else {
		at.strftime("%b %-d, %Y").to_string()
	}
}

/// Formats `secs` for the graph's date column according to `format` and
/// `custom`.
pub fn commit_date(secs: i64, now: i64, format: DateFormat, custom: &str) -> String {
	match format {
		DateFormat::Relative => stencil_time::ago(now, secs, stencil_time::Format::COMPACT),
		DateFormat::Short => short_date(secs, now),
		DateFormat::Iso => {
			let Ok(ts) = Timestamp::from_second(secs) else {
				return String::new();
			};
			ts.to_zoned(zone()).strftime("%Y-%m-%d %H:%M").to_string()
		},
		DateFormat::Custom => {
			let pattern = custom.trim();
			if pattern.is_empty() {
				return short_date(secs, now);
			}
			let Ok(ts) = Timestamp::from_second(secs) else {
				return String::new();
			};
			format_custom(&ts.to_zoned(zone()), pattern)
		},
	}
}

/// Formats `at` with Moment-style custom date/time tokens (`YYYY`, `YY`,
/// `MMMM`, `MMM`, `MM`, `M`, `DD`, `Do`, `D`, `dddd`, `ddd`, `dd`, `HH`,
/// `H`, `hh`, `h`, `mm`, `m`, `ss`, `s`, `A`, `a`, `[literal]`).
fn format_custom(at: &Zoned, pattern: &str) -> String {
	let mut out = String::with_capacity(pattern.len() + 8);
	let mut rest = pattern;
	let year = at.year();
	let month = at.month();
	let day = at.day();
	let hour24 = at.hour();
	let hour12 = match hour24 % 12 {
		0 => 12,
		h => h,
	};
	let minute = at.minute();
	let second = at.second();
	while !rest.is_empty() {
		if let Some(after) = rest.strip_prefix('[') {
			if let Some((lit, tail)) = after.split_once(']') {
				out.push_str(lit);
				rest = tail;
				continue;
			}
			out.push_str(after);
			break;
		}
		if let Some(tail) = rest.strip_prefix("YYYY") {
			let _ = write!(out, "{year:04}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("YY") {
			let _ = write!(out, "{:02}", year.rem_euclid(100));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("MMMM") {
			let _ = write!(out, "{}", at.strftime("%B"));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("MMM") {
			let _ = write!(out, "{}", at.strftime("%b"));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("MM") {
			let _ = write!(out, "{month:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('M') {
			let _ = write!(out, "{month}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("Do") {
			let suffix = match day % 100 {
				11..=13 => "th",
				_ => match day % 10 {
					1 => "st",
					2 => "nd",
					3 => "rd",
					_ => "th",
				},
			};
			let _ = write!(out, "{day}{suffix}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("DD") {
			let _ = write!(out, "{day:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('D') {
			let _ = write!(out, "{day}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("dddd") {
			let _ = write!(out, "{}", at.strftime("%A"));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("ddd") {
			let _ = write!(out, "{}", at.strftime("%a"));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("dd") {
			let short = at.strftime("%a").to_string();
			out.push_str(short.get(..2).unwrap_or(&short));
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("HH") {
			let _ = write!(out, "{hour24:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('H') {
			let _ = write!(out, "{hour24}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("hh") {
			let _ = write!(out, "{hour12:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('h') {
			let _ = write!(out, "{hour12}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("mm") {
			let _ = write!(out, "{minute:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('m') {
			let _ = write!(out, "{minute}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix("ss") {
			let _ = write!(out, "{second:02}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('s') {
			let _ = write!(out, "{second}");
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('A') {
			out.push_str(if hour24 < 12 { "AM" } else { "PM" });
			rest = tail;
		} else if let Some(tail) = rest.strip_prefix('a') {
			out.push_str(if hour24 < 12 { "am" } else { "pm" });
			rest = tail;
		} else if let Some(ch) = rest.chars().next() {
			out.push(ch);
			rest = &rest[ch.len_utf8()..];
		}
	}
	out
}

/// The zone dates show in: UTC while the harness pins the clock, so shots
/// match everywhere, as the Clock widget tells it; else the system's.
pub(super) fn zone() -> TimeZone {
	if stencil_time::clock::pinned().is_some() {
		TimeZone::UTC
	} else {
		TimeZone::system()
	}
}

/// Repository root `root` for display: on this machine with the home
/// directory shortened to `~` ([`crate::session::display_path`]), as the
/// headless session's private home shows the same in every run.
pub fn root(root: &stencil_git::repos::Place) -> String {
	if crate::session::hosts::on_this_machine(root.host) {
		crate::session::display_path(&root.root)
	} else {
		root.root.display().to_string()
	}
}

/// Now as Unix seconds ([`stencil_time::clock::now`]: pinned in headless runs).
pub fn now() -> i64 {
	stencil_time::clock::now().as_second()
}

/// `path` split into its directory (with the trailing `/`, empty at the
/// root) and file name.
pub fn split_path(path: &str) -> (&str, &str) {
	match path.rfind('/') {
		Some(at) => (&path[..=at], &path[at + 1..]),
		None => ("", path),
	}
}

/// `n` with `one` or `many` (`1 file`, `3 files`).
pub fn count(n: usize, one: &str, many: &str) -> String {
	format!("{n} {}", if n == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
	use jiff::{Timestamp, tz::TimeZone};
	use stencil_git::settings::DateFormat;

	use super::{commit_date, count, format_custom, replace_emoji_shortcodes, split_path};

	#[test]
	fn paths_split_at_the_last_slash() {
		assert_eq!(split_path("src/ui/app.rs"), ("src/ui/", "app.rs"));
		assert_eq!(split_path("README.md"), ("", "README.md"));
	}

	#[test]
	fn counts_pick_singular_or_plural() {
		assert_eq!(count(1, "file", "files"), "1 file");
		assert_eq!(count(2, "file", "files"), "2 files");
	}

	#[test]
	fn emoji_shortcodes_render_in_summaries() {
		assert_eq!(replace_emoji_shortcodes(":sparkles: new feature"), "✨ new feature");
		assert_eq!(replace_emoji_shortcodes(":bug: fix"), "🐛 fix");
		assert_eq!(replace_emoji_shortcodes("chore: keep :unknown:"), "chore: keep :unknown:");
	}

	#[test]
	fn custom_date_tokens_and_presets_format_cleanly() {
		let ts = Timestamp::from_second(1_772_633_220).unwrap(); // 2026-03-04 14:07:00 UTC
		let at = ts.to_zoned(TimeZone::UTC);
		assert_eq!(format_custom(&at, "YYYY-MM-DD HH:mm:ss"), "2026-03-04 14:07:00");
		assert_eq!(format_custom(&at, "MMM Do, YY h:mm a"), "Mar 4th, 26 2:07 pm");
		assert_eq!(format_custom(&at, "ddd [at] HH:mm"), "Wed at 14:07");
		assert_eq!(format_custom(&at, "MMMM D, YYYY hh:mm A"), "March 4, 2026 02:07 PM");

		// Empty custom pattern falls back to short_date without panicking.
		let fallback = commit_date(1_772_633_220, 1_772_633_220, DateFormat::Custom, "  ");
		assert_eq!(fallback, commit_date(1_772_633_220, 1_772_633_220, DateFormat::Short, ""));
		// ISO preset matches YYYY-MM-DD HH:MM structure.
		let iso = commit_date(1_772_633_220, 1_772_633_220, DateFormat::Iso, "");
		assert_eq!(iso.len(), 16);
		assert_eq!(&iso[4..5], "-");
		assert_eq!(&iso[7..8], "-");
		assert_eq!(&iso[10..11], " ");
		assert_eq!(&iso[13..14], ":");
	}
}

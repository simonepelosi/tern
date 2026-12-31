//! Characters a reader cannot see: invisible ones, and the controls that
//! reorder the text around them. Where a person decides by what a text says,
//! each shows as a marker (`<U+202E>`) instead of acting on its neighbours.

use std::{borrow::Cow, fmt::Write as _};

use crate::fonts::emoji_capable;

/// `-stencil-hidden-text`: how [`is_hidden`] characters draw. The source
/// text and the offsets into it stay as they are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HiddenText {
	/// `normal`: as Unicode has them, unseen.
	#[default]
	Normal,
	/// `mark`: each as a marker, but for the joiners, variation selectors and
	/// tags that emoji, ideographs and the Arabic, Indic and Mongolian scripts
	/// are spelled with.
	Mark,
	/// `mark-all`: each as a marker, those too (commands).
	MarkAll,
}

/// Whether `ch` draws nothing or changes the direction of its neighbours.
///
/// These are the bidirectional controls, Unicode's default ignorable
/// characters (zero-width and format characters, the joiners, variation
/// selectors, blank fillers and tags), the blank braille pattern and the
/// control characters; not spaces, tabs and line breaks (`\n`, `\r`).
///
/// This list is for showing them. `stencil_term::status::invisible` is a
/// shorter one, for dropping them from a program's status line, and every
/// character there belongs here too.
pub const fn is_hidden(ch: char) -> bool {
	matches!(
		ch as u32,
		0x00..=0x08
			| 0x0B..=0x0C
			| 0x0E..=0x1F
			| 0x7F..=0x9F
			| 0xAD
			| 0x34F
			| 0x61C
			| 0x115F..=0x1160
			| 0x17B4..=0x17B5
			| 0x180B..=0x180F
			| 0x200B..=0x200F
			| 0x202A..=0x202E
			| 0x2060..=0x206F
			| 0x2800
			| 0x3164
			| 0xFE00..=0xFE0F
			| 0xFEFF
			| 0xFFA0
			| 0xFFF0..=0xFFFB
			| 0x1BCA0..=0x1BCA3
			| 0x1D173..=0x1D17A
			| 0xE0000..=0xE0FFF
	)
}

/// Whether `ch` belongs to a script whose spelling uses the joiners: Arabic
/// and its kin, the Indic scripts, Myanmar, Khmer and Mongolian.
const fn joining_script(ch: char) -> bool {
	matches!(
		ch as u32,
		0x620..=0x8FF
			| 0x900..=0xDFF
			| 0x1000..=0x109F
			| 0x1780..=0x17FF
			| 0x1820..=0x18AF
			| 0xFB50..=0xFDFF
			| 0xFE70..=0xFEFC
	) && !is_hidden(ch)
}

/// The Indic signs that kill a vowel; a joiner may end a word after one.
const fn virama(ch: char) -> bool {
	matches!(
		ch as u32,
		0x94d | 0x9cd | 0xa4d | 0xacd | 0xb4d | 0xbcd | 0xc4d | 0xccd | 0xd4d | 0xdca
	)
}

/// Whether `ch` is an Arabic letter that joins the one after it: U+200D keeps
/// that form where nothing follows, as abbreviations do (heh, U+200D, a dot).
const fn joins_onward(ch: char) -> bool {
	matches!(
		ch as u32,
		0x620
			| 0x626
			| 0x628
			| 0x62a..=0x62e
			| 0x633..=0x647
			| 0x649..=0x64a
			| 0x66e..=0x66f
			| 0x678..=0x687
			| 0x69a..=0x6bf
			| 0x6c1..=0x6c2
			| 0x6cc
			| 0x6ce
			| 0x6d0..=0x6d1
			| 0x6fa..=0x6fc
			| 0x6ff
			| 0x750..=0x758
			| 0x75c..=0x76a
			| 0x76d..=0x770
			| 0x772
			| 0x775..=0x777
			| 0x77a..=0x77f
			| 0x886
			| 0x889..=0x88d
			| 0x8a0..=0x8a9
			| 0x8af..=0x8b0
			| 0x8b3..=0x8b8
			| 0x8ba..=0x8c8
	)
}

/// Whether the joiner `ch` spells something between `before` and `next`.
fn joins(before: &str, ch: char, next: Option<char>) -> bool {
	let emoji = |c: char| !c.is_ascii() && emoji_capable(c);
	let Some(prev) = before.chars().rev().find(|&c| c != '\u{fe0f}') else {
		return false;
	};
	if joining_script(prev) && (virama(prev) || next.is_some_and(joining_script)) {
		return true;
	}
	if ch == '\u{200d}' {
		(emoji(prev) && next.is_some_and(emoji)) || joins_onward(prev)
	} else {
		// A Persian suffix on a word in another script.
		prev.is_alphanumeric() && next.is_some_and(|c| joining_script(c) && c.is_alphabetic())
	}
}

/// The tags that, after a black flag, spell the flags of England, Scotland
/// and Wales (`gbeng`, `gbsct`, `gbwls` and the tag that ends them).
const FLAGS: [&str; 3] = [
	"\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
	"\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
	"\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}",
];

/// Whether the tag `ch` between `before` and `rest` is part of a whole one of
/// [`FLAGS`]; any other tag could carry text nobody sees.
fn flags(before: &str, ch: char, rest: &str) -> bool {
	FLAGS.iter().any(|flag| {
		flag.match_indices(ch).any(|(at, tag)| {
			before
				.strip_suffix(&flag[..at])
				.is_some_and(|base| base.ends_with('\u{1f3f4}'))
				&& rest.starts_with(&flag[at + tag.len()..])
		})
	})
}

/// Whether `ch` is a CJK ideograph.
const fn ideograph(ch: char) -> bool {
	matches!(ch as u32, 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x3FFFF)
}

/// Whether the variation selector `ch` picks a form of what `before` ends in:
/// an emoji's (a keycap's before `next`), an ideograph's or a Mongolian
/// letter's.
fn selects(before: &str, ch: char, next: Option<char>) -> bool {
	let Some(prev) = before.chars().next_back() else {
		return false;
	};
	match ch as u32 {
		0xfe0e..=0xfe0f => emoji_capable(prev) && (!prev.is_ascii() || next == Some('\u{20e3}')),
		0xfe00..=0xfe0d | 0xe0100..=0xe01ef => ideograph(prev),
		0x180b..=0x180d | 0x180f => matches!(prev as u32, 0x1820..=0x18aa),
		_ => false,
	}
}

/// Appends `ch`, which follows `out` and precedes `rest`, as `mode` draws it.
pub fn push(out: &mut String, ch: char, rest: &str, mode: HiddenText) {
	let marked = is_hidden(ch)
		&& match mode {
			HiddenText::Normal => false,
			HiddenText::Mark => {
				let next = rest.chars().next();
				!match ch {
					'\u{200c}' | '\u{200d}' => joins(out, ch, next),
					'\u{e0020}'..='\u{e007f}' => flags(out, ch, rest),
					_ => selects(out, ch, next),
				}
			},
			HiddenText::MarkAll => true,
		};
	if marked {
		let _ = write!(out, "<U+{:04X}>", ch as u32);
	} else {
		out.push(ch);
	}
}

/// `text` as `mode` draws it, for text drawn outside this crate's layout, such
/// as a system notification.
pub fn marked(text: &str, mode: HiddenText) -> Cow<'_, str> {
	if mode == HiddenText::Normal || !text.contains(is_hidden) {
		return Cow::Borrowed(text);
	}
	let mut out = String::with_capacity(text.len() + 16);
	for (at, ch) in text.char_indices() {
		push(&mut out, ch, &text[at + ch.len_utf8()..], mode);
	}
	Cow::Owned(out)
}

#[cfg(test)]
mod tests {
	use super::{HiddenText, marked};

	#[test]
	fn hidden_characters_show_and_spelling_stays() {
		for hidden in [
			'\0',
			'\u{7}',
			'\u{8}',
			'\u{b}',
			'\u{1b}',
			'\u{7f}',
			'\u{9b}',
			'\u{2800}',
			'\u{ad}',
			'\u{61c}',
			'\u{180e}',
			'\u{200b}',
			'\u{200e}',
			'\u{200f}',
			'\u{202a}',
			'\u{202e}',
			'\u{2060}',
			'\u{2064}',
			'\u{2066}',
			'\u{2069}',
			'\u{feff}',
			'\u{e0041}',
			'\u{200c}',
			'\u{200d}',
			'\u{180b}',
			'\u{fe00}',
			'\u{fe0f}',
			'\u{1d173}',
			'\u{e0080}',
			'\u{e0100}',
			'\u{e01ef}',
			'\u{e0fff}',
		] {
			for mode in [HiddenText::Mark, HiddenText::MarkAll] {
				let shown = format!("a<U+{:04X}>b", hidden as u32);
				assert_eq!(marked(&format!("a{hidden}b"), mode), shown);
			}
		}
		for spelled in [
			"ls\t-la\r\npwd\n⠿",
			"שלום עולם",
			"مرحبا بالعالم",
			"می\u{200c}خواهم",
			"क्\u{200d}ष",
			"അവന്\u{200d}",
			"👩\u{200d}💻 ❤\u{fe0f}\u{200d}🔥",
			"⚡\u{fe0f} ⌚\u{fe0e} 1\u{fe0f}\u{20e3}",
			"葛\u{e0100}城市 神\u{fe00}",
			"ᠠ\u{180b}ᠨ",
			"Workplane\u{200c}ای MP3\u{200c}ها",
			"۱۴۰۳ ه\u{200d}.ق",
			"🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
			"🏴\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}",
			"🏴\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}🏴",
		] {
			assert_eq!(marked(spelled, HiddenText::Mark), spelled);
		}
		// Joiners and tags that spell nothing all show.
		for stray in [
			"Tern\u{200c}\u{200c}ها",
			"Tern\u{200d}ها",
			"Tern\u{200c}۔",
			"ه\u{200c}.ق",
			"د\u{200d}.",
			// Another region, a flag without its end, one without its flag.
			"🏴\u{e0075}\u{e0073}\u{e0063}\u{e0061}\u{e007f}",
			"🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}",
			"a\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
		] {
			assert_eq!(marked(stray, HiddenText::Mark), marked(stray, HiddenText::MarkAll));
		}
		let england = "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
		assert_eq!(
			marked(&format!("{england}\u{e0061}"), HiddenText::Mark),
			format!("{england}<U+E0061>")
		);
		assert_eq!(marked("ه\u{200d}\u{200d}.", HiddenText::Mark), "ه\u{200d}<U+200D>.");
		// A command shows every one.
		for (sent, shown) in [
			("👩\u{200d}💻", "👩<U+200D>💻"),
			("rm build\u{e0100}", "rm build<U+E0100>"),
			("rm 葛\u{e0100}", "rm 葛<U+E0100>"),
			("rm 1\u{fe0f}", "rm 1<U+FE0F>"),
			("rm ⚡\u{fe0f}", "rm ⚡<U+FE0F>"),
		] {
			assert_eq!(marked(sent, HiddenText::MarkAll), shown);
		}
		assert_eq!(marked("می\u{200c}\u{200c}خ", HiddenText::Mark), "می<U+200C><U+200C>خ");
	}
}

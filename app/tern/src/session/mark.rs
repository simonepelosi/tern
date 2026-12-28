//! A title's card form, `<icon> <CODE>: <title>` (`🧪 FLAKY: Fix flaky park
//! tests`), which omp's titler names its sessions with ([`Mark`]).
//!
//! The icon (an emoji or a Nerd Fonts glyph) goes on the pane's Deck tile in
//! place of its program's (`view::deck`); a parked pane's card takes the
//! code for its index, on both sides, and the title for its back
//! (`view::park`).

use std::{borrow::Cow, fmt};

/// Most chars an icon has.
const ICON_MAX: usize = 8;
/// Most chars a code has.
const CODE_MAX: usize = 8;

/// A title in the card form, in pieces ([`Pane::mark`](super::Pane::mark)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark<'a> {
	/// The icon picturing the work.
	pub icon:  Glyph,
	/// 1-8 capitals or digits naming it (`FLAKY`, `Z3`).
	pub code:  Cow<'a, str>,
	/// The title after the card.
	pub title: Cow<'a, str>,
}

fn split(title: &str) -> Option<(Glyph, &str, &str)> {
	let (head, title) = title.split_once(": ")?;
	let (icon, code) = head.split_once(' ')?;
	let title = title.trim();
	let icon_ok =
		(1..=ICON_MAX).contains(&icon.chars().count()) && icon.chars().all(|c| !c.is_ascii());
	let code_ok = (1..=CODE_MAX).contains(&code.len())
		&& code
			.bytes()
			.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
	(icon_ok && code_ok && !title.is_empty()).then(|| (Glyph::new(icon), code, title))
}

impl<'a> Mark<'a> {
	/// `title`'s pieces when it is in the card form: an icon of 1-8 chars,
	/// none of them ASCII, a space, the code, `: ` and a title. An ordinary
	/// title with a colon (`Fix: the parser`) has none.
	pub fn of(title: &'a str) -> Option<Self> {
		let (icon, code, title) = split(title)?;
		Some(Self { icon, code: Cow::Borrowed(code), title: Cow::Borrowed(title) })
	}

	/// [`Self::of`] over a borrowed or owned title, borrowing without
	/// allocating when `title` is borrowed.
	pub fn of_cow(title: Cow<'a, str>) -> Option<Self> {
		match title {
			Cow::Borrowed(s) => Self::of(s),
			Cow::Owned(s) => {
				let (icon, code, rest) = split(&s)?;
				Some(Self {
					icon,
					code: Cow::Owned(code.to_owned()),
					title: Cow::Owned(rest.to_owned()),
				})
			},
		}
	}
}

/// A card-form title's icon, held inline so a Deck card stays `Copy` and
/// building one allocates nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Glyph {
	/// Its UTF-8, then zeros.
	utf8: [u8; 4 * ICON_MAX],
	/// How many bytes of `utf8` it takes.
	len:  u8,
}

impl Glyph {
	/// `icon`, which has at most [`ICON_MAX`] chars.
	fn new(icon: &str) -> Self {
		let mut utf8 = [0; 4 * ICON_MAX];
		utf8[..icon.len()].copy_from_slice(icon.as_bytes());
		Self { utf8, len: icon.len() as u8 }
	}

	/// The icon's text.
	pub fn as_str(&self) -> &str {
		// Always whole: `new` copies a `str`.
		std::str::from_utf8(&self.utf8[..usize::from(self.len)]).unwrap_or_default()
	}
}

impl fmt::Debug for Glyph {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Debug::fmt(self.as_str(), f)
	}
}

#[cfg(test)]
mod tests {
	use super::Mark;

	/// `title`'s icon, code and title, when it is in the card form.
	fn parts(title: &str) -> Option<(String, String, String)> {
		Mark::of(title)
			.map(|m| (m.icon.as_str().to_owned(), m.code.into_owned(), m.title.into_owned()))
	}

	#[test]
	fn a_card_form_title_splits_into_icon_code_and_title() {
		let card = |icon: &str, code: &str, title: &str| {
			Some((icon.to_owned(), code.to_owned(), title.to_owned()))
		};
		assert_eq!(
			parts("🧪 FLAKY: Fix flaky park tests"),
			card("🧪", "FLAKY", "Fix flaky park tests")
		);
		// Variation selectors, Nerd Fonts glyphs and digits.
		assert_eq!(parts("🗄️ Z3: Exclude z3"), card("🗄️", "Z3", "Exclude z3"));
		assert_eq!(parts("\u{f0e7} BUN: Fix CPU"), card("\u{f0e7}", "BUN", "Fix CPU"));
		// The longest icon fits whole: eight chars of four bytes each.
		let long = "🧪🧪🧪🧪🧪🧪🧪🧪";
		assert_eq!(parts(&format!("{long} EIGHT: x")), card(long, "EIGHT", "x"));
		// Ordinary titles keep their colon.
		assert_eq!(parts("Fix: the parser"), None);
		assert_eq!(parts("🧪 Flaky: fix it"), None, "codes are capitals");
		assert_eq!(parts("🧪 FLAKIEST: fix it"), card("🧪", "FLAKIEST", "fix it"));
		assert_eq!(parts("🧪 FLAKINESS: fix it"), None, "at most 8");
		assert_eq!(parts("ab CD: two letters are no icon"), None);
		assert_eq!(parts("🧪🧪🧪🧪🧪🧪🧪🧪🧪 NINE: too long an icon"), None);
		assert_eq!(parts("🧪 FLAKY: "), None, "a title follows");
	}
}

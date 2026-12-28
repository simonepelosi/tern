//! Tern's own themes: CSS files laid over a base theme.
//!
//! A CSS theme (`campfire.css` in [`super::folder`]) names the theme it
//! builds on in a leading `@import "dark-gruvbox";`, any theme of the
//! catalog (a CSS one too); without one it builds on omp's default for the
//! appearance its `:root` `color-scheme` names, dark when it names neither.
//! The view lays the sheets of the chain over the base's colors in the
//! override origin, every declaration `!important`
//! ([`stencil_ui::SheetOrigin::Override`]), so a theme restyles anything in
//! Tern. What Tern draws or tells programs outside CSS (picker swatches,
//! OSC 4/10/11/12 answers) follows its `:root` colors ([`Sheet::apply`]).
//!
//! ```css
//! @import "dark-gruvbox";
//!
//! :root {
//! 	--tv-bg: #1d2021;
//! 	--ansi4: light-dark(#076678, #83a598);
//! 	--omp-mdHeading: #fabd2f;
//! }
//! .tn-tab.on { font-weight: 600; }
//! ```

use std::{borrow::Cow, collections::BTreeMap};

use stencil_color::Rgb8;
use stencil_ui::css::{
	self, Compound, DeclValue, Keyword, Property, PseudoClass, Scheme, Selector, Value,
};

use super::{ANSI_TOKENS, Variant};

/// A CSS theme file, parsed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Sheet {
	/// The theme its leading `@import` names.
	pub base: Option<String>,
	/// The file's text with that `@import` blanked out, so lines and columns
	/// stay the file's.
	pub body: String,
	/// The appearance its `:root` `color-scheme` names: `None` when it names
	/// neither or both.
	pub dark: Option<bool>,
	/// Its `:root` custom properties (later ones win), over the ones of the
	/// CSS themes it builds on ([`Self::over`]).
	vars:     BTreeMap<String, String>,
}

/// Why a CSS theme is left out of the catalog.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum Error {
	/// A leading `@import` that names no theme the way a theme names one.
	#[error("{}", stencil_i18n::tr!("cli.themes_css.error_import"))]
	Import,
}

impl Sheet {
	/// Parses theme file `text` (`file` names it in the CSS errors, which
	/// leave the declarations they name out and keep the rest).
	///
	/// # Errors
	///
	/// [`Error::Import`] for a leading `@import` without a quoted name and
	/// a closing `;`.
	pub fn parse(text: &str, file: &str) -> Result<(Self, Vec<css::ParseError>), Error> {
		let (base, body) = base(text)?;
		let (sheet, errors) = css::parse_stylesheet(&body, file);
		let mut vars = BTreeMap::new();
		let mut dark = None;
		let roots = sheet.rules.into_iter().filter(|r| {
			!r.starting
				&& r.conditions.is_empty()
				&& r.media.is_none()
				&& r.selectors.iter().all(is_root)
		});
		for declaration in roots.flat_map(|r| r.declarations) {
			match declaration.value {
				DeclValue::Custom { name, value } => {
					vars.insert(name.into_owned(), value.into_owned());
				},
				DeclValue::Value(Value::Keywords(list))
					if declaration.property == Property::ColorScheme =>
				{
					let (light, night) = (list.contains(&Keyword::Light), list.contains(&Keyword::Dark));
					dark = (light != night).then_some(night);
				},
				_ => {},
			}
		}
		Ok((Self { base, body, dark, vars }, errors))
	}

	/// This sheet on top of `base`, the CSS theme it builds on: `base`'s
	/// `:root` custom properties under its own, so its `var()` references
	/// reach them.
	pub fn over(&mut self, base: &Self) {
		for (name, value) in &base.vars {
			self
				.vars
				.entry(name.clone())
				.or_insert_with(|| value.clone());
		}
	}

	/// `variant` (its base's) with the colors this sheet's `:root` sets for
	/// what Tern draws or tells programs outside CSS, `light-dark()` picked
	/// for appearance `dark`: the terminal background, text and cursor, the
	/// ANSI colors, the accent of the picker's swatches and the running
	/// color, which the tokens mix from ([`Variant::tokens`]).
	pub fn apply(&self, mut variant: Variant, dark: bool) -> Variant {
		let tokens: BTreeMap<_, _> = variant
			.tokens()
			.map(|(name, color)| (name, color.rgb()))
			.chain(
				variant
					.omp_tokens()
					.filter_map(|(name, color)| Some((name, color?))),
			)
			.collect();
		let scheme = if dark { Scheme::Dark } else { Scheme::Light };
		let set = |slot: &mut Rgb8, name: &str| {
			if let Some(color) = self.color(name, &tokens, scheme) {
				*slot = color;
			}
		};
		set(&mut variant.background, "--tv-bg");
		set(&mut variant.foreground, "--tv-fg");
		set(&mut variant.cursor, "--tv-cur");
		set(&mut variant.cursor_text, "--tv-cur-ink");
		set(&mut variant.chrome.accent, "--accent");
		set(&mut variant.chrome.live, "--live");
		for (slot, name) in variant.ansi.iter_mut().zip(ANSI_TOKENS) {
			set(slot, name);
		}
		variant
	}

	/// This sheet's custom property `name` as a color, `light-dark()` picked
	/// for `scheme` and every `var()` in it replaced by this sheet's value,
	/// else the base's of `tokens`. `None` when the sheet doesn't set it or
	/// its value is no color.
	fn color(&self, name: &str, tokens: &BTreeMap<&str, Rgb8>, scheme: Scheme) -> Option<Rgb8> {
		// Picked before substituting: the branch left out may name a variable
		// only the stylesheets know.
		let raw = css::pick_light_dark(self.vars.get(name)?, scheme);
		let text = css::substitute_vars(&raw, &|var: &str| match self.vars.get(var) {
			Some(raw) => Some(css::pick_light_dark(raw, scheme)),
			None => tokens.get(var).map(|color| Cow::Owned(color.to_string())),
		})?;
		parse(text.trim())
	}
}

/// `text` as a color (`#hex`, `rgb()`, a named color, …).
fn parse(text: &str) -> Option<Rgb8> {
	match css::parse_value(Property::Color, text).ok()? {
		Value::Color(color) => Some(color.to_rgba8().rgb()),
		_ => None,
	}
}

/// Whether `selector` is a bare `:root`.
fn is_root(selector: &Selector) -> bool {
	let root = |c: &Compound| {
		c.pseudo.as_slice() == [PseudoClass::Root]
			&& c.tag.is_none()
			&& c.id.is_none()
			&& c.classes.is_empty()
			&& c.attrs.is_empty()
	};
	selector.pseudo_element.is_none() && matches!(selector.parts.as_slice(), [(_, c)] if root(c))
}

/// The theme a leading `@import "<name>";` (after blank space and comments)
/// names, and `text` with that statement blanked (its newlines kept); `None`
/// and `text` as it is without one.
fn base(text: &str) -> Result<(Option<String>, String), Error> {
	let mut at = 0;
	loop {
		let rest = &text[at..];
		at += rest.len() - rest.trim_start().len();
		let Some(end) = text[at..]
			.strip_prefix("/*")
			.and_then(|comment| comment.find("*/"))
		else {
			break;
		};
		at += end + 4;
	}
	let Some(after) = text[at..].strip_prefix("@import") else {
		return Ok((None, text.to_owned()));
	};
	let after = after.trim_start();
	let quote = after
		.chars()
		.next()
		.filter(|c| matches!(c, '"' | '\''))
		.ok_or(Error::Import)?;
	let quoted = &after[1..];
	let close = quoted.find(quote).ok_or(Error::Import)?;
	let name = quoted[..close].trim();
	let tail = quoted[close + 1..]
		.trim_start()
		.strip_prefix(';')
		.ok_or(Error::Import)?;
	if name.is_empty() {
		return Err(Error::Import);
	}
	let end = text.len() - tail.len();
	let blank: String = text[at..end]
		.chars()
		.map(|c| if c == '\n' { '\n' } else { ' ' })
		.collect();
	Ok((Some(name.to_owned()), format!("{}{blank}{}", &text[..at], &text[end..])))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_leading_import_names_the_base_and_keeps_the_lines() {
		let text = "/* campfire */\n@import 'dark-gruvbox' ;\n:root { --tv-bg: #1d2021 }\n";
		let (sheet, errors) = Sheet::parse(text, "campfire.css").expect("parses");
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(sheet.base.as_deref(), Some("dark-gruvbox"));
		assert_eq!(sheet.body.lines().count(), text.lines().count());
		assert!(!sheet.body.contains("@import"));
		// Only first: a later @import is the CSS's own (unsupported) one.
		let later = Sheet::parse(":root {}\n@import \"x\";", "t.css")
			.expect("parses")
			.0;
		assert_eq!(later.base, None);
		for bad in ["@import dark-nord;", "@import \"dark-nord\"", "@import \"\";"] {
			assert_eq!(Sheet::parse(bad, "t.css").err(), Some(Error::Import), "{bad}");
		}
	}

	#[test]
	fn root_colors_follow_var_and_light_dark() {
		let text = ":root {
			color-scheme: light;
			--paper: #fbf8f1;
			--tv-bg: var(--paper);
			--ansi1: light-dark(#aa0000, #ff5555);
			--tv-cur: var(--accent);
			--tv-fg: var(--nope, #222222);
			--live: light-dark(#ff9f43, #ffc38f);
		}
		.tn-tab { --tv-cur-ink: #ff0000; }
		:root:hover { --accent: #ff0000; }";
		let (sheet, errors) = Sheet::parse(text, "paper.css").expect("parses");
		assert!(errors.is_empty(), "{errors:?}");
		assert_eq!(sheet.dark, Some(false));
		let base = super::super::Themes::builtin();
		let titanium = base
			.get(base.find("titanium", true).expect("titanium"))
			.expect("theme");
		let v = sheet.apply(titanium.variant, false);
		assert_eq!(v.background, Rgb8::from_u32(0xfb_f8_f1));
		assert_eq!(v.ansi[1], Rgb8::from_u32(0xaa_00_00), "light-dark() for the light appearance");
		assert_eq!(v.cursor, titanium.variant.chrome.accent, "a base token through var()");
		assert_eq!(v.foreground, Rgb8::from_u32(0x22_22_22), "var()'s fallback");
		assert_eq!(v.chrome.live, Rgb8::from_u32(0xff_9f_43), "the running color");
		// Only bare :root rules count.
		assert_eq!(v.cursor_text, titanium.variant.cursor_text);
		assert_eq!(v.chrome.accent, titanium.variant.chrome.accent);
	}

	/// The glow is worked out from the ends the stylesheets show, however a
	/// theme writes them: a missed one would leave it to cross green.
	#[test]
	fn a_glow_follows_ends_set_through_omp_tokens_and_nested_vars() {
		let themes = super::super::Themes::builtin();
		let light = themes
			.get(themes.find("light", false).expect("light"))
			.expect("theme")
			.variant;
		let heading = light
			.omp_tokens()
			.find_map(|(name, color)| color.filter(|_| name == "--omp-mdHeading"))
			.expect("the heading's color");
		let applied = |root: &str| {
			let (sheet, errors) =
				Sheet::parse(&format!(":root {{ {root} }}"), "t.css").expect("parses");
			assert!(errors.is_empty(), "{errors:?}");
			sheet.apply(light, false)
		};
		let live = applied("--live: var(--omp-mdHeading);");
		assert_eq!(live.chrome.live, heading);
		let mixed = applied(
			"--warm: #b58900; --accent: color-mix(in srgb, var(--warm) 100%, var(--tv-fg) 0%);",
		);
		assert_eq!(mixed.chrome.accent, Rgb8::from_u32(0xb5_89_00));
		let from = applied("--warm: #b58900; --live: rgb(from var(--warm) r g b);");
		assert_eq!(from.chrome.live, Rgb8::from_u32(0xb5_89_00));
		for variant in [live, mixed, from] {
			let stops: Vec<_> = variant
				.tokens()
				.filter(|(name, _)| name.starts_with("--tn-glow-"))
				.map(|(_, color)| color.rgb())
				.collect();
			assert_eq!(stops, super::super::glow(variant.chrome.accent, variant.chrome.live));
		}
	}
}

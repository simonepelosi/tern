//! The colors a diagram is drawn in: a [`Theme`]'s inks ([`Inks`]), and the
//! colors a source writes itself, tamed to them ([`tame`]).
//!
//! Agents write colors for a light page (`classDef warn fill:#fffbe6`) or
//! loud ones (`fill:#ff00ff,color:#ffff00`); drawn as written, a pale box on a
//! dark theme loses its label and a neon one shouts over the rest. [`tame`]
//! rewrites the colors of `classDef`, `style` and `linkStyle` statements and
//! of a sequence's `rect` blocks by their role, each keeping its hue:
//!
//! - Fills become washes: lightness within [`WASH_SPREAD`] of the paper's,
//!   chroma at most [`WASH_CHROMA`].
//! - Strokes read at 3:1 on the paper, chroma at most [`LINE_CHROMA`].
//! - Text reads at 4.5:1 on its fill (its node's surface, or the paper under a
//!   link's label).
//!
//! Colors that fit already are kept. The prototype's accent (`#3b6cff`, its
//! `#eef3ff` wash and `#1c3a9e` ink) becomes the theme's accent, wash and ink.
//! Theme directives (`%%{init: {"themeVariables": …}}%%`) cannot recolor a
//! diagram at all: the site config locks them (`config`).

use std::{
	borrow::Cow,
	ops::{Range, RangeInclusive},
};

use stencil_color::{Oklch, Rgb8, Rgba8, css};

use crate::Theme;

/// How far in Oklch lightness a fill may sit from the paper.
const WASH_SPREAD: f64 = 0.12;

/// The most Oklch chroma a fill keeps.
const WASH_CHROMA: f64 = 0.06;

/// The most Oklch chroma a stroke keeps.
const LINE_CHROMA: f64 = 0.17;

/// The least contrast of a stroke with the paper (WCAG's for UI marks).
const LINE_CONTRAST: f64 = 3.0;

/// The least contrast of text with its fill (WCAG AA).
const TEXT_CONTRAST: f64 = 4.5;

/// The prototype's accent stroke, wash and ink, which agent-written sources
/// use for the step a diagram is about.
const ACCENT: [Rgba8; 3] = [
	Rgba8([0x3b, 0x6c, 0xff, 0xff]),
	Rgba8([0xee, 0xf3, 0xff, 0xff]),
	Rgba8([0x1c, 0x3a, 0x9e, 0xff]),
];

/// A theme's colors as mermaid draws them: each opaque, composited over the
/// paper, plus the ones derived from them.
#[derive(Clone, Copy)]
pub struct Inks {
	/// The ground.
	pub paper:   Rgb8,
	/// Text.
	pub fg:      Rgb8,
	/// Quiet text.
	pub muted:   Rgb8,
	/// Node fills.
	pub surface: Rgb8,
	/// Outlines.
	pub border:  Rgb8,
	/// Links and arrowheads: between the outlines and the quiet text.
	pub line:    Rgb8,
	/// The accent.
	pub accent:  Rgb8,
	/// Cluster and alternate-block fills: halfway from the paper to a node.
	pub well:    Rgb8,
	/// An accent wash on the paper: activations, the accent class's fill.
	pub wash:    Rgb8,
}

impl Inks {
	/// `theme`'s inks.
	pub fn of(theme: &Theme) -> Self {
		let paper = theme.paper;
		let on = |color: Rgba8| over(color, paper);
		let (border, muted, surface, accent) =
			(on(theme.border), on(theme.muted), on(theme.surface), on(theme.accent));
		Self {
			paper,
			fg: on(theme.fg),
			muted,
			surface,
			border,
			line: mix(border, muted, 0.45),
			accent,
			well: mix(paper, surface, 0.5),
			wash: mix(paper, accent, 0.14),
		}
	}
}

impl Theme {
	/// Composites a host's paper color over this theme's opaque paper.
	#[must_use]
	pub fn with_paper(self, paper: Rgba8) -> Self {
		Self { paper: over(paper, self.paper), ..self }
	}
}

/// `color` composited over opaque `ground`.
fn over(color: Rgba8, ground: Rgb8) -> Rgb8 {
	mix(ground, color.rgb(), f32::from(color.a()) / 255.0)
}

/// `from` moved `t` of the way to `to`, per sRGB channel.
fn mix(from: Rgb8, to: Rgb8, t: f32) -> Rgb8 {
	Rgb8(std::array::from_fn(|at| {
		let (a, b) = (f32::from(from.0[at]), f32::from(to.0[at]));
		(a + (b - a) * t).round() as u8
	}))
}

/// What a color paints, which decides how it is tamed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
	/// An area: a node's or a block's fill.
	Fill,
	/// A line: an outline or a link.
	Stroke,
	/// Text.
	Text,
}

impl Role {
	/// The role of style property `name`, `None` for one that paints no
	/// color.
	fn of(name: &str) -> Option<Self> {
		match name.trim().to_ascii_lowercase().as_str() {
			"fill" | "background" | "background-color" => Some(Self::Fill),
			"stroke" | "border-color" => Some(Self::Stroke),
			"color" => Some(Self::Text),
			_ => None,
		}
	}
}

/// `source` with the colors it writes tamed to `inks` (see the module docs);
/// borrowed when it writes none that need it.
pub fn tame<'a>(source: &'a str, inks: &Inks) -> Cow<'a, str> {
	let mut out: Option<String> = None;
	let mut at = 0;
	for line in source.split_inclusive('\n') {
		let start = at;
		at += line.len();
		match tame_line(line, inks) {
			Some(tamed) => {
				let out = out.get_or_insert_with(|| {
					let mut out = String::with_capacity(source.len() + 32);
					out.push_str(&source[..start]);
					out
				});
				out.push_str(&tamed);
			},
			None => {
				if let Some(out) = &mut out {
					out.push_str(line);
				}
			},
		}
	}
	out.map_or(Cow::Borrowed(source), Cow::Owned)
}

/// `line` with its colors tamed, `None` when it writes none that change.
fn tame_line(line: &str, inks: &Inks) -> Option<String> {
	let body = line.trim_start();
	let offset = line.len() - body.len();
	let keyword = body.split_ascii_whitespace().next()?;
	let rest = &body[keyword.len()..];
	match keyword {
		"classDef" | "style" | "linkStyle" => {
			// The statement's target (class names, a node id, link indices),
			// then its styles.
			let target = rest.trim_start();
			let styles = target
				.find(char::is_whitespace)
				.map(|end| target[end..].trim_start())?;
			let from = line.len() - styles.len();
			let ground = if keyword == "linkStyle" {
				inks.paper
			} else {
				inks.surface
			};
			let edits = tame_styles(styles.trim_end(), ground, inks);
			(!edits.is_empty()).then(|| apply(line, from, edits))
		},
		"rect" => {
			// A sequence's highlighted block: `rect rgb(…)`.
			let value = rest.trim();
			let color = parse(value)?;
			let tamed = Rgba8::from(tame_color(color, Role::Fill, inks.paper, inks));
			if tamed == color {
				return None;
			}
			let Rgba8([r, g, b, _]) = tamed;
			let from = offset + keyword.len() + (rest.len() - rest.trim_start().len());
			Some(apply(line, from, vec![(0..value.len(), format!("rgb({r}, {g}, {b})"))]))
		},
		_ => None,
	}
}

/// Edits (ranges in `styles`, replacement colors) taming the colors of a
/// style list such as `fill:#f9f,stroke:#333,color:#fff !important`: text
/// against the list's tamed fill, else `ground`.
fn tame_styles(styles: &str, ground: Rgb8, inks: &Inks) -> Vec<(Range<usize>, String)> {
	let colors: Vec<(Range<usize>, Role, Rgba8)> = declarations(styles)
		.filter_map(|decl| {
			let colon = styles[decl.clone()].find(':')?;
			let role = Role::of(&styles[decl.start..decl.start + colon])?;
			let value = trimmed(styles, decl.start + colon + 1..decl.end);
			let value = match styles[value.clone()].find('!') {
				Some(bang) => trimmed(styles, value.start..value.start + bang),
				None => value,
			};
			Some((value.clone(), role, parse(&styles[value])?))
		})
		.collect();
	let fill = colors
		.iter()
		.find(|(_, role, _)| *role == Role::Fill)
		.map_or(ground, |&(_, _, color)| tame_color(color, Role::Fill, ground, inks));
	colors
		.into_iter()
		.filter_map(|(at, role, color)| {
			let tamed = tame_color(color, role, fill, inks);
			(Rgba8::from(tamed) != color).then(|| (at, tamed.to_string()))
		})
		.collect()
}

/// The ranges of the declarations of style list `styles`, split at the
/// commas and semicolons outside parentheses.
fn declarations(styles: &str) -> impl Iterator<Item = Range<usize>> + '_ {
	let mut depth = 0_u32;
	let mut start = 0;
	let mut ends = styles
		.char_indices()
		.filter_map(move |(at, ch)| {
			match ch {
				'(' => depth += 1,
				')' => depth = depth.saturating_sub(1),
				',' | ';' if depth == 0 => return Some(at),
				_ => {},
			}
			None
		})
		.chain(std::iter::once(styles.len()));
	std::iter::from_fn(move || {
		let end = ends.next()?;
		let decl = start..end;
		start = end + 1;
		Some(decl)
	})
}

/// `range` of `text` without its surrounding whitespace.
fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
	let part = &text[range.clone()];
	let start = range.start + (part.len() - part.trim_start().len());
	start..start + part.trim().len()
}

/// A color as a style writes it: hex, `rgb()`/`rgba()` or a CSS name.
fn parse(value: &str) -> Option<Rgba8> {
	if value.starts_with('#') {
		Rgba8::parse_hex(value)
	} else if value.contains('(') {
		css::parse_rgb(value).map(|color| color.to_rgba8())
	} else {
		css::named(value).map(Rgba8::from)
	}
}

/// `color`, painting as `role` over `under` (the fill under text, else the
/// paper), tamed to `inks`.
fn tame_color(color: Rgba8, role: Role, under: Rgb8, inks: &Inks) -> Rgb8 {
	match ACCENT.iter().position(|&accent| accent == color) {
		Some(0) => return inks.accent,
		Some(1) => return inks.wash,
		Some(2) => return inks.fg,
		_ => {},
	}
	match role {
		Role::Fill => {
			let Oklch([paper, ..]) = inks.paper.to_oklch();
			bound(over(color, inks.paper), paper - WASH_SPREAD..=paper + WASH_SPREAD, WASH_CHROMA)
		},
		Role::Stroke => bound(over(color, inks.paper), 0.0..=1.0, LINE_CHROMA)
			.with_contrast(inks.paper, LINE_CONTRAST),
		Role::Text => over(color, under).with_contrast(under, TEXT_CONTRAST),
	}
}

/// `color` with its Oklch lightness clamped to `lightness` and its chroma to
/// at most `chroma`; itself when both hold.
fn bound(color: Rgb8, lightness: RangeInclusive<f64>, chroma: f64) -> Rgb8 {
	let Oklch([l, c, h]) = color.to_oklch();
	if lightness.contains(&l) && c <= chroma {
		return color;
	}
	let l = l.clamp(*lightness.start(), *lightness.end());
	Rgb8::from_oklch(Oklch([l, c.min(chroma), h]))
}

/// `line` with `edits` (ranges from byte `from` on) applied.
fn apply(line: &str, from: usize, mut edits: Vec<(Range<usize>, String)>) -> String {
	let mut out = line.to_owned();
	edits.sort_by_key(|(at, _)| std::cmp::Reverse(at.start));
	for (at, text) in edits {
		out.replace_range(from + at.start..from + at.end, &text);
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The colors `line`'s style list holds after taming, by property.
	fn tamed(line: &str, theme: &Theme) -> Vec<(String, Rgb8)> {
		let inks = Inks::of(theme);
		let out = tame(line, &inks).into_owned();
		let styles = out.split_ascii_whitespace().nth(2).expect("a style list");
		styles
			.split(',')
			.filter_map(|decl| {
				let (name, value) = decl.split_once(':')?;
				Some((name.to_owned(), parse(value)?.rgb()))
			})
			.collect()
	}

	fn get(colors: &[(String, Rgb8)], name: &str) -> Rgb8 {
		colors.iter().find(|(n, _)| n == name).expect(name).1
	}

	/// A pale fill written for a light page stays a quiet wash on a dark
	/// one, its label and outline readable there.
	#[test]
	fn light_page_colors_turn_for_a_dark_theme() {
		let theme = Theme::DARK;
		let colors = tamed("classDef warn fill:#fffbe6,stroke:#ffe58f,color:#fff", &theme);
		let (fill, stroke, text) =
			(get(&colors, "fill"), get(&colors, "stroke"), get(&colors, "color"));
		let paper = theme.paper.to_oklch().0[0];
		assert!((fill.to_oklch().0[0] - paper).abs() <= WASH_SPREAD + 0.01, "fill {fill}");
		assert!(stroke.contrast(theme.paper) >= LINE_CONTRAST, "stroke {stroke}");
		assert!(text.contrast(fill) >= TEXT_CONTRAST, "text {text} on {fill}");
	}

	/// Loud colors lose their shout but keep their hue, and text written for
	/// a dark fill reads on the pale wash it becomes on a light page.
	#[test]
	fn neon_colors_are_quieted_in_their_hue() {
		let theme = Theme::LIGHT;
		let colors = tamed("classDef neon fill:#ff00ff,stroke:#00ff00,color:#ffff00", &theme);
		let Oklch([_, chroma, hue]) = get(&colors, "fill").to_oklch();
		let magenta = Rgb8::from_u32(0xff00ff).to_oklch().0[2];
		assert!(chroma <= WASH_CHROMA + 0.005, "fill chroma {chroma}");
		assert!((hue - magenta).abs() < 10.0, "fill hue {hue} vs {magenta}");
		assert!(get(&colors, "stroke").to_oklch().0[1] <= LINE_CHROMA + 0.005);
		assert!(get(&colors, "color").contrast(get(&colors, "fill")) >= TEXT_CONTRAST);
	}

	/// Colors that already sit in the theme are written as they were.
	#[test]
	fn fitting_colors_are_kept() {
		let source = "flowchart LR\n  classDef calm fill:#f4f6fb,stroke:#555,color:#1b1c20\n  style \
		              A fill:#fafafa !important\n  linkStyle 0 stroke:#666,stroke-width:2px\n";
		assert!(matches!(tame(source, &Inks::of(&Theme::LIGHT)), Cow::Borrowed(_)));
	}

	/// The prototype's accent class and links take the theme's accent; a
	/// sequence's highlighted block becomes a wash.
	#[test]
	fn the_accent_and_blocks_take_the_theme() {
		let theme = Theme { accent: Rgba8([0xff, 0x00, 0x88, 0xff]), ..Theme::DARK };
		let inks = Inks::of(&theme);
		let accent = tame("  linkStyle 1,2 stroke:#3b6cff,stroke-width:1.5px\n", &inks);
		assert_eq!(accent, "  linkStyle 1,2 stroke:#ff0088,stroke-width:1.5px\n");
		let block = tame("  rect rgb(191, 223, 255)\n", &inks);
		let rgb = block
			.trim()
			.strip_prefix("rect ")
			.and_then(css::parse_rgb)
			.expect("rgb()");
		let paper = theme.paper.to_oklch().0[0];
		assert!((rgb.to_rgba8().rgb().to_oklch().0[0] - paper).abs() <= WASH_SPREAD + 0.01);
	}
}

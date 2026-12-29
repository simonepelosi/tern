//! SVG presentation attributes shared by live and static cascades.

use stencil_color::{Rgba, Rgba8, css as color};
use stencil_path::{PathData, Scanner};

use crate::{
	CssBox, CssList, CssWide, Image, Keyword as K, Length, PaintFallback, Position, Property,
	Property as P, Value,
	diagnostic::{ResultAt, unexpected},
	parser::{Parser, Token},
	properties::{POINTER_EVENTS, clip_path_with_dpi, dasharray_with_dpi, longhand_value},
	values::{
		angle_unit_degrees, filters_with_units, length_from_unit, length_with_dpi, matching_keyword,
		position_with_units,
	},
};

/// Converts an SVG angle to degrees. Without a unit, the value is already in
/// degrees.
pub fn angle_degrees(value: f32, unit: &str) -> Option<f32> {
	let degrees = if unit.is_empty() {
		value
	} else {
		value * angle_unit_degrees(unit)?
	};
	degrees.is_finite().then_some(degrees)
}

/// Maps an SVG presentation attribute to its CSS longhand; shorthands need
/// separate expansion.
pub fn presentation_property(name: &str) -> Option<Property> {
	Some(match name.len() {
		1 => match name {
			"d" => P::D,
			"r" => P::R,
			"x" => P::X,
			"y" => P::Y,
			_ => return None,
		},
		2 => match name {
			"cx" => P::Cx,
			"cy" => P::Cy,
			"rx" => P::Rx,
			"ry" => P::Ry,
			_ => return None,
		},
		4 => match name {
			"fill" => P::Fill,
			"mask" => P::MaskImage,
			_ => return None,
		},
		5 => match name {
			"color" => P::Color,
			"width" => P::Width,
			_ => return None,
		},
		6 => match name {
			"cursor" => P::Cursor,
			"filter" => P::Filter,
			"height" => P::Height,
			"stroke" => P::Stroke,
			_ => return None,
		},
		7 => match name {
			"display" => P::Display,
			"opacity" => P::Opacity,
			_ => return None,
		},
		9 => match name {
			"clip-path" => P::ClipPath,
			"clip-rule" => P::ClipRule,
			"direction" => P::Direction,
			"fill-rule" => P::FillRule,
			"font-size" => P::FontSize,
			"mask-type" => P::MaskType,
			"transform" => P::Transform,
			_ => return None,
		},
		10 => match name {
			"font-style" => P::FontStyle,
			"marker-end" => P::MarkerEnd,
			"marker-mid" => P::MarkerMid,
			"mask-image" => P::MaskImage,
			"overflow-x" => P::OverflowX,
			"overflow-y" => P::OverflowY,
			"stop-color" => P::StopColor,
			"visibility" => P::Visibility,
			_ => return None,
		},
		11 => match name {
			"flood-color" => P::FloodColor,
			"font-family" => P::FontFamily,
			"font-weight" => P::FontWeight,
			"line-height" => P::LineHeight,
			"paint-order" => P::PaintOrder,
			"text-anchor" => P::TextAnchor,
			"white-space" => P::WhiteSpace,
			_ => return None,
		},
		12 => match name {
			"fill-opacity" => P::FillOpacity,
			"font-stretch" => P::FontStretch,
			"font-variant" => P::FontVariantCaps,
			"marker-start" => P::MarkerStart,
			"stop-opacity" => P::StopOpacity,
			"stroke-width" => P::StrokeWidth,
			"unicode-bidi" => P::UnicodeBidi,
			"word-spacing" => P::WordSpacing,
			"writing-mode" => P::WritingMode,
			_ => return None,
		},
		13 => match name {
			"transform-box" => P::TransformBox,
			"flood-opacity" => P::FloodOpacity,
			"vector-effect" => P::VectorEffect,
			_ => return None,
		},
		14 => match name {
			"baseline-shift" => P::BaselineShift,
			"letter-spacing" => P::LetterSpacing,
			"lighting-color" => P::LightingColor,
			"pointer-events" => P::PointerEvents,
			"stroke-linecap" => P::StrokeLinecap,
			"stroke-opacity" => P::StrokeOpacity,
			"text-rendering" => P::TextRendering,
			_ => return None,
		},
		15 => match name {
			"image-rendering" => P::ImageRendering,
			"shape-rendering" => P::ShapeRendering,
			"stroke-linejoin" => P::StrokeLinejoin,
			"text-decoration" => P::TextDecorationLine,
			_ => return None,
		},
		16 => match name {
			"stroke-dasharray" => P::StrokeDasharray,
			"transform-origin" => P::TransformOrigin,
			_ => return None,
		},
		17 => match name {
			"dominant-baseline" => P::DominantBaseline,
			"font-variant-caps" => P::FontVariantCaps,
			"stroke-dashoffset" => P::StrokeDashoffset,
			"stroke-miterlimit" => P::StrokeMiterlimit,
			_ => return None,
		},
		18 => match name {
			"alignment-baseline" => P::AlignmentBaseline,
			"font-variant-emoji" => P::FontVariantEmoji,
			_ => return None,
		},
		19 => match name {
			"color-interpolation" => P::ColorInterpolation,
			"font-optical-sizing" => P::FontOpticalSizing,
			_ => return None,
		},
		20 => match name {
			"font-variant-numeric" => P::FontVariantNumeric,
			"text-decoration-line" => P::TextDecorationLine,
			_ => return None,
		},
		21 => match name {
			"text-decoration-color" => P::TextDecorationColor,
			"text-decoration-style" => P::TextDecorationStyle,
			_ => return None,
		},
		22 if name == "font-variant-ligatures" => P::FontVariantLigatures,
		23 if name == "font-variation-settings" => P::FontVariationSettings,
		27 if name == "color-interpolation-filters" => P::ColorInterpolationFilters,
		_ => return None,
	})
}

pub(crate) fn path_value<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Value> {
	if input.try_parse(|i| i.expect_ident_matching("none")).is_ok() {
		return Ok(Value::Keyword(K::None));
	}
	input.expect_function_matching("path")?;
	input.parse_nested_block(|i| {
		let data = i.expect_string_cloned()?;
		match PathData::parse(&data) {
			Some(path) => Ok(Value::SvgPath(path)),
			None => unexpected(Token::QuotedString(data)),
		}
	})
}

/// Some names also identify non-presentation attributes on other elements
/// (for example text's `x` and `y` lists and a radial gradient's `r`).
pub fn geometry_presentation_applies(property: P, element: &str) -> bool {
	match property {
		P::D => element == "path",
		P::Cx | P::Cy => matches!(element, "circle" | "ellipse"),
		P::R => element == "circle",
		P::Rx | P::Ry => matches!(element, "rect" | "ellipse"),
		P::X | P::Y => matches!(element, "svg" | "rect" | "image" | "foreignObject" | "use"),
		_ => true,
	}
}

/// Parses a presentation value as CSS, accepting bare numbers as pixels for
/// lengths.
pub fn parse_presentation(property: Property, text: &str) -> Option<Value> {
	parse_presentation_with_dpi(property, text, 96.0)
}

/// Parses an SVG presentation value with a configurable number of user units
/// in an inch. CSS declarations still use the fixed CSS pixel conversion.
pub fn parse_presentation_with_dpi(property: Property, text: &str, dpi: f32) -> Option<Value> {
	if property.is_shorthand() || property == Property::Custom {
		return None;
	}
	let text = text.trim();
	if property == P::D && matches!(text.as_bytes().first(), Some(b'M' | b'm')) {
		return PathData::parse_prefix(text).map(Value::SvgPath);
	}
	let value = match text.as_bytes().first() {
		Some(b'+' | b'-' | b'.' | b'0'..=b'9') => presentation_number(property, text, dpi),
		Some(b'u' | b'U') => {
			presentation_reference(property, text).or_else(|| presentation_keyword(property, text))
		},
		_ => presentation_keyword(property, text),
	};
	if value.is_some() {
		return value;
	}
	let mut input = Parser::new(text);
	if bare_svg_length(property)
		&& let Ok(number) = input.try_parse(|i| {
			let number = i.expect_number()?;
			i.expect_exhausted().map(|()| number)
		}) {
		// Comments are CSS whitespace, but cannot occur in a bare SVG number.
		return if number.is_finite()
			&& text
				.bytes()
				.all(|b| matches!(b, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'))
		{
			presentation_length(property, Length::Px(number))
		} else {
			None
		};
	}
	let parsed = input.try_parse(|i| {
		i.parse_entirely(|i| match property {
			P::Filter => filters_with_units(i, true, dpi).map(Value::from),
			P::ClipPath => clip_path_with_dpi(i, dpi),
			P::StrokeDasharray => dasharray_with_dpi(i, dpi),
			P::TransformOrigin => position_with_units(i, true, dpi).map(Value::Position),
			P::LineHeight => i
				.try_parse(|i| i.expect_number())
				.map(Value::Number)
				.or_else(|_| length_with_dpi(i, false, dpi).map(Value::Length)),
			P::StrokeWidth | P::StrokeDashoffset | P::BaselineShift => {
				length_with_dpi(i, true, dpi).map(Value::Length)
			},
			_ if bare_svg_length(property) => length_with_dpi(i, true, dpi).map(Value::Length),
			_ => longhand_value(property, i),
		})
	});
	match parsed {
		Ok(Value::Length(l)) if matches!(property, P::R | P::Rx | P::Ry) => {
			presentation_length(property, l)
		},
		Ok(value) => Some(value),
		Err(_) if matches!(property, P::Filter | P::ClipPath) => None,
		Err(_) if property == P::StrokeDasharray => {
			let mut lengths = Vec::new();
			scan_list(
				text,
				|s| length_token(s, dpi),
				|length| {
					lengths.push(length);
					Some(())
				},
			)?;
			(!lengths.is_empty()).then_some(Value::Dashes(lengths.into()))
		},
		Err(_) => longhand_value(property, &mut input)
			.ok()
			.or_else(|| svg_numeric_presentation(property, text, dpi)),
	}
}

/// Parses an SVG numeric token (a bare number when `unit` is empty).
/// The caller controls the number and list grammar.
pub fn length_dimension(value: f32, unit: &str, dpi: f32) -> Option<Length> {
	match unit {
		"" => Some(Length::Px(value)),
		"%" => Some(Length::Percent(value)),
		_ => length_from_unit(value, unit, dpi),
	}
}

fn length_math(text: &str, dpi: f32) -> Option<(Length, usize)> {
	let mut input = Parser::new(text);
	let start = input.state();
	input.expect_function().ok()?;
	input.reset(&start);
	let length = length_with_dpi(&mut input, true, dpi).ok()?;
	Some((length, input.position().byte_index()))
}

/// Parses the leading SVG number, excluding any following separators.
pub fn number_token(s: &str) -> Option<(f32, usize)> {
	if !matches!(s.as_bytes().first(), Some(b'+' | b'-' | b'.' | b'0'..=b'9')) {
		return None;
	}
	let mut scanner = Scanner { b: s.as_bytes(), i: 0 };
	let value = scanner.number()?;
	// The path scanner also consumes separators. Keep those in the suffix so
	// callers can check units and separators under their own grammar.
	let consumed = s[..scanner.i].trim_ascii_end();
	let token = consumed
		.strip_suffix(',')
		.map_or(consumed, str::trim_ascii_end);
	Some((value, token.len()))
}

/// Parses the leading SVG length, allowing SVG numbers or CSS math functions.
pub fn length_token(s: &str, dpi: f32) -> Option<(Length, usize)> {
	let Some((n, end)) = number_token(s) else {
		return length_math(s, dpi);
	};
	let rest = &s[end..];
	let unit_end = if rest.starts_with('%') {
		1
	} else {
		rest.bytes().take_while(u8::is_ascii_alphabetic).count()
	};
	Some((length_dimension(n, &rest[..unit_end], dpi)?, end + unit_end))
}

/// Visits an SVG comma- or whitespace-separated list, stopping at an invalid
/// token or when `accept` returns `None`.
pub fn scan_list<T>(
	mut s: &str,
	mut token: impl FnMut(&str) -> Option<(T, usize)>,
	mut accept: impl FnMut(T) -> Option<()>,
) -> Option<()> {
	s = s.trim_start_matches(svg_space);
	while !s.is_empty() {
		let (value, end) = token(s)?;
		s = &s[end..];
		let trimmed = s.trim_start_matches(svg_space);
		if trimmed.len() == s.len()
			&& !matches!(s.as_bytes().first(), None | Some(b',' | b'+' | b'-' | b'.'))
		{
			return None;
		}
		accept(value)?;
		s = trimmed;
		if let Some(rest) = s.strip_prefix(',') {
			s = rest.trim_start_matches(svg_space);
			if s.is_empty() {
				return None;
			}
		}
	}
	Some(())
}

/// SVG list whitespace, which does not include form feed.
pub const fn svg_space(c: char) -> bool {
	matches!(c, ' ' | '\t' | '\r' | '\n')
}

// Preserve number syntax that is valid in SVG but not CSS (e.g. `1.px`).
fn svg_numeric_presentation(property: P, text: &str, dpi: f32) -> Option<Value> {
	if property == P::TransformOrigin {
		let mut parts = text.split_ascii_whitespace();
		let parse = |s: &str| {
			let (length, end) = length_token(s, dpi)?;
			(end == s.len()).then_some(length)
		};
		let x = parse(parts.next()?)?;
		let y = match parts.next() {
			Some(y) => parse(y)?,
			None if number_token(text).is_some_and(|(_, end)| end == text.len()) => return None,
			None => Length::Percent(50.0),
		};
		return parts
			.next()
			.is_none()
			.then_some(Value::Position(Position { x, y }));
	}
	let (number, end) = number_token(text)?;
	let unit = &text[end..];
	if unit.is_empty()
		&& bare_svg_length(property)
		&& !matches!(property, P::Cx | P::Cy | P::R | P::X | P::Y)
	{
		// This branch extends dimension syntax, not the grammar of bare
		// presentation numbers. The SVG geometry attributes use SVG numbers.
		return None;
	}
	if matches!(
		property,
		P::Opacity | P::FillOpacity | P::StrokeOpacity | P::StopOpacity | P::FloodOpacity
	) {
		let n = match unit {
			"" => number,
			"%" => number / 100.0,
			_ => return None,
		};
		return Some(Value::Number(n.clamp(0.0, 1.0)));
	}
	if bare_svg_length(property)
		|| matches!(property, P::StrokeWidth | P::StrokeDashoffset | P::BaselineShift)
	{
		let length = length_dimension(number, unit, dpi)?;
		if matches!(property, P::R | P::Rx | P::Ry) && number < 0.0 {
			return None;
		}
		return Some(Value::Length(length));
	}
	None
}

fn presentation_keyword(property: P, text: &str) -> Option<Value> {
	let first = *text.as_bytes().first()?;
	if !first.is_ascii_alphabetic() && first != b'#' {
		return None;
	}
	if let Some(keyword) = ["inherit", "initial", "unset"]
		.iter()
		.position(|name| text.eq_ignore_ascii_case(name))
	{
		return Some(Value::Wide([CssWide::Inherit, CssWide::Initial, CssWide::Unset][keyword]));
	}
	let allowed: &[K] = match property {
		P::Fill
		| P::Stroke
		| P::Color
		| P::StopColor
		| P::FloodColor
		| P::LightingColor
		| P::TextDecorationColor => {
			if matches!(property, P::Fill | P::Stroke)
				&& let Some(keyword) =
					matching_keyword(text, &[K::None, K::ContextFill, K::ContextStroke])
			{
				return Some(Value::Keyword(keyword));
			}
			return presentation_color(text);
		},
		P::Filter if text.eq_ignore_ascii_case("none") => {
			return Some(Value::Filters(CssList::new()));
		},
		P::Transform if text.eq_ignore_ascii_case("none") => {
			return Some(Value::Transforms(crate::Transform::default()));
		},
		P::Display => &[K::None, K::Block, K::Inline],
		P::Visibility => &[K::Visible, K::Hidden, K::Collapse],
		P::OverflowX | P::OverflowY => &[K::Visible, K::Hidden, K::Clip, K::Scroll, K::Auto],
		P::Width | P::Height => &[K::Auto, K::MinContent, K::MaxContent, K::Content],
		P::Rx | P::Ry => &[K::Auto],
		P::D => &[K::None],
		P::StrokeDasharray | P::ClipPath | P::MarkerStart | P::MarkerMid | P::MarkerEnd => &[K::None],
		P::FillRule | P::ClipRule => &[K::Nonzero, K::Evenodd],
		P::StrokeLinecap => &[K::Butt, K::Round, K::Square],
		P::StrokeLinejoin => &[K::Miter, K::MiterClip, K::Round, K::Bevel],
		P::VectorEffect => &[K::None, K::NonScalingStroke],
		P::MaskType => &[K::Luminance, K::Alpha],
		P::TextAnchor => &[K::Start, K::Middle, K::End],
		P::FontSize => &[
			K::XxSmall,
			K::XSmall,
			K::Small,
			K::Medium,
			K::Large,
			K::XLarge,
			K::XxLarge,
			K::XxxLarge,
			K::Smaller,
			K::Larger,
		],
		P::FontWeight if text.eq_ignore_ascii_case("normal") => return Some(Value::Number(400.0)),
		P::FontWeight if text.eq_ignore_ascii_case("bold") => return Some(Value::Number(700.0)),
		P::FontWeight => &[K::Bolder, K::Lighter],
		P::FontStyle => &[K::Normal, K::Italic, K::Oblique],
		P::BaselineShift => &[K::Baseline, K::Sub, K::Super],
		P::LetterSpacing | P::WordSpacing | P::LineHeight | P::PaintOrder => &[K::Normal],
		P::ColorInterpolation | P::ColorInterpolationFilters => &[K::Auto, K::Srgb, K::LinearRgb],
		P::ShapeRendering | P::ImageRendering if text.eq_ignore_ascii_case("crispEdges") => {
			return Some(Value::Keyword(K::CrispEdges));
		},
		P::ImageRendering if text.eq_ignore_ascii_case("optimizeSpeed") => {
			return Some(Value::Keyword(K::OptimizeSpeed));
		},
		P::ImageRendering if text.eq_ignore_ascii_case("optimizeQuality") => {
			return Some(Value::Ident("optimizequality"));
		},
		P::WhiteSpace => &[K::Normal, K::Nowrap, K::Pre, K::PreWrap, K::PreLine, K::BreakSpaces],
		P::PointerEvents => POINTER_EVENTS,
		_ => return None,
	};
	matching_keyword(text, allowed).map(Value::Keyword)
}

fn presentation_color(text: &str) -> Option<Value> {
	let color = if text.starts_with('#') {
		Rgba8::parse_hex(text)?.into()
	} else if text.eq_ignore_ascii_case("currentcolor") {
		return Some(Value::Keyword(K::CurrentColor));
	} else if text.eq_ignore_ascii_case("transparent") {
		Rgba::TRANSPARENT
	} else {
		color::named(text)?.into()
	};
	Some(Value::Color(color))
}

// Only unescaped fragment URLs and single-token paint fallbacks are handled
// here. CSS still parses quoted, escaped, split and non-fragment URLs.
fn presentation_reference(property: P, text: &str) -> Option<Value> {
	const REFERENCES: &[P] =
		&[P::Fill, P::Stroke, P::ClipPath, P::MaskImage, P::MarkerStart, P::MarkerMid, P::MarkerEnd];
	if !REFERENCES.contains(&property) || !text.get(..4)?.eq_ignore_ascii_case("url(") {
		return None;
	}
	let (url, rest) = text[4..].split_once(')')?;
	let id = url.strip_prefix('#')?;
	if id.is_empty()
		|| !id
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
	{
		return None;
	}
	if rest.is_empty() {
		return Some(if property == P::MaskImage {
			Value::Images([Image::Url(url.into())].into())
		} else {
			Value::Url(url.into())
		});
	}
	if !matches!(property, P::Fill | P::Stroke) {
		return None;
	}
	let text = rest.trim_start_matches(|c| svg_space(c) || c == '\x0c');
	let fallback = if text.eq_ignore_ascii_case("none") {
		PaintFallback::None
	} else {
		match presentation_color(text)? {
			Value::Color(color) => PaintFallback::Color(color),
			Value::Keyword(K::CurrentColor) => PaintFallback::CurrentColor,
			_ => unreachable!("a simple paint fallback is a color"),
		}
	};
	Some(Value::PaintUrl(CssBox::new((url.into(), fallback))))
}

const fn bare_svg_length(property: P) -> bool {
	matches!(
		property,
		P::Width
			| P::Height
			| P::Cx
			| P::Cy
			| P::R
			| P::X
			| P::Y
			| P::Rx
			| P::Ry
			| P::FontSize
			| P::LetterSpacing
			| P::WordSpacing
			| P::TransformOrigin
	)
}

// A short decimal has too few significant digits to land on an f32 rounding
// boundary. Leave exponents and long decimals to the CSS number tokenizer.
fn presentation_number(property: P, text: &str, dpi: f32) -> Option<Value> {
	let bytes = text.as_bytes();
	let start = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
	let digits = &bytes[start..];
	let len = digits
		.iter()
		.take(8)
		.take_while(|&&b| b.is_ascii_digit() || b == b'.')
		.count();
	if !(1..=7).contains(&len) || !digits[len - 1].is_ascii_digit() {
		return None;
	}
	let (number, unit) = text.split_at(start + len);
	let n: f64 = number.parse().ok()?;
	if matches!(
		property,
		P::Opacity | P::FillOpacity | P::StrokeOpacity | P::StopOpacity | P::FloodOpacity
	) {
		let fraction = match unit {
			"" => n,
			"%" => n / 100.0,
			_ => return None,
		};
		return Some(Value::Number((fraction as f32).clamp(0.0, 1.0)));
	}
	let value = n as f32;
	if unit.is_empty() {
		match property {
			P::FontWeight if (1.0..=1000.0).contains(&value) => return Some(Value::Number(value)),
			P::StrokeMiterlimit if value >= 0.0 => return Some(Value::Number(value)),
			P::LineHeight => return Some(Value::Number(value)),
			_ => {},
		}
	}
	if !bare_svg_length(property)
		&& !matches!(
			property,
			P::StrokeWidth | P::StrokeDashoffset | P::BaselineShift | P::LineHeight
		) {
		return None;
	}
	let length = if unit == "%" {
		// CSS tokenizes percentages as a fraction before converting to Length.
		Length::Percent(((n / 100.0) as f32) * 100.0)
	} else {
		length_dimension(value, unit, dpi)?
	};
	presentation_length(property, length)
}

fn presentation_length(property: P, length: Length) -> Option<Value> {
	if matches!(property, P::R | P::Rx | P::Ry)
		&& !length.split().is_none_or(|(_, magnitude)| magnitude >= 0.0)
	{
		return None;
	}
	Some(if property == P::TransformOrigin {
		Value::Position(Position { x: length, y: Length::Percent(50.0) })
	} else {
		Value::Length(length)
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{FilterFn, Keyword, parse_value};

	#[test]
	fn filter_presentation_lengths_can_be_unitless_but_not_percentages() {
		let source = "blur(4) drop-shadow(red -2 5 6)";
		let Some(Value::Filters(filters)) = parse_presentation(Property::Filter, source) else {
			panic!("expected SVG filter functions");
		};
		let [FilterFn::Blur(Length::Px(sigma)), FilterFn::DropShadow(shadow)] = filters.as_slice()
		else {
			panic!("expected a blur followed by a shadow");
		};
		assert_eq!(*sigma, 4.0);
		assert_eq!([&shadow.x, &shadow.y, &shadow.blur], [
			&Length::Px(-2.0),
			&Length::Px(5.0),
			&Length::Px(6.0)
		]);
		assert!(parse_value(Property::Filter, source).is_err());
		for invalid in ["opacity(.5) blur(4%)", "drop-shadow(red -2 5%)"] {
			assert!(parse_presentation(Property::Filter, invalid).is_none());
		}
	}

	#[test]
	fn svg_presentation_attributes() {
		assert_eq!(presentation_property("fill-rule"), Some(Property::FillRule));
		assert_eq!(presentation_property("fill-rulE"), None);
		assert_eq!(presentation_property("fill-rulx"), None);
		assert_eq!(presentation_property("viewBox"), None);
		assert_eq!(presentation_property("isolation"), None);
		assert_eq!(presentation_property("mix-blend-mode"), None);
		assert_eq!(
			parse_presentation(Property::FontSize, "21"),
			Some(Value::Length(Length::Px(21.0)))
		);
		assert_eq!(
			parse_presentation(Property::FillRule, "evenodd"),
			Some(Value::Keyword(Keyword::Evenodd))
		);
	}

	#[test]
	fn font_variant_longhands_parse_in_css_and_svg_attributes() {
		for (name, property, text, expected) in [
			("font-variant-caps", P::FontVariantCaps, "Small-Caps", Value::Keyword(K::SmallCaps)),
			("font-variant-emoji", P::FontVariantEmoji, "Emoji", Value::Keyword(K::Emoji)),
			("font-variant-ligatures", P::FontVariantLigatures, "None", Value::Keyword(K::None)),
			(
				"font-variant-numeric",
				P::FontVariantNumeric,
				"tabular-nums slashed-zero",
				Value::Keywords([K::TabularNums, K::SlashedZero].into()),
			),
		] {
			let css = Property::from_name(name).unwrap();
			let svg = presentation_property(name).unwrap();
			assert_eq!((css, svg), (property, property));
			assert_eq!(parse_value(css, text).unwrap(), expected);
			assert_eq!(parse_presentation(svg, text), Some(expected));
		}

		let property = P::FontVariantLigatures;
		let value = parse_presentation(property, "Contextual no-common-ligatures").unwrap();
		assert!(
			value
				.ligatures()
				.features()
				.eq([(*b"liga", 0), (*b"clig", 0), (*b"calt", 1)])
		);
		assert!(parse_presentation(property, "contextual no-contextual").is_none());
	}

	#[test]
	fn pointer_events_accept_the_same_keywords_in_css_and_svg_attributes() {
		for (text, keyword) in [
			("AUTO", K::Auto),
			("NoNe", K::None),
			("visiblePainted", K::VisiblePainted),
			("VISIBLEFILL", K::VisibleFill),
			("visibleStroke", K::VisibleStroke),
			("Visible", K::Visible),
			("PAINTED", K::Painted),
			("Fill", K::Fill),
			("STROKE", K::Stroke),
			("ALL", K::All),
			("Bounding-Box", K::BoundingBox),
			("-STENCIL-WHEEL", K::StencilWheel),
			(r"V\69 sibleFill /**/", K::VisibleFill),
		] {
			let expected = Value::Keyword(keyword);
			assert_eq!(parse_value(P::PointerEvents, text).ok().as_ref(), Some(&expected), "{text}");
			assert_eq!(parse_presentation(P::PointerEvents, text), Some(expected), "{text}");
		}
		for text in ["stroke visible", "visible-painted", "boundingbox"] {
			assert!(parse_value(P::PointerEvents, text).is_err(), "{text}");
			assert_eq!(parse_presentation(P::PointerEvents, text), None, "{text}");
		}
	}

	#[test]
	fn svg_path_css_interpolates_commands_before_lowering_curves() {
		let from = parse_presentation(P::D, "M0 0 a10 15 0 0 1 20 0").unwrap();
		let to = parse_value(P::D, r#"path("M10 10 A30 25 40 1 1 50 10")"#).unwrap();
		let blended = crate::interpolate_property(P::D, &from, &to, 0.25).unwrap();
		let expected = parse_presentation(P::D, "M2.5 2.5 A15 17.5 10 1 1 27.5 2.5").unwrap();
		assert_eq!(blended, expected);
		let line = parse_value(P::D, r#"path("M10 10 L50 10")"#).unwrap();
		assert!(crate::interpolate_property(P::D, &from, &line, 0.25).is_none());
		assert!(parse_value(P::D, r#"path("M0 0 H10,")"#).is_err());
		assert_eq!(parse_presentation(P::D, "M0 0 H10 Q"), parse_presentation(P::D, "M0 0 H10"));
	}

	#[test]
	fn simple_lengths_and_fragment_paints_match_tokenized_values() {
		for (property, text) in [
			(P::Rx, "21.3%"),
			(P::FontSize, "-.0Em"),
			(P::StrokeWidth, "1.25cm"),
			(P::StrokeOpacity, "21.3%"),
			(P::TransformOrigin, "1.25cm"),
			(P::Fill, "URL(#id-1) #7139"),
			(P::Stroke, "url(#paint) currentColor"),
			(P::MaskImage, "url(#mask)"),
			(P::ClipPath, "url(#clip)"),
		] {
			let tokenized = parse_presentation_with_dpi(property, &format!("/**/ {text}"), 120.0);
			assert!(tokenized.is_some(), "{text}");
			assert_eq!(parse_presentation_with_dpi(property, text, 120.0), tokenized, "{text}");
		}
	}

	#[test]
	fn unitless_presentation_lengths_require_a_bare_number() {
		assert_eq!(
			parse_presentation(Property::Width, "+.25e2"),
			Some(Value::Length(Length::Px(25.0)))
		);
		assert_eq!(parse_presentation(Property::Width, "/* size */ 25"), None);
		assert_eq!(parse_presentation(Property::Width, "25."), None);
		assert_eq!(parse_presentation(Property::Width, "1e1000"), None);
		assert_eq!(parse_presentation(Property::TransformOrigin, "/* origin */ 25"), None);
		assert_eq!(parse_presentation(Property::TransformOrigin, "25."), None);
		assert_eq!(parse_presentation(Property::X, "25."), Some(Value::Length(Length::Px(25.0))));
		assert_eq!(
			parse_presentation(Property::TransformOrigin, "+.25e2"),
			Some(Value::Position(Position { x: Length::Px(25.0), y: Length::Percent(50.0) }))
		);
	}
}

//! Inline color swatch detection for visible editor rows.
//!
//! Scans a single row of text for hex colors (`#RGB`, `#RGBA`, `#RRGGBB`,
//! `#RRGGBBAA`) and CSS color functions (`rgb(...)`, `rgba(...)`, `hsl(...)`,
//! `hsla(...)`, `oklch(...)`), converting them through `stencil-color` so the
//! painter can draw a crisp rounded inline color preview beside each token.

use smallvec::SmallVec;
use stencil_ui::color::{ColorSpace, Hsl, Oklch, Rgba, Rgba8, Srgb, css};

use crate::cells::{Clusters, advance};

/// Maximum row length scanned for color swatches (skip huge/minified lines).
pub const MAX_SWATCH_ROW_BYTES: usize = 4_096;

/// Maximum color swatches painted on a single row.
const MAX_SWATCHES_PER_ROW: usize = 16;

/// A detected color token on a painted row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorSwatch {
	/// Start byte in `row.text`.
	pub start:      u32,
	/// End byte in `row.text`.
	pub end:        u32,
	/// Display column where the color token starts.
	pub start_col:  u32,
	/// Display column where the color token ends.
	pub end_col:    u32,
	/// Resolved RGBA color.
	pub color:      Rgba,
	/// If `Some(col)`, an empty whitespace cell just before the token where a
	/// rounded color swatch square fits without shifting the cell grid.
	pub square_col: Option<u32>,
}

/// Scans `text` for inline color literals and computes their display columns.
#[must_use]
pub fn scan_swatches(text: &str, col0: u32, x0: u32, tab: u32) -> SmallVec<[ColorSwatch; 4]> {
	let mut out = SmallVec::new();
	if text.len() > MAX_SWATCH_ROW_BYTES || text.is_empty() {
		return out;
	}
	// Fast reject: any supported color literal contains `#` or `(`.
	if !text.as_bytes().iter().any(|&b| b == b'#' || b == b'(') {
		return out;
	}

	let raw = find_color_spans(text);
	if raw.is_empty() {
		return out;
	}

	// Map byte spans to display columns in one linear walk over clusters.
	let bytes = text.as_bytes();
	let mut col = col0;
	let mut idx = 0usize;
	let mut start_cols = [0u32; MAX_SWATCHES_PER_ROW];
	let mut end_cols = [0u32; MAX_SWATCHES_PER_ROW];
	let mut space_col_at: SmallVec<[(usize, u32); 8]> = SmallVec::new();

	// Collect candidate preceding-space byte offsets for each span.
	for &(start, ..) in &raw {
		if let Some(sp) = preceding_space_byte(bytes, start) {
			space_col_at.push((sp, 0));
		}
	}

	let count = raw.len().min(MAX_SWATCHES_PER_ROW);
	let mut started = [false; MAX_SWATCHES_PER_ROW];
	let mut ended = [false; MAX_SWATCHES_PER_ROW];

	for (at, cluster) in Clusters::from(text, 0) {
		let dcol = col - col0 + x0;
		for pair in &mut space_col_at {
			if pair.0 == at {
				pair.1 = dcol;
			}
		}
		while idx < count && raw[idx].1 <= at {
			if !ended[idx] {
				end_cols[idx] = dcol;
				ended[idx] = true;
			}
			idx += 1;
		}
		for k in idx..count {
			if !started[k] && at >= raw[k].0 {
				start_cols[k] = dcol;
				started[k] = true;
			}
			if !ended[k] && at >= raw[k].1 {
				end_cols[k] = dcol;
				ended[k] = true;
			}
		}
		col += advance(cluster, col, tab);
	}
	let final_dcol = col - col0 + x0;
	for k in 0..count {
		if !ended[k] {
			end_cols[k] = final_dcol;
		}
		let (start, end, color) = raw[k];
		let square_col = preceding_space_byte(bytes, start).and_then(|sp| {
			space_col_at
				.iter()
				.find(|&&(b, _)| b == sp)
				.map(|&(_, c)| c)
		});
		out.push(ColorSwatch {
			start: start as u32,
			end: end as u32,
			start_col: start_cols[k],
			end_col: end_cols[k].max(start_cols[k] + 1),
			color,
			square_col,
		});
	}
	out
}

/// Returns the byte index of an empty ASCII space cell immediately preceding
/// `start` (directly, or right before an opening quote), if one exists.
const fn preceding_space_byte(bytes: &[u8], start: usize) -> Option<usize> {
	if start >= 1 && bytes[start - 1] == b' ' {
		return Some(start - 1);
	}
	if start >= 2 && matches!(bytes[start - 1], b'"' | b'\'' | b'`') && bytes[start - 2] == b' ' {
		return Some(start - 2);
	}
	None
}

/// Finds non-overlapping `(start, end, color)` spans in `text`.
#[must_use]
pub fn find_color_spans(text: &str) -> SmallVec<[(usize, usize, Rgba); 4]> {
	let mut spans = SmallVec::new();
	let bytes = text.as_bytes();
	let len = bytes.len();
	let mut i = 0;

	while i < len && spans.len() < MAX_SWATCHES_PER_ROW {
		let b = bytes[i];
		if b == b'#' {
			if let Some((end, color)) = try_hex(text, i) {
				spans.push((i, end, color));
				i = end;
				continue;
			}
			i += 1;
			continue;
		}
		if matches!(b, b'r' | b'R' | b'h' | b'H' | b'o' | b'O')
			&& (i == 0 || !is_ident_byte(bytes[i - 1]))
			&& let Some((end, color)) = try_css_func(text, i)
		{
			spans.push((i, end, color));
			i = end;
			continue;
		}
		i += 1;
	}
	spans
}

const fn is_ident_byte(b: u8) -> bool {
	b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Tries to parse `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` starting at `i`.
fn try_hex(text: &str, i: usize) -> Option<(usize, Rgba)> {
	let bytes = text.as_bytes();
	// Reject `#fff` embedded inside an identifier like `foo#fff` or `&#123;`.
	if i > 0 && (is_ident_byte(bytes[i - 1]) || bytes[i - 1] == b'&') {
		return None;
	}
	let mut end = i + 1;
	while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
		end += 1;
	}
	let hex_len = end - (i + 1);
	if !matches!(hex_len, 3 | 4 | 6 | 8) {
		return None;
	}
	// Reject if immediately followed by an identifier character (e.g.
	// `#abcxyz`).
	if end < bytes.len() && is_ident_byte(bytes[end]) {
		return None;
	}
	let rgba8 = Rgba8::parse_hex(&text[i..end])?;
	Some((end, Rgba::from(rgba8)))
}

/// Tries to parse `rgb(...)`, `rgba(...)`, `hsl(...)`, `hsla(...)`, or
/// `oklch(...)` starting at `i`.
fn try_css_func(text: &str, i: usize) -> Option<(usize, Rgba)> {
	let rest = &text[i..];
	let (kind, prefix_len) = if starts_with_ignore_ascii_case(rest, "rgba(") {
		(FuncKind::Rgb, 5)
	} else if starts_with_ignore_ascii_case(rest, "rgb(") {
		(FuncKind::Rgb, 4)
	} else if starts_with_ignore_ascii_case(rest, "hsla(") {
		(FuncKind::Hsl, 5)
	} else if starts_with_ignore_ascii_case(rest, "hsl(") {
		(FuncKind::Hsl, 4)
	} else if starts_with_ignore_ascii_case(rest, "oklch(") {
		(FuncKind::Oklch, 6)
	} else {
		return None;
	};
	// Bound closing parenthesis search so malformed lines stay O(1).
	let search = &rest[prefix_len..rest.floor_char_boundary(prefix_len + 80)];
	let close = search.find(')')?;
	let end = i + prefix_len + close + 1;
	let full = &text[i..end];
	let inner = &search[..close];
	let color = match kind {
		FuncKind::Rgb => css::parse_rgb(full)?,
		FuncKind::Hsl => parse_hsl_args(inner)?,
		FuncKind::Oklch => parse_oklch_args(inner)?,
	};
	Some((end, color))
}

#[derive(Clone, Copy)]
enum FuncKind {
	Rgb,
	Hsl,
	Oklch,
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
	s.get(..prefix.len())
		.is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Parses `h, s%, l% [, a]` or `h s% l% [/ a]` into [`Rgba`] via [`Hsl`].
pub fn parse_hsl_args(inner: &str) -> Option<Rgba> {
	let parts: SmallVec<[&str; 4]> = inner
		.split([',', ' ', '\t', '/'])
		.filter(|p| !p.is_empty())
		.collect();
	if parts.len() != 3 && parts.len() != 4 {
		return None;
	}
	let h = parse_angle_deg(parts[0])?;
	let s = parse_percent_or_unit(parts[1], 100.0)?;
	let l = parse_percent_or_unit(parts[2], 100.0)?;
	let a = match parts.get(3) {
		Some(&alpha) => parse_alpha(alpha)?,
		None => 1.0,
	};
	let srgb = Hsl([h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0)]).to::<Srgb>();
	Some(Rgba::from_srgb(srgb, a).clamp())
}

/// Parses `L C H [/ a]` or `L, C, H [, a]` into [`Rgba`] via [`Oklch`].
pub fn parse_oklch_args(inner: &str) -> Option<Rgba> {
	let parts: SmallVec<[&str; 4]> = inner
		.split([',', ' ', '\t', '/'])
		.filter(|p| !p.is_empty())
		.collect();
	if parts.len() != 3 && parts.len() != 4 {
		return None;
	}
	let l = parse_percent_or_unit(parts[0], 1.0)?.clamp(0.0, 1.0);
	let c = if let Some(pct) = parts[1].strip_suffix('%') {
		let v = pct.parse::<f64>().ok()?;
		v.is_finite().then_some(v / 100.0 * 0.4)?
	} else {
		let v = parts[1].parse::<f64>().ok()?;
		v.is_finite().then_some(v)?
	}
	.max(0.0);
	let h = parse_angle_deg(parts[2])?;
	let a = match parts.get(3) {
		Some(&alpha) => parse_alpha(alpha)?,
		None => 1.0,
	};
	let srgb = Oklch([l, c, h]).to::<Srgb>();
	Some(Rgba::from_srgb(srgb, a).clamp())
}

fn parse_angle_deg(s: &str) -> Option<f64> {
	let (num, factor) = if let Some(v) = s.strip_suffix("deg") {
		(v, 1.0)
	} else if let Some(v) = s.strip_suffix("turn") {
		(v, 360.0)
	} else if let Some(v) = s.strip_suffix("rad") {
		(v, 180.0 / std::f64::consts::PI)
	} else if let Some(v) = s.strip_suffix("grad") {
		(v, 0.9)
	} else {
		(s, 1.0)
	};
	let v = num.parse::<f64>().ok()?;
	v.is_finite().then_some((v * factor).rem_euclid(360.0))
}

fn parse_percent_or_unit(s: &str, plain_divisor: f64) -> Option<f64> {
	let v = match s.strip_suffix('%') {
		Some(pct) => pct.parse::<f64>().ok()? / 100.0,
		None => s.parse::<f64>().ok()? / plain_divisor,
	};
	v.is_finite().then_some(v)
}

fn parse_alpha(s: &str) -> Option<f32> {
	let v = match s.strip_suffix('%') {
		Some(pct) => pct.parse::<f32>().ok()? / 100.0,
		None => s.parse::<f32>().ok()?,
	};
	v.is_finite().then_some(v.clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn detects_hex_formats_with_boundaries() {
		let s =
			"color: #f0a; bg: #112233; alpha: #11223380; short4: #0f8c; bad: #12345 foo#fff #abcxyz";
		let spans = find_color_spans(s);
		assert_eq!(spans.len(), 4);
		assert_eq!(&s[spans[0].0..spans[0].1], "#f0a");
		assert_eq!(spans[0].2.to_rgba8(), Rgba8([0xff, 0x00, 0xaa, 0xff]));
		assert_eq!(&s[spans[1].0..spans[1].1], "#112233");
		assert_eq!(spans[1].2.to_rgba8(), Rgba8([0x11, 0x22, 0x33, 0xff]));
		assert_eq!(&s[spans[2].0..spans[2].1], "#11223380");
		assert_eq!(spans[2].2.to_rgba8(), Rgba8([0x11, 0x22, 0x33, 0x80]));
		assert_eq!(&s[spans[3].0..spans[3].1], "#0f8c");
		assert_eq!(spans[3].2.to_rgba8(), Rgba8([0x00, 0xff, 0x88, 0xcc]));
	}

	#[test]
	fn detects_rgb_hsl_and_oklch_colors() {
		let s = "a: rgb(255, 0, 128); b: rgba(0 128 255 / 50%); c: hsl(120, 100%, 50%); d: \
		         oklch(0.628 0.2577 29.23);";
		let spans = find_color_spans(s);
		assert_eq!(spans.len(), 4);

		// rgb(255, 0, 128)
		assert_eq!(spans[0].2.to_rgba8(), Rgba8([255, 0, 128, 255]));
		// rgba(0 128 255 / 50%)
		let b = spans[1].2.to_rgba8();
		assert_eq!([b.0[0], b.0[1], b.0[2]], [0, 128, 255]);
		assert!((i16::from(b.0[3]) - 128).abs() <= 1);
		// hsl(120, 100%, 50%) == pure green
		assert_eq!(spans[2].2.to_rgba8(), Rgba8([0, 255, 0, 255]));
		// oklch(0.628 0.2577 29.23) ≈ pure red
		let d = spans[3].2.to_rgba8();
		assert!(d.0[0] >= 250 && d.0[1] <= 5 && d.0[2] <= 5);
	}

	#[test]
	fn scan_swatches_computes_columns_and_preceding_space() {
		let line = "color: #ff0000;";
		let swatches = scan_swatches(line, 0, 0, 4);
		assert_eq!(swatches.len(), 1);
		assert_eq!(swatches[0].start_col, 7);
		assert_eq!(swatches[0].end_col, 14);
		assert_eq!(swatches[0].square_col, Some(6));
		assert_eq!(swatches[0].color.to_rgba8(), Rgba8([255, 0, 0, 255]));
	}

	#[test]
	fn color_search_can_end_inside_a_character() {
		let open = format!("rgb({}é #ff0000", "a".repeat(79));
		let spans = find_color_spans(&open);
		assert_eq!(spans.len(), 1);
		assert_eq!(&open[spans[0].0..spans[0].1], "#ff0000");
		let closed = format!("rgb(1, 2, 3){}é", "a".repeat(71));
		assert_eq!(find_color_spans(&closed).len(), 1);
	}

	#[test]
	fn skips_huge_rows() {
		let huge = format!("{} #ff0000", "a".repeat(MAX_SWATCH_ROW_BYTES + 10));
		assert!(scan_swatches(&huge, 0, 0, 4).is_empty());
	}
}

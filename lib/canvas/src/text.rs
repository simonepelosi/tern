//! Text layout and measurement for labels, text boxes and arrow labels,
//! shaped with `stencil-text` in page units.
//!
//! This is the one metric for canvas text: the renderer draws these
//! layouts, autosize measures with them and the inline editor wraps with
//! them, so typed and committed text break lines identically (the old
//! engine measured in three places and disagreed).
//!
//! The face comes from the document's [`Look`]: Geist (clean), Ioskeley Mono
//! (mono), Excalifont (sketch). The host registers those families (Stencil's
//! kit does); a missing family falls back to the system's.

use std::ops::Range;

use stencil_gfx as gfx;
use stencil_math::DVec2;
use stencil_text::{
	Family, FontSystem, GlyphMask, GlyphRun, LineHeight, OverflowWrap, Paragraph, ParagraphStyle,
	TextSnap, WhiteSpace,
};

use crate::{
	geom::DRect,
	model::{Align, Look, Styled, TextStyle},
};

/// Line height as a multiple of the font size.
pub const LINE_HEIGHT: f32 = 1.2;
/// The smallest size [`fit`] shrinks a label to.
pub const MIN_SIZE: f32 = 4.0;
/// Greek bars' thickness as a fraction of the font size.
pub const GREEK_THICKNESS: f32 = 0.55;

/// The family `look` sets text in.
#[must_use]
pub const fn family(look: Look) -> &'static str {
	match look {
		Look::Clean => "Geist",
		Look::Mono => "Ioskeley Mono Term",
		Look::Sketch => "Excalifont",
	}
}

/// The `stencil-text` style of `style` in `look` at `size` page units.
#[must_use]
pub fn text_style(style: &TextStyle, look: Look, size: f32) -> stencil_text::TextStyle {
	let fallback = match look {
		Look::Clean => Family::SystemUi,
		Look::Mono => Family::Monospace,
		Look::Sketch => Family::Cursive,
	};
	stencil_text::TextStyle {
		families: vec![Family::Named(family(look).to_owned()), fallback],
		size,
		weight: if style.bold {
			stencil_text::BOLD
		} else {
			400.0
		},
		italic: style.italic,
		line_height: LineHeight::Number(LINE_HEIGHT),
		..stencil_text::TextStyle::default()
	}
}

/// One laid-out line, in the layout's units (page units for shapes).
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
	/// Top edge from the layout's top.
	pub top:      f64,
	/// Baseline from the layout's top.
	pub baseline: f64,
	/// Ink width (trailing spaces excluded).
	pub width:    f64,
	/// The bytes of the source text the line shows.
	pub range:    Range<usize>,
}

/// Text broken into lines and shaped: what labels and text boxes draw and
/// what autosize and the inline editor measure.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLayout {
	/// The font size the text was set at (a fitted label's may be smaller
	/// than its style's).
	pub size:        f32,
	/// Line pitch: `size × LINE_HEIGHT`.
	pub line_height: f64,
	/// The widest line, its trailing spaces included (up to the wrap width):
	/// an autosized box and the inline editor grow as spaces are typed, so
	/// the caret after them shows. Lines align by their ink
	/// ([`TextLine::width`]), as CSS aligns hanging spaces.
	pub width:       f64,
	/// All lines' height (one line for empty text, so a caret has room).
	pub height:      f64,
	/// The lines, top to bottom.
	pub lines:       Vec<TextLine>,
	/// Horizontal alignment inside the box it is drawn in.
	pub align:       Align,
	/// Whether lines are underlined.
	pub underline:   bool,
	/// The shaped paragraph the lines index.
	paragraph:       Paragraph,
}

/// Lays `text` out in its style's size and `look`'s face, wrapping at word
/// boundaries (inside words only when one word is wider than the line) to
/// `max_width` page units, unbounded when `None`. `\n` always breaks.
#[must_use]
pub fn layout(
	fonts: &mut FontSystem,
	text: Styled<'_>,
	look: Look,
	max_width: Option<f64>,
) -> TextLayout {
	layout_at(fonts, text, look, text.style.size, max_width)
}

/// A label fitted to a `w`×`h` box: wrapped to `w`, at the style's size (or
/// the box height, when smaller) less the fewest whole units that make the
/// lines fit `h`, but not below [`MIN_SIZE`].
///
/// The size is found by bisection (wrapped text grows with its size), so it
/// takes a bounded number of layouts however large the starting size.
#[must_use]
pub fn fit(fonts: &mut FontSystem, text: Styled<'_>, look: Look, w: f64, h: f64) -> TextLayout {
	let start = text.style.size.min((h as f32).max(MIN_SIZE));
	let laid = layout_at(fonts, text, look, start, Some(w));
	if laid.height <= h || start <= MIN_SIZE || !start.is_finite() {
		return laid;
	}
	// Whole-unit steps below the start: `lo` does not fit, `hi` fits or
	// reaches the minimum. Integers, so every halving makes progress even
	// where the sizes are too large for `f32` to tell apart.
	let size_at = |k: u128| ((f64::from(start) - k as f64) as f32).max(MIN_SIZE);
	let (mut lo, mut hi) = (0u128, f64::from(start - MIN_SIZE).ceil() as u128);
	let mut best = None;
	while hi - lo > 1 {
		let mid = lo.midpoint(hi);
		let laid = layout_at(fonts, text, look, size_at(mid), Some(w));
		if laid.height <= h {
			hi = mid;
			best = Some(laid);
		} else {
			lo = mid;
		}
	}
	// `best` is the layout at `hi` whenever some step fitted.
	best.unwrap_or_else(|| layout_at(fonts, text, look, size_at(hi), Some(w)))
}

/// [`layout`] at `size` instead of the style's.
fn layout_at(
	fonts: &mut FontSystem,
	text: Styled<'_>,
	look: Look,
	size: f32,
	max_width: Option<f64>,
) -> TextLayout {
	let Styled { text, bold, style } = text;
	let (items, starts) =
		stencil_text::bold_items(text.to_owned(), text_style(style, look, size), bold);
	let para = ParagraphStyle {
		white_space: WhiteSpace::PreWrap,
		overflow_wrap: OverflowWrap::Anywhere,
		..ParagraphStyle::default()
	};
	let mut paragraph = stencil_text::layout(fonts, &items, max_width.map(|w| w as f32), &para);
	paragraph.join_spans(&starts);
	let line_height = f64::from(size * LINE_HEIGHT);
	let mut end = 0;
	let mut full = 0.0f64;
	let lines: Vec<TextLine> = paragraph
		.lines
		.iter()
		.map(|line| {
			let start = line
				.runs
				.iter()
				.map(|r| r.text_range.start)
				.min()
				.unwrap_or(end);
			end = line
				.runs
				.iter()
				.map(|r| r.text_range.end)
				.max()
				.unwrap_or(start);
			// Runs advance over hanging spaces; the line's width stops before
			// them.
			let (lo, hi) = line
				.runs
				.iter()
				.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), r| {
					(lo.min(r.x), hi.max(r.x + r.width))
				});
			full = full.max(f64::from((hi - lo).max(line.width)));
			TextLine {
				top:      f64::from(line.y),
				baseline: f64::from(line.baseline),
				width:    f64::from(line.width),
				range:    start..end,
			}
		})
		.collect();
	let ink = lines.iter().map(|l| l.width).fold(0.0, f64::max);
	let width = max_width.map_or(full, |max| full.min(max).max(ink));
	let height = f64::from(paragraph.height).max(line_height);
	TextLayout {
		size,
		line_height,
		width,
		height,
		lines,
		align: style.align,
		underline: style.underline,
		paragraph,
	}
}

impl TextLayout {
	/// Pairs each line's placement metrics with its shaped runs in visual order.
	pub(crate) fn shaped_lines(&self) -> impl Iterator<Item = (&TextLine, &[GlyphRun])> {
		self
			.lines
			.iter()
			.zip(self.paragraph.lines.iter().map(|line| line.runs.as_slice()))
	}

	/// Where `line` starts in a box `box_w` wide, by the alignment.
	#[must_use]
	pub fn line_x(&self, line: &TextLine, box_w: f64) -> f64 {
		let slack = box_w - line.width;
		match self.align {
			Align::Start => 0.0,
			Align::Center => slack * 0.5,
			Align::End => slack,
		}
	}

	/// Glyph instances drawing the layout with its box's top-left at
	/// `origin`, in a target space with `units` target units per layout unit
	/// and `density` device px per target unit (glyphs are rasterized at
	/// `size × units × density` device px and their pens snapped to quarter
	/// device px). Appends to `out`.
	#[expect(clippy::too_many_arguments, reason = "placement, scale and output of one draw")]
	pub fn glyphs(
		&self,
		fonts: &mut FontSystem,
		origin: DVec2,
		box_w: f64,
		units: f64,
		density: f32,
		mask: GlyphMask,
		out: &mut Vec<gfx::GlyphInstance>,
	) {
		let d = f64::from(density);
		let scale = (units * d) as f32;
		for (line, runs) in self.shaped_lines() {
			let x0 = origin.x + self.line_x(line, box_w) * units;
			let baseline = origin.y + line.baseline * units;
			for run in runs {
				let keys = self
					.paragraph
					.run_glyphs(fonts, run, mask, TextSnap::None, scale);
				for g in &run.glyphs {
					let device_x = (x0 + f64::from(g.x) * units) * d;
					let (key, pen) = keys.key(g, device_x as f32);
					let y = ((baseline + f64::from(g.y) * units) * d).round() / d;
					out.push(gfx::GlyphInstance {
						key: gfx::GlyphKey(key.0),
						x:   pen / density,
						y:   y as f32,
					});
				}
			}
		}
	}

	/// Where the text from source byte `byte` on starts on line `line` (an
	/// index into [`TextLayout::lines`]): the pen x of the leftmost glyph
	/// drawing a byte at or after `byte`, layout units from the line's start
	/// before alignment ([`TextLayout::line_x`]). `None` when the line draws
	/// nothing there.
	#[cfg(test)]
	pub(crate) fn pen_x(&self, line: usize, byte: usize) -> Option<f64> {
		let end = self.lines.get(line)?.range.end;
		self
			.paragraph
			.lines
			.get(line)?
			.runs
			.iter()
			.flat_map(|r| &r.glyphs)
			.filter(|g| (byte..end).contains(&(g.cluster as usize)))
			.map(|g| f64::from(g.x))
			.reduce(f64::min)
	}

	/// The underline of each non-empty line in a box `box_w` wide, layout
	/// units from the box's top-left; none unless the style underlines.
	pub fn underlines(&self, box_w: f64) -> impl Iterator<Item = DRect> + '_ {
		let size = f64::from(self.size);
		let thickness = (size / 14.0).max(0.5);
		self
			.lines
			.iter()
			.filter(|l| self.underline && l.width > 0.0)
			.map(move |l| {
				DRect::new(self.line_x(l, box_w), l.baseline + size * 0.1, l.width, thickness)
			})
	}

	/// Greek bars standing in for the lines when the text is too small to
	/// read: one per non-empty line, [`GREEK_THICKNESS`] of the size thick
	/// but at least `min_thickness`, centered in its line; layout units from
	/// the box's top-left.
	pub fn greek(&self, box_w: f64, min_thickness: f64) -> impl Iterator<Item = DRect> + '_ {
		let thickness = (f64::from(self.size * GREEK_THICKNESS)).max(min_thickness);
		self.lines.iter().filter(|l| l.width > 0.0).map(move |l| {
			let y = l.top + (self.line_height - thickness) * 0.5;
			DRect::new(self.line_x(l, box_w), y, l.width, thickness)
		})
	}

	/// Whether there is nothing to draw.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.lines.iter().all(|l| l.width <= 0.0)
	}
}

#[cfg(test)]
mod tests {
	use std::path::Path;

	use super::*;

	/// A font system with the repository's Geist, Ioskeley Mono and
	/// Excalifont.
	fn fonts() -> FontSystem {
		let dir = Path::new("../text/tests/fixtures");
		let mut fonts = FontSystem::new();
		for (family, file, weight) in [
			("Geist", "GeistVariable.ttf", (100.0, 900.0)),
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Regular.ttf", (400.0, 400.0)),
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Medium.ttf", (500.0, 600.0)),
			("Excalifont", "Excalifont-Regular.ttf", (400.0, 400.0)),
		] {
			fonts
				.add_face(family, &dir.join(file), weight, false)
				.expect("font parses");
		}
		fonts
	}

	fn style(size: f32) -> TextStyle {
		TextStyle { size, ..TextStyle::default() }
	}

	#[test]
	fn wraps_at_words_and_hard_breaks() {
		let mut fonts = fonts();
		let text = "alpha beta gamma delta\nepsilon";
		let one = layout(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, None);
		assert_eq!(one.lines.len(), 2, "only the newline breaks");
		let narrow =
			layout(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, Some(one.width * 0.55));
		assert!(narrow.lines.len() > 2);
		for line in &narrow.lines {
			assert!(line.width <= one.width * 0.55 + 0.5, "{line:?} overflows");
			for word in text[line.range.clone()].split_whitespace() {
				assert!(text.split_whitespace().any(|w| w == word), "a word broke: {word:?}");
			}
		}
		assert!((narrow.height - narrow.lines.len() as f64 * 18.0 * 1.2).abs() < 1.0);
		assert!((narrow.line_height - 21.6).abs() < 1e-4);
	}

	#[test]
	fn bold_words_lay_out_in_place() {
		let mut fonts = fonts();
		let style = TextStyle { align: Align::Start, ..style(18.0) };
		let text = "Submit the report by Friday";
		let plain = layout(&mut fonts, Styled::plain(text, &style), Look::Clean, None);
		let mixed = Styled { bold: &[21..27], ..Styled::plain(text, &style) };
		let laid = layout(&mut fonts, mixed, Look::Clean, None);
		assert_eq!((laid.lines.len(), &laid.lines[0].range), (1, &(0..text.len())));
		let start = |l: &TextLayout| l.pen_x(0, 21).expect("Friday is drawn");
		assert!((start(&laid) - start(&plain)).abs() < 0.1, "the words before stay put");
		assert!(laid.width > plain.width + 0.5, "Friday is wider: {} {}", laid.width, plain.width);
		let faces: Vec<_> = laid
			.shaped_lines()
			.flat_map(|(_, runs)| runs)
			.map(|r| (r.text_range.clone(), r.font))
			.collect();
		assert!(faces.iter().all(|(r, _)| r.end <= 21 || r.start >= 21), "{faces:?}");
		assert_ne!(faces.first().map(|f| f.1), faces.last().map(|f| f.1), "in another weight");
		// Wrapped, each line names its bytes of the whole text.
		let narrow = layout(&mut fonts, mixed, Look::Clean, Some(plain.width * 0.5));
		let words: Vec<&str> = narrow
			.lines
			.iter()
			.flat_map(|l| text[l.range.clone()].split_whitespace())
			.collect();
		assert!(narrow.lines.len() > 1);
		assert_eq!(words, text.split_whitespace().collect::<Vec<_>>());
	}

	#[test]
	fn faces_follow_the_look() {
		let mut fonts = fonts();
		let text = "iiiiiiii";
		let clean = layout(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, None).width;
		let mono = layout(&mut fonts, Styled::plain(text, &style(18.0)), Look::Mono, None).width;
		assert!(mono > clean * 1.3, "monospace i is as wide as m: {mono} vs {clean}");
	}

	#[test]
	fn trailing_spaces_widen_the_box_up_to_the_wrap_width() {
		let mut fonts = fonts();
		let width = |fonts: &mut FontSystem, text: &str, max: Option<f64>| {
			layout(fonts, Styled::plain(text, &style(18.0)), Look::Clean, max).width
		};
		let a = width(&mut fonts, "a", None);
		let one = width(&mut fonts, "a ", None);
		let two = width(&mut fonts, "a  ", None);
		assert!(a < one && one < two, "each space typed widens the box: {a} {one} {two}");
		assert!((width(&mut fonts, "a \nb", None) - one).abs() < 1e-6, "before a break too");
		let wrapped = width(&mut fonts, "a          ", Some(two));
		assert!(wrapped <= two + 1e-6, "hanging spaces stop at the wrap width: {wrapped}");
		let mut s = style(18.0);
		s.align = Align::End;
		let laid = layout(&mut fonts, Styled::plain("a ", &s), Look::Clean, None);
		let line = &laid.lines[0];
		assert!(
			(laid.line_x(line, laid.width) + line.width - laid.width).abs() < 1e-9,
			"the ink aligns, the space hangs past it"
		);
	}

	#[test]
	fn fit_shrinks_to_the_box_and_stops_at_the_minimum() {
		let mut fonts = fonts();
		let text = "a label long enough to wrap across a few lines";
		let roomy = fit(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, 600.0, 200.0);
		assert_eq!(roomy.size, 18.0);
		let tight = fit(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, 120.0, 60.0);
		assert!(tight.size < 18.0 && tight.size >= MIN_SIZE);
		assert!(tight.height <= 60.0);
		let bigger = layout_at(
			&mut fonts,
			Styled::plain(text, &style(18.0)),
			Look::Clean,
			tight.size + 1.0,
			Some(120.0),
		);
		assert!(bigger.height > 60.0, "one size up would not fit");
		let hopeless = fit(&mut fonts, Styled::plain(text, &style(18.0)), Look::Clean, 30.0, 6.0);
		assert_eq!(hopeless.size, MIN_SIZE);
	}

	#[test]
	fn fit_terminates_for_huge_sizes() {
		// At 1e10, `size - 1.0 == size` in f32: shrinking by one unit at a
		// time never moves.
		let fitted = crate::testing::within(20, || {
			let mut fonts = fonts();
			let huge = fit(&mut fonts, Styled::plain("label", &style(1e10)), Look::Clean, 100.0, 1e10);
			let hopeless =
				fit(&mut fonts, Styled::plain("label", &style(3e38)), Look::Clean, 1.0, 1e30);
			(huge.size, huge.height, hopeless.size)
		});
		assert!(fitted.0 < 1e10 && fitted.1 <= 1e10, "{fitted:?}");
		assert!(fitted.2.is_finite() && fitted.2 >= MIN_SIZE, "{fitted:?}");
	}

	#[test]
	fn alignment_and_greek_bars() {
		let mut fonts = fonts();
		let mut s = style(20.0);
		s.align = Align::End;
		let laid = layout(&mut fonts, Styled::plain("hello\n\nworld", &s), Look::Clean, None);
		assert_eq!(laid.lines.len(), 3);
		let line = &laid.lines[0];
		assert!((laid.line_x(line, 300.0) + line.width - 300.0).abs() < 1e-9);
		let bars: Vec<DRect> = laid.greek(300.0, 0.0).collect();
		assert_eq!(bars.len(), 2, "the empty line has no bar");
		assert!((bars[0].h - 11.0).abs() < 1e-4);
		assert!(laid.greek(300.0, 15.0).all(|b| b.h == 15.0));
	}
}

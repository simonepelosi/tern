//! The grid painter: draws every visible row of a [`Frame`] straight into
//! the scene — cell backgrounds, then glyphs placed on the column grid,
//! then underlines and strikes — with no element per row or run.
//!
//! Glyphs are pinned per character cell, not per character: a cell's
//! glyphs (its character with any combining marks, decomposed Hangul or
//! joined emoji) start at the cell's left edge whatever the shaper's
//! advances (in from it by half what [`crate::Options::cell_width`] added to
//! the face's advance, so the face stays centered), and a wide character's
//! are centered in its two cells when narrower than them, so a fallback
//! face never drifts off the grid. A word whose letters join ([`joins`]:
//! Hindi, Kannada, Tamil) is pinned as one: it starts at its first cell, and
//! its letters keep the places the font gives them, all at the one size that
//! fits its cells.
//!
//! Shaping is cached per row, with what placing it on the grid takes
//! ([`Shaped`]), and dropped when the row's runs, the cell
//! metrics or the face ([`Face`]: the computed font and shaping features)
//! change; the theme's colors are synced
//! from the element's custom properties on each paint ([`Inks::sync`],
//! re-parsing only what changed) so theme switches need no redraw from the
//! grid.
//! Bold, italic and bold-italic runs shape with the families the host names
//! in `--tv-font-bold`, `--tv-font-italic` and `--tv-font-bold-italic`
//! ([`Faces`]), else with the grid's own family, or as regular text where one
//! is `none`; a change drops the shaping.
//! With `--tv-sel-a`/`--tv-sel-b` the selection takes the wash's color at
//! its height in the window ([`selection_tint`]).

use std::{borrow::Cow, cell::OnceCell, ops::Range};

use stencil_kit::caret::CaretShape;
use stencil_math::Vec2;
use stencil_term::{
	Attrs, Color, CursorColors, ExtraCursorColor, Multicell, PLACEHOLDER_CHAR, Palette, Run,
	Underline,
};
use stencil_ui::{
	ComputedStyle, NodeId, PaintCx, Painted,
	color::{Rgb8, Rgba},
	css::{Property as P, Value},
	gfx,
	style::{font_families, font_smoothing, text_snap, text_style},
	text::{
		self, GlyphMask, InlineItem, LineHeight, Paragraph, ParagraphStyle, TextStyle, WhiteSpace,
	},
};

use crate::{
	Cells, Metrics, THIN,
	bidi::{self, Bidi},
	blocks, boxdraw, branch,
	contrast::selection_tint,
	images::{Layer, Picture},
	look::{
		Back, Inks, Look, Tone, cell_starts, cell_text, cell_tones, char_cols, cursor_tones, in_word,
		joins, look, run_at,
	},
	powerline,
	shape::{self, Plates},
};

/// Opacity of dim (SGR 2) text.
const DIM: f32 = 0.58;
/// Corner radius of search mark fills (px).
const MARK_RADIUS: f32 = 2.0;
/// How far a shaped bar's divider lines are off their background
/// ([`shape::rule`]) unless `--tv-pb-rule` says.
const RULE_MIX: f32 = 0.3;
/// How much of its colors a past prompt's shaped bar's blocks keep over the
/// grid's background unless `--tv-pb-past` says. Only the blocks fade: their
/// text is clamped to [`PAST_CONTRAST`] on the faded block.
const PAST_MIX: f32 = 0.25;
/// The largest size words whose letters join are drawn at, of the grid's:
/// most fit their cells there, so the words of a line come out alike.
const WORD: f32 = 0.8;
/// The most columns of such a word that each of its runs shapes whole
/// ([`Whole`]), which bounds what a row takes to shape. Words are shorter.
const LONGEST: u16 = 64;
/// How many sizes there are up to the grid's for such words to shrink to: a
/// few fonts to rasterize, not one for every word on screen.
const WORD_STEPS: f32 = 20.0;
/// The text on the find's current match (`--tv-hit`, a solid yellow).
const HIT_INK: Rgb8 = Rgb8([29, 29, 31]);
/// The least WCAG contrast a past bar's block text keeps on its faded block.
const PAST_CONTRAST: f64 = 4.5;

/// The cell rows a grid, a mini terminal or a prompt sample shows, painted
/// as the element's [`Painted`] content and updated by its owner through
/// the document ([`stencil_ui::Document::painted_mut`]).
#[derive(Default)]
pub struct Frame {
	/// The visible rows, top to bottom.
	pub rows:          Vec<Row>,
	/// Each row's top (px from the content box's top) when rows are not
	/// evenly spaced (surface blocks between them, a pixel scroll); empty:
	/// row `r` at `r` rows down.
	pub tops:          Vec<f32>,
	/// Clip cells to this viewport height (none for standalone previews).
	pub clip_h:        Option<f32>,
	/// The cell; nothing paints before it is measured.
	pub metrics:       Option<Metrics>,
	/// Resolves 256-color entries.
	pub palette:       Palette,
	/// Bold ANSI 0–7 text uses the bright colors.
	pub bold_bright:   bool,
	/// Blinking (SGR 5) text is in its hidden phase.
	pub blink_off:     bool,
	/// The theme's colors as last painted.
	inks:              Inks,
	/// The bold, italic and bold-italic families as last painted.
	faces:             Faces,
	/// The [`text::FontSystem::cascade_generation`] as last painted.
	cascade:           u64,
	/// Buffers a paint fills, kept so steady paints allocate nothing.
	scratch:           Scratch,
	/// The emphasized search hit on screen: (row, column, columns).
	pub hit:           Option<(u16, u16, u16)>,
	/// The host's link underlines on screen: (row, column, columns), one
	/// per row a link covers ([`crate::Grid::set_links`]).
	pub links:         Vec<(u16, u16, u16)>,
	/// Scratch: a row's skip-ink gaps (px), kept so paints allocate nothing.
	gaps:              Vec<(f32, f32)>,
	/// Kitty graphics placements, in stacking order.
	pub pictures:      Vec<Picture>,
	/// The row in `rows` holding an IME composition, drawn over the cursor
	/// row ([`crate::compose`]): the cells it covers are cleared to the
	/// background first, the rest of the row showing around it.
	pub composed:      Option<usize>,
	/// The multiple-cursors protocol's extra cursors on screen: (row,
	/// column, shape), drawn over the cells.
	pub extra_cursors: Vec<(u16, u16, CaretShape)>,
	/// Their colors: `[0]` the text under one, `[1]` the cursor; the
	/// cursor's own where the program set none.
	pub extra_colors:  [ExtraCursorColor; 2],
	/// The colors the program gave the cursor.
	pub cursor_colors: CursorColors,
}

/// The computed inputs a grid's cell measurements and shaping can read.
/// Store CSS values so steady paints and fits don't build a `TextStyle`.
const FACE_INPUTS: [P; 14] = [
	P::FontFamily,
	P::FontWeight,
	P::FontSize,
	P::FontStretch,
	P::FontStyle,
	P::FontOpticalSizing,
	P::FontVariationSettings,
	P::FontVariantNumeric,
	P::FontVariantCaps,
	P::FontVariantLigatures,
	P::FontVariantEmoji,
	P::TextTransform,
	P::StencilHiddenText,
	P::WordSpacing,
];

/// The face and its shaping features when rows were last measured or shaped.
pub struct Face([Value; FACE_INPUTS.len()]);

impl Face {
	/// The shaping inputs `style` computes.
	pub fn of(style: &ComputedStyle) -> Self {
		Self(FACE_INPUTS.map(|p| style.get(p).clone()))
	}

	/// Whether `style` computes these inputs, compared without allocating.
	pub fn is(&self, style: &ComputedStyle) -> bool {
		FACE_INPUTS
			.into_iter()
			.zip(&self.0)
			.all(|(p, old)| old == style.get(p))
	}
}

/// The custom properties naming the families bold, italic and bold-italic
/// runs shape with (CSS family lists), in [`Faces`] slot order.
const FACE_VARS: [&str; 3] = ["--tv-font-bold", "--tv-font-italic", "--tv-font-bold-italic"];

/// The custom property that keeps italic runs upright where their face has
/// no italic, while it is [`NONE`] (CSS `font-synthesis-style`).
const SYNTHESIS_VAR: &str = "--tv-font-synthesis";

/// The keyword turning off a style ([`FACE_VARS`]) or synthetic italics
/// ([`SYNTHESIS_VAR`]). A family of that name is quoted.
const NONE: &str = "none";

/// The face and the families bold, italic and bold-italic runs shape with,
/// read from the grid element's computed style and [`FACE_VARS`] at paint
/// time.
///
/// A style whose property is unset or empty draws in the grid's own family
/// (`--tv-font`): bold at [`bold`] weight, italic in the family's italic
/// face, slanted when it has none, as before any were named. A style's own
/// families go first with the grid's after them as the fallback, matched at
/// the same weight and style; the text stack picks the nearest face a
/// family has and never synthesizes bold, so a family whose one face is
/// semibold or bold draws that face as it is, never heavier. Italic is
/// decided per glyph by the family its face comes from: a named family
/// without an italic face draws its upright one as it is, not slanted (the
/// face named is the one the text gets), one with an italic face draws
/// that, and a glyph falling back to the grid's families slants as it
/// would with nothing named ([`TextStyle::unsynthesized`]). With
/// [`SYNTHESIS_VAR`] `none` nothing slants.
///
/// A style whose property is `none` is off: its runs draw as regular text
/// ([`Self::drawn`]). Each style is off on its own, so bold italic runs keep
/// both while only bold is off.
#[derive(Default)]
struct Faces {
	/// The face rows were last shaped in (`None`: none yet).
	face:     Option<Face>,
	/// Each property's text as last read (`None`: unset or empty).
	read:     [Option<String>; 3],
	/// The families parsed from it (empty: none named).
	families: [Vec<text::Family>; 3],
	/// Whether it turns the style off ([`NONE`]).
	off:      [bool; 3],
	/// Whether italic is never synthesized ([`SYNTHESIS_VAR`]).
	upright:  bool,
}

impl Faces {
	/// Brings the face and the families up to date with `style` and the
	/// properties it inherits; true when one changed, so shaped rows are
	/// stale.
	fn sync(&mut self, style: &ComputedStyle) -> bool {
		let mut changed = if self.face.as_ref().is_some_and(|face| face.is(style)) {
			false
		} else {
			self.face = Some(Face::of(style));
			true
		};
		for (slot, name) in FACE_VARS.into_iter().enumerate() {
			let now = style.var(name).map(str::trim).filter(|v| !v.is_empty());
			if self.read[slot].as_deref() == now {
				continue;
			}
			self.read[slot] = now.map(str::to_owned);
			self.off[slot] = now == Some(NONE);
			self.families[slot] = now.filter(|&v| v != NONE).map_or_default(font_families);
			changed = true;
		}
		let upright = style.var(SYNTHESIS_VAR).map(str::trim) == Some(NONE);
		changed |= std::mem::replace(&mut self.upright, upright) != upright;
		changed
	}

	/// The [`FACE_VARS`] slot of runs with `attrs` (bold, italic or both);
	/// `None` for regular text.
	const fn slot(attrs: Attrs) -> Option<usize> {
		match (attrs.contains(Attrs::BOLD), attrs.contains(Attrs::ITALIC)) {
			(false, false) => None,
			(true, false) => Some(0),
			(false, true) => Some(1),
			(true, true) => Some(2),
		}
	}

	/// `attrs` as their runs draw: without bold and italic when that style
	/// is off.
	fn drawn(&self, mut attrs: Attrs) -> Attrs {
		if Self::slot(attrs).is_some_and(|slot| self.off[slot]) {
			attrs.remove(Attrs::BOLD);
			attrs.remove(Attrs::ITALIC);
		}
		attrs
	}

	/// The families named for runs with `attrs` (bold, italic or both),
	/// `None` when the style has none of its own.
	fn named(&self, attrs: Attrs) -> Option<&[text::Family]> {
		Some(&self.families[Self::slot(attrs)?])
			.filter(|f| !f.is_empty())
			.map(Vec::as_slice)
	}

	/// The text style runs with `attrs` shape in over the grid's `base`.
	fn style(&self, base: &TextStyle, attrs: Attrs) -> TextStyle {
		let attrs = self.drawn(attrs);
		let mut style = base.clone();
		if attrs.contains(Attrs::BOLD) {
			style.weight = bold(style.weight);
		}
		style.italic |= attrs.contains(Attrs::ITALIC);
		if self.upright {
			style.unsynthesized = TextStyle::NEVER_SLANTED;
		}
		let Some(named) = self.named(attrs) else {
			return style;
		};
		style.families = named.to_vec();
		if !self.upright {
			style.unsynthesized = named.len();
		}
		style
			.families
			.extend(base.families.iter().filter(|f| !named.contains(f)).cloned());
		style
	}
}

/// Per-paint buffers of a [`Frame`], kept across paints for their storage.
#[derive(Default)]
struct Scratch {
	/// The looks of the row being drawn, one per run.
	looks:  Vec<Look>,
	/// Where each cell of the run being shaped starts in its text.
	starts: Vec<usize>,
	/// The glyphs of a cell under a covering extra cursor.
	under:  Vec<gfx::GlyphInstance>,
}

/// A run shaped at the current metrics, with what drawing it takes that
/// only its text and shaping decide, worked out once rather than on every
/// paint.
struct Shaped {
	/// The run's text laid out on one line, with the rest of the words its
	/// edges cut ([`Whole`]).
	para:    Paragraph,
	/// The columns of that text.
	cols:    Range<u16>,
	/// The part of it (bytes) the run draws: its own.
	own:     Range<usize>,
	/// How far each glyph moves onto its cell ([`pin`]); empty when the run
	/// mixes widths and its glyphs keep their shaped places.
	shifts:  Vec<f32>,
	/// What size each glyph is rasterized at ([`fit`]), in the same order as
	/// `shifts`: 1, or less for a glyph whose cell's ink is wider than the
	/// cell and for one of a word whose letters [`join`].
	sizes:   Vec<f32>,
	/// The cells drawn as sprites instead of glyphs ([`strokes`]), by byte.
	strokes: Vec<Stroke>,
	/// The glyph instances last drawn, pinned to their cells.
	glyphs:  Vec<gfx::GlyphInstance>,
	/// Bits of the run's left edge and raster scale, the coverage mask and
	/// the pen snapping the keys and x of `glyphs` were placed for.
	keyed:   Option<([u32; 2], GlyphMask, text::TextSnap)>,
	/// Bits of the baseline and raster scale their y were placed for.
	lifted:  Option<[u32; 2]>,
}

impl Shaped {
	/// `whole` laid out as `para`, its glyphs placed on cells `m` (`fonts`
	/// measures the ink [`fit`] shrinks; `tolerance` is its [`Room`]'s;
	/// `starts`: scratch space).
	fn new(
		whole: Whole<'_>,
		rtl: bool,
		mut para: Paragraph,
		fonts: &mut text::FontSystem,
		m: Metrics,
		tolerance: f32,
		starts: &mut Vec<usize>,
	) -> Self {
		let Whole { run, own, after } = whole;
		let mut shifts = Vec::new();
		let mut sizes = Vec::new();
		let mut found = Vec::new();
		let cell_w = char_cols(&run);
		let sized = run.multicell.filter(|&b| is_sized_multicell(b, cell_w));
		if let (Some(line), Some(block)) = (para.lines.first_mut(), sized) {
			// Regular paint, links and the covering cursor share this baseline.
			line.baseline += multicell_y(block, m.h);
			let box_w = f32::from(run.cols) * m.w;
			let area_w = box_w * multicell_frac(block).unwrap_or(1.0);
			let h_slack = box_w - area_w;
			let x_off = match block.halign() {
				1 => h_slack,
				2 => h_slack * 0.5,
				_ => 0.0,
			};
			let (mut min_x, mut max_x) = (0.0f32, line.width);
			for grun in &line.runs {
				for g in &grun.glyphs {
					if let Some(b) = fonts.ink(grun.font, g.glyph) {
						min_x = min_x.min(g.x + b.x * grun.size);
						max_x = max_x.max(g.x + (b.x + b.w) * grun.size);
					}
				}
			}
			let shrink = factor(max_x - min_x, area_w, 0.0);
			let shift_x = x_off - min_x * shrink;
			for g in line.runs.iter().flat_map(|r| &r.glyphs) {
				sizes.push(shrink);
				shifts.push(shift_x + g.x * (shrink - 1.0));
			}
		} else if let (Some(line), Some(w)) = (para.lines.first(), cell_w) {
			let pitch = f32::from(w) * m.w;
			cell_starts(&run, starts);
			found = strokes(&run, line, starts, pitch);
			join(&run.text, starts);
			let inset = if w == 2 && run.multicell.is_none() {
				None
			} else {
				Some((m.w - m.advance) * 0.5)
			};
			let room = Room {
				text: &run.text,
				starts,
				rtl,
				pitch: f32::from(w) * m.room(),
				columns: pitch,
				tolerance,
				after,
			};
			fit(fonts, line, &room, &mut sizes);
			pin(line, Slots::new(starts, rtl), &sizes, pitch, inset, &mut shifts);
		}
		Self {
			para,
			cols: run.col..run.col + run.cols,
			own,
			shifts,
			sizes,
			strokes: found,
			glyphs: Vec::new(),
			keyed: None,
			lifted: None,
		}
	}

	/// The left edge (px) of its text in a row whose columns start at `ox`.
	fn left(&self, ox: f32, m: Metrics) -> f32 {
		ox + f32::from(self.cols.start) * m.w
	}

	/// Whether its ink may lie in column `col`: one of its text's, or the blank
	/// after them.
	fn reaches(&self, col: u16) -> bool {
		(self.cols.start..=self.cols.end).contains(&col)
	}

	/// Whether the glyphs of the cell at byte `cluster` of its text are drawn:
	/// not those of another run's cells, nor of one drawn as a sprite.
	fn draws(&self, cluster: u32) -> bool {
		let byte = cluster as usize;
		self.own.contains(&byte)
			&& self
				.strokes
				.binary_search_by_key(&byte, |s| s.byte)
				.is_err()
	}

	/// Places the glyphs it draws, its text's left edge at `left` and its
	/// baseline at `baseline` (px). Each cell's glyphs are pinned to its columns
	/// so fallback and wide glyphs never drift off the grid (screen runs never
	/// mix widths; a run that does keeps its shaped places). Keyed again only
	/// where the run moved across or its mask changed, lifted again where it
	/// moved up or down.
	fn place(
		&mut self,
		fonts: &mut text::FontSystem,
		(left, baseline): (f32, f32),
		mask: GlyphMask,
		snapping: text::TextSnap,
		scale: f32,
	) {
		let Some(line) = self.para.lines.first() else {
			return;
		};
		let x_at = ([left.to_bits(), scale.to_bits()], mask, snapping);
		if self.keyed != Some(x_at) {
			self.keyed = Some(x_at);
			self.lifted = None;
			self.glyphs.clear();
			let mut shift = self.shifts.iter().copied();
			let mut size = self.sizes.iter().copied();
			for grun in &line.runs {
				let run_glyphs = self.para.run_glyphs(fonts, grun, mask, snapping, scale);
				for g in &grun.glyphs {
					let x = left + g.x + shift.next().unwrap_or(0.0);
					// A cell whose ink is wider than the cell rasterizes
					// smaller ([`fit`]), inside its columns, and so does a
					// word whose letters join.
					let size = size.next().unwrap_or(1.0);
					if !self.draws(g.cluster) {
						continue;
					}
					let (key, pen) = if size < 1.0 {
						run_glyphs.rescaled(fonts, size).key(g, x * scale)
					} else {
						run_glyphs.key(g, x * scale)
					};
					self.glyphs.push(gfx::GlyphInstance {
						key: gfx::GlyphKey(key.0),
						x:   pen / scale,
						y:   0.0,
					});
				}
			}
		}
		let y_at = [baseline.to_bits(), scale.to_bits()];
		if self.lifted != Some(y_at) {
			self.lifted = Some(y_at);
			let mut size = self.sizes.iter().copied();
			let mut placed = 0;
			for g in line.runs.iter().flat_map(|grun| &grun.glyphs) {
				let y = baseline + g.y * size.next().unwrap_or(1.0);
				if self.draws(g.cluster) {
					self.glyphs[placed].y = (y * scale).round() / scale;
					placed += 1;
				}
			}
		}
	}
}

/// A character cell drawn as a sprite on the grid instead of with its
/// glyphs.
struct Stroke {
	/// Where the cell starts in its run's text: its glyphs' cluster.
	byte:   usize,
	/// The cell's left edge from its run's (px).
	x:      f32,
	/// The cell's width (px).
	w:      f32,
	/// What it draws.
	sprite: Sprite,
}

/// A character drawn on the cell grid instead of shaped.
#[derive(Clone, Copy, PartialEq)]
pub enum Sprite {
	/// A box-drawing character ([`boxdraw`]).
	Box(boxdraw::Shape),
	/// A block element or sextant ([`blocks`]).
	Block(blocks::Shape),
	/// A powerline separator ([`powerline`]).
	Powerline(powerline::Shape),
	/// A branch drawing glyph ([`branch`]).
	Branch(branch::Shape),
}

impl Sprite {
	/// The sprite `c` draws as, if any.
	pub fn of(c: char) -> Option<Self> {
		boxdraw::shape(c)
			.map(Self::Box)
			.or_else(|| blocks::shape(c).map(Self::Block))
			.or_else(|| powerline::shape(c).map(Self::Powerline))
			.or_else(|| branch::shape(c).map(Self::Branch))
	}

	/// The sprite a covering cursor draws over a cell reading `text`: a
	/// powerline separator or branch drawing glyph alone (no combining
	/// marks). A font draws a separator short of the row and has no branch
	/// glyphs; any other character the cursor draws as text.
	pub fn covered(text: &str) -> Option<Self> {
		let mut chars = text.chars();
		let (Some(c), None) = (chars.next(), chars.next()) else {
			return None;
		};
		powerline::shape(c)
			.map(Self::Powerline)
			.or_else(|| branch::shape(c).map(Self::Branch))
	}

	/// Draws it filling `rect` in `ink`.
	fn draw(self, cx: &mut PaintCx<'_>, rect: gfx::Rect, scale: f32, ink: Rgba) {
		match self {
			Self::Box(shape) => boxdraw::draw(cx, shape, rect, scale, &gfx::Paint::Solid(ink)),
			Self::Block(shape) => blocks::draw(cx, shape, rect, scale, ink),
			Self::Powerline(shape) => {
				powerline::draw(cx, shape, rect, scale, &gfx::Paint::Solid(ink));
			},
			Self::Branch(shape) => branch::draw(cx, shape, rect, scale, &gfx::Paint::Solid(ink)),
		}
	}
}

/// A covering cursor's element content: what the cells draw under it, over the
/// element's content box and in the cursor's ink (the element's `color`),
/// where its text would not show that.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Covered {
	/// Nothing: its text shows the character.
	#[default]
	Text,
	/// The sprite of a character the font draws otherwise or not at all
	/// ([`Sprite::covered`]).
	Sprite(Sprite),
	/// What lies there of a word whose letters [`join`], which its cells don't
	/// part.
	Word {
		/// The element whose [`Cells`] draw the word.
		cells: NodeId,
		/// Its row among theirs.
		row:   usize,
		/// The column the cursor covers.
		col:   u16,
	},
}

impl Painted for Covered {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let ink = cx.style.color(P::Color);
		let (rect, scale) = (cx.content.raw(), cx.scale);
		match *self {
			Self::Text => {},
			Self::Sprite(sprite) => sprite.draw(cx, rect, scale, ink),
			Self::Word { cells, row, col } => {
				let doc = cx.doc;
				let Some(mut cells) = doc.painted_mut::<Cells>(cells) else {
					return;
				};
				let Cells { frame, snapped, .. } = &mut *cells;
				let shapes = frame.rows.get_mut(row).and_then(|row| row.shaped.as_mut());
				let (Some(shapes), Some(m)) = (shapes, frame.metrics) else {
					return;
				};
				// Moved as the cells' box was, not as this element's own, which
				// may round to the other side of a device pixel.
				let at = cx.origin + *snapped;
				let mask = GlyphMask::new(font_smoothing(cx.style), ink.to_rgba8().rgb());
				let radii = cx.radii();
				cx.scene.push_clip(rect, radii);
				for shaped in shapes.iter_mut().filter(|shaped| shaped.reaches(col)) {
					let Some(line) = shaped.para.lines.first() else {
						continue;
					};
					let left = shaped.left(at.x - f32::from(col) * m.w, m);
					let from = (left, at.y + line.baseline);
					shaped.place(cx.fonts, from, mask, text_snap(cx.style), scale);
					cx.scene.glyphs(&shaped.glyphs, &gfx::Paint::Solid(ink));
				}
				cx.scene.pop_clip();
			},
		}
	}
}

/// The cells of `run`, `pitch` px wide and starting at bytes `starts`,
/// drawn as sprites, in order. Box-drawing characters, block elements,
/// sextants, powerline separators and branch drawing glyphs are drawn on
/// the cell grid, not shaped: a face's glyphs overshoot the cell and bead
/// into a dashed line (see [`boxdraw`]), fall short of the row (see
/// [`blocks`], [`powerline`]) or are missing (see [`branch`]). Only one
/// `line` shaped as a cluster of its own: one a
/// ligature or a combining mark fused with its neighbours stays with the
/// font, which draws them all.
fn strokes(run: &Run, line: &text::Line, starts: &[usize], pitch: f32) -> Vec<Stroke> {
	if !run.text.chars().any(|c| Sprite::of(c).is_some()) {
		return Vec::new();
	}
	let mut clusters: Vec<usize> = line
		.runs
		.iter()
		.flat_map(|grun| grun.glyphs.iter().map(|g| g.cluster as usize))
		.collect();
	clusters.sort_unstable();
	clusters.dedup();
	let alone = |byte: usize, len: usize| {
		let end = byte + len;
		clusters.binary_search(&byte).is_ok()
			&& (end == run.text.len() || clusters.binary_search(&end).is_ok())
	};
	starts
		.iter()
		.enumerate()
		.filter_map(|(i, &byte)| {
			let c = run.text[byte..].chars().next()?;
			if !alone(byte, c.len_utf8()) {
				return None;
			}
			#[expect(clippy::cast_precision_loss, reason = "column in a visible row")]
			let x = i as f32 * pitch;
			Some(Stroke { byte, x, w: pitch, sprite: Sprite::of(c)? })
		})
		.collect()
}

/// One visible row.
#[derive(Default)]
pub struct Row {
	/// The runs it shows, at the columns they are drawn at (`None`: never
	/// drawn).
	pub runs: Option<Vec<Run>>,
	/// How they map to the ones read, when right-to-left text moved them.
	bidi:     Option<Bidi>,
	/// Where [`Row::set_from_with`] read the runs (`None`: set otherwise).
	source:   Option<Source>,
	/// How the row reorders its runs, when last set.
	mode:     RowMode,
	/// The runs shaped at the current metrics (one per run).
	shaped:   Option<Vec<Shaped>>,
	/// A shaped prompt bar's block backgrounds, drawn under its runs in
	/// place of their cells' backgrounds.
	plates:   Plates,
}

/// Where a grid row's runs are read from: a per-row content stamp
/// ([`stencil_term::Screen::row_stamp`]) and the absolute line number. Equal
/// sources read equal runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
	/// The per-row content stamp.
	pub stamp: u64,
	/// The absolute line number.
	pub abs:   u64,
}

/// How a row shows right-to-left text when set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowMode {
	/// Whether the row reorders its runs into reading order.
	pub reorder:     bool,
	/// The shell input line's start column, whose prompt reads left to
	/// right (`None`: no input line).
	pub input_start: Option<u16>,
}

impl Default for RowMode {
	fn default() -> Self {
		Self { reorder: true, input_start: None }
	}
}

impl Row {
	/// Shows nothing (a surface anchor or a row outside the content); false
	/// when it already showed nothing.
	pub fn clear(&mut self) -> bool {
		self.source = None;
		self.mode = RowMode::default();
		if self.runs.as_ref().is_some_and(Vec::is_empty) && self.plates.strips.is_empty() {
			return false;
		}
		self.plates = Plates::default();
		self.runs = Some(Vec::new());
		self.bidi = None;
		self.shaped = None;
		true
	}

	/// [`Row::set_with`] with the runs `read` returns, called only when
	/// `source` is not where the runs shown were read or `mode` changed: false
	/// when they are unchanged.
	pub fn set_from_with(
		&mut self,
		source: Source,
		mode: RowMode,
		fixed: &[bool],
		read: impl FnOnce() -> Vec<Run>,
	) -> bool {
		if self.source == Some(source) && self.mode == mode {
			return false;
		}
		let changed = self.set_with(read(), mode, fixed);
		self.source = Some(source);
		changed
	}

	/// A shaped prompt bar: `runs` (its text, in pens with their blocks'
	/// backgrounds) over `plates`; false when both are unchanged.
	pub fn set_shaped(&mut self, runs: Vec<Run>, plates: Plates) -> bool {
		let moved = self.plates != plates;
		let force = self.plates.strips.is_empty() != plates.strips.is_empty();
		self.plates = plates;
		self.set_runs_with(runs, RowMode::default(), &[], force) | moved
	}

	/// Shows `runs`, dropping the shaping; false when they are unchanged.
	pub fn set(&mut self, runs: Vec<Run>) -> bool {
		let moved = !self.plates.strips.is_empty();
		let force = moved;
		self.plates = Plates::default();
		self.set_runs_with(runs, RowMode::default(), &[], force) | moved
	}

	/// [`Row::set`] with `mode` and the columns marked in `fixed` (OSC 66
	/// continuation columns).
	pub fn set_with(&mut self, runs: Vec<Run>, mode: RowMode, fixed: &[bool]) -> bool {
		let moved = !self.plates.strips.is_empty();
		let force = moved;
		self.plates = Plates::default();
		self.set_runs_with(runs, mode, fixed, force) | moved
	}

	/// The runs in logical order, as they were set.
	pub fn logical_runs(&self) -> Option<&[Run]> {
		match &self.bidi {
			Some(bidi) => Some(&bidi.runs),
			None => self.runs.as_deref(),
		}
	}

	/// The column logical column `col` is drawn at.
	pub fn shown(&self, col: u16) -> u16 {
		self.bidi.as_ref().map_or(col, |bidi| bidi.shown(col))
	}

	/// The stretches of columns (first, count) the `cols` from logical column
	/// `col` on are drawn at, left to right: several where text of the other
	/// direction lies between them.
	pub fn spans(&self, col: u16, cols: u16) -> Vec<(u16, u16)> {
		match &self.bidi {
			Some(bidi) => bidi.spans(col, cols),
			None => vec![(col, cols)],
		}
	}

	/// Whether the text drawn at column `col` reads right to left.
	pub fn reads_rtl(&self, col: u16) -> bool {
		let (Some(bidi), Some(runs)) = (&self.bidi, &self.runs) else {
			return false;
		};
		bidi.reads_rtl(runs, col)
	}

	/// Whether the ink at column `col` is a word's rather than its cell's
	/// alone ([`in_word`]); so is all right-to-left text, whose letters take
	/// their joined forms from the ones beside them.
	pub fn in_word(&self, col: u16) -> bool {
		self.reads_rtl(col) || self.runs.as_deref().is_some_and(|runs| in_word(runs, col))
	}

	/// The logical column drawn at column `col`.
	pub fn logical(&self, col: u16) -> u16 {
		self.bidi.as_ref().map_or(col, |bidi| bidi.logical(col))
	}

	/// The drawn column of insertion boundary `col` within a composition
	/// starting at logical column `start`: the leading edge of an RTL cell
	/// before it, otherwise the trailing edge of the previous cell (or the
	/// first cell when at `start`).
	pub fn caret(&self, start: u16, col: u16) -> u16 {
		if self.bidi.is_none() {
			return col;
		}
		let width = |at: u16| {
			self
				.logical_runs()
				.and_then(|runs| run_at(runs, at))
				.and_then(char_cols)
				.unwrap_or(1)
		};
		if col <= start {
			let shown = self.shown(start);
			if self.reads_rtl(shown) {
				shown.saturating_add(width(start))
			} else {
				shown
			}
		} else {
			let prev = col - 1;
			let shown = self.shown(prev);
			if self.reads_rtl(shown) {
				shown
			} else {
				// `prev` is its cell's last column.
				shown.saturating_add(1)
			}
		}
	}

	/// The shaped prompt bar's plates it draws (none on other rows).
	#[cfg(test)]
	pub const fn plates(&self) -> &Plates {
		&self.plates
	}

	/// [`Row::set`] keeping the plates; `force` re-decides what it shows even
	/// when its logical runs are unchanged (plates appeared or went away).
	fn set_runs_with(
		&mut self,
		mut runs: Vec<Run>,
		mode: RowMode,
		fixed: &[bool],
		force: bool,
	) -> bool {
		self.source = None;
		for run in &mut runs {
			if run.text.contains(PLACEHOLDER_CHAR) {
				blank_placeholders(run);
			}
		}
		let same = self.logical_runs() == Some(runs.as_slice()) && self.mode == mode;
		if same && !force {
			return false;
		}
		// A shaped bar's blocks stay under its text.
		let (runs, bidi) = if self.plates.strips.is_empty() && mode.reorder {
			if fixed.is_empty() && mode.input_start.is_none() {
				bidi::reorder(runs)
			} else {
				bidi::reorder_with(runs, fixed, mode.input_start)
			}
		} else {
			(runs, None)
		};
		self.mode = mode;
		(self.runs, self.bidi) = (Some(runs), bidi);
		self.shaped = None;
		true
	}
}

impl Frame {
	/// Brings the faces up to date with `style`, the painted element's, and
	/// with the fonts' `cascade` generation, dropping every row's shaping
	/// when either changed: a mini terminal never fits, so its rows learn of
	/// style changes only here, including when a newly registered face can
	/// draw characters previously rendered as boxes.
	fn sync_faces(&mut self, style: &ComputedStyle, cascade: u64) {
		let recascaded = std::mem::replace(&mut self.cascade, cascade) != cascade;
		if self.faces.sync(style) || recascaded {
			for row in &mut self.rows {
				row.shaped = None;
			}
		}
	}

	/// Forgets every row's runs and shaping (new metrics or colors).
	pub fn invalidate(&mut self) {
		for row in &mut self.rows {
			*row = Row::default();
		}
	}

	/// Moves the rows read from screen state `version` to where display
	/// offset `offset` shows their range rows (row `r` shows range row
	/// `r - offset`), so a view scrolled over an unchanged screen keeps
	/// their runs and shaping; true when rows moved.
	pub fn align(&mut self, top_abs: u64, stamp_at: impl Fn(u16) -> u64) -> bool {
		let n = self.rows.len();
		let found = self.rows.iter().enumerate().find_map(|(at, row)| {
			row.source
				.filter(|s| s.abs >= top_abs && s.abs - top_abs < n as u64)
				.and_then(|s| {
					let within = s.abs - top_abs;
					(stamp_at(within as u16) == s.stamp).then_some((at, within))
				})
		});
		let Some((at, within)) = found else {
			return false;
		};
		let shift = within as i64 - at as i64;
		if shift == 0 || shift.abs() >= n as i64 {
			return false;
		}
		let by = usize::try_from(shift.unsigned_abs()).unwrap_or(0);
		if shift > 0 {
			self.rows.rotate_right(by);
		} else {
			self.rows.rotate_left(by);
		}
		true
	}
}

impl Painted for Frame {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let window_y = cx.content.raw().y;
		paint(self, cx, window_y);
	}

	/// Rows (unclipped without [`Frame::clip_h`]) and kitty pictures may lie
	/// past the element's box: never culled.
	fn ink(
		&self,
		_: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		None
	}
}

/// Key of a grid's cells among its element's retained recordings.
const CELLS_KEY: u64 = 0;

/// Paints `frame`, clipped to its viewport ([`Frame::clip_h`]), through a
/// recording ([`PaintCx::retained`]) kept while the element repaints for
/// nothing of its own ([`PaintCx::generation`]: its owner marks it when the
/// rows change, and restyles, resizes and font changes mark it): builds
/// that repaint around the grid (a cursor blink, a glide) reuse it. A
/// selection washed by its height in the window ([`Inks::sel_grad`])
/// records again where the rows move in it. Unclipped frames paint inline.
pub fn paint_retained(frame: &mut Frame, cx: &mut PaintCx<'_>) {
	let window_y = cx.content.raw().y;
	let Some(h) = frame.clip_h else {
		return paint(frame, cx, window_y);
	};
	frame.inks.sync(cx.style);
	let washed = frame.inks.sel_grad.is_some();
	let version = stencil_hash::hash((
		cx.generation(),
		washed.then(|| (window_y.to_bits(), cx.doc.viewport.h.to_bits())),
	));
	let content = cx.content.raw();
	let bounds = gfx::Rect::new(content.x, content.y, content.w, h);
	cx.retained(CELLS_KEY, version, stencil_ui::PxRect::new(bounds), |cx| {
		paint(frame, cx, window_y)
	});
}

/// Paints `frame` into the content box of `cx`, whose top lies at
/// `window_y` in the scene (where the selection's wash is taken from; the
/// content box's own top unless recorded on its own).
fn paint(frame: &mut Frame, cx: &mut PaintCx<'_>, window_y: f32) {
	let _span = tracing::trace_span!("grid_paint").entered();
	let Some(m) = frame.metrics else {
		return;
	};
	frame.inks.sync(cx.style);
	frame.sync_faces(cx.style, cx.fonts.cascade_generation());
	let style = cx.style;
	// The cell font's text style, built only when a row is shaped or a run
	// underlined.
	let cell = OnceCell::new();
	let base = || {
		cell.get_or_init(|| {
			let mut base = text_style(style);
			base.size = f32::from(m.font);
			base.line_height = LineHeight::Px(m.h);
			base.letter_spacing = 0.0;
			base
		})
	};
	let smoothing = font_smoothing(style);
	let snapping = text_snap(style);
	let (ox, oy) = (cx.content.raw().x, cx.content.raw().y);
	if let Some(h) = frame.clip_h {
		cx.scene.push_clip(
			gfx::Rect::new(cx.content.raw().x, cx.content.raw().y, cx.content.raw().w, h),
			gfx::Radii::ZERO,
		);
	}
	let scale = cx.scale;
	let snap = |v: f32| (v * scale).round() / scale;
	// The runs are in drawn order already: only those marked right to left
	// are laid out that way.
	let para = ParagraphStyle {
		white_space: WhiteSpace::Pre,
		direction: text::Direction::LtrOverride,
		..ParagraphStyle::default()
	};
	let Frame {
		rows,
		tops: frame_tops,
		palette,
		bold_bright,
		blink_off,
		inks,
		faces,
		scratch: Scratch { looks, starts, under },
		hit,
		links,
		pictures,
		composed,
		gaps,
		extra_cursors,
		extra_colors,
		cursor_colors,
		..
	} = frame;
	let origin = Vec2::new(ox, oy);
	draw_pictures(cx, pictures, Layer::UnderCells, origin);
	// The current match's stretches on the row it is on.
	let hit = hit.map(|(r, col, cols)| {
		let row = usize::from(r);
		let spans = rows
			.get(row)
			.map_or_else(|| vec![(col, cols)], |row| row.spans(col, cols));
		(row, spans)
	});
	let hits = |r: usize| match &hit {
		Some((row, spans)) if *row == r => spans.as_slice(),
		_ => &[],
	};
	let grid_bg = inks.tone(crate::look::Tone::Bg).to_rgba8().rgb();
	let window_h = cx.doc.viewport.h.max(1.0);
	#[expect(clippy::cast_precision_loss, reason = "row index of a visible grid")]
	let row_down = |r: usize| frame_tops.get(r).copied().unwrap_or(r as f32 * m.h);
	let var = |name: &str, or: f32| {
		style
			.var(name)
			.and_then(|v| v.trim().parse::<f32>().ok())
			.map_or(or, |v| v.clamp(0.0, 1.0))
	};
	// How much of its colors a row's prompt bar keeps.
	let kept = |plates: &Plates| {
		if plates.past && !plates.strips.is_empty() {
			var("--tv-pb-past", PAST_MIX)
		} else {
			1.0
		}
	};
	// Draws what lies behind row `r`'s text.
	let backs = |cx: &mut PaintCx<'_>, r: usize, runs: &[Run], looks: &[Look], plates: &Plates| {
		let below = row_down(r);
		let top = oy + below;
		let keep = kept(plates);
		if *composed == Some(r) {
			let bg = gfx::Paint::Solid(inks.tone(crate::look::Tone::Bg));
			for run in runs {
				let (x0, x1) = (
					snap(ox + f32::from(run.col) * m.w),
					snap(ox + f32::from(run.col + run.cols) * m.w),
				);
				let (y0, y1) = (snap(top), snap(top + m.h));
				cx.scene
					.fill(gfx::Rect::new(x0, y0, x1 - x0, y1 - y0), gfx::Radii::ZERO, &bg);
			}
		}
		if !plates.strips.is_empty() {
			let mix = var("--tv-pb-rule", RULE_MIX);
			let bg = inks.tone(Tone::Bg);
			let color =
				|c: stencil_term::Color| shape::mix(bg, inks.tone(Tone::of(c, false, palette)), keep);
			let at = shape::Cells { x: ox, top, w: m.w, h: m.h, scale };
			for strip in &plates.strips {
				shape::draw(cx, plates.form, strip, at, mix, &color);
			}
		}
		for (run, look) in runs.iter().zip(looks) {
			let Some(back) = look.back else {
				continue;
			};
			// A shaped bar's blocks are its runs' backgrounds.
			if plates.strips.iter().any(|strip| strip.covers(run.col)) {
				continue;
			}
			// Edges on device pixels: neighboring fills meet without a seam.
			let (x0, x1) =
				(snap(ox + f32::from(run.col) * m.w), snap(ox + f32::from(run.col + run.cols) * m.w));
			// A selection fills line boxes contiguously, as macOS does: it
			// reaches down to the next row's top across the few pixels a
			// row's placement leaves (never across a prompt bar's gap).
			let height = run
				.multicell
				.map_or(m.h, |b| f32::from(b.cells_high()) * m.h);
			let bottom = match back {
				Back::Selected if run.multicell.is_none() => frame_tops
					.get(r + 1)
					.map(|&next| oy + next)
					.filter(|&next| next > top + m.h && next <= top + m.h + 3.0)
					.unwrap_or(top + m.h),
				_ => top + height,
			};
			let (y0, y1) = (snap(top), snap(bottom));
			let rect = gfx::Rect::new(x0, y0, x1 - x0, y1 - y0);
			let radii = match back {
				Back::Mark(_) => gfx::Radii::all(MARK_RADIUS),
				_ => gfx::Radii::ZERO,
			};
			let fill = match (back, inks.sel_grad) {
				(Back::Selected, Some((a, b))) => {
					let t = f64::from((window_y + below + height * 0.5) / window_h);
					Rgba::from(selection_tint(a, b, t, grid_bg))
				},
				_ => inks.back(back),
			};
			cx.scene.fill(rect, radii, &gfx::Paint::Solid(fill));
		}
		for &(col, cols) in hits(r) {
			let rect = gfx::Rect::new(ox + f32::from(col) * m.w, top, f32::from(cols) * m.w, m.h);
			cx.scene
				.fill(rect, gfx::Radii::all(MARK_RADIUS), &gfx::Paint::Solid(inks.hit));
			for run in runs {
				let (s, e) = (run.col.max(col), (run.col + run.cols).min(col + cols));
				if let Some(b) = run.multicell.filter(|b| s < e && b.cells_high() > 1) {
					let h = f32::from(b.cells_high()) * m.h;
					let r = gfx::Rect::new(ox + f32::from(s) * m.w, top, f32::from(e - s) * m.w, h);
					cx.scene
						.fill(r, gfx::Radii::all(MARK_RADIUS), &gfx::Paint::Solid(inks.hit));
				}
			}
		}
	};
	let bold_bright = *bold_bright;
	let look_up = |looks: &mut Vec<Look>, runs: &[Run]| {
		looks.clear();
		looks.extend(runs.iter().map(|run| look(run, palette, bold_bright)));
	};
	// Pictures between the backgrounds and the text need every row's
	// background down before them; without one a row draws in one go. So does
	// the composition always: its background hides the text and pictures under
	// it.
	let layered = pictures.iter().any(|p| p.layer == Layer::UnderText);
	if layered {
		for (r, row) in rows.iter().enumerate() {
			if *composed == Some(r) {
				continue;
			}
			if let Some(runs) = &row.runs {
				look_up(looks, runs);
				backs(cx, r, runs, looks, &row.plates);
			}
		}
		draw_pictures(cx, pictures, Layer::UnderText, origin);
	}
	for (r, row) in rows.iter_mut().enumerate() {
		let Some(runs) = &row.runs else {
			continue;
		};
		let bidi = row.bidi.as_ref();
		let top = oy + row_down(r);
		let plates = &row.plates;
		let keep = kept(plates);
		look_up(looks, runs);
		if !layered || *composed == Some(r) {
			backs(cx, r, runs, looks, plates);
		}
		let run_style = |attrs, multicell: Option<Multicell>| {
			let mut s = faces.style(base(), attrs);
			if let Some(k) = multicell.map(multicell_scale) {
				s.size *= k;
				s.line_height = LineHeight::Px(m.h * k);
			}
			s
		};
		let rtl = |i: usize| bidi.is_some_and(|bidi| bidi.rtl[i]);
		let spans = |col, cols| bidi.map_or_else(|| vec![(col, cols)], |bidi| bidi.spans(col, cols));
		let shapes = row.shaped.get_or_insert_with(|| {
			looks
				.iter()
				.enumerate()
				.map(|(i, look)| {
					let whole = Whole::new(runs, i, bidi);
					let style = run_style(look.attrs, whole.run.multicell);
					let item = InlineItem::Text { text: whole.run.text.clone(), style, span: 0 };
					let mut para = para.clone();
					if rtl(i) {
						para.direction = text::Direction::Rtl;
					}
					let laid = text::layout(cx.fonts, &[item], None, &para);
					// Ink a device pixel over its cell keeps its size, italic
					// ink up to half a cell (its slant), as kitty keeps them.
					let tolerance = if faces.drawn(look.attrs).contains(Attrs::ITALIC)
						&& whole.run.multicell.is_none()
					{
						m.w * 0.5
					} else {
						1.0 / scale
					};
					Shaped::new(whole, rtl(i), laid, cx.fonts, m, tolerance, starts)
				})
				.collect()
		});
		for ((run, look), shaped) in runs.iter().zip(&*looks).zip(shapes.iter_mut()) {
			let Some(line) = shaped.para.lines.first() else {
				continue;
			};
			let left = ox + f32::from(run.col) * m.w;
			let from = shaped.left(ox, m);
			let baseline = snap(top + line.baseline);
			let mut fg = inks.tone(look.fg);
			// A past bar's block text: its full ink, clamped to read on the
			// faded block (never faded toward the background itself).
			let past_block = match look.back {
				Some(Back::Tone(tone))
					if keep < 1.0 && plates.strips.iter().any(|s| s.covers(run.col)) =>
				{
					Some(
						shape::mix(inks.tone(Tone::Bg), inks.tone(tone), keep)
							.to_rgba8()
							.rgb(),
					)
				},
				_ => None,
			};
			if let Some(block) = past_block {
				let fixed = fg.to_rgba8().rgb().with_contrast(block, PAST_CONTRAST);
				fg = Rgba::from(fixed);
			}
			if look.attrs.contains(Attrs::DIM) && past_block.is_none() {
				fg = fg.fade(DIM);
			}
			// The find's current match is a solid yellow plate: its text
			// reads in dark ink in both themes, as Apple's find indicator.
			// (Marks split runs at a match's edges, so a run is in or out.)
			let own = fg;
			if hits(r)
				.iter()
				.any(|&(c, n)| run.col >= c && run.col + run.cols <= c + n)
			{
				fg = Rgba::from(HIT_INK);
			}
			let hidden =
				look.attrs.contains(Attrs::HIDDEN) || (*blink_off && look.attrs.contains(Attrs::BLINK));
			if !hidden {
				let mask = GlyphMask::new(smoothing, fg.to_rgba8().rgb());
				for stroke in &shaped.strokes {
					let rect = gfx::Rect::new(from + stroke.x, top, stroke.w, m.h);
					stroke.sprite.draw(cx, rect, scale, fg);
				}
				shaped.place(cx.fonts, (from, baseline), mask, snapping, scale);
				let clip = run.multicell;
				if let Some(b) = clip {
					let box_rect = gfx::Rect::new(
						left,
						top,
						f32::from(run.cols) * m.w,
						f32::from(b.cells_high()) * m.h,
					);
					cx.scene.push_clip(box_rect, gfx::Radii::ZERO);
				}
				let found = hits(r);
				if !found.is_empty() && run.text.contains(joins) {
					// Letters that join may lie across the match's edges: dark on
					// its plate only.
					let x = |col: u16| snap(ox + f32::from(col) * m.w);
					let end = runs.last().map_or_default(|last| last.col + last.cols);
					let block_h = run
						.multicell
						.map_or(m.h, |b| f32::from(b.cells_high()) * m.h);
					let mut part = |from: f32, to: f32, ink: Rgba| {
						let part = gfx::Rect::new(from, top - m.h, to - from, block_h + m.h * 2.0);
						cx.scene.push_clip(part, gfx::Radii::ZERO);
						cx.scene.glyphs(&shaped.glyphs, &gfx::Paint::Solid(ink));
						cx.scene.pop_clip();
					};
					let mut at = ox - m.w;
					for &(col, cols) in found {
						part(at, x(col), own);
						at = x(col + cols);
						part(x(col), at, Rgba::from(HIT_INK));
					}
					part(at, x(end + 1), own);
				} else {
					cx.scene.glyphs(&shaped.glyphs, &gfx::Paint::Solid(fg));
				}
				if clip.is_some() {
					cx.scene.pop_clip();
				}
			}
			let strike = look.attrs.contains(Attrs::STRIKE);
			if look.underline == Underline::None && !strike {
				continue;
			}
			// The face the glyphs use; a style without families of its own
			// keeps the upright face's metrics.
			let mut style = run_style(look.attrs, run.multicell);
			if faces.named(look.attrs).is_none() {
				style.italic = false;
			}
			let metrics = cx.fonts.metrics(&style);
			let t = snap(metrics.underline_thickness.max(1.0 / scale)).max(1.0 / scale);
			let width = f32::from(run.cols) * m.w;
			if strike && !hidden {
				let y = snap(baseline - metrics.x_height * 0.5 - t * 0.5);
				cx.scene.fill(
					gfx::Rect::new(left, y, width, t),
					gfx::Radii::ZERO,
					&gfx::Paint::Solid(fg),
				);
			}
			let color = look.ul_color.map_or(fg, |tone| inks.tone(tone));
			let y = snap(baseline + metrics.underline_offset);
			// A straight or double underline skips descenders (CSS skip-ink
			// `auto`): cut around each glyph's ink in the lines' band, one
			// line thickness clear of it, at the glyphs' pinned places.
			let lines: &[f32] = match look.underline {
				Underline::Straight => &[0.0],
				Underline::Double => &[0.0, 2.0],
				_ => &[],
			};
			if !lines.is_empty() && !hidden && !shaped.para.lines.is_empty() {
				gaps.clear();
				let reach = lines.last().copied().unwrap_or(0.0).mul_add(t, t);
				ink_gaps(cx.fonts, shaped, from, (y - baseline, y + reach - baseline), t, gaps);
				let paint = gfx::Paint::Solid(color);
				for &k in lines {
					skip_ink_line(cx, (left, left + width), k.mul_add(t, y), t, gaps, &paint);
				}
				continue;
			}
			underline(cx, look.underline, left, y, width, t, color);
		}
		// The host's link underlines on this row (a ⌘-hovered path), in
		// `--tv-link`, skipping descenders as the DOM's `skip-ink: auto`.
		let linked = links
			.iter()
			.filter(|l| usize::from(l.0) == r)
			.flat_map(|&(_, col, cols)| spans(col, cols));
		for (col, cols) in linked {
			for (run, shaped) in runs.iter().zip(shapes.iter()) {
				let (s, e) = (run.col.max(col), (run.col + run.cols).min(col + cols));
				if s >= e {
					continue;
				}
				let Some(line) = shaped.para.lines.first() else {
					continue;
				};
				let metrics = cx.fonts.metrics(&run_style(Attrs::EMPTY, run.multicell));
				let t = snap(metrics.underline_thickness.max(1.0 / scale)).max(1.0 / scale);
				let baseline = snap(top + line.baseline);
				let y = snap(baseline + metrics.underline_offset);
				let (x0, x1) = (ox + f32::from(s) * m.w, ox + f32::from(e) * m.w);
				gaps.clear();
				ink_gaps(
					cx.fonts,
					shaped,
					shaped.left(ox, m),
					(y - baseline, y + t - baseline),
					t,
					gaps,
				);
				skip_ink_line(cx, (x0, x1), y, t, gaps, &gfx::Paint::Solid(inks.link));
			}
		}
		// The extra cursors on this row, over its cells; a covering one shows
		// the character under it in its ink, as the cursor does.
		for &(_, col, shape) in extra_cursors.iter().filter(|c| usize::from(c.0) == r) {
			let col = bidi.map_or(col, |bidi| bidi.shown(col));
			let under_cursor = runs
				.iter()
				.zip(&*looks)
				.zip(shapes.iter())
				.find(|((run, _), _)| run.col <= col && col < run.col + run.cols);
			// Reverse video takes the cell's own colors.
			let (cell_fg, cell_bg) = under_cursor.map_or_else(
				|| (inks.tone(Tone::Fg), inks.tone(Tone::Bg)),
				|((_, look), _)| {
					(
						inks.tone(look.fg),
						look
							.back
							.map_or_else(|| inks.tone(Tone::Bg), |b| inks.back(b)),
					)
				},
			);
			let resolve = |color: ExtraCursorColor, own: Rgba, special: Rgba| match color {
				ExtraCursorColor::None => own,
				ExtraCursorColor::Special => special,
				ExtraCursorColor::Rgb(rgb) => Rgba::from(rgb),
				ExtraCursorColor::Indexed(i) => inks.tone(Tone::of(Color::Indexed(i), true, palette)),
			};
			let [fill, ink] =
				cursor_tones(*cursor_colors, || cell_tones(runs, col, palette, bold_bright));
			let own = |tone: Option<Tone>, theme| tone.map_or(theme, |tone| inks.tone(tone));
			let fill = resolve(extra_colors[1], own(fill, inks.cursor), cell_fg);
			let ink = resolve(extra_colors[0], own(ink, inks.cursor_ink), cell_bg);
			let x0 = ox + f32::from(col) * m.w;
			let (y0, y1) = (snap(top), snap(top + m.h));
			let cell = gfx::Rect::new(snap(x0), y0, snap(x0 + m.w) - snap(x0), y1 - y0);
			let rect = shape.of(cell, THIN);
			cx.scene
				.fill(rect, shape.radii(rect), &gfx::Paint::Solid(fill));
			// A joined word or sized block: recolor only the ink inside the
			// cursor.
			if shape.covers()
				&& (under_cursor.is_some_and(|((run, _), _)| sized_ink(run))
					|| bidi.is_some_and(|bidi| bidi.reads_rtl(runs, col))
					|| in_word(runs, col))
			{
				cx.scene.push_clip(rect, shape.radii(rect));
				for shaped in shapes.iter().filter(|shaped| shaped.reaches(col)) {
					cx.scene.glyphs(&shaped.glyphs, &gfx::Paint::Solid(ink));
				}
				cx.scene.pop_clip();
				continue;
			}
			let Some((_, shaped)) = under_cursor.filter(|_| shape.covers()) else {
				continue;
			};
			let left = shaped.left(ox, m);
			// A glyph belongs to the cell its pen starts nearest to.
			let within = (x0 - m.w * 0.5)..(x0 + m.w * 0.5);
			under.clear();
			under.extend(shaped.glyphs.iter().filter(|g| within.contains(&g.x)));
			cx.scene.glyphs(under.as_slice(), &gfx::Paint::Solid(ink));
			for stroke in shaped
				.strokes
				.iter()
				.filter(|s| within.contains(&(left + s.x)))
			{
				let rect = gfx::Rect::new(left + stroke.x, top, stroke.w, m.h);
				stroke.sprite.draw(cx, rect, scale, ink);
			}
		}
	}
	draw_pictures(cx, pictures, Layer::OverText, origin);
	if frame.clip_h.is_some() {
		cx.scene.pop_clip();
	}
}

/// Adds to `gaps` the x-extents (px) of `shaped`'s glyph ink, drawn from
/// `left`, inside the band `band` (px below the baseline, top and bottom),
/// each widened by `clearance` on both sides: where an underline through the
/// band breaks (CSS `text-decoration-skip-ink: auto`).
fn ink_gaps(
	fonts: &mut text::FontSystem,
	shaped: &Shaped,
	left: f32,
	band: (f32, f32),
	clearance: f32,
	gaps: &mut Vec<(f32, f32)>,
) {
	let Some(line) = shaped.para.lines.first() else {
		return;
	};
	let mut shift = shaped.shifts.iter().copied();
	let mut fitted = shaped.sizes.iter().copied();
	for grun in &line.runs {
		for g in &grun.glyphs {
			let pen = left + g.x + shift.next().unwrap_or(0.0);
			let fitted = fitted.next().unwrap_or(1.0);
			let (size, y) = (grun.size * fitted, g.y * fitted);
			if size <= 0.0 {
				continue;
			}
			let (top, bottom) = ((band.0 - y) / size, (band.1 - y) / size);
			if let Some((l, r)) = fonts.ink_across(grun.font, g.glyph, top, bottom) {
				gaps.push((pen + l * size - clearance, pen + r * size + clearance));
			}
		}
	}
}

/// Fills a `t` px line at `y` across `span` (x from, to) except where
/// `gaps` cut it ([`ink_gaps`]; sorted here).
fn skip_ink_line(
	cx: &mut PaintCx<'_>,
	span: (f32, f32),
	y: f32,
	t: f32,
	gaps: &mut [(f32, f32)],
	paint: &gfx::Paint,
) {
	gaps.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
	let (mut x, end) = span;
	for &(a, b) in &*gaps {
		if a > x {
			let to = a.min(end);
			if to > x {
				cx.scene
					.fill(gfx::Rect::new(x, y, to - x, t), gfx::Radii::ZERO, paint);
			}
		}
		x = x.max(b);
	}
	if end > x {
		cx.scene
			.fill(gfx::Rect::new(x, y, end - x, t), gfx::Radii::ZERO, paint);
	}
}

/// A run as it is shaped. A word whose letters join ([`joins`]) keeps its
/// shape, size and place whatever splits it into runs (a color, a search mark,
/// a selection dragged across it): each shapes all of it and draws its own
/// letters. One of more than [`LONGEST`] columns stays split.
struct Whole<'a> {
	/// The run, with the rest of the words its edges cut.
	run:   Cow<'a, Run>,
	/// The run's own part of the text (bytes).
	own:   Range<usize>,
	/// Blank columns after it, room for the ink of its last cell.
	after: u16,
}

impl<'a> Whole<'a> {
	/// Run `i` of a row's `runs`.
	fn new(runs: &'a [Run], i: usize, bidi: Option<&Bidi>) -> Self {
		let run = &runs[i];
		let end = run.col + run.cols;
		let (mut from, mut to) = (run.col, end);
		// Up to the next run (one more when that starts with a space); the
		// row's blank rest after the last.
		let mut after = if run.multicell.is_some() {
			0
		} else {
			runs
				.get(i + 1)
				.map_or(1, |next| next.col.saturating_sub(end) + u16::from(next.text.starts_with(' ')))
		};
		if run.multicell.is_none() && run.text.contains(joins) {
			// One the program gave two columns (OSC 66) stands alone.
			let letter =
				|col: u16| matches!(cell_text(runs, col), (text, 1) if text.starts_with(joins));
			// A word ends where its background does: ink made to show on one
			// may not on the other.
			let back = |run: Option<&Run>| {
				let pen = run.map_or_default(|run| run.pen);
				let inverse = pen.attrs.contains(Attrs::INVERSE);
				(inverse, if inverse { pen.fg } else { pen.bg })
			};
			let alike = |col: u16| back(run_at(runs, col)) == back(Some(run));
			// Where the word with the letter at `col` starts and ends.
			let word = |col: u16| {
				let (mut from, mut to) = (col, col + 1);
				while to - from <= LONGEST && letter(to) && alike(to) {
					to += 1;
				}
				while to - from <= LONGEST && from > 0 && letter(from - 1) && alike(from - 1) {
					from -= 1;
				}
				(letter(col) && to - from <= LONGEST).then_some((from, to))
			};
			from = word(from).map_or(from, |(start, _)| start);
			if letter(end - 1) {
				to = word(end - 1).map_or(end, |(_, stop)| stop);
				let blank = run_at(runs, to).is_none_or(|_| cell_text(runs, to).0 == " ");
				after = u16::from(blank && alike(to));
			}
		}
		// A right-to-left run split from its block (a change of color, a
		// selection, a mark) shapes with the whole block: its letters keep
		// their joined forms and the font's positioning, and it draws its own
		// cells.
		let rtl = bidi.is_some_and(|bidi| bidi.rtl.get(i).copied().unwrap_or(false));
		if rtl
			&& run.multicell.is_none()
			&& let Some(width) = char_cols(run)
		{
			let same = |j: usize| {
				bidi.is_some_and(|bidi| bidi.rtl.get(j).copied().unwrap_or(false))
					&& char_cols(&runs[j]) == Some(width)
			};
			let block =
				|start: usize, stop: usize| runs[stop - 1].col + runs[stop - 1].cols - runs[start].col;
			let mut start = i;
			let mut stop = i + 1;
			while start > 0
				&& same(start - 1)
				&& runs[start - 1].multicell.is_none()
				&& runs[start - 1].col + runs[start - 1].cols == runs[start].col
				&& block(start - 1, stop) <= LONGEST
			{
				start -= 1;
			}
			while stop < runs.len()
				&& same(stop)
				&& runs[stop].multicell.is_none()
				&& runs[stop - 1].col + runs[stop - 1].cols == runs[stop].col
				&& block(start, stop + 1) <= LONGEST
			{
				stop += 1;
			}
			if stop - start > 1 {
				let mut text = String::new();
				let mut clusters = Vec::new();
				let mut own = 0..0;
				let mut prev_lam = false;
				let mut starts = Vec::new();
				let mut edge = Vec::new();
				// `piece` puts a ZWJ on each side of a cut between cells that
				// join. Drop only that joiner where the block merges its two
				// sides back together; a program's own ZWJ stays. A joiner at
				// the block's outer edge (including a `LONGEST` cut) stays so
				// the shaper keeps the neighboring join.
				let mut prev_last = None;
				for j in (start..stop).rev() {
					let cur = &runs[j];
					cell_starts(cur, &mut starts);
					let count = starts.len();
					if j == i {
						own.start = text.len();
					}
					let first_piece = edge_cell(cur, &mut edge, true);
					let last_piece = edge_cell(cur, &mut edge, false);
					let first_joined =
						j + 1 < stop && prev_last.is_some_and(|prev| bidi::joins(prev, first_piece));
					let last_joined =
						j > start && bidi::joins(last_piece, edge_cell(&runs[j - 1], &mut edge, true));
					for (k, &from) in starts.iter().enumerate() {
						let to = starts.get(k + 1).copied().unwrap_or(cur.text.len());
						let mut cell = &cur.text[from..to];
						if k == 0 && first_joined {
							cell = cell.strip_prefix('\u{200d}').unwrap_or(cell);
						}
						if k + 1 == count && last_joined {
							cell = cell.strip_suffix('\u{200d}').unwrap_or(cell);
						}
						if prev_lam
							&& cell.starts_with(['ا', 'آ', 'أ', 'إ'])
							&& !text.ends_with('\u{200d}')
						{
							text.push('\u{200d}');
						}
						clusters.push(u32::try_from(text.len()).unwrap_or(u32::MAX));
						text.push_str(cell);
						prev_lam = cell.starts_with('ل');
					}
					prev_last = Some(last_piece);
					if j == i {
						own.end = text.len();
					}
				}
				let col = runs[start].col;
				let stop_col = runs[stop - 1].col + runs[stop - 1].cols;
				let run = bidi::remade(run, text, clusters, col, stop_col - col);
				return Self { run: Cow::Owned(run), own, after };
			}
		}
		if (from, to) == (run.col, end) {
			return Self { run: Cow::Borrowed(run), own: 0..run.text.len(), after };
		}
		let mut text = String::new();
		let mut clusters = Vec::new();
		let mut own = 0..0;
		for col in from..to {
			if col == run.col {
				own.start = text.len();
			}
			clusters.push(text.len() as u32);
			text.push_str(cell_text(runs, col).0);
			if col < end {
				own.end = text.len();
			}
		}
		let run = bidi::remade(run, text, clusters, from, to - from);
		Self { run: Cow::Owned(run), own, after }
	}
}

/// The text of the first or last character cell of `run`.
fn edge_cell<'a>(run: &'a Run, starts: &mut Vec<usize>, first: bool) -> &'a str {
	cell_starts(run, starts);
	if first {
		&run.text[..starts.get(1).copied().unwrap_or(run.text.len())]
	} else {
		&run.text[starts.last().copied().unwrap_or(0)..]
	}
}

/// Makes each word in `text` whose letters join ([`joins`]) a single cell as
/// wide as its columns, to be placed and sized as one: of the `starts` of
/// its cells only the first stays, the others move to its end.
fn join(text: &str, starts: &mut [usize]) {
	let joined = |at: usize| text[at..].starts_with(joins);
	let mut end = text.len();
	for i in (0..starts.len()).rev() {
		if i > 0 && joined(starts[i]) && joined(starts[i - 1]) {
			starts[i] = end;
		} else {
			end = starts[i];
		}
	}
}

/// Which cell of a run, counted from its left edge, each glyph starts in.
struct Slots<'a> {
	/// Where each cell starts in the run's text (byte offsets).
	starts: &'a [usize],
	rtl:    bool,
	/// The cell of the glyph before.
	last:   Option<usize>,
}

impl<'a> Slots<'a> {
	const fn new(starts: &'a [usize], rtl: bool) -> Self {
		Self { starts, rtl, last: None }
	}

	/// The slot starting at the glyph of `cluster`, the next in visual order;
	/// `None` while the one before goes on. A right-to-left run's first glyph
	/// is its last cell's, and a ligature reaches left to the cell after it.
	fn enter(&mut self, cluster: u32) -> Option<usize> {
		let cell = self
			.starts
			.partition_point(|&s| s <= cluster as usize)
			.saturating_sub(1);
		let last = self.last.replace(cell);
		(last != Some(cell)).then(|| {
			if self.rtl {
				self.starts.len() - last.unwrap_or(self.starts.len())
			} else {
				cell
			}
		})
	}
}

/// Fills `shifts` with how far each glyph of `line` (in order) moves from its
/// shaped x to sit on its run's character cells, `pitch` px wide, in
/// `slots`: a cell's glyphs start `inset` px
/// right of the cell's left edge whatever the shaper's advances, as far apart
/// as they are shaped at the cell's size (`sizes`, from [`fit`]). Without an
/// `inset` (wide characters) a cell's glyphs narrower than the cell are
/// centered in it (a fallback face's ideographs are often narrower than two
/// of the grid font's cells); wider ones keep to its left edge.
fn pin(
	line: &text::Line,
	mut slots: Slots<'_>,
	sizes: &[f32],
	pitch: f32,
	inset: Option<f32>,
	shifts: &mut Vec<f32>,
) {
	shifts.clear();
	// Moves the glyphs from `first` on, those of `cell` whose first glyph
	// is shaped at `x` and whose advance ends at `end`.
	let settle = |shifts: &mut Vec<f32>, (cell, x, first): (usize, f32, usize), end: f32| {
		let natural = end - x;
		let inset = match inset {
			Some(inset) => inset,
			None if natural > 0.0 => ((pitch - natural) * 0.5).max(0.0),
			None => 0.0,
		};
		#[expect(clippy::cast_precision_loss, reason = "column in a visible row")]
		let at = cell as f32 * pitch + inset;
		for shift in &mut shifts[first..] {
			*shift += at - x;
		}
	};
	// The cell being placed, its first glyph's shaped x and that glyph's
	// index in `shifts`.
	let mut open: Option<(usize, f32, usize)> = None;
	for g in line.runs.iter().flat_map(|grun| &grun.glyphs) {
		if let Some(cell) = slots.enter(g.cluster) {
			if let Some(done) = open {
				settle(shifts, done, g.x);
			}
			open = Some((cell, g.x, shifts.len()));
		}
		let size = sizes.get(shifts.len()).copied().unwrap_or(1.0);
		shifts.push(open.map_or(0.0, |(_, x, _)| (g.x - x) * (size - 1.0)));
	}
	if let Some(done) = open {
		let end = line.runs.last().map_or(done.1, |grun| grun.x + grun.width);
		settle(shifts, done, end);
	}
}

/// The cells a run's glyphs [`fit`] in.
struct Room<'a> {
	/// The run's text.
	text:      &'a str,
	/// Where each cell starts in `text` (byte offsets), as [`pin`] takes them.
	starts:    &'a [usize],
	/// Whether the run reads right to left.
	rtl:       bool,
	/// The width (px) a cell's ink may take ([`Metrics::room`]).
	pitch:     f32,
	/// The width (px) of a cell's columns, which a word is sized by: what each
	/// letter took past its own would add up.
	columns:   f32,
	/// How much wider than its room a cell's ink may be and keep its size
	/// (px).
	tolerance: f32,
	/// Blank columns right after the run, before the row's next ink.
	after:     u16,
}

impl Room<'_> {
	/// Whether cell `cell` of the run (one past its last: the column after
	/// it) is blank, room an overflowing cell before it may draw into.
	fn blank(&self, cell: usize) -> bool {
		if self.rtl {
			return false;
		}
		match self.starts.get(cell) {
			Some(&from) => {
				let to = self
					.starts
					.get(cell + 1)
					.copied()
					.unwrap_or(self.text.len());
				self.text.get(from..to) == Some(" ")
			},
			None => self.after > 0,
		}
	}

	/// Whether cell `cell` of the run is a word whose letters [`join`].
	fn word(&self, cell: usize) -> bool {
		self
			.starts
			.get(cell)
			.is_some_and(|&at| self.text[at..].starts_with(joins))
	}
}

/// Fills `sizes` with the factor each glyph of `line` (in order) is rasterized
/// at so the ink of the cell it draws on fits its room ([`factor`]): 1, or
/// less for a cell whose ink is wider. The shaper's advances say nothing about
/// ink, so a face may draw a character wider than the cell it covers — a Nerd
/// Fonts icon at twice its advance over one cell — and it would draw over its
/// neighbours; shrinking it keeps the grid legible, as kitty's rescale does.
/// A cell's room is the cells its cluster covers (all of a ligature the shaper
/// merged into one glyph), and the cell after them when that one is blank:
/// the space Nerd Fonts' wide icons are made to spill into. A word whose
/// letters [`join`] takes half of that blank, so a gap still parts it from the
/// next ([`word_size`]).
fn fit(fonts: &mut text::FontSystem, line: &text::Line, room: &Room<'_>, sizes: &mut Vec<f32>) {
	sizes.clear();
	// Sizes the glyphs from `first` on, those of `cell` with `ink` px, up to
	// cell `next` (the next one with glyphs, or past the run).
	#[expect(clippy::cast_precision_loss, reason = "cells of a visible row")]
	let settle = |sizes: &mut Vec<f32>, (cell, ink, first): (usize, f32, usize), next: usize| {
		let cells = next.saturating_sub(cell).max(1) as f32;
		let blank = if room.blank(next) { 1.0 } else { 0.0 };
		sizes[first..].fill(if room.word(cell) {
			word_size(ink, (cells + blank * 0.5) * room.columns)
		} else {
			factor(ink, (cells + blank) * room.pitch, room.tolerance)
		});
	};
	// The cell being measured, its ink (px from the cell's pen, where `pin`
	// puts the cell's first glyph) and where its glyphs start in `sizes`,
	// and that pen.
	let mut open: Option<(usize, f32, usize)> = None;
	let mut slots = Slots::new(room.starts, room.rtl);
	let mut pen = 0.0f32;
	for grun in &line.runs {
		for g in &grun.glyphs {
			if let Some(cell) = slots.enter(g.cluster) {
				if let Some(done) = open {
					settle(sizes, done, cell);
				}
				open = Some((cell, 0.0, sizes.len()));
				pen = g.x;
			}
			// The glyph's ink, px from the cell's pen (`ink` measures in em).
			if let (Some(ink_box), Some((_, ink, _))) = (fonts.ink(grun.font, g.glyph), open.as_mut())
			{
				*ink = ink.max(g.x - pen + (ink_box.x + ink_box.w) * grun.size);
			}
			sizes.push(1.0);
		}
	}
	if let Some(done) = open {
		settle(sizes, done, room.starts.len());
	}
}

/// The factor `text`, one cell `pitch` px wide in `style`, is shrunk by to fit
/// that cell alone ([`fit`]), `None` when it fits as it is: what a covering
/// cursor, which draws the character under it as its own text, sets its font
/// size by.
pub fn cell_fit(
	fonts: &mut text::FontSystem,
	style: TextStyle,
	text: &str,
	pitch: f32,
	tolerance: f32,
) -> Option<f32> {
	let para = ParagraphStyle {
		white_space: WhiteSpace::Pre,
		direction: text::Direction::LtrOverride,
		..ParagraphStyle::default()
	};
	let item = InlineItem::Text { text: text.to_owned(), style, span: 0 };
	let laid = text::layout(fonts, &[item], None, &para);
	let room = Room { text, starts: &[0], rtl: false, pitch, columns: pitch, tolerance, after: 0 };
	let mut sizes = Vec::new();
	fit(fonts, laid.lines.first()?, &room, &mut sizes);
	sizes.first().copied().filter(|&f| f < 1.0)
}

fn multicell_frac(b: Multicell) -> Option<f32> {
	let (n, d) = b.subscale();
	(n > 0 && d > n).then(|| f32::from(n) / f32::from(d))
}

fn is_sized_multicell(b: Multicell, cell_w: Option<u16>) -> bool {
	b.scale() > 1 || multicell_frac(b).is_some() || cell_w.is_none()
}

/// A covering cursor needs the shaped ink of this block, not a cell glyph.
pub(super) fn sized_ink(run: &Run) -> bool {
	run.multicell
		.is_some_and(|b| is_sized_multicell(b, char_cols(run)))
}

fn multicell_scale(b: Multicell) -> f32 {
	f32::from(b.scale()) * multicell_frac(b).unwrap_or(1.0)
}

fn multicell_y(b: Multicell, row_h: f32) -> f32 {
	let slack = f32::from(b.cells_high()) * row_h * (1.0 - multicell_frac(b).unwrap_or(1.0));
	match b.valign() {
		1 => slack,
		2 => slack * 0.5,
		_ => 0.0,
	}
}

/// The size a cell's `ink` px is rasterized at to fit `pitch` px: 1 while the
/// ink fits, else the shrink that fits it. Ink within `tolerance` px of the
/// cell keeps its size: a glyph a device pixel past its advance reads better
/// as it is than a hair smaller.
fn factor(ink: f32, pitch: f32, tolerance: f32) -> f32 {
	if ink > pitch + tolerance {
		pitch / ink
	} else {
		1.0
	}
}

/// The size a word whose letters [`join`], `ink` px wide, is rasterized at to
/// fit `width` px.
fn word_size(ink: f32, width: f32) -> f32 {
	((width / ink).min(WORD) * WORD_STEPS).floor().max(1.0) / WORD_STEPS
}

/// The weight bold (SGR 1) text draws in over the grid's `regular` weight
/// (`--tv-weight`): 300 heavier, at least 700, at most 900.
fn bold(regular: f32) -> f32 {
	(regular + 300.0).clamp(700.0, 900.0)
}

/// Draws those of `pictures` on `layer` with the cells' origin at `origin`.
fn draw_pictures(cx: &mut PaintCx<'_>, pictures: &[Picture], layer: Layer, origin: Vec2) {
	for picture in pictures.iter().filter(|p| p.layer == layer) {
		let Some(image) = cx.image(picture.key) else {
			continue;
		};
		let clip = picture.clip;
		let rect = picture.rect;
		cx.scene
			.push_clip(clip.translate(origin.x, origin.y), gfx::Radii::ZERO);
		cx.scene.image(
			rect.translate(origin.x, origin.y),
			gfx::Radii::ZERO,
			image,
			1.0,
			gfx::Sampling::Linear,
		);
		cx.scene.pop_clip();
	}
}

/// Makes each kitty Unicode placeholder cell of `run` (the character and its
/// row, column and image diacritics) a blank: it shows a piece of an image
/// ([`crate::images`]), never a glyph.
fn blank_placeholders(run: &mut Run) {
	let mut starts = Vec::new();
	cell_starts(run, &mut starts);
	let mut text = String::with_capacity(run.text.len());
	let mut clusters = Vec::with_capacity(starts.len());
	for (i, &from) in starts.iter().enumerate() {
		let cell = &run.text[from..starts.get(i + 1).copied().unwrap_or(run.text.len())];
		clusters.push(text.len() as u32);
		if cell.starts_with(PLACEHOLDER_CHAR) {
			text.push(' ');
		} else {
			text.push_str(cell);
		}
	}
	if clusters.len() == text.chars().count() {
		clusters.clear();
	}
	run.text = text;
	run.clusters = clusters;
}

/// Draws an underline of `style` across `width` px from (`x`, `y`), `t` px
/// thick.
fn underline(
	cx: &mut PaintCx<'_>,
	style: Underline,
	x: f32,
	y: f32,
	width: f32,
	t: f32,
	color: Rgba,
) {
	let paint = gfx::Paint::Solid(color);
	let line = [gfx::Vec2::new(x, y + t * 0.5), gfx::Vec2::new(x + width, y + t * 0.5)];
	match style {
		Underline::None => {},
		Underline::Straight => {
			cx.scene
				.fill(gfx::Rect::new(x, y, width, t), gfx::Radii::ZERO, &paint);
		},
		Underline::Double => {
			cx.scene
				.fill(gfx::Rect::new(x, y, width, t), gfx::Radii::ZERO, &paint);
			cx.scene
				.fill(gfx::Rect::new(x, y + 2.0 * t, width, t), gfx::Radii::ZERO, &paint);
		},
		Underline::Curly => {
			let amp = 1.5 * t;
			let step = 2.0 * amp;
			#[expect(
				clippy::cast_possible_truncation,
				clippy::cast_sign_loss,
				reason = "a row's width in steps"
			)]
			let n = (width / step).ceil().max(1.0) as usize;
			#[expect(clippy::cast_precision_loss, reason = "a row's width in steps")]
			let points: Vec<gfx::Vec2> = (0..=n)
				.map(|i| {
					let px = (x + i as f32 * step).min(x + width);
					let py = if i.is_multiple_of(2) {
						y
					} else {
						y + 2.0 * amp
					};
					gfx::Vec2::new(px, py)
				})
				.collect();
			cx.scene.stroke(&points, t, &paint, None, false);
		},
		Underline::Dotted => {
			let dash = gfx::Dash { pattern: vec![t, t], offset: 0.0 };
			cx.scene.stroke(&line, t, &paint, Some(dash), false);
		},
		Underline::Dashed => {
			let dash = gfx::Dash { pattern: vec![3.0 * t, 2.0 * t], offset: 0.0 };
			cx.scene.stroke(&line, t, &paint, Some(dash), false);
		},
	}
}

#[cfg(test)]
mod tests {
	use stencil_term::Pen;
	use stencil_ui::text::{FontSystem, GlyphRun, Line, PlacedGlyph};

	use super::*;

	/// Where [`pin`] puts glyphs shaped at `(x, cluster)` in one glyph run
	/// ending at `end`, for cells starting at bytes `starts`, `pitch` wide.
	fn pinned(
		glyphs: &[(f32, u32)],
		end: f32,
		starts: &[usize],
		pitch: f32,
		inset: Option<f32>,
	) -> Vec<f32> {
		let glyphs: Vec<PlacedGlyph> = glyphs
			.iter()
			.map(|&(x, cluster)| PlacedGlyph { x, cluster, ..PlacedGlyph::default() })
			.collect();
		let mut line = Line::default();
		line
			.runs
			.push(GlyphRun { glyphs: glyphs.into(), width: end, ..GlyphRun::default() });
		let mut shifts = Vec::new();
		pin(&line, Slots::new(starts, false), &[], pitch, inset, &mut shifts);
		line.runs[0]
			.glyphs
			.iter()
			.zip(shifts)
			.map(|(g, shift)| g.x + shift)
			.collect()
	}

	#[test]
	fn placeholder_cells_become_one_blank_each() {
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("a\u{10eeee}\u{305}\u{305}\u{10eeee}\u{305}\u{30d}e\u{301}".as_bytes());
		let mut row = Row::default();
		row.set(screen.runs(0));
		let parts: Vec<(&str, u16, &[u32])> = row
			.runs
			.iter()
			.flatten()
			.map(|r| (r.text.as_str(), r.cols, r.clusters.as_slice()))
			.collect();
		assert_eq!(parts, [("a  e\u{301}", 4, &[0, 1, 2, 3][..])]);
	}

	#[test]
	fn wide_glyphs_sit_centered_on_their_cells() {
		// `그리고` in a fallback face 13 px a character, on 8 px cells: each
		// starts its own two cells, centered, rather than drifting left.
		assert_eq!(pinned(&[(0.0, 0), (13.0, 3), (26.0, 6)], 39.0, &[0, 3, 6], 16.0, None), [
			1.5, 17.5, 33.5
		]);
		// Decomposed `가나`: a cell's jamo move together, wherever the
		// shaper put the cluster boundaries.
		assert_eq!(pinned(&[(0.0, 0), (6.5, 3), (13.0, 6), (19.5, 9)], 26.0, &[0, 6], 16.0, None), [
			1.5, 8.0, 17.5, 24.0
		]);
		// Wider than two cells: kept at the left edge.
		assert_eq!(pinned(&[(0.0, 0), (20.0, 3)], 40.0, &[0, 3], 16.0, None), [0.0, 16.0]);
		// Narrow cells start their inset in, never centered on their own
		// glyphs; `é` with a combining mark is one cell.
		let narrow = |pitch: f32, inset: f32| {
			pinned(&[(0.0, 0), (7.5, 1), (7.5, 2), (15.0, 4)], 22.5, &[0, 1, 4], pitch, Some(inset))
		};
		assert_eq!(narrow(8.0, 0.0), [0.0, 8.0, 8.0, 16.0]);
		// Cells a Cell width setting made wider or narrower than the face's
		// 7.5 px advance keep the face centered in them.
		assert_eq!(narrow(9.5, 1.0), [1.0, 10.5, 10.5, 20.0]);
		assert_eq!(narrow(7.0, -0.25), [-0.25, 6.75, 6.75, 13.75]);
	}

	/// Cells so large that a mark a hair off its place shows over what
	/// rounding moves ([`NEAR`]).
	const LARGE: Metrics =
		Metrics { font: 1000, w: 600.0, h: 1200.0, advance: 600.0 };
	const NEAR: f32 = 4.0;

	/// `text` as its font alone sets it, at `size` px.
	fn set(fonts: &mut FontSystem, text: &str, size: f32) -> Paragraph {
		let style = TextStyle { size, ..TextStyle::default() };
		let item = InlineItem::Text { text: text.to_owned(), style, span: 0 };
		text::layout(fonts, &[item], None, &ParagraphStyle {
			white_space: WhiteSpace::Pre,
			..ParagraphStyle::default()
		})
	}

	/// The first of a row's `runs` as it draws on cells `m`.
	fn drawn(fonts: &mut FontSystem, runs: &[Run], m: Metrics) -> Shaped {
		let whole = Whole::new(runs, 0, None);
		let para = set(fonts, &whole.run.text, 1000.0);
		let mut shaped = Shaped::new(whole, false, para, fonts, m, 1.0, &mut Vec::new());
		let snapping = text::TextSnap::default();
		shaped.place(fonts, (0.0, 0.0), GlyphMask::default(), snapping, 1.0);
		shaped
	}

	/// `whole` shaped as a row run, right to left when `rtl`.
	fn shaped_whole(fonts: &mut FontSystem, whole: Whole<'_>, rtl: bool, m: Metrics) -> Shaped {
		let style = TextStyle { size: 1000.0, ..TextStyle::default() };
		let item = InlineItem::Text { text: whole.run.text.clone(), style, span: 0 };
		let mut para = ParagraphStyle {
			white_space: WhiteSpace::Pre,
			direction: text::Direction::LtrOverride,
			..ParagraphStyle::default()
		};
		if rtl {
			para.direction = text::Direction::Rtl;
		}
		let laid = text::layout(fonts, &[item], None, &para);
		let mut shaped = Shaped::new(whole, rtl, laid, fonts, m, 1.0, &mut Vec::new());
		let snapping = text::TextSnap::default();
		shaped.place(fonts, (0.0, 0.0), GlyphMask::default(), snapping, 1.0);
		shaped
	}

	/// Checks that `shaped` draws `text`, from its glyph `first` on and from
	/// `left`, as its font sets it at the size that glyph has; where its ink
	/// ends.
	fn assert_set(
		fonts: &mut FontSystem,
		shaped: &Shaped,
		first: usize,
		text: &str,
		left: f32,
	) -> f32 {
		let size = shaped.sizes[first];
		let mut placed = shaped.glyphs[first..].iter();
		let mut end = left;
		for run in &set(fonts, text, 1000.0 * size).lines[0].runs {
			for g in &run.glyphs {
				let at = placed.next().expect("a glyph");
				let (x, y) = (left + g.x, g.y);
				assert!((at.x - x).abs() <= NEAR, "{text} at {size}: {} across for {x}", at.x);
				assert!((at.y - y).abs() <= NEAR, "{text} at {size}: {} down for {y}", at.y);
				let ink = fonts.ink(run.font, g.glyph).unwrap_or_default();
				end = end.max(x + (ink.x + ink.w) * run.size);
			}
		}
		end
	}

	#[test]
	fn the_parts_of_a_shrunk_letter_keep_the_places_its_font_gives_them() {
		let mut fonts = FontSystem::new();
		// A vowel around its letter, one on both sides of it, a mark over one.
		for letter in ["លោ", "ကော", "চাঁ"] {
			let mut screen = stencil_term::Screen::new(9, 1);
			screen.feed(letter.as_bytes());
			screen.feed(b"|");
			let shaped = drawn(&mut fonts, &screen.runs(0), LARGE);
			assert!(shaped.sizes[0] < 1.0, "{letter} is wider than its cell");
			assert_set(&mut fonts, &shaped, 0, letter, 0.0);
		}
	}

	const WORDS: [&str; 6] = ["हिंदी", "ಕನ್ನಡ", "চাঁদ", "தமிழ்", "తెలుగు", "മലയാളം"];

	#[test]
	fn a_word_whose_letters_join_draws_as_its_font_sets_it_at_one_size() {
		let mut fonts = FontSystem::new();
		// Cells as wide as the face's advance, and ones set narrower and wider.
		for w in [600.0, 500.0, 700.0] {
			let m = Metrics { w, ..LARGE };
			let inset = (w - m.advance) * 0.5;
			for word in WORDS {
				// Its ink takes half of a blank after it, none of one in another
				// color.
				for (before, after, blank) in
					[("", "", 0.5), ("ab ", " cd", 0.5), ("", "\x1b[41m ", 0.0)]
				{
					let mut screen = stencil_term::Screen::new(40, 1);
					let mut print = |text: &str| {
						screen.feed(text.as_bytes());
						f32::from(screen.cursor().expect("a cursor").1) * w + inset
					};
					let (left, right) = (print(before), print(word) + blank * w);
					print(after);
					let shaped = drawn(&mut fonts, &screen.runs(0), m);
					let end = assert_set(&mut fonts, &shaped, before.len(), word, left);
					assert!(end <= right + NEAR, "{word} on {w}: ink to {end} of {right}");
				}
			}
		}
	}

	#[test]
	fn a_word_whose_letters_join_is_no_smaller_than_it_has_to_be() {
		let mut fonts = FontSystem::new();
		let mut size = |text: String| {
			let mut screen = stencil_term::Screen::new(40, 1);
			screen.feed(text.as_bytes());
			drawn(&mut fonts, &screen.runs(0), LARGE).sizes[0]
		};
		// Narrow letters come close to the size of the text around them.
		let fits = size("ரரர".into());
		assert!(fits > 0.7, "at {fits}");
		// Others grow into a blank after them.
		let grown = WORDS
			.into_iter()
			.filter(|word| size(format!("{word} ")) > size(format!("{word},")))
			.count();
		assert!(grown > 0, "none of {WORDS:?}");
	}

	#[test]
	fn what_the_runs_of_a_word_shape_stays_bounded_however_long_it_is() {
		// `letters` joined, each in a color of its own.
		let shaped = |letters: u16| {
			let mut screen = stencil_term::Screen::new(letters, 1);
			for color in 0..letters {
				screen.feed(format!("\x1b[38;5;{}mक", 16 + color % 200).as_bytes());
			}
			let runs = screen.runs(0);
			assert_eq!(runs.len(), usize::from(letters));
			let cols = |i| Whole::new(&runs, i, None).run.cols;
			(0..runs.len()).map(cols).max().unwrap_or(0)
		};
		assert_eq!(shaped(20), 20);
		assert!(shaped(1000) <= shaped(200));
	}

	#[test]
	fn a_cell_whose_ink_overflows_its_room_rasterizes_smaller() {
		// Ioskeley Mono Term has no `nf-fa-question_circle` (U+F059); the
		// registered Symbols Nerd Font draws it 0.92 em of ink wide, where a
		// cell is 0.6 em: half a cell over whatever follows it.
		const SIZE: f32 = 13.0;
		// Ioskeley Mono Term advances 0.6 em: 7.8 px cells at 13 px.
		const CELL: f32 = 0.6 * SIZE;
		let mut fonts = fonts();
		let lay_out = |fonts: &mut FontSystem, text: &str| {
			let style = TextStyle {
				families: font_families("\"Ioskeley Mono Term\""),
				size: SIZE,
				..TextStyle::default()
			};
			let item = InlineItem::Text { text: text.to_owned(), style, span: 0 };
			let para = text::layout(fonts, &[item], None, &ParagraphStyle {
				white_space: WhiteSpace::Pre,
				..ParagraphStyle::default()
			});
			assert_eq!(para.lines.len(), 1);
			para
		};
		// The sizes of `text`'s glyphs, one cell per character, with `after`
		// blank columns after it.
		let sizes = |fonts: &mut FontSystem, para: &Paragraph, text: &str, after: u16| {
			let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
			let room = Room {
				text,
				starts: &starts,
				rtl: false,
				pitch: CELL,
				columns: CELL,
				tolerance: 0.5,
				after,
			};
			let mut sizes = Vec::new();
			fit(fonts, &para.lines[0], &room, &mut sizes);
			sizes
		};

		// Before a digit, the icon shrinks into its cell; the digit keeps its
		// size.
		let para = lay_out(&mut fonts, "\u{f059}6");
		let line = &para.lines[0];
		let fitted = sizes(&mut fonts, &para, "\u{f059}6", 0);
		let [icon, digit] = fitted[..] else {
			panic!("two glyphs: {fitted:?}")
		};
		assert!(icon < 1.0, "the icon shrinks: {fitted:?}");
		assert_eq!(digit, 1.0, "the digit keeps its size");
		let glyph = line.runs[0].glyphs[0];
		let ink = fonts
			.ink(line.runs[0].font, glyph.glyph)
			.expect("the icon has ink");
		assert!((ink.x + ink.w) * SIZE * icon <= CELL + 0.5, "the shrunk ink fits its cell");
		assert!(icon > 0.6, "a shrink, not a collapse: {icon}");
		// And the glyph rasterizes that much narrower, which is what the
		// painter draws.
		let keys = para.run_glyphs(
			&mut fonts,
			&line.runs[0],
			GlyphMask::Antialiased,
			text::TextSnap::default(),
			2.0,
		);
		let (key, _) = keys.key(&glyph, 0.0);
		let (small, _) = keys.rescaled(&mut fonts, icon).key(&glyph, 0.0);
		assert_ne!(key, small);
		let (wide, shrunk) = (
			fonts.rasterize(key).expect("the icon rasterizes"),
			fonts.rasterize(small).expect("the shrunk icon rasterizes"),
		);
		assert!(shrunk.width < wide.width, "{} px vs {} px", shrunk.width, wide.width);

		// Before a space, or at the end of a run with blank columns after it,
		// the icon spills into that blank cell as the font means it to.
		let para = lay_out(&mut fonts, "\u{f059} 6");
		assert_eq!(sizes(&mut fonts, &para, "\u{f059} 6", 0), [1.0, 1.0, 1.0]);
		let para = lay_out(&mut fonts, "6\u{f059}");
		assert_eq!(sizes(&mut fonts, &para, "6\u{f059}", 1), [1.0, 1.0]);
		// With the next run right after it, it shrinks.
		assert_eq!(sizes(&mut fonts, &para, "6\u{f059}", 0)[1], icon);

		// A cluster the shaper merged over both cells (a ligature drawn as
		// one glyph) has both: the icon fits them as it is.
		// The icon and the digit come from different faces, so two runs.
		let mut merged = lay_out(&mut fonts, "\u{f059}6");
		merged.lines[0].runs.truncate(1);
		let run = &mut merged.lines[0].runs[0];
		run.glyphs = run.glyphs[..1].to_vec().into();
		assert_eq!(sizes(&mut fonts, &merged, "\u{f059}6", 0), [1.0]);
	}

	#[test]
	fn ink_within_a_pixel_of_its_cell_keeps_its_size() {
		assert_eq!(factor(8.0, 8.0, 0.5), 1.0);
		assert_eq!(factor(8.5, 8.0, 0.5), 1.0);
		assert_eq!(factor(8.6, 8.0, 0.5), 8.0 / 8.6);
		// Half a cell of ink over two cells' advance.
		assert_eq!(factor(24.0, 16.0, 0.5), 16.0 / 24.0);
	}

	/// A one-run row reading `text`.
	fn runs(text: &str) -> Vec<Run> {
		vec![Run {
			text:      text.to_owned(),
			clusters:  Vec::new(),
			pen:       Pen::default(),
			link:      0,
			mark:      0,
			selected:  false,
			col:       0,
			cols:      1,
			multicell: None,
		}]
	}

	#[test]
	fn rows_read_from_an_unchanged_screen_follow_the_scroll() {
		let mut frame = Frame::default();
		frame.rows.resize_with(4, Row::default);
		// Absolute lines 10..14: row r shows abs r + 10, stamp abs + 10.
		for (r, row) in (10..).zip(&mut frame.rows) {
			row.set_from_with(Source { stamp: r + 10, abs: r }, RowMode::default(), &[], || {
				runs(&r.to_string())
			});
		}
		// Mismatched stamps at the top move nothing.
		assert!(!frame.align(11, |_| 999));
		// One line towards the live end: the rows kept move up.
		assert!(frame.align(11, |v| 11 + u64::from(v) + 10));
		let text: Vec<&str> = frame
			.rows
			.iter()
			.map(|row| row.runs.as_deref().map_or_default(|r| r[0].text.as_str()))
			.collect();
		assert_eq!(text, ["11", "12", "13", "10"]);
		// The rows shifted up keep their cached runs; only the bottom is read.
		for (r, row) in (11..).zip(&mut frame.rows) {
			let kept = r < 14;
			let read =
				row.set_from_with(Source { stamp: r + 10, abs: r }, RowMode::default(), &[], || {
					assert!(!kept, "abs line {r} is read again");
					runs(&r.to_string())
				});
			assert_eq!(read, !kept);
		}
		// Back where it was: the rows move down again.
		assert!(frame.align(10, |v| 10 + u64::from(v) + 10));
		assert_eq!(frame.rows[0].runs.as_deref().map(|r| r[0].text.as_str()), Some("14"));
		assert_eq!(frame.rows[1].runs.as_deref().map(|r| r[0].text.as_str()), Some("11"));
		assert_eq!(frame.rows[2].runs.as_deref().map(|r| r[0].text.as_str()), Some("12"));
		assert_eq!(frame.rows[3].runs.as_deref().map(|r| r[0].text.as_str()), Some("13"));
	}

	/// A font system with the repository's Ioskeley Mono Term (Regular and
	/// Medium), Excalifont (one upright face) and the Nerd Fonts symbols for
	/// private-use characters, as Tern registers them.
	fn fonts() -> FontSystem {
		let dir = std::path::Path::new("../text/tests/fixtures");
		let mut fonts = FontSystem::new();
		for (family, file, weight) in [
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Regular.ttf", (400.0, 400.0)),
			("Ioskeley Mono Term", "IoskeleyMonoTerm-Medium.ttf", (500.0, 600.0)),
			("Excalifont", "Excalifont-Regular.ttf", (400.0, 400.0)),
		] {
			fonts
				.add_face(family, &dir.join(file), weight, false)
				.unwrap();
		}
		crate::add_symbols(&mut fonts);
		fonts
	}

	#[test]
	fn named_families_shape_their_styles_in_their_own_faces() {
		let mut fonts = fonts();
		let base =
			TextStyle { families: font_families("\"Ioskeley Mono Term\""), ..TextStyle::default() };
		let mut bold_italic = Attrs::BOLD;
		bold_italic.insert(Attrs::ITALIC);
		let look = |faces: &Faces, fonts: &mut FontSystem, attrs: Attrs| {
			let style = faces.style(&base, attrs);
			(fonts.resolved_family(&style), style.weight, style.italic)
		};
		let grid = fonts.resolved_family(&base);
		// Nothing named: the grid's family, bold heavier, italic slanted.
		let mut faces = Faces::default();
		assert_eq!(look(&faces, &mut fonts, Attrs::BOLD), (grid.clone(), 700.0, false));
		assert_eq!(look(&faces, &mut fonts, Attrs::ITALIC), (grid.clone(), 400.0, true));
		assert_eq!(faces.style(&base, Attrs::BOLD).families, base.families);
		// Bold and italic named: their runs shape in that family first, the
		// grid's after it as the fallback.
		faces.families[0] = font_families("Excalifont");
		faces.families[1] = font_families("'Excalifont', monospace");
		let bold = faces.style(&base, Attrs::BOLD);
		assert_eq!(fonts.resolved_family(&bold).as_deref(), Some("Excalifont"));
		assert_eq!(bold.families.last(), base.families.last());
		assert_eq!(bold.weight, 700.0);
		// Excalifont has no italic face: its upright one, never slanted (the
		// named families are the unsynthesized ones), the grid's after it
		// slanting what falls back to them.
		assert_eq!(
			look(&faces, &mut fonts, Attrs::ITALIC),
			(Some("Excalifont".to_owned()), 400.0, true)
		);
		let italic = faces.style(&base, Attrs::ITALIC);
		assert_eq!(italic.unsynthesized, 2);
		assert_eq!(italic.families.len(), 3);
		// Bold italic not named: the grid's family, as before.
		assert_eq!(look(&faces, &mut fonts, bold_italic), (grid, 700.0, true));
		assert!(faces.named(bold_italic).is_none());
		// A named family that isn't installed leaves the grid's to draw.
		faces.families[0] = font_families("\"No Such Mono\"");
		let bold = faces.style(&base, Attrs::BOLD);
		assert_eq!(
			fonts.resolved_family(&bold),
			fonts.resolved_family(&TextStyle { weight: 700.0, ..base.clone() })
		);
	}

	/// `none` turns off one style alone (bold italic text keeps both while
	/// bold is off), a family of that name is quoted, and synthetic italics
	/// stay off for named families and the grid's alike.
	#[test]
	fn styles_and_synthetic_italics_turn_off_on_their_own() {
		use stencil_ui::Document;
		let mut ui = Document::new();
		let body = ui.body();
		let base =
			TextStyle { families: font_families("\"Ioskeley Mono Term\""), ..TextStyle::default() };
		let mut bold_italic = Attrs::BOLD;
		bold_italic.insert(Attrs::ITALIC);
		let mut faces = Faces::default();
		let mut set = |faces: &mut Faces, css: &str| {
			ui.set_style(body, css);
			ui.update(ui.now);
			faces.sync(&ui.node(body).style().computed)
		};
		let look = |faces: &Faces, attrs: Attrs| {
			let style = faces.style(&base, attrs);
			(style.weight, style.italic)
		};

		set(&mut faces, "");
		assert!(set(&mut faces, "--tv-font-bold:none"), "rows shape again");
		assert!(!set(&mut faces, "--tv-font-bold:none"), "once");
		assert_eq!(look(&faces, Attrs::BOLD), (400.0, false));
		assert_eq!(faces.style(&base, Attrs::BOLD).families, base.families);
		assert_eq!(look(&faces, Attrs::ITALIC), (400.0, true));
		assert_eq!(look(&faces, bold_italic), (700.0, true));

		set(&mut faces, "--tv-font-italic:none;--tv-font-bold-italic:none");
		assert_eq!(look(&faces, Attrs::BOLD), (700.0, false));
		assert_eq!(look(&faces, Attrs::ITALIC), (400.0, false));
		assert_eq!(look(&faces, bold_italic), (400.0, false));

		set(&mut faces, "--tv-font-bold:\"none\"");
		let bold = faces.style(&base, Attrs::BOLD);
		assert_eq!((bold.weight, bold.families.len()), (700.0, 2), "a family named none");

		assert!(set(&mut faces, "--tv-font-italic:Excalifont;--tv-font-synthesis:none"));
		for attrs in [Attrs::ITALIC, bold_italic] {
			let style = faces.style(&base, attrs);
			assert!(style.italic, "an italic face still draws");
			assert_eq!(style.unsynthesized, TextStyle::NEVER_SLANTED);
		}
	}

	#[test]
	fn font_selection_and_features_drop_stale_row_shaping() {
		use stencil_ui::{Document, Tag};
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut ui = Document::new();
		assert!(ui.add_compiled(&crate::SHEET).is_empty());
		let body = ui.body();
		let mini = ui.create(Tag::Div);
		ui.add_class(mini, "tv-mini");
		ui.append(body, mini);
		let rows = ui.create(Tag::Div);
		ui.add_class(rows, "tv-mini-rows");
		ui.append(mini, rows);
		let mut frame = Frame::default();
		frame.rows.resize_with(3, Row::default);
		let shape = |frame: &mut Frame| {
			for row in &mut frame.rows {
				row.shaped = Some(Vec::new());
			}
		};
		let shaped = |frame: &Frame| frame.rows.iter().filter(|row| row.shaped.is_some()).count();
		ui.update(ui.now);
		frame.sync_faces(&ui.node(rows).style().computed, 0);
		shape(&mut frame);
		// Painted again unchanged: the rows keep their shaping.
		frame.sync_faces(&ui.node(rows).style().computed, 0);
		assert_eq!(shaped(&frame), 3);
		// The host's Font weight on an ancestor (Tern's stage) after rows
		// were painted: they shape again in it.
		ui.style(body).var("--tv-weight", 600u32);
		ui.update(ui.now);
		assert_eq!(ui.node(rows).style().computed.number(P::FontWeight), Some(600.0));
		frame.sync_faces(&ui.node(rows).style().computed, 0);
		assert_eq!(shaped(&frame), 0);
		// So does a new family.
		shape(&mut frame);
		ui.style(body).var("--tv-font", "monospace");
		ui.update(ui.now);
		frame.sync_faces(&ui.node(rows).style().computed, 0);
		assert_eq!(shaped(&frame), 0);
		for css in [
			"font-size:20px",
			"font-size:20px;font-stretch:75%",
			"font-size:20px;font-stretch:75%;font-style:oblique 5deg",
			"font-size:20px;font-stretch:75%;font-style:oblique 5deg;font-optical-sizing:none",
		] {
			shape(&mut frame);
			ui.set_style(rows, css);
			ui.update(ui.now);
			frame.sync_faces(&ui.node(rows).style().computed, 0);
			assert_eq!(shaped(&frame), 0, "{css}");
		}
		shape(&mut frame);
		ui.set_style(
			rows,
			"font-size:20px;font-stretch:75%;font-style:oblique 5deg;			\
			 font-optical-sizing:none;font-variation-settings:'wdth' 90, 'opsz' 12;			\
			 font-variant-numeric:tabular-nums",
		);
		ui.update(ui.now);
		frame.sync_faces(&ui.node(rows).style().computed, 0);
		assert_eq!(shaped(&frame), 0);
		// And a face registered for characters the rows drew as boxes.
		shape(&mut frame);
		frame.sync_faces(&ui.node(rows).style().computed, 1);
		assert_eq!(shaped(&frame), 0);
	}

	#[test]
	fn osc66_aligns_render_area_bounds_ink_and_keeps_unscaled_sprites() {
		let mut fonts = fonts();
		let shape = |fonts: &mut FontSystem, seq: &str, italic: bool| {
			let mut screen = stencil_term::Screen::new(20, 4);
			screen.feed(seq.as_bytes());
			let runs = screen.runs(0);
			let block = runs[0].multicell.expect("an OSC 66 block");
			let k = multicell_scale(block);
			let style = TextStyle {
				families: font_families("\"Ioskeley Mono Term\""),
				size: f32::from(LARGE.font) * k,
				line_height: LineHeight::Px(LARGE.h * k),
				italic,
				..TextStyle::default()
			};
			let whole = Whole::new(&runs, 0, None);
			let item = InlineItem::Text { text: whole.run.text.clone(), style, span: 0 };
			let para = text::layout(fonts, &[item], None, &ParagraphStyle {
				white_space: WhiteSpace::Pre,
				..ParagraphStyle::default()
			});
			let mut s = Shaped::new(whole, false, para, fonts, LARGE, 1.0, &mut Vec::new());
			s.place(fonts, (0.0, 0.0), GlyphMask::default(), text::TextSnap::default(), 1.0);
			(block, s)
		};
		// Fractional h aligns the render area (`box_w * n/d`): cols 0, 2, 4 in an
		// 8-col block.
		let (_, s0) = shape(&mut fonts, "\x1b]66;s=2:w=4:n=1:d=2:h=0;A\x07", false);
		let (_, s2) = shape(&mut fonts, "\x1b]66;s=2:w=4:n=1:d=2:h=2;A\x07", false);
		let (_, s1) = shape(&mut fonts, "\x1b]66;s=2:w=4:n=1:d=2:h=1;A\x07", false);
		assert!((s2.glyphs[0].x - s0.glyphs[0].x - 2.0 * LARGE.w).abs() < 1.0);
		assert!((s1.glyphs[0].x - s0.glyphs[0].x - 4.0 * LARGE.w).abs() < 1.0);
		// Without a valid fraction, h and v are ignored; unscaled w=1 keeps its
		// sprite.
		let (b_nf, s_nf) = shape(&mut fonts, "\x1b]66;s=2:w=4:h=1:v=1;A\x07", false);
		assert_eq!((multicell_y(b_nf, LARGE.h), s_nf.shifts.as_slice()), (0.0, &[0.0][..]));
		let (_, s_sp) = shape(&mut fonts, "\x1b]66;w=1;\u{2588}\x07", false);
		assert_eq!(s_sp.strokes.len(), 1);
		// Overflowing fixed-width runs (including italic) keep both ink edges
		// inside `cols * m.w`.
		for (seq, cols, italic) in
			[("\x1b]66;s=2:w=1;WIDE\x07", 2.0, true), ("\x1b]66;w=1;WIDE\x07", 1.0, false)]
		{
			let (_, sf) = shape(&mut fonts, seq, italic);
			let mut i = 0;
			for r in &sf.para.lines[0].runs {
				for g in &r.glyphs {
					if let Some(b) = fonts.ink(r.font, g.glyph) {
						let sz = r.size * sf.sizes[i];
						assert!(
							sf.glyphs[i].x + b.x * sz >= -NEAR
								&& sf.glyphs[i].x + (b.x + b.w) * sz <= cols * LARGE.w + NEAR
						);
					}
					i += 1;
				}
			}
		}
		// Overflowing fractional runs keep the same fitted size and stay inside
		// their `box_w * n/d` render area across h=0, 2, 1.
		let mut base_sz = None;
		for (h, start) in [(0, 0.0), (2, 0.5), (1, 1.0)] {
			let (_, sf) = shape(&mut fonts, &format!("\x1b]66;s=2:w=1:n=1:d=2:h={h};WIDE\x07"), false);
			assert_eq!(*base_sz.get_or_insert(sf.sizes[0]), sf.sizes[0]);
			let mut i = 0;
			for r in &sf.para.lines[0].runs {
				for g in &r.glyphs {
					if let Some(b) = fonts.ink(r.font, g.glyph) {
						let sz = r.size * sf.sizes[i];
						assert!(sf.glyphs[i].x + b.x * sz >= start * LARGE.w - NEAR);
						assert!(sf.glyphs[i].x + (b.x + b.w) * sz <= (start + 1.0) * LARGE.w + NEAR);
					}
					i += 1;
				}
			}
		}
		// Ordinary cells flanking a multicell continuation row stay separate
		// runs.
		let mut s = stencil_term::Screen::new(10, 3);
		s.feed(b" \x1b]66;s=2;A\x07\x1b[2;1HL\x1b[2;4HR");
		let r1 = s.runs(1);
		assert_eq!(
			r1.iter()
				.map(|r| (r.col, r.text.as_str()))
				.collect::<Vec<_>>(),
			[(0, "L"), (3, "R")]
		);
	}

	/// A shaped bar's plates table with one strip.
	fn one_strip() -> Plates {
		shape::Plates {
			strips: vec![shape::Strip {
				col:      0,
				cols:     1,
				mirrored: false,
				blocks:   Vec::new(),
			}],
			..shape::Plates::default()
		}
	}

	#[test]
	fn whole_merges_runs_only_of_the_same_width() {
		for input in ["א🙂ב", "\x1b[31mא\x1b[32m🙂\x1b[33mב"] {
			let mut screen = stencil_term::Screen::new(10, 1);
			screen.feed(input.as_bytes());
			let (runs, bidi) = bidi::reorder(screen.runs(0));
			let bidi = bidi.expect("a right-to-left row");
			assert!(runs.iter().any(|run| run.cols == 2), "{input}: a wide run");
			for i in 0..runs.len() {
				let whole = Whole::new(&runs, i, Some(&bidi));
				assert!(
					char_cols(&whole.run).is_some(),
					"{input}: run {i} merged across widths: {:?}",
					whole.run
				);
				assert_eq!(whole.run.cols, runs[i].cols, "{input}: run {i} merged across widths");
				assert_eq!(whole.run.text, runs[i].text, "{input}: run {i}");
			}
		}
	}

	#[test]
	fn whole_merges_at_most_a_longest_block() {
		let mut screen = stencil_term::Screen::new(80, 1);
		for color in 0..80 {
			screen.feed(format!("\x1b[38;5;{}mب", 16 + color % 200).as_bytes());
		}
		let (runs, bidi) = bidi::reorder(screen.runs(0));
		let bidi = bidi.expect("a right-to-left row");
		assert_eq!(runs.len(), 80);
		for i in 0..runs.len() {
			let whole = Whole::new(&runs, i, Some(&bidi));
			assert!(whole.run.cols <= LONGEST, "run {i} merged {} columns", whole.run.cols);
			assert_eq!(char_cols(&whole.run), Some(1), "run {i} holds one cell per column");
			assert_eq!(
				whole.run.text.chars().filter(|&c| c != '\u{200d}').count(),
				usize::from(whole.run.cols),
				"run {i} holds one letter per column"
			);
		}
		// Run 63's capped block (columns 0..64) has its logical neighbor in
		// column 64 outside the cap: the cut's joiner stays once.
		let whole = Whole::new(&runs, 63, Some(&bidi));
		assert!(whole.run.text.starts_with('\u{200d}'));
		assert_eq!(whole.run.text.matches('\u{200d}').count(), 1);
	}

	#[test]
	fn clearing_the_plates_with_set_shaped_reorders_the_row() {
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("אב".as_bytes());
		let runs = screen.runs(0);
		let mut row = Row::default();
		assert!(row.set_shaped(runs.clone(), one_strip()));
		assert!(row.bidi.is_none(), "a shaped bar keeps logical order");
		assert_eq!(row.shown(0), 0);
		// The same runs with the plates gone: the row reorders though the
		// runs did not change.
		assert!(row.set_shaped(runs.clone(), Plates::default()));
		assert!(row.plates().strips.is_empty());
		assert_eq!(row.logical_runs(), Some(runs.as_slice()));
		assert_eq!(row.shown(0), 1);
		assert_eq!(row.shown(1), 0);
		assert!(row.reads_rtl(0));
	}

	#[test]
	fn force_redecides_bidi_after_blanking_placeholders() {
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("אב\u{10eeee}".as_bytes());
		let raw = screen.runs(0);
		assert!(raw.iter().any(|run| run.text.contains(PLACEHOLDER_CHAR)));
		// Plates appearing drop the reordering, though the runs match the
		// row's once the placeholders are blanked.
		let mut row = Row::default();
		assert!(row.set(raw.clone()));
		assert!(row.bidi.is_some());
		assert_eq!(row.shown(0), 1);
		assert!(row.set_shaped(raw.clone(), one_strip()));
		assert!(row.bidi.is_none(), "a shaped bar keeps logical order");
		assert_eq!(row.shown(0), 0);
		// And plates clearing bring it back, again on runs holding their
		// placeholders.
		assert!(row.set(raw));
		assert!(row.bidi.is_some());
		assert_eq!(row.shown(0), 1);
	}

	#[test]
	fn whole_keeps_a_programs_zwj_at_an_unjoined_boundary() {
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("\x1b[31mب\u{200d}\x1b[32m؟".as_bytes());
		let (runs, bidi) = bidi::reorder(screen.runs(0));
		let bidi = bidi.expect("a right-to-left row");
		assert_eq!(runs.len(), 2);
		for i in 0..runs.len() {
			let whole = Whole::new(&runs, i, Some(&bidi));
			assert_eq!(whole.run.text, "ب\u{200d}؟", "run {i}");
			assert!(char_cols(&whole.run).is_some(), "run {i}");
		}
	}

	#[test]
	fn whole_drops_synthetic_zwj_between_joined_runs() {
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("\x1b[31mب\x1b[32mب".as_bytes());
		let (runs, bidi) = bidi::reorder(screen.runs(0));
		let bidi = bidi.expect("a right-to-left row");
		assert_eq!(runs.len(), 2);
		for i in 0..runs.len() {
			let whole = Whole::new(&runs, i, Some(&bidi));
			assert_eq!(whole.run.text, "بب", "run {i}");
			assert_eq!(whole.run.text.matches('\u{200d}').count(), 0, "run {i}");
			assert!(char_cols(&whole.run).is_some(), "run {i}");
		}
		// A program's own ZWJ beside the synthetic joiner stays once.
		let mut screen = stencil_term::Screen::new(10, 1);
		screen.feed("\x1b[31mب\u{200d}\x1b[32mب".as_bytes());
		let (runs, bidi) = bidi::reorder(screen.runs(0));
		let bidi = bidi.expect("a right-to-left row");
		for i in 0..runs.len() {
			let whole = Whole::new(&runs, i, Some(&bidi));
			assert_eq!(whole.run.text, "ب\u{200d}ب", "run {i}");
			assert_eq!(whole.run.text.matches('\u{200d}').count(), 1, "run {i}");
			assert!(char_cols(&whole.run).is_some(), "run {i}");
		}
	}

	#[test]
	fn whole_merges_colored_lam_alef_with_one_joiner() {
		for le in ['ا', 'آ', 'أ', 'إ'] {
			let mut screen = stencil_term::Screen::new(10, 1);
			screen.feed(format!("ل\x1b[31m{le}").as_bytes());
			let (runs, bidi) = bidi::reorder(screen.runs(0));
			let bidi = bidi.expect("a right-to-left row");
			assert_eq!(runs.len(), 2);
			for i in 0..runs.len() {
				let whole = Whole::new(&runs, i, Some(&bidi));
				assert_eq!(whole.run.text, format!("ل\u{200d}{le}"), "run {i}");
				assert!(char_cols(&whole.run).is_some(), "run {i}");
			}
		}
	}

	#[test]
	fn whole_cut_keeps_join_context_at_its_edges() {
		let mut screen = stencil_term::Screen::new(80, 1);
		for color in 0..80 {
			screen.feed(format!("\x1b[38;5;{}mب", 16 + color % 200).as_bytes());
		}
		let (runs, bidi) = bidi::reorder(screen.runs(0));
		let bidi = bidi.expect("a right-to-left row");
		assert_eq!(runs.len(), 80);
		let mut plain = stencil_term::Screen::new(80, 1);
		plain.feed("ب".repeat(80).as_bytes());
		let plain = bidi::reorder(plain.runs(0)).0;
		assert_eq!(plain.len(), 1);
		let mut fonts = FontSystem::new();
		let reference = shaped_whole(&mut fonts, Whole::new(&plain, 0, None), true, LARGE);
		let capped = shaped_whole(&mut fonts, Whole::new(&runs, 63, Some(&bidi)), true, LARGE);
		let in_column = |shaped: &Shaped| {
			let at = shaped
				.glyphs
				.iter()
				.find(|g| (g.x / LARGE.w).floor() == 63.0)
				.expect("a glyph in column 63");
			(at.key.0 >> 16) & 0xffff
		};
		assert_eq!(in_column(&reference), in_column(&capped));
	}
}

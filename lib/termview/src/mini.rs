//! Small read-only terminals painted inline.
//!
//! A [`Mini`] is a [`stencil_term::Screen`] fed program output, sized to its
//! element's width and painted with the grid painter, one row per line of
//! output, with no cursor or input.
//!
//! Its cells are text the document selection runs through
//! ([`stencil_ui::PaintedText`]): a drag selects cells linearly across
//! lines, a double click a word, a triple click a line, shift extends, and
//! a selection can start or end in the prose around it and take in both,
//! as copying does (the grid's copy chords and menu, Copy on select). What
//! the selection covers of the output is the screen's own selection,
//! painted as the grid paints its own. An offset is a boundary between
//! cells: `line × (columns + 1) + column`, the column past the last being
//! the line's end.
//!
//! Hosts embed them where output belongs inside other content: Tern Surface
//! Protocol `ansi` blocks (tool output that wraps and reflows natively) and
//! `rows` fallbacks (pre-rendered rows at a fixed width). The element is as
//! tall as the output ([`Mini::lines`] rows); only the window of rows
//! [`Mini::show`] names is extracted and painted, so a long log costs the
//! rows on screen. Runs of empty lines in fed output show at most
//! [`BLANK_RUN`] long ([`Blanks`]).
//!
//! ```ignore
//! let bytes = b"status\t\x1b[32mok\x1b[0m\r\n";
//! let mut mini = Mini::mount(doc, parent, 3);
//! mini.set_cell(doc, 12, Size::new(7.2, 17.0), 7.2);
//! mini.feed(bytes);
//! let cols = mini.cols_for(640.0).unwrap();
//! mini.fit(cols, 3, |mini| mini.feed(bytes));
//! mini.show(doc, 0, mini.lines(), mini.lines());
//! ```

use std::{cell::RefCell, num::NonZeroU8, rc::Rc};

use stencil_math::Size;
use stencil_term::{CellUrl, Config, Run, Screen, SelectionMode};
use stencil_ui::{
	Document, InlineStyle, NodeId, PaintedText, Tag,
	css::{Length, Property as P},
	gfx,
};

use crate::{
	BidiMode, Metrics,
	paint::{Frame, Row, RowMode, Source},
	pathlink::{self, Found, MAX_ROWS},
	pointer::shown_scale,
};

/// Grid rows of the embedded screen; everything above them is scrollback.
/// Programs position within the last screenful only (`\r`, cursor-up
/// progress bars), which this covers.
const SCREEN_ROWS: u16 = 24;
/// Scrollback lines a mini terminal keeps.
const HISTORY: usize = 100_000;
/// The most empty lines in a row fed output shows; longer runs (a filtered
/// build log's separators) collapse to this many.
pub const BLANK_RUN: u8 = 2;

/// A path under the pointer, as the terminal printed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputPath {
	/// The unescaped path, without line or column.
	pub written:  String,
	/// One-based position in the file, when printed.
	pub position: (Option<u32>, Option<u32>),
	/// A range's last line.
	pub end:      Option<u32>,
}

/// Alternatives under one cell; the host checks them in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputPaths {
	/// The path to try first, including any quoted or space-containing name.
	pub first:    OutputPath,
	/// The single token to try if the first path does not exist.
	pub fallback: Option<OutputPath>,
}

/// One mounted mini terminal (see the module docs).
pub struct Mini {
	/// The output and its painted window, shared with the pointer handlers
	/// and with the document while it holds this terminal's selection.
	inner:     Rc<RefCell<Inner>>,
	/// `.tv-mini`: as tall as the output.
	root:      NodeId,
	/// Default tab stop interval of this output screen.
	tab_width: NonZeroU8,
	/// Resizing output that contained HT must parse it at the new stops.
	has_tabs:  bool,
	/// Where fed output stands in its current run of empty lines.
	blanks:    Blanks,
}

/// Caps runs of empty lines in fed output at [`BLANK_RUN`]: a line feed
/// ending one more empty line is dropped before the screen parses it. A
/// line is empty while only `\r` and SGR sequences arrived on it; any other
/// byte or escape sequence (cursor moves and erases included) is content,
/// so output positioning itself parses exactly as sent.
#[derive(Default)]
struct Blanks {
	/// Empty lines ended in a row.
	run:     u8,
	/// Something other than `\r` and SGR arrived since the last line feed.
	content: bool,
	/// Where the stream stands in an escape sequence.
	esc:     Esc,
}

/// [`Blanks`]' escape sequence state.
#[derive(Clone, Copy, Default)]
enum Esc {
	/// Not in one.
	#[default]
	None,
	/// Right after ESC.
	Start,
	/// In a CSI; `sgr` while it can still end as SGR (no private marker or
	/// intermediate byte yet).
	Csi { sgr: bool },
}

impl Blanks {
	/// Whether byte `b` reaches the screen: false for a line feed that
	/// would end empty line [`BLANK_RUN`] + 1 of a run.
	fn pass(&mut self, b: u8) -> bool {
		match (self.esc, b) {
			// Terminals run C0 controls inside a sequence too.
			(_, b'\n') => {
				if std::mem::take(&mut self.content) {
					self.run = 0;
				} else if self.run >= BLANK_RUN {
					return false;
				} else {
					self.run += 1;
				}
			},
			(_, b'\r') => {},
			(_, 0x1b) => self.esc = Esc::Start,
			(Esc::Start, b'[') => self.esc = Esc::Csi { sgr: true },
			(Esc::Csi { .. }, b'0'..=b'9' | b';' | b':') => {},
			(Esc::Csi { .. }, 0x20..=0x3f) => self.esc = Esc::Csi { sgr: false },
			(Esc::Csi { sgr }, 0x40..=0x7e) => {
				self.esc = Esc::None;
				self.content |= !(sgr && b == b'm');
			},
			_ => {
				self.esc = Esc::None;
				self.content = true;
			},
		}
		true
	}
}

/// What a [`Mini`] shares with the document's selection through its
/// [`Cells`].
struct Inner {
	/// A mirrored screen has only a viewport; paint its changed rows by stamp.
	mirrored: bool,
	/// Whether the mirrored rows show right-to-left text in reading order.
	reorder:  bool,
	/// The output, parsed.
	screen:   Screen,
	/// The cell size, once set (the painted [`Frame`]'s too).
	metrics:  Option<Metrics>,
	/// `.tv-mini-rows`: the painted window, offset to its first row; its
	/// [`Frame`] holds the shown window's rows.
	rows_el:  NodeId,
	/// The shown window: first line and line count.
	window:   (usize, usize),
	/// Whether rows changed since the window was last extracted.
	stale:    bool,
	/// The offsets the document selection covers (see the module docs),
	/// which the screen's selection shows.
	shown:    Option<(usize, usize)>,
}

/// The cells of one [`Mini`] (its `.tv-mini` element) as text the document
/// selection runs through.
struct Cells {
	inner: Rc<RefCell<Inner>>,
	root:  NodeId,
}

fn screen(cols: u16, tab_width: NonZeroU8) -> Screen {
	let config =
		Config { output_tab_width: Some(tab_width), scrollback_lines: HISTORY, ..Config::default() };
	Screen::with_config(cols, SCREEN_ROWS, config)
}

impl Mini {
	/// Mounts an empty mini terminal (80 columns until [`Mini::fit`]) into
	/// `parent`, with a tab stop every `tab_width` columns (at least one).
	pub fn mount(doc: &mut Document, parent: NodeId, tab_width: u8) -> Self {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "tv-mini");
		let rows_el = doc.create(Tag::Div);
		doc.add_class(rows_el, "tv-mini-rows");
		doc.append(root, rows_el);
		doc.append(parent, root);
		doc.set_painted(rows_el, Frame::default());
		let tab_width = NonZeroU8::new(tab_width).unwrap_or(NonZeroU8::MIN);
		let inner = Rc::new(RefCell::new(Inner {
			mirrored: false,
			reorder: true,
			screen: screen(80, tab_width),
			metrics: None,
			rows_el,
			window: (0, 0),
			stale: true,
			shown: None,
		}));
		doc.set_painted_text(root, Some(Rc::new(Cells { inner: Rc::clone(&inner), root })));
		Self { inner, root, tab_width, has_tabs: false, blanks: Blanks::default() }
	}

	/// The `.tv-mini` element.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// Parses more output, runs of empty lines capped at [`BLANK_RUN`].
	pub fn feed(&mut self, bytes: &[u8]) {
		self.has_tabs = self.has_tabs || bytes.contains(&b'\t');
		let mut inner = self.inner.borrow_mut();
		inner.mirrored = false;
		let mut start = 0;
		for (i, &b) in bytes.iter().enumerate() {
			if !self.blanks.pass(b) {
				inner.screen.feed(&bytes[start..i]);
				start = i + 1;
			}
		}
		inner.screen.feed(&bytes[start..]);
		inner.stale = true;
	}

	/// Show a live terminal's current viewport without attaching an input
	/// route. Its cells are mirrored, right-to-left text ordered as `bidi`
	/// says for that terminal; the selection belongs to this view.
	pub fn mirror(&mut self, doc: &mut Document, source: &Screen, bidi: BidiMode) {
		{
			let mut inner = self.inner.borrow_mut();
			inner.screen.mirror_cells(source);
			inner.mirrored = true;
			inner.reorder = bidi.reorders(source);
			inner.stale = true;
			let recolor = doc
				.painted_mut::<Frame>(inner.rows_el)
				.is_some_and(|mut frame| {
					if frame.palette.palette_table() == source.palette().palette_table() {
						return false;
					}
					frame.palette.clone_from(source.palette());
					frame.invalidate();
					true
				});
			if recolor {
				doc.mark_paint(inner.rows_el);
			}
		}
		let rows = usize::from(source.rows());
		self.show(doc, 0, rows, rows);
	}

	/// Forgets all output (keeps the columns and tab stops).
	pub fn clear(&mut self) {
		self.reset(self.cols());
	}

	fn reset(&mut self, cols: u16) {
		self.has_tabs = false;
		self.blanks = Blanks::default();
		let mut inner = self.inner.borrow_mut();
		inner.screen = screen(cols, self.tab_width);
		inner.mirrored = false;
		inner.stale = true;
	}

	/// Uses the host terminal's cell: font size `font` px, cells `w`×`h` px
	/// for a face advancing `advance` px (its glyphs centered in cells its
	/// Cell width made narrower or wider, [`crate::Cell::advance`]). Rows
	/// repaint at the new size.
	pub fn set_cell(&mut self, doc: &mut Document, font: u16, size: Size, advance: f32) {
		let m = Metrics { font, w: size.w, h: size.h, advance };
		let mut inner = self.inner.borrow_mut();
		if inner.metrics == Some(m) {
			return;
		}
		inner.metrics = Some(m);
		doc.update_painted::<Frame, _>(inner.rows_el, |frame| {
			frame.metrics = Some(m);
			frame.invalidate();
		});
		inner.stale = true;
		drop(inner);
		doc.style(self.root)
			.var("--tv-fs", Length::Px(f32::from(font)))
			.var("--tv-lh", Length::Px(size.h));
	}

	/// The columns of cells that fit `width` px (at least 1), `None` before
	/// [`Mini::set_cell`].
	pub fn cols_for(&self, width: f32) -> Option<u16> {
		let m = self.inner.borrow().metrics()?;
		if m.w <= 0.0 {
			return None;
		}
		let cols = (width / m.w).floor().clamp(1.0, f32::from(u16::MAX));
		#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to u16")]
		Some(cols as u16)
	}

	/// Fits the output to `cols` columns and `tab_width`-column stops.
	/// A stop change, or a resize after HT, needs the original output again:
	/// `replay` feeds it into the new empty screen. Other resizes reflow in
	/// place. An unchanged fit keeps the screen and its selection untouched.
	pub fn fit(&mut self, cols: u16, tab_width: u8, replay: impl FnOnce(&mut Self)) {
		let tab_width = NonZeroU8::new(tab_width).unwrap_or(NonZeroU8::MIN);
		let cols = cols.max(1);
		if self.tab_width == tab_width && self.cols() == cols {
			return;
		}
		if self.tab_width != tab_width || self.has_tabs {
			self.tab_width = tab_width;
			self.reset(cols);
			replay(self);
		} else {
			let mut inner = self.inner.borrow_mut();
			inner.screen.resize(cols, SCREEN_ROWS);
			inner.stale = true;
		}
		// The document's selection still covers the same offsets, now on
		// the reflowed cells.
		self.inner.borrow_mut().apply();
	}

	/// Columns the output wraps at.
	pub fn cols(&self) -> u16 {
		self.inner.borrow().screen.cols()
	}

	/// Lines of output: the scrollback plus the screen rows down to the last
	/// one holding text or the cursor.
	pub fn lines(&self) -> usize {
		self.inner.borrow().lines()
	}

	/// Row height in px (0 before [`Mini::set_cell`]).
	pub fn line_height(&self) -> f32 {
		self.inner.borrow().metrics().map_or_default(|m| m.h)
	}

	/// Paints lines `first .. first + count` (clamped to the output) and
	/// sizes the element to `total` lines; rows outside the window stay
	/// blank.
	pub fn show(&mut self, doc: &mut Document, first: usize, count: usize, total: usize) {
		let _span = tracing::trace_span!("mini_update", count).entered();
		let mut inner = self.inner.borrow_mut();
		let lines = inner.lines();
		let first = first.min(lines);
		let count = count.min(lines - first);
		let h = inner.metrics().map_or_default(|m| m.h);
		#[expect(clippy::cast_precision_loss, reason = "line counts far below 2^24")]
		let (top, height, total_h) = (first as f32 * h, count as f32 * h, total as f32 * h);
		doc.style(self.root).set(P::Height, total_h);
		doc.set_style(inner.rows_el, InlineStyle::new().with(P::Top, top).with(P::Height, height));
		if !inner.stale && inner.window == (first, count) {
			return;
		}
		inner.window = (first, count);
		inner.repaint(doc);
	}

	/// The output as plain text, lines joined by `\n` (soft wraps joined).
	pub fn text(&self) -> String {
		self.inner.borrow().screen.scrollback_text()
	}

	/// The OSC 8 or printed URL under local px (`x`, `y`), including in
	/// scrollback.
	pub fn url_at(&self, x: f32, y: f32) -> Option<CellUrl> {
		let inner = self.inner.borrow();
		let (row, col) = inner.cell_at(x, y)?;
		inner.screen.url_at_range(row, col)
	}

	/// Paths under local px (`x`, `y`). A plain click does not take a bare word.
	pub fn paths_at(&self, x: f32, y: f32, plain: bool) -> Option<OutputPaths> {
		let inner = self.inner.borrow();
		let screen = &inner.screen;
		let (row, col) = inner.cell_at(x, y)?;
		let mut first = row;
		while row - first + 1 < i64::from(MAX_ROWS) && screen.wrapped_at_range(first - 1) {
			first -= 1;
		}
		let mut last = row;
		while last - first + 1 < i64::from(MAX_ROWS) && screen.wrapped_at_range(last) {
			last += 1;
		}
		let mut text = pathlink::Row::default();
		text.read_at_range(screen, first, u16::try_from(last - first + 1).ok()?);
		let cell = u32::try_from(row - first).ok()? * u32::from(screen.cols()) + u32::from(col);
		let i = text.index(cell)?;
		let path = |found: Found| OutputPath {
			written:  text.chars[found.path].iter().collect(),
			position: (found.line, found.col),
			end:      found.end,
		};
		let token = text.token(i, plain);
		if let Some(wider) = pathlink::expanded(&text.chars).find(|found| found.span.contains(&i)) {
			Some(OutputPaths { first: path(wider), fallback: token.map(path) })
		} else {
			Some(OutputPaths { first: path(token?), fallback: None })
		}
	}
}

impl Inner {
	/// The cell size, once set.
	const fn metrics(&self) -> Option<Metrics> {
		self.metrics
	}

	/// The range row and column under local output coordinates.
	fn cell_at(&self, x: f32, y: f32) -> Option<(i64, u16)> {
		let m = self.metrics()?;
		if x < 0.0 || y < 0.0 || m.w <= 0.0 || m.h <= 0.0 {
			return None;
		}
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "non-negative pixel offsets"
		)]
		let (line, col) = ((y / m.h) as usize, (x / m.w) as u16);
		if line >= self.lines() || col >= self.screen.cols() {
			return None;
		}
		Some((i64::try_from(line).ok()? - i64::try_from(self.screen.history_len()).ok()?, col))
	}

	/// [`Mini::lines`].
	fn lines(&self) -> usize {
		if self.mirrored {
			return usize::from(self.screen.rows());
		}
		let history = self.screen.history_len();
		let rows = self.screen.rows();
		let used = (0..rows)
			.rev()
			.find(|&r| !self.screen.runs(r).is_empty())
			.map_or_default(|r| r + 1);
		let cursor = self
			.screen
			.cursor()
			.map_or_default(|(r, c)| if c > 0 { r + 1 } else { r });
		history + usize::from(used.max(cursor))
	}

	/// Extracts the shown window's rows again (their text and selection)
	/// and repaints them when they changed.
	fn repaint(&mut self, doc: &mut Document) {
		self.stale = false;
		let (first, count) = self.window;
		if self.mirrored {
			let screen = self.screen.shown();
			let mode = RowMode { reorder: self.reorder, input_start: None };
			let changed = doc
				.painted_mut::<Frame>(self.rows_el)
				.is_some_and(|mut frame| {
					let mut changed = frame.rows.len() != count;
					frame.rows.resize_with(count, Row::default);
					for (i, row) in frame.rows.iter_mut().enumerate() {
						let at = u16::try_from(first + i).expect("visible row");
						changed |= row.set_from_with(
							Source { stamp: screen.row_stamp(at), abs: screen.abs_row(at) },
							mode,
							&[],
							|| screen.runs(at),
						);
					}
					changed
				});
			if changed {
				doc.mark_paint(self.rows_el);
			}
			return;
		}
		let runs = self.extract(first, count);
		let changed = doc
			.painted_mut::<Frame>(self.rows_el)
			.is_some_and(|mut frame| {
				frame.rows.resize_with(runs.len(), Row::default);
				let mut changed = false;
				for (row, runs) in frame.rows.iter_mut().zip(runs) {
					changed |= row.set(runs);
				}
				changed
			});
		if changed {
			doc.mark_paint(self.rows_el);
		}
	}

	/// The runs of lines `first .. first + count`, reading the scrollback
	/// through the display offset one screenful at a time; lines past the
	/// screen's last row are not returned.
	fn extract(&mut self, first: usize, count: usize) -> Vec<Vec<Run>> {
		let history = self.screen.history_len();
		let rows = usize::from(self.screen.rows());
		let count = count.min((history + rows).saturating_sub(first));
		let mut out = Vec::with_capacity(count);
		let mut line = first;
		while out.len() < count {
			let row = self.reveal(line);
			for r in usize::from(row)..rows {
				if out.len() == count {
					break;
				}
				#[expect(clippy::cast_possible_truncation, reason = "r < SCREEN_ROWS")]
				out.push(self.screen.runs(r as u16));
				line += 1;
			}
		}
		self.scroll_to(0);
		out
	}

	/// Scrolls the display so line `line` shows and returns its visible row
	/// (the screen's selection and runs take visible rows).
	fn reveal(&mut self, line: usize) -> u16 {
		let history = self.screen.history_len();
		// Line `line` is visible row `line - (history - offset)`.
		let offset = history.saturating_sub(line);
		self.scroll_to(offset);
		u16::try_from(line - (history - offset)).unwrap_or(u16::MAX)
	}

	/// Sets the display offset to `offset` lines up.
	fn scroll_to(&mut self, offset: usize) {
		let now = self.screen.display_offset();
		if now == offset {
			return;
		}
		let delta =
			i64::try_from(offset).unwrap_or(i64::MAX) - i64::try_from(now).unwrap_or(i64::MAX);
		self
			.screen
			.scroll_display(i32::try_from(delta).unwrap_or(i32::MAX));
	}

	/// Offsets per line: a boundary before each column and the line's end.
	fn stride(&self) -> usize {
		usize::from(self.screen.cols()) + 1
	}

	/// The offset after the output (the end of its last line).
	fn end(&self) -> usize {
		self.lines() * self.stride()
	}

	/// The first and last cell, as (line, column), of the cells between
	/// offsets `from` and `to`; `None` when they hold none.
	fn cells(&self, (from, to): (usize, usize)) -> Option<((usize, u16), (usize, u16))> {
		let stride = self.stride();
		let last_line = self.lines().checked_sub(1)?;
		let cols = self.screen.cols();
		let col = |c: usize| u16::try_from(c).unwrap_or(u16::MAX);
		// A start at a line's end starts the next line.
		let start = match (from / stride, from % stride) {
			(line, c) if c >= usize::from(cols) => (line + 1, 0),
			(line, c) => (line, col(c)),
		};
		// An end at a line's start ends the line before at its last cell.
		let end = match (to / stride, to % stride) {
			(0, 0) => return None,
			(line, 0) => (line - 1, cols - 1),
			(line, c) => (line, col(c.min(usize::from(cols))) - 1),
		};
		let end = if end.0 > last_line {
			(last_line, cols - 1)
		} else {
			end
		};
		(start <= end).then_some((start, end))
	}

	/// The line visible row 0 shows (`history − display offset`).
	fn first_shown(&self) -> usize {
		self
			.screen
			.history_len()
			.saturating_sub(self.screen.display_offset())
	}

	/// Selects the cells between offsets `range` on the screen, or none.
	fn select(&mut self, range: Option<(usize, usize)>) {
		let Some((a, b)) = range.and_then(|range| self.cells(range)) else {
			self.screen.clear_selection();
			return;
		};
		let row = self.reveal(a.0);
		if a == b {
			self.screen.select((row, a.1), (row, a.1));
		} else {
			self.screen.begin_selection((row, a.1));
			let row = self.reveal(b.0);
			self
				.screen
				.extend_selection((row, b.1), SelectionMode::Char);
		}
		self.scroll_to(0);
	}

	/// Selects what the document selection covers again, after a reflow or
	/// a measurement that selected something else.
	fn apply(&mut self) {
		self.select(self.shown);
	}

	/// The offsets of the screen's selection, as (visible row, column)
	/// ends read while row 0 shows line `first`.
	fn selected(&self, first: usize) -> Option<(usize, usize)> {
		let ((r0, c0), (r1, c1)) = self.screen.selection_ends()?;
		let stride = self.stride();
		let line = |row: i64| usize::try_from(i64::try_from(first).ok()? + row).ok();
		Some((line(r0)? * stride + usize::from(c0), line(r1)? * stride + usize::from(c1) + 1))
	}

	/// The offsets around offset `at` that `pick` selects at its cell
	/// (visible row, column): a word or a line. Leaves the screen's
	/// selection as it was.
	fn around(&mut self, at: usize, pick: impl FnOnce(&mut Screen, (u16, u16))) -> (usize, usize) {
		let stride = self.stride();
		let cols = self.screen.cols();
		let (line, col) = (at / stride, at % stride);
		let Some(line) = self.lines().checked_sub(1).map(|last| line.min(last)) else {
			return (at, at);
		};
		let col = u16::try_from(col).unwrap_or(u16::MAX).min(cols - 1);
		let row = self.reveal(line);
		pick(&mut self.screen, (row, col));
		let range = self.selected(self.first_shown()).unwrap_or((at, at));
		self.scroll_to(0);
		self.apply();
		range
	}
}

impl PaintedText for Cells {
	fn end(&self) -> usize {
		self.inner.try_borrow().map_or(0, |inner| inner.end())
	}

	fn offset_at(&self, doc: &Document, pos: gfx::Vec2) -> usize {
		let Ok(inner) = self.inner.try_borrow() else {
			return 0;
		};
		let Some(m) = inner.metrics().filter(|m| m.w > 0.0 && m.h > 0.0) else {
			return 0;
		};
		let (origin, zoom) = (doc.rect_now(self.root).raw(), shown_scale(doc, self.root));
		let (x, y) = ((pos.x - origin.x) / zoom, (pos.y - origin.y) / zoom);
		if y < 0.0 {
			return 0;
		}
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "non-negative, clamped to the line's columns"
		)]
		let (line, col) = (
			(y / m.h).floor() as usize,
			(x / m.w).round().clamp(0.0, f32::from(inner.screen.cols())) as usize,
		);
		if line >= inner.lines() {
			return inner.end();
		}
		line * inner.stride() + col
	}

	fn word(&self, at: usize) -> (usize, usize) {
		self
			.inner
			.try_borrow_mut()
			.map_or((at, at), |mut inner| inner.around(at, Screen::select_word))
	}

	fn line(&self, at: usize) -> (usize, usize) {
		self
			.inner
			.try_borrow_mut()
			.map_or((at, at), |mut inner| inner.around(at, |screen, (row, _)| screen.select_line(row)))
	}

	fn text(&self, from: usize, to: usize) -> String {
		let Ok(mut inner) = self.inner.try_borrow_mut() else {
			return String::new();
		};
		if inner.shown != Some((from, to)) {
			inner.select(Some((from, to)));
		}
		let text = inner.screen.selection_text().unwrap_or_default();
		inner.apply();
		text
	}

	fn show(&self, doc: &mut Document, range: Option<(usize, usize)>) {
		let Ok(mut inner) = self.inner.try_borrow_mut() else {
			return;
		};
		inner.shown = range;
		inner.apply();
		inner.repaint(doc);
	}

	fn rects(&self, doc: &Document) -> Vec<gfx::Rect> {
		let Ok(inner) = self.inner.try_borrow() else {
			return Vec::new();
		};
		let Some(m) = inner.metrics() else {
			return Vec::new();
		};
		if !doc.contains(inner.rows_el) {
			return Vec::new();
		}
		let origin = doc.rect_now(inner.rows_el).raw();
		let Some(frame) = doc.painted::<Frame>(inner.rows_el) else {
			return Vec::new();
		};
		frame
			.rows
			.iter()
			.enumerate()
			.filter_map(|(r, row)| {
				let selected = || row.runs.iter().flatten().filter(|run| run.selected);
				let from = selected().map(|run| run.col).min()?;
				let to = selected().map(|run| run.col + run.cols).max()?;
				#[expect(clippy::cast_precision_loss, reason = "row counts far below 2^24")]
				let top = origin.y + r as f32 * m.h;
				Some(gfx::Rect::new(
					f32::from(from).mul_add(m.w, origin.x),
					top,
					f32::from(to - from) * m.w,
					m.h,
				))
			})
			.collect()
	}
}

#[cfg(test)]
mod tests {
	use std::fmt::Write as _;

	use super::*;

	/// A mini terminal with 10×20 px cells in a fresh document.
	fn mounted() -> (Document, Mini) {
		let mut doc = Document::new();
		let body = doc.body();
		let mut mini = Mini::mount(&mut doc, body, 3);
		mini.set_cell(&mut doc, 12, Size::new(10.0, 20.0), 10.0);
		(doc, mini)
	}

	/// A click below the output (the element can be taller than its lines)
	/// finds no link instead of spinning in `extract`; one on the link row
	/// still finds it.
	#[test]
	fn link_at_past_output() {
		let (_app, mut mini) = mounted();
		mini.feed(b"\x1b]8;;https://stencil.so\x1b\\link\x1b]8;;\x1b\\\r\n");
		assert_eq!(
			mini.url_at(5.0, 5.0),
			Some(CellUrl { url: "https://stencil.so".into(), hyperlink: true })
		);
		assert_eq!(mini.url_at(5.0, 20.0 * 30.0), None);
		assert!(mini.inner.borrow_mut().extract(1_000, 5).is_empty());
	}

	#[test]
	fn links_in_scrollback_join_soft_wrapped_cells() {
		let (_app, mut mini) = mounted();
		mini.fit(12, 3, |_| unreachable!());
		mini.feed(b"https://stencil.so/example\r\n./src/long-name.rs:12:4\r\n");
		for _ in 0..30 {
			mini.feed(b"later\r\n");
		}
		assert_eq!(
			mini.url_at(55.0, 5.0),
			Some(CellUrl { url: "https://stencil.so/example".into(), hyperlink: false })
		);
		assert_eq!(
			mini.paths_at(15.0, 85.0, true).map(|paths| paths.first),
			Some(OutputPath {
				written:  "./src/long-name.rs".into(),
				position: (Some(12), Some(4)),
				end:      None,
			})
		);
	}

	/// The cells of `mini` as the document's selection reads them.
	fn cells(mini: &Mini) -> Cells {
		Cells { inner: Rc::clone(&mini.inner), root: mini.root }
	}

	/// The offset before cell (`line`, `col`) of a `cols`-column output.
	const fn at(cols: usize, line: usize, col: usize) -> usize {
		line * (cols + 1) + col
	}

	/// A selection runs linearly between its offsets, lines apart in the
	/// scrollback included, one line of text per output line, and reading
	/// it leaves the live screen showing.
	#[test]
	fn a_range_selects_across_the_scrollback() {
		let (_app, mut mini) = mounted();
		mini.fit(10, 3, |_| unreachable!());
		for i in 0..60 {
			mini.feed(format!("line {i}\r\n").as_bytes());
		}
		let text = cells(&mini).text(at(10, 3, 5), at(10, 50, 4));
		let mut want = String::from("3\n");
		for i in 4..50 {
			let _ = writeln!(want, "line {i}");
		}
		want.push_str("line");
		assert_eq!(text, want);
		assert_eq!(
			mini.inner.borrow().screen.display_offset(),
			0,
			"reading rows sees the live screen"
		);
		assert!(!mini.inner.borrow().screen.has_selection(), "nothing shown");
	}

	/// A double click's word in a mirrored terminal is the mirror's own,
	/// and measuring it leaves the shown selection as it was.
	#[test]
	fn native_leaf_terminal_mirrors_visible_cells_and_keeps_its_own_selection() {
		let (mut doc, mut mini) = mounted();
		let mut source = Screen::new(12, 3);
		source.feed(b"alpha beta\r\nsecond");
		mini.mirror(&mut doc, &source, BidiMode::Auto);
		let cells = cells(&mini);
		let (from, to) = cells.word(at(12, 0, 7));
		assert_eq!((from, to), (at(12, 0, 6), at(12, 0, 10)));
		assert!(!mini.inner.borrow().screen.has_selection());
		cells.show(&mut doc, Some((from, to)));
		assert_eq!(cells.text(from, to), "beta");
		assert_eq!(cells.line(at(12, 1, 2)), (at(12, 1, 0), at(12, 1, 6)));
		assert_eq!(
			mini.inner.borrow().screen.selection_text().as_deref(),
			Some("beta"),
			"still shown"
		);
		assert!(!source.has_selection());
	}

	/// A selection within a tab highlights and copies the whole tab; one
	/// reaching past it takes the real spaces after it as they are.
	#[test]
	fn a_tab_is_one_painted_selection_unit() {
		let (mut doc, mut mini) = mounted();
		mini.feed(b"\t  x");
		mini.fit(80, 3, |_| unreachable!());
		mini.show(&mut doc, 0, 1, 1);
		let cells = cells(&mini);
		cells.show(&mut doc, Some((at(80, 0, 1), at(80, 0, 3))));
		assert_eq!(cells.text(at(80, 0, 1), at(80, 0, 3)), "\t");
		assert_eq!(cells.rects(&doc)[0].w, 30.0);
		assert_eq!(cells.text(at(80, 0, 1), at(80, 0, 5)), "\t  ");
	}

	/// Offsets past the output's last line end at its last cell; a range
	/// from a line's end to the next line's start holds no cell.
	#[test]
	fn ranges_clamp_to_the_output() {
		let (_app, mut mini) = mounted();
		mini.fit(4, 3, |_| unreachable!());
		mini.feed(b"ab\r\ncd");
		let cells = cells(&mini);
		assert_eq!(cells.end(), at(4, 2, 0));
		assert_eq!(cells.text(at(4, 1, 0), cells.end()), "cd");
		assert_eq!(cells.text(at(4, 0, 4), at(4, 1, 0)), "");
	}

	/// Empty lines past two in a row are dropped wherever the run starts and
	/// however the feeds split it; lines holding only SGR or `\r` count as
	/// empty, while spaces or a cursor move end the run.
	#[test]
	fn runs_of_empty_lines_collapse_to_two() {
		let text = |feeds: &[&[u8]]| {
			let (_app, mut mini) = mounted();
			for bytes in feeds {
				mini.feed(bytes);
			}
			mini.text()
		};
		assert_eq!(text(&[b"\r\n\r\n\r\n\r\n\r\na"]), "\n\na\n");
		assert_eq!(text(&[b"a\r\n\r\n\r\n", b"\r\n\x1b[0m\r\n\r", b"\nb"]), "a\n\n\nb\n");
		assert_eq!(text(&[b"a\r\n\r\n\x1b[1;31m\r\n\x1b[m\r\nb"]), "a\n\n\nb\n");
		assert_eq!(text(&[b"a\r\n\r\n\x1b[?25l\r\n\r\n\r\nb"]), "a\n\n\n\n\nb\n");
		assert_eq!(text(&[b"a\r\n\r\n\x1b[2K\r\n\r\n\r\nb"]), "a\n\n\n\n\nb\n");
		let (_app, mut mini) = mounted();
		mini.feed(b"a\r\n\r\n \r\n\r\n\r\nb");
		assert_eq!(mini.lines(), 6, "a line of spaces is content");
	}

	/// A refeed after a reset starts a new run.
	#[test]
	fn clearing_forgets_the_run() {
		let (_app, mut mini) = mounted();
		mini.feed(b"\n\n\n\n");
		mini.clear();
		mini.feed(b"\n\nx");
		assert_eq!(mini.text(), "\n\nx\n");
	}

	/// A stop depends on the column reached *after* wrapping. Changing the
	/// tab or wrap width recomputes it from the stream rather than carrying
	/// the previous row's gap across the wrap.
	#[test]
	fn tab_stops_follow_wrap_and_preference_changes() {
		let (_app, mut mini) = mounted();
		let bytes = b"abcdefg\tX";
		mini.feed(bytes);
		assert_eq!(mini.inner.borrow().screen.cursor(), Some((0, 10)));
		mini.fit(6, 3, |mini| mini.feed(bytes));
		assert_eq!(mini.inner.borrow().screen.cursor(), Some((1, 4)));
		mini.fit(6, 4, |mini| mini.feed(bytes));
		assert_eq!(mini.inner.borrow().screen.cursor(), Some((1, 5)));
	}
}

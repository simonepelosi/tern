//! Selection: which cells the user picked, the text they hold, and word, line
//! and rectangle modes.
//!
//! A selection covers a range of cells addressed by their absolute line number
//! (see the module docs of [`super`]), so it stays on its text while output
//! scrolls it into the scrollback. kitty keeps several selections (for
//! multiple cursors) and stores a selection's ends relative to the viewport;
//! this crate keeps one selection in absolute coordinates instead, which is
//! what a single-cursor terminal needs and what makes "follow the text" free.

use std::ops::Range;

use super::Screen;
use crate::{
	cell::{Cell, OutputTab, Width},
	config::StripTrailingSpaces,
	surface::SurfaceState,
};

/// A cell position, its line counted absolutely (the number of lines ever
/// pushed into the scrollback plus the row, see [`super`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Point {
	/// Absolute line number.
	pub(super) line: u64,
	/// Column.
	pub(super) col:  usize,
}

/// What a drag extends a selection by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectionMode {
	/// Cell by cell.
	#[default]
	Char,
	/// Word by word, crossing wrapped rows.
	Word,
	/// Whole logical lines, wrapped rows included.
	Line,
}

/// A plain press tracks its cell immediately, but selects nothing until the
/// drag leaves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SelectionState {
	None,
	Pressed(Point),
	Range(Selection),
}

impl SelectionState {
	pub(super) const fn extent(self) -> Option<(u64, u64)> {
		match self {
			Self::None => None,
			Self::Pressed(p) => Some((p.line, p.line)),
			Self::Range(range) => Some(range.extent()),
		}
	}

	/// Moves text within `region` (absolute rows). A selection crossing a margin
	/// or losing rows at the far edge no longer describes one contiguous piece
	/// of text.
	pub(super) fn scroll(&mut self, region: Range<u64>, delta: i64) {
		let Some((first, last)) = self.extent() else {
			return;
		};
		if last < region.start || first >= region.end {
			return;
		}
		let kept = if delta < 0 {
			region.start + delta.unsigned_abs()..region.end
		} else {
			region.start..region.end.saturating_sub(delta.unsigned_abs())
		};
		if !kept.contains(&first) || !kept.contains(&last) {
			*self = Self::None;
			return;
		}
		let shift = |p: &mut Point| p.line = p.line.wrapping_add_signed(delta);
		match self {
			Self::Pressed(p) => shift(p),
			Self::Range(s) => {
				shift(&mut s.start);
				shift(&mut s.end);
				shift(&mut s.anchor);
			},
			Self::None => unreachable!(),
		}
	}

	pub(super) const fn range(self) -> Option<Selection> {
		match self {
			Self::Range(range) => Some(range),
			_ => None,
		}
	}
}

/// A selection: the cells it covers and the input that produced them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Selection {
	/// First selected cell in reading order (inclusive).
	pub(super) start:     Point,
	/// Last selected cell in reading order (inclusive).
	pub(super) end:       Point,
	/// The cell the drag started at; [`Screen::extend_selection`] keeps this
	/// end and moves the other one.
	pub(super) anchor:    Point,
	/// What a drag extends by.
	pub(super) mode:      SelectionMode,
	/// Whether the columns are literal on every line (a rectangle
	/// selection).
	pub(super) rectangle: bool,
}

impl Selection {
	/// A selection from `anchor` to `to`, normalized, in `mode`.
	fn new(anchor: Point, to: Point, mode: SelectionMode, rectangle: bool) -> Self {
		Self { start: anchor.min(to), end: anchor.max(to), anchor, mode, rectangle }
	}

	/// The lines the selection covers, first to last (inclusive).
	pub(super) const fn extent(self) -> (u64, u64) {
		(self.start.line, self.end.line)
	}

	/// Inclusive column span selected on absolute line `line` of `len` cells,
	/// or `None` when the selection does not reach that line.
	pub(super) fn span(self, line: u64, len: usize) -> Option<(usize, usize)> {
		if line < self.start.line || line > self.end.line || len == 0 {
			return None;
		}
		let last = len - 1;
		let (from, to) = if self.rectangle {
			(self.start.col.min(self.end.col), self.start.col.max(self.end.col))
		} else if self.start.line == self.end.line {
			(self.start.col, self.end.col)
		} else if line == self.start.line {
			(self.start.col, last)
		} else if line == self.end.line {
			(0, self.end.col)
		} else {
			(0, last)
		};
		(from <= last).then(|| (from, to.min(last)))
	}
}

/// Whether `span` covers the cell at `col`, counting both halves of a wide
/// character when either is inside.
pub(super) fn covers(span: (usize, usize), cells: &[Cell], col: usize) -> bool {
	let inside = |col: usize| (span.0..=span.1).contains(&col);
	inside(col)
		|| match cells[col].width() {
			Width::Narrow => false,
			Width::Wide => inside(col + 1),
			Width::Spacer => col > 0 && inside(col - 1),
		}
}

/// Whether the cell holds no text at all: an erased
/// cell or a printed space. The second cell of a wide character holds the
/// character's other column and so counts as text.
fn cell_is_blank(cell: &Cell) -> bool {
	cell.width() != Width::Spacer
		&& (cell.is_blank() || (cell.ch() == ' ' && cell.output_tab().is_none()))
}

/// Whether the cell's text is only whitespace, which trailing-whitespace
/// stripping removes: a blank cell and the four ASCII whitespace characters.
const fn is_strippable(cell: &Cell) -> bool {
	matches!(cell.ch(), '\0' | ' ' | '\t' | '\n' | '\r')
}

/// Whether a line has no text at all.
fn line_is_empty(line: &crate::cell::Line) -> bool {
	line.cells().iter().all(|cell| cell.is_blank())
}

/// How many cells of `line` hold a character: the
/// cells after the last one with text are padding and never part of a
/// selection. The second column of a wide character belongs to it even though
/// it holds no character of its own.
fn xlimit(line: &crate::cell::Line) -> usize {
	let cells = line.cells();
	let mut len = cells.len();
	while len > 0 {
		let cell = &cells[len - 1];
		if cell.width() == Width::Spacer || cell.ch() != '\0' || cell.has_extra() {
			break;
		}
		len -= 1;
	}
	len
}

/// The columns `from..=to` widened to whole characters: a wide character
/// whose second column is in the range brings its first one along, and one
/// whose first column is in the range keeps its second.
fn whole_characters(cells: &[Cell], from: usize, to: usize) -> (usize, usize) {
	let (mut from, mut to) = whole_tabs(cells, from, to);
	if from > 0
		&& cells
			.get(from)
			.is_some_and(|cell| cell.width() == Width::Spacer)
	{
		from -= 1;
	}
	if cells
		.get(to)
		.is_some_and(|cell| cell.width() == Width::Wide)
		&& cells
			.get(to + 1)
			.is_some_and(|cell| cell.width() == Width::Spacer)
	{
		to += 1;
	}
	(from, to)
}

/// Snap only the two edges, once per selected row; painting its cells
/// needs no search for a tab's other end.
pub(super) fn whole_tabs(cells: &[Cell], from: usize, to: usize) -> (usize, usize) {
	(
		OutputTab::span(cells, from).map_or(from, |s| s.start),
		OutputTab::span(cells, to).map_or(to, |s| s.end - 1),
	)
}

/// The line's cells up to the last one that holds text.
fn limit_without_trailing_whitespace(line: &crate::cell::Line, mut limit: usize) -> usize {
	limit = limit.min(line.cells().len());
	while limit > 0 && is_strippable(&line.cells()[limit - 1]) {
		limit -= 1;
	}
	limit
}

impl Screen {
	fn input_start_grid(&self) -> Option<(usize, u16)> {
		let (below, col) = self.shell.prompt_input?;
		if self.alt_screen() || self.shell.command_running || col >= self.cols {
			return None;
		}
		let row = self.prompt_row()? + below;
		(row < self.rows).then_some((row, col as u16))
	}

	fn input_caret_grid(&self) -> Option<(usize, u16)> {
		if !self.shell_prompt_ready() || self.mouse_reporting() || self.key_flags() != 0 {
			return None;
		}
		let start = self.input_start_grid()?;
		let (row, col) = self.cursor_cell_range();
		let row = usize::try_from(row).ok()?;
		let caret = (row, col + u16::from(self.wrap_pending()));
		(caret >= start).then_some(caret)
	}

	fn input_step_grid(&self, (row, col): (usize, u16), right: bool) -> Option<(usize, u16)> {
		let start = self.input_start_grid()?;
		let line = self.grid.get(row)?;
		if right {
			let width = line.cells().get(usize::from(col))?.width();
			let next = col + if width == Width::Wide { 2 } else { 1 };
			if next == self.cols() && line.wrapped && row + 1 < self.rows {
				return Some((row + 1, 0));
			}
			return (usize::from(next) <= xlimit(line)).then_some((row, next));
		}
		if (row, col) <= start {
			return None;
		}
		let (row, end) = if col == 0 {
			let prev = row.checked_sub(1)?;
			if !self.grid.get(prev).is_some_and(|l| l.wrapped) {
				return None;
			}
			(prev, self.cols())
		} else {
			(row, col)
		};
		let cells = self.grid.get(row)?.cells();
		let col = end - 1;
		let spacer = cells
			.get(usize::from(col))
			.is_some_and(|c| c.width() == Width::Spacer);
		Some((row, col.saturating_sub(u16::from(spacer))))
	}

	/// Caret in a completed shell prompt. A program running its own mouse
	/// or enhanced keyboard protocol handles editing itself.
	#[must_use]
	pub fn input_caret(&self) -> Option<(u16, u16)> {
		let (row, col) = self.input_caret_grid()?;
		let start = self.input_start()?;
		let vis = row + self.scroll.offset;
		(vis < self.rows)
			.then_some((vis as u16, col))
			.filter(|&c| c >= start)
	}

	/// One shell editing step, skipping the second cell of a wide glyph
	/// and crossing soft wraps but never the prompt or a hard line break.
	#[must_use]
	pub fn input_step(&self, (row, col): (u16, u16), right: bool) -> Option<(u16, u16)> {
		if usize::from(row) >= self.rows {
			return None;
		}
		let start = self.input_start()?;
		if !right && (row, col) <= start {
			return None;
		}
		let grid_row = usize::from(row).checked_sub(self.scroll.offset)?;
		let (next_row, next_col) = self.input_step_grid((grid_row, col), right)?;
		let vis = next_row + self.scroll.offset;
		(vis < self.rows).then_some((vis as u16, next_col))
	}

	/// Signed number of arrows to a click in the live command. A click in
	/// a wide glyph lands at its start, not in the spacer.
	#[must_use]
	pub fn input_distance(&self, to: (u16, u16)) -> Option<i32> {
		let _ = self.input_caret()?;
		if to < self.input_start()? || usize::from(to.0) >= self.rows {
			return None;
		}
		self.input_distance_range((self.range_row(usize::from(to.0)), to.1))
	}

	/// Range-row counterpart of [`Self::input_distance`] without viewport
	/// row truncation when hidden covered rows keep the prompt in view while
	/// scrolled back.
	#[must_use]
	pub fn input_distance_range(&self, to: (i64, u16)) -> Option<i32> {
		if !self.modes.show_cursor {
			return None;
		}
		let mut at = self.input_caret_grid()?;
		let start = self.input_start_grid()?;
		let to_row = usize::try_from(to.0).ok()?;
		if to_row >= self.rows {
			return None;
		}
		let mut to = (to_row, to.1);
		if to < start {
			return None;
		}
		let line = self.grid.get(to.0)?;
		if line
			.cells()
			.get(usize::from(to.1))
			.is_some_and(|c| c.width() == Width::Spacer)
		{
			to.1 = to.1.saturating_sub(1);
		}
		let right = to > at;
		let mut steps = 0;
		while at != to {
			at = self.input_step_grid(at, right)?;
			steps += if right { 1 } else { -1 };
			if (right && at > to) || (!right && at < to) {
				return None;
			}
		}
		Some(steps)
	}

	/// Selects the cells from `from` to `to` (visible (row, column), either
	/// order, both inclusive). `from` becomes the anchor a later
	/// [`extend_selection`](Self::extend_selection) keeps.
	pub fn select(&mut self, from: (u16, u16), to: (u16, u16)) {
		self.select_at(self.point(from), self.point(to));
	}

	/// Range-row counterpart of [`Self::select`] for layouts with hidden
	/// covered rows.
	pub fn select_range(&mut self, from: (i64, u16), to: (i64, u16)) {
		self.select_at(self.point_at_range(from), self.point_at_range(to));
	}

	fn select_at(&mut self, anchor: Point, to: Point) {
		self.set_selection(Some(Selection::new(anchor, to, SelectionMode::Char, false)));
	}

	/// Makes `selection` the selection, taking a new [`Screen::version`]
	/// when it differs.
	pub(super) fn set_selection(&mut self, selection: Option<Selection>) {
		let state = selection.map_or(SelectionState::None, SelectionState::Range);
		if self.selection != state {
			self.selection = state;
			self.touch();
		}
	}

	/// Anchors a mouse drag on the text under the press without selecting a cell
	/// yet.
	pub fn begin_selection(&mut self, at: (u16, u16)) {
		self.begin_selection_at(self.point(at));
	}

	/// Range-row counterpart of [`Self::begin_selection`].
	pub fn begin_selection_range(&mut self, at: (i64, u16)) {
		self.begin_selection_at(self.point_at_range(at));
	}

	fn begin_selection_at(&mut self, at: Point) {
		self.clear_selection();
		self.selection = SelectionState::Pressed(at);
	}

	/// Releases a plain click's unused anchor; a drag keeps its selected text.
	pub const fn finish_selection(&mut self) {
		if matches!(self.selection, SelectionState::Pressed(_)) {
			self.selection = SelectionState::None;
		}
	}

	/// Selects a rectangle of cells between `a` and `b` (either order): the
	/// columns of the two points are literal on every line between their
	/// rows, a rectangle selection.
	pub fn select_rectangle(&mut self, a: (u16, u16), b: (u16, u16)) {
		self.select_rectangle_at(self.point(a), self.point(b));
	}

	/// Range-row counterpart of [`Self::select_rectangle`].
	pub fn select_rectangle_range(&mut self, a: (i64, u16), b: (i64, u16)) {
		self.select_rectangle_at(self.point_at_range(a), self.point_at_range(b));
	}

	fn select_rectangle_at(&mut self, anchor: Point, to: Point) {
		self.set_selection(Some(Selection::new(anchor, to, SelectionMode::Char, true)));
	}

	/// Whether the selection is a rectangle (see
	/// [`select_rectangle`](Self::select_rectangle)).
	#[must_use]
	pub fn is_rectangle_selection(&self) -> bool {
		self.selection.range().is_some_and(|s| s.rectangle)
	}

	/// Moves the selection's loose end to `to`, extending by `mode` and
	/// keeping the anchor set by the last
	/// [`begin_selection`](Self::begin_selection), [`select`](Self::select),
	/// [`select_word`](Self::select_word), [`select_line`](Self::select_line)
	/// or [`select_rectangle`](Self::select_rectangle).
	pub fn extend_selection(&mut self, to: (u16, u16), mode: SelectionMode) {
		self.extend_selection_at(self.point(to), mode);
	}

	/// Range-row counterpart of [`Self::extend_selection`].
	pub fn extend_selection_range(&mut self, to: (i64, u16), mode: SelectionMode) {
		self.extend_selection_at(self.point_at_range(to), mode);
	}

	fn extend_selection_at(&mut self, to: Point, mode: SelectionMode) {
		let (anchor, rectangle) = match self.selection {
			SelectionState::Pressed(anchor) if anchor != to => (anchor, false),
			SelectionState::Range(range) => (range.anchor, range.rectangle),
			// A click, or the selected text was overwritten during the drag.
			_ => return,
		};
		let extended = match mode {
			SelectionMode::Char => Selection::new(anchor, to, mode, rectangle),
			SelectionMode::Word => {
				let (a, b) = self.word_extent(anchor, to);
				Selection { start: a.min(b), end: a.max(b), anchor, mode, rectangle }
			},
			SelectionMode::Line => {
				let (a, b) = self.line_extent(anchor.line.min(to.line), anchor.line.max(to.line));
				Selection { start: a.min(b), end: a.max(b), anchor, mode, rectangle }
			},
		};
		self.set_selection(Some(extended));
	}

	/// Selects the word at the visible (row, column), following wrapped rows;
	/// on a cell that is not part of a word, selects just that cell.
	pub fn select_word(&mut self, at: (u16, u16)) {
		self.select_word_at(self.point(at));
	}

	/// Range-row counterpart of [`Self::select_word`].
	pub fn select_word_range(&mut self, at: (i64, u16)) {
		self.select_word_at(self.point_at_range(at));
	}

	fn select_word_at(&mut self, at: Point) {
		let selection = match self.word_range_at(at, at) {
			Some((start, end)) => {
				Selection { start, end, anchor: start, mode: SelectionMode::Word, rectangle: false }
			},
			None => Selection::new(at, at, SelectionMode::Word, false),
		};
		self.set_selection(Some(selection));
	}

	/// Selects the whole logical line (wrapped rows included) at visible
	/// `row`, without its leading and trailing blanks.
	pub fn select_line(&mut self, row: u16) {
		self.select_line_abs(self.abs_row(self.clamp_row(row)));
	}

	/// Range-row counterpart of [`Self::select_line`].
	pub fn select_line_range(&mut self, row: i64) {
		self.select_line_abs(self.abs_of_range(self.clamp_range_row(row)));
	}

	fn select_line_abs(&mut self, line: u64) {
		let (start, end) = self.line_extent(line, line);
		self.set_selection(Some(Selection {
			start,
			end,
			anchor: start,
			mode: SelectionMode::Line,
			rectangle: false,
		}));
	}

	/// Selects everything kept: the scrollback and the screen (on the
	/// alternate screen only the screen, which has no scrollback), from the
	/// first line holding text to the last. The anchor row of a closed surface
	/// holds that surface's. Drops the selection when no line holds any; true
	/// when something is selected.
	pub fn select_all(&mut self) -> bool {
		let top = if self.alt_screen() {
			self.scroll.pushed
		} else {
			self.scroll.pushed - self.scroll.history.len() as u64
		};
		let bottom = self.scroll.pushed + self.grid.len() as u64;
		let output = |abs: u64| {
			self
				.line_at_abs(abs)
				.and_then(|line| self.tsp.surfaces.get(line.surface?))
				.is_some_and(|s| s.state() == SurfaceState::Closed && !s.doc().is_empty())
		};
		let holds_text =
			|abs: &u64| self.line_at_abs(*abs).is_some_and(|l| !line_is_empty(l)) || output(*abs);
		let (Some(first), Some(last)) =
			((top..bottom).find(holds_text), (top..bottom).rev().find(holds_text))
		else {
			self.set_selection(None);
			return false;
		};
		let start = Point { line: first, col: 0 };
		let col = if output(last) {
			self.cols - 1
		} else {
			self.trimmed_range(last).1
		};
		let end = Point { line: last, col };
		self.set_selection(Some(Selection {
			start,
			end,
			anchor: start,
			mode: SelectionMode::Char,
			rectangle: false,
		}));
		true
	}

	/// Drops the selection.
	pub fn clear_selection(&mut self) {
		self.set_selection(None);
	}

	/// The selection's first and last cell as (visible row, column), the
	/// rows counted from the viewport's top: negative above it, `rows()` and
	/// more below it. `None` without a selection.
	#[must_use]
	pub fn selection_ends(&self) -> Option<((i64, u16), (i64, u16))> {
		let selection = self.selection.range()?;
		let top = self.abs_row(0).cast_signed();
		let end = |p: Point, left: bool| {
			let span = self
				.line_at_abs(p.line)
				.and_then(|line| OutputTab::span(line.cells(), p.col));
			let col = span.map_or(p.col, |span| if left { span.start } else { span.end - 1 });
			(p.line.cast_signed() - top, u16::try_from(col.min(self.cols - 1)).unwrap_or(u16::MAX))
		};
		let left = !selection.rectangle || selection.start.col <= selection.end.col;
		Some((end(selection.start, left), end(selection.end, !left)))
	}

	/// Moves one end of the selection (its first cell with `start`, else its
	/// last) to visible `to`, keeping the other end on its text, cell by
	/// cell: a touch handle's drag. The ends trade places when they cross.
	/// Returns whether the moved end is now the first cell; without a
	/// selection, selects `to` alone.
	pub fn move_selection_end(&mut self, start: bool, to: (u16, u16)) -> bool {
		let to_point = self.point(to);
		self.move_selection_end_at(start, to_point)
	}

	/// Range-row counterpart of [`Self::move_selection_end`] for layouts with
	/// hidden covered rows.
	pub fn move_selection_end_range(&mut self, start: bool, to: (i64, u16)) -> bool {
		let to_point = self.point_at_range(to);
		self.move_selection_end_at(start, to_point)
	}

	fn move_selection_end_at(&mut self, start: bool, to: Point) -> bool {
		let Some(selection) = self.selection.range() else {
			self.select_at(to, to);
			return start;
		};
		let fixed = if start {
			selection.end
		} else {
			selection.start
		};
		self.set_selection(Some(Selection::new(fixed, to, SelectionMode::Char, false)));
		to < fixed || (to == fixed && start)
	}

	/// Whether anything is selected (without extracting its text).
	#[must_use]
	pub const fn has_selection(&self) -> bool {
		self.selection.range().is_some()
	}

	/// The selected text: wrapped rows join without a newline, other rows end
	/// in one. Trailing whitespace is kept, stripped or kept for rectangle
	/// selections according to `strip_trailing_spaces`.
	#[must_use]
	pub fn selection_text(&self) -> Option<String> {
		let selection = self.selection.range()?;
		let strip = match self.config.strip_trailing_spaces {
			StripTrailingSpaces::Never => false,
			StripTrailingSpaces::Always => true,
			StripTrailingSpaces::Smart => !selection.rectangle,
		};
		let rows = self.text_for_range(selection, true, strip);
		if rows.is_empty() {
			return None;
		}
		Some(rows.concat())
	}

	/// The selected text as one string per line:
	/// `insert_newlines` ends every line but the last with a newline, and
	/// `strip_trailing_whitespace` removes trailing whitespace from lines that
	/// are not continued on the next one (wrapped spaces belong to the text).
	#[must_use]
	pub fn text_for_selection(
		&self,
		insert_newlines: bool,
		strip_trailing_whitespace: bool,
	) -> Vec<String> {
		self.selection.range().map_or_default(|selection| {
			self.text_for_range(selection, insert_newlines, strip_trailing_whitespace)
		})
	}

	/// The text of the cells `selection` covers, one string per line. The rows
	/// below the last one holding selected text are dropped, a line ends in a
	/// newline unless the next row continues it (so wrapped rows join), and
	/// lines no longer kept contribute nothing. A surface anchor row the
	/// selection touches contributes the surface's whole text.
	pub(super) fn text_for_range(
		&self,
		selection: Selection,
		insert_newlines: bool,
		strip: bool,
	) -> Vec<String> {
		let hidden = self.covered_block_ranges();
		let (first, last) = selection.extent();
		// A selection may reach into blank rows below the content, which
		// contribute no text.
		let mut y_limit = last;
		while y_limit > first && !self.row_has_selected_text(selection, y_limit, &hidden) {
			y_limit -= 1;
		}
		let mut out = Vec::new();
		for abs in first..=y_limit {
			if abs_in_ranges(&hidden, abs) {
				continue;
			}
			let Some(line) = self.line_at_abs(abs) else {
				continue;
			};
			// A block occupies the whole row even when its anchor has no
			// cells. A drag from its lower half starts at the last column.
			let len = line.cells().len();
			let columns = if line.surface.is_some() {
				self.cols
			} else {
				len.max(1)
			};
			let Some((from, to)) = selection.span(abs, columns) else {
				continue;
			};
			if let Some(surface) = line.surface.and_then(|key| self.tsp.surfaces.get(key)) {
				// A lens block reads as its output, not its native view.
				let mut text = surface.block_text().unwrap_or_else(|| surface.doc().text());
				if !insert_newlines || abs == y_limit {
					text.truncate(text.trim_end_matches('\n').len());
				} else if !text.ends_with('\n') {
					text.push('\n');
				}
				out.push(text);
				continue;
			}
			// The range is clamped to the cells that hold text and widened to
			// whole characters.
			let width = xlimit(line);
			let (from, to) = whole_characters(line.cells(), from, to);
			let x_start = from.min(width);
			let mut x_limit = (to + 1).min(width);
			// A space at the wrap boundary belongs to the text that continues
			// on the next row, so it is never stripped.
			let continued = x_limit == len && line.wrapped;
			let mut only_whitespace = false;
			if strip && !continued {
				let trimmed = limit_without_trailing_whitespace(line, x_limit);
				if trimmed != x_limit {
					x_limit = trimmed;
					only_whitespace = trimmed <= x_start;
				}
			}
			let add_newline = insert_newlines && abs != y_limit && !line.wrapped;
			if x_limit <= x_start && (only_whitespace || line_is_empty(line)) {
				out.push(if add_newline {
					"\n".to_owned()
				} else {
					String::new()
				});
				continue;
			}
			let mut text = String::new();
			for col in x_start..x_limit {
				match line.cells()[col].output_tab() {
					Some(OutputTab::Head(_)) => text.push('\t'),
					Some(OutputTab::Tail(_)) => {},
					None => line.push_text(col, &mut text),
				}
			}
			if add_newline {
				text.push('\n');
			}
			out.push(text);
		}
		out
	}

	/// Whether any cell the selection covers on absolute line `abs` holds
	/// text.
	fn row_has_selected_text(&self, selection: Selection, abs: u64, hidden: &[(u64, u64)]) -> bool {
		if abs_in_ranges(hidden, abs) {
			return false;
		}
		let Some(line) = self.line_at_abs(abs) else {
			return false;
		};
		if line
			.surface
			.is_some_and(|key| self.tsp.surfaces.get(key).is_some())
		{
			return selection.span(abs, self.cols).is_some();
		}
		let Some((from, to)) = selection.span(abs, line.cells().len().max(1)) else {
			return false;
		};
		let (from, to) = whole_characters(line.cells(), from, to);
		let to = to.min(xlimit(line).saturating_sub(1));
		(from..=to).any(|col| line.cells().get(col).is_some_and(|cell| !cell.is_blank()))
	}

	/// Clears the selection when the live grid row `row` is inside it; called
	/// before a line is written or erased.
	pub(super) fn clear_selection_on_line(&mut self, row: usize) {
		if row >= self.rows {
			return;
		}
		let abs = self.scroll.pushed + row as u64;
		if self.selection.range().is_some_and(|s| {
			let (first, last) = s.extent();
			first <= abs && abs <= last
		}) {
			self.set_selection(None);
		}
	}

	/// Drops a selection whose last line has been evicted from the
	/// scrollback: its text is gone, so the selection cannot be shown or
	/// copied any more.
	pub(super) fn forget_evicted_selection(&mut self) {
		let Some((_, last)) = self.selection.extent() else {
			return;
		};
		let oldest = self.scroll.pushed - self.scroll.history.len() as u64;
		if last < oldest {
			self.set_selection(None);
		}
	}

	/// Viewport-relative `row`, including a pixel-scrolled view's partial
	/// last row, clamped to the live buffer's end.
	fn clamp_row(&self, row: u16) -> usize {
		usize::from(row).min(self.rows + self.scroll.offset - 1)
	}

	/// The absolute point of a visible (row, column), clamped to the grid.
	pub(super) fn point(&self, (row, col): (u16, u16)) -> Point {
		Point { line: self.abs_row(self.clamp_row(row)), col: usize::from(col).min(self.cols - 1) }
	}

	/// Clamps range `row` into the active screen's kept lines.
	fn clamp_range_row(&self, row: i64) -> i64 {
		let min = if self.alt_screen() {
			0
		} else {
			-(self.scroll.history.len() as i64)
		};
		let max = (self.rows as i64).saturating_sub(1);
		row.clamp(min, max)
	}

	/// The absolute point of a range (row, column), clamped to the active
	/// screen's kept lines.
	fn point_at_range(&self, (row, col): (i64, u16)) -> Point {
		Point {
			line: self.abs_of_range(self.clamp_range_row(row)),
			col:  usize::from(col).min(self.cols - 1),
		}
	}

	/// The first and last cell of the logical line containing absolute line
	/// `line`, blanks trimmed from the first and last row.
	fn line_extent(&self, line: u64, other: u64) -> (Point, Point) {
		let mut first = line;
		while first > 0 && self.line_at_abs(first - 1).is_some_and(|l| l.wrapped) {
			first -= 1;
		}
		let mut last = other.max(line);
		while self.line_at_abs(last).is_some_and(|l| l.wrapped)
			&& self.line_at_abs(last + 1).is_some()
		{
			last += 1;
		}
		if first > last {
			last = first;
		}
		let (start_col, _) = self.trimmed_range(first);
		let (_, end_col) = self.trimmed_range(last);
		(Point { line: first, col: start_col }, Point { line: last, col: end_col })
	}

	/// The first and last cell of absolute line `line` that hold text, as
	/// columns.
	fn trimmed_range(&self, line: u64) -> (usize, usize) {
		let Some(line) = self.line_at_abs(line) else {
			return (0, 0);
		};
		let mut x_limit = line.cells().len();
		while x_limit > 0 && cell_is_blank(&line.cells()[x_limit - 1]) {
			x_limit -= 1;
		}
		let mut x_start = 0;
		while x_start < x_limit && cell_is_blank(&line.cells()[x_start]) {
			x_start += 1;
		}
		(x_start, x_limit.saturating_sub(1))
	}

	/// The word `a` and `b` are in, together with everything between them:
	/// word selection dragged from one word to another covers both whole words
	/// and the space between them.
	fn word_extent(&self, a: Point, b: Point) -> (Point, Point) {
		let (first, last) = if a <= b { (a, b) } else { (b, a) };
		let start = self
			.word_range_at(first, first)
			.map_or(first, |(start, _)| start.min(first));
		let end = match self.word_range_at(last, last) {
			Some((_, end)) => end.max(last),
			None => last,
		};
		(start, end)
	}

	/// The cells of the word around `p`, walking back from `from` and forward
	/// from `to` across wrapped rows, or `None` when the cell at `to` is not
	/// part of a word. A plain-text URL is one word, whatever its characters.
	fn word_range_at(&self, from: Point, to: Point) -> Option<(Point, Point)> {
		if from == to
			&& let Some(url) = self.url_range_at(to)
		{
			return Some(url);
		}
		if !self.extends_word(to.line, to.col, false) {
			return None;
		}
		let mut start = from.min(to);
		while start.col > 0 || self.can_cross_up(start.line) {
			let Some(prev) = self.prev_point(start) else {
				break;
			};
			if !self.extends_word(prev.line, prev.col, false) {
				break;
			}
			start = prev;
		}
		let mut end = to;
		while let Some(next) = self.next_point(end) {
			if !self.extends_word(next.line, next.col, true) {
				break;
			}
			end = next;
		}
		Some((start, end))
	}

	/// Whether the word can continue on the row above `line` (the row is
	/// wrapped).
	fn can_cross_up(&self, line: u64) -> bool {
		line > 0 && self.line_at_abs(line - 1).is_some_and(|l| l.wrapped)
	}

	/// Whether the cell at (`line`, `col`) may be part of a word. `forward` uses
	/// `select_by_word_characters_forward` when configured, as kitty does.
	fn extends_word(&self, line: u64, col: usize, forward: bool) -> bool {
		let Some(line) = self.line_at_abs(line) else {
			return false;
		};
		let Some(cell) = Self::owner_cell(line.cells(), col) else {
			return false;
		};
		let ch = cell.ch();
		if cell.width() == Width::Spacer || cell.is_blank() {
			return false;
		}
		if ch.is_alphanumeric() || self.opt_word_char(ch, forward) {
			return true;
		}
		// Pass ':' from '://' so that common URLs are one word.
		ch == ':'
			&& Self::cell_char(line.cells(), col + 1) == Some('/')
			&& Self::cell_char(line.cells(), col + 2) == Some('/')
	}

	/// Whether `ch` is one of `select_by_word_characters`, or of
	/// `select_by_word_characters_forward` when extending forwards (a
	/// non-empty forward set replaces the normal one).
	fn opt_word_char(&self, ch: char, forward: bool) -> bool {
		if forward && !self.config.word_characters_forward.is_empty() {
			return self.config.word_characters_forward.contains(ch);
		}
		self.config.word_characters.contains(ch)
	}

	/// The cell holding the character at `col`, i.e. the wide character's
	/// first cell when `col` is its second column.
	fn owner_cell(cells: &[Cell], col: usize) -> Option<&Cell> {
		let cell = cells.get(col)?;
		if cell.width() == Width::Spacer {
			cells.get(col.checked_sub(1)?)
		} else {
			Some(cell)
		}
	}

	/// The character at `col`, or `'\0'` beyond the line's cells.
	pub(super) fn cell_char(cells: &[Cell], col: usize) -> Option<char> {
		cells.get(col).map(|cell| cell.ch())
	}

	/// The cell before `p` in reading order, crossing only wrapped breaks.
	fn prev_point(&self, p: Point) -> Option<Point> {
		if p.col > 0 {
			let mut col = p.col - 1;
			// The second column of a wide character is not a character of its
			// own.
			if self
				.line_at_abs(p.line)?
				.cells()
				.get(col)
				.is_some_and(|c| c.width() == Width::Spacer)
				&& col > 0
			{
				col -= 1;
			}
			return Some(Point { col, ..p });
		}
		let line = p.line.checked_sub(1)?;
		let prev = self.line_at_abs(line)?;
		prev
			.wrapped
			.then(|| Point { line, col: prev.cells().len().saturating_sub(1) })
	}

	/// The cell after `p` in reading order, crossing only wrapped breaks.
	fn next_point(&self, p: Point) -> Option<Point> {
		let line = self.line_at_abs(p.line)?;
		let step = if line
			.cells()
			.get(p.col)
			.is_some_and(|c| c.width() == Width::Wide)
			&& line
				.cells()
				.get(p.col + 1)
				.is_some_and(|c| c.width() == Width::Spacer)
		{
			2
		} else {
			1
		};
		if p.col + step < line.cells().len() {
			return Some(Point { col: p.col + step, ..p });
		}
		(line.wrapped && self.line_at_abs(p.line + 1).is_some())
			.then_some(Point { line: p.line + 1, col: 0 })
	}
}

/// Whether `abs` falls inside any sorted half-open `[start, end)` interval.
fn abs_in_ranges(ranges: &[(u64, u64)], abs: u64) -> bool {
	let i = ranges.partition_point(|r| r.1 <= abs);
	ranges.get(i).is_some_and(|r| abs >= r.0 && abs < r.1)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::config::Config;

	/// A `cols`×`rows` screen fed `input`.
	fn screen(cols: u16, rows: u16, input: &str) -> Screen {
		let mut screen = Screen::new(cols, rows);
		screen.feed(input.as_bytes());
		screen
	}

	/// Visible row `row` as text.
	fn text(screen: &Screen, row: u16) -> String {
		screen.runs(row).into_iter().map(|run| run.text).collect()
	}

	fn output_screen(cols: u16, rows: u16, width: u8, bytes: &[u8]) -> Screen {
		let mut s = Screen::with_config(cols, rows, Config {
			output_tab_width: std::num::NonZeroU8::new(width),
			..Config::default()
		});
		s.feed(bytes);
		s
	}

	#[test]
	fn output_tabs_drag_and_rectangle_select_whole_characters() {
		let mut s = output_screen(16, 2, 3, b" \t\t abc\r\nx\tq");
		assert_eq!(text(&s, 0), "       abc");
		s.begin_selection((0, 5));
		s.extend_selection((0, 4), SelectionMode::Char);
		assert_eq!(s.selection_text().as_deref(), Some("\t"));
		assert_eq!(s.selection_ends(), Some(((0, 3), (0, 5))));
		let runs = s.runs(0);
		let selected = runs.iter().find(|r| r.selected).expect("tab highlighted");
		assert_eq!((selected.col, selected.cols, selected.text.as_str()), (3, 3, "   "));
		s.extend_selection((0, 2), SelectionMode::Char);
		assert_eq!(s.selection_text().as_deref(), Some("\t\t"));
		s.select_rectangle((1, 2), (0, 2));
		assert_eq!(s.selection_text().as_deref(), Some("\t\n\t"));
		s.select((0, 0), (0, 6));
		assert_eq!(s.selection_text().as_deref(), Some(" \t\t "));
	}

	#[test]
	fn output_tabs_dissolve_on_partial_write_erase_and_shift() {
		let mut s = output_screen(16, 1, 4, b"\t\t\tX");
		// Visually identical space over the first HT; erase one cell of the
		// second. Neither of the fragments may copy as a tab.
		s.feed(b"\x1b[3G \x1b[7G\x1b[X");
		s.select((0, 1), (0, 11));
		assert_eq!(s.selection_text().as_deref(), Some("       \t"));
		// Insert before the intact third tab: it moves with its cells.
		s.feed(b"\x1b[9G\x1b[@");
		s.select((0, 10), (0, 10));
		assert_eq!(s.selection_ends(), Some(((0, 9), (0, 12))));
		assert_eq!(s.selection_text().as_deref(), Some("\t"));
		// Delete from the middle and insert a space back into its place.
		// Rejoining matching-looking cells must not resurrect the HT.
		s.feed(b"\x1b[11G\x1b[P\x1b[@ ");
		s.select((0, 9), (0, 12));
		assert_eq!(s.selection_text().as_deref(), Some("    "));
	}

	#[test]
	fn output_tabs_use_custom_stops_without_claiming_spaces_or_cursor_motion() {
		let mut s = output_screen(20, 3, 3, b"\x1b[3g\x1b[13G\x1bH\r\tZ\r\n\x1b[IZ\r\n   \r\tZ");
		s.select((0, 7), (0, 7));
		assert_eq!(s.selection_ends(), Some(((0, 0), (0, 11))));
		assert_eq!(s.selection_text().as_deref(), Some("\t"));
		s.select((1, 7), (1, 7));
		assert_eq!(s.selection_text().as_deref(), Some(" "));
		s.select((2, 1), (2, 1));
		assert_eq!(s.selection_text().as_deref(), Some(" "));
	}

	#[test]
	fn output_tabs_extend_configured_stops_on_resize_and_allow_long_custom_spans() {
		let mut s = output_screen(6, 1, 3, b"");
		s.resize(400, 1);
		s.feed(b"\x1b[8G\tX");
		s.select((0, 8), (0, 8));
		assert_eq!(s.selection_ends(), Some(((0, 7), (0, 8))));
		s.feed(b"\x1b[2K\x1b[3g\x1b[321G\x1bH\r\t");
		s.select((0, 297), (0, 297));
		assert_eq!(s.selection_text().as_deref(), Some("\t"));
		assert_eq!(s.selection_ends(), Some(((0, 0), (0, 319))));
	}

	#[test]
	fn output_tab_survives_pending_wrap_and_a_one_column_view() {
		let mut s = output_screen(4, 2, 3, b"abcd\tZ");
		assert_eq!(text(&s, 1), "   Z");
		s.select((0, 0), (1, 3));
		assert_eq!(s.selection_text().as_deref(), Some("abcd\tZ"));
		let mut s = output_screen(1, 2, 3, b"\tX");
		s.select((0, 0), (1, 0));
		assert_eq!(s.selection_text().as_deref(), Some("\tX"));
	}

	#[test]
	fn output_tabs_select_as_tabs_from_packed_scrollback() {
		let mut s = output_screen(12, 1, 4, b"\t \tZ\r\n");
		for _ in 0..2 * crate::screen::scrollback::PAGE {
			s.feed(b"z\r\n");
		}
		let mut restored = output_screen(12, 1, 4, b"");
		restored
			.restore_history(&s.save_history())
			.expect("packed rows");
		restored.scroll_display(i32::MAX);
		restored.select((0, 2), (0, 6));
		assert_eq!(restored.selection_text().as_deref(), Some("\t \t"));
		assert_eq!(restored.selection_ends(), Some(((0, 0), (0, 7))));
	}

	#[test]
	fn partial_row_below_the_viewport_remains_drawable_and_selectable() {
		let mut s = screen(10, 2, "first\r\nsecond\r\nthird\r\nfourth");
		s.scroll_display(1);
		let runs = s.runs(2);
		assert_eq!(runs.iter().map(|r| r.text.as_str()).collect::<String>(), "fourth");
		s.select((2, 0), (2, 5));
		assert_eq!(s.selection_text().as_deref(), Some("fourth"));
		assert!(s.runs(2).iter().all(|r| r.selected));
		s.scroll_display(-1);
		assert!(s.runs(2).is_empty(), "no extra row beyond the live buffer");
	}

	#[test]
	fn select_all_takes_the_scrollback_and_the_screen_up_to_the_last_text() {
		let mut s = screen(10, 3, "one\r\ntwo\r\nthree\r\nfour\r\n");
		assert!(s.select_all());
		assert_eq!(s.selection_text().as_deref(), Some("one\ntwo\nthree\nfour"));
		// Scrolled back, the same text.
		s.scroll_display(1);
		assert!(s.select_all());
		assert_eq!(s.selection_text().as_deref(), Some("one\ntwo\nthree\nfour"));
		// The alternate screen has no scrollback: its rows alone.
		s.scroll_display(-1);
		s.feed(b"\x1b[?1049h\x1b[2J\x1b[Hfull\r\nscreen");
		assert!(s.select_all());
		assert_eq!(s.selection_text().as_deref(), Some("full\nscreen"));
		let mut blank = screen(10, 3, "");
		assert!(!blank.select_all());
		assert_eq!(blank.selection_text(), None);
	}

	#[test]
	fn word_selection_follows_the_configured_characters() {
		let mut s = screen(30, 1, "cat (src/main.rs) ok");
		s.select_word((0, 8));
		assert_eq!(s.selection_text().as_deref(), Some("src/main.rs"));
		// A cell that is not part of a word is selected on its own.
		s.select_word((0, 4));
		assert_eq!(s.selection_text().as_deref(), Some("("));
		// ':' of '://' counts, so URLs are one word.
		let mut s = screen(30, 1, "see http://moo.com/x now");
		s.select_word((0, 10));
		assert_eq!(s.selection_text().as_deref(), Some("http://moo.com/x"));
	}

	#[test]
	fn word_characters_forward_replaces_the_normal_set() {
		let mut s = screen(10, 1, "a-b");
		s.select_word((0, 0));
		assert_eq!(s.selection_text().as_deref(), Some("a-b"));
		// With a forward set that does not list '-', the word stops there.
		let config = Config { word_characters_forward: "x".to_owned(), ..Config::default() };
		let mut s = Screen::with_config(10, 1, config);
		s.feed(b"a-b");
		s.select_word((0, 0));
		assert_eq!(s.selection_text().as_deref(), Some("a"));
	}

	#[test]
	fn word_selection_crosses_wrapped_rows() {
		let mut s = screen(5, 3, "longword");
		assert_eq!(text(&s, 0), "longw");
		s.select_word((1, 2));
		assert_eq!(s.selection_text().as_deref(), Some("longword"));
	}

	#[test]
	fn line_selection_takes_the_whole_logical_line() {
		let mut s = screen(5, 5, "hello world\r\nnext ");
		s.select_line(2);
		assert_eq!(s.selection_text().as_deref(), Some("hello world"));
		s.select_line(3);
		assert_eq!(s.selection_text().as_deref(), Some("next"));
	}

	#[test]
	fn clicking_a_command_counts_glyphs_across_wraps_but_not_prompt_or_output() {
		let screen = screen(8, 4, "out\r\n\x1b]133;A\x07$ \x1b]133;B\x07a界bcdef");
		assert_eq!(screen.input_distance((1, 2)), Some(-7));
		assert_eq!(screen.input_distance((1, 4)), Some(-6));
		assert_eq!(screen.input_distance((1, 1)), None);
		assert_eq!(screen.input_distance((0, 0)), None);
		assert_eq!(screen.input_distance((2, 5)), None);
	}

	#[test]
	fn extend_selection_by_character_word_and_line() {
		let mut s = screen(20, 2, "alpha beta gamma");
		s.select((0, 0), (0, 0));
		s.extend_selection((0, 11), SelectionMode::Char);
		assert_eq!(s.selection_text().as_deref(), Some("alpha beta g"));
		s.select_word((0, 0));
		s.extend_selection((0, 11), SelectionMode::Word);
		assert_eq!(s.selection_text().as_deref(), Some("alpha beta gamma"));
		s.extend_selection((0, 11), SelectionMode::Line);
		assert_eq!(s.selection_text().as_deref(), Some("alpha beta gamma"));
		s.select((0, 11), (0, 11));
		s.extend_selection((0, 0), SelectionMode::Word);
		assert_eq!(s.selection_text().as_deref(), Some("alpha beta gamma"));
	}

	#[test]
	fn a_moved_end_keeps_the_other_and_crosses_it() {
		let mut s = screen(20, 2, "alpha beta gamma");
		s.select_word((0, 6));
		assert_eq!(s.selection_ends(), Some(((0, 6), (0, 9))));
		assert!(!s.move_selection_end(false, (0, 13)));
		assert_eq!(s.selection_text().as_deref(), Some("beta gam"));
		// Dragged past the fixed start, the end becomes the first cell.
		assert!(s.move_selection_end(false, (0, 0)));
		assert_eq!(s.selection_text().as_deref(), Some("alpha b"));
	}

	#[test]
	fn rectangle_selection_takes_literal_columns() {
		let mut s = screen(8, 4, "abcdefgh\r\nijklmnop\r\nqrstuvwx\r\nyz012345");
		s.select_rectangle((1, 2), (2, 5));
		assert!(s.is_rectangle_selection());
		assert_eq!(s.selection_text().as_deref(), Some("klmn\nstuv"));
		let selected: String = s
			.runs(1)
			.into_iter()
			.filter(|run| run.selected)
			.map(|run| run.text)
			.collect();
		assert_eq!(selected, "klmn");
	}

	#[test]
	fn selection_text_joins_wrapped_rows_and_strips_trailing_whitespace() {
		// A space at a wrap boundary belongs to the text.
		let mut s = screen(5, 5, "1234 5");
		s.select((0, 0), (4, 4));
		assert_eq!(s.text_for_selection(true, true), ["1234 ", "5"]);
		assert_eq!(s.text_for_selection(false, true), ["1234 ", "5"]);
		let mut s = screen(5, 5, "ab   cd");
		s.select((0, 0), (1, 3));
		assert_eq!(s.text_for_selection(true, false).concat(), "ab   cd");
		assert_eq!(s.text_for_selection(true, true).concat(), "ab   cd");
		// Lines below the last one holding selected text are dropped, and a
		// blank line in the middle keeps its newline.
		let mut s = screen(5, 5, "ab        cd");
		s.select((0, 0), (3, 4));
		assert_eq!(s.text_for_selection(true, false), ["ab   ", "     ", "cd"]);
		let mut s = screen(5, 5, "a\r\n\r\nb");
		s.select((0, 0), (4, 4));
		assert_eq!(s.selection_text().as_deref(), Some("a\n\nb"));
	}

	#[test]
	fn strip_trailing_spaces_config_applies_to_character_selections_only() {
		let mut s = screen(5, 2, "ab   \r\ncd");
		s.select_rectangle((0, 0), (0, 4));
		assert_eq!(s.selection_text().as_deref(), Some("ab   "));
		let config =
			Config { strip_trailing_spaces: StripTrailingSpaces::Smart, ..Config::default() };
		let mut s = Screen::with_config(5, 2, config);
		s.feed(b"ab   \r\ncd");
		s.select((0, 0), (0, 4));
		assert_eq!(s.selection_text().as_deref(), Some("ab"));
		s.select_rectangle((0, 0), (0, 4));
		assert_eq!(s.selection_text().as_deref(), Some("ab   "));
	}

	#[test]
	fn drag_anchors_before_the_first_move_and_does_not_restart_after_erasure() {
		let mut s = screen(10, 2, "first\r\nsecond");
		s.begin_selection((0, 1));
		s.extend_selection((0, 1), SelectionMode::Char);
		assert!(!s.has_selection(), "a plain press does not select a cell");
		s.feed(b"\r\nthird");
		s.extend_selection((0, 2), SelectionMode::Char);
		assert_eq!(s.selection_text().as_deref(), Some("irst\nsec"));
		s.feed(b"\x1b[H\x1b[K");
		s.extend_selection((1, 2), SelectionMode::Char);
		assert_eq!(s.selection_text(), None);
	}

	#[test]
	fn writes_intersect_the_live_grid_not_the_scrolled_viewport() {
		let mut s = screen(10, 3, "old\r\none\r\ntwo\r\nend");
		s.scroll_display(1);
		s.select((0, 0), (0, 2));
		s.feed(b"\x1b[Hnew");
		assert_eq!(s.selection_text().as_deref(), Some("old"));
		s.select((1, 0), (1, 2));
		assert_eq!(s.selection_text().as_deref(), Some("new"));
		s.feed(b"\r\x1b[K");
		assert_eq!(s.selection_text(), None);
	}

	#[test]
	fn regional_scroll_moves_the_text_and_drag_anchor_or_cancels_a_split_range() {
		for buffer in ["", "\x1b[?1049h"] {
			let mut s = screen(10, 5, buffer);
			s.feed(b"a\r\nb\r\nc\r\nd\r\ne\x1b[2;4r");
			s.begin_selection((3, 0));
			s.feed(b"\x1b[S");
			s.extend_selection((1, 0), SelectionMode::Char);
			assert_eq!(s.selection_text().as_deref(), Some("c\nd"));
			s.feed(b"\x1b[T");
			assert_eq!(s.selection_ends(), Some(((2, 0), (3, 0))));
			s.extend_selection((3, 0), SelectionMode::Char);
			assert_eq!(s.selection_text().as_deref(), Some("d"));
			s.feed(b"\x1b[T");
			assert_eq!(s.selection_text(), None, "the bottom row was discarded");

			s.select_line(0);
			s.feed(b"\x1b[2S");
			assert_eq!(s.selection_text().as_deref(), Some("a"));
			s.select((0, 0), (2, 0));
			s.feed(b"\x1b[S");
			assert_eq!(s.selection_text(), None, "the range straddled a margin");
		}
	}

	#[test]
	fn fixed_footer_keeps_its_text_when_a_region_pushes_and_restores_history() {
		let mut s = screen(10, 4, "a\r\nb\r\nc\r\nfooter\x1b[1;3r");
		s.select_line(3);
		s.feed(b"\x1b[2S");
		assert_eq!(s.selection_text().as_deref(), Some("footer"));
		s.feed(b"\x1b[2+T");
		assert_eq!(s.selection_text().as_deref(), Some("footer"));
		s.select((0, 0), (2, 0));
		s.feed(b"\x1b[2S\x1b[2+T");
		assert_eq!(s.selection_text().as_deref(), Some("a\nb\nc"));
	}

	#[test]
	fn selection_is_dropped_when_its_line_is_erased() {
		let mut s = screen(10, 2, "abcdef");
		s.select((0, 0), (0, 2));
		assert_eq!(s.selection_text().as_deref(), Some("abc"));
		// Erasing another line keeps it.
		s.feed(b"\x1b[2;1H\x1b[K");
		assert_eq!(s.selection_text().as_deref(), Some("abc"));
		// Erasing the selected line drops it.
		s.feed(b"\x1b[1;1H\x1b[K");
		assert_eq!(s.selection_text(), None);
	}

	#[test]
	fn selection_is_dropped_when_its_text_leaves_the_scrollback() {
		let config = Config { scrollback_lines: 4, ..Config::default() };
		let mut s = Screen::with_config(6, 2, config);
		s.feed(b"keep\r\n");
		s.select((0, 0), (0, 3));
		s.feed(b"0\r\n1\r\n");
		assert_eq!(s.selection_text().as_deref(), Some("keep"));
		s.feed(b"2\r\n3\r\n4\r\n");
		assert_eq!(s.selection_text(), None);
	}

	#[test]
	fn wide_characters_are_selected_whole() {
		let mut s = screen(6, 1, "a中b");
		s.select((0, 2), (0, 2));
		assert_eq!(s.selection_text().as_deref(), Some("中"));
		// Selecting either half of the pair selects the character.
		s.select((0, 1), (0, 1));
		assert_eq!(s.selection_text().as_deref(), Some("中"));
	}
}

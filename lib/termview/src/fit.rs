//! Fitting the grid to its element: the font, the measured cell and the columns
//! and rows its terminal takes ([`Grid::fit`]).

use super::*;

impl Grid {
	/// Reserves `width` px of the pane's right edge for a sheet docked in
	/// the layer (a program's settings page), or gives it back with `None`:
	/// rows, blocks, the dock and the scroll bar end that much short (at
	/// most [`ASIDE_SHARE`] of the pane), `--tv-aside` on `.tv` says how
	/// wide the sheet is, and the next [`Grid::fit`] resizes the terminal
	/// to what is left.
	pub fn set_aside(&mut self, ui: &mut Document, width: Option<f32>) {
		self.sizing.aside_want = width;
		let pane = ui.box_size(self.root).w;
		self.fit_aside(ui, pane);
	}

	/// Apply the same cap on the first layout and whenever the pane resizes.
	fn fit_aside(&mut self, ui: &mut Document, pane: f32) {
		let w = self
			.sizing
			.aside_want
			.map_or_default(|want| want.min(pane * ASIDE_SHARE).round());
		if (w - self.sizing.aside).abs() < 0.5 {
			return;
		}
		self.sizing.aside = w;
		ui.style(self.root).var("--tv-aside", Length::Px(w));
	}

	/// The measured cell, `None` before the first [`Grid::fit`] (mirrors
	/// paint nothing before).
	pub const fn cell(&self) -> Option<Cell> {
		match self.sizing.metrics {
			Some(m) => Some(Cell(m)),
			None => None,
		}
	}

	/// Whether `term` has the columns that fit the element: not before the
	/// first [`Grid::fit`], nor while it has the size it took elsewhere (with
	/// a cell from [`Grid::adopt_cell`]).
	pub fn fits_columns(&self, term: &Terminal) -> bool {
		let (Some(m), Some(gfx::Size { w, h })) = (self.sizing.metrics, self.sizing.size) else {
			return false;
		};
		grid_size(w - self.sizing.aside, h, m, self.options.padding)
			.is_some_and(|(cols, _)| cols == term.screen().cols())
	}

	/// Takes `cell` (measured by another grid with the same font and
	/// options) when this grid has none yet, so a grid that was never laid
	/// out (a hidden tab's) can [`Grid::draw`] for its mirrors.
	pub fn adopt_cell(&mut self, ui: &mut Document, cell: Cell) {
		if self.sizing.metrics.is_some() {
			return;
		}
		let m = cell.0;
		ui.style(self.root)
			.var("--tv-fs", Length::Px(f32::from(m.font)));
		self.publish_row_height(ui, m.h);
		self.sizing.metrics = Some(m);
		self.sizing.scale = ui.scale;
		ui.update_painted::<Cells, _>(self.drawn.rows_el, |cells| {
			cells.frame.metrics = Some(m);
			cells.frame.invalidate();
		});
	}

	/// Sets the font size (px, clamped to [`FONT_RANGE`]); the next
	/// [`Grid::fit`] re-measures the cell and resizes the terminal.
	pub fn set_font(&mut self, ui: &mut Document, px: u16) {
		let font = px.clamp(FONT_RANGE.0, FONT_RANGE.1);
		if self.sizing.font != font {
			self.sizing.font = font;
			self.font_style(ui);
		}
	}

	/// Publishes metrics before layout, so fitting only reads the cells'
	/// font (the rows in the face last styled: [`Grid::fit`] publishes them
	/// again when the face changed).
	pub(super) fn font_style(&mut self, ui: &mut Document) {
		let h = self.row_height(ui, self.sizing.font);
		ui.style(self.root)
			.var("--tv-fs", Length::Px(f32::from(self.sizing.font)));
		self.publish_row_height(ui, h);
	}

	fn publish_row_height(&mut self, ui: &mut Document, height: f32) {
		let old = self.sizing.styled_row_h.replace(height);
		if old.is_none_or(|old| old.to_bits() != height.to_bits()) {
			ui.style(self.root).var("--tv-lh", Length::Px(height));
		}
	}

	/// The height (px) of the rows at font size `font` in the face the cells
	/// compute ([`cell::row_height`]).
	fn row_height(&self, ui: &mut Document, font: u16) -> f32 {
		let face = text::TextStyle {
			size: f32::from(font),
			..text_style(&ui.node(self.drawn.rows_el).style().computed)
		};
		let (Options { line_height, cell_height, .. }, scale) = (self.options, ui.scale);
		cell::row_height(&mut ui.fonts, &face, line_height, cell_height, scale)
	}

	/// Fits the pixel viewport while the terminal keeps its rows and columns.
	/// A dock rides the bottom edge even between whole rows, so its blocks
	/// and the scrollbar may need a draw without a terminal resize.
	pub fn fit_viewport(&mut self, ui: &Document) -> Fit {
		self.viewport(ui, false)
	}

	/// Fits only the viewport while the pane's foot slides over the rows for a
	/// moment, as with a software keyboard: the rows in use stay above it, and
	/// the terminal keeps its size until [`Self::fit`] gives it a lasting one.
	pub fn fit_covered(&mut self, ui: &Document) -> Fit {
		self.viewport(ui, true)
	}

	fn viewport(&mut self, ui: &Document, covered: bool) -> Fit {
		let Some(size) = self.sizing.size else {
			return Fit::default();
		};
		let grown = (size.h - self.sizing.box_h).abs() >= 0.01;
		self.sizing.box_h = size.h;
		let turned = std::mem::replace(&mut self.sizing.covered, covered) != covered;
		let redocked = || {
			self
				.dock
				.docked
				.is_some_and(|d| d.moved(self.docked_for(ui, ui.box_size(self.dock.el).h)))
		};
		let draw = (!self.surfaces.blocks.is_empty() && (grown || redocked()))
			|| (grown && (covered || ui.has_class(self.track.bar, "has")))
			|| turned;
		Fit { resize: None, draw }
	}

	/// Measures the cell when the requested size, display scale, computed
	/// font and features, or font registry change, and finds the columns and
	/// rows that fit the element: the [`Resize`] the host gives `term` (telling
	/// the program the cell's pixel size) before drawing, and whether the grid
	/// must draw again: the grid size changed, the element's or the dock's
	/// height while surface blocks show (the content ends above the dock on its
	/// bottom edge, so it follows a dock growing or shrinking frame by frame, a
	/// composer folding), or the element's height under a shown scrollbar
	/// (its track). The resize is the host's so it can resize several grids'
	/// terminals at once: each rewraps its whole scrollback.
	///
	/// A shell waiting at its prompt
	/// ([`stencil_term::Screen::redraws_prompt`]) hears of the size only
	/// once it has held for [`PROMPT_HOLD_MS`]; the screen follows at once.
	/// It redraws its prompt for every size it is told, and a redraw written
	/// for one width that lands after the next resize leaves a copy behind,
	/// so a pane resized frame by frame (an animated split, a divider drag)
	/// would pile them up. A program on the screen (a command, a
	/// full-screen app) is told every size as it comes.
	///
	/// Hosts call it after layout, when the size observer has published the
	/// grid's box. Later changes are picked up by the next fit round.
	pub fn fit(&mut self, ui: &mut Document, term: &Terminal) -> Fit {
		let _span = tracing::trace_span!("grid_fit", root = ?self.root).entered();
		let font = self.sizing.font;
		let cells = &ui.node(self.drawn.rows_el).style().computed;
		let refaced = !self.sizing.face.as_ref().is_some_and(|face| face.is(cells));
		let resized =
			self.sizing.metrics.is_none_or(|m| m.font != font) || self.sizing.scale != ui.scale;
		let cascade = ui.fonts.cascade_generation();
		let refit = refaced || resized || self.sizing.font_cascade != cascade;
		if refit {
			// Match the painter's horizontal `0`, including fallback and tnum.
			let advance = if ui.node(self.drawn.rows_el).layout().has_box {
				ui.terminal_cell_advance(self.drawn.rows_el, f32::from(font))
					.unwrap_or_default()
			} else {
				0.0
			};
			if advance <= 0.0 {
				return Fit::default();
			}
			let (h, scale) = (self.row_height(ui, font), ui.scale);
			let w = self.options.cell_width.apply(advance, scale);
			// The rows published before layout were the last face's.
			self.publish_row_height(ui, h);
			self.sizing.face = Some(Face::of(&ui.node(self.drawn.rows_el).style().computed));
			self.sizing.scale = scale;
			self.sizing.font_cascade = cascade;
			let m = Metrics { font, w, h, advance };
			self.sizing.metrics = Some(m);
			ui.update_painted::<Cells, _>(self.drawn.rows_el, |cells| {
				cells.frame.metrics = Some(m);
				cells.frame.invalidate();
			});
			self.cursor.caret = None;
			self.cursor.seen = None;
		}
		let Some(m) = self.sizing.metrics else {
			return Fit::default();
		};
		let Some(gfx::Size { w, h }) = self.sizing.size else {
			return Fit::default();
		};
		self.fit_aside(ui, w);
		let Some((cols, rows)) = grid_size(w - self.sizing.aside, h, m, self.options.padding) else {
			return Fit::default();
		};
		let moved = self.fit_viewport(ui).draw || refit;
		let screen = term.screen();
		// In device pixels, as kitty reports them: programs size images
		// from them, and a Retina display's would be drawn from half
		// as many pixels as it has. The pictures scale back by the cell
		// ([`images`]).
		let scale = ui.scale;
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "cell sizes are small positive pixel counts"
		)]
		let cell = CellSize::new((m.w * scale).round() as u32, (m.h * scale).round() as u32);
		let local_nav = screen.local_navigation();
		if !local_nav {
			self.sizing.last_local = None;
		}
		let changed = (cols, rows) != (screen.cols(), screen.rows()) || screen.cell_size() != cell;
		let local_same = local_nav && self.sizing.last_local == Some((cols, rows, cell));
		if !changed && (!term.size_untold() || local_same) {
			if term.has_deferred_reflow() {
				let due = self.sizing.sized + PROMPT_HOLD_MS;
				if ui.now < due {
					ui.wake_at(due);
					return Fit { resize: None, draw: moved };
				}
				return Fit {
					resize: Some(Resize { cols, rows, cell, tell: false, settle: true }),
					draw:   moved,
				};
			}
			return Fit { resize: None, draw: moved };
		}
		if changed {
			self.sizing.sized = ui.now;
		}
		if local_nav {
			self.sizing.last_local = Some((cols, rows, cell));
		}
		let due = self.sizing.sized + PROMPT_HOLD_MS;
		let tell = !(screen.redraws_prompt() && ui.now < due);
		let settle = !changed && ui.now >= due && term.has_deferred_reflow();
		if !tell || (changed && cols != screen.cols()) {
			ui.wake_at(due);
		}
		Fit { resize: Some(Resize { cols, rows, cell, tell, settle }), draw: changed || moved }
	}
}

impl Resize {
	/// Resizes `term` as [`Resize::apply`] does, rewrapping its screen and
	/// taking the cell size, but tells its program nothing: for a pane whose
	/// program is stopped (its surface hibernated), which a size sent now
	/// would wake. The screen keeps the size untold
	/// ([`Terminal::size_untold`]), so the first [`Resize::apply`] once the
	/// program runs again tells it.
	pub fn apply_local(self, term: &mut Terminal) {
		if self.settle {
			term.settle_reflow();
			term.reflow_pixels(self.cols, self.rows, self.cell);
		} else {
			term.resize_interactive(self.cols, self.rows, self.cell, false);
		}
	}
}

/// The columns × rows of `m`-sized cells that fit a `w`×`h` element minus
/// its `(x, y)` padding; `None` while it has no size.
pub fn grid_size(w: f32, h: f32, m: Metrics, pad: Vec2) -> Option<(u16, u16)> {
	if w <= 0.0 || h <= 0.0 {
		return None;
	}
	#[expect(
		clippy::cast_possible_truncation,
		clippy::cast_sign_loss,
		reason = "clamped to 2..=u16::MAX before the cast"
	)]
	let fit = |space: f32, cell: f32, min: f32| {
		(space / cell).floor().clamp(min, f32::from(u16::MAX)) as u16
	};
	Some((fit(w - 2.0 * pad.x, m.w, 2.0), fit(h - 2.0 * pad.y, m.h, 1.0)))
}

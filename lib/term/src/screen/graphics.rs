//! The kitty graphics protocol on the screen: APC routing and the graphics
//! managers of the main and alternate screens.
//!
//! The screen owns one [`Graphics`] manager per buffer and feeds the active
//! one from `apc_dispatch`. Everything else tracks the placements: they move
//! with a line scroll, disappear on the erase and reset commands, are relaid
//! out when the grid or the cell size changes, and the visible rows are
//! rescanned for
//! Unicode placeholders before a frame is drawn.
//!
//! A screen a host mirrors elsewhere relays the uploads it decoded, direct
//! or read from a file or shared memory ([`Screen::take_relayed_images`]);
//! the mirror's output carries a
//! reference where each ended ([`crate::parser::IMAGE_REF`]), which takes
//! in the image the host relayed ([`Screen::queue_relayed_image`]).

use std::collections::VecDeque;

use super::Screen;
use crate::{
	cell::Line,
	graphics::{
		CellSize, Ctx, Graphics, ImageView, Outcome, PlacementView, RelayedImage, Scroll, Upload,
		UploadState,
	},
	parser::Chunk,
};

/// A screen's side of relaying direct uploads (see the module docs).
#[derive(Debug, Default)]
pub(crate) struct ImageRelay {
	/// Whether the output being parsed is copied for mirrors that take
	/// images relayed.
	on:       bool,
	/// The control data of the command that started the upload in progress,
	/// kept while relaying.
	command:  Option<Vec<u8>>,
	/// The serial the next relayed image gets.
	next:     u64,
	/// The images the output being parsed completed, until its copy tells
	/// which it referenced.
	made:     Vec<RelayedImage>,
	/// The images referenced, until [`Screen::take_relayed_images`].
	relayed:  Vec<RelayedImage>,
	/// Images a host relayed to this screen, until their reference comes.
	incoming: VecDeque<RelayedImage>,
}

impl ImageRelay {
	/// Whether the output about to be parsed is copied for mirrors that take
	/// images relayed.
	pub(crate) fn relaying(&mut self, on: bool) {
		if !on {
			self.command = None;
		}
		self.on = on;
	}

	/// The copy of the output just parsed referenced the images `serials`:
	/// they are relayed, the other images it completed are not.
	pub(crate) fn referenced(&mut self, serials: &[u64]) {
		for image in self.made.drain(..) {
			if serials.contains(&image.serial) {
				self.relayed.push(image);
			}
		}
	}

	/// What `upload`, the outcome of the graphics command `body` (after the
	/// `G`), was to the images relayed: its first chunk's control data is
	/// kept, and the image its last chunk stored is relayed from `graphics`.
	fn chunk(&mut self, body: &[u8], upload: Upload, graphics: &Graphics) -> Chunk {
		if !self.on {
			return Chunk::None;
		}
		let first = upload.first;
		if first {
			let control = memchr::memchr(b';', body).map_or(body, |end| &body[..end]);
			self.command = Some(control.to_vec());
		}
		match upload.state {
			UploadState::Loading => Chunk::More { first },
			UploadState::Failed => {
				self.command = None;
				Chunk::Ended { first }
			},
			UploadState::Stored(image) => {
				let relayed = self
					.command
					.take()
					.and_then(|command| graphics.relay(image, self.next, command));
				let Some(relayed) = relayed else {
					return Chunk::Ended { first };
				};
				let serial = relayed.serial;
				self.next += 1;
				self.made.push(relayed);
				Chunk::Relayed { first, serial }
			},
		}
	}

	/// The image a host relayed as `serial`, dropping those queued before it
	/// (whose references never came).
	fn take(&mut self, serial: u64) -> Option<RelayedImage> {
		let at = self
			.incoming
			.iter()
			.position(|image| image.serial == serial)?;
		self.incoming.drain(..at);
		self.incoming.pop_front()
	}
}

/// The codepoint that marks a cell as a Unicode placeholder for an image, the
/// `U+10EEEE` of [`crate::graphics::placeholders_in_row`].
const PLACEHOLDER_CHAR: char = '\u{10EEEE}';

impl Screen {
	/// An APC string (kitty graphics commands start with `G`), and what it
	/// was to a direct upload this screen relays.
	pub(super) fn apc_dispatch(&mut self, data: &[u8]) -> Chunk {
		if self.outlined {
			return Chunk::None;
		}
		let Some(body) = data.strip_prefix(b"G") else {
			return Chunk::None;
		};
		let ctx = self.graphics_ctx();
		let mut outcome = self.graphics_mut().handle_command(body, &ctx);
		let chunk = match outcome.upload {
			Some(upload) => {
				let graphics = if self.scroll.main_stash.is_some() {
					&self.gfx.alt
				} else {
					&self.gfx.main
				};
				self.gfx.image_relay.chunk(body, upload, graphics)
			},
			None => Chunk::None,
		};
		self.graphics_outcome(&mut outcome);
		chunk
	}

	/// A reference to a relayed image ([`crate::parser::IMAGE_REF`], `serial`
	/// the rest of its APC data): the image a host relayed under that serial
	/// is taken in where the upload it stands for ended. Without one (this
	/// is no mirror, or a program wrote it) nothing happens.
	pub(super) fn image_ref_apc(&mut self, serial: &[u8]) {
		let Some(serial) = std::str::from_utf8(serial)
			.ok()
			.and_then(|serial| serial.parse().ok())
		else {
			return;
		};
		let Some(image) = self.gfx.image_relay.take(serial) else {
			return;
		};
		let ctx = self.graphics_ctx();
		let mut outcome = self.graphics_mut().store_relayed(&image, &ctx);
		self.graphics_outcome(&mut outcome);
	}

	/// Queues an image a host relayed ([`crate::Inbox::push_image`]) for the
	/// reference to it in the output that follows.
	pub(crate) fn queue_relayed_image(&mut self, image: RelayedImage) {
		if !self.outlined {
			self.gfx.image_relay.incoming.push_back(image);
		}
	}

	/// Takes the images of the direct uploads this screen relayed since the
	/// last call, oldest first, for a host mirroring it elsewhere: the
	/// imageless copy of its output ([`crate::Tee::imageless`]) refers to
	/// them in place of the uploads. Mirrors take them in with
	/// [`crate::Inbox::push_image`], before that output.
	pub fn take_relayed_images(&mut self) -> Vec<RelayedImage> {
		std::mem::take(&mut self.gfx.image_relay.relayed)
	}

	/// The screen as a graphics command sees it.
	const fn graphics_ctx(&self) -> Ctx {
		Ctx {
			cursor_row: self.cursor.row as u32,
			cursor_col: self.cursor.col as u32,
			rows:       self.rows as u32,
			cols:       self.cols as u32,
			cell:       self.cell_px,
		}
	}

	/// Acts on what a graphics command did: queues its reply and moves the
	/// cursor as it asks.
	fn graphics_outcome(&mut self, outcome: &mut Outcome) {
		if let Some(reply) = outcome.reply.take() {
			self.replies.extend_from_slice(&reply);
		}
		if outcome.cursor_moved() {
			// The cursor is placed past the image, then the screen's own rules
			// apply: a column past the last one wraps, a row past the bottom
			// margin scrolls the region and the result is clamped.
			let in_margins = self.cursor.row >= self.vt.top && self.cursor.row <= self.vt.bottom;
			let mut row = self.cursor.row as i32 + outcome.cursor_dy;
			let mut col = self.cursor.col as i32 + outcome.cursor_dx;
			if col >= self.cols as i32 {
				col = 0;
				row += 1;
			}
			if row > self.vt.bottom as i32 {
				// `screen_scroll` moves the text and its placements together.
				let count = (row - self.vt.bottom as i32).min(self.rows as i32) as usize;
				self.scroll_up(count);
			}
			let (min_row, max_row) = if in_margins && self.modes.origin {
				(self.vt.top, self.vt.bottom)
			} else {
				(0, self.rows - 1)
			};
			self.cursor.row = row.clamp(min_row as i32, max_row as i32) as usize;
			self.cursor.col = col.clamp(0, self.cols as i32 - 1) as usize;
			self.cursor.wrap_pending = false;
		}
	}

	/// A hard reset (`RIS`) drops the images: the main screen keeps the ones
	/// only its scrollback refers to, the alternate screen loses everything.
	/// A soft reset (`DECSTR`) leaves them alone, as kitty's does.
	pub(super) fn graphics_reset(&mut self, hard: bool) {
		if !hard {
			return;
		}
		self.gfx.main.clear(false);
		self.gfx.alt.clear(true);
		self.gfx.rows.clear();
	}

	/// The graphics manager of the active screen buffer.
	const fn graphics_mut(&mut self) -> &mut Graphics {
		if self.scroll.main_stash.is_some() {
			&mut self.gfx.alt
		} else {
			&mut self.gfx.main
		}
	}

	/// Clears the active screen's placements; `all` drops the placements in
	/// scrollback as well and frees their images.
	pub(super) fn graphics_clear(&mut self, all: bool) {
		self.graphics_mut().clear(all);
	}

	/// Move the graphics placements with a line scroll of the region
	/// `top..=bottom` by `amount` rows.
	///
	/// Positive amounts scroll the text down (reverse index), negative amounts
	/// scroll it up. A placement that leaves the retained scrollback is dropped.
	pub(super) fn graphics_scroll(&mut self, amount: i32, top: usize, bottom: usize) {
		let alt = self.scroll.main_stash.is_some();
		let has_images = if alt {
			self.gfx.alt.has_any_images()
		} else {
			self.gfx.main.has_any_images()
		};
		if !has_images {
			return;
		}
		// The *capacity* of the scrollback, not how much of it is in use, so a
		// placement is dropped exactly when the line it sits on is evicted.
		let limit = if alt {
			0
		} else {
			-(self.scroll.history_cap as i32)
		};
		let margins = if self.vt.top != 0 || self.vt.bottom != self.rows - 1 {
			Some((top as u32, bottom as u32))
		} else {
			None
		};
		let cell = self.cell_px;
		self
			.graphics_mut()
			.scroll(&Scroll { amount, limit, margins }, cell);
	}

	/// The cell size in pixels changed: drop every cell image and relay out the
	/// placements.
	pub(super) fn graphics_rescale(&mut self, size: CellSize) {
		self.gfx.cell_px = size;
		self.gfx.main.remove_all_cell_images();
		self.gfx.alt.remove_all_cell_images();
		self.gfx.main.rescale(size);
		self.gfx.alt.rescale(size);
		self.gfx.rows.fill(false);
	}

	/// The grid was resized: `content_lines_cut` rows left the top of the grid
	/// for the scrollback, so the placements move up with them.
	pub(super) fn graphics_on_resize(
		&mut self,
		old_columns: usize,
		new_columns: usize,
		content_lines_cut: usize,
	) {
		self.gfx.main.remove_all_cell_images();
		self.gfx.alt.remove_all_cell_images();
		self.gfx.rows.clear();
		let before = content_lines_cut as i32;
		self
			.gfx
			.main
			.resize(old_columns as i32, new_columns as i32, before, 0);
		self
			.gfx
			.alt
			.resize(old_columns as i32, new_columns as i32, before, 0);
	}

	/// The active screen buffer changed. Entering the alternate screen empties
	/// its images — our model always blanks the alternate grid on the way in,
	/// so its images have to go with it.
	/// Either way the row flags are forgotten, so the first frame after the
	/// switch rescans every visible row.
	pub(super) fn graphics_switch_buffer(&mut self) {
		let alt = self.scroll.main_stash.is_some();
		if alt && !self.gfx.alt_active {
			self.gfx.alt.clear(true);
		}
		self.gfx.alt_active = alt;
		self.gfx.rows.clear();
	}

	/// Rescan the visible rows for Unicode placeholders and update their cell
	/// images; the renderer calls this once per frame, before it asks for the
	/// [`Screen::layers`].
	///
	/// A row is rescanned when its cells hold a placeholder character, so a row
	/// that gains placeholders is picked up even if the screen does not know
	/// about it yet, and when the previous scan found placeholders in it, so
	/// that erased or moved placeholders take their cell images away.
	pub fn graphics_frame(&mut self) {
		if self.cell_px != self.gfx.cell_px {
			if !self.gfx.main.has_any_images() && !self.gfx.alt.has_any_images() {
				self.gfx.cell_px = self.cell_px;
			} else {
				self.graphics_rescale(self.cell_px);
			}
		}
		let active = if self.scroll.main_stash.is_some() {
			&self.gfx.alt
		} else {
			&self.gfx.main
		};
		let has_virtual = active.has_virtual_placements();
		let had_placeholders = self.gfx.rows.iter().any(|&present| present);
		if !has_virtual && !had_placeholders {
			return;
		}
		let cell = self.cell_px;
		let offset = self.scroll.offset;
		self.gfx.rows.resize(self.rows, false);
		let empty = Line::default();
		for visible in 0..self.rows {
			let line_row = visible as i32 - offset as i32;
			let line: &Line = if visible < offset {
				let index = (self.scroll.history.len() + visible).checked_sub(offset);
				index
					.and_then(|index| self.scroll.history.get(index))
					.unwrap_or(&empty)
			} else {
				self.grid.get(visible - offset).unwrap_or(&empty)
			};
			let has_marker = line
				.cells()
				.iter()
				.any(|cell| cell.ch() == PLACEHOLDER_CHAR);
			if !has_marker && !self.gfx.rows[visible] {
				continue;
			}
			let present = if self.scroll.main_stash.is_some() {
				self.gfx.alt.update_row_placeholders(line_row, line, cell)
			} else {
				self.gfx.main.update_row_placeholders(line_row, line, cell)
			};
			self.gfx.rows[visible] = present;
		}
	}

	/// Every placement the renderer must draw, including the cell images of
	/// Unicode placeholders, sorted the way they stack.
	///
	/// The `row` of each placement is counted from the top of the viewport, so
	/// placements that scrolled back into history come back with a row of zero
	/// while the viewport is scrolled back. This rescans the placeholders first,
	/// so a renderer that only wants to draw can call it on its own.
	pub fn layers(&mut self) -> Vec<PlacementView> {
		let active = if self.scroll.main_stash.is_some() {
			&self.gfx.alt
		} else {
			&self.gfx.main
		};
		if !active.has_any_images() && !self.gfx.rows.iter().any(|&present| present) {
			if self.cell_px != self.gfx.cell_px
				&& !self.gfx.main.has_any_images()
				&& !self.gfx.alt.has_any_images()
			{
				self.gfx.cell_px = self.cell_px;
			}
			return Vec::new();
		}
		self.graphics_frame();
		let offset = self.scroll.offset as i32;
		let mut views = if self.scroll.main_stash.is_some() {
			self.gfx.alt.visible_placements()
		} else {
			self.gfx.main.visible_placements()
		};
		for view in &mut views {
			view.row += offset;
		}
		views
	}

	/// Advance the animations of the active screen buffer to `now` (ms on the
	/// renderer's clock), returning when the renderer should call this again,
	/// or `None` when nothing is animating.
	///
	/// The renderer drives this from its frame clock (a document's time, so
	/// a headless run's virtual clock times the frames); an animation only
	/// runs while one of its placements was drawn in the last
	/// [`Screen::layers`].
	pub fn graphics_animate(&mut self, now: f64) -> Option<f64> {
		self.graphics_mut().animate(now)
	}

	/// Every image stored for the active screen buffer, oldest first.
	pub fn graphics_images(&self) -> Vec<ImageView<'_>> {
		if self.scroll.main_stash.is_some() {
			self.gfx.alt.images().collect()
		} else {
			self.gfx.main.images().collect()
		}
	}

	/// A counter that changes whenever an image or placement of the active
	/// screen buffer changes, so a renderer can skip rebuilding its layers.
	pub const fn graphics_generation(&self) -> u64 {
		if self.scroll.main_stash.is_some() {
			self.gfx.alt.generation()
		} else {
			self.gfx.main.generation()
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;
	use crate::{Inbox, Terminal, config::Config, graphics::CellSize, pty::Silent};

	/// A four by five cell screen whose cells are ten by twenty pixels.
	fn screen() -> Screen {
		let mut screen = Screen::new(4, 5);
		screen.set_cell_size(CellSize::new(10, 20));
		screen
	}

	/// The same screen with a scrollback of at most `lines` lines; the cap is
	/// never below the screen height, so five is the smallest useful value here.
	fn screen_with_scrollback(lines: usize) -> Screen {
		let config = Config { scrollback_lines: lines, ..Config::default() };
		let mut screen = Screen::with_config(4, 5, config);
		screen.set_cell_size(CellSize::new(10, 20));
		screen
	}

	/// An `APC G … ST` graphics command, with its payload base64 encoded the
	/// way the protocol requires.
	fn apc(text: &str, payload: &[u8]) -> Vec<u8> {
		let mut out = b"\x1b_G".to_vec();
		out.extend_from_slice(text.as_bytes());
		if !payload.is_empty() {
			out.push(b';');
			out.extend_from_slice(STANDARD.encode(payload).as_bytes());
		}
		out.extend_from_slice(b"\x1b\\");
		out
	}

	/// An RGB payload for `pixels` pixels, all of the same byte.
	fn rgb(pixels: usize, value: u8) -> Vec<u8> {
		vec![value; pixels * 3]
	}

	/// The bytes the screen wants to write back to the program.
	fn replies(screen: &mut Screen) -> String {
		String::from_utf8(screen.take_replies()).expect("ascii")
	}

	/// Display a ten by twenty pixel image (one cell at the cursor).
	fn place(screen: &mut Screen, id: u32) {
		screen.feed(&apc(&format!("a=T,f=24,i={id},s=10,v=20"), &rgb(200, 7)));
	}

	/// The pixels of the frame the renderer is showing for the image the client
	/// called `id`.
	fn pixels(screen: &Screen, id: u32) -> Vec<u8> {
		let image = screen
			.gfx
			.main
			.image_by_id(id)
			.expect("the image is stored");
		image.pixels.to_vec()
	}

	#[test]
	fn a_displayed_image_is_placed_at_the_cursor_and_moves_it() {
		let mut screen = screen();
		place(&mut screen, 1);
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1;OK\u{1b}\\");
		let layers = screen.layers();
		assert_eq!(layers.len(), 1);
		assert_eq!((layers[0].row, layers[0].col, layers[0].cols, layers[0].rows), (0, 0, 1, 1));
		assert_eq!(screen.cursor(), Some((0, 1)), "the cursor is right of the image");
	}

	#[test]
	fn a_larger_image_moves_the_cursor_by_the_cells_it_covers() {
		let mut screen = screen();
		// A twenty by twenty pixel image in a two by one cell box.
		screen.feed(&apc("a=T,f=24,i=1,s=20,v=20,c=2,r=1", &rgb(400, 7)));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1;OK\u{1b}\\");
		let layer = screen.layers().pop().expect("a placement");
		assert_eq!((layer.cols, layer.rows), (2, 1));
		assert_eq!(screen.cursor(), Some((0, 2)));
	}

	#[test]
	fn a_source_outside_the_image_does_not_move_the_cursor_up() {
		for keys in ["x=1,c=1", "y=1,r=1"] {
			let mut screen = screen();
			screen.feed(&apc("a=t,f=24,i=1,s=1,v=1", &rgb(1, 7)));
			screen.feed(b"\x1b[3;1H");
			screen.feed(&apc(&format!("a=p,i=1,{keys}"), &[]));
			assert_eq!(screen.cursor().map(|(row, _)| row), Some(2), "{keys}");
		}
	}

	#[test]
	fn an_image_of_any_height_leaves_the_cursor_on_the_screen() {
		for rows in [i32::MAX as u32, 1 << 31, u32::MAX] {
			let mut screen = screen();
			screen.feed(&apc(&format!("a=T,f=24,i=1,s=1,v=1,c=1,r={rows}"), &rgb(1, 7)));
			let bottom = 4;
			assert_eq!(screen.cursor(), Some((bottom, 1)), "{rows}");
			// Its last row is needed when the text scrolls.
			screen.feed(b"\n\n");
			assert_eq!(screen.cursor().map(|(row, _)| row), Some(bottom), "{rows}");
			// Drawing it adds the size to a row above the screen.
			let layer = screen.layers().pop().expect("a placement");
			assert!(layer.row < 0, "{rows}");
			assert!(layer.dest_rect(CellSize::new(10, 20)).h > 0.0, "{rows}");
		}
	}

	#[test]
	fn a_placement_scrolls_into_history_and_is_dropped_past_the_scrollback() {
		let mut screen = screen_with_scrollback(5);
		place(&mut screen, 1);
		// Five line feeds: four to reach the bottom row, one to scroll.
		screen.feed(&[b'\n'; 5]);
		assert_eq!(screen.history_len(), 1);
		let layer = screen.layers().pop().expect("the placement in history");
		assert_eq!(layer.row, -1);
		// Four more scrolls fill the scrollback; the placement is still on a
		// line that is kept.
		screen.feed(&[b'\n'; 4]);
		assert_eq!(screen.history_len(), 5);
		assert_eq!(screen.layers().len(), 1);
		// The next scroll pushes its line out of the scrollback for good.
		screen.feed(b"\n");
		assert_eq!(screen.history_len(), 5);
		assert!(screen.layers().is_empty());
	}

	/// Where the only image is, and the text of the row it is on (none when it
	/// is on no row).
	fn image_row(screen: &mut Screen) -> (i32, String) {
		let row = screen.layers().pop().expect("a placement").row;
		let history = &screen.scroll.history;
		let line = match usize::try_from(row) {
			Ok(row) => screen.grid.get(row),
			Err(_) => history
				.len()
				.checked_sub(row.unsigned_abs() as usize)
				.and_then(|at| history.get(at)),
		};
		let text: String = line.map_or_default(|line| {
			line
				.cells()
				.iter()
				.filter(|cell| !cell.is_blank())
				.map(|cell| cell.ch())
				.collect()
		});
		(row, text)
	}

	/// 24 full rows below `above` lines of scrollback, an image on `row5`.
	fn image_among_rows(above: usize) -> Screen {
		let mut screen = Screen::new(20, 24);
		screen.set_cell_size(CellSize::new(10, 20));
		for n in 0..above {
			screen.feed(format!("old {n}\r\n").as_bytes());
		}
		let rows: Vec<String> = (0..24).map(|n| format!("row{n}")).collect();
		screen.feed(rows.join("\r\n").as_bytes());
		screen.feed(b"\x1b[6;10H");
		place(&mut screen, 1);
		screen.feed(b"\x1b[24;6H");
		assert_eq!(screen.history_len(), above);
		screen
	}

	#[test]
	fn an_image_stays_on_its_line_as_a_lost_programs_screen_changes_size() {
		for above in [0, 10] {
			let mut screen = image_among_rows(above);
			screen.program_lost();
			let mut check = |cols, rows, at| {
				screen.resize_interactive(cols, rows);
				screen.settle_reflow();
				assert_eq!(
					image_row(&mut screen),
					(at, String::from("row5")),
					"at {cols}x{rows}, {above} above"
				);
			};
			for (cols, rows, at) in
				[(20, 18, -1), (20, 24, 5), (20, 18, -1), (30, 24, 5), (25, 12, -7), (20, 24, 5)]
			{
				check(cols, rows, at);
			}
			// Most rows wrap, and unwrap again.
			screen.resize(4, 10);
			assert_eq!(image_row(&mut screen).1, "row5", "{above} above");
			screen.resize(20, 24);
			assert_eq!(image_row(&mut screen), (5, String::from("row5")), "{above} above");
		}
	}

	#[test]
	fn an_image_above_a_lost_programs_cleared_screen_stays_on_its_line() {
		let mut screen = image_among_rows(0);
		screen.feed(&[b'\n'; 24]);
		screen.feed(b"\x1b[H\x1b[J");
		screen.program_lost();
		for (cols, rows) in [(20, 18), (20, 24), (4, 24), (20, 24)] {
			screen.resize(cols, rows);
			assert_eq!(image_row(&mut screen).1, "row5", "at {cols}x{rows}");
		}
	}

	#[test]
	fn an_image_far_up_a_lost_programs_scrollback_stays_on_its_line() {
		let config = Config { scrollback_lines: 10_000, ..Config::default() };
		let mut screen = Screen::with_config(20, 5, config);
		screen.set_cell_size(CellSize::new(10, 20));
		screen.feed(b"row5");
		place(&mut screen, 1);
		for n in 0..2000 {
			screen.feed(format!("\r\nlong line {n}").as_bytes());
		}
		screen.program_lost();
		for cols in [8, 30, 20] {
			screen.resize_interactive(cols, 5);
			screen.settle_reflow();
			assert_eq!(image_row(&mut screen).1, "row5", "{cols} columns");
		}
	}

	#[test]
	fn erase_display_and_the_hard_reset_drop_images() {
		let mut screen = screen();
		place(&mut screen, 1);
		screen.feed(b"\x1b[2J");
		assert!(screen.layers().is_empty());
		assert_eq!(screen.graphics_images().len(), 0, "ED 2 frees the image");
		// A hard reset drops a visible image but keeps one whose only placement
		// is in the scrollback.
		place(&mut screen, 2);
		screen.feed(&[b'\n'; 5]);
		assert_eq!(screen.history_len(), 1);
		assert_eq!(screen.layers()[0].row, -1);
		screen.feed(b"\x1bc");
		assert_eq!(screen.graphics_images().len(), 1);
		assert_eq!(screen.layers().len(), 1);
	}

	#[test]
	fn the_alternate_screen_has_its_own_images() {
		let mut screen = screen();
		place(&mut screen, 1);
		screen.feed(b"\x1b[?1049h");
		assert!(screen.layers().is_empty(), "the alternate screen starts empty");
		place(&mut screen, 2);
		assert_eq!(screen.layers().len(), 1);
		screen.feed(b"\x1b[?1049l");
		let layers = screen.layers();
		assert_eq!(layers.len(), 1);
		assert_eq!(layers[0].image_id, 1, "the main screen's image is back");
		// Entering the alternate screen again empties it.
		screen.feed(b"\x1b[?1049h");
		assert!(screen.layers().is_empty());
	}

	#[test]
	fn a_scroll_region_clips_placements() {
		let mut screen = screen();
		// Rows two to four (one based) are the scrolling region.
		screen.feed(b"\x1b[2;4r");
		screen.feed(b"\x1b[2;1H");
		// A one column, two row image at the top of the region.
		screen.feed(&apc("a=T,f=24,i=1,s=10,v=40", &rgb(400, 7)));
		let layer = screen.layers().pop().expect("a placement");
		assert_eq!((layer.row, layer.rows), (1, 2));
		// Indexing at the bottom scrolls the region up and clips the top row.
		screen.feed(b"\x1b[4;1H\x1bD");
		let layer = screen.layers().pop().expect("the clipped placement");
		assert_eq!((layer.row, layer.rows), (1, 1));
		assert_eq!(layer.normalized_src_rect(), (0.0, 0.5, 1.0, 1.0));
	}

	#[test]
	fn placeholder_cells_become_cell_images() {
		let mut screen = screen();
		// A twenty by twenty pixel image with a virtual four by two placement.
		screen.feed(&apc("a=T,U=1,q=2,i=42,c=4,r=2,s=20,v=20,f=24", &rgb(400, 7)));
		assert!(screen.layers().is_empty(), "a virtual placement draws nothing");
		// Two placeholder cells of the first row and first two columns.
		screen.feed("\x1b[38;5;42m\u{10EEEE}\u{305}\u{305}\u{10EEEE}\u{305}\u{30D}".as_bytes());
		let layers = screen.layers();
		assert_eq!(layers.len(), 1);
		assert!(layers[0].is_cell_image);
		assert_eq!(
			(layers[0].row, layers[0].col, layers[0].cols, layers[0].rows, layers[0].z_index),
			(0, 0, 2, 1, -1)
		);
		assert_eq!(layers[0].normalized_src_rect(), (0.0, 0.0, 0.5, 0.5));
		// Erasing the text takes the cell image away; the image itself stays.
		screen.feed(b"\x1b[2K");
		assert!(screen.layers().is_empty());
		assert_eq!(screen.graphics_images().len(), 1);
	}

	#[test]
	fn scrolling_moves_a_cell_image_with_its_text() {
		let mut screen = screen();
		screen.feed(&apc("a=T,U=1,q=2,i=42,c=1,r=1,s=10,v=20,f=24", &rgb(200, 7)));
		screen.feed("\x1b[38;5;42m\u{10EEEE}\u{305}".as_bytes());
		let layer = screen.layers().pop().expect("a cell image");
		assert_eq!((layer.row, layer.col), (0, 0));
		screen.feed(&[b'\n'; 5]);
		let layer = screen.layers().pop().expect("the cell image scrolled");
		assert_eq!((layer.row, layer.is_cell_image), (-1, true));
	}

	#[test]
	fn animation_frames_reply_and_change_the_current_frame() {
		let mut screen = screen();
		screen.feed(&apc("a=T,f=24,i=1,s=4,v=3", &rgb(12, b'a')));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1;OK\u{1b}\\");
		// A chunked frame replies once, at the end, naming the frame it created.
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24,z=77,m=1", &rgb(6, b'b')));
		assert_eq!(replies(&mut screen), "", "the upload is still in progress");
		screen.feed(&apc("m=0", &rgb(6, b'b')));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1,r=2;OK\u{1b}\\");
		// The new frame is not shown until the client asks for it.
		assert_eq!(pixels(&screen, 1)[0], b'a');
		screen.feed(&apc("a=a,i=1,c=2", &[]));
		assert_eq!(replies(&mut screen), "", "animation control never replies");
		assert_eq!(pixels(&screen, 1)[0], b'b');
		// Naming an image that does not exist answers an error.
		screen.feed(&apc("a=a,i=99,s=3", &[]));
		assert_eq!(
			replies(&mut screen),
			"\u{1b}_Gi=99;ENOENT:Animation command refers to non-existent image with id: 99 and \
			 number: 0\u{1b}\\"
		);
	}

	#[test]
	fn deleting_frames_keeps_the_shown_frame_consistent() {
		let mut screen = screen();
		screen.feed(&apc("a=T,f=24,i=1,s=4,v=3", &rgb(12, b'a')));
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24,z=11", &rgb(12, b'b')));
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24,z=22", &rgb(12, b'c')));
		replies(&mut screen);
		screen.feed(&apc("a=a,i=1,c=2", &[]));
		assert_eq!(pixels(&screen, 1)[0], b'b');
		// Removing the root promotes the old second frame to root, and the frame
		// being shown stays the same one.
		screen.feed(&apc("a=d,d=f,i=1,r=1", &[]));
		assert_eq!(replies(&mut screen), "", "frame deletion never replies");
		assert_eq!(pixels(&screen, 1)[0], b'b');
		// The third frame is now the second one.
		screen.feed(&apc("a=a,i=1,c=2", &[]));
		assert_eq!(pixels(&screen, 1)[0], b'c');
		// Deleting the frame that is shown falls back to the root frame.
		screen.feed(&apc("a=d,d=f,i=1,r=2", &[]));
		assert_eq!(pixels(&screen, 1)[0], b'b');
		// An image with no frames left is only freed by the uppercase form.
		screen.feed(&apc("a=d,d=f,i=1", &[]));
		assert_eq!(screen.graphics_images().len(), 1);
		screen.feed(&apc("a=d,d=F,i=1", &[]));
		assert_eq!(screen.graphics_images().len(), 0);
	}

	#[test]
	fn animation_runs_with_its_gaps_and_loops() {
		let mut screen = screen();
		screen.feed(&apc("a=T,f=24,i=1,s=4,v=3", &rgb(12, b'a')));
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24,z=30", &rgb(12, b'b')));
		replies(&mut screen);
		screen.feed(&apc("a=a,i=1,r=1,z=10", &[]));
		// A stopped animation never has a deadline.
		let start = 250.0;
		assert_eq!(screen.graphics_animate(start), None);
		assert_eq!(pixels(&screen, 1)[0], b'a');
		screen.feed(&apc("a=a,i=1,s=3", &[]));
		screen.layers();
		// The root frame's gap, then the second frame's, then back to the root.
		assert_eq!(screen.graphics_animate(start), Some(start + 10.0));
		assert_eq!(pixels(&screen, 1)[0], b'a', "the first frame is still shown");
		assert_eq!(screen.graphics_animate(start + 10.0), Some(start + 40.0));
		assert_eq!(pixels(&screen, 1)[0], b'b');
		assert_eq!(screen.graphics_animate(start + 40.0), Some(start + 50.0));
		assert_eq!(pixels(&screen, 1)[0], b'a', "the animation looped");
		// `v=2` asks for a single loop, after which the last frame stays.
		let later = start + 1000.0;
		screen.feed(&apc("a=a,i=1,s=1", &[]));
		screen.feed(&apc("a=a,i=1,v=2", &[]));
		screen.feed(&apc("a=a,i=1,s=3", &[]));
		screen.layers();
		assert_eq!(screen.graphics_animate(later), Some(later + 10.0));
		assert_eq!(screen.graphics_animate(later + 10.0), Some(later + 40.0));
		assert_eq!(pixels(&screen, 1)[0], b'b');
		// The loop ends instead of wrapping around, and the frame stays put.
		assert_eq!(screen.graphics_animate(later + 40.0), None);
		assert_eq!(pixels(&screen, 1)[0], b'b', "the last frame stays");
	}

	#[test]
	fn gapless_frames_are_skipped() {
		let mut screen = screen();
		screen.feed(&apc("a=T,f=24,i=1,s=4,v=3", &rgb(12, b'a')));
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24,z=25", &rgb(12, b'b')));
		replies(&mut screen);
		// A negative gap makes the root frame gapless, so it is never shown.
		screen.feed(&apc("a=a,i=1,r=1,z=-1", &[]));
		screen.feed(&apc("a=a,i=1,s=3", &[]));
		screen.layers();
		let start = 250.0;
		assert_eq!(screen.graphics_animate(start), Some(start + 25.0));
		assert_eq!(pixels(&screen, 1)[0], b'b');
	}

	#[test]
	fn composing_frames_copies_a_rectangle() {
		let mut screen = screen();
		screen.feed(&apc("a=T,f=24,i=1,s=4,v=3", &rgb(12, b'a')));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1;OK\u{1b}\\");
		screen.feed(&apc("a=f,i=1,s=4,v=3,f=24", &rgb(12, b'b')));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1,r=2;OK\u{1b}\\");
		// Copy the whole first row of the root frame onto the middle row of the
		// second frame.
		screen.feed(&apc("a=c,i=1,r=1,c=2,w=4,h=1,x=0,y=1", &[]));
		assert_eq!(replies(&mut screen), "\u{1b}_Gi=1;OK\u{1b}\\");
		screen.feed(&apc("a=a,i=1,c=2", &[]));
		let data = pixels(&screen, 1);
		// Three rows of four pixels; the middle one is now from the root frame.
		// Both frames came from RGB data, so every pixel is opaque.
		assert_eq!(&data[0..4], b"bbb\xff", "row 0 keeps the frame's pixels");
		assert_eq!(&data[16..20], b"aaa\xff", "row 1 was composed over");
		assert_eq!(&data[32..36], b"bbb\xff", "row 2 is untouched");
		// Errors are reported with kitty's codes and messages.
		screen.feed(&apc("a=c,i=1,r=9,c=2", &[]));
		assert_eq!(
			replies(&mut screen),
			"\u{1b}_Gi=1;ENOENT:No source frame number 9 exists in image id: 1\n\u{1b}\\"
		);
		screen.feed(&apc("a=c,i=1,r=1,c=2,x=4294967295", &[]));
		assert_eq!(
			replies(&mut screen),
			"\u{1b}_Gi=1;EINVAL:The destination rectangle is out of bounds\u{1b}\\"
		);
	}

	/// `keys` uploading `data` base64 encoded in chunks of `size` bytes, the
	/// chunks after the first with only `m`, as kitty clients send them.
	fn chunked(keys: &str, data: &[u8], size: usize) -> Vec<Vec<u8>> {
		let encoded = STANDARD.encode(data);
		let parts: Vec<&[u8]> = if encoded.is_empty() {
			vec![&[]]
		} else {
			encoded.as_bytes().chunks(size).collect()
		};
		let last = parts.len() - 1;
		parts
			.into_iter()
			.enumerate()
			.map(|(at, part)| {
				let more = u8::from(at < last);
				let keys = if at == 0 {
					format!("{keys},m={more}")
				} else {
					format!("m={more}")
				};
				[&b"\x1b_G"[..], keys.as_bytes(), b";", part, b"\x1b\\"].concat()
			})
			.collect()
	}

	/// A screen relaying images, as the daemon's are, and a mirror of it fed
	/// its imageless output and what it relays, as a window's is.
	struct Mirrored {
		/// The host's screen.
		host:      Screen,
		/// The mirror.
		mirror:    Terminal,
		/// What the mirror is fed.
		inbox:     Inbox,
		/// All the imageless output.
		imageless: Vec<u8>,
		/// The serials of the images relayed.
		relayed:   Vec<u64>,
	}

	impl Mirrored {
		/// Host and mirror screens of ten by four cells made with `config`.
		fn new(config: &Config) -> Self {
			let made = |config: Config| {
				let mut screen = Screen::with_config(10, 4, config);
				screen.set_cell_size(CellSize::new(10, 20));
				screen.set_surface_env(crate::SurfaceEnv { enabled: true, ..Default::default() });
				screen
			};
			let host = made(Config { relay_blobs: true, ..config.clone() });
			let inbox = Inbox::new();
			let mirror = Terminal::remote(made(config.clone()), Silent, &inbox);
			Self { host, mirror, inbox, imageless: Vec::new(), relayed: Vec::new() }
		}

		/// The host parses `bytes`; the mirror is handed what it relays.
		fn feed(&mut self, bytes: &[u8]) {
			let mut out = Vec::new();
			self.host.feed_tee(bytes, None, Some(&mut out));
			drop(self.host.take_replies());
			for blob in self.host.take_relayed_blobs() {
				self.inbox.push_blob(blob);
			}
			for image in self.host.take_relayed_images() {
				self.relayed.push(image.serial);
				self.inbox.push_image(image);
			}
			self.inbox.push(&out);
			self.imageless.extend_from_slice(&out);
		}

		/// The mirror parses everything it was handed.
		fn settle(&mut self) {
			self.mirror.pump();
			while self.mirror.backlogged() {
				self.mirror.pump();
			}
		}
	}

	/// What the output decides of a screen: its text and cursor, and both
	/// buffers' images, placements and upload bookkeeping.
	fn state(screen: &Screen) -> String {
		let text: Vec<String> = (0..screen.rows())
			.map(|row| screen.runs(row).into_iter().map(|run| run.text).collect())
			.collect();
		format!(
			"{text:?}\n{:?} {} {}\n{:?}\n{:?}",
			screen.cursor(),
			screen.history_len(),
			screen.alt_screen(),
			screen.gfx.main,
			screen.gfx.alt
		)
	}

	#[test]
	fn a_chunked_upload_reaches_a_mirror_as_one_reference() {
		// As `kitten __benchmark__ images` sends them, smaller.
		let data: Vec<u8> = (0..64 * 64 * 4).map(|n: u32| n.to_le_bytes()[0]).collect();
		let upload = chunked("a=t,f=32,s=64,v=64,i=1,q=2", &data, 4096).concat();
		let delete = &b"\x1b_Ga=d,d=A\x1b\\"[..];
		let raw = [&upload[..], delete, &upload[..], delete, &upload[..]].concat();
		let mut mirrored = Mirrored::new(&Config::default());
		for read in raw.chunks(1000) {
			mirrored.feed(read);
			mirrored.mirror.pump();
		}
		mirrored.settle();
		// Neither the base64 nor the escape codes of the uploads reach the
		// mirror, only a reference to each where it ended.
		let reference = |serial| format!("\x1b_tern;img;{serial}\x1b\\");
		let delete = String::from_utf8_lossy(delete);
		assert_eq!(
			String::from_utf8_lossy(&mirrored.imageless),
			format!("{}{delete}{}{delete}{}", reference(0), reference(1), reference(2))
		);
		assert_eq!(mirrored.relayed, [0, 1, 2]);
		let mut alone = Screen::new(10, 4);
		alone.set_cell_size(CellSize::new(10, 20));
		alone.feed(&raw);
		assert_eq!(state(mirrored.mirror.screen()), state(&alone));
		assert_eq!(state(&mirrored.host), state(&alone));
		let image = mirrored
			.mirror
			.screen()
			.gfx
			.main
			.image_by_id(1)
			.expect("the image");
		assert_eq!(image.pixels.as_slice(), data);
	}

	#[test]
	fn a_temp_file_upload_reaches_a_mirror_relayed() {
		// The host reads the temporary file and deletes it: the mirror gets
		// the image, not a name it could no longer read.
		let temp =
			std::env::temp_dir().join(format!("tty-graphics-protocol-tern-{}", std::process::id()));
		let data = vec![7_u8; 4 * 2 * 3];
		std::fs::write(&temp, &data).expect("the temporary file");
		let name = STANDARD.encode(temp.to_str().expect("a UTF-8 path"));
		let upload = format!("\x1b_Ga=T,f=24,s=4,v=2,i=5,t=t,q=2;{name}\x1b\\");
		let mut mirrored = Mirrored::new(&Config::default());
		mirrored.feed(upload.as_bytes());
		mirrored.settle();
		assert!(!temp.exists(), "the host deleted the temporary file");
		assert_eq!(String::from_utf8_lossy(&mirrored.imageless), "\x1b_tern;img;0\x1b\\");
		assert_eq!(mirrored.relayed, [0]);
		assert_eq!(state(mirrored.mirror.screen()), state(&mirrored.host));
		let image = mirrored
			.mirror
			.screen()
			.gfx
			.main
			.image_by_id(5)
			.expect("the image");
		assert_eq!(image.pixels.as_slice(), [7_u8, 7, 7, 255].repeat(8));
	}

	#[test]
	fn mirrors_fed_imageless_output_and_relayed_images_match_the_screen() {
		use crate::surface::sha256_hex;

		/// A deterministic xorshift generator.
		struct Rng(u64);
		impl Rng {
			fn next(&mut self) -> u64 {
				self.0 ^= self.0 << 13;
				self.0 ^= self.0 >> 7;
				self.0 ^= self.0 << 17;
				self.0
			}

			fn below(&mut self, limit: usize) -> usize {
				usize::try_from(self.next() % limit as u64).expect("fits")
			}
		}

		/// `rgba` (`width`×`height`) as a PNG file.
		fn png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
			let mut out = Vec::new();
			let mut encoder = png::Encoder::new(&mut out, width, height);
			encoder.set_color(png::ColorType::Rgba);
			encoder.set_depth(png::BitDepth::Eight);
			let mut writer = encoder.write_header().expect("a PNG header");
			writer.write_image_data(rgba).expect("PNG data");
			drop(writer);
			out
		}

		let config = Config { surfaces: true, scrollback_lines: 20, ..Config::default() };
		let mut relayed = 0;
		for seed in 1..=80_u64 {
			let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
			let mut raw = Vec::new();
			for _ in 0..24 {
				let id = 1 + rng.below(3);
				let (w, h) = (1 + rng.below(4), 1 + rng.below(3));
				let rgba: Vec<u8> = (0..w * h * 4)
					.map(|_| rng.next().to_le_bytes()[0])
					.collect();
				let size = 4 * (1 + rng.below(6));
				let rgba_keys = format!("f=32,s={w},v={h},i={id}");
				let chunks = match rng.below(17) {
					0 => vec!["text é\r\n\x1b[1mb\x1b[m ".as_bytes().to_vec()],
					1 => chunked(&format!("a=t,{rgba_keys},q=2"), &rgba, size),
					// Placed where the text around it puts the cursor.
					2 => {
						let mut chunks = chunked(&format!("a=T,{rgba_keys},X=3,z=-1"), &rgba, size);
						chunks.insert(0, b"x".to_vec());
						chunks.push(b"y\r\n".to_vec());
						chunks
					},
					3 => {
						let rgb: Vec<u8> = rgba.chunks(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
						chunked(&format!("a=T,f=24,s={w},v={h},i={id}"), &rgb, size)
					},
					4 => chunked(&format!("a=t,f=100,i={id}"), &png(w as u32, h as u32, &rgba), size),
					5 => {
						let deflated = miniz_oxide::deflate::compress_to_vec_zlib(&rgba, 6);
						chunked(&format!("a=t,o=z,{rgba_keys}"), &deflated, size)
					},
					// Refused or broken uploads.
					6 => match rng.below(4) {
						0 => chunked(&format!("a=t,{rgba_keys}"), &rgba[1..], size),
						1 => chunked(&format!("a=t,f=7,s=1,v=1,i={id}"), b"abc", size),
						2 => chunked(&format!("a=T,f=32,s=20000,v=1,i={id}"), &rgba, size),
						_ => chunked(&format!("a=t,f=100,i={id}"), b"not a PNG", size),
					},
					7 => vec![
						[&b"\x1b_Ga=d,d=A\x1b\\"[..], b"\x1b_Ga=d\x1b\\"][rng.below(2)].to_vec(),
						format!("\x1b_Ga=d,d=I,i={id}\x1b\\").into_bytes(),
					],
					8 => vec![format!("\x1b_Ga=p,i={id},c=1,r=1\x1b\\").into_bytes()],
					// An upload something else interrupts, which aborts it or
					// not.
					9 => {
						let mut chunks = chunked(&format!("a=T,{rgba_keys}"), &rgba, size);
						let between: &[u8] = [
							&b"z"[..],
							b"\x1b[?1049h",
							b"\x1b_Ga=d\x1b\\",
							b"\x1b_tern;img;0\x1b\\",
							b"\x1b_Ga=p,i=1\x1b\\",
						][rng.below(5)];
						chunks.insert(1.min(chunks.len()), between.to_vec());
						chunks
					},
					10 => {
						let blob = &rgba[..rgba.len().min(9)];
						let body = STANDARD.encode(blob);
						vec![format!("\x1b_tsp;b;mime=image/png;{body}\x1b\\").into_bytes()]
					},
					// A reference the program wrote itself.
					11 => vec![format!("\x1b_tern;img;{}\x1b\\", rng.below(4)).into_bytes()],
					12 => vec![[&b"\x1b[?1049h"[..], b"\x1b[?1049l"][rng.below(2)].to_vec()],
					13 => vec![apc(&format!("a=f,{rgba_keys}"), &rgba)],
					14 => vec![apc(&format!("a=q,{rgba_keys}"), &rgba)],
					15 => chunked(&format!("a=T,I=7,f=32,s={w},v={h}"), &rgba, size),
					_ => chunked(&format!("a=t,i={id},f=32,s=2,v=1"), &[1, 2, 3, 4, 5, 6, 7, 8], 4),
				};
				raw.extend(chunks.concat());
			}
			raw.extend_from_slice(b"\r\nend");

			// The host parses the output in reads of any size; the mirror is
			// fed what the host relays, pumping now and then.
			let mut mirrored = Mirrored::new(&config);
			let max = [1, 2, 7, 40, 600, 5000][rng.below(6)];
			let mut at = 0;
			while at < raw.len() {
				let end = raw.len().min(at + 1 + rng.below(max));
				mirrored.feed(&raw[at..end]);
				if rng.below(3) == 0 {
					mirrored.mirror.pump();
				}
				at = end;
			}
			mirrored.settle();
			let mut alone = Screen::with_config(10, 4, config.clone());
			alone.set_cell_size(CellSize::new(10, 20));
			alone.set_surface_env(crate::SurfaceEnv { enabled: true, ..Default::default() });
			alone.feed(&raw);
			let want = state(&alone);
			assert_eq!(state(&mirrored.host), want, "seed {seed}: the host");
			assert_eq!(state(mirrored.mirror.screen()), want, "seed {seed}, reads up to {max}");
			let blobs = |s: &Screen| -> Vec<String> {
				let mut ids: Vec<String> = s
					.surfaces()
					.blobs
					.values()
					.map(|b| sha256_hex(b.bytes()))
					.collect();
				ids.sort();
				ids
			};
			assert_eq!(blobs(mirrored.mirror.screen()), blobs(&alone), "seed {seed}");
			// One reference per image relayed; the program's own are emptied.
			let references = mirrored
				.imageless
				.array_windows()
				.filter(|&w| w == b"\x1b_tern;img;");
			assert_eq!(references.count(), mirrored.relayed.len(), "seed {seed}");
			relayed += mirrored.relayed.len();
		}
		assert!(relayed > 100, "{relayed} images relayed");
	}
}

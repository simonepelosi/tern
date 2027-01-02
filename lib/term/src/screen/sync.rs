//! Synchronized updates (?2026, or DCS BSU/ESU): while a program holds one,
//! renderers draw the screen as the update began. The screen itself goes on
//! parsing, so queries inside an update are answered at once, and a frame the
//! program completes shows however its output was split into reads: an update
//! that ends and the next that begins in one read leave the frame between
//! them frozen.

use std::sync::atomic::Ordering;

use super::{CursorShape, Marker, NEXT_VERSION, Run, Screen, Selection};
use crate::{
	cell::{Color, Line},
	colors::CursorColors,
};

/// The live screen as a synchronized update began: its [`Frame`] and what
/// draws over it.
#[derive(Debug)]
pub(super) struct Frozen {
	/// Identifies this held update for [`Screen::held_frame`], constant across
	/// resizes so fitting the frame does not reset `SYNC_TIMEOUT`.
	id:             u64,
	/// The frame's [`Shown::version`], bumped whenever the held frame changes
	/// so equal values always read equal runs.
	version:        u64,
	/// What it draws.
	frame:          Frame,
	/// The absolute line number of the first row.
	first:          u64,
	/// The selection.
	selection:      Option<Selection>,
	/// The marker.
	marker:         Option<Marker>,
	/// The marker's version.
	marker_version: u64,
}

/// What a held synchronized update draws: the grid's rows and the cursor,
/// all a snapshot carries of the update ([`Screen::save`]).
#[derive(Debug)]
pub(super) struct Frame {
	/// The grid's rows.
	pub(super) lines:         Vec<Line>,
	/// Whether they are the alternate screen's: the program may switch
	/// buffers while the update holds.
	pub(super) alt_screen:    bool,
	/// The cursor's (row, column), shown or hidden ([`Screen::cursor_cell`]).
	pub(super) cursor:        Option<(u16, u16)>,
	/// Whether the cursor was shown (DECTCEM).
	pub(super) show_cursor:   bool,
	/// [`Screen::cursor_shape`].
	pub(super) shape:         CursorShape,
	/// [`Screen::cursor_shape_set`].
	pub(super) shape_set:     bool,
	/// [`Screen::cursor_blink`].
	pub(super) blink:         bool,
	/// [`crate::Palette::cursor_colors`].
	pub(super) cursor_colors: CursorColors,
}

/// Whether `bytes`, parsed from [`crate::parser::Parser`]'s ground state, are
/// sure to finish by executing `CSI ? 2026 l` (ESU).
fn closes_sync_batch(bytes: &[u8]) -> bool {
	const ESU: &[u8] = b"\x1b[?2026l";
	let Some(prefix) = bytes.strip_suffix(ESU) else {
		return false;
	};
	// Ruling out 7-bit string introducers (`ESC ]`, `ESC P`, `ESC _`, `ESC ^`,
	// `ESC X`) guarantees the parser never enters `State::Str(_)`, and ruling
	// out an unfinished `ESC` (+ intermediates `0x20..=0x2f`) at the end of
	// `prefix` guarantees the parser is in `State::Normal` or `State::Csi` at
	// `ESU`'s leading `0x1b`, where `ESU` always runs `set_synchronized(false)`.
	let mut at = 0;
	while let Some(rel) = memchr::memchr(0x1b, &prefix[at..]) {
		let esc = at + rel;
		let mut next = esc + 1;
		while next < prefix.len() && (0x20..=0x2f).contains(&prefix[next]) {
			next += 1;
		}
		if next >= prefix.len() {
			return false;
		}
		if next == esc + 1 && matches!(prefix[next], b'P' | b'X' | b']' | b'^' | b'_') {
			return false;
		}
		at = next + 1;
	}
	true
}

impl Screen {
	/// Whether a synchronized update is in progress (?2026 / BSU): renderers
	/// draw [`Screen::shown`], the screen as the update began.
	#[must_use]
	pub const fn synchronized(&self) -> bool {
		self.modes.synchronized
	}

	/// What renderers draw: the live screen or, while a synchronized update
	/// holds, the screen as the update began. A viewport scrolled back shows
	/// the live screen (kitty ends the update on a scroll).
	#[must_use]
	pub fn shown(&self) -> Shown<'_> {
		Shown { screen: self, frozen: self.vt.frozen.as_ref().filter(|_| self.scroll.offset == 0) }
	}

	/// Identifies the held synchronized update, new for every update (and
	/// stable across resizes while it holds), or `None` when none holds: how
	/// [`crate::Terminal::pump`] tells an update that just began from the one
	/// it is timing.
	pub(crate) fn held_frame(&self) -> Option<u64> {
		self.vt.frozen.as_ref().map(|frozen| frozen.id)
	}

	/// Begins (BSU) or ends (ESU) a synchronized update. Beginning one
	/// freezes what renderers draw, unless one already holds (as in kitty) or
	/// the batch being parsed ends the update itself ([`Screen::begin_batch`]),
	/// and marks the running command as drawing in the cells
	/// ([`Screen::command_drew`]).
	pub(super) fn set_synchronized(&mut self, on: bool) {
		self.modes.synchronized = on;
		if !on {
			if let Some(frozen) = self.vt.frozen.take() {
				self.vt.frozen_pool = frozen.frame.lines;
			}
			return;
		}
		self.shell.command_drew = true;
		if self.vt.frozen.is_none() && !self.vt.skip_sync_freeze {
			self.freeze();
		}
	}

	/// Ends a held synchronized update, e.g. when the embedder's timeout
	/// expires. Its rows are not kept for another update.
	pub(crate) fn clear_synchronized(&mut self) {
		self.modes.synchronized = false;
		self.vt.frozen = None;
	}

	/// Before parsing `bytes`: an update they both begin and end needs no
	/// frozen frame, as nothing draws until the whole batch is parsed. A
	/// parser that yields only does so at a TSP message, and a batch holding
	/// any string sequence freezes as usual.
	pub(super) fn begin_batch(&mut self, bytes: &[u8]) {
		self.vt.skip_sync_freeze =
			self.vt.frozen.is_none() && !self.mid_sequence() && closes_sync_batch(bytes);
	}

	/// After parsing the bytes given to [`Screen::begin_batch`]. An update
	/// still open (a lens took the end of it) freezes from here on.
	pub(super) fn end_batch(&mut self) {
		self.vt.skip_sync_freeze = false;
		if self.modes.synchronized && self.vt.frozen.is_none() {
			self.freeze();
		}
	}

	/// Fits a held frame to a resize so renderers go on drawing the frame the
	/// update began on rather than leaking the half-drawn one the program has
	/// in flight. Main-screen shrinks drop overflowing top rows (keeping the
	/// bottom content and shifting the cursor up); alternate-screen shrinks
	/// truncate from the bottom. Nothing when no update holds: the update still
	/// ends on its own (ESU or [`crate::pty::SYNC_TIMEOUT`]).
	pub(super) fn fit_held(&mut self, cols: usize, rows: usize) {
		let Some(frozen) = self.vt.frozen.as_mut() else {
			return;
		};
		let frame = &mut frozen.frame;
		for line in &mut frame.lines {
			line.fit(cols);
		}
		let drop = if !frame.alt_screen && rows < frame.lines.len() {
			crate::reflow::content_rows(frame.lines.iter()).saturating_sub(rows)
		} else {
			0
		};
		if drop > 0 {
			frame.lines.drain(..drop);
		}
		frame
			.lines
			.resize_with(rows, || Line::blank(cols, Color::Default));
		let last = |n: usize| u16::try_from(n.saturating_sub(1)).unwrap_or(u16::MAX);
		let drop_u16 = u16::try_from(drop).unwrap_or(u16::MAX);
		frame.cursor = frame
			.cursor
			.map(|(row, col)| (row.saturating_sub(drop_u16).min(last(rows)), col.min(last(cols))));
		frozen.first += drop as u64;
		frozen.selection = None;
		frozen.version = NEXT_VERSION.fetch_add(1, Ordering::Relaxed);
	}

	/// Absolute number of the first row when the frame was frozen, as resized.
	pub(super) fn held_first(&self) -> Option<u64> {
		self.vt.frozen.as_ref().map(|frozen| frozen.first)
	}

	/// Where the frame starts in the reflow stream, unless already evicted.
	pub(super) fn held_row(&self) -> Option<usize> {
		let oldest = self.scroll.pushed - self.scroll.history.len() as u64;
		usize::try_from(self.held_first()?.checked_sub(oldest)?).ok()
	}

	/// Moves a held frame's absolute line numbers by `delta` with the lines
	/// they name, dropping its selection as the live screen's is.
	pub(super) fn shift_held(&mut self, delta: i64) {
		let Some(frozen) = self.vt.frozen.as_mut() else {
			return;
		};
		frozen.first = frozen.first.wrapping_add_signed(delta);
		frozen.selection = None;
		frozen.version = NEXT_VERSION.fetch_add(1, Ordering::Relaxed);
	}

	/// Freezes what renderers draw as the live screen is now, into the rows
	/// of the last update while they are kept: those that did not change
	/// since are not copied again.
	pub(super) fn freeze(&mut self) {
		let mut lines = std::mem::take(&mut self.vt.frozen_pool);
		lines.truncate(self.grid.len());
		for (dst, src) in lines.iter_mut().zip(&self.grid) {
			dst.mirror_cells(src);
			dst.prompt = src.prompt;
			dst.surface = src.surface;
			dst.bar.clone_from(&src.bar);
		}
		lines.extend(self.grid.iter().skip(lines.len()).map(|src| {
			// Stamped before the copy, so the next freeze can tell the row
			// did not change.
			let _ = src.stamp();
			src.clone()
		}));
		self.hold(Frame {
			lines,
			alt_screen: self.alt_screen(),
			cursor: self.cursor_cell_at(0),
			show_cursor: self.modes.show_cursor,
			shape: self.look.cursor_shape,
			shape_set: self.look.cursor_shape_set,
			blink: self.modes.cursor_blink,
			cursor_colors: self.palette.cursor_colors(),
		});
	}

	/// Holds `frame` as what renderers draw, under the live screen's
	/// selection and marker; a snapshot restores the frame it carried so.
	pub(super) fn hold(&mut self, frame: Frame) {
		let version = NEXT_VERSION.fetch_add(1, Ordering::Relaxed);
		self.vt.frozen = Some(Frozen {
			id: version,
			version,
			frame,
			first: self.scroll.pushed,
			selection: self.selection.range(),
			marker: self.scroll.marker.clone(),
			marker_version: self.scroll.marker_version,
		});
	}

	/// The frame a held synchronized update draws; `None` when none holds.
	pub(super) fn held(&self) -> Option<&Frame> {
		self.vt.frozen.as_ref().map(|frozen| &frozen.frame)
	}
}

/// What renderers draw of a [`Screen`] ([`Screen::shown`]): the live screen,
/// or the frame a held synchronized update froze. What reads the screen's
/// text (search, copying, links) reads the live screen instead.
#[derive(Clone, Copy, Debug)]
pub struct Shown<'a> {
	screen: &'a Screen,
	frozen: Option<&'a Frozen>,
}

impl Shown<'_> {
	/// [`Screen::version`] of what shows: equal values read equal runs.
	#[must_use]
	pub const fn version(&self) -> u64 {
		match self.frozen {
			Some(frozen) => frozen.version,
			None => self.screen.version(),
		}
	}

	/// The absolute line number of a row of what shows.
	#[must_use]
	pub fn abs_row(&self, row: u16) -> u64 {
		match self.frozen {
			Some(frozen) => frozen.first + u64::from(row),
			None => self.screen.abs_row(usize::from(row)),
		}
	}

	/// Range-row counterpart of [`Shown::abs_row`].
	#[must_use]
	pub const fn abs_row_at_range(&self, row: i64) -> u64 {
		match self.frozen {
			Some(frozen) => frozen.first.wrapping_add_signed(row),
			None => self.screen.abs_row_at_range(row),
		}
	}

	/// [`Screen::row_stamp`] of what shows.
	#[must_use]
	pub fn row_stamp(&self, row: u16) -> u64 {
		match self.frozen {
			Some(frozen) => frozen.frame.lines.get(usize::from(row)).map_or(0, |line| {
				Screen::frozen_row_stamp(
					line,
					frozen.version,
					frozen.first + u64::from(row),
					frozen.selection,
					frozen.marker.is_some(),
					frozen.marker_version,
					self.screen.cols(),
				)
			}),
			None => self.screen.row_stamp(row),
		}
	}

	/// Range-row counterpart of [`Shown::row_stamp`].
	#[must_use]
	pub fn row_stamp_at_range(&self, row: i64) -> u64 {
		match self.frozen {
			Some(frozen) => usize::try_from(row)
				.ok()
				.and_then(|r| frozen.frame.lines.get(r))
				.map_or(0, |line| {
					Screen::frozen_row_stamp(
						line,
						frozen.version,
						frozen.first.wrapping_add_signed(row),
						frozen.selection,
						frozen.marker.is_some(),
						frozen.marker_version,
						self.screen.cols(),
					)
				}),
			None => self.screen.row_stamp_at_range(row),
		}
	}

	/// [`Screen::runs`] of what shows, with the text typed for a first prompt
	/// drawn ahead of the shell (`screen/ahead.rs`).
	#[must_use]
	pub fn runs(&self, row: u16) -> Vec<Run> {
		let Some(frozen) = self.frozen else {
			let mut runs = self.screen.runs(row);
			self.screen.ahead_text(row, &mut runs);
			return runs;
		};
		frozen
			.frame
			.lines
			.get(usize::from(row))
			.map_or_default(|line| {
				Screen::line_runs(
					line,
					frozen.selection,
					frozen.marker.as_ref(),
					frozen.first + u64::from(row),
				)
			})
	}

	/// Range-row counterpart of [`Screen::has_tall_multicell_at_range`].
	#[must_use]
	pub fn has_tall_multicell_at_range(&self, row: i64) -> bool {
		let Some(frozen) = self.frozen else {
			return self.screen.has_tall_multicell_at_range(row);
		};
		usize::try_from(row)
			.ok()
			.and_then(|r| frozen.frame.lines.get(r))
			.is_some_and(|line| {
				line.cells().iter().any(|c| {
					c.multicell()
						.is_some_and(|b| b.is_origin() && b.cells_high() > 1)
				})
			})
	}

	/// Range-row counterpart of [`Screen::fixed_columns_at_range`].
	#[must_use]
	pub fn fixed_columns_at_range(&self, row: i64) -> Vec<bool> {
		let Some(frozen) = self.frozen else {
			return self.screen.fixed_columns_at_range(row);
		};
		let Some(line) = usize::try_from(row)
			.ok()
			.and_then(|r| frozen.frame.lines.get(r))
		else {
			return Vec::new();
		};
		if !line.cells().iter().any(|c| c.multicell().is_some()) {
			return Vec::new();
		}
		line
			.cells()
			.iter()
			.map(|c| c.multicell().is_some())
			.collect()
	}

	/// Range-row counterpart of [`Shown::runs`].
	#[must_use]
	pub fn runs_at_range(&self, row: i64) -> Vec<Run> {
		let Some(frozen) = self.frozen else {
			let mut runs = self.screen.runs_at_range(row);
			if let Ok(vis) = u16::try_from(row + self.screen.scroll.offset as i64)
				&& usize::from(vis) < self.screen.rows
			{
				self.screen.ahead_text(vis, &mut runs);
			}
			return runs;
		};
		usize::try_from(row)
			.ok()
			.and_then(|r| frozen.frame.lines.get(r))
			.map_or_default(|line| {
				Screen::line_runs(
					line,
					frozen.selection,
					frozen.marker.as_ref(),
					frozen.first.wrapping_add_signed(row),
				)
			})
	}

	/// [`Screen::cursor`] of what shows.
	#[must_use]
	pub fn cursor(&self) -> Option<(u16, u16)> {
		match self.frozen {
			Some(frozen) => frozen.frame.cursor.filter(|_| frozen.frame.show_cursor),
			None => self.screen.cursor(),
		}
	}

	/// Range-row counterpart of [`Shown::cursor`].
	#[must_use]
	pub fn cursor_range(&self) -> Option<(i64, u16)> {
		match self.frozen {
			Some(frozen) => frozen
				.frame
				.cursor
				.filter(|_| frozen.frame.show_cursor)
				.map(|(r, c)| (i64::from(r), c)),
			None => self.screen.cursor_range(),
		}
	}

	/// [`Screen::cursor_cell`] of what shows.
	#[must_use]
	pub fn cursor_cell(&self) -> Option<(u16, u16)> {
		match self.frozen {
			Some(frozen) => frozen.frame.cursor,
			None => self.screen.cursor_cell(),
		}
	}

	/// Range-row counterpart of [`Shown::cursor_cell`].
	#[must_use]
	pub fn cursor_cell_range(&self) -> Option<(i64, u16)> {
		match self.frozen {
			Some(frozen) => frozen.frame.cursor.map(|(r, c)| (i64::from(r), c)),
			None => Some(self.screen.cursor_cell_range()),
		}
	}

	/// [`Screen::cursor_shape`] of what shows.
	#[must_use]
	pub const fn cursor_shape(&self) -> CursorShape {
		match self.frozen {
			Some(frozen) => frozen.frame.shape,
			None => self.screen.cursor_shape(),
		}
	}

	/// [`Screen::cursor_shape_set`] of what shows.
	#[must_use]
	pub const fn cursor_shape_set(&self) -> bool {
		match self.frozen {
			Some(frozen) => frozen.frame.shape_set,
			None => self.screen.cursor_shape_set(),
		}
	}

	/// [`Screen::cursor_blink`] of what shows.
	#[must_use]
	pub const fn cursor_blink(&self) -> bool {
		match self.frozen {
			Some(frozen) => frozen.frame.blink,
			None => self.screen.cursor_blink(),
		}
	}

	/// [`crate::Palette::cursor_colors`] of what shows.
	#[must_use]
	pub const fn cursor_colors(&self) -> CursorColors {
		match self.frozen {
			Some(frozen) => frozen.frame.cursor_colors,
			None => self.screen.palette().cursor_colors(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Inbox, Terminal, pty::Silent};

	/// Row `row` of `shown` as text.
	fn text(shown: Shown<'_>, row: u16) -> String {
		shown.runs(row).into_iter().map(|run| run.text).collect()
	}

	/// The live line numbered `abs` as text.
	fn live_text(s: &Screen, abs: u64) -> String {
		let line = s.line_at_abs(abs).expect("a kept line");
		line
			.cells()
			.iter()
			.filter(|cell| !cell.is_blank())
			.map(|cell| cell.ch())
			.collect()
	}

	#[test]
	fn a_held_update_shows_the_frame_it_began_on() {
		let mut s = Screen::new(10, 3);
		// One update ends and the next begins before it is drawn.
		s.feed(b"\x1b[?2026hone\x1b[?2026l\x1b[?2026h\r\x1b[K\x1b[?25ltw");
		assert_eq!(text(s.shown(), 0), "one");
		assert_eq!(s.shown().cursor(), Some((0, 3)));
		assert_eq!(s.runs(0)[0].text, "tw", "the live screen goes on parsing");
		s.feed(b"o\x1b[?2026l");
		assert_eq!(text(s.shown(), 0), "two");
		assert_eq!(s.shown().cursor(), None);
		// The DCS form; a BSU while an update holds keeps its frame.
		s.feed(b"\x1bP=1s\x1b\\\rsix\x1b[?2026h\rten");
		assert_eq!(text(s.shown(), 0), "two");
		s.feed(b"\x1bP=2s\x1b\\");
		assert_eq!(text(s.shown(), 0), "ten");
	}

	#[test]
	fn a_scroll_shows_the_live_screen_and_a_resize_fits_the_held_frame() {
		let mut s = Screen::with_config(4, 2, crate::Config {
			scrollback_lines: 10,
			..crate::Config::default()
		});
		s.feed(b"a\r\nb\r\nc\x1b[?2026h\r\nd");
		assert_eq!([text(s.shown(), 0), text(s.shown(), 1)], ["b", "c"]);
		s.scroll_display(2);
		assert_eq!([text(s.shown(), 0), text(s.shown(), 1)], ["a", "b"], "live, scrolled back");
		s.scroll_display(-2);
		assert_eq!(text(s.shown(), 1), "c", "held again at the live screen");
		// A resize keeps the update held, its frame fitted: the half-drawn
		// `d` stays hidden until the update ends.
		s.resize(5, 2);
		assert!(s.synchronized(), "the resize keeps the update held");
		assert_eq!([text(s.shown(), 0), text(s.shown(), 1)], ["b", "c"], "the frame is fitted");
		s.feed(b"\x1b[?2026l");
		assert_eq!(text(s.shown(), 1), "d");
	}

	#[test]
	fn the_terminal_draws_each_frame_back_to_back_updates_complete() {
		let inbox = Inbox::new();
		let mut term = Terminal::remote(Screen::new(10, 2), Silent, &inbox);
		let frame = |n: u32| format!("\x1b[H\x1b[2Jframe {n}\x1b[?2026l\x1b[?2026hjunk");
		inbox.push(format!("\x1b[?2026h{}", frame(1)).as_bytes());
		assert!(term.pump(), "the update began on a finished frame");
		assert_eq!(text(term.screen().shown(), 0), "frame 1");
		assert!(!term.pump(), "the same update holds");
		inbox.push(frame(2).as_bytes());
		assert!(term.pump(), "another update began on another finished frame");
		assert_eq!(text(term.screen().shown(), 0), "frame 2");
	}

	#[test]
	fn resizing_a_held_update_keeps_its_bottom_rows_and_their_numbers() {
		let mut s = Screen::with_config(10, 4, crate::Config {
			scrollback_lines: 20,
			..crate::Config::default()
		});
		s.feed(b"r0\r\nr1\r\nr2\r\nr3");
		s.select((2, 0), (2, 1));
		s.feed(b"\x1b[?2026h\r\npartial");
		let held_id = s.held_frame();
		let r2 = s.shown().abs_row(2);
		let version_before = s.shown().version();
		let stamp_before = s.shown().row_stamp(0);
		assert!(s.shown().runs(2)[0].selected);
		assert_eq!(s.shown().cursor(), Some((3, 2)));

		s.resize(10, 2);
		assert!(s.synchronized(), "resizing keeps the update held");
		assert_eq!(s.held_frame(), held_id, "resizing keeps the same update id");
		assert_ne!(s.shown().version(), version_before, "shown version moves with refit");
		assert_ne!(s.shown().row_stamp(0), stamp_before);
		assert_eq!(
			[text(s.shown(), 0), text(s.shown(), 1)],
			["r2", "r3"],
			"main-screen shrink spills top rows instead of chopping bottom content"
		);
		assert_eq!(s.shown().cursor(), Some((1, 2)), "cursor shifts up with spilled rows");
		assert_eq!(s.shown().abs_row(0), r2, "r2 keeps its number, whatever scrolled since");
		assert_eq!(live_text(&s, r2), "r2");
		assert!(s.shown().runs(0).iter().all(|run| !run.selected), "the selection on r2 clears");

		// A width-only change also bumps the shown version.
		let mut s = Screen::new(10, 2);
		s.feed(b"abcdefghij\x1b[?2026h\rlive");
		let wide_version = s.shown().version();
		let wide_id = s.held_frame();
		s.resize(5, 2);
		assert_eq!(s.held_frame(), wide_id);
		assert_ne!(s.shown().version(), wide_version);
		assert_eq!(text(s.shown(), 0), "abcde");
	}

	#[test]
	fn rewrapping_under_a_held_update_keeps_its_first_row_number_on_its_line() {
		let mut s = Screen::with_config(8, 3, crate::Config {
			scrollback_lines: 40,
			..crate::Config::default()
		});
		s.feed(b"previous\r\nabcdefg\r\nhijklmn\r\nopqrstu\x1b[?2026h\r\n1\r\n2");
		assert_eq!(text(s.shown(), 0), "abcdefg");
		// Narrower and shorter at once: `abcdefg` leaves the held frame.
		s.resize(5, 2);
		assert_eq!(text(s.shown(), 0), "hijkl");
		assert_eq!(live_text(&s, s.shown().abs_row(0)), "hijkl");
		s.resize(8, 2);
		assert_eq!(live_text(&s, s.shown().abs_row(0)), "hijklmn");
	}

	#[test]
	fn a_restored_held_update_resizes_as_the_original_does() {
		let config = || crate::Config { scrollback_lines: 20, ..crate::Config::default() };
		let shrink = |mut s: Screen| {
			s.resize(10, 2);
			[text(s.shown(), 0), text(s.shown(), 1)]
		};
		// The buffer switches either way while the update holds.
		for (output, rows) in [
			(&b"r0\r\nr1\r\nr2\r\nr3\x1b[?2026h\x1b[?1049hlive"[..], ["r2", "r3"]),
			(&b"\x1b[?1049hr0\r\nr1\r\nr2\r\nr3\x1b[?2026h\x1b[?1049llive"[..], ["r0", "r1"]),
		] {
			let mut s = Screen::with_config(10, 4, config());
			s.feed(output);
			let copy = Screen::restore(&s.save(), config()).expect("restores");
			assert_eq!(shrink(s), rows);
			assert_eq!(shrink(copy), rows);
		}
	}

	#[test]
	fn restoring_history_above_a_held_update_moves_its_row_numbers() {
		let mut s = Screen::new(10, 2);
		s.feed(b"a\r\nb\r\nc\r\nd\x1b[?2026h\rlive");
		let mut copy = Screen::restore(&s.save(), crate::Config::default()).expect("restores");
		copy
			.restore_history(&s.save_history())
			.expect("restores history");
		assert_eq!(text(copy.shown(), 0), "c");
		assert_eq!(live_text(&copy, copy.shown().abs_row(0)), "c");
	}

	#[test]
	fn resizing_a_held_update_truncates_trailing_blanks_and_alt_screen_from_bottom() {
		let mut s = Screen::new(10, 4);
		s.feed(b"top\r\nnext\x1b[?2026h\r\nlive");
		s.resize(10, 2);
		assert_eq!([text(s.shown(), 0), text(s.shown(), 1)], ["top", "next"]);
		assert_eq!(s.shown().cursor(), Some((1, 4)));

		let mut s = Screen::new(10, 4);
		s.feed(b"\x1b[?1049ha\r\nb\r\nc\r\nd\x1b[?2026h\x1b[Hlive");
		let version_before = s.shown().version();
		s.resize(10, 2);
		assert_ne!(s.shown().version(), version_before);
		assert_eq!([text(s.shown(), 0), text(s.shown(), 1)], ["a", "b"]);
		assert_eq!(s.shown().cursor(), Some((1, 1)));
	}

	#[test]
	fn widening_hidden_output_keeps_the_held_alternate_screens_anchor() {
		for prefix in ["", "old\r\n\r\n\r\n\x1b[H"] {
			let mut s = Screen::new(4, 3);
			s.feed(prefix.as_bytes());
			s.feed(b"\x1b[?1049halt\x1b[?2026h");
			let first = s.shown().abs_row(0);
			s.feed(b"\x1b[?1049labcdefghijklmnopq");
			assert_eq!(s.lines_pushed(), first + 2);
			s.resize(20, 3);
			assert_eq!(s.lines_pushed(), first + 1);
			assert_eq!(s.shown().abs_row(0), first);
			assert_eq!(s.shown().abs_row(1), first + 1);
			assert_eq!(text(s.shown(), 0), "alt");
		}
	}

	#[test]
	fn settling_history_after_a_held_row_was_evicted_leaves_its_number_alone() {
		let mut s = Screen::with_config(4, 3, crate::Config {
			scrollback_lines: 1024,
			..crate::Config::default()
		});
		s.feed(b"old\x1b[?2026h\r");
		for _ in 0..600 {
			s.feed(b"abcdefgh\r\n");
		}
		s.resize_interactive(10, 3);
		assert!(s.has_deferred_reflow());
		let before = s.lines_pushed();
		s.settle_reflow();
		assert!(s.lines_pushed() < before);
		assert_eq!(s.shown().abs_row(0), 0);
		assert_eq!(text(s.shown(), 0), "old");
	}

	#[test]
	fn settling_deferred_reflow_keeps_the_held_row_number_on_its_line() {
		let mut s = Screen::with_config(40, 6, crate::Config {
			scrollback_lines: 5000,
			..crate::Config::default()
		});
		for i in 0..600 {
			s.feed(format!("line{i:04}{}\r\n", "x".repeat(50)).as_bytes());
		}
		s.feed(b"tail\r\n\x1b[?2026h");
		// Hidden output pushes the held rows past what a drag rewraps.
		for _ in 0..2000 {
			s.feed(b"hidden\r\n");
		}
		let held_id = s.held_frame();
		let first = "line0598xxxxxxxxxxxx";
		s.resize_interactive(20, 6);
		assert!(s.has_deferred_reflow());
		assert_eq!(text(s.shown(), 0), first);
		assert_eq!(live_text(&s, s.shown().abs_row(0)), first);
		let interactive_version = s.shown().version();
		let interactive_pushed = s.lines_pushed();
		s.settle_reflow();
		assert!(!s.has_deferred_reflow());
		assert_ne!(s.lines_pushed(), interactive_pushed);
		assert_eq!(s.held_frame(), held_id);
		assert_eq!(live_text(&s, s.shown().abs_row(0)), first);
		assert_ne!(s.shown().version(), interactive_version);
	}

	#[test]
	fn an_update_after_another_freezes_every_row_that_changed_since() {
		let rows = |s: &Screen| {
			(0..s.rows())
				.map(|row| text(s.shown(), row))
				.collect::<Vec<_>>()
		};
		let mut s = Screen::new(16, 4);
		s.feed(b"row0\r\nrow1\r\nrow2\r\nrow3");
		s.feed(b"\x1b[?2026h\x1b[2;1Hedit1");
		assert_eq!(rows(&s), ["row0", "row1", "row2", "row3"]);
		s.feed(b"\x1b[?2026l\x1b[?2026h\x1b[3;1Hedit2");
		assert_eq!(rows(&s), ["row0", "edit1", "row2", "row3"]);
		// Rows that moved without being written.
		s.feed(b"\x1b[?2026l\x1b[4;1H\n\x1b[?2026h\x1b[2J");
		assert_eq!(rows(&s), ["edit1", "edit2", "row3", ""]);
		s.feed(b"\x1b[?2026l\x1b[1;1Ha\r\nb\r\nc\r\nd\x1b[?2026h");
		s.resize(12, 3);
		s.feed(b"\x1b[?2026l\x1b[?2026h\x1b[2J");
		assert_eq!(rows(&s), ["b", "c", "d"]);
	}

	#[test]
	fn a_batch_that_ends_its_updates_freezes_nothing() {
		assert!(closes_sync_batch(b"\x1b[?2026hhello\x1b[?2026l"));
		assert!(!closes_sync_batch(b"\x1b[?2026h\x1b\x1b[?2026l"));
		assert!(!closes_sync_batch(b"\x1b[?2026h\x1b(\x1b[?2026l"));
		assert!(!closes_sync_batch(b"\x1b[?2026h\x1b]0;title\x07\x1b[?2026l"));
		assert!(!closes_sync_batch(b"\x1b[?2026hpartial"));

		let feeds: &[fn(&mut Screen, &[u8])] = &[
			|s, bytes| s.feed(bytes),
			#[cfg(native)]
			|s, bytes| assert_eq!(s.feed_yielding(bytes), bytes.len()),
		];
		for feed in feeds {
			let mut s = Screen::new(16, 2);
			feed(&mut s, b"\x1b[?2026hframe1\x1b[?2026$p\x1b[?2026l");
			assert!(!s.synchronized());
			assert!(s.vt.frozen_pool.is_empty(), "nothing froze");
			assert_eq!(text(s.shown(), 0), "frame1");
			assert_eq!(s.take_replies(), b"\x1b[?2026;1$y", "the mode reads as set inside the update");

			// The first ESC takes the second, so the update never ends.
			feed(&mut s, b"\x1b[?2026h\rchanged\x1b\x1b[?2026l");
			assert!(s.synchronized());
			assert_eq!(text(s.shown(), 0), "frame1");
			feed(&mut s, b"\x1b[2K\rmore\x1b[?2026l\x1b[?2026h\rlast\x1b[?2026l");
			assert_eq!(text(s.shown(), 0), "last");
			// An update split between batches holds the frame before it.
			feed(&mut s, b"\x1b[?2026h\rhalf");
			assert_eq!(text(s.shown(), 0), "last");
			feed(&mut s, b"\rdone\x1b[?2026l");
			assert_eq!(text(s.shown(), 0), "done");
		}
	}

	#[test]
	fn a_quiet_screen_keeps_no_rows_of_past_updates() {
		// Fed by an embedder, which never polls.
		let mut s = Screen::new(80, 20);
		s.feed(b"\x1b[?2026hhello\x1b[?2026l\n");
		assert_eq!(s.vt.frozen_pool.capacity(), 0);

		// Fed by a pump, which polls once output pauses.
		s.feed_tee(b"\x1b[?2026hhello\x1b[?2026l\n".as_slice(), None, None);
		assert_ne!(s.vt.frozen_pool.capacity(), 0, "kept for the next update");
		s.poll_history(
			#[cfg(native)]
			&stencil_thread::Wake::Noop,
		);
		assert_eq!(s.vt.frozen_pool.capacity(), 0);

		// Nor does an update the embedder timed out.
		s.feed(b"\x1b[?2026h");
		s.clear_synchronized();
		assert!(!s.synchronized());
		assert_eq!(s.vt.frozen_pool.capacity(), 0);
	}
}

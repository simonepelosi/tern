//! C0 controls, ESC sequences and CSI sequences: dispatch and the
//! screen operations it calls.

use super::{
	Screen,
	sgr::{apply_sgr, apply_sgr_groups},
};
use crate::{
	cell::{Cell, Prompt, Style},
	events::Event,
	parser::{Csi, Params},
};

impl Screen {
	/// A C0 control byte (`execute`).
	pub(super) fn control(&mut self, byte: u8) {
		match byte {
			0x07 => self.events.push(Event::Bell),
			0x08 => self.cursor_back(1, true),
			0x09 => self.control_tab(),
			0x0a..=0x0c => self.linefeed(),
			0x0d => {
				self.cursor.col = 0;
				self.cursor.wrap_pending = false;
			},
			0x0e => self.vt.shift = 1,
			0x0f => self.vt.shift = 0,
			_ => {},
		}
	}

	/// An ESC sequence.
	pub(super) fn esc_dispatch(&mut self, intermediates: &[u8], byte: u8) {
		match (intermediates, byte) {
			([], b'7') => self.save_cursor(),
			([], b'8') => self.restore_cursor(),
			// IND: down one row, no carriage return and no LNM handling.
			([], b'D') => self.index(),
			// NEL: CR + LF.
			([], b'E') => {
				self.cursor.col = 0;
				self.linefeed();
			},
			// HTS.
			([], b'H') => self.set_tab_stop(),
			// RI.
			([], b'M') => self.reverse_index(),
			// RIS.
			([], b'c') => self.full_reset(),
			// DECALN.
			([b'#'], b'8') => self.alignment_test(),
			// SCS: only `A`, `B`, `0`, `U` and `V` are known.
			([set @ (b'(' | b')')], designation @ (b'A' | b'B' | b'0' | b'U' | b'V')) => {
				self.designate_charset(usize::from(*set == b')'), designation);
			},
			// DECKPAM / DECKPNM are the GUI's (kitty ignores them here), and
			// `ESC % @` / `ESC % G` / `ESC SP F` / `ESC SP G` are ignored.
			_ => {},
		}
	}

	/// The only parameter of a CSI sequence, or `None` when it had more
	/// (which makes the sequence be ignored).
	fn one(csi: &Csi<'_>) -> Option<u32> {
		(csi.params.len() <= 1).then(|| csi.params.get(0))
	}

	/// The count of a handler that treats a zero as one; `None` when the
	/// sequence had too many parameters.
	fn count(csi: &Csi<'_>) -> Option<usize> {
		Self::one(csi).map(|n| if n == 0 { 1 } else { n as usize })
	}

	/// The count of a handler whose *default* is one but which passes an
	/// explicit zero through (SU, SD, `CSI + T`, DECSCUSR and `CSI < u`);
	/// `None` when the sequence had too many parameters.
	fn count_or_default(csi: &Csi<'_>) -> Option<usize> {
		if csi.params.is_empty() {
			return Some(1);
		}
		Self::one(csi).map(|n| n as usize)
	}

	/// Plain cursor/edit commands whose only parameter defaults to zero.
	/// Shared by the parser's scalar path and a split or grouped CSI.
	pub(super) fn csi_cursor_edit(&mut self, op: u8, n: u32) -> bool {
		match op {
			b'@' => self.insert_blanks(n.max(1) as usize),
			b'b' => self.repeat(n.clamp(1, 65_535) as usize),
			b'A' => self.cursor_vertical(n as usize, true, false),
			b'B' | b'e' => self.cursor_vertical(n as usize, false, false),
			b'C' | b'a' => self.cursor_forward(n as usize),
			b'D' => self.cursor_back(n as usize, false),
			b'E' => self.cursor_vertical(n as usize, false, true),
			b'F' => self.cursor_vertical(n as usize, true, true),
			b'G' | b'`' => self.cursor_to_column(n as usize),
			b'd' => self.cursor_to_line(n as usize),
			b'H' | b'f' => self.cursor_position(n as usize, 0),
			b'J' => self.erase_display(n, false),
			b'K' => self.erase_line(n, false),
			b'L' => self.insert_lines(n.max(1) as usize),
			b'M' => self.delete_lines(n.max(1) as usize),
			b'P' => self.delete_chars(n.max(1) as usize),
			_ => return false,
		}
		true
	}

	/// A CSI sequence. SGR and
	/// CUP dominate ordinary TUI redraws and need no extended dispatch.
	#[inline]
	pub(super) fn csi_dispatch(&mut self, csi: &Csi<'_>) {
		if csi.leader.is_none() && csi.intermediates.is_empty() {
			match csi.final_byte {
				b'm' => {
					apply_sgr(&mut self.cursor.style, csi.params);
					return;
				},
				b'H' | b'f' => {
					if csi.params.len() <= 2 {
						self.cursor_position(csi.params.get(0) as usize, csi.params.get(1) as usize);
					}
					return;
				},
				_ => {},
			}
		}
		self.csi_other(csi);
	}

	fn csi_other(&mut self, csi: &Csi<'_>) {
		let params = csi.params;
		match (csi.leader, csi.intermediates, csi.final_byte) {
			// CHT.
			(None, [], b'I') => {
				if let Some(n) = Self::one(csi) {
					for _ in 0..n.max(1) {
						self.tab(false);
						// Further tabs stay in the last column.
						if self.cursor.col + 1 == self.cols {
							break;
						}
					}
				}
			},
			// CBT.
			(None, [], b'Z') => {
				if let Some(n) = Self::one(csi) {
					self.back_tab(n as usize);
				}
			},
			// Selective ED.
			(Some(b'?'), [], b'J') => {
				if let Some(n) = Self::one(csi) {
					self.erase_display(n, true);
				}
			},
			// Selective EL.
			(Some(b'?'), [], b'K') => {
				if let Some(n) = Self::one(csi) {
					self.erase_line(n, true);
				}
			},
			// XTPUSHCOLORS / XTPOPCOLORS / XTREPORTCOLORS.
			(None, [b'#'], b'P') => {
				if let Some(n) = Self::one(csi) {
					self.push_colors(n);
				}
			},
			(None, [b'#'], b'Q') => {
				if let Some(n) = Self::one(csi) {
					self.pop_colors(n);
				}
			},
			(None, [b'#'], b'R') => self.report_colors(),
			// ECH.
			(None, [], b'X') => {
				if let Some(n) = Self::count(csi) {
					let x = self.cursor_x();
					let end = x.saturating_add(n);
					self.erase(self.cursor.row, x, end, false);
				}
			},
			// DA1 / DA2.
			(None, [], b'c') => {
				if let Some(n) = Self::one(csi) {
					self.report_device_attributes(n, csi.leader);
				}
			},
			(Some(b'>'), [], b'c') => {
				if let Some(n) = Self::one(csi) {
					self.report_device_attributes(n, csi.leader);
				}
			},
			// TBC.
			(None, [], b'g') => {
				if let Some(n) = Self::one(csi) {
					self.clear_tab_stop(n);
				}
			},
			// SM / RM (ANSI) and DECSET / DECRST.
			(None, [], b'h' | b'l') => {
				let on = csi.final_byte == b'h';
				for param in params.iter() {
					self.set_ansi_mode(param[0], on);
				}
			},
			(Some(b'?'), [], b'h' | b'l') => {
				let on = csi.final_byte == b'h';
				for param in params.iter() {
					self.set_private_mode(param[0], on);
				}
			},
			// XTMODKEYS: only modifyOtherKeys (resource 4) changes key
			// encoding here; no resource resets all of them.
			(Some(b'>'), [], b'm') => {
				if params.is_empty() {
					self.modes.modify_other_keys = 0;
				} else if params.get(0) == 4 {
					let level = if params.len() > 1 { params.get(1) } else { 0 };
					self.modes.modify_other_keys = u8::try_from(level.min(2)).unwrap_or(0);
				}
			},
			// XTQMODKEYS: reports the modifyOtherKeys level.
			(Some(b'?'), [], b'm') => {
				if params.get(0) == 4 {
					let reply = format!("\x1b[>4;{}m", self.modes.modify_other_keys);
					self.replies.extend_from_slice(reply.as_bytes());
				}
			},
			// DSR.
			(None, [], b'n') => {
				if let Some(n) = Self::one(csi) {
					self.report_device_status(n, false);
				}
			},
			(Some(b'?'), [], b'n') => {
				if let Some(n) = Self::one(csi) {
					self.report_device_status(n, true);
				}
			},
			// XTMODKEYS disable: `CSI > 4 n` turns modifyOtherKeys off.
			(Some(b'>'), [], b'n') => {
				if params.is_empty() || params.get(0) == 4 {
					self.modes.modify_other_keys = 0;
				}
			},
			// DECSTR and DECRQM.
			(None, [b'!'], b'p') => {
				if params.is_empty() {
					self.soft_reset();
				}
			},
			(None, [b'$'], b'p') => {
				if let Some(n) = Self::one(csi) {
					self.report_mode_status(n, false);
				}
			},
			(Some(b'?'), [b'$'], b'p') => {
				if let Some(n) = Self::one(csi) {
					self.report_mode_status(n, true);
				}
			},
			// DECSCUSR: `CSI SP q` is the same as `CSI 1 SP q`.
			(None, [b' '], b'q') => {
				if let Some(n) = Self::count_or_default(csi) {
					self.set_cursor_shape(n as u32);
				}
			},
			// Multiple cursors and XTVERSION.
			(Some(b'>'), [b' '], b'q') => self.multi_cursor(params),
			(Some(b'>'), [], b'q') => {
				if let Some(n) = Self::one(csi) {
					self.report_version(n);
				}
			},
			// DECSTBM, DECCARA and XTRESTORE.
			(None, [], b'r') => {
				if params.len() <= 2 {
					self.set_region(params.get(0), params.get(1));
				}
			},
			(None, [b'$'], b'r') => self.deccara(params),
			(Some(b'?'), [], b'r') => {
				if params.is_empty() {
					self.restore_modes();
				} else {
					for param in params.iter() {
						self.restore_mode(param[0]);
					}
				}
			},
			// SCOSC and XTSAVE.
			(None, [], b's') => {
				if params.is_empty() {
					self.save_cursor();
				}
			},
			(Some(b'?'), [], b's') => {
				if params.is_empty() {
					self.save_modes();
				} else {
					for param in params.iter() {
						self.save_mode(param[0]);
					}
				}
			},
			// Window manipulation.
			(None, [], b't') => self.window_manipulation(csi),
			// SCORC and the keyboard protocol.
			(None, [], b'u') => {
				if params.is_empty() {
					self.restore_cursor();
				}
			},
			(Some(b'?'), [], b'u') => self.report_key_flags(),
			// `CSI = flags ; mode u`: the mode defaults to 1 (replace).
			(Some(b'='), [], b'u') => {
				if params.len() <= 2 {
					let mode = if params.len() > 1 { params.get(1) } else { 1 };
					self.set_key_flags(params.get(0), mode);
				}
			},
			(Some(b'>'), [], b'u') => {
				if let Some(n) = Self::one(csi) {
					self.push_key_flags(n);
				}
			},
			// `CSI < u` pops one entry by default.
			(Some(b'<'), [], b'u') => {
				if let Some(n) = Self::count_or_default(csi) {
					self.pop_key_flags(n as u32);
				}
			},
			// SU, SD and unscroll: a missing count means one.
			(None, [], b'S') => {
				if let Some(n) = Self::count_or_default(csi) {
					self.scroll_up(n);
				}
			},
			(None, [], b'T') => {
				if let Some(n) = Self::count_or_default(csi) {
					self.scroll_down(n);
				}
			},
			(None, [b'+'], b'T') => {
				if let Some(n) = Self::count_or_default(csi) {
					self.unscroll(n);
				}
			},
			// DECST8C: reset the tab stops.
			(Some(b'?'), [], b'W') => {
				if params.len() == 1 && params.get(0) == 5 {
					self.reset_tab_stops();
				}
			},
			// DECSACE.
			(None, [b'*'], b'x') => {
				if let Some(n) = Self::one(csi) {
					self.modes.decsace = n == 2;
				}
			},
			(None, [], op) => {
				if let Some(n) = Self::one(csi) {
					self.csi_cursor_edit(op, n);
				}
			},
			_ => {},
		}
	}

	/// DECSCUSR: the default parameter is 1. `0` and `7` and above clear the
	/// explicit shape, which renders as the default block but is reported as
	/// `1` by DECRQSS.
	const fn set_cursor_shape(&mut self, mode: u32) {
		if mode == 0 {
			self.look.cursor_shape_set = false;
			self.modes.cursor_blink = true;
			return;
		}
		self.modes.cursor_blink = mode % 2 == 1;
		self.look.cursor_shape_set = true;
		self.look.cursor_shape = match mode {
			1 | 2 => super::CursorShape::Block,
			3 | 4 => super::CursorShape::Underline,
			5 | 6 => super::CursorShape::Beam,
			_ => {
				self.look.cursor_shape_set = false;
				return;
			},
		};
	}

	/// `CSI Ps t`: report the size or manipulate the title stack.
	fn window_manipulation(&mut self, csi: &Csi<'_>) {
		let params = csi.params;
		if params.is_empty() {
			return;
		}
		// `CSI 22;0;0 t` (weechat, ncurses) is treated as `CSI 22;0 t`.
		let len = if params.len() == 3 && params.get(2) == 0 {
			2
		} else {
			params.len()
		};
		if len > 2 {
			return;
		}
		match params.get(0) {
			14 | 16 | 18 => self.report_size(params.get(0), params.get(1)),
			22 | 23 => self.manipulate_title_stack(params.get(0), params.get(1)),
			_ => {},
		}
	}

	/// ED: erase in display.
	pub(super) fn erase_display(&mut self, how: u32, private: bool) {
		self.vt.printed += 1;
		let how = if how == 22 {
			self.move_into_scrollback();
			2
		} else {
			how
		};
		let (from, to) = match how {
			0 => (self.cursor.row + 1, self.rows),
			1 => (0, self.cursor.row),
			2 | 3 => (0, self.rows),
			_ => return,
		};
		if how != 1 {
			self.scroll.reached = 0;
		}
		if how >= 2 {
			self.scroll.relined += 1;
			self.look.extra_cursors.clear();
			self.graphics_clear(how == 3);
		}
		if to > from {
			if private {
				self.erase_rows_text(from, to);
			} else {
				self.erase_rows(from, to);
			}
		}
		if how < 2 {
			self.erase_line(how, private);
		}
		if how == 1 {
			// kitty also drops the shell-integration mark of the cursor row.
			self.grid[self.cursor.row].prompt = Prompt::None;
		}
		if how == 3 && !self.alt_screen() {
			self.clear_history();
		}
		if how >= 2 && !self.alt_screen() {
			self.scroll.cleared = true;
		}
	}

	/// ED 22: copies the screen into the scrollback first; only a full-screen
	/// main buffer does it.
	fn move_into_scrollback(&mut self) {
		if self.alt_screen() || self.vt.top != 0 || self.vt.bottom + 1 != self.rows {
			return;
		}
		let mut n = self.rows;
		while n > 0
			&& self.grid[n - 1].bar.is_none()
			&& self.grid[n - 1].cells().iter().all(|cell| cell.is_blank())
		{
			n -= 1;
		}
		while n > 0 {
			self.index_up(0, n - 1, 1, true);
			n -= 1;
		}
	}

	/// EL: erase in line.
	fn erase_line(&mut self, how: u32, private: bool) {
		self.vt.printed += 1;
		let x = self.cursor_x();
		let (start, len) = match how {
			0 => (x, self.cols.saturating_sub(x)),
			1 => (0, x + 1),
			2 => (0, self.cols),
			_ => return,
		};
		if len > 0 {
			let row = self.cursor.row;
			self.erase(row, start, start + len, private);
		}
	}

	/// IL (insert lines): inserts blank rows at the cursor inside
	/// the scroll region and returns the carriage.
	fn insert_lines(&mut self, count: usize) {
		let row = self.cursor.row;
		if row < self.vt.top || row > self.vt.bottom {
			return;
		}
		let count = count.max(1).min(self.vt.bottom + 1 - row);
		self.scroll.relined += 1;
		self.clear_multicells_intersecting(row..self.vt.bottom + 1, 0..self.cols, true);
		self.grid.make_contiguous()[row..=self.vt.bottom].rotate_right(count);
		for r in row..row + count {
			self.grid[r] = self.default_line();
		}
		self.clear_selection();
		self.cursor.col = 0;
		self.cursor.wrap_pending = false;
	}

	/// DL (delete lines): deletes `count` rows at the cursor inside
	/// the scroll region and returns the carriage.
	fn delete_lines(&mut self, count: usize) {
		let row = self.cursor.row;
		if row < self.vt.top || row > self.vt.bottom {
			return;
		}
		let count = count.max(1).min(self.vt.bottom + 1 - row);
		self.scroll.relined += 1;
		self.clear_multicells_intersecting(row..self.vt.bottom + 1, 0..self.cols, true);
		self.grid.make_contiguous()[row..=self.vt.bottom].rotate_left(count);
		for r in self.vt.bottom + 1 - count..=self.vt.bottom {
			self.grid[r] = self.default_line();
		}
		self.clear_selection();
		self.cursor.col = 0;
		self.cursor.wrap_pending = false;
	}

	/// DECSTBM (set margins): sets the scroll region (only regions of at
	/// least two rows pass) and homes the cursor.
	fn set_region(&mut self, top: u32, bottom: u32) {
		let top = if top == 0 { 1 } else { top as usize }.min(self.rows);
		let bottom = if bottom == 0 {
			self.rows
		} else {
			bottom as usize
		}
		.min(self.rows);
		if bottom > top {
			self.vt.top = top - 1;
			self.vt.bottom = bottom - 1;
			self.cursor_position(1, 1);
		}
	}

	/// DECALN (align): fills the screen with `E`, drops the margins
	/// and homes the cursor.
	fn alignment_test(&mut self) {
		self.vt.top = 0;
		self.vt.bottom = self.rows - 1;
		self.cursor_position(1, 1);
		self.clear_multicells_intersecting(0..self.rows, 0..self.cols, false);
		for line in &mut self.grid {
			line.cells_mut().fill(Cell::text('E', Style::DEFAULT, 0));
			line.wrapped = false;
			line.prompt = Prompt::None;
			line.bar = None;
		}
	}

	/// DECCARA (`CSI Pt;Pl;Pb;Pr;…$r`, SGR with a region): applies SGR
	/// parameters to a rectangle of cells when DECSACE says so, and to the
	/// stream between the corners otherwise. Missing corners span the whole
	/// screen, or just the scroll region in origin mode.
	fn deccara(&mut self, params: &Params) {
		let corners = |start, end, first: usize, last: usize| {
			let coordinate = |n: u32| first + (n.saturating_sub(1) as usize).min(last - first);
			(coordinate(start), if end == 0 { last } else { coordinate(end) })
		};
		let (first, last) = if self.modes.origin {
			(self.vt.top, self.vt.bottom)
		} else {
			(0, self.rows - 1)
		};
		let (top, bottom) = corners(params.get(0), params.get(2), first, last);
		let (left, right) = corners(params.get(1), params.get(3), 0, self.cols - 1);
		let rectangle = self.modes.decsace;
		if top > bottom || (left > right && (rectangle || top == bottom)) {
			return;
		}
		let sgr = params.iter().skip(4);
		for row in top..=bottom {
			let from = if rectangle || row == top { left } else { 0 };
			let to = if rectangle || row == bottom {
				right
			} else {
				self.cols - 1
			};
			for cell in &mut self.grid[row].cells_mut()[from..=to] {
				apply_sgr_groups(cell.style_mut(), sgr.clone());
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgb8;

	use super::*;
	use crate::{
		Screen,
		cell::{Attrs, Color, Pen, Underline, Width},
	};

	/// A `cols`×`rows` screen fed `input`.
	fn screen(cols: u16, rows: u16, input: &str) -> Screen {
		let mut screen = Screen::new(cols, rows);
		screen.feed(input.as_bytes());
		screen
	}

	/// Visible row `row` as text, trimmed: cells
	/// nothing was printed into read as spaces and trailing ones are dropped,
	/// whatever their colors.
	fn text(screen: &Screen, row: u16) -> String {
		let line = &screen.grid[usize::from(row)];
		let end = line
			.cells()
			.iter()
			.rposition(|cell| cell.ch() != '\0' || cell.has_extra() || cell.width() == Width::Spacer)
			.map_or_default(|last| last + 1);
		let mut out = String::new();
		for col in 0..end {
			line.push_text(col, &mut out);
		}
		out
	}

	/// Every visible row as text.
	fn rows(screen: &Screen) -> Vec<String> {
		(0..screen.rows()).map(|row| text(screen, row)).collect()
	}

	/// The wrap flags of every visible row.
	fn wrapped(screen: &Screen) -> Vec<bool> {
		(0..screen.rows())
			.map(|row| screen.grid[usize::from(row)].wrapped)
			.collect()
	}

	/// Visible row `row` (honoring the scroll offset) as the renderer sees
	/// it, for rows that came out of the scrollback.
	fn visible_text(screen: &Screen, row: u16) -> String {
		screen.runs(row).into_iter().map(|run| run.text).collect()
	}

	#[test]
	fn c0_controls() {
		// BS moves to column 1, so `c` overwrites `b` and `X` overwrites `a`;
		// VT is a linefeed that keeps the column.
		let s = screen(10, 3, "ab\x08c\rX\nde\x0bf");
		assert_eq!(rows(&s), ["Xc", " de", "   f"]);
		// LNM (mode 20): LF also returns the carriage.
		let s = screen(10, 3, "\x1b[20hax\r\nb");
		assert_eq!(rows(&s), ["ax", "b", ""]);
		// Without LNM the column survives the linefeed.
		let s = screen(10, 3, "\x1b[20lax\nyb");
		assert_eq!(rows(&s), ["ax", "  yb", ""]);
		let mut s = screen(10, 1, "\x07");
		assert_eq!(s.take_events(), [Event::Bell]);
	}

	#[test]
	fn bell_is_reported() {
		let mut s = screen(4, 2, "\x07\x07");
		assert_eq!(s.take_events().len(), 2);
		assert_eq!(s.take_events(), []);
	}

	#[test]
	fn scalar_and_incremental_csi_agree() {
		let mut whole = Screen::new(12, 5);
		let mut split = Screen::new(12, 5);
		// Bytewise input never enters the complete-CSI path. Compare after
		// each step so a later reset or erase can't hide an earlier error.
		let steps: &[&[u8]] = &[
			b"\x1b[2;4r\x1b[?6h\x1b[2;3H",
			b"\x1b[H\x1b[;7f\x1b[6n",
			b"\x1b[3;f\x1b[6n\x1b[2H",
			b"\x1b[?1h\x1b[?1$p\x1b[?1l\x1b[?1$p",
			b"\x1b[?6;7l\x1b[2:3;4H\x1b[6n",
			b"\x1b[1;38;2;40;50;60mX",
			b"\x1b[31mY\x1b[3b",
			b"\x1b[D\x1b[0@Z",
			b"\x1b[2A\x1b[0B\x1b[3C\x1b[4G",
			b"\x1b[4:3mU\x1b[24m",
			b"\x1b[5D\x1b[2P\x1b[K",
			b"\x1b[7;9D\x1b[2:8C", // Too many groups; then one group with a subparameter.
			b"\x1b[1\x07A\x1b[6n", // Embedded control and a query with side effects.
			b"\x1b[99999999999999999DZ\x1b[mR",
			b"\x1b[2L\x1b[M\x1b[J",
		];
		for &step in steps {
			whole.feed(step);
			for byte in step.chunks(1) {
				split.feed(byte);
			}
			assert_eq!(whole.cursor(), split.cursor());
			assert_eq!(whole.cursor.style, split.cursor.style);
			assert_eq!(whole.used_rows(), split.used_rows());
			assert_eq!(whole.take_events(), split.take_events());
			assert_eq!(whole.take_replies(), split.take_replies());
			for row in 0..whole.rows() {
				assert_eq!(whole.runs(row), split.runs(row), "after {step:?}, row {row}");
			}
		}
	}

	#[test]
	fn cursor_movement_matches_kitty() {
		let mut s = screen(5, 5, &"12345".repeat(5));
		assert_eq!(s.cursor(), Some((4, 4)));
		s.feed(b"\x1b[2A");
		assert_eq!(s.cursor(), Some((2, 4)));
		s.feed(b"\x1b[F");
		assert_eq!(s.cursor(), Some((1, 0)), "CPL");
		s.feed(b"\x1b[3C");
		assert_eq!(s.cursor(), Some((1, 3)));
		s.feed(b"\x1b[D");
		assert_eq!(s.cursor(), Some((1, 2)));
		s.feed(b"\x1b[B");
		assert_eq!(s.cursor(), Some((2, 2)));
		s.feed(b"\x1b[5E");
		assert_eq!(s.cursor(), Some((4, 0)));
		// CNL/CPL, CHA/HPA, VPA, HVP.
		s.feed(b"\x1b[2F\x1b[3`");
		assert_eq!(s.cursor(), Some((2, 2)));
		s.feed(b"\x1b[4d");
		assert_eq!(s.cursor(), Some((3, 2)));
		s.feed(b"\x1b[1;1f\x1b[9;9H");
		assert_eq!(s.cursor(), Some((4, 4)));
		// Sequences with more parameters than kitty allows are ignored.
		s.feed(b"\x1b[1;2;3A");
		assert_eq!(s.cursor(), Some((4, 4)));
		s.feed(b"\x1b[2;2H");
		assert_eq!(s.cursor(), Some((1, 1)));
	}

	#[test]
	fn cht_stops_at_the_last_column() {
		// Counted out in full, these take minutes.
		let mut s = screen(20, 2, "ab");
		s.feed("\x1b[4294967295I".repeat(16).as_bytes());
		assert_eq!(s.cursor(), Some((0, 19)));
		s.feed(b"c");
		assert_eq!(rows(&s), [format!("ab{}c", " ".repeat(17)), String::new()]);
		// With a stop in every column a count is as many columns.
		let mut s = screen(20, 1, &" \x1bH".repeat(19));
		s.feed(b"\r\x1b[7I");
		assert_eq!(s.cursor(), Some((0, 7)));
		s.feed(b"\x1b[12I");
		assert_eq!(s.cursor(), Some((0, 19)));
	}

	#[test]
	fn index_and_reverse_index_match_kitty() {
		let mut s = screen(5, 5, &"12345".repeat(5));
		s.feed(b"\x1bD");
		assert_eq!(text(&s, 4), "");
		for row in 0..4 {
			assert_eq!(text(&s, row), "12345");
		}
		s.feed("12345".repeat(5).as_bytes());
		s.feed(b"\x1b[5A\x1bM");
		assert_eq!(text(&s, 0), "");
		for row in 1..5 {
			assert_eq!(text(&s, row), "12345");
		}
	}

	#[test]
	fn char_manipulation_matches_kitty() {
		let bold = "\x1b[1m";
		let init = format!("abcde{bold}\x1b[4D");
		let mut s = screen(5, 5, &format!("{init}\x1b[2@"));
		assert_eq!(text(&s, 0), "a  bc");
		assert!(s.grid[0].cells()[1].pen().attrs.contains(Attrs::BOLD));
		s.feed(b"\x1b[D\x1b[20@");
		assert_eq!(text(&s, 0), "");
		s.feed(b"x\xe3\x82\xb3\xe3\x82\xb3");
		s.feed(b"\x1b[5D\x1b[@");
		assert_eq!(text(&s, 0), " x\u{30b3}");
		assert_eq!(s.grid[0].cells()[2].width(), Width::Wide);
		let s = screen(5, 5, &format!("{init}\x1b[2P"));
		assert_eq!(text(&s, 0), "ade");
		let mut s = screen(5, 5, "");
		s.feed(b"\x1b[1;2r\x1b[4;1Habcde\x1b[1G\x1b[2P");
		assert_eq!(text(&s, 3), "cde", "DCH works outside the margins");
		let mut s = screen(5, 5, &format!("{init}\x1b[2X"));
		assert_eq!(text(&s, 0), "a  de");
		s.feed(b"\x1b[20X");
		assert_eq!(text(&s, 0), "a");
		let s = screen(5, 5, &format!("{init}\x1b[K"));
		assert_eq!(text(&s, 0), "a");
		assert!(s.grid[0].cells()[1].pen().attrs.contains(Attrs::BOLD));
		assert!(!s.grid[0].cells()[0].pen().attrs.contains(Attrs::BOLD));
		let s = screen(5, 5, &format!("{init}\x1b[1K"));
		assert_eq!(text(&s, 0), "  cde");
		let s = screen(5, 5, &format!("{init}\x1b[2K"));
		assert_eq!(text(&s, 0), "");
		let s = screen(5, 5, &format!("{init}\x1b[?2K"));
		assert_eq!(text(&s, 0), "");
		let attrs = s.grid[0].cells()[1].pen().attrs;
		assert!(!attrs.contains(Attrs::BOLD), "selective EL keeps the colors");
	}

	#[test]
	fn erase_in_display_matches_kitty() {
		let fill = "\x1b[2;3H\x1b[1m";
		let start = &"12345".repeat(5);
		let s = screen(5, 5, &format!("{start}{fill}\x1b[0J"));
		assert_eq!(rows(&s), ["12345", "12", "", "", ""]);
		assert_eq!(wrapped(&s), [true, false, false, false, false]);
		let s = screen(5, 5, &format!("{start}{fill}\x1b[1J"));
		assert_eq!(rows(&s), ["", "   45", "12345", "12345", "12345"]);
		assert_eq!(wrapped(&s), [false, true, true, true, false]);
		let s = screen(5, 5, &format!("{start}{fill}\x1b[2J"));
		assert_eq!(rows(&s), ["", "", "", "", ""]);
		assert!(s.grid[0].cells()[1].pen().attrs.contains(Attrs::BOLD));
		assert_eq!(wrapped(&s), [false; 5]);
		let s = screen(5, 5, &format!("{start}{fill}\x1b[?2J"));
		assert_eq!(rows(&s), ["", "", "", "", ""]);
		assert!(!s.grid[0].cells()[1].pen().attrs.contains(Attrs::BOLD));
		// ED 22 copies the screen into the scrollback before erasing.
		let mut s = screen(5, 5, "one\r\ntwo\r\nthree\x1b[22J");
		assert_eq!(rows(&s), ["", "", "", "", ""]);
		assert_eq!(s.history_len(), 3);
		s.scroll_display(3);
		assert_eq!(visible_text(&s, 0), "one");
		assert_eq!(visible_text(&s, 1), "two");
		assert_eq!(visible_text(&s, 2), "three");
		// ED 3 clears the scrollback too.
		let s = screen(5, 3, "one\r\ntwo\r\nthree\r\nfour\x1b[3J");
		assert_eq!(s.history_len(), 0);
	}

	#[test]
	fn a_screen_stays_cleared_until_it_scrolls() {
		// `clear` (ED 2, no ED 3) over a scrollback, then a prompt and a
		// command's output below the top row: a view must keep the top row at
		// its top instead of showing the scrollback above it.
		let mut s = screen(10, 4, &format!("{}\x1b[H\x1b[2J$ ls\r\na\r\n$ ", "x\r\n".repeat(8)));
		assert!(s.history_len() > 0);
		assert!(s.cleared());
		assert_eq!(s.used_rows(), 3);
		let copy = Screen::restore(&s.save(), crate::Config::default()).expect("restores");
		assert!(copy.cleared(), "carried by snapshots");
		// Scrolled, the screen is no longer a cleared one.
		s.feed(b"1\r\n2\r\n3\r\n4\r\n5\x1b[2;1H\x1b[J");
		assert!(!s.cleared());
		assert_eq!(s.used_rows(), 2);
		// A full-screen program's clears leave the main screen's flag alone.
		s.feed(b"\x1b[?1049h\x1b[2J");
		assert!(!s.cleared());
		s.feed(b"\x1b[?1049l");
		assert!(!s.cleared());
	}

	#[test]
	fn a_redraw_in_place_keeps_the_rows_the_cursor_left_in_use() {
		// A live table redrawn over itself: up over it, each row erased and
		// rewritten. Parsed halfway, the blank row under it stays in use, or
		// a view ending at the rows in use would jump a row.
		let mut s = screen(10, 6, "$ run\r\none\r\ntwo\r\n");
		assert_eq!(s.used_rows(), 4);
		s.feed(b"\x1b[2A\x1b[2Kone\r\n\x1b[2Kt");
		assert_eq!(s.used_rows(), 4);
		s.feed(b"wo\r\n\x1b[J");
		assert_eq!(s.used_rows(), 4);
		// Erasing below the cursor gives the rows back.
		s.feed(b"\x1b[2A\x1b[J");
		assert_eq!(s.used_rows(), 2);
		// So does a prompt starting above them.
		s.feed(b"\r\n\r\n\x1b[2A");
		assert_eq!(s.used_rows(), 4);
		s.feed(b"\x1b]133;A\x07$ ");
		assert_eq!(s.used_rows(), 2);
	}

	#[test]
	fn erase_uses_the_cursor_colors() {
		let s = screen(4, 1, "\x1b[44;1m\x1b[2K");
		let pen = s.grid[0].cells()[0].pen();
		assert_eq!((pen.bg, pen.attrs.contains(Attrs::BOLD)), (Color::Indexed(4), true));
	}

	#[test]
	fn insert_and_delete_lines() {
		let mut s = screen(4, 4, "a\r\nb\r\nc\r\nd");
		s.feed(b"\x1b[1;3r\x1b[2;1H\x1b[L");
		assert_eq!(rows(&s), ["a", "", "b", "d"]);
		s.feed(b"\x1b[2;1H\x1b[M");
		assert_eq!(rows(&s), ["a", "b", "", "d"]);
		// Outside the scroll region they do nothing.
		s.feed(b"\x1b[4;1H\x1b[2L\x1b[2M");
		assert_eq!(rows(&s), ["a", "b", "", "d"]);
		// They return the carriage without moving the row.
		s.feed(b"\x1b[2;3H\x1b[L");
		assert_eq!(s.cursor(), Some((1, 0)));
	}

	#[test]
	fn tab_stops_match_kitty() {
		let mut s = screen(20, 2, "\x1b[3g");
		s.feed(b"\x1b[5G\x1bH\x1b[13G\x1bH\x1b[1G");
		s.feed(b"\t");
		assert_eq!(s.cursor(), Some((0, 4)));
		s.feed(b"\t");
		assert_eq!(s.cursor(), Some((0, 12)));
		s.feed(b"\t");
		assert_eq!(s.cursor(), Some((0, 19)), "no stop left, so the last column");
		// DECST8C restores the every-8-columns stops.
		let mut s = screen(20, 2, "\x1b[3g\x1b[?5W\x1b[1G");
		s.feed(b"\t");
		assert_eq!(s.cursor(), Some((0, 8)));
		s.feed(b"\t");
		assert_eq!(s.cursor(), Some((0, 16)));
		// HTS sets a stop at the cursor, TBC 0 clears it.
		let mut s = screen(20, 2, "\x1b[3g\x1b[5G\x1bH\x1b[1G\t");
		assert_eq!(s.cursor(), Some((0, 4)));
		s.feed(b"\x1b[5G\x1b[0g\x1b[1G\t");
		assert_eq!(s.cursor(), Some((0, 19)));
		// CHT and CBT move several stops.
		let s = screen(40, 2, "\x1b[3I\x1b[2Z");
		assert_eq!(s.cursor(), Some((0, 8)));
		// A tab at the right margin wraps instead (xterm discards it).
		let s = screen(4, 2, "aaaX\tbbbb");
		assert_eq!(rows(&s), ["aaaX", "bbbb"]);
		let mut s = screen(4, 2, "");
		s.feed(b"\x1b[?7laaaX\tbbbb");
		assert_eq!(rows(&s), ["aaab", ""], "without autowrap the tab stays put");
		// The cells a tab skipped over are blanked.
		let s = screen(10, 1, "a\tb");
		assert_eq!(text(&s, 0), "a       b");
	}

	#[test]
	fn backspace_matches_kitty() {
		let q = "a".repeat(5);
		let mut s = screen(5, 3, &q);
		s.feed(b"b\x08 \x08");
		assert_eq!(text(&s, 0), q);
		assert_eq!(text(&s, 1), " ");
		assert_eq!(s.cursor(), Some((1, 0)));
		s.feed(b"\x08 \x08");
		assert_eq!(text(&s, 0), format!("{} ", &q[..4]));
		assert_eq!(text(&s, 1), " ");
		// CUB does not move onto the previous line.
		let mut s = screen(5, 3, "");
		s.feed(b"aaaaab\x1b[100D");
		assert_eq!(s.cursor(), Some((1, 0)));
	}

	#[test]
	fn margins_and_origin_mode() {
		let mut s = screen(10, 10, "\x1b[4;6r");
		assert_eq!((s.vt.top, s.vt.bottom), (3, 5));
		assert_eq!(s.cursor(), Some((0, 0)), "DECSTBM homes the cursor");
		s.feed(b"\x1b[1;1H\n");
		assert_eq!(s.cursor(), Some((1, 0)), "outside the margins a LF just moves");
		s.feed(b"\x1b[10;1H\x1bM");
		assert_eq!(s.cursor(), Some((8, 0)), "REV outside the margins");
		// Inside the margins the cursor stops at them.
		s.feed(b"\x1b[6;1H\x1b[B\x1b[B");
		assert_eq!(s.cursor(), Some((5, 0)));
		s.feed(b"\x1b[4;1H\x1b[A");
		assert_eq!(s.cursor(), Some((3, 0)));
		// Origin mode addresses relative to the region and clamps to it.
		let mut s = screen(10, 10, "\x1b[4;6r\x1b[?6h");
		assert_eq!(s.cursor(), Some((3, 0)));
		s.feed(b"\x1b[3;1H");
		assert_eq!(s.cursor(), Some((5, 0)));
		s.feed(b"\x1b[9;1H");
		assert_eq!(s.cursor(), Some((5, 0)), "clamped to the bottom margin");
		s.feed(b"\x1b[6n");
		assert_eq!(s.take_replies(), b"\x1b[3;1R", "CPR is relative in origin mode");
		// Only regions of at least two rows are accepted.
		let s = screen(10, 10, "\x1b[4;4r");
		assert_eq!((s.vt.top, s.vt.bottom), (0, 9));
		let s = screen(10, 10, "\x1b[3;2r");
		assert_eq!((s.vt.top, s.vt.bottom), (0, 9));
		// Scrolling stays inside the region and adds nothing to history.
		let s = screen(6, 5, "\x1b[2;4r\x1b[4;1H\n");
		assert_eq!(s.history_len(), 0);
		assert_eq!(rows(&s), ["", "", "", "", ""]);
	}

	#[test]
	fn scroll_up_bottom_and_huge_counts() {
		let mut s = screen(3, 5, "");
		for i in 0..5 {
			s.feed(format!("{i}").as_bytes());
			if i < 4 {
				s.feed(b"\r\n");
			}
		}
		s.feed(b"\x1b[2147483647S");
		for row in 0..5 {
			assert_eq!(text(&s, row).trim(), "");
		}
		// SU pushes the rows leaving the top of a full-screen region into the
		// scrollback.
		let s = screen(3, 3, "a\r\nb\r\nc\x1b[2S");
		assert_eq!(rows(&s), ["c", "", ""]);
		assert_eq!(s.history_len(), 2);
	}

	#[test]
	fn unscroll_below_a_header_leaves_scrollback_alone() {
		let s = screen(6, 4, "hist\r\nheader\r\na\r\nb\r\nfooter\x1b[2;3r\x1b[1+T");
		assert_eq!(rows(&s), ["header", "", "a", "footer"]);
		assert_eq!(s.history_len(), 1);
	}

	#[test]
	fn unscroll_fills_from_the_scrollback() {
		let mut s = screen(5, 3, "one\r\ntwo\r\nthree\r\nfour\r\nfive");
		let viewport = rows(&s);
		assert_eq!(s.history_len(), 2);
		s.feed(b"\x1b[2+T");
		assert_eq!(s.history_len(), 0);
		assert_eq!(rows(&s), ["one", "two", viewport[0].as_str()]);
		// With an empty scrollback it is a plain reverse scroll.
		let s = screen(5, 3, "a\r\nb\r\nc\x1b[2+T");
		assert_eq!(rows(&s), ["", "", "a"]);
		// The alternate screen has no scrollback to fill from.
		let s = screen(5, 3, "one\r\ntwo\r\nthree\r\nfour\x1b[?1049h\x1b[2+T");
		assert_eq!(s.history_len(), 1);
	}

	#[test]
	fn save_and_restore_cursor_state() {
		let mut s = screen(10, 4, "\x1b[2;3H\x1b[1;4;5m\x1b[?7l\x1b[?5h\x1b(0\x1b7");
		s.feed(b"\x1b[H\x1b[0m\x1b[?7h\x1b[?5l\x1b(B\x1b8X");
		assert_eq!(text(&s, 1), "  X");
		let pen = s.grid[1].cells()[2].pen();
		assert!(pen.attrs.contains(Attrs::BOLD) && pen.underline == Underline::Straight);
		assert!(!s.modes.autowrap, "auto-wrap is part of the savepoint");
		assert!(s.modes.reverse_video);
		// Restoring with nothing saved homes the cursor and clears the modes.
		let s = screen(10, 4, "\x1b[2;3H\x1b[?5h\x1b8");
		assert_eq!(s.cursor(), Some((0, 0)));
		assert!(!s.modes.reverse_video);
		assert!(!s.modes.origin);
	}

	#[test]
	fn soft_reset_keeps_text_and_position() {
		let s = screen(10, 3, "hello\x1b[!p");
		assert_eq!(text(&s, 0), "hello");
		let s = screen(10, 3, "\x1b[1;31m\x1b[3;4H\x1b[!p");
		assert_eq!(s.cursor(), Some((2, 3)));
		assert_eq!(s.cursor.style.pen(), Pen::default());
		let s = screen(10, 3, "abcde\x1b[4h\x1b[!p\x1b[1GX");
		assert_eq!(text(&s, 0), "Xbcde", "insert mode is cleared");
		let mut s = screen(10, 3, "\x1b[?1049h\x1b[!p");
		assert!(s.alt_screen(), "the alternate screen survives a soft reset");
		s.feed(b"\x1b[!p\x1b[?1049l");
		assert!(!s.alt_screen());
		let s = screen(10, 3, "\x1b[3g\x1b[!p\x1b[H\t");
		assert_eq!(s.cursor(), Some((0, 8)), "soft reset restores the tab stops");
	}

	#[test]
	fn full_reset_clears_everything() {
		let s = screen(10, 3, "one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[?1049h\x1b[1;31m\x1bc");
		assert!(!s.alt_screen(), "RIS leaves the alternate screen");
		assert_eq!(rows(&s), ["", "", ""]);
		assert_eq!(s.history_len(), 0, "RIS clears the scrollback");
		assert_eq!(s.cursor(), Some((0, 0)));
		assert_eq!(s.cursor.style.pen(), Pen::default());
		assert!(!s.modes.insert && s.modes.autowrap);
		assert_eq!(
			s.vt.tabs,
			(0..10)
				.map(|col| col % 8 == 0 && col > 0)
				.collect::<Vec<_>>()
		);
	}

	#[test]
	fn alternate_screen_variants() {
		// ?1049 saves and restores the cursor, ?47 does not.
		let s = screen(10, 3, "main\x1b[2;3H\x1b[?1049h\x1b[Halt\x1b[?1049l");
		assert_eq!(rows(&s), ["main", "", ""]);
		assert_eq!(s.cursor(), Some((1, 2)));
		let s = screen(10, 3, "main\x1b[2;3H\x1b[?47h\x1b[Halt\x1b[?47l");
		assert_eq!(s.cursor(), Some((0, 3)), "the cursor is not restored");
		assert_eq!(rows(&s), ["main", "", ""]);
		// Entering the alternate screen homes the cursor and resets its pen.
		let s = screen(10, 3, "\x1b[31m\x1b[2;3H\x1b[?1049h");
		assert_eq!(s.cursor(), Some((0, 0)));
		assert_eq!(s.cursor.style.pen(), Pen::default());
		assert!(s.modes.cursor_blink);
	}

	#[test]
	fn deccolm_clears_the_screen() {
		let s = screen(10, 3, "hello\x1b[?3h");
		assert!(s.modes.columns_132);
		assert_eq!(rows(&s), ["", "", ""]);
		assert_eq!(s.cursor(), Some((0, 0)));
		let s = screen(10, 3, "hello\x1b[?3l");
		assert!(!s.modes.columns_132);
		assert_eq!(text(&s, 0), "hello", "resetting DECCOLM does not erase");
	}

	#[test]
	fn cursor_shape_and_blink() {
		let mut s = screen(10, 3, "\x1b[2 q");
		assert_eq!(s.cursor_shape(), crate::screen::CursorShape::Block);
		assert!(!s.cursor_blink());
		s.feed(b"\x1b[5 q");
		assert_eq!(s.cursor_shape(), crate::screen::CursorShape::Beam);
		assert!(s.cursor_blink());
		s.feed(b"\x1b[?12l");
		assert!(!s.cursor_blink());
		s.feed(b"\x1b[?12h");
		assert!(s.cursor_blink());
		s.feed(b"\x1b[ q");
		assert_eq!(s.cursor_shape(), crate::screen::CursorShape::Block);
		assert!(s.cursor_blink(), "the default parameter is a blinking block");
		// `?12` is not a mode kitty reports.
		s.feed(b"\x1b[?12$p");
		assert_eq!(s.take_replies(), b"\x1b[?12;0$y");
	}

	#[test]
	fn repeat_character() {
		let mut s = screen(10, 2, "a\x1b[b");
		assert_eq!(text(&s, 0), "aa");
		s.feed(b"\x1b[3b");
		assert_eq!(text(&s, 0), "aaaaa");
		s.feed(b"\x1b[2;1H \x1b[3b");
		assert_eq!(text(&s, 1), "    ");
		// Nothing was printed yet, so REP does nothing.
		let s = screen(10, 1, "\x1b[5b");
		assert_eq!(text(&s, 0), "");
	}

	#[test]
	fn decsace_and_deccara() {
		// Rectangle mode.
		let mut s = screen(6, 4, "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx");
		s.feed(b"\x1b[2*x\x1b[2;2;3;4;1$r");
		let bold =
			|row: usize, col: usize| s.grid[row].cells()[col].pen().attrs.contains(Attrs::BOLD);
		assert!(bold(1, 1) && bold(1, 3) && bold(2, 1) && bold(2, 3));
		assert!(!bold(1, 0) && !bold(1, 4) && !bold(0, 1) && !bold(3, 1));
		// Stream mode (the default) walks the corners.
		let mut s = screen(6, 4, "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx");
		s.feed(b"\x1b[2;2;3;4;1$r");
		let bold =
			|row: usize, col: usize| s.grid[row].cells()[col].pen().attrs.contains(Attrs::BOLD);
		assert!(bold(1, 1) && bold(1, 5) && bold(2, 0) && bold(2, 3));
		assert!(!bold(1, 0) && !bold(2, 4) && !bold(0, 1) && !bold(3, 1));
		// Without SGR parameters the whole region is reset.
		let s = screen(3, 2, "\x1b[1mabc\r\ndef\x1b[1;1;2;3$r");
		assert_eq!(s.grid[0].cells()[0].pen(), Pen::default());
		assert_eq!(s.grid[1].cells()[2].pen(), Pen::default());
		// DECSACE 2 selects a rectangle; anything else the stream.
		let s = screen(3, 2, "\x1b[1*x");
		assert!(!s.modes.decsace);
		let s = screen(3, 2, "\x1b[2*x");
		assert!(s.modes.decsace);
	}

	/// The characters rendered in bold after changing a region's attributes.
	fn deccara_bold(input: &[u8]) -> String {
		let mut s = screen(6, 4, "abcdef\r\nghijkl\r\nmnopqr\r\nstuvwx");
		s.feed(input);
		(0..s.rows())
			.flat_map(|row| s.runs(row))
			.filter(|run| run.pen.attrs.contains(Attrs::BOLD))
			.map(|run| run.text)
			.collect()
	}

	#[test]
	fn deccara_defaults_each_corner_to_its_own_edge() {
		assert_eq!(deccara_bold(b"\x1b[;;;;1$r"), "abcdefghijklmnopqrstuvwx");
		assert_eq!(deccara_bold(b"\x1b[;;2;3;1$r"), "abcdefghi");
		assert_eq!(deccara_bold(b"\x1b[2*x\x1b[;;2;3;1$r"), "abcghi");
		assert_eq!(deccara_bold(b"\x1b[2*x\x1b[2;5;;;1$r"), "klqrwx");
	}

	#[test]
	fn deccara_stream_can_end_left_of_its_start_on_a_later_row() {
		assert_eq!(deccara_bold(b"\x1b[1;5;2;2;1$r"), "efgh");
		assert_eq!(deccara_bold(b"\x1b[1;5;3;2;1$r"), "efghijklmn");
		assert_eq!(deccara_bold(b"\x1b[2*x\x1b[1;5;3;2;1$r"), "");
		assert_eq!(deccara_bold(b"\x1b[1;5;1;2;1$r"), "");
		assert_eq!(deccara_bold(b"\x1b[3;1;2;4;1$r"), "");
	}

	#[test]
	fn deccara_origin_mode_uses_both_scroll_margins() {
		assert_eq!(deccara_bold(b"\x1b[2;3r\x1b[?6h\x1b[;;;;1$r"), "ghijklmnopqr");
		assert_eq!(deccara_bold(b"\x1b[2;3r\x1b[?6h\x1b[1;5;10;2;1$r"), "klmn");
		assert_eq!(deccara_bold(b"\x1b[2;3r\x1b[?6h\x1b[2*x\x1b[2;;10;2;1$r"), "mn");
		assert_eq!(deccara_bold(b"\x1b[2;3r\x1b[1;5;4;2;1$r"), "efghijklmnopqrst");
	}

	#[test]
	fn xtsave_xtrestore() {
		let mut s = screen(10, 3, "");
		s.feed(b"\x1b[?1h\x1b[?7l\x1b[?2004h\x1b[?25l\x1b[?1000h");
		s.feed(b"\x1b[?s");
		s.feed(b"\x1b[?1l\x1b[?7h\x1b[?2004l\x1b[?25h\x1b[?1000l");
		s.feed(b"\x1b[?r");
		assert!(s.app_cursor() && s.bracketed_paste());
		assert!(!s.modes.autowrap && !s.modes.show_cursor);
		assert_eq!(s.mouse_tracking(), crate::mouse::MouseTracking::Normal);
		// A single mode can be saved and restored.
		s.feed(b"\x1b[?25s\x1b[?25h\x1b[?25r");
		assert!(!s.modes.show_cursor);
		// Mode 3 (DECCOLM) has side effects and is not in kitty's list.
		let mut s = screen(10, 3, "hello\x1b[?3s");
		assert!(!s.modes.columns_132, "XTSAVE ?3 saves nothing");
		s.feed(b"\x1b[?3h\x1b[?3r");
		assert!(s.modes.columns_132, "XTRESTORE ?3 restores nothing");
	}

	#[test]
	fn decaln_and_dectcem() {
		let mut s = screen(3, 2, "\x1b#8");
		assert_eq!(rows(&s), ["EEE", "EEE"]);
		assert_eq!(s.cursor(), Some((0, 0)));
		s.feed(b"\x1b[?25l");
		assert_eq!(s.cursor(), None);
	}

	#[test]
	fn sgr_via_csi() {
		let mut s = screen(4, 1, "\x1b[1;5;37;42ma");
		let pen = s.grid[0].cells()[0].pen();
		assert_eq!(pen.fg, Color::Indexed(7));
		assert_eq!(pen.bg, Color::Indexed(2));
		assert!(pen.attrs.contains(Attrs::BOLD) && pen.attrs.contains(Attrs::BLINK));
		// 221/222 reset bold and dim independently.
		s.feed(b"\x1b[2m\x1b[222mb");
		assert!(!s.grid[0].cells()[1].pen().attrs.contains(Attrs::DIM));
		assert!(s.grid[0].cells()[1].pen().attrs.contains(Attrs::BOLD));
		s.feed(b"\x1b[221mc");
		assert!(!s.grid[0].cells()[2].pen().attrs.contains(Attrs::BOLD));
		// Colons group sub-parameters, semicolons do not.
		let s = screen(8, 1, "\x1b[38:2::1:2:3m\x1b[48;5;17mx");
		let pen = s.grid[0].cells()[0].pen();
		assert_eq!((pen.fg, pen.bg), (Color::Rgb(Rgb8::new(1, 2, 3)), Color::Indexed(17)));
	}

	#[test]
	fn modify_other_keys_set_reset_and_query() {
		let mut s = screen(10, 3, "\x1b[>4;2m");
		assert_eq!(s.modify_other_keys(), 2);
		// The level is the terminal's, so it survives the alternate screen.
		s.feed(b"\x1b[?1049h");
		assert_eq!(s.modify_other_keys(), 2);
		s.feed(b"\x1b[?4m");
		assert_eq!(s.take_replies(), b"\x1b[>4;2m");
		s.feed(b"\x1b[>4;1m");
		assert_eq!(s.modify_other_keys(), 1);
		// Other resources leave it alone; a missing value resets it.
		s.feed(b"\x1b[>1;2m");
		assert_eq!(s.modify_other_keys(), 1);
		s.feed(b"\x1b[>4m");
		assert_eq!(s.modify_other_keys(), 0);
		s.feed(b"\x1b[>4;9m");
		assert_eq!(s.modify_other_keys(), 2);
		s.feed(b"\x1b[>4n");
		assert_eq!(s.modify_other_keys(), 0);
		s.feed(b"\x1b[>4;2m\x1bc");
		assert_eq!(s.modify_other_keys(), 0, "RIS resets it");
	}

	#[test]
	fn decsace_reported_by_decrqss() {
		let mut s = screen(10, 3, "\x1b[2*x\x1bP$q*x\x1b\\");
		assert_eq!(s.take_replies(), b"\x1bP1$r1*x\x1b\\");
	}
}

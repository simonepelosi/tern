//! ANSI and DEC private modes.

use super::{CursorShape, Screen};
use crate::{
	graphics::CellSize,
	mouse::{MouseEncoding, MouseTracking},
};

impl Screen {
	/// Which mouse events the program wants reported (?1000/?1002/?1003).
	pub(crate) const fn mouse_tracking(&self) -> MouseTracking {
		self.modes.mouse_tracking
	}

	/// How mouse events are encoded (?1005/?1006/?1015/?1016).
	pub(crate) const fn mouse_encoding(&self) -> MouseEncoding {
		self.modes.mouse_encoding
	}

	/// Whether the program wants mouse events at all; while it does, the
	/// embedder sends mouse input to [`crate::Terminal`] instead of selecting
	/// (kitty lets shift override this).
	#[must_use]
	pub const fn mouse_reporting(&self) -> bool {
		!self.modes.local_navigation && !matches!(self.modes.mouse_tracking, MouseTracking::Off)
	}

	/// Whether a Windows `ConPTY` runs between the program and this screen:
	/// it asked for win32-input-mode (?9001), as a `ConPTY` does when it
	/// starts, or this screen hosts a local Windows pseudoconsole directly.
	/// It keeps a screen of its own and draws from that, at absolute rows,
	/// so rows this screen adds or takes away put text elsewhere.
	#[must_use]
	pub const fn behind_conpty(&self) -> bool {
		self.modes.win32_input
	}

	/// Marks this screen as hosted behind a local Windows `ConPTY` even if the
	/// inbox pseudoconsole fell back without emitting `?9001h`.
	#[cfg(windows)]
	pub(crate) const fn set_behind_conpty(&mut self) {
		self.modes.win32_input = true;
	}

	/// Whether focus changes are reported (?1004).
	#[must_use]
	pub const fn focus_events(&self) -> bool {
		self.modes.focus_events
	}

	/// The kitty keyboard protocol flags in force on the active screen.
	#[must_use]
	pub fn key_flags(&self) -> u8 {
		self.vt.key_flags[usize::from(self.alt_screen())].current()
	}

	/// The xterm modifyOtherKeys level (`CSI > 4 ; Pv m`): 0, 1 or 2.
	#[must_use]
	pub const fn modify_other_keys(&self) -> u8 {
		self.modes.modify_other_keys
	}

	/// Whether pastes are announced as MIME lists (?5522).
	#[must_use]
	pub const fn paste_events(&self) -> bool {
		self.modes.paste_events
	}

	/// Whether size changes are reported in band (?2048).
	#[must_use]
	pub const fn inband_resize(&self) -> bool {
		self.modes.inband_resize
	}

	/// Whether color scheme changes are reported (?2031).
	#[must_use]
	pub const fn color_scheme_reports(&self) -> bool {
		self.modes.color_scheme
	}

	/// Whether window visibility changes are reported (?2033).
	#[must_use]
	pub const fn visibility_reports(&self) -> bool {
		self.modes.visibility
	}

	/// Whether the whole screen is in reverse video (DECSCNM).
	#[must_use]
	pub const fn reverse_video(&self) -> bool {
		self.modes.reverse_video
	}

	/// The cursor shape (DECSCUSR).
	#[must_use]
	pub const fn cursor_shape(&self) -> CursorShape {
		self.look.cursor_shape
	}

	/// Whether the program chose [`Self::cursor_shape`] (DECSCUSR 1–6);
	/// otherwise hosts show their own default, as DECSCUSR 0 and resets ask.
	#[must_use]
	pub const fn cursor_shape_set(&self) -> bool {
		self.look.cursor_shape_set
	}

	/// Whether the cursor blinks (DECSCUSR, ?12).
	#[must_use]
	pub const fn cursor_blink(&self) -> bool {
		self.modes.cursor_blink
	}

	/// The cell size in pixels, used by size reports and graphics.
	#[must_use]
	pub const fn cell_size(&self) -> CellSize {
		self.cell_px
	}

	/// The text area's size in pixels, `(width, height)`: the grid times the
	/// cell size. The pty's window size, `CSI 14 t` and the ?2048 report all
	/// give this one.
	#[must_use]
	pub const fn text_area_px(&self) -> (u32, u32) {
		(
			self.cell_px.width.saturating_mul(self.cols as u32),
			self.cell_px.height.saturating_mul(self.rows as u32),
		)
	}

	/// Sets the cell size in pixels (the renderer's font metrics).
	///
	/// The graphics placements are laid out in cells, so a change relayouts
	/// them; a renderer reads them again with [`Screen::layers`].
	pub fn set_cell_size(&mut self, size: CellSize) {
		self.cell_px = size;
		self.graphics_rescale(size);
	}

	/// Whether ctrl+c/ctrl+z reach the program as keys instead of signals
	/// (?19997).
	#[must_use]
	pub const fn termios_signals(&self) -> bool {
		self.modes.termios_signals
	}

	/// Whether the window is visible, as the embedder last reported it (?2033
	/// / DSR `? 998 n`). Unknown counts as visible, as in kitty.
	#[must_use]
	pub const fn visibility(&self) -> bool {
		!matches!(self.host.visibility, super::Visibility::Hidden)
	}

	/// Enables or disables local-navigation mode on a frozen/hibernated mirror:
	/// suppresses focus, visibility, in-band resize and mouse reporting, and
	/// lets the view scroll locally without sending input to the program.
	pub const fn set_local_navigation(&mut self, on: bool) {
		self.modes.local_navigation = on;
		if on {
			self.modes.focus_events = false;
			self.modes.visibility = false;
			self.modes.inband_resize = false;
		}
	}

	/// Whether local-navigation mode is active on this screen.
	#[must_use]
	pub const fn local_navigation(&self) -> bool {
		self.modes.local_navigation
	}

	/// Records a visibility change (`Terminal::set_visible`); the report goes
	/// out only while ?2033 is on. Hidden, the
	/// screen's surface frames are acknowledged as they apply, as no host
	/// draws them; hiding acknowledges those applied but not drawn yet.
	pub(crate) fn set_visibility(&mut self, visible: bool) {
		let next = if visible {
			super::Visibility::Visible
		} else {
			super::Visibility::Hidden
		};
		if self.host.visibility == next {
			return;
		}
		if !visible && self.visibility() {
			self.acknowledge_applied();
		}
		self.host.visibility = next;
		if self.modes.visibility {
			self.report_visibility();
		}
	}

	/// The in-band resize report for the current size, or nothing while
	/// ?2048 is off: `CSI 48 ; rows ; cols ;
	/// height ; width t`, the last two the text area in pixels.
	#[must_use]
	pub fn inband_resize_report(&self) -> Vec<u8> {
		if !self.modes.inband_resize {
			return Vec::new();
		}
		let (width, height) = self.text_area_px();
		format!("\x1b[48;{};{};{height};{width}t", self.rows, self.cols).into_bytes()
	}

	/// Appends the in-band resize report to the pending replies (the embedder
	/// calls this from `Terminal::resize`).
	pub(crate) fn send_inband_resize(&mut self) {
		let report = self.inband_resize_report();
		self.replies.extend_from_slice(&report);
	}

	/// DECSET / DECRST for one private mode.
	pub(super) fn set_private_mode(&mut self, mode: u32, on: bool) {
		match mode {
			1 => self.modes.app_cursor = on,
			3 => {
				self.modes.columns_132 = on;
				if on {
					// Setting DECCOLM erases the screen and homes the cursor.
					self.erase_display(2, false);
					self.cursor_position(1, 1);
				}
			},
			5 => self.modes.reverse_video = on,
			6 => {
				self.modes.origin = on;
				// `vttest` requires DECOM to home the cursor.
				self.cursor_position(1, 1);
			},
			7 => self.modes.autowrap = on,
			8 => self.modes.auto_repeat = on,
			12 => self.modes.cursor_blink = on,
			25 => self.modes.show_cursor = on,
			47 | 1047 => {
				if on != self.alt_screen() {
					self.toggle_alt(false);
				}
			},
			1048 if on => self.save_cursor(),
			1048 => self.restore_cursor(),
			1049 => {
				if on != self.alt_screen() {
					self.toggle_alt(true);
				}
			},
			1000 => {
				self.modes.mouse_tracking = if on {
					MouseTracking::Normal
				} else {
					MouseTracking::Off
				};
			},
			1002 => {
				self.modes.mouse_tracking = if on {
					MouseTracking::Button
				} else {
					MouseTracking::Off
				};
			},
			1003 => {
				self.modes.mouse_tracking = if on {
					MouseTracking::Any
				} else {
					MouseTracking::Off
				};
			},
			1004 => self.modes.focus_events = on,
			1005 => {
				self.modes.mouse_encoding = if on {
					MouseEncoding::Utf8
				} else {
					MouseEncoding::Legacy
				};
			},
			1006 => {
				self.modes.mouse_encoding = if on {
					MouseEncoding::Sgr
				} else {
					MouseEncoding::Legacy
				};
			},
			1015 => {
				self.modes.mouse_encoding = if on {
					MouseEncoding::Urxvt
				} else {
					MouseEncoding::Legacy
				};
			},
			1016 => {
				self.modes.mouse_encoding = if on {
					MouseEncoding::SgrPixel
				} else {
					MouseEncoding::Legacy
				};
			},
			2004 => self.modes.bracketed_paste = on,
			2026 => self.set_synchronized(on),
			2031 => self.modes.color_scheme = on,
			2033 => {
				self.modes.visibility = on;
				if on {
					self.report_visibility();
				}
			},
			2048 => {
				self.modes.inband_resize = on;
				if on {
					self.send_inband_resize();
				}
			},
			5522 => self.modes.paste_events = on,
			// Keys still go as VT, which a `ConPTY` takes too.
			9001 => self.modes.win32_input = on,
			19997 => self.modes.termios_signals = on,
			// DECSCLM (?4), DECNRCM (?42) and application escape mode
			// (?7727) are ignored, as in kitty.
			_ => {},
		}
	}

	/// SM / RM for one ANSI mode: only IRM (4) and LNM (20) are known.
	pub(super) const fn set_ansi_mode(&mut self, mode: u32, on: bool) {
		match mode {
			4 => self.modes.insert = on,
			20 => self.modes.newline = on,
			_ => {},
		}
	}

	/// XTSAVE (`CSI ? Ps s`): saves one side-effect-free mode; modes kitty
	/// does not list are left alone.
	pub(super) const fn save_mode(&mut self, mode: u32) {
		self.copy_mode(mode, false);
	}

	/// XTRESTORE (`CSI ? Ps r`): restores one saved mode.
	pub(super) const fn restore_mode(&mut self, mode: u32) {
		self.copy_mode(mode, true);
	}

	/// The mode-by-mode half of XTSAVE/XTRESTORE. Only the private modes of
	/// kitty's list are known: `?1016` (SGR-pixel mouse) is missing from the
	/// list and is therefore not saved.
	const fn copy_mode(&mut self, mode: u32, to_modes: bool) {
		macro_rules! copy {
			($field:ident) => {
				if to_modes {
					self.modes.$field = self.vt.saved_modes.$field;
				} else {
					self.vt.saved_modes.$field = self.modes.$field;
				}
			};
		}
		match mode {
			1 => copy!(app_cursor),
			5 => copy!(reverse_video),
			7 => copy!(autowrap),
			8 => copy!(auto_repeat),
			25 => copy!(show_cursor),
			1000 | 1002 | 1003 => copy!(mouse_tracking),
			1004 => copy!(focus_events),
			1005 | 1006 | 1015 => copy!(mouse_encoding),
			2004 => copy!(bracketed_paste),
			2031 => copy!(color_scheme),
			2033 => copy!(visibility),
			2048 => copy!(inband_resize),
			5522 => copy!(paste_events),
			_ => {},
		}
	}

	/// The no-parameter XTSAVE (`CSI ? s`): every side-effect-free mode.
	pub(super) const fn save_modes(&mut self) {
		self.vt.saved_modes = self.modes.saved();
	}

	/// The no-parameter XTRESTORE (`CSI ? r`): every mode the no-parameter
	/// XTSAVE saved.
	pub(super) const fn restore_modes(&mut self) {
		let saved = self.vt.saved_modes;
		self.modes.apply_saved(&saved);
	}
}

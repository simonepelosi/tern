//! The scrollback, the viewport into it, and navigation by prompts, marks and
//! command outputs.
//!
//! Rows are addressed two ways here. *Absolute* lines (`pushed + row -
//! offset`) never change while a line is kept, so a selection stays on its
//! text while output scrolls it into history. *Range rows* — grid rows
//! `0..rows` and history rows `-1` (the newest history line) down to
//! `-history_len` — are how the navigation commands look at the screen.
//!
//! Lines dropped from the scrollback are appended to the *pager history* as
//! ANSI text, which the scrollback pager
//! (`kitty +kitten show_scrollback`) reads: `scrollback_pager_history_size`
//! bytes of formatted lines, kept even though interactive scrolling cannot
//! reach them.

use stencil_color::Rgb8;
#[cfg(native)]
use stencil_thread::Wake;

use super::{
	Screen,
	selection::{Point, Selection, SelectionMode},
};
use crate::cell::{Attrs, Color, Line, Pen, Prompt, Style, Underline, Width};

/// Which command output a navigation command or the embedder wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandOutput {
	/// The output of the last command that ran, searched upwards from the
	/// cursor.
	LastRun,
	/// The first command output on screen, searched downwards from the top.
	FirstOnScreen,
	/// The output of the command last visited with
	/// [`Screen::scroll_to_prompt`] or [`Screen::set_last_visited_prompt`].
	LastVisited,
	/// The last command output that had any text.
	LastNonEmpty,
}

/// A command's output: the range rows it covers.
#[derive(Clone, Copy, Debug)]
struct OutputOffset {
	/// First range row of the output.
	start:     i64,
	/// Rows of output.
	num_lines: usize,
}

/// The prompt the user last visited: where the
/// viewport was and which of its rows was under the pointer. The target of
/// [`Screen::scroll_to_prompt`] with `0`, and the anchor of
/// [`CommandOutput::LastVisited`].
#[derive(Clone, Copy, Debug)]
pub(super) struct LastVisitedPrompt {
	/// Scroll offset the prompt was visited at.
	offset: usize,
	/// Visible row it was on.
	row:    usize,
}

impl Screen {
	/// Lines in the scrollback.
	#[must_use]
	pub fn history_len(&self) -> usize {
		self.scroll.history.len()
			+ self
				.scroll
				.deferred_history
				.as_ref()
				.map_or(0, |d| d.history.len())
	}

	/// Command blocks the scrollback and the screen hold: the lines the
	/// shell marked as a prompt's start (`OSC 133;A`, shell integration).
	/// Zero without shell integration.
	#[must_use]
	pub fn prompt_starts(&self) -> usize {
		let deferred = self
			.scroll
			.deferred_history
			.as_ref()
			.map_or(0, |d| d.history.prompt_starts());
		let grid = self
			.grid
			.iter()
			.take(self.rows)
			.filter(|line| line.prompt == Prompt::Start)
			.count();
		deferred + self.scroll.history.prompt_starts() + grid
	}

	/// Bytes the scrollback holds in memory, about: its compressed pages,
	/// the recent lines kept as they are and the pages being read. A pass
	/// over its pages that unpacks none.
	#[must_use]
	pub fn history_bytes(&self) -> usize {
		self.scroll.history.footprint()
			+ self
				.scroll
				.deferred_history
				.as_ref()
				.map_or(0, |d| d.history.footprint())
	}

	/// Lines that ever entered the scrollback, the ones its cap dropped
	/// since included (a resize rewrapping it moves the count with its
	/// length). A scrolled-back viewport kept on its text moves as far back
	/// as this grows, also once [`Screen::history_len`] stays at the cap.
	#[must_use]
	pub const fn lines_pushed(&self) -> u64 {
		self.scroll.pushed
	}

	/// Collects any finished background scrollback pack jobs without blocking,
	/// freeing uncollected `Done` buffers and the rows kept for the next
	/// synchronized update once streaming pauses. Jobs still running wake
	/// `wake` when they are over, to be collected by another call.
	pub(crate) fn poll_history(&mut self, #[cfg(native)] wake: &Wake) {
		self.vt.frozen_pool = Vec::new();
		self.scroll.history.poll_ready(
			#[cfg(native)]
			wake,
		);
	}

	/// Whether the scrollback has nothing left for [`Screen::poll_history`].
	#[cfg(all(test, unix))]
	pub(crate) const fn history_collected(&self) -> bool {
		self.scroll.history.is_collected()
	}

	/// Waits on the scrollback packers, including evicted pages, and collects
	/// pending page results in isolated benchmarks.
	#[cfg(feature = "bench")]
	pub(crate) fn settle_history(&mut self) {
		super::packer::settle();
		self.scroll.history.drain_pending();
	}

	#[cfg(feature = "bench")]
	pub(crate) fn mem_stats(&self) -> crate::bench::MemStats {
		let grid_bytes: usize = self
			.grid
			.iter()
			.map(|l| size_of::<Line>() + l.heap_bytes())
			.sum();
		let scrollback = self.scroll.history.mem_stats();
		let links = self.vt.links.mem_stats();
		crate::bench::MemStats {
			screen_size: size_of::<Self>(),
			line_size: size_of::<Line>(),
			cell_size: size_of::<crate::cell::Cell>(),
			grid_bytes,
			history_bytes: self.history_bytes(),
			lines_pushed: self.lines_pushed(),
			scrollback,
			links,
		}
	}

	/// How many lines the viewport is scrolled back into history (0 = live).
	#[must_use]
	pub const fn display_offset(&self) -> usize {
		self.scroll.offset
	}

	/// Scrolls the viewport `delta` lines back into history (negative:
	/// towards the live screen), clamped. No-op on the alternate screen.
	pub fn scroll_display(&mut self, delta: i32) {
		if self.alt_screen() {
			return;
		}
		let offset = self.scroll.offset as i64 + i64::from(delta);
		self.set_offset(offset.clamp(0, self.history_len() as i64) as usize);
	}

	/// Scrolls the viewport to `offset` lines back (clamped), packing the
	/// scrollback pages that earlier views left unpacked.
	pub(super) fn set_offset(&mut self, offset: usize) {
		if !self.alt_screen() {
			if self.scroll.deferred_history.is_some() && offset + self.rows > self.scroll.history.len()
			{
				self.settle_reflow();
			}
			self.scroll.offset = offset.min(self.history_len());
			self.scroll.history.trim_open();
		}
	}

	/// Whether visible row `row`'s text continues on the next row (it
	/// autowrapped rather than ending in a newline), so readers of the
	/// screen's text (link detection) can join the rows.
	#[must_use]
	pub fn wrapped(&self, row: u16) -> bool {
		self.wrapped_at_range(self.range_row(usize::from(row)))
	}

	/// Whether range row `row` continues on the next row, including in
	/// scrollback.
	#[must_use]
	pub fn wrapped_at_range(&self, row: i64) -> bool {
		(row >= 0 || !self.alt_screen()) && self.line_at_range(row).is_some_and(|line| line.wrapped)
	}

	/// The viewport-relative line, including the rows below it while
	/// scrolled back (a pixel-scrolled view draws a partial extra row).
	pub(super) fn visible_line(&self, row: usize) -> Option<&Line> {
		if row < self.scroll.offset {
			self
				.scroll
				.history
				.get(self.scroll.history.len() - self.scroll.offset + row)
		} else {
			self.grid.get(row - self.scroll.offset)
		}
	}

	/// Absolute line number of visible row `row`.
	pub(super) const fn abs_row(&self, row: usize) -> u64 {
		self.scroll.pushed + row as u64 - self.scroll.offset as u64
	}

	/// The line with absolute number `abs`, if still kept.
	pub(super) fn line_at_abs(&self, abs: u64) -> Option<&Line> {
		let first = self.scroll.pushed - self.scroll.history.len() as u64;
		let index = usize::try_from(abs.checked_sub(first)?).ok()?;
		if index < self.scroll.history.len() {
			self.scroll.history.get(index)
		} else {
			self.grid.get(index - self.scroll.history.len())
		}
	}

	/// The line at range row `row`: grid rows count from the top of
	/// the grid, `-1` is the newest history line.
	pub(super) fn line_at_range(&self, row: i64) -> Option<&Line> {
		if row < 0 {
			let index = self
				.scroll
				.history
				.len()
				.checked_sub(row.unsigned_abs() as usize)?;
			self.scroll.history.get(index)
		} else {
			self.grid.get(usize::try_from(row).ok()?)
		}
	}

	/// The absolute line number of the range row `row`.
	pub(super) const fn abs_of_range(&self, row: i64) -> u64 {
		self.scroll.pushed.wrapping_add_signed(row)
	}

	/// The range row of visible row `row`.
	pub(super) const fn range_row(&self, row: usize) -> i64 {
		row as i64 - self.scroll.offset as i64
	}

	/// Appends a line to the scrollback, trimming its trailing default blanks
	/// (never the spacer of a wide character ending the row, which would
	/// leave half a character) and keeping a scrolled-back viewport on the
	/// same text. The line leaving the buffer goes to the pager history. A
	/// surface anchor row is kept (with no cells); evicting one drops its
	/// surface. A prompt bar goes with its row. The cells keep their buffer:
	/// once packed, the packer hands it back for a row scrolling in
	/// (`screen/packer.rs`).
	pub(super) fn push_history(&mut self, mut line: Line) {
		line.truncate(line.content_len());
		let anchor = line.surface;
		self.bar_line_pushed(self.scroll.pushed, &line);
		self.scroll.history.push_back(line);
		self.scroll.pushed += 1;
		self.scroll.cleared = false;
		if let Some(key) = anchor {
			self
				.tsp
				.anchors
				.push_back((self.scroll.pushed.wrapping_sub(1), key));
		}
		// Folded lines count as if they were shown.
		if self.history_len() + self.shell.elided.folded() > self.scroll.history_cap {
			// Only the pager history needs the evicted line itself.
			let anchor = if self.config.scrollback_pager_history_size == 0 {
				if let Some(deferred) = &mut self.scroll.deferred_history {
					let anchor = deferred.history.drop_front();
					if deferred.history.is_empty() {
						self.scroll.deferred_history = None;
					}
					anchor
				} else {
					self.scroll.history.drop_front()
				}
			} else {
				let evicted = if let Some(deferred) = &mut self.scroll.deferred_history {
					let evicted = deferred.history.pop_front();
					if deferred.history.is_empty() {
						self.scroll.deferred_history = None;
					}
					evicted
				} else {
					self.scroll.history.pop_front()
				};
				evicted.and_then(|evicted| {
					self.pager_push(&evicted);
					evicted.surface
				})
			};
			if let Some(key) = anchor {
				self.surface_evicted(key);
			}
			self.bar_index_trim();
			self.elide_trim();
		}
		if self.scroll.offset > 0 {
			self.scroll.offset = (self.scroll.offset + 1).min(self.scroll.history.len());
		}
		self.forget_evicted_selection();
		self.elide_pushed();
	}

	/// Keeps at most `lines` lines of scrollback from now on (at least the
	/// screen's height): a lower cap drops the oldest lines at once,
	/// with the surfaces they anchored, and gives back their storage. An
	/// outline ([`Screen::outline`]) keeps none past that height.
	pub fn set_scrollback_lines(&mut self, lines: usize) {
		let lines = if self.outlined { 0 } else { lines };
		self.config.scrollback_lines = lines;
		self.scroll.history_cap = lines.max(self.rows);
		if self.history_len() + self.shell.elided.folded() <= self.scroll.history_cap {
			return;
		}
		let _span = tracing::debug_span!(
			"scrollback_trim",
			from = self.scroll.history.len(),
			to = self.scroll.history_cap
		)
		.entered();
		self.trim_history();
		self.scroll.offset = self.scroll.offset.min(self.scroll.history.len());
		self.scroll.last_visited_prompt = None;
		self.forget_evicted_selection();
		self.touch();
	}

	/// Drops the oldest lines past `history_cap` at once, with the surfaces
	/// they anchored and their bars, giving back their storage: what a lower
	/// cap, a restore prepending history or a resize rewrapping it narrower
	/// leave over the cap. Unlike a line scrolling off, they skip the pager
	/// history.
	pub(super) fn trim_history(&mut self) {
		// Folded lines count as if they were shown.
		if self.history_len() + self.shell.elided.folded() > self.scroll.history_cap {
			while self.history_len() > 0
				&& self.history_len() + self.shell.elided.folded() > self.scroll.history_cap
			{
				if let Some(deferred) = &mut self.scroll.deferred_history {
					let (evicted, empty) = (deferred.history.drop_front(), deferred.history.is_empty());
					if empty {
						self.scroll.deferred_history = None;
					}
					if let Some(key) = evicted {
						self.surface_evicted(key);
					}
				} else if let Some(key) = self.scroll.history.drop_front() {
					self.surface_evicted(key);
				}
				self.elide_trim();
			}
			self.scroll.history.shrink_to_fit();
		}
		self.bar_index_trim();
	}

	/// Clears the scrollback and the pager history (CSI 3 J), keeping the
	/// absolute line numbering so a selection's lines stay comparable. The
	/// storage they took is given back.
	pub(super) fn clear_history(&mut self) {
		self.scroll.history.clear();
		self.scroll.deferred_history = None;
		self.surface_history_cleared();
		self.bar_history_cleared();
		self.shell.elided.clear();
		self.scroll.pager = Vec::new();
		self.scroll.offset = 0;
		self.scroll.last_visited_prompt = None;
		self.forget_evicted_selection();
	}

	/// Moves the newest scrollback line into the top of the grid, padded back
	/// to the grid's width (the scrollback trims trailing blanks), shifting
	/// the rest down and dropping the last row. Returns false when the
	/// scrollback is empty.
	pub(super) fn pull_down_from_history(&mut self) -> bool {
		// `pop_history` keeps every remaining line's absolute number and the
		// viewport on its text.
		let Some(mut line) = self.pop_history() else {
			return false;
		};
		line.fit(self.cols);
		self.grid.pop_back();
		self.grid.push_front(line);
		// Only the old last row (one past the new grid) was lost.
		self
			.selection
			.scroll(self.scroll.pushed + self.rows as u64..u64::MAX, -1);
		true
	}

	/// The lines dropped from the scrollback, as ANSI text for the pager.
	/// Each line ends in `\r\n`, or only `\r` when it continues on the next
	/// one; the first character may be missing when the byte budget cut a
	/// character in half.
	#[must_use]
	pub fn pager_history(&self) -> String {
		let start = utf8_start(&self.scroll.pager);
		String::from_utf8_lossy(&self.scroll.pager[start..]).into_owned()
	}

	/// Appends bytes to the pager history, keeping its last
	/// `scrollback_pager_history_size` bytes.
	fn pager_write(&mut self, bytes: &[u8]) {
		let max = self.config.scrollback_pager_history_size;
		if max == 0 || bytes.len() > max {
			return;
		}
		self.scroll.pager.extend_from_slice(bytes);
		if self.scroll.pager.len() > max {
			let excess = self.scroll.pager.len() - max;
			self.scroll.pager.drain(..excess);
		}
	}

	/// Appends one line to the pager history.
	fn pager_push(&mut self, line: &Line) {
		if self.config.scrollback_pager_history_size == 0 {
			return;
		}
		let mut text = String::with_capacity(line.cells().len() + 16);
		self.line_as_ansi(line, &mut text);
		let mut body = Vec::with_capacity(text.len() + 3);
		body.extend_from_slice(b"\x1b[m");
		body.extend_from_slice(text.as_bytes());
		body.push(b'\r');
		if !line.wrapped {
			body.push(b'\n');
		}
		self.pager_write(&body);
	}

	/// Rewraps the pager history to `cols` columns: a line that no longer fits
	/// is broken with a carriage return, so the pager shows the text at the
	/// window's width.
	pub(super) fn rewrap_pager(&mut self, cols: usize) {
		if self.config.scrollback_pager_history_size == 0
			|| self.scroll.pager.is_empty()
			|| self.scroll.pager_cols == cols
		{
			return;
		}
		let text = String::from_utf8_lossy(&self.scroll.pager).into_owned();
		let mut out: Vec<u8> = Vec::with_capacity(text.len() + text.len() / cols.max(1) + 1);
		let mut buffer = [0u8; char::MAX_LEN_UTF8];
		let mut count: i32 = 0;
		let mut chars = text.chars().peekable();
		while let Some(ch) = chars.next() {
			if ch == '\u{1b}' {
				// An escape sequence takes no columns; copy it whole.
				out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
				copy_escape_sequence(&mut chars, &mut out);
				continue;
			}
			if ch == '\r' {
				continue;
			}
			let width = if ch == '\n' {
				1
			} else {
				i32::from(crate::width::char_width(ch))
			};
			if count + width > cols as i32 {
				out.push(b'\r');
				count = 0;
			}
			count += width;
			out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
			if ch == '\n' {
				count = 0;
			}
		}
		let max = self.config.scrollback_pager_history_size;
		if out.len() > max {
			out.drain(..out.len() - max);
		}
		self.scroll.pager = out;
		self.scroll.pager_cols = cols;
	}

	/// The line's text with SGR and OSC 8 escape codes: the prompt mark, then
	/// for every cell the hyperlink and pen changes. kitty emits the attributes
	/// that changed since the previous cell; this resets and re-emits the whole
	/// pen, which renders the same. An erased cell reads as a space (kitty
	/// writes a NUL byte).
	fn line_as_ansi(&self, line: &Line, out: &mut String) {
		match line.prompt {
			Prompt::Start => out.push_str("\x1b]133;A\x1b\\"),
			Prompt::Secondary => out.push_str("\x1b]133;A;k=s\x1b\\"),
			Prompt::Output => out.push_str("\x1b]133;C\x1b\\"),
			Prompt::None => {},
		}
		let cells = line.cells();
		let mut limit = cells.len();
		while limit > 0 {
			let cell = cells[limit - 1];
			if cell.width() == Width::Spacer || (cell.ch() == '\0' && !cell.has_extra()) {
				limit -= 1;
			} else {
				break;
			}
		}
		let mut style = Style::DEFAULT;
		let mut link = 0;
		for (col, &cell) in cells[..limit].iter().enumerate() {
			if cell.link() != link {
				link = cell.link();
				if link == 0 {
					out.push_str("\x1b]8;;\x1b\\");
				} else if let Some(url) = self.hyperlink(link) {
					out.push_str("\x1b]8;id=");
					out.push_str(link.format_into(&mut std::fmt::NumBuffer::new()));
					out.push(';');
					out.push_str(url);
					out.push_str("\x1b\\");
				}
			}
			if cell.style() != style {
				style = cell.style();
				write_sgr(&style.pen(), out);
			}
			line.push_text(col, out);
		}
		if link != 0 {
			out.push_str("\x1b]8;;\x1b\\");
		}
	}

	/// The active screen's plain text, oldest line first: the scrollback and
	/// the grid (only the grid on the alternate screen, which has none).
	/// Wrapped rows join into their logical line, each line ends in a
	/// newline and trailing whitespace is stripped (the scrollback pager's text
	/// without formatting). A lens block reads as its
	/// output's text.
	#[must_use]
	pub fn scrollback_text(&self) -> String {
		let oldest = if self.alt_screen() {
			0
		} else {
			-(self.scroll.history.len() as i64)
		};
		let start = Point { line: self.abs_of_range(oldest), col: 0 };
		let end = Point { line: self.abs_of_range(self.rows as i64 - 1), col: self.cols };
		let all =
			Selection { start, end, anchor: start, mode: SelectionMode::Line, rectangle: false };
		let mut text = self.text_for_range(all, true, true).concat();
		if !text.is_empty() && !text.ends_with('\n') {
			text.push('\n');
		}
		text
	}

	/// Jumps the viewport `delta` prompts: backwards for a negative `delta`,
	/// forwards for a positive one, and to the last visited prompt for 0.
	/// Returns whether the view moved.
	pub fn scroll_to_prompt(&mut self, delta: i32) -> bool {
		if self.alt_screen() {
			return false;
		}
		let old = self.scroll.offset;
		if delta == 0 {
			let Some(last) = self.scroll.last_visited_prompt else {
				return false;
			};
			self.set_offset(last.offset);
		} else {
			let step: i64 = if delta < 0 { -1 } else { 1 };
			let mut remaining = u64::from(delta.unsigned_abs());
			// Starts at the top row of the view.
			let mut y = -(self.scroll.offset as i64);
			loop {
				y += step;
				if y >= self.rows as i64 || -y > self.scroll.history.len() as i64 {
					return false;
				}
				if self
					.line_at_range(y)
					.is_some_and(|line| line.prompt == Prompt::Start)
				{
					remaining -= 1;
					if remaining == 0 {
						break;
					}
				}
			}
			self.set_offset(if y >= 0 { 0 } else { (-y) as usize });
			// kitty records the new position as the one to come back to.
			self.scroll.last_visited_prompt =
				Some(LastVisitedPrompt { offset: self.scroll.offset, row: 0 });
		}
		old != self.scroll.offset
	}

	/// Remembers the visible `row` as the prompt last visited by the user (the
	/// target of [`scroll_to_prompt`] with `0`, and the anchor of
	/// [`CommandOutput::LastVisited`]). Returns whether the row is on screen.
	pub fn set_last_visited_prompt(&mut self, row: u16) -> bool {
		if usize::from(row) >= self.rows {
			return false;
		}
		self.scroll.last_visited_prompt =
			Some(LastVisitedPrompt { offset: self.scroll.offset, row: usize::from(row) });
		true
	}

	/// The text of a command's output, joined.
	#[must_use]
	pub fn command_output(&self, which: CommandOutput) -> Option<String> {
		if self.alt_screen() {
			return None;
		}
		let offset = match which {
			// The search starts at the cursor (or the last visited prompt).
			CommandOutput::LastRun => self.find_command_output(self.cursor.row as i64, -1, false),
			CommandOutput::FirstOnScreen => {
				self.find_command_output(-(self.scroll.offset as i64), 1, true)
			},
			CommandOutput::LastVisited => {
				let last = self.scroll.last_visited_prompt?;
				self.find_command_output(last.row as i64 - last.offset as i64, 0, false)
			},
			CommandOutput::LastNonEmpty => self.find_last_non_empty_output(),
		}?;
		self.output_text(&offset)
	}

	/// The text of the last command's output.
	#[must_use]
	pub fn last_command_output(&self) -> Option<String> {
		self.command_output(CommandOutput::LastRun)
	}

	/// The text of the command output at visible `row`, used when clicking on
	/// output.
	#[must_use]
	pub fn command_output_at(&self, row: u16) -> Option<String> {
		if self.alt_screen() || usize::from(row) >= self.rows {
			return None;
		}
		let offset = self.find_command_output(self.range_row(usize::from(row)), 0, true)?;
		self.output_text(&offset)
	}

	/// Selects the whole command output at visible `row`, what a triple click on
	/// output does. Returns whether an output was found.
	pub fn select_command_output(&mut self, row: u16) -> bool {
		if self.alt_screen() || usize::from(row) >= self.rows {
			return false;
		}
		self.select_command_output_range(self.range_row(usize::from(row)))
	}

	/// Range-row counterpart of [`Screen::select_command_output`].
	pub fn select_command_output_range(&mut self, row: i64) -> bool {
		if self.alt_screen() {
			return false;
		}
		let Some(offset) = self.find_command_output(row, 0, true) else {
			return false;
		};
		let start = Point { line: self.abs_of_range(offset.start), col: 0 };
		let end = Point {
			line: self.abs_of_range(offset.start + offset.num_lines as i64 - 1),
			col:  self.cols,
		};
		self.set_selection(Some(Selection {
			start,
			end,
			anchor: start,
			mode: SelectionMode::Line,
			rectangle: false,
		}));
		true
	}

	/// Jumps the viewport to the nearest marked line `backwards`, `group` 0
	/// accepting any group. Only the main screen has a scrollback to jump
	/// through.
	pub fn scroll_to_mark(&mut self, group: u8, backwards: bool) -> bool {
		if self.alt_screen() || !self.has_marker() {
			return false;
		}
		if self.scroll.deferred_history.is_some() {
			self.settle_reflow();
		}
		let Some(marker) = self.scroll.marker.clone() else {
			return false;
		};
		let mut scratch = super::marks::LineScratch::default();
		if backwards {
			// Rows count downwards into the scrollback (`-1` is the newest
			// history line), so the nearest mark above the viewport comes
			// first: iterate from the row above it to the oldest one kept.
			let top = -(self.scroll.offset as i64);
			for row in (-(self.history_len() as i64)..top).rev() {
				if self
					.line_at_range(row)
					.is_some_and(|line| marker.matches_group_with(line, group, &mut scratch))
				{
					self.set_offset((-row) as usize);
					return true;
				}
			}
		} else {
			for offset in (0..self.scroll.offset).rev() {
				if self
					.line_at_range(-(offset as i64))
					.is_some_and(|line| marker.matches_group_with(line, group, &mut scratch))
				{
					self.set_offset(offset);
					return true;
				}
			}
		}
		false
	}

	/// The range rows holding the command output nearest `init_y` (a range
	/// row): upwards when `direction < 0`, downwards when it is positive, and
	/// around it when it is 0.
	fn find_command_output(
		&self,
		init_y: i64,
		direction: i32,
		on_screen_only: bool,
	) -> Option<OutputOffset> {
		let mut direction = direction;
		let (mut found_prompt, mut found_output, mut found_next_prompt) = (false, false, false);
		let (mut start, mut end) = (0i64, 0i64);
		let mut y1 = init_y;
		let mut y2 = init_y;
		let upward_limit = -(self.scroll.history.len() as i64);
		let downward_limit = self.rows as i64 - 1;
		let screen_limit = -(self.scroll.offset as i64) + downward_limit;
		if direction == 0 {
			if let Some(line) = self.line_at_range(y1) {
				if line.prompt == Prompt::Start {
					found_prompt = true;
					direction = 1;
				} else if line.prompt == Prompt::Output {
					found_output = true;
					start = y1;
					found_prompt = true;
					direction = 1;
				}
			}
			y1 -= 1;
			y2 += 1;
		}
		if direction <= 0 {
			while y1 >= upward_limit {
				let Some(line) = self.line_at_range(y1) else {
					break;
				};
				if line.prompt == Prompt::Start {
					if direction == 0 {
						found_prompt = true;
						break;
					}
					found_next_prompt = true;
					end = y1;
				} else if line.prompt == Prompt::Output {
					found_output = true;
					start = y1;
					found_prompt = true;
					break;
				}
				y1 -= 1;
			}
			if y1 < upward_limit {
				// The search ran off the top of the scrollback: the whole
				// scrollback above is this command's output.
				found_output = direction != 0;
				start = upward_limit;
				found_prompt = direction != 0;
			}
		}
		if direction >= 0 {
			while y2 <= downward_limit {
				if on_screen_only && !found_output && y2 > screen_limit {
					break;
				}
				let Some(line) = self.line_at_range(y2) else {
					break;
				};
				if line.prompt == Prompt::Start {
					if !found_prompt {
						if direction == 0 {
							found_next_prompt = true;
							end = y2;
							break;
						}
						found_prompt = true;
					} else if !found_output {
						// Skip the rows a wrapped prompt continues on.
						while y2 < downward_limit && self.range_row_continued(y2) {
							y2 += 1;
						}
					} else if !found_next_prompt {
						found_next_prompt = true;
						end = y2;
						break;
					}
				} else if line.prompt == Prompt::Output && !found_output {
					found_output = true;
					start = y2;
					if !found_prompt {
						found_prompt = true;
					}
				}
				y2 += 1;
			}
		}
		let end = if found_next_prompt {
			end
		} else if found_output {
			let limit = if direction < 0 {
				init_y.min(downward_limit)
			} else {
				downward_limit
			};
			limit + 1
		} else {
			return None;
		};
		let num_lines = if end >= start {
			(end - start) as usize
		} else {
			0
		};
		if num_lines == 0 {
			return None;
		}
		Some(OutputOffset { start, num_lines })
	}

	/// The last output above the cursor that has any text.
	fn find_last_non_empty_output(&self) -> Option<OutputOffset> {
		let mut y = self.cursor.row as i64;
		loop {
			let line = self.line_at_range(y);
			let at_output_start = line.is_none_or(|line| line.prompt == Prompt::Output);
			if at_output_start {
				// With no line at all the search ran off the top: the output
				// starts at the oldest line kept.
				let start = if line.is_some() { y } else { y + 1 };
				let mut y2 = start;
				let mut num_lines = 0;
				let mut found_content = false;
				while let Some(line) = self.line_at_range(y2) {
					if line.prompt == Prompt::Start {
						break;
					}
					if !found_content {
						found_content = line.cells().iter().any(|cell| !cell.is_blank());
					}
					num_lines += 1;
					y2 += 1;
				}
				if found_content && num_lines > 0 {
					return Some(OutputOffset { start, num_lines });
				}
				line?;
			}
			if y <= -(self.scroll.history.len() as i64) {
				return None;
			}
			y -= 1;
		}
	}

	/// The text of an output range.
	fn output_text(&self, offset: &OutputOffset) -> Option<String> {
		if offset.num_lines == 0 {
			return None;
		}
		let first = self.abs_of_range(offset.start);
		let last = self.abs_of_range(offset.start + offset.num_lines as i64 - 1);
		let selection = Selection {
			start:     Point { line: first, col: 0 },
			end:       Point { line: last, col: self.cols },
			anchor:    Point { line: first, col: 0 },
			mode:      SelectionMode::Line,
			rectangle: false,
		};
		let rows = self.text_for_range(selection, true, false);
		if rows.is_empty() {
			return None;
		}
		Some(rows.concat())
	}

	/// Whether the row at range `row` continues on the next one.
	fn range_row_continued(&self, row: i64) -> bool {
		if row >= 0 {
			if row == 0 {
				return false;
			}
			self.line_at_range(row - 1).is_some_and(|line| line.wrapped)
		} else {
			self.line_at_range(row).is_some_and(|line| line.wrapped)
		}
	}
}

/// The first byte of the pager history that starts a valid UTF-8 sequence: the
/// byte budget may have cut the first character in half.
fn utf8_start(bytes: &[u8]) -> usize {
	for start in 0..bytes.len().min(4) {
		match std::str::from_utf8(&bytes[start..]) {
			Ok(_) => return start,
			Err(err) if err.valid_up_to() > 0 => return start,
			Err(_) => {},
		}
	}
	0
}

/// Copies the rest of an escape sequence (the `[`-CSI or `]`-OSC kind) from
/// `chars` into `out`.
fn copy_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut Vec<u8>) {
	let mut buffer = [0u8; char::MAX_LEN_UTF8];
	let Some(&kind) = chars.peek() else {
		return;
	};
	chars.next();
	out.extend_from_slice(kind.encode_utf8(&mut buffer).as_bytes());
	let mut previous = '\0';
	for ch in chars.by_ref() {
		out.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
		match kind {
			'[' => {
				if ('\u{40}'..='\u{7e}').contains(&ch) {
					return;
				}
			},
			']' => {
				if ch == '\u{7}' || (previous == '\u{1b}' && ch == '\\') {
					return;
				}
			},
			_ => return,
		}
		previous = ch;
	}
}

/// The SGR sequence that switches a renderer in the default state to `pen`.
pub(super) fn write_sgr(pen: &Pen, out: &mut String) {
	if *pen == Pen::default() {
		out.push_str("\x1b[m");
		return;
	}
	out.push_str("\x1b[0");
	if pen.attrs.contains(Attrs::BOLD) {
		out.push_str(";1");
	}
	if pen.attrs.contains(Attrs::DIM) {
		out.push_str(";2");
	}
	if pen.attrs.contains(Attrs::ITALIC) {
		out.push_str(";3");
	}
	match pen.underline {
		Underline::None => {},
		Underline::Straight => out.push_str(";4"),
		Underline::Double => out.push_str(";4:2"),
		Underline::Curly => out.push_str(";4:3"),
		Underline::Dotted => out.push_str(";4:4"),
		Underline::Dashed => out.push_str(";4:5"),
	}
	if pen.attrs.contains(crate::cell::Attrs::BLINK) {
		out.push_str(";5");
	}
	if pen.attrs.contains(crate::cell::Attrs::INVERSE) {
		out.push_str(";7");
	}
	if pen.attrs.contains(crate::cell::Attrs::HIDDEN) {
		out.push_str(";8");
	}
	if pen.attrs.contains(crate::cell::Attrs::STRIKE) {
		out.push_str(";9");
	}
	write_color(pen.fg, true, out);
	write_color(pen.bg, false, out);
	if pen.underline_color != Color::Default {
		out.push_str(";58");
		write_color_body(pen.underline_color, out);
	}
	out.push('m');
}

/// The color parameters of one SGR color.
fn write_color(color: Color, foreground: bool, out: &mut String) {
	if color == Color::Default {
		return;
	}
	if foreground {
		out.push_str(";38");
	} else {
		out.push_str(";48");
	}
	write_color_body(color, out);
}

/// The `;5;n` or `;2;r;g;b` tail of a color.
fn write_color_body(color: Color, out: &mut String) {
	let mut buf = std::fmt::NumBuffer::new();
	match color {
		Color::Default => {},
		Color::Indexed(index) => {
			out.push_str(";5;");
			out.push_str(index.format_into(&mut buf));
		},
		Color::Rgb(Rgb8(rgb)) => {
			out.push_str(";2");
			for channel in rgb {
				out.push(';');
				out.push_str(channel.format_into(&mut buf));
			}
		},
	}
}

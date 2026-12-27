//! Readers for the snapshots the previous build wrote: the hand-rolled
//! `TSS5` screen and `TSH3` scrollback formats (varints and flag bytes
//! through [`super::pack::Reader`]) that [`Screen::restore`] and
//! [`Screen::restore_history`] still take by their first four bytes.
//! Nothing writes them any more: a re-save is a protobuf snapshot
//! ([`super::snapshot`]).
//!
//! This module is deleted once every daemon state file and every running
//! daemon has been rewritten by a protobuf build.

use std::collections::VecDeque;

use super::{
	Charset, Cursor, CursorShape, Modes, Saved, Screen,
	links::HyperlinkPool,
	pack::{Corrupt, Reader},
	snapshot::grid_size,
};
use crate::{
	Config,
	cell::{Line, Style},
	keys::KeyFlagStack,
	mouse::{MouseEncoding, MouseTracking},
	pb::term as pb,
};

/// The first bytes of a `TSS5` screen snapshot.
pub(super) const SCREEN_MAGIC: &[u8; 4] = b"TSS5";
/// The first bytes of a `TSH3` scrollback snapshot.
pub(super) const HISTORY_MAGIC: &[u8; 4] = b"TSH3";

/// The screen a `TSS5` snapshot describes, with `config`.
pub(super) fn screen_v5(bytes: &[u8], config: Config) -> Result<Screen, Corrupt> {
	let mut r = Reader::new(bytes);
	if r.take(4)? != SCREEN_MAGIC {
		return Err(Corrupt);
	}
	let (cols, rows) = grid_size(r.size()?, r.size()?)?;
	let grid = read_lines(&mut r, rows, cols)?;
	let mut s = Screen::with_grid(grid, cols, config);
	s.scroll.blocks = true;
	if r.bool()? {
		s.scroll.main_stash = Some(read_lines(&mut r, rows, cols)?);
		s.gfx.alt_active = true;
	}
	s.cursor = read_cursor(&mut r, rows, cols)?;
	for slot in &mut s.vt.saved {
		if r.bool()? {
			let cursor = read_cursor(&mut r, rows, cols)?;
			let [origin, autowrap, reverse_video, shape_set, blink] = read_flags(r.u8()?);
			*slot = Some(Saved {
				cursor,
				origin,
				autowrap,
				reverse_video,
				shape_set,
				blink,
				shape: shape_from(r.u8()?)?,
				charsets: [charset_from(r.u8()?)?, charset_from(r.u8()?)?],
				shift: r.size()?.min(1),
			});
		}
	}
	s.vt.top = r.size()?;
	s.vt.bottom = r.size()?;
	if s.vt.top > s.vt.bottom || s.vt.bottom >= rows {
		return Err(Corrupt);
	}
	s.modes = read_modes(&mut r)?;
	s.vt.tabs = vec![false; cols];
	for _ in 0..r.size()? {
		let col = r.size()?;
		*s.vt.tabs.get_mut(col).ok_or(Corrupt)? = true;
	}
	s.vt.charsets = [charset_from(r.u8()?)?, charset_from(r.u8()?)?];
	s.vt.shift = r.size()?.min(1);
	r.str()?.clone_into(&mut s.titles.title);
	r.str()?.clone_into(&mut s.titles.icon_title);
	if r.bool()? {
		s.shell.cwd = Some(r.str()?.into());
	}
	for stack in &mut s.vt.key_flags {
		*stack = KeyFlagStack::from_entries(r.array()?);
	}
	s.look.cursor_shape = shape_from(r.u8()?)?;
	s.look.cursor_shape_set = r.bool()?;
	s.shell.last_exit_status = i32::try_from(r.int()?).map_err(|_| Corrupt)?;
	s.shell.command_running = r.bool()?;
	s.vt.active_link = r.u32()?;
	let count = r.size()?;
	let mut keys = Vec::with_capacity(count.min(1024));
	for _ in 0..count {
		keys.push(r.bytes()?.to_vec());
	}
	s.vt.links = HyperlinkPool::from_keys(keys);
	let next = u32::try_from(r.uint()?).map_err(|_| Corrupt)?;
	let surfaces = r.bytes()?;
	s.scroll.cleared = r.bool()?;
	if !r.done() {
		return Err(Corrupt);
	}
	s.restore_surfaces(next, surfaces, true);
	Ok(s)
}

/// The scrollback a `TSH3` snapshot describes, as the message the protobuf
/// snapshot carries (without landmarks, which `TSH3` never had).
pub(super) fn history_v3(bytes: &[u8]) -> Result<pb::History, Corrupt> {
	let mut r = Reader::new(bytes);
	if r.take(4)? != HISTORY_MAGIC {
		return Err(Corrupt);
	}
	let cols = r.u32()?;
	let skip = r.u32()?;
	let count = r.size()?;
	let mut pages = Vec::with_capacity(count.min(4096));
	for _ in 0..count {
		pages.push(r.bytes()?.to_vec());
	}
	let hot_lines = r.u32()?;
	let hot = r.bytes()?.to_vec();
	if !r.done() {
		return Err(Corrupt);
	}
	Ok(pb::History {
		cols,
		skip,
		pages,
		hot_lines,
		hot,
		landmarks: Vec::new(),
		hot_statuses: Vec::new(),
		blocks: None,
	})
}

/// Reads `rows` lines, each fitted to `cols` cells.
fn read_lines(r: &mut Reader<'_>, rows: usize, cols: usize) -> Result<VecDeque<Line>, Corrupt> {
	if r.size()? != rows {
		return Err(Corrupt);
	}
	(0..rows)
		.map(|_| {
			let mut line = r.line()?;
			line.fit(cols);
			Ok(line)
		})
		.collect()
}

/// Reads a cursor inside a `rows`×`cols` grid.
fn read_cursor(r: &mut Reader<'_>, rows: usize, cols: usize) -> Result<Cursor, Corrupt> {
	let row = r.size()?;
	let col = r.size()?;
	if row >= rows || col >= cols {
		return Err(Corrupt);
	}
	Ok(Cursor { row, col, style: Style::new(&r.pen()?), wrap_pending: r.bool()? })
}

/// The first `N` bits of `byte`.
fn read_flags<const N: usize>(byte: u8) -> [bool; N] {
	std::array::from_fn(|i| byte & (1 << i) != 0)
}

/// Reads the modes.
fn read_modes(r: &mut Reader<'_>) -> Result<Modes, Corrupt> {
	let [app_cursor, show_cursor, bracketed_paste, autowrap, origin, insert, newline, reverse_video] =
		read_flags(r.u8()?);
	let [
		auto_repeat,
		columns_132,
		cursor_blink,
		focus_events,
		synchronized,
		color_scheme,
		visibility,
		inband_resize,
	] = read_flags(r.u8()?);
	let [paste_events, termios_signals, decsace] = read_flags(r.u8()?);
	let mouse_tracking = match r.u8()? {
		0 => MouseTracking::Off,
		1 => MouseTracking::Normal,
		2 => MouseTracking::Button,
		3 => MouseTracking::Any,
		_ => return Err(Corrupt),
	};
	let mouse_encoding = match r.u8()? {
		0 => MouseEncoding::Legacy,
		1 => MouseEncoding::Utf8,
		2 => MouseEncoding::Sgr,
		3 => MouseEncoding::Urxvt,
		4 => MouseEncoding::SgrPixel,
		_ => return Err(Corrupt),
	};
	Ok(Modes {
		app_cursor,
		show_cursor,
		bracketed_paste,
		autowrap,
		origin,
		insert,
		newline,
		reverse_video,
		auto_repeat,
		columns_132,
		cursor_blink,
		mouse_tracking,
		mouse_encoding,
		focus_events,
		synchronized,
		color_scheme,
		visibility,
		inband_resize,
		paste_events,
		termios_signals,
		decsace,
		modify_other_keys: 0,
		win32_input: false,
		local_navigation: false,
	})
}

/// The cursor shape byte `code` packed to.
const fn shape_from(code: u8) -> Result<CursorShape, Corrupt> {
	Ok(match code {
		0 => CursorShape::Block,
		1 => CursorShape::Underline,
		2 => CursorShape::Beam,
		_ => return Err(Corrupt),
	})
}

/// The character set byte `code` packed to.
const fn charset_from(code: u8) -> Result<Charset, Corrupt> {
	Ok(match code {
		0 => Charset::Ascii,
		1 => Charset::LineDrawing,
		2 => Charset::Cp437,
		3 => Charset::Vax42,
		4 => Charset::Uk,
		_ => return Err(Corrupt),
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The `TSS5` fixture (see `tests/fixtures/README.md`).
	const SCREEN: &[u8] = include_bytes!("../../tests/fixtures/screen-tss5.bin");
	/// The `TSH3` fixture of the same screen's scrollback.
	const HISTORY: &[u8] = include_bytes!("../../tests/fixtures/history-tsh3.bin");

	/// The fixture screen with its scrollback.
	fn fixture() -> Screen {
		let config = Config { surfaces: true, scrollback_lines: 1000, ..Config::default() };
		let mut s = Screen::restore(SCREEN, config).expect("a TSS5 snapshot");
		s.restore_history(HISTORY).expect("a TSH3 snapshot");
		s
	}

	/// Visible row `row` as text, without trailing blanks.
	fn text(s: &Screen, row: u16) -> String {
		let text: String = s.runs(row).into_iter().map(|run| run.text).collect();
		text.trim_end().to_owned()
	}

	#[test]
	fn the_previous_builds_snapshots_restore() {
		let s = fixture();
		assert_eq!((s.cols(), s.rows()), (40, 10));
		assert_eq!((s.title(), s.titles.icon_title.as_str()), ("fixture title", "fixture icon"));
		assert_eq!(s.cwd().map(|p| p.to_string_lossy().into_owned()), Some("/tmp/fixture".into()));
		assert!(s.alt_screen());
		assert_eq!(s.cursor(), None, "hidden");
		assert_eq!((s.cursor.row, s.cursor.col), (3, 6));
		assert_eq!(text(&s, 1), " alt screen text");
		assert_eq!(
			s.scroll.main_stash.as_ref().map(|m| m[0]
				.cells()
				.iter()
				.map(|c| c.ch())
				.collect::<String>()),
			Some(format!("cleared main{}", "\0".repeat(28)))
		);
		assert!(s.scroll.cleared);
		assert_eq!((s.vt.top, s.vt.bottom), (2, 7));
		let tabs: Vec<usize> = (0..40).filter(|&c| s.vt.tabs[c]).collect();
		assert_eq!(tabs, [4, 12, 29]);
		assert_eq!((s.vt.charsets, s.vt.shift), ([Charset::Ascii, Charset::LineDrawing], 1));
		assert_eq!(s.vt.saved[0].map(|c| (c.cursor.row, c.cursor.col)), Some((4, 8)));
		assert_eq!(s.vt.saved[1].map(|c| (c.cursor.row, c.cursor.col)), Some((2, 3)));
		assert!(s.modes.app_cursor && s.modes.bracketed_paste && s.modes.insert);
		assert!(s.modes.focus_events && s.modes.synchronized && !s.modes.show_cursor);
		assert_eq!(s.modes.mouse_tracking, MouseTracking::Button);
		assert_eq!(s.modes.mouse_encoding, MouseEncoding::Sgr);
		assert_eq!((s.look.cursor_shape, s.look.cursor_shape_set), (CursorShape::Beam, true));
		assert_eq!(s.vt.key_flags[0].entries(), [128, 133, 129, 0, 0, 0, 0, 0]);
		assert_eq!(s.vt.key_flags[1].entries(), [128, 137, 0, 0, 0, 0, 0, 0]);
		assert_eq!((s.shell.last_exit_status, s.shell.command_running), (3, false));
		assert_eq!(s.vt.links.keys().count(), 400);
		assert_eq!(s.surfaces().len(), 1);
		assert_eq!(s.history_len(), 392);
		// The main screen: its text, scrollback and prompt bar.
		let mut s = s;
		s.feed(b"\x1b[?1049l");
		assert_eq!(text(&s, 0), "cleared main");
		let history = s.scrollback_text();
		assert!(history.starts_with("❯ ls\nline 0 styled link0 plain 漢字\n"), "{history:?}");
		assert!(
			history.contains("line 390 styled link390 plain 漢字\ncleared main\n"),
			"{history:?}"
		);
		assert_eq!(s.prompt_bars().len(), 1);
	}

	#[test]
	fn a_resaved_legacy_snapshot_is_a_protobuf_fixed_point() {
		let s = fixture();
		let (screen, history) = (s.save(), s.save_history());
		assert!(!screen.starts_with(b"TSS") && !history.starts_with(b"TSH"));
		let config = Config { surfaces: true, scrollback_lines: 1000, ..Config::default() };
		let mut copy = Screen::restore(&screen, config).expect("restores");
		copy.restore_history(&history).expect("restores history");
		assert_eq!(copy.save(), screen);
		assert_eq!(copy.save_history(), history);
		assert_eq!(copy.scrollback_text(), s.scrollback_text());
	}

	#[test]
	fn a_truncated_or_padded_legacy_snapshot_is_corrupt() {
		assert!(Screen::restore(&SCREEN[..SCREEN.len() - 1], Config::default()).is_err());
		let mut padded = SCREEN.to_vec();
		padded.push(0);
		assert!(Screen::restore(&padded, Config::default()).is_err());
		let mut s = Screen::new(40, 10);
		assert!(s.restore_history(&HISTORY[..HISTORY.len() - 1]).is_err());
		assert!(s.restore_history(b"TSH2").is_err());
		assert_eq!(s.history_len(), 0);
	}
}

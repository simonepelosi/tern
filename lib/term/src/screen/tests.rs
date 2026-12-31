//! Screen tests.

use super::*;
use crate::cell::{Attrs, Underline};

/// A `cols`×`rows` screen fed `input`.
fn screen(cols: u16, rows: u16, input: &str) -> Screen {
	let mut screen = Screen::new(cols, rows);
	screen.feed(input.as_bytes());
	screen
}

/// Visible row `row` as text (trailing default blanks dropped).
fn text(screen: &Screen, row: u16) -> String {
	screen.runs(row).into_iter().map(|run| run.text).collect()
}

/// Every visible row as text.
fn rows(screen: &Screen) -> Vec<String> {
	(0..screen.rows()).map(|row| text(screen, row)).collect()
}

#[test]
fn text_wraps_at_the_last_column() {
	let s = screen(5, 4, "hello world");
	assert_eq!(rows(&s), ["hello", " worl", "d", ""]);
	assert_eq!(s.cursor(), Some((2, 1)));
}

/// A grid scrolled through twice, with older rows available for viewport
/// growth.
fn numbered() -> Screen {
	let config = Config { scrollback_fill_enlarged_window: true, ..Config::default() };
	let mut s = Screen::with_config(4, 3, config);
	s.feed(b"0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8");
	s
}

#[test]
fn the_version_follows_what_rows_read_not_the_scroll() {
	let mut s = numbered();
	assert_ne!(s.version(), numbered().version(), "no two screens share one");
	let fed = s.version();
	s.scroll_display(2);
	assert_eq!(s.version(), fed, "scrolling moves rows over the same lines");
	s.select((0, 0), (1, 1));
	let selected = s.version();
	assert_ne!(selected, fed);
	s.select((0, 0), (1, 1));
	assert_eq!(s.version(), selected, "the same selection again");
	s.clear_selection();
	let cleared = s.version();
	assert_ne!(cleared, selected);
	s.resize(5, 3);
	let resized = s.version();
	assert_ne!(resized, cleared);
	s.feed(b"9");
	assert_ne!(s.version(), resized);
}

#[test]
fn scrolling_preserves_order_across_buffers_snapshots_and_resize() {
	let mut s = numbered();
	let all = "0\n1\n2\n3\n4\n5\n6\n7\n8\n";
	assert_eq!(rows(&s), ["6", "7", "8"]);
	assert_eq!(s.history_len(), 6);
	assert_eq!(
		s.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		all
	);
	let cursor = s.cursor();
	s.scroll_display(6);
	s.select((0, 0), (2, 0));
	assert_eq!(s.selection_text().as_deref(), Some("0\n1\n2"));
	s.scroll_display(-6);
	s.select((0, 0), (2, 0));
	assert_eq!(s.selection_text().as_deref(), Some("6\n7\n8"));
	s.feed(b"\x1b[?1049h0\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\x1b[?1049l");
	assert_eq!(rows(&s), ["6", "7", "8"]);
	assert_eq!(s.cursor(), cursor);
	assert_eq!(s.history_len(), 6);
	assert_eq!(
		s.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		all
	);

	let mut copy = Screen::restore(&s.save(), s.config.clone()).expect("screen");
	copy.restore_history(&s.save_history()).expect("history");
	assert_eq!(
		copy.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		all
	);
	copy.resize(2, 3);
	copy.resize(6, 5);
	assert_eq!(rows(&copy), ["4", "5", "6", "7", "8"]);
	assert_eq!(copy.history_len(), 4);
	assert_eq!(
		copy.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		all
	);

	copy.feed(b"\r\nabcdefghij");
	let wrapped =
		copy.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false });
	assert_eq!(wrapped, format!("{all}abcdefghij\n"));
	copy.resize(3, 5);
	copy.resize(8, 5);
	assert_eq!(
		copy.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		wrapped
	);
	copy.select_line(copy.cursor().expect("cursor").0);
	assert_eq!(copy.selection_text().as_deref(), Some("abcdefghij"));
}

#[test]
fn region_edits_after_scrolling_leave_outside_rows_and_history_unchanged() {
	let mut s = numbered();
	s.feed(b"\x1b[2;3r\x1b[2;1H\x1b[L");
	assert_eq!(rows(&s), ["6", "", "7"]);
	s.feed(b"\x1b[M");
	assert_eq!(rows(&s), ["6", "7", ""]);
	s.feed(b"\x1b[3;1H9\x1b[S");
	assert_eq!(rows(&s), ["6", "9", ""]);
	s.feed(b"\x1b[T");
	assert_eq!(rows(&s), ["6", "", "9"]);
	assert_eq!(s.history_len(), 6);
	assert_eq!(
		s.capture(CaptureFormat::Text, crate::Capture { scrollback: true, surfaces: false },),
		"0\n1\n2\n3\n4\n5\n6\n\n9\n"
	);
}

#[test]
fn scrollback_text_joins_wrapped_rows_across_history() {
	let mut s = screen(5, 2, "one  \r\nwrapped!\r\nlast");
	// `one` scrolled into history; `wrapped!` spans two rows.
	assert_eq!(s.scrollback_text(), "one\nwrapped!\nlast\n");
	s.feed(b"\x1b[?1049h\x1b[Halt");
	assert_eq!(s.scrollback_text(), "alt\n");
	assert_eq!(Screen::new(5, 2).scrollback_text(), "");
}

#[test]
fn filling_a_row_then_newline_adds_no_blank_row() {
	let s = screen(5, 3, "abcde\r\nx");
	assert_eq!(rows(&s), ["abcde", "x", ""]);
}

#[test]
fn carriage_return_and_linefeed_are_independent() {
	let s = screen(10, 3, "abc\rX\nde");
	assert_eq!(rows(&s), ["Xbc", " de", ""]);
}

#[test]
fn cursor_movement_is_clamped() {
	let mut s = screen(10, 5, "\x1b[3;4HX");
	assert_eq!(text(&s, 2), "   X");
	s.feed(b"\x1b[99;99H");
	assert_eq!(s.cursor(), Some((4, 9)));
	s.feed(b"\x1b[2A\x1b[3D");
	assert_eq!(s.cursor(), Some((2, 6)));
	s.feed(b"\x1b[10B\x1b[C\x1b[G");
	assert_eq!(s.cursor(), Some((4, 0)));
	s.feed(b"\x1b[2;5f\x1b[d");
	assert_eq!(s.cursor(), Some((0, 4)));
	s.feed(b"\x08\x08\t");
	assert_eq!(s.cursor(), Some((0, 8)));
}

#[test]
fn erase_line_and_display() {
	let fill = "aaaa\r\nbbbb\r\ncccc\r\ndddd";
	let s = screen(4, 4, &format!("{fill}\x1b[2;3H\x1b[K"));
	assert_eq!(rows(&s), ["aaaa", "bb", "cccc", "dddd"]);
	let s = screen(4, 4, &format!("{fill}\x1b[2;3H\x1b[1K"));
	assert_eq!(rows(&s), ["aaaa", "   b", "cccc", "dddd"]);
	let s = screen(4, 4, &format!("{fill}\x1b[2;3H\x1b[J"));
	assert_eq!(rows(&s), ["aaaa", "bb", "", ""]);
	let s = screen(4, 4, &format!("{fill}\x1b[3;2H\x1b[1J"));
	assert_eq!(rows(&s), ["", "", "  cc", "dddd"]);
	let s = screen(4, 4, &format!("{fill}\x1b[2J"));
	assert_eq!(rows(&s), ["", "", "", ""]);
	let s = screen(4, 4, &format!("{fill}\x1b[1;2H\x1b[2X"));
	assert_eq!(text(&s, 0), "a  a");
}

#[test]
fn whole_line_el_preserves_the_prompt_and_tabs_over_erased_text() {
	let mut s =
		screen(12, 2, "\x1b_npp;p;{\"v\":1,\"left\":[]}\x1b\\\x1b]133;A\x07\x1b[32m1234567890123");
	let bar = s.grid[0].bar.clone().expect("bar anchored at the prompt");
	assert!(s.grid[0].wrapped);
	s.select((0, 1), (0, 2));
	s.feed(b"\x1b[H\x1b[m\x1b[2K\tX");
	let row = &s.grid[0];
	assert_eq!(row.bar.as_ref(), Some(&bar));
	assert_eq!(row.prompt, Prompt::Start);
	assert!(!row.wrapped);
	assert!(s.selection_text().is_none());
	let space = Cell::text(' ', Style::DEFAULT, 0);
	assert_eq!(&row.cells()[..8], &[space; 8]);
	assert_eq!(row.cell(8).ch(), 'X');
	assert_eq!(&row.cells()[9..], &[Cell::BLANK; 3]);
}

#[test]
fn erasing_the_last_written_cell_keeps_the_gap_before_a_later_write_blank() {
	let s = screen(6, 1, "ABCDEF\r\x1b[2KX\r\x1b[X\x1b[4GY");
	assert_eq!(&s.grid[0].cells()[..3], &[Cell::BLANK; 3]);
	assert_eq!(s.grid[0].cell(3).ch(), 'Y');
}

#[test]
fn erase_uses_the_current_background() {
	let s = screen(4, 2, "\x1b[44m\x1b[2K");
	let runs = s.runs(0);
	assert_eq!(runs.len(), 1);
	assert_eq!((runs[0].pen.bg, runs[0].cols), (Color::Indexed(4), 4));
}

#[test]
fn sgr_colors_and_attributes_form_runs() {
	let s = screen(
		40,
		2,
		"\x1b[31mred\x1b[0m-\x1b[38;5;200mx\x1b[38;2;1;2;3;48;5;17my\x1b[1;7;94mz\x1b[38:2::10:20:\
		 30mw",
	);
	let runs = s.runs(0);
	let summary: Vec<_> = runs
		.iter()
		.map(|r| (r.text.as_str(), r.pen.fg, r.pen.bg, r.pen.attrs))
		.collect();
	let bold_inverse = {
		let mut a = Attrs::BOLD;
		a.insert(Attrs::INVERSE);
		a
	};
	assert_eq!(summary, [
		("red", Color::Indexed(1), Color::Default, Attrs::EMPTY),
		("-", Color::Default, Color::Default, Attrs::EMPTY),
		("x", Color::Indexed(200), Color::Default, Attrs::EMPTY),
		("y", Color::Rgb(Rgb8::new(1, 2, 3)), Color::Indexed(17), Attrs::EMPTY),
		("z", Color::Indexed(12), Color::Indexed(17), bold_inverse),
		("w", Color::Rgb(Rgb8::new(10, 20, 30)), Color::Indexed(17), bold_inverse),
	]);
	assert_eq!((runs[2].col, runs[2].cols), (4, 1));
	let s = screen(10, 1, "\x1b[1;3;4;9mA\x1b[22;23;24;29;39mB");
	let runs = s.runs(0);
	assert!(runs[0].pen.attrs.contains(Attrs::BOLD) && runs[0].pen.attrs.contains(Attrs::STRIKE));
	assert_eq!(runs[0].pen.underline, Underline::Straight);
	assert!(runs[1].pen.attrs.is_empty());
	assert_eq!(runs[1].pen.underline, Underline::None);
	let s = screen(10, 1, "\x1b[4:3;58:2::1:2:3mA\x1b[4:0;59mB");
	let runs = s.runs(0);
	assert_eq!(
		(runs[0].pen.underline, runs[0].pen.underline_color),
		(Underline::Curly, Color::Rgb(Rgb8::new(1, 2, 3)))
	);
	assert_eq!(
		(runs[1].pen.underline, runs[1].pen.underline_color),
		(Underline::None, Color::Default)
	);
}

#[test]
fn scroll_region_scrolls_only_its_rows() {
	let mut s = screen(4, 5, "r0\r\nr1\r\nr2\r\nr3\r\nr4");
	s.feed(b"\x1b[2;4r\x1b[4;1H\nnew");
	assert_eq!(rows(&s), ["r0", "r2", "r3", "new", "r4"]);
	assert_eq!(s.history_len(), 0);
	s.feed(b"\x1b[2;1H\x1bMtop");
	assert_eq!(rows(&s), ["r0", "top", "r2", "r3", "r4"]);
	s.feed(b"\x1b[3;1H\x1b[L");
	assert_eq!(rows(&s), ["r0", "top", "", "r2", "r4"]);
	s.feed(b"\x1b[M\x1b[M");
	assert_eq!(rows(&s), ["r0", "top", "", "", "r4"]);
}

#[test]
fn alternate_screen_restores_the_main_screen() {
	let mut s = screen(10, 3, "main\r\n$ ");
	s.feed(b"\x1b[?1049h");
	assert!(s.alt_screen());
	assert_eq!(rows(&s), ["", "", ""]);
	s.feed(b"\x1b[Halt\r\n\n\n\n");
	assert_eq!(s.history_len(), 0);
	s.feed(b"\x1b[?1049l");
	assert!(!s.alt_screen());
	assert_eq!(rows(&s), ["main", "$ ", ""], "printed spaces are text, unlike erased cells");
	assert_eq!(s.cursor(), Some((1, 2)));
}

/// A lost program's full screen goes on below the shell's text: smaller
/// sizes rewrap and scroll it instead of cutting it.
#[test]
fn a_lost_programs_alternate_screen_survives_smaller_sizes() {
	let mut s = screen(10, 4, "shell\r\n$ vim");
	s.feed(b"\x1b[?1049h\x1b[1;3r\x1b[1;1Hone\x1b[2;1Htwo\x1b[3;1Hthree\x1b[4;1Hstatus bar");
	s.feed(b"\x1b[?2026h");
	s.program_lost();
	assert!(!s.alt_screen() && !s.synchronized());
	assert_eq!(rows(&s), ["one", "two", "three", "status bar"], "it looks as it did");
	let all = "shell\n$ vim\none\ntwo\nthree\nstatus bar\n";
	for (cols, lines) in [(10, 2), (6, 2), (10, 4)] {
		s.resize(cols, lines);
		assert_eq!(s.scrollback_text(), all, "at {cols}x{lines}");
	}
	s.scroll_display(i32::MAX);
	assert_eq!(text(&s, 0), "shell");
	s.scroll_display(i32::MIN);
	s.resize(4, 1);
	s.resize(12, 1);
	assert_eq!(rows(&s), ["status bar"], "a wider one still ends with the last line");
	s.resize(12, 3);
	assert_eq!(rows(&s), ["two", "three", "status bar"], "a taller one fills up again");

	let mut s = screen(10, 4, "old\r\n\x1b[2J\x1b[Hnew");
	s.program_lost();
	let shown = rows(&s);
	s.resize(10, 2);
	s.resize(10, 4);
	assert_eq!(rows(&s), shown, "a cleared screen stays clear");

	let mut s = screen(10, 3, "shell\r\n$ \x1b[?1049h");
	s.program_lost();
	assert_eq!(rows(&s), ["shell", "$ ", ""], "an empty one is left");
	assert_eq!(s.cursor(), Some((1, 2)));
}

/// A full shell row whose continuation was erased still counts as wrapped: a
/// lost program's first row starts a line of its own below it all the same,
/// whether that row is in the grid or has scrolled off.
#[test]
fn a_lost_programs_alternate_screen_never_continues_the_shells_line() {
	for lines in [4, 1] {
		let mut s = screen(10, lines, "1234567890 \r\x1b[K");
		s.feed(b"\x1b[?1049h\x1b[Hone");
		s.program_lost();
		for cols in [10, 20, 6, 20] {
			s.resize(cols, lines);
			assert_eq!(s.scrollback_text(), "1234567890\none\n", "at {cols}x{lines}");
			assert_eq!(text(&s, 0), "one", "at {cols}x{lines}");
		}
	}
}

/// No shell draws a lost program's prompt again: a narrower screen rewraps
/// what was typed at it.
#[test]
fn a_lost_programs_prompt_rewraps() {
	let mut s = screen(20, 4, "\x1b]133;A\x07$ \x1b]133;B\x07echo one two");
	s.program_lost();
	s.resize(8, 4);
	assert_eq!(s.scrollback_text(), "$ echo one two\n");
}

#[test]
fn counting_prompts_leaves_cold_scrollback_packed() {
	let config = Config { scrollback_lines: 1025, ..Config::default() };
	let mut s = Screen::with_config(24, 3, config.clone());
	for row in 0..1050 {
		if row != 0 {
			s.feed(b"\r\n");
		}
		// An evicted prompt, two cold ones (one on the trimmed page),
		// one in the hot tail and one on the grid.
		if matches!(row, 0 | 50 | 500 | 1040 | 1049) {
			s.feed(b"\x1b]133;A\x07");
		}
		s.feed(b"line");
	}
	assert_eq!(s.history_len(), 1025);
	let history = s.save_history();
	let mut restored = Screen::restore(&s.save(), config).expect("screen");
	restored.restore_history(&history).expect("history");
	for (screen, expected_first_unpacks) in
		[(&s, 1), (&restored, restored.scroll.history.cold_pages())]
	{
		let before = screen.history_bytes();
		let unpacks = super::scrollback::unpack_count();
		assert_eq!(screen.prompt_starts(), 4);
		assert_eq!(super::scrollback::unpack_count() - unpacks, expected_first_unpacks);
		assert_eq!(screen.history_bytes(), before);
		// Second count hits the per-page and trimmed-front caches with zero
		// decodes.
		let unpacks = super::scrollback::unpack_count();
		assert_eq!(screen.prompt_starts(), 4);
		assert_eq!(super::scrollback::unpack_count() - unpacks, 0);
		assert_eq!(screen.history_bytes(), before);
	}
	// Interactive resize parks older cold pages in deferred_history; prompts
	// there still count without unpacking them.
	restored.resize_interactive(20, 3);
	assert!(restored.has_deferred_reflow());
	let before_deferred = restored.history_bytes();
	let unpacks = super::scrollback::unpack_count();
	assert_eq!(restored.prompt_starts(), 4);
	assert_eq!(super::scrollback::unpack_count() - unpacks, 0);
	assert_eq!(restored.history_bytes(), before_deferred);
	// A change on an open page takes precedence over its packed count, and
	// survives sealing back to cold.
	s.scroll.history.get_mut(300).expect("cold line").prompt = Prompt::Start;
	assert_eq!(s.prompt_starts(), 5);
	s.scroll.history.trim_open();
	assert_eq!(s.prompt_starts(), 5);
}

#[test]
fn only_renumbering_the_scrollback_moves_its_generation() {
	let mut s = Screen::with_config(20, 4, Config { scrollback_lines: 100, ..Config::default() });
	let feed = |s: &mut Screen, lines: std::ops::Range<u32>| {
		for i in lines {
			s.feed(format!("line {i}\r\n").as_bytes());
		}
	};
	feed(&mut s, 0..50);
	let (generation, end) = (s.history_generation(), s.lines_pushed());
	// Lines scrolling in, and the limit dropping the oldest, keep the
	// numbers of the lines kept.
	feed(&mut s, 50..300);
	assert!(s.lines_pushed() > s.history_len() as u64 + 100, "the limit trimmed");
	assert_eq!(s.history_generation(), generation);
	assert!(s.history_numbered_below(generation, end));
	// A rewrap renumbers them all.
	s.resize(10, 4);
	assert_ne!(s.history_generation(), generation);
	assert!(!s.history_numbered_below(generation, 1));
	assert!(s.history_numbered_below(s.history_generation(), s.lines_pushed()));
	// A fold renumbers the lines past it only, and stays known once
	// merged with older renumberings.
	let generation = s.history_generation();
	s.renumber(40);
	assert!(s.history_numbered_below(generation, 40));
	assert!(!s.history_numbered_below(generation, 41));
	for _ in 0..RENUMBERINGS * 2 {
		s.renumber(1000);
	}
	assert!(!s.history_numbered_below(generation, 41));
	assert!(s.history_numbered_below(s.history_generation() - 1, 1000));
	// A mirror can't come from a generation the screen has not reached.
	assert!(!s.history_numbered_below(s.history_generation() + 1, 0));
}

#[test]
fn scrollback_accumulates_and_the_viewport_shows_it() {
	let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
	let mut s = screen(5, 3, &lines.join("\r\n"));
	assert_eq!(s.history_len(), 7);
	assert_eq!(rows(&s), ["l7", "l8", "l9"]);
	s.scroll_display(2);
	assert_eq!(s.display_offset(), 2);
	assert_eq!(rows(&s), ["l5", "l6", "l7"]);
	assert_eq!(s.cursor(), None);
	s.feed(b"\r\nl10");
	assert_eq!(rows(&s), ["l5", "l6", "l7"], "a scrolled-back view stays on its text");
	s.scroll_display(100);
	assert_eq!(s.display_offset(), 8);
	assert_eq!(text(&s, 0), "l0");
	s.scroll_display(-100);
	assert_eq!(rows(&s), ["l8", "l9", "l10"]);
	assert_eq!(s.cursor(), Some((2, 3)));
}

#[test]
fn scrollback_is_capped_by_the_config() {
	let config = Config { scrollback_lines: 50, ..Config::default() };
	let mut s = Screen::with_config(8, 2, config);
	for i in 0..100 {
		s.feed(format!("{i}\r\n").as_bytes());
	}
	assert_eq!(s.history_len(), 50);
	s.scroll_display(i32::MAX);
	assert_eq!(text(&s, 0), "49");
}

#[test]
fn rewrapping_narrower_keeps_the_scrollback_within_its_cap() {
	let config = Config { scrollback_lines: 50, ..Config::default() };
	let mut s = Screen::with_config(8, 2, config);
	for i in 0..100 {
		s.feed(format!("line {i}\r\n").as_bytes());
	}
	assert_eq!(s.history_len(), 50);
	// Every line takes two rows four columns wide: the newest rows stay.
	s.resize(4, 2);
	assert_eq!(s.history_len(), 50);
	assert_eq!(rows(&s), [" 99", ""]);
	s.scroll_display(i32::MAX);
	assert_eq!(rows(&s), [" 74", "line"]);
}

#[test]
fn changing_the_scrollback_cap_applies_to_the_kept_lines() {
	let config = Config { scrollback_lines: 1000, ..Config::default() };
	let mut s = Screen::with_config(8, 2, config);
	for i in 0..900 {
		s.feed(format!("{i}\r\n").as_bytes());
	}
	assert_eq!(s.history_len(), 899);
	s.scroll_display(800);
	s.set_scrollback_lines(300);
	assert_eq!(s.history_len(), 300, "the oldest lines go at once");
	assert_eq!(s.display_offset(), 300, "the viewport stays within what is kept");
	assert_eq!(text(&s, 0), "599");
	s.set_scrollback_lines(1000);
	for i in 900..1100 {
		s.feed(format!("{i}\r\n").as_bytes());
	}
	assert_eq!(s.history_len(), 500, "a higher cap lets it grow again");
}

#[test]
fn scrollback_keeps_at_least_the_screen_height() {
	// kitty sizes its history buffer as MAX(scrollback_lines, lines).
	let config = Config { scrollback_lines: 0, ..Config::default() };
	let mut s = Screen::with_config(4, 3, config);
	for i in 0..10 {
		s.feed(format!("{i}\r\n").as_bytes());
	}
	assert_eq!(s.history_len(), 3);
}

#[test]
fn selection_joins_wrapped_rows() {
	let mut s = screen(5, 5, "hello world\r\nnext ");
	s.select((3, 3), (0, 0));
	assert_eq!(s.selection_text().as_deref(), Some("hello world\nnext"));
	s.select((0, 3), (1, 2));
	assert_eq!(s.selection_text().as_deref(), Some("lo wo"));
	let runs = s.runs(0);
	assert_eq!(
		runs
			.iter()
			.map(|r| (r.text.as_str(), r.selected))
			.collect::<Vec<_>>(),
		[("hel", false), ("lo", true)]
	);
	s.select_word((1, 2));
	assert_eq!(s.selection_text().as_deref(), Some("world"));
	s.select_word((0, 1));
	assert_eq!(s.selection_text().as_deref(), Some("hello"));
	s.select_line(2);
	assert_eq!(s.selection_text().as_deref(), Some("hello world"));
	s.clear_selection();
	assert_eq!(s.selection_text(), None);
}

#[test]
fn selection_follows_text_into_history() {
	let mut s = screen(10, 2, "keep\r\n");
	s.select((0, 0), (0, 3));
	s.feed(b"a\r\nb\r\nc");
	assert_eq!(s.selection_text().as_deref(), Some("keep"));
}

#[test]
fn word_selection_stops_at_delimiters() {
	let mut s = screen(30, 1, "cat (src/main.rs) ok");
	s.select_word((0, 8));
	assert_eq!(s.selection_text().as_deref(), Some("src/main.rs"));
	s.select_word((0, 4));
	assert_eq!(s.selection_text().as_deref(), Some("("));
}

#[test]
fn wide_characters_take_two_cells() {
	let s = screen(6, 2, "中a");
	let runs = s.runs(0);
	assert_eq!((runs[0].text.as_str(), runs[0].cols), ("中", 2));
	assert_eq!((runs[1].text.as_str(), runs[1].col, runs[1].cols), ("a", 2, 1));
	assert_eq!(s.cursor(), Some((0, 3)));
	let s = screen(3, 2, "ab中");
	assert_eq!(rows(&s), ["ab", "中"]);
	let s = screen(4, 1, "中\rX");
	assert_eq!(s.runs(0)[0].text, "X");
	let s = screen(4, 1, "中文\x1b[1;2HY");
	assert_eq!(text(&s, 0), " Y文");
	let mut s = screen(6, 1, "a中b");
	s.select((0, 2), (0, 2));
	assert_eq!(s.selection_text().as_deref(), Some("中"));
}

#[test]
fn combining_marks_join_their_base() {
	let s = screen(5, 1, "e\u{301}x");
	assert_eq!(text(&s, 0), "e\u{301}x");
	assert_eq!(s.cursor(), Some((0, 2)));
}

#[test]
fn runs_keep_one_width_and_mark_cluster_cells() {
	// (text, col, cols, clusters) of each run.
	let parts = |s: &Screen| -> Vec<(String, u16, u16, Vec<u32>)> {
		s.runs(0)
			.into_iter()
			.map(|r| (r.text, r.col, r.cols, r.clusters))
			.collect()
	};
	// A wide character last on the row keeps its second column.
	let s = screen(20, 1, "ab한글");
	assert_eq!(parts(&s)[1], ("한글".into(), 2, 4, vec![]));
	let s = screen(20, 1, "ab그리고cd한글|");
	assert_eq!(parts(&s), [
		("ab".into(), 0, 2, vec![]),
		("그리고".into(), 2, 6, vec![]),
		("cd".into(), 8, 2, vec![]),
		("한글".into(), 10, 4, vec![]),
		("|".into(), 14, 1, vec![]),
	]);
	// Decomposed Hangul and combining marks: a cell holding several
	// characters gives the run the byte offset of every cell.
	let s = screen(20, 1, "\u{1100}\u{1161}\u{1102}\u{1161}xe\u{301}y");
	assert_eq!(parts(&s), [
		("\u{1100}\u{1161}\u{1102}\u{1161}".into(), 0, 4, vec![0, 6]),
		("xe\u{301}y".into(), 4, 3, vec![0, 1, 4]),
	]);
}

#[test]
fn insert_and_delete_characters() {
	let mut s = screen(6, 1, "abcdef\x1b[1;2H\x1b[2P");
	assert_eq!(text(&s, 0), "adef");
	s.feed(b"\x1b[2@");
	assert_eq!(text(&s, 0), "a  def");
	s.feed(b"\x1b[4hXY\x1b[4l");
	assert_eq!(text(&s, 0), "aXY  d");
}

#[test]
fn modes_and_queries() {
	let mut s = screen(10, 3, "\x1b[?1h\x1b[?2004h\x1b[?25l");
	assert!(s.app_cursor() && s.bracketed_paste());
	assert_eq!(s.cursor(), None);
	s.feed(b"\x1b[?1l\x1b[?2004l\x1b[?25h\x1b[2;3H\x1b[6n\x1b[c");
	assert!(!s.app_cursor() && !s.bracketed_paste());
	assert_eq!(s.take_replies(), b"\x1b[2;3R\x1b[?62;52;c", "DA1 advertises the clipboard");
	s.feed(b"\x1b]2;example \xe2\x9c\x93\x07");
	assert_eq!(s.title(), "example ✓");
	s.feed(b"\x1b]0;shell\x1b\\");
	assert_eq!(s.title(), "shell");
}

#[test]
fn the_line_generation_moves_when_the_cursors_row_takes_another_line() {
	let mut s = screen(10, 3, "a\r\nb\r\nc");
	let start = s.line_generation();
	s.feed(b"\x1b[2;3r\x1b[1;1H\x1b[S");
	assert_eq!(s.line_generation(), start, "the region scrolled without the cursor's row");
	s.feed(b"\x1b[r\x1b[3;1H\r\nd");
	assert_ne!(s.line_generation(), start, "the bottom row scrolled under the cursor");
	let scrolled = s.line_generation();
	s.feed(b"\x1b[?1049h");
	assert_ne!(s.line_generation(), scrolled, "the other screen holds other lines");
	s.feed(b"\x1b[3;1H");
	let alt = s.line_generation();
	s.feed(b"\n\n");
	assert_eq!(s.line_generation(), alt + 2, "each alternate-screen index took a new line");
}

#[test]
fn a_character_in_the_last_column_leaves_its_wrap_pending() {
	let mut s = screen(4, 2, "abcd");
	assert!(s.wrap_pending());
	assert_eq!(s.cursor_cell(), Some((0, 3)));
	s.feed(b"\x1b[1;4H");
	assert!(!s.wrap_pending(), "moving the cursor drops it");
}

#[test]
fn autowrap_off_overwrites_the_last_column() {
	let s = screen(4, 2, "\x1b[?7labcdef");
	assert_eq!(rows(&s), ["abcf", ""]);
}

#[test]
fn save_restore_cursor_and_line_drawing() {
	let s = screen(10, 3, "\x1b[2;3H\x1b7\x1b[H\x1b(0lqk\x1b(B\x1b8Z");
	assert_eq!(rows(&s), ["┌─┐", "  Z", ""]);
}

#[test]
fn resize_keeps_the_cursor_row_and_pushes_cut_rows_to_history() {
	let mut s = screen(6, 4, "a\r\nb\r\nc\r\nd");
	s.resize(3, 2);
	assert_eq!(rows(&s), ["c", "d"]);
	assert_eq!(s.history_len(), 2);
	assert_eq!(s.cursor(), Some((1, 1)));
	let mut s = screen(6, 4, "a");
	s.resize(6, 2);
	assert_eq!(rows(&s), ["a", ""]);
	assert_eq!(s.history_len(), 0);
}

#[test]
fn resizing_in_the_alternate_screen_does_not_spill_main_content() {
	// Height-only shrink while the alternate screen's cursor sits on a blank
	// row below the stashed main screen's content.
	let mut s = screen(10, 6, "shell 0\r\nshell 1");
	s.feed(b"\x1b[?1049h\x1b[6;1H");
	s.resize(10, 4);
	s.feed(b"\x1b[?1049l");
	assert_eq!(s.history_len(), 0);
	assert_eq!(rows(&s), ["shell 0", "shell 1", "", ""]);
	assert_eq!(s.cursor(), Some((1, 7)));

	// Full rewrap (width + height) with the same alternate-screen cursor.
	let mut s = screen(10, 6, "shell 0\r\nshell 1");
	s.feed(b"\x1b[?1049h\x1b[6;1H");
	s.resize(8, 4);
	s.feed(b"\x1b[?1049l");
	assert_eq!(s.history_len(), 0);
	assert_eq!(rows(&s), ["shell 0", "shell 1", "", ""]);
	assert_eq!(s.cursor(), Some((1, 7)));

	// `?1047h` switches without saving the main cursor.
	let mut s = screen(10, 6, "shell 0\r\nshell 1\x1b[?1047h\x1b[6;1H");
	s.resize(10, 4);
	s.feed(b"\x1b[?1047l");
	assert_eq!(s.history_len(), 0);
	assert_eq!(rows(&s), ["shell 0", "shell 1", "", ""]);

	// A saved main cursor on a blank row still preserves that row.
	let mut s = screen(10, 6, "shell 0\r\n\r\n\x1b[?1049h\x1b[1;1H");
	s.resize(10, 4);
	s.feed(b"\x1b[?1049l");
	assert_eq!(s.history_len(), 0);
	assert_eq!(s.cursor(), Some((2, 0)));
}

#[test]
fn resize_shorter_keeps_the_cursor_and_savepoint_on_the_first_retained_line() {
	let mut s = screen(10, 6, "line0\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5");
	s.feed(b"\x1b[3;2H\x1b7");
	s.resize(10, 4);
	assert_eq!(s.history_len(), 2);
	assert_eq!(text(&s, 0), "line2");
	assert_eq!(s.cursor(), Some((0, 1)));
	s.feed(b"\x1b[4;1H\x1b8");
	assert_eq!(s.cursor(), Some((0, 1)));
}

#[test]
fn resize_narrower_tracks_the_cursor_after_wrapped_rows_spill() {
	let mut s = screen(10, 4, "1234567890\r\nABCD\r\nEFGH\x1b[2;3H");
	s.resize(4, 4);
	assert_eq!(rows(&s), ["5678", "90", "ABCD", "EFGH"]);
	assert_eq!(s.cursor(), Some((2, 2)));
}

#[test]
fn narrowing_does_not_replace_wrapped_output_with_history() {
	let mut s = numbered();
	s.feed("\rab世\x1b[2;1H".as_bytes());
	s.resize(3, 3);
	assert_eq!(rows(&s), ["7", "ab", "世"]);
	assert_eq!(s.cursor(), Some((0, 0)));
	s.resize(3, 4);
	assert_eq!(rows(&s), ["6", "7", "ab", "世"]);
	assert_eq!(s.cursor(), Some((1, 0)));
}

#[test]
fn resize_keeps_input_on_the_cursor_row_when_the_prompt_start_spills() {
	let mut s = screen(10, 6, "\x1b[6;1H\x1b7\x1b[Hone\r\n\x1b]133;A\x07top\r\n$ x");
	s.resize(10, 4);
	s.feed(b"!");
	assert_eq!(rows(&s), ["top", "$ x!", "", ""]);
	assert_eq!(s.prompt_mark(0), Prompt::Start);
}

#[test]
fn resize_restores_the_prompt_above_a_saved_blank_row() {
	let mut s = screen(10, 6, "\x1b[6;1H\x1b7\x1b[Hone\r\ntwo\r\n\x1b]133;A\x07top\r\n$ x");
	s.resize(10, 4);
	assert_eq!(rows(&s), ["top", "$ x", "", ""]);
	assert_eq!(s.cursor(), Some((1, 3)));
	assert_eq!(s.prompt_mark(0), Prompt::Start);
}

#[test]
fn row_stamp_stays_stable_for_untouched_rows_while_another_row_updates() {
	let mut s = screen(20, 4, "row0\r\nrow1\r\nrow2\r\nrow3");
	let stamps: Vec<u64> = (0..4).map(|row| s.row_stamp(row)).collect();
	s.feed(b"\x1b[4;1HX");
	assert_eq!(s.row_stamp(0), stamps[0]);
	assert_eq!(s.row_stamp(1), stamps[1]);
	assert_eq!(s.row_stamp(2), stamps[2]);
	assert_ne!(s.row_stamp(3), stamps[3]);
	let before = s.row_stamp(0);
	s.set_marker(Some(Marker::text("row", 1).unwrap()));
	assert_ne!(s.row_stamp(0), before, "a marker changes the row's stamp");
	s.set_marker(None);
	assert_eq!(s.row_stamp(0), before, "clearing it restores the stamp");
}

#[test]
fn resize_interactive_defers_cold_pages_and_settles_identical_to_eager() {
	let mut a = Screen::with_config(40, 10, Config { scrollback_lines: 2000, ..Config::default() });
	let mut b = Screen::with_config(40, 10, Config { scrollback_lines: 2000, ..Config::default() });
	for i in 0..600 {
		let line = format!("line {i:04} {}\r\n", "x".repeat(50));
		a.feed(line.as_bytes());
		b.feed(line.as_bytes());
	}
	a.resize(25, 10);
	b.resize_interactive(35, 10);
	assert!(b.has_deferred_reflow());
	b.resize_interactive(30, 10);
	assert!(b.has_deferred_reflow());
	assert!(b.history_len() > 0);
	b.resize_interactive(25, 10);
	assert!(b.has_deferred_reflow());
	assert!(b.history_len() > 0);
	b.settle_reflow();
	assert!(!b.has_deferred_reflow());
	assert_eq!(a.history_len(), b.history_len());
	assert_eq!(
		a.capture(CaptureFormat::Text, Capture { scrollback: true, surfaces: false }),
		b.capture(CaptureFormat::Text, Capture { scrollback: true, surfaces: false })
	);
	assert_eq!(rows(&a), rows(&b));
}

#[test]
fn resize_interactive_back_to_original_width_splices_without_changing_lines() {
	let mut s = Screen::with_config(40, 10, Config { scrollback_lines: 2000, ..Config::default() });
	let mut eager =
		Screen::with_config(40, 10, Config { scrollback_lines: 2000, ..Config::default() });
	for i in 0..600 {
		let line = format!("line {i:04} {}\r\n", "x".repeat(50));
		s.feed(line.as_bytes());
		eager.feed(line.as_bytes());
	}
	let all = Capture { scrollback: true, surfaces: false };
	let before = s.capture(CaptureFormat::Text, all);
	eager.resize(25, 10);
	eager.resize(40, 10);
	s.resize_interactive(25, 10);
	assert!(s.has_deferred_reflow());
	s.resize_interactive(40, 10);
	s.settle_reflow();
	assert!(!s.has_deferred_reflow());
	assert_eq!(s.history_len(), eager.history_len());
	assert_eq!(s.capture(CaptureFormat::Text, all), eager.capture(CaptureFormat::Text, all));
	assert_eq!(s.capture(CaptureFormat::Text, all), before);
}

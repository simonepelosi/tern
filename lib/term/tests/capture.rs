//! Plain-text capture across packed pages and the live grid.

use stencil_term::{Capture, CaptureFormat, Config, Screen};

#[test]
fn capturing_scrollback_leaves_cold_pages_packed() {
	let mut source = Screen::new(8, 3);
	let mut expected = String::new();
	for i in 0..511 {
		let row = format!("row {i}");
		source.feed(row.as_bytes());
		source.feed(b" \r\n");
		expected.push_str(&row);
		expected.push('\n');
	}
	source.feed("123456  界e\u{301}\r\n\r\nend".as_bytes());
	let mut screen = Screen::restore(&source.save(), Config::default()).expect("screen");
	screen
		.restore_history(&source.save_history())
		.expect("history");
	let before = screen.history_bytes();
	let what = Capture { scrollback: true, surfaces: false };
	let text = screen.capture(CaptureFormat::Text, what);
	assert_eq!(text, expected + "123456  界e\u{301}\n\nend\n");
	assert_eq!(screen.history_bytes(), before);
}

#[test]
fn a_styled_blank_keeps_its_line_but_plain_trailing_rows_drop_out() {
	let mut screen = Screen::new(8, 6);
	screen.feed(b"top\r\n\r\n\x1b[44m \x1b[m\r\n   ");
	assert_eq!(screen.capture(CaptureFormat::Text, Capture::default()), "top\n\n\n");
}

#[test]
fn a_wrapped_row_at_the_foot_is_a_line() {
	let mut screen = Screen::new(4, 2);
	screen.feed(b"abcde\x1b[T");
	assert_eq!(screen.capture(CaptureFormat::Text, Capture::default()), "\nabcd\n");
}

#[test]
fn a_blank_history_takes_no_output() {
	let mut screen = Screen::new(8, 3);
	screen.feed("\r\n".repeat(5_000).as_bytes());
	let what = Capture { scrollback: true, surfaces: false };
	let text = screen.capture(CaptureFormat::Text, what);
	assert_eq!((text.as_str(), text.capacity()), ("", 0));
}

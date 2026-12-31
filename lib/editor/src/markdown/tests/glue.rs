//! The adapter's glue through the host's path: the accessibility text
//! window, the picture-in-picture states, the git change marks with
//! stepping between changes, and the status summary.

use std::fmt::Write as _;

use stencil_code::git::{self, Kind};
use stencil_textbuf::Rope;
use stencil_ui::{BeforeInput, EditCommand, InputEvent};

use super::{App, app, frame, goto};

/// A frame `ms` after the last.
fn after(app: &mut App, ms: f64) {
	let now = app.ui.now + ms;
	frame(app, now);
}

/// Frames until the text window is published again: the scroll, the
/// selection and the text held for [`super::super::a11y::A11Y_MS`]. A
/// scroll into sections not laid out yet moves once more as they take their
/// real heights (what shows stays put), which starts the wait over.
fn published(app: &mut App) {
	after(app, 16.0);
	for _ in 0..20 {
		after(app, 50.0);
		if app.md().a11y_due == 0.0 {
			return;
		}
	}
	panic!("the window was never published");
}

/// The editor's text window as assistive technologies read it: its text,
/// its lines and the focus as (line, character).
fn window(app: &mut App) -> (String, Vec<String>, Option<(usize, usize)>) {
	let root = app.md().editor.root();
	let tree = app.ui.accessibility_tree(None);
	let id = stencil_ui::a11y::node_id(root);
	let node = |id| {
		tree
			.nodes
			.iter()
			.find(|(n, _)| *n == id)
			.map(|(_, node)| node)
			.expect("in the tree")
	};
	let n = node(id);
	let lines: Vec<String> = n
		.children()
		.iter()
		.map(|&r| node(r).value().unwrap_or_default().to_owned())
		.collect();
	let focus = n.text_selection().map(|s| {
		let line = n
			.children()
			.iter()
			.position(|&r| r == s.focus.node)
			.expect("a line");
		(line, s.focus.character_index)
	});
	(n.value().unwrap_or_default().to_owned(), lines, focus)
}

#[test]
fn the_accessibility_window_reads_the_blocks_on_screen_with_the_selection() {
	let text =
		"# Title\n\nSome **bold** text with $x$ math.\n\n```rust\nfn a() {}\nlet b;\n```\n\n---\n";
	let mut app = app(text);
	let bold = text.find("bold").expect("bold");
	goto(&mut app, bold + 1);
	after(&mut app, 16.0);
	after(&mut app, 200.0);
	let (value, lines, focus) = window(&mut app);
	assert_eq!(
		value, "Title\nSome bold text with \u{fffc} math.\nfn a() {}\nlet b;\n\u{fffc}",
		"what the view draws: no syntax, atoms as objects, code lines each a line"
	);
	assert_eq!(lines.len(), 5, "{lines:?}");
	assert_eq!(focus, Some((1, 6)), "the caret after `Some b`");

	// The caret moves: the window follows once it rests.
	app.send(InputEvent::Command(EditCommand::MoveRight { extend: false }));
	after(&mut app, 16.0);
	assert_eq!(window(&mut app).2, Some((1, 6)), "not before it rests");
	after(&mut app, 200.0);
	assert_eq!(window(&mut app).2, Some((1, 7)));

	// An assistive technology selects `bold` in the window: the editor's
	// selection, in the source.
	let at = value.find("bold").expect("in the window");
	let mut out = Vec::new();
	assert!(app.with(|md, ui, doc| {
		md.input(ui, doc, &BeforeInput::Select { anchor: at, focus: at + 4 }, &mut out)
	}));
	let selected = |app: &mut App| {
		let state = app.md().editor.state();
		let (from, to) = (state.selection.from(), state.selection.to());
		(state.doc.text_between(from, to, None, Some("\u{fffc}")), to - from)
	};
	assert_eq!(selected(&mut app), ("bold".to_owned(), 4));
	assert_eq!(app.md().selection().head, bold + 4);
	// An atom selected from the window: the formula.
	let x = value.find('\u{fffc}').expect("an object");
	app.with(|md, ui, doc| {
		md.input(ui, doc, &BeforeInput::Select { anchor: x, focus: x + 3 }, &mut out);
	});
	assert_eq!(selected(&mut app), ("\u{fffc}".to_owned(), 1), "the formula");
}

#[test]
fn the_accessibility_window_follows_the_scroll_and_stays_capped() {
	let mut text = String::new();
	for i in 0..400 {
		let _ = write!(text, "## Section {i}\n\nParagraph {i} with words.\n\n");
	}
	text.push_str("```\n");
	for i in 0..2000 {
		let _ = writeln!(text, "line {i} of a long code block");
	}
	text.push_str("```\n");
	let mut app = app(&text);
	after(&mut app, 200.0);
	let (top, ..) = window(&mut app);
	assert!(top.starts_with("Section 0\nParagraph 0"), "{:?}", &top[..40]);
	let root = app.md().root();
	app.ui.set_scroll(root, 0.0, 6000.0);
	published(&mut app);
	let (scrolled, lines, _) = window(&mut app);
	assert!(!scrolled.contains("Section 0\n"), "the window left the top");
	let first = lines[0].trim_end();
	assert!(text.contains(first), "{first:?} is document text");
	// The code block: thousands of lines, the window at most its cap.
	app.with(|md, ui, doc| md.goto(ui, doc, text.len() - 400));
	published(&mut app);
	let (code, lines, focus) = window(&mut app);
	assert!(
		code.chars().count() <= stencil_code::limits::A11Y_CHARS,
		"{} chars",
		code.chars().count()
	);
	assert!(lines.len() > 20 && code.contains("line 1990"), "{} lines: {code}", lines.len());
	assert!(!code.contains("line 1000 "), "only the lines on screen");
	assert!(focus.is_some(), "the caret is in the window");
	// One paragraph longer than the cap: the window stops at the cap.
	let mut long = super::app(&"word ".repeat(6000));
	after(&mut long, 200.0);
	let (value, ..) = window(&mut long);
	assert_eq!(value.chars().count(), stencil_code::limits::A11Y_CHARS);
}

#[test]
fn a_pip_morph_defers_reading_and_measuring_until_it_lands() {
	let mut app = app("alpha\n");
	let body = app.ui.body();
	app.ui.add_class(body, "pip-moving");
	after(&mut app, 16.0);
	let rebuilt = app.md().rebuilt();
	// Another window inserts text while the pane morphs.
	let len = app.doc.borrow().text.len();
	let cs = stencil_textbuf::ChangeSet::insert(len, 0, "beta\n\n");
	app.doc.borrow_mut().apply_remote(&cs);
	let mut now = app.ui.now;
	for _ in 0..5 {
		now += 16.0;
		app.ui.take_flush_times();
		app.with(|md, ui, doc| {
			md.tick(ui, doc, now, &mut Vec::new());
		});
		assert_eq!(app.ui.flush_times().laid_out, 0, "the morph's frames measure nothing");
	}
	assert_eq!(app.md().editor.text(), "alpha\n", "the change waits");
	assert_eq!(app.md().rebuilt(), rebuilt, "nothing redrawn");
	app.ui.remove_class(body, "pip-moving");
	after(&mut app, 16.0);
	assert_eq!(app.md().editor.text(), "beta\n\nalpha\n", "read once the morph landed");
	assert!(app.md().rebuilt() > rebuilt);
}

#[test]
fn reading_hides_the_caret_but_still_paints_a_selection() {
	let mut app = app("alpha beta\n");
	goto(&mut app, 2);
	after(&mut app, 16.0);
	assert!(app.md().overlay.borrow().caret.is_some());
	app.with(|md, ui, _| md.set_editable(ui, false));
	after(&mut app, 16.0);
	assert!(app.md().overlay.borrow().caret.is_none());
	app.with(|md, ui, _| md.select(ui, 0, 5));
	after(&mut app, 16.0);
	assert!(!app.md().overlay.borrow().sel.is_empty());
}

#[test]
fn a_glance_shows_no_caret_and_needs_no_frames() {
	let mut app = app("alpha\n");
	let over = app.md().over;
	let now = app.ui.now + 16.0;
	assert!(
		!app.with(|md, ui, doc| md.tick(ui, doc, now, &mut Vec::new())),
		"a focused caret blinks on a timer, not on every frame"
	);
	assert!(app.ui.next_timer_due().is_some(), "it wakes for its next phase");
	let body = app.ui.body();
	app.ui.add_class(body, "pip-glance");
	after(&mut app, 16.0);
	let now = app.ui.now + 600.0;
	assert!(
		!app.with(|md, ui, doc| md.tick(ui, doc, now, &mut Vec::new())),
		"nothing to blink at a glance"
	);
	app.ui.update(now);
	let r = app.ui.rect_now(over).raw();
	assert!(r.w == 0.0 && r.h == 0.0, "the overlay is hidden: {r:?}");
}

#[test]
fn an_ime_composition_shows_marked_text_then_commits_once() {
	let text = "Hello world\n";
	let mut app = app(text);
	goto(&mut app, 5);
	after(&mut app, 16.0);
	let before = app.caret().expect("a caret");
	app.send(InputEvent::Preedit { text: "にほ".into(), cursor: Some((6, 6)) });
	after(&mut app, 16.0);
	let el = app.md().preedit_el.expect("the marked text shows");
	assert_eq!(app.ui.text_content(el), "にほ");
	assert_eq!(app.text(), text, "composing writes nothing");
	let r = app.ui.rect_now(el).raw();
	assert!((r.x - before.x).abs() < 1.0, "at the caret: {r:?} {before:?}");
	app.send(InputEvent::Text("日本".into()));
	after(&mut app, 16.0);
	assert_eq!(app.text(), "Hello日本 world\n");
	assert!(app.md().preedit_el.is_none_or(|el| !app.ui.contains(el)), "the marked text is gone");
	assert_eq!(app.head(), 5 + "日本".len());
}

#[test]
fn the_caret_moves_with_text_a_resize_reflows_in_the_same_frame() {
	let text = format!("Intro\n\n{}\n", "word ".repeat(400));
	let mut app = app(&text);
	goto(&mut app, 1007);
	after(&mut app, 16.0);
	let host = app.ui.children(app.ui.body())[0];
	// A window drag: the pane narrows every frame, moving the centered
	// column, then rewrapping the caret's line.
	for w in [1100, 900, 700, 650, 600] {
		let style = format!("position:absolute;left:0;top:0;width:{w}px;height:800px;display:flex");
		app.ui.set_style(host, &style);
		after(&mut app, 16.0);
		let over = app.md().over;
		let cell = app.md().overlay.borrow().caret.expect("a caret");
		let o = app.ui.rect_now(over).raw();
		let drawn = cell.translate(o.x, o.y);
		let text = app.caret().expect("a caret");
		assert!(
			(drawn.x - text.x).abs() < 0.5 && (drawn.y - text.y).abs() < 0.5,
			"{w} px wide: the caret draws at {drawn:?}, its text is at {text:?}"
		);
	}
}

#[test]
fn the_host_caret_style_shapes_the_caret() {
	let mut app = app("Wide text\n");
	goto(&mut app, 0);
	after(&mut app, 16.0);
	assert_eq!(app.md().overlay.borrow().caret.map(|c| c.w), Some(0.0), "a bar");
	let block = stencil_kit::caret::CursorStyle {
		shape: Some(stencil_kit::caret::CaretShape::Block),
		..stencil_kit::caret::CursorStyle::PLAIN
	};
	app.with(|md, ui, _| md.set_cursor(ui, block));
	after(&mut app, 16.0);
	let w = app.md().overlay.borrow().caret.map_or_default(|c| c.w);
	assert!(w > 6.0, "a block as wide as `W`: {w}");
}

#[test]
fn git_changes_mark_the_margin_and_the_caret_steps_between_them() {
	let base = "- one\n- two\n- three\n- gone\n- four\n";
	let text = "- one\n- TWO\n- three\n- four\n- added\n";
	let mut app = app(text);
	let bases = git::Bases { index: Some(Rope::from(base)), head: None, stage: false };
	app.with(|md, _, _| md.set_git_bases(Some(bases)));
	// The diff runs on a worker; frames land it.
	while !app.with(|md, _, doc| md.changes().settled(doc)) {
		after(&mut app, 16.0);
		std::thread::yield_now();
	}
	after(&mut app, 16.0);
	let kinds: Vec<Kind> = app
		.md()
		.overlay
		.borrow()
		.marks
		.iter()
		.map(|m| m.1)
		.collect();
	assert_eq!(kinds, [Kind::Modified, Kind::Deleted, Kind::Added], "a bar, a wedge, a bar");
	let marks: Vec<_> = app
		.md()
		.overlay
		.borrow()
		.marks
		.iter()
		.map(|m| m.0)
		.collect();
	assert!(marks.is_sorted_by(|a, b| a.y < b.y), "in document order: {marks:?}");
	assert!(marks[0].h > 4.0 && marks[2].h > 4.0, "bars span their blocks: {marks:?}");

	goto(&mut app, 0);
	let mut lines = Vec::new();
	let mut step = |app: &mut App, back: bool| {
		assert!(app.with(|md, ui, doc| md.step_change(ui, doc, back)));
		let head = app.head();
		lines.push(app.doc.borrow().text.byte_to_line(head));
	};
	for _ in 0..4 {
		step(&mut app, false);
	}
	step(&mut app, true);
	assert_eq!(lines, [1, 3, 4, 1, 4], "each change's first line, wrapping both ways");
}

#[test]
fn marks_and_caret_follow_the_text_an_image_load_moves() {
	// 4x300 px, one colour.
	const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x04\x00\x00\x01\x2c\x08\x02\x00\x00\x00\x6b\x1b\x85\xc6\x00\x00\x00\x24\x49\x44\x41\x54\x48\xc7\xed\xc7\xb1\x0d\x00\x00\x08\x03\xa0\xea\xff\x3f\xeb\x68\xe2\x0d\xb0\x51\x93\xd3\x11\x11\x11\x11\x11\x11\x11\x91\x97\x05\x17\x40\x03\x57\xf2\xce\xcd\x3f\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
	let text = "![tall](tall.png)\n\nBelow, edited.\n";
	let mut app = app(text);
	let index = Some(Rope::from(text.replace("edited", "as it was").as_str()));
	app.with(|md, _, _| md.set_git_bases(Some(git::Bases { index, head: None, stage: false })));
	while !app.with(|md, _, doc| md.changes().settled(doc)) {
		after(&mut app, 16.0);
		std::thread::yield_now();
	}
	goto(&mut app, text.find("edited").expect("in the text"));
	after(&mut app, 16.0);

	let block = app.ui.query_all("p").expect("selector");
	let block = block
		.into_iter()
		.find(|&p| app.ui.text_content(p) == "Below, edited.")
		.expect("the changed paragraph");
	let unloaded = app.ui.rect(block).raw().y;
	app.with(|md, ui, _| md.asset(ui, "tall.png", Ok(PNG.into())));
	// The decode runs on a worker; a later frame's tick shows the image.
	let shown = |app: &mut App| app.ui.rect(block).raw().y > unloaded + 100.0;
	let start = std::time::Instant::now();
	while !shown(&mut app) {
		assert!(start.elapsed().as_secs() < 10, "the image never showed");
		after(&mut app, 16.0);
		std::thread::yield_now();
	}

	let block = app.ui.rect(block).raw();
	let col = app.md().col;
	let col = app.ui.rect(col).raw().origin();
	let (mark, cell) = {
		let o = app.md().overlay.borrow();
		let [(mark, Kind::Modified)] = o.marks[..] else {
			panic!("one changed block: {:?}", o.marks.len());
		};
		(mark.translate(col.x, col.y), o.caret.expect("a caret").translate(col.x, col.y))
	};
	assert!(
		(mark.y - block.y).abs() < 0.5 && (mark.h - block.h).abs() < 0.5,
		"the mark draws at {mark:?}, its block is at {block:?}"
	);
	let caret = app.caret().expect("a caret");
	assert!((cell.y - caret.y).abs() < 0.5, "the caret draws at {cell:?}, its text is at {caret:?}");
}

#[test]
fn the_status_summary_names_the_block_and_the_place() {
	let text = "# Title\n\n## Sub\n\nPlain text.\n\n- item\n- [ ] task\n\n> \
	            quoted\n\n```\ncode\n```\n\n| a | b |\n| - | - |\n| c | d |\n";
	let mut app = app(text);
	let at = |app: &mut App, s: &str, k: usize| {
		goto(app, text.find(s).expect("in the text") + k);
		after(app, 16.0);
		app.md().summary().to_owned()
	};
	assert_eq!(at(&mut app, "Title", 2), "Heading 1 · Ln 1, Col 5");
	assert_eq!(at(&mut app, "Sub", 0), "Heading 2 · Ln 3, Col 4");
	assert_eq!(at(&mut app, "Plain", 0), "Text · Ln 5, Col 1");
	assert_eq!(at(&mut app, "item", 0), "List item · Ln 7, Col 3");
	assert_eq!(at(&mut app, "task", 0), "To-do · Ln 8, Col 7");
	assert_eq!(at(&mut app, "quoted", 0), "Quote · Ln 10, Col 3");
	assert_eq!(at(&mut app, "code", 0), "Code · Ln 13, Col 1");
	assert_eq!(at(&mut app, "c |", 0), "Table · Ln 18, Col 3");
	let plain = text.find("Plain").expect("plain");
	app.with(|md, ui, _| md.select(ui, plain, plain + 5));
	after(&mut app, 16.0);
	assert_eq!(app.md().summary(), "Text · 5 selected");
	// Esc (the text system's cancel) selects the block.
	app.send(InputEvent::Command(EditCommand::Cancel));
	after(&mut app, 16.0);
	assert_eq!(app.md().summary(), "1 block selected");
}

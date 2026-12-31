//! The editor in a file view, mounted headless on real layout and driven
//! through the host's input path: a generated 1 MB document types redrawing
//! one block per keystroke, carets map between source offsets and the
//! screen both ways, the ⌘E anchor round-trips to the pixel, scrolling away
//! and back finds the same text, input rules and their undo reach the
//! document, and the caret shows where and as tall as the text it is in.

use std::{cell::RefCell, fmt::Write as _, rc::Rc};

use stencil_code::{CodePolicy, Document, FileMeta, Kind, OpenTarget};
use stencil_markdown::edit::NodeType;
use stencil_textbuf::{Rope, encoding};
use stencil_thread::Wake;
use stencil_ui::{
	EditCommand, InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton, PointerType, TextPos,
	gfx::Rect,
};

mod glue;
mod parity;

use super::{MarkdownEditor, MarkdownHandle, MarkdownNode};
use crate::host::{EditorAction, EditorPolicy};

/// Host-side tracking state recorded from [`EditorAction`]s and policy hooks.
#[derive(Default)]
struct HostState {
	/// Edits the host was told of.
	edited: usize,
	/// The text as the host's edits made it (`None`: untracked): each one
	/// applies only to the text the ones before it made, as a file
	/// replica's do.
	told:   Option<Rope>,
	/// Links the host was asked to open.
	opened: Vec<OpenTarget>,
	/// Times the host was asked for an image picker (it has none).
	picks:  usize,
	/// Times the host was asked for a clipboard image (it says it has one
	/// and leaves the answer to the test).
	pastes: usize,
	/// Times the host was asked to add a language.
	added:  usize,
}

fn on_editor_action(ui: &mut stencil_ui::Document, host: NodeId, action: &EditorAction) -> bool {
	let Some(log) = ui.state::<Rc<RefCell<HostState>>>(host).cloned() else {
		return false;
	};
	let mut log = log.borrow_mut();
	match action {
		EditorAction::Edited(tx) => {
			log.edited += 1;
			if let Some(told) = &mut log.told {
				told.apply(&tx.changes);
			}
			true
		},
		EditorAction::Open { target, .. } => {
			log.opened.push(target.clone());
			true
		},
		EditorAction::AddLanguage => {
			log.added += 1;
			true
		},
		_ => false,
	}
}

/// A host with one Markdown editor over one document (the chrome's tests
/// use it too).
pub(super) struct App {
	/// The UI document.
	pub ui:   stencil_ui::Document,
	/// The container node providing editor/code policies and receiving actions.
	pub host: NodeId,
	/// The mounted Markdown handle.
	pub md:   MarkdownHandle,
	/// The shared text document.
	pub doc:  Rc<RefCell<Document>>,
	/// Tracked host notifications and policy invocations.
	log:      Rc<RefCell<HostState>>,
}

impl App {
	/// The Markdown editor.
	pub fn md(&mut self) -> &mut MarkdownEditor {
		self
			.ui
			.state_mut::<MarkdownNode>(self.md.root())
			.map(|n| &mut n.view)
			.expect("mounted")
	}

	/// Runs `f` with the editor, the UI document, and the text document.
	pub fn with<R>(
		&mut self,
		f: impl FnOnce(&mut MarkdownEditor, &mut stencil_ui::Document, &mut Document) -> R,
	) -> R {
		self
			.md
			.with(&mut self.ui, |ui, md, doc| f(md, ui, doc.expect("doc")))
			.expect("mounted")
	}

	/// The document's text.
	pub fn text(&self) -> String {
		let doc = self.doc.borrow();
		doc.text.text(0..doc.text.len()).into_owned()
	}

	/// Whether the editor holds keyboard focus.
	pub fn editing(&self) -> bool {
		let ed = self.md.view(&self.ui).expect("mounted").editor.root();
		self.ui.focused() == Some(ed)
	}

	/// Sends `event` through the window's input path.
	pub fn send(&mut self, event: InputEvent) {
		self.ui.handle_input(event);
	}

	/// Types `text`.
	pub fn type_text(&mut self, text: &str) {
		self.send(InputEvent::Text(text.to_owned()));
	}

	/// Presses `key` (no modifiers).
	pub fn key(&mut self, key: Key) {
		let mods = Modifiers::default();
		self.send(InputEvent::KeyDown { key, mods, repeat: false, physical: Default::default() });
		self.send(InputEvent::KeyUp { key, mods, physical: Default::default() });
	}

	/// Clicks at viewport (`x`, `y`).
	pub fn click(&mut self, x: f32, y: f32) {
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let button = PointerButton::Primary;
		self.send(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		self.send(InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	/// Moves the pointer to viewport (`x`, `y`), no button down.
	pub fn hover(&mut self, x: f32, y: f32) {
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		self.send(InputEvent::PointerMove { x, y, pointer, mods });
	}

	/// The caret's rect (viewport px), as the overlay draws it.
	pub fn caret(&mut self) -> Option<Rect> {
		self.with(|md, ui, _| md.editor.caret_rect(ui))
	}

	/// The selection head (source offset).
	pub fn head(&mut self) -> usize {
		self.md().selection().head
	}

	/// Edits reported to the host.
	pub fn edited(&self) -> usize {
		self.log.borrow().edited
	}

	/// Starts or clears incremental edit-tracking against `rope`.
	pub fn set_told(&mut self, rope: Option<Rope>) {
		self.log.borrow_mut().told = rope;
	}

	/// Text accumulated from incremental [`EditorAction::Edited`] notifications.
	pub fn told_text(&self) -> String {
		let log = self.log.borrow();
		let told = log.told.as_ref().expect("tracked");
		told.text(0..told.len()).into_owned()
	}

	/// Links the host was asked to open.
	pub fn opened(&self) -> Vec<OpenTarget> {
		self.log.borrow().opened.clone()
	}

	/// Times the host was asked for an image picker.
	pub fn picks(&self) -> usize {
		self.log.borrow().picks
	}

	/// Times the host was asked for a clipboard image.
	pub fn pastes(&self) -> usize {
		self.log.borrow().pastes
	}

	/// Sets whether language menus offer "Add a language…".
	pub fn set_adds(&mut self, on: bool) {
		let mut policy = self
			.ui
			.context::<EditorPolicy>(self.host)
			.cloned()
			.unwrap_or_default();
		policy.adds_languages = on;
		self.ui.provide(self.host, policy);
	}

	/// Times the host was asked to add a language.
	pub fn added(&self) -> usize {
		self.log.borrow().added
	}
}

/// A varied Markdown document of about `bytes` bytes.
fn corpus(bytes: usize) -> String {
	let mut s = String::with_capacity(bytes + 1024);
	let mut i = 0;
	while s.len() < bytes {
		let _ = match i % 9 {
			0 => writeln!(s, "## Section {i}\n"),
			1 => writeln!(
				s,
				"Paragraph {i} with **bold**, *emphasis*, `code`, a [link](https://example.com/{i}) \
				 and more words to wrap across the column width.\n"
			),
			2 => writeln!(
				s,
				"- item {i} one\n- item two with ~~strike~~\n  - nested item\n- [ ] a task\n"
			),
			3 => writeln!(s, "1. first\n2. second\n3. third\n"),
			4 => writeln!(s, "> A quote {i} that goes on\n> for two lines.\n"),
			5 => writeln!(s, "| Name | Value |\n| --- | ---: |\n| a{i} | 1 |\n| b | 2 |\n"),
			6 => {
				writeln!(s, "Inline math $x^{{{}}}$ and an entity &amp; an escape \\* here.\n", i % 7)
			},
			7 => writeln!(s, "```rust\nfn f{i}() -> u32 {{\n    {i}\n}}\n```\n"),
			_ => writeln!(s, "---\n"),
		};
		i += 1;
	}
	s
}

/// A Markdown editor showing `text` in a 1280×800 viewport, focused.
pub(super) fn app(text: &str) -> App {
	let waker: Wake = Wake::Noop;
	let meta =
		FileMeta::new("doc.md", Kind::Markdown, text.len() as u64, encoding::Meta::default(), false);
	let doc = Rc::new(RefCell::new(Document::new(Rope::from(text), meta, &waker)));
	let mut ui = stencil_ui::Document::new();
	stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST]);
	stencil_kit::add_sheets(&mut ui, stencil_markdown_view::SHEETS);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::install(&mut ui);
	stencil_kit::add_sheets(&mut ui, crate::SHEETS);
	ui.set_viewport(1280.0, 800.0, 2.0);
	let body = ui.body();
	let host = ui.create(stencil_ui::Tag::Div);
	ui.set_style(
		host,
		"position:absolute;left:0;top:0;width:1280px;height:800px;display:flex;flex-direction:column",
	);
	ui.append(body, host);
	let log = Rc::new(RefCell::new(HostState::default()));
	ui.set_state(host, Rc::clone(&log));
	ui.receive_action::<EditorAction>(host, on_editor_action);
	ui.provide(host, CodePolicy::default());
	let pick_log = Rc::clone(&log);
	let paste_log = Rc::clone(&log);
	ui.provide(host, EditorPolicy {
		pick_image: Some(Rc::new(move |_, _| {
			pick_log.borrow_mut().picks += 1;
			false
		})),
		paste_image: Some(Rc::new(move |_, _| {
			paste_log.borrow_mut().pastes += 1;
			true
		})),
		link_path: Some(Rc::new(|_, _, path| {
			// The document lives in `/docs`: files there link relative to it.
			path
				.strip_prefix("/docs")
				.ok()
				.map(|p| p.to_string_lossy().into_owned())
		})),
		..EditorPolicy::default()
	});
	let md =
		MarkdownHandle::mount(&mut ui, host, Rc::clone(&doc) as crate::host::EditorSource, waker);
	let mut app = App { ui, host, md, doc, log };
	app.with(|ed, ui, doc| {
		ed.set_editable(ui, true);
		ed.show(ui, doc);
	});
	frame(&mut app, 0.0);
	app.md.focus(&mut app.ui);
	frame(&mut app, 8.0);
	app
}

/// One frame as the window runs it: the view's tick, layout, then the size
/// observers and the view's fit ([`stencil_ui::Document::finish_layout`]).
pub(super) fn frame(app: &mut App, now: f64) {
	app.ui.set_time(now);
	app.md.tick(&mut app.ui, now);
	if let Some(keys) = app.md.keys(&app.ui) {
		if app.editing() {
			app.ui.remove_attr(keys, "hidden");
		} else {
			app.ui.set_attr(keys, "hidden", "");
		}
	}
	app.ui.begin_layout_batch();
	app.ui.update(now);
	let md = app.md;
	app.ui.finish_layout(|ui| {
		md.fit(ui);
	});
}

/// How many nodes are under `node`.
fn descendants(ui: &stencil_ui::Document, node: NodeId) -> usize {
	ui.children(node)
		.iter()
		.map(|&c| 1 + descendants(ui, c))
		.sum()
}

/// Moves the caret to source offset `at`.
pub(super) fn goto(app: &mut App, at: usize) {
	app.with(|md, ui, doc| md.goto(ui, doc, at));
}

#[test]
fn typing_redraws_at_most_one_markdown_block_per_keystroke() {
	let text = corpus(64 << 10);
	let mut app = app(&text);
	frame(&mut app, 16.0);
	let laid_out = app.ui.take_flush_times().laid_out;
	let root = app.md().editor.root();
	let sections = app.ui.children(root).len();
	assert!(sections > 20, "{sections} sections");
	let boxes = descendants(&app.ui, root);
	assert!(
		laid_out < boxes as u64 / 10,
		"only the sections near the viewport lay out ({laid_out} boxes of {boxes})"
	);
	let at = text.find("Paragraph 1 ").expect("a paragraph") + "Paragraph 1".len();
	goto(&mut app, at);
	let mut now = 32.0;
	for k in 0..12 {
		let before = app.md().rebuilt();
		app.type_text(if k % 6 == 5 { " " } else { "x" });
		frame(&mut app, now);
		let after = app.md().rebuilt();
		assert!(after - before <= 1, "keystroke {k} redrew {} blocks", after - before);
		now += 8.0;
	}
	assert_eq!(
		&*app.doc.borrow().text.text(at..at + 12),
		"xxxxx xxxxx ",
		"the text went where the caret was"
	);
	assert_eq!(app.edited(), 12, "the host heard of every keystroke");
}

#[test]
fn carets_map_between_source_and_screen() {
	let text =
		"# Title\n\nSome **bold** and *em* text with a [link](u) and `code`.\n\n- one\n- two\n";
	let mut app = app(text);
	app.with(|md, ui, _| {
		let mut checked = 0;
		for offset in 0..=text.len() {
			let pos = md.editor.pos_of(offset);
			assert_eq!(md.editor.pos_of(md.editor.offset_of(pos)), pos, "offset {offset}");
			let Some(rect) = md.editor.coords_at_pos(ui, pos, 1) else {
				continue;
			};
			let back = md
				.editor
				.view()
				.pos_at_coords(ui, rect.x + 0.25, rect.y + rect.h / 2.0)
				.expect("a position")
				.pos;
			let rect_back = md.editor.coords_at_pos(ui, back, 1).expect("a rect");
			assert!(
				(rect_back.x - rect.x).abs() < 0.5 && (rect_back.y - rect.y).abs() < 0.5,
				"offset {offset} at {rect:?} maps back to {back} at {rect_back:?}"
			);
			checked += 1;
		}
		assert!(checked > 30, "{checked} carets");
	});
}

#[test]
fn the_mode_toggle_anchor_round_trips_to_the_pixel() {
	let text = corpus(200 << 10);
	let mut app = app(&text);
	let at = text.find("Paragraph 100 ").expect("a paragraph") + 3;
	goto(&mut app, at);
	frame(&mut app, 16.0);
	let (a, top) = app.with(|md, ui, _| {
		let a = md.anchor(ui);
		assert_eq!(a.offset, at, "the caret is the anchor");
		(a, md.top_block(ui).0)
	});
	// Somewhere else, then back to the anchor (as after Source mode).
	goto(&mut app, text.len() / 2);
	frame(&mut app, 32.0);
	app.with(|md, ui, doc| md.set_anchor(ui, doc, a));
	frame(&mut app, 48.0);
	app.with(|md, ui, _| {
		let b = md.anchor(ui);
		assert_eq!(b.offset, a.offset);
		assert!((b.y - a.y).abs() < 0.5, "caret at {} then {}", a.y, b.y);
		assert_eq!(md.top_block(ui).0, top, "the same block is at the top");
	});
}

#[test]
fn a_jump_ends_where_its_line_centers_between_two_pixels() {
	let text = corpus(8 << 10);
	let at = text.find("Paragraph 46 ").expect("a paragraph");
	let mut app = app(&text);
	let root = app.md().root();
	app.ui
		.set_style(app.host, "position:absolute;inset:0;display:flex;flex-direction:column");
	let mut now = 16.0;
	let mut caret = |app: &mut App| {
		frame(app, now);
		now += 16.0;
		app.caret().expect("a caret")
	};
	// A pixel of height moves the center by half of one: at one of these two,
	// the line centers over a quarter pixel away from any whole one.
	for h in [800.0, 801.0] {
		app.ui.set_viewport(1280.0, h, 1.0);
		goto(&mut app, at);
		caret(&mut app);
		let line = caret(&mut app);
		let off = line.y + line.h / 2.0 - h / 2.0;
		assert!(off.abs() <= 0.5, "{h} px tall: {off} px off the center");
		// A scroll after the jump is the user's.
		let top = app.ui.node(root).scroll.y;
		app.ui.set_scroll(root, 0.0, top - 200.0);
		let moved = caret(&mut app).y - line.y;
		assert_eq!(moved, 200.0, "{h} px tall: the jump takes the scroll back");
	}
}

#[test]
fn scrolling_away_and_back_finds_the_same_text() {
	let text = corpus(40 << 10);
	let mut app = app(&text);
	let root = app.md().root();
	let mut now = 16.0;
	let mut scroll = |app: &mut App, y: f32| {
		for _ in 0..3 {
			app.ui.set_scroll(root, 0.0, y);
			frame(app, now);
			now += 16.0;
		}
	};
	// The first visit measures the region (estimates give way to real
	// heights); from then on the same scroll shows the same text.
	scroll(&mut app, 6_000.0);
	let there = app.ui.node(root).scroll[1];
	scroll(&mut app, 0.0);
	scroll(&mut app, there);
	let first = app.with(|md, ui, _| md.top_block(ui));
	scroll(&mut app, 20_000.0);
	assert!(app.ui.node(root).scroll[1] > there);
	scroll(&mut app, 0.0);
	scroll(&mut app, there);
	let again = app.with(|md, ui, _| md.top_block(ui));
	assert_eq!(first.0, again.0, "the same block is at the top");
	assert!((first.1 - again.1).abs() < 1.0, "at the same place: {} then {}", first.1, again.1);
}

#[test]
fn edits_elsewhere_keep_the_caret_on_its_text() {
	let text = "alpha\n\nbeta gamma\n";
	let mut app = app(text);
	goto(&mut app, text.find("gamma").expect("gamma"));
	// Another window inserts before it.
	let cs = stencil_textbuf::ChangeSet::insert(text.len(), 0, "zero\n\n");
	app.doc.borrow_mut().apply_remote(&cs);
	frame(&mut app, 16.0);
	let head = app.head();
	assert_eq!(&*app.doc.borrow().text.text(head..head + 5), "gamma");
}

#[test]
fn every_typed_space_moves_the_caret() {
	let text = "First paragraph.\n";
	// At the paragraph's end, then a double space mid-line.
	for at in [text.find('\n').expect("a line end"), "First".len()] {
		let mut app = app(text);
		goto(&mut app, at);
		let mut x = app.caret().expect("a caret").x;
		let mut now = 16.0;
		for k in 1..=3 {
			app.type_text(" ");
			frame(&mut app, now);
			now += 16.0;
			assert_eq!(app.head(), at + k, "the caret is after the typed spaces");
			let moved = app.caret().expect("a caret").x;
			assert!(moved > x + 1.0, "space {k} at {at} moves the caret right: {x} then {moved}");
			x = moved;
		}
	}
}

#[test]
fn a_click_past_a_line_end_lands_at_that_line_end() {
	let text = "# Title\n\nFirst paragraph.\n\n1. Numbered\n2. Lists\n   1. nested and \
	            numbered\n\n> Quoted line.\n\nLast.\n";
	let mut app = app(text);
	let col = app.md().col;
	let col = app.ui.rect_now(col).raw();
	let mut now = 16.0;
	for line in [
		"# Title",
		"First paragraph.",
		"Numbered",
		"Lists",
		"nested and numbered",
		"Quoted line.",
		"Last.",
	] {
		let end = text.find(line).expect("the line") + line.len();
		goto(&mut app, end);
		let rect = app.caret().expect("a caret");
		let y = rect.y + rect.h / 2.0;
		goto(&mut app, 0);
		// Past the text, in the column's padding, and beside the column.
		for x in [rect.x + 40.0, col.x + col.w - 8.0, col.x + col.w + 100.0] {
			app.click(x, y);
			frame(&mut app, now);
			now += 400.0;
			assert_eq!(app.head(), end, "a click at x {x} right of {line:?}");
		}
	}
}

#[test]
fn raw_html_is_text_the_caret_goes_into() {
	let text = "Intro.\n\n<settings>\nA = 1\n</settings>\n\nGet this <b>right</b> now.\n";
	let block = text.find("tings>").expect("in the block");
	let inline = text.find("<b>").expect("inline") + 1;
	for at in [block, text.find("</settings>").expect("the closing tag") + 3, inline] {
		let mut app = app(text);
		goto(&mut app, at);
		let rect = app.caret().expect("a caret in the HTML");
		goto(&mut app, 0);
		app.click(rect.x + 1.0, rect.y + rect.h / 2.0);
		app.ui.run_callbacks();
		frame(&mut app, 16.0);
		assert_eq!(app.head(), at, "a click puts the caret on the character clicked");
		assert!(app.md().editor.state().selection.empty(), "nothing is selected");
	}
	// Typed into, the source changes and stays HTML.
	let mut app = app(text);
	goto(&mut app, block);
	app.type_text("X");
	frame(&mut app, 16.0);
	let after_b = app.text().find("<b>").expect("inline") + 2;
	goto(&mut app, after_b);
	app.type_text("Y");
	frame(&mut app, 32.0);
	assert_eq!(
		app.text(),
		text
			.replacen("tings>", "Xtings>", 1)
			.replacen("<b>", "<bY>", 1)
	);
	let doc = app.md().editor.state().doc.clone();
	assert_eq!(doc.child(1).kind(), NodeType::HtmlBlock);
	assert_eq!(doc.child(1).text_content(), "<setXtings>");
}

/// Numbered and bulleted items read down one text column, and numbers of
/// several digits widen their list instead of leaving its box, also when
/// typing brings the second digit.
#[test]
fn numbered_and_bulleted_lists_share_a_text_column() {
	let left = |app: &mut App, node| app.ui.rect(node).raw().x;
	let texts = |app: &mut App| -> Vec<f32> {
		let items = app.ui.query_all(".mde .li-t").expect("selector");
		items.into_iter().map(|t| left(app, t)).collect()
	};
	let marker = |app: &mut App, item: usize| {
		let li = app.ui.query_all(".mde ol > li").expect("selector")[item];
		let marker = app.ui.children(li)[0];
		left(app, marker)
	};
	let list = |app: &mut App| {
		let ol = app.ui.query_all(".mde ol").expect("selector")[0];
		left(app, ol)
	};

	let mut short = app("1. one\n2. two\n\n- one\n- two\n");
	let columns = texts(&mut short);
	assert_eq!(columns.len(), 4);
	assert!(columns.iter().all(|&x| x == columns[0]), "{columns:?}");
	assert!(marker(&mut short, 0) >= list(&mut short), "a single digit stays in the list");

	for (text, last) in
		[("9. nine\n10. ten\n", 1), ("99. a\n100. b\n", 1), ("9999. a\n10000. b\n", 1)]
	{
		let mut wide = app(text);
		assert!(marker(&mut wide, last) >= list(&mut wide), "{text:?} leaves its list");
	}

	let text = "8. eight\n9. nine\n";
	let mut grown = app(text);
	let narrow = texts(&mut grown)[0];
	goto(&mut grown, text.trim_end().len());
	grown.key(Key::Enter);
	grown.type_text("ten");
	frame(&mut grown, 16.0);
	assert_eq!(grown.text(), "8. eight\n9. nine\n10. ten\n");
	assert!(texts(&mut grown)[0] > narrow, "the new digit widens the list");
	assert!(marker(&mut grown, 2) >= list(&mut grown), "10 stays in the list");
}

#[test]
fn a_finger_pans_taps_the_caret_and_holds_to_select_a_word() {
	let finger = Pointer { kind: PointerType::Touch, id: 2, primary: true, ..Pointer::MOUSE };
	let (button, mods) = (PointerButton::Primary, Modifiers::default());
	let down = |x, y| InputEvent::PointerDown { x, y, button, clicks: 1, pointer: finger, mods };
	let to = |x, y| InputEvent::PointerMove { x, y, pointer: finger, mods };
	let up = |x, y| InputEvent::PointerUp { x, y, button, pointer: finger, mods };
	let range = |app: &mut App| {
		let sel = app.md().selection();
		(sel.anchor.min(sel.head), sel.anchor.max(sel.head))
	};

	// A drag scrolls the document; the caret stays where it was.
	let text = corpus(64 << 10);
	let mut long = app(&text);
	let root = long.md().root();
	let before = range(&mut long);
	long.send(down(400.0, 600.0));
	for k in 1..=10 {
		long.send(to(400.0, 40.0f32.mul_add(-(k as f32), 600.0)));
	}
	long.send(up(400.0, 200.0));
	frame(&mut long, 16.0);
	let scrolled = long.ui.node(root).scroll[1];
	assert!(scrolled >= 300.0, "the drag scrolled the document by {scrolled}");
	assert_eq!(range(&mut long), before, "the drag selected nothing");

	// A tap puts the caret under the finger; a hold selects the word there.
	let text = "Alpha beta gamma.\n";
	let mut short = app(text);
	let beta = text.find("beta").expect("beta");
	goto(&mut short, beta + 2);
	let rect = short.caret().expect("a caret");
	let (x, y) = (rect.x + 1.0, rect.y + rect.h / 2.0);
	goto(&mut short, 0);
	short.send(down(x, y));
	short.send(up(x, y));
	frame(&mut short, 16.0);
	assert_eq!(range(&mut short), (beta + 2, beta + 2), "the tap placed the caret");
	goto(&mut short, 0);
	short.send(down(x, y));
	short
		.ui
		.update(16.0 + stencil_ui::InputTuning::default().long_press_ms);
	short.ui.run_callbacks();
	short.send(up(x, y));
	frame(&mut short, 600.0);
	assert_eq!(range(&mut short), (beta, beta + 4), "the hold selected the word");
}

#[test]
fn a_heading_rule_and_its_backspace_reach_the_document_and_undo() {
	let mut app = app("");
	let mut now = 16.0;
	// Each step its own undo group (typing runs coalesce within a second).
	let mut step = |app: &mut App, act: &dyn Fn(&mut App)| {
		act(app);
		frame(app, now);
		now += 2000.0;
		app.ui.update(now);
		app.text()
	};
	assert_eq!(step(&mut app, &|a| a.type_text("#")), "\\#", "a literal `#`");
	let hash = app.caret().expect("a caret");
	assert_eq!(step(&mut app, &|a| a.type_text(" ")), "# ", "the rule made a heading");
	let heading = app.caret().expect("a caret in the empty heading");
	assert!(heading.h > hash.h + 4.0, "the empty heading's caret is heading-tall: {heading:?}");
	assert_eq!(step(&mut app, &|a| a.key(Key::Backspace)), "\\# ", "⌫ gives the typed text back");
	let back = app.caret().expect("a caret");
	assert!((back.h - hash.h).abs() < 0.5, "a paragraph's caret again: {back:?}");
	assert_eq!(app.head(), 3, "after the space");
	let undo = |a: &mut App| a.send(InputEvent::Command(EditCommand::Undo));
	assert_eq!(step(&mut app, &undo), "# ");
	assert_eq!(step(&mut app, &undo), "\\# ");
	assert_eq!(step(&mut app, &undo), "\\#");
	assert_eq!(step(&mut app, &undo), "");
	let redo = |a: &mut App| a.send(InputEvent::Command(EditCommand::Redo));
	assert_eq!(step(&mut app, &redo), "\\#");
}

#[test]
fn the_caret_shows_where_typing_goes_at_its_lines_height() {
	// The height of a paragraph's caret.
	let mut probe = app("x\n");
	goto(&mut probe, 0);
	let line = probe.caret().expect("a caret").h;
	assert!(line > 10.0, "{line}");
	let same = |r: Rect, what: &str| assert!((r.h - line).abs() < 0.5, "{what}: {r:?}, line {line}");

	let mut app = app("");
	let mut now = 16.0;
	let mut frame_now = |app: &mut App| {
		frame(app, now);
		now += 16.0;
	};
	// An empty note shows a paragraph's caret at once.
	let first = app.caret().expect("the caret of an empty note");
	same(first, "an empty note");
	// ⏎: a second empty paragraph, the caret on the next line.
	app.key(Key::Enter);
	frame_now(&mut app);
	let second = app.caret().expect("a caret after ⏎");
	same(second, "after ⏎");
	assert!(
		second.y > first.y && second.y - first.y < 2.5 * line,
		"directly below: {first:?} then {second:?}"
	);
	// `#` is a literal `#` (no rule yet), then `a`.
	app.type_text("#");
	frame_now(&mut app);
	same(app.caret().expect("a caret after `#`"), "after `#`");
	app.type_text("a");
	frame_now(&mut app);
	same(app.caret().expect("a caret after `#a`"), "after `#a`");
	// `#a` is no heading: written as typed.
	assert!(app.text().trim_end_matches('\n').ends_with("\n#a"), "{:?}", app.text());
	// ⏎ after `#a`: the next line.
	let before = app.caret().expect("a caret");
	app.key(Key::Enter);
	frame_now(&mut app);
	let next = app.caret().expect("a caret after ⏎");
	same(next, "after `#a` ⏎");
	assert!(
		next.y > before.y && next.y - before.y < 2.5 * line,
		"the very next line: {before:?} then {next:?}"
	);
	// `# ` on the fresh line: an empty heading, its caret heading-tall at
	// its line; ⌫ gives a literal `# ` back with a paragraph's caret.
	app.type_text("#");
	app.type_text(" ");
	frame_now(&mut app);
	let heading = app.caret().expect("a caret in the heading");
	assert!(heading.h > line + 4.0, "heading-tall: {heading:?}");
	assert!((heading.y - next.y).abs() < 2.0 * line, "at the heading's line: {heading:?}");
	app.key(Key::Backspace);
	frame_now(&mut app);
	let literal = app.caret().expect("a caret after ⌫");
	same(literal, "after ⌫");
	assert!(literal.x > next.x, "after the space: {literal:?}");
	assert!(app.text().ends_with("\\# \n") || app.text().ends_with("\\# "), "{:?}", app.text());
}

#[test]
fn the_caret_keeps_its_lines_height_along_mixed_inline_content() {
	let text = "Plain text with `inline code`, math $x^2 + y_1$ and **bold** words.\n";
	// Plain; zoomed as Tern zooms its file panes with the font size; and in
	// a narrow column, where the line wraps with the formula on its second
	// line.
	for style in [None, Some("zoom:1.107"), Some("zoom:1.107;flex:none;width:400px")] {
		let mut app = app(text);
		if let Some(style) = style {
			let root = app.md().root();
			app.ui.set_style(root, style);
			frame(&mut app, 16.0);
		}
		line_carets_agree(&mut app, text, style);
	}
}

#[test]
fn the_marked_text_shows_at_the_caret_under_a_zoom() {
	// Tern zooms its file panes with the font size: the composition still
	// draws on the caret's line, as tall as the text there.
	for zoom in ["1", "1.5"] {
		let mut app = app("Some words here.\n\nA second paragraph.\n");
		let root = app.md().root();
		app.ui.set_style(root, format!("zoom:{zoom}"));
		frame(&mut app, 16.0);
		goto(&mut app, 5);
		frame(&mut app, 24.0);
		app.send(InputEvent::Preedit { text: "ceshi".into(), cursor: None });
		frame(&mut app, 32.0);
		app.with(|md, ui, _| {
			let pos = md.editor.preedit().expect("composing").pos;
			let at = md.editor.coords_at_pos(ui, pos, 1).expect("laid out");
			let el = md.preedit_el.expect("the marked text shows");
			let r = ui.rect_now(el).raw();
			assert!(
				(r.x - at.x).abs() < 0.5 && (r.y - at.y).abs() < 0.5 && (r.h - at.h).abs() < 0.5,
				"zoom {zoom}: the marked text at {r:?}, the caret at {at:?}"
			);
			// Its letters draw in that box, not centered in a line many times
			// as tall a few lines further down.
			let letters = ui
				.children(el)
				.first()
				.copied()
				.expect("the marked text's letters");
			let line = ui
				.caret_rect(TextPos::new(ui, letters, 0))
				.expect("laid out");
			assert!(
				(line.y - r.y).abs() < 0.5 && (line.h - r.h).abs() < 0.5,
				"zoom {zoom}: the marked text's line at {line:?}, its box at {r:?}"
			);
		});
	}
}

/// Every caret position on `text`'s lines (one paragraph) has the y and
/// height of the visual line it is on.
fn line_carets_agree(app: &mut App, text: &str, style: Option<&str>) {
	let rects = app.with(|md, ui, _| {
		let mut rects = Vec::new();
		for offset in 0..text.len() - 1 {
			let pos = md.editor.pos_of(offset);
			if let Some(r) = md.editor.coords_at_pos(ui, pos, 1) {
				rects.push((offset, r));
			}
		}
		rects
	});
	assert!(rects.len() > 40, "{} carets", rects.len());
	// Visual lines: runs of carets whose boxes overlap the first's.
	let mut lines: Vec<Vec<(usize, Rect)>> = Vec::new();
	for (offset, r) in rects {
		match lines.last_mut() {
			Some(line) if r.y < line[0].1.y + line[0].1.h * 0.5 => line.push((offset, r)),
			_ => lines.push(vec![(offset, r)]),
		}
	}
	if style.is_some_and(|s| s.contains("width")) {
		assert!(lines.len() > 1, "the narrow column wraps: {lines:?}");
	}
	for line in &lines {
		let (_, first) = line[line.len() / 2];
		let off: Vec<_> = line
			.iter()
			.filter(|(_, r)| (r.h - first.h).abs() >= 0.5 || (r.y - first.y).abs() >= 0.5)
			.map(|&(o, r)| (o, r.y, r.h))
			.collect();
		assert!(
			off.is_empty(),
			"{style:?}: carets off their line's {first:?} (offset, y, h): {off:?}"
		);
	}
}

/// Find in the rendered view: ⌘F, the bar's field, ⌘G and ⇧⏎, over the
/// text the view draws.
mod find {
	use super::*;

	/// `bold` shows in bold text, a link's text and a code block; a link's
	/// hidden target holds it too.
	const SRC: &str =
		"Some **bold** words.\n\nA [link](https://bold.example) to [bold](x.md).\n\n```\nbold\n```\n";

	/// The source ranges of the drawn `bold`s, in order.
	fn drawn() -> [(usize, usize); 3] {
		let at = |s: &str, skip: usize| SRC.find(s).expect(s) + skip;
		[at("**bold**", 2), at("[bold]", 1), at("```\nbold", 4)].map(|s| (s, s + 4))
	}

	/// Presses `key` with ⌘ (and ⇧).
	fn cmd(app: &mut App, key: Key, shift: bool) {
		let mods = Modifiers { primary: true, shift, ..Modifiers::default() };
		app.send(InputEvent::KeyDown { key, mods, repeat: false, physical: Default::default() });
		app.send(InputEvent::KeyUp { key, mods, physical: Default::default() });
	}

	/// The selection (source offsets, low to high).
	fn selected(app: &mut App) -> (usize, usize) {
		let s = app.md().selection();
		(s.anchor.min(s.head), s.anchor.max(s.head))
	}

	/// Opens the bar with ⌘F and types `query` into it.
	fn find(app: &mut App, query: &str) {
		cmd(app, Key::Char('f'), false);
		assert!(app.md().find.is_open(), "⌘F opens the find bar in rendered Markdown");
		app.type_text(query);
		let now = app.ui.now;
		frame(app, now);
	}

	/// The matches counted, once the count finished.
	fn counted(app: &mut App) -> usize {
		let start = std::time::Instant::now();
		let mut now = 100.0;
		while !app.md().find.hits.done {
			assert!(start.elapsed().as_secs() < 30, "the count never finished");
			std::thread::sleep(std::time::Duration::from_millis(1));
			now += 16.0;
			frame(app, now);
		}
		app.md().find.hits.starts.len()
	}

	#[test]
	fn steps_through_the_drawn_text_never_its_hidden_markup() {
		let mut app = app(SRC);
		let m = drawn();
		find(&mut app, "bold");
		assert_eq!(selected(&mut app), m[0], "the first match after the caret, inside `**`");
		let found = app.md().overlay.borrow().found.clone();
		assert_eq!(found.len(), 3, "each match on screen is marked: {found:?}");
		assert_eq!(found.iter().filter(|(_, current)| *current).count(), 1);
		cmd(&mut app, Key::Char('g'), false);
		assert_eq!(selected(&mut app), m[1], "the link's text, not its target");
		cmd(&mut app, Key::Char('g'), false);
		assert_eq!(selected(&mut app), m[2], "the code block's text, not its fence");
		cmd(&mut app, Key::Char('g'), false);
		assert_eq!(selected(&mut app), m[0], "wraps to the first");
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		app.send(InputEvent::KeyDown {
			key:      Key::Enter,
			mods:     shift,
			repeat:   false,
			physical: Default::default(),
		});
		assert_eq!(selected(&mut app), m[2], "⇧⏎ steps back, wrapping");
		assert_eq!(counted(&mut app), 3, "the link target's `bold` is not counted");
	}

	#[test]
	fn markup_alone_finds_nothing() {
		let mut app = app(SRC);
		let before = selected(&mut app);
		find(&mut app, "**");
		assert_eq!(app.md().find.current(), None);
		assert_eq!(selected(&mut app), before, "the selection stays");
		assert_eq!(counted(&mut app), 0);
	}

	/// Clicks `node`.
	fn click(app: &mut App, node: NodeId) {
		let r = app.ui.rect(node).raw();
		app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
		let now = app.ui.now;
		frame(app, now);
	}

	/// Opens the bar on `query` and its replace row on `with` through the
	/// chevron.
	fn replacing(app: &mut App, query: &str, with: &str) {
		find(app, query);
		let bar = app.md().find.nodes();
		let more = app.ui.query_all(".find-more").expect("selector")[0];
		click(app, more);
		assert!(app.ui.rect(bar.replace_row).raw().h > 0.0, "the chevron shows the replace row");
		assert_eq!(app.ui.focused(), Some(bar.replace), "ready to type the replacement");
		app.type_text(with);
	}

	/// Presses ⌥⌘⏎ (Replace All).
	fn replace_all(app: &mut App) {
		let mods = Modifiers { primary: true, alt: true, ..Modifiers::default() };
		app.send(InputEvent::KeyDown {
			key: Key::Enter,
			mods,
			repeat: false,
			physical: Default::default(),
		});
	}

	#[test]
	fn replace_changes_the_match_and_steps_to_the_next() {
		let mut app = app(SRC);
		let rope = app.doc.borrow().text.clone();
		app.set_told(Some(rope));
		replacing(&mut app, "bold", "very bold");
		app.key(Key::Enter);
		let first = SRC.replacen("**bold**", "**very bold**", 1);
		assert_eq!(app.text(), first, "the replacement is bold too");
		let link = first.find("[bold]").expect("link") + 1;
		assert_eq!(selected(&mut app), (link, link + 4), "never the `bold` just written");
		app.key(Key::Enter);
		let second = first.replacen("[bold]", "[very bold]", 1);
		assert_eq!(app.text(), second, "the link keeps its target");
		assert_eq!(app.told_text(), second, "the host was told of each edit");
	}

	#[test]
	fn replace_all_is_one_undo_step_and_keeps_the_rest_of_the_file() {
		let mut app = app(SRC);
		let rope = app.doc.borrow().text.clone();
		app.set_told(Some(rope));
		replacing(&mut app, "bold", "*b*");
		replace_all(&mut app);
		let want = "Some **\\*b\\*** words.\n\nA [link](https://bold.example) to \
		            [\\*b\\*](x.md).\n\n```\n*b*\n```\n";
		assert_eq!(app.text(), want, "escaped where it would read as syntax, never in code");
		assert_eq!(app.told_text(), want);
		assert_eq!(app.edited(), 1);
		super::super::input::history_step(&mut app.ui, app.md.root(), false);
		assert_eq!(app.text(), SRC);
	}

	#[test]
	fn replace_in_selection_leaves_the_rest() {
		let text = "one one\n\none one\n";
		let mut app = app(text);
		app.with(|md, ui, doc| {
			md.select(ui, 0, 7);
			md.open_find(ui, doc, true);
			md.find.set_query(ui, "one");
			md.find.flip(ui, stencil_code::find::FindOption::Within);
			md.find_changed(ui, doc);
		});
		let field = app.md().find.nodes().replace;
		app.ui.focus(field);
		app.type_text("three");
		app.key(Key::Enter);
		assert_eq!(app.text(), "three one\n\none one\n");
		app.key(Key::Enter);
		assert_eq!(app.text(), "three three\n\none one\n", "the selection grew with the edit");
		app.key(Key::Enter);
		assert_eq!(app.text(), "three three\n\none one\n", "no match is left in it");
	}

	#[test]
	fn a_regex_match_holding_an_image_stays() {
		let mut app = app("a ![x](x.png) b\n\na - b\n");
		replacing(&mut app, "a.*b", "$0!");
		app.with(|md, ui, doc| {
			md.find.flip(ui, stencil_code::find::FindOption::Regex);
			md.find_changed(ui, doc);
		});
		replace_all(&mut app);
		assert_eq!(app.text(), "a ![x](x.png) b\n\na - b!\n");
	}

	#[test]
	fn a_read_only_document_offers_no_replace() {
		let mut app = app(SRC);
		app.with(|md, ui, _| md.set_editable(ui, false));
		find(&mut app, "bold");
		let more = app.ui.query_all(".find-more").expect("selector")[0];
		assert_eq!(app.ui.rect(more).raw().w, 0.0, "no chevron");
		replace_all(&mut app);
		assert_eq!(app.text(), SRC);
	}

	#[test]
	fn turning_off_editing_keeps_find_but_hides_the_open_replace_row() {
		let mut app = app(SRC);
		replacing(&mut app, "bold", "new");
		let bar = app.md().find.nodes();
		let more = app.ui.query_all(".find-more").expect("selector")[0];
		app.with(|md, ui, _| md.set_editable(ui, false));
		frame(&mut app, 50.0);
		assert_eq!(app.ui.focused(), Some(bar.query));
		assert_eq!(app.ui.rect(bar.replace_row).raw().h, 0.0);
		assert_eq!(app.ui.rect(more).raw().w, 0.0);
		replace_all(&mut app);
		assert_eq!(app.text(), SRC);
		app.key(Key::Enter);
		assert_eq!(selected(&mut app), drawn()[1]);

		app.with(|md, ui, _| md.set_editable(ui, true));
		frame(&mut app, 100.0);
		click(&mut app, more);
		app.key(Key::Enter);
		assert_eq!(app.text(), SRC.replacen("[bold]", "[new]", 1));
	}

	#[test]
	fn a_match_stays_selected_in_source_mode() {
		let mut app = app(SRC);
		let m = drawn();
		find(&mut app, "bold");
		cmd(&mut app, Key::Char('g'), false);
		let sel = app.md().selection();
		assert_eq!((sel.anchor.min(sel.head), sel.anchor.max(sel.head)), m[1]);
	}

	/// Selecting a match leaves the selection the bar was opened on tinted,
	/// which edits above it move along.
	#[test]
	fn the_selection_searched_stays_tinted_behind_the_match() {
		const SRC: &str = "bold first\n\nbold **one**\n\nbold two\n\nbold last\n";
		let mut app = app(SRC);
		let at = |s: &str| SRC.find(s).expect(s);
		let (from, to) = (at("bold **one"), at("two") + 3);
		app.with(|md, ui, _| md.select(ui, from, to));
		find(&mut app, "bold");
		assert_eq!(selected(&mut app), (from, from + 4));
		// Offsets in the drawn text: `bold first`, then the two lines.
		assert_eq!(app.md().find.scope(), Some(11..28));
		assert_eq!(app.md().overlay.borrow().scope.len(), 2, "a rect per line");
		{
			let mut doc = app.doc.borrow_mut();
			let len = doc.text.len();
			doc.apply_remote(&stencil_textbuf::ChangeSet::insert(len, 0, "new "));
		}
		frame(&mut app, 100.0);
		assert_eq!(app.md().find.scope(), Some(15..32));
	}

	#[test]
	fn use_selection_for_find_takes_the_word_and_esc_closes_the_bar() {
		let mut app = app(SRC);
		let words = SRC.find("words").expect("words");
		goto(&mut app, words + 2);
		super::super::find::use_selection(&mut app.ui, app.md.root());
		app.with(|md, ui, _| {
			assert!(md.find.is_open());
			assert_eq!(md.find.query(ui), "words", "the word at the caret");
		});
		assert_eq!(selected(&mut app), (words, words + 5));
		// The text kept focus: Esc closes the bar before selecting the block.
		app.key(Key::Escape);
		assert!(!app.md().find.is_open());
		assert_eq!(selected(&mut app), (words, words + 5), "the match stays selected");
	}
}

#[test]
fn the_touch_key_strip_nests_and_lifts_the_list_item_keeping_the_keyboard() {
	let mut app = app("- one\n- two\n");
	app.with(|md, ui, _| md.set_touch(ui, true));
	frame(&mut app, 16.0);
	let keys = app.md().keys().expect("a finger's view has the strip");
	assert!(app.ui.attr(keys, "hidden").is_none(), "it shows while the text has the keyboard");
	let two = app.text().find("two").expect("two");
	goto(&mut app, two);
	let [indent, outdent] = app.ui.children(keys)[..] else {
		panic!("⇥ and ⇤");
	};
	let tap = |app: &mut App, node, now| {
		let r = app.ui.rect(node).raw();
		app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
		frame(app, now);
	};
	tap(&mut app, indent, 32.0);
	let nested = app.text();
	assert!(nested.starts_with("- one\n") && nested.contains(" - two"), "nested: {nested:?}");
	assert!(app.editing(), "the keyboard stays in the text");
	tap(&mut app, outdent, 2100.0);
	assert_eq!(app.text(), "- one\n- two\n", "lifted back");
	app.with(|md, ui, _| md.set_touch(ui, false));
	assert!(app.md().keys().is_none(), "a pointer's view has none");
}

#[test]
fn a_link_to_another_files_heading_names_it() {
	let path = |path: &str, line, fragment: Option<&str>| OpenTarget::Path {
		path: path.to_owned(),
		line,
		col: None,
		fragment: fragment.map(str::to_owned),
	};
	assert_eq!(
		super::input::target_of("guide.md#setup-guide"),
		path("guide.md", None, Some("setup-guide"))
	);
	assert_eq!(super::input::target_of("guide.md#3-setup"), path("guide.md", None, Some("3-setup")));
	assert_eq!(super::input::target_of("guide.md#L3"), path("guide.md", Some(3.into()), None));
	assert_eq!(super::input::target_of("guide.md"), path("guide.md", None, None));
}

/// The lines a link names are selected as they render, from the first.
#[test]
fn a_range_of_source_lines_is_selected_as_it_renders() {
	let text = "# One\n\nFirst para.\n\nSecond *para*.\n\nThird.\n";
	let mut app = app(text);
	frame(&mut app, 16.0);
	let at = |s: &str| text.find(s).expect("in the text");
	app.with(|md, ui, doc| md.goto_range(ui, doc, at("First")..at("\n\nThird")));
	let sel = app.md().selection();
	assert_eq!((sel.head, sel.anchor), (at("First"), at("\n\nThird")));
	assert_eq!(app.md().editor.copy_text().as_deref(), Some("First para.\n\nSecond para."));
}

/// GitHub's `<details><summary>…</summary>`, Markdown, `</details>` draws
/// as its summary line, closed: the Markdown up to its `</details>` folds
/// with it, the lone closing tag draws nothing, and a click on the summary
/// opens it (staying open when the block draws again).
#[test]
fn details_spanning_blocks_fold_them_until_the_summary_opens_it() {
	let text = "<details>\n<summary>Click to expand</summary>\n\nHidden **content** \
	            here.\n\n</details>\n\nAfter.\n";
	let mut app = app(text);
	frame(&mut app, 16.0);
	let shut = |app: &App| -> Vec<String> {
		let ui = &app.ui;
		ui.query_all(".md-shut")
			.expect("selector")
			.into_iter()
			.map(|n| ui.text_content(n))
			.collect()
	};
	assert_eq!(shut(&app), ["Hidden content here."]);
	let summary = app.ui.query_all(".md-summary").expect("selector");
	let [summary] = summary[..] else {
		panic!("one summary line: {summary:?}");
	};
	assert_eq!(app.ui.text_content(summary), "Click to expand");
	let rect = app.ui.rect(summary).raw();
	app.click(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
	app.ui.run_callbacks();
	frame(&mut app, 32.0);
	assert!(shut(&app).is_empty(), "the summary opens it");
	assert_eq!(app.text(), text, "toggling edits nothing");
}

#[test]
fn a_change_a_tick_applied_reaches_the_host_before_a_later_keystrokes() {
	let text = "Look: \n";
	let mut app = app(text);
	goto(&mut app, text.len() - 1);
	app.set_told(Some(Rope::from(text)));
	// A change the editor queued outside a handler: the tick puts it in
	// the document and reports it before returning.
	app.with(|md, ui, _| {
		let hooks = super::hooks(ui, md.root);
		let image = stencil_markdown::edit::Image {
			src:   "a.png".into(),
			alt:   String::new(),
			title: None,
			tag:   None,
		};
		md.editor
			.run(
				ui,
				stencil_markdown::edit::commands::blocks::set_image(image),
				&mut md.kit.views(&hooks),
			)
			.expect("the image goes in");
	});
	app.md.tick(&mut app.ui, 16.0);
	assert_eq!(app.text(), "Look: ![](a.png)\n");
	// Before another input or callback, the replica already has this edit.
	assert_eq!(app.told_text(), app.text());
	// A keystroke before callbacks: the host hears both in document order.
	app.type_text("x");
	app.ui.run_callbacks();
	assert_eq!(app.told_text(), app.text());
}

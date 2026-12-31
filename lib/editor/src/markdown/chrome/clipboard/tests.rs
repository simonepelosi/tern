//! The clipboard, the context menu's commands and drops, driven through the
//! host's input path: what lands in the document's text, where the caret
//! goes, what the clipboard holds.

use std::{
	ops::Range,
	path::{Path, PathBuf},
	rc::Rc,
};

use stencil_math::Vec2;
use stencil_ui::{
	BeforeInput, DragData, DragOps, DropOp, EditCommand, HostRequest, InputEvent, Modifiers,
	Pointer, PointerButton,
};

use crate::{
	host::EditorPolicy,
	markdown::{
		menu_command, menu_copy_markdown, menu_diagram,
		tests::{App, app, frame, goto},
	},
};

/// The viewport point of source offset `at` (the middle of its caret).
fn point(app: &mut App, at: usize) -> Vec2 {
	app.with(|md, ui, _| {
		let pos = md.editor.pos_of(at);
		let r = md.editor.coords_at_pos(ui, pos, 1).expect("laid out");
		Vec2::new(r.x, r.y + r.h / 2.0)
	})
}

/// Selects source offsets `anchor..head`.
fn select(app: &mut App, anchor: usize, head: usize) {
	app.with(|md, ui, _| md.select(ui, anchor, head));
}

/// Runs editing command `cmd` through the adapter's input.
fn command(app: &mut App, cmd: EditCommand) {
	app.with(|md, ui, doc| {
		let mut out = Vec::new();
		md.input(ui, doc, &BeforeInput::Command(cmd), &mut out);
	});
	frame(app, 16.0);
}

/// Pastes `text` as the edit context does.
fn paste(app: &mut App, text: &str) {
	app.send(InputEvent::Paste(text.to_owned()));
	frame(app, 16.0);
}

/// What a copy put on the clipboard: its flavors.
#[derive(Debug, Default)]
struct Copied {
	/// The plain text.
	text:     Option<String>,
	/// The Markdown flavor.
	markdown: Option<String>,
	/// The HTML flavor.
	html:     Option<String>,
}

/// What the clipboard holds. Drains the host requests.
fn copied(app: &mut App) -> Copied {
	let mut req = Vec::new();
	app.ui.drain_host_requests(&mut req);
	req.into_iter()
		.rev()
		.find_map(|r| match r {
			HostRequest::Clipboard { text, html, markdown } => {
				Some(Copied { text: Some(text), markdown, html })
			},
			_ => None,
		})
		.unwrap_or_default()
}

/// A system drag carrying `data` enters at (`x`, `y`).
fn drag(app: &mut App, x: f32, y: f32, data: &DragData) {
	let kinds = data.kinds();
	let mods = Modifiers::default();
	app.send(InputEvent::DragEnter { x, y, kinds, allowed: DragOps::ALL, mods });
	app.send(InputEvent::DragOver { x, y, allowed: DragOps::ALL, mods });
	frame(app, 16.0);
}

/// Drags `data` to (`x`, `y`) and drops it there.
fn drop_at(app: &mut App, x: f32, y: f32, data: DragData) {
	drag(app, x, y, &data);
	app.send(InputEvent::Drop { x, y, data, op: DropOp::Copy });
	frame(app, 32.0);
}

/// The drop line's rect when it shows.
fn drop_line(app: &mut App) -> Option<stencil_ui::gfx::Rect> {
	let el = app.md().chrome.clipboard.line?;
	app.ui
		.has_class(el, "on")
		.then(|| app.ui.rect_now(el).raw())
}

#[test]
fn copy_puts_the_selections_text_with_its_markdown_and_html_on_the_clipboard() {
	let text = "Some **bold** words here.\n";
	let mut app = app(text);
	select(&mut app, text.find("**").expect("bold"), text.find(" words").expect("words"));
	command(&mut app, EditCommand::Copy);
	let Copied { text: plain, markdown, html } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some("bold"));
	assert_eq!(markdown.as_deref(), Some("**bold**"));
	assert!(
		html
			.as_deref()
			.is_some_and(|h| h.contains("<strong>bold</strong>")),
		"{html:?}"
	);
	assert_eq!(app.text(), text, "copy changes nothing");
}

#[test]
fn cut_takes_the_selection_out_with_both_flavors() {
	let text = "Alpha *beta* gamma\n";
	let mut app = app(text);
	let from = text.find('*').expect("em");
	select(&mut app, from, from + "*beta*".len());
	command(&mut app, EditCommand::Cut);
	let Copied { text: plain, markdown, html } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some("beta"));
	assert_eq!(markdown.as_deref(), Some("*beta*"));
	assert!(html.as_deref().is_some_and(|h| h.contains("<em>beta</em>")), "{html:?}");
	assert_eq!(app.text(), "Alpha  gamma\n");
	assert_eq!(app.head(), from);
}

#[test]
fn picked_items_copy_whole_in_their_list_and_cut_as_blocks() {
	let text = "1. one\n2. two\n3. three\n\nAfter\n";
	let mut app = app(text);
	// The selection spans items two and three whole.
	select(&mut app, text.find("two").expect("two"), text.find("three").expect("three") + 5);
	command(&mut app, EditCommand::Copy);
	let Copied { text: plain, markdown, html } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some("1. two\n2. three"));
	assert_eq!(markdown.as_deref(), Some("1. two\n2. three"));
	assert!(html.is_some_and(|h| h.contains("<ol>")), "an ordered list in HTML");
	command(&mut app, EditCommand::Cut);
	assert_eq!(app.text(), "1. one\n\nAfter\n", "the items went, not just their text");
}

#[test]
fn copy_takes_the_text_as_drawn_and_copy_as_markdown_its_source() {
	let text = "Run `cargo test` with **care**:\n\n- one\n- two\n";
	let mut app = app(text);
	// From inside the paragraph's first word to the list's end.
	select(&mut app, 1, text.find("two").expect("two") + 3);
	command(&mut app, EditCommand::Copy);
	let Copied { text: plain, markdown, html } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some("un cargo test with care:\n\n• one\n• two"));
	let source = "un `cargo test` with **care**:\n\n- one\n- two";
	assert_eq!(markdown.as_deref(), Some(source), "the Markdown flavor keeps the source");
	assert!(html.is_some_and(|h| h.contains("<code>cargo test</code>")));
	menu_copy_markdown(&mut app.ui, app.md.root());
	let Copied { text: plain, markdown, .. } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some(source), "Copy as Markdown copies the source as text");
	assert_eq!(markdown, None);
}

#[test]
fn double_clicking_inline_code_copies_just_its_text() {
	let text = "Your build is `26B131` today.\n";
	let mut app = app(text);
	let Vec2 { x, y } = point(&mut app, text.find("6B1").expect("code"));
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	for clicks in 1..=2 {
		app.send(InputEvent::PointerDown { x, y, button, clicks, pointer, mods });
		app.send(InputEvent::PointerUp { x, y, button, pointer, mods });
	}
	frame(&mut app, 16.0);
	command(&mut app, EditCommand::Copy);
	let Copied { text: plain, markdown, .. } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some("26B131"));
	assert_eq!(markdown.as_deref(), Some("`26B131`"));
}

#[test]
fn a_selected_block_copies_with_its_syntax() {
	let text = "# Title\n\nBody\n";
	let mut app = app(text);
	goto(&mut app, 3);
	app.with(|md, ui, doc| {
		let mut out = Vec::new();
		super::run(md, ui, doc, &mut out, stencil_markdown::edit::commands::blocks::select_block);
	});
	command(&mut app, EditCommand::Copy);
	let copied = copied(&mut app);
	assert_eq!(copied.text.as_deref(), Some("Title"));
	assert_eq!(copied.markdown.as_deref(), Some("# Title"));
}

/// Opens the context menu at (`x`, `y`).
fn right_click(app: &mut App, x: f32, y: f32) {
	let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
	let button = PointerButton::Secondary;
	app.send(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	app.send(InputEvent::PointerUp { x, y, button, pointer, mods });
	frame(app, 16.0);
}

#[test]
fn the_menus_copy_without_a_selection_copies_the_block_under_it() {
	let text = "Intro\n\n## Second heading\n\n- [ ] a task\n- other\n";
	let mut app = app(text);
	let Vec2 { x, y } = point(&mut app, text.find("heading").expect("heading"));
	right_click(&mut app, x, y);
	assert!(app.md().editor.state().selection.empty());
	menu_command(&mut app.ui, app.md.root(), EditCommand::Copy);
	assert_eq!(copied(&mut app).markdown.as_deref(), Some("## Second heading"));
	let Vec2 { x, y } = point(&mut app, text.find("task").expect("task"));
	right_click(&mut app, x, y);
	menu_command(&mut app.ui, app.md.root(), EditCommand::Copy);
	let item = copied(&mut app);
	assert_eq!(item.text.as_deref(), Some("☐ a task"), "an item, under its box");
	assert_eq!(item.markdown.as_deref(), Some("- [ ] a task"), "an item, in its list");
	assert_eq!(app.text(), text);
}

#[test]
fn copy_mermaid_source_copies_the_diagram_under_the_menu() {
	let src = "graph TD\n  A --> B";
	let text = format!("Intro\n\n```mermaid\n{src}\n```\n\nEnd\n");
	let mut app = app(&text);
	let (pos, rect) = app.with(|md, ui, _| {
		let pos = md.editor.pos_of(text.find("```").expect("fence"));
		let pos = md.editor.state().doc.resolve(pos).before(1);
		let dom = md.editor.view().node_dom(pos).expect("figure");
		(pos, ui.rect_now(dom).raw())
	});
	right_click(&mut app, rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
	assert_eq!(app.md().chrome.clipboard.menu.diagram.as_deref(), Some(src), "at {pos}");
	menu_diagram(&mut app.ui, app.md.root(), true);
	let Copied { text: plain, markdown, html } = copied(&mut app);
	assert_eq!(plain.as_deref(), Some(src));
	assert_eq!((markdown, html), (None, None), "source only, no Markdown or HTML");
	// The menu's Copy without a selection takes the whole fence.
	assert!(app.md().editor.state().selection.empty());
	menu_command(&mut app.ui, app.md.root(), EditCommand::Copy);
	let fence = copied(&mut app);
	assert_eq!(fence.text.as_deref(), Some(src));
	assert_eq!(fence.markdown, Some(format!("```mermaid\n{src}\n```")));
}

#[test]
fn pasted_markdown_becomes_its_blocks_and_marks() {
	let text = "Start here\n";
	let mut app = app(text);
	let pasted = " **bold** and [a link](https://example.com)";
	goto(&mut app, "Start".len());
	paste(&mut app, pasted);
	assert_eq!(app.text(), "Start **bold** and [a link](https://example.com) here\n");
	// The caret ends the link's text (before its closing syntax).
	assert_eq!(app.head(), app.text().find("](").expect("link"));
}

#[test]
fn pasted_blocks_become_blocks() {
	let mut app = app("One\n");
	goto(&mut app, 3);
	paste(&mut app, "\n\n- a\n- b");
	assert!(app.text().contains("- a\n- b"), "{:?}", app.text());
}

#[test]
fn pasted_text_inside_code_is_plain_text() {
	let text = "```\nab\n```\n";
	let mut app = app(text);
	let at = text.find("ab").expect("code") + 1;
	goto(&mut app, at);
	paste(&mut app, "# not a heading\r\n*nor em*");
	assert_eq!(app.text(), "```\na# not a heading\n*nor em*b\n```\n");
	assert_eq!(app.head(), at + "# not a heading\n*nor em*".len());
}

#[test]
fn a_paste_without_text_asks_the_host_for_an_image_it_then_inserts() {
	let text = "Look: \n";
	let mut app = app(text);
	goto(&mut app, "Look: ".len());
	paste(&mut app, "");
	assert_eq!(app.pastes(), 1, "the host was asked for the clipboard's image");
	assert_eq!(app.text(), text, "nothing lands until the host answers");
	let txs = app.with(|md, ui, doc| md.insert_image(ui, doc, "doc-1.png"));
	assert!(!txs.is_empty(), "the host forwards the change");
	assert_eq!(app.text(), "Look: ![](doc-1.png)\n");
	assert_eq!(app.head(), "Look: ![](doc-1.png)".len(), "the caret after the image");
}

#[test]
fn an_image_that_comes_late_goes_where_it_was_pasted() {
	let place = |app: &mut App, name: &str, at: Range<usize>| {
		let txs = app.with(|md, ui, doc| md.insert_image_at(ui, doc, name, at));
		assert!(!txs.is_empty(), "the host forwards the change");
	};
	let text = "One\n\nTwo words\n";
	let two = text.find("Two").expect("two");
	// The caret went to the next paragraph, and stays there.
	let mut app = app(text);
	goto(&mut app, 3);
	let at = app.with(|md, ui, doc| md.paste_range(ui, doc));
	assert_eq!(at, 3..3);
	goto(&mut app, two);
	place(&mut app, "a.png", at);
	assert_eq!(app.text(), "One![](a.png)\n\nTwo words\n");
	assert_eq!(app.head(), app.text().find("Two").expect("two"));
	// Still there: the caret goes after the image.
	goto(&mut app, 0);
	place(&mut app, "b.png", 0..0);
	assert_eq!(app.text(), "![](b.png)One![](a.png)\n\nTwo words\n");
	assert_eq!(app.head(), "![](b.png)".len());
	// Over the text selected at the paste.
	let two = app.text().find("Two").expect("two");
	select(&mut app, two + 3, two);
	let at = app.with(|md, ui, doc| md.paste_range(ui, doc));
	assert_eq!(at, two..two + 3);
	goto(&mut app, 0);
	place(&mut app, "c.png", at);
	assert_eq!(app.text(), "![](b.png)One![](a.png)\n\n![](c.png) words\n");
	assert_eq!(app.head(), 0);
}

#[test]
fn dropped_files_and_urls_land_after_the_block_each_its_own() {
	let text = "First paragraph.\n\nSecond paragraph.\n\nThird.\n";
	let mut app = app(text);
	let Vec2 { x, y } = point(&mut app, text.find("graph.\n\nThird").expect("second") + 4);
	let data = DragData {
		files: vec![PathBuf::from("/docs/img/cat photo.png"), PathBuf::from("/docs/notes.pdf")],
		urls: vec![String::from("https://example.com/a")],
		..DragData::default()
	};
	drag(&mut app, x, y, &data);
	let line = drop_line(&mut app).expect("the drop line shows");
	let Vec2 { y: below, .. } = point(&mut app, text.find("Third").expect("third"));
	assert!(line.y > y && line.y < below, "between the second and third blocks: {line:?}");
	drop_at(&mut app, x, y, data);
	assert_eq!(
		app.text(),
		"First paragraph.\n\nSecond paragraph.\n\n![cat photo](<img/cat photo.png>)\n\n\
		 [notes](notes.pdf)\n\n<https://example.com/a>\n\nThird.\n"
	);
	// The caret ends the autolink's text, before its closing `>`.
	let end = app.text().find(">\n\nThird").expect("third");
	assert_eq!(app.head(), end, "the caret after the last dropped item");
	assert!(drop_line(&mut app).is_none(), "the line goes with the drop");
}

#[test]
fn picked_files_are_linked_in_the_line_at_the_caret_keeping_the_selection() {
	let text = "Look: here\n";
	let mut app = app(text);
	select(&mut app, "Look: ".len(), "Look: here".len());
	let files = ["/docs/notes.pdf", "/docs/img/cat photo.png"].map(PathBuf::from);
	let txs = app.with(|md, ui, doc| md.insert_files_at_caret(ui, doc, &files));
	assert_eq!(txs.len(), 1, "one change for the host to forward");
	assert_eq!(app.text(), "Look: here[notes](notes.pdf)![cat photo](<img/cat photo.png>)\n");
	assert_eq!(app.head(), app.text().trim_end().len(), "the caret after the last one");
}

#[test]
fn a_dropped_files_link_names_it_whatever_characters_its_name_holds() {
	let mut app = app("Top\n");
	let Vec2 { x, y } = point(&mut app, 1);
	let names = [
		"a#1?.png",
		"100%25.pdf",
		"b [1] (2).png",
		"c(3).png",
		"d<4>.png",
		r"e\[5].png",
		"f&copy;.png",
	];
	let files = names.map(|name| Path::new("/docs").join(name)).to_vec();
	drop_at(&mut app, x, y, DragData { files, ..DragData::default() });
	assert_eq!(stencil_markdown::targets(&app.text()), [
		"a%231%3F.png",
		"100%2525.pdf",
		"b [1] (2).png",
		"c(3).png",
		"d%3C4%3E.png",
		r"e\[5].png",
		"f&copy;.png",
	]);
}

#[test]
fn a_drop_of_files_the_host_does_not_take_inserts_nothing() {
	let text = "Top\n";
	let mut app = app(text);
	let root = app.md.root();
	let policy = app
		.ui
		.context::<EditorPolicy>(root)
		.cloned()
		.expect("a policy");
	app.ui.provide(root, EditorPolicy {
		take_files: Some(Rc::new(|_, _, files| files != [Path::new("/docs/a.png")])),
		..policy
	});
	let Vec2 { x, y } = point(&mut app, 1);
	let dropped = |name: &str| DragData {
		files: vec![Path::new("/docs").join(name)],
		urls: vec![String::from("https://example.com/a")],
		..DragData::default()
	};
	drop_at(&mut app, x, y, dropped("a.png"));
	assert_eq!(app.text(), text);
	assert!(drop_line(&mut app).is_none(), "the line goes with the drop");
	drop_at(&mut app, x, y, dropped("b.png"));
	assert_eq!(stencil_markdown::targets(&app.text()), ["b.png", "https://example.com/a"]);
}

#[test]
fn a_drop_on_the_first_half_of_a_block_lands_before_it() {
	let text = "Alpha block.\n\nBeta block.\n";
	let mut app = app(text);
	let Vec2 { x, y } = point(&mut app, text.find("Beta").expect("beta") + 1);
	let data = DragData { files: vec![PathBuf::from("/elsewhere/a.gif")], ..DragData::default() };
	drop_at(&mut app, x, y, data);
	assert_eq!(app.text(), "Alpha block.\n\n![a](/elsewhere/a.gif)\n\nBeta block.\n");
	assert_eq!(app.head(), "Alpha block.\n\n![a](/elsewhere/a.gif)".len());
}

#[test]
fn dropped_text_is_markdown_and_fills_an_empty_block() {
	let text = "Top\n\n\n\nBottom\n";
	let mut app = app(text);
	let Vec2 { x, y } = point(&mut app, "Top\n\n".len());
	let data = DragData { text: Some(String::from("A **strong** idea")), ..DragData::default() };
	drop_at(&mut app, x, y, data);
	assert_eq!(app.text(), "Top\n\nA **strong** idea\n\nBottom\n");
	assert_eq!(app.head(), "Top\n\nA **strong** idea".len());
}

#[test]
fn text_dropped_inside_code_goes_in_as_typed() {
	let text = "```js\nlet a;\n```\n";
	let mut app = app(text);
	let at = text.find(';').expect("semicolon");
	let Vec2 { x, y } = point(&mut app, at);
	let data = DragData { text: Some(String::from(" = *b*")), ..DragData::default() };
	drag(&mut app, x, y, &data);
	let line = drop_line(&mut app).expect("a caret shows where");
	assert!(line.h > line.w, "a caret, not a line: {line:?}");
	drop_at(&mut app, x, y, data);
	assert_eq!(app.text(), "```js\nlet a = *b*;\n```\n");
	assert_eq!(app.head(), at + " = *b*".len());
}

#[test]
fn a_read_only_document_refuses_drops() {
	let text = "Read only.\n";
	let mut app = app(text);
	app.with(|md, ui, _| md.set_editable(ui, false));
	let Vec2 { x, y } = point(&mut app, 4);
	let data = DragData { urls: vec![String::from("https://example.com")], ..DragData::default() };
	drag(&mut app, x, y, &data);
	assert!(drop_line(&mut app).is_none());
	drop_at(&mut app, x, y, data);
	assert_eq!(app.text(), text);
}

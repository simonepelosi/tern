//! The `doc` kind: edits reaching the program after the pause, the echo of
//! its own change keeping the caret, a comment on a selection, orphaned
//! comments and `jump`.

use std::{cell::Cell, fmt::Write, rc::Rc};

use serde_json::{Value, json};
use stencil_markdown_view::{Answer, Hold, OnImage, Picture};
use stencil_math::Vec2;
use stencil_ui::{Document, EditCommand, InputEvent, Key, Modifiers, NodeId, Tag, gfx};
use tern_surface::Output;

use crate::support::Pane;

/// Shows doc `d` with `props` alone in `main`.
fn show(pane: &mut Pane, props: Value) {
	let doc = json!({"id": "d", "k": "doc", "p": props});
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [doc]}]]));
	pane.sync();
}

/// The events queued since the last take.
fn events(pane: &mut Pane) -> Vec<Value> {
	pane
		.view
		.take()
		.into_iter()
		.filter_map(|out| match out {
			Output::Event(ev) => Some(ev),
			_ => None,
		})
		.collect()
}

/// The events named `name` among `evs`.
fn named<'a>(evs: &'a [Value], name: &str) -> Vec<&'a Value> {
	evs.iter().filter(|e| e["ev"] == name).collect()
}

/// Every element under `root` (itself included) that `pred` picks, in tree
/// order.
fn find(pane: &Pane, root: NodeId, pred: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
	let ui = &pane.app.ui;
	let mut out = Vec::new();
	let mut stack = vec![root];
	while let Some(n) = stack.pop() {
		if pred(n) {
			out.push(n);
		}
		stack.extend(ui.children(n).iter().rev());
	}
	out
}

/// Doc `d`'s first element with class `class`.
fn part(pane: &Pane, class: &str) -> NodeId {
	let el = pane.el("d").expect("doc drawn");
	find(pane, el, |n| pane.app.ui.has_class(n, class))[0]
}

/// A point on the first line of the text, near its start.
fn text_start(pane: &mut Pane) -> Vec2 {
	let text = part(pane, "sf-doc-text");
	let r = pane.app.ui.rect(text).raw();
	r.origin() + Vec2::new(2.0, 6.0)
}

/// Double-clicks at `at`.
fn dblclick(pane: &mut Pane, at: Vec2) {
	pane.press(at, 1);
	pane.release(at);
	pane.press(at, 2);
	pane.release(at);
}

/// Types `text` into whatever has focus.
fn type_text(pane: &mut Pane, text: &str) {
	pane.app.ui.handle_input(InputEvent::Text(text.to_owned()));
}

/// Sends editing command `cmd` to whatever has focus.
fn command(pane: &mut Pane, cmd: EditCommand) {
	pane.app.ui.handle_input(InputEvent::Command(cmd));
}

/// Presses `key` with no modifiers.
fn key(pane: &mut Pane, key: Key) {
	pane.app.ui.handle_input(InputEvent::KeyDown {
		key,
		mods: Modifiers::default(),
		repeat: false,
		physical: Default::default(),
	});
}

/// Lets `ms` of document time pass, running the timers due.
fn advance(pane: &mut Pane, ms: f64) {
	pane.now += ms;
	pane.app.ui.update(pane.now);
	pane.app.ui.run_callbacks();
}

/// Double-clicks into the text to edit it, checking the `editing` event.
fn start_editing(pane: &mut Pane) {
	let at = text_start(pane);
	dblclick(pane, at);
	let evs = events(pane);
	let editing = named(&evs, "editing");
	assert_eq!(editing.len(), 1, "{evs:?}");
	assert_eq!(editing[0]["on"], true);
	assert_eq!(editing[0]["id"], "d");
	assert!(pane.app.ui.has_class(pane.el("d").expect("doc"), "editing"));
}

#[test]
fn an_edit_sends_one_change_after_typing_pauses() {
	let mut pane = Pane::new();
	show(&mut pane, json!({"text": "Hello world", "edit": true}));
	start_editing(&mut pane);
	type_text(&mut pane, "X");
	advance(&mut pane, 200.0);
	type_text(&mut pane, "Y");
	advance(&mut pane, 200.0);
	assert!(named(&events(&mut pane), "change").is_empty(), "typing has not paused yet");
	advance(&mut pane, 150.0);
	let evs = events(&mut pane);
	let changes = named(&evs, "change");
	assert_eq!(changes.len(), 1, "{evs:?}");
	let text = changes[0]["text"].as_str().expect("text");
	assert_eq!(text.len(), "Hello world".len() + 2, "{text}");
	assert!(text.contains("XY"), "{text}");
	assert_eq!(changes[0]["id"], "d");
	// Nothing more to send.
	advance(&mut pane, 1000.0);
	assert!(named(&events(&mut pane), "change").is_empty());
}

#[test]
fn a_double_click_edits_without_selecting_a_word() {
	let mut pane = Pane::new();
	show(&mut pane, json!({"text": "Hello world", "edit": true}));
	let at = text_start(&mut pane);
	pane.press(at, 1);
	pane.release(at);
	pane.press(at, 2);
	// What a copy on select would take as the second press lifts.
	assert_eq!(stencil_ui::input::selection_text(&pane.app.ui), "");
	pane.release(at);
	let evs = events(&mut pane);
	assert_eq!(named(&evs, "editing").len(), 1, "{evs:?}");
}

#[test]
fn a_mermaid_fence_draws_its_diagram_and_its_source_while_editing() {
	let mut pane = Pane::new();
	let text = "Flow\n\n```mermaid\ngraph LR\n  A --> B\n```\n";
	show(&mut pane, json!({"text": text, "edit": true}));
	let figures = |pane: &Pane| {
		let el = pane.el("d").expect("doc");
		find(pane, el, |n| pane.app.ui.has_class(n, "mfig")).len()
	};
	assert_eq!(figures(&pane), 1, "reading draws the diagram");
	start_editing(&mut pane);
	assert_eq!(figures(&pane), 0, "editing shows the source");
	let text_el = part(&pane, "sf-doc-text");
	let code = find(&pane, text_el, |n| pane.app.ui.node(n).tag() == Some(Tag::Pre));
	assert_eq!(code.len(), 1);
	key(&mut pane, Key::Escape);
	assert_eq!(figures(&pane), 1, "the diagram is back once editing ends");
}

/// A host whose pictures answer with `picture` as it holds now.
fn host_pictures(picture: &Rc<Cell<Option<(f32, f32)>>>) -> OnImage {
	let picture = Rc::clone(picture);
	Rc::new(move |_: &mut Document, _: &str| -> Answer {
		let size = picture.get().map(|(w, h)| gfx::Size::new(w, h));
		Picture::Loading { size }.into()
	})
}

/// A host whose pictures stay loading, each answer holding `anchor`.
fn host_holding(anchor: &Rc<()>) -> OnImage {
	let anchor = Rc::clone(anchor);
	Rc::new(move |_: &mut Document, _: &str| -> Answer {
		Answer {
			picture: Picture::Loading { size: None },
			hold:    Some(Hold::new(Rc::clone(&anchor))),
		}
	})
}

/// The `span.md-img` elements drawn in the doc's text.
fn pictures(pane: &Pane) -> Vec<NodeId> {
	let text = part(pane, "sf-doc-text");
	find(pane, text, |n| pane.app.ui.has_class(n, "md-img"))
}

/// The picture frames (`img.md-img-frame`) drawn in the doc's text.
fn frames(pane: &Pane) -> Vec<NodeId> {
	let text = part(pane, "sf-doc-text");
	find(pane, text, |n| pane.app.ui.has_class(n, "md-img-frame"))
}

#[test]
fn pictures_draw_as_in_an_md_while_reading_and_as_source_while_editing() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	let text = "Title\n\n![alt](pic.png)\n\n<img src=\"tag.png\" width=\"40\" height=\"40\">\n";
	show(&mut pane, json!({"text": text, "edit": true}));
	let shown = frames(&pane);
	assert_eq!(shown.len(), 2, "both forms are pictures");
	assert_eq!(pane.app.ui.box_size(shown[0]), gfx::Size::new(64.0, 48.0));
	assert_eq!(pane.app.ui.box_size(shown[1]), gfx::Size::new(40.0, 40.0));
	let text_el = part(&pane, "sf-doc-text");
	assert!(!pane.app.ui.text_content(text_el).contains("<img"), "no tag source while reading");

	start_editing(&mut pane);
	assert!(frames(&pane).is_empty(), "editing shows the source");
	let source = pane.app.ui.text_content(text_el);
	assert!(source.contains("<img src=\"tag.png\""), "{source}");

	key(&mut pane, Key::Escape);
	assert_eq!(frames(&pane).len(), 2, "pictures are back once editing ends");
}

#[test]
fn a_double_click_on_a_picture_opens_it_once_and_does_not_start_editing() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "![alt](pic.png)\n\nHello world", "edit": true}));
	let text = part(&pane, "sf-doc-text");
	let pic = find(&pane, text, |n| pane.app.ui.has_class(n, "md-img"))[0];
	let at = pane.app.ui.rect(pic).raw().center();
	pane.view.take();
	// What the engine delivers: press, release and Click, then the second
	// press, release, Click and DblClick.
	dblclick(&mut pane, at);
	let out = pane.view.take();
	let opened: Vec<_> = out
		.iter()
		.filter(|o| matches!(o, Output::Image { .. }))
		.collect();
	assert_eq!(opened.len(), 1, "{out:?}");
	assert!(
		!out
			.iter()
			.any(|o| matches!(o, Output::Event(ev) if ev["ev"] == "editing")),
		"{out:?}"
	);
	assert!(!pane.app.ui.has_class(pane.el("d").expect("doc"), "editing"));
	assert_eq!(frames(&pane).len(), 1, "the picture stays drawn");
	// A double click on text still edits.
	pane.view.take();
	let line = find(&pane, text, |n| {
		pane.app.ui.node(n).tag() == Some(Tag::P) && pane.app.ui.text_content(n) == "Hello world"
	})[0];
	let r = pane.app.ui.rect(line).raw();
	dblclick(&mut pane, Vec2::new(r.x + 4.0, r.center().y));
	let evs = events(&mut pane);
	assert_eq!(named(&evs, "editing").len(), 1, "{evs:?}");
	assert!(frames(&pane).is_empty());
}

#[test]
fn a_picture_is_framed_in_place_when_its_pixels_arrive() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(None));
	pane.images = Some(host_pictures(&size));
	let text = "![alt](pic.png)\n\n<img src=\"tag.png\" width=\"40\" height=\"40\">\n";
	show(&mut pane, json!({"text": text}));
	assert!(frames(&pane).is_empty(), "nothing to frame yet");
	let before = pictures(&pane);
	assert_eq!(before.len(), 2);
	size.set(Some((64.0, 48.0)));
	pane.images_version += 1;
	pane.sync();
	assert_eq!(pictures(&pane), before, "the same elements, filled in");
	let shown = frames(&pane);
	assert_eq!(shown.len(), 2);
	assert_eq!(pane.app.ui.box_size(shown[0]), gfx::Size::new(64.0, 48.0));
	assert_eq!(pane.app.ui.box_size(shown[1]), gfx::Size::new(40.0, 40.0));
}

#[test]
fn a_loading_picture_keeps_the_hosts_hold_until_the_text_drops_it() {
	let mut pane = Pane::new();
	let anchor = Rc::new(());
	pane.images = Some(host_holding(&anchor));
	let base = Rc::strong_count(&anchor);
	let text = "![alt](pic.png)\n\n<img src=\"tag.png\">\n";
	show(&mut pane, json!({"text": text}));
	assert_eq!(Rc::strong_count(&anchor), base + 2, "each loading picture holds it");
	// Decodes landing elsewhere ask again without piling up claims.
	pane.images_version += 1;
	pane.sync();
	assert_eq!(Rc::strong_count(&anchor), base + 2);
	show_text(&mut pane, "no pictures now");
	assert_eq!(Rc::strong_count(&anchor), base, "the claims go with the pictures");
}

/// Sends doc `d` a new `text`.
fn show_text(pane: &mut Pane, text: &str) {
	pane.frame(json!([["set", "d", {"text": text}]]));
	pane.sync();
}

#[test]
fn a_click_on_a_framed_picture_opens_it_and_nothing_else() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "![the alt](pic.png)", "edit": true, "comment": true}));
	let text = part(&pane, "sf-doc-text");
	let pic = find(&pane, text, |n| pane.app.ui.has_class(n, "md-img"))[0];
	pane.view.take();
	pane.click(pic);
	advance(&mut pane, 400.0);
	pane.sync();
	let out = pane.view.take();
	assert_eq!(out.len(), 1, "{out:?}");
	assert!(
		matches!(&out[0], Output::Image { src, name } if src == "pic.png" && name == "the alt"),
		"{out:?}"
	);
	assert!(!pane.app.ui.has_class(pane.el("d").expect("doc"), "editing"));
	assert!(!pane.app.ui.has_class(part(&pane, "sf-doc-bubble"), "on"));
}

#[test]
fn a_picture_opens_on_a_click_once_the_host_has_pixels_for_it() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(None));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "![alt](pic.png)"}));
	let pic = pictures(&pane)[0];
	pane.view.take();
	pane.click(pic);
	let out = pane.view.take();
	assert!(out.is_empty(), "a chip has nothing to show large: {out:?}");
	size.set(Some((64.0, 48.0)));
	pane.images_version += 1;
	pane.sync();
	pane.view.take();
	pane.click(pic);
	let out = pane.view.take();
	assert_eq!(out.len(), 1, "{out:?}");
	assert!(matches!(&out[0], Output::Image { src, .. } if src == "pic.png"), "{out:?}");
}

#[test]
fn a_picture_opens_on_a_click_in_a_doc_nobody_edits() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "![alt](pic.png)"}));
	let pic = pictures(&pane)[0];
	pane.view.take();
	pane.click(pic);
	let out = pane.view.take();
	assert!(
		matches!(out.as_slice(), [Output::Image { src, name }] if src == "pic.png" && name == "alt")
	);
}

#[test]
fn a_picture_in_a_link_does_not_open() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "[![alt](pic.png)](https://x.dev)"}));
	assert_eq!(frames(&pane).len(), 1, "the picture is drawn");
	let pic = pictures(&pane)[0];
	pane.view.take();
	pane.click(pic);
	let out = pane.view.take();
	assert!(!out.iter().any(|o| matches!(o, Output::Image { .. })), "{out:?}");
}

#[test]
fn a_click_on_a_picture_in_a_comment_opens_it_and_leaves_the_comment_alone() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	let comments = json!([{"id": "c1", "quote": "![alt](pic.png)", "at": 0, "note": "Which one?"}]);
	show(&mut pane, json!({"text": "![alt](pic.png) tail", "comment": true, "comments": comments}));
	let card = pane.el("c1").expect("card");
	let pic = pictures(&pane)[0];
	pane.view.take();
	pane.click(pic);
	let out = pane.view.take();
	assert!(matches!(out.as_slice(), [Output::Image { .. }]), "{out:?}");
	assert!(!pane.app.ui.has_class(card, "active"));
}

#[test]
fn which_img_tags_draw_as_pictures() {
	// (source, pictures drawn, source text still showing)
	let forms: [(&str, usize, Option<&str>); 9] = [
		("<img src=\"a.png\" width=\"40\" height=\"40\">", 1, None),
		("<img src=\"a.png\"> <img src=\"b.png\">", 2, None),
		("<img src=\"a.png\">\n<img src=\"b.png\">", 2, None),
		("See <img src=\"a.png\"> here", 1, Some("See")),
		("Some text\n<img src=\"a.png\">", 1, Some("Some text")),
		("<img src=\"a.png\" width=\"40\">", 1, None),
		("<img src=\"a.png\" width=\"50%\" height=\"25%\">", 1, None),
		("<img alt=\"no source\">", 0, Some("<img alt")),
		("<a href=\"https://x.dev\"><img src=\"a.png\"></a>", 0, Some("<a href")),
	];
	for (source, drawn, showing) in forms {
		let mut pane = Pane::new();
		let size = Rc::new(Cell::new(Some((64.0, 48.0))));
		pane.images = Some(host_pictures(&size));
		show(&mut pane, json!({"text": source}));
		assert_eq!(frames(&pane).len(), drawn, "{source}");
		let text = pane.app.ui.text_content(part(&pane, "sf-doc-text"));
		assert!(!text.contains("<img src=") || drawn == 0, "{source}: tag source shows: {text}");
		if let Some(showing) = showing {
			assert!(text.contains(showing), "{source}: {text}");
		}
	}
}

#[test]
fn html_that_is_not_a_picture_keeps_its_source_while_reading() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	let text = "<details>\n<summary>More</summary>\n\nBody\n\n</details>\n\n<div \
	            align=\"center\">\n\n<img src=\"a.png\">\n\n</div>\n";
	show(&mut pane, json!({"text": text}));
	let shown = pane.app.ui.text_content(part(&pane, "sf-doc-text"));
	for tag in
		["<details>", "<summary>More</summary>", "</details>", "<div align=\"center\">", "</div>"]
	{
		assert!(shown.contains(tag), "{tag} in {shown}");
	}
	assert_eq!(frames(&pane).len(), 1, "only the picture between the tags");
}

#[test]
fn a_block_the_program_turns_into_pictures_draws_them() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	show(&mut pane, json!({"text": "<!-- logo -->"}));
	assert!(frames(&pane).is_empty());
	show_text(&mut pane, "<img src=\"a.png\">");
	assert_eq!(frames(&pane).len(), 1);
	let shown = pane.app.ui.text_content(part(&pane, "sf-doc-text"));
	assert!(!shown.contains("<img"), "{shown}");
}

#[test]
fn a_comment_after_a_picture_tints_its_own_words() {
	let mut pane = Pane::new();
	let size = Rc::new(Cell::new(Some((64.0, 48.0))));
	pane.images = Some(host_pictures(&size));
	let text = "![alt](pic.png)\n\nHello world";
	let comments = json!([{"id": "c1", "quote": "world", "at": 23, "note": "Which one?"}]);
	show(&mut pane, json!({"text": text, "comment": true, "comments": comments}));
	let el = pane.el("d").expect("doc");
	let tints = find(&pane, el, |n| pane.app.ui.has_class(n, "sf-doc-hl"));
	assert_eq!(tints.len(), 1);
	let tint = pane.app.ui.rect(tints[0]).raw();
	let text_el = part(&pane, "sf-doc-text");
	let line = find(&pane, text_el, |n| {
		pane.app.ui.node(n).tag() == Some(Tag::P) && pane.app.ui.text_content(n) == "Hello world"
	})[0];
	let line = pane.app.ui.rect(line).raw();
	assert!(
		tint.y >= line.y - 1.0 && tint.y + tint.h <= line.y + line.h + 1.0,
		"{tint:?} in {line:?}"
	);
	assert!(tint.x > line.x + 20.0, "past \"Hello \": {tint:?} in {line:?}");
	assert!(tint.w < line.w * 0.6, "only \"world\": {tint:?} in {line:?}");
}

#[test]
fn escape_ends_editing_and_sends_the_edits_at_once() {
	let mut pane = Pane::new();
	show(&mut pane, json!({"text": "Hello world", "edit": true}));
	start_editing(&mut pane);
	type_text(&mut pane, "Z");
	key(&mut pane, Key::Escape);
	let evs = events(&mut pane);
	assert_eq!(named(&evs, "change").len(), 1, "{evs:?}");
	let editing = named(&evs, "editing");
	assert_eq!(editing.len(), 1, "{evs:?}");
	assert_eq!(editing[0]["on"], false);
	assert!(!pane.app.ui.has_class(pane.el("d").expect("doc"), "editing"));
}

#[test]
fn the_echo_of_a_change_keeps_the_caret() {
	let mut pane = Pane::new();
	show(&mut pane, json!({"text": "Hello world", "edit": true}));
	start_editing(&mut pane);
	type_text(&mut pane, "X");
	advance(&mut pane, 400.0);
	let evs = events(&mut pane);
	let sent = named(&evs, "change")[0]["text"]
		.as_str()
		.expect("text")
		.to_owned();
	// The program takes the change and sends it back as the doc's text.
	pane.frame(json!([["set", "d", {"text": sent, "edit": true}]]));
	pane.sync();
	type_text(&mut pane, "Y");
	advance(&mut pane, 400.0);
	let evs = events(&mut pane);
	let changes = named(&evs, "change");
	assert_eq!(changes.len(), 1, "{evs:?}");
	let text = changes[0]["text"].as_str().expect("text");
	assert!(text.contains("XY"), "the caret stayed after X: {text}");
}

#[test]
fn a_comment_carries_its_quote_and_utf16_offset() {
	let mut pane = Pane::new();
	let text = "é😀 intro\n\nPick the cache layer.";
	show(&mut pane, json!({"text": text, "edit": true, "comment": true}));
	start_editing(&mut pane);
	command(&mut pane, EditCommand::MoveDocEnd { extend: false });
	for _ in 0.."layer.".len() {
		command(&mut pane, EditCommand::MoveLeft { extend: true });
	}
	advance(&mut pane, 400.0);
	pane.sync();
	let bubble = part(&pane, "sf-doc-bubble");
	assert!(pane.app.ui.has_class(bubble, "on"), "a still selection offers the bubble");
	let button = part(&pane, "sf-doc-bubble-comment");
	pane.click(button);
	pane.sync();
	let card = part(&pane, "sf-doc-card");
	assert!(pane.app.ui.has_class(card, "draft"));
	let field = find(&pane, card, |n| pane.app.ui.node(n).tag() == Some(Tag::Textarea))[0];
	assert_eq!(pane.app.ui.focused(), Some(field), "the draft's field takes the keys");
	type_text(&mut pane, "Measure first");
	key(&mut pane, Key::Enter);
	let evs = events(&mut pane);
	let comments = named(&evs, "comment");
	assert_eq!(comments.len(), 1, "{evs:?}");
	let c = comments[0];
	assert_eq!(c["quote"], "layer.");
	// é is one UTF-16 unit, 😀 two.
	assert_eq!(c["at"], 26);
	assert_eq!(c["note"], "Measure first");
	assert_eq!(c["id"], "d");
	// The program holds it: the draft becomes that comment.
	let comments = json!([{"id": "c1", "quote": "layer.", "at": 26, "note": "Measure first"}]);
	pane.frame(
		json!([["set", "d", {"text": text, "edit": true, "comment": true, "comments": comments}]]),
	);
	pane.sync();
	let el = pane.el("d").expect("doc");
	let cards = find(&pane, el, |n| pane.app.ui.has_class(n, "sf-doc-card"));
	assert_eq!(cards.len(), 1);
	assert!(!pane.app.ui.has_class(cards[0], "draft"));
}

#[test]
fn a_narrow_comment_field_stays_visible_when_the_keyboard_takes_space() {
	for max in [json!({"h": "8lines"}), Value::Null] {
		let mut pane = Pane::new();
		pane.phone = true;
		pane.app.ui.set_viewport(390.0, 844.0, 1.0);
		pane.clip(844.0);
		let text = "Select this phrase for a comment.\n\n".repeat(36);
		show(&mut pane, json!({"text": text, "edit": true, "comment": true, "max": max}));

		start_editing(&mut pane);
		command(&mut pane, EditCommand::MoveDocStart { extend: false });
		for _ in "Select".bytes() {
			command(&mut pane, EditCommand::MoveRight { extend: true });
		}
		advance(&mut pane, 400.0);
		pane.sync();
		assert!(pane.app.ui.has_class(part(&pane, "sf-doc-bubble"), "on"));
		let button = part(&pane, "sf-doc-bubble-comment");
		pane.click(button);
		pane.sync();

		pane.app.ui.set_viewport(390.0, 470.0, 1.0);
		pane.clip(470.0);
		pane.sync();
		let field = part(&pane, "sf-doc-field");
		assert_eq!(pane.app.ui.focused(), Some(field));
		let rect = pane.app.ui.rect(field).raw();
		let host = pane.app.ui.rect(pane.host).raw();
		assert!(
			rect.y >= host.y && rect.bottom() <= host.bottom() && rect.h > 0.0,
			"field {rect:?} must fit in {host:?}, max: {max}",
		);
		let point = rect.center();
		assert_eq!(pane.app.ui.hit_test(point.x, point.y), Some(field));

		type_text(&mut pane, "Verify this assumption");
		key(&mut pane, Key::Enter);
		let evs = events(&mut pane);
		let comments = named(&evs, "comment");
		assert_eq!(comments.len(), 1, "{evs:?}");
		assert_eq!(comments[0]["quote"], "Select");
		assert_eq!(comments[0]["note"], "Verify this assumption");
	}
}

#[test]
fn a_comment_whose_quote_is_gone_is_orphaned() {
	let mut pane = Pane::new();
	let comments = json!([
		{"id": "gone", "quote": "removed words", "at": 3, "note": "Still relevant?"},
		{"id": "here", "quote": "world", "at": 6, "note": "Which one?"},
	]);
	show(&mut pane, json!({"text": "Hello world", "comment": true, "comments": comments}));
	pane.sync();
	let el = pane.el("d").expect("doc");
	let ui = &pane.app.ui;
	assert!(ui.has_class(el, "margin"));
	let gone = pane.el("gone").expect("orphan card");
	let here = pane.el("here").expect("anchored card");
	assert!(ui.has_class(gone, "orphan"));
	assert!(!ui.has_class(here, "orphan"));
	let tints = find(&pane, el, |n| pane.app.ui.has_class(n, "sf-doc-hl"));
	assert_eq!(tints.len(), 1, "only the anchored comment tints its quote");
	// Orphans come first in the margin.
	assert!(pane.app.ui.rect(gone).raw().y < pane.app.ui.rect(here).raw().y);
}

/// A program that moves its doc mounts it anew with the jump it made last
/// (omp's plan review, once a comment hides its Contents): the doc stays at
/// its top instead of scrolling back to that heading, and a later jump
/// still scrolls.
#[test]
fn a_doc_mounted_with_a_jump_does_not_replay_it() {
	let mut pane = Pane::new();
	let mut text = String::new();
	for h in 0..4 {
		writeln!(text, "## Part {h}\n").unwrap();
		for p in 0..4 {
			writeln!(text, "Paragraph {p} of part {h} says enough to take a line.\n").unwrap();
		}
	}
	show(&mut pane, json!({"text": text, "max": {"h": "8lines"}, "jump": {"heading": 2, "n": 3}}));
	let scroll = part(&pane, "sf-doc-scroll");
	assert!(pane.app.ui.max_scroll(scroll)[1] > 0.0, "the doc has scrollable content");
	assert_eq!(pane.app.ui.node(scroll).scroll[1], 0.0, "the old jump is not replayed");
	pane.frame(
		json!([["set", "d", {"text": text, "max": {"h": "8lines"}, "jump": {"heading": 1, "n": 4}}]]),
	);
	pane.sync();
	assert!(pane.app.ui.node(scroll).scroll[1] > 0.0, "a new jump scrolls");
}

#[test]
fn jump_scrolls_the_heading_to_the_top() {
	let mut text = String::new();
	for h in 0..4 {
		writeln!(text, "## Part {h}\n").unwrap();
		for p in 0..4 {
			writeln!(text, "Paragraph {p} of part {h} says enough to take a line.\n").unwrap();
		}
	}
	for width in [390.0, 800.0] {
		let mut pane = Pane::new();
		pane.app.ui.set_viewport(width, 600.0, 1.0);
		show(&mut pane, json!({"text": text, "max": {"h": "8lines"}}));
		let doc = pane.el("d").expect("doc");
		let text_el = part(&pane, "sf-doc-text");
		let heads = find(&pane, text_el, |n| pane.app.ui.node(n).tag() == Some(Tag::H2));
		let before = pane.app.ui.rect(heads[2]).raw();
		let view = pane.app.ui.rect(doc).raw();
		assert!(before.y >= view.bottom(), "the target starts below the visible text");

		pane.frame(json!([
			["set", "d", {"text": text, "max": {"h": "8lines"}, "jump": {"heading": 2, "n": 1}}]
		]));
		pane.sync();
		let head = pane.app.ui.rect(heads[2]).raw();
		let view = pane.app.ui.rect(doc).raw();
		assert!((head.y - view.y).abs() < 1.0, "{width}px: heading at {} vs top {}", head.y, view.y);
	}
}

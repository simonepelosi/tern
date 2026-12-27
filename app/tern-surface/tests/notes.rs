//! Text ranges hosts read and mark (`tern_surface::notes`): where a
//! selection lies, by node and source bytes, and notes drawn over ranges
//! that follow the text and hand clicks and hovers back.

use serde_json::json;
use stencil_math::Vec2;
use stencil_term::surface::part::Chat;
use stencil_ui::{NodeId, NodeKind};
use tern_surface::{
	Output,
	notes::{Look, Note, NoteAct, Of, Selected, TextRange},
};

use crate::support::{Pane, apc};

/// A prompt `q` (in `p`) and a reply `r` holding Markdown `m` drawing
/// `markdown` and a `text` node `t`.
fn chat(markdown: &str) -> Pane {
	let mut pane = Pane::new();
	pane.main(&[
		json!({"id": "p", "k": "col", "p": {"chatPart": "prompt"}, "c": [
			{"id": "q", "k": "md", "p": {"text": "Is the build green?"}},
		]}),
		json!({"id": "r", "k": "col", "p": {"chatPart": "reply"}, "c": [
			{"id": "m", "k": "md", "p": {"text": markdown}},
			{"id": "t", "k": "text", "p": {"text": "plain words here"}},
		]}),
	]);
	pane
}

/// The element holding the first text node under `el` reading `text`.
fn holding(pane: &Pane, el: NodeId, text: &str) -> NodeId {
	let ui = &pane.app.ui;
	let mut stack = vec![el];
	while let Some(n) = stack.pop() {
		let node = ui.node(n);
		match &node.kind {
			NodeKind::Text(t) if &**t == text => return ui.parent(n).expect("in an element"),
			NodeKind::Text(_) => {},
			NodeKind::Element(_) => stack.extend(node.children.iter().rev()),
		}
	}
	panic!("no {text:?} drawn");
}

/// Where the selection lies in the pane's view.
fn selection(pane: &Pane) -> Vec<Selected> {
	let surfaces = pane.screen.surfaces();
	let surface = surfaces.live().expect("live surface");
	pane.view.selection(&pane.app.ui, surface)
}

/// Double-clicks the word at `el`'s center.
fn select_word(pane: &mut Pane, el: NodeId) {
	let at = pane.app.ui.rect(el).raw().center();
	pane.press(at, 1);
	pane.release(at);
	pane.press(at, 2);
	pane.release(at);
}

/// The note outputs the view queued since the last take.
fn note_outputs(pane: &mut Pane) -> Vec<(String, NoteAct)> {
	pane
		.view
		.take()
		.into_iter()
		.filter_map(|out| match out {
			Output::Note { owner, id, act } => Some((format!("{owner}/{id}"), act)),
			_ => None,
		})
		.collect()
}

/// Note `id` of plugin `review` over `ranges`, with `badge`.
fn note(id: &str, ranges: Vec<TextRange>, badge: Option<&str>) -> Note {
	Note {
		owner: "review".into(),
		id: id.into(),
		ranges,
		badge: badge.map(str::to_owned),
		..Note::default()
	}
}

/// The viewport boxes of the drawn note marks.
fn marks(pane: &mut Pane) -> Vec<stencil_ui::gfx::Rect> {
	let marks = pane.app.ui.query_all(".sf-note-mark").expect("selector");
	marks
		.into_iter()
		.map(|m| pane.app.ui.rect(m).raw())
		.collect()
}

/// A word selected in rendered Markdown names the Markdown it was drawn
/// from: the bytes inside `**…**`, not the drawn offsets, so the second
/// `hello` of the same message tells apart from the first.
#[test]
fn a_selection_in_markdown_names_its_source_bytes_and_message() {
	let mut pane = chat("Say **hello** to hello.");
	let m = pane.el("m").expect("drawn");
	let bold = holding(&pane, m, "hello");
	select_word(&mut pane, bold);
	assert_eq!(selection(&pane), [Selected {
		range:   TextRange { node: "m".into(), from: 6, to: 11, of: Of::Source },
		kind:    "md",
		text:    "hello".into(),
		message: Some("r".into()),
		part:    Some(Chat::Reply),
		thought: false,
	}]);
}

/// A selection across both messages has a range per node it covers, in
/// document order, each with its message; a `text` node counts what it
/// draws.
#[test]
fn a_selection_across_messages_has_a_range_per_node() {
	let mut pane = chat("All **42** tests pass.");
	let (q, t) = (pane.el("q").expect("drawn"), pane.el("t").expect("drawn"));
	let (from, to) = (pane.app.ui.rect(q).raw(), pane.app.ui.rect(t).raw());
	pane.press(from.origin() + 1.0, 1);
	pane.move_to(to.max() - 1.0);
	pane.release(to.max() - 1.0);
	let parts = selection(&pane);
	let nodes: Vec<(&str, Option<&str>, Option<Chat>, Of)> = parts
		.iter()
		.map(|s| (s.range.node.as_str(), s.message.as_deref(), s.part, s.range.of))
		.collect();
	assert_eq!(nodes, [
		("q", Some("p"), Some(Chat::Prompt), Of::Source),
		("m", Some("r"), Some(Chat::Reply), Of::Source),
		("t", Some("r"), Some(Chat::Reply), Of::Drawn),
	]);
	assert_eq!(parts[1].text, "All **42** tests pass.", "the whole Markdown, syntax kept");
	assert_eq!((parts[1].range.from, parts[1].range.to), (0, 22));
	assert_eq!(parts[2].range.from, 0);
	assert!("plain words here".starts_with(&parts[2].text), "{:?}", parts[2].text);
	// Nothing selected: nothing to say.
	pane.app.ui.clear_selection();
	assert!(selection(&pane).is_empty());
}

/// A note marks its range's line where the text is drawn, never in the
/// text, and moves with it when the pane narrows and the text wraps.
#[test]
fn a_note_marks_its_range_and_follows_a_rewrap() {
	let words = "word ".repeat(30);
	let markdown = format!("{words}**target** end");
	let mut pane = chat(&markdown);
	let from = markdown.find("target").expect("in the source");
	let range = TextRange { node: "m".into(), from, to: from + 6, of: Of::Source };
	pane
		.view
		.set_notes(&mut pane.app.ui, vec![note("t1", vec![range], None)]);
	pane.sync();
	let m = pane.el("m").expect("drawn");
	let target = holding(&pane, m, "target");
	let near = |a: stencil_ui::gfx::Rect, b: stencil_ui::gfx::Rect| {
		(a.x - b.x).abs() < 1.0 && (a.y - b.y).abs() < 2.0 && (a.w - b.w).abs() < 1.0
	};
	let drawn = marks(&mut pane);
	let at = pane.app.ui.rect(target).raw();
	assert_eq!(drawn.len(), 1, "one line");
	assert!(near(drawn[0], at), "{:?} over {at:?}", drawn[0]);
	// Narrower: the words wrap and the target moves; the mark moves with it.
	pane.app.ui.set_viewport(320.0, 600.0, 1.0);
	pane.sync();
	let moved = pane.app.ui.rect(target).raw();
	assert_ne!((moved.x, moved.y), (at.x, at.y), "the target moved");
	let drawn = marks(&mut pane);
	assert_eq!(drawn.len(), 1);
	assert!(near(drawn[0], moved), "{:?} over {moved:?}", drawn[0]);
	// The selection reads as without the note.
	select_word(&mut pane, target);
	assert_eq!(stencil_ui::input::selection_text(&pane.app.ui), "target");
	// Taken off: no marks.
	pane.view.set_notes(&mut pane.app.ui, Vec::new());
	pane.sync();
	assert!(marks(&mut pane).is_empty());
}

/// A range over two lines marks each; one over a node never drawn marks
/// nothing; offsets past the text are cut to it.
#[test]
fn a_note_marks_every_line_it_spans_and_skips_what_is_not_drawn() {
	let mut pane = Pane::new();
	pane.app.ui.set_viewport(240.0, 600.0, 1.0);
	pane.main(&[json!({"id": "t", "k": "text", "p": {
		"text": "one two three four five six seven eight nine ten eleven twelve"}})]);
	let ranges =
		vec![TextRange { node: "t".into(), from: 0, to: 10_000, of: Of::Drawn }, TextRange {
			node: "gone".into(),
			from: 0,
			to:   4,
			of:   Of::Drawn,
		}];
	pane
		.view
		.set_notes(&mut pane.app.ui, vec![Note { look: Look::Underline, ..note("u", ranges, None) }]);
	pane.sync();
	let drawn = marks(&mut pane);
	assert!(drawn.len() >= 2, "a mark per wrapped line: {drawn:?}");
	assert!(drawn.windows(2).all(|w| w[1].y > w[0].y), "{drawn:?}");
}

/// A capped paragraph stays put while its margin loses and regains room
/// for a badge. The note itself never changes.
#[test]
fn a_badge_follows_the_available_margin_on_resize() {
	let mut pane = Pane::new();
	pane.app.ui.set_viewport(850.0, 600.0, 1.0);
	// A plugin surface, not a chat whose paragraphs center on resize.
	pane
		.screen
		.feed(&apc("x", &json!({"id": "s1", "keep": false})));
	pane
		.screen
		.feed(&apc("o", &json!({"id": "s1", "mode": "inline"})));
	pane.app.ui.add_sheet(
		"note.css",
		".sf-region.sf-main { padding: 0 } .sf-main > .sf-md { max-width: 288px }",
	);
	pane.main(&[json!({"id": "m", "k": "md", "p": {"text": "One word"}})]);
	let range = TextRange { node: "m".into(), from: 0, to: 3, of: Of::Source };
	pane
		.view
		.set_notes(&mut pane.app.ui, vec![note("q", vec![range], Some("Question"))]);
	pane.sync();
	let md = pane.el("m").expect("paragraph");
	let badge = pane.app.ui.query_all(".sf-note-badge").expect("selector")[0];
	pane.app.ui.focus(badge);
	let right = pane.app.ui.rect(md).raw().right();
	let initial = pane.app.ui.rect(badge).raw();
	assert!(initial.x >= right);

	pane.app.ui.set_viewport(780.0, 600.0, 1.0);
	pane.sync();
	assert_eq!(pane.app.ui.focused(), Some(badge));
	assert_eq!(pane.app.ui.rect(badge).raw(), initial);

	let at = initial.center();
	pane.move_to(at);
	pane.press(at, 1);
	pane.app.ui.set_viewport(720.0, 600.0, 1.0);
	pane.sync();
	assert!(pane.app.ui.matches(badge, ":hover:active"));
	pane.release(at);
	assert_eq!(note_outputs(&mut pane), [
		("review/q".into(), NoteAct::Enter),
		("review/q".into(), NoteAct::Click),
	]);
	pane.move_to(Vec2::new(1.0, 300.0));
	assert_eq!(note_outputs(&mut pane), [("review/q".into(), NoteAct::Leave)]);
	pane.app.ui.focus(badge);

	pane.screen.feed(&apc(
		"s",
		&json!({
			"sf": "s1", "name": "decoration",
			"css": ".sf-notes::before { content: ''; position: absolute }"
		}),
	));
	pane.sync();
	let narrow = right + 20.0;
	pane.app.ui.set_viewport(narrow, 600.0, 1.0);
	pane.sync();
	assert_eq!(pane.app.ui.focused(), Some(badge));
	let moved = pane.app.ui.rect(badge).raw();
	assert!(moved.right() <= narrow, "{moved:?} clipped at {narrow}");

	pane.screen.feed(&apc(
		"s",
		&json!({
			"sf": "s1", "name": "decoration", "css": null
		}),
	));
	pane.sync();
	let wider = right + 96.0;
	pane.app.ui.set_viewport(wider, 600.0, 1.0);
	pane.sync();
	assert_eq!(pane.app.ui.focused(), Some(badge));
	assert!(pane.app.ui.rect(badge).raw().x >= right, "back in the margin");

	// Double the badge's size but keep the paragraph at its original scale.
	pane.app.ui.set_style(pane.host, "zoom: 2");
	pane.app.ui.set_style(md, "zoom: 0.5");
	pane.sync();
	assert_eq!(pane.app.ui.focused(), Some(badge));
	assert!(pane.app.ui.rect(badge).raw().right() <= wider, "zoomed badge clipped");
}

#[test]
fn a_badge_survives_a_rewrap_but_reflects_replaced_notes() {
	let text =
		"A long sentence that wraps across several lines when the pane gets narrow. ".repeat(3);
	let mut pane = chat(&text);
	pane.app.ui.add_sheet(
		"decoration.css",
		".sf-notes::before, .sf-notes::after { content: ''; position: absolute }",
	);
	let range = TextRange { node: "m".into(), from: 0, to: text.len(), of: Of::Source };
	let first = note("one", vec![range.clone()], Some("First"));
	let mut second = note("two", vec![range], Some("Second"));
	pane
		.view
		.set_notes(&mut pane.app.ui, vec![first, second.clone()]);
	pane.sync();
	let badges = pane.app.ui.query_all(".sf-note-badge").expect("selector");
	let initial = marks(&mut pane);
	pane.app.ui.focus(badges[1]);
	pane.app.ui.set_viewport(320.0, 600.0, 1.0);
	pane.sync();
	let wrapped = marks(&mut pane);
	assert_ne!(wrapped, initial);
	assert_eq!(pane.app.ui.focused(), Some(badges[1]));
	let paint = pane
		.app
		.ui
		.query_all(".sf-note-mark, .sf-note-badge")
		.expect("selector");
	assert_eq!(paint[wrapped.len() / 2], badges[0], "first badge after its own lines");
	assert_eq!(paint.last(), Some(&badges[1]), "second badge above both highlights");
	pane.app.ui.set_viewport(800.0, 600.0, 1.0);
	pane.sync();
	assert_eq!(marks(&mut pane), initial);
	assert_eq!(pane.app.ui.focused(), Some(badges[1]));
	pane.click(badges[1]);
	assert!(note_outputs(&mut pane).contains(&("review/two".into(), NoteAct::Click)));

	second.badge = Some("Updated".into());
	second.tone = Some("warning".into());
	pane.view.set_notes(&mut pane.app.ui, vec![second]);
	pane.sync();
	let updated = pane.app.ui.query_all(".sf-note-badge").expect("selector");
	assert_eq!(updated.len(), 1);
	assert_eq!(pane.app.ui.text_content(updated[0]), "Updated");
	assert!(pane.app.ui.matches(updated[0], "[data-tone=warning]"));
	pane.click(updated[0]);
	assert!(note_outputs(&mut pane).contains(&("review/two".into(), NoteAct::Click)));

	pane.view.set_notes(&mut pane.app.ui, Vec::new());
	pane.sync();
	assert!(
		pane
			.app
			.ui
			.query_all(".sf-note-badge")
			.expect("selector")
			.is_empty()
	);
}

/// Badges of notes on the same line stack down out of each other's way,
/// zoomed too (a larger interface font), where a badge is taller in
/// window px than its CSS height.
#[test]
fn badges_on_the_same_line_stack_without_overlap() {
	for zoom in [1.0, 1.5] {
		badges_stack_at(zoom);
	}
}

fn badges_stack_at(zoom: f32) {
	let mut pane = chat("one two six");
	pane.app.ui.set_style(pane.host, format!("zoom:{zoom}"));
	let notes = [("a", 0), ("b", 4), ("c", 8)]
		.into_iter()
		.map(|(id, from)| {
			let range = TextRange { node: "m".into(), from, to: from + 3, of: Of::Source };
			note(id, vec![range], Some("Question"))
		})
		.collect();
	pane.view.set_notes(&mut pane.app.ui, notes);
	pane.sync();
	let badges = pane.app.ui.query_all(".sf-note-badge").expect("selector");
	assert_eq!(badges.len(), 3);
	for pair in badges.windows(2) {
		let above = pane.app.ui.rect(pair[0]).raw();
		let below = pane.app.ui.rect(pair[1]).raw();
		assert!(above.bottom() < below.y, "zoom {zoom}: {above:?} and {below:?}");
	}
}

/// A click on a note's badge, or a plain one on its text, hands the owner
/// the note; the pointer coming onto it and leaving does too. A click that
/// selects nothing elsewhere hands nothing.
#[test]
fn clicks_and_hovers_reach_the_notes_owner() {
	let mut pane = chat("Say **hello** to hello.");
	let range = TextRange { node: "m".into(), from: 6, to: 11, of: Of::Source };
	pane
		.view
		.set_notes(&mut pane.app.ui, vec![note("q1", vec![range], Some("Question"))]);
	pane.sync();
	let badge = pane.app.ui.query_all(".sf-note-badge").expect("selector");
	assert_eq!(badge.len(), 1);
	let clicks = |pane: &mut Pane| -> Vec<String> {
		note_outputs(pane)
			.into_iter()
			.filter(|(_, act)| *act == NoteAct::Click)
			.map(|(note, _)| note)
			.collect()
	};
	pane.click(badge[0]);
	assert_eq!(clicks(&mut pane), ["review/q1"]);
	let m = pane.el("m").expect("drawn");
	let bold = pane.app.ui.rect(holding(&pane, m, "hello")).raw();
	pane.press(bold.center(), 1);
	pane.release(bold.center());
	assert_eq!(clicks(&mut pane), ["review/q1"]);
	let q = pane.el("q").expect("drawn");
	let elsewhere = pane.app.ui.rect(q).raw().center();
	pane.press(elsewhere, 1);
	pane.release(elsewhere);
	assert!(clicks(&mut pane).is_empty());
	// Hovers: from off the note, onto it, along it and off again.
	pane.move_to(elsewhere);
	note_outputs(&mut pane);
	pane.move_to(bold.center());
	pane.move_to(bold.center() + Vec2::new(1.0, 0.0));
	pane.move_to(elsewhere);
	assert_eq!(note_outputs(&mut pane), [
		("review/q1".into(), NoteAct::Enter),
		("review/q1".into(), NoteAct::Leave),
	]);
}

//! The bubble bar in a file view, driven through the host's input path:
//! when it shows, what its buttons and Turn into do to the document, where
//! it goes in the pane, and its keys.

use std::fmt::Write as _;

use stencil_markdown::edit::commands::core::set_node_selection;
use stencil_math::Size;
use stencil_ui::{EditCommand, InputEvent, Key, Modifiers, Pointer, PointerButton, gfx::Rect};

use super::{MARGIN, place_over, run};
use crate::markdown::tests::{App, app, frame};

/// A test's clock: every frame is 300 ms after the last, so the bar's
/// opening animation has ended when it is measured.
struct Clock(f64);

impl Clock {
	/// Runs a frame.
	fn frame(&mut self, app: &mut App) {
		self.0 += 300.0;
		frame(app, self.0);
	}
}

/// Selects source offsets `anchor..head` and runs frames past the show
/// delay.
fn select(app: &mut App, clock: &mut Clock, anchor: usize, head: usize) {
	app.with(|md, ui, _| md.select(ui, anchor, head));
	clock.frame(app);
	clock.frame(app);
}

/// The bar's rect while it shows.
fn bar(app: &mut App) -> Option<Rect> {
	let root = app.md().chrome.bubble.bar.as_ref()?.root;
	if !app.md().chrome.bubble.shown {
		assert!(app.ui.attr(root, "hidden").is_some(), "a hidden bar is `hidden`");
		return None;
	}
	assert!(app.ui.attr(root, "hidden").is_none());
	Some(app.ui.rect(root).raw())
}

/// The pane the bar stays inside.
fn pane(app: &mut App) -> Rect {
	app.with(|md, ui, _| super::pane(md, ui))
}

/// Asserts `r` lies inside the pane less its margin.
fn assert_inside(app: &mut App, r: Rect) {
	let p = pane(app);
	let eps = 0.5;
	assert!(r.x >= p.x + MARGIN - eps, "left {r:?} in {p:?}");
	assert!(r.right() <= p.right() - MARGIN + eps, "right {r:?} in {p:?}");
	assert!(r.y >= p.y + MARGIN - eps, "top {r:?} in {p:?}");
	assert!(r.bottom() <= p.bottom() - MARGIN + eps, "bottom {r:?} in {p:?}");
}

/// Clicks the center of `node`.
fn click_node(app: &mut App, clock: &mut Clock, node: stencil_ui::NodeId) {
	let r = app.ui.rect(node).raw();
	app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
	clock.frame(app);
}

/// The bar's buttons: Turn into, the marks, Link (no Comment: no host here
/// takes them).
fn buttons(app: &mut App) -> [stencil_ui::NodeId; 6] {
	app.md()
		.chrome
		.bubble
		.bar
		.as_ref()
		.expect("mounted")
		.buttons()
		.as_array()
		.copied()
		.expect("six buttons")
}

/// Presses `key` with `mods`.
fn press(app: &mut App, key: Key, mods: Modifiers) {
	let physical = Default::default();
	app.send(InputEvent::KeyDown { key, mods, repeat: false, physical });
	app.send(InputEvent::KeyUp { key, mods, physical: Default::default() });
}

/// The selection's rects' union (viewport px).
fn selection(app: &mut App) -> Rect {
	app.with(|md, ui, _| {
		let mut rects = Vec::new();
		md.editor.selection_rects(ui, &mut rects);
		rects
			.into_iter()
			.reduce(|a, b| a.union(&b))
			.expect("a drawn selection")
	})
}

#[test]
fn shows_for_a_text_selection_only() {
	let text = "Some words to select.\n\n---\n\n```\nlet code = 1;\n```\n\nMore text.\n";
	let mut app = app(text);
	let mut clock = Clock(8.0);
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "a caret has no bar");
	select(&mut app, &mut clock, 5, 10);
	assert!(bar(&mut app).is_some(), "a text selection shows it");
	select(&mut app, &mut clock, 7, 7);
	assert_eq!(bar(&mut app), None, "collapsing hides it");
	let code = text.find("let").expect("code");
	select(&mut app, &mut clock, code, code + 8);
	assert_eq!(bar(&mut app), None, "not in a code block");
	select(&mut app, &mut clock, 5, 10);
	assert!(bar(&mut app).is_some());
	// The divider after the first paragraph (its 21 characters and two
	// boundary tokens).
	app.with(|md, ui, doc| {
		let mut out = Vec::new();
		assert!(run(md, ui, doc, &mut out, set_node_selection(23)));
		assert!(md.editor.state().selection.is_node());
	});
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "not for a selected node");
	select(&mut app, &mut clock, 5, 10);
	app.with(|md, ui, _| md.set_editable(ui, false));
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "not while read-only");
	app.with(|md, ui, _| md.set_editable(ui, true));
	clock.frame(&mut app);
	clock.frame(&mut app);
	assert!(bar(&mut app).is_some());
	let other = app.ui.create(stencil_ui::Tag::Button);
	let body = app.ui.body();
	app.ui.append(body, other);
	app.ui.focus(other);
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "not while the editor is unfocused");
}

#[test]
fn hides_at_once_when_the_selection_or_focus_goes() {
	let text = "Hide the bar at once.\n";
	let mut app = app(text);
	let mut clock = Clock(8.0);
	let shown = |app: &mut App, clock: &mut Clock| {
		select(app, clock, 5, 8);
		assert!(bar(app).is_some());
	};
	// A click elsewhere in the text: gone before any frame.
	shown(&mut app, &mut clock);
	let r = app.with(|md, ui, _| md.editor.coords_at_pos(ui, 18, 1).expect("laid out"));
	app.click(r.x, r.y + r.h / 2.0);
	assert_eq!(bar(&mut app), None, "a click elsewhere hides it");
	// ⇧← back to a caret.
	shown(&mut app, &mut clock);
	for _ in 0..3 {
		app.send(InputEvent::Command(EditCommand::MoveLeft { extend: true }));
	}
	let sel = app.md().editor.state().selection;
	assert!(sel.empty(), "{sel:?}");
	assert_eq!(bar(&mut app), None, "collapsing hides it");
	// Typing over the selection.
	shown(&mut app, &mut clock);
	app.type_text("x");
	assert_eq!(app.text(), "Hide x bar at once.\n");
	assert_eq!(bar(&mut app), None, "typing hides it");
	// Esc, until the selection changes.
	shown(&mut app, &mut clock);
	press(&mut app, Key::Escape, Modifiers::default());
	assert_eq!(bar(&mut app), None, "Esc hides it");
	clock.frame(&mut app);
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "and it stays hidden");
	select(&mut app, &mut clock, 9, 12);
	assert!(bar(&mut app).is_some(), "a new selection brings it back");
	// A press on the bar itself.
	let root = app.md().chrome.bubble.bar.as_ref().expect("mounted").root;
	let r = app.ui.rect(root).raw();
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	let (x, y) = (r.x + 2.0, r.y + r.h / 2.0);
	app.send(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	app.send(InputEvent::PointerUp { x, y, button, pointer, mods });
	clock.frame(&mut app);
	assert!(bar(&mut app).is_some(), "a press on the bar keeps it");
	assert_eq!(app.ui.focused(), Some(app.md().editor.root()));
	// Focus moving to another control.
	let other = app.ui.create(stencil_ui::Tag::Button);
	app.ui
		.set_style(other, "position:absolute;left:0;top:0;width:20px;height:20px");
	let body = app.ui.body();
	app.ui.append(body, other);
	clock.frame(&mut app);
	app.click(10.0, 10.0);
	assert_eq!(app.ui.focused(), Some(other));
	assert_eq!(bar(&mut app), None, "focus elsewhere hides it");
}

#[test]
fn select_all_then_backspace_hides_it() {
	let mut app = app("One paragraph.\n\nAnother one.\n");
	let mut clock = Clock(8.0);
	app.send(InputEvent::Command(EditCommand::SelectAll));
	clock.frame(&mut app);
	clock.frame(&mut app);
	assert!(bar(&mut app).is_some(), "everything selected shows it");
	app.key(Key::Backspace);
	assert_eq!(app.text().trim(), "");
	assert_eq!(bar(&mut app), None);
}

#[test]
fn a_drag_shows_it_only_once_the_selection_settles() {
	let mut app = app("Drag across these words please.\n");
	let (a, b) = app.with(|md, ui, _| {
		(
			md.editor.coords_at_pos(ui, 1, 1).expect("laid out"),
			md.editor.coords_at_pos(ui, 12, 1).expect("laid out"),
		)
	});
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	let y = a.y + a.h / 2.0;
	let mut now = 100.0;
	frame(&mut app, now);
	app.send(InputEvent::PointerDown { x: a.x + 1.0, y, button, clicks: 1, pointer, mods });
	app.send(InputEvent::PointerMove { x: b.x, y, pointer, mods });
	app.send(InputEvent::PointerUp { x: b.x, y, button, pointer, mods });
	assert!(!app.md().editor.state().selection.empty());
	now += 100.0;
	frame(&mut app, now);
	assert_eq!(bar(&mut app), None, "not while the selection may still change");
	now += 300.0;
	frame(&mut app, now);
	assert!(bar(&mut app).is_some(), "shown once it settled");
}

#[test]
fn mark_buttons_toggle_their_marks_and_show_them_pressed() {
	let mut app = app("Make this bold.\n");
	let mut clock = Clock(8.0);
	select(&mut app, &mut clock, 5, 9);
	let [_, bold, italic, strike, code, _] = buttons(&mut app);
	let cases = [
		(bold, "Make **this** bold.\n"),
		(italic, "Make *this* bold.\n"),
		(strike, "Make ~~this~~ bold.\n"),
	];
	for (button, marked) in cases {
		assert!(!app.ui.has_class(button, "on"));
		click_node(&mut app, &mut clock, button);
		assert_eq!(app.text(), marked);
		assert!(app.ui.has_class(button, "on"), "pressed while its mark is on");
		assert_eq!(
			app.ui
				.attr(button, "aria-pressed")
				.and_then(|v| v.text())
				.as_deref(),
			Some("true")
		);
		assert!(bar(&mut app).is_some(), "the bar stays over the selection");
		click_node(&mut app, &mut clock, button);
		assert_eq!(app.text(), "Make this bold.\n");
		assert!(!app.ui.has_class(button, "on"));
	}
	click_node(&mut app, &mut clock, code);
	assert_eq!(app.text(), "Make `this` bold.\n");
	assert!(app.ui.has_class(code, "on"));
	let focus = app.ui.focused();
	assert_eq!(focus, Some(app.md().editor.root()), "pressing the bar keeps the editor focused");
}

#[test]
fn turn_into_dims_what_does_not_apply() {
	let mut app = app("| a | b |\n| --- | --- |\n| cell text | x |\n");
	let mut clock = Clock(8.0);
	let at = app.text().find("cell").expect("cell");
	select(&mut app, &mut clock, at, at + 4);
	let [turn, ..] = buttons(&mut app);
	click_node(&mut app, &mut clock, turn);
	let items = app.ui.query_all(".mde-turn .mi").expect("selector");
	let dimmed: Vec<_> = items
		.iter()
		.copied()
		.filter(|&i| app.ui.attr(i, "aria-disabled").is_some())
		.collect();
	assert!(!dimmed.is_empty(), "a table cell cannot become every kind");
	let before = app.text();
	click_node(&mut app, &mut clock, dimmed[0]);
	assert_eq!(app.text(), before, "a dimmed kind does nothing");
}

#[test]
fn turn_into_changes_the_block() {
	let mut app = app("Plain words here.\n\nNext.\n");
	let mut clock = Clock(8.0);
	select(&mut app, &mut clock, 6, 11);
	let [turn, ..] = buttons(&mut app);
	let label = app
		.md()
		.chrome
		.bubble
		.bar
		.as_ref()
		.expect("mounted")
		.turn_label;
	assert_eq!(app.ui.text_content(label), "Text");
	click_node(&mut app, &mut clock, turn);
	let menu = app.md().chrome.bubble.menu.expect("the menu opens");
	assert!(menu.is_open(&app.ui));
	let items = app.ui.query_all(".mde-turn .mi").expect("selector");
	assert_eq!(items.len(), 10);
	let checked: Vec<String> = items
		.iter()
		.filter(|&&i| {
			app.ui
				.attr(i, "aria-checked")
				.and_then(|v| v.text())
				.as_deref()
				== Some("true")
		})
		.map(|&i| app.ui.text_content(i))
		.collect();
	assert_eq!(checked, ["Text"], "the selection's kind is checked");
	let menu_rect = app.ui.rect(menu.root).raw();
	assert_inside(&mut app, menu_rect);
	let h1 = items
		.iter()
		.copied()
		.find(|&i| app.ui.text_content(i) == "Heading 1")
		.expect("Heading 1");
	click_node(&mut app, &mut clock, h1);
	assert_eq!(app.text(), "# Plain words here.\n\nNext.\n");
	assert!(!menu.is_open(&app.ui), "choosing closes the menu");
	assert_eq!(app.ui.text_content(label), "Heading 1");
	assert!(bar(&mut app).is_some(), "the selection keeps its bar");
	click_node(&mut app, &mut clock, turn);
	let quote = app
		.ui
		.query_all(".mde-turn .mi")
		.expect("selector")
		.into_iter()
		.find(|&i| app.ui.text_content(i) == "Quote")
		.expect("Quote");
	click_node(&mut app, &mut clock, quote);
	assert_eq!(app.text(), "> Plain words here.\n\nNext.\n", "out of the heading, into a quote");
	assert_eq!(app.ui.text_content(label), "Quote");
}

#[test]
fn the_bar_stays_inside_the_pane() {
	let mut text = String::from("First line words.\n\n");
	for i in 0..60 {
		let _ = write!(text, "Paragraph {i} with some words in it.\n\n");
	}
	let mut app = app(&text);
	let mut clock = Clock(8.0);
	// Top: no room above the first line, so it opens below.
	select(&mut app, &mut clock, 6, 10);
	let r = bar(&mut app).expect("shown");
	let sel = selection(&mut app);
	assert!(r.y >= sel.bottom(), "flipped below the selection: {r:?} {sel:?}");
	let root = app.md().chrome.bubble.bar.as_ref().expect("mounted").root;
	assert!(app.ui.has_class(root, "below"));
	assert_inside(&mut app, r);
	// Mid-document: above, centered on the selection.
	let mid = text.find("Paragraph 10 ").expect("mid") + 10;
	select(&mut app, &mut clock, mid, mid + 2);
	let r = bar(&mut app).expect("shown");
	let sel = selection(&mut app);
	assert!(r.bottom() <= sel.y, "above the selection: {r:?} {sel:?}");
	assert!((r.center().x - sel.center().x).abs() < 1.0, "centered");
	assert_inside(&mut app, r);
	// Bottom: a selection on the pane's last line still gets the whole bar.
	let p = pane(&mut app);
	let off = app.with(|md, ui, _| {
		let at = md
			.editor
			.view()
			.pos_at_coords(ui, sel.x, p.bottom() - 12.0)
			.expect("a line at the bottom")
			.pos;
		md.editor.offset_of(at)
	});
	select(&mut app, &mut clock, off, off + 3);
	let r = bar(&mut app).expect("shown");
	assert_inside(&mut app, r);
	// Everything selected fills the pane: the bar stays in it.
	app.send(InputEvent::Command(EditCommand::SelectAll));
	clock.frame(&mut app);
	clock.frame(&mut app);
	let r = bar(&mut app).expect("shown");
	assert_inside(&mut app, r);
	// Scrolled out of view: hidden; back: shown again.
	select(&mut app, &mut clock, 6, 10);
	let root = app.md().root;
	app.ui.set_scroll(root, 0.0, 2000.0);
	clock.frame(&mut app);
	app.with(|md, ui, _| super::scrolled(md, ui));
	// The bar measures the scrolled selection once the frame is laid out,
	// before it paints.
	clock.frame(&mut app);
	assert_eq!(bar(&mut app), None, "the selection is out of view");
	app.ui.set_scroll(root, 0.0, 0.0);
	clock.frame(&mut app);
	app.with(|md, ui, _| super::scrolled(md, ui));
	assert!(bar(&mut app).is_some(), "back in view");
}

#[test]
fn the_bar_shifts_inside_a_narrow_pane() {
	let mut app = app("A line that runs on and on until it wraps around the column end.\n");
	let host = app.ui.children(app.ui.body())[0];
	app.ui
		.set_style(host, "position:absolute;left:0;top:0;width:360px;height:800px;display:flex");
	let mut clock = Clock(8.0);
	clock.frame(&mut app);
	// The last word of the first visual line, at the column's right edge.
	let off = app.with(|md, ui, _| {
		let start = md.editor.coords_at_pos(ui, 1, 1).expect("laid out");
		let text = ui.rect_now(md.editor.root()).raw();
		let at = md
			.editor
			.view()
			.pos_at_coords(ui, text.right() - 4.0, start.y + start.h / 2.0)
			.expect("a position")
			.pos;
		md.editor.offset_of(at)
	});
	select(&mut app, &mut clock, off - 2, off);
	let r = bar(&mut app).expect("shown");
	let sel = selection(&mut app);
	assert!(sel.right() > r.right() - r.w / 2.0, "the centered place would overflow");
	assert_inside(&mut app, r);
}

#[test]
fn a_selection_filling_the_pane_puts_the_bar_over_it() {
	let pane = Rect::new(0.0, 100.0, 600.0, 400.0);
	let p = place_over(Rect::new(50.0, 100.0, 500.0, 400.0), Size::new(240.0, 36.0), pane);
	assert!(p.y >= pane.y + MARGIN && p.y + 36.0 <= pane.bottom() - MARGIN, "{p:?}");
	assert_eq!(p.x, 50.0 + 250.0 - 120.0, "centered");
}

#[test]
fn hides_while_dragging_and_holds_still_while_composing() {
	let mut app = app("Drag across these words please.\n");
	let mut clock = Clock(8.0);
	let (a, b) = app.with(|md, ui, _| {
		(
			md.editor.coords_at_pos(ui, 1, 1).expect("laid out"),
			md.editor.coords_at_pos(ui, 12, 1).expect("laid out"),
		)
	});
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	let y = a.y + a.h / 2.0;
	app.send(InputEvent::PointerDown { x: a.x + 1.0, y, button, clicks: 1, pointer, mods });
	app.send(InputEvent::PointerMove { x: b.x, y, pointer, mods });
	clock.frame(&mut app);
	assert!(!app.md().editor.state().selection.empty(), "the drag selected text");
	assert_eq!(bar(&mut app), None, "hidden while dragging");
	app.send(InputEvent::PointerUp { x: b.x, y, button, pointer, mods });
	clock.frame(&mut app);
	assert!(bar(&mut app).is_some(), "shown once the drag ends");
	app.send(InputEvent::Preedit { text: "ka".into(), cursor: None });
	clock.frame(&mut app);
	assert!(app.md().editor.preedit().is_some());
	assert!(bar(&mut app).is_some(), "a composition leaves it as it is");
}

#[test]
fn the_keyboard_reaches_and_leaves_the_bar() {
	let mut app = app("Keys reach the bar.\n");
	let mut clock = Clock(8.0);
	select(&mut app, &mut clock, 5, 10);
	let [turn, bold, italic, ..] = buttons(&mut app);
	let alt = Modifiers { alt: true, ..Modifiers::default() };
	press(&mut app, Key::Tab, alt);
	clock.frame(&mut app);
	assert_eq!(app.ui.focused(), Some(turn), "⌥Tab focuses Turn into");
	press(&mut app, Key::Left, Modifiers::default());
	assert_eq!(app.ui.focused(), Some(turn), "← stops at the first button");
	press(&mut app, Key::Right, Modifiers::default());
	assert_eq!(app.ui.focused(), Some(bold));
	press(&mut app, Key::Enter, Modifiers::default());
	clock.frame(&mut app);
	assert_eq!(app.text(), "Keys **reach** the bar.\n", "⏎ presses Bold");
	assert!(bar(&mut app).is_some(), "the bar stays while focused");
	press(&mut app, Key::Right, Modifiers::default());
	assert_eq!(app.ui.focused(), Some(italic));
	assert_eq!(
		app.ui
			.attr(italic, "tabindex")
			.and_then(|v| v.text())
			.as_deref(),
		Some("0")
	);
	press(&mut app, Key::Backspace, Modifiers::default());
	clock.frame(&mut app);
	assert_eq!(app.text(), "Keys **reach** the bar.\n", "keys on the bar leave the text alone");
	press(&mut app, Key::Escape, Modifiers::default());
	clock.frame(&mut app);
	assert_eq!(app.ui.focused(), Some(app.md().editor.root()), "Esc goes back to the editor");
	assert!(bar(&mut app).is_some(), "the selection keeps its bar");
	press(&mut app, Key::Tab, alt);
	press(&mut app, Key::Down, Modifiers::default());
	clock.frame(&mut app);
	let menu = app.md().chrome.bubble.menu.expect("↓ opens Turn into");
	assert!(menu.is_open(&app.ui));
	press(&mut app, Key::Escape, Modifiers::default());
	clock.frame(&mut app);
	assert!(!menu.is_open(&app.ui));
	assert_eq!(app.ui.focused(), Some(turn), "Esc gives focus back to Turn into");
}

//! The link card in a mounted editor: the hover delay, hiding on leave,
//! editing the target and opening it.

use std::fmt::Write as _;

use stencil_code::{CodeAction, OpenTarget};
use stencil_math::Vec2;
use stencil_ui::{InputEvent, Key, Modifiers, Pointer};

use super::{AWAY_MS, Act, HOVER_MS, button};
use crate::markdown::{
	input::run_chord,
	keys::Chord,
	tests::{App, app, frame},
};

const DOC: &str = "Read [the docs](https://a.example/x) now.\n\nMore text below.\n";

/// The viewport point over the link's text.
fn over_link(app: &mut App) -> Vec2 {
	app.with(|md, ui, _| {
		let r = md.editor.coords_at_pos(ui, 9, 1).expect("laid out");
		Vec2::new(r.x + 1.0, r.y + r.h / 2.0)
	})
}

/// Moves the pointer to (`x`, `y`).
fn move_to(app: &mut App, x: f32, y: f32) {
	app.send(InputEvent::PointerMove { x, y, pointer: Pointer::MOUSE, mods: Modifiers::default() });
}

/// Whether the card shows.
fn card_open(app: &mut App) -> bool {
	app.md().chrome.card.is_open()
}

/// Rests on the link until its card shows.
fn show_card(app: &mut App) {
	frame(app, 100.0);
	let Vec2 { x, y } = over_link(app);
	move_to(app, x, y);
	frame(app, 100.0 + HOVER_MS + 1.0);
	assert!(card_open(app));
}

#[test]
fn hover_shows_the_card_after_the_delay_and_leaving_hides_it() {
	let mut app = app(DOC);
	frame(&mut app, 100.0);
	let Vec2 { x, y } = over_link(&mut app);
	move_to(&mut app, x, y);
	frame(&mut app, 100.0 + HOVER_MS - 50.0);
	assert!(!card_open(&mut app), "not before the delay");
	frame(&mut app, 100.0 + HOVER_MS + 1.0);
	assert!(card_open(&mut app), "after the delay");
	// The card sits under the link, inside the pane.
	app.with(|md, ui, _| {
		let pop = md.chrome.card.pop().expect("open");
		let r = ui.rect_now(pop).raw();
		let pane = crate::markdown::chrome::place::pane(ui, md.root);
		assert!(
			r.y >= y && r.bottom() <= pane.bottom() && r.right() <= pane.right(),
			"{r:?} in {pane:?}"
		);
	});
	// Move onto “Read” before the link. The card covers part of the next
	// paragraph, and moving onto the card must not start the hide delay.
	let plain = app.with(|md, ui, _| {
		let pos = md
			.editor
			.pos_of(DOC.find("ead").expect("plain text before link"));
		md.editor.coords_at_pos(ui, pos, 1).expect("laid out")
	});
	move_to(&mut app, plain.x + 1.0, plain.y + plain.h / 2.0);
	let t = app.ui.now;
	frame(&mut app, t + AWAY_MS / 2.0);
	assert!(card_open(&mut app), "the grace to reach the card");
	frame(&mut app, t + AWAY_MS + 1.0);
	assert!(!card_open(&mut app), "hidden after leaving");
}

#[test]
fn in_a_narrow_scrolling_pane_the_card_keeps_off_the_scrollbar() {
	let mut text = String::from(
		"See [a long link](https://stencil.so/docs/editor/markdown/popovers/placement) here.\n",
	);
	for k in 0..60 {
		let _ = write!(text, "\nFiller paragraph {k}.\n");
	}
	let mut app = app(&text);
	// Narrow the pane, keeping the editor flexed to its scrolling viewport.
	app.ui
		.style(app.host)
		.set(stencil_ui::css::Property::Width, 380.0);
	show_card(&mut app);
	app.with(|md, ui, _| {
		let pane = crate::markdown::chrome::place::pane(ui, md.root);
		let whole = ui.rect_now(md.root).raw();
		assert!(pane.w < whole.w, "the scrollbar's strip is left out: {pane:?} of {whole:?}");
		let r = ui.rect_now(md.chrome.card.pop().expect("open")).raw();
		assert!(r.x >= pane.x && r.right() <= pane.right() + 0.5, "{r:?} in {pane:?}");
	});
}

#[test]
fn editing_the_link_rewrites_only_its_href() {
	let mut app = app(DOC);
	show_card(&mut app);
	button(&mut app.ui, app.md.root(), Act::Edit);
	let input = {
		let md = app.md();
		assert!(md.chrome.card.is_editing());
		md.chrome
			.card
			.card
			.as_ref()
			.and_then(|c| c.input)
			.expect("field")
	};
	assert_eq!(app.ui.input_value(input), "https://a.example/x");
	app.ui.set_input_value(input, "https://b.example/y");
	app.key(Key::Enter);
	assert_eq!(app.text(), DOC.replace("https://a.example/x", "https://b.example/y"));
	assert!(!card_open(&mut app));
	// An empty field unlinks.
	show_card(&mut app);
	button(&mut app.ui, app.md.root(), Act::Edit);
	let input = app
		.md()
		.chrome
		.card
		.card
		.as_ref()
		.and_then(|c| c.input)
		.expect("field");
	app.ui.set_input_value(input, "");
	app.key(Key::Enter);
	assert_eq!(app.text(), "Read the docs now.\n\nMore text below.\n");
}

#[test]
fn open_asks_the_host_and_copy_copies() {
	let mut app = app(DOC);
	show_card(&mut app);
	button(&mut app.ui, app.md.root(), Act::Open);
	assert_eq!(app.opened(), vec![OpenTarget::Url("https://a.example/x".to_owned())]);
	assert!(!card_open(&mut app));
	show_card(&mut app);
	button(&mut app.ui, app.md.root(), Act::Copy);
	assert_eq!(app.ui.copied(), Some("https://a.example/x"));
}

#[test]
fn the_link_chord_opens_the_field_for_the_selection() {
	let mut app = app(DOC);
	app.with(|md, ui, doc| {
		md.select(ui, 0, 4);
		md.show(ui, doc);
	});
	assert!(run_chord(&mut app.ui, app.md.root(), Chord::Link));
	assert!(app.md().chrome.card.is_editing());
	let input = app
		.md()
		.chrome
		.card
		.card
		.as_ref()
		.and_then(|c| c.input)
		.expect("field");
	app.ui.set_input_value(input, "https://c.example");
	app.key(Key::Enter);
	assert_eq!(app.text(), DOC.replacen("Read", "[Read](https://c.example)", 1));
}

#[test]
fn the_read_only_link_chord_offers_open_and_copy_only_on_links() {
	let mut app = app(DOC);
	app.ui
		.receive_action::<CodeAction>(app.host, |_, _, action| {
			assert!(!matches!(action, CodeAction::Refused), "reading a link is not an edit");
			false
		});
	let root = app.md.root();
	app.with(|md, ui, _| {
		md.set_editable(ui, false);
		md.select(ui, 0, 4);
	});
	assert!(run_chord(&mut app.ui, root, Chord::Link));
	assert!(!card_open(&mut app));

	let pos = DOC.find("docs").expect("link text");
	app.with(|md, ui, _| md.select(ui, pos, pos));
	assert!(run_chord(&mut app.ui, root, Chord::Link));
	frame(&mut app, 50.0);
	let pop = app.md().chrome.card.pop().expect("link actions");
	let actions = app.ui.tab_stops(pop);
	let [open, copy] = actions.as_slice() else {
		panic!("expected only Open and Copy");
	};
	assert_eq!(app.ui.focused(), Some(*open));
	move_to(&mut app, 1.0, 700.0);
	frame(&mut app, 500.0);
	app.key(Key::Tab);
	assert_eq!(app.ui.focused(), Some(*copy));
	app.key(Key::Enter);
	assert_eq!(app.ui.copied(), Some("https://a.example/x"));
	assert!(app.editing());
	assert!(run_chord(&mut app.ui, root, Chord::Link));
	app.key(Key::Enter);
	assert_eq!(app.opened(), vec![OpenTarget::Url("https://a.example/x".to_owned())]);
	assert_eq!(app.text(), DOC);
}

#[test]
fn switching_to_read_only_dismisses_the_link_field_without_applying_it() {
	let mut app = app(DOC);
	let pos = DOC.find("docs").expect("link text");
	app.with(|md, ui, _| md.select(ui, pos, pos));
	assert!(run_chord(&mut app.ui, app.md.root(), Chord::Link));
	let input = app.ui.focused().expect("link field");
	app.ui.set_input_value(input, "https://b.example/y");
	app.with(|md, ui, _| md.set_editable(ui, false));
	assert!(!card_open(&mut app));
	assert!(app.editing());
	assert_eq!(app.text(), DOC);
}

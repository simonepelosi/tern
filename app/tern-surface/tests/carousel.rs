//! `carousel`: the user's moves show at once and send `change {value}`,
//! the ends stop without `loop` and wrap with it, a changed `index` wins
//! over the local position, and inert surfaces never move.

use serde_json::{Value, json};
use stencil_ui::{InputEvent, NodeId, SwipeDirection};
use tern_surface::Output;

use crate::support::{Pane, apc};

/// Three text slides.
fn slides() -> Value {
	json!([
		{"id": "s0", "k": "text", "p": {"text": "one", "title": "First"}},
		{"id": "s1x", "k": "text", "p": {"text": "two", "title": "Second"}},
		{"id": "s2", "k": "text", "p": {"text": "three", "title": "Third"}},
	])
}

/// A pane showing carousel `c` with `props` and three slides.
fn pane(props: Value) -> Pane {
	let mut pane = Pane::new();
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
		{"id": "c", "k": "carousel", "p": props, "c": slides()},
	]}]]));
	pane.sync();
	pane
}

/// The `n`th element matching `selector`.
fn part(pane: &Pane, selector: &str, n: usize) -> NodeId {
	let found = pane.app.ui.query_all(selector).expect("selector");
	*found.get(n).unwrap_or_else(|| panic!("{selector} #{n}"))
}

/// The slide shown (`.on`).
fn shown(pane: &Pane) -> usize {
	let ui = &pane.app.ui;
	let all = ui.query_all(".sf-carousel-slide").expect("selector");
	let on: Vec<usize> = all
		.iter()
		.enumerate()
		.filter(|&(_, &s)| ui.has_class(s, "on"))
		.map(|(i, _)| i)
		.collect();
	assert_eq!(on.len(), 1, "one slide shown");
	on[0]
}

/// Clicks `el` and syncs; returns the events sent.
fn click(pane: &mut Pane, el: NodeId) -> Vec<Value> {
	pane.click(el);
	pane.sync();
	events(pane)
}

/// The events sent since the last call.
fn events(pane: &mut Pane) -> Vec<Value> {
	pane
		.view
		.take()
		.into_iter()
		.filter_map(|o| match o {
			Output::Event(ev) => Some(ev),
			_ => None,
		})
		.collect()
}

/// `change` to slide `value` as sent.
fn change(value: usize) -> Value {
	json!({"ev": "change", "id": "c", "value": value, "sf": "s1"})
}

#[test]
fn arrows_dots_and_thumbnails_move_at_once_and_send_change() {
	let mut p = pane(json!({"variant": "arrows"}));
	assert_eq!(shown(&p), 0);
	let next = part(&p, ".sf-carousel-arrow.next", 0);
	assert_eq!(click(&mut p, next), [change(1)]);
	assert_eq!(shown(&p), 1, "the move shows at once");
	let dot = part(&p, ".sf-carousel-dot", 2);
	assert_eq!(click(&mut p, dot), [change(2)]);
	assert_eq!(shown(&p), 2);
	let prev = part(&p, ".sf-carousel-arrow.prev", 0);
	assert_eq!(click(&mut p, prev), [change(1)]);

	let mut p = pane(json!({"variant": "strip"}));
	let tile = part(&p, ".sf-carousel-thumb", 2);
	assert_eq!(click(&mut p, tile), [change(2)]);
	assert_eq!(shown(&p), 2);
	let same = part(&p, ".sf-carousel-thumb", 2);
	assert_eq!(click(&mut p, same), [] as [Value; 0], "the slide shown sends nothing");

	let mut p = pane(json!({}));
	let step = part(&p, ".sf-carousel-step.next", 0);
	assert_eq!(click(&mut p, step), [change(1)], "peek's caption row steps too");
}

#[test]
fn the_ends_stop_without_loop_and_wrap_with_it() {
	let mut p = pane(json!({"variant": "arrows"}));
	let prev = part(&p, ".sf-carousel-arrow.prev", 0);
	assert_eq!(click(&mut p, prev), [] as [Value; 0], "nothing before the first");
	assert_eq!(shown(&p), 0);

	let mut p = pane(json!({"variant": "arrows", "index": 2}));
	assert_eq!(shown(&p), 2);
	let next = part(&p, ".sf-carousel-arrow.next", 0);
	assert_eq!(click(&mut p, next), [] as [Value; 0], "nothing after the last");
	assert_eq!(shown(&p), 2);

	let mut p = pane(json!({"variant": "arrows", "index": 2, "loop": true}));
	let next = part(&p, ".sf-carousel-arrow.next", 0);
	assert_eq!(click(&mut p, next), [change(0)], "the last wraps to the first");
	let prev = part(&p, ".sf-carousel-arrow.prev", 0);
	assert_eq!(click(&mut p, prev), [change(2)], "the first wraps to the last");

	// An index past the end shows the last slide.
	let p = pane(json!({"index": 9}));
	assert_eq!(shown(&p), 2);
}

#[test]
fn a_changed_index_wins_over_the_local_position() {
	let mut p = pane(json!({"variant": "arrows"}));
	let next = part(&p, ".sf-carousel-arrow.next", 0);
	assert_eq!(click(&mut p, next), [change(1)]);
	// A frame that leaves `index` alone keeps the user's slide.
	p.frame(json!([["set", "c", {"loop": false}]]));
	p.sync();
	assert_eq!(shown(&p), 1);
	// The program's new index wins.
	p.frame(json!([["set", "c", {"index": 2}]]));
	p.sync();
	assert_eq!(shown(&p), 2);
	assert_eq!(events(&mut p), [] as [Value; 0], "the program's move is not echoed");
	// And so does going back to one it had before.
	p.frame(json!([["set", "c", {"index": 0}]]));
	p.sync();
	assert_eq!(shown(&p), 0);
}

#[test]
fn a_discrete_swipe_is_claimed_only_when_it_moves_a_slide() {
	let mut p = pane(json!({"index": 1}));
	let stage = part(&p, ".sf-carousel-stage", 0);
	let (x, y) = p.middle(stage).into();
	for (claimed, sent) in [(true, vec![change(2)]), (false, vec![])] {
		let direction = SwipeDirection::Left;
		p.app.ui.handle_input(InputEvent::Swipe { x, y, direction });
		p.sync();
		assert_eq!(p.app.ui.input().swipe_claimed(), claimed);
		assert_eq!(events(&mut p), sent);
		assert_eq!(shown(&p), 2);
	}
}

#[test]
fn an_inert_carousel_draws_but_never_moves() {
	let mut p = Pane::new();
	p.screen
		.feed(&apc("o", &json!({"id": "q", "mode": "inline", "listen": false})));
	p.screen.feed(&apc(
		"f",
		&json!({"sf": "q", "s": 1, "ops": [
			["add", "main", "q", null, {"id": "main", "k": "col", "c": [
				{"id": "c", "k": "carousel", "p": {"variant": "arrows"}, "c": slides()},
			]}],
		]}),
	));
	p.sync();
	let next = part(&p, ".sf-carousel-arrow.next", 0);
	assert_eq!(click(&mut p, next), [] as [Value; 0]);
	assert_eq!(shown(&p), 0);
}

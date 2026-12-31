//! omp's tray (`omp.tray`, host feature `tray`): what the user's moves send
//! the program (`tray.peek`, `tray.open`), which card is selected when, and
//! when the cards show.

use serde_json::{Value, json};
use stencil_math::Vec2;
use stencil_ui::{
	InputEvent, Key, Modifiers, NodeId, ScrollPhase, TextPos,
	a11y::accesskit::Role,
	color::Rgba,
	css::{Keyword, Property, PseudoElement},
};
use tern_surface::{
	Chat, Output, tray,
	view::{DESIGN_FONT, MenuItem},
};

use crate::support::Pane;

/// A card `id` (ref `id` too) in `status`.
fn card(id: &str, status: &str) -> Value {
	json!({"id": id, "k": "col", "p": {"role": "omp.tray.card", "item": "agent", "ref": id,
		"status": status, "aria": format!("{id}, {status}")}, "c": [
		{"id": format!("{id}.head"), "k": "row", "p": {"role": "omp.tray.head"}, "c": [
			{"id": format!("{id}.name"), "k": "text", "p": {"role": "omp.tray.name", "text": id}},
		]},
	]})
}

/// A pane whose dock shows the status row, a tray of `cards` without a
/// `focus` yet, as omp first sends it, and the composer.
fn pane(cards: &[(&str, &str)]) -> Pane {
	pane_with(json!({"role": "omp.tray"}), cards)
}

/// [`pane`] with the tray's props `props`.
fn pane_with(props: Value, cards: &[(&str, &str)]) -> Pane {
	mount(Pane::new(), props, cards)
}

/// Draws [`pane_with`]'s document in `p`, a host set up before its first sync.
fn mount(p: Pane, props: Value, cards: &[(&str, &str)]) -> Pane {
	let cards: Vec<Value> = cards.iter().map(|(id, status)| card(id, status)).collect();
	dock(p, Some(json!({"id": "tray", "k": "col", "p": props, "c": cards})))
}

/// A pane whose dock is [`pane`]'s without a tray.
fn bare() -> Pane {
	dock(Pane::new(), None)
}

/// Draws a dock of the status row, `tray` and the composer in `p`.
fn dock(mut p: Pane, tray: Option<Value>) -> Pane {
	let mut kids = vec![json!({"id": "act", "k": "row", "p": {"role": "omp.hud.activity"}, "c": [
		{"id": "act.status", "k": "text", "p": {"text": "Waiting on 4 agents"}},
	]})];
	kids.extend(tray);
	kids.push(json!({"id": "g", "k": "col", "c": [
		{"id": "n", "k": "col", "p": {"role": "omp.editor"}, "c": [
			{"id": "n.input", "k": "editor", "p": {"text": ""}},
		]},
	]}));
	p.frame(json!([
		["add", "main", "s1", null, {"id": "main", "k": "col"}],
		["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": kids}],
		["focus", "n.input"],
	]));
	p.sync();
	p
}

/// Four cards, the second and the fourth failed.
const FOUR: [(&str, &str); 4] =
	[("a", "running"), ("b", "failed"), ("c", "running"), ("d", "failed")];

/// A pane of the [`FOUR`] cards.
fn four() -> Pane {
	pane(&FOUR)
}

/// The selected card's id.
fn selected(p: &Pane) -> Option<String> {
	p.tray_selected()
}

/// The events sent since the last call.
fn events(p: &mut Pane) -> Vec<Value> {
	p.view
		.take()
		.into_iter()
		.filter_map(|o| match o {
			Output::Event(ev) => Some(ev),
			_ => None,
		})
		.collect()
}

/// `act` with `value` on the tray node, as sent.
fn act(act: &str, value: &str) -> Value {
	json!({"ev": "action", "id": "tray", "act": act, "value": value, "sf": "s1"})
}

/// Clicks card `id` and syncs; returns what it sent.
fn click(p: &mut Pane, id: &str) -> Vec<Value> {
	let el = p.el(id).expect("card drawn");
	p.click(el);
	p.sync();
	events(p)
}

/// Presses `key` (no modifiers) at the focused element and syncs; returns
/// what it sent.
fn key(p: &mut Pane, key: Key) -> Vec<Value> {
	p.key(key);
	p.sync();
	events(p)
}

/// The tray's cards row (the listbox).
fn strip(p: &Pane) -> NodeId {
	p.app.ui.query_all(".sf-tray-strip").expect("selector")[0]
}

/// Bumps the tray's `focus` prop.
fn bump(p: &mut Pane, focus: u32) {
	p.frame(json!([["set", "tray", {"focus": focus}]]));
	p.sync();
}

/// Adds the closer look at card `r`.
fn peek(p: &mut Pane, r: &str) {
	p.frame(json!([
		["set", "tray", {"peek": r}],
		["add", "tray.peek", "tray", null, {"id": "tray.peek", "k": "col", "p": {"role": "omp.tray.peek", "ref": r}, "c": [
			{"id": "tray.peek.task", "k": "text", "p": {"role": "omp.tray.peek.task", "text": "Review the diff"}},
		]}],
	]));
	p.sync();
}

/// Whether the closer look's panel shows.
fn panel_open(p: &Pane) -> bool {
	let ui = &p.app.ui;
	let tray = p.el("tray").expect("tray drawn");
	ui.has_class(tray, "peek")
}

#[test]
fn at_rest_the_first_card_is_selected_and_the_row_is_a_named_listbox() {
	let p = four();
	assert_eq!(selected(&p).as_deref(), Some("a"));
	let ui = &p.app.ui;
	let s = strip(&p);
	assert_eq!(ui.attr(s, "role").and_then(|v| v.text()).as_deref(), Some("listbox"));
	assert_eq!(ui.attr(s, "aria-label").and_then(|v| v.text()).as_deref(), Some("Agents and jobs"));
	let a = p.el("a").expect("card a");
	let active = ui
		.attr(s, "aria-activedescendant")
		.and_then(|v| v.text())
		.map(|v| v.into_owned());
	assert_eq!(
		active,
		ui.attr(a, "id")
			.and_then(|v| v.text())
			.map(|v| v.into_owned())
	);
	assert_eq!(ui.attr(a, "role").and_then(|v| v.text()).as_deref(), Some("option"));
	assert_eq!(ui.attr(a, "aria-label").and_then(|v| v.text()).as_deref(), Some("a, running"));
}

#[test]
fn a_click_selects_the_card_and_asks_to_look_closer_and_again_on_its_open_look_closes_it() {
	let mut p = four();
	assert_eq!(click(&mut p, "c"), [act("tray.peek", "c")]);
	assert_eq!(selected(&p).as_deref(), Some("c"));
	assert!(!panel_open(&p), "the panel waits for the program's look");
	peek(&mut p, "c");
	assert!(panel_open(&p));
	assert_eq!(click(&mut p, "c"), [act("tray.peek", "")], "a click on the open card closes it");
	assert_eq!(click(&mut p, "b"), [act("tray.peek", "b")], "another card asks for its own look");
	assert_eq!(selected(&p).as_deref(), Some("b"));
}

#[test]
fn a_look_the_program_sends_selects_its_card() {
	let mut p = four();
	peek(&mut p, "d");
	assert!(panel_open(&p));
	assert_eq!(selected(&p).as_deref(), Some("d"));
	p.frame(json!([["del", "tray.peek"], ["set", "tray", {"peek": null}]]));
	p.sync();
	assert!(!panel_open(&p));
}

#[test]
fn without_room_for_the_panel_a_click_opens_the_card() {
	let mut p = four();
	let layer = p.app.ui.query_all(".sf-layer").expect("selector")[0];
	let dock = p
		.app
		.ui
		.box_size(p.app.ui.query_all(".sf-dock").expect("selector")[0])
		.h;
	// The transcript keeps 100px: under the panel's 152 and the 150 it leaves.
	p.app
		.ui
		.set_style(layer, format!("height:{}px", dock + 100.0));
	p.sync();
	assert_eq!(click(&mut p, "b"), [act("tray.open", "b")]);
	p.app
		.ui
		.set_style(layer, format!("height:{}px", dock + 400.0));
	p.sync();
	assert_eq!(click(&mut p, "c"), [act("tray.peek", "c")]);
}

#[test]
fn a_double_click_opens_the_card() {
	let mut p = four();
	let el = p.el("b").expect("card b");
	let r = p.app.ui.rect(el).raw();
	let at = (r.x + 8.0, r.center().y);
	p.press(Vec2::from(at), 1);
	p.release(Vec2::from(at));
	p.press(Vec2::from(at), 2);
	p.release(Vec2::from(at));
	p.sync();
	let sent = events(&mut p);
	assert_eq!(sent.last(), Some(&act("tray.open", "b")), "{sent:?}");
}

#[test]
fn focus_moves_into_the_row_on_a_new_focus_never_on_the_first() {
	let mut p =
		pane_with(json!({"role": "omp.tray", "focus": 3}), &[("a", "running"), ("b", "running")]);
	let s = strip(&p);
	assert_ne!(p.app.ui.focused(), Some(s), "a focus there on first sight is no request");
	p.frame(json!([["set", "tray", {"aria": "Agents and jobs"}]]));
	p.sync();
	assert_ne!(p.app.ui.focused(), Some(s), "nor a change of other props");
	bump(&mut p, 4);
	assert_eq!(p.app.ui.focused(), Some(s));
	assert!(p.view.tray_focused(&p.app.ui));
}

fn set_tray(p: &mut Pane, enabled: bool) {
	let mut env = p.screen.surface_env();
	env.no_tray = !enabled;
	p.screen.set_surface_env(env);
	p.sync();
}

#[test]
fn turning_the_tray_off_returns_the_keyboard_without_a_program_frame() {
	let mut p = four();
	let editor = p.app.ui.focused();
	bump(&mut p, 1);
	assert!(p.view.tray_focused(&p.app.ui));
	set_tray(&mut p, false);
	assert_eq!(p.app.ui.focused(), editor);
	assert!(!p.view.enter_tray(&mut p.app.ui));
	// Another viewer may still have the tray on and ask for focus.
	bump(&mut p, 2);
	assert_eq!(p.app.ui.focused(), editor);
	let tray = p.el("tray").expect("retained tray");
	assert_eq!(p.app.ui.rect(tray).raw().h, 0.0);
	set_tray(&mut p, true);
	assert!(p.app.ui.rect(tray).raw().h > 0.0);
	assert_eq!(p.app.ui.focused(), editor);
	assert!(p.view.enter_tray(&mut p.app.ui));
}

#[test]
fn turning_the_tray_off_also_removes_its_dots_from_the_status_row() {
	let mut p = quiet("idle");
	assert_eq!(dots(&p), ["done"]);
	set_tray(&mut p, false);
	assert!(dots(&p).is_empty());
	assert!(!p.app.ui.has_class(p.el("act").unwrap(), "sf-tray-dotted"));
	set_tray(&mut p, true);
	assert_eq!(dots(&p), ["done"]);
}

#[test]
fn keys_in_the_row_select_look_closer_open_and_step_back() {
	let mut p = four();
	let editor = p.app.ui.focused();
	bump(&mut p, 1);
	assert_eq!(key(&mut p, Key::Right), [] as [Value; 0]);
	assert_eq!(selected(&p).as_deref(), Some("b"));
	key(&mut p, Key::End);
	assert_eq!(selected(&p).as_deref(), Some("d"));
	key(&mut p, Key::Right);
	assert_eq!(selected(&p).as_deref(), Some("d"), "the last card stops");
	key(&mut p, Key::Home);
	assert_eq!(selected(&p).as_deref(), Some("a"));
	assert_eq!(key(&mut p, Key::Space), [act("tray.peek", "a")]);
	peek(&mut p, "a");
	assert_eq!(
		key(&mut p, Key::Right),
		[act("tray.peek", "b")],
		"the open look follows the selection"
	);
	assert_eq!(key(&mut p, Key::Escape), [act("tray.peek", "")], "Esc closes the look first");
	p.frame(json!([["del", "tray.peek"], ["set", "tray", {"peek": null}]]));
	p.sync();
	assert_eq!(key(&mut p, Key::Escape), [] as [Value; 0]);
	assert_eq!(p.app.ui.focused(), editor, "then the keyboard goes back to the composer");
	bump(&mut p, 2);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "b")]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)), "opening an agent keeps the keyboard");
}

#[test]
fn left_on_the_first_card_stays_and_omps_next_bump_keeps_the_selection() {
	let mut p = four();
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Left), [] as [Value; 0], "a move to the first card is a move");
	p.now += 100.0;
	assert_eq!(key(&mut p, Key::Left), [] as [Value; 0], "←← sends nothing: no hub from here");
	assert_eq!(selected(&p).as_deref(), Some("a"));
	key(&mut p, Key::Right);
	bump(&mut p, 2);
	let s = strip(&p);
	assert_eq!(p.app.ui.focused(), Some(s), "the keyboard stays");
	assert_eq!(selected(&p).as_deref(), Some("b"), "and so does the selection");
}

#[test]
fn the_row_keeps_up_with_arrows_pressed_in_a_row() {
	let ids: Vec<String> = (0..12).map(|i| format!("x{i}")).collect();
	let cards: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "running")).collect();
	let mut p = pane(&cards);
	room(&mut p, 400.0);
	bump(&mut p, 1);
	// No time passes between the presses: a glide would not have moved yet.
	for _ in 0..6 {
		p.key(Key::Right);
	}
	p.sync();
	assert_eq!(selected(&p).as_deref(), Some("x6"));
	let card = p.el("x6").expect("card drawn");
	let row = strip(&p);
	let (row, card) = (p.app.ui.rect(row).raw(), p.app.ui.rect(card).raw());
	assert!(row.w < 12.0 * card.w, "the cards overflow the row: {row:?} {card:?}");
	assert!(
		card.x >= row.x - 0.5 && card.x + card.w <= row.x + row.w + 0.5,
		"the selected card is in the row at once: {card:?} in {row:?}"
	);
}

#[test]
fn the_selection_goes_back_to_the_first_card_once_the_keyboard_and_pointer_have_left() {
	let mut p = four();
	click(&mut p, "c");
	assert_eq!(selected(&p).as_deref(), Some("c"));
	key(&mut p, Key::Escape);
	p.move_to(Vec2::new(790.0, 590.0));
	p.now += tray::REST_MS / 2.0;
	p.sync();
	p.view.tick(&mut p.app.ui, p.now);
	assert_eq!(selected(&p).as_deref(), Some("c"), "it stays the user's for a while");
	p.now += tray::REST_MS;
	p.sync();
	p.view.tick(&mut p.app.ui, p.now);
	assert_eq!(selected(&p).as_deref(), Some("a"));
}

/// The background `el` computes.
fn fill(p: &Pane, el: NodeId) -> Rgba {
	p.app
		.ui
		.node(el)
		.style()
		.computed
		.color(Property::BackgroundColor)
}

/// Card `id`'s background ([`fill`]).
fn card_fill(p: &Pane, id: &str) -> Rgba {
	fill(p, p.el(id).expect("card drawn"))
}

/// The scrubber's segment of the card at `i`.
fn seg(p: &Pane, i: usize) -> NodeId {
	p.app.ui.query_all(".sf-tray-segs > i").expect("selector")[i]
}

/// Clicks the scrubber's segment `i` with the mouse, moving onto it first,
/// and syncs.
fn scrub(p: &mut Pane, i: usize) {
	let s = seg(p, i);
	let at = p.app.ui.rect(s).raw().center();
	p.move_to(at);
	p.press(at, 1);
	p.release(at);
	p.sync();
}

#[test]
fn at_rest_on_the_main_session_the_main_bar_is_lit_and_the_first_card_reads_as_any_other() {
	let mut p = pane(&[("a", "failed"), ("b", "running"), ("c", "running"), ("d", "failed")]);
	room(&mut p, 400.0);
	later(&mut p, 300.0);
	assert_eq!(selected(&p).as_deref(), Some("a"), "the first card holds the selection");
	assert_eq!(card_fill(&p, "a"), card_fill(&p, "c"), "unlit: the face of any other card");
	assert_ne!(fill(&p, main_bar(&p)), card_fill(&p, "c"), "the MAIN bar is lit: where you are");
	let ui = &p.app.ui;
	assert!(!ui.has_class(seg(&p, 0), "sel"), "its segment shows no selection");
	let shape = ui
		.query_all(".sf-tray-segs > i > .sf-fg")
		.expect("selector")[0];
	assert!(
		!ui.node(shape)
			.style()
			.computed
			.is(Property::Display, Keyword::None),
		"the failed segment keeps its shape"
	);
}

#[test]
fn a_card_picked_on_the_scrubber_is_lit_until_the_tray_rests_again() {
	let mut p = four();
	room(&mut p, 400.0);
	let editor = p.app.ui.focused();
	let tray_el = p.el("tray").expect("tray drawn");
	let away = Vec2::new(p.app.ui.rect(tray_el).raw().center().x, 2.0);
	// A failed card past the first, then the first, where the selection rests
	// anyway: the pointer moves on over card c, d stays a plain card.
	for (i, id) in [(1, "b"), (0, "a")] {
		scrub(&mut p, i);
		let c = p.el("c").expect("card c");
		let over = p.app.ui.rect(c).raw().center();
		p.move_to(over);
		later(&mut p, 300.0);
		assert_eq!(selected(&p).as_deref(), Some(id));
		assert_ne!(card_fill(&p, id), card_fill(&p, "d"), "{id}: the user's pick is lit");
		assert!(p.app.ui.has_class(seg(&p, i), "sel"), "{id}: its segment shows the selection");
		assert_eq!(p.app.ui.focused(), editor, "{id}: the keyboard stays in the composer");
		assert!(!p.view.tray_focused(&p.app.ui));
		p.move_to(away);
		later(&mut p, tray::REST_MS);
		later(&mut p, 300.0);
		assert_eq!(selected(&p).as_deref(), Some("a"), "{id}: the selection rests on the first card");
		for card in ["a", "b"] {
			assert_eq!(card_fill(&p, card), card_fill(&p, "d"), "{id}: {card} unlit at rest");
		}
		assert!(!p.app.ui.has_class(seg(&p, 0), "sel"), "{id}: no selection on the scrubber");
	}
}

#[test]
fn the_keyboard_coming_in_lights_the_first_card_until_the_tray_rests_again() {
	let mut p = four();
	room(&mut p, 400.0);
	// On the program's bump, then straight into the row as Tab goes.
	for by_tab in [false, true] {
		if by_tab {
			let row = strip(&p);
			p.app.ui.focus(row);
			p.app.ui.dispatch_pending();
			p.sync();
		} else {
			bump(&mut p, 1);
		}
		later(&mut p, 300.0);
		assert_eq!(selected(&p).as_deref(), Some("a"));
		assert_ne!(card_fill(&p, "a"), card_fill(&p, "c"), "the keyboard's card is lit");
		key(&mut p, Key::Escape);
		assert!(!p.view.tray_focused(&p.app.ui), "the keyboard went back");
		later(&mut p, tray::REST_MS);
		later(&mut p, 300.0);
		assert_eq!(selected(&p).as_deref(), Some("a"));
		assert_eq!(card_fill(&p, "a"), card_fill(&p, "c"), "at rest it reads as any other card");
	}
}

#[test]
fn a_group_emptied_again_leaves_the_tray_at_rest() {
	let mut p = batch_tray(&[("a", "failed"), ("b", "running"), ("c", "running")]);
	assert_eq!(tier(&p), "tier-full");
	let command = Modifiers { primary: true, ..Modifiers::default() };
	modified_click(&mut p, "b", command);
	modified_click(&mut p, "b", command);
	key(&mut p, Key::Tab);
	assert!(!p.view.tray_focused(&p.app.ui), "the keyboard went back");
	p.move_to(Vec2::new(790.0, 2.0));
	later(&mut p, tray::REST_MS);
	later(&mut p, 300.0);
	let first = seg(&p, 0);
	assert!(!p.app.ui.has_class(first, "sel"), "no card is marked on the scrubber");
	assert_eq!(card_fill(&p, "a"), card_fill(&p, "c"), "nor lit");
}

/// Gives the pane `room` CSS px over what the dock holds from the tray down
/// and the 200 the transcript keeps, and syncs.
fn room(p: &mut Pane, room: f32) {
	let composer = p.el("g").expect("composer drawn");
	let ui = &mut p.app.ui;
	let layer = ui.query_all(".sf-layer").expect("selector")[0];
	let dock = ui.query_all(".sf-dock").expect("selector")[0];
	let d = ui.rect(dock).raw();
	let rest = d.y + d.h - ui.rect(composer).raw().y;
	ui.set_style(layer, format!("height:{}px", rest + tray::TRANSCRIPT + room));
	p.sync();
	p.sync();
}

/// The tray's tier class.
fn tier(p: &Pane) -> &'static str {
	let el = p.el("tray").expect("tray drawn");
	["tier-full", "tier-row", "tier-dots"]
		.into_iter()
		.find(|c| p.app.ui.has_class(el, c))
		.expect("a tier")
}

#[test]
fn the_tier_follows_the_room_the_pane_has_over_the_transcripts_200px() {
	let mut p = four();
	room(&mut p, tray::FULL_H);
	assert_eq!(tier(&p), "tier-full");
	room(&mut p, tray::FULL_H - 1.0);
	assert_eq!(tier(&p), "tier-row");
	room(&mut p, tray::ROW_H);
	assert_eq!(tier(&p), "tier-row");
	room(&mut p, tray::ROW_H - 1.0);
	assert_eq!(tier(&p), "tier-dots");
	room(&mut p, 400.0);
	assert_eq!(tier(&p), "tier-full", "it grows back");
}

/// A queued message (anything omp docks between the tray and the composer)
/// shows above the tray, under the status row: the tray still joins the
/// composer.
#[test]
fn a_queue_shows_between_the_status_row_and_the_tray_which_joins_the_composer() {
	let mut p = four();
	p.frame(json!([
		["add", "q", "dock", "g", {"id": "q", "k": "col", "p": {"role": "omp.queue"}, "c": [
			{"id": "q.0", "k": "text", "p": {"text": "queued"}},
		]}],
	]));
	p.sync();
	p.sync();
	let [q, head, tray, composer] = ["q", "act", "tray", "n"].map(|id| p.el(id).expect("drawn"));
	let [q, head, tray_r, composer] = [q, head, tray, composer].map(|el| p.app.ui.rect(el).raw());
	assert!(head.y + head.h <= q.y + 0.5, "the status row over the queue: {head:?} {q:?}");
	assert!(q.y + q.h <= tray_r.y + 0.5, "the queue over the tray: {q:?} {tray_r:?}");
	assert!(
		tray_r.y + tray_r.h >= composer.y - 0.5,
		"the tray meets the composer: {tray_r:?} {composer:?}"
	);
	assert!(!p.app.ui.has_class(tray, "closed"));
}

#[test]
fn queued_rows_stay_on_the_console_composer_measure() {
	let mut p = Pane::new();
	p.chat = Chat::Console;
	p.app.ui.set_viewport(1440.0, 900.0, 1.0);
	let mut p = dock(p, None);
	p.frame(json!([
		["add", "q", "dock", "g", {"id": "q", "k": "col", "p": {"role": "omp.queue"}, "c": [
			{"id": "q.0", "k": "row", "p": {"role": "omp.queue.item"}, "c": [
				{"id": "q.0.t", "k": "text", "p": {"text": "Also update the flow-control section",
					"wrap": "none", "truncate": "end", "grow": 1}},
			]},
		]}],
	]));
	for width in [1440.0, 600.0] {
		p.app.ui.set_viewport(width, 900.0, 1.0);
		p.sync();
		let [row, composer] = ["q.0", "n.input"].map(|id| p.app.ui.rect(p.el(id).unwrap()).raw());
		assert!(row.w > 0.0 && row.x >= composer.x, "{width}: {row:?} {composer:?}");
		assert!(
			(row.x + row.w - composer.x - composer.w).abs() < 0.5,
			"{width}: queue and composer should end at the same edge: {row:?} {composer:?}",
		);
	}
}

/// The queue above the tray takes its room from the transcript too.
#[test]
fn the_tier_counts_a_queue_above_the_tray() {
	let mut p = four();
	p.frame(json!([
		["add", "q", "dock", "g", {"id": "q", "k": "col", "p": {"role": "omp.queue"}, "c": [
			{"id": "q.0", "k": "text", "p": {"text": "queued"}},
		]}],
	]));
	p.sync();
	p.sync();
	let queue = p.el("q").expect("queue drawn");
	let queued = p.app.ui.rect(queue).raw().h + 4.0;
	room(&mut p, tray::FULL_H + queued);
	assert_eq!(tier(&p), "tier-full");
	room(&mut p, tray::FULL_H + queued - 1.0);
	assert_eq!(tier(&p), "tier-row");
}

/// omp keeps empty containers in the dock (its queue while nothing waits):
/// one between the tray and the composer has no box and takes no room.
#[test]
fn an_empty_container_after_the_tray_does_not_take_its_room() {
	let mut p = four();
	p.frame(json!([["add", "q", "dock", "g", {"id": "q", "k": "col"}]]));
	p.sync();
	room(&mut p, tray::FULL_H);
	assert_eq!(tier(&p), "tier-full");
	room(&mut p, tray::FULL_H - 1.0);
	assert_eq!(tier(&p), "tier-row");
}

/// The dots a short pane shows: `(status, aria)` of each, in order.
fn dots(p: &Pane) -> Vec<String> {
	let ui = &p.app.ui;
	ui.query_all(".sf-tray-dots > .sf-tray-pip")
		.expect("selector")
		.into_iter()
		.filter_map(|el| {
			ui.attr(el, "data-status")
				.and_then(|v| v.text())
				.map(|s| s.into_owned())
		})
		.collect()
}

#[test]
fn a_short_pane_shows_a_dot_per_card_in_card_order() {
	let mut p = pane(&[
		("a", "running"),
		("b", "done"),
		("q", "queued"),
		("c", "queued"),
		("d", "failed"),
		("e", "stopped"),
		("r", "running"),
	]);
	room(&mut p, tray::ROW_H - 1.0);
	assert_eq!(tier(&p), "tier-dots");
	assert_eq!(
		dots(&p),
		["running", "queued", "queued", "failed", "running"],
		"as the cards and their scrubber segments, never by state; the settled ones have none while \
		 others are active"
	);
	p.frame(json!([["set", "a", {"status": "done"}], ["set", "q", {"status": "done"}],
		["set", "c", {"status": "done"}], ["set", "d", {"status": "stopped"}],
		["set", "r", {"status": "done"}]]));
	p.sync();
	assert_eq!(
		dots(&p),
		["done", "stopped", "done"],
		"cards in a row that settled alike share a dot, still in card order"
	);
	let ui = &p.app.ui;
	let counts: Vec<String> = ui
		.query_all(".sf-tray-pip")
		.expect("selector")
		.into_iter()
		.map(|el| ui.text_content(el))
		.collect();
	assert_eq!(counts, ["4", "2", ""], "a shared dot counts its cards");
	// Resting on a shared dot floats the first of its cards.
	let dot = ui.query_all(".sf-tray-pip").expect("selector")[1];
	let r = p.app.ui.rect(dot).raw();
	p.move_to(r.center());
	p.sync();
	assert_eq!(selected(&p).as_deref(), Some("d"));
}

#[test]
fn past_eight_dots_a_count_names_the_rest_and_brings_the_cards_in() {
	let ids: Vec<String> = (0..12).map(|i| format!("x{i}")).collect();
	let cards: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "running")).collect();
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &cards);
	room(&mut p, 400.0);
	assert_eq!(dots(&p).len(), tray::MAX_DOTS);
	let more = p.app.ui.query_all(".sf-tray-more").expect("selector")[0];
	assert_eq!(p.app.ui.text_content(more), "+4");
	assert_eq!(
		p.app
			.ui
			.attr(more, "title")
			.and_then(|v| v.text())
			.as_deref(),
		Some("4 more")
	);
	p.click(more);
	p.sync();
	assert!(events(&mut p).is_empty(), "no hub: the cards come in");
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
}

#[test]
fn a_dot_brings_the_cards_in_on_its_item_or_without_room_opens_it() {
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	let dot = p.app.ui.query_all(".sf-tray-pip").expect("selector")[2];
	p.click(dot);
	p.sync();
	assert!(events(&mut p).is_empty());
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(selected(&p).as_deref(), Some("c"), "the third dot is the third card");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, tray::ROW_H - 1.0);
	let dot = p.app.ui.query_all(".sf-tray-pip").expect("selector")[2];
	p.click(dot);
	p.sync();
	assert_eq!(events(&mut p), [act("tray.open", "c")]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	key(&mut p, Key::Left);
	assert_eq!(selected(&p).as_deref(), Some("b"));
}

/// Lets `ms` of the document clock pass, ticking the tray.
fn later(p: &mut Pane, ms: f64) {
	p.now += ms;
	p.sync();
	p.view.tick(&mut p.app.ui, p.now);
	p.sync();
}

/// Sets the tray's `quiet` prop.
fn quiet_is(p: &mut Pane, quiet: bool) {
	p.frame(json!([["set", "tray", {"quiet": quiet}]]));
	p.sync();
}

#[test]
fn cards_show_whatever_the_main_agent_does_and_fold_only_once_quiet() {
	for main in ["working", "waiting", "idle"] {
		let mut p = pane_with(json!({"role": "omp.tray", "main": main}), &FOUR);
		room(&mut p, 400.0);
		assert_eq!(tier(&p), "tier-full", "{main}: never folded while live");
		room(&mut p, tray::ROW_H);
		assert_eq!(tier(&p), "tier-row", "{main}: the room still caps it");
	}
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	assert_eq!(tier(&p), "tier-dots", "a quiet tray folds");
}

#[test]
fn an_inspector_folds_live_cards_but_the_keyboard_still_opens_them() {
	let mut p = four();
	room(&mut p, 400.0);
	p.view.compact_tray(&mut p.app.ui, true);
	p.sync();
	assert!(off(&p));
	assert!(!dots(&p).is_empty());
	bump(&mut p, 1);
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	key(&mut p, Key::Escape);
	assert!(off(&p));
	p.view.compact_tray(&mut p.app.ui, false);
	p.sync();
	assert_eq!(tier(&p), "tier-full");
}

#[test]
fn a_job_keeps_its_controls_in_the_tray_while_agents_are_in_the_inspector() {
	let mut p = four();
	room(&mut p, 400.0);
	p.view.compact_tray(&mut p.app.ui, true);
	for status in ["queued", "running", "failed", "done", "running", "stopped"] {
		p.frame(json!([["set", "a", {"item":"job", "status":status}]]));
		p.sync();
		later(&mut p, tray::CARDS_OUT_MS.max(tray::CARDS_IN_MS) + 10.0);
		assert_eq!(off(&p), matches!(status, "done" | "stopped"), "{status}");
	}
}

#[test]
fn the_cards_wait_for_the_tray_to_settle() {
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	quiet_is(&mut p, false);
	later(&mut p, tray::CARDS_IN_MS - 1.0);
	assert_eq!(tier(&p), "tier-dots");
	later(&mut p, 1.0);
	assert_eq!(tier(&p), "tier-full");
	quiet_is(&mut p, true);
	later(&mut p, tray::CARDS_OUT_MS - 1.0);
	assert_eq!(tier(&p), "tier-full");
	later(&mut p, 1.0);
	assert_eq!(tier(&p), "tier-dots");
}

#[test]
fn a_moment_of_quiet_never_folds_the_cards() {
	let mut p = four();
	room(&mut p, 400.0);
	quiet_is(&mut p, true);
	later(&mut p, tray::CARDS_OUT_MS - 100.0);
	quiet_is(&mut p, false);
	later(&mut p, 200.0);
	later(&mut p, tray::CARDS_OUT_MS);
	assert_eq!(tier(&p), "tier-full");
}

#[test]
fn left_left_brings_the_cards_in_at_once_and_esc_folds_them() {
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	bump(&mut p, 1);
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	later(&mut p, tray::HOLD_MS * 2.0);
	assert_eq!(tier(&p), "tier-full", "they stay while the keyboard is in them");
	key(&mut p, Key::Escape);
	assert_eq!(tier(&p), "tier-dots");
}

#[test]
fn the_cards_fold_once_the_pointer_has_left_them() {
	let mut p = four();
	room(&mut p, 400.0);
	let tray_el = p.el("tray").expect("tray drawn");
	let r = p.app.ui.rect(tray_el).raw();
	p.move_to(r.center());
	quiet_is(&mut p, true);
	later(&mut p, tray::CARDS_OUT_MS);
	later(&mut p, tray::HOLD_MS * 2.0);
	assert_eq!(tier(&p), "tier-full", "never under the pointer");
	p.move_to(Vec2::new(r.center().x, 2.0));
	later(&mut p, tray::HOLD_MS - 1.0);
	assert_eq!(tier(&p), "tier-full");
	later(&mut p, 1.0);
	assert_eq!(tier(&p), "tier-dots");
}

#[test]
fn the_cards_fold_to_dots_with_the_composer_while_the_pane_is_unfocused() {
	let mut p = four();
	room(&mut p, 400.0);
	p.focused = false;
	p.sync();
	assert_eq!(tier(&p), "tier-dots");
	assert_eq!(dots(&p), ["running", "failed", "running", "failed"]);
	p.focused = true;
	p.sync();
	assert_eq!(tier(&p), "tier-full", "they come back with the keys");
	p.fold = false;
	p.focused = false;
	p.sync();
	assert_eq!(tier(&p), "tier-full", "a composer kept open keeps its cards");
}

#[test]
fn a_row_of_the_done_cards_closer_look_opens_its_agent() {
	let mut p = pane(&[("a", "running"), ("done", "done")]);
	p.frame(json!([
		["set", "tray", {"peek": "done"}],
		["add", "tray.peek", "tray", null, {"id": "tray.peek", "k": "col", "p": {"role": "omp.tray.peek", "ref": "done"}, "c": [
			{"id": "list", "k": "col", "p": {"role": "omp.tray.done"}, "c": [
				{"id": "r1", "k": "row", "p": {"role": "omp.tray.done.item", "ref": "x1", "actions": {"click": "tray.open=x1"}}, "c": [
					{"id": "r1.name", "k": "text", "p": {"role": "omp.tray.name", "text": "x1"}},
				]},
				{"id": "r2", "k": "row", "p": {"role": "omp.tray.done.item", "ref": "x2", "actions": {"click": "tray.open=x2"}}, "c": [
					{"id": "r2.name", "k": "text", "p": {"role": "omp.tray.name", "text": "x2"}},
				]},
			]},
		]}],
	]));
	p.sync();
	// The panel lies over the cards until it has opened.
	later(&mut p, 400.0);
	let row = p.el("r1").expect("row drawn");
	p.click(row);
	p.sync();
	assert_eq!(events(&mut p), [
		json!({"ev": "action", "id": "r1", "act": "tray.open", "value": "x1", "sf": "s1"})
	]);
	bump(&mut p, 1);
	key(&mut p, Key::Down);
	key(&mut p, Key::Down);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "x2")]);
}

#[test]
fn on_one_line_a_click_and_the_arrows_open_and_roll_through_the_cards() {
	let mut p = four();
	room(&mut p, 80.0);
	assert_eq!(click(&mut p, "a"), [act("tray.open", "a")], "a click opens, no closer look");
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(selected(&p).as_deref(), Some("b"), "the same keys as at full height");
	assert_eq!(key(&mut p, Key::Space), [] as [Value; 0], "Space opens nothing");
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "b")]);
}

#[test]
fn the_context_line_tops_the_tray_while_it_shows_and_is_back_on_the_composer_after() {
	let mut p = four();
	p.frame(json!([["add", "n.context", "n", "n.input", {"id": "n.context", "k": "meter", "p": {
		"role": "omp.composer.context", "value": 0.61, "style": "bar", "label": "61%", "total": "1M"}}]]));
	p.sync();
	p.sync();
	let line = |p: &mut Pane| {
		let track = p
			.app
			.ui
			.query_all("[data-role='omp.composer.context'] .sf-mt-track")
			.expect("selector")[0];
		p.app.ui.rect(track).raw().y
	};
	// On the composer the line rides its top rim, just clear of the glass.
	let on_rim = |line_top: f32, edge: f32| (-2.0..=0.0).contains(&(line_top - edge));
	let tray = p.el("tray").expect("tray drawn");
	let composer = p.el("n").expect("composer drawn");
	let (top, line_top) = (p.app.ui.rect(tray).raw().y, line(&mut p));
	assert!((line_top - top).abs() <= 1.0, "on the tray's top edge: {line_top} vs {top}");
	room(&mut p, 80.0);
	assert_eq!(tier(&p), "tier-row");
	let (top, line_top) = (p.app.ui.rect(tray).raw().y, line(&mut p));
	assert!((line_top - top).abs() <= 1.0, "and the one line's: {line_top} vs {top}");
	room(&mut p, tray::ROW_H - 1.0);
	assert_eq!(tier(&p), "tier-dots");
	// The line keeps to the cards' top while they fold.
	later(&mut p, 400.0);
	let (edge, line_top) = (p.app.ui.rect(composer).raw().y, line(&mut p));
	assert!(on_rim(line_top, edge), "dots: on the composer's rim: {line_top} vs {edge}");
	room(&mut p, 400.0);
	p.frame(json!([["set", "tray", {"hidden": true}]]));
	p.sync();
	p.sync();
	let (edge, line_top) = (p.app.ui.rect(composer).raw().y, line(&mut p));
	assert!(on_rim(line_top, edge), "back on the composer's rim: {line_top} vs {edge}");
}

/// Shows omp's viewing header in the composer for `agent`, the levels
/// `crumbs` between it and the main session.
fn view(p: &mut Pane, agent: &str, crumbs: &[&str]) {
	let mut kids = vec![
		json!({"id": "n.focus.icon", "k": "icon", "p": {"name": "eye"}}),
		json!({"id": "n.focus.label", "k": "text", "p": {"text": "Viewing"}}),
	];
	for c in crumbs {
		kids.push(json!({"id": format!("n.focus.crumb:{c}"), "k": "text", "p": {
			"role": "omp.composer.crumb", "text": c, "actions": {"click": format!("focus:{c}")}}}));
	}
	kids.push(
		json!({"id": "n.focus.agent", "k": "text", "p": {"role": "omp.composer.agent", "text": agent}}),
	);
	kids.push(json!({"id": "n.focus.exit", "k": "row", "p": {"role": "omp.composer.exit",
		"actions": {"click": "focus:Main"}}, "c": [
		{"id": "n.focus.exit.label", "k": "text", "p": {"text": "main"}},
	]}));
	p.frame(json!([["add", "n.focus", "n", "n.input", {"id": "n.focus", "k": "row",
		"p": {"role": "omp.composer.focus"}, "c": kids}]]));
	p.sync();
	p.sync();
}

/// Takes omp's viewing header away: back on the main session.
fn unview(p: &mut Pane) {
	p.frame(json!([["del", "n.focus"]]));
	p.sync();
	p.sync();
}

/// The card marked as the one the user views.
fn viewed(p: &Pane) -> Option<String> {
	let ui = &p.app.ui;
	let on: Vec<String> = ui
		.query_all(".sf-tray-card.viewed")
		.expect("selector")
		.into_iter()
		.filter_map(|el| {
			ui.attr(el, "data-id")
				.and_then(|v| v.text())
				.map(|s| s.into_owned())
		})
		.collect();
	assert!(on.len() <= 1, "one card viewed at most: {on:?}");
	on.into_iter().next()
}

/// Whether the composer's viewing header shows (it has a box).
fn header_shows(p: &mut Pane) -> bool {
	let header = p.el("n.focus").expect("header drawn");
	p.app.ui.rect(header).raw().h > 0.0
}

#[test]
fn the_viewed_agents_card_is_marked_and_stands_in_for_the_viewing_header() {
	let mut p = four();
	room(&mut p, 400.0);
	let composer = p.el("n").expect("composer drawn");
	let before = p.app.ui.rect(composer).raw();
	view(&mut p, "c", &[]);
	assert_eq!(viewed(&p).as_deref(), Some("c"));
	assert_eq!(selected(&p).as_deref(), Some("c"), "viewing selects its card");
	assert!(!header_shows(&mut p), "the card says it: the header gives way");
	assert_eq!(p.app.ui.rect(composer).raw(), before, "the composer as with no header");
	let card = p.el("c").expect("card c");
	let title = p
		.app
		.ui
		.attr(card, "title")
		.and_then(|v| v.text())
		.map(|v| v.into_owned());
	assert_eq!(
		title.as_deref(),
		Some("Viewing c: what you send goes to it · Esc goes back to Main")
	);
	p.frame(json!([["set", "n.focus.agent", {"text": "a"}]]));
	p.sync();
	p.sync();
	assert_eq!(viewed(&p).as_deref(), Some("a"), "the mark moves with the agent viewed");
	assert_eq!(selected(&p).as_deref(), Some("a"));
	later(&mut p, tray::REST_MS * 2.0);
	assert_eq!(selected(&p).as_deref(), Some("a"), "the selection rests on it");
	unview(&mut p);
	assert_eq!(viewed(&p), None);
	assert!(
		p.app
			.ui
			.query_all(".sf-tray-viewed")
			.expect("selector")
			.is_empty()
	);
}

#[test]
fn the_viewing_header_stays_without_a_card_to_stand_in_for_it() {
	// The dots tier: no card shows.
	let mut p = four();
	room(&mut p, tray::ROW_H - 1.0);
	view(&mut p, "c", &[]);
	assert_eq!(tier(&p), "tier-dots");
	assert!(header_shows(&mut p), "dots: the header shows");
	// An agent without a card.
	let mut p = four();
	room(&mut p, 400.0);
	view(&mut p, "elsewhere", &[]);
	assert_eq!(viewed(&p), None);
	assert!(header_shows(&mut p));
	// A nested agent: its lineage shows only in the header's crumbs.
	let mut p = four();
	room(&mut p, 400.0);
	view(&mut p, "c", &["a"]);
	assert_eq!(viewed(&p).as_deref(), Some("c"), "its card is still marked");
	assert!(header_shows(&mut p), "the crumbs keep the header");
}

#[test]
fn on_one_line_the_viewed_agents_card_stays_on_the_line() {
	let mut p = four();
	room(&mut p, 80.0);
	assert_eq!(tier(&p), "tier-row");
	view(&mut p, "c", &[]);
	assert_eq!(selected(&p).as_deref(), Some("c"));
	assert!(!header_shows(&mut p), "the line says it");
	p.frame(json!([["set", "a", {"acted": 5_000.0}], ["set", "b", {"acted": 6_000.0}]]));
	p.sync();
	for _ in 0..4 {
		later(&mut p, 3000.0);
	}
	assert_eq!(selected(&p).as_deref(), Some("c"), "not the agent that acted last");
}

/// Whether the tray is folded to its dots.
fn off(p: &Pane) -> bool {
	tier(p) == "tier-dots"
}

/// A pane of finished cards, the tray quiet, omp's main agent `main`.
fn quiet(main: &str) -> Pane {
	let mut p = pane_with(json!({"role": "omp.tray", "main": main, "quiet": true}), &[
		("a", "done"),
		("b", "done"),
		("done", "done"),
	]);
	room(&mut p, 400.0);
	p
}

#[test]
fn a_quiet_tray_at_rest_is_its_dots_and_takes_no_room() {
	let mut p = quiet("idle");
	let mut b = bare();
	room(&mut b, 400.0);
	assert!(off(&p));
	let composer = (p.el("n").expect("drawn"), b.el("n").expect("drawn"));
	assert_eq!(
		p.app.ui.rect(composer.0).raw(),
		b.app.ui.rect(composer.1).raw(),
		"the composer as with no tray"
	);
	let act = p.el("act").expect("status row");
	assert!(p.app.ui.has_class(act, "sf-tray-dotted"), "the dots in the status row");
	assert!(!p.app.ui.has_class(act, "sf-tray-low"), "in its own place");
	assert_eq!(dots(&p), ["done"], "the finished cards share a dot, none hidden");
	let dot = p.app.ui.query_all(".sf-tray-pip").expect("selector")[0];
	assert_eq!(p.app.ui.text_content(dot), "3");
	// It opens the cards on the first of them, with the keyboard.
	p.click(dot);
	p.sync();
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(selected(&p).as_deref(), Some("a"));
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
}

#[test]
fn without_cards_there_are_no_dots() {
	let mut p = pane(&[]);
	room(&mut p, 400.0);
	assert!(dots(&p).is_empty());
}

#[test]
fn left_left_opens_a_quiet_tray_with_the_keyboard_and_esc_folds_it_away() {
	let mut p = quiet("idle");
	bump(&mut p, 1);
	assert!(!off(&p));
	assert_eq!(tier(&p), "tier-full");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	later(&mut p, tray::HOLD_MS * 2.0);
	assert_eq!(tier(&p), "tier-full", "it stays while the keyboard is in it");
	key(&mut p, Key::Escape);
	assert!(off(&p), "Esc folds it to nothing");
}

#[test]
fn an_opened_quiet_tray_folds_away_once_the_pointer_has_left_it() {
	let mut p = quiet("idle");
	bump(&mut p, 1);
	// The cards open from nothing: the pointer needs them there to be over.
	later(&mut p, 400.0);
	let tray_el = p.el("tray").expect("tray drawn");
	let r = p.app.ui.rect(tray_el).raw();
	p.move_to(r.center());
	key(&mut p, Key::Escape);
	later(&mut p, tray::HOLD_MS * 2.0);
	assert!(!off(&p), "never under the pointer");
	p.move_to(Vec2::new(r.center().x, 2.0));
	later(&mut p, tray::HOLD_MS - 1.0);
	assert!(!off(&p));
	later(&mut p, 1.0);
	assert!(off(&p));
}

#[test]
fn without_room_for_cards_left_left_opens_a_quiet_tray_on_one_line() {
	let mut p = quiet("idle");
	room(&mut p, tray::ROW_H - 1.0);
	bump(&mut p, 1);
	assert_eq!(tier(&p), "tier-row", "the user asked for its cards");
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
}

#[test]
fn turning_quiet_folds_the_cards_once_settled_and_never_under_the_pointer() {
	let mut p = pane_with(json!({"role": "omp.tray", "main": "waiting"}), &FOUR);
	room(&mut p, 400.0);
	p.frame(json!([["set", "tray", {"quiet": true}]]));
	p.sync();
	later(&mut p, tray::CARDS_OUT_MS - 1.0);
	assert_eq!(tier(&p), "tier-full");
	later(&mut p, 1.0);
	assert!(off(&p));
	let mut p = pane_with(json!({"role": "omp.tray", "main": "waiting"}), &FOUR);
	room(&mut p, 400.0);
	let tray_el = p.el("tray").expect("tray drawn");
	let r = p.app.ui.rect(tray_el).raw();
	p.move_to(r.center());
	p.frame(json!([["set", "tray", {"quiet": true}]]));
	p.sync();
	later(&mut p, tray::CARDS_OUT_MS);
	later(&mut p, tray::HOLD_MS * 2.0);
	assert_eq!(tier(&p), "tier-full", "held under the pointer");
	p.move_to(Vec2::new(r.center().x, 2.0));
	later(&mut p, tray::HOLD_MS);
	assert!(off(&p));
}

#[test]
fn a_tray_no_longer_quiet_shows_its_cards_whatever_the_main_agent_does() {
	let mut p = quiet("waiting");
	p.frame(json!([["set", "tray", {"quiet": false}], ["set", "a", {"status": "running"}]]));
	p.sync();
	later(&mut p, tray::CARDS_IN_MS);
	assert!(!off(&p));
	assert_eq!(tier(&p), "tier-full");
	let mut p = quiet("working");
	p.frame(json!([["set", "tray", {"quiet": false}], ["set", "a", {"status": "running"}]]));
	p.sync();
	later(&mut p, tray::CARDS_IN_MS);
	assert_eq!(tier(&p), "tier-full", "working too: no more dots while anything is live");
}

#[test]
fn viewing_a_subagent_holds_the_cards_open_until_it_ends() {
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	let editor = p.app.ui.focused();
	assert_eq!(tier(&p), "tier-dots");
	view(&mut p, "c", &[]);
	assert_eq!(tier(&p), "tier-full", "viewing brings the cards in");
	assert_eq!(p.app.ui.focused(), editor, "without taking the keyboard");
	assert_eq!(viewed(&p).as_deref(), Some("c"));
	quiet_is(&mut p, false);
	later(&mut p, tray::CARDS_IN_MS);
	quiet_is(&mut p, true);
	later(&mut p, tray::CARDS_OUT_MS * 2.0);
	assert_eq!(tier(&p), "tier-full", "through the tray turning live and quiet again");
	assert!(!header_shows(&mut p));
	unview(&mut p);
	later(&mut p, tray::HOLD_MS - 1.0);
	assert_eq!(tier(&p), "tier-full");
	later(&mut p, 1.0);
	assert_eq!(tier(&p), "tier-dots", "the usual rule once the hold is over");
}

#[test]
fn after_viewing_ends_a_quiet_tray_folds_away_and_a_waiting_one_stays() {
	let mut p = quiet("idle");
	view(&mut p, "a", &[]);
	assert!(!off(&p));
	assert_eq!(viewed(&p).as_deref(), Some("a"));
	unview(&mut p);
	later(&mut p, tray::HOLD_MS);
	assert!(off(&p));
	let mut p = pane_with(json!({"role": "omp.tray", "main": "waiting"}), &FOUR);
	room(&mut p, 400.0);
	view(&mut p, "c", &[]);
	unview(&mut p);
	later(&mut p, tray::HOLD_MS * 2.0);
	assert_eq!(tier(&p), "tier-full");
}

/// Marks card `id` as having nothing more to show than its face
/// (`look: false`).
fn no_look(p: &mut Pane, id: &str) {
	p.frame(json!([["set", id, {"look": false}]]));
	p.sync();
}

#[test]
fn a_card_without_a_look_opens_on_a_click_and_never_expands() {
	let mut p = four();
	no_look(&mut p, "b");
	assert_eq!(click(&mut p, "b"), [act("tray.open", "b")], "no closer look asked for");
	assert_eq!(selected(&p).as_deref(), Some("b"));
	assert!(!panel_open(&p));
	// The click left the keyboard in the row, on the card it opened.
	assert_eq!(key(&mut p, Key::Space), [] as [Value; 0], "Space asks for nothing");
	assert_eq!(selected(&p).as_deref(), Some("b"));
	assert!(!panel_open(&p));
}

#[test]
fn moving_onto_a_card_without_a_look_closes_the_open_one() {
	let mut p = four();
	no_look(&mut p, "b");
	bump(&mut p, 1);
	peek(&mut p, "a");
	assert!(panel_open(&p));
	assert_eq!(key(&mut p, Key::Right), [act("tray.peek", "")], "closed, not asked for b's");
	assert_eq!(selected(&p).as_deref(), Some("b"));
}

/// Holds (a secondary press on) `el` and returns the menu it opened: the
/// node it is for and its rows.
fn hold_items(p: &mut Pane, el: NodeId) -> Option<(String, Vec<MenuItem>)> {
	let r = p.app.ui.rect(el).raw();
	p.app.ui.handle_input(InputEvent::PointerDown {
		x:       r.center().x,
		y:       r.center().y,
		button:  stencil_ui::PointerButton::Secondary,
		clicks:  1,
		pointer: stencil_ui::Pointer::default(),
		mods:    Modifiers::default(),
	});
	p.sync();
	p.view.take().into_iter().find_map(|o| match o {
		Output::Menu { node, items, .. } => Some((node, items)),
		_ => None,
	})
}

fn hold(p: &mut Pane, el: NodeId) -> Option<(String, Vec<String>)> {
	let (node, items) = hold_items(p, el)?;
	Some((node, menu_acts(items)))
}

fn menu_acts(items: Vec<MenuItem>) -> Vec<String> {
	items
		.into_iter()
		.flat_map(|item| {
			if item.actions.is_empty() {
				vec![item.act]
			} else {
				item.actions.into_iter().map(|action| action.act).collect()
			}
		})
		.collect()
}

/// The held action of a toolbar's first button (Stop's Kill).
fn held_act(items: &[MenuItem]) -> String {
	items[0].actions[0]
		.hold
		.as_ref()
		.expect("Stop holds Kill")
		.act
		.clone()
}

#[test]
fn a_read_only_tray_opens_live_and_finished_chats_without_offering_control() {
	let mut p = pane_with(json!({"role": "omp.tray", "readonly": true, "batch": true}), &[
		("a", "running"),
		("b", "done"),
	]);
	p.frame(json!([["set", "a", {"switchModel": true}]]));
	p.sync();
	for id in ["a", "b"] {
		no_look(&mut p, id);
		let el = p.el(id).expect("agent");
		assert!(hold(&mut p, el).is_none(), "nothing to control, and a click opens it");
		p.click_with(el, Modifiers { primary: true, ..Modifiers::default() });
		p.sync();
		assert_eq!(events(&mut p), [act("tray.open", id)]);
	}
	let tape = p.app.ui.query_all(".sf-tray-tape").expect("selector")[0];
	assert_eq!(p.app.ui.rect(tape).raw().w, 0.0);
	view(&mut p, "a", &[]);
	assert_eq!(viewed(&p).as_deref(), Some("a"));
	assert!(header_shows(&mut p), "the only read-only caption must stay visible");
}

#[test]
fn a_live_agents_menu_is_stop_that_holds_kill() {
	let mut p = pane(&[("a", "running"), ("b", "done"), ("done", "done")]);
	no_look(&mut p, "b");
	let a = p.el("a").expect("card a");
	let (node, items) = hold_items(&mut p, a).expect("a live card's menu");
	assert_eq!(node, "tray", "the tray's actions");
	assert_eq!(items.len(), 1, "one row of icons, nothing labeled");
	assert_eq!(menu_acts(items.clone()), ["tray.stop=a"]);
	assert!(items[0].actions[0].danger);
	// A held Stop kills at once: the hold was the confirmation.
	p.view.menu_chosen("tray", None, &held_act(&items));
	p.sync();
	assert_eq!(events(&mut p), [act("tray.kill", "a")]);
	assert!(kill_guard(&p).is_none());
	p.view.menu_chosen("tray", None, "tray.stop=a");
	p.sync();
	assert_eq!(events(&mut p), [act("tray.stop", "a")]);
	let b = p.el("b").expect("card b");
	let (_, acts) = hold(&mut p, b).expect("a settled card's menu, look or not");
	assert_eq!(acts, ["tray.kill=b", "tray.dismiss=b"]);
	let done = p.el("done").expect("the done card");
	assert!(hold(&mut p, done).is_none(), "the done card's look lists its agents");
}

#[test]
fn single_card_model_menu_passes_the_ref_even_without_batch_capability() {
	let mut p = four();
	p.frame(json!([["set", "c", {"switchModel": true}]]));
	p.sync();
	let c = p.el("c").unwrap();
	let (_, acts) = hold(&mut p, c).expect("agent menu");
	assert_eq!(acts, ["tray.stop=c", "tray.model=c"]);
	p.view.menu_chosen("tray", None, "tray.model=c");
	p.sync();
	assert_eq!(events(&mut p), [act("tray.model", "c")]);
}

/// Gives card `id` the menu omp sends for a live agent, without Stop turn
/// when `stop` is false.
fn agent_menu(p: &mut Pane, id: &str, stop: bool) {
	let mut menu = vec![json!({"id": format!("agent.steer={id}"), "label": "Steer"})];
	if stop {
		menu.push(json!({"id": format!("tray.stop={id}"), "label": "Stop turn"}));
	}
	menu.push(json!({"id": format!("tray.kill={id}"), "label": "Kill", "danger": true}));
	p.frame(json!([["set", id, {"actions": {"menu": menu}}]]));
	p.sync();
}

#[test]
fn an_agent_that_can_only_be_killed_offers_kill_alone_and_asks_again() {
	let mut p = batch_tray(&[("a", "running"), ("b", "running"), ("c", "running")]);
	agent_menu(&mut p, "a", true);
	agent_menu(&mut p, "b", false);
	let (a, b) = (p.el("a").unwrap(), p.el("b").unwrap());
	let (_, acts) = hold(&mut p, a).expect("a local agent's menu");
	assert_eq!(acts, ["tray.stop=a"]);
	let (_, acts) = hold(&mut p, b).expect("an elsewhere agent's menu");
	assert_eq!(acts, ["tray.kill=b"]);
	p.view.menu_chosen("tray", None, "tray.kill=b");
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0], "the first press only asks again");
	p.view.menu_chosen("tray", None, "tray.kill=b");
	p.sync();
	assert_eq!(events(&mut p), [act("tray.kill", "b")]);
	// A group's Stop acts on every picked agent: a range passes it over.
	modified_click(&mut p, "a", Modifiers { primary: true, ..Modifiers::default() });
	modified_click(&mut p, "c", Modifiers { shift: true, ..Modifiers::default() });
	grouped(&p, &["a", "c"]);
}

#[test]
fn every_form_of_menu_entry_says_whether_an_agent_can_be_stopped() {
	for (menu, offered) in [
		(json!(["agent.steer=b", "tray.kill=b"]), "tray.kill=b"),
		(json!(["tray.stop=b", {"id": "tray.kill=b"}]), "tray.stop=b"),
		(json!([{"act": "tray.stop=b"}, "tray.kill=b"]), "tray.stop=b"),
		(json!([{"id": "more", "items": ["tray.stop=b"]}, "tray.kill=b"]), "tray.stop=b"),
		(json!([{"id": "tray.stop=b", "hidden": true}, "tray.kill=b"]), "tray.kill=b"),
	] {
		let mut p = batch_tray(&[("a", "running"), ("b", "running")]);
		p.frame(json!([["set", "b", {"actions": {"menu": menu}}]]));
		p.sync();
		let b = p.el("b").unwrap();
		let (_, acts) = hold(&mut p, b).expect("the agent's menu");
		assert_eq!(acts, [offered], "{menu}");
	}
}

#[test]
fn stop_names_esc_only_where_esc_stops() {
	let named = |p: &Pane, side: PseudoElement| {
		let stop = p.el("stop").expect("Stop drawn");
		let ui = &p.app.ui;
		ui.children(stop)
			.iter()
			.any(|&c| ui.node(c).pseudo == Some(side))
	};
	let header = json!({"id": "focus", "k": "row", "p": {"role": "omp.composer.focus"}, "c": [
		{"id": "agent", "k": "text", "p": {"role": "omp.composer.agent", "text": "Scout"}},
	]});
	// The header counts wherever in the composer it sits.
	let wrapped = json!({"id": "top", "k": "col", "c": [header]});
	for (chat, side) in [(Chat::Spine, PseudoElement::After), (Chat::Console, PseudoElement::Before)]
	{
		let mut p = Pane::new();
		p.chat = chat;
		p.frame(json!([["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "n", "k": "col", "p": {"role": "omp.editor", "tone": "pending"}, "c": [
				{"id": "bar", "k": "row", "p": {"role": "omp.composer.bar"}, "c": [
					{"id": "stop", "k": "text", "p": {"role": "omp.composer.stop", "text": "Stop",
						"actions": {"click": "interrupt"}}},
				]},
			]},
		]}]]));
		p.sync();
		assert!(named(&p, side), "{chat:?}: the main session's Stop names its key");
		for shown in [&header, &wrapped] {
			p.frame(json!([["add", shown["id"], "n", "bar", shown]]));
			p.sync();
			assert!(!named(&p, side), "{chat:?}: esc leaves a viewed subagent");
			p.frame(json!([["del", shown["id"]]]));
			p.sync();
			assert!(named(&p, side), "{chat:?}: back on the main session");
		}
	}
}

fn batch_tray(cards: &[(&str, &str)]) -> Pane {
	let mut p = Pane::new();
	p.chat = Chat::Console;
	p.app.ui.set_viewport(1600.0, 900.0, 1.0);
	let mut p = mount(p, json!({"role": "omp.tray", "batch": true}), cards);
	wide_tray(&mut p);
	p
}

fn wide_tray(p: &mut Pane) {
	let tray = p.el("tray").unwrap();
	p.app.ui.set_style(tray, "width:1400px;max-width:none");
	p.sync();
}

fn modified_click(p: &mut Pane, id: &str, mods: Modifiers) {
	p.click_with(p.el(id).unwrap(), mods);
	p.sync();
	assert!(events(p).is_empty(), "selection must not peek or open a card");
}

#[track_caller]
fn grouped(p: &Pane, cards: &[&str]) {
	let actual: Vec<_> = p
		.app
		.ui
		.query_all(".sf-tray-card.grouped[aria-selected='true']")
		.expect("selector");
	let expected: Vec<_> = cards.iter().map(|id| p.el(id).unwrap()).collect();
	assert_eq!(actual, expected);
}

#[test]
fn batch_selection_toggles_and_keeps_a_stable_agent_only_range() {
	let mut p = batch_tray(&[
		("a", "running"),
		("job", "running"),
		("done", "done"),
		("b", "running"),
		("c", "running"),
		("d", "running"),
	]);
	p.frame(json!([["set", "job", {"item": "job"}]]));
	p.sync();
	let command = Modifiers { primary: true, ..Modifiers::default() };
	let control = Modifiers { secondary: true, ..Modifiers::default() };
	let shift = Modifiers { shift: true, ..Modifiers::default() };

	modified_click(&mut p, "a", command);
	grouped(&p, &["a"]);
	modified_click(&mut p, "d", shift);
	grouped(&p, &["a", "b", "c", "d"]);
	modified_click(&mut p, "b", shift);
	grouped(&p, &["a", "b"]);
	modified_click(&mut p, "c", control);
	grouped(&p, &["a", "b", "c"]);
	modified_click(&mut p, "c", command);
	grouped(&p, &["a", "b"]);

	let d = p.el("d").unwrap();
	let (_, acts) = hold(&mut p, d).expect("single card menu");
	assert_eq!(acts, ["tray.stop=d"]);
	grouped(&p, &[]);

	assert_eq!(click(&mut p, "a"), [act("tray.peek", "a")]);
	peek(&mut p, "a");
	wide_tray(&mut p);
	modified_click(&mut p, "c", shift);
	grouped(&p, &["a", "b", "c"]);
	assert!(key(&mut p, Key::Escape).is_empty());
	grouped(&p, &[]);
	assert_eq!(key(&mut p, Key::Escape), [act("tray.peek", "")]);
	modified_click(&mut p, "c", command);
	assert_eq!(click(&mut p, "b"), [act("tray.peek", "b")]);
	grouped(&p, &[]);
}

#[test]
fn batch_toolbar_acts_on_the_same_live_selection_and_holds_kill() {
	let mut p = batch_tray(&[("a", "running"), ("b", "queued"), ("c", "done")]);
	p.frame(json!([
		["set", "a", {"switchModel": true}],
		["set", "b", {"switchModel": true}],
		["set", "c", {"switchModel": true}],
	]));
	p.sync();
	modified_click(&mut p, "a", Modifiers { primary: true, ..Modifiers::default() });
	modified_click(&mut p, "c", Modifiers { shift: true, ..Modifiers::default() });
	grouped(&p, &["a", "b"]);
	let b = p.el("b").unwrap();
	let (_, items) = hold_items(&mut p, b).expect("menu for the live selection");
	assert_eq!(items.len(), 1);
	assert_eq!(
		items[0]
			.actions
			.iter()
			.map(|a| (a.act.as_str(), a.icon.as_deref()))
			.collect::<Vec<_>>(),
		[
			(r#"tray.batch.stop=["a","b"]"#, Some("stop")),
			(r#"tray.batch.model=["a","b"]"#, Some("asterisk")),
		],
	);
	p.view.menu_chosen("tray", None, &held_act(&items));
	p.sync();
	assert_eq!(events(&mut p), [act("tray.batch.kill", r#"["a","b"]"#)]);
	assert!(kill_guard(&p).is_none(), "a held Stop needs no second press");
	// A newly running agent cannot join a range already picked. Losing
	// model support hides the action, rather than silently targeting a subset.
	p.frame(json!([
		["set", "c", {"status": "running"}],
		["set", "b", {"switchModel": false}],
	]));
	p.sync();
	p.view.menu_chosen("tray", None, &items[0].actions[0].act);
	p.sync();
	assert_eq!(events(&mut p), [act("tray.batch.stop", r#"["a","b"]"#)]);
	grouped(&p, &["a", "b"]);
	let (_, acts) = hold(&mut p, b).unwrap();
	assert!(!acts.iter().any(|a| a.starts_with("tray.batch.model=")));
}

/// An agent card `id` named `name` as omp sends one with progress: its
/// clock at `age` ms and a three-digit tool count with its gear.
fn timed(id: &str, name: &str, age: f64) -> Value {
	json!({"id": id, "k": "col", "p": {"role": "omp.tray.card", "item": "agent", "ref": id,
		"status": "running", "aria": id}, "c": [
		{"id": format!("{id}.head"), "k": "row", "p": {"role": "omp.tray.head", "align": "center"}, "c": [
			{"id": format!("{id}.dot"), "k": "text", "p": {"role": "omp.tray.dot", "text": "●"}},
			{"id": format!("{id}.name"), "k": "text", "p": {"role": "omp.tray.name", "text": name,
				"wrap": "none", "truncate": "end"}},
			{"id": format!("{id}.time"), "k": "elapsed", "p": {"role": "omp.tray.time",
				"format": "short", "age": age}},
			{"id": format!("{id}.tools"), "k": "row", "p": {"role": "omp.tray.tools",
				"align": "center"}, "c": [
				{"id": format!("{id}.tools.n"), "k": "text", "p": {"wrap": "none",
					"spans": [{"t": "/", "s": "dim"}, {"t": "236"}]}},
				{"id": format!("{id}.tools.ic"), "k": "icon", "p": {"name": "gear", "tone": "muted"}},
			]},
		]},
	]})
}

/// A pane of `n` [`timed`] cards 47 minutes in, the first named with 12
/// characters, in a tray `width` px wide.
fn timed_pane(n: usize, width: f32) -> Pane {
	let cards: Vec<Value> = (0..n)
		.map(|i| {
			let name = if i == 0 { "IntentReview" } else { "Scan" };
			timed(&format!("t{i}"), name, 2_820_000.0)
		})
		.collect();
	let mut p = dock(
		Pane::new(),
		Some(json!({"id": "tray", "k": "col", "p": {"role": "omp.tray"},
		"c": cards})),
	);
	let tray = p.el("tray").expect("tray drawn");
	p.app
		.ui
		.set_style(tray, format!("width:{width}px;max-width:none"));
	room(&mut p, 400.0);
	p
}

#[test]
fn narrow_cards_give_up_their_clocks_second_unit_before_the_name() {
	// Two cards share 720px; beside the 20px MAIN bar three a page, each at
	// the narrowest.
	let mut wide = timed_pane(2, 720.0);
	let mut tight = timed_pane(6, 3.0 * tray::MIN_CARD + 20.0);
	let text = |p: &Pane, id: &str| p.app.ui.text_content(p.el(id).expect("drawn"));
	let width = |p: &mut Pane, id: &str| {
		let el = p.el(id).expect("drawn");
		p.app.ui.rect(el).raw().w
	};
	assert_eq!(text(&wide, "t0.time"), "47m 00s", "wide cards keep the clock as sent");
	assert!(width(&mut wide, "t0.tools.ic") > 0.0, "and the gear");
	let card = width(&mut tight, "t0");
	assert!((card - tray::MIN_CARD).abs() < 0.5, "at the narrowest: {card}");
	assert_eq!(text(&tight, "t0.time"), "47m", "one unit");
	assert!(
		width(&mut tight, "t0.tools.ic") > 0.0,
		"the narrowest card still has room for the gear"
	);
	let (whole, shown) = (width(&mut wide, "t0.name"), width(&mut tight, "t0.name"));
	assert!(shown >= whole - 0.5, "the 12-character name whole: {shown} of {whole}");
	tight.now += 60_000.0;
	tight.view.tick(&mut tight.app.ui, tight.now);
	assert_eq!(text(&tight, "t0.time"), "48m", "and it keeps counting in one unit");
}

/// The cards' ids in the order shown.
fn order(p: &Pane) -> Vec<String> {
	let ui = &p.app.ui;
	ui.children(strip(p))
		.iter()
		.filter_map(|&c| {
			ui.attr(c, "data-id")
				.and_then(|v| v.text())
				.map(|s| s.into_owned())
		})
		.collect()
}

/// The scrubber's segments' states, left to right.
fn segments(p: &Pane) -> Vec<String> {
	let ui = &p.app.ui;
	ui.query_all(".sf-tray-segs > i")
		.expect("selector")
		.into_iter()
		.map(|s| {
			ui.attr(s, "data-status")
				.and_then(|v| v.text())
				.map_or_default(|v| v.into_owned())
		})
		.collect()
}

#[test]
fn the_cards_keep_omps_order_whoever_acted_last() {
	let mut p = four();
	room(&mut p, 400.0);
	p.frame(json!([["set", "d", {"acted": 9_000.0}], ["set", "c", {"acted": 8_000.0}]]));
	p.sync();
	for _ in 0..3 {
		later(&mut p, 2_000.0);
	}
	assert_eq!(order(&p), ["a", "b", "c", "d"]);
	assert_eq!(selected(&p).as_deref(), Some("a"));
	// A new card shows where omp put it, its segment with it.
	p.frame(json!([["add", "e", "tray", "b", card("e", "queued")]]));
	p.sync();
	p.sync();
	assert_eq!(order(&p), ["a", "e", "b", "c", "d"]);
	assert_eq!(segments(&p), ["running", "queued", "failed", "running", "failed"]);
	// One line: it stays on the selection whoever acts.
	room(&mut p, 80.0);
	assert_eq!(tier(&p), "tier-row");
	p.frame(json!([["set", "c", {"acted": 20_000.0}]]));
	p.sync();
	for _ in 0..3 {
		later(&mut p, 2_000.0);
	}
	assert_eq!(selected(&p).as_deref(), Some("a"), "the line does not follow the latest agent");
}

/// The MAIN bar.
fn main_bar(p: &Pane) -> NodeId {
	p.app.ui.query_all(".sf-tray-main").expect("selector")[0]
}

#[test]
fn the_main_bar_goes_back_to_the_main_session_only_while_viewing_a_subagent() {
	let mut p = four();
	room(&mut p, 400.0);
	let bar = main_bar(&p);
	p.click(bar);
	p.sync();
	assert!(events(&mut p).is_empty(), "on the main session it only says where you are");
	let ui = &p.app.ui;
	assert_eq!(ui.attr(bar, "aria-label").and_then(|v| v.text()).as_deref(), Some("Main session"));
	assert_eq!(
		ui.attr(bar, "aria-disabled")
			.and_then(|v| v.text())
			.as_deref(),
		Some("true")
	);
	let boxes = |p: &mut Pane| -> Vec<stencil_ui::gfx::Rect> {
		["a", "b", "c", "d"]
			.map(|id| {
				let el = p.el(id).expect("card");
				p.app.ui.rect(el).raw()
			})
			.to_vec()
	};
	let before = boxes(&mut p);
	view(&mut p, "c", &[]);
	assert_eq!(boxes(&mut p), before, "the cards stay where they were");
	let title = p
		.app
		.ui
		.attr(bar, "title")
		.and_then(|v| v.text())
		.map(|v| v.into_owned());
	assert_eq!(title.as_deref(), Some("Back to Main · Esc"));
	p.click(bar);
	p.sync();
	assert_eq!(events(&mut p), [
		json!({"ev": "action", "id": "n.focus.exit", "act": "focus:Main", "sf": "s1"})
	]);
}

#[test]
fn going_back_through_the_main_bar_picks_no_card() {
	// The keyboard hands itself back (↓), or focus goes elsewhere.
	for by_key in [true, false] {
		let mut p = four();
		room(&mut p, 400.0);
		view(&mut p, "c", &[]);
		let bar = main_bar(&p);
		let at = p.app.ui.rect(bar).raw().center();
		p.move_to(at);
		p.press(at, 1);
		p.release(at);
		p.sync();
		unview(&mut p);
		if by_key {
			key(&mut p, Key::Down);
		} else {
			p.app.ui.blur();
			p.app.ui.dispatch_pending();
			p.sync();
		}
		assert!(!p.view.tray_focused(&p.app.ui), "the keyboard left the row");
		p.frame(json!([["set", "tray", {"label": "again"}]]));
		p.sync();
		later(&mut p, 300.0);
		// The pointer is still on the bar.
		assert_eq!(selected(&p).as_deref(), Some("a"), "the selection rests on the first card");
		for id in ["a", "c"] {
			assert_eq!(card_fill(&p, id), card_fill(&p, "d"), "{id} reads as any other card");
		}
		assert!(!p.app.ui.has_class(seg(&p, 2), "sel"), "nor is c marked on the scrubber");
		assert_ne!(fill(&p, bar), card_fill(&p, "d"), "the MAIN bar is lit");
	}
}

#[test]
fn without_a_way_back_the_main_bar_is_not_where_the_user_is() {
	let mut p = four();
	room(&mut p, 400.0);
	view(&mut p, "c", &[]);
	p.frame(json!([["del", "n.focus.exit"]]));
	p.sync();
	later(&mut p, 2.0 * tray::REST_MS);
	later(&mut p, 300.0);
	assert_eq!(viewed(&p).as_deref(), Some("c"));
	let bar = main_bar(&p);
	assert_eq!(fill(&p, bar), card_fill(&p, "d"), "the MAIN bar is unlit");
	assert!(p.app.ui.attr(bar, "aria-current").is_none());
	assert!(p.app.ui.has_class(seg(&p, 2), "sel"), "the viewed card keeps its selection");
	unview(&mut p);
	later(&mut p, 2.0 * tray::REST_MS);
	later(&mut p, 300.0);
	assert_ne!(fill(&p, bar), card_fill(&p, "d"), "back on the main session it is lit");
}

#[test]
fn the_cards_share_the_row_beside_the_main_bar() {
	let mut p = four();
	room(&mut p, 400.0);
	let (bar, row) = (main_bar(&p), strip(&p));
	let (bar, row) = (p.app.ui.rect(bar).raw(), p.app.ui.rect(row).raw());
	assert!((row.x - (bar.x + bar.w)).abs() < 0.5, "the cards after the bar: {bar:?} {row:?}");
	let a = p.el("a").expect("card a");
	let card = p.app.ui.rect(a).raw().w;
	// As many cards as are at least MIN_CARD wide (three of the four here).
	let per = (row.w / tray::MIN_CARD).floor();
	assert_eq!(per, 3.0, "a row of {}", row.w);
	assert!((per * card - row.w).abs() < 1.0, "{per} cards share the row: {card} of {}", row.w);
}

fn summary() -> Value {
	let mut done = card("done", "done");
	done["p"]["count"] = json!(45);
	done["p"]["aria"] = json!("45 done");
	done["c"][0]["c"][0]["p"]["text"] = json!("45 done");
	done
}

#[test]
fn the_done_summary_leaves_room_for_three_cards_at_640px() {
	let mut p = fleet(vec![card("a", "running"), card("b", "failed"), card("c", "done"), summary()]);
	tray_width(&mut p, 640.0);
	let done = p.el("done").unwrap();
	let bar = main_bar(&p);
	let row = strip(&p);
	let cards = ["a", "b", "c"].map(|id| p.el(id).unwrap());
	let ui = &mut p.app.ui;
	let (left, right) = (ui.rect(bar).raw(), ui.rect(done).raw());
	assert_eq!(right.w, left.w);
	assert_eq!(right.h, ui.rect(row).raw().h);
	assert_eq!(right.right(), ui.rect(row).raw().right());
	assert_eq!(ui.max_scroll(row)[0], 0.0);
	for card in cards {
		assert!(ui.rect(card).raw().w >= tray::MIN_CARD);
	}
	assert_eq!(p.child_text(done, "sf-tray-rail-label"), "45 done");
	p.frame(json!([["set", "done", {"count": 123, "aria": "123 done"}],
		["set", "done.name", {"text": "123 done"}]]));
	p.sync();
	assert_eq!(p.child_text(done, "sf-tray-rail-label"), "123 done");
	assert_eq!(p.app.ui.rect(done).raw(), right);
}

#[test]
fn the_done_bar_shows_its_whole_count_in_every_language() {
	// Draws once, so that the catalog is registered.
	drop(fleet(vec![card("a", "running"), summary()]));
	let locales = stencil_i18n::available_locales();
	assert!(locales.len() >= 43, "{} languages", locales.len());
	let mut cut = Vec::new();
	for locale in locales {
		for ui_font in [DESIGN_FONT, 18.0, 32.0] {
			stencil_i18n::with_locale(locale.clone(), || {
				let mut p = Pane::new();
				p.ui_font = ui_font;
				p.app.ui.set_viewport(2400.0, 2400.0, 1.0);
				let mut p = dock(
					p,
					Some(json!({"id": "tray", "k": "col", "p": {"role": "omp.tray"},
						"c": [card("a", "running"), summary()]})),
				);
				room(&mut p, 1200.0);
				for count in [2, 12, 102, 2048] {
					// What omp names it in a quiet tray.
					let name = format!("{count} more done");
					let aria = format!("{name}, finished and delivered, TrayOld");
					p.frame(json!([["set", "done", {"count": count, "aria": aria}],
						["set", "done.name", {"text": name}]]));
					p.sync();
					p.sync();
					let done = p.el("done").unwrap();
					let label = p.child(done, "sf-tray-rail-label");
					let ui = &p.app.ui;
					assert_eq!(
						ui.attr(done, "aria-label")
							.and_then(|v| v.text())
							.as_deref(),
						Some(aria.as_str())
					);
					let bar = ui.rect_now(done).raw();
					assert!(
						(bar.h - 64.0 * ui_font / DESIGN_FONT).abs() < 1.0,
						"the full tier: {bar:?}"
					);
					let text = ui.children(label)[0];
					let said = ui.text_content(label);
					let chars =
						ui.char_rects(TextPos::new(ui, text, 0), TextPos::new(ui, text, said.len()));
					let digits: String = chars
						.iter()
						.map(|(_, range, _)| &said[range.clone()])
						.filter(|c| c.bytes().all(|b| b.is_ascii_digit()))
						.collect();
					let inside = chars
						.iter()
						.map(|(_, _, rect)| *rect)
						.chain([ui.rect_now(label).raw()])
						.all(|r| {
							r.x >= bar.x - 0.5
								&& r.right() <= bar.right() + 0.5
								&& r.y >= bar.y
								&& r.bottom() <= bar.bottom()
						});
					if !inside || digits != count.to_string() {
						cut.push(format!("{locale:?} at {ui_font}px: {said:?} shows {digits:?}"));
					}
				}
			});
		}
	}
	assert!(cut.is_empty(), "{} labels cut: {:#?}", cut.len(), &cut[..cut.len().min(12)]);
}

#[test]
fn the_done_bar_and_the_cards_keep_their_widths_while_the_tray_folds() {
	/// Each card's place in the row and width, and the bar's label's size.
	fn widths(p: &mut Pane, ids: &[String]) -> Vec<(f32, f32)> {
		let row = strip(p);
		let label = p.child(p.el("done").unwrap(), "sf-tray-rail-label");
		let cards: Vec<_> = ids.iter().map(|id| p.el(id).unwrap()).collect();
		let ui = &mut p.app.ui;
		let left = ui.rect(row).raw().x;
		let mut out: Vec<_> = cards
			.into_iter()
			.map(|card| ui.rect(card).raw())
			.map(|r| (r.x - left, r.w))
			.collect();
		let label = ui.rect(label).raw();
		out.push((label.w, label.h));
		out
	}
	let height = |p: &mut Pane| {
		let row = p.app.ui.query_all(".sf-tray-cards").expect("selector")[0];
		p.app.ui.rect(row).raw().h
	};
	// One card, three that fit beside the bar, and a row that scrolls.
	for n in [1, 3, 9] {
		let mut ids: Vec<_> = (0..n).map(|i| format!("a{i}")).collect();
		let mut cards: Vec<_> = ids.iter().map(|id| card(id, "running")).collect();
		cards.push(summary());
		ids.push("done".to_owned());
		let mut p = fleet(cards);
		tray_width(&mut p, 640.0);
		let (open, full) = (widths(&mut p, &ids), height(&mut p));
		// Folds, turns back halfway, turns again halfway, folds away, unfolds.
		for (focused, steps) in [(false, 3), (true, 2), (false, 8), (true, 8)] {
			p.focused = focused;
			p.sync();
			for step in 0..=steps {
				let at = format!("{n} cards, focused {focused}, step {step}");
				assert_eq!(tier(&p), if focused { "tier-full" } else { "tier-dots" }, "{at}");
				assert_eq!(widths(&mut p, &ids), open, "{at}");
				if step < steps {
					later(&mut p, 30.0);
				}
			}
			let h = height(&mut p);
			match (focused, steps) {
				(false, 8) => assert_eq!(h, 0.0, "folded away"),
				(true, 8) => assert_eq!(h, full, "unfolded"),
				_ => assert!(h > 0.0 && h < full, "turned halfway: {h} of {full}"),
			}
		}
	}
}

#[test]
fn the_done_list_keeps_the_rows_keyboard_and_scroll_position() {
	let mut cards: Vec<_> = (0..9).map(|i| card(&format!("a{i}"), "running")).collect();
	cards.push(summary());
	let mut p = fleet(cards);
	bump(&mut p, 1);
	let row = strip(&p);
	let done = p.el("done").unwrap();
	for _ in 0..5 {
		key(&mut p, Key::Right);
	}
	let left = p.app.ui.node(row).scroll[0];
	assert!(left > 0.0);
	p.frame(json!([["del", "a8"], ["set", "done", {"count": 46, "aria": "46 done"}],
		["set", "done.name", {"text": "46 done"}]]));
	p.sync();
	assert_eq!(selected(&p).as_deref(), Some("a5"));
	assert_eq!(p.app.ui.node(row).scroll[0], left);
	key(&mut p, Key::End);
	let end = p.app.ui.node(row).scroll[0];
	assert_eq!(end, p.app.ui.max_scroll(row)[0]);
	for mouse in [false, true] {
		let open = if mouse {
			click(&mut p, "done")
		} else {
			key(&mut p, Key::Enter)
		};
		assert_eq!(open, [act("tray.peek", "done")]);
		peek(&mut p, "done");
		assert!(panel_open(&p));
		assert_eq!(
			p.app
				.ui
				.attr(done, "aria-expanded")
				.and_then(|v| v.text())
				.as_deref(),
			Some("true")
		);
		assert_eq!(p.app.ui.node(row).scroll[0], end);
		let close = if mouse {
			click(&mut p, "done")
		} else {
			key(&mut p, Key::Escape)
		};
		assert_eq!(close, [act("tray.peek", "")]);
		p.frame(json!([["del", "tray.peek"], ["set", "tray", {"peek": null}]]));
		p.sync();
		assert!(!panel_open(&p));
		assert_eq!(p.app.ui.focused(), Some(row));
		assert_eq!(selected(&p).as_deref(), Some("done"));
		assert_eq!(p.app.ui.node(row).scroll[0], end);
	}
}

/// Makes the tray `width` px wide (at most its own 720) through the dock, so
/// that it stays so when the tray draws again.
fn tray_width(p: &mut Pane, width: f32) {
	let tray = p.el("tray").expect("tray drawn");
	let ui = &mut p.app.ui;
	let dock = ui.query_all(".sf-dock").expect("selector")[0];
	let around = |ui: &mut stencil_ui::Document| ui.rect(dock).raw().w - ui.rect(tray).raw().w;
	ui.set_style(dock, "width:600px");
	let around = around(ui);
	ui.set_style(dock, format!("width:{}px", width + around));
	p.sync();
	p.sync();
	assert_eq!(p.app.ui.rect(tray).raw().w, width);
}

#[test]
fn a_summary_of_one_agent_keeps_the_card_that_names_it() {
	// omp before `count` sends the same card without it.
	for count in [json!(1), Value::Null] {
		let mut done = card("done", "done");
		done["p"]["item"] = json!("done");
		done["p"]["count"] = count.clone();
		done["c"][0]["c"][0]["p"]["text"] = json!("1 done");
		done["c"].as_array_mut().unwrap().push(json!({
			"id": "done.doing", "k": "text", "p": {"role": "omp.tray.doing", "text": "TrayOld"}
		}));
		let mut p = fleet(vec![card("a", "running"), done]);
		tray_width(&mut p, 640.0);
		let (done, line) = (p.el("done").unwrap(), p.el("done.doing").unwrap());
		let bar = main_bar(&p);
		assert!(p.app.ui.rect(done).raw().w >= tray::MIN_CARD, "count {count}: a card");
		assert!(p.app.ui.rect(line).raw().w > 0.0, "count {count}: the agent's name shows");
		// A second agent folds in, and leaves again.
		p.frame(json!([["set", "done", {"count": 2}]]));
		p.sync();
		p.sync();
		let bar = p.app.ui.rect(bar).raw().w;
		assert_eq!(p.app.ui.rect(done).raw().w, bar);
		p.frame(json!([["set", "done", {"count": 1}]]));
		p.sync();
		p.sync();
		assert!(p.app.ui.rect(done).raw().w >= tray::MIN_CARD);
		assert!(p.app.ui.rect(line).raw().w > 0.0);
	}
}

#[test]
fn a_summary_with_no_other_card_keeps_the_card_that_names_its_agents() {
	let mut done = summary();
	done["c"].as_array_mut().unwrap().push(json!({
		"id": "done.doing", "k": "text", "p": {"role": "omp.tray.doing", "text": "TrayOld"}
	}));
	let mut p = fleet(vec![card("a", "running"), done]);
	tray_width(&mut p, 640.0);
	let [done, name, line] = ["done", "done.name", "done.doing"].map(|id| p.el(id).unwrap());
	let bar = main_bar(&p);
	let bar = p.app.ui.rect(bar).raw().w;
	assert_eq!(p.app.ui.rect(done).raw().w, bar);
	// The only other agent folds into the summary.
	p.frame(json!([["del", "a"], ["set", "done", {"count": 46}]]));
	p.sync();
	p.sync();
	let ui = &mut p.app.ui;
	assert_eq!(ui.rect(done).raw().w, tray::LONE);
	assert!(ui.rect(name).raw().w > 0.0, "the summary's name shows");
	assert!(ui.rect(line).raw().w > 0.0, "the agents' names show");
	// The next agent makes it a bar again.
	p.frame(json!([["add", "b", "tray", "done", card("b", "running")]]));
	p.sync();
	p.sync();
	assert_eq!(p.app.ui.rect(done).raw().w, bar);
}

#[test]
fn the_scrubbers_window_and_the_fade_follow_a_row_that_starts_or_stops_overflowing() {
	/// Where the underline ends, as a share of the scrubber.
	fn seen(p: &mut Pane) -> f32 {
		let ui = &mut p.app.ui;
		let segs = ui.query_all(".sf-tray-segs").expect("selector")[0];
		let win = ui.query_all(".sf-tray-win").expect("selector")[0];
		let (segs, win) = (ui.rect(segs).raw(), ui.rect(win).raw());
		(win.right() - segs.x) / segs.w
	}
	let more = |p: &Pane| p.app.ui.has_class(p.el("tray").unwrap(), "more-r");
	let row = |ids: &[&str], width: f32| {
		let mut cards: Vec<_> = ids.iter().map(|id| card(id, "running")).collect();
		cards.push(summary());
		let mut p = fleet(cards);
		tray_width(&mut p, width);
		p
	};
	// An agent folds into the summary.
	let mut p = row(&["a", "b", "c", "d"], 640.0);
	assert!(more(&p));
	assert!((seen(&mut p) - 0.6).abs() < 0.01, "three of the five: {}", seen(&mut p));
	p.frame(json!([["del", "d"], ["set", "done", {"count": 46}]]));
	p.sync();
	assert!(!more(&p));
	assert!((seen(&mut p) - 1.0).abs() < 0.01, "all of them: {}", seen(&mut p));
	// The pane narrows by less than the bar's width: the bar goes out of sight.
	tray_width(&mut p, 639.0);
	assert!(more(&p), "the bar is past the edge");
	assert!((seen(&mut p) - 0.75).abs() < 0.01, "the three cards: {}", seen(&mut p));
	// The pane widens until the row fits.
	tray_width(&mut p, 640.0);
	assert!(!more(&p));
	assert!((seen(&mut p) - 1.0).abs() < 0.01, "all of them: {}", seen(&mut p));
}

#[test]
fn a_lone_card_beside_the_done_bar_keeps_its_width() {
	let mut p = fleet(vec![card("a", "running"), summary()]);
	tray_width(&mut p, 640.0);
	let (a, done, row) = (p.el("a").unwrap(), p.el("done").unwrap(), strip(&p));
	let ui = &mut p.app.ui;
	assert_eq!(ui.rect(a).raw().w, tray::LONE);
	assert_eq!(ui.rect(done).raw().right(), ui.rect(row).raw().right());
}

#[test]
fn the_main_bar_is_one_plate_from_the_cards_top_to_the_trays_foot() {
	let mut p = four();
	room(&mut p, 400.0);
	later(&mut p, 300.0);
	assert_eq!(tier(&p), "tier-full");
	let reaches = |p: &mut Pane, when: &str| {
		let (tray_el, bar) = (p.el("tray").expect("tray drawn"), main_bar(p));
		let ui = &mut p.app.ui;
		let cards = ui.query_all(".sf-tray-cards").expect("selector")[0];
		let (bar, cards, foot) = (ui.rect(bar).raw(), ui.rect(cards).raw(), ui.rect(tray_el).raw());
		assert!(
			(bar.y - cards.y).abs() < 0.5,
			"{when}: the bar starts with the cards: {bar:?} {cards:?}"
		);
		assert!(
			(bar.y + bar.h - (foot.y + foot.h)).abs() < 0.5,
			"{when}: the bar runs to the tray's foot: {bar:?} {foot:?}"
		);
	};
	reaches(&mut p, "on the main session");
	view(&mut p, "c", &[]);
	later(&mut p, tray::REST_MS * 2.0);
	bump(&mut p, 1);
	key(&mut p, Key::Home);
	assert!(p.app.ui.has_class(main_bar(&p), "sel"), "Home puts the keyboard on the MAIN bar");
	later(&mut p, 300.0);
	reaches(&mut p, "viewing a subagent, the keyboard on the bar");
}

#[test]
fn the_scrubbers_label_stays_on_the_tray_for_a_name_longer_than_the_last() {
	let long =
		"Watch chain13.sh (Stages 39-43) stage transitions and completion of every queued job";
	let mut p = dock(
		Pane::new(),
		Some(json!({"id": "tray", "k": "col", "p": {"role": "omp.tray"}, "c": [
			card("a", "running"), timed("b", long, 1_000.0),
		]})),
	);
	room(&mut p, 400.0);
	let ui = &mut p.app.ui;
	let segs = ui.query_all(".sf-tray-segs > i").expect("selector");
	let cards = ui.query_all(".sf-tray-cards").expect("selector")[0];
	let tip = ui.query_all(".sf-tray-tip").expect("selector")[0];
	let (short, at) = (ui.rect(segs[0]).raw().center(), ui.rect(segs[1]).raw().center());
	// The short name first: the label's last layout is narrow when the long one
	// comes.
	p.move_to(short);
	p.move_to(at);
	let ui = &mut p.app.ui;
	let (box_, label) = (ui.rect(cards).raw(), ui.rect(tip).raw());
	assert!(ui.has_class(tip, "on"), "hovering names the card");
	assert!(
		label.x >= box_.x && label.x + label.w <= box_.x + box_.w,
		"the label {label:?} inside the tray {box_:?}"
	);
}

/// Presses `key` with Shift at the focused element and syncs; returns what
/// it sent.
fn shifted(p: &mut Pane, key: Key) -> Vec<Value> {
	let mods = Modifiers { shift: true, ..Modifiers::default() };
	p.app.ui.update(p.now);
	p.app.ui.handle_input(InputEvent::KeyDown {
		key,
		mods,
		repeat: false,
		physical: stencil_ui::Physical::default(),
	});
	p.app.ui.handle_input(InputEvent::KeyUp {
		key,
		mods,
		physical: stencil_ui::Physical::default(),
	});
	p.sync();
	events(p)
}

#[test]
fn space_only_ever_looks_closer() {
	let mut p = four();
	no_look(&mut p, "b");
	room(&mut p, 400.0);
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Space), [] as [Value; 0], "no look: nothing");
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Space), [act("tray.peek", "c")]);
}

#[test]
fn entering_the_dots_starts_on_the_first_dot_every_time() {
	let mut p = four();
	room(&mut p, tray::ROW_H - 1.0);
	bump(&mut p, 1);
	assert_eq!(tier(&p), "tier-dots");
	assert_eq!(selected(&p).as_deref(), Some("a"), "the first card, on its dot");
	key(&mut p, Key::Right);
	key(&mut p, Key::Escape);
	bump(&mut p, 2);
	assert_eq!(selected(&p).as_deref(), Some("a"), "not where the keyboard was");
}

#[test]
fn dots_stand_for_the_cards_that_have_one_while_settled_cards_have_none() {
	let mut p = pane(&[("s", "done"), ("a", "running"), ("t", "stopped"), ("c", "running")]);
	room(&mut p, tray::ROW_H - 1.0);
	bump(&mut p, 1);
	assert_eq!(dots(&p), ["running", "running"]);
	assert_eq!(selected(&p).as_deref(), Some("a"), "the keyboard starts on the first dot's card");
	key(&mut p, Key::Right);
	assert_eq!(selected(&p).as_deref(), Some("c"), "→ passes the card without a dot");
	key(&mut p, Key::Left);
	assert_eq!(selected(&p).as_deref(), Some("a"));
	let dot = p.app.ui.query_all(".sf-tray-pip").expect("selector")[1];
	let r = p.app.ui.rect(dot).raw();
	p.move_to(r.center());
	p.sync();
	assert_eq!(selected(&p).as_deref(), Some("c"), "the second dot is the fourth card's");
}

#[test]
fn the_row_keeps_the_navigation_keys_and_gives_the_keyboard_back_on_down_and_tab() {
	let mut p = four();
	room(&mut p, 400.0);
	let editor = p.app.ui.focused();
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Up), [] as [Value; 0]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)), "↑ does nothing");
	assert_eq!(selected(&p).as_deref(), Some("b"));
	key(&mut p, Key::Down);
	assert_eq!(p.app.ui.focused(), editor, "↓ goes back to the composer");
	bump(&mut p, 2);
	key(&mut p, Key::Tab);
	assert_eq!(p.app.ui.focused(), editor, "Tab goes back to the composer");
	bump(&mut p, 3);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	shifted(&mut p, Key::Tab);
	assert_eq!(p.app.ui.focused(), editor, "and ⇧Tab");
}

#[test]
fn switching_agents_keeps_the_keyboard_when_the_program_replaces_the_tray() {
	let mut p = four();
	room(&mut p, 400.0);
	let editor = p.app.ui.focused();
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "b")]);
	p.frame(json!([
		["del", "tray"],
		["add", "next", "dock", "g", {"id": "next", "k": "col", "p": {"role": "omp.tray"},
			"c": [card("first", "running"), card("second", "running")]}],
	]));
	p.sync();
	view(&mut p, "second", &[]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	key(&mut p, Key::Left);
	assert_eq!(key(&mut p, Key::Enter), [
		json!({"ev": "action", "id": "next", "act": "tray.open", "value": "first", "sf": "s1"})
	]);
	key(&mut p, Key::Down);
	assert_eq!(p.app.ui.focused(), editor);
}

#[test]
fn the_keyboard_enters_on_the_viewed_agents_card_and_reaches_main_from_the_first() {
	let mut p = four();
	room(&mut p, 400.0);
	bump(&mut p, 1);
	key(&mut p, Key::Left);
	assert_eq!(selected(&p).as_deref(), Some("a"), "on the main session ← stops at the first card");
	key(&mut p, Key::Escape);
	view(&mut p, "c", &[]);
	later(&mut p, tray::REST_MS * 2.0);
	bump(&mut p, 2);
	assert_eq!(selected(&p).as_deref(), Some("c"), "it starts on the viewed agent's card");
	key(&mut p, Key::Home);
	assert_eq!(selected(&p), None, "the MAIN bar has the keyboard");
	assert!(p.app.ui.has_class(main_bar(&p), "sel"));
	let exit = json!({"ev": "action", "id": "n.focus.exit", "act": "focus:Main", "sf": "s1"});
	assert_eq!(key(&mut p, Key::Enter), std::slice::from_ref(&exit), "⏎ on the bar goes back");
	key(&mut p, Key::Right);
	assert_eq!(selected(&p).as_deref(), Some("a"));
	assert_eq!(key(&mut p, Key::Left), [] as [Value; 0], "← from the first card stops on the bar");
	assert!(p.app.ui.has_class(main_bar(&p), "sel"));
	assert_eq!(key(&mut p, Key::Left), [exit], "← again goes back");
	unview(&mut p);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)), "the keyboard stays, to switch on");
	assert!(p.app.ui.has_class(main_bar(&p), "sel"), "on the MAIN bar");
	key(&mut p, Key::Right);
	assert_eq!(selected(&p).as_deref(), Some("a"));
	key(&mut p, Key::Left);
	assert_eq!(selected(&p).as_deref(), Some("a"), "back on main the bar is no stop");
}

#[test]
fn a_click_that_opens_a_look_takes_the_keyboard_and_esc_closes_it() {
	let mut p = four();
	room(&mut p, 400.0);
	assert_eq!(click(&mut p, "c"), [act("tray.peek", "c")]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)), "the look's keys are the row's");
	peek(&mut p, "c");
	assert_eq!(key(&mut p, Key::Escape), [act("tray.peek", "")]);
	assert!(p.view.echoes_escape(p.now), "an Escape right after is dropped");
	p.now += tray::ESC_ECHO_MS;
	assert!(!p.view.echoes_escape(p.now));
	// From the composer, the host closes the look instead.
	key(&mut p, Key::Down);
	assert_ne!(p.app.ui.focused(), Some(strip(&p)));
	assert!(p.view.look_open());
	assert!(p.view.close_look(p.now));
	p.sync();
	assert_eq!(events(&mut p), [act("tray.peek", "")]);
}

#[test]
fn a_sheet_omp_opens_from_the_tray_keeps_the_keyboard() {
	let mut p = pane(&[("a", "running"), ("j", "running")]);
	p.frame(json!([["set", "j", {"item": "job"}]]));
	p.sync();
	room(&mut p, 400.0);
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "j")]);
	// omp mounts its jobs sheet and focuses it in the same frame.
	p.frame(json!([
		["add", "layer", "s1", null, {"id": "layer", "k": "col", "c": [
			{"id": "sheet.q", "k": "input", "p": {"text": ""}},
		]}],
		["focus", "sheet.q"],
	]));
	p.sync();
	// The host puts the keyboard where omp asked; the tray must not hold
	// it, nor ask for the composer again as its holds end.
	let tray_el = p.el("tray").expect("tray drawn");
	let in_tray = |p: &Pane| {
		p.app
			.ui
			.focused()
			.is_some_and(|f| p.app.ui.inclusive_ancestors(f).any(|a| a == tray_el))
	};
	assert!(!in_tray(&p), "the keyboard left the tray for the sheet");
	p.view.take();
	later(&mut p, tray::HOLD_MS * 2.0);
	later(&mut p, tray::CARDS_OUT_MS * 2.0);
	assert!(!in_tray(&p), "and the tray does not take it back as its holds end");
	let composes = p
		.view
		.take()
		.into_iter()
		.filter(|o| matches!(o, Output::Compose))
		.count();
	assert_eq!(composes, 0, "nor sends the keyboard to the composer under the sheet");
}

#[test]
fn switching_agents_from_the_row_keeps_the_keyboard_there() {
	let mut p = four();
	room(&mut p, 400.0);
	bump(&mut p, 1);
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "b")]);
	// omp switches the view: the viewing header, its composer and
	// transcript change under the row.
	view(&mut p, "b", &[]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)), "the keyboard stays in the row");
	assert_eq!(selected(&p).as_deref(), Some("b"), "on the card opened");
	key(&mut p, Key::Right);
	assert_eq!(key(&mut p, Key::Enter), [act("tray.open", "c")]);
	p.frame(json!([["set", "n.focus.agent", {"text": "c"}]]));
	p.sync();
	p.sync();
	later(&mut p, tray::REST_MS * 2.0);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	assert_eq!(selected(&p).as_deref(), Some("c"));
	// ←← in the row moves the selection; it never leaves it.
	key(&mut p, Key::Left);
	key(&mut p, Key::Left);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	assert_eq!(selected(&p).as_deref(), Some("a"));
	// A click on a card without a look opens it and takes the keyboard too
	// (one on the page shown: three cards share the row).
	no_look(&mut p, "b");
	key(&mut p, Key::Tab);
	assert_ne!(p.app.ui.focused(), Some(strip(&p)), "Tab goes to the composer");
	assert_eq!(click(&mut p, "b"), [act("tray.open", "b")]);
	assert_eq!(p.app.ui.focused(), Some(strip(&p)));
	assert_eq!(selected(&p).as_deref(), Some("b"));
}

#[test]
fn the_status_row_floats_above_the_tray_as_with_no_tray() {
	let mut p = four();
	room(&mut p, 400.0);
	let mut b = bare();
	room(&mut b, 400.0);
	let (with, without) = (p.el("act").expect("drawn"), b.el("act").expect("drawn"));
	let (rw, rb) = (p.app.ui.rect(with).raw(), b.app.ui.rect(without).raw());
	assert_eq!((rw.x, rw.w, rw.h), (rb.x, rb.w, rb.h), "the same box");
	let classes = |p: &Pane, el: NodeId| {
		let ui = &p.app.ui;
		["sf-tray-dotted", "sf-tray-low"].map(|c| ui.has_class(el, c))
	};
	assert_eq!(classes(&p, with), classes(&b, without), "and the same classes");
	let tray = p.el("tray").expect("tray drawn");
	assert!(p.app.ui.rect(tray).raw().y >= rw.y + rw.h, "the tray starts under it");
}

/// omp redraws its status row as another kind (its empty slot is a col, its
/// activity line a row) while the pane is out of sight: the row is freed with
/// the dots in it, and the tray mounts them again in the next one.
#[test]
fn the_dots_come_back_after_omp_redraws_the_status_row_out_of_sight() {
	let mut p = pane_with(json!({"role": "omp.tray", "quiet": true}), &FOUR);
	room(&mut p, 400.0);
	assert_eq!(dots(&p).len(), 4);
	p.unseen = true;
	p.frame(json!([["del", "act"], ["add", "act", "dock", "tray", {"id": "act", "k": "col"}]]));
	p.sync();
	p.frame(json!([
		["del", "act"],
		["add", "act", "dock", "tray", {"id": "act", "k": "row", "p": {"role": "omp.hud.activity"}, "c": [
			{"id": "act.status", "k": "text", "p": {"text": "Working"}},
		]}],
	]));
	p.sync();
	p.unseen = false;
	p.sync();
	assert_eq!(tier(&p), "tier-dots");
	assert_eq!(dots(&p), ["running", "failed", "running", "failed"]);
	let head = p.el("act").expect("status row drawn");
	let dots_el = p.app.ui.query_all(".sf-tray-dots").expect("selector")[0];
	assert_eq!(p.app.ui.parent(dots_el), Some(head), "back in the status row");
}

/// An agent that only waits on its own agents (`waiting`) is told apart from
/// one at work on its card, its segment and its dot, which keeps its card's
/// place.
#[test]
fn a_waiting_agent_is_marked_apart_from_working_ones() {
	let mut p =
		pane_with(json!({"role": "omp.tray", "quiet": true}), &[("w", "running"), ("r", "running")]);
	p.frame(json!([["set", "w", {"waiting": true}]]));
	p.sync();
	room(&mut p, 400.0);
	let ui = &p.app.ui;
	let waiting = |el: NodeId| ui.attr(el, "data-waiting").is_some();
	let [w, r] = ["w", "r"].map(|id| p.el(id).expect("card drawn"));
	assert!(waiting(w) && !waiting(r), "the cards");
	let pips = ui.query_all(".sf-tray-pip").expect("selector");
	let labels: Vec<_> = pips
		.iter()
		.map(|&el| {
			(
				ui.attr(el, "aria-label")
					.and_then(|v| v.text())
					.map(|s| s.into_owned()),
				waiting(el),
			)
		})
		.collect();
	assert_eq!(
		labels,
		[(Some("w, waiting".to_owned()), true), (Some("r, running".to_owned()), false)],
		"in card order"
	);
}

/// A failed card `id` that says why (`omp.tray.why`) with buttons `acts`
/// (label, click), as omp sends one.
fn failing(id: &str, why: &str, acts: &[(&str, &str)]) -> Value {
	let mut c = card(id, "failed");
	let buttons: Vec<Value> = acts
		.iter()
		.enumerate()
		.map(|(i, (label, click))| {
			json!({"id": format!("{id}.b{i}"), "k": "button",
				"p": {"text": label, "size": "sm", "actions": {"click": click}}})
		})
		.collect();
	c["c"].as_array_mut().expect("children").extend([
		json!({"id": format!("{id}.why"), "k": "text", "p": {"role": "omp.tray.why", "text": why}}),
		json!({"id": format!("{id}.acts"), "k": "row", "p": {"role": "omp.tray.acts"}, "c": buttons}),
	]);
	c
}

/// Retry and Log, a failed card's buttons.
fn retry_log(id: &str) -> [(String, String); 2] {
	[("Retry".into(), format!("tray.retry={id}")), ("Log".into(), format!("tray.thread={id}"))]
}

/// A pane whose tray holds `cards` as given.
fn fleet(cards: Vec<Value>) -> Pane {
	let mut p = dock(
		Pane::new(),
		Some(json!({"id": "tray", "k": "col", "p": {"role": "omp.tray"}, "c": cards})),
	);
	room(&mut p, 400.0);
	p
}

#[test]
fn an_agents_result_replaces_its_tool_preview_on_one_line() {
	let mut agent = card("review", "running");
	agent["c"].as_array_mut().unwrap().push(json!({
		"id": "doing", "k": "row", "p": {"role": "omp.tray.doing", "align": "center"},
		"c": [{"id": "call", "k": "text", "p": {
			"role": "omp.tray.call", "spans": [{"t": "Thinking"}],
			"wrap": "none", "truncate": "end", "grow": 1, "shrink": 1
		}}]
	}));
	let mut p = fleet(vec![agent]);
	view(&mut p, "review", &[]);
	for (status, spans, expected) in [
		("running", json!([{"t":"Read","s":"strong"}, {"t":" settings.rs"}]), "settings.rs"),
		("done", json!([{"t":"34 tests passed."}]), "34 tests passed."),
		("running", json!([{"t":"Read","s":"strong"}, {"t":" tray.rs"}]), "tray.rs"),
		("done", json!([{"t":"34 tests passed."}]), "34 tests passed."),
	] {
		p.frame(json!([["set", "review", {"status": status}], ["set", "call", {"spans": spans}]]));
		p.sync();
		let call = p.el("call").unwrap();
		let row = p.el("doing").unwrap();
		assert_eq!(p.app.ui.text_content(call), expected);
		let call = p.app.ui.rect(call).raw();
		let row = p.app.ui.rect(row).raw();
		assert!(
			call.h > 0.0 && call.y >= row.y && call.bottom() <= row.bottom(),
			"{call:?} in {row:?}"
		);
	}
}

/// The shape (`data-g`) and word of the cards' heads, in card order.
fn grammar(p: &Pane) -> Vec<(String, String)> {
	let ui = &p.app.ui;
	let shapes = ui
		.query_all(".sf-tray-strip .sf-tray-g")
		.expect("selector")
		.into_iter()
		.filter_map(|el| {
			ui.attr(el, "data-g")
				.and_then(|v| v.text())
				.map(|s| s.into_owned())
		});
	let words = ui
		.query_all(".sf-tray-strip .sf-tray-word")
		.expect("selector")
		.into_iter()
		.map(|el| ui.text_content(el));
	shapes.zip(words).collect()
}

/// The counts per state on the lane or line: each state's shape and count.
fn counted(p: &Pane) -> Vec<(String, String)> {
	let ui = &p.app.ui;
	ui.query_all(".sf-tray-counts > [data-status]")
		.expect("selector")
		.into_iter()
		.map(|el| {
			let shape = ui
				.children(el)
				.first()
				.and_then(|&g| ui.attr(g, "data-g"))
				.and_then(|v| v.text());
			(shape.map_or_default(|s| s.into_owned()), ui.text_content(el))
		})
		.collect()
}

#[test]
fn a_cards_state_reads_as_a_shape_and_a_word() {
	let p = fleet(vec![
		card("y", "failed"),
		card("q", "queued"),
		card("z", "running"),
		card("v", "done"),
		card("s", "stopped"),
	]);
	let pairs: Vec<(&str, &str)> = [
		("failed", "failed"),
		("queued", "queued"),
		("running", "running"),
		("done", "done"),
		("stopped", "stopped"),
	]
	.into();
	let got = grammar(&p);
	assert_eq!(
		got.iter()
			.map(|(g, w)| (g.as_str(), w.as_str()))
			.collect::<Vec<_>>(),
		pairs
	);
}

#[test]
fn a_failed_cards_button_retries_it_and_its_menu_kills_or_dismisses() {
	let y = retry_log("y");
	let mut p = fleet(vec![
		failing("y", "error[E0425] cpu.rs:652", &y.each_ref().map(|(l, c)| (l.as_str(), c.as_str()))),
		card("z", "running"),
	]);
	let retry = p.el("y.b0").expect("button drawn");
	p.click(retry);
	p.sync();
	let on = |id: &str, act: &str, value: &str| json!({"ev": "action", "id": id, "act": act, "value": value, "sf": "s1"});
	assert_eq!(
		events(&mut p),
		[on("y.b0", "tray.retry", "y")],
		"the button's own click, no closer look"
	);
	let y = p.el("y").expect("card y");
	let (_, acts) = hold(&mut p, y).expect("its menu");
	assert_eq!(acts, ["tray.kill=y", "tray.dismiss=y"]);
}

#[test]
fn a_press_the_row_scrolls_under_clicks_nothing() {
	let cards: Vec<Value> = (0..8)
		.map(|i| {
			let id = format!("x{i}");
			let acts = retry_log(&id);
			failing(&id, "exit 1", &acts.each_ref().map(|(l, c)| (l.as_str(), c.as_str())))
		})
		.collect();
	let mut p = fleet(cards);
	let button = p.el("x0.b0").expect("button drawn");
	let at = p.app.ui.rect(button).raw().center();
	p.press(at, 1);
	let s = strip(&p);
	p.app
		.ui
		.scroll_to(s, 120.0, 0.0, stencil_ui::ScrollBehavior::Instant);
	p.sync();
	p.release(at);
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0]);
}

/// Turns the wheel by `dy` px at `at`.
fn wheel(p: &mut Pane, at: Vec2, dy: f32, precise: bool) {
	p.app.ui.handle_input(InputEvent::Wheel {
		x: at.x,
		y: at.y,
		dx: 0.0,
		dy,
		precise,
		phase: ScrollPhase::None,
		momentum: ScrollPhase::None,
		mods: Modifiers::default(),
	});
}

#[test]
fn a_mouse_notch_moves_the_row_one_card_whatever_its_px() {
	let ids: Vec<String> = (0..12).map(|i| format!("w{i}")).collect();
	let cards: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "running")).collect();
	// A notch's px on macOS, on Linux and on Windows (three lines).
	for notch in [40.0, 53.0, 100.0] {
		let mut p = pane(&cards);
		let s = strip(&p);
		let at = p.app.ui.rect(s).raw().center();
		let mut x = |id: &str| {
			let el = p.el(id).expect("card drawn");
			p.app.ui.rect(el).raw().x
		};
		let card = x("w1") - x("w0");
		p.move_to(at);
		// A partial trackpad step the other way must not cancel the first notch.
		wheel(&mut p, at, -tray::WHEEL_STEP / 2.0, true);
		for (turns, want) in [(&[1.0][..], 1.0), (&[1.0, 1.0], 3.0), (&[-1.0], 2.0)] {
			for turn in turns {
				wheel(&mut p, at, turn * notch, false);
			}
			for _ in 0..60 {
				p.pass(16.0);
			}
			let shown = p.app.ui.node(s).scroll.x / card;
			assert!((shown - want).abs() < 0.05, "{notch} px, {turns:?}: at card {shown}, not {want}");
		}
		// A trackpad's travel adds up to a card.
		for _ in 0..4 {
			wheel(&mut p, at, tray::WHEEL_STEP / 4.0, true);
		}
		for _ in 0..60 {
			p.pass(16.0);
		}
		let shown = p.app.ui.node(s).scroll.x / card;
		assert!((shown - 3.0).abs() < 0.05, "a trackpad's {} px: at card {shown}", tray::WHEEL_STEP);
	}
}

#[test]
fn on_one_line_a_mouse_notch_rolls_one_card() {
	let mut p = pane(&[("a", "running"), ("b", "running"), ("c", "running"), ("d", "running")]);
	room(&mut p, tray::ROW_H);
	assert_eq!(tier(&p), "tier-row");
	let at = p.app.ui.rect(p.el("a").expect("card drawn")).raw().center();
	for (turn, want) in [(0.0, "a"), (1.0, "b"), (-0.0, "b"), (1.0, "c"), (-1.0, "b")] {
		wheel(&mut p, at, turn * 100.0, false);
		p.sync();
		assert_eq!(selected(&p).as_deref(), Some(want));
	}
}

#[test]
fn on_one_line_the_tray_is_an_urgency_bar() {
	let x = retry_log("x");
	let mut p = fleet(vec![
		failing("x", "error[E0425] cpu.rs:652", &x.each_ref().map(|(l, c)| (l.as_str(), c.as_str()))),
		card("y", "failed"),
		card("z", "running"),
		card("w", "running"),
		card("v", "done"),
	]);
	room(&mut p, tray::ROW_H);
	assert_eq!(tier(&p), "tier-row");
	assert_eq!(selected(&p).as_deref(), Some("x"), "the most urgent");
	let n = |shape: &str, count: &str| (shape.to_owned(), count.to_owned());
	assert_eq!(counted(&p), [n("failed", "2"), n("running", "2"), n("done", "1")]);
	let (retry, log) = (p.el("x.b0").expect("drawn"), p.el("x.b1").expect("drawn"));
	assert!(p.app.ui.rect(retry).raw().w > 0.0, "its first action on the line");
	assert!(p.app.ui.rect(log).raw().w <= 0.0, "the rest in its menu");
}

#[test]
fn the_done_card_counts_as_the_agents_it_stands_for() {
	let mut done = card("done", "done");
	done["p"]["item"] = json!("done");
	done["p"]["count"] = json!(8);
	let mut p = fleet(vec![card("z", "running"), card("w", "running"), card("v", "done"), done]);
	let n = |shape: &str, count: &str| (shape.to_owned(), count.to_owned());
	assert_eq!(counted(&p), [n("running", "2"), n("done", "9")]);
	let ui = &p.app.ui;
	let counts = ui.query_all(".sf-tray-counts").expect("selector")[0];
	assert_eq!(
		ui.attr(counts, "title").and_then(|v| v.text()).as_deref(),
		Some("2 running · 9 done")
	);
	room(&mut p, tray::ROW_H - 1.0);
	assert_eq!(tier(&p), "tier-dots");
	let ui = &p.app.ui;
	let pips: Vec<String> = ui
		.query_all(".sf-tray-pip")
		.expect("selector")
		.into_iter()
		.map(|el| ui.text_content(el))
		.collect();
	assert_eq!(pips, ["", ""], "no ✓ for the finished agents while two still run");
}

#[test]
fn the_tape_opens_from_its_button() {
	let mut p = four();
	room(&mut p, 400.0);
	let tape = p.app.ui.query_all(".sf-tray-tape").expect("selector")[0];
	p.click(tape);
	p.sync();
	assert_eq!(events(&mut p), [act("fleet.tape", "on")]);
}

/// The "Kill? Press again" button over a card, if one shows.
fn kill_guard(p: &Pane) -> Option<NodeId> {
	p.app
		.ui
		.query_all(".sf-tray-kill")
		.expect("selector")
		.first()
		.copied()
}

#[test]
fn kill_takes_a_second_press_in_time() {
	let mut p = four();
	p.view.menu_chosen("tray", None, "tray.kill=a");
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0], "the first press only asks again");
	assert!(kill_guard(&p).is_some());
	p.view.menu_chosen("tray", None, "tray.kill=a");
	p.sync();
	assert_eq!(events(&mut p), [act("tray.kill", "a")]);
	assert!(kill_guard(&p).is_none());
	// The guard's own button is the second press; past its time, it is gone.
	p.view.menu_chosen("tray", None, "tray.kill=c");
	p.sync();
	let guard = kill_guard(&p).expect("guard drawn");
	p.click(guard);
	p.sync();
	assert_eq!(events(&mut p), [act("tray.kill", "c")]);
	p.view.menu_chosen("tray", None, "tray.kill=c");
	p.sync();
	later(&mut p, tray::KILL_MS);
	assert!(kill_guard(&p).is_none());
	p.view.menu_chosen("tray", None, "tray.kill=c");
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0], "a late second press is a first one again");
}

/// Shows the closer look at card `r` with every button omp gives one.
fn look(p: &mut Pane, r: &str) {
	let button = |key: &str, act: String| {
		json!({"id": format!("look.{key}"), "k": "button",
			"p": {"text": key, "size": "sm", "actions": {"click": act}}})
	};
	p.frame(json!([
		["set", "tray", {"peek": r}],
		["add", "look", "tray", null, {"id": "look", "k": "col", "p": {"role": "omp.tray.peek", "ref": r}, "c": [
			{"id": "look.head", "k": "row", "p": {"role": "omp.tray.peek.head"}, "c": [
				{"id": "look.name", "k": "text", "p": {"role": "omp.tray.name", "text": r}},
				button("open", format!("tray.open={r}")),
				button("stop", format!("tray.stop={r}")),
				button("dismiss", format!("tray.dismiss={r}")),
				button("kill", format!("tray.kill={r}")),
				button("close", "tray.peek=".to_owned()),
			]},
		]}],
	]));
	p.sync();
	assert!(panel_open(p));
	// The panel has slid open.
	later(p, 1000.0);
}

/// [`four`] with room for the closer look, open at card `a`.
fn looking() -> Pane {
	let mut p = four();
	room(&mut p, 400.0);
	look(&mut p, "a");
	events(&mut p);
	p
}

/// `act` with `value` on the look's button `key`, as sent.
fn look_act(key: &str, act: &str, value: &str) -> Value {
	json!({"ev": "action", "id": format!("look.{key}"), "act": act, "value": value, "sf": "s1"})
}

/// What a screen reader is told at once.
fn alerts(p: &Pane) -> Vec<String> {
	p.app
		.ui
		.accessibility_tree(None)
		.nodes
		.iter()
		.filter(|(_, n)| n.role() == Role::Alert)
		.filter_map(|(_, n)| n.label().map(str::to_owned))
		.collect()
}

/// Presses Kill in the look, which only asks again, on the button itself.
fn arm_look(p: &mut Pane) {
	assert_eq!(click(p, "look.kill"), [] as [Value; 0], "the first press only asks again");
	let kill = p.el("look.kill").expect("Kill drawn");
	let again = p.app.ui.query_all(".sf-tray-again").expect("selector");
	assert_eq!(again.len(), 1);
	assert_eq!(p.app.ui.parent(again[0]), Some(kill));
	assert!(p.app.ui.rect(again[0]).raw().w > 0.0, "seen where it was pressed");
	assert!(kill_guard(p).is_none(), "said once");
	assert_eq!(alerts(p), ["Kill? Press again"]);
	assert!(
		p.app
			.ui
			.has_class(p.el("tray").expect("tray drawn"), "asks-kill")
	);
}

/// Whether nothing asks for a second press any more.
fn disarmed(p: &Pane) -> bool {
	p.app
		.ui
		.query_all(".sf-tray-again")
		.expect("selector")
		.is_empty()
		&& alerts(p).is_empty()
		&& !p
			.app
			.ui
			.has_class(p.el("tray").expect("tray drawn"), "asks-kill")
}

#[test]
fn kill_in_the_closer_look_takes_a_second_press_in_time() {
	let mut p = looking();
	arm_look(&mut p);
	assert_eq!(click(&mut p, "look.kill"), [look_act("kill", "tray.kill", "a")]);
	assert!(disarmed(&p));
	arm_look(&mut p);
	later(&mut p, tray::KILL_MS);
	assert!(disarmed(&p));
	arm_look(&mut p);
}

#[test]
fn the_looks_kill_asks_again_inside_the_panel_on_every_tier() {
	for (px, name) in [(400.0, "tier-full"), (80.0, "tier-row"), (20.0, "tier-dots")] {
		let mut p = looking();
		room(&mut p, px);
		assert_eq!(tier(&p), name);
		assert!(panel_open(&p), "{name}");
		later(&mut p, 1000.0);
		arm_look(&mut p);
		let ui = &mut p.app.ui;
		let panel = ui
			.rect(ui.query_all(".sf-tray-peek").expect("selector")[0])
			.raw();
		let again = ui
			.rect(ui.query_all(".sf-tray-again").expect("selector")[0])
			.raw();
		assert!(
			again.x >= panel.x
				&& again.y >= panel.y
				&& again.x + again.w <= panel.x + panel.w
				&& again.y + again.h <= panel.y + panel.h,
			"{name}: {again:?} in {panel:?}"
		);
		assert_eq!(click(&mut p, "look.kill"), [look_act("kill", "tray.kill", "a")], "{name}");
	}
}

#[test]
fn a_long_name_gives_way_while_the_looks_kill_asks() {
	let mut p = looking();
	p.frame(json!([["set", "look.name", {"text": "ReviewTheWholeDiff".repeat(12)}]]));
	p.sync();
	let width = |p: &mut Pane, id: &str| {
		let el = p.el(id).expect("drawn");
		p.app.ui.rect(el).raw().w
	};
	let (name, button) = (width(&mut p, "look.name"), width(&mut p, "look.kill"));
	arm_look(&mut p);
	assert!(width(&mut p, "look.kill") > button, "the longer words show whole");
	assert!(width(&mut p, "look.name") < name, "the name gives way");
	later(&mut p, tray::KILL_MS);
	assert!(disarmed(&p));
	assert_eq!(width(&mut p, "look.name"), name);
}

/// Presses ⏎ at the focused element without releasing it.
fn enter_down(p: &mut Pane) {
	p.app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	p.sync();
}

#[test]
fn an_enter_released_outside_the_look_leaves_the_next_one_a_press() {
	// The look goes while the key that sent Kill is still down.
	let mut p = looking();
	p.app.ui.focus(p.el("look.kill").expect("Kill drawn"));
	assert_eq!(key(&mut p, Key::Enter), [] as [Value; 0]);
	enter_down(&mut p);
	assert_eq!(events(&mut p), [look_act("kill", "tray.kill", "a")]);
	p.frame(json!([["del", "look"], ["set", "tray", {"peek": null}]]));
	p.sync();
	p.app.ui.handle_input(InputEvent::KeyUp {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		physical: Default::default(),
	});
	look(&mut p, "c");
	events(&mut p);
	p.app.ui.focus(p.el("look.kill").expect("Kill drawn"));
	assert_eq!(key(&mut p, Key::Enter), [] as [Value; 0]);
	assert_eq!(alerts(&p), ["Kill? Press again"], "one press asks");
	assert_eq!(key(&mut p, Key::Enter), [look_act("kill", "tray.kill", "c")]);

	// Another window gets the release.
	enter_down(&mut p);
	assert_eq!(alerts(&p), ["Kill? Press again"]);
	p.app.ui.handle_input(InputEvent::WindowFocus(false));
	p.app.ui.handle_input(InputEvent::WindowFocus(true));
	assert_eq!(key(&mut p, Key::Enter), [look_act("kill", "tray.kill", "c")]);
}

#[test]
fn a_held_enter_on_the_looks_kill_is_one_press() {
	let mut p = looking();
	let kill = p.el("look.kill").expect("Kill drawn");
	p.app.ui.focus(kill);
	for repeat in [false, true, true] {
		p.app.ui.handle_input(InputEvent::KeyDown {
			key: Key::Enter,
			mods: Modifiers::default(),
			repeat,
			physical: Default::default(),
		});
	}
	// However many repeats came before the view caught up, and after.
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0]);
	p.app.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   true,
		physical: Default::default(),
	});
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0]);
	assert_eq!(alerts(&p), ["Kill? Press again"]);
	p.app.ui.handle_input(InputEvent::KeyUp {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		physical: Default::default(),
	});
	assert_eq!(key(&mut p, Key::Enter), [look_act("kill", "tray.kill", "a")]);
}

#[test]
fn closing_or_turning_the_look_ends_kills_wait() {
	// Asked to close, before the program answers.
	let mut p = looking();
	arm_look(&mut p);
	assert!(p.view.close_look(p.now));
	p.sync();
	assert_eq!(events(&mut p), [act("tray.peek", "")]);
	arm_look(&mut p);
	// Closed by the program, then opened again.
	p.frame(json!([["del", "look"], ["set", "tray", {"peek": null}]]));
	p.sync();
	assert!(disarmed(&p));
	look(&mut p, "a");
	arm_look(&mut p);
	// Turned to another agent, its button the same node.
	p.frame(json!([
		["set", "tray", {"peek": "c"}],
		["set", "look", {"ref": "c"}],
		["set", "look.kill", {"actions": {"click": "tray.kill=c"}}],
	]));
	p.sync();
	assert!(disarmed(&p));
	arm_look(&mut p);
	assert_eq!(click(&mut p, "look.kill"), [look_act("kill", "tray.kill", "c")]);
	// The agent settled: its Kill is gone.
	arm_look(&mut p);
	p.frame(json!([["del", "look.kill"]]));
	p.sync();
	assert!(disarmed(&p));
}

#[test]
fn the_looks_kill_waits_only_while_the_same_action_is_available() {
	let mut p = looking();
	arm_look(&mut p);
	p.frame(json!([["set", "look.kill", {"disabled": true}]]));
	p.sync();
	assert!(disarmed(&p));
	p.frame(json!([["set", "look.kill", {"disabled": false}]]));
	p.sync();
	arm_look(&mut p);
	p.frame(json!([["set", "look.kill", {
		"text": "Dismiss", "actions": {"click": "tray.dismiss=a"}
	}]]));
	p.sync();
	assert!(disarmed(&p));
	assert_eq!(click(&mut p, "look.kill"), [look_act("kill", "tray.dismiss", "a")]);

	let mut p = looking();
	arm_look(&mut p);
	p.frame(json!([["move", "look.kill", "main", null]]));
	p.sync();
	assert!(disarmed(&p));
}

#[test]
fn viewing_another_agent_ends_the_looks_kill() {
	let mut p = looking();
	arm_look(&mut p);
	view(&mut p, "c", &[]);
	assert!(disarmed(&p));
	events(&mut p);
	arm_look(&mut p);
}

#[test]
fn the_looks_other_buttons_take_one_press_and_end_kills_wait() {
	for (key, name, value) in [
		("open", "tray.open", "a"),
		("stop", "tray.stop", "a"),
		("dismiss", "tray.dismiss", "a"),
		("close", "tray.peek", ""),
	] {
		let mut p = looking();
		arm_look(&mut p);
		assert_eq!(click(&mut p, &format!("look.{key}")), [look_act(key, name, value)]);
		assert!(disarmed(&p), "{key}");
		arm_look(&mut p);
	}
}

#[test]
fn only_the_trays_own_look_guards_a_nested_kill() {
	let mut p = looking();
	arm_look(&mut p);
	// The same action in the transcript, even under the look's role.
	p.frame(json!([["add", "x", "main", null, {"id": "x", "k": "col", "p": {"role": "omp.tray.peek", "ref": "a"}, "c": [
		{"id": "x.kill", "k": "button", "p": {"text": "Kill", "actions": {"click": "tray.kill=a"}}},
	]}]]));
	p.sync();
	let sent = json!({"ev": "action", "id": "x.kill", "act": "tray.kill", "value": "a", "sf": "s1"});
	assert_eq!(click(&mut p, "x.kill"), [sent]);
	// The card's own Kill still asks over the card.
	p.view.menu_chosen("tray", None, "tray.kill=c");
	p.sync();
	assert_eq!(events(&mut p), [] as [Value; 0]);
	let guard = kill_guard(&p).expect("guard drawn");
	assert_eq!(p.app.ui.parent(guard), p.el("c"));
	assert_eq!(alerts(&p), ["Kill? Press again"]);
}

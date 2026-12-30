//! The question docked over the composer collapses to a one-line bar and
//! opens again: the program hears nothing, the sheet keeps its nodes, and
//! only the question collapsed stays out of sight.

use serde_json::{Value, json};
use stencil_math::Vec2;
use stencil_ui::{EditCommand, NodeId};
use tern_surface::EditOp;

use crate::support::Pane;

/// omp's ask card, its first question open on a text field.
fn card(answered: u32) -> Value {
	json!({"id": "ask", "k": "col", "p": {"role": "omp.ask.card"}, "c": [
		{"id": "body", "k": "col", "p": {"role": "omp.ask.card.body"}, "c": [
			{"id": "done", "k": "col", "p": {"role": "omp.ask.fold"}, "c": [
				{"id": "mark", "k": "text", "p": {"role": "omp.ask.fold.mark", "text": "✓"}},
				{"id": "was", "k": "text", "p": {"text": "Which database?"}},
			]},
			{"id": "open", "k": "col", "p": {"role": "omp.ask.open"}, "c": [
				{"id": "legend", "k": "text", "p": {"role": "omp.ask.legend", "text": "What should it keep?"}},
				{"id": "note", "k": "editor", "p": {"text": "half an ans", "cursor": 11}},
			]},
		]},
		{"id": "actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
			{"id": "count", "k": "text", "p": {"role": "omp.ask.card.progress",
				"text": format!("{answered} of 2 answered")}},
			{"id": "fill", "k": "spacer", "p": {"grow": 1}},
			{"id": "submit", "k": "button", "p": {"role": "omp.btn", "text": "Submit"}},
		]},
	]})
}

/// An ACP agent's form asking `question`.
fn form(question: &str) -> Value {
	json!({"id": "ask", "k": "col", "p": {"role": "omp.overlay.ask"}, "c": [
		{"id": "body", "k": "col", "p": {"role": "omp.ask.form"}, "c": [
			{"id": "q", "k": "md", "p": {"role": "omp.ask.question", "text": question}},
		]},
		{"id": "actions", "k": "row", "p": {"role": "omp.actions"}, "c": [
			{"id": "submit", "k": "button", "p": {"role": "omp.btn", "text": "Submit"}},
		]},
	]})
}

/// `sheet` docked over a composer folded under it.
fn docked(sheet: &Value, phone: bool) -> Pane {
	let mut pane = Pane::for_program(&["edit"]);
	pane.phone = phone;
	if phone {
		let root = pane.app.ui.root();
		pane.app.ui.add_class(root, "tn-phone");
		pane.app.ui.set_viewport(390.0, 844.0, 1.0);
	}
	pane.frame(json!([
		["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
			{"id": "reply", "k": "text", "p": {"text": "The reply it asks about."}},
		]}],
		["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "column", "k": "col", "c": [
				{"id": "dialog", "k": "col", "p": {"role": "omp.dock.dialog"}, "c": [sheet]},
				{"id": "composer", "k": "col", "p": {"role": "omp.editor", "folded": true}, "c": [
					{"id": "ed", "k": "editor", "p": {"text": "", "cursor": 0}},
				]},
			]},
		]}],
	]));
	settle(&mut pane);
	pane.view.take();
	pane
}

/// Lets what plays land.
fn settle(pane: &mut Pane) {
	for _ in 0..3 {
		pane.sync();
		pane.now += 1000.0;
		pane.app.ui.update(pane.now);
	}
}

/// The one element matching `selector`, when there is one.
fn part(pane: &Pane, selector: &str) -> Option<NodeId> {
	pane
		.app
		.ui
		.query_all(selector)
		.expect("selector")
		.first()
		.copied()
}

fn has_box(pane: &Pane, el: NodeId) -> bool {
	pane.app.ui.node(el).layout().has_box
}

/// Whether the question is collapsed, its sheet and its bar never both seen.
fn collapsed(pane: &Pane) -> bool {
	let sheet = has_box(pane, pane.el("ask").expect("the sheet stays drawn"));
	let bar = has_box(pane, part(pane, ".sf-ask-peek").expect("a bar"));
	assert_ne!(sheet, bar, "one of the sheet and its bar shows");
	bar
}

fn press(pane: &mut Pane, selector: &str) {
	let el = part(pane, selector).expect(selector);
	pane.click(el);
	settle(pane);
}

#[test]
fn a_collapsed_question_keeps_its_answers_and_tells_the_program_nothing() {
	let mut pane = docked(&card(1), false);
	assert!(!collapsed(&pane));
	let whole = pane.app.ui.rect(pane.el("dialog").unwrap()).raw().h;
	let note = pane.el("note").unwrap();

	press(&mut pane, ".sf-ask-fold");
	assert!(collapsed(&pane));
	let bar = part(&pane, ".sf-ask-peek").unwrap();
	assert_eq!(pane.app.ui.text_content(bar), "What should it keep?1 of 2 answered");
	let line = pane.app.ui.rect(pane.el("dialog").unwrap()).raw().h;
	assert!(line < 50.0 && line < whole / 2.0, "{whole}px collapses to {line}px");

	press(&mut pane, ".sf-ask-peek");
	assert!(!collapsed(&pane));
	assert_eq!(pane.el("note"), Some(note), "the field was never drawn anew");
	assert!(pane.app.ui.text_content(note).contains("half an ans"));
	assert_eq!(pane.events(), Vec::<Value>::new());
}

#[test]
fn only_the_question_collapsed_stays_collapsed() {
	// The program redraws it: an answer picked in another window.
	let mut pane = docked(&card(1), false);
	press(&mut pane, ".sf-ask-fold");
	pane.frame(json!([["set", "count", {"text": "2 of 2 answered"}]]));
	settle(&mut pane);
	assert!(collapsed(&pane));
	let bar = part(&pane, ".sf-ask-peek").unwrap();
	assert!(pane.app.ui.text_content(bar).ends_with("2 of 2 answered"));

	// The next one, under the same ids.
	pane.frame(json!([["del", "ask"], ["add", "ask", "dialog", null, card(0)]]));
	settle(&mut pane);
	assert!(!collapsed(&pane), "a new question opens whole");

	// An agent's next form is patched into the one before it.
	let mut pane = docked(&form("Which **environment**?"), false);
	press(&mut pane, ".sf-ask-fold");
	assert!(collapsed(&pane));
	let bar = part(&pane, ".sf-ask-peek").unwrap();
	assert_eq!(pane.app.ui.text_content(bar), "Which environment?");
	pane.frame(json!([["set", "q", {"text": "Which region?"}]]));
	settle(&mut pane);
	assert!(!collapsed(&pane), "the next form opens whole");
}

#[test]
fn a_dialog_that_asks_nothing_does_not_collapse() {
	let mut pane = docked(&card(1), false);
	press(&mut pane, ".sf-ask-fold");
	pane.frame(json!([
		["del", "ask"],
		["add", "call", "dialog", null, {"id": "call", "k": "card", "p": {"role": "omp.app.live"}, "c": [
			{"id": "phase", "k": "text", "p": {"text": "listening"}},
		]}],
	]));
	settle(&mut pane);
	assert!(has_box(&pane, pane.el("phase").unwrap()));
	assert_eq!(part(&pane, ".sf-ask-peek, .sf-ask-fold"), None);
}

#[test]
fn a_finger_drags_the_sheet_down_and_its_bar_up() {
	let mut pane = docked(&card(1), true);
	let drag = |pane: &mut Pane, selector: &str, dy: f32| {
		let el = part(pane, selector).expect(selector);
		let at = pane.middle(el);
		pane.touch_down(at);
		for step in 1_u8..=4 {
			pane.now += 100.0;
			pane.app.ui.update(pane.now);
			pane.drag_to(at + Vec2::new(0.0, dy * f32::from(step) / 4.0));
		}
		pane.lift(at + Vec2::new(0.0, dy));
		settle(pane);
	};
	drag(&mut pane, ".ph-ask-grab", 40.0);
	assert!(!collapsed(&pane), "a short drag springs back");
	drag(&mut pane, ".ph-ask-grab", 140.0);
	assert!(collapsed(&pane));
	drag(&mut pane, ".sf-ask-peek", -40.0);
	assert!(!collapsed(&pane));

	press(&mut pane, ".sf-ask-fold");
	let bar = part(&pane, ".sf-ask-peek").unwrap();
	let at = pane.middle(bar);
	pane.tap_at(at);
	settle(&mut pane);
	assert!(!collapsed(&pane), "a tap opens it too");
}

#[test]
fn an_edit_in_a_collapsed_question_opens_it() {
	let all = EditOp::Command(EditCommand::SelectAll);
	let mut pane = docked(&card(1), false);
	pane.frame(json!([["focus", "note"]]));
	settle(&mut pane);
	press(&mut pane, ".sf-ask-fold");
	assert!(pane.view.edit(&mut pane.app.ui, all).is_some());
	settle(&mut pane);
	assert!(!collapsed(&pane));

	// The user took the keys back to the composer: the question stays.
	press(&mut pane, ".sf-ask-fold");
	pane.frame(json!([
		["set", "composer", {"folded": null}],
		["set", "ed", {"text": "draft", "cursor": 5}],
		["focus", "ed"],
	]));
	settle(&mut pane);
	assert!(pane.view.edit(&mut pane.app.ui, all).is_some());
	settle(&mut pane);
	assert!(collapsed(&pane));
}

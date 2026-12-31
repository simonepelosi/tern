//! `message`: its actions and reaction chips against real surfaces.

use serde_json::{Value, json};
use stencil_ui::NodeId;
use tern_surface::Output;

use crate::support::{Pane, apc};

/// A message `id` with `props` over an `md` body.
fn message(id: &str, props: Value) -> Value {
	json!({"id": id, "k": "message", "p": props, "c": [
		{"id": format!("{id}.md"), "k": "md", "p": {"text": "The lockfile is stale."}},
	]})
}

impl Pane {
	/// The first element under node `id`'s with class `class` whose
	/// attribute `attr` reads `value`.
	fn part(&self, id: &str, class: &str, attr: &str, value: &str) -> NodeId {
		let ui = &self.app.ui;
		let mut stack = vec![self.el(id).expect("message drawn")];
		while let Some(n) = stack.pop() {
			if ui.has_class(n, class)
				&& ui
					.attr(n, attr)
					.and_then(|v| v.text())
					.is_some_and(|v| v == value)
			{
				return n;
			}
			stack.extend(ui.children(n).iter().rev());
		}
		panic!("no .{class}[{attr}={value}] in {id}");
	}

	/// Reaction chip `text` of message `id`: whether it is on, and its
	/// count as drawn.
	fn chip(&self, id: &str, text: &str) -> (bool, String) {
		let chip = self.chip_el(id, text);
		let ui = &self.app.ui;
		let on = ui.has_class(chip, "on");
		assert_eq!(
			ui.attr(chip, "aria-pressed")
				.and_then(|v| v.text())
				.as_deref(),
			Some(if on { "true" } else { "false" })
		);
		(on, ui.text_content(ui.children(chip)[1]))
	}

	/// Reaction chip `text`'s element in message `id`.
	fn chip_el(&self, id: &str, text: &str) -> NodeId {
		let ui = &self.app.ui;
		let mut stack = vec![self.el(id).expect("message drawn")];
		while let Some(n) = stack.pop() {
			if ui.has_class(n, "sf-msg-react") && ui.text_content(ui.children(n)[0]) == text {
				return n;
			}
			stack.extend(ui.children(n).iter().rev());
		}
		panic!("no chip {text} in {id}");
	}

	/// Clicks reaction chip `text` of message `id`.
	fn react(&mut self, id: &str, text: &str) {
		let chip = self.chip_el(id, text);
		self.click(chip);
	}
}

/// The texts a finger can select in a message follow the message's own part
/// and slots, though the texts themselves did not change.
#[test]
fn a_messages_said_texts_follow_its_part_and_slots() {
	let mut pane = Pane::new();
	let text = |id: &str| json!({"id": id, "k": "text", "p": {"text": id}});
	pane.main(&[
		json!({"id": "c", "k": "card", "p": {"chatPart": "prompt", "head": "h"}, "c": [
			text("h"),
			text("b"),
			{"id": "l", "k": "text", "p": {"text": "l", "role": "label"}},
		]}),
		json!({"id": "n", "k": "col", "c": [text("o")]}),
	]);
	let said = |pane: &Pane| {
		["h", "b", "l", "o"].map(|id| {
			let el = pane.el(id).expect("drawn");
			pane.app.ui.has_class(el, "sf-said")
		})
	};
	assert_eq!(said(&pane), [false, true, false, false]);
	pane.frame(json!([
		["set", "c", {"chatPart": "note"}],
		["set", "n", {"chatPart": "reply"}],
		["set", "l", {"role": null}],
	]));
	pane.sync();
	assert_eq!(said(&pane), [false, false, false, true]);
	pane.frame(json!([["set", "c", {"chatPart": "prompt"}], ["move", "o", "main", null]]));
	pane.sync();
	assert_eq!(said(&pane), [false, true, true, false]);
}

#[test]
fn an_action_sends_its_act_and_copy_copies_the_body() {
	let mut pane = Pane::new();
	pane.main(&[message(
		"m",
		json!({
			"author": "omp",
			"reveal": "always",
			"actions": [{"act": "copy"}, {"act": "retry", "title": "Regenerate"}],
		}),
	)]);
	let retry = pane.part("m", "sf-msg-act", "data-act", "retry");
	assert_eq!(
		pane
			.app
			.ui
			.attr(retry, "aria-label")
			.and_then(|v| v.text())
			.as_deref(),
		Some("Regenerate")
	);
	pane.click(retry);
	pane.sync();
	assert_eq!(pane.events(), [json!({"ev": "action", "id": "m", "act": "retry", "sf": "s1"})]);
	let copy = pane.part("m", "sf-msg-act", "data-act", "copy");
	pane.click(copy);
	pane.sync();
	let out = pane.view.take();
	assert!(
		out.contains(&Output::Copy { text: "The lockfile is stale.".into(), node: Some("m".into()) }),
		"{out:?}"
	);
	assert!(!out.iter().any(|o| matches!(o, Output::Event(_))), "copy is Tern's: {out:?}");
}

#[test]
fn a_reaction_flips_at_once_by_key_until_the_program_changes_it() {
	let mut pane = Pane::new();
	let props = |on: bool, count: u32| {
		json!({"key": "msg-1", "author": "Sarah", "variant": "bubble",
			"reactions": [{"text": "♥", "count": count, "on": on}, {"text": "👍", "count": 1}]})
	};
	pane.main(&[message("m", props(false, 2))]);
	assert_eq!(pane.chip("m", "♥"), (false, "2".into()));
	pane.react("m", "♥");
	assert_eq!(pane.chip("m", "♥"), (true, "3".into()), "flipped at once, counting the user");
	assert_eq!(pane.events(), [
		json!({"ev": "change", "id": "m", "value": "♥", "on": true, "sf": "s1"})
	]);
	assert_eq!(pane.chip("m", "👍"), (false, "1".into()), "the other chip stays");

	// Another prop changes, the reaction's `on` does not: the flip stands.
	pane.frame(json!([["set", "m", {"author": "Sarah K."}]]));
	pane.sync();
	assert_eq!(pane.chip("m", "♥"), (true, "3".into()));
	// Rebuilt under a new id, the key keeps it.
	pane.frame(json!([["del", "m"], ["add", "m2", "main", null, message("m2", props(false, 2))]]));
	pane.sync();
	assert_eq!(pane.chip("m2", "♥"), (true, "3".into()), "kept by key");

	// The program takes the change, then withdraws it: its word wins.
	pane.frame(json!([["set", "m2", props(true, 3)]]));
	pane.sync();
	assert_eq!(pane.chip("m2", "♥"), (true, "3".into()));
	pane.frame(json!([["set", "m2", props(false, 2)]]));
	pane.sync();
	assert_eq!(pane.chip("m2", "♥"), (false, "2".into()), "the program's change wins");
	pane.react("m2", "♥");
	pane.react("m2", "♥");
	assert_eq!(pane.chip("m2", "♥"), (false, "2".into()));
	assert_eq!(pane.events(), [
		json!({"ev": "change", "id": "m2", "value": "♥", "on": true, "sf": "s1"}),
		json!({"ev": "change", "id": "m2", "value": "♥", "on": false, "sf": "s1"}),
	]);
}

#[test]
fn a_message_of_a_quiet_surface_neither_flips_nor_sends() {
	let mut pane = Pane::new();
	pane
		.screen
		.feed(&apc("o", &json!({"id": "q", "mode": "inline", "listen": false})));
	pane.screen.feed(&apc(
		"f",
		&json!({"sf": "q", "s": 1, "ops": [
			["add", "main", "q", null, {"id": "main", "k": "col", "c": [message("m", json!({
				"reveal": "always",
				"actions": [{"act": "retry"}],
				"reactions": [{"text": "♥", "count": 1}],
			}))]}],
		]}),
	));
	pane.sync();
	pane.react("m", "♥");
	assert_eq!(pane.chip("m", "♥"), (false, "1".into()));
	let retry = pane.part("m", "sf-msg-act", "data-act", "retry");
	pane.click(retry);
	pane.sync();
	assert_eq!(pane.events(), [] as [Value; 0]);
}

#[test]
fn updating_a_message_action_replaces_its_icon_in_place() {
	use stencil_icons::IconHandle;
	use tern_icons::Icon;

	let mut pane = Pane::new();
	pane.main(&[message(
		"m",
		json!({
			"author": "omp",
			"reveal": "always",
			"actions": [{"act": "retry", "icon": "copy", "title": "Copy"}],
		}),
	)]);
	let button = pane.part("m", "sf-msg-act", "data-act", "retry");
	let icon_of = |pane: &Pane| {
		let kids: Vec<_> = pane
			.app
			.ui
			.children(button)
			.iter()
			.copied()
			.filter(|&c| pane.app.ui.node(c).pseudo.is_none())
			.collect();
		assert_eq!(kids.len(), 1, "action button holds one icon");
		IconHandle { root: kids[0] }.current(&pane.app.ui)
	};
	assert_eq!(icon_of(&pane), Some(Icon::Copy.any()));

	pane.frame(json!([["set", "m", {
		"actions": [{"act": "retry", "icon": "check", "title": "Done"}],
	}]]));
	pane.sync();
	assert_eq!(icon_of(&pane), Some(Icon::Check.any()));
}

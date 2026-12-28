//! omp's thinking level on a phone: the model sheet's stops and the composer
//! effort chip's pull-down both set it with the chip's `thinking.set` action,
//! the level as its value.

use serde_json::{Value, json};
use stencil_ui::NodeId;

use crate::support::{Pane, apc};

impl Pane {
	/// A phone pane whose dock holds omp's composer, its effort chip (`fx`)
	/// at `high`.
	fn phone_composer() -> Self {
		let mut pane = Self::new();
		pane.phone = true;
		let chip = json!({"id": "fx", "k": "row", "p": {
			"role": "omp.composer.effort", "actions": {"click": "thinking.cycle"}
		}, "c": [
			{"id": "fx/g", "k": "effort", "p": {"level": "high"}},
			{"id": "fx/l", "k": "text", "p": {"text": "high"}}
		]});
		let composer = json!({"id": "k", "k": "col", "p": {"role": "omp.editor"}, "c": [
			{"id": "bar", "k": "row", "p": {"role": "omp.composer.bar"}, "c": [chip]}
		]});
		pane.frame(json!([
			["add", "main", "s1", null, {"id": "main", "k": "col"}],
			["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [composer]}],
			["add", "layer", "s1", null, {"id": "layer", "k": "col"}]
		]));
		pane.sync();
		pane.sync();
		pane
	}

	/// The attached element with class `class` and `data-v` = `v`.
	fn by_value(&self, class: &str, v: &str) -> NodeId {
		let ui = &self.app.ui;
		ui.nodes
			.iter()
			.map(|(id, _)| id)
			.find(|&id| {
				ui.is_attached(id)
					&& ui.has_class(id, class)
					&& ui
						.attr(id, "data-v")
						.and_then(|a| a.text())
						.is_some_and(|a| a == v)
			})
			.unwrap_or_else(|| panic!("no .{class}[data-v={v}]"))
	}
}

/// The action the chip's `thinking.set` sends for `level`.
fn set(level: &str) -> Value {
	json!({"ev": "action", "id": "fx", "act": "thinking.set", "value": level, "sf": "s1"})
}

#[test]
fn a_model_sheet_stop_sets_the_level_through_the_effort_chip() {
	let mut pane = Pane::phone_composer();
	pane.frame(json!([["add", "models", "layer", null, {"id": "models", "k": "picker", "p": {
		"title": "Models", "noun": "models", "size": "lg", "layout": "rows", "state": "ready",
		"items": [{"id": "demo/demo", "label": "demo/demo"}], "order": ["demo/demo"],
		"selected": "demo/demo", "current": ["demo/demo"],
		"actions": [{"id": "close", "label": "Close", "keys": ["esc"], "end": true}]
	}}]]));
	pane.sync();
	pane.sync();
	pane.events();
	let low = pane.by_value("pk-stop", "low");
	pane.click(low);
	pane.sync();
	assert!(pane.app.ui.has_class(low, "on"), "the tapped stop lights before omp follows");
	assert!(pane.events().contains(&set("low")));
}

#[test]
fn a_model_sheet_with_a_level_of_no_steps_draws_no_stops() {
	// The program has its own levels, none for this model: the composer chip's
	// stops would set a level the program does not take.
	let mut pane = Pane::phone_composer();
	pane.frame(json!([["add", "models", "layer", null, {"id": "models", "k": "picker", "p": {
		"noun": "models", "size": "md", "state": "ready",
		"items": [{"id": "a", "label": "a"}, {"id": "b", "label": "b"}], "order": ["a", "b"],
		"selected": "a", "level": {"label": "Thinking", "value": "low",
			"steps": [{"id": "low", "label": "low"}, {"id": "high", "label": "high"}]}
	}}]]));
	pane.sync();
	pane.sync();
	let stops = |pane: &Pane| {
		let sheet = pane.el("models").expect("the picker");
		pane.app.ui.has_class(sheet, "ph-think")
	};
	assert!(!stops(&pane), "the slider stands in for the stops");
	pane.frame(json!([["set", "models", {"selected": "b", "level": {"steps": []}}]]));
	pane.sync();
	pane.sync();
	assert!(!stops(&pane), "no levels, no stops");
	pane.frame(json!([["set", "models", {"level": null}]]));
	pane.sync();
	pane.sync();
	assert!(stops(&pane), "without a level of its own the sheet has the chip's");
}

#[test]
fn a_programs_models_picker_keeps_its_primary_action_on_a_phone() {
	let mut pane = Pane::new();
	pane.phone = true;
	// A third-party chat, not the harness's usual omp.session.
	pane
		.screen
		.feed(&apc("x", &json!({"id":"s1","keep":false})));
	pane
		.screen
		.feed(&apc("o", &json!({"id":"s1","mode":"inline","chat":true})));
	pane.frame(json!([["add", "layer", "s1", null, {"id":"layer","k":"col","c":[
		{"id":"choose","k":"picker","p":{
			"title":"Models","noun":"models","state":"ready",
			"items":[{"id":"local","label":"Local"}],"order":["local"],"selected":"local",
			"actions":[{"id":"download","label":"Download","primary":true}]
		}}
	]}]]));
	for with_level in [false, true] {
		if with_level {
			pane.frame(json!([["set","choose",{"tap":"select","level":{
				"label":"Size","steps":[{"id":"s","label":"Small"},{"id":"l","label":"Large"}],"value":"s"
			}}]]));
		}
		pane.sync();
		pane.pass(600.0);
		pane.events();
		if with_level {
			// Inspecting a model must not also start the download.
			let row = pane.app.ui.query_all("#pk-local").unwrap()[0];
			let at = pane.middle(row);
			pane.tap_at(at);
			pane.sync();
			assert_eq!(pane.events(), [json!({"ev":"select","id":"choose","item":"local","sf":"s1"})]);
		}
		let button = pane.by_value("pk-btn", "download");
		let at = pane.middle(button);
		pane.tap_at(at);
		pane.sync();
		assert!(
			pane
				.events()
				.contains(&json!({"ev":"action","id":"choose","act":"download","sf":"s1"}))
		);
	}
}

#[test]
fn persistent_follows_the_live_choices_and_is_not_a_meter_rung() {
	let mut pane = Pane::phone_composer();
	let chip = pane.el("fx").unwrap();
	let glyph = pane.el("fx/g").unwrap();
	pane
		.frame(json!([["set", "fx/g", {"level":"max", "levels":["off","high","max","persistent"]}]]));
	pane.sync();
	pane.click(chip);
	pane.sync();
	// The top row starts outside the menu's scaled hit area while it opens.
	pane.now += 600.0;
	pane.sync();
	let persistent = pane.by_value("sf-eff-opt", "persistent");
	pane.click(persistent);
	pane.sync();
	assert_eq!(pane.events(), [set("persistent")]);

	pane.frame(json!([["set", "fx/g", {"level":"persistent"}]]));
	pane.sync();
	assert!(!pane.app.ui.has_class(glyph, "unknown"));
	assert!(pane.app.ui.attr(glyph, "aria-valuenow").is_none());
	pane.frame(json!([["set", "fx/g", {"level":"high", "levels":["off","high"]}]]));
	pane.sync();
	pane.click(chip);
	pane.sync();
	assert!(pane.app.ui.has_class(persistent, "sf-hidden"));
	assert!(
		!pane
			.app
			.ui
			.has_class(pane.by_value("sf-eff-opt", "high"), "sf-hidden")
	);
	assert_eq!(
		pane
			.app
			.ui
			.attr(glyph, "aria-valuenow")
			.unwrap()
			.text()
			.as_deref(),
		Some("4")
	);
}

#[test]
fn the_composer_pull_down_sets_the_level() {
	let mut pane = Pane::phone_composer();
	let chip = pane.el("fx").expect("the effort chip drawn");
	pane.click(chip);
	pane.sync();
	assert!(pane.events().is_empty(), "a tap opens the levels instead of cycling");
	let low = pane.by_value("sf-eff-opt", "low");
	pane.click(low);
	pane.sync();
	assert_eq!(pane.events(), [set("low")]);
}

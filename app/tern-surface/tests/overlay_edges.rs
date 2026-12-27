//! Docked overlays: `side` sheets and drawers, `variant: "inset"` and the
//! fractional `size` (`docs/src/elements/chrome.md`).

use serde_json::{Value, json};
use stencil_math::{Insets, Vec2};
use stencil_ui::{NodeId, Tag, gfx};

use crate::support::{Pane, apc};

/// A pane whose layer holds overlay `ov` with `props` (an `x` button, a
/// text and an `acts` row as children), its arrival played out.
fn overlay(props: Value) -> Pane {
	let mut pane = Pane::new();
	pane.frame(json!([["add", "layer", "s1", null, {"id": "layer", "k": "col"}],
	["add", "ov", "layer", null, {"id": "ov", "k": "overlay", "p": props, "c": [
		{"id": "x", "k": "button", "p": {"text": "Close"}},
		{"id": "msg", "k": "text", "p": {"text": "Details"}},
		{"id": "acts", "k": "row", "c": [{"id": "ok", "k": "button", "p": {"text": "Apply"}}]},
	]}]]));
	pane.sync();
	settle(&mut pane);
	pane
}

/// Lets the card's arrival play out, so its box is where it rests.
fn settle(pane: &mut Pane) {
	pane.now += 1000.0;
	pane.app.ui.update(pane.now);
}

/// A Markdown table's pinned first column (sticky, `z-index: 1`) stacks
/// within its table: a card in the layer over it stays on top of it.
#[test]
fn a_card_covers_the_pinned_column_of_a_markdown_table_under_it() {
	let rows: Vec<String> = (1..=12).map(|i| format!("| Metric {i} | {i} |")).collect();
	let md = format!("| Metric | Value |\n|---|---|\n{}\n", rows.join("\n"));
	let mut pane = Pane::new();
	pane.main(&[json!({"id": "m", "k": "md", "p": {"text": md}})]);
	pane.frame(json!([["add", "layer", "s1", null, {"id": "layer", "k": "col"}],
	["add", "ov", "layer", null, {"id": "ov", "k": "overlay", "p": {"side": "left", "modal": false}, "c": [
		{"id": "msg", "k": "text", "p": {"text": "Details"}},
	]}]]));
	pane.sync();
	settle(&mut pane);
	let card = pane.child(ov(&pane), "sf-ov-card");
	let ui = &mut pane.app.ui;
	let pinned: Vec<NodeId> = ui
		.nodes
		.iter()
		.filter_map(|(td, node)| {
			(ui.is_attached(td)
				&& node.tag() == Some(Tag::Td)
				&& ui.parent(td).is_some_and(|tr| {
					!ui.has_class(tr, "md-det") && ui.children(tr).first() == Some(&td)
				}))
			.then_some(td)
		})
		.collect();
	let c = ui.rect(card).raw();
	let at = pinned
		.into_iter()
		.map(|td| ui.rect(td).raw())
		.find(|r| r.w > 0.0 && c.contains(r.center()))
		.expect("a pinned cell under the card")
		.center();
	let hit = ui.hit_test(at.x, at.y).expect("the point hits something");
	assert!(
		hit == card || ui.ancestors(hit).any(|a| a == card),
		"the card is on top, not the table's first column"
	);
}

/// The overlay's element.
fn ov(pane: &Pane) -> NodeId {
	pane.el("ov").expect("overlay drawn")
}

/// Whether the overlay's element has `class`.
fn has(pane: &Pane, class: &str) -> bool {
	pane.app.ui.has_class(ov(pane), class)
}

/// The overlay's and its card's boxes.
fn boxes(pane: &mut Pane) -> (gfx::Rect, gfx::Rect) {
	let (el, card) = (ov(pane), pane.child(ov(pane), "sf-ov-card"));
	(pane.app.ui.rect(el).raw(), pane.app.ui.rect(card).raw())
}

/// The card's distances to the overlay's left, top, right and bottom edges.
fn gaps(pane: &mut Pane) -> Insets {
	let (o, c) = boxes(pane);
	let (d0, d1) = (c.origin() - o.origin(), o.max() - c.max());
	Insets::new(d0.y, d1.x, d1.y, d0.x)
}

fn near(a: f32, b: f32) -> bool {
	(a - b).abs() < 0.75
}

#[test]
fn a_side_docks_the_card_to_that_edge_over_any_anchor() {
	for side in ["right", "left", "bottom"] {
		let mut pane = overlay(json!({
			"side": side, "anchor": "top", "head": "Inspector", "end": "x", "foot": "acts",
		}));
		assert!(has(&pane, "at-side") && !has(&pane, "at-top"), "{side}: the side wins");
		for other in ["right", "left", "bottom"] {
			assert_eq!(has(&pane, &format!("side-{other}")), other == side, "{side}: side-{other}");
		}
		let Insets { top, right, bottom, left } = gaps(&mut pane);
		let (o, c) = boxes(&mut pane);
		assert!(c.w > 0.0 && c.h > 0.0, "{side}: drawn {c:?}");
		let docked = match side {
			"right" => near(right, 0.0) && near(c.h, o.h) && left > 0.0,
			"left" => near(left, 0.0) && near(c.h, o.h) && right > 0.0,
			_ => near(bottom, 0.0) && near(c.w, o.w) && top > 0.0,
		};
		assert!(docked, "{side}: {c:?} in {o:?}");
		// The head's end, the body and the footer keep their children.
		let ui = &pane.app.ui;
		let within = |id: &str, class: &str| ui.closest(pane.el(id).expect("drawn"), class).is_some();
		assert!(within("x", ".sf-ov-end") && within("msg", ".sf-ov-body"));
		assert!(within("acts", ".sf-ov-foot"));
	}
}

#[test]
fn an_unknown_side_keeps_the_anchors_placement() {
	let pane = overlay(json!({"side": "top", "anchor": "top"}));
	assert!(has(&pane, "at-top") && !has(&pane, "at-side"));
	let pane = overlay(json!({"side": "middle"}));
	assert!(has(&pane, "at-center") && !has(&pane, "at-side"));
}

#[test]
fn dropping_the_side_returns_the_card_to_its_anchor() {
	let mut pane = overlay(json!({"side": "right", "size": 0.4}));
	assert!(near(gaps(&mut pane).right, 0.0), "docked right");
	pane.frame(json!([["set", "ov", {"side": null, "size": null}]]));
	pane.sync();
	settle(&mut pane);
	assert!(has(&pane, "at-center") && !has(&pane, "at-side") && !has(&pane, "side-right"));
	assert!(has(&pane, "sz-md"), "back to the anchor's size");
	// Centered again: the fraction set on the card went with the side.
	let Insets { left, right, .. } = gaps(&mut pane);
	assert!(near(left, right) && left > 0.0, "centered: {left} | {right}");
}

#[test]
fn inset_floats_the_card_off_every_edge_it_docks_to() {
	let mut pane = overlay(json!({"side": "right", "variant": "inset"}));
	assert!(has(&pane, "inset"));
	let Insets { top, right, bottom, left } = gaps(&mut pane);
	assert!(
		right > 0.0 && near(top, right) && near(bottom, right) && left > right,
		"{left} {top} {right} {bottom}"
	);

	let mut pane = overlay(json!({"side": "bottom", "variant": "inset"}));
	let Insets { top, right, bottom, left } = gaps(&mut pane);
	assert!(
		bottom > 0.0 && near(left, bottom) && near(right, bottom) && top > bottom,
		"{left} {top} {right} {bottom}"
	);

	// Flush by default and for an unknown variant; inset means nothing without a
	// side.
	for props in [json!({"side": "left", "variant": "edgy"}), json!({"variant": "inset"})] {
		let pane = overlay(props.clone());
		assert!(!has(&pane, "inset"), "{props}");
	}
	let mut pane = overlay(json!({"side": "left"}));
	let Insets { top, bottom, left, .. } = gaps(&mut pane);
	assert!(near(left, 0.0) && near(top, 0.0) && near(bottom, 0.0), "{left} {top} {bottom}");
}

#[test]
fn a_fraction_sizes_the_sheet_and_the_drawer_against_the_layer() {
	let mut pane = overlay(json!({"side": "right", "size": 0.4}));
	let (o, c) = boxes(&mut pane);
	assert!(near(c.w, o.w * 0.4), "{c:?} in {o:?}");
	assert!(
		["sm", "md", "lg", "full"]
			.iter()
			.all(|s| !has(&pane, &format!("sz-{s}")))
	);

	let mut pane = overlay(json!({"side": "bottom", "size": 0.25}));
	let (o, c) = boxes(&mut pane);
	assert!(near(c.h, o.h * 0.25), "{c:?} in {o:?}");

	// Out of (0, 1], `full` and anything else size as `md`.
	for size in [json!(0), json!(1.5), json!(-0.2), json!("full"), json!("huge")] {
		let pane = overlay(json!({"side": "right", "size": size}));
		assert!(has(&pane, "sz-md") && !has(&pane, "sz-full"), "{size}");
	}

	// The named sizes grow.
	let width = |size: &str| {
		boxes(&mut overlay(json!({"side": "left", "size": size})))
			.1
			.w
	};
	assert!(width("sm") < width("md") && width("md") < width("lg"));
	let height = |size: &str| {
		boxes(&mut overlay(json!({"side": "bottom", "size": size})))
			.1
			.h
	};
	assert!(height("sm") < height("md") && height("md") < height("lg"));
}

#[test]
fn a_wire_overlay_requests_escape_only_from_the_focused_pane() {
	let mut pane = overlay(json!({"side":"right","modal":true}));
	pane.view.take();
	pane.key(stencil_ui::Key::Escape);
	assert!(
		pane
			.view
			.take()
			.iter()
			.any(|o| matches!(o, tern_surface::Output::Escape))
	);
	assert!(pane.el("ov").is_some(), "the program owns removal");
	pane.focused = false;
	pane.sync();
	pane.view.take();
	pane.key(stencil_ui::Key::Escape);
	assert!(
		!pane
			.view
			.take()
			.iter()
			.any(|o| matches!(o, tern_surface::Output::Escape))
	);
}

#[test]
fn a_modal_sheet_dims_the_layer_and_a_plain_one_does_not() {
	for modal in [true, false] {
		let pane = overlay(json!({"side": "right", "modal": modal, "head": "Inspector"}));
		let ui = &pane.app.ui;
		let dim = pane.child(ov(&pane), "sf-ov-dim");
		let card = pane.child(ov(&pane), "sf-ov-card");
		assert_eq!(!ui.has_class(dim, "sf-hidden"), modal, "modal {modal}: the dim");
		let aria = ui
			.attr(card, "aria-modal")
			.and_then(|v| v.text())
			.map(|t| t.into_owned());
		assert_eq!(aria.as_deref(), modal.then_some("true"), "modal {modal}: aria-modal");
	}
}

#[cfg(native)]
#[test]
fn dismissing_a_sheet_does_not_replay_the_reader_welcome_glow() {
	let mut pane = Pane::new();
	pane.frame(json!([
		["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
			{"id": "welcome", "k": "card", "p": {"role": "omp.welcome"}},
		]}],
		["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
			{"id": "composer", "k": "col", "p": {"role": "omp.editor"}, "c": [
				{"id": "input", "k": "editor", "p": {"text": ""}},
			]},
		]}],
		["add", "layer", "s1", null, {"id": "layer", "k": "col"}],
	]));
	pane.sync();
	let gpu = gfx::Gpu::new().expect("GPU");
	let mut renderer = gfx::Renderer::new(&gpu);
	let mut capture = |pane: &mut Pane| {
		let ui = &mut pane.app.ui;
		let size = ui.viewport;
		let (scene, fonts) = ui.frame(&gpu, &mut renderer);
		renderer.render_to_image(
			&gpu,
			scene,
			fonts,
			size.w as u32,
			size.h as u32,
			1.0,
			stencil_ui::color::Rgba::WHITE,
		)
	};
	pane.pass(250.0);
	let arriving = capture(&mut pane);
	pane.pass(2750.0);
	let before = capture(&mut pane);
	let composer = pane.el("composer").expect("Reader composer");
	let rect = pane.app.ui.rect(composer).raw();
	let left = (rect.x + rect.w * 0.1) as u32;
	let right = (rect.x + rect.w * 0.9) as u32;
	let top = rect.bottom().ceil() as u32;
	let matches = |image: &gfx::Image| {
		(top..top + 28)
			.all(|row| (left..right).all(|col| image.pixel(col, row) == before.pixel(col, row)))
	};
	assert!(!matches(&arriving), "the welcome glow was visible below the composer");

	pane.frame(json!([["add", "report", "layer", null, {"id": "report", "k": "overlay",
		"p": {"role": "omp.overlay.report", "modal": true, "head": "Context Window"}}]]));
	pane.sync();
	pane.pass(500.0);
	assert!(pane.view.covered());
	pane.frame(json!([["del", "report"]]));
	pane.sync();
	assert!(!pane.view.covered());
	assert!(matches(&capture(&mut pane)), "glow replayed at dismissal");
	pane.pass(230.0);
	assert!(matches(&capture(&mut pane)), "glow replayed after dismissal");
}

/// A plain screen surface (its `main` and `layer` side by side with no
/// stacking of their own, as the pane cover holds them) with `content` in
/// `main` and a full-size modal sheet of 20 wide clickable rows
/// (`r0`..`r19`) over it in `layer`, settled. A plain surface: the chat
/// skins draw an omp surface's code head in the flow.
fn screen_under_a_sheet(content: Value) -> Pane {
	let mut pane = Pane::new();
	pane
		.screen
		.feed(&apc("o", &json!({"id": "q", "mode": "screen", "listen": false})));
	// Long enough to wrap, so each row spans the sheet's width.
	let long = "pick this one ".repeat(30);
	let rows: Vec<Value> = (0..20)
		.map(|i| {
			json!({"id": format!("r{i}"), "k": "col", "p": {"actions": {"click": format!("pick-{i}")}}, "c": [
				{"id": format!("t{i}"), "k": "text", "p": {"text": format!("Row {i}: {long}")}},
			]})
		})
		.collect();
	pane.screen.feed(&apc(
		"f",
		&json!({"sf": "q", "s": 1, "ops": [
			["add", "main", "q", null, {"id": "main", "k": "col", "c": [content]}],
			["add", "layer", "q", null, {"id": "layer", "k": "col"}],
			["add", "ov", "layer", null, {"id": "ov", "k": "overlay",
				"p": {"side": "right", "size": 1.0, "modal": true, "head": "Pick"},
				"c": [{"id": "list", "k": "col", "c": rows}]}],
		]}),
	));
	pane.sync();
	settle(&mut pane);
	pane
}

/// Presses the sheet's row under `at`: the point lies over a row, the hit is
/// inside the sheet's card, and exactly that row gets its action.
fn press_through_to_the_sheet(pane: &mut Pane, at: Vec2) {
	let rows: Vec<(usize, NodeId)> = (0..20)
		.map(|i| (i, pane.el(&format!("r{i}")).expect("row drawn")))
		.collect();
	let row = rows
		.into_iter()
		.find(|&(_, r)| pane.app.ui.rect(r).raw().contains(at))
		.map(|(i, _)| i)
		.expect("a row of the sheet lies over the point");
	let card = pane.child(ov(pane), "sf-ov-card");
	let ui = &pane.app.ui;
	let hit = ui.hit_test(at.x, at.y).expect("the point hits something");
	assert!(hit == card || ui.ancestors(hit).any(|a| a == card), "the sheet is on top");

	pane.press(at, 1);
	pane.release(at);
	pane.sync();
	let evs = pane.events();
	let acts: Vec<&Value> = evs.iter().filter(|e| e["ev"] == "action").collect();
	assert_eq!(acts.len(), 1, "{evs:?}");
	let want = format!("r{row}");
	assert_eq!(
		(acts[0]["id"].as_str(), acts[0]["act"].as_str()),
		(Some(want.as_str()), Some(format!("pick-{row}").as_str()))
	);
}

/// A fenced code block in `main` and a modal sheet over it in `layer`: the
/// block's head bar (`z-index: 1` in `main`) stacks under the sheet, and the
/// press on the sheet's row reaches the row.
#[test]
fn a_modal_covers_the_head_bar_of_a_code_block_under_it_and_takes_the_clicks() {
	let md = "Some text above.\n\nMore text above.\n\n```rust\nfn main() {}\n```\n";
	let mut pane = screen_under_a_sheet(json!({"id": "m", "k": "md", "p": {"text": md}}));
	let head = pane.app.ui.query_all(".code-head").unwrap()[0];
	let at = pane.middle(head);
	press_through_to_the_sheet(&mut pane, at);
}

/// A long doc in `main` and a modal sheet over it in `layer`: the doc's
/// text, tints and cards stack inside `main`, under the sheet.
#[test]
fn a_modal_over_a_doc_covers_its_text_and_takes_the_clicks() {
	let text: String = (1..=80)
		.map(|i| format!("Paragraph {i} of a long document.\n\n"))
		.collect();
	let mut pane = screen_under_a_sheet(json!({"id": "d", "k": "doc", "p": {"text": text}}));
	let doc = pane.el("d").expect("doc drawn");
	let text_el = pane.app.ui.query_all(".sf-doc-text").unwrap()[0];
	assert!(pane.app.ui.ancestors(text_el).any(|a| a == doc), "the doc's text");
	let row = pane.el("r0").expect("row drawn");
	let at = pane.middle(row);
	assert!(pane.app.ui.rect(text_el).raw().contains(at), "the sheet's row covers the doc's text");
	press_through_to_the_sheet(&mut pane, at);
}

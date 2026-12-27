//! An `md` node's claimed links (`links`): kept as links, theirs to act
//! on, and never opened or offered by the host.

use serde_json::{Value, json};
use stencil_ui::{Modifiers, NodeId};
use tern_surface::Output;

use crate::support::Pane;

/// A pane showing one `md` node `say` with `props`, links opening on a
/// plain click as Tern's Click setting has them.
fn pane(props: Value) -> Pane {
	let mut p = Pane::new();
	p.plain = true;
	p.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
		{"id": "say", "k": "md", "p": props},
	]}]]));
	p.sync();
	p
}

#[test]
fn a_file_location_leaves_the_list_and_its_line_to_the_prose() {
	let p = pane(json!({"text": "1. src/a.rs:4 שלום."}));
	let ui = &p.app.ui;
	let item = ui.query_all(".sf-md ol .li-t").expect("selector")[0];
	let link = ui.query_all(".sf-md .sf-t-path.sf-link").expect("selector")[0];
	let line = ui.rect_now(item).raw();
	let marker = ui.children(ui.parent(item).unwrap())[0];
	assert!(ui.rect_now(marker).raw().x >= line.right() - 1.0, "number on the right");
	assert!(ui.rect_now(link).raw().x > line.x + line.w / 2.0);
}

/// The pane's `md` links: the claimed ones, then all of them.
fn links(p: &Pane) -> (Vec<NodeId>, Vec<NodeId>) {
	let ui = &p.app.ui;
	(
		ui.query_all(".sf-md a[data-claimed]").expect("selector"),
		ui.query_all(".sf-md a").expect("selector"),
	)
}

/// What clicking `el` with `mods` asked: the `(act, value)` of each action
/// event, and whether the host was asked to open anything.
fn click(p: &mut Pane, el: NodeId, mods: Modifiers) -> (Vec<(String, String)>, bool) {
	p.click_with(el, mods);
	p.sync();
	let out = p.view.take();
	let opened = out.iter().any(|o| matches!(o, Output::Open { .. }));
	let acts = out
		.into_iter()
		.filter_map(|o| match o {
			Output::Event(ev) if ev["ev"] == "action" => {
				let s = |k: &str| ev[k].as_str().unwrap_or_default().to_owned();
				Some((s("act"), s("value")))
			},
			_ => None,
		})
		.collect();
	(acts, opened)
}

#[test]
fn a_claimed_link_stays_a_link_whose_click_is_the_programs() {
	let mut p = pane(json!({
		"text": "[grow this](cc-stretch:open/1/0/2), [other](zz-app:x) and [web](https://example.test)",
		"links": ["CC-Stretch", "https"],
	}));
	let (claimed, all) = links(&p);
	assert_eq!(all.len(), 2, "the claimed link and the web one; an unclaimed scheme stays text");
	assert_eq!(claimed.len(), 1, "a node claims no web links");
	let link = claimed[0];
	let ui = &p.app.ui;
	assert_eq!(ui.text_content(link), "grow this");
	assert!(ui.attr(link, "title").is_none(), "its target is the program's, not a tooltip");
	assert!(stencil_termview::link_at(ui, link).is_none(), "the context menu offers no link");
	let want = vec![("link".to_owned(), "cc-stretch:open/1/0/2".to_owned())];
	assert_eq!(click(&mut p, link, Modifiers::default()), (want.clone(), false));
	let primary = Modifiers { primary: true, ..Modifiers::default() };
	assert_eq!(click(&mut p, link, primary), (want, false), "⌘ opens it no more");
	// A program that stops claiming the scheme gets its links drawn as text.
	p.frame(json!([["set", "say", {"links": []}]]));
	p.sync();
	let (claimed, all) = links(&p);
	assert!(claimed.is_empty());
	assert_eq!(all.len(), 1);
}

#[test]
fn a_claimed_scheme_with_a_dot_stays_as_written_under_a_cwd() {
	let mut p = pane(json!({
		"text": "[grow](com.example:open/1) and [notes](docs/a.md)",
		"cwd": "/work",
		"links": ["com.example"],
	}));
	let (claimed, _) = links(&p);
	assert_eq!(claimed.len(), 1);
	let href = p
		.app
		.ui
		.attr(claimed[0], "href")
		.and_then(|v| v.text())
		.map(|v| v.into_owned());
	assert_eq!(href.as_deref(), Some("com.example:open/1"), "not a path under the cwd");
	assert_eq!(
		click(&mut p, claimed[0], Modifiers::default()),
		(vec![("link".to_owned(), "com.example:open/1".to_owned())], false)
	);
}

#[test]
fn a_claimed_link_in_a_node_with_a_click_action_sends_only_the_link() {
	let mut p = pane(json!({
		"text": "Read [more](cc-stretch:open/1/0/0) here",
		"links": ["cc-stretch"],
		"actions": {"click": "select-reply"},
	}));
	let (claimed, _) = links(&p);
	assert_eq!(
		click(&mut p, claimed[0], Modifiers::default()),
		(vec![("link".to_owned(), "cc-stretch:open/1/0/0".to_owned())], false)
	);
}

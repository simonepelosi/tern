//! `avatar`: the picture over a face as the rest of it changes. `avatars`: how
//! many faces a stack shows for `max`, and what its overflow chip lists.

use serde_json::{Value, json};
use stencil_ui::NodeId;

use crate::support::{Pane, image_blob};

impl Pane {
	/// The stack's avatars: each one's text, `+N` for the overflow chip,
	/// and the chip's tooltip.
	fn stack(&self, id: &str) -> (Vec<String>, Option<String>) {
		let ui = &self.app.ui;
		let row = self.child(self.el(id).expect("drawn"), "av-stack");
		let mut shown = Vec::new();
		let mut tip = None;
		for &av in ui.children(row) {
			shown.push(ui.text_content(av));
			if ui.has_class(av, "more") {
				tip = ui
					.attr(av, "title")
					.and_then(|v| v.text())
					.map(|v| v.into_owned());
			}
		}
		(shown, tip)
	}

	/// What the face of avatar `el` shows: its initials, and the pictures
	/// over them.
	fn face(&self, el: NodeId) -> (String, Vec<NodeId>) {
		let ui = &self.app.ui;
		let face = self.child(el, "av-face");
		let pictures = ui
			.children(face)
			.iter()
			.copied()
			.filter(|&c| ui.has_class(c, "sf-thumb"))
			.collect();
		(ui.text_content(face), pictures)
	}
}

/// A pane that received a picture, and the picture's blob id.
fn pane_with_picture() -> (Pane, String) {
	let svg = br#"<svg viewBox="0 0 16 16"><circle cx="8" cy="8" r="8"/></svg>"#;
	let (blob, wire) = image_blob(svg, "image/svg+xml");
	let mut pane = Pane::new();
	pane.screen.feed(&wire);
	(pane, blob)
}

fn people(n: usize) -> Value {
	let names = ["Ann Lee", "Bo Kim", "Cy Ray", "Di Fox", "Ed Moe"];
	Value::Array(names[..n].iter().map(|t| json!({"text": t})).collect())
}

#[test]
fn max_folds_the_rest_into_a_chip_listing_them() {
	let mut pane = Pane::new();
	pane.main(&[json!({"id": "s", "k": "avatars", "p": {"items": people(5), "max": 2}})]);
	let (shown, tip) = pane.stack("s");
	assert_eq!(shown, ["An", "Bo", "+3"]);
	assert_eq!(tip.as_deref(), Some("Cy Ray\nDi Fox\nEd Moe"));
}

#[test]
fn one_hidden_avatar_shows_itself_instead_of_plus_one() {
	let mut pane = Pane::new();
	pane.main(&[json!({"id": "s", "k": "avatars", "p": {"items": people(3), "max": 2}})]);
	assert_eq!(pane.stack("s"), (vec!["An".into(), "Bo".into(), "Cy".into()], None));
}

#[test]
fn no_max_or_enough_room_shows_everyone() {
	let mut pane = Pane::new();
	pane.main(&[
		json!({"id": "a", "k": "avatars", "p": {"items": people(4)}}),
		json!({"id": "b", "k": "avatars", "p": {"items": people(2), "max": 5}}),
		json!({"id": "c", "k": "avatars", "p": {"items": []}}),
	]);
	assert_eq!(pane.stack("a").0.len(), 4);
	assert_eq!(pane.stack("b").0, ["An", "Bo"]);
	assert!(pane.stack("c").0.is_empty());
}

#[test]
fn a_picture_stays_while_the_rest_of_its_avatar_changes() {
	for variant in ["circle", "square"] {
		let (mut pane, blob) = pane_with_picture();
		pane.main(&[json!({"id": "a", "k": "avatar", "p": {
			"variant": variant, "text": "Ann Lee", "blob": blob,
		}})]);
		let avatar = pane.el("a").expect("drawn");
		let (_, picture) = pane.face(avatar);
		assert_eq!(picture.len(), 1);
		for (change, initials) in [
			(json!({"status": "warning"}), "An"),
			(json!({"text": "Bo Kim"}), "Bo"),
			(json!({"icon": "folder"}), ""),
			(json!({"icon": null}), "Bo"),
		] {
			pane.frame(json!([["set", "a", change]]));
			pane.sync();
			assert_eq!(pane.face(avatar), (initials.into(), picture.clone()), "{variant} {change}");
		}
		pane.frame(json!([["set", "a", {"blob": null}]]));
		pane.sync();
		assert_eq!(pane.face(avatar), ("Bo".into(), vec![]));
	}
}

#[test]
fn a_stack_shows_each_picture_as_people_join_and_leave() {
	let (mut pane, blob) = pane_with_picture();
	let stack = |names: &[&str]| -> Value {
		let items: Value = names
			.iter()
			.map(|name| json!({"text": name, "blob": blob}))
			.collect();
		json!({"items": items})
	};
	let faces = |pane: &Pane| -> Vec<(String, Vec<NodeId>)> {
		let row = pane.child(pane.el("s").expect("drawn"), "av-stack");
		let avatars = pane.app.ui.children(row).iter();
		avatars.map(|&av| pane.face(av)).collect()
	};
	pane.main(&[json!({"id": "s", "k": "avatars", "p": stack(&["Ann", "Bo"])})]);
	let before = faces(&pane);
	pane.frame(json!([["set", "s", stack(&["Ann", "Bo", "Cy"])]]));
	pane.sync();
	assert_eq!(faces(&pane)[..2], before, "those who stay keep theirs");
	pane.frame(json!([["set", "s", stack(&["Bo", "Cy"])]]));
	pane.sync();
	let after: Vec<_> = faces(&pane)
		.into_iter()
		.map(|(initials, pictures)| (initials, pictures.len()))
		.collect();
	assert_eq!(after, [("Bo".into(), 1), ("Cy".into(), 1)]);
}

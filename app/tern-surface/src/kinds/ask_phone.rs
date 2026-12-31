//! omp's questions on a phone ([`crate::Env::phone`]).
//!
//! The ask omp docks in
//! place of the composer (`omp.editor.ask`, `col`) becomes a sheet, and its
//! hidden form (`omp.editor.ask.hidden`) the peek bar above the composer.
//!
//! The sheet gets a grabber (`div.ph-ask-grab`, first in the column);
//! dragging it (or flinging it) down parks the question, as omp's Hide does,
//! which the phone calls Later (its label, and `.ph-later` on that button
//! where it floats at the head's end). Note stays in the footer: it acts on
//! the highlighted answer, which is not necessarily a checked answer.
//! Styles: `omp-phone.css`.

use serde_json::json;
use stencil_i18n::tr;
use stencil_term::{Document, Kind, Node};
use stencil_ui::Tag;

use crate::{
	Haptic,
	kinds::phone_sheet,
	props::Props,
	view::{Cx, FitWhen, Mounted, Output, State},
};

/// The ask's role, and its parked form's.
const ASK: &str = "omp.editor.ask";
const PARKED: &str = "omp.editor.ask.hidden";

/// Marks an ask column for [`fit`] on the phone.
pub fn mark(cx: &Cx<'_>, node: &Node, m: &mut Mounted) {
	if cx.env.phone && node.kind() == Kind::Col && matches!(role(node), ASK | PARKED) {
		m.fit = Some(FitWhen { always: true, ..FitWhen::default() });
	}
}

/// After layout: the open ask's grabber and Later.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &Mounted) {
	if !cx.env.phone || node.kind() != Kind::Col || role(node) != ASK {
		return;
	}
	let el = m.el;
	let doc = cx.doc();
	let hide = button(doc, node, "hide").map(|n| n.id().to_owned());
	// Several questions carry step chips where Later would float: it stays
	// in the footer there.
	let steps = find(doc, node, "omp.ask.head").is_some();
	let ui = &mut *cx.ui;
	let first = ui.children(el).first().copied();
	if !first.is_some_and(|f| ui.has_class(f, "ph-ask-grab")) {
		let grab = ui.create(Tag::Div);
		ui.add_class(grab, "ph-ask-grab");
		ui.set_attr(grab, "aria-hidden", "true");
		ui.insert_before(el, grab, first);
		let id = hide.clone();
		phone_sheet::hook(cx, grab, el, move |st: &mut State, _ui| {
			if let Some(id) = &id {
				park(st, id);
			}
		});
	}
	let ui = &mut *cx.ui;
	if let Some(id) = &hide
		&& let Some(b) = cx.st.nodes.get(id).map(|n| n.el)
	{
		ui.toggle_class(b, "ph-later", !steps);
		// omp labels it Hide; the phone's word is Later (its text redraws only
		// when omp's label changes, and this pass runs after every one).
		let later = tr!("panels_phone.later");
		if let Some(t) = ui
			.children(b)
			.iter()
			.copied()
			.find(|&k| ui.has_class(k, "sf-text"))
			&& ui.text_content(t) != *later
		{
			ui.set_text(t, &later);
		}
	}
	ui.toggle_class(el, "ph-ask-later", hide.is_some() && !steps);
}

/// The first descendant of `node` with role `role`.
fn find<'d>(doc: &'d Document, node: &'d Node, role: &str) -> Option<&'d Node> {
	doc.children(node).find_map(|kid| {
		if Props(kid.props()).str("role") == Some(role) {
			Some(kid)
		} else {
			find(doc, kid, role)
		}
	})
}

/// Parks the ask (its Hide button `id`): the sheet drops into the peek bar.
fn park(st: &mut State, id: &str) {
	st.event(json!({ "ev": "action", "id": id, "act": "hide" }));
	st.out.push(Output::Haptic(Haptic::Light));
}

/// `node`'s role.
fn role(node: &Node) -> &str {
	Props(node.props()).str("role").unwrap_or_default()
}

/// The `omp.btn` under `node` whose click runs `act`.
fn button<'d>(doc: &'d Document, node: &'d Node, act: &str) -> Option<&'d Node> {
	for kid in doc.children(node) {
		let p = Props(kid.props());
		if p.str("role") == Some("omp.btn")
			&& p.obj("actions").and_then(|a| a.str("click")) == Some(act)
		{
			return Some(kid);
		}
		if let Some(hit) = button(doc, kid, act) {
			return Some(hit);
		}
	}
	None
}

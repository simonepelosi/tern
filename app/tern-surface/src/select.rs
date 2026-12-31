//! Text a finger selected in a chat message on the phone, as the host's edit
//! menu over it needs it ([`View::held`]).
//!
//! The menu's More opens the message's hold menu with the host's actions on
//! the text ([`View::hold_selected`]).

use std::rc::Rc;

use stencil_term::{
	Document, Kind, Node, Surface,
	surface::part::{self, Chat},
};
use stencil_ui::{Document as UiDocument, NodeId, TextPos};
use tern_icons::Icon;

use crate::{
	hold, kinds,
	notes::{self, Of, Selected},
	props::Props,
	view::View,
};

/// The chat message a selection is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
	/// Its node id.
	pub id: String,
	/// Its element.
	pub el: NodeId,
}

/// What an [`Action`] does. The view is borrowed meanwhile: it defers.
pub type Run = Rc<dyn Fn(&mut UiDocument)>;

/// Something the host does with selected text, as a row of the hold menu.
pub struct Action {
	/// The row's icon.
	pub icon:  Icon,
	/// Its label.
	pub label: String,
	/// Run when it is tapped.
	pub run:   Run,
}

/// The element of the message that `at` is in: the nearest prompt or reply.
pub fn message(ui: &UiDocument, at: NodeId) -> Option<NodeId> {
	ui.closest(at, "[data-chat-part='prompt'],[data-chat-part='reply']")
}

impl View {
	/// The message of `surface`, which this view draws, that `at` is in.
	pub fn held(&self, ui: &UiDocument, surface: &Surface, at: NodeId) -> Option<Held> {
		let el = message(ui, at)?;
		let id = ui.attr(el, "data-id")?.text()?.into_owned();
		surface.doc().get(&id)?;
		Some(Held { id, el })
	}

	/// The Markdown source of what the window's text selection covers of
	/// message `id` of `surface`, per node; empty when some of it has none.
	pub fn held_source(&self, ui: &UiDocument, surface: &Surface, id: &str) -> Vec<Selected> {
		let st = self.st.borrow();
		let doc = surface.doc();
		let mut out = Vec::new();
		let mut take = |node: &Node| {
			if node.kind() != Kind::Md {
				return true;
			}
			if let Some(m) = st.nodes.get(node.id()) {
				out.extend(notes::selected(ui, doc, node, m));
			}
			false
		};
		if let Some(message) = doc.get(id)
			&& take(message)
		{
			hold::walk(doc, message, &mut take);
		}
		if out.iter().any(|part| part.range.of != Of::Source) {
			out.clear();
		}
		out
	}

	/// The ends of the text now drawn from `source` ([`Self::held_source`]):
	/// Markdown that closed or opened around it moved them. `None` once the
	/// source there is another.
	pub fn drawn_from(&self, ui: &UiDocument, source: &[Selected]) -> Option<(TextPos, TextPos)> {
		let st = self.st.borrow();
		let mut ends = None;
		for Selected { range, text, .. } in source {
			let m = st.nodes.get(&range.node)?;
			if kinds::md::source(m)?.get(range.from..range.to)? != text {
				return None;
			}
			let (from, to) = kinds::md::text_span(ui, m, range.from, range.to)?;
			ends = Some((ends.map_or(from, |(first, _)| first), to));
		}
		ends
	}

	/// Opens the hold menu of the message `at` is in on the next sync, with
	/// `actions` on the text selected there first, lined up with its block.
	pub fn hold_selected(&mut self, ui: &UiDocument, at: NodeId, actions: Vec<Action>) {
		hold::hold_selected(&mut self.st.borrow_mut(), ui, at, actions);
	}
}

/// Whether `node` is a `text` saying what message `message` says.
///
/// That is the message itself, or one right in its body without a role (one
/// with a role labels it, as omp's "Interrupted" does).
pub fn says(message: &Node, node: &Node) -> bool {
	if node.kind() != Kind::Text || node.id() == message.id() {
		return node.kind() == Kind::Text;
	}
	let p = Props(message.props());
	node.parent() == Some(message.id())
		&& node.role().is_none()
		&& !["head", "end"]
			.iter()
			.any(|slot| p.str(slot) == Some(node.id()))
}

/// Whether `node` is a `text` saying what the prompt or reply it is, or is
/// right in, says ([`says`]): `.sf-said`, which a finger can select
/// (`omp-chat-touch.css`).
pub fn said(doc: &Document, node: &Node) -> bool {
	let says = |message: &Node| {
		matches!(part::chat(message), Some(Chat::Prompt | Chat::Reply)) && says(message, node)
	};
	node.kind() == Kind::Text
		&& (says(node) || node.parent().and_then(|id| doc.get(id)).is_some_and(says))
}

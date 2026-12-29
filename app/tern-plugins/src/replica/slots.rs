//! Named window mount points. Bindings live on their DOM owner and disappear
//! with it. Resolution walks only the invoker's ancestry, so another pane's
//! header or command lens is never a candidate.
//!
//! A pane UI bundle mounts in its own pane's scope ([`Slot::pane_scoped`]);
//! the window's slots and command lens blocks belong to a window entry's
//! `tern.ui.mount`, which needs no pane.

use serde::{Deserialize, Serialize};
use stencil_ui::{Document, NodeId};

/// A manifest-addressable host in the window, pane or inline command's scope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Slot {
	/// Primary body of the owning pane.
	#[default]
	#[serde(rename = "pane.body")]
	Body,
	/// Actions of the owning pane's header.
	#[serde(rename = "pane.header.actions")]
	Header,
	/// Window sidebar: the tab column, or the phone shell's drawer.
	#[serde(rename = "sidebar.panel")]
	Sidebar,
	/// Window widget bar row.
	#[serde(rename = "statusbar.widget")]
	Widget,
	/// A popover owned by the originating instance.
	#[serde(rename = "statusbar.popover")]
	Popover,
	/// A modal owned by the originating instance.
	#[serde(rename = "overlay.modal")]
	Modal,
	/// A persistent floating panel over panes that does not trap background
	/// input or auto-dismiss on outside clicks.
	#[serde(rename = "overlay.panel")]
	Panel,
	/// A contextual menu owned by the originating instance.
	#[serde(rename = "context.menu")]
	Menu,
	/// A particular command block's inline host, never its entire terminal.
	#[serde(rename = "inline.lens")]
	Lens,
}

impl Slot {
	/// Every slot, in declaration order.
	pub const ALL: [Self; 9] = [
		Self::Body,
		Self::Header,
		Self::Sidebar,
		Self::Widget,
		Self::Popover,
		Self::Modal,
		Self::Panel,
		Self::Menu,
		Self::Lens,
	];

	/// The manifest and `tern.ui.mount` name (`sidebar.panel`).
	pub const fn name(self) -> &'static str {
		match self {
			Self::Body => "pane.body",
			Self::Header => "pane.header.actions",
			Self::Sidebar => "sidebar.panel",
			Self::Widget => "statusbar.widget",
			Self::Popover => "statusbar.popover",
			Self::Modal => "overlay.modal",
			Self::Panel => "overlay.panel",
			Self::Menu => "context.menu",
			Self::Lens => "inline.lens",
		}
	}

	/// The slot named `name`.
	pub fn parse(name: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|slot| slot.name() == name)
	}

	/// Whether the slot is a pane's own, where that pane's UI bundle mounts
	/// (the manifest's `slot`). The others are the window's and a command
	/// lens block's, mounted from a window entry without a pane.
	pub const fn pane_scoped(self) -> bool {
		matches!(self, Self::Body | Self::Header)
	}

	/// Whether a mount in this slot floats in the window's top layer.
	pub const fn floats(self) -> bool {
		matches!(self, Self::Popover | Self::Modal | Self::Panel | Self::Menu)
	}
}

#[derive(Default)]
struct Mounts(Vec<(Slot, NodeId)>);

/// Publishes `host` in `owner`'s scope. Replacing a host updates only that
/// scope; deleting the owner frees its registrations with its node state.
pub fn register(doc: &mut Document, owner: NodeId, key: Slot, host: NodeId) {
	if let Some(mounts) = doc.state_mut::<Mounts>(owner) {
		if let Some((_, target)) = mounts.0.iter_mut().find(|(slot, _)| *slot == key) {
			*target = host;
		} else {
			mounts.0.push((key, host));
		}
	} else {
		doc.set_state(owner, Mounts(vec![(key, host)]));
	}
}

/// The live host nearest `origin`; a removed or unavailable host isn't replaced
/// by an unrelated sibling's or a stale slot-map index.
pub fn resolve(doc: &Document, origin: NodeId, key: Slot) -> Option<NodeId> {
	if !doc.contains(origin) {
		return None;
	}
	doc.inclusive_ancestors(origin)
		.find_map(|owner| {
			doc.state::<Mounts>(owner)?
				.0
				.iter()
				.find(|(slot, _)| *slot == key)
				.map(|(_, node)| *node)
		})
		.filter(|&host| doc.contains(host))
}

#[cfg(test)]
mod tests {
	use stencil_ui::Tag;

	use super::*;

	#[test]
	fn pane_mounts_never_resolve_a_sibling_or_a_retired_host() {
		let mut doc = Document::new();
		let shell = doc.body();
		let a = doc.create(Tag::Section);
		let b = doc.create(Tag::Section);
		doc.append(shell, a);
		doc.append(shell, b);
		let header = doc.create(Tag::Div);
		doc.append(a, header);
		register(&mut doc, a, Slot::Header, header);
		register(&mut doc, shell, Slot::Menu, shell);
		assert_eq!(resolve(&doc, header, Slot::Menu), Some(shell));
		assert_eq!(resolve(&doc, b, Slot::Header), None);
		doc.remove(header);
		assert_eq!(resolve(&doc, a, Slot::Header), None);
	}

	#[test]
	fn slot_names_round_trip_with_their_manifest_spelling() {
		for slot in Slot::ALL {
			assert_eq!(Slot::parse(slot.name()), Some(slot));
			let json = serde_json::to_value(slot).unwrap();
			assert_eq!(json, serde_json::Value::from(slot.name()));
		}
		assert_eq!(Slot::parse("sidebar"), None);
		assert!(Slot::Panel.floats() && !Slot::Panel.pane_scoped());
	}
}

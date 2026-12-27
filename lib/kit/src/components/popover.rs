//! Anchored overlays and the document's Escape layer stack.
//!
//! A popover is mounted on the document, with no application type in sight:
//!
//! ```ignore
//! Popover::new()
//!     .anchor(PopoverAnchor::Rect(caret))
//!     .dismiss(PopoverDismiss::Light { invoker: Some(input) })
//!     .content(|doc, slot| { /* mount rows in slot */ })
//!     .open_in(doc, PopoverOwner::Node(slot));
//! ```
//!
//! [`Popover::open_in`] takes `&mut Document`; name the [`PopoverOwner`] of the
//! pane, panel or surface the overlay belongs to so it mounts and is scoped
//! there, or [`PopoverOwner::Window`] for a window-global one.
//!
//! After the caret moves, call `handle.reposition(doc, PopoverAnchor::Rect(
//! caret))`. Hosts such as tern's `dismiss_chrome` should call
//! [`dismiss_top_layer`] before their remaining Escape routes and stop when it
//! returns true.

use std::rc::Rc;

pub use stencil_ui::top_layer::Anchor as PopoverAnchor;
use stencil_ui::{
	Document, EventKind, NodeId, RetainedComponent, Sheet, Tag,
	placement::Side,
	sheet,
	top_layer::{AnchorPlacement, DismissReason, InputTrap, KeyScope, LayerTier},
};

/// The `data-component` identity of a mounted popover's layer.
pub const POPOVER_HOST: &str = "kit-popover";

/// The [`Popover`] host sheet (`:host`/`::part`).
pub const POPOVER_SHEET: Sheet = sheet!("../../styles/popover.css");

/// Where a mounted overlay lives. Every [`Popover::open_in`] names one
/// explicitly; there is no implicit fallback to the document body, and a
/// gone or detached owner is refused rather than promoted to the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopoverOwner {
	/// The whole window: mounts under the document body, unfettered by any
	/// pane.
	Window,
	/// An ordinary native owner (a pane, panel, widget slot): mounts under
	/// its real component subtree, so the overlay's state and lifetime follow
	/// it, and is presented in the **regular top layer** — escaping clipping
	/// with its tier and input trap intact, exactly as a window-global
	/// surface does.
	Node(NodeId),
	/// A **confined** owner (an embedded or TSP host): mounts under it and is
	/// presented scoped to its box ([`Document::show_scoped_layer`]), so it
	/// can never escape the owner's region. Confinement is a visual/input
	/// boundary, not a trap: the overlay takes no window trap. Use only where
	/// escape is unwanted; an ordinary native overlay uses
	/// [`PopoverOwner::Node`].
	Confined(NodeId),
}

/// A resolved overlay home: the DOM parent the overlay mounts under (logical
/// ownership), and the node it is confined to when it is a confined overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayHome {
	/// The DOM parent the overlay mounts under.
	pub parent:  NodeId,
	/// The node the overlay is confined to, if any.
	pub confine: Option<NodeId>,
}

impl OverlayHome {
	/// Window ownership: the document body, unconfined. Never refuses.
	pub fn window(doc: &Document) -> Self {
		Self { parent: doc.body(), confine: None }
	}
}

/// Resolves `owner` against `doc`, or `None` to **refuse**: an owner that is
/// gone or detached is never silently promoted to the window.
pub fn overlay_home(doc: &Document, owner: PopoverOwner) -> Option<OverlayHome> {
	let live = |node: NodeId| doc.contains(node) && doc.is_attached(node);
	match owner {
		PopoverOwner::Window => Some(OverlayHome { parent: doc.body(), confine: None }),
		PopoverOwner::Node(node) if live(node) => Some(OverlayHome { parent: node, confine: None }),
		PopoverOwner::Confined(node) if live(node) => {
			Some(OverlayHome { parent: node, confine: Some(node) })
		},
		PopoverOwner::Node(_) | PopoverOwner::Confined(_) => None,
	}
}

/// Presents a mounted overlay at its tier and trap. `confine` names the node a
/// confined overlay is scoped to (never escaping its box, no trap); without
/// one the overlay takes the regular top layer with its trap intact. The DOM
/// parent is left alone either way: only paint and input ownership move.
pub fn show_overlay(
	doc: &mut Document,
	root: NodeId,
	confine: Option<NodeId>,
	tier: LayerTier,
	trap: InputTrap,
) {
	match confine {
		Some(owner) => doc.show_scoped_layer(root, owner, tier),
		None => doc.show_top_layer(root, tier, trap),
	}
}

/// The retained host owns its layer's stylesheet and exposes the card as
/// `::part(card)`.
struct PopoverLayer;

impl RetainedComponent for PopoverLayer {
	type Action = std::convert::Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((POPOVER_HOST, &POPOVER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, (): ()) -> (NodeId, ()) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, ())
	}

	fn patch(_: &mut Document, _: NodeId, _: &mut (), (): ()) {}
}

/// How pointer input outside a popover dismisses it.
#[derive(Clone, Copy, Debug, Default)]
pub enum PopoverDismiss {
	/// Outside input does not dismiss it.
	#[default]
	None,
	/// Outside input dismisses it before reaching its target.
	Light {
		/// The control that opened the popover, exempt from outside dismissal.
		invoker: Option<NodeId>,
	},
	/// A blocking scrim dismisses it on a press.
	Modal,
}

/// How focus is handled when an overlay opens and closes.
#[derive(Clone, Copy, Debug, Default)]
pub enum PopoverFocus {
	/// Leave focus where it is.
	#[default]
	Keep,
	/// Move focus into the overlay without restoring it.
	MoveIn,
	/// Move focus in and restore the opener on close.
	Restore,
}

/// A document-typed close hook ([`Popover::on_close`]).
type DocClose = Rc<dyn Fn(&mut Document)>;
/// A document-typed content slot ([`Popover::content`]).
type DocContent = Box<dyn FnOnce(&mut Document, NodeId)>;

/// Dismisses the document's topmost interactive surface.
pub fn dismiss_top_layer(doc: &mut Document) -> bool {
	doc.dismiss_top_layer()
}

/// Configures an anchored overlay with [`Popover::content`] and
/// [`Popover::on_close`].
pub struct Popover {
	anchor:    Option<PopoverAnchor>,
	tier:      LayerTier,
	trap:      InputTrap,
	key_scope: Option<KeyScope>,
	prefer:    Side,
	dismiss:   PopoverDismiss,
	focus:     PopoverFocus,
	role:      Option<(String, String)>,
	on_close:  Option<DocClose>,
	content:   Option<DocContent>,
}

impl Default for Popover {
	fn default() -> Self {
		Self {
			anchor:    None,
			tier:      LayerTier::Popover,
			trap:      InputTrap::None,
			key_scope: None,
			prefer:    Side::Below,
			dismiss:   PopoverDismiss::None,
			focus:     PopoverFocus::Keep,
			role:      None,
			on_close:  None,
			content:   None,
		}
	}
}

impl Popover {
	/// Creates an overlay with no outside dismissal and unchanged focus.
	pub fn new() -> Self {
		Self::default()
	}

	/// Sets its viewport anchor.
	#[must_use]
	pub const fn anchor(mut self, anchor: PopoverAnchor) -> Self {
		self.anchor = Some(anchor);
		self
	}

	/// Sets paint order and ownership of input behind the surface.
	#[must_use]
	pub const fn layer(mut self, tier: LayerTier, trap: InputTrap) -> Self {
		self.tier = tier;
		self.trap = trap;
		self
	}

	/// Sets how the presented top layer claims keyboard input (defaults to
	/// [`KeyScope::Local`] for modal traps and [`KeyScope::Window`] otherwise).
	/// Confined overlays ([`PopoverOwner::Confined`]) ignore window-wide scopes
	/// ([`KeyScope::Local`] and [`KeyScope::Back`]), just as they ignore window
	/// traps.
	#[must_use]
	pub const fn key_scope(mut self, scope: KeyScope) -> Self {
		self.key_scope = Some(scope);
		self
	}

	/// Sets the preferred side of its anchor.
	#[must_use]
	pub const fn prefer(mut self, side: Side) -> Self {
		self.prefer = side;
		self
	}

	/// Sets its outside-input policy.
	#[must_use]
	pub const fn dismiss(mut self, dismiss: PopoverDismiss) -> Self {
		self.dismiss = dismiss;
		if matches!(dismiss, PopoverDismiss::Modal) {
			self.tier = LayerTier::Modal;
			self.trap = InputTrap::Modal;
		}
		self
	}

	/// Sets its focus policy.
	#[must_use]
	pub const fn focus(mut self, focus: PopoverFocus) -> Self {
		self.focus = focus;
		self
	}

	/// Sets the overlay's accessible role and label.
	#[must_use]
	pub fn role(mut self, role: impl Into<String>, label: impl Into<String>) -> Self {
		self.role = Some((role.into(), label.into()));
		self
	}

	/// The opener focus returns to under [`PopoverFocus::Restore`].
	fn opener(&self, doc: &Document) -> Option<NodeId> {
		matches!(self.focus, PopoverFocus::Restore)
			.then(|| doc.focused())
			.flatten()
	}

	/// Builds the content inside the overlay's slot.
	#[must_use]
	pub fn content(mut self, f: impl FnOnce(&mut Document, NodeId) + 'static) -> Self {
		self.content = Some(Box::new(f));
		self
	}

	/// Runs after the overlay is dismissed by the user (Escape, or input
	/// outside it when [`PopoverDismiss::Light`]); the layer is already off
	/// the Escape stack and leaving when it runs.
	#[must_use]
	pub fn on_close(mut self, f: impl Fn(&mut Document) + 'static) -> Self {
		self.on_close = Some(Rc::new(f));
		self
	}

	/// Mounts the overlay under `owner`, or `None` when that owner is gone or
	/// detached (refused; never promoted to the window).
	///
	/// The layer stays in the owner's DOM subtree (its slot), so state and
	/// lifetime follow the owner, while [`show_overlay`] moves its paint and
	/// input ownership to the top layer. For a window-global overlay use
	/// [`Popover::open_window`].
	pub fn open_in(self, doc: &mut Document, owner: PopoverOwner) -> Option<PopoverHandle> {
		let home = overlay_home(doc, owner)?;
		Some(self.mount_document(doc, home))
	}

	/// Mounts a window-global overlay (under the document body). Never
	/// refuses: window ownership is always live.
	pub fn open_window(self, doc: &mut Document) -> PopoverHandle {
		self.mount_document(doc, OverlayHome::window(doc))
	}

	/// Presents an existing, host-owned node as the overlay (its content and
	/// teardown stay the host's): its trap, light dismissal, escape and focus
	/// return come from here.
	pub fn attach(mut self, doc: &mut Document, root: NodeId) -> AttachedPopover {
		match self.on_close.take() {
			Some(close) => doc.on_layer_dismiss(root, move |doc| close(doc)),
			None => doc.clear_layer_dismiss(root),
		}
		self.present_attached(doc, root)
	}

	fn present_attached(self, doc: &mut Document, root: NodeId) -> AttachedPopover {
		let restore = self.opener(doc);
		show_overlay(doc, root, None, self.tier, self.trap);
		let default_scope = if self.trap == InputTrap::Modal {
			KeyScope::Local
		} else {
			KeyScope::Window
		};
		doc.set_layer_key_scope(root, self.key_scope.unwrap_or(default_scope));
		doc.set_layer_return_focus(root, restore);
		if let Some(anchor) = self.anchor {
			set_anchor(doc, root, self.prefer, anchor);
		}
		if let PopoverDismiss::Light { invoker } = self.dismiss {
			doc.set_layer_light_dismiss(root, invoker);
		} else {
			doc.clear_layer_light_dismiss(root);
		}
		focus_in(doc, root, self.focus);
		AttachedPopover { root }
	}

	fn mount_document(self, doc: &mut Document, home: OverlayHome) -> PopoverHandle {
		let modal = matches!(self.dismiss, PopoverDismiss::Modal);
		let restore = self.opener(doc);
		let handle =
			scaffold(doc, home, self.anchor, self.prefer, self.trap, modal, self.role, restore);
		if let Some(content) = self.content {
			content(doc, handle.root);
		}
		present(doc, handle, home, self.tier, self.trap);
		if let Some(scope) = self.key_scope
			&& (home.confine.is_none() || !matches!(scope, KeyScope::Local | KeyScope::Back))
		{
			doc.set_layer_key_scope(handle.promoted, scope);
		}
		let close = move |doc: &mut Document| {
			if !doc.contains(handle.layer) || doc.is_exiting(handle.root) {
				return;
			}
			handle.close(doc);
			if let Some(callback) = &self.on_close {
				callback(doc);
			}
		};
		if let PopoverDismiss::Light { invoker } = self.dismiss {
			doc.set_layer_light_dismiss(handle.promoted, invoker);
		}
		if modal {
			let close = close.clone();
			doc.on_event(handle.layer, EventKind::PointerDown, move |doc, ev| {
				if ev.target == handle.layer {
					ev.prevent();
					ev.stop();
					close(doc);
				}
			});
		}
		doc.on_layer_dismiss(handle.promoted, close);
		focus_in(doc, handle.root, self.focus);
		handle
	}

	/// Mounts the overlay under `owner` (refused as [`Popover::open_in`] is)
	/// and runs `on_close` when the user dismisses it.
	pub fn open_with(
		self,
		doc: &mut Document,
		owner: PopoverOwner,
		on_close: impl Fn(&mut Document) + 'static,
	) -> Option<PopoverHandle> {
		self.on_close(on_close).open_in(doc, owner)
	}

	/// Window-global form ([`Popover::open_window`]) with a close hook.
	pub fn open_window_with(
		self,
		doc: &mut Document,
		on_close: impl Fn(&mut Document) + 'static,
	) -> PopoverHandle {
		self.on_close(on_close).open_window(doc)
	}

	/// Attaches an existing, host-owned node with a close hook.
	pub fn attach_with(
		self,
		doc: &mut Document,
		root: NodeId,
		on_close: impl Fn(&mut Document) + 'static,
	) -> AttachedPopover {
		doc.on_layer_dismiss(root, on_close);
		self.present_attached(doc, root)
	}

	/// Like [`Popover::attach_with`], but outside input runs `on_light`
	/// instead of the Escape hook. The input still reaches its target.
	pub fn attach_with_light(
		self,
		doc: &mut Document,
		root: NodeId,
		on_escape: impl Fn(&mut Document) + 'static,
		on_light: impl Fn(&mut Document) + 'static,
	) -> AttachedPopover {
		doc.on_layer_dismiss_with_reason(root, move |doc, reason| match reason {
			DismissReason::Request => on_escape(doc),
			DismissReason::Light => on_light(doc),
		});
		self.present_attached(doc, root)
	}
}

/// Creates the overlay's layer and card under `home`, anchored, and returns
/// its handle. Presentation, content and subscriptions follow on it.
fn scaffold(
	doc: &mut Document,
	home: OverlayHome,
	anchor: Option<PopoverAnchor>,
	prefer: Side,
	trap: InputTrap,
	modal: bool,
	role: Option<(String, String)>,
	restore: Option<NodeId>,
) -> PopoverHandle {
	let layer = doc.mount_component::<PopoverLayer>(home.parent, ());
	doc.add_class(layer, "kit-popover-layer");
	if modal {
		doc.add_class(layer, "modal");
	}
	let root = doc.create(Tag::Div);
	doc.add_class(root, "kit-popover");
	doc.set_attr(root, "part", "card");
	doc.set_attr(root, "tabindex", "-1");
	if let Some((role, label)) = role {
		doc.set_attr(root, "role", role);
		doc.set_attr(root, "aria-label", label);
	}
	doc.append(layer, root);
	let promoted = if trap == InputTrap::Modal {
		layer
	} else {
		root
	};
	let handle = PopoverHandle { root, layer, promoted, prefer, return_focus: restore };
	if let Some(anchor) = anchor {
		set_anchor(doc, handle.root, prefer, anchor);
	}
	handle
}

/// Presents a scaffolded overlay: paint and input move to the top layer, and
/// the opener gets focus back when it closes.
fn present(
	doc: &mut Document,
	handle: PopoverHandle,
	home: OverlayHome,
	tier: LayerTier,
	trap: InputTrap,
) {
	show_overlay(doc, handle.promoted, home.confine, tier, trap);
	doc.set_layer_return_focus(handle.promoted, handle.return_focus);
}

/// Anchors `node` at `anchor`, preferring `prefer`.
fn set_anchor(doc: &mut Document, node: NodeId, prefer: Side, anchor: PopoverAnchor) {
	doc.set_layer_anchor(node, Some(AnchorPlacement { anchor, prefer, gap: 4.0, margin: 8.0 }));
}

/// Moves focus into the overlay's first tab stop under [`PopoverFocus`].
fn focus_in(doc: &mut Document, root: NodeId, focus: PopoverFocus) {
	if matches!(focus, PopoverFocus::Keep) {
		return;
	}
	let first = doc.tab_stops(root).into_iter().next().unwrap_or(root);
	crate::focus::focus_doc(doc, first);
}

/// A mounted popover that can be moved or closed by its owner.
#[derive(Clone, Copy, Debug)]
pub struct PopoverHandle {
	/// The positioned content slot.
	pub root:     NodeId,
	layer:        NodeId,
	promoted:     NodeId,
	prefer:       Side,
	return_focus: Option<NodeId>,
}

impl PopoverHandle {
	/// Closes the overlay (no-op once closed or leaving): off the Escape
	/// stack and the light dismissal at once, drawn (inert) for the exit its
	/// stylesheet gives its `.closing` ([`crate::motion::leave`]), then
	/// removed once it ends. Focus still inside goes back to its opener.
	pub fn close(self, doc: &mut Document) {
		if !doc.contains(self.layer) || doc.is_exiting(self.root) {
			return;
		}
		doc.retire_top_layer(self.promoted);
		doc.set_attr(self.layer, "inert", true);
		let layer = self.layer;
		crate::motion::leave(doc, self.root, move |doc| {
			if doc.contains(layer) {
				doc.remove(layer);
			}
		});
	}

	/// Recomputes placement after the anchor or content changes.
	pub fn reposition(self, doc: &mut Document, anchor: PopoverAnchor) {
		if !doc.contains(self.root) {
			return;
		}
		set_anchor(doc, self.root, self.prefer, anchor);
	}
}

/// Registration of an existing overlay whose node remains owned by its host.
#[derive(Clone, Copy, Debug)]
pub struct AttachedPopover {
	root: NodeId,
}

impl AttachedPopover {
	/// Ends the presentation and its outside hook, leaving the owner's node in
	/// place.
	pub fn close(self, doc: &mut Document) {
		doc.clear_layer_dismiss(self.root);
		doc.hide_top_layer(self.root);
	}
}

#[cfg(test)]
mod tests {
	use std::{cell::Cell, rc::Rc};

	use stencil_ui::{
		Document, InputEvent, Key, Modifiers, Pointer, PointerButton, Tag,
		css::{Keyword, Property, Value},
	};

	use super::{KeyScope, Popover, PopoverAnchor, PopoverDismiss, PopoverOwner, dismiss_top_layer};

	fn doc(viewport: (f32, f32)) -> Document {
		let mut doc = Document::new();
		doc.set_viewport(viewport.0, viewport.1, 1.0);
		doc
	}

	/// An owned popover mounts in its owner's slot (never the body), stays
	/// scoped to it, and leaves when the owner goes.
	#[test]
	fn an_owned_popover_keeps_its_slot_and_leaves_with_its_owner() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.append(body, pane);
		let button = doc.create(Tag::Button);
		doc.append(pane, button);
		let handle = Popover::new()
			.anchor(PopoverAnchor::Node(button))
			.dismiss(PopoverDismiss::Light { invoker: Some(button) })
			.content(|doc: &mut Document, slot| {
				doc.append_text(slot, "row");
			})
			.open_in(&mut doc, PopoverOwner::Node(pane))
			.expect("live owner");
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		assert_eq!(doc.parent(layer), Some(pane), "mounts under its owner, not the body");
		assert_eq!(doc.top_layer(), Some(handle.root), "presented at its tier");
		assert!(doc.modal_root().is_none(), "a light overlay is not window-modal");
		doc.remove(pane);
		doc.update(0.0);
		assert!(doc.top_layer().is_none(), "goes with its owner");
	}

	/// A window-global modal popover mounts under the body, owns the window's
	/// input and its focus return.
	#[test]
	fn a_window_popover_is_owned_by_the_document() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let button = doc.create(Tag::Button);
		doc.append(body, button);
		doc.focus(button);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Modal)
			.content(|doc: &mut Document, slot| {
				let field = doc.create(Tag::Button);
				doc.append(slot, field);
			})
			.open_window(&mut doc);
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		assert_eq!(doc.parent(layer), Some(body));
		assert_eq!(doc.modal_root(), Some(layer), "blocks the window");
		assert!(doc.layer_owns_keys(), "and takes its keys");
		handle.close(&mut doc);
		doc.update(0.0);
		assert!(doc.top_layer().is_none(), "closed");
	}

	/// An owner that is already gone is refused, never promoted to the window.
	#[test]
	fn a_detached_owner_refuses_to_open() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let gone = doc.create(Tag::Div);
		doc.append(body, gone);
		doc.remove(gone);
		assert!(
			Popover::new()
				.open_in(&mut doc, PopoverOwner::Node(gone))
				.is_none(),
			"a detached owner refuses rather than mounting at the window"
		);
		assert!(doc.top_layer().is_none());
		assert!(
			Popover::new()
				.open_in(&mut doc, PopoverOwner::Confined(gone))
				.is_none()
		);
		assert!(doc.top_layer().is_none());
	}

	/// An ordinary native owner keeps its tier and input trap: it is presented
	/// in the regular top layer, not scoped away.
	#[test]
	fn an_owned_overlay_keeps_its_trap_in_the_regular_layer() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.append(body, pane);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Modal)
			.open_in(&mut doc, PopoverOwner::Node(pane))
			.expect("live owner");
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		assert_eq!(doc.parent(layer), Some(pane));
		assert_eq!(doc.modal_root(), Some(layer), "the trap survives regular ownership");
		assert!(doc.layer_owns_keys());
	}

	/// A confined owner is scoped to its box and takes no window trap or
	/// window-wide key scope.
	#[test]
	fn a_confined_owner_is_scoped_and_takes_no_trap() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.set_style(pane, "width:160px;height:100px");
		doc.append(body, pane);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Modal)
			.key_scope(KeyScope::Local)
			.open_in(&mut doc, PopoverOwner::Confined(pane))
			.expect("live owner");
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		// Only a rendered scope participates in keyboard dismissal.
		doc.update(0.0);
		assert_eq!(doc.parent(layer), Some(pane), "mounts under its owner");
		assert_eq!(doc.top_layer(), Some(layer), "presented scoped to the owner");
		assert!(doc.modal_root().is_none(), "a confined overlay owns no window trap");
		assert!(!doc.layer_owns_keys(), "a confined overlay must not claim window keys");
		assert!(!doc.layer_owns_back(), "a confined overlay must not claim window Back");
		handle.close(&mut doc);
		doc.update(0.0);

		let back = Popover::new()
			.key_scope(KeyScope::Back)
			.open_in(&mut doc, PopoverOwner::Confined(pane))
			.expect("live owner");
		doc.update(0.0);
		assert!(!doc.layer_owns_keys());
		assert!(!doc.layer_owns_back(), "a confined Back overlay must not claim window Back");
		doc.set_style(pane, "display:none");
		doc.update(0.0);
		assert!(doc.top_layer().is_none(), "a hidden scope cannot own Escape");
		back.close(&mut doc);
	}

	/// The mounted layer takes kit's popover sheet through its `data-component`
	/// host (`:host`) and its card through `::part(card)`; a plain class rule
	/// no longer carries them.
	#[test]
	fn the_mounted_popover_takes_the_component_host_sheet() {
		let mut doc = doc((320.0, 200.0));
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		let handle = Popover::new().open_window(&mut doc);
		doc.update(0.0);
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		let position = |node| {
			doc.node(node)
				.style()
				.computed
				.get(Property::Position)
				.clone()
		};
		assert!(
			matches!(position(layer), Value::Keyword(Keyword::Fixed)),
			":host matched the layer: {:?}",
			position(layer)
		);
		assert!(
			matches!(position(handle.root), Value::Keyword(Keyword::Fixed)),
			"::part(card) matched the card: {:?}",
			position(handle.root)
		);
	}

	/// Dismissing a document popover (the route a host's Escape takes) runs its
	/// close hook exactly once and takes the layer away.
	#[test]
	fn dismissing_a_document_popover_runs_its_close_once() {
		let closed = Rc::new(Cell::new(0));
		let mut doc = doc((320.0, 200.0));
		let flag = Rc::clone(&closed);
		let handle = Popover::new()
			.on_close(move |_: &mut Document| flag.set(flag.get() + 1))
			.content(|doc: &mut Document, slot| {
				doc.append_text(slot, "row");
			})
			.open_in(&mut doc, PopoverOwner::Window)
			.expect("window owner");
		assert!(doc.top_layer().is_some());
		assert!(dismiss_top_layer(&mut doc), "there was a layer to dismiss");
		doc.update(0.0);
		assert_eq!(closed.get(), 1, "the close hook ran exactly once");
		assert!(doc.top_layer().is_none(), "the layer left");
		assert!(!doc.contains(handle.layer), "and was removed");
	}

	/// An owner that goes away takes its overlay with it, and that is not a
	/// dismissal: the close hook never runs.
	#[test]
	fn a_stale_owner_takes_its_popover_without_running_the_close() {
		let closed = Rc::new(Cell::new(0));
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.append(body, pane);
		let flag = Rc::clone(&closed);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Light { invoker: None })
			.on_close(move |_: &mut Document| flag.set(flag.get() + 1))
			.open_in(&mut doc, PopoverOwner::Node(pane))
			.expect("live owner");
		assert!(doc.contains(handle.layer));
		doc.remove(pane);
		doc.update(0.0);
		assert!(!doc.contains(handle.layer), "the overlay left with its owner");
		assert_eq!(closed.get(), 0, "a vanished owner is not a dismissal");
	}

	/// The adapter binds a close hook to the same core and dismissal route as
	/// the document path.
	#[test]
	fn a_host_popover_opens_and_closes_through_the_adapter() {
		let closed = Rc::new(Cell::new(0));
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.append(body, pane);
		let flag = Rc::clone(&closed);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Light { invoker: None })
			.open_with(&mut doc, PopoverOwner::Node(pane), move |_: &mut Document| {
				flag.set(flag.get() + 1);
			})
			.expect("live owner");
		let layer = doc.parent(handle.root).expect("the layer holds the card");
		assert_eq!(doc.parent(layer), Some(pane), "the adapter mounts it in its owner");
		assert!(dismiss_top_layer(&mut doc));
		doc.update(0.0);
		assert_eq!(closed.get(), 1, "the close hook ran");
		assert!(doc.top_layer().is_none());
	}

	#[test]
	fn outside_input_and_escape_run_only_their_own_attached_hook() {
		let mut doc = doc((320.0, 200.0));
		let body = doc.body();
		let root = doc.create(Tag::Div);
		doc.append(body, root);
		let escape = Rc::new(Cell::new(0));
		let light = Rc::new(Cell::new(0));
		let (e, l) = (Rc::clone(&escape), Rc::clone(&light));
		Popover::new()
			.dismiss(PopoverDismiss::Light { invoker: None })
			.attach_with_light(
				&mut doc,
				root,
				move |doc| {
					e.set(e.get() + 1);
					doc.hide_top_layer(root);
				},
				// A dirty glimpse stays open and re-arms its light boundary.
				move |doc| {
					l.set(l.get() + 1);
					doc.set_layer_light_dismiss(root, None);
				},
			);
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		let button = PointerButton::Primary;
		let (x, y) = (160.0, 100.0);
		doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		assert_eq!((escape.get(), light.get()), (0, 1));
		assert_eq!(doc.top_layer(), Some(root));
		doc.handle_input(InputEvent::KeyDown {
			key: Key::Escape,
			mods,
			repeat: false,
			physical: Default::default(),
		});
		assert_eq!((escape.get(), light.get()), (1, 1));
		assert!(doc.top_layer().is_none());
	}

	#[test]
	fn closing_an_attached_layer_from_its_document_releases_the_host_light_hook() {
		let mut doc = Document::new();
		let root = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, root);
		let held = Rc::new(());
		let weak = Rc::downgrade(&held);
		let handle = Popover::new()
			.dismiss(PopoverDismiss::Light { invoker: None })
			.attach_with_light(
				&mut doc,
				root,
				|_| {},
				move |_| {
					let _ = &held;
				},
			);
		handle.close(&mut doc);
		assert!(doc.contains(root));
		assert!(doc.top_layer().is_none());
		assert!(weak.upgrade().is_none());
	}

	/// Re-attaching an existing node replaces its Dismiss hook (the stable
	/// binding) instead of stacking another Dismiss listener on it.
	#[test]
	fn re_attaching_a_node_replaces_its_dismiss_hook() {
		let first = Rc::new(Cell::new(0));
		let second = Rc::new(Cell::new(0));
		let mut doc = doc((320.0, 200.0));
		let root = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, root);
		let a = Rc::clone(&first);
		Popover::new()
			.on_close(move |_: &mut Document| a.set(a.get() + 1))
			.attach(&mut doc, root);
		let b = Rc::clone(&second);
		Popover::new()
			.on_close(move |_: &mut Document| b.set(b.get() + 1))
			.attach(&mut doc, root);
		assert!(dismiss_top_layer(&mut doc));
		doc.update(0.0);
		assert_eq!(first.get(), 0, "the replaced hook never runs");
		assert_eq!(second.get(), 1, "only the newest hook runs, once");
	}

	/// Re-attaching the same node without a hook clears the one it had.
	#[test]
	fn re_attaching_without_a_hook_clears_the_old_one() {
		let fired = Rc::new(Cell::new(0));
		let mut doc = doc((320.0, 200.0));
		let root = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, root);
		let f = Rc::clone(&fired);
		Popover::new()
			.on_close(move |_: &mut Document| f.set(f.get() + 1))
			.attach(&mut doc, root);
		Popover::new().attach(&mut doc, root);
		assert!(dismiss_top_layer(&mut doc));
		doc.update(0.0);
		assert_eq!(fired.get(), 0, "the cleared hook does not run");
		assert!(doc.top_layer().is_none(), "without a hook the default hide runs");
	}

	#[test]
	fn key_scope_applies_to_mounted_and_attached_popovers() {
		let mut doc = doc((320.0, 200.0));
		let mounted = Popover::new()
			.key_scope(KeyScope::Back)
			.open_window(&mut doc);
		assert!(doc.layer_owns_back());
		assert!(!doc.layer_owns_keys());
		mounted.close(&mut doc);
		assert!(!doc.layer_owns_back());

		let root = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, root);
		Popover::new()
			.key_scope(KeyScope::Back)
			.attach(&mut doc, root);
		Popover::new().attach(&mut doc, root);
		assert!(!doc.layer_owns_back(), "reattaching without a scope restores the default");

		let attached = Popover::new()
			.key_scope(KeyScope::Local)
			.attach(&mut doc, root);
		assert!(doc.layer_owns_keys());
		assert!(doc.layer_owns_back());
		attached.close(&mut doc);
		assert!(!doc.layer_owns_keys());
		assert!(!doc.layer_owns_back());
	}
}

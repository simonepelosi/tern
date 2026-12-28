//! Accessibility mirror: the window's AccessKit tree as a transparent DOM
//! subtree over the canvas, which the browser exposes to assistive
//! technology like any other page content.
//!
//! Each node becomes an absolutely positioned `<div>` nested like the tree
//! (so lists, menus, tables, dialogs and live regions keep their ARIA
//! structure) and placed at the node's bounds (so screen-reader cursors
//! outline the drawn control), carrying its role, name, value and states as
//! ARIA attributes and its text as a text node. [`TreeUpdate`]s are applied
//! by node id: new nodes are created, changed ones re-described, children
//! reordered in place and removed subtrees dropped.
//!
//! Elements neither paint nor take the pointer (`pointer-events: none`), so
//! the canvas keeps every mouse, pen and touch event. Screen readers
//! activate an element by dispatching a `click` to it (not by hit testing),
//! which arrives as [`Action::Click`].
//!
//! Focus: when the app moves focus, keyboard focus stays where it is (the
//! canvas, or the text-input element while a field is edited) and the
//! focused node is announced through `aria-activedescendant` on both, so
//! typing and IME composition are never interrupted. Only a screen reader
//! moves DOM focus into the mirror (elements of nodes that support
//! [`Action::Focus`] have `tabindex="-1"`); that arrives as
//! [`Action::Focus`], keys pressed there still reach the app, and while DOM
//! focus is in the mirror the app's later focus changes move it along. A
//! text field focused this way turns text input on, which moves DOM focus to
//! the text-input element as usual, so the IME keeps working.

use std::{
	cell::{Cell, RefCell},
	collections::{HashMap, HashSet, hash_map},
	sync::atomic::{AtomicU32, Ordering},
};

use accesskit::{
	Action, ActionRequest, Affine, AriaCurrent, AutoComplete, HasPopup, Invalid, Live, Node, NodeId,
	Orientation, Rect, Role, SortDirection, TextDirection, Toggled, TreeId, TreeUpdate,
};
use wasm_bindgen::JsCast;
use web_sys::{Document, Element, HtmlCanvasElement, HtmlElement, Text};

use super::shared::Shared;
use crate::{DSize, DVec2, Event};

/// Mirrors created on the page so far, for element ids unique across mounts.
static MIRRORS: AtomicU32 = AtomicU32::new(0);

/// Inline style of every node element: invisible, inert to the pointer,
/// positioned by the node's bounds.
const NODE_STYLE: &str = "position:absolute;box-sizing:border-box;margin:0;padding:0;border:0;\
                          outline:none;overflow:visible;color:transparent;background:transparent;\
                          pointer-events:none;user-select:none;-webkit-user-select:none";

/// Inline style of the container over the canvas. `overflow: clip` keeps
/// nodes outside the canvas from growing the page's scroll area and cannot
/// be scrolled by focusing them.
const ROOT_STYLE: &str = "position:absolute;margin:0;padding:0;border:0;overflow:clip;\
                          pointer-events:none;user-select:none;-webkit-user-select:none";

/// The mirror of one mounted canvas.
pub struct Mirror {
	/// The page.
	document:     Document,
	/// Container over the canvas holding the root node's element.
	root:         HtmlElement,
	/// Prefix of node element ids (`<prefix><node id>`), unique to this
	/// mount.
	prefix:       String,
	/// CSS selector matching this mirror's node elements.
	selector:     String,
	/// The mirror added the canvas's `role` (the page had none).
	canvas_role:  Cell<bool>,
	/// The mirror names the canvas after the root node (the page did not
	/// label it).
	canvas_label: Cell<bool>,
	/// The mirrored tree.
	tree:         RefCell<Tree>,
}

/// Where keyboard focus should move after an update (done once the tree is
/// no longer borrowed, since focusing fires the mirror's listeners).
pub enum FocusMove {
	/// To the element of the newly focused node.
	Element(HtmlElement),
	/// Back to the canvas or its text-input element.
	Input,
}

/// The mirrored nodes.
#[derive(Default)]
struct Tree {
	/// Every node in the tree, by id.
	nodes:  HashMap<NodeId, Entry>,
	/// The root (window) node.
	root:   Option<NodeId>,
	/// The focused node of the last update.
	focus:  Option<NodeId>,
	/// Canvas size in points: the container's box and the frame of a root
	/// without bounds.
	size:   DSize,
	/// Container placement last applied (canvas origin in its offset parent,
	/// canvas size).
	placed: Option<(DVec2, DSize)>,
}

/// A node and its element.
struct Entry {
	/// The node's element.
	element:    HtmlElement,
	/// Text node (first child of `element`) and the text it holds.
	text:       Option<(Text, String)>,
	/// The node as last updated.
	node:       Node,
	/// Parent node; `None` for the root (and nodes not yet adopted).
	parent:     Option<NodeId>,
	/// ARIA attributes set on `element`.
	attributes: Vec<(&'static str, String)>,
	/// The node's coordinate space: its and its ancestors' transforms
	/// combined.
	space:      Affine,
	/// The element's box in view points.
	rect:       Rect,
	/// `left`, `top` (relative to the parent's box), `width` and `height`
	/// last written to the element's style.
	placed:     Option<crate::DRect>,
}

impl Mirror {
	/// An empty, unattached mirror.
	pub fn new(document: &Document) -> Self {
		let root = document
			.create_element("div")
			.expect("div is a valid element name")
			.unchecked_into::<HtmlElement>();
		root.style().set_css_text(ROOT_STYLE);
		let prefix = format!("stencil-a11y-{}-", MIRRORS.fetch_add(1, Ordering::Relaxed));
		let selector = format!("[id^=\"{prefix}\"]");
		Self {
			document: document.clone(),
			root,
			prefix,
			selector,
			canvas_role: Cell::new(false),
			canvas_label: Cell::new(false),
			tree: RefCell::new(Tree::default()),
		}
	}

	/// The container over the canvas, where the mirror's listeners go.
	pub const fn element(&self) -> &HtmlElement {
		&self.root
	}

	/// Inserts the container after `canvas` (so it scrolls with it) and makes
	/// the canvas an ARIA `application` (it handles its own keyboard, and
	/// `aria-activedescendant` needs a widget role) unless the page gave it
	/// a role.
	pub fn mount(&self, canvas: &HtmlCanvasElement) {
		if !canvas.has_attribute("role") {
			let _ = canvas.set_attribute("role", "application");
			self.canvas_role.set(true);
		}
		self
			.canvas_label
			.set(!canvas.has_attribute("aria-label") && !canvas.has_attribute("aria-labelledby"));
		let next = canvas.next_sibling();
		let inserted = canvas
			.parent_node()
			.is_some_and(|parent| parent.insert_before(&self.root, next.as_ref()).is_ok());
		if !inserted && let Some(body) = self.document.body() {
			let _ = body.append_child(&self.root);
		}
	}

	/// Removes the container and every node, and the canvas attributes the
	/// mirror set.
	pub fn unmount(&self, canvas: &HtmlCanvasElement) {
		self.root.remove();
		self.root.set_text_content(None);
		self.tree.take();
		let _ = canvas.remove_attribute("aria-activedescendant");
		if self.canvas_role.take() {
			let _ = canvas.remove_attribute("role");
		}
		if self.canvas_label.take() {
			let _ = canvas.remove_attribute("aria-label");
		}
	}

	/// Whether `node` is in the mirror.
	pub fn contains(&self, node: &web_sys::Node) -> bool {
		self.root.contains(Some(node))
	}

	/// Places the container over the canvas: `origin` is the canvas's content
	/// box in its offset parent, `size` its CSS size.
	pub fn place(&self, origin: DVec2, size: DSize) {
		let mut tree = self.tree.borrow_mut();
		if tree.placed == Some((origin, size)) {
			return;
		}
		tree.placed = Some((origin, size));
		let style = self.root.style();
		for (property, value) in
			[("left", origin.x), ("top", origin.y), ("width", size.w), ("height", size.h)]
		{
			let _ = style.set_property(property, &format!("{value}px"));
		}
		if tree.size != size {
			tree.size = size;
			if let Some(root) = tree.root {
				tree.relayout(root);
			}
		}
	}

	/// Applies `update` (nodes, tree root, focus). Returns where DOM focus
	/// should move: only when it is in the mirror (a screen reader put it
	/// there) and the app focused another node.
	pub fn update(&self, shared: &Shared, update: TreeUpdate) -> Option<FocusMove> {
		// The runtime never grafts subtrees.
		if update.tree_id != TreeId::ROOT {
			return None;
		}
		let mut tree = self.tree.borrow_mut();
		let tree = &mut *tree;
		if let Some(info) = &update.tree
			&& tree.root != Some(info.root)
		{
			rescue_focus(shared, &self.root);
			self.root.set_text_content(None);
			tree.nodes.clear();
			tree.root = Some(info.root);
			tree.focus = None;
		}
		let root = tree.root?;

		let mut changed = Vec::with_capacity(update.nodes.len());
		for (id, node) in update.nodes {
			let old = match tree.nodes.entry(id) {
				hash_map::Entry::Occupied(mut entry) => {
					if entry.get().node == node {
						continue;
					}
					Some(std::mem::replace(&mut entry.get_mut().node, node))
				},
				hash_map::Entry::Vacant(entry) => {
					entry.insert(self.create(id, node));
					None
				},
			};
			changed.push((id, old));
		}

		let mut children = Vec::new();
		let mut detached = Vec::new();
		let mut reparented = Vec::new();
		for (id, old) in &changed {
			tree.reconcile(*id, old.as_ref(), &mut children, &mut detached, &mut reparented);
		}
		if let Some(entry) = tree.nodes.get_mut(&root) {
			entry.parent = None;
			if !self.root.is_same_node(entry.element.parent_node().as_ref()) {
				let _ = self.root.append_child(&entry.element);
			}
		}
		for (child, parent) in detached {
			let Some(entry) = tree.nodes.get(&child) else {
				continue;
			};
			// Still under the parent that dropped it: not adopted elsewhere.
			if entry.parent == Some(parent) {
				rescue_focus(shared, &entry.element);
				tree.remove(child);
			}
		}
		// New nodes no parent adopted are not part of the tree.
		changed.retain(|(id, old)| {
			let attached = tree
				.nodes
				.get(id)
				.is_some_and(|entry| entry.parent.is_some() || *id == root);
			if !attached && old.is_none() {
				tree.nodes.remove(id);
			}
			attached
		});

		for (id, old) in &changed {
			tree.describe(*id, &self.prefix);
			let set_size = tree
				.nodes
				.get(id)
				.and_then(|entry| entry.node.size_of_set());
			if old
				.as_ref()
				.is_some_and(|old| old.size_of_set() != set_size)
			{
				tree.describe_items(*id, &self.prefix);
			}
		}
		for id in changed.iter().map(|(id, _)| *id).chain(reparented) {
			tree.relayout(id);
		}
		if self.canvas_label.get() && changed.iter().any(|(id, _)| *id == root) {
			match tree.nodes.get(&root).and_then(|entry| entry.node.label()) {
				Some(label) => {
					let _ = shared.canvas.set_attribute("aria-label", label);
				},
				None => {
					let _ = shared.canvas.remove_attribute("aria-label");
				},
			}
		}
		self.refocus(shared, tree, update.focus)
	}

	/// Records the tree's focus: points the canvas's and text-input
	/// element's `aria-activedescendant` at it and, when DOM focus is in the
	/// mirror, says where it should follow.
	fn refocus(&self, shared: &Shared, tree: &mut Tree, focus: NodeId) -> Option<FocusMove> {
		if tree.focus.replace(focus) == Some(focus) {
			return None;
		}
		let target = if Some(focus) == tree.root {
			None
		} else {
			tree.nodes.get(&focus).map(|entry| entry.element.clone())
		};
		let hosts: [&Element; 2] = [&shared.canvas, &shared.textarea];
		for host in hosts {
			let _ = match &target {
				Some(element) => host.set_attribute("aria-activedescendant", &element.id()),
				None => host.remove_attribute("aria-activedescendant"),
			};
		}
		let active = shared.document.active_element()?;
		if !self.contains(&active) {
			return None;
		}
		match target {
			Some(element) if element.is_same_node(Some(active.as_ref())) => None,
			Some(element) if element.has_attribute("tabindex") => Some(FocusMove::Element(element)),
			_ => Some(FocusMove::Input),
		}
	}

	/// A new, unattached element for node `id`.
	fn create(&self, id: NodeId, node: Node) -> Entry {
		let element = self
			.document
			.create_element("div")
			.expect("div is a valid element name")
			.unchecked_into::<HtmlElement>();
		element.set_id(&format!("{}{}", self.prefix, id.0));
		element.style().set_css_text(NODE_STYLE);
		Entry {
			element,
			text: None,
			node,
			parent: None,
			attributes: Vec::new(),
			space: Affine::IDENTITY,
			rect: Rect::ZERO,
			placed: None,
		}
	}

	/// The node whose element `event` targets (or is inside).
	pub fn target(&self, event: &web_sys::Event) -> Option<NodeId> {
		let element = event.target()?.dyn_into::<Element>().ok()?;
		let element = element.closest(&self.selector).ok()??;
		let id = element.id().strip_prefix(&self.prefix)?.parse().ok()?;
		Some(NodeId(id))
	}

	/// The focused node of the last update.
	pub fn focus(&self) -> Option<NodeId> {
		self.tree.borrow().focus
	}

	/// `id` or its nearest ancestor that supports [`Action::Click`] (a screen
	/// reader activates the element under its cursor, which may be a label
	/// inside the control).
	pub fn clickable(&self, id: NodeId) -> Option<NodeId> {
		let tree = self.tree.borrow();
		let mut next = Some(id);
		while let Some(id) = next {
			let entry = tree.nodes.get(&id)?;
			if entry.node.supports_action(Action::Click) {
				return Some(id);
			}
			next = entry.parent;
		}
		None
	}

	/// The actions a screen reader focusing node `id` asks for: scrolling it
	/// into view when it lies outside the canvas, then focus, as far as the
	/// node supports them.
	pub fn focus_actions(&self, id: NodeId) -> Vec<Action> {
		let tree = self.tree.borrow();
		let Some(entry) = tree.nodes.get(&id) else {
			return Vec::new();
		};
		let view = Rect::new(0.0, 0.0, tree.size.w, tree.size.h);
		let outside = view.intersect(entry.rect) != entry.rect;
		[(Action::ScrollIntoView, outside), (Action::Focus, true)]
			.into_iter()
			.filter(|&(action, wanted)| wanted && entry.node.supports_action(action))
			.map(|(action, _)| action)
			.collect()
	}
}

impl Tree {
	/// Brings node `id`'s child elements in line with its children: drops
	/// the removed ones (to `detached`, with `id`, until it is known whether
	/// another parent adopted them), inserts and reorders the rest, and
	/// adopts them (moved ones to `reparented`). `old` is the node before
	/// the update (`None` if new); `buffer` is scratch space.
	fn reconcile(
		&mut self,
		id: NodeId,
		old: Option<&Node>,
		buffer: &mut Vec<NodeId>,
		detached: &mut Vec<(NodeId, NodeId)>,
		reparented: &mut Vec<NodeId>,
	) {
		let Some(entry) = self.nodes.get(&id) else {
			return;
		};
		let children = entry.node.children();
		if old.is_some_and(|old| old.children() == children) {
			return;
		}
		let parent = entry.element.clone();
		buffer.clear();
		buffer.extend_from_slice(children);
		if let Some(old) = old {
			let current: HashSet<NodeId> = buffer.iter().copied().collect();
			detached.extend(
				old.children()
					.iter()
					.filter(|child| !current.contains(child))
					.map(|&child| (child, id)),
			);
		}
		let mut cursor = parent.first_element_child();
		for &child in buffer.iter() {
			let Some(entry) = self.nodes.get_mut(&child) else {
				continue;
			};
			if entry
				.parent
				.replace(id)
				.is_some_and(|previous| previous != id)
			{
				reparented.push(child);
			}
			let element: &Element = &entry.element;
			if cursor
				.as_ref()
				.is_some_and(|cursor| cursor.is_same_node(Some(element.as_ref())))
			{
				cursor = cursor.and_then(|cursor| cursor.next_element_sibling());
			} else {
				let _ = parent.insert_before(element, cursor.as_ref().map(AsRef::as_ref));
			}
		}
	}

	/// Removes node `id`'s element and forgets it and its descendants, except
	/// those another parent adopted (their elements moved there).
	fn remove(&mut self, id: NodeId) {
		if let Some(entry) = self.nodes.get(&id) {
			entry.element.remove();
		}
		let mut stack = vec![id];
		while let Some(id) = stack.pop() {
			if let Some(entry) = self.nodes.remove(&id) {
				stack.extend(entry.node.children().iter().copied().filter(|child| {
					self
						.nodes
						.get(child)
						.is_some_and(|entry| entry.parent == Some(id))
				}));
			}
		}
	}

	/// Item count for node `id`'s `aria-setsize`: declared by its nearest
	/// ancestor that has one, when the node has a position in the set.
	fn set_size(&self, id: NodeId) -> Option<usize> {
		let entry = self.nodes.get(&id)?;
		entry.node.position_in_set()?;
		let mut next = entry.parent;
		while let Some(id) = next {
			let entry = self.nodes.get(&id)?;
			if let Some(size) = entry.node.size_of_set() {
				return Some(size);
			}
			next = entry.parent;
		}
		None
	}

	/// Re-applies node `id`'s ARIA attributes and text.
	fn describe(&mut self, id: NodeId, prefix: &str) {
		let set_size = self.set_size(id);
		if let Some(entry) = self.nodes.get_mut(&id) {
			let semantics = semantics(&entry.node, set_size, prefix);
			entry.apply(semantics);
		}
	}

	/// Re-describes the items of container `id` (descendants with a position
	/// in its set, not inside a nested set) after its item count changed.
	fn describe_items(&mut self, id: NodeId, prefix: &str) {
		let Some(entry) = self.nodes.get(&id) else {
			return;
		};
		let mut stack = entry.node.children().to_vec();
		while let Some(id) = stack.pop() {
			let Some(entry) = self.nodes.get(&id) else {
				continue;
			};
			let nested = entry.node.size_of_set().is_some();
			if !nested {
				stack.extend_from_slice(entry.node.children());
			}
			if entry.node.position_in_set().is_some() {
				self.describe(id, prefix);
			}
		}
	}

	/// Places node `id`'s element at its bounds (in its coordinate space,
	/// relative to its parent's box; the parent's box without bounds), and
	/// its descendants too when its box or space moved.
	fn relayout(&mut self, id: NodeId) {
		let parent = self.nodes.get(&id).and_then(|entry| entry.parent);
		let (space, frame) = match parent {
			Some(parent) => match self.nodes.get(&parent) {
				Some(parent) => (parent.space, parent.rect),
				None => return,
			},
			None => (Affine::IDENTITY, Rect::new(0.0, 0.0, self.size.w, self.size.h)),
		};
		let Some(entry) = self.nodes.get_mut(&id) else {
			return;
		};
		let space = entry
			.node
			.transform()
			.map_or(space, |transform| space * *transform);
		let rect = entry
			.node
			.bounds()
			.map_or(frame, |bounds| space.transform_rect_bbox(bounds));
		let placed =
			crate::DRect::new(rect.x0 - frame.x0, rect.y0 - frame.y0, rect.width(), rect.height());
		if entry.placed != Some(placed) {
			let style = entry.element.style();
			for (property, value) in ["left", "top", "width", "height"]
				.into_iter()
				.zip(placed.to_array())
			{
				let _ = style.set_property(property, &format!("{value}px"));
			}
			entry.placed = Some(placed);
		}
		if entry.space == space && entry.rect == rect {
			return;
		}
		entry.space = space;
		entry.rect = rect;
		let children = entry.node.children().to_vec();
		for child in children {
			self.relayout(child);
		}
	}
}

impl Entry {
	/// Sets the element's attributes and text to `semantics`, touching only
	/// what changed.
	fn apply(&mut self, semantics: Semantics) {
		let Semantics { attributes, text } = semantics;
		for (name, _) in &self.attributes {
			if !attributes.iter().any(|(new, _)| new == name) {
				let _ = self.element.remove_attribute(name);
			}
		}
		for (name, value) in &attributes {
			if !self
				.attributes
				.iter()
				.any(|(old, previous)| old == name && previous == value)
			{
				let _ = self.element.set_attribute(name, value);
			}
		}
		self.attributes = attributes;
		match (text, &mut self.text) {
			(Some(text), Some((node, current))) => {
				if *current != text {
					node.set_node_value(Some(&text));
					*current = text;
				}
			},
			(Some(text), None) => {
				let Some(document) = self.element.owner_document() else {
					return;
				};
				let node = document.create_text_node(&text);
				let first = self.element.first_child();
				let _ = self.element.insert_before(&node, first.as_ref());
				self.text = Some((node, text));
			},
			(None, Some(_)) => {
				if let Some((node, _)) = self.text.take() {
					let _ = self.element.remove_child(&node);
				}
			},
			(None, None) => {},
		}
	}
}

/// Moves keyboard focus back to the canvas (or text-input element) when it
/// is inside `element`, which is about to leave the page.
fn rescue_focus(shared: &Shared, element: &Element) {
	if shared
		.document
		.active_element()
		.is_some_and(|active| element.contains(Some(active.as_ref())))
	{
		shared.focus_input();
	}
}

/// An [`Event::AccessibilityAction`] asking for `action` on node `id`.
const fn request(action: Action, id: NodeId) -> Event {
	Event::AccessibilityAction(ActionRequest {
		action,
		target_tree: TreeId::ROOT,
		target_node: id,
		data: None,
	})
}

/// A screen reader activated a mirror element (a `click` dispatched to it;
/// the pointer never reaches the mirror): [`Action::Click`] on its nearest
/// clickable node.
pub fn click(shared: &Shared, event: &web_sys::Event) {
	let Some(id) = shared.a11y.target(event) else {
		return;
	};
	event.prevent_default();
	if let Some(id) = shared.a11y.clickable(id) {
		shared.dispatch(request(Action::Click, id));
	}
}

/// A screen reader moved DOM focus to a mirror element:
/// [`Action::ScrollIntoView`] (when outside the canvas) and
/// [`Action::Focus`] for its node, unless it already has focus.
pub fn focus_in(shared: &Shared, event: &web_sys::Event) {
	let Some(id) = shared.a11y.target(event) else {
		return;
	};
	if shared.a11y.focus() == Some(id) {
		return;
	}
	let actions = shared.a11y.focus_actions(id);
	shared.dispatch_all(actions.into_iter().map(|action| request(action, id)));
}

/// How a role carries a node's label and value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
	/// Content that cannot be named (generic, paragraph, inline text): label
	/// and value are the element's text.
	Plain,
	/// Structure read by its content (headings, list items, cells, live
	/// regions, whose announcements are content changes): the value (else
	/// the label) is the text, and a label next to a value is `aria-label`.
	Text,
	/// Widget or container: the label (else the value) is `aria-label`.
	Named,
	/// Generic container that becomes a `group` when labeled.
	Pane,
	/// Never named: the window (whose label names the canvas) and the
	/// generic containers assistive technologies skip.
	Silent,
	/// Text field: the label is `aria-label`, the value its text.
	Field,
	/// Range widget: the label is `aria-label`, the value `aria-valuetext`,
	/// the numbers `aria-valuenow`/`-valuemin`/`-valuemax`.
	Range,
}

/// ARIA role (`None`: a generic `<div>`) and naming of an AccessKit role.
const fn aria_role(role: Role) -> (Option<&'static str>, Kind) {
	use Kind::*;
	let (aria, kind) = match role {
		Role::Button | Role::DefaultButton | Role::DisclosureTriangle | Role::ColorWell => {
			("button", Named)
		},
		Role::Link
		| Role::DocBackLink
		| Role::DocBiblioRef
		| Role::DocGlossRef
		| Role::DocNoteRef => ("link", Named),
		Role::CheckBox => ("checkbox", Named),
		Role::Switch => ("switch", Named),
		Role::RadioButton => ("radio", Named),
		Role::RadioGroup => ("radiogroup", Named),
		Role::Tab => ("tab", Named),
		Role::TabList => ("tablist", Named),
		Role::TabPanel => ("tabpanel", Named),
		Role::Menu => ("menu", Named),
		Role::MenuBar => ("menubar", Named),
		Role::MenuItem => ("menuitem", Named),
		Role::MenuItemCheckBox => ("menuitemcheckbox", Named),
		Role::MenuItemRadio => ("menuitemradio", Named),
		Role::ListBox | Role::MenuListPopup => ("listbox", Named),
		Role::ListBoxOption | Role::MenuListOption => ("option", Named),
		Role::ComboBox | Role::EditableComboBox => ("combobox", Field),
		Role::Dialog => ("dialog", Named),
		Role::AlertDialog => ("alertdialog", Named),
		Role::Alert => ("alert", Text),
		Role::Status => ("status", Text),
		Role::Log => ("log", Text),
		Role::Marquee => ("marquee", Text),
		Role::Timer => ("timer", Text),
		Role::Heading => ("heading", Text),
		Role::List => ("list", Named),
		Role::ListItem => ("listitem", Text),
		Role::Table => ("table", Named),
		Role::Grid | Role::ListGrid => ("grid", Named),
		Role::TreeGrid => ("treegrid", Named),
		Role::RowGroup => ("rowgroup", Named),
		Role::Row => ("row", Named),
		Role::Cell => ("cell", Text),
		Role::GridCell => ("gridcell", Text),
		Role::ColumnHeader => ("columnheader", Text),
		Role::RowHeader => ("rowheader", Text),
		Role::Caption => ("caption", Plain),
		Role::Image | Role::Canvas | Role::SvgRoot | Role::GraphicsSymbol => ("img", Named),
		Role::GraphicsDocument | Role::GraphicsObject | Role::Group | Role::Details => {
			("group", Named)
		},
		Role::TextInput
		| Role::MultilineTextInput
		| Role::Terminal
		| Role::EmailInput
		| Role::PasswordInput
		| Role::PhoneNumberInput
		| Role::UrlInput
		| Role::DateInput
		| Role::DateTimeInput
		| Role::WeekInput
		| Role::MonthInput
		| Role::TimeInput => ("textbox", Field),
		Role::SearchInput => ("searchbox", Field),
		Role::Slider => ("slider", Range),
		Role::ProgressIndicator => ("progressbar", Range),
		Role::ScrollBar => ("scrollbar", Range),
		Role::SpinButton | Role::NumberInput => ("spinbutton", Range),
		Role::Meter => ("meter", Range),
		Role::Splitter => ("separator", Range),
		Role::Region | Role::Section => ("region", Named),
		Role::Banner | Role::Header => ("banner", Named),
		Role::Complementary => ("complementary", Named),
		Role::ContentInfo | Role::Footer => ("contentinfo", Named),
		Role::Main => ("main", Named),
		Role::Navigation => ("navigation", Named),
		Role::Search => ("search", Named),
		Role::Form => ("form", Named),
		Role::Tree => ("tree", Named),
		Role::TreeItem => ("treeitem", Named),
		Role::Toolbar => ("toolbar", Named),
		Role::Tooltip => ("tooltip", Text),
		Role::Document | Role::RootWebArea => ("document", Named),
		Role::Article => ("article", Named),
		Role::Application => ("application", Named),
		Role::Feed => ("feed", Named),
		Role::Figure => ("figure", Named),
		Role::Math => ("math", Named),
		Role::Comment => ("comment", Named),
		Role::Suggestion => ("suggestion", Named),
		Role::Note => ("note", Text),
		Role::Term => ("term", Text),
		Role::Definition => ("definition", Text),
		Role::Paragraph => ("paragraph", Plain),
		Role::Blockquote => ("blockquote", Plain),
		Role::Code => ("code", Plain),
		Role::Emphasis => ("emphasis", Plain),
		Role::Strong => ("strong", Plain),
		Role::Mark => ("mark", Plain),
		Role::Time => ("time", Plain),
		Role::ContentDeletion => ("deletion", Plain),
		Role::ContentInsertion => ("insertion", Plain),
		Role::Pane | Role::ScrollView => return (None, Pane),
		Role::Window | Role::GenericContainer => return (None, Silent),
		_ => return (None, Plain),
	};
	(Some(aria), kind)
}

/// A mirror element's ARIA attributes (`role` first) and text content.
#[derive(Debug, Default, PartialEq)]
struct Semantics {
	/// Attribute names and values.
	attributes: Vec<(&'static str, String)>,
	/// Text content.
	text:       Option<String>,
}

impl Semantics {
	/// Adds attribute `name`.
	fn set(&mut self, name: &'static str, value: impl Into<String>) {
		self.attributes.push((name, value.into()));
	}

	/// Adds boolean attribute `name` when `on`.
	fn flag(&mut self, name: &'static str, on: bool) {
		if on {
			self.set(name, "true");
		}
	}

	/// Adds `name` for a relation to `ids` (element ids, space-separated).
	fn relation(&mut self, name: &'static str, ids: &[NodeId], prefix: &str) {
		if ids.is_empty() {
			return;
		}
		let value = ids
			.iter()
			.map(|id| format!("{prefix}{}", id.0))
			.collect::<Vec<_>>()
			.join(" ");
		self.set(name, value);
	}
}

/// Maps `node` to its mirror element. `set_size` is the item count its
/// `aria-setsize` reports; `prefix` turns node ids into element ids.
fn semantics(node: &Node, set_size: Option<usize>, prefix: &str) -> Semantics {
	let mut out = Semantics::default();
	let (role, kind) = aria_role(node.role());
	let label = node.label().or_else(|| node.tooltip());
	let value = node.value();
	let role = match role {
		None if kind == Kind::Pane && label.is_some() => Some("group"),
		role => role,
	};
	if let Some(role) = role {
		out.set("role", role);
	}
	match kind {
		Kind::Plain => {
			out.text = match (label, value) {
				(Some(label), Some(value)) => Some(format!("{label} {value}")),
				(label, value) => value.or(label).map(str::to_owned),
			};
		},
		Kind::Text => match (label, value) {
			(Some(label), Some(value)) => {
				out.set("aria-label", label);
				out.text = Some(value.to_owned());
			},
			(label, value) => out.text = value.or(label).map(str::to_owned),
		},
		Kind::Named | Kind::Pane => {
			if role.is_some()
				&& let Some(name) = label.or(value)
			{
				out.set("aria-label", name);
			}
		},
		Kind::Silent => {},
		Kind::Field => {
			if let Some(label) = label {
				out.set("aria-label", label);
			}
			out.text = value.map(|value| {
				if node.role() == Role::PasswordInput {
					"•".repeat(value.chars().count())
				} else {
					value.to_owned()
				}
			});
		},
		Kind::Range => {
			if let Some(label) = label {
				out.set("aria-label", label);
			}
			if let Some(value) = value {
				out.set("aria-valuetext", value);
			}
			for (name, number) in [
				("aria-valuenow", node.numeric_value()),
				("aria-valuemin", node.min_numeric_value()),
				("aria-valuemax", node.max_numeric_value()),
			] {
				if let Some(number) = number {
					out.set(name, number.to_string());
				}
			}
		},
	}
	if role.is_some() {
		// A tooltip that lost to the label still describes the node.
		let description = node
			.description()
			.or_else(|| node.label().and_then(|_| node.tooltip()));
		if let Some(description) = description {
			out.set("aria-description", description);
		}
		if let Some(text) = node.role_description() {
			out.set("aria-roledescription", text);
		}
	}
	out.relation("aria-labelledby", node.labelled_by(), prefix);
	out.relation("aria-describedby", node.described_by(), prefix);
	out.relation("aria-controls", node.controls(), prefix);
	out.relation("aria-details", node.details(), prefix);
	if let Some(id) = node.active_descendant() {
		out.relation("aria-activedescendant", &[id], prefix);
	}
	if let Some(id) = node.error_message() {
		out.relation("aria-errormessage", &[id], prefix);
	}
	out.flag("aria-hidden", node.is_hidden());
	out.flag("aria-disabled", node.is_disabled());
	out.flag("aria-readonly", node.is_read_only());
	out.flag("aria-required", node.is_required());
	out.flag("aria-multiselectable", node.is_multiselectable());
	out.flag("aria-busy", node.is_busy());
	out.flag("aria-modal", node.is_modal());
	out.flag("aria-multiline", matches!(node.role(), Role::MultilineTextInput | Role::Terminal));
	if let Some(role) = role
		&& let Some(toggled) = node.toggled()
	{
		let name = if role == "button" {
			"aria-pressed"
		} else {
			"aria-checked"
		};
		out.set(name, match toggled {
			Toggled::False => "false",
			Toggled::True => "true",
			Toggled::Mixed => "mixed",
		});
	}
	if let Some(expanded) = node.is_expanded() {
		out.set("aria-expanded", if expanded { "true" } else { "false" });
	}
	if let Some(selected) = node.is_selected() {
		out.set("aria-selected", if selected { "true" } else { "false" });
	}
	if let Some(current) = node.aria_current() {
		out.set("aria-current", match current {
			AriaCurrent::False => "false",
			AriaCurrent::True => "true",
			AriaCurrent::Page => "page",
			AriaCurrent::Step => "step",
			AriaCurrent::Location => "location",
			AriaCurrent::Date => "date",
			AriaCurrent::Time => "time",
		});
	}
	if let Some(popup) = node.has_popup() {
		out.set("aria-haspopup", match popup {
			HasPopup::Menu => "menu",
			HasPopup::Listbox => "listbox",
			HasPopup::Tree => "tree",
			HasPopup::Grid => "grid",
			HasPopup::Dialog => "dialog",
		});
	}
	if let Some(invalid) = node.invalid() {
		out.set("aria-invalid", match invalid {
			Invalid::True => "true",
			Invalid::Grammar => "grammar",
			Invalid::Spelling => "spelling",
		});
	}
	if let Some(live) = node.live() {
		out.set("aria-live", match live {
			Live::Off => "off",
			Live::Polite => "polite",
			Live::Assertive => "assertive",
		});
	}
	out.flag("aria-atomic", node.is_live_atomic());
	if let Some(orientation) = node.orientation() {
		out.set("aria-orientation", match orientation {
			Orientation::Horizontal => "horizontal",
			Orientation::Vertical => "vertical",
		});
	}
	if let Some(sort) = node.sort_direction() {
		out.set("aria-sort", match sort {
			SortDirection::Ascending => "ascending",
			SortDirection::Descending => "descending",
			SortDirection::Other => "other",
		});
	}
	if let Some(complete) = node.auto_complete() {
		out.set("aria-autocomplete", match complete {
			AutoComplete::Inline => "inline",
			AutoComplete::List => "list",
			AutoComplete::Both => "both",
		});
	}
	// AccessKit's levels, positions and indices are zero-based, ARIA's
	// one-based.
	let one_based = [
		("aria-level", node.level()),
		("aria-posinset", node.position_in_set()),
		("aria-rowindex", node.row_index()),
		("aria-colindex", node.column_index()),
	];
	for (name, index) in one_based {
		if let Some(index) = index {
			out.set(name, (index + 1).to_string());
		}
	}
	let counts = [
		("aria-setsize", set_size),
		("aria-rowcount", node.row_count()),
		("aria-colcount", node.column_count()),
		("aria-rowspan", node.row_span()),
		("aria-colspan", node.column_span()),
	];
	for (name, count) in counts {
		if let Some(count) = count {
			out.set(name, count.to_string());
		}
	}
	let strings = [
		("aria-rowindextext", node.row_index_text()),
		("aria-colindextext", node.column_index_text()),
		("aria-keyshortcuts", node.keyboard_shortcut()),
		("aria-placeholder", node.placeholder()),
		("aria-braillelabel", node.braille_label()),
		("aria-brailleroledescription", node.braille_role_description()),
		("lang", node.language()),
	];
	for (name, text) in strings {
		if let Some(text) = text {
			out.set(name, text);
		}
	}
	match node.text_direction() {
		Some(TextDirection::LeftToRight) => out.set("dir", "ltr"),
		Some(TextDirection::RightToLeft) => out.set("dir", "rtl"),
		_ => {},
	}
	if node.supports_action(Action::Focus) {
		out.set("tabindex", "-1");
	}
	out
}

#[cfg(test)]
mod web_tests {
	use std::rc::Rc;

	use accesskit::TreeInfo;
	use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

	use super::*;

	wasm_bindgen_test_configure!(run_in_browser);

	/// A node of `role` with `children`.
	fn node(role: Role, children: &[u64]) -> Node {
		let mut node = Node::new(role);
		node.set_children(children.iter().copied().map(NodeId).collect::<Vec<_>>());
		node
	}

	/// Sends `nodes` to `shared`'s mirror; `root` names the root of a first
	/// tree.
	fn send(shared: &Shared, root: Option<u64>, nodes: Vec<(u64, Node)>) {
		shared.a11y.update(shared, TreeUpdate {
			nodes:   nodes
				.into_iter()
				.map(|(id, node)| (NodeId(id), node))
				.collect(),
			tree:    root.map(|root| TreeInfo::new(NodeId(root))),
			tree_id: TreeId::ROOT,
			focus:   NodeId(1),
		});
	}

	/// The mirror's elements in document order, as `(parent, node)` ids
	/// (the container is parent 0).
	fn elements(shared: &Shared) -> Vec<(u64, u64)> {
		fn walk(prefix: &str, parent: u64, element: &Element, out: &mut Vec<(u64, u64)>) {
			let mut next = element.first_element_child();
			while let Some(child) = next {
				let id = child
					.id()
					.strip_prefix(prefix)
					.and_then(|id| id.parse().ok())
					.expect("node id");
				out.push((parent, id));
				walk(prefix, id, &child, out);
				next = child.next_element_sibling();
			}
		}
		let mut out = Vec::new();
		walk(&shared.a11y.prefix, 0, &shared.a11y.root, &mut out);
		out
	}

	/// A mirror whose wrappers 3 and 6 left while the dialog they were in
	/// adopted 4 and 7 from them, as a sheet page that slid in leaves its
	/// content to the sheet.
	fn unwrapped() -> Rc<Shared> {
		let canvas = web_sys::window()
			.and_then(|window| window.document())
			.expect("a page")
			.create_element("canvas")
			.expect("canvas is a valid element name")
			.unchecked_into();
		let shared = Shared::new(canvas);
		send(&shared, Some(1), vec![
			(1, node(Role::Window, &[2])),
			(2, node(Role::Dialog, &[3])),
			(3, node(Role::GenericContainer, &[4, 6])),
			(4, node(Role::Group, &[5])),
			(5, node(Role::Button, &[])),
			(6, node(Role::GenericContainer, &[7, 8])),
			(7, node(Role::Button, &[])),
			(8, node(Role::Label, &[])),
		]);
		send(&shared, None, vec![(2, node(Role::Dialog, &[4, 7]))]);
		assert_eq!(elements(&shared), [(0, 1), (1, 2), (2, 4), (4, 5), (2, 7)]);
		shared
	}

	#[wasm_bindgen_test]
	fn adopted_content_leaves_with_its_new_parent() {
		let shared = unwrapped();
		send(&shared, None, vec![(2, node(Role::Dialog, &[]))]);
		assert_eq!(elements(&shared), [(0, 1), (1, 2)]);
	}

	#[wasm_bindgen_test]
	fn adopted_content_still_takes_updates() {
		let shared = unwrapped();
		send(&shared, None, vec![(4, node(Role::Group, &[5, 9])), (9, node(Role::Button, &[]))]);
		assert_eq!(elements(&shared), [(0, 1), (1, 2), (2, 4), (4, 5), (4, 9), (2, 7)]);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The value of attribute `name`.
	fn attribute<'a>(semantics: &'a Semantics, name: &str) -> Option<&'a str> {
		semantics
			.attributes
			.iter()
			.find(|(attribute, _)| *attribute == name)
			.map(|(_, value)| value.as_str())
	}

	#[test]
	fn button_is_named_by_label_and_focusable() {
		let mut node = Node::new(Role::Button);
		node.set_label("Save");
		node.add_action(Action::Focus);
		node.add_action(Action::Click);
		let semantics = semantics(&node, None, "p-");
		assert_eq!(semantics.attributes[0], ("role", "button".to_owned()));
		assert_eq!(attribute(&semantics, "aria-label"), Some("Save"));
		assert_eq!(attribute(&semantics, "tabindex"), Some("-1"));
		assert_eq!(semantics.text, None);
	}

	#[test]
	fn toggled_is_pressed_on_buttons_and_checked_elsewhere() {
		let mut button = Node::new(Role::Button);
		button.set_toggled(Toggled::True);
		let semantics_of_button = semantics(&button, None, "");
		assert_eq!(attribute(&semantics_of_button, "aria-pressed"), Some("true"));
		assert_eq!(attribute(&semantics_of_button, "aria-checked"), None);
		let mut checkbox = Node::new(Role::CheckBox);
		checkbox.set_toggled(Toggled::Mixed);
		assert_eq!(attribute(&semantics(&checkbox, None, ""), "aria-checked"), Some("mixed"));
	}

	#[test]
	fn static_text_and_live_regions_carry_their_text_as_content() {
		let mut label = Node::new(Role::Label);
		label.set_value("Saved");
		let text = semantics(&label, None, "");
		assert_eq!(text.attributes, Vec::new());
		assert_eq!(text.text.as_deref(), Some("Saved"));
		let mut status = Node::new(Role::Status);
		status.set_label("Sync");
		status.set_value("Up to date");
		status.set_live(Live::Polite);
		let status = semantics(&status, None, "");
		assert_eq!(attribute(&status, "aria-label"), Some("Sync"));
		assert_eq!(attribute(&status, "aria-live"), Some("polite"));
		assert_eq!(status.text.as_deref(), Some("Up to date"));
	}

	#[test]
	fn zero_based_levels_and_positions_become_one_based() {
		let mut heading = Node::new(Role::Heading);
		heading.set_level(0);
		heading.set_label("Title");
		let heading = semantics(&heading, None, "");
		assert_eq!(attribute(&heading, "aria-level"), Some("1"));
		assert_eq!(heading.text.as_deref(), Some("Title"));
		let mut option = Node::new(Role::ListBoxOption);
		option.set_position_in_set(2);
		let option = semantics(&option, Some(5), "");
		assert_eq!(attribute(&option, "aria-posinset"), Some("3"));
		assert_eq!(attribute(&option, "aria-setsize"), Some("5"));
	}

	#[test]
	fn fields_expose_the_value_as_text_and_mask_passwords() {
		let mut field = Node::new(Role::MultilineTextInput);
		field.set_label("Message");
		field.set_value("hi");
		let field = semantics(&field, None, "");
		assert_eq!(attribute(&field, "role"), Some("textbox"));
		assert_eq!(attribute(&field, "aria-multiline"), Some("true"));
		assert_eq!(field.text.as_deref(), Some("hi"));
		let mut password = Node::new(Role::PasswordInput);
		password.set_value("sécret");
		assert_eq!(semantics(&password, None, "").text.as_deref(), Some("••••••"));
	}

	#[test]
	fn ranges_expose_numbers_and_value_text() {
		let mut slider = Node::new(Role::Slider);
		slider.set_numeric_value(0.5);
		slider.set_min_numeric_value(0.0);
		slider.set_max_numeric_value(1.0);
		slider.set_value("50%");
		let slider = semantics(&slider, None, "");
		assert_eq!(attribute(&slider, "aria-valuenow"), Some("0.5"));
		assert_eq!(attribute(&slider, "aria-valuemin"), Some("0"));
		assert_eq!(attribute(&slider, "aria-valuemax"), Some("1"));
		assert_eq!(attribute(&slider, "aria-valuetext"), Some("50%"));
		assert_eq!(slider.text, None);
	}

	#[test]
	fn relations_point_at_prefixed_element_ids() {
		let mut combo = Node::new(Role::ComboBox);
		combo.set_controls(vec![NodeId(7)]);
		combo.set_active_descendant(NodeId(9));
		combo.set_expanded(true);
		combo.set_has_popup(HasPopup::Listbox);
		let combo = semantics(&combo, None, "m1-");
		assert_eq!(attribute(&combo, "aria-controls"), Some("m1-7"));
		assert_eq!(attribute(&combo, "aria-activedescendant"), Some("m1-9"));
		assert_eq!(attribute(&combo, "aria-expanded"), Some("true"));
		assert_eq!(attribute(&combo, "aria-haspopup"), Some("listbox"));
	}

	#[test]
	fn generic_containers_are_never_named_and_panes_group_when_labeled() {
		let mut window = Node::new(Role::Window);
		window.set_label("App");
		assert_eq!(semantics(&window, None, ""), Semantics::default());
		let mut pane = Node::new(Role::Pane);
		pane.set_label("Sidebar");
		let pane = semantics(&pane, None, "");
		assert_eq!(attribute(&pane, "role"), Some("group"));
		assert_eq!(attribute(&pane, "aria-label"), Some("Sidebar"));
		assert_eq!(semantics(&Node::new(Role::Pane), None, ""), Semantics::default());
	}
}

//! Sidebar navigation: collapsible groups (`.nav-group`) and rows
//! (`.nav-row`), the kit's "list" sidebar shape. Both are retained
//! components: the DOM is theirs, a host patches it through the handle or
//! [`stencil_ui::Document::patch_component`], and what the user does leaves
//! the root as a typed action.

use std::convert::Infallible;

use stencil_icons::{AnyIcon, IconHandle, IconSet};
use stencil_ui::{Document, EventKind, Handle, NodeId, RetainedComponent, Sheet, Tag, sheet};

/// A group action button in the head (`span.act`): icon, `aria-label`, `title`.
type Action = (AnyIcon, String, String);

/// The navigation components' sheet: the group's head, count, action and
/// items, and a row's icon, label and meta as `::part()` points. The
/// `.nav-group`/`.nav-row` skins stay in `base.css` for every caller of the
/// classes.
pub const NAV_SHEET: Sheet = sheet!("kit-nav.css", "../../styles/nav.css");

/// What a retained [`NavGroup`] emits from its root ([`Document::emit`]) for
/// its host: the user collapsed or expanded it, or clicked its head action.
///
/// Owners receive it in the document ([`Document::receive_action`]) or at the
/// application edge ([`stencil_ui::Document::on_action`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavGroupAction {
	/// The head's action button was clicked.
	Action,
	/// The head was clicked; the group is now collapsed (`true`) or expanded
	/// (`false`), its state already applied to the DOM.
	Toggle(bool),
}

/// A collapsible sidebar group: head (label, chevron, count, optional action)
/// over `div.nav-items > div` (base.css). The page CSS animates collapse via
/// `grid-template-rows` 0fr/1fr.
///
/// The head's `aria-expanded` follows the collapse; a click on the head folds
/// or unfolds the group and emits [`NavGroupAction::Toggle`], the head's
/// action button emits [`NavGroupAction::Action`]. Mount it with
/// [`NavGroup::mount`].
pub struct NavGroup {
	/// Group key: the root gets class `g-<key>`.
	key:    String,
	/// Leading head icon.
	icon:   Option<AnyIcon>,
	/// Head label.
	label:  String,
	/// Optional head action.
	action: Option<Action>,
}

impl Default for NavGroup {
	fn default() -> Self {
		Self { key: String::new(), icon: None, label: String::new(), action: None }
	}
}

impl NavGroup {
	/// Sets the group key (`g-<key>` class).
	#[must_use]
	pub fn key(mut self, key: &str) -> Self {
		key.clone_into(&mut self.key);
		self
	}

	/// Sets the head's leading icon.
	#[must_use]
	pub fn icon(mut self, icon: impl IconSet) -> Self {
		self.icon = Some(icon.any());
		self
	}

	/// Sets the head label.
	#[must_use]
	pub fn label(mut self, label: &str) -> Self {
		label.clone_into(&mut self.label);
		self
	}

	/// Adds a head action button: icon, `aria-label`, `title`.
	#[must_use]
	pub fn action(mut self, action: (impl IconSet, &str, &str)) -> Self {
		self.action = Some((action.0.any(), action.1.to_owned(), action.2.to_owned()));
		self
	}

	/// Mounts the group under `parent` and returns its handle.
	pub fn mount(self, doc: &mut Document, parent: NodeId) -> NavGroupHandle {
		let root = doc.mount_component::<Self>(parent, self);
		*doc
			.component_state::<Self>(root)
			.expect("a just-mounted group has state")
	}
}

/// A mounted [`NavGroup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavGroupHandle {
	/// The `div.nav-group`.
	pub root:  NodeId,
	/// The `button.nav-head`.
	pub head:  NodeId,
	/// The head's label `span`.
	pub label: NodeId,
	/// The inner `div` rows go into.
	pub items: NodeId,
	/// The `span.n` count.
	pub count: NodeId,
	icon:      Option<NodeId>,
	action:    Option<(NodeId, NodeId)>,
}

impl NavGroupHandle {
	fn sync_icon(&mut self, doc: &mut Document, icon: Option<AnyIcon>) {
		sync_icon(doc, &mut self.icon, icon, self.head, self.label);
	}

	fn sync_action(&mut self, doc: &mut Document, action: Option<Action>) {
		let Some((icon, aria, title)) = action else {
			if let Some((button, _)) = self.action.take() {
				doc.remove(button);
			}
			return;
		};
		let (root, head) = (self.root, self.head);
		let (button, svg) = *self.action.get_or_insert_with(|| {
			let button = doc.create(Tag::Span);
			doc.add_class(button, "act");
			doc.set_attr(button, "role", "button");
			doc.set_attr(button, "part", "action");
			doc.append(head, button);
			doc.on_event(button, EventKind::Click, move |doc, ev| {
				ev.stop();
				doc.emit(root, NavGroupAction::Action);
			});
			(button, super::decorative_icon(doc, icon, button))
		});
		doc.patch_attr(button, "aria-label", aria);
		doc.patch_attr(button, "title", title);
		let glyph = IconHandle { root: svg };
		if glyph.current(doc) != Some(icon) {
			glyph.show(doc, icon);
		}
	}

	/// Sets the head count.
	pub fn set_count(self, doc: &mut Document, n: usize) {
		let text = n.to_string();
		if doc.text_content(self.count) != text {
			doc.set_text(self.count, &text);
		}
	}

	/// Collapses or expands the group.
	pub fn set_collapsed(self, doc: &mut Document, collapsed: bool) {
		set_collapsed(doc, self.root, self.head, collapsed);
	}

	/// Whether the group is collapsed.
	pub fn collapsed(self, doc: &Document) -> bool {
		doc.has_class(self.root, "collapsed")
	}
}

impl Handle for NavGroupHandle {
	fn root(&self) -> NodeId {
		self.root
	}

	fn slot(&self) -> NodeId {
		self.items
	}
}

impl RetainedComponent for NavGroup {
	type Action = NavGroupAction;
	type Props<'a> = Self;
	type State = NavGroupHandle;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("navgroup", &NAV_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, NavGroupHandle) {
		let root = doc.create(Tag::Div);
		doc.add_class(root, "nav-group");
		if !props.key.is_empty() {
			doc.add_class(root, &format!("g-{}", props.key));
		}
		let head = doc.create(Tag::Button);
		doc.add_class(head, "nav-head");
		doc.set_attr(head, "aria-expanded", "true");
		doc.set_attr(head, "part", "head");
		doc.append(root, head);
		let label = doc.create(Tag::Span);
		doc.add_class(label, "lbl");
		doc.set_attr(label, "part", "label");
		doc.append_text(label, &props.label);
		doc.append(head, label);
		let count = doc.create(Tag::Span);
		doc.add_class(count, "n");
		doc.set_attr(count, "part", "count");
		doc.append(head, count);
		let chev = super::decorative_glyph(doc, |g| g.chev, head);
		doc.add_class(chev, "chev");
		doc.insert_before(head, chev, Some(count));
		let items_wrap = doc.create(Tag::Div);
		doc.add_class(items_wrap, "nav-items");
		doc.set_attr(items_wrap, "part", "items");
		doc.append(root, items_wrap);
		let items = doc.create(Tag::Div);
		doc.append(items_wrap, items);
		doc.append(parent, root);
		doc.on_event(head, EventKind::Click, move |doc, _| {
			let collapsed = !doc.has_class(root, "collapsed");
			set_collapsed(doc, root, head, collapsed);
			doc.emit(root, NavGroupAction::Toggle(collapsed));
		});
		let mut handle = NavGroupHandle { root, head, label, items, count, icon: None, action: None };
		handle.sync_icon(doc, props.icon);
		handle.sync_action(doc, props.action);
		(root, handle)
	}

	fn patch(doc: &mut Document, _root: NodeId, state: &mut NavGroupHandle, props: Self) {
		state.sync_icon(doc, props.icon);
		state.sync_action(doc, props.action);
		if doc.text_content(state.label) != props.label {
			doc.set_text(state.label, &props.label);
		}
	}
}

/// Shows `icon` as the decorative glyph `slot` of `parent`, before its
/// `label`; `None` removes it.
fn sync_icon(
	doc: &mut Document,
	slot: &mut Option<NodeId>,
	icon: Option<AnyIcon>,
	parent: NodeId,
	label: NodeId,
) {
	match (icon, *slot) {
		(Some(icon), Some(root)) => {
			let handle = IconHandle { root };
			if handle.current(doc) != Some(icon) {
				handle.show(doc, icon);
			}
		},
		(Some(icon), None) => {
			let svg = super::decorative_icon(doc, icon, parent);
			doc.set_attr(svg, "part", "icon");
			doc.insert_before(parent, svg, Some(label));
			*slot = Some(svg);
		},
		(None, Some(node)) => {
			doc.remove(node);
			*slot = None;
		},
		(None, None) => {},
	}
}

/// Collapses or expands the group `root`: `.collapsed` on it, `aria-expanded`
/// on its `head`.
fn set_collapsed(doc: &mut Document, root: NodeId, head: NodeId, collapsed: bool) {
	doc.toggle_class(root, "collapsed", collapsed);
	doc.set_attr(head, "aria-expanded", if collapsed { "false" } else { "true" });
}

/// A sidebar row: `<button class="nav-row"><svg class="ico"
/// aria-hidden="true"/><span class="lbl"/><span class="meta"/></button>`
/// (base.css); the active row (`.on`) is `aria-current="page"`.
///
/// The kit's list shape has no action of its own: a click is the caller's
/// DOM event (`on:click` markup or [`stencil_ui::Document::on`]), which is why
/// the row emits nothing. Mount it with [`NavRow::mount`].
pub struct NavRow {
	/// `data-id` (empty: none).
	id:    String,
	/// Leading icon.
	icon:  Option<AnyIcon>,
	/// Label text.
	label: String,
	/// Trailing meta text.
	meta:  String,
}

impl Default for NavRow {
	fn default() -> Self {
		Self { id: String::new(), icon: None, label: String::new(), meta: String::new() }
	}
}

impl NavRow {
	/// Sets `data-id`.
	#[must_use]
	pub fn id(mut self, id: &str) -> Self {
		id.clone_into(&mut self.id);
		self
	}

	/// Sets the leading icon.
	#[must_use]
	pub fn icon(mut self, icon: impl IconSet) -> Self {
		self.icon = Some(icon.any());
		self
	}

	/// Sets the label.
	#[must_use]
	pub fn label(mut self, label: &str) -> Self {
		label.clone_into(&mut self.label);
		self
	}

	/// Sets the trailing meta.
	#[must_use]
	pub fn meta(mut self, meta: &str) -> Self {
		meta.clone_into(&mut self.meta);
		self
	}

	/// Mounts the row under `parent` and returns its handle.
	pub fn mount(self, doc: &mut Document, parent: NodeId) -> NavRowHandle {
		let root = doc.mount_component::<Self>(parent, self);
		*doc
			.component_state::<Self>(root)
			.expect("a just-mounted row has state")
	}
}

/// A mounted [`NavRow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavRowHandle {
	/// The `button.nav-row`.
	pub root:  NodeId,
	/// The `span.lbl`.
	pub label: NodeId,
	/// The `span.meta`.
	pub meta:  NodeId,
	icon:      Option<NodeId>,
}

impl NavRowHandle {
	fn sync_icon(&mut self, doc: &mut Document, icon: Option<AnyIcon>) {
		sync_icon(doc, &mut self.icon, icon, self.root, self.label);
	}

	/// Marks the row active (`.on`, `aria-current="page"`).
	pub fn set_on(self, doc: &mut Document, on: bool) {
		doc.toggle_class(self.root, "on", on);
		if on {
			doc.set_attr(self.root, "aria-current", "page");
		} else {
			doc.remove_attr(self.root, "aria-current");
		}
	}

	/// Replaces the label.
	pub fn set_label(self, doc: &mut Document, label: &str) {
		if doc.text_content(self.label) != label {
			doc.set_text(self.label, label);
		}
	}

	/// Replaces the meta with plain text.
	pub fn set_meta_text(self, doc: &mut Document, text: &str) {
		doc.set_text(self.meta, text);
	}

	/// Toggles the status layout of the meta (`.meta.status`).
	pub fn set_meta_status(self, doc: &mut Document, status: bool) {
		doc.toggle_class(self.meta, "status", status);
	}

	/// Plays the arrival animation (`.arrive`).
	pub fn arrive(self, doc: &mut Document) {
		doc.add_class(self.root, "arrive");
	}

	/// Restarts the bump animation (`.bump`), like `void offsetWidth`.
	pub fn bump(self, doc: &mut Document) {
		doc.remove_class(self.root, "bump");
		let root = self.root;
		doc.after_layout(root, move |doc| {
			if doc.contains(root) {
				doc.add_class(root, "bump");
			}
		});
	}
}

impl Handle for NavRowHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl RetainedComponent for NavRow {
	type Action = Infallible;
	type Props<'a> = Self;
	type State = NavRowHandle;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("navrow", &NAV_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, NavRowHandle) {
		let root = doc.create(Tag::Button);
		doc.add_class(root, "nav-row");
		doc.set_attr(root, "part", "row");
		if !props.id.is_empty() {
			doc.set_attr(root, "data-id", props.id.clone());
		}
		let label = doc.create(Tag::Span);
		doc.add_class(label, "lbl");
		doc.set_attr(label, "part", "label");
		doc.append_text(label, &props.label);
		doc.append(root, label);
		let meta = doc.create(Tag::Span);
		doc.add_class(meta, "meta");
		doc.set_attr(meta, "part", "meta");
		doc.append_text(meta, &props.meta);
		doc.append(root, meta);
		doc.append(parent, root);
		let mut handle = NavRowHandle { root, label, meta, icon: None };
		handle.sync_icon(doc, props.icon);
		(root, handle)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut NavRowHandle, props: Self) {
		state.sync_icon(doc, props.icon);
		state.set_label(doc, &props.label);
		state.set_meta_text(doc, &props.meta);
		if props.id.is_empty() {
			doc.remove_attr(root, "data-id");
		} else {
			doc.set_attr(root, "data-id", props.id.clone());
		}
	}
}

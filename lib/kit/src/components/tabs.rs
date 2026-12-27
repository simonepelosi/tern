//! Tab lists switch panels; use `Segmented` instead for a radio choice.

use std::marker::PhantomData;

use stencil_icons::{AnyIcon, IconSet};
use stencil_ui::{Document, EventKind, Handle, NodeId, RetainedComponent, Sheet, Tag, sheet};

/// The [`Tabs`] component sheet (`:host`/`::part`).
pub const TABS_SHEET: Sheet = sheet!("kit-tabs.css", "../../styles/tabs.css");

/// A tab's text and optional associated panel identifier.
#[derive(Clone)]
pub struct Tab {
	/// The stable selection value.
	pub value:      String,
	/// Its visible label (the fallback text; a host may render its own into
	/// the [`Tab::label_slot`] container instead).
	pub label:      String,
	/// The associated panel's DOM id.
	pub controls:   Option<String>,
	/// Optional decorative leading icon.
	pub icon:       Option<AnyIcon>,
	/// Optional trailing badge text.
	pub badge:      Option<String>,
	/// Whether this tab exposes a close button.
	pub close:      bool,
	/// Whether the label lives in its own element
	/// (`span.kit-tab-label[part=label]`) a host renders rich content into.
	pub label_slot: bool,
	/// Whether this tab is kept in the list but not choosable (`.dis`,
	/// `disabled`, `aria-disabled`); the roving keys skip it.
	pub disabled:   bool,
	/// Whether this entry is a group separator (`span.kit-tab-sep`,
	/// `role=separator`) instead of a tab, from [`Tab::separator`].
	pub separator:  bool,
	/// Whether this entry is a group heading (`div.kit-tab-head`,
	/// `role=presentation`) with a visible label, from [`Tab::heading`].
	pub heading:    bool,
}
impl Tab {
	/// Creates a labeled tab with a stable value.
	pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
		Self {
			value:      value.into(),
			label:      label.into(),
			controls:   None,
			icon:       None,
			badge:      None,
			close:      false,
			label_slot: false,
			disabled:   false,
			separator:  false,
			heading:    false,
		}
	}

	/// A group separator between tabs (`span.kit-tab-sep`, `role=separator`)
	/// instead of a tab; its value and label are unused.
	pub fn separator() -> Self {
		Self {
			value:      String::new(),
			label:      String::new(),
			controls:   None,
			icon:       None,
			badge:      None,
			close:      false,
			label_slot: false,
			disabled:   false,
			separator:  true,
			heading:    false,
		}
	}

	/// A group heading between tabs (`div.kit-tab-head`, `role=presentation`)
	/// instead of a tab; its label is the heading's text and its value is
	/// unused. The roving keys and selection skip it like a separator.
	pub fn heading(label: impl Into<String>) -> Self {
		Self {
			value:      String::new(),
			label:      label.into(),
			controls:   None,
			icon:       None,
			badge:      None,
			close:      false,
			label_slot: false,
			disabled:   false,
			separator:  true,
			heading:    true,
		}
	}

	/// Connects the tab to its panel.
	#[must_use]
	pub fn controls(mut self, id: impl Into<String>) -> Self {
		self.controls = Some(id.into());
		self
	}

	/// Adds a decorative leading icon.
	#[must_use]
	pub fn icon(mut self, icon: impl IconSet) -> Self {
		self.icon = Some(icon.any());
		self
	}

	/// Adds badge text after the label.
	#[must_use]
	pub fn badge(mut self, badge: impl Into<String>) -> Self {
		self.badge = Some(badge.into());
		self
	}

	/// Enables a separate close button.
	#[must_use]
	pub const fn closable(mut self) -> Self {
		self.close = true;
		self
	}

	/// Puts the label in its own element (`span.kit-tab-label[part=label]`)
	/// a host renders rich content into, keeping the icon, badge and close
	/// button as siblings instead of clearing the whole button.
	#[must_use]
	pub const fn label_slot(mut self) -> Self {
		self.label_slot = true;
		self
	}

	/// Keeps the tab in the list but not choosable (`.dis`, `disabled`,
	/// `aria-disabled`); the roving keys skip it.
	#[must_use]
	pub const fn disabled(mut self, disabled: bool) -> Self {
		self.disabled = disabled;
		self
	}
}

/// What a [`Tabs`] reports: a tab chosen or its close button activated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabsAction {
	/// The tab with this value was chosen.
	Select(String),
	/// The close button of the tab with this value was activated.
	Close(String),
}

/// A tab list with a selection callback and customizable CSS classes.
///
/// The retained list is [`Tabs`], whose [`TabsAction`] carries the chosen
/// or closed tab's value.
pub struct Tabs<A: 'static = ()> {
	items:     Vec<Tab>,
	selected:  String,
	label:     String,
	class:     String,
	tab_class: String,
	skin:      bool,
	vertical:  bool,
	_marker:   PhantomData<fn() -> A>,
}
impl<A: 'static> Default for Tabs<A> {
	fn default() -> Self {
		Self {
			items:     Vec::new(),
			selected:  String::new(),
			label:     String::new(),
			class:     String::new(),
			tab_class: String::new(),
			skin:      true,
			vertical:  false,
			_marker:   PhantomData,
		}
	}
}
impl<A: 'static> Tabs<A> {
	/// Sets the tabs in display order.
	#[must_use]
	pub fn tabs(mut self, tabs: Vec<Tab>) -> Self {
		self.items = tabs;
		self
	}

	/// Sets the selected value.
	#[must_use]
	pub fn selected(mut self, value: impl Into<String>) -> Self {
		self.selected = value.into();
		self
	}

	/// Names the tab list.
	#[must_use]
	pub fn label(mut self, value: impl Into<String>) -> Self {
		self.label = value.into();
		self
	}

	/// Adds application-specific strip classes (whitespace-separated).
	#[must_use]
	pub fn class(mut self, value: impl Into<String>) -> Self {
		self.class = value.into();
		self
	}

	/// Adds application-specific tab classes (whitespace-separated).
	#[must_use]
	pub fn tab_class(mut self, value: impl Into<String>) -> Self {
		self.tab_class = value.into();
		self
	}

	/// Drops the default `kit-tabs-underline` skin so a host owns the look
	/// (`class` still applies); the list keeps `kit-tabs`, `role=tablist` and
	/// its roving keys.
	#[must_use]
	pub const fn bare(mut self, bare: bool) -> Self {
		self.skin = !bare;
		self
	}

	/// Stacks the tabs (`aria-orientation="vertical"`, ↑↓ roving) for a rail
	/// or sidebar strip; `role=tab` and the tablist are unchanged.
	#[must_use]
	pub const fn vertical(mut self, vertical: bool) -> Self {
		self.vertical = vertical;
		self
	}
}

impl Tabs<()> {
	/// Turns an existing container into a tab list whose children are supplied
	/// by the host.
	pub fn attach(doc: &mut Document, root: NodeId, label: &str) {
		doc.add_class(root, "kit-tabs");
		doc.set_attr(root, "role", "tablist");
		if !label.is_empty() {
			doc.set_attr(root, "aria-label", label.to_owned());
		}
		crate::focus::roving(doc, root, crate::focus::Axis::Row);
	}

	/// Turns a host-built strip into a tab list with caller-controlled
	/// activation.
	pub fn attach_manual(doc: &mut Document, root: NodeId, label: &str) {
		doc.add_class(root, "kit-tabs");
		doc.set_attr(root, "role", "tablist");
		if !label.is_empty() {
			doc.set_attr(root, "aria-label", label.to_owned());
		}
		crate::focus::roving_manual(doc, root, crate::focus::Axis::Row);
	}
}

/// A tab list and its buttons, in the order supplied.
#[derive(Default)]
pub struct TabsHandle {
	/// The tab list element.
	pub root:   NodeId,
	/// The tab buttons.
	pub tabs:   Vec<NodeId>,
	/// Each tab's label node (the button's text, or its
	/// `span.kit-tab-label` container with [`Tab::label_slot`]).
	pub labels: Vec<NodeId>,
}
impl Handle for TabsHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}
impl TabsHandle {
	/// Selects a tab by its index, synchronizing its visual state and tab stop.
	pub fn set_selected(&self, doc: &mut Document, index: usize) {
		if let Some(&selected) = self.tabs.get(index) {
			select(doc, self.root, selected);
		}
	}
}

/// Marks `tab` chosen or not: its `.on` state and `aria-selected`.
fn mark(doc: &mut Document, tab: NodeId, on: bool) {
	doc.toggle_class(tab, "on", on);
	doc.set_attr(tab, "aria-selected", if on { "true" } else { "false" });
}

/// Marks `selected` chosen and every other tab not; a disabled tab is
/// never the Tab stop or chosen.
fn select(doc: &mut Document, root: NodeId, selected: NodeId) {
	let mut stack = doc.children(root).to_vec();
	while let Some(node) = stack.pop() {
		if doc
			.attr(node, "role")
			.and_then(|v| v.text())
			.is_some_and(|v| v == "tab")
		{
			let disabled = doc.attr(node, "disabled").is_some();
			let on = node == selected && !disabled;
			mark(doc, node, on);
			doc.set_attr(node, "tabindex", if on { "0" } else { "-1" });
		} else {
			stack.extend_from_slice(doc.children(node));
		}
	}
}

/// A tab owns its button even when it acquires or loses a close-button wrapper.
struct TabNodes {
	tab:      Tab,
	top:      NodeId,
	button:   Option<NodeId>,
	close:    Option<NodeId>,
	label:    NodeId,
	fallback: NodeId,
	icon:     Option<NodeId>,
	badge:    Option<(NodeId, NodeId)>,
}

impl TabNodes {
	fn matches(&self, tab: &Tab) -> bool {
		if tab.separator {
			self.tab.separator && self.tab.heading == tab.heading
		} else {
			!self.tab.separator && self.tab.value == tab.value
		}
	}

	fn mount(doc: &mut Document, root: NodeId, tab: Tab) -> Self {
		let (tag, class, part, role) = if tab.heading {
			(Tag::Div, "kit-tab-head", "heading", "presentation")
		} else if tab.separator {
			(Tag::Span, "kit-tab-sep", "separator", "separator")
		} else {
			(Tag::Button, "kit-tab", "tab", "tab")
		};
		let top = doc.create(tag);
		doc.add_class(top, class);
		doc.set_attr(top, "part", part);
		doc.set_attr(top, "role", role);
		doc.append(root, top);
		let button = (!tab.separator).then_some(top);
		if let Some(button) = button {
			doc.set_attr(button, "data-m", tab.value.clone());
			Tabs::bind(doc, root, button);
		} else if !tab.heading {
			doc.set_attr(top, "aria-hidden", "true");
		}
		let fallback = if tab.separator && !tab.heading {
			top
		} else {
			doc.append_text(top, &tab.label)
		};
		Self { tab, top, button, close: None, label: fallback, fallback, icon: None, badge: None }
	}

	fn sync(&mut self, doc: &mut Document, root: NodeId, selected: &str) {
		let tab = &self.tab;
		let Some(button) = self.button else {
			if tab.heading {
				doc.set_text(self.fallback, &tab.label);
			}
			return;
		};
		mark(doc, button, tab.value == selected && !tab.disabled);
		doc.toggle_class(button, "dis", tab.disabled);
		doc.patch_attr(button, "disabled", tab.disabled.then_some(""));
		doc.patch_attr(button, "aria-disabled", tab.disabled.then_some("true"));
		if tab.disabled {
			doc.set_attr(button, "tabindex", "-1");
		}
		doc.patch_attr(button, "aria-controls", tab.controls.as_deref());
		if tab.label_slot && self.label == self.fallback {
			let slot = doc.create(Tag::Span);
			doc.add_class(slot, "kit-tab-label");
			doc.set_attr(slot, "part", "label");
			doc.insert_before(button, slot, Some(self.label));
			doc.append(slot, self.fallback);
			self.label = slot;
		} else if !tab.label_slot && self.label != self.fallback {
			doc.remove(self.label);
			self.label = doc.append_text(button, &tab.label);
			self.fallback = self.label;
			if let Some((badge, _)) = self.badge {
				doc.insert_before(button, self.label, Some(badge));
			}
		}
		// A rich label may have replaced the fallback with a live editor, or
		// reused it as an empty text node before appending rich spans.
		if doc.contains(self.fallback)
			&& (!tab.label_slot || doc.children(self.label) == [self.fallback])
		{
			doc.set_text(self.fallback, &tab.label);
		}
		match (tab.icon, self.icon) {
			(Some(icon), Some(node)) => {
				let handle = stencil_icons::IconHandle { root: node };
				if handle.current(doc) != Some(icon) {
					handle.show(doc, icon);
				}
			},
			(Some(icon), None) => {
				let node = super::decorative_icon(doc, icon, button);
				doc.set_attr(node, "part", "icon");
				doc.insert_before(button, node, Some(self.label));
				self.icon = Some(node);
			},
			(None, Some(node)) => {
				doc.remove(node);
				self.icon = None;
			},
			(None, None) => {},
		}
		if let Some(text) = &tab.badge {
			let (_, badge) = *self.badge.get_or_insert_with(|| {
				let node = doc.create(Tag::Span);
				doc.add_class(node, "kit-tab-badge");
				doc.set_attr(node, "part", "badge");
				doc.append(button, node);
				(node, doc.append_text(node, ""))
			});
			doc.set_text(badge, text);
		} else if let Some((node, _)) = self.badge.take() {
			doc.remove(node);
		}
		if tab.close {
			let close = *self.close.get_or_insert_with(|| {
				let holder = doc.create(Tag::Span);
				doc.add_class(holder, "kit-tab-item");
				doc.insert_before(root, holder, Some(button));
				doc.lift(button);
				doc.append(holder, button);
				self.top = holder;
				let close = doc.create(Tag::Button);
				doc.add_class(close, "kit-tab-close");
				doc.set_attr(close, "part", "close");
				doc.append_text(close, "×");
				doc.append(holder, close);
				Tabs::bind_close(doc, close, &tab.value);
				close
			});
			doc.patch_attr(
				close,
				"aria-label",
				stencil_i18n::tr!("tabs.close", tab = tab.label.as_str()),
			);
		} else if self.close.take().is_some() {
			doc.lift(button);
			doc.insert_before(root, button, Some(self.top));
			doc.remove(self.top);
			self.top = button;
		}
	}
}

/// The entries of a mounted tab list in display order.
#[derive(Default)]
pub struct TabsState {
	items:     Vec<TabNodes>,
	tab_class: String,
}

struct TabsKeys;

impl Tabs<()> {
	fn sync(doc: &mut Document, root: NodeId, state: &mut TabsState, props: Tabs<()>) {
		doc.patch_attr(root, "aria-label", (!props.label.is_empty()).then_some(props.label));
		let props_len = props.items.len();
		for (index, tab) in props.items.into_iter().enumerate() {
			// The common case is a value or label patch with no moves.
			let old = state.items[index..]
				.iter()
				.position(|item| item.matches(&tab));
			if let Some(offset) = old {
				if offset != 0 {
					let item = state.items.remove(index + offset);
					doc.lift(item.top);
					doc.insert_before(root, item.top, Some(state.items[index].top));
					state.items.insert(index, item);
				}
				state.items[index].tab = tab;
			} else {
				let item = TabNodes::mount(doc, root, tab);
				if let Some(next) = state.items.get(index) {
					doc.insert_before(root, item.top, Some(next.top));
				}
				state.items.insert(index, item);
			}
			let item = &mut state.items[index];
			if let Some(button) = item.button
				&& (old.is_none() || state.tab_class != props.tab_class)
			{
				for name in state.tab_class.split_whitespace() {
					doc.remove_class(button, name);
				}
				for name in props.tab_class.split_whitespace() {
					doc.add_class(button, name);
				}
			}
			item.sync(doc, root, &props.selected);
		}
		state.tab_class = props.tab_class;
		for item in state.items.drain(props_len..) {
			doc.remove(item.top);
		}
		crate::focus::rove(doc, root);
	}

	/// Binds a tab button: a click chooses it and reports its value.
	fn bind(doc: &mut Document, root: NodeId, button: NodeId) {
		doc.bind_event::<TabsKeys, _>(button, EventKind::Click, move |doc, _| {
			Self::choose(doc, root, button);
		});
	}

	/// Binds a close button: a click reports its tab's value.
	fn bind_close(doc: &mut Document, close: NodeId, value: &str) {
		let value = value.to_owned();
		doc.bind_event::<TabsKeys, _>(close, EventKind::Click, move |doc, ev| {
			ev.stop();
			doc.emit(close, TabsAction::Close(value.clone()));
		});
	}

	/// Chooses `button`: marks it selected and reports its value.
	fn choose(doc: &mut Document, root: NodeId, button: NodeId) {
		if doc.attr(button, "disabled").is_some() {
			return;
		}
		select(doc, root, button);
		let value = doc
			.attr(button, "data-m")
			.and_then(|v| v.text().map(|t| t.into_owned()))
			.unwrap_or_default();
		doc.emit(button, TabsAction::Select(value));
	}
}

impl RetainedComponent for Tabs<()> {
	type Action = TabsAction;
	type Props<'a> = Tabs<()>;
	type State = TabsState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tabs", &TABS_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: Tabs<()>) -> (NodeId, TabsState) {
		let root = doc.create(Tag::Div);
		if props.skin {
			doc.add_class(root, "kit-tabs-underline");
		}
		for name in props.class.split_whitespace() {
			doc.add_class(root, name);
		}
		doc.add_class(root, "kit-tabs");
		doc.set_attr(root, "role", "tablist");
		if !props.label.is_empty() {
			doc.set_attr(root, "aria-label", props.label.clone());
		}
		if props.vertical {
			doc.set_attr(root, "aria-orientation", "vertical");
		}
		doc.append(parent, root);
		let mut state = TabsState::default();
		let axis = if props.vertical {
			crate::focus::Axis::Column
		} else {
			crate::focus::Axis::Row
		};
		Self::sync(doc, root, &mut state, props);
		crate::focus::roving_doc::<TabsKeys>(doc, root, axis, move |doc, node| {
			Self::choose(doc, root, node);
		});
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut TabsState, props: Tabs<()>) {
		Self::sync(doc, root, state, props);
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, Tag};

	use super::{Tab, Tabs};

	#[test]
	fn patch_preserves_rich_label_slot_children_and_syncs_plain_labels() {
		let mut doc = Document::new();
		let body = doc.body();
		let props = |slot_title: &str, plain_title: &str| {
			Tabs::<()>::default()
				.tabs(vec![
					Tab::new("rich", "Static 0").label_slot(),
					Tab::new("slot", slot_title).label_slot(),
					Tab::new("plain", plain_title),
				])
				.selected("rich")
		};
		let root = doc.mount_component::<Tabs<()>>(body, props("Initial", "Plain 0"));
		let buttons = doc.children(root).to_vec();
		let rich_slot = doc
			.children(buttons[0])
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "kit-tab-label"))
			.expect("rich label slot");
		let slot_only = doc
			.children(buttons[1])
			.iter()
			.copied()
			.find(|&n| doc.has_class(n, "kit-tab-label"))
			.expect("plain label slot");

		// Simulate a host rendering multi-span rich content into the slot:
		// `set_text(slot, "")` reuses the single fallback text node in place,
		// then spans are appended after it.
		doc.set_text(rich_slot, "");
		let first = doc.create(Tag::Span);
		doc.append_text(first, "Static ");
		doc.append(rich_slot, first);
		let second = doc.create(Tag::Span);
		doc.append_text(second, "0");
		doc.append(rich_slot, second);
		assert_eq!(doc.text_content(rich_slot), "Static 0");

		// Patching again must not write `tab.label` back into the reused
		// fallback text node alongside the rich spans, while untouched
		// `label_slot` tabs and plain tabs continue syncing their labels.
		doc.patch_component::<Tabs<()>>(root, props("Renamed", "Plain 1"));
		assert_eq!(doc.text_content(rich_slot), "Static 0");
		assert_eq!(doc.text_content(slot_only), "Renamed");
		assert_eq!(doc.text_content(buttons[2]), "Plain 1");
	}
}

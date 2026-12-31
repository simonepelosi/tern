//! Popover menus (`.pop` with `.mi` items, `.mi-row` control rows, `.mi-sec`
//! section titles and `.sep` separators), with submenus, check marks,
//! disabled and danger items and full keyboard navigation.
//!
//! Keys (the menu takes focus when it opens and gives it back when it
//! closes): ↑↓ move through the enabled rows (wrapping, skipping disabled
//! ones, separators, titles and control rows), Home/End jump, ⏎/Space choose,
//! → opens a submenu (and ⏎ on its row), ← or Esc closes the submenu, Esc on
//! the top level closes the menu, typed letters jump to the next row starting
//! with them, Tab/⇧Tab go through the control rows' controls (a slider,
//! swatches). The pointer selects what it rests on; a submenu opens after the
//! pointer rests on its row for [`SUBMENU_DELAY_MS`], and the pointer heading
//! for an open submenu keeps its row hovered over the rows on the way (the
//! safe triangle: `.mi-subpop` declares `-stencil-aim`); a control row under
//! the pointer or focus takes the highlight away. Choosing a row closes the
//! menu unless it is [`MenuItem::keep_open`].
//!
//! A press, scroll or pinch outside the menu and its invoker closes it, as
//! does focus moving out of it.
//!
//! One renderer: the DOM, the navigation, the submenu placement, the exit and
//! the action stream are [`super::popup`]'s (the canonical Document renderer,
//! shared with document-native hosts and the replica). This module authors
//! [`Menu`]/[`MenuItem`] on `&mut Document`, pre-builds every custom slot (a
//! lead, keycaps, a control) into a Document-owned holder the renderer adopts
//! into the row, and binds the renderer's [`PopupAction`] stream once at the
//! menu's root to run the authored callbacks by their stable per-menu key.
//!
//! The retained author entry is this same core's [`Menu`] as a
//! `RetainedComponent` (`Menu<()>`, [`MenuProps`]): a document-only host mounts
//! it where its anchor lives, its controlled `open` shows one menu hung below
//! that anchor, and its answer arrives typed [`PopupAction`] at the
//! component's root.
//!
//! Leaving: Esc, input or focus outside and [`MenuHandle::close`] remove the
//! menu once the exit its stylesheet gives `.closing` ends; a chosen row blinks
//! once ([`MENU_BLINK_MS`]) first. A choice inside the menu runs its action,
//! then the menu is closed (inert, off the Escape stack, focus back;
//! [`MenuHandle::is_open`] false, so another menu may open over it) while it is
//! drawn until its exit ends, on the document clock. An action that closes the
//! menu it sits in ([`MenuHandle::close`]) gets the same exit.

use std::{borrow::Cow, marker::PhantomData, rc::Rc};

use stencil_icons::{AnyIcon, Icon, IconHandle, IconSet};
use stencil_ui::{
	Document, Handle, NodeId, RetainedComponent, Sheet, Tag, css::Property as P, sheet,
};

use super::{
	Avatar, Badge, Kbds, Meter, StatusDot,
	popover::{OverlayHome, PopoverOwner, overlay_home},
	popup::{MenuClose, MenuItemSpec, MenuRow, MenuSpec, PopupAction, PopupHandle, PopupPlace},
};

/// Callback for choosing a host-independent menu item.
type OnChoose<C> = Rc<dyn Fn(&mut Document, C)>;

/// The structural role of a host-independent menu row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MenuDataKind {
	/// A command or submenu.
	#[default]
	Item,
	/// A separator between groups.
	Separator,
	/// A section heading.
	Section,
}

/// A menu row carrying an application command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuData<C> {
	/// The row's structural role.
	pub kind:            MenuDataKind,
	/// Command selected by this row, or none for a submenu.
	pub command:         Option<C>,
	/// Display label.
	pub label:           String,
	/// Display shortcut, if any.
	pub keys:            Option<String>,
	/// Optional second line of descriptive text.
	pub detail:          Option<String>,
	/// Optional icon identifier, resolved by the host.
	pub icon:            Option<String>,
	/// Reason the row is disabled, if one is available.
	pub disabled_reason: Option<String>,
	/// Radio group identity, when this row belongs to a group.
	pub radio_group:     Option<String>,
	/// Whether the action is destructive.
	pub danger:          bool,
	/// Whether the row can be chosen.
	pub enabled:         bool,
	/// Whether a separator precedes this row.
	pub separator:       bool,
	/// Checkbox state, if the row is checkable.
	pub checked:         Option<bool>,
	/// Whether a checkable row uses radio semantics.
	pub radio:           bool,
	/// A detached leading visual, if the host supplies one.
	pub lead:            Option<NodeId>,
	/// Nested rows, empty for a command.
	pub submenu:         Vec<Self>,
}

impl<C> MenuData<C> {
	/// Creates an enabled command row.
	pub fn new(command: C, label: impl Into<String>) -> Self {
		Self {
			kind:            MenuDataKind::Item,
			command:         Some(command),
			label:           label.into(),
			keys:            None,
			detail:          None,
			icon:            None,
			disabled_reason: None,
			radio_group:     None,
			danger:          false,
			enabled:         true,
			separator:       false,
			checked:         None,
			radio:           false,
			lead:            None,
			submenu:         Vec::new(),
		}
	}

	/// Creates a submenu row.
	pub fn submenu(label: impl Into<String>, submenu: Vec<Self>) -> Self {
		Self {
			kind: MenuDataKind::Item,
			command: None,
			label: label.into(),
			keys: None,
			detail: None,
			icon: None,
			disabled_reason: None,
			radio_group: None,
			danger: false,
			enabled: true,
			separator: false,
			checked: None,
			radio: false,
			lead: None,
			submenu,
		}
	}

	/// Creates a separator row.
	pub fn separator() -> Self {
		let mut row = Self::submenu("", Vec::new());
		row.kind = MenuDataKind::Separator;
		row
	}

	/// Creates a section heading.
	pub fn section(label: impl Into<String>) -> Self {
		let mut row = Self::submenu(label, Vec::new());
		row.kind = MenuDataKind::Section;
		row
	}

	/// Adds a separator before this row.
	#[must_use]
	pub const fn after_separator(mut self) -> Self {
		self.separator = true;
		self
	}

	/// Sets a checkable row's state.
	#[must_use]
	pub const fn checked(mut self, checked: bool) -> Self {
		self.checked = Some(checked);
		self
	}

	/// Sets whether the row can be chosen.
	#[must_use]
	pub const fn enabled(mut self, enabled: bool) -> Self {
		self.enabled = enabled;
		self
	}

	/// Sets the displayed shortcut.
	#[must_use]
	pub fn keys(mut self, keys: Option<String>) -> Self {
		self.keys = keys;
		self
	}
}

/// CSS classes used to render a menu row's label and optional detail.
pub struct MenuTextClasses<'a> {
	/// Container for the two text lines.
	pub text:   &'a str,
	/// Primary label.
	pub label:  &'a str,
	/// Secondary description.
	pub detail: &'a str,
}

/// Draws the text slot of a menu row using host-provided CSS classes.
pub fn menu_row_text(
	doc: &mut Document,
	row: NodeId,
	label: &str,
	detail: Option<&str>,
	classes: &MenuTextClasses<'_>,
) {
	let text = doc.create(Tag::Span);
	doc.add_class(text, classes.text);
	doc.append(row, text);
	let name = doc.create(Tag::Span);
	doc.add_class(name, classes.label);
	doc.set_attr(name, "part", "label");
	doc.append_text(name, label);
	doc.append(text, name);
	if let Some(detail) = detail {
		let description = doc.create(Tag::Span);
		doc.add_class(description, classes.detail);
		doc.set_attr(description, "part", "detail");
		doc.append_text(description, detail);
		doc.append(text, description);
	}
}

/// Menu callback.
type Callback = Rc<dyn Fn(&mut Document)>;
/// What runs as an item gains or loses the highlight
/// ([`MenuItem::on_highlight`]).
type Highlighted = Rc<dyn Fn(&mut Document, bool)>;

/// A visual mounted when the menu acquires its document-owned slots.
pub enum MenuChild {
	/// A glyph from the host's icon set, stored without a boxed callback.
	Icon(AnyIcon),
	/// A detached visual supplied by a data-driven menu.
	Node(NodeId),
	/// Controls or other content built when the menu opens.
	Custom(Box<dyn FnOnce(&mut Document, NodeId)>),
}

impl MenuChild {
	/// Defers custom slot mounting onto `&mut Document`.
	pub fn new(f: impl FnOnce(&mut Document, NodeId) + 'static) -> Self {
		Self::Custom(Box::new(f))
	}

	/// Mounts this child as the last child of `parent`.
	pub fn mount(self, doc: &mut Document, parent: NodeId) {
		match self {
			Self::Icon(icon) => {
				IconHandle::mount(icon, doc, parent);
			},
			Self::Node(node) => doc.append(parent, node),
			Self::Custom(mount) => mount(doc, parent),
		}
	}
}

/// Content accepted by [`MenuItem::sub`], [`MenuItem::row`], and
/// [`MenuItem::bare_row`].
pub trait IntoMenuChild {
	/// Mounts `self` as the last child(ren) of `parent`.
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId);
}

impl IntoMenuChild for MenuChild {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		self.mount(doc, parent);
	}
}

impl IntoMenuChild for &str {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		if !self.is_empty() {
			doc.append_text(parent, self);
		}
	}
}

impl IntoMenuChild for &String {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		self.as_str().mount_menu_child(doc, parent);
	}
}

impl IntoMenuChild for String {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		self.as_str().mount_menu_child(doc, parent);
	}
}

impl IntoMenuChild for Cow<'_, str> {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		self.as_ref().mount_menu_child(doc, parent);
	}
}

impl IntoMenuChild for NodeId {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		doc.append(parent, self);
	}
}

impl<T: IntoMenuChild> IntoMenuChild for Option<T> {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		if let Some(child) = self {
			child.mount_menu_child(doc, parent);
		}
	}
}

impl<T: IntoMenuChild> IntoMenuChild for Vec<T> {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		for child in self {
			child.mount_menu_child(doc, parent);
		}
	}
}

impl<T: IntoMenuChild, const N: usize> IntoMenuChild for [T; N] {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		for child in self {
			child.mount_menu_child(doc, parent);
		}
	}
}

impl IntoMenuChild for Icon {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		IconHandle::mount(self, doc, parent);
	}
}

impl IntoMenuChild for AnyIcon {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		IconHandle::mount(self, doc, parent);
	}
}

impl IntoMenuChild for Avatar {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		doc.mount_component::<Avatar>(parent, self);
	}
}

impl IntoMenuChild for Badge {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		let root = doc.create(Tag::Span);
		doc.add_class(root, "badge");
		doc.append(parent, root);
		self.mount_into(doc, root);
	}
}

impl IntoMenuChild for Meter {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		doc.mount_component::<Meter>(parent, self);
	}
}

impl IntoMenuChild for StatusDot {
	fn mount_menu_child(self, doc: &mut Document, parent: NodeId) {
		doc.mount_component::<StatusDot>(parent, self);
	}
}

/// How long the pointer rests on an item before its submenu opens (or an
/// open sibling submenu closes), ms: a sweep across rows opens none on the
/// way. Crossing rows into an open submenu never reaches them (the safe
/// triangle holds hover on its row).
pub const SUBMENU_DELAY_MS: f64 = 150.0;

/// How long a chosen item blinks before its menu fades (`.mi.chosen` under
/// `.pop.closing.chose`, base.css: its highlight off for the first half,
/// back for the second), ms of document time.
pub const MENU_BLINK_MS: f64 = 100.0;

/// Gap kept between a menu and the viewport edge (px).
const EDGE: f32 = 8.0;
/// The least room (px) a menu opened below an anchor scrolls in rather
/// than covering the anchor.
const MIN_SCROLL: f32 = 160.0;

/// One row of a [`Menu`]: an item, a submenu, a control row, a section title
/// or a separator.
///
/// An item is `<button class="mi" role="menuitem">[check][lead]Label<span
/// class="sub">…</span></button>` (the lead `aria-hidden`); a control row is
/// [`MenuItem::row`] or [`MenuItem::bare_row`]; a section title
/// [`MenuItem::section`]; a separator is
/// `<div class="sep" role="separator">`.
pub struct MenuItem {
	/// Leading visual (icon or avatar).
	pub lead:     Option<MenuChild>,
	/// Label text.
	pub label:    String,
	/// Trailing content (`.sub`): keycaps, a value.
	pub sub:      Option<MenuChild>,
	/// Optional second line of descriptive text.
	pub detail:   Option<String>,
	/// Click action (runs before the menu closes).
	pub on_click: Option<Callback>,
	/// Runs as the row gains (`true`) or loses (`false`) the highlight.
	on_highlight: Option<Highlighted>,
	/// What the row is.
	kind:         Kind,
	/// Tooltip.
	title:        Option<String>,
	/// Check state: `Some` makes the item a checkbox (or radio) item.
	check:        Option<Check>,
	/// Shown dimmed and skipped by the keys; clicks do nothing.
	disabled:     bool,
	/// Destructive action (`--bad` tone).
	danger:       bool,
	/// Choosing it leaves the menu open ([`MenuItem::keep_open`]).
	keep_open:    bool,
}

/// What a [`MenuItem`] mounts as.
enum Kind {
	/// A `.mi` button.
	Item,
	/// A `.mi` button opening the nested items.
	Submenu(Vec<MenuItem>),
	/// A `.mi-row` group; unlabeled, a `.bare` one ([`MenuItem::bare_row`]).
	Row { labeled: bool },
	/// A `.mi-sec` title.
	Section,
	/// A `.sep` line.
	Separator,
}

/// The check state of a checkable item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Check {
	/// `role=menuitemcheckbox`.
	Box(bool),
	/// `role=menuitemradio` (one of a group).
	Radio(bool),
}

impl MenuItem {
	/// A labeled item.
	pub fn new(label: impl Into<String>) -> Self {
		Self {
			lead:         None,
			label:        label.into(),
			sub:          None,
			detail:       None,
			on_click:     None,
			on_highlight: None,
			kind:         Kind::Item,
			title:        None,
			check:        None,
			disabled:     false,
			danger:       false,
			keep_open:    false,
		}
	}

	/// A separator.
	pub fn separator() -> Self {
		Self { kind: Kind::Separator, ..Self::new("") }
	}

	/// A section title (`<div class="mi-sec" role="presentation">`): a dim
	/// label over the items that follow, skipped by the keys.
	pub fn section(title: impl Into<String>) -> Self {
		Self { kind: Kind::Section, ..Self::new(title) }
	}

	/// An item opening `items` as a submenu beside it (`aria-haspopup`, a
	/// trailing chevron): on → / ⏎ / a click, or after the pointer rests on
	/// it.
	pub fn submenu(label: impl Into<String>, items: Vec<Self>) -> Self {
		Self { kind: Kind::Submenu(items), ..Self::new(label) }
	}

	/// A row of controls: `<div class="mi-row" role="group">[check][lead]Label
	/// <span class="sub">controls</span></div>`, labeled `label`; the check's
	/// column stays empty, there to align the label. The controls
	/// (swatches, a segmented choice) handle their own clicks; a click on
	/// one still closes the menu.
	pub fn row(label: impl Into<String>, controls: impl IntoMenuChild + 'static) -> Self {
		Self { kind: Kind::Row { labeled: true }, ..Self::new(label) }.sub(controls)
	}

	/// A row of controls that say what they do themselves, such as an app's
	/// Send to cloud machine tiles: `<div class="mi-row bare" role="group"
	/// aria-label=label><span class="sub">controls</span></div>`. `label`
	/// names the row for assistive tech only; the controls take the row's
	/// width.
	pub fn bare_row(label: impl Into<String>, controls: impl IntoMenuChild + 'static) -> Self {
		Self { kind: Kind::Row { labeled: false }, ..Self::new(label) }.sub(controls)
	}

	/// Sets an icon from any [`IconSet`] as the leading visual.
	#[must_use]
	pub fn lead(mut self, icon: impl IconSet) -> Self {
		self.lead = Some(MenuChild::Icon(icon.any()));
		self
	}

	/// Sets the trailing `.sub` content.
	#[must_use]
	#[allow(clippy::should_implement_trait, reason = "mirrors the page's `.sub` slot name")]
	pub fn sub(mut self, sub: impl IntoMenuChild + 'static) -> Self {
		self.sub = Some(MenuChild::new(move |doc, parent| {
			sub.mount_menu_child(doc, parent);
		}));
		self
	}

	/// Sets the trailing content to the shortcut ([`Kbds::plain`]: drawn flat
	/// in secondary ink, `⇧⌘C`, `Ctrl ⇧ T`) `written` as one label (`⇧⌘C`,
	/// `Ctrl+Shift+T`, `⌃B %`: [`written_caps`](super::written_caps)); an
	/// empty one leaves the slot as it is.
	#[must_use]
	pub fn keys(self, written: &str) -> Self {
		let caps: Vec<String> = super::written_caps(written)
			.into_iter()
			.map(str::to_owned)
			.collect();
		if caps.is_empty() {
			return self;
		}
		self.sub(MenuChild::new(move |doc: &mut Document, slot: NodeId| {
			let caps: Vec<&str> = caps.iter().map(String::as_str).collect();
			doc.mount_component::<Kbds>(slot, Kbds::default().keys(&caps).plain(true));
		}))
	}

	/// Sets an optional second line of descriptive text.
	#[must_use]
	pub fn detail(mut self, detail: impl Into<String>) -> Self {
		self.detail = Some(detail.into());
		self
	}

	/// Sets the click action.
	#[must_use]
	pub fn on_click(mut self, f: impl Fn(&mut Document) + 'static) -> Self {
		self.on_click = Some(Rc::new(f));
		self
	}

	/// Runs `f` as the item gains the highlight (`true`: the pointer rests on
	/// it, or the keys move to it) and as it loses it (`false`), right after
	/// the change: a preview of what choosing it would do. Leaving the menu
	/// open with the highlight elsewhere calls it with `false`; closing it
	/// does not (the opener ends its preview then).
	#[must_use]
	pub fn on_highlight(mut self, f: impl Fn(&mut Document, bool) + 'static) -> Self {
		self.on_highlight = Some(Rc::new(f));
		self
	}

	/// Makes this a checkbox item (`role=menuitemcheckbox`, `aria-checked`)
	/// showing a check mark before its label while `on`. Every item of a
	/// menu with checkable items keeps the check's column, so labels align.
	#[must_use]
	pub const fn checked(mut self, on: bool) -> Self {
		self.check = Some(Check::Box(on));
		self
	}

	/// Makes this one choice of a group (`role=menuitemradio`,
	/// `aria-checked`), marked like [`MenuItem::checked`].
	#[must_use]
	pub const fn radio(mut self, on: bool) -> Self {
		self.check = Some(Check::Radio(on));
		self
	}

	/// Sets the tooltip (`title`) of an item or control row.
	#[must_use]
	pub fn title(mut self, title: impl Into<String>) -> Self {
		self.title = Some(title.into());
		self
	}

	/// Disables the item: dimmed (`.dis`, `aria-disabled`), skipped by the
	/// keys and the pointer, its click ignored. A control row only dims; its
	/// controls disable themselves.
	#[must_use]
	pub const fn disabled(mut self, disabled: bool) -> Self {
		self.disabled = disabled;
		self
	}

	/// Marks a destructive action (`.danger`: `--bad` text and icon).
	#[must_use]
	pub const fn danger(mut self) -> Self {
		self.danger = true;
		self
	}

	/// Leaves the menu open when the item is chosen (click, tap, ⏎ or
	/// Space), as tldraw's `noClose` items do: for actions people repeat
	/// while watching what they change around the menu, such as Zoom in.
	#[must_use]
	pub const fn keep_open(mut self) -> Self {
		self.keep_open = true;
		self
	}

	/// Whether the keys and the pointer can choose this row.
	const fn navigable(&self) -> bool {
		matches!(self.kind, Kind::Item | Kind::Submenu(_)) && !self.disabled
	}
}

/// Converts host-independent rows into the kit renderer's items.
pub fn menu_items<C: Clone + 'static>(
	rows: Vec<MenuData<C>>,
	on_choose: impl Fn(&mut Document, C) + 'static,
) -> Vec<MenuItem> {
	fn convert<C: Clone + 'static>(
		rows: Vec<MenuData<C>>,
		on_choose: &OnChoose<C>,
	) -> Vec<MenuItem> {
		let mut items = Vec::new();
		for row in rows {
			if row.separator {
				items.push(MenuItem::separator());
			}
			match row.kind {
				MenuDataKind::Separator => {
					items.push(MenuItem::separator());
					continue;
				},
				MenuDataKind::Section => {
					items.push(MenuItem::section(row.label));
					continue;
				},
				MenuDataKind::Item => {},
			}
			let mut item = if !row.submenu.is_empty() {
				MenuItem::submenu(row.label, convert(row.submenu, on_choose))
			} else if let Some(command) = row.command {
				let choose = Rc::clone(on_choose);
				MenuItem::new(row.label).on_click(move |doc| choose(doc, command.clone()))
			} else {
				MenuItem::submenu(row.label, Vec::new())
			};
			if let Some(keys) = row.keys {
				item = item.keys(&keys);
			}
			if let Some(checked) = row.checked {
				item = if row.radio || row.radio_group.is_some() {
					item.radio(checked)
				} else {
					item.checked(checked)
				};
			}
			item.lead = row.lead.map(MenuChild::Node);
			if let Some(detail) = row.detail {
				item = item.detail(detail);
			}
			if let Some(reason) = row.disabled_reason {
				item = item.title(reason);
			}
			if row.danger {
				item = item.danger();
			}
			items.push(item.disabled(!row.enabled));
		}
		items
	}

	let on_choose: OnChoose<C> = Rc::new(on_choose);
	convert(rows, &on_choose)
}

/// A popover menu (`<div class="pop" role="menu">`), opened at a viewport
/// point under its home (the document body when window-global), rendered and
/// driven by the canonical [`super::popup`] renderer.
pub struct Menu<A: 'static = ()> {
	/// Rows in order.
	items:     Vec<MenuItem>,
	/// Runs after user dismissal; [`MenuHandle::close`] is silent.
	on_close:  Option<Callback>,
	/// Extra classes on the `.pop`.
	class:     Option<String>,
	/// Accessible name.
	label:     Option<String>,
	/// The row highlighted when it opens.
	select:    Option<usize>,
	/// The control toggling the menu ([`Menu::invoker`]).
	invoker:   Option<NodeId>,
	/// Focus stays where it is when the menu opens ([`Menu::keep_focus`]).
	unfocused: bool,
	_host:     PhantomData<fn() -> A>,
}

impl<A: 'static> Default for Menu<A> {
	fn default() -> Self {
		Self {
			items:     Vec::new(),
			on_close:  None,
			class:     None,
			label:     None,
			select:    None,
			invoker:   None,
			unfocused: false,
			_host:     PhantomData,
		}
	}
}

/// A mounted [`Menu`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuHandle {
	/// The `.pop` element.
	pub root:    NodeId,
	/// The element focused when the menu opened, focused again when it
	/// closes (unless focus moved elsewhere meanwhile).
	pub restore: Option<NodeId>,
}

impl Handle for MenuHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl MenuHandle {
	/// Closes the menu (a no-op once removed): closed for the app at once
	/// (inert, off the Escape stack, focus back where it was when the menu
	/// opened if it was inside), drawn for the exit its stylesheet gives it,
	/// then removed; removed at once without one.
	///
	/// The canonical renderer owns the close, the exit and the focus
	/// ([`super::popup::close_menu`]); called by the action of the row being
	/// chosen in it (`.choosing`: an app's command closing its chrome before
	/// it runs), it closes the menu for the app and leaves it drawn: the
	/// choice takes it away with its exit once the action returns.
	pub fn close(self, doc: &mut Document) {
		super::popup::close_menu(doc, self.root, None, MenuClose::Silent);
	}

	/// Whether the menu is open: mounted, attached and not fading out after a
	/// choice (it takes no input then, and another menu may open over it).
	pub fn is_open(self, doc: &Document) -> bool {
		super::popup::menu_is_open(doc, self.root) && doc.is_attached(self.root)
	}
}

/// One authored row's callbacks, answered by the stable key its canonical row
/// carries.
struct Actions {
	/// The row's click action.
	on_click:     Option<Callback>,
	/// Runs as the row gains (`true`) or loses (`false`) the highlight.
	on_highlight: Option<Highlighted>,
}

/// The authored callbacks one canonical action key names.
fn index<'a>(actions: &'a [Actions], key: &str) -> Option<&'a Actions> {
	let i: usize = key.parse().ok()?;
	actions.get(i)
}

/// Records one row's callbacks under its stable per-menu key.
fn next_key(
	actions: &mut Vec<Actions>,
	on_click: Option<Callback>,
	on_highlight: Option<Highlighted>,
) -> String {
	let key = actions.len().to_string();
	actions.push(Actions { on_click, on_highlight });
	key
}

/// Pre-builds `child` into a Document-owned holder under `home`: the canonical
/// renderer adopts its children into the row's slot and removes it, so the DOM
/// is as if the caller had mounted them in place.
fn slot(doc: &mut Document, home: NodeId, child: Option<MenuChild>) -> Option<NodeId> {
	let child = child?;
	let holder = doc.create(Tag::Span);
	doc.append(home, holder);
	child.mount(doc, holder);
	Some(holder)
}

/// Converts authored items into canonical [`MenuItemSpec`] rows, pre-building
/// every slot and recording the callbacks the canonical action stream answers
/// by key.
fn menu_specs(
	doc: &mut Document,
	home: NodeId,
	items: Vec<MenuItem>,
	actions: &mut Vec<Actions>,
) -> Vec<MenuItemSpec> {
	let mut out = Vec::with_capacity(items.len());
	for item in items {
		let MenuItem {
			lead,
			label,
			sub,
			detail,
			on_click,
			on_highlight,
			kind,
			title,
			check,
			disabled,
			danger,
			keep_open,
		} = item;
		let checked = check.map(|c| match c {
			Check::Box(on) | Check::Radio(on) => on,
		});
		let radio = matches!(check, Some(Check::Radio(_)));
		let lead = slot(doc, home, lead);
		match kind {
			Kind::Separator => out.push(MenuItemSpec::Separator),
			Kind::Section => out.push(MenuItemSpec::Section { label }),
			Kind::Submenu(children) => {
				let key = next_key(actions, None, on_highlight.filter(|_| !disabled));
				out.push(MenuItemSpec::Submenu {
					row:   MenuRow {
						key,
						label,
						detail,
						keys: None,
						title,
						disabled,
						danger,
						keep_open,
						checked,
						radio,
						radio_group: None,
						lead,
						sub: slot(doc, home, sub),
					},
					items: menu_specs(doc, home, children, actions),
				});
			},
			Kind::Item => {
				let key = next_key(
					actions,
					on_click.filter(|_| !disabled),
					on_highlight.filter(|_| !disabled),
				);
				out.push(MenuItemSpec::Row(MenuRow {
					key,
					label,
					detail,
					keys: None,
					title,
					disabled,
					danger,
					keep_open,
					checked,
					radio,
					radio_group: None,
					lead,
					sub: slot(doc, home, sub),
				}));
			},
			Kind::Row { labeled } => {
				let key = next_key(actions, None, None);
				out.push(MenuItemSpec::Control {
					row: MenuRow {
						key,
						label,
						detail,
						keys: None,
						title,
						disabled,
						danger,
						keep_open,
						checked: None,
						radio: false,
						radio_group: None,
						lead,
						sub: slot(doc, home, sub),
					},
					labeled,
					content: None,
				});
			},
		}
	}
	out
}

/// The next enabled index after `from` going forward (or back), wrapping;
/// from nothing, the first (or last) enabled one. `None` when nothing is
/// enabled.
pub fn step(enabled: &[bool], from: Option<usize>, forward: bool) -> Option<usize> {
	let n = enabled.len();
	if n == 0 {
		return None;
	}
	(1..=n)
		.map(|k| match (from, forward) {
			(Some(f), true) => (f + k) % n,
			(Some(f), false) => (f + n * 2 - k) % n,
			(None, true) => k - 1,
			(None, false) => n - k,
		})
		.find(|&i| enabled[i])
}

impl<A: 'static> Menu<A> {
	/// Appends a row.
	#[must_use]
	pub fn item(mut self, item: MenuItem) -> Self {
		self.items.push(item);
		self
	}

	/// Appends rows.
	#[must_use]
	pub fn items(mut self, items: impl IntoIterator<Item = MenuItem>) -> Self {
		self.items.extend(items);
		self
	}

	/// Sets the callback run after the menu closed itself (a click inside
	/// it, a chosen item, Esc, input or focus outside it).
	#[must_use]
	pub fn on_close(mut self, f: impl Fn(&mut Document) + 'static) -> Self {
		self.on_close = Some(Rc::new(f));
		self
	}

	/// Adds classes to the `.pop` (space-separated).
	#[must_use]
	pub fn class(mut self, class: impl Into<String>) -> Self {
		self.class = Some(class.into());
		self
	}

	/// Sets the accessible name (`aria-label`).
	#[must_use]
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.label = Some(label.into());
		self
	}

	/// Highlights row `index` (of the rows as added; the next choosable one
	/// when it is a separator, title or disabled) when the menu opens: a
	/// menu opened from the keyboard starts on its first item, a select on
	/// its current choice.
	#[must_use]
	pub const fn select(mut self, index: usize) -> Self {
		self.select = Some(index);
		self
	}

	/// Names the control that toggles the menu (a toolbar button opening it
	/// with [`Menu::open`]; [`Menu::open_below`] takes its anchor): pressing
	/// it, or focus moving to it, leaves the closing to its own toggle
	/// instead of closing the menu for it to reopen.
	#[must_use]
	pub const fn invoker(mut self, node: NodeId) -> Self {
		self.invoker = Some(node);
		self
	}

	/// Leaves focus where it is when the menu opens, instead of taking it:
	/// for a menu a finger opens beside the text field it is typing in,
	/// whose software keyboard (and whatever stands on it) would leave with
	/// the focus. Its rows are tapped; the arrow keys don't reach it, Escape
	/// still closes it.
	#[must_use]
	pub const fn keep_focus(mut self) -> Self {
		self.unfocused = true;
		self
	}
}

impl Menu<()> {
	/// Mounts the menu under its home (the document body when window-global)
	/// with its top-left corner at viewport (`x`, `y`) px (whatever `zoom`
	/// the app's sheets give `.pop`) and focuses it (unless
	/// [`Menu::keep_focus`]). Pressing a row keeps the document selection; any
	/// click inside stops propagation, runs the clicked row's action and
	/// closes the menu (except on a submenu's, title's, disabled or
	/// [`MenuItem::keep_open`] row). Input outside it and its
	/// [`Menu::invoker`] closes it.
	pub fn open(self, doc: &mut Document, x: f32, y: f32) -> MenuHandle {
		let home = OverlayHome::window(doc);
		let handle = self.mount_at(doc, home, Some((x, y)));
		put(doc, handle.root, x, y);
		handle
	}

	/// Opens the menu under `owner` at viewport (`x`, `y`), or `None` when
	/// that owner is gone or detached: a refused owner opens nothing, never a
	/// window mount.
	pub fn open_owned(
		self,
		doc: &mut Document,
		owner: PopoverOwner,
		x: f32,
		y: f32,
	) -> Option<MenuHandle> {
		let home = overlay_home(doc, owner)?;
		let handle = self.mount_at(doc, home, Some((x, y)));
		put(doc, handle.root, x, y);
		Some(handle)
	}

	/// Mounts the menu under an already-resolved home through the canonical
	/// renderer ([`super::popup::open_menu`]), with this menu's authored rows
	/// pre-built into Document-owned slots and its callbacks bound once at the
	/// menu's root.
	fn mount_at(
		self,
		doc: &mut Document,
		home: OverlayHome,
		point: Option<(f32, f32)>,
	) -> MenuHandle {
		let restore = doc.focused();
		let invoker = self.invoker;
		let Menu { items, on_close, class, label, select, unfocused, .. } = self;
		// The row an authored `select` index names: the next navigable row at
		// or after it, by its index among the built rows.
		let navigable: Vec<bool> = items.iter().map(MenuItem::navigable).collect();
		let shown = select.and_then(|i| {
			let at = navigable.iter().skip(i).position(|&n| n)? + i;
			Some(navigable[..at].iter().filter(|&&n| n).count())
		});
		let mut actions = Vec::new();
		let spec = MenuSpec {
			items: menu_specs(doc, home.parent, items, &mut actions),
			select: shown,
			class,
			label,
			unfocused,
			// Only an authored `select` highlights a row on open; else the
			// menu itself takes focus and the keys move the highlight.
			highlight_first: false,
		};
		let root = super::popup::mount_menu(
			doc,
			PopupPlace {
				owner: home.parent,
				home: home.parent,
				tier: stencil_ui::top_layer::LayerTier::Menu,
				trap: stencil_ui::top_layer::InputTrap::None,
				place: None,
				invoker,
				confine: home.confine,
			},
			&spec,
			point.map(|(x, y)| [x, y].into()),
		)
		.root;
		// One binding for the whole action stream the renderer emits at the
		// menu's root: the chosen or highlighted row's authored callback, and
		// `on_close` when it closed.
		let actions = Rc::new(actions);
		doc.on_action::<PopupAction>(root, move |doc, action: &PopupAction| {
			match action {
				PopupAction::Menu(key) => {
					if let Some(row) = index(actions.as_slice(), key)
						&& let Some(f) = &row.on_click
					{
						f(doc);
					}
				},
				PopupAction::MenuHighlight(key, on) => {
					if let Some(row) = index(actions.as_slice(), key)
						&& let Some(f) = &row.on_highlight
					{
						// The host's own effect (a preview): after the event at
						// hand, so it may open, close or re-render freely.
						let (f, on) = (Rc::clone(f), *on);
						doc.after_for(root, 0.0, move |doc| f(doc, on));
					}
				},
				PopupAction::MenuClosed => {
					if let Some(f) = &on_close {
						f(doc);
					}
				},
				_ => {},
			}
			true
		});
		MenuHandle { root, restore }
	}

	/// Opens the menu under `anchor` (left-aligned with it, 4px below; above
	/// it, or shifted left, when the viewport has no room), as a select or
	/// a toolbar button does. The menu is at least as wide as the anchor.
	/// A menu without submenus that fits neither below nor above scrolls
	/// on the roomier side (`.pop.scroll`), clear of the anchor.
	pub fn open_below(self, doc: &mut Document, anchor: NodeId) -> MenuHandle {
		let home = OverlayHome::window(doc);
		self.below(doc, home, anchor)
	}

	/// Opens the menu below `anchor` under `owner`, or `None` when that owner
	/// is gone or detached (refused; never promoted to the window).
	pub fn open_below_owned(
		self,
		doc: &mut Document,
		owner: PopoverOwner,
		anchor: NodeId,
	) -> Option<MenuHandle> {
		let home = overlay_home(doc, owner)?;
		Some(self.below(doc, home, anchor))
	}

	fn below(mut self, doc: &mut Document, home: OverlayHome, anchor: NodeId) -> MenuHandle {
		self.invoker.get_or_insert(anchor);
		let flat = !self
			.items
			.iter()
			.any(|i| matches!(i.kind, Kind::Submenu(_)));
		let handle = self.mount_at(doc, home, None);
		place_below(doc, handle.root, anchor, flat);
		handle
	}

	/// Opens the menu as a context menu at viewport (`x`, `y`), kept on
	/// screen as [`place_at`] places it.
	pub fn open_at(self, doc: &mut Document, x: f32, y: f32) -> MenuHandle {
		let home = OverlayHome::window(doc);
		self.at(doc, home, x, y)
	}

	/// Opens the menu as a context menu at viewport (`x`, `y`) under `owner`,
	/// or `None` when that owner is gone or detached (refused).
	pub fn open_at_owned(
		self,
		doc: &mut Document,
		owner: PopoverOwner,
		x: f32,
		y: f32,
	) -> Option<MenuHandle> {
		let home = overlay_home(doc, owner)?;
		Some(self.at(doc, home, x, y))
	}

	fn at(self, doc: &mut Document, home: OverlayHome, x: f32, y: f32) -> MenuHandle {
		let handle = self.mount_at(doc, home, Some((x, y)));
		place_at(doc, handle.root, x, y);
		handle
	}
}

/// The `data-component` identity of a retained menu's host.
pub const MENU_HOST: &str = "kit-menu";

/// The retained menu host's sheet: the `.pop` skin itself is the shared one
/// (`controls.css`); this only keeps the host out of layout, since the popup it
/// owns is an owned layer hung below its anchor.
pub const MENU_SHEET: Sheet = sheet!("kit-menu.css", "../../styles/menu.css");

/// A retained [`Menu`]'s inputs: whether it is shown, its rows, and the
/// control it hangs below.
///
/// `open` is controlled: only its rising edge opens a menu, so a dismissal
/// leaves an unchanged `open` not reopening it. The owner patches `open` back
/// to `false` when it hears [`PopupAction::MenuClosed`].
pub struct MenuProps<'a> {
	/// Whether the menu is shown.
	pub open:   bool,
	/// The rows; `None` keeps the ones the last open took, for the
	/// `open: false` patch a close answers with.
	pub spec:   Option<&'a MenuSpec>,
	/// The control the menu hangs below (left-aligned with it, 4px under;
	/// above it, or shifted left, when the viewport has no room), which
	/// outside dismissal spares.
	pub anchor: NodeId,
}

/// A retained menu's state: the popup it owns and the `open` edge it last saw.
pub struct MenuState {
	/// The `open` prop last seen.
	prop_open: bool,
	/// A rising edge whose open waits for the turn to end: a layer is never
	/// presented inside a build.
	requested: bool,
	/// The rows taken when it opened.
	spec:      MenuSpec,
	/// It hangs below this.
	anchor:    NodeId,
	/// The mounted popup, while it is open.
	handle:    Option<PopupHandle>,
}

impl RetainedComponent for Menu<()> {
	type Action = PopupAction;
	type Props<'a> = MenuProps<'a>;
	type State = MenuState;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((MENU_HOST, &MENU_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, props: MenuProps<'_>) -> (NodeId, MenuState) {
		// The host owns the state and the popup it opens (an owned layer under
		// it); a closed mount presents nothing.
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, MenuState {
			prop_open: props.open,
			requested: props.open,
			spec:      props.spec.cloned().unwrap_or_default(),
			anchor:    props.anchor,
			handle:    None,
		})
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut MenuState, props: MenuProps<'_>) {
		if props.open && !state.prop_open {
			state.requested = true;
		}
		state.prop_open = props.open;
		if let Some(spec) = props.spec {
			state.spec = spec.clone();
		}
		state.anchor = props.anchor;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut MenuState) {
		if !state.prop_open {
			// Closed, or the owner closed it: taken away, with no answer.
			state.requested = false;
			if let Some(handle) = state.handle.take() {
				super::popup::close_menu(doc, handle.root, None, MenuClose::Silent);
			}
			return;
		}
		if std::mem::take(&mut state.requested) && state.handle.is_none() {
			// Never inside a build or a render pass.
			doc.after_for(root, 0.0, move |doc| menu_open(doc, root));
		}
	}

	fn action(
		_doc: &mut Document,
		_root: NodeId,
		state: &mut MenuState,
		action: &PopupAction,
	) -> bool {
		// The popup answered ([`menu_answer`]): it is gone. The owner hears
		// the same action after this one, and clears its `open`.
		if matches!(action, PopupAction::MenuClosed) {
			state.handle = None;
		}
		false
	}
}

/// The retained menu a mounted popup answers to.
struct MenuRoot(NodeId);

/// A mounted popup's answer, re-emitted typed [`PopupAction`] from the
/// retained menu's root, where its owner listens
/// ([`Document::receive_action`] / [`Document::on_action`]).
fn menu_answer(doc: &mut Document, node: NodeId, action: &PopupAction) -> bool {
	let Some(root) = doc.state::<MenuRoot>(node).map(|m| m.0) else {
		return false;
	};
	doc.emit(root, action.clone());
	true
}

/// Opens the retained menu rooted at `root` if its owner still asks for it,
/// its host is live and its anchor is too: after the turn that asked, so a
/// build never presents a layer.
fn menu_open(doc: &mut Document, root: NodeId) {
	let Some((spec, anchor, open)) = doc
		.component_state::<Menu<()>>(root)
		.map(|s| (s.spec.clone(), s.anchor, s.prop_open))
	else {
		return;
	};
	if !open
		|| doc
			.component_state::<Menu<()>>(root)
			.is_some_and(|s| s.handle.is_some())
	{
		return;
	}
	// The popup belongs to the retained host: an owned layer, so it escapes
	// whatever clips the row it sits in. It hangs below the anchor, which must
	// still be there — the trigger may outlive this host.
	let Some(home) = overlay_home(doc, PopoverOwner::Node(root)) else {
		return;
	};
	if !doc.contains(anchor) || !doc.is_attached(anchor) {
		return;
	}
	let handle = super::popup::open_menu(
		doc,
		PopupPlace {
			owner:   root,
			home:    home.parent,
			tier:    stencil_ui::top_layer::LayerTier::Menu,
			trap:    stencil_ui::top_layer::InputTrap::None,
			place:   None,
			invoker: Some(anchor),
			confine: home.confine,
		},
		&spec,
	);
	place_below(doc, handle.root, anchor, !submenus(&spec.items));
	doc.set_state(handle.root, MenuRoot(root));
	doc.receive_action::<PopupAction>(handle.root, menu_answer);
	doc.update_component::<Menu<()>, _>(root, |_, s| s.handle = Some(handle));
}

/// Hangs a canonical menu `root` below `anchor`: left-aligned with it, 4px
/// under it (above it, or shifted left, when the viewport has no room), at
/// least as wide as it, driven by the fit's own result for `.pop.scroll` — a
/// menu with no submenus that fits neither side scrolls on the roomier one,
/// clear of the anchor.
fn place_below(doc: &mut Document, root: NodeId, anchor: NodeId, flat: bool) {
	use stencil_ui::top_layer::{Anchor, AnchorPlacement, AnchorSizing};
	doc.observe_layer_anchor(root, scroll_when_constrained);
	doc.set_layer_anchor_sizing(
		root,
		Some(AnchorPlacement {
			anchor: Anchor::Node(anchor),
			prefer: stencil_ui::placement::Side::Below,
			gap:    4.0,
			margin: EDGE,
		}),
		AnchorSizing::Menu { min_room: if flat { MIN_SCROLL } else { f32::INFINITY } },
	);
}

/// Whether any top-level row opens a submenu (a menu with submenus is never
/// clipped: they hang outside its box).
fn submenus(items: &[MenuItemSpec]) -> bool {
	items
		.iter()
		.any(|item| matches!(item, MenuItemSpec::Submenu { .. }))
}

/// Moves popover `root` (a `position: fixed` element under `<body>`) to
/// viewport (`x`, `y`).
///
/// As a context menu opens at the pointer: its top-left corner there,
/// shifted left at the right edge and flipped up at the bottom. A flat
/// menu taller than the viewport scrolls; submenus must remain unclipped.
pub fn place_at(doc: &mut Document, root: NodeId, x: f32, y: f32) {
	use stencil_ui::{
		placement::Overflow,
		top_layer::{Anchor, AnchorPlacement, AnchorSizing},
	};
	let sizing = if doc.has_class(root, "has-subs") {
		AnchorSizing::Fixed(Overflow::Flip)
	} else {
		doc.observe_layer_anchor(root, scroll_when_constrained);
		AnchorSizing::ViewportFit(Overflow::Flip)
	};
	doc.set_layer_anchor_sizing(
		root,
		Some(AnchorPlacement {
			anchor: Anchor::Point([x, y].into()),
			prefer: stencil_ui::placement::Side::Below,
			gap:    0.0,
			margin: EDGE,
		}),
		sizing,
	);
}

fn scroll_when_constrained(
	doc: &mut Document,
	root: NodeId,
	at: stencil_ui::top_layer::AnchorGeometry,
) {
	doc.toggle_class(root, "scroll", at.constrained);
}

/// Moves `pop` to (`left`, `top`) window px from its containing block: its
/// own px, which its `zoom` multiplies, are those over the zoom.
fn put(doc: &mut Document, pop: NodeId, left: f32, top: f32) {
	let z = doc.current_zoom(pop);
	doc.style(pop).set(P::Left, left / z).set(P::Top, top / z);
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_icons::{Icon, IconHandle};
	use stencil_math::Vec2;
	use stencil_ui::{
		Document, Event, EventKind, InputEvent, Key, Modifiers, NodeId, Pointer, PointerButton,
		ScrollPhase, Tag, TextPos,
	};

	use super::{
		Menu, MenuHandle, MenuItem, MenuItemSpec, MenuProps, MenuRow, MenuSpec, PopoverOwner, step,
	};

	/// An item logging its label.
	fn item(label: &'static str, log: &Rc<RefCell<Vec<String>>>) -> MenuItem {
		let log = Rc::clone(log);
		MenuItem::new(label).on_click(move |_| log.borrow_mut().push(label.into()))
	}

	/// A document with a focused button (the menu's opener) and `menu` open.
	fn open(menu: Menu, log: Rc<RefCell<Vec<String>>>) -> (Document, NodeId, MenuHandle) {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let opener = doc.create(Tag::Button);
		doc.append(body, opener);
		doc.focus(opener);
		let close_log = Rc::clone(&log);
		let menu = menu.on_close(move |_| close_log.borrow_mut().push("closed".into()));
		let handle = menu.open(&mut doc, 10.0, 10.0);
		doc.update(0.0);
		(doc, opener, handle)
	}

	fn press(doc: &mut Document, key: Key) {
		let event = InputEvent::KeyDown {
			key,
			mods: Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		};
		doc.handle_input(event);
	}

	/// The focused element's text.
	fn focused(doc: &Document) -> String {
		doc.focused().map_or_default(|f| doc.text_content(f))
	}

	/// Clicks the row of `menu` reading `label`.
	fn click(doc: &mut Document, menu: MenuHandle, label: &str) {
		let row = doc
			.children(menu.root)
			.iter()
			.copied()
			.find(|&n| doc.text_content(n) == label)
			.expect("row");
		let at = doc.rect(row).raw().center();
		mouse_down(doc, at, PointerButton::Primary);
		mouse_up(doc, at, PointerButton::Primary);
	}

	fn mouse_down(doc: &mut Document, at: Vec2, button: PointerButton) {
		doc.handle_input(InputEvent::PointerDown {
			x: at.x,
			y: at.y,
			button,
			clicks: 1,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	fn mouse_up(doc: &mut Document, at: Vec2, button: PointerButton) {
		doc.handle_input(InputEvent::PointerUp {
			x: at.x,
			y: at.y,
			button,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	fn mouse_move(doc: &mut Document, at: Vec2) {
		doc.handle_input(InputEvent::PointerMove {
			x:       at.x,
			y:       at.y,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
	}

	/// Opens an anchored menu on the primary press, or a context menu on the
	/// secondary press, with the opening button still held.
	fn held(
		menu: Menu,
		log: &Rc<RefCell<Vec<String>>>,
		button: PointerButton,
	) -> (Document, MenuHandle, Vec2) {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let opener = doc.create(Tag::Button);
		doc.append(doc.body(), opener);
		doc.set_style(opener, "position:fixed;left:40px;top:40px;width:40px;height:30px");
		doc.focus(opener);
		let menu = RefCell::new(Some(menu));
		doc.on_event(opener, EventKind::PointerDown, move |doc: &mut Document, ev: &mut Event| {
			let menu = menu.take().expect("opening press");
			if ev.button == PointerButton::Primary {
				menu.open_below(doc, opener);
			} else {
				menu.open_at(doc, ev.x, ev.y);
			}
		});
		let log = Rc::clone(log);
		doc.on_event(opener, EventKind::Click, move |_: &mut Document, _: &mut Event| {
			log.borrow_mut().push("opener clicked".into());
		});
		doc.update(0.0);
		let at = doc.rect(opener).raw().center();
		mouse_down(&mut doc, at, button);
		doc.update(1000.0);
		let root = doc
			.focused()
			.filter(|&n| doc.has_class(n, "pop"))
			.expect("menu opened on press");
		(doc, MenuHandle { root, restore: Some(opener) }, at)
	}

	#[test]
	fn an_opening_press_can_choose_a_row_once_on_release() {
		for button in [PointerButton::Primary, PointerButton::Secondary] {
			let log = Rc::default();
			let menu = Menu::default()
				.item(item("Copy", &log))
				.item(item("Paste", &log).keep_open());
			let (mut doc, menu, _) = held(menu, &log, button);
			let rows = doc.children(menu.root);
			let (copy, paste) = (rows[0], rows[1]);
			let at = doc.rect(copy).raw().center();
			mouse_move(&mut doc, at);
			assert_eq!(doc.focused(), Some(copy));
			assert!(log.borrow().is_empty(), "hover only previews");
			let at = doc.rect(paste).raw().center();
			mouse_up(&mut doc, at, button);
			assert_eq!(*log.borrow(), ["Paste"], "release, not the last move, chooses");
			assert!(menu.is_open(&doc));
			click(&mut doc, menu, "Copy");
			assert_eq!(*log.borrow(), ["Paste", "Copy"]);
			assert!(!menu.is_open(&doc));
		}
	}

	#[test]
	fn a_held_opening_press_can_choose_from_a_submenu() {
		let log = Rc::default();
		let menu = Menu::default().item(MenuItem::submenu("Export", vec![item("CSV", &log)]));
		let button = PointerButton::Secondary;
		let (mut doc, menu, _) = held(menu, &log, button);
		let row = doc.children(menu.root)[0];
		let at = doc.rect(row).raw().center();
		mouse_move(&mut doc, at);
		doc.update(2000.0);
		doc.run_callbacks();
		doc.update(3000.0);
		let submenu = doc.children(menu.root)[1];
		let csv = doc.children(submenu)[0];
		let at = doc.rect(csv).raw().center();
		mouse_up(&mut doc, at, button);
		assert_eq!(*log.borrow(), ["CSV"]);
		assert!(!menu.is_open(&doc));
	}

	#[test]
	fn a_stationary_disabled_outside_or_canceled_release_chooses_nothing() {
		for case in ["stationary", "disabled", "outside", "canceled"] {
			let log = Rc::default();
			let menu = Menu::default()
				.item(item("Unavailable", &log).disabled(true))
				.item(item("Copy", &log));
			let button = PointerButton::Secondary;
			let (mut doc, menu, origin) = held(menu, &log, button);
			let at = match case {
				"stationary" => origin,
				"outside" => Vec2::new(700.0, 500.0),
				"disabled" => doc.rect(doc.children(menu.root)[0]).raw().center(),
				_ => {
					let at = doc.rect(doc.children(menu.root)[1]).raw().center();
					mouse_move(&mut doc, at);
					doc.handle_input(InputEvent::PointerCancel { id: Pointer::MOUSE.id });
					at
				},
			};
			mouse_up(&mut doc, at, button);
			assert!(log.borrow().is_empty(), "{case}");
			assert!(menu.is_open(&doc), "{case}");
			click(&mut doc, menu, "Copy");
			assert_eq!(*log.borrow(), ["Copy"], "{case}");
		}
	}

	/// A menu too tall for either side of the press opens over it: the few px
	/// a click wanders are no drag to the row under the pointer.
	#[test]
	fn a_jittery_click_under_a_tall_menu_chooses_nothing() {
		let log = Rc::default();
		let button = PointerButton::Secondary;
		let (mut doc, menu, origin) = held(rows(40, "Copy", &log), &log, button);
		// Past the menu's padding, within the slop.
		let at = origin + Vec2::new(8.0, 0.0);
		let hit = doc.hit_test(at.x, at.y).expect("the menu");
		assert!(doc.closest(hit, ".mi").is_some(), "a row is under the pointer");
		mouse_up(&mut doc, at, button);
		assert!(log.borrow().is_empty());
		assert!(menu.is_open(&doc));
	}

	/// A document with a `viewport` and a button at (`x`, `y`) opening `menu`
	/// below it.
	fn open_under(menu: Menu, viewport: Vec2, x: f32, y: f32) -> (Document, NodeId, NodeId) {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(viewport.x, viewport.y, 1.0);
		let body = doc.body();
		let anchor = doc.create(Tag::Button);
		doc.append(body, anchor);
		doc.set_style(anchor, format!("position:fixed;left:{x}px;top:{y}px;width:40px;height:30px"));
		doc.update(0.0);
		let handle = menu.open_below(&mut doc, anchor);
		doc.update(0.0);
		// Past the entrance animation: bounding rects include its transform.
		doc.update(1000.0);
		(doc, anchor, handle.root)
	}

	fn rows(n: usize, label: &'static str, log: &Rc<RefCell<Vec<String>>>) -> Menu {
		(0..n).fold(Menu::default(), |m, _| m.item(item(label, log)))
	}

	#[test]
	fn a_menu_that_fits_opens_below_unchanged() {
		let log = Rc::default();
		let (mut doc, anchor, root) =
			open_under(rows(3, "Copy", &log), Vec2::new(800.0, 600.0), 20.0, 20.0);
		let (a, m) = (doc.rect(anchor).raw(), doc.rect(root).raw());
		assert!((m.y - (a.y + a.h + 4.0)).abs() < 0.5, "4px below: {m:?}");
		assert!(!doc.has_class(root, "scroll"));
	}

	#[test]
	fn a_menu_taller_than_both_sides_scrolls_below_its_anchor() {
		let log = Rc::default();
		let (mut doc, anchor, root) =
			open_under(rows(20, "Copy", &log), Vec2::new(800.0, 400.0), 20.0, 20.0);
		let (a, m) = (doc.rect(anchor).raw(), doc.rect(root).raw());
		assert!(doc.has_class(root, "scroll"));
		assert!(m.y >= a.y + a.h, "clear of the anchor: {m:?}");
		assert!(m.y + m.h <= 400.0 - 8.0 + 0.5, "inside the viewport: {m:?}");
	}

	#[test]
	fn a_context_menu_scrolls_to_an_offscreen_choice_after_the_window_shrinks() {
		let log = Rc::default();
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 1300.0, 1.0);
		let menu = rows(39, "Provider", &log)
			.item(item("Last provider", &log))
			.open_at(&mut doc, 40.0, 650.0);
		doc.update(0.0);
		doc.update(500.0);
		let last = *doc.children(menu.root).last().unwrap();
		let full = doc.rect(menu.root).raw();
		assert!(full.h > 650.0 && full.bottom() <= 1292.5);
		assert!(doc.rect(last).raw().bottom() <= full.bottom());
		assert_eq!(doc.max_scroll(menu.root)[1], 0.0, "use the whole window when it fits");

		doc.set_viewport(800.0, 480.0, 1.0);
		doc.update(1000.0);
		let clipped = doc.rect(menu.root).raw();
		assert!(clipped.y >= 7.5 && clipped.bottom() <= 472.5, "{clipped:?}");
		assert!(doc.rect(last).raw().y >= clipped.bottom(), "the last row starts offscreen");
		let [x, y] = clipped.center().into();
		doc.handle_input(InputEvent::Wheel {
			x,
			y,
			dx: 0.0,
			dy: full.h,
			precise: true,
			phase: ScrollPhase::None,
			momentum: ScrollPhase::None,
			mods: Modifiers::default(),
		});
		doc.update(1016.0);
		assert!(doc.rect(last).raw().bottom() <= clipped.bottom(), "wheel reveals the last row");
		click(&mut doc, menu, "Last provider");
		assert_eq!(*log.borrow(), ["Last provider"]);
	}

	#[test]
	fn a_menu_near_the_right_edge_keeps_its_width() {
		let log = Rc::default();
		let label = "Keep the tool after drawing a shape";
		let (left, _, root) = open_under(rows(2, label, &log), Vec2::new(800.0, 600.0), 20.0, 20.0);
		let wide = left.box_size(root).w;
		let (mut right, _, root) =
			open_under(rows(2, label, &log), Vec2::new(800.0, 600.0), 740.0, 20.0);
		let m = right.rect(root).raw();
		assert!((right.box_size(root).w - wide).abs() < 0.5, "not squeezed");
		assert!(m.x + m.w <= 792.5, "shifted left onto the screen: {m:?}");
	}

	#[test]
	fn step_skips_disabled_and_wraps() {
		let enabled = [false, true, false, true, true];
		assert_eq!(step(&enabled, None, true), Some(1));
		assert_eq!(step(&enabled, None, false), Some(4));
		assert_eq!(step(&enabled, Some(1), true), Some(3));
		assert_eq!(step(&enabled, Some(4), true), Some(1));
		assert_eq!(step(&enabled, Some(1), false), Some(4));
		assert_eq!(step(&[false, false], None, true), None);
		assert_eq!(step(&[], Some(0), true), None);
	}

	#[test]
	fn keys_walk_enabled_items_and_choose() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(MenuItem::section("Edit"))
			.item(item("Cut", &log).disabled(true))
			.item(item("Copy", &log))
			.item(MenuItem::separator())
			.item(item("Paste", &log));
		let (mut doc, opener, handle) = open(menu, Rc::clone(&log));
		assert_eq!(doc.focused(), Some(handle.root));
		press(&mut doc, Key::Down);
		assert_eq!(focused(&doc), "Copy");
		press(&mut doc, Key::Down);
		assert_eq!(focused(&doc), "Paste");
		press(&mut doc, Key::Down);
		assert_eq!(focused(&doc), "Copy", "wraps past the disabled Cut");
		press(&mut doc, Key::End);
		press(&mut doc, Key::Enter);
		assert_eq!(*log.borrow(), ["Paste", "closed"]);
		assert!(!handle.is_open(&doc));
		assert_eq!(doc.focused(), Some(opener), "focus goes back to the opener");
	}

	#[test]
	fn submenus_open_right_and_close_left_one_layer_per_escape() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Open", &log))
			.item(MenuItem::submenu("Export", vec![
				item("CSV", &log).disabled(true),
				item("JSON", &log),
				MenuItem::submenu("SQL", vec![item("Schema", &log), item("Everything", &log)]),
			]));
		let (mut doc, _, handle) = open(menu, Rc::clone(&log));
		for key in [Key::Down, Key::Down, Key::Right] {
			press(&mut doc, key);
		}
		assert_eq!(focused(&doc), "JSON", "→ opens on the first enabled item");
		press(&mut doc, Key::Down);
		press(&mut doc, Key::Enter);
		assert_eq!(focused(&doc), "Schema", "⏎ on a submenu item opens it");
		press(&mut doc, Key::Escape);
		assert!(focused(&doc).starts_with("SQL"), "Esc closes one level");
		press(&mut doc, Key::Left);
		assert!(focused(&doc).starts_with("Export"));
		press(&mut doc, Key::Right);
		press(&mut doc, Key::Up);
		press(&mut doc, Key::Right);
		press(&mut doc, Key::Down);
		press(&mut doc, Key::Space);
		assert_eq!(*log.borrow(), ["Everything", "closed"]);
		assert!(!handle.is_open(&doc));
	}

	#[test]
	fn outside_input_dismisses_the_whole_menu_with_a_submenu_focused() {
		let log = Rc::default();
		let menu = Menu::default().item(MenuItem::submenu("Export", vec![item("CSV", &log)]));
		let (mut doc, _, handle) = open(menu, Rc::clone(&log));
		press(&mut doc, Key::Down);
		press(&mut doc, Key::Right);
		assert_eq!(focused(&doc), "CSV");
		doc.handle_input(InputEvent::PointerDown {
			x:       790.0,
			y:       590.0,
			button:  PointerButton::Primary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		assert!(!handle.is_open(&doc));
		assert!(doc.top_layer().is_none());
		assert_eq!(*log.borrow(), ["closed"]);
	}

	#[test]
	fn letters_jump_to_matching_items() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Browse", &log))
			.item(item("Structure", &log))
			.item(item("Script", &log).disabled(true))
			.item(item("SQL", &log));
		let (mut doc, ..) = open(menu, Rc::clone(&log));
		press(&mut doc, Key::Char('s'));
		assert_eq!(focused(&doc), "Structure");
		press(&mut doc, Key::Char('s'));
		assert_eq!(focused(&doc), "SQL", "repeating the letter cycles, skipping disabled");
	}

	#[test]
	fn checks_and_select_mark_the_current_choice() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Light", &log).radio(false))
			.item(item("Dark", &log).radio(true))
			.item(item("Plain", &log))
			.select(1);
		let (doc, _, handle) = open(menu, Rc::clone(&log));
		let rows = doc.children(handle.root).to_vec();
		let attr = |n, a| {
			doc.attr(n, a)
				.and_then(|v| v.text())
				.map(|v| v.into_owned())
		};
		assert_eq!(attr(rows[1], "role").as_deref(), Some("menuitemradio"));
		assert_eq!(attr(rows[1], "aria-checked").as_deref(), Some("true"));
		assert_eq!(attr(rows[2], "aria-checked"), None);
		assert!(doc.has_class(rows[1], "sel"));
		assert_eq!(focused(&doc), "Dark");
	}

	/// Items and control rows start their labels on one edge, whether or not
	/// the menu has checks, and whichever kind of row has the icons. Icons only
	/// control rows have take no column beside the checks'.
	#[test]
	fn control_row_labels_line_up_with_item_labels() {
		let lead = |item: MenuItem, on| if on { item.lead(Icon::Folder) } else { item };
		let label_edge = |checks, item_icons, control_icons| {
			let mut awake = MenuItem::new("Keep awake");
			if checks {
				awake = awake.checked(true);
			}
			let menu = Menu::default()
				.item(lead(MenuItem::new("Paste"), item_icons))
				.item(lead(MenuItem::row("Split", "controls"), control_icons))
				.item(MenuItem::row("Plain", "controls"))
				.item(lead(awake, item_icons));
			let (doc, _, handle) = open(menu, Rc::default());
			let edges: Vec<f32> = doc
				.children(handle.root)
				.iter()
				.map(|&row| {
					let label = doc
						.children(row)
						.iter()
						.copied()
						.find(|&n| doc.node(n).is_text())
						.expect("label");
					let caret = doc.caret_rect(TextPos::new(&doc, label, 0));
					caret.expect("laid out").x
				})
				.collect();
			assert!(
				edges.iter().all(|x| (x - edges[0]).abs() < 0.01),
				"checks {checks}, item icons {item_icons}, control icons {control_icons}: {edges:?}"
			);
			edges[0]
		};
		for case in 0..8 {
			label_edge(case & 1 != 0, case & 2 != 0, case & 4 != 0);
		}
		assert_eq!(label_edge(true, false, true), label_edge(true, false, false));
	}

	#[test]
	fn keep_open_items_leave_the_menu_open_while_others_close_it() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Zoom in", &log).keep_open())
			.item(item("Zoom to fit", &log));
		let (mut doc, opener, handle) = open(menu, Rc::clone(&log));
		doc.update(10_000.0);
		click(&mut doc, handle, "Zoom in");
		click(&mut doc, handle, "Zoom in");
		assert!(handle.is_open(&doc), "a click keeps it open");
		press(&mut doc, Key::Home);
		assert_eq!(focused(&doc), "Zoom in");
		press(&mut doc, Key::Enter);
		assert!(handle.is_open(&doc), "so does ⏎");
		assert_eq!(*log.borrow(), ["Zoom in", "Zoom in", "Zoom in"]);
		click(&mut doc, handle, "Zoom to fit");
		assert!(!handle.is_open(&doc), "any other item closes it");
		assert_eq!(*log.borrow(), ["Zoom in", "Zoom in", "Zoom in", "Zoom to fit", "closed"]);
		assert_eq!(doc.focused(), Some(opener));
	}

	/// A menu opened beside the field a finger types in: the keys never
	/// leave the field, so its keyboard stays up, and a row still runs.
	#[test]
	fn a_menu_keeping_focus_leaves_the_keys_where_they_were() {
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Photo Library", &log))
			.item(item("Take Photo", &log))
			.keep_focus();
		let (mut doc, field, handle) = open(menu, Rc::clone(&log));
		assert!(handle.is_open(&doc));
		assert_eq!(doc.focused(), Some(field), "opening it");
		doc.update(10_000.0);
		// A pointer resting on a row highlights it, no more.
		let row = doc.children(handle.root)[0];
		let r = doc.rect(row).raw();
		let c = r.center();
		doc.handle_input(InputEvent::PointerMove {
			x:       c.x,
			y:       c.y,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		assert!(doc.has_class(row, "sel"));
		assert_eq!(doc.focused(), Some(field), "pointing in it");
		click(&mut doc, handle, "Take Photo");
		assert_eq!(*log.borrow(), ["Take Photo", "closed"]);
		assert!(!handle.is_open(&doc));
		assert_eq!(doc.focused(), Some(field), "and choosing in it");
	}

	#[test]
	fn a_chosen_item_blinks_and_its_menu_fades_before_it_goes() {
		let log = Rc::default();
		let (mut doc, opener, handle) = open(
			Menu::default()
				.item(item("Copy", &log))
				.item(item("Paste", &log)),
			Rc::clone(&log),
		);
		press(&mut doc, Key::Down);
		let row = doc.focused().expect("the first item");
		press(&mut doc, Key::Enter);
		assert!(!handle.is_open(&doc), "closed for the caller at once");
		assert_eq!(doc.focused(), Some(opener), "the keys are back where they were");
		assert!(doc.contains(handle.root), "still drawn while it fades");
		assert!(doc.has_class(handle.root, "closing"));
		assert!(doc.has_class(row, "chosen"), "the chosen item blinks");
		assert!(doc.attr(handle.root, "inert").is_some(), "and takes no more input");
		assert_eq!(*log.borrow(), ["Copy", "closed"]);
		for t in [super::MENU_BLINK_MS + 1.0, 600.0, 616.0, 632.0] {
			doc.update(t);
			doc.run_callbacks();
		}
		assert!(!doc.contains(handle.root), "gone after the blink and the fade");
	}

	#[test]
	fn an_action_closing_its_own_menu_still_leaves_with_the_exit() {
		let log: Rc<RefCell<Vec<String>>> = Rc::default();
		let slot: Rc<RefCell<Option<MenuHandle>>> = Rc::default();
		let own = Rc::clone(&slot);
		let split = MenuItem::new("Split").on_click(move |doc: &mut Document| {
			if let Some(menu) = *own.borrow() {
				menu.close(doc);
			}
		});
		let (mut doc, opener, handle) = open(Menu::default().item(split), Rc::clone(&log));
		*slot.borrow_mut() = Some(handle);
		press(&mut doc, Key::Down);
		press(&mut doc, Key::Enter);
		assert!(!handle.is_open(&doc), "closed for the caller by its own action");
		assert!(doc.contains(handle.root), "its exit still plays");
		assert_eq!(doc.focused(), Some(opener));
		assert_eq!(*log.borrow(), ["closed"]);
		for t in [super::MENU_BLINK_MS + 1.0, 600.0, 616.0, 632.0] {
			doc.update(t);
			doc.run_callbacks();
		}
		assert!(!doc.contains(handle.root));
	}

	#[test]
	fn an_icon_and_a_written_shortcut_survive_in_opposite_slots() {
		let log = Rc::default();
		let copy = item("Copy", &log).lead(Icon::Copy).keys("⇧⌘C");
		let (doc, _, handle) = open(Menu::default().item(copy), log);
		let icons = doc.query_all(".mi [part=lead] svg").expect("parses");
		let &[root] = icons.as_slice() else {
			panic!("expected one leading icon")
		};
		assert_eq!(IconHandle { root }.current(&doc), Some(Icon::Copy.any()));
		let keys = doc.query_all(".mi > .sub .kbds.plain").expect("parses");
		let keys: Vec<String> = keys.iter().map(|&n| doc.text_content(n)).collect();
		assert_eq!(keys, ["⇧⌘C"]);
		assert!(handle.is_open(&doc));
	}

	#[test]
	fn escape_closes_and_disabled_clicks_are_ignored() {
		let log = Rc::default();
		let menu = Menu::default().item(item("Delete", &log).danger().disabled(true));
		let (mut doc, opener, handle) = open(menu, Rc::clone(&log));
		press(&mut doc, Key::Enter);
		assert!(handle.is_open(&doc));
		press(&mut doc, Key::Escape);
		assert!(!handle.is_open(&doc));
		assert_eq!(*log.borrow(), ["closed"]);
		assert_eq!(doc.focused(), Some(opener));
	}

	#[test]
	fn a_press_on_a_surface_keeping_it_closes_the_menu_opened_from_there() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		// A canvas: focused when the menu opened, it keeps every press to
		// itself and takes focus back.
		let body = doc.body();
		let canvas = doc.create(Tag::Div);
		doc.append(body, canvas);
		doc.set_attr(canvas, "tabindex", "0");
		doc.set_style(canvas, "position:fixed;left:400px;top:300px;width:100px;height:100px");
		doc.on(canvas, EventKind::PointerDown, move |doc: &mut Document, ev: &mut Event| {
			ev.prevent();
			ev.stop();
			doc.focus(canvas);
		});
		doc.focus(canvas);
		let log: Rc<RefCell<Vec<String>>> = Rc::default();
		let close_log = Rc::clone(&log);
		let handle = rows(2, "Copy", &log)
			.on_close(move |_| close_log.borrow_mut().push("closed".into()))
			.open(&mut doc, 10.0, 10.0);
		doc.update(0.0);
		let down = InputEvent::PointerDown {
			x:       450.0,
			y:       350.0,
			button:  PointerButton::Primary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		};
		doc.handle_input(down);
		assert!(!handle.is_open(&doc));
		assert_eq!(*log.borrow(), ["closed"]);
		assert_eq!(doc.focused(), Some(canvas));
	}

	/// Opens a menu with a submenu at (100, 50) under `zoom`, then its
	/// submenu: the menu's top-left and the submenu's offset from it.
	fn zoomed(zoom: f32) -> (Vec2, Vec2) {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.add_sheet("zoom", &format!("body>.pop{{zoom:{zoom}}}"));
		doc.set_viewport(1600.0, 1200.0, 1.0);
		let log = Rc::default();
		let menu = Menu::default()
			.item(item("Open", &log))
			.item(MenuItem::submenu("Export", vec![item("CSV", &log)]));
		let handle = menu.open(&mut doc, 100.0, 50.0);
		for key in [Key::Down, Key::Down, Key::Right] {
			press(&mut doc, key);
		}
		// Past the opening animations (they start on the first frame):
		// rects without their scale.
		doc.update(0.0);
		doc.update(10_000.0);
		let r = doc.rect(handle.root).raw();
		let sub = doc.focused().and_then(|f| doc.parent(f)).expect("submenu");
		let s = doc.rect(sub).raw();
		(r.origin(), s.origin() - r.origin())
	}

	#[test]
	fn a_zoomed_menu_opens_at_the_point_and_scales_its_submenu_offset() {
		let (at, plain) = zoomed(1.0);
		assert_eq!(at, Vec2::new(100.0, 50.0));
		let (at, double) = zoomed(2.0);
		assert_eq!(at, Vec2::new(100.0, 50.0), "window px, not multiplied by the zoom");
		for (d, p) in [double.x, double.y].into_iter().zip([plain.x, plain.y]) {
			assert!(
				(d - 2.0 * p).abs() < 0.5,
				"the submenu sits as at zoom 1, scaled: {double:?} {plain:?}"
			);
		}
	}

	/// A menu owned by a pane mounts its `.pop` in that pane's slot, not the
	/// body, and goes with the pane.
	#[test]
	fn an_owned_menu_mounts_in_its_owner_and_leaves_with_it() {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.append(body, pane);
		let anchor = doc.create(Tag::Button);
		doc.append(pane, anchor);
		let log = Rc::default();
		let handle = rows(3, "row", &log)
			.open_below_owned(&mut doc, PopoverOwner::Node(pane), anchor)
			.expect("live owner");
		doc.update(0.0);
		assert_eq!(doc.parent(handle.root), Some(pane), "keeps its slot under the owner");
		assert_eq!(doc.top_layer(), Some(handle.root));
		doc.remove(pane);
		doc.update(0.0);
		assert!(doc.top_layer().is_none(), "goes with its owner");
	}

	/// A document with a live anchor and the retained menu mounted with `open`.
	fn retained(open: bool) -> (Document, NodeId, NodeId, MenuSpec) {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let anchor = doc.create(Tag::Button);
		doc.append(body, anchor);
		doc.update(0.0);
		let spec = MenuSpec {
			items: vec![MenuItemSpec::Row(MenuRow {
				key: "one".into(),
				label: "One".into(),
				..MenuRow::default()
			})],
			..MenuSpec::default()
		};
		let host =
			doc.mount_component::<Menu<()>>(body, MenuProps { open, spec: Some(&spec), anchor });
		(doc, host, anchor, spec)
	}

	/// The popup belongs to the retained host: removing only the host takes it
	/// away, though the anchor it hung from is still there.
	#[test]
	fn a_removed_menu_host_takes_its_popup_away() {
		let (mut doc, host, anchor, _) = retained(true);
		doc.update(0.0);
		doc.run_callbacks();
		let popup = doc.top_layer().expect("the menu opened");
		assert_eq!(doc.parent(popup), Some(host), "owned by its host");
		doc.remove(host);
		doc.update(0.0);
		assert!(doc.contains(anchor), "the anchor survives");
		assert!(!doc.contains(popup), "the popup went with its host");
		assert!(doc.top_layer().is_none());
	}

	/// Controlled `open`: the user dismissing the menu leaves an unchanged
	/// `open` not reopening it; clearing it and asking again does.
	#[test]
	fn a_dismissed_retained_menu_does_not_reopen_on_an_unchanged_open() {
		let (mut doc, host, anchor, spec) = retained(true);
		doc.update(0.0);
		doc.run_callbacks();
		assert!(doc.top_layer().is_some(), "open");
		press(&mut doc, Key::Escape);
		doc.update(0.0);
		doc.run_callbacks();
		assert!(doc.top_layer().is_none(), "the user dismissed it");
		doc.patch_component::<Menu<()>>(host, MenuProps { open: true, spec: Some(&spec), anchor });
		doc.update(0.0);
		doc.run_callbacks();
		assert!(doc.top_layer().is_none(), "an unchanged open does not reopen it");
		doc.patch_component::<Menu<()>>(host, MenuProps { open: false, spec: Some(&spec), anchor });
		doc.patch_component::<Menu<()>>(host, MenuProps { open: true, spec: Some(&spec), anchor });
		doc.update(0.0);
		doc.run_callbacks();
		assert!(doc.top_layer().is_some(), "a fresh edge opens it again");
	}
}

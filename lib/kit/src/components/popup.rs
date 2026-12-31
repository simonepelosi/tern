//! Document-native popups: one canonical menu and confirmation presentation
//! for hosts whose edge is the document (embedded/TSP replicas, and any kit
//! code without an application type).
//!
//! [`open_menu`] and [`show_alert`] own the markup (`.pop` rows and
//! `.mdl-layer.alert` cards), focus, keyboard navigation, outside dismissal
//! and teardown, and answer with a typed [`PopupAction`] emitted from the
//! popup's owner. Consume it at the document edge
//! ([`Document::receive_action`] / [`Document::on_action`]): the popup never
//! reaches into an application host type.

use std::{
	cell::{Cell, RefCell},
	rc::{Rc, Weak},
};

use stencil_ui::{
	Document, Event, EventKind, ExitTransition, Key, NodeId, RetainedComponent, ScrollBlock, Sheet,
	Tag,
	gfx::Vec2,
	sheet,
	top_layer::{Anchor, AnchorPlacement, DismissReason, InputTrap, KeyScope, LayerTier},
};

use super::{MENU_BLINK_MS, SUBMENU_DELAY_MS, popover::show_overlay};

/// The `data-component` identity of the retained [`Popup`] shell.
pub const POPUP_HOST: &str = "popup";

/// The [`Popup`] component sheet (`:host`/`::part`).
pub const POPUP_SHEET: Sheet = sheet!("kit-popup.css", "../../styles/popup.css");

/// Retained host for a document-native popup menu (`open_menu`).
pub struct Popup;

/// Props for mounting a retained [`Popup`].
#[derive(Clone, Debug)]
pub struct PopupProps {
	/// Where and how the popup is presented.
	pub place: PopupPlace,
	/// Menu items and presentation options.
	pub spec:  MenuSpec,
}

impl RetainedComponent for Popup {
	type Action = PopupAction;
	type Props<'a> = PopupProps;
	type State = PopupHandle;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((POPUP_HOST, &POPUP_SHEET));

	fn mount(doc: &mut Document, _parent: NodeId, props: PopupProps) -> (NodeId, PopupHandle) {
		let handle = open_menu(doc, props.place, &props.spec);
		(handle.root, handle)
	}

	fn patch(doc: &mut Document, _root: NodeId, state: &mut PopupHandle, props: PopupProps) {
		if let Some(placement) = props.place.place {
			doc.set_layer_anchor(state.root, Some(placement));
		}
	}
}

/// A canonical menu row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuRow {
	/// What the answer names (never empty).
	pub key:         String,
	/// The row's text.
	pub label:       String,
	/// An optional second line under the label.
	pub detail:      Option<String>,
	/// Keycaps drawn after the label (display only).
	pub keys:        Option<String>,
	/// A tooltip.
	pub title:       Option<String>,
	/// Shown dimmed and skipped by the keyboard.
	pub disabled:    bool,
	/// Drawn as destructive.
	pub danger:      bool,
	/// Choosing it leaves the menu open.
	pub keep_open:   bool,
	/// `Some` makes the row a checkbox (or radio) row.
	pub checked:     Option<bool>,
	/// A checked row uses radio semantics.
	pub radio:       bool,
	/// The radio group a checked row belongs to.
	pub radio_group: Option<String>,
	/// A pre-built leading visual (Document-owned), mounted in `.mi-lead`.
	pub lead:        Option<NodeId>,
	/// Pre-built trailing content (Document-owned), mounted in `.sub`.
	pub sub:         Option<NodeId>,
}

/// One item of a canonical menu.
///
/// App-typed content (an icon, an avatar, a slider) is *pre-built* by the
/// caller into a node and passed as a Document-owned slot (`lead`, `sub`,
/// `content`): the renderer re-parents its children, so the DOM is identical
/// to the caller mounting them in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItemSpec {
	/// A command row.
	Row(MenuRow),
	/// A row opening `items` beside it.
	Submenu {
		/// The row's own data.
		row:   MenuRow,
		/// The submenu's items.
		items: Vec<MenuItemSpec>,
	},
	/// A control row: `content` (pre-built, Document-owned) mounts inside the
	/// `.mi-row`.
	Control {
		/// The row's own data.
		row:     MenuRow,
		/// Whether the row shows its label (else `.bare`).
		labeled: bool,
		/// The pre-built control.
		content: Option<NodeId>,
	},
	/// A section heading.
	Section {
		/// The heading's text.
		label: String,
	},
	/// A separator line.
	Separator,
}

/// How a canonical menu is built.
#[derive(Clone, Debug)]
pub struct MenuSpec {
	/// The items, in order.
	pub items:           Vec<MenuItemSpec>,
	/// The row highlighted first: an index into the built rows (section
	/// titles and separators are not rows), taken on to the next enabled row.
	pub select:          Option<usize>,
	/// Extra classes on the root `.pop`.
	pub class:           Option<String>,
	/// The root's accessible name.
	pub label:           Option<String>,
	/// The menu never takes focus ([`super::Menu::keep_focus`]).
	pub unfocused:       bool,
	/// With no `select`, highlight and focus the first enabled row (a menu
	/// opened for the keyboard). Off, `select` alone decides the initial
	/// highlight and the menu itself takes focus: the kit
	/// [`Menu`](super::Menu)'s initial state.
	pub highlight_first: bool,
}

impl Default for MenuSpec {
	fn default() -> Self {
		Self {
			items:           Vec::new(),
			select:          None,
			class:           None,
			label:           None,
			unfocused:       false,
			highlight_first: true,
		}
	}
}

/// A confirmation alert's text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlertSpec {
	/// The question.
	pub title:          String,
	/// What follows from it, drawn under the title (may be empty).
	pub message:        String,
	/// The confirming button's label.
	pub confirm:        String,
	/// The cancelling button's label.
	pub cancel:         String,
	/// The confirming action is destructive.
	pub danger:         bool,
	/// Initial focus (and Return) go to Cancel rather than Confirm.
	pub default_cancel: bool,
}

/// Why a canonical menu is closing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuClose {
	/// A choice, a dismissal, Esc or focus leaving it: the menu answers
	/// [`PopupAction::MenuClosed`].
	Notify,
	/// The app closes it itself (its own command, or its chrome changing
	/// under it): no [`PopupAction::MenuClosed`] is emitted, exactly as a
	/// chosen row's own [`MenuHandle::close`](super::MenuHandle::close)
	/// leaves no notification.
	Silent,
}

/// What a popup answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PopupAction {
	/// The menu row with this key was chosen, or `""` when the menu was
	/// dismissed without a choice.
	Menu(String),
	/// The menu row with this key gained (`true`) or lost (`false`) the
	/// highlight.
	MenuHighlight(String, bool),
	/// The menu closed (after a choice or a dismissal).
	MenuClosed,
	/// The confirmation was accepted.
	Confirm,
	/// The confirmation was cancelled (its button, Esc or a dismissal).
	Cancel,
	/// The dimmed scope behind a dialog shell was pressed. The caller decides
	/// whether that dismisses the dialog or shakes it.
	BackdropPressed,
}

/// How a popup is presented.
#[derive(Clone, Copy, Debug)]
pub struct PopupPlace {
	/// The node the answer is emitted from. It must outlive the popup: the
	/// popup's logical owner.
	pub owner:   NodeId,
	/// The DOM parent the popup mounts under.
	pub home:    NodeId,
	/// The layer tier it is presented at.
	pub tier:    LayerTier,
	/// The input trap it takes.
	pub trap:    InputTrap,
	/// Where its box is placed (a menu beside its anchor or at a point).
	pub place:   Option<AnchorPlacement>,
	/// The control toggling the popup, exempt from outside dismissal.
	pub invoker: Option<NodeId>,
	/// The node a confined overlay is scoped to (never escaping its box).
	pub confine: Option<NodeId>,
}

/// A mounted popup.
#[derive(Clone, Copy, Debug)]
pub struct PopupHandle {
	/// The popup's root element.
	pub root:  NodeId,
	/// The node its answer is emitted from.
	pub owner: NodeId,
}

/// Focus to restore when the popup closes.
struct Restore(Option<NodeId>);

impl PopupHandle {
	/// Whether the popup is still mounted.
	pub fn is_open(self, doc: &Document) -> bool {
		doc.contains(self.root)
	}

	/// Closes the popup without answering it (the caller answers itself):
	/// focus goes back to whatever opened it.
	pub fn close_silent(self, doc: &mut Document) {
		if !doc.contains(self.root) {
			return;
		}
		let restore = doc.state::<Restore>(self.root).and_then(|r| r.0);
		let inside = doc
			.focused()
			.is_none_or(|f| doc.inclusive_ancestors(f).any(|a| a == self.root));
		doc.retire_top_layer(self.root);
		doc.remove(self.root);
		if inside && let Some(restore) = restore.filter(|&r| doc.contains(r)) {
			doc.focus(restore);
		}
	}

	/// Closes the popup and answers `action` from its owner. `defer` answers
	/// on the next turn, for a caller running inside a patch.
	pub fn close(self, doc: &mut Document, action: PopupAction, defer: bool) {
		if !doc.contains(self.root) {
			return;
		}
		self.close_silent(doc);
		let owner = self.owner;
		if defer {
			doc.after_for(owner, 0.0, move |doc| {
				doc.emit(owner, action);
			});
		} else {
			doc.emit(owner, action);
		}
	}
}

/// Presents a mounted overlay at its tier, trap and placement.
fn present(doc: &mut Document, root: NodeId, place: PopupPlace) {
	if let Some(placement) = place.place {
		doc.set_layer_anchor(root, Some(placement));
	}
	show_overlay(doc, root, place.confine, place.tier, place.trap);
	doc.set_layer_key_scope(root, KeyScope::Local);
}

/// The nodes of a mounted dialog shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DialogNodes {
	/// The `.mdl-layer`.
	pub layer:    NodeId,
	/// The `.mdl` card.
	pub card:     NodeId,
	/// The `.mdl-head` (the caller adds the icon, tabs and close button).
	pub head:     NodeId,
	/// The `.mdl-titles` block.
	pub titles:   NodeId,
	/// The title text node.
	pub title:    NodeId,
	/// The `.mdl-sub` text node.
	pub subtitle: NodeId,
	/// The `.mdl-body` (the caller fills it).
	pub body:     NodeId,
	/// The `.mdl-err` banner (the caller fills it).
	pub error:    NodeId,
	/// The `.mdl-foot`.
	pub foot:     NodeId,
	/// The `.mdl-lead` slot inside the foot (leading actions).
	pub lead:     NodeId,
}

/// How a dialog shell is built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DialogSpec<'a> {
	/// The title.
	pub title:    &'a str,
	/// The subtitle (`""` for none).
	pub subtitle: &'a str,
	/// The `.mdl` shape class (`mdl-sm`, `mdl-md`, `mdl-lg`); ignored for an
	/// alert.
	pub shape:    &'a str,
	/// An alert: `.mdl-alert`, `role=alertdialog`, no close button or body.
	pub alert:    bool,
	/// Destructive tone (`.danger`).
	pub danger:   bool,
}

/// Mounts a dialog shell under `place` and presents it at its tier and trap.
///
/// The caller adds the head's icon, tabs and close button, the foot's
/// buttons, the body content and the error text, and binds
/// [`PopupAction::BackdropPressed`] (a press on the dimmed scope) to its own
/// dismissal or shake. The presentation — the layer, the card, the head, the
/// titles, the body, the banner, the foot and its lead slot — is this one
/// renderer, shared by kit's [`Dialog`](super::Dialog) and by
/// [`show_alert`].
pub fn open_dialog(doc: &mut Document, place: PopupPlace, spec: &DialogSpec<'_>) -> DialogNodes {
	let layer = doc.create(Tag::Div);
	doc.add_class(layer, "mdl-layer");
	doc.toggle_class(layer, "alert", spec.alert);
	doc.set_attr(layer, "data-component", super::dialog::DIALOG_HOST);
	doc.append(place.home, layer);
	let card = doc.create(Tag::Div);
	doc.add_class(card, "mdl");
	if spec.alert {
		doc.add_class(card, "mdl-alert");
	} else if !spec.shape.is_empty() {
		doc.add_class(card, spec.shape);
	}
	doc.toggle_class(card, "danger", spec.danger);
	doc.set_attr(card, "part", "card");
	doc.set_attr(card, "role", if spec.alert { "alertdialog" } else { "dialog" });
	doc.set_attr(card, "aria-modal", "true");
	doc.set_attr(card, "aria-label", spec.title.to_owned());
	doc.set_attr(card, "tabindex", "-1");
	doc.append(layer, card);
	let head = doc.create(Tag::Header);
	doc.add_class(head, "mdl-head");
	doc.set_attr(head, "part", "head");
	doc.append(card, head);
	let titles = doc.create(Tag::Div);
	doc.add_class(titles, "mdl-titles");
	doc.append(head, titles);
	let title = doc.create(Tag::H2);
	doc.add_class(title, "mdl-t");
	doc.append_text(title, spec.title);
	doc.append(titles, title);
	let subtitle = doc.create(Tag::P);
	doc.add_class(subtitle, "mdl-sub");
	doc.append(titles, subtitle);
	if spec.subtitle.is_empty() {
		doc.set_attr(subtitle, "hidden", true);
	} else {
		doc.append_text(subtitle, spec.subtitle);
	}
	let body = doc.create(Tag::Div);
	doc.add_class(body, "mdl-body");
	doc.set_attr(body, "part", "body");
	doc.append(card, body);
	let error = doc.create(Tag::Div);
	doc.add_class(error, "mdl-err");
	doc.set_attr(error, "part", "error");
	doc.set_attr(error, "role", "alert");
	doc.set_attr(error, "hidden", true);
	doc.append(card, error);
	let foot = doc.create(Tag::Footer);
	doc.add_class(foot, "mdl-foot");
	doc.set_attr(foot, "part", "foot");
	doc.append(card, foot);
	let lead = doc.create(Tag::Div);
	doc.add_class(lead, "mdl-lead");
	doc.append(foot, lead);
	present(doc, layer, place);
	if let Some(invoker) = place.invoker {
		doc.set_layer_light_dismiss(layer, Some(invoker));
	}
	doc.on_event(layer, EventKind::PointerDown, move |doc: &mut Document, ev: &mut Event| {
		if ev.target == layer {
			ev.prevent();
			ev.stop();
			doc.emit(layer, PopupAction::BackdropPressed);
		}
	});
	DialogNodes { layer, card, head, titles, title, subtitle, body, error, foot, lead }
}

/// Answers `action` when a dismissal reaches `handle`'s root.
fn watch_dismiss(doc: &mut Document, handle: PopupHandle, action: PopupAction) {
	let root = handle.root;
	doc.on_event(root, EventKind::Dismiss, move |doc: &mut Document, ev: &mut Event| {
		if ev.target == root {
			ev.prevent();
			handle.close(doc, action.clone(), false);
		}
	});
}

/// One navigable row of a menu level.
struct MenuEntry {
	node:      NodeId,
	key:       String,
	label:     String,
	enabled:   bool,
	keep_open: bool,
	sub:       Option<Rc<MenuLevel>>,
}

/// One level of a menu: its top `.pop`, or a submenu's.
struct MenuLevel {
	root:    NodeId,
	entries: Vec<MenuEntry>,
	sel:     Cell<Option<usize>>,
	open:    Cell<Option<usize>>,
	parent:  RefCell<Option<(Weak<MenuLevel>, usize)>>,
	typed:   RefCell<super::TypeAhead>,
	top:     Rc<MenuTop>,
}

/// What every level of one menu shares.
struct MenuTop {
	root:      NodeId,
	unfocused: bool,
	confine:   Option<NodeId>,
}

/// Moves `holder`'s children into `target`, in order: the caller pre-builds
/// app-typed content in its own node and the renderer re-parents it, so the
/// DOM is as if the caller had mounted it in place.
fn adopt(doc: &mut Document, holder: NodeId, target: NodeId) {
	if holder == target || !doc.contains(holder) {
		return;
	}
	for child in doc.children(holder).to_vec() {
		doc.append(target, child);
	}
	// The caller's slot held nothing else: it goes once its children moved.
	doc.remove(holder);
}

/// A row's check column.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckSlot {
	/// No column: nothing in the level is checkable, the row has no label to
	/// align, or its lead stands there.
	Absent,
	/// The column without a mark.
	Empty,
	/// The column with the check mark.
	Marked,
}

/// Mounts a row's leading slots, so every label of a level shares one text
/// edge: the check's column, then the lead's in a level with `leads`.
fn lead_slots(
	doc: &mut Document,
	node: NodeId,
	check: CheckSlot,
	leads: bool,
	lead: Option<NodeId>,
) {
	if check != CheckSlot::Absent {
		let mark = doc.create(Tag::Span);
		doc.add_class(mark, "mi-ck");
		doc.set_attr(mark, "aria-hidden", "true");
		doc.set_attr(mark, "part", "mark");
		doc.append(node, mark);
		if check == CheckSlot::Marked {
			let glyph = super::Glyphs::of(doc).check;
			super::decorative_icon(doc, glyph, mark);
		}
	}
	if leads || lead.is_some() {
		let slot = doc.create(Tag::Span);
		doc.add_class(slot, "mi-lead");
		doc.set_attr(slot, "aria-hidden", "true");
		doc.set_attr(slot, "part", "lead");
		doc.append(node, slot);
		if let Some(lead) = lead {
			adopt(doc, lead, slot);
		}
	}
}

/// Emits `action` from the menu's root, where the caller's edge binding is.
fn signal(doc: &mut Document, top: &MenuTop, action: PopupAction) {
	doc.emit(top.root, action);
}

/// Builds one menu level under `root`, wiring its rows.
fn build(
	doc: &mut Document,
	root: NodeId,
	items: Vec<MenuItemSpec>,
	top: &Rc<MenuTop>,
) -> Rc<MenuLevel> {
	doc.set_attr(root, "role", "menu");
	doc.set_attr(root, "tabindex", "-1");
	let checks = items.iter().any(|i| match i {
		MenuItemSpec::Row(row) | MenuItemSpec::Submenu { row, .. } => row.checked.is_some(),
		_ => false,
	});
	// When any item has a leading visual, every labeled row keeps its column so
	// labels share one text edge. Visuals only control rows have stand in the
	// check's column if there is one: a control never has a check itself.
	let leads = items.iter().any(|i| match i {
		MenuItemSpec::Row(row) | MenuItemSpec::Submenu { row, .. } => row.lead.is_some(),
		MenuItemSpec::Control { row, labeled: true, .. } => !checks && row.lead.is_some(),
		_ => false,
	});
	let mut entries = Vec::new();
	let mut subs = Vec::new();
	let mut rows = Vec::new();
	for item in items {
		if let MenuItemSpec::Section { label } = item {
			let sec = doc.create(Tag::Div);
			doc.add_class(sec, "mi-sec");
			doc.set_attr(sec, "role", "presentation");
			doc.set_attr(sec, "part", "section");
			doc.append_text(sec, &label);
			// A press on a title neither chooses nor closes.
			doc.on_event(sec, EventKind::Click, |_: &mut Document, ev: &mut Event| ev.stop());
			doc.append(root, sec);
			continue;
		}
		if matches!(item, MenuItemSpec::Separator) {
			let sep = doc.create(Tag::Div);
			doc.add_class(sep, "sep");
			doc.set_attr(sep, "role", "separator");
			doc.set_attr(sep, "part", "separator");
			doc.append(root, sep);
			continue;
		}
		let (row, nested, content) = match item {
			MenuItemSpec::Row(row) => (row, None, None),
			MenuItemSpec::Submenu { row, items } => (row, Some(items), None),
			MenuItemSpec::Control { row, labeled, content } => (row, None, Some((labeled, content))),
			MenuItemSpec::Section { .. } | MenuItemSpec::Separator => unreachable!(),
		};
		let MenuRow {
			key,
			label,
			detail,
			keys,
			title,
			disabled,
			danger,
			keep_open,
			checked,
			radio,
			radio_group,
			lead,
			sub,
		} = row;
		if let Some((labeled, content)) = content {
			// A control row: a `.mi-row` group whose controls (the `sub` slot,
			// or the `content` slot a document-native caller builds) keep their
			// own clicks. It is not navigable — the arrow keys skip it and Tab
			// walks its controls — but leaving it ends the highlight.
			let node = doc.create(Tag::Div);
			doc.add_class(node, "mi-row");
			doc.toggle_class(node, "bare", !labeled);
			doc.set_attr(node, "role", "group");
			doc.set_attr(node, "part", "control");
			if !label.is_empty() {
				doc.set_attr(node, "aria-label", label.clone());
			}
			if let Some(reason) = title.filter(|t| !t.is_empty()) {
				doc.set_attr(node, "title", reason);
			}
			doc.append(root, node);
			// Unlabeled controls take the whole row: no label to align.
			let check = if checks && labeled && (leads || lead.is_none()) {
				CheckSlot::Empty
			} else {
				CheckSlot::Absent
			};
			lead_slots(doc, node, check, leads && labeled, lead);
			if let Some(detail) = detail {
				doc.add_class(node, "rich");
				super::menu_row_text(doc, node, &label, Some(&detail), &super::MenuTextClasses {
					text:   "mi-text",
					label:  "mi-label",
					detail: "mi-detail",
				});
			} else if labeled && !label.is_empty() {
				doc.append_text(node, &label);
			}
			if let Some(sub) = sub {
				let span = doc.create(Tag::Span);
				doc.add_class(span, "sub");
				doc.set_attr(span, "part", "sub");
				doc.append(node, span);
				adopt(doc, sub, span);
			}
			if danger {
				doc.add_class(node, "danger");
			}
			if disabled {
				doc.add_class(node, "dis");
				doc.set_attr(node, "aria-disabled", "true");
			}
			if let Some(content) = content {
				adopt(doc, content, node);
			}
			rows.push(node);
			continue;
		}
		let node = doc.create(Tag::Button);
		doc.add_class(node, "mi");
		doc.set_attr(node, "part", "row");
		doc.set_attr(node, "tabindex", "-1");
		doc.append(root, node);
		let role = match (checked, radio_group.as_deref()) {
			(Some(_), Some(group)) => {
				doc.set_attr(node, "data-radio", group.to_owned());
				"menuitemradio"
			},
			(Some(_), None) if radio => "menuitemradio",
			(Some(_), None) => "menuitemcheckbox",
			_ => "menuitem",
		};
		doc.set_attr(node, "role", role);
		if let Some(on) = checked {
			doc.toggle_class(node, "on", on);
			doc.set_attr(node, "aria-checked", if on { "true" } else { "false" });
		}
		doc.toggle_class(node, "danger", danger);
		if let Some(reason) = title.filter(|t| !t.is_empty()) {
			doc.set_attr(node, "title", reason);
		}
		let check = match checked {
			_ if !checks => CheckSlot::Absent,
			Some(true) => CheckSlot::Marked,
			_ => CheckSlot::Empty,
		};
		lead_slots(doc, node, check, leads, lead);
		if let Some(detail) = detail {
			doc.add_class(node, "rich");
			super::menu_row_text(doc, node, &label, Some(&detail), &super::MenuTextClasses {
				text:   "mi-text",
				label:  "mi-label",
				detail: "mi-detail",
			});
		} else {
			doc.append_text(node, &label);
		}
		if let Some(sub) = sub {
			let span = doc.create(Tag::Span);
			doc.add_class(span, "sub");
			doc.set_attr(span, "part", "sub");
			doc.append(node, span);
			adopt(doc, sub, span);
		} else if let Some(keys) = &keys {
			let caps = super::kbd::written_caps(keys);
			if !caps.is_empty() {
				let span = doc.create(Tag::Span);
				doc.add_class(span, "sub");
				doc.add_class(span, "kbds");
				doc.add_class(span, "plain");
				doc.set_attr(span, "aria-hidden", "true");
				doc.set_attr(span, "part", "keys");
				doc.append(node, span);
				super::kbd::fill(doc, span, &caps, false, true);
			}
		}
		if disabled {
			doc.add_class(node, "dis");
			doc.set_attr(node, "aria-disabled", "true");
		}
		// As in a native menu, choosing a row leaves the document selection
		// alone, so Copy still finds the text. A finger still scrolls a menu
		// taller than its room.
		doc.on_event(node, EventKind::PointerDown, move |doc: &mut Document, ev: &mut Event| {
			ev.prevent();
			if doc.user_scrollable(root)[1] {
				doc.let_press_pan(root);
			}
		});
		let index = entries.len();
		let child = nested.map(|items| {
			doc.add_class(node, "has-sub");
			doc.set_attr(node, "aria-haspopup", "menu");
			doc.set_attr(node, "aria-expanded", "false");
			let arrow = doc.create(Tag::Span);
			doc.add_class(arrow, "mi-arrow");
			doc.set_attr(arrow, "part", "arrow");
			let glyph = super::Glyphs::of(doc).chev_r;
			super::decorative_icon(doc, glyph, arrow);
			doc.append(node, arrow);
			let pop = doc.create(Tag::Div);
			doc.add_class(pop, "pop");
			doc.add_class(pop, "mi-subpop");
			doc.set_attr(pop, "aria-label", label.clone());
			doc.set_attr(pop, "hidden", true);
			doc.append(root, pop);
			let level = build(doc, pop, items, top);
			subs.push((Rc::clone(&level), index));
			level
		});
		entries.push(MenuEntry { node, key, label, enabled: !disabled, keep_open, sub: child });
	}
	let level = Rc::new(MenuLevel {
		root,
		entries,
		sel: Cell::new(None),
		open: Cell::new(None),
		parent: RefCell::new(None),
		typed: RefCell::new(super::TypeAhead::new()),
		top: Rc::clone(top),
	});
	// Submenus hang outside the box: a scrolling `.pop` must not clip them.
	doc.toggle_class(root, "has-subs", !subs.is_empty());
	for (sub, index) in subs {
		*sub.parent.borrow_mut() = Some((Rc::downgrade(&level), index));
	}
	if rows.len() > 1 {
		super::Slider::align_column(doc, root, ":scope > .mi-row .sld-v[data-steps]");
	}
	wire(doc, &level, &rows);
	level
}

/// Installs a level's pointer and key handlers (`rows`: its control rows).
fn wire(doc: &mut Document, level: &Rc<MenuLevel>, rows: &[NodeId]) {
	for &row in rows {
		for kind in [EventKind::PointerEnter, EventKind::FocusIn] {
			let l = Rc::clone(level);
			doc.on_event(row, kind, move |doc: &mut Document, _: &mut Event| {
				unhighlight(doc, &l);
			});
		}
	}
	for (i, entry) in level.entries.iter().enumerate() {
		let node = entry.node;
		if !entry.enabled {
			// Neither chooses nor closes.
			doc.on_event(node, EventKind::Click, |_: &mut Document, ev: &mut Event| ev.stop());
			continue;
		}
		let l = Rc::clone(level);
		doc.on_event(node, EventKind::PointerEnter, move |doc: &mut Document, _: &mut Event| {
			hover(doc, &l, i);
		});
		// The row keeps the click to itself: it opens its submenu or answers
		// its key (and closes the menu), never the card's own handler.
		let l = Rc::clone(level);
		doc.on_event(node, EventKind::Click, move |doc: &mut Document, ev: &mut Event| {
			ev.stop();
			choose(doc, &l, i, false);
		});
	}
	// Focus stays in the level under Tab, going through its rows' controls.
	doc.set_focus_boundary(level.root, true);
	let l = Rc::clone(level);
	doc.on_event(level.root, EventKind::KeyDown, move |doc: &mut Document, ev: &mut Event| {
		// Keys belong to the level holding focus; a submenu's unhandled keys
		// bubble through its parent's `.pop` untouched.
		if doc.closest(ev.target, ".pop") != Some(l.root) || ev.mods.primary || ev.mods.secondary {
			return;
		}
		let Some(key) = ev.key else {
			return;
		};
		if key == Key::Tab {
			// The level's focus boundary moves it.
			return;
		}
		if key_down(doc, &l, key) {
			ev.prevent();
			ev.stop();
		}
	});
}

/// Handles `key` on `level`; returns whether it was one of the menu's keys.
fn key_down(doc: &mut Document, level: &Rc<MenuLevel>, key: Key) -> bool {
	let enabled: Vec<bool> = level.entries.iter().map(|e| e.enabled).collect();
	let sel = level.sel.get();
	match key {
		Key::Down | Key::Up => {
			let next = crate::step(&enabled, sel, key == Key::Down);
			close_sub(doc, level);
			highlight(doc, level, next);
		},
		Key::Home | Key::End => {
			let next = crate::step(&enabled, None, key == Key::Home);
			close_sub(doc, level);
			highlight(doc, level, next);
		},
		Key::Right => {
			if let Some(i) = sel.filter(|&i| level.entries[i].sub.is_some()) {
				open_sub(doc, level, i, true);
			}
		},
		Key::Left => {
			back_to_parent(doc, level);
		},
		Key::Escape => {
			if !back_to_parent(doc, level) {
				close_menu(doc, level.top.root, None, MenuClose::Notify);
			}
		},
		Key::Enter | Key::Space => {
			if let Some(i) = sel {
				choose(doc, level, i, true);
			}
		},
		Key::Char(c) => {
			let now = doc.now;
			let found = {
				let mut typed = level.typed.borrow_mut();
				typed.push(c, now);
				let entries = &level.entries;
				typed.find(entries.len(), sel.unwrap_or(0), |i| {
					if entries[i].enabled {
						entries[i].label.as_str()
					} else {
						""
					}
				})
			};
			if found.is_some() {
				close_sub(doc, level);
				highlight(doc, level, found);
			}
		},
		_ => return false,
	}
	true
}

/// Closes `level` when it is a submenu, highlighting its row in the parent;
/// returns whether it was one.
fn back_to_parent(doc: &mut Document, level: &Rc<MenuLevel>) -> bool {
	let parent = level
		.parent
		.borrow()
		.as_ref()
		.and_then(|(p, i)| Some((p.upgrade()?, *i)));
	let Some((parent, index)) = parent else {
		return false;
	};
	close_sub(doc, &parent);
	highlight(doc, &parent, Some(index));
	true
}

/// Chooses entry `i`: opens its submenu (on its first row when `keys` chose
/// it), or answers its key and closes the menu (unless the row keeps it
/// open).
fn choose(doc: &mut Document, level: &Rc<MenuLevel>, i: usize, keys: bool) {
	let Some(entry) = level.entries.get(i) else {
		return;
	};
	if !entry.enabled {
		return;
	}
	if entry.sub.is_some() {
		open_sub(doc, level, i, keys);
		return;
	}
	let (node, key, keep_open) = (entry.node, entry.key.clone(), entry.keep_open);
	if keep_open {
		signal(doc, &level.top, PopupAction::Menu(key));
		return;
	}
	// The menu is `.choosing` while the choice's answer runs: an edge binding
	// that closes the menu it sits in starts this exit instead.
	if doc.contains(level.top.root) {
		doc.add_class(level.top.root, "choosing");
	}
	signal(doc, &level.top, PopupAction::Menu(key));
	close_menu(doc, level.top.root, Some(node), MenuClose::Notify);
}

/// The pointer entered entry `i`: highlights it and, once it has rested there
/// for [`SUBMENU_DELAY_MS`], opens its submenu or closes a sibling's.
fn hover(doc: &mut Document, level: &Rc<MenuLevel>, i: usize) {
	if level.sel.get() == Some(i) && doc.focused() == Some(level.entries[i].node) {
		return;
	}
	highlight(doc, level, Some(i));
	if level.open.get() == Some(i) {
		return;
	}
	let l = Rc::clone(level);
	doc.after_for(level.root, SUBMENU_DELAY_MS, move |doc| {
		// Gone, or fading after a choice made while the pointer rested.
		if !menu_is_open(doc, l.top.root) || l.sel.get() != Some(i) || l.open.get() == Some(i) {
			return;
		}
		close_sub(doc, &l);
		if l.entries[i].sub.is_some() {
			open_sub(doc, &l, i, false);
		}
	});
}

/// Moves the highlight (`.sel`) of `level` to entry `to` and focuses it (the
/// level's `.pop` itself for none), unless the menu leaves focus where it is.
fn highlight(doc: &mut Document, level: &MenuLevel, to: Option<usize>) {
	let was = level.sel.get();
	if let Some(old) = was {
		doc.remove_class(level.entries[old].node, "sel");
	}
	level.sel.set(to);
	if was != to {
		lit(doc, level, was, false);
		lit(doc, level, to, true);
	}
	let focus = !level.top.unfocused;
	match to {
		Some(i) => {
			let node = level.entries[i].node;
			doc.add_class(node, "sel");
			if focus {
				doc.focus(node);
			}
			doc.scroll_into_view(node, ScrollBlock::Nearest);
		},
		None if focus => doc.focus(level.root),
		None => {},
	}
}

/// Takes the highlight off `level`'s entries, leaving focus where it is.
fn unhighlight(doc: &mut Document, level: &MenuLevel) {
	if let Some(old) = level.sel.take() {
		doc.remove_class(level.entries[old].node, "sel");
		lit(doc, level, Some(old), false);
	}
}

/// Tells the edge that entry `i` gained (`on`) or lost the highlight.
fn lit(doc: &mut Document, level: &MenuLevel, i: Option<usize>, on: bool) {
	if let Some(entry) = i.and_then(|i| level.entries.get(i)) {
		signal(doc, &level.top, PopupAction::MenuHighlight(entry.key.clone(), on));
	}
}

/// Opens the submenu of entry `i` beside it (right, or left without room),
/// closing any other; `first` highlights its first row (keyboard).
fn open_sub(doc: &mut Document, level: &Rc<MenuLevel>, i: usize, first: bool) {
	let Some(sub) = level.entries[i].sub.clone() else {
		return;
	};
	if level.open.get() != Some(i) {
		close_sub(doc, level);
	}
	let opener = level.entries[i].node;
	doc.remove_attr(sub.root, "hidden");
	super::Slider::resize_column(doc, sub.root);
	doc.set_attr(opener, "aria-expanded", "true");
	doc.add_class(opener, "open");
	level.open.set(Some(i));
	place_sub(doc, level.root, opener, sub.root, level.top.confine);
	if level.sel.get() != Some(i) {
		highlight(doc, level, Some(i));
	}
	if first {
		let enabled: Vec<bool> = sub.entries.iter().map(|e| e.enabled).collect();
		highlight(doc, &sub, crate::step(&enabled, None, true));
	}
}

/// Closes `level`'s open submenu (and its own, recursively).
fn close_sub(doc: &mut Document, level: &MenuLevel) {
	let Some(i) = level.open.take() else {
		return;
	};
	let opener = level.entries[i].node;
	doc.set_attr(opener, "aria-expanded", "false");
	doc.remove_class(opener, "open");
	if let Some(sub) = &level.entries[i].sub {
		close_sub(doc, sub);
		if let Some(s) = sub.sel.take() {
			doc.remove_class(sub.entries[s].node, "sel");
		}
		doc.hide_top_layer(sub.root);
		doc.set_attr(sub.root, "hidden", true);
	}
	// Focus left in the closed submenu returns to its row.
	if doc.focused().is_some_and(|f| {
		doc.closest(f, ".pop") != Some(level.root)
			&& doc.inclusive_ancestors(f).any(|a| a == level.root)
	}) {
		doc.focus(opener);
	}
}

/// Presents submenu `pop` (a layer of its own, its DOM still under its parent
/// `.pop`) beside `opener`: past the parent card's right edge, else its left,
/// its first row level with the opener, kept in the window. Reads the last
/// layout only.
fn place_sub(
	doc: &mut Document,
	parent: NodeId,
	opener: NodeId,
	pop: NodeId,
	confine: Option<NodeId>,
) {
	use stencil_ui::{
		PxRect,
		gfx::{Rect, Vec2},
		placement::{Overflow, Side},
		top_layer::{Anchor, AnchorPlacement, AnchorSizing},
	};
	let left = doc.offset_in(opener, parent).x;
	let (card, row) = (doc.box_size(parent), doc.box_size(opener));
	let span = PxRect::new(Rect::new(-left, 0.0, card.w, row.h));
	let z = doc.current_zoom(pop);
	show_overlay(doc, pop, confine, LayerTier::Menu, InputTrap::None);
	doc.set_layer_anchor_sizing(
		pop,
		Some(AnchorPlacement {
			// The first row's inset above it.
			anchor: Anchor::Local { node: opener, rect: span, offset: Vec2::new(0.0, -6.0) },
			prefer: Side::Right,
			gap:    -4.0 * z,
			margin: 8.0,
		}),
		AnchorSizing::Fixed(Overflow::Flip),
	);
}

/// Whether a canonical menu rooted at `root` is open: drawn, and not leaving.
pub fn menu_is_open(doc: &Document, root: NodeId) -> bool {
	doc.contains(root) && !doc.has_class(root, "closing")
}

/// Closes the menu rooted at `root`: as a dismissal (no choice), or after
/// choosing `row` (which blinks once, then the card fades). No-op once
/// closed or leaving, except that a leaving menu already `.choosing` starts
/// that exit. `close` decides whether the close answers
/// [`PopupAction::MenuClosed`]: [`MenuClose::Silent`] for an app closing its
/// own menu.
pub fn close_menu(doc: &mut Document, root: NodeId, row: Option<NodeId>, close: MenuClose) {
	if !doc.contains(root) {
		return;
	}
	if doc.has_class(root, "closing") && !doc.has_class(root, "choosing") {
		return;
	}
	doc.remove_class(root, "choosing");
	retire_menu(doc, root, close);
	let Some(row) = row.filter(|&r| doc.contains(r)) else {
		remove_after_exit(doc, root);
		return;
	};
	doc.add_class(row, "chosen");
	doc.add_class(root, "chose");
	// A custom exit can keep playing its entrance during the blink, then turn
	// around from wherever it got to: its exit starts after it.
	doc.add_class(root, "blinking");
	doc.after_for(root, MENU_BLINK_MS, move |doc| {
		if doc.contains(root) {
			doc.remove_class(root, "blinking");
			remove_after_exit(doc, root);
		}
	});
}

/// Closes the menu for the app and leaves it drawn (`.closing`, `inert`): off
/// the Escape stack and the light dismissal, hits passing through to what is
/// under it, focus back where it was. Answers [`PopupAction::MenuClosed`]
/// only when `close` notifies.
fn retire_menu(doc: &mut Document, root: NodeId, close: MenuClose) {
	if !doc.contains(root) || doc.has_class(root, "closing") {
		return;
	}
	// Open submenus are layers of their own: they go at once, the card plays
	// the exit.
	let mut stack = doc.children(root).to_vec();
	while let Some(n) = stack.pop() {
		if doc.has_class(n, "pop") && doc.attr(n, "hidden").is_none() {
			doc.hide_top_layer(n);
			doc.set_attr(n, "hidden", true);
		}
		stack.extend_from_slice(doc.children(n));
	}
	let restore = doc.state::<Restore>(root).and_then(|r| r.0);
	let inside = doc
		.focused()
		.is_none_or(|f| doc.inclusive_ancestors(f).any(|a| a == root));
	doc.retire_top_layer(root);
	doc.add_class(root, "closing");
	doc.set_attr(root, "inert", true);
	if inside {
		match restore.filter(|&r| doc.contains(r)) {
			Some(restore) => doc.focus(restore),
			// Nothing to give the keys back to: they leave the menu all the
			// same.
			None => doc.blur(),
		}
	}
	if matches!(close, MenuClose::Notify) {
		doc.emit(root, PopupAction::MenuClosed);
	}
}

/// Removes the retired menu once its `.closing` exit ends.
fn remove_after_exit(doc: &mut Document, root: NodeId) {
	doc.exit_then(root, ExitTransition::class("closing"), move |doc| {
		if doc.contains(root) {
			doc.remove(root);
		}
	});
}

/// Opens the menu `spec` under `place`, focused on the row `spec.select`
/// names (else, with [`MenuSpec::highlight_first`], the first enabled one).
/// Answers [`PopupAction::Menu`] (a choice), [`PopupAction::MenuHighlight`]
/// (a row's highlight) and [`PopupAction::MenuClosed`] (every close), all
/// emitted from its root.
pub fn open_menu(doc: &mut Document, place: PopupPlace, spec: &MenuSpec) -> PopupHandle {
	let point = place.place.and_then(|p| match p.anchor {
		Anchor::Point(point) => Some(point),
		_ => None,
	});
	mount_menu(doc, place, spec, point)
}

/// Mounts a menu whose pointer anchor may be placed separately by its caller.
pub(super) fn mount_menu(
	doc: &mut Document,
	place: PopupPlace,
	spec: &MenuSpec,
	point: Option<Vec2>,
) -> PopupHandle {
	// A menu opened at the press or by its invoker can take that release;
	// a menu opened elsewhere must not steal an unrelated drag.
	let tracks_press = doc.input().pressed_pointer().is_some_and(|(_, pos)| {
		point == Some(pos)
			|| place.invoker.is_some_and(|invoker| {
				doc.input().press_target().is_some_and(|target| {
					doc.contains(target) && doc.inclusive_ancestors(target).any(|n| n == invoker)
				})
			})
	});
	let root = doc.create(Tag::Div);
	doc.add_class(root, "pop");
	doc.set_attr(root, "part", "pop");
	if let Some(class) = &spec.class {
		for c in class.split_whitespace() {
			doc.add_class(root, c);
		}
	}
	if let Some(label) = &spec.label {
		doc.set_attr(root, "aria-label", label.clone());
	}
	doc.append(place.home, root);
	doc.set_state(root, Restore(doc.focused()));
	let handle = PopupHandle { root, owner: place.owner };
	doc.attach_component::<Popup>(root, handle);
	let top = Rc::new(MenuTop { root, unfocused: spec.unfocused, confine: place.confine });
	let level = build(doc, root, spec.items.clone(), &top);
	if spec.unfocused {
		// Nor does a press on its card take it.
		doc.set_attr(root, "data-preserve-focus", "");
	}
	present(doc, root, place);
	// A context menu has no invoker to exempt, but still dismisses outside.
	doc.set_layer_light_dismiss(root, place.invoker);
	let enabled: Vec<bool> = level.entries.iter().map(|e| e.enabled).collect();
	let first = spec
		.select
		.and_then(|i| enabled.iter().skip(i).position(|&n| n).map(|at| at + i))
		.or_else(|| {
			if spec.highlight_first {
				crate::step(&enabled, None, true)
			} else {
				None
			}
		});
	if let Some(i) = first {
		highlight(doc, &level, Some(i));
	} else if !spec.unfocused {
		doc.focus(root);
	}
	// A click inside (on no row, or on one that does not stop it) closes the
	// menu with the row it hit.
	let t = Rc::clone(&top);
	doc.on_event(root, EventKind::Click, move |doc: &mut Document, ev: &mut Event| {
		ev.stop();
		let item = if doc.contains(ev.target) {
			doc.closest(ev.target, ".mi")
		} else {
			None
		};
		close_menu(doc, t.root, item, MenuClose::Notify);
	});
	// Focus moving elsewhere without a press (Tab out, a shortcut focusing a
	// pane) closes it too; focus returning to where it was or to the invoker
	// is the menu's own closing or the invoker's toggle.
	let restore = doc.state::<Restore>(root).and_then(|r| r.0);
	let invoker = place.invoker;
	let t = Rc::clone(&top);
	doc.on_event(root, EventKind::FocusOut, move |doc: &mut Document, _: &mut Event| {
		if !menu_is_open(doc, t.root) {
			return;
		}
		let stays = doc.focused().is_some_and(|to| {
			Some(to) == restore
				|| doc
					.inclusive_ancestors(to)
					.any(|a| a == t.root || Some(a) == invoker)
		});
		if !stays {
			close_menu(doc, t.root, None, MenuClose::Notify);
		}
	});
	// Outside input crosses the whole menu's boundary. Escape instead
	// backs out of the focused level, one submenu at a time.
	let levels = Rc::clone(&level);
	doc.on_event(root, EventKind::Dismiss, move |doc: &mut Document, ev: &mut Event| {
		let Some(target) = find_level(&levels, ev.target) else {
			return;
		};
		ev.prevent();
		if ev.dismiss_reason == DismissReason::Light {
			close_menu(doc, levels.root, None, MenuClose::Notify);
			return;
		}
		let active = doc
			.focused()
			.and_then(|f| doc.closest(f, ".pop"))
			.and_then(|root| find_level(&levels, root))
			.unwrap_or(target);
		key_down(doc, &active, Key::Escape);
	});
	if tracks_press {
		doc.track_mouse_release(root, move |doc, hit| {
			if menu_is_open(doc, root)
				&& let Some(row) = doc.closest(hit, ".mi")
				&& let Some(pop) = doc.parent(row)
				&& let Some(level) = find_level(&level, pop)
				&& let Some(i) = level.entries.iter().position(|entry| entry.node == row)
			{
				choose(doc, &level, i, false);
			}
		});
	}
	handle
}

/// Finds the mounted level rooted at `root`, depth first.
fn find_level(level: &Rc<MenuLevel>, root: NodeId) -> Option<Rc<MenuLevel>> {
	if level.root == root {
		return Some(Rc::clone(level));
	}
	level
		.entries
		.iter()
		.filter_map(|entry| entry.sub.as_ref())
		.find_map(|sub| find_level(sub, root))
}

/// Shows a modal confirmation alert under `place`. Answers
/// [`PopupAction::Confirm`] or [`PopupAction::Cancel`].
pub fn show_alert(doc: &mut Document, place: PopupPlace, alert: &AlertSpec) -> PopupHandle {
	let restore = doc.focused();
	let spec = DialogSpec {
		title:    &alert.title,
		subtitle: &alert.message,
		shape:    "",
		alert:    true,
		danger:   alert.danger,
	};
	let nodes = open_dialog(doc, place, &spec);
	doc.set_state(nodes.layer, Restore(restore));
	let handle = PopupHandle { root: nodes.layer, owner: place.owner };
	let cancel = doc.create(Tag::Button);
	for class in ["btn", "sm", "mdl-cancel"] {
		doc.add_class(cancel, class);
	}
	doc.append_text(cancel, &alert.cancel);
	doc.append(nodes.foot, cancel);
	let confirm = doc.create(Tag::Button);
	for class in ["btn", "sm", "accent", "mdl-go"] {
		doc.add_class(confirm, class);
	}
	if alert.danger {
		doc.add_class(confirm, "bad");
	}
	doc.append_text(confirm, &alert.confirm);
	doc.append(nodes.foot, confirm);
	let default = if alert.default_cancel {
		PopupAction::Cancel
	} else {
		PopupAction::Confirm
	};
	doc.focus(if alert.default_cancel {
		cancel
	} else {
		confirm
	});
	for (button, action) in [(cancel, PopupAction::Cancel), (confirm, PopupAction::Confirm)] {
		doc.on_event(button, EventKind::Click, move |doc: &mut Document, ev: &mut Event| {
			ev.stop();
			handle.close(doc, action.clone(), false);
		});
	}
	let fallback = default;
	doc.on_event(nodes.layer, EventKind::KeyDown, move |doc: &mut Document, ev: &mut Event| {
		match ev.key {
			Some(Key::Escape) => handle.close(doc, PopupAction::Cancel, false),
			// A focused button answers Return itself.
			Some(Key::Enter) if doc.node(ev.target).tag() != Some(Tag::Button) => {
				handle.close(doc, fallback.clone(), false);
			},
			_ => return,
		}
		ev.prevent();
		ev.stop();
	});
	watch_dismiss(doc, handle, PopupAction::Cancel);
	handle
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	use super::*;

	thread_local! {
		static LOG: RefCell<Vec<PopupAction>> = const { RefCell::new(Vec::new()) };
	}

	fn log_action(_doc: &mut Document, _node: NodeId, action: &PopupAction) -> bool {
		LOG.with(|log| log.borrow_mut().push(action.clone()));
		true
	}

	fn menu_place(owner: NodeId) -> PopupPlace {
		PopupPlace {
			owner,
			home: owner,
			tier: LayerTier::Menu,
			trap: InputTrap::None,
			place: None,
			invoker: None,
			confine: None,
		}
	}

	fn alert_place(owner: NodeId) -> PopupPlace {
		PopupPlace {
			owner,
			home: owner,
			tier: LayerTier::Modal,
			trap: InputTrap::Modal,
			place: None,
			invoker: None,
			confine: None,
		}
	}

	/// A menu answers its choice at its owner as a typed action and tears
	/// itself down.
	#[test]
	fn a_menu_answers_its_choice_at_the_owner() {
		LOG.with(|log| log.borrow_mut().clear());
		let mut doc = Document::new();
		doc.set_viewport(320.0, 200.0, 1.0);
		let body = doc.body();
		doc.receive_action::<PopupAction>(body, log_action);
		let spec = MenuSpec {
			items: vec![
				MenuItemSpec::Row(MenuRow {
					key: "open".into(),
					label: "Open".into(),
					..MenuRow::default()
				}),
				MenuItemSpec::Separator,
			],
			..MenuSpec::default()
		};
		let handle = open_menu(&mut doc, menu_place(body), &spec);
		assert!(handle.is_open(&doc));
		assert!(doc.has_class(handle.root, "pop"));
		handle.close(&mut doc, PopupAction::Menu("open".into()), false);
		assert!(!handle.is_open(&doc), "the menu is gone");
		assert_eq!(LOG.with(|log| log.borrow().clone()), [
			PopupAction::MenuHighlight("open".into(), true),
			PopupAction::Menu("open".into())
		]);
	}

	/// A confirmation answers cancel and tears itself down, building the kit
	/// alert shell.
	#[test]
	fn an_alert_answers_cancel_and_tears_down() {
		LOG.with(|log| log.borrow_mut().clear());
		let mut doc = Document::new();
		doc.set_viewport(320.0, 200.0, 1.0);
		let body = doc.body();
		doc.receive_action::<PopupAction>(body, log_action);
		let alert = AlertSpec {
			title:          "Discard changes?".into(),
			message:        "They cannot be recovered.".into(),
			confirm:        "Discard".into(),
			cancel:         "Keep".into(),
			danger:         true,
			default_cancel: true,
		};
		let handle = show_alert(&mut doc, alert_place(body), &alert);
		assert!(doc.has_class(handle.root, "mdl-layer"));
		assert!(doc.has_class(handle.root, "alert"));
		handle.close(&mut doc, PopupAction::Cancel, false);
		assert!(!handle.is_open(&doc), "the alert is gone");
		assert_eq!(LOG.with(|log| log.borrow().clone()), [PopupAction::Cancel]);
	}

	/// A dialog shell builds the shared card structure and answers a press on
	/// the dimmed scope with the typed backdrop action at its layer.
	#[test]
	fn a_dialog_shell_answers_a_backdrop_press_at_its_layer() {
		LOG.with(|log| log.borrow_mut().clear());
		let mut doc = Document::new();
		doc.set_viewport(320.0, 200.0, 1.0);
		let body = doc.body();
		doc.receive_action::<PopupAction>(body, log_action);
		let nodes = open_dialog(&mut doc, alert_place(body), &DialogSpec {
			title: "Rename",
			shape: "mdl-md",
			..DialogSpec::default()
		});
		assert!(doc.has_class(nodes.layer, "mdl-layer"));
		assert!(doc.has_class(nodes.card, "mdl"));
		assert_eq!(doc.parent(nodes.head), Some(nodes.card));
		assert_eq!(doc.parent(nodes.foot), Some(nodes.card));
		doc.emit(nodes.layer, PopupAction::BackdropPressed);
		assert!(LOG.with(|log| log.borrow().contains(&PopupAction::BackdropPressed)));
	}
}

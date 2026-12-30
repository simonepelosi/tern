//! The Elements panel.
//!
//! The virtualized DOM tree (Chrome's look: disclosure triangles, syntax
//! colors, `…` for collapsed children, badges, the selected row's `== $0`),
//! inline attribute and text editors, the context menu, the search bar (⌘F)
//! and breadcrumbs; and the sidebar's Layout, Event Listeners and Properties
//! panes.
//!
//! Keys on the tree: ↑↓ Home End `PageUp` `PageDown` move, ← / → collapse and
//! expand (or step to the parent / first child), ⌥→ expands recursively, ⏎
//! edits the first attribute, Delete / Backspace removes, H hides, ⌘Z / ⇧⌘Z
//! undo and redo, ⌥↑ / ⌥↓ move the element, ⌘F finds, Esc closes the search
//! or the editor.

use std::rc::Rc;

use stencil_icons::Icon;
use stencil_kit::{
	Empty, EmptySize, FieldAction, FieldHandle, InlineEdit, InlineEditAction, SearchField,
	Selection, TreeDriver, TreeNav, TreeNavAction, TreeNavRow, TreeNodes, TreeSelectMode,
	decorative_icon,
	popup::{MenuItemSpec, MenuRow, MenuSpec},
	rows::VirtualList,
};
use stencil_ui::{Document, Event, EventKind, Key, NodeId, PointerButton, Tag, css::Property, ui};

use super::{Badges, Copy, Crumb, Request as R, Row, RowKind, STATES};
use crate::{
	console,
	link::{Highlight, Request, Shared, SideTab, Tab},
	view::{FrontState, Hosts, with_front},
};

/// Row pitch in CSS px.
const ROW: f32 = 20.0;

/// Indent per level in CSS px.
const INDENT: f32 = 14.0;

/// What a mounted tree row last showed.
pub struct Slot {
	/// The tree element owning this row (for active-descendant IDs).
	tree:   NodeId,
	/// The disclosure triangle.
	tw:     NodeId,
	/// The markup.
	line:   NodeId,
	/// The badges.
	badges: NodeId,
	/// The row and whether it was selected, as last written.
	shown:  Option<(Row, bool, bool)>,
}

/// Builds a row's children.
fn create_row(ui: &mut Document, node: NodeId, tree: NodeId) -> Slot {
	ui.add_class(node, "dt-el-row");
	ui.set_attr(node, "role", "treeitem");
	let tw = ui.create(Tag::Span);
	ui.add_class(tw, "dt-el-tw");
	ui.set_attr(tw, "aria-hidden", "true");
	ui.append(node, tw);
	decorative_icon(ui, Icon::ChevR, tw);
	let line = ui.create(Tag::Span);
	ui.add_class(line, "dt-el-line");
	ui.append(node, line);
	let badges = ui.create(Tag::Span);
	ui.add_class(badges, "dt-el-badges");
	ui.append(node, badges);
	let sel = ui.create(Tag::Span);
	ui.add_class(sel, "dt-el-sel");
	ui.set_attr(sel, "aria-hidden", "true");
	ui.append_text(sel, "== $0");
	ui.append(node, sel);
	Slot { tree, tw, line, badges, shown: None }
}

/// Shows published row `row` in `node`.
fn fill_row(ui: &mut Document, node: NodeId, slot: &mut Slot, row: usize) {
	let Some(link) = ui.state::<Shared>(ui.root()).cloned() else {
		return;
	};
	let link = link.borrow();
	let m = &link.model;
	let Some(r) = m.elements.rows.get(row) else {
		return;
	};
	let selected = m.selected == Some(r.node) && r.kind != RowKind::Close;
	let outlined = m.elements.overlays.contains(&r.node);
	if slot
		.shown
		.as_ref()
		.is_some_and(|(s, sel, o)| s == r && *sel == selected && *o == outlined)
	{
		return;
	}
	ui.style(node)
		.set(Property::PaddingLeft, 6.0 + f32::from(r.depth) * INDENT);
	ui.set_attr(node, "aria-level", u32::from(r.depth) + 1);
	ui.set_attr(node, "aria-selected", if selected { "true" } else { "false" });
	if r.has_children && r.kind == RowKind::Open {
		ui.set_attr(node, "aria-expanded", if r.open { "true" } else { "false" });
	} else {
		ui.remove_attr(node, "aria-expanded");
	}
	ui.toggle_class(node, "sel", selected);
	ui.toggle_class(node, "dim", r.hidden);
	ui.toggle_class(node, "close", r.kind == RowKind::Close);
	ui.toggle_class(slot.tw, "on", r.kind == RowKind::Open && r.has_children);
	ui.toggle_class(slot.tw, "open", r.open);
	ui.set_attr(node, "id", format!("tree-{:?}-{row}", slot.tree));
	markup(ui, slot.line, r);
	sync_badges(ui, slot.badges, r, outlined);
	slot.shown = Some((r.clone(), selected, outlined));
}

/// Appends a span with `class` and `text` to `parent`.
fn span(ui: &mut Document, parent: NodeId, class: &str, text: &str) -> NodeId {
	let s = ui.create(Tag::Span);
	if !class.is_empty() {
		ui.add_class(s, class);
	}
	ui.append_text(s, text);
	ui.append(parent, s);
	s
}

#[derive(Clone, Debug)]
enum ElemAction {
	Highlight(Option<Highlight>),
	Select(NodeId),
	Reveal(NodeId),
	LayoutOverlay(NodeId, bool),
	ListenerAncestors(bool),
	RemoveListeners(NodeId, EventKind),
	Copy(String),
}

struct MarkupSpan {
	class: &'static str,
	text:  String,
	attrs: Vec<(&'static str, String)>,
}

fn markup_spans(r: &Row) -> Vec<MarkupSpan> {
	let mut out = Vec::new();
	match r.kind {
		RowKind::Text => {
			out.push(MarkupSpan {
				class: "dt-el-text",
				text:  format!("\"{}\"", r.text),
				attrs: vec![("data-part", "text".into()), ("title", r.text.clone())],
			});
		},
		RowKind::Pseudo => {
			out.push(MarkupSpan {
				class: "dt-el-pseudo",
				text:  r.tag.to_string(),
				attrs: Vec::new(),
			});
		},
		RowKind::Close => {
			out.push(MarkupSpan {
				class: "dt-tag",
				text:  format!("</{}>", r.tag),
				attrs: Vec::new(),
			});
		},
		RowKind::Open => {
			out.push(MarkupSpan { class: "dt-tag", text: format!("<{}", r.tag), attrs: Vec::new() });
			for (name, value) in &r.attrs {
				out.push(MarkupSpan {
					class: "dt-attr",
					text:  format!(" {name}"),
					attrs: vec![("data-attr", name.clone()), ("data-part", "name".into())],
				});
				if !value.is_empty() {
					out.push(MarkupSpan { class: "dt-tag", text: "=\"".into(), attrs: Vec::new() });
					out.push(MarkupSpan {
						class: "dt-value",
						text:  value.clone(),
						attrs: vec![
							("data-attr", name.clone()),
							("data-part", "value".into()),
							("title", value.clone()),
						],
					});
					out.push(MarkupSpan { class: "dt-tag", text: "\"".into(), attrs: Vec::new() });
				}
			}
			out.push(MarkupSpan {
				class: "dt-tag",
				text:  ">".into(),
				attrs: vec![("data-part", "end".into())],
			});
			if !r.has_children {
				if !r.text.is_empty() {
					out.push(MarkupSpan {
						class: "dt-el-text",
						text:  r.text.clone(),
						attrs: vec![("data-part", "text".into()), ("title", r.text.clone())],
					});
				}
				out.push(MarkupSpan {
					class: "dt-tag",
					text:  format!("</{}>", r.tag),
					attrs: Vec::new(),
				});
			} else if !r.open {
				out.push(MarkupSpan {
					class: "dt-el-more",
					text:  "…".into(),
					attrs: vec![("title", stencil_i18n::tr!("inspect.elements.expand").into_owned())],
				});
				out.push(MarkupSpan {
					class: "dt-tag",
					text:  format!("</{}>", r.tag),
					attrs: Vec::new(),
				});
			}
		},
	}
	out
}

/// Every class a [`MarkupSpan`] carries: a reused span keeps only its own.
const MARKUP_CLASSES: [&str; 6] =
	["dt-tag", "dt-attr", "dt-value", "dt-el-text", "dt-el-pseudo", "dt-el-more"];

/// Writes row `r`'s markup into `line`.
fn markup(doc: &mut Document, line: NodeId, r: &Row) {
	let spans = markup_spans(r);
	let apply = |doc: &mut Document, node: NodeId, spec: &MarkupSpan| {
		for class in MARKUP_CLASSES {
			doc.toggle_class(node, class, class == spec.class);
		}
		for k in ["data-attr", "data-part", "title"] {
			doc.remove_attr(node, k);
		}
		for (k, v) in &spec.attrs {
			doc.set_attr(node, k, v.clone());
		}
		doc.set_text(node, &spec.text);
	};
	doc.reconcile_children(
		line,
		spans.into_iter().enumerate().map(|(i, s)| (line, i, s)),
		|doc, parent, _, spec| {
			let s = doc.create(Tag::Span);
			apply(doc, s, spec);
			doc.append(parent, s);
			s
		},
		|doc, s, _, spec| apply(doc, s, spec),
	);
}

/// Sets `node`'s badges.
fn sync_badges(doc: &mut Document, badges: NodeId, r: &Row, outlined: bool) {
	let items: Vec<_> = if r.kind == RowKind::Open {
		Badges::ALL
			.iter()
			.filter(|(badge, _)| r.badges.contains(*badge))
			.map(|&(_, label)| (badges, label, (label, matches!(label, "flex" | "grid"))))
			.collect()
	} else {
		Vec::new()
	};
	let apply = |doc: &mut Document, b: NodeId, label: &'static str, toggles: bool| {
		if toggles {
			doc.toggle_class(b, "on", outlined);
			doc.set_attr(
				b,
				"title",
				stencil_i18n::tr!("inspect.elements.toggle_overlay", overlay = label),
			);
		} else {
			doc.toggle_class(b, "on", false);
			doc.remove_attr(b, "title");
		}
	};
	doc.reconcile_children(
		badges,
		items,
		|doc, parent, _, &(label, toggles)| {
			let b = doc.create(Tag::Span);
			doc.add_class(b, "dt-badge");
			doc.set_attr(b, "data-badge", label);
			apply(doc, b, label, toggles);
			doc.append_text(b, label);
			doc.append(parent, b);
			b
		},
		|doc, b, _, &(label, toggles)| apply(doc, b, label, toggles),
	);
}

/// What an inline editor edits.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Field {
	/// An attribute's value.
	Value(String),
	/// An attribute's name.
	Name(String),
	/// A new attribute (`name="value"`).
	Add,
	/// The text.
	Text,
}

/// An open inline editor.
struct Editor {
	/// The `<input>`.
	input: NodeId,
	/// The node edited.
	node:  NodeId,
	/// The row it sits on.
	row:   usize,
	/// What it edits.
	field: Field,
}

/// The search bar's elements.
struct Find {
	/// The bar.
	bar:   NodeId,
	/// The query field and its status slot.
	field: FieldHandle,
}

/// The mounted Elements panel.
pub struct Panel {
	/// Its root element.
	pub root:   NodeId,
	/// The tree scroller (`role=tree`).
	tree:       NodeId,
	/// Restores the inspected document's Elements edits.
	reset:      NodeId,
	/// Its rows.
	list:       VirtualList,
	/// Keyboard navigation state.
	nav:        TreeNav,
	/// The breadcrumbs strip.
	crumbs:     NodeId,
	/// The search bar.
	find:       Find,
	/// The Layout pane.
	layout:     NodeId,
	/// The Event Listeners pane.
	listeners:  NodeId,
	/// The Properties pane.
	properties: NodeId,
	/// Versions last rendered: tree, Layout, Listeners, Properties.
	seen:       [Option<(u64, u64)>; 4],
	/// The reveal counter last honored.
	reveal:     u64,
	/// The node whose row the pointer rests on.
	hover:      Option<NodeId>,
	/// The open inline editor.
	editor:     Option<Editor>,
	/// The breadcrumbs shown.
	shown:      Vec<Crumb>,
}

impl Panel {
	/// Mounts the panel into its host.
	pub fn mount(ui: &mut Document, hosts: &Hosts) -> Self {
		let host = hosts.panel(Tab::Elements);
		let root = ui.create(Tag::Div);
		ui.add_class(root, "dt-el");
		ui.append(host, root);
		let tree = ui.create(Tag::Div);
		ui.add_class(tree, "dt-el-tree");
		ui.add_class(tree, "dt-code");
		ui.set_attr(tree, "role", "tree");
		ui.set_attr(tree, "tabindex", 0);
		ui.set_attr(tree, "aria-label", stencil_i18n::tr!("inspect.elements.dom_tree"));
		ui.append(root, tree);
		let list = VirtualList::mount(
			ui,
			tree,
			ROW,
			"dt-rows",
			"tree-row",
			move |doc, node| create_row(doc, node, tree),
			fill_row,
		);
		let find = mount_find(ui, root);
		let mut crumbs = NodeId::default();
		let mut reset = NodeId::default();
		ui!(retain ui, root =>
			<div class="dt-el-foot">
				<nav ref={&mut crumbs} class="dt-el-crumbs" aria-label={stencil_i18n::tr!("inspect.elements.ancestors")}/>
				<button ref={&mut reset} class="dt-el-reset" hidden
					title={stencil_i18n::tr!("inspect.elements.reset_title")}
					on:click={|doc, _| with_front(doc, |doc, dt| {
						doc.focus(dt.panels.elements.tree);
						dt.send(Request::Elements(R::Reset));
					})}>
					{stencil_i18n::tr!("inspect.elements.reset")}
				</button>
			</div>
		);

		ui.on(tree, EventKind::Click, |doc, ev| with_front(doc, |ui, dt| tree_click(ui, dt, ev)));
		ui.on(tree, EventKind::DblClick, |doc, ev| {
			with_front(doc, |ui, dt| tree_dblclick(ui, dt, ev));
		});
		ui.on(tree, EventKind::PointerDown, |doc, ev| {
			with_front(doc, |ui, dt| tree_press(ui, dt, ev));
		});
		ui.on(tree, EventKind::PointerMove, |doc, ev| {
			with_front(doc, |ui, dt| tree_hover(ui, dt, ev));
		});
		ui.on(tree, EventKind::PointerLeave, |doc, _| {
			with_front(doc, |_, dt| {
				if dt.panels.elements.hover.take().is_some() {
					dt.send(Request::Highlight(None));
				}
			});
		});
		ui.on(tree, EventKind::KeyDown, |doc, ev| with_front(doc, |ui, dt| tree_key(ui, dt, ev)));
		ui.on(root, EventKind::KeyDown, |doc, ev| with_front(doc, |ui, dt| panel_key(ui, dt, ev)));

		let pane = |ui: &mut Document, side: SideTab, class: &str| {
			let node = ui.create(Tag::Div);
			ui.add_class(node, class);
			ui.append(hosts.side(side), node);
			node
		};
		let layout = pane(ui, SideTab::Layout, "dt-lay");
		let listeners = pane(ui, SideTab::Listeners, "dt-ls");
		let properties = pane(ui, SideTab::Properties, "dt-props");
		let on_elem = |doc: &mut Document, action: &ElemAction| {
			let action = action.clone();
			with_front(doc, |ui, dt| match action {
				ElemAction::Highlight(h) => dt.send(Request::Highlight(h)),
				ElemAction::Select(node) => dt.send(Request::Select(Some(node))),
				ElemAction::Reveal(node) => dt.reveal_node(ui, node),
				ElemAction::LayoutOverlay(node, on) => {
					dt.send(Request::Elements(R::LayoutOverlay(node, on)));
				},
				ElemAction::ListenerAncestors(on) => {
					dt.send(Request::Elements(R::ListenerAncestors(on)));
				},
				ElemAction::RemoveListeners(node, kind) => {
					dt.send(Request::Elements(R::RemoveListeners(node, kind)));
				},
				ElemAction::Copy(value) => dt.copy(ui, value),
			});
			true
		};
		for target in [crumbs, layout, listeners, properties] {
			ui.on_action(target, on_elem);
		}
		Self {
			root,
			tree,
			reset,
			list,
			nav: TreeNav::default(),
			crumbs,
			find,
			layout,
			listeners,
			properties,
			seen: [None; 4],
			reveal: 0,
			hover: None,
			editor: None,
			shown: Vec::new(),
		}
	}

	/// Renders what the agent published.
	pub(crate) fn render(ui: &mut Document, dt: &mut FrontState) {
		let view = dt.view();
		if view.tab != Tab::Elements {
			return;
		}
		let key = {
			let m = dt.model();
			(m.version, m.elements.version)
		};
		if dt.panels.elements.seen[0] != Some(key) {
			dt.panels.elements.seen[0] = Some(key);
			render_tree(ui, dt);
		}
		let panes = [(SideTab::Layout, 1), (SideTab::Listeners, 2), (SideTab::Properties, 3)];
		for (side, i) in panes {
			if view.side_shows(side) && dt.panels.elements.seen[i] != Some(key) {
				dt.panels.elements.seen[i] = Some(key);
				match side {
					SideTab::Layout => render_layout(ui, dt),
					SideTab::Listeners => render_listeners(ui, dt),
					_ => render_properties(ui, dt),
				}
			}
		}
	}
}

/// Mounts the search bar (hidden until ⌘F).
fn mount_find(ui: &mut Document, root: NodeId) -> Find {
	let bar = ui.create(Tag::Div);
	ui.add_class(bar, "dt-el-find");
	ui.add_class(bar, "dt-toolbar");
	ui.set_attr(bar, "hidden", true);
	ui.set_attr(bar, "role", "search");
	ui.append(root, bar);
	let field_root = ui.mount_component::<SearchField<()>>(
		bar,
		SearchField::<()>::default()
			.claim_empty_escape(true)
			.placeholder(stencil_i18n::tr!("inspect.elements.find_by_string_selector_or_tag"))
			.label(stencil_i18n::tr!("inspect.elements.find_in_dom_tree"))
			.status(""),
	);
	ui.on_action::<FieldAction>(field_root, |doc, action| {
		let mut handled = false;
		with_front(doc, |ui, dt| {
			handled = match action {
				FieldAction::Input(q) => {
					dt.send(Request::Elements(R::Search(q.clone())));
					true
				},
				FieldAction::Escape => {
					close_find(ui, dt);
					true
				},
				_ => false,
			};
		});
		handled
	});
	let field = ui
		.component_state::<SearchField<()>>(field_root)
		.expect("elements search field mounted")
		.field();
	let input = field.input;
	let button = |ui: &mut Document, icon: Icon, label: &str, keys: &str| {
		let b = ui.create(Tag::Button);
		ui.add_class(b, "dt-tool");
		ui.add_class(b, "sm");
		ui.set_attr(
			b,
			"title",
			stencil_i18n::tr!("inspect.elements.search_shortcut", label = label, keys = keys),
		);
		ui.set_attr(b, "aria-label", label.to_owned());
		decorative_icon(ui, icon, b);
		ui.append(bar, b);
		b
	};
	let prev = button(
		ui,
		Icon::ChevUp,
		&stencil_i18n::tr!("inspect.elements.previous_match"),
		&stencil_kit::named_chord(&["shift", "enter"]),
	);
	let next = button(
		ui,
		Icon::Chev,
		&stencil_i18n::tr!("inspect.elements.next_match"),
		&stencil_kit::named_chord(&["enter"]),
	);
	let close = button(ui, Icon::X, &stencil_i18n::tr!("inspect.elements.close_search"), "Esc");
	ui.on(prev, EventKind::Click, |doc, _| {
		with_front(doc, |_, dt| dt.send(Request::Elements(R::SearchStep(false))));
	});
	ui.on(next, EventKind::Click, |doc, _| {
		with_front(doc, |_, dt| dt.send(Request::Elements(R::SearchStep(true))));
	});
	ui.on(close, EventKind::Click, |doc, _| with_front(doc, |ui, dt| close_find(ui, dt)));
	ui.on(input, EventKind::KeyDown, |doc, ev| {
		with_front(doc, |ui, dt| match ev.key {
			Some(Key::Enter) => {
				dt.send(Request::Elements(R::SearchStep(!ev.mods.shift)));
				ev.prevent();
				ev.stop();
			},
			Some(Key::Escape) => {
				close_find(ui, dt);
				ev.prevent();
				ev.stop();
			},
			_ => {},
		});
	});
	Find { bar, field }
}

/// Shows the search bar and focuses its field.
fn open_find(ui: &mut Document, dt: &FrontState) {
	let f = &dt.panels.elements.find;
	let (bar, input) = (f.bar, f.field.input);
	ui.remove_attr(bar, "hidden");
	ui.focus(input);
}

/// Hides the search bar, clears the search and returns to the tree.
fn close_find(ui: &mut Document, dt: &mut FrontState) {
	let (bar, field, tree) = {
		let p = &dt.panels.elements;
		(p.find.bar, p.find.field, p.tree)
	};
	ui.set_attr(bar, "hidden", true);
	field.set_value(ui, "");
	dt.send(Request::Elements(R::Search(String::new())));
	ui.focus(tree);
}

/// Renders the tree, the breadcrumbs, the search count and reveals the
/// selection when asked.
fn render_tree(ui: &mut Document, dt: &mut FrontState) {
	let (len, reveal, target, selected, crumbs, search, can_undo) = {
		let m = dt.model();
		let e = &m.elements;
		let target = e.reveal_node.and_then(|n| {
			e.rows
				.iter()
				.position(|r| r.node == n && r.kind != RowKind::Close)
		});
		let selected = m
			.selected
			.and_then(|n| e.rows.iter().position(|r| r.node == n && navigable(r)));
		(e.rows.len(), e.reveal, target, selected, e.crumbs.clone(), e.search.clone(), e.can_undo)
	};
	let panel = &mut dt.panels.elements;
	if can_undo {
		ui.remove_attr(panel.reset, "hidden");
	} else {
		ui.set_attr(panel.reset, "hidden", true);
	}
	panel.list.set_len(ui, len);
	if let Some(i) = selected {
		ui.set_attr(panel.tree, "aria-activedescendant", format!("tree-{:?}-{i}", panel.tree));
		panel.list.pin(ui, Some(i));
	} else {
		ui.remove_attr(panel.tree, "aria-activedescendant");
		panel.list.pin(ui, None);
	}
	if panel.reveal != reveal {
		panel.reveal = reveal;
		if let Some(row) = target {
			panel.list.reveal(ui, row, stencil_ui::ScrollBlock::Nearest);
		}
	}
	dt.panels.elements.list.refill(ui, fill_row);
	let field = dt.panels.elements.find.field;
	let text = match (search.query.is_empty(), search.count, search.current) {
		(true, ..) => String::new(),
		(false, 0, _) => stencil_i18n::tr!("inspect.elements.no_matches").into_owned(),
		(false, n, Some(c)) => {
			stencil_i18n::tr!("inspect.elements.match_position", current = c + 1, total = n)
		},
		(false, n, None) => stencil_i18n::tr!("inspect.elements.matches", count = n),
	};
	field.set_status(ui, &text);
	if dt.panels.elements.shown != crumbs {
		render_crumbs(ui, dt, &crumbs);
		dt.panels.elements.shown = crumbs;
	}
}

/// Rebuilds the breadcrumbs.
fn render_crumbs(ui: &mut Document, dt: &FrontState, crumbs: &[Crumb]) {
	let strip = dt.panels.elements.crumbs;
	let last = crumbs.len().saturating_sub(1);
	let fill_crumb = |doc: &mut Document, b: NodeId, i: usize, c: &Crumb| {
		doc.add_class(b, "dt-crumb");
		doc.toggle_class(b, "cur", i == last);
		if i == last {
			doc.set_attr(b, "aria-current", "true");
		} else {
			doc.remove_attr(b, "aria-current");
		}
		let (tag, rest) = c
			.label
			.find(['#', '.'])
			.map_or((c.label.as_str(), ""), |at| c.label.split_at(at));
		span(doc, b, "dt-tag", tag);
		if !rest.is_empty() {
			span(doc, b, "dt-attr", rest);
		}
		doc.set_attr(b, "title", c.label.clone());
		node_link(doc, b, c.node, true);
	};
	ui.reconcile_children(
		strip,
		crumbs
			.iter()
			.enumerate()
			.map(|(i, c)| (strip, (i, c.node), (i, c))),
		|doc, parent, _, &(i, c)| {
			let b = doc.create(Tag::Button);
			doc.append(parent, b);
			fill_crumb(doc, b, i, c);
			b
		},
		|doc, b, _, &(i, c)| {
			for child in doc.children(b).to_vec() {
				doc.remove(child);
			}
			fill_crumb(doc, b, i, c);
		},
	);
}

/// Hovering `link` highlights `node` in the inspected window; a click
/// selects it (`select`) or reveals it in the tree.
fn node_link(ui: &mut Document, link: NodeId, node: NodeId, select: bool) {
	ui.on_event(link, EventKind::PointerEnter, move |doc, _| {
		doc.emit(link, ElemAction::Highlight(Some(Highlight::Node(node))));
	});
	ui.on_event(link, EventKind::PointerLeave, move |doc, _| {
		doc.emit(link, ElemAction::Highlight(None));
	});
	ui.on_event(link, EventKind::Click, move |doc, ev| {
		if select {
			doc.emit(link, ElemAction::Select(node));
		} else {
			doc.emit(link, ElemAction::Reveal(node));
		}
		ev.stop();
	});
}

/// The published row `i`.
fn row(dt: &FrontState, i: usize) -> Option<Row> {
	dt.model().elements.rows.get(i).cloned()
}

/// The row under event target `target`.
fn row_at(ui: &Document, dt: &FrontState, target: NodeId) -> Option<(usize, Row)> {
	let i = dt.panels.elements.list.row_at(ui, target)?;
	Some((i, row(dt, i)?))
}

/// A click on the tree: disclosure, `…`, a flex/grid badge, or the row.
fn tree_click(ui: &mut Document, dt: &mut FrontState, ev: &mut Event) {
	let Some((_, r)) = row_at(ui, dt, ev.target) else {
		return;
	};
	if ui.closest(ev.target, ".dt-el-tw, .dt-el-more").is_some() && r.has_children {
		let req = if ev.mods.alt {
			R::ExpandRecursive(r.node)
		} else {
			R::Expand(r.node, !r.open)
		};
		dt.send(Request::Elements(req));
		return;
	}
	if let Some(b) = ui.closest(ev.target, ".dt-badge[data-badge=flex], .dt-badge[data-badge=grid]")
	{
		let on = !ui.has_class(b, "on");
		dt.send(Request::Elements(R::LayoutOverlay(r.node, on)));
		return;
	}
	dt.send(Request::Select(Some(r.node)));
	let tree = dt.panels.elements.tree;
	if dt.panels.elements.editor.is_none() {
		ui.focus(tree);
	}
}

/// A double click: edits the attribute name or value, or the text, under
/// the pointer; else toggles the row open.
fn tree_dblclick(ui: &mut Document, dt: &mut FrontState, ev: &mut Event) {
	let Some((i, r)) = row_at(ui, dt, ev.target) else {
		return;
	};
	let part = ui.closest(ev.target, "[data-part]");
	let field = part.and_then(|p| {
		let name = ui
			.attr(p, "data-attr")
			.and_then(|v| v.text())
			.map(|t| t.into_owned());
		match ui.attr(p, "data-part").and_then(|v| v.text()).as_deref() {
			Some("value") => name.map(Field::Value),
			Some("name") => name.map(Field::Name),
			Some("text") => Some(Field::Text),
			Some("end") => Some(Field::Add),
			_ => None,
		}
	});
	match field {
		Some(field) => edit(ui, dt, i, field),
		None if r.has_children && r.kind == RowKind::Open => {
			dt.send(Request::Elements(R::Expand(r.node, !r.open)));
		},
		None => {},
	}
}

/// A secondary press opens the context menu for the row.
fn tree_press(ui: &mut Document, dt: &mut FrontState, ev: &mut Event) {
	if ev.button != PointerButton::Secondary {
		return;
	}
	let Some((i, r)) = row_at(ui, dt, ev.target) else {
		return;
	};
	dt.send(Request::Select(Some(r.node)));
	ev.prevent();
	context_menu(ui, dt, i, &r, ev.x, ev.y);
}

/// The pointer rests on a row: highlight its node.
fn tree_hover(ui: &Document, dt: &mut FrontState, ev: &mut Event) {
	let node = row_at(ui, dt, ev.target).map(|(_, r)| r.node);
	if dt.panels.elements.hover != node {
		dt.panels.elements.hover = node;
		dt.send(Request::Highlight(node.map(Highlight::Node)));
	}
}

/// Whether `ev` is ⌘ (Ctrl off macOS, which hosts report as `primary` too).
const fn cmd(ev: &Event) -> bool {
	ev.mods.primary
}

/// Keys anywhere in the panel: ⌘F, ⌘Z, ⇧⌘Z.
fn panel_key(ui: &mut Document, dt: &mut FrontState, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	if !cmd(ev) {
		return;
	}
	let typing = ui.closest(ev.target, "input,textarea").is_some();
	let handled = match key {
		Key::Char(c) if c.eq_ignore_ascii_case(&'f') => {
			open_find(ui, dt);
			true
		},
		Key::Char(c) if c.eq_ignore_ascii_case(&'z') && !typing => {
			let req = if ev.mods.shift { R::Redo } else { R::Undo };
			dt.send(Request::Elements(req));
			true
		},
		_ => false,
	};
	if handled {
		ev.prevent();
		ev.stop();
	}
}

/// Navigable rows (closing tags are skipped).
fn navigable(r: &Row) -> bool {
	r.kind != RowKind::Close
}

/// The tree's keys.
fn tree_key(ui: &mut Document, dt: &mut FrontState, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	if ui.closest(ev.target, "input,textarea").is_some() || cmd(ev) {
		return;
	}
	let (rows, selected) = {
		let m = dt.model();
		(m.elements.rows.clone(), m.selected)
	};
	let cursor = selected.and_then(|s| rows.iter().position(|r| r.node == s && navigable(r)));
	let cur = cursor.map(|i| &rows[i]);
	match key {
		Key::Up if ev.mods.alt => send_on(dt, cur, |n| R::Move(n, true)),
		Key::Down if ev.mods.alt => send_on(dt, cur, |n| R::Move(n, false)),
		Key::Right if ev.mods.alt => {
			if let Some(r) = cur.filter(|r| r.has_children) {
				dt.send(Request::Elements(R::ExpandRecursive(r.node)));
			}
		},
		Key::Delete | Key::Backspace => send_on(dt, cur, R::Remove),
		Key::Char(c) if c.eq_ignore_ascii_case(&'h') && !ev.mods.alt => {
			send_on(dt, cur, R::ToggleHidden);
		},
		_ => {
			let indices: Vec<_> = rows
				.iter()
				.enumerate()
				.filter_map(|(i, r)| navigable(r).then_some(i))
				.collect();
			let nav_rows: Vec<_> = indices
				.iter()
				.map(|&i| {
					let r = &rows[i];
					TreeNavRow {
						depth:        usize::from(r.depth),
						has_children: r.kind == RowKind::Open && r.has_children,
						open:         r.open,
						label:        if r.kind == RowKind::Text {
							&r.text
						} else {
							&r.tag
						},
					}
				})
				.collect();
			let at = cursor.and_then(|i| indices.iter().position(|&n| n == i));
			let panel = &mut dt.panels.elements;
			let page = panel.list.page(ui, panel.tree).max(2) - 1;
			let action = panel.nav.key(key, &nav_rows, at, page, ev.time);
			let action = match action {
				TreeNavAction::Move(i) => TreeNavAction::Move(indices[i]),
				other => other,
			};
			let all_rows: Vec<_> = rows
				.iter()
				.map(|r| TreeNavRow {
					depth:        usize::from(r.depth),
					has_children: r.kind == RowKind::Open && r.has_children,
					open:         r.open,
					label:        &r.tag,
				})
				.collect();
			let keys: Vec<_> = (0..rows.len()).collect();
			let driver = TreeDriver {
				root:     panel.tree,
				scroller: panel.tree,
				stride:   ROW,
				nodes:    TreeNodes::Virtual(panel.list.el),
				keys:     &keys,
				rows:     &all_rows,
				mode:     TreeSelectMode::Cursor,
			};
			let mut selection = Selection::new();
			if let Some(i) = cursor {
				selection.select_only(i);
			}
			match driver.apply(ui, &mut selection, action) {
				TreeNavAction::Move(i) => dt.send(Request::Select(Some(rows[i].node))),
				TreeNavAction::Fold(open) => {
					if let Some(r) = cur {
						dt.send(Request::Elements(R::Expand(r.node, open)));
					}
				},
				TreeNavAction::Activate => {
					let Some((i, r)) = cursor.zip(cur) else {
						return;
					};
					let field = match r.kind {
						RowKind::Text => Field::Text,
						RowKind::Open => r
							.attrs
							.first()
							.map_or(Field::Add, |(n, _)| Field::Value(n.clone())),
						_ => return,
					};
					edit(ui, dt, i, field);
				},
				TreeNavAction::Ignored => return,
				TreeNavAction::Handled => {},
			}
		},
	}
	ev.prevent();
	ev.stop();
}

/// Sends `make(node)` for row `r`'s node, when there is one.
fn send_on(dt: &mut FrontState, r: Option<&Row>, make: impl FnOnce(NodeId) -> R) {
	if let Some(r) = r {
		dt.send(Request::Elements(make(r.node)));
	}
}

/// The span of row `i` showing `field`, while the row is mounted.
fn part_span(ui: &Document, dt: &FrontState, i: usize, field: &Field) -> Option<NodeId> {
	let slot = dt.panels.elements.list.node(ui, i)?;
	let line = ui.children(slot).get(1).copied()?;
	let want = match field {
		Field::Value(n) => ("value", Some(n.as_str())),
		Field::Name(n) => ("name", Some(n.as_str())),
		Field::Text => ("text", None),
		Field::Add => ("end", None),
	};
	ui.children(line).iter().copied().find(|&s| {
		let part = ui.attr(s, "data-part").and_then(|v| v.text());
		let attr = ui.attr(s, "data-attr").and_then(|v| v.text());
		part.as_deref() == Some(want.0) && (want.1.is_none() || attr.as_deref() == want.1)
	})
}

/// Opens an inline editor for `field` on row `i`.
fn edit(ui: &mut Document, dt: &mut FrontState, i: usize, field: Field) {
	close_editor(ui, dt, false);
	let Some(r) = row(dt, i) else {
		return;
	};
	let value = match &field {
		Field::Value(n) => r
			.attrs
			.iter()
			.find(|(k, _)| k == n)
			.map_or_default(|(_, v)| v.clone()),
		Field::Name(n) => n.clone(),
		Field::Add => String::new(),
		Field::Text => r.text.clone(),
	};
	let panel = &dt.panels.elements;
	let anchor = part_span(ui, dt, i, &field);
	let rows = panel.list.el;
	let origin = ui.rect_now(rows).raw();
	let (left, width) = anchor.map_or((24.0, 160.0), |a| {
		let r = ui.rect_now(a).raw();
		let left = if field == Field::Add { r.x + r.w } else { r.x };
		(left - origin.x, r.w.max(60.0) + 24.0)
	});
	let label = match &field {
		Field::Value(_) => stencil_i18n::tr!("inspect.elements.attribute_value"),
		Field::Name(_) => stencil_i18n::tr!("inspect.elements.attribute_name"),
		Field::Add => stencil_i18n::tr!("inspect.elements.new_attribute"),
		Field::Text => stencil_i18n::tr!("inspect.elements.text"),
	};
	let input = ui.mount_component::<InlineEdit<()>>(
		rows,
		InlineEdit::<()>::default()
			.value(value)
			.label(label)
			.class("dt-el-edit"),
	);
	ui.on_action::<InlineEditAction>(input, |doc, action| {
		let mut handled = false;
		with_front(doc, |ui, dt| {
			handled = match action {
				InlineEditAction::Commit(_) | InlineEditAction::Blur(_) => {
					close_editor(ui, dt, true);
					true
				},
				InlineEditAction::Cancel => {
					close_editor(ui, dt, false);
					true
				},
				_ => false,
			};
		});
		handled
	});
	ui.on(input, EventKind::KeyDown, |doc, ev: &mut Event| {
		if ev.key == Some(Key::Tab) && !ev.mods.primary && !ev.mods.secondary {
			ev.prevent();
			ev.stop();
			with_front(doc, |ui, dt| tab_editor(ui, dt, ev.mods.shift));
		}
	});
	if field == Field::Add {
		ui.set_attr(input, "placeholder", "name=\"value\"");
	}
	let top = ui.item_top(rows, i);
	ui.style(input)
		.set(Property::Top, top)
		.set(Property::Left, left)
		.set(Property::MinWidth, width);
	dt.panels.elements.editor = Some(Editor { input, node: r.node, row: i, field });
}

/// Closes the inline editor, committing its value when `commit`.
fn close_editor(ui: &mut Document, dt: &mut FrontState, commit: bool) {
	let Some(e) = dt.panels.elements.editor.take() else {
		return;
	};
	let text = ui.input_value(e.input).to_owned();
	ui.remove(e.input);
	let tree = dt.panels.elements.tree;
	ui.focus(tree);
	if !commit {
		return;
	}
	let node = e.node;
	match e.field {
		Field::Value(name) => dt.send(Request::Elements(R::SetAttr { node, name, value: text })),
		Field::Name(from) => {
			let to = text.trim().to_owned();
			if to.is_empty() {
				dt.send(Request::Elements(R::RemoveAttr { node, name: from }));
			} else if to != from {
				dt.send(Request::Elements(R::RenameAttr { node, from, to }));
			}
		},
		Field::Add => {
			for (name, value) in parse_attrs(&text) {
				dt.send(Request::Elements(R::SetAttr { node, name, value }));
			}
		},
		Field::Text => dt.send(Request::Elements(R::SetText { node, text })),
	}
}

/// Commits the editor and opens the next (or previous) attribute field.
fn tab_editor(ui: &mut Document, dt: &mut FrontState, back: bool) {
	let Some((i, field)) = dt
		.panels
		.elements
		.editor
		.as_ref()
		.map(|e| (e.row, e.field.clone()))
	else {
		return;
	};
	let names: Vec<String> =
		row(dt, i).map_or_default(|r| r.attrs.into_iter().map(|(k, _)| k).collect());
	let at = |n: &str| names.iter().position(|k| k == n);
	let next = match (&field, back) {
		(Field::Name(n), false) => Some(Field::Value(n.clone())),
		(Field::Value(n), false) => Some(
			at(n)
				.and_then(|j| names.get(j + 1))
				.map_or(Field::Add, |k| Field::Name(k.clone())),
		),
		(Field::Value(n), true) => Some(Field::Name(n.clone())),
		(Field::Name(n), true) => at(n)
			.and_then(|j| j.checked_sub(1))
			.map(|j| Field::Value(names[j].clone())),
		_ => None,
	};
	close_editor(ui, dt, true);
	if let Some(next) = next {
		edit(ui, dt, i, next);
	}
}

/// `a="1" b=2 c` as name/value pairs.
fn parse_attrs(text: &str) -> Vec<(String, String)> {
	let mut out = Vec::new();
	let mut rest = text.trim();
	while !rest.is_empty() {
		let end = rest
			.find(|c: char| c == '=' || c.is_whitespace())
			.unwrap_or(rest.len());
		let name = rest[..end].to_owned();
		rest = rest[end..].trim_start();
		let value = if let Some(v) = rest.strip_prefix('=') {
			let v = v.trim_start();
			if let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') {
				let body = &v[1..];
				let close = body.find(q).unwrap_or(body.len());
				rest = body.get(close + 1..).unwrap_or("").trim_start();
				body[..close].to_owned()
			} else {
				let close = v.find(char::is_whitespace).unwrap_or(v.len());
				rest = v[close..].trim_start();
				v[..close].to_owned()
			}
		} else {
			String::new()
		};
		if !name.is_empty() {
			out.push((name, value));
		}
	}
	out
}

/// The row's context menu.
fn context_menu(ui: &mut Document, dt: &mut FrontState, i: usize, r: &Row, x: f32, y: f32) {
	let node = r.node;
	let element = r.kind == RowKind::Open;
	let forced = dt
		.model()
		.elements
		.forced
		.iter()
		.find(|(n, _)| *n == node)
		.map_or_default(|(_, f)| *f);
	let checked = r.attrs.iter().any(|(k, _)| k == "checked");
	let first = r.attrs.first().map(|(k, _)| k.clone());
	let mut actions: Vec<Rc<dyn Fn(&mut Document, &mut FrontState)>> = Vec::new();
	let mut push = |f: Rc<dyn Fn(&mut Document, &mut FrontState)>| -> String {
		let key = actions.len().to_string();
		actions.push(f);
		key
	};
	let send = move |req: fn(NodeId) -> R| {
		move |_: &mut Document, dt: &mut FrontState| dt.send(Request::Elements(req(node)))
	};
	let mut states: Vec<MenuItemSpec> = STATES
		.iter()
		.map(|&(flag, name)| {
			let on = forced.contains(flag);
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |_, dt| {
					dt.send(Request::Elements(R::ForceState { node, flag, on: !on }));
				})),
				label: name.to_owned(),
				checked: Some(on),
				..Default::default()
			})
		})
		.collect();
	states.push(MenuItemSpec::Separator);
	states.push(MenuItemSpec::Row(MenuRow {
		key: push(Rc::new(move |_, dt| {
			let name = "checked".to_owned();
			let req = if checked {
				R::RemoveAttr { node, name }
			} else {
				R::SetAttr { node, name, value: String::new() }
			};
			dt.send(Request::Elements(req));
		})),
		label: "checked".to_owned(),
		checked: Some(checked),
		..Default::default()
	}));
	let mut copy = |label: String, what: Copy| {
		MenuItemSpec::Row(MenuRow {
			key: push(Rc::new(move |_, dt| dt.send(Request::Elements(R::Copy(node, what))))),
			label,
			..Default::default()
		})
	};
	let first_for_edit = first.clone();
	let copy_items = vec![
		copy(stencil_i18n::tr!("inspect.elements.copy_element").into_owned(), Copy::Element),
		copy(stencil_i18n::tr!("inspect.elements.copy_selector").into_owned(), Copy::Selector),
		copy(stencil_i18n::tr!("inspect.elements.copy_lua_path").into_owned(), Copy::LuaPath),
	];
	let spec = MenuSpec {
		label: Some(stencil_i18n::tr!("inspect.elements.element").into_owned()),
		items: vec![
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |ui, dt| edit(ui, dt, i, Field::Add))),
				label: stencil_i18n::tr!("inspect.elements.add_attribute").into_owned(),
				disabled: !element,
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |ui, dt| {
					if let Some(n) = first_for_edit.clone() {
						edit(ui, dt, i, Field::Value(n));
					}
				})),
				label: stencil_i18n::tr!("inspect.elements.edit_attribute").into_owned(),
				keys: Some(stencil_kit::named_chord(&["enter"])),
				disabled: first.is_none(),
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |ui, dt| edit(ui, dt, i, Field::Text))),
				label: stencil_i18n::tr!("inspect.elements.edit_text").into_owned(),
				disabled: r.kind != RowKind::Text && (r.has_children || !element),
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::Duplicate))),
				label: stencil_i18n::tr!("inspect.elements.duplicate_element").into_owned(),
				disabled: !element,
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::ToggleHidden))),
				label: stencil_i18n::tr!("inspect.elements.hide_element").into_owned(),
				keys: Some("H".to_owned()),
				disabled: !element,
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::Remove))),
				label: stencil_i18n::tr!("inspect.elements.delete_element").into_owned(),
				keys: Some(stencil_kit::named_chord(&["backspace"])),
				danger: true,
				..Default::default()
			}),
			MenuItemSpec::Separator,
			MenuItemSpec::Submenu {
				row:   MenuRow {
					key: push(Rc::new(|_, _| {})),
					label: stencil_i18n::tr!("inspect.elements.force_state").into_owned(),
					disabled: !element,
					..Default::default()
				},
				items: states,
			},
			MenuItemSpec::Separator,
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::ExpandRecursive))),
				label: stencil_i18n::tr!("inspect.elements.expand_recursively").into_owned(),
				keys: Some(stencil_kit::named_chord(&["alt", "right"])),
				disabled: !r.has_children,
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::CollapseChildren))),
				label: stencil_i18n::tr!("inspect.elements.collapse_children").into_owned(),
				disabled: !r.has_children,
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::ScrollIntoView))),
				label: stencil_i18n::tr!("inspect.elements.scroll_into_view").into_owned(),
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(send(R::Focus))),
				label: stencil_i18n::tr!("inspect.elements.focus").into_owned(),
				disabled: !element,
				..Default::default()
			}),
			MenuItemSpec::Separator,
			MenuItemSpec::Submenu {
				row:   MenuRow {
					key: push(Rc::new(|_, _| {})),
					label: stencil_i18n::tr!("inspect.elements.copy").into_owned(),
					..Default::default()
				},
				items: copy_items,
			},
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |_, dt| {
					dt.send(Request::Console(console::Request::Store(node)));
				})),
				label: stencil_i18n::tr!("inspect.elements.store_as_global_variable").into_owned(),
				..Default::default()
			}),
			MenuItemSpec::Row(MenuRow {
				key: push(Rc::new(move |ui, dt| {
					dt.send(Request::Select(Some(node)));
					dt.show(ui, Tab::Accessibility);
				})),
				label: stencil_i18n::tr!("inspect.elements.reveal_in_accessibility_panel").into_owned(),
				..Default::default()
			}),
		],
		..Default::default()
	};
	dt.open_menu_at(ui, spec, actions, x, y);
}

/// Appends an empty-state line to `pane`.
fn empty(ui: &mut Document, pane: NodeId, text: &str) {
	Empty::default()
		.body(text)
		.size(EmptySize::Inline)
		.skin(stencil_kit::EmptySkin { root: "dt-empty", ..Default::default() })
		.mount(ui, pane);
}

/// Appends a section title to `pane`.
fn heading(ui: &mut Document, pane: NodeId, text: &str) {
	let h = ui.create(Tag::H4);
	ui.add_class(h, "dt-pane-head");
	ui.append_text(h, text);
	ui.append(pane, h);
}

/// Appends a `name  value` row to `pane`; `copy` adds a copy button.
fn kv(ui: &mut Document, pane: NodeId, name: &str, value: &str, copy: bool) {
	let row = ui.create(Tag::Div);
	ui.add_class(row, "dt-kv");
	ui.append(pane, row);
	span(ui, row, "k", name);
	let v = span(ui, row, "v", value);
	ui.add_class(v, "dt-code");
	ui.set_attr(v, "title", value.to_owned());
	if copy {
		let b = ui.create(Tag::Button);
		ui.add_class(b, "dt-tool");
		ui.add_class(b, "sm");
		ui.add_class(b, "dt-kv-copy");
		let label = stencil_i18n::tr!("inspect.elements.copy_property", name = name);
		ui.set_attr(b, "title", label.clone());
		ui.set_attr(b, "aria-label", label);
		decorative_icon(ui, Icon::Copy, b);
		ui.append(row, b);
		let value = value.to_owned();
		ui.on_event(b, EventKind::Click, move |doc, _| {
			doc.emit(b, ElemAction::Copy(value.clone()));
		});
	}
}

/// Renders the Layout pane.
fn render_layout(ui: &mut Document, dt: &FrontState) {
	let layout = dt.model().elements.layout.clone();
	let has_selection = dt.model().selected.is_some();
	let pane = dt.panels.elements.layout;
	let fill = |doc: &mut Document, wrap: NodeId| {
		heading(doc, wrap, &stencil_i18n::tr!("inspect.elements.selected_element"));
		if has_selection && !layout.facts.is_empty() {
			for (k, v) in &layout.facts {
				kv(doc, wrap, k, v, false);
			}
		} else {
			empty(
				doc,
				wrap,
				&stencil_i18n::tr!("inspect.elements.select_an_element_to_see_its_layout"),
			);
		}
		for (grid, title) in [
			(true, stencil_i18n::tr!("inspect.elements.grid")),
			(false, stencil_i18n::tr!("inspect.elements.flexbox")),
		] {
			heading(doc, wrap, &title);
			let list: Vec<_> = layout
				.containers
				.iter()
				.filter(|c| c.grid == grid)
				.collect();
			if list.is_empty() {
				let none = if grid {
					stencil_i18n::tr!("inspect.elements.no_grid_containers")
				} else {
					stencil_i18n::tr!("inspect.elements.no_flex_containers")
				};
				empty(doc, wrap, &none);
				continue;
			}
			for c in list {
				let row = doc.create(Tag::Div);
				doc.add_class(row, "dt-lay-row");
				doc.append(wrap, row);
				let check = doc.create(Tag::Button);
				doc.add_class(check, "dt-check");
				doc.set_attr(check, "role", "checkbox");
				doc.set_attr(check, "aria-checked", if c.color.is_some() { "true" } else { "false" });
				doc.set_attr(
					check,
					"aria-label",
					stencil_i18n::tr!(
						"inspect.elements.show_overlay_for",
						overlay = if grid { "grid" } else { "flex" },
						element = &c.label
					),
				);
				doc.set_attr(check, "title", stencil_i18n::tr!("inspect.elements.show_overlay"));
				if let Some(color) = c.color.as_deref() {
					doc.style(check).var("--sw", color);
				}
				doc.append(row, check);
				let (node, on) = (c.node, c.color.is_none());
				doc.on_event(check, EventKind::Click, move |doc, _| {
					doc.emit(check, ElemAction::LayoutOverlay(node, on));
				});
				let link = span(doc, row, "dt-link", &c.label);
				doc.add_class(link, "dt-code");
				node_link(doc, link, node, false);
			}
		}
	};
	ui.reconcile_children(
		pane,
		[(pane, 0u8, ())],
		|doc, parent, _, _| {
			let wrap = doc.create(Tag::Div);
			doc.append(parent, wrap);
			fill(doc, wrap);
			wrap
		},
		|doc, wrap, _, _| {
			for child in doc.children(wrap).to_vec() {
				doc.remove(child);
			}
			fill(doc, wrap);
		},
	);
}

/// Renders the Event Listeners pane.
fn render_listeners(ui: &mut Document, dt: &FrontState) {
	let ls = dt.model().elements.listeners.clone();
	let has_selection = dt.model().selected.is_some();
	let pane = dt.panels.elements.listeners;
	let fill = |doc: &mut Document, wrap: NodeId| {
		let bar = doc.create(Tag::Div);
		doc.add_class(bar, "dt-toolbar");
		doc.append(wrap, bar);
		let check = doc.create(Tag::Button);
		doc.add_class(check, "dt-check-label");
		doc.set_attr(check, "role", "checkbox");
		doc.set_attr(check, "aria-checked", if ls.ancestors { "true" } else { "false" });
		doc.set_attr(
			check,
			"title",
			stencil_i18n::tr!("inspect.elements.list_the_ancestors_listeners_too"),
		);
		span(doc, check, "dt-check", "");
		doc.append_text(check, &stencil_i18n::tr!("inspect.elements.ancestors"));
		doc.append(bar, check);
		let on = !ls.ancestors;
		doc.on_event(check, EventKind::Click, move |doc, _| {
			doc.emit(check, ElemAction::ListenerAncestors(on));
		});
		if !has_selection {
			empty(
				doc,
				wrap,
				&stencil_i18n::tr!("inspect.elements.select_an_element_to_see_its_listeners"),
			);
			return;
		}
		if ls.groups.is_empty() {
			empty(doc, wrap, &stencil_i18n::tr!("inspect.elements.no_event_listeners"));
			return;
		}
		for g in &ls.groups {
			let head = doc.create(Tag::Div);
			doc.add_class(head, "dt-ls-kind");
			doc.set_attr(head, "role", "heading");
			doc.set_attr(head, "aria-level", 4);
			span(doc, head, "dt-code", &g.name);
			span(doc, head, "n", &g.listeners.len().to_string());
			doc.append(wrap, head);
			for l in &g.listeners {
				let row = doc.create(Tag::Div);
				doc.add_class(row, "dt-ls-row");
				doc.append(wrap, row);
				let link = span(doc, row, "dt-link", &l.label);
				doc.add_class(link, "dt-code");
				node_link(doc, link, l.node, false);
				span(
					doc,
					row,
					"dt-ls-phase",
					&if l.capture {
						stencil_i18n::tr!("inspect.elements.capture")
					} else {
						stencil_i18n::tr!("inspect.elements.bubble")
					},
				);
				let b = doc.create(Tag::Button);
				doc.add_class(b, "dt-tool");
				doc.add_class(b, "sm");
				let label = stencil_i18n::tr!(
					"inspect.elements.remove_listeners",
					event = &g.name,
					element = &l.label
				);
				doc.set_attr(b, "title", label.clone());
				doc.set_attr(b, "aria-label", label);
				decorative_icon(doc, Icon::Trash, b);
				doc.append(row, b);
				let (node, kind) = (l.node, g.kind);
				doc.on_event(b, EventKind::Click, move |doc, _| {
					doc.emit(b, ElemAction::RemoveListeners(node, kind));
				});
			}
		}
	};
	ui.reconcile_children(
		pane,
		[(pane, 0u8, ())],
		|doc, parent, _, _| {
			let wrap = doc.create(Tag::Div);
			doc.append(parent, wrap);
			fill(doc, wrap);
			wrap
		},
		|doc, wrap, _, _| {
			for child in doc.children(wrap).to_vec() {
				doc.remove(child);
			}
			fill(doc, wrap);
		},
	);
}

/// Renders the Properties pane.
fn render_properties(ui: &mut Document, dt: &FrontState) {
	let sections = dt.model().elements.properties.clone();
	let pane = dt.panels.elements.properties;
	let fill = |doc: &mut Document, wrap: NodeId| {
		if sections.is_empty() {
			empty(
				doc,
				wrap,
				&stencil_i18n::tr!("inspect.elements.select_an_element_to_see_its_properties"),
			);
			return;
		}
		for s in &sections {
			heading(doc, wrap, &s.title);
			for (k, v) in &s.rows {
				kv(doc, wrap, k, v, true);
			}
		}
	};
	ui.reconcile_children(
		pane,
		[(pane, 0u8, ())],
		|doc, parent, _, _| {
			let wrap = doc.create(Tag::Div);
			doc.append(parent, wrap);
			fill(doc, wrap);
			wrap
		},
		|doc, wrap, _, _| {
			for child in doc.children(wrap).to_vec() {
				doc.remove(child);
			}
			fill(doc, wrap);
		},
	);
}

#[cfg(test)]
mod tests {
	use super::parse_attrs;

	#[test]
	fn parses_new_attributes() {
		let got = parse_attrs("title=\"a b\" data-x=1 hidden role='tab'");
		let want = [("title", "a b"), ("data-x", "1"), ("hidden", ""), ("role", "tab")];
		assert_eq!(got, want.map(|(a, b)| (a.to_owned(), b.to_owned())));
	}
}

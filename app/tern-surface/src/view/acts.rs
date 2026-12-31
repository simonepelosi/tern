//! Pointer actions: the `actions` prop's handlers, actions queued for the
//! document and resolved on the next sync, link clicks and context menus.

use stencil_i18n::tr;

use super::*;

/// Resolves queued pointer actions against the document.
pub(super) fn resolve_acts(cx: &mut Cx<'_>) {
	for Act { id, item, what, mods } in std::mem::take(&mut cx.st.pointer.acts) {
		let Some(node) = cx.doc().get(&id) else {
			continue;
		};
		let act = match what {
			Do::Flip => {
				kinds::el::changed(cx, node);
				continue;
			},
			Do::CopyThought => {
				let text = crate::thoughts::text(cx.doc(), node);
				if !text.is_empty() {
					cx.st.out.push(Output::Copy { text, node: Some(id) });
				}
				continue;
			},
			Do::Zoom(gallery) => {
				zoom(cx, &id, node, Some(&gallery), mods);
				continue;
			},
			Do::EditPaste(from) => {
				if let Some((text, card)) = editing::paste_at(cx.doc(), cx.st, node, from) {
					cx.st.out.push(Output::Pasted { text, card: Some(card) });
				}
				continue;
			},
			Do::Line(act, fields) => {
				let mut ev = action_event(cx, &id, node, &act, None, mods);
				if let Value::Object(ev) = &mut ev {
					ev.extend(fields);
				}
				cx.st.event(ev);
				continue;
			},
			Do::Spotlight(ids) => {
				if let Some((note, act, keys)) = crate::fold::spotlight_run(cx.doc(), &ids) {
					let mut ev = action_event(cx, note.id(), note, act, None, mods);
					ev["value"] = json!(json!(keys).to_string());
					cx.st.event(ev);
				}
				continue;
			},
			Do::Action(act) => act,
		};
		if item.is_none()
			&& (crate::agents::local(cx, &id, &act) || crate::tray::local(cx, &id, &act))
		{
			continue;
		}
		if cx.st.host.phone
			&& let Some(h) = crate::hold::feel(node, &act)
		{
			cx.st.out.push(Output::Haptic(h));
		}
		if let Some(item) = item {
			resolve_item_act(cx, &id, node, &item, &act, mods);
			continue;
		}
		match act.as_str() {
			"toggle" => {
				if !cx.st.toggle(cx.ui, &id) {
					send_action(cx, &id, node, &act, None, mods);
				}
			},
			"copy" => {
				// A node with an `href` (a "Copy link" button) copies the link, not
				// its label; a command block copies its raw output as plain text.
				// With nothing to copy, the action is the plugin's.
				let text = if node.kind() == Kind::Block {
					cx.surface.block_text().unwrap_or_default()
				} else {
					Props(node.props())
						.str("href")
						.map_or_else(|| copy_text(cx.doc(), node), str::to_owned)
				};
				if text.is_empty() {
					send_action(cx, &id, node, &act, None, mods);
				} else {
					cx.st.out.push(Output::Copy { text, node: Some(id) });
				}
			},
			"open" => {
				let p = Props(node.props());
				match p.str("href").or_else(|| p.str("path")) {
					Some(target) => cx
						.st
						.out
						.push(Output::Open { target: target.to_owned(), mods }),
					None => send_action(cx, &id, node, &act, None, mods),
				}
			},
			"zoom" => zoom(cx, &id, node, None, mods),
			"annotate" => {
				// The picture the program offers to have drawn on; with none
				// held, the act is the program's own.
				let p = Props(node.props());
				let blob = p
					.str("blob")
					.filter(|_| node.kind() == Kind::Image)
					.filter(|blob| cx.env.surfaces.blob(blob).is_some());
				match blob {
					Some(blob) => cx.st.out.push(Output::Annotate {
						node: id.clone(),
						blob: blob.to_owned(),
						name: p
							.str("alt")
							.or_else(|| p.str("title"))
							.unwrap_or_default()
							.to_owned(),
					}),
					None => send_action(cx, &id, node, &act, None, mods),
				}
			},
			"edit"
				if node.kind() == Kind::Card
					&& Props(node.props()).str("role") == Some("omp.composer.chip")
					&& Props(node.props()).str("kind") == Some("paste") =>
			{
				match cx
					.st
					.host
					.features
					.edit
					.then(|| editing::paste_for_card(cx.doc(), cx.st, node))
					.flatten()
				{
					Some(text) => cx.st.out.push(Output::Pasted { text, card: Some(id) }),
					None => send_action(cx, &id, node, &act, None, mods),
				}
			},
			"select" | "activate" => {
				// The list an item belongs to; a lone node is its own list.
				let list = node
					.parent()
					.filter(|p| cx.doc().get(p).is_some_and(|n| n.kind() == Kind::List));
				let mut ev = json!({ "ev": act, "id": list.unwrap_or(&id), "item": id });
				if let Some(values) = kinds::el::values(cx.doc(), node, cx.st) {
					ev["values"] = values;
				}
				cx.st.event(ev);
			},
			_ => send_action(cx, &id, node, &act, None, mods),
		}
	}
}

/// Shows image `node` (`id`) large ([`Output::Zoom`]) with the images that
/// step with it: those of `gallery` (node ids) when given, else the images
/// beside it (a message's attachments). Off an image, or one whose picture
/// is gone, the `zoom` act is the program's own.
fn zoom(cx: &mut Cx<'_>, id: &str, node: &Node, gallery: Option<&[String]>, mods: Modifiers) {
	let zoomed = |n: &Node| {
		let p = Props(n.props());
		let blob = p.str("blob").filter(|_| n.kind() == Kind::Image)?;
		let blob = cx.env.surfaces.blob(blob)?;
		let bytes = cx
			.st
			.nodes
			.get(n.id())
			.map_or_else(|| blob.shared(), |m| kinds::media::zoomed(cx.ui, m.el, blob));
		Some((n.id().to_owned(), Zoomed {
			bytes,
			name: p
				.str("alt")
				.or_else(|| p.str("title"))
				.unwrap_or_default()
				.to_owned(),
			href: p.str("href").or_else(|| p.str("path")).map(str::to_owned),
		}))
	};
	let doc = cx.doc();
	let row: Vec<(String, Zoomed)> = match gallery {
		Some(ids) => ids
			.iter()
			.filter_map(|g| doc.get(g))
			.filter_map(zoomed)
			.collect(),
		None => node
			.parent()
			.and_then(|p| doc.get(p))
			.map_or_default(|p| doc.children(p).filter_map(zoomed).collect()),
	};
	let (images, at) = match row.iter().position(|(n, _)| n == id) {
		Some(at) => (row.into_iter().map(|(_, z)| z).collect(), at),
		None => match zoomed(node) {
			Some((_, z)) => (vec![z], 0),
			None => return send_action(cx, id, node, "zoom", None, mods),
		},
	};
	cx.st.out.push(Output::Zoom { images, at });
}

/// Resolves action `act` on row `item` of `node` (a `table` row): `select`
/// and `activate` name the row to the program, `copy` copies its cells, and
/// the rest are `action` events carrying `item`.
fn resolve_item_act(
	cx: &mut Cx<'_>,
	id: &str,
	node: &Node,
	item: &str,
	act: &str,
	mods: Modifiers,
) {
	match act {
		"select" | "activate" => cx.st.event(json!({ "ev": act, "id": id, "item": item })),
		"copy" => {
			let text = kinds::data::row_text(node, item).unwrap_or_default();
			cx.st
				.out
				.push(Output::Copy { text, node: Some(id.to_owned()) });
		},
		_ => send_action(cx, id, node, act, Some(item), mods),
	}
}

/// Tells the program about action `act` on `node` (`{"ev":"action"}`): a
/// custom action, or a built-in one with nothing to act on (`toggle` on a
/// node that does not fold, `open` without an `href` or `path`, `zoom` off
/// an image), which would otherwise do nothing at all.
fn send_action(
	cx: &mut Cx<'_>,
	id: &str,
	node: &Node,
	act: &str,
	item: Option<&str>,
	mods: Modifiers,
) {
	let ev = action_event(cx, id, node, act, item, mods);
	cx.st.event(ev);
}

/// The event [`send_action`] sends.
fn action_event(
	cx: &Cx<'_>,
	id: &str,
	node: &Node,
	act: &str,
	item: Option<&str>,
	mods: Modifiers,
) -> Value {
	// `act=value` (a picker's scope menu) sends the value apart.
	let mut ev = match act.split_once('=') {
		Some((act, value)) => json!({ "ev": "action", "id": id, "act": act, "value": value }),
		None => json!({ "ev": "action", "id": id, "act": act }),
	};
	if let Some(item) = item {
		ev["item"] = json!(item);
	} else if let Some(checked) = menu_check(cx.st, id, act) {
		// A check or radio entry of the node's context menu: its new state.
		ev["checked"] = json!(checked);
	}
	let names: Vec<&str> =
		[(mods.shift, "shift"), (mods.secondary, "ctrl"), (mods.alt, "alt"), (mods.primary, "meta")]
			.into_iter()
			.filter_map(|(on, name)| on.then_some(name))
			.collect();
	if !names.is_empty() {
		ev["mods"] = json!(names);
	}
	if let Some(values) = kinds::el::values(cx.doc(), node, cx.st) {
		ev["values"] = values;
	}
	ev
}

/// The state choosing check or radio entry `act` of node `id`'s `actions.menu`
/// gives it (a radio stays on); `None` for any other entry.
fn menu_check(st: &State, id: &str, act: &str) -> Option<bool> {
	fn find<'a>(items: &'a [MenuItem], act: &str) -> Option<&'a MenuItem> {
		items.iter().find_map(|i| {
			if i.act == act {
				Some(i)
			} else {
				find(&i.items, act)
			}
		})
	}
	let item = find(&st.pointer.actions.get(id)?.menu, act)?;
	let on = item.checked?;
	Some(item.radio.is_some() || !on)
}

/// The text `copy` puts on the clipboard: markdown source for `md`, raw
/// text for `code`/`ansi`/`text`, a list row's label over its detail, else
/// the subtree's leaf text (an `el`'s own text first).
pub fn copy_text(doc: &Document, node: &Node) -> String {
	match node.kind() {
		Kind::Stacktrace => return kinds::stacktrace::text(node),
		Kind::Item => {
			let p = Props(node.props());
			let mut out = text::copy(&p.text("label"));
			let detail = text::copy(&p.text("detail"));
			if !detail.is_empty() {
				if !out.is_empty() {
					out.push('\n');
				}
				out.push_str(&detail);
			}
			return out;
		},
		_ => {},
	}
	if !node.text().is_empty() && node.kind() != Kind::El {
		return node.text().to_owned();
	}
	let p = Props(node.props());
	let own = text::copy(&p.spans_or_text());
	let mut out = own;
	for child in doc.children(node) {
		let t = copy_text(doc, child);
		if !t.is_empty() {
			if !out.is_empty() {
				out.push('\n');
			}
			out.push_str(&t);
		}
	}
	out
}

/// Records `actions` and attaches the pointer handlers once.
pub(super) fn common_actions(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	let id = node.id().to_owned();
	let button = node.kind() == Kind::Button;
	// A button without `actions` still clicks (an empty map allocates nothing).
	let none = serde_json::Map::new();
	let Some(a) = Props(node.props())
		.obj("actions")
		.or_else(|| button.then_some(Props(&none)))
	else {
		cx.st.pointer.actions.remove(&id);
		cx.st.pointer.outside.remove(&id);
		cx.ui.remove_class(m.el, "sf-act");
		cx.ui.remove_class(m.el, "sf-holds");
		return;
	};
	let mut actions = Actions {
		click:    a.str("click").map(str::to_owned),
		dblclick: a.str("dblclick").map(str::to_owned),
		menu:     parse_menu(a.arr("menu")),
		copy:     !hides_copy(a.arr("menu")),
	};
	if let Some(act) = a.str("outside") {
		let trigger = if matches!(node.kind(), Kind::Editor | Kind::Input) {
			EventKind::Click
		} else {
			EventKind::PointerDown
		};
		if cx
			.st
			.pointer
			.outside
			.get(&id)
			.is_none_or(|(k, a)| *k != trigger || a != act)
		{
			cx.st
				.pointer
				.outside
				.insert(id.clone(), (trigger, act.into()));
		}
	} else {
		cx.st.pointer.outside.remove(&id);
	}
	if button {
		// A button clicks with `click` when the program names no act;
		// disabled or busy, it sends nothing.
		actions.click = kinds::button::sends(node);
		if actions.click.is_none() {
			actions.dblclick = None;
		}
	}
	// A button's own sheet gives it the hand (or the arrow while inert).
	cx.ui.toggle_class(
		m.el,
		"sf-act",
		!button && (actions.click.is_some() || actions.dblclick.is_some()),
	);
	// A long press opens its menu (or the phone's hold menu): it presses in.
	let holds = !actions.menu.is_empty() || !parse_menu(a.arr("hold")).is_empty();
	cx.ui.toggle_class(m.el, "sf-holds", holds);
	cx.st.pointer.actions.insert(id.clone(), actions);
	if m.handlers {
		return;
	}
	m.handlers = true;
	let (click_id, dbl_id, press_id) = (id.clone(), id.clone(), id);
	cx.on(m.el, EventKind::Click, move |st, ui, ev| {
		let Some(act) = st
			.pointer
			.actions
			.get(&click_id)
			.and_then(|a| a.click.clone())
		else {
			return;
		};
		// A link opens, and a claimed one (`md`'s `links`) is its own action on
		// the same node.
		if st.link_click(ui, ev).is_some()
			|| click_selected(ui)
			|| ui.closest(ev.target, "a[data-claimed]").is_some()
		{
			return;
		}
		ev.stop();
		run_action(st, ui, &click_id, &act, ev);
	});
	cx.on(m.el, EventKind::DblClick, move |st, ui, ev| {
		let Some(act) = st
			.pointer
			.actions
			.get(&dbl_id)
			.and_then(|a| a.dblclick.clone())
		else {
			return;
		};
		ev.stop();
		run_action(st, ui, &dbl_id, &act, ev);
	});
	cx.on(m.el, EventKind::PointerDown, move |st, ui, ev| {
		let Some(actions) = st.pointer.actions.get(&press_id) else {
			return;
		};
		// A double click is the node's `dblclick` action, not a word: its
		// second press selects nothing (nothing for a copy on select to
		// take). A field inside keeps its own double click.
		if ev.button == PointerButton::Primary
			&& ev.clicks == 2
			&& actions.dblclick.is_some()
			&& ui.closest(ev.target, "input,textarea,.sf-editor").is_none()
		{
			ev.prevent();
			return;
		}
		if ev.button != PointerButton::Secondary || actions.menu.is_empty() {
			return;
		}
		let items = if actions.copy {
			menu_entries(actions.menu.clone(), &tr!("view_acts.copy"))
		} else {
			actions.menu.clone()
		};
		ev.stop();
		st.out.push(Output::Haptic(crate::Haptic::Medium));
		st.out.push(Output::Menu {
			node: press_id.clone(),
			item: None,
			x: ev.x,
			y: ev.y,
			items,
			from: None,
		});
	});
}

/// Dismisses outside a node on press. A text field commits on click instead:
/// collapsing it on press could move the intended click target before release.
/// A composer press stays inside the content it writes to, but a click there
/// leaves an independent text field.
///
/// In the layer, only a press in a modal overlay, on its backdrop or in its
/// card, sends any: the `outside` actions of that overlay's own nodes it
/// lands outside of (the modal blocks everything else). An overlay's inside
/// is its card, so a backdrop press reaches the overlay's own `outside`.
///
/// `kind` is the press or click on `target`. A gesture that stands for a
/// click elsewhere names that click's target
/// ([`crate::kinds::ask_swipe`]).
pub fn outside(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	kind: EventKind,
	target: NodeId,
	mods: Modifiers,
) {
	let mut listeners = st
		.pointer
		.outside
		.iter()
		.filter(|(_, (k, _))| *k == kind)
		.peekable();
	if listeners.peek().is_none() {
		return;
	}
	let path: Vec<NodeId> = ui.inclusive_ancestors(target).collect();
	if kind == EventKind::PointerDown
		&& st
			.composer
			.ids
			.borrow()
			.col
			.as_deref()
			.and_then(|id| st.nodes.get(id))
			.is_some_and(|m| path.contains(&m.el))
	{
		return;
	}
	// The innermost modal overlay the press is in.
	let modal = path.contains(&st.regions[2]).then(|| {
		st.nodes
			.of_kind(Kind::Overlay)
			.filter(|m| ui.has_class(m.el, "modal"))
			.filter_map(|m| path.iter().position(|el| *el == m.el).map(|at| (at, m.el)))
			.min_by_key(|(at, _)| *at)
			.map(|(_, el)| el)
	});
	let modal = match modal {
		Some(None) => return,
		Some(Some(el)) => Some(el),
		None => None,
	};
	let before = st.pointer.acts.len();
	for (id, (_, act)) in listeners {
		let outside = match st.nodes.get(id) {
			None => modal.is_none(),
			Some(m) => {
				modal.is_none_or(|o| ui.inclusive_ancestors(m.el).any(|el| el == o))
					&& !path.contains(&kinds::overlay::card(m).unwrap_or(m.el))
			},
		};
		if outside {
			st.pointer.acts.push(Act {
				id: id.clone(),
				item: None,
				what: Do::Action(act.clone()),
				mods,
			});
		}
	}
	if st.pointer.acts.len() != before {
		if kind == EventKind::Click {
			commit_composition(st, ui);
		}
		st.dirty = true;
	}
}

/// A context menu's entries for `menu` actions, then Copy (labeled `copy`)
/// unless `menu` has its own.
pub fn menu_items(menu: &[String], copy: &str) -> Vec<MenuItem> {
	menu_entries(
		menu
			.iter()
			.map(|act| MenuItem::new(act.clone(), label(act)))
			.collect(),
		copy,
	)
}

/// Context-menu entries `items` (parsed [`parse_menu`]), then Copy (labeled
/// `copy`, after a separator when the last entry is not one) unless an entry
/// at any depth is `copy`.
pub fn menu_entries(mut items: Vec<MenuItem>, copy: &str) -> Vec<MenuItem> {
	fn has_copy(items: &[MenuItem]) -> bool {
		items.iter().any(|i| i.act == "copy" || has_copy(&i.items))
	}
	if !has_copy(&items) {
		// Rich menus (any icon, keys or separator) set Copy apart.
		let rich = items.iter().any(|i| {
			i.row != MenuRow::Item || i.icon.is_some() || !i.keys.is_empty() || !i.actions.is_empty()
		});
		if rich && items.last().is_some_and(|i| i.row != MenuRow::Separator) {
			items.push(MenuItem { row: MenuRow::Separator, ..MenuItem::default() });
		}
		items.push(MenuItem { icon: rich.then(|| "copy".to_owned()), ..MenuItem::new("copy", copy) });
	}
	items
}

/// Whether the click being handled ended a text selection.
///
/// The press began one and the drag extended it over text (or ⇧ extended
/// one). A plain press collapses any earlier selection, so a plain click
/// finds none. Such a click ends selecting (to copy), not a press of what it
/// lands on: heads stay folded or open and click actions do not run.
pub fn click_selected(ui: &stencil_ui::Document) -> bool {
	!stencil_ui::input::selection_text(ui).is_empty()
}

/// Runs a pointer action: `toggle` of a disclosure locally at once, the rest
/// on the next sync, after the composition under way
/// ([`commit_composition`]).
pub fn run_action(st: &mut State, ui: &mut stencil_ui::Document, id: &str, act: &str, ev: &Event) {
	run_act(st, ui, id, act, ev.mods);
}

/// [`run_action`] for a gesture whose event is gone by the time its action
/// runs (a thrown node's, once it flew off: [`crate::swipe`]), `mods` held
/// when it ended.
pub fn run_act(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	id: &str,
	act: &str,
	mods: Modifiers,
) {
	if act == "toggle" && st.toggle(ui, id) {
		return;
	}
	commit_composition(st, ui);
	queue_act(st, id, None, act, mods);
}

/// Runs pointer action `act` on row `item` of node `id` (a `table` row,
/// which is data, not a node) on the next sync, after the composition
/// under way ([`commit_composition`]): its event names the row as `item`.
pub fn run_item_action(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	id: &str,
	item: &str,
	act: &str,
	ev: &Event,
) {
	commit_composition(st, ui);
	queue_act(st, id, Some(item), act, ev.mods);
}

/// Zooms image node `id` on the next sync, after the composition under way
/// ([`commit_composition`]), stepping through the image nodes `gallery`
/// ([`Do::Zoom`]).
pub fn run_zoom(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	id: &str,
	gallery: Rc<[String]>,
	mods: Modifiers,
) {
	commit_composition(st, ui);
	st.pointer
		.acts
		.push(Act { id: id.to_owned(), item: None, what: Do::Zoom(gallery), mods });
	st.dirty = true;
}

/// Queues action `act` on node `id` (row `item` of it) for the next sync.
pub fn queue_act(st: &mut State, id: &str, item: Option<&str>, act: &str, mods: Modifiers) {
	st.pointer.acts.push(Act {
		id: id.to_owned(),
		item: item.map(str::to_owned),
		what: Do::Action(act.to_owned()),
		mods,
	});
	st.dirty = true;
}

/// Queues `diff` node `id`'s line action `act` with the line's `fields`
/// (`side`, `old`, `new`) for the next sync, after the composition under
/// way ([`commit_composition`]).
pub fn queue_line(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	id: &str,
	act: &str,
	fields: serde_json::Map<String, Value>,
	mods: Modifiers,
) {
	commit_composition(st, ui);
	st.pointer.acts.push(Act {
		id: id.to_owned(),
		item: None,
		what: Do::Line(act.to_owned(), fields),
		mods,
	});
	st.dirty = true;
}

/// Queues the click on the Spotlight total of the work run at `key`, holding
/// blocks `ids`, for the next sync, after the composition under way
/// ([`commit_composition`]).
pub fn run_spotlight(
	st: &mut State,
	ui: &mut stencil_ui::Document,
	key: &str,
	ids: Vec<String>,
	mods: Modifiers,
) {
	commit_composition(st, ui);
	st.pointer
		.acts
		.push(Act { id: key.to_owned(), item: None, what: Do::Spotlight(ids), mods });
	st.dirty = true;
}

/// Queues inline paste resolution at UTF-16 `from` in editor `id`.
pub fn queue_edit_paste(st: &mut State, id: &str, from: usize, mods: Modifiers) {
	st.pointer
		.acts
		.push(Act { id: id.to_owned(), item: None, what: Do::EditPaste(from), mods });
	st.dirty = true;
}

impl State {
	/// Runs node `id`'s click action as a click `ev` on its element would,
	/// for a deco standing in for it (the composer bar's merged effort
	/// glyph, [`crate::bar`]); false when it has none.
	pub(crate) fn click(&mut self, ui: &mut stencil_ui::Document, id: &str, ev: &Event) -> bool {
		let Some(act) = self.pointer.actions.get(id).and_then(|a| a.click.clone()) else {
			return false;
		};
		run_action(self, ui, id, &act, ev);
		true
	}

	/// What the link click `ev` asks of the host ([`Output::Open`],
	/// [`Output::OpenCommit`]); `None` for other clicks. The regions ask it,
	/// so handlers inside (click actions, list items) leave such clicks
	/// alone.
	///
	/// A click on a commit chip (`a.md-commit`) opens its commit unless
	/// ⇧ is held or the click ended a text selection.
	/// ⌘-click opens any link ([`stencil_termview::link_at`]: a node's
	/// `href` included). Under [`Env::plain_links`] a plain click opens an
	/// inline one (a markdown `a[href]` or `.ilink`, an `href` span, a file
	/// path in markdown) unless ⇧ is held or the click ended a text
	/// selection; a node's `href` (a tool card's) keeps to ⌘, since a plain
	/// click there folds or runs its action.
	pub fn link_click(&self, ui: &stencil_ui::Document, ev: &Event) -> Option<Output> {
		if !ev.mods.shift
			&& !click_selected(ui)
			&& let Some(chip) = ui.closest(ev.target, ".md-commit")
		{
			let hash = ui.attr(chip, "data-commit")?.text()?.into_owned();
			return Some(Output::OpenCommit { hash });
		}
		let open = |target| Output::Open { target, mods: ev.mods };
		if ev.mods.primary {
			return stencil_termview::link_at(ui, ev.target).map(open);
		}
		// Citations, file locations and chat chips open on a plain click,
		// including a keyboard or assistive activation.
		if !ev.mods.shift
			&& !click_selected(ui)
			&& ui
				.closest(ev.target, ".sf-cite,.sf-cite-list .src,code.md-loc,.sf-ed-chat")
				.is_some()
		{
			return stencil_termview::link_at(ui, ev.target).map(open);
		}
		if !self.host.plain_links || ev.mods.shift || click_selected(ui) {
			return None;
		}
		let inline = ui.closest(ev.target, "a[href],.ilink,.sf-link")?;
		stencil_termview::link_at(ui, inline).map(open)
	}

	/// Whether a click with `mods` opens a link where one is (a mini
	/// terminal's URLs): ⌘, or no ⇧ under [`Env::plain_links`].
	pub const fn link_mods(&self, mods: Modifiers) -> bool {
		mods.primary || (self.host.plain_links && !mods.shift)
	}
}

/// A menu label for action id `act` (`open-file` → `Open file`).
pub fn label(act: &str) -> String {
	let words = act.replace(['-', '_'], " ");
	let mut chars = words.chars();
	chars
		.next()
		.map_or_default(|c| c.to_uppercase().chain(chars).collect())
}

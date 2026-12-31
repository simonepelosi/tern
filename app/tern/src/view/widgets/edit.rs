//! The widget bar's editor: the bar opens (empty, it says "Drag widgets
//! here"), wears a dashed outline (`#widgetbar.editing`), and a gallery of
//! every widget rises above it over a scrim (`#wg-gallery`, `.wg-scrim`),
//! in sections: the focused pane's, this computer's meters, each provider
//! omp reports usage for, agents, clock and spacer, then the plugins'. Each
//! tile previews its widget live.
//!
//! - Drag a tile into the bar, or click it (⏎ / Space) to add it at the bar's
//!   end. A widget already in the bar dims in the gallery; spaces come in any
//!   number, each drawn as the room it takes, and the gap a space's tile opens
//!   takes that room already.
//! - Drag a widget along the bar to move it: a lifted copy (`.wg-ghost`) rides
//!   the row as a dragged tab does, and the others make way (FLIP on
//!   [`TAB_SPRING`]) as it crosses their middle. Pull it up out of the bar to
//!   remove it, or press its `×`.
//! - Click a widget (⏎ / Space) for its menu: its styles, Remove. With keyboard
//!   focus on it, ⌫ removes it and ⌥← / ⌥→ move it.
//! - The header's picker sets the bar's look (plain, pills, outline, divided),
//!   the bar restyling as it changes.
//! - Done, Esc or a click on the scrim closes the editor; Esc during a drag
//!   puts the widget back.
//!
//! [`TAB_SPRING`]: super::super::tabbar::TAB_SPRING

use stencil_i18n::tr;
use stencil_kit::{
	Segmented, SegmentedAction,
	drag::{self, Arm, Axis},
	motion::{self, FlipMotion, Keyframe, timing},
};
use stencil_math::{Size, Vec2};
use stencil_ui::{
	Document, EventKind, Key, Modifiers, NodeId, PointerButton, Tag,
	anim::Fill,
	css::{Keyword, Length, Property, TimingFunction, Transform},
	gfx::Rect,
	top_layer::{InputTrap, KeyScope, LayerTier},
	ui,
};
use tern_icons::Icon;

use super::{
	EditKey, Seen, Tern, draw::Face, face, index_of, menus, set, slot_at, slots, widget_items,
};
use crate::widgets::{Builtin, Group, Look, Placed, plugin_id, usage_id};

/// Pointer travel (px) before a press on a tile or a widget lifts it.
const THRESHOLD: f32 = 4.0;
/// How far above the bar's row (px at the bar's zoom) a lifted widget still
/// drops into it.
const REACH: f32 = 30.0;
/// How far (px at the bar's zoom) a lifted widget riding the row may travel
/// past either of its ends (a tab's `OVERDRAG`).
const OVERDRAG: f32 = 8.0;
/// How long the gallery takes to rise, and to go (ms).
const RISE_MS: f64 = 260.0;
/// See [`RISE_MS`].
const SINK_MS: f64 = 160.0;

/// The open editor.
pub struct Editor {
	/// `.wg-scrim`: a click on it closes the editor.
	scrim:   NodeId,
	/// `#wg-gallery`.
	gallery: NodeId,
	/// `.wg-secs`, the gallery's sections.
	secs:    NodeId,
	/// A press on a tile or a widget, and once it lifted, the drag.
	press:   Option<Press>,
}

/// A widget the gallery offers.
struct Entry {
	/// Its section.
	group:  Group,
	/// The widget, in its default style.
	placed: Placed,
	/// Its name.
	name:   String,
	/// What it shows.
	about:  String,
}

/// What a press holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
	/// The gallery tile being dragged.
	Tile(NodeId),
	/// The bar's widget keyed `.0`.
	Slot(NodeId),
}

/// A press on a tile or a widget, and once it lifted, the drag.
struct Press {
	/// What it holds.
	held:  Held,
	/// The pointer now (window px).
	at:    Vec2,
	/// The armed press.
	arm:   Arm,
	/// The lifted copy following the pointer (`.wg-ghost`) and its `.wg`.
	ghost: Option<(NodeId, NodeId)>,
	/// Where the pointer holds the copy, from its top left (window px).
	grab:  Vec2,
	/// The copy's size (window px).
	size:  Size,
	/// Where it would drop among the other widgets; `None`: out of the bar.
	to:    Option<usize>,
	/// A tile's drag: the gap that opens where it would drop.
	gap:   Option<NodeId>,
}

/// Whether the editor is open.
pub const fn editing(app: &Tern) -> bool {
	app.widgets.editor.is_some()
}

/// Opens the editor.
///
/// The bar opens and outlines itself (shown again if it
/// was put away, [`super::toggle`]), the gallery rises over a scrim, and
/// keyboard focus goes to its first tile. Not in a window without a bar
/// ([`super::has_bar`]).
pub fn edit(app: &mut Tern) {
	if editing(app) || !super::has_bar(app) {
		return;
	}
	if app.session.window_chrome().widgets_hidden {
		app.change_chrome(|c| c.widgets_hidden = false);
	}
	super::super::menus::close(app);
	let body = app.ui.body();
	let look = app.session.settings.widget_look;
	let doc = &mut app.ui;
	let scrim = doc.create(Tag::Div);
	doc.append(body, scrim);
	ui!(patch doc, scrim =>
		<div class="wg-scrim" aria-hidden="true"
			on:click={|doc, _| crate::view::defer(doc, done)}/>
	);
	let mut looks_host = NodeId::default();
	let mut done_btn = NodeId::default();
	let mut secs = NodeId::default();
	let gallery = doc.create(Tag::Div);
	doc.append(body, gallery);
	ui!(patch doc, gallery =>
		<div id="wg-gallery" role="dialog" aria-label={tr!("widgets.edit.widgets")} tabindex="-1">
			<div class="wg-gh">
				<div class="wg-gt">
					<span class="wg-gn">{tr!("widgets.edit.widgets")}</span>
					<span class="wg-gs">{tr!("widgets.edit.drag_a_widget_into_the_bar_along_it_to_move_it_or_out_o")}</span>
				</div>
				<div ref={&mut looks_host} class="wg-looks"/>
				<button ref={&mut done_btn} class="btn sm primary"
					on:click={|doc, _| crate::view::defer(doc, done)}>{tr!("widgets.edit.done")}</button>
			</div>
			<div ref={&mut secs} class="wg-secs"/>
		</div>
	);
	for root in [scrim, gallery] {
		doc.attach_component_sheets(root, "tn-widgets", &[super::WIDGETS]);
	}
	attach(doc, gallery);
	doc.show_top_layer(gallery, LayerTier::Popover, InputTrap::None);
	doc.set_layer_key_scope(gallery, KeyScope::Local);
	doc.set_layer_accessory(gallery, Some(app.widgets.bar));
	doc.on_layer_dismiss(gallery, dismiss);
	let looks_props = Segmented::<()>::default()
		.options(
			Look::ALL
				.into_iter()
				.map(|l| (l.word().to_owned(), look_name(l).into_owned()))
				.collect(),
		)
		.value(look.word())
		.class("mode-seg");
	let looks = doc.mount_component::<Segmented<()>>(looks_host, looks_props);
	doc.set_attr(looks, "aria-label", tr!("widgets.edit.widget_bar_style"));
	doc.on_action::<SegmentedAction>(looks, |doc, act| {
		let SegmentedAction::Select(word) = act;
		let word = word.clone();
		crate::view::defer(doc, move |app| {
			if let Some(look) = Look::ALL.into_iter().find(|l| l.word() == word) {
				app.session.set_widget_look(look);
				app.render();
			}
		});
		true
	});
	let offset = if super::at_top(app) { -14.0 } else { 14.0 };
	let bar = app.widgets.bar;
	let doc = &mut app.ui;
	doc.add_class(bar, "editing");
	let rise = vec![
		Keyframe::new()
			.set(Property::Transform, Transform::translate(0.0, offset))
			.set(Property::Opacity, 0.0_f32),
		Keyframe::new()
			.set(Property::Transform, Transform::translate(0.0, 0.0))
			.set(Property::Opacity, 1.0_f32),
	];
	doc.animate(gallery, rise, timing(RISE_MS, motion::OUT, Fill::Backwards));
	doc.animate(scrim, fade(0.0, 1.0), timing(RISE_MS, motion::OUT, Fill::Backwards));
	app.widgets.editor = Some(Editor { scrim, gallery, secs, press: None });
	// The bar may open: the stage makes room for it.
	app.render();
	let first = app
		.ui
		.query_all_in(gallery, ".wg-tile:not(.placed)")
		.ok()
		.and_then(|tiles| tiles.first().copied())
		.unwrap_or(done_btn);
	stencil_kit::focus::focus(&mut app.ui, first);
}

/// Closes the editor (a drag under way puts its widget back): the gallery
/// sinks, the outline goes, an empty bar closes, and the keys go back to
/// the focused pane.
pub fn done(app: &mut Tern) {
	if !editing(app) {
		return;
	}
	cancel(app);
	let Some(ed) = app.widgets.editor.take() else {
		return;
	};
	let offset = if super::at_top(app) { -10.0 } else { 10.0 };
	let ui = &mut app.ui;
	ui.retire_top_layer(ed.gallery);
	ui.remove_class(app.widgets.bar, "editing");
	for i in 0..ui.children(app.widgets.row).len() {
		let root = ui.children(app.widgets.row)[i];
		if ui.state::<super::Position>(root).is_some() {
			unmark(ui, root);
		}
	}
	for node in [ed.gallery, ed.scrim] {
		ui.set_attr(node, "inert", true);
		let keys = if node == ed.gallery {
			vec![
				Keyframe::new().set(Property::Opacity, 1.0_f32),
				Keyframe::new()
					.set(Property::Transform, Transform::translate(0.0, offset))
					.set(Property::Opacity, 0.0_f32),
			]
		} else {
			fade(1.0, 0.0)
		};
		let anim = ui.animate(node, keys, timing(SINK_MS, TimingFunction::EASE, Fill::Forwards));
		ui.on_finish(anim, move |doc| {
			if doc.contains(node) {
				doc.remove(node);
			}
		});
	}
	app.render();
	super::super::stage::focus_grid(app);
}

/// An opacity fade `from` → `to`.
fn fade(from: f32, to: f32) -> Vec<Keyframe> {
	vec![Keyframe::new().set(Property::Opacity, from), Keyframe::new().set(Property::Opacity, to)]
}

/// Makes `host` (the bar, the gallery) carry the drags it captures (the
/// pointer's moves, release and loss reach it while a press lasts), and
/// Esc within it close the editor, or put a dragged widget back.
pub fn attach(doc: &mut Document, host: NodeId) {
	doc.on(host, EventKind::PointerMove, |doc, ev| {
		let at = Vec2::new(ev.x, ev.y);
		crate::view::defer(doc, move |app| follow(app, at));
	});
	doc.on(host, EventKind::PointerUp, |doc, _| {
		crate::view::defer(doc, release);
	});
	doc.on(host, EventKind::PointerCancel, |doc, _| {
		crate::view::defer(doc, |app| {
			cancel(app);
		});
	});
	doc.on(host, EventKind::KeyDown, move |doc, ev| {
		if ev.key == Some(Key::Escape)
			&& doc
				.closest(host, "#wg-gallery, #widgetbar.editing")
				.is_some()
		{
			ev.prevent();
			ev.stop();
			dismiss(doc);
		}
	});
}

fn dismiss(doc: &mut Document) {
	crate::view::defer(doc, |app| {
		if editing(app) && !cancel(app) {
			done(app);
		}
	});
}

/// What the gallery offers now: every builtin (the meters where this
/// machine can be sampled), each provider omp reports usage for, then the
/// plugins' widgets, by section.
fn catalog(app: &Tern, decls: &[crate::plugins::WidgetDecl]) -> Vec<Entry> {
	let mut out: Vec<Entry> = Builtin::ALL
		.into_iter()
		.filter(|b| !b.metered() || stencil_procs::SUPPORTED)
		.map(|b| Entry {
			group:  b.group(),
			placed: Placed::new(b.id()),
			name:   builtin_name(b).into_owned(),
			about:  builtin_about(b).into_owned(),
		})
		.collect();
	out.extend(app.widgets.feeds.providers().map(|p| {
		let windows: Vec<String> = p
			.headline()
			.iter()
			.map(|w| p.window_name(w, false))
			.collect();
		Entry {
			group:  Group::Usage,
			placed: Placed::new(usage_id(&p.id)),
			name:   p.name.clone(),
			about:  tr!(
				"widgets.edit.limits",
				value = stencil_i18n::Arg::display(
					&(stencil_i18n::format_list(
						&stencil_i18n::active_locale(),
						&windows,
						stencil_i18n::ListStyle::And
					))
				),
			),
		}
	}));
	out.extend(decls.iter().map(|d| Entry {
		group:  Group::Plugins,
		placed: Placed::new(plugin_id(&d.plugin, &d.id)),
		name:   d.name.clone(),
		about:  if d.description.is_empty() {
			d.plugin_name.clone()
		} else {
			d.description.clone()
		},
	}));
	out
}

/// Retain sections and previews by domain identity. A feed arriving while
/// a tile is held cannot retarget that press to a different widget.
pub(super) fn sync(app: &mut Tern, seen: &Seen<'_>) {
	let Some(ed) = app.widgets.editor.as_ref() else {
		return;
	};
	let secs = ed.secs;
	let held = ed.press.as_ref().map(|p| p.held);
	let cx = seen.cx(app);
	let list = &app.session.settings.widgets;
	let mut sections = Group::ALL.map(|group| (group, Vec::new()));
	for entry in catalog(app, seen.decls) {
		let face = match face::face(&cx, &entry.placed) {
			f if f.empty() => Face::Blank(entry.name.clone()),
			f => f,
		};
		let placed =
			entry.placed.id != Builtin::Spacer.id() && list.iter().any(|w| w.id == entry.placed.id);
		let (_, entries) = sections
			.iter_mut()
			.find(|(g, _)| *g == entry.group)
			.expect("gallery group");
		entries.push((entry, face, placed));
	}
	let note = note(app);
	let groups = sections
		.into_iter()
		.filter(|(group, entries)| !entries.is_empty() || (*group == Group::Usage && cfg!(desktop)));
	let doc = &mut app.ui;
	ui!(patch doc, secs =>
		<div>
			for (group, entries) in groups, key = group {
				<section class="wg-sec" aria-label={group_title(group)}>
					<div class="wg-sh">{group_title(group)}</div>
					<div class="wg-tiles">
						if group == Group::Usage && cfg!(desktop) {
							<div class="wg-note" hidden={note.is_none()}>{note.as_deref().unwrap_or_default()}</div>
						}
						for (entry, face, placed) in entries, key = stencil_ui::Atom::new(&entry.placed.id) {
							<button class="wg-tile" data-tile={entry.placed.id.as_str()}
								class:placed={placed} aria-disabled={if placed { "true" } else { "false" }}
								aria-label={tr!("widgets.edit.add", value1 = stencil_i18n::Arg::display(&entry.name), value2 = stencil_i18n::Arg::display(&entry.about))}
								title={tr!("widgets.edit.drag_it_into_the_bar_or_click_to_add_it_at_its_end")}
								on:pointerdown={|doc, ev| {
									let (tile, button, mods, at) = (ev.current, ev.button, ev.mods, Vec2::new(ev.x, ev.y));
									crate::view::defer(doc, move |app| press(app, Held::Tile(tile), button, mods, at));
								}}
								on:click={|doc, ev| {
									let tile = ev.current;
									crate::view::defer(doc, move |app| add(app, tile));
								}}>
								<span class="wg-pv"><Face props={(&entry.placed, Some(face))}/></span>
								<span class="wg-tn">{entry.name.as_str()}</span>
								<span class="wg-ta">{entry.about.as_str()}</span>
							</button>
						}
					</div>
				</section>
			}
		</div>
	);
	if let Some(held) = held
		&& source(app, held).is_none()
	{
		cancel(app);
	}
}

/// What the usage section says without tiles: omp is being asked, or why
/// it gave nothing.
fn note(app: &Tern) -> Option<String> {
	let feeds = &app.widgets.feeds;
	if feeds.providers().next().is_some() {
		return None;
	}
	Some(match (feeds.failure(None), feeds.reported()) {
		(Some(why), _) => {
			tr!("widgets.edit.no_usage_from_omp", why = stencil_i18n::Arg::display(&why))
		},
		(None, true) => {
			tr!("widgets.edit.omp_reports_no_usage_limits_for_your_accounts").into_owned()
		},
		(None, false) => tr!("widgets.edit.reading_usage_from_omp").into_owned(),
	})
}

/// Mark the existing widget button without replacing a live face or
/// relocating the editor control among a skin's children.
pub(super) fn mark(doc: &mut Document, root: NodeId, at: usize, n: usize, name: &str) {
	let label = tr!(
		"widgets.edit.widget_of",
		name = stencil_i18n::Arg::display(&name),
		value = stencil_i18n::Arg::display(&(at + 1)),
		n = stencil_i18n::Arg::display(&n),
	);
	doc.set_attr(root, "tabindex", "0");
	doc.set_attr(root, "role", "button");
	doc.patch_attr(root, "aria-label", label);
	doc.set_attr(
		root,
		"aria-description",
		"Opens its style menu. Delete removes it; Option-arrows move it.",
	);
	ui!(retain doc, root =>
		<button class="wg-x" aria-label={tr!("widgets.edit.remove_2", name = stencil_i18n::Arg::display(&name))}
			title={tr!("widgets.edit.remove")} tabindex="-1"
			on:pointerdown={|_, ev| ev.stop()}
			on:click={move |doc, ev| {
				ev.stop();
				crate::view::defer(doc, move |app| super::remove(app, root));
			}}><i:x/></button>
	);
}

/// Takes the edit controls off widget `root` (one a click acts on, or shows
/// the card of, stays a button).
fn unmark(doc: &mut Document, root: NodeId) {
	if let Some(button) = doc
		.children(root)
		.iter()
		.copied()
		.find(|&n| doc.has_class(n, "wg-x"))
	{
		doc.remove(button);
	}
	for attr in ["tabindex", "aria-label", "aria-description"] {
		doc.remove_attr(root, attr);
	}
	if !doc.has_class(root, "on") && !doc.has_class(root, "carded") {
		doc.remove_attr(root, "role");
	}
	doc.remove_class(root, "held");
	doc.remove_class(root, "out");
}

/// A disappearing plugin or a widget added during a press invalidates the tile.
fn available(app: &Tern, tile: NodeId) -> Option<std::borrow::Cow<'_, str>> {
	let editor = app.widgets.editor.as_ref()?;
	if !app.ui.contains(tile)
		|| !app.ui.ancestors(tile).any(|n| n == editor.gallery)
		|| app.ui.has_class(tile, "placed")
	{
		return None;
	}
	app.ui.attr(tile, "data-tile")?.text()
}

fn add(app: &mut Tern, tile: NodeId) {
	let Some(placed) = available(app, tile) else {
		return;
	};
	let mut list = app.session.settings.widgets.clone();
	list.push(Placed::new(placed.into_owned()));
	flip(app, |app| set(app, list));
}

/// Opens widget `key`'s menu under it: its styles, Remove.
pub fn open_menu(app: &mut Tern, key: NodeId) {
	let root = key;
	let items = widget_items(app, key, Vec::new());
	if !items.is_empty() {
		menus::toggle_below(app, root, items);
	}
}

/// Keys on widget `key` in the editor ([`edit_key`]).
pub fn slot_key(app: &mut Tern, key: NodeId, edit: EditKey) {
	if !editing(app) {
		return;
	}
	let Some(at) = index_of(app, key) else {
		return;
	};
	match edit {
		EditKey::Menu => open_menu(app, key),
		EditKey::Remove => {
			let next =
				slot_at(app, at + 1).or_else(|| at.checked_sub(1).and_then(|i| slot_at(app, i)));
			super::remove(app, key);
			if let Some(root) = next.filter(|&n| app.ui.contains(n)) {
				stencil_kit::focus::focus(&mut app.ui, root);
			}
		},
		EditKey::Move(by) => {
			let to = at.saturating_add_signed(by);
			let mut list = app.session.settings.widgets.clone();
			if to >= list.len() || to == at {
				return;
			}
			let w = list.remove(at);
			list.insert(to, w);
			flip(app, |app| set(app, list));
			if let Some(root) = slot_at(app, to) {
				stencil_kit::focus::focus(&mut app.ui, root);
			}
		},
	}
}

/// Runs `change` to the bar with its widgets travelling from where they
/// were to where it puts them (FLIP on
/// [`TAB_SPRING`](super::super::tabbar::TAB_SPRING)).
pub fn flip<R>(app: &mut Tern, change: impl FnOnce(&mut Tern) -> R) -> R {
	let row = app.widgets.row;
	let slots_and_gap = |app: &Tern| {
		let gap = app
			.widgets
			.editor
			.as_ref()
			.and_then(|e| e.press.as_ref()?.gap);
		slots(app).chain(gap).collect::<Vec<_>>()
	};
	let before: Vec<(NodeId, Rect)> = slots_and_gap(app)
		.into_iter()
		.map(|node| (node, app.ui.rect(node).raw()))
		.collect();
	let out = change(app);
	if !app.ui.contains(row) {
		return out;
	}
	let zoom = app.ui.current_zoom(row);
	let local = |r: Rect| Rect::from_origin_size(r.origin() / zoom, r.size() / zoom);
	let motion = FlipMotion::Spring(super::super::tabbar::TAB_SPRING, Fill::Backwards);
	for node in slots_and_gap(app) {
		let Some(was) = before.iter().find(|(k, _)| *k == node).map(|(_, r)| *r) else {
			continue;
		};
		let at = app.ui.rect(node).raw();
		if was.h > 0.0 && at.h > 0.0 {
			motion.play(&mut app.ui, node, local(was), local(at));
		}
	}
	out
}

/// A press on widget `key` in the bar: in the editor a primary one arms a
/// drag.
pub fn press_slot(app: &mut Tern, key: NodeId, button: PointerButton, mods: Modifiers, at: Vec2) {
	if editing(app) {
		press(app, Held::Slot(key), button, mods, at);
	}
}

/// Arms a drag of `held` on press (`button`, `mods`, `at`), unless it isn't
/// a primary press (⌃ on a Mac), or holds a tile already in the bar.
fn press(app: &mut Tern, held: Held, button: PointerButton, mods: Modifiers, at: Vec2) {
	if button != PointerButton::Primary || (cfg!(target_os = "macos") && mods.secondary) {
		return;
	}
	let Some(ed) = app.widgets.editor.as_ref() else {
		return;
	};
	let (host, placed) = match held {
		Held::Tile(tile) => (ed.gallery, available(app, tile).is_none()),
		Held::Slot(_) => (app.widgets.bar, false),
	};
	if placed {
		return;
	}
	cancel(app);
	drag::capture(&mut app.ui, host);
	if let Some(ed) = app.widgets.editor.as_mut() {
		ed.press = Some(Press {
			held,
			at,
			arm: Arm::new(at, THRESHOLD, Axis::Both),
			ghost: None,
			grab: Vec2::ZERO,
			size: Size::ZERO,
			to: None,
			gap: None,
		});
	}
}

/// The pointer moved under a press: past the threshold its widget lifts,
/// then follows, and the bar makes way where it would drop.
fn follow(app: &mut Tern, at: Vec2) {
	let Some(p) = app.widgets.editor.as_mut().and_then(|e| e.press.as_mut()) else {
		return;
	};
	p.at = at;
	if p.ghost.is_none() {
		if !p.arm.advance(p.at) {
			return;
		}
		lift(app);
	}
	place(app);
}

/// The source element of `held`: the tile's preview, or the widget.
fn source(app: &Tern, held: Held) -> Option<NodeId> {
	match held {
		Held::Tile(tile) => {
			if !app.ui.contains(tile) || app.ui.has_class(tile, "placed") {
				return None;
			}
			let preview = app
				.ui
				.children(tile)
				.iter()
				.copied()
				.find(|&n| app.ui.has_class(n, "wg-pv"))?;
			app.ui
				.children(preview)
				.iter()
				.copied()
				.find(|&n| app.ui.has_class(n, "wg"))
		},
		Held::Slot(root) => index_of(app, root).map(|_| root),
	}
}

/// The bar's widgets but the held one, in order.
fn others(app: &Tern, held: Held) -> impl Iterator<Item = NodeId> + '_ {
	slots(app).filter(move |&root| held != Held::Slot(root))
}

/// A feed can update during a drag. Put the live insertion point back
/// after the keyed row has been reconciled with the saved order.
pub(super) fn restore_drag(app: &mut Tern) {
	let Some(p) = app
		.widgets
		.editor
		.as_ref()
		.and_then(|editor| editor.press.as_ref())
	else {
		return;
	};
	let Some(to) = p.to else { return };
	let Some(node) = (match p.held {
		Held::Slot(root) => index_of(app, root).map(|_| root),
		Held::Tile(_) => p.gap,
	}) else {
		return;
	};
	let before = others(app, p.held).nth(to).unwrap_or(app.widgets.empty);
	app.ui.insert_before(app.widgets.row, node, Some(before));
}

/// Lifts the pressed widget: a copy rises under the pointer and a widget in
/// the bar leaves its place as a gap; a tile readies the gap its widget
/// will open, as wide as its preview (a flexible space's takes the room it
/// will).
fn lift(app: &mut Tern) {
	let Some(held) = app
		.widgets
		.editor
		.as_ref()
		.and_then(|e| e.press.as_ref())
		.map(|p| p.held)
	else {
		return;
	};
	app.ui.deny_click();
	let Some(node) = source(app, held) else {
		cancel(app);
		return;
	};
	let face = app
		.ui
		.component_state::<Face>(node)
		.and_then(Option::as_ref)
		.cloned();
	let attr = |app: &Tern, name: &str| {
		app.ui
			.attr(node, name)
			.and_then(|v| v.text().map(|t| t.into_owned()))
			.unwrap_or_default()
	};
	let (widget, style) = (attr(app, "data-widget"), attr(app, "data-style"));
	let flex = widget == Builtin::Spacer.id();
	let rect = app.ui.rect(node).raw();
	let to = match held {
		Held::Slot(key) => index_of(app, key),
		Held::Tile(_) => None,
	};
	let body = app.ui.body();
	let bar = app.widgets.bar;
	let doc = &mut app.ui;
	let placed = Placed { id: widget, style: Some(style) };
	let mut view = NodeId::default();
	let ghost = doc.create(Tag::Div);
	doc.append(body, ghost);
	ui!(patch doc, ghost =>
		<div class="wg-ghost" aria-hidden="true"><Face ref={&mut view} props={(&placed, face)}/></div>
	);
	doc.attach_component_sheets(ghost, "tn-widgets", &[super::WIDGETS]);
	// Float above the gallery without taking Escape from it.
	doc.show_top_layer(ghost, LayerTier::Tooltip, InputTrap::None);
	doc.add_class(bar, "dragging");
	let gap = match held {
		Held::Slot(_) => {
			doc.add_class(node, "held");
			None
		},
		Held::Tile(_) => {
			let row = app.widgets.row;
			let gap = doc.create(Tag::Span);
			doc.append(row, gap);
			ui!(patch doc, gap => <span class="wg-gap" style="display:none"/>);
			if flex {
				doc.add_class(gap, "flex");
			} else {
				let zoom = doc.current_zoom(row).max(0.01);
				doc.style(gap)
					.set(Property::Width, Length::Px(rect.w / zoom));
			}
			Some(gap)
		},
	};
	let size = app.ui.rect(view).raw();
	let Some(p) = app.widgets.editor.as_mut().and_then(|e| e.press.as_mut()) else {
		return;
	};
	p.grab = p.at - rect.origin();
	p.size = size.size();
	p.ghost = Some((ghost, view));
	p.to = to;
	p.gap = gap;
}

/// Moves the copy with the pointer and, when where it would drop changed,
/// makes way there in the bar (or closes its gap once it is out of it).
///
/// Over the bar's row, or within [`REACH`] above it, the copy rides the row
/// as a lifted tab does: centered on it, its middle within [`OVERDRAG`] of
/// the widgets' ends (the gap it opened included). It drops past the middle
/// of every widget it crossed as the bar shows them now, so a gap moves on
/// only once the copy crosses the widget beside it. Higher, it follows the
/// pointer out of the bar.
fn place(app: &mut Tern) {
	let row = app.widgets.row;
	let r = app.ui.rect(row).raw();
	let zoom = app.ui.current_zoom(row);
	let Some(p) = app.widgets.editor.as_ref().and_then(|e| e.press.as_ref()) else {
		return;
	};
	let Some((ghost, _)) = p.ghost else {
		return;
	};
	let (held, gap, prev) = (p.held, p.gap, p.to);
	let Size { w, h } = p.size;
	let over = if super::at_top(app) {
		p.at.y <= r.y + r.h + REACH * zoom
	} else {
		p.at.y >= r.y - REACH * zoom
	};
	let free = p.at - p.grab;
	// Each other widget's start and width along the row as laid out (window
	// px), and the room the copy leaves or opens.
	let ui = &app.ui;
	let span = |n: NodeId| (r.x + ui.offset_in(n, row)[0], ui.box_size(n).w);
	let spans: Vec<(f32, f32)> = others(app, held).map(span).collect();
	let room = match held {
		Held::Slot(key) => index_of(app, key).map(|_| key),
		Held::Tile(_) => gap,
	}
	.map(span);
	let Vec2 { x, y } = if over {
		let (lo, hi) = spans
			.iter()
			.chain(&room)
			.filter(|&&(_, len)| len > 0.0)
			.fold(None, |ends, &(at, len)| match ends {
				None => Some((at, at + len)),
				Some((lo, hi)) => Some((f32::min(lo, at), f32::max(hi, at + len))),
			})
			.unwrap_or((r.x, r.x + r.w));
		let reach = OVERDRAG * zoom;
		let center = (free.x + w / 2.0).clamp(lo - reach, hi + reach);
		Vec2::new(center - w / 2.0, r.y + (r.h - h) / 2.0)
	} else {
		free
	};
	let center = x + w / 2.0;
	let to = over.then(|| {
		spans
			.iter()
			.filter(|&&(at, len)| at + len / 2.0 < center)
			.count()
	});
	app.ui
		.style(ghost)
		.set(Property::Transform, Transform::translate(f64::from(x), f64::from(y)));
	app.ui.toggle_class(ghost, "out", !over);
	if to == prev {
		return;
	}
	flip(app, |app| {
		let row = app.widgets.row;
		let before = to.map(|t| others(app, held).nth(t).unwrap_or(app.widgets.empty));
		let node = match held {
			Held::Slot(key) => index_of(app, key).map(|_| key),
			Held::Tile(_) => gap,
		};
		let Some(node) = node else {
			return;
		};
		let ui = &mut app.ui;
		match before {
			Some(before) => {
				ui.insert_before(row, node, Some(before));
				ui.remove_class(node, "out");
				ui.style(node).clear(Property::Display);
			},
			None if gap == Some(node) => {
				ui.style(node).set(Property::Display, Keyword::None);
			},
			None => ui.add_class(node, "out"),
		}
	});
	if let Some(p) = app.widgets.editor.as_mut().and_then(|e| e.press.as_mut()) {
		p.to = to;
	}
}

/// The pointer let go: a lifted widget drops where the bar made way for it
/// (a tile adds its widget there, a widget moves there), or, out of the
/// bar, a widget is removed and a tile goes back. An unmoved press stays a
/// click.
fn release(app: &mut Tern) {
	let Some(p) = app.widgets.editor.as_mut().and_then(|e| e.press.take()) else {
		return;
	};
	let Some((ghost, view)) = p.ghost else {
		return;
	};
	let landed = app.ui.rect(view).raw();
	let mut list = app.session.settings.widgets.clone();
	let placed = match (p.held, p.to) {
		(Held::Tile(tile), Some(to)) => available(app, tile).map(|placed| {
			let to = to.min(list.len());
			list.insert(to, Placed::new(placed.into_owned()));
			to
		}),
		(Held::Slot(key), to) => index_of(app, key).map(|at| {
			let w = list.remove(at);
			if let Some(to) = to {
				list.insert(to.min(list.len()), w);
			}
			to.unwrap_or(usize::MAX)
		}),
		(Held::Tile(_), None) => None,
	};
	if let Some(gap) = p.gap {
		app.ui.remove(gap);
	}
	app.ui.remove_class(app.widgets.bar, "dragging");
	if let Held::Slot(root) = p.held
		&& app.ui.contains(root)
	{
		app.ui.remove_class(root, "held");
	}
	match placed {
		Some(to) if to != usize::MAX => {
			set(app, list);
			let root = slot_at(app, to);
			app.ui.remove(ghost);
			if let Some(root) = root {
				land(&mut app.ui, root, landed);
			}
		},
		Some(_) => {
			// Dragged out of the bar: removed, its copy fades where it was
			// let go.
			set(app, list);
			vanish(&mut app.ui, ghost, 0.85);
		},
		None => vanish(&mut app.ui, ghost, 1.0),
	}
}

/// Has widget `root` travel from where its copy was let go (`from`, window
/// px) into its place.
fn land(doc: &mut Document, root: NodeId, from: Rect) {
	let zoom = doc.current_zoom(root).max(0.01);
	let to = doc.rect(root).raw();
	let local = |r: Rect| Rect::from_origin_size(r.origin() / zoom, r.size() / zoom);
	motion::flip_spring(
		doc,
		root,
		local(from),
		local(to),
		super::super::tabbar::TAB_SPRING,
		Fill::Backwards,
	);
}

/// Fades copy `ghost` out (shrinking to `scale`) and removes it.
fn vanish(doc: &mut Document, ghost: NodeId, scale: f32) {
	doc.set_attr(ghost, "inert", true);
	let keys = vec![
		Keyframe::new().set(Property::Opacity, 1.0_f32),
		Keyframe::new()
			.set(Property::Opacity, 0.0_f32)
			.set(Property::Scale, Transform::scale(scale)),
	];
	let anim = doc.animate(ghost, keys, timing(SINK_MS, TimingFunction::EASE, Fill::Forwards));
	doc.on_finish(anim, move |doc| {
		if doc.contains(ghost) {
			doc.remove(ghost);
		}
	});
}

/// Ends a press: a lifted widget goes back to its place, a tile's gap
/// closes, the copy fades. Returns whether a drag was under way.
fn cancel(app: &mut Tern) -> bool {
	let Some(p) = app.widgets.editor.as_mut().and_then(|e| e.press.take()) else {
		return false;
	};
	let Some((ghost, _)) = p.ghost else {
		return false;
	};
	flip(app, |app| {
		if let Some(gap) = p.gap {
			app.ui.remove(gap);
		}
		if let Held::Slot(key) = p.held
			&& let Some(at) = index_of(app, key)
		{
			let root = key;
			let before = slot_at(app, at + 1).unwrap_or(app.widgets.empty);
			let row = app.widgets.row;
			app.ui.insert_before(row, root, Some(before));
			app.ui.remove_class(root, "held");
			app.ui.remove_class(root, "out");
		}
	});
	app.ui.remove_class(app.widgets.bar, "dragging");
	vanish(&mut app.ui, ghost, 1.0);
	true
}

/// The localized name shown in the widget editor.
pub(super) fn builtin_name(value: Builtin) -> std::borrow::Cow<'static, str> {
	match value {
		Builtin::Cwd => tr!("widgets.builtin_names.cwd"),
		Builtin::Git => tr!("widgets.builtin_names.git"),
		Builtin::Lsp => tr!("widgets.builtin_names.lsp"),
		Builtin::Run => tr!("widgets.builtin_names.run"),
		Builtin::Lines => tr!("widgets.builtin_names.lines"),
		Builtin::Size => tr!("widgets.builtin_names.size"),
		Builtin::Status => tr!("widgets.builtin_names.status"),
		Builtin::Cpu => tr!("widgets.builtin_names.cpu"),
		Builtin::Memory => tr!("widgets.builtin_names.memory"),
		Builtin::Gpu => tr!("widgets.builtin_names.gpu"),
		Builtin::Disk => tr!("widgets.builtin_names.disk"),
		Builtin::Network => tr!("widgets.builtin_names.network"),
		Builtin::Load => tr!("widgets.builtin_names.load"),
		Builtin::Agents => tr!("widgets.builtin_names.agents"),
		Builtin::Clock => tr!("widgets.builtin_names.clock"),
		Builtin::Version => tr!("widgets.builtin_names.version"),
		Builtin::Spacer => tr!("widgets.builtin_names.spacer"),
	}
}

/// The localized about shown in the widget editor.
fn builtin_about(value: Builtin) -> std::borrow::Cow<'static, str> {
	match value {
		Builtin::Cwd => tr!("widgets.builtin_descriptions.cwd"),
		Builtin::Git => tr!("widgets.builtin_descriptions.git"),
		Builtin::Lsp => tr!("widgets.builtin_descriptions.lsp"),
		Builtin::Run => tr!("widgets.builtin_descriptions.run"),
		Builtin::Lines => tr!("widgets.builtin_descriptions.lines"),
		Builtin::Size => tr!("widgets.builtin_descriptions.size"),
		Builtin::Status => tr!("widgets.builtin_descriptions.status"),
		Builtin::Cpu => tr!("widgets.builtin_descriptions.cpu"),
		Builtin::Memory => tr!("widgets.builtin_descriptions.memory"),
		Builtin::Gpu => tr!("widgets.builtin_descriptions.gpu"),
		Builtin::Disk => tr!("widgets.builtin_descriptions.disk"),
		Builtin::Network => tr!("widgets.builtin_descriptions.network"),
		Builtin::Load => tr!("widgets.cards_cpu.load_average_over_1_5_and_15_minutes"),
		Builtin::Agents => tr!("widgets.builtin_descriptions.agents"),
		Builtin::Clock => tr!("widgets.builtin_descriptions.clock"),
		Builtin::Version => tr!("widgets.builtin_descriptions.version"),
		Builtin::Spacer => tr!("widgets.builtin_descriptions.spacer"),
	}
}

/// The localized label shown in the widget editor.
fn look_name(value: Look) -> std::borrow::Cow<'static, str> {
	match value {
		Look::Plain => tr!("widgets.looks.plain"),
		Look::Pills => tr!("widgets.looks.pills"),
		Look::Outline => tr!("widgets.looks.outline"),
		Look::Divided => tr!("widgets.looks.divided"),
	}
}

/// The localized title shown in the widget editor.
fn group_title(value: Group) -> std::borrow::Cow<'static, str> {
	match value {
		Group::Pane => tr!("widgets.editor_groups.pane"),
		Group::System => tr!("widgets.editor_groups.system"),
		Group::Usage => tr!("widgets.editor_groups.usage"),
		Group::General => tr!("widgets.editor_groups.general"),
		Group::Plugins => tr!("widgets.editor_groups.plugins"),
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{session::Session, settings::Settings};

	fn app() -> Tern {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1100.0, 640.0, 1.0);
		app.render();
		app.ui.update(1000.0);
		app
	}

	fn with_terminal(test: impl FnOnce(&mut Tern, NodeId)) {
		let mut session = Session::new(Settings::default(), PathBuf::from("/tmp"), true);
		let pane = session.focus_id().unwrap();
		let (_inbox, written) = crate::session::tests::heard_pane(&mut session, pane);
		let mut app = Tern::new(session);
		app.ui.set_viewport(1100.0, 640.0, 1.0);
		crate::view::keys::apply(&mut app);
		app.render();
		app.ui.update(1000.0);
		let input = app.stage.grid(&app.ui, pane).unwrap().input();
		app.ui.focus(input);
		assert_eq!(app.ui.focused(), Some(input));
		written.lock().clear();
		test(&mut app, input);
		assert_eq!(app.ui.focused(), Some(input));
		assert!(written.lock().is_empty());
	}

	fn escape(app: &mut Tern) {
		crate::view::extrakeys::press_key(app, Key::Escape);
		app.drain_deferred();
	}

	#[test]
	fn escape_closes_the_editor_even_if_the_terminal_regains_focus() {
		with_terminal(|app, input| {
			edit(app);
			app.render();
			app.ui.focus(input);
			assert_eq!(app.ui.focused(), Some(input));
			escape(app);
			assert!(!editing(app));
		});
	}

	#[test]
	fn escape_cancels_a_drag_before_closing_the_editor() {
		with_terminal(|app, _| {
			edit(app);
			app.render();
			app.ui.update(1100.0);
			let gallery = app.widgets.editor.as_ref().unwrap().gallery;
			let tile = app.ui.focused().unwrap();
			assert!(app.ui.ancestors(tile).any(|n| n == gallery));
			let at = app.ui.rect(tile).raw().center();
			press(app, Held::Tile(tile), PointerButton::Primary, Modifiers::default(), at);
			follow(app, at + Vec2::new(10.0, 10.0));
			assert!(app.ui.has_class(app.widgets.bar, "dragging"));
			escape(app);
			assert!(editing(app));
			assert!(!app.ui.has_class(app.widgets.bar, "dragging"));
			escape(app);
			assert!(!editing(app));
		});
	}

	#[test]
	fn escape_closes_the_widget_menu_before_the_editor() {
		with_terminal(|app, _| {
			app.session.set_widgets(vec![Placed::new("cpu")]);
			edit(app);
			app.ui.update(1100.0);
			let slot = slot_at(app, 0).unwrap();
			app.ui.focus(slot);
			open_menu(app, slot);
			assert!(menus::is_open(app));
			escape(app);
			assert!(!menus::is_open(app));
			assert!(editing(app));
			escape(app);
			assert!(!editing(app));
		});
	}

	/// The editor opens an empty bar, offers every builtin by section, and
	/// a click on a tile adds its widget once: its tile then dims.
	#[test]
	fn the_editor_opens_an_empty_bar_and_tiles_add_their_widget_once() {
		let mut app = app();
		let html = app.ui.root();
		assert!(!app.ui.has_class(html, "tn-widgets"), "an empty bar hides");
		edit(&mut app);
		assert!(app.ui.has_class(html, "tn-widgets"), "the editor opens it");
		let ed = app.widgets.editor.as_ref().expect("editor");
		let cpu = app
			.ui
			.query_all_in(ed.gallery, ".wg-tile[data-tile=cpu]")
			.unwrap()[0];
		let section = app.ui.closest(cpu, ".wg-sec").unwrap();
		assert_eq!(
			app.ui.attr(section, "aria-label").unwrap().text().unwrap(),
			group_title(Group::System)
		);
		add(&mut app, cpu);
		add(&mut app, cpu);
		assert_eq!(app.session.settings.widgets, [Placed::new("cpu")]);
		assert!(app.ui.has_class(cpu, "placed"));
		done(&mut app);
		assert!(app.ui.has_class(html, "tn-widgets"), "a bar holding a widget stays");
	}

	/// A tile dragged past the bar's last widget opens its gap after that
	/// widget, not at the bar's start, and drops at the end.
	#[test]
	fn a_tile_dragged_past_the_last_widget_opens_its_gap_at_the_end() {
		use stencil_ui::{InputEvent, Modifiers, Pointer};

		let mut app = app();
		app.session.set_widgets(vec![Placed::new("cpu")]);
		edit(&mut app);
		app.ui.update(1100.0);
		let ed = app.widgets.editor.as_ref().expect("editor");
		let cwd = app
			.ui
			.query_all_in(ed.gallery, ".wg-tile[data-tile=cwd]")
			.unwrap()[0];
		let tile = app.ui.rect(cwd).raw();
		let bar = app.ui.rect(app.widgets.bar).raw();
		let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
		let c = tile.center();
		app.ui.handle_input(InputEvent::PointerDown {
			x: c.x,
			y: c.y,
			button,
			clicks: 1,
			pointer,
			mods,
		});
		app.drain_deferred();
		let end = (bar.x + bar.w - 60.0, bar.center().y);
		for (x, y) in [(c.x + 10.0, c.y + 10.0), end] {
			app.ui
				.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
			app.drain_deferred();
		}
		let row = app.ui.children(app.widgets.row).to_vec();
		let at = |node: NodeId| row.iter().position(|&n| n == node);
		let gap = row
			.iter()
			.position(|&n| app.ui.has_class(n, "wg-gap"))
			.expect("a gap opened");
		assert!(at(slot_at(&app, 0).unwrap()) < Some(gap), "the gap opens after the CPU widget");
		let (x, y) = end;
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		app.drain_deferred();
		assert_eq!(app.session.settings.widgets, [Placed::new("cpu"), Placed::new("cwd")]);
	}

	/// Spaces come in any number; ⌥→ moves a widget and ⌫ removes it.
	#[test]
	fn keys_move_and_remove_widgets_in_the_editor() {
		let mut app = app();
		app.session.set_widgets(vec![
			Placed::new("cwd"),
			Placed::new("spacer"),
			Placed::new("clock"),
		]);
		edit(&mut app);
		let gallery = app.widgets.editor.as_ref().expect("editor").gallery;
		let spacer = app
			.ui
			.query_all_in(gallery, ".wg-tile[data-tile=spacer]")
			.unwrap()[0];
		add(&mut app, spacer);
		let ids = |app: &Tern| {
			app.session
				.settings
				.widgets
				.iter()
				.map(|w| w.id.clone())
				.collect::<Vec<_>>()
		};
		assert_eq!(ids(&app), ["cwd", "spacer", "clock", "spacer"]);
		let root = slot_at(&app, 0).unwrap();
		app.ui.focus(root);
		let press = |app: &mut Tern, key: Key, alt: bool| {
			let mods = stencil_ui::Modifiers { alt, ..Default::default() };
			let event = stencil_ui::InputEvent::KeyDown {
				key,
				mods,
				repeat: false,
				physical: Default::default(),
			};
			app.ui.handle_input(event);
			app.drain_deferred();
		};
		press(&mut app, Key::Right, true);
		assert_eq!(ids(&app), ["spacer", "cwd", "clock", "spacer"]);
		assert_eq!(app.ui.focused(), Some(root), "the moved widget keeps focus");
		press(&mut app, Key::Backspace, false);
		assert_eq!(ids(&app), ["spacer", "clock", "spacer"]);
	}
}

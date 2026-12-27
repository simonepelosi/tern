//! Tree mapping (roles, names, pruning, states), change detection and
//! actions over small laid-out documents.

use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use accesskit::{
	Action, ActionData, ActionRequest, Node, Role, TextPosition, TextSelection, Toggled, TreeId,
	TreeUpdate,
};
use accesskit_consumer::{NodeRef, Tree, TreeChangeHandler};
use stencil_hash::HashSet;

use super::{Pending, WINDOW, node_id};
use crate::{
	AccessibleText, Document, EditContext, Event, EventKind, InlineStyle, InputEvent, Modifiers,
	NodeId, PointerButton, ScrollPhase, SvgElement, Tag, css::Property, gfx,
};

struct App {
	ui:  Document,
	log: Rc<RefCell<Vec<String>>>,
}

fn app() -> App {
	let mut ui = Document::new();
	let css = "html, body { margin: 0 } .scroll { height: 40px; overflow: auto }";
	let errors = ui.add_sheet("base.css", css);
	assert!(errors.is_empty(), "{errors:?}");
	App { ui, log: Rc::new(RefCell::new(Vec::new())) }
}

/// Appends a `tag` with `attrs` to `parent`.
fn el(app: &mut App, parent: NodeId, tag: Tag, attrs: &[(&str, &'static str)]) -> NodeId {
	let node = app.ui.create(tag);
	for &(name, value) in attrs {
		app.ui.set_attr(node, name, value);
	}
	app.ui.append(parent, node);
	node
}

/// Lays the document out and builds its complete tree.
fn tree(app: &mut App) -> TreeUpdate {
	app.ui.update(0.0);
	app.ui.accessibility_tree(Some("Test"))
}

/// The node for element `id`, if exposed.
fn find(update: &TreeUpdate, id: NodeId) -> Option<&Node> {
	let id = node_id(id);
	update
		.nodes
		.iter()
		.find(|(n, _)| *n == id)
		.map(|(_, node)| node)
}

fn node(update: &TreeUpdate, id: NodeId) -> &Node {
	find(update, id).expect("exposed")
}

fn request(target: NodeId, action: Action, data: Option<ActionData>) -> ActionRequest {
	ActionRequest { action, target_tree: TreeId::ROOT, target_node: node_id(target), data }
}

fn act(app: &mut App, target: NodeId, action: Action, data: Option<ActionData>) -> bool {
	app.ui.update(0.0);
	app.ui.accessibility_action(&request(target, action, data))
}

/// Ignores a consumer tree's change notifications.
struct Quiet;

impl TreeChangeHandler for Quiet {
	fn node_added(&mut self, _: &NodeRef) {}

	fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}

	fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}

	fn node_removed(&mut self, _: &NodeRef) {}
}

/// The tree a platform adapter holds (AccessKit's consumer), fed the
/// document's incremental updates.
struct Platform {
	tree: Tree,
	/// Every id an update carried.
	sent: HashSet<accesskit::NodeId>,
}

impl Platform {
	/// Lays out and takes the first (complete) update.
	fn new(app: &mut App) -> Self {
		app.ui.update(0.0);
		let update = app
			.ui
			.accessibility_update(Some("Test"), false)
			.expect("first update");
		assert!(update.tree.is_some(), "the first update is complete");
		let sent = update.nodes.iter().map(|(id, _)| *id).collect();
		Self { tree: Tree::new(update, true), sent }
	}

	/// Lays out, applies the update (the consumer panics on an inconsistent
	/// one) and checks the platform's tree equals a fresh complete build.
	/// Returns how many nodes the update carried.
	fn sync(&mut self, app: &mut App, step: &str) -> usize {
		app.ui.update(0.0);
		let count = match app.ui.accessibility_update(Some("Test"), false) {
			Some(update) => {
				assert!(update.tree.is_none(), "{step}: incremental updates leave the tree info out");
				let count = update.nodes.len();
				self.sent.extend(update.nodes.iter().map(|(id, _)| *id));
				self.tree.update_and_process_changes(update, &mut Quiet);
				count
			},
			None => 0,
		};
		let fresh = app.ui.accessibility_tree(Some("Test"));
		let expected: BTreeMap<_, _> = fresh.nodes.into_iter().collect();
		let state = self.tree.state();
		let mut held = BTreeMap::new();
		let mut stack = vec![state.root()];
		while let Some(node) = stack.pop() {
			held.insert(node.locate().0, node.data().clone());
			stack.extend(node.children());
		}
		for (id, node) in &expected {
			assert_eq!(held.get(id), Some(node), "{step}: node {id:?}");
		}
		for (id, node) in &held {
			assert!(expected.contains_key(id), "{step}: stale node {id:?} {node:?}");
		}
		for &id in &self.sent {
			if !expected.contains_key(&id) {
				let orphan = state.node_by_tree_local_id(id, TreeId::ROOT);
				assert!(orphan.is_none(), "{step}: unreachable node {id:?} kept");
			}
		}
		let focus = state.focus().map(|node| node.locate().0);
		assert_eq!(focus, Some(fresh.focus), "{step}: focus");
		count
	}
}

#[test]
fn incremental_updates_match_a_complete_build() {
	let mut app = app();
	let body = app.ui.body();
	let nav = el(&mut app, body, Tag::Nav, &[]);
	let list = el(&mut app, nav, Tag::Ul, &[]);
	let mut items = Vec::new();
	for name in ["Home", "Docs", "Blog"] {
		let li = el(&mut app, list, Tag::Li, &[]);
		let link = el(&mut app, li, Tag::A, &[("href", "#")]);
		app.ui.append_text(link, name);
		items.push(li);
	}
	let main = el(&mut app, body, Tag::Main, &[]);
	let heading = el(&mut app, main, Tag::H1, &[]);
	let title = app.ui.append_text(heading, "Title");
	let caption = el(&mut app, main, Tag::Span, &[("id", "cap")]);
	let caption_text = app.ui.append_text(caption, "Caption");
	let labeled = el(&mut app, main, Tag::Button, &[("aria-labelledby", "cap")]);
	app.ui.append_text(labeled, "content");
	let scroller = el(&mut app, main, Tag::Div, &[]);
	app.ui.add_class(scroller, "scroll");
	for row in 0..8 {
		let p = el(&mut app, scroller, Tag::P, &[]);
		app.ui.append_text(p, &format!("row {row}"));
	}
	let label = el(&mut app, main, Tag::Label, &[("for", "name")]);
	let label_text = app.ui.append_text(label, "Your name");
	let field = el(&mut app, main, Tag::Input, &[("id", "name")]);
	let wrapper = el(&mut app, main, Tag::Label, &[]);
	let wrapped_text = app.ui.append_text(wrapper, "Wrapped");
	let wrapped = el(&mut app, wrapper, Tag::Input, &[]);
	// A field moving out of a label to the same spot (only its name changes).
	let pinned = "position:absolute;left:0;top:300px;width:200px";
	let holder = el(&mut app, main, Tag::Label, &[]);
	app.ui.set_style(holder, pinned);
	let spot = el(&mut app, main, Tag::Div, &[]);
	app.ui.set_style(spot, pinned);
	let loose = el(&mut app, holder, Tag::Div, &[]);
	let inner = el(&mut app, loose, Tag::Div, &[]);
	let loose_field = el(&mut app, inner, Tag::Input, &[("title", "Loose")]);
	app.ui.append_text(holder, "Held");
	let fake = el(&mut app, main, Tag::Div, &[("role", "button")]);
	let fake_item = el(&mut app, fake, Tag::Div, &[("role", "listitem")]);
	app.ui.append_text(fake_item, "inside");
	app.ui
		.on(fake, EventKind::Click, |_: &mut Document, _: &mut Event| {});
	let para = el(&mut app, main, Tag::P, &[]);
	app.ui.append_text(para, "Some ");
	let emphasis = el(&mut app, para, Tag::Span, &[("aria-label", "inline")]);
	app.ui.append_text(emphasis, "inline");
	app.ui.append_text(para, " text");
	let aside = el(&mut app, body, Tag::Aside, &[]);
	let note = el(&mut app, aside, Tag::P, &[]);
	app.ui.append_text(note, "Aside");
	// A generic element exposed only once it gets a name (and its wrapper
	// only once it has something to say).
	let source = el(&mut app, body, Tag::Span, &[("id", "late")]);
	let generic = el(&mut app, body, Tag::Div, &[]);
	let named = el(&mut app, generic, Tag::Div, &[("aria-labelledby", "late")]);
	let presentational = el(&mut app, body, Tag::Ul, &[("role", "presentation")]);
	let flat = el(&mut app, presentational, Tag::Li, &[]);
	let flat_text = app.ui.append_text(flat, "flattened");
	let editor = el(&mut app, body, Tag::Div, &[]);
	app.ui.set_style(editor, "height:60px");
	app.ui
		.set_edit_context(editor, Some(EditContext { multiline: true, read_only: false }));
	let window = |text: &str| AccessibleText {
		text:       text.to_owned(),
		start_line: 0,
		selection:  (0, 0),
		line_rects: vec![
			gfx::Rect::new(0.0, 0.0, 100.0, 20.0),
			gfx::Rect::new(0.0, 20.0, 100.0, 20.0),
		],
	};
	app.ui.set_edit_text(editor, window("fn main() {\n}"));
	let mut platform = Platform::new(&mut app);
	let total = app.ui.accessibility_tree(Some("Test")).nodes.len();

	assert_eq!(platform.sync(&mut app, "unchanged"), 0, "no change, no update");

	app.ui.set_attr(labeled, "aria-pressed", "true");
	let count = platform.sync(&mut app, "attribute");
	assert!(count <= 2, "an attribute change sends its element: {count} of {total}");

	app.ui.set_text(title, "A longer title");
	let count = platform.sync(&mut app, "text");
	assert!(count <= 3, "a text change sends its text and heading: {count} of {total}");

	app.ui.set_text(caption_text, "Renamed caption");
	platform.sync(&mut app, "labelledby target text");
	let button = app.ui.accessibility_tree(Some("Test"));
	assert_eq!(node(&button, labeled).label(), Some("Renamed caption"));

	app.ui.set_attr(caption, "id", "other");
	platform.sync(&mut app, "labelledby target id");
	app.ui.set_attr(labeled, "aria-labelledby", "other");
	platform.sync(&mut app, "labelledby list");
	app.ui.detach(caption);
	platform.sync(&mut app, "labelledby target detached");
	app.ui.insert_before(main, caption, Some(labeled));
	platform.sync(&mut app, "labelledby target attached");

	app.ui.set_text(label_text, "Full name");
	platform.sync(&mut app, "label for text");
	app.ui.set_text(wrapped_text, "Enclosing");
	platform.sync(&mut app, "enclosing label text");
	app.ui.set_attr(label, "for", "missing");
	platform.sync(&mut app, "label for target");
	app.ui.set_input_value(wrapped, "typed value");
	platform.sync(&mut app, "field value");
	app.ui.append(spot, loose);
	platform.sync(&mut app, "field moved out of a label");
	assert_eq!(node(&app.ui.accessibility_tree(Some("Test")), loose_field).label(), Some("Loose"));
	let first = app.ui.children(holder).first().copied();
	app.ui.insert_before(holder, loose, first);
	platform.sync(&mut app, "field moved into a label");
	assert_eq!(node(&app.ui.accessibility_tree(Some("Test")), loose_field).label(), Some("Held"));

	let li = el(&mut app, list, Tag::Li, &[]);
	let link = el(&mut app, li, Tag::A, &[("href", "#new")]);
	app.ui.append_text(link, "New");
	items.push(li);
	platform.sync(&mut app, "insert subtree");
	app.ui.remove(items[1]);
	platform.sync(&mut app, "remove subtree");

	app.ui.set_scroll(scroller, 0.0, 30.0);
	let count = platform.sync(&mut app, "scroll");
	assert_eq!(count, 1, "a scroll sends its container alone");

	app.ui.set_style(aside, "display:none");
	platform.sync(&mut app, "display none");
	app.ui.set_text(note, "Changed while hidden");
	platform.sync(&mut app, "hidden change");
	app.ui.set_style(aside, "");
	platform.sync(&mut app, "display restored");
	app.ui.set_style(nav, "visibility:hidden");
	platform.sync(&mut app, "visibility hidden");
	app.ui.set_style(link, "visibility:visible");
	platform.sync(&mut app, "visible inside hidden");
	app.ui.set_style(nav, "");
	platform.sync(&mut app, "visibility restored");
	app.ui.set_attr(main, "aria-hidden", "true");
	platform.sync(&mut app, "aria-hidden");
	app.ui.set_text(title, "Changed under aria-hidden");
	platform.sync(&mut app, "aria-hidden change");
	app.ui.remove_attr(main, "aria-hidden");
	platform.sync(&mut app, "aria-hidden removed");

	app.ui.focus(field);
	platform.sync(&mut app, "focus");
	app.ui.focus(labeled);
	platform.sync(&mut app, "focus moved");
	app.ui.set_style(labeled, "display:none");
	platform.sync(&mut app, "focused hidden");
	app.ui.set_style(labeled, "");
	platform.sync(&mut app, "focused shown");

	app.ui.set_attr(fake, "role", "list");
	platform.sync(&mut app, "leaf role to container");
	app.ui
		.on(main, EventKind::PointerDown, |_: &mut Document, _: &mut Event| {});
	platform.sync(&mut app, "context menu handler");
	app.ui.off(main, EventKind::PointerDown);
	platform.sync(&mut app, "context menu handler removed");

	app.ui.append(aside, para);
	platform.sync(&mut app, "reparent");
	app.ui.set_style(main, "transform:translateX(12px)");
	platform.sync(&mut app, "transform");
	let spacer = app.ui.create(Tag::Div);
	app.ui.set_style(spacer, "height:50px");
	app.ui.insert_before(body, spacer, Some(nav));
	platform.sync(&mut app, "layout shift");
	app.ui.set_style(para, "color:red");
	assert_eq!(platform.sync(&mut app, "color"), 0, "color is not in the tree");

	let late = app.ui.append_text(source, "Late name");
	platform.sync(&mut app, "generic named");
	assert_eq!(node(&app.ui.accessibility_tree(Some("Test")), named).label(), Some("Late name"));
	app.ui.set_text(late, "");
	platform.sync(&mut app, "generic unnamed");
	app.ui.set_attr(presentational, "role", "list");
	platform.sync(&mut app, "presentation dropped");
	app.ui.set_text(flat_text, "listed");
	platform.sync(&mut app, "listed text");
	app.ui.set_attr(presentational, "role", "presentation");
	platform.sync(&mut app, "presentation again");
	app.ui
		.set_edit_text(editor, window("fn main() {\n\tprintln!();\n}"));
	platform.sync(&mut app, "edit text");
	app.ui.set_style(spacer, "height:80px");
	platform.sync(&mut app, "edit context moved");

	app.ui.detach(note);
	platform.sync(&mut app, "detach");
	app.ui.set_text(note, "Edited while detached");
	platform.sync(&mut app, "detached change");
	app.ui.append(main, note);
	platform.sync(&mut app, "reattach");
	// More changes than nodes: every node is rebuilt.
	let churn: Vec<NodeId> = (0..150)
		.map(|i| {
			let p = el(&mut app, body, Tag::P, &[]);
			app.ui.append_text(p, &format!("churn {i}"));
			p
		})
		.collect();
	for p in churn {
		app.ui.remove(p);
	}
	app.ui.set_text(title, "After churn");
	platform.sync(&mut app, "churn");

	for &li in &items {
		if app.ui.contains(li) {
			app.ui.remove(li);
		}
	}
	platform.sync(&mut app, "clear children");
	app.ui.remove(scroller);
	platform.sync(&mut app, "remove scroller");
}

/// Checks the platform's bounds of `nodes` (through the transforms of their
/// ancestors) against their border boxes in viewport CSS px.
fn check_rects(platform: &Platform, app: &App, nodes: &[NodeId], step: &str) {
	let state = platform.tree.state();
	for &id in nodes {
		let held = state
			.node_by_tree_local_id(node_id(id), TreeId::ROOT)
			.expect("held");
		let b = held.bounding_box().expect("bounds");
		let r = app.ui.rect_now(id).raw();
		let near = |a: f64, b: f32| (a - f64::from(b)).abs() < 1e-3;
		assert!(
			near(b.x0, r.x) && near(b.y0, r.y) && near(b.x1, r.right()) && near(b.y1, r.bottom()),
			"{step}: {id:?} {b:?} vs {r:?}"
		);
	}
}

#[test]
fn scrolled_content_keeps_its_bounds_in_the_container_space() {
	let mut app = app();
	let body = app.ui.body();
	let scroller = el(&mut app, body, Tag::Div, &[]);
	app.ui.add_class(scroller, "scroll");
	let region = el(&mut app, scroller, Tag::Section, &[("aria-label", "Rows")]);
	// A sticky heading deep in the container, and a box placed by a
	// containing block above it: both move in its content space as it
	// scrolls, without their parents' frames changing.
	let sticky = el(&mut app, region, Tag::H2, &[]);
	app.ui
		.set_style(sticky, "position:sticky;top:0;height:10px;margin:0");
	app.ui.append_text(sticky, "Pinned");
	let placed = el(&mut app, region, Tag::Button, &[]);
	app.ui
		.set_style(placed, "position:absolute;left:10px;top:10px;width:20px;height:10px");
	app.ui.append_text(placed, "Placed");
	let mut rows = Vec::new();
	for row in 0..8 {
		let p = el(&mut app, region, Tag::P, &[]);
		app.ui.append_text(p, &format!("row {row}"));
		rows.push(p);
	}
	let mut boxes = vec![scroller, region, sticky, placed];
	boxes.extend(&rows);
	let mut platform = Platform::new(&mut app);
	check_rects(&platform, &app, &boxes, "start");

	for (step, y) in [("scroll", 30.0), ("scroll further", 57.25), ("scroll back", 0.5)] {
		app.ui.set_scroll(scroller, 0.0, y);
		let count = platform.sync(&mut app, step);
		assert!(count <= 4, "{step}: the container and what moves in it, not the rows: {count}");
		check_rects(&platform, &app, &boxes, step);
	}

	let spacer = app.ui.create(Tag::Div);
	app.ui.set_style(spacer, "height:25px");
	app.ui.insert_before(body, spacer, Some(scroller));
	platform.sync(&mut app, "container moved");
	check_rects(&platform, &app, &boxes, "container moved");

	// Rotated, the container's content is no longer in its space.
	app.ui.set_style(scroller, "transform:rotate(10deg)");
	platform.sync(&mut app, "rotated");
	check_rects(&platform, &app, &boxes, "rotated");
	app.ui.set_scroll(scroller, 0.0, 20.0);
	platform.sync(&mut app, "rotated scroll");
	check_rects(&platform, &app, &boxes, "rotated scroll");
	app.ui.set_style(scroller, "");
	platform.sync(&mut app, "unrotated");
	check_rects(&platform, &app, &boxes, "unrotated");
}

#[test]
fn a_moved_layer_carries_its_content() {
	let mut app = app();
	let body = app.ui.body();
	let layer = el(&mut app, body, Tag::Section, &[("aria-label", "Transcript")]);
	let place =
		|top: f32| InlineStyle::from("position:absolute;left:0;width:300px").with(Property::Top, top);
	app.ui.set_style(layer, place(0.0));
	let mut rows = Vec::new();
	let mut texts = Vec::new();
	for row in 0..12 {
		// A silent generic wrapper: left out, its paragraph joins the layer.
		let card = el(&mut app, layer, Tag::Div, &[]);
		let p = el(&mut app, card, Tag::P, &[]);
		texts.push(app.ui.append_text(p, &format!("row {row}")));
		rows.push(p);
	}
	let mut boxes = vec![layer];
	boxes.extend(&rows);
	let mut platform = Platform::new(&mut app);
	check_rects(&platform, &app, &boxes, "start");

	for (step, top) in [("moved", -120.0), ("moved again", 37.5)] {
		app.ui.set_style(layer, place(top));
		assert_eq!(platform.sync(&mut app, step), 1, "{step}: the layer alone, not its rows");
		check_rects(&platform, &app, &boxes, step);
	}

	// The last row growing grows the layer; the rows above it stay put.
	let last = *texts.last().expect("rows");
	app.ui
		.set_text(last, "the last row grows over several lines as its text streams in");
	let count = platform.sync(&mut app, "grown");
	assert!(count <= 3, "the text, its paragraph and the layer: {count}");
	check_rects(&platform, &app, &boxes, "grown");
}

#[test]
fn a_moved_block_sends_itself_and_what_sticks_in_it() {
	let mut app = app();
	let body = app.ui.body();
	// A clipping pane of placed blocks, as a terminal places its surfaces:
	// each block a layer whose bar sticks to the pane's top over its rows.
	let pane = el(&mut app, body, Tag::Div, &[("aria-label", "Pane")]);
	app.ui
		.set_style(pane, "position:relative;height:200px;overflow:hidden");
	let place =
		|top: f32| InlineStyle::from("position:absolute;left:0;width:300px").with(Property::Top, top);
	let mut blocks = Vec::new();
	let mut boxes = vec![pane];
	for (index, top) in [0.0, 120.0].into_iter().enumerate() {
		let block = el(&mut app, pane, Tag::Section, &[("aria-label", "Block")]);
		app.ui.set_style(block, place(top));
		let bar = el(&mut app, block, Tag::H2, &[]);
		app.ui
			.set_style(bar, "position:sticky;top:0;height:10px;margin:0");
		app.ui.append_text(bar, &format!("block {index}"));
		boxes.extend([block, bar]);
		for row in 0..4 {
			let p = el(&mut app, block, Tag::P, &[]);
			app.ui.set_style(p, "height:20px;margin:0");
			app.ui.append_text(p, &format!("row {row}"));
			boxes.push(p);
		}
		blocks.push(block);
	}
	let mut platform = Platform::new(&mut app);
	check_rects(&platform, &app, &boxes, "start");

	// In view its bar keeps its place in the block: the block's transform
	// alone changes.
	app.ui.set_style(blocks[0], place(30.0));
	assert_eq!(platform.sync(&mut app, "moved"), 1, "the block alone, not its bar or rows");
	check_rects(&platform, &app, &boxes, "moved");

	// Above the pane's top, its bar sticks: the block, the bar and its text.
	app.ui.set_style(blocks[0], place(-40.0));
	assert_eq!(platform.sync(&mut app, "stuck"), 3, "the block and its stuck bar");
	check_rects(&platform, &app, &boxes, "stuck");

	// The other block moving leaves the first and its stuck bar be.
	app.ui.set_style(blocks[1], place(100.0));
	assert_eq!(platform.sync(&mut app, "other moved"), 1, "the other block alone");
	check_rects(&platform, &app, &boxes, "other moved");
}

#[test]
fn changes_away_from_the_focus_may_wait() {
	let mut app = app();
	let body = app.ui.body();
	let log = el(&mut app, body, Tag::P, &[]);
	let line = app.ui.append_text(log, "one");
	let field = el(&mut app, body, Tag::Input, &[]);
	let list = el(&mut app, body, Tag::Div, &[("role", "listbox"), ("tabindex", "0")]);
	let option = el(&mut app, list, Tag::Div, &[("role", "option"), ("aria-selected", "false")]);
	app.ui.append_text(option, "Pick");
	app.ui.focus(field);
	let pending = |app: &mut App, title: &str| {
		app.ui.update(0.0);
		app.ui.accessibility_pending(Some(title))
	};
	let send = |app: &mut App| {
		assert!(app.ui.accessibility_update(Some("T"), false).is_some());
	};
	assert_eq!(pending(&mut app, "T"), Pending::Urgent, "the first tree");
	send(&mut app);
	assert_eq!(pending(&mut app, "T"), Pending::None);

	app.ui.set_text(line, "two");
	assert_eq!(pending(&mut app, "T"), Pending::Deferrable, "content away from the focus");
	assert_eq!(pending(&mut app, "T"), Pending::Deferrable, "still waiting");
	app.ui.set_input_value(field, "typed");
	assert_eq!(pending(&mut app, "T"), Pending::Urgent, "typing into the focused field");
	send(&mut app);
	assert_eq!(pending(&mut app, "T"), Pending::None);

	app.ui.focus(list);
	assert_eq!(pending(&mut app, "T"), Pending::Urgent, "focus moved");
	send(&mut app);
	app.ui.set_attr(option, "aria-selected", "true");
	assert_eq!(pending(&mut app, "T"), Pending::Urgent, "inside the focused element");
	send(&mut app);
	assert_eq!(pending(&mut app, "Renamed"), Pending::Deferrable, "the title");

	// Geometry alone waits for a wheel scroll to pause, waking the host then.
	// Immediate wheel travel keeps the pause timing independent of glides.
	app.ui.host.prefs.smooth_scroll = false;
	let scroller = el(&mut app, body, Tag::Div, &[]);
	app.ui.add_class(scroller, "scroll");
	let tall = el(&mut app, scroller, Tag::P, &[]);
	app.ui.set_style(tall, "height:200px;margin:0");
	app.ui.append_text(tall, "Tall");
	app.ui.update(0.0);
	let r = app.ui.rect_now(scroller).raw();
	let wheel = InputEvent::Wheel {
		x:        r.x + 5.0,
		y:        r.y + 5.0,
		dx:       0.0,
		dy:       10.0,
		precise:  false,
		phase:    ScrollPhase::None,
		momentum: ScrollPhase::None,
		mods:     Modifiers::default(),
	};
	// The first tick also moves hover onto the scroller.
	app.ui.handle_input(wheel.clone());
	app.ui.update(0.0);
	app.ui.accessibility_update(Some("T"), false);
	app.ui.handle_input(wheel);
	assert_eq!(pending(&mut app, "T"), Pending::None, "scrolling under the wheel");
	assert!(app.ui.wake.is_some_and(|at| at <= 100.0), "a frame when the scroll pauses");
	app.ui.update(150.0);
	assert_eq!(app.ui.accessibility_pending(Some("T")), Pending::Deferrable, "paused");
}

/// A rebuilt element keeps its text children unless what they show of its
/// style changed: their values follow its `white-space`, their bounds a
/// sibling joining.
#[test]
fn text_follows_its_parents_whitespace_and_siblings() {
	let mut app = app();
	let body = app.ui.body();
	let p = el(&mut app, body, Tag::P, &[]);
	app.ui.append_text(p, "two  spaced\nwords");
	let mut platform = Platform::new(&mut app);
	app.ui.set_style(p, "white-space:pre");
	assert!(platform.sync(&mut app, "whitespace preserved") > 0);
	let more = el(&mut app, p, Tag::Span, &[]);
	app.ui.append_text(more, "more");
	let first = app.ui.children(p).first().copied();
	app.ui.insert_before(p, more, first);
	platform.sync(&mut app, "a sibling joined before it");
	app.ui.set_style(p, "");
	assert!(platform.sync(&mut app, "whitespace collapsed") > 0);
}

#[test]
fn full_updates_resend_the_tree() {
	let mut app = app();
	let body = app.ui.body();
	let p = el(&mut app, body, Tag::P, &[]);
	let text = app.ui.append_text(p, "one");
	let mut platform = Platform::new(&mut app);
	app.ui.set_text(text, "two");
	app.ui.update(0.0);
	let full = app
		.ui
		.accessibility_update(Some("Test"), true)
		.expect("full update");
	assert!(full.tree.is_some());
	assert_eq!(full.nodes.len(), app.ui.accessibility_tree(Some("Test")).nodes.len());
	platform.tree = Tree::new(full, true);
	app.ui.set_text(text, "three");
	platform.sync(&mut app, "after full");
}

#[test]
fn explicit_role_overrides_the_tag() {
	let mut app = app();
	let body = app.ui.body();
	let div = el(&mut app, body, Tag::Div, &[("role", "button")]);
	app.ui.append_text(div, "Go");
	let switch = el(&mut app, body, Tag::Button, &[("role", "switch")]);
	let fallback = el(&mut app, body, Tag::Div, &[("role", "bogus tab")]);
	let unknown = el(&mut app, body, Tag::Nav, &[("role", "bogus")]);
	let link = el(&mut app, body, Tag::A, &[("href", "https://stencil.so")]);
	app.ui.append_text(link, "Home");
	let anchor = el(&mut app, body, Tag::A, &[]);
	let plain = app.ui.append_text(anchor, "plain");
	let heading = el(&mut app, body, Tag::H3, &[]);
	app.ui.append_text(heading, "Title");
	let presentational = el(&mut app, body, Tag::Ul, &[("role", "presentation")]);
	let item = el(&mut app, presentational, Tag::Li, &[]);
	app.ui.append_text(item, "x");
	let update = tree(&mut app);

	assert_eq!(node(&update, div).role(), Role::Button);
	assert_eq!(node(&update, div).label(), Some("Go"));
	assert_eq!(node(&update, switch).role(), Role::Switch);
	assert_eq!(node(&update, fallback).role(), Role::Tab, "first recognized token wins");
	assert_eq!(node(&update, unknown).role(), Role::Navigation, "no recognized token: the tag");
	assert_eq!(node(&update, link).role(), Role::Link);
	assert!(find(&update, anchor).is_none(), "a without href is a generic container, left out");
	assert_eq!(node(&update, heading).role(), Role::Heading);
	assert_eq!(node(&update, heading).level(), Some(3));
	assert!(find(&update, presentational).is_none(), "presentation hides the element");
	assert_eq!(node(&update, item).role(), Role::ListItem, "…but not its content");
	let window = &update
		.nodes
		.iter()
		.find(|(id, _)| *id == WINDOW)
		.expect("window")
		.1;
	assert_eq!(window.role(), Role::Window);
	assert_eq!(window.label(), Some("Test"));
	assert!(window.children().contains(&node_id(item)), "ignored ancestors flatten");
	assert!(window.children().contains(&node_id(plain)), "…as do silent generic ones");
}

/// A password input exposes a mask per character in place of its value,
/// in its value and text runs, whatever role its author gives it; so does
/// an input the app marks secret.
#[test]
fn secret_fields_expose_only_masks() {
	let mut app = app();
	let body = app.ui.body();
	let password = el(&mut app, body, Tag::Input, &[("type", "password"), ("role", "textbox")]);
	let marked = el(&mut app, body, Tag::Input, &[]);
	app.ui.set_secret(marked, true);
	for field in [password, marked] {
		app.ui.set_input_value(field, "pa e\u{301}👍");
	}
	let update = tree(&mut app);
	assert_ne!(node(&update, password).role(), Role::PasswordInput, "the author's role");
	for field in [password, marked] {
		let n = node(&update, field);
		assert_eq!(n.value(), Some("•••••"));
		let runs: String = n
			.children()
			.iter()
			.filter_map(|id| update.nodes.iter().find(|(run, _)| run == id))
			.map(|(_, run)| run.value().unwrap_or_default())
			.collect();
		assert_eq!(runs, "•••••");
	}
}

/// Secret field values stay masked on the field itself and are omitted from
/// ancestor and ARIA-referenced names and descriptions, while explicit
/// `aria-label` values and non-secret field values still participate.
#[test]
fn secret_fields_are_omitted_from_names_and_descriptions() {
	let mut app = app();
	let body = app.ui.body();
	let table = el(&mut app, body, Tag::Table, &[]);
	let tbody = el(&mut app, table, Tag::Tbody, &[]);

	let mut row =
		|label: &'static str, tag: Tag, attrs: &[(&str, &'static str)], secret: bool, val: &str| {
			let tr = el(&mut app, tbody, Tag::Tr, &[]);
			let key = el(&mut app, tr, Tag::Td, &[]);
			app.ui.append_text(key, label);
			let td = el(&mut app, tr, Tag::Td, &[]);
			let field = el(&mut app, td, tag, attrs);
			if secret {
				app.ui.set_secret(field, true);
			}
			app.ui.set_input_value(field, val);
			(tr, td, field)
		};

	let (tr_pw, td_pw, pw) =
		row("API Key", Tag::Input, &[("type", "password"), ("id", "pw")], false, "s3cr3t");
	let (tr_tok, td_tok, tok) = row("Token", Tag::Input, &[("id", "tok")], true, "tok-val");
	let (tr_ta, td_ta, ta) = row("Notes", Tag::Textarea, &[("id", "sec-ta")], true, "note-val");
	let (tr_lbl, td_lbl, lbl_pw) = row(
		"Key",
		Tag::Input,
		&[("type", "password"), ("id", "pw-lbl"), ("aria-label", "Hidden key")],
		false,
		"lbl-val",
	);
	let (tr_plain, td_plain, plain) = row("User", Tag::Input, &[("id", "user")], false, "alice");
	let (tr_plain_ta, td_plain_ta, plain_ta) =
		row("Bio", Tag::Textarea, &[("id", "bio")], false, "writer");

	let btn_pw = el(&mut app, body, Tag::Button, &[]);
	app.ui.append_text(btn_pw, "Reveal ");
	let btn_pw_field = el(&mut app, btn_pw, Tag::Input, &[("type", "password")]);
	app.ui.set_input_value(btn_pw_field, "btn-secret");

	let btn_lbl = el(&mut app, body, Tag::Button, &[]);
	app.ui.append_text(btn_lbl, "Copy ");
	let btn_lbl_field =
		el(&mut app, btn_lbl, Tag::Input, &[("type", "password"), ("aria-label", "Token")]);
	app.ui.set_input_value(btn_lbl_field, "copy-secret");

	let btn_plain = el(&mut app, body, Tag::Button, &[]);
	app.ui.append_text(btn_plain, "Send ");
	let btn_plain_field = el(&mut app, btn_plain, Tag::Input, &[]);
	app.ui.set_input_value(btn_plain_field, "hello");

	let ref_pw = el(&mut app, body, Tag::Div, &[
		("role", "group"),
		("aria-labelledby", "pw"),
		("aria-describedby", "pw"),
	]);
	let ref_tok = el(&mut app, body, Tag::Div, &[
		("role", "group"),
		("aria-labelledby", "tok"),
		("aria-describedby", "tok"),
	]);
	let ref_ta = el(&mut app, body, Tag::Div, &[
		("role", "group"),
		("aria-labelledby", "sec-ta"),
		("aria-describedby", "sec-ta"),
	]);
	let ref_lbl = el(&mut app, body, Tag::Div, &[
		("role", "group"),
		("aria-labelledby", "pw-lbl"),
		("aria-describedby", "pw-lbl"),
	]);
	let ref_plain = el(&mut app, body, Tag::Div, &[
		("role", "group"),
		("aria-labelledby", "user"),
		("aria-describedby", "bio"),
	]);

	let update = tree(&mut app);

	assert_eq!(node(&update, td_pw).label(), None);
	assert_eq!(node(&update, tr_pw).label(), Some("API Key"));
	assert_eq!(node(&update, td_tok).label(), None);
	assert_eq!(node(&update, tr_tok).label(), Some("Token"));
	assert_eq!(node(&update, td_ta).label(), None);
	assert_eq!(node(&update, tr_ta).label(), Some("Notes"));
	assert_eq!(node(&update, btn_pw).label(), Some("Reveal"));

	assert_eq!(node(&update, ref_pw).label(), None);
	assert_eq!(node(&update, ref_pw).description(), None);
	assert_eq!(node(&update, ref_tok).label(), None);
	assert_eq!(node(&update, ref_tok).description(), None);
	assert_eq!(node(&update, ref_ta).label(), None);
	assert_eq!(node(&update, ref_ta).description(), None);

	assert_eq!(node(&update, td_lbl).label(), Some("Hidden key"));
	assert_eq!(node(&update, tr_lbl).label(), Some("Key Hidden key"));
	assert_eq!(node(&update, btn_lbl).label(), Some("Copy Token"));
	assert_eq!(node(&update, ref_lbl).label(), Some("Hidden key"));
	assert_eq!(node(&update, ref_lbl).description(), Some("Hidden key"));

	assert_eq!(node(&update, td_plain).label(), Some("alice"));
	assert_eq!(node(&update, tr_plain).label(), Some("User alice"));
	assert_eq!(node(&update, td_plain_ta).label(), Some("writer"));
	assert_eq!(node(&update, tr_plain_ta).label(), Some("Bio writer"));
	assert_eq!(node(&update, btn_plain).label(), Some("Send hello"));
	assert_eq!(node(&update, ref_plain).label(), Some("alice"));
	assert_eq!(node(&update, ref_plain).description(), Some("writer"));

	assert_eq!(node(&update, pw).value(), Some("••••••"));
	assert_eq!(node(&update, tok).value(), Some("•••••••"));
	assert_eq!(node(&update, ta).value(), Some("••••••••"));
	assert_eq!(node(&update, lbl_pw).value(), Some("•••••••"));
	assert_eq!(node(&update, plain).value(), Some("alice"));
	assert_eq!(node(&update, plain_ta).value(), Some("writer"));
}

#[test]
fn name_precedence_follows_accname() {
	let mut app = app();
	let body = app.ui.body();
	let caption = el(&mut app, body, Tag::Span, &[("id", "cap")]);
	app.ui.append_text(caption, "From labelledby");
	let attrs =
		[("aria-labelledby", "cap"), ("aria-label", "From aria-label"), ("title", "From title")];
	let button = el(&mut app, body, Tag::Button, &attrs);
	let content = app.ui.append_text(button, "From content");
	let update = tree(&mut app);
	assert_eq!(node(&update, button).label(), Some("From labelledby"));
	assert_eq!(node(&update, button).description(), Some("From title"));

	app.ui.remove_attr(button, "aria-labelledby");
	assert_eq!(node(&tree(&mut app), button).label(), Some("From aria-label"));
	app.ui.remove_attr(button, "aria-label");
	let update = tree(&mut app);
	assert_eq!(node(&update, button).label(), Some("From content"));
	app.ui.remove(content);
	let update = tree(&mut app);
	assert_eq!(node(&update, button).label(), Some("From title"));
	assert_eq!(node(&update, button).description(), None, "the title became the name");

	let label = el(&mut app, body, Tag::Label, &[("for", "name")]);
	app.ui.append_text(label, "Your name");
	let field = el(&mut app, body, Tag::Input, &[("id", "name"), ("placeholder", "Jane")]);
	let bare = el(&mut app, body, Tag::Input, &[("placeholder", "Search")]);
	let update = tree(&mut app);
	assert_eq!(node(&update, field).label(), Some("Your name"), "label beats placeholder");
	assert_eq!(node(&update, bare).label(), Some("Search"));
	assert_eq!(node(&update, bare).placeholder(), Some("Search"));
}

#[test]
fn content_names_join_inline_text_without_inventing_word_boundaries() {
	let mut app = app();
	let body = app.ui.body();
	let button = el(&mut app, body, Tag::Button, &[]);
	app.ui.append_text(button, "  Re");
	let inline = el(&mut app, button, Tag::Span, &[]);
	app.ui.set_style(inline, "display:inline");
	app.ui.append_text(inline, "ad\u{2003}");
	app.ui.append_text(button, "\n  more");
	let block = el(&mut app, button, Tag::Div, &[]);
	app.ui.set_style(block, "display:block");
	app.ui.append_text(block, "now ");
	assert_eq!(node(&tree(&mut app), button).label(), Some("Read more now"));
}

#[test]
fn hidden_subtrees_are_pruned() {
	let mut app = app();
	let body = app.ui.body();
	let shown = el(&mut app, body, Tag::P, &[]);
	app.ui.append_text(shown, "shown");
	let mut hidden = Vec::new();
	for attrs in [[("hidden", "")], [("aria-hidden", "true")], [("inert", "")]] {
		let parent = el(&mut app, body, Tag::Div, &attrs);
		let button = el(&mut app, parent, Tag::Button, &[]);
		app.ui.append_text(button, "secret");
		hidden.extend([parent, button]);
	}
	let invisible = el(&mut app, body, Tag::Div, &[]);
	app.ui.set_style(invisible, "visibility:hidden");
	let gone = el(&mut app, invisible, Tag::Button, &[]);
	app.ui.append_text(gone, "gone");
	let visible = el(&mut app, invisible, Tag::Button, &[]);
	app.ui.set_style(visible, "visibility:visible");
	app.ui.append_text(visible, "back");
	let icon = el(&mut app, body, Tag::Svg, &[]);
	let named = el(&mut app, body, Tag::Svg, &[("aria-label", "Logo")]);
	let update = tree(&mut app);

	assert!(find(&update, shown).is_some());
	for node in hidden {
		assert!(find(&update, node).is_none());
	}
	assert!(find(&update, invisible).is_none() && find(&update, gone).is_none());
	assert_eq!(node(&update, visible).label(), Some("back"), "visible inside visibility:hidden");
	assert!(find(&update, icon).is_none(), "unnamed svg is decoration");
	assert_eq!(node(&update, named).role(), Role::Image);
	let labels = update
		.nodes
		.iter()
		.filter(|(_, n)| n.value() == Some("secret"))
		.count();
	assert_eq!(labels, 0);
}

#[test]
fn svg_metadata_updates_the_image_and_yields_to_aria() {
	let mut app = app();
	let body = app.ui.body();
	let svg = el(&mut app, body, Tag::Svg, &[]);
	let title = el(&mut app, svg, Tag::SvgElement(SvgElement::Title), &[]);
	let text = app.ui.append_text(title, " Platform  map ");
	let desc = el(&mut app, svg, Tag::SvgElement(SvgElement::Desc), &[]);
	app.ui.append_text(desc, "Links between projects");

	let mut platform = Platform::new(&mut app);
	let initial = tree(&mut app);
	let image = node(&initial, svg);
	assert_eq!(image.role(), Role::Image);
	assert_eq!(image.label(), Some("Platform map"));
	assert_eq!(image.description(), Some("Links between projects"));

	app.ui.set_text(text, "Work map");
	app.ui.detach(desc);
	platform.sync(&mut app, "edit SVG title and detach description");
	let updated = tree(&mut app);
	assert_eq!(node(&updated, svg).label(), Some("Work map"));
	assert_eq!(node(&updated, svg).description(), None);

	app.ui.append(svg, desc);
	app.ui.set_attr(svg, "aria-label", "Diagram");
	app.ui
		.set_attr(svg, "aria-description", "Application topology");
	let named = el(&mut app, body, Tag::P, &[("id", "projects")]);
	app.ui.append_text(named, "Projects");
	app.ui.set_attr(svg, "aria-labelledby", "projects");
	app.ui.set_attr(svg, "aria-describedby", "projects");
	platform.sync(&mut app, "ARIA supersedes SVG metadata");
	let overridden = tree(&mut app);
	assert_eq!(node(&overridden, svg).label(), Some("Projects"));
	assert_eq!(node(&overridden, svg).description(), Some("Projects"));
	app.ui.remove_attr(svg, "aria-describedby");
	assert_eq!(node(&tree(&mut app), svg).description(), Some("Application topology"));
}

#[test]
fn focus_checked_and_expanded_states() {
	let mut app = app();
	let body = app.ui.body();
	let field = el(&mut app, body, Tag::Input, &[]);
	let mixed = el(&mut app, body, Tag::Div, &[("role", "checkbox"), ("aria-checked", "mixed")]);
	let switch = el(&mut app, body, Tag::Div, &[("role", "switch")]);
	let toggle = el(&mut app, body, Tag::Button, &[("aria-pressed", "true")]);
	let menu =
		el(&mut app, body, Tag::Button, &[("aria-expanded", "true"), ("aria-haspopup", "menu")]);
	let off = el(&mut app, body, Tag::Button, &[("disabled", "")]);
	app.ui.focus(field);
	let update = tree(&mut app);

	assert_eq!(update.focus, node_id(field));
	assert!(node(&update, field).supports_action(Action::Focus));
	assert!(!node(&update, mixed).supports_action(Action::Focus), "not focusable");
	assert_eq!(node(&update, mixed).toggled(), Some(Toggled::Mixed));
	assert_eq!(node(&update, switch).toggled(), Some(Toggled::False), "unchecked by default");
	assert_eq!(node(&update, toggle).toggled(), Some(Toggled::True));
	assert_eq!(node(&update, menu).is_expanded(), Some(true));
	assert!(node(&update, menu).supports_action(Action::Collapse));
	assert!(node(&update, off).is_disabled());
	assert!(!node(&update, off).supports_action(Action::Click));

	app.ui.blur();
	assert_eq!(tree(&mut app).focus, WINDOW);
}

#[test]
fn updates_only_after_changes() {
	let mut app = app();
	let body = app.ui.body();
	let p = el(&mut app, body, Tag::P, &[]);
	let text = app.ui.append_text(p, "one");
	let field = el(&mut app, body, Tag::Input, &[]);
	app.ui.focus(field);
	app.ui.update(0.0);
	assert!(app.ui.accessibility_update(Some("T"), false).is_some(), "first update");
	assert!(app.ui.accessibility_update(Some("T"), false).is_none(), "unchanged");
	assert!(app.ui.accessibility_update(Some("T"), true).is_some(), "full tree requested");
	// Caret blinking repaints without changing the tree.
	app.ui.update(600.0);
	app.ui.update(1100.0);
	assert!(app.ui.accessibility_update(Some("T"), false).is_none(), "blink is not a change");

	app.ui.set_text(text, "two");
	app.ui.update(1200.0);
	let update = app
		.ui
		.accessibility_update(Some("T"), false)
		.expect("text changed");
	assert_eq!(node(&update, text).value(), Some("two"));
	assert!(app.ui.accessibility_update(Some("T"), false).is_none());
	assert!(
		app.ui
			.accessibility_update(Some("Renamed"), false)
			.is_some(),
		"title changed"
	);
}

#[test]
fn click_runs_the_click_path() {
	let mut app = app();
	let body = app.ui.body();
	let button = el(&mut app, body, Tag::Button, &[]);
	app.ui.append_text(button, "Save");
	for kind in [EventKind::PointerDown, EventKind::PointerUp, EventKind::Click] {
		let log = app.log.clone();
		app.ui.on(button, kind, move |_, event: &mut Event| {
			log.borrow_mut()
				.push(format!("{:?} {:?}", event.kind, event.button));
		});
	}
	let update = tree(&mut app);
	assert!(node(&update, button).supports_action(Action::Click));
	assert!(act(&mut app, button, Action::Click, None));
	assert_eq!(*app.log.borrow(), ["PointerDown Primary", "PointerUp Primary", "Click Primary"]);
	assert_eq!(app.ui.focused(), Some(button), "a click focuses like a press");

	let div = el(&mut app, body, Tag::Div, &[]);
	app.ui.append_text(div, "row");
	let log = app.log.clone();
	app.ui
		.on(div, EventKind::Click, move |_, _: &mut Event| log.borrow_mut().push("row".into()));
	let update = tree(&mut app);
	assert_eq!(node(&update, div).role(), Role::Group, "clickable generic stays exposed");
	assert!(node(&update, div).supports_action(Action::Click));
	app.log.borrow_mut().clear();
	assert!(act(&mut app, div, Action::Click, None));
	assert_eq!(*app.log.borrow(), ["row"]);
	assert!(!act(&mut app, div, Action::SetValue, Some(ActionData::Value("x".into()))));
}

#[test]
fn set_value_edits_through_the_field() {
	let mut app = app();
	let body = app.ui.body();
	let field = el(&mut app, body, Tag::Input, &[]);
	app.ui.set_input_value(field, "old");
	let log = app.log.clone();
	app.ui
		.on(field, EventKind::Input, move |doc, _: &mut Event| {
			let value = doc.input_value(field).to_owned();
			log.borrow_mut().push(value);
		});
	assert!(act(&mut app, field, Action::SetValue, Some(ActionData::Value("hello world".into()))));
	assert_eq!(*app.log.borrow(), ["hello world"]);

	let update = tree(&mut app);
	let n = node(&update, field);
	assert_eq!(n.value(), Some("hello world"));
	let [run] = n.children() else {
		panic!("one run: {:?}", n.children())
	};
	let run = update
		.nodes
		.iter()
		.find(|(id, _)| id == run)
		.map(|(_, n)| n)
		.unwrap();
	assert_eq!(run.role(), Role::TextRun);
	assert_eq!(run.character_lengths().len(), 11);
	assert_eq!(run.word_starts(), [0, 6]);
	assert_eq!(run.character_positions().map(<[f32]>::len), Some(11));
	let caret = TextPosition { node: n.children()[0], character_index: 11 };
	assert_eq!(n.text_selection(), Some(&TextSelection { anchor: caret, focus: caret }));

	let hello = TextSelection {
		anchor: TextPosition { node: n.children()[0], character_index: 0 },
		focus:  TextPosition { node: n.children()[0], character_index: 5 },
	};
	assert!(act(
		&mut app,
		field,
		Action::SetTextSelection,
		Some(ActionData::SetTextSelection(hello))
	));
	assert!(act(
		&mut app,
		field,
		Action::ReplaceSelectedText,
		Some(ActionData::Value("bye".into()))
	));
	assert_eq!(app.ui.input_value(field), "bye world");
	assert_eq!(*app.log.borrow(), ["hello world", "bye world"]);
	assert_eq!(
		super::field_selection(&app.ui, field, 0, 3),
		Some(TextSelection {
			anchor: TextPosition { node: n.children()[0], character_index: 0 },
			focus:  TextPosition { node: n.children()[0], character_index: 3 },
		})
	);
}

#[test]
fn context_menu_sends_a_secondary_press() {
	let mut app = app();
	let body = app.ui.body();
	let list = el(&mut app, body, Tag::Ul, &[]);
	let item = el(&mut app, list, Tag::Li, &[]);
	app.ui.append_text(item, "file.txt");
	let log = app.log.clone();
	app.ui
		.on(list, EventKind::PointerDown, move |_, event: &mut Event| {
			if event.button == PointerButton::Secondary {
				log.borrow_mut()
					.push(format!("menu at {:?}", event.target == item));
			}
		});
	let update = tree(&mut app);
	assert!(node(&update, item).supports_action(Action::ShowContextMenu));
	assert!(act(&mut app, item, Action::ShowContextMenu, None));
	assert_eq!(*app.log.borrow(), ["menu at true"]);
	assert_eq!(app.ui.input.pressed(), None, "no button stays down");
}

/// Increment and Decrement press the arrow keys that step a control along
/// its axis: →/← on a slider (horizontal unless it says otherwise), ↑/↓ on
/// a vertical slider and a spin button.
#[test]
fn increment_presses_the_arrow_along_the_controls_axis() {
	let mut app = app();
	let body = app.ui.body();
	let controls = [
		&[("role", "slider"), ("tabindex", "0")][..],
		&[("role", "slider"), ("aria-orientation", "vertical"), ("tabindex", "0")],
		&[("role", "spinbutton"), ("tabindex", "0")],
	];
	let mut pressed = Vec::new();
	for attrs in controls {
		let control = el(&mut app, body, Tag::Div, attrs);
		app.ui.append_text(control, "5");
		let log = app.log.clone();
		app.ui
			.on(control, EventKind::KeyDown, move |_, event: &mut Event| {
				log.borrow_mut().push(format!("{:?}", event.key));
			});
		app.log.borrow_mut().clear();
		assert!(act(&mut app, control, Action::Increment, None));
		assert!(act(&mut app, control, Action::Decrement, None));
		pressed.push(app.log.borrow().join(" "));
	}
	assert_eq!(pressed, ["Some(Right) Some(Left)", "Some(Up) Some(Down)", "Some(Up) Some(Down)"]);
}

#[test]
fn scroll_containers_scroll() {
	let mut app = app();
	let body = app.ui.body();
	let scroller = el(&mut app, body, Tag::Div, &[]);
	app.ui.add_class(scroller, "scroll");
	let tall = el(&mut app, scroller, Tag::Div, &[]);
	app.ui.set_style(tall, "height:400px");
	app.ui.append_text(tall, "content");
	let update = tree(&mut app);
	let n = node(&update, scroller);
	assert_eq!(n.role(), Role::ScrollView);
	assert_eq!(n.scroll_y_max(), Some(360.0));
	assert!(n.clips_children());
	assert!(act(&mut app, scroller, Action::ScrollDown, None));
	assert_eq!(app.ui.node(scroller).scroll[1], 40.0, "a page, at least an item");
	assert!(!act(&mut app, tall, Action::ScrollDown, None), "not a scroll container");
}

#[test]
fn set_size_and_one_based_position_map_to_accesskit() {
	let mut app = app();
	let body = app.ui.body();
	let tree_el = el(&mut app, body, Tag::Div, &[("role", "tree")]);
	let attrs = [("role", "treeitem"), ("aria-setsize", "40"), ("aria-posinset", "1")];
	let first = el(&mut app, tree_el, Tag::Div, &attrs);
	app.ui.append_text(first, "a.rs");
	let attrs = [("role", "treeitem"), ("aria-setsize", "0"), ("aria-posinset", "0")];
	let invalid = el(&mut app, tree_el, Tag::Div, &attrs);
	app.ui.append_text(invalid, "b.rs");
	let update = tree(&mut app);
	assert_eq!(node(&update, first).size_of_set(), Some(40));
	assert_eq!(node(&update, first).position_in_set(), Some(0));
	assert_eq!(node(&update, invalid).size_of_set(), None, "sets have a member");
	assert_eq!(node(&update, invalid).position_in_set(), None, "positions start at 1");
}

/// Text an element paints itself: its text and generation.
struct Shown(String, u64);

impl crate::Painted for Shown {
	fn paint(&mut self, _: &mut crate::PaintCx<'_>) {}

	fn accessible_generation(&self) -> Option<u64> {
		Some(self.1)
	}

	fn accessible_text(&self, _: &crate::Document, _: NodeId) -> AccessibleText {
		AccessibleText { text: self.0.clone(), selection: (2, 2), ..AccessibleText::default() }
	}
}

/// Painted text is a read-only text area with a run per line, read again
/// only once its generation changes.
#[test]
fn painted_content_exposes_its_text_by_generation() {
	let mut app = app();
	let body = app.ui.body();
	let grid = el(&mut app, body, Tag::Div, &[("aria-label", "Terminal")]);
	app.ui.set_style(grid, "height:40px");
	app.ui.set_painted(grid, Shown("$ ls\nsrc".to_owned(), 1));
	let mut platform = Platform::new(&mut app);
	let tree = app.ui.accessibility_tree(Some("Test"));
	let shown = node(&tree, grid);
	assert_eq!(shown.role(), Role::MultilineTextInput);
	assert!(shown.is_read_only());
	assert_eq!(shown.value(), Some("$ ls\nsrc"));
	assert_eq!(shown.children().len(), 2, "a run per line");

	app.ui.painted_mut::<Shown>(grid).expect("shown").0 = "$ ls\nsrc\n$ ".to_owned();
	app.ui.update(0.0);
	assert!(app.ui.accessibility_update(Some("Test"), false).is_none(), "same generation: not read");
	app.ui.painted_mut::<Shown>(grid).expect("shown").1 = 2;
	assert!(platform.sync(&mut app, "new generation") > 0);
	let tree = app.ui.accessibility_tree(Some("Test"));
	assert_eq!(node(&tree, grid).value(), Some("$ ls\nsrc\n$ "));
	assert_eq!(node(&tree, grid).children().len(), 3);

	app.ui.clear_painted(grid);
	platform.sync(&mut app, "content dropped");
	let tree = app.ui.accessibility_tree(Some("Test"));
	assert_ne!(find(&tree, grid).map(Node::role), Some(Role::MultilineTextInput));
}

#[test]
fn focused_snapshot_omits_siblings_keeps_bounds_and_leaves_incremental_cache_unbuilt() {
	let mut app = app();
	let body = app.ui.body();
	let scroller = el(&mut app, body, Tag::Div, &[]);
	app.ui
		.set_style(scroller, "overflow:auto;height:100px;width:200px");
	let sibling_box = el(&mut app, scroller, Tag::Div, &[]);
	for i in 0..20 {
		let item = el(&mut app, sibling_box, Tag::Button, &[]);
		app.ui.append_text(item, &format!("Sibling {i}"));
	}
	let input = el(&mut app, scroller, Tag::Input, &[("aria-label", "Prompt")]);
	app.ui.set_style(input, "height:24px;width:160px");
	app.ui.set_input_value(input, "hello");
	app.ui.focus(input);
	app.ui.update(0.0);

	let shallow = app.ui.accessibility_focused(Some("Tern"));
	let full = app.ui.accessibility_tree(Some("Tern"));

	assert_eq!(shallow.focus, node_id(input));
	assert!(shallow.tree.is_some());
	assert!(shallow.nodes.len() < 10, "only ancestor chain + focused runs: {}", shallow.nodes.len());
	let s_input = node(&shallow, input);
	let f_input = node(&full, input);
	assert_eq!(s_input.role(), f_input.role());
	assert_eq!(s_input.label(), f_input.label());
	assert_eq!(s_input.value(), f_input.value());
	assert_eq!(s_input.bounds(), f_input.bounds());
	assert_eq!(s_input.text_selection(), f_input.text_selection());
	assert_eq!(
		node(&shallow, scroller).transform(),
		node(&full, scroller).transform(),
		"ancestor space root transform must match for screen bounds"
	);
	// Incremental full-tree cache was never hydrated by the focused-only probe.
	assert!(app.ui.accessibility_dirty(Some("Tern")));
}

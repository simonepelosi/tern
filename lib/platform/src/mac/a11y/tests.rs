use accesskit::{
	Action, Affine, Live, Node, NodeId, Point, Rect, Role, TextPosition, TextSelection, Toggled,
	TreeId, TreeInfo, TreeUpdate,
};
use objc2_foundation::{NSPoint, NSRange, NSRect, NSSize};
use stencil_hash::{HashMap, HashSet};

use super::{
	node::allowed,
	roles::{self, Value},
	text::Text,
	tree::{Change, Tree},
	view_rect,
};

fn node(role: Role, kids: &[u64]) -> Node {
	let mut n = Node::new(role);
	n.set_children(kids.iter().copied().map(NodeId).collect::<Vec<_>>());
	n
}
fn update<const N: usize>(nodes: [(u64, Node); N], root: Option<u64>, focus: u64) -> TreeUpdate {
	TreeUpdate {
		nodes:   nodes.into_iter().map(|(id, n)| (NodeId(id), n)).collect(),
		tree_id: TreeId::ROOT,
		tree:    root.map(|id| TreeInfo::new(NodeId(id))),
		focus:   NodeId(focus),
	}
}
fn observed(ids: &[u64]) -> HashMap<NodeId, ()> {
	ids.iter().map(|&id| (NodeId(id), ())).collect()
}
fn kids(tree: &Tree, id: u64) -> Vec<NodeId> {
	let mut out = Vec::new();
	tree.children(NodeId(id), &mut |id| out.push(id));
	out
}

#[test]
fn flattened_children_keep_order_and_survive_reparent_out_of_removed_branch() {
	let mut t = Tree::default();
	let proxies = observed(&[2, 3, 4, 7]);
	let mut hidden = node(Role::Group, &[7]);
	hidden.set_hidden();
	let mut named = node(Role::GenericContainer, &[]);
	named.set_label("Options");
	t.apply(
		update(
			[
				(1, node(Role::Window, &[2, 5, 8])),
				(2, node(Role::GenericContainer, &[3, 4])),
				(3, node(Role::Button, &[])),
				(4, node(Role::TextRun, &[])),
				(5, hidden),
				(7, node(Role::Link, &[])),
				(8, named),
			],
			Some(1),
			1,
		),
		&proxies,
	);
	assert_eq!(kids(&t, 1), [NodeId(3), NodeId(8)]);
	assert_eq!(t.exposed_parent(NodeId(3)), Some(NodeId(1)));
	let changes = t
		.apply(
			update([(8, node(Role::Group, &[3])), (1, node(Role::Window, &[8]))], None, 3),
			&proxies,
		)
		.changes;
	assert_eq!(t.parent(NodeId(3)), Some(NodeId(8)));
	assert_eq!(kids(&t, 8), [NodeId(3)]);
	assert_eq!(
		changes,
		[
			(NodeId(2), Change::Destroyed),
			(NodeId(4), Change::Destroyed),
			(NodeId(7), Change::Destroyed)
		]
		.into_iter()
		.collect()
	);
	assert!(t.node(NodeId(5)).is_none());
	// Promoting a grandchild to be the new tree root doesn't require the
	// producer to send the obsolete root or redeliver the unchanged leaf.
	t.apply(update([], Some(3), 3), &proxies);
	assert_eq!(t.parent(NodeId(3)), None);
	assert_eq!(t.nodes.len(), 1);
}

#[test]
fn generic_focus_scroll_and_live_nodes_are_reachable_in_the_read_tree() {
	let mut live = node(Role::GenericContainer, &[]);
	live.set_live(Live::Polite);
	let mut scroll = node(Role::GenericContainer, &[]);
	scroll.set_scroll_y(30.);
	let mut t = Tree::default();
	t.apply(
		update(
			[
				(1, node(Role::Window, &[2, 3, 4])),
				(2, node(Role::GenericContainer, &[])),
				(3, live),
				(4, scroll),
			],
			Some(1),
			2,
		),
		&observed(&[]),
	);
	assert_eq!(kids(&t, 1), [NodeId(3), NodeId(4)]);
	assert!(t.set_key(true).focus);
	assert_eq!(kids(&t, 1), [NodeId(2), NodeId(3), NodeId(4)]);
	assert!(t.apply(update([], None, 3), &observed(&[])).focus);
	assert_eq!(t.focused(), Some(NodeId(3)));
	assert!(t.set_key(false).focus);
	assert_eq!(t.focused(), None);
	assert!(!t.set_key(false).focus);
}

#[test]
fn only_observed_changes_are_reported_but_live_announcements_do_not_need_a_proxy() {
	let mut t = Tree::default();
	let proxies = observed(&[2, 4, 5]);
	let mut live = node(Role::Status, &[]);
	live.set_value("Connecting");
	live.set_live(Live::Polite);
	let e = t.apply(
		update(
			[
				(1, node(Role::Window, &[2, 3, 4, 8])),
				(2, node(Role::Button, &[])),
				(3, node(Role::Label, &[])),
				(4, node(Role::ListBox, &[5])),
				(5, node(Role::GenericContainer, &[6])),
				(6, node(Role::ListBoxOption, &[])),
				(8, live.clone()),
			],
			Some(1),
			2,
		),
		&proxies,
	);
	assert_eq!(e.announcements, [("Connecting".to_owned(), Live::Polite)]);
	let mut button = node(Role::Button, &[]);
	button.set_label("Mute");
	button.set_toggled(Toggled::False);
	let mut option = node(Role::ListBoxOption, &[]);
	option.set_selected(true);
	let mut background = node(Role::Label, &[]);
	background.set_value("new output");
	live.set_value("Connected");
	let e = t.apply(
		update([(2, button), (3, background), (6, option), (8, live.clone())], None, 2),
		&proxies,
	);
	assert_eq!(e.announcements, [("Connected".to_owned(), Live::Polite)]);
	let expected: HashSet<_> =
		[(NodeId(2), Change::Title), (NodeId(2), Change::Value), (NodeId(4), Change::Rows)]
			.into_iter()
			.collect();
	assert_eq!(e.changes, expected);
	let mut next = node(Role::Label, &[]);
	next.set_value("more output");
	let e = t.apply(update([(3, next), (8, live)], None, 2), &proxies);
	assert!(e.changes.is_empty() && e.announcements.is_empty() && !e.focus);
}

fn run(value: &str, lengths: &[u8], bounds: Rect, xs: &[f32], widths: &[f32]) -> Node {
	let mut n = node(Role::TextRun, &[]);
	n.set_value(value);
	n.set_character_lengths(lengths.to_vec());
	n.set_bounds(bounds);
	n.set_character_positions(xs.to_vec());
	n.set_character_widths(widths.to_vec());
	n
}
fn pos(id: u64, index: usize) -> TextPosition {
	TextPosition { node: NodeId(id), character_index: index }
}
#[test]
fn utf16_queries_span_visual_lines_join_continuations_and_preserve_graphemes() {
	let mut t = Tree::default();
	let proxies = observed(&[1]);
	let mut field = node(Role::MultilineTextInput, &[2, 3, 4]);
	field.set_transform(Affine::translate((10., 100.)));
	field.set_text_selection(TextSelection { anchor: pos(4, 2), focus: pos(2, 1) });
	let mut a = run("A🤖", &[1, 4], Rect::new(0., 0., 30., 10.), &[0., 10.], &[10., 20.]);
	a.set_next_on_line(NodeId(3));
	let mut b = run("\n", &[1], Rect::new(30., 0., 30., 10.), &[0.], &[0.]);
	b.set_previous_on_line(NodeId(2));
	let c = run("界e\u{301}", &[3, 3], Rect::new(0., 13., 20., 23.), &[0., 10.], &[10., 10.]);
	t.apply(update([(1, field.clone()), (2, a), (3, b), (4, c)], Some(1), 1), &proxies);
	let s = Text { tree: &t, node: t.node(NodeId(1)).unwrap() };
	let r = NSRange::new;
	assert_eq!(s.len(), 7);
	assert_eq!(s.line_range(0), Some(r(0, 4)));
	assert_eq!(s.line_range(1), Some(r(4, 3)));
	assert_eq!(s.line(3), Some(0));
	assert_eq!(s.line(4), Some(1));
	assert_eq!(s.line(7), Some(1));
	assert_eq!(s.character(2), Some(r(1, 2)));
	assert_eq!(s.character(6), Some(r(5, 2)));
	assert_eq!(s.selected(), Some(r(1, 6)));
	assert_eq!(s.string(r(1, 6)).unwrap().to_string(), "🤖\n界e\u{301}");
	assert_eq!(s.selection(r(2, 4)), Some(TextSelection { anchor: pos(2, 1), focus: pos(4, 2) }));
	assert_eq!(s.selection(r(2, 0)), Some(TextSelection { anchor: pos(2, 1), focus: pos(2, 1) }));
	assert!(s.selection(r(usize::MAX, 1)).is_none());
	assert!(s.string(r(6, 2)).is_none());
	assert_eq!(s.frame(r(1, 2)), Some(Rect::new(20., 100., 40., 110.)));
	assert_eq!(s.frame(r(1, 4)), Some(Rect::new(10., 100., 40., 123.)));
	assert_eq!(s.frame(r(7, 0)), Some(Rect::new(30., 113., 30., 123.)));
	assert_eq!(s.at_point(Point::new(24., 117.)), Some(r(5, 2)));
	field.set_text_selection(TextSelection { anchor: pos(2, 0), focus: pos(2, 0) });
	let e = t.apply(
		update(
			[(1, field), (4, run("x", &[1], Rect::new(0., 13., 10., 23.), &[0.], &[10.]))],
			None,
			1,
		),
		&proxies,
	);
	assert_eq!(
		e.changes,
		[(NodeId(1), Change::Selection), (NodeId(1), Change::Value)]
			.into_iter()
			.collect()
	);
}

#[test]
fn transformed_hit_tests_use_local_coordinates_reverse_paint_order_and_clips() {
	let mut t = Tree::default();
	let mut root = node(Role::Window, &[2]);
	root.set_transform(Affine::translate((10., 20.)));
	root.set_bounds(Rect::new(0., 0., 100., 100.));
	let mut group = node(Role::GenericContainer, &[3, 4]);
	group.set_transform(Affine::new([0., 1., -1., 0., 50., 5.]));
	group.set_bounds(Rect::new(0., 0., 10., 10.));
	group.set_clips_children();
	let mut leaf = node(Role::Image, &[]);
	leaf.set_bounds(Rect::new(0., 0., 8., 4.));
	leaf.set_transform(Affine::scale(2.));
	t.apply(
		update([(1, root), (2, group), (3, leaf.clone()), (4, leaf)], Some(1), 1),
		&observed(&[]),
	);
	assert_eq!(t.hit(NodeId(1), Point::new(58., 27.)), Some(NodeId(4)));
	assert_eq!(t.hit(NodeId(1), Point::new(58., 38.)), Some(NodeId(1)));
	// The rect passed to the flipped NSView is already in top-left points;
	// AppKit, not the bridge, flips y on the way to bottom-left screen space.
	assert_eq!(
		view_rect(t.bounds(NodeId(4)).unwrap()),
		NSRect::new(NSPoint::new(52., 25.), NSSize::new(8., 16.))
	);
}

#[test]
fn the_tree_window_node_is_a_group_inside_the_native_window() {
	assert_eq!(roles::role(&node(Role::Window, &[])).to_string(), "AXGroup");
	assert_eq!(roles::role(&node(Role::Dialog, &[])).to_string(), "AXWindow");
	assert_eq!(roles::role(&node(Role::AlertDialog, &[])).to_string(), "AXWindow");
}

#[test]
fn controls_expose_native_role_pairs_values_and_only_applicable_selectors() {
	for (kind, role, subrole) in [
		(Role::Button, "AXButton", None),
		(Role::Switch, "AXCheckBox", Some("AXSwitch")),
		(Role::CheckBox, "AXCheckBox", None),
		(Role::Heading, "AXHeading", None),
		(Role::Tab, "AXRadioButton", Some("AXTabButton")),
		(Role::Link, "AXLink", None),
		(Role::TextInput, "AXTextField", None),
		(Role::SearchInput, "AXTextField", Some("AXSearchField")),
		(Role::PasswordInput, "AXTextField", Some("AXSecureTextField")),
		(Role::ScrollView, "AXScrollArea", None),
	] {
		let n = node(kind, &[]);
		assert_eq!(roles::role(&n).to_string(), role);
		assert_eq!(roles::subrole(&n).map(ToString::to_string).as_deref(), subrole);
	}
	let mut n = node(Role::Switch, &[]);
	n.set_toggled(Toggled::Mixed);
	n.add_action(Action::Click);
	assert_eq!(roles::value(&n), Some(Value::State(2)));
	assert!(allowed(&n, b"accessibilityPerformPress"));
	n.set_disabled();
	assert!(!allowed(&n, b"accessibilityPerformPress"));
	let mut n = node(Role::Tab, &[]);
	n.set_selected(true);
	assert_eq!(roles::value(&n), Some(Value::State(1)));
	assert!(!allowed(&n, b"accessibilitySelectedTextRange"));
	let mut n = node(Role::Heading, &[]);
	n.set_level(3);
	assert_eq!(roles::value(&n), Some(Value::Number(3.)));
	let mut n = node(Role::PasswordInput, &[]);
	n.set_value("•••");
	assert_eq!(roles::value(&n), Some(Value::Text("•••")));
	assert!(allowed(&n, b"accessibilitySelectedTextRange"));
	assert!(!allowed(&n, b"setAccessibilityValue:"));
	let mut n = node(Role::GenericContainer, &[]);
	n.set_scroll_x(42.);
	assert_eq!(roles::role(&n).to_string(), "AXScrollArea");
}

#[test]
fn replacement_tree_prunes_stale_nodes_from_previous_shallow_snapshot() {
	let mut t = Tree::default();
	let proxies = observed(&[2, 3]);
	// First shallow snapshot focused on node 3 under group 2.
	t.apply(
		update(
			[
				(1, node(Role::Window, &[2])),
				(2, node(Role::Group, &[3])),
				(3, node(Role::TextInput, &[])),
			],
			Some(1),
			3,
		),
		&proxies,
	);
	assert!(t.node(NodeId(2)).is_some());
	assert!(t.node(NodeId(3)).is_some());

	// Next shallow snapshot focuses node 4 directly under window 1 (node 2 & 3
	// omitted).
	let e = t.apply(
		update([(1, node(Role::Window, &[4])), (4, node(Role::Button, &[]))], Some(1), 4),
		&proxies,
	);
	assert!(t.node(NodeId(2)).is_none());
	assert!(t.node(NodeId(3)).is_none());
	assert!(t.node(NodeId(4)).is_some());
	assert!(e.changes.contains(&(NodeId(2), Change::Destroyed)));
	assert!(e.changes.contains(&(NodeId(3), Change::Destroyed)));
}

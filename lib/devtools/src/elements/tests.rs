use stencil_ui::{ElementState, InputEvent, Key, Modifiers, NodeId, Pointer, Tag};
use stencil_window::Driver as _;

use super::{Copy, Request as R, Row, RowKind};
use crate::{Request, testing::Pair};

/// `body > main#app > (h1 "Conversation", ul.list > li.item × 2 "a" "b")`.
fn page(p: &mut Pair) -> [NodeId; 5] {
	let doc = p.target.document();
	let body = doc.body();
	let main = doc.create(Tag::Main);
	doc.set_attr(main, "id", "app");
	doc.set_style(main, "display:flex");
	doc.append(body, main);
	let h1 = doc.create(Tag::H1);
	doc.append_text(h1, "Conversation");
	doc.append(main, h1);
	let ul = doc.create(Tag::Ul);
	doc.add_class(ul, "list");
	doc.append(main, ul);
	let mut items = [h1; 2];
	for (i, t) in ["a", "b"].into_iter().enumerate() {
		let li = doc.create(Tag::Li);
		doc.add_class(li, "item");
		doc.set_attr(li, "data-k", t);
		doc.append_text(li, t);
		doc.append(ul, li);
		items[i] = li;
	}
	[main, h1, ul, items[0], items[1]]
}

/// What the tree shows: `kind tag text` per row, indented by depth.
fn lines(p: &Pair) -> Vec<String> {
	let model = p.front.model();
	model.elements.rows.iter().map(line).collect()
}

/// One row as text.
fn line(r: &Row) -> String {
	let pad = "  ".repeat(usize::from(r.depth));
	match r.kind {
		RowKind::Open if r.has_children && !r.open => format!("{pad}<{}>…", r.tag),
		RowKind::Open if !r.has_children => format!("{pad}<{}>{}</{}>", r.tag, r.text, r.tag),
		RowKind::Open | RowKind::Pseudo => format!("{pad}<{}>", r.tag),
		RowKind::Close => format!("{pad}</{}>", r.tag),
		RowKind::Text => format!("{pad}\"{}\"", r.text),
	}
}

#[test]
fn flattening_shows_open_and_closing_tags_inline_text_and_skips_the_overlay() {
	let mut p = Pair::default();
	let [main, _, ul, ..] = page(&mut p);
	p.send(Request::Elements(R::Expand(main, true)));
	p.send(Request::Elements(R::Expand(ul, true)));
	// The overlay draws while something is highlighted.
	p.send(Request::Highlight(Some(crate::link::Highlight::Node(main))));
	p.settle();
	assert_eq!(
		p.target
			.document()
			.query_all("[data-devtools=overlay]")
			.unwrap()
			.len(),
		1
	);
	assert_eq!(lines(&p), [
		"<html>",
		"  <body>",
		"    <main>",
		"      <h1>Conversation</h1>",
		"      <ul>",
		"        <li>a</li>",
		"        <li>b</li>",
		"      </ul>",
		"    </main>",
		"  </body>",
		"</html>",
	]);
	let model = p.front.model();
	let row = &model.elements.rows[2];
	assert_eq!(row.attrs[0], ("id".to_owned(), "app".to_owned()));
	assert!(row.badges.contains(super::Badges::FLEX));
	drop(model);
	// The front-end virtualizes them as tree items.
	let items = p.front.ui.query_all("[role=treeitem]").unwrap();
	assert!(!items.is_empty());
}

#[test]
fn selecting_expands_ancestors_and_asks_to_reveal() {
	let mut p = Pair::default();
	let [main, _, ul, li, _] = page(&mut p);
	p.settle();
	assert_eq!(lines(&p)[2], "    <main>…");
	let reveal = p.front.model().elements.reveal;
	p.send(Request::Select(Some(li)));
	p.settle();
	let model = p.front.model();
	assert!(model.elements.reveal > reveal);
	assert_eq!(model.elements.reveal_node, Some(li));
	let open: Vec<_> = model
		.elements
		.rows
		.iter()
		.filter(|r| r.open)
		.map(|r| r.node)
		.collect();
	assert!(open.contains(&main) && open.contains(&ul));
	assert!(model.elements.rows.iter().any(|r| r.node == li));
	let crumbs: Vec<_> = model
		.elements
		.crumbs
		.iter()
		.map(|c| c.label.as_str())
		.collect();
	assert_eq!(crumbs, ["html", "body", "main#app", "ul.list", "li.item"]);
}

#[test]
fn edits_undo_and_redo_restore_structure() {
	let mut p = Pair::default();
	let [main, h1, ul, li, li2] = page(&mut p);
	p.send(Request::Select(Some(li)));
	p.settle();
	let before = lines(&p);
	let edits = [
		R::SetAttr { node: li, name: "title".into(), value: "x".into() },
		R::SetAttr { node: li, name: "class".into(), value: "item on".into() },
		R::RenameAttr { node: li, from: "data-k".into(), to: "data-j".into() },
		R::SetText { node: h1, text: "Chat".into() },
		R::Move(li2, true),
		R::Remove(ul),
		R::ToggleHidden(main),
	];
	let n = edits.len();
	for e in edits {
		p.send(Request::Elements(e));
	}
	p.settle();
	{
		let doc = p.target.document();
		assert_eq!(doc.attr(li, "data-j").and_then(|v| v.text()).as_deref(), Some("a"));
		assert!(doc.attr(li, "data-k").is_none());
		assert!(doc.has_class(li, "on"));
		assert_eq!(doc.text_content(h1), "Chat");
		assert_eq!(doc.children(ul), [li2, li]);
		assert_eq!(doc.parent(ul), None);
		assert!(doc.node(main).inline.is_some());
	}
	for _ in 0..n {
		p.send(Request::Elements(R::Undo));
	}
	p.send(Request::Select(Some(li)));
	p.settle();
	assert_eq!(lines(&p), before);
	{
		let doc = p.target.document();
		assert!(doc.attr(li, "title").is_none());
		assert!(!doc.has_class(li, "on"));
		assert_eq!(doc.children(ul), [li, li2]);
	}
	assert!(p.front.model().elements.can_redo);
	for _ in 0..n {
		p.send(Request::Elements(R::Redo));
	}
	p.settle();
	let doc = p.target.document();
	assert_eq!(doc.parent(ul), None);
	assert_eq!(doc.text_content(h1), "Chat");
}

#[test]
fn resetting_dom_edits_restores_the_original_subtree_and_can_be_redone() {
	let mut p = Pair::default();
	let [main, h1, ul, li, li2] = page(&mut p);
	p.send(Request::Elements(R::SetAttr {
		node:  main,
		name:  "id".into(),
		value: "edited".into(),
	}));
	p.send(Request::Elements(R::Remove(li)));
	p.send(Request::Elements(R::SetText { node: main, text: "replacement".into() }));
	p.settle();
	assert_eq!(p.target.document().text_content(main), "replacement");

	let reset = p.front.ui.query_all(".dt-el-reset").unwrap()[0];
	p.front.ui.click(reset);
	p.settle();
	let doc = p.target.document();
	assert_eq!(doc.query_all("#app").unwrap(), [main]);
	assert_eq!(doc.children(main), [h1, ul]);
	assert_eq!(doc.children(ul), [li, li2]);

	p.front.ui.handle_input(InputEvent::KeyDown {
		key:      Key::Char('z'),
		mods:     Modifiers { primary: true, shift: true, ..Modifiers::default() },
		repeat:   false,
		physical: Default::default(),
	});
	p.settle();
	assert_eq!(p.target.document().text_content(main), "replacement");

	p.inspector.detach(&mut p.target);
	let doc = p.target.document();
	assert_eq!(doc.query_all("#app").unwrap(), [main]);
	assert_eq!(doc.children(main), [h1, ul]);
	assert_eq!(doc.children(ul), [li, li2]);
}

#[test]
fn search_matches_text_tags_attributes_and_selectors() {
	let mut p = Pair::default();
	let [main, h1, ul, li, li2] = page(&mut p);
	let find = |p: &mut Pair, q: &str| {
		p.send(Request::Elements(R::Search(q.into())));
		p.settle();
		let s = p.front.model().elements.search.clone();
		(s.count, p.front.model().selected)
	};
	assert_eq!(find(&mut p, "conversation"), (1, Some(h1)));
	assert_eq!(find(&mut p, "<li"), (2, Some(li)));
	assert_eq!(find(&mut p, "data-k"), (2, Some(li)));
	assert_eq!(find(&mut p, "#app > ul"), (1, Some(ul)));
	assert_eq!(find(&mut p, "app"), (1, Some(main)));
	find(&mut p, ".item");
	p.send(Request::Elements(R::SearchStep(true)));
	p.settle();
	assert_eq!(p.front.model().selected, Some(li2));
	p.send(Request::Elements(R::SearchStep(true)));
	p.settle();
	assert_eq!(p.front.model().selected, Some(li), "wraps");
}

#[test]
fn forced_state_survives_a_hover_recompute() {
	let mut p = Pair::default();
	let [main, ..] = page(&mut p);
	p.send(Request::Elements(R::ForceState { node: main, flag: ElementState::HOVER, on: true }));
	p.settle();
	assert!(
		p.target
			.document()
			.node(main)
			.element_state
			.contains(ElementState::HOVER)
	);
	assert_eq!(p.front.model().elements.forced, [(main, ElementState::HOVER)]);
	// The pointer moves over nothing: input clears hover, the agent puts it
	// back.
	let mv = InputEvent::PointerMove {
		x:       900.0,
		y:       700.0,
		pointer: Pointer::MOUSE,
		mods:    Modifiers::default(),
	};
	p.target.input(mv);
	p.settle();
	assert!(
		p.target
			.document()
			.node(main)
			.element_state
			.contains(ElementState::HOVER)
	);
	p.send(Request::Elements(R::ForceState { node: main, flag: ElementState::HOVER, on: false }));
	p.settle();
	assert!(p.front.model().elements.forced.is_empty());
	assert!(
		!p.target
			.document()
			.node(main)
			.element_state
			.contains(ElementState::HOVER)
	);
}

#[test]
fn row_menus_open_one_at_a_time_and_close_on_a_press_outside() {
	use stencil_ui::PointerButton::{Primary, Secondary};
	let mut p = Pair::default();
	page(&mut p);
	p.settle();
	// Rows sit at y 40, 60, 80; a menu opens right of and below the press.
	p.press(300.0, 40.0, Primary);
	p.press(300.0, 60.0, Secondary);
	assert_eq!(p.menus().len(), 1);
	// Focus goes back to the tree, where it was when the menu opened.
	p.press(10.0, 80.0, Primary);
	assert!(p.menus().is_empty(), "a click on another row closes it");
	p.press(300.0, 60.0, Secondary);
	p.press(10.0, 80.0, Secondary);
	let menus = p.menus();
	assert!(menus.len() == 1 && menus[0].x < 100.0, "the second replaces the first: {menus:?}");
	p.press(300.0, 500.0, Secondary);
	assert!(p.menus().is_empty(), "a secondary press on no row closes it");
}

#[test]
fn element_shortcuts_share_the_context_menus_trailing_column() {
	let mut p = Pair::default();
	page(&mut p);
	p.settle();
	p.press(300.0, 60.0, stencil_ui::PointerButton::Secondary);
	p.wait(300.0);

	let ui = &mut p.front.ui;
	let shortcuts = ui
		.query_all("body > .pop > [role=menuitem] > [part=keys]")
		.unwrap();
	let mut shortcut_right = |label: &str| {
		let (key, row) = shortcuts
			.iter()
			.filter_map(|&key| ui.parent(key).map(|row| (key, row)))
			.find(|&(_, row)| ui.text_content(row).starts_with(label))
			.unwrap_or_else(|| panic!("missing trailing shortcut: {label}"));
		let rect = ui.rect(key).raw();
		assert!((rect.center().y - ui.rect(row).raw().center().y).abs() < 1.0, "{label}");
		rect.right()
	};

	let right = shortcut_right(&stencil_i18n::tr!("inspect.elements.edit_attribute"));
	for label in [
		stencil_i18n::tr!("inspect.elements.hide_element"),
		stencil_i18n::tr!("inspect.elements.delete_element"),
	] {
		assert!((shortcut_right(&label) - right).abs() < 1.0, "{label}");
	}
}

#[test]
fn duplicate_copies_attributes_classes_and_text() {
	let mut p = Pair::default();
	let [_, _, ul, li, li2] = page(&mut p);
	p.send(Request::Elements(R::Duplicate(li)));
	p.settle();
	let copy = p.front.model().selected.unwrap();
	let doc = p.target.document();
	assert_eq!(doc.children(ul), [li, copy, li2]);
	assert!(doc.has_class(copy, "item"));
	assert_eq!(doc.attr(copy, "data-k").and_then(|v| v.text()).as_deref(), Some("a"));
	assert_eq!(doc.text_content(copy), "a");
	p.send(Request::Elements(R::Copy(copy, Copy::Element)));
	p.settle();
	assert_eq!(p.target.copied.as_deref(), Some("<li class=\"item\" data-k=\"a\">a</li>\n"));
	p.send(Request::Elements(R::Undo));
	p.settle();
	assert_eq!(p.target.document().children(ul), [li, li2]);
}

#[test]
fn expanding_recursively_opens_every_descendant() {
	let mut p = Pair::default();
	let doc = p.target.document();
	let body = doc.body();
	let list = doc.create(Tag::Div);
	doc.add_class(list, "list");
	doc.append(body, list);
	for i in 0..5_000 {
		let row = doc.create(Tag::Div);
		doc.add_class(row, "row");
		doc.set_attr(row, "data-i", i);
		let a = doc.create(Tag::Span);
		doc.append_text(a, "x");
		doc.append(row, a);
		doc.append(list, row);
	}
	p.send(Request::Elements(R::ExpandRecursive(list)));
	p.settle();
	assert!(p.front.model().elements.rows.len() > 10_000);
}

//! The view on a headless stencil-ui document with real layout: carets
//! and hits round-trip at every textblock position, empty blocks take
//! their block's line height, updates redraw only what changed, a
//! megabyte lays out only the sections near the viewport, and the
//! positions after `webtest-selection.ts` / `webtest-endOfTextblock.ts`.

use std::{fmt::Write as _, rc::Rc, sync::Arc};

use stencil_ui::{Document, NodeId, NodeKind, Tag, gfx::Rect};

use super::{DocView, Highlight, NodeView, NodeViews, PlainViews};
use crate::{
	Align, CalloutKind,
	edit::{
		MarkType,
		builder::{
			Built, Child, a, block, blockquote, br, callout, code, doc_, em, h, h1, hr, html_block,
			img, inline_math, li, p, pre, pre_info, strike, strong, task, td, th, ul,
		},
		commands::Dir,
		model::{Attrs, Fragment, Mark, MarkSet, Node, NodeType, Slice},
		transform::{MarkRemoval, StepError, Transform},
	},
};

/// The read-only renderer's sheets, which style the editor alike.
const KIT_SHEETS: [(&str, &str); 2] = [
	("doc.css", include_str!("../../../../theme-geist/styles/doc.css")),
	("markdown.css", include_str!("../../../../markdown-view/styles/markdown.css")),
];

/// A UI with the Markdown sheets and a 800 px tall scroller holding a
/// mounted view.
fn mount() -> (Document, DocView) {
	let mut ui = Document::new();
	for (name, css) in KIT_SHEETS {
		ui.add_sheet(name, css);
	}
	let errors = ui.add_sheet(
		"t.css",
		"html, body { margin: 0 } .scroll { width: 600px; height: 800px; overflow-y: auto }",
	);
	assert!(errors.is_empty(), "{errors:?}");
	ui.set_viewport(1280.0, 800.0, 1.0);
	let body = ui.body();
	let scroll = ui.create(Tag::Div);
	ui.add_class(scroll, "scroll");
	ui.append(body, scroll);
	let view = DocView::mount(&mut ui, scroll);
	(ui, view)
}

/// `doc` drawn plainly and laid out.
fn shown(doc: &Node) -> (Document, DocView) {
	let (mut ui, mut view) = mount();
	view.update(&mut ui, doc, &mut PlainViews);
	ui.update(0.0);
	(ui, view)
}

/// Every position inside a textblock (`allPositions`).
fn all_positions(doc: &Node) -> Vec<usize> {
	fn scan(node: &Node, start: usize, out: &mut Vec<usize>) {
		if node.is_textblock() {
			out.extend(start..=start + node.content().size());
		} else {
			for (child, offset, _) in node.content().iter_offsets() {
				scan(child, start + offset + 1, out);
			}
		}
	}
	let mut out = Vec::new();
	scan(doc, 0, &mut out);
	out.retain(|&p| {
		let r = doc.resolve(p);
		char_boundary(r.parent(), p - r.start(r.depth()))
	});
	out
}

/// Whether `off` in textblock `block` is not inside a character.
fn char_boundary(block: &Node, off: usize) -> bool {
	let mut at = 0;
	for child in block.content().iter() {
		let size = child.node_size();
		if off > at && off < at + size {
			return child.text().is_none_or(|t| t.is_char_boundary(off - at));
		}
		at += size;
	}
	true
}

/// A table of a header row and body rows of text cells, the second column
/// right-aligned.
fn table(rows: &[&[&str]]) -> Built {
	let rows = rows
		.iter()
		.enumerate()
		.map(|(r, cells)| {
			let cells = cells
				.iter()
				.map(|&c| Child::from(if r == 0 { th![c] } else { td![c] }))
				.collect();
			Child::from(block(NodeType::TableRow, None, cells))
		})
		.collect();
	block(NodeType::Table, Some(Attrs::Table(Arc::from([Align::Left, Align::Right]))), rows)
}

/// The text of DOM text node `node`.
fn dom_text(ui: &Document, node: NodeId) -> String {
	match &ui.node(node).kind {
		NodeKind::Text(t) => t.clone(),
		NodeKind::Element(_) => ui.text_content(node),
	}
}

#[test]
fn an_empty_heading_takes_a_heading_tall_caret() {
	let built = doc_![h1!["Title"], h1![], p![], p!["text"]];
	let doc = built.node().clone();
	let (ui, view) = shown(&doc);
	let full = view.coords_at_pos(&ui, 1, 1).expect("laid out");
	let empty_h1 = view.coords_at_pos(&ui, 8, 1).expect("laid out");
	let empty_p = view.coords_at_pos(&ui, 10, 1).expect("laid out");
	let full_p = view.coords_at_pos(&ui, 12, 1).expect("laid out");
	assert!(
		empty_h1.h > empty_p.h + 4.0,
		"empty heading caret {empty_h1:?} is taller than an empty paragraph's {empty_p:?}"
	);
	assert!((empty_h1.h - full.h).abs() < 0.5, "{empty_h1:?} vs {full:?}");
	assert!((empty_p.h - full_p.h).abs() < 0.5, "{empty_p:?} vs {full_p:?}");
	// Both sides of the empty heading's only position draw the same caret.
	assert_eq!(view.coords_at_pos(&ui, 8, -1), Some(empty_h1));
	let hit = view
		.pos_at_coords(&ui, empty_h1.x, empty_h1.y + 1.0)
		.expect("a position");
	assert_eq!(hit.pos, 8);
	assert_eq!(hit.inside, Some(7));
}

/// A document with every kind of content (`<a>`: inside the image's
/// paragraph).
fn mixed() -> Node {
	doc_![
		h1!["Heading ", em!["one"]],
		p!["one ", em!["two", strong!["three"]], " and ", a!("https://x.y"; "a link"), " ", code![
			"code"
		]],
		p![
			"before",
			br(),
			"after ",
			img(),
			" tail ",
			strike!["struck"],
			" ",
			inline_math("x^2"),
			"."
		],
		p![img()],
		p!["ends in a break", br()],
		p![],
		ul![
			li![p!["plain item"]],
			task!(true; p!["done task"]),
			task!(false; p!["open task"], ul![li![p!["nested"]]]),
		],
		blockquote![p!["quoted"], p!["twice"]],
		callout!(CalloutKind::Warning; p!["careful"]),
		pre!["fn main() {}\nlet x = 1;"],
		table(&[&["Name", "Value"], &["a", "1"], &["b", ""]]),
		p!["last"]
	]
	.node()
	.clone()
}

#[test]
fn every_position_round_trips_between_coords_and_pos() {
	let doc = mixed();
	let (ui, view) = shown(&doc);
	let positions = all_positions(&doc);
	assert!(positions.len() > 120, "{}", positions.len());
	let mut failed = Vec::new();
	for &pos in &positions {
		let coords = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		assert!(coords.h > 5.0, "{pos}: {coords:?} has a line's height");
		let found = view
			.pos_at_coords(&ui, coords.x, coords.y + 1.0)
			.expect("a position")
			.pos;
		if found != pos {
			failed.push((pos, found, coords));
		}
	}
	assert!(failed.is_empty(), "(pos, found, coords): {failed:?}");
}

#[test]
fn sensible_screen_coordinates() {
	// `returns sensible screen coordinates`
	let doc = doc_![p!["one"], p!["two"]].node().clone();
	let (ui, view) = shown(&doc);
	let at = |pos| view.coords_at_pos(&ui, pos, 1).expect("laid out");
	let (p00, p01, p03, p10, p13) = (at(1), at(2), at(4), at(6), at(9));
	assert!(p00.h > 0.0 && p13.h > 0.0);
	assert_eq!(p00.y, p01.y);
	assert_eq!(p01.y, p03.y);
	assert_eq!(p00.bottom(), p03.bottom());
	assert_eq!(p10.y, p13.y);
	assert!(p01.x > p00.x && p03.x > p01.x && p13.x > p10.x);
	assert!(p10.y > p00.y);
}

#[test]
fn code_block_lines_and_trailing_newline() {
	// `returns proper coordinates in code blocks`
	let doc = doc_![pre!["a\nb\n"]].node().clone();
	let (ui, view) = shown(&doc);
	let p: Vec<Rect> = (1..=5)
		.map(|i| view.coords_at_pos(&ui, i, 1).expect("laid out"))
		.collect();
	assert_eq!(p[0].y, p[1].y);
	assert!(p[0].x < p[1].x);
	assert!(p[2].y > p[1].y);
	assert_eq!(p[2].y, p[3].y);
	assert!(p[2].x < p[3].x);
	assert_eq!(p[2].x, p[0].x);
	assert!(p[4].y > p[3].y, "the line after the final newline has a caret");
	assert_eq!(p[4].x.round(), p[2].x.round());
}

#[test]
fn horizontal_rects_between_blocks() {
	// `produces horizontal rectangles for positions between blocks`
	let built = doc_![p!["ha"], hr(), blockquote![p!["ba"]]];
	let doc = built.node().clone();
	let (ui, view) = shown(&doc);
	let a = view.coords_at_pos(&ui, 0, 1).expect("laid out");
	assert_eq!(a.h, 0.0);
	assert!(a.w > 0.0);
	let b = view.coords_at_pos(&ui, 4, 1).expect("laid out");
	assert_eq!(b.h, 0.0);
	assert!(b.y > a.y && b.w > 0.0);
	let c = view.coords_at_pos(&ui, 5, 1).expect("laid out");
	assert_eq!(c.h, 0.0);
	assert!(c.y > b.y);
	let d = view.coords_at_pos(&ui, 6, 1).expect("laid out");
	assert_eq!(d.h, 0.0);
	assert!(d.w > 0.0);
}

#[test]
fn wrapped_lines_put_the_caret_on_either_line() {
	// `produces sensible screen coordinates around line breaks`
	let text = "one two three four five six seven eight nine ten ".repeat(6);
	let built = doc_![p![text.as_str()]];
	let doc = built.node().clone();
	let (ui, view) = shown(&doc);
	let mut prev_after: Option<Rect> = None;
	let mut wrapped = false;
	for pos in 1..doc.content().size() {
		let after = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		if let Some(prev) = prev_after {
			assert!(prev.y < after.y || (prev.y == after.y && prev.x < after.x), "{pos}");
		}
		prev_after = Some(after);
		let found = view
			.pos_at_coords(&ui, after.x, after.y + 1.0)
			.expect("hit")
			.pos;
		assert_eq!(found, pos);
		let before = view.coords_at_pos(&ui, pos, -1).expect("laid out");
		if before.y < after.y {
			wrapped = true;
			assert!(before.x > after.x, "the end of the line above");
		}
	}
	assert!(wrapped, "the paragraph wraps");
}

#[test]
fn past_a_wrapped_lines_end_lands_at_its_end() {
	// `returns correct screen coordinates for wrapped lines`
	let (mut ui, mut view) = mount();
	let mut doc = doc_![p![]].node().clone();
	let mut end = None;
	for n in 1..100 {
		let text = "a bc de fg h".repeat(n);
		doc = doc_![p![text.as_str()]].node().clone();
		view.update(&mut ui, &doc, &mut PlainViews);
		ui.update(ui.now);
		let top = view.coords_at_pos(&ui, 1, 1).expect("laid out");
		let at = view
			.coords_at_pos(&ui, doc.content().size() - 1, 1)
			.expect("laid out");
		if at.bottom() > top.bottom() + 4.0 {
			end = Some(at);
			break;
		}
	}
	let end = end.expect("it wraps");
	let right = ui.rect_now(view.root()).raw().right() - 2.0;
	assert!(end.x + 10.0 < right, "{end:?} leaves room past the line's end");
	let hit = view
		.pos_at_coords(&ui, (end.x + 50.0).min(right), end.y + 5.0)
		.expect("a position");
	assert_eq!(hit.pos, doc.content().size() - 1);
}

#[test]
fn end_of_textblock_horizontally() {
	let cases = [
		(doc_![p!["a"], p!["<a>bcd"]], [true, true, false, false]),
		(doc_![p!["abc<a>"], p!["d"]], [false, false, true, true]),
		(doc_![p!["a<a>b"]], [false, false, false, false]),
		(doc_![p!["<a>bcd"]], [true, true, false, false]),
		(doc_![p!["abc<a>"]], [false, false, true, true]),
	];
	for (built, [left, backward, right, forward]) in cases {
		let doc = built.node().clone();
		let (ui, view) = shown(&doc);
		let at = built.tag("a");
		assert_eq!(view.end_of_textblock(&ui, at, Dir::Left), left);
		assert_eq!(view.end_of_textblock(&ui, at, Dir::Backward), backward);
		assert_eq!(view.end_of_textblock(&ui, at, Dir::Right), right);
		assert_eq!(view.end_of_textblock(&ui, at, Dir::Forward), forward);
	}
}

#[test]
fn end_of_textblock_vertically_follows_visual_lines() {
	let one = doc_![p!["abc<a>"]];
	let (ui, view) = shown(one.node());
	assert!(view.end_of_textblock(&ui, one.tag("a"), Dir::Up));
	assert!(view.end_of_textblock(&ui, one.tag("a"), Dir::Down));

	let long = "foo ".repeat(99);
	let end = doc_![p![format!("{long}<a>foo").as_str()]];
	let (ui, view) = shown(end.node());
	assert!(!view.end_of_textblock(&ui, end.tag("a"), Dir::Up));
	assert!(view.end_of_textblock(&ui, end.tag("a"), Dir::Down));

	let start = doc_![p![format!("foo <a>{long}").as_str()]];
	let (ui, view) = shown(start.node());
	assert!(view.end_of_textblock(&ui, start.tag("a"), Dir::Up));
	assert!(!view.end_of_textblock(&ui, start.tag("a"), Dir::Down));

	// `works for virtual motion when in a mark`
	let filler = "foo ".repeat(49);
	let marked = doc_![p![
		a!("u"; "fo<a>o "),
		filler.as_str(),
		a!("u"; "fo<b>o "),
		filler.as_str(),
		a!("u"; "fo<c>o")
	]];
	let (ui, view) = shown(marked.node());
	let dirs =
		|at| [view.end_of_textblock(&ui, at, Dir::Up), view.end_of_textblock(&ui, at, Dir::Down)];
	assert_eq!(dirs(marked.tag("a")), [true, false]);
	assert_eq!(dirs(marked.tag("b")), [false, false]);
	assert_eq!(dirs(marked.tag("c")), [false, true]);
}

#[test]
fn dom_matches_the_rendered_markdown() {
	let doc = doc_![
		h!(5; "five"),
		ul![li![p!["plain"]], task!(true; p!["done"]), task!(false; p!["open"])],
		callout!(CalloutKind::Note; p!["n"]),
		callout!(CalloutKind::Tip; p!["t"]),
		callout!(CalloutKind::Important; p!["i"]),
		callout!(CalloutKind::Warning; p!["w"]),
		callout!(CalloutKind::Caution; p!["c"]),
		table(&[&["h1", "h2"], &["a", "b"]]),
		p!["soft\nbreak ", strong!["bold"]]
	]
	.node()
	.clone();
	let (ui, view) = shown(&doc);
	let h5 = view.node_dom(0).expect("drawn");
	assert_eq!(ui.node(h5).tag(), Some(Tag::H4));
	assert!(ui.has_class(h5, "h5"));
	let list = view.node_dom(6).expect("drawn");
	assert_eq!(ui.node(list).tag(), Some(Tag::Ul));
	assert!(ui.has_class(list, "tasks"));
	let items = ui.children(list).to_vec();
	assert!(!ui.has_class(items[0], "task"));
	assert!(ui.has_class(items[1], "task") && ui.has_class(items[1], "done"));
	assert!(ui.has_class(items[2], "task") && !ui.has_class(items[2], "done"));
	let box_of = |li: NodeId| {
		ui.children(li)
			.iter()
			.copied()
			.find(|&c| ui.has_class(c, "cb"))
			.expect("a task box")
	};
	assert!(ui.has_class(box_of(items[1]), "on"));
	let cb = box_of(items[2]);
	assert!(!ui.has_class(cb, "on"));
	assert_eq!(
		view.node_from_dom(&ui, cb),
		Some(
			doc.child(0).node_size()
				+ 1
				+ doc.child(1).child(0).node_size()
				+ doc.child(1).child(1).node_size()
		)
	);
	let mut pos = doc.child(0).node_size() + doc.child(1).node_size();
	for kind in ["note", "tip", "important", "warning", "caution"] {
		let el = view.node_dom(pos).expect("drawn");
		assert!(ui.has_class(el, "callout") && ui.has_class(el, kind), "{kind}");
		let kids = ui.children(el);
		assert!(ui.has_class(kids[0], "co-ic") && ui.has_class(kids[1], "co-body"));
		pos += doc.child(2).node_size();
	}
	let tbl = view.node_dom(pos).expect("drawn");
	assert!(ui.has_class(tbl, "tbl"));
	let table_el = ui.children(tbl)[0];
	let [thead, tbody] = ui.children(table_el)[..] else {
		panic!("thead and tbody");
	};
	assert_eq!(ui.node(thead).tag(), Some(Tag::Thead));
	assert_eq!(ui.children(thead).len(), 1);
	assert_eq!(ui.children(tbody).len(), 1);
	pos += doc.child(7).node_size();
	let para = view.node_dom(pos).expect("drawn");
	let first = ui.children(para)[0];
	assert_eq!(dom_text(&ui, first), "soft break ", "a soft break draws as a space");
	let bold = ui.children(para)[1];
	assert_eq!(ui.node(bold).tag(), Some(Tag::Strong));
}

#[test]
fn a_keystroke_redraws_only_its_paragraph() {
	let mut children: Vec<Child> = (0..40)
		.map(|i| Child::from(p![format!("paragraph {i}").as_str()]))
		.collect();
	children.push(Child::from(ul![li![p!["nested item"]], li![p!["other"]]]));
	let doc = block(NodeType::Doc, None, children).node().clone();
	let (mut ui, mut view) = shown(&doc);
	let starts: Vec<usize> = doc.content().iter_offsets().map(|(_, o, _)| o).collect();
	let doms: Vec<NodeId> = starts
		.iter()
		.map(|&s| view.node_dom(s).expect("drawn"))
		.collect();

	// Type into paragraph 7.
	let at = starts[7] + 1 + "paragraph".len();
	let typed = Slice::new(Fragment::from_node(Node::text_node("x", MarkSet::none())), 0, 0);
	let next = doc.replace(at, at, &typed).expect("fits");
	let before = view.rebuilt();
	view.update(&mut ui, &next, &mut PlainViews);
	ui.update(16.0);
	assert_eq!(view.rebuilt() - before, 1, "one textblock redrawn");
	for (k, (_, s, _)) in next.content().iter_offsets().enumerate() {
		assert_eq!(view.node_dom(s), Some(doms[k]), "block {k} keeps its element");
	}
	let text = ui.children(doms[7])[0];
	assert_eq!(dom_text(&ui, text), "paragraphx 7");

	// Type into the nested list item (one position later now).
	let list = *starts.last().expect("a list") + 1;
	let item = list + 3;
	let next2 = next.replace(item, item, &typed).expect("fits");
	let before = view.rebuilt();
	view.update(&mut ui, &next2, &mut PlainViews);
	assert_eq!(view.rebuilt() - before, 1);
	assert_eq!(view.node_dom(list), Some(doms[40]));
	assert_eq!(view.node_dom(starts[39] + 1), Some(doms[39]));

	// Bold a word: the paragraph's inline content is redrawn, nothing else.
	let p3 = starts[3] + 1;
	let strong = Mark::new(MarkType::Strong);
	let para = next2.child(3);
	let marked = Node::text_node("paragraph", MarkSet::one(strong));
	let rest = Node::text_node(" 3", MarkSet::none());
	let new_para = para.copy(Fragment::from_vec(vec![marked, rest]));
	let next3 = next2
		.replace(p3 - 1, p3 - 1 + para.node_size(), &Slice::new(Fragment::from_node(new_para), 0, 0))
		.expect("fits");
	let before = view.rebuilt();
	view.update(&mut ui, &next3, &mut PlainViews);
	assert_eq!(view.rebuilt() - before, 1);
	assert_eq!(view.node_dom(starts[3]), Some(doms[3]), "same markup: updated in place");
	let kids = ui.children(doms[3]);
	assert_eq!(ui.node(kids[0]).tag(), Some(Tag::Strong));

	// Splitting a paragraph draws the new half only.
	let split = next3
		.replace(
			at + 1,
			at + 1,
			&Slice::new(Fragment::from_vec(vec![p![].node().clone(), p![].node().clone()]), 1, 1),
		)
		.expect("fits");
	let before = view.rebuilt();
	view.update(&mut ui, &split, &mut PlainViews);
	assert!(view.rebuilt() - before <= 2, "{}", view.rebuilt() - before);
	// Paragraph 8 moved by the typed `x` and the split's two tokens.
	assert_eq!(view.node_dom(starts[8] + 3), Some(doms[8]), "the next paragraph keeps its element");
}

/// `built`'s document after `f`'s transform, drawn over it in `view`.
fn step(
	ui: &mut Document,
	view: &mut DocView,
	doc: &Node,
	f: impl FnOnce(&mut Transform) -> Result<&mut Transform, StepError>,
) -> Node {
	let mut tr = Transform::new(doc.clone());
	f(&mut tr).expect("the step applies");
	let next = tr.doc().clone();
	view.update(ui, &next, &mut PlainViews);
	ui.update(16.0);
	next
}

/// Text `t` as a fragment.
fn text(t: &str) -> Fragment {
	Fragment::from_node(Node::text_node(t, MarkSet::none()))
}

#[test]
fn a_file_location_does_not_turn_the_edited_list_or_its_text_around() {
	let doc = crate::edit::source::parse("- src/a.rs:4 שלום.").doc;
	let (ui, view) = shown(&doc);
	assert!(ui.has_class(view.node_dom(0).expect("list"), "rtl"));
	let path = view.coords_at_pos(&ui, 4, 1).expect("inside the path");
	assert!(path.x > 300.0, "path starts in the right half: {path:?}");
}

#[test]
fn a_list_hangs_its_markers_on_the_side_its_prose_reads_from() {
	let doc = doc_![ul![li![p![code!["ls"], " سلام"]]], ul![li![p!["abc"]]]]
		.node()
		.clone();
	let (mut ui, mut view) = shown(&doc);
	let second = doc.child(0).node_size();
	let rtl =
		|ui: &Document, view: &DocView, pos| ui.has_class(view.node_dom(pos).expect("drawn"), "rtl");
	assert!(rtl(&ui, &view, 0), "inline code does not decide");
	assert!(!rtl(&ui, &view, second));
	// Typing before the Latin word turns its list around, deleting it back.
	let next = step(&mut ui, &mut view, &doc, |tr| tr.insert(second + 3, text("ب ")));
	assert!(rtl(&ui, &view, second));
	let end = second + 3 + "ب ".len();
	step(&mut ui, &mut view, &next, |tr| tr.delete(second + 3, end));
	assert!(!rtl(&ui, &view, second));
}

#[test]
fn draws_keep_the_dom_of_untouched_nodes() {
	// `doesn't redraw nodes after changes`
	let built = doc_![h1!["foo<a>"], p!["bar"]];
	let (mut ui, mut view) = shown(built.node());
	let old_p = view.node_dom(5);
	let at = built.tag("a");
	let next = step(&mut ui, &mut view, built.node(), |tr| tr.insert(at, text("!")));
	assert_eq!(view.node_dom(next.child(0).node_size()), old_p);

	// `doesn't redraw nodes before changes` and `between changes`
	let doc = doc_![p!["foo"], h1!["bar"], pre!["baz"]].node().clone();
	let (mut ui, mut view) = shown(&doc);
	let (old_p, old_pre) = (view.node_dom(0), view.node_dom(10));
	let next = step(&mut ui, &mut view, &doc, |tr| tr.insert(7, text("!")));
	assert_eq!(view.node_dom(0), old_p);
	assert_eq!(view.node_dom(11), old_pre);
	assert_eq!(dom_text(&ui, view.node_dom(5).expect("drawn")), "b!ar");

	// `doesn't redraw siblings of a split node`
	let next = step(&mut ui, &mut view, &next, |tr| tr.split(8, 1, None));
	assert_eq!(next.child_count(), 4);
	assert_eq!(view.node_dom(0), old_p);
	assert_eq!(view.node_dom(next.content().offset(3)), old_pre);

	// `doesn't redraw siblings of a joined node`
	let doc = doc_![p!["foo"], h1!["bar"], h1!["x"], pre!["baz"]]
		.node()
		.clone();
	let (mut ui, mut view) = shown(&doc);
	let (old_p, old_pre) = (view.node_dom(0), view.node_dom(13));
	let next = step(&mut ui, &mut view, &doc, |tr| tr.join(10, 1));
	assert_eq!(next.child_count(), 3);
	assert_eq!(view.node_dom(0), old_p);
	assert_eq!(view.node_dom(11), old_pre);

	// `doesn't redraw after a big deletion`
	let doc = doc_![p![], p![], p![], p![], p![], p![], p![], p![], h1!["!"], p![], p![]];
	let (mut ui, mut view) = shown(doc.node());
	let old_h = view.node_dom(16);
	let next = step(&mut ui, &mut view, doc.node(), |tr| tr.delete(2, 14));
	assert_eq!(next.child(2).kind(), NodeType::Heading);
	assert_eq!(view.node_dom(4), old_h);
}

#[test]
fn splits_reuse_the_paragraphs_that_still_match() {
	// `doesn't redraw following paragraphs when a paragraph is split`
	let doc = doc_![p!["abcde"], p!["fg"]].node().clone();
	let (mut ui, mut view) = shown(&doc);
	let last = view.node_dom(7);
	let next = step(&mut ui, &mut view, &doc, |tr| tr.split(3, 1, None));
	assert_eq!(view.node_dom(next.content().offset(2)), last);

	// `doesn't greedily match nodes that have another match`
	let doc = doc_![p!["a"], p!["b"], p![]].node().clone();
	let (mut ui, mut view) = shown(&doc);
	let second = view.node_dom(3);
	let next = step(&mut ui, &mut view, &doc, |tr| tr.split(2, 1, None));
	assert_eq!(view.node_dom(next.content().offset(2)), second);
}

#[test]
fn swatches_and_severity_pills_draw_as_the_renderer_draws_them() {
	let doc = doc_![
		p!["Brand #ff0000 and ", code!["#0f0"], " not #12g4 end"],
		table(&[&["Risk", "Level"], &["a", "High"], &["b", "maybe"]])
	]
	.node()
	.clone();
	let (ui, view) = shown(&doc);
	let para = view.node_dom(0).expect("drawn");
	let kids = ui.children(para).to_vec();
	let swatch = kids
		.iter()
		.copied()
		.find(|&c| ui.has_class(c, "swatch"))
		.expect("a prose swatch");
	let chip = ui.children(swatch)[0];
	assert!(ui.has_class(chip, "chip"));
	assert_eq!(ui.text_content(swatch), "#ff0000");
	let code = kids
		.iter()
		.copied()
		.find(|&c| ui.node(c).tag() == Some(Tag::Code))
		.expect("inline code");
	let has_chip = |n: NodeId| {
		let mut stack = vec![n];
		while let Some(n) = stack.pop() {
			if ui.has_class(n, "chip") {
				return true;
			}
			stack.extend(ui.children(n).iter().copied());
		}
		false
	};
	assert!(has_chip(code), "a code span that is a color gets a chip");
	assert_eq!(kids.iter().filter(|&&c| ui.has_class(c, "swatch")).count(), 1, "#12g4 is none");
	assert_eq!(ui.text_content(para), "Brand #ff0000 and #0f0 not #12g4 end");

	let pills: Vec<String> = {
		let mut out = Vec::new();
		let mut stack = vec![view.root()];
		while let Some(n) = stack.pop() {
			if ui.has_class(n, "sev") {
				assert!(ui.has_class(n, "high"));
				assert_eq!(ui.node(ui.children(n)[0]).tag(), Some(Tag::I));
				out.push(ui.text_content(n));
			}
			stack.extend(ui.children(n).iter().copied());
		}
		out
	};
	assert_eq!(pills, ["High"], "only the cell that is a level");

	// Positions run through the decorated text.
	for pos in all_positions(&doc) {
		let c = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		assert_eq!(view.pos_at_coords(&ui, c.x, c.y + 1.0).map(|h| h.pos), Some(pos), "{c:?}");
	}
}

#[test]
fn bolding_before_other_marked_text_redraws_the_paragraph() {
	// Pre-matched descriptions inside a mark that closes earlier die with
	// it; the matching must not reach for them.
	let doc = doc_![p![
		"A fixture with ",
		em!["every"],
		" x: ",
		strong!["strong"],
		", ",
		em!["emphasis"],
		", y"
	]]
	.node()
	.clone();
	let (mut ui, mut view) = shown(&doc);
	let mut tr = Transform::new(doc);
	tr.add_mark(3, 15, Mark::new(MarkType::Strong))
		.expect("applies");
	let next = tr.doc().clone();
	view.update(&mut ui, &next, &mut PlainViews);
	ui.update(16.0);
	let para = view.node_dom(0).expect("drawn");
	assert_eq!(ui.text_content(para), "A fixture with every x: strong, emphasis, y");
	let strongs: Vec<String> = ui
		.children(para)
		.iter()
		.filter(|&&c| ui.node(c).tag() == Some(Tag::Strong))
		.map(|&c| ui.text_content(c))
		.collect();
	assert_eq!(strongs, ["fixture with", "strong"]);
	// And back: the mark removed again.
	let mut tr = Transform::new(next.clone());
	tr.remove_mark(3, 15, MarkRemoval::Type(MarkType::Strong))
		.expect("applies");
	let back = tr.doc().clone();
	view.update(&mut ui, &back, &mut PlainViews);
	ui.update(ui.now);
	assert_eq!(ui.text_content(para), "A fixture with every x: strong, emphasis, y");
	for pos in all_positions(&back) {
		let c = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		assert_eq!(view.pos_at_coords(&ui, c.x, c.y + 1.0).map(|h| h.pos), Some(pos));
	}
}

#[test]
fn moved_blocks_keep_their_dom() {
	let doc = doc_![p!["zero"], p!["one"], p!["two"], p!["three"], p!["four"], p!["five"]]
		.node()
		.clone();
	let (mut ui, mut view) = shown(&doc);
	let dom_of = |view: &DocView, doc: &Node, i: usize| view.node_dom(doc.content().offset(i));
	let before: Vec<_> = (0..6).map(|i| dom_of(&view, &doc, i)).collect();
	let kids = |doc: &Node| doc.content().iter().cloned().collect::<Vec<_>>();
	let reorder = |doc: &Node, order: &[usize]| {
		let k = kids(doc);
		doc.copy(Fragment::from_vec(order.iter().map(|&i| k[i].clone()).collect()))
	};

	// Child 0 to after child 4 (a drag down).
	let rebuilt = view.rebuilt();
	let down = reorder(&doc, &[1, 2, 3, 4, 0, 5]);
	view.update(&mut ui, &down, &mut PlainViews);
	ui.update(16.0);
	assert_eq!(view.rebuilt(), rebuilt, "nothing redrawn");
	for (at, was) in [1, 2, 3, 4, 0, 5].into_iter().enumerate() {
		assert_eq!(dom_of(&view, &down, at), before[was], "child {was} now at {at}");
	}
	let order: Vec<String> = (0..6)
		.map(|i| ui.text_content(dom_of(&view, &down, i).expect("drawn")))
		.collect();
	assert_eq!(order, ["one", "two", "three", "four", "zero", "five"]);

	// Child 4 to index 0 (a drag up).
	let up = reorder(&down, &[4, 0, 1, 2, 3, 5]);
	view.update(&mut ui, &up, &mut PlainViews);
	ui.update(32.0);
	assert_eq!(view.rebuilt(), rebuilt, "nothing redrawn");
	for (at, was) in [0, 1, 2, 3, 4, 5].into_iter().enumerate() {
		assert_eq!(dom_of(&view, &up, at), before[was]);
	}
	let caret = view.coords_at_pos(&ui, 1, 1).expect("laid out");
	assert_eq!(
		view
			.pos_at_coords(&ui, caret.x, caret.y + 1.0)
			.map(|h| h.pos),
		Some(1)
	);

	// List items move within their list the same way.
	let list = doc_![ul![li![p!["a"]], li![p!["b"]], li![p!["c"]]]]
		.node()
		.clone();
	let (mut ui, mut view) = shown(&list);
	let items: Vec<_> = (0..3)
		.map(|i| view.node_dom(1 + list.child(0).content().offset(i)))
		.collect();
	let ul = list.child(0);
	let k: Vec<Node> = ul.content().iter().cloned().collect();
	let moved_ul = ul.copy(Fragment::from_vec(vec![k[2].clone(), k[0].clone(), k[1].clone()]));
	let moved = list.copy(Fragment::from_node(moved_ul.clone()));
	let rebuilt = view.rebuilt();
	view.update(&mut ui, &moved, &mut PlainViews);
	assert_eq!(view.rebuilt(), rebuilt);
	for (at, was) in [2, 0, 1].into_iter().enumerate() {
		assert_eq!(view.node_dom(1 + moved_ul.content().offset(at)), items[was]);
	}
}

#[test]
fn merged_text_draws_in_one_mark() {
	// `doesn't get confused by merged nodes`
	let doc = doc_![p![strong!["one"], " two ", strong!["three"]]]
		.node()
		.clone();
	let (mut ui, mut view) = shown(&doc);
	step(&mut ui, &mut view, &doc, |tr| tr.remove_mark(1, 4, MarkRemoval::Type(MarkType::Strong)));
	let para = view.node_dom(0).expect("drawn");
	let strongs = ui
		.children(para)
		.iter()
		.filter(|&&c| ui.node(c).tag() == Some(Tag::Strong))
		.count();
	assert_eq!(strongs, 1);
	assert_eq!(ui.text_content(para), "one two three");
}

/// A varied document of about `bytes` bytes of text.
fn corpus(bytes: usize) -> Node {
	let mut blocks = Vec::new();
	let mut size = 0;
	let mut i = 0;
	while size < bytes {
		let mut s = String::new();
		let built = match i % 8 {
			0 => {
				let _ = write!(s, "Section {i}");
				h!(2; s.as_str())
			},
			1 => p![
				format!("Paragraph {i} with ").as_str(),
				strong!["bold"],
				", ",
				em!["emphasis"],
				", ",
				code!["code"],
				", a ",
				a!("https://example.com"; "link"),
				" and more words to wrap across the column width."
			],
			2 => ul![li![p![format!("item {i} one").as_str()]], task!(false; p!["a task"])],
			3 => blockquote![p![format!("A quote {i} that goes on").as_str()]],
			4 => table(&[&["Name", "Value"], &["a", "1"]]),
			5 => pre![format!("fn f{i}() -> u32 {{\n    {i}\n}}").as_str()],
			6 => hr(),
			_ => p![format!("Plain paragraph {i} with some text in it.").as_str()],
		};
		let node = built.node().clone();
		size += node.node_size();
		blocks.push(node);
		i += 1;
	}
	NodeType::Doc.create(None, Fragment::from_vec(blocks), MarkSet::none())
}

#[test]
fn a_megabyte_mounts_laying_out_the_viewport_and_types_touching_one_section() {
	let doc = corpus(1 << 20);
	let (mut ui, mut view) = mount();
	view.update(&mut ui, &doc, &mut PlainViews);
	ui.update(0.0);
	ui.update(16.0);
	let laid_out = ui.take_flush_times().laid_out;
	let sections = ui.children(view.root()).len();
	assert!(sections > 300, "{sections} sections");
	assert!(
		laid_out < 3 * sections as u64,
		"only the sections near the viewport lay out ({laid_out} boxes for {sections} sections)"
	);

	let p1 = doc.content().offset(1) + 1 + "Paragraph 1".len();
	let typed = Slice::new(Fragment::from_node(Node::text_node("x", MarkSet::none())), 0, 0);
	let mut cur = doc;
	let mut now = 32.0;
	for k in 0..50 {
		let next = cur.replace(p1 + k, p1 + k, &typed).expect("fits");
		let before = view.rebuilt();
		view.update(&mut ui, &next, &mut PlainViews);
		ui.update(now);
		assert_eq!(view.rebuilt() - before, 1, "a keystroke redraws one paragraph");
		assert_eq!(ui.children(view.root()).len(), sections, "sections stay");
		now += 8.0;
		cur = next;
	}
	let caret = view
		.coords_at_pos(&ui, p1 + 50, 1)
		.expect("near the top: laid out");
	assert!(caret.h > 0.0);
	let far = cur.content().size() - 3;
	assert_eq!(view.coords_at_pos(&ui, far, 1), None, "the end is not laid out");
}

#[test]
fn the_last_block_moved_to_the_front_keeps_every_block_drawn() {
	let doc = corpus(16 << 10);
	let (mut ui, mut view) = mount();
	view.update(&mut ui, &doc, &mut PlainViews);
	ui.update(0.0);
	assert!(ui.children(view.root()).len() > 2, "several sections");
	let mut blocks: Vec<Node> = doc.content().iter().cloned().collect();
	let last = blocks.pop().expect("blocks");
	blocks.insert(0, last);
	let moved = NodeType::Doc.create(None, Fragment::from_vec(blocks), MarkSet::none());
	view.update(&mut ui, &moved, &mut PlainViews);
	ui.update(16.0);
	let drawn: usize = ui
		.children(view.root())
		.iter()
		.map(|&section| ui.children(section).len())
		.sum();
	assert_eq!(drawn, moved.content().child_count());
}

/// Host views: mermaid fences as figures (one unit), highlighted code.
struct Figures {
	/// Figures drawn.
	drawn:     usize,
	/// Views destroyed.
	destroyed: usize,
}

impl NodeViews for Figures {
	fn render(&mut self, ui: &mut Document, node: &Node) -> Option<NodeView> {
		if node.kind() != NodeType::CodeBlock || node.attrs().language() != Some("mermaid") {
			return None;
		}
		self.drawn += 1;
		let fig = ui.create(Tag::Figure);
		ui.add_class(fig, "mfig");
		ui.append_text(fig, "diagram");
		Some(NodeView { dom: fig, content_dom: None })
	}

	fn update(&mut self, _ui: &mut Document, _view: &NodeView, _node: &Node) -> bool {
		true
	}

	fn highlights(&mut self, node: &Node) -> Vec<Highlight> {
		let text = node.text_content();
		text
			.find("fn")
			.map_or_default(|at| vec![Highlight { range: at..at + 2, class: Rc::from("kw") }])
	}

	fn destroy(&mut self, _ui: &mut Document, _dom: NodeId) {
		self.destroyed += 1;
	}
}

#[test]
fn host_views_draw_figures_as_units_and_highlight_code() {
	let mermaid = pre_info!("mermaid"; "graph TD\nA-->B");
	let doc = doc_![p!["a"], mermaid, pre!["x fn y"], p!["b"]]
		.node()
		.clone();
	let (mut ui, mut view) = mount();
	let mut views = Figures { drawn: 0, destroyed: 0 };
	view.update(&mut ui, &doc, &mut views);
	ui.update(0.0);
	assert_eq!(views.drawn, 1);
	let fig_pos = doc.child(0).node_size();
	assert!(view.is_unit(fig_pos), "the figure is one caret stop");
	let fig = view.node_dom(fig_pos).expect("drawn");
	assert!(ui.has_class(fig, "mfig"));
	let label = ui.children(fig)[0];
	let end = fig_pos + doc.child(1).node_size();
	assert_eq!(view.pos_from_dom(&ui, label, 0, -1), Some(fig_pos + 1));
	assert_eq!(view.pos_from_dom(&ui, label, 7, 1), Some(end - 1));

	// The highlighted keyword is its own span; positions run through it.
	let code_start = end + 1;
	let keyword = view.node_dom(code_start + 2).expect("drawn");
	let kw = ui
		.parent(keyword)
		.filter(|&s| ui.has_class(s, "kw"))
		.expect("a highlight span");
	assert_eq!(dom_text(&ui, kw), "fn");
	for pos in code_start..=code_start + 6 {
		let c = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		let back = view.pos_at_coords(&ui, c.x, c.y + 1.0).expect("hit").pos;
		assert_eq!(back, pos);
	}

	// Removing the figure tells the host.
	let without = doc.replace(fig_pos, end, &Slice::empty()).expect("fits");
	view.update(&mut ui, &without, &mut views);
	assert_eq!(views.destroyed, 1);

	// Bringing it back draws it anew; destroying the view drops it too.
	view.update(&mut ui, &doc, &mut views);
	assert_eq!(views.drawn, 2);
	let root = view.root();
	view.destroy(&mut ui, &mut views);
	assert_eq!(views.destroyed, 2);
	assert!(!ui.contains(root));
}

/// Host views claiming an HTML block by its content: one opening with
/// `<img` is drawn as a `figure.pic`, any other is left to the default DOM.
struct Pictures {
	/// Whether [`NodeViews::claims`] is answered (a host that does not opt
	/// in keeps the default's never).
	claim:   bool,
	/// Nodes offered to [`NodeViews::render`].
	offered: usize,
}

impl Pictures {
	/// Whether `node` is an HTML block of a picture.
	fn is_picture(node: &Node) -> bool {
		node.kind() == NodeType::HtmlBlock && node.text_content().starts_with("<img")
	}
}

impl NodeViews for Pictures {
	fn render(&mut self, ui: &mut Document, node: &Node) -> Option<NodeView> {
		self.offered += 1;
		if !Self::is_picture(node) {
			return None;
		}
		let fig = ui.create(Tag::Figure);
		ui.add_class(fig, "pic");
		Some(NodeView { dom: fig, content_dom: None })
	}

	fn update(&mut self, _ui: &mut Document, _view: &NodeView, node: &Node) -> bool {
		Self::is_picture(node)
	}

	fn claims(&mut self, node: &Node) -> bool {
		self.claim && Self::is_picture(node)
	}
}

/// Whether the block at `pos` is drawn by the host (`figure.pic`).
fn is_pic(ui: &Document, view: &DocView, pos: usize) -> bool {
	view
		.node_dom(pos)
		.is_some_and(|dom| ui.has_class(dom, "pic"))
}

#[test]
fn a_declined_block_is_offered_again_when_the_host_claims_its_new_content() {
	let at = p!["a"].node().node_size();
	let with = |html: &str| doc_![p!["a"], html_block(html)].node().clone();
	let (mut ui, mut view) = mount();
	let mut views = Pictures { claim: true, offered: 0 };
	view.update(&mut ui, &with("<!-- note -->"), &mut views);
	assert!(!is_pic(&ui, &view, at));

	view.update(&mut ui, &with("<img src=\"a.png\">"), &mut views);
	assert!(is_pic(&ui, &view, at), "the claimed content draws through the host");

	view.update(&mut ui, &with("<!-- again -->"), &mut views);
	assert!(!is_pic(&ui, &view, at), "content the host declines is the default DOM again");
	ui.update(0.0);
	let dom = view.node_dom(at).expect("drawn");
	assert_eq!(dom_text(&ui, dom), "<!-- again -->");
}

#[test]
fn a_host_that_does_not_claim_is_not_asked_again_when_a_block_changes() {
	let at = p!["a"].node().node_size();
	let with = |para: &str, html: &str| doc_![p![para], html_block(html)].node().clone();
	let (mut ui, mut view) = mount();
	let mut views = Pictures { claim: false, offered: 0 };
	view.update(&mut ui, &with("a", "<!-- note -->"), &mut views);
	let drawn = views.offered;
	view.update(&mut ui, &with("ab", "<!-- note -->"), &mut views);
	view.update(&mut ui, &with("ab", "<img src=\"a.png\">"), &mut views);
	assert_eq!(views.offered, drawn, "no node is offered again");
	assert!(!is_pic(&ui, &view, at));

	// Opted in, a typed paragraph is still not offered: only a node the
	// host claims is.
	let mut views = Pictures { claim: true, offered: 0 };
	let (mut ui, mut view) = mount();
	view.update(&mut ui, &with("a", "<!-- note -->"), &mut views);
	let drawn = views.offered;
	view.update(&mut ui, &with("ab", "<!-- note -->"), &mut views);
	assert_eq!(views.offered, drawn);
}

/// Host views drawing inline math as a box shorter than the line (as a
/// typeset formula is).
struct Formulas;

impl NodeViews for Formulas {
	fn render(&mut self, ui: &mut Document, node: &Node) -> Option<NodeView> {
		if node.kind() != NodeType::InlineMath {
			return None;
		}
		let span = ui.create(Tag::Span);
		ui.add_class(span, "math");
		ui.set_style(
			span,
			"display: inline-block; width: 40px; height: 12px; vertical-align: middle",
		);
		Some(NodeView { dom: span, content_dom: None })
	}
}

#[test]
fn the_caret_keeps_its_lines_height_beside_units() {
	let built = doc_![p![
		"Plain text with ",
		code!["inline code"],
		", math ",
		inline_math("x^2"),
		" and ",
		strong!["bold"],
		" words ",
		img(),
		inline_math("y"),
		"."
	]];
	let doc = built.node().clone();
	let (mut ui, mut view) = mount();
	view.update(&mut ui, &doc, &mut Formulas);
	ui.update(0.0);
	let line = view.coords_at_pos(&ui, 1, 1).expect("laid out");
	for pos in all_positions(&doc) {
		for side in [-1, 1] {
			let c = view.coords_at_pos(&ui, pos, side).expect("laid out");
			assert!(
				(c.y - line.y).abs() < 0.5 && (c.h - line.h).abs() < 0.5,
				"{pos} (side {side}): {c:?} is not the line's {line:?}"
			);
		}
		let c = view.coords_at_pos(&ui, pos, 1).expect("laid out");
		let found = view.pos_at_coords(&ui, c.x, c.y + 1.0).expect("a hit").pos;
		assert_eq!(found, pos, "{c:?}");
	}
}

#[test]
fn selection_rects_cover_text_atoms_and_empty_blocks() {
	let built = doc_![p!["<a>one ", img(), " two"], p![], p!["three<b> four"]];
	let doc = built.node().clone();
	let (ui, view) = shown(&doc);
	let mut out = Vec::new();
	view.selection_rects(&ui, built.tag("a"), built.tag("b"), &mut out);
	assert!(out.len() >= 4, "{out:?}");
	let first = view
		.coords_at_pos(&ui, built.tag("a"), 1)
		.expect("laid out");
	let last = view
		.coords_at_pos(&ui, built.tag("b"), -1)
		.expect("laid out");
	assert!(
		out.iter()
			.any(|r| (r.x - first.x).abs() < 0.5 && r.y <= first.y + 0.5)
	);
	assert!(out.iter().any(|r| (r.right() - last.x).abs() < 0.5));
	assert!(out.iter().all(|r| r.w > 0.0 && r.h > 0.0));
}

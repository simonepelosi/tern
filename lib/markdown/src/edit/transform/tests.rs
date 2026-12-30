//! Tests ported from `prosemirror-transform/test` (`test-mapping`,
//! `test-step`, `test-replace_step`, `test-structure`, `test-trans`),
//! adapted to the Markdown schema.

use super::{
	Mappable, Mapping, MarkRemoval, ReplaceStep, Step, StepMap, TextChange, Transform, TypeAttrs,
	can_split, find_wrapping, lift_target,
};
use crate::edit::{
	builder::{
		Built, a, blockquote, br, code, doc_, em, h1, h2, heading, hr, img, img_of, li, link, ol, p,
		plain, pre, strong, ul,
	},
	model::{Attrs, Fragment, MarkSet, MarkType, Node, NodeType, Slice},
};

// ---- helpers (trans.ts) ----

/// The transform undoing `tr`.
fn invert(tr: &Transform) -> Transform {
	let mut out = Transform::new(tr.doc().clone());
	for i in (0..tr.steps().len()).rev() {
		out.step(tr.steps()[i].invert(&tr.docs()[i]))
			.expect("inverted step applies");
	}
	out
}

/// Checks `pos` maps to `new_pos`, and back through mirrored inverses.
fn check_mapping(mapping: &Mapping, pos: usize, new_pos: usize, tag: &str) {
	assert_eq!(mapping.map(pos, 1), new_pos, "mapping tag <{tag}>");
	let maps = mapping.maps();
	let mut remap = Mapping::from_maps(maps.iter().map(StepMap::invert).collect());
	for i in (0..maps.len()).rev() {
		remap.append_map(maps[i].clone(), Some(i));
	}
	assert_eq!(remap.map(pos, 1), pos, "remapping tag <{tag}>");
}

/// Checks the result, that inverting restores the start, and that tags
/// map.
fn check(tr: &Transform, before: &Built, expect: &Built) {
	assert_eq!(tr.doc(), expect.node());
	assert_eq!(invert(tr).doc(), tr.before());
	for (tag, pos) in expect.tags() {
		check_mapping(tr.mapping(), before.tag(tag), pos, tag);
	}
}

fn tr(doc: &Built) -> Transform {
	Transform::new(doc.node().clone())
}

fn frag(nodes: &[&Built]) -> Fragment {
	Fragment::from_vec(nodes.iter().map(|b| b.node().clone()).collect())
}

fn para() -> Node {
	NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none())
}

fn b_or_a(doc: &Built) -> usize {
	doc.try_tag("b").unwrap_or_else(|| doc.tag("a"))
}

// ---- test-mapping.ts ----

fn mk(maps: &[&[usize]], mirrors: &[(usize, usize)]) -> Mapping {
	let mut m = Mapping::new();
	for r in maps {
		m.append_map(StepMap::new(r), None);
	}
	for &(a, b) in mirrors {
		m.set_mirror(a, b);
	}
	m
}

fn test_mapping(mapping: &Mapping, cases: &[(usize, usize, i8, bool)]) {
	let inverted = mapping.invert();
	for &(from, to, bias, lossy) in cases {
		assert_eq!(mapping.map(from, bias), to, "map {from}");
		if !lossy {
			assert_eq!(inverted.map(to, bias), from, "inverse map {to}");
		}
	}
}

fn test_del(mapping: &Mapping, pos: usize, side: i8, flags: &str) {
	let r = mapping.map_result(pos, side);
	let mut found = String::new();
	if r.deleted() {
		found.push('d');
	}
	if r.deleted_before() {
		found.push('b');
	}
	if r.deleted_after() {
		found.push('a');
	}
	if r.deleted_across() {
		found.push('x');
	}
	assert_eq!(found, flags, "pos {pos} side {side}");
}

#[test]
fn mapping_single_insertion() {
	test_mapping(&mk(&[&[2, 0, 4]], &[]), &[
		(0, 0, 1, false),
		(2, 6, 1, false),
		(2, 2, -1, false),
		(3, 7, 1, false),
	]);
}

#[test]
fn mapping_single_deletion() {
	test_mapping(&mk(&[&[2, 4, 0]], &[]), &[
		(0, 0, 1, false),
		(2, 2, -1, false),
		(3, 2, 1, true),
		(6, 2, 1, false),
		(6, 2, -1, true),
		(7, 3, 1, false),
	]);
}

#[test]
fn mapping_single_replace() {
	test_mapping(&mk(&[&[2, 4, 4]], &[]), &[
		(0, 0, 1, false),
		(2, 2, 1, false),
		(4, 6, 1, true),
		(4, 2, -1, true),
		(6, 6, -1, false),
		(8, 8, 1, false),
	]);
}

#[test]
fn mapping_mirrored_delete_insert() {
	test_mapping(&mk(&[&[2, 4, 0], &[2, 0, 4]], &[(0, 1)]), &[
		(0, 0, 1, false),
		(2, 2, 1, false),
		(4, 4, 1, false),
		(6, 6, 1, false),
		(7, 7, 1, false),
	]);
}

#[test]
fn mapping_mirrored_insert_delete() {
	test_mapping(&mk(&[&[2, 0, 4], &[2, 4, 0]], &[(0, 1)]), &[
		(0, 0, 1, false),
		(2, 2, 1, false),
		(3, 3, 1, false),
	]);
}

#[test]
fn mapping_delete_insert_with_insert_between() {
	test_mapping(&mk(&[&[2, 4, 0], &[1, 0, 1], &[3, 0, 4]], &[(0, 2)]), &[
		(0, 0, 1, false),
		(1, 2, 1, false),
		(4, 5, 1, false),
		(6, 7, 1, false),
		(7, 8, 1, false),
	]);
}

#[test]
fn mapping_deleted_flags_before() {
	test_del(&mk(&[&[0, 2, 0]], &[]), 2, -1, "db");
	test_del(&mk(&[&[0, 2, 0]], &[]), 2, 1, "b");
	test_del(&mk(&[&[0, 2, 2]], &[]), 2, -1, "db");
	test_del(&mk(&[&[0, 1, 0], &[0, 1, 0]], &[]), 2, -1, "db");
	test_del(&mk(&[&[0, 1, 0]], &[]), 2, -1, "");
}

#[test]
fn mapping_deleted_flags_after() {
	test_del(&mk(&[&[2, 2, 0]], &[]), 2, -1, "a");
	test_del(&mk(&[&[2, 2, 0]], &[]), 2, 1, "da");
	test_del(&mk(&[&[2, 2, 2]], &[]), 2, 1, "da");
	test_del(&mk(&[&[2, 1, 0], &[2, 1, 0]], &[]), 2, 1, "da");
	test_del(&mk(&[&[3, 2, 0]], &[]), 2, -1, "");
}

#[test]
fn mapping_deleted_flags_across() {
	test_del(&mk(&[&[0, 4, 0]], &[]), 2, -1, "dbax");
	test_del(&mk(&[&[0, 4, 0]], &[]), 2, 1, "dbax");
	test_del(&mk(&[&[0, 1, 0], &[4, 1, 0], &[0, 3, 0]], &[]), 2, 1, "dbax");
}

#[test]
fn mapping_deleted_flags_around() {
	test_del(&mk(&[&[4, 1, 0], &[0, 1, 0]], &[]), 2, -1, "");
	test_del(&mk(&[&[2, 1, 0], &[0, 2, 0]], &[]), 2, -1, "dba");
	test_del(&mk(&[&[2, 1, 0], &[0, 1, 0]], &[]), 2, -1, "a");
	test_del(&mk(&[&[3, 1, 0], &[0, 2, 0]], &[]), 2, -1, "db");
}

// ---- test-step.ts ----

fn mk_step(from: usize, to: usize, val: Option<&str>) -> Step {
	match val {
		Some("+em") => Step::AddMark { from, to, mark: plain(MarkType::Em) },
		Some("-em") => Step::RemoveMark { from, to, mark: plain(MarkType::Em) },
		Some(text) => Step::replace(
			from,
			to,
			Slice::new(Fragment::from_node(Node::text_node(text, MarkSet::none())), 0, 0),
		),
		None => Step::replace(from, to, Slice::empty()),
	}
}

type StepArgs = (usize, usize, Option<&'static str>);

fn merge_yes(s1: StepArgs, s2: StepArgs) {
	let d = doc_![p!["foobar"]];
	let (a, b) = (mk_step(s1.0, s1.1, s1.2), mk_step(s2.0, s2.1, s2.2));
	let merged = a.merge(&b).expect("merges");
	let expected = b.apply(&a.apply(d.node()).unwrap()).unwrap();
	assert_eq!(merged.apply(d.node()).unwrap(), expected);
}

fn merge_no(s1: StepArgs, s2: StepArgs) {
	let (a, b) = (mk_step(s1.0, s1.1, s1.2), mk_step(s2.0, s2.1, s2.2));
	assert!(a.merge(&b).is_none());
}

#[test]
fn step_merge() {
	merge_yes((2, 2, Some("a")), (3, 3, Some("b")));
	merge_yes((2, 2, Some("a")), (2, 2, Some("b")));
	merge_no((2, 2, Some("a")), (4, 4, Some("b")));
	merge_no((3, 3, Some("a")), (2, 2, Some("b")));
	merge_yes((3, 4, None), (2, 3, None));
	merge_yes((2, 3, None), (2, 3, None));
	merge_no((1, 2, None), (2, 3, None));
	merge_yes((2, 3, None), (2, 2, Some("x")));
	merge_yes((2, 2, Some("quux")), (6, 6, Some("baz")));
	merge_yes((2, 2, Some("quux")), (2, 2, Some("baz")));
	merge_yes((2, 5, None), (2, 4, None));
	merge_yes((4, 6, None), (2, 4, None));
	merge_yes((3, 4, Some("x")), (4, 5, Some("y")));
	merge_yes((1, 2, Some("+em")), (2, 4, Some("+em")));
	merge_yes((1, 3, Some("+em")), (2, 4, Some("+em")));
	merge_no((1, 2, Some("+em")), (3, 4, Some("+em")));
	merge_yes((1, 2, Some("-em")), (2, 4, Some("-em")));
	merge_yes((1, 3, Some("-em")), (2, 4, Some("-em")));
	merge_no((1, 2, Some("-em")), (3, 4, Some("-em")));
}

#[test]
fn step_structure_guard() {
	let d = doc_![p!["ab"], p!["cd"]];
	let step = Step::Replace(ReplaceStep {
		from:      2,
		to:        6,
		slice:     Slice::empty(),
		structure: true,
	});
	assert!(step.apply(d.node()).is_err());
	let step = Step::Replace(ReplaceStep {
		from:      3,
		to:        5,
		slice:     Slice::empty(),
		structure: true,
	});
	assert!(step.apply(d.node()).is_ok());
}

// ---- test-replace_step.ts ----

#[test]
fn replace_around_map_keeps_wrap_on_insertion() {
	let d = doc_![p!["a"]];
	let mut ta = tr(&d);
	let range = d
		.node()
		.resolve(1)
		.block_range(&d.node().resolve(1), None)
		.unwrap();
	ta.wrap(&range, &[(NodeType::Blockquote, None)]).unwrap();
	let mut tb = tr(&d);
	tb.insert(0, frag(&[&p!["b"]])).unwrap();
	let mut result = Transform::new(tb.doc().clone());
	result
		.step(ta.steps()[0].map(tb.mapping()).unwrap())
		.unwrap();
	assert_eq!(result.doc(), doc_![p!["b"], blockquote![p!["a"]]].node());
}

#[test]
fn replace_around_map_keeps_insert_at_unwrap_start() {
	let d = doc_![blockquote![p!["a"]]];
	let mut ta = tr(&d);
	let range = d
		.node()
		.resolve(2)
		.block_range(&d.node().resolve(2), None)
		.unwrap();
	ta.lift(&range, 0).unwrap();
	let mut tb = tr(&d);
	tb.insert(2, Fragment::from_node(Node::text_node("x", MarkSet::none())))
		.unwrap();
	let mut result = Transform::new(tb.doc().clone());
	result
		.step(ta.steps()[0].map(tb.mapping()).unwrap())
		.unwrap();
	assert_eq!(result.doc(), doc_![p!["xa"]].node());
}

// ---- test-structure.ts (adapted: the custom section/figure schema
// becomes paragraphs, quotes and lists) ----

#[test]
fn can_split_cases() {
	let d = doc_![h1!["Head"], p!["Intro"], blockquote![p!["one"], p!["two"]], ul![li![p!["item"]]]];
	let doc = d.node();
	let para_after: &[Option<(NodeType, Option<Attrs>)>] = &[Some((NodeType::Paragraph, None))];
	assert!(!can_split(doc, 0, 1, None), "can't at start");
	assert!(can_split(doc, 3, 1, None), "in heading");
	assert!(can_split(doc, 3, 1, Some(para_after)), "heading into a paragraph");
	assert!(!can_split(doc, 6, 1, None), "can't on top level");
	assert!(can_split(doc, 9, 1, None), "in a paragraph");
	assert!(can_split(doc, 16, 1, None), "in a quote's paragraph");
	assert!(can_split(doc, 16, 2, None), "also splitting the quote");
	assert!(can_split(doc, 29, 2, None), "splitting a list item");
	assert!(can_split(doc, 29, 3, None), "splitting the list too");
	assert!(!can_split(doc, doc.content().size(), 1, None), "can't at the end");
	// A list item must start with a paragraph.
	let code_after: &[Option<(NodeType, Option<Attrs>)>] =
		&[Some((NodeType::CodeBlock, None)), None];
	assert!(!can_split(doc, 29, 2, Some(code_after)));
}

#[test]
fn lift_target_cases() {
	let d = doc_![h1!["Head"], blockquote![p!["one"]], ul![li![p!["item"]]]];
	let doc = d.node();
	let range = |pos: usize| doc.resolve(pos).block_range(&doc.resolve(pos), None);
	assert!(range(0).and_then(|r| lift_target(&r)).is_none(), "start of the doc");
	assert!(range(3).and_then(|r| lift_target(&r)).is_none(), "in the heading");
	assert_eq!(range(9).and_then(|r| lift_target(&r)), Some(0), "from a quote");
	assert_eq!(range(18).and_then(|r| lift_target(&r)), Some(0), "from a list");
}

#[test]
fn find_wrapping_cases() {
	let d = doc_![p!["one"], ul![li![p!["item"]]]];
	let doc = d.node();
	let range = |a: usize, b: usize| doc.resolve(a).block_range(&doc.resolve(b), None).unwrap();
	assert!(find_wrapping(&range(0, 15), NodeType::Blockquote, None, None).is_some());
	assert!(find_wrapping(&range(2, 2), NodeType::Blockquote, None, None).is_some());
	let list = find_wrapping(&range(2, 2), NodeType::OrderedList, None, None).unwrap();
	assert_eq!(list.iter().map(|w| w.0).collect::<Vec<_>>(), [
		NodeType::OrderedList,
		NodeType::ListItem
	]);
	// A list item's paragraph cannot become a list item's sibling content.
	assert!(find_wrapping(&range(9, 9), NodeType::ListItem, None, None).is_none());
	// Nothing wraps a paragraph into a code block.
	assert!(find_wrapping(&range(2, 2), NodeType::CodeBlock, None, None).is_none());
}

// ---- test-trans.ts ----

fn add(d: Built, mark: crate::edit::model::Mark, expect: Built) {
	let mut t = tr(&d);
	t.add_mark(d.tag("a"), d.tag("b"), mark).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn add_mark() {
	add(doc_![p!["hello <a>there<b>!"]], plain(MarkType::Strong), doc_![p![
		"hello ",
		strong!["there"],
		"!"
	]]);
	add(doc_![p!["hello ", strong!["<a>there"], "!<b>"]], plain(MarkType::Strong), doc_![p![
		"hello ",
		strong!["there!"]
	]]);
	add(doc_![p!["one <a>two ", em!["three<b> four"]]], plain(MarkType::Strong), doc_![p![
		"one ",
		strong!["two ", em!["three"]],
		em![" four"]
	]]);
	add(doc_![p!["this is a ", a!("foo"; "<a>link<b>")]], link("bar"), doc_![p![
		"this is a ",
		a!("bar"; "link")
	]]);
	add(
		doc_![p!["before"], blockquote![p!["the variable is called <a>i<b>"]], p!["after"]],
		plain(MarkType::Code),
		doc_![p!["before"], blockquote![p!["the variable is called ", code!["i"]]], p!["after"]],
	);
	add(
		doc_![p!["hi <a>this"], blockquote![p!["is"]], p!["a docu<b>ment"], p!["!"]],
		plain(MarkType::Em),
		doc_![p!["hi ", em!["this"]], blockquote![p![em!["is"]]], p![em!["a docu"], "ment"], p!["!"]],
	);
}

#[test]
fn add_mark_skips_code_blocks() {
	let d = doc_![p!["<a>one"], pre!["two<b>"]];
	let mut t = tr(&d);
	t.add_mark(d.tag("a"), d.tag("b"), plain(MarkType::Em))
		.unwrap();
	assert_eq!(t.doc(), doc_![p![em!["one"]], pre!["two"]].node());
}

fn rem(d: Built, mark: MarkRemoval, expect: Built) {
	let mut t = tr(&d);
	t.remove_mark(d.tag("a"), d.tag("b"), mark).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn remove_mark() {
	let em_m = || MarkRemoval::Mark(plain(MarkType::Em));
	rem(doc_![p![em!["hello <a>world<b>!"]]], em_m(), doc_![p![em!["hello "], "world", em!["!"]]]);
	rem(doc_![p![em!["hello"], " <a>world<b>!"]], em_m(), doc_![p![em!["hello"], " <a>world<b>!"]]);
	rem(
		doc_![p![em!["one ", strong!["<a>two<b>"], " three"]]],
		MarkRemoval::Mark(plain(MarkType::Strong)),
		doc_![p![em!["one two three"]]],
	);
	rem(doc_![p!["<a>hello ", a!("foo"; "link<b>")]], MarkRemoval::Mark(link("foo")), doc_![p![
		"hello link"
	]]);
	rem(doc_![p!["<a>hello ", a!("foo"; "link<b>")]], MarkRemoval::Mark(link("bar")), doc_![p![
		"hello ",
		a!("foo"; "link")
	]]);
	rem(
		doc_![
			blockquote![p![em!["much <a>em"]], p![em!["here too"]]],
			p!["between", em!["..."]],
			p![em!["end<b>"]]
		],
		em_m(),
		doc_![blockquote![p![em!["much "], "em"], p!["here too"]], p!["between..."], p!["end"]],
	);
	rem(
		doc_![p!["<a>hello, ", em!["this is ", strong!["much"], " ", a!("foo"; "markup<b>")]]],
		MarkRemoval::All,
		doc_![p!["<a>hello, this is much markup"]],
	);
	rem(
		doc_![p!["<a>x ", a!("foo"; "y"), " ", a!("bar"; "z<b>")]],
		MarkRemoval::Type(MarkType::Link),
		doc_![p!["<a>x y z"]],
	);
}

fn ins(d: Built, content: Fragment, expect: Built) {
	let mut t = tr(&d);
	t.insert(d.tag("a"), content).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn insert() {
	ins(doc_![p!["hello<a>there"]], frag(&[&br()]), doc_![p!["hello", br(), "<a>there"]]);
	ins(doc_![p!["one"], "<a>", p!["two<2>"]], Fragment::from_node(para()), doc_![
		p!["one"],
		p![],
		"<a>",
		p!["two<2>"]
	]);
	ins(doc_![p!["one"], "<a>", p!["two<2>"]], frag(&[&p!["hi"], &hr()]), doc_![
		p!["one"],
		p!["hi"],
		hr(),
		"<a>",
		p!["two<2>"]
	]);
	ins(
		doc_![blockquote![p!["he<before>y"], "<a>"], p!["after<after>"]],
		Fragment::from_node(para()),
		doc_![blockquote![p!["he<before>y"], p![]], p!["after<after>"]],
	);
	ins(
		doc_![blockquote!["<a>", p!["he<1>y"]], p!["after<2>"]],
		Fragment::from_node(para()),
		doc_![blockquote![p![], "<a>", p!["he<1>y"]], p!["after<2>"]],
	);
	// The first list type in the schema is the bullet list (PM's test
	// schema lists the ordered one first).
	let item = NodeType::ListItem
		.create_and_fill(None, Fragment::empty(), MarkSet::none())
		.unwrap();
	ins(doc_![p!["foo<a>bar"]], Fragment::from_node(item), doc_![p!["foo"], ul![li![p![]]], p![
		"bar"
	]]);
}

fn del(d: Built, expect: Built) {
	let mut t = tr(&d);
	t.delete(d.tag("a"), d.tag("b")).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn delete() {
	del(doc_![p!["<1>one"], "<a>", p!["tw<2>o"], "<b>", p!["<3>three"]], doc_![
		p!["<1>one"],
		"<a><2>",
		p!["<3>three"]
	]);
	del(doc_![blockquote!["<a>", p!["hi"], "<b>"], p!["x"]], doc_![blockquote![p![]], p!["x"]]);
	del(doc_![blockquote![p!["a"], "<a>", p!["b"], "<b>"], p!["c<1>"]], doc_![
		blockquote![p!["a"]],
		p!["c<1>"]
	]);
	del(doc_![pre!["fo<a>o"], p!["b<b>ar", img()]], doc_![pre!["fo"], p!["ar", img()]]);
	del(doc_![pre!["fo<a>o"], p![em!["b<b>ar"]]], doc_![pre!["fo"], p![em!["ar"]]]);
}

fn join(d: Built, expect: Built) {
	let mut t = tr(&d);
	t.join(d.tag("a"), 1).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn join_blocks() {
	join(
		doc_![blockquote![p!["<before>a"]], "<a>", blockquote![p!["b"]], p!["after<after>"]],
		doc_![blockquote![p!["<before>a"], "<a>", p!["b"]], p!["after<after>"]],
	);
	join(doc_![h1!["foo"], "<a>", p!["bar"]], doc_![h1!["foobar"]]);
	join(
		doc_![blockquote![blockquote![p!["a"], p!["b<before>"]], "<a>", blockquote![p!["c"], p![
			"d<after>"
		]]]],
		doc_![blockquote![blockquote![p!["a"], p!["b<before>"], "<a>", p!["c"], p!["d<after>"]]]],
	);
	join(doc_![ol![li![p!["one"]], li![p!["two"]]], "<a>", ol![li![p!["three"]]]], doc_![ol![
		li![p!["one"]],
		li![p!["two"]],
		"<a>",
		li![p!["three"]]
	]]);
	join(doc_![ol![li![p!["one"]], li![p!["two"]], "<a>", li![p!["three"]]]], doc_![ol![
		li![p!["one"]],
		li![p!["two"], "<a>", p!["three"]]
	]]);
	join(doc_![p!["foo"], "<a>", p!["bar"]], doc_![p!["foo<a>bar"]]);
}

#[test]
fn join_clears_incompatible_content() {
	// Joining a paragraph into a code block drops its marks and inline
	// nodes.
	let d = doc_![pre!["one"], "<a>", p![em!["two"], img()]];
	let mut t = tr(&d);
	t.join(d.tag("a"), 1).unwrap();
	assert_eq!(t.doc(), doc_![pre!["onetwo"]].node());
}

fn split(d: Built, expect: Option<Built>, depth: usize, types_after: Option<&[Option<TypeAttrs>]>) {
	let mut t = tr(&d);
	let result = t.split(d.tag("a"), depth, types_after).map(|_| ());
	match expect {
		Some(expect) => {
			result.unwrap();
			check(&t, &d, &expect);
		},
		None => assert!(result.is_err()),
	}
}

#[test]
fn split_nodes() {
	split(doc_![p!["foo<a>bar"]], Some(doc_![p!["foo"], p!["<a>bar"]]), 1, None);
	split(
		doc_![p!["<1>a"], p!["<2>foo<a>bar<3>"], p!["<4>b"]],
		Some(doc_![p!["<1>a"], p!["<2>foo"], p!["<a>bar<3>"], p!["<4>b"]]),
		1,
		None,
	);
	split(
		doc_![blockquote![blockquote![p!["foo<a>bar"]]], p!["after<1>"]],
		Some(doc_![blockquote![blockquote![p!["foo"]], blockquote![p!["<a>bar"]]], p!["after<1>"]]),
		2,
		None,
	);
	split(
		doc_![blockquote![blockquote![p!["foo<a>bar"]]], p!["after<1>"]],
		Some(doc_![blockquote![blockquote![p!["foo"]]], blockquote![blockquote![p!["<a>bar"]]], p![
			"after<1>"
		]]),
		3,
		None,
	);
	split(doc_![blockquote![p!["hi<a>"]]], Some(doc_![blockquote![p!["hi"], p!["<a>"]]]), 1, None);
	split(doc_![blockquote![p!["<a>hi"]]], Some(doc_![blockquote![p![], p!["<a>hi"]]]), 1, None);
	split(
		doc_![ol![li![p!["one<1>"]], li![p!["two<a>three"]], li![p!["four<2>"]]]],
		Some(doc_![ol![li![p!["one<1>"]], li![p!["two"], p!["<a>three"]], li![p!["four<2>"]]]]),
		1,
		None,
	);
	split(
		doc_![ol![li![p!["one<1>"]], li![p!["two<a>three"]], li![p!["four<2>"]]]],
		Some(doc_![ol![li![p!["one<1>"]], li![p!["two"]], li![p!["<a>three"]], li![p!["four<2>"]]]]),
		2,
		None,
	);
	split(
		doc_![h1!["hell<a>o!"]],
		Some(doc_![h1!["hell"], p!["<a>o!"]]),
		1,
		Some(&[Some((NodeType::Paragraph, None))]),
	);
	split(doc_![blockquote!["<a>", p!["x"]]], None, 1, None);
	split(doc_![blockquote![p!["x"], "<a>"]], None, 1, None);
}

fn lift(d: Built, expect: Built) {
	let doc = d.node();
	let range = doc
		.resolve(d.tag("a"))
		.block_range(&doc.resolve(b_or_a(&d)), None)
		.unwrap();
	let mut t = tr(&d);
	t.lift(&range, lift_target(&range).unwrap()).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn lift_blocks() {
	lift(doc_![blockquote![p!["<before>one"], p!["<a>two"], p!["<after>three"]]], doc_![
		blockquote![p!["<before>one"]],
		p!["<a>two"],
		blockquote![p!["<after>three"]]
	]);
	lift(doc_![blockquote![p!["<a>two"], p!["<after>three"]]], doc_![p!["<a>two"], blockquote![
		p!["<after>three"]
	]]);
	lift(doc_![blockquote![p!["<before>one"], p!["<a>two"]]], doc_![
		blockquote![p!["<before>one"]],
		p!["<a>two"]
	]);
	lift(doc_![blockquote![p!["<a>t<in>wo"]]], doc_![p!["<a>t<in>wo"]]);
	lift(doc_![blockquote![blockquote![p!["on<a>e"], p!["tw<b>o"]], p!["three"]]], doc_![
		blockquote![p!["on<a>e"], p!["tw<b>o"], p!["three"]]
	]);
	lift(doc_![p!["start"], blockquote![blockquote![p!["a"], p!["<a>b"]], p!["<b>c"]]], doc_![
		p!["start"],
		blockquote![p!["a"], p!["<a>b"]],
		p!["<b>c"]
	]);
	lift(
		doc_![blockquote![blockquote![
			p!["<1>one"],
			p!["<a>two"],
			p!["<3>three"],
			p!["<b>four"],
			p!["<5>five"]
		]]],
		doc_![blockquote![
			blockquote![p!["<1>one"]],
			p!["<a>two"],
			p!["<3>three"],
			p!["<b>four"],
			blockquote![p!["<5>five"]]
		]],
	);
	lift(doc_![ul![li![p!["one"]], li![p!["two<a>"]], li![p!["three"]]]], doc_![
		ul![li![p!["one"]]],
		p!["two<a>"],
		ul![li![p!["three"]]]
	]);
	lift(doc_![ul![li![p!["a"]], li![p!["b<a>"]], "<1>"]], doc_![
		ul![li![p!["a"]]],
		p!["b<a>"],
		"<1>"
	]);
}

fn wrap(d: Built, expect: Built, kind: NodeType) {
	let doc = d.node();
	let range = doc
		.resolve(d.tag("a"))
		.block_range(&doc.resolve(b_or_a(&d)), None)
		.unwrap();
	let wrappers = find_wrapping(&range, kind, None, None).unwrap();
	let mut t = tr(&d);
	t.wrap(&range, &wrappers).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn wrap_blocks() {
	wrap(
		doc_![p!["one"], p!["<a>two"], p!["three"]],
		doc_![p!["one"], blockquote![p!["<a>two"]], p!["three"]],
		NodeType::Blockquote,
	);
	wrap(
		doc_![p!["one<1>"], p!["<a>two"], p!["<b>three"], p!["four<4>"]],
		doc_![p!["one<1>"], blockquote![p!["<a>two"], p!["three"]], p!["four<4>"]],
		NodeType::Blockquote,
	);
	wrap(
		doc_![p!["<a>one"], p!["<b>two"]],
		doc_![ol![li![p!["<a>one"], p!["<b>two"]]]],
		NodeType::OrderedList,
	);
	wrap(
		doc_![ol![li![p!["<1>one"]], li![p!["..."], p!["<a>two"], p!["<b>three"]], li![p![
			"<4>four"
		]]]],
		doc_![ol![li![p!["<1>one"]], li![p!["..."], ol![li![p!["<a>two"], p!["<b>three"]]]], li![
			p!["<4>four"]
		]]],
		NodeType::OrderedList,
	);
	wrap(
		doc_![blockquote![p!["<1>one"], p!["two<a>"]], p!["three<b>"]],
		doc_![blockquote![blockquote![p!["<1>one"], p!["two<a>"]], p!["three<b>"]]],
		NodeType::Blockquote,
	);
}

fn block_type(d: Built, expect: Built, kind: NodeType, attrs: Option<Attrs>) {
	let mut t = tr(&d);
	t.set_block_type(d.tag("a"), b_or_a(&d), kind, attrs)
		.unwrap();
	check(&t, &d, &expect);
}

#[test]
fn set_block_type() {
	block_type(doc_![p!["am<a> i"]], doc_![h2!["am i"]], NodeType::Heading, Some(heading(2)));
	block_type(
		doc_![h1!["<a>hello"], p!["there"], p!["<b>you"], p!["end"]],
		doc_![pre!["hello"], pre!["there"], pre!["you"], p!["end"]],
		NodeType::CodeBlock,
		None,
	);
	block_type(
		doc_![blockquote![p!["one<a>"], p!["two<b>"]]],
		doc_![blockquote![h1!["one<a>"], h1!["two<b>"]]],
		NodeType::Heading,
		Some(heading(1)),
	);
	block_type(
		doc_![p!["hello<a> ", em!["world"]]],
		doc_![pre!["hello world"]],
		NodeType::CodeBlock,
		None,
	);
	block_type(
		doc_![p!["<a>one", img(), "two", img(), "three"]],
		doc_![pre!["onetwothree"]],
		NodeType::CodeBlock,
		None,
	);
	block_type(
		doc_![pre!["<a>one\ntwo\nthree"]],
		doc_![p!["one two three"]],
		NodeType::Paragraph,
		None,
	);
	block_type(
		doc_![p!["hello<a> ", em!["world"]]],
		doc_![h1!["hello<a> ", em!["world"]]],
		NodeType::Heading,
		Some(heading(1)),
	);
	block_type(
		doc_![p!["<a>hello", img()], p!["okay"], ul![li![p!["foo<b>"]]]],
		doc_![pre!["<a>hello"], pre!["okay"], ul![li![p!["foo<b>"]]]],
		NodeType::CodeBlock,
		None,
	);
}

#[test]
fn set_block_type_after_another_step() {
	let d = doc_![p!["f<x>oob<y>ar"], p!["baz<a>"]];
	let mut t = tr(&d);
	t.delete(d.tag("x"), d.tag("y")).unwrap();
	let pos = t.mapping().map(d.tag("a"), 1);
	t.set_block_type(pos, pos, NodeType::Heading, Some(heading(1)))
		.unwrap();
	check(&t, &d, &doc_![p!["f<x><y>ar"], h1!["baz<a>"]]);
}

#[test]
fn set_block_type_from_previous_attrs() {
	let d = doc_!["<a>", h1!["a"], p!["b"], "<b>"];
	let mut t = tr(&d);
	t.set_block_type_with(d.tag("a"), d.tag("b"), NodeType::Heading, &|node| {
		Some(heading(node.attrs().level().unwrap_or(0) + 1))
	})
	.unwrap();
	check(&t, &d, &doc_![h2!["a"], h1!["b"]]);
}

#[test]
fn set_node_markup() {
	let d = doc_!["<a>", p!["foo"]];
	let mut t = tr(&d);
	t.set_node_markup(d.tag("a"), Some(NodeType::Heading), Some(heading(1)), None)
		.unwrap();
	check(&t, &d, &doc_![h1!["foo"]]);

	let d = doc_![p!["foo<a>", img(), "bar"]];
	let mut t = tr(&d);
	let attrs = img_of("bar", "y").node().attrs().clone();
	t.set_node_markup(d.tag("a"), Some(NodeType::Image), Some(attrs), None)
		.unwrap();
	check(&t, &d, &doc_![p!["foo", img_of("bar", "y"), "bar"]]);
}

/// Replaces `<a>..<b>` (or at `<a>`) with `slice`.
fn repl_slice(d: Built, slice: &Slice, expect: Built) {
	let mut t = tr(&d);
	t.replace(d.tag("a"), b_or_a(&d), slice).unwrap();
	check(&t, &d, &expect);
}

/// Replaces with `<a>..<b>` of `source` (`None`: deletes).
fn repl(d: Built, source: Option<Built>, expect: Built) {
	let slice = source.map_or_else(Slice::empty, |s| s.node().slice(s.tag("a"), s.tag("b"), false));
	repl_slice(d, &slice, expect);
}

#[test]
fn replace_deleting() {
	repl(doc_![p!["hell<a>o y<b>ou"]], None, doc_![p!["hell<a><b>ou"]]);
	repl(doc_![p!["hell<a>o"], p!["y<b>ou"]], None, doc_![p!["hell<a><b>ou"]]);
	repl(doc_![blockquote![p!["ab<a>c"]], "<b>", p!["def"]], None, doc_![
		blockquote![p!["ab<a>"]],
		"<b>",
		p!["def"]
	]);
	repl(doc_![p!["abc"], "<a>", blockquote![p!["d<b>ef"]]], None, doc_![
		p!["abc"],
		"<a>",
		blockquote![p!["<b>ef"]]
	]);
	repl(doc_![p!["a<a>"], p!["b"], p!["<b>c"]], None, doc_![p!["a<a><b>c"]]);
	repl(doc_![h1!["wo<a>ah"], blockquote![p!["ah<b>ha"]]], None, doc_![h1!["wo<a><b>ha"]]);
	repl(doc_![blockquote![p!["foo<a>bar"]], p!["middle"], h1!["quux<b>baz"]], None, doc_![
		blockquote![p!["foo<a><b>baz"]]
	]);
	repl(
		doc_![blockquote![ul![li![p!["a"]], li![p!["b<a>"]], li![p!["c"]], li![p!["<b>d"]], li![
			p!["e"]
		]]]],
		None,
		doc_![blockquote![ul![li![p!["a"]], li![p!["b<a><b>d"]], li![p!["e"]]]]],
	);
	repl(doc_![h1!["hell<a>o"], p!["by<b>e"]], None, doc_![h1!["helle"]]);
	repl(doc_!["<a>", h1!["hi"], p!["you"], "<b>"], None, doc_![p![]]);
}

#[test]
fn replace_inserting() {
	repl(doc_![p!["hell<a>o y<b>ou"]], Some(doc_![p!["<a>i k<b>"]]), doc_![p!["hell<a>i k<b>ou"]]);
	repl(doc_![p!["hell<a><b>o"]], Some(doc_![p!["<a>i k<b>"]]), doc_![p!["helli k<a><b>o"]]);
	repl(doc_![p!["hello<a>you"]], Some(doc_!["<a>", p!["there"], "<b>"]), doc_![
		p!["hello"],
		p!["there"],
		p!["<a>you"]
	]);
	repl(doc_![h1!["he<a>llo"], p!["arg<b>!"]], Some(doc_![p!["1<a>2<b>3"]]), doc_![h1!["he2!"]]);
	repl(
		doc_![ol![li![p!["one<a>"]], li![p!["three"]]]],
		Some(doc_![ol![li![p!["<a>half"]], li![p!["two"]], "<b>"]]),
		doc_![ol![li![p!["onehalf"]], li![p!["two"]], li![p!["three"]]]],
	);
	repl(doc_![p!["he<before>llo<a> w<after>orld"]], Some(doc_![p!["<a> big<b>"]]), doc_![p![
		"he<before>llo big w<after>orld"
	]]);
	repl(doc_![p!["one<a>two"]], Some(doc_![p!["a<a>"], p!["hello"], p!["<b>b"]]), doc_![
		p!["one"],
		p!["hello"],
		p!["<a>two"]
	]);
	repl(
		doc_![p!["one<a>"], p!["t<inside>wo"], p!["<b>three<end>"]],
		Some(doc_![p!["a<a>"], p!["TWO"], p!["<b>b"]]),
		doc_![p!["one<a>"], p!["TWO"], p!["<inside>three<end>"]],
	);
	repl(
		doc_![p!["foo ", em!["bar<a>baz"], "<b> quux"]],
		Some(doc_![p!["foo ", em!["xy<a>zzy"], " foo<b>"]]),
		doc_![p!["foo ", em!["barzzy"], " foo quux"]],
	);
	repl(doc_![p!["foo<a>b<inside>b<b>bar"]], Some(doc_![p!["<a>", br(), "<b>"]]), doc_![p![
		"foo",
		br(),
		"<inside>bar"
	]]);
	// The list is restored by wrapping, which picks the schema's first list
	// type (bullet here; PM's test schema lists the ordered one first).
	repl(
		doc_![h1!["hell<a>o"], "<b>"],
		Some(doc_![ol![li![p!["on<a>e"]], li![p!["tw<b>o"]]]]),
		doc_![h1!["helle"], ul![li![p!["tw"]]]],
	);
	repl(
		doc_![h1!["hell<a>o"], p!["yo<b>u"]],
		Some(doc_![ol![li![p!["on<a>e"]], li![p!["tw<b>o"]]]]),
		doc_![h1!["helle"], ul![li![p!["twu"]]]],
	);
	repl(doc_![p!["a"], p!["<a>"], p!["b"]], Some(doc_![p!["x<a>y<b>z"]]), doc_![
		p!["a"],
		p!["y<a>"],
		p!["b"]
	]);
	repl(
		doc_![p!["one<a>"], p!["two"], p!["three"]],
		Some(doc_![p!["outside<a>"], blockquote![p!["inside<b>"]]]),
		doc_![p!["one"], blockquote![p!["inside"]], p!["two"], p!["three"]],
	);
	repl(
		doc_![blockquote![p!["b<a>c"], p!["d<b>e"], p!["f"]]],
		Some(doc_![blockquote![p!["x<a>y"]], p!["after"], "<b>"]),
		doc_![blockquote![p!["b<a>y"]], p!["after"], blockquote![p!["<b>e"], p!["f"]]],
	);
	repl(
		doc_![blockquote![p!["b<a>c"], p!["d<b>e"], p!["f"]]],
		Some(doc_![blockquote![p!["x<a>y"]], p!["z<b>"]]),
		doc_![blockquote![p!["b<a>y"]], p!["z<b>e"], blockquote![p!["f"]]],
	);
	repl(
		doc_![blockquote![blockquote![p!["one"], p!["tw<a>o"], p!["t<b>hree<3>"], p!["four<4>"]]]],
		Some(doc_![ol![li![p!["hello<a>world"]], li![p!["bye"]]], p!["ne<b>xt"]]),
		doc_![blockquote![blockquote![
			p!["one"],
			p!["tw<a>world"],
			ol![li![p!["bye"]]],
			p!["ne<b>hree<3>"],
			p!["four<4>"]
		]]],
	);
	repl(doc_![p!["x"], "<a>"], Some(doc_!["<a>", ul![li![p!["a"]], li!["<b>", p!["b"]]]]), doc_![
		p!["x"],
		ul![li![p!["a"]], li![p![]]],
		"<a>"
	]);
	repl(doc_![blockquote!["<a>", p!["hi"]], p!["b<b>x"]], Some(doc_![p!["<a>hi<b>"]]), doc_![
		blockquote![p!["hix"]]
	]);
	repl(
		doc_![p!["x<a>hi"], blockquote![p!["yy"], "<b>"], p!["c"]],
		Some(doc_![p!["<a>hi<b>"]]),
		doc_![p!["xhi"], p!["c"]],
	);
	repl(doc_![p!["<a>x"]], Some(doc_![blockquote![p!["hi"], "<a>"], p!["b<b>"]]), doc_![p![], p![
		"bx"
	]]);
	repl(doc_![p!["<a>x"]], Some(doc_![p!["b<a>"], blockquote!["<b>", p!["hi"]]]), doc_![
		p![],
		blockquote![p![]],
		p!["x"]
	]);
	repl(
		doc_![p!["foo"], "<a>", p!["bar<b>"]],
		Some(ol![li![p!["<a>a"]], li![p!["b<b>"]]]),
		// Rewrapped in the schema's first list type, as above.
		doc_![p!["foo"], p!["a"], ul![li![p!["b"]]]],
	);
	repl(
		doc_![ul![li![p!["foo"]], "<a>", li![p!["bar"]]]],
		Some(ul![li![p!["a<a>bc"]], li![p!["de<b>f"]]]),
		doc_![ul![li![p!["foo"]], li![p!["bc"]], li![p!["de"]], li![p!["bar"]]]],
	);
}

#[test]
fn replace_with_given_slices() {
	// Does nothing when given an unfittable slice.
	let d = p!["<a>x"];
	let quote = NodeType::Blockquote.create(None, Fragment::empty(), MarkSet::none());
	let slice = Slice::new(Fragment::from_vec(vec![quote, hr().node().clone()]), 0, 0);
	repl_slice(d, &slice, p!["x"]);

	let slice = doc_![ul![li![p!["ABCD"]], li![p!["EFGH"]]]]
		.node()
		.slice(5, 13, true);
	repl_slice(doc_![ul![li![p!["ab<a>cd"]], li![p!["ef<b>gh"]]]], &slice, doc_![ul![
		li![p!["abCD"]],
		li![p!["EFgh"]]
	]]);

	let slice = doc_![blockquote![blockquote![blockquote![p!["hi"]]]]]
		.node()
		.slice(3, 6, true);
	repl_slice(doc_!["<a>", p![], "<b>"], &slice, doc_![p!["hi"]]);
}

fn repl_range(d: Built, source: Built, expect: Built) {
	let slice = source.node().slice(source.tag("a"), source.tag("b"), true);
	let mut t = tr(&d);
	t.replace_range(d.tag("a"), b_or_a(&d), &slice).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn replace_range() {
	repl_range(doc_![p!["foo<a>b<b>ar"]], p!["<a>xx<b>"], doc_![p!["foo<a>xx<b>ar"]]);
	repl_range(doc_![p!["<a>"]], doc_![h1!["<a>text<b>"]], doc_![h1!["text"]]);
	repl_range(doc_![p!["<a>abc<b>"]], doc_![h1!["<a>text<b>"]], doc_![h1!["text"]]);
	repl_range(doc_![p!["<a>"]], doc_![ul![li![p!["<a>foobar<b>"]]]], doc_![ul![li![p!["foobar"]]]]);
	repl_range(doc_![ul![li![p!["<a>"]], li![p!["b"]]]], doc_![h1!["<a>h<b>"]], doc_![ul![
		li![p!["h<a>"]],
		li![p!["b"]]
	]]);
	repl_range(
		doc_![p!["a"], ul![li![p!["<a>b"]], li![p!["c"], blockquote![p!["d<b>"]]]], p!["e"]],
		doc_![h1!["<a>x<b>"]],
		doc_![p!["a"], h1!["x"], p!["e"]],
	);
	repl_range(doc_![p!["<a>foo"]], doc_![ul![li![p!["<a>one"]], li![p!["two<b>"]]]], doc_![ul![
		li![p!["one"]],
		li![p!["twofoo"]]
	]]);
	repl_range(doc_![blockquote![p!["<a>"]]], doc_![blockquote![p!["<a>one<b>"]]], doc_![
		blockquote![p!["one"]]
	]);
	repl_range(
		doc_![ul![li![p!["list1"], blockquote![p!["<a>"]]]]],
		doc_![blockquote![p!["<a>one<b>"]]],
		doc_![ul![li![p!["list1"], blockquote![p!["one"]]]]],
	);
	repl_range(
		doc_![ul![li![p!["list1"], ul![li![p!["list2"], blockquote![p!["<a>"]]]]]]],
		doc_![blockquote![p!["<a>one<b>"]]],
		doc_![ul![li![p!["list1"], ul![li![p!["list2"], blockquote![p!["one"]]]]]]],
	);
	repl_range(doc_!["<a>", p!["abc"], "<b>"], doc_![ul![li!["<a>"]], p!["def"], "<b>"], doc_![
		ul![li![p![]]],
		p!["def"]
	]);
}

fn repl_with(d: Built, node: &Built, expect: Built) {
	let mut t = tr(&d);
	t.replace_range_with(d.tag("a"), b_or_a(&d), node.node().clone())
		.unwrap();
	check(&t, &d, &expect);
}

#[test]
fn replace_range_with() {
	repl_with(doc_![p!["fo<a>o"]], &img(), doc_![p!["fo", img(), "<a>o"]]);
	repl_with(doc_![p!["<a>fo<b>o"]], &img(), doc_![p!["<a>", img(), "o"]]);
	repl_with(doc_!["<a>", blockquote![p!["a"]], "<b>"], &img(), doc_![p![img()]]);
	repl_with(doc_!["<a>", blockquote![p!["a"]], "<b>"], &hr(), doc_![hr()]);
	repl_with(doc_![p!["foo<a>bar"]], &hr(), doc_![p!["foo"], hr(), p!["bar"]]);
	repl_with(doc_![blockquote![p!["<a>"]]], &hr(), doc_![blockquote![hr()]]);
	repl_with(doc_![h1!["foo<a>"]], &hr(), doc_![h1!["foo"], hr()]);
	repl_with(doc_![p!["a"], blockquote![p!["<a>b"]]], &hr(), doc_![p!["a"], blockquote![
		hr(),
		p!["b"]
	]]);
}

fn del_range(d: Built, expect: Built) {
	let mut t = tr(&d);
	t.delete_range(d.tag("a"), b_or_a(&d)).unwrap();
	check(&t, &d, &expect);
}

#[test]
fn delete_range() {
	del_range(doc_![p!["fo<a>o"], p!["b<b>ar"]], doc_![p!["fo<a><b>ar"]]);
	del_range(doc_![blockquote![ul![li!["<a>", p!["foo"], "<b>"]], p!["x"]]], doc_![blockquote![
		"<a><b>",
		p!["x"]
	]]);
	del_range(doc_![p!["<a>foo<b>"]], doc_![p!["<a><b>"]]);
	del_range(doc_![p!["<a><b>"]], doc_![p!["<a><b>"]]);
	del_range(doc_![ul![li![p!["<a>foo"]], li![p!["bar<b>"]]], p!["hi"]], doc_![p!["hi"]]);
	del_range(doc_![p!["a"], p!["<a>b<b>"]], doc_![p!["a"], p![]]);
	del_range(doc_![p!["a"], blockquote![blockquote![p!["<a>foo"]], p!["bar<b>"]], p!["b"]], doc_![
		p!["a"],
		p!["b"]
	]);
	del_range(doc_![h1!["<a>foo"], p!["bar"], blockquote![p!["baz<b>"]]], doc_![p![]]);
	del_range(doc_![h1!["<a>foo"], p!["bar"], p!["baz<b>"]], doc_![h1![]]);
	del_range(doc_![h1!["<a>foo"], p!["b<b>ar"]], doc_![p!["ar"]]);
	del_range(doc_![p!["one"], h1!["<a>two"], blockquote![p!["three<b>"]], p!["four"]], doc_![
		p!["one"],
		h1![],
		p!["four"]
	]);
	del_range(doc_![ol![li![p!["<a>One"], ol![li![p!["Tw<b>o"]]]]]], doc_![ol![li![p!["o"]]]]);
	del_range(
		doc_![blockquote![ol![li![p!["a"]], li![p!["<a>b"]], li![p!["c"]]]], p!["x"], p!["<b>y"]],
		doc_![blockquote![ol![li![p!["a"]]]], p!["y"]],
	);
}

#[test]
fn node_marks() {
	let check_add = |d: Built, mark, expect: Built| {
		let mut t = tr(&d);
		t.add_node_mark(d.tag("a"), mark).unwrap();
		check(&t, &d, &expect);
	};
	check_add(doc_![p!["<a>", img()]], plain(MarkType::Em), doc_![p!["<a>", em![img()]]]);
	check_add(doc_![p!["<a>", em![img()]]], plain(MarkType::Em), doc_![p!["<a>", em![img()]]]);
	check_add(doc_![p!["<a>", a!("foo"; img())]], link("x"), doc_![p!["<a>", a!("x"; img())]]);

	let check_rm = |d: Built, mark, expect: Built| {
		let mut t = tr(&d);
		t.remove_node_mark(d.tag("a"), mark).unwrap();
		check(&t, &d, &expect);
	};
	check_rm(doc_![p!["<a>", em![img()]]], MarkRemoval::Mark(plain(MarkType::Em)), doc_![p![
		"<a>",
		img()
	]]);
	check_rm(doc_![p!["<a>", img()]], MarkRemoval::Mark(plain(MarkType::Em)), doc_![p![
		"<a>",
		img()
	]]);
	check_rm(
		doc_![p!["<a>", em![a!("foo"; img())]]],
		MarkRemoval::Mark(plain(MarkType::Em)),
		doc_![p!["<a>", a!("foo"; img())]],
	);
	check_rm(doc_![p!["<a>", em![a!("foo"; img())]]], MarkRemoval::All, doc_![p!["<a>", img()]]);
}

#[test]
fn set_node_attrs() {
	let d = doc_!["<a>", h1!["a"]];
	let mut t = tr(&d);
	t.set_node_attrs(d.tag("a"), heading(2)).unwrap();
	check(&t, &d, &doc_!["<a>", h2!["a"]]);
}

fn text(s: &str) -> Fragment {
	Fragment::from_node(Node::text_node(s, MarkSet::none()))
}

#[test]
fn changed_range() {
	let mut t = tr(&doc_![p!["hello"]]);
	assert_eq!(t.changed_range(), None);
	t.add_mark(1, 3, plain(MarkType::Strong)).unwrap();
	assert_eq!(t.changed_range(), None);

	let mut t = tr(&doc_![p!["ab"]]);
	t.insert(3, text("c")).unwrap();
	assert_eq!(t.changed_range(), Some((3, 4)));

	let mut t = tr(&doc_![p!["ab"]]);
	t.insert(3, text("c")).unwrap();
	t.insert(2, text("d")).unwrap();
	t.insert(1, text("e")).unwrap();
	assert_eq!(t.changed_range(), Some((1, 6)));

	let mut t = tr(&doc_![p!["abcde"]]);
	t.insert(6, text("f")).unwrap();
	t.delete(1, 4).unwrap();
	assert_eq!(t.changed_range(), Some((1, 4)));
}

/// Replaces the text between each pair of tags of `d` with `with`.
fn replace_tagged(d: &Built, tags: &[(&str, &str)], with: &str) -> (Transform, usize) {
	let changes: Vec<TextChange> = tags
		.iter()
		.map(|(from, to)| (d.tag(from)..d.tag(to), with.into()))
		.collect();
	let mut t = tr(d);
	let n = t.replace_text(&changes);
	(t, n)
}

#[test]
fn replace_text_changes_every_range_in_one_step() {
	let d =
		doc_![p!["<a>one<b> and <c>one<d>"], p!["kept"], ul![li![p!["x ", strong!["<e>one<f>"]]]]];
	let (t, n) = replace_tagged(&d, &[("a", "b"), ("c", "d"), ("e", "f")], "three");
	assert_eq!(n, 3);
	assert_eq!(t.steps().len(), 1);
	assert_eq!(t.steps()[0].apply(d.node()).as_ref(), Ok(t.doc()));
	assert!(t.doc().child(1).ptr_eq(d.node().child(1)), "the paragraph between is untouched");
	check(&t, &d, &doc_![p!["<a>three<b> and <c>three<d>"], p!["kept"], ul![li![p![
		"x ",
		strong!["<e>three<f>"]
	]]]]);
}

#[test]
fn replace_text_keeps_the_marks_it_replaces_first() {
	// The whole of a link's text, and a range running out of bold text.
	let d = doc_![p![a!["x.md"; "<a>foo<b>"], " ", strong!["b<c>o"], "ld<d>!"]];
	let (t, _) = replace_tagged(&d, &[("a", "b"), ("c", "d")], "bar");
	assert_eq!(t.doc(), doc_![p![a!["x.md"; "bar"], " ", strong!["bbar"], "!"]].node());
	let (t, _) = replace_tagged(&d, &[("a", "b"), ("c", "d")], "");
	assert_eq!(t.doc(), doc_![p![" ", strong!["b"], "!"]].node());
}

#[test]
fn replace_text_leaves_what_is_not_text() {
	let d = doc_![p!["<a>x", img(), "y<b>"], p!["<c>x", br(), "y<d>"], p!["<e>z"], p!["z<f>"]];
	let (t, n) = replace_tagged(&d, &[("a", "b"), ("c", "d"), ("e", "f")], "w");
	assert_eq!(n, 0);
	assert!(!t.doc_changed());
}

#[test]
fn truncate_rolls_back() {
	let d = doc_![p!["abc"]];
	let mut t = tr(&d);
	t.insert(2, text("x")).unwrap();
	let after_one = t.doc().clone();
	t.delete(1, 3).unwrap();
	t.truncate(1);
	assert_eq!(t.steps().len(), 1);
	assert_eq!(t.mapping().maps().len(), 1);
	assert_eq!(t.doc(), &after_one);
	t.truncate(0);
	assert_eq!(t.doc(), d.node());
	assert!(!t.doc_changed());
}

#[test]
fn utf8_text_positions() {
	// Text counts UTF-8 bytes: "é" is two positions.
	let d = doc_![p!["é<a>x<b>"]];
	assert_eq!(d.tag("a"), 3);
	let mut t = tr(&d);
	t.add_mark(d.tag("a"), d.tag("b"), plain(MarkType::Em))
		.unwrap();
	check(&t, &d, &doc_![p!["é", em!["x"]]]);
}

//! Tests of the per-extension commands and block operations (Tiptap's
//! extension tests and the old editor's block ops, on this schema).

use crate::{
	CalloutKind,
	edit::{
		builder::{
			Built, a, blockquote, br, callout, doc_, h, h1, h2, hr, img_of, inline_math, li,
			math_block, p, pre, pre_info, strong, table, td, th, tr, ul,
		},
		commands::{
			Cx,
			blocks::*,
			can,
			core::{self, Content, InsertOptions},
			run,
		},
		model::{Attrs, Image, MarkSet, MarkType, Node, NodeType},
		state::{EditorState, Selection},
	},
};

/// The selection a test document's tags give: `<a>` (to `<b>`) as text in
/// inline content, else the node after `<a>`; the document start without.
fn sel_for(doc: &Built) -> Selection {
	let node = doc.node();
	match doc.try_tag("a") {
		Some(a) if node.resolve(a).parent().inline_content() => {
			Selection::text(a, doc.try_tag("b").unwrap_or(a))
		},
		Some(a) => Selection::node(node, a),
		None => Selection::at_start(node),
	}
}

/// An editor state of `doc` with its tagged selection.
fn state(doc: &Built) -> EditorState {
	EditorState::with_selection(doc.node().clone(), sel_for(doc))
}

/// Runs `cmd` on `state`; with `result`, checks the document and (when
/// `result` has an `<a>` tag) the selection; without, that it does not
/// apply. Also checks the dry run agrees.
fn apply_to(
	st: &EditorState,
	cmd: impl Fn(&mut Cx<'_>) -> bool,
	result: Option<&Built>,
) -> Option<EditorState> {
	let dry = can(st, &cmd);
	let tr = run(st, &cmd, None);
	assert_eq!(dry, tr.is_some(), "the dry run disagrees");
	match result {
		None => {
			assert!(tr.is_none(), "command should not apply, gave {:?}", tr.map(|t| t.doc().clone()));
			None
		},
		Some(want) => {
			let tr = tr.expect("command should apply");
			let after = st.apply(tr);
			assert_eq!(&after.doc, want.node());
			if want.try_tag("a").is_some() {
				assert_eq!(after.selection, sel_for(want), "selection");
			}
			Some(after)
		},
	}
}

/// [`apply_to`] on `doc` with its tagged selection.
fn apply(
	doc: &Built,
	cmd: impl Fn(&mut Cx<'_>) -> bool,
	result: Option<&Built>,
) -> Option<EditorState> {
	apply_to(&state(doc), cmd, result)
}

/// A callout of `kind`'s attributes builder shorthand.
const NOTE: CalloutKind = CalloutKind::Note;
/// Another callout kind.
const TIP: CalloutKind = CalloutKind::Tip;

#[test]
fn set_paragraph_turns_headings_into_paragraphs() {
	apply(&doc_![h1!["fo<a>o"]], set_paragraph, Some(&doc_![p!["fo<a>o"]]));
	apply(&doc_![p!["a<a>"], h2!["b<b>"]], set_paragraph, Some(&doc_![p!["a<a>"], p!["b<b>"]]));
}

#[test]
fn set_heading_sets_levels_one_to_six() {
	apply(&doc_![p!["fo<a>o"]], set_heading(2), Some(&doc_![h2!["fo<a>o"]]));
	apply(&doc_![h1!["fo<a>o"]], set_heading(6), Some(&doc_![h!(6; "fo<a>o")]));
	apply(&doc_![p!["fo<a>o"]], set_heading(7), None);
	apply(&doc_![p!["fo<a>o"]], set_heading(0), None);
}

#[test]
fn toggle_heading_toggles_with_paragraphs() {
	apply(&doc_![p!["fo<a>o"]], toggle_heading(1), Some(&doc_![h1!["fo<a>o"]]));
	apply(&doc_![h1!["fo<a>o"]], toggle_heading(1), Some(&doc_![p!["fo<a>o"]]));
	apply(&doc_![h1!["fo<a>o"]], toggle_heading(2), Some(&doc_![h2!["fo<a>o"]]));
	// A setext heading of the level counts as active.
	let setext = crate::edit::builder::build!(
		NodeType::Heading, Some(Attrs::Heading { level: 2, setext: true }); "a<a>"
	);
	apply(&doc_![setext], toggle_heading(2), Some(&doc_![p!["a<a>"]]));
}

#[test]
fn toggle_blockquote_wraps_and_lifts() {
	apply(&doc_![p!["a<a>b"]], toggle_blockquote, Some(&doc_![blockquote![p!["a<a>b"]]]));
	apply(&doc_![blockquote![p!["a<a>b"]]], toggle_blockquote, Some(&doc_![p!["a<a>b"]]));
	// Tiptap's "button wraps all nodes in one blockquote".
	apply(
		&doc_![p!["<a>a"], p!["b<b>"]],
		toggle_blockquote,
		Some(&doc_![blockquote![p!["<a>a"], p!["b<b>"]]]),
	);
}

#[test]
fn blockquote_backspace_lifts_a_non_first_child() {
	apply(
		&doc_![blockquote![p!["A"], p!["<a>B"]]],
		blockquote_backspace,
		Some(&doc_![blockquote![p!["A"]], p!["<a>B"]]),
	);
}

#[test]
fn blockquote_backspace_splits_the_quote_around_a_middle_child() {
	apply(
		&doc_![blockquote![p!["A"], p!["<a>B"], p!["C"]]],
		blockquote_backspace,
		Some(&doc_![blockquote![p!["A"]], p!["<a>B"], blockquote![p!["C"]]]),
	);
}

#[test]
fn blockquote_backspace_merges_into_the_quote_before() {
	apply(
		&doc_![blockquote![p!["A"]], p!["<a>B"]],
		blockquote_backspace,
		Some(&doc_![blockquote![p!["AB<a>"]]]),
	);
}

#[test]
fn blockquote_backspace_twice_lifts_then_merges() {
	let st = apply(
		&doc_![blockquote![p!["A"], p!["<a>B"]]],
		blockquote_backspace,
		Some(&doc_![blockquote![p!["A"]], p!["<a>B"]]),
	)
	.expect("applied");
	apply_to(&st, blockquote_backspace, Some(&doc_![blockquote![p!["AB<a>"]]]));
}

#[test]
fn blockquote_backspace_leaves_other_cases_alone() {
	// After the merge, Backspace deletes text (not this command's).
	apply(&doc_![blockquote![p!["AB<a>"]]], blockquote_backspace, None);
	apply(&doc_![blockquote![p!["<a>A"]]], blockquote_backspace, None);
	apply(&doc_![p!["A"], p!["<a>B"]], blockquote_backspace, None);
	apply(&doc_![p!["<a>A<b>"], p!["B"]], blockquote_backspace, None);
	// tiptap#7973: a gap cursor at the document's start (depth 0).
	let doc = doc_![math_block("x"), p!["a"]];
	let st = EditorState::with_selection(doc.node().clone(), Selection::gap(0));
	apply_to(&st, blockquote_backspace, None);
}

#[test]
fn blockquote_backspace_handles_callouts() {
	apply(
		&doc_![callout!(NOTE; p!["A"], p!["<a>B"])],
		blockquote_backspace,
		Some(&doc_![callout!(NOTE; p!["A"]), p!["<a>B"]]),
	);
	apply(
		&doc_![callout!(NOTE; p!["A"]), p!["<a>B"]],
		blockquote_backspace,
		Some(&doc_![callout!(NOTE; p!["AB<a>"])]),
	);
}

#[test]
fn set_callout_wraps_or_converts() {
	apply(&doc_![p!["a<a>"]], set_callout(TIP), Some(&doc_![callout!(TIP; p!["a<a>"])]));
	apply(
		&doc_![blockquote![p!["a<a>"], p!["b"]]],
		set_callout(TIP),
		Some(&doc_![callout!(TIP; p!["a<a>"], p!["b"])]),
	);
	apply(
		&doc_![callout!(NOTE; p!["a<a>"])],
		set_callout(TIP),
		Some(&doc_![callout!(TIP; p!["a<a>"])]),
	);
	let same = apply(
		&doc_![callout!(TIP; p!["a<a>"])],
		set_callout(TIP),
		Some(&doc_![callout!(TIP; p!["a<a>"])]),
	);
	assert!(same.is_some());
}

#[test]
fn toggle_callout_unwraps_the_same_kind() {
	apply(&doc_![callout!(NOTE; p!["a<a>"])], toggle_callout(NOTE), Some(&doc_![p!["a<a>"]]));
	apply(
		&doc_![callout!(TIP; p!["a<a>"])],
		toggle_callout(NOTE),
		Some(&doc_![callout!(NOTE; p!["a<a>"])]),
	);
	apply(&doc_![p!["a<a>"]], toggle_callout(NOTE), Some(&doc_![callout!(NOTE; p!["a<a>"])]));
	// Only the selected block leaves; the callout stays around the rest.
	apply(
		&doc_![callout!(NOTE; p!["a"], p!["b<a>"])],
		toggle_callout(NOTE),
		Some(&doc_![callout!(NOTE; p!["a"]), p!["b<a>"]]),
	);
}

#[test]
fn set_and_toggle_code_block() {
	apply(&doc_![p!["a<a>b"]], set_code_block("rust"), Some(&doc_![pre_info!("rust"; "a<a>b")]));
	apply(&doc_![p!["a<a>b"]], toggle_code_block(""), Some(&doc_![pre!["a<a>b"]]));
	apply(&doc_![pre_info!("rust"; "a<a>b")], toggle_code_block(""), Some(&doc_![p!["a<a>b"]]));
	apply(&doc_![pre_info!("rust"; "a<a>b")], toggle_code_block("rust"), Some(&doc_![p!["a<a>b"]]));
	apply(
		&doc_![pre_info!("js"; "a<a>b")],
		toggle_code_block("rust"),
		Some(&doc_![pre_info!("rust"; "a<a>b")]),
	);
}

#[test]
fn code_block_backspace_clears_empty_or_leading_code_blocks() {
	apply(&doc_![p!["x"], pre!["<a>"]], code_block_backspace, Some(&doc_![p!["x"], p!["<a>"]]));
	apply(&doc_![pre!["<a>abc"]], code_block_backspace, Some(&doc_![p!["<a>abc"]]));
	apply(&doc_![p!["x"], pre!["<a>abc"]], code_block_backspace, None);
	apply(&doc_![pre!["a<a>bc"]], code_block_backspace, None);
	apply(&doc_![p!["<a>"]], code_block_backspace, None);
}

#[test]
fn code_block_enter_exits_on_triple_enter() {
	apply(&doc_![pre!["a\n\n<a>"]], code_block_enter, Some(&doc_![pre!["a"], p!["<a>"]]));
	apply(
		&doc_![pre!["a\n\n<a>"], p!["b"]],
		code_block_enter,
		Some(&doc_![pre!["a"], p!["<a>"], p!["b"]]),
	);
	apply(&doc_![pre!["a\n<a>"]], code_block_enter, None);
	apply(&doc_![pre!["a\n\n<a>b"]], code_block_enter, None);
	apply(&doc_![p!["a\n\n<a>"]], code_block_enter, None);
}

#[test]
fn code_block_arrow_down_exits_at_the_end() {
	apply(
		&doc_![pre!["ab<a>"], p!["c"]],
		code_block_arrow_down,
		Some(&doc_![pre!["ab"], p!["<a>c"]]),
	);
	apply(&doc_![pre!["a<a>b"], p!["c"]], code_block_arrow_down, None);
}

// Not Tiptap's `exitOnArrowDown` paragraph: arrow keys never edit.
#[test]
fn code_block_arrow_down_leaves_the_last_code_block_for_a_gap_cursor() {
	let after = apply(&doc_![pre!["ab<a>"]], code_block_arrow_down, Some(&doc_![pre!["ab"]]));
	assert_eq!(after.map(|s| s.selection), Some(Selection::gap(4)));
	let after = apply(
		&doc_![blockquote![pre!["ab<a>"]], p!["c"]],
		code_block_arrow_down,
		Some(&doc_![blockquote![pre!["ab"]], p!["c"]]),
	);
	assert_eq!(after.map(|s| s.selection), Some(Selection::gap(5)));
}

// Not Tiptap's `exitOnArrowUp` paragraph (`code-block.test.ts`): arrow keys
// never edit.
#[test]
fn code_block_arrow_up_leaves_the_first_code_block_for_a_gap_cursor() {
	let after = apply(&doc_![pre!["<a>hello"]], code_block_arrow_up, Some(&doc_![pre!["hello"]]));
	assert_eq!(after.map(|s| s.selection), Some(Selection::gap(0)));
	let after = apply(
		&doc_![pre!["<a>hello"], p!["after"]],
		code_block_arrow_up,
		Some(&doc_![pre!["hello"], p!["after"]]),
	);
	assert_eq!(after.map(|s| s.selection), Some(Selection::gap(0)));
}

#[test]
fn code_block_arrow_up_does_nothing_after_a_node_or_inside() {
	apply(&doc_![p!["before"], pre!["<a>hello"]], code_block_arrow_up, None);
	apply(&doc_![pre!["he<a>llo"]], code_block_arrow_up, None);
}

#[test]
fn code_block_tab_indents_to_the_next_stop() {
	apply(&doc_![pre!["<a>ab"]], code_block_tab, Some(&doc_![pre!["    <a>ab"]]));
	apply(&doc_![pre!["a<a>b"]], code_block_tab, Some(&doc_![pre!["a   <a>b"]]));
	apply(&doc_![pre!["x\n\tab<a>"]], code_block_tab, Some(&doc_![pre!["x\n\tab  <a>"]]));
	apply(&doc_![p!["a<a>b"]], code_block_tab, None);
}

#[test]
fn code_block_tab_indents_touched_lines() {
	apply(
		&doc_![pre!["a<a>a\n\nb<b>b\nc"]],
		code_block_tab,
		Some(&doc_![pre!["    a<a>a\n\n    b<b>b\nc"]]),
	);
	// A selection ending at a line's start leaves that line.
	apply(
		&doc_![pre!["<a>a\nb\n<b>c"]],
		code_block_tab,
		Some(&doc_![pre!["    <a>a\n    b\n<b>c"]]),
	);
}

#[test]
fn code_block_shift_tab_outdents() {
	apply(&doc_![pre!["      a<a>b"]], code_block_shift_tab, Some(&doc_![pre!["  a<a>b"]]));
	apply(&doc_![pre!["\ta<a>b"]], code_block_shift_tab, Some(&doc_![pre!["a<a>b"]]));
	apply(&doc_![pre!["  <a>ab"]], code_block_shift_tab, Some(&doc_![pre!["<a>ab"]]));
	apply(
		&doc_![pre!["  a<a>\n    b<b>\nc"]],
		code_block_shift_tab,
		Some(&doc_![pre!["a<a>\nb<b>\nc"]]),
	);
	// Nothing to remove still keeps the key.
	apply(&doc_![pre!["a<a>b"]], code_block_shift_tab, Some(&doc_![pre!["a<a>b"]]));
	apply(&doc_![p!["  a<a>b"]], code_block_shift_tab, None);
}

// Tiptap's `hard-break.test.ts`.
#[test]
fn set_hard_break_inserts_a_break_and_scrolls() {
	let st = state(&doc_![p!["hello<a>"]]);
	let tr = run(&st, set_hard_break(true), None).expect("applies");
	assert!(tr.scrolled_into_view());
	assert_eq!(tr.doc(), doc_![p!["hello", br()]].node());
}

#[test]
fn set_hard_break_keeps_marks() {
	let st = state(&doc_![p![strong!["ab<a>"]]]);
	let tr = run(&st, set_hard_break(true), None).expect("applies");
	assert!(tr.stored_marks().is_some_and(|m| m.has(MarkType::Strong)));
	let tr = run(&st, set_hard_break(false), None).expect("applies");
	assert!(tr.stored_marks().is_none_or(|m| !m.has(MarkType::Strong)));
}

#[test]
fn set_hard_break_exits_code_and_skips_cells() {
	apply(&doc_![pre!["a<a>"]], set_hard_break(true), Some(&doc_![pre!["a"], p!["<a>"]]));
	apply(&doc_![table![tr![td!["a<a>"]]]], set_hard_break(true), None);
}

// Tiptap's `horizontal-rule.test.ts`: after block leaves.
#[test]
fn set_horizontal_rule_after_a_block_leaf() {
	apply(
		&doc_![math_block("x"), p!["<a>Example Text"]],
		set_horizontal_rule,
		Some(&doc_![math_block("x"), hr(), p!["<a>Example Text"]]),
	);
}

// The HorizontalRule demo's "replaces selection correctly".
#[test]
fn set_horizontal_rule_replaces_a_selection_across_blocks() {
	apply(
		&doc_![p!["Example Text<a>"], p!["<b>Example Text"]],
		set_horizontal_rule,
		Some(&doc_![p!["Example Text"], hr(), p!["<a>Example Text"]]),
	);
}

#[test]
fn set_horizontal_rule_at_the_end_adds_a_paragraph() {
	apply(&doc_![p!["a<a>"]], set_horizontal_rule, Some(&doc_![p!["a"], hr(), p!["<a>"]]));
	apply(&doc_!["<a>", hr()], set_horizontal_rule, Some(&doc_![hr(), hr(), p!["<a>"]]));
}

#[test]
fn set_horizontal_rule_from_a_table_cell_goes_after_the_table() {
	apply(
		&doc_![table![tr![td!["a<a>"]]]],
		set_horizontal_rule,
		Some(&doc_![table![tr![td!["a"]]], hr(), p!["<a>"]]),
	);
}

#[test]
fn set_image_inserts_an_image() {
	let image = Image { src: "a.png".into(), alt: "A".into(), title: None, tag: None };
	apply(&doc_![p!["a<a>b"]], set_image(image), Some(&doc_![p!["a", img_of("a.png", "A"), "b"]]));
}

#[test]
fn an_image_put_elsewhere_leaves_the_selection_on_its_text() {
	let image = || Image { src: "a.png".into(), alt: "A".into(), title: None, tag: None };
	let placed = |doc: &Built, (from, to): (usize, usize), want: &Built| {
		apply(doc, insert_image_at(image(), from, to), Some(want));
	};
	let img = || img_of("a.png", "A");
	// At either edge of a selection made forward or backward, and past it.
	placed(&doc_![p!["1<a>2<b>3"]], (2, 2), &doc_![p!["1", img(), "<a>2<b>3"]]);
	placed(&doc_![p!["1<a>2<b>3"]], (3, 3), &doc_![p!["1<a>2<b>", img(), "3"]]);
	placed(&doc_![p!["1<b>2<a>3"]], (3, 3), &doc_![p!["1<b>2<a>", img(), "3"]]);
	placed(&doc_![p!["1<a>2<b>3"]], (4, 4), &doc_![p!["1<a>2<b>3", img()]]);
	// Over text, with the caret in another paragraph.
	placed(&doc_![p!["123"], p!["4<a>"]], (2, 3), &doc_![p!["1", img(), "3"], p!["4<a>"]]);
	// Over more than what is selected: none of it is left to select.
	placed(&doc_![p!["1<a>2<b>3"]], (1, 4), &doc_![p![img(), "<a>"]]);
}

#[test]
fn insert_math_block_and_inline_math() {
	apply(
		&doc_![p!["a<a>b"]],
		insert_inline_math("x^2"),
		Some(&doc_![p!["a", inline_math("x^2"), "<a>b"]]),
	);
	apply(
		&doc_![p!["ab"], p!["<a>"]],
		insert_math_block("x"),
		Some(&doc_![p!["ab"], "<a>", math_block("x")]),
	);
	let st = state(&doc_![p!["a<a>b"]]);
	let tr = run(&st, insert_math_block("x"), None).expect("applies");
	assert_eq!(tr.doc(), doc_![p!["a"], math_block("x"), p!["b"]].node());
}

#[test]
fn toggle_mark_commands() {
	apply(&doc_![p!["<a>ab<b>"]], toggle_bold, Some(&doc_![p![strong!["<a>ab<b>"]]]));
	apply(&doc_![p![strong!["<a>ab<b>"]]], toggle_bold, Some(&doc_![p!["<a>ab<b>"]]));
	apply(
		&doc_![p!["<a>ab<b>"]],
		toggle_italic,
		Some(&doc_![p![crate::edit::builder::em!["<a>ab<b>"]]]),
	);
	apply(
		&doc_![p!["<a>ab<b>"]],
		toggle_strike,
		Some(&doc_![p![crate::edit::builder::strike!["<a>ab<b>"]]]),
	);
	apply(
		&doc_![p!["<a>ab<b>"]],
		toggle_code,
		Some(&doc_![p![crate::edit::builder::code!["<a>ab<b>"]]]),
	);
	// At a caret, the mark is stored for what is typed next.
	let st = state(&doc_![p!["a<a>b"]]);
	let tr = run(&st, toggle_bold, None).expect("applies");
	assert!(tr.stored_marks().is_some_and(|m| m.has(MarkType::Strong)));
}

// `extension-link`'s `isAllowedUri` tests.
#[test]
fn is_allowed_uri_accepts_safe_uris() {
	for uri in [
		"https://example.com",
		"http://example.com",
		"ftp://example.com",
		"mailto:info@example.com",
		"tel:+1234567890",
		"/relative/path",
		"../parent.html",
		"?query=1",
		"#anchor",
		"",
		"example.com",
		"docs/readme.md",
		"HTTPS://EXAMPLE.COM",
	] {
		assert!(is_allowed_uri(uri), "{uri}");
	}
	for uri in [
		"unknown:test",
		"unknown-protocol://test",
		"unknown-protocol:test",
		"foo-bar-baz://payload",
		"tg-protocol:start",
		"javascript:alert(1)",
		"data:text/html,<script>alert(1)</script>",
		"vbscript:msgbox(1)",
		"java\nscript:alert(1)",
		"custom://thing",
	] {
		assert!(!is_allowed_uri(uri), "{uri}");
	}
}

#[test]
fn set_link_links_the_selection() {
	apply(
		&doc_![p!["<a>ab<b>c"]],
		set_link("https://tiptap.dev", None),
		Some(&doc_![p![a!("https://tiptap.dev"; "<a>ab<b>"), "c"]]),
	);
	apply(&doc_![p!["<a>ab<b>"]], set_link("javascript:alert(1)", None), None);
}

#[test]
fn unset_link_removes_the_whole_link_at_a_caret() {
	apply(&doc_![p![a!("x.md"; "a<a>b"), "c"]], unset_link, Some(&doc_![p!["a<a>bc"]]));
}

#[test]
fn toggle_link_links_and_unlinks() {
	apply(
		&doc_![p!["<a>ab<b>"]],
		toggle_link("#slug", None),
		Some(&doc_![p![a!("#slug"; "<a>ab<b>")]]),
	);
	apply(&doc_![p![a!("#slug"; "a<a>b")]], toggle_link("#slug", None), Some(&doc_![p!["a<a>b"]]));
	apply(&doc_![p!["<a>ab<b>"]], toggle_link("vbscript:x", None), None);
}

/// The cell kinds of `table`'s rows.
fn cell_kinds(table: &Node) -> Vec<Vec<NodeType>> {
	table
		.content()
		.iter()
		.map(|row| row.content().iter().map(Node::kind).collect())
		.collect()
}

// Tiptap's `tableCommands.test.ts` (insertTable).
#[test]
fn insert_table_creates_header_and_body_rows() {
	let st = state(&doc_![p!["<a>"]]);
	let tr = run(&st, insert_table(3, 3, true), None).expect("applies");
	let after = st.apply(tr);
	let table = after.doc.child(0);
	assert_eq!(table.kind(), NodeType::Table);
	assert_eq!(cell_kinds(table), vec![
		vec![NodeType::TableHeader; 3],
		vec![NodeType::TableCell; 3],
		vec![NodeType::TableCell; 3]
	]);
	assert_eq!(table.attrs(), &Attrs::Table(vec![crate::Align::Left; 3].into()));
	// The caret is in the first cell.
	assert_eq!(after.selection, Selection::cursor_at(3));
}

#[test]
fn insert_table_sizes() {
	for (rows, cols, header, want) in [
		(1, 1, false, vec![vec![NodeType::TableCell]]),
		(1, 3, false, vec![vec![NodeType::TableCell; 3]]),
		(3, 1, false, vec![vec![NodeType::TableCell]; 3]),
		(3, 1, true, vec![vec![NodeType::TableHeader], vec![NodeType::TableCell], vec![
			NodeType::TableCell,
		]]),
	] {
		let st = state(&doc_![p!["<a>"]]);
		let tr = run(&st, insert_table(rows, cols, header), None).expect("applies");
		assert_eq!(cell_kinds(tr.doc().child(0)), want);
	}
	apply(&doc_![p!["<a>"]], insert_table(0, 3, true), None);
	apply(&doc_![p!["<a>"]], insert_table(3, 0, true), None);
}

#[test]
fn go_to_next_cell_selects_the_next_cell() {
	apply(
		&doc_![table![tr![th!["a<a>"], th!["bc"]], tr![td!["d"], td!["e"]]]],
		go_to_next_cell,
		Some(&doc_![table![tr![th!["a"], th!["<a>bc<b>"]], tr![td!["d"], td!["e"]]]]),
	);
	apply(
		&doc_![table![tr![th!["a"], th!["b<a>c"]], tr![td!["d"], td!["e"]]]],
		go_to_next_cell,
		Some(&doc_![table![tr![th!["a"], th!["bc"]], tr![td!["<a>d<b>"], td!["e"]]]]),
	);
	apply(&doc_![p!["a<a>"]], go_to_next_cell, None);
}

#[test]
fn go_to_next_cell_adds_a_row_past_the_last_cell() {
	apply(
		&doc_![table![tr![th!["a"], th!["b"]], tr![td!["d"], td!["e<a>"]]], p!["x"]],
		go_to_next_cell,
		Some(&doc_![
			table![tr![th!["a"], th!["b"]], tr![td!["d"], td!["e"]], tr![td!["<a>"], td![]]],
			p!["x"]
		]),
	);
}

#[test]
fn go_to_previous_cell_selects_the_previous_cell() {
	apply(
		&doc_![table![tr![th!["a"], th!["bc"]], tr![td!["<a>d"], td!["e"]]]],
		go_to_previous_cell,
		Some(&doc_![table![tr![th!["a"], th!["<a>bc<b>"]], tr![td!["d"], td!["e"]]]]),
	);
	apply(&doc_![table![tr![th!["<a>a"], th!["b"]]]], go_to_previous_cell, None);
}

// Tiptap's "moves focus between cells with goToNextCell / goToPreviousCell".
#[test]
fn cell_navigation_with_typing() {
	let st = state(&doc_![table![tr![th!["<a>"], th![]], tr![td![], td![]]]]);
	let text = |s: &str| Content::Node(Node::text_node(s, MarkSet::none()));
	let tr = run(
		&st,
		|cx: &mut Cx<'_>| {
			core::insert_content(text("Column 1"), InsertOptions::default())(cx)
				&& go_to_next_cell(cx)
				&& core::insert_content(text("Column 2"), InsertOptions::default())(cx)
				&& go_to_previous_cell(cx)
		},
		None,
	)
	.expect("applies");
	assert_eq!(
		tr.doc(),
		doc_![table![tr![th!["Column 1"], th!["Column 2"]], tr![td![], td![]]]].node()
	);
}

#[test]
fn table_enter_goes_down_a_column() {
	apply(
		&doc_![table![tr![th!["a"], th!["b<a>c"]], tr![td!["d"], td!["ef"]]]],
		table_enter,
		Some(&doc_![table![tr![th!["a"], th!["bc"]], tr![td!["d"], td!["ef<a>"]]]]),
	);
	apply(
		&doc_![table![tr![th!["a"], th!["b"]], tr![td!["d"], td!["e<a>"]]]],
		table_enter,
		Some(&doc_![table![tr![th!["a"], th!["b"]], tr![td!["d"], td!["e"]], tr![td![], td![
			"<a>"
		]]]]),
	);
	apply(&doc_![p!["a<a>"]], table_enter, None);
}

#[test]
fn delete_empty_row_removes_a_row_of_empty_cells() {
	let head = || tr![th!["a"], th!["b"]];
	let body = || tr![td!["cd"], td!["ef"]];
	// Backspace: the caret goes to the end of the same column above.
	apply(
		&doc_![table![head(), body(), tr![td![], td!["<a>"]]], p!["x"]],
		delete_empty_row(-1),
		Some(&doc_![table![head(), tr![td!["cd"], td!["ef<a>"]]], p!["x"]]),
	);
	// Delete: to the start of the same column of the row moving up, else
	// as Backspace.
	apply(
		&doc_![table![head(), tr![td!["<a>"], td![]], body()]],
		delete_empty_row(1),
		Some(&doc_![table![head(), tr![td!["<a>cd"], td!["ef"]]]]),
	);
	apply(
		&doc_![table![head(), body(), tr![td!["<a>"], td![]]]],
		delete_empty_row(1),
		Some(&doc_![table![head(), tr![td!["cd<a>"], td!["ef"]]]]),
	);
	// A table's only row takes the table.
	apply(
		&doc_![p!["x"], table![tr![th!["<a>"], th![]]]],
		delete_empty_row(-1),
		Some(&doc_![p!["x"], p!["<a>"]]),
	);
	// Not a row with text, nor the header of a table with body rows.
	apply(&doc_![table![head(), tr![td!["<a>"], td!["e"]]]], delete_empty_row(-1), None);
	apply(&doc_![table![tr![th!["<a>"], th![]], body()]], delete_empty_row(-1), None);
}

#[test]
fn move_block_swaps_with_siblings() {
	apply(
		&doc_![p!["a"], p!["b<a>"], p!["c"]],
		move_block(false),
		Some(&doc_![p!["b<a>"], p!["a"], p!["c"]]),
	);
	apply(
		&doc_![p!["a"], p!["b<a>"], p!["c"]],
		move_block(true),
		Some(&doc_![p!["a"], p!["c"], p!["b<a>"]]),
	);
	apply(&doc_![p!["a<a>"], p!["b"]], move_block(false), None);
	apply(&doc_![p!["a"], p!["b<a>"]], move_block(true), None);
}

#[test]
fn move_block_moves_top_level_blocks_and_list_items() {
	apply(
		&doc_![blockquote![p!["a<a>"], p!["x"]], p!["b"]],
		move_block(true),
		Some(&doc_![p!["b"], blockquote![p!["a<a>"], p!["x"]]]),
	);
	apply(
		&doc_![ul![li![p!["a"]], li![p!["b<a>"]]]],
		move_block(false),
		Some(&doc_![ul![li![p!["b<a>"]], li![p!["a"]]]]),
	);
	apply(
		&doc_![ul![li![p!["a"], ul![li![p!["x<a>"]], li![p!["y"]]]]]],
		move_block(true),
		Some(&doc_![ul![li![p!["a"], ul![li![p!["y"]], li![p!["x<a>"]]]]]]),
	);
	// The first item stays in its list.
	apply(&doc_![p!["z"], ul![li![p!["a<a>"]], li![p!["b"]]]], move_block(false), None);
}

#[test]
fn move_block_moves_selected_blocks() {
	apply(
		&doc_![p!["<a>a"], p!["b<b>"], p!["c"]],
		move_block(true),
		Some(&doc_![p!["c"], p!["<a>a"], p!["b<b>"]]),
	);
	apply(
		&doc_![p!["a"], "<a>", hr(), p!["c"]],
		move_block(false),
		Some(&doc_!["<a>", hr(), p!["a"], p!["c"]]),
	);
}

#[test]
fn duplicate_block_copies_below() {
	apply(
		&doc_![p!["a<a>b"], p!["c"]],
		duplicate_block,
		Some(&doc_![p!["ab"], p!["a<a>b"], p!["c"]]),
	);
	apply(
		&doc_![ul![li![p!["a<a>"]], li![p!["b"]]]],
		duplicate_block,
		Some(&doc_![ul![li![p!["a"]], li![p!["a<a>"]], li![p!["b"]]]]),
	);
	apply(&doc_!["<a>", hr(), p!["c"]], duplicate_block, Some(&doc_![hr(), "<a>", hr(), p!["c"]]));
}

#[test]
fn delete_blocks_removes_blocks() {
	apply(&doc_![p!["a"], p!["b<a>"], p!["c"]], delete_blocks, Some(&doc_![p!["a"], p!["<a>c"]]));
	apply(
		&doc_![p!["x"], ul![li![p!["a<a>"]]], p!["y"]],
		delete_blocks,
		Some(&doc_![p!["x"], p!["<a>y"]]),
	);
	apply(
		&doc_![p!["x"], ul![li![p!["a<a>"]], li![p!["b"]]]],
		delete_blocks,
		Some(&doc_![p!["x"], ul![li![p!["<a>b"]]]]),
	);
	apply(&doc_![p!["a<a>"]], delete_blocks, Some(&doc_![p!["<a>"]]));
	apply(&doc_![p!["<a>a"], p!["b"], p!["c<b>"]], delete_blocks, Some(&doc_![p!["<a>"]]));
}

#[test]
fn select_block_selects_the_block_around_the_caret() {
	apply(&doc_![p!["a<a>b"]], select_block, Some(&doc_!["<a>", p!["ab"]]));
	apply(&doc_![ul![li![p!["a<a>"]]]], select_block, Some(&doc_![ul!["<a>", li![p!["a"]]]]));
	apply(&doc_![blockquote![p!["<a>a"]]], select_block, Some(&doc_!["<a>", blockquote![p!["a"]]]));
	apply(&doc_!["<a>", p!["ab"]], select_block, Some(&doc_!["<a>", p!["ab"]]));
}

#[test]
fn block_selection_recognizes_whole_blocks() {
	let doc = doc_![p!["ab"], p!["cd"], ul![li![p!["e"]]]];
	let node = doc.node();
	let range = block_selection(node, Selection::text(1, 7)).expect("two paragraphs");
	assert_eq!((range.depth, range.start_index, range.end_index), (0, 0, 2));
	assert!(block_selection(node, Selection::text(1, 6)).is_none());
	assert!(block_selection(node, Selection::cursor_at(1)).is_none());
	assert!(block_selection(node, Selection::node(node, 4)).is_some());
	assert!(block_selection(node, Selection::text(1, 12)).is_some());
}

#[test]
fn extend_blocks_grows_a_block_selection() {
	apply(
		&doc_![p!["a"], "<a>", p!["b"], p!["c"]],
		extend_blocks(true),
		Some(&doc_![p!["a"], p!["<a>b"], p!["c<b>"]]),
	);
	apply(
		&doc_![p!["a"], "<a>", p!["b"], p!["c"]],
		extend_blocks(false),
		Some(&doc_![p!["<b>a"], p!["b<a>"], p!["c"]]),
	);
	apply(
		&doc_![p!["<a>a"], p!["b<b>"], p!["c"]],
		extend_blocks(true),
		Some(&doc_![p!["<a>a"], p!["b"], p!["c<b>"]]),
	);
}

#[test]
fn extend_blocks_climbs_out_of_lists_and_stops_at_the_edge() {
	apply(
		&doc_![p!["x"], ul![li![p!["a"]], "<a>", li![p!["b"]]]],
		extend_blocks(true),
		Some(&doc_![p!["x"], "<a>", ul![li![p!["a"]], li![p!["b"]]]]),
	);
	apply(
		&doc_![p!["a"], "<a>", p!["b"]],
		extend_blocks(true),
		Some(&doc_![p!["a"], "<a>", p!["b"]]),
	);
}

#[test]
fn extend_blocks_needs_a_block_selection() {
	apply(&doc_![p!["a<a>"], p!["b"]], extend_blocks(true), None);
	apply(&doc_![p!["a<a>b<b>"], p!["c"]], extend_blocks(true), None);
}

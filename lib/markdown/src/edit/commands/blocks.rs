//! Per-extension commands and the old editor's block operations.
//!
//! What the node and mark extensions add
//! (`extension-paragraph`, `-heading`, `-blockquote`, `-code-block`,
//! `-hard-break`, `-horizontal-rule`, `-image`, `-mathematics`, `-bold`,
//! `-italic`, `-strike`, `-code`, `-link`, `-table`), callouts, and the old
//! editor's block operations (move, duplicate, delete and select whole
//! blocks).
//!
//! A *block* for the block operations is what the old editor's block
//! handle dragged: the list item around the caret, else its top-level
//! block. A block selection is a node selection of a block, or a text
//! selection running from the first caret position of one block to the last
//! of a later sibling ([`block_selection`]).

use std::sync::Arc;

use super::{
	Cx, base,
	core::{self, Content, InsertAt, InsertOptions},
	first,
};
use crate::{
	Align, CalloutKind,
	edit::{
		model::{
			Attrs, Fragment, Image, Mark, MarkSet, MarkType, Node, NodeType, ResolvedPos, Slice,
		},
		state::{Selection, gap_cursor_valid},
		transform::{Mappable, StepError, lift_target},
	},
};

/// The indentation one Tab adds in a code block, in spaces (Tiptap's
/// `DEFAULT_TAB_SIZE`; the old editor's code views indented by the
/// document's unit, four spaces for Markdown).
const TAB_SIZE: usize = 4;

/// Turns the selected textblocks into paragraphs.
pub fn set_paragraph(cx: &mut Cx<'_>) -> bool {
	core::set_node(NodeType::Paragraph, None)(cx)
}

/// A heading's attributes at `level` (ATX).
const fn heading_attrs(level: u8) -> Attrs {
	Attrs::Heading { level, setext: false }
}

/// Turns the selected textblocks into headings of `level` (1–6; other
/// levels do not apply).
pub fn set_heading(level: u8) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		(1..=6).contains(&level) && core::set_node(NodeType::Heading, Some(heading_attrs(level)))(cx)
	}
}

/// Turns the selected textblocks into headings of `level`, or back into
/// paragraphs when they already are.
pub fn toggle_heading(level: u8) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		(1..=6).contains(&level)
			&& core::toggle_node(NodeType::Heading, NodeType::Paragraph, Some(heading_attrs(level)))(
				cx,
			)
	}
}

/// Wraps the selected blocks in a quote, or lifts them out of the quote
/// they are in.
pub fn toggle_blockquote(cx: &mut Cx<'_>) -> bool {
	core::toggle_wrap(NodeType::Blockquote, None)(cx)
}

/// Whether `node` is a quote-like wrapper: a quote or a callout.
fn is_quote(node: &Node) -> bool {
	matches!(node.kind(), NodeType::Blockquote | NodeType::Callout)
}

/// Backspace at the start of a block in or after a quote
/// (`extension-blockquote/src/handleBackspace.ts`):
///
/// 1. At the start of a non-first child of a quote, lifts that child out,
///    splitting the quote around it.
/// 2. At the start of a textblock whose previous sibling is a quote ending in a
///    textblock, merges its inline content into that textblock (rather than
///    letting `join_backward` pull the block into the quote).
///
/// Callouts get the same handling (they are quotes with a kind).
pub fn blockquote_backspace(cx: &mut Cx<'_>) -> bool {
	let sel = cx.selection();
	if !sel.empty() {
		return false;
	}
	let doc = cx.doc();
	let rf = sel.rfrom(&doc);
	if rf.parent_offset() != 0 {
		return false;
	}
	// A gap cursor at the document's start resolves at depth 0: no parent
	// block (tiptap#7973).
	let Some(parent_depth) = rf.depth().checked_sub(1) else {
		return false;
	};
	let parent = rf.node(parent_depth);
	let index = rf.index(parent_depth);
	if index == 0 {
		return false;
	}
	if is_quote(parent) {
		return core::lift(parent.kind(), None)(cx);
	}
	let previous = parent.child(index - 1);
	if !is_quote(previous) || !previous.last_child().is_some_and(Node::is_textblock) {
		return false;
	}
	if !rf.parent().is_textblock() {
		return false;
	}
	// One token back from the block's start is inside the quote after its
	// last child, one more is the end of that child's content.
	let target = rf.before(rf.depth()) - 2;
	let content = rf.parent().content().clone();
	let size = content.size();
	let after = rf.after(rf.depth());
	cx.apply(|tr| {
		tr.replace(target, after, &Slice::new(content, 0, 0))?;
		tr.set_selection(Selection::cursor_at(target + size))
			.scroll_into_view();
		Ok(())
	})
}

/// The innermost quote or callout holding the whole selection (or the
/// selected one): its position and node.
fn quote_around(doc: &Node, sel: Selection) -> Option<(usize, Node)> {
	if let Some(node) = sel.selected_node(doc)
		&& is_quote(&node)
	{
		return Some((sel.from(), node));
	}
	let rf = sel.rfrom(doc);
	let shared = rf.shared_depth(sel.to());
	(1..=shared)
		.rev()
		.find(|&d| is_quote(rf.node(d)))
		.map(|d| (rf.before(d), rf.node(d).clone()))
}

/// Makes the quote or callout around the selection a callout of `kind` in
/// place, or wraps the selected blocks in one.
pub fn set_callout(kind: CalloutKind) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let attrs = Attrs::Callout(kind);
		let doc = cx.doc();
		if let Some((pos, node)) = quote_around(&doc, cx.selection()) {
			if node.kind() == NodeType::Callout && *node.attrs() == attrs {
				return true;
			}
			return cx.apply(|tr| {
				tr.set_node_markup(pos, Some(NodeType::Callout), Some(attrs), None)?;
				Ok(())
			});
		}
		base::wrap_in(NodeType::Callout, Some(attrs.clone()))(cx)
	}
}

/// Lifts the selected blocks out of the callout around them when it is a
/// callout of `kind`; otherwise [`set_callout`].
pub fn toggle_callout(kind: CalloutKind) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		let sel = cx.selection();
		let active = quote_around(&doc, sel)
			.is_some_and(|(_, n)| *n.attrs() == Attrs::Callout(kind) && n.kind() == NodeType::Callout);
		if !active {
			return set_callout(kind)(cx);
		}
		let (rf, rt) = (sel.rfrom(&doc), sel.rto(&doc));
		let is_callout: &dyn Fn(&Node) -> bool = &|n| n.kind() == NodeType::Callout;
		let Some(range) = rf.block_range(&rt, Some(is_callout)) else {
			return false;
		};
		let Some(target) = lift_target(&range) else {
			return false;
		};
		cx.apply(|tr| {
			tr.lift(&range, target)?;
			Ok(())
		})
	}
}

/// A code block's attributes with info string `info`.
fn code_attrs(info: &str) -> Attrs {
	match Attrs::default_for(NodeType::CodeBlock) {
		Attrs::Code { fence, .. } => Attrs::Code { info: Arc::from(info), fence },
		other => other,
	}
}

/// Turns the selected textblocks into a code block with info string
/// `info`.
pub fn set_code_block(info: &str) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let attrs = code_attrs(info);
	move |cx| core::set_node(NodeType::CodeBlock, Some(attrs.clone()))(cx)
}

/// Turns the selected textblocks into a code block with info string
/// `info`, or back into paragraphs when they are one (of that language;
/// any code block when `info` is empty).
pub fn toggle_code_block(info: &str) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let attrs = code_attrs(info);
	move |cx| core::toggle_node(NodeType::CodeBlock, NodeType::Paragraph, Some(attrs.clone()))(cx)
}

/// The caret's resolved position when the selection is empty and in a
/// code block.
fn code_cursor(cx: &Cx<'_>) -> Option<ResolvedPos> {
	let sel = cx.selection();
	if !sel.empty() {
		return None;
	}
	let rf = sel.rfrom(cx.tr.doc());
	(rf.parent().kind() == NodeType::CodeBlock).then_some(rf)
}

/// Backspace in a code block: at the document's start or in an empty code
/// block, turns it into a paragraph.
pub fn code_block_backspace(cx: &mut Cx<'_>) -> bool {
	let sel = cx.selection();
	if !sel.empty() {
		return false;
	}
	let ra = sel.ranchor(cx.tr.doc());
	if ra.parent().kind() != NodeType::CodeBlock {
		return false;
	}
	if ra.pos() == 1 || ra.parent().content().size() == 0 {
		return core::clear_nodes(cx);
	}
	false
}

/// Enter at the end of a code block ending in two newlines: removes them
/// and leaves the code block (Tiptap's `exitOnTripleEnter`).
pub fn code_block_enter(cx: &mut Cx<'_>) -> bool {
	let Some(rf) = code_cursor(cx) else {
		return false;
	};
	let parent = rf.parent();
	if rf.parent_offset() != parent.content().size() || !parent.text_content().ends_with("\n\n") {
		return false;
	}
	if cx.dry {
		return base::exit_code(cx);
	}
	let pos = rf.pos();
	let cp = cx.tr.checkpoint();
	if let Err(e) = cx.tr.delete(pos - 2, pos) {
		tracing::warn!("removing a code block's trailing newlines failed: {e}");
		cx.tr.rollback(cp);
		return false;
	}
	if base::exit_code(cx) {
		return true;
	}
	cx.tr.rollback(cp);
	false
}

/// Arrow down at the end of a code block: into the block after it, or a
/// gap cursor after it when it is the last.
///
/// Typing at the gap opens a paragraph. Tiptap's `exitOnArrowDown`
/// inserts that paragraph at once, which here would write it into the
/// file: an arrow key never edits.
///
/// The caret at the content's end is on its last line, so no layout is
/// needed.
pub fn code_block_arrow_down(cx: &mut Cx<'_>) -> bool {
	let Some(rf) = code_cursor(cx) else {
		return false;
	};
	if rf.parent_offset() != rf.parent().content().size() {
		return false;
	}
	let after = cx.doc().resolve(rf.after(rf.depth()));
	let to = if after.node_after().is_some() {
		Selection::near(&after, 1)
	} else if gap_cursor_valid(&after) {
		Selection::gap(after.pos())
	} else {
		return false;
	};
	if !cx.dry {
		cx.tr.set_selection(to);
	}
	true
}

/// Arrow up at the start of a code block that starts its parent: a gap
/// cursor before it (typing there opens a paragraph), not Tiptap's
/// `exitOnArrowUp` paragraph (see [`code_block_arrow_down`]).
pub fn code_block_arrow_up(cx: &mut Cx<'_>) -> bool {
	let Some(rf) = code_cursor(cx) else {
		return false;
	};
	if rf.parent_offset() != 0 {
		return false;
	}
	let before = cx.doc().resolve(rf.before(rf.depth()));
	if before.index(before.depth()) > 0 || !gap_cursor_valid(&before) {
		return false;
	}
	if !cx.dry {
		cx.tr.set_selection(Selection::gap(before.pos()));
	}
	true
}

/// A code block's text, its content start and the touched lines (start
/// offsets into the text) of the selection, when the selection is inside
/// one code block. The line a range ends at the start of is not touched.
fn code_lines(cx: &Cx<'_>) -> Option<(usize, String, Vec<usize>)> {
	let sel = cx.selection();
	let doc = cx.tr.doc();
	let rf = sel.rfrom(doc);
	if rf.parent().kind() != NodeType::CodeBlock || !rf.same_parent(&sel.rto(doc)) {
		return None;
	}
	let start = rf.start(rf.depth());
	let text = rf.parent().text_content();
	let (from, mut to) = (sel.from() - start, sel.to() - start);
	if to > from && text[..to].ends_with('\n') {
		to -= 1;
	}
	let first = text[..from].rfind('\n').map_or_default(|i| i + 1);
	let mut lines = vec![first];
	lines.extend(
		text[first..to]
			.match_indices('\n')
			.map(|(i, _)| first + i + 1),
	);
	Some((start, text, lines))
}

/// A text node of `s` (code: no marks).
fn code_text(s: &str) -> Fragment {
	Fragment::from_node(Node::text_node(s, MarkSet::none()))
}

/// Tab in a code block, as the old editor's code views did.
///
/// At a caret, spaces to the next multiple of four columns; over a selection,
/// four spaces before every touched non-empty line (the selection grows with
/// them).
pub fn code_block_tab(cx: &mut Cx<'_>) -> bool {
	let Some((start, text, lines)) = code_lines(cx) else {
		return false;
	};
	let sel = cx.selection();
	if sel.empty() {
		let head = sel.head();
		let line = &text[lines[0]..head - start];
		let col = line.chars().fold(0, |col, c| {
			if c == '\t' {
				(col / TAB_SIZE + 1) * TAB_SIZE
			} else {
				col + 1
			}
		});
		let pad = " ".repeat(TAB_SIZE - col % TAB_SIZE);
		return cx.apply(|tr| {
			tr.insert(head, code_text(&pad))?;
			Ok(())
		});
	}
	let pad = " ".repeat(TAB_SIZE);
	cx.apply(|tr| {
		for &line in lines.iter().rev() {
			if text[line..].starts_with('\n') || line == text.len() {
				continue;
			}
			tr.insert(start + line, code_text(&pad))?;
		}
		Ok(())
	})
}

/// Shift-Tab in a code block: removes one level of indentation (a tab, or
/// up to four spaces) from every touched line. Applies (doing nothing)
/// when there is none, so the key stays in the code block.
pub fn code_block_shift_tab(cx: &mut Cx<'_>) -> bool {
	let Some((start, text, lines)) = code_lines(cx) else {
		return false;
	};
	cx.apply(|tr| {
		for &line in lines.iter().rev() {
			let rest = &text[line..];
			let n = if rest.starts_with('\t') {
				1
			} else {
				rest
					.bytes()
					.take(TAB_SIZE)
					.take_while(|&b| b == b' ')
					.count()
			};
			if n > 0 {
				tr.delete(start + line, start + line + n)?;
			}
		}
		Ok(())
	})
}

/// Inserts a hard break.
///
/// In a code block, leaves it instead ([`base::exit_code`]); never in an
/// isolating parent (a table cell). With `keep_marks`, what is typed next
/// keeps the splittable marks at the caret.
pub fn set_hard_break(keep_marks: bool) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| first(cx, &[&base::exit_code, &|cx: &mut Cx<'_>| insert_hard_break(cx, keep_marks)])
}

/// [`set_hard_break`]'s insertion.
fn insert_hard_break(cx: &mut Cx<'_>, keep_marks: bool) -> bool {
	let sel = cx.selection();
	let doc = cx.doc();
	let rf = sel.rfrom(&doc);
	if rf.parent().kind().spec().isolating {
		return false;
	}
	let marks = cx
		.tr
		.stored_marks()
		.cloned()
		.or_else(|| (sel.rto(&doc).parent_offset() != 0).then(|| rf.marks()));
	let br = NodeType::HardBreak.create(None, Fragment::empty(), MarkSet::none());
	if !core::insert_content(Content::Node(br), InsertOptions::default())(cx) {
		return false;
	}
	if !cx.dry {
		if keep_marks && let Some(marks) = marks {
			let kept = MarkSet::from_marks(
				marks
					.iter()
					.filter(|m| m.kind.spec().keep_on_split)
					.cloned(),
			);
			cx.tr.ensure_marks(kept);
		}
		cx.tr.scroll_into_view();
	}
	true
}

/// Whether a node of `kind` can go at the selection: in place of a selected
/// node, or at the caret's position in it or one of its ancestors.
fn can_insert_node(doc: &Node, sel: Selection, kind: NodeType) -> bool {
	let rf = sel.rfrom(doc);
	if sel.is_node() {
		let index = rf.index(rf.depth());
		return rf.parent().can_replace_with(index, index + 1, kind, None);
	}
	(0..=rf.depth()).rev().any(|d| {
		rf.node(d)
			.content_match_at(rf.index(d))
			.match_type(kind)
			.is_some()
	})
}

/// Inserts a divider, putting the caret after it (into the next textblock,
/// selecting the next block, or into a new paragraph at the end).
pub fn set_horizontal_rule(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let sel = cx.selection();
	if !can_insert_node(&doc, sel, NodeType::HorizontalRule) {
		return false;
	}
	let hr = NodeType::HorizontalRule.create(None, Fragment::empty(), MarkSet::none());
	let inserted = if sel.is_node() {
		core::insert_content_at(InsertAt::Pos(sel.to()), Content::Node(hr), InsertOptions::default())(
			cx,
		)
	} else {
		core::insert_content(Content::Node(hr), InsertOptions::default())(cx)
	};
	if !inserted {
		return false;
	}
	if cx.dry {
		return true;
	}
	let doc = cx.doc();
	let rt = cx.selection().rto(&doc);
	let pos = rt.pos();
	match rt.node_after() {
		Some(next) if next.is_textblock() => {
			cx.tr.set_selection(Selection::cursor_at(pos + 1));
		},
		Some(next) if next.is_block() => {
			cx.tr.set_selection(Selection::node(&doc, pos));
		},
		Some(_) => {
			cx.tr.set_selection(Selection::cursor_at(pos));
		},
		None => {
			let end = rt.end(rt.depth());
			let index = rt.parent().child_count();
			if rt
				.parent()
				.can_replace_with(index, index, NodeType::Paragraph, None)
			{
				let p = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
				match cx.tr.insert(end, Fragment::from_node(p)) {
					Ok(_) => {
						cx.tr.set_selection(Selection::cursor_at(end + 1));
					},
					Err(e) => tracing::warn!("adding a paragraph after a divider failed: {e}"),
				}
			}
		},
	}
	cx.tr.scroll_into_view();
	true
}

/// Inserts an image over the selection.
pub fn set_image(image: Image) -> impl Fn(&mut Cx<'_>) -> bool {
	core::insert_content(image_content(image), InsertOptions::default())
}

/// Inserts an image over `from..to`, wherever the selection is: the selection
/// stays on what it was on, without the image when that goes in at its edge.
pub fn insert_image_at(image: Image, from: usize, to: usize) -> impl Fn(&mut Cx<'_>) -> bool {
	let options = InsertOptions { update_selection: false, ..InsertOptions::default() };
	let insert = core::insert_content_at(InsertAt::Range(from, to), image_content(image), options);
	move |cx| {
		let selected = cx.selection();
		let first = cx.tr.steps().len();
		if !insert(cx) {
			return false;
		}
		if !cx.dry && selected.is_text() && !selected.empty() {
			let mapping = cx.tr.mapping().slice_from(first);
			let start = mapping.map(selected.from(), 1);
			let end = mapping.map(selected.to(), -1).max(start);
			let (anchor, head) = if selected.anchor() < selected.head() {
				(start, end)
			} else {
				(end, start)
			};
			let kept = Selection::between(cx.tr.doc(), anchor, head, None);
			cx.tr.set_selection(kept);
		}
		true
	}
}

/// `image` as a node to insert.
fn image_content(image: Image) -> Content {
	let attrs = Attrs::Image(Arc::new(image));
	Content::Node(NodeType::Image.create(Some(attrs), Fragment::empty(), MarkSet::none()))
}

/// Inserts a math block of `tex` at the selection's start (Tiptap's
/// `insertBlockMath`). Empty TeX is allowed: the slash menu's Math block
/// inserts an empty one and opens its source.
pub fn insert_math_block(tex: &str) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let attrs = Attrs::Tex(Arc::from(tex));
	move |cx| {
		let node =
			NodeType::MathBlock.create(Some(attrs.clone()), Fragment::empty(), MarkSet::none());
		let from = cx.selection().from();
		core::insert_content_at(InsertAt::Pos(from), Content::Node(node), InsertOptions::default())(
			cx,
		)
	}
}

/// Inserts inline math of `tex` at the selection's start (empty TeX allowed,
/// as for [`insert_math_block`]).
pub fn insert_inline_math(tex: &str) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let attrs = Attrs::Tex(Arc::from(tex));
	move |cx| {
		let node =
			NodeType::InlineMath.create(Some(attrs.clone()), Fragment::empty(), MarkSet::none());
		let from = cx.selection().from();
		cx.apply(|tr| {
			tr.replace_with(from, from, Fragment::from_node(node))?;
			Ok(())
		})
	}
}

/// Toggles strong emphasis.
pub fn toggle_bold(cx: &mut Cx<'_>) -> bool {
	core::toggle_mark(Mark::new(MarkType::Strong), false)(cx)
}

/// Toggles emphasis.
pub fn toggle_italic(cx: &mut Cx<'_>) -> bool {
	core::toggle_mark(Mark::new(MarkType::Em), false)(cx)
}

/// Toggles strikethrough.
pub fn toggle_strike(cx: &mut Cx<'_>) -> bool {
	core::toggle_mark(Mark::new(MarkType::Strike), false)(cx)
}

/// Toggles inline code.
pub fn toggle_code(cx: &mut Cx<'_>) -> bool {
	core::toggle_mark(Mark::new(MarkType::Code), false)(cx)
}

/// The link schemes [`is_allowed_uri`] accepts (Tiptap link's defaults).
const ALLOWED_PROTOCOLS: [&str; 10] =
	["http", "https", "ftp", "ftps", "mailto", "tel", "callto", "sms", "cid", "xmpp"];

/// Whether a link may point to `uri` (`extension-link`'s `isAllowedUri`):
/// empty, an allowed scheme, or no scheme at all (relative paths,
/// `#anchors`, `?queries`, bare hosts). Unicode whitespace is ignored.
///
/// The regex ported is
/// `^(?:(?:protocols):|[^a-z]|[a-z0-9+.\-]+(?:[^a-z+.\-:]|$))`, case
/// insensitive.
pub fn is_allowed_uri(uri: &str) -> bool {
	let s: String = uri.chars().filter(|c| !c.is_whitespace()).collect();
	if s.is_empty() {
		return true;
	}
	let lower = s.to_ascii_lowercase();
	if ALLOWED_PROTOCOLS.iter().any(|p| {
		lower
			.strip_prefix(p)
			.is_some_and(|rest| rest.starts_with(':'))
	}) {
		return true;
	}
	let bytes = lower.as_bytes();
	if !bytes[0].is_ascii_lowercase() {
		return true;
	}
	let run = bytes
		.iter()
		.take_while(|b| {
			b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'-')
		})
		.count();
	// Backtracking into the run: any digit after its first character ends
	// a shorter run acceptably; else what follows the run must not be `:`.
	bytes[1..run].iter().any(u8::is_ascii_digit) || bytes.get(run) != Some(&b':')
}

/// Links the selection (or sets the link typed next) to `href`; not for
/// disallowed URIs ([`is_allowed_uri`]).
pub fn set_link(href: &str, title: Option<&str>) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let allowed = is_allowed_uri(href);
	let mark = Mark::link(href, title);
	move |cx| allowed && core::set_mark(mark.clone())(cx)
}

/// Removes the link around the selection, the whole link at a caret.
pub fn unset_link(cx: &mut Cx<'_>) -> bool {
	core::unset_mark(MarkType::Link, true)(cx)
}

/// Links the selection to `href`, or unlinks it when it is linked (the
/// whole link at a caret); not for disallowed URIs.
pub fn toggle_link(href: &str, title: Option<&str>) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	let allowed = is_allowed_uri(href);
	let mark = Mark::link(href, title);
	move |cx| allowed && core::toggle_mark(mark.clone(), true)(cx)
}

/// An empty table row of `cols` cells of `kind`.
fn table_row(cols: usize, kind: NodeType) -> Option<Node> {
	let cells = (0..cols)
		.map(|_| kind.create_and_fill(None, Fragment::empty(), MarkSet::none()))
		.collect::<Option<Vec<_>>>()?;
	NodeType::TableRow
		.create_checked(None, Fragment::from_vec(cells), MarkSet::none())
		.ok()
}

/// An empty `rows`×`cols` table, its first row header cells with
/// `with_header_row` (`extension-table`'s `createTable`).
fn create_table(rows: usize, cols: usize, with_header_row: bool) -> Option<Node> {
	let rows = (0..rows)
		.map(|i| {
			let kind = if with_header_row && i == 0 {
				NodeType::TableHeader
			} else {
				NodeType::TableCell
			};
			table_row(cols, kind)
		})
		.collect::<Option<Vec<_>>>()?;
	let aligns: Arc<[Align]> = std::iter::repeat_n(Align::Left, cols).collect();
	NodeType::Table
		.create_checked(Some(Attrs::Table(aligns)), Fragment::from_vec(rows), MarkSet::none())
		.ok()
}

/// Replaces the selection with an empty `rows`×`cols` table (header row
/// first with `with_header_row`) and puts the caret in it (no rows or columns
/// does not apply).
pub fn insert_table(
	rows: usize,
	cols: usize,
	with_header_row: bool,
) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let Some(table) = create_table(rows, cols, with_header_row) else {
			return false;
		};
		if !cx.dry {
			let offset = cx.selection().from() + 1;
			cx.tr.replace_selection_with(table, true).scroll_into_view();
			let doc = cx.doc();
			let sel = Selection::near(&doc.resolve(offset.min(doc.content().size())), 1);
			cx.tr.set_selection(sel);
		}
		true
	}
}

/// Where the selection's head is in a table cell: its resolved position
/// and the cell's depth (`ProseMirror` tables' `selectionCell`).
fn head_cell(cx: &Cx<'_>) -> Option<(ResolvedPos, usize)> {
	let rh = cx.tr.doc().resolve(cx.selection().head());
	let d = (2..=rh.depth())
		.rev()
		.find(|&d| matches!(rh.node(d).kind(), NodeType::TableCell | NodeType::TableHeader))?;
	Some((rh, d))
}

/// Selects the content of the cell at `pos`.
fn select_cell(cx: &mut Cx<'_>, pos: usize) {
	let size = cx
		.tr
		.doc()
		.node_at(pos)
		.map_or_default(|cell| cell.content().size());
	cx.tr
		.set_selection(Selection::text(pos + 1, pos + 1 + size))
		.scroll_into_view();
}

/// The position of the cell before (`dir` < 0) or after the one at depth
/// `d` of `rh`, crossing rows.
fn next_cell(rh: &ResolvedPos, d: usize, dir: i8) -> Option<usize> {
	let (row_d, table_d) = (d - 1, d - 2);
	let (col, row) = (rh.index(row_d), rh.index(table_d));
	let table = rh.node(table_d);
	if dir > 0 {
		if col + 1 < rh.node(row_d).child_count() {
			return Some(rh.pos_at_index(col + 1, row_d));
		}
		(row + 1 < table.child_count()).then(|| rh.pos_at_index(row + 1, table_d) + 1)
	} else {
		if col > 0 {
			return Some(rh.pos_at_index(col - 1, row_d));
		}
		let prev = table.maybe_child(row.checked_sub(1)?)?;
		let last = prev.last_child()?;
		Some(rh.pos_at_index(row - 1, table_d) + 1 + prev.content().size() - last.node_size())
	}
}

/// Adds an empty body row after the row of the cell at depth `d` of `rh`
/// (as many cells as the header row): the new row's position.
fn add_row_after(cx: &mut Cx<'_>, rh: &ResolvedPos, d: usize) -> Option<usize> {
	let cols = rh.node(d - 2).first_child()?.child_count();
	let row = table_row(cols, NodeType::TableCell)?;
	let at = rh.after(d - 1);
	cx.apply(|tr| {
		tr.insert(at, Fragment::from_node(row))?;
		Ok(())
	})
	.then_some(at)
}

/// Tab in a table: selects the next cell's content, adding a row past the
/// last cell (the fallback adds the row with `add_row_after`).
pub fn go_to_next_cell(cx: &mut Cx<'_>) -> bool {
	let Some((rh, d)) = head_cell(cx) else {
		return false;
	};
	if cx.dry {
		return true;
	}
	if let Some(pos) = next_cell(&rh, d, 1) {
		select_cell(cx, pos);
		return true;
	}
	let Some(row) = add_row_after(cx, &rh, d) else {
		return false;
	};
	select_cell(cx, row + 1);
	true
}

/// Shift-Tab in a table: selects the previous cell's content; not at the first
/// cell.
pub fn go_to_previous_cell(cx: &mut Cx<'_>) -> bool {
	let Some((rh, d)) = head_cell(cx) else {
		return false;
	};
	let Some(pos) = next_cell(&rh, d, -1) else {
		return false;
	};
	if !cx.dry {
		select_cell(cx, pos);
	}
	true
}

/// Enter in a table, as the old editor did: the caret goes to the end of
/// the cell below (the last cell when that row is shorter); past the last
/// row, into a new row's cell in the same column.
pub fn table_enter(cx: &mut Cx<'_>) -> bool {
	let Some((rh, d)) = head_cell(cx) else {
		return false;
	};
	if cx.dry {
		return true;
	}
	let (row_d, table_d) = (d - 1, d - 2);
	let (col, row) = (rh.index(row_d), rh.index(table_d));
	let table = rh.node(table_d);
	if let Some(below) = table.maybe_child(row + 1) {
		let c = col.min(below.child_count() - 1);
		let cell = below.child(c);
		let pos = rh.pos_at_index(row + 1, table_d) + 1 + below.content().offset(c);
		cx.tr
			.set_selection(Selection::cursor_at(pos + 1 + cell.content().size()))
			.scroll_into_view();
		return true;
	}
	let Some(at) = add_row_after(cx, &rh, d) else {
		return false;
	};
	let new_row = cx.tr.doc().node_at(at);
	let Some(new_row) = new_row else {
		return false;
	};
	let c = col.min(new_row.child_count() - 1);
	let pos = at + 1 + new_row.content().offset(c);
	let end = pos + 1 + new_row.child(c).content().size();
	cx.tr
		.set_selection(Selection::cursor_at(end))
		.scroll_into_view();
	true
}

/// Backspace (`dir` < 0) or Delete in a table row of empty cells: deletes
/// the row.
///
/// Undoes [`table_enter`]'s and [`go_to_next_cell`]'s new rows. The caret
/// goes to the same column of the row before, at its end, or for Delete of
/// the row after, at its start. A table's only row takes the table with it,
/// leaving an empty paragraph; the header row of a table with body rows
/// stays.
pub fn delete_empty_row(dir: i8) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	move |cx| {
		if !cx.selection().empty() {
			return false;
		}
		let Some((rh, d)) = head_cell(cx) else {
			return false;
		};
		let (row_d, table_d) = (d - 1, d - 2);
		let (col, index) = (rh.index(row_d), rh.index(table_d));
		let table = rh.node(table_d);
		let rows = table.child_count();
		if (index == 0 && rows > 1)
			|| rh
				.node(row_d)
				.content()
				.iter()
				.any(|cell| cell.content().size() > 0)
		{
			return false;
		}
		if cx.dry {
			return true;
		}
		if rows == 1 {
			let (from, to) = (rh.before(table_d), rh.after(table_d));
			let p = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
			return cx.apply(|tr| {
				tr.replace_with(from, to, Fragment::from_node(p))?;
				tr.set_selection(Selection::cursor_at(from + 1))
					.scroll_into_view();
				Ok(())
			});
		}
		let (from, to) = (rh.before(row_d), rh.after(row_d));
		// The row after slides into the deleted one's place.
		let (row, row_pos, at_end) = match table.maybe_child(index + 1) {
			Some(next) if dir > 0 => (next, from, false),
			_ => (table.child(index - 1), rh.pos_at_index(index - 1, table_d), true),
		};
		let c = col.min(row.child_count() - 1);
		let cell = row_pos + 1 + row.content().offset(c);
		let caret = cell
			+ 1
			+ if at_end {
				row.child(c).content().size()
			} else {
				0
			};
		cx.apply(|tr| {
			tr.delete(from, to)?;
			tr.set_selection(Selection::cursor_at(caret))
				.scroll_into_view();
			Ok(())
		})
	}
}

/// A run of sibling blocks: children `start_index..end_index` of the node at
/// `depth`, spanning positions `from..to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlockRange {
	/// The depth of the blocks' parent.
	pub depth:       usize,
	/// The first block's index in the parent.
	pub start_index: usize,
	/// The index after the last block.
	pub end_index:   usize,
	/// The position before the first block.
	pub from:        usize,
	/// The position after the last block.
	pub to:          usize,
}

impl BlockRange {
	/// The single block at `depth` of `rp` (`depth` ≥ 1).
	fn around(rp: &ResolvedPos, depth: usize) -> Self {
		let index = rp.index(depth - 1);
		Self {
			depth:       depth - 1,
			start_index: index,
			end_index:   index + 1,
			from:        rp.before(depth),
			to:          rp.after(depth),
		}
	}

	/// The blocks' parent in `doc`.
	fn parent(&self, doc: &Node) -> Node {
		doc.resolve(self.from).node(self.depth).clone()
	}
}

/// Whether `rp`'s ancestor at `d` can be a block: a list item, or a
/// top-level block.
fn is_block_depth(rp: &ResolvedPos, d: usize) -> bool {
	d == 1 || rp.node(d).kind() == NodeType::ListItem
}

/// The block holding `rp`: its innermost list item, else its top-level
/// block (`None` between top-level blocks).
fn block_depth(rp: &ResolvedPos) -> Option<usize> {
	(1..=rp.depth()).rev().find(|&d| is_block_depth(rp, d))
}

/// The blocks the selection touches.
///
/// The selected block, or the sibling
/// blocks from the one holding its start to the one holding its end
/// (innermost list items, else top-level blocks); everything for a
/// whole-document selection; `None` for a gap cursor between top-level
/// blocks.
pub fn selection_blocks(doc: &Node, sel: Selection) -> Option<BlockRange> {
	if sel.is_all() {
		return Some(BlockRange {
			depth:       0,
			start_index: 0,
			end_index:   doc.child_count(),
			from:        0,
			to:          doc.content().size(),
		});
	}
	if let Some(node) = sel.selected_node(doc)
		&& node.is_block()
	{
		let rp = doc.resolve(sel.from());
		let index = rp.index(rp.depth());
		return Some(BlockRange {
			depth:       rp.depth(),
			start_index: index,
			end_index:   index + 1,
			from:        sel.from(),
			to:          sel.to(),
		});
	}
	let (rf, rt) = (sel.rfrom(doc), sel.rto(doc));
	let d = (1..=rf.depth().min(rt.depth())).rev().find(|&d| {
		is_block_depth(&rf, d) && is_block_depth(&rt, d) && rf.start(d - 1) == rt.start(d - 1)
	})?;
	Some(BlockRange {
		depth:       d - 1,
		start_index: rf.index(d - 1),
		end_index:   rt.index(d - 1) + 1,
		from:        rf.before(d),
		to:          rt.after(d),
	})
}

/// The first caret position in the block `node` at `pos` (the position
/// before it when it has none).
fn block_start(doc: &Node, pos: usize, node: &Node) -> usize {
	if node.is_leaf() {
		return pos;
	}
	Selection::find_from(&doc.resolve(pos + 1), 1, true)
		.map(|s| s.head())
		.filter(|&h| h < pos + node.node_size())
		.unwrap_or(pos)
}

/// The last caret position in the block `node` at `pos` (the position after
/// it when it has none).
fn block_end(doc: &Node, pos: usize, node: &Node) -> usize {
	let end = pos + node.node_size();
	if node.is_leaf() {
		return end;
	}
	Selection::find_from(&doc.resolve(end - 1), -1, true)
		.map(|s| s.head())
		.filter(|&h| h > pos)
		.unwrap_or(end)
}

/// The block selection the selection is, if any: a node selection of a
/// block, or a non-empty text selection from the first caret position of
/// a block to the last of the same or a later sibling.
pub fn block_selection(doc: &Node, sel: Selection) -> Option<BlockRange> {
	if sel.is_node() {
		return selection_blocks(doc, sel)
			.filter(|_| sel.selected_node(doc).is_some_and(|n| n.is_block()));
	}
	if !sel.is_text() || sel.empty() {
		return None;
	}
	let range = selection_blocks(doc, sel)?;
	let parent = range.parent(doc);
	let first = parent.child(range.start_index);
	let last = parent.child(range.end_index - 1);
	let last_pos = range.to - last.node_size();
	(sel.from() == block_start(doc, range.from, first) && sel.to() == block_end(doc, last_pos, last))
		.then_some(range)
}

/// The block selection of `range`: a node selection of one block, else a
/// text selection over the blocks (`forward`: head at the end).
fn range_selection(doc: &Node, range: BlockRange, forward: bool) -> Selection {
	if range.end_index - range.start_index == 1 {
		return Selection::node(doc, range.from);
	}
	let parent = range.parent(doc);
	let first = parent.child(range.start_index);
	let last = parent.child(range.end_index - 1);
	let start = block_start(doc, range.from, first);
	let end = block_end(doc, range.to - last.node_size(), last);
	if forward {
		Selection::text(start, end)
	} else {
		Selection::text(end, start)
	}
}

/// `sel` moved by `by` positions.
fn shifted(sel: Selection, by: isize) -> Selection {
	let s = |p: usize| p.wrapping_add_signed(by);
	match sel {
		Selection::Text { anchor, head } => Selection::Text { anchor: s(anchor), head: s(head) },
		Selection::Node { from, to } => Selection::Node { from: s(from), to: s(to) },
		Selection::Gap { pos } => Selection::Gap { pos: s(pos) },
		Selection::All { size } => Selection::All { size },
	}
}

/// Moves the selection's blocks ([`selection_blocks`]) past the sibling
/// below (`down`) or above them, the selection with them (the old
/// editor's ⌥↓ / ⌥↑; list items move within their list).
pub fn move_block(down: bool) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		let sel = cx.selection();
		let Some(range) = selection_blocks(&doc, sel) else {
			return false;
		};
		let parent = range.parent(&doc);
		let neighbor = if down {
			parent.maybe_child(range.end_index)
		} else {
			range.start_index.checked_sub(1).map(|i| parent.child(i))
		};
		let Some(neighbor) = neighbor.cloned() else {
			return false;
		};
		let size = neighbor.node_size();
		cx.apply(|tr| {
			let by = if down {
				tr.delete(range.to, range.to + size)?;
				tr.insert(range.from, Fragment::from_node(neighbor))?;
				size as isize
			} else {
				tr.delete(range.from - size, range.from)?;
				tr.insert(range.to - size, Fragment::from_node(neighbor))?;
				-(size as isize)
			};
			tr.set_selection(shifted(sel, by)).scroll_into_view();
			Ok(())
		})
	}
}

/// Duplicates the selection's blocks below themselves, moving the
/// selection into the copy (the old editor's ⌘D).
pub fn duplicate_block(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let sel = cx.selection();
	let Some(range) = selection_blocks(&doc, sel).filter(|_| !sel.is_all()) else {
		return false;
	};
	let copy = range
		.parent(&doc)
		.content()
		.cut_by_index(range.start_index, range.end_index);
	cx.apply(|tr| {
		tr.insert(range.to, copy)?;
		tr.set_selection(shifted(sel, (range.to - range.from) as isize))
			.scroll_into_view();
		Ok(())
	})
}

/// Deletes the selection's blocks (a list going with its last item),
/// putting the caret at what follows them (the old editor's ⌫ on a block
/// selection).
pub fn delete_blocks(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let Some(range) = selection_blocks(&doc, cx.selection()) else {
		return false;
	};
	cx.apply(|tr| {
		let steps = tr.steps().len();
		tr.delete_range(range.from, range.to)?;
		let at = tr.mapping().slice_from(steps).map(range.from, -1);
		let doc = tr.doc().clone();
		let sel = Selection::near(&doc.resolve(at.min(doc.content().size())), 1);
		tr.set_selection(sel).scroll_into_view();
		Ok::<(), StepError>(())
	})
}

/// Node-selects the block around the selection's head (the old editor's
/// Esc and margin press); a selected block stays selected.
pub fn select_block(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let sel = cx.selection();
	if sel.is_all() {
		return false;
	}
	if sel.selected_node(&doc).is_some_and(|n| n.is_block()) {
		return true;
	}
	let rh = doc.resolve(sel.head());
	let Some(d) = block_depth(&rh) else {
		return false;
	};
	if !cx.dry {
		cx.tr.set_selection(Selection::node(&doc, rh.before(d)));
	}
	true
}

/// Grows a block selection ([`block_selection`]) by a block.
///
/// By the sibling block below (`down`) or above; at the last (first)
/// sibling, to the block around them. Not for other selections (⇧↑/⇧↓
/// then extend the text); a block selection that cannot grow stays as it
/// is.
pub fn extend_blocks(down: bool) -> impl Fn(&mut Cx<'_>) -> bool {
	move |cx| {
		let doc = cx.doc();
		let Some(range) = block_selection(&doc, cx.selection()) else {
			return false;
		};
		let parent = range.parent(&doc);
		let grown = if down && range.end_index < parent.child_count() {
			let next = parent.child(range.end_index).node_size();
			Some(BlockRange { end_index: range.end_index + 1, to: range.to + next, ..range })
		} else if !down && range.start_index > 0 {
			let prev = parent.child(range.start_index - 1).node_size();
			Some(BlockRange { start_index: range.start_index - 1, from: range.from - prev, ..range })
		} else if range.depth > 0 {
			let rp = doc.resolve(range.from);
			block_depth(&rp)
				.filter(|&d| d <= range.depth)
				.map(|d| BlockRange::around(&rp, d))
		} else {
			None
		};
		if let Some(grown) = grown
			&& !cx.dry
		{
			cx.tr
				.set_selection(range_selection(&doc, grown, down))
				.scroll_into_view();
		}
		true
	}
}

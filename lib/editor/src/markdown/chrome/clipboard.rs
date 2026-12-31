//! The clipboard, the context menu's commands and drops.
//!
//! - **Copy and Cut** put the selection on the clipboard as its text reads,
//!   without Markdown syntax, with its Markdown
//!   ([`stencil_ui::MARKDOWN_FLAVOR`]) and that Markdown's HTML beside it
//!   ([`put`]); Copy as Markdown copies the Markdown as the text
//!   ([`menu_copy_markdown`]). Picked blocks (a selected block, or a selection
//!   spanning whole blocks) are copied whole, items keeping their list
//!   ([`blocks_copied`]), and Cut deletes them as blocks. Paste is the editor's
//!   (Markdown parsed into the tree: the host hands it the clipboard's Markdown
//!   flavor when it holds one, plain text inside code); a paste without text
//!   asks the host for a clipboard image, which it saves and answers with
//!   [`MarkdownEditor::insert_image`].
//! - **The context menu**: what lies under its press ([`menu_at`]: the block, a
//!   mermaid diagram) for its Copy with nothing selected, Copy Image and Copy
//!   Mermaid Source ([`menu_command`], [`menu_diagram`]).
//! - **Drops** of files, URLs and text land at the drop point, each item its
//!   own block: images as image nodes and other files as links (to the host's
//!   [`EditorPolicy::link_path`], if its [`EditorPolicy::take_files`] takes
//!   them), URLs as autolinks, text as Markdown (plain text when dropped inside
//!   code). A line between the blocks (`div.mde-drop-line`, a caret inside
//!   code) shows where while the drag is over the document.

use std::{
	fmt::Write as _,
	path::{Path, PathBuf},
};

use stencil_code::Document;
use stencil_filetype::FileType;
use stencil_markdown::edit::{
	Cx, Fragment, MarkSet, Node, NodeType, Slice,
	commands::{
		blocks::{self, BlockRange},
		core::{Content, InsertAt, InsertOptions, insert_content_at},
	},
	source,
	state::UiEvent,
	transform::drop_point,
};
use stencil_ui::{
	BeforeInput, Document as UiDoc, DragData, DropOp, EditCommand, Event, NodeId, Tag,
	css::Property as P, gfx::Rect,
};

use super::source::run;
use crate::{
	host::{EditorAction, EditorPolicy},
	markdown::{
		MarkdownEditor, MarkdownHandle,
		input::{Did, report, with},
		is_mermaid,
	},
};

/// The clipboard's state: the drop line and what lay under the last
/// context-menu press.
#[derive(Debug, Default)]
pub(in crate::markdown) struct Clipboard {
	/// `div.mde-drop-line`, once a drag came over the document.
	line:     Option<NodeId>,
	/// What lay under the last context-menu press.
	pub menu: MenuAt,
}

/// What lay under the last context-menu press.
#[derive(Clone, Debug, Default)]
pub(in crate::markdown) struct MenuAt {
	/// The block there (a list item, else the top-level block) as
	/// `(from, to)` positions: the menu's Copy takes it when nothing is
	/// selected.
	pub block:   Option<(usize, usize)>,
	/// The mermaid source of the diagram there (Copy Image, Copy Mermaid
	/// Source).
	pub diagram: Option<String>,
}

/// What lies under the context menu's press at viewport (`x`, `y`)
/// (document position `pos`): the block (a list item, else the top-level
/// block) and a mermaid diagram. The innermost node under the point counts
/// (a figure's point is between blocks), else the position's.
pub(in crate::markdown) fn menu_at(
	ed: &MarkdownEditor,
	ui: &mut UiDoc,
	x: f32,
	y: f32,
	pos: usize,
) -> MenuAt {
	let doc = &ed.editor.state().doc;
	let inside = ed
		.editor
		.view()
		.pos_at_coords(ui, x, y)
		.and_then(|at| at.inside)
		.and_then(|p| Some((p, doc.node_at(p)?)));
	let (at, under) = if let Some((p, node)) = inside {
		(p, Some(node))
	} else {
		let at = pos.min(doc.content().size());
		(at, doc.resolve(at).node_after())
	};
	let rp = doc.resolve(at);
	let unit = (1..=rp.depth())
		.rev()
		.find(|&d| rp.node(d).kind() == NodeType::ListItem)
		.or_else(|| (rp.depth() > 0).then_some(1));
	let block = match unit {
		Some(d) => Some((rp.before(d), rp.after(d))),
		None => under.as_ref().map(|n| (at, at + n.node_size())),
	};
	let diagram = under
		.filter(is_mermaid)
		.or_else(|| {
			(0..=rp.depth())
				.map(|d| rp.node(d).clone())
				.find(is_mermaid)
		})
		.map(|n| n.text_content());
	MenuAt { block: block.filter(|(from, to)| from < to), diagram }
}

/// The context menu's Copy Image (`source` false) or Copy Mermaid Source
/// on `root`: the diagram the menu was opened on.
pub(crate) fn menu_diagram(doc: &mut UiDoc, root: NodeId, source: bool) {
	let Some(Some(diagram)) = MarkdownHandle::from_root(root)
		.with_view(doc, |_, ed| ed.chrome.clipboard.menu.diagram.clone())
	else {
		return;
	};
	if source {
		doc.copy(diagram);
		return;
	}
	let theme = stencil_kit::Theme::current(doc);
	if let Some(picture) = stencil_diagram_view::diagram_picture(&diagram, theme, doc.scale.max(2.0))
	{
		let size = picture.size;
		stencil_ui::picture::copy(
			doc,
			root,
			picture,
			1.0,
			stencil_ui::ClipboardData::default(),
			move |doc, data| {
				let [width, height] = size;
				let Some(data) = data else {
					stencil_kit::toast_level(
						doc,
						stencil_kit::ToastLevel::Error,
						&stencil_i18n::tr!("media_image.copy_failed"),
						&stencil_i18n::tr!(
							"media_image.pixel_dimensions",
							width = width,
							height = height
						),
					);
					return;
				};
				doc.emit(root, EditorAction::CopyImage(data));
				stencil_kit::toast(
					doc,
					&stencil_i18n::tr!("media_image.copied_image"),
					&stencil_i18n::tr!("media_common.dimensions", width = width, height = height),
				);
			},
		);
	}
}

/// The context menu's Cut, Copy and Select all on `root`: the editing
/// commands, except that Copy with nothing selected copies the block the
/// menu was opened on.
pub(crate) fn menu_command(doc: &mut UiDoc, root: NodeId, cmd: EditCommand) {
	let dids = with(doc, root, |ed, ui, doc| {
		let mut out = Vec::new();
		if matches!(cmd, EditCommand::Copy)
			&& ed.editor.state().selection.empty()
			&& let Some((from, to)) = ed.chrome.clipboard.menu.block
		{
			if let Some(slice) = block_copied(ed, from, to) {
				put(ui, &slice, ed.editor.style());
			}
			return out;
		}
		ed.input(ui, doc, &BeforeInput::Command(cmd), &mut out);
		out
	});
	report(doc, root, dids.unwrap_or_default());
}

/// The context menu's Copy as Markdown on `root`: the Markdown of what
/// Copy copies (the picked blocks, the selection, else the block the menu
/// was opened on) as plain text.
pub(crate) fn menu_copy_markdown(doc: &mut UiDoc, root: NodeId) {
	let _ = with(doc, root, |ed, ui, _| {
		let state = ed.editor.state();
		let markdown = if let Some(range) = super::handle::picked(&state.doc, state.selection) {
			blocks_copied(ed, &range).map(|slice| source::write_slice(&slice, ed.editor.style()))
		} else if !state.selection.empty() {
			ed.editor.copy_markdown()
		} else {
			ed.chrome
				.clipboard
				.menu
				.block
				.and_then(|(from, to)| block_copied(ed, from, to))
				.map(|slice| source::write_slice(&slice, ed.editor.style()))
		};
		if let Some(markdown) = markdown.filter(|md| !md.is_empty()) {
			ui.copy(markdown);
		}
	});
}

/// Puts blocks `slice` on the clipboard as the editor's Copy does: their
/// text as it reads ([`source::write_slice_plain`]), their Markdown in
/// `style` and its HTML.
fn put(ui: &mut UiDoc, slice: &Slice, style: &source::Style) {
	let markdown = source::write_slice(slice, style);
	if markdown.is_empty() {
		return;
	}
	let html = stencil_markdown::html::render(&markdown);
	ui.copy_markdown(source::write_slice_plain(slice), html, markdown);
}

/// Copy or Cut of picked blocks, before the editor's own: the blocks go on
/// the clipboard ([`put`]) and Cut deletes the blocks. Whether it was done
/// (otherwise the editor copies its selection).
pub(in crate::markdown) fn copy_blocks(
	ed: &mut MarkdownEditor,
	ui: &mut UiDoc,
	doc: &mut Document,
	cut: bool,
	out: &mut Vec<Did>,
) -> bool {
	let state = ed.editor.state();
	let Some(range) = super::handle::picked(&state.doc, state.selection) else {
		return false;
	};
	let Some(slice) = blocks_copied(ed, &range) else {
		return false;
	};
	put(ui, &slice, ed.editor.style());
	if cut {
		run(ed, ui, doc, out, |cx| {
			if !blocks::delete_blocks(cx) {
				return false;
			}
			cx.tr.meta.ui_event = Some(UiEvent::Cut);
			true
		});
	}
	true
}

/// Blocks `range`: items keep their list (its kind and markers), other
/// blocks go as they are.
fn blocks_copied(ed: &MarkdownEditor, range: &BlockRange) -> Option<Slice> {
	let doc = &ed.editor.state().doc;
	let parent = doc.resolve(range.from).node(range.depth).clone();
	let nodes: Vec<Node> = (range.start_index..range.end_index)
		.filter_map(|i| parent.maybe_child(i).cloned())
		.collect();
	(!nodes.is_empty()).then(|| blocks_slice(&parent, nodes))
}

/// The block `from..to` (the context menu's block), `None` when no block
/// spans it any more.
fn block_copied(ed: &MarkdownEditor, from: usize, to: usize) -> Option<Slice> {
	let doc = &ed.editor.state().doc;
	if to > doc.content().size() {
		return None;
	}
	let node = doc.node_at(from).filter(|n| n.node_size() == to - from)?;
	let rp = doc.resolve(from);
	Some(blocks_slice(rp.parent(), vec![node]))
}

/// `nodes`, children of `parent`, as a closed slice: list items inside a
/// copy of their list.
fn blocks_slice(parent: &Node, nodes: Vec<Node>) -> Slice {
	let content = Fragment::from_vec(nodes);
	let content = match parent.kind() {
		NodeType::BulletList | NodeType::OrderedList => Fragment::from_node(parent.copy(content)),
		_ => content,
	};
	Slice::new(content, 0, 0)
}

// ---------------------------------------------------------------------
// Drops

/// What a drop brings.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dropped {
	/// Markdown lines, one block each (files and URLs).
	Blocks(Vec<String>),
	/// Text: Markdown, or plain text inside code.
	Text(String),
}

/// Where dropped content goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
	/// Between blocks, at this position.
	Between(usize),
	/// Into the empty textblock this position is in (it becomes the
	/// content).
	Empty(usize),
	/// Text into code, at this position.
	Code(usize),
}

impl Target {
	/// Where [`insert_content_at`] inserts.
	const fn at(self) -> InsertAt {
		match self {
			Self::Between(p) | Self::Empty(p) | Self::Code(p) => InsertAt::Pos(p),
		}
	}
}

/// A system drag moves over the document: an editable editor accepts
/// files, URLs and text (copying them) and shows where they would land.
pub(in crate::markdown) fn drag_over(ed: &mut MarkdownEditor, ui: &mut UiDoc, ev: &mut Event) {
	let kinds = ev.kinds;
	if !ed.editor.editable() || (kinds.files == 0 && !kinds.text && !kinds.urls) {
		hide(ed, ui);
		return;
	}
	ev.set_drop_operation(Some(DropOp::Copy));
	ev.prevent();
	let text_only = kinds.files == 0 && !kinds.urls;
	match target(ed, ui, ev.x, ev.y, text_only, None) {
		Some(t) => show(ed, ui, t),
		None => hide(ed, ui),
	}
}

/// The drag left the document (or dropped): the drop line goes.
pub(in crate::markdown) fn drag_leave(ed: &MarkdownEditor, ui: &mut UiDoc) {
	hide(ed, ui);
}

/// Something was dropped on `root`: its files, URLs or text land at
/// the drop point.
pub(in crate::markdown) fn drop(ui: &mut UiDoc, root: NodeId, ev: &mut Event) {
	let Some(data) = ev.data.take() else {
		return;
	};
	let (x, y) = (ev.x, ev.y);
	let dropped = dropped(ui, root, &data);
	let mut out = Vec::new();
	let took = with(ui, root, |ed, ui, doc| {
		hide(ed, ui);
		let Some(dropped) = dropped else {
			return false;
		};
		if !ed.editor.editable() || doc.read_only() {
			out.push(Did::Refused);
			return true;
		}
		if !takes_files(ui, root, &data.files) {
			return true;
		}
		land(ed, ui, doc, x, y, &dropped, &mut out);
		true
	});
	if took == Some(true) {
		ev.prevent();
	}
	report(ui, root, out);
}

/// Whether `root`'s host takes dropped `files` ([`EditorPolicy::take_files`]).
fn takes_files(ui: &mut UiDoc, root: NodeId, files: &[PathBuf]) -> bool {
	let take = ui
		.context::<EditorPolicy>(root)
		.and_then(|p| p.take_files.clone());
	files.is_empty() || take.is_none_or(|take| take(ui, root, files))
}

/// The Markdown linking each of `files` from `root`'s document: an image of
/// an image file, a link to any other, both to [`EditorPolicy::link_path`].
fn file_links(ui: &UiDoc, root: NodeId, files: &[PathBuf]) -> Vec<String> {
	let link_path = ui
		.context::<EditorPolicy>(root)
		.and_then(|p| p.link_path.clone());
	files
		.iter()
		.map(|path| {
			let link = link_path
				.as_ref()
				.and_then(|f| f(ui, root, path))
				.unwrap_or_else(|| path.to_string_lossy().into_owned());
			let name = path
				.file_stem()
				.map_or_default(|s| escape_label(&s.to_string_lossy()));
			let dest = destination_of(&link);
			if is_image(path) {
				format!("![{name}]({dest})")
			} else {
				format!("[{name}]({dest})")
			}
		})
		.collect()
}

/// Links `files` as a drop does ([`file_links`]), but in the line at the
/// selection's head, one after the other, keeping what is selected.
pub(in crate::markdown) fn link_files_at_head(
	ui: &UiDoc,
	root: NodeId,
	files: &[PathBuf],
) -> impl Fn(&mut Cx<'_>) -> bool + use<> {
	// Each parsed alone: a `$` in two names would make math of what is between.
	let links = file_links(ui, root, files)
		.iter()
		.fold(Fragment::empty(), |line, link| {
			line.append(source::parse(link).doc.child(0).content())
		});
	let links = Content::Fragment(links);
	move |cx| {
		let at = InsertAt::Pos(cx.selection().head());
		insert_content_at(at, links.clone(), InsertOptions::default())(cx)
	}
}

/// What `data` brings into `root`: a block per file ([`file_links`]) and per
/// URL (an autolink); without either, its text. `None` when it brings
/// nothing.
fn dropped(ui: &UiDoc, root: NodeId, data: &DragData) -> Option<Dropped> {
	let mut lines = file_links(ui, root, &data.files);
	for url in &data.urls {
		if !url.contains(['<', '>', ' ', '\n']) {
			lines.push(format!("<{url}>"));
		}
	}
	if !lines.is_empty() {
		return Some(Dropped::Blocks(lines));
	}
	data
		.text
		.as_ref()
		.filter(|t| !t.trim().is_empty())
		.map(|t| Dropped::Text(t.replace("\r\n", "\n")))
}

/// Whether `path` names, by its extension, an image a drop shows as one.
pub fn is_image(path: &Path) -> bool {
	FileType::from_path(path)
		.is_some_and(|kind| stencil_image::is_picture_type(kind.unwrapped().unwrap_or(kind)))
}

/// A link destination naming the file at `path`: what a URL or Markdown would
/// read as more than its name escaped, in `<>` when it has spaces, parentheses
/// or angle brackets.
fn destination_of(path: &str) -> String {
	let mut out = String::with_capacity(path.len() + 2);
	let mut chars = path.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'%' => out.push_str("%25"),
			'#' => out.push_str("%23"),
			'?' => out.push_str("%3F"),
			'<' => out.push_str("%3C"),
			'>' => out.push_str("%3E"),
			// `&copy;` would be an entity.
			'&' => out.push_str(r"\&"),
			// Before punctuation it would escape that: `C:\[1].png`.
			'\\' if chars.peek().is_some_and(char::is_ascii_punctuation) => out.push_str(r"\\"),
			_ => out.push(c),
		}
	}
	if path.contains([' ', '(', ')', '<', '>']) {
		format!("<{out}>")
	} else {
		out
	}
}

/// `text` as a link's or image's label: Markdown's punctuation escaped.
fn escape_label(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for c in text.chars() {
		if matches!(c, '\\' | '[' | ']' | '*' | '_' | '`' | '<' | '>' | '!' | '&') {
			out.push('\\');
		}
		out.push(c);
	}
	out
}

/// Inserts `dropped` at viewport (`x`, `y`) as one change, the caret after
/// it, the editor focused.
fn land(
	ed: &mut MarkdownEditor,
	ui: &mut UiDoc,
	doc: &mut Document,
	x: f32,
	y: f32,
	dropped: &Dropped,
	out: &mut Vec<Did>,
) {
	let text_only = matches!(dropped, Dropped::Text(_));
	let (content, slice) = match dropped {
		Dropped::Blocks(lines) => {
			let eol = ed.editor.style().eol;
			let mut md = String::new();
			for (i, line) in lines.iter().enumerate() {
				if i > 0 {
					let _ = write!(md, "{eol}{eol}");
				}
				md.push_str(line);
			}
			parsed(&md)
		},
		Dropped::Text(text) => parsed(text),
	};
	let Some(target) = target(ed, ui, x, y, text_only, Some(&slice)) else {
		return;
	};
	let content = match (target, dropped) {
		(Target::Code(_), Dropped::Text(text)) => {
			Content::Node(Node::text_node(text.as_str(), MarkSet::none()))
		},
		_ => content,
	};
	tracing::debug!(?target, "markdown drop");
	ed.focus(ui);
	run(ed, ui, doc, out, move |cx: &mut Cx<'_>| {
		if !insert_content_at(target.at(), content.clone(), InsertOptions::default())(cx) {
			return false;
		}
		cx.tr.meta.ui_event = Some(UiEvent::Drop);
		cx.tr.scroll_into_view();
		true
	});
	ed.epoch = ui.now;
}

/// Markdown `text` parsed: its blocks, and them as a closed slice.
fn parsed(text: &str) -> (Content, Slice) {
	let doc = source::parse(text).doc;
	let content = doc.content().clone();
	(Content::Fragment(content.clone()), Slice::new(content, 0, 0))
}

/// Where content dropped at viewport (`x`, `y`) goes: text into code where
/// it is dropped (`text_only`), blocks into an empty textblock there or
/// between the blocks nearest the point (`slice`, else a paragraph, must
/// fit there).
fn target(
	ed: &MarkdownEditor,
	ui: &mut UiDoc,
	x: f32,
	y: f32,
	text_only: bool,
	slice: Option<&Slice>,
) -> Option<Target> {
	// Use the layout that received the drop. Beside the column it lands
	// on the line there.
	let r = ui.rect_now(ed.editor.root()).raw();
	let x = x.clamp(r.x + 1.0, (r.x + r.w - 1.0).max(r.x + 1.0));
	let y = y.clamp(r.y + 1.0, (r.y + r.h - 1.0).max(r.y + 1.0));
	let at = ed.editor.view().pos_at_coords(ui, x, y)?;
	let doc = &ed.editor.state().doc;
	let rp = doc.resolve(at.pos);
	let parent = rp.parent();
	if parent.is_textblock() {
		if text_only && parent.kind().is_code() {
			return Some(Target::Code(at.pos));
		}
		if parent.content().size() == 0 && !parent.kind().is_code() {
			return Some(Target::Empty(at.pos));
		}
	}
	let probe;
	let slice = if let Some(s) = slice {
		s
	} else {
		let p = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
		probe = Slice::new(Fragment::from_node(p), 0, 0);
		&probe
	};
	drop_point(doc, at.pos, slice).map(Target::Between)
}

/// The drop line, made in the column the first time.
fn line(ed: &mut MarkdownEditor, ui: &mut UiDoc) -> NodeId {
	if let Some(el) = ed.chrome.clipboard.line.filter(|&el| ui.contains(el)) {
		return el;
	}
	let el = ui.create(Tag::Div);
	ui.add_class(el, "mde-drop-line");
	ui.set_attr(el, "aria-hidden", "true");
	ui.append(ed.col, el);
	ed.chrome.clipboard.line = Some(el);
	el
}

/// Shows the drop line where `target` puts the content: across the
/// column between blocks, over an empty block, or as a caret in code.
fn show(ed: &mut MarkdownEditor, ui: &mut UiDoc, target: Target) {
	let Some((rect, caret)) = target_rect(ed, ui, target) else {
		hide(ed, ui);
		return;
	};
	let el = line(ed, ui);
	let col = ui.rect_now(ed.col).raw();
	let z = ui.current_zoom(ed.col);
	let z = if z > 0.0 { z } else { 1.0 };
	ui.style(el)
		.set(P::Left, ((rect.x - col.x) / z).round())
		.set(P::Top, ((rect.y - col.y) / z).round())
		.set(P::Width, (rect.w / z).round().max(2.0))
		.set(P::Height, (rect.h / z).round().max(2.0));
	ui.toggle_class(el, "caret", caret);
	ui.add_class(el, "on");
}

/// Hides the drop line.
fn hide(ed: &MarkdownEditor, ui: &mut UiDoc) {
	if let Some(el) = ed.chrome.clipboard.line.filter(|&el| ui.contains(el)) {
		ui.remove_class(el, "on");
	}
}

/// The drop line's rect (viewport px) for `target`, and whether it is a
/// caret (vertical, in code).
fn target_rect(ed: &MarkdownEditor, ui: &mut UiDoc, target: Target) -> Option<(Rect, bool)> {
	const THICK: f32 = 2.0;
	let view = ed.editor.view();
	let doc = &ed.editor.state().doc;
	match target {
		Target::Code(pos) => {
			let r = ed.editor.coords_at_pos(ui, pos, 1)?;
			Some((Rect::new(r.x - THICK / 2.0, r.y, THICK, r.h), true))
		},
		Target::Empty(pos) => {
			let rp = doc.resolve(pos);
			let dom = view.node_dom(rp.before(rp.depth()))?;
			let r = ui.rect_now(dom).raw();
			Some((Rect::new(r.x, r.y + (r.h - THICK) / 2.0, r.w, THICK), false))
		},
		Target::Between(pos) => {
			let rp = doc.resolve(pos);
			let before = rp
				.node_before()
				.and_then(|n| view.node_dom(pos - n.node_size()))
				.map(|d| ui.rect_now(d).raw());
			let after = rp
				.node_after()
				.and_then(|_| view.node_dom(pos))
				.map(|d| ui.rect_now(d).raw());
			let (y, edge) = match (before, after) {
				(Some(b), Some(a)) => ((b.y + b.h + a.y) / 2.0, a),
				(Some(b), None) => (b.y + b.h, b),
				(None, Some(a)) => (a.y, a),
				(None, None) => return None,
			};
			Some((Rect::new(edge.x, y - THICK / 2.0, edge.w, THICK), false))
		},
	}
}

#[cfg(test)]
mod tests;

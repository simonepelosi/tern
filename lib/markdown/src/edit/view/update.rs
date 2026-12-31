//! Incremental drawing: `prosemirror-view` `updateChildren` and
//! `ViewTreeUpdater` (`viewdesc.ts`).
//!
//! A node's children are matched against its old descriptions: unchanged
//! nodes (pre-matched from the end, else found a few descriptions ahead)
//! keep their DOM, a changed node of the same markup updates in place (a
//! paragraph's text node gets its new text), a node of new markup around
//! the same content takes the old children over, and only the rest is drawn
//! anew. Marks become nested elements as `syncToMarks` keeps them. Then
//! each content element's children are put in order (`renderDescs`); the
//! document's blocks are grouped into `content-visibility: auto` sections.

use std::{ops::Range, rc::Rc};

use smallvec::{SmallVec, smallvec};
use stencil_hash::{HashMap, HashSet};
use stencil_ui::{
	Document, NodeId, Tag,
	css::{Keyword, Length, Property as P, Value},
};

use super::{
	desc::{Deco, Desc, DescId, Dirty, Kind, Lead, Tree},
	render::{HACK_TEXT, NodeView, NodeViews, display_text, mark_dom, node_dom},
};
use crate::{
	Align, direction,
	edit::{
		model::{Attrs, Fragment, Mark, MarkSet, MarkType, Node, NodeType},
		source,
	},
	extra_digits, html_tokens,
};

/// Positions a section of top-level blocks aims for (about its bytes).
const SECTION_TARGET: usize = 2048;

/// The class of a section of top-level blocks.
pub(super) const SECTION_CLASS: &str = "mde-chunk";

/// One drawing pass: the tree, the UI and the host's views.
pub(super) struct Renderer<'a> {
	/// The descriptions.
	pub tree:    &'a mut Tree,
	/// The UI.
	pub ui:      &'a mut Document,
	/// The host's node views.
	pub views:   &'a mut dyn NodeViews,
	/// Textblocks drawn or redrawn ([`super::DocView::rebuilt`]).
	pub rebuilt: &'a mut u64,
}

impl Renderer<'_> {
	/// Brings description `id` up to date with `node` (`update`): false
	/// when it cannot show it (other markup, a dirty node, a host view
	/// declining).
	pub fn update(&mut self, id: DescId, node: &Node, class: Option<&Rc<Deco>>) -> bool {
		let desc = self.tree.get(id);
		if desc.dirty == Dirty::Node {
			return false;
		}
		let Kind::Node { node: old, custom, class: old_class } = &desc.kind else {
			return false;
		};
		if old.is_text() {
			if !node.is_text() || !old.same_markup(node) || old_class.as_ref() != class {
				return false;
			}
			if old.text() != node.text() {
				let text = display_text(node.text_str(), self.in_code(id));
				let dom = desc.node_dom;
				self.ui.set_text(dom, &text);
			}
			let desc = self.tree.get_mut(id);
			desc.kind = Kind::Node { node: node.clone(), custom: false, class: class.cloned() };
			desc.dirty = Dirty::Not;
			return true;
		}
		if *custom {
			if old.kind() != node.kind() {
				return false;
			}
			let view = NodeView { dom: desc.dom, content_dom: desc.content_dom };
			if !self.views.update(self.ui, &view, node) {
				return false;
			}
		} else if !old.same_markup(node) || (old != node && self.views.claims(node)) {
			// A declined node whose content now is one the host draws goes
			// through `render` anew.
			return false;
		}
		self.update_inner(id, node);
		true
	}

	/// Takes `node` and updates the children (`updateInner`).
	fn update_inner(&mut self, id: DescId, node: &Node) {
		let desc = self.tree.get_mut(id);
		if let Kind::Node { node: n, .. } = &mut desc.kind {
			*n = node.clone();
		}
		if desc.content_dom.is_some() {
			self.update_children(id);
		}
		self.tree.get_mut(id).dirty = Dirty::Not;
	}

	/// Whether text under `id` is code (its textblock holds code).
	fn in_code(&self, id: DescId) -> bool {
		let mut at = self.tree.get(id).parent;
		while let Some(p) = at {
			if let Some(n) = self.tree.node(p) {
				return n.kind().is_code();
			}
			at = self.tree.get(p).parent;
		}
		false
	}

	/// A description of `node` under `parent`, drawn (detached, without
	/// its children: callers update them).
	fn create(
		&mut self,
		parent: DescId,
		node: &Node,
		class: Option<Rc<Deco>>,
		code: bool,
	) -> DescId {
		if node.is_text() {
			let text = display_text(node.text_str(), code);
			let t = self.ui.create_text(&text);
			let dom = match &class {
				Some(deco) => {
					let span = self.ui.create(Tag::Span);
					for c in deco.classes.split_whitespace() {
						self.ui.add_class(span, c);
					}
					match deco.lead {
						Lead::None => {},
						Lead::Chip(color) => {
							let chip = self.ui.create(Tag::Span);
							self.ui.add_class(chip, "chip");
							self.ui.set_attr(chip, "aria-hidden", "true");
							self.ui.style(chip).text(P::Background, &color.to_string());
							self.ui.append(span, chip);
						},
						Lead::Dot => {
							let dot = self.ui.create(Tag::I);
							self.ui.set_attr(dot, "aria-hidden", "true");
							self.ui.append(span, dot);
						},
					}
					self.ui.append(span, t);
					span
				},
				None => t,
			};
			return self.tree.add(Desc {
				kind: Kind::Node { node: node.clone(), custom: false, class },
				parent: Some(parent),
				children: Vec::new(),
				dom,
				content_dom: None,
				node_dom: t,
				dirty: Dirty::Not,
			});
		}
		let (dom, content_dom, custom) = if let Some(view) = self.views.render(self.ui, node) {
			(view.dom, view.content_dom, true)
		} else {
			let (dom, content) = node_dom(self.ui, node);
			self.views.decorate(self.ui, node, dom);
			(dom, content, false)
		};
		self.tree.add(Desc {
			kind: Kind::Node { node: node.clone(), custom, class: None },
			parent: Some(parent),
			children: Vec::new(),
			dom,
			content_dom,
			node_dom: dom,
			dirty: Dirty::Not,
		})
	}

	/// Syncs `id`'s children with its node's content, then its DOM with
	/// them (`updateChildren`).
	pub fn update_children(&mut self, id: DescId) {
		let Some(node) = self.tree.node(id).cloned() else {
			return;
		};
		let code = node.kind().is_code();
		if node.is_textblock() {
			*self.rebuilt += 1;
		}
		let decos = if node.is_textblock() {
			decorations(&node, &mut *self.views)
		} else {
			Vec::new()
		};
		let mut up = Updater::new(self.tree, id, code);
		let mut off = 0;
		for (i, child) in node.content().iter().enumerate() {
			for (piece, class) in pieces(child, off, &decos) {
				up.sync_to_marks(self, piece.marks(), i);
				if !up.find_node_match(self, &piece, class.as_ref(), i)
					&& !up.take_moved(self, &piece, class.as_ref(), i)
					&& !up.update_next_node(self, &piece, class.as_ref(), i)
				{
					up.add_node(self, &piece, class);
				}
			}
			off += child.node_size();
		}
		up.sync_to_marks(self, &MarkSet::none(), 0);
		if node.is_textblock() {
			up.add_textblock_hacks(self);
		}
		up.finish(self);
		if up.changed || self.tree.get(id).dirty == Dirty::Content {
			self.render(id);
		}
		self.patch(id, &node);
	}

	/// Puts `id`'s children's DOM in order in its content (`renderDescs`).
	fn render(&mut self, id: DescId) {
		let desc = self.tree.get(id);
		let Some(content) = desc.content_dom else {
			return;
		};
		if desc.parent.is_none() {
			self.render_doc();
			return;
		}
		let children = desc.children.clone();
		if self
			.tree
			.node(id)
			.is_some_and(|n| n.kind() == NodeType::Table)
			&& let [head, body] = self.ui.children(content)[..]
		{
			// Header rows draw in `thead`, the rest in `tbody`.
			let (heads, rows): (Vec<DescId>, Vec<DescId>) = children.iter().partition(|&&r| {
				self
					.tree
					.node(r)
					.and_then(Node::first_child)
					.is_some_and(|c| c.kind() == NodeType::TableHeader)
			});
			self.sync_descs(head, &heads);
			self.sync_descs(body, &rows);
			return;
		}
		self.sync_descs(content, &children);
	}

	/// Makes `descs`' DOM the children of `container`, in order, and the
	/// marks' contents theirs.
	fn sync_descs(&mut self, container: NodeId, descs: &[DescId]) {
		let doms: Vec<NodeId> = descs.iter().map(|&d| self.tree.get(d).dom).collect();
		self.sync_doms(container, &doms);
		for &d in descs {
			let desc = self.tree.get(d);
			if let (Kind::Mark(_), Some(content)) = (&desc.kind, desc.content_dom) {
				let children = desc.children.clone();
				self.sync_descs(content, &children);
			}
		}
	}

	/// Makes `doms` the children of `container` (generated pseudo-element
	/// children stay): what is there and wanted stays, the rest moves in;
	/// strays leave (freed unless a description still owns them). Whether
	/// anything changed.
	///
	/// A child wanted later is moved past, never stripped: freeing a section
	/// that the reordered blocks still need would free their DOM with it.
	fn sync_doms(&mut self, container: NodeId, doms: &[NodeId]) -> bool {
		let mut pending: HashSet<NodeId> = doms.iter().copied().collect();
		let mut written = false;
		let mut at = 0;
		for &dom in doms {
			// A repeat is already in place; a freed node cannot be placed.
			if !pending.remove(&dom) || !self.ui.contains(dom) {
				continue;
			}
			let before = loop {
				let Some(&cur) = self.ui.children(container).get(at) else {
					break None;
				};
				match self.ui.node(cur).pseudo {
					_ if cur == dom => break Some(cur),
					Some(stencil_ui::css::PseudoElement::After) => break Some(cur),
					Some(_) => at += 1,
					None if pending.contains(&cur) => break Some(cur),
					None => {
						self.strip(cur);
						written = true;
					},
				}
			};
			if before != Some(dom) {
				self.ui.insert_before(container, dom, before);
				written = true;
			}
			at += 1;
		}
		while let Some(&c) = self.ui.children(container).get(at) {
			if self.ui.node(c).pseudo.is_some() {
				at += 1;
			} else {
				self.strip(c);
				written = true;
			}
		}
		written
	}

	/// Takes stray `dom` out: detached while a description owns it (it is
	/// drawn elsewhere), else freed.
	fn strip(&mut self, dom: NodeId) {
		if self.tree.get_desc(dom).is_some() {
			self.ui.detach(dom);
		} else {
			self.ui.remove(dom);
		}
	}

	/// Puts the top-level blocks' DOM in order: each stays in its section,
	/// new ones join the section of the block before them (the first
	/// section's at the start), sections grown past twice the target split,
	/// emptied ones go.
	fn render_doc(&mut self) {
		let root = self.tree.root;
		let root_dom = self.tree.get(root).dom;
		let children = self.tree.get(root).children.clone();
		let mut plan: Vec<(Option<NodeId>, Vec<DescId>)> = Vec::new();
		let mut used = HashSet::default();
		for c in children {
			let dom = self.tree.get(c).dom;
			let section = self
				.ui
				.parent(dom)
				.filter(|&s| self.ui.parent(s) == Some(root_dom) && self.tree.get_desc(s).is_none());
			let last = plan.last().map(|l| l.0);
			// A section seen before (out of order) does not count: the block
			// moves.
			let section = section.filter(|s| last == Some(Some(*s)) || !used.contains(s));
			match (section, last, plan.last_mut()) {
				(Some(s), Some(Some(cur)), Some(l)) if cur == s => l.1.push(c),
				(Some(s), Some(None), Some(l)) => {
					used.insert(s);
					l.0 = Some(s);
					l.1.push(c);
				},
				(None, _, Some(l)) => l.1.push(c),
				(section, ..) => {
					if let Some(s) = section {
						used.insert(s);
					}
					plan.push((section, vec![c]));
				},
			}
		}
		// Split what grew too big; new sections for new blocks.
		let mut sections: Vec<(NodeId, Vec<DescId>, bool)> = Vec::new();
		for (section, list) in plan {
			let total: usize = list.iter().map(|&d| self.tree.size(d)).sum();
			let parts = if total > 2 * SECTION_TARGET {
				self.split(list)
			} else {
				vec![list]
			};
			for (k, part) in parts.into_iter().enumerate() {
				if let Some(s) = section.filter(|_| k == 0) {
					sections.push((s, part, false));
				} else {
					let s = self.ui.create(Tag::Section);
					self.ui.add_class(s, SECTION_CLASS);
					self.ui.style(s).set(P::ContentVisibility, Keyword::Auto);
					sections.push((s, part, true));
				}
			}
		}
		let doms: Vec<NodeId> = sections.iter().map(|s| s.0).collect();
		self.sync_doms(root_dom, &doms);
		for (s, list, fresh) in sections {
			if self.sync_descs_changed(s, &list) || fresh {
				let height: f32 = list
					.iter()
					.filter_map(|&d| self.tree.node(d))
					.map(estimate)
					.sum();
				self
					.ui
					.style(s)
					.set(P::ContainIntrinsicHeight, Value::Remembered(Some(Length::Px(height.round()))));
			}
		}
	}

	/// [`Self::sync_descs`] reporting whether the container's children
	/// changed.
	fn sync_descs_changed(&mut self, container: NodeId, descs: &[DescId]) -> bool {
		let doms: Vec<NodeId> = descs.iter().map(|&d| self.tree.get(d).dom).collect();
		self.sync_doms(container, &doms)
	}

	/// `list` cut into runs of about [`SECTION_TARGET`] positions.
	fn split(&self, list: Vec<DescId>) -> Vec<Vec<DescId>> {
		let mut parts = Vec::new();
		let mut cur = Vec::new();
		let mut size = 0;
		for d in list {
			size += self.tree.size(d);
			cur.push(d);
			if size >= SECTION_TARGET {
				parts.push(std::mem::take(&mut cur));
				size = 0;
			}
		}
		if !cur.is_empty() {
			parts.push(cur);
		}
		parts
	}

	/// What a default-drawn node's DOM takes from its children and
	/// position: a list's `tasks` and `rtl` classes, item numbers
	/// (stencil-ui numbers markers from 1 and ignores `start`) and room for
	/// numbers of several digits, a tight item's leading paragraph margin,
	/// table cells' alignment.
	fn patch(&mut self, id: DescId, node: &Node) {
		let desc = self.tree.get(id);
		if matches!(desc.kind, Kind::Node { custom: true, .. }) {
			return;
		}
		let dom = desc.dom;
		let children = desc.children.clone();
		match node.attrs() {
			Attrs::BulletList { tight, .. } | Attrs::OrderedList { tight, .. } => {
				let tight = *tight;
				let tasks = node
					.content()
					.iter()
					.any(|li| li.attrs().checked().is_some());
				self.ui.toggle_class(dom, "tasks", tasks);
				let rtl = direction::node(node).unwrap_or(false);
				self.ui.toggle_class(dom, "rtl", rtl);
				let first = match node.attrs() {
					Attrs::OrderedList { start, .. } => Some(*start),
					_ => None,
				};
				// The sheet (theme-geist's doc.css) turns this into padding, not
				// the reader's margin: the list's box, which a selected block
				// shows, keeps holding its numbers. Skins with their own hang
				// ignore it. Set at 0 too, or a nested list would inherit it.
				if let Some(n) = first {
					let extra = extra_digits(u64::from(n), children.len()).unwrap_or(0);
					self
						.ui
						.style(dom)
						.var("--ol-digits", Length::Ch(extra as f32));
				}
				let start = first.filter(|&n| n != 1);
				for (k, &li) in children.iter().enumerate() {
					if matches!(self.tree.get(li).kind, Kind::Node { custom: true, .. }) {
						continue;
					}
					let li_dom = self.tree.get(li).dom;
					match start {
						Some(n) => {
							let marker = format!("\"{}. \"", u64::from(n) + k as u64);
							self.ui.style(li_dom).text(P::ListStyleType, &marker);
						},
						None => {
							self.ui.style(li_dom).clear(P::ListStyleType);
						},
					}
					let kids = self.tree.get(li).children.clone();
					for (j, &c) in kids.iter().enumerate() {
						let desc = self.tree.get(c);
						let Kind::Node { node, custom: false, .. } = &desc.kind else {
							continue;
						};
						if node.kind() != NodeType::Paragraph {
							continue;
						}
						let p = desc.dom;
						if j == 0 && tight {
							self.ui.style(p).text(P::Margin, "0");
						} else {
							self.ui.style(p).clear(P::Margin);
						}
					}
				}
			},
			Attrs::Table(align) => {
				for &row in &children {
					let cells = self.tree.get(row).children.clone();
					for (k, &cell) in cells.iter().enumerate() {
						let cell_dom = self.tree.get(cell).dom;
						match align.get(k) {
							Some(Align::Center) => {
								self.ui.style(cell_dom).text(P::TextAlign, "center");
							},
							Some(Align::Right) => {
								self.ui.style(cell_dom).text(P::TextAlign, "right");
							},
							_ => {
								self.ui.style(cell_dom).clear(P::TextAlign);
							},
						}
					}
				}
			},
			_ => {},
		}
	}
}

/// A rough height (px) of `node` before it is laid out: a section's
/// `contain-intrinsic-height` until its size is known.
fn estimate(node: &Node) -> f32 {
	let lines = |n: &Node| (n.content().size() / 90 + 1) as f32;
	match node.kind() {
		NodeType::Heading => 22.0 * lines(node) + 34.0,
		NodeType::Paragraph => 22.4 * lines(node) + 14.0,
		NodeType::CodeBlock | NodeType::FrontMatter => {
			let rows =
				xutf::UnitSet::new(b"\n").count::<xutf::Utf8>(node.text_content().as_bytes()) + 1;
			20.0 * rows as f32 + 48.0
		},
		NodeType::HtmlBlock => {
			let rows =
				xutf::UnitSet::new(b"\n").count::<xutf::Utf8>(node.text_content().as_bytes()) + 1;
			24.0 * rows as f32 + 14.0
		},
		NodeType::Table => 34.0 * node.child_count() as f32 + 18.0,
		NodeType::HorizontalRule => 33.0,
		NodeType::MathBlock => 60.0,
		_ if node.is_textblock() => 22.4 * lines(node),
		_ => node.content().iter().map(estimate).sum::<f32>() + 14.0,
	}
}

/// The decorations of textblock `node`'s text, by offset in its content
/// (sorted, disjoint): raw HTML's markup colored as the read-only renderer
/// colors it ([`html_tokens`]), in an HTML block and in html-marked text; a
/// code block's highlights from the host; elsewhere what the read-only
/// renderer draws over plain text: hex color swatches (in prose and as
/// whole code spans) and a body cell's severity pill; and `[[wikilinks]]`
/// outside links ([`wiki_decorations`]).
fn decorations(node: &Node, views: &mut dyn NodeViews) -> Vec<(Range<usize>, Rc<Deco>)> {
	if node.kind() == NodeType::HtmlBlock {
		let mut out = Vec::new();
		html_decorations(&node.text_content(), 0, &mut out);
		return out;
	}
	if node.kind().is_code() {
		return views
			.highlights(node)
			.into_iter()
			.map(|h| (h.range, Rc::new(Deco { classes: h.class, lead: Lead::None })))
			.collect();
	}
	let mut out = Vec::new();
	if let Some(level) = source::severity(node) {
		let classes = Rc::from(format!("sev {}", level.class()));
		out.push((0..node.content().size(), Rc::new(Deco { classes, lead: Lead::Dot })));
		return out;
	}
	for (child, off, _) in node.content().iter_offsets() {
		if !child.is_text() {
			continue;
		}
		if child.marks().has(MarkType::Html) {
			html_decorations(child.text_str(), off, &mut out);
		} else if child.marks().has(MarkType::Math) {
			math_decorations(child.text_str(), off, &mut out);
		} else if direction::linked_location(child) {
			let deco = Deco { classes: Rc::from("md-loc"), lead: Lead::None };
			out.push((off..off + child.node_size(), Rc::new(deco)));
		} else if let Some(color) = source::code_swatch_of(child) {
			let deco = Deco { classes: Rc::from(""), lead: Lead::Chip(color) };
			out.push((off..off + child.node_size(), Rc::new(deco)));
		} else if !child.marks().has(MarkType::Code) {
			let text = child.text_str();
			let links = if child.marks().has(MarkType::Link) {
				Vec::new()
			} else {
				source::wikilinks(text)
			};
			let mut own = Vec::new();
			wiki_decorations(&links, off, &mut own);
			for (range, color) in source::swatches(text) {
				if links
					.iter()
					.any(|l| l.range.start < range.end && range.start < l.range.end)
				{
					continue;
				}
				let deco = Deco { classes: Rc::from("swatch"), lead: Lead::Chip(color) };
				own.push((off + range.start..off + range.end, Rc::new(deco)));
			}
			own.sort_by_key(|(range, _)| range.start);
			out.extend(own);
		}
	}
	out
}

/// Appends the pieces of `links` (at `off` in their textblock's content):
/// the brackets as `span.wl-br`, what sits between them as
/// `span.wikilink`, the part a click opens.
fn wiki_decorations(
	links: &[source::WikiLink],
	off: usize,
	out: &mut Vec<(Range<usize>, Rc<Deco>)>,
) {
	if links.is_empty() {
		return;
	}
	let deco = |class: &str| Rc::new(Deco { classes: Rc::from(class), lead: Lead::None });
	let (bracket, name) = (deco("wl-br"), deco("wikilink"));
	for link in links {
		let (start, end) = (off + link.range.start, off + link.range.end);
		out.push((start..start + 2, Rc::clone(&bracket)));
		out.push((start + 2..end - 2, Rc::clone(&name)));
		out.push((end - 2..end, Rc::clone(&bracket)));
	}
}

/// Appends the `span.tk-*` decorations of raw HTML `raw` (at `off` in its
/// textblock's content): one per piece of markup.
fn html_decorations(raw: &str, off: usize, out: &mut Vec<(Range<usize>, Rc<Deco>)>) {
	let mut at = off;
	html_tokens(raw, |token, text| {
		if let Some(class) = token.class() {
			let deco = Deco { classes: Rc::from(class), lead: Lead::None };
			out.push((at..at + text.len(), Rc::new(deco)));
		}
		at += text.len();
	});
}

/// Dims the leading and trailing `$$` delimiters of revealed math text `raw`
/// (at `off` in its textblock's content).
fn math_decorations(raw: &str, off: usize, out: &mut Vec<(Range<usize>, Rc<Deco>)>) {
	let delim = || Rc::new(Deco { classes: Rc::from("md-math-delim"), lead: Lead::None });
	if raw == "$$" {
		out.push((off..off + 2, delim()));
		return;
	}
	if raw.starts_with("$$") {
		out.push((off..off + 2, delim()));
	}
	if raw.len() >= 4 && raw.ends_with("$$") {
		out.push((off + raw.len() - 2..off + raw.len(), delim()));
	}
}

/// `child` (at `off` in its parent's content) in the pieces `decos` cut it
/// into (inline decorations splitting text nodes, as in `iterDeco`): each
/// piece and its decoration.
fn pieces(
	child: &Node,
	off: usize,
	decos: &[(Range<usize>, Rc<Deco>)],
) -> SmallVec<[(Node, Option<Rc<Deco>>); 1]> {
	let len = child.node_size();
	if !child.is_text() || decos.is_empty() {
		return smallvec![(child.clone(), None)];
	}
	let text = child.text_str();
	let mut out = SmallVec::new();
	let mut at = 0;
	let floor = |i: usize| text.floor_char_boundary(i.min(len));
	for (range, deco) in decos {
		let start = floor(range.start.saturating_sub(off));
		let end = floor(range.end.saturating_sub(off));
		if end <= at || start >= len {
			continue;
		}
		let start = start.max(at);
		if start > at {
			out.push((child.cut(at, start), None));
		}
		out.push((child.cut(start, end), Some(Rc::clone(deco))));
		at = end;
	}
	if at < len {
		out.push((child.cut(at, len), None));
	}
	out
}

/// The unchanged run at the end of a node's content: descriptions whose
/// node is the very node at the same index from the end (`preMatch`).
struct PreMatch {
	/// The content index where the matched run starts.
	index:   usize,
	/// Matched descriptions and their content index.
	matched: HashMap<DescId, usize>,
	/// The matched descriptions, in order.
	matches: Vec<DescId>,
}

impl PreMatch {
	/// The pre-match of `parent`'s children against its node's content.
	fn new(tree: &Tree, parent: DescId) -> Self {
		let content = tree
			.node(parent)
			.map_or_else(Fragment::empty, |n| n.content().clone());
		let mut cur = parent;
		let mut desc_i = tree.get(cur).children.len();
		let mut f_i = content.child_count();
		let mut matched = HashMap::default();
		let mut matches = Vec::new();
		'outer: while f_i > 0 {
			let desc = loop {
				if desc_i > 0 {
					let next = tree.get(cur).children[desc_i - 1];
					if tree.is_mark(next) {
						cur = next;
						desc_i = tree.get(next).children.len();
					} else {
						desc_i -= 1;
						break next;
					}
				} else if cur == parent {
					break 'outer;
				} else {
					let up = tree.get(cur).parent.unwrap_or(parent);
					desc_i = tree
						.get(up)
						.children
						.iter()
						.position(|&c| c == cur)
						.unwrap_or(0);
					cur = up;
				}
			};
			let Some(node) = tree.node(desc) else {
				continue;
			};
			if !node.ptr_eq(content.child(f_i - 1)) {
				break;
			}
			f_i -= 1;
			matched.insert(desc, f_i);
			matches.push(desc);
		}
		matches.reverse();
		Self { index: f_i, matched, matches }
	}
}

/// A node's identity (its shared allocation): equal for the very same
/// node, whatever position it moved to.
fn ident(node: &Node) -> usize {
	std::ptr::from_ref(node.attrs()).addr()
}

/// Walks a node's old children while its content is drawn
/// (`ViewTreeUpdater`).
///
/// Beyond `prosemirror-view`'s matching, a node that moved among its siblings
/// (a dragged block, a reordered list item: the same node, deleted at one
/// index and inserted at another) keeps its description and DOM: one
/// skipped over while matching is set aside while the new content still
/// holds it, and one further on is taken from there.
struct Updater {
	/// The description children are matched in (the node, or a mark in
	/// it).
	top:     DescId,
	/// The next child of `top` to match.
	index:   usize,
	/// Outer tops and the index to resume at, one per open mark.
	stack:   Vec<(DescId, usize)>,
	/// Whether any child changed.
	changed: bool,
	/// The unchanged run at the end.
	pre:     PreMatch,
	/// Text under it is code.
	code:    bool,
	/// The node's content.
	content: Fragment,
	/// The identities of the content's children (built on first need).
	wanted:  Option<HashSet<usize>>,
	/// Direct children skipped over that the content still holds, by
	/// identity.
	stash:   HashMap<usize, DescId>,
	/// The direct children ahead of the index when first needed, by
	/// identity.
	later:   Option<HashMap<usize, DescId>>,
}

impl Updater {
	/// An updater of `top`'s children.
	fn new(tree: &Tree, top: DescId, code: bool) -> Self {
		let content = tree
			.node(top)
			.map_or_else(Fragment::empty, |n| n.content().clone());
		Self {
			top,
			index: 0,
			stack: Vec::new(),
			changed: false,
			pre: PreMatch::new(tree, top),
			code,
			content,
			wanted: None,
			stash: HashMap::default(),
			later: None,
		}
	}

	/// Destroys `top`'s children `start..end`, setting aside the node
	/// descriptions directly in the node whose nodes its content still
	/// holds (moved ones).
	fn destroy_between(&mut self, r: &mut Renderer<'_>, start: usize, end: usize) {
		if start == end {
			return;
		}
		let gone: Vec<DescId> = r
			.tree
			.get_mut(self.top)
			.children
			.drain(start..end)
			.collect();
		for d in gone {
			let moved = self.stack.is_empty()
				&& r.tree.get(d).dirty == Dirty::Not
				&& r.tree.node(d).is_some_and(|n| {
					let content = &self.content;
					self
						.wanted
						.get_or_insert_with(|| content.iter().map(ident).collect())
						.contains(&ident(n))
				});
			if moved && let Some(n) = r.tree.node(d) {
				let key = ident(n);
				if let Some(old) = self.stash.insert(key, d) {
					r.tree.destroy(old);
				}
			} else {
				r.tree.destroy(d);
			}
		}
		self.changed = true;
	}

	/// Moves the description of `node` (the very node) to the current
	/// index when it was set aside or sits further on, unless it is
	/// pre-matched to another index.
	fn take_moved(
		&mut self,
		r: &mut Renderer<'_>,
		node: &Node,
		class: Option<&Rc<Deco>>,
		index: usize,
	) -> bool {
		if !self.stack.is_empty() {
			return false;
		}
		let key = ident(node);
		let found = if let Some(d) = self.stash.remove(&key) {
			Some(d)
		} else {
			let (tree, from, top) = (&*r.tree, self.index, self.top);
			let later = self.later.get_or_insert_with(|| {
				tree.get(top).children[from..]
					.iter()
					.filter_map(|&c| tree.node(c).map(|n| (ident(n), c)))
					.collect()
			});
			later.get(&key).copied().and_then(|d| {
				if self.pre.matched.get(&d).is_some_and(|&i| i != index) {
					return None;
				}
				let children = &mut r.tree.get_mut(self.top).children;
				let j = children[self.index..].iter().position(|&c| c == d)? + self.index;
				children.remove(j);
				Some(d)
			})
		};
		let Some(d) = found else {
			return false;
		};
		if !Self::matches_node(r.tree, d, node, class) {
			r.tree.destroy(d);
			self.changed = true;
			return false;
		}
		r.tree.get_mut(d).parent = Some(self.top);
		r.tree.get_mut(self.top).children.insert(self.index, d);
		self.index += 1;
		self.changed = true;
		true
	}

	/// Destroys what is left: the children past the index and the ones set
	/// aside but not used.
	fn finish(&mut self, r: &mut Renderer<'_>) {
		self.destroy_rest(r);
		for (_, d) in self.stash.drain() {
			r.tree.destroy(d);
		}
	}

	/// Destroys `top`'s children from the current index on.
	fn destroy_rest(&mut self, r: &mut Renderer<'_>) {
		let len = r.tree.get(self.top).children.len();
		self.destroy_between(r, self.index, len);
	}

	/// Whether `id` is a current description of `mark`.
	fn matches_mark(tree: &Tree, id: DescId, mark: &Mark) -> bool {
		let desc = tree.get(id);
		desc.dirty != Dirty::Node && matches!(&desc.kind, Kind::Mark(m) if m == mark)
	}

	/// Opens and closes mark descriptions so the next node sits inside
	/// exactly `marks`, reusing the ones there (`syncToMarks`).
	fn sync_to_marks(&mut self, r: &mut Renderer<'_>, marks: &MarkSet, parent_index: usize) {
		let marks = marks.as_slice();
		let mut depth = self.stack.len();
		let mut keep = 0;
		let max_keep = depth.min(marks.len());
		while keep < max_keep {
			let level = if keep == depth - 1 {
				self.top
			} else {
				self.stack[keep + 1].0
			};
			if !Self::matches_mark(r.tree, level, &marks[keep]) {
				break;
			}
			keep += 1;
		}
		while keep < depth {
			self.destroy_rest(r);
			r.tree.get_mut(self.top).dirty = Dirty::Not;
			let (top, index) = self.stack.pop().unwrap_or((self.top, self.index));
			self.top = top;
			self.index = index;
			depth -= 1;
		}
		while depth < marks.len() {
			self.stack.push((self.top, self.index + 1));
			let len = r.tree.get(self.top).children.len();
			let scan_to = if parent_index < self.pre.index {
				(self.index + 3).min(len)
			} else {
				len
			};
			let found = (self.index..scan_to)
				.find(|&i| Self::matches_mark(r.tree, r.tree.get(self.top).children[i], &marks[depth]));
			if let Some(found) = found {
				if found > self.index {
					self.destroy_between(r, self.index, found);
				}
				self.top = r.tree.get(self.top).children[self.index];
			} else {
				let dom = mark_dom(r.ui, &marks[depth]);
				let mark = r.tree.add(Desc {
					kind: Kind::Mark(marks[depth].clone()),
					parent: Some(self.top),
					children: Vec::new(),
					dom,
					content_dom: Some(dom),
					node_dom: dom,
					dirty: Dirty::Not,
				});
				r.tree.get_mut(self.top).children.insert(self.index, mark);
				self.top = mark;
				self.changed = true;
			}
			self.index = 0;
			depth += 1;
		}
	}

	/// Whether `id` shows `node` (with `class`) as it is (`matchesNode`).
	fn matches_node(tree: &Tree, id: DescId, node: &Node, class: Option<&Rc<Deco>>) -> bool {
		let desc = tree.get(id);
		desc.dirty == Dirty::Not
			&& matches!(&desc.kind, Kind::Node { node: n, class: c, .. } if n == node && c.as_ref() == class)
	}

	/// Skips over a description already showing `node`, destroying the
	/// ones before it (`findNodeMatch`).
	fn find_node_match(
		&mut self,
		r: &mut Renderer<'_>,
		node: &Node,
		class: Option<&Rc<Deco>>,
		index: usize,
	) -> bool {
		let children = &r.tree.get(self.top).children;
		let found = if index >= self.pre.index {
			let target = self.pre.matches[index - self.pre.index];
			// A pre-matched description destroyed meanwhile (dropped with
			// a mark closed before it) no longer matches.
			if r.tree.alive(target)
				&& r.tree.get(target).parent == Some(self.top)
				&& Self::matches_node(r.tree, target, node, class)
			{
				children[self.index..]
					.iter()
					.position(|&c| c == target)
					.map(|k| k + self.index)
			} else {
				None
			}
		} else {
			let end = children.len().min(self.index + 5);
			(self.index..end).find(|&i| {
				let child = children[i];
				Self::matches_node(r.tree, child, node, class) && !self.pre.matched.contains_key(&child)
			})
		};
		let Some(found) = found else {
			return false;
		};
		self.destroy_between(r, self.index, found);
		self.index += 1;
		true
	}

	/// Updates the next node description to show `node`, unless it is
	/// pre-matched to another node (`updateNextNode`), or moves its
	/// children into a new description when only the markup changed
	/// (`recreateWrapper`).
	fn update_next_node(
		&mut self,
		r: &mut Renderer<'_>,
		node: &Node,
		class: Option<&Rc<Deco>>,
		index: usize,
	) -> bool {
		let len = r.tree.get(self.top).children.len();
		for i in self.index..len {
			let next = r.tree.get(self.top).children[i];
			if r.tree.node(next).is_none() {
				continue;
			}
			if let Some(&pre) = self.pre.matched.get(&next)
				&& pre != index
			{
				return false;
			}
			let dom = r.tree.get(next).dom;
			if r.update(next, node, class) {
				self.destroy_between(r, self.index, i);
				if r.tree.get(next).dom != dom {
					self.changed = true;
				}
				self.index += 1;
				return true;
			}
			if let Some(updated) = self.recreate_wrapper(r, next, node, class) {
				self.destroy_between(r, self.index, i);
				r.tree.get_mut(self.top).children[self.index] = updated;
				if r.tree.get(updated).content_dom.is_some() {
					r.tree.get_mut(updated).dirty = Dirty::Content;
					r.update_children(updated);
					r.tree.get_mut(updated).dirty = Dirty::Not;
				}
				self.changed = true;
				self.index += 1;
				return true;
			}
			break;
		}
		false
	}

	/// A new description of `node` holding `next`'s children, when `next`
	/// shows the same content under other markup.
	fn recreate_wrapper(
		&self,
		r: &mut Renderer<'_>,
		next: DescId,
		node: &Node,
		class: Option<&Rc<Deco>>,
	) -> Option<DescId> {
		let desc = r.tree.get(next);
		let old = r.tree.node(next)?;
		if desc.dirty != Dirty::Not
			|| node.is_atom()
			|| desc.children.is_empty()
			|| old.content() != node.content()
			|| class.is_some()
		{
			return None;
		}
		let wrapper = r.create(self.top, node, None, self.code);
		if r.tree.get(wrapper).content_dom.is_none() {
			let dom = r.tree.get(wrapper).dom;
			r.tree.destroy(wrapper);
			r.ui.remove(dom);
			return None;
		}
		let children = std::mem::take(&mut r.tree.get_mut(next).children);
		for &c in &children {
			r.tree.get_mut(c).parent = Some(wrapper);
		}
		r.tree.get_mut(wrapper).children = children;
		r.tree.destroy(next);
		Some(wrapper)
	}

	/// Draws `node` anew at the current index (`addNode`).
	fn add_node(&mut self, r: &mut Renderer<'_>, node: &Node, class: Option<Rc<Deco>>) {
		let desc = r.create(self.top, node, class, self.code);
		if r.tree.get(desc).content_dom.is_some() {
			r.update_children(desc);
		}
		r.tree.get_mut(self.top).children.insert(self.index, desc);
		self.index += 1;
		self.changed = true;
	}

	/// Ends a textblock with the zero-width hack when it is empty or its
	/// last child is not text, or text ending in a line break, so the
	/// caret has a line in the block's font (`addTextblockHacks`).
	fn add_textblock_hacks(&mut self, r: &mut Renderer<'_>) {
		let mut last = self
			.index
			.checked_sub(1)
			.map(|i| r.tree.get(self.top).children[i]);
		while let Some(l) = last
			&& r.tree.is_mark(l)
		{
			last = r.tree.get(l).children.last().copied();
		}
		let needs = last.is_none_or(|l| {
			r.tree
				.node(l)
				.is_none_or(|n| !n.is_text() || n.text_str().ends_with('\n'))
		});
		if !needs {
			return;
		}
		let children = &r.tree.get(self.top).children;
		if let Some(&next) = children.get(self.index)
			&& r.tree.is_hack(next)
			&& r.tree.get(next).dirty == Dirty::Not
		{
			self.index += 1;
			return;
		}
		let dom = r.ui.create_text(HACK_TEXT);
		let hack = r.tree.add(Desc {
			kind: Kind::Hack,
			parent: Some(self.top),
			children: Vec::new(),
			dom,
			content_dom: None,
			node_dom: dom,
			dirty: Dirty::Not,
		});
		r.tree.get_mut(self.top).children.insert(self.index, hack);
		self.index += 1;
		self.changed = true;
	}
}

//! Surface blocks: the hosts of surfaces' `main` regions drawn in their anchor
//! rows' places, their copies in mirrors, the overlay layer and the cover.

use super::*;

/// What the cover ([`Grid::cover`], a screen-mode surface) does over the
/// grid ([`Grid::set_cover`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cover {
	/// No screen surface: the cover takes no room, the grid shows.
	#[default]
	Off,
	/// A screen surface getting ready: the cover is laid out unseen and
	/// takes no pointer (its surface fills and scrolls to where it opens),
	/// while the grid still shows.
	Warming,
	/// The cover shows, the grid (cells, blocks, dock and layer) hidden.
	On,
}

impl Grid {
	/// Mounts a mirror of the grid's cells into `parent`: an `aria-hidden`
	/// `.tv-mirror` painting what the grid shows (not its cursor), inset by
	/// the grid's padding, at the grid's cell size; scale it with a
	/// transform. It repaints with the grid until [`Grid::unmirror`]. While
	/// the grid is covered ([`Grid::set_cover`]) it shows only its copy of
	/// the cover ([`Grid::mirror_cover`]).
	pub fn mirror(&mut self, doc: &mut Document, parent: NodeId) -> NodeId {
		let padding = self.options.padding;
		let node = doc.create(Tag::Div);
		doc.append(parent, node);
		ui!(patch doc, node => <div class="tv-mirror" aria-hidden="true"/>);
		doc.set_style(
			node,
			InlineStyle::new()
				.with(P::Left, padding.x)
				.with(P::Top, padding.y),
		);
		let covered = doc.has_class(self.root, "covered");
		doc.toggle_class(node, "covered", covered);
		doc.set_painted(node, Mirror(self.drawn.rows_el));
		self.drawn.mirrors.push(node);
		node
	}

	/// Removes mirror `node` ([`Grid::mirror`]).
	pub fn unmirror(&mut self, doc: &mut Document, node: NodeId) {
		if let Some(at) = self.drawn.mirrors.iter().position(|&m| m == node) {
			self.drawn.mirrors.swap_remove(at);
			doc.remove(node);
			for block in &mut self.surfaces.blocks {
				block.copies.retain(|&(mirror, _)| mirror != node);
			}
		}
	}

	/// The host element of surface `key`'s `main` region, created on first
	/// use: a `.tv-block` the grid draws in the surface's anchor row's
	/// place at the host's natural height (the grid sets its width and top,
	/// and hides it while the anchor is not on the main screen). Hosts
	/// mount the surface's view into it, then [`Grid::draw`] measures it.
	pub fn block(&mut self, doc: &mut Document, key: SurfaceId) -> NodeId {
		if let Some(block) = self.surfaces.blocks.iter().find(|b| b.key == key) {
			return block.el;
		}
		let parent = self.surfaces.blocks_el;
		let el = doc.create(Tag::Div);
		doc.append(parent, el);
		ui!(patch doc, el => <div class="tv-block gone"/>);
		self.surfaces.blocks.push(Block {
			key,
			el,
			copies: Vec::new(),
			shown: None,
			height: f32::NAN,
			marks: Vec::new(),
		});
		el
	}

	/// Sets the landmarks of surface `key`'s block, top to bottom: from the
	/// next [`Grid::draw`] the track shows each as a tick. Nothing without
	/// a block for `key`.
	pub fn set_marks(&mut self, key: SurfaceId, marks: Vec<Mark>) {
		if let Some(block) = self.surfaces.blocks.iter_mut().find(|b| b.key == key) {
			block.marks = marks;
		}
	}

	/// Whether a block has landmarks ([`Grid::set_marks`]): a chat with a
	/// prompt, whose replies [`Grid::scroll_to_reply`] goes to.
	pub fn has_marks(&self) -> bool {
		self.surfaces.blocks.iter().any(|b| !b.marks.is_empty())
	}

	/// Mirror `mirror`'s copy of surface `key`'s block host (a thumbnail's
	/// view of the surface mounts here), created on first use; `None` when
	/// `mirror` is not one of this grid's mirrors or the surface has no
	/// block.
	pub fn mirror_block(
		&mut self,
		doc: &mut Document,
		mirror: NodeId,
		key: SurfaceId,
	) -> Option<NodeId> {
		if !self.drawn.mirrors.contains(&mirror) {
			return None;
		}
		let block = self.surfaces.blocks.iter_mut().find(|b| b.key == key)?;
		if let Some(&(_, el)) = block.copies.iter().find(|(m, _)| *m == mirror) {
			return Some(el);
		}
		// Placed where the block was last drawn: the next draw moves it
		// only when the block moves.
		let el = doc.create(Tag::Div);
		doc.append(mirror, el);
		ui!(patch doc, el => <div class="tv-block gone"/>);
		if let Some((top, _)) = block.shown {
			doc.remove_class(el, "gone");
			place_block(doc, el, top);
		}
		block.copies.push((mirror, el));
		Some(el)
	}

	/// Mirror `mirror`'s copy of the cover ([`Grid::cover`]: a thumbnail's
	/// views of screen-mode surfaces mount here), created on first use and
	/// shown while the grid is covered; `None` when `mirror` is not one of
	/// this grid's mirrors.
	pub fn mirror_cover(&mut self, doc: &mut Document, mirror: NodeId) -> Option<NodeId> {
		if !self.drawn.mirrors.contains(&mirror) {
			return None;
		}
		if let Some(&el) = doc
			.children(mirror)
			.iter()
			.find(|&&node| doc.has_class(node, "tv-cover"))
		{
			return Some(el);
		}
		// Inset like the cover: the mirror already starts past the padding.
		let padding = self.options.padding;
		let el = doc.create(Tag::Div);
		doc.append(mirror, el);
		ui!(patch doc, el => <div class="tv-cover"/>);
		doc.set_style(
			el,
			InlineStyle::new()
				.with(P::Left, 0.0)
				.with(P::Top, 0.0)
				.with(P::Right, padding.x)
				.with(P::Bottom, padding.y),
		);
		Some(el)
	}

	/// Removes surface `key`'s block and its mirror copies (the surface is
	/// gone); hosts unmount its views first.
	pub fn drop_block(&mut self, doc: &mut Document, key: SurfaceId) {
		if let Some(at) = self.surfaces.blocks.iter().position(|b| b.key == key) {
			let block = self.surfaces.blocks.swap_remove(at);
			for (_, el) in block.copies {
				doc.remove(el);
			}
			doc.remove(block.el);
			if self.view.spot.is_some_and(|hold| hold.key == key) {
				self.view.spot = None;
			}
		}
	}

	/// The surfaces that have a block.
	pub fn block_keys(&self) -> impl Iterator<Item = SurfaceId> + '_ {
		self.surfaces.blocks.iter().map(|b| b.key)
	}

	/// `.tv-layer`: inline surface overlays mount here, over the whole pane
	/// (`pointer-events:none`; overlays take them back). Hidden while
	/// covered, with the rest of the grid.
	pub const fn layer(&self) -> NodeId {
		self.surfaces.layer
	}

	/// `.tv-cover`: a screen-mode surface mounts here, overlays included;
	/// it covers the pane (grid, blocks, dock and layer) while
	/// [`Grid::set_cover`] says so.
	pub const fn cover(&self) -> NodeId {
		self.surfaces.cover
	}

	/// The grid's mirrors ([`Grid::mirror`]), which hosts copy the views
	/// of surfaces mounted later into.
	pub fn mirrors(&self) -> &[NodeId] {
		&self.drawn.mirrors
	}

	/// Shows the cover (a screen-mode surface) over the grid, the grid, or
	/// the grid with the cover laid out unseen over it ([`Cover`]). Mirrors
	/// show their copy of the cover only while it is [`Cover::On`].
	pub fn set_cover(&mut self, doc: &mut Document, cover: Cover) {
		let on = cover == Cover::On;
		doc.toggle_class(self.root, "covered", on);
		doc.toggle_class(self.root, "warming", cover == Cover::Warming);
		for &mirror in &self.drawn.mirrors {
			if doc.contains(mirror) {
				doc.toggle_class(mirror, "covered", on);
			}
		}
	}

	/// The part of surface `key`'s block drawn in the pane (the viewport and
	/// what runs on under the dock), as (top, bottom) px from
	/// the block's top (a view's virtualization window); `None` while the
	/// block is not laid out.
	pub fn block_view(&self, key: SurfaceId) -> Option<(f32, f32)> {
		let (top, h) = self.surfaces.blocks.iter().find(|b| b.key == key)?.shown?;
		let under = self.dock.docked.map_or_default(|d| d.under);
		let view = px(self.view.view_h.max(self.view.layout.row_h)) + under;
		Some(((-top).clamp(0.0, h), (view - top).clamp(0.0, h)))
	}

	/// Places every block at its anchor row (and its mirror copies), or hides
	/// it while its anchor is not on the main screen.
	pub(super) fn layout_blocks(&mut self, doc: &mut Document, screen: &stencil_term::Screen) {
		let selection = screen.selection_ends().map(|((start, _), (end, _))| {
			let back = i64::try_from(screen.display_offset()).unwrap_or(0);
			start - back..=end - back
		});
		for block in &mut self.surfaces.blocks {
			let span = self
				.surfaces
				.anchors
				.iter()
				.find(|(_, k)| *k == block.key)
				.and_then(|&(row, _)| self.view.layout.block(row));
			// A grid selection reads the entire block at its anchor, even
			// when the block has not moved since the previous draw.
			let selected =
				span.is_some_and(|s| selection.as_ref().is_some_and(|r| r.contains(&s.row)));
			let shown = span.map(|s| (px(self.view.layout.y(s.row) - self.view.scroll), px(s.h)));
			let retention = if shown.is_some() {
				Retention::WINDOWED
			} else {
				Retention::NONE
			};
			for el in std::iter::once(block.el).chain(block.copies.iter().map(|&(_, el)| el)) {
				set_block_retention(doc, el, retention);
				doc.toggle_class(el, "grid-selected", selected);
			}
			if shown == block.shown {
				continue;
			}
			block.shown = shown;
			let els = std::iter::once(block.el).chain(block.copies.iter().map(|&(_, el)| el));
			for el in els {
				doc.toggle_class(el, "gone", shown.is_none());
				if let Some((top, _)) = shown {
					place_block(doc, el, top);
				}
			}
		}
	}
}

/// Sets retention on block host `el`'s children: [`Retention::WINDOWED`] while
/// shown so moving the host with scroll re-places its recording without
/// repainting, and [`Retention::NONE`] while hidden so its fragment canvas is
/// dropped instead of staying resident.
fn set_block_retention(doc: &mut Document, el: NodeId, retention: Retention) {
	for i in 0..doc.children(el).len() {
		let child = doc.children(el)[i];
		if !doc.node(child).is_text() {
			doc.set_retention(child, retention);
		}
	}
}

/// Puts block host `el` at viewport y `top`. Never a custom property that
/// changes with the scroll: every element of the block would inherit it and
/// restyle each frame (a block's chrome keeps in sight with `sticky`).
fn place_block(doc: &mut Document, el: NodeId, top: f32) {
	doc.style(el).set(P::Top, top);
}

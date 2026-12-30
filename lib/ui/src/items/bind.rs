//! Pull bindings use the same mounted identities and demand as closure-driven
//! lists.

use smallvec::SmallVec;

use super::{Document, NodeId};

/// Viewport rows followed by the selection endpoints/pin held outside them.
/// A rich renderer can prepare subtrees before passing the ordered roots back;
/// document order and item placement are committed together.
pub struct ItemBand {
	container: NodeId,
	window:    std::ops::Range<usize>,
	held:      SmallVec<[usize; 3]>,
	/// From [`Document::item_bind_band`]: the refresh it was charged to
	/// (when paced), so the next band waits for the next refresh.
	pace:      Option<Option<u64>>,
}
impl ItemBand {
	/// Iterate viewport rows first, then held rows in increasing index order.
	pub fn indices(&self) -> impl Iterator<Item = usize> + '_ {
		self.window.clone().chain(self.held.iter().copied())
	}

	/// The contiguous rows this band binds: the whole demand, or (from
	/// [`Document::item_bind_band`]) this refresh's part of it.
	pub fn window(&self) -> std::ops::Range<usize> {
		self.window.clone()
	}

	/// Attach exactly the roots produced for [`Self::indices`]. Rows outside
	/// the projection are the renderer's to release; stationary nodes never
	/// move.
	pub fn place(&self, doc: &mut Document, roots: &[NodeId]) {
		self.place_parking(doc, roots, &[]);
	}

	/// [`Self::place`], also keeping `parked` mounted where they stand:
	/// recyclable rows a paced fill ([`Document::item_bind_band`]) reuses
	/// in a later band, each still showing its own index (in the items,
	/// outside [`Self::indices`]), as [`Document::set_rebinding_items`]
	/// keeps its reserve.
	pub fn place_parking(&self, doc: &mut Document, roots: &[NodeId], parked: &[(usize, NodeId)]) {
		let (rows, tail) = roots.split_at(self.window.len());
		assert_eq!(tail.len(), self.held.len(), "one root per bound row");
		let mut held: SmallVec<[(usize, NodeId); 3]> = self
			.held
			.iter()
			.copied()
			.zip(tail.iter().copied())
			.chain(parked.iter().copied())
			.collect();
		held.sort_unstable_by_key(|&(i, _)| i);
		place(doc, self.container, self.window.start, rows, &held);
		let Some(pace) = self.pace else {
			return;
		};
		let c = self.container;
		let Some(v) = doc.virtuals.get_mut(&c) else {
			return;
		};
		v.binding = v.window != v.wanted;
		if pace.is_some() {
			v.last_band = pace;
		}
		let binding = v.binding;
		if !binding {
			doc.banded_items.retain(|b| *b != c);
		} else if !doc.banded_items.contains(&c) {
			doc.banded_items.push(c);
		}
	}
}

impl Document {
	/// Capture a renderer's contiguous window with its out-of-window held items.
	pub fn item_band(&self, container: NodeId, window: std::ops::Range<usize>) -> ItemBand {
		let held = self
			.virtuals
			.get(&container)
			.map_or_else(SmallVec::new, |v| v.held_outside(&window));
		ItemBand { container, window, held, pace: None }
	}

	/// The band a node-owned renderer ([`Self::on_item_demand`]) binds now,
	/// paced like [`Document::set_rebinding_items`] by
	/// [`Self::set_item_bind_budget`]: a jump with more than twice the
	/// budget entering binds at most the budget per refresh, growing from
	/// the rows already mounted, while [`Self::wanted_items`] stays the full
	/// demand; the held rows (pin, selection ends) always come along. The
	/// engine asks again on the next refresh until the demand is bound.
	/// `None`: this refresh's band is already spent.
	pub fn item_bind_band(&self, container: NodeId) -> Option<ItemBand> {
		let v = self.virtuals.get(&container)?;
		let refresh = self.refresh_stamp();
		let (window, _, paced) = v.bind_window(refresh, true)?;
		Some(ItemBand {
			container,
			held: v.held_outside(&window),
			window,
			pace: Some(paced.then_some(refresh)),
		})
	}

	/// Asks the node-owned renderers of unfinished paced bands for their
	/// next band once the refresh changed ([`Self::item_bind_band`]).
	pub(crate) fn advance_item_bands(&mut self) {
		if self.banded_items.is_empty() {
			return;
		}
		let refresh = self.refresh_stamp();
		let due: SmallVec<[NodeId; 1]> = self
			.banded_items
			.iter()
			.copied()
			.filter(|c| {
				self
					.virtuals
					.get(c)
					.is_some_and(|v| v.on_demand.is_some() && v.last_band != Some(refresh))
			})
			.collect();
		if due.is_empty() {
			return;
		}
		for c in due {
			if let Some(v) = self.virtuals.get_mut(&c) {
				v.demand_dirty = true;
			}
			self.visibility.touch(c);
			self.mark_layout(c);
		}
		self.flush_layout();
	}

	/// Forgets the paced bands of closure-driven containers (their settle
	/// loop tracks them), keeping node-owned ones still binding.
	pub(crate) fn keep_demand_bands(&mut self) {
		let virtuals = &self.virtuals;
		self.banded_items.retain(|c| {
			virtuals
				.get(c)
				.is_some_and(|v| v.on_demand.is_some() && v.binding)
		});
	}

	/// Binds the current viewport and held items. The callback builds a detached
	/// row for `None` and updates the supplied row for `Some`; return that row
	/// to retain focus, selection and its measured extent. A grid row owns its
	/// cells just like any subtree. Call again on data or demand changes; this
	/// method never forces layout.
	pub fn bind_item_rows(
		&mut self,
		container: NodeId,
		mut bind: impl FnMut(&mut Document, usize, u64, Option<NodeId>) -> NodeId,
	) {
		bind_rows(
			self,
			container,
			|doc| doc,
			|doc, i, key, old| bind(doc, i, key, old),
			|doc, _, row| doc.remove(row),
		);
	}

	/// Bind a CSS grid with `columns` direct children per virtual row. Rows
	/// retain their key across moves; columns retain their node at the same
	/// column index, including through a change in the column count.
	pub fn bind_item_grid(
		&mut self,
		container: NodeId,
		columns: usize,
		bind: impl FnMut(&mut Document, usize, u64, usize, Option<NodeId>) -> NodeId,
	) {
		assert!(columns > 0, "virtual grid needs at least one column");
		bind_cells(self, container, columns, |doc| doc, bind, |doc, _, cell| doc.remove(cell));
	}

	/// Reconciles the ordered decoration siblings belonging immediately before
	/// `block`. Released decorations detach, so their caller can reuse or remove
	/// them; moving or freeing the owning block detaches its prefix as one unit.
	/// Works for ordinary parents and virtual item containers (the latter
	/// measure the decorated group).
	pub fn set_projected_item_prefix(
		&mut self,
		container: NodeId,
		block: NodeId,
		prefix: &[NodeId],
	) {
		assert_eq!(
			self.parent(block),
			Some(container),
			"projection owner is not a child of its container"
		);
		if prefix.is_empty() && !self.item_prefixes.contains_key(&block) {
			return;
		}
		let children = self.children(container);
		let at = children
			.iter()
			.position(|&n| n == block)
			.expect("attached block");
		if at >= prefix.len()
			&& &children[at - prefix.len()..at] == prefix
			&& self
				.item_prefixes
				.get(&block)
				.map_or(&[][..], |v| v.as_slice())
				== prefix
		{
			return;
		}
		if let Some(old) = self.item_prefixes.remove(&block) {
			for el in old {
				if !prefix.contains(&el) && self.item_prefix_owner.get(&el) == Some(&block) {
					self.item_prefix_owner.remove(&el);
					if self.contains(el) && self.parent(el) == Some(container) {
						self.detach(el);
					}
				}
			}
		}
		if prefix.is_empty() {
			return;
		}
		let mut placed = SmallVec::new();
		for &el in prefix {
			assert_ne!(el, block, "projection cannot contain its owner");
			self.insert_child(container, el, Some(block));
			if self.parent(el) == Some(container) {
				self.item_prefix_owner.insert(el, block);
				placed.push(el);
			}
		}
		if !placed.is_empty() {
			self.item_prefixes.insert(block, placed);
		}
		self.visibility.touch(container);
	}

	/// The block `el` is a projected decoration of
	/// ([`Self::set_projected_item_prefix`]), while it is one: it moves with
	/// that block and stands before it, and is no child the block's container
	/// places on its own.
	pub fn projected_owner(&self, el: NodeId) -> Option<NodeId> {
		self.item_prefix_owner.get(&el).copied()
	}

	/// The decorations projected before `block`, in order (empty without
	/// any).
	pub fn projected_prefix(&self, block: NodeId) -> &[NodeId] {
		self
			.item_prefixes
			.get(&block)
			.map_or(&[][..], |prefix| prefix.as_slice())
	}

	/// Forgets `block` in the projection tables and hands its decorations
	/// back to the tree edit that detaches them.
	pub(crate) fn take_item_prefix(&mut self, block: NodeId) -> SmallVec<[NodeId; 4]> {
		if !self.item_prefix_owner.is_empty()
			&& let Some(prev) = self.item_prefix_owner.remove(&block)
			&& let Some(list) = self.item_prefixes.get_mut(&prev)
		{
			list.retain(|el| *el != block);
			if list.is_empty() {
				self.item_prefixes.remove(&prev);
			}
		}
		let prefix = self.item_prefixes.remove(&block).unwrap_or_default();
		for node in &prefix {
			self.item_prefix_owner.remove(node);
		}
		prefix
	}
}

/// Shared reconciliation for Document-only renderers and legacy application
/// builders. Walk only mounted rows; never scan (or allocate for) the dataset.
/// On a stable window, update in place without touching the child list or the
/// measurement model.
pub(super) fn bind_rows<A>(
	app: &mut A,
	c: NodeId,
	doc: fn(&mut A) -> &mut Document,
	mut bind: impl FnMut(&mut A, usize, u64, Option<NodeId>) -> NodeId,
	release: impl FnMut(&mut A, usize, NodeId),
) {
	bind_cells(app, c, 1, doc, |app, i, key, _, old| bind(app, i, key, old), release);
}

fn bind_cells<A>(
	app: &mut A,
	c: NodeId,
	columns: usize,
	doc: fn(&mut A) -> &mut Document,
	mut bind: impl FnMut(&mut A, usize, u64, usize, Option<NodeId>) -> NodeId,
	mut release: impl FnMut(&mut A, usize, NodeId),
) {
	let Some(v) = doc(app).virtuals.get(&c) else {
		return;
	};
	let span = v.span;
	let wanted = v.wanted.clone();
	let holds = v.held_wanted();
	let stable = columns == span
		&& v.displaced.is_empty()
		&& v.window == wanted
		&& v.elements.len() == wanted.len().saturating_mul(span)
		&& v.held_rows().eq(holds.iter().copied());
	if stable {
		for i in wanted.chain(holds) {
			let key = doc(app).virtuals[&c].key_at(i).expect("mounted item key");
			for col in 0..columns {
				let cell = doc(app).virtuals[&c].cell(i, col).expect("mounted cell");
				let seen = bind(app, i, key, col, Some(cell));
				if !doc(app).virtuals.contains_key(&c) {
					if seen != cell && doc(app).contains(seen) {
						release(app, i, seen);
					}
					return;
				}
				assert_eq!(seen, cell, "update must retain cell identity");
			}
		}
		return;
	}
	// Release everything outside demand before building anything, including keys
	// deleted from the model. Follow keys, never use old positions after a
	// splice.
	let mut gone = SmallVec::<[(usize, NodeId); 16]>::new();
	for (place, &row) in v.elements.iter().enumerate() {
		let at = place / span;
		let i = v
			.keys
			.get(at)
			.map_or_else(|| Some(v.window.start + at), |&k| v.index_of(k));
		if place % span >= columns || !i.is_some_and(|i| wanted.contains(&i) || holds.contains(&i)) {
			gone.push((i.unwrap_or(usize::MAX), row));
		}
	}
	for (place, &(i, node)) in v.held.iter().enumerate() {
		if place % span >= columns || (!wanted.contains(&i) && !holds.contains(&i)) {
			gone.push((i, node));
		}
	}
	for (i, row) in gone {
		if doc(app).contains(row) {
			release(app, i, row);
		}
	}
	if !doc(app).virtuals.contains_key(&c) {
		return;
	}
	let mut rows = SmallVec::<[NodeId; 32]>::with_capacity(wanted.len().saturating_mul(columns));
	let mut held = SmallVec::<[(usize, NodeId); 3]>::new();
	let (leading, trailing) = holds.split_at(holds.partition_point(|&i| i < wanted.start));
	for i in leading
		.iter()
		.copied()
		.chain(wanted.clone())
		.chain(trailing.iter().copied())
	{
		let key = doc(app).virtuals[&c].key_at(i).expect("bounded demand");
		for col in 0..columns {
			let old = doc(app).virtuals[&c].cell(i, col);
			let cell = bind(app, i, key, col, old);
			if !doc(app).virtuals.contains_key(&c) {
				// A host builder can close its own view. Detached cells created
				// earlier in this pull never get attached to a dead container.
				for (p, node) in rows.iter().copied().enumerate() {
					if doc(app).contains(node) {
						release(app, wanted.start + p / columns, node);
					}
				}
				for &(index, node) in &held {
					if doc(app).contains(node) {
						release(app, index, node);
					}
				}
				if doc(app).contains(cell) {
					release(app, i, cell);
				}
				return;
			}
			if let Some(old) = old {
				assert_eq!(cell, old, "update must retain cell identity");
			}
			if wanted.contains(&i) {
				rows.push(cell);
			} else {
				held.push((i, cell));
			}
		}
	}
	let d = doc(app);
	if let Some(v) = d.virtuals.get_mut(&c) {
		v.span = columns;
	}
	place(d, c, wanted.start, &rows, &held);
}

fn place(d: &mut Document, c: NodeId, first: usize, rows: &[NodeId], held: &[(usize, NodeId)]) {
	let mut at = d.children(c).len();
	let mut before = None;
	let (lead, tail) = held.split_at(held.partition_point(|&(i, _)| i < first));
	if at == 0 {
		for node in lead
			.iter()
			.map(|&(_, n)| n)
			.chain(rows.iter().copied())
			.chain(tail.iter().map(|&(_, n)| n))
		{
			d.append(c, node);
		}
		d.mount(c, first, rows, held);
		return;
	}
	for row in tail
		.iter()
		.rev()
		.map(|&(_, n)| n)
		.chain(rows.iter().rev().copied())
		.chain(lead.iter().rev().map(|&(_, n)| n))
	{
		if at != 0 && d.children(c)[at - 1] == row {
			at -= 1;
		} else {
			d.insert_before(c, row, before);
			at = d
				.children(c)
				.iter()
				.position(|&n| n == row)
				.expect("mounted row");
		}
		before = Some(row);
		if let Some(prefix) = d.item_prefixes.get(&row)
			&& at >= prefix.len()
			&& &d.children(c)[at - prefix.len()..at] == prefix.as_slice()
		{
			at -= prefix.len();
			before = prefix.first().copied().or(before);
		}
	}
	d.mount(c, first, rows, held);
}

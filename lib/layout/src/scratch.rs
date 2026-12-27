//! Reusable per-pass scratch buffers for block, flex and grid layout.
//!
//! Each layout algorithm runs recursively over a tree of containers. Keeping a
//! LIFO pool per buffer kind lets every nesting depth reuse its own backing
//! allocation across siblings and across frames without borrowing across
//! [`crate::LayoutTree::layout_child`].

use crate::{
	LayoutTree,
	absolute::Candidate,
	block::BlockItem,
	flex::FlexItem,
	geometry::{InBothAbsAxis, Line},
	grid::{GridItem, GridTrack, Placement},
};

/// Maximum nesting depth kept per pool.
const MAX_POOL_DEPTH: usize = 64;
/// Maximum heap capacity (bytes) kept for any single pooled buffer so a one-off
/// oversized container does not stay pinned in RSS.
const MAX_POOL_BYTES: usize = 4 << 20;

/// Bounded LIFO pool of cleared `Vec<T>` buffers.
pub struct Pool<T>(Vec<Vec<T>>);

impl<T> Default for Pool<T> {
	fn default() -> Self {
		Self(Vec::new())
	}
}

impl<T> Pool<T> {
	/// Pops a cleared buffer from the pool, or returns an empty one.
	pub fn take(&mut self) -> Vec<T> {
		self.0.pop().unwrap_or_default()
	}

	/// Clears `buf` and keeps it in the pool when it has bounded heap capacity
	/// and the pool has room.
	pub fn give(&mut self, mut buf: Vec<T>) {
		buf.clear();
		let bytes = buf.capacity().saturating_mul(size_of::<T>());
		if bytes > 0 && bytes <= MAX_POOL_BYTES && self.0.len() < MAX_POOL_DEPTH {
			self.0.push(buf);
		}
	}
}

/// Reusable scratch pools owned by the host and exposed via
/// [`crate::LayoutTree::scratch`].
#[derive(Default)]
pub struct Scratch {
	pub(crate) flex_items:      Pool<FlexItem>,
	pub(crate) block_items:     Pool<BlockItem>,
	pub(crate) abs_candidates:  Pool<Candidate>,
	pub(crate) grid_items:      Pool<GridItem>,
	pub(crate) grid_placements: Pool<InBothAbsAxis<Line<Placement>>>,
	pub(crate) grid_tracks:     Pool<GridTrack>,
}

/// Pops a cleared buffer from `tree`'s scratch pool, or returns an empty one
/// when `tree` does not provide a [`Scratch`].
pub fn take<T, Tr: LayoutTree + ?Sized>(
	tree: &mut Tr,
	pool: impl FnOnce(&mut Scratch) -> &mut Pool<T>,
) -> Vec<T> {
	tree.scratch().map_or_else(Vec::new, |s| pool(s).take())
}

/// Returns `buf` to `tree`'s scratch pool when `tree` provides one.
pub fn give<T, Tr: LayoutTree + ?Sized>(
	tree: &mut Tr,
	pool: impl FnOnce(&mut Scratch) -> &mut Pool<T>,
	buf: Vec<T>,
) {
	if let Some(s) = tree.scratch() {
		pool(s).give(buf);
	}
}

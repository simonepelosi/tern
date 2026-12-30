//! The elements whose CSS animations wait for a reveal, by what hides them.
//!
//! Every waiting element is filed under one `display: none` node: itself or
//! an ancestor. It cannot render before that one shows, so a reveal looks
//! only at what is filed under the nodes it showed, and never at what hidden
//! panes elsewhere hold.

use stencil_hash::{HashMap, HashSet};

use crate::NodeId;

/// Elements with CSS animations configured while unrendered
/// ([`NodeAnim::pending_css`](super::NodeAnim::pending_css)).
#[derive(Debug, Default)]
pub struct Pending {
	/// The node each element is filed under.
	hiders:  HashMap<NodeId, NodeId>,
	/// The elements filed under each node; never empty.
	waiting: HashMap<NodeId, HashSet<NodeId>>,
}

impl Pending {
	/// Files `node` under `hider`, the `display: none` node that keeps it
	/// from rendering, instead of the one before.
	pub fn file(&mut self, node: NodeId, hider: NodeId) {
		let before = self.hiders.insert(node, hider);
		if before == Some(hider) {
			return;
		}
		if let Some(before) = before {
			self.unfile(node, before);
		}
		self.waiting.entry(hider).or_default().insert(node);
	}

	/// Drops `node`: it renders, has no CSS animations left or was freed.
	pub fn remove(&mut self, node: NodeId) {
		if let Some(hider) = self.hiders.remove(&node) {
			self.unfile(node, hider);
		}
	}

	fn unfile(&mut self, node: NodeId, hider: NodeId) {
		if let Some(waiting) = self.waiting.get_mut(&hider) {
			waiting.remove(&node);
			if waiting.is_empty() {
				self.waiting.remove(&hider);
			}
		}
	}

	/// The elements filed under `hider`.
	pub fn behind(&self, hider: NodeId) -> impl Iterator<Item = NodeId> {
		self.waiting.get(&hider).into_iter().flatten().copied()
	}

	/// Every waiting element.
	pub fn nodes(&self) -> impl Iterator<Item = NodeId> {
		self.hiders.keys().copied()
	}

	/// How many elements wait.
	pub fn len(&self) -> usize {
		self.hiders.len()
	}

	/// Whether no element waits.
	pub fn is_empty(&self) -> bool {
		self.hiders.is_empty()
	}

	/// Whether `node` waits.
	#[cfg(test)]
	pub fn contains(&self, node: NodeId) -> bool {
		self.hiders.contains_key(&node)
	}
}

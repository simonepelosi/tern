//! Walking syntax trees of any depth: a chain of ten thousand calls or `+`
//! nests as many nodes, more than a thread's stack holds.

use tree_sitter::Node;

/// Hands `root` and the named nodes under it to `visit`, parents first, in
/// document order; `visit` answers whether to go into the node.
pub fn named(root: Node<'_>, mut visit: impl FnMut(Node<'_>) -> bool) {
	let mut cursor = root.walk();
	loop {
		let node = cursor.node();
		if (node.is_named() || node == root) && visit(node) && cursor.goto_first_child() {
			continue;
		}
		while !cursor.goto_next_sibling() {
			if !cursor.goto_parent() {
				return;
			}
		}
	}
}

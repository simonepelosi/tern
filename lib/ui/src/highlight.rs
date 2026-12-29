//! Custom highlights: ranges of text painted in a `::highlight(name)` style.
//!
//! A highlight colors text without an element for it, so a line of code is
//! one text node whatever its tokens. A text field names its ranges itself
//! ([`crate::FieldBehavior::highlights`]); ordinary text gets them from
//! [`Document::set_text_highlights`]. Only `color` and `background-color`
//! apply, from the nearest element at or above the text with `::highlight()`
//! rules (its own for a field):
//!
//! ```css
//! .code::highlight(keyword) { color: var(--tk-keyword); }
//! ```

use std::ops::Range;

use crate::{Document, NodeId, css::HighlightName};

/// A range of text painted in a custom highlight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextHighlight {
	/// Its bytes of the text.
	pub range:     Range<usize>,
	/// The custom highlight it paints in (`::highlight(name)`).
	pub highlight: HighlightName,
}

impl Document {
	/// Paints `ranges` of the text of `node`, a text node or an element holding
	/// one, in custom highlights, in place of those it had. They are bytes of
	/// the text, in order and apart, and stay as they are when it changes.
	pub fn set_text_highlights(&mut self, node: NodeId, ranges: Vec<TextHighlight>) {
		let text = std::iter::once(node)
			.chain(self.children(node).iter().copied())
			.find(|&id| self.node(id).is_text());
		let Some(text) = text else {
			debug_assert!(ranges.is_empty(), "no text to highlight");
			return;
		};
		if self.text_highlights(text) == ranges {
			return;
		}
		if ranges.is_empty() {
			self.text_highlights.remove(&text);
		} else {
			self.text_highlights.insert(text, ranges);
		}
		self.mark_repaint(text);
	}

	/// The custom highlights of text node `text`.
	pub(crate) fn text_highlights(&self, text: NodeId) -> &[TextHighlight] {
		self
			.text_highlights
			.get(&text)
			.map_or(&[][..], Vec::as_slice)
	}

	/// Repaints the highlighted text within `root`, whose `::highlight()`
	/// styles changed.
	pub(crate) fn repaint_highlights(&mut self, root: NodeId) {
		self.mark_repaint(root);
		let within: Vec<NodeId> = self
			.text_highlights
			.keys()
			.copied()
			.filter(|&text| self.inclusive_ancestors(text).any(|at| at == root))
			.collect();
		for text in within {
			self.mark_repaint(text);
		}
	}
}

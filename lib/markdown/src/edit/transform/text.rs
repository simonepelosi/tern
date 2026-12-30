//! Replacing runs of text across a document in one step (find & replace):
//! the tree is walked once however many ranges change, and the step's map
//! names each of them, so positions and untouched blocks between them stay
//! put.

use std::{ops::Range, sync::Arc};

use super::{map::StepMap, step::Step};
use crate::edit::model::{Fragment, MarkSet, Node, Slice};

/// A range of the document and the text that replaces it.
pub type TextChange = (Range<usize>, Arc<str>);

/// The step replacing `changes` in `doc` (see
/// [`Transform::replace_text`](super::Transform::replace_text)), the document
/// it makes and the map of its ranges; `None` when it changes nothing.
pub(super) fn replace_text(doc: &Node, changes: &[TextChange]) -> Option<(Step, Node, StepMap)> {
	let mut rewrite = Rewrite { doc, changes, ranges: Vec::with_capacity(changes.len() * 3) };
	let content = rewrite.blocks(doc.content(), 0)?;
	let old = doc.content();
	// Children are replaced one for one.
	let changed = |i: &usize| !old.child(*i).ptr_eq(content.child(*i));
	let first = (0..old.child_count()).find(changed)?;
	let end = (0..old.child_count()).rfind(changed)? + 1;
	let slice = Slice::new(content.cut_by_index(first, end), 0, 0);
	let step = Step::replace(old.offset(first), old.offset(end), slice);
	Some((step, doc.copy(content), StepMap::new(&rewrite.ranges)))
}

/// A walk over the document taking the changes in order.
struct Rewrite<'a> {
	/// The document.
	doc:     &'a Node,
	/// The changes left.
	changes: &'a [TextChange],
	/// The changes made, as [`StepMap`] ranges.
	ranges:  Vec<usize>,
}

impl Rewrite<'_> {
	/// Block content starting at `start` with the changes in it made; `None`
	/// when there are none.
	fn blocks(&mut self, content: &Fragment, start: usize) -> Option<Fragment> {
		let mut out: Option<Vec<Node>> = None;
		for (node, offset, i) in content.iter_offsets() {
			let pos = start + offset;
			// A place before a block is not in text.
			let before = self.changes.partition_point(|(r, _)| r.start <= pos);
			self.changes = &self.changes[before..];
			let Some((next, _)) = self.changes.first() else {
				break;
			};
			if next.start >= pos + node.node_size() {
				continue;
			}
			let inner = if node.is_textblock() {
				self.inline(node.content(), pos + 1)
			} else {
				self.blocks(node.content(), pos + 1)
			};
			if let Some(inner) = inner {
				out.get_or_insert_with(|| content.iter().cloned().collect())[i] = node.copy(inner);
			}
		}
		out.map(Fragment::new)
	}

	/// A textblock's content starting at `start` with the changes in it made;
	/// `None` when there are none.
	fn inline(&mut self, content: &Fragment, start: usize) -> Option<Fragment> {
		let size = content.size();
		let mut runs = Runs::default();
		let mut at = None;
		while let Some((range, text)) = self.changes.first()
			&& range.start <= start + size
		{
			self.changes = &self.changes[1..];
			if range.end > start + size {
				continue;
			}
			let (from, to) = (range.start - start, range.end - start);
			let Some(marks) = self.marks(content, from, to, start) else {
				continue;
			};
			runs.extend(&content.cut(at.unwrap_or(0), from));
			runs.text(text, &marks);
			at = Some(to);
			self.ranges.extend([range.start, to - from, text.len()]);
		}
		runs.extend(&content.cut(at?, size));
		Some(runs.finish())
	}

	/// The marks text replacing `from..to` of `content` (starting at `start`)
	/// takes: the first replaced text's, whole links included; at a caret, the
	/// ones typing there gets. `None` when the range holds anything but text.
	fn marks(&self, content: &Fragment, from: usize, to: usize, start: usize) -> Option<MarkSet> {
		if from == to {
			return Some(self.doc.resolve(start + from).marks());
		}
		let (first, _) = content.find_index(from);
		(first..content.child_count())
			.take_while(|&i| content.offset(i) < to)
			.all(|i| content.child(i).is_text())
			.then(|| content.child(first).marks().clone())
	}
}

/// Inline nodes being collected, text of the same marks joined.
#[derive(Default)]
struct Runs {
	/// The nodes before the open run.
	nodes: Vec<Node>,
	/// The open run's text.
	text:  String,
	/// The open run's marks.
	marks: MarkSet,
}

impl Runs {
	/// Adds the nodes of `content`.
	fn extend(&mut self, content: &Fragment) {
		for node in content.iter() {
			if let Some(text) = node.text() {
				self.text(text, node.marks());
			} else {
				self.close();
				self.nodes.push(node.clone());
			}
		}
	}

	/// Adds `text` with `marks`.
	fn text(&mut self, text: &str, marks: &MarkSet) {
		if text.is_empty() {
			return;
		}
		if self.marks != *marks {
			self.close();
			self.marks.clone_from(marks);
		}
		self.text.push_str(text);
	}

	/// Ends the open run.
	fn close(&mut self) {
		if !self.text.is_empty() {
			let node = Node::text_node(self.text.as_str(), self.marks.clone());
			self.nodes.push(node);
			self.text.clear();
		}
	}

	/// The nodes collected.
	fn finish(mut self) -> Fragment {
		self.close();
		Fragment::new(self.nodes)
	}
}

//! A transform: a document and the steps that made it (`ProseMirror`'s
//! `transform.ts`).

use super::{
	map::{Mappable, Mapping, StepMap},
	mark::MarkRemoval,
	step::{Step, StepError},
	text::TextChange,
};
use crate::edit::model::{
	Attrs, ContentMatch, Fragment, Mark, MarkSet, Node, NodeRange, NodeType, Slice,
};

/// Wrappers for [`Transform::wrap`] and split types for
/// [`Transform::split`]: a node type and its attributes (`None`: defaults).
pub type TypeAttrs = (NodeType, Option<Attrs>);

/// A document being changed step by step, with the documents before each
/// step and the mapping through all of them.
#[derive(Clone, Debug)]
pub struct Transform {
	/// The current document.
	doc:     Node,
	/// The steps applied.
	steps:   Vec<Step>,
	/// The document before each step.
	docs:    Vec<Node>,
	/// The maps of the steps.
	mapping: Mapping,
}

/// The result of the chainable transform methods.
pub type TransformResult<'a> = Result<&'a mut Transform, StepError>;

impl Transform {
	/// A transform starting at `doc`.
	pub fn new(doc: Node) -> Self {
		Self { doc, steps: Vec::new(), docs: Vec::new(), mapping: Mapping::new() }
	}

	/// The current document.
	pub const fn doc(&self) -> &Node {
		&self.doc
	}

	/// The starting document.
	pub fn before(&self) -> &Node {
		self.docs.first().unwrap_or(&self.doc)
	}

	/// The steps applied.
	pub fn steps(&self) -> &[Step] {
		&self.steps
	}

	/// The document before each step.
	pub fn docs(&self) -> &[Node] {
		&self.docs
	}

	/// The mapping through every step.
	pub const fn mapping(&self) -> &Mapping {
		&self.mapping
	}

	/// Whether any step was applied.
	pub const fn doc_changed(&self) -> bool {
		!self.steps.is_empty()
	}

	/// One range, in the current document, covering everything replaced
	/// (mark-only changes do not count); `None` when nothing was.
	pub fn changed_range(&self) -> Option<(usize, usize)> {
		let mut range: Option<(usize, usize)> = None;
		for (i, map) in self.mapping.maps().iter().enumerate() {
			if i > 0
				&& let Some((from, to)) = range
			{
				range = Some((map.map(from, 1), map.map(to, -1)));
			}
			map.for_each(|_, _, from_b, to_b| {
				range = Some(match range {
					Some((from, to)) => (from.min(from_b), to.max(to_b)),
					None => (from_b, to_b),
				});
			});
		}
		range
	}

	/// Applies `step`.
	///
	/// # Errors
	///
	/// [`StepError`] when it does not apply (the transform is unchanged).
	pub fn step(&mut self, step: Step) -> Result<(), StepError> {
		let doc = step.apply(&self.doc)?;
		self.add_step(step, doc);
		Ok(())
	}

	/// Applies `step` if it applies; returns whether it did.
	pub fn maybe_step(&mut self, step: Step) -> bool {
		self.step(step).is_ok()
	}

	/// Replaces each range of `changes` (ascending, disjoint) with its text,
	/// all in one step. The text takes the marks of the text it replaces
	/// first, so replacing the whole of a link's text keeps the link. A range
	/// that is not text in one textblock (it holds an image, math or a line
	/// break) stays. Returns how many ranges were replaced.
	pub fn replace_text(&mut self, changes: &[TextChange]) -> usize {
		let Some((step, doc, map)) = super::text::replace_text(&self.doc, changes) else {
			return 0;
		};
		let n = map.ranges().len() / 3;
		self.add_mapped(step, map, doc);
		n
	}

	/// Records an applied step and its result.
	fn add_step(&mut self, step: Step, doc: Node) {
		let map = step.get_map();
		self.add_mapped(step, map, doc);
	}

	/// Records an applied step, the map of what it changed and its result.
	fn add_mapped(&mut self, step: Step, map: StepMap, doc: Node) {
		self.docs.push(std::mem::replace(&mut self.doc, doc));
		self.steps.push(step);
		self.mapping.append_map(map, None);
	}

	/// Rolls back to the first `n` steps (nothing when it has no more).
	pub fn truncate(&mut self, n: usize) {
		if n >= self.steps.len() {
			return;
		}
		self.doc = self.docs[n].clone();
		self.docs.truncate(n);
		self.steps.truncate(n);
		self.mapping.truncate(n);
	}

	/// Replaces `from..to` with `slice` (fitted, see
	/// [`replace_step`](super::replace_step)); nothing when it cannot fit.
	///
	/// # Errors
	///
	/// [`StepError`] when the fitted step fails to apply.
	pub fn replace(&mut self, from: usize, to: usize, slice: &Slice) -> TransformResult<'_> {
		if let Some(step) = super::replace::replace_step(&self.doc, from, to, slice) {
			self.step(step)?;
		}
		Ok(self)
	}

	/// Replaces `from..to` with `content`.
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn replace_with(
		&mut self,
		from: usize,
		to: usize,
		content: Fragment,
	) -> TransformResult<'_> {
		self.replace(from, to, &Slice::new(content, 0, 0))
	}

	/// Deletes `from..to`.
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn delete(&mut self, from: usize, to: usize) -> TransformResult<'_> {
		self.replace(from, to, &Slice::empty())
	}

	/// Inserts `content` at `pos`.
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn insert(&mut self, pos: usize, content: Fragment) -> TransformResult<'_> {
		self.replace_with(pos, pos, content)
	}

	/// Replaces a range with `slice`, treating `from`/`to` as hints: grows
	/// over fully covered parents and keeps defining context (paste).
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn replace_range(&mut self, from: usize, to: usize, slice: &Slice) -> TransformResult<'_> {
		super::replace::replace_range(self, from, to, slice)?;
		Ok(self)
	}

	/// Replaces a range with `node`, moving an insertion point out of
	/// parents that cannot hold it.
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn replace_range_with(&mut self, from: usize, to: usize, node: Node) -> TransformResult<'_> {
		super::replace::replace_range_with(self, from, to, node)?;
		Ok(self)
	}

	/// Deletes a range, growing it over fully covered parents until the
	/// result is valid.
	///
	/// # Errors
	///
	/// See [`Self::replace`].
	pub fn delete_range(&mut self, from: usize, to: usize) -> TransformResult<'_> {
		super::replace::delete_range(self, from, to)?;
		Ok(self)
	}

	/// Lifts `range` out of its parents to depth `target` (see
	/// [`lift_target`](super::lift_target)).
	///
	/// # Errors
	///
	/// [`StepError`] when the step fails.
	pub fn lift(&mut self, range: &NodeRange, target: usize) -> TransformResult<'_> {
		super::structure::lift(self, range, target)?;
		Ok(self)
	}

	/// Joins the blocks around `pos` (and `depth - 1` levels of their
	/// last/first descendants).
	///
	/// # Errors
	///
	/// [`StepError`] when they cannot join.
	pub fn join(&mut self, pos: usize, depth: usize) -> TransformResult<'_> {
		super::structure::join(self, pos, depth)?;
		Ok(self)
	}

	/// Wraps `range` in `wrappers` (outermost first; see
	/// [`find_wrapping`](super::find_wrapping)).
	///
	/// # Errors
	///
	/// [`StepError::InvalidWrapper`] when they do not nest, or the step's
	/// failure.
	pub fn wrap(&mut self, range: &NodeRange, wrappers: &[TypeAttrs]) -> TransformResult<'_> {
		super::structure::wrap(self, range, wrappers)?;
		Ok(self)
	}

	/// Turns the textblocks touching `from..to` into `kind` with `attrs`.
	///
	/// # Errors
	///
	/// [`StepError::NotTextblock`], or a step's failure.
	pub fn set_block_type(
		&mut self,
		from: usize,
		to: usize,
		kind: NodeType,
		attrs: Option<Attrs>,
	) -> TransformResult<'_> {
		super::structure::set_block_type(self, from, to, kind, &|_| attrs.clone())?;
		Ok(self)
	}

	/// [`Self::set_block_type`] with attributes computed from each old
	/// block.
	///
	/// # Errors
	///
	/// See [`Self::set_block_type`].
	pub fn set_block_type_with(
		&mut self,
		from: usize,
		to: usize,
		kind: NodeType,
		attrs: &dyn Fn(&Node) -> Option<Attrs>,
	) -> TransformResult<'_> {
		super::structure::set_block_type(self, from, to, kind, attrs)?;
		Ok(self)
	}

	/// Changes the type (`None`: kept), attributes (`None`: the type's
	/// defaults) and marks (`None`: kept) of the node at `pos`.
	///
	/// # Errors
	///
	/// [`StepError::NoNode`],
	/// [`ReplaceError::Content`](crate::edit::ReplaceError::Content) when its
	/// content does not suit the new type, or the step's failure.
	pub fn set_node_markup(
		&mut self,
		pos: usize,
		kind: Option<NodeType>,
		attrs: Option<Attrs>,
		marks: Option<MarkSet>,
	) -> TransformResult<'_> {
		super::structure::set_node_markup(self, pos, kind, attrs, marks)?;
		Ok(self)
	}

	/// Sets the attributes of the node at `pos`.
	///
	/// # Errors
	///
	/// [`StepError::NoNode`] or the step's failure.
	pub fn set_node_attrs(&mut self, pos: usize, attrs: Attrs) -> TransformResult<'_> {
		self.step(Step::Attr { pos, attrs })?;
		Ok(self)
	}

	/// Adds `mark` to the node at `pos`.
	///
	/// # Errors
	///
	/// [`StepError::NoNode`] or the step's failure.
	pub fn add_node_mark(&mut self, pos: usize, mark: Mark) -> TransformResult<'_> {
		self.step(Step::AddNodeMark { pos, mark })?;
		Ok(self)
	}

	/// Removes a mark, the marks of a type, or all marks from the node at
	/// `pos`.
	///
	/// # Errors
	///
	/// [`StepError::NoNode`] or a step's failure.
	pub fn remove_node_mark(&mut self, pos: usize, mark: MarkRemoval) -> TransformResult<'_> {
		let node = self.doc.node_at(pos).ok_or(StepError::NoNode(pos))?;
		let remove: Vec<Mark> = match mark {
			MarkRemoval::Mark(m) => {
				if m.is_in_set(node.marks()) {
					vec![m]
				} else {
					Vec::new()
				}
			},
			MarkRemoval::Type(t) => node
				.marks()
				.iter()
				.filter(|m| m.kind == t)
				.cloned()
				.collect(),
			MarkRemoval::All => node.marks().iter().cloned().collect(),
		};
		for mark in remove.into_iter().rev() {
			self.step(Step::RemoveNodeMark { pos, mark })?;
		}
		Ok(self)
	}

	/// Splits the node at `pos`, and `depth - 1` ancestors; `types_after`
	/// (outermost first) gives the split-off nodes' types (`None` entries
	/// keep the original's).
	///
	/// # Errors
	///
	/// [`StepError`] when the split leaves invalid content (check with
	/// [`can_split`](super::can_split)).
	pub fn split(
		&mut self,
		pos: usize,
		depth: usize,
		types_after: Option<&[Option<TypeAttrs>]>,
	) -> TransformResult<'_> {
		super::structure::split(self, pos, depth, types_after)?;
		Ok(self)
	}

	/// Adds `mark` to the inline content in `from..to`.
	///
	/// # Errors
	///
	/// A step's failure.
	pub fn add_mark(&mut self, from: usize, to: usize, mark: Mark) -> TransformResult<'_> {
		super::mark::add_mark(self, from, to, &mark)?;
		Ok(self)
	}

	/// Removes a mark, the marks of a type, or all marks from the inline
	/// content in `from..to`.
	///
	/// # Errors
	///
	/// A step's failure.
	pub fn remove_mark(&mut self, from: usize, to: usize, mark: MarkRemoval) -> TransformResult<'_> {
		super::mark::remove_mark(self, from, to, &mark)?;
		Ok(self)
	}

	/// Removes the nodes and marks in the node at `pos` that a parent of
	/// type `parent` (starting at `start`, default its content start) would
	/// not allow.
	///
	/// # Errors
	///
	/// A step's failure.
	pub fn clear_incompatible(
		&mut self,
		pos: usize,
		parent: NodeType,
		start: Option<ContentMatch>,
	) -> TransformResult<'_> {
		super::mark::clear_incompatible(self, pos, parent, start, true)?;
		Ok(self)
	}
}

//! Transforms: documents changed by steps, with position mapping (a port
//! of `prosemirror-transform`).
//!
//! A [`Step`] is an atomic change (replace a range, replace around a kept
//! gap, add or remove a mark, set a node's attributes or marks) that
//! applies to a document, inverts given the document it applied to, and
//! maps through other changes. Each step has a [`StepMap`] relating
//! positions before and after it; a [`Mapping`] chains them. A
//! [`Transform`] applies steps one by one and offers the editing
//! operations built from them (fitting replaces, lifting, wrapping,
//! splitting, joining, marks).

mod map;
mod mark;
mod replace;
mod step;
mod structure;
#[cfg(test)]
mod tests;
mod text;
#[expect(clippy::module_inception, reason = "the module is named after its main type")]
mod transform;

pub use self::{
	map::{MapResult, Mappable, Mapping, StepMap},
	mark::MarkRemoval,
	replace::replace_step,
	step::{ReplaceAroundStep, ReplaceStep, Step, StepError},
	structure::{
		can_join, can_split, drop_point, find_wrapping, insert_point, join_point, lift_target,
	},
	text::TextChange,
	transform::{Transform, TransformResult, TypeAttrs},
};

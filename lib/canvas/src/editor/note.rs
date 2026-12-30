//! Sticky notes: new ones in the note style, and the neighbours a note's
//! clone handles and keys go to (tldraw's `getNoteAdjacentPositions` and
//! `getNoteShapeForAdjacentPosition`).

use stencil_math::{DAffine2, DSize, DVec2};

use super::Core;
use crate::{
	geom::{self, DRect},
	model::{Change, Form, Geo, Id, Kind, Label, Op, Shape, Stroke, TextStyle},
};

/// A new note's side, page units (tldraw's `NOTE_SIZE`).
pub const NOTE_SIZE: f64 = 200.0;
/// The room between a note and the neighbour made beside it, page units
/// (tldraw's `ADJACENT_NOTE_MARGIN`).
pub const NOTE_GAP: f64 = 20.0;

/// A side of a note, where a neighbour goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
	/// Above.
	Top,
	/// To the right.
	Right,
	/// Below.
	Bottom,
	/// To the left.
	Left,
}

impl Side {
	/// Every side, clockwise from the top (the clone handles' order).
	pub const ALL: [Self; 4] = [Self::Top, Self::Right, Self::Bottom, Self::Left];
}

/// Whether `shape` is a sticky note.
pub(super) fn is_note(shape: &Shape) -> bool {
	matches!(&shape.kind, Kind::Geo(g) if g.form == Form::Note)
}

/// A new empty note centered on page point `at`, in the note color and
/// label size (its label centered both ways unless the text style says
/// otherwise). Not committed.
pub(super) fn new_note(core: &mut Core, at: DVec2) -> Shape {
	let style = TextStyle { size: core.style.note_size, ..core.style.text };
	let geo = Geo {
		form:       Form::Note,
		w:          NOTE_SIZE,
		h:          NOTE_SIZE,
		stroke:     Stroke { color: core.style.note, ..Stroke::default() },
		fill:       None,
		fill_style: Default::default(),
		label:      Label::new(String::new(), style),
		grown:      DVec2::ZERO,
	};
	core.new_shape(Kind::Geo(geo), at - DVec2::splat(NOTE_SIZE * 0.5))
}

/// The note beside note `id` on `side`, not committed: as big as `id` was
/// before its label grew it, in its color, label style, rotation and
/// parent, [`NOTE_GAP`] from its edge (below its grown bottom), empty.
fn neighbour(core: &mut Core, id: Id, side: Side) -> Option<Shape> {
	let source = core.doc.shape(id).filter(|s| is_note(s))?.clone();
	let Kind::Geo(g) = &source.kind else {
		return None;
	};
	let f = geom::frame(&source);
	let (w, h) = (f.w, (f.h - g.grown.y).max(1.0));
	let corner = match side {
		Side::Top => DVec2::new(f.x, f.y - NOTE_GAP - h),
		Side::Right => DVec2::new(f.x + f.w + NOTE_GAP, f.y),
		Side::Bottom => DVec2::new(f.x, f.y + f.h + NOTE_GAP),
		Side::Left => DVec2::new(f.x - NOTE_GAP - w, f.y),
	};
	// The source's local space → its parent's.
	let placed = DAffine2::from_angle_translation(source.rotation, DVec2::new(source.x, source.y));
	let at = placed.transform_point2(corner);
	let mut label = g.label.clone();
	label.clear();
	let geo = Geo { w, h, label, grown: DVec2::ZERO, ..g.clone() };
	let mut shape = Shape::new(core.ids.mint(), core.top_index(source.parent), Kind::Geo(geo));
	shape.parent = source.parent;
	shape.x = at.x;
	shape.y = at.y;
	shape.rotation = source.rotation;
	shape.opacity = source.opacity;
	Some(shape)
}

/// The note already at the middle of where `shape` would go (another than
/// `except`), topmost first.
fn occupant(core: &Core, shape: &Shape, except: Id) -> Option<Id> {
	let f = geom::frame(shape);
	let m = core.parent_transform(shape.parent)
		* DAffine2::from_angle_translation(shape.rotation, DVec2::new(shape.x, shape.y));
	let center = m.transform_point2(f.center());
	let mut near = Vec::new();
	core
		.doc
		.query(DRect::from_origin_size(center, DSize::ZERO), &mut near);
	core.doc.paint_order().iter().rev().copied().find(|&id| {
		id != except
			&& near.contains(&id)
			&& core.doc.shape(id).is_some_and(|s| {
				is_note(s) && {
					let local = core.doc.transform(id).inverse().transform_point2(center);
					geom::frame(s).contains_inclusive(local)
				}
			})
	})
}

/// Makes the note beside note `id` on `side` (a clone handle's click or
/// drag), unless `visit` and a note already sits there, which it goes to
/// instead of stacking another on it. Selects it; the open undo step takes
/// the new note. The note and whether it is new.
pub(super) fn beside(core: &mut Core, id: Id, side: Side, visit: bool) -> Option<(Id, bool)> {
	let next = neighbour(core, id, side)?;
	if visit && let Some(there) = occupant(core, &next, id) {
		core.set_selection(vec![there]);
		return Some((there, false));
	}
	let made = next.id;
	core.commit(Change::from(Op::Put(next)));
	core.set_selection(vec![made]);
	Some((made, true))
}

/// Goes to the note beside note `id` on `side` and edits its label: the
/// one there, or a new one ([`beside`]) whose edit joins its creation's
/// undo step. Whether there was a note to go from.
pub(super) fn step(core: &mut Core, id: Id, side: Side) -> bool {
	core.mark();
	let Some((next, fresh)) = beside(core, id, side, true) else {
		return false;
	};
	core.begin_edit(next, fresh);
	true
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		editor::{Editor, edit},
		model::{Color, Snapshot, Swatch},
	};

	/// An editor over one 200×200 note at `(0, 0)` grown 60 by its label.
	fn editor() -> (Editor, Id) {
		let mut ed = Editor::new(Snapshot::default(), 7);
		let mut note = new_note(&mut ed.core, DVec2::splat(100.0));
		if let Kind::Geo(g) = &mut note.kind {
			g.h = 260.0;
			g.grown = DVec2::new(0.0, 60.0);
			g.stroke.color = Color::Swatch(Swatch::PINK);
		}
		let id = note.id;
		ed.core.commit(Change::from(Op::Put(note)));
		ed.core.mark();
		(ed, id)
	}

	fn frame_of(ed: &Editor, id: Id) -> DRect {
		let s = ed.core.doc.shape(id).unwrap();
		geom::frame(s).transform(&ed.core.doc.transform(id))
	}

	#[test]
	fn neighbours_sit_a_gap_from_each_edge_at_the_size_given() {
		let (mut ed, id) = editor();
		let mut at = Vec::new();
		for side in Side::ALL {
			let (made, new) = beside(&mut ed.core, id, side, true).unwrap();
			assert!(new);
			let f = frame_of(&ed, made);
			at.push((f.x, f.y, f.w, f.h));
			let s = ed.core.doc.shape(made).unwrap();
			let Kind::Geo(g) = &s.kind else {
				unreachable!()
			};
			assert_eq!(g.stroke.color, Color::Swatch(Swatch::PINK), "its color");
			assert!(g.label.text.is_empty() && g.grown == DVec2::ZERO);
		}
		assert_eq!(at, [
			(0.0, -220.0, 200.0, 200.0),
			(220.0, 0.0, 200.0, 200.0),
			(0.0, 280.0, 200.0, 200.0),
			(-220.0, 0.0, 200.0, 200.0),
		]);
	}

	#[test]
	fn stepping_to_a_side_visits_the_note_there_instead_of_stacking() {
		let (mut ed, id) = editor();
		assert!(step(&mut ed.core, id, Side::Right));
		let right = ed.core.editing.as_ref().unwrap().id;
		assert_ne!(right, id);
		edit::end(&mut ed.core);
		let count = ed.core.doc.snapshot().shapes.len();
		assert!(step(&mut ed.core, right, Side::Left), "back left");
		assert_eq!(ed.core.editing.as_ref().map(|e| e.id), Some(id), "the first note again");
		assert_eq!(ed.core.doc.snapshot().shapes.len(), count, "nothing new");
		// A clone handle's drag always makes one.
		let (made, new) = beside(&mut ed.core, right, Side::Left, false).unwrap();
		assert!(new && made != id);
	}

	#[test]
	fn only_notes_have_neighbours() {
		let (mut ed, id) = editor();
		let mut rect = ed.core.doc.shape(id).unwrap().clone();
		if let Kind::Geo(g) = &mut rect.kind {
			g.form = Form::Rect;
		}
		ed.core.commit(Change::from(Op::Put(rect)));
		assert!(beside(&mut ed.core, id, Side::Right, true).is_none());
		assert!(!step(&mut ed.core, id, Side::Right));
	}
}

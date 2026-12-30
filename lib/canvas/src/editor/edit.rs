//! In-place text edits: opening them over a shape's text, showing what is
//! typed in the document as it is typed (sizing text boxes through the
//! host's measurer), and ending them.
//!
//! The document follows the edit live, as in tldraw: every keystroke
//! rewrites the shape inside the edit's one undo step (a fresh box's
//! creation step), so its selection box, bound arrows and other windows
//! keep up. Ending an edit keeps what was typed (Escape too, as in tldraw
//! and Freeform); undo takes the whole edit back.

use stencil_math::{DSize, DVec2};

use super::{Core, Draft, Editing, Measure};
use crate::{
	geom::{self, DRect},
	model::{Align, Bold, Change, Form, Id, Kind, Look, Meta, Op, Shape, Styled, TextStyle},
	render::ARROW_LABEL_SIZE,
};

/// The edit of `id`'s text, as it lays out now; `None` for shapes without
/// editable text (and missing ones).
pub(super) fn open(core: &Core, id: Id, fresh: bool) -> Option<Editing> {
	let shape = core.doc.shape(id)?;
	let (style, area, width, fit) = area(shape)?;
	let written = match &shape.kind {
		Kind::Text(t) => t.styled(),
		Kind::Geo(g) if !g.form.is_open() => g.label.styled(),
		Kind::Polygon(p) => p.label.styled(),
		Kind::Arrow(a) => Styled::plain(&a.label, &style),
		_ => return None,
	};
	let m = core.doc.transform(id);
	Some(Editing {
		id,
		text: written.text.to_owned(),
		bold: Bold::of(written),
		style,
		look: core.doc.meta().look,
		corners: area.corners().map(|c| m.transform_point2(c)),
		width,
		fit,
		fresh,
	})
}

/// Where `shape`'s text lays out, locally: its style, box, wrap width and
/// whether it shrinks to fit the box.
fn area(shape: &Shape) -> Option<(TextStyle, DRect, Option<f64>, bool)> {
	Some(match &shape.kind {
		Kind::Text(t) => {
			let area = geom::frame(shape);
			(t.style, area, (!t.autosize).then_some(area.w), false)
		},
		Kind::Geo(g) if !g.form.is_open() => {
			let area = geom::text_box(shape).unwrap_or_default();
			// A note writes in the ink that reads on its paper.
			let style = if g.form == Form::Note {
				TextStyle { color: crate::theme::note_ink(g.stroke.color), ..g.label.style }
			} else {
				g.label.style
			};
			(style, area, Some(area.w), true)
		},
		Kind::Polygon(p) => {
			let area = geom::text_box(shape).unwrap_or_default();
			(p.label.style, area, Some(area.w), true)
		},
		Kind::Arrow(a) => {
			let style = TextStyle {
				color: a.stroke.color,
				size: ARROW_LABEL_SIZE,
				bold: true,
				..TextStyle::default()
			};
			let at = geom::arrow_label_at(a);
			let area = geom::label_box(a).unwrap_or_else(|| DRect::from_origin_size(at, DSize::ZERO));
			(style, area, None, false)
		},
		_ => return None,
	})
}

/// Brings the open edit's box, style and look up to date with its shape
/// (typing grew it, a style or a remote change moved it); the edit ends
/// without a trace when its shape is gone.
pub(super) fn follow(core: &mut Core) {
	let Some(editing) = core.editing.take() else {
		return;
	};
	core.editing = open(core, editing.id, editing.fresh).map(|next| Editing {
		text: editing.text,
		bold: editing.bold,
		..next
	});
}

/// Shows `draft` in the edited shape as typed, in the edit's undo step: a
/// text box takes it and refits ([`retexted`]), a label changes in its box.
pub fn retype(core: &mut Core, draft: Draft<'_>, measure: &mut dyn Measure) {
	let Some(editing) = &core.editing else {
		return;
	};
	if let Some(shape) = core.doc.shape(editing.id)
		&& let Some(next) = retexted(shape, draft, core.doc.meta().look, measure)
		&& next != *shape
	{
		core.commit(Change::from(Op::Put(next)));
	}
	follow(core);
}

/// Ends the edit with `draft` ([`retype`], then [`end`]).
pub fn commit(core: &mut Core, draft: Draft<'_>, measure: &mut dyn Measure) {
	retype(core, draft, measure);
	end(core);
}

/// Ends the edit keeping what was typed, sealing its undo step: a text
/// box left empty is deleted (a fresh one without a trace). Whether the
/// edit was discarded that way, leaving nothing to undo.
pub fn end(core: &mut Core) -> bool {
	let Some(editing) = core.editing.take() else {
		return false;
	};
	let emptied = core
		.doc
		.shape(editing.id)
		.is_some_and(|s| matches!(&s.kind, Kind::Text(t) if t.text.trim().is_empty()));
	if emptied && editing.fresh {
		core.bail();
		core.mark();
		return true;
	}
	if emptied {
		core.delete(&[editing.id]);
	}
	core.mark();
	false
}

/// `shape` showing `draft`: a text box takes it and refits ([`fit`]), a
/// labelled shape grows or shrinks back to fit it ([`fit`]), an arrow's
/// label is trimmed and always bold;
/// `None` for kinds without text (and the open forms).
pub fn retexted(
	shape: &Shape,
	draft: Draft<'_>,
	look: Look,
	measure: &mut dyn Measure,
) -> Option<Shape> {
	let mut next = shape.clone();
	let (text, style, spans) = match &mut next.kind {
		Kind::Text(t) => (&mut t.text, &mut t.style, &mut t.bold),
		Kind::Geo(g) if g.form.is_open() => return None,
		Kind::Geo(g) => (&mut g.label.text, &mut g.label.style, &mut g.label.bold),
		Kind::Polygon(p) => (&mut p.label.text, &mut p.label.style, &mut p.label.bold),
		Kind::Arrow(a) => {
			draft.text.trim().clone_into(&mut a.label);
			return Some(next);
		},
		Kind::Line(_) | Kind::Curve(_) | Kind::Ink(_) | Kind::Image(_) | Kind::Group => return None,
	};
	let bold = draft.bold.cloned().unwrap_or_else(|| {
		let mut bold = Bold::of(Styled { text, bold: spans.ranges(), style });
		bold.follow(text, draft.text);
		bold
	});
	draft.text.clone_into(text);
	(style.bold, *spans) = bold.settled(text);
	fit(&mut next, look, measure);
	Some(next)
}

/// Sizes `shape` to its text: an autosized text box takes the text's
/// unwrapped size, keeping its alignment edge; a fixed-width box wraps and
/// takes the text's height; a closed box shape or polygon takes the size it
/// was given plus what its label needs ([`geom::fit_label`]), so it grows
/// as the label does and shrinks back as it gets shorter, as tldraw's do.
/// Other shapes are left alone.
pub fn fit(shape: &mut Shape, look: Look, measure: &mut dyn Measure) {
	let label = match &shape.kind {
		Kind::Geo(g) if !g.form.is_open() => Some(&g.label),
		Kind::Polygon(p) => Some(&p.label),
		_ => None,
	};
	if let Some(label) = label.cloned() {
		geom::fit_label(shape, &mut |w| measure.measure(label.styled(), look, Some(w)).y);
		return;
	}
	let Kind::Text(t) = &mut shape.kind else {
		return;
	};
	if t.autosize {
		let size = measure.measure(t.styled(), look, None);
		let (w, h) = (size.x.max(1.0), size.y.max(1.0));
		let dx = match t.style.align {
			Align::Start => 0.0,
			Align::Center => (t.w - w) * 0.5,
			Align::End => t.w - w,
		};
		let shift = DVec2::from_angle(shape.rotation).rotate(DVec2::new(dx, 0.0));
		shape.x += shift.x;
		shape.y += shift.y;
		t.w = w;
		t.h = h;
	} else {
		let size = measure.measure(t.styled(), look, Some(t.w));
		t.h = size.y.max(1.0);
	}
}

/// Sets the document look with every text box refitted to it, in the open
/// undo step.
pub fn set_look(core: &mut Core, look: Look, measure: &mut dyn Measure) {
	core.commit(Change::from(Op::Meta(Meta { look, ..*core.doc.meta() })));
	let ops = refit_all(core, look, measure);
	core.commit(Change { ops });
}

/// Every text box and labelled shape refitted under `look` (after a look
/// change), as ops.
pub fn refit_all(core: &Core, look: Look, measure: &mut dyn Measure) -> Vec<Op> {
	core
		.doc
		.paint_order()
		.iter()
		.filter_map(|&id| core.doc.shape(id))
		.filter(|s| matches!(s.kind, Kind::Text(_) | Kind::Geo(_) | Kind::Polygon(_)))
		.filter_map(|s| {
			let mut next = s.clone();
			fit(&mut next, look, measure);
			(next != *s).then_some(Op::Put(next))
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use stencil_math::Vec2;
	use stencil_ui::{Key, Modifiers, PointerType};

	use super::*;
	use crate::{
		editor::{Button, Command, Editor, Pointer},
		model::{
			Arrow, Bind, BoldSpans, Form, Geo, Heads, Label, Route, Snapshot, Stroke, Terminal, Text,
			ZIndex,
		},
	};

	/// Monospaced text: 0.6 em per char, 1.2 em per line, wrapping by
	/// characters at the width.
	struct Mono;

	impl Measure for Mono {
		fn measure(&mut self, text: Styled<'_>, _: Look, width: Option<f64>) -> DVec2 {
			let Styled { text, style, .. } = text;
			let em = f64::from(style.size);
			let lines: Vec<f64> = text
				.split('\n')
				.map(|l| l.chars().count() as f64 * em * 0.6)
				.collect();
			let longest = lines.iter().copied().fold(0.0, f64::max);
			let rows: f64 = match width {
				Some(w) => lines.iter().map(|l| (l / w).ceil().max(1.0)).sum(),
				None => lines.len() as f64,
			};
			DVec2::new(width.map_or(longest, |w| longest.min(w)), rows * em * 1.2)
		}
	}

	fn text_box(text: &str, x: f64, align: Align) -> Shape {
		let style = TextStyle { align, ..TextStyle::default() };
		let w = text.chars().count() as f64 * 18.0 * 0.6;
		let kind = Kind::Text(Text {
			text: text.into(),
			w,
			h: 21.6,
			style,
			autosize: true,
			bold: BoldSpans::NONE,
		});
		let mut s = Shape::new(Id(1), ZIndex::first(), kind);
		s.x = x;
		s
	}

	fn editing(shapes: Vec<Shape>, id: Id) -> Editor {
		let mut ed = Editor::new(Snapshot { shapes, ..Snapshot::default() }, 7);
		ed.select(&[id]);
		assert!(ed.run(Command::EditText));
		ed
	}

	fn text_of(ed: &Editor, id: Id) -> Option<(String, f64, f64)> {
		match &ed.doc().shape(id)?.kind {
			Kind::Text(t) => Some((t.text.clone(), ed.doc().shape(id)?.x, t.w)),
			_ => None,
		}
	}

	#[test]
	fn typing_grows_the_box_live_keeping_its_alignment_edge_as_one_step() {
		let mut ed = editing(vec![text_box("hi", 100.0, Align::End)], Id(1));
		let right = 100.0 + 2.0 * 18.0 * 0.6;
		ed.edit_text("hi there", &mut Mono);
		let (_, x, w) = text_of(&ed, Id(1)).expect("a text box");
		assert!((w - 8.0 * 18.0 * 0.6).abs() < 1e-9, "grew as typed: {w}");
		assert!((x + w - right).abs() < 1e-9, "the right edge holds");
		let chrome = ed.overlay().selection.as_ref().expect("selected").corners;
		assert!((chrome[0].x - x).abs() < 1e-9 && (chrome[1].x - right).abs() < 1e-9);
		let e = ed.editing().expect("still editing");
		assert!((e.corners[0].x - x).abs() < 1e-9, "the host's editor follows the box");
		assert_eq!(e.text, "hi", "the text the edit began with");
		ed.edit_text("hi there!", &mut Mono);
		ed.commit_edit("hi there!", &mut Mono);
		assert!(ed.run(Command::Undo));
		assert_eq!(text_of(&ed, Id(1)), Some(("hi".into(), 100.0, 2.0 * 18.0 * 0.6)));
		assert!(!ed.can(Command::Undo), "the whole edit was one step");
	}

	#[test]
	fn a_label_grows_its_shape_as_typed_and_bound_arrows_follow() {
		let style = TextStyle { size: 20.0, ..TextStyle::default() };
		let geo = Geo {
			form:       Form::Rect,
			w:          120.0,
			h:          40.0,
			stroke:     Stroke::default(),
			fill:       None,
			label:      Label::new(String::new(), style),
			fill_style: Default::default(),
			grown:      DVec2::ZERO,
		};
		let boxed = Shape::new(Id(1), ZIndex::first(), Kind::Geo(geo));
		let bind = Bind { target: Id(1), anchor: DVec2::new(0.5, 1.0), precise: true };
		let arrow = Arrow {
			start:     Terminal { point: DVec2::new(60.0, 200.0), bind: None },
			end:       Terminal { point: DVec2::new(60.0, 40.0), bind: Some(bind) },
			route:     Route::Straight,
			bend:      None,
			waypoints: Vec::new(),
			stroke:    Stroke::default(),
			heads:     Heads::default(),
			label:     String::new(),
			label_at:  0.5,
		};
		let above = ZIndex::between(Some(&ZIndex::first()), None);
		let arrow = Shape::new(Id(2), above, Kind::Arrow(arrow));
		let mut ed = editing(vec![boxed, arrow], Id(1));
		ed.edit_text("a label far too long for one line of this box", &mut Mono);
		let Some(Kind::Geo(g)) = ed.doc().shape(Id(1)).map(|s| &s.kind) else {
			panic!("the box");
		};
		assert!(g.h > 40.0, "the box grew to its label: {}", g.h);
		let h = g.h;
		let Some(Kind::Arrow(a)) = ed.doc().shape(Id(2)).map(|s| &s.kind) else {
			panic!("the arrow");
		};
		assert!((a.end.point.y - h).abs() < 1e-6, "the bound end follows: {:?}", a.end.point);
		let e = ed.editing().expect("editing");
		assert!(e.corners[3].y > 40.0, "the label's box follows: {:?}", e.corners);
	}

	#[test]
	fn a_finger_double_tap_edits_a_label() {
		let geo = Geo {
			form:       Form::Rect,
			w:          160.0,
			h:          100.0,
			stroke:     Stroke::default(),
			fill:       None,
			label:      Label::default(),
			fill_style: Default::default(),
			grown:      DVec2::ZERO,
		};
		let shape = Shape::new(Id(1), ZIndex::first(), Kind::Geo(geo));
		let mut ed = Editor::new(Snapshot { shapes: vec![shape], ..Snapshot::default() }, 7);
		let tap = |clicks: u32, time: f64| Pointer {
			id: 3,
			device: PointerType::Touch,
			button: Button::Primary,
			pos: DVec2::new(80.0, 50.0),
			pressure: 0.5,
			tilt: Vec2::ZERO,
			mods: Modifiers::default(),
			time,
			clicks,
			primary: true,
			predicted: Vec::new(),
		};
		ed.pointer_down(&tap(1, 0.0));
		ed.pointer_up(&tap(1, 60.0));
		ed.pointer_down(&tap(2, 200.0));
		ed.pointer_up(&tap(2, 260.0));
		assert_eq!(ed.editing().map(|e| e.id), Some(Id(1)));
	}

	#[test]
	fn escape_keeps_what_was_typed() {
		let mut ed = editing(vec![text_box("hello", 0.0, Align::Start)], Id(1));
		ed.edit_text("kept", &mut Mono);
		assert!(ed.key_down(&Key::Escape, Modifiers::default()));
		assert!(ed.editing().is_none());
		assert_eq!(text_of(&ed, Id(1)).map(|t| t.0).as_deref(), Some("kept"));
	}

	#[test]
	fn emptying_a_box_deletes_it_and_undo_brings_it_back_whole() {
		let mut ed = editing(vec![text_box("hello", 0.0, Align::Start)], Id(1));
		ed.edit_text("", &mut Mono);
		ed.commit_edit("", &mut Mono);
		assert!(ed.doc().shape(Id(1)).is_none());
		assert!(ed.run(Command::Undo));
		assert_eq!(text_of(&ed, Id(1)).map(|t| t.0).as_deref(), Some("hello"));
	}

	#[test]
	fn undo_mid_edit_takes_back_just_that_edit() {
		let mut ed = editing(vec![text_box("hello", 0.0, Align::Start)], Id(1));
		ed.commit_edit("first", &mut Mono);
		ed.run(Command::EditText);
		ed.edit_text("second", &mut Mono);
		assert!(ed.run(Command::Undo));
		assert!(ed.editing().is_none());
		assert_eq!(text_of(&ed, Id(1)).map(|t| t.0).as_deref(), Some("first"));
		// A new box left empty: the undo only takes it away.
		let fresh = ed.core.new_text(DVec2::new(400.0, 400.0));
		let id = fresh.id;
		ed.core.mark();
		ed.core.commit(Change::from(Op::Put(fresh)));
		ed.core.begin_edit(id, true);
		assert!(ed.run(Command::Undo));
		assert!(ed.doc().shape(id).is_none());
		assert_eq!(text_of(&ed, Id(1)).map(|t| t.0).as_deref(), Some("first"));
	}
}

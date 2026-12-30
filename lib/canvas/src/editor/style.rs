//! The current style: defaults, what the inspector shows for a selection,
//! and style edits applied to shapes.

use super::{
	Core, DEFAULT_FILL, EraseMode, Has, Inspect, Measure, Style, StyleEdit, Tool, edit, note,
};
use crate::{
	ink::{self, Brush},
	model::{
		BoldSpans, Change, Color, Dash, FillStyle, Form, Head, Heads, Kind, Op, Pen, Route, Shape,
		Swatch, TextStyle,
	},
};

impl Default for Style {
	fn default() -> Self {
		Self {
			color:       Color::Swatch(Swatch::INK),
			fill:        None,
			fill_style:  FillStyle::Solid,
			width:       2.0,
			dash:        Dash::Solid,
			opacity:     1.0,
			text:        TextStyle::default(),
			ink:         4.0,
			brush:       Brush::Pen,
			highlighter: 8.0,
			marker:      Color::Swatch(Swatch::YELLOW),
			note:        Color::Swatch(Swatch::YELLOW),
			note_size:   24.0,
			heads:       Heads { start: Head::None, end: Head::Open, size: None },
			route:       Route::Straight,
			spline:      false,
			eraser:      24.0,
			erase:       EraseMode::Object,
		}
	}
}

impl Inspect {
	/// The style fields one shape has, as the inspector shows it selected
	/// alone.
	#[must_use]
	pub fn of(shape: &Shape) -> Self {
		let mut out = Self { opacity: Some(shape.opacity), ..Self::default() };
		let text = |out: &mut Self, t: &TextStyle| {
			out.size = Some(t.size);
			out.align = Some(t.align);
			out.bold = Some(t.bold);
			out.italic = Some(t.italic);
			out.underline = Some(t.underline);
			out.has.text = true;
		};
		// Only a label in a box has somewhere to sit vertically.
		let label = |out: &mut Self, t: &TextStyle| {
			text(out, t);
			out.valign = Some(t.valign);
			out.has.label = true;
		};
		let fill = |out: &mut Self, fill: Option<Color>, style: FillStyle| {
			out.fill = Some(fill);
			out.fill_style = Some(fill.map(|_| style));
			out.has.fill = true;
		};
		match &shape.kind {
			// A note's color is its paper; it has no outline, fill or form to
			// swap.
			Kind::Geo(g) if g.form == Form::Note => {
				out.color = Some(g.stroke.color);
				label(&mut out, &g.label.style);
			},
			Kind::Geo(g) => {
				out.color = Some(g.stroke.color);
				out.width = Some(g.stroke.width);
				out.dash = Some(g.stroke.dash);
				out.has.stroke = true;
				// A bracket or brace is a stroke: nothing to fill or label.
				if !g.form.is_open() {
					fill(&mut out, g.fill, g.fill_style);
					out.form = Some(g.form);
					out.has.form = true;
					label(&mut out, &g.label.style);
				}
			},
			Kind::Polygon(p) => {
				out.color = Some(p.stroke.color);
				fill(&mut out, p.fill, p.fill_style);
				out.width = Some(p.stroke.width);
				out.dash = Some(p.stroke.dash);
				out.has.stroke = true;
				label(&mut out, &p.label.style);
			},
			Kind::Curve(c) => {
				out.color = Some(c.stroke.color);
				out.width = Some(c.stroke.width);
				out.dash = Some(c.stroke.dash);
				out.has.stroke = true;
				if c.closed {
					fill(&mut out, c.fill, c.fill_style);
				}
			},
			Kind::Line(l) => {
				out.color = Some(l.stroke.color);
				out.width = Some(l.stroke.width);
				out.dash = Some(l.stroke.dash);
				out.heads = Some(l.heads);
				out.spline = Some(l.spline);
				out.has.stroke = true;
				out.has.heads = true;
				out.has.spline = true;
			},
			Kind::Arrow(a) => {
				out.color = Some(a.stroke.color);
				out.width = Some(a.stroke.width);
				out.dash = Some(a.stroke.dash);
				out.heads = Some(a.heads);
				out.route = Some(a.route);
				out.has.stroke = true;
				out.has.heads = true;
				out.has.route = true;
			},
			Kind::Ink(i) => {
				out.color = Some(i.color);
				out.ink = Some(i.size);
				out.has.ink = true;
				out.brush = Brush::of(i);
				out.has.brush = out.brush.is_some();
				// Only a loop of pen ink has an inside.
				if i.closed && i.pen == Pen::Ink {
					fill(&mut out, i.fill, i.fill_style);
				}
			},
			Kind::Text(t) => {
				out.color = Some(t.style.color);
				text(&mut out, &t.style);
			},
			Kind::Image(_) | Kind::Group => {},
		}
		out
	}
}

/// The inspector over shapes `all`: each field the value every shape that
/// has it agrees on, else `None` (once two differ it stays mixed, whatever
/// follows); capabilities add up.
fn merge(all: &[Inspect]) -> Inspect {
	fn agree<T: PartialEq + Copy>(values: impl Iterator<Item = Option<T>>) -> Option<T> {
		let mut out = None;
		for value in values.flatten() {
			match out {
				None => out = Some(value),
				Some(seen) if seen != value => return None,
				Some(_) => {},
			}
		}
		out
	}
	let any = |f: fn(&Has) -> bool| all.iter().any(|i| f(&i.has));
	Inspect {
		color:      agree(all.iter().map(|i| i.color)),
		fill:       agree(all.iter().map(|i| i.fill)),
		fill_style: agree(all.iter().map(|i| i.fill_style)),
		width:      agree(all.iter().map(|i| i.width)),
		dash:       agree(all.iter().map(|i| i.dash)),
		opacity:    agree(all.iter().map(|i| i.opacity)),
		size:       agree(all.iter().map(|i| i.size)),
		align:      agree(all.iter().map(|i| i.align)),
		valign:     agree(all.iter().map(|i| i.valign)),
		bold:       agree(all.iter().map(|i| i.bold)),
		italic:     agree(all.iter().map(|i| i.italic)),
		underline:  agree(all.iter().map(|i| i.underline)),
		ink:        agree(all.iter().map(|i| i.ink)),
		brush:      agree(all.iter().map(|i| i.brush)),
		heads:      agree(all.iter().map(|i| i.heads)),
		route:      agree(all.iter().map(|i| i.route)),
		spline:     agree(all.iter().map(|i| i.spline)),
		form:       agree(all.iter().map(|i| i.form)),
		has:        Has {
			stroke: any(|h| h.stroke),
			fill:   any(|h| h.fill),
			text:   any(|h| h.text),
			ink:    any(|h| h.ink),
			brush:  any(|h| h.brush),
			heads:  any(|h| h.heads),
			route:  any(|h| h.route),
			spline: any(|h| h.spline),
			label:  any(|h| h.label),
			form:   any(|h| h.form),
		},
	}
}

/// The inspector over the selection's shapes, or over `tool`'s defaults
/// when nothing is selected.
#[must_use]
pub fn inspect(core: &Core, tool: Tool) -> Inspect {
	let leaves = core.leaves(&core.selection);
	if !leaves.is_empty() {
		let all: Vec<Inspect> = leaves
			.iter()
			.filter_map(|&id| core.doc.shape(id))
			.map(Inspect::of)
			.collect();
		return merge(&all);
	}
	let s = &core.style;
	let has = match tool {
		// The pen's loops take the fill.
		Tool::Draw => Has { ink: true, brush: true, fill: true, ..Has::default() },
		Tool::Highlight => Has { ink: true, ..Has::default() },
		Tool::Arrow => Has { stroke: true, heads: true, route: true, ..Has::default() },
		Tool::Line => Has { stroke: true, heads: true, spline: true, ..Has::default() },
		Tool::Geo(Form::Note) => Has { text: true, label: true, ..Has::default() },
		Tool::Geo(form) if form.is_open() => Has { stroke: true, ..Has::default() },
		Tool::Geo(_) | Tool::Polygon => {
			Has { stroke: true, fill: true, text: true, label: true, ..Has::default() }
		},
		Tool::Curve => Has { stroke: true, fill: true, ..Has::default() },
		Tool::Text => Has { text: true, ..Has::default() },
		Tool::Laser | Tool::Eraser => Has::default(),
		Tool::Select | Tool::Lasso | Tool::Hand => Has {
			stroke: true,
			fill:   true,
			text:   true,
			ink:    true,
			brush:  true,
			heads:  true,
			route:  true,
			spline: true,
			label:  true,
			form:   false,
		},
	};
	let note = tool == Tool::Geo(Form::Note);
	Inspect {
		color: Some(if tool == Tool::Highlight {
			s.marker
		} else if note {
			s.note
		} else {
			s.color
		}),
		fill: Some(s.fill),
		fill_style: Some(s.fill.map(|_| s.fill_style)),
		width: Some(s.width),
		dash: Some(s.dash),
		opacity: Some(s.opacity),
		size: Some(if note { s.note_size } else { s.text.size }),
		align: Some(s.text.align),
		valign: Some(s.text.valign),
		bold: Some(s.text.bold),
		italic: Some(s.text.italic),
		underline: Some(s.text.underline),
		ink: Some(if tool == Tool::Highlight {
			s.highlighter
		} else {
			s.ink
		}),
		brush: (tool != Tool::Highlight).then_some(s.brush),
		heads: Some(s.heads),
		route: Some(s.route),
		spline: Some(s.spline),
		// New shapes take the shape tool's form.
		form: None,
		has,
	}
}

/// Remembers `edit` in `style` for new sticky notes: their own color and
/// label size; the rest as for other shapes ([`remember`]).
pub const fn remember_note(style: &mut Style, edit: StyleEdit, pen: Pen) {
	match edit {
		StyleEdit::Color(c) => style.note = c,
		StyleEdit::FontSize(s) => style.note_size = s.max(1.0),
		_ => remember(style, edit, pen),
	}
}

/// Remembers `edit` in `style` (for new shapes); `pen` picks which ink
/// size an [`StyleEdit::InkSize`] sets.
pub const fn remember(style: &mut Style, edit: StyleEdit, pen: Pen) {
	match edit {
		StyleEdit::Color(c) => match pen {
			Pen::Ink => {
				style.color = c;
				style.text.color = c;
			},
			Pen::Highlighter => style.marker = c,
		},
		StyleEdit::Fill(f) => style.fill = f,
		StyleEdit::FillStyle(None) => style.fill = None,
		StyleEdit::FillStyle(Some(f)) => {
			style.fill_style = f;
			if style.fill.is_none() {
				style.fill = Some(DEFAULT_FILL);
			}
		},
		StyleEdit::Width(w) => style.width = w.clamp(0.5, 32.0),
		StyleEdit::Dash(d) => style.dash = d,
		StyleEdit::Opacity(o) => style.opacity = o.clamp(0.0, 1.0),
		StyleEdit::FontSize(s) => style.text.size = s.max(1.0),
		StyleEdit::Align(a) => style.text.align = a,
		StyleEdit::VAlign(v) => style.text.valign = v,
		StyleEdit::Bold(b) => style.text.bold = b,
		StyleEdit::Italic(i) => style.text.italic = i,
		StyleEdit::Underline(u) => style.text.underline = u,
		StyleEdit::InkSize(s) => match pen {
			Pen::Ink => style.ink = s.max(0.5),
			Pen::Highlighter => style.highlighter = s.max(0.5),
		},
		StyleEdit::Brush(b) => style.brush = b,
		StyleEdit::StartHead(h) => style.heads.start = h,
		StyleEdit::EndHead(h) => style.heads.end = h,
		StyleEdit::Route(r) => style.route = r,
		StyleEdit::Spline(s) => style.spline = s,
		StyleEdit::Eraser(d) => style.eraser = d.clamp(4.0, 96.0),
		StyleEdit::EraseMode(m) => style.erase = m,
		StyleEdit::Form(_) => {},
	}
}

/// `shape` with `edit` applied where it has the field; `None` when it has
/// none of it (or already matches).
#[must_use]
pub fn apply(shape: &Shape, edit: StyleEdit) -> Option<Shape> {
	let mut s = shape.clone();
	let text = |t: &mut TextStyle, bold: &mut BoldSpans| match edit {
		StyleEdit::Color(c) => t.color = c,
		StyleEdit::FontSize(v) => t.size = v.max(1.0),
		StyleEdit::Align(a) => t.align = a,
		StyleEdit::VAlign(v) => t.valign = v,
		StyleEdit::Bold(b) => {
			t.bold = b;
			*bold = BoldSpans::NONE;
		},
		StyleEdit::Italic(i) => t.italic = i,
		StyleEdit::Underline(u) => t.underline = u,
		_ => {},
	};
	let stroke = |st: &mut crate::model::Stroke| match edit {
		StyleEdit::Color(c) => st.color = c,
		StyleEdit::Width(w) => st.width = w.clamp(0.5, 32.0),
		StyleEdit::Dash(d) => st.dash = d,
		_ => {},
	};
	let heads = |h: &mut Heads| match edit {
		StyleEdit::StartHead(v) => h.start = v,
		StyleEdit::EndHead(v) => h.end = v,
		_ => {},
	};
	let fill = |fill: &mut Option<Color>, style: &mut FillStyle| match edit {
		StyleEdit::Fill(f) => *fill = f,
		StyleEdit::FillStyle(None) => *fill = None,
		StyleEdit::FillStyle(Some(f)) => {
			*style = f;
			if fill.is_none() {
				*fill = Some(DEFAULT_FILL);
			}
		},
		_ => {},
	};
	if let StyleEdit::Opacity(o) = edit {
		s.opacity = o.clamp(0.0, 1.0);
	}
	match &mut s.kind {
		Kind::Geo(g) => {
			stroke(&mut g.stroke);
			text(&mut g.label.style, &mut g.label.bold);
			// A note is paper in its color: no fill of its own.
			if !g.form.is_open() && g.form != Form::Note {
				fill(&mut g.fill, &mut g.fill_style);
			}
			// Closed forms swap among themselves: a bracket has no inside,
			// label or arrow bindings to keep, and a note is a tool of its
			// own (as in tldraw, where it is another kind of shape).
			if let StyleEdit::Form(f) = edit
				&& !g.form.is_open()
				&& !f.is_open()
				&& g.form != Form::Note
				&& f != Form::Note
			{
				g.form = f;
			}
		},
		Kind::Polygon(p) => {
			stroke(&mut p.stroke);
			text(&mut p.label.style, &mut p.label.bold);
			fill(&mut p.fill, &mut p.fill_style);
		},
		Kind::Curve(c) => {
			stroke(&mut c.stroke);
			if c.closed {
				fill(&mut c.fill, &mut c.fill_style);
			}
		},
		Kind::Line(l) => {
			stroke(&mut l.stroke);
			heads(&mut l.heads);
			if let StyleEdit::Spline(on) = edit {
				l.spline = on;
			}
		},
		Kind::Arrow(a) => {
			stroke(&mut a.stroke);
			heads(&mut a.heads);
			if let StyleEdit::Route(r) = edit {
				a.route = r;
			}
		},
		Kind::Ink(i) => match edit {
			StyleEdit::Color(c) => i.color = c,
			StyleEdit::InkSize(v) => i.size = v.max(0.5),
			StyleEdit::Brush(b) => ink::rebrush(i, b),
			StyleEdit::Fill(_) | StyleEdit::FillStyle(_) if i.closed && i.pen == Pen::Ink => {
				fill(&mut i.fill, &mut i.fill_style);
			},
			_ => {},
		},
		Kind::Text(t) => text(&mut t.style, &mut t.bold),
		Kind::Image(_) | Kind::Group => {},
	}
	(s != *shape).then_some(s)
}

/// Whether `edit` changes how text measures (or the room a label gets), so
/// text boxes and labelled shapes refit to it.
pub const fn refits(edit: StyleEdit) -> bool {
	matches!(
		edit,
		StyleEdit::FontSize(_) | StyleEdit::Bold(_) | StyleEdit::Italic(_) | StyleEdit::Form(_)
	)
}

/// Applies `edit` to every selected shape that has the field (one undo
/// step) and remembers it for new shapes; text refits to `measure`
/// ([`refits`]: `None` only for edits that never refit).
pub fn set(core: &mut Core, tool: Tool, edit: StyleEdit, mut measure: Option<&mut dyn Measure>) {
	let leaves = core.leaves(&core.selection);
	let pen = leaves
		.iter()
		.find_map(|&id| match core.doc.shape(id).map(|s| &s.kind) {
			Some(Kind::Ink(i)) => Some(i.pen),
			_ => None,
		})
		.unwrap_or(if tool == Tool::Highlight {
			Pen::Highlighter
		} else {
			Pen::Ink
		});
	// Notes keep their own color and size: the note tool's, or a selection
	// of notes only.
	let notes = if leaves.is_empty() {
		tool == Tool::Geo(Form::Note)
	} else {
		leaves
			.iter()
			.all(|&id| core.doc.shape(id).is_some_and(note::is_note))
	};
	if notes {
		remember_note(&mut core.style, edit, pen);
	} else {
		remember(&mut core.style, edit, pen);
	}
	let look = core.doc.meta().look;
	let ops: Vec<Op> = leaves
		.iter()
		.filter(|&&id| !core.locked(id))
		.filter_map(|&id| apply(core.doc.shape(id)?, edit))
		.map(|mut s| {
			if refits(edit)
				&& let Some(measure) = measure.as_deref_mut()
			{
				edit::fit(&mut s, look, measure);
			}
			Op::Put(s)
		})
		.collect();
	if ops.is_empty() {
		return;
	}
	core.mark();
	core.commit(Change { ops });
	core.mark();
}

/// The edits that reproduce `shape`'s style on others (paste style).
#[must_use]
pub fn edits(shape: &Shape) -> Vec<StyleEdit> {
	let i = Inspect::of(shape);
	let mut out = Vec::new();
	out.extend(i.color.map(StyleEdit::Color));
	out.extend(i.fill.map(StyleEdit::Fill));
	out.extend(
		i.fill_style
			.flatten()
			.map(|s| StyleEdit::FillStyle(Some(s))),
	);
	out.extend(i.width.map(StyleEdit::Width));
	out.extend(i.dash.map(StyleEdit::Dash));
	out.extend(i.opacity.map(StyleEdit::Opacity));
	out.extend(i.size.map(StyleEdit::FontSize));
	out.extend(i.align.map(StyleEdit::Align));
	out.extend(i.valign.map(StyleEdit::VAlign));
	out.extend(i.ink.map(StyleEdit::InkSize));
	out.extend(i.brush.map(StyleEdit::Brush));
	if let Some(h) = i.heads {
		out.push(StyleEdit::StartHead(h.start));
		out.push(StyleEdit::EndHead(h.end));
	}
	out.extend(i.route.map(StyleEdit::Route));
	out.extend(i.spline.map(StyleEdit::Spline));
	out.extend(i.bold.map(StyleEdit::Bold));
	out.extend(i.italic.map(StyleEdit::Italic));
	out.extend(i.underline.map(StyleEdit::Underline));
	out
}

/// Applies a copied style (from [`edits`]) to the selection as one step.
pub fn paste(core: &mut Core, copied: &[StyleEdit]) {
	let leaves = core.leaves(&core.selection);
	let ops: Vec<Op> = leaves
		.iter()
		.filter(|&&id| !core.locked(id))
		.filter_map(|&id| {
			let shape = core.doc.shape(id)?;
			let styled = copied
				.iter()
				.fold(shape.clone(), |s, &e| apply(&s, e).unwrap_or(s));
			(styled != *shape).then_some(Op::Put(styled))
		})
		.collect();
	if ops.is_empty() {
		return;
	}
	core.mark();
	core.commit(Change { ops });
	core.mark();
}

#[cfg(test)]
mod tests {
	use super::*;

	fn colored(color: Option<Color>) -> Inspect {
		Inspect { color, ..Inspect::default() }
	}

	fn box_of(form: crate::model::Form) -> Shape {
		use crate::model::{Geo, Id, Label, Stroke, ZIndex};
		let label = Label::new("Ship".into(), TextStyle::default());
		let geo = Geo {
			form,
			w: 100.0,
			h: 60.0,
			stroke: Stroke::default(),
			fill: None,
			label,
			fill_style: Default::default(),
			grown: Default::default(),
		};
		Shape::new(Id(1), ZIndex::first(), Kind::Geo(geo))
	}

	#[test]
	fn closed_forms_swap_but_open_ones_stay() {
		use crate::model::Form;
		let rect = box_of(Form::Rect);
		let ellipse = apply(&rect, StyleEdit::Form(Form::Ellipse)).expect("rect → ellipse");
		assert!(
			matches!(&ellipse.kind, Kind::Geo(g) if g.form == Form::Ellipse
			&& g.label.text == "Ship"),
			"the label comes along"
		);
		assert!(apply(&rect, StyleEdit::Form(Form::Bracket)).is_none(), "no open forms");
		assert!(apply(&box_of(Form::Brace), StyleEdit::Form(Form::Rect)).is_none());
		assert!(apply(&rect, StyleEdit::Form(Form::Rect)).is_none(), "already that form");
	}

	#[test]
	fn only_labels_in_boxes_offer_vertical_alignment_and_forms() {
		use crate::model::{Form, Id, Text, ZIndex};
		let rect = Inspect::of(&box_of(Form::Rect));
		assert!(rect.has.label && rect.has.form && rect.valign.is_some());
		assert_eq!(rect.form, Some(Form::Rect));
		let brace = Inspect::of(&box_of(Form::Brace));
		assert!(!brace.has.label && !brace.has.form, "an open form has no inside");
		let text = Text {
			text:     "a".into(),
			w:        10.0,
			h:        10.0,
			style:    TextStyle::default(),
			autosize: true,
			bold:     BoldSpans::NONE,
		};
		let text = Inspect::of(&Shape::new(Id(2), ZIndex::first(), Kind::Text(text)));
		assert!(text.has.text && !text.has.label && text.valign.is_none());
		// A text box beside a box: the box's placement shows, not a mix.
		let both = merge(&[rect, text]);
		assert!(both.has.label && both.valign == rect.valign);
		let ellipse = Inspect::of(&box_of(Form::Ellipse));
		assert_eq!(merge(&[rect, ellipse]).form, None, "two forms are mixed");
	}

	#[test]
	fn a_field_that_differs_anywhere_stays_mixed() {
		let (red, blue) = (Some(Color::Swatch(Swatch::RED)), Some(Color::Swatch(Swatch::BLUE)));
		// Two agree, a third differs: mixed, whichever comes last.
		assert_eq!(merge(&[colored(red), colored(blue), colored(red)]).color, None);
		assert_eq!(merge(&[colored(red), colored(red), colored(blue)]).color, None);
		// Shapes without the field (images) leave the others' agreement.
		assert_eq!(merge(&[colored(red), colored(None), colored(red)]).color, red);
	}
}

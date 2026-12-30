//! In-place text editing: a real `<textarea>` laid over
//! [`Editor::editing`](crate::editor::Editor::editing), set in the face,
//! size, weight, alignment and color the renderer draws the text in, with
//! no padding or border, so it wraps exactly where the committed text will.
//! IME, spelling and the text-field keys come with the textarea. Every
//! change goes into the document as it is typed, so the shape's box, bound
//! arrows and other windows follow live; Esc, ⌘⏎, a press outside or
//! losing focus end the edit keeping the text (as tldraw and Freeform do;
//! the edit is closed before the blur its own focus change causes), and
//! undo takes the edit back as one step.
//!
//! What of the text is bold ([`Bold`]) is the field's behavior: it follows
//! each edit at the caret, the field's own undo restores it, and the style
//! panel's Bold toggles the selected words ([`toggle_bold`]).

use std::{any::Any, ops::Range, rc::Rc};

use stencil_math::DVec2;
use stencil_text::FontSystem;
use stencil_ui::{
	Document, EventKind, FieldBehavior, InlineStyle, Key, NodeId,
	css::{
		CssShared, CssText, FontFamily, GenericFamily, Keyword as K, Property as P, Transform, Value,
	},
};

use super::{Inner, Measurer, chrome, inner_of, settle};
use crate::{
	editor::{Draft, Editing, Measure, Side, StyleEdit},
	model::{Align, Bold, Look, Styled, VAlign},
	text,
	theme::InkColor,
};

/// Measures text as the edit shows it: the empty line the caret sits on
/// after a trailing newline counts (the committed layout leaves it out).
struct EditMeasure<'a>(&'a mut FontSystem);

impl Measure for EditMeasure<'_> {
	fn measure(&mut self, text: Styled<'_>, look: Look, width: Option<f64>) -> DVec2 {
		let layout = text::layout(self.0, text, look, width);
		let extra = if text.text.ends_with('\n') {
			layout.line_height
		} else {
			0.0
		};
		DVec2::new(layout.width, layout.height + extra)
	}
}

impl FieldBehavior for Bold {
	fn edited(&mut self, from: usize, to: usize, inserted: usize) {
		Self::edited(self, from, to, inserted);
	}

	fn bold(&self) -> &[Range<usize>] {
		self.ranges()
	}

	fn save(&self) -> Option<Box<dyn Any + Send + Sync>> {
		Some(Box::new(self.clone()))
	}

	fn restore(&mut self, saved: Option<Box<dyn Any + Send + Sync>>) {
		*self = saved
			.and_then(|saved| saved.downcast().ok())
			.map_or_default(|saved| *saved);
	}
}

/// The textarea's text and what of it is bold.
fn typed(doc: &Document, inner: &Inner) -> (String, Bold) {
	let bold = doc.field_behavior(inner.text).cloned();
	(doc.input_value(inner.text).to_owned(), bold.unwrap_or_default())
}

/// The bytes of an open edit's text the style panel's Bold is about, and
/// the text's length: the selected words, or all of it without a selection.
fn selected(doc: &Document, inner: &Inner) -> Option<(Range<usize>, usize)> {
	inner.state.borrow().edit?;
	let field = doc.node(inner.text).input();
	let len = field.value().len();
	let (caret, anchor) = (field.caret(), field.anchor());
	let range = if caret == anchor {
		0..len
	} else {
		caret.min(anchor)..caret.max(anchor)
	};
	Some((range, len))
}

/// Whether what [`toggle_bold`] would toggle is bold; `None` without an
/// open edit.
pub(super) fn is_bold(doc: &Document, inner: &Inner) -> Option<bool> {
	let (range, _) = selected(doc, inner)?;
	Some(doc.field_behavior::<Bold>(inner.text)?.covers(&range))
}

/// Toggles bold on the words selected in an open edit, or on its whole text
/// without a selection, as a step of the field's undo and part of the
/// edit's one step on the canvas. New shapes take the bold of a whole text,
/// not of some words. Whether an edit was open.
pub(super) fn toggle_bold(doc: &mut Document, inner: &Rc<Inner>) -> bool {
	let Some((range, len)) = selected(doc, inner) else {
		return false;
	};
	let whole = range == (0..len);
	doc.edit_field_behavior(inner.text, |bold: &mut Bold| bold.toggle(range, len));
	retype(doc, inner);
	if whole && let Some(on) = is_bold(doc, inner) {
		let mut st = inner.state.borrow_mut();
		st.editor
			.set_style(StyleEdit::Bold(on), &mut Measurer(&mut doc.fonts));
	}
	settle(doc, inner, true);
	true
}

/// Wires the textarea's handlers.
pub(super) fn wire(doc: &mut Document, area: NodeId, cv_root: NodeId) {
	doc.on_event(area, EventKind::Input, move |doc, _| {
		let Some(inner) = inner_of(doc, cv_root) else {
			return;
		};
		retype(doc, &inner);
		settle(doc, &inner, false);
	});
	doc.on_event(area, EventKind::PointerUp, move |doc, _| reselected(doc, cv_root));
	doc.on_event(area, EventKind::KeyDown, move |doc, ev| {
		let Some(inner) = inner_of(doc, cv_root) else {
			return;
		};
		// ⌘, or a PC's Ctrl: hosts report both as `primary`.
		let commit_key = ev.mods.primary;
		// A note's keys go on to its neighbours, as in tldraw.
		let side = match ev.key {
			Some(Key::Tab) if !commit_key && !ev.mods.alt => Some(if ev.mods.shift {
				Side::Left
			} else {
				Side::Right
			}),
			Some(Key::Enter) if commit_key => Some(if ev.mods.shift {
				Side::Top
			} else {
				Side::Bottom
			}),
			_ => None,
		};
		if let Some(side) = side
			&& inner.state.borrow().editor.editing_note()
		{
			ev.stop();
			ev.prevent();
			beside(doc, &inner, side);
			settle(doc, &inner, true);
			return;
		}
		let ends = match ev.key {
			Some(Key::Escape) => true,
			Some(Key::Enter) => commit_key,
			_ => false,
		};
		ev.stop();
		// Other keys are the field's, never the canvas's.
		if ends {
			ev.prevent();
			commit(doc, &inner);
			settle(doc, &inner, true);
		} else {
			// The field takes the key after this event.
			doc.after_for(area, 0.0, move |doc| reselected(doc, cv_root));
		}
	});
	doc.on_event(area, EventKind::Blur, move |doc, _| {
		let Some(inner) = inner_of(doc, cv_root) else {
			return;
		};
		if inner.state.borrow().edit.is_some() {
			commit(doc, &inner);
			settle(doc, &inner, true);
		}
	});
}

/// The textarea's selection may have moved: the style panel's Bold says what
/// it covers now.
fn reselected(doc: &mut Document, cv_root: NodeId) {
	if let Some(inner) = inner_of(doc, cv_root) {
		chrome::sync(doc, &inner);
	}
}

/// Ends an open edit with the textarea's text.
pub(super) fn commit(doc: &mut Document, inner: &Inner) {
	let (text, bold) = typed(doc, inner);
	{
		let mut st = inner.state.borrow_mut();
		if st.edit.take().is_none() {
			return;
		}
		let draft = Draft { text: &text, bold: Some(&bold) };
		st.editor.commit_edit(draft, &mut Measurer(&mut doc.fonts));
	}
	close(doc, inner);
}

/// Ends a note's edit with the textarea's text and edits the note on
/// `side` of it ([`crate::editor::Editor::edit_beside`]); [`sync`] then
/// moves the textarea there.
fn beside(doc: &mut Document, inner: &Inner, side: Side) {
	let (text, bold) = typed(doc, inner);
	let mut st = inner.state.borrow_mut();
	if st.edit.is_some() {
		let draft = Draft { text: &text, bold: Some(&bold) };
		st.editor
			.edit_beside(draft, side, &mut Measurer(&mut doc.fonts));
	}
}

/// Shows the textarea's text in the edited shape as typed.
pub(super) fn retype(doc: &mut Document, inner: &Inner) {
	let (text, bold) = typed(doc, inner);
	let mut st = inner.state.borrow_mut();
	if st.edit.is_some() {
		let draft = Draft { text: &text, bold: Some(&bold) };
		st.editor.edit_text(draft, &mut EditMeasure(&mut doc.fonts));
	}
}

/// Hides the textarea, handing the keys back to the surface when it had
/// them.
fn close(doc: &mut Document, inner: &Inner) {
	if doc.focused() == Some(inner.text) {
		doc.focus(inner.surface);
	}
	doc.set_attr(inner.text, "hidden", true);
	doc.set_input_value(inner.text, "");
}

/// Opens, moves or closes the textarea to match the editor.
pub(super) fn sync(doc: &mut Document, inner: &Inner) {
	let (editing, open) = {
		let st = inner.state.borrow();
		let editing = st.editor.editing();
		(editing.map(|e| (e.id, e.text.clone(), e.bold.clone())), st.edit)
	};
	match (editing, open) {
		(Some((id, text, bold)), open) if open != Some(id) => {
			inner.state.borrow_mut().edit = Some(id);
			doc.set_input_value(inner.text, &text);
			doc.set_field_behavior(inner.text, Some(Box::new(bold)));
			doc.set_attr(inner.text, "hidden", false);
			place(doc, inner);
			doc.focus(inner.text);
			doc.select_input(inner.text);
		},
		(Some(_), _) => place(doc, inner),
		(None, Some(_)) => {
			inner.state.borrow_mut().edit = None;
			close(doc, inner);
		},
		(None, None) => {},
	}
}

/// Lays the textarea over the edited text for its current content.
fn place(doc: &mut Document, inner: &Inner) {
	// Layout can render the host and change the canvas's phone mode. Let
	// that finish before borrowing the editor or reading the field.
	let zoom = f64::from(doc.current_zoom(inner.root)).max(1e-6);
	let (value, bold) = typed(doc, inner);
	let css = {
		let st = inner.state.borrow();
		let Some(editing) = st.editor.editing() else {
			return;
		};
		let camera = st.editor.camera();
		let text = Styled { text: &value, bold: bold.ranges(), style: &editing.style };
		let laid = laid_out(&mut doc.fonts, editing, text);
		let size = DVec2::new(laid.width, laid.height);
		style(editing, camera.to_view(editing.corners[0]), camera.zoom, zoom, size, laid.size)
	};
	doc.set_style(inner.text, css);
}

/// `text` laid out as the canvas draws the edited text: a shape label
/// fitted to its box (possibly at a smaller size), else at the style size.
fn laid_out(fonts: &mut FontSystem, editing: &Editing, text: Styled<'_>) -> text::TextLayout {
	let mut laid = if editing.fit {
		let [c0, c1, _, c3] = editing.corners;
		let (w, h) = ((c1 - c0).length(), (c3 - c0).length());
		text::fit(fonts, text, editing.look, w, h)
	} else {
		text::layout(fonts, text, editing.look, editing.width)
	};
	// The textarea needs the empty line the caret is on after a trailing
	// newline; the renderer's layout stops at the last ink.
	if text.text.ends_with('\n') {
		laid.height += laid.line_height;
	}
	laid
}

/// The textarea's inline style: the text box's top-left at `origin` (view
/// px), turned with the box, scaled by the camera `zoom` over the CSS
/// `css_zoom` of the canvas, `text` the laid-out size of the current text
/// set at font `size`.
fn style(
	editing: &Editing,
	origin: DVec2,
	zoom: f64,
	css_zoom: f64,
	text: DVec2,
	size: f32,
) -> InlineStyle {
	let [c0, c1, _, c3] = editing.corners;
	let across = c1 - c0;
	let angle = across.to_angle();
	let (box_w, box_h) = (across.length(), (c3 - c0).length());
	let s = &editing.style;
	// A wrapped box is its width; an autosized one hugs its text (a pixel
	// of slack so the field never wraps a line the layout keeps whole).
	let width = editing.width.unwrap_or_else(|| text.x.ceil() + 1.0);
	let dx = match (editing.width, s.align) {
		(Some(_), _) | (None, Align::Start) => 0.0,
		(None, Align::Center) => (box_w - width) / 2.0,
		(None, Align::End) => box_w - width,
	};
	let dy = match s.valign {
		VAlign::Top => 0.0,
		VAlign::Middle => (box_h - text.y) / 2.0,
		VAlign::Bottom => box_h - text.y,
	};
	let transform: Transform = [
		Transform::translate(origin.x / css_zoom, origin.y / css_zoom),
		Transform::rotate(angle.to_degrees() as f32),
		Transform::scale((zoom / css_zoom) as f32),
		Transform::translate(dx, dy),
	]
	.into_iter()
	.collect();
	let align = match s.align {
		Align::Start => K::Left,
		Align::Center => K::Center,
		Align::End => K::Right,
	};
	let decoration = if s.underline {
		Value::Keywords([K::Underline].into())
	} else {
		Value::Keyword(K::None)
	};
	InlineStyle::new()
		.with(P::Transform, transform)
		.with(P::Width, width)
		.with(P::Height, text.y.ceil())
		.with(P::FontFamily, family(editing.look))
		.with(P::FontSize, size)
		.with(P::FontWeight, if s.bold { 700.0 } else { 400.0 })
		.with(P::FontStyle, if s.italic { K::Italic } else { K::Normal })
		.with(P::TextDecorationLine, decoration)
		.with(P::TextDecorationStyle, K::Solid)
		.with(P::TextDecorationColor, K::CurrentColor)
		.with(P::TextAlign, align)
		.with_binding(P::Color, InkColor(s.color))
}

/// The CSS font stack of `look`: its face, then the generic family the
/// renderer falls back to.
fn family(look: Look) -> Value {
	const fn stack(look: Look, generic: GenericFamily) -> [FontFamily; 2] {
		[FontFamily::Named(CssText::Static(text::family(look))), FontFamily::Generic(generic)]
	}
	static CLEAN: [FontFamily; 2] = stack(Look::Clean, GenericFamily::SystemUi);
	static MONO: [FontFamily; 2] = stack(Look::Mono, GenericFamily::Monospace);
	static SKETCH: [FontFamily; 2] = stack(Look::Sketch, GenericFamily::Cursive);
	Value::FontFamilies(CssShared::Static(match look {
		Look::Clean => &CLEAN,
		Look::Mono => &MONO,
		Look::Sketch => &SKETCH,
	}))
}

#[cfg(test)]
mod tests {
	use stencil_ui::{
		Tag,
		color::Rgba,
		css::{DeclValue, Length, parse_value},
	};

	use super::*;
	use crate::model::{Color, Id, Swatch, TextStyle};

	fn value(style: &InlineStyle, property: P) -> Value {
		let declaration = style
			.declarations()
			.into_iter()
			.find(|d| d.property == property)
			.unwrap();
		let DeclValue::Value(value) = declaration.value else {
			panic!("expected typed {property:?}");
		};
		value
	}

	fn editing(corners: [DVec2; 4], width: Option<f64>, style: TextStyle) -> Editing {
		Editing {
			id: Id(1),
			text: String::new(),
			bold: Bold::default(),
			style,
			look: Look::Clean,
			corners,
			width,
			fit: false,
			fresh: true,
		}
	}

	#[test]
	fn a_label_edits_at_the_size_it_was_fitted_to() {
		let dir = std::path::Path::new("../text/tests/fixtures");
		let mut fonts = FontSystem::new();
		fonts
			.add_face("Geist", &dir.join("GeistVariable.ttf"), (100.0, 900.0), false)
			.expect("font parses");
		let big = TextStyle { size: 40.0, ..TextStyle::default() };
		let words = "a label far too long for its little box";
		let e = Editing {
			text: words.into(),
			fit: true,
			..editing(rect(0.0, 0.0, 120.0, 60.0), Some(120.0), big)
		};
		let words = Styled::plain(words, &big);
		let laid = laid_out(&mut fonts, &e, words);
		let drawn = text::fit(&mut fonts, words, Look::Clean, 120.0, 60.0);
		assert!(laid.size < 40.0, "the label shrank");
		assert_eq!((laid.size, laid.height), (drawn.size, drawn.height), "as the canvas draws it");
		let css = style(&e, DVec2::ZERO, 1.0, 1.0, DVec2::new(laid.width, laid.height), laid.size);
		assert_eq!(value(&css, P::FontSize), Length::Px(laid.size).into());
	}

	fn rect(x: f64, y: f64, w: f64, h: f64) -> [DVec2; 4] {
		stencil_math::DRect::new(x, y, w, h).corners()
	}

	#[test]
	fn a_trailing_newline_gives_the_caret_an_empty_line() {
		let mut fonts = FontSystem::new();
		let style = TextStyle { valign: VAlign::Top, ..TextStyle::default() };
		let e = editing(rect(0.0, 0.0, 100.0, 22.0), None, style);
		let broken = Styled::plain("asdsadda\n", &style);
		let one = laid_out(&mut fonts, &e, Styled::plain("asdsadda", &style));
		let two = laid_out(&mut fonts, &e, broken);
		assert!((two.height - one.height - one.line_height).abs() < 1e-6);
		let css = style_of(&e, DVec2::ZERO, 1.0, 1.0, DVec2::new(two.width, two.height));
		assert_eq!(value(&css, P::Height), Length::Px(two.height.ceil() as f32).into());
		// Idle layout stays one line: only the editor grows.
		let idle = text::layout(&mut fonts, broken, Look::Clean, None);
		assert_eq!(idle.lines.len(), 1);
		assert!((idle.height - one.height).abs() < 1e-6);
		let measured = EditMeasure(&mut fonts).measure(broken, Look::Clean, None);
		assert!((measured.y - two.height).abs() < 1e-6);
	}

	#[test]
	fn a_wrapped_label_takes_its_box_width_and_centers_vertically() {
		let style = TextStyle { size: 20.0, ..TextStyle::default() };
		let e = editing(rect(0.0, 0.0, 200.0, 100.0), Some(200.0), style);
		let css = style_of(&e, DVec2::new(50.0, 60.0), 2.0, 1.0, DVec2::new(150.0, 24.0));
		assert_eq!(
			value(&css, P::Transform),
			parse_value(
				P::Transform,
				"translate(50px,60px) rotate(0rad) scale(2) translate(0px,38px)"
			)
			.unwrap()
		);
		assert_eq!(value(&css, P::Width), Length::Px(200.0).into());
		assert_eq!(value(&css, P::Height), Length::Px(24.0).into());
		assert_eq!(value(&css, P::FontSize), Length::Px(20.0).into());
		assert_eq!(value(&css, P::TextAlign), K::Center.into());
	}

	#[test]
	fn an_autosized_box_hugs_its_text_and_keeps_its_alignment_edge() {
		let style = TextStyle { align: Align::End, valign: VAlign::Top, ..TextStyle::default() };
		let e = editing(rect(0.0, 0.0, 100.0, 22.0), None, style);
		let css = style_of(&e, DVec2::ZERO, 1.0, 1.0, DVec2::new(59.2, 21.6));
		// 59.2 wide rounds up to 60 plus a pixel of slack; the right edge stays.
		assert_eq!(value(&css, P::Width), Length::Px(61.0).into());
		assert_eq!(
			value(&css, P::Transform),
			parse_value(P::Transform, "translate(0px,0px) rotate(0deg) scale(1) translate(39px,0px)")
				.unwrap()
		);
	}

	#[test]
	fn rotation_and_css_zoom_carry_over() {
		let turned =
			[DVec2::ZERO, DVec2::new(0.0, 10.0), DVec2::new(-10.0, 10.0), DVec2::new(-10.0, 0.0)];
		let e =
			editing(turned, Some(10.0), TextStyle { valign: VAlign::Top, ..TextStyle::default() });
		let css = style_of(&e, DVec2::new(100.0, 40.0), 1.0, 2.0, DVec2::new(10.0, 10.0));
		assert_eq!(
			value(&css, P::Transform),
			parse_value(
				P::Transform,
				"translate(50px,20px) rotate(90deg) scale(0.5) translate(0px,0px)"
			)
			.unwrap()
		);
	}

	#[test]
	fn text_color_follows_both_themes() {
		let mut doc = Document::new();
		let body = doc.body();
		let area = doc.create(Tag::Textarea);
		doc.append(body, area);
		let style = TextStyle { color: Color::Swatch(Swatch::INK), ..TextStyle::default() };
		let e = editing(rect(0.0, 0.0, 100.0, 22.0), None, style);
		doc.set_style(area, style_of(&e, DVec2::ZERO, 1.0, 1.0, DVec2::new(50.0, 22.0)));
		for (scheme, rgb) in [(K::Light, 0x0f172a), (K::Dark, 0xe8e8ea)] {
			doc.style(body)
				.set(P::ColorScheme, Value::Keywords([scheme].into()));
			doc.resolve_styles(area);
			assert_eq!(doc.node(area).style().computed.color(P::Color), Rgba::from_u32(rgb));
		}
	}

	fn style_of(e: &Editing, origin: DVec2, zoom: f64, css_zoom: f64, text: DVec2) -> InlineStyle {
		style(e, origin, zoom, css_zoom, text, e.style.size)
	}
}

//! Text fields as a host's text system reads and edits them (iOS and
//! Android keyboards reading the words around the caret, Apple Pencil
//! writing into fields): which fields take handwriting
//! ([`Document::takes_handwriting`], [`Document::handwriting_fields`]),
//! where the focused one's characters sit ([`Document::field_lines`]),
//! focusing the field written in ([`super::InputEvent::FocusField`]) and
//! moving its selection ([`super::InputEvent::Select`]) before the text
//! system types over it.
//!
//! An input whose value is not the text it edits (a terminal's IME field
//! standing in for a program's composer) shows the host the app's text
//! instead ([`Document::set_host_text`]): the host's selection requests
//! then reach the app as [`BeforeInput::Select`], and its typing arrives as
//! the input's usual text and keys. Touches select in it the same way:
//! where the host's text interaction edits it
//! ([`Document::host_interacts`]) the host handles fingers inside its
//! frame; elsewhere a long press or double tap there selects a word and
//! its selection shows drag handles ([`super::handles`]).

use std::rc::{Rc, Weak};

/// Identity of native field glyph geometry sent to the input method. A weak
/// layout identity survives allocator reuse without retaining shaped text.
#[derive(Debug)]
pub struct FieldLinesKey {
	node:      NodeId,
	value:     u64,
	host:      bool,
	paragraph: Weak<crate::text::Paragraph>,
	origin:    gfx::Vec2,
}

impl PartialEq for FieldLinesKey {
	fn eq(&self, other: &Self) -> bool {
		self.node == other.node
			&& self.host == other.host
			&& self.value == other.value
			&& self.origin == other.origin
			&& self.paragraph.ptr_eq(&other.paragraph)
	}
}

use stencil_textbuf::segment;

use super::{
	BeforeInput, edit, field, focus,
	glyphs::{self, LineGeom},
};
use crate::{
	Atom, Document, NodeId, Tag,
	css::{Keyword, Property},
	gfx, paint,
};

#[cfg(test)]
mod tests;

/// One visual line of a text field's value, in viewport CSS px
/// ([`Document::field_lines`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FieldLine {
	/// Physical bounds in viewport pixels.
	pub rect:     gfx::Rect,
	/// Whether the line's inline axis is physical y instead of x.
	pub vertical: bool,
	/// Value byte offset and inline coordinate of each grapheme boundary.
	/// A line that ends in a line break ends before it.
	pub stops:    Vec<(usize, f32)>,
}

impl FieldLine {
	/// The physical box of the line segment between two inline coordinates.
	pub(super) fn span(&self, a: f32, b: f32) -> gfx::Rect {
		let (start, width) = (a.min(b), (b - a).abs());
		if self.vertical {
			gfx::Rect::new(self.rect.x, start, self.rect.w, width)
		} else {
			gfx::Rect::new(start, self.rect.y, width, self.rect.h)
		}
	}
}

/// The text an app keeps for a focused input in place of its value, which
/// the host's text system reads and edits as the field's
/// ([`Document::set_host_text`]).
///
/// A terminal's hidden IME field reports the program's composer this way,
/// so a keyboard's suggestions and autocorrection see the words around the
/// caret.
///
/// The app answers edits at once: a [`BeforeInput::Select`] moves its
/// selection, then the input's text and keys replace it as a text field's
/// would, and the next report shows the result (predicted, while a program
/// that owns the text has yet to echo it).
#[derive(Clone, Debug, PartialEq)]
pub struct HostText {
	/// The element drawing the text: touches inside `frame` are the text's
	/// only where they land on it, not on what lies over it (a menu).
	pub element:   NodeId,
	/// The text.
	pub text:      String,
	/// Publish composing revisions as edits for the current completion token.
	pub live:      bool,
	/// The selection as `(anchor, focus)` byte offsets into `text` (equal
	/// for a caret); clamped to character boundaries.
	pub selection: (usize, usize),
	/// The text's box, viewport CSS px: handwriting that starts inside it
	/// goes to it.
	pub frame:     gfx::Rect,
	/// The caret's box as the app draws it, viewport CSS px: where the host
	/// shows its caret while `lines` are unknown.
	pub caret:     gfx::Rect,
	/// Its visual lines, as [`Document::field_lines`] reports a field's;
	/// empty while the app cannot tell (before layout, or while the text
	/// drawn is not yet `text`).
	pub lines:     Vec<FieldLine>,
}

impl Document {
	/// Reports the text the app keeps for input `node` (see [`HostText`]),
	/// or (`None`) that its value is its text again. Call whenever the text,
	/// selection or layout changes, including from the handlers of the
	/// edits it answers: drivers send the focused input's to the host after
	/// every event and frame.
	pub fn set_host_text(&mut self, node: NodeId, text: Option<HostText>) {
		let Some(n) = self.nodes.get_mut(node) else {
			return;
		};
		let text = text.map(|mut text| {
			let floor = |at: usize| segment::floor_char(&text.text, at.min(text.text.len()));
			text.selection = (floor(text.selection.0), floor(text.selection.1));
			text
		});
		let (value, lines, changed) = match (n.input.host_text.as_deref(), text.as_ref()) {
			(None, None) => return,
			(Some(old), Some(new)) => {
				let value = old.text != new.text;
				let lines = value || old.lines != new.lines;
				(
					value,
					lines,
					lines
						|| old.selection != new.selection
						|| old.live != new.live
						|| old.caret != new.caret
						|| old.frame != new.frame,
				)
			},
			_ => (true, true, true),
		};
		if changed {
			if value {
				n.input.host_value_revision = n.input.host_value_revision.wrapping_add(1);
			}
			if lines {
				n.input.host_lines_revision = n.input.host_lines_revision.wrapping_add(1);
			}
			n.input.host_text = text.map(Box::new);
			// Its selection may show handles, which go where it is now.
			if self.host.caps.selection_handles != crate::SelectionHandles::None {
				self.request_scene();
			}
		}
	}

	/// Whether the host's text interaction
	/// ([`crate::HostCaps::text_interaction`]) edits input `node`: it is
	/// focused and takes handwriting or keeps host text. The document then
	/// paints neither its caret nor its selection, and a finger's press on
	/// it (or inside its host text's frame) neither moves them nor
	/// long-presses.
	pub(crate) fn host_interacts(&self, node: NodeId) -> bool {
		self.host.caps.text_interaction
			&& self.input.focused == Some(node)
			&& (self.host_text(node).is_some() || self.takes_handwriting(node))
	}

	/// Whether a touch at viewport point `pos` is the host's text
	/// interaction's to take ([`crate::HostCaps::text_interaction`]): it lands
	/// on the focused input that edits, or in its host text, with nothing (a
	/// menu open over it) on top. Elsewhere the touch is the document's.
	pub fn host_takes_touch(&mut self, pos: gfx::Vec2) -> bool {
		self.flush();
		super::touch::host_takes(self, pos)
	}

	/// The text the app keeps for input `node` ([`Document::set_host_text`]).
	pub fn host_text(&self, node: NodeId) -> Option<&HostText> {
		self.nodes.get(node)?.input.host_text.as_deref()
	}

	/// Whether text field `node` takes handwriting: an `<input>` or
	/// `<textarea>` that is editable (not `disabled` or `readonly`), holds no
	/// secret (a password, or marked [`Self::set_secret`]), and can be hit
	/// (not `pointer-events: none | -stencil-wheel` or hidden).
	pub fn takes_handwriting(&self, node: NodeId) -> bool {
		if !field::is_field(self, node) {
			return false;
		}
		let n = self.node(node);
		let style = &n.style.computed;
		n.attr(Atom::new("disabled")).is_none()
			&& field::writable(self, node)
			&& !self.is_secret(node)
			&& !matches!(
				style.keyword(Property::PointerEvents),
				Some(Keyword::None | Keyword::StencilWheel)
			)
			&& !matches!(
				style.keyword(Property::Visibility),
				Some(Keyword::Hidden | Keyword::Collapse)
			)
	}

	/// The text fields taking handwriting that show inside viewport rect
	/// `rect` (topmost at the middle of their part in it), with their
	/// boxes in viewport CSS px.
	pub fn handwriting_fields(&self, rect: gfx::Rect) -> Vec<(NodeId, gfx::Rect)> {
		self
			.nodes
			.iter()
			.filter(|(node, n)| {
				n.tag().is_some_and(Tag::is_text_field) && self.takes_handwriting(*node)
			})
			.filter_map(|(node, _)| {
				let frame = self.rect_now(node).raw();
				let shown = frame.intersect(&rect);
				if shown.is_empty() {
					return None;
				}
				let c = shown.center();
				let hit = paint::hit_test(self, c.x, c.y)?;
				self
					.inclusive_ancestors(hit)
					.any(|el| el == node)
					.then_some((node, frame))
			})
			.collect()
	}

	/// Whether cached host glyphs may be reused across selection-only changes:
	/// the value, shaped paragraph and its viewport origin determine them.
	pub fn field_lines_key(&self, node: NodeId) -> FieldLinesKey {
		let n = self.node(node);
		if n.input.host_text.is_some() {
			return FieldLinesKey {
				node,
				value: n.input.host_lines_revision,
				host: true,
				paragraph: Weak::new(),
				origin: gfx::Vec2::ZERO,
			};
		}
		let value = self.field_generations(node).0;
		let (paragraph, origin) = self
			.field_line_layout(node)
			.map_or_else(|| (Weak::new(), gfx::Vec2::ZERO), |(p, at)| (Rc::downgrade(p), at));
		FieldLinesKey { node, value, host: false, paragraph, origin }
	}

	fn field_line_layout(&self, node: NodeId) -> Option<(&Rc<crate::text::Paragraph>, gfx::Vec2)> {
		let n = self.node(node);
		let inline = n.layout.inline.as_ref()?;
		let para = glyphs::paragraph(self, node)?;
		let scroll = if n.tag() == Some(Tag::Textarea) {
			n.scroll
		} else {
			field::input_scroll(n.input.scroll_x, para.writing_mode)
		};
		Some((&inline.paragraph, self.rect_now(node).raw().origin() + inline.origin - scroll))
	}

	/// The visual lines of text field `node`'s value with the left edge of
	/// each character, in viewport CSS px. Empty before layout and while the
	/// value is empty (the placeholder shows) or composing.
	pub fn field_lines(&self, node: NodeId) -> Vec<FieldLine> {
		let Some((para, d)) = self.field_line_layout(node) else {
			return Vec::new();
		};
		let value = self.input_value(node);
		let vertical = para.writing_mode.is_vertical();
		let offset = if vertical { d.y } else { d.x };
		let mut geom = LineGeom::default();
		glyphs::lines(para, value)
			.enumerate()
			.map(|(line, range)| {
				geom.load(para, line, range.end);
				let end = if value[range.clone()].ends_with('\n') {
					range.end - 1
				} else {
					range.end
				};
				let mut stops = Vec::new();
				let mut at = range.start;
				while at < end {
					stops.push((at, offset + geom.x(value, at)));
					at = segment::next_grapheme(value, at).min(end);
				}
				stops.push((end, offset + geom.x(value, end)));
				let (left, right) = stops
					.iter()
					.fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), &(_, x)| {
						(lo.min(x), hi.max(x))
					});
				let l = &para.lines[line];
				let rect =
					para.physical_rect(gfx::Rect::new(left - offset, l.y, right - left, l.height)) + d;
				FieldLine { rect, vertical, stops }
			})
			.collect()
	}
}

/// The host's text system moved the focused text field's selection to
/// bytes `anchor..focus` of its value (clamped and floored to character
/// boundaries), or of the text the app keeps for the focused input
/// ([`HostText`]), which hears of it as [`BeforeInput::Select`]. Returns
/// whether an input took it.
pub(super) fn select(doc: &mut Document, anchor: usize, focus_at: usize) -> bool {
	if let Some(node) = doc.focused().filter(|&n| doc.host_text(n).is_some()) {
		edit::deliver(doc, node, BeforeInput::Select { anchor, focus: focus_at });
		return true;
	}
	let Some(node) = focus::focused_field(doc) else {
		return false;
	};
	let value = doc.node(node).input.field().value.as_str();
	let floor = |at: usize| segment::floor_char(value, at.min(value.len()));
	let (anchor, caret) = (floor(anchor), floor(focus_at));
	let before = doc.node(node).input.field().selection_generation;
	field::select(doc, node, caret, anchor);
	if doc.node(node).input.field().selection_generation != before {
		super::handles::arm_field(doc, node);
	}
	true
}

/// The character boundary in the text `lines` lay out nearest viewport
/// point `pos`: on the line nearest it vertically (the first at a tie), the
/// stop nearest it horizontally. `None` without lines.
pub(super) fn offset_at(lines: &[FieldLine], pos: gfx::Vec2) -> Option<usize> {
	let gap = |line: &FieldLine| {
		let (at, low, high) = if line.vertical {
			(pos.x, line.rect.x, line.rect.right())
		} else {
			(pos.y, line.rect.y, line.rect.bottom())
		};
		(low - at).max(at - high).max(0.0)
	};
	let line = lines.iter().min_by(|a, b| gap(a).total_cmp(&gap(b)))?;
	let at = if line.vertical { pos.y } else { pos.x };
	line
		.stops
		.iter()
		.min_by(|a, b| (a.1 - at).abs().total_cmp(&(b.1 - at).abs()))
		.map(|stop| stop.0)
}

/// A touch selects the word at viewport point `pos` in the text the app
/// keeps for input `node` ([`HostText`]): the app hears of it as
/// [`BeforeInput::Select`]. Returns the word's byte range; `None` (nothing
/// delivered) without host text or its lines.
pub(super) fn select_word(
	doc: &mut Document,
	node: NodeId,
	pos: gfx::Vec2,
) -> Option<(usize, usize)> {
	let text = doc.host_text(node)?;
	let at = offset_at(&text.lines, pos)?;
	let (anchor, focus) = segment::word_at(text.text.as_str(), at);
	edit::deliver(doc, node, BeforeInput::Select { anchor, focus });
	Some((anchor, focus))
}

/// The finger whose long press selected word `origin` of input `node`'s
/// host text moved to `pos`: the selection grows by words to the one
/// there, keeping `origin`, and the app hears of each change as
/// [`BeforeInput::Select`].
pub(super) fn drag_words(doc: &mut Document, node: NodeId, origin: (usize, usize), pos: gfx::Vec2) {
	if doc.input.focused != Some(node) {
		return;
	}
	let Some(text) = doc.host_text(node) else {
		return;
	};
	let Some(at) = offset_at(&text.lines, pos) else {
		return;
	};
	let (a, b) = segment::word_at(text.text.as_str(), at);
	let (anchor, focus) = if a < origin.0 {
		(origin.1, a)
	} else {
		(origin.0, b.max(origin.1))
	};
	if text.selection != (anchor, focus) {
		edit::deliver(doc, node, BeforeInput::Select { anchor, focus });
	}
}

/// The host's text system is about to write into text field `node`: it
/// takes focus (as a press would give it) with its caret nearest viewport
/// point `pos`, unless it had focus already. Returns whether it took
/// handwriting.
pub(super) fn focus_field(doc: &mut Document, node: NodeId, pos: gfx::Vec2) -> bool {
	if !doc.contains(node) || !doc.takes_handwriting(node) {
		return false;
	}
	if doc.focused() == Some(node) {
		return true;
	}
	focus::set_focus(doc, Some(node), focus::FocusType::Mouse);
	if let Some(at) = field::offset_at(doc, node, pos) {
		field::select(doc, node, at, at);
	}
	true
}

//! Edit contexts: any element can be a text input target whose text the app
//! owns (the web's `EditContext`).
//!
//! A code editor or a rendered-Markdown editor keeps its own buffer, draws
//! its own text, caret and selection, and receives the platform's text input
//! as [`EventKind::BeforeInput`] events.
//!
//! [`Document::set_edit_context`] turns an element into one. It becomes
//! focusable (in the tab order unless its `tabindex` is negative) and, while
//! focused, takes the text input a focused `<textarea>` would:
//!
//! - Keys go to it first as `KeyDown` (bubbling), so its handlers see raw
//!   chords (⌘D, ⌥↑) and a prevented `KeyDown` makes no text or command.
//!   Unprevented keys go on to the host's text input system, which answers with
//!   committed text, IME composition and key-binding commands
//!   (`insertNewline:`, `moveWordLeft:`, `deleteToBeginningOfLine:`, …). While
//!   an IME composition is open, plain keys (no ⌘ or ⌃) are the IME's: they are
//!   not dispatched at all.
//! - Committed text, composition updates, commands and pasted text arrive as
//!   [`BeforeInput`] in [`Event::before_input`]; the handler applies them to
//!   its buffer and calls [`Event::prevent`] (handled). Commands arrive while
//!   composing too.
//! - Copy and Cut arrive as [`BeforeInput::Command`]: the handler answers
//!   synchronously by putting the text on the clipboard with [`Document::copy`]
//!   (the host takes it after the event) and preventing. An unprevented Copy
//!   copies the document selection, as it would without an edit context. Paste
//!   is read from the host clipboard by the driver and arrives as
//!   [`BeforeInput::Paste`].
//! - Tab moves focus, except in a multi-line editable context, where it is text
//!   (the platform's `insertTab:` command; ⇧Tab reaches `KeyDown`). Read-only
//!   contexts get everything (selection moves and Copy need it);
//!   [`Document::edit_context`] tells handlers the flag.
//! - The IME places its candidate window at the caret the app reports with
//!   [`Document::set_edit_caret`] (the focused context's rect is
//!   [`InputState::caret`], which drivers forward to the host); until the first
//!   report it sits at the element's top-left corner.
//! - Assistive technologies see a text box (multi-line and read-only per the
//!   context) whose value is the window of text the app reports with
//!   [`Document::set_edit_text`] (the visible lines, not the whole buffer), as
//!   one text run per line with the selection, replacing the element's DOM
//!   content in the accessibility tree. Their selection requests arrive as
//!   [`BeforeInput::Select`], their text replacements as
//!   [`BeforeInput::Insert`].

use stencil_textbuf::segment;

#[cfg(doc)]
use super::InputState;
use super::{EditCommand, Event, EventKind, dispatch::dispatch, field::CARET_WIDTH, focus};
use crate::{Document, NodeId, gfx};

#[cfg(test)]
mod tests;

/// The most characters an [`AccessibleText`] window should hold.
///
/// Enough for the visible rows of any editor, few enough that the
/// accessibility tree stays cheap to build and send (VS Code's
/// "accessibility page").
pub const MAX_ACCESSIBLE_TEXT: usize = 10_000;

/// What kind of text input an element with an edit context takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EditContext {
	/// Several lines (a code view, a document): Tab is text rather than focus
	/// navigation (when editable), and assistive technologies see a
	/// multi-line text box.
	pub multiline: bool,
	/// The text cannot change: input still arrives (selection moves and
	/// Copy use it) and handlers decide what to ignore; assistive
	/// technologies see a read-only text box.
	pub read_only: bool,
}

/// Text input for a focused edit context ([`EventKind::BeforeInput`],
/// [`Event::before_input`]). Byte offsets index the text they describe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BeforeInput {
	/// Committed text (typed, or the result of an IME composition) replaces
	/// the selection; it also ends any composition.
	Insert(String),
	/// The IME's marked text, shown at the caret in place of the selection
	/// until committed (`Insert`) or canceled (empty `text`); `cursor` is
	/// the IME's selected byte range inside `text`.
	Preedit {
		/// Marked text (empty: the composition ended without text).
		text:   String,
		/// Selected range inside `text`, in bytes.
		cursor: Option<(usize, usize)>,
	},
	/// A key-binding editing command (arrows, deletions, newline, tab, select
	/// all, copy, cut, undo, …). Never [`EditCommand::Paste`]: pasted text
	/// arrives as [`BeforeInput::Paste`].
	Command(EditCommand),
	/// Clipboard text to insert at the selection.
	Paste(String),
	/// An assistive technology moved the selection: byte offsets into the
	/// last [`AccessibleText::text`] reported. In an input with
	/// [`super::HostText`], the host's text system moved it (a keyboard
	/// picking the word it corrects, a selection handle dragged): byte
	/// offsets into the last [`super::HostText::text`] reported.
	Select {
		/// Where the selection starts.
		anchor: usize,
		/// Where it ends (the caret).
		focus:  usize,
	},
}

/// The text an edit context shows assistive technologies: a window of the
/// buffer around the caret (the visible rows), not all of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccessibleText {
	/// The window's text, whole lines separated by `\n`, at most
	/// [`MAX_ACCESSIBLE_TEXT`] characters.
	pub text:       String,
	/// The buffer line the window starts at (keeps the text runs' ids stable
	/// while the window scrolls, so a screen reader keeps its place).
	pub start_line: usize,
	/// The selection as `(anchor, focus)` byte offsets into `text` (equal for
	/// a caret); clamped to character boundaries.
	pub selection:  (usize, usize),
	/// Each line's box in the element's border-box coordinates (CSS px), in
	/// order: where a screen reader highlights the line it reads. Empty when
	/// the app has no geometry (lines then report the element's box).
	pub line_rects: Vec<gfx::Rect>,
}

impl AccessibleText {
	/// Clamps the selection to `text`'s character boundaries (reported
	/// windows and [`crate::Painted`] text alike).
	pub(crate) fn clamp_selection(&mut self) {
		let (anchor, focus) = self.selection;
		self.selection = (
			segment::floor_char(&self.text, anchor.min(self.text.len())),
			segment::floor_char(&self.text, focus.min(self.text.len())),
		);
	}
}

/// An element's edit context and what its app last reported.
#[derive(Clone, Debug, Default)]
pub(crate) struct EditState {
	/// The kind of input it takes.
	pub(crate) context:   EditContext,
	/// The caret's viewport rect, as last reported.
	caret:                Option<gfx::Rect>,
	/// The accessibility text window, as last reported.
	pub(crate) text:      Option<AccessibleText>,
	/// An IME composition is open (the last preedit was not empty).
	pub(crate) composing: bool,
}

/// The edit state of `node` (`None` for nodes without an edit context).
pub(crate) fn state(doc: &Document, node: NodeId) -> Option<&EditState> {
	doc.nodes.get(node)?.input.edit.as_deref()
}

/// Whether `node` has an edit context.
pub(super) fn is_edit(doc: &Document, node: NodeId) -> bool {
	state(doc, node).is_some()
}

/// Whether focused edit context `node` has an IME composition open.
pub(super) fn composing(doc: &Document, node: NodeId) -> bool {
	state(doc, node).is_some_and(|s| s.composing)
}

/// Whether `node` is an editable multi-line context (Tab is text in it).
pub(super) fn takes_tab(doc: &Document, node: NodeId) -> bool {
	state(doc, node).is_some_and(|s| s.context.multiline && !s.context.read_only)
}

/// Publishes focused edit context `node`'s caret as [`InputState::caret`]:
/// the reported rect, else a caret-sized rect at the element's top-left
/// corner (the text input system must be on for the context to receive
/// text before its app reports a caret).
pub(super) fn publish_caret(doc: &mut Document, node: NodeId) {
	let Some(state) = state(doc, node) else {
		return;
	};
	let rect = state.caret.unwrap_or_else(|| {
		let rect = doc.rect_now(node).raw();
		let height = doc.node(node).style.computed.font_size();
		gfx::Rect::from_origin_size(rect.origin(), gfx::Size::new(CARET_WIDTH, height))
	});
	doc.input.caret = Some(rect);
}

/// Edit context `node` lost focus: its composition is over.
pub(super) fn blurred(doc: &mut Document, node: NodeId) {
	if let Some(state) = doc
		.node_mut(node)
		.input
		.held_mut()
		.and_then(|i| i.edit.as_deref_mut())
	{
		state.composing = false;
	}
}

/// Dispatches `input` to edit context `node` as [`EventKind::BeforeInput`];
/// returns the event (prevented when a handler handled it).
pub(super) fn deliver(doc: &mut Document, node: NodeId, input: BeforeInput) -> Event {
	if let Some(state) = doc
		.node_mut(node)
		.input
		.held_mut()
		.and_then(|i| i.edit.as_deref_mut())
	{
		match &input {
			BeforeInput::Preedit { text, .. } => state.composing = !text.is_empty(),
			BeforeInput::Insert(_) => state.composing = false,
			_ => {},
		}
	}
	let mut event = Event::new(EventKind::BeforeInput, node);
	event.before_input = Some(input);
	dispatch(doc, &mut event);
	event
}

impl Document {
	/// Makes `node` a text input target whose text the app owns (see
	/// [`crate::input::edit`]), or (`None`) a plain element again. The
	/// element becomes focusable, takes committed text, IME composition and
	/// editing commands as [`EventKind::BeforeInput`] while focused, and is
	/// a text box to assistive technologies. `<input>` and `<textarea>`
	/// edit their own value and take no edit context.
	pub fn set_edit_context(&mut self, node: NodeId, context: Option<EditContext>) {
		debug_assert!(!super::field::is_field(self, node), "text fields edit their own value");
		if !self.contains(node) || super::field::is_field(self, node) {
			return;
		}
		let input = &mut self.node_mut(node).input;
		match (context, input.edit.as_deref_mut()) {
			(Some(context), Some(state)) if state.context == context => return,
			(Some(context), Some(state)) => state.context = context,
			(Some(context), None) => {
				input.edit = Some(Box::new(EditState { context, ..EditState::default() }));
			},
			(None, None) => return,
			(None, Some(_)) => {
				input.edit = None;
				// Without the context the element may no longer take focus.
				if self.focused() == Some(node) && !focus::focusable(self, node) {
					focus::set_focus(self, None, focus::FocusType::Script);
				}
			},
		}
		self.changed(node);
		if self.focused() == Some(node) {
			if context.is_some() {
				publish_caret(self, node);
			} else {
				self.input.caret = None;
			}
			focus::update_visible(self);
		}
	}

	/// `node`'s edit context, if it has one.
	pub fn edit_context(&self, node: NodeId) -> Option<EditContext> {
		state(self, node).map(|s| s.context)
	}

	/// Ends an IME composition open on the focused edit context after the app
	/// committed its marked text, and asks the host's input method to drop its
	/// own copy ([`HostRequest::EndComposition`](crate::HostRequest::EndComposition)).
	/// False when no composition was open.
	pub fn end_edit_composition(&mut self) -> bool {
		let Some(node) = focus::edit_context(self) else {
			return false;
		};
		let composing = self
			.nodes
			.get_mut(node)
			.and_then(|n| n.input.held_mut()?.edit.as_deref_mut())
			.is_some_and(|state| {
				let was = state.composing;
				state.composing = false;
				was
			});
		if composing {
			self.input.end_composition = true;
		}
		composing
	}

	/// Reports edit context `node`'s caret as a viewport rect (CSS px): the
	/// IME's candidate window opens beside it while `node` is focused. Call
	/// after each layout or scroll that moves the primary caret.
	pub fn set_edit_caret(&mut self, node: NodeId, rect: gfx::Rect) {
		if ![rect.x, rect.y, rect.w, rect.h]
			.into_iter()
			.all(f32::is_finite)
		{
			return;
		}
		let Some(state) = self
			.nodes
			.get_mut(node)
			.and_then(|n| n.input.held_mut()?.edit.as_deref_mut())
		else {
			return;
		};
		state.caret = Some(rect);
		if self.focused() == Some(node) {
			publish_caret(self, node);
		}
	}

	/// Reports the text window edit context `node` shows assistive
	/// technologies (see [`AccessibleText`]). Unchanged text costs nothing;
	/// a change rebuilds the accessibility tree on its next update.
	pub fn set_edit_text(&mut self, node: NodeId, mut text: AccessibleText) {
		debug_assert!(
			text.text.chars().count() <= MAX_ACCESSIBLE_TEXT,
			"accessible text windows hold at most {MAX_ACCESSIBLE_TEXT} characters"
		);
		let Some(state) = self
			.nodes
			.get_mut(node)
			.and_then(|n| n.input.held_mut()?.edit.as_deref_mut())
		else {
			return;
		};
		text.clamp_selection();
		if state.text.as_ref() == Some(&text) {
			return;
		}
		state.text = Some(text);
		self.changed(node);
	}
}

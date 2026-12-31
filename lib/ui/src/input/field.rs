//! Text fields (`<input>`, `<textarea>`): editing at grapheme boundaries,
//! word and line motion, IME composition, clipboard, undo, pointer selection
//! and keeping the caret in view.
//!
//! Layout shapes the field's `value` with the preedit spliced in at `caret`
//! into `node.layout.inline` (span 0, positions relative to the border box).
//! An input's value is one unwrapped line this module scrolls horizontally
//! via `scroll_x`. A textarea's value keeps its line breaks and wraps at the
//! content width (unless `white-space: pre` or `nowrap` keeps its lines
//! whole); the textarea is a scroll container whose offset this
//! module moves to keep the caret in view, and whose caret moves by visual
//! line (Up/Down keep a goal x, Home/End go to the logical ends of the
//! visual line).
//!
//! A field's [`FieldBehavior`] ([`Document::set_field_behavior`]) shapes its
//! editing where an app needs more than plain text: where the caret lands,
//! how far an edit reaches, what typing replaces, state an undo step
//! restores, ranges painted in a custom highlight (the field's
//! `::highlight(name)` rules), and ranges set in bold. Fields without one
//! edit plain text.
//!
//! The `dir` attribute (`rtl`, `ltr`, `auto`) sets the base direction. A
//! bidirectional value (right-to-left base or right-to-left text) lays out
//! by UAX #9; Left/Right then move the caret visually and word moves follow
//! the reading direction.

use std::{any::Any, borrow::Cow, fmt, ops::Range};

use stencil_textbuf::segment;

use super::{Drag, EditCommand, EventKind, FieldState, Preedit, Unit, dispatch::queue, spelling};
use crate::{
	Document, NodeId, Tag, TextHighlight,
	css::{Keyword, Property},
	gfx, paint,
	text::Paragraph,
};

/// How one text field edits beyond plain text
/// ([`Document::set_field_behavior`]).
///
/// Examples are a chat field's atomic attachment tokens or an editor's
/// overwrite mode. Every method defaults
/// to plain text editing. Behaviors hold plain data (`Send + Sync`), like
/// the rest of a field's state.
pub trait FieldBehavior: Any + Send + Sync {
	/// Where a caret or selection end moved to byte `at` of `value` lands
	/// (`forward`: it is moving toward the end).
	fn snap(&self, _value: &str, at: usize, _forward: bool) -> usize {
		at
	}

	/// The bytes an edit replacing non-empty `range` of `value` takes in.
	fn widen(&self, _value: &str, range: Range<usize>) -> Range<usize> {
		range
	}

	/// Bytes `from..to` of the value were replaced by `inserted` bytes
	/// (setting the value replaces all of it).
	fn edited(&mut self, _from: usize, _to: usize, _inserted: usize) {}

	/// Whether typing replaces the grapheme after the caret, never a line
	/// break (an editor's overwrite mode). Pastes and compositions still
	/// insert.
	fn overwrite(&self) -> bool {
		false
	}

	/// Ranges of the value painted in custom highlights, in value order.
	fn highlights(&self) -> &[TextHighlight] {
		&[]
	}

	/// Bytes of the value set in bold, in value order, apart and on char
	/// boundaries. Text being composed takes the weight before it.
	fn bold(&self) -> &[Range<usize>] {
		&[]
	}

	/// The state an undo step saves, given back to [`Self::restore`] when
	/// it is undone or redone.
	fn save(&self) -> Option<Box<dyn Any + Send + Sync>> {
		None
	}

	/// Restores what [`Self::save`] returned; `None` for a step saved
	/// before the behavior was set.
	fn restore(&mut self, _saved: Option<Box<dyn Any + Send + Sync>>) {}
}

impl fmt::Debug for dyn FieldBehavior {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("FieldBehavior")
	}
}

/// What [`Document::field_metrics`] reports of a text field's laid-out
/// value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldMetrics {
	/// Visual (soft-wrapped) lines the value takes at the field's width; 1
	/// while empty.
	pub lines:       usize,
	/// The field's computed `line-height` in CSS px.
	pub line_height: f32,
}

/// Caret width in CSS px.
pub(super) const CARET_WIDTH: f32 = 1.0;

/// A field state saved for undo.
#[derive(Debug, Default)]
struct Snapshot {
	/// Value.
	value:    String,
	/// Caret byte offset.
	caret:    usize,
	/// Anchor byte offset.
	anchor:   usize,
	/// What the field's behavior saved ([`FieldBehavior::save`]).
	behavior: Option<Box<dyn Any + Send + Sync>>,
}

/// Kind of the last edit; consecutive edits of one kind share an undo step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Group {
	/// Never coalesced (paste, cut, IME replacement).
	#[default]
	None,
	/// Typing.
	Typing,
	/// Single-grapheme backward deletes.
	DeletingBackward,
	/// Single-grapheme forward deletes.
	DeletingForward,
}

/// Undo/redo history of a field.
#[derive(Debug, Default)]
pub(super) struct History {
	/// States to return to, oldest first.
	undo:  Vec<Snapshot>,
	/// Undone states, most recent last.
	redo:  Vec<Snapshot>,
	/// Group of the last edit (reset by caret moves).
	group: Group,
}

/// Whether `node` is a live text field (`<input>` / `<textarea>`).
pub(super) fn is_field(doc: &Document, node: NodeId) -> bool {
	doc.contains(node) && doc.node(node).tag().is_some_and(Tag::is_text_field)
}

/// Whether text field `node` takes edits from input: it is not `readonly`.
/// A read-only field still moves its caret, selects and copies, and the app
/// still sets its value ([`Document::set_input_value`]).
pub(super) fn writable(doc: &Document, node: NodeId) -> bool {
	doc.attr(node, "readonly").is_none()
}

/// Whether field `node` is a `<textarea>`.
fn is_textarea(doc: &Document, node: NodeId) -> bool {
	doc.node(node).tag() == Some(Tag::Textarea)
}

/// `text` as field content: a textarea's line breaks normalized to `\n`; an
/// input's trailing ones dropped and each other one a space, as a browser's
/// single-line field takes inserted text (Blink's `TextFieldInputType`).
fn clean(textarea: bool, text: &str) -> Cow<'_, str> {
	if textarea {
		if text.contains('\r') {
			Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
		} else {
			Cow::Borrowed(text)
		}
	} else if text.contains(['\r', '\n']) {
		let text = text.trim_end_matches(['\r', '\n']);
		Cow::Owned(text.replace("\r\n", " ").replace(['\r', '\n'], " "))
	} else {
		Cow::Borrowed(text)
	}
}

/// The selected byte range, ordered.
const fn range(input: &FieldState) -> (usize, usize) {
	if input.caret < input.anchor {
		(input.caret, input.anchor)
	} else {
		(input.anchor, input.caret)
	}
}

/// The caret offset in the displayed text (value with preedit spliced in).
fn display_caret(input: &FieldState) -> usize {
	input.caret
		+ input
			.preedit
			.as_ref()
			.map_or_default(|p| p.cursor.map_or(p.text.len(), |c| c.1))
}

/// Identity of a controlled draft. Numeric model keys compare directly;
/// borrowed text keys are copied only when binding a different draft.
#[derive(Debug, PartialEq, Eq)]
pub enum FieldIdentity<'a> {
	/// The node itself identifies the field.
	Stable,
	/// One of a model's numbered drafts.
	Number(u64),
	/// A named draft.
	Text(Cow<'a, str>),
}

impl FieldIdentity<'_> {
	fn owned(self) -> FieldIdentity<'static> {
		match self {
			Self::Stable => FieldIdentity::Stable,
			Self::Number(id) => FieldIdentity::Number(id),
			Self::Text(id) => FieldIdentity::Text(Cow::Owned(id.into_owned())),
		}
	}
}

impl<'a> From<Option<&'a str>> for FieldIdentity<'a> {
	fn from(key: Option<&'a str>) -> Self {
		key.map_or(Self::Stable, Self::from)
	}
}
impl<'a> From<&'a str> for FieldIdentity<'a> {
	fn from(key: &'a str) -> Self {
		Self::Text(Cow::Borrowed(key))
	}
}
impl<'a> From<&'a String> for FieldIdentity<'a> {
	fn from(key: &'a String) -> Self {
		Self::from(key.as_str())
	}
}
impl From<u64> for FieldIdentity<'_> {
	fn from(key: u64) -> Self {
		Self::Number(key)
	}
}
impl From<&u64> for FieldIdentity<'_> {
	fn from(key: &u64) -> Self {
		Self::Number(*key)
	}
}
impl<'a, 'b: 'a, T: ?Sized> From<&'a &'b T> for FieldIdentity<'a>
where
	Self: From<&'a T>,
{
	fn from(key: &'a &'b T) -> Self {
		Self::from(*key)
	}
}

/// Model shadow allocated only for a controlled field.
#[derive(Debug)]
pub(super) struct Controlled {
	key:       FieldIdentity<'static>,
	/// Only while the field is locally edited: the last value its model
	/// published. Synced fields keep their text exactly once.
	published: Option<String>,
}

fn before_local_edit(field: &mut FieldState) {
	if let Some(model) = &mut field.controlled
		&& model.published.is_none()
	{
		model.published = Some(field.value.clone());
	}
}

/// A captured UTF-8 byte span in one revision of one field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldSpan {
	node:     NodeId,
	revision: u64,
	start:    usize,
	end:      usize,
}

impl FieldSpan {
	/// The captured range, only while its original bytes are current.
	pub fn range(self, doc: &Document, node: NodeId) -> Option<Range<usize>> {
		(node == self.node
			&& doc.contains(node)
			&& doc.node(node).input.field().generation == self.revision)
			.then_some(self.start..self.end)
	}
}

fn request_reveal(doc: &mut Document, node: NodeId) {
	if doc.focused() == Some(node) {
		doc.input.reveal = Some(node);
		doc.input.following_caret = Some(node);
	}
}

pub fn flush_reveal(doc: &mut Document) {
	if let Some(node) = doc.input.reveal.take()
		&& doc.focused() == Some(node)
	{
		doc.flush();
		reveal(doc, node, true);
	}
}

/// Restarts the blink, schedules caret reveal and invalidates the field.
fn touched(doc: &mut Document, node: NodeId, value_changed: bool) {
	let now = doc.now;
	let input = doc.node_mut(node).input.field_mut();
	input.caret_epoch = now;
	if value_changed {
		input.generation = input.generation.wrapping_add(1);
		doc.mark_layout(node);
		queue(doc, EventKind::Input, node);
	} else {
		doc.mark_paint(node);
	}
	request_reveal(doc, node);
}

/// Moves caret and anchor (no value change), each where the field's
/// behavior lands it ([`FieldBehavior::snap`]): the caret the way it is
/// going, an anchor away from the caret.
pub(super) fn select(doc: &mut Document, node: NodeId, caret: usize, anchor: usize) {
	let input = doc.node_mut(node).input.field_mut();
	if let Some(history) = &mut input.history {
		history.group = Group::None;
	}
	let (caret, anchor) = match input.behavior.as_deref() {
		None => (caret, anchor),
		Some(behavior) => {
			let snapped = behavior.snap(&input.value, caret, caret >= input.caret);
			let anchor = if anchor == caret {
				snapped
			} else {
				behavior.snap(&input.value, anchor, anchor > caret)
			};
			(snapped, anchor)
		},
	};
	input.goal_x = None;
	if input.caret == caret && input.anchor == anchor {
		return;
	}
	spelling::caret_moving(doc, node, caret, anchor);
	let input = doc.node_mut(node).input.field_mut();
	input.set_selection(caret, anchor);
	touched(doc, node, false);
}

/// Saves the current state for undo unless it continues the last edit group,
/// keeping at most `limit` steps ([`crate::InputTuning::undo_limit`]).
fn record(input: &mut FieldState, group: Group, limit: usize) {
	let snapshot = Snapshot {
		value:    input.value.clone(),
		caret:    input.caret,
		anchor:   input.anchor,
		behavior: input.behavior.as_deref().and_then(FieldBehavior::save),
	};
	let history = input.history.get_or_insert_default();
	history.redo.clear();
	if group != Group::None && history.group == group {
		return;
	}
	history.group = group;
	// Room for the new step (all the steps over a limit lowered since).
	let excess = (history.undo.len() + 1).saturating_sub(limit);
	history.undo.drain(..excess.min(history.undo.len()));
	history.undo.push(snapshot);
}

/// Replaces bytes `from..to` with `text`, collapsing the caret after it,
/// unless the field is read-only ([`writable`]). A non-empty range grows as
/// the field's behavior widens it ([`FieldBehavior::widen`]), which then
/// hears of the edit. Returns whether the value changed.
fn splice(
	doc: &mut Document,
	node: NodeId,
	mut from: usize,
	mut to: usize,
	text: &str,
	group: Group,
) -> bool {
	if !writable(doc, node) {
		return false;
	}
	let limit = doc.host.tuning.undo_limit;
	let input = doc.node_mut(node).input.field_mut();
	if from < to
		&& let Some(behavior) = input.behavior.as_deref()
	{
		Range { start: from, end: to } = behavior.widen(&input.value, from..to);
	}
	if from == to && text.is_empty() {
		return false;
	}
	before_local_edit(input);
	record(input, group, limit);
	input.value.replace_range(from..to, text);
	if let Some(behavior) = input.behavior.as_deref_mut() {
		behavior.edited(from, to, text.len());
	}
	let after = from + text.len();
	input.set_selection(after, after);
	input.goal_x = None;
	let typing = matches!(group, Group::Typing | Group::DeletingBackward | Group::DeletingForward);
	spelling::edited(doc, node, from, to, text, typing);
	touched(doc, node, true);
	true
}

/// Replaces bytes `from..to` with `text` (see [`clean`] for line breaks) as
/// its own undo step, with the caret after it.
pub(super) fn replace(doc: &mut Document, node: NodeId, from: usize, to: usize, text: &str) {
	let text = clean(is_textarea(doc, node), text);
	splice(doc, node, from, to, &text, Group::None);
}

/// Inserts committed or pasted text over the selection (see [`clean`] for
/// line breaks) and ends any composition.
pub(super) fn insert(doc: &mut Document, node: NodeId, text: &str, group: Group) {
	let text = clean(is_textarea(doc, node), text);
	let had_preedit = doc
		.node_mut(node)
		.input
		.field_mut()
		.preedit
		.take()
		.is_some();
	let (from, to) = range(doc.node(node).input.field());
	if !splice(doc, node, from, to, &text, group) && had_preedit {
		doc.mark_layout(node);
		touched(doc, node, false);
	}
}

/// Typed text in overwrite mode ([`FieldBehavior::overwrite`]): at a
/// collapsed caret it replaces as many
/// graphemes after the caret as `text` holds, stopping at a line break
/// (an editor's Insert-key mode); a selection or composition is replaced
/// as by [`insert`].
pub(super) fn overwrite(doc: &mut Document, node: NodeId, text: &str) {
	let input = doc.node(node).input.field();
	let (from, to) = range(input);
	if from != to || input.preedit.is_some() {
		insert(doc, node, text, Group::Typing);
		return;
	}
	let text = clean(is_textarea(doc, node), text);
	let value = &input.value;
	let mut end = from;
	let mut at = 0;
	while at < text.len() && end < value.len() && !value[end..].starts_with(['\n', '\r']) {
		at = segment::next_grapheme(&*text, at);
		end = segment::next_grapheme(value, end);
	}
	splice(doc, node, from, end, &text, Group::Typing);
}

/// Updates IME marked text (`cursor` = selected byte range inside it); an
/// empty `text` ends the composition. A read-only field takes none.
pub(super) fn compose(
	doc: &mut Document,
	node: NodeId,
	text: String,
	cursor: Option<(usize, usize)>,
) {
	if text.is_empty() {
		if doc
			.node_mut(node)
			.input
			.field_mut()
			.preedit
			.take()
			.is_some()
		{
			doc.mark_layout(node);
			touched(doc, node, false);
		}
		return;
	}
	if !writable(doc, node) {
		return;
	}
	let (from, to) = range(doc.node(node).input.field());
	if from != to {
		splice(doc, node, from, to, "", Group::None);
	}
	let cursor = cursor.map(|(a, b)| (segment::floor_char(&text, a), segment::floor_char(&text, b)));
	doc.node_mut(node).input.field_mut().preedit = Some(Preedit { text, cursor });
	doc.mark_layout(node);
	touched(doc, node, false);
}

/// Moves the caret to `to`, keeping the anchor when extending.
fn move_to(doc: &mut Document, node: NodeId, to: usize, extend: bool) -> bool {
	let anchor = if extend {
		doc.node(node).input.field().anchor
	} else {
		to
	};
	select(doc, node, to, anchor);
	true
}

/// Deletes `from..to` (the selection instead, when there is one, as its own
/// undo step). `group` coalesces consecutive single-grapheme deletes in one
/// direction; word and line deletes pass [`Group::None`].
fn delete(doc: &mut Document, node: NodeId, from: usize, to: usize, group: Group) -> bool {
	let (start, end) = range(doc.node(node).input.field());
	if start == end {
		splice(doc, node, from, to, "", group);
	} else {
		splice(doc, node, start, end, "", Group::None);
	}
	true
}

/// Selects the whole value.
pub(super) fn select_all(doc: &mut Document, node: NodeId) {
	let len = doc.node(node).input.field().value.len();
	select(doc, node, len, 0);
}

/// Puts the selection on the clipboard ([`Document::copy`]); a secret's
/// ([`Document::is_secret`]) never goes there. Returns whether it copied.
fn copy(doc: &mut Document, node: NodeId) -> bool {
	let input = doc.node(node).input.field();
	let (start, end) = range(input);
	if start == end || doc.is_secret(node) {
		return false;
	}
	let text = input.value[start..end].to_owned();
	doc.input.copied = Some(text);
	true
}

/// Restores the previous (or undone, for `redo`) state, unless the field is
/// read-only ([`writable`]).
fn undo(doc: &mut Document, node: NodeId, redo: bool) {
	if !writable(doc, node) {
		return;
	}
	let input = doc.node_mut(node).input.field_mut();
	let Some(history) = input.history.as_deref_mut() else {
		return;
	};
	let (from, to) = if redo {
		(&mut history.redo, &mut history.undo)
	} else {
		(&mut history.undo, &mut history.redo)
	};
	let Some(snapshot) = from.pop() else {
		return;
	};
	if let Some(model) = &mut input.controlled
		&& model.published.is_none()
	{
		model.published = Some(input.value.clone());
	}
	to.push(Snapshot {
		value:    std::mem::replace(&mut input.value, snapshot.value),
		caret:    input.caret,
		anchor:   input.anchor,
		behavior: input.behavior.as_deref().and_then(FieldBehavior::save),
	});
	if let Some(behavior) = input.behavior.as_deref_mut() {
		behavior.restore(snapshot.behavior);
	}
	history.group = Group::None;
	input.set_selection(snapshot.caret, snapshot.anchor);
	input.preedit = None;
	spelling::replaced(doc, node);
	touched(doc, node, true);
}

/// Index of the line of `para` at paragraph y `y` (the last one below all
/// lines).
fn line_at(para: &Paragraph, y: f32) -> usize {
	para
		.lines
		.iter()
		.position(|l| y < l.y + l.height)
		.unwrap_or_else(|| para.lines.len().saturating_sub(1))
}

/// First value offset on line `line` of `para` (its logical start).
fn line_start(para: &Paragraph, value: &str, line: usize) -> usize {
	if para.is_bidi() {
		// The logical start is not at a visual end.
		let start = para.line_bounds(line).map_or_default(|(start, _)| start.1);
		return segment::snap(value, start);
	}
	let l = &para.lines[line];
	segment::snap(value, para.hit_logical(f32::NEG_INFINITY, l.y + l.height * 0.5).1)
}

/// Last caret offset on line `line` of `para` (its logical end, kept on the
/// line).
fn line_end(para: &Paragraph, value: &str, line: usize) -> usize {
	if para.is_bidi() {
		let end = para.line_bounds(line).map_or(value.len(), |(_, end)| end.1);
		return keep_on_line(para, value, line, segment::snap(value, end));
	}
	hit_line(para, value, line, f32::INFINITY)
}

/// `offset`, hit on line `line`, kept on that line: the end of a soft-wrapped
/// line is also the start of the next, where the caret would show, so it
/// steps back before the last grapheme (the hanging space).
fn keep_on_line(para: &Paragraph, value: &str, line: usize, offset: usize) -> usize {
	if line + 1 < para.lines.len() {
		let next = line_start(para, value, line + 1);
		if offset >= next && next > line_start(para, value, line) {
			return segment::prev_grapheme(value, next);
		}
	}
	offset
}

/// The value offset nearest paragraph x `x` on line `line` of `para`.
fn hit_line(para: &Paragraph, value: &str, line: usize, x: f32) -> usize {
	let l = &para.lines[line];
	let offset = segment::snap(value, para.hit_logical(x, l.y + l.height * 0.5).1);
	keep_on_line(para, value, line, offset)
}

/// The laid-out value of textarea `node` (`None` before layout, and while
/// it is empty: the paragraph then shows the placeholder).
fn value_paragraph(doc: &Document, node: NodeId) -> Option<&Paragraph> {
	let n = doc.node(node);
	let para = &n.layout.inline.as_ref()?.paragraph;
	(!n.input.field().value.is_empty() && !para.lines.is_empty()).then_some(para)
}

/// The visual line of textarea `node` holding offset `at`, as a value range
/// (Home / End targets); the whole value before layout.
fn visual_line(doc: &Document, node: NodeId, at: usize) -> (usize, usize) {
	let value = doc.node(node).input.field().value.as_str();
	let Some(para) = value_paragraph(doc, node) else {
		return (0, value.len());
	};
	let (_, y, height) = para.caret(0, at);
	// Zero-height lines share a y coordinate, so use explicit line breaks.
	if height <= 0.0 {
		return segment::line_at(value, at);
	}
	let line = line_at(para, y);
	(line_start(para, value, line), line_end(para, value, line))
}

/// Whether field `node` shows a bidirectional value (a right-to-left `dir`
/// or right-to-left text), its layout brought up to date first: `Some` with
/// whether its base direction is right to left. Plain values skip the
/// flush.
fn bidi_layout(doc: &mut Document, node: NodeId) -> Option<bool> {
	if !value_paragraph(doc, node).is_some_and(Paragraph::is_bidi) {
		return None;
	}
	doc.flush();
	value_paragraph(doc, node)
		.filter(|para| para.is_bidi())
		.map(Paragraph::is_rtl)
}

/// The value offset visually next to `from` in bidirectional field `node`
/// (`right`: to its right, across lines in reading order); `from` at the
/// value's visual ends.
fn visual_step(doc: &Document, node: NodeId, from: usize, right: bool) -> usize {
	let value = doc.node(node).input.field().value.as_str();
	value_paragraph(doc, node)
		.and_then(|para| para.visual_step(0, from, right))
		.map_or(from, |(_, to)| segment::snap(value, to))
}

/// Where Up (`down == false`) / Down moves the caret of textarea `node` from
/// offset `from`, and the paragraph x it aims for (the goal of consecutive
/// vertical moves). Past the first / last line it goes to the value's start
/// / end.
fn vertical(doc: &Document, node: NodeId, from: usize, down: bool) -> (usize, Option<f32>) {
	let input = doc.node(node).input.field();
	let value = input.value.as_str();
	let edge = if down { value.len() } else { 0 };
	let Some(para) = value_paragraph(doc, node) else {
		return (edge, None);
	};
	let (x, y, _) = para.caret(0, from);
	let goal = input.goal_x.unwrap_or(x);
	let line = line_at(para, y);
	let target = if down {
		Some(line + 1).filter(|&l| l < para.lines.len())
	} else {
		line.checked_sub(1)
	};
	let to = target.map_or(edge, |line| hit_line(para, value, line, goal));
	(to, Some(goal))
}

/// Runs an editing command on field `node`; returns whether it was consumed.
pub(super) fn command(doc: &mut Document, node: NodeId, command: EditCommand) -> bool {
	use EditCommand::*;
	let textarea = is_textarea(doc, node);
	let mode = crate::style::text_writing_mode(&doc.node(node).style.computed);
	// The editing model works in inline/block axes. Vertical fields still
	// move the caret in the physical direction of the arrow key.
	let command = if mode.is_vertical() {
		let advance_left = mode == crate::text::WritingMode::VerticalRl;
		match command {
			MoveUp { extend } => MoveLeft { extend },
			MoveDown { extend } => MoveRight { extend },
			MoveLeft { extend } | MoveRight { extend } => {
				let advance = matches!(command, MoveLeft { .. }) == advance_left;
				if advance {
					MoveDown { extend }
				} else {
					MoveUp { extend }
				}
			},
			_ => command,
		}
	} else {
		command
	};
	if textarea
		&& matches!(
			command,
			MoveUp { .. }
				| MoveDown { .. }
				| MoveLineStart { .. }
				| MoveLineEnd { .. }
				| MoveParagraphBackward { .. }
				| MoveParagraphForward { .. }
				| DeleteToLineStart
				| DeleteToLineEnd
		) {
		// Visual lines come from the current layout.
		doc.flush();
	}
	// Bidirectional values move the caret visually: Left / Right by what is
	// on screen, words in reading order.
	let bidi = if matches!(
		command,
		MoveLeft { .. } | MoveRight { .. } | MoveWordLeft { .. } | MoveWordRight { .. }
	) {
		bidi_layout(doc, node)
	} else {
		None
	};
	let input = doc.node(node).input.field();
	if input.preedit.is_some() {
		return false;
	}
	let value = input.value.as_str();
	let (start, end) = range(input);
	let collapsed = start == end;
	let caret = input.caret;
	let len = value.len();
	match command {
		MoveLeft { extend } | MoveRight { extend } if bidi.is_some() => {
			let (right, rtl) = (matches!(command, MoveRight { .. }), bidi == Some(true));
			let to = if extend || collapsed {
				visual_step(doc, node, caret, right)
			} else if right == rtl {
				// The selection's visually left / right end, by base direction.
				start
			} else {
				end
			};
			move_to(doc, node, to, extend)
		},
		MoveWordLeft { extend } if bidi == Some(true) => {
			let to = segment::word_right(value, if extend || collapsed { caret } else { end });
			move_to(doc, node, to, extend)
		},
		MoveWordRight { extend } if bidi == Some(true) => {
			let to = segment::word_left(value, if extend || collapsed { caret } else { start });
			move_to(doc, node, to, extend)
		},
		MoveLeft { extend } => {
			let to = if extend || collapsed {
				segment::prev_grapheme(value, caret)
			} else {
				start
			};
			move_to(doc, node, to, extend)
		},
		MoveRight { extend } => {
			let to = if extend || collapsed {
				segment::next_grapheme(value, caret)
			} else {
				end
			};
			move_to(doc, node, to, extend)
		},
		MoveWordLeft { extend } => {
			let to = segment::word_left(value, if extend || collapsed { caret } else { start });
			move_to(doc, node, to, extend)
		},
		MoveWordRight { extend } => {
			let to = segment::word_right(value, if extend || collapsed { caret } else { end });
			move_to(doc, node, to, extend)
		},
		// A field's paragraphs are its lines.
		MoveLineStart { extend } | MoveParagraphBackward { extend } if textarea => {
			let (to, _) = visual_line(doc, node, if extend || collapsed { caret } else { start });
			move_to(doc, node, to, extend)
		},
		MoveLineEnd { extend } | MoveParagraphForward { extend } if textarea => {
			let (_, to) = visual_line(doc, node, if extend || collapsed { caret } else { end });
			move_to(doc, node, to, extend)
		},
		MoveUp { extend } | MoveDown { extend } if textarea => {
			let down = matches!(command, MoveDown { .. });
			let from = match (extend || collapsed, down) {
				(true, _) => caret,
				(false, true) => end,
				(false, false) => start,
			};
			let (to, goal) = vertical(doc, node, from, down);
			move_to(doc, node, to, extend);
			doc.node_mut(node).input.field_mut().goal_x = goal;
			true
		},
		// A textarea pages to its value's ends.
		PageUp { extend } if textarea => move_to(doc, node, 0, extend),
		PageDown { extend } if textarea => move_to(doc, node, len, extend),
		// Document moves go to the value's ends, and so do an input's line and
		// vertical moves (like `NSTextField`).
		MoveLineStart { extend }
		| MoveParagraphBackward { extend }
		| MoveUp { extend }
		| MoveDocStart { extend } => move_to(doc, node, 0, extend),
		MoveLineEnd { extend }
		| MoveParagraphForward { extend }
		| MoveDown { extend }
		| MoveDocEnd { extend } => move_to(doc, node, len, extend),
		DeleteBackward => {
			let from = segment::prev_grapheme(value, caret);
			delete(doc, node, from, caret, Group::DeletingBackward)
		},
		DeleteForward => {
			let to = segment::next_grapheme(value, caret);
			delete(doc, node, caret, to, Group::DeletingForward)
		},
		DeleteWordBackward => {
			let from = segment::word_left(value, caret);
			delete(doc, node, from, caret, Group::None)
		},
		DeleteWordForward => {
			let to = segment::word_right(value, caret);
			delete(doc, node, caret, to, Group::None)
		},
		DeleteToLineStart if textarea => {
			// At a line start it joins the line to the previous one.
			let (from, _) = visual_line(doc, node, caret);
			let from = if from == caret {
				segment::prev_grapheme(value, caret)
			} else {
				from
			};
			delete(doc, node, from, caret, Group::None)
		},
		DeleteToLineStart => delete(doc, node, 0, caret, Group::None),
		DeleteToLineEnd if textarea => {
			// At a line end it joins the next line to it.
			let (_, to) = visual_line(doc, node, caret);
			let to = if to == caret {
				segment::next_grapheme(value, caret)
			} else {
				to
			};
			delete(doc, node, caret, to, Group::None)
		},
		DeleteToLineEnd => delete(doc, node, caret, len, Group::None),
		InsertNewline if textarea => {
			insert(doc, node, "\n", Group::Typing);
			true
		},
		SelectAll => {
			select_all(doc, node);
			true
		},
		// A secret's selection is not copied, nor left to the document's.
		Copy => copy(doc, node) || !collapsed,
		// Cut takes what it copies, from a field that takes edits.
		Cut => {
			if writable(doc, node) && copy(doc, node) {
				splice(doc, node, start, end, "", Group::None);
			}
			true
		},
		Undo => {
			undo(doc, node, false);
			true
		},
		Redo => {
			undo(doc, node, true);
			true
		},
		// Paste arrives as `InputEvent::Paste`; an input's newline, tab and
		// cancel are the app's (KeyDown handlers) or focus navigation's
		// business; an input has no pages (like `NSTextField`), a field
		// scrolls only with its caret, and the kill buffer is the code
		// view's.
		Paste
		| Yank
		| InsertNewline
		| InsertTab
		| Cancel
		| PageUp { .. }
		| PageDown { .. }
		| ScrollToStart
		| ScrollToEnd => false,
	}
}

/// The value offset under viewport point `pos` (`None` while composing or
/// before layout).
pub(super) fn offset_at(doc: &Document, node: NodeId, pos: gfx::Vec2) -> Option<usize> {
	let n = doc.node(node);
	let input = n.input.field();
	if input.preedit.is_some() {
		return None;
	}
	if input.value.is_empty() {
		return Some(0);
	}
	let inline = n.layout.inline.as_ref()?;
	let para = &inline.paragraph;
	let at = paint::to_local(doc, node, pos.x, pos.y)?;
	let textarea = n.tag() == Some(Tag::Textarea);
	let scroll = if textarea {
		n.scroll
	} else {
		input_scroll(n.input.scroll_x, para.writing_mode)
	};
	let local = para.logical_point(at - inline.origin + scroll);
	let offset = segment::snap(&input.value, para.hit_logical(local.x, local.y).1);
	if textarea && !para.lines.is_empty() {
		return Some(keep_on_line(para, &input.value, line_at(para, local.y), offset));
	}
	Some(offset)
}

/// The range a double (`Unit::Word`) or triple (`Unit::Paragraph`) click at
/// `offset` selects: a word; a textarea's line between line breaks, an
/// input's whole value.
fn unit_at(doc: &Document, node: NodeId, unit: Unit, offset: usize) -> (usize, usize) {
	let value = doc.node(node).input.field().value.as_str();
	match unit {
		Unit::Char => (offset, offset),
		Unit::Word => segment::word_at(value, offset),
		Unit::Paragraph if is_textarea(doc, node) => segment::line_at(value, offset),
		Unit::Paragraph => (0, value.len()),
	}
}

/// Primary press in focused field `node`: places the caret (1 click, shift
/// extends), selects a word (2) or a paragraph (3+: a textarea's line, an
/// input's value). Returns the drag that extends the selection.
pub(super) fn pointer_down(
	doc: &mut Document,
	node: NodeId,
	pos: gfx::Vec2,
	clicks: u32,
	extend: bool,
) -> Option<Drag> {
	let offset = offset_at(doc, node, pos)?;
	let input = doc.node(node).input.field();
	let (caret, anchor, unit, origin) = match clicks {
		0 | 1 => {
			let anchor = if extend { input.anchor } else { offset };
			(offset, anchor, Unit::Char, (anchor, anchor))
		},
		clicks => {
			let unit = if clicks == 2 {
				Unit::Word
			} else {
				Unit::Paragraph
			};
			let (a, b) = unit_at(doc, node, unit, offset);
			(b, a, unit, (a, b))
		},
	};
	select(doc, node, caret, anchor);
	// The caret shows at once, as a browser's does, even when the press left
	// it where it was (a click into the field that already had focus).
	touched(doc, node, false);
	Some(Drag::Field { unit, origin: doc.field_span(node, origin.0..origin.1)? })
}

/// A touch's long press selects the word at viewport point `pos` in field
/// `node`. Returns the drag that goes on extending it by words; `None`
/// while composing or before layout.
pub(super) fn select_word(doc: &mut Document, node: NodeId, pos: gfx::Vec2) -> Option<Drag> {
	let offset = offset_at(doc, node, pos)?;
	let (a, b) = unit_at(doc, node, Unit::Word, offset);
	select(doc, node, b, a);
	Some(Drag::Field { unit: Unit::Word, origin: doc.field_span(node, a..b)? })
}

/// Pointer moved to `pos` while selecting in field `node` from `origin`, a
/// range of the captured value. A value changed since (typing, an
/// app setting it, undo) ends the drag: `origin` indexes text that is gone.
pub(super) fn drag(
	doc: &mut Document,
	unit: Unit,
	origin: FieldSpan,
	pos: gfx::Vec2,
) -> Option<NodeId> {
	let node = origin.node;
	let Some(Range { start, end }) = origin.range(doc, node) else {
		doc.input.drag = None;
		return None;
	};
	let origin = (start, end);
	let offset = offset_at(doc, node, pos)?;
	let (caret, anchor) = match unit {
		Unit::Char => (offset, origin.0),
		// An input's paragraph is its whole value: nothing to extend.
		Unit::Paragraph if !is_textarea(doc, node) => return None,
		Unit::Word | Unit::Paragraph => {
			let (a, b) = unit_at(doc, node, unit, offset);
			if a < origin.0 {
				(a, origin.1)
			} else {
				(b.max(origin.1), origin.0)
			}
		},
	};
	select(doc, node, caret, anchor);
	Some(node)
}

/// Field `node` gained focus (it is spell-checked from now on).
pub(super) fn focused(doc: &mut Document, node: NodeId) {
	doc.node_mut(node).input.field_mut().caret_epoch = doc.now;
	request_reveal(doc, node);
	doc.mark_paint(node);
	relayout_cut(doc, node);
	spelling::focused(doc, node);
}

/// A field drops unconfirmed text on blur unless the draft explicitly
/// keeps it (`data-commit-on-blur`). An input scrolls back to the start.
pub(super) fn blurred(doc: &mut Document, node: NodeId) {
	if doc.node(node).input.preedit().is_some() {
		if doc.attr(node, "data-commit-on-blur").is_some() {
			doc.commit_composition(node);
		} else {
			doc.node_mut(node).input.field_mut().preedit = None;
			doc.mark_layout(node);
		}
	}
	doc.node_mut(node).input.scroll_x = 0.0;
	doc.mark_paint(node);
	relayout_cut(doc, node);
	spelling::blurred(doc, node);
}

/// An input under `text-overflow: ellipsis` lays its line out again as it
/// gains or loses focus: cut at its width with an ellipsis while unfocused,
/// whole (scrolling to the caret) while focused.
fn relayout_cut(doc: &mut Document, node: NodeId) {
	if !is_textarea(doc, node)
		&& doc
			.node(node)
			.style
			.computed
			.is(Property::TextOverflow, Keyword::Ellipsis)
	{
		doc.mark_layout(node);
	}
}

/// The single-line field's scroll offset in physical axes.
pub const fn input_scroll(scroll: f32, mode: crate::text::WritingMode) -> gfx::Vec2 {
	if mode.is_vertical() {
		gfx::Vec2::new(0.0, scroll)
	} else {
		gfx::Vec2::new(scroll, 0.0)
	}
}

/// Keeps the caret of focused field `node` inside its content box and
/// publishes its viewport rect as [`super::InputState::caret`]. An input
/// always follows its caret (adjusting `scroll_x`); a textarea scrolls to it
/// only when `follow` (the caret moved or the value changed), so wheel
/// scrolling away from the caret sticks.
pub(super) fn reveal(doc: &mut Document, node: NodeId, follow: bool) {
	if is_textarea(doc, node) {
		reveal_textarea(doc, node, follow);
		return;
	}
	let n = doc.node(node);
	let Some(inline) = n.layout.inline.as_ref() else {
		doc.input.caret = None;
		return;
	};
	let input = n.input.field();
	let l = &n.layout;
	let para = &inline.paragraph;
	let vertical = para.writing_mode.is_vertical();
	let width = if vertical {
		l.height - l.border.vertical() - l.padding.vertical()
	} else {
		l.width - l.border.horizontal() - l.padding.horizontal()
	}
	.max(0.0);
	let placeholder = input.value.is_empty() && input.preedit.is_none();
	let caret = para.caret_rect(0, if placeholder { 0 } else { display_caret(input) }, CARET_WIDTH);
	let x = if vertical { caret.y } else { caret.x };
	let text_width = if placeholder {
		0.0
	} else {
		inline.paragraph.width
	};
	let mut scroll = n.input.scroll_x;
	if x - scroll > width - CARET_WIDTH {
		scroll = x - width + CARET_WIDTH;
	}
	if x < scroll {
		scroll = x;
	}
	scroll = scroll.clamp(0.0, (text_width + CARET_WIDTH - width).max(0.0));
	let origin = inline.origin;
	let old = n.input.scroll_x;
	let rect = doc.rect_now(node).raw();
	let at = rect.origin() + origin - input_scroll(scroll, para.writing_mode);
	doc.input.caret = Some(caret + at);
	if scroll != old {
		doc.node_mut(node).input.scroll_x = scroll;
		doc.mark_paint(node);
	}
}

/// The scroll offset on one axis that shows the span `start..end` in a view
/// of `size` scrolled to `current`, moving as little as possible (the start
/// wins when the span does not fit).
fn follow_axis(start: f32, end: f32, size: f32, current: f32) -> f32 {
	let mut scroll = current;
	if end - scroll > size {
		scroll = end - size;
	}
	if start < scroll {
		scroll = start;
	}
	scroll
}

/// [`reveal`] for textarea `node`: scrolls the box (when `follow`) so the
/// caret line and the padding around it are visible, queueing a Scroll
/// event when it moved.
fn reveal_textarea(doc: &mut Document, node: NodeId, follow: bool) {
	let n = doc.node(node);
	let Some(inline) = n.layout.inline.as_ref() else {
		doc.input.caret = None;
		return;
	};
	let input = n.input.field();
	let l = &n.layout;
	let placeholder = input.value.is_empty() && input.preedit.is_none();
	let caret = inline.paragraph.caret_rect(
		0,
		if placeholder { 0 } else { display_caret(input) },
		CARET_WIDTH,
	);
	let origin = inline.origin;
	let old = n.scroll;
	let mut scroll = old;
	if follow {
		// The caret in padding-box coordinates, padded like the content.
		let left = origin.x - l.border.left + caret.x;
		let top = origin.y - l.border.top + caret.y;
		let (pad, client, max) = (l.padding, doc.client_size(node), doc.max_scroll(node));
		scroll = gfx::Vec2::new(
			follow_axis(left - pad.left, left + caret.w + pad.right, client.w, old[0]),
			follow_axis(top - pad.top, top + caret.h + pad.bottom, client.h, old[1]),
		);
		scroll = gfx::Vec2::new(scroll[0].clamp(0.0, max[0]), scroll[1].clamp(0.0, max[1]));
	}
	let rect = doc.rect_now(node).raw();
	doc.input.caret = Some(caret + rect.origin() + origin - scroll);
	if scroll != old {
		doc.input.cancel_wheel(node);
		doc.set_scroll_offset(node, scroll[0], scroll[1]);
		queue(doc, EventKind::Scroll, node);
	}
}

impl Document {
	/// Capture a delayed edit's range, rejecting invalid UTF-8 boundaries.
	pub fn field_span(&self, node: NodeId, range: Range<usize>) -> Option<FieldSpan> {
		let field = self.node(node).input.field();
		(is_field(self, node) && field.value.get(range.clone()).is_some()).then_some(FieldSpan {
			node,
			revision: field.generation,
			start: range.start,
			end: range.end,
		})
	}

	/// Value and selection revisions. Moving the caret does not change the
	/// value revision used by cached text segmentation and delayed edits.
	pub fn field_generations(&self, node: NodeId) -> (u64, u64) {
		let f = self.node(node).input.field();
		(f.generation, f.selection_generation)
	}

	/// Replace a previously captured field span as an ordinary edit. A span
	/// from another field or a superseded model revision is not applied.
	pub fn replace_field_span(&mut self, node: NodeId, span: FieldSpan, value: &str) -> bool {
		let Some(range) = span.range(self, node) else {
			return false;
		};
		if !writable(self, node) {
			return false;
		}
		self.node_mut(node).input.field_mut().preedit = None;
		replace(self, node, range.start, range.end, value);
		true
	}

	/// Reconcile a model value without replaying it on each render. An echo
	/// leaves composition, caret and undo untouched. A changed model edits
	/// the differing span; a changed logical key starts a fresh draft.
	pub fn sync_input_value<'a>(
		&mut self,
		node: NodeId,
		key: impl Into<FieldIdentity<'a>>,
		value: &str,
	) {
		let key = key.into();
		let value = if is_textarea(self, node) {
			clean(true, value)
		} else {
			Cow::Borrowed(value)
		};
		let old = self.node(node).input.field();
		let rekey = old.controlled.as_ref().is_some_and(|s| s.key != key);
		if old
			.controlled
			.as_ref()
			.is_some_and(|s| !rekey && s.published.as_deref().unwrap_or(&old.value) == value.as_ref())
		{
			return;
		}
		let limit = self.host.tuning.undo_limit;
		let now = self.now;
		let field = self.node_mut(node).input.field_mut();
		if let Some(model) = &mut field.controlled {
			if rekey {
				model.key = key.owned();
			}
			model.published = None;
		} else {
			field.controlled = Some(Box::new(Controlled { key: key.owned(), published: None }));
		}
		if !rekey && field.value == value {
			return;
		}
		if rekey {
			field.history = None;
			field.preedit = None;
			if let Some(b) = field.behavior.as_deref_mut() {
				b.edited(0, field.value.len(), value.len());
			}
			field.set_selection(value.len(), value.len());
		} else {
			let start = field
				.value
				.chars()
				.zip(value.chars())
				.take_while(|(a, b)| a == b)
				.map(|(c, _)| c.len_utf8())
				.sum::<usize>();
			let suffix = field.value[start..]
				.chars()
				.rev()
				.zip(value[start..].chars().rev())
				.take_while(|(a, b)| a == b)
				.map(|(c, _)| c.len_utf8())
				.sum::<usize>();
			let (before, after) = (field.value.len() - suffix, value.len() - suffix);
			let map = |at: usize| {
				if at >= before {
					after + (at - before)
				} else {
					at.min(start)
				}
			};
			if field.history.is_some() {
				record(field, Group::None, limit);
			}
			if let Some(b) = field.behavior.as_deref_mut() {
				b.edited(start, before, after - start);
			}
			field.set_selection(map(field.caret), map(field.anchor));
		}
		value.as_ref().clone_into(&mut field.value);
		field.goal_x = None;
		field.caret_epoch = now;
		field.generation = field.generation.wrapping_add(1);
		spelling::replaced(self, node);
		self.mark_layout(node);
		if rekey || self.input.following_caret == Some(node) {
			request_reveal(self, node);
		}
	}

	/// The value of text field (`<input>` / `<textarea>`) `node` (DOM
	/// `input.value`).
	pub fn input_value(&self, node: NodeId) -> &str {
		&self.node(node).input.field().value
	}

	/// The lines and line height of text field `node`'s value at its
	/// current width, its layout brought up to date first (a message box
	/// growing with its text); `None` when `node` is no text field.
	pub fn field_metrics(&mut self, node: NodeId) -> Option<FieldMetrics> {
		if !is_field(self, node) {
			return None;
		}
		self.flush();
		let lines = value_paragraph(self, node).map_or(1, |para| para.lines.len().max(1));
		let line_height = self.font_metrics(node)?.line_height;
		Some(FieldMetrics { lines, line_height })
	}

	/// Sets the value of text field (`<input>` / `<textarea>`) `node` (DOM
	/// `input.value = …`; a textarea's line breaks are normalized to `\n`):
	/// the caret moves to the end, composition and undo history are dropped,
	/// no `Input` event fires, known misspellings go, and the field's
	/// behavior hears of an edit replacing the whole value.
	pub fn set_input_value(&mut self, node: NodeId, value: &str) {
		let now = self.now;
		let value = if is_textarea(self, node) {
			clean(true, value)
		} else {
			Cow::Borrowed(value)
		};
		let field = self.node(node).input.field();
		if field.value == value && field.preedit.is_none() {
			// Unchanged: a field never edited keeps no state.
			return;
		}
		let input = self.node_mut(node).input.field_mut();
		if let Some(behavior) = input.behavior.as_deref_mut() {
			behavior.edited(0, input.value.len(), value.len());
		}
		before_local_edit(input);
		(*value).clone_into(&mut input.value);
		input.set_selection(value.len(), value.len());
		input.preedit = None;
		input.history = None;
		input.goal_x = None;
		input.caret_epoch = now;
		input.generation = input.generation.wrapping_add(1);
		spelling::replaced(self, node);
		self.mark_layout(node);
		request_reveal(self, node);
	}

	/// Inserts `text` over the selection of text field `node` (see
	/// [`Self::set_input_value`] for line breaks) as its own undo step,
	/// ending any composition, with the caret after it; an `Input` event
	/// fires. Like typing, it leaves a `readonly` field as it is.
	pub fn insert_input_text(&mut self, node: NodeId, text: &str) {
		insert(self, node, text, Group::None);
	}

	/// Commits the composition under way in text field `node` as the input
	/// method's commit would (typing at the caret; an `Input` event fires),
	/// before something the user did elsewhere that must see it (a button
	/// that sends the field), and has the host's input method drop its own
	/// ([`HostRequest::EndComposition`](crate::HostRequest::EndComposition)),
	/// so it never commits the text again. False without one.
	pub fn commit_composition(&mut self, node: NodeId) -> bool {
		let Some(text) = self
			.node(node)
			.input
			.field()
			.preedit
			.as_ref()
			.map(|p| p.text.clone())
		else {
			return false;
		};
		insert(self, node, &text, Group::Typing);
		self.input.end_composition = true;
		true
	}

	/// Has the host's input method start afresh, forgetting the text it typed
	/// ([`HostRequest::EndComposition`](crate::HostRequest::EndComposition)):
	/// the app moved the caret or changed the text of an input whose text it
	/// owns, so a correction would replace the wrong word.
	pub const fn restart_input_method(&mut self) {
		self.input.end_composition = true;
	}

	/// Gives text field `node` `behavior` (its editing beyond plain text;
	/// [`FieldBehavior`]), replacing any it had, or plain text editing
	/// again (`None`).
	pub fn set_field_behavior(&mut self, node: NodeId, behavior: Option<Box<dyn FieldBehavior>>) {
		let input = self.node_mut(node).input.field_mut();
		input.behavior = behavior;
		self.mark_layout(node);
	}

	/// Changes text field `node`'s behavior when it is a `B`, as an edit of
	/// the field that leaves its text as it is (making words bold): one undo
	/// step ([`FieldBehavior::save`]), and an `Input` event fires. Like
	/// typing, it leaves a `readonly` field alone. Whether it changed it.
	pub fn edit_field_behavior<B: FieldBehavior>(
		&mut self,
		node: NodeId,
		change: impl FnOnce(&mut B),
	) -> bool {
		if !writable(self, node) || self.field_behavior::<B>(node).is_none() {
			return false;
		}
		let limit = self.host.tuning.undo_limit;
		record(self.node_mut(node).input.field_mut(), Group::None, limit);
		if let Some(behavior) = self.field_behavior_mut(node) {
			change(behavior);
		}
		self.mark_layout(node);
		queue(self, EventKind::Input, node);
		request_reveal(self, node);
		true
	}

	/// Text field `node`'s behavior when it is a `B`
	/// ([`Self::set_field_behavior`]).
	pub fn field_behavior<B: FieldBehavior>(&self, node: NodeId) -> Option<&B> {
		let behavior: &dyn Any = self.node(node).input.field().behavior.as_deref()?;
		behavior.downcast_ref()
	}

	/// Text field `node`'s behavior when it is a `B`, to change; marks
	/// nothing for repaint.
	pub fn field_behavior_mut<B: FieldBehavior>(&mut self, node: NodeId) -> Option<&mut B> {
		let field = self.node_mut(node).input.held_mut()?.field.as_deref_mut()?;
		let behavior: &mut dyn Any = field.behavior.as_deref_mut()?;
		behavior.downcast_mut()
	}

	/// The custom-highlighted ranges of text field `node`'s value
	/// ([`FieldBehavior::highlights`]), in value order.
	pub(crate) fn field_highlights(&self, node: NodeId) -> &[TextHighlight] {
		self
			.node(node)
			.input
			.field()
			.behavior
			.as_deref()
			.map_or(&[][..], FieldBehavior::highlights)
	}

	/// Selects the whole value of text field `node` (DOM `input.select()`).
	pub fn select_input(&mut self, node: NodeId) {
		select_all(self, node);
	}

	/// Selects chars `start..end` of text field `node`'s value, caret at `end`
	/// (DOM `input.setSelectionRange(start, end)` in chars, not UTF-16
	/// units): both clamp to the value's length and a `start` past `end`
	/// collapses to `end`.
	pub fn select_input_range(&mut self, node: NodeId, start: usize, end: usize) {
		let value = &self.node(node).input.field().value;
		let byte = |chars: usize| {
			value
				.char_indices()
				.nth(chars)
				.map_or(value.len(), |(i, _)| i)
		};
		let end = byte(end);
		let start = byte(start).min(end);
		select(self, node, end, start);
	}
}

//! The editor over the view.
//!
//! An [`Editor`] owns the [`EditorState`], its [`DocView`], the file's
//! text with its [`Source`] (which turns every transaction into text edits
//! and outside text changes back into a step), the [`Keymap`], the input
//! rules' state and registered completion triggers. The host (the adapter
//! in `lib/editor`) feeds it the edit context's input
//! ([`Editor::before_input`], [`Editor::key_down`], the pointer calls),
//! applies the [`Output`]s it reports to the document's text and history,
//! hands outside changes back with [`Editor::read_text`], and paints the
//! caret and selection from the geometry calls.
//!
//! # Events
//!
//! Everything the host must act on is queued and taken with
//! [`Editor::take_events`], in order: [`EditorEvent::Changed`] for every
//! change of the text (the only place changes are reported:
//! [`Editor::dispatch`] and [`Editor::run`] return the same [`Output`] for
//! information), [`EditorEvent::SelectionChanged`], links to open, the
//! context menu, the link card, completion triggers and task toggles.
//!
//! # Input
//!
//! Text goes through [`keymap::wrap_selection`], then the input rules
//! (the typed text and the rule's conversion are separate changes, the
//! rule its own history group), then [`Transaction::insert_text`] with the
//! stored marks. Enter runs [`rules::handle_enter`] before the keymap.
//! Editing commands press their key name ([`keymap::edit_command_key`]) in
//! the keymap and fall back to the motion and deletion of
//! [`input`] (the browser acts
//! there; there is no native caret here). IME composition shows its text
//! through [`Editor::preedit`] (the host draws it at the caret; the
//! document does not change until the commit, after which the rules run).

#[cfg(test)]
mod tests;

use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

use stencil_textbuf::EditKind;
use stencil_ui::{
	BeforeInput, Document, EditCommand, EditContext, Key, KeyPress, Modifiers, NodeId,
	PointerButton, ScrollBehavior, ScrollBlock, Tag,
	gfx::{Rect, Size, Vec2},
};

use crate::{
	Math,
	edit::{
		commands::{
			self, Cx, blocks,
			core::{self, Active},
			list,
		},
		keymap::{self, ChordAction, Keymap},
		model::{Attrs, Fragment, Mark, MarkAttrs, MarkSet, MarkType, Node, NodeType, Slice},
		rules::{self, MathInput, RuleRun},
		source::{self, Source, TextEdit},
		state::{EditorState, Selection, Transaction, UiEvent, gap_cursor_valid},
		transform::{Mappable, Mapping, MarkRemoval, Step},
		view::{
			Caret, DocView, NodeViews,
			input::{self, Unit, ViewLayout},
		},
	},
};

/// The gap (px) kept between the caret and its scroll container's edge
/// when it is scrolled into view.
const SCROLL_MARGIN: f32 = 5.0;

/// A whole text read ahead for [`Editor::read_parsed`]: its tree and its
/// source index.
///
/// [`Parsed::of`] reads nothing but the text, so a host parses a file's
/// first text on a worker and hands the editor the result, where
/// [`Editor::read_text`] would parse it on the UI thread.
pub struct Parsed {
	/// The text.
	text:   String,
	/// Its document.
	doc:    Node,
	/// Its block spans.
	source: Source,
}

impl Parsed {
	/// Parses `text`.
	pub fn of(text: String) -> Self {
		let (doc, source) = Source::open(&text);
		Self { text, doc, source }
	}

	/// The text it was parsed from.
	pub fn text(&self) -> &str {
		&self.text
	}
}

/// A change the editor made to the text, for the host's document and
/// history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
	/// The text edits: ascending, non-overlapping ranges of the text before
	/// the change, each replaced by its text (one change set).
	pub edits:       Vec<TextEdit>,
	/// How it was made: typing and deleting runs coalesce into one undo
	/// group, everything else is its own.
	pub kind:        EditKind,
	/// Start a new undo group with this change even when it would coalesce
	/// (an input rule's conversion).
	pub break_group: bool,
	/// The selection before, as `(anchor, head)` offsets in the text before.
	pub before:      (usize, usize),
	/// The selection after, as `(anchor, head)` offsets in the text after.
	pub after:       (usize, usize),
}

/// Something the host acts on ([`Editor::take_events`]).
#[derive(Clone, Debug, PartialEq)]
pub enum EditorEvent {
	/// The text changed: apply the edits to the document and record them
	/// in its history.
	Changed(Output),
	/// The selection moved (or the document changed under it): repaint the
	/// caret and selection, break typing runs.
	SelectionChanged,
	/// Open a link's target (⌘-click; `true`: beside, ⌥⌘-click).
	Open(String, bool),
	/// Open the note a `[[wikilink]]` names (its target, ⌘-click; `true`:
	/// beside, ⌥⌘-click).
	Wiki(String, bool),
	/// The secondary button was pressed at viewport point (`x`, `y`), over
	/// document position `pos`: show the context menu.
	ContextMenu {
		/// Viewport x.
		x:   f32,
		/// Viewport y.
		y:   f32,
		/// The position under the point.
		pos: usize,
	},
	/// Show the link card (the `link` chord) for the link at the selection
	/// (`href`), or to link the selection (`None`).
	LinkCard {
		/// The target of the link at the selection.
		href: Option<String>,
	},
	/// A registered trigger is active or its query changed.
	Trigger {
		/// The host-supplied trigger identifier.
		id:    String,
		/// Token resolving to the trigger's range only in this active revision.
		range: TriggerRange,
		/// What was typed after the trigger.
		query: String,
	},
	/// A previously active trigger has closed.
	TriggerExit {
		/// The host-supplied trigger identifier.
		id: String,
	},
	/// The to-do before position `pos` was toggled by a click on its box
	/// (already applied; its [`Changed`](Self::Changed) precedes this).
	ToggleTask(usize),
}

/// An IME composition in progress ([`Editor::preedit`]): the host draws
/// the marked text at the caret of `pos`; the document holds none of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preedit {
	/// The marked text.
	pub text:   String,
	/// The IME's selected byte range inside `text`.
	pub cursor: Option<(usize, usize)>,
	/// The document position it shows at, mapped through changes made
	/// while composing (a command the IME passed on).
	pub pos:    usize,
}

/// What caret motion remembers between moves.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Motion {
	/// The goal column (viewport x) of consecutive vertical moves.
	goal:  Option<f32>,
	/// The caret's side at a soft wrap: −1 draws it at the end of the line
	/// above (after a move to a line's end), 1 at the start of the next.
	assoc: i8,
}

impl Default for Motion {
	fn default() -> Self {
		Self { goal: None, assoc: 1 }
	}
}

/// A drag selecting with the primary button.
#[derive(Clone, Copy, Debug)]
struct Drag {
	/// The selection's anchor (by character).
	anchor: usize,
	/// The anchor's word, for a drag started by a double click.
	word:   Option<(usize, usize)>,
}

/// Where a registered trigger may begin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerStart {
	/// At the start of a text line.
	LineStart,
	/// At a word boundary.
	WordStart,
	/// At the start of text or after an ASCII space.
	SpaceStart,
	/// At any position.
	Anywhere,
}

/// A host-defined completion trigger and its placement rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
	/// Identifier delivered with trigger events.
	pub id:    String,
	/// Nonempty text that begins the query.
	pub text:  String,
	/// Allowed position of the trigger.
	pub start: TriggerStart,
}

/// Handle to the active editor completion. Its document positions are exposed
/// only if the editor, document revision and active trigger still match.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TriggerRange {
	editor:   NodeId,
	revision: u64,
}

impl TriggerRange {
	/// The still-current document (model, not UTF-8 byte) range to replace.
	pub fn resolve(self, editor: &Editor) -> Option<Range<usize>> {
		let slash = &editor.slash;
		(self.editor == editor.root()
			&& self.revision == slash.revision
			&& slash.active
			&& slash
				.doc
				.as_ref()
				.is_some_and(|doc| doc.ptr_eq(&editor.state.doc)))
		.then(|| slash.range.clone())
	}
}

/// The slash menu's trigger state.
#[derive(Clone, Debug, Default)]
struct Slash {
	/// The immutable document on which the active range was computed.
	doc:       Option<Node>,
	revision:  u64,
	/// A trigger is active.
	active:    bool,
	/// Identifier of the active trigger.
	id:        String,
	/// Its range.
	range:     Range<usize>,
	/// Its query.
	query:     String,
	/// A composition was open when it was last updated.
	composing: bool,
	/// The trigger dismissed with Esc (it stays closed until the caret
	/// leaves it or whitespace is typed).
	dismissed: Option<Range<usize>>,
}

/// A math atom (`InlineMath` or `MathBlock`) unpacked as editable `$$…$$` text
/// while the caret is inside it. While `clean` is `Some`, no edit has been made
/// yet: `Editor::text` and `Editor::source` still hold the original atom so
/// moving the caret through a formula never dirties the file.
struct OpenMath {
	/// The unpacked range in `Editor::state.doc`.
	from:  usize,
	to:    usize,
	/// `true` when unpacked from a `MathBlock`, `false` from an `InlineMath`.
	block: bool,
	/// Present until the first real edit after unpacking.
	clean: Option<CleanMath>,
}

/// Snapshot held while an [`OpenMath`] has not been edited yet.
struct CleanMath {
	/// Document before unpacking (matches `Editor::text` and `Editor::source`).
	doc:      Node,
	/// Position of the original atom in `doc`.
	atom_pos: usize,
	/// Mapping from `doc` (atom) to the unpacked tree.
	forward:  Mapping,
	/// Inverse mapping from the unpacked tree back to `doc`.
	backward: Mapping,
}

/// One selection head per layout. Typing, input rules and composition can
/// all replace it in the same frame; only the final DOM anchor is measured.
#[derive(Clone, Copy)]
struct Head {
	caret:  Caret,
	scroll: bool,
	block:  Option<NodeId>,
}

#[derive(Default)]
struct HeadLayout {
	pending: Cell<Option<Head>>,
	target:  Cell<Option<Rect>>,
}

impl HeadLayout {
	fn publish(&self, ui: &mut Document, root: NodeId) {
		let Some(Head { caret, scroll, block }) = self.pending.take() else {
			return;
		};
		let mut rect = caret.rect(ui);
		if scroll {
			if rect.is_none()
				&& let Some(block) = block
			{
				ui.scroll_into_view(block, ScrollBlock::Nearest);
				rect = caret.rect(ui);
			}
			if let Some(r) = rect {
				input::scroll_rect_into_view_x(ui, caret.node(), root, r, SCROLL_MARGIN);
				rect = caret.rect(ui);
			}
			if let Some(r) = rect
				&& let Some(s) = input::scroller(ui, root)
			{
				input::scroll_rect_into_view(ui, s, r, SCROLL_MARGIN);
				rect = caret.rect(ui);
			}
			self.target.set(rect);
		}
		if let Some(r) = rect {
			let rect = Rect::from_origin_size(r.origin(), r.size().max(Size::new(1.0, 1.0)));
			ui.set_edit_caret(root, rect);
		}
	}
}

/// The editor over the view.
///
/// Not tied to an app type: every call that touches the [`Document`] takes
/// `&mut Document` and the host's [`NodeViews`] (as [`DocView`] does), so a
/// host stores the editor in a plain field.
pub struct Editor {
	/// The current state.
	state:       EditorState,
	/// The view drawing it.
	view:        DocView,
	/// The text's block spans (tree ↔ text).
	source:      Source,
	/// The text the source describes.
	text:        String,
	/// The key bindings.
	keymap:      Keymap,
	/// Which math delimiters input rules accept.
	math_input:  MathInput,
	/// Whether `Mod` is ⌘.
	mac:         bool,
	/// Whether the text may change.
	editable:    bool,
	/// Caret motion memory.
	motion:      Motion,
	/// The drag selecting, if any.
	drag:        Option<Drag>,
	/// The IME composition, if any.
	preedit:     Option<Preedit>,
	/// The id of the last composition.
	composition: u32,
	/// Registered completion triggers, in precedence order.
	triggers:    Vec<Trigger>,
	/// The active trigger.
	slash:       Slash,
	/// A math atom currently unpacked in place as `$$…$$` text for editing.
	open_math:   Option<OpenMath>,
	/// The selection head's post-layout work and last scroll target.
	head:        Rc<HeadLayout>,
	/// Events not yet taken.
	events:      Vec<EditorEvent>,
}

impl Editor {
	/// An editor of Markdown `src` in a new view appended to `parent`. The
	/// view's root becomes a multi-line edit context (the host focuses it
	/// and routes its input here); the caret starts at the document's start.
	pub fn mount(ui: &mut Document, parent: NodeId, src: &str, views: &mut dyn NodeViews) -> Self {
		let _span = tracing::debug_span!("md_editor_mount", bytes = src.len()).entered();
		let (doc, source) = Source::open(src);
		let mut view = DocView::mount(ui, parent);
		ui.set_edit_context(view.root(), Some(EditContext { multiline: true, read_only: false }));
		view.update(ui, &doc, views);
		let mac = cfg!(target_os = "macos");
		Self {
			state: EditorState::new(doc),
			view,
			source,
			text: src.to_owned(),
			keymap: Keymap::new(mac),
			math_input: MathInput::default(),
			mac,
			editable: true,
			motion: Motion::default(),
			drag: None,
			preedit: None,
			composition: 0,
			triggers: Vec::new(),
			slash: Slash::default(),
			open_math: None,
			head: Rc::default(),
			events: Vec::new(),
		}
	}

	/// Removes the view (telling `views` of every node view it drew).
	pub fn destroy(self, ui: &mut Document, views: &mut dyn NodeViews) {
		self.view.destroy(ui, views);
	}

	/// Replaces the completion triggers; earlier entries win ties.
	pub fn set_triggers(&mut self, triggers: Vec<Trigger>) {
		self.triggers = triggers
			.into_iter()
			.filter(|trigger| !trigger.text.is_empty())
			.collect();
		self.update_slash(&[], false);
	}

	/// Sets which math delimiters typed in the editor become formulas.
	/// Existing formulas edit regardless of these switches.
	pub fn set_math_input(&mut self, math: MathInput) {
		self.math_input = math;
	}

	/// The view's root element (`div.md`, the edit context).
	pub const fn root(&self) -> NodeId {
		self.view.root()
	}

	/// The view.
	pub const fn view(&self) -> &DocView {
		&self.view
	}

	/// The view, to redraw nodes whose host views changed
	/// ([`DocView::redraw`]).
	pub const fn view_mut(&mut self) -> &mut DocView {
		&mut self.view
	}

	/// The current state.
	pub const fn state(&self) -> &EditorState {
		&self.state
	}

	/// The text the editor's document is (what its edits applied to the
	/// host's text produce).
	pub fn text(&self) -> &str {
		&self.text
	}

	/// The commands' view of the layout, for running commands outside
	/// [`Self::run`].
	pub fn layout<'a>(&'a self, ui: &'a Document) -> ViewLayout<'a> {
		ViewLayout::new(&self.view, ui)
	}

	/// Whether the text may change.
	pub const fn editable(&self) -> bool {
		self.editable
	}

	/// Makes the text changeable or not: a read-only editor still moves
	/// its selection and copies; the edit context reports the flag.
	pub fn set_editable(&mut self, ui: &mut Document, editable: bool) {
		if self.editable == editable {
			return;
		}
		self.editable = editable;
		let ctx = EditContext { multiline: true, read_only: !editable };
		ui.set_edit_context(self.view.root(), Some(ctx));
		if !editable {
			self.preedit = None;
			self.update_slash(&[], false);
		}
	}

	/// The events since the last call, in order.
	pub fn take_events(&mut self) -> Vec<EditorEvent> {
		std::mem::take(&mut self.events)
	}

	/// Applies `tr`: the state and view update,
	/// the text follows (queued as [`EditorEvent::Changed`]); a
	/// transaction asking for input rules
	/// ([`Meta::apply_input_rules`](crate::edit::state::Meta)) runs them
	/// after.
	pub fn dispatch(
		&mut self,
		ui: &mut Document,
		tr: Transaction,
		views: &mut dyn NodeViews,
	) -> Output {
		let meta = tr.meta.apply_input_rules.clone();
		let kind = kind_of(&tr);
		let out = self.apply(ui, tr, kind, Motion::default(), views);
		self.follow_rules(ui, meta, views);
		out
	}

	/// Runs `cmd` with the view's layout and dispatches its transaction
	/// `None` when it does not apply.
	pub fn run(
		&mut self,
		ui: &mut Document,
		cmd: impl Fn(&mut Cx<'_>) -> bool,
		views: &mut dyn NodeViews,
	) -> Option<Output> {
		if !self.editable {
			return None;
		}
		self.view.flush(ui);
		let tr = commands::run(&self.state, cmd, Some(&ViewLayout::new(&self.view, ui)))?;
		Some(self.dispatch(ui, tr, views))
	}

	/// Whether `cmd` applies.
	pub fn can(&self, cmd: impl Fn(&mut Cx<'_>) -> bool) -> bool {
		self.editable && commands::can(&self.state, cmd)
	}

	/// Runs one of the old editor's chord ids ([`keymap::chord_action`]):
	/// its command, or the link card ([`EditorEvent::LinkCard`]). Whether
	/// the id is known and acted on.
	pub fn run_chord(&mut self, ui: &mut Document, id: &str, views: &mut dyn NodeViews) -> bool {
		match keymap::chord_action(id) {
			Some(ChordAction::Run(handler)) => self.run(ui, |cx| handler(cx), views).is_some(),
			Some(ChordAction::LinkCard) => {
				let href = match self.mark_attributes(MarkType::Link) {
					Some(MarkAttrs::Link { href, .. }) => Some(href.to_string()),
					_ => None,
				};
				self.events.push(EditorEvent::LinkCard { href });
				true
			},
			None => false,
		}
	}

	/// Whether a node or mark is active in the selection.
	pub fn is_active(&self, active: Active) -> bool {
		let s = &self.state;
		core::is_active(&s.doc, s.selection, s.stored_marks.as_ref(), active)
	}

	/// The attributes of the first mark of `kind` at the selection.
	pub fn mark_attributes(&self, kind: MarkType) -> Option<MarkAttrs> {
		let s = &self.state;
		core::get_mark_attributes(&s.doc, s.selection, s.stored_marks.as_ref(), kind)
	}

	/// The attributes of the innermost node of `kind` in the selection.
	pub fn node_attributes(&self, kind: NodeType) -> Option<Attrs> {
		core::get_node_attributes(&self.state.doc, self.state.selection, kind)
	}

	/// The text changed outside the editor (Source mode, undo/redo, another
	/// window, a reload): `edits` are ascending, non-overlapping ranges of
	/// the old text, each replaced by that many bytes of `new_src` (the new
	/// text). The touched blocks are re-read and swapped in with one step,
	/// so the selection maps; `selection` (offsets `(anchor, head)` in
	/// `new_src`, e.g. an undo's) replaces it. Reports no
	/// [`EditorEvent::Changed`] (the text is already the host's).
	pub fn read_text(
		&mut self,
		ui: &mut Document,
		edits: &[(Range<usize>, usize)],
		new_src: &str,
		selection: Option<(usize, usize)>,
		views: &mut dyn NodeViews,
	) {
		let _span = tracing::trace_span!("md_editor_read_text", edits = edits.len()).entered();
		if let Some(open) = self.open_math.take()
			&& let Some(clean) = open.clean
		{
			let sel = map_selection(&clean.doc, self.state.selection, &clean.backward);
			self.map_held(&clean.backward);
			self.state = EditorState::with_selection(clean.doc, sel);
		}
		let old = self.state.clone();
		self.text.clear();
		self.text.push_str(new_src);
		self.preedit = None;
		let mut tr = self.state.tr();
		if let Some((doc, source)) = self.source.read_edits(&mut tr, edits, new_src) {
			self.reopen(doc, source);
			tr = self.state.tr();
		}
		self.land(ui, &old, tr, selection, views);
	}

	/// [`Self::read_text`] for a whole text read ahead ([`Parsed`]): its
	/// tree and index are taken as parsed, and nothing is parsed here. The
	/// text replaces all the editor held (a file's first showing);
	/// `selection` is as there.
	pub fn read_parsed(
		&mut self,
		ui: &mut Document,
		parsed: Parsed,
		selection: Option<(usize, usize)>,
		views: &mut dyn NodeViews,
	) {
		let _span =
			tracing::trace_span!("md_editor_read_parsed", bytes = parsed.text.len()).entered();
		let old = self.state.clone();
		let Parsed { text, doc, source } = parsed;
		self.text = text;
		self.preedit = None;
		self.reopen(doc, source);
		let tr = self.state.tr();
		self.land(ui, &old, tr, selection, views);
	}

	/// Starts over on `doc` and the `source` index of its text.
	fn reopen(&mut self, doc: Node, source: Source) {
		self.source = source;
		self.state = EditorState::new(doc);
		// No mapping leads into the fresh tree.
		self.drag = None;
		self.open_math = None;
	}

	/// Closes any math formula currently unpacked as `$$…$$` text (re-rendering
	/// it when still closed, or restoring it cleanly when unedited). Called on
	/// blur and when switching to read-only.
	pub fn close_math(&mut self, ui: &mut Document, views: &mut dyn NodeViews) {
		if self.open_math.is_some() {
			self.close_open_math(ui, views, false);
		}
	}

	/// Applies `tr`, an outside change of the text (never history's;
	/// `selection`, offsets in the new text, replaces the mapped one), and
	/// brings the view, the caret and the listeners up to it. `old` is the
	/// state before the change.
	fn land(
		&mut self,
		ui: &mut Document,
		old: &EditorState,
		mut tr: Transaction,
		selection: Option<(usize, usize)>,
		views: &mut dyn NodeViews,
	) {
		tr.meta.add_to_history = Some(false);
		tr.meta.prevent_clear_document = true;
		if let Some((anchor, head)) = selection {
			let doc = tr.doc().clone();
			let (a, h) = (self.source.pos_of(&doc, anchor), self.source.pos_of(&doc, head));
			tr.set_selection(Selection::between(&doc, a, h, None));
		}
		let (state, trs) = self.state.apply_transaction(tr);
		if self.drag.is_some() && trs.iter().any(|t| t.doc_changed()) {
			self.map_held(&mapping_of(&trs));
		}
		self.state = state;
		self.motion = Motion::default();
		self.view.update(ui, &self.state.doc, views);
		self.sync_caret(ui, false);
		if self.state.selection != old.selection || !self.state.doc.ptr_eq(&old.doc) {
			self.events.push(EditorEvent::SelectionChanged);
		}
		self.update_slash(&trs, false);
	}

	/// Handles the edit context's text input ([`BeforeInput`]); whether it
	/// was handled (the host prevents the event then). A read-only editor
	/// swallows text and edits but still moves the selection and copies.
	/// [`BeforeInput::Select`] (offsets into the host's accessibility text
	/// window) is the host's to map: it calls [`Self::select_offsets`].
	pub fn before_input(
		&mut self,
		ui: &mut Document,
		input: &BeforeInput,
		views: &mut dyn NodeViews,
	) -> bool {
		match input {
			BeforeInput::Insert(text) => {
				if self.editable {
					self.insert(ui, text, views);
				}
				true
			},
			BeforeInput::Preedit { text, cursor } => {
				if self.editable {
					self.compose(ui, text, *cursor, views);
				}
				true
			},
			BeforeInput::Command(cmd) => self.command(ui, *cmd, views),
			BeforeInput::Paste(text) => {
				if self.editable {
					self.paste(ui, text, views);
				}
				true
			},
			BeforeInput::Select { .. } => false,
		}
	}

	/// Handles a key press before the text input system sees it
	/// (`prosemirror-view`'s `handleKeyDown`): Esc closes the slash trigger;
	/// plain Enter runs the input rules; then the keymap. Whether it was
	/// handled (the host prevents the key then, and no command follows).
	/// While a slash menu is open the host routes ↑ ↓ ⏎ Tab to its menu
	/// first.
	pub fn key_down(
		&mut self,
		ui: &mut Document,
		press: &KeyPress,
		views: &mut dyn NodeViews,
	) -> bool {
		if self.preedit.is_some() {
			return false;
		}
		let plain = plain(press.mods);
		if press.key == Key::Escape && plain && self.slash.active {
			self.update_slash(&[], true);
			return true;
		}
		if !self.editable {
			return false;
		}
		if matches!(press.key, Key::Backspace | Key::Delete)
			&& plain
			&& self.delete_picked_blocks(ui, views)
		{
			return true;
		}
		if press.key == Key::Enter
			&& plain
			&& let Some(run) = rules::handle_enter(&self.state, self.math_input)
		{
			self.apply_run(ui, run, views);
			return true;
		}
		self.view.flush(ui);
		let tr = self
			.keymap
			.handle(&self.state, press, Some(&ViewLayout::new(&self.view, ui)));
		let Some(tr) = tr else {
			return false;
		};
		let kind = match press.key {
			Key::Backspace | Key::Delete => EditKind::Delete,
			Key::Enter if plain => EditKind::Insert,
			_ => kind_of(&tr),
		};
		self.apply(ui, tr, kind, Motion::default(), views);
		true
	}

	/// A button press at viewport point (`x`, `y`) with the platform's
	/// click count; whether the editor took it.
	///
	/// Secondary: [`EditorEvent::ContextMenu`] (the caret moves there unless
	/// the press is in the selection). Primary: a task box toggles its
	/// to-do, ⌘-click (Ctrl elsewhere) on a link opens it, a press left of
	/// the column selects the block there (block selection: its innermost
	/// list item, else its top-level block); else one click places the
	/// caret (an atom is node-selected, ⇧ extends), two select a word,
	/// three the whole text of the textblock (a block without text is
	/// node-selected), and a drag follows ([`Self::pointer_move`]).
	#[allow(clippy::too_many_arguments, reason = "a pointer event's fields")]
	pub fn pointer_down(
		&mut self,
		ui: &mut Document,
		x: f32,
		y: f32,
		button: PointerButton,
		clicks: u32,
		mods: Modifiers,
		views: &mut dyn NodeViews,
	) -> bool {
		let root = self.view.root();
		let doc = self.state.doc.clone();
		match button {
			PointerButton::Primary => {},
			PointerButton::Secondary => {
				let Some(at) = self.view.pos_at_coords(ui, x, y) else {
					return false;
				};
				let sel = self.state.selection;
				if at.pos < sel.from() || at.pos > sel.to() {
					let near = Selection::near(&doc.resolve(at.pos), 1);
					self.select(ui, near, Motion::default(), true, views);
				}
				self
					.events
					.push(EditorEvent::ContextMenu { x, y, pos: at.pos });
				return true;
			},
			_ => return false,
		}
		self.drag = None;
		let hit = ui
			.hit_test(x, y)
			.filter(|&h| h == root || ui.ancestors(h).any(|a| a == root));
		if let Some(hit) = hit {
			let chain: Vec<NodeId> = std::iter::once(hit)
				.chain(ui.ancestors(hit))
				.take_while(|&n| n != root)
				.collect();
			if let Some(&cb) = chain.iter().find(|&&n| ui.has_class(n, "cb")) {
				if let Some(item) = self.view.node_from_dom(ui, cb)
					&& self.run(ui, list::toggle_task(item), views).is_some()
				{
					self.events.push(EditorEvent::ToggleTask(item));
				}
				return true;
			}
			// ⌘-click, or Ctrl-click on a PC: hosts report both as `primary`.
			if mods.primary
				&& let Some(&a) = chain.iter().find(|&&n| ui.node(n).tag() == Some(Tag::A))
				&& let Some(href) = self.link_href(ui, a)
			{
				self.events.push(EditorEvent::Open(href, mods.alt));
				return true;
			}
			if mods.primary
				&& let Some(target) = self.wikilink_at(ui, hit)
			{
				self.events.push(EditorEvent::Wiki(target, mods.alt));
				return true;
			}
		}
		ui.focus(root);
		let column = ui.rect_now(root).raw();
		let margin = x < column.x;
		let Some(at) = self
			.view
			.pos_at_coords(ui, if margin { column.x + 1.0 } else { x }, y)
		else {
			return false;
		};
		if margin {
			return self.pick_block_at(ui, at.pos, views);
		}
		let sel = match clicks {
			2 => input::word_selection(&doc, at.pos).or_else(|| input::clicked_leaf(&doc, at.inside)),
			n if n >= 3 => input::textblock_selection(&doc, at.inside),
			_ if mods.shift => {
				Some(Selection::between(&doc, self.state.selection.anchor(), at.pos, None))
			},
			_ => input::clicked_leaf(&doc, at.inside).or_else(|| Some(caret_near(&doc, at.pos))),
		};
		let Some(sel) = sel else {
			return true;
		};
		if clicks == 1
			&& !mods.shift
			&& self.editable
			&& let Selection::Node { from, .. } = sel
			&& self
				.state
				.doc
				.node_at(from)
				.is_some_and(|n| matches!(n.kind(), NodeType::InlineMath | NodeType::MathBlock))
		{
			let from_end = self.view.node_dom(from).is_none_or(|dom| {
				let r = ui.rect_now(dom).raw();
				x >= r.x + r.w * 0.5
			});
			let is_block = self
				.state
				.doc
				.node_at(from)
				.is_some_and(|n| n.kind() == NodeType::MathBlock);
			if self.open_math_node(ui, from, is_block || from_end, views) {
				return true;
			}
		}
		self.drag = match (clicks, sel) {
			(2, Selection::Text { anchor, head }) => {
				Some(Drag { anchor, word: Some((anchor.min(head), anchor.max(head))) })
			},
			(1, Selection::Text { anchor, .. }) => Some(Drag { anchor, word: None }),
			_ => None,
		};
		self.select(ui, sel, Motion::default(), true, views);
		true
	}

	/// Selects the word at viewport point (`x`, `y`) (an inline leaf there is
	/// node-selected); a point inside a range selection keeps it. A finger's
	/// long press does this before its context menu, as iOS selects on a
	/// hold.
	pub fn select_word_at(&mut self, ui: &mut Document, x: f32, y: f32, views: &mut dyn NodeViews) {
		let Some(at) = self.view.pos_at_coords(ui, x, y) else {
			return;
		};
		let sel = self.state.selection;
		if !sel.empty() && (sel.from()..=sel.to()).contains(&at.pos) {
			return;
		}
		let doc = self.state.doc.clone();
		let word =
			input::word_selection(&doc, at.pos).or_else(|| input::clicked_leaf(&doc, at.inside));
		if let Some(word) = word {
			self.select(ui, word, Motion::default(), true, views);
		}
	}

	/// The pointer moved to (`x`, `y`) with the primary button down: a drag
	/// extends the selection to the point (by words after a double click),
	/// scrolling the scroll container when the point is past its edge. The
	/// host sends the last point again every frame while [`Self::dragging`]
	/// for the autoscroll to continue. Whether a drag is on.
	pub fn pointer_move(
		&mut self,
		ui: &mut Document,
		x: f32,
		y: f32,
		views: &mut dyn NodeViews,
	) -> bool {
		let Some(drag) = self.drag else {
			return false;
		};
		let at = match input::scroller(ui, self.view.root()) {
			Some(s) => input::autoscroll(ui, s, x, y),
			None => Vec2::new(x, y),
		};
		let Some(at) = self.view.pos_at_coords(ui, at.x, at.y) else {
			return true;
		};
		let doc = self.state.doc.clone();
		let sel = match (drag.word, input::word_selection(&doc, at.pos)) {
			(Some((a0, a1)), Some(w)) if at.pos < a0 => {
				Selection::between(&doc, a1, w.from().min(a0), None)
			},
			(Some((a0, a1)), Some(w)) => Selection::between(&doc, a0, w.to().max(a1), None),
			_ => Selection::between(&doc, drag.anchor, at.pos, None),
		};
		self.select(ui, sel, Motion::default(), true, views);
		true
	}

	/// Moves the drag's anchor and word, and the IME composition's anchor,
	/// into the next tree. This applies to transient math views as well as
	/// changes to the source text.
	fn map_held(&mut self, mapping: &Mapping) {
		if let Some(drag) = &mut self.drag {
			drag.anchor = mapping.map(drag.anchor, 1);
			drag.word = drag
				.word
				.map(|(from, to)| (mapping.map(from, 1), mapping.map(to, 1)));
		}
		if let Some(preedit) = &mut self.preedit {
			preedit.pos = mapping.map(preedit.pos, 1);
		}
	}

	/// The primary button was released: the drag ends. Whether one was on.
	pub const fn pointer_up(&mut self) -> bool {
		self.drag.take().is_some()
	}

	/// Whether a drag is selecting.
	pub const fn dragging(&self) -> bool {
		self.drag.is_some()
	}

	/// The caret (viewport px, zero width, as tall as its line) of an empty
	/// text selection; `None` for other selections or when it is not laid
	/// out.
	pub fn caret_rect(&self, ui: &Document) -> Option<Rect> {
		let head = self.state.selection.cursor()?;
		self.view.coords_at_pos(ui, head, self.motion.assoc)
	}

	/// Appends the rects (viewport px) of a visible range selection (text,
	/// or everything) to `out`.
	pub fn selection_rects(&self, ui: &Document, out: &mut Vec<Rect>) {
		let sel = self.state.selection;
		if sel.visible() && !sel.empty() {
			self.view.selection_rects(ui, sel.from(), sel.to(), out);
		}
	}

	/// The gap cursor (a zero-height line between blocks, viewport px).
	pub fn gap_cursor_rect(&self, ui: &Document) -> Option<Rect> {
		match self.state.selection {
			Selection::Gap { pos } => self.view.coords_at_pos(ui, pos, 1),
			_ => None,
		}
	}

	/// The border box (viewport px) of the selected node.
	pub fn node_selection_rect(&self, ui: &Document) -> Option<Rect> {
		match self.state.selection {
			Selection::Node { from, .. } => Caret::Node(self.view.node_dom(from)?).rect(ui),
			_ => None,
		}
	}

	/// The screen rect of document position `pos` ([`DocView::coords_at_pos`]),
	/// to place menus (the slash menu at its range's start).
	pub fn coords_at_pos(&self, ui: &Document, pos: usize, side: i8) -> Option<Rect> {
		self.view.coords_at_pos(ui, pos, side)
	}

	/// The IME composition in progress: its text shows at
	/// [`Self::caret_rect`].
	pub const fn preedit(&self) -> Option<&Preedit> {
		self.preedit.as_ref()
	}

	/// The document's Markdown conventions (line endings, bullets, …), for
	/// writing clipboard flavors of any slice with [`source::write_slice`].
	pub const fn style(&self) -> &source::Style {
		self.source.style()
	}

	/// The offset in [`Self::text`] of document position `pos`
	/// ([`Source::offset_of`]): inside text, the byte that draws it; on
	/// hidden syntax, the nearest caret's.
	pub fn offset_of(&self, pos: usize) -> usize {
		if let Some(clean) = self.open_math.as_ref().and_then(|m| m.clean.as_ref()) {
			return self
				.source
				.offset_of(&clean.doc, clean.backward.map(pos, -1));
		}
		self.source.offset_of(&self.state.doc, pos)
	}

	/// The document position of offset `offset` in [`Self::text`]
	/// ([`Source::pos_of`]): the nearest caret position.
	pub fn pos_of(&self, offset: usize) -> usize {
		if let Some(clean) = self.open_math.as_ref().and_then(|m| m.clean.as_ref()) {
			return clean.forward.map(self.source.pos_of(&clean.doc, offset), 1);
		}
		self.source.pos_of(&self.state.doc, offset)
	}

	/// The selection as `(anchor, head)` offsets in [`Self::text`].
	pub fn selection_offsets(&self) -> (usize, usize) {
		let sel = self.state.selection;
		(self.offset_of(sel.anchor()), self.offset_of(sel.head()))
	}

	/// Selects from text offset `anchor` to `head` (the nearest caret
	/// positions), scrolling the head into view.
	pub fn select_offsets(
		&mut self,
		ui: &mut Document,
		anchor: usize,
		head: usize,
		views: &mut dyn NodeViews,
	) {
		let doc = self.state.doc.clone();
		let (a, h) = (self.pos_of(anchor), self.pos_of(head));
		self.select(ui, Selection::between(&doc, a, h, None), Motion::default(), false, views);
	}

	/// The selection head's rect (viewport px) after the last scroll into
	/// view, once: the host may bring it into view in containers outside
	/// its own scroll container.
	pub fn scroll_target(&mut self) -> Option<Rect> {
		self.head.target.take()
	}

	/// The selection as the rendered document reads (the plain text Copy
	/// puts on the clipboard): its text without Markdown syntax, list items
	/// under their drawn markers, a table's cells as tab-separated rows
	/// ([`source::write_slice_plain`]); `None` for an empty selection.
	pub fn copy_text(&self) -> Option<String> {
		let sel = self.state.selection;
		(!sel.empty()).then(|| source::write_slice_plain(&sel.content(&self.state.doc)))
	}

	/// The selection's Markdown, as Copy as Markdown copies it
	/// ([`source::write_slice`]); `None` for an empty selection.
	pub fn copy_markdown(&self) -> Option<String> {
		let sel = self.state.selection;
		(!sel.empty())
			.then(|| source::write_slice(&sel.content(&self.state.doc), self.source.style()))
	}

	// -----------------------------------------------------------------
	// Applying changes

	/// Applies `tr` (and what the state's hooks append): new state, text
	/// edits through the source, view update, scroll, events.
	fn apply(
		&mut self,
		ui: &mut Document,
		tr: Transaction,
		kind: EditKind,
		motion: Motion,
		views: &mut dyn NodeViews,
	) -> Output {
		let before = self.selection_offsets();
		let old = self.state.clone();
		let (state, trs) = self.state.apply_transaction(tr);
		let changed = trs.iter().any(|t| t.doc_changed());
		let edits = if changed {
			let mapping = mapping_of(&trs);
			self.map_held(&mapping);
			let (base_doc, write_mapping) =
				if let Some(clean) = self.open_math.as_mut().and_then(|m| m.clean.take()) {
					let mut total = clean.forward;
					total.append_mapping(&mapping);
					(clean.doc, total)
				} else {
					(old.doc.clone(), mapping.clone())
				};
			if let Some(open) = &mut self.open_math {
				open.from = mapping.map(open.from, 1);
				open.to = mapping.map(open.to, -1);
				if open.from >= open.to {
					self.open_math = None;
				}
			}
			let edits = self
				.source
				.write_tr(&base_doc, &state.doc, &write_mapping, &self.text);
			apply_edits(&mut self.text, &edits);
			edits
		} else {
			Vec::new()
		};
		let scroll = trs.iter().any(Transaction::scrolled_into_view);
		let break_group = trs
			.iter()
			.any(|t| t.meta.close_history || t.meta.from_input_rule);
		self.state = state;
		self.motion = motion;
		if changed {
			self.view.update(ui, &self.state.doc, views);
		}
		self.sync_caret(ui, scroll);
		let out = Output { edits, kind, break_group, before, after: self.selection_offsets() };
		if !out.edits.is_empty() {
			self.events.push(EditorEvent::Changed(out.clone()));
		}
		if changed || old.selection != self.state.selection {
			self.events.push(EditorEvent::SelectionChanged);
		}
		self.update_slash(&trs, false);
		self.settle_open_math(ui, views);
		out
	}

	/// Applies an input rule's run: the typed text (typing), then the
	/// conversion (its own group).
	fn apply_run(&mut self, ui: &mut Document, run: RuleRun, views: &mut dyn NodeViews) {
		if let Some(typed) = run.typed {
			self.apply(ui, typed, EditKind::Insert, Motion::default(), views);
		}
		let mut rule = run.rule;
		rule.scroll_into_view();
		self.apply(ui, rule, EditKind::Other, Motion::default(), views);
	}

	/// Runs the input rules over text a transaction inserted at a position.
	fn follow_rules(
		&mut self,
		ui: &mut Document,
		meta: Option<(usize, String)>,
		views: &mut dyn NodeViews,
	) {
		let Some((from, text)) = meta else {
			return;
		};
		let to = from + text.len();
		if to <= self.state.doc.content().size()
			&& let Some(run) = rules::handle_text_input(&self.state, from, to, &text, self.math_input)
		{
			self.apply_run(ui, run, views);
		}
	}

	/// Sets the selection (with the motion memory to keep), scrolling its
	/// head into view.
	fn select(
		&mut self,
		ui: &mut Document,
		sel: Selection,
		motion: Motion,
		pointer: bool,
		views: &mut dyn NodeViews,
	) {
		if sel == self.state.selection {
			self.motion = motion;
			self.sync_caret(ui, true);
			return;
		}
		let mut tr = self.state.tr();
		tr.set_selection(sel);
		tr.scroll_into_view();
		tr.meta.pointer = pointer;
		self.apply(ui, tr, EditKind::Other, motion, views);
	}

	// -----------------------------------------------------------------
	// Input

	/// Typed (or AT-inserted) text.
	fn insert(&mut self, ui: &mut Document, text: &str, views: &mut dyn NodeViews) {
		if self.preedit.is_some() {
			self.commit(ui, text, views);
			return;
		}
		if let Some(tr) = keymap::wrap_selection(&self.state, text) {
			self.apply(ui, tr, EditKind::Other, Motion::default(), views);
			return;
		}
		self.fill_gap(ui, views);
		let sel = self.state.selection;
		if let Some(run) =
			rules::handle_text_input(&self.state, sel.from(), sel.to(), text, self.math_input)
		{
			self.apply_run(ui, run, views);
			return;
		}
		let mut tr = self.state.tr();
		tr.insert_text(text, None);
		tr.scroll_into_view();
		self.apply(ui, tr, EditKind::Insert, Motion::default(), views);
	}

	/// Typing at a gap cursor first puts the block text goes in there (a
	/// paragraph) and the caret in it (`prosemirror-gapcursor`'s
	/// `beforeinput`).
	fn fill_gap(&mut self, ui: &mut Document, views: &mut dyn NodeViews) {
		let Selection::Gap { pos } = self.state.selection else {
			return;
		};
		let r = self.state.doc.resolve(pos);
		let Some(block) = core::default_block_at(r.parent().content_match_at(r.index(r.depth())))
			.and_then(|kind| kind.create_and_fill(None, Fragment::empty(), MarkSet::none()))
		else {
			return;
		};
		let mut tr = self.state.tr();
		if let Err(e) = tr.insert(pos, Fragment::from_node(block)) {
			tracing::warn!("no block fits the gap cursor: {e}");
			return;
		}
		tr.set_selection(Selection::cursor_at(pos + 1));
		self.apply(ui, tr, EditKind::Insert, Motion::default(), views);
	}

	/// An IME composition update: it starts (deleting a range selection),
	/// changes, or (empty) is canceled.
	fn compose(
		&mut self,
		ui: &mut Document,
		text: &str,
		cursor: Option<(usize, usize)>,
		views: &mut dyn NodeViews,
	) {
		if text.is_empty() {
			if self.preedit.take().is_some() {
				self.update_slash(&[], false);
			}
			return;
		}
		if self.preedit.is_none() {
			self.composition += 1;
			self.fill_gap(ui, views);
			if !self.state.selection.empty() {
				let mut tr = self.state.tr();
				tr.delete_selection();
				tr.meta.composition = Some(self.composition);
				self.apply(ui, tr, EditKind::Delete, Motion::default(), views);
			}
		}
		let pos = self.state.selection.head();
		self.preedit = Some(Preedit { text: text.to_owned(), cursor, pos });
		self.update_slash(&[], false);
	}

	/// The composition's committed text goes in, then the input rules run.
	fn commit(&mut self, ui: &mut Document, text: &str, views: &mut dyn NodeViews) {
		self.preedit = None;
		if !text.is_empty() {
			let mut tr = self.state.tr();
			tr.insert_text(text, None);
			tr.meta.composition = Some(self.composition);
			tr.scroll_into_view();
			self.apply(ui, tr, EditKind::Insert, Motion::default(), views);
		}
		if let Some(run) = rules::handle_composition_end(&self.state, self.math_input) {
			self.apply_run(ui, run, views);
		}
	}

	/// Pasted text: Markdown parsed into a slice (inside code, plain text).
	fn paste(&mut self, ui: &mut Document, text: &str, views: &mut dyn NodeViews) {
		self.fill_gap(ui, views);
		let mut tr = self.state.tr();
		let sel = self.state.selection;
		if sel.rfrom(&self.state.doc).parent().kind().is_code() {
			tr.insert_text(&text.replace("\r\n", "\n"), None);
		} else {
			let parsed = source::parse(text);
			let content = keep_edge_spaces(parsed.doc.content(), text);
			let slice = Slice::max_open(content, true);
			match single_node(&slice) {
				Some(node) => {
					tr.replace_selection_with(node, false);
				},
				None => {
					tr.replace_selection(&slice);
				},
			}
		}
		tr.scroll_into_view();
		tr.meta.ui_event = Some(UiEvent::Paste);
		self.apply(ui, tr, EditKind::Paste, Motion::default(), views);
	}

	/// Copy (and Cut): the selection's text ([`Self::copy_text`]) goes to
	/// the clipboard, with its Markdown and that Markdown's HTML.
	fn copy(&mut self, ui: &mut Document, cut: bool, views: &mut dyn NodeViews) -> bool {
		let sel = self.state.selection;
		if sel.empty() {
			return false;
		}
		let slice = sel.content(&self.state.doc);
		let markdown = source::write_slice(&slice, self.source.style());
		let html = crate::html::render(&markdown);
		ui.copy_markdown(source::write_slice_plain(&slice), html, markdown);
		if cut && self.editable {
			let mut tr = self.state.tr();
			tr.delete_selection();
			tr.scroll_into_view();
			tr.meta.ui_event = Some(UiEvent::Cut);
			self.apply(ui, tr, EditKind::Other, Motion::default(), views);
		}
		true
	}

	/// An editing command: the keymap by key name, else the native motion
	/// or deletion.
	fn command(&mut self, ui: &mut Document, cmd: EditCommand, views: &mut dyn NodeViews) -> bool {
		use EditCommand as C;
		match cmd {
			C::Copy => return self.copy(ui, false, views),
			C::Cut => return self.copy(ui, true, views),
			C::Undo | C::Redo | C::Paste | C::Yank => return false,
			C::ScrollToStart | C::ScrollToEnd => {
				if let Some(s) = input::scroller(ui, self.view.root()) {
					let top = if cmd == C::ScrollToStart {
						0.0
					} else {
						ui.max_scroll(s)[1]
					};
					let left = ui.node(s).scroll[0];
					ui.scroll_to(s, left, top, ScrollBehavior::Auto);
				}
				return true;
			},
			_ => {},
		}
		let edits = matches!(
			cmd,
			C::DeleteBackward
				| C::DeleteForward
				| C::DeleteWordBackward
				| C::DeleteWordForward
				| C::DeleteToLineStart
				| C::DeleteToLineEnd
				| C::InsertNewline
				| C::InsertTab
		);
		if edits && !self.editable {
			return true;
		}
		if matches!(cmd, C::DeleteBackward | C::DeleteForward) && self.delete_picked_blocks(ui, views)
		{
			return true;
		}
		if cmd == C::InsertNewline
			&& let Some(run) = rules::handle_enter(&self.state, self.math_input)
		{
			self.apply_run(ui, run, views);
			return true;
		}
		if self.editable
			&& let Some(name) = keymap::edit_command_key(cmd, self.mac)
		{
			self.view.flush(ui);
			let tr =
				self
					.keymap
					.handle_name(&self.state, name, Some(&ViewLayout::new(&self.view, ui)));
			if let Some(tr) = tr {
				let kind = match cmd {
					C::DeleteBackward
					| C::DeleteForward
					| C::DeleteWordBackward
					| C::DeleteWordForward
					| C::DeleteToLineStart
					| C::DeleteToLineEnd => EditKind::Delete,
					C::InsertNewline => EditKind::Insert,
					_ => kind_of(&tr),
				};
				self.apply(ui, tr, kind, Motion::default(), views);
				return true;
			}
		}
		match cmd {
			C::MoveLeft { extend } => self.move_h(ui, -1, Unit::Char, extend, views),
			C::MoveRight { extend } => self.move_h(ui, 1, Unit::Char, extend, views),
			C::MoveWordLeft { extend } => self.move_h(ui, -1, Unit::Word, extend, views),
			C::MoveWordRight { extend } => self.move_h(ui, 1, Unit::Word, extend, views),
			C::MoveLineStart { extend } | C::MoveParagraphBackward { extend } => {
				self.move_line(ui, -1, extend, views);
			},
			C::MoveLineEnd { extend } | C::MoveParagraphForward { extend } => {
				self.move_line(ui, 1, extend, views);
			},
			C::MoveUp { extend } => self.move_v(ui, -1, extend, views),
			C::MoveDown { extend } => self.move_v(ui, 1, extend, views),
			C::MoveDocStart { extend } => self.move_doc(ui, -1, extend, views),
			C::MoveDocEnd { extend } => self.move_doc(ui, 1, extend, views),
			C::PageUp { extend } => self.move_page(ui, -1, extend, views),
			C::PageDown { extend } => self.move_page(ui, 1, extend, views),
			C::DeleteBackward => self.delete(ui, -1, Unit::Char, views),
			C::DeleteForward => self.delete(ui, 1, Unit::Char, views),
			C::DeleteWordBackward => self.delete(ui, -1, Unit::Word, views),
			C::DeleteWordForward => self.delete(ui, 1, Unit::Word, views),
			C::DeleteToLineStart => self.delete(ui, -1, Unit::Line, views),
			C::DeleteToLineEnd => self.delete(ui, 1, Unit::Line, views),
			C::SelectAll => {
				let all = Selection::all(&self.state.doc);
				self.select(ui, all, Motion::default(), false, views);
			},
			C::Cancel => return self.cancel(ui, views),
			C::InsertTab => return false,
			_ => {},
		}
		true
	}

	/// Esc: closes the slash trigger, else selects the block around the
	/// selection (the old editor's layers; the host closes its own menus
	/// first). Not handled when a block is already selected.
	fn cancel(&mut self, ui: &mut Document, views: &mut dyn NodeViews) -> bool {
		if self.slash.active {
			self.update_slash(&[], true);
			return true;
		}
		if self.open_math.is_some() {
			self.close_open_math(ui, views, true);
			return true;
		}
		let sel = self.state.selection;
		if sel
			.selected_node(&self.state.doc)
			.is_some_and(|n| n.is_block())
		{
			return false;
		}
		let tr = commands::run(&self.state, blocks::select_block, None);
		match tr {
			Some(tr) => {
				self.apply(ui, tr, EditKind::Other, Motion::default(), views);
				true
			},
			None => false,
		}
	}

	/// A press left of the column: the block around position `pos` is
	/// node-selected (block selection).
	fn pick_block_at(&mut self, ui: &mut Document, pos: usize, views: &mut dyn NodeViews) -> bool {
		let doc = self.state.doc.clone();
		let mut tr = self.state.tr();
		tr.set_selection(caret_near(&doc, pos));
		if !blocks::select_block(&mut Cx { tr: &mut tr, dry: false, layout: None }) {
			return false;
		}
		tr.meta.pointer = true;
		self.apply(ui, tr, EditKind::Other, Motion::default(), views);
		true
	}

	/// ⌫ / ⌦ on a block selection (a selected block, or a text selection
	/// over whole sibling blocks, more than one) deletes the blocks
	/// ([`blocks::delete_blocks`]); whether it did.
	fn delete_picked_blocks(&mut self, ui: &mut Document, views: &mut dyn NodeViews) -> bool {
		let doc = &self.state.doc;
		let sel = self.state.selection;
		let picked = blocks::block_selection(doc, sel)
			.is_some_and(|r| sel.is_node() || r.end_index - r.start_index > 1);
		if !picked {
			return false;
		}
		let Some(tr) = commands::run(&self.state, blocks::delete_blocks, None) else {
			return false;
		};
		self.apply(ui, tr, EditKind::Delete, Motion::default(), views);
		true
	}

	/// The target of the `[[wikilink]]` drawn at or around element `node`
	/// (its `span.wikilink` or a bracket's `span.wl-br`), if any.
	pub fn wikilink_at(&self, ui: &Document, node: NodeId) -> Option<String> {
		let root = self.view.root();
		let span = std::iter::once(node)
			.chain(ui.ancestors(node))
			.take_while(|&n| n != root)
			.find(|&n| ui.has_class(n, "wikilink") || ui.has_class(n, "wl-br"))?;
		let start = self.view.pos_from_dom(ui, span, 0, 1)?;
		let doc = &self.state.doc;
		// One in, so the position is inside the text node holding the piece
		// (every piece is at least two bytes).
		let rp = doc.resolve((start + 1).min(doc.content().size()));
		let text = rp.parent().maybe_child(rp.index(rp.depth()))?;
		if !text.is_text() {
			return None;
		}
		let at = rp.text_offset().checked_sub(1)?;
		let s = text.text_str();
		source::wikilinks(s)
			.into_iter()
			.find(|link| link.range.contains(&at))
			.map(|link| s[link.target].to_owned())
	}

	/// The target of the link drawn by element `a`.
	fn link_href(&self, ui: &Document, a: NodeId) -> Option<String> {
		let pos = self.view.pos_from_dom(ui, a, 0, 1)?;
		let node = self.state.doc.resolve(pos).node_after()?;
		match &node.marks().get(MarkType::Link)?.attrs {
			MarkAttrs::Link { href, .. } => Some(href.to_string()),
			MarkAttrs::None => None,
		}
	}

	// -----------------------------------------------------------------
	// Native motion and deletion

	/// ← / → by grapheme or word.
	fn move_h(
		&mut self,
		ui: &mut Document,
		dir: i8,
		unit: Unit,
		extend: bool,
		views: &mut dyn NodeViews,
	) {
		let sel =
			input::horizontal(&self.view, &self.state.doc, self.state.selection, dir, unit, extend);
		if let Some(sel) = sel {
			if !extend
				&& unit == Unit::Char
				&& self.editable
				&& let Selection::Node { from, .. } = sel
				&& self
					.state
					.doc
					.node_at(from)
					.is_some_and(|n| matches!(n.kind(), NodeType::InlineMath | NodeType::MathBlock))
				&& self.open_math_node(ui, from, dir < 0, views)
			{
				return;
			}
			self.select(ui, sel, Motion::default(), false, views);
		}
	}

	/// ⌘← / ⌘→: the visual line's edge.
	fn move_line(&mut self, ui: &mut Document, dir: i8, extend: bool, views: &mut dyn NodeViews) {
		let doc = self.state.doc.clone();
		let sel = self.state.selection;
		let head = if extend {
			sel.head()
		} else if dir < 0 {
			sel.from()
		} else {
			sel.to()
		};
		let Some((pos, assoc)) = input::line_edge(&self.view, ui, &doc, head, self.motion.assoc, dir)
		else {
			return;
		};
		let next = if extend {
			Selection::between(&doc, sel.anchor(), pos, None)
		} else {
			Selection::cursor_at(pos)
		};
		self.select(ui, next, Motion { goal: None, assoc }, false, views);
	}

	/// ↑ / ↓ with the goal column.
	fn move_v(&mut self, ui: &mut Document, dir: i8, extend: bool, views: &mut dyn NodeViews) {
		let doc = self.state.doc.clone();
		let m = self.motion;
		let v = input::vertical(
			&self.view,
			ui,
			&doc,
			self.state.selection,
			(dir, extend),
			(m.assoc, m.goal),
		);
		if let Some(v) = v {
			if !extend
				&& self.editable
				&& let Selection::Node { from, .. } = v.selection
				&& self
					.state
					.doc
					.node_at(from)
					.is_some_and(|n| n.kind() == NodeType::MathBlock)
				&& self.open_math_node(ui, from, dir < 0, views)
			{
				return;
			}
			self.select(ui, v.selection, Motion { goal: v.goal, assoc: 1 }, false, views);
		}
	}

	// -----------------------------------------------------------------
	// In-place math editing

	/// Unpacks the `InlineMath` or `MathBlock` at `pos` into editable `$$…$$`
	/// text in place with the caret inside (`from_end`: at the end of the TeX
	/// body, else at its start). Does not touch `self.text` or `self.source`
	/// until the user edits.
	fn open_math_node(
		&mut self,
		ui: &mut Document,
		pos: usize,
		from_end: bool,
		views: &mut dyn NodeViews,
	) -> bool {
		if !self.editable {
			return false;
		}
		let Some(node) = self.state.doc.node_at(pos) else {
			return false;
		};
		let mark = MarkSet::one(Mark::new(MarkType::Math));
		let (frag, block, caret) = match (node.kind(), node.attrs()) {
			(NodeType::InlineMath, Attrs::Tex(tex)) => {
				let raw = format!("$${tex}$$");
				let caret = if from_end {
					pos + 2 + tex.len()
				} else {
					pos + 2
				};
				(Fragment::from_node(Node::text_node(raw.as_str(), mark)), false, caret)
			},
			(NodeType::MathBlock, Attrs::Tex(tex)) => {
				let fence = || {
					NodeType::Paragraph.create(
						None,
						Fragment::from_node(Node::text_node("$$", mark.clone())),
						MarkSet::none(),
					)
				};
				let mut paras = vec![fence()];
				for line in tex.split('\n') {
					let content = if line.is_empty() {
						Fragment::empty()
					} else {
						Fragment::from_node(Node::text_node(line, mark.clone()))
					};
					paras.push(NodeType::Paragraph.create(None, content, MarkSet::none()));
				}
				paras.push(fence());
				let frag = Fragment::from_vec(paras);
				let size = frag.size();
				// Opening fence paragraph is 4 (`<p>$$</p>`), first body content
				// starts at +5; closing fence paragraph is 4, last body content
				// ends at size - 5.
				let caret = if from_end { pos + size - 5 } else { pos + 5 };
				(frag, true, caret)
			},
			_ => return false,
		};
		let frag_size = frag.size();
		let old_doc = self.state.doc.clone();
		let mut tr = self.state.tr();
		if tr.replace_with(pos, pos + 1, frag).is_err() {
			return false;
		}
		tr.set_selection(Selection::cursor_at(caret));
		tr.scroll_into_view();
		let (next_state, trs) = self.state.apply_transaction(tr);
		let forward = mapping_of(&trs);
		let backward = forward.invert();
		self.map_held(&forward);
		self.open_math = Some(OpenMath {
			from: pos,
			to: pos + frag_size,
			block,
			clean: Some(CleanMath { doc: old_doc, atom_pos: pos, forward, backward }),
		});
		self.state = next_state;
		self.motion = Motion::default();
		self.view.update(ui, &self.state.doc, views);
		self.sync_caret(ui, true);
		self.events.push(EditorEvent::SelectionChanged);
		self.update_slash(&trs, false);
		true
	}

	/// Closes `self.open_math` once the selection leaves its range.
	fn settle_open_math(&mut self, ui: &mut Document, views: &mut dyn NodeViews) {
		let Some(open) = &self.open_math else {
			return;
		};
		let sel = self.state.selection;
		let inside = if open.block {
			sel.is_text() && sel.from() > open.from && sel.to() <= open.to.saturating_sub(1)
		} else {
			sel.is_text()
				&& if sel.empty() {
					sel.head() > open.from && sel.head() < open.to
				} else {
					sel.from() >= open.from && sel.to() <= open.to
				}
		};
		if !inside {
			self.close_open_math(ui, views, false);
		}
	}

	/// Folds `self.open_math` back into a rendered math atom (or restores the
	/// untouched document when unedited, or strips `MarkType::Math` if the `$$`
	/// delimiters were broken).
	fn close_open_math(&mut self, ui: &mut Document, views: &mut dyn NodeViews, exit_after: bool) {
		let Some(open) = self.open_math.take() else {
			return;
		};
		let sel = self.state.selection;
		if let Some(clean) = open.clean {
			let mapped = if exit_after {
				if open.block {
					Selection::near(&clean.doc.resolve(clean.atom_pos + 1), 1)
				} else {
					Selection::cursor_at(clean.atom_pos + 1)
				}
			} else if !open.block && sel.empty() && sel.head() == open.from {
				Selection::cursor_at(clean.atom_pos)
			} else if !open.block && sel.empty() && sel.head() == open.to {
				Selection::cursor_at(clean.atom_pos + 1)
			} else {
				map_selection(&clean.doc, sel, &clean.backward)
			};
			self.map_held(&clean.backward);
			self.state = EditorState::with_selection(clean.doc, mapped);
			self.view.update(ui, &self.state.doc, views);
			self.sync_caret(ui, false);
			self.events.push(EditorEvent::SelectionChanged);
			return;
		}
		let doc_size = self.state.doc.content().size();
		let from = open.from.min(doc_size);
		let to = open.to.min(doc_size);
		if from >= to {
			return;
		}
		let mut tr = self.state.tr();
		let folded = if !open.block {
			let rf = self.state.doc.resolve(from);
			let rt = self.state.doc.resolve(to);
			let raw = (rf.same_parent(&rt) && rf.parent().inline_content())
				.then(|| self.state.doc.text_between(from, to, None, None));
			let valid = raw.as_deref().and_then(|s| {
				Math::Double
					.span(s, 0)
					.filter(|span| span.end == s.len())
					.map(|span| s[span.body].trim().to_owned())
			});
			if let Some(tex) = valid {
				let node = NodeType::InlineMath.create(
					Some(Attrs::Tex(Arc::from(tex))),
					Fragment::empty(),
					MarkSet::none(),
				);
				if tr.replace_with(from, to, Fragment::from_node(node)).is_ok() {
					let next_sel = if exit_after || (sel.empty() && sel.head() == to) {
						Selection::cursor_at(from + 1)
					} else if sel.empty() && sel.head() == from {
						Selection::cursor_at(from)
					} else {
						map_selection(tr.doc(), sel, tr.mapping())
					};
					tr.set_selection(next_sel);
					true
				} else {
					false
				}
			} else {
				false
			}
		} else if let Some(tex) = math_block_tex(&self.state.doc, from, to) {
			let node = NodeType::MathBlock.create(
				Some(Attrs::Tex(Arc::from(tex))),
				Fragment::empty(),
				MarkSet::none(),
			);
			if tr.replace_with(from, to, Fragment::from_node(node)).is_ok() {
				let next_sel = if exit_after {
					Selection::near(&tr.doc().resolve(from + 1), 1)
				} else {
					map_selection(tr.doc(), sel, tr.mapping())
				};
				tr.set_selection(next_sel);
				true
			} else {
				false
			}
		} else {
			false
		};
		if !folded {
			let _ = tr.remove_mark(from, to, MarkRemoval::Type(MarkType::Math));
			tr.set_selection(sel);
		}
		if !tr.steps().is_empty() {
			self.apply(ui, tr, EditKind::Other, self.motion, views);
		}
	}

	/// ⌘↑ / ⌘↓: the document's start or end.
	fn move_doc(&mut self, ui: &mut Document, dir: i8, extend: bool, views: &mut dyn NodeViews) {
		let doc = self.state.doc.clone();
		let target = if dir < 0 {
			Selection::at_start(&doc)
		} else {
			Selection::at_end(&doc)
		};
		let next = if extend {
			Selection::between(&doc, self.state.selection.anchor(), target.head(), None)
		} else {
			target
		};
		self.select(ui, next, Motion::default(), false, views);
	}

	/// Page up / down.
	fn move_page(&mut self, ui: &mut Document, dir: i8, extend: bool, views: &mut dyn NodeViews) {
		let doc = self.state.doc.clone();
		let sel = self.state.selection;
		let s = input::scroller(ui, self.view.root());
		let m = self.motion;
		let Some((pos, goal)) =
			input::page(&self.view, ui, &doc, s, (sel.head(), m.assoc), (dir, m.goal))
		else {
			return;
		};
		let anchor = if extend { sel.anchor() } else { pos };
		let next = Selection::between(&doc, anchor, pos, Some(dir));
		self.select(ui, next, Motion { goal, assoc: 1 }, false, views);
	}

	/// A deletion no keymap command handled: the browser's own (a
	/// grapheme, a word, to the visual line's edge, an inline leaf).
	fn delete(&mut self, ui: &mut Document, dir: i8, unit: Unit, views: &mut dyn NodeViews) {
		let sel = self.state.selection;
		if !sel.is_text() {
			return;
		}
		let doc = self.state.doc.clone();
		let range = if sel.empty() {
			input::delete_range(&self.view, ui, &doc, (sel.head(), self.motion.assoc), dir, unit)
		} else {
			Some((sel.from(), sel.to()))
		};
		let Some((from, to)) = range else {
			return;
		};
		let mut tr = self.state.tr();
		if let Err(e) = tr.delete(from, to) {
			tracing::warn!("deleting {from}..{to} failed: {e}");
			return;
		}
		tr.scroll_into_view();
		self.apply(ui, tr, EditKind::Delete, Motion::default(), views);
	}

	// -----------------------------------------------------------------
	// Geometry

	/// Scroll and report the selection head to the IME against the layout
	/// containing the edit. Selection-only moves can use the current frame.
	fn sync_caret(&self, ui: &mut Document, scroll: bool) {
		let sel = self.state.selection;
		let caret = match sel {
			Selection::Node { from, .. } => {
				let Some(node) = self.view.node_dom(from) else {
					self.head.pending.set(None);
					return;
				};
				Caret::Node(node)
			},
			_ => self.view.caret(ui, sel.head(), self.motion.assoc),
		};
		let root = self.view.root();
		let block = if scroll {
			input::reveal_target(&self.view, ui, &self.state.doc, sel.head())
		} else {
			None
		};
		let head = Head { caret, scroll, block };
		if self.head.pending.replace(Some(head)).is_some() {
			return;
		}
		if ui.needs_flush() {
			let head = Rc::clone(&self.head);
			ui.after_layout(root, move |ui| head.publish(ui, root));
		} else {
			self.head.publish(ui, root);
		}
	}

	// -----------------------------------------------------------------
	// Slash trigger

	/// Updates the slash trigger after `trs` (`exit`: true on Esc) and queues
	/// what changed.
	fn update_slash(&mut self, trs: &[Transaction], exit: bool) {
		let prev = self.slash.clone();
		let mut next = prev.clone();
		if exit {
			next.dismissed = if prev.active {
				Some(prev.range.clone())
			} else {
				prev.dismissed.clone()
			};
			next.active = false;
		} else {
			let composing = self.preedit.is_some();
			next.composing = composing;
			if let Some(d) = &next.dismissed
				&& trs.iter().any(|t| t.doc_changed())
			{
				let mapping = mapping_of(trs);
				next.dismissed = Some(mapping.map(d.start, 1)..mapping.map(d.end, 1));
			}
			let sel = self.state.selection;
			next.active = false;
			if self.editable && (sel.empty() || composing) {
				match find_trigger(&self.state.doc, sel.from(), &self.triggers) {
					Some((id, range, query)) => {
						if let Some(d) = &next.dismissed
							&& (range.start != d.start || inserted_whitespace(trs))
						{
							next.dismissed = None;
						}
						if next.dismissed.is_none() {
							next.active = true;
							next.id = id;
							next.range = range;
							next.query = query;
						}
					},
					None => next.dismissed = None,
				}
			}
		}
		if !next.active {
			next.doc = None;
			next.range = 0..0;
			next.query.clear();
		}
		if prev.active && (!next.active || prev.id != next.id) {
			self
				.events
				.push(EditorEvent::TriggerExit { id: prev.id.clone() });
		}
		if next.active
			&& (!prev.active
				|| prev.id != next.id
				|| prev.range != next.range
				|| prev.query != next.query
				|| prev
					.doc
					.as_ref()
					.is_none_or(|doc| !doc.ptr_eq(&self.state.doc)))
		{
			next.revision = next.revision.wrapping_add(1);
			next.doc = Some(self.state.doc.clone());
			self.events.push(EditorEvent::Trigger {
				id:    next.id.clone(),
				range: TriggerRange { editor: self.root(), revision: next.revision },
				query: next.query.clone(),
			});
		}
		self.slash = next;
	}
}

/// Maps `sel` through `mapping` onto `doc`.
fn map_selection(doc: &Node, sel: Selection, mapping: &Mapping) -> Selection {
	let max = doc.content().size();
	match sel {
		Selection::Node { from, .. } => {
			let at = mapping.map(from, 1).min(max);
			Selection::near(&doc.resolve(at), 1)
		},
		Selection::Gap { pos } => {
			let at = mapping.map(pos, 1).min(max);
			Selection::near(&doc.resolve(at), 1)
		},
		Selection::All { .. } => Selection::all(doc),
		Selection::Text { anchor, head } => {
			let a = mapping.map(anchor, 1).min(max);
			let h = mapping.map(head, 1).min(max);
			Selection::between(doc, a, h, None)
		},
	}
}

/// Extracts the joined TeX body if `from..to` in `doc` is a run of sibling
/// paragraphs framed by opening and closing `$$` fence paragraphs.
fn math_block_tex(doc: &Node, from: usize, to: usize) -> Option<String> {
	let rf = doc.resolve(from);
	let rt = doc.resolve(to);
	if !rf.same_parent(&rt) || rf.parent().inline_content() {
		return None;
	}
	let parent = rf.parent();
	let start = rf.index(rf.depth());
	let end = rt.index(rt.depth());
	if end < start + 3 {
		return None;
	}
	let is_fence = |n: &Node| {
		n.kind() == NodeType::Paragraph && n.content().iter().all(Node::is_text) && {
			let t = n.text_content();
			let rest = t.trim_start_matches(' ');
			t.len() - rest.len() <= 3 && rest == "$$"
		}
	};
	if !is_fence(parent.child(start)) || !is_fence(parent.child(end - 1)) {
		return None;
	}
	let mut lines = Vec::with_capacity(end - start - 2);
	for i in start + 1..end - 1 {
		let child = parent.child(i);
		if child.kind() != NodeType::Paragraph || !child.content().iter().all(Node::is_text) {
			return None;
		}
		lines.push(child.text_content());
	}
	let tex = lines.join("\n");
	(!tex.trim().is_empty()).then_some(tex)
}

/// The positions of the document before `trs` into the one after them.
fn mapping_of(trs: &[Transaction]) -> Mapping {
	let mut mapping = Mapping::new();
	for t in trs {
		mapping.append_mapping(t.mapping());
	}
	mapping
}

/// Applies ascending, non-overlapping `edits` (old coordinates) to `text`.
fn apply_edits(text: &mut String, edits: &[TextEdit]) {
	if let [] | [_] = edits {
		for e in edits {
			text.replace_range(e.range.clone(), &e.text);
		}
		return;
	}
	// One pass: a replace-all's edits would each move the text after them.
	let grown: usize = edits.iter().map(|e| e.text.len()).sum();
	let mut out = String::with_capacity(text.len() + grown);
	let mut at = 0;
	for e in edits {
		out.push_str(&text[at..e.range.start]);
		out.push_str(&e.text);
		at = e.range.end;
	}
	out.push_str(&text[at..]);
	*text = out;
}

/// How a dispatched transaction was made, from its metadata.
const fn kind_of(tr: &Transaction) -> EditKind {
	match tr.meta.ui_event {
		Some(UiEvent::Paste | UiEvent::Drop) => EditKind::Paste,
		_ => EditKind::Other,
	}
}

/// Whether no modifier is held.
const fn plain(m: Modifiers) -> bool {
	!(m.shift || m.secondary || m.alt || m.primary)
}

/// The selection a click at `pos` makes: a caret in inline content, a gap
/// cursor where one may be, else the nearest selection.
fn caret_near(doc: &Node, pos: usize) -> Selection {
	let r = doc.resolve(pos);
	if r.parent().inline_content() {
		Selection::cursor_at(pos)
	} else if gap_cursor_valid(&r) {
		Selection::gap(pos)
	} else {
		Selection::near(&r, 1)
	}
}

/// Pasted Markdown that is one paragraph, with the spaces and tabs around
/// `text` the parse dropped put back as text, so inline content pasted
/// into a line keeps its spacing from the neighbors (as a plain-text
/// paste would). Other content is returned as parsed.
fn keep_edge_spaces(content: &Fragment, text: &str) -> Fragment {
	let para = match content.first_child() {
		Some(p) if content.child_count() == 1 && p.kind() == NodeType::Paragraph => p,
		_ => return content.clone(),
	};
	let blank = |c: char| c == ' ' || c == '\t';
	let body = text.trim_end_matches(['\r', '\n']);
	let lead = &body[..body.len() - body.trim_start_matches(blank).len()];
	let trail = &body[body.trim_end_matches(blank).len()..];
	if body.trim_matches(blank).is_empty() {
		return content.clone();
	}
	let have = para.text_content();
	let have_lead = have.len() - have.trim_start_matches(blank).len();
	let have_trail = have.len() - have.trim_end_matches(blank).len();
	let (add_lead, add_trail) =
		(&lead[have_lead.min(lead.len())..], &trail[..trail.len().saturating_sub(have_trail)]);
	if add_lead.is_empty() && add_trail.is_empty() {
		return content.clone();
	}
	let text_frag = |s: &str| {
		if s.is_empty() {
			Fragment::empty()
		} else {
			Fragment::from_node(Node::text_node(s, MarkSet::none()))
		}
	};
	let inline = text_frag(add_lead)
		.append(para.content())
		.append(&text_frag(add_trail));
	Fragment::from_node(para.copy(inline))
}

/// The node of a closed single-node slice (pasted as that node,
/// `prosemirror-view`'s `sliceSingleNode`).
fn single_node(slice: &Slice) -> Option<Node> {
	(slice.open_start == 0 && slice.open_end == 0 && slice.content.child_count() == 1)
		.then(|| slice.content.child(0).clone())
}

/// Finds the closest registered trigger before the caret, using registry order
/// for ties.
fn find_trigger(
	doc: &Node,
	pos: usize,
	triggers: &[Trigger],
) -> Option<(String, Range<usize>, String)> {
	let resolved = doc.resolve(pos);
	let before = resolved.node_before()?;
	let text = before.text()?;
	let start = resolved.parent_offset().saturating_sub(text.len());
	let preceding = (start > 0)
		.then(|| {
			resolved
				.parent()
				.text_between(0, start, Some(""), Some("\0"))
		})
		.and_then(|s| s.chars().next_back());
	let mut best: Option<(&Trigger, stencil_textbuf::trigger::Match<'_>)> = None;
	for trigger in triggers {
		let policy = match trigger.start {
			TriggerStart::LineStart => stencil_textbuf::trigger::Start::Line,
			TriggerStart::WordStart => stencil_textbuf::trigger::Start::Word,
			TriggerStart::SpaceStart => stencil_textbuf::trigger::Start::Space,
			TriggerStart::Anywhere => stencil_textbuf::trigger::Start::Anywhere,
		};
		if let Some(found) =
			stencil_textbuf::trigger::find(text, text.len(), &trigger.text, policy, preceding)
			&& best
				.as_ref()
				.is_none_or(|(_, old)| found.range.start > old.range.start)
		{
			best = Some((trigger, found));
		}
	}
	let (trigger, found) = best?;
	let start = pos - text.len();
	Some((trigger.id.clone(), start + found.range.start..pos, found.query.to_owned()))
}

/// Whether `trs` inserted any whitespace.
fn inserted_whitespace(trs: &[Transaction]) -> bool {
	trs.iter().flat_map(|t| t.steps()).any(|step| {
		let slice = match step {
			Step::Replace(s) => &s.slice,
			Step::ReplaceAround(s) => &s.slice,
			_ => return false,
		};
		slice
			.content
			.text_between(0, slice.content.size(), Some("\n"), None)
			.chars()
			.any(char::is_whitespace)
	})
}

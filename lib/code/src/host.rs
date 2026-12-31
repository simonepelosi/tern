//! The app side of a code view: [`CodeHandle`], [`CodeSource`], [`CodePolicy`],
//! and [`CodeAction`].
//!
//! Ownership follows `stencil-kit`'s `Grid`: the app owns the [`Document`]
//! (lent mutably through [`CodeSource`] / [`CodeData`]), while the mounted
//! code view ([`CodeView`]) lives on its root node (`CodeNode`) inside
//! `stencil_ui::Document`. Synchronous host decisions (keys, clipboard, LSP
//! key/click, Quick Look peek, jump list navigation) are supplied through
//! [`CodePolicy`] (`Document::provide`), and notifications leave the view as
//! typed [`CodeAction`]s via `Document::emit`.

use std::{
	cell::{RefCell, RefMut},
	fmt,
	ops::{Deref, DerefMut},
	rc::Rc,
};

use stencil_textbuf::{ChangeSet, EditKind, Transaction};
use stencil_ui::{EditCommand, KeyPress, Modifiers, NodeId, gfx};

use crate::{AtomKind, CodeView, Exit, Layout, document::Document, keys::Chord};

/// The document a code view edits and displays, lent for the duration of one
/// call by [`CodeSource`].
pub trait CodeData {
	/// Lends the document mutably to `f` and returns `true`; `false` when the
	/// source is disconnected (e.g. a shared `RefCell<Document>` is already
	/// borrowed).
	fn with_doc(&self, f: &mut dyn FnMut(&mut Document)) -> bool;
}

impl CodeData for RefCell<Document> {
	fn with_doc(&self, f: &mut dyn FnMut(&mut Document)) -> bool {
		let Ok(mut doc) = self.try_borrow_mut() else {
			return false;
		};
		f(&mut doc);
		true
	}
}

/// A code view's document source ([`CodeData`]).
pub type CodeSource = Rc<dyn CodeData>;

/// What a code view's root node holds: its view state and where its document
/// comes from.
pub(crate) struct CodeNode {
	/// The view.
	pub(crate) view:   CodeView,
	/// Its document source.
	pub(crate) source: CodeSource,
}

/// A mounted code view: the `Copy` handle apps use to reach its state and
/// document. Every call does nothing (or answers `None`) once the root is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CodeHandle {
	pub(crate) root: NodeId,
}

impl CodeHandle {
	/// Mounts a code view under `parent` reading `source` (`Layout::Block` fills
	/// its container; `Layout::Inline` flows at content height). Actions leave
	/// as [`CodeAction`]s from [`CodeHandle::root`].
	pub fn mount(
		doc: &mut stencil_ui::Document,
		parent: NodeId,
		source: CodeSource,
		layout: Layout,
	) -> Self {
		let view = CodeView::mount(doc, parent, layout);
		let root = view.nodes.root;
		doc.set_state(root, CodeNode { view, source });
		Self { root }
	}

	/// Wraps an already-mounted root node as a [`CodeHandle`].
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// `.ed-code`, the view's root: where [`CodeAction`]s emit and where a
	/// [`CodePolicy`] provided ([`stencil_ui::Document::provide`]) applies.
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// The painted text node (`.ed-text`), when mounted and not lent out.
	#[must_use]
	pub fn text_node(self, doc: &stencil_ui::Document) -> Option<NodeId> {
		self.view(doc).map(CodeView::text_node)
	}

	/// The view, when mounted and not lent out.
	#[must_use]
	pub fn view(self, doc: &stencil_ui::Document) -> Option<&CodeView> {
		doc.state::<CodeNode>(self.root).map(|n| &n.view)
	}

	/// Replaces the document source this view reads and edits.
	pub fn set_source(self, doc: &mut stencil_ui::Document, source: CodeSource) {
		if let Some(node) = doc.state_mut::<CodeNode>(self.root) {
			node.source = source;
		}
	}

	/// Calls `f` with the UI document and code view without borrowing the
	/// [`CodeSource`]. Returns `None` when unmounted or lent out.
	pub fn with_view<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView) -> R,
	) -> Option<R> {
		doc.with_node_state::<CodeNode, _>(self.root, |ui, node| f(ui, &mut node.view))
	}

	/// Calls `f` with the UI document, the code view, and its code document.
	/// Returns `None` when the view is gone or its source is disconnected.
	pub fn with<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView, &mut Document) -> R,
	) -> Option<R> {
		let mut out = None;
		lend(doc, self.root, |ui, view, data| out = Some(f(ui, view, data)));
		out
	}

	/// [`CodeHandle::with`] over `data`, which the app lends directly when it
	/// already holds `&mut Document` exclusively. Returns `None` when the view
	/// is gone.
	pub fn with_data<R>(
		self,
		doc: &mut stencil_ui::Document,
		data: &mut Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView, &mut Document) -> R,
	) -> Option<R> {
		self.with_view(doc, |ui, view| f(ui, view, data))
	}

	/// Advances one frame of the view's tick; see [`CodeView::tick`].
	pub fn tick(self, doc: &mut stencil_ui::Document, now: f64, window: bool) -> bool {
		self
			.with(doc, |ui, view, data| view.tick(ui, data, now, window))
			.unwrap_or(false)
	}

	/// Follows document changes and lays out if needed; see [`CodeView::show`].
	pub fn show(self, doc: &mut stencil_ui::Document) {
		self.with(doc, |ui, view, data| view.show(ui, data));
	}

	/// Gives the view keyboard focus; see [`CodeView::focus`].
	pub fn focus(self, doc: &mut stencil_ui::Document) {
		self.with_view(doc, |ui, view| view.focus(ui));
	}

	/// Runs an editor chord as its keys would, emitting any resulting
	/// [`CodeAction`]s.
	pub fn run_chord(self, doc: &mut stencil_ui::Document, c: Chord) {
		crate::input::run_chord(doc, self.root, c);
	}

	/// Runs a text-system editing command, emitting any resulting
	/// [`CodeAction`]s.
	pub fn command(self, doc: &mut stencil_ui::Document, cmd: EditCommand) {
		crate::input::command(doc, self.root, cmd);
	}

	/// Applies `changes` as one undo group and emits [`CodeAction::Edited`] /
	/// [`CodeAction::SelectionSynced`].
	pub fn apply_changes(self, doc: &mut stencil_ui::Document, changes: ChangeSet, kind: EditKind) {
		crate::apply_changes(doc, self.root, changes, kind);
	}

	/// Types `s` at every selection, emitting [`CodeAction::Edited`] /
	/// [`CodeAction::SelectionSynced`] / [`CodeAction::LspTyped`].
	pub fn type_text(self, doc: &mut stencil_ui::Document, s: &str) {
		crate::input::type_text(doc, self.root, s);
	}
}

/// Lends code view `root`'s state, the UI document, and its code document to
/// `f`, returning `false` when the view is gone or its source disconnected.
pub(crate) fn lend(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView, &mut Document),
) -> bool {
	doc.with_node_state::<CodeNode, _>(root, |ui, CodeNode { view, source }| {
		let mut f = Some(f);
		source.with_doc(&mut |data| {
			if let Some(f) = f.take() {
				f(ui, view, data);
			}
		})
	})
	.unwrap_or(false)
}

/// Runs `f` with the code view, UI document, and code document, emitting any
/// queued [`CodeAction`]s from `root` after returning `CodeNode`.
pub(crate) fn run(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView, &mut Document, &mut Vec<CodeAction>),
) {
	let mut out = Vec::new();
	lend(doc, root, |ui, view, data| f(ui, view, data, &mut out));
	for action in out {
		doc.emit(root, action);
	}
}

/// [`run`] for handlers that need no code document (blur, pointer cancel,
/// modal close).
pub(crate) fn run_view(
	doc: &mut stencil_ui::Document,
	root: NodeId,
	f: impl FnOnce(&mut stencil_ui::Document, &mut CodeView, &mut Vec<CodeAction>),
) {
	let mut out = Vec::new();
	CodeHandle::from_root(root).with_view(doc, |ui, view| f(ui, view, &mut out));
	for action in out {
		doc.emit(root, action);
	}
}

/// Synchronous host policy and hooks provided at a code view's root (or an
/// ancestor) via [`stencil_ui::Document::provide`].
#[derive(Clone)]
pub struct CodePolicy {
	/// Whether the app keeps key press `press` (its own chords) instead of the
	/// view.
	pub keeps:          Option<Rc<dyn Fn(&stencil_ui::Document, NodeId, &KeyPress) -> bool>>,
	/// The code view chord `press` presses (asked after `keeps`). Defaults to
	/// [`crate::keys::chord`].
	pub chord:          fn(&stencil_ui::Document, NodeId, &KeyPress) -> Option<Chord>,
	/// Shortcut shown for a code view chord, empty when unbound. Defaults to
	/// the chord's first default key.
	pub keys:           fn(&stencil_ui::Document, Chord) -> String,
	/// Request plain text for a Vim put. Return the request token through
	/// [`crate::vim::clipboard_ready`], including when no text is available.
	pub clipboard_text: Option<Rc<dyn Fn(&mut stencil_ui::Document, crate::vim::ClipboardRead)>>,
	/// Intercepts a key press for host-managed code-intelligence popups.
	/// Returns `true` when the key was consumed.
	pub lsp_key:        Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, &KeyPress) -> bool>>,
	/// Handles ⌘-click (PC: Ctrl-click) at document `byte` for LSP Go to
	/// Definition; returns `true` if handled, or `false` to fall back to
	/// URL/path links or normal click handling.
	pub lsp_click: Option<
		Rc<dyn Fn(&mut stencil_ui::Document, NodeId, usize, Modifiers, Option<&OpenTarget>) -> bool>,
	>,
	/// Force click / long press on `target`: shows a Quick-Look-style peek
	/// anchored at viewport rectangle `at`; `false` when none, and the press
	/// goes on as a click.
	pub peek: Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, &OpenTarget, gfx::Rect) -> bool>>,
	/// Steps backward (`forward == false`: Vim `⌃O`) or forward (`⌃I`) in the
	/// host's global jump list. Returns `true` if the host navigated.
	pub jump_nav:       Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, bool) -> bool>>,
	/// Find (⌘F) pressed again while the find bar has the keyboard: the host
	/// searches more than this document for the bar's query (Tern: the
	/// project) and the bar closes; `false` re-selects the bar's query instead.
	pub widen:          Option<Rc<dyn Fn(&mut stencil_ui::Document, NodeId, &str) -> bool>>,
}

fn default_chord(_doc: &stencil_ui::Document, _root: NodeId, press: &KeyPress) -> Option<Chord> {
	crate::keys::chord(press)
}

fn default_keys(_doc: &stencil_ui::Document, chord: Chord) -> String {
	chord
		.keys()
		.first()
		.map_or_default(|keys| stencil_kit::named_chord(&keys.split('+').collect::<Vec<_>>()))
}

/// The shortcut to show for `chord` at `node` ([`CodePolicy::keys`]).
pub fn chord_keys(doc: &stencil_ui::Document, node: NodeId, chord: Chord) -> String {
	let keys = doc
		.context::<CodePolicy>(node)
		.map_or(default_keys as fn(&stencil_ui::Document, Chord) -> String, |p| p.keys);
	keys(doc, chord)
}

impl Default for CodePolicy {
	fn default() -> Self {
		Self {
			keeps:          None,
			chord:          default_chord,
			keys:           default_keys,
			clipboard_text: None,
			lsp_key:        None,
			lsp_click:      None,
			peek:           None,
			jump_nav:       None,
			widen:          None,
		}
	}
}

fn opt_rc_eq<T: ?Sized>(a: &Option<Rc<T>>, b: &Option<Rc<T>>) -> bool {
	match (a, b) {
		(Some(a), Some(b)) => Rc::ptr_eq(a, b),
		(None, None) => true,
		_ => false,
	}
}

impl PartialEq for CodePolicy {
	fn eq(&self, other: &Self) -> bool {
		opt_rc_eq(&self.keeps, &other.keeps)
			&& std::ptr::fn_addr_eq(self.chord, other.chord)
			&& std::ptr::fn_addr_eq(self.keys, other.keys)
			&& opt_rc_eq(&self.clipboard_text, &other.clipboard_text)
			&& opt_rc_eq(&self.lsp_key, &other.lsp_key)
			&& opt_rc_eq(&self.lsp_click, &other.lsp_click)
			&& opt_rc_eq(&self.peek, &other.peek)
			&& opt_rc_eq(&self.jump_nav, &other.jump_nav)
			&& opt_rc_eq(&self.widen, &other.widen)
	}
}

impl fmt::Debug for CodePolicy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CodePolicy")
			.field("keeps", &self.keeps.is_some())
			.field("clipboard_text", &self.clipboard_text.is_some())
			.field("lsp_key", &self.lsp_key.is_some())
			.field("lsp_click", &self.lsp_click.is_some())
			.field("peek", &self.peek.is_some())
			.field("jump_nav", &self.jump_nav.is_some())
			.field("widen", &self.widen.is_some())
			.finish_non_exhaustive()
	}
}

/// What a code view reports to its host, emitted from its root
/// ([`stencil_ui::Document::emit`]; receive via
/// [`stencil_ui::Document::receive_action`] on [`CodeHandle::root`]).
#[derive(Clone, Debug, PartialEq)]
pub enum CodeAction {
	/// A local edit was applied to the document.
	Edited(Transaction),
	/// The user asked for text size `px` (pinch, ⌘+/−).
	FontSize(u16),
	/// The wrap chord was pressed.
	ToggleWrap,
	/// Opens a link or path clicked in the view.
	Open {
		/// What to open.
		target: OpenTarget,
		/// Modifiers held at the click.
		mods:   Modifiers,
	},
	/// Opens the context menu at viewport (`x`, `y`).
	Menu {
		/// Viewport x.
		x:  f32,
		/// Viewport y.
		y:  f32,
		/// Context under the pointer.
		at: MenuContext,
	},
	/// Stages a unified-diff hunk into the index.
	Stage(String),
	/// The carets or selections changed.
	SelectionChanged,
	/// The carets changed without a user move (an edit's own echo or a
	/// deferred reveal): sync host facts without cancelling predictions.
	SelectionSynced,
	/// An IME composition (preedit) started or changed.
	Preedit,
	/// The user tried to edit a read-only document.
	Refused,
	/// Plays a haptic feel for a meaningful moment.
	Feel(Feel),
	/// A finger made an undoable bulk edit (Replace All, reverted hunk).
	Undoable(Undoable),
	/// The caret leaves an inline code view.
	Exit(Exit),
	/// The pointer moved onto or off an atom.
	AtomHover(Option<AtomHover>),
	/// The user clicked a gutter runnable play button (`▶`).
	RunTarget(stencil_ast::Runnable),
	/// Tracks the pointer over code (`None` off text) for LSP hover.
	LspHover(Option<gfx::Vec2>),
	/// Text was inserted by typing, so the host can trigger LSP completion.
	LspTyped(String),
	/// The editor lost keyboard focus; discard completions anchored to it.
	LspBlur,
	/// The user submitted an Inline AI edit prompt.
	InlineAiSubmit(crate::InlineAiRequest),
	/// The user cancelled an in-flight Inline AI stream.
	InlineAiCancel,
	/// A Vim Ex command targeting the host (`:w`, `:q`, `:wq`, `:e`, `:vs`,
	/// `:sp`).
	VimEx(stencil_vim::ExCommand),
	/// Records a departure byte offset before a large jump into the global jump
	/// list.
	JumpRecord(usize),
	/// Opens commit `sha` from a git blame hover card.
	OpenCommit(String),
}

/// The atom under the pointer ([`CodeAction::AtomHover`]).
#[derive(Clone, Debug, PartialEq)]
pub struct AtomHover {
	/// Its label.
	pub label: String,
	/// Its kind.
	pub kind:  AtomKind,
	/// Viewport box of its text (on the row where it starts).
	pub rect:  stencil_ui::gfx::Rect,
}

/// What a moment the user caused feels like under a finger
/// ([`CodeAction::Feel`]): one per meaningful moment, never on scrolling or
/// typing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feel {
	/// A discrete value changed: a match, a segment, a byte.
	Selection,
	/// A light snap: a commit, an arrival, a detent.
	Light,
	/// Something lifted or crossed a threshold: a long press.
	Medium,
	/// An action succeeded where its effect isn't in sight.
	Success,
	/// An action needs attention: a revert, a warning shown.
	Warning,
	/// An action failed.
	Error,
}

/// An edit a finger made at once that the host offers to undo
/// ([`CodeAction::Undoable`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Undoable {
	/// Replace All replaced this many matches.
	Replaced(usize),
	/// A change went back to its base: this many lines.
	Reverted(usize),
}

/// A mutable document borrow: owned directly, or shared between blocks on one
/// file through a `RefCell`.
pub enum DocMut<'a> {
	/// A plain borrow.
	Ref(&'a mut Document),
	/// A borrow of a shared document.
	Cell(RefMut<'a, Document>),
}

impl Deref for DocMut<'_> {
	type Target = Document;

	fn deref(&self) -> &Document {
		match self {
			Self::Ref(doc) => doc,
			Self::Cell(doc) => doc,
		}
	}
}

impl DerefMut for DocMut<'_> {
	fn deref_mut(&mut self) -> &mut Document {
		match self {
			Self::Ref(doc) => doc,
			Self::Cell(doc) => doc,
		}
	}
}

impl<'a> From<&'a mut Document> for DocMut<'a> {
	fn from(doc: &'a mut Document) -> Self {
		Self::Ref(doc)
	}
}

impl<'a> From<RefMut<'a, Document>> for DocMut<'a> {
	fn from(doc: RefMut<'a, Document>) -> Self {
		Self::Cell(doc)
	}
}

/// The lines a link names, 1-based: one (`12`) or a range (`10-20`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRange {
	/// The first.
	pub first: u32,
	/// The last: [`Self::first`] for one line, never before it.
	pub last:  u32,
}

impl LineRange {
	/// Lines `first` to `last`; a range written backwards is its first line.
	pub fn new(first: u32, last: u32) -> Self {
		Self { first, last: last.max(first) }
	}

	/// Reads `12`, `10-20` or `10–20`, or the first of a list of them
	/// (`10-20,35`): a link goes to one place.
	pub fn parse(text: &str) -> Option<Self> {
		let mut places = text
			.split(',')
			.map(|place| match place.split_once(['-', '–']) {
				Some((first, last)) => Some(Self::new(first.parse().ok()?, last.parse().ok()?)),
				None => place.parse::<u32>().ok().map(Self::from),
			});
		let first = places.next()??;
		places.all(|place| place.is_some()).then_some(first)
	}

	/// Whether it is one line, where a caret goes, rather than a range to
	/// select.
	pub const fn is_single(self) -> bool {
		self.first == self.last
	}

	/// Whether `line` is one of them.
	pub const fn contains(self, line: u32) -> bool {
		self.first <= line && line <= self.last
	}
}

impl From<u32> for LineRange {
	fn from(line: u32) -> Self {
		Self { first: line, last: line }
	}
}

impl fmt::Display for LineRange {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.first)?;
		if !self.is_single() {
			write!(f, "-{}", self.last)?;
		}
		Ok(())
	}
}

/// What a click or the location field asks the host to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
	/// A file path (absolute, or relative to the block's file), optionally
	/// at a 1-based line and column or a range of lines.
	Path {
		/// The path as written.
		path:     String,
		/// The line, or the lines to select.
		line:     Option<LineRange>,
		/// 1-based column.
		col:      Option<u32>,
		/// A named place to show it at: the viewpoint of a 3D scene (a VRML
		/// `Anchor` to `world.wrl#Entry`), a Markdown file's heading
		/// (`guide.md#setup`).
		fragment: Option<String>,
	},
	/// A URL (`https:`, `mailto:`, …).
	Url(String),
	/// An anchor in the same document (`#slug`).
	Anchor(String),
}

/// What was under the pointer when a context menu was asked for
/// ([`CodeAction::Menu`]): the code view's text, or (in a file editor's file
/// views) rendered Markdown, the hex view, an image or the block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuContext {
	/// Text in a code view or rendered Markdown.
	Text {
		/// Something is selected (Cut/Copy apply).
		selection: bool,
		/// A link or path under the pointer.
		target:    Option<OpenTarget>,
		/// The document is read-only (Cut/Paste do not apply).
		read_only: bool,
		/// A rendered Markdown block is under the pointer (Copy copies it
		/// when nothing is selected).
		block:     bool,
		/// A rendered diagram is under the pointer (Copy Image, Copy Mermaid
		/// Source).
		diagram:   bool,
	},
	/// Bytes in the hex view.
	Hex {
		/// Bytes are selected.
		selection: bool,
	},
	/// An image, with the image pixel under the pointer when it is over one.
	Image {
		/// Image pixel (x, y).
		pixel: Option<(u32, u32)>,
	},
	/// The block itself (its header, or its toolbar outside the folder
	/// crumbs), not its content.
	Block,
	/// A folder crumb of the file view's location: the `i`th folder of
	/// the host's location crumbs, outermost first.
	Folder(usize),
	/// The toolbar's `⋯` button's entries.
	More {
		/// The button, which toggles the menu; `None` when something else
		/// asked for it.
		invoker: Option<NodeId>,
	},
	/// The encoding chip or Reopen with Encoding…: the file editor's
	/// `encoding_entries`.
	Encoding {
		/// The chip, which toggles the menu; `None` for Reopen with
		/// Encoding….
		invoker: Option<NodeId>,
	},
	/// Line endings…: the file editor's entries.
	LineEndings,
}

//! The rendered Markdown editor: the host side of
//! [`stencil_markdown::edit::Editor`].
//!
//! The editor itself (document tree, transactions, commands, keymap, input
//! rules, the view drawing the tree into `stencil-ui` and every input
//! intent) lives in `stencil-markdown`; this module plugs it into a file
//! view:
//!
//! - **Text.** The file is a [`Document`] (a rope with one undo history shared
//!   with Source mode, other windows and git gutters). Every change the editor
//!   reports ([`EditorEvent::Changed`]) becomes a [`Transaction`] applied to
//!   the document and emitted via [`EditorAction::Edited`]; every change from
//!   elsewhere (Source mode, undo/redo, another window, a reload) is replayed
//!   into the editor from [`Document::since`] ([`Editor::read_text`]), which
//!   re-reads only the blocks it touched.
//! - **Input.** The scroller's handlers re-borrow the editor and its document
//!   through [`MarkdownHandle::with`] ([`input`]): key presses, text input and
//!   the pointer go to the editor; undo and redo are the document's.
//! - **Node views.** Math, figures, images and code highlighting are kit's
//!   ([`nodes::KitViews`]).
//! - **Painting.** The caret (in the host's caret style, with its glide, blink,
//!   trails and pulses), the selection, the gap cursor, a selected node's ring,
//!   the IME composition and the git change marks are drawn over the column by
//!   [`overlay`] from the editor's geometry.
//! - **Chrome.** Menus and popovers around the document (slash menu, bubble
//!   bar, block handle, link card, source popovers, language chip, drops) plug
//!   in at the dispatch points of [`chrome`].
//! - **Find.** The code view's find bar searches and replaces the text the view
//!   draws ([`find`]).
//!
//! **DOM.** `div.mde` (the scroller) holds `div.mde-col` (the reading
//! column), which holds the editor's view root (`div.md`, the focus node
//! with the edit context: one `section.mde-chunk` per run of top-level
//! blocks, `content-visibility: auto`), the overlay painter
//! (`div.mde-over`) and, while composing, the marked text
//! (`span.mde-preedit`). The find bar's host (`div.ed-findhost`) is the
//! scroller's sibling, so the bar stays put while the document scrolls.
//!
//! **Positions.** The host speaks source offsets (selections, the ⌘E
//! anchor, goto, git lines); the editor maps them to tree positions
//! ([`Editor::pos_of`], [`Editor::offset_of`]).
//!
//! **Accessibility.** The blocks on screen are the edit context's text
//! window for assistive technologies, with the selection in it ([`a11y`]);
//! a selection they make there comes back as the editor's.
//!
//! **`PiP`.** While an ancestor has `.pip-moving` (the picture-in-picture
//! morph) the editor reads no outside changes, lands no images or
//! highlights and measures nothing: the pane lays out once at its final
//! size (its size observer records it) and the editor catches up when the
//! morph lands. Under `.pip-glance` the overlay and
//! the scrollbar are hidden (`mdedit.css`; the host decides what of the
//! pointer reaches the editor), and the caret neither blinks nor glides (no
//! frames).
//!
//! Keys: see [`keys`].

mod a11y;
mod chrome;
pub(crate) mod find;
mod input;
pub mod keys;
pub mod nodes;
mod overlay;
#[cfg(test)]
mod tests;
mod wraps;

use std::{borrow::Cow, cell::RefCell, ops::Range, path::PathBuf, rc::Rc, sync::Arc};

pub use chrome::clipboard::is_image;
pub(crate) use chrome::clipboard::{menu_command, menu_copy_markdown, menu_diagram};
pub use find::find_chord;
pub(crate) use input::{Did, report};
pub use input::{history_step, run_chord};
use stencil_code::{
	Document,
	document::{Change, Since},
	find::{FindAction, FindBar},
};
use stencil_kit::caret::{self, CursorStyle};
pub use stencil_markdown::edit::editor::Parsed;
use stencil_markdown::{
	anchor::{self, Slugger},
	edit::{
		Attrs, Editor, EditorEvent, Image, MarkType, Node, NodeType, Output,
		Selection as TreeSelection,
		commands::{Cx, blocks},
		rules::MathInput,
		view::input as view_input,
	},
};
use stencil_markdown_view::Hooks;
use stencil_math::{Size, Vec2};
use stencil_textbuf::{ChangeSet, Selection, Selections, Transaction};
use stencil_thread::Wake;
use stencil_ui::{NodeId, Tag, ui};

use self::{nodes::KitViews, overlay::Overlay};
use crate::host::{EditorAction, EditorPolicy, EditorSource, with_state};

/// Where the rendered and source views line up across the ⌘E toggle.
///
/// A source offset and its distance from the viewport's top (px). Both views
/// address the text by source offset, so the caret maps exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Anchor {
	/// Source offset (the caret, or the top visible block's start).
	pub offset: usize,
	/// Its top's distance below the viewport's top (negative: above).
	pub y:      f32,
}

/// State stored on `div.mde` (`MarkdownEditor` + its [`EditorSource`]).
pub(crate) struct MarkdownNode {
	pub(crate) view:   MarkdownEditor,
	pub(crate) source: EditorSource,
}

/// Handle to a mounted [`MarkdownEditor`] stored on its `div.mde` root node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MarkdownHandle {
	root: NodeId,
}

impl MarkdownHandle {
	/// Mounts a [`MarkdownEditor`] into `parent` and returns its handle.
	pub fn mount(
		doc: &mut stencil_ui::Document,
		parent: NodeId,
		source: EditorSource,
		waker: Wake,
	) -> Self {
		MarkdownEditor::mount(doc, parent, source, waker)
	}

	/// Constructs a handle from an existing `div.mde` root node.
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// The `div.mde` root node.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Replaces the document source paired with this mounted view.
	pub fn set_source(self, doc: &mut stencil_ui::Document, source: EditorSource) {
		let _ = with_state::<MarkdownNode, _>(doc, self.root, |_, node| {
			node.source = source;
		});
	}

	/// Borrows the [`MarkdownEditor`] stored on `self.root`.
	pub fn view<'a>(self, doc: &'a stencil_ui::Document) -> Option<&'a MarkdownEditor> {
		doc.state::<MarkdownNode>(self.root).map(|node| &node.view)
	}

	/// Runs `f` with the [`stencil_ui::Document`] and [`MarkdownEditor`].
	pub fn with_view<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut MarkdownEditor) -> R,
	) -> Option<R> {
		with_state::<MarkdownNode, _>(doc, self.root, |doc, node| f(doc, &mut node.view))
	}

	/// Runs `f` with the [`stencil_ui::Document`], [`MarkdownEditor`], and its
	/// [`EditorSource`]'s document.
	pub fn with<R>(
		self,
		doc: &mut stencil_ui::Document,
		f: impl FnOnce(&mut stencil_ui::Document, &mut MarkdownEditor, Option<&mut Document>) -> R,
	) -> Option<R> {
		let mut f = Some(f);
		let mut out = None;
		let _ = with_state::<MarkdownNode, _>(doc, self.root, |doc, node| {
			let _ = node.source.with_doc(&mut |data| {
				if let Some(f) = f.take() {
					out = Some(f(doc, &mut node.view, data));
				}
			});
		});
		out
	}

	/// Runs `f` with `data` already borrowed by the caller.
	pub fn with_data<R>(
		self,
		doc: &mut stencil_ui::Document,
		data: Option<&mut Document>,
		f: impl FnOnce(&mut stencil_ui::Document, &mut MarkdownEditor, Option<&mut Document>) -> R,
	) -> Option<R> {
		with_state::<MarkdownNode, _>(doc, self.root, |doc, node| f(doc, &mut node.view, data))
	}

	/// Per-frame tick, emitting any resulting editor actions after releasing the
	/// state borrow.
	pub fn tick(self, doc: &mut stencil_ui::Document, now: f64) -> bool {
		let mut out = Vec::new();
		let more = self
			.with(doc, |doc, ed, data| data.is_some_and(|d| ed.tick(doc, d, now, &mut out)))
			.unwrap_or(false);
		input::report(doc, self.root, out);
		more
	}

	/// Post-layout pass (`MarkdownEditor::fit`).
	pub fn fit(self, doc: &mut stencil_ui::Document) {
		let _ = self.with(doc, |doc, ed, data| {
			if let Some(d) = data {
				ed.fit(doc, d);
			}
		});
	}

	/// Focuses the editor.
	pub fn focus(self, doc: &mut stencil_ui::Document) {
		let _ = self.with_view(doc, |doc, ed| ed.focus(doc));
	}

	/// The find bar's host element.
	pub fn find_host(self, doc: &stencil_ui::Document) -> Option<NodeId> {
		self.view(doc).map(MarkdownEditor::find_host)
	}

	/// The touch key strip, if mounted.
	pub fn keys(self, doc: &stencil_ui::Document) -> Option<NodeId> {
		self.view(doc).and_then(MarkdownEditor::keys)
	}

	/// Frees uploaded images and tears down auxiliary nodes.
	pub fn release(self, doc: &mut stencil_ui::Document) {
		let _ = self.with_view(doc, |doc, ed| ed.release(doc));
	}
}

/// Marker stored on `div.ed-findhost` pointing back to its `div.mde` root.
#[derive(Clone, Copy)]
struct FindRoot(NodeId);

fn on_find_action(ui: &mut stencil_ui::Document, find_host: NodeId, action: &FindAction) -> bool {
	let Some(&FindRoot(root)) = ui.state::<FindRoot>(find_host) else {
		return false;
	};
	find::on_action(ui, root, action)
}

/// The rendered Markdown editor of one file block (see the module docs).
pub struct MarkdownEditor {
	/// `div.mde`, the scroller.
	root:        NodeId,
	/// `div.mde-col`, the column.
	col:         NodeId,
	/// `div.mde-over`, the overlay painter.
	over:        NodeId,
	/// What the overlay painter draws.
	overlay:     Rc<RefCell<Overlay>>,
	/// The editor.
	editor:      Editor,
	/// Kit's node views' state.
	kit:         KitViews,
	/// The document version the editor shows (`None`: never shown, or out
	/// of step: the next show reads the whole text).
	version:     Option<u64>,
	/// A selection taken over from the other mode, placed at the next
	/// [`Self::set_anchor`] or tick.
	taken:       Option<Selection>,
	/// When the caret blink phase started.
	epoch:       f64,
	/// The host's caret style ([`Self::set_cursor`]).
	cursor:      CursorStyle,
	/// Where the caret shows mid-glide and the boxes its effects run
	/// between (column px).
	travel:      caret::Motion,
	/// The selection head when `travel` was last fed: the caret's box
	/// changing under the same head is a re-layout, which jumps.
	travel_head: Option<usize>,
	/// The marked text of an IME composition (`span.mde-preedit`).
	preedit_el:  Option<NodeId>,
	/// The scroller's size, as last laid out while shown.
	size:        Size,
	/// The text's [`stencil_ui::Document::layout_revision`] at the last
	/// [`Self::fit`].
	laid:        u64,
	/// Tree position and desired viewport y (None centers the caret).
	placement:   Option<(usize, Option<f32>)>,
	/// The overlay needs recomputing at the next [`Self::fit`].
	dirty:       bool,
	/// New git hunks landed: the change marks are laid out anew at the
	/// next [`Self::fit`].
	marks_due:   bool,
	/// The mode toggle's cross-fade started here.
	fade:        Option<f64>,
	/// The last pointer point of a drag (sent again every frame while the
	/// drag lasts, so autoscroll goes on).
	drag_at:     Option<Vec2>,
	/// The git changes against the host's bases (margin marks).
	git:         stencil_code::git::Changes,
	/// The status summary ([`Self::summary`]).
	summary:     String,
	/// What the summary was made for: (selection, version).
	summary_of:  Option<(TreeSelection, u64)>,
	/// The selection head's source offset, as of the summary ([`Self::head`]).
	head:        usize,
	/// The chrome's state (menus, popovers, handle).
	chrome:      chrome::Chrome,
	/// The accessibility text window last published.
	a11y:        a11y::Window,
	/// What the window was scheduled for: (selection, version, scroll,
	/// size).
	a11y_of:     Option<(TreeSelection, u64, Vec2, Size)>,
	/// When the window is due (0: not due).
	a11y_due:    f64,
	/// The find bar.
	find:        FindBar,
	/// `div.ed-findhost`, the bar's host beside the scroller.
	find_host:   NodeId,
	/// The text find searches, as last made ([`find`]).
	haystack:    Option<find::Haystack>,
	/// The passages the host has comments on ([`Self::set_notes`]).
	notes:       Vec<(Range<usize>, bool)>,
	/// The key strip a finger's keyboard rides with (`div.ed-keys.mde-keys`,
	/// beside the scroller), while a finger drives the view
	/// ([`Self::set_touch`]).
	keys:        Option<NodeId>,
	/// The document whose blocks README HTML spans were last folded and
	/// aligned ([`wraps`]).
	folded:      Option<Node>,
	/// The blocks [`wraps::apply`] last aligned or folded.
	wrapped:     Vec<NodeId>,
}

/// Kit's hooks for `root`: figures' Open shows the diagram large on
/// hosts whose policy allows it.
fn hooks(ui: &stencil_ui::Document, root: NodeId) -> Hooks {
	let views_diagrams = ui
		.context::<EditorPolicy>(root)
		.is_some_and(|p| p.views_diagrams);
	Hooks {
		on_open: views_diagrams.then(|| {
			Rc::new(move |ui: &mut stencil_ui::Document, _: usize, source: &str, _: NodeId| {
				ui.emit(root, EditorAction::ViewDiagram(source.to_owned()));
			}) as stencil_markdown_view::OnOpen
		}),
		on_details: Some(Rc::new(
			move |ui: &mut stencil_ui::Document, details: NodeId, open: bool| {
				let _ = MarkdownHandle::from_root(root).with_view(ui, |ui, ed| {
					ed.details_toggled(ui, details, open);
				});
			},
		)),
		..Hooks::default()
	}
}

impl MarkdownEditor {
	/// Mounts a [`MarkdownEditor`] into `parent` with `source`; `waker` wakes
	/// the window when an image decode or a highlight lands. It shows nothing
	/// until [`Self::show`] and is read-only until [`Self::set_editable`].
	pub fn mount(
		ui: &mut stencil_ui::Document,
		parent: NodeId,
		source: EditorSource,
		waker: Wake,
	) -> MarkdownHandle {
		let root = ui.create(Tag::Div);
		ui.append(parent, root);
		let mut col = NodeId::default();
		ui!(patch ui, root =>
			<div class="mde" aria-label={stencil_i18n::tr!("markdown_editor.document")} spellcheck="false">
				<div ref={&mut col} class="mde-col"/>
			</div>
		);
		let mut kit = KitViews::new(root, waker, &mut ui.fonts);
		let hooks = hooks(ui, root);
		let mut editor = Editor::mount(ui, col, "", &mut kit.views(&hooks));
		editor.set_triggers(vec![
			stencil_markdown::edit::Trigger {
				id:    "slash".into(),
				text:  "/".into(),
				start: stencil_markdown::edit::TriggerStart::SpaceStart,
			},
			stencil_markdown::edit::Trigger {
				id:    "wiki".into(),
				text:  "[[".into(),
				start: stencil_markdown::edit::TriggerStart::Anywhere,
			},
		]);
		editor.set_editable(ui, false);
		let over = ui.create(Tag::Div);
		ui.append(col, over);
		ui!(patch ui, over => <div class="mde-over" aria-hidden="true"/>);
		let overlay = Rc::new(RefCell::new(Overlay::default()));
		ui.set_painted(over, overlay::OverlayPainted(Rc::clone(&overlay)));
		input::wire(ui, root, editor.root());
		let _ = stencil_kit::Scrollbar::attach(ui, parent, root).observe_content(ui, col);
		let find_host = ui.create(Tag::Div);
		ui.append(parent, find_host);
		ui!(patch ui, find_host => <div class="ed-findhost"/>);
		let find = FindBar::mount(ui, find_host, stencil_code::find::FindSkin::EDITOR, true);
		ui.set_state(find_host, FindRoot(root));
		ui.receive_action::<FindAction>(find_host, on_find_action);
		let view = Self {
			root,
			col,
			over,
			overlay,
			editor,
			kit,
			version: None,
			taken: None,
			epoch: 0.0,
			cursor: CursorStyle::PLAIN,
			travel: caret::Motion::default(),
			travel_head: None,
			preedit_el: None,
			size: Size::new(0.0, 0.0),
			laid: 0,
			placement: None,
			dirty: true,
			marks_due: false,
			fade: None,
			drag_at: None,
			git: stencil_code::git::Changes::default(),
			summary: String::new(),
			summary_of: None,
			head: 0,
			chrome: chrome::Chrome::default(),
			a11y: a11y::Window::default(),
			a11y_of: None,
			a11y_due: 0.0,
			find,
			find_host,
			haystack: None,
			notes: Vec::new(),
			keys: None,
			folded: None,
			wrapped: Vec::new(),
		};
		ui.set_state(root, MarkdownNode { view, source });
		MarkdownHandle::from_root(root)
	}

	/// Whether a finger drives the view (a phone's shell): mounts the key
	/// strip beside the scroller (hidden until the host shows it while the
	/// keyboard is in the text, [`Self::keys`]), whose ⇥ and ⇤ nest and lift
	/// list items (the next and previous table cell) as Tab and ⇧Tab do.
	/// Its keys keep the keyboard up.
	pub fn set_touch(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if on == self.keys.is_some() {
			return;
		}
		if let Some(keys) = self.keys.take() {
			ui.remove(keys);
			return;
		}
		let Some(parent) = ui.parent(self.root) else {
			return;
		};
		let root = self.root;
		let keys = ui.create(Tag::Div);
		ui.append(parent, keys);
		ui!(patch ui, keys =>
			<div class="ed-keys mde-keys" role="toolbar" aria-label={stencil_i18n::tr!("markdown_editor.markdown_keys")} hidden/>
		);
		ui.on_event(keys, stencil_ui::EventKind::PointerDown, |_, ev| {
			// The keyboard stays up.
			ev.keep_focus();
			ev.stop();
		});
		// Tab and ⇧Tab are missing from the phone's keyboard.
		for (out, label, name) in [
			(false, "⇥", stencil_i18n::tr!("markdown_editor.indent")),
			(true, "⇤", stencil_i18n::tr!("markdown_editor.outdent")),
		] {
			let btn = ui.create(Tag::Button);
			ui.append(keys, btn);
			ui!(patch ui, btn =>
				<button class="ed-key tp-press tp-btn" aria-label={name}>{label}</button>
			);
			ui.on_event(btn, stencil_ui::EventKind::Click, move |ui, _| {
				input::indent(ui, root, out);
			});
		}
		self.keys = Some(keys);
	}

	/// The key strip ([`Self::set_touch`]): the host shows it while the
	/// keyboard is in the text.
	pub const fn keys(&self) -> Option<NodeId> {
		self.keys
	}

	/// The root element (`div.mde`: visibility, measurement).
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// The find bar's host element (shown and hidden with [`Self::root`]).
	pub const fn find_host(&self) -> NodeId {
		self.find_host
	}

	/// Marks the passages the host has comments on: their source ranges, each
	/// with whether its comment is open. The host moves them with edits.
	pub fn set_notes(&mut self, notes: Vec<(Range<usize>, bool)>) {
		if self.notes != notes {
			self.notes = notes;
			self.dirty = true;
		}
	}

	/// The tree positions drawn on the viewport's first and last lines.
	fn shown_positions(&self, ui: &mut stencil_ui::Document) -> Range<usize> {
		let view = ui.rect_now(self.root).raw();
		let column = ui.rect_now(self.editor.root()).raw();
		let x = column.x + 1.0;
		let editor = self.editor.view();
		let first = editor
			.pos_at_coords(ui, x, view.y.max(column.y) + 1.0)
			.map_or_default(|p| p.pos);
		let last = editor
			.pos_at_coords(ui, x, (view.y + view.h).min(column.y + column.h) - 1.0)
			.map_or_else(|| self.editor.state().doc.content().size(), |p| p.pos);
		first..last.max(first)
	}

	/// The selection (document offsets): a text range starts at the first
	/// byte it draws, past syntax opening that text (`**bold**` selected
	/// whole is `bold`), so Source mode selects what this view did.
	pub fn selection(&self) -> Selection {
		let (mut anchor, mut head) = self.editor.selection_offsets();
		let sel = self.editor.state().selection;
		if sel.is_text() && !sel.empty() {
			let from = self.drawn_offset(sel.from());
			if sel.anchor() < sel.head() {
				anchor = from;
			} else {
				head = from;
			}
		}
		Selection::new(anchor, head)
	}

	/// The source offset of the first byte drawn after position `pos`:
	/// [`Editor::offset_of`] (at a run's end, before the syntax closing it)
	/// moved past the syntax between it and the next drawn byte.
	fn drawn_offset(&self, pos: usize) -> usize {
		let len = self.editor.text().len();
		let mut at = self.editor.offset_of(pos);
		while at < len && self.editor.pos_of(at + 1) == pos {
			at += 1;
		}
		at
	}

	/// Textblocks drawn or redrawn so far (perf checks: a keystroke redraws
	/// one).
	pub const fn rebuilt(&self) -> u64 {
		self.editor.view().rebuilt()
	}

	/// Whether edits are allowed.
	pub const fn editable(&self) -> bool {
		self.editor.editable()
	}

	/// Allows or refuses edits (read-only documents): a read-only editor
	/// still moves its selection and copies; the caret shows while editable.
	pub fn set_editable(&mut self, ui: &mut stencil_ui::Document, editable: bool) {
		if self.editor.editable() == editable {
			return;
		}
		if !editable {
			let hooks = hooks(ui, self.root);
			self.editor.close_math(ui, &mut self.kit.views(&hooks));
			chrome::handle::disable(self, ui);
			chrome::link_card::close(self, ui);
			// Neither asks again before it writes.
			chrome::language::close(self, ui);
			chrome::source::remove(self, ui);
		}
		// A live change must not leave focus in a hidden replacement row.
		if self.find.is_open() {
			self.find.set_replaces(ui, editable);
			let bar = self.find.nodes();
			if !editable
				&& ui
					.focused()
					.is_some_and(|f| ui.ancestors(f).any(|a| a == bar.replace_row))
			{
				ui.focus(bar.query);
			}
			self.find.set_replacing(ui, editable && self.find.docked());
		}
		self.editor.set_editable(ui, editable);
		ui.toggle_class(self.root, "editable", editable);
		self.dirty = true;
	}

	/// Sets the host's caret style: the caret's shape, blink, glide and the
	/// trails and pulses it leaves (focused).
	pub fn set_cursor(&mut self, ui: &mut stencil_ui::Document, style: CursorStyle) {
		if style == self.cursor {
			return;
		}
		self.cursor = style;
		self.overlay.borrow_mut().shape = style.shape;
		// The caret's cell (a character's width) is measured anew at the
		// next fit.
		self.dirty = true;
		ui.mark_paint(self.over);
		let now = ui.now;
		ui.wake_at(now);
	}

	/// Turns input methods (IME) on or off ([`stencil_ui::Document::set_ime`]).
	pub fn set_ime(&self, ui: &mut stencil_ui::Document, on: bool) {
		ui.set_ime(self.editor.root(), on);
	}

	/// Sets which math delimiters convert automatically while typing.
	pub fn set_math_input(&mut self, input: MathInput) {
		self.editor.set_math_input(input);
	}

	/// Shows `doc`: replays its changes since the version last shown into
	/// the editor (which re-reads only the blocks they touched).
	pub fn show(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		self.sync(ui, doc, None);
	}

	/// Catches the editor up with `doc`; `selection` (offsets in the new
	/// text, an undo's) replaces the mapped selection.
	fn sync(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		selection: Option<(usize, usize)>,
	) {
		if self.version == Some(doc.version) {
			return;
		}
		let _span = tracing::trace_span!("md_show", version = doc.version).entered();
		self.placement = None;
		let edits = match self.version.map(|v| doc.since(v)) {
			Some(Since::Current) => Some(Vec::new()),
			Some(Since::Changes(changes)) => outside_edits(changes.map(|(_, c)| c)),
			Some(Since::Lost) | None => None,
		};
		let src = doc.text.text(0..doc.text.len());
		let (edits, selection) = if let Some(edits) = edits {
			(edits, selection)
		} else {
			// The whole text is read again: a fresh view's caret starts at
			// the top, a shown one keeps its offsets.
			let (a, h) = match self.version {
				Some(_) => self.editor.selection_offsets(),
				None => (0, 0),
			};
			let keep = (a.min(src.len()), h.min(src.len()));
			(vec![(0..self.editor.text().len(), src.len())], selection.or(Some(keep)))
		};
		let hooks = hooks(ui, self.root);
		self
			.editor
			.read_text(ui, &edits, &src, selection, &mut self.kit.views(&hooks));
		self.caught_up(ui, doc);
	}

	/// [`Self::show`] for an editor never shown whose text the host read
	/// ahead off the UI thread ([`Parsed::of`]): the editor takes the
	/// parsed tree, and `doc`'s text is not parsed here. An editor already
	/// showing, or a `parsed` that is not of `doc`'s text as it stands, is
	/// shown the usual way.
	pub fn show_parsed(&mut self, ui: &mut stencil_ui::Document, doc: &Document, parsed: Parsed) {
		if self.version.is_some() || doc.text.text(0..doc.text.len()) != parsed.text() {
			self.show(ui, doc);
			return;
		}
		let _span = tracing::trace_span!("md_show", version = doc.version).entered();
		self.placement = None;
		let hooks = hooks(ui, self.root);
		// A fresh view's caret starts at the top.
		self
			.editor
			.read_parsed(ui, parsed, Some((0, 0)), &mut self.kit.views(&hooks));
		self.caught_up(ui, doc);
	}

	/// The editor's tree is `doc`'s text as it stands: what follows a read.
	fn caught_up(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		self.version = Some(doc.version);
		self.find.edited();
		self.settle(ui);
		self.dirty = true;
		self.note_summary(doc);
	}

	/// Takes the events of a call that changes no text (a selection placed
	/// by the host, an outside change read): selection changes are dropped
	/// (the host reads the selection when told), the slash trigger's go to
	/// the palette, which follows the trigger's range or closes with it.
	fn settle(&mut self, ui: &mut stencil_ui::Document) {
		for ev in self.editor.take_events() {
			debug_assert!(!matches!(ev, EditorEvent::Changed(_)), "a text change went unapplied");
			if matches!(ev, EditorEvent::Trigger { .. } | EditorEvent::TriggerExit { .. }) {
				chrome::event(self, ui, &ev);
			}
		}
	}

	/// Takes the events the editor queued: text changes go to `doc` (and
	/// the host, through `out`), the rest to the chrome and the host.
	fn drain(&mut self, ui: &mut stencil_ui::Document, doc: &mut Document, out: &mut Vec<Did>) {
		let events = self.editor.take_events();
		if events.is_empty() {
			return;
		}
		for ev in events {
			if chrome::event(self, ui, &ev) {
				if self.chrome.wiki.take_ask() {
					out.push(Did::WikiNotes);
				}
				continue;
			}
			match ev {
				EditorEvent::Changed(change) => {
					if let Some(tx) = self.commit(ui, doc, &change) {
						out.push(Did::Edited(tx));
					}
				},
				EditorEvent::SelectionChanged => {
					self.epoch = ui.now;
					if !out.iter().any(|d| matches!(d, Did::Edited(_) | Did::Moved)) {
						out.push(Did::Moved);
					}
				},
				EditorEvent::Open(href, beside) => out.push(Did::Open(input::target_of(&href), beside)),
				EditorEvent::Wiki(target, beside) => out.push(Did::Wiki(target, beside)),
				EditorEvent::ContextMenu { x, y, pos } => {
					self.chrome.clipboard.menu = chrome::clipboard::menu_at(self, ui, x, y, pos);
					out.push(Did::Menu(Vec2::new(x, y)));
				},
				// The task toggle's change came first; the slash menu and
				// the link card are the chrome's (not consumed until they
				// land, see `chrome`).
				EditorEvent::ToggleTask(_)
				| EditorEvent::LinkCard { .. }
				| EditorEvent::Trigger { .. }
				| EditorEvent::TriggerExit { .. } => {},
			}
		}
		self.dirty = true;
	}

	/// Applies one of the editor's changes to `doc`: its history records it
	/// (a forced group break first when the change asks for one). The
	/// transaction applied, for the host.
	fn commit(
		&mut self,
		ui: &stencil_ui::Document,
		doc: &mut Document,
		change: &Output,
	) -> Option<Transaction> {
		let edits = change
			.edits
			.iter()
			.map(|e| (e.range.clone(), Arc::<str>::from(e.text.as_str())));
		let changes = match ChangeSet::from_edits(doc.text.len(), edits) {
			Ok(cs) if cs.is_empty() => return None,
			Ok(cs) => cs,
			Err(e) => {
				// The editor's text and the document's disagree: read the
				// document afresh at the next show.
				tracing::warn!("a Markdown edit did not apply to the document: {e}");
				self.version = None;
				return None;
			},
		};
		// A popover's live edits are one undo step: one caret, one time,
		// a coalescing kind.
		let group = chrome::edit_group(self);
		let ((a, h), (a2, h2), kind, at_ms) = match group {
			Some((at, since)) => ((at, at), (at, at), stencil_textbuf::EditKind::Insert, since),
			None => (change.before, change.after, change.kind, ui.now),
		};
		let tx = Transaction {
			changes,
			before: Selections::single(Selection::new(a, h)),
			after: Selections::single(Selection::new(a2, h2)),
			kind,
			at_ms,
		};
		if change.break_group {
			doc.history.break_group();
		}
		let current = self.version == Some(doc.version);
		doc.apply(&tx);
		self.find.edited();
		// The editor already shows its own change; out of step, it reads
		// the whole text again.
		self.version = current.then_some(doc.version);
		Some(tx)
	}

	/// Undo (`redo` false) or redo: the document's history; the editor
	/// reads the change back with the selection it restores.
	fn history(&mut self, ui: &mut stencil_ui::Document, doc: &mut Document, redo: bool) -> Did {
		if !self.editor.editable() || doc.read_only() {
			return Did::Refused;
		}
		let tx = if redo { doc.redo() } else { doc.undo() };
		let Some(tx) = tx else {
			return Did::Nothing;
		};
		let sel = tx.after.primary();
		self.sync(ui, doc, Some((sel.anchor, sel.head)));
		self.epoch = ui.now;
		Did::Edited(tx)
	}

	/// Moves the caret (a collapsed selection) to `offset` and centers it
	/// in the viewport (⌃G, a find match, a git change).
	pub fn goto(&mut self, ui: &mut stencil_ui::Document, doc: &Document, offset: usize) {
		self.goto_range(ui, doc, offset..offset);
	}

	/// Selects source bytes `range` (the lines a link names), the caret at its
	/// start, and centers that in the viewport.
	pub fn goto_range(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		range: Range<usize>,
	) {
		self.show(ui, doc);
		let len = self.editor.text().len();
		self.select(ui, range.end.min(len), range.start.min(len));
		self.placement = Some((self.editor.state().selection.head(), None));
		self.epoch = ui.now;
		self.note_summary(doc);
	}

	/// Selects `anchor..head` (source offsets), scrolling the head into
	/// view.
	fn select(&mut self, ui: &mut stencil_ui::Document, anchor: usize, head: usize) {
		let hooks = hooks(ui, self.root);
		self
			.editor
			.select_offsets(ui, anchor, head, &mut self.kit.views(&hooks));
		self.settle(ui);
		self.dirty = true;
	}

	/// Scrolls to the heading link fragment `slug` names (a `#slug` link,
	/// as GitHub anchors headings: [`anchor`]) and puts the caret there;
	/// false when the document has none.
	pub fn goto_anchor(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		slug: &str,
	) -> bool {
		self.show(ui, doc);
		let want = anchor::fragment(slug);
		let mut slugs = Slugger::default();
		let mut found = None;
		self.editor.state().doc.descendants(&mut |node, pos, _, _| {
			if found.is_some() {
				return false;
			}
			if node.kind() == NodeType::Heading && slugs.unique(&heading_slug(node)) == want {
				found = Some(pos + 1);
			}
			!node.is_textblock()
		});
		let Some(pos) = found else {
			return false;
		};
		let at = self.editor.offset_of(pos);
		self.select(ui, at, at);
		self.placement = Some((pos, Some(16.0)));
		self.epoch = ui.now;
		self.note_summary(doc);
		true
	}

	/// The user toggled README `<details>` element `details` (drawn by an
	/// HTML block's view) to `open`: it stays so when drawn again, and the
	/// blocks it folds follow at the next tick ([`wraps`]).
	fn details_toggled(&mut self, ui: &stencil_ui::Document, details: NodeId, open: bool) {
		let view = self.editor.view();
		let Some(pos) = view.node_from_dom(ui, details) else {
			return;
		};
		let (Some(node), Some(dom)) = (self.editor.state().doc.node_at(pos), view.node_dom(pos))
		else {
			return;
		};
		let Some(index) = nodes::descendants_with(ui, dom, "md-details")
			.iter()
			.position(|&d| d == details)
		else {
			return;
		};
		self.kit.set_details(&node.text_content(), index, open);
		self.dirty = true;
	}

	/// Whether a paste now takes Markdown (the clipboard's
	/// [`stencil_ui::MARKDOWN_FLAVOR`]) over plain text: the editor has
	/// focus and the selection is not inside code, where text pastes as
	/// it is.
	pub fn takes_markdown(&self, ui: &stencil_ui::Document) -> bool {
		let state = self.editor.state();
		ui.focused() == Some(self.editor.root())
			&& !state.selection.rfrom(&state.doc).parent().kind().is_code()
	}

	/// Gives the editor keyboard focus.
	pub fn focus(&mut self, ui: &mut stencil_ui::Document) {
		if ui.focused() != Some(self.editor.root()) {
			ui.focus(self.editor.root());
		}
		self.epoch = ui.now;
		self.dirty = true;
	}

	/// Takes the selection over from the other mode (source offsets; the
	/// nearest caret positions), placed at the next [`Self::set_anchor`]
	/// or tick.
	pub const fn take_selection(&mut self, sel: Selection) {
		self.taken = Some(sel);
		self.dirty = true;
	}

	/// Places a selection taken over from the other mode.
	fn place_taken(&mut self, ui: &mut stencil_ui::Document) {
		if let Some(sel) = self.taken.take() {
			let len = self.editor.text().len();
			self.select(ui, sel.anchor.min(len), sel.head.min(len));
		}
	}

	/// The scroller's viewport (viewport px).
	fn viewport(&self, ui: &stencil_ui::Document) -> stencil_ui::gfx::Rect {
		ui.rect_now(self.root).raw()
	}

	/// Where the view stands for the mode toggle (⌘E): the caret when it is
	/// on screen, else the top visible block.
	pub fn anchor(&mut self, ui: &mut stencil_ui::Document) -> Anchor {
		let view = self.viewport(ui);
		let head = self.editor.state().selection.head();
		if let Some(rect) = self.editor.coords_at_pos(ui, head, 1)
			&& rect.y >= view.y
			&& rect.y + rect.h <= view.y + view.h
		{
			return Anchor { offset: self.editor.selection_offsets().1, y: rect.y - view.y };
		}
		let (offset, y) = self.top_block(ui);
		Anchor { offset, y }
	}

	/// The start of the textblock at the viewport's top (source offset) and
	/// its distance below the viewport's top.
	fn top_block(&self, ui: &mut stencil_ui::Document) -> (usize, f32) {
		let view = self.viewport(ui);
		let left = ui.rect_now(self.editor.root()).raw().x + 1.0;
		let doc = &self.editor.state().doc;
		let Some(at) = self.editor.view().pos_at_coords(ui, left, view.y + 1.0) else {
			return (0, 0.0);
		};
		let rp = doc.resolve(TreeSelection::near(&doc.resolve(at.pos), 1).head());
		let pos = if rp.parent().is_textblock() {
			rp.start(rp.depth())
		} else {
			rp.pos()
		};
		let y = self
			.editor
			.coords_at_pos(ui, pos, 1)
			.map_or_default(|r| r.y - view.y);
		(self.editor.offset_of(pos), y)
	}

	/// Scrolls so `anchor.offset` sits `anchor.y` below the viewport's top
	/// (±0 px for a caret that has a position on screen), with the
	/// toggle's 150 ms cross-fade. A
	/// selection taken over is placed; without a range selection the caret
	/// goes to the anchor.
	pub fn set_anchor(&mut self, ui: &mut stencil_ui::Document, doc: &Document, anchor: Anchor) {
		self.show(ui, doc);
		self.place_taken(ui);
		let at = anchor.offset.min(self.editor.text().len());
		if self.editor.state().selection.empty() {
			self.select(ui, at, at);
		}
		let pos = self.editor.pos_of(at);
		self.placement = Some((pos, Some(anchor.y)));
		ui.remove_class(self.root, "mde-enter");
		ui.add_class(self.root, "mde-enter");
		self.fade = Some(ui.now);
		self.dirty = true;
		self.note_summary(doc);
	}

	/// Crossing a deferred section can change its height: scrolls, lays
	/// out and measures again until the position stands where asked, now,
	/// so a scroll the user makes after it is theirs. Stops at either edge;
	/// still moving after a few rounds, it tries again next frame.
	fn place(&mut self, ui: &mut stencil_ui::Document) {
		let Some((pos, y)) = self.placement.take() else {
			return;
		};
		for _ in 0..4 {
			// Measured on the layout the last scroll produced, from the offset
			// it draws at (whole device pixels): corrections to the unrounded
			// one would step around a place between two pixels forever.
			self.editor.view().flush(ui);
			let scroll = ui.node(self.root).painted_scroll(ui.scale);
			if let Some(rect) = self.editor.coords_at_pos(ui, pos, 1) {
				let view = self.viewport(ui);
				let dy = rect.y - view.y - y.unwrap_or((view.h - rect.h) / 2.0);
				if dy.abs() < 0.25 {
					return;
				}
				ui.set_scroll(self.root, scroll.x, (scroll.y + dy).max(0.0));
			} else {
				let doc = &self.editor.state().doc;
				view_input::reveal(self.editor.view(), ui, doc, pos);
			}
			if ui.node(self.root).painted_scroll(ui.scale) == scroll {
				return;
			}
		}
		self.placement = Some((pos, y));
		self.dirty = true;
		ui.wake_at(ui.now);
	}

	/// The status summary: the block the caret is in and its position
	/// (`Heading 2 · Ln 12, Col 4`), what a selection spans, or how many
	/// blocks are selected. Kept current as the selection and the document
	/// change.
	pub fn summary(&self) -> &str {
		&self.summary
	}

	/// The source offset of the selection's head. Kept with the summary, so
	/// it is free to read every frame; [`Self::selection`] parses the blocks
	/// around its ends.
	pub(crate) const fn head(&self) -> usize {
		self.head
	}

	/// Remakes the summary when the selection or the document changed
	/// since it was made.
	fn note_summary(&mut self, doc: &Document) {
		let of = (self.editor.state().selection, doc.version);
		if self.summary_of == Some(of) {
			return;
		}
		self.summary_of = Some(of);
		let offsets = self.editor.selection_offsets();
		self.head = offsets.1;
		let state = self.editor.state();
		let sel = state.selection;
		if let Some(range) = blocks::block_selection(&state.doc, sel)
			&& (sel.is_node() || range.end_index - range.start_index > 1)
		{
			let n = range.end_index - range.start_index;
			self.summary = stencil_i18n::tr!("markdown_status.blocks_selected", count = n);
			return;
		}
		let kind = block_name(&state.doc, sel);
		// The editor's offsets lag a change to `doc` it has not read yet: they
		// may fall past the text or inside a character.
		let (anchor, head) = (doc.text.floor_char(offsets.0), doc.text.floor_char(offsets.1));
		if sel.empty() {
			let line = doc.text.byte_to_line(head);
			let start = doc.text.line_to_byte(line);
			let col = doc.text.byte_to_char(head) - doc.text.byte_to_char(start) + 1;
			self.summary =
				stencil_i18n::tr!("markdown_status.caret", kind = kind, line = line + 1, column = col,);
		} else {
			let n = doc.text.byte_to_char(anchor.max(head)) - doc.text.byte_to_char(anchor.min(head));
			self.summary = stencil_i18n::tr!("markdown_status.selected", kind = kind, count = n);
		}
	}

	/// The host's answer to [`EditorAction::Asset`]: the bytes of image
	/// `path` (as written in the document), or why there are none. Decoding
	/// runs off the UI thread; the image shows once ready ([`Self::tick`]).
	pub fn asset(
		&mut self,
		_ui: &mut stencil_ui::Document,
		path: &str,
		bytes: Result<Arc<[u8]>, String>,
	) {
		self.kit.asset(path, bytes);
	}

	/// The Markdown notes a `[[` wikilink can link to, as paths relative to
	/// the document's folder (`/`-separated): the host's answer to
	/// [`EditorAction::WikiNotes`], given again as it finds more. An open
	/// wikilink palette lists them at once.
	pub fn set_wiki_notes(&mut self, ui: &mut stencil_ui::Document, notes: Rc<[String]>) {
		chrome::wiki::set_notes(self, ui, notes);
	}

	/// Inserts an image of `path` (relative to the document) at the
	/// selection: the host's answer to a pasted image
	/// ([`EditorPolicy::paste_image`]). The transactions applied to `doc`, in
	/// order, for the host to forward.
	pub fn insert_image(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		path: &str,
	) -> Vec<Transaction> {
		self.run_edit(ui, doc, blocks::set_image(untitled(path)))
	}

	/// The bytes of `doc` an image pasted now goes over: the selected text, or
	/// the caret. Any other selection (a whole block, table cells) is not
	/// replaced: its head.
	pub fn paste_range(&mut self, ui: &mut stencil_ui::Document, doc: &Document) -> Range<usize> {
		self.show(ui, doc);
		let (anchor, head) = self.editor.selection_offsets();
		if self.selects_text() {
			anchor.min(head)..anchor.max(head)
		} else {
			head..head
		}
	}

	/// Whether the selection is text or a caret in it.
	const fn selects_text(&self) -> bool {
		let selection = self.editor.state().selection;
		selection.is_text() || selection.is_all()
	}

	/// [`Self::insert_image`] over bytes `at` of `doc`: for an image that comes
	/// after the user went on editing ([`Self::paste_range`]). The caret goes
	/// after the image only if it is still there; else it, and what is
	/// selected, stay.
	pub fn insert_image_at(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		path: &str,
		at: Range<usize>,
	) -> Vec<Transaction> {
		if self.paste_range(ui, doc) == at && self.selects_text() {
			return self.insert_image(ui, doc, path);
		}
		let (from, to) = (self.editor.pos_of(at.start), self.editor.pos_of(at.end));
		self.run_edit(ui, doc, blocks::insert_image_at(untitled(path), from, to))
	}

	/// Links `files` at the caret (a selection's head), keeping what is
	/// selected: the host's answer to picked images
	/// ([`EditorPolicy::pick_image`]). Each is linked as a dropped file is, all
	/// in one change.
	pub fn insert_files_at_caret(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		files: &[PathBuf],
	) -> Vec<Transaction> {
		let link = chrome::clipboard::link_files_at_head(ui, self.root, files);
		self.run_edit(ui, doc, link)
	}

	/// Runs `cmd` for the host: the transactions it applied to `doc`, in
	/// order.
	fn run_edit(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		cmd: impl Fn(&mut Cx<'_>) -> bool,
	) -> Vec<Transaction> {
		self.show(ui, doc);
		let hooks = hooks(ui, self.root);
		if self
			.editor
			.run(ui, cmd, &mut self.kit.views(&hooks))
			.is_none()
		{
			return Vec::new();
		}
		let mut out = Vec::new();
		self.drain(ui, doc, &mut out);
		self.dirty = true;
		// Every change is in `doc` already: the host hears of each.
		out.into_iter()
			.filter_map(|d| match d {
				Did::Edited(tx) => Some(tx),
				_ => None,
			})
			.collect()
	}

	/// Releases uploaded images and controls mounted beside the editor before
	/// the host drops the view.
	pub fn release(&mut self, ui: &mut stencil_ui::Document) {
		self.kit.release(ui);
		ui.remove(self.find_host);
		if let Some(keys) = self.keys.take() {
			ui.remove(keys);
		}
	}

	/// Sets the stored versions the margin's change marks compare against
	/// (see [`stencil_code::CodeView::set_git_bases`]); `None` removes the
	/// marks.
	pub fn set_git_bases(&mut self, bases: Option<stencil_code::git::Bases>) {
		self.git.set_bases(bases);
		self.marks_due = true;
	}

	/// The git changes (baseline, hunks).
	pub const fn changes(&self) -> &stencil_code::git::Changes {
		&self.git
	}

	/// Moves the caret to the next git change's first line (`back`: the
	/// previous one's), wrapping; false without changes.
	pub fn step_change(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		back: bool,
	) -> bool {
		let head = self.editor.selection_offsets().1.min(doc.text.len());
		let line = doc.text.byte_to_line(head);
		let Some(target) =
			stencil_code::git::step(self.git.hunks(), line, doc.text.len_lines() - 1, back)
		else {
			return false;
		};
		self.goto(ui, doc, doc.text.line_to_byte(target));
		true
	}

	/// Per frame, before layout: replays the document's changes, lands
	/// decoded images, highlights and git hunks, keeps a drag's autoscroll
	/// going and blinks the caret. The overlay follows once the frame is
	/// laid out ([`Self::fit`]). Returns whether more frames are needed.
	pub(crate) fn tick(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		now: f64,
		outbox: &mut Vec<Did>,
	) -> bool {
		let _span = tracing::trace_span!("md_tick").entered();
		let mut more = false;
		if let Some(t) = self.fade
			&& now - t > 150.0
		{
			ui.remove_class(self.root, "mde-enter");
			self.fade = None;
		}
		more |= self.fade.is_some();
		if stencil_code::within(ui, self.root, "pip-moving") {
			// The morph lays the pane out once, at its final size: the
			// text, images, highlights, overlay, marks and the window wait
			// until it lands (then everything is measured again).
			let pull = self.git.pull(doc, now);
			if let Some(at) = pull.wake_at {
				ui.wake_at(at);
			}
			self.dirty = true;
			return more;
		}
		self.show(ui, doc);
		self.place_taken(ui);
		// The count's landings update the bar's label; marks done fading go.
		self.find.pull();
		if self.find.tick(ui, now) {
			self.dirty = true;
		}
		let hooks = hooks(ui, self.root);
		more |= self.kit.tick(ui, self.editor.view_mut(), &hooks);
		for path in self.kit.take_requests() {
			outbox.push(Did::Asset(path));
		}
		if self.editor.dragging()
			&& let Some(at) = self.drag_at
		{
			self
				.editor
				.pointer_move(ui, at.x, at.y, &mut self.kit.views(&hooks));
			more = true;
		}
		self.drain(ui, doc, outbox);
		let shown = &self.editor.state().doc;
		if self.kit.take_folds() || !self.folded.as_ref().is_some_and(|d| d.ptr_eq(shown)) {
			let shown = shown.clone();
			wraps::apply(ui, self.editor.view(), &shown, &mut self.wrapped);
			self.folded = Some(shown);
		}
		more |= chrome::tick(self, ui, now);
		let pull = self.git.pull(doc, now);
		if let Some(at) = pull.wake_at {
			ui.wake_at(at);
		}
		// Landed hunks lay out in the next frame's fit: ask for that frame,
		// or the marks wait for some later input to draw one.
		self.marks_due |= pull.landed;
		more |= pull.landed;
		// A glance hides the overlay: nothing to blink.
		if !stencil_code::within(ui, self.root, "pip-glance") {
			overlay::blink(self, ui, now);
		}
		self.note_summary(doc);
		more
	}

	/// Once the frame is laid out (the host's post-layout pass, `Doc::fit`):
	/// lays the caret, selection, find marks and change marks over the text
	/// where this frame draws it, and steps the caret's glide. Measured in
	/// [`Self::tick`], before layout, they would trail text that a resize
	/// or an animated split reflows by a frame.
	pub fn fit(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		let _span = tracing::trace_span!("md_fit").entered();
		// The morph lays the pane out at its final size once it lands.
		if stencil_code::within(ui, self.root, "pip-moving") {
			return;
		}
		let size = ui.box_size(self.root);
		if self.size != size {
			self.size = size;
			self.dirty = true;
		}
		self.place(ui);
		// Text that moves with no edit (an image landing) takes the overlay
		// with it.
		let laid = ui.layout_revision(self.editor.root());
		if self.laid != laid {
			self.laid = laid;
			self.dirty = true;
		}
		chrome::slash::follow(self, ui);
		chrome::wiki::follow(self, ui);
		self.schedule_a11y(ui, doc, ui.now);
		if self.dirty {
			self.dirty = false;
			self.marks_due = false;
			overlay::update(self, ui);
			// Hunks below an edit shift with it until the next diff lands.
			self.git.follow(doc);
			overlay::update_marks(self, ui, &doc.text);
		} else if std::mem::take(&mut self.marks_due) {
			overlay::update_marks(self, ui, &doc.text);
		}
		// A glance hides the overlay: nothing to glide.
		if !stencil_code::within(ui, self.root, "pip-glance") && overlay::step_caret(self, ui, ui.now)
		{
			let now = ui.now;
			ui.wake_at(now);
		}
	}

	/// Publishes the accessibility window once the selection, the text,
	/// the scroll position and the size have held for [`a11y::A11Y_MS`].
	fn schedule_a11y(&mut self, ui: &mut stencil_ui::Document, doc: &Document, now: f64) {
		let of = (self.editor.state().selection, doc.version, ui.node(self.root).scroll, self.size);
		if self.a11y_of != Some(of) {
			self.a11y_of = Some(of);
			self.a11y_due = now + a11y::A11Y_MS;
		}
		if self.a11y_due > 0.0 && now >= self.a11y_due {
			self.a11y_due = 0.0;
			a11y::publish(self, ui, &doc.text);
		} else if self.a11y_due > now {
			ui.wake_at(self.a11y_due);
		}
	}

	/// An assistive technology selected `anchor..focus` in the window
	/// (byte offsets into its text): the editor's selection.
	fn select_window(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		anchor: usize,
		focus: usize,
		out: &mut Vec<Did>,
	) {
		let (Some(a), Some(h)) = (self.a11y.pos_at(anchor), self.a11y.pos_at(focus)) else {
			return;
		};
		let state = self.editor.state();
		let sel = TreeSelection::between(&state.doc, a, h, None);
		let mut tr = state.tr();
		tr.set_selection(sel);
		let hooks = hooks(ui, self.root);
		self.editor.dispatch(ui, tr, &mut self.kit.views(&hooks));
		self.drain(ui, doc, out);
		self.epoch = ui.now;
		self.dirty = true;
	}
}

/// An image of `path` without alternative text or title.
fn untitled(path: &str) -> Image {
	Image { src: path.to_owned(), alt: String::new(), title: None, tag: None }
}

/// The edits (old range, new length) that took the text from a view's
/// version through `changes`: a single change's own edits, else one edit
/// spanning them all; `None` for a reset (read everything).
fn outside_edits<'a>(
	mut changes: impl Iterator<Item = &'a Change>,
) -> Option<Vec<(Range<usize>, usize)>> {
	let first = changes.next()?;
	let edits = |c: &Change| -> Option<Vec<(Range<usize>, usize)>> {
		match c {
			Change::Edit(cs, _) => Some(
				cs.edits()
					.iter()
					.map(|e| (e.range.clone(), e.text.len()))
					.collect(),
			),
			Change::Append { at, len, .. } => Some(vec![(*at..*at, *len)]),
			Change::Reset => None,
		}
	};
	let mut list = edits(first)?;
	// Several changes: one edit covering them all (`start..old_end` of the
	// first text is `start..new_end` of the latest).
	let mut hull: Option<(usize, usize, usize)> = None;
	for next in changes {
		let (start, old_end, new_end) = match hull {
			Some(h) => h,
			None => hull_of(&list)?,
		};
		let more = edits(next)?;
		let Some((lo, hi, delta)) = span_of(&more) else {
			continue;
		};
		let end = new_end.max(hi);
		let old_end = end - new_end + old_end;
		hull = Some((start.min(lo), old_end, end.saturating_add_signed(delta)));
		list.clear();
	}
	if let Some((start, old_end, new_end)) = hull {
		list = vec![(start..old_end, new_end - start)];
	}
	Some(list)
}

/// The hull of one change's `edits` as (start, old end, new end).
fn hull_of(edits: &[(Range<usize>, usize)]) -> Option<(usize, usize, usize)> {
	let (lo, hi, delta) = span_of(edits)?;
	Some((lo, hi, hi.saturating_add_signed(delta)))
}

/// The first edit's start, the last's end and the length change of
/// `edits`.
fn span_of(edits: &[(Range<usize>, usize)]) -> Option<(usize, usize, isize)> {
	let lo = edits.first()?.0.start;
	let hi = edits.last()?.0.end;
	let delta = edits
		.iter()
		.map(|(r, n)| *n as isize - r.len() as isize)
		.sum();
	Some((lo, hi, delta))
}

/// Whether `node` is a mermaid diagram.
fn is_mermaid(node: &Node) -> bool {
	node.kind() == NodeType::CodeBlock
		&& node
			.attrs()
			.language()
			.is_some_and(|l| l.eq_ignore_ascii_case("mermaid"))
}

/// The slug of heading `node`, as the renderer slugs heading ids
/// ([`anchor::slug`] of the text it draws: raw HTML tags left out).
fn heading_slug(node: &Node) -> String {
	let mut text = String::new();
	for (child, ..) in node.content().iter_offsets() {
		if child.is_text() && !child.marks().has(MarkType::Html) {
			text.push_str(child.text_str());
		}
	}
	anchor::slug(&text)
}

/// The kind of block the selection is in, for the status summary.
fn block_name(doc: &Node, sel: TreeSelection) -> Cow<'static, str> {
	if let Some(node) = sel.selected_node(doc).filter(Node::is_block) {
		return match node.kind() {
			NodeType::CodeBlock if is_mermaid(&node) => stencil_i18n::tr!("markdown_block.diagram"),
			NodeType::CodeBlock | NodeType::FrontMatter => stencil_i18n::tr!("markdown_block.code"),
			NodeType::MathBlock => stencil_i18n::tr!("markdown_block.math"),
			NodeType::HtmlBlock => stencil_i18n::tr!("markdown_block.html"),
			NodeType::HorizontalRule => stencil_i18n::tr!("markdown_block.divider"),
			NodeType::Table => stencil_i18n::tr!("markdown_block.table"),
			NodeType::Heading | NodeType::Paragraph => text_name(&node, None),
			_ => stencil_i18n::tr!("markdown_block.text"),
		};
	}
	let rp = doc.resolve(sel.head());
	let outer = rp.depth().checked_sub(1).map(|d| rp.node(d));
	match rp.parent().kind() {
		NodeType::CodeBlock if is_mermaid(rp.parent()) => stencil_i18n::tr!("markdown_block.diagram"),
		NodeType::CodeBlock | NodeType::FrontMatter => stencil_i18n::tr!("markdown_block.code"),
		NodeType::HtmlBlock => stencil_i18n::tr!("markdown_block.html"),
		NodeType::TableCell | NodeType::TableHeader => stencil_i18n::tr!("markdown_block.table"),
		_ => text_name(rp.parent(), outer),
	}
}

/// The name of textblock `node` in `outer`.
fn text_name(node: &Node, outer: Option<&Node>) -> Cow<'static, str> {
	match node.attrs() {
		Attrs::Heading { level: 1, .. } => return stencil_i18n::tr!("markdown_block.heading_1"),
		Attrs::Heading { level: 2, .. } => return stencil_i18n::tr!("markdown_block.heading_2"),
		Attrs::Heading { level: 3, .. } => return stencil_i18n::tr!("markdown_block.heading_3"),
		Attrs::Heading { .. } => return stencil_i18n::tr!("markdown_block.heading"),
		_ => {},
	}
	match outer.map(|o| (o.kind(), o.attrs())) {
		Some((NodeType::ListItem, Attrs::ListItem { checked: Some(_) })) => {
			stencil_i18n::tr!("markdown_block.to_do")
		},
		Some((NodeType::ListItem, _)) => stencil_i18n::tr!("markdown_block.list_item"),
		Some((NodeType::Blockquote, _)) => stencil_i18n::tr!("markdown_block.quote"),
		Some((NodeType::Callout, _)) => stencil_i18n::tr!("markdown_block.callout"),
		_ => stencil_i18n::tr!("markdown_block.text"),
	}
}

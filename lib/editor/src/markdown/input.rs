//! The editor's input: the scroller's handlers hand key presses, text input
//! and the pointer to [`stencil_markdown::edit::Editor`], the Markdown
//! chords ([`super::keys`]) to
//! [`Editor::run_chord`](stencil_markdown::edit::Editor::run_chord),
//! undo and redo to the document, and the context menu's commands.
//!
//! Every handler re-borrows the editor and its document through
//! [`MarkdownHandle::with`] ([`with`]), catching the editor up with the
//! document first, and gives the borrow back before emitting actions
//! ([`report`]: [`EditorAction`], [`CodeAction::Refused`]).

use stencil_code::{CodeAction, CodePolicy, Document, MenuContext, OpenTarget};
use stencil_math::Vec2;
use stencil_ui::{
	BeforeInput, EditCommand, Event, EventKind, Key, KeyPress, Modifiers, NodeId, PointerButton,
};

use super::{MarkdownEditor, MarkdownHandle, chrome, hooks, keys::Chord};
use crate::host::{EditorAction, EditorPolicy};

/// What a handler did, emitted as actions after the borrow.
pub enum Did {
	/// Nothing.
	Nothing,
	/// The selection moved.
	Moved,
	/// An edit was applied to the document.
	Edited(stencil_textbuf::Transaction),
	/// Refused: read-only.
	Refused,
	/// Open a link (`true`: beside).
	Open(OpenTarget, bool),
	/// Open the note a `[[wikilink]]` names (`true`: beside).
	Wiki(String, bool),
	/// Ask the host for the notes a wikilink can name.
	WikiNotes,
	/// Ask the host for a comment on the selection.
	Comment,
	/// Show the context menu at viewport point.
	Menu(Vec2),
	/// Ask the host policy for a clipboard image.
	PasteImage,
	/// Ask the host policy's picker for an image to insert at the selection
	/// (the slash palette's Image); without a picker, an image whose path
	/// the user types goes in.
	PickImage,
	/// Request an asset from the host.
	Asset(String),
}

/// Runs `f` on `root`'s editor and document, the editor caught up with
/// the document first; the status summary is remade after.
pub fn with<R>(
	ui: &mut stencil_ui::Document,
	root: NodeId,
	f: impl FnOnce(&mut MarkdownEditor, &mut stencil_ui::Document, &mut Document) -> R,
) -> Option<R> {
	MarkdownHandle::from_root(root)
		.with(ui, |ui, ed, doc| {
			let doc = doc?;
			ed.show(ui, doc);
			let r = f(ed, ui, doc);
			chrome::after(ed, ui);
			ed.note_summary(doc);
			Some(r)
		})
		.flatten()
}

/// Undoes (`redo`: redoes) the last edit of `root`'s rendered editor,
/// as ⌘Z does (a phone's Undo in the top bar).
pub fn history_step(ui: &mut stencil_ui::Document, root: NodeId, redo: bool) {
	if let Some(did) = with(ui, root, |ed, ui, doc| ed.history(ui, doc, redo)) {
		report(ui, root, vec![did]);
	}
}

/// Emits the edits in the order the borrowed document committed them.
pub fn report(ui: &mut stencil_ui::Document, root: NodeId, dids: Vec<Did>) {
	for did in dids {
		match did {
			Did::Nothing => {},
			Did::Moved => {
				ui.emit(root, EditorAction::SelectionChanged);
			},
			Did::Edited(tx) => {
				ui.emit(root, EditorAction::Edited(tx));
				ui.emit(root, EditorAction::SelectionSynced);
			},
			Did::Refused => {
				ui.emit(root, CodeAction::Refused);
			},
			Did::Open(target, beside) => {
				let mods = Modifiers { primary: true, alt: beside, ..Modifiers::default() };
				ui.emit(root, EditorAction::Open { target, mods });
			},
			Did::Wiki(target, beside) => {
				ui.emit(root, EditorAction::OpenWiki { target, beside });
			},
			Did::WikiNotes => {
				ui.emit(root, EditorAction::WikiNotes);
			},
			Did::Comment => {
				ui.emit(root, EditorAction::Comment);
			},
			Did::Menu(..) => {},
			Did::PasteImage => {
				if let Some(paste) = ui
					.context::<EditorPolicy>(root)
					.and_then(|p| p.paste_image.clone())
				{
					paste(ui, root);
				}
			},
			Did::PickImage => {
				let picked = ui
					.context::<EditorPolicy>(root)
					.and_then(|p| p.pick_image.clone())
					.is_some_and(|pick| pick(ui, root));
				if !picked
					&& let Some(txs) = with(ui, root, |ed, ui, doc| ed.insert_image(ui, doc, ""))
					&& !txs.is_empty()
				{
					report(ui, root, txs.into_iter().map(Did::Edited).collect());
				}
			},
			Did::Asset(path) => {
				ui.emit(root, EditorAction::Asset(path));
			},
		}
	}
}

/// Attaches the editor's handlers: input to the focus node (`view`, the
/// editor's root), the pointer to the scroller (`root`: a press beside the
/// column lands on its line).
pub fn wire(ui: &mut stencil_ui::Document, root: NodeId, view: NodeId) {
	ui.on_event(root, EventKind::BeforeInput, move |ui, ev| before_input(ui, root, ev));
	ui.on_event(root, EventKind::KeyDown, move |ui, ev| keydown(ui, root, ev));
	ui.on_event(root, EventKind::PointerDown, move |ui, ev| pointerdown(ui, root, ev));
	ui.on_event(root, EventKind::PointerMove, move |ui, ev| pointermove(ui, root, ev));
	ui.on_event(root, EventKind::PointerUp, move |ui, _ev| pointerup(ui, root));
	ui.on_event(root, EventKind::Click, move |ui, ev| tap(ui, root, ev));
	ui.on_event(root, EventKind::PointerLeave, move |ui, _ev| {
		let _ = with(ui, root, |ed, ui, _| chrome::leave(ed, ui));
	});
	ui.on_event(root, EventKind::Scroll, move |ui, _ev| {
		let _ = with(ui, root, |ed, ui, _| {
			chrome::scrolled(ed, ui);
			// The IME window follows the caret.
			ed.dirty = true;
		});
	});
	ui.on_event(view, EventKind::Focus, move |ui, _ev| {
		let _ = with(ui, root, |ed, ui, _| {
			ed.epoch = ui.now;
			ed.dirty = true;
		});
	});
	ui.on_event(view, EventKind::Blur, move |ui, _ev| {
		let mut out = Vec::new();
		let _ = with(ui, root, |ed, ui, doc| {
			let hooks = hooks(ui, root);
			ed.editor.close_math(ui, &mut ed.kit.views(&hooks));
			ed.drain(ui, doc, &mut out);
			ed.dirty = true;
		});
		report(ui, root, out);
	});
	ui.on_event(root, EventKind::DragOver, move |ui, ev| {
		let _ = with(ui, root, |ed, ui, _| chrome::drag_over(ed, ui, ev));
	});
	ui.on_event(root, EventKind::DragLeave, move |ui, _ev| {
		let _ = with(ui, root, |ed, ui, _| chrome::drag_leave(ed, ui));
	});
	ui.on_event(root, EventKind::Drop, move |ui, ev| chrome::drop(ui, root, ev));
}

/// Whether `target` is a field of the chrome (its keys and text are its
/// own).
fn in_field(ui: &stencil_ui::Document, target: NodeId) -> bool {
	ui.closest(target, "input,textarea").is_some()
}

/// Whether `cmd` would change the text.
const fn edits(cmd: EditCommand) -> bool {
	!matches!(
		cmd,
		EditCommand::MoveLeft { .. }
			| EditCommand::MoveRight { .. }
			| EditCommand::MoveWordLeft { .. }
			| EditCommand::MoveWordRight { .. }
			| EditCommand::MoveLineStart { .. }
			| EditCommand::MoveLineEnd { .. }
			| EditCommand::MoveParagraphBackward { .. }
			| EditCommand::MoveParagraphForward { .. }
			| EditCommand::MoveUp { .. }
			| EditCommand::MoveDown { .. }
			| EditCommand::MoveDocStart { .. }
			| EditCommand::MoveDocEnd { .. }
			| EditCommand::PageUp { .. }
			| EditCommand::PageDown { .. }
			| EditCommand::ScrollToStart
			| EditCommand::ScrollToEnd
			| EditCommand::SelectAll
			| EditCommand::Copy
			| EditCommand::Cancel
	)
}

impl MarkdownEditor {
	/// Text input from the edit context: undo and redo are the document's,
	/// a paste without text asks the host for an image, the rest is the
	/// editor's. Whether it was handled.
	pub(super) fn input(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		input: &BeforeInput,
		out: &mut Vec<Did>,
	) -> bool {
		let editable = self.editor.editable() && !doc.read_only();
		match input {
			BeforeInput::Command(EditCommand::Undo) => out.push(self.history(ui, doc, false)),
			BeforeInput::Command(EditCommand::Redo) => out.push(self.history(ui, doc, true)),
			BeforeInput::Paste(text) if text.is_empty() => {
				out.push(if editable {
					Did::PasteImage
				} else {
					Did::Refused
				});
			},
			BeforeInput::Select { anchor, focus } => {
				self.select_window(ui, doc, *anchor, *focus, out);
				return true;
			},
			_ => {
				let edit = match input {
					BeforeInput::Command(cmd) => edits(*cmd),
					_ => true,
				};
				if edit && !editable {
					out.push(Did::Refused);
					return true;
				}
				if let BeforeInput::Command(cmd @ (EditCommand::Copy | EditCommand::Cut)) = input
					&& chrome::clipboard::copy_blocks(self, ui, doc, *cmd == EditCommand::Cut, out)
				{
					return true;
				}
				let hooks = hooks(ui, self.root);
				let handled = self
					.editor
					.before_input(ui, input, &mut self.kit.views(&hooks));
				self.drain(ui, doc, out);
				self.dirty = true;
				return handled;
			},
		}
		self.dirty = true;
		true
	}

	/// A key press: the chrome's menus first, then Esc closes the find bar,
	/// then the editor's keymap. Whether it was handled.
	fn key(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &mut Document,
		press: &KeyPress,
		out: &mut Vec<Did>,
	) -> bool {
		if chrome::key(self, ui, press, out) {
			// What a menu ran on the key (a slash choice) reaches the
			// document.
			self.drain(ui, doc, out);
			self.dirty = true;
			return true;
		}
		if press.key == Key::Escape && press.mods == Modifiers::default() && self.find.is_open() {
			self.close_find(ui);
			return true;
		}
		let hooks = hooks(ui, self.root);
		let handled = self.editor.key_down(ui, press, &mut self.kit.views(&hooks));
		self.drain(ui, doc, out);
		if handled {
			self.dirty = true;
		}
		handled
	}
}

/// `BeforeInput`: typing, composition, commands, paste.
fn before_input(ui: &mut stencil_ui::Document, root: NodeId, ev: &mut Event) {
	if in_field(ui, ev.target) {
		return;
	}
	let Some(input) = ev.before_input.take() else {
		return;
	};
	let mut out = Vec::new();
	let handled = with(ui, root, |ed, ui, doc| ed.input(ui, doc, &input, &mut out));
	if handled == Some(true) {
		ev.prevent();
	} else {
		ev.before_input = Some(input);
	}
	report(ui, root, out);
}

/// Key presses: the host's own keys stay the host's; Markdown chords and
/// the editor's keymap act before the text system's commands.
fn keydown(ui: &mut stencil_ui::Document, root: NodeId, ev: &mut Event) {
	let Some(press) = ev.key_press() else {
		return;
	};
	let keeps = ui
		.context::<CodePolicy>(root)
		.and_then(|p| p.keeps.clone())
		.is_some_and(|f| f(ui, root, &press));
	if keeps || in_field(ui, ev.target) {
		return;
	}
	if let Some(chord) = ui
		.context::<EditorPolicy>(root)
		.and_then(|p| (p.markdown_chord)(ui, root, &press))
		&& run_chord(ui, root, chord)
	{
		ev.prevent();
		return;
	}
	// Find's keys are the code view's (⌘F, ⌘G / ⇧⌘G).
	if let Some(chord) = ui
		.context::<CodePolicy>(root)
		.and_then(|p| (p.chord)(ui, root, &press))
		&& super::find_chord(ui, root, chord)
	{
		ev.prevent();
		return;
	}
	let mut out = Vec::new();
	if with(ui, root, |ed, ui, doc| ed.key(ui, doc, &press, &mut out)) == Some(true) {
		ev.prevent();
	}
	report(ui, root, out);
}

/// The key strip's ⇥ (`out`: ⇤) on `root`: Tab (⇧Tab) as a hardware
/// keyboard presses it, so it nests (lifts) the list item at the caret, or
/// moves to the next (previous) table cell; a read-only document refuses it.
pub fn indent(ui: &mut stencil_ui::Document, root: NodeId, out: bool) {
	let press = KeyPress::new(Key::Tab, Modifiers { shift: out, ..Modifiers::default() });
	let mut dids = Vec::new();
	let _ = with(ui, root, |ed, ui, doc| {
		if ed.editor.editable() {
			ed.key(ui, doc, &press, &mut dids);
		} else {
			dids.push(Did::Refused);
		}
	});
	report(ui, root, dids);
}

/// Runs a Markdown chord, returning whether the selection accepts it
/// (⌘D duplicates only in block selection, else the key stays the
/// host's).
pub fn run_chord(ui: &mut stencil_ui::Document, root: NodeId, chord: Chord) -> bool {
	let mut out = Vec::new();
	let ran = with(ui, root, |ed, ui, doc| {
		let state = ed.editor.state();
		if chord == Chord::Duplicate
			&& stencil_markdown::edit::commands::blocks::block_selection(&state.doc, state.selection)
				.is_none()
		{
			return false;
		}
		if !ed.editor.editable() && !matches!(chord, Chord::ExtendBlocks(_) | Chord::Link) {
			out.push(Did::Refused);
			return true;
		}
		let hooks = hooks(ui, root);
		let ran = ed
			.editor
			.run_chord(ui, chord.id(), &mut ed.kit.views(&hooks));
		ed.drain(ui, doc, &mut out);
		ed.dirty = true;
		ran
	});
	report(ui, root, out);
	ran == Some(true)
}

/// A press ([`press`]), taken unless a finger's: its primary press waits
/// for the tap ([`tap`]), so a pan from it scrolls the document and a long
/// press opens the context menu instead of selecting as it goes.
fn pointerdown(ui: &mut stencil_ui::Document, root: NodeId, ev: &mut Event) {
	if ui.direct(ev.pointer) && ev.button == PointerButton::Primary {
		// Focus stays where it is: scrolling brings up no keyboard.
		ev.keep_focus();
		return;
	}
	if press(ui, root, ev) {
		ev.prevent();
	}
}

/// A finger's tap: the primary press it held back ([`pointerdown`]).
fn tap(ui: &mut stencil_ui::Document, root: NodeId, ev: &Event) {
	if ui.direct(ev.pointer) {
		press(ui, root, ev);
	}
}

/// Primary press: the editor's (caret, words, blocks, atoms, task boxes,
/// ⌘-click links, the margin); a link opens on any click while read-only;
/// secondary: the context menu, after a finger's long press selected the
/// word under it. Whether the editor took the press.
fn press(ui: &mut stencil_ui::Document, root: NodeId, ev: &Event) -> bool {
	let (x, y, button, clicks, mods, target) =
		(ev.x, ev.y, ev.button, ev.clicks, ev.mods, ev.target);
	if !matches!(button, PointerButton::Primary | PointerButton::Secondary) {
		return false;
	}
	let touch = ui.direct(ev.pointer);
	let adds_languages = ui
		.context::<EditorPolicy>(root)
		.is_some_and(|p| p.adds_languages);
	let mut out = Vec::new();
	let took = with(ui, root, |ed, ui, doc| {
		// Kit's buttons (figures' Copy and Open) and the chrome take their
		// own presses.
		if ui.closest(target, "button,input,textarea").is_some()
			|| chrome::press(ed, ui, target, adds_languages)
		{
			return false;
		}
		if button == PointerButton::Primary && !ed.editor.editable() {
			if let Some(t) = link_target(ui, target) {
				out.push(Did::Open(t, mods.alt));
				return true;
			}
			if let Some(note) = ed.editor.wikilink_at(ui, target) {
				out.push(Did::Wiki(note, mods.alt));
				return true;
			}
		}
		// Beside the column (its padding, the scroller's sides) a press
		// lands on the line there; left of the text it selects blocks.
		let r = ui.rect_now(ed.editor.root()).raw();
		let x = if x > r.x { x.min(r.x + r.w - 1.0) } else { x };
		let y = y.clamp(r.y + 1.0, (r.y + r.h - 1.0).max(r.y + 1.0));
		let hooks = hooks(ui, root);
		let views = &mut ed.kit.views(&hooks);
		if touch && button == PointerButton::Secondary {
			ed.editor.select_word_at(ui, x, y, views);
		}
		let took = ed
			.editor
			.pointer_down(ui, x, y, button, clicks, mods, views);
		ed.drain(ui, doc, &mut out);
		if ed.editor.dragging() {
			// A tap's press is over: no drag follows it.
			if touch {
				ed.editor.pointer_up();
			} else {
				ed.drag_at = Some(Vec2::new(x, y));
				ui.set_pointer_capture(ed.root);
			}
		}
		ed.epoch = ui.now;
		ed.dirty = true;
		took
	});
	for did in &mut out {
		if let Did::Menu(pos) = *did {
			let at = MarkdownHandle::from_root(root).with_view(ui, |ui, ed| MenuContext::Text {
				selection: !ed.editor.state().selection.empty(),
				target:    link_target(ui, target),
				read_only: !ed.editor.editable(),
				block:     ed.chrome.clipboard.menu.block.is_some(),
				diagram:   ed.chrome.clipboard.menu.diagram.is_some(),
			});
			if let Some(at) = at {
				ui.emit(root, EditorAction::Menu { x: pos.x, y: pos.y, at });
			}
			*did = Did::Nothing;
		}
	}
	report(ui, root, out);
	took == Some(true)
}

/// Pointer moves: a drag extends the selection; otherwise the chrome's
/// hover affordances.
fn pointermove(ui: &mut stencil_ui::Document, root: NodeId, ev: &Event) {
	let (x, y, target) = (ev.x, ev.y, ev.target);
	let mut out = Vec::new();
	let _ = with(ui, root, |ed, ui, doc| {
		if !ed.editor.dragging() {
			chrome::hover(ed, ui, x, y, target);
			return;
		}
		ed.drag_at = Some(Vec2::new(x, y));
		let hooks = hooks(ui, root);
		ed.editor.pointer_move(ui, x, y, &mut ed.kit.views(&hooks));
		ed.drain(ui, doc, &mut out);
		ed.dirty = true;
	});
	report(ui, root, out);
}

/// Release: ends a drag.
fn pointerup(ui: &mut stencil_ui::Document, root: NodeId) {
	let _ = with(ui, root, |ed, ui, _| {
		if ed.editor.pointer_up() {
			ui.release_pointer_capture();
		}
		ed.drag_at = None;
	});
}

/// The link target under `node`, if any.
fn link_target(ui: &stencil_ui::Document, node: NodeId) -> Option<OpenTarget> {
	let a = ui.closest(node, "a")?;
	let href = ui.attr(a, "href")?.text()?.into_owned();
	Some(target_of(&href))
}

/// What a link's href asks to open: `#slug` in this document, a URL, or a
/// path relative to the document, at a line (`#L12`) or at the heading its
/// fragment names (`guide.md#setup`).
pub fn target_of(href: &str) -> OpenTarget {
	if let Some(slug) = href.strip_prefix('#') {
		return OpenTarget::Anchor(slug.to_owned());
	}
	if crate::file::has_scheme(href) {
		return OpenTarget::Url(href.to_owned());
	}
	let (path, line, col) = crate::file::path_link(href);
	let fragment = href
		.split_once('#')
		.map(|(_, f)| f)
		.filter(|f| !f.is_empty() && line.is_none())
		.map(str::to_owned);
	OpenTarget::Path { path, line, col, fragment }
}

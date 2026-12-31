//! Native editing in a program's composer (Settings › Terminal › Native
//! composer editing): the program keeps the text, Tern keeps a selection
//! over it as a text field would (`tern_surface::kinds::editing`).
//!
//! Keys reach here before the program: a focused grid leaves the ones
//! [`Keys::takes`] claims to the app (`TermPolicy::keeps`), whose keydown runs
//! them ([`key`]); text typed or pasted over a selection comes through
//! `TermPolicy::take_text` ([`insert`]); `edit.*` keybinds run [`run`]. A
//! change to the text or caret goes to the program as one `edit` event,
//! written to the pty at once so it stays in order with the keys around it.
//! Only a program that applies that event (its `hello` lists `edit`) gets a
//! native selection; another keeps every key.
//!
//! On Apple keyboards:
//!
//! | Keys | |
//! | --- | --- |
//! | ⇧ ←/→, ⇧⌥ ←/→ or ⇧⌃ ←/→ (word), ⇧⌘ ←/→ or ⇧Home/End (line) | extend the selection |
//! | ⇧ ↑/↓ (visual line), ⇧⌥ ↑/↓ (paragraph), ⇧⌘ ↑/↓ (text) | extend the selection |
//! | ↑/↓ | the drawn line above or below (the program wraps at its own width); on the first or last line, and while a list is open at the caret, the program's |
//! | ⌥↑/⌥↓ | the paragraph's start or end; already there, the one before's or after's; at the text's start or end, the program's |
//! | ⌘←/⌘→, Home/End | the drawn line's start or end |
//! | ⌘↑/⌘↓ | the text's start or end; already there, the previous or next prompt |
//! | ⌘A | select all |
//! | ⌘C, ⌘X or ⌃X | copy, cut the selection |
//! | ⌃V | paste, for a program that reads pastes itself ([`reads_pastes`]) |
//! | ⌘Z or ⌃Z | undo |
//! | ⇧↩ | in an ordered Markdown list item, start the next one, or end the list on an empty one; elsewhere the program's |
//! | ←/→/↑/↓ … , ⌫, ⌦, typing, pasting | collapse, delete or replace the selection |
//!
//! On PC keyboards (Windows, Linux), as their text fields have it:
//!
//! | Keys | |
//! | --- | --- |
//! | Shift+←/→, Ctrl+Shift+←/→ (word), Shift+Home/End (line), Ctrl+Shift+Home/End (text) | extend the selection |
//! | Shift+↑/↓ (visual line) | extend the selection |
//! | ↑/↓ | as on Apple keyboards |
//! | Home/End, Ctrl+Home/End | the drawn line's or the text's start or end |
//! | Ctrl+A | select all |
//! | Ctrl+C, Ctrl+X | copy, cut the selection |
//! | Ctrl+V | paste over the selection, as Edit › Paste does |
//! | Ctrl+Z | undo |
//! | Shift+Enter | as ⇧↩ on Apple keyboards |
//! | ←/→/↑/↓ …, Backspace, Delete (Ctrl: word), typing, pasting | collapse, delete or replace the selection |
//!
//! An open picker's search (omp's Switch Model, the session list) is the
//! program's too: ⌘A or Ctrl+A selects its whole query, as a search field
//! does; typing then replaces it, ⌫ or ⌘X/Ctrl+X clears it (the picker's
//! `clear` action) and ⌘C/Ctrl+C copies it ([`tern_surface::View::edit`]).
//!
//! Alt and the Windows/Super key chords stay the program's and the app's. A
//! Mac with Ctrl and ⌘ swapped keeps the Mac's Option keys, which PCs leave
//! unbound in text (⌥↓ to a paragraph's end).
//!
//! A key unbound on purpose in `keybinds` (`"ctrl+v": []`) is never the
//! composer's: it reaches the program, which then handles it itself.
//!
//! Ctrl+V (⌃V on Apple keyboards, Claude Code's image paste key) in a pane
//! whose program reads pastes itself (mode 5522: omp, Tern's agent chats)
//! pastes the clipboard with or without a selection, as a paste event with
//! its images and files ([`reads_pastes`]): such a program reads no
//! clipboard of its own (Tern's agent chats), or another machine's.
//!
//! Without a selection only the selecting keys, the drawn-line moves, the
//! moves to the text's start or end and ⇧↩ in a list item are Tern's; the rest
//! stay the program's (its word moves, ⌃X, and on
//! PCs Ctrl+C, Ctrl+V and Ctrl+Backspace), and so does every key while it edits
//! in Vim mode or when the composer is empty. On Apple keyboards ⌃A stays the
//! program's line start; `"ctrl+a": "edit.select_all"` in `keybinds` makes it
//! select all.
//!
//! Undo is the exception: ⌘Z or ⌃Z (Ctrl+Z) undoes with or without a
//! selection, in an empty composer too (a cleared draft comes back), as an
//! `undo` event that runs the program's own history, instead of reaching
//! the program as the suspend key (⌃Z) or reopening a closed note (⌘Z). A
//! program whose `hello` lacks `undo`, Vim mode and the setting off leave
//! ⌃Z the program's. Redo has no event: the program keeps its own keys for
//! it.
//!
//! The host's text system (a phone keyboard's suggestions and
//! autocorrection, `UIKit`'s caret, handles and edit menu) reads the
//! composer as the text of the grid's input field ([`publish`]): the text
//! and caret the program will show once it reads the input sent to it,
//! predicted from the typing and ⌫ written to it ([`sending`]) and the
//! `edit` events, the selection and the lines drawn. Its selection
//! requests move the caret or select ([`select`]); its text and keys then
//! arrive as typing does, and its edit menu's Copy, Cut and Select All
//! run here.
//!
//! The typing predicted draws at the composer's caret at once, so a
//! program still starting or busy shows it before reading it, however long
//! that takes; the keys still reach the program as they are typed, in order
//! (a Return after the text it sends). An arrow, a paste or another key
//! only the program knows the effect of leaves it drawn until the program
//! answers; Return, which sends it, does not.
//!
//! A hibernated pane's composer ([`Pane::hibernated`]) edits here with no
//! program at all: typing, pastes, deletes, moves and undo apply to its
//! draft at once ([`tern_surface::View::edit`]), which its screen keeps
//! ([`keep_draft`]) and the woken program takes over
//! during the session poll. Typing starts the wake under the
//! Wake on type setting; `/` and `@` (the program's
//! commands and mentions), a plain Return (sent once it runs, ⇧ or ⌥
//! Return break the line here) and every key that goes on to the program
//! (↑ at an empty draft, Escape, ⌃ chords) wake it, its daemon holding
//! those keys until it runs. Scrolling, selecting, copying, Find and
//! resizing never wake it.

use stencil_term::{
	Key as TermKey, Mods,
	surface::{Kind, part},
};
use stencil_termview::{Keyboard, Sending};
use stencil_ui::{EditCommand, Key, KeyPress, Modifiers};
use tern_surface::{EditOp, EditSent, kinds::editing::byte_to_utf16};

use super::Tern;
use crate::session::{Pane, WakeInput};

/// The text-field command `key` with `m` is on `keyboard`, for the keys the
/// composer may take ([`apple_command`], [`pc_command`]).
const fn command(keyboard: Keyboard, key: Key, m: Modifiers) -> Option<EditCommand> {
	match keyboard {
		Keyboard::Swapped if m.alt && !m.primary && !m.secondary => apple_command(key, m),
		_ if keyboard.is_pc() => pc_command(key, m),
		_ => apple_command(key, m),
	}
}

/// [`command`] on PC keyboards, whose hosts report Ctrl as `primary` and the
/// Windows or Super key as `secondary`: Windows' and GTK's text-field bindings,
/// Ctrl moving and deleting by word, never with Alt (the program's word
/// moves, Tern's split resizing) or the Windows/Super key (the app's).
const fn pc_command(key: Key, m: Modifiers) -> Option<EditCommand> {
	use EditCommand as E;
	let (extend, word) = (m.shift, m.primary);
	if m.secondary || m.alt {
		return None;
	}
	Some(match key {
		Key::Left if word => E::MoveWordLeft { extend },
		Key::Left => E::MoveLeft { extend },
		Key::Right if word => E::MoveWordRight { extend },
		Key::Right => E::MoveRight { extend },
		Key::Up if !word => E::MoveUp { extend },
		Key::Down if !word => E::MoveDown { extend },
		Key::Home if word => E::MoveDocStart { extend },
		Key::Home => E::MoveLineStart { extend },
		Key::End if word => E::MoveDocEnd { extend },
		Key::End => E::MoveLineEnd { extend },
		Key::Backspace if word => E::DeleteWordBackward,
		Key::Backspace => E::DeleteBackward,
		Key::Delete if word => E::DeleteWordForward,
		Key::Delete => E::DeleteForward,
		Key::Enter if m.shift && !word => E::InsertNewline,
		Key::Char('a' | 'A') if word && !m.shift => E::SelectAll,
		Key::Char('c' | 'C') if word && !m.shift => E::Copy,
		Key::Char('x' | 'X') if word && !m.shift => E::Cut,
		// ⌘V is the Edit menu's on Apple keyboards; PCs send Ctrl+V to the
		// program unless it pastes over a selection.
		Key::Char('v' | 'V') if word && !m.shift => E::Paste,
		Key::Char('z' | 'Z') if word && !m.shift => E::Undo,
		_ => return None,
	})
}

/// [`command`] on Apple keyboards: macOS bindings, never with ⌥⌘ (pane
/// focus and moves) or ⌃, the program's control keys, but for the
/// selecting ⇧⌃←/→ beside the program's ⌃←/→ word moves, cut on ⌃X and
/// undo on ⌃Z (the suspend key a shell would stop the program with).
const fn apple_command(key: Key, m: Modifiers) -> Option<EditCommand> {
	use EditCommand as E;
	let extend = m.shift;
	if m.primary && m.alt {
		return None;
	}
	if m.secondary {
		if m.primary || m.alt {
			return None;
		}
		return match key {
			Key::Left => Some(E::MoveWordLeft { extend }),
			Key::Right => Some(E::MoveWordRight { extend }),
			Key::Char('x' | 'X') if !m.shift => Some(E::Cut),
			Key::Char('z' | 'Z') if !m.shift => Some(E::Undo),
			_ => None,
		};
	}
	Some(match key {
		Key::Left if m.primary => E::MoveLineStart { extend },
		Key::Left if m.alt => E::MoveWordLeft { extend },
		Key::Left => E::MoveLeft { extend },
		Key::Right if m.primary => E::MoveLineEnd { extend },
		Key::Right if m.alt => E::MoveWordRight { extend },
		Key::Right => E::MoveRight { extend },
		Key::Up if m.primary => E::MoveDocStart { extend },
		Key::Up if m.alt => E::MoveParagraphBackward { extend },
		Key::Up => E::MoveUp { extend },
		Key::Down if m.primary => E::MoveDocEnd { extend },
		Key::Down if m.alt => E::MoveParagraphForward { extend },
		Key::Down => E::MoveDown { extend },
		Key::Home => E::MoveLineStart { extend },
		Key::End => E::MoveLineEnd { extend },
		Key::Backspace if m.primary => E::DeleteToLineStart,
		Key::Backspace if m.alt => E::DeleteWordBackward,
		Key::Backspace => E::DeleteBackward,
		Key::Delete if m.primary => E::DeleteToLineEnd,
		Key::Delete if m.alt => E::DeleteWordForward,
		Key::Delete => E::DeleteForward,
		Key::Enter if m.shift && !m.primary && !m.alt => E::InsertNewline,
		Key::Char('a' | 'A') if m.primary && !m.shift => E::SelectAll,
		Key::Char('c' | 'C') if m.primary && !m.shift => E::Copy,
		Key::Char('x' | 'X') if m.primary && !m.shift => E::Cut,
		Key::Char('z' | 'Z') if m.primary && !m.shift => E::Undo,
		_ => return None,
	})
}

/// The pane whose grid has keyboard focus, and whether the IME is still
/// composing in it.
fn grid_focus(app: &Tern) -> Option<(u64, bool)> {
	let input = app
		.ui
		.focused()
		.filter(|&n| app.ui.has_class(n, "tv-input"))?;
	Some((app.session.focus_id()?, app.ui.node(input).input().preedit().is_some()))
}

/// The pane whose grid has keyboard focus, when it is the focused pane and
/// no IME composition is open (its keys are the input method's).
pub(super) fn focused_grid(app: &Tern) -> Option<u64> {
	let (id, composing) = grid_focus(app)?;
	(!composing).then_some(id)
}

/// The text-field command `press` is on `keyboard`, its letter read as its
/// US key on a non-Latin layout or input source ([`KeyPress::latin_key`]:
/// ⌘C typing Hangul `ㅊ` or Cyrillic `с` still copies).
pub(super) fn press_command(keyboard: Keyboard, press: &KeyPress) -> Option<EditCommand> {
	command(keyboard, press.latin_key(), press.mods)
}

/// Whether `press` is ⌃V on an Apple keyboard: the paste key of a program
/// that reads pastes itself ([`reads_pastes`]); PCs have Ctrl+V in
/// [`pc_command`].
fn apple_paste(keyboard: Keyboard, press: &KeyPress) -> bool {
	let m = press.mods;
	!keyboard.is_pc()
		&& matches!(press.latin_key(), Key::Char('v' | 'V'))
		&& m.secondary
		&& !(m.primary || m.alt || m.shift)
}

/// Every command [`command`] maps a key to, with and without ⇧ extending
/// the selection.
const fn commands(extend: bool) -> [EditCommand; 12] {
	use EditCommand as E;
	[
		E::MoveLeft { extend },
		E::MoveRight { extend },
		E::MoveUp { extend },
		E::MoveDown { extend },
		E::MoveWordLeft { extend },
		E::MoveWordRight { extend },
		E::MoveLineStart { extend },
		E::MoveLineEnd { extend },
		E::MoveDocStart { extend },
		E::MoveDocEnd { extend },
		E::MoveParagraphBackward { extend },
		E::MoveParagraphForward { extend },
	]
}

/// What the focused composer takes from the keys and the text typed, as it
/// stands for the next input: read during dispatch, before the grid sends
/// either to the program (`keys::publish`).
pub(super) struct Keys {
	keyboard: Keyboard,
	/// The commands it applies now ([`applies`]).
	takes:    Vec<EditCommand>,
	/// Its program reads pastes itself ([`reads_pastes`]).
	pastes:   bool,
	/// Typed text goes over its selection ([`insert`]).
	inserts:  bool,
	/// Its pane sleeps ([`Pane::hibernated`]) and its draft edits here: a
	/// Return is the composer's ([`sleeping_return`]).
	sleeps:   bool,
	/// `keybinds` give ⇧↩ an action, which comes before the composer's.
	bound:    bool,
}

impl Keys {
	/// The focused composer's keys now.
	pub(super) fn of(app: &mut Tern) -> Self {
		use EditCommand as E;
		let keyboard = app.session.settings.keyboard();
		let idle = Self {
			keyboard,
			takes: Vec::new(),
			pastes: false,
			inserts: false,
			sleeps: false,
			bound: false,
		};
		let Some((id, composing)) = grid_focus(app) else {
			return idle;
		};
		let view = grid_view(app, id);
		let inserts = view.is_some_and(|v| v.accepts(&app.ui, EditOp::Insert("")));
		if composing {
			// Keep the keys with the IME, but keep routing its committed
			// text to the composer. The input field clears the marked
			// text before delivering Input, without publishing keys again.
			return Self { inserts, ..idle };
		}
		// Paste follows typing ([`applies`]), below.
		let edits = [
			E::DeleteBackward,
			E::DeleteForward,
			E::DeleteWordBackward,
			E::DeleteWordForward,
			E::DeleteToLineStart,
			E::DeleteToLineEnd,
			E::SelectAll,
			E::Copy,
			E::Cut,
			E::Undo,
			E::InsertNewline,
		];
		let pastes = reads_pastes(app);
		let mut takes = view.map_or_default(|v| {
			v.accepted(
				&app.ui,
				commands(false)
					.into_iter()
					.chain(commands(true))
					.chain(edits),
			)
		});
		if inserts || pastes {
			takes.push(E::Paste);
		}
		let line_break = KeyPress::new(Key::Enter, Modifiers { shift: true, ..Modifiers::default() });
		if takes.contains(&E::InsertNewline) && !breaks_lines(app, id, &line_break) {
			takes.retain(|&c| c != E::InsertNewline);
		}
		let bound = super::keys::bound(app, &line_break);
		Self { keyboard, takes, pastes, inserts, sleeps: inserts && sleeping(app, id), bound }
	}

	/// Whether the focused composer takes `press` from the program, as it
	/// stood: its editing commands that apply, ⌃V for a program that
	/// reads pastes itself, and a sleeping pane's Return.
	pub(super) fn takes(&self, press: &KeyPress) -> bool {
		((press_command(self.keyboard, press).is_some_and(|c| self.takes.contains(&c))
			|| (apple_paste(self.keyboard, press) && self.pastes))
			&& !super::keys::unbound(press))
			|| (self.sleeps && is_return(press) && !(self.bound && is_shift_return(press)))
	}

	/// Whether typed text goes over its selection ([`insert`]).
	pub(super) const fn inserts(&self) -> bool {
		self.inserts
	}

	/// Whether text-editing command `command` applies to the focused composer
	/// now ([`applies`]), read from the commands [`Self::of`] already checked.
	pub(super) fn applies_command(&self, command: EditCommand) -> bool {
		self.takes.contains(&command)
	}
}

/// Whether text-editing command `command` applies to the focused composer
/// now: a paste, as typing does, only over a selection (or for a program
/// that reads pastes, [`reads_pastes`]).
pub fn applies(app: &Tern, command: EditCommand) -> bool {
	match command {
		EditCommand::Paste => accepts(app, EditOp::Insert("")) || reads_pastes(app),
		command => accepts(app, EditOp::Command(command)),
	}
}

/// Whether the focused grid's program reads pastes itself (mode 5522, as
/// omp and Tern's agent chats do): its paste key (Ctrl+V, ⌃V) pastes from
/// the window, as a paste event with images and files. Such a program
/// reads no clipboard of its own, or another machine's.
fn reads_pastes(app: &Tern) -> bool {
	focused_grid(app).is_some_and(|id| {
		app.session
			.pane(id)
			.and_then(|p| p.term.as_ref())
			.is_some_and(|t| t.with_screen_summary(|s| s.paste_events))
	})
}

/// Whether native editing applies `op` to the focused pane's composer.
pub fn accepts(app: &Tern, op: EditOp<'_>) -> bool {
	focused_grid(app)
		.and_then(|id| grid_view(app, id))
		.is_some_and(|v| v.accepts(&app.ui, op))
}

/// The surface view the grid's keys edit: its live surface's, or a
/// sleeping pane's session surface's ([`super::surface::Views::editing`]);
/// none once a key went to the program ([`local_editing`]).
fn grid_view(app: &Tern, id: u64) -> Option<&tern_surface::View> {
	let term = app
		.session
		.pane(id)
		.filter(|p| local_editing(p))?
		.term
		.as_ref()?;
	app.stage.surfaces(id)?.editing(term)
}

/// Whether `press`, a line break, may edit pane `id`'s composer: `keybinds`
/// give it no action there, and no input waits that it would overtake (a
/// Return its starting agent does not take yet, [`hold`]).
fn breaks_lines(app: &mut Tern, id: u64, press: &KeyPress) -> bool {
	!super::keys::bound(app, press)
		&& !app.stage.grid(&app.ui, id).is_some_and(|grid| grid.holds())
		&& hold(app, id) == Hold::Nothing
}

/// Runs `press` in the focused composer; false when it is not the
/// composer's.
pub fn key(app: &mut Tern, press: &KeyPress) -> bool {
	if super::keys::unbound(press) {
		return false;
	}
	if let Some(taken) = sleeping_return(app, press) {
		return taken;
	}
	let keyboard = app.session.settings.keyboard();
	match press_command(keyboard, press) {
		Some(EditCommand::InsertNewline)
			if !focused_grid(app).is_some_and(|id| breaks_lines(app, id, press)) =>
		{
			false
		},
		Some(command) => run(app, command),
		None => apple_paste(keyboard, press) && reads_pastes(app) && run(app, EditCommand::Paste),
	}
}

/// Runs text-editing command `command` in the focused composer (a key or
/// an `edit.*` keybind); false when it does not apply there. A paste reads
/// the clipboard first: the window pastes it over the selection as Edit ›
/// Paste does (`Doc::sync`, `composer::insert`).
pub fn run(app: &mut Tern, command: EditCommand) -> bool {
	if command != EditCommand::Paste {
		return apply(app, EditOp::Command(command));
	}
	if !applies(app, command) {
		return false;
	}
	app.input.paste = Some(super::Paste::Pane);
	true
}

/// Puts `text` (typed, committed by an IME or pasted) over the focused
/// composer's selection; false when there is none.
pub fn insert(app: &mut Tern, text: &str) -> bool {
	apply(app, EditOp::Insert(text))
}

/// After a forwarded key only the program knows what is in the editor.
fn local_editing(pane: &Pane) -> bool {
	if pane.handing_over() {
		return pane
			.term
			.as_ref()
			.is_some_and(|term| !term.deferring_input());
	}
	!pane.wake_input.as_ref().is_some_and(|q| q.forwarding())
}

/// Whether pane `id` sleeps ([`Pane::hibernated`]).
fn sleeping(app: &Tern, id: u64) -> bool {
	app.session.pane(id).is_some_and(|p| p.hibernated)
}

/// Whether `press` is a Return, bare or with ⇧ or ⌥ (a line break).
const fn is_return(press: &KeyPress) -> bool {
	matches!(press.key, Key::Enter) && !press.mods.primary && !press.mods.secondary
}

/// Whether `press` is ⇧↩ and no other modifier.
const fn is_shift_return(press: &KeyPress) -> bool {
	is_return(press) && press.mods.shift && !press.mods.alt
}

/// A Return in a sleeping pane's composer ([`Keys::takes`]): a bare one
/// keeps the draft and wakes the pane, which sends it once its program runs
/// in order with other submissions; ⇧ or ⌥ breaks the line here. `None`
/// for any other key, a ⇧↩ `keybinds` give an action, or a pane awake or
/// without a composer.
fn sleeping_return(app: &mut Tern, press: &KeyPress) -> Option<bool> {
	if !is_return(press) || (is_shift_return(press) && super::keys::bound(app, press)) {
		return None;
	}
	let id = focused_grid(app).filter(|&id| sleeping(app, id))?;
	if !accepts(app, EditOp::Insert("")) {
		return None;
	}
	if press.mods.shift || press.mods.alt {
		let continued = !press.mods.alt && apply(app, EditOp::Command(EditCommand::InsertNewline));
		return Some(continued || apply(app, EditOp::Insert("\n")));
	}
	let pane = app.session.pane_mut(id)?;
	let term = pane.term.as_mut()?;
	let views = app.stage.surfaces_only_mut(id)?;
	let draft = views.keep_draft(&app.ui, term)?;
	// ACP keeps nonempty whitespace. Keep editing that draft here too:
	// replay expects an empty editor after each submission. A composer
	// with attachments cannot hibernate.
	let submit = term.screen().surfaces().active_inline()?.id() != "acp"
		|| draft.text.is_empty()
		|| !draft.text.trim().is_empty();
	if submit && !views.redraft(&mut app.ui, term, &draft.node, "", 0, 0) {
		return None;
	}
	pane.wake_queue().push(WakeInput::Draft {
		node: draft.node,
		text: draft.text,
		cursor: draft.cursor,
		decor: draft.decor,
		submit,
	});
	app.session.wake_pane(id);
	publish(app);
	super::keys::publish(app);
	app.render();
	Some(true)
}

/// Keeps sleeping pane `id`'s composer draft as edited here on its screen
/// and for its wake, starting it when `wake`. Nothing for a pane awake.
pub(super) fn keep_draft(app: &mut Tern, id: u64, wake: bool) {
	let Tern { ui, session, stage, .. } = app;
	let Some(pane) = session.pane_mut(id).filter(|p| p.hibernated) else {
		return;
	};
	if let Some(term) = pane.term.as_mut()
		&& let Some(draft) = stage.surfaces(id).and_then(|v| v.keep_draft(ui, term))
	{
		pane.wake_queue().push(WakeInput::Draft {
			node:   draft.node,
			text:   draft.text,
			cursor: draft.cursor,
			decor:  draft.decor,
			submit: false,
		});
	}
	if wake {
		session.wake_pane(id);
	}
}

/// Whether `op` changes a sleeping composer's text (typing, pasting,
/// deleting, cutting, undoing), which wakes its pane under Wake on type;
/// moves and selections never do.
const fn changes_text(op: EditOp<'_>) -> bool {
	use EditCommand as E;
	matches!(
		op,
		EditOp::Insert(_)
			| EditOp::Command(
				E::DeleteBackward
					| E::DeleteForward
					| E::DeleteWordBackward
					| E::DeleteWordForward
					| E::DeleteToLineStart
					| E::DeleteToLineEnd
					| E::Cut
					| E::Undo
					| E::InsertNewline
			)
	)
}

/// Shows the focused pane's surface field to the host's text system: its
/// grid's input reports the live surface's focused editor
/// ([`tern_surface::View::host_text`]) while the grid has the keys and
/// sits at that editor, docked or not, and native editing applies to it;
/// otherwise its own value. Runs after every frame and every change the
/// composer hears of here, so the host reads it as it is.
pub fn publish(app: &mut Tern) {
	let pane = app.session.focus_id();
	if let Some(old) = app.input.host_text.filter(|&old| Some(old) != pane) {
		show(app, old, false);
	}
	app.input.host_text = pane.filter(|&id| show(app, id, true));
}

/// Publishes pane `id`'s composer while `shown` ([`publish`]), else takes
/// it back; whether the field now reports it.
fn show(app: &mut Tern, id: u64, shown: bool) -> bool {
	let Tern { ui, session, stage, .. } = app;
	let Some(handle) = stage.grid_handle(id) else {
		return false;
	};
	let Some((input, at_field)) = handle.get(ui).map(|g| (g.input(), g.at_surface_field())) else {
		return false;
	};
	let shown = shown && at_field && ui.focused() == Some(input);
	let text = stage
		.surfaces_only_mut(id)
		.zip(session.pane(id).and_then(|p| p.term.as_ref()))
		.and_then(|(views, term)| views.host_text(ui, term, shown));
	let published = text.is_some();
	ui.set_host_text(input, text);
	published
}

/// Whether pane `id`'s grid reports its composer to the host's text system
/// ([`publish`]).
pub fn published(app: &Tern, id: u64) -> bool {
	app.input.host_text == Some(id)
		&& app
			.stage
			.grid(&app.ui, id)
			.is_some_and(|g| app.ui.host_text(g.input()).is_some())
}

/// Input is about to go to pane `id`'s program
/// (`TermPolicy::sending`): while its composer is published, what it
/// does to the text is expected until the program shows it ([`sent`]):
/// typing and a plain ⌫ are foreseen, other keys and pastes are not.
/// A manual prompt takes over from Carly without waiting for a status change.
pub fn sending(app: &mut Tern, id: u64, input: Sending<'_>) {
	// The sleeping link sends the input or queues it behind the last local
	// edit. Never re-read the frozen editor after a forwarded key.
	if sleeping(app, id) {
		app.session.wake_pane(id);
	}
	if let Sending::Key(key, mods, _) = input
		&& let Some(pane) = app.session.pane_mut(id)
		&& pane.agent.carly_turn
		&& pane.agent.prompt.is_none()
		&& submits_prompt(pane, key, mods)
	{
		pane.agent.carly_turn = false;
		app.wakes.screens_stale = true;
	}
	let sent = match input {
		Sending::Text(text) => EditSent::Text(text),
		Sending::Key(TermKey::Backspace, Mods::EMPTY, _) => EditSent::Backspace,
		Sending::Key(TermKey::Enter, Mods::EMPTY, _) => EditSent::Submit,
		Sending::Key(key, mods, _)
			if app
				.session
				.pane(id)
				.is_some_and(|pane| submits_prompt(pane, key, mods)) =>
		{
			EditSent::Submit
		},
		Sending::Key(..) | Sending::Paste(_) => EditSent::Other,
	};
	self::sent(app, id, sent);
}

/// Recognizes Return and omp's follow-up shortcuts at the prompt.
fn submits_prompt(pane: &Pane, key: TermKey, mods: Mods) -> bool {
	let Some(surfaces) = pane.term.as_ref().map(|term| term.screen().surfaces()) else {
		return false;
	};
	let send = match (key, mods) {
		(TermKey::Enter, Mods::EMPTY) => true,
		(TermKey::Enter | TermKey::Char('q'), Mods::CTRL) => {
			surfaces.app() == Some("omp") || pane.with_screen_summary(|s| s.status_app == Some("omp"))
		},
		_ => false,
	};
	send
		&& surfaces
			.live()
			.filter(|surface| surface.chat())
			.is_none_or(|surface| {
				let doc = surface.doc();
				doc.focus().and_then(|id| doc.get(id)).is_some_and(|field| {
					matches!(field.kind(), Kind::Editor | Kind::Input)
						&& part::in_prompt_composer(doc, field)
				})
			})
}

/// The live chat surface of omp's on `screen` while its prompt has the focus.
pub(super) fn omp_prompt(screen: &stencil_term::Screen) -> Option<&stencil_term::surface::Surface> {
	let surfaces = screen.surfaces();
	let live = surfaces
		.live()
		.filter(|live| surfaces.app() == Some("omp") && live.chat())?;
	let doc = live.doc();
	let field = doc.focus().and_then(|id| doc.get(id))?;
	part::in_prompt_composer(doc, field).then_some(live)
}

/// Pane `id`'s program is about to get `sent` at its composer's caret:
/// while the composer is published, the prediction of its text follows
/// ([`tern_surface::View::sent`]), the composer draws it, and the host
/// reads the result. Unpublished, nothing is predicted, but the composer
/// still hears that its text and caret may change.
pub fn sent(app: &mut Tern, id: u64, sent: EditSent<'_>) {
	const LINE_BREAK: EditOp<'_> = EditOp::Command(EditCommand::InsertNewline);
	let sent = if published(app, id) {
		sent
	} else {
		EditSent::Other
	};
	let Tern { ui, session, stage, .. } = app;
	let Some(term) = session.pane(id).and_then(|p| p.term.as_ref()) else {
		return;
	};
	let Some(view) = stage.surfaces_only_mut(id).and_then(|v| v.live_mut(term)) else {
		return;
	};
	let breaks = view.accepts(ui, LINE_BREAK);
	view.sent(ui, sent);
	let hands_over = breaks && !view.accepts(ui, LINE_BREAK);
	publish(app);
	// The next key may come before a frame publishes what the composer takes.
	if hands_over {
		super::keys::publish(app);
	}
}

/// The host's text system moved the selection in pane `id`'s published
/// composer to bytes `anchor..focus` of the text it last read
/// (`TermPolicy::select_text`): a caret goes to the program as an `edit`
/// event, a range becomes the native selection. Whether it took it.
pub fn select(app: &mut Tern, id: u64, anchor: usize, focus: usize) -> bool {
	if !published(app, id) {
		return false;
	}
	let Tern { ui, session, stage, .. } = app;
	let Some(input) = stage.grid(ui, id).map(|g| g.input()) else {
		return false;
	};
	let Some((anchor, focus)) = ui
		.host_text(input)
		.map(|t| (byte_to_utf16(&t.text, anchor), byte_to_utf16(&t.text, focus)))
	else {
		return false;
	};
	let Some(term) = session.pane_mut(id).and_then(|p| p.term.as_mut()) else {
		return false;
	};
	let Some(view) = stage
		.surfaces_only_mut(id)
		.and_then(|v| v.editing_mut(term))
	else {
		return false;
	};
	let Some(edited) = view.host_select(ui, anchor, focus) else {
		return false;
	};
	if let Some(event) = &edited.event {
		term.respond(|s| s.surface_event(event));
	}
	if sleeping(app, id) {
		keep_draft(app, id, false);
	}
	publish(app);
	app.render();
	true
}

/// Send typeahead kept by a native editor before any newer input reaches
/// the same terminal. This also includes queued `Output::Typed` events.
pub(super) fn send_kept(app: &mut Tern, id: u64) {
	let Some(term) = app.session.term_or_mirror_mut(id) else {
		return;
	};
	if let Some(view) = app
		.stage
		.surfaces_only_mut(id)
		.and_then(|v| v.live_mut(term))
		&& let Some(text) = view.send_kept()
	{
		term.write(text.as_bytes());
	}
}

/// Whether pane `id`'s chat agent, starting, is not ready for `input`
/// (`TermPolicy::holds`): for nothing until it shows its surface or draws
/// in the cells instead ([`Pane::starting_chat`]), then for no Return until
/// its prompt composer takes submissions ([`Pane::unsendable`]), as omp's drops
/// one while it loads.
/// Its grid holds what is typed after it too, so a Return goes after the
/// text before it. Read during dispatch as the pane stood (`keys::publish`);
/// typing held while it starts makes it hold Returns until it takes them
/// ([`held`]).
pub(super) fn hold(app: &mut Tern, id: u64) -> Hold {
	// A draft typed while the link to its host was lost goes first: a Return
	// sends it only once the program shows it ([`tern_surface::View::unsent`]).
	if app
		.stage
		.surfaces(id)
		.is_some_and(super::surface::Views::unsent)
	{
		return Hold::Return;
	}
	let Some(pane) = app.session.pane_mut(id) else {
		return Hold::Nothing;
	};
	if pane.handing_over() {
		// The live terminal now queues all input, including pastes and
		// keybind bytes, behind the frozen draft. Do not split it over two
		// queues.
		return Hold::Nothing;
	}
	if pane.starting_chat() {
		return Hold::All;
	}
	// The chat's composer comes with its screen ([`Session::keep_whole`]).
	if pane.outlined() && pane.chat_surface() {
		return Hold::All;
	}
	// Only a launching agent asks its composer: `unsendable` reads the
	// surface document, which no other pane need pay for every publish.
	if !pane.agent.launching {
		return Hold::Nothing;
	}
	pane.agent.launching = pane.unsendable();
	if pane.agent.launching {
		Hold::Return
	} else {
		Hold::Nothing
	}
}

/// What a pane's starting chat agent is not ready for ([`hold`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Hold {
	/// Anything: it is ready.
	#[default]
	Nothing,
	/// Every input: it shows nothing yet.
	All,
	/// Return: its prompt composer takes no submission yet.
	Return,
}

impl Hold {
	/// Whether it holds `input`.
	pub(super) fn holds(self, input: Sending<'_>) -> bool {
		match self {
			Self::Nothing => false,
			Self::All => true,
			Self::Return => matches!(input, Sending::Key(TermKey::Enter, ..)),
		}
	}
}

/// Pane `id`'s grid held typing while its agent started ([`Hold::All`]):
/// Returns wait for its composer from now on.
pub(super) fn held(app: &mut Tern, id: u64) {
	if let Some(pane) = app.session.pane_mut(id)
		&& pane.starting_chat()
	{
		pane.agent.launching = true;
	}
}

/// Sends the starting agents what their grids held that they are ready for
/// now ([`hold`]), after every frame: the composer [`publish`] just
/// published draws the typing at once ([`sent`]).
pub fn release(app: &mut Tern) {
	let holding: Vec<u64> = app.stage.holding(&app.ui).collect();
	if holding.is_empty() {
		return;
	}
	// The grids ask what their agents are ready for now.
	super::keys::publish(app);
	app.stage.lend_terms(&mut app.session);
	for id in holding {
		if let Some(handle) = app.stage.grid_handle(id) {
			stencil_termview::release_ready(&mut app.ui, handle.root());
		}
	}
	app.stage.reclaim_terms(&mut app.session);
}

/// A selection outside the dock and a composer in it. The keymap asks
/// while a selection is being dragged, so don't copy the transcript here.
/// It asks in plain shells too: the composer check comes first, as reading
/// the screen locks its parser for the rest of the turn.
pub(super) fn can_reply(app: &Tern, id: u64) -> bool {
	let Some(term) = app.session.term_or_mirror(id) else {
		return false;
	};
	let Some(grid) = app.stage.grid(&app.ui, id) else {
		return false;
	};
	let dock = grid.dock();
	let composing = app
		.stage
		.surfaces(id)
		.and_then(|views| views.editing(term))
		.and_then(|view| view.caret(&app.ui))
		.is_some_and(|caret| app.ui.ancestors(caret).any(|a| a == dock));
	if !composing {
		return false;
	}
	match super::read::document_selection(app, id) {
		// The composer's own text and its chips aren't transcript text.
		Some(s) => !app.ui.ancestors(s.anchor.node).any(|a| a == dock),
		None => term.screen().has_selection(),
	}
}

/// Pane `id`'s selected transcript text as a Markdown reply, unless blank.
/// `id` may be a tmux pane mirror's.
pub fn reply_quote(app: &Tern, id: u64) -> Option<String> {
	if !can_reply(app, id) {
		return None;
	}
	let quoted = quote(&super::read::selection(app, id)?);
	(!quoted.is_empty()).then_some(quoted)
}

/// The pane menu's Reply with Selection: pastes `quoted` ([`reply_quote`])
/// into pane `id`'s composer, where the program keeps it as its draft (with
/// its own undo) without sending it, and gives the pane's grid the keys.
/// A sleeping pane takes it into its draft here and wakes to take it over;
/// one without a composer to edit gets the paste, which its daemon holds.
/// For a tmux pane mirror `id` its host pane, whose tmux client takes the
/// keys, gets them.
pub fn reply(app: &mut Tern, id: u64, quoted: &str) {
	let keys = app.session.mirror_host(id).unwrap_or(id);
	if app.session.focus_id() != Some(keys) {
		app.session.focus(keys);
	}
	let asleep = sleeping(app, id);
	if !asleep {
		app.paste_into(id, quoted, Vec::new());
	}
	if let Some(handle) = app.stage.grid_handle(keys) {
		handle.focus(&mut app.ui);
	}
	if asleep {
		if edit(app, EditOp::Insert(quoted)).is_none() {
			app.paste_into(id, quoted, Vec::new());
		}
		keep_draft(app, id, true);
	}
	app.render();
}

/// `text` as a Markdown quote to reply under: `> ` before each line, `>`
/// alone for a blank one, then a blank line; trailing spaces and the blank
/// lines around the text dropped. Empty for blank text.
pub(super) fn quote(text: &str) -> String {
	let mut out = String::with_capacity(text.len() + text.len() / 8 + 4);
	let mut blanks = 0;
	for line in text.lines().map(str::trim_end) {
		if line.is_empty() {
			blanks += 1;
			continue;
		}
		if !out.is_empty() {
			for _ in 0..blanks {
				out.push_str(">\n");
			}
		}
		blanks = 0;
		out.push_str("> ");
		out.push_str(line);
		out.push('\n');
	}
	if !out.is_empty() {
		out.push('\n');
	}
	out
}

/// Applies `op` to the focused composer: sends its `edit` event, fills
/// the clipboard, redraws. False when `op` still goes on to the program
/// after the event ([`tern_surface::Edited::pass`]: text typed over a
/// picker's selected query, which the event cleared).
fn apply(app: &mut Tern, op: EditOp<'_>) -> bool {
	edit(app, op).is_some_and(|pass| !pass)
}

/// [`apply`]: whether `op` still goes on to the program, `None` when the
/// composer does not take it. In a sleeping pane the draft edited here is
/// kept for the wake ([`keep_draft`]), which a text change starts under
/// Wake on type, and `/` or `@` (a command or a mention) always.
fn edit(app: &mut Tern, op: EditOp<'_>) -> Option<bool> {
	let id = focused_grid(app)?;
	let wake = changes_text(op)
		&& (app.session.settings.hibernate.wake_on_type || matches!(op, EditOp::Insert("/" | "@")));
	let Tern { ui, session, stage, system, .. } = app;
	let term = session
		.pane_mut(id)
		.filter(|p| local_editing(p))
		.and_then(|p| p.term.as_mut())?;
	let views = stage.surfaces_only_mut(id)?;
	let edited = views.edit(ui, term, op)?;
	if let Some(copied) = edited.copy
		&& let Some(view) = views.editing(term)
	{
		system.set_clipboard(view.clipboard(copied, term.screen().surfaces()));
	}
	keep_draft(app, id, wake);
	publish(app);
	// The edit changed what the composer takes (typing goes over a new
	// selection) without touching the DOM yet, so `keys::refresh` would
	// keep the stale context for the next key.
	super::keys::publish(app);
	app.render();
	Some(edited.pass)
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use parking_lot::Mutex;
	use stencil_ui::{Held, InputEvent, Pointer, PointerButton};
	use stencil_window::Doc;

	use super::*;
	use crate::{
		session::Session,
		settings::{Binding, Settings},
		view::{commands::Command, keys, palette},
	};

	const fn mods(shift: bool, alt: bool, meta: bool) -> Modifiers {
		Modifiers { shift, secondary: false, alt, primary: meta, alt_right: false }
	}

	#[test]
	fn a_reply_quotes_every_line_and_leaves_a_blank_line_to_type_on() {
		assert_eq!(
			quote("First line  \r\n\n    indented code\nlast"),
			"> First line\n>\n>     indented code\n> last\n\n"
		);
		// The blank lines around a selection are not part of the quote.
		assert_eq!(quote("\n \n- item\n\n\n"), "> - item\n\n");
		assert_eq!(quote("> already quoted"), "> > already quoted\n\n");
		assert_eq!(quote(" \n\t\n"), "", "nothing to reply to");
	}

	#[derive(Clone, Default)]
	struct ChatInput {
		written: Arc<Mutex<Vec<u8>>>,
		pasted:  Arc<Mutex<Vec<String>>>,
	}

	impl stencil_term::Link for ChatInput {
		fn write(&mut self, bytes: &[u8]) {
			self.written.lock().extend_from_slice(bytes);
		}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
			self.pasted.lock().push(text.to_owned());
		}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	fn reply_chat(settings: Settings) -> (Tern, ChatInput) {
		let input = ChatInput::default();
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let pane = app.session.focus_id().expect("a pane");
		app.session.pane_mut(pane).expect("the pane").term = Some(super::super::surface::omp_chat(
			serde_json::json!({"sendable": true}),
			input.clone(),
		));
		app.render();
		for now in [0.0, 500.0, 1000.0] {
			stencil_window::update(&mut app, now);
		}
		input.written.lock().clear();
		(app, input)
	}

	fn dispatch(app: &mut Tern, event: InputEvent) {
		keys::refresh(app);
		app.ui().handle_input(event);
		app.stage.reclaim_terms(&mut app.session);
		app.drain_deferred();
	}

	fn click(app: &mut Tern, at: stencil_math::Vec2, clicks: u32) {
		let (x, y, pointer, mods) = (at.x, at.y, Pointer::MOUSE, Modifiers::default());
		let button = PointerButton::Primary;
		dispatch(app, InputEvent::PointerDown { x, y, button, clicks, pointer, mods });
		dispatch(app, InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	/// Double-click a word and return the quote the pane menu would insert.
	fn select_transcript(app: &mut Tern) -> String {
		let pane = app.session.focus_id().expect("a pane");
		let at = app
			.ui
			.query_all(".md p")
			.expect("a valid selector")
			.into_iter()
			.find_map(|p| {
				let rect = app.ui.rect(p).raw();
				let mut at = rect.center();
				at.x = rect.x + 8.0;
				app.stage.surfaces(pane)?.markdown_at(&app.ui, at)?;
				Some(at)
			})
			.expect("a visible Markdown paragraph");
		click(app, at, 2);
		reply_quote(app, pane).expect("a transcript selection to quote")
	}

	#[test]
	fn reply_with_selection_binding_only_takes_the_key_with_a_selection() {
		let settings = Settings {
			keybinds: [("ctrl+r".into(), Binding::One("reply_with_selection".into()))].into(),
			..Settings::default()
		};
		let (mut app, input) = reply_chat(settings);
		let mods =
			Held { ctrl: true, ..Held::default() }.modifiers(app.session.settings.keyboard().keymap());
		let press = |app: &mut Tern| {
			let key = Key::Char('r');
			let physical = Default::default();
			dispatch(app, InputEvent::KeyDown { key, mods, physical, repeat: false });
			dispatch(app, InputEvent::KeyUp { key, mods, physical });
		};
		assert!(!Command::ReplyWithSelection.available(&app));
		press(&mut app);
		assert_eq!(&*input.written.lock(), b"\x12", "Ctrl+R reaches the program");
		assert!(input.pasted.lock().is_empty());

		let quoted = select_transcript(&mut app);
		input.written.lock().clear();
		press(&mut app);
		assert_eq!(input.pasted.lock().as_slice(), [quoted]);
		assert!(input.written.lock().is_empty(), "no Ctrl+R or submission");
	}

	#[test]
	fn clicking_reply_with_selection_in_the_palette_quotes_the_selected_word() {
		let (mut app, input) = reply_chat(Settings::default());
		let quoted = select_transcript(&mut app);
		palette::open_commands(&mut app);
		let label = Command::ReplyWithSelection.label();
		dispatch(&mut app, InputEvent::Text(label.to_string()));
		for now in [1100.0, 1500.0] {
			stencil_window::update(&mut app, now);
		}
		let row = app
			.ui
			.query_all(".tn-pl-item")
			.unwrap()
			.into_iter()
			.find(|&row| app.ui.text_content(row).contains(label.as_ref()))
			.expect("the Reply with Selection result");
		let at = app.ui.rect(row).raw().center();
		click(&mut app, at, 1);
		assert!(!palette::is_open(&app));
		assert_eq!(input.pasted.lock().as_slice(), [quoted]);
	}

	#[test]
	fn pane_and_program_chords_stay_out() {
		let apple = |key: Key, m| command(Keyboard::Apple, key, m);
		// ⌥⌘ arrows focus and move panes; ⌃ keys are the program's.
		assert_eq!(apple(Key::Left, mods(true, true, true)), None);
		assert_eq!(apple(Key::Up, mods(false, true, true)), None);
		let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
		let ctrl_shift = Modifiers { shift: true, ..ctrl };
		assert_eq!(apple(Key::Up, ctrl_shift), None);
		assert_eq!(apple(Key::Char('a'), ctrl), None);
		assert_eq!(apple(Key::Char('X'), ctrl_shift), None, "⌃⇧X is the program's");
		// ⇧⌘A opens an agent block.
		assert_eq!(apple(Key::Char('A'), mods(true, false, true)), None);
	}

	#[test]
	fn only_a_bare_ctrl_v_on_apple_keyboards_is_the_paste_key() {
		let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
		let at = |keyboard, key, m| apple_paste(keyboard, &KeyPress::new(key, m));
		assert!(at(Keyboard::Apple, Key::Char('v'), ctrl));
		// ⌘V is the Edit menu's paste; ⌃⇧V, ⌃⌥V and a bare V are the program's.
		assert!(!at(Keyboard::Apple, Key::Char('v'), mods(false, false, true)));
		assert!(!at(Keyboard::Apple, Key::Char('V'), Modifiers { shift: true, ..ctrl }));
		assert!(!at(Keyboard::Apple, Key::Char('v'), Modifiers { alt: true, ..ctrl }));
		assert!(!at(Keyboard::Apple, Key::Char('v'), Modifiers::default()));
		// PCs paste on Ctrl+V through the text-field keys (`pc_command`).
		assert!(!at(Keyboard::Windows, Key::Char('v'), ctrl));
	}

	#[test]
	fn apple_ctrl_selects_by_word_cuts_and_undoes() {
		let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
		let ctrl_shift = Modifiers { shift: true, ..ctrl };
		let on = |keyboard, key: Key, m| command(keyboard, key, m);
		assert_eq!(
			on(Keyboard::Apple, Key::Left, ctrl_shift),
			Some(EditCommand::MoveWordLeft { extend: true })
		);
		assert_eq!(
			on(Keyboard::Apple, Key::Right, ctrl),
			Some(EditCommand::MoveWordRight { extend: false })
		);
		assert_eq!(on(Keyboard::Apple, Key::Char('x'), ctrl), Some(EditCommand::Cut));
		assert_eq!(on(Keyboard::Apple, Key::Char('z'), ctrl), Some(EditCommand::Undo));
		assert_eq!(on(Keyboard::Apple, Key::Char('Z'), ctrl_shift), None, "⌃⇧Z is the program's");
		// ⌘Z, the Mac's own undo key, undoes too; ⇧⌘Z (redo) stays out.
		let (cmd, shift_cmd) = (mods(false, false, true), mods(true, false, true));
		assert_eq!(on(Keyboard::Apple, Key::Char('z'), cmd), Some(EditCommand::Undo));
		assert_eq!(on(Keyboard::Apple, Key::Char('Z'), shift_cmd), None);
		assert_eq!(on(Keyboard::Apple, Key::Left, Modifiers { alt: true, ..ctrl }), None);
		// On a PC `secondary` is the Windows or Super key.
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			assert_eq!(on(keyboard, Key::Left, ctrl_shift), None);
			assert_eq!(on(keyboard, Key::Char('x'), ctrl), None);
			assert_eq!(on(keyboard, Key::Char('z'), ctrl), None);
		}
	}

	#[test]
	fn only_shift_return_breaks_a_line() {
		let shift = mods(true, false, false);
		for keyboard in [Keyboard::Apple, Keyboard::Swapped, Keyboard::Windows, Keyboard::Linux] {
			let on = |m| command(keyboard, Key::Enter, m);
			assert_eq!(on(shift), Some(EditCommand::InsertNewline));
			// Return sends, and ⌥, ⌃ and ⌘ Return are the program's and the app's.
			assert_eq!(on(Modifiers::default()), None);
			assert_eq!(on(Modifiers { alt: true, ..shift }), None);
			assert_eq!(on(Modifiers { primary: true, ..shift }), None);
			assert_eq!(on(Modifiers { secondary: true, ..shift }), None);
		}
	}

	#[test]
	fn option_up_and_down_move_by_paragraph_on_macs() {
		use EditCommand as E;
		let (alt, alt_shift) = (mods(false, true, false), mods(true, true, false));
		// Ctrl and ⌘ swapped or not, a Mac's Option keys are its own.
		for keyboard in [Keyboard::Apple, Keyboard::Swapped] {
			assert_eq!(
				command(keyboard, Key::Up, alt),
				Some(E::MoveParagraphBackward { extend: false })
			);
			assert_eq!(
				command(keyboard, Key::Down, alt_shift),
				Some(E::MoveParagraphForward { extend: true })
			);
		}
		// PCs leave Alt+↑/↓ to the program (omp's dequeue).
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			assert_eq!(command(keyboard, Key::Down, alt), None);
		}
		// A swapped Mac's Ctrl, which AppKit reports as ⌘, keeps the PC's keys.
		assert_eq!(
			command(Keyboard::Swapped, Key::Left, mods(false, false, true)),
			Some(E::MoveWordLeft { extend: false })
		);
	}

	#[test]
	fn clipboard_chords_read_non_latin_letters_as_their_us_keys() {
		use stencil_ui::{Code, Physical};
		// Korean 2-Set types ㅊ and ㅌ on the C and X keys, a Russian layout
		// с and ч.
		let press = |c: char, code: Code, mods| KeyPress {
			key: Key::Char(c),
			mods,
			physical: Physical { code, unshifted: Some(c) },
		};
		let cmd = mods(false, false, true);
		let apple = |p: &KeyPress| press_command(Keyboard::Apple, p);
		assert_eq!(apple(&press('ㅊ', Code::KeyC, cmd)), Some(EditCommand::Copy));
		assert_eq!(apple(&press('ㅌ', Code::KeyX, cmd)), Some(EditCommand::Cut));
		assert_eq!(apple(&press('с', Code::KeyC, cmd)), Some(EditCommand::Copy));
		assert_eq!(apple(&press('ㅁ', Code::KeyA, cmd)), Some(EditCommand::SelectAll));
		// Hosts of PC keyboards report Ctrl as `primary`.
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			assert_eq!(press_command(keyboard, &press('ч', Code::KeyX, cmd)), Some(EditCommand::Cut));
		}
		// A Latin layout keeps its own letters: AZERTY's `a` on the US Q key.
		assert_eq!(apple(&press('a', Code::KeyQ, cmd)), Some(EditCommand::SelectAll));
	}

	#[test]
	fn pc_ctrl_selects_all_and_moves_and_deletes_by_word() {
		use EditCommand as E;
		for keyboard in [Keyboard::Windows, Keyboard::Linux] {
			// The physical keys held, reported as the host reports them.
			let on = |key: Key, ctrl: bool, shift: bool, alt: bool| {
				let held = stencil_ui::Held { shift, ctrl, alt, meta: false };
				command(keyboard, key, held.modifiers(keyboard.keymap()))
			};
			assert_eq!(on(Key::Char('a'), true, false, false), Some(E::SelectAll));
			assert_eq!(on(Key::Char('z'), true, false, false), Some(E::Undo));
			assert_eq!(on(Key::Left, true, true, false), Some(E::MoveWordLeft { extend: true }));
			assert_eq!(on(Key::Backspace, true, false, false), Some(E::DeleteWordBackward));
			assert_eq!(on(Key::Delete, true, false, false), Some(E::DeleteWordForward));
			assert_eq!(on(Key::End, true, true, false), Some(E::MoveDocEnd { extend: true }));
			// Ctrl+V pastes (over a selection); Ctrl+Shift+V is the keymap's.
			assert_eq!(on(Key::Char('v'), true, false, false), Some(E::Paste));
			assert_eq!(on(Key::Char('V'), true, true, false), None);
			// Alt+Shift+arrows resize the split; Alt+←/→ are the program's
			// word moves.
			assert_eq!(on(Key::Left, false, true, true), None);
			assert_eq!(on(Key::Up, false, true, true), None);
			assert_eq!(on(Key::Right, false, false, true), None);
		}
	}

	#[test]
	fn a_users_shift_return_keybind_comes_before_the_next_list_item() {
		use super::super::{keymap, surface};
		use crate::{
			session::{Session, tests::Played},
			settings::{Binding, Settings},
		};

		let line_break = KeyPress::new(Key::Enter, mods(true, false, false));
		for bound in [false, true] {
			let mut settings = Settings::default();
			if bound {
				let action = Binding::One("new_tab".into());
				settings.keybinds.insert("shift+enter".into(), action);
			}
			let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
			app.session.set_wake(stencil_thread::Wake::Noop);
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			let errors = keymap::apply(&app.session.settings, app.plugins.keys());
			assert!(errors.is_empty(), "{errors:?}");
			let pane = app.session.focus_id().expect("the first tab's pane");
			let draft = serde_json::json!({"text": "1. one", "cursor": 6});
			app.session.pane_mut(pane).expect("the pane").term =
				Some(surface::omp_chat(draft, Played));
			app.render();
			app.ui.dispatch_pending();
			app.drain_deferred();
			assert_eq!(Keys::of(&mut app).takes(&line_break), !bound);
			assert_eq!(key(&mut app, &line_break), !bound);
		}
	}

	#[test]
	fn shift_return_never_overtakes_a_return_a_launching_agent_does_not_take_yet() {
		use super::super::surface;
		use crate::{
			session::{Session, tests::Played},
			settings::Settings,
		};

		let line_break = KeyPress::new(Key::Enter, mods(true, false, false));
		for ready in [false, true] {
			let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
			app.session.set_wake(stencil_thread::Wake::Noop);
			app.ui.set_viewport(1280.0, 800.0, 1.0);
			let id = app
				.session
				.new_agent(std::env::temp_dir(), String::from("omp"), None);
			let draft = serde_json::json!({"text": "1. one", "cursor": 6, "sendable": ready});
			let pane = app.session.pane_mut(id).expect("agent");
			pane.term = Some(surface::omp_chat(draft, Played));
			pane.agent.launching = true;
			app.session.focus(id);
			app.render();
			app.ui.dispatch_pending();
			app.drain_deferred();
			assert_eq!(focused_grid(&app), Some(id));
			assert_eq!(Keys::of(&mut app).takes(&line_break), ready);
			assert_eq!(key(&mut app, &line_break), ready);
		}
	}

	/// An omp chat showing its composer, its focused editor `sendable` or not.
	fn omp_chat(sendable: bool) -> stencil_term::Terminal {
		let props = serde_json::json!({"sendable": sendable});
		super::super::surface::omp_chat(props, crate::session::tests::Played)
	}

	#[test]
	fn a_launching_agent_holds_returns_until_its_composer_takes_them_and_then_never_again() {
		use std::path::PathBuf;

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app
			.session
			.new_agent(PathBuf::from("/tmp"), String::from("omp"), None);
		let set = |app: &mut Tern, sendable| {
			app.session.pane_mut(id).expect("agent").term = Some(omp_chat(sendable));
		};
		let launching = |app: &Tern| app.session.pane(id).expect("agent").agent.launching;

		set(&mut app, false);
		assert_eq!(hold(&mut app, id), Hold::Nothing, "nothing was typed while it started");
		app.session.pane_mut(id).expect("agent").agent.launching = true;
		assert_eq!(hold(&mut app, id), Hold::Return, "its composer takes no prompt yet");
		assert_eq!(hold(&mut app, id), Hold::Return, "and still does not");
		assert!(launching(&app));
		set(&mut app, true);
		assert_eq!(hold(&mut app, id), Hold::Nothing, "its composer takes prompts now");
		assert!(!launching(&app), "the launch is over");
		set(&mut app, false);
		assert_eq!(hold(&mut app, id), Hold::Nothing, "a launched agent's Returns go as typed");
	}
}

//! Keyboard focus and what keys and text typed into the grid do: the input's
//! `keydown` ([`keydown`]) and `input` handlers.
//!
//! Input the host holds back from a program not ready for it
//! ([`TermPolicy::holds`]: Tern's agent still starting) stays in the grid
//! in typing order ([`Held`]), and everything typed after it too, so nothing
//! overtakes it. The text draws at the cursor as an IME composition does.
//! It goes to the program as it would have, keys encoded as the program
//! reads them by then, once the host lets each go ([`release_ready`]), or
//! all of it ahead of input that would overtake it ([`release_held`]: a
//! paste, the keys a terminal turns into signals). Ctrl+C discards it
//! instead, as at a prompt.

use std::mem;

use stencil_term::{KeyAction, KeyEvent};
use stencil_ui::{Code, Key};

use super::{
	keys::{REPORT_ALL, REPORT_TEXT, all_mods, key_event, keypad_key, own_mod, silent_key},
	*,
};

/// Keep the moving end separately from the shell cursor: several repeats
/// can arrive before a remote line editor echoes the first arrow.
#[derive(Clone, Copy)]
pub(super) struct InputSelection {
	anchor: (u16, u16),
	head:   (u16, u16),
}

/// A key the program was told went down, until its release.
pub struct Down {
	/// The press as the host reported it, which its release is matched to.
	pressed: KeyPress,
	/// The key the program knows it as.
	key:     TermKey,
}

impl Down {
	/// Whether `other` is this key's: a repeat or its release.
	fn is(&self, other: &KeyPress) -> bool {
		match self.pressed.physical.code {
			Code::Unidentified => self.pressed.key == other.key,
			code => other.physical.code == code,
		}
	}
}

/// A key press left to the text input, whose text comes back through
/// [`input`]: what the text is told to have been typed with.
pub struct Struck {
	pressed: KeyPress,
	repeat:  bool,
	/// The key by what it types alone, or the keypad's own.
	key:     TermKey,
	mods:    Mods,
}

impl Struck {
	/// Press `pressed` typing text; `None` for a key an input method takes
	/// for itself.
	fn of(pressed: &KeyPress, repeat: bool, mods: Mods) -> Option<Self> {
		let key = match pressed.key {
			_ if let Some(key) = keypad_key(pressed) => key,
			Key::Char(c) => TermKey::Char(pressed.physical.unshifted.unwrap_or(c)),
			Key::Space => TermKey::Char(' '),
			_ => return None,
		};
		Some(Self { pressed: pressed.clone(), repeat, key, mods })
	}

	/// Whether the key and Shift say what `text` is. Not for `AltGr`'s
	/// characters, Caps Lock's capitals and what a dead key accents.
	fn names(&self, text: &str) -> bool {
		let typed = match self.pressed.key {
			Key::Char(c) => c,
			Key::Space => ' ',
			_ => return false,
		};
		let alone = self.pressed.physical.unshifted;
		if !self.mods.contains(Mods::SHIFT) {
			return text.chars().eq([typed]) && alone.is_none_or(|c| c == typed);
		}
		// Hosts name a letter in lowercase whatever Shift makes of it. One key
		// types one letter, so another than its own is `AltGr`'s.
		text.chars().eq(typed.to_uppercase())
			&& alone.is_none_or(|c| c == typed || !c.is_alphabetic())
	}
}

impl Typing {
	/// Notes that `pressed` goes to the program as `key`, until it comes up;
	/// what the program is told of it. A repeat of a press that went
	/// elsewhere is the first the program hears of the key: a press.
	fn press(&mut self, pressed: &KeyPress, repeat: bool, key: TermKey) -> KeyAction {
		let down = Down { pressed: pressed.clone(), key };
		if let Some(was) = self.down.iter_mut().find(|d| d.is(pressed)) {
			*was = down;
			if repeat {
				return KeyAction::Repeat;
			}
		} else {
			self.down.push(down);
		}
		KeyAction::Press
	}

	/// Tells the program of a key that types nothing (a bare modifier, a
	/// lock): not typing, so nothing else about the grid changes.
	fn silent(
		&mut self,
		term: &mut Terminal,
		pressed: &KeyPress,
		repeat: bool,
		key: TermKey,
		mut mods: Mods,
	) {
		let action = self.press(pressed, repeat, key);
		// The protocol counts a modifier's own press in, which hosts report
		// before or after it changes them.
		mods.insert(own_mod(key));
		let _ = term.key(&KeyEvent { action, ..key_event(key, mods, None) });
	}

	/// Tells the program `down` came up, `mods` still held.
	fn lift(&self, term: &mut Terminal, down: &Down, mut mods: Mods) {
		let own = own_mod(down.key);
		if own != Mods::EMPTY && !self.down.iter().any(|d| own_mod(d.key) == own) {
			mods.remove(own);
		}
		let mut event = key_event(down.key, mods, down.pressed.us_char());
		event.action = KeyAction::Release;
		if mods.contains(Mods::SHIFT)
			&& let (TermKey::Char(alone), Key::Char(typed)) = (down.key, down.pressed.key)
			&& alone != typed
		{
			event.shifted_key = Some(typed);
		}
		let _ = term.key(&event);
	}

	/// Lets go of every key the program was told is down: the grid lost the
	/// keyboard, and with it their releases.
	pub(super) fn lift_all(&mut self, term: &mut Terminal) {
		self.struck = None;
		while let Some(down) = self.down.pop() {
			self.lift(term, &down, Mods::EMPTY);
		}
	}

	/// Sends `text` the text input committed, typed by `struck` when a key
	/// did: as it is, or as that key's escape code to a program that hears
	/// every key as one.
	fn text(&mut self, term: &mut Terminal, text: &str, struck: Option<Struck>) {
		let Some(struck) = struck else {
			term.write(text.as_bytes());
			return;
		};
		let flags = term.screen().key_flags();
		if flags & REPORT_TEXT == 0 && !struck.names(text) {
			// The key alone would tell the program the wrong character.
			term.write(text.as_bytes());
			return;
		}
		let action = self.press(&struck.pressed, struck.repeat, struck.key);
		if flags & REPORT_ALL == 0 {
			term.write(text.as_bytes());
			return;
		}
		let mut chars = text.chars();
		let typed = chars.next().filter(|_| chars.next().is_none());
		let shifted_key =
			typed.filter(|&c| struck.mods.contains(Mods::SHIFT) && struck.key != TermKey::Char(c));
		let _ = term.key(&KeyEvent {
			key: struck.key,
			mods: struck.mods,
			action,
			shifted_key,
			base_layout_key: struck.pressed.us_char(),
			text,
		});
	}

	/// The shell moves by a plain arrow. The grid owns the highlight, so
	/// shells without bindings for CSI 1;2D/C never insert their suffixes.
	fn shift_arrow(&mut self, term: &mut Terminal, key: TermKey) -> bool {
		let screen = term.screen();
		let Some(caret) = screen.input_caret() else {
			return false;
		};
		let mut sel = self
			.selection
			.filter(|_| screen.has_selection())
			.unwrap_or(InputSelection { anchor: caret, head: caret });
		let Some(head) = screen.input_step(sel.head, key == TermKey::Right) else {
			return true;
		};
		sel.head = head;
		if head == sel.anchor {
			term.screen_mut().clear_selection();
			self.selection = None;
		} else {
			let first = head.min(sel.anchor);
			let last = head.max(sel.anchor);
			// Screen selections include both endpoint cells, unlike carets.
			let end = if last.1 == 0 {
				(last.0 - 1, screen.cols() - 1)
			} else {
				(last.0, last.1 - 1)
			};
			term.screen_mut().select(first, end);
			self.selection = Some(sel);
		}
		send_key(term, key, Mods::EMPTY, None);
		true
	}
}

impl Grid {
	/// Whether the grid's input has keyboard focus.
	pub fn focused(&self, ui: &Document) -> bool {
		ui.focused() == Some(self.typing.input)
	}

	/// Tells the program whether it has the keyboard, which ends its keys
	/// when it does not. [`Grid::tick`] does; hosts do for a grid that ticks no
	/// more, hidden with the keyboard gone.
	pub fn tell_focus(&mut self, term: &mut Terminal, focused: bool) {
		if !focused {
			self.typing.lift_all(term);
		}
		let _ = term.focus(focused);
	}

	/// Makes the grid one that never takes keyboard focus (a press leaves
	/// focus where it is) nor reports focus changes to its program: keys
	/// for its program reach it some other way (Tern's overlays over a tmux
	/// client, whose keys go to the client).
	pub const fn set_keyless(&mut self, on: bool) {
		self.typing.keyless = on;
	}

	/// Gives the grid keyboard focus (none for a keyless grid,
	/// [`Grid::set_keyless`]).
	pub fn focus(&mut self, ui: &mut Document) {
		if self.typing.keyless {
			return;
		}
		if ui.focused() != Some(self.typing.input) {
			ui.focus(self.typing.input);
		}
		self.cursor.epoch = ui.now;
	}

	/// Marks the composer as one whose sends are answered away from the live
	/// end, such as follow-ups to a side question's note in the transcript:
	/// a plain Return in it keeps the view where it is.
	pub const fn set_composer_stays(&mut self, on: bool) {
		self.editor.stays = on;
	}

	/// Marks the program's keys as kept for what its surface draws, no
	/// editor focused (an ask walking its options): keys move what shows
	/// there, so they keep the view where it is ([`Grid::follows_typing`]).
	pub const fn set_keys_held(&mut self, on: bool) {
		self.editor.held = on;
	}

	/// Whether keys or text the user sends the program tail-lock the view,
	/// so the prompt and what was typed show, as in every terminal: not
	/// while a surface editor or what the surface draws has the keys
	/// ([`Grid::set_keys_held`]). The docked composer is always in view, and
	/// only `sending` from it (a plain Return) follows, as in a chat, unless
	/// its sends are answered elsewhere ([`Grid::set_composer_stays`]); a
	/// field in a block keeps the view on it.
	const fn follows_typing(&self, sending: bool) -> bool {
		self.editor.placement.field.is_none()
			&& !self.editor.held
			&& (!self.at_composer() || (sending && !self.editor.stays))
	}

	/// Sends keys or text the user typed (`sending`: a plain Return) to the
	/// program through `send`: the view follows the live end
	/// ([`Grid::follows_typing`]), or keeps its place, taking back the
	/// terminal's return to the live end for any input
	/// ([`Terminal::write`]), and scrolls a field's caret scrolled out of
	/// view back into it.
	fn send_typed(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		sending: bool,
		send: impl FnOnce(&mut Terminal),
	) {
		self.follow_typed(ui, term, sending, |_, term| send(term));
	}

	/// [`Grid::send_typed`] with `send` noting what it sent in the typing
	/// state.
	fn follow_typed(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		sending: bool,
		send: impl FnOnce(&mut Typing, &mut Terminal),
	) {
		if self.typing.selection.take().is_some() {
			term.screen_mut().clear_selection();
		}
		if self.follows_typing(sending) {
			self.follow();
			send(&mut self.typing, term);
			return;
		}
		let was = i64::try_from(term.screen().display_offset()).unwrap_or(0);
		send(&mut self.typing, term);
		let offset = i64::try_from(term.screen().display_offset()).unwrap_or(0);
		if was != offset {
			term.scroll(i32::try_from(was - offset).unwrap_or(0));
		}
		self.reveal_field(ui, term);
	}

	/// Back to the live end for text the host sends the program for the
	/// user (a paste, dropped or picked paths), as typing goes: the view
	/// stays put while the docked composer has the keys.
	pub fn show_input(&mut self, ui: &mut Document, term: &mut Terminal) {
		if !self.at_composer() {
			self.scroll_to_end(ui, term);
		}
	}

	/// Sends `bytes` the host's keymap binds to a key the user pressed (Tern's
	/// `text:` bindings: ⌘⌫ as `^U`), as a typed key goes: the view follows
	/// the live end ([`Grid::send_typed`]), the echo predictor takes them as
	/// a keystroke it can't guess, and the cursor stops blinking.
	pub fn type_bytes(&mut self, ui: &mut Document, term: &mut Terminal, bytes: &[u8]) {
		self.type_stroke(ui, term, predict::Stroke::Other, false, |term| term.write(bytes));
	}

	/// A key forwarded from another grid. Encode it for this program, not
	/// the one that has focus, without firing the host's input hooks again.
	pub fn type_key(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		key: TermKey,
		mods: Mods,
		base: Option<char>,
	) {
		// Shift+←/→ at a prompt selects here as it does where it was typed.
		if mods == Mods::SHIFT
			&& matches!(key, TermKey::Left | TermKey::Right)
			&& self.typing.shift_arrow(term, key)
		{
			self.draw(ui, term);
			return;
		}
		let sending = key == TermKey::Enter && mods == Mods::EMPTY;
		self
			.type_stroke(ui, term, stroke(key, mods), sending, |term| send_key(term, key, mods, base));
	}

	fn type_stroke(
		&mut self,
		ui: &mut Document,
		term: &mut Terminal,
		stroke: predict::Stroke,
		sending: bool,
		send: impl FnOnce(&mut Terminal),
	) {
		self.typing.predict.key(stroke, term.screen(), ui.now);
		self.send_typed(ui, term, sending, send);
		self.cursor.epoch = ui.now;
		self.draw(ui, term);
		self.blink(ui, false);
	}

	/// Sets the link to a far-away program for predictive local echo
	/// ([`predict`]); `None` (a local program) turns it off.
	pub fn set_echo(&mut self, echo: Option<predict::Echo>) {
		self.typing.predict.set_echo(echo);
	}

	/// Whether the grid holds typing for its program ([`release_held`]).
	pub const fn holds(&self) -> bool {
		!self.typing.held.is_empty()
	}

	/// The held typing drawn at the cursor: the text typed since the last
	/// held Return, ⌫ erasing as it goes (other keys draw nothing).
	pub(crate) fn held_line(&self) -> String {
		let held = &self.typing.held;
		let start = held
			.iter()
			.rposition(|h| matches!(h, Held::Key { key: TermKey::Enter, .. }))
			.map_or(0, |at| at + 1);
		let mut line = String::new();
		for h in held.range(start..) {
			match h {
				Held::Text(text) => line.push_str(text),
				Held::Key { key: TermKey::Backspace, .. } => {
					let last = xutf::graphemes_str(&line).next_back().map_or(0, str::len);
					line.truncate(line.len() - last);
				},
				Held::Key { .. } => {},
			}
		}
		line
	}
}

/// Typing a grid holds for its program ([`TermPolicy::holds`]).
#[derive(Clone, Debug)]
pub enum Held {
	/// Text typed or committed by an input method.
	Text(String),
	/// A key, encoded for the program as it reads keys once released.
	Key {
		/// The key.
		key:  TermKey,
		/// Its modifiers.
		mods: Mods,
		/// The US key at its position ([`send_key`]).
		base: Option<char>,
	},
}

impl Held {
	/// What it is to the host as it goes ([`TermPolicy::sending`]).
	const fn sending(&self) -> Sending<'_> {
		match self {
			Self::Text(text) => Sending::Text(text.as_str()),
			Self::Key { key, mods, base } => Sending::Key(*key, *mods, *base),
		}
	}
}

/// Whether a terminal turns `key` with `mods` into a signal or end of input
/// (Ctrl+C, Ctrl+D, Ctrl+Z, Ctrl+\): never held, so a program that never
/// starts can still be stopped.
fn signals(key: TermKey, mods: Mods) -> bool {
	mods == Mods::CTRL && matches!(key, TermKey::Char('c' | 'd' | 'z' | '\\'))
}

/// Takes `input` for grid `root`'s program before it
/// goes: holds it while the grid holds anything (so it never overtakes what
/// waits) or the host holds it ([`TermPolicy::holds`]); Ctrl+C over held
/// typing discards it. A paste and the other keys that signal go on, after
/// what was held ([`release_held`]). True when it does not go on now.
fn hold(doc: &mut Document, root: NodeId, input: Sending<'_>) -> bool {
	let holding = doc.state::<GridNode>(root).is_some_and(|n| n.grid.holds());
	match input {
		Sending::Key(TermKey::Char('c'), Mods::CTRL, _) if holding => {
			if let Some(node) = doc.state_mut::<GridNode>(root) {
				node.grid.typing.held.clear();
			}
			return true;
		},
		Sending::Key(key, mods, _) if signals(key, mods) => {
			release_held(doc, root);
			return false;
		},
		Sending::Paste(_) => {
			release_held(doc, root);
			return false;
		},
		Sending::Text(_) | Sending::Key(..) => {},
	}
	if !holding
		&& !policy(doc, root)
			.holds
			.as_ref()
			.is_some_and(|f| f(doc, root, input))
	{
		return false;
	}
	let Some(node) = doc.state_mut::<GridNode>(root) else {
		return false;
	};
	let held = &mut node.grid.typing.held;
	match input {
		Sending::Text(text) => match held.back_mut() {
			Some(Held::Text(line)) => line.push_str(text),
			_ => held.push_back(Held::Text(text.to_owned())),
		},
		Sending::Key(key, mods, base) => held.push_back(Held::Key { key, mods, base }),
		Sending::Paste(_) => {},
	}
	true
}

/// Draws grid `root` after its held typing changed ([`hold`]): the text shows
/// at the cursor.
fn show_held(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		if let Some(term) = term {
			grid.cursor.epoch = ui.now;
			grid.draw(ui, term);
			grid.blink(ui, false);
		}
	});
	doc.emit(root, TermAction::Typed);
}

/// Sends `held` to grid `root`'s program as it would have gone when typed:
/// through [`TermPolicy::sending`], keys encoded as the program reads
/// them now; false when the program is gone.
fn send_held(doc: &mut Document, root: NodeId, held: &Held) -> bool {
	if policy(doc, root)
		.sending
		.as_ref()
		.is_some_and(|f| f(doc, root, held.sending()))
	{
		return true;
	}
	let mut ok = false;
	lend(doc, root, |grid, ui, term| {
		let Some(term) = term else {
			return;
		};
		match held {
			Held::Text(text) => {
				grid.send_typed(ui, term, false, |term| term.write(text.as_bytes()));
			},
			&Held::Key { key, mods, base } => {
				let sending = key == TermKey::Enter && mods == Mods::EMPTY;
				grid.send_typed(ui, term, sending, |term| send_key(term, key, mods, base));
			},
		}
		ok = true;
	});
	ok
}

/// Redraws grid `root` after held typing went to its program: what is left
/// shows at the cursor, and the echo predictor guesses nothing of it.
fn sent_held(doc: &mut Document, root: NodeId) {
	lend(doc, root, |grid, ui, term| {
		if let Some(term) = term {
			grid
				.typing
				.predict
				.key(predict::Stroke::Other, term.screen(), ui.now);
			grid.draw(ui, term);
		}
	});
}

/// Sends grid `root`'s program the held typing the host lets go.
///
/// [`TermPolicy::holds`] is asked of each, oldest first, up to the first
/// it still holds; without a program all of it goes, so none reaches a later
/// one. Hosts call it when what they wait on may have come (Tern: after every
/// frame).
pub fn release_ready(doc: &mut Document, root: NodeId) {
	let mut sent = false;
	while let Some(first) = doc
		.state::<GridNode>(root)
		.and_then(|n| n.grid.typing.held.front().cloned())
	{
		if policy(doc, root)
			.holds
			.as_ref()
			.is_some_and(|f| f(doc, root, first.sending()))
		{
			break;
		}
		if let Some(node) = doc.state_mut::<GridNode>(root) {
			node.grid.typing.held.pop_front();
		}
		sent = true;
		if !send_held(doc, root, &first) {
			if let Some(node) = doc.state_mut::<GridNode>(root) {
				node.grid.typing.held.clear();
			}
			return;
		}
	}
	if sent {
		sent_held(doc, root);
	}
}

/// Sends grid `root`'s program all the typing it held, in typing order.
///
/// Whether or not the host still holds it: ahead of input that would
/// overtake it, such as a paste or a keybind's bytes the host sends itself.
pub fn release_held(doc: &mut Document, root: NodeId) {
	let held = match doc.state_mut::<GridNode>(root) {
		Some(node) if node.grid.holds() => mem::take(&mut node.grid.typing.held),
		_ => return,
	};
	for h in &held {
		if !send_held(doc, root, h) {
			return;
		}
	}
	sent_held(doc, root);
}

/// Ends the typing under way at grid `root`'s cells before a key the input
/// method never sees (a phone's key row over the keyboard).
///
/// A composition goes to the program first: until it ends, plain keys are the
/// input method's, so Escape or Return would be lost. Where the cells take
/// prose ([`Grid::set_prose`]) the input method then starts afresh even
/// without one, as the key may move the cursor and a correction of the word it
/// remembers would replace other text. The host lends the grid its program.
pub fn finish_composition(doc: &mut Document, root: NodeId) {
	let Some((input, prose)) = doc
		.state::<GridNode>(root)
		.filter(|n| !n.grid.at_surface_field())
		.map(|n| (n.grid.typing.input, n.grid.cells_take_prose()))
	else {
		return;
	};
	let word = doc
		.node(input)
		.input()
		.preedit()
		.map(|preedit| preedit.text.clone());
	if word.is_some() || prose {
		doc.restart_input_method();
	}
	if let Some(word) = word {
		// As the input method's own commit, which reaches the program before
		// this returns.
		doc.handle_input(stencil_ui::InputEvent::Text(word));
	}
}

/// The input's keydown: sends terminal keys (consuming them so the app's
/// shortcuts don't fire), copies on ⌘C (Ctrl+Shift+C on PCs) and leaves text
/// to the text input.
///
/// Without a running program every key is left to the app. A key for the
/// program waits for the host's menu bar where that comes next
/// ([`Document::after_menus`]), stopped but not prevented.
///
/// A host whose own control inside a surface holds the keyboard over grid
/// `root` (Tern's chat tray) passes the keys it leaves through here: a key
/// that went to the program, or to the text input, comes back stopped, and
/// the host gives the input the keyboard back for what follows.
pub fn keydown(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(pressed) = ev.key_press() else {
		return;
	};
	let repeat = ev.repeat;
	match read(doc, root, &pressed, repeat) {
		None | Some(Press::App) => {},
		Some(Press::Text) => ev.stop(),
		Some(press @ Press::Send(..))
			if doc.after_menus({
				let pressed = pressed.clone();
				move |doc| {
					perform(doc, root, &pressed, repeat, press);
				}
			}) =>
		{
			ev.stop();
		},
		Some(press) => {
			if perform(doc, root, &pressed, repeat, press) {
				ev.prevent();
				ev.stop();
			}
		},
	}
}

/// Types key press `pressed` into grid `root` though its input has no
/// keyboard focus, so no text input is on to type its character: that goes
/// as the key's own. Tern's touch client sends a hardware keyboard's keys to
/// a plugin block this way, as focus would raise the software keyboard.
///
/// Whether the grid used the key: not one the host keeps
/// ([`TermPolicy::keeps`]) or without a running program, nor a character
/// typed with Option or `AltGr`, which only a text input knows. The key's
/// release never reaches the grid's input, so a program that hears releases
/// is told it came up at once.
pub fn press_unfocused(doc: &mut Document, root: NodeId, pressed: &KeyPress) -> bool {
	let used = match read(doc, root, pressed, false) {
		None | Some(Press::App) => false,
		Some(Press::Text) => {
			let typed = typed_char(pressed.key, pressed.mods.shift).filter(|_| !pressed.mods.alt);
			if let Some(c) = typed {
				let struck = take_struck(doc, root);
				commit(doc, root, c.to_string(), struck);
			}
			typed.is_some()
		},
		Some(press) => perform(doc, root, pressed, false, press),
	};
	lend(doc, root, |grid, _, term| {
		if let Some(term) = term {
			grid.typing.lift_all(term);
		}
	});
	used
}

/// Sends `key` to grid `root`'s program past the host's shortcuts and
/// [`TermPolicy::take_text`]: for a host standing it in for what was typed. No
/// physical key is down, so the program hears of no release.
pub fn press_key(doc: &mut Document, root: NodeId, key: TermKey) {
	let held = Held::Key { key, mods: Mods::EMPTY, base: None };
	if hold(doc, root, held.sending()) {
		show_held(doc, root);
		return;
	}
	if policy(doc, root)
		.queue_input
		.as_ref()
		.is_some_and(|f| f(doc, root, held.sending()))
	{
		return;
	}
	if send_held(doc, root, &held) {
		sent_held(doc, root);
		doc.emit(root, TermAction::Typed);
	}
}

/// What key press `pressed` (`repeat`: held down) does in grid `root`
/// ([`press`]), `None` when the host keeps it, no program runs or the
/// program heard of a key that types nothing. Notes a press left to the text
/// input for the text it types ([`Struck`]).
fn read(doc: &mut Document, root: NodeId, pressed: &KeyPress, repeat: bool) -> Option<Press> {
	let p = policy(doc, root);
	if p.keeps.as_ref().is_some_and(|f| f(doc, root, pressed)) {
		return None;
	}
	let pages = p.pages.as_ref().is_some_and(|f| f(doc, root));
	let mut computed_press = None;
	lend(doc, root, |grid, ui, term| {
		grid.typing.struck = None;
		let Some(term) = term else {
			return;
		};
		let keyboard = grid.options.keyboard;
		let flags = term.screen().key_flags();
		// Shift+Insert and Ctrl+Insert are the host's paste and copy on a PC.
		let clipboard = keyboard.is_pc()
			&& pressed.key == Key::Other(Code::Insert)
			&& pressed.mods.shift != pressed.mods.primary
			&& !pressed.mods.alt
			&& !pressed.mods.secondary;
		// The keypad's keys that do nothing in a grid (Insert, the middle one)
		// are `Key::Other` too.
		if flags & REPORT_ALL != 0
			&& !clipboard
			&& matches!(pressed.key, Key::Other(_))
			&& let Some(key) =
				silent_key(keyboard, pressed.physical.code).or_else(|| keypad_key(pressed))
		{
			let mods = all_mods(keyboard, pressed.mods);
			// The app hears it too: its own chords and taps start with one.
			grid.typing.silent(term, pressed, repeat, key, mods);
			return;
		}
		let composing = ui.node(grid.typing.input).input().preedit().is_some();
		let option = grid.options.option_as_alt.unwrap_or_else(|| {
			if pressed.mods.alt {
				OptionAsAlt::for_layout(
					ui.host_config()
						.caps
						.keyboard_layout
						.map(Atom::text)
						.as_deref(),
				)
			} else {
				OptionAsAlt::Off
			}
		});
		let p = press(keyboard, pressed, composing, option, flags);
		let p = if pages || term.screen().at_prompt() {
			page_scrollback(p)
		} else {
			p
		};
		// On the alternate screen this goes to the program too, through
		// the same host policy as any other key.
		computed_press = Some(match p {
			Press::Page(dir) if term.screen().alt_screen() => {
				let key = if dir > 0 {
					TermKey::PageUp
				} else {
					TermKey::PageDown
				};
				Press::Send(key, Mods::SHIFT)
			},
			Press::Send(_, mods)
				if flags & REPORT_ALL != 0
					&& let Some(key) = keypad_key(pressed) =>
			{
				Press::Send(key, mods)
			},
			_ => p,
		});
		if computed_press == Some(Press::Text) && !composing {
			grid.typing.struck = Struck::of(pressed, repeat, all_mods(keyboard, pressed.mods));
		}
	});
	computed_press
}

/// Does what key press `pressed` means to grid `root` ([`press`]): sends or
/// holds it for the program, copies, or pages the scrollback. Whether that
/// used the key up ([`Press::App`] and [`Press::Text`] never do).
fn perform(
	doc: &mut Document,
	root: NodeId,
	pressed: &KeyPress,
	repeat: bool,
	press: Press,
) -> bool {
	if let Press::Send(key, mods) = press {
		let sending = Sending::Key(key, mods, pressed.us_char());
		if hold(doc, root, sending) {
			show_held(doc, root);
			return true;
		}
		let p = policy(doc, root);
		if p
			.queue_input
			.as_ref()
			.is_some_and(|f| f(doc, root, sending))
		{
			return true;
		}
		if p.sending.as_ref().is_some_and(|f| f(doc, root, sending)) {
			return true;
		}
	}
	let typed = !matches!(press, Press::Copy);
	let mut handled = false;
	lend(doc, root, |grid, ui, mut term| {
		match press {
			Press::App | Press::Text => return,
			Press::Copy => {
				if !grid.copy(ui, term.as_deref()) {
					return;
				}
			},
			Press::Send(key, mods) => {
				if let Some(term) = term.as_deref_mut() {
					let selecting = mods == Mods::SHIFT
						&& matches!(key, TermKey::Left | TermKey::Right)
						&& grid.typing.shift_arrow(term, key);
					if !selecting {
						grid
							.typing
							.predict
							.key(stroke(key, mods), term.screen(), ui.now);
						// A plain Return follows the live end even from the composer.
						let sending = key == TermKey::Enter && mods == Mods::EMPTY;
						let mut event = key_event(key, mods, pressed.us_char());
						if term.screen().key_flags() != 0
							&& mods.contains(Mods::SHIFT)
							&& let TermKey::Char(typed) = key
							&& let Some(alone) = pressed.physical.unshifted
							&& alone != typed
						{
							// The protocol names a key by what it types alone. A
							// letter already is, its capital the shifted key.
							event.key = TermKey::Char(alone);
							event.shifted_key = Some(typed);
						}
						event.action = grid.typing.press(pressed, repeat, event.key);
						grid.send_typed(ui, term, sending, |term| {
							let _ = term.key(&event);
						});
					}
				}
			},
			Press::Page(dir) => {
				if let Some(term) = term.as_deref_mut() {
					let page = i32::from(term.screen().rows().saturating_sub(1).max(1));
					grid.scroll_by(ui, term, dir * page);
				}
			},
		}
		handled = true;
		grid.cursor.epoch = ui.now;
		if let Some(term) = term {
			grid.draw(ui, term);
		}
		grid.blink(ui, false);
	});
	if handled && typed {
		doc.emit(root, TermAction::Typed);
	}
	handled
}

/// The input's keyup: tells the program a key it heard go down came up.
///
/// The event goes on to the app either way, whose own chords and taps end
/// with a modifier's release.
pub fn keyup(doc: &mut Document, root: NodeId, ev: &Event) {
	let Some(pressed) = ev.key_press() else {
		return;
	};
	lend(doc, root, |grid, _, term| {
		let typing = &mut grid.typing;
		typing
			.struck
			.take_if(|s| s.pressed.physical == pressed.physical);
		let Some(at) = typing.down.iter().position(|d| d.is(&pressed)) else {
			return;
		};
		let down = typing.down.swap_remove(at);
		if let Some(term) = term {
			typing.lift(term, &down, all_mods(grid.options.keyboard, pressed.mods));
		}
	});
}

/// Whether text the input committed goes to the program as a paste
/// ([`TermPolicy::custom_paste`] / [`TermAction::Paste`]) rather than as
/// typed: several characters holding a line break or another control
/// character, which a program could run as keys. Anything else is typing,
/// an input method's committed word or dictated sentence too, written at
/// once and so in order with the keys around it: a paste may reach the
/// program later (one that reads pastes itself asks for the text first),
/// and a space typed after a word would land before it.
pub fn commits_as_paste(text: &str) -> bool {
	let mut chars = text.chars();
	chars.next().is_some() && chars.next().is_some() && text.contains(char::is_control)
}

/// The input's `input`: writes what the text input committed ([`commit`])
/// and empties it.
pub fn input(doc: &mut Document, root: NodeId, ev: &Event) {
	let struck = take_struck(doc, root);
	let text = doc.input_value(ev.target).to_owned();
	if text.is_empty() {
		return;
	}
	doc.set_input_value(ev.target, "");
	commit(doc, root, text, struck);
}

/// The key press grid `root` left to the text input, for the text it typed.
fn take_struck(doc: &mut Document, root: NodeId) -> Option<Struck> {
	doc.state_mut::<GridNode>(root)?.grid.typing.struck.take()
}

/// Writes `text` to grid `root`'s program: text typed by `struck` or as is
/// ([`Typing::text`]), several characters with a line break or control
/// character as a paste ([`commits_as_paste`]).
fn commit(doc: &mut Document, root: NodeId, text: String, struck: Option<Struck>) {
	let sending = if commits_as_paste(&text) {
		Sending::Paste(&text)
	} else {
		Sending::Text(&text)
	};
	// Before the host's own editing: text typed while something is held
	// waits behind it.
	if hold(doc, root, sending) {
		show_held(doc, root);
		return;
	}
	let p = policy(doc, root);
	if p.take_text.as_ref().is_some_and(|f| f(doc, root, &text))
		|| p
			.queue_input
			.as_ref()
			.is_some_and(|f| f(doc, root, sending))
	{
		return;
	}
	if p.sending.as_ref().is_some_and(|f| f(doc, root, sending)) {
		return;
	}
	let custom_paste = p.custom_paste;
	let mut pasted = false;
	let ran = lend(doc, root, |grid, ui, term| {
		grid.cursor.epoch = ui.now;
		if let Some(term) = term {
			let mut chars = text.chars();
			let typed = match (chars.next(), chars.next()) {
				(Some(ch), None) => predict::Stroke::Char(ch),
				_ => predict::Stroke::Other,
			};
			grid.typing.predict.key(typed, term.screen(), ui.now);
			if commits_as_paste(&text) {
				if custom_paste {
					pasted = true;
				} else {
					term.paste(&text, Vec::new());
					grid.show_input(ui, term);
					grid.draw(ui, term);
				}
			} else {
				grid.follow_typed(ui, term, false, |typing, term| typing.text(term, &text, struck));
				grid.draw(ui, term);
			}
		}
		grid.blink(ui, false);
	});
	if !ran {
		return;
	}
	if pasted {
		doc.emit(root, TermAction::Paste(text));
	}
	doc.emit(root, TermAction::Typed);
}

/// What a key sent to the program means to the echo predictor.
const fn stroke(key: TermKey, mods: Mods) -> predict::Stroke {
	if !mods.is_empty() {
		return predict::Stroke::Other;
	}
	match key {
		TermKey::Backspace => predict::Stroke::Backspace,
		TermKey::Left => predict::Stroke::Left,
		TermKey::Right => predict::Stroke::Right,
		TermKey::Enter => predict::Stroke::Enter,
		_ => predict::Stroke::Other,
	}
}

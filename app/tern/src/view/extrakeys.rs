//! The key row above the software keyboard (Settings › Keyboard › Key row).
//!
//! It's drawn at the window's foot, just over the software keyboard, while
//! a pane's input has the keys ([`super::softkeys::key_row`]) on every
//! touch client that shrinks the window above its keyboard ([`DRAWN`]: the
//! iOS app, Android, or a window a scenario's `phone` made the phone
//! client): in the phone shell's card, and in the window's own body where
//! the shell is off (a phone on its side, a tablet), as the keyboard covers
//! the foot there too ([`place_row`]). The row scrolls horizontally when
//! the selected caps don't fit.
//!
//! Settings › Keyboard › Show key row says where: everywhere (the default), in
//! terminals or nowhere ([`crate::settings::ShowKeyRow`]). The user's own keys
//! go with it. In terminals only, a chat's composer whose + menu has New line
//! and Escape in its place ([`super::attach`]) goes without.
//!
//! - By default: `esc tab ctrl alt ← ↓ ↑ →`, Paste, Enter and Hide keyboard.
//!   The arrows edit a command line as well as moving in a full-screen program.
//! - Swiping up on an arrow presses its page key, as Termux's row does: `←`
//!   Home, `↓` Page Down, `↑` Page Up, `→` End, each named small in its cap's
//!   corner ([`slide`]); with ctrl or alt held the key goes with them. The
//!   Terminal Actions sheet presses them too ([`press_key`]).
//! - At a prompt a dim History clock in `↑`'s corner says that holding it .4s
//!   opens History ([`history`]); a full-screen program or a chat has no
//!   History, and the clock fades out.
//! - ctrl latches for the next key: caps cross-fade to the chords they make,
//!   named (`^C stop`, `^D eof`, `^R search`, `^L clear`, `^Z suspend`, `^A
//!   start`, `^E end`). Tapping one sends it; a letter the keyboard types goes
//!   with Control too ([`text`]), as does a key it sends ([`held_key`]). Either
//!   lets go of ctrl. A double tap locks it (a lock glyph) until it's tapped
//!   again. alt latches for the next key the same way, without a layer of its
//!   own.
//! - In a chat (omp's composer has the keys) the arrows move in the composer or
//!   reach omp as a hardware keyboard's do, and History stays with the
//!   terminal. ctrl's layer there names what omp does with each chord (`^C
//!   clear`, `^D exit`, `^R search`, `^J new line`, `^A start`, `^E end`):
//!   Return sends the message, so `^J` on `↓`, in `^Z suspend`'s place, is how
//!   a phone breaks a line; the shell's `^L clear` leaves, so `←` keeps its
//!   face and goes with Control ([`CHAT_CHORDS`]).
//!
//! - In omp's empty composer showing a suggestion (its guess at the next
//!   message), the keyboard's Space accepts it as `→` does
//!   (`accept_suggestion`).
//!
//! - Keys of your own (Settings › Keyboard › Your keys, `extra_keys`), each a
//!   chord or a sequence spelled as `keybinds` spell keys, ride a second row
//!   over the built-ins, named by their keycaps (`⌃B %`, on PCs `Ctrl+B %`): a
//!   tap presses the chords in turn ([`press_mine`]). The strip scrolls
//!   sideways when they outgrow it.
//!
//! Caps tint the frame a finger lands and fade over .2s, with no dip, like
//! the keyboard's own keys, and play no haptic: they type. ctrl ticks as it
//! latches and lets go, and thuds lightly as it locks.
//!
//! The keys go to the focused pane as a hardware keyboard's would, through
//! the same encoding (kitty's protocol, application cursor keys) and
//! shortcuts. The pane stops above the row (`#panel.ph-keys`,
//! `styles/extrakeys.css`). A press on it keeps typing engaged and the
//! pane's input focused, so the keyboard stays up (`softkeys::types`).

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_platform::Key;
use stencil_ui::{
	Document, Event, EventKind, InputEvent, Modifiers, NodeId, Physical, Shortcut, Tag, TimerId, ui,
};
use tern_icons::Icon;

use super::{
	Tern, keymap, phone,
	touch::{self, Haptic},
};
use crate::settings::RowKey;

/// Whether this build draws the row: the iOS app and Android shrink the
/// window above the software keyboard, so the row at its foot rides the
/// keyboard; a phone's browser lays its keyboard over the page instead,
/// which would hide a row at the window's foot.
const DRAWN: bool = !cfg!(wasm);

/// How long a finger rests on `↑` before History opens (ms).
const HOLD_MS: f64 = 400.0;
/// Caps are indexed by identity, not visual order.
const CTRL: usize = RowKey::Ctrl as usize;

/// What a cap does when tapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
	/// Presses the key.
	Press(Key),
	/// Holds Control for the next key.
	Ctrl,
	/// Holds Alt for the next key.
	Alt,
	/// Paste from the device clipboard.
	Paste,
	/// End typing in the focused pane.
	HideKeyboard,
}

/// A cap: what it shows, its accessible name and what a tap does.
#[derive(Clone, Copy, Debug)]
struct Face {
	/// What it shows.
	label: &'static str,
	/// Its accessible name.
	name:  &'static str,
	/// What a tap does.
	does:  Does,
}

impl Face {
	/// A cap pressing `key`.
	const fn press(label: &'static str, name: &'static str, key: Key) -> Self {
		Self { label, name, does: Does::Press(key) }
	}
}

/// Faces by [`RowKey`] identity.
const ROW: [Face; RowKey::ALL.len()] = [
	Face::press("esc", "phone.extrakeys.key_escape", Key::Escape),
	Face::press("tab", "phone.extrakeys.key_tab", Key::Tab),
	Face { label: "ctrl", name: "phone.extrakeys.key_control", does: Does::Ctrl },
	Face { label: "alt", name: "phone.extrakeys.key_alt", does: Does::Alt },
	Face::press("←", "phone.extrakeys.key_left", Key::Left),
	Face::press("↓", "phone.extrakeys.key_down", Key::Down),
	Face::press("↑", "phone.extrakeys.key_up", Key::Up),
	Face::press("→", "phone.extrakeys.key_right", Key::Right),
	Face { label: "", name: "phone.term_actions.paste", does: Does::Paste },
	Face::press("", "phone.extrakeys.key_enter", Key::Enter),
	Face { label: "", name: "phone.extrakeys.hide_keyboard", does: Does::HideKeyboard },
];

/// Settings names a key independently of its active layer and gestures.
pub(super) fn key_name(key: RowKey) -> String {
	crate::i18n::t(ROW[key as usize].name).into_owned()
}

/// Held at a prompt, `↑` opens History.
const UP: usize = RowKey::Up as usize;

/// How far a finger goes up from where it landed on an arrow before the
/// arrow's page key presses (px): a third of a cap, past a tap's wobble.
const SWIPE_PX: f32 = 16.0;

/// What swiping up on a cap presses: its corner's name, its accessible
/// name and the key.
#[derive(Clone, Copy, Debug)]
struct Swipe {
	/// What its corner shows.
	label: &'static str,
	/// Its accessible name.
	name:  &'static str,
	/// The key it presses.
	key:   Key,
}

/// Each cap's swipe up: the arrows' page keys, the same in every layer.
const SWIPES: [Option<Swipe>; ROW.len()] = [
	None,
	None,
	None,
	None,
	Some(Swipe { label: "home", name: "phone.term_actions.key_home", key: Key::Home }),
	Some(Swipe { label: "pgdn", name: "phone.term_actions.key_pgdn", key: Key::PageDown }),
	Some(Swipe { label: "pgup", name: "phone.term_actions.key_pgup", key: Key::PageUp }),
	Some(Swipe { label: "end", name: "phone.term_actions.key_end", key: Key::End }),
	None,
	None,
	None,
];

/// A finger down on an arrow, which a swipe up turns into its page key.
#[derive(Clone, Copy, Debug)]
struct Finger {
	/// The cap.
	cap: usize,
	/// Where it landed (viewport px).
	y:   f32,
}

/// A chord the ctrl layer shows on a cap: Control and its letter, named by
/// what it does in a shell.
#[derive(Clone, Copy, Debug)]
struct Chord {
	/// Its letter.
	letter: char,
	/// What it does.
	name:   &'static str,
}

/// The ctrl layer, cap by cap (ctrl itself keeps its place).
const CHORDS: [Option<Chord>; ROW.len()] = [
	Some(Chord { letter: 'c', name: "phone.extrakeys.stop" }),
	Some(Chord { letter: 'd', name: "phone.extrakeys.eof" }),
	None,
	Some(Chord { letter: 'r', name: "phone.extrakeys.chord_search" }),
	Some(Chord { letter: 'l', name: "phone.extrakeys.clear" }),
	Some(Chord { letter: 'z', name: "phone.extrakeys.suspend" }),
	Some(Chord { letter: 'a', name: "phone.extrakeys.chord_start" }),
	Some(Chord { letter: 'e', name: "phone.extrakeys.chord_end" }),
	None,
	None,
	None,
];

/// The ctrl layer in a chat, named by what omp does with each chord: a new
/// line in suspend's place (Return sends), and the shell's clear leaves, its
/// cap's arrow going with Control.
const CHAT_CHORDS: [Option<Chord>; ROW.len()] = [
	Some(Chord { letter: 'c', name: "phone.extrakeys.clear" }),
	Some(Chord { letter: 'd', name: "phone.extrakeys.chord_exit" }),
	None,
	Some(Chord { letter: 'r', name: "phone.extrakeys.chord_search" }),
	None,
	Some(Chord { letter: 'j', name: "phone.extrakeys.chord_newline" }),
	Some(Chord { letter: 'a', name: "phone.extrakeys.chord_start" }),
	Some(Chord { letter: 'e', name: "phone.extrakeys.chord_end" }),
	None,
	None,
	None,
];

/// The modifiers held for the next key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Held {
	/// Control.
	ctrl: bool,
	/// Alt.
	alt:  bool,
}

/// What the row shows: the layer, and what ctrl and alt hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Look {
	/// A full-screen program has the keys: no History on `↑`.
	full:   bool,
	/// A chat's composer has the keys: no History on `↑`, and the chat's
	/// chords ([`CHAT_CHORDS`]).
	chat:   bool,
	/// What ctrl and alt hold.
	held:   Held,
	/// Whether ctrl is locked.
	locked: bool,
}

/// A finger holding `↑` at a prompt.
#[derive(Debug, Default)]
enum Hold {
	/// None.
	#[default]
	Idle,
	/// Down on `↑`, [`HOLD_MS`] not up yet; the timer fires then.
	Pending(TimerId),
	/// Past [`HOLD_MS`]: History opened; the lift does nothing more.
	Spent,
}

/// A key of the user's own on the row's strip ([`press_mine`]).
#[derive(Debug)]
struct Mine {
	/// Its cap.
	cap:    NodeId,
	/// The chords it presses in turn, as the host reports them.
	chords: Vec<Shortcut>,
}

/// The row, what it shows and what it holds (a field of
/// [`super::softkeys::SoftKeys`]).
#[derive(Debug, Default)]
pub struct ExtraKeys {
	/// `#tn-ph-keys`.
	row:     NodeId,
	/// The phone shell's card, where the row rides while the shell shows.
	card:    NodeId,
	/// The built-in strip and its current left-to-right order.
	main:    NodeId,
	order:   Vec<RowKey>,
	/// Caps by key identity.
	caps:    [NodeId; ROW.len()],
	/// Each cap's chord, its letter (`.ek-cc`) and name (`.ek-cn`), where
	/// either ctrl layer gives it one.
	chords:  [Option<(NodeId, NodeId)>; ROW.len()],
	/// The strip of the user's own keys (`.ek-mine`).
	strip:   NodeId,
	/// The user's own keys, left to right.
	mine:    Vec<Mine>,
	/// The setting they were made from (`extra_keys`).
	spelled: Vec<String>,
	/// Whether the row shows.
	shown:   bool,
	/// What the row shows now.
	look:    Look,
	/// What the row was last drawn showing.
	painted: Option<Look>,
	/// A finger holding a cap.
	hold:    Hold,
}

/// Mounts the row into the phone shell's window card, hidden, and listens
/// for the keys it modifies.
pub fn mount(app: &mut Tern) {
	if !DRAWN {
		return;
	}
	let ui = &mut app.ui;
	let body = ui.body();
	let card = ui
		.query_all("#tn-ph-win")
		.ok()
		.and_then(|n| n.first().copied())
		.unwrap_or(body);
	// A press on the row leaves focus in the pane's input: the keyboard
	// stays up.
	let row = ui!(retain ui, card =>
		<div id="tn-ph-keys" role="toolbar" aria-label={tr!("phone.extrakeys.terminal_keys")} hidden
			on:pointerdown={|_, ev: &mut Event| ev.keep_focus()}/>
	);
	let strip = ui!(retain ui, row =>
		<div class="ek-mine" role="group" aria-label={tr!("phone.extrakeys.your_keys")} hidden/>
	);
	let main = ui.create(Tag::Div);
	ui.add_class(main, "ek-main");
	ui.append(row, main);
	let mut caps = [row; ROW.len()];
	let mut chords = [None; ROW.len()];
	for (i, (cap, chord)) in caps.iter_mut().zip(&mut chords).enumerate() {
		(*cap, *chord) = mount_cap(ui, main, i);
	}
	ui.on_capture_event(body, EventKind::KeyDown, held_key);
	app.phone_ui.softkeys.extra =
		ExtraKeys { row, card, main, caps, chords, strip, ..ExtraKeys::default() };
	sync_order(app);
	paint(app);
}

/// Move existing caps so gestures and modifier layers travel with each key.
fn sync_order(app: &mut Tern) {
	let order = &app.session.settings.key_row;
	let extra = &mut app.phone_ui.softkeys.extra;
	if extra.order == *order {
		return;
	}
	extra.order.clone_from(order);
	app.ui.set_scroll(extra.main, 0.0, 0.0);
	extra.look.held = Held::default();
	extra.look.locked = false;
	for key in RowKey::ALL {
		app.ui
			.set_attr(extra.caps[key as usize], "hidden", !order.contains(&key));
	}
	for &key in order {
		app.ui.append(extra.main, extra.caps[key as usize]);
	}
}

/// Mounts cap `i` into `row`: its face, its chord, `↑`'s History glyph,
/// and its press and hold. Returns the cap and its chord's letter and name,
/// which [`paint`] sets for a terminal or a chat.
fn mount_cap(ui: &mut Document, row: NodeId, i: usize) -> (NodeId, Option<(NodeId, NodeId)>) {
	let face = ROW[i];
	let cap = ui.create(Tag::Button);
	ui.append(row, cap);
	ui!(patch ui, cap =>
		<button class="ek-k tp-press" aria-label={crate::i18n::t(face.name)}
			on:click={move |doc, ev: &mut Event| {
				let clicks = ev.clicks;
				super::defer(doc, move |app| tap(app, i, clicks));
			}}/>
	);
	ui.on_event(cap, EventKind::PointerDown, move |doc, ev: &mut Event| {
		if SWIPES[i].is_some() {
			doc.set_state(row, Finger { cap: i, y: ev.y });
		} else {
			doc.take_state::<Finger>(row);
		}
		super::defer(doc, move |app| down(app, i));
	});
	if let Some(swipe) = SWIPES[i] {
		ui.on_event(cap, EventKind::PointerMove, move |doc, ev: &mut Event| {
			if doc
				.state::<Finger>(row)
				.is_some_and(|p| p.cap == i && p.y - ev.y >= SWIPE_PX)
			{
				// Deny the click during dispatch, before a queued lift can
				// produce the arrow as well as the page key.
				doc.take_state::<Finger>(row);
				doc.deny_click();
				super::defer(doc, move |app| slide(app, swipe.key));
			}
		});
	}
	// Lifted before [`HOLD_MS`], the press is a tap (the click).
	for kind in [EventKind::PointerUp, EventKind::PointerCancel] {
		ui.on_event(cap, kind, move |doc, _| {
			doc.take_state::<Finger>(row);
			super::defer(doc, cancel_hold);
		});
	}
	if i == CTRL {
		ui.add_class(cap, "ek-ctl");
		ui.set_attr(cap, "aria-pressed", "false");
		let mut lock = NodeId::default();
		let span = ui.create(Tag::Span);
		ui.append(cap, span);
		ui!(patch ui, span =>
			<span class="ek-l">
				<span class="ek-f">{face.label}</span>
				<span ref={&mut lock} class="ek-lock"/>
			</span>
		);
		stencil_kit::decorative_icon(ui, Icon::Lock, lock);
		return (cap, None);
	}
	if face.does == Does::Alt {
		ui.add_class(cap, "ek-alt");
		ui.set_attr(cap, "aria-pressed", "false");
	}
	let label = ui.create(Tag::Span);
	ui.append(cap, label);
	let icon = match face.does {
		Does::Paste => Some(Icon::Clipboard),
		Does::Press(Key::Enter) => Some(Icon::CornerDownLeft),
		Does::HideKeyboard => Some(Icon::Keyboard),
		_ => None,
	};
	if let Some(icon) = icon {
		ui.add_class(cap, "ek-nc");
		ui.add_class(label, "ek-l");
		stencil_kit::decorative_icon(ui, icon, label);
		return (cap, None);
	}
	ui!(patch ui, label =>
		<span class="ek-l"><span class="ek-f">{face.label}</span></span>
	);
	if let Some(swipe) = SWIPES[i] {
		let hint = ui.create(Tag::Span);
		ui.append(label, hint);
		ui!(patch ui, hint => <span class="ek-s" aria-hidden="true">{swipe.label}</span>);
	}
	if i == UP {
		let mark = ui.create(Tag::Span);
		ui.append(label, mark);
		ui!(patch ui, mark => <span class="ek-g" aria-hidden="true"/>);
		stencil_kit::decorative_icon(ui, Icon::History, mark);
	}
	let chord = CHORDS[i].map(|chord| {
		let (mut letter, mut name) = (NodeId::default(), NodeId::default());
		let wrap = ui.create(Tag::Span);
		ui.append(cap, wrap);
		ui!(patch ui, wrap =>
			<span class="ek-c">
				<span ref={&mut letter} class="ek-cc">{chord_label(chord)}</span>
				<span ref={&mut name} class="ek-cn">{crate::i18n::t(chord.name)}</span>
			</span>
		);
		(letter, name)
	});
	(cap, chord)
}

/// `^C` for Control-C.
fn chord_label(chord: Chord) -> String {
	format!("^{}", chord.letter.to_ascii_uppercase())
}

/// Shows the row while a touch client types into a pane's input.
///
/// Typing is into a pane's input (`typing`: `#panel.ph-typing`, which only
/// a touch client sets), in the layer the focused pane asks for: a chat's
/// (`chat`: its composer has the keys), else its program's; hidden, it lets
/// go of what it held. The user's own keys ride the row. Runs after
/// each press and render.
pub fn sync(app: &mut Tern, typing: bool, chat: bool) {
	if !DRAWN {
		return;
	}
	sync_order(app);
	sync_mine(app);
	place_row(app);
	let shown = typing && super::softkeys::key_row(app);
	if shown != app.phone_ui.softkeys.extra.shown {
		app.phone_ui.softkeys.extra.shown = shown;
		let row = app.phone_ui.softkeys.extra.row;
		app.ui.set_attr(row, "hidden", !shown);
		let panel = app.regions.panel;
		app.ui.toggle_class(panel, "ph-keys", shown);
		if !shown {
			app.ui
				.take_state::<Finger>(app.phone_ui.softkeys.extra.main);
			cancel_hold(app);
			let look = &mut app.phone_ui.softkeys.extra.look;
			look.held = Held::default();
			look.locked = false;
		}
	}
	if shown {
		let full = full_screen(app);
		let look = &mut app.phone_ui.softkeys.extra.look;
		look.full = full;
		look.chat = chat;
	}
	paint(app);
}

/// Puts the row where the window's foot is: in the phone shell's card
/// while the shell shows (it slides with the card), else in `<body>`.
fn place_row(app: &mut Tern) {
	let extra = &app.phone_ui.softkeys.extra;
	let parent = if phone::on(app) {
		extra.card
	} else {
		app.ui.body()
	};
	let row = extra.row;
	if app.ui.parent(row) != Some(parent) {
		app.ui.append(parent, row);
	}
}

/// Makes the strip's caps again when the user's keys changed
/// ([`crate::settings::Settings::extra_keys`]): a cap per key that names
/// keys, labelled by their keycaps; one that names none is left off, with
/// a warning (Settings says why). The strip shows while it has a cap, and
/// `html.ek-two` makes the row a row taller.
fn sync_mine(app: &mut Tern) {
	let settings = &app.session.settings;
	if app.phone_ui.softkeys.extra.spelled == settings.extra_keys {
		return;
	}
	let spelled = settings.extra_keys.clone();
	let keys: Vec<(String, Vec<Shortcut>)> = spelled
		.iter()
		.filter_map(|key| match keymap::extra_key(settings, key) {
			Ok(chords) => Some((key.clone(), chords)),
			Err(err) => {
				tracing::warn!(%err, "extra key left off the key row");
				None
			},
		})
		.collect();
	let extra = &mut app.phone_ui.softkeys.extra;
	let strip = extra.strip;
	let old = std::mem::take(&mut extra.mine);
	extra.spelled = spelled;
	for mine in old {
		app.ui.remove(mine.cap);
	}
	let ui = &mut app.ui;
	let mut mine = Vec::with_capacity(keys.len());
	for (i, (spelled, chords)) in keys.into_iter().enumerate() {
		let label = keymap::label(&keymap::caps(&chords));
		let cap = ui.create(Tag::Button);
		ui.append(strip, cap);
		ui!(patch ui, cap =>
			<button class="ek-k ek-u tp-press" aria-label={spelled}
				on:click={move |doc, _: &mut Event| super::defer(doc, move |app| press_mine(app, i))}>
				{label}
			</button>
		);
		mine.push(Mine { cap, chords });
	}
	ui.set_attr(strip, "hidden", mine.is_empty());
	let html = ui.root();
	ui.toggle_class(html, "ek-two", !mine.is_empty());
	app.phone_ui.softkeys.extra.mine = mine;
}

/// The user's key `i` was tapped: its chords go to the focused pane's
/// input in turn, as a hardware keyboard would press them; what ctrl and
/// alt hold stays for the next key.
fn press_mine(app: &mut Tern, i: usize) {
	let Some(chords) = app
		.phone_ui
		.softkeys
		.extra
		.mine
		.get(i)
		.map(|m| m.chords.clone())
	else {
		return;
	};
	for chord in chords {
		stroke(app, chord.key, chord.mods);
	}
}

/// Whether the focused pane's program shows the alternate screen.
pub(super) fn full_screen(app: &Tern) -> bool {
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| t.screen().alt_screen())
}

/// Whether the row shows.
#[cfg(native)]
pub(super) const fn shown(app: &Tern) -> bool {
	app.phone_ui.softkeys.extra.shown
}

/// Whether the shown row holds modifiers for the next character typed
/// ([`text`]).
pub(super) fn holds_mods(app: &Tern) -> bool {
	app.phone_ui.softkeys.extra.shown && app.phone_ui.softkeys.extra.look.held != Held::default()
}

/// Text the software keyboard typed into the focused pane: one character
/// while ctrl or alt is held goes as that chord instead (`true`), letting go
/// of them (a locked ctrl stays).
pub fn text(app: &mut Tern, text: &str) -> bool {
	if !holds_mods(app) {
		return false;
	}
	let held = app.phone_ui.softkeys.extra.look.held;
	let mut chars = text.chars();
	let (Some(c), None) = (chars.next(), chars.next()) else {
		return false;
	};
	let_go(app);
	press(app, typed_key(c), held);
	true
}

/// Whether the row shows ([`shown`]), over a phone's software keyboard: read
/// during dispatch.
pub(super) fn row_shown(doc: &Document) -> bool {
	doc.state::<HeldMods>(doc.body()).is_some_and(|h| h.shown)
}

/// Presses and releases `key` in the focused pane's input as a cap of the
/// row does.
///
/// It goes with no modifiers and whatever ctrl and alt hold left as it is
/// (the Terminal Actions sheet's Home, End, Page up and Page down).
pub fn press_key(app: &mut Tern, key: Key) {
	press(app, key, Held::default());
}

/// Breaks the line in the chat's composer the focused pane shows (`^J`, as on
/// the chat's ctrl layer: Return sends).
#[cfg(native)]
pub(super) fn press_new_line(app: &mut Tern) {
	press(app, Key::Char('j'), Held { ctrl: true, alt: false });
}

/// Where the row stands (automation state).
pub fn state(app: &Tern) -> Value {
	let extra = &app.phone_ui.softkeys.extra;
	let look = extra.look;
	let mine: Vec<String> = extra
		.mine
		.iter()
		.map(|m| app.ui.text_content(m.cap))
		.collect();
	let layer = if look.chat {
		"chat"
	} else if look.full {
		"full"
	} else {
		"prompt"
	};
	json!({
		"shown": extra.shown,
		"layer": layer,
		"mine": mine,
		"order": extra.order,
		"ctrl": look.held.ctrl,
		"locked": look.locked,
		"alt": look.held.alt,
	})
}

/// What cap `i` does when tapped now: ctrl's layer turns the others into
/// chords.
const fn does(look: Look, i: usize) -> Does {
	match chord(look, i) {
		Some(chord) if look.held.ctrl => Does::Press(Key::Char(chord.letter)),
		_ => ROW[i].does,
	}
}

/// Whether holding cap `i` opens History: `↑` at a prompt.
const fn history_on(look: Look, i: usize) -> bool {
	i == UP && !look.full && !look.chat
}

/// The chord ctrl's layer makes of cap `i`: a chat's or a terminal's.
const fn chord(look: Look, i: usize) -> Option<Chord> {
	if look.chat { CHAT_CHORDS[i] } else { CHORDS[i] }
}

/// Cap `i` was tapped (`clicks`: its click count, 2 for a double tap).
fn tap(app: &mut Tern, i: usize, clicks: u32) {
	let look = app.phone_ui.softkeys.extra.look;
	let does = does(look, i);
	// A paste goes after the word being typed, and a chord takes none of it.
	if matches!(does, Does::Ctrl | Does::Alt | Does::Paste) {
		app.stage.lend_terms(&mut app.session);
		finish_word(app);
		app.stage.reclaim_terms(&mut app.session);
	}
	match does {
		Does::Ctrl => ctrl(app, clicks),
		Does::Paste => {
			let_go(app);
			super::commands::Command::Paste.run(app);
		},
		Does::HideKeyboard => super::softkeys::resume(app, false),
		Does::Alt => {
			app.phone_ui.softkeys.extra.look.held.alt = !look.held.alt;
			paint(app);
		},
		Does::Press(key) => {
			let_go(app);
			press(app, key, look.held);
		},
	}
}

/// ctrl was tapped: it latches, a double tap locks it, and a tap on a held
/// or locked ctrl lets go.
fn ctrl(app: &mut Tern, clicks: u32) {
	let look = &mut app.phone_ui.softkeys.extra.look;
	let feel = match (look.held.ctrl, look.locked) {
		(false, _) => {
			look.held.ctrl = true;
			Haptic::Selection
		},
		(true, false) if clicks >= 2 => {
			look.locked = true;
			Haptic::Light
		},
		(true, _) => {
			look.held.ctrl = false;
			look.locked = false;
			Haptic::Selection
		},
	};
	paint(app);
	touch::haptic(app, feel);
}

/// A key went with what ctrl and alt held: alt lets go, and ctrl unless
/// locked.
fn let_go(app: &mut Tern) {
	let look = &mut app.phone_ui.softkeys.extra.look;
	look.held = Held { ctrl: look.held.ctrl && look.locked, alt: false };
	paint(app);
}

/// History, held `↑`: the History sheet, Tern's block log with this
/// folder's commands first ([`super::term_history`]).
fn history(app: &mut Tern) {
	super::term_history::open(app);
}

/// A finger went down on cap `i`: an arrow waits for a swipe up, and `↑`
/// at a prompt starts its hold. A sideways pan cancels the press.
fn down(app: &mut Tern, i: usize) {
	cancel_hold(app);
	let look = app.phone_ui.softkeys.extra.look;
	if look.held.ctrl || !history_on(look, i) {
		return;
	}
	let row = app.phone_ui.softkeys.extra.row;
	let timer = app
		.ui
		.after_for(row, HOLD_MS, |doc| super::defer(doc, held_long));
	app.phone_ui.softkeys.extra.hold = Hold::Pending(timer);
}

/// The finger rested [`HOLD_MS`] on `↑`: History opens, and the lift clicks
/// nothing.
fn held_long(app: &mut Tern) {
	if !matches!(app.phone_ui.softkeys.extra.hold, Hold::Pending(_)) {
		return;
	}
	app.ui.deny_click();
	app.phone_ui.softkeys.extra.hold = Hold::Spent;
	app.ui.take_state::<Finger>(app.phone_ui.softkeys.extra.row);
	touch::haptic(app, Haptic::Light);
	history(app);
}

/// A consumed arrow swipe presses its page key with the latched modifiers.
fn slide(app: &mut Tern, key: Key) {
	cancel_hold(app);
	let held = app.phone_ui.softkeys.extra.look.held;
	let_go(app);
	press(app, key, held);
}

/// Drops the pending History hold.
fn cancel_hold(app: &mut Tern) {
	if let Hold::Pending(timer) = std::mem::take(&mut app.phone_ui.softkeys.extra.hold) {
		app.ui
			.cancel_timer_for(app.phone_ui.softkeys.extra.row, timer);
	}
}

/// Cached held modifiers synced onto `<body>` so [`held_key`] updates
/// `KeyDown` events synchronously during capture.
#[derive(Clone, Copy, Default)]
struct HeldMods {
	shown:        bool,
	add:          Modifiers,
	after_let_go: Modifiers,
}

/// Draws the row as [`ExtraKeys::look`] says: the layer, ctrl's chords (a
/// chat's or a terminal's), what ctrl and alt hold, the lock, and the caps'
/// accessible names.
fn paint(app: &mut Tern) {
	let shown = app.phone_ui.softkeys.extra.shown;
	let look = app.phone_ui.softkeys.extra.look;
	let add = if look.held == Held::default() {
		Modifiers::default()
	} else {
		modifiers(app, look.held)
	};
	let next_held = Held { ctrl: look.held.ctrl && look.locked, alt: false };
	let after_let_go = if next_held == Held::default() {
		Modifiers::default()
	} else {
		modifiers(app, next_held)
	};
	let body = app.ui.body();
	app.ui
		.set_state(body, HeldMods { shown, add, after_let_go });
	let extra = &app.phone_ui.softkeys.extra;
	if extra.painted == Some(look) {
		return;
	}
	let chat_changed = extra.painted.is_none_or(|was| was.chat != look.chat);
	let (row, caps, chords) = (extra.row, extra.caps, extra.chords);
	app.phone_ui.softkeys.extra.painted = Some(look);
	let ui = &mut app.ui;
	ui.toggle_class(row, "ek-full", look.full || look.chat);
	ui.toggle_class(row, "ek-chords", look.held.ctrl);
	if chat_changed {
		let aria = if look.chat {
			tr!("phone.extrakeys.chat_keys")
		} else {
			tr!("phone.extrakeys.terminal_keys")
		};
		ui.set_attr(row, "aria-label", aria);
		// A cap with no chord in this layer (`.ek-nc`) keeps its face.
		for (i, (&cap, nodes)) in caps.iter().zip(chords).enumerate() {
			let Some((letter, name)) = nodes else {
				continue;
			};
			let chord = chord(look, i);
			ui.toggle_class(cap, "ek-nc", chord.is_none());
			if let Some(chord) = chord {
				ui.set_text(letter, &chord_label(chord));
				ui.set_text(name, &crate::i18n::t(chord.name));
			}
		}
	}
	let pressed = |on: bool| if on { "true" } else { "false" };
	ui.set_attr(caps[CTRL], "aria-pressed", pressed(look.held.ctrl));
	ui.toggle_class(caps[CTRL], "ek-locked", look.locked);
	for (i, &cap) in caps.iter().enumerate() {
		if ROW[i].does == Does::Alt {
			ui.set_attr(cap, "aria-pressed", pressed(look.held.alt));
		}
		ui.set_attr(cap, "aria-label", label(look, i));
	}
	// A held ctrl or alt turns a terminal's suggestions off.
	super::secure::sync(app);
}

/// Cap `i`'s accessible name in `look`: off ctrl's layer an arrow says what
/// a swipe up presses.
fn label(look: Look, i: usize) -> String {
	let name = face_label(look, i);
	match SWIPES[i] {
		Some(swipe) if !look.held.ctrl => {
			tr!("phone.extrakeys.swipe_up_for", key = name, alt = crate::i18n::t(swipe.name))
		},
		_ => name,
	}
}

/// Cap `i`'s accessible name in `look`, its swipe aside.
fn face_label(look: Look, i: usize) -> String {
	match chord(look, i) {
		Some(chord) if look.held.ctrl => {
			tr!(
				"phone.extrakeys.control_chord",
				letter = chord.letter.to_ascii_uppercase().to_string(),
				name = crate::i18n::t(chord.name)
			)
		},
		_ if i == CTRL && look.locked => tr!("phone.extrakeys.control_locked").into_owned(),
		_ if history_on(look, i) => {
			tr!("phone.extrakeys.hold_for_history", key = crate::i18n::t(ROW[i].name))
		},
		_ => crate::i18n::t(ROW[i].name).into_owned(),
	}
}

/// A key going down in the focused pane's input (capture; a chat's composer
/// has it too) while ctrl or alt is held: a key the software keyboard sends
/// (Return, delete) or a hardware key takes them too, and they let go (a
/// locked ctrl stays).
fn held_key(doc: &mut Document, ev: &mut Event) {
	let Some(state) = doc.state::<HeldMods>(doc.body()).copied() else {
		return;
	};
	if !state.shown || state.add == Modifiers::default() || !doc.has_class(ev.target, "tv-input") {
		return;
	}
	ev.mods.secondary |= state.add.secondary;
	ev.mods.alt |= state.add.alt;
	ev.mods.primary |= state.add.primary;
	doc.set_state(doc.body(), HeldMods {
		shown:        state.shown,
		add:          state.after_let_go,
		after_let_go: state.after_let_go,
	});
	super::defer(doc, let_go);
}

/// Presses and releases `key` in the focused pane's input with `held`, as
/// a hardware keyboard would ([`stroke`]).
fn press(app: &mut Tern, key: Key, held: Held) {
	let mods = modifiers(app, held);
	stroke(app, key, mods);
}

/// Presses and releases `key` with `mods` (as this host reports them) in
/// the focused pane's input, as a hardware keyboard would: a character key
/// nothing took without Control or ⌘ (Alt where Option types, as on a Mac
/// standing in for a phone) types its character ([`typed`]).
fn stroke(app: &mut Tern, key: Key, mods: Modifiers) {
	let (code, unshifted) = key.us_physical();
	let physical = Physical { code, unshifted };
	let typed = typed(key, mods);
	let key = key.lowercase();
	let down = InputEvent::KeyDown { key, mods, repeat: false, physical };
	// As from the window: the keymap claims what is its own as things stand,
	// and the grids have their programs to type into.
	super::keys::publish(app);
	app.stage.lend_terms(&mut app.session);
	finish_word(app);
	let taken = app.ui.handle_input(down);
	if !taken && let Some(c) = typed {
		app.ui.handle_input(InputEvent::Text(c.to_string()));
	}
	app.ui
		.handle_input(InputEvent::KeyUp { key, mods, physical });
	app.stage.reclaim_terms(&mut app.session);
}

/// Ends the word the software keyboard is composing in the focused
/// terminal's cells, which keeps the row's keys from the program until then
/// ([`stencil_termview::finish_composition`]). The grids have their terms.
fn finish_word(app: &mut Tern) {
	let Some(root) = app
		.ui
		.focused()
		.filter(|&input| app.ui.has_class(input, "tv-input"))
		.and_then(|input| app.ui.ancestors(input).find(|&a| app.ui.has_class(a, "tv")))
	else {
		return;
	};
	stencil_termview::finish_composition(&mut app.ui, root);
}

/// The character `key` types with `mods` when no shortcut takes it: none
/// under Control or ⌘, a letter in capitals under Shift.
fn typed(key: Key, mods: Modifiers) -> Option<char> {
	if mods.primary || mods.secondary {
		return None;
	}
	stencil_termview::typed_char(key, mods.shift)
}

/// The key that types `c` (Space for a space).
const fn typed_key(c: char) -> Key {
	if c == ' ' { Key::Space } else { Key::Char(c) }
}

/// `held` as this host's keyboard reports the keys (a PC's Ctrl is `primary`).
fn modifiers(app: &Tern, held: Held) -> Modifiers {
	let keys = stencil_ui::Held { ctrl: held.ctrl, alt: held.alt, ..Default::default() };
	keys.modifiers(app.session.settings.keyboard().keymap())
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Every cap's ctrl chord is Control and its letter, and ctrl keeps its
	/// place; off the ctrl layer the caps do what their layer says.
	#[test]
	fn ctrl_turns_the_other_caps_into_their_chords() {
		let latched = Look { held: Held { ctrl: true, alt: false }, ..Look::default() };
		let chords: String = (0..8)
			.filter_map(|i| match does(latched, i) {
				Does::Press(Key::Char(c)) => Some(c),
				_ => None,
			})
			.collect();
		assert_eq!(chords, "cdrlzae");
		assert_eq!(does(latched, CTRL), Does::Ctrl);
		assert_eq!(label(latched, 0), "Control-C, stop");
		assert_eq!(does(Look::default(), 0), Does::Press(Key::Escape));
		assert_eq!(does(Look::default(), UP), Does::Press(Key::Up));
	}

	/// A prompt, a full-screen program and a chat all get the four arrows:
	/// a command line needs ← and → as much as a program does. Only `↑` at
	/// a prompt holds for History.
	#[test]
	fn every_layer_gets_the_four_arrows() {
		let looks = [Look::default(), Look { full: true, ..Look::default() }, Look {
			chat: true,
			..Look::default()
		}];
		for look in looks {
			let keys: Vec<Does> = (4..8).map(|i| does(look, i)).collect();
			assert_eq!(
				keys,
				[Key::Left, Key::Down, Key::Up, Key::Right]
					.map(Does::Press)
					.to_vec(),
				"{look:?}"
			);
		}
		assert_eq!(label(looks[0], UP), "Up, hold for history, swipe up for Page up");
		assert_eq!(label(looks[1], UP), "Up, swipe up for Page up");
		assert_eq!(label(looks[2], 4), "Left, swipe up for Home");
		assert!((0..8).all(|i| !history_on(looks[1], i) && !history_on(looks[2], i)));
	}

	#[test]
	#[cfg(native)]
	fn reordered_key_row_pastes_then_dismisses_without_typing() {
		use std::path::PathBuf;

		use crate::{session::Session, settings::Settings, view::Paste};

		let settings =
			Settings { key_row: vec![RowKey::Paste, RowKey::HideKeyboard], ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None).run(&mut app).expect("phone");
		app.render();
		let id = app.session.focus_id().expect("a pane");
		let input = app.stage.grid(&app.ui, id).expect("grid").input();
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);
		app.render();
		let keys = app
			.ui
			.query_all(".ek-main > .ek-k:not([hidden])")
			.expect("caps");
		let [paste, hide] = keys[..] else {
			panic!("expected only two keys");
		};
		app.ui.click(paste);
		app.drain_deferred();
		assert_eq!(app.input.paste.take(), Some(Paste::Pane));
		assert_eq!(app.ui.focused(), Some(input));
		app.ui.click(hide);
		app.drain_deferred();
		assert!(!app.phone_ui.softkeys.extra.shown);
		assert_ne!(app.ui.focused(), Some(input));
	}

	/// Swiping up on an arrow presses its page key at a prompt and in a
	/// chat alike, with a latched ctrl, instead of the arrow (and `↑` opens
	/// no History); a tap, or a swipe short of [`SWIPE_PX`], is the arrow.
	#[test]
	#[cfg(native)]
	fn swiping_up_an_arrow_presses_its_page_key() {
		use std::{cell::RefCell, path::PathBuf, rc::Rc};

		use stencil_ui::{Pointer, PointerButton, PointerType};

		use crate::{
			session::Session,
			settings::{Settings, ShowKeyRow},
		};

		let settings = Settings { show_key_row: ShowKeyRow::Always, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		let id = app.session.focus_id().expect("a pane");
		let grid = app.stage.grid(&app.ui, id).expect("its grid");
		let (dock, input) = (grid.dock(), grid.input());
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);
		app.render();
		assert_eq!(state(&app)["layer"], "prompt");

		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = Rc::clone(&seen);
		let body = app.ui.body();
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				log.borrow_mut()
					.push((ev.key, ev.mods.secondary || ev.mods.primary));
			});
		let swipe = |app: &mut Tern, i: usize, up: f32| {
			let cap = app.phone_ui.softkeys.extra.caps[i];
			let at = app.ui.rect(cap).raw().center();
			let pointer = Pointer { kind: PointerType::Touch, id: 7, ..Pointer::MOUSE };
			let (button, mods) = (PointerButton::Primary, Modifiers::default());
			let mut send = |event| {
				app.ui.handle_input(event);
				app.drain_deferred();
			};
			send(InputEvent::PointerDown { x: at.x, y: at.y, button, clicks: 1, pointer, mods });
			for step in [up / 2.0, up] {
				let y = at.y - step;
				send(InputEvent::PointerMove { x: at.x, y, pointer, mods });
			}
			let y = at.y - up;
			send(InputEvent::PointerUp { x: at.x, y, button, pointer, mods });
		};
		swipe(&mut app, 4, 24.0);
		swipe(&mut app, UP, 24.0);
		swipe(&mut app, 7, SWIPE_PX / 4.0);
		assert_eq!(
			super::super::term_history::state(&app)["open"],
			false,
			"a swipe on ↑ opens no History"
		);

		let ui = &mut app.ui;
		ui!(retain ui, dock =>
			<div class="sf-region sf-dock">
				<div data-composer-part="composer"/>
			</div>
		);
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);
		app.render();
		assert_eq!(state(&app)["layer"], "chat");
		swipe(&mut app, 5, 24.0);
		tap(&mut app, CTRL, 1);
		swipe(&mut app, 7, 24.0);
		assert_eq!(*seen.borrow(), [
			(Some(Key::Home), false),
			(Some(Key::PageUp), false),
			(Some(Key::Right), false),
			(Some(Key::PageDown), false),
			(Some(Key::End), true),
		]);
	}

	/// The software keyboard's Space accepts the suggestion omp's empty
	/// composer shows, as `→` and past the user's shortcuts, once until omp
	/// answers; anywhere else it types.
	#[test]
	#[cfg(native)]
	fn space_accepts_a_suggestion_once_and_only_in_omps_empty_composer_on_a_phone() {
		use std::path::PathBuf;

		use crate::{
			session::{Session, tests::heard_pane},
			settings::Settings,
		};

		struct Case {
			phone: bool,
			app:   &'static str,
			role:  &'static str,
			draft: &'static str,
			ghost: &'static str,
		}
		const OMP: Case =
			Case { phone: true, app: "omp", role: "omp.editor", draft: "", ghost: "open a PR" };

		// What the program gets for each of `commits`, showing `answer` (its
		// text and ghost) once it has them, then for one more Space.
		let typed = |case: Case, commits: &[&str], answer: Option<(&str, &str)>| {
			let keybinds = json!({"right": "split_right", "space": "split_right"});
			let settings = Settings {
				keybinds: serde_json::from_value(keybinds).expect("binds"),
				..Settings::default()
			};
			let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
			app.ui.set_viewport(390.0, 844.0, 1.0);
			if case.phone {
				phone::Script::Phone(None).run(&mut app).expect("phone");
			}
			let id = app.session.focus_id().expect("a pane");
			let (_inbox, written) = heard_pane(&mut app.session, id);
			let feed = |app: &mut Tern, bytes: String| {
				let term = app.session.pane_mut(id).expect("the pane").term.as_mut();
				let term = term.expect("its terminal");
				term.screen_mut().feed(bytes.as_bytes());
				app.render();
				app.drain_deferred();
			};
			let hello = json!({"q": "hello", "v": [1], "app": case.app, "features": ["edit", "send"]});
			let open = json!({"id": "s1", "mode": "inline", "chat": true});
			let frame = json!({"sf": "s1", "s": 1, "ops": [
				["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
					{"id": "composer", "k": "col", "p": {"role": case.role}, "c": [
						{"id": "ed", "k": "editor", "p": {
							"text": case.draft, "cursor": case.draft.len(), "ghost": case.ghost,
						}},
					]},
				]}],
				["focus", "ed"],
			]});
			feed(
				&mut app,
				format!("\x1b_tsp;q;{hello}\x1b\\\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\"),
			);
			let input = app.stage.grid(&app.ui, id).expect("its grid").input();
			app.ui.focus(input);
			if case.phone {
				super::super::softkeys::resume(&mut app, true);
			}
			app.render();
			app.drain_deferred();
			assert_eq!(app.phone_ui.softkeys.extra.shown, case.phone);
			written.lock().clear();
			let commit = |app: &mut Tern, commits: &[&str]| {
				super::super::keys::publish(app);
				app.stage.lend_terms(&mut app.session);
				for &text in commits {
					app.ui.handle_input(InputEvent::Text(text.into()));
				}
				app.stage.reclaim_terms(&mut app.session);
				app.drain_deferred();
			};
			commit(&mut app, commits);
			if let Some((text, ghost)) = answer {
				let frame = json!({"sf": "s1", "s": 2, "ops": [
					["set", "ed", {"text": text, "cursor": text.len(), "ghost": ghost}],
				]});
				feed(&mut app, format!("\x1b_tsp;f;{frame}\x1b\\"));
				commit(&mut app, &[" "]);
			}
			assert_eq!(app.session.panes.len(), 1, "no shortcut ran");
			String::from_utf8(std::mem::take(&mut *written.lock())).expect("text")
		};
		assert_eq!(typed(OMP, &[" "], None), "\x1b[C", "accepted");
		// Both before omp's next frame, as over a slow link.
		assert_eq!(typed(OMP, &[" ", " ", "x"], None), "\x1b[C x", "accepted once, in order");
		assert_eq!(typed(OMP, &[" "], Some(("open a PR", ""))), "\x1b[C ", "goes on typing");
		assert_eq!(typed(OMP, &[" "], Some(("", "run CI"))), "\x1b[C\x1b[C", "a new suggestion");
		assert_eq!(
			typed(Case { draft: "open", ghost: " a PR", ..OMP }, &[" "], None),
			" ",
			"a draft"
		);
		assert_eq!(typed(Case { ghost: "", ..OMP }, &[" "], None), " ", "no suggestion");
		assert_eq!(typed(Case { app: "chat", ..OMP }, &[" "], None), " ", "another program's");
		assert_eq!(typed(Case { role: "form", ..OMP }, &[" "], None), " ", "another field of omp's");
		assert_eq!(typed(Case { phone: false, ..OMP }, &[" "], None), " ", "a computer");
	}

	/// The character a key types where no shortcut takes it: none under
	/// Control or ⌘, a capital under Shift (a user's `shift+a`).
	#[test]
	fn a_chord_types_only_without_control() {
		let shift = Modifiers { shift: true, ..Modifiers::default() };
		let ctrl = Modifiers { secondary: true, ..Modifiers::default() };
		let pc_ctrl = Modifiers { primary: true, ..Modifiers::default() };
		assert_eq!(typed(Key::Char('%'), Modifiers::default()), Some('%'));
		assert_eq!(typed(Key::Char('a'), shift), Some('A'));
		assert_eq!(typed(Key::Space, Modifiers::default()), Some(' '));
		assert_eq!(typed(Key::Char('b'), ctrl), None);
		assert_eq!(typed(Key::Char('b'), pc_ctrl), None);
		assert_eq!(typed(Key::Delete, Modifiers::default()), None);
	}

	/// With the phone shell off (a phone on its side), a touch client still
	/// gets the row at the window's foot while it types into a pane, and
	/// the user's keys ride over it: a cap per key that names keys, which
	/// presses its chords in turn.
	#[test]
	#[cfg(native)]
	fn the_row_rides_the_keyboard_without_the_shell_with_the_users_keys() {
		use std::{cell::RefCell, path::PathBuf, rc::Rc};

		use crate::{session::Session, settings::Settings};

		let settings = Settings {
			extra_keys: vec![
				String::from("ctrl+b>%"),
				String::from("hyper+x"),
				String::from("ctrl+alt+delete"),
			],
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(844.0, 390.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		assert!(!phone::on(&app), "too wide for the phone shell");
		let id = app.session.focus_id().expect("a pane");
		let input = app.stage.grid(&app.ui, id).expect("its grid").input();
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);

		let extra = &app.phone_ui.softkeys.extra;
		assert!(extra.shown, "the row rides the keyboard");
		assert_eq!(app.ui.attr(extra.row, "hidden"), None);
		assert_eq!(app.ui.parent(extra.row), Some(app.ui.body()), "at the window's foot");
		let mine = &state(&app)["mine"];
		assert_eq!(mine.as_array().map(Vec::len), Some(2), "the key naming none is left off");
		assert!(app.ui.has_class(app.ui.root(), "ek-two"));

		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = Rc::clone(&seen);
		let body = app.ui.body();
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				log.borrow_mut()
					.push((ev.key, ev.mods.secondary || ev.mods.primary));
			});
		press_mine(&mut app, 0);
		assert_eq!(*seen.borrow(), [(Some(Key::Char('b')), true), (Some(Key::Char('%')), false)]);
	}

	/// With a chat's composer focused on the phone shell the row rides the
	/// keyboard with the arrows, and its caps reach the composer as a
	/// hardware keyboard's keys would: a latched ctrl or alt goes with the
	/// next key the row or the keyboard sends, and ctrl's layer leaves the
	/// shell's clear to a terminal, its arrow going with Control, and makes
	/// suspend's cap a new line.
	#[test]
	#[cfg(native)]
	fn a_chats_composer_gets_the_row_as_hardware_keys() {
		use std::{cell::RefCell, path::PathBuf, rc::Rc};

		use crate::{
			session::Session,
			settings::{Settings, ShowKeyRow},
		};

		let settings = Settings { show_key_row: ShowKeyRow::Always, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		assert!(phone::on(&app), "the phone shell");
		let id = app.session.focus_id().expect("a pane");
		let grid = app.stage.grid(&app.ui, id).expect("its grid");
		let (dock, input) = (grid.dock(), grid.input());
		let ui = &mut app.ui;
		ui!(retain ui, dock =>
			<div class="sf-region sf-dock">
				<div data-composer-part="composer"/>
			</div>
		);
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);

		assert!(app.phone_ui.softkeys.extra.shown, "the row rides the keyboard in a chat");
		assert_eq!(state(&app)["layer"], "chat");
		assert!(app.ui.has_class(app.phone_ui.softkeys.extra.row, "ek-full"), "no History glyph");
		let chat = app.phone_ui.softkeys.extra.look;
		assert!((0..8).all(|i| !history_on(chat, i)), "no History");
		let latched = Look { held: Held { ctrl: true, alt: false }, ..chat };
		assert_eq!(label(latched, 0), "Control-C, clear");
		assert_eq!(does(latched, 4), Does::Press(Key::Left), "no ^L clear in a chat");
		assert_eq!(does(latched, 5), Does::Press(Key::Char('j')), "^J breaks the line in a chat");
		assert_eq!(label(latched, 5), "Control-J, new line");
		let cap = app.phone_ui.softkeys.extra.caps[5];
		assert!(app.ui.text_content(cap).contains("^J"), "the cap shows ^J, not ^Z");

		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = Rc::clone(&seen);
		let body = app.ui.body();
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				let ctrl = ev.mods.secondary || ev.mods.primary;
				log.borrow_mut().push((ev.key, ctrl, ev.mods.alt));
			});
		tap(&mut app, 4, 1);
		tap(&mut app, CTRL, 1);
		tap(&mut app, 0, 1);
		tap(&mut app, CTRL, 1);
		tap(&mut app, 4, 1);
		tap(&mut app, CTRL, 1);
		assert!(text(&mut app, "e"), "the keyboard's letter goes as ^E");
		tap(&mut app, 3, 1);
		tap(&mut app, RowKey::Enter as usize, 1);
		app.drain_deferred();
		tap(&mut app, 0, 1);
		assert_eq!(*seen.borrow(), [
			(Some(Key::Left), false, false),
			(Some(Key::Char('c')), true, false),
			(Some(Key::Left), true, false),
			(Some(Key::Char('e')), true, false),
			(Some(Key::Enter), false, true),
			(Some(Key::Escape), false, false),
		]);
	}

	/// The phone client with the keyboard up over its pane, `show` chosen:
	/// the app, the pane and the pane's input.
	#[cfg(native)]
	fn typing(show: crate::settings::ShowKeyRow) -> (Tern, u64, NodeId) {
		use crate::{session::Session, settings::Settings};

		let settings = Settings {
			show_key_row: show,
			extra_keys: vec![String::from("ctrl+b>%")],
			..Settings::default()
		};
		let mut app = Tern::new(Session::new(settings, std::path::PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 508.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		let id = app.session.focus_id().expect("a pane");
		let input = app.stage.grid(&app.ui, id).expect("its grid").input();
		app.ui.focus(input);
		super::super::softkeys::resume(&mut app, true);
		(app, id, input)
	}

	/// Runs what printed `bytes` in pane `id`.
	#[cfg(native)]
	fn play(app: &mut Tern, id: u64, bytes: &[u8]) {
		let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..stencil_term::Config::default()
		});
		screen.feed(bytes);
		app.session.pane_mut(id).expect("the pane").term = Some(stencil_term::Terminal::remote(
			screen,
			crate::session::tests::Played,
			&stencil_term::Inbox::new(),
		));
		app.render();
	}

	/// Runs omp in pane `id`: a chat, whose composer has a + as omp reads
	/// pastes.
	#[cfg(native)]
	fn dock_composer(app: &mut Tern, id: u64) {
		let mut term = super::super::surface::omp_chat(json!({}), crate::session::tests::Played);
		term.screen_mut().feed(PASTES);
		app.session.pane_mut(id).expect("the pane").term = Some(term);
		app.render();
	}

	/// Turns on paste events (mode 5522), as omp does.
	#[cfg(native)]
	const PASTES: &[u8] = b"\x1b[?5522h";

	/// Whether the row shows, the pane ending where it starts, or at the
	/// window's foot without it.
	#[cfg(native)]
	fn row_shows(app: &mut Tern) -> bool {
		let now = app.ui.now;
		app.ui.update(now + 1000.0);
		let extra = &app.phone_ui.softkeys.extra;
		let shown = app.ui.attr(extra.row, "hidden").is_none();
		let row = app.ui.rect(extra.row).raw();
		let pane = app.ui.rect(app.regions.panel).raw();
		let end = if shown { row.y } else { app.ui.viewport.h };
		assert!((pane.y + pane.h - end).abs() < 0.5, "shown {shown}: the pane ends at {pane:?}");
		shown
	}

	/// Show key row decides where the row rides the keyboard: over both a
	/// chat and a terminal, a terminal alone, or neither, the user's keys
	/// with it.
	#[test]
	#[cfg(native)]
	fn show_key_row_picks_chats_and_terminals() {
		use crate::settings::ShowKeyRow;

		for (show, terminal, chat) in [
			(ShowKeyRow::Always, true, true),
			(ShowKeyRow::Terminals, true, false),
			(ShowKeyRow::Never, false, false),
		] {
			let (mut app, id, _) = typing(show);
			assert_eq!(row_shows(&mut app), terminal, "{show:?} in a terminal");
			dock_composer(&mut app, id);
			assert_eq!(row_shows(&mut app), chat, "{show:?} in a chat");
			let mine = app.phone_ui.softkeys.extra.mine[0].cap;
			assert_eq!(app.ui.rect(mine).raw().h > 0.0, chat, "{show:?}: the user's keys");
		}
	}

	/// The choice changing, or the focus moving between a chat and a
	/// terminal, moves the row at once: the keyboard stays up, and a ctrl
	/// latched or locked and an alt go with the row.
	#[test]
	#[cfg(native)]
	fn the_row_goes_and_comes_with_the_keyboard_up() {
		use crate::settings::ShowKeyRow;

		let (mut app, chat, input) = typing(ShowKeyRow::Always);
		dock_composer(&mut app, chat);
		assert!(row_shows(&mut app));
		tap(&mut app, CTRL, 1);
		tap(&mut app, CTRL, 2);
		tap(&mut app, RowKey::Alt as usize, 1);
		assert_eq!(state(&app)["locked"], true);
		let choose = |app: &mut Tern, show: ShowKeyRow| {
			super::super::defer(&mut app.ui, move |app| app.session.settings.show_key_row = show);
			app.drain_deferred();
		};
		choose(&mut app, ShowKeyRow::Terminals);
		assert!(!row_shows(&mut app), "the choice takes effect at once");
		let row = state(&app);
		assert_eq!([&row["ctrl"], &row["locked"], &row["alt"]], [false, false, false]);
		assert!(!text(&mut app, "e"), "the next letter is typed plain");
		assert_eq!(app.ui.focused(), Some(input), "the chat keeps the keys");
		assert!(super::super::softkeys::engaged(&app), "the keyboard stays up");

		app.session.new_tab();
		app.render();
		let terminal = app.session.focus_id().expect("the new tab's pane");
		assert_ne!(terminal, chat);
		let theirs = app.stage.grid(&app.ui, terminal).expect("its grid").input();
		assert_eq!(app.ui.focused(), Some(theirs), "typing goes on in the terminal");
		assert!(row_shows(&mut app), "a terminal has the row");
		tap(&mut app, CTRL, 1);
		assert!(holds_mods(&app));

		app.session.focus(chat);
		app.render();
		assert_eq!(app.ui.focused(), Some(input), "typing goes on in the chat");
		assert!(!row_shows(&mut app), "a chat has none");
		assert_eq!(state(&app)["ctrl"], false, "ctrl let go with the row");

		choose(&mut app, ShowKeyRow::Always);
		assert!(row_shows(&mut app));
		assert_eq!(app.ui.focused(), Some(input));
	}

	/// A program that takes the pane over from the chat (an editor omp
	/// opened) and omp's interactive console are terminals, with the row.
	#[test]
	#[cfg(native)]
	fn a_terminal_over_a_chat_keeps_the_row() {
		use crate::settings::ShowKeyRow;

		let (mut app, id, _) = typing(ShowKeyRow::Terminals);
		dock_composer(&mut app, id);
		assert!(!row_shows(&mut app));

		let feed = |app: &mut Tern, bytes: &[u8]| {
			let term = app.session.pane_mut(id).and_then(|p| p.term.as_mut());
			term.expect("its terminal").screen_mut().feed(bytes);
			app.render();
		};
		let recording = include_str!("../../goldens/fixtures/omp-console-minimized.jsonl");
		let minimized = recording.rfind(r#"{"t":"#).expect("a line");
		let minimized = recording[..minimized]
			.rfind(r#""s":2,"#)
			.expect("the second frame");
		let minimized = recording[..minimized].rfind('\n').expect("its line") + 1;
		let (shown, minimized) = recording.split_at(minimized);
		play(&mut app, id, &[&super::super::surface::recorded(shown)[..], PASTES].concat());
		assert!(row_shows(&mut app), "omp's console");
		feed(&mut app, &super::super::surface::recorded(minimized));
		assert!(!row_shows(&mut app), "the composer has the keys again");

		feed(&mut app, b"\x1b[?1049h");
		assert!(row_shows(&mut app), "a full-screen program");
		feed(&mut app, b"\x1b[?1049l");
		assert!(!row_shows(&mut app));
	}

	/// Opens the + menu of pane `id`'s composer: its rows.
	#[cfg(native)]
	fn plus_menu(app: &mut Tern, id: u64) -> Vec<NodeId> {
		let plus = app.ui.query_all(".sf-attach").expect("selector")[0];
		super::super::attach::menu(app, id, plus);
		let now = app.ui.now;
		app.ui.update(now + 1000.0);
		// The one opened before may still be on its way out.
		let menus = app.ui.query_all(".tn-attach-menu").expect("menus");
		let &menu = menus.last().expect("the menu");
		app.ui.query_all_in(menu, ".mi").expect("rows")
	}

	/// A finger's tap on the one of `rows` labelled `label`.
	#[cfg(native)]
	fn tap_row(app: &mut Tern, rows: &[NodeId], label: &str) {
		use stencil_ui::{Pointer, PointerButton, PointerType};

		let &row = rows
			.iter()
			.find(|&&row| app.ui.text_content(row).contains(label))
			.expect(label);
		let at = app.ui.rect(row).raw().center();
		let pointer = Pointer { kind: PointerType::Touch, id: 5, ..Pointer::MOUSE };
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let (x, y) = (at.x, at.y);
		app.ui
			.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		app.drain_deferred();
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
		app.drain_deferred();
	}

	/// The composer's + offers New line and Escape while no row rides the
	/// keyboard, and each reaches the composer with the keyboard still up;
	/// under the row, which has both, it offers what to attach alone.
	#[test]
	#[cfg(native)]
	fn a_chat_without_the_row_has_its_keys_in_the_plus_menu() {
		use std::{cell::RefCell, rc::Rc};

		use crate::settings::ShowKeyRow;

		let (mut app, id, input) = typing(ShowKeyRow::Terminals);
		dock_composer(&mut app, id);
		let body = app.ui.body();
		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = Rc::clone(&seen);
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				let ctrl = ev.mods.secondary || ev.mods.primary;
				log.borrow_mut().push((ev.key, ctrl));
			});
		for label in ["New line", "Escape"] {
			let rows = plus_menu(&mut app, id);
			tap_row(&mut app, &rows, label);
			assert!(!super::super::menus::is_open(&app), "{label} closes the menu");
			assert_eq!(app.ui.focused(), Some(input), "{label}: the composer has the keys");
			assert!(super::super::softkeys::engaged(&app), "{label}: the keyboard stays up");
		}
		assert_eq!(*seen.borrow(), [(Some(Key::Char('j')), true), (Some(Key::Escape), false)]);

		app.session.settings.show_key_row = ShowKeyRow::Always;
		app.render();
		assert_eq!(plus_menu(&mut app, id).len(), 3, "the row has the keys");
	}

	/// A notification brings another pane forward under the open + menu: the
	/// menu's keys were the chat's, so the program there gets none of them.
	#[test]
	#[cfg(native)]
	fn the_plus_menus_keys_never_reach_another_pane() {
		use std::{cell::RefCell, rc::Rc};

		use crate::settings::ShowKeyRow;

		let (mut app, chat, _) = typing(ShowKeyRow::Terminals);
		dock_composer(&mut app, chat);
		app.session.new_tab();
		app.render();
		let other = app.session.focus_id().expect("the new tab's pane");
		assert_ne!(other, chat);
		let theirs = app.stage.grid(&app.ui, other).expect("its grid").input();
		let body = app.ui.body();
		let seen = Rc::new(RefCell::new(Vec::new()));
		let log = Rc::clone(&seen);
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				log.borrow_mut().push(ev.key);
			});
		for label in ["New line", "Escape"] {
			app.session.focus(chat);
			app.render();
			// The chat heard of its focus before the menu opened: heard later,
			// it would claim the focus back from the other pane.
			app.ui.dispatch_pending();
			app.drain_deferred();
			let rows = plus_menu(&mut app, chat);
			super::super::notices::bring_forward(&mut app, Some(other));
			assert!(super::super::menus::is_open(&app), "{label}: the menu is still there to tap");
			tap_row(&mut app, &rows, label);
			assert!(!super::super::menus::is_open(&app), "{label} closes the menu");
			assert_eq!(app.session.focus_id(), Some(other), "{label}: the other pane stays in front");
			assert!(seen.borrow().is_empty(), "{label} is the chat's alone");
			assert_eq!(app.ui.focused(), Some(theirs), "{label}: typing goes on in the other pane");
		}
	}

	/// What docks a field but no composer with a + has no New line or Escape
	/// but the row's: a program's plain editor (the SDK's chat example), and
	/// a composer whose program reads no pastes.
	#[test]
	#[cfg(native)]
	fn a_docked_field_without_a_plus_keeps_the_row() {
		use crate::settings::ShowKeyRow;

		let (mut app, id, _) = typing(ShowKeyRow::Terminals);
		let open = json!({"id": "s1", "mode": "inline"});
		let frame = json!({"sf": "s1", "s": 1, "ops": [
			["add", "main", "s1", null, {"id": "main", "k": "col"}],
			["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
				{"id": "ed", "k": "editor", "p": {"text": ""}},
			]}],
			["focus", "ed"],
		]});
		let plain = format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").into_bytes();
		play(&mut app, id, &plain);
		assert!(row_shows(&mut app), "a plain editor");
		play(&mut app, id, &[&plain[..], PASTES].concat());
		assert!(row_shows(&mut app), "a plain editor that reads pastes");

		let term = super::super::surface::omp_chat(json!({}), crate::session::tests::Played);
		app.session.pane_mut(id).expect("the pane").term = Some(term);
		app.render();
		assert!(row_shows(&mut app), "a composer that reads no pastes");
		let term = app.session.pane_mut(id).and_then(|p| p.term.as_mut());
		term.expect("its terminal").screen_mut().feed(PASTES);
		app.render();
		assert!(!row_shows(&mut app), "its + is there once it does");
	}

	/// An answer omp takes in place of its composer (the custom-answer
	/// editor), or docked above it (a question's field), is sent by Return as
	/// a prompt is, and has no +: the row's ctrl layer breaks its lines.
	#[test]
	#[cfg(native)]
	fn an_answer_to_omp_keeps_the_row() {
		use super::super::surface::recorded;
		use crate::settings::ShowKeyRow;

		let (mut app, id, _) = typing(ShowKeyRow::Terminals);
		let editor = include_str!("../../goldens/fixtures/omp-panel-hook-editor.jsonl");
		let ask = include_str!("../../goldens/fixtures/omp-ask.jsonl");
		let asked = ask
			.find(r#"["focus","dock/composer/ask/0/body/g0/q0/1/input"]"#)
			.expect("the question");
		let asked = asked + ask[asked..].find('\n').expect("its line");
		for (what, recording) in [("a custom answer", editor), ("a question", &ask[..asked])] {
			play(&mut app, id, &[&recorded(recording)[..], PASTES].concat());
			assert!(row_shows(&mut app), "{what}");
			assert_eq!(state(&app)["layer"], "chat", "{what}: ctrl's layer has ^J");
		}

		// The composer giving way to a field, on screen until it faded.
		dock_composer(&mut app, id);
		assert!(!row_shows(&mut app));
		let frame = json!({"sf": "s:1", "s": 5, "ops": [
			["del", "k"],
			["add", "q", "e", null, {"id": "q", "k": "editor", "p": {"text": ""}}],
			["focus", "q"],
		]});
		let term = app.session.pane_mut(id).and_then(|p| p.term.as_mut());
		let frame = format!("\x1b_tsp;f;{frame}\x1b\\");
		term
			.expect("its terminal")
			.screen_mut()
			.feed(frame.as_bytes());
		app.render();
		assert!(app.phone_ui.softkeys.extra.shown, "at once");
	}

	/// While the key row shows, the + menu has only the pictures and files: too
	/// tall for a phone on its side, it opens at its first row.
	#[test]
	#[cfg(native)]
	fn the_plus_menu_without_keys_opens_at_its_top_in_a_short_window() {
		use crate::settings::ShowKeyRow;

		let (mut app, id, _) = typing(ShowKeyRow::Always);
		dock_composer(&mut app, id);
		app.ui.set_viewport(844.0, 200.0, 1.0);
		app.render();
		assert!(row_shows(&mut app));
		let plus = app.ui.query_all(".sf-attach").expect("selector")[0];
		super::super::attach::menu(&mut app, id, plus);
		let now = app.ui.now;
		app.ui.begin_layout_batch();
		app.ui.update(now + 1000.0);
		app.ui.finish_layout(|_| {});
		let menu = app.ui.query_all(".tn-attach-menu").expect("selector")[0];
		assert_eq!(app.ui.query_all_in(menu, ".mi").expect("rows").len(), 3);
		assert!(app.ui.max_scroll(menu).y > 0.0, "the window is too short for all rows");
		assert_eq!(app.ui.node(menu).scroll[1], 0.0, "it opens at Photo Library");
	}

	/// On a phone on its side the keyboard leaves less height than the +
	/// menu's rows take: it keeps to the window and opens with New line and
	/// Escape in sight, and a finger scrolls it, the keyboard staying up.
	#[test]
	#[cfg(native)]
	fn the_plus_menu_opens_at_its_keys_in_a_short_window() {
		use std::{cell::Cell, rc::Rc};

		use stencil_ui::{Pointer, PointerButton, PointerType};

		use crate::settings::ShowKeyRow;

		let (mut app, id, input) = typing(ShowKeyRow::Terminals);
		dock_composer(&mut app, id);
		app.ui.set_viewport(844.0, 190.0, 1.0);
		app.render();
		assert!(!row_shows(&mut app));
		let plus = app.ui.query_all(".sf-attach").expect("selector")[0];
		super::super::attach::menu(&mut app, id, plus);
		let now = app.ui.now;
		app.ui.begin_layout_batch();
		app.ui.update(now + 1000.0);
		app.ui.finish_layout(|_| {});
		let menu = app.ui.query_all(".tn-attach-menu").expect("selector")[0];
		let card = app.ui.rect(menu).raw();
		assert!(card.y >= 0.0 && card.bottom() <= 190.0, "in the window: {card:?}");
		let rows = app.ui.query_all_in(menu, ".mi").expect("rows");
		let &escape = rows.last().expect("Escape");
		assert!(app.ui.text_content(escape).contains("Escape"));
		let whole = |app: &Tern, row: NodeId| {
			let row = app.ui.rect_now(row).raw();
			row.y >= card.y && row.bottom() <= card.bottom()
		};
		for &key in &rows[rows.len() - 2..] {
			assert!(whole(&app, key), "{} shows without a scroll", app.ui.text_content(key));
		}
		assert!(!whole(&app, rows[0]), "the window is too short for all rows");

		let pressed = Rc::new(Cell::new(false));
		let seen = Rc::clone(&pressed);
		let body = app.ui.body();
		app.ui
			.on_capture_event(body, EventKind::KeyDown, move |_, ev: &mut Event| {
				seen.set(ev.key == Some(Key::Escape));
			});
		let pointer = Pointer { kind: PointerType::Touch, id: 5, ..Pointer::MOUSE };
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let send = |app: &mut Tern, ev: InputEvent| {
			app.ui.handle_input(ev);
			app.drain_deferred();
			let now = app.ui.now;
			app.ui.update(now + 16.0);
		};
		let x = card.center().x;
		// Down to the pictures, then back up to the keys.
		for (from, by, shown) in
			[(card.y + 20.0, 10.0, rows[0]), (card.bottom() - 20.0, -10.0, escape)]
		{
			send(&mut app, InputEvent::PointerDown { x, y: from, button, clicks: 1, pointer, mods });
			for step in 1..=14_u8 {
				let y = f32::from(step).mul_add(by, from);
				send(&mut app, InputEvent::PointerMove { x, y, pointer, mods });
			}
			let y = 14.0_f32.mul_add(by, from);
			send(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
			let now = app.ui.now;
			app.ui.update(now + 2000.0);
			assert!(super::super::menus::is_open(&app), "scrolling keeps it open");
			assert_eq!(app.ui.focused(), Some(input), "scrolling leaves the keyboard up");
			assert!(whole(&app, shown), "{} in {card:?}", app.ui.text_content(shown));
		}

		let at = app.ui.rect(escape).raw().center();
		let (x, y) = (at.x, at.y);
		send(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		// A slow press chooses too.
		let now = app.ui.now;
		app.ui.update(now + 700.0);
		app.ui.run_callbacks();
		send(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods });
		assert!(pressed.get(), "Escape reaches the composer");
		assert_eq!(app.ui.focused(), Some(input), "the composer has the keys");
		assert!(super::super::softkeys::engaged(&app), "the keyboard stays up");
	}
}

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
/// go of what it held. The user's own keys follow their setting. Runs after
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
fn full_screen(app: &Tern) -> bool {
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| t.screen().alt_screen())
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

/// Presses and releases `key` in the focused pane's input as a cap of the
/// row does.
///
/// It goes with no modifiers and whatever ctrl and alt hold left as it is
/// (the Terminal Actions sheet's Home, End, Page up and Page down).
pub fn press_key(app: &mut Tern, key: Key) {
	press(app, key, Held::default());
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
	match does(look, i) {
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
	let taken = app.ui.handle_input(down);
	if !taken && let Some(c) = typed {
		app.ui.handle_input(InputEvent::Text(c.to_string()));
	}
	app.ui
		.handle_input(InputEvent::KeyUp { key, mods, physical });
	app.stage.reclaim_terms(&mut app.session);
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

		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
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

		use crate::{session::Session, settings::Settings};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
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
}

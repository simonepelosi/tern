//! Motion and key events as the crate's: fingers and styluses through the
//! gesture recognizer, the mouse and its wheel as the mouse, keys under the
//! PC keymap with their evdev scan codes as physical codes.

use android_activity::{
	AndroidApp,
	input::{
		Axis, Button, ButtonState, KeyAction, KeyEvent, KeyMapChar, Keycode, MetaState, MotionAction,
		MotionEvent, Pointer as Contact, ToolType,
	},
};
use stencil_input::Held;

use super::{
	State,
	gesture::{Fingers, Touch},
	ime,
};
use crate::{
	Code, Event, Key, Keymap, Modifiers, Pointer, PointerButton, PointerType, ScrollPhase, Vec2,
	conventions::{self, Binding, MultiClick, Press, TextInput},
	keycodes, menu,
};

/// Android's double-tap timeout and a mouse's slop (points).
pub const MULTI_CLICK: MultiClick = MultiClick { interval: 0.3, slop: 4.0 };
/// Points a wheel line scrolls (Chrome's).
const LINE: f64 = 40.0;
/// How far (points) a finger moves before it drags rather than taps: the
/// platform's default touch slop (8 dp).
const TOUCH_SLOP: f64 = 8.0;
/// How long (seconds) a finger rests in a Back inset, within the touch
/// slop, before it counts as a press the system leaves alone: `SystemUI`'s
/// Back gesture gives up on a touch that has not swiped by then
/// (`gestures.back_timeout`, 250 ms by default). A long press there opens
/// its menu this much later.
const EDGE_HOLD: f64 = 0.25;

/// A touch stream that began in a system Back gesture inset, held back from
/// the gesture recognizer: the system may still take it as Back (and cancel
/// it), and its Down alone must not dismiss a popover or pull a drawer.
pub(super) struct EdgeTouch {
	/// The first finger's landing.
	down:    Touch,
	/// Each Move's samples since, in order.
	moves:   Vec<Vec<Touch>>,
	/// The first finger moved past the slop sideways: a Back swipe may be
	/// under way, held until the system takes or declines it.
	swiping: bool,
}

impl EdgeTouch {
	/// How `samples` moved the first finger: `None` within the touch slop,
	/// else whether mostly vertically (a scroll the system's horizontal Back
	/// gesture declines) rather than sideways.
	fn vertical(&self, samples: &[Touch]) -> Option<bool> {
		let sample = samples.iter().find(|sample| sample.key == self.down.key)?;
		let d = sample.pos - self.down.pos;
		(d.length() > TOUCH_SLOP).then_some(d.y.abs() > d.x.abs())
	}

	/// Feeds the touches `edge` holds, if any, to `fingers`, each at its
	/// original time: the system declined the stream.
	fn release(edge: &mut Option<Self>, fingers: &mut Fingers) -> Vec<(Event, f64)> {
		let Some(held) = edge.take() else {
			return Vec::new();
		};
		let mut events = at(fingers.down(held.down), held.down.time);
		for samples in held.moves {
			events.extend(fingers.moved(&samples));
		}
		events
	}
}

/// When the held edge touch is due to reach the app as a press
/// ([`EDGE_HOLD`] after it landed, on [`super::now`]'s clock), unless none is
/// held or it started a sideways swipe.
pub(super) fn edge_due(state: &State) -> Option<f64> {
	state
		.edge_touch
		.borrow()
		.as_ref()
		.filter(|held| !held.swiping)
		.map(|held| held.down.time + EDGE_HOLD)
}

/// The held edge touch's events once it has rested until `now` past its
/// [`edge_due`]: a press (a long one included) the system left alone.
pub(super) fn release_resting(state: &State, now: f64) -> Vec<(Event, f64)> {
	if edge_due(state).is_none_or(|due| due > now) {
		return Vec::new();
	}
	EdgeTouch::release(&mut state.edge_touch.borrow_mut(), &mut state.fingers.borrow_mut())
}

/// The events of `motion`, each with when it happened.
pub fn motion(state: &State, motion: &MotionEvent<'_>) -> Vec<(Event, f64)> {
	let time = motion.event_time() as f64 / 1e9;
	let index = motion.pointer_index();
	let actor = motion.pointer_at_index(index);
	if actor.tool_type() == ToolType::Mouse {
		return mouse(state, motion, &actor, time);
	}
	let mut fingers = state.fingers.borrow_mut();
	let mut edge = state.edge_touch.borrow_mut();
	// Held touches go first once the system declined them; Cancel drops them.
	match motion.action() {
		MotionAction::Down => {
			let touch = touch(state, &actor, time, true);
			if actor.tool_type() == ToolType::Finger && system_back_edge(state, actor.x()) {
				*edge = Some(EdgeTouch { down: touch, moves: Vec::new(), swiping: false });
				return Vec::new();
			}
			*edge = None;
			at(fingers.down(touch), time)
		},
		MotionAction::PointerDown => {
			let touch = touch(state, &actor, time, true);
			let mut events = EdgeTouch::release(&mut edge, &mut fingers);
			events.extend(at(fingers.down(touch), time));
			events
		},
		MotionAction::Move => {
			let samples: Vec<Touch> = motion
				.pointers()
				.map(|contact| touch(state, &contact, time, false))
				.collect();
			if let Some(held) = edge.as_mut() {
				let vertical = held.vertical(&samples);
				if vertical != Some(true) {
					held.swiping |= vertical == Some(false);
					held.moves.push(samples);
					return Vec::new();
				}
			}
			let mut events = EdgeTouch::release(&mut edge, &mut fingers);
			events.extend(fingers.moved(&samples));
			events
		},
		MotionAction::Up | MotionAction::PointerUp => {
			let touch = touch(state, &actor, time, false);
			let mut events = EdgeTouch::release(&mut edge, &mut fingers);
			events.extend(at(fingers.up(&touch), time));
			events
		},
		MotionAction::Cancel => {
			if edge.take().is_some() {
				return Vec::new();
			}
			let mut events = Vec::new();
			for contact in motion.pointers() {
				events.extend(fingers.cancel(key_of(&contact)));
			}
			at(events, time)
		},
		_ => Vec::new(),
	}
}

/// Whether a finger landing at window x `x` is inside the system Back
/// gesture's insets, which the activity pushes whenever they change. With
/// button navigation they are zero and app edge drags start at once.
fn system_back_edge(state: &State, x: f32) -> bool {
	let [left, right] = ime::back_insets();
	x < left as f32 || x >= state.surface_size.get()[0] as f32 - right as f32
}

/// `events`, all at `time`.
fn at(events: Vec<Event>, time: f64) -> Vec<(Event, f64)> {
	events.into_iter().map(|event| (event, time)).collect()
}

/// The gesture recognizer's key of `contact`: its pointer id, stable while
/// it touches.
fn key_of(contact: &Contact<'_>) -> usize {
	usize::try_from(contact.pointer_id()).unwrap_or_default()
}

/// `contact` as the gesture recognizer's touch; a landing one (`down`)
/// counts its multi-tap.
fn touch(state: &State, contact: &Contact<'_>, time: f64, down: bool) -> Touch {
	let pos = state.point(contact.x(), contact.y());
	let kind = match contact.tool_type() {
		ToolType::Stylus | ToolType::Eraser => PointerType::Pen,
		_ => PointerType::Touch,
	};
	let clicks = if down {
		let press = Press::next(
			state.last_press.get(),
			time,
			pos,
			PointerButton::Primary,
			MULTI_CLICK.for_taps(),
		);
		state.last_press.set(Some(press));
		press.clicks
	} else {
		state.last_press.get().map_or(1, |press| press.clicks)
	};
	Touch {
		key: key_of(contact),
		pos,
		kind,
		pressure: contact.pressure().clamp(0.0, 1.0),
		tilt: Vec2::ZERO,
		clicks,
		time,
	}
}

/// The mouse's events: presses, moves, hovering and the wheel.
fn mouse(
	state: &State,
	motion: &MotionEvent<'_>,
	actor: &Contact<'_>,
	time: f64,
) -> Vec<(Event, f64)> {
	let pos = state.point(actor.x(), actor.y());
	let mods = modifiers(motion.meta_state());
	let pointer = Pointer {
		kind:       PointerType::Mouse,
		id:         1,
		pressure:   0.0,
		tilt:       Vec2::ZERO,
		primary:    true,
		eraser:     false,
		activating: false,
	};
	let held = motion.button_state();
	let before = state.buttons.replace(held.0);
	let pressed = buttons_held(held);
	let event = match motion.action() {
		MotionAction::ButtonPress | MotionAction::Down => {
			let button = button(motion.action_button())
				.or_else(|| changed(held.0 & !before))
				.unwrap_or(PointerButton::Primary);
			let press = Press::next(state.last_press.get(), time, pos, button, MULTI_CLICK);
			state.last_press.set(Some(press));
			Event::PointerDown { pos: pos.as_vec2(), button, clicks: press.clicks, pointer, mods }
		},
		MotionAction::ButtonRelease | MotionAction::Up => {
			let button = button(motion.action_button())
				.or_else(|| changed(before & !held.0))
				.unwrap_or(PointerButton::Primary);
			Event::PointerUp { pos: pos.as_vec2(), button, pointer, mods }
		},
		MotionAction::Move | MotionAction::HoverMove | MotionAction::HoverEnter => {
			state.mouse.set(Some(pos));
			Event::PointerMove { pos: pos.as_vec2(), pressed, pointer, mods }
		},
		MotionAction::HoverExit => {
			state.mouse.set(None);
			Event::PointerLeave
		},
		MotionAction::Scroll => Event::Scroll {
			pos: pos.as_vec2(),
			dx: f64::from(actor.axis_value(Axis::Hscroll)) * LINE,
			dy: -f64::from(actor.axis_value(Axis::Vscroll)) * LINE,
			precise: false,
			phase: ScrollPhase::None,
			momentum: ScrollPhase::None,
			mods,
		},
		_ => return Vec::new(),
	};
	vec![(event, time)]
}

/// The mouse button of an Android one.
const fn button(button: Button) -> Option<PointerButton> {
	Some(match button {
		Button::Primary => PointerButton::Primary,
		Button::Secondary => PointerButton::Secondary,
		Button::Tertiary => PointerButton::Auxiliary,
		Button::Back => PointerButton::Back,
		Button::Forward => PointerButton::Forward,
		_ => return None,
	})
}

/// The button among `bits` (`AMOTION_EVENT_BUTTON_*`) that changed, where
/// Android before 13 has no `AMotionEvent_getActionButton`.
fn changed(bits: u32) -> Option<PointerButton> {
	button(Button::from(bits.isolate_lowest_one()))
}

/// Whether any mouse button is held.
fn buttons_held(state: ButtonState) -> bool {
	state.primary() || state.secondary() || state.teriary() || state.back() || state.forward()
}

/// The physical modifiers of `meta`.
fn held(meta: MetaState) -> Held {
	Held {
		shift: meta.shift_on(),
		ctrl:  meta.ctrl_on(),
		alt:   meta.alt_on(),
		meta:  meta.meta_on(),
	}
}

/// The crate's modifiers of `meta`, under the PC keymap.
pub(super) fn modifiers(meta: MetaState) -> Modifiers {
	held(meta).modifiers(Keymap::Pc)
}

/// A key explicitly sent by an IME, kept in order with its text commits.
pub(super) struct VirtualKey {
	pub code:   Keycode,
	pub meta:   MetaState,
	pub typed:  Option<char>,
	pub down:   bool,
	pub repeat: bool,
}

/// The platform-independent parts of either Android key source.
struct Stroke {
	key:       VirtualKey,
	scan:      u32,
	unshifted: Option<char>,
}

/// Dispatches an IME key through the same shortcuts and editing rules as
/// a physical key, without putting it behind a second input queue.
pub(super) fn virtual_key(
	state: &State,
	key: VirtualKey,
	dispatch: impl FnMut(Event) -> bool,
) -> bool {
	let unshifted = (!key.meta.shift_on() && !key.meta.caps_lock_on())
		.then_some(key.typed)
		.flatten();
	stroke(state, Stroke { key, scan: 0, unshifted }, dispatch)
}

/// Handles key event `event`, dispatching through `dispatch`: the
/// [`Event::Key`] first, then (unconsumed) the window menu's accelerators,
/// the editing conventions and, with text input on, the character it types.
/// Returns whether anything took it; an untaken Back goes to the system.
pub fn key(
	state: &State,
	activity: &AndroidApp,
	event: &KeyEvent<'_>,
	dispatch: impl FnMut(Event) -> bool,
) -> bool {
	let down = match event.action() {
		KeyAction::Down => true,
		KeyAction::Up => false,
		_ => return false,
	};
	let code = event.key_code();
	let meta = event.meta_state();
	// A layout's key character map has no character for most chords with
	// Ctrl, Alt or Meta (it answers 0): such a chord is its key's character
	// under Shift and Caps Lock alone, so Ctrl+Shift+P is ⇧P as on PCs.
	let typed = character(activity, event, meta)
		.or_else(|| character(activity, event, MetaState(meta.0 & SHIFT_AND_CAPS)));
	let unshifted = if meta.shift_on() || meta.caps_lock_on() {
		None
	} else {
		character(activity, event, MetaState(0))
	};
	stroke(
		state,
		Stroke {
			key: VirtualKey { code, meta, typed, down, repeat: event.repeat_count() > 0 },
			scan: u32::try_from(event.scan_code()).unwrap_or_default(),
			unshifted,
		},
		dispatch,
	)
}

/// Delivers the raw key first; only an untaken key becomes text or a menu.
fn stroke(state: &State, stroke: Stroke, mut dispatch: impl FnMut(Event) -> bool) -> bool {
	let Stroke { key: VirtualKey { code, meta, typed, down, repeat }, scan, unshifted } = stroke;
	if code == Keycode::Back {
		if down {
			if !repeat {
				let taken = if ime::keyboard_visible() {
					state.keyboard.set(false);
					state.touched.set(false);
					state.sync_keyboard(false);
					true
				} else {
					dispatch(Event::Back)
				};
				state.back_taken.set(taken);
			}
			if state.back_taken.get() {
				return true;
			}
		} else if state.back_taken.replace(false) {
			return true;
		}
	}
	// Dedicated Cut, Copy and Paste keys (KEYCODE_CUT/COPY/PASTE, from
	// keyboards or `input keyevent`) type no character to look up.
	if let Some(command) = clipboard_key(code) {
		if down && !repeat {
			dispatch(Event::Command(command));
		}
		return true;
	}
	let held = held(meta);
	let mods = held.modifiers(Keymap::Pc);
	// Ctrl+letter can type a control code, which is not the key's shortcut
	// identity.
	let Some(key) = named(code).or_else(|| {
		typed
			.filter(|ch| !ch.is_control())
			.or(unshifted)
			.map(Key::Char)
	}) else {
		return false;
	};
	let (us_code, us_unshifted) = key.us_physical();
	let physical = match keycodes::from_evdev(scan) {
		Code::Unidentified => us_code,
		code => keycodes::pc_roles(code),
	};
	let unshifted = if meta.shift_on() || meta.caps_lock_on() {
		None
	} else {
		unshifted.or(us_unshifted)
	};
	let chars = typed
		.filter(|ch| !ch.is_control())
		.or_else(|| conventions::named_characters(key))
		.map_or_default(String::from);
	let consumed =
		dispatch(Event::Key { key, code: physical, unshifted, chars, mods, repeat, down });
	if !down || consumed {
		return consumed || code != Keycode::Back;
	}
	let chord = crate::input::latin_key(key, physical);
	let command = menu::find_accelerator(&state.menu.borrow(), chord, mods, Keymap::Pc).cloned();
	if let Some(command) = command {
		match command {
			menu::Command::Id(id) => dispatch(Event::Menu(id)),
			menu::Command::Role(role) => {
				edit_role(role).is_some_and(|edit| dispatch(Event::Command(edit)))
			},
		};
		return true;
	}
	if let Some(command) = conventions::clipboard_command(chord, held) {
		return dispatch(Event::Command(command));
	}
	let text_input = if state.text_input.get().is_some() {
		TextInput::On
	} else {
		TextInput::Off
	};
	match conventions::binding(chord, held, Keymap::Pc, text_input) {
		Some(Binding::Menu(command)) => return dispatch(Event::Command(command)),
		Some(Binding::Text(command)) => {
			if let Some(command) = command {
				dispatch(Event::Command(command));
			}
			return true;
		},
		None => {},
	}
	if text_input == TextInput::On
		&& !held.ctrl
		&& !held.alt
		&& !held.meta
		&& let Some(ch) = typed.filter(|ch| !ch.is_control())
	{
		dispatch(Event::Text(ch.to_string()));
		return true;
	}
	code != Keycode::Back
}

/// The Edit command of an Edit menu role.
pub const fn edit_role(role: crate::Role) -> Option<crate::EditCommand> {
	use crate::{EditCommand, Role};
	Some(match role {
		Role::Undo => EditCommand::Undo,
		Role::Redo => EditCommand::Redo,
		Role::Cut => EditCommand::Cut,
		Role::Copy => EditCommand::Copy,
		Role::Paste => EditCommand::Paste,
		Role::SelectAll => EditCommand::SelectAll,
		_ => return None,
	})
}

/// The Edit command of a dedicated clipboard key.
const fn clipboard_key(code: Keycode) -> Option<crate::EditCommand> {
	use crate::EditCommand;
	Some(match code {
		Keycode::Cut => EditCommand::Cut,
		Keycode::Copy => EditCommand::Copy,
		Keycode::Paste => EditCommand::Paste,
		_ => return None,
	})
}

/// `META_SHIFT_MASK | META_CAPS_LOCK_ON`: the modifiers that choose a key's
/// character rather than make a chord of it.
const SHIFT_AND_CAPS: u32 = 0xc1 | 0x0010_0000;

/// The character `event`'s key types under `meta` on its device's layout.
fn character(activity: &AndroidApp, event: &KeyEvent<'_>, meta: MetaState) -> Option<char> {
	let map = activity.device_key_character_map(event.device_id()).ok()?;
	match map.get(event.key_code(), meta).ok()? {
		KeyMapChar::Unicode(ch) | KeyMapChar::CombiningAccent(ch) => Some(ch),
		KeyMapChar::None => None,
	}
}

/// The named key of Android key code `code`; Back is Escape.
const fn named(code: Keycode) -> Option<Key> {
	Some(match code {
		Keycode::Enter | Keycode::NumpadEnter => Key::Enter,
		Keycode::Escape | Keycode::Back => Key::Escape,
		Keycode::Tab => Key::Tab,
		Keycode::Del => Key::Backspace,
		Keycode::ForwardDel => Key::Delete,
		Keycode::DpadLeft => Key::Left,
		Keycode::DpadRight => Key::Right,
		Keycode::DpadUp => Key::Up,
		Keycode::DpadDown => Key::Down,
		Keycode::MoveHome => Key::Home,
		Keycode::MoveEnd => Key::End,
		Keycode::PageUp => Key::PageUp,
		Keycode::PageDown => Key::PageDown,
		Keycode::Space => Key::Space,
		Keycode::F1 => Key::F(1),
		Keycode::F2 => Key::F(2),
		Keycode::F3 => Key::F(3),
		Keycode::F4 => Key::F(4),
		Keycode::F5 => Key::F(5),
		Keycode::F6 => Key::F(6),
		Keycode::F7 => Key::F(7),
		Keycode::F8 => Key::F(8),
		Keycode::F9 => Key::F(9),
		Keycode::F10 => Key::F(10),
		Keycode::F11 => Key::F(11),
		Keycode::F12 => Key::F(12),
		_ => return None,
	})
}

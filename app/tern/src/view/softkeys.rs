//! The software keyboard on a touch client (the iOS app, the web client in a
//! phone's browser): what brings it up, and the key row riding it.
//!
//! On a phone the keyboard is the user's to raise, not the app's. A finger
//! (or a pen, which scrolls and taps as one) raises it only by pressing
//! what takes typing ([`types`]): a text field, a
//! terminal's cells, a chat's composer. A press anywhere else (a chat's
//! transcript, a button, the chrome) lets go of the field as it ends, so the
//! keyboard goes down after the tap landed (going down at once, it would
//! give its room back to the window and move what the finger is on before
//! it lifts), and a press that turns into a scroll takes back the focus it
//! gave. A chat's transcript scrolls under the keyboard: only a tap on it
//! puts the keyboard away ([`Leaving::Tapped`]). So does a plugin block's
//! page under the field typed into. Between presses Tern focuses no pane's
//! input by itself ([`may_focus`]: a pane shown, an overlay closed, the
//! drawer gone). The platform raises the keyboard when a touch ends with a
//! field focused, so where focus rests after a press is the whole rule.
//!
//! The key row (`esc tab ctrl alt ↑ ↓ | ~`, the arrows in a full-screen
//! program and in a chat) rides the keyboard only while a pane's input has
//! the keys ([`key_row`]): a terminal's, or a chat's composer's, whose caps
//! press what a hardware keyboard's keys would there. It's drawn at
//! the window's foot on the iOS app and Android alike, whose windows shrink
//! above the keyboard, phone shell or not ([`super::extrakeys`]); the web
//! client, whose browser lays the keyboard over the page, has none. While the
//! focused pane is a chat, `#panel`
//! carries `.ph-chat`, and while the user types into a pane `.ph-typing`
//! ([`sync`]): the phone shell floats a chat's folded composer as a pill over
//! the home indicator and spreads it to the window's edges over the keyboard
//! (`phone.css`).
//!
//! A plugin block reads keys without typing: a tap on it focuses nothing, yet
//! a hardware keyboard's keys are the focused block's ([`unfocused_block`]),
//! and reach its program with the software keyboard down ([`hardware_key`]).
//!
//! A mouse or trackpad pointer (an iPad's) and every desktop keep the
//! desktop's rules: a press focuses what it lands on, panes take focus back.

use serde_json::{Value, json};
use stencil_math::Vec2;
use stencil_ui::{
	Document, Event, EventKind, KeyPress, NodeId, PointerButton, PointerType, PressFocus,
	top_layer::InputTrap,
};

use super::{
	Tern,
	reactive::{self, Change, Phase, Reaction},
};

const EXTRA_KEYS: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/extrakeys.css");

/// Native fields and program-drawn text boxes (including picker searches).
/// Use the field's role for the whole hit area, even when the pane's hidden
/// input receives the keys. `.sf-types` marks controls that type into a
/// field, such as insert chips and clear buttons. A chat's composer, block
/// key rows, the completion sheet and terminal cells ([`types`]) type too.
const TYPING: &str = "input,textarea,[contenteditable],[role=textbox],[role=searchbox],.sf-types,\
                      [data-keyrow],[data-composer-part],#cmp,[data-role='omp.overlay.console'] \
                      .sf-term-clip";
/// A pane's surface content over or under its cells: a covering view, a
/// chat's dock, overlays.
const SURFACE: &str = ".tv-cover,.tv-dock,.tv-layer";
/// A pane's scrollbar: any shared `.kit-bar` (grid, editor, PDF, diff, …).
const SCROLLBAR: &str = ".kit-bar,.tv-bar,.ed-sbar";

/// The pane's input policy. The capture phase reads it on the hit grid,
/// including for panes other than the focused one.
struct PluginGrid;

/// One press state for capture, bubble and programmatic focus changes.
#[derive(Clone, Copy, Default)]
struct Press {
	/// The user's last press landed on what takes typing.
	engaged: bool,
	/// The touch press under way: whether typing was engaged before it, and
	/// where it touched down. None for one on a scrollbar, whose drag is no
	/// scroll that ends it ([`moved`]).
	was:     Option<(bool, Vec2)>,
	/// Whether the touch press under way puts the keyboard away.
	leaving: Leaving,
}

/// When a touch press that doesn't type, though typing was engaged, lets go
/// of the field.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Leaving {
	/// Never: the press types, or typing wasn't engaged.
	#[default]
	Never,
	/// As it lifts from a tap ([`released`]). One that scrolls keeps the
	/// field, so a chat is read back while a reply is written, and a plugin
	/// block's page while its field is typed into.
	Tapped,
	/// As it ends, a tap ([`released`]) or a drag ([`scrolled`]).
	Ended,
}

fn press_state(doc: &Document) -> Press {
	doc.state::<Press>(doc.body()).copied().unwrap_or_default()
}

fn set_press(doc: &mut Document, state: Press) {
	doc.set_state(doc.body(), state);
}

/// The phone shell's accessory row for the software keyboard.
#[derive(Debug, Default)]
pub struct SoftKeys {
	/// The key row the phone shell draws over the keyboard.
	pub extra: super::extrakeys::ExtraKeys,
}

pub(in crate::view) fn install(app: &mut Tern) {
	// Browser clients have no key row; the panel still folds the composer.
	let owner = app.ui.get_element_by_id("tn-ph-keys");
	if let Some(row) = owner {
		app.ui
			.attach_component_sheets(row, "tn-extrakeys", &[EXTRA_KEYS]);
	}
	reactive::install::<SoftKeys>(&mut app.ui, owner.unwrap_or(app.regions.panel), ());
}

impl Reaction for SoftKeys {
	type Props = ();

	const PHASE: Phase = Phase::Details;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		if touch_client(app) {
			for pane in &app.session.panes {
				let Some(tv) = app
					.stage
					.grid(&app.ui, pane.id)
					.map(stencil_termview::Grid::root)
				else {
					continue;
				};
				if pane.plugin.is_some() {
					if app.ui.state::<PluginGrid>(tv).is_none() {
						app.ui.set_state(tv, PluginGrid);
					}
				} else {
					app.ui.take_state::<PluginGrid>(tv);
				}
			}
		}
		follow_focus(app);
	}
}

/// Focus also changes outside a render, e.g. after queued input handlers.
///
/// While the focused terminal shows a touch selection the key row stays as
/// it is ([`selecting`]): rising or going it would resize the grid, which
/// drops the selection.
pub(in crate::view) fn follow_focus(app: &mut Tern) {
	let panel = app.regions.panel;
	let typing = if selecting(app) {
		app.ui.has_class(panel, "ph-typing")
	} else {
		touch_client(app)
			&& engaged(app)
			&& !engaging(app)
			&& app
				.ui
				.focused()
				.is_some_and(|f| app.ui.closest(f, TYPING).is_some())
	};
	app.ui.toggle_class(panel, "ph-typing", typing);
	let chatting = app
		.session
		.focus_id()
		.and_then(|id| app.stage.grid(&app.ui, id))
		.is_some_and(|grid| chat(&app.ui, grid.root()));
	app.ui.toggle_class(panel, "ph-chat", chatting);
	super::extrakeys::sync(app, typing, chatting);
}

/// Listens to presses over the window.
pub fn mount(app: &mut Tern) {
	let body = app.ui.body();
	for kind in [EventKind::FocusIn, EventKind::FocusOut] {
		app.ui.on_capture_event(body, kind, |doc, _| {
			if doc.has_class(doc.root(), "tn-touch") {
				super::defer(doc, follow_focus);
			}
		});
	}
	app.ui.on_capture(body, EventKind::PointerDown, press);
	app.ui.on(body, EventKind::PointerDown, pressed);
	app.ui
		.on_capture(body, EventKind::PointerCancel, |doc, _: &mut Event| scrolled(doc));
	app.ui.on_capture(body, EventKind::PointerMove, moved);
	app.ui.on_capture(body, EventKind::PointerUp, released);
	super::extrakeys::mount(app);
}

/// Whether the keyboard is the user's to raise: the iOS app, the web client
/// on a touch-first device, or a window a scenario made its stand-in.
const fn touch_client(app: &Tern) -> bool {
	super::phone::client(app)
}

/// Whether panes may take keyboard focus by themselves: anywhere but a
/// touch client, and there only while the user is typing.
pub fn may_focus(app: &Tern) -> bool {
	!touch_client(app) || engaged(app)
}

/// Whether the touch press under way is what engaged typing (a finger down
/// on a chat's folded composer, on a terminal's cells).
///
/// Until it lands the
/// shell keeps its layout (`#panel.ph-typing` waits, [`follow_focus`]) and a
/// chat's composer stays folded (`stage::typed_in`), so a hold opens what it
/// holds over the pill as it was, and a tap opens the composer as it lifts.
pub fn engaging(app: &Tern) -> bool {
	let st = press_state(&app.ui);
	st.engaged && matches!(st.was, Some((false, _)))
}

/// Whether the user is typing (a touch client's keyboard is theirs, up): a
/// surface that takes the keys for a while (a phone sheet) notes it as it
/// opens, to put it back as it closes ([`resume`]).
pub fn engaged(app: &Tern) -> bool {
	press_state(&app.ui).engaged
}

/// Puts typing back as [`engaged`] read it before a surface took the keys.
///
/// That holds whatever press closed it (a mouse's engages typing, a finger's
/// off a field lets go): engaged, the focused pane may take the keys again
/// (`stage::return_focus` gives them), its chat's composer spread over the
/// keyboard; not, a pane's input lets go, the composer folds and the
/// keyboard goes down. Anywhere but a touch client, nothing.
pub fn resume(app: &mut Tern, engaged: bool) {
	if !touch_client(app) {
		return;
	}
	let mut st = press_state(&app.ui);
	st.engaged = engaged;
	set_press(&mut app.ui, st);
	if !engaged {
		let_go(app);
	}
	follow_focus(app);
}

/// The plugin block a hardware keyboard's keys go to while nothing holds
/// keyboard focus.
///
/// That is a touch client's focused pane, which takes no focus by itself
/// ([`may_focus`]), unless something over the panes has the keys. The keymap
/// scopes commands to it ([`crate::plugins::focused_block`]).
pub fn unfocused_block(app: &Tern) -> Option<u64> {
	if !touch_client(app) || app.ui.focused().is_some() {
		return None;
	}
	let block = app.session.focused().filter(|p| p.plugin.is_some())?.id;
	let covered = super::phone::greets(app)
		|| super::phone::drawer_open(app)
		|| super::phone_hosts::is_open(app)
		|| super::files::phone::covers(app, block)
		|| super::prefs::is_open(app)
		|| app.ui.layer_owns_keys()
		|| app.ui.input_trap() >= InputTrap::OverStage
		|| super::stage::overlay_holds_keys(app)
		|| super::surface::web_focused(app);
	(!covered).then_some(block)
}

/// Sends `press`, a hardware key the window left, to the program of the
/// [`unfocused_block`], if there is one.
pub(super) fn hardware_key(app: &mut Tern, press: &KeyPress) {
	let Some(handle) = unfocused_block(app).and_then(|id| app.stage.grid_handle(id)) else {
		return;
	};
	app.stage.lend_terms(&mut app.session);
	stencil_termview::press_unfocused(&mut app.ui, handle.root(), press);
	app.stage.reclaim_terms(&mut app.session);
}

/// Pane `pane`'s program ended the user's typing: its surface's focus went
/// to no field (a `focus` op naming `null`, or a node that isn't an
/// `editor`, `input` or `otp`). While the user types into that pane on a touch
/// client, the field lets go and the keyboard goes down, as a tap off a field
/// puts it away: so a block can tell a tap on its text (the field behind it
/// focused, then the holder clicked) from a drag that scrolls it, and put
/// the keyboard away only for the tap. Anywhere else, nothing.
pub fn end_typing(app: &mut Tern, pane: u64) {
	if !touch_client(app) || !engaged(app) {
		return;
	}
	let Some(root) = app.stage.pane_root(pane) else {
		return;
	};
	let typing_here = app
		.ui
		.focused()
		.is_some_and(|f| app.ui.closest(f, ".tn-pane") == Some(root));
	if !typing_here {
		return;
	}
	let mut st = press_state(&app.ui);
	st.engaged = false;
	st.leaving = Leaving::Never;
	set_press(&mut app.ui, st);
	blur_field_doc(&mut app.ui);
	follow_focus(app);
}

/// Lets go of what the panes may not keep while [`may_focus`] says no, or
/// while the session shown is empty (`stage::focus_grid`).
///
/// That is a pane's input, so the keyboard goes down, and focus resting in
/// a pane the session's focus left (a canvas, a board's cards). No pane
/// takes it from there on a touch client or in an empty session, so its
/// queued focus event would claim the pane back (`stage::mount_pane`) and
/// the drawer's, the switcher's or the palette's choice would not stick. The
/// peeked pane, shown over the focused one, keeps its own.
pub fn let_go(app: &mut Tern) {
	let Some(focused) = app.ui.focused() else {
		return;
	};
	let root = |id: Option<u64>| id.and_then(|id| app.stage.pane_root(id));
	let left = app.ui.closest(focused, ".tn-pane").is_some_and(|pane| {
		Some(pane) != root(app.session.focus_id())
			&& Some(pane) != root(super::phone_peek::peeked(app))
	});
	if left || app.ui.has_class(focused, "tv-input") {
		app.ui.blur();
	}
}

/// Whether a press on `target` asks to type: a text field or a chat's
/// composer, or a terminal's cells and the blocks among them (in a pane,
/// off its surface content and the grid's own buttons, such as the Latest
/// pill; a chat's blocks are its transcript). An option
/// (`[role=option]`: a choice in a question omp asks in place of its
/// editor) is picked unless it opens or contains a text field. The key row's
/// caps type into the pane. A plugin block's pane types only into its
/// fields: a press on its region or in the margin around it does not.
fn types(doc: &Document, target: NodeId) -> bool {
	let field = doc.closest(target, TYPING);
	if let Some(option) = doc.closest(target, "[role=option]") {
		// The field must belong to this option, not the surrounding composer.
		return field.is_some_and(|f| doc.closest(f, "[role=option]") == Some(option));
	}
	if field.is_some() || doc.closest(target, "#tn-ph-keys").is_some() {
		return true;
	}
	let Some(tv) = doc.closest(target, ".tv") else {
		return false;
	};
	doc.closest(target, SURFACE).is_none()
		&& doc.closest(target, "button").is_none()
		&& doc.state::<PluginGrid>(tv).is_none()
		&& (doc.closest(target, ".tv-block").is_none() || !chat(doc, tv))
}

/// Whether grid `tv` shows a chat: a dock (its composer) under the cells.
///
/// Every inline surface mounts a region into the dock, so a terminal whose
/// commands showed one (`ls`'s listing) has regions there too, all empty: only
/// one holding nodes docks something.
pub fn chat(ui: &Document, tv: NodeId) -> bool {
	ui.children(tv)
		.iter()
		.filter(|&&n| ui.has_class(n, "tv-dock"))
		.flat_map(|&dock| ui.children(dock))
		.any(|&region| !ui.children(region).is_empty())
}

/// The grid of the chat whose transcript `target` is in: its messages, not
/// its dock, overlays or scrollbar.
fn transcript(doc: &Document, target: NodeId) -> Option<NodeId> {
	let tv = doc.closest(target, ".tv")?;
	(doc.closest(target, SURFACE).is_none()
		&& doc.closest(target, SCROLLBAR).is_none()
		&& chat(doc, tv))
	.then_some(tv)
}

/// Whether `target` is in a plugin block whose field the user types into.
fn plugin_typed_in(doc: &Document, target: NodeId) -> bool {
	let grid = |node| doc.closest(node, ".tv");
	grid(target).is_some_and(|tv| {
		doc.state::<PluginGrid>(tv).is_some() && doc.focused().and_then(grid) == Some(tv)
	})
}

/// A press on a touch client (capture): a finger or a pen engages typing
/// on what takes it, else disengages: at once when typing wasn't engaged,
/// else as the press ends ([`released`], [`scrolled`]), the field keeping
/// focus until then; a mouse or trackpad press (an iPad's pointer) goes back
/// to the desktop's rules. A chat's transcript lets go for a tap alone, and
/// a finger that catches its flick doesn't tap. A scrollbar engages nothing:
/// a chat's lets go as the finger lifts, however far it dragged (the keyboard
/// going down resizes the track, which would move the drag's place in the
/// chat), a terminal's or an editor's leaves typing as it is, as scrolling
/// their text does.
fn press(doc: &mut Document, ev: &mut Event) {
	let mut st = press_state(doc);
	if !doc.has_class(doc.root(), "tn-touch") || ev.button != PointerButton::Primary {
		return;
	}
	if ev.pointer.kind == PointerType::Mouse {
		st.engaged = true;
		set_press(doc, st);
		crate::view::defer(doc, follow_focus);
		return;
	}
	let scrollbar = doc.closest(ev.target, SCROLLBAR);
	if scrollbar.is_some() {
		// The platform raises the keyboard over a focused field on any tap
		// that clicks; a scrollbar acts on the press and takes no click.
		doc.deny_click();
	}
	let mut typing = match doc.input().press_focus() {
		// Accessory taps also preserve fields opened by a command, without
		// a prior touch to engage typing.
		PressFocus::Preserve => return,
		PressFocus::Field(_) => true,
		PressFocus::Normal => types(doc, ev.target),
	};
	if let Some(bar) = scrollbar.filter(|_| typing) {
		if !doc.closest(bar, ".tv").is_some_and(|tv| chat(doc, tv)) {
			return;
		}
		typing = false;
	}
	let leaving_field = !typing && field_focused_doc(doc);
	st.was = scrollbar
		.is_none()
		.then(|| (st.engaged, Vec2::new(ev.x, ev.y)));
	st.leaving = if typing || !(st.engaged || leaving_field) {
		Leaving::Never
	} else {
		match transcript(doc, ev.target) {
			Some(tv) if stencil_termview::coasting(doc, tv) => Leaving::Never,
			Some(_) => Leaving::Tapped,
			None if st.engaged && plugin_typed_in(doc, ev.target) => Leaving::Tapped,
			None => Leaving::Ended,
		}
	};
	st.engaged |= typing;
	set_press(doc, st);
	if leaving_field {
		// Taking the grid's keys even temporarily raises its accessory row
		// and moves the control out from under the finger.
		doc.preserve_press_focus();
	}
}

/// The finger or pen moves: past the slop, its press is a scroll
/// ([`scrolled`]), which a terminal's cells take as moves rather than a
/// canceled press.
fn moved(doc: &mut Document, ev: &mut Event) {
	let st = press_state(doc);
	let Some((_, at)) = st.was else {
		return;
	};
	let slop = doc.host_config().tuning.touch_slop;
	if ev.pointer.kind != PointerType::Mouse && Vec2::new(ev.x, ev.y).distance(at) > slop {
		scrolled(doc);
	}
}

/// After the press's own handlers (a pane focuses its input on any press):
/// a press that doesn't type while typing isn't engaged lets go of the field
/// (one leaving typing lets go as it ends); one that types keeps the field
/// the pane focused (a finger's press on the cells isn't prevented, and its
/// default would move focus to the cells, which take none).
fn pressed(doc: &mut Document, ev: &mut Event) {
	let st = press_state(doc);
	if st.was.is_none() {
		return;
	}
	if !st.engaged && st.leaving == Leaving::Never {
		blur_field_doc(doc);
	} else if doc.input().press_focus() == PressFocus::Normal
		&& doc
			.focused()
			.is_some_and(|f| doc.closest(f, TYPING).is_some())
	{
		ev.keep_focus();
	}
	crate::view::defer(doc, follow_focus);
}

/// The press under way opened a menu by being held (the phone composer's,
/// [`super::menus::rise`]): it types nothing, as a scroll doesn't
/// ([`scrolled`]), so a folded composer it held stays folded.
pub fn held(app: &mut Tern) {
	if !touch_client(app) {
		return;
	}
	scrolled(&mut app.ui);
	// Lifted already: what it engaged lets go all the same while nothing
	// that takes typing holds the keys.
	let typing = app
		.ui
		.focused()
		.is_some_and(|f| app.ui.closest(f, TYPING).is_some());
	if engaged(app) && !typing {
		resume(app, false);
	}
}

/// The press became a scroll or a pinch: a field it focused lets go, and so
/// does one a press that doesn't type leaves, unless it scrolls a chat or the
/// page of the plugin block typed into ([`Leaving::Tapped`]).
fn scrolled(doc: &mut Document) {
	let mut st = press_state(doc);
	let leaving = std::mem::take(&mut st.leaving);
	let gave = st.was.take().is_some_and(|(was, _)| !was);
	if leaving == Leaving::Ended || gave {
		st.engaged = false;
		set_press(doc, st);
		blur_field_doc(doc);
		crate::view::defer(doc, follow_focus);
	} else {
		set_press(doc, st);
	}
}

/// The press ended (capture, before its click): one that doesn't type lets
/// go of the field now, so the keyboard goes down once the tap landed on what
/// the finger touched, and a field its click focuses keeps focus; one that
/// engaged typing ([`engaging`]) shows it now, the composer opening, unless
/// it was a long press that selected terminal text ([`selecting`]). The
/// secondary button a long press's context menu lifts ends no press.
fn released(doc: &mut Document, ev: &mut Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	let mut st = press_state(doc);
	let engaged = st.engaged && matches!(st.was, Some((false, _)));
	st.was = None;
	if std::mem::take(&mut st.leaving) != Leaving::Never {
		st.engaged = false;
		set_press(doc, st);
		blur_field_doc(doc);
		crate::view::defer(doc, follow_focus);
	} else {
		set_press(doc, st);
		if engaged {
			crate::view::defer(doc, |app| {
				if selecting(app) {
					let mut st = press_state(&app.ui);
					st.engaged = false;
					set_press(&mut app.ui, st);
				}
				follow_focus(app);
				app.render();
			});
		} else {
			crate::view::defer(doc, follow_focus);
		}
	}
}

/// Whether the focused pane's terminal holds a touch selection, which the
/// press just lifted made: it types nothing, since the key row rising would
/// resize the grid under the selection and drop it.
fn selecting(app: &Tern) -> bool {
	app.session
		.focus_id()
		.and_then(|id| app.stage.grid(&app.ui, id))
		.is_some_and(|grid| grid.touch_selection())
}

/// Whether a text field (the keyboard's reason to show) holds focus.
fn field_focused_doc(doc: &Document) -> bool {
	doc.focused()
		.is_some_and(|f| doc.closest(f, "input,textarea,[contenteditable]").is_some())
}

/// Drops focus off a text field.
fn blur_field_doc(doc: &mut Document) {
	if field_focused_doc(doc) {
		doc.blur();
	}
}

/// Whether the key row rides the keyboard.
///
/// The focused pane's input has the
/// keys (a terminal's, or a chat's composer's, which keeps it focused), or
/// its completion sheet, which they type on in, with nothing covering the
/// pane.
pub fn key_row(app: &Tern) -> bool {
	let Some(grid) = app
		.session
		.focus_id()
		.and_then(|id| app.stage.grid(&app.ui, id))
	else {
		return false;
	};
	// The welcome (no host yet) covers the panes: no terminal takes keys.
	!super::phone::greets(app)
		&& (grid.focused(&app.ui) || completing(app))
		&& app.ui.children(grid.cover()).is_empty()
}

/// Whether the completion sheet (`super::complete`) holds focus.
fn completing(app: &Tern) -> bool {
	app.ui
		.focused()
		.is_some_and(|f| app.ui.closest(f, "#cmp").is_some())
}

/// Where the keyboard stands (automation state).
pub fn state(app: &Tern) -> Value {
	json!({
		"typing": engaged(app),
		"key_row": key_row(app),
		"extra_keys": super::extrakeys::state(app),
	})
}

#[cfg(test)]
mod tests {
	use std::{cell::Cell, path::PathBuf, rc::Rc};

	use stencil_math::Vec2;
	use stencil_ui::{
		EditContext, EventKind, HostRequest, InputEvent, Modifiers, NodeId, Pointer, PointerButton,
		PointerType, Tag, ui,
	};

	use super::super::{Tern, phone};
	use crate::{
		session::{PluginPane, Session, tests::Heard},
		settings::Settings,
	};

	/// A finger tapping a button off the field the keyboard is up for: the
	/// field keeps focus while the finger is down (the keyboard going down at
	/// once would move the button from under it), then the tap clicks the
	/// button and the field lets go, the keyboard with it.
	#[test]
	#[cfg(native)]
	fn a_tap_off_the_field_lets_go_of_it_once_it_landed() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let body = app.ui.body();
		let ui = &mut app.ui;
		let mut field = NodeId::default();
		let mut button = NodeId::default();
		ui!(retain ui, body =>
			<div>
				<input ref={&mut field} style="position:fixed;left:20px;top:200px;width:200px;height:30px;z-index:999"/>
				<button ref={&mut button} style="position:fixed;left:20px;top:300px;width:200px;height:40px;z-index:999">"Close"</button>
			</div>
		);
		let clicked = Rc::new(Cell::new(false));
		let seen = Rc::clone(&clicked);
		app.ui
			.on(button, EventKind::Click, move |_, _| seen.set(true));
		app.render();
		app.ui.update(1000.0);

		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let (pbutton, mods) = (PointerButton::Primary, Modifiers::default());
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let center = |app: &mut Tern, node: NodeId| app.ui.rect(node).raw().center();

		let Vec2 { x, y } = center(&mut app, field);
		input(&mut app, InputEvent::PointerDown { x, y, button: pbutton, clicks: 1, pointer, mods });
		input(&mut app, InputEvent::PointerUp { x, y, button: pbutton, pointer, mods });
		assert_eq!(app.ui.focused(), Some(field), "a tap on the field types");

		let Vec2 { x, y } = center(&mut app, button);
		input(&mut app, InputEvent::PointerDown { x, y, button: pbutton, clicks: 1, pointer, mods });
		assert_eq!(app.ui.focused(), Some(field), "the field keeps focus while the finger is down");
		input(&mut app, InputEvent::PointerUp { x, y, button: pbutton, pointer, mods });
		assert!(clicked.get(), "the tap clicked the button");
		assert_ne!(app.ui.focused(), Some(field), "the field let go once the tap landed");
	}

	/// A finger picking a choice in the question omp asks in place of its
	/// editor picks it as a button is pressed: the field lets go, the
	/// keyboard with it, while a press elsewhere on the question types.
	#[test]
	fn a_choice_in_a_question_is_picked_not_typed_into() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let body = app.ui.body();
		let ui = &mut app.ui;
		let mut field = NodeId::default();
		let mut choice = NodeId::default();
		let mut other = NodeId::default();
		let mut answer = NodeId::default();
		let mut rest = NodeId::default();
		ui!(retain ui, body =>
			<div>
				<input ref={&mut field} style="position:fixed;left:20px;top:200px;width:200px;height:30px;z-index:999"/>
				<div data-composer-part="composer" style="position:fixed;left:20px;top:300px;width:200px;height:160px;z-index:999">
					<div ref={&mut choice} role="option" style="height:40px">"Delete them"</div>
					<div ref={&mut other} role="option" class="sf-types" style="height:40px">"Other…"</div>
					<div role="option" style="height:40px">
						<input ref={&mut answer} role="textbox" style="width:160px;height:30px"/>
					</div>
					<div ref={&mut rest} style="height:40px">"Which files?"</div>
				</div>
			</div>
		);
		app.render();
		app.ui.update(1000.0);

		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let input = |app: &mut Tern, ev| {
			app.ui.handle_input(ev);
			app.drain_deferred();
		};
		let tap = |app: &mut Tern, node: NodeId| {
			let r = app.ui.rect(node).raw();
			let Vec2 { x, y } = r.center();
			input(app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
			input(app, InputEvent::PointerUp { x, y, button, pointer, mods });
		};

		tap(&mut app, field);
		assert_eq!(app.ui.focused(), Some(field), "a tap on the field types");
		tap(&mut app, choice);
		assert!(!super::engaged(&app), "a choice takes no typing");
		assert_ne!(app.ui.focused(), Some(field), "the field let go once the choice was picked");
		tap(&mut app, other);
		assert!(super::engaged(&app), "Other requests typing before its editor arrives");
		tap(&mut app, choice);
		tap(&mut app, answer);
		assert!(super::engaged(&app), "the inline field takes typing despite its option row");
		input(&mut app, InputEvent::Text("keep".into()));
		assert_eq!(app.ui.input_value(answer), "keep");
		tap(&mut app, choice);
		tap(&mut app, rest);
		assert!(super::engaged(&app), "the question's own text is the editor's");
	}

	/// A terminal whose command showed an inline surface (`ls`'s listing)
	/// holds that surface's dock region, empty: it stays a terminal, its
	/// key row in the terminal's layer, until a program docks a composer
	/// there.
	#[test]
	fn an_empty_dock_region_is_no_chat() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let body = app.ui.body();
		let ui = &mut app.ui;
		let mut tv = NodeId::default();
		let mut region = NodeId::default();
		ui!(retain ui, body =>
			<div ref={&mut tv} class="tv">
				<div class="tv-dock">
					<div ref={&mut region} class="sf-region sf-dock"/>
				</div>
			</div>
		);
		assert!(!super::chat(&app.ui, tv), "a lens's empty dock region");
		let ui = &mut app.ui;
		ui!(retain ui, region => <div data-composer-part="composer"/>);
		assert!(super::chat(&app.ui, tv), "a docked composer");
	}

	/// A plugin block's pane takes typing only through its fields: a press
	/// on the pane off them (the margin around the block's region) raises
	/// no keyboard, where a terminal's cells type.
	#[test]
	fn a_plugin_blocks_margin_is_not_typing() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		let id = app.session.focus_id().expect("a pane");
		let tv = app.stage.grid(&app.ui, id).expect("its grid").root();
		assert!(super::types(&app.ui, tv), "a terminal's cells type");

		app.session.pane_mut(id).expect("the pane").plugin = Some(PluginPane {
			kind:       String::from("hello.rail"),
			args:       Vec::new(),
			title:      String::from("Rail"),
			icon:       String::from("puzzle"),
			fullscreen: false,
		});
		app.render();
		let tv = app.stage.grid(&app.ui, id).expect("its grid").root();
		assert!(!super::types(&app.ui, tv), "a block's margin takes no typing");
		let ui = &mut app.ui;
		let field = ui.create(Tag::Input);
		ui.append(tv, field);
		assert!(super::types(&app.ui, field), "a block's field types");
	}

	/// A hardware keyboard's keys reach the plugin block a finger tapped,
	/// which takes no focus (the software keyboard would come up), until the
	/// drawer covers it. A terminal's program gets none that way: a tap on it
	/// focuses it.
	#[test]
	fn hardware_keys_reach_a_tapped_plugin_block_without_focus() {
		use std::sync::Arc;

		use stencil_ui::{Key, Physical};

		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let id = app.session.focus_id().expect("a pane");
		let sent = Arc::new(parking_lot::Mutex::new(Vec::new()));
		let pane = app.session.pane_mut(id).expect("the pane");
		pane.term = Some(stencil_term::Terminal::remote(
			stencil_term::Screen::new(80, 24),
			Heard(Arc::clone(&sent)),
			&stencil_term::Inbox::new(),
		));
		pane.plugin = Some(PluginPane {
			kind:       String::from("hello.rail"),
			args:       Vec::new(),
			title:      String::from("Rail"),
			icon:       String::from("puzzle"),
			fullscreen: false,
		});
		app.render();
		app.ui.update(1000.0);

		let input = |app: &mut Tern, ev| {
			super::super::keys::publish(app);
			stencil_window::Doc::ui(app).handle_input(ev);
			app.stage.reclaim_terms(&mut app.session);
			app.drain_deferred();
		};
		let press = |app: &mut Tern, key, mods| {
			sent.lock().clear();
			let physical = Physical::default();
			input(app, InputEvent::KeyDown { key, mods, repeat: false, physical });
			input(app, InputEvent::KeyUp { key, mods, physical });
			String::from_utf8(sent.lock().clone()).expect("UTF-8")
		};
		let none = Modifiers::default();
		let shift = Modifiers { shift: true, ..none };

		let tv = app.stage.grid(&app.ui, id).expect("its grid").root();
		let Vec2 { x, y } = app.ui.rect(tv).raw().center();
		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let button = PointerButton::Primary;
		input(&mut app, InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods: none });
		input(&mut app, InputEvent::PointerUp { x, y, button, pointer, mods: none });

		for (key, mods, bytes) in [
			(Key::Char('j'), none, "j"),
			(Key::Char('g'), shift, "G"),
			(Key::Space, none, " "),
			(Key::Down, none, "\x1b[B"),
			(Key::Enter, none, "\r"),
			(Key::Escape, none, "\x1b"),
			(Key::Tab, none, "\t"),
		] {
			assert_eq!(press(&mut app, key, mods), bytes, "{key:?}");
			assert_eq!(app.ui.focused(), None, "{key:?} raises no software keyboard");
		}
		#[cfg(native)]
		assert_eq!(crate::plugins::focused_block(&app), Some("hello.rail"), "its commands apply");

		phone::open(&mut app);
		assert!(phone::drawer_open(&app));
		app.ui.blur();
		assert_eq!(press(&mut app, Key::Char('j'), none), "", "the drawer covers it");
		phone::close(&mut app);
		app.ui.blur();
		assert_eq!(press(&mut app, Key::Char('j'), none), "j", "the drawer is gone");
		app.session.pane_mut(id).expect("the pane").plugin = None;
		app.render();
		app.ui.blur();
		assert_eq!(press(&mut app, Key::Char('j'), none), "", "a terminal needs focus");
	}

	/// While the user types into a plugin block's field, a finger dragging the
	/// block's page scrolls it with the keyboard up, and a tap there puts the
	/// keyboard away; a drag off the block lets go of the field.
	#[test]
	fn a_drag_over_a_plugin_block_keeps_typing_into_its_field() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let id = app.session.focus_id().expect("a pane");
		app.session.pane_mut(id).expect("the pane").plugin = Some(PluginPane {
			kind:       String::from("hello.rail"),
			args:       Vec::new(),
			title:      String::from("Rail"),
			icon:       String::from("puzzle"),
			fullscreen: false,
		});
		app.render();
		let tv = app.stage.grid(&app.ui, id).expect("its grid").root();
		let body = app.ui.body();
		let mut field = NodeId::default();
		let mut page = NodeId::default();
		let mut outside = NodeId::default();
		let ui = &mut app.ui;
		ui!(retain ui, tv =>
			<div>
				<input ref={&mut field} style="position:fixed;left:20px;top:200px;width:200px;height:30px;z-index:999"/>
				<button ref={&mut page} style="position:fixed;left:20px;top:300px;width:200px;height:200px;z-index:999">"A card"</button>
			</div>
		);
		ui!(retain ui, body =>
			<div ref={&mut outside} style="position:fixed;left:20px;top:550px;width:200px;height:200px;z-index:999"/>
		);
		app.render();
		app.ui.update(1000.0);

		let pointer = Pointer {
			kind: PointerType::Touch,
			id: 1,
			pressure: 0.5,
			primary: true,
			..Pointer::MOUSE
		};
		let (button, mods) = (PointerButton::Primary, Modifiers::default());
		let press = |app: &mut Tern, node: NodeId, by: f32| {
			let Vec2 { x, y } = app.ui.rect(node).raw().center();
			for ev in [
				InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
				InputEvent::PointerMove { x, y: y + by, pointer, mods },
				InputEvent::PointerUp { x, y: y + by, button, pointer, mods },
			] {
				app.ui.handle_input(ev);
				app.drain_deferred();
			}
		};

		press(&mut app, field, 0.0);
		assert!(super::engaged(&app), "a tap on the field types");
		press(&mut app, page, -60.0);
		assert!(super::engaged(&app), "the keyboard stays up under a drag");
		let typed_in = app
			.ui
			.focused()
			.and_then(|focused| app.ui.closest(focused, ".tv"));
		assert_eq!(typed_in, Some(tv), "and the block keeps the keys");
		press(&mut app, page, 0.0);
		assert!(!super::engaged(&app), "a tap puts the keyboard away");

		press(&mut app, field, 0.0);
		press(&mut app, outside, -60.0);
		assert!(!super::engaged(&app), "a drag off the block lets go of the field");
	}

	/// A program putting its focus on no field ends the typing in its pane
	/// (the keyboard goes down), and only there: a field elsewhere keeps it.
	#[test]
	fn a_program_ending_typing_lets_go_of_its_panes_field_only() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		app.render();
		let id = app.session.focus_id().expect("a pane");
		let tv = app.stage.grid(&app.ui, id).expect("its grid").root();
		let body = app.ui.body();
		let ui = &mut app.ui;
		let outside = ui.create(Tag::Input);
		ui.append(body, outside);
		let inside = ui.create(Tag::Input);
		ui.append(tv, inside);

		app.ui.focus(outside);
		super::resume(&mut app, true);
		super::end_typing(&mut app, id);
		assert!(super::engaged(&app), "typing in another field goes on");
		assert_eq!(app.ui.focused(), Some(outside));

		app.ui.focus(inside);
		super::end_typing(&mut app, id);
		assert!(!super::engaged(&app), "the pane's typing ended");
		assert_ne!(app.ui.focused(), Some(inside), "its field let go");
		assert!(!app.ui.has_class(app.regions.panel, "ph-typing"));
	}

	/// A surface's field (`.sf-input`: omp's `/btw` follow-up) focused while
	/// typing is engaged counts as typing, as a pane's input does.
	#[test]
	fn a_surface_field_counts_as_typing() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		let body = app.ui.body();
		let ui = &mut app.ui;
		let field = ui!(retain ui, body =>
			<div class="sf-input" role="textbox" tabindex="0"
				style="position:fixed;left:20px;top:200px;width:200px;height:30px;z-index:999"/>
		);
		app.render();
		app.ui.focus(field);
		super::resume(&mut app, true);
		assert!(app.ui.has_class(app.regions.panel, "ph-typing"));
	}

	/// A finger's tap on the scrollbar of a terminal or an editor types
	/// nothing with the keyboard down, and isn't reported to the platform
	/// either: over a field a mouse focused, whose keyboard is down while
	/// typing is engaged, the report alone would raise it.
	#[test]
	fn a_scrollbar_tap_never_asks_the_platform_for_the_keyboard() {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		app.ui.set_viewport(1180.0, 820.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the touch client");
		let body = app.ui.body();
		let ui = &mut app.ui;
		let mut field = NodeId::default();
		let mut track = NodeId::default();
		let mut editor = NodeId::default();
		let mut rail = NodeId::default();
		ui!(retain ui, body =>
			<div>
				<input ref={&mut field} style="position:fixed;left:20px;top:200px;width:200px;height:30px;z-index:999"/>
				<div class="tv" style="position:fixed;left:20px;top:300px;width:200px;height:100px;z-index:999">
					<div ref={&mut track} class="kit-bar tv-bar has"/>
				</div>
				<div ref={&mut editor} role="textbox" tabindex="0" style="position:fixed;left:20px;top:450px;width:200px;height:100px;z-index:999">
					<div ref={&mut rail} class="kit-bar ed-sbar has" style="position:absolute;display:block;right:0;top:0;width:14px;height:100px"/>
				</div>
			</div>
		);
		app.ui
			.set_edit_context(editor, Some(EditContext { multiline: true, read_only: false }));
		for bar in [track, rail] {
			app.ui.on(bar, EventKind::PointerDown, |_, ev| ev.prevent());
		}
		app.render();
		app.ui.update(1000.0);

		let press = |app: &mut Tern, node: NodeId, kind: PointerType| {
			let Vec2 { x, y } = app.ui.rect(node).raw().center();
			let hit = app.ui.hit_test(x, y);
			assert_eq!(hit, Some(node), "the press lands on it");
			let pointer = Pointer { kind, id: 1, pressure: 0.5, primary: true, ..Pointer::MOUSE };
			let (button, mods) = (PointerButton::Primary, Modifiers::default());
			for ev in [
				InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods },
				InputEvent::PointerUp { x, y, button, pointer, mods },
			] {
				app.ui.handle_input(ev);
				app.drain_deferred();
			}
			let mut requests = Vec::new();
			app.ui.drain_host_requests(&mut requests);
			requests
				.iter()
				.any(|r| matches!(r, HostRequest::Tapped(PointerType::Touch)))
		};

		for bar in [track, rail] {
			assert!(!press(&mut app, bar, PointerType::Touch), "no tap for the keyboard");
			assert!(!super::engaged(&app), "a scrollbar takes no typing");
		}
		press(&mut app, field, PointerType::Mouse);
		assert!(super::engaged(&app), "a mouse keeps the desktop's rules");
		for bar in [track, rail] {
			assert!(!press(&mut app, bar, PointerType::Touch), "the keyboard stays down");
			assert_eq!(app.ui.focused(), Some(field), "the field keeps the keys");
		}
		assert!(press(&mut app, field, PointerType::Touch), "a tap on the field raises it");
	}
}

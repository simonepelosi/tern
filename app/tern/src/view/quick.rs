//! The quick terminal (Settings › Keyboard › Quick terminal): a Tern window
//! of its own, a keypress away from any app.
//!
//! Its global hotkey ([`Settings::quick_hotkey`]) or `tern quick` shows it
//! over whatever app is in front, on the display under the pointer, and
//! hides it again (iTerm2's hotkey window, Visor, Guake). The process opens
//! it on the first press and keeps it open, hidden, from then on
//! ([`super::windows::ask_quick`]). Its sessions are the session daemon's
//! under a window key of their own ([`crate::daemon::QUICK_WINDOW`]), so
//! hiding it ends no program and they outlive quitting Tern.
//!
//! It is a non-activating panel on every Space and over full-screen apps:
//! showing it takes the keyboard but leaves the app in front active (its
//! menu bar stays), brings no other Tern window forward and switches no
//! Space; hiding it hands the keyboard back. It hides on its hotkey, when
//! it loses the focus ([`Settings::quick_autohide`]) and when its last tab
//! closes, a fresh shell waiting for its next show. Its Files pane is its
//! own, hidden as it opens whatever the other windows show.
//!
//! Its style ([`QuickStyle`]):
//! - **Drop**: a glass card hanging just below the menu bar, and lower by
//!   [`Settings::quick_drop_offset`], most of the screen's width (at most
//!   [`DROP_MAX_WIDTH`]), in the float layout's chrome: its tabs in a pill that
//!   fades while you type. Its user sizes it by its edges, and it keeps that
//!   size (in its structure, as windows keep theirs).
//! - **Summon**: a card a fifth of the way down the screen, Spotlight's place,
//!   as tall as what its tab's terminals show: one line at a fresh prompt,
//!   growing down to each terminal's cursor as output comes, and the whole card
//!   for full-screen programs, blocks that are no terminal and overlays that
//!   need the room (the palette, Settings, Carly…). Its terminals keep the rows
//!   of the whole card, so no program resizes as the card grows. Once it shows
//!   more than its prompt, its foot names Keep as a tab ([`keep`]) and Clear,
//!   which takes it back to one line.
//!
//!   Dragging its edges sizes it instead ([`Drag`]): it keeps that height
//!   ([`Settings::quick_summon_height`]) whatever it shows, its terminals
//!   taking the card's rows, until a drag to a line or so
//!   ([`SELF_SIZES_BELOW`]) has it size itself again. A dragged width stays
//!   ([`Settings::quick_summon_width`]).
//!
//!   A chat alone in it (omp's) draws compact ([`compact`]) and sizes the
//!   card the same way ([`chat_height`]): empty, the card is its composer;
//!   talking, it shows the latest exchange, earlier prompts folded behind a
//!   pill at its top that shows them all ([`unfold`], as scrolling back does)
//!   until the next prompt. The grid shows only the card's height of its
//!   pane, its composer riding the card's foot ([`Grid::set_shown`]).
//!
//! The window is the card: a lone pane wears no card of its own in it.
//!
//! On macOS it unrolls from its top edge and rolls back up (`quick.css`),
//! the window's vibrancy clipped to the same shape (Reel's popup does the
//! same); elsewhere it shows and hides at once.
//!
//! [`Settings::quick_hotkey`]: crate::settings::Settings::quick_hotkey
//! [`Settings::quick_autohide`]: crate::settings::Settings::quick_autohide
//! [`Settings::quick_drop_offset`]: crate::settings::Settings::quick_drop_offset
//! [`Settings::quick_summon_height`]: crate::settings::Settings::quick_summon_height
//! [`Settings::quick_summon_width`]: crate::settings::Settings::quick_summon_width

use stencil_i18n::tr;
use stencil_kit::Kbd;
use stencil_platform::{Chrome, Display, Host, Level, Material, Rect, Size, Vec2, WindowOptions};
use stencil_term::Prompt;
use stencil_termview::{ContentFit, Grid};
use stencil_ui::ui;
use tern_icons::Icon;

use super::{Tern, commands::Command, keymap};
use crate::{
	layout::Node,
	settings::{FilesLayout, QuickStyle, Settings, WindowChrome},
};

/// The control protocol's `target` name of the quick terminal's window.
pub const TARGET: &str = "quick";

/// Drop's default width, as a share of the work area's.
const DROP_WIDTH: f32 = 0.8;
/// Drop's widest default (points): full-width lines are hard to read on
/// wide displays.
pub const DROP_MAX_WIDTH: f32 = 1200.0;
/// Drop's default height, as a share of the work area's.
const DROP_HEIGHT: f32 = 0.45;
/// Summon's width, as a share of the work area's, and its bounds (points).
const SUMMON_WIDTH: (f32, f32, f32) = (0.5, 600.0, 760.0);
/// Where Summon's top sits, as a share of the work area's height.
const SUMMON_TOP: f32 = 0.2;
/// Summon's tallest card, as a share of the work area's height.
const SUMMON_HEIGHT: f32 = 0.6;
/// The height of Summon's foot (`quick.css`'s `#tn-quick-foot`).
const FOOT: f32 = 32.0;
/// The gap between the card and the work area's edges (points).
const MARGIN: f32 = 8.0;
/// The smallest window either style takes (points).
const MIN: Size = Size::new(320.0, 24.0);
/// The smallest Drop its structure keeps and reopens (points; windows'
/// smallest is larger: [`crate::session::Session::set_min_window`]).
pub const MIN_KEPT: (u32, u32) = (320, 120);
/// Summon dragged shorter than this (points) sizes itself again.
const SELF_SIZES_BELOW: f32 = 120.0;

/// The quick terminal window's stylesheet: the unroll, Summon's card and its
/// foot, registered on the window root and the stage and peek it styles.
const QUICK: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/quick.css");
/// How fast Summon's height follows its content: the time constant of its
/// exponential ease (ms).
const EASE_MS: f64 = 45.0;
/// Over a chat's latest exchange, the room Summon's card keeps for the
/// earlier pill (`quick.css`'s `#tn-quick-earlier`, points).
const EARLIER_ROOM: f32 = 28.0;
/// Over a chat's first exchange, the room Summon's card keeps (points).
const LEAD: f32 = 4.0;

/// The quick terminal's side of its window's document ([`Tern::quick`]).
#[derive(Default)]
pub struct Quick {
	/// On screen, or on its way (the reveal runs).
	shown:    bool,
	/// The dismissal runs: the window orders out once it settles.
	hiding:   bool,
	/// Its show or hide asked for since the last sync: `Some(true)` shows
	/// it, `Some(false)` hides it.
	want:     Option<bool>,
	/// The work area of the display it showed on last (screen points).
	area:     Option<Rect>,
	/// Summon: its terminals' height (points), its tallest card's there.
	panel:    f32,
	/// Drop's size as its user left it, once known (the structure's, then
	/// what the window measured as it hid).
	size:     Option<Size>,
	/// The structure's size was read
	/// ([`crate::session::Session::take_open_place`]).
	placed:   bool,
	/// The frame it set last.
	frame:    Option<Rect>,
	/// Summon: the card's height (points), easing toward its content's.
	height:   f32,
	/// Summon: the height its content wants, measured as the last frame laid
	/// it out.
	target:   f32,
	/// Summon: its foot shows.
	footed:   bool,
	/// Summon: its chat shows its whole transcript rather than its latest
	/// exchange (the earlier pill pressed, or the chat scrolled back), until
	/// its next prompt.
	unfolded: bool,
	/// Summon: the prompts its chat had at the last tick; one more folds it
	/// again.
	prompts:  usize,
	/// Summon: its chat's earlier prompts the pill names (0: no pill).
	earlier:  usize,
	/// Summon: its lone pane is a chat in conversation, whose Keep as a tab
	/// and Clear float at the card's corner instead of its foot.
	talking:  bool,
	/// Summon: the pane whose grid shows only the card's height of it
	/// ([`show_top`]).
	topped:   Option<u64>,
	/// Staged for scenarios ([`stage`]): no window follows the card, so the
	/// document clips itself to it (`html.tn-quick-staged`).
	staged:   bool,
	/// Document time of the last ease step (ms).
	eased:    Option<f64>,
	/// Stage geometry used by the last Summon measurement.
	layout:   u64,
	/// Summon: its user is dragging its edges.
	drag:     Option<Drag>,
	/// The vibrancy clip set last (the reveal, macOS).
	#[cfg(target_os = "macos")]
	clip:     Option<(Rect, f64)>,
}

/// A drag of Summon's edges: the window's size decides the card's while it
/// runs, and what it changed is kept as it ends ([`Self::keep`]).
#[derive(Clone, Copy)]
struct Drag {
	/// The card's size as the drag began (points).
	from:   Size,
	/// The width it was dragged to, once it changed.
	width:  Option<f32>,
	/// The height it was dragged to, its foot included, once it changed.
	height: Option<f32>,
}

impl Drag {
	/// A drag of a card `from` in size.
	const fn new(from: Size) -> Self {
		Self { from, width: None, height: None }
	}

	/// The card is `size` now. An axis the drag never moved stays unset, so a
	/// side edge leaves the height to the content.
	fn to(&mut self, size: Size) {
		let moved = |dragged: Option<f32>, from: f32, to: f32| {
			(dragged.is_some() || (to - from).abs() >= 1.0).then_some(to)
		};
		self.width = moved(self.width, self.from.w, size.w);
		self.height = moved(self.height, self.from.h, size.h);
	}

	/// Keeps what the drag changed in `settings`: a height under
	/// [`SELF_SIZES_BELOW`] clears the kept one. Returns whether they changed.
	fn keep(self, settings: &mut Settings) -> bool {
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "whole points; the cast saturates"
		)]
		let points = |v: f32| v.round() as u16;
		let was = (settings.quick_summon_width, settings.quick_summon_height);
		if let Some(width) = self.width {
			settings.quick_summon_width = Some(points(width));
		}
		if let Some(height) = self.height {
			settings.quick_summon_height = (height >= SELF_SIZES_BELOW).then(|| points(height));
		}
		was != (settings.quick_summon_width, settings.quick_summon_height)
	}
}

/// The quick terminal's window options.
///
/// Hidden until it shows, a non-activating panel above other windows on
/// every Space, over the HUD material, its controls none (its chrome is the
/// app's, which draws none here). On Linux it is a layer surface where the
/// compositor offers them (KDE,
/// wlroots compositors, Hyprland, COSMIC): above every window, full-screen
/// ones included ([`Level::Status`]); elsewhere an ordinary toplevel.
pub fn options() -> WindowOptions {
	WindowOptions {
		title: tr!("stage.quick.quick_terminal").into_owned(),
		size: Size::new(960.0, 420.0),
		min_size: MIN,
		background: stencil_color::Rgba::TRANSPARENT,
		titlebar_height: 0.0,
		material: Some(Material::Hud),
		chrome: Chrome::Client,
		level: if cfg!(target_os = "linux") {
			Level::Status
		} else {
			Level::Floating
		},
		non_activating: true,
		all_spaces: true,
		visible: false,
		#[cfg(target_os = "macos")]
		text_accessories: false,
		..WindowOptions::default()
	}
}

/// Makes window `app` the quick terminal: its state, Summon's foot and
/// earlier pill, and a Files pane of its own, hidden.
pub fn mount(app: &mut Tern) {
	let chrome = app.session.window_chrome().clone();
	app.session.land_window_chrome(WindowChrome {
		files: FilesLayout { open: false, ..chrome.files },
		..chrome
	});
	let ui = &mut app.ui;
	let root = ui.root();
	ui.attach_component_sheets(root, "tn-quick", &[QUICK]);
	ui.add_component_sheet(super::stage::STAGE_HOST, &QUICK);
	ui.add_component_sheet("tn-peek", &QUICK);
	app.desktop.quick = Some(Quick::default());
	sync_classes(app);
}

/// Syncs the quick terminal's `<html>` classes and foot (none in other
/// windows).
///
/// The classes follow its style (`tn-quick`, `tn-quick-drop` or
/// `tn-quick-summon`, `tn-quick-foot` while Summon's foot shows,
/// `tn-quick-sized` while it keeps the height its user dragged it to,
/// `tn-quick-earlier` while its earlier pill does, `tn-quick-staged` in
/// scenarios), the foot's keycaps the keymap, the pill's label the count.
pub fn sync_classes(app: &mut Tern) {
	let Some(quick) = app.desktop.quick.as_ref() else {
		return;
	};
	let style = app.session.settings.quick_style;
	let sized = kept_height(app).is_some();
	let html = app.ui.root();
	app.ui.add_class(html, "tn-quick");
	app.ui
		.toggle_class(html, "tn-quick-drop", style == QuickStyle::Drop);
	app.ui
		.toggle_class(html, "tn-quick-summon", style == QuickStyle::Summon);
	let summon = style == QuickStyle::Summon;
	app.ui
		.toggle_class(html, "tn-quick-foot", summon && quick.footed);
	app.ui.toggle_class(html, "tn-quick-sized", summon && sized);
	app.ui
		.toggle_class(html, "tn-quick-earlier", summon && quick.earlier > 0);
	app.ui
		.toggle_class(html, "tn-quick-chat", summon && quick.talking);
	app.ui.toggle_class(html, "tn-quick-staged", quick.staged);
	let ui = &mut app.ui;
	let body = ui.body();
	ui!(retain ui, body =>
		<div id="tn-quick-foot" role="toolbar" aria-label={tr!("stage.quick.quick_terminal_2")}>
			<button class="btn sm quiet tn-qf-act" title={tr!("stage.quick.keep_this_terminal_as_a_tab_of")}
				on:click={|doc, _| crate::view::defer(doc, |app| Command::KeepQuick.run(app))}>
				<i:tabs-h/><span class="tn-qf-lbl">{tr!("stage.quick.keep_tab")}</span>
				<Kbd key={keymap::command_label(Command::KeepQuick, "cmd+enter")}/>
			</button>
			<button class="btn sm quiet tn-qf-act" title={tr!("stage.quick.clear_the_screen_and_scrollback")}
				on:click={|doc, _| crate::view::defer(doc, |app| Command::Clear.run(app))}>
				<i:eraser/><span class="tn-qf-lbl">{tr!("stage.quick.clear")}</span>
				<Kbd key={keymap::command_label(Command::Clear, "shift+cmd+k")}/>
			</button>
		</div>
	);
	ui!(retain ui, body =>
		<button id="tn-quick-earlier" title={tr!("stage.quick.show_the_whole_chat")}
			on:click={|doc, ev| { ev.stop(); crate::view::defer(doc, unfold); }}>
			<i:arrow-up/><span>{tr!("stage.quick.earlier", count = quick.earlier)}</span>
		</button>
	);
}

/// Asks the quick terminal in window `app` to show (a click on an agent's
/// notification for one of its panes); its next sync does.
pub const fn reveal(app: &mut Tern) {
	if let Some(quick) = app.desktop.quick.as_mut() {
		quick.want = Some(true);
	}
}

/// Window `app` lost the focus: the quick terminal hides, unless its
/// setting keeps it ([`Settings::quick_autohide`]).
///
/// [`Settings::quick_autohide`]: crate::settings::Settings::quick_autohide
pub const fn blurred(app: &mut Tern) {
	let autohide = app.session.settings.quick_autohide;
	if let Some(quick) = app.desktop.quick.as_mut()
		&& autohide
		&& quick.shown
		&& !quick.hiding
	{
		quick.want = Some(false);
	}
}

/// Whether Keep as a tab applies in window `app`: it is the quick terminal,
/// its focused block runs a program on this machine and another window is
/// open to take it.
pub fn keeps(app: &Tern) -> bool {
	app.desktop.quick.is_some()
		&& app.session.focused().is_some_and(|pane| {
			crate::session::hosts::host_of(pane.id) == crate::session::hosts::LOCAL
				&& pane.body.is_program()
		})
		&& super::windows::has_main()
}

/// Keep as a tab (⌘⏎): moves the quick terminal's focused terminal to the
/// main window.
///
/// The terminal leaves the quick terminal, its program running on, and
/// opens as a tab of the main window focused last, which comes to the
/// front; the quick terminal hides, a fresh shell taking that terminal's
/// place in it when it was its last. A toast says so when it can't move.
pub fn keep(app: &mut Tern) {
	if !keeps(app) {
		return;
	}
	let Some(id) = app.session.focus_id() else {
		return;
	};
	let Some(handoff) = app.session.release_pane(id) else {
		stencil_kit::toast_level(
			&mut app.ui,
			stencil_kit::ToastLevel::Info,
			&tr!("stage.quick.couldn_t_keep_it_as_a_tab"),
			&tr!("stage.quick.its_program_ended_follows_tmux_or_the"),
		);
		return;
	};
	if let Some(handoff) = super::windows::hand_over(handoff) {
		// No window took it after all: it stays here.
		app.session.adopt_pane(handoff);
		return;
	}
	if let Some(quick) = app.desktop.quick.as_mut() {
		quick.want = Some(false);
	}
	app.render();
}

/// Brings the quick terminal's window in step, after every event, wake and
/// frame ([`super::window`]'s turn).
///
/// It shows or hides as its hotkey, `tern quick`, Keep as a tab or the
/// focus ask, and hides once its last tab closed, a fresh shell taking its
/// place; places itself on the display under the pointer as it shows;
/// sizes Summon's card to its content, or as its user drags it
/// ([`track_drag`]); pushes the reveal's shape to the window's vibrancy,
/// and orders the window out once a dismissal settles, keeping Drop's size
/// as its user left it.
pub fn sync(app: &mut Tern, host: &mut Host) {
	if app.desktop.quick.is_none() {
		return;
	}
	refill(app);
	let place = (!quick(app).placed).then(|| app.session.take_open_place());
	let asked = super::windows::take_quick_asked(app);
	let focused = app.session.window_focused;
	let style = app.session.settings.quick_style;
	let q = quick_mut(app);
	if let Some(place) = place {
		q.placed = true;
		let size = place.size.map(|s| s.as_size());
		q.size = q.size.or(size);
	}
	if asked {
		let up = q.shown && !q.hiding;
		q.want = Some(!(up && focused));
	}
	let dragging = track_drag(app, host, style);
	let q = quick_mut(app);
	match q.want.take() {
		Some(true) => show(app, host, style),
		// Its question about quitting takes the focus from it, not the screen.
		Some(false) if super::windows::quit::asks(app) => {},
		Some(false) => hide(app, host),
		None => {},
	}
	let q = quick_mut(app);
	if q.shown
		&& !q.hiding
		&& !dragging
		&& style == QuickStyle::Summon
		&& let Some(area) = q.area
	{
		let frame = summon_card(app, area);
		set_frame(quick_mut(app), host, frame);
	}
	#[cfg(target_os = "macos")]
	sync_clip(app, host);
	let q = quick_mut(app);
	if q.hiding && !unrolling(app) {
		settle_hidden(app, host);
	}
}

/// Follows a drag of Summon's edges while the host reports one
/// ([`Host::live_resizing`]), and keeps the size it left as it ends. Returns
/// whether one runs: the window's frame is its user's until then.
fn track_drag(app: &mut Tern, host: &Host, style: QuickStyle) -> bool {
	let q = quick(app);
	if style == QuickStyle::Summon && q.shown && !q.hiding && host.live_resizing() {
		if let Some(from) = q.frame.map(|f| f.size()) {
			drag_to(app, from, host.window().frame().size());
		}
		return true;
	}
	end_drag(app);
	false
}

/// Summon's edges are dragged to `size`, by a drag that began at `from`.
fn drag_to(app: &mut Tern, from: Size, size: Size) {
	let sized = kept_height(app).is_some();
	quick_mut(app).drag.get_or_insert(Drag::new(from)).to(size);
	if kept_height(app).is_some() != sized {
		sync_classes(app);
	}
}

/// Keeps the size a drag of Summon's edges left ([`Drag::keep`]), if one
/// just ended.
fn end_drag(app: &mut Tern) {
	let q = quick_mut(app);
	let Some(drag) = q.drag.take() else {
		return;
	};
	// Where the drag left the window, not where it was put.
	q.frame = None;
	if drag.keep(&mut app.session.settings) {
		app.session.save_settings();
	}
	app.render();
}

/// The height Summon's card keeps since its user dragged it there (points,
/// its foot included), no taller than its display, and the whole card while an
/// overlay needs the room ([`crowded`]); `None` while it sizes itself.
fn kept_height(app: &Tern) -> Option<f32> {
	let q = quick(app);
	if let Some(height) = q.drag.and_then(|d| d.height) {
		return Some(height);
	}
	let height = f32::from(app.session.settings.quick_summon_height?);
	let most = q.area.map_or(f32::MAX, |area| area.h - 2.0 * MARGIN);
	let height = height.min(most).max(MIN.h);
	Some(if crowded(app) {
		height.max((q.panel + FOOT).min(most))
	} else {
		height
	})
}

/// Summon's frame on work area `area` as its card stands: its user's size,
/// else its own width and the height its content eased to.
fn summon_card(app: &Tern, area: Rect) -> Rect {
	let q = quick(app);
	let height = kept_height(app).unwrap_or(q.height + if q.footed { FOOT } else { 0.0 });
	let width = app.session.settings.quick_summon_width.map(f32::from);
	summon_frame(area, width, height)
}

/// Puts the quick terminal in window `app` away once its session's last tab
/// closed (⌘W, `exit`), a fresh shell waiting for its next show: it never
/// shows the empty state, whatever tabs its other sessions keep (each
/// remote host it attaches gets one of its own).
fn refill(app: &mut Tern) {
	if app.session.tab().is_some() {
		return;
	}
	app.session.new_tab();
	app.render();
	let q = quick_mut(app);
	if q.shown && !q.hiding {
		q.want = Some(false);
	}
}

/// Shows the quick terminal on the display under the pointer, placed for
/// `style`, and gives it the keyboard; unrolls it when it was hidden.
fn show(app: &mut Tern, host: &Host, style: QuickStyle) {
	let area = work_area(&host.displays(), host.cursor_position());
	let window = host.window();
	let hidden = !window.is_visible() || quick(app).hiding;
	if let Some(area) = area {
		set_area(app, area);
		let frame = match style {
			QuickStyle::Drop => {
				let offset = f32::from(app.session.settings.quick_drop_offset);
				drop_frame(area, offset, quick(app).size)
			},
			QuickStyle::Summon => {
				let chat = chat(app);
				let content = summon_content(app, chat);
				let q = quick_mut(app);
				q.height = content.0;
				q.target = content.0;
				q.footed = content.1;
				summon_card(app, area)
			},
		};
		set_frame(quick_mut(app), host, frame);
	}
	if hidden && ANIMATES {
		unroll(app, true);
	}
	let q = quick_mut(app);
	q.shown = true;
	q.hiding = false;
	q.eased = None;
	window.show(false);
	window.make_key();
	app.render();
}

/// Starts hiding the quick terminal: it rolls up first where it animates,
/// else orders out now ([`settle_hidden`]).
fn hide(app: &mut Tern, host: &mut Host) {
	let q = quick_mut(app);
	if !q.shown || q.hiding {
		return;
	}
	q.hiding = true;
	if ANIMATES {
		unroll(app, false);
		app.render();
	} else {
		settle_hidden(app, host);
	}
}

/// Orders the quick terminal's window out once hidden, handing the keyboard
/// back, and keeps Drop's size as its user left it.
#[cfg_attr(
	not(target_os = "macos"),
	expect(clippy::needless_pass_by_ref_mut, reason = "macOS clears the material clip")
)]
fn settle_hidden(app: &mut Tern, host: &mut Host) {
	let window = host.window();
	if app.session.settings.quick_style == QuickStyle::Drop && window.is_visible() {
		let size = window.frame().size();
		let q = quick_mut(app);
		if q.frame.map(|f| f.size()) != Some(size) {
			q.size = Some(size);
			if app.session.set_window_place(size.as_dsize(), None, None) {
				app.session.publish();
			}
		}
	}
	window.resign_key();
	window.hide();
	let q = quick_mut(app);
	q.shown = false;
	q.hiding = false;
	q.frame = None;
	#[cfg(target_os = "macos")]
	if q.clip.take().is_some() {
		host.set_material_clip(None);
	}
	let html = app.ui.root();
	app.ui.remove_class(html, "tn-quick-unroll");
	app.ui.remove_class(html, "tn-quick-away");
}

/// Sets the window's frame to `frame` unless it is there already.
fn set_frame(q: &mut Quick, host: &Host, frame: Rect) {
	if q.frame != Some(frame) {
		host.window().set_frame(frame);
		q.frame = Some(frame);
	}
}

/// Takes on work area `area`: Summon's terminals keep the rows of its
/// tallest card there ([`set_panel`]).
fn set_area(app: &mut Tern, area: Rect) {
	if quick(app).area != Some(area) {
		quick_mut(app).area = Some(area);
		set_panel(app, summon_max(area));
	}
}

/// Gives Summon's terminals `height` points (`--tn-quick-panel`), its
/// tallest card's.
fn set_panel(app: &mut Tern, height: f32) {
	quick_mut(app).panel = height;
	let html = app.ui.root();
	app.ui
		.style(html)
		.var("--tn-quick-panel", stencil_ui::css::Length::Px(height));
}

/// Makes window `app` the quick terminal in `style`, shown, for scenarios
/// (`quick drop|summon`).
///
/// It shows as on a display of the viewport's size: Summon's tallest card
/// fills the viewport, its foot included. Nothing places a window, so the
/// viewport stays as it is; [`state`] says how tall the card would be.
pub fn stage(app: &mut Tern, style: QuickStyle) {
	if app.desktop.quick.is_none() {
		mount(app);
	}
	app.session.settings.quick_style = style;
	let viewport = app.ui.viewport;
	set_panel(app, (viewport.h - FOOT).max(MIN.h));
	let q = quick_mut(app);
	q.shown = true;
	q.hiding = false;
	q.staged = true;
	q.area = Some(Rect::from_origin_size(Vec2::ZERO, viewport));
	sync_classes(app);
	app.render();
}

/// Drags the staged Summon card's bottom edge until it is `height` points
/// tall, for scenarios (`quick drag`).
pub fn stage_drag(app: &mut Tern, height: f32) {
	let q = quick(app);
	let from = Size::new(app.ui.viewport.w, q.height + if q.footed { FOOT } else { 0.0 });
	drag_to(app, from, Size::new(from.w, height));
	end_drag(app);
}

/// The quick terminal in window `app` for the control protocol's `state`:
/// its style, whether it shows, and Summon's card height and foot; `null`
/// in other windows.
pub fn state(app: &Tern) -> serde_json::Value {
	let Some(q) = app.desktop.quick.as_ref() else {
		return serde_json::Value::Null;
	};
	serde_json::json!({
		"style": app.session.settings.quick_style.to_string(),
		"shown": q.shown && !q.hiding,
		"height": q.target,
		"foot": q.footed,
		"earlier": q.earlier,
		"unfolded": q.unfolded,
	})
}

/// Eases Summon's card toward the height its content wants, measured as
/// the last frame laid it out; returns whether it needs another frame.
pub fn tick(app: &mut Tern, now_ms: f64) -> bool {
	if app.desktop.quick.is_none() {
		return false;
	}
	if app.session.settings.quick_style != QuickStyle::Summon {
		// Drop shows its panes whole.
		return show_top(app, None);
	}
	let q = quick(app);
	if !q.shown || q.hiding {
		return false;
	}
	let chat = chat(app);
	let sized = kept_height(app).is_some();
	let earlier = fold(app, chat);
	let (target, footed) = summon_content(app, chat);
	let talking = chat.is_some_and(|c| !c.fit.seated && c.float.is_none());
	let layout = app.ui.layout_revision(app.stage.root());
	let q = quick_mut(app);
	q.target = target;
	q.layout = layout;
	if q.footed != footed || q.earlier != earlier || q.talking != talking {
		q.footed = footed;
		q.earlier = earlier;
		q.talking = talking;
		sync_classes(app);
	}
	let q = quick_mut(app);
	let dt = q.eased.map_or(16.0, |then| (now_ms - then).max(0.0));
	q.eased = Some(now_ms);
	let gap = q.target - q.height;
	// A card its user sized is that size at once.
	let easing = !sized && gap.abs() >= 0.5;
	if easing {
		#[expect(clippy::cast_possible_truncation, reason = "a share of a pixel gap")]
		let step = (1.0 - (-dt / EASE_MS).exp()) as f32;
		q.height += gap * step;
	} else {
		q.height = q.target;
		q.eased = None;
	}
	let (height, staged) = (q.height, q.staged);
	if staged {
		let window = height + if footed { FOOT } else { 0.0 };
		let html = app.ui.root();
		app.ui
			.style(html)
			.var("--tn-quick-window", stencil_ui::css::Length::Px(window));
	}
	// A card its user sized is as tall as its panel: it shows its chat whole.
	let topped = show_top(app, chat.filter(|_| !sized).map(|c| (c.id, height)));
	easing || topped
}

/// A chat alone in Summon's card ([`chat`]).
#[derive(Clone, Copy)]
struct Chat {
	/// Its pane.
	id:    u64,
	/// What it asks of the card, as its grid last laid it out.
	fit:   ContentFit,
	/// Height requested by the program controls floating over the conversation.
	float: Option<f32>,
}

/// The lone pane's chat ([`lone`]): a live surface owning it (omp's); `None`
/// for a terminal or a full-screen program.
fn chat(app: &Tern) -> Option<Chat> {
	let id = lone(app)?;
	let screen = app.session.pane(id)?.term.as_ref()?.screen();
	if screen.alt_screen() || screen.owning_anchor().is_none() {
		return None;
	}
	let fit = app.stage.grid(&app.ui, id)?.content_fit(&app.ui)?;
	Some(Chat { id, fit, float: app.stage.float_height(&app.ui, id) })
}

/// The pane Summon's card shows alone: its tab's only pane, or its zoomed
/// one.
fn lone(app: &Tern) -> Option<u64> {
	let tab = app.session.tab()?;
	if tab.zoomed {
		return Some(tab.focus);
	}
	match tab.root {
		Node::Leaf(id) => Some(id),
		Node::Split(_) => None,
	}
}

/// Whether window `app` is Summon's card around a lone pane, whose chat
/// grows the card ([`chat_height`]) and draws compact
/// ([`tern_surface::Env::compact`]).
pub fn compact(app: &Tern) -> bool {
	app.desktop.quick.is_some()
		&& app.session.settings.quick_style == QuickStyle::Summon
		&& lone(app).is_some()
}

/// How tall Summon's card must be (points) for a chat that asks `fit`: an
/// empty chat is its composer alone; a conversation shows its latest
/// exchange, under the earlier pill once prompts came before it, or the
/// whole transcript `unfolded`.
fn chat_height(fit: ContentFit, unfolded: bool) -> f32 {
	if fit.seated || unfolded || fit.marks == 0 {
		return fit.whole;
	}
	let room = if fit.marks > 1 { EARLIER_ROOM } else { LEAD };
	(fit.latest + room).min(fit.whole)
}

/// Folds Summon's chat back to its latest exchange at each new prompt,
/// scrolled to its end, and unfolds it once its user scrolls back
/// ([`Grid::follows`]); returns how many earlier prompts the pill names (0:
/// none hidden). A card its user sized never folds it: it shows as much of
/// the chat as it has room for.
fn fold(app: &mut Tern, chat: Option<Chat>) -> usize {
	let sized = kept_height(app).is_some();
	let Some(Chat { id, fit, float }) = chat.filter(|c| !c.fit.seated && !sized) else {
		let q = quick_mut(app);
		q.prompts = 0;
		q.unfolded = false;
		return 0;
	};
	let follows = app.stage.grid(&app.ui, id).is_none_or(Grid::follows);
	let q = quick_mut(app);
	let asked = fit.marks > q.prompts;
	q.prompts = fit.marks;
	if asked && q.unfolded {
		q.unfolded = false;
		let Tern { ui, session, stage, .. } = app;
		if let Some(handle) = stage.grid_handle(id)
			&& let Some(term) = session.pane_mut(id).and_then(|p| p.term.as_mut())
		{
			handle.with_term(ui, Some(term), |grid, ui, term| {
				if let Some(term) = term {
					grid.scroll_to_end(ui, term);
				}
			});
		}
	} else if !q.unfolded && !follows {
		q.unfolded = true;
	}
	let q = quick_mut(app);
	let shown = chat_height(fit, q.unfolded);
	if float.is_some() || q.unfolded || fit.marks < 2 || shown >= fit.whole - 0.5 {
		0
	} else {
		fit.marks - 1
	}
}

/// Shows the whole chat in Summon's card: its earlier prompts, as far as
/// the card goes (the earlier pill).
fn unfold(app: &mut Tern) {
	if let Some(q) = app.desktop.quick.as_mut() {
		q.unfolded = true;
		q.earlier = 0;
	}
	sync_classes(app);
	app.render();
}

/// Has the grid of the pane in `chat` show only the card's height of it, as
/// `(pane, height)`, and every other pane whole ([`Stage::show_top`]).
/// True when what a pane shows moved.
///
/// [`Stage::show_top`]: super::stage::Stage::show_top
fn show_top(app: &mut Tern, chat: Option<(u64, f32)>) -> bool {
	let Some(q) = app.desktop.quick.as_mut() else {
		return false;
	};
	let was = std::mem::replace(&mut q.topped, chat.map(|(id, _)| id));
	let mut moved = false;
	if let Some(was) = was.filter(|&w| chat.is_none_or(|(id, _)| id != w)) {
		moved |= app.stage.show_top(&mut app.ui, was, None);
	}
	if let Some((id, h)) = chat {
		moved |= app.stage.show_top(&mut app.ui, id, Some(h));
	}
	moved
}

/// How tall Summon's card must be (points, its foot aside) to show what its
/// tab's blocks show, and whether its foot shows: the height its user dragged
/// it to ([`kept_height`]), with its foot; else a lone pane's `chat` as
/// [`chat_height`] has it; down to each terminal's cursor row, as far below
/// as above its first row; the whole card for a full-screen program, a
/// program showing its surface beside other panes (or something over it), a
/// block that is no terminal (or whose cells are not measured yet), a
/// terminal scrolled back, and an overlay that needs the room. The foot shows
/// once anything sits above a terminal's prompt (its shell's prompt mark,
/// else the cursor's row); never for a chat, whose Keep as a tab and Clear
/// float at the card's corner (`quick.css`).
fn summon_content(app: &Tern, chat: Option<Chat>) -> (f32, bool) {
	if let Some(height) = kept_height(app) {
		let footed = chat.is_none();
		return ((height - if footed { FOOT } else { 0.0 }).max(MIN.h), footed);
	}
	let max = quick(app).panel;
	if crowded(app) {
		return (max, chat.is_none());
	}
	if let Some(Chat { fit, float, .. }) = chat {
		let content = chat_height(fit, quick(app).unfolded);
		return (content.max(float.unwrap_or_default()).clamp(MIN.h, max), false);
	}
	let Some(tab) = app.session.tab() else {
		return (max, true);
	};
	let ids = if tab.zoomed {
		vec![tab.focus]
	} else {
		tab.root.leaves()
	};
	let mut bottom = 0.0f32;
	let mut top = f32::MAX;
	let mut above = false;
	for id in ids {
		let cursor = app.session.pane(id).and_then(|pane| {
			let screen = pane.term.as_ref().or(pane.ended.as_ref())?.screen();
			(!screen.alt_screen() && screen.surfaces().live().is_none()).then_some(())?;
			let (row, _) = screen.cursor_cell()?;
			let prompt = (0..=row)
				.rev()
				.find(|&r| screen.prompt_mark(r) == Prompt::Start)
				.unwrap_or(row);
			Some((row, prompt))
		});
		let Some((row, prompt)) = cursor else {
			return (max, true);
		};
		let Some(grid) = app.stage.grid(&app.ui, id) else {
			return (max, true);
		};
		let (Some((n1, r1)), Some((n2, r2))) =
			(grid.cell_anchor(&app.ui, 0, 0, 1), grid.cell_anchor(&app.ui, row, 0, 1))
		else {
			return (max, true);
		};
		let (first, last) = (app.ui.map_box_rect(n1, r1).raw(), app.ui.map_box_rect(n2, r2).raw());
		top = top.min(first.y);
		bottom = bottom.max(last.bottom());
		above |= prompt > 0;
	}
	if bottom <= 0.0 {
		return (max, true);
	}
	let height = (bottom + top.max(0.0)).clamp(MIN.h, max);
	(height, above || height >= max)
}

/// Whether window `app` shows something over its terminals that needs the
/// whole card: the palette, a picker, a menu, Settings, Carly, the find
/// bar, Mission Control, the inbox, completions, a sheet or a card.
fn crowded(app: &Tern) -> bool {
	super::palette::is_open(app)
		|| super::picker::is_open(app)
		|| super::theme_picker::is_open(app)
		|| super::menus::is_open(app)
		|| super::prefs::is_open(app)
		|| super::carly::is_open(app)
		|| super::find::is_open(app)
		|| super::peek::is_open(app)
		|| super::inbox::is_open(app)
		|| super::attention::is_open(app)
		|| super::complete::is_open(app)
		|| super::crumbs::is_open(app)
		|| super::hud::is_open(app)
		|| super::lightbox::is_open(app)
		|| super::annotate::is_open(app)
		|| super::quicklook::is_open(app)
		|| super::path_preview::is_open(app)
		|| super::addstrip::is_open(app)
		|| super::files::is_open(app)
		|| super::account::is_shown(app)
		|| app.park.is_open()
}

/// Drop's frame on work area `area`: `size` (its user's, else most of the
/// area's width and under half its height) centered just below its top and
/// `offset` points lower, kept inside it.
fn drop_frame(area: Rect, offset: f32, size: Option<Size>) -> Rect {
	let room = area.size() - Size::new(2.0 * MARGIN, 2.0 * MARGIN + offset);
	let size = size.unwrap_or_else(|| {
		Size::new((area.w * DROP_WIDTH).min(DROP_MAX_WIDTH), area.h * DROP_HEIGHT)
	});
	let w = size.w.clamp(MIN.w.min(room.w), room.w.max(MIN.w));
	let h = size.h.clamp(MIN.h.min(room.h), room.h.max(MIN.h));
	Rect::new(area.x + (area.w - w) / 2.0, area.y + offset + MARGIN, w, h)
}

/// Summon's frame `height` points tall on work area `area`: centered,
/// `width` wide (its user's, else a share of the area's), its top a fifth of
/// the way down, higher only where a tall card would run past the area's
/// foot.
fn summon_frame(area: Rect, width: Option<f32>, height: f32) -> Rect {
	let (share, least, most) = SUMMON_WIDTH;
	let w = width
		.map_or_else(|| (area.w * share).clamp(least, most), |w| w.max(MIN.w))
		.min(area.w - 2.0 * MARGIN);
	let h = height.max(MIN.h);
	let y = (area.y + area.h * SUMMON_TOP)
		.min(area.bottom() - MARGIN - h)
		.max(area.y + MARGIN);
	Rect::new(area.x + (area.w - w) / 2.0, y, w, h)
}

/// Summon's tallest card on work area `area` (points, its foot aside): its
/// terminals' height.
fn summon_max(area: Rect) -> f32 {
	let below = area.bottom() - (area.y + area.h * SUMMON_TOP) - MARGIN - FOOT;
	(area.h * SUMMON_HEIGHT).min(below).max(MIN.h)
}

/// The work area of the display under `pointer`, else of the primary
/// display, else of the first; `None` without displays.
fn work_area(displays: &[Display], pointer: Option<Vec2>) -> Option<Rect> {
	let under = |p: Vec2| {
		displays.iter().find(|d| {
			let f = d.frame;
			p.x >= f.x && p.x < f.right() && p.y >= f.y && p.y < f.bottom()
		})
	};
	pointer
		.and_then(under)
		.or_else(|| displays.iter().find(|d| d.primary))
		.or_else(|| displays.first())
		.map(|d| d.work_area)
}

/// Whether the quick terminal unrolls and rolls up: on macOS, whose window
/// vibrancy follows the shape.
const ANIMATES: bool = cfg!(target_os = "macos");

/// Starts unrolling the card from its top edge (`down`), or rolling it back
/// up: the body's clip-path transition (`quick.css`).
fn unroll(app: &mut Tern, down: bool) {
	let html = app.ui.root();
	app.ui.add_class(html, "tn-quick-unroll");
	if down {
		app.ui.add_class(html, "tn-quick-rest");
		app.ui.add_class(html, "tn-quick-away");
		app.ui.after_layout(html, move |doc| {
			doc.remove_class(html, "tn-quick-rest");
			doc.remove_class(html, "tn-quick-away");
		});
	} else {
		app.ui.after_layout(html, move |doc| {
			doc.add_class(html, "tn-quick-away");
		});
	}
}

/// Whether the unroll or the roll up still runs.
fn unrolling(app: &Tern) -> bool {
	let body = app.ui.body();
	app.ui
		.node(body)
		.anim()
		.animates(stencil_ui::css::Property::ClipPath)
}

/// Whether a scheduled frame must also update the native window, whose
/// material clip follows CSS motion and whose height follows stage layout.
pub fn follows_frame(app: &Tern) -> bool {
	let Some(q) = app.desktop.quick.as_ref() else {
		return false;
	};
	#[cfg(target_os = "macos")]
	if q.hiding || q.clip.is_some() || unrolling(app) {
		// Includes the last frame that clears the clip or hides the window.
		return true;
	}
	q.shown
		&& !q.hiding
		&& app.session.settings.quick_style == QuickStyle::Summon
		// The frame after a drag of the edges keeps the size it left.
		&& (q.drag.is_some() || q.layout != app.ui.layout_revision(app.stage.root()))
}

/// Keeps the window's vibrancy in the card's shape while it unrolls or
/// rolls up, and drops the clip once it settled shown (the window's own
/// shape and shadow come back).
#[cfg(target_os = "macos")]
fn sync_clip(app: &mut Tern, host: &mut Host) {
	let running = unrolling(app);
	let (shown, hiding) = (quick(app).shown, quick(app).hiding);
	let clip = if shown && (running || hiding) {
		shape(app)
	} else {
		None
	};
	if !running && shown && !hiding {
		let html = app.ui.root();
		app.ui.remove_class(html, "tn-quick-unroll");
	}
	let q = quick_mut(app);
	if q.clip != clip {
		q.clip = clip;
		host.set_material_clip(clip);
	}
}

/// The body's clip as it stands: its rect (viewport points) and corner
/// radius; `None` without one.
#[cfg(target_os = "macos")]
fn shape(app: &Tern) -> Option<(Rect, f64)> {
	use stencil_ui::css::{BasicClipGeometry, Property as P, Value};

	let body = app.ui.body();
	let viewport = Rect::from_origin_size(stencil_math::Vec2::ZERO, app.ui.viewport);
	let style = &app.ui.node(body).style().computed;
	let Value::ClipPath(clip) = style.get(P::ClipPath) else {
		return None;
	};
	let BasicClipGeometry::Inset(rect, radii) = clip
		.shape
		.as_ref()?
		.resolve(viewport, style.length_context(0.0))
	else {
		return None;
	};
	let radius = radii[0].x.min(rect.w * 0.5).min(rect.h * 0.5);
	Some((rect, f64::from(radius)))
}

/// The quick terminal's state in window `app`, which is the quick terminal.
const fn quick(app: &Tern) -> &Quick {
	app.desktop
		.quick
		.as_ref()
		.expect("the quick terminal's window")
}

/// [`quick`], to change.
const fn quick_mut(app: &mut Tern) -> &mut Quick {
	app.desktop
		.quick
		.as_mut()
		.expect("the quick terminal's window")
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::ConfirmClose, view::files};

	/// A quick terminal showing as Drop, closing without asking, in a
	/// process whose other windows show the Files pane.
	fn shown() -> Tern {
		let mut settings = Settings {
			shell: String::from("/bin/sh"),
			confirm_close: ConfirmClose::Never,
			..Default::default()
		};
		settings.file_tree.open = true;
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		stage(&mut app, QuickStyle::Drop);
		app
	}

	/// Closing its session's last tab puts it away instead of showing the
	/// empty state, a fresh shell waiting for its next show, also while
	/// another session (a remote host's) keeps a tab.
	#[test]
	fn closing_the_last_tab_hides_it_with_a_fresh_shell() {
		for command in [Command::ClosePane, Command::CloseTab] {
			for other in [false, true] {
				let mut app = shown();
				if other {
					let space = app.session.space;
					app.session.new_space(Some(String::from("remote")));
					app.session.switch_space(space);
				}
				let case = format!("{}, other session: {other}", command.id());
				command.run(&mut app);
				assert!(app.session.tab().is_none(), "{case}: the empty state");
				refill(&mut app);
				assert!(app.session.tab().is_some(), "{case}: a fresh shell");
				assert_eq!(quick(&app).want, Some(false), "{case}: it hides");
			}
		}
	}

	/// Its Files pane starts hidden whatever the setting says, and showing it
	/// there leaves the setting alone.
	#[test]
	fn its_files_pane_is_its_own() {
		let mut app = shown();
		assert!(!files::is_open(&app));
		files::toggle(&mut app);
		assert!(files::is_open(&app));
		files::toggle(&mut app);
		assert!(!files::is_open(&app));
		assert!(app.session.settings.file_tree.open, "what other windows start with");
	}

	fn display(frame: Rect, work_area: Rect, primary: bool) -> Display {
		Display { frame, work_area, scale: 2.0, primary }
	}

	/// The card shows on the display under the pointer, else the primary.
	#[test]
	fn the_card_follows_the_pointer_to_its_display() {
		let left = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
		let main = Rect::new(0.0, 0.0, 1512.0, 982.0);
		let main_area = Rect::new(0.0, 37.0, 1512.0, 945.0);
		let displays = [display(main, main_area, true), display(left, left, false)];
		assert_eq!(work_area(&displays, Some(Vec2 { x: -10.0, y: 500.0 })), Some(left));
		assert_eq!(work_area(&displays, Some(Vec2 { x: 10.0, y: 500.0 })), Some(main_area));
		assert_eq!(work_area(&displays, None), Some(main_area), "the primary without a pointer");
		assert_eq!(
			work_area(&displays, Some(Vec2 { x: 5000.0, y: 0.0 })),
			Some(main_area),
			"the primary for a pointer off every display"
		);
	}

	/// Drop hangs below the menu bar and its offset, centered, at most
	/// 1200 pt wide by default; its user's size is kept, but never past the
	/// work area.
	#[test]
	fn drop_hangs_centered_below_the_menu_bar_within_the_work_area() {
		let area = Rect::new(0.0, 37.0, 2560.0, 1400.0);
		let frame = drop_frame(area, 0.0, None);
		assert_eq!(frame.w, DROP_MAX_WIDTH);
		assert_eq!(frame.x, (2560.0 - DROP_MAX_WIDTH) / 2.0);
		assert_eq!(frame.y, 37.0 + MARGIN);
		let small = Rect::new(0.0, 25.0, 1280.0, 775.0);
		assert_eq!(drop_frame(small, 0.0, None).w, 1024.0, "80 % on a narrower display");
		let huge = drop_frame(small, 0.0, Some(Size::new(5000.0, 5000.0)));
		assert_eq!((huge.w, huge.h), (1280.0 - 2.0 * MARGIN, 775.0 - 2.0 * MARGIN));
		let kept = drop_frame(area, 40.0, Some(Size::new(900.0, 300.0)));
		assert_eq!((kept.w, kept.h), (900.0, 300.0));
		assert_eq!(kept.y, 37.0 + 40.0 + MARGIN, "clear of a bar 40 pt tall");
		let huge = drop_frame(small, 40.0, Some(Size::new(5000.0, 5000.0)));
		assert_eq!(huge.bottom(), small.bottom() - MARGIN, "shorter by its offset");
	}

	/// Summon's card never runs past the work area's foot, its foot included.
	#[test]
	fn summon_stays_on_the_work_area() {
		let area = Rect::new(0.0, 25.0, 1280.0, 775.0);
		let tallest = summon_frame(area, None, summon_max(area) + FOOT);
		assert!(tallest.bottom() <= area.bottom() - MARGIN + 0.01);
		assert_eq!(tallest.y, 25.0 + 775.0 * SUMMON_TOP);
		assert_eq!(summon_frame(area, None, 0.0).h, MIN.h, "never shorter than a line's window");
		let dragged = summon_frame(area, Some(5000.0), 700.0);
		assert_eq!((dragged.w, dragged.h), (1280.0 - 2.0 * MARGIN, 700.0));
		assert_eq!(dragged.bottom(), area.bottom() - MARGIN, "a taller one starts higher");
	}

	/// A drag of Summon's bottom edge keeps its height for the next show,
	/// one of a side edge its width alone, and one down to a line has it
	/// size itself again.
	#[test]
	fn summon_keeps_the_size_its_edges_are_dragged_to() {
		let mut app = shown();
		stage(&mut app, QuickStyle::Summon);
		let area = Rect::new(0.0, 0.0, 1280.0, 800.0);
		quick_mut(&mut app).area = Some(area);
		let from = Size::new(640.0, 40.0);

		drag_to(&mut app, from, Size::new(900.0, 40.4));
		end_drag(&mut app);
		assert_eq!(kept_height(&app), None, "a side edge leaves the height to the content");
		assert_eq!(summon_card(&app, area).w, 900.0);

		drag_to(&mut app, from, Size::new(640.0, 60.0));
		assert_eq!(kept_height(&app), Some(60.0), "the card follows the drag");
		drag_to(&mut app, from, Size::new(640.0, 300.4));
		end_drag(&mut app);
		assert_eq!(app.session.settings.quick_summon_height, Some(300));
		assert_eq!(summon_card(&app, area).size(), Size::new(900.0, 300.0));
		assert_eq!(summon_content(&app, None), (300.0 - FOOT, true));

		let small = Rect::new(0.0, 0.0, 800.0, 250.0);
		quick_mut(&mut app).area = Some(small);
		assert_eq!(summon_card(&app, small).h, 250.0 - 2.0 * MARGIN, "never past a display");
		assert_eq!(app.session.settings.quick_summon_height, Some(300), "kept for a taller one");

		drag_to(&mut app, Size::new(640.0, 300.0), Size::new(640.0, 50.0));
		end_drag(&mut app);
		assert_eq!(kept_height(&app), None, "it sizes itself again");
	}
}

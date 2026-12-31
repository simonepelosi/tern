//! A terminal's program on the phone shell ([`super::phone`]).
//!
//! It covers while it runs, when it ends, when its pane crashes. Every part
//! shows on the phone only; the desktop keeps its pane menu, its exit card and
//! its crashed page.
//!
//! - [`confirm`]: the iOS action sheet a destructive action asks with: a card
//!   naming the action and its exact scope over a hairline and the red action,
//!   Cancel in a card of its own below, over a scrim (`role=alertdialog`, focus
//!   kept inside). It rises (smooth) and leaves as a half-time fade; Esc, the
//!   scrim and Cancel cancel; confirming plays a warning haptic.
//!   [`confirm_clear`] is Clear's
//!   ([`Command::Clear`](super::commands::Command::Clear) on the phone): the
//!   lines and command blocks it removes, from which shell, in which directory.
//! - The Stop pill: while a program runs in the focused shell (`OSC 133;C`) a
//!   glass `■ Stop` floats at the pane's foot, on the right. A tap sends ^C as
//!   the key row's ctrl would; a hold grows the signal menu out of it
//!   (Interrupt, Suspend, Quit, then a red Kill naming the foreground process
//!   and its pid, which confirms first and SIGKILLs its process group). The
//!   pane wears `ta-running` meanwhile, which moves the terminal's back-to-live
//!   capsule (`.tv-back`) to the left.
//! - The exited bar ([`super::stage`]'s card on the phone): the scrollback
//!   stays at full contrast, ended by a dim exit line, and a bar in the thumb's
//!   reach offers Restart shell ([`restart`]) and Close block
//!   ([`close_undoable`]: parked behind an Undo toast until it runs out). A
//!   remote shell whose host dropped offers Reconnect instead.
//! - The crash bar: a crashed pane's page keeps its game; Report (copies the
//!   details), Close and Reload sit in a bar at its foot.
//!
//! Its look is `styles/term-run.css`.

use stencil_i18n::tr;
use stencil_icons::IconHandle;
use stencil_kit::ToastLevel;
use stencil_ui::{Document, Key, NodeId, PointerButton, Tag, TimerId, ui};
use tern_icons::Icon;

use super::{
	Tern,
	guard::{self, Target},
	phone,
	reactive::{self, Change, Phase, Reaction},
	touch::{self, Haptic},
};
use crate::session::Pane;

/// How long a press on Stop holds before the signal menu grows (ms).
const HOLD_MS: f64 = 500.0;
/// How long the Stop pill takes to fade once the prompt is back (ms,
/// `term-run.css`).
const FADE_MS: f64 = 200.0;
/// How long the confirm sheet takes to leave (ms, `term-run.css`): half its
/// rise.
const LEAVE_MS: f64 = 250.0;
/// How long a closed block waits, parked, for its Undo (ms).
const UNDO_MS: f64 = 5000.0;
/// How long Report says it copied (ms).
const COPIED_MS: f64 = 1500.0;
/// How long after Reload the crashed page is checked again (ms): the fresh
/// mount runs in the next frame's tick.
const RELOAD_CHECK_MS: f64 = 200.0;

/// The phone's running, exited and crashed parts (a field of [`Tern`]).
#[derive(Default)]
pub struct TermRun {
	/// The Stop pill, while a program runs in the focused shell.
	stop:    Option<Stop>,
	/// The confirm sheet, while it shows.
	sheet:   Option<Sheet>,
	/// The crashed pane's bar, while the focused pane shows a crashed page.
	crash:   Option<CrashBar>,
	/// Blocks Close block parked, waiting for their Undo.
	closing: Vec<u64>,
}

/// The Stop pill in pane `pane`.
struct Stop {
	/// The pane it floats in.
	pane:  u64,
	/// `.ta-stop`, holding the menu over the pill.
	root:  NodeId,
	/// `.ta-stop-pill`.
	pill:  NodeId,
	/// `.ta-sig` and its scrim while the signal menu shows.
	menu:  Option<(NodeId, NodeId)>,
	/// The pending hold.
	timer: Option<TimerId>,
	/// The press held into the menu: its lift sends nothing.
	held:  bool,
	/// The command it stops (its generation): a Kill dismisses the pill
	/// until the next command.
	gone:  Option<u64>,
}

/// The confirm sheet.
struct Sheet {
	/// `.ta-cf`.
	root: NodeId,
	/// What had focus before it: it gets it back.
	prev: Option<NodeId>,
	/// What confirming runs.
	then: Option<Confirmed>,
}

/// What a confirm sheet runs once its action is confirmed.
type Confirmed = Box<dyn FnOnce(&mut Tern)>;

/// A crashed pane's bar.
struct CrashBar {
	/// The pane.
	pane: u64,
	/// `.ta-crash`.
	root: NodeId,
}

/// The pending reset of the crash bar's copy feedback.
struct Copied(TimerId);

/// The process in front of a pane's terminal: what Kill signals.
#[derive(Clone, Debug)]
struct Front {
	/// Its process group.
	group: u32,
	/// The group's leader (a fixed pid while the clock is pinned).
	pid:   u32,
	/// The leader's name (`cargo`).
	name:  String,
}

// ---------------------------------------------------------------- confirm

/// What a destructive action asks before it runs ([`confirm`]).
pub struct Confirm {
	/// The question (`Clear screen and scrollback?`).
	pub title:      String,
	/// The scope in a sentence: prose, with machine strings (counts, paths,
	/// pids) in the terminal's face.
	pub message:    Vec<Words>,
	/// The red action (`Clear 2,048 lines`).
	pub action:     String,
	/// What confirming runs.
	pub on_confirm: Box<dyn FnOnce(&mut Tern)>,
}

/// A run of a [`Confirm`]'s message.
pub enum Words {
	/// Prose, in the chrome's face.
	Prose(String),
	/// A machine string, set apart from the prose in tone.
	Machine(String),
}

impl Confirm {
	/// Asks `title`, confirming with the red `action`, which runs `then`.
	pub fn new(
		title: impl Into<String>,
		action: impl Into<String>,
		then: impl FnOnce(&mut Tern) + 'static,
	) -> Self {
		Self {
			title:      title.into(),
			message:    Vec::new(),
			action:     action.into(),
			on_confirm: Box::new(then),
		}
	}

	/// Goes on with the message's prose.
	#[must_use]
	pub fn prose(mut self, text: impl Into<String>) -> Self {
		self.message.push(Words::Prose(text.into()));
		self
	}

	/// Goes on with a machine string of the message.
	#[must_use]
	pub fn machine(mut self, text: impl Into<String>) -> Self {
		self.message.push(Words::Machine(text.into()));
		self
	}
}

/// Asks `c` in an action sheet at the window's foot (one at a time: a new
/// one replaces any up). Its action plays a warning haptic and runs
/// `on_confirm`; Cancel, the scrim and Esc leave everything as it was.
pub fn confirm(app: &mut Tern, c: Confirm) {
	drop_sheet(app);
	let Confirm { title, message, action, on_confirm } = c;
	let prev = app.ui.focused();
	let ui = &mut app.ui;
	let body = ui.body();
	let mut msg = NodeId::default();
	let mut cancel = NodeId::default();
	let root = ui.create(Tag::Div);
	ui.append(body, root);
	// Confirm floats outside the stage, on its own host.
	ui.attach_component_sheets(root, "tn-term-confirm", &[TERM_RUN]);
	ui!(patch ui, root =>
		<div class="ta-cf" role="alertdialog" aria-modal="true" aria-label={title.clone()}
			on:keydown={|doc, ev| {
				if !doc.has_class(ev.current, "out") && ev.key == Some(Key::Escape) {
					ev.prevent();
					ev.stop();
					crate::view::defer(doc, |app| answer(app, false));
				}
			}}>
			<div class="ta-cf-scrim" aria-hidden="true"
				on:click={|doc, _| crate::view::defer(doc, |app| answer(app, false))}/>
			<div class="ta-cf-sheet">
				<div class="ta-cf-card">
					<div class="ta-cf-head">
						<div class="ta-cf-t">{title.as_str()}</div>
						<div ref={&mut msg} class="ta-cf-m"/>
					</div>
					<button class="ta-cf-act tp-press"
						on:click={|doc, _| crate::view::defer(doc, |app| answer(app, true))}>{action.as_str()}</button>
				</div>
				<button ref={&mut cancel} class="ta-cf-cancel tp-press"
					on:click={|doc, _| crate::view::defer(doc, |app| answer(app, false))}>{tr!("stage.term_run.cancel")}</button>
			</div>
		</div>
	);
	// Tab stays inside the sheet.
	ui.set_focus_boundary(root, true);
	for words in message {
		match words {
			Words::Prose(text) => {
				ui.append_text(msg, &text);
			},
			Words::Machine(text) => {
				let span = ui.create(Tag::Span);
				ui.append(msg, span);
				ui!(patch ui, span => <span class="ta-cf-mono">{text.as_str()}</span>);
			},
		}
	}
	// The safe answer has the keys.
	ui.focus(cancel);
	app.phone_ui.term_run.sheet = Some(Sheet { root, prev, then: Some(on_confirm) });
}

/// Whether the confirm sheet or the signal menu shows: each keeps the keys
/// until it goes, which the panes must not take back
/// ([`super::stage::focus_grid`]).
pub fn holds_keys(app: &Tern) -> bool {
	app.phone_ui.term_run.sheet.is_some()
		|| app
			.phone_ui
			.term_run
			.stop
			.as_ref()
			.is_some_and(|stop| stop.menu.is_some())
}

#[derive(Clone, Copy)]
enum TermRunAction {
	CheckFaded(NodeId),
	HoldMenu,
	ExpireUndo(u64),
	CheckReload(u64),
}

fn ensure_stop_actions(ui: &mut Document, root: NodeId) {
	struct StopWired;
	if ui.state::<StopWired>(root).is_some() {
		return;
	}
	ui.set_state(root, StopWired);
	ui.on_action(root, |doc, act: &TermRunAction| {
		match *act {
			TermRunAction::CheckFaded(node) => {
				crate::view::defer(doc, move |app| {
					let faded = app
						.phone_ui
						.term_run
						.stop
						.as_ref()
						.is_some_and(|s| s.root == node && !app.ui.has_class(node, "on"));
					if faded {
						unmount_stop(app);
					}
				});
			},
			TermRunAction::HoldMenu => {
				crate::view::defer(doc, |app| {
					let Some(stop) = &mut app.phone_ui.term_run.stop else {
						return;
					};
					stop.timer = None;
					stop.held = true;
					open_menu(app);
				});
			},
			_ => return false,
		}
		true
	});
}

fn ensure_body_actions(ui: &mut Document) -> NodeId {
	struct TermRunBodyWired;
	let body = ui.body();
	if ui.state::<TermRunBodyWired>(body).is_none() {
		ui.set_state(body, TermRunBodyWired);
		ui.on_action(body, |doc, act: &TermRunAction| {
			match *act {
				TermRunAction::ExpireUndo(id) => {
					crate::view::defer(doc, move |app| {
						if take_closing(app, id) && app.session.parked(id) {
							tracing::debug!(id, "closed block's undo ran out");
							app.session.close_pane(id);
							app.render();
						}
					});
				},
				TermRunAction::CheckReload(id) => {
					crate::view::defer(doc, move |app| {
						let again = app.stage.crash_page(id).is_some();
						touch::haptic(
							app,
							if again {
								Haptic::Error
							} else {
								Haptic::Success
							},
						);
						app.render();
					});
				},
				_ => return false,
			}
			true
		});
	}
	body
}

/// The sheet's answer: `yes` runs its action.
fn answer(app: &mut Tern, yes: bool) {
	let Some(mut sheet) = app.phone_ui.term_run.sheet.take() else {
		return;
	};
	let root = sheet.root;
	app.ui.add_class(root, "out");
	app.ui.after_for(root, LEAVE_MS, move |doc| {
		doc.remove(root);
	});
	if let Some(prev) = sheet.prev.filter(|&p| app.ui.contains(p)) {
		app.ui.focus(prev);
	}
	if yes && let Some(then) = sheet.then.take() {
		touch::haptic(app, Haptic::Warning);
		then(app);
	}
	app.render();
}

/// Removes the sheet at once, unanswered.
fn drop_sheet(app: &mut Tern) {
	if let Some(sheet) = app.phone_ui.term_run.sheet.take()
		&& app.ui.contains(sheet.root)
	{
		app.ui.remove(sheet.root);
	}
}

// ------------------------------------------------------------------ clear

/// Asks before clearing pane `id`'s screen and scrollback (Clear on the
/// phone): how many lines and command blocks go, from which shell, in which
/// directory. Nothing for a pane whose program ended.
pub fn confirm_clear(app: &mut Tern, id: u64) {
	let Some(pane) = app.session.pane(id) else {
		return;
	};
	let Some(term) = pane.term.as_ref() else {
		return;
	};
	let screen = term.screen();
	let shown = screen
		.cursor_cell()
		.map_or_else(|| usize::from(screen.rows()), |(row, _)| usize::from(row) + 1);
	let lines = screen.history_len() + shown;
	// The prompt waiting for a command is no command block yet.
	let blocks = screen
		.prompt_starts()
		.saturating_sub(usize::from(screen.at_shell_prompt()));
	let shell = shell_name(pane);
	let dir = squeeze(&app.session.place(pane).path);
	let mut c = Confirm::new(
		tr!("stage.term_run.clear_question"),
		tr!("stage.term_run.clear_line_count", count = lines, lines = grouped(lines)),
		move |app: &mut Tern| {
			app.session.clear(id);
		},
	)
	.prose(tr!("stage.term_run.removes"))
	.machine(grouped(lines))
	.prose(tr!("stage.term_run.line_suffix", count = lines));
	if blocks > 0 {
		c = c.prose(tr!("stage.term_run.removed_blocks", count = blocks, blocks = grouped(blocks)));
	}
	c = c
		.prose(tr!("stage.term_run.removed_from", shell = &shell))
		.machine(dir)
		.prose(tr!("stage.term_run.running_programs_keep_running"));
	confirm(app, c);
}

/// `n` with thousands grouped (`2,048`).
fn grouped(n: usize) -> String {
	let digits = n.to_string();
	let mut out = String::with_capacity(digits.len() + digits.len() / 3);
	for (i, c) in digits.chars().enumerate() {
		if i > 0 && (digits.len() - i) % 3 == 0 {
			out.push(',');
		}
		out.push(c);
	}
	out
}

/// A `~`-abbreviated path with its middle folded (`~/…/termview`) once
/// more than two names follow its root.
fn squeeze(path: &str) -> String {
	let (head, rest) = path.split_once('/').unwrap_or((path, ""));
	let names: Vec<&str> = rest.split('/').filter(|n| !n.is_empty()).collect();
	match names.as_slice() {
		[_, _, .., last] => format!("{head}/…/{last}"),
		_ => path.to_owned(),
	}
}

/// The shell (or block program) pane `pane` runs: `zsh`, also while a
/// command runs in it.
fn shell_name(pane: &Pane) -> String {
	let program = pane
		.agent
		.command
		.as_deref()
		.and_then(|c| c.split_whitespace().next())
		.unwrap_or_else(|| pane.shell());
	program.rsplit('/').next().unwrap_or(program).to_owned()
}

/// The phone's term-run stylesheet (its own file, `term-run.css`).
pub(in crate::view) const TERM_RUN: stencil_ui::Sheet =
	stencil_ui::sheet!("../../styles/term-run.css");

/// The installer the shell calls once, after the mounts and before the
/// first frame: the phone's running, exited and crashed parts.
pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<TermRunView>(&mut app.ui, app.stage.root(), ());
}

/// The Stop pill, signal menu, crash and exit bars reside in the stage.
struct TermRunView;

impl Reaction for TermRunView {
	type Props = ();

	const PHASE: Phase = Phase::Details;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> =
		Some((super::stage::STAGE_HOST, &TERM_RUN));

	fn react(app: &mut Tern, _owner: NodeId, _props: &(), _change: Change) {
		sync(app);
	}
}

// ------------------------------------------------------------------- sync
/// Each frame, after its draws (`fit`): a page crashes while it draws and no
/// render follows, so the crash bar catches up here; whether it came or went
/// (the frame then needs another).
pub fn follow_crash(app: &mut Tern) -> bool {
	if !phone::on(app) {
		return false;
	}
	let crashed = app
		.session
		.focus_id()
		.filter(|&id| app.stage.crash_page(id).is_some());
	let before = app.phone_ui.term_run.crash.as_ref().map(|c| c.root);
	sync_crash(app, crashed);
	app.phone_ui.term_run.crash.as_ref().map(|c| c.root) != before
}

/// Syncs the phone's parts with the focused pane: the Stop pill while its
/// shell runs a program, the crash bar while it shows a crashed page.
/// Everything leaves off the phone.
pub fn sync(app: &mut Tern) {
	let phone = phone::on(app);
	let focus = app.session.focus_id().filter(|_| phone);
	let busy = focus.filter(|&id| running(app, id));
	sync_stop(app, busy);
	let crashed = focus.filter(|&id| app.stage.crash_page(id).is_some());
	sync_crash(app, crashed);
	if !phone {
		drop_sheet(app);
	}
}

/// Whether pane `id`'s shell runs a command now (`OSC 133;C`), in plain
/// terminal output: not an agent, a surface program or tmux, which have
/// their own stops.
fn running(app: &Tern, id: u64) -> bool {
	app.session.pane(id).is_some_and(|p| {
		p.body.is_program()
			&& p.plugin.is_none()
			&& p.term.is_some()
			&& p.exited.is_none()
			&& p.commands.running.is_some()
			&& !p.surfaced
			&& p.tmux.is_none()
			&& !p.is_agent()
	})
}

// ------------------------------------------------------------------- stop

/// Shows the Stop pill in pane `running` (none: it fades out).
fn sync_stop(app: &mut Tern, running: Option<u64>) {
	let moved = app
		.phone_ui
		.term_run
		.stop
		.as_ref()
		.is_some_and(|stop| running.is_some_and(|id| id != stop.pane));
	if moved {
		unmount_stop(app);
	}
	let Some(id) = running else {
		hide_stop(app);
		return;
	};
	if app.phone_ui.term_run.stop.is_none() && !mount_stop(app, id) {
		return;
	}
	let now = app.session.pane(id).map(|p| p.commands.generation);
	let Some(stop) = &mut app.phone_ui.term_run.stop else {
		return;
	};
	// A Kill dismissed it for that command; the next one brings it back.
	if stop.gone.is_some() && stop.gone != now {
		stop.gone = None;
	}
	let shows = stop.gone.is_none();
	let (root, pane) = (stop.root, app.stage.pane_root(id));
	app.ui.toggle_class(root, "on", shows);
	if let Some(pane) = pane {
		app.ui.toggle_class(pane, "ta-running", shows);
	}
	if !shows {
		close_menu(app);
	}
}

/// Mounts the Stop pill into pane `id`; false when it isn't mounted.
fn mount_stop(app: &mut Tern, id: u64) -> bool {
	let Some(pane) = app.stage.pane_root(id) else {
		return false;
	};
	let ui = &mut app.ui;
	let mut pill = NodeId::default();
	let root = ui.create(Tag::Div);
	ui.append(pane, root);
	ui!(patch ui, root =>
		<div class="ta-stop">
			<button ref={&mut pill} class="ta-stop-pill tp-press tp-btn" aria-haspopup="menu"
				aria-label={tr!("stage.term_run.stop_sends_control_c_hold_for_signals")}
				on:pointerdown={|doc, ev| {
					if ev.button == PointerButton::Primary {
						ev.prevent();
						crate::view::defer(doc, press);
					}
				}}
				on:pointerup={|doc, _| crate::view::defer(doc, lift)}
				on:pointercancel={|doc, _| crate::view::defer(doc, lift)}
				on:click={|doc, _| crate::view::defer(doc, tap)}>
				<span class="ta-stop-sq" aria-hidden="true"/>{tr!("stage.term_run.stop")}
			</button>
		</div>
	);
	app.phone_ui.term_run.stop =
		Some(Stop { pane: id, root, pill, menu: None, timer: None, held: false, gone: None });
	true
}

/// Fades the pill out with the prompt's return; its pane drops
/// `ta-running`.
fn hide_stop(app: &mut Tern) {
	let Some(stop) = &app.phone_ui.term_run.stop else {
		return;
	};
	let (root, id) = (stop.root, stop.pane);
	if !app.ui.has_class(root, "on") {
		return;
	}
	close_menu(app);
	app.ui.remove_class(root, "on");
	if let Some(pane) = app.stage.pane_root(id) {
		app.ui.remove_class(pane, "ta-running");
	}
	// Gone for good once faded, unless it came back meanwhile.
	ensure_stop_actions(&mut app.ui, root);
	app.ui.after_for(root, FADE_MS, move |doc| {
		doc.emit(root, TermRunAction::CheckFaded(root));
	});
}

/// Removes the pill (and its menu) at once.
fn unmount_stop(app: &mut Tern) {
	close_menu(app);
	let Some(stop) = app.phone_ui.term_run.stop.take() else {
		return;
	};
	if let Some(timer) = stop.timer {
		app.ui.cancel_timer_for(stop.root, timer);
	}
	if app.ui.contains(stop.root) {
		app.ui.remove(stop.root);
	}
	if let Some(pane) = app.stage.pane_root(stop.pane) {
		app.ui.remove_class(pane, "ta-running");
	}
}

/// A press on Stop: held [`HOLD_MS`], it grows the signal menu (a medium
/// impact). The press is the pill's: no context menu, no pan.
fn press(app: &mut Tern) {
	let Some((root, prev_timer)) = app.phone_ui.term_run.stop.as_mut().map(|stop| {
		stop.held = false;
		(stop.root, stop.timer.take())
	}) else {
		return;
	};
	if let Some(timer) = prev_timer {
		app.ui.cancel_timer_for(root, timer);
	}
	ensure_stop_actions(&mut app.ui, root);
	let timer = app.ui.after_for(root, HOLD_MS, move |doc| {
		doc.emit(root, TermRunAction::HoldMenu);
	});
	if let Some(stop) = &mut app.phone_ui.term_run.stop {
		stop.timer = Some(timer);
	}
}

/// The finger left Stop before the hold: no menu.
fn lift(app: &mut Tern) {
	if let Some((root, timer)) = app
		.phone_ui
		.term_run
		.stop
		.as_mut()
		.and_then(|s| s.timer.take().map(|t| (s.root, t)))
	{
		app.ui.cancel_timer_for(root, timer);
	}
}

/// A tap on Stop sends ^C (a light impact); the lift of a hold sends
/// nothing.
fn tap(app: &mut Tern) {
	let Some(stop) = &mut app.phone_ui.term_run.stop else {
		return;
	};
	if std::mem::take(&mut stop.held) {
		return;
	}
	let id = stop.pane;
	if stop.menu.is_some() {
		close_menu(app);
		return;
	}
	send(app, id, Signal::Interrupt);
}

/// What the signal menu sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
	/// ^C.
	Interrupt,
	/// ^Z.
	Suspend,
	/// ^\.
	Quit,
}

impl Signal {
	/// The control byte the terminal's line discipline turns into it.
	const fn byte(self) -> u8 {
		match self {
			Self::Interrupt => 0x03,
			Self::Suspend => 0x1a,
			Self::Quit => 0x1c,
		}
	}
}

/// Writes `signal`'s control byte to pane `id`'s program, as the key row's
/// ctrl chord would (a light impact).
fn send(app: &mut Tern, id: u64, signal: Signal) {
	tracing::debug!(id, ?signal, "phone stop sends a control key");
	if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) {
		term.write(&[signal.byte()]);
	}
	touch::haptic(app, Haptic::Light);
	app.render();
}

/// Grows the signal menu out of the pill (a medium impact): Interrupt,
/// Suspend, Quit and, where this machine can signal the foreground process,
/// Kill naming it.
fn open_menu(app: &mut Tern) {
	let Some(stop) = &app.phone_ui.term_run.stop else {
		return;
	};
	if stop.menu.is_some() {
		return;
	}
	let (id, root) = (stop.pane, stop.root);
	let Some(pane) = app.stage.pane_root(id) else {
		return;
	};
	let front = front(app, id);
	let ui = &mut app.ui;
	let scrim = ui.create(Tag::Div);
	ui.append(pane, scrim);
	ui!(patch ui, scrim =>
		<div class="ta-sig-scrim" aria-hidden="true"
			on:pointerdown={|doc, ev| {
				ev.prevent();
				ev.stop();
				crate::view::defer(doc, close_menu);
			}}/>
	);
	// Under the pill and its menu at the same z-index: before them, or it
	// takes their presses.
	ui.insert_before(pane, scrim, Some(root));
	let menu = ui.create(Tag::Div);
	ui.append(root, menu);
	ui!(patch ui, menu =>
		<div class="ta-sig" role="menu" aria-label={tr!("stage.term_run.signals")}
			on:keydown={|doc, ev| {
				if ev.key == Some(Key::Escape) {
					ev.prevent();
					ev.stop();
					crate::view::defer(doc, menu_escape);
				}
			}}/>
	);
	let pill = ui.children(root).first().copied();
	ui.insert_before(root, menu, pill);
	for (label, keys, signal) in [
		(tr!("stage.term_run.interrupt"), "^C", Signal::Interrupt),
		(tr!("stage.term_run.suspend"), "^Z", Signal::Suspend),
		(tr!("stage.term_run.quit"), "^\\", Signal::Quit),
	] {
		let row = ui.create(Tag::Button);
		ui.append(menu, row);
		ui!(patch ui, row =>
			<button class="ta-sig-row tp-press" role="menuitem"
				on:click={move |doc, _| crate::view::defer(doc, move |app| { close_menu(app); send(app, id, signal); })}>
				<span class="ta-sig-l">{label}</span>
				<span class="ta-sig-k">{keys}</span>
			</button>
		);
		let icon = match signal {
			Signal::Interrupt => Icon::Stop,
			Signal::Suspend => Icon::Pause,
			Signal::Quit => Icon::LogOut,
		};
		IconHandle::mount(icon, ui, row);
	}
	if let Some(front) = front {
		let label = tr!("stage.term_run.kill", front_name = front.name.as_str());
		let pid = tr!("stage.term_run.pid", front_pid = front.pid);
		let sep = ui.create(Tag::Div);
		ui.append(menu, sep);
		ui!(patch ui, sep => <div class="ta-sig-sep" role="separator"/>);
		let row = ui.create(Tag::Button);
		ui.append(menu, row);
		ui!(patch ui, row =>
			<button class="ta-sig-row bad tp-press" role="menuitem"
				on:click={move |doc, _| {
					let front = front.clone();
					crate::view::defer(doc, move |app| { close_menu(app); ask_kill(app, id, front); });
				}}>
				<span class="ta-sig-l">{label.as_str()}</span>
				<span class="ta-sig-k">{pid.as_str()}</span>
			</button>
		);
		IconHandle::mount(Icon::Bolt, ui, row);
	}
	if let Some(first) = ui.children(menu).first().copied() {
		ui.focus(first);
	}
	ui.add_class(root, "menu");
	if let Some(stop) = &mut app.phone_ui.term_run.stop {
		stop.menu = Some((menu, scrim));
	}
	touch::haptic(app, Haptic::Medium);
}

/// Esc in the signal menu folds it back into the pill.
fn menu_escape(app: &mut Tern) {
	let pill = app.phone_ui.term_run.stop.as_ref().map(|s| s.pill);
	close_menu(app);
	if let Some(pill) = pill {
		app.ui.focus(pill);
	}
}

/// Folds the signal menu away.
fn close_menu(app: &mut Tern) {
	let Some(stop) = &mut app.phone_ui.term_run.stop else {
		return;
	};
	let Some((menu, scrim)) = stop.menu.take() else {
		return;
	};
	let root = stop.root;
	for node in [menu, scrim] {
		if app.ui.contains(node) {
			app.ui.remove(node);
		}
	}
	app.ui.remove_class(root, "menu");
}

/// Asks before killing `front` in pane `id`; confirmed, its process group
/// gets SIGKILL and the pill leaves until the next command.
fn ask_kill(app: &mut Tern, id: u64, front: Front) {
	let Front { group, pid, name } = front;
	let c = Confirm::new(
		tr!("stage.term_run.kill_2", name = AsRef::<str>::as_ref(&name),),
		tr!("stage.term_run.kill_3", name = AsRef::<str>::as_ref(&name),),
		move |app: &mut Tern| {
			kill(app, id, group);
		},
	)
	.prose(tr!("stage.term_run.ends"))
	.machine(name)
	.prose(tr!("stage.term_run.pid_2"))
	.machine(pid.to_string())
	.prose(tr!("stage.term_run.and_everything_it_started_at_once_it"));
	confirm(app, c);
}

/// Sends SIGKILL to process group `group` in front of pane `id`.
fn kill(app: &mut Tern, id: u64, group: u32) {
	tracing::debug!(id, group, "phone stop kills the foreground process group");
	if let Err(error) = signal_kill(group) {
		tracing::warn!(id, group, %error, "cannot kill the foreground process group");
		touch::haptic(app, Haptic::Error);
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.term_run.couldn_t_kill_the_program"),
			&error.to_string(),
		);
		return;
	}
	let now = app.session.pane(id).map(|p| p.commands.generation);
	if let Some(stop) = app.phone_ui.term_run.stop.as_mut().filter(|s| s.pane == id) {
		stop.gone = now;
	}
	app.render();
}

/// SIGKILL to process group `group` on this machine.
#[cfg(all(unix, hosts))]
fn signal_kill(group: u32) -> std::io::Result<()> {
	stencil_os::process::signal_group(group, stencil_os::process::Signal::Kill)
}

/// This platform signals no process group.
#[cfg(not(all(unix, hosts)))]
fn signal_kill(_group: u32) -> std::io::Result<()> {
	Err(std::io::ErrorKind::Unsupported.into())
}

/// The process in front of pane `id`'s terminal, where this machine can
/// signal it: a pane of this machine's daemon (or an in-process terminal).
/// `None` for a remote pane: Kill stays hidden.
#[cfg(all(unix, hosts))]
fn front(app: &Tern, id: u64) -> Option<Front> {
	use crate::session::hosts;
	if !hosts::on_this_machine(hosts::host_of(id)) {
		return None;
	}
	if let Some(info) = app
		.session
		.screen_client(hosts::LOCAL)
		.and_then(|c| c.process(hosts::native(id)).ok())
	{
		let leader = info.foreground?;
		return Some(Front { group: info.group?, pid: shown_pid(leader.pid), name: leader.name });
	}
	let pane = app.session.pane(id)?;
	let group = u32::try_from(pane.term.as_ref()?.foreground_pgid()?).ok()?;
	Some(Front { group, pid: shown_pid(group), name: pane.program_name() })
}

/// The pid Kill names for process `pid`: a fixed one while the harness pins
/// the clock (headless runs), so shots match whatever pid the system gave
/// it. Kill still signals the real process group.
#[cfg(all(unix, hosts))]
fn shown_pid(pid: u32) -> u32 {
	/// What a headless run shows: any pid that looks like one.
	const PINNED: u32 = 41_207;
	if stencil_time::clock::pinned().is_some() {
		PINNED
	} else {
		pid
	}
}

/// No process here can be signaled: Kill stays hidden.
#[cfg(not(all(unix, hosts)))]
const fn front(_app: &Tern, _id: u64) -> Option<Front> {
	None
}

// ----------------------------------------------------------------- exited

/// Restarts pane `id`'s ended program (Restart shell, Retry, Reconnect in
/// the exited bar): a success haptic.
pub fn restart(app: &mut Tern, id: u64) {
	app.session.retry(id);
	touch::haptic(app, Haptic::Success);
	app.render();
}

/// Closes block `id` undoably (Close block in the exited bar).
///
/// It leaves its tab parked (a light impact) behind a `Closed zsh · Undo`
/// toast; Undo deals it back (a success haptic), else it closes for good after
/// [`UNDO_MS`]. A locked session refuses, as closing does.
pub fn close_undoable(app: &mut Tern, id: u64) {
	let s = &app.session;
	let Some(pane) = s.pane(id) else {
		return;
	};
	let locked = s.pane_space(id).is_some_and(|space| s.is_locked(space));
	let name = shell_name(pane);
	if locked || !app.session.park_pane(id) {
		guard::close(app, Target::Pane(id));
		return;
	}
	tracing::debug!(id, "phone closes a block undoably");
	app.phone_ui.term_run.closing.push(id);
	touch::haptic(app, Haptic::Light);
	app.render();
	super::phone_sheet::undo_toast(
		app,
		&tr!("stage.term_run.closed", name = AsRef::<str>::as_ref(&name),),
		move |app: &mut Tern| {
			reopen(app, id);
		},
	);
	let body = ensure_body_actions(&mut app.ui);
	app.ui.after_for(body, UNDO_MS, move |doc| {
		doc.emit(body, TermRunAction::ExpireUndo(id));
	});
}

/// Undo of Close block: block `id` comes back from the deck, focused.
fn reopen(app: &mut Tern, id: u64) {
	if take_closing(app, id) && app.session.deal(id) {
		touch::haptic(app, Haptic::Success);
		app.render();
	}
}

/// Takes block `id` off the closing list; false when it wasn't on it.
fn take_closing(app: &mut Tern, id: u64) -> bool {
	let closing = &mut app.phone_ui.term_run.closing;
	let before = closing.len();
	closing.retain(|&c| c != id);
	closing.len() != before
}

/// Mounts the phone's ended-pane card into pane `id`'s card host `host`:
/// the dim exit line ending the scrollback (`zsh exited · 3 · 10:44`, its
/// place set by the stage) and the recover bar rising after it (no haptic:
/// no touch caused it). An exited shell offers Restart shell; one that
/// could not start (`error`) Retry, or Reconnect while its host is lost
/// ([`sync_exit_action`]); Close block closes undoably ([`close_undoable`]).
pub(super) fn exit_card(
	ui: &mut Document,
	host: NodeId,
	id: u64,
	pane: &Pane,
	error: Option<&str>,
) {
	let name = shell_name(pane);
	let time = stencil_time::clock::zoned().strftime("%H:%M").to_string();
	let status = pane.exited.filter(|_| error.is_none());
	let bad = error.is_some() || status.is_some_and(|s| s != 0);
	let title = error.map_or_else(
		|| tr!("stage.term_run.exited", name = AsRef::<str>::as_ref(&name)),
		str::to_owned,
	);
	if let Some(status) = status {
		let line = ui.create(Tag::Div);
		ui.append(host, line);
		ui!(patch ui, line =>
			<div class="ta-exit-line" aria-hidden="true">
				<span class="ta-exit-w">
					{tr!(
						"stage.term_run.exited_prefix",
						name = &name,
					)}<span class="ta-exit-s">{status.to_string()}</span>{format!(" · {time}")}
				</span>
			</div>
		);
		ui.toggle_class(line, "bad", bad);
	}
	let mut head = NodeId::default();
	let bar = ui.create(Tag::Div);
	ui.append(host, bar);
	ui!(patch ui, bar =>
		<div class="ta-exit ta-bar" role="group" aria-label={title.clone()}>
			<div ref={&mut head} class="ta-exit-h">
				<span class="ta-exit-ic"><i:terminal/></span>
				<span class="ta-exit-t">{title.as_str()}</span>
			</div>
			<div class="ta-exit-row">
				<button class="ta-q tp-press tp-btn"
					on:click={move |doc, _| crate::view::defer(doc, move |app| close_undoable(app, id))}>
					<i:x/>{tr!("stage.term_run.close_block")}
				</button>
				<button class="ta-primary tp-press"
					on:click={move |doc, _| crate::view::defer(doc, move |app| restart(app, id))}>
					<i:refresh/><span class="ta-exit-act"/>
				</button>
			</div>
		</div>
	);
	if let Some(status) = status {
		let chip = ui.create(Tag::Span);
		ui.append(head, chip);
		ui!(patch ui, chip =>
			<span class="ta-chip"><i:x-circle/>{format!("exit {status}")}</span>
		);
		ui.toggle_class(chip, "bad", bad);
	}
	let exit_time = ui.create(Tag::Span);
	ui.append(head, exit_time);
	ui!(patch ui, exit_time => <span class="ta-exit-time">{time.as_str()}</span>);
}

/// Names what the exit bar in `slot` does to bring pane `pane` back, which
/// changes as its host is lost or comes back under it: `reconnects` when it
/// calls the host ([`crate::session::Session::retry_reconnects`]).
pub(super) fn sync_exit_action(ui: &mut Document, slot: NodeId, pane: &Pane, reconnects: bool) {
	let action = if pane.error.is_none() {
		tr!("stage.term_run.restart_shell")
	} else if reconnects {
		tr!("stage.term_run.reconnect")
	} else {
		tr!("stage.term_run.retry")
	};
	let label = ui
		.query_all_in(slot, ".ta-exit-act")
		.ok()
		.and_then(|found| found.first().copied());
	if let Some(label) = label
		&& ui.text_content(label) != action
	{
		ui.set_text(label, &action);
	}
}

// ------------------------------------------------------------------ crash

/// Shows the crash bar in pane `crashed` (none: it leaves).
fn sync_crash(app: &mut Tern, crashed: Option<u64>) {
	// The pane may rebuild its content as it crashes, taking the bar along:
	// a bar no longer in the document mounts again.
	let mounted = app
		.phone_ui
		.term_run
		.crash
		.as_ref()
		.is_some_and(|c| app.ui.contains(c.root));
	if app.phone_ui.term_run.crash.as_ref().map(|c| c.pane) == crashed
		&& (mounted || crashed.is_none())
	{
		return;
	}
	if let Some(bar) = app.phone_ui.term_run.crash.take()
		&& app.ui.contains(bar.root)
	{
		app.ui.remove(bar.root);
	}
	let Some(id) = crashed else {
		return;
	};
	let Some(pane) = app.stage.pane_root(id) else {
		return;
	};
	let root = app.ui.create(Tag::Div);
	app.ui.append(pane, root);
	crash_bar(&mut app.ui, root, id, false);
	app.phone_ui.term_run.crash = Some(CrashBar { pane: id, root });
}

fn crash_bar(ui: &mut Document, root: NodeId, id: u64, copied: bool) {
	ui!(patch ui, root =>
		<div class="ta-crash ta-bar" role="toolbar" aria-label={tr!("stage.term_run.crashed_pane")}>
			<button class="ta-q tp-press tp-btn" class:done={copied}
				on:click={move |doc, _| crate::view::defer(doc, move |app| report(app, id, root))}>
				<i:copy/><span>{if copied { tr!("stage.term_run.copied") } else { tr!("stage.term_run.report") }}</span>
			</button>
			<button class="ta-q tp-press tp-btn"
				on:click={move |doc, _| crate::view::defer(doc, move |app| { guard::close(app, Target::Pane(id)); })}>
				<i:x/>{tr!("stage.term_run.close")}
			</button>
			<button class="ta-primary tp-press"
				on:click={move |doc, _| crate::view::defer(doc, move |app| reload(app, id))}>
				<i:refresh/>{tr!("stage.term_run.reload")}
			</button>
		</div>
	);
}

/// Report: copies what crashed and why (a success haptic; the button says
/// Copied for a moment).
fn report(app: &mut Tern, id: u64, root: NodeId) {
	let Some(why) = app
		.stage
		.crash_page(id)
		.and_then(|v| v.crash_why().map(str::to_owned))
	else {
		return;
	};
	let caption = app.session.pane(id).map_or_default(Pane::program_name);
	let text = format!(
		"Tern {} on {}: pane {id} ({caption}) crashed\n{why}\n",
		env!("CARGO_PKG_VERSION"),
		std::env::consts::OS,
	);
	app.ui.copy(text);
	touch::haptic(app, Haptic::Success);
	let ui = &mut app.ui;
	if !ui.contains(root) {
		return;
	}
	if let Some(Copied(timer)) = ui.take_state::<Copied>(root) {
		ui.cancel_timer_for(root, timer);
	}
	crash_bar(ui, root, id, true);
	let timer = ui.after_for(root, COPIED_MS, move |doc| {
		let _ = doc.take_state::<Copied>(root);
		crash_bar(doc, root, id, false);
	});
	ui.set_state(root, Copied(timer));
}

/// Reload: the crashed page remounts its view; a success haptic once it
/// draws again, an error one when it crashed again.
fn reload(app: &mut Tern, id: u64) {
	let Tern { stage, ui, .. } = app;
	let Some(view) = stage.crash_page(id) else {
		return;
	};
	view.reload(ui);
	let body = ensure_body_actions(&mut app.ui);
	app.ui.after_for(body, RELOAD_CHECK_MS, move |doc| {
		doc.emit(body, TermRunAction::CheckReload(id));
	});
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn counts_group_by_thousands() {
		assert_eq!(grouped(0), "0");
		assert_eq!(grouped(999), "999");
		assert_eq!(grouped(2048), "2,048");
		assert_eq!(grouped(1_234_567), "1,234,567");
	}

	#[test]
	fn long_paths_fold_their_middle() {
		assert_eq!(squeeze("~/work/stencil/crates/termview"), "~/…/termview");
		assert_eq!(squeeze("~/work/stencil"), "~/work/stencil");
		assert_eq!(squeeze("/work/stencil/crates"), "/…/crates");
		assert_eq!(squeeze("~"), "~");
	}
}

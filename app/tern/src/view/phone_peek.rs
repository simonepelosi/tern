//! Peeking at a split tab's other panes and returning to a code block's
//! offscreen output on the phone (`styles/phone-peek.css`).
//!
//! The phone shows a split tab a pane at a time ([`super::phone`]), its title
//! counting them (`2/2`). A long press on that title ([`title_hold`]; a tap
//! stays the switcher), or the switcher's Peek at other panes row
//! ([`switch_row`]), raises the peek ([`open`]): a [`phone_sheet`] at its
//! Large detent over the chat, its header the peeked pane's icon and name,
//! Switch ↗ (that pane becomes the shown one) and Done, which closes it back
//! to the chat as it was, scroll and draft untouched, as does a drag down.
//! With more than one other pane, a row of their pills (icon and name; a tap
//! shows that pane, with a selection tick) heads the sheet's body.
//!
//! **Live, no remount.** The sheet's frame (`.pe-frame`) holds the peeked
//! pane's own `.tn-pane`, moved out of `.tn-stage` while it shows and back
//! to its place when it goes, as a picture in picture keeps its block's
//! element ([`super::pip`]): the stage keeps laying it out and drawing it
//! ([`peeked`]), so its grid scrolls, selects and follows its program, and
//! a press in it leaves the keyboard with the chat. The foot copies the
//! pane's last command output, or quotes it into the chat's composer as a
//! fenced block when the chat is an agent's (omp).
//!
//! **Runs.** A shell code block's Run ([`super::runs`]) taps a medium impact
//! as it starts and a result haptic when it finishes. Only an offscreen
//! result needs a Peek action to bring the output back into view.

use stencil_i18n::tr;
use stencil_kit::{
	ToastLevel,
	motion::{Keyframe, OUT, timing},
};
use stencil_term::{CommandOutput, SurfaceId};
use stencil_termview::{Align, Target};
use stencil_ui::{Document, NodeId, anim::Fill, css::Property as P, ui};
use tern_icons::Icon;
use tern_surface::{RunId, Shell};

use super::{
	Tern,
	deck::{self, Card},
	phone,
	phone_sheet::{self, Parts, Spec},
	reactive::{self, Change, Phase, Reaction},
	touch::{self, Haptic},
};
use crate::{
	program::Program,
	session::{Pane, Session},
};

const PEEK: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/phone-peek.css");

pub(in crate::view) fn install(app: &mut Tern) {
	let owner = phone::title_button(app);
	reactive::install::<PhonePeek>(&mut app.ui, owner, ());
}

impl Reaction for PhonePeek {
	type Props = ();

	const PHASE: Phase = Phase::Details;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		follow(app);
	}
}

/// How long a peeked pane cross-fades in when another is chosen (ms).
const SWAP_MS: f64 = 140.0;
/// How long Copy last output says it copied (ms).
const COPIED_MS: f64 = 1400.0;

/// The peek's state (a field of the app).
#[derive(Default)]
pub struct PhonePeek {
	/// The open peek.
	open: Option<Open>,
}

/// An open peek.
struct Open {
	/// Its tab.
	tab:   u64,
	/// The pane it peeks from (the chat), which keeps the focus.
	chat:  u64,
	/// The pane shown in the frame.
	pane:  Option<u64>,
	/// Where that pane's element came from: its parent and the sibling it
	/// went before.
	home:  Option<(NodeId, Option<NodeId>)>,
	/// `.pe-frame`.
	frame: NodeId,
}

/// The pane whose element the open peek shows, which the stage lays out
/// over its frame and whose presses leave the focus where it is; `None`
/// while no peek is open (always off the phone).
pub fn peeked(app: &Tern) -> Option<u64> {
	app.phone_ui.peek.open.as_ref().and_then(|o| o.pane)
}

/// A long press on the top bar's title (a secondary press, as a touch's
/// long press is) in a split tab raises the peek, with a medium impact; a
/// tab of one pane leaves the press alone.
pub fn title_hold(app: &mut Tern, ev: &mut stencil_ui::Event) {
	if ev.button != stencil_ui::PointerButton::Secondary || !phone::on(app) || others(app).is_none()
	{
		return;
	}
	ev.prevent();
	ev.stop();
	touch::haptic(app, Haptic::Medium);
	open(app);
}

/// The switcher's first row in a split tab: Peek at other panes, which
/// closes the switcher and raises the peek.
pub fn switch_row(app: &mut Tern, page: NodeId) {
	if others(app).is_none() {
		return;
	}
	let group = phone_sheet::group(&mut app.ui, page, &tr!("phone.peek.peek"));
	phone_sheet::Row::new(tr!("phone.peek.peek_at_other_panes"))
		.icon(Icon::Eye)
		.on_click(|doc| {
			crate::view::defer(doc, |app| {
				phone_sheet::close(app);
				open(app);
			});
		})
		.mount(&mut app.ui, group);
}

/// The other panes of the focused tab, in reading order, and its shown pane.
fn others(app: &Tern) -> Option<(u64, u64, Vec<u64>)> {
	let tab = app.session.tab()?;
	let chat = tab.focused_leaf();
	let rest: Vec<u64> = tab
		.root
		.leaves()
		.into_iter()
		.filter(|&id| id != chat)
		.collect();
	(!rest.is_empty()).then_some((tab.id, chat, rest))
}

/// Raises the peek over the chat, showing the first other pane that runs a
/// command, else the first.
pub fn open(app: &mut Tern) {
	let Some((tab, chat, rest)) = others(app) else {
		return;
	};
	let first = rest
		.iter()
		.copied()
		.find(|&id| app.session.pane(id).is_some_and(Pane::busy))
		.or_else(|| rest.first().copied());
	let Some(first) = first else {
		return;
	};
	let quote = app
		.session
		.pane(chat)
		.map(Program::of)
		.filter(|p| p.is_chat_agent())
		.map(|p| tr!("phone.peek.quote_in", pane = p.label()));
	let spec = Spec::new(tr!("phone.peek.panes"))
		.class("pe-sheet")
		.skins(&[super::stage::STAGE, super::place::PLACE, super::term_run::TERM_RUN, PEEK])
		.on_close(unpeek);
	phone_sheet::open(app, spec, move |app, parts| {
		build(app, parts, tab, chat, quote);
		list(app, &rest, Some(first));
	});
	if phone_sheet::is_open(app) && app.phone_ui.peek.open.is_some() {
		show(app, first);
		touch::haptic(app, Haptic::Light);
	}
}

/// Fills the sheet: Switch before Done, the panes' pills over the frame,
/// and the foot's actions.
fn build(app: &mut Tern, parts: Parts, tab: u64, chat: u64, quote: Option<String>) {
	let ui = &mut app.ui;
	ui.on_action(parts.root, |doc, action: &PeekAction| {
		let action = *action;
		crate::view::defer(doc, move |app| match action {
			PeekAction::Pick(pane) => pick(app, pane),
			PeekAction::Switch => switch(app),
			PeekAction::Copy => copy(app),
			PeekAction::Quote => quote_in(app),
		});
		true
	});
	ui.set_attr(parts.lead, "id", "tn-pe-lead");
	let switch = ui!(retain ui, parts.end =>
		<button class="pe-switch tp-press tp-btn" type="button"
			title={tr!("phone.peek.show_this_pane_instead_of_the_chat")}
			on:click={PeekAction::Switch}>{tr!("phone.peek.switch")}<i:arrow-diag/></button>
	);
	ui.insert_before(parts.end, switch, Some(parts.done));
	ui!(retain ui, parts.page =>
		<div id="tn-pe-tabs" class="pe-tabs" role="tablist" aria-label={tr!("phone.peek.panes")}/>
	);
	let frame = ui!(retain ui, parts.page =>
		<div class="pe-frame" role="tabpanel" aria-label={tr!("phone.peek.pane")}
			on:pointerdown={|_, ev| ev.stop()}/>
	);
	ui!(retain ui, parts.foot =>
		<button class="pe-act tp-press tp-btn" type="button" on:click={PeekAction::Copy}>
			<i:copy/><span id="tn-pe-copy">{tr!("phone.peek.copy_last_output")}</span>
		</button>
	);
	if let Some(label) = quote {
		ui!(retain ui, parts.foot =>
			<button class="pe-act pe-quote tp-press tp-btn" type="button"
				on:click={PeekAction::Quote}>
				<i:text-quote/><span>{label}</span>
			</button>
		);
	}
	app.phone_ui.peek.open = Some(Open { tab, chat, pane: None, home: None, frame });
}

#[derive(Clone, Copy)]
enum PeekAction {
	Pick(u64),
	Switch,
	Copy,
	Quote,
}

/// The identity of each pill follows its pane, even when a sibling closes.
fn list(app: &mut Tern, rest: &[u64], active: Option<u64>) {
	let ui = &mut app.ui;
	let tabs = ui.get_element_by_id("tn-pe-tabs").expect("peek tabs");
	let session = &app.session;
	let rows = rest.iter().filter_map(|&id| {
		let p = session.pane(id)?;
		let (card, name) = named(session, p);
		Some((id, card, name, p.busy(), active == Some(id)))
	});
	ui!(patch ui, tabs =>
		<div id="tn-pe-tabs" class="pe-tabs" role="tablist" aria-label={tr!("phone.peek.panes")}
			hidden={rest.len() < 2}>
			for (id, card, name, busy, on) in rows, key = id {
				<button class="pe-tab tp-press tp-btn" class:on={on} type="button" role="tab"
					title={name.as_str()} aria-selected={if on { "true" } else { "false" }}
					on:click={PeekAction::Pick(id)}>
					<span class="pe-dot" class:live={busy} aria-hidden="true"/>
					<span class="pe-ic">{deck::Face(&card)}</span>
					<span class="pe-tn">{name}</span>
				</button>
			}
		</div>
	);
}

/// Pane `p`'s card and the name its pill and the header show.
fn named(session: &Session, p: &Pane) -> (Card, String) {
	let card = Card::of(session, p);
	let name = card.beside(p.label());
	(card, name)
}

/// A pane's pill: shows it with a selection tick.
fn pick(app: &mut Tern, pane: u64) {
	if peeked(app) == Some(pane) {
		return;
	}
	touch::haptic(app, Haptic::Selection);
	show(app, pane);
	let Some(o) = app.phone_ui.peek.open.as_ref() else {
		return;
	};
	// The pane cross-fades in.
	let keys =
		vec![Keyframe::new().set(P::Opacity, 0.0_f32), Keyframe::new().set(P::Opacity, 1.0_f32)];
	app.ui
		.animate(o.frame, keys, timing(SWAP_MS, OUT, Fill::None));
}

/// Shows pane `pane`'s own element in the frame, the one shown before going
/// back to its place in the stage, and its icon and name in the header.
fn show(app: &mut Tern, pane: u64) {
	let Some(root) = app.stage.pane_root(pane) else {
		return;
	};
	let Some(o) = app.phone_ui.peek.open.as_mut() else {
		return;
	};
	let ui = &mut app.ui;
	if let Some((card, name)) = app.session.pane(pane).map(|p| named(&app.session, p)) {
		let lead = ui.get_element_by_id("tn-pe-lead").expect("peek lead");
		ui!(patch ui, lead =>
			<span id="tn-pe-lead" class="ps-lead" aria-hidden="true">{deck::Face(&card)}</span>
		);
		put_back(ui, o, &app.stage);
		let home = ui.parent(root).map(|parent| {
			let kids = ui.children(parent);
			let next = kids
				.iter()
				.position(|&k| k == root)
				.and_then(|i| kids.get(i + 1).copied());
			(parent, next)
		});
		ui.append(o.frame, root);
		ui.add_class(root, "pe-peeked");
		o.pane = Some(pane);
		o.home = home;
		phone_sheet::retitle(app, name, None);
		app.render();
	}
}

/// Puts the peeked pane's element back where it came from in the stage.
fn put_back(ui: &mut Document, o: &mut Open, stage: &super::stage::Stage) {
	let Some(pane) = o.pane.take() else {
		return;
	};
	let Some(root) = stage.pane_root(pane) else {
		return;
	};
	ui.remove_class(root, "pe-peeked");
	// The stage, its home, outlives every pane.
	let (parent, next) = o
		.home
		.take()
		.filter(|(parent, _)| ui.contains(*parent))
		.unwrap_or_else(|| (stage.root(), None));
	let next = next.filter(|&n| ui.parent(n) == Some(parent));
	ui.insert_before(parent, root, next);
}

/// The sheet closed (Done, a drag down, the scrim, Esc, Switch, Quote):
/// the peeked pane goes back to the stage, which hides it again.
fn unpeek(app: &mut Tern) {
	let Some(mut o) = app.phone_ui.peek.open.take() else {
		return;
	};
	if let Some(pane) = o.pane {
		super::chat_select::left(app, pane);
	}
	put_back(&mut app.ui, &mut o, &app.stage);
	app.render();
}

/// Follows an open peek's tab: a peeked pane that closed gives way to the
/// next, and the peek closes once its tab has no other pane, another tab
/// shows or another pane took the focus.
fn follow(app: &mut Tern) {
	let Some(o) = app.phone_ui.peek.open.as_ref() else {
		return;
	};
	let here = others(app).filter(|(tab, chat, _)| *tab == o.tab && *chat == o.chat);
	let Some((_, _, rest)) = here.filter(|_| phone_sheet::is_open(app)) else {
		phone_sheet::close(app);
		unpeek(app);
		return;
	};
	let selected = o.pane;
	if selected.is_some_and(|id| !rest.contains(&id))
		&& let Some(&next) = rest.first()
	{
		show(app, next);
	}
	list(app, &rest, peeked(app));
}

/// Switch: the peeked pane becomes the tab's shown pane.
pub(super) fn switch(app: &mut Tern) {
	let Some(pane) = peeked(app) else {
		return;
	};
	phone_sheet::close(app);
	app.session.focus(pane);
	app.render();
}

/// The peeked pane's last command output (a terminal's, by its shell's
/// prompt marks), trailing blank lines dropped.
fn last_output(app: &Tern) -> Option<String> {
	let term = app.session.pane(peeked(app)?)?.navigable()?;
	let out = term.screen().command_output(CommandOutput::LastNonEmpty)?;
	let out = out.trim_end();
	(!out.trim().is_empty()).then(|| out.to_owned())
}

/// Copy last output: to the clipboard, the label saying so for a moment; a
/// warning tick when there is none.
fn copy(app: &mut Tern) {
	let Some(out) = last_output(app) else {
		touch::haptic(app, Haptic::Warning);
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("phone.peek.no_command_output_yet"),
			"",
		);
		return;
	};
	app.ui.copy(out);
	touch::haptic(app, Haptic::Light);
	let Some(label) = app.ui.get_element_by_id("tn-pe-copy") else {
		return;
	};
	app.ui.set_text(label, &tr!("phone.peek.copied"));
	app.ui.debounce(label, COPIED_MS, move |doc| {
		doc.set_text(label, &tr!("phone.peek.copy_last_output"));
	});
}

/// Quote in omp: the peeked pane's last output into the chat's composer as
/// a fenced block (its draft, not sent), the peek closing onto it.
fn quote_in(app: &mut Tern) {
	let Some(chat) = app.phone_ui.peek.open.as_ref().map(|o| o.chat) else {
		return;
	};
	let Some(out) = last_output(app) else {
		touch::haptic(app, Haptic::Warning);
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("phone.peek.no_command_output_yet"),
			"",
		);
		return;
	};
	touch::haptic(app, Haptic::Light);
	phone_sheet::close(app);
	super::composer::reply(app, chat, &fenced(&out));
}

/// `text` as a fenced code block to paste into a composer, with a fence
/// longer than any backtick run inside it.
fn fenced(text: &str) -> String {
	let mut run = 0;
	let mut longest = 0;
	for c in text.chars() {
		run = if c == '`' { run + 1 } else { 0 };
		longest = longest.max(run);
	}
	let fence = "`".repeat((longest + 1).max(3));
	format!("{fence}\n{text}\n{fence}\n")
}

// ------------------------------------------------------------------ runs

/// How a code block's run ended ([`RunEnd`]).
pub enum RunHow {
	/// It exited with this code (`None`: a signal ended it, Stop).
	Exited(Option<i32>),
	/// It could not start: why.
	Failed(String),
}

/// A code block's run that ended ([`super::runs::poll`]).
pub struct RunEnd {
	/// Its pane.
	pub pane:    u64,
	/// The surface whose code block ran.
	pub surface: SurfaceId,
	/// What its view knows it as.
	pub id:      RunId,
	/// What ran it.
	pub shell:   Shell,
	/// Its folder's name.
	pub dir:     String,
	/// How it ended.
	pub how:     RunHow,
}

/// A code block's Run started: a medium impact on the phone.
pub fn run_started(app: &mut Tern) {
	touch::haptic(app, Haptic::Medium);
}

/// After the last output has been laid out, offer Peek only when the status
/// isn't already readable. A cleared or replaced run has no Peek target.
pub fn run_ended(app: &mut Tern, end: RunEnd) {
	let RunEnd { pane, surface, id, shell, dir, how } = end;
	let Some(visible) = app
		.stage
		.surfaces(pane)
		.and_then(|views| views.uncovered(surface))
		.and_then(|view| view.run_status_visible(&mut app.ui, id))
	else {
		return;
	};
	let feel = match how {
		RunHow::Exited(Some(0)) => Haptic::Success,
		RunHow::Exited(None) => Haptic::Warning,
		RunHow::Exited(Some(_)) | RunHow::Failed(_) => Haptic::Error,
	};
	touch::haptic(app, feel);
	if visible {
		return;
	}
	let place = format!("{dir} · {}", shell.program());
	let (level, text, sub) = match how {
		RunHow::Exited(Some(0)) => {
			(ToastLevel::Success, tr!("phone.peek.ran_snippet", place = &place), String::new())
		},
		RunHow::Exited(Some(code)) => {
			(ToastLevel::Error, tr!("phone.peek.snippet_exit", code = code), place)
		},
		RunHow::Exited(None) => {
			(ToastLevel::Info, tr!("phone.peek.snippet_stopped").into_owned(), place)
		},
		RunHow::Failed(why) => {
			(ToastLevel::Error, tr!("phone.peek.snippet_failed").into_owned(), why)
		},
	};
	stencil_kit::toast_action(
		&mut app.ui,
		level,
		&text,
		&sub,
		&tr!("phone.peek.peek"),
		"",
		move |doc| {
			crate::view::defer(doc, move |app| reveal_run(app, pane, surface, id));
		},
	);
}

/// Peek on a run's toast: the chat scrolls to the code block's output.
fn reveal_run(app: &mut Tern, pane: u64, surface: SurfaceId, id: RunId) {
	if app.session.focus_id() != Some(pane) {
		app.session.focus(pane);
		app.render();
	}
	touch::haptic(app, Haptic::Light);
	let Tern { ui, session, stage, .. } = app;
	let Some(term) = session.pane_mut(pane).and_then(|p| p.term.as_mut()) else {
		return;
	};
	if let Some((top, h)) = stage
		.surfaces(pane)
		.and_then(|views| views.run_offset(ui, term, surface, id))
		&& let Some(handle) = stage.grid_handle(pane)
	{
		handle.with_term(ui, Some(term), |grid, ui, term| {
			if let Some(term) = term {
				grid.reveal(ui, term, Target::Block { key: surface, top, h }, Align::Third);
			}
		});
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn quoted_output_is_fenced_past_its_own_backticks() {
		assert_eq!(fenced("ok"), "```\nok\n```\n");
		assert_eq!(fenced("a ```` b"), "`````\na ```` b\n`````\n");
	}
}

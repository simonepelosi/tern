//! The phone's edit menu over text selected in a chat message.
//!
//! In the phone shell a finger held on a word of a message selects it with the
//! document's drag handles, inside that message (`omp-chat-touch.css`); this
//! module answers the document's [`TouchText`] moments with a pill in the
//! shape of the terminal's edit menu ([`term_select`]) over the selected
//! lines: `Copy · Select Paragraph · Select Message · ⋯`. What else there is
//! to do is in the message's hold menu, which ⋯ opens ([`more`]) as a press
//! beside the text does, with rows for the text selected ([`actions`]) first.
//!
//! The first tap beside the menu only drops the selection ([`press`]); with
//! the menu scrolled out of sight it also acts on what it lands on. A pan
//! keeps the selection, and so does a reply redrawn as it streams in
//! ([`restore`]), also under a dragged handle, which puts only the pill away
//! until it is let go. It goes with its text: changed, removed, in another
//! pane or its chat hidden or covered (by a subagent's, a page, a sheet, the
//! drawer: [`covered`]). Selecting other text ends the menu and leaves that
//! text selected ([`elsewhere`]).
//!
//! A chat in a tmux pane drawn over its tmux client ([`super::tmux`]) has the
//! menu too: "pane" here is a pane's id or such a mirror's, whose host pane
//! has the keys.
//!
//! So has a chat the peek sheet shows ([`super::phone_peek`]), without the
//! keys. What types or searches brings it out of the sheet first
//! ([`bring_out`]), and closing the sheet ends the selection ([`left`]).

use std::{borrow::Cow, rc::Rc};

use stencil_i18n::tr;
use stencil_math::{Rect, Vec2};
use stencil_platform::ShareData;
use stencil_term::SurfaceId;
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, Modifiers, NodeId, NodeKind, PointerButton, TextPos,
	TouchText, css::Property as P, input, ui,
};
use tern_icons::Icon;
use tern_surface::{
	notes::Selected,
	select::{self, Action, Held},
};

use super::{
	Tern, term_select,
	touch::{self, Haptic},
};

/// Room the menu needs above or below the selected lines (px): the pill, its
/// gap and the handle's dot.
const ROOM: f32 = 80.0;

/// A chat-styled transcript, the only kind whose sheet (`omp-chat-touch.css`)
/// keeps a selection inside one message and tool output out of it. A surface
/// not opened as a chat has none of that, whatever its nodes' `chatPart`.
const CHAT: &str = ".sf-main:is(.sf-chat-reader,.sf-chat-spine,.sf-chat-console)";

/// The message text a menu is over.
#[derive(Clone, Debug)]
pub struct Over {
	/// The pane whose grid it is in.
	pane:    u64,
	/// `.tv-tsel` in the pane's grid, holding the menu.
	layer:   NodeId,
	/// `.tv-tsel-anchor`: the band of the selected lines the menu hangs from.
	anchor:  NodeId,
	/// `.ts-menu`; removed while a handle of the selection is dragged.
	menu:    NodeId,
	/// The message.
	held:    Held,
	/// The transcript it is an item of, which keeps it mounted at any distance
	/// while the menu is there: a press clears the selection until its lift or
	/// pan decides, and a redraw leaves its ends stale until [`restore`].
	main:    Option<NodeId>,
	/// The surface it is in.
	surface: SurfaceId,
	/// The selection's ends at the last layout.
	seen:    (TextPos, TextPos),
	/// Where those are in the message.
	span:    Span,
	/// Its lines as last measured.
	lines:   Option<Lines>,
}

/// A selection's lines, kept with what they were measured from: laying a long
/// one out again for every layout of the window takes milliseconds.
#[derive(Clone, Copy, Debug)]
struct Lines {
	/// The selection's ends.
	ends:   (TextPos, TextPos),
	/// The message's layout and text revisions.
	drawn:  (u64, u64),
	/// The message's size and the carets at the ends, from its corner: they
	/// move under it with a scroller or an animation inside it, which no
	/// revision counts.
	within: [Option<Rect>; 3],
	/// All the lines, from the message's corner.
	area:   Rect,
	/// Height of the first one.
	first:  f32,
}

impl Lines {
	/// The lines between `ends` in message `el` and the first one's height,
	/// `last` while they stand as it has them; `None` when none is drawn.
	fn at(
		last: &mut Option<Self>,
		ui: &Document,
		el: NodeId,
		ends: (TextPos, TextPos),
	) -> Option<(Rect, f32)> {
		let message = ui.rect_now(el).raw();
		let moved = |r: Rect, by: f32| {
			Rect::new(by.mul_add(message.x, r.x), by.mul_add(message.y, r.y), r.w, r.h)
		};
		let drawn = (ui.layout_revision(el), ui.text_revision(el));
		let within = [Some(message), ui.caret_rect(ends.0), ui.caret_rect(ends.1)]
			.map(|r| r.map(|r| moved(r, -1.0)));
		if let Some(last) = last
			&& last.ends == ends
			&& last.drawn == drawn
			&& last.within.iter().zip(&within).all(|(a, b)| near(*a, *b))
		{
			return Some((moved(last.area, 1.0), last.first));
		}
		let mut rects = input::selection_rects(ui);
		// Only text is highlighted: a formula at an end is past those.
		let beside = [ends.0, ends.1]
			.into_iter()
			.filter(|at| ui.atom_text(at.node).is_some());
		rects.extend(beside.filter_map(|at| ui.caret_rect(at)));
		let area = rects.iter().copied().reduce(|a, b| a.union(&b))?;
		let first = rects[0].h;
		*last = Some(Self { ends, drawn, within, area: moved(area, -1.0), first });
		Some((area, first))
	}
}

/// Whether two rects are the same but for the rounding of a scroll offset.
fn near(a: Option<Rect>, b: Option<Rect>) -> bool {
	let still = |a: f32, b: f32| (a - b).abs() < 0.05;
	match (a, b) {
		(Some(a), Some(b)) => {
			still(a.x, b.x) && still(a.y, b.y) && still(a.w, b.w) && still(a.h, b.h)
		},
		(a, b) => a.is_none() && b.is_none(),
	}
}

/// Where a selection is in its message, to find it again once redrawn.
#[derive(Clone, Debug)]
struct Span {
	/// Its ends in the message's drawn text.
	ends:   (usize, usize),
	/// The drawn text between them.
	text:   String,
	/// The Markdown source it is drawn from, which stays in place as more
	/// streams in; empty when its ends are in none (a formula).
	source: Vec<Selected>,
}

/// A finger's press beside the menu while it shows: lifted where it landed,
/// it drops the selection.
#[derive(Clone, Copy, Debug)]
struct Outside {
	/// Where it landed.
	at:     Vec2,
	/// The selection's ends when it was out of sight: the press went on to
	/// what it landed on, which cleared it, and a pan selects it again.
	unseen: Option<(TextPos, TextPos)>,
}

/// The pane whose grid this state is on ([`listen`]).
#[derive(Clone, Copy, Debug)]
struct Source(u64);

/// Answers fingers selecting chat text in pane `id`'s grid `root`.
pub(in crate::view) fn listen(doc: &mut Document, root: NodeId, id: u64) {
	doc.set_state(root, Source(id));
	doc.receive_action::<TouchText>(root, |doc, root, what| touched(doc, root, *what));
}

/// Listens to the presses beside the menu.
pub(in crate::view) fn install(app: &mut Tern) {
	let body = app.ui.body();
	app.ui.on_capture(body, EventKind::PointerDown, press);
	app.ui.on_capture(body, EventKind::PointerMove, stray);
	app.ui.on_capture(body, EventKind::PointerUp, lift);
	app.ui
		.on_capture(body, EventKind::PointerCancel, |doc, _: &mut Event| {
			panned(doc);
		});
	app.ui
		.receive_action::<TouchText>(body, |doc, _, what| elsewhere(doc, *what));
}

/// The chat selection's [`Over::layer`] and [`Over::anchor`], on the body
/// while its menu shows and nobody let go of the selection.
#[derive(Clone, Copy, Debug)]
struct Shown {
	layer:  NodeId,
	anchor: NodeId,
}

/// A press while the menu shows. A finger beside it on the chat neither moves
/// the keys nor clicks what it lands on, unless the menu is out of sight; one
/// on anything else (a toast, a banner, a bar) does. Either drops the
/// selection only as it lifts, so a pan keeps it; a hold on no text opens the
/// hold menu in its place.
fn press(doc: &mut Document, ev: &mut Event) {
	let body = doc.body();
	let Some(&Shown { layer, anchor }) = doc.state::<Shown>(body) else {
		return;
	};
	if !doc.contains(layer) || doc.inclusive_ancestors(ev.target).any(|n| n == layer) {
		return;
	}
	if ev.button == PointerButton::Secondary {
		drop_selection(doc);
	} else if doc.direct(ev.pointer) && ev.button == PointerButton::Primary {
		let at = Vec2::new(ev.x, ev.y);
		// On the chat itself: in its pane's grid, and in no layer over it.
		let layer_of = |n| doc.inclusive_ancestors(n).find(|&n| doc.layer_root(n));
		let on_chat = doc
			.parent(layer)
			.is_some_and(|grid| doc.inclusive_ancestors(ev.target).any(|n| n == grid))
			&& layer_of(ev.target) == layer_of(layer);
		if on_chat && !doc.has_class(anchor, "gone") {
			doc.preserve_press_focus();
			doc.deny_click();
			doc.set_state(body, Outside { at, unseen: None });
		} else if let Some(s) = doc.input().selection() {
			doc.set_state(body, Outside { at, unseen: Some((s.anchor, s.focus)) });
		}
	} else {
		doc.take_state::<Shown>(body);
	}
}

/// The finger [`press`] noted left its place: it pans, and stays no tap when
/// it comes back.
fn stray(doc: &mut Document, ev: &mut Event) {
	let body = doc.body();
	if let Some(&Outside { at, .. }) = doc.state::<Outside>(body)
		&& Vec2::new(ev.x, ev.y).distance(at) > doc.host_config().tuning.touch_slop
	{
		panned(doc);
	}
}

/// The finger [`press`] noted is no tap: the selection stays.
fn panned(doc: &mut Document) {
	let body = doc.body();
	if let Some(Outside { unseen: Some((anchor, focus)), .. }) = doc.take_state::<Outside>(body) {
		doc.select_text(anchor, focus);
	}
}

/// The finger [`press`] noted lifted: a tap when it stayed in place and
/// selected nothing. The transcript pans by moves of its own, so a pan ends
/// here too.
fn lift(doc: &mut Document, ev: &mut Event) {
	stray(doc, ev);
	let body = doc.body();
	if ev.button == PointerButton::Primary && doc.take_state::<Outside>(body).is_some() {
		drop_selection(doc);
	}
}

/// The selection ends, whatever a finger still down does.
fn drop_selection(doc: &mut Document) {
	let body = doc.body();
	doc.take_state::<Outside>(body);
	doc.take_state::<Shown>(body);
	doc.clear_selection();
}

/// A finger did `what` to text no chat menu is for: selecting it lets go of
/// the chat's, and the finger's lift leaves it selected.
fn elsewhere(doc: &mut Document, what: TouchText) -> bool {
	if what == TouchText::Selected {
		let body = doc.body();
		doc.take_state::<Outside>(body);
		doc.take_state::<Shown>(body);
	}
	false
}

/// A finger did `what` to the text selection starting in pane grid `root`.
/// Taken when that is a message's of a [`CHAT`] in the phone shell; the
/// document's own menus answer the rest.
fn touched(doc: &mut Document, root: NodeId, what: TouchText) -> bool {
	let Some(&Source(id)) = doc.state::<Source>(root) else {
		return false;
	};
	let ours = doc.has_class(doc.root(), "tn-phone")
		&& doc
			.input()
			.selection()
			.and_then(|s| select::message(doc, s.anchor.node))
			// One in a program's overlay is none of the transcript's.
			.is_some_and(|message| doc.closest(message, CHAT).is_some());
	if !ours {
		return false;
	}
	if what == TouchText::Selected {
		let body = doc.body();
		doc.take_state::<Outside>(body);
	}
	super::defer(doc, move |app| match what {
		TouchText::Selected => {
			touch::haptic(app, Haptic::Light);
			show(app, id);
		},
		TouchText::Grabbed => grabbed(app),
		TouchText::Offered => {
			if !over(app).is_some_and(|over| app.ui.contains(over.menu)) {
				show(app, id);
			}
		},
	});
	true
}

/// A handle of the selection was taken: its pill goes until the finger lifts.
fn grabbed(app: &mut Tern) {
	let Some(menu) = over(app).map(|over| over.menu) else {
		return;
	};
	if app.ui.contains(menu) {
		app.ui.remove(menu);
	}
	// Taking it can have turned the selection around.
	if let Some(now) = ends(&app.ui) {
		saw(app, now);
	}
}

/// Notes the selection's ends `now`, for [`restore`].
fn saw(app: &mut Tern, now: (TextPos, TextPos)) {
	let Some(over) = over(app).filter(|over| over.seen != now) else {
		return;
	};
	let span = span(app, over.pane, over.surface, &over.held, now);
	if let Some(over) = &mut app.phone_ui.chat_select {
		over.seen = now;
		over.span = span;
	}
}

/// The message text the menu is over.
const fn over(app: &Tern) -> Option<&Over> {
	app.phone_ui.chat_select.as_ref()
}

/// Whether the menu shows over a chat message and nobody let go of its
/// selection.
pub(in crate::view) fn shown(app: &Tern) -> bool {
	over(app).is_some() && app.ui.state::<Shown>(app.ui.body()).is_some()
}

/// The ends of the document's selection while its text stands.
fn ends(ui: &Document) -> Option<(TextPos, TextPos)> {
	let s = ui.input().selection()?;
	(s.anchor != s.focus && s.anchor.is_current(ui) && s.focus.is_current(ui))
		.then_some((s.anchor, s.focus))
}

/// Removes the menu.
pub(super) fn close(app: &mut Tern) {
	if let Some(over) = app.phone_ui.chat_select.take() {
		if let Some(main) = over.main {
			app.ui.pin_item(main, None);
		}
		if app.ui.contains(over.layer) {
			app.ui.remove(over.layer);
		}
	}
}

/// Closes the menu and drops the selection.
fn end(app: &mut Tern) {
	close(app);
	drop_selection(&mut app.ui);
}

/// The pane showing `pane`: itself, or a tmux pane mirror's host.
fn host(app: &Tern, pane: u64) -> u64 {
	app.session.mirror_host(pane).unwrap_or(pane)
}

/// Whether the peek sheet shows pane `pane`.
fn peeked(app: &Tern, pane: u64) -> bool {
	super::phone_peek::peeked(app) == Some(host(app, pane))
}

/// Shows pane `pane` in place of the chat it is peeked from, for what needs
/// the keys there.
fn bring_out(app: &mut Tern, pane: u64) {
	if peeked(app, pane) {
		super::phone_peek::switch(app);
	}
}

/// The peek sheet closed on pane `id`: the selection in it ends.
pub(in crate::view) fn left(app: &mut Tern, id: u64) {
	if over(app).is_some_and(|over| host(app, over.pane) == id) {
		end(app);
	}
}

/// The window took the phone shell, where a selection stays inside one chat
/// message: one made across several in the wider layout ends.
pub(in crate::view) fn entered(ui: &mut Document) {
	let across = ui.input().selection().is_some_and(|s| {
		let [from, to] = [s.anchor.node, s.focus.node];
		let message = select::message(ui, from);
		[from, to].iter().any(|&n| ui.closest(n, CHAT).is_some())
			&& (message.is_none() || message != select::message(ui, to))
	});
	if across {
		ui.clear_selection();
	}
}

/// The text nodes under `root` in order, and the formulas among them as the
/// text they copy ([`Document::atom_text`]).
fn texts(ui: &Document, root: NodeId) -> Vec<(NodeId, &str)> {
	let mut out = Vec::new();
	let mut stack = vec![root];
	while let Some(n) = stack.pop() {
		let text = match &ui.node(n).kind {
			NodeKind::Text(text) => Some(text.as_str()),
			NodeKind::Element(_) => ui.atom_text(n),
		};
		if let Some(text) = text {
			out.push((n, text));
		} else {
			stack.extend(ui.children(n).iter().rev());
		}
	}
	out
}

/// Where `ends` are in the drawn text of `message`, and that text.
fn drawn(ui: &Document, message: NodeId, ends: (TextPos, TextPos)) -> ((usize, usize), String) {
	let mut all = String::new();
	let (mut a, mut b) = (0, 0);
	for (n, text) in texts(ui, message) {
		for (end, at) in [(ends.0, &mut a), (ends.1, &mut b)] {
			if end.node == n {
				let after = end.offset > 0 && ui.atom_text(n).is_some();
				*at = all.len() + if after { text.len() } else { end.offset };
			}
		}
		all.push_str(text);
	}
	((a, b), all)
}

/// Where the selection, between `ends`, is in message `held` of `surface`.
fn span(app: &Tern, pane: u64, surface: SurfaceId, held: &Held, ends: (TextPos, TextPos)) -> Span {
	let ui = &app.ui;
	let ((a, b), all) = drawn(ui, held.el, ends);
	let (from, to) = (a.min(b), a.max(b));
	let source = || {
		let view = app.stage.surfaces(pane)?.view(surface)?;
		let term = terminal(app, pane)?;
		let source = view.held_source(ui, term.screen().surfaces().get(surface)?, &held.id);
		// Only when it leads back to the same text.
		let back = drawn(ui, held.el, view.drawn_from(ui, &source)?).0;
		(back == (from, to)).then_some(source)
	};
	Span {
		ends:   (a, b),
		text:   all.get(from..to).unwrap_or_default().to_owned(),
		source: source().unwrap_or_default(),
	}
}

/// Selects again what the menu's selection had after its message was redrawn:
/// what its Markdown source draws now, else the same text in the same place.
fn restore(app: &mut Tern) -> Option<(TextPos, TextPos)> {
	let over = over(app)?;
	let Span { ends: (a, b), text, source } = &over.span;
	let (from, to) = app
		.stage
		.surfaces(over.pane)
		.and_then(|views| views.view(over.surface)?.drawn_from(&app.ui, source))
		.or_else(|| same_text(&app.ui, over.held.el, *a.min(b), text))?;
	// A drag goes on from the anchor.
	let (anchor, focus) = if a > b { (to, from) } else { (from, to) };
	app.ui.select_text(anchor, focus);
	ends(&app.ui)
}

/// The ends of `was` at byte `start` of the drawn text of `message`, while it
/// is there.
fn same_text(
	ui: &Document,
	message: NodeId,
	start: usize,
	was: &str,
) -> Option<(TextPos, TextPos)> {
	let end = start + was.len();
	// Before or after a formula, which is one character to the selection.
	let pos = |n: NodeId, byte: usize| {
		let atom = ui.atom_text(n).is_some();
		TextPos::new(ui, n, if atom { byte.min(1) } else { byte })
	};
	let mut left = was;
	let mut at = 0;
	let (mut from, mut to) = (None, None);
	for (n, text) in texts(ui, message) {
		let (lo, hi) = (start.max(at) - at, end.max(at) - at);
		if lo < text.len() && hi > 0 {
			let hi = hi.min(text.len());
			left = left.strip_prefix(text.get(lo..hi)?)?;
			from.get_or_insert_with(|| pos(n, lo));
			to = Some(pos(n, hi));
		}
		at += text.len();
	}
	left.is_empty().then_some((from?, to?))
}

/// Pane `pane`'s terminal; a program that exited leaves its transcript.
fn terminal(app: &Tern, pane: u64) -> Option<&stencil_term::Terminal> {
	match app.session.pane(pane) {
		Some(pane) => pane.term.as_ref().or(pane.ended.as_ref()),
		None => app.session.mirror_term(pane),
	}
}

/// Message `at` is in, in pane `pane`.
fn held(app: &Tern, pane: u64, at: NodeId) -> Option<(SurfaceId, Held)> {
	let term = terminal(app, pane)?;
	app.stage.surfaces(pane)?.held(&app.ui, term, at)
}

/// Keeps the menu at its text after each layout; drops both once the text is
/// gone or out of reach.
pub(in crate::view) fn follow(app: &mut Tern) {
	let Some(over) = over(app) else {
		return;
	};
	let (pane, menu, seen) = (over.pane, over.menu, over.seen);
	let now = ends(&app.ui);
	if let Some((at, _)) = now
		&& !app
			.ui
			.inclusive_ancestors(at.node)
			.any(|n| n == over.held.el)
	{
		// Other text was selected, which stays.
		close(app);
		let body = app.ui.body();
		app.ui.take_state::<Shown>(body);
		return;
	}
	let there = super::phone::on(app)
		&& (app.session.focus_id() == Some(host(app, pane)) || peeked(app, pane))
		&& app.ui.contains(over.layer)
		&& app.ui.contains(over.held.el)
		// Not under a chat standing in for it, a page or a full-screen program,
		// nor in a tmux pane whose client scrolled back or was resized.
		&& over
			.main
			.is_some_and(|main| {
				app.ui.contains(main)
					&& app.ui.visible(main)
					&& !view(app, pane).is_some_and(|view| {
						let area = view.intersect(&app.ui.rect_now(main).raw());
						covered(&app.ui, main, over.layer, area)
					})
			});
	if !there {
		end(app);
		return;
	}
	if let Some(now) = now {
		saw(app, now);
	} else {
		let body = app.ui.body();
		let pressed = app.ui.state::<Outside>(body);
		if pressed.is_some_and(|outside| outside.unseen.is_some()) {
			// The finger's lift or pan decides.
			return;
		}
		// Cleared while its text stands, something else took its place (the
		// composer's own selection, a copy); a redraw leaves an end stale.
		let redrawn = app.ui.state::<Shown>(body).is_some()
			&& !(seen.0.is_current(&app.ui) && seen.1.is_current(&app.ui));
		let Some(now) = redrawn.then(|| restore(app)).flatten() else {
			end(app);
			return;
		};
		saw(app, now);
	}
	if !app.ui.contains(menu) {
		// Let go while its text was being redrawn, nothing offered the menu.
		if !app.ui.input().dragging_handle() {
			show(app, pane);
		}
		return;
	}
	place(app);
}

/// Whether something is over all of `area` (window px) of transcript `main`:
/// of the points tried there none is the transcript's, whatever covers it (a
/// sheet or its scrim, the drawer's). The menu's own `layer` covers nothing.
fn covered(ui: &Document, main: NodeId, layer: NodeId, area: Rect) -> bool {
	if area.is_empty() {
		return false;
	}
	let mut over = false;
	for y in [0.5, 0.1, 0.9, 0.3, 0.7] {
		for x in [0.5, 0.2, 0.8] {
			let Some(hit) = ui.hit_test(area.x + area.w * x, area.y + area.h * y) else {
				continue;
			};
			if ui.inclusive_ancestors(hit).any(|n| n == main) {
				return false;
			}
			over |= !ui.inclusive_ancestors(hit).any(|n| n == layer)
				&& !ui.ancestors(main).any(|n| n == hit);
		}
	}
	over
}

/// The part of pane `pane`'s grid in the window and above the composer, which
/// covers the end of the view.
fn view(app: &Tern, pane: u64) -> Option<Rect> {
	let grid = app.stage.grid(&app.ui, pane)?;
	let ui = &app.ui;
	let mut view = ui.rect_now(grid.root()).raw();
	let dock = ui.rect_now(grid.dock()).raw();
	if dock.h > 0.0 {
		view.h = view.h.min(dock.y - view.y);
	}
	Some(view.intersect(&Rect::from_origin_size(Vec2::ZERO, ui.viewport)))
}

/// Puts the menu's band over the selected lines in sight: the menu goes above
/// them, below where there is no room, else at the top of them.
fn place(app: &mut Tern) {
	let Some(over) = &mut app.phone_ui.chat_select else {
		return;
	};
	let (pane, anchor) = (over.pane, over.anchor);
	let lines =
		ends(&app.ui).and_then(|ends| Lines::at(&mut over.lines, &app.ui, over.held.el, ends));
	let Some((root, dock)) = app
		.stage
		.grid(&app.ui, pane)
		.map(|grid| (grid.root(), grid.dock()))
	else {
		return;
	};
	let Some((lines, first)) = lines else {
		app.ui.add_class(anchor, "gone");
		return;
	};
	// Under a layer over part of the chat (a toast) no menu shows either.
	let main = ends(&app.ui)
		.and_then(|(at, _)| app.ui.parent(at.node))
		.and_then(|el| app.ui.closest(el, ".sf-main"));
	let hidden = main
		.zip(app.ui.parent(anchor))
		.zip(view(app, pane))
		.is_some_and(|((main, layer), view)| covered(&app.ui, main, layer, view.intersect(&lines)));
	let ui = &mut app.ui;
	let view = ui.rect_now(root).raw();
	let dock = ui.rect_now(dock).raw();
	// The composer covers the end of the view.
	let floor = if dock.h > 0.0 {
		dock.y.min(view.bottom())
	} else {
		view.bottom()
	};
	let (mut top, bottom) = (lines.y.max(view.y), lines.bottom().min(floor));
	let out = hidden || top >= bottom;
	ui.toggle_class(anchor, "gone", out);
	if out {
		return;
	}
	let above = lines.y - view.y >= ROOM;
	let below = !above && floor - lines.bottom() >= ROOM;
	ui.toggle_class(anchor, "below", below);
	ui.toggle_class(anchor, "inside", !above && !below);
	if !above && !below && lines.y >= view.y {
		// Under the first line, clear of the start's handle.
		top = (top + first).min(bottom);
	}
	let zoom = ui.zoom_of(root).at_least(0.01).factor();
	ui.set_style(
		anchor,
		InlineStyle::new()
			.with(P::Top, (top - view.y) / zoom)
			.with(P::Height, (bottom - top) / zoom),
	);
}

/// Shows the menu over the text selected in pane `pane`.
fn show(app: &mut Tern, pane: u64) {
	term_select::close(app);
	close(app);
	let Some(seen) = ends(&app.ui) else {
		return;
	};
	let Some((surface, held)) = held(app, pane, seen.0.node) else {
		return;
	};
	let Some(root) = app
		.stage
		.grid(&app.ui, pane)
		.map(stencil_termview::Grid::root)
	else {
		return;
	};
	let (mut anchor, mut menu, mut page) = (NodeId::default(), NodeId::default(), NodeId::default());
	// Presses on it leave the selection and the keys where they are.
	let layer = ui!(retain &mut app.ui, root =>
		<div class="tv-tsel chat on" data-preserve-focus=""
			on:pointerdown={|_, ev| {
				ev.stop();
				if ev.button == PointerButton::Secondary {
					ev.prevent();
				}
			}}>
			<div ref={&mut anchor} class="tv-tsel-anchor">
				<div ref={&mut menu} class="ts-menu">
					<div class="ts-pill" role="menu" aria-label={tr!("phone.term_select.edit")}
						on:pointerdown={|_, ev| ev.keep_focus()}>
						<div ref={&mut page} class="ts-page"/>
					</div>
				</div>
			</div>
		</div>
	);
	term_select::item(app, page, &tr!("phone.term_select.copy"), "ts-copy", move |app| {
		if super::keys::copy(app, pane) {
			touch::haptic(app, Haptic::Success);
		}
		end(app);
	});
	let label = tr!("phone.chat_select.select_paragraph");
	term_select::item(app, page, &label, "ts-paragraph", |app| app.ui.select_paragraphs());
	let message = held.el;
	let label = tr!("phone.chat_select.select_message");
	term_select::item(app, page, &label, "ts-message", move |app| app.ui.select_all_in(message));
	term_select::item(app, page, &tr!("phone.term_select.more_actions"), "ts-more", more);
	app.ui
		.observe_size(menu, |ui, menu, _| term_select::fit(ui, menu));
	let main = app.ui.closest(held.el, ".sf-main");
	if let Some(main) = main {
		let item = app.ui.item_index(main, held.el);
		app.ui.pin_item(main, item);
	}
	let span = span(app, pane, surface, &held, seen);
	app.phone_ui.chat_select =
		Some(Over { pane, layer, anchor, menu, held, main, surface, seen, span, lines: None });
	place(app);
	let body = app.ui.body();
	app.ui.set_state(body, Shown { layer, anchor });
}

/// ⋯: the message's hold menu, with what there is to do with the selected
/// text first.
fn more(app: &mut Tern) {
	let Some((from, to)) = ends(&app.ui) else {
		return;
	};
	let Some((pane, surface)) = over(app).map(|over| (over.pane, over.surface)) else {
		return;
	};
	let actions = actions(app, pane, from.node, to.node);
	end(app);
	let Tern { ui, stage, .. } = app;
	if let Some(view) = stage
		.surfaces_only_mut(pane)
		.and_then(|views| views.view_mut(surface))
	{
		view.hold_selected(ui, from.node, actions);
	}
	app.render();
}

/// A row of the hold menu that runs `run`.
fn action(icon: Icon, label: Cow<'_, str>, run: impl Fn(&mut Tern) + 'static) -> Action {
	let run = Rc::new(run);
	Action {
		icon,
		label: label.into_owned(),
		run: Rc::new(move |doc| {
			let run = Rc::clone(&run);
			super::defer(doc, move |app| run(app));
		}),
	}
}

/// What there is to do with the text selected in pane `pane` between nodes
/// `from` and `to`, as it is now: the menu it is offered in ends the selection.
fn actions(app: &Tern, pane: u64, from: NodeId, to: NodeId) -> Vec<Action> {
	let mut out = Vec::new();
	if let Some(quoted) = super::composer::reply_quote(app, pane) {
		out.push(action(Icon::TextQuote, tr!("phone.term_select.quote"), move |app| {
			bring_out(app, pane);
			super::composer::reply(app, pane, &quoted);
			type_in(app);
		}));
	}
	let text = super::read::selection(app, pane).unwrap_or_default();
	if aside_draft(app, pane).is_some() {
		let text = text.clone();
		out.push(action(Icon::Message, tr!("phone.chat_select.ask_aside"), move |app| {
			bring_out(app, pane);
			ask_aside(app, pane, &text);
		}));
	}
	if let Some(url) = stencil_termview::link_at(&app.ui, from)
		.filter(|url| stencil_termview::link_at(&app.ui, to).as_ref() == Some(url))
	{
		let link = url.clone();
		out.push(action(Icon::Open, tr!("phone.path_preview.open_link"), move |app| {
			super::open_url(app, pane, &link, Modifiers::default());
		}));
		out.push(action(Icon::Copy, tr!("phone.path_preview.copy_link"), move |app| {
			app.ui.copy(url.clone());
		}));
	}
	// Find searches a running program's own pane or a lost host's text, no
	// tmux pane's overlay.
	if app
		.session
		.pane(pane)
		.is_some_and(|p| p.navigable().is_some())
	{
		let query = find_query(app, pane).unwrap_or_default();
		out.push(action(Icon::Search, tr!("phone.term_actions.find"), move |app| {
			bring_out(app, pane);
			super::find::open(app);
			super::find::set_query(app, &query);
		}));
	}
	if term_select::SHARES {
		let at = over(app).map_or_default(|over| app.ui.rect_now(over.menu).raw());
		out.push(action(Icon::Share, tr!("phone.term_select.share"), move |app| {
			let data = ShareData { text: Some(text.clone()), ..ShareData::default() };
			app.system.share(data, at);
		}));
	}
	out
}

/// What Find looks for: the first line selected in pane `pane`, as the node
/// it is in has it. Markdown is searched by its source, which differs from
/// the text drawn where the selection crosses markup.
fn find_query(app: &Tern, pane: u64) -> Option<String> {
	let term = terminal(app, pane)?;
	let (_, parts) = app.stage.surfaces(pane)?.selection(&app.ui, term)?;
	parts
		.iter()
		.flat_map(|part| part.text.lines())
		.find(|line| !line.trim().is_empty())
		.map(str::to_owned)
}

/// The draft Ask Aside adds to: that of the surface pane `pane`'s keys edit,
/// which [`super::surface::Views::redraft`] writes to (a subagent's chat, not
/// the session it stands in for). `None` when that surface does not answer
/// `/btw` (omp's do) or has no composer that takes a draft from here.
fn aside_draft(app: &Tern, pane: u64) -> Option<tern_surface::Draft> {
	let term = app.session.term_or_mirror(pane)?;
	let key = term.with_screen_summary(|s| s.editing_id)?;
	let surface = term
		.screen()
		.surfaces()
		.get(key)
		.filter(|s| s.speaks_omp())?;
	app.stage.surfaces(pane)?.view(key)?.draft(&app.ui, surface)
}

/// Turns pane `pane`'s draft into a `/btw` question about `text`, unsent: the
/// quote goes ahead of what was typed, which stays, caret included.
fn ask_aside(app: &mut Tern, pane: u64, text: &str) {
	let Some(draft) = aside_draft(app, pane) else {
		return;
	};
	let (text, kept, cursor) = aside(&draft.text, draft.cursor, &super::composer::quote(text));
	let Tern { ui, session, stage, .. } = app;
	let told = session
		.term_or_mirror_mut(pane)
		.zip(stage.surfaces_only_mut(pane))
		.is_some_and(|(term, views)| views.redraft(ui, term, &draft.node, &text, kept, cursor));
	if told {
		let wake = app.session.settings.hibernate.wake_on_type;
		super::composer::keep_draft(app, pane, wake);
	}
	type_in(app);
}

/// Draft `typed` with its caret at byte `cursor` as a `/btw` question under
/// `quoted`, how many bytes at its end are the draft's own, and its caret. One
/// that is a `/btw` already takes the quote after the command.
fn aside(typed: &str, cursor: usize, quoted: &str) -> (String, usize, usize) {
	let question = typed
		.strip_prefix("/btw")
		.filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
		.map_or(typed, str::trim_start);
	let kept = cursor.saturating_sub(typed.len() - question.len());
	let text = format!("/btw {quoted}{question}");
	let cursor = text.len() - question.len() + kept;
	(text, question.len(), cursor)
}

/// Unfolds the composer over the keyboard.
fn type_in(app: &mut Tern) {
	super::softkeys::resume(app, true);
	super::stage::focus_grid(app);
	app.render();
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_aside_keeps_the_typed_draft_and_caret_after_the_quote() {
		let quoted = super::super::composer::quote("one\ntwo");
		let at = |typed: &str, cursor| {
			let (text, _, cursor) = aside(typed, cursor, &quoted);
			(text[..cursor].to_owned(), text[cursor..].to_owned())
		};
		let head = "/btw > one\n> two\n\n";
		assert_eq!(at("", 0), (head.to_owned(), String::new()));
		assert_eq!(at("fix this", 3), (format!("{head}fix"), String::from(" this")));
		assert_eq!(at("/btw why", 8), (format!("{head}why"), String::new()));
		assert_eq!(at("/btw why", 2), (head.to_owned(), String::from("why")));
		assert_eq!(at("/btwx", 5), (format!("{head}/btwx"), String::new()));
	}

	/// A layout that leaves the selection as it was measures none of it again,
	/// scrolled or not; one that moves it does.
	#[test]
	fn a_selection_is_measured_again_only_once_it_moved() {
		use std::{cell::Cell, rc::Rc};

		use stencil_ui::{Tag, input::PaintedText};

		/// Text drawn over all of its element; counts how often it is measured.
		struct Block(NodeId, Rc<Cell<u32>>);
		impl PaintedText for Block {
			fn end(&self) -> usize {
				9
			}

			fn offset_at(&self, _: &Document, _: Vec2) -> usize {
				0
			}

			fn word(&self, at: usize) -> (usize, usize) {
				(at, at)
			}

			fn line(&self, _: usize) -> (usize, usize) {
				(0, 9)
			}

			fn text(&self, _: usize, _: usize) -> String {
				String::new()
			}

			fn rects(&self, doc: &Document) -> Vec<Rect> {
				self.1.set(self.1.get() + 1);
				vec![doc.rect_now(self.0).raw()]
			}

			fn show(&self, _: &mut Document, _: Option<(usize, usize)>) {}
		}

		let mut ui = Document::new();
		ui.set_viewport(400.0, 300.0, 1.0);
		let body = ui.body();
		let mut div = |parent: NodeId, style: &str| {
			let el = ui.create(Tag::Div);
			ui.set_style(el, style);
			ui.append(parent, el);
			el
		};
		let list = div(body, "height:200px; overflow:auto");
		let el = div(list, "");
		let block = div(el, "height:900px");
		let beside = div(list, "height:40px");
		let count = Rc::new(Cell::new(0));
		ui.set_painted_text(block, Some(Rc::new(Block(block, Rc::clone(&count)))));
		ui.update(0.0);
		let ends = |ui: &Document, to| (TextPos::new(ui, block, 0), TextPos::new(ui, block, to));
		let mut last = None;
		let mut measure = |ui: &mut Document, to| {
			let (anchor, focus) = ends(ui, to);
			ui.select_text(anchor, focus);
			ui.update(0.0);
			let (area, _) = Lines::at(&mut last, ui, el, ends(ui, to)).expect("drawn");
			assert_eq!(area, ui.rect_now(block).raw(), "where the text is");
			count.get()
		};
		assert_eq!(measure(&mut ui, 5), 1);
		ui.set_style(beside, "height:90px");
		assert_eq!(measure(&mut ui, 5), 1, "a layout beside it");
		ui.set_scroll(list, 0.0, 120.0);
		assert_eq!(measure(&mut ui, 5), 1, "scrolled");
		assert_eq!(measure(&mut ui, 7), 2, "another end");
		ui.set_style(block, "height:700px");
		assert_eq!(measure(&mut ui, 7), 3, "laid out anew");
	}
}

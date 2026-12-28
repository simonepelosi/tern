//! Scroll areas (`docs/src/elements/layout.md`).
//!
//! `scroll` is a box that scrolls its children inside its `max.h` (or the
//! height a parent gives it) instead of cutting them, with kit's shared
//! overlay scrollbar ([`stencil_kit::Scrollbar`], `.kit-bar`).
//!
//! - `variant: "bar"` (default): the thumb shows while the user scrolls the
//!   view (not for the program's `scroll` op), when the pointer comes in and
//!   once when it first has something to scroll, then fades; hovering or
//!   dragging raises the floating glass platter. `bar: "always"` keeps it
//!   showing.
//! - `variant: "fade"`: the edges where content continues fade out, and a "N
//!   more ↓" chip counts the children wholly below the fold; a click on it
//!   scrolls a page down.
//! - `stick: "end"` (either variant): pinned to the end while content grows
//!   (logs, chats, a streaming `text append` into the last child) until the
//!   user scrolls up from it; then a floating "↓ N new" pill counts the
//!   children not seen yet and jumps back, pinning again. Scrolling back to the
//!   end pins again too. A fold the user opens in it also lets go, so its head
//!   stays put; once the fold has settled, the view pins again if its end is in
//!   view ([`hold`], [`release`]).
//!
//! The scroller is an inner element: the common `max.h` clip
//! (`.sf-clip { overflow: hidden }`) bounds the node's own element, which
//! the view inside fills and scrolls, so the clip never cuts what scrolls,
//! and `.scroll` keeps the clip's fade (`.sf-clipped`) off.
//!
//! DOM: `div.sf-scroll[.fade][.stick][.can][.always]` holding
//! `div.sf-scroll-view` (the children's slot; `role=log` when stuck),
//! `div.kit-bar(aria-hidden)`,
//! `button.sf-scroll-more` and `div.sf-scroll-dock > button.sf-scroll-jump`.
//!
//! Everything here is the viewer's, so an inert surface scrolls the same.
//! The program scrolls the view with the `scroll` op (`["scroll", id,
//! "end"]` pins it again). With `report: true` a listening surface sends it
//! `scroll` once the view rests: the offset, the view's size and the
//! content's, in CSS px (load older messages near the top, say).

use std::rc::Rc;

use serde_json::{Value, json};
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_kit::{Scrollbar, ScrollbarHandle};
use stencil_term::Node;
use stencil_ui::{Document, EventKind, NodeId, PointerButton, ScrollBehavior, Tag, TimerId};
use tern_icons::Icon;

use crate::{
	kinds::chips,
	props::Props,
	view::{self, Cx, FitWhen, Mounted, Pass, State},
};

/// How far short of its end (window px) a view still counts as at its end.
const SLACK: f32 = 4.0;

/// The share of the view one click on the "more" chip scrolls.
const PAGE: f32 = 0.85;

/// How long a `report` view rests before it sends `scroll` (ms).
const SETTLE_MS: f64 = 120.0;

/// A drawn `scroll` node.
struct Scroll {
	/// The scroller: the children's slot.
	view:    NodeId,
	/// Shared overlay scrollbar attached to [`Self::view`].
	bar:     ScrollbarHandle,
	/// The "N more" chip (`fade`).
	more:    NodeId,
	/// Its count and words.
	more_n:  NodeId,
	more_w:  NodeId,
	/// The "↓ N new" pill (`stick: "end"`).
	jump:    NodeId,
	/// Its count and words.
	jump_n:  NodeId,
	jump_w:  NodeId,
	/// `variant: "fade"`.
	fade:    bool,
	/// The words a count names (`noun`): one, many.
	noun:    Option<(String, String)>,
	/// The noun changed: the labels are written again.
	relabel: bool,
	/// Pinning: the end stuck to and who has seen what.
	pin:     Pin,
	/// The `pinned` prop last drawn.
	pinned:  Option<bool>,
	/// What was last written, so unchanged refreshes write nothing.
	shown:   Shown,
	/// `report: true`: the program hears where the view rests.
	report:  bool,
	/// The rest that sends `scroll`, while the view moves.
	settle:  Option<TimerId>,
}

/// The parts of the drawing last written.
#[derive(Default, PartialEq)]
struct Shown {
	/// The view has something to scroll.
	can:  bool,
	/// Children wholly below the fold (`fade` without `stick`), when the
	/// view has more below.
	more: Option<usize>,
	/// Children not seen yet, while unpinned (`stick`).
	new:  Option<usize>,
}

/// How a `stick: "end"` view keeps to its end.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Follow {
	/// Let go: the user scrolled up from it.
	#[default]
	Free,
	/// Pinned: following the end.
	Pinned,
	/// Pinned again by the pill, gliding there.
	Jumping,
}

/// The pin of a `stick: "end"` view, and the children its viewer has seen.
#[derive(Default)]
struct Pin {
	/// `stick: "end"`.
	stick:  bool,
	/// Whether it follows the end.
	follow: Follow,
	/// The scroll offset last seen (window px).
	top:    f32,
	/// Where a jump's glide is heading (window px).
	glide:  f32,
	/// While unpinned: the ids of the children that have been in view.
	seen:   HashSet<String>,
	/// Just unpinned from following the end: every child drawn so far
	/// counts as seen.
	caught: bool,
	/// A fold the user opened in it settles: the end does not pin yet
	/// ([`hold`]).
	held:   bool,
}

impl Pin {
	/// Takes the view's offset `top` of `max`: the end pins (when stuck),
	/// a move up from the last offset unpins. Growth below, which leaves
	/// the offset where it was, keeps the pin.
	fn moved(&mut self, top: f32, max: f32) {
		if top >= max - SLACK {
			if self.stick && !self.held {
				self.follow = Follow::Pinned;
			}
		} else if top < self.top - 0.5 && self.follow != Follow::Free {
			self.follow = Follow::Free;
			self.caught = true;
		}
		self.top = top;
	}

	/// Whether children are being counted as seen or new: unpinned from
	/// the end it sticks to.
	const fn counting(&self) -> bool {
		self.stick && matches!(self.follow, Follow::Free)
	}
}

/// Builds or patches a `scroll` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	if pass.first {
		build(cx, node.id(), m);
	}
	let p = Props(node.props());
	let el = m.el;
	let ui = &mut *cx.ui;
	let Some(s) = m.state.as_mut().and_then(|s| s.downcast_mut::<Scroll>()) else {
		return;
	};
	s.fade = p.str("variant") == Some("fade");
	s.report = p.bool("report") == Some(true);
	let stick = p.str("stick") == Some("end");
	if stick != s.pin.stick {
		s.pin.stick = stick;
		s.pin.follow = if stick { Follow::Pinned } else { Follow::Free };
		s.pin.seen.clear();
	}
	// The program's pin wins when it changes from what was last drawn.
	let pinned = p.bool("pinned");
	if pinned != s.pinned {
		s.pinned = pinned;
		if stick && let Some(on) = pinned {
			// Let go after following the end, the children so far were
			// seen; opened unpinned, those below the fold were not.
			s.pin.caught = !on && s.pin.follow != Follow::Free && !pass.first;
			s.pin.follow = if on { Follow::Pinned } else { Follow::Free };
			s.pin.seen.clear();
		}
	}
	let noun = noun(p.get("noun"));
	if noun != s.noun {
		s.noun = noun;
		s.relabel = true;
	}
	let always = p.str("bar") == Some("always");
	ui.toggle_class(el, "fade", s.fade);
	ui.toggle_class(el, "stick", stick);
	ui.toggle_class(el, "always", always);
	s.bar.set_always(ui, always);
	if stick {
		ui.set_attr(s.view, "role", "log");
	} else {
		ui.remove_attr(s.view, "role");
	}
	let gap = p
		.str("gap")
		.filter(|g| matches!(*g, "xs" | "sm" | "md" | "lg"))
		.unwrap_or("none");
	for g in ["none", "xs", "sm", "md", "lg"] {
		ui.toggle_class(s.view, &format!("gap-{g}"), g == gap);
	}
}

/// The singular and plural `noun` names: a string (plural with an `s`) or
/// a `[one, many]` pair.
fn noun(value: Option<&Value>) -> Option<(String, String)> {
	match value? {
		Value::String(one) if !one.is_empty() => Some((one.clone(), format!("{one}s"))),
		Value::Array(pair) => {
			let (one, many) = (pair.first()?.as_str()?, pair.get(1)?.as_str()?);
			Some((one.to_owned(), many.to_owned()))
		},
		_ => None,
	}
}

/// Mounts the view, the bar, the chip and the pill, and hooks the pointer.
fn build(cx: &mut Cx<'_>, id: &str, m: &mut Mounted) {
	let el = m.el;
	let ui = &mut *cx.ui;
	ui.add_class(el, "scroll");
	let view = div(ui, el, "sf-scroll-view");
	let bar = Scrollbar::attach(ui, el, view);
	let more = ui.create(Tag::Button);
	ui.add_class(more, "sf-scroll-more");
	ui.set_attr(more, "title", tr!("scroll.scroll_down"));
	ui.append(el, more);
	let more_n = span(ui, more, "n");
	let more_w = span(ui, more, "w");
	chips::append_icon(ui, more, Icon::ArrowDown);
	let dock = div(ui, el, "sf-scroll-dock");
	let jump = ui.create(Tag::Button);
	ui.add_class(jump, "sf-scroll-jump");
	ui.set_attr(jump, "title", tr!("scroll.jump_to_latest"));
	ui.append(dock, jump);
	chips::append_icon(ui, jump, Icon::ArrowDown);
	let jump_n = span(ui, jump, "n");
	let jump_w = span(ui, jump, "w");
	for b in [more, jump] {
		ui.set_attr(b, "aria-hidden", "true");
		ui.set_attr(b, "tabindex", "-1");
	}
	m.slot = Some(view);
	m.state = Some(Box::new(Scroll {
		view,
		bar,
		more,
		more_n,
		more_w,
		jump,
		jump_n,
		jump_w,
		fade: false,
		noun: None,
		relabel: false,
		pin: Pin::default(),
		pinned: None,
		shown: Shown::default(),
		report: false,
		settle: None,
	}));
	m.fit = Some(FitWhen { resize: true, box_size: true, ..FitWhen::default() });
	hook(cx, id, view, more, jump);
}

/// Hooks scrolling and the chip and pill clicks of node `id` (the overlay
/// scrollbar itself is driven by [`Scrollbar`]).
fn hook(cx: &mut Cx<'_>, id: &str, view: NodeId, more: NodeId, jump: NodeId) {
	let key = id.to_owned();
	let rc = Rc::downgrade(cx.rc);
	cx.on(view, EventKind::Scroll, move |st: &mut State, ui, ev| {
		if ev.target != view {
			return;
		}
		let listens = st.host.listens;
		let Some(m) = st.nodes.get_mut(&key) else {
			return;
		};
		let Some(s) = scroll_of(m) else {
			return;
		};
		if ev.anchored {
			// Content changed above and the offset followed it: what shows
			// did not move, so it is not the user's scroll.
			s.pin.top = ui.node(view).scroll[1];
		} else {
			// The user scrolls: where they go decides again.
			s.pin.held = false;
		}
		refresh(ui, m);
		// The program hears where the view rests, once per stretch of
		// scrolling.
		if !ev.anchored
			&& listens
			&& let Some(s) = scroll_of(m)
			&& s.report
			&& let Some(rc) = rc.upgrade()
		{
			if let Some(timer) = s.settle.take() {
				ui.cancel_timer_for(view, timer);
			}
			let key = key.clone();
			s.settle = Some(view::after(ui, view, &rc, SETTLE_MS, move |st, ui| report(st, ui, &key)));
		}
	});
	for button in [more, jump] {
		cx.on(button, EventKind::PointerDown, |_: &mut State, _ui, ev| {
			if ev.button == PointerButton::Primary {
				ev.keep_focus();
			}
		});
	}
	let key = id.to_owned();
	cx.on(more, EventKind::Click, move |st: &mut State, ui, ev| {
		ev.stop();
		if !st.nodes.contains_key(&key) {
			return;
		}
		let top = ui.node(view).scroll[1];
		let page = ui.client_size(view).h * PAGE;
		ui.scroll_to(view, 0.0, top + page, ScrollBehavior::Smooth);
	});
	let key = id.to_owned();
	cx.on(jump, EventKind::Click, move |st: &mut State, ui, ev| {
		ev.stop();
		let Some(m) = st.nodes.get_mut(&key) else {
			return;
		};
		let Some(s) = scroll_of(m) else {
			return;
		};
		s.pin.follow = Follow::Jumping;
		s.pin.glide = -1.0;
		s.pin.seen.clear();
		// Pinned again: the pill goes at once and [`refresh`] takes the
		// view to the end (gliding there, following what arrives meanwhile).
		refresh(ui, m);
	});
}

/// Sends `scroll` for node `id`: where its view rests, its size and its
/// content's, in CSS px.
fn report(st: &mut State, ui: &Document, id: &str) {
	let z = st.zoom.max(0.01);
	let Some(s) = st.nodes.get_mut(id).and_then(scroll_of) else {
		return;
	};
	s.settle = None;
	if !st.host.listens {
		return;
	}
	let view = s.view;
	let at = ui.node(view).scroll;
	let (client, size) = (ui.client_size(view), ui.scroll_size(view));
	let px = |v: f32| (v / z).round() as i64;
	st.event(json!({
		"ev": "scroll",
		"id": id,
		"value": {
			"top": px(at[1]),
			"left": px(at[0]),
			"view": { "w": px(client.w), "h": px(client.h) },
			"content": { "w": px(size.w), "h": px(size.h) },
		},
	}));
}

/// Notes that the program's `scroll` op moved `m`'s view (when `m` is a
/// `scroll` node), so the Scroll event it queued leaves the thumb hidden.
pub(crate) fn program_scrolled(ui: &mut Document, m: &mut Mounted) {
	if let Some(s) = scroll_of(m) {
		s.bar.set_quiet(ui);
	}
}

/// The `scroll` state of `m`.
fn scroll_of(m: &mut Mounted) -> Option<&mut Scroll> {
	m.state.as_mut()?.downcast_mut::<Scroll>()
}

/// Unpins the view of `m` where it is for a fold the user opens in it, until
/// [`release`]; false when it does not follow its end.
pub(crate) fn hold(ui: &mut Document, m: &mut Mounted) -> bool {
	let Some(s) = scroll_of(m).filter(|s| s.pin.stick && s.pin.follow != Follow::Free) else {
		return false;
	};
	if s.pin.follow == Follow::Jumping {
		let top = ui.node(s.view).scroll[1];
		ui.set_scroll(s.view, 0.0, top);
	}
	s.pin.follow = Follow::Free;
	s.pin.caught = true;
	s.pin.held = true;
	true
}

/// The fold `m` was unpinned for ([`hold`]) has settled: its end pins again
/// if it is in view.
pub(crate) fn release(ui: &mut Document, m: &mut Mounted) {
	if let Some(s) = scroll_of(m) {
		s.pin.held = false;
		refresh(ui, m);
	}
}

/// Pins the view of `m` to its end while stuck there, then syncs the shared
/// scrollbar, the fades, the chip and the pill for where it is. Layout is up
/// to date.
fn refresh(ui: &mut Document, m: &mut Mounted) {
	let el = m.el;
	let Some(s) = scroll_of(m) else {
		return;
	};
	let view = s.view;
	let mut top = ui.node(view).scroll[1];
	let max = ui.max_scroll(view)[1];
	s.pin.moved(top, max);
	if s.pin.stick && s.pin.follow != Follow::Free && top < max - SLACK {
		if s.pin.follow == Follow::Jumping {
			// A jump back glides to the end, on to where it moved.
			if (max - s.pin.glide).abs() > 0.5 {
				s.pin.glide = max;
				ui.scroll_to(view, 0.0, max, ScrollBehavior::Smooth);
			}
		} else {
			ui.set_scroll(view, 0.0, max);
			top = max;
		}
		s.pin.top = top;
	}
	let client = ui.client_size(view).h;
	let bottom = top + client;
	let can = max > 0.5;
	let down = top < max - SLACK;
	ui.toggle_class(view, "up", top > 0.5);
	ui.toggle_class(view, "down", down);
	s.bar.sync_flash(ui);
	// The drawn children (by their `data-id`; a hidden one has no box, a
	// leaving one no id) wholly below the fold, and those of them not seen
	// yet while unpinned; the others count as seen.
	let counting = s.pin.counting();
	if !counting {
		s.pin.seen.clear();
	}
	let (mut below, mut new) = (0, 0);
	for &kid in ui.children(view) {
		let Some(id) = ui.attr(kid, "data-id").and_then(|v| v.text()) else {
			continue;
		};
		if !ui.node(kid).layout().has_box {
			continue;
		}
		if s.pin.caught || ui.offset_in(kid, view)[1] < bottom - 0.5 {
			if counting && !s.pin.seen.contains(&*id) {
				s.pin.seen.insert(id.into_owned());
			}
		} else {
			below += 1;
			if counting && !s.pin.seen.contains(&*id) {
				new += 1;
			}
		}
	}
	s.pin.caught = false;
	let more = (s.fade && !s.pin.stick && down).then_some(below);
	let new = counting.then_some(new);
	let shown = Shown { can, more, new };
	if shown == s.shown && !s.relabel {
		return;
	}
	ui.toggle_class(el, "can", can);
	if more != s.shown.more || s.relabel {
		label_more(ui, s, more);
	}
	if new != s.shown.new || s.relabel {
		label_new(ui, s, new);
	}
	s.relabel = false;
	s.shown = shown;
}

/// Draws the "N more" chip for `more` children below the fold (`None`:
/// hidden).
fn label_more(ui: &mut Document, s: &Scroll, more: Option<usize>) {
	ui.toggle_class(s.more, "on", more.is_some());
	let Some(n) = more else {
		ui.set_attr(s.more, "aria-hidden", "true");
		return;
	};
	ui.remove_attr(s.more, "aria-hidden");
	// Content runs on inside the children in view: no count to give.
	ui.toggle_class(s.more, "bare", n == 0);
	let words = if n == 0 {
		tr!("scroll.more_bare").into_owned()
	} else {
		match &s.noun {
			Some((one, many)) => tr!("scroll.more_noun", count = n, singular = one, plural = many),
			None => tr!("scroll.more").into_owned(),
		}
	};
	ui.set_text(s.more_n, &if n == 0 { String::new() } else { n.to_string() });
	ui.set_text(s.more_w, &words);
	let label = if n == 0 {
		tr!("scroll.more_below_scroll_down").into_owned()
	} else {
		tr!("scroll.more_below_count", count = n, items = words.as_str())
	};
	ui.set_attr(s.more, "aria-label", label);
}

/// Draws the "↓ N new" pill for `new` unseen children while unpinned
/// (`None`: hidden; `0`: the arrow alone).
fn label_new(ui: &mut Document, s: &Scroll, new: Option<usize>) {
	ui.toggle_class(s.jump, "on", new.is_some());
	let Some(n) = new else {
		ui.set_attr(s.jump, "aria-hidden", "true");
		return;
	};
	ui.remove_attr(s.jump, "aria-hidden");
	ui.toggle_class(s.jump, "bare", n == 0);
	let words = match &s.noun {
		Some((one, many)) => tr!("scroll.new_noun", count = n, singular = one, plural = many),
		None => tr!("scroll.new").into_owned(),
	};
	let label = if n == 0 {
		tr!("scroll.jump_to_latest").into_owned()
	} else {
		tr!("scroll.new_count", count = n, items = words.as_str())
	};
	ui.set_text(s.jump_n, &if n == 0 { String::new() } else { n.to_string() });
	ui.set_text(s.jump_w, if n == 0 { "" } else { &words });
	ui.set_attr(s.jump, "aria-label", label);
}

/// Pins a stuck view to its end and redraws its bar, fades, chip and pill
/// after the level's fits are laid out (children growing, a resize).
pub fn settle(cx: &mut Cx<'_>, m: &mut Mounted) {
	refresh(cx.ui, m);
}

/// A `div.<class>` appended to `parent`.
fn div(ui: &mut Document, parent: NodeId, class: &str) -> NodeId {
	let el = ui.create(Tag::Div);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// A `span.<class>` appended to `parent`.
fn span(ui: &mut Document, parent: NodeId, class: &str) -> NodeId {
	let el = ui.create(Tag::Span);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

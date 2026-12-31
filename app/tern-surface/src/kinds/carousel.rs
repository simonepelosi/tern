//! `carousel` (`docs/src/elements/data.md`): the node's children are slides,
//! one shown at a time.
//!
//! Variants (`variant`):
//! - `peek` (default): the current slide with the next one peeking in at the
//!   right edge, a `2 / 5` counter over the slide and a caption row under it
//!   (the slide's `title`, else its `alt`) with small previous/next buttons.
//! - `arrows`: round arrow buttons over the slide's edges, page dots below.
//! - `strip`: a filmstrip of thumbnails under the slide (an `image` slide's own
//!   blob, scaled; any other slide a generic tile), the current one ringed.
//!
//! DOM: `div.sf-carousel[data-variant] > div.sf-carousel-stage >
//! [div.sf-carousel-view > div.sf-carousel-track > div.sf-carousel-slide*
//! (each holding one child; `.on` the current, `.peek` the next),
//! button.sf-carousel-arrow.prev, button.sf-carousel-arrow.next,
//! span.sf-carousel-count] + div.sf-carousel-foot > [span.sf-carousel-cap,
//! span.sf-carousel-nav > button.sf-carousel-step.prev/.next] +
//! div.sf-carousel-dots > button.sf-carousel-dot* + div.sf-carousel-strip >
//! button.sf-carousel-thumb*`. The variant's sheet shows its parts. The
//! track slides by `--sf-carousel-i` (a transition); `h` sets the slides'
//! height (`--sf-carousel-h`).
//!
//! Navigation is local and immediate: the arrows, the caption row's buttons,
//! a dot, a thumbnail, a click on the peeking slide or a horizontal
//! two-finger swipe moves the current slide at once and the program hears
//! `change {value: index}`. A later change of the `index` prop wins over the
//! local position. `loop` wraps past either end; without it the ends stop
//! (their buttons disabled). Inert surfaces draw but never move.

use serde_json::json;
use stencil_i18n::tr;
use stencil_term::{Kind, Node, surface::Derived};
use stencil_ui::{
	Document, Event, EventKind, NodeId, ScrollPhase, SwipeDirection, Tag, css::Length,
};
use tern_icons::Icon;

use crate::{
	kinds::{chips, media},
	props::{Extent, Props},
	view::{Cx, Mounted, Pass, State},
};

/// Corner radius of a strip thumbnail's picture (px): the tile's `--r-ctl`.
const THUMB_RADIUS: f32 = 8.0;

/// A look (`variant`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Variant {
	/// The next slide peeks in; counter and caption.
	#[default]
	Peek,
	/// Arrow buttons over the slide, dots below.
	Arrows,
	/// A filmstrip of thumbnails below.
	Strip,
}

impl Variant {
	/// The `variant` prop (`peek` for anything unknown).
	fn of(p: Props<'_>) -> Self {
		match p.str("variant") {
			Some("arrows") => Self::Arrows,
			Some("strip") => Self::Strip,
			_ => Self::Peek,
		}
	}

	/// Its `data-variant`.
	const fn name(self) -> &'static str {
		match self {
			Self::Peek => "peek",
			Self::Arrows => "arrows",
			Self::Strip => "strip",
		}
	}
}

/// One drawn slide: its holder, page dot and strip tile.
struct Slide {
	/// `div.sf-carousel-slide`, the child's slot.
	el:   NodeId,
	/// `button.sf-carousel-dot`.
	dot:  NodeId,
	/// `button.sf-carousel-thumb`.
	tile: NodeId,
	/// The tile's generic icon (shown until a thumbnail's pixels land).
	icon: Option<Icon>,
}

/// A drawn carousel.
#[derive(Default)]
struct Carousel {
	/// The node's element (`.at-end` on the last slide).
	root:   Option<NodeId>,
	/// The stage (slides, arrows, counter).
	stage:  Option<NodeId>,
	/// Clips the track; carries `--sf-carousel-pull` while a swipe follows
	/// the fingers.
	view:   Option<NodeId>,
	/// Moves sideways to show the current slide.
	track:  Option<NodeId>,
	/// The arrow buttons over the slide.
	arrows: Option<(NodeId, NodeId)>,
	/// The `2 / 5` counter.
	count:  Option<NodeId>,
	/// The caption row.
	foot:   Option<NodeId>,
	/// The caption.
	cap:    Option<NodeId>,
	/// The caption row's previous/next buttons.
	steps:  Option<(NodeId, NodeId)>,
	/// The page dots' row.
	dots:   Option<NodeId>,
	/// The filmstrip.
	strip:  Option<NodeId>,
	/// The slides drawn, in order.
	slides: Vec<Slide>,
	/// Each slide's caption (`title`, else `alt`; may be empty).
	titles: Vec<String>,
	/// `loop`.
	looped: bool,
	/// The `index` prop last drawn.
	prop:   Option<usize>,
	/// Where the user moved to, until the program changes `index`.
	local:  Option<usize>,
	/// The slide shown.
	shown:  usize,
	/// Only follow a swipe that this stage claimed on Began.
	held:   bool,
	/// The strip's mounted thumbnail keys ([`media::thumb`]).
	thumbs: Vec<String>,
	/// Props epoch last drawn.
	props:  Derived<()>,
}

/// Where a navigation goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum To {
	/// The previous slide.
	Prev,
	/// The next slide.
	Next,
	/// Slide `n`.
	At(usize),
}

/// Builds or patches a `carousel` (see the module docs). Runs on every
/// change below it: it places the slides.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let id = node.id().to_owned();
	let el = m.el;
	if pass.first {
		build(cx, el, &id, m.state::<Carousel>());
	}
	let p = Props(node.props());
	let variant = Variant::of(p);
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let c = m.state::<Carousel>();
		if force {
			c.props.clear();
		}
		if c.props.get(epoch).is_none() {
			c.props.set(epoch, ());
			true
		} else {
			false
		}
	};
	if props_due {
		cx.ui.set_attr(el, "data-variant", variant.name());
		let c = m.state::<Carousel>();
		if let Some(stage) = c.stage {
			set_height(cx.ui, stage, p);
		}
	}
	let doc = cx.doc();
	let ids: Vec<&str> = node.children().iter().map(|c| &**c).collect();
	let n = ids.len();
	let c = m.state::<Carousel>();
	// One holder, dot and tile per slide.
	while c.slides.len() > n {
		if let Some(s) = c.slides.pop() {
			for part in [s.el, s.dot, s.tile] {
				cx.ui.remove(part);
			}
		}
	}
	while c.slides.len() < n {
		let i = c.slides.len();
		let s = slide(cx, c, &id, i);
		c.slides.push(s);
	}
	let mut kids = Vec::with_capacity(n);
	c.titles.clear();
	let mut thumbs = Vec::new();
	for (i, kid) in ids.iter().enumerate() {
		kids.extend(cx.place_children(c.slides[i].el, std::slice::from_ref(kid)));
		let child = doc.get(kid);
		let cp = child.map(|ch| Props(ch.props()));
		let title = cp.and_then(|cp| cp.str("title").or_else(|| cp.str("alt")));
		c.titles.push(title.unwrap_or_default().to_owned());
		let picture = child.filter(|ch| ch.kind() == Kind::Image);
		let blob = picture
			.and_then(|ch| Props(ch.props()).str("blob"))
			.filter(|b| !b.is_empty());
		let s = &mut c.slides[i];
		cx.ui.set_attr(s.dot, "aria-label", dot_label(i, title));
		cx.ui.set_attr(s.tile, "aria-label", dot_label(i, title));
		let icon = Some(if picture.is_some() {
			Icon::Image
		} else {
			Icon::Doc
		});
		if s.icon != icon {
			if let Some(ph) = cx.ui.children(s.tile).first().copied() {
				chips::set_icon(cx.ui, ph, icon);
			}
			s.icon = icon;
		}
		if variant == Variant::Strip
			&& let Some(blob) = blob
		{
			// Keyed by position: a tile is one host for good.
			let key = format!("{id}#thumb{i}");
			media::thumb(cx, &key, s.tile, Some(blob), THUMB_RADIUS);
			thumbs.push(key);
		}
	}
	for old in std::mem::take(&mut c.thumbs) {
		if !thumbs.contains(&old) {
			media::thumb_release(cx.ui, cx.st, &old);
		}
	}
	c.thumbs = thumbs;
	// The program's change of `index` wins over the user's moves.
	let prop = p.count("index").unwrap_or(0);
	if c.prop.is_some_and(|old| old != prop) {
		c.local = None;
	}
	c.prop = Some(prop);
	c.looped = p.flag("loop");
	c.shown = c.local.unwrap_or(prop).min(n.saturating_sub(1));
	draw(cx.ui, c);
	m.kids = kids;
}

/// The `h` prop as a CSS length: px for a number, `"10lines"`/`"40ch"` in
/// the surface's metrics.
fn set_height(ui: &mut Document, stage: NodeId, p: Props<'_>) {
	let mut style = ui.style(stage);
	match p.get("h").and_then(Extent::parse) {
		Some(Extent::Fraction(px)) if px > 0.0 => {
			style
				.clear_var("--sf-extent")
				.var("--sf-carousel-h", Length::from(px));
		},
		Some(h @ (Extent::Ch(_) | Extent::Lines(_))) => {
			let value = h.bind(&mut style);
			style.var("--sf-carousel-h", value);
		},
		_ => {
			style.clear_var("--sf-extent").clear_var("--sf-carousel-h");
		},
	}
}

/// What a slide's dot and tile are called.
fn dot_label(i: usize, title: Option<&str>) -> String {
	title.filter(|t| !t.is_empty()).map_or_else(
		|| tr!("carousel.slide", number = i + 1),
		|t| tr!("carousel.slide_named", number = i + 1, title = t),
	)
}

/// Builds the parts every variant draws from (the sheet shows the variant's).
fn build(cx: &mut Cx<'_>, el: NodeId, id: &str, c: &mut Carousel) {
	let ui = &mut *cx.ui;
	ui.set_attr(el, "role", "region");
	ui.set_attr(el, "aria-roledescription", "carousel");
	let stage = ui.create(Tag::Div);
	ui.add_class(stage, "sf-carousel-stage");
	ui.append(el, stage);
	let view = ui.create(Tag::Div);
	ui.add_class(view, "sf-carousel-view");
	ui.append(stage, view);
	let track = ui.create(Tag::Div);
	ui.add_class(track, "sf-carousel-track");
	ui.set_attr(track, "aria-live", "polite");
	ui.append(view, track);
	let arrow = |ui: &mut Document, class: &str, label: std::borrow::Cow<'static, str>| {
		let b = ui.create(Tag::Button);
		ui.add_class(b, "sf-carousel-arrow");
		ui.add_class(b, class);
		ui.set_attr(b, "aria-label", label.clone());
		ui.set_attr(b, "title", label);
		chips::append_icon(ui, b, Icon::ChevR);
		ui.append(stage, b);
		b
	};
	let prev = arrow(ui, "prev", tr!("carousel.previous_slide"));
	let next = arrow(ui, "next", tr!("carousel.next_slide"));
	let count = ui.create(Tag::Span);
	ui.add_class(count, "sf-carousel-count");
	ui.set_attr(count, "aria-hidden", "true");
	ui.append(stage, count);
	let foot = ui.create(Tag::Div);
	ui.add_class(foot, "sf-carousel-foot");
	ui.append(el, foot);
	let cap = ui.create(Tag::Span);
	ui.add_class(cap, "sf-carousel-cap");
	ui.append(foot, cap);
	let nav = ui.create(Tag::Span);
	ui.add_class(nav, "sf-carousel-nav");
	ui.append(foot, nav);
	let step = |ui: &mut Document, class: &str, label: std::borrow::Cow<'static, str>| {
		let b = ui.create(Tag::Button);
		ui.add_class(b, "sf-carousel-step");
		ui.add_class(b, class);
		ui.set_attr(b, "aria-label", label.clone());
		ui.set_attr(b, "title", label);
		chips::append_icon(ui, b, Icon::ChevR);
		ui.append(nav, b);
		b
	};
	let step_prev = step(ui, "prev", tr!("carousel.previous_slide"));
	let step_next = step(ui, "next", tr!("carousel.next_slide"));
	let dots = ui.create(Tag::Div);
	ui.add_class(dots, "sf-carousel-dots");
	ui.set_attr(dots, "role", "group");
	ui.set_attr(dots, "aria-label", tr!("carousel.slides"));
	ui.append(el, dots);
	let strip = ui.create(Tag::Div);
	ui.add_class(strip, "sf-carousel-strip");
	ui.set_attr(strip, "role", "group");
	ui.set_attr(strip, "aria-label", tr!("carousel.slides"));
	ui.append(el, strip);
	for (button, to) in
		[(prev, To::Prev), (next, To::Next), (step_prev, To::Prev), (step_next, To::Next)]
	{
		let id = id.to_owned();
		cx.on(button, EventKind::Click, move |st, ui, ev| {
			ev.stop();
			go(st, ui, &id, to);
		});
	}
	let key = id.to_owned();
	cx.on(stage, EventKind::Swipe, move |st, ui, ev| swipe(st, ui, &key, ev));
	*c = Carousel {
		root: Some(el),
		stage: Some(stage),
		view: Some(view),
		track: Some(track),
		arrows: Some((prev, next)),
		count: Some(count),
		foot: Some(foot),
		cap: Some(cap),
		steps: Some((step_prev, step_next)),
		dots: Some(dots),
		strip: Some(strip),
		..Carousel::default()
	};
}

/// Creates slide `i`'s holder, dot and tile, wired to move there.
fn slide(cx: &mut Cx<'_>, c: &Carousel, id: &str, i: usize) -> Slide {
	let ui = &mut *cx.ui;
	let el = ui.create(Tag::Div);
	ui.add_class(el, "sf-carousel-slide");
	ui.set_attr(el, "role", "group");
	ui.set_attr(el, "aria-roledescription", "slide");
	if let Some(track) = c.track {
		ui.append(track, el);
	}
	let dot = ui.create(Tag::Button);
	ui.add_class(dot, "sf-carousel-dot");
	if let Some(dots) = c.dots {
		ui.append(dots, dot);
	}
	let tile = ui.create(Tag::Button);
	ui.add_class(tile, "sf-carousel-thumb");
	let ph = ui.create(Tag::Span);
	ui.add_class(ph, "sf-carousel-ph");
	ui.set_attr(ph, "aria-hidden", "true");
	ui.append(tile, ph);
	if let Some(strip) = c.strip {
		ui.append(strip, tile);
	}
	for button in [dot, tile] {
		let id = id.to_owned();
		cx.on(button, EventKind::Click, move |st, ui, ev| {
			ev.stop();
			go(st, ui, &id, To::At(i));
		});
	}
	// A click on a slide that is not the current one (the peeking one)
	// brings it in; the current slide's clicks are its content's.
	let key = id.to_owned();
	cx.on(el, EventKind::Click, move |st, ui, ev| {
		let current = st
			.nodes
			.get(&key)
			.and_then(|m| m.get::<Carousel>())
			.is_some_and(|c| c.shown == i);
		if !current {
			ev.stop();
			go(st, ui, &key, To::At(i));
		}
	});
	Slide { el, dot, tile, icon: None }
}

/// The slide `to` names from `at` among `n`, wrapping when `looped`; `None`
/// past an end without `loop`, or for no slide.
const fn target(to: To, at: usize, n: usize, looped: bool) -> Option<usize> {
	if n == 0 {
		return None;
	}
	match to {
		To::Next if at + 1 < n => Some(at + 1),
		To::Next if looped => Some(0),
		To::Prev if at > 0 => Some(at - 1),
		To::Prev if looped => Some(n - 1),
		To::At(i) if i < n => Some(i),
		_ => None,
	}
}

/// Moves carousel `id` as the user asked: at once, remembered until the
/// program changes `index`, and `change` for the program. Nothing on an
/// inert surface, past an end without `loop`, or to the slide shown. Whether
/// it moved.
fn go(st: &mut State, ui: &mut Document, id: &str, to: To) -> bool {
	if !st.host.listens {
		return false;
	}
	let Some(c) = st
		.nodes
		.get_mut(id)
		.and_then(|m| m.state.as_mut())
		.and_then(|s| s.downcast_mut::<Carousel>())
	else {
		return false;
	};
	let Some(next) = target(to, c.shown, c.slides.len(), c.looped).filter(|&n| n != c.shown) else {
		return false;
	};
	c.local = Some(next);
	c.shown = next;
	draw(ui, c);
	st.event(json!({ "ev": "change", "id": id, "value": next }));
	st.dirty = true;
	true
}

/// How far a swipe's full progress pulls the track, in slides.
const PULL: f32 = 0.4;

/// A trackpad swipe over the stage: a horizontal one that can move is
/// claimed when offered, the track follows the fingers while it goes, and
/// it moves a slide when the fingers lift (a discrete swipe arrives as a
/// lone `Ended`, claimed when it moves one) or springs back when canceled.
fn swipe(st: &mut State, ui: &mut Document, id: &str, ev: &mut Event) {
	let (to, sign) = match ev.swipe {
		Some(SwipeDirection::Left) => (To::Next, 1.0),
		Some(SwipeDirection::Right) => (To::Prev, -1.0),
		_ => return,
	};
	let Some(c) = st
		.nodes
		.get_mut(id)
		.and_then(|m| m.state.as_mut())
		.and_then(|s| s.downcast_mut::<Carousel>())
	else {
		return;
	};
	let (view, track) = (c.view, c.track);
	// A parent can claim a swipe we declined. Its later phases still
	// bubble through the stage. Only a discrete finger swipe skips Began.
	if ev.phase == ScrollPhase::Began || ev.discrete_swipe {
		c.held = st.host.listens && target(to, c.shown, c.slides.len(), c.looped).is_some();
	}
	if !c.held {
		return;
	}
	if matches!(ev.phase, ScrollPhase::Ended | ScrollPhase::Canceled) {
		c.held = false;
	}
	let follow = |ui: &mut Document, pull: Option<f32>| {
		if let (Some(view), Some(track)) = (view, track) {
			match pull {
				Some(pull) => {
					ui.style(view).var("--sf-carousel-pull", pull);
				},
				None => {
					ui.style(view).clear_var("--sf-carousel-pull");
				},
			}
			ui.toggle_class(track, "drag", pull.is_some());
		}
	};
	match ev.phase {
		ScrollPhase::Began => {
			ev.prevent();
			ev.stop();
			follow(ui, Some(0.0));
		},
		ScrollPhase::Changed => {
			ev.stop();
			follow(ui, Some(sign * PULL * ev.progress.clamp(0.0, 1.0)));
		},
		ScrollPhase::Ended => {
			ev.stop();
			follow(ui, None);
			if go(st, ui, id, to) {
				ev.prevent();
			}
		},
		ScrollPhase::Canceled => {
			ev.stop();
			follow(ui, None);
		},
		ScrollPhase::None => {},
	}
}

/// Draws the current slide: the track's offset, the slides', dots' and
/// tiles' states, the counter, the caption and the buttons at the ends.
fn draw(ui: &mut Document, c: &Carousel) {
	let n = c.slides.len();
	let at = c.shown;
	// On the last slide `peek` lines it up with the right edge and the
	// previous one peeks in from the left.
	let end = n > 1 && at + 1 == n;
	if let Some(root) = c.root {
		ui.toggle_class(root, "at-end", end);
	}
	if let Some(track) = c.track {
		ui.style(track).var("--sf-carousel-i", at);
	}
	for (i, s) in c.slides.iter().enumerate() {
		let on = i == at;
		ui.toggle_class(s.el, "on", on);
		ui.toggle_class(s.el, "peek", i == at + 1 || (end && i + 1 == at));
		ui.set_attr(s.el, "aria-label", tr!("carousel.position", number = i + 1, total = n));
		ui.set_attr(s.el, "aria-hidden", if on { "false" } else { "true" });
		for part in [s.dot, s.tile] {
			ui.toggle_class(part, "on", on);
			if on {
				ui.set_attr(part, "aria-current", "true");
			} else {
				ui.remove_attr(part, "aria-current");
			}
		}
	}
	if let Some(count) = c.count {
		ui.set_text(count, &format!("{} / {n}", at + 1));
		ui.toggle_class(count, "sf-hidden", n < 2);
	}
	let title = c.titles.get(at).map_or("", String::as_str);
	if let Some(cap) = c.cap {
		ui.set_text(cap, title);
	}
	if let Some(foot) = c.foot {
		ui.toggle_class(foot, "solo", n < 2);
	}
	let can_prev = target(To::Prev, at, n, c.looped).is_some_and(|i| i != at);
	let can_next = target(To::Next, at, n, c.looped).is_some_and(|i| i != at);
	for (prev, next) in [c.arrows, c.steps].into_iter().flatten() {
		for (b, can) in [(prev, can_prev), (next, can_next)] {
			ui.set_attr(b, "disabled", !can);
			ui.set_attr(b, "aria-disabled", if can { "false" } else { "true" });
		}
	}
	for row in [c.dots, c.strip].into_iter().flatten() {
		ui.toggle_class(row, "sf-hidden", n < 2);
	}
}

/// Lets go of the strip's thumbnails.
pub fn unmount(ui: &mut Document, st: &mut State, m: &Mounted) {
	if let Some(c) = m.get::<Carousel>() {
		for key in &c.thumbs {
			media::thumb_release(ui, st, key);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{To, target};

	#[test]
	fn ends_stop_or_wrap() {
		assert_eq!(target(To::Next, 2, 3, false), None);
		assert_eq!(target(To::Next, 2, 3, true), Some(0));
		assert_eq!(target(To::Prev, 0, 3, false), None);
		assert_eq!(target(To::Prev, 0, 3, true), Some(2));
		assert_eq!(target(To::At(5), 0, 3, false), None);
		assert_eq!(target(To::Next, 0, 0, true), None);
	}
}

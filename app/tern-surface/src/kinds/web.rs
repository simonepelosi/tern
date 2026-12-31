//! The `web` kind (`docs/src/elements/data.md`): the page at `url`, live in
//! the transcript.
//!
//! The node owns a web view ([`stencil_webview::WebDocument`]) on its page
//! element: the page keeps its data in a store of its own that is never
//! written to disk ([`WebProfile::Private`]) and runs apart from the app
//! ([`WebDocument::set_web_isolated`]), since its address is one a program
//! chose. No web view exists until the node first shows in its clip
//! viewport (its fit, [`FitWhen::scroll`]): a transcript resumed with pages
//! far up its scrollback starts none of them, and a copy of a view
//! ([`crate::View::mount_copy`]) never does.
//!
//! **Passive until clicked.** The page element ignores the pointer
//! (`pointer-events: none`), so the wheel over it scrolls the transcript and
//! a click lands on the frame around it, which gives the page the keyboard
//! ([`WebDocument::web_focus`], `.focused`: a ring, and the page takes the
//! pointer and the wheel). The host hands the keyboard back
//! ([`crate::View::blur_web`], Escape: the page's web view leaves a plain
//! Escape to the app, [`WebDocument::set_web_escapes`]); so does a press
//! elsewhere in the view, the pane losing focus, or the page reporting it
//! lost the keyboard.
//!
//! **Idle.** [`IDLE_MS`] after it loaded or last lost the keyboard, an
//! unfocused page goes idle: it is asked for a still
//! ([`WebDocument::web_snapshot`]), which the node keeps and draws in the
//! page's box, and its web view is removed, so its browser engine shuts
//! down. Where no still comes within [`STILL_WAIT_MS`] (a host that takes
//! none) the placeholder card stands in: a page icon, the title, the host
//! and `tr!("web.click_to_load`"). A click brings the page back at the address
//! it last showed, with the keyboard. A focused page never idles. A page that
//! fails to load ([`WebEvent::Failed`]) shows the card with the message.
//!
//! **A screen anew.** When the document is read again from a snapshot (a
//! window whose link fell behind or came back) the view starts over, but the
//! pages do not: each keeps its element, and with it its web view or its
//! still, for the node drawn again to take in ([`carry`]).
//!
//! **Size.** The frame is as wide as the node's column and takes its height
//! from a 16:10 box, at most 60% of the window's. `w` and `h` are CSS
//! lengths as an `<img>` tag writes them ([`Length::parse`]; a number is
//! px): one alone keeps the other on 16:10, both give that box; never wider
//! than the column.
//!
//! **Above it.** A web view draws over everything the document draws, so
//! whatever paints over it covers the page with its still (the window's
//! driver does, [`stencil_webview::WebSlot::covered`]); what the view itself
//! floats over `main` — the dock's children, the layer's — are native holes
//! while a page is live ([`stencil_ui::Document::set_native_hole`]), so the
//! page stays live around them.
//!
//! DOM: `div.sf-web[.live][.still][.failed][.focused][.none] >
//! div.sf-web-box[.fit][.tall] > (img.sf-web-sizer + div.sf-web-page >
//! (div.sf-web-card > (icon + .sf-web-card-t + .sf-web-card-h +
//! .sf-web-card-n) + div.sf-web-still))`, then the caption `div.sf-web-cap >
//! (span.sf-web-title + span.sf-web-host + span.sf-web-err +
//! button.sf-web-visit)`: the page's title (the one it reported, else
//! `title`, else its host), its host, a failure's message and Visit, which
//! opens the address shown ([`Output::Open`]). `.none`: `url` is no
//! `http(s)` or `file` address, and only the caption shows.
//!
//! **Where.** A program on another machine ([`crate::Env::web`]) has its
//! pages load `file:` and `localhost` addresses from there.

use std::{cell::RefCell, rc::Rc};

use serde_json::Value;
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::browser::Page;
use stencil_markdown::{Length, LengthUnit};
use stencil_math::Size;
use stencil_term::{Kind, Node};
use stencil_ui::{
	Document, EventKind, ImageKey, InlineStyle, Modifiers, NodeId, PaintCx, Painted, PointerButton,
	Tag, TimerId, css::Property as P, gfx,
};
use stencil_webview::{WebAddresses, WebDocument as _, WebEvent, WebProfile};
use tern_icons::Icon;

use crate::{
	Output,
	kinds::chips,
	props::Props,
	view::{self, Cx, FitWhen, Mounted, Pass, Resources, State},
};

/// How long an unfocused page stays live after it loaded or lost the
/// keyboard (ms of document time).
pub const IDLE_MS: f64 = 30_000.0;

/// How long an idle page's still may take to arrive (ms of document time):
/// past it the web view goes anyway and the placeholder card stands in.
pub const STILL_WAIT_MS: f64 = 1_000.0;

/// The sizer's natural size: 16:10, wider than any column, so its width is
/// the frame's and its height follows.
const RATIO: Size = Size::new(1600.0, 1000.0);

/// Where a `web` node's page is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
	/// No web view: the placeholder card shows, or the page's last still.
	#[default]
	Off,
	/// Its web view shows the page.
	Live,
	/// Idle: a still was asked for, and the web view goes once it arrives
	/// or the wait is over.
	Capturing,
}

/// What a node's timer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
	/// The unfocused page goes idle.
	Idle,
	/// The still arrived, or the wait for it is over: the web view goes.
	Rest,
}

/// The elements of a drawn `web` node.
#[derive(Clone, Copy)]
struct Els {
	/// `div.sf-web`: the node's element.
	root:      NodeId,
	/// `div.sf-web-box`: the frame, sized by the sizer.
	frame:     NodeId,
	/// `img.sf-web-sizer`.
	sizer:     NodeId,
	/// The page's own.
	page:      PageEls,
	/// The caption's title.
	cap_title: NodeId,
	/// The caption's host.
	cap_host:  NodeId,
	/// The caption's failure message.
	cap_err:   NodeId,
}

/// A page's elements, which go with the page when its view starts over
/// ([`carry`]).
#[derive(Clone, Copy)]
struct PageEls {
	/// `div.sf-web-page`: the web view's element.
	page:       NodeId,
	/// The card's title.
	card_title: NodeId,
	/// The card's host.
	card_host:  NodeId,
	/// The card's note.
	card_note:  NodeId,
	/// `div.sf-web-still`: where the kept still draws.
	still:      NodeId,
}

/// A drawn `web` node.
#[derive(Default)]
struct Web {
	/// The node's id.
	id:      String,
	/// Its elements, once built.
	els:     Option<Els>,
	/// The `url` prop drawn.
	url:     String,
	/// The `title` prop drawn.
	title:   String,
	/// The page: the address it shows, what it reported.
	page:    Page,
	/// Where the page is.
	phase:   Phase,
	/// The page went idle or failed: only a click loads it again.
	resting: bool,
	/// The page has the keyboard.
	focused: bool,
	/// A page finished loading since it started: a navigation failing
	/// later leaves it showing.
	shown:   bool,
	/// The pending deadline.
	timer:   Option<TimerId>,
	/// The page's last still, the node's to remove: its image and device
	/// pixel size.
	still:   Option<(ImageKey, [u32; 2])>,
}

impl Web {
	/// What the page is called: the title it reported, else the `title`
	/// prop, else `host`.
	fn name<'a>(&'a self, host: &'a str) -> &'a str {
		if !self.page.title.is_empty() {
			&self.page.title
		} else if !self.title.is_empty() {
			&self.title
		} else {
			host
		}
	}
}

/// A page whose node's element went while the node stays in the document
/// (a block out of `main`'s window): what the node drawn again starts
/// from.
struct Parked {
	/// The `url` prop the page belonged to: another one starts afresh.
	prop:    String,
	/// The address it last showed.
	url:     String,
	/// The title it last reported.
	title:   String,
	/// Why it failed, if it did.
	error:   Option<String>,
	/// It was idle or failed: it stays a card until clicked.
	resting: bool,
}

/// A view's `web` nodes ([`State`]).
#[derive(Default)]
pub struct Webs {
	/// The drawn `web` nodes' ids.
	mounted: HashSet<String>,
	/// The ids of the ones with a web view.
	live:    Vec<String>,
	/// The one whose page has the keyboard.
	focused: Option<String>,
	/// Pages whose element went, by node id ([`Parked`]).
	parked:  HashMap<String, Parked>,
	/// Pages of the view this one started over from, their page elements
	/// detached, by node id ([`carry`]).
	carried: HashMap<String, Web>,
	/// Nodes in view while the pane is not shown: they start once it is.
	waiting: Vec<String>,
	/// The elements marked as native holes over the live pages.
	holes:   Vec<NodeId>,
	/// [`crate::Env::focused`] as last synced.
	pane:    bool,
	/// [`crate::Env::web`] as last synced.
	route:   Option<WebAddresses>,
}

/// What changing a page's state needs beside the node's own.
struct Ctl<'a> {
	/// The DOM.
	ui:      &'a mut Document,
	/// The view's pages.
	webs:    &'a mut Webs,
	/// The view's regions (`main`, `dock`, `layer`).
	regions: [NodeId; 3],
	/// The shared state, for deadlines.
	rc:      &'a Rc<RefCell<State>>,
}

/// The display size a `web` node asks for, as styles of its frame and
/// sizer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Sizes {
	/// The frame's `width`; `None`: the column's.
	width:  Option<String>,
	/// The sizer's `height`; `None`: 16:10 of the width, at most 60% of the
	/// window.
	height: Option<String>,
}

impl Sizes {
	/// The sizes props `w` and `h` ask for: lengths that do not read, and
	/// zero, ask for nothing.
	fn of(w: Option<&Value>, h: Option<&Value>) -> Self {
		Self {
			width:  length(w).map(|len| css(len, false)),
			height: length(h).map(|len| css(len, true)),
		}
	}

	/// Whether only the height is given: the frame is as wide as 16:10
	/// makes it (`.fit`).
	const fn fits(&self) -> bool {
		self.width.is_none() && self.height.is_some()
	}
}

/// The length prop `value` gives: a string as an `<img>` tag's `width`
/// reads ([`Length::parse`]), or a number of px; `None` for anything else
/// and for zero.
fn length(value: Option<&Value>) -> Option<Length> {
	let len = match value? {
		Value::String(text) => Length::parse(text)?,
		// As its digits read: a number is px, a negative one nothing.
		Value::Number(n) => Length::parse(&n.to_string())?,
		_ => return None,
	};
	(len.value > 0.0).then_some(len)
}

/// `len` as CSS writes it; a percent `height` is of the window's height
/// (`vh`), as a column has no height to take one of.
fn css(len: Length, height: bool) -> String {
	let unit = match len.unit {
		LengthUnit::Percent if height => LengthUnit::Vh,
		unit => unit,
	};
	format!("{}{}", len.value, unit.suffix())
}

/// Whether a web view may load `url`: an `http(s)` or `file` address.
fn loadable(url: &str) -> bool {
	let Some((scheme, rest)) = url.split_once("://") else {
		return false;
	};
	!rest.is_empty()
		&& ["http", "https", "file"]
			.iter()
			.any(|known| scheme.eq_ignore_ascii_case(known))
}

/// What the caption calls where `url` is: its host without `www.` (port
/// kept, credentials dropped), or a file's name.
fn host_of(url: &str) -> &str {
	let Some((scheme, rest)) = url.split_once("://") else {
		return "";
	};
	let path = rest.split(['?', '#']).next().unwrap_or_default();
	if scheme.eq_ignore_ascii_case("file") {
		return path
			.trim_end_matches('/')
			.rsplit('/')
			.next()
			.unwrap_or_default();
	}
	let host = path.split('/').next().unwrap_or_default();
	let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
	host.strip_prefix("www.").unwrap_or(host)
}

/// Draws the page's kept still ([`Web::still`]) over its box, anchored at
/// the top-left and scaled to cover it (the page element clips it).
struct Still {
	/// The image.
	key:  ImageKey,
	/// Its device pixel size.
	size: [u32; 2],
}

impl Painted for Still {
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		// Covering scales the still past the box.
		None
	}

	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(image) = cx.image(self.key) else {
			return;
		};
		let (w, h) = (self.size[0] as f32, self.size[1] as f32);
		if w <= 0.0 || h <= 0.0 {
			return;
		}
		let r = cx.content.raw();
		let cover = (r.w / w).max(r.h / h);
		let rect = gfx::Rect::from_origin_size(r.origin(), Size::new(w, h) * cover);
		cx.scene
			.image(rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
	}
}

/// Builds or patches a `web` node (see the module docs).
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let id = node.id();
	if pass.first {
		let carried = cx.st.resources.webs.carried.remove(id);
		let els = build(cx, id, m.el, carried.as_ref().and_then(|w| w.els).map(|els| els.page));
		m.fit = Some(FitWhen { scroll: true, ..FitWhen::default() });
		let w = m.state::<Web>();
		if let Some(carried) = carried {
			*w = carried;
		}
		id.clone_into(&mut w.id);
		w.els = Some(els);
		let State { resources: Resources { webs, .. }, regions, .. } = &mut *cx.st;
		webs.mounted.insert(id.to_owned());
		if w.phase != Phase::Off {
			go_on(w, &mut Ctl { ui: &mut *cx.ui, webs, regions: *regions, rc: cx.rc });
		}
	}
	let p = Props(node.props());
	let url = p.str("url").unwrap_or_default().trim();
	let title = p.str("title").unwrap_or_default().trim();
	let sizes = Sizes::of(p.get("w"), p.get("h"));
	let State { resources: Resources { webs, .. }, regions, .. } = &mut *cx.st;
	let mut c = Ctl { ui: &mut *cx.ui, webs, regions: *regions, rc: cx.rc };
	let w = m.state::<Web>();
	let Some(els) = w.els else {
		return;
	};
	title.clone_into(&mut w.title);
	if w.url != url {
		url.clone_into(&mut w.url);
		let parked = pass
			.first
			.then(|| c.webs.parked.remove(id))
			.flatten()
			.filter(|parked| parked.prop == url);
		match parked {
			Some(parked) => {
				w.page = Page {
					url: parked.url,
					title: parked.title,
					error: parked.error,
					..Page::default()
				};
				w.resting = parked.resting;
			},
			None => repoint(w, &mut c),
		}
	}
	let mut frame = InlineStyle::new();
	if let Some(width) = &sizes.width {
		frame = frame.with_text(P::Width, width);
	}
	c.ui.set_style(els.frame, frame);
	c.ui.toggle_class(els.frame, "fit", sizes.fits());
	c.ui.toggle_class(els.frame, "tall", sizes.height.is_some());
	let mut sizer = InlineStyle::new();
	if let Some(height) = &sizes.height {
		sizer = sizer.with_text(P::Height, height);
	}
	c.ui.set_style(els.sizer, sizer);
	show(w, c.ui);
}

/// Builds node `id`'s insides in `root` (see the module docs) around the page
/// element of `carried`, if any, and attaches its handlers: none on the page
/// element itself, which outlives the view they belong to ([`carry`]).
fn build(cx: &mut Cx<'_>, id: &str, root: NodeId, carried: Option<PageEls>) -> Els {
	let ui = &mut *cx.ui;
	let frame = part(ui, root, Tag::Div, "sf-web-box");
	ui.set_attr(frame, "role", "button");
	let sizer = part(ui, frame, Tag::Img, "sf-web-sizer");
	ui.set_attr(sizer, "aria-hidden", "true");
	ui.set_intrinsic(sizer, Some(RATIO));
	let page = carried.unwrap_or_else(|| build_page(ui));
	ui.append(frame, page.page);
	let cap = part(ui, root, Tag::Div, "sf-web-cap");
	let cap_title = part(ui, cap, Tag::Span, "sf-web-title");
	let cap_host = part(ui, cap, Tag::Span, "sf-web-host");
	let cap_err = part(ui, cap, Tag::Span, "sf-web-err");
	ui.set_attr(cap_err, "role", "status");
	let visit = part(ui, cap, Tag::Button, "sf-web-visit");
	ui.append_text(visit, &tr!("web.visit"));
	let arrow = part(ui, visit, Tag::Span, "sf-web-visit-ic");
	chips::append_icon(ui, arrow, Icon::Open);
	let (rc, node) = (Rc::clone(cx.rc), id.to_owned());
	cx.on(frame, EventKind::Click, move |st, ui, ev| {
		if ev.button != PointerButton::Primary {
			return;
		}
		ev.stop();
		press(st, ui, &rc, &node);
	});
	let (rc, node) = (Rc::clone(cx.rc), id.to_owned());
	cx.on(frame, EventKind::Native, move |st, ui, ev| {
		if let Some(event) = WebEvent::of(ev) {
			reported(st, ui, &rc, &node, event);
		}
	});
	let node = id.to_owned();
	cx.on(visit, EventKind::Click, move |st, _ui, ev| {
		ev.stop();
		let target = web_of(&mut st.nodes, &node).map(|w| w.page.url.clone());
		if let Some(target) = target.filter(|url| !url.is_empty()) {
			st.out.push(Output::Open { target, mods: ev.mods });
		}
	});
	Els { root, frame, sizer, page, cap_title, cap_host, cap_err }
}

/// A page's elements, detached, without handlers.
fn build_page(ui: &mut Document) -> PageEls {
	let page = ui.create(Tag::Div);
	ui.add_class(page, "sf-web-page");
	let card = part(ui, page, Tag::Div, "sf-web-card");
	let icon = part(ui, card, Tag::Span, "sf-web-card-ic");
	chips::append_icon(ui, icon, Icon::Globe);
	let card_title = part(ui, card, Tag::Div, "sf-web-card-t");
	let card_host = part(ui, card, Tag::Div, "sf-web-card-h");
	let card_note = part(ui, card, Tag::Div, "sf-web-card-n");
	let still = part(ui, page, Tag::Div, "sf-web-still");
	ui.set_attr(still, "aria-hidden", "true");
	PageEls { page, card_title, card_host, card_note, still }
}

/// A new `tag` element of class `class`, appended to `parent`.
fn part(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let el = ui.create(tag);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// Starts the node's page once it shows in its clip viewport (see the
/// module docs); nothing for a page already started, resting, without an
/// address a web view loads, or in a copy of a view.
pub fn fit(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted) {
	if cx.st.host.copy {
		return;
	}
	let Some(w) = m.state.as_mut().and_then(|s| s.downcast_mut::<Web>()) else {
		return;
	};
	let Some(els) = w.els else {
		return;
	};
	if w.phase != Phase::Off || w.resting || !loadable(&w.page.url) {
		return;
	}
	let seen = cx
		.ui
		.visible_part(els.page.page)
		.is_some_and(|[top, bottom]| bottom > top);
	if !seen {
		return;
	}
	let State { resources: Resources { webs, .. }, regions, .. } = &mut *cx.st;
	// A pane out of sight shows nothing: its pages start when it does.
	if !cx.env.visible {
		if !webs.waiting.iter().any(|id| id == node.id()) {
			webs.waiting.push(node.id().to_owned());
		}
		return;
	}
	let mut c = Ctl { ui: &mut *cx.ui, webs, regions: *regions, rc: cx.rc };
	start(w, &mut c);
	show(w, c.ui);
}

/// The view synced: a pane that lost its tab's focus takes the keyboard
/// back from its page, pages waiting for the pane to show start in the
/// next fit, the pages parked for nodes gone from the document are
/// forgotten, and what floats over the live pages is marked
/// ([`mark_holes`]).
pub(crate) fn sync(cx: &mut Cx<'_>) {
	let doc = cx.doc();
	let focused = cx.env.focused;
	let lost = std::mem::replace(&mut cx.st.resources.webs.pane, focused) && !focused;
	if cx.st.resources.webs.route.as_ref() != cx.env.web {
		cx.st.resources.webs.route = cx.env.web.cloned();
		reroute(cx.st, cx.ui);
	}
	let webs = &cx.st.resources.webs;
	if webs.mounted.is_empty() && webs.parked.is_empty() && webs.carried.is_empty() {
		return;
	}
	if lost {
		blur(cx.st, cx.ui, cx.rc);
	}
	let State { resources: Resources { webs, .. }, regions, refit, .. } = &mut *cx.st;
	if cx.env.visible {
		refit.append(&mut webs.waiting);
	}
	webs.parked.retain(|id, _| doc.get(id).is_some());
	for (_, w) in webs.carried.extract_if(|id, _| doc.get(id).is_none()) {
		drop_carried(cx.ui, w);
	}
	mark_holes(cx.ui, webs, *regions);
}

/// Takes the view's pages out of it as it starts over on `doc`, read anew
/// from a snapshot: those of the `web` nodes the program goes on with
/// ([`stencil_term::Document::born_in_snapshot`]) keep their elements, so
/// a live page never notices. The view mounted next takes them in as it
/// draws the nodes ([`render`]); what it leaves goes ([`settle`]).
pub(crate) fn carry(ui: &mut Document, st: &mut State, doc: &stencil_term::Document) -> Webs {
	let goes_on = |id: &str| {
		doc.get(id)
			.is_some_and(|node| node.kind() == Kind::Web && doc.born_in_snapshot(node))
	};
	let State { nodes, resources: Resources { webs, .. }, .. } = st;
	let mut carried: HashMap<String, Web> = webs.carried.extract_if(|id, _| goes_on(id)).collect();
	for m in nodes.values_mut() {
		if !m.get::<Web>().is_some_and(|w| goes_on(&w.id)) {
			continue;
		}
		let Some(Ok(w)) = m.state.take().map(|state| state.downcast::<Web>()) else {
			continue;
		};
		let mut w = *w;
		disarm(&mut w, ui);
		if let Some(els) = w.els {
			ui.lift(els.page.page);
		}
		carried.insert(w.id.clone(), w);
	}
	Webs {
		carried,
		parked: webs.parked.extract_if(|id, _| goes_on(id)).collect(),
		pane: webs.pane,
		route: webs.route.clone(),
		..Webs::default()
	}
}

/// The node of `w`, a live page carried over ([`carry`]), was drawn again:
/// the page is one of the view's, where it got to meanwhile, with its time
/// to go idle starting over. A pane that lost focus meanwhile takes the
/// keyboard back.
fn go_on(w: &mut Web, c: &mut Ctl<'_>) {
	let Some(els) = w.els else {
		return;
	};
	c.ui.set_web_addresses(els.page.page, c.webs.route.as_ref());
	if let Some(slot) = c.ui.web_slot(els.page.page) {
		w.page.url.clone_from(&slot.url);
		// Until the page reports its own, the title is the one it had.
		if !slot.title.is_empty() {
			w.page.title.clone_from(&slot.title);
		}
	}
	c.webs.live.push(w.id.clone());
	if w.focused {
		if c.webs.pane {
			c.webs.focused = Some(w.id.clone());
		} else {
			unfocus(w, c, true);
		}
	}
	match w.phase {
		Phase::Live if !w.focused => arm(w, c, IDLE_MS, Due::Idle),
		Phase::Capturing => arm(w, c, STILL_WAIT_MS, Due::Rest),
		Phase::Live | Phase::Off => {},
	}
	mark_holes(c.ui, c.webs, c.regions);
}

/// The view's fit settled, `main` filled: once it holds its window, the
/// pages carried over ([`carry`]) that no node took in are out of it, and
/// park as those scrolled away do.
pub(crate) fn settle(cx: &mut Cx<'_>) {
	if cx.st.resources.webs.carried.is_empty() || cx.ui.items_pending(cx.st.regions[0]) {
		return;
	}
	let webs = &mut cx.st.resources.webs;
	for (_, w) in std::mem::take(&mut webs.carried) {
		park(webs, &w);
		drop_carried(cx.ui, w);
	}
}

/// Removes a carried page no node takes in, with its elements.
fn drop_carried(ui: &mut Document, mut w: Web) {
	if let Some(els) = w.els {
		ui.unembed_web(els.page.page);
		keep(&mut w, ui, None);
		ui.discard(els.page.page);
	}
}

/// Whether one of the view's pages has the keyboard and shows: the keys are
/// its, not the program's.
pub(crate) fn focused(st: &State, ui: &Document) -> bool {
	st.resources
		.webs
		.focused
		.as_ref()
		.and_then(|id| st.nodes.get(id))
		.and_then(|m| m.get::<Web>())
		.and_then(|w| w.els)
		.is_some_and(|els| {
			ui.native_slot(els.page.page)
				.is_some_and(|slot| slot.keyboard)
		})
}

/// Points the view's live pages at the route it now has ([`Webs::route`]):
/// each loads its address afresh that way.
fn reroute(st: &State, ui: &mut Document) {
	let webs = &st.resources.webs;
	for id in &webs.live {
		if let Some(els) = st
			.nodes
			.get(id)
			.and_then(|m| m.get::<Web>())
			.and_then(|w| w.els)
		{
			ui.set_web_addresses(els.page.page, webs.route.as_ref());
		}
	}
}

/// Takes the keyboard back from the view's focused page; whether one had
/// it.
pub(crate) fn blur(st: &mut State, ui: &mut Document, rc: &Rc<RefCell<State>>) -> bool {
	let Some(id) = st.resources.webs.focused.take() else {
		return false;
	};
	let State { nodes, resources: Resources { webs, .. }, regions, .. } = st;
	let Some(w) = web_of(nodes, &id) else {
		return false;
	};
	let mut c = Ctl { ui, webs, regions: *regions, rc };
	unfocus(w, &mut c, true);
	show(w, c.ui);
	true
}

/// A press landed on `target` in one of the view's regions: outside the
/// focused page's frame, it takes the keyboard back from the page.
pub(crate) fn pressed(st: &mut State, ui: &mut Document, rc: &Rc<RefCell<State>>, target: NodeId) {
	let Some(frame) = st
		.resources
		.webs
		.focused
		.as_ref()
		.and_then(|id| st.nodes.get(id))
		.and_then(|m| m.get::<Web>())
		.and_then(|w| w.els)
		.map(|els| els.frame)
	else {
		return;
	};
	if !ui.inclusive_ancestors(target).any(|at| at == frame) {
		blur(st, ui, rc);
	}
}

/// Removes `m`'s web view, deadline and still as its element goes.
///
/// Nothing for a node that is no `web`. A node still in the document (`id`: a
/// block out of `main`'s window) parks its page for the element drawn
/// again.
pub fn unmount(ui: &mut Document, st: &mut State, id: Option<&str>, m: &mut Mounted) {
	let Some(w) = m.state.as_mut().and_then(|s| s.downcast_mut::<Web>()) else {
		return;
	};
	if id.is_some() {
		park(&mut st.resources.webs, w);
	} else {
		st.resources.webs.parked.remove(&w.id);
	}
	release(ui, &mut st.resources.webs, w);
	mark_holes(ui, &mut st.resources.webs, st.regions);
}

/// Parks `w`'s page for the element its node is drawn with again.
fn park(webs: &mut Webs, w: &Web) {
	webs.parked.insert(w.id.clone(), Parked {
		prop:    w.url.clone(),
		url:     w.page.url.clone(),
		title:   w.page.title.clone(),
		error:   w.page.error.clone(),
		resting: w.resting,
	});
}

/// Removes `m`'s web view, deadline and still as its whole view goes;
/// nothing for a node that is no `web`.
pub(crate) fn discard(ui: &mut Document, webs: &mut Webs, m: &mut Mounted) {
	if let Some(w) = m.state.as_mut().and_then(|s| s.downcast_mut::<Web>()) {
		release(ui, webs, w);
	}
}

/// The view's `web` nodes are gone ([`discard`]): forgets their parked
/// pages, removes those still carried and unmarks the holes marked for them.
pub(crate) fn clear(ui: &mut Document, webs: &mut Webs, regions: [NodeId; 3]) {
	for (_, w) in webs.carried.drain() {
		drop_carried(ui, w);
	}
	webs.parked.clear();
	webs.waiting.clear();
	webs.live.clear();
	mark_holes(ui, webs, regions);
}

/// Lets go of what `w` holds outside its element: its deadline, its web
/// view, its still and its place among the view's pages.
fn release(ui: &mut Document, webs: &mut Webs, w: &mut Web) {
	disarm(w, ui);
	if let Some(els) = w.els {
		ui.unembed_web(els.page.page);
		if let Some((key, _)) = w.still.take() {
			ui.release_image_for(els.page.page, key);
		}
	}
	w.phase = Phase::Off;
	w.focused = false;
	webs.mounted.remove(&w.id);
	webs.live.retain(|id| *id != w.id);
	webs.waiting.retain(|id| *id != w.id);
	if webs.focused.as_deref() == Some(w.id.as_str()) {
		webs.focused = None;
	}
}

/// Marks what the view floats over `main` (the elements under its `dock`
/// and `layer` regions) as native holes while a page is live, so a web
/// view scrolled under them does not cover them; unmarks them once none
/// is.
fn mark_holes(ui: &mut Document, webs: &mut Webs, regions: [NodeId; 3]) {
	let want: Vec<NodeId> = if webs.live.is_empty() {
		if webs.holes.is_empty() {
			return;
		}
		Vec::new()
	} else {
		if floating(ui, regions).eq(webs.holes.iter().copied()) {
			return;
		}
		floating(ui, regions).collect()
	};
	for old in std::mem::replace(&mut webs.holes, want) {
		if !webs.holes.contains(&old) && ui.contains(old) {
			ui.set_native_hole(old, false);
		}
	}
	for &el in &webs.holes {
		ui.set_native_hole(el, true);
	}
}

/// The elements a view floats over its `main`: the children of its `dock`
/// and `layer` regions.
fn floating(ui: &Document, regions: [NodeId; 3]) -> impl Iterator<Item = NodeId> + '_ {
	let [_, dock, layer] = regions;
	[dock, layer]
		.into_iter()
		.filter(move |&region| ui.contains(region))
		.flat_map(move |region| ui.children(region).iter().copied())
}

/// Node `id`'s `web` state among `nodes`.
fn web_of<'a>(nodes: &'a mut view::Nodes, id: &str) -> Option<&'a mut Web> {
	nodes.get_mut(id)?.state.as_mut()?.downcast_mut()
}

/// A click on node `id`'s frame: its page takes the keyboard, loading
/// first when it rests (idle, failed) or is still to start.
fn press(st: &mut State, ui: &mut Document, rc: &Rc<RefCell<State>>, id: &str) {
	if st.host.copy {
		return;
	}
	if st
		.resources
		.webs
		.focused
		.as_deref()
		.is_some_and(|other| other != id)
	{
		blur(st, ui, rc);
	}
	let State { nodes, resources: Resources { webs, .. }, regions, .. } = st;
	let Some(w) = web_of(nodes, id) else {
		return;
	};
	let mut c = Ctl { ui, webs, regions: *regions, rc };
	match w.phase {
		Phase::Off => {
			if !loadable(&w.page.url) {
				return;
			}
			start(w, &mut c);
		},
		// The still on its way is the slot's to keep or replace.
		Phase::Capturing => w.phase = Phase::Live,
		Phase::Live => {},
	}
	focus(w, &mut c);
	show(w, c.ui);
}

/// What node `id`'s page reported.
fn reported(
	st: &mut State,
	ui: &mut Document,
	rc: &Rc<RefCell<State>>,
	id: &str,
	event: &WebEvent,
) {
	let State { nodes, resources: Resources { webs, .. }, regions, out, .. } = st;
	let Some(w) = web_of(nodes, id) else {
		return;
	};
	let mut c = Ctl { ui, webs, regions: *regions, rc };
	match event {
		// Only a click on the frame gives a page the keyboard: one that
		// took it by itself hands it back.
		WebEvent::Focus(true) | WebEvent::PointerFocus => {
			if !w.focused
				&& let Some(els) = w.els
			{
				c.ui.web_focus(els.page.page, false);
			}
			return;
		},
		WebEvent::Focus(false) => {
			if !w.focused {
				return;
			}
			unfocus(w, &mut c, false);
		},
		// The slot keeps it until the handler returned: taken on the next
		// turn.
		WebEvent::Snapshot { .. } => {
			if w.phase == Phase::Capturing {
				arm(w, &mut c, 0.0, Due::Rest);
			}
			return;
		},
		WebEvent::NewWindow(url) => {
			out.push(Output::Open { target: url.clone(), mods: Modifiers::default() });
			return;
		},
		// A navigation away failed: the page it left stays, with the error.
		WebEvent::Failed(_) if w.shown => {
			if !w.page.apply(event) {
				return;
			}
		},
		WebEvent::Failed(_) | WebEvent::Gone(_) => {
			w.page.apply(event);
			close(w, &mut c);
			keep(w, c.ui, None);
			w.resting = true;
		},
		other => {
			let loaded = matches!(other, WebEvent::Progress(p) if *p >= 1.0);
			w.shown |= loaded;
			// The page drew over the still it came back from.
			let stale = loaded && w.still.is_some();
			if stale {
				keep(w, c.ui, None);
			}
			if !w.page.apply(other) && !stale {
				return;
			}
		},
	}
	show(w, c.ui);
}

/// Node `id`'s deadline `due` came.
fn timed(st: &mut State, ui: &mut Document, rc: &Rc<RefCell<State>>, id: &str, due: Due) {
	let State { nodes, resources: Resources { webs, .. }, regions, .. } = st;
	let Some(w) = web_of(nodes, id) else {
		return;
	};
	w.timer = None;
	let mut c = Ctl { ui, webs, regions: *regions, rc };
	match due {
		Due::Idle => idle(w, &mut c),
		Due::Rest => {
			if w.phase == Phase::Capturing {
				rest(w, &mut c);
			}
		},
	}
	show(w, c.ui);
}

/// Sets `w`'s deadline: `due` in `ms`, in place of any pending.
fn arm(w: &mut Web, c: &mut Ctl<'_>, ms: f64, due: Due) {
	let Some(els) = w.els else { return };
	disarm(w, c.ui);
	let (rc, id) = (Rc::clone(c.rc), w.id.clone());
	w.timer = Some(view::after(c.ui, els.page.page, c.rc, ms, move |st, ui| {
		timed(st, ui, &rc, &id, due);
	}));
}

/// Cancels `w`'s deadline.
fn disarm(w: &mut Web, ui: &mut Document) {
	if let (Some(els), Some(timer)) = (w.els, w.timer.take()) {
		ui.cancel_timer_for(els.page.page, timer);
	}
}

/// Gives `w`'s page a web view at the address it last showed: private,
/// isolated, leaving Escape to the app, and idle in [`IDLE_MS`] unless it
/// gets the keyboard.
fn start(w: &mut Web, c: &mut Ctl<'_>) {
	let Some(els) = w.els else {
		return;
	};
	let title = std::mem::take(&mut w.page.title);
	w.page = Page { title, ..Page::new(std::mem::take(&mut w.page.url)) };
	c.ui.set_web_profile(els.page.page, &WebProfile::Private);
	c.ui.set_web_isolated(els.page.page, true);
	c.ui.set_web_escapes(els.page.page, true);
	c.ui.set_web_addresses(els.page.page, c.webs.route.as_ref());
	c.ui.embed_web(els.page.page, &w.page.url);
	w.shown = false;
	tracing::debug!(id = %w.id, "web node's page started");
	w.phase = Phase::Live;
	w.resting = false;
	c.webs.parked.remove(&w.id);
	if !c.webs.live.contains(&w.id) {
		c.webs.live.push(w.id.clone());
	}
	mark_holes(c.ui, c.webs, c.regions);
	arm(w, c, IDLE_MS, Due::Idle);
}

/// Points `w` at its new `url` prop: a live page loads it, any other
/// starts over (once in view) without its still.
fn repoint(w: &mut Web, c: &mut Ctl<'_>) {
	let live = w.phase != Phase::Off;
	keep(w, c.ui, None);
	w.resting = false;
	if live && loadable(&w.url) {
		w.page = Page::new(w.url.clone());
		if let Some(els) = w.els {
			c.ui.embed_web(els.page.page, &w.url);
		}
		w.phase = Phase::Live;
		if !w.focused {
			arm(w, c, IDLE_MS, Due::Idle);
		}
		return;
	}
	if live {
		close(w, c);
	}
	w.page = Page { url: w.url.clone(), ..Page::default() };
}

/// Gives `w`'s page the keyboard: it never idles while it has it.
fn focus(w: &mut Web, c: &mut Ctl<'_>) {
	let Some(els) = w.els else {
		return;
	};
	disarm(w, c.ui);
	c.ui.web_focus(els.page.page, true);
	w.focused = true;
	c.webs.focused = Some(w.id.clone());
}

/// `w`'s page no longer has the keyboard (`ask`: take it back; else the
/// page said it lost it): a live one idles in [`IDLE_MS`].
fn unfocus(w: &mut Web, c: &mut Ctl<'_>, ask: bool) {
	if ask && let Some(els) = w.els {
		c.ui.web_focus(els.page.page, false);
	}
	w.focused = false;
	if c.webs.focused.as_deref() == Some(w.id.as_str()) {
		c.webs.focused = None;
	}
	if w.phase == Phase::Live {
		arm(w, c, IDLE_MS, Due::Idle);
	}
}

/// `w`'s unfocused page goes idle: a host that takes stills is asked for
/// one, and the web view goes when it arrives ([`STILL_WAIT_MS`] at most);
/// else it goes now.
fn idle(w: &mut Web, c: &mut Ctl<'_>) {
	let Some(els) = w.els else {
		return;
	};
	if w.focused || w.phase != Phase::Live {
		return;
	}
	if c.ui.web_slot(els.page.page).is_some_and(|slot| slot.stills) {
		c.ui.web_snapshot(els.page.page);
		w.phase = Phase::Capturing;
		arm(w, c, STILL_WAIT_MS, Due::Rest);
		// The driver takes the request on its next turn.
		let now = c.ui.now;
		c.ui.wake_at(now);
	} else {
		rest(w, c);
	}
}

/// `w`'s idle page rests: its web view goes, and the still its slot holds
/// (if one came) stays as the node's.
fn rest(w: &mut Web, c: &mut Ctl<'_>) {
	let still = w.els.and_then(|els| c.ui.take_web_still(els.page.page));
	close(w, c);
	keep(w, c.ui, still);
	w.resting = true;
}

/// Removes `w`'s web view, so its browser engine shuts down.
fn close(w: &mut Web, c: &mut Ctl<'_>) {
	disarm(w, c.ui);
	if let Some(els) = w.els {
		c.ui.unembed_web(els.page.page);
	}
	tracing::debug!(id = %w.id, "web node's page closed");
	w.phase = Phase::Off;
	w.focused = false;
	if c.webs.focused.as_deref() == Some(w.id.as_str()) {
		c.webs.focused = None;
	}
	c.webs.live.retain(|id| *id != w.id);
	mark_holes(c.ui, c.webs, c.regions);
}

/// Makes `still` the still `w` draws, removing the image of the one it
/// replaces; `None`: it draws none.
fn keep(w: &mut Web, ui: &mut Document, still: Option<(ImageKey, [u32; 2])>) {
	let Some(els) = w.els else {
		return;
	};
	if let Some((old, _)) = std::mem::replace(&mut w.still, still) {
		ui.release_image_for(els.page.page, old);
	}
	match still {
		Some((key, size)) => ui.set_painted(els.page.still, Still { key, size }),
		None => ui.clear_painted(els.page.still),
	}
}

/// Shows `w` as it is: the state classes, the card and the caption.
fn show(w: &Web, ui: &mut Document) {
	let Some(els) = w.els else {
		return;
	};
	let live = w.phase != Phase::Off;
	let able = loadable(&w.page.url);
	ui.toggle_class(els.root, "live", live);
	ui.toggle_class(els.root, "still", w.still.is_some());
	ui.toggle_class(els.root, "failed", w.page.error.is_some());
	ui.toggle_class(els.root, "focused", w.focused);
	ui.toggle_class(els.root, "none", !able);
	let host = host_of(&w.page.url);
	let name = w.name(host);
	let error = w.page.error.as_deref().unwrap_or_default();
	let note = if !error.is_empty() {
		std::borrow::Cow::Borrowed(error)
	} else if live && w.page.loading.is_some() {
		tr!("web.loading")
	} else if !live && w.resting {
		tr!("web.click_to_load")
	} else {
		std::borrow::Cow::Borrowed("")
	};
	ui.set_text(els.page.card_title, name);
	ui.set_text(els.page.card_host, if name == host { "" } else { host });
	ui.set_text(els.page.card_note, &note);
	ui.set_text(els.cap_title, name);
	ui.set_text(els.cap_host, if name == host { "" } else { host });
	ui.set_text(els.cap_err, error);
	let label = if name.is_empty() {
		tr!("web.web_page_default").into_owned()
	} else {
		tr!("web.web_page", name = name)
	};
	ui.set_attr(els.frame, "aria-label", label);
	let hint = if w.focused {
		tr!("web.esc_returns_to_the_chat")
	} else if live {
		tr!("web.click_to_use_the_page")
	} else {
		tr!("web.click_to_load_the_page")
	};
	ui.set_attr(els.frame, "title", hint);
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	/// The frame's width and the sizer's height props `w` and `h` give.
	fn sizes(w: &Value, h: &Value) -> (Option<String>, Option<String>) {
		let sizes = Sizes::of(Some(w), Some(h));
		(sizes.width, sizes.height)
	}

	/// A width and a height as [`sizes`] answers them.
	fn both(w: &str, h: &str) -> (Option<String>, Option<String>) {
		(Some(w.to_owned()), Some(h.to_owned()))
	}

	#[test]
	fn lengths_read_as_an_img_tag_writes_them_and_a_percent_height_is_of_the_window() {
		let none = Value::Null;
		assert_eq!(sizes(&none, &none), (None, None), "16:10 of the column");
		assert_eq!(sizes(&json!("400px"), &none), (Some("400px".into()), None));
		assert_eq!(sizes(&json!(" 60VW "), &none), (Some("60vw".into()), None));
		assert_eq!(sizes(&json!(320), &json!("12.5em")), both("320px", "12.5em"));
		assert_eq!(sizes(&json!("50%"), &json!("50%")), both("50%", "50vh"));
		assert_eq!(sizes(&json!("40ch"), &json!("30vh")), both("40ch", "30vh"));
	}

	#[test]
	fn lengths_that_do_not_read_ask_for_nothing() {
		let bad = ["auto", "-4px", "1e3", "3rem", "0"].map(Value::from);
		for bad in bad.into_iter().chain([json!(0), json!(true)]) {
			assert_eq!(sizes(&bad, &bad), (None, None), "{bad}");
		}
	}

	#[test]
	fn only_a_height_alone_fits_the_frame_to_its_ratio() {
		assert!(Sizes::of(None, Some(&json!("200"))).fits());
		assert!(!Sizes::of(Some(&json!("300")), Some(&json!("200"))).fits());
		assert!(!Sizes::of(Some(&json!("300")), None).fits());
		assert!(!Sizes::default().fits());
	}

	#[test]
	fn only_http_and_file_addresses_load() {
		for url in ["https://example.com/a", "HTTP://localhost:3000", "file:///tmp/a.html"] {
			assert!(loadable(url), "{url}");
		}
		let not =
			["", "example.com", "javascript:alert(1)", "data:text/html,x", "about:blank", "https://"];
		for url in not {
			assert!(!loadable(url), "{url}");
		}
	}

	#[test]
	fn the_caption_names_the_host_or_the_file() {
		assert_eq!(host_of("https://www.example.com/a/b?q=1#top"), "example.com");
		assert_eq!(host_of("http://user:pw@localhost:3000/"), "localhost:3000");
		assert_eq!(host_of("file:///Users/me/report.html#s"), "report.html");
		assert_eq!(host_of("nonsense"), "");
	}
}

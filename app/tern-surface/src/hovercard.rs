//! Hover cards: the common `hovercard` prop (`docs/src/elements/index.md`).
//!
//! A node's card tree ([`stencil_term::Node::card`]) is drawn as a small glass
//! card in the `layer` region while the pointer rests on the node, its host:
//! the node's element, or the part its kind keeps the card to
//! ([`crate::kinds::card_host`]: an agent's row). A part of a node can host
//! a card of its own ([`stencil_term::Node::part_card`]: `folds.{i}` for a
//! code fold row or `marks.{i}` for a Markdown chip), registered by the kind
//! that draws it ([`Hover::host_part`]); a part host inside a node host wins
//! while the pointer is over it, being the nearer one. A cited span's run or
//! marker hosts a card drawn from its sources rather than a node
//! ([`Hover::host_cite`], [`crate::text::cite_card`]).
//! A work fold's counter hosts a bounded preview of its recorded file changes.
//! An inline link to a picture file (`a[href]`, an `href` span;
//! [`names_picture`]) hosts a card showing that picture, resolved through the
//! host's [`crate::Env::images`] as an `md` image is (`div.sf-hovercard
//! .sf-picture > div.md > span.md-img`), in place of the tooltip naming its
//! target; it draws in place once the host's decode lands ([`arrived`]).
//! A link to any other file the host found (`.sf-file`, [`crate::files`])
//! previews its text under a head naming it (its icon, path and lines):
//! `div.sf-hovercard.sf-peek > div.sf-peek-head + div.sf-peek-code >
//! div.sf-peek-ln[.on] > span.no + span.tx`, highlighted for the file's
//! language once the host read them.
//! A commit chip in Markdown (`a.md-commit`) hosts a card naming its
//! commit: `div.sf-hovercard.sf-commit > div.sf-commit-head(svg.ico +
//! span.sha + span.meta "author · 2 hours ago") + div.sf-commit-subject +
//! div.sf-commit-stat(span "3 files" + span.add "+42" + span.del "−17")`.
//! The first time it would open the view asks the host what the commit is
//! ([`Output::ReadCommit`], answered by
//! [`View::commit_read`](crate::View::commit_read)) and keeps the answer
//! ([`KEEP`] of them); the card opens once the answer is in, in place while
//! the pointer still rests there, and never for a hash the host does not
//! know.
//!
//! [`View::tick`](crate::View::tick) follows the hovered element
//! ([`InputState::hovered`]) and times it like a tooltip, a little quicker:
//! - the pointer resting [`DELAY_MS`] on a host opens its card, [`WARM_MS`]
//!   while a tooltip shows or one just hid ([`InputState::tooltip_warm`]);
//!   moving from an open card's host to another host switches at once;
//! - it stays open while the pointer is over the host or the card, the pointer
//!   heading for the card keeping the host hovered across the gap
//!   ([`Document::set_aim_host`]: the safe triangle), and closes [`GRACE_MS`]
//!   after it left both;
//! - a press, key or scroll ([`InputState::dismissals`]) closes it at once, and
//!   that host opens none again until the pointer leaves it.
//!
//! A change of what shows makes the next sync draw it ([`sync`]): the card
//! root's element goes into `div.sf-deco.sf-hovercard(role=tooltip)` in the
//! layer, drawn like any node (only what changed in its tree redraws), and
//! the host carries `.sf-hc-open` and an empty `title`, so its tooltip does
//! not show over the card (a kind drawing a part host's `title` skips it
//! while [`Hover::silences`] it); closing gives the node's `title` prop back
//! to the node's own element and its `title` from before to any other host.
//! Every fit places the card beside the host ([`fit`]): below it, above when
//! there is more room there, clamped inside the layer
//! ([`stencil_ui::placement::place`]); `.above` says which.
//!
//! A card whose root is an `md` is `.prose`: a wider read-only preview the
//! pointer passes through (CSS), so it stays open only over its host, and
//! moving down a list of hosts (agent rows) switches cards instead of
//! landing on the one covering them.
//!
//! [`InputState::hovered`]: stencil_ui::input::InputState::hovered
//! [`InputState::tooltip_warm`]: stencil_ui::input::InputState::tooltip_warm
//! [`InputState::dismissals`]: stencil_ui::input::InputState::dismissals

use std::{borrow::Cow, ops::RangeInclusive, path::Path, rc::Rc};

use stencil_filetype::{FileType, SHEBANG_HEAD_BYTES};
use stencil_hash::HashMap;
use stencil_highlight::Grammar;
use stencil_i18n::tr;
use stencil_markdown_view::{Hooks, Images, OnImage};
use stencil_math::Size;
use stencil_term::Kind;
use stencil_ui::{
	AttrValue, Document, InlineStyle, NodeId, Tag,
	css::Property as P,
	gfx,
	input::{HoverTiming, HoverWatch},
	placement::{Side, place as place_overlay},
};

use crate::{
	CommitCard, Output, ReadId,
	files::Head,
	kinds::{
		chips,
		overlay::{GAP, MARGIN},
	},
	props::Props,
	view::{Cx, State, place},
};

/// Rest time (ms) before a card opens.
pub const DELAY_MS: f64 = 350.0;
/// Rest time (ms) before a card opens while a tooltip shows or just hid.
pub const WARM_MS: f64 = 200.0;
/// How long (ms) an open card waits for the pointer to come back to its
/// host or onto it (on its way there, the host stays hovered).
pub const GRACE_MS: f64 = 150.0;
/// Commits a view keeps the host's answers about.
const KEEP: usize = 16;

/// What a host element shows the card of.
#[derive(Clone, Debug, PartialEq)]
struct Host {
	/// The node (none for a link's picture).
	id:     String,
	source: Source,
}

#[derive(Clone, Debug, PartialEq)]
enum Source {
	Node,
	Part(String),
	Cite(Vec<crate::text::Cite>),
	Work,
	/// The picture a link leads to: its target.
	Picture(String),
	/// The lines of the file a link leads to ([`crate::files::target`]).
	File {
		/// The path asked of the host.
		path:  String,
		/// The lines linked to.
		lines: Option<RangeInclusive<u32>>,
	},
	/// The commit a commit chip names: its hash as written.
	Commit(String),
}

/// What the host told of a commit ([`Output::ReadCommit`]).
#[derive(Clone)]
enum Commit {
	/// The host looks it up.
	Reading(ReadId),
	/// What it found; `None`: no such commit there.
	Known(Option<Rc<CommitCard>>),
}

/// A drawn card.
struct Card {
	/// What its host shows the card of.
	host:       Host,
	/// The host's element.
	host_el:    NodeId,
	/// The host's `title` before the card opened.
	title:      Option<AttrValue>,
	/// A link's picture while the host loads it ([`arrived`]).
	images:     Images,
	/// A file card's code area while the host reads its lines.
	code:       Option<NodeId>,
	/// `div.sf-hovercard`.
	el:         NodeId,
	/// The card root drawn in it.
	root:       Option<String>,
	/// Subtrees contributing to the last drawn work preview.
	work_stamp: Option<u64>,
	/// Inline style [`fit`] set on `el`.
	style:      InlineStyle,
}

/// The hover cards of a view (see the module docs).
#[derive(Default)]
pub struct Hover {
	/// Drawn elements with a card: nodes' and their parts'.
	hosts:      HashMap<NodeId, Host>,
	/// What the pointer does.
	watch:      HoverWatch<NodeId>,
	/// [`stencil_ui::input::InputState::dismissals`] as last seen (`None`
	/// before the first tick).
	dismissals: Option<u64>,
	/// The card drawn.
	card:       Option<Card>,
	/// The host resolves images ([`crate::Env::images`]): links to pictures
	/// host cards.
	pictures:   bool,
	/// The commits asked about, by hash, the newest last.
	commits:    Vec<(String, Commit)>,
	/// The host element whose card waits for the host's answer about its
	/// commit: it shows once that lands.
	pending:    Option<NodeId>,
}

impl Hover {
	/// Records whether element `el`, drawn for node `id` (its own, or one
	/// standing for it: a run's picture box), has the node's card.
	pub(crate) fn host(&mut self, el: NodeId, id: &str, card: bool) {
		if !card {
			self.hosts.remove(&el);
			return;
		}
		if self
			.hosts
			.get(&el)
			.is_none_or(|h| h.id != id || h.source != Source::Node)
		{
			self
				.hosts
				.insert(el, Host { id: id.to_owned(), source: Source::Node });
		}
	}

	/// Makes element `el`, a part of drawn node `id`'s element, the host of
	/// the card of the node's part `part` (`folds.2`, see
	/// [`stencil_term::Node::part_card`]), in place of what it hosted
	/// before. Its kind [`Hover::forget`]s it with the part.
	pub(crate) fn host_part(&mut self, el: NodeId, id: &str, part: &str) {
		if self
			.hosts
			.get(&el)
			.is_none_or(|h| h.id != id || !matches!(&h.source, Source::Part(p) if p == part))
		{
			self
				.hosts
				.insert(el, Host { id: id.to_owned(), source: Source::Part(part.to_owned()) });
		}
	}

	/// Makes element `el`, a cited span (or its marker) of drawn node `id`,
	/// the host of a card showing `cites` ([`crate::text::cite_card`]). Its
	/// kind [`Hover::forget`]s it as the span is redrawn.
	pub(crate) fn host_cite(&mut self, el: NodeId, id: &str, cites: &[crate::text::Cite]) {
		self
			.hosts
			.insert(el, Host { id: id.to_owned(), source: Source::Cite(cites.to_vec()) });
	}

	/// The fold's combined counter previews the files in the run keyed by `id`.
	pub(crate) fn host_work(&mut self, el: NodeId, id: &str) {
		self
			.hosts
			.insert(el, Host { id: id.to_owned(), source: Source::Work });
	}

	/// Opening a review dismisses its preview until the pointer leaves.
	pub(crate) fn dismiss(&mut self, host: NodeId, now: f64) {
		self.watch.dismiss(Some(host), now, 0.0);
	}

	/// Forgets host element `el`, dropped with its node or part.
	pub(crate) fn forget(&mut self, el: NodeId) {
		self.hosts.remove(&el);
	}

	/// Whether `el` is the host of the card drawn: its `title` stays empty.
	pub(crate) fn silences(&self, el: NodeId) -> bool {
		self.card.as_ref().is_some_and(|c| c.host_el == el)
	}

	/// Takes the host's answer `card` to commit read `id`
	/// ([`crate::View::commit_read`]); one nobody waits for any more goes.
	pub(crate) fn commit_read(&mut self, id: ReadId, card: Option<CommitCard>) {
		if let Some((_, commit)) = self
			.commits
			.iter_mut()
			.find(|(_, c)| matches!(c, Commit::Reading(r) if *r == id))
		{
			*commit = Commit::Known(card.map(Rc::new));
		}
	}

	/// What the host told of commit `hash`, asked of it the first time
	/// (into `out`).
	fn commit(&mut self, hash: &str, out: &mut Vec<Output>) -> Commit {
		let commit = if let Some(at) = self.commits.iter().position(|(h, _)| h == hash) {
			self.commits.remove(at).1
		} else {
			let id = ReadId::next();
			out.push(Output::ReadCommit { id, hash: hash.to_owned() });
			Commit::Reading(id)
		};
		self.commits.push((hash.to_owned(), commit.clone()));
		if self.commits.len() > KEEP {
			self.commits.remove(0);
		}
		commit
	}

	/// Whether commit chip `el` names a commit the host said it does not
	/// know: it hosts no card.
	fn unknown_commit(&self, ui: &Document, el: NodeId) -> bool {
		let Some(hash) = ui.attr(el, "data-commit").and_then(|v| v.text()) else {
			return true;
		};
		self
			.commits
			.iter()
			.any(|(h, c)| *h == hash && matches!(c, Commit::Known(None)))
	}

	/// The host whose card the pointer is over: the nearest host (or link to
	/// a picture or a file) at or above the hovered element, up to its
	/// region, or the drawn card's when it is over that. Only a hover within
	/// this view's `regions` counts: one over another view's (a chat in
	/// another pane of the document) is that view's to show, and never
	/// reaches this one's hosts.
	fn over(&self, ui: &Document, regions: &[NodeId; 3]) -> Option<NodeId> {
		let (region, hovered) = regions
			.iter()
			.find_map(|&r| Some((r, ui.hovered_within(r)?)))
			.filter(|&(r, _)| ui.is_attached(r))?;
		for a in ui.inclusive_ancestors(hovered) {
			match &self.card {
				Some(card) if card.el == a => return Some(card.host_el),
				_ if self.hosts.contains_key(&a)
					|| (self.pictures && picture_link(ui, a).is_some())
					|| ui.has_class(a, "sf-file")
					|| (ui.has_class(a, "md-commit") && !self.unknown_commit(ui, a)) =>
				{
					return Some(a);
				},
				_ if a == region => return None,
				_ => {},
			}
		}
		None
	}
}

/// Whether link target `href` names a picture file: its path (without a
/// query or fragment) ends in the extension of an image Tern decodes, or
/// SVG's.
fn names_picture(href: &str) -> bool {
	let path = href.split(['?', '#']).next().unwrap_or(href);
	let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
	FileType::from_name(name.as_bytes()).is_some_and(stencil_image::is_picture_type)
}

/// The target of `el` when it is an inline link (`a[href]`, an `href` span)
/// to a picture file ([`names_picture`]).
fn picture_link(ui: &Document, el: NodeId) -> Option<Cow<'_, str>> {
	crate::files::href(ui, el).filter(|href| names_picture(href))
}

/// Creates a `tag` element with `class` under `parent`.
fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let el = ui.create(tag);
	ui.add_class(el, class);
	ui.append(parent, el);
	el
}

/// Draws file card `card`'s head (the file's icon, then `path` with the
/// `lines` linked to) over the area its text fills once read
/// ([`fill_code`]); returns that area.
fn file_card(
	ui: &mut Document,
	card: NodeId,
	path: &str,
	lines: Option<&RangeInclusive<u32>>,
) -> NodeId {
	ui.add_class(card, "sf-peek");
	let head = el(ui, card, Tag::Div, "sf-peek-head");
	let ic = el(ui, head, Tag::I, "sf-file-ic");
	if let Some(icon) = crate::files::icon(path, crate::FileKind::File) {
		chips::append_icon(ui, ic, icon);
	}
	let shown = crate::files::readable(path);
	let at = el(ui, head, Tag::Span, "sf-peek-path");
	let cut = shown.rfind(['/', '\\']).map_or(0, |i| i + 1);
	if cut > 0 {
		let dir = el(ui, at, Tag::Span, "dir");
		ui.append_text(dir, &shown[..cut]);
	}
	let name = el(ui, at, Tag::Span, "name");
	ui.append_text(name, &shown[cut..]);
	if let Some(lines) = lines {
		let ln = el(ui, at, Tag::Span, "ln");
		let (first, last) = (lines.start(), lines.end());
		let shown = if first == last {
			format!(":{first}")
		} else {
			format!(":{first}-{last}")
		};
		ui.append_text(ln, &shown);
	}
	el(ui, card, Tag::Div, "sf-peek-code")
}

/// Fills file card area `code` with the lines of `text` around `linked`
/// ([`crate::files::excerpt`]), numbered, those marked `.on` and
/// highlighted using the path or the file's shebang; without any lines
/// (unreadable, binary, past its end) the card keeps its head alone.
fn fill_code(
	ui: &mut Document,
	code: NodeId,
	path: &str,
	linked: Option<&RangeInclusive<u32>>,
	text: &str,
) {
	let Some((first, lines)) = crate::files::excerpt(text, linked.map(|lines| *lines.start()))
	else {
		ui.remove(code);
		return;
	};
	let mut fill = Vec::with_capacity(lines.len());
	for (no, text) in (first..).zip(lines) {
		let row = el(ui, code, Tag::Div, "sf-peek-ln");
		ui.toggle_class(row, "on", linked.is_some_and(|lines| lines.contains(&no)));
		let n = el(ui, row, Tag::Span, "no");
		ui.append_text(n, &no.to_string());
		let tx = el(ui, row, Tag::Span, "tx");
		ui.append_text(tx, &text);
		fill.push((tx, text));
	}
	let path = crate::files::readable(path);
	let head = &text[..text.floor_char_boundary(SHEBANG_HEAD_BYTES)];
	// An installed grammar may list an extension `FileType` does not know.
	let grammar = FileType::shebang_language(Path::new(path.as_ref()), head.as_bytes())
		.filter(|_| stencil_highlight::language(&path).is_none())
		.map_or_else(|| Grammar::Path(path.into_owned()), |name| Grammar::Name(name.to_owned()));
	stencil_highlight::fill(ui, grammar, fill);
}

/// Draws into card `el` commit `c` (see the module docs), its age against
/// Unix time `now`.
fn commit_card(ui: &mut Document, card: NodeId, c: &CommitCard, now: i64) {
	ui.add_class(card, "sf-commit");
	let head = el(ui, card, Tag::Div, "sf-commit-head");
	chips::append_icon(ui, head, tern_icons::Icon::Commit);
	let sha = el(ui, head, Tag::Span, "sha");
	ui.append_text(sha, c.id.get(..10).unwrap_or(&c.id));
	let meta = el(ui, head, Tag::Span, "meta");
	let age = stencil_time::ago(now, c.time, stencil_time::Format::PROSE);
	ui.append_text(meta, &format!("{} · {age}", c.author));
	let subject = el(ui, card, Tag::Div, "sf-commit-subject");
	ui.append_text(subject, &c.subject);
	let stat = el(ui, card, Tag::Div, "sf-commit-stat");
	let files = ui.create(Tag::Span);
	ui.append(stat, files);
	ui.append_text(files, &tr!("hovercard.commit_files", count = c.files));
	let add = el(ui, stat, Tag::Span, "add");
	ui.append_text(add, &format!("+{}", c.adds));
	let del = el(ui, stat, Tag::Span, "del");
	ui.append_text(del, &format!("−{}", c.dels));
}

/// Markdown hooks resolving images through the host's `images` alone.
fn hooks(images: Option<&OnImage>) -> Hooks {
	Hooks { on_image: images.cloned(), ..Hooks::default() }
}

/// Draws into card `el` the picture link `link` leads to at `src`, named by
/// the link's text: `div.md > span.md-img`, as an `md` image draws.
fn picture(
	ui: &mut Document,
	el: NodeId,
	link: NodeId,
	src: &str,
	images: Option<&OnImage>,
) -> Images {
	ui.add_class(el, "sf-picture");
	let md = ui.create(Tag::Div);
	ui.add_class(md, "md");
	ui.append(el, md);
	let text = ui.text_content(link);
	let name = Some(text.trim()).filter(|t| !t.is_empty()).unwrap_or(src);
	stencil_markdown_view::image(ui, md, name, src, &hooks(images))
}

/// Draws the picture card's image once the host's decode landed
/// ([`crate::Env::images_version`] moved); true when it was waiting.
pub(crate) fn arrived(cx: &mut Cx<'_>) -> bool {
	let Some(card) = cx
		.st
		.chrome
		.hover
		.card
		.as_mut()
		.filter(|c| !c.images.is_empty())
	else {
		return false;
	};
	card.images.refresh(cx.ui, &hooks(cx.env.images.as_ref()));
	true
}

/// Follows the pointer at document time `now` (see the module docs).
/// Returns when it next needs a call: `now` when what shows changed and the
/// next sync draws it ([`State::dirty`]).
pub(crate) fn tick(ui: &Document, st: &mut State, now: f64) -> Option<f64> {
	let h = &mut st.chrome.hover;
	let dismissals = ui.input().dismissals();
	let dismissed = h
		.dismissals
		.replace(dismissals)
		.is_some_and(|d| d != dismissals);
	let over = h.over(ui, &st.regions);
	if dismissed {
		h.watch.dismiss(over, now, 0.0);
	}
	let timing = HoverTiming {
		delay: if ui.input().tooltip_warm(now) {
			WARM_MS
		} else {
			DELAY_MS
		},
		warm:  0.0,
		grace: GRACE_MS,
	};
	h.watch.follow(over, now, timing, true, false);
	// A card waiting for its commit draws once the answer lands
	// ([`Hover::commit_read`] marks the view dirty).
	let drawn = h.card.as_ref().map(|c| c.host_el).or(h.pending);
	if drawn != h.watch.shown().copied() {
		st.dirty = true;
		return Some(now);
	}
	h.watch.due()
}

/// Draws the card [`tick`] decided on, closing any other; true when the
/// DOM changed.
pub(crate) fn sync(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	cx.st.chrome.hover.pictures = cx.env.images.is_some();
	let want = cx.st.chrome.hover.watch.shown().copied().and_then(|el| {
		let host = if let Some(host) = cx.st.chrome.hover.hosts.get(&el) {
			host.clone()
		} else {
			let ui = &*cx.ui;
			if !ui.contains(el) {
				return None;
			}
			if ui.has_class(el, "md-commit") {
				let hash = ui.attr(el, "data-commit")?.text()?.into_owned();
				return Some((el, Host { id: String::new(), source: Source::Commit(hash) }, None));
			}
			let href = crate::files::href(ui, el)?;
			let source = if cx.env.images.is_some() && names_picture(&href) {
				Source::Picture(href.into_owned())
			} else if ui.has_class(el, "sf-file") {
				let (path, lines) = crate::files::target(&href)?;
				Source::File { path, lines }
			} else {
				return None;
			};
			Host { id: String::new(), source }
		};
		let root = match &host.source {
			Source::Picture(_) | Source::File { .. } | Source::Commit(_) => None,
			Source::Work | Source::Cite(_) => {
				doc.get(&host.id)?;
				None
			},
			Source::Part(part) => Some(doc.get(&host.id)?.part_card(part)?.to_owned()),
			Source::Node => Some(doc.get(&host.id)?.card()?.to_owned()),
		};
		Some((el, host, root))
	});
	// A commit chip's card waits for what the host finds of its commit, and
	// opens for none when the host knows no such commit.
	cx.st.chrome.hover.pending = None;
	let mut commit = None;
	let want = match want {
		Some((el, Host { source: Source::Commit(hash), .. }, _)) => {
			let st = &mut *cx.st;
			match st.chrome.hover.commit(&hash, &mut st.out) {
				Commit::Known(Some(card)) => {
					commit = Some(card);
					Some((el, Host { id: String::new(), source: Source::Commit(hash) }, None))
				},
				Commit::Known(None) => None,
				Commit::Reading(_) => {
					st.chrome.hover.pending = Some(el);
					None
				},
			}
		},
		want => want,
	};
	let mut changed = false;
	let stale = cx.st.chrome.hover.card.as_ref().is_some_and(|card| {
		want
			.as_ref()
			.is_none_or(|(el, host, _)| *el != card.host_el || *host != card.host)
	});
	if stale {
		close(cx);
		changed = true;
	}
	let Some((host_el, host, root)) = want else {
		// The host lost its card or went: nothing shows until the pointer
		// comes back.
		if cx.st.chrome.hover.pending.is_none() && cx.st.chrome.hover.watch.shown().is_some() {
			cx.st.chrome.hover.watch.clear();
		}
		return changed;
	};
	if cx.st.chrome.hover.card.is_none() {
		let ui = &mut *cx.ui;
		let el = ui.create(Tag::Div);
		ui.add_class(el, "sf-deco");
		ui.add_class(el, "sf-hovercard");
		// Shown once [`fit`] placed it.
		ui.add_class(el, "unplaced");
		ui.set_attr(el, "role", "tooltip");
		ui.append(cx.st.regions[2], el);
		ui.add_class(host_el, "sf-hc-open");
		HoverWatch::<NodeId>::suppress_tooltip(ui, host_el, true);
		HoverWatch::<NodeId>::suppress_tooltip(ui, el, true);
		ui.set_aim_host(el, Some(host_el));
		let title = ui.attr(host_el, "title").cloned();
		ui.set_attr(host_el, "title", String::new());
		let mut images = Images::default();
		let mut code = None;
		match &host.source {
			Source::Cite(cites) => crate::text::cite_card(ui, el, cites),
			Source::Work => ui.add_class(el, "sf-work-preview"),
			Source::Picture(src) => {
				images = picture(ui, el, host_el, src, cx.env.images.as_ref());
			},
			Source::File { path, lines } => {
				code = Some(file_card(ui, el, path, lines.as_ref()));
			},
			Source::Commit(_) => {
				if let Some(c) = &commit {
					commit_card(ui, el, c, stencil_time::clock::now().as_second());
				}
			},
			Source::Node | Source::Part(_) => {},
		}
		cx.st.chrome.hover.card = Some(Card {
			host,
			host_el,
			title,
			images,
			code,
			el,
			root: None,
			work_stamp: None,
			style: InlineStyle::new(),
		});
		changed = true;
	}
	// A file card's lines, once the host read them.
	if let Some(card) = cx.st.chrome.hover.card.as_ref()
		&& let Some(code) = card.code
		&& let Source::File { path, lines } = &card.host.source
	{
		let (path, lines) = (path.clone(), lines.clone());
		let text = match crate::files::head(cx.st, &path) {
			Head::Reading(_) => None,
			Head::Text(text) => Some(text),
			Head::Unreadable => Some(Rc::from("")),
		};
		if let Some(text) = text {
			fill_code(cx.ui, code, &path, lines.as_ref(), &text);
			if let Some(card) = cx.st.chrome.hover.card.as_mut() {
				card.code = None;
			}
			changed = true;
		}
	}
	let Some(root) = root else {
		let Some(card) = cx.st.chrome.hover.card.as_mut() else {
			return changed;
		};
		if card.host.source == Source::Work
			&& let Some(head) = cx.st.transcript.folds.get(&card.host.id)
		{
			let stamp = head.change_stamp(doc);
			if card.work_stamp != Some(stamp) {
				head.preview(cx.ui, card.el, doc, cx.env.dir);
				card.work_stamp = Some(stamp);
				changed = true;
			}
		}
		return changed;
	};
	let Some(card) = cx.st.chrome.hover.card.as_mut() else {
		return changed;
	};
	let el = card.el;
	if let Some(old) = card.root.take_if(|r| *r != root) {
		cx.drop_node(&old);
		changed = true;
	}
	let fresh = doc.get(&root).is_some_and(|node| {
		cx.st
			.nodes
			.get(&root)
			.is_none_or(|m| m.subtree != Some(doc.subtree_epoch(node)))
	});
	let drawn = cx.child(&root);
	place(cx.ui, el, drawn.as_slice());
	let prose = doc.get(&root).is_some_and(|node| node.kind() == Kind::Md);
	cx.ui.toggle_class(el, "prose", prose);
	if let Some(card) = cx.st.chrome.hover.card.as_mut() {
		card.root = drawn.map(|_| root);
	}
	changed || fresh
}

/// Takes the drawn card down and gives its host its `title` back.
fn close(cx: &mut Cx<'_>) {
	let Some(card) = cx.st.chrome.hover.card.take() else {
		return;
	};
	if let Some(root) = &card.root {
		cx.drop_node(root);
	}
	cx.ui.remove(card.el);
	if cx.ui.contains(card.host_el) {
		cx.ui.remove_class(card.host_el, "sf-hc-open");
		HoverWatch::<NodeId>::suppress_tooltip(cx.ui, card.host_el, false);
		// The node's own element takes its `title` prop as it is now; any
		// other host (a part, a row a kind keeps the card to, a link) what
		// it had.
		let own = card.host.source == Source::Node
			&& cx
				.st
				.nodes
				.get(&card.host.id)
				.is_some_and(|m| m.el == card.host_el);
		let title = if own {
			cx.doc()
				.get(&card.host.id)
				.and_then(|node| Props(node.props()).str("title"))
				.map(|title| AttrValue::from(title.to_owned()))
		} else {
			card.title
		};
		match title {
			Some(title) => cx.ui.set_attr(card.host_el, "title", title),
			None => cx.ui.remove_attr(card.host_el, "title"),
		}
	}
}

/// Places the drawn card beside its host (see the module docs); true when
/// it moved.
pub(crate) fn fit(cx: &mut Cx<'_>) -> bool {
	let Some(card) = cx.st.chrome.hover.card.as_ref() else {
		return false;
	};
	let (el, host) = (card.el, card.host_el);
	let ui = &mut *cx.ui;
	if !ui.contains(host) || !ui.is_attached(host) {
		return false;
	}
	let layer = cx.st.regions[2];
	// Placed in the layer's CSS px (window px over its zoom), where the
	// card's `left`/`top` are.
	let zoom = cx.st.zoom;
	let css = |v: f32| v / zoom;
	let (lr, hr) = (ui.rect_now(layer).raw(), ui.rect_now(host).raw());
	let anchor = gfx::Rect::from_origin_size((hr.origin() - lr.origin()) / zoom, hr.size() / zoom);
	// Its natural height, even while capped.
	let gfx::Size { w, h } = ui.box_size(el);
	let natural = css(h - ui.client_size(el).h + ui.scroll_size(el).h);
	let layer = ui.box_size(layer);
	let at = place_overlay(
		anchor,
		Size::new(css(w), natural),
		gfx::Rect::from_origin_size(gfx::Vec2::ZERO, layer / zoom),
		GAP,
		MARGIN,
		Side::Below,
	);
	let mut style = InlineStyle::new().with(P::Left, at.x).with(P::Top, at.y);
	if natural > at.max_h {
		style = style.with(P::MaxHeight, at.max_h);
	}
	ui.toggle_class(el, "above", at.side == Side::Above);
	let first = ui.has_class(el, "unplaced");
	ui.remove_class(el, "unplaced");
	let Some(card) = cx.st.chrome.hover.card.as_mut() else {
		return first;
	};
	if style == card.style {
		return first;
	}
	ui.set_style(el, style.clone());
	card.style = style;
	true
}

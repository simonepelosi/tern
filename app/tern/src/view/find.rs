//! The find bar: search a pane's scrollback.
//!
//! A glass bar floats over the focused pane's top-right corner (over the
//! cells, never a toolbar that reflows them). It marks every
//! case-insensitive match in the scrollback and screen (folded command
//! output holding one unfolds), counts them, and
//! steps through them one at a time (↵ older, ⇧↵ newer, starting at the
//! newest): the current match is emphasised by the grid and scrolled into
//! view about a third down the pane. When the bar would cover the current
//! match it springs about a row below it, and back once the match moves on;
//! while the pointer rests on the bar it stays put (its buttons never move
//! under the cursor) and settles when the pointer leaves. Esc or closing
//! clears the marks; the query is kept for the next ⌘F. Program surfaces
//! (`super::surface`) are searched too, a command block's lens in the native
//! view it shows (`ls`, `git status`: their rows and cells): every occurrence
//! of the query in a node's text is a match, in place among the cells' (at
//! its surface's anchor row). The current one is opened by its view when
//! folded away
//! (a collapsed tool card, a folded work run) and marked there
//! ([`tern_surface::find`]); once the view has measured it, the pane
//! scrolls it into view, a node not drawn yet first brought near by its
//! estimated place.
//!
//! On the phone ([`super::phone::on`]) the bar docks at the foot instead, in
//! the thumb's reach (`styles/term-find.css`): 56pt over the keyboard (in
//! place of the key row, which shows only while the cells have the keys)
//! or over the home indicator, the count inside the field's pill, 44pt ↑
//! (older) and ↓ (newer) and Done. It never dodges: the pane stops above it
//! (`#panel.ph-finding`), so the current match, a third down, is never
//! under it. Each step ticks, a step that wraps around gives a light
//! impact, and a query matching nothing a warning.
//!
//! Over a browser block the same bar finds on its shown page with the web
//! engine's own find ([`WebCall::Find`]: `WKWebView`, `WebView2`, WebKitGTK,
//! ABKit): what is typed is found from the top, ↵ / ⌘G and the bar's ∨ go to
//! the next match down the page, ⇧↵ / ⇧⌘G and ∧ to the previous one,
//! wrapping; the engine marks the matches and scrolls to the current one.
//! The count shows what the engine reports (`2 of 9` on Windows, `9
//! matches` on Linux, `No matches` everywhere); Esc or closing clears the
//! page's marks.

mod target;

use std::collections::HashMap;
#[cfg(native)]
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};

use stencil_code::{
	find::{FindAction, FindBar, FindDirection, FindSkin},
	keys::Chord as CodeChord,
};
use stencil_i18n::tr;
use stencil_math::Vec2;
use stencil_term::{Marker, Screen, SurfaceId};
use stencil_termview::{Align, Target};
use stencil_ui::{
	Document, Event, EventKind, InlineStyle, Key, NodeId,
	css::{Calc, CssBox, Length, Property as P, Transform},
	gfx, ui,
};
use stencil_webview::call::{WebAnswer, WebCall, WebReport};
use tern_icons::Icon;
use tern_surface::find::{self as surface_find, Query};

pub use self::target::{in_scrollback, is_shown, offered, run, toggle};
#[cfg(native)]
use super::services::Capability;
use super::{
	Tern, keymap, phone,
	reactive::{self, Change, Phase, Reaction},
	surface::NodeHit,
	touch::{self, Haptic},
};
use crate::{daemon::wire::SurfaceSearchHit, session::Session};

/// One match.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hit {
	/// Cells: (range row, column, columns), in
	/// [`stencil_term::Screen::marker_hits`]'s terms.
	Cells(i64, u16, u16),
	/// A surface node.
	Node(NodeHit),
	/// Matches in a block of a hibernated pane's surface chunk the window has
	/// not loaded, stored compressed as one entry per matching block (`count` >=
	/// 1) and indexed by logical match ordinal.
	ColdBlock {
		/// The hibernated surface.
		key:      SurfaceId,
		/// Its anchor range row.
		row:      i64,
		/// The archive chunk holding the matches.
		chunk:    u32,
		/// The block of `main` the matches are in.
		block_id: String,
		/// Number of matches in `block_id`.
		count:    usize,
	},
}

impl Hit {
	/// The range row it sits on (a node: its surface's anchor row).
	const fn row(&self) -> i64 {
		match self {
			Self::Cells(row, ..) => *row,
			Self::Node(n) => n.row,
			Self::ColdBlock { row, .. } => *row,
		}
	}

	/// How many logical match ordinals this entry represents.
	const fn count(&self) -> usize {
		match self {
			Self::Cells(..) | Self::Node(_) => 1,
			Self::ColdBlock { count, .. } => *count,
		}
	}
}

/// Total logical match count across `hits`.
fn total_hits(hits: &[Hit]) -> usize {
	hits.iter().map(Hit::count).sum()
}

/// Maps a 0-based logical match ordinal to its `(&Hit, occurrence_in_block)`.
fn hit_at(hits: &[Hit], ordinal: usize) -> Option<(&Hit, usize)> {
	let mut seen = 0usize;
	for hit in hits {
		let count = hit.count();
		if ordinal < seen + count {
			return Some((hit, ordinal - seen));
		}
		seen += count;
	}
	None
}

/// Finds the 0-based logical ordinal of `(target, occurrence)` in `hits`.
fn ordinal_of(hits: &[Hit], target: &Hit, occurrence: usize) -> Option<usize> {
	let mut seen = 0usize;
	for hit in hits {
		if hit == target {
			return (occurrence < hit.count()).then_some(seen + occurrence);
		}
		seen += hit.count();
	}
	None
}

/// Gap between a covered match and the bar moved below it (px).
const DODGE_GAP: f32 = 6.0;
/// Scrollback length above which interactive typing debounces and searches
/// off the UI thread over a shared [`stencil_term::SearchSnapshot`].
#[cfg(native)]
const ASYNC_SEARCH_THRESHOLD: usize = 1024;
/// Debounce interval for off-thread scrollback search (ms, document clock).
#[cfg(native)]
const SEARCH_DEBOUNCE_MS: f64 = 40.0;

/// Cached identity of the last completed search so `n`/`N` steps in O(1)
/// while the screen is unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SearchCache {
	pane:           u64,
	query:          String,
	screen_version: u64,
	/// Block counts for the whole immutable archive, keyed by
	/// `(snapshot, mirror_gen)`, including hits that were resident at query
	/// time but can be evicted on a later step.
	archive:        Option<(u64, u64, Vec<SurfaceSearchHit>)>,
}

/// Save resident block counts before the daemon searches the other pages.
fn archive_hits(
	session: &Session,
	id: u64,
	hits: &[Hit],
) -> Option<(u64, u64, Vec<SurfaceSearchHit>)> {
	let pane = session.pane(id)?;
	let meta = pane.hibernate_meta.as_ref()?;
	let (snapshot, mirror_gen) = (meta.snapshot, meta.mirror_gen);
	let surface = pane.term.as_ref()?.screen().surfaces().hibernated()?;
	let paged = surface.paged()?;
	let mut blocks: Vec<SurfaceSearchHit> = Vec::new();
	for hit in hits {
		let Hit::Node(n) = hit else { continue };
		if n.key != surface.key() {
			continue;
		}
		let Some(block) = main_block(surface.doc(), &n.id) else {
			continue;
		};
		if let Some(last) = blocks.last_mut().filter(|last| last.block_id == block) {
			last.count += 1;
		} else if let Some(chunk) = paged.chunk_of_block(block) {
			blocks.push(SurfaceSearchHit { chunk, block_id: block.to_owned(), count: 1 });
		}
	}
	Some((snapshot, mirror_gen, blocks))
}

/// Completed off-thread scrollback search handed back via [`Capability::Find`].
#[cfg(native)]
struct SearchDone {
	generation:     u64,
	pane:           u64,
	screen_version: u64,
	query:          String,
	hits:           Vec<(i64, u16, u16)>,
}

/// The mounted find bar and its state.
#[derive(Default)]
pub struct Find {
	/// Owns the query, its clear control and the live match count.
	bar:        Option<FindBar>,
	/// The pane searched, while open.
	pane:       Option<u64>,
	/// The query searched, when not empty.
	query:      Option<Query>,
	/// Every match of the query, oldest first.
	hits:       Vec<Hit>,
	/// The current match.
	current:    Option<usize>,
	/// The current match is in a surface whose view has yet to measure it:
	/// [`follow`] scrolls to it once it has.
	pending:    bool,
	/// The pointer rests on the bar.
	hovered:    bool,
	/// How far the bar is moved down, out of the current match's way (px).
	nudge:      f32,
	/// The bar's place in the stage (right, top), as percentages.
	place:      Vec2,
	/// Monotonic counter invalidating stale debounced or background searches.
	generation: u64,
	/// Identity of `hits` so stepping on an unchanged screen skips re-scan.
	cached:     Option<SearchCache>,
	/// Cancellation flag for the active background search worker.
	#[cfg(native)]
	cancel:     Arc<AtomicBool>,
	/// Channel receiving the active background search's cell hits.
	#[cfg(native)]
	pending_rx: Option<flume::Receiver<SearchDone>>,
	/// The search on a browser block's page, while the pane is one.
	page:       PageFind,
}

/// A find on a browser block's page ([`page_find`]).
#[derive(Debug, Default)]
struct PageFind {
	/// The page element searched last (its marks are cleared there).
	page:    Option<NodeId>,
	/// The last call, awaiting its answer: earlier answers are stale.
	call:    Option<u64>,
	/// What the engine counted, when it says.
	count:   Option<usize>,
	/// The current match (1-based), when it says.
	current: Option<usize>,
}

impl Find {
	fn bar(&self) -> &FindBar {
		self.bar.as_ref().expect("mounted find bar")
	}
}

const TERM_FIND: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/term-find.css");
const OVERLAY_LAYOUT: stencil_ui::Sheet =
	stencil_ui::sheet!("../../styles/term-overlay-layout.css");

impl Reaction for Find {
	type Props = ();

	const PHASE: Phase = Phase::Overlays;
	const SCREENS: bool = true;
	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some(("tn-find", &TERM_FIND));

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		sync(app);
	}
}

pub(in crate::view) fn install(app: &mut Tern) {
	let root = app.find.bar().nodes().root;
	stencil_kit::add_sheets(&mut app.ui, &[OVERLAY_LAYOUT]);
	reactive::install::<Find>(&mut app.ui, root, ());
	#[cfg(native)]
	app.subscribe_tracked(root, &[Capability::Find], super::services::find_results);
}

#[cfg(native)]
#[derive(Clone, Copy)]
struct AsyncSearchAction(u64);

/// Mounts the hidden bar into the stage (its panes' coordinates, whatever
/// the layout keeps above them).
pub fn mount(app: &mut Tern) {
	let stage = app.stage.root();
	let ui = &mut app.ui;
	let bar = FindBar::mount(ui, stage, FindSkin::EDITOR, false);
	let nodes = bar.nodes();
	// The bar's next match is the scrollback's older one.
	ui.provide(nodes.root, stencil_code::CodePolicy {
		keys: |doc, chord| match chord {
			CodeChord::FindStep(back) => keymap::shown_label(&keymap::Action::FindStep(!back)),
			chord => super::keys::code_keys(doc, chord),
		},
		..stencil_code::CodePolicy::default()
	});
	ui.add_class(nodes.root, "tn-find");
	ui.add_class(nodes.root, "on");
	// It floats over its pane's content: a web page showing there (a
	// chat's) leaves it uncovered.
	ui.set_native_hole(nodes.root, true);
	ui.set_attr(nodes.root, "hidden", true);
	ui.set_attr(nodes.query, "placeholder", tr!("stage.find.find_in_scrollback"));
	ui.set_attr(nodes.query, "aria-label", tr!("stage.find.find_in_scrollback"));
	for node in [nodes.case, nodes.word, nodes.regex, nodes.within, nodes.replace_row] {
		ui.set_attr(node, "hidden", true);
	}
	// The phone's own controls (shown by `term-find.css` only there): ↑
	// steps up the scrollback to older matches, ↓ down to newer ones.
	ui!(retain ui, nodes.row =>
		<span class="tn-find-ph">
			<button class="tn-find-step tp-press tp-btn" data-preserve-focus="" aria-label={tr!("stage.find.previous_match")}
				 on:click={|doc: &mut Document, _: &mut Event| {
					crate::view::defer(doc, |app| step_up(app, true));
				 }}><i:chev-up/></button>
			<button class="tn-find-step down tp-press tp-btn" data-preserve-focus="" aria-label={tr!("stage.find.next_match")}
				 on:click={|doc: &mut Document, _: &mut Event| {
					crate::view::defer(doc, |app| step_up(app, false));
				 }}><i:chev-up/></button>
			<button class="tn-find-done tp-press tp-btn"
				 on:click={FindAction::Close}>{tr!("stage.find.done")}</button>
		</span>
	);
	ui.on(nodes.root, EventKind::KeyDown, bar_keydown);
	// Tab and ⇧Tab cycle the bar's field and buttons, never into a grid.
	ui.set_focus_boundary(nodes.root, true);
	ui.on(nodes.root, EventKind::PointerEnter, |doc, _| {
		crate::view::defer(doc, |app| app.find.hovered = true);
	});
	ui.on(nodes.root, EventKind::PointerLeave, |doc, _| {
		crate::view::defer(doc, |app| {
			app.find.hovered = false;
			follow(app);
		});
	});
	ui.on_action::<FindAction>(nodes.root, |doc, act| match act {
		FindAction::Changed => {
			crate::view::defer(doc, apply);
			true
		},
		FindAction::Step(direction) => {
			let back = *direction == FindDirection::Next;
			crate::view::defer(doc, move |app| step(app, back));
			true
		},
		FindAction::Close => {
			crate::view::defer(doc, close);
			true
		},
		FindAction::Toggle(_)
		| FindAction::Replace(_)
		| FindAction::SubmitGoto
		| FindAction::OpenReplace
		| FindAction::ToggleReplace => false,
	});
	#[cfg(native)]
	ui.on_action::<AsyncSearchAction>(nodes.root, |doc, act| {
		let generation = act.0;
		crate::view::defer(doc, move |app| start_async_search(app, generation));
		true
	});
	app.find.bar = Some(bar);
}

/// Opens the bar on the focused pane (moves it there when open on
/// another), focuses the query and selects it, so typing replaces the
/// last search.
pub fn open(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	super::menus::close(app);
	if let Some(old) = app.find.pane.filter(|&p| p != id) {
		unmark(app, old);
	}
	app.find.pane = Some(id);
	let nodes = app.find.bar().nodes();
	let (root, input) = (nodes.root, nodes.query);
	let prompt = if super::browser::web(app, id).is_some() {
		tr!("stage.browser.find_on_page")
	} else {
		tr!("stage.find.find_in_scrollback")
	};
	app.ui.set_attr(input, "placeholder", prompt.clone());
	app.ui.set_attr(input, "aria-label", prompt);
	app.find.bar().refresh_keys(&mut app.ui);
	app.ui.remove_attr(root, "hidden");
	app.ui.show_top_layer(
		root,
		stencil_ui::top_layer::LayerTier::StageOverlay,
		stencil_ui::top_layer::InputTrap::None,
	);
	app.ui
		.on_layer_dismiss(root, |doc| crate::view::defer(doc, close));
	let on_phone = phone::on(app);
	docked(app, on_phone);
	sync(app);
	app.ui.focus(input);
	app.ui.select_input(input);
	apply(app);
}

/// Find pressed again while the bar has the keyboard (⌘F ⌘F): the bar
/// closes and its query goes on to the project search
/// ([`super::search::widen`]).
pub fn widen(app: &mut Tern) {
	let query = app.find.bar().query(&app.ui).to_owned();
	close(app);
	super::search::widen(app, &query);
}

/// Closes the bar and clears the marks.
pub fn close(app: &mut Tern) {
	let Some(id) = app.find.pane.take() else {
		return;
	};
	unmark(app, id);
	docked(app, false);
	let root = app.find.bar().nodes().root;
	let inside = app
		.ui
		.focused()
		.is_some_and(|f| app.ui.inclusive_ancestors(f).any(|n| n == root));
	app.ui.hide_top_layer(root);
	app.ui.set_attr(root, "hidden", true);
	if inside {
		// Focus never stays on the hidden bar: back to the pane searched.
		app.ui.blur();
		super::stage::focus_grid(app);
	}
	app.render();
}

/// Marks the phone's docked bar open (`on`) or closed: `#panel.ph-finding`,
/// which stops the pane above it.
fn docked(app: &mut Tern, on: bool) {
	app.ui.toggle_class(app.regions.panel, "ph-finding", on);
}

/// Whether the bar is open.
pub const fn is_open(app: &Tern) -> bool {
	app.find.pane.is_some()
}

/// Whether the bar (its query field or a button) has keyboard focus.
pub fn has_focus(app: &Tern) -> bool {
	is_open(app)
		&& app.ui.focused().is_some_and(|f| {
			let root = app.find.bar().nodes().root;
			app.ui.inclusive_ancestors(f).any(|n| n == root)
		})
}

/// The query, match count, current match (1-based) and how far the bar
/// moved out of its way (automation state). On a browser page, what its
/// engine counted (0 while it has not said).
pub fn state(app: &Tern) -> Option<(String, usize, Option<usize>, f32)> {
	let f = &app.find;
	let query = || f.bar().query(&app.ui).to_owned();
	if f.page.page.is_some() {
		return f
			.pane
			.map(|_| (query(), f.page.count.unwrap_or_default(), f.page.current, f.nudge));
	}
	f.pane
		.map(|_| (query(), total_hits(&f.hits), f.current.map(|i| i + 1), f.nudge))
}

/// Finds on browser block `id`'s shown page, when the pane is one: the
/// query from the top (`backwards` `None`), else the next match down
/// (`false`) or up (`true`). Whether it was a browser block.
fn page_find(app: &mut Tern, id: u64, backwards: Option<bool>) -> bool {
	let Some(page) = super::browser::web(app, id).and_then(|web| web.page(&app.ui)) else {
		return false;
	};
	let text = app.find.bar().query(&app.ui).to_owned();
	if text.is_empty() {
		// Nothing to step to; a query cleared clears the page's marks.
		if backwards.is_none() {
			clear_page(app);
			show_page(app);
		}
		return true;
	}
	if let Some(old) = app.find.page.page.filter(|&old| old != page) {
		app.automation
			.web_calls()
			.call(old, WebCall::Find { text: String::new(), backwards: None });
	}
	if backwards.is_some() {
		touch::haptic(app, Haptic::Selection);
	} else {
		app.find.page.count = None;
		app.find.page.current = None;
	}
	let call = app
		.automation
		.web_calls()
		.call(page, WebCall::Find { text, backwards });
	app.find.page.page = Some(page);
	app.find.page.call = Some(call);
	true
}

/// ↑ (`up`) or ↓ on the phone's bar: an older or newer match in
/// scrollback, the previous or next one on a page.
fn step_up(app: &mut Tern, up: bool) {
	let pane = app.find.pane;
	match pane {
		Some(id) if page_find(app, id, Some(up)) => {},
		Some(_) => step(app, up),
		None => {},
	}
}

/// Clears the marks of the page searched last, forgetting its search.
fn clear_page(app: &mut Tern) {
	if let Some(page) = app.find.page.page.take() {
		app.automation
			.web_calls()
			.call(page, WebCall::Find { text: String::new(), backwards: None });
	}
	app.find.page = PageFind::default();
}

/// The page's engine answered a find (`report`, an answer to the last
/// call): the bar shows its count. Whether the report was the find's.
pub fn page_answered(app: &mut Tern, report: &WebReport) -> bool {
	let WebReport::Answer { call, result } = report else {
		return false;
	};
	if app.find.page.call != Some(*call) {
		return false;
	}
	app.find.page.call = None;
	let (count, current) = match result {
		Ok(WebAnswer::Find { count, current }) => (Some(*count), *current),
		// Found, the engine not saying how often; or it cannot find.
		Ok(_) => (None, None),
		Err(why) => {
			tracing::debug!(why, "the page cannot find");
			(None, None)
		},
	};
	if count == Some(0) && app.find.page.count != Some(0) {
		touch::haptic(app, Haptic::Warning);
	}
	app.find.page.count = count;
	app.find.page.current = current;
	show_page(app);
	true
}

/// Shows what the page's engine counted on the bar.
fn show_page(app: &mut Tern) {
	let PageFind { count, current, .. } = app.find.page;
	let text = match (count, current) {
		(Some(0), _) => tr!("stage.find.no_matches").into_owned(),
		(Some(n), Some(i)) => format!("{i}{}", tr!("stage.find.of_total", count = n)),
		(Some(n), None) => tr!("stage.find.matches", count = n),
		(None, _) => String::new(),
	};
	let root = app.find.bar().nodes().root;
	app.find
		.bar
		.as_mut()
		.expect("mounted find bar")
		.set_count(&mut app.ui, &text);
	app.ui.toggle_class(root, "none", count == Some(0));
}

/// Types `query` into the open bar (automation).
pub fn set_query(app: &mut Tern, query: &str) {
	app.find.bar().set_query(&mut app.ui, query);
	apply_sync(app);
}

/// Keeps the bar at its pane's top-right corner; closes it when the pane is
/// gone or no longer visible.
pub fn sync(app: &mut Tern) {
	let Some(id) = app.find.pane else {
		return;
	};
	let floating = super::pip::rect_of(app, id);
	let rect = floating.or_else(|| {
		app.session.tab().and_then(|t| {
			if t.zoomed {
				return (t.focus == id).then_some(crate::layout::FULL);
			}
			t.root
				.layout(crate::layout::FULL)
				.0
				.into_iter()
				.find(|(p, _)| *p == id)
				.map(|(_, r)| r)
		})
	});
	let root = app.find.bar().nodes().root;
	let Some(r) = rect else {
		app.find.pane = None;
		unmark(app, id);
		docked(app, false);
		app.ui.set_attr(root, "hidden", true);
		return;
	};
	app.find.place = Vec2::new((1.0 - r.x - r.w) * 100.0, r.y * 100.0);
	place(app);
	let multi = app.session.tab().is_some_and(|t| t.laid().len() > 1);
	let headed = app.session.settings.pane_headers.shows(multi);
	app.ui
		.toggle_class(root, "below-head", headed && floating.is_none());
	app.ui.toggle_class(root, "below-strip", floating.is_some());
}

/// Writes the bar's position: its corner of the pane, moved down by the
/// nudge (window px, written over the bar's zoom: `super::zoom`). The
/// phone's docked bar has its place in `term-find.css`.
fn place(app: &mut Tern) {
	let root = app.find.bar().nodes().root;
	let Find { nudge, place: Vec2 { x: right, y: top }, .. } = app.find;
	if phone::on(app) {
		app.ui.set_style(root, "");
		return;
	}
	let nudge = nudge / super::zoom::factor(app);
	let edge = |pct: f32, px: f32| {
		Length::Calc(CssBox::new(Calc::Sum(
			CssBox::new(Calc::Leaf(Length::Percent(pct))),
			CssBox::new(Calc::Leaf(Length::Px(px))),
		)))
	};
	app.ui.set_style(
		root,
		InlineStyle::new()
			.with(P::Right, edge(right, 12.0))
			.with(P::Top, edge(top, 10.0))
			.with(P::Transform, Transform::translate_y(nudge)),
	);
}

/// A frame while open: moves the bar out of the current match's way (or
/// back) unless the pointer rests on it.
pub fn follow(app: &mut Tern) {
	let Some(id) = app.find.pane else {
		return;
	};
	if complete_cold(app, id) {
		return;
	}
	// Wake, restart or another hibernation can replace the entire
	// transcript while a page is on its way. Never resolve the old match
	// against a different (or no longer paged) surface.
	if let Some((snapshot, mirror_gen, _)) =
		app.find.cached.as_ref().and_then(|c| c.archive.as_ref())
		&& app
			.session
			.pane(id)
			.and_then(|p| p.hibernate_meta.as_ref())
			.is_none_or(|meta| meta.snapshot != *snapshot || meta.mirror_gen != *mirror_gen)
	{
		app.find.cached = None;
		app.find.pending = false;
		app.find.hits.clear();
		app.find.current = None;
		apply_sync(app);
		return;
	}
	let current = app
		.find
		.current
		.and_then(|i| hit_at(&app.find.hits, i))
		.map(|(h, occ)| (h.clone(), occ));
	// The chunk a cold match waited for is in: the match is a node now.
	if app.find.pending
		&& let Some((Hit::ColdBlock { chunk, block_id, .. }, occurrence)) = &current
		&& !unloaded(&app.session, id, *chunk)
	{
		resolve_cold(app, id, block_id, *occurrence);
		return;
	}
	if app.find.pending
		&& let Some((Hit::Node(n), _)) = &current
	{
		let Tern { ui, session, stage, find, .. } = &mut *app;
		if let Some((top, h)) = stage.surfaces(id).and_then(|views| views.hit_offset(n.key))
			&& let (Some(term), Some(handle)) =
				(session.pane_mut(id).and_then(|p| p.term.as_mut()), stage.grid_handle(id))
		{
			handle.with_term(ui, Some(term), |grid, ui, term| {
				if let Some(term) = term {
					grid.reveal(ui, term, Target::Block { key: n.key, top, h }, Align::Third);
				}
			});
			find.pending = false;
		}
	}
	if app.find.hovered || phone::on(app) {
		return;
	}
	let Tern { ui, stage, find, .. } = app;
	let hit: Option<gfx::Rect> = match current {
		Some((Hit::Node(n), _)) => stage
			.surfaces(id)
			.and_then(|views| views.hit_rect(ui, n.key)),
		_ => stage
			.grid_handle(id)
			.and_then(|h| h.with_grid(ui, |g, ui| g.hit_rect(ui)))
			.flatten(),
	};
	let bar = ui.rect_now(find.bar().nodes().root).raw();
	// The bar where it sits without the nudge.
	let top = bar.y - find.nudge;
	// Where the stage ends: a match too tall to step past (a whole block
	// running to the foot) keeps the bar home instead of sending it out of
	// the window.
	let bounds = ui.rect_now(stage.root()).raw();
	let foot = bounds.y + bounds.h;
	let wanted = hit.map_or_default(|h| {
		let across = h.x < bar.x + bar.w && h.x + h.w > bar.x;
		let covers = h.y < top + bar.h + DODGE_GAP && h.y + h.h > top - DODGE_GAP;
		let step = (h.y + h.h + DODGE_GAP - top).max(0.0);
		if across && covers && top + step + bar.h <= foot {
			step
		} else {
			0.0
		}
	});
	if (wanted - app.find.nudge).abs() >= 0.5 {
		app.find.nudge = wanted;
		app.ui
			.toggle_class(app.find.bar().nodes().root, "dodged", wanted > 0.0);
		place(app);
	}
}

/// Clears pane `id`'s marks and the current match.
/// Cancels any debounced or running background scrollback search.
fn cancel_search(app: &mut Tern, pane: Option<u64>) {
	if let Some(id) = pane
		&& let Some(p) = app.session.pane_mut(id)
	{
		p.cold_search = None;
	}
	app.find.generation = app.find.generation.wrapping_add(1);
	#[cfg(native)]
	{
		app.find.cancel.store(true, Ordering::Relaxed);
		app.find.pending_rx = None;
	}
}

fn unmark(app: &mut Tern, id: u64) {
	clear_page(app);
	cancel_search(app, Some(id));
	app.find.cached = None;
	app.find.hits.clear();
	app.find.current = None;
	app.find.pending = false;
	app.find.nudge = 0.0;
	app.ui.remove_class(app.find.bar().nodes().root, "dodged");
	let Tern { ui, session, stage, .. } = app;
	if let Some(term) = session.pane_mut(id).and_then(|p| p.term.as_mut()) {
		term.screen_mut().set_marker(None);
		if let Some(handle) = stage.grid_handle(id) {
			handle.with_grid(ui, |grid, ui| grid.set_hit(ui, term, None));
		}
		if let Some(views) = stage.surfaces_only_mut(id) {
			views.pin_find(None);
			views.set_hit(ui, None);
		}
	}
}

/// Merge just the current generation's answer. Paging may have loaded
/// some matches during the scan; search those as real nodes instead.
fn complete_cold(app: &mut Tern, id: u64) -> bool {
	let Some(pane) = app.session.pane_mut(id) else {
		return false;
	};
	let Some(found) = pane
		.cold_search
		.as_mut()
		.filter(|s| s.generation == app.find.generation)
		.and_then(|s| s.hits.take())
	else {
		return false;
	};
	pane.cold_search = None;
	let Some((_, _, archive)) = app.find.cached.as_mut().and_then(|c| c.archive.as_mut()) else {
		return false;
	};
	archive.extend(found);
	let current = app
		.find
		.current
		.and_then(|i| hit_at(&app.find.hits, i))
		.map(|(h, occ)| (h.clone(), occ));
	refresh_nodes(app, id);
	app.find.current = current
		.and_then(|(was, occ)| ordinal_of(&app.find.hits, &was, occ))
		.or_else(|| total_hits(&app.find.hits).checked_sub(1));
	if app.find.hits.is_empty() {
		touch::haptic(app, Haptic::Warning);
	}
	show(app, id);
	true
}

/// Replace cold counts for newly loaded pages with their actual matches
/// without asking the daemon to scan the same archive again.
fn refresh_nodes(app: &mut Tern, id: u64) {
	let (Some(term), Some(query), Some(views)) = (
		app.session.pane(id).and_then(|p| p.term.as_ref()),
		app.find.query.as_ref(),
		app.stage.surfaces(id),
	) else {
		return;
	};
	let screen = term.screen();
	let Some(cache) = app.find.cached.as_mut() else {
		return;
	};
	let Some(surface) = screen.surfaces().hibernated() else {
		return;
	};
	let key = surface.key();
	let Some(row) = screen
		.anchors()
		.into_iter()
		.find_map(|(row, k)| (k == key).then_some(row))
	else {
		return;
	};
	cache.screen_version = screen.version();
	app.find.hits.retain(|hit| matches!(hit, Hit::Cells(..)));
	if let (Some(paged), Some((_, _, archive))) = (surface.paged(), &cache.archive) {
		for hit in archive
			.iter()
			.filter(|h| h.count > 0 && !paged.is_loaded(h.chunk))
		{
			app.find.hits.push(Hit::ColdBlock {
				key,
				row,
				chunk: hit.chunk,
				block_id: hit.block_id.clone(),
				count: hit.count as usize,
			});
		}
	}
	app.find.hits.extend(
		super::surface::find_hits(term, views, query)
			.into_iter()
			.map(Hit::Node),
	);
	order(&mut app.find.hits, screen);
}

fn searching(app: &Tern, id: u64) -> bool {
	app.session
		.pane(id)
		.and_then(|p| p.cold_search.as_ref())
		.is_some_and(|s| s.generation == app.find.generation)
}

/// Whether chunk `chunk` of pane `id`'s hibernated surface is still out of
/// the window (a cold match there waits for it).
fn unloaded(session: &Session, id: u64, chunk: u32) -> bool {
	session
		.pane(id)
		.filter(|p| p.hibernated)
		.and_then(|p| p.term.as_ref())
		.and_then(|t| t.screen().surfaces().hibernated()?.paged())
		.is_none_or(|paged| !paged.is_loaded(chunk))
}

/// The block of `doc`'s `main` holding node `id` (the node itself when it
/// is one).
fn main_block<'d>(doc: &'d stencil_term::surface::Document, id: &'d str) -> Option<&'d str> {
	let mut at = doc.get(id)?;
	loop {
		match at.parent() {
			Some("main") => return Some(at.id()),
			Some(parent) => at = doc.get(parent)?,
			None => return None,
		}
	}
}

/// Orders `hits` as `screen` shows them: by range row and, in its hibernated
/// surface, by archive chunk, so the matches of chunks still out count in
/// their place among the loaded ones (blocks past the archive last).
fn order(hits: &mut [Hit], screen: &Screen) {
	let Some((key, doc, paged)) = screen
		.surfaces()
		.hibernated()
		.and_then(|s| s.paged().map(|p| (s.key(), s.doc(), p)))
	else {
		hits.sort_by_key(Hit::row);
		return;
	};
	let chunk_of: HashMap<&str, u32> = paged
		.loaded
		.iter()
		.flat_map(|&chunk| {
			paged
				.chunk_blocks
				.get(chunk as usize)
				.into_iter()
				.flatten()
				.map(move |block| (block.as_str(), chunk))
		})
		.collect();
	// Stable: nodes keep document order at their anchor row.
	hits.sort_by_cached_key(|hit| {
		let chunk = match hit {
			Hit::Node(n) if n.key == key => main_block(doc, &n.id)
				.and_then(|block| chunk_of.get(block).copied())
				.unwrap_or(u32::MAX),
			Hit::ColdBlock { chunk, .. } => *chunk,
			Hit::Cells(..) | Hit::Node(_) => 0,
		};
		(hit.row(), chunk)
	});
}

/// Makes current the match a cold one became once its chunk was spliced
/// into pane `id` (the `occurrence`-th in block `block_id`, else the block's
/// last, else the same place in the list) and scrolls to it.
fn resolve_cold(app: &mut Tern, id: u64, block_id: &str, occurrence: usize) {
	let was = app.find.current;
	refresh_nodes(app, id);
	let hits = &app.find.hits;
	let total = total_hits(hits);
	let at = app
		.session
		.pane(id)
		.and_then(|p| p.term.as_ref())
		.and_then(|t| {
			let surface = t.screen().surfaces().hibernated()?;
			let (key, doc) = (surface.key(), surface.doc());
			let mut seen = 0usize;
			let mut found = None;
			let mut matched = 0usize;
			for h in hits {
				if matches!(h, Hit::Node(n)
					if n.key == key && main_block(doc, &n.id) == Some(block_id))
				{
					found = Some(seen);
					if matched == occurrence {
						break;
					}
					matched += 1;
				}
				seen += h.count();
			}
			found
		})
		.or_else(|| was.filter(|&i| i < total))
		.or_else(|| total.checked_sub(1));
	app.find.current = at;
	show(app, id);
}

/// Marks the query in pane `id` and collects its matches synchronously; false
/// without a running program.
fn search(app: &mut Tern, id: u64) -> bool {
	let _span = tracing::trace_span!("pane_find", id).entered();
	cancel_search(app, Some(id));
	let text = app.find.bar().query(&app.ui).to_owned();
	let marker = (!text.is_empty())
		.then(|| Marker::itext(&text, 1).ok())
		.flatten();
	let query = Query::new(&text);
	app.session
		.search_hibernated_surface(id, app.find.generation, &text);
	let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) else {
		return false;
	};
	let screen = term.screen_mut();
	// Folded command output holding a match opens, so its matches are
	// marked and counted with the rest.
	if let Some(marker) = &marker {
		screen.unfold_matches(marker);
	}
	screen.set_marker(marker);
	let screen_version = screen.version();
	let mut hits: Vec<Hit> = screen
		.marker_hits()
		.into_iter()
		.map(|(r, c, n)| Hit::Cells(r, c, n))
		.collect();
	if let (Some(query), Some(views)) = (&query, app.stage.surfaces(id)) {
		hits.extend(
			super::surface::find_hits(term, views, query)
				.into_iter()
				.map(Hit::Node),
		);
	}
	order(&mut hits, term.screen());
	app.find.hits = hits;
	app.find.query = query;
	app.find.cached = Some(SearchCache {
		pane: id,
		query: text,
		screen_version,
		archive: archive_hits(&app.session, id, &app.find.hits),
	});
	true
}

/// Marks the query synchronously, updates the count, and reveals the newest
/// match.
fn apply_sync(app: &mut Tern) {
	let Some(id) = app.find.pane else {
		return;
	};
	if page_find(app, id, None) {
		return;
	}
	search(app, id);
	// Matching nothing now (the bar not yet saying so) warns.
	let root = app.find.bar().nodes().root;
	if app.find.query.is_some()
		&& app.find.hits.is_empty()
		&& !searching(app, id)
		&& !app.ui.has_class(root, "none")
	{
		touch::haptic(app, Haptic::Warning);
	}
	app.find.current = total_hits(&app.find.hits).checked_sub(1);
	show(app, id);
}

/// Marks the query in the pane, counts the matches and makes the newest
/// the current one. Large scrollbacks highlight visible matches immediately
/// via the O(1) virtual marker and debounce the full scan onto a worker pool.
fn apply(app: &mut Tern) {
	let Some(id) = app.find.pane else {
		return;
	};
	if page_find(app, id, None) {
		return;
	}
	#[cfg(wasm)]
	let _ = id;
	#[cfg(native)]
	{
		let text = app.find.bar().query(&app.ui).to_owned();
		let history_len = app
			.session
			.pane(id)
			.and_then(|p| p.term.as_ref())
			.map_or(0, |t| t.screen().history_len());
		if !text.is_empty() && history_len > ASYNC_SEARCH_THRESHOLD {
			cancel_search(app, Some(id));
			app.find.cached = None;
			let marker = Marker::itext(&text, 1).ok();
			if let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) {
				// O(1) virtual marker highlights visible rows on frame 0.
				term.screen_mut().set_marker(marker);
			}
			let generation = app.find.generation;
			let root = app.find.bar().nodes().root;
			app.ui.debounce(root, SEARCH_DEBOUNCE_MS, move |doc| {
				doc.emit(root, AsyncSearchAction(generation));
			});
			return;
		}
	}
	apply_sync(app);
}

/// Dispatches an off-thread scrollback scan over an [`Arc`]-shared
/// [`stencil_term::SearchSnapshot`] once the typing debounce settles.
#[cfg(native)]
fn start_async_search(app: &mut Tern, generation: u64) {
	if app.find.generation != generation {
		return;
	}
	let Some(id) = app.find.pane else {
		return;
	};
	let text = app.find.bar().query(&app.ui).to_owned();
	if text.is_empty() {
		apply_sync(app);
		return;
	}
	let Some(marker) = Marker::itext(&text, 1).ok() else {
		return;
	};
	let Some(term) = app.session.pane_mut(id).and_then(|p| p.term.as_mut()) else {
		return;
	};
	let screen = term.screen_mut();
	screen.unfold_matches(&marker);
	screen.set_marker(Some(marker.clone()));
	let screen_version = screen.version();
	let snap = screen.search_snapshot();
	let cancel = Arc::new(AtomicBool::new(false));
	app.find.cancel = Arc::clone(&cancel);
	let (tx, rx) = flume::bounded(1);
	app.find.pending_rx = Some(rx);
	let wake = app.service_wake(Capability::Find);
	stencil_thread::pool(stencil_thread::Qos::User).spawn(move || {
		if let Some(hits) = snap.find_hits(&marker, &cancel) {
			let _ = tx.send(SearchDone { generation, pane: id, screen_version, query: text, hits });
			wake.wake();
		}
	});
}

/// Applies completed background scrollback search results
/// ([`Capability::Find`]).
#[cfg_attr(
	wasm,
	expect(clippy::missing_const_for_fn, reason = "native takes the worker's results")
)]
pub fn poll(app: &mut Tern) -> bool {
	#[cfg(wasm)]
	{
		let _ = app;
		false
	}
	#[cfg(native)]
	{
		let done = match app.find.pending_rx.as_ref().map(flume::Receiver::try_recv) {
			Some(Ok(done)) => {
				app.find.pending_rx = None;
				done
			},
			Some(Err(flume::TryRecvError::Disconnected)) => {
				app.find.pending_rx = None;
				return false;
			},
			Some(Err(flume::TryRecvError::Empty)) | None => return false,
		};
		if done.generation != app.find.generation || app.find.pane != Some(done.pane) {
			return false;
		}
		let query = Query::new(&done.query);
		let mut hits: Vec<Hit> = done
			.hits
			.into_iter()
			.map(|(r, c, n)| Hit::Cells(r, c, n))
			.collect();
		app.session
			.search_hibernated_surface(done.pane, done.generation, &done.query);
		let term = app.session.pane(done.pane).and_then(|p| p.term.as_ref());
		if let (Some(query), Some(term), Some(views)) = (&query, term, app.stage.surfaces(done.pane))
		{
			hits.extend(
				super::surface::find_hits(term, views, query)
					.into_iter()
					.map(Hit::Node),
			);
		}
		match term {
			Some(term) => order(&mut hits, term.screen()),
			None => hits.sort_by_key(Hit::row),
		}
		app.find.hits = hits;
		app.find.query = query;
		app.find.cached = Some(SearchCache {
			pane:           done.pane,
			query:          done.query,
			screen_version: done.screen_version,
			archive:        archive_hits(&app.session, done.pane, &app.find.hits),
		});
		let root = app.find.bar().nodes().root;
		if app.find.query.is_some()
			&& app.find.hits.is_empty()
			&& !searching(app, done.pane)
			&& !app.ui.has_class(root, "none")
		{
			touch::haptic(app, Haptic::Warning);
		}
		app.find.current = total_hits(&app.find.hits).checked_sub(1);
		show(app, done.pane);
		true
	}
}

/// Moves to the older (`back`) or newer match, wrapping around; reuses the
/// cached hit list in O(1) while the screen has not changed since.
pub fn step(app: &mut Tern, back: bool) {
	let Some(id) = app.find.pane else {
		return;
	};
	// A page reads down: the older match is the next one.
	if page_find(app, id, Some(!back)) {
		return;
	}
	let was = app
		.find
		.current
		.and_then(|i| hit_at(&app.find.hits, i))
		.map(|(h, occ)| (h.clone(), occ));
	let text = app.find.bar().query(&app.ui);
	let pane = app.session.pane(id);
	let version = pane
		.and_then(|p| p.term.as_ref())
		.map(|t| t.screen().version());
	let cache = app
		.find
		.cached
		.as_ref()
		.filter(|c| c.pane == id && c.query == text);
	let same_archive =
		cache
			.and_then(|c| c.archive.as_ref())
			.is_some_and(|(snapshot, mirror_gen, _)| {
				pane
					.and_then(|p| p.hibernate_meta.as_ref())
					.is_some_and(|m| m.snapshot == *snapshot && m.mirror_gen == *mirror_gen)
			});
	if cache.is_none_or(|c| Some(c.screen_version) != version) {
		if same_archive {
			// Splices and evictions change the screen version but not the
			// archive or the ordinal of the selected occurrence.
			refresh_nodes(app, id);
		} else if !search(app, id) {
			return;
		}
	}
	let n = total_hits(&app.find.hits);
	let feel = if n == 0 {
		app.find.current = None;
		Haptic::Warning
	} else {
		// Where the previous match is now (new output may have shifted it).
		let at = was
			.and_then(|(w, occ)| ordinal_of(&app.find.hits, &w, occ))
			.or_else(|| app.find.current.filter(|&i| same_archive && i < n));
		let wraps = if back {
			at == Some(0)
		} else {
			at == Some(n - 1)
		};
		app.find.current = Some(match (at, back) {
			(Some(i), true) => (i + n - 1) % n,
			(Some(i), false) => (i + 1) % n,
			(None, _) => n - 1,
		});
		if wraps {
			Haptic::Light
		} else {
			Haptic::Selection
		}
	};
	touch::haptic(app, feel);
	show(app, id);
}

/// Shows the count, scrolls the current match into view and emphasises it.
fn show(app: &mut Tern, id: u64) {
	let (n, current) = (total_hits(&app.find.hits), app.find.current);
	let query_empty = app.find.bar().query(&app.ui).is_empty() || (n == 0 && searching(app, id));
	let (at_text, of_text) = match (query_empty, n, current) {
		(true, ..) => (String::new(), String::new()),
		(false, 0, _) => (String::new(), tr!("stage.find.no_matches").into_owned()),
		(false, n, Some(i)) => ((i + 1).to_string(), tr!("stage.find.of_total", count = n)),
		(false, n, None) => (String::new(), tr!("stage.find.matches", count = n)),
	};
	let root = app.find.bar().nodes().root;
	app.find
		.bar
		.as_mut()
		.expect("mounted find bar")
		.set_count(&mut app.ui, &format!("{at_text}{of_text}"));
	app.ui.toggle_class(root, "none", !query_empty && n == 0);
	let hit = current
		.and_then(|i| hit_at(&app.find.hits, i))
		.map(|(h, _)| h.clone());
	let mut cold = None;
	let Tern { ui, session, stage, find, .. } = app;
	let (Some(term), Some(handle), Some(views)) = (
		session.pane_mut(id).and_then(|p| p.term.as_mut()),
		stage.grid_handle(id),
		stage.surfaces_only_mut(id),
	) else {
		return;
	};
	find.pending = false;
	let pin = match &hit {
		Some(Hit::ColdBlock { key, chunk, .. }) => Some((*key, *chunk)),
		Some(Hit::Node(n)) => term
			.screen()
			.surfaces()
			.get(n.key)
			.and_then(|s| Some((n.key, s.paged()?.chunk_of_block(main_block(s.doc(), &n.id)?)?))),
		_ => None,
	};
	views.pin_find(pin);
	match hit {
		Some(Hit::Cells(row, col, cols)) => {
			views.set_hit(ui, None);
			handle.with_grid(ui, |grid, ui| {
				grid.set_hit(ui, term, Some((row, col, cols)));
				grid.reveal(ui, term, Target::Row(row), Align::Third);
			});
		},
		Some(Hit::Node(n)) => {
			handle.with_grid(ui, |grid, ui| grid.set_hit(ui, term, None));
			let hit = surface_find::Hit {
				id:         n.id.clone(),
				occurrence: n
					.nth
					.zip(find.query.clone())
					.map(|(nth, query)| (query, nth)),
			};
			views.set_hit(ui, Some((n.key, &hit)));
			// Drawn, the view measures the match in its next fit and
			// `follow` scrolls to it; virtualized away, its node's
			// estimated place brings it near first.
			if views.rect(ui, n.key, &n.id).is_none() {
				let target = match views.offset(ui, term, n.key, &n.id) {
					Some((top, h)) => Target::Block { key: n.key, top, h },
					None => Target::Row(n.row),
				};
				handle.with_grid(ui, |grid, ui| grid.reveal(ui, term, target, Align::Third));
			}
			find.pending = true;
		},
		// Its chunk loads (the program stays asleep); `follow` makes the
		// match the node it becomes and scrolls there.
		Some(Hit::ColdBlock { chunk, .. }) => {
			views.set_hit(ui, None);
			handle.with_grid(ui, |grid, ui| grid.set_hit(ui, term, None));
			find.pending = true;
			cold = Some(chunk);
		},
		None => {
			views.set_hit(ui, None);
			handle.with_grid(ui, |grid, ui| grid.set_hit(ui, term, None));
		},
	}
	if let Some(chunk) = cold {
		app.session.request_surface_chunk(id, chunk);
	}
	follow(app);
}

/// The whole bar's keys: Tab / ⇧Tab cycle its field and buttons (never into
/// a grid), Esc closes from any of them.
fn bar_keydown(doc: &mut Document, ev: &mut Event) {
	if ev.key == Some(Key::Escape) {
		ev.prevent();
		ev.stop();
		crate::view::defer(doc, close);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn compressed_cold_block_ordinals_map_without_expanding() {
		let mut screen = stencil_term::Screen::with_config(80, 24, stencil_term::Config {
			surfaces: true,
			..Default::default()
		});
		screen.feed(b"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"inline\"}\x1b\\");
		let key = screen.surfaces().active_inline_id().expect("surface id");
		let hits = vec![
			Hit::Cells(0, 0, 1),
			Hit::ColdBlock { key, row: 1, chunk: 0, block_id: "b0".into(), count: 1000 },
			Hit::Cells(2, 0, 1),
		];
		assert_eq!(hits.len(), 3);
		assert_eq!(total_hits(&hits), 1002);
		assert_eq!(hit_at(&hits, 0), Some((&hits[0], 0)));
		assert_eq!(hit_at(&hits, 1), Some((&hits[1], 0)));
		assert_eq!(hit_at(&hits, 500), Some((&hits[1], 499)));
		assert_eq!(hit_at(&hits, 1000), Some((&hits[1], 999)));
		assert_eq!(hit_at(&hits, 1001), Some((&hits[2], 0)));
		assert_eq!(hit_at(&hits, 1002), None);
		assert_eq!(ordinal_of(&hits, &hits[1], 499), Some(500));
		assert_eq!(ordinal_of(&hits, &hits[2], 0), Some(1001));
	}
	use crate::settings::Settings;

	/// The query, selected (anchor, caret) in the bar's field.
	fn selection(app: &Tern) -> (usize, usize) {
		let input = app.ui.node(app.find.bar().nodes().query).input();
		(input.anchor(), input.caret())
	}

	/// Find pressed again while the bar has the keyboard (⌘F ⌘F) puts the
	/// bar away and searches the project for its query.
	#[test]
	fn find_again_widens_to_the_project() {
		use crate::view::{commands::Command, search};

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		Command::Find.run(&mut app);
		set_query(&mut app, "needle");
		assert!(has_focus(&app));
		Command::Find.run(&mut app);
		app.drain_deferred();
		assert!(!is_open(&app));
		assert!(search::has_focus(&app));
		assert_eq!(search::state(&app).expect("open")["query"], "needle");
	}

	/// Opening an open bar again selects the query kept from the last
	/// search, so typing replaces it.
	#[test]
	fn opening_again_selects_the_query() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		open(&mut app);
		set_query(&mut app, "needle");
		assert_eq!(selection(&app), (6, 6));
		open(&mut app);
		assert!(is_open(&app));
		assert_eq!(app.ui.input_value(app.find.bar().nodes().query), "needle");
		assert_eq!(selection(&app), (0, 6));
		close(&mut app);
		open(&mut app);
		assert_eq!(selection(&app), (0, 6));
	}

	/// tern-sdk#663: over a browser block the bar finds with the page's
	/// engine. The count is its last answer's, an answer to a find since
	/// superseded is dropped, a query matching nothing says so, and closing
	/// clears the page's marks.
	#[test]
	fn a_browser_page_is_found_by_its_engine_and_stale_answers_are_dropped() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let id = app
			.session
			.new_browser("https://example.com/", crate::session::file::Where::Tab);
		app.render();
		open(&mut app);
		assert_eq!(app.find.pane, Some(id));
		let answer = |call, count, current| WebReport::Answer {
			call,
			result: Ok(WebAnswer::Find { count, current }),
		};
		set_query(&mut app, "needle");
		let first = app.find.page.call.expect("a find on the page");
		// ⌘G / ↵: the next match down the page.
		step(&mut app, true);
		let next = app.find.page.call.expect("a step on the page");
		assert_ne!(first, next);
		assert!(!page_answered(&mut app, &answer(first, 9, Some(1))), "superseded");
		assert!(page_answered(&mut app, &answer(next, 9, Some(2))));
		let (query, count, current, _) = state(&app).expect("open");
		assert_eq!((query.as_str(), count, current), ("needle", 9, Some(2)));
		set_query(&mut app, "nothing");
		let none = app.find.page.call.expect("a new query");
		assert!(page_answered(&mut app, &answer(none, 0, None)));
		assert!(app.ui.has_class(app.find.bar().nodes().root, "none"));
		close(&mut app);
		assert!(app.find.page.page.is_none(), "closing clears the page's marks");
	}

	/// Run the window's layout rounds: a lens measures its match after the
	/// layout effects for its newly mounted rows have run.
	fn frame(app: &mut Tern) {
		app.render();
		stencil_window::update(app, 0.0);
	}

	/// A far end that takes nothing.
	struct Quiet;

	impl stencil_term::Link for Quiet {
		fn write(&mut self, _: &[u8]) {}

		fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

		fn paste(&mut self, _: &str, _: Vec<(String, Vec<u8>)>) {}

		fn exit_status(&mut self) -> Option<i32> {
			None
		}

		fn clear(&mut self) {}
	}

	/// A lens block's native view is searched: each match in it counts, and
	/// the current one is marked where the view draws it rather than the
	/// block ringed whole.
	#[test]
	fn matches_in_a_lens_blocks_native_view_are_counted_and_marked() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let id = app.session.focus_id().expect("a pane");
		let lenses = std::sync::Arc::new(tern_lens::Registry::default());
		let config = crate::profile::config(stencil_term::Theme::default(), 1000, lenses);
		let mut screen = stencil_term::Screen::with_config(80, 24, config);
		screen.set_surface_env(stencil_term::SurfaceEnv {
			enabled: true,
			lenses: true,
			..stencil_term::SurfaceEnv::default()
		});
		let inbox = stencil_term::Inbox::new();
		app.session.pane_mut(id).expect("the pane").term =
			Some(stencil_term::Terminal::remote(screen, Quiet, &inbox));
		inbox.push(
			b"\x1b]133;A\x07$ \x1b]133;C;cmdline=env\x07OTHER=straw\r\nFOUND=needle\r\nTWICE=a needle, a needle\r\n\x1b]133;D;0\x07",
		);
		app.session.poll();
		frame(&mut app);
		open(&mut app);
		set_query(&mut app, "needle");
		frame(&mut app);
		frame(&mut app);
		assert_eq!(state(&app).map(|(_, n, at, _)| (n, at)), Some((3, Some(3))));
		let Some(Hit::Node(hit)) = app.find.hits.last() else {
			panic!("the newest match is in the block: {:?}", app.find.hits);
		};
		assert!(hit.id.starts_with("native"), "a node of the native view: {hit:?}");
		assert_eq!(hit.nth, Some(2));
		let marks = app.ui.query_all(".sf-find-mark").expect("a selector");
		assert_eq!(marks.len(), 1, "the current match is marked in the view");
	}

	#[test]
	fn cold_find_ignores_late_results_and_keeps_the_requested_page_through_reveal() {
		use crate::daemon::wire::{Reply, SurfaceSearchHit};
		let super::super::stage::tests::Asleep { mut app, pane, archive, client, .. } =
			super::super::stage::tests::asleep();
		// As in production two tail pages are resident. The distant query
		// page is beyond both the retained neighbor and the eviction margin.
		let neighbor = archive.header.chunks.len() as u32 - 2;
		app.session.request_surface_chunk(pane, neighbor);
		client.replay(Reply::SurfaceChunk {
			pane:     crate::session::hosts::native(pane),
			snapshot: 42,
			chunk:    neighbor,
			bytes:    bytes::Bytes::copy_from_slice(archive.raw_chunk(neighbor).unwrap()),
		});
		app.session.poll();
		app.ui.set_viewport(820.0, 320.0, 1.0);
		frame(&mut app);
		open(&mut app);
		set_query(&mut app, "unrelated");
		let old = app.find.generation;
		set_query(&mut app, "Question 0");
		let current = app.find.generation;
		let native = crate::session::hosts::native(pane);
		let answer = |id, snapshot| Reply::SurfaceSearch {
			id,
			pane: native,
			snapshot,
			hits: vec![SurfaceSearchHit { chunk: 0, block_id: "p0".into(), count: 1 }],
		};
		client.replay(answer(old, 42));
		client.replay(answer(current, 41));
		app.session.poll();
		follow(&mut app);
		assert!(app.find.hits.is_empty(), "neither stale reply belongs to this query");
		client.replay(answer(current, 42));
		app.session.poll();
		follow(&mut app);
		assert!(matches!(app.find.hits.as_slice(), [Hit::ColdBlock { chunk: 0, count: 1, .. }]));
		let page = |snapshot| Reply::SurfaceChunk {
			pane: native,
			snapshot,
			chunk: 0,
			bytes: bytes::Bytes::copy_from_slice(archive.raw_chunk(0).unwrap()),
		};
		client.replay(page(41));
		app.session.poll();
		assert!(unloaded(&app.session, pane, 0), "stale page must not consume this request");
		client.replay(page(42));
		app.session.poll();
		frame(&mut app);
		frame(&mut app);
		assert!(!unloaded(&app.session, pane, 0));
		assert!(matches!(app.find.hits.as_slice(), [Hit::Node(n)] if n.id == "p0"));
		assert!(!app.session.pane(pane).unwrap().waking);
	}

	#[test]
	fn next_advances_in_archive_order_after_each_cold_page_arrives() {
		use crate::daemon::wire::Reply;
		let super::super::stage::tests::Asleep { mut app, pane, archive, client, .. } =
			super::super::stage::tests::asleep();
		frame(&mut app);
		open(&mut app);
		set_query(&mut app, "Question");
		let native = crate::session::hosts::native(pane);
		let loaded = &app
			.session
			.pane(pane)
			.unwrap()
			.hibernate_meta
			.as_ref()
			.unwrap()
			.loaded;
		let hits = archive
			.search_text("Question", false, loaded)
			.into_iter()
			.map(|h| SurfaceSearchHit { chunk: h.chunk, block_id: h.block_id, count: h.count })
			.collect();
		client.replay(Reply::SurfaceSearch {
			id: app.find.generation,
			pane: native,
			snapshot: 42,
			hits,
		});
		app.session.poll();
		follow(&mut app);
		for turn in 0..10 {
			step(&mut app, false);
			if let Some((Hit::ColdBlock { chunk, .. }, _)) =
				hit_at(&app.find.hits, app.find.current.unwrap())
			{
				let chunk = *chunk;
				client.replay(Reply::SurfaceChunk {
					pane: native,
					snapshot: 42,
					chunk,
					bytes: bytes::Bytes::copy_from_slice(archive.raw_chunk(chunk).unwrap()),
				});
				app.session.poll();
				frame(&mut app);
			}
			match hit_at(&app.find.hits, app.find.current.unwrap()).map(|(h, _)| h) {
				Some(Hit::Node(n)) => assert_eq!(n.id, format!("p{turn}")),
				other => panic!("expected prompt {turn}, got {other:?}"),
			}
		}
	}

	/// In a sleeping pane's paged surface, the matches its daemon counted
	/// in chunks still out of the window take their chunk's place before
	/// the loaded chunks' matches, oldest first; stepping onto one asks for
	/// its chunk instead of waking the program.
	#[test]
	fn find_orders_cold_chunk_hits_alongside_loaded_surface_hits_without_waking() {
		let super::super::stage::tests::Asleep { mut app, pane, archive, client, .. } =
			super::super::stage::tests::asleep();
		frame(&mut app);
		open(&mut app);
		set_query(&mut app, "Needle");
		frame(&mut app);
		frame(&mut app);
		let loaded = app.find.hits.clone();
		let (key, row) = loaded
			.iter()
			.find_map(|h| match h {
				Hit::Node(n) => Some((n.key, h.row())),
				_ => None,
			})
			.expect("the loaded chunk's matches are nodes");
		let screen = app
			.session
			.pane(pane)
			.and_then(|p| p.term.as_ref())
			.expect("its terminal")
			.screen();
		let paged = screen
			.surfaces()
			.hibernated()
			.and_then(|s| s.paged())
			.expect("its paged surface");
		let cold: Vec<u32> = (0..paged.chunks.len() as u32)
			.filter(|&c| !paged.is_loaded(c))
			.collect();
		assert!(!cold.is_empty(), "chunks stay out of the window");
		// The daemon's counts, given out of order.
		let mut hits = loaded.clone();
		for &chunk in cold.iter().rev() {
			hits.push(Hit::ColdBlock {
				key,
				row,
				chunk,
				block_id: archive.header.chunks[chunk as usize].first_block_id.clone(),
				count: 1,
			});
		}
		order(&mut hits, screen);
		let (older, rest) = hits.split_at(cold.len());
		let chunks: Vec<u32> = older
			.iter()
			.filter_map(|h| match h {
				Hit::ColdBlock { chunk, .. } => Some(*chunk),
				_ => None,
			})
			.collect();
		assert_eq!(chunks, cold, "cold matches come first, in chunk order");
		assert_eq!(rest, &loaded[..], "the loaded matches follow in their order");

		let first = cold[0];
		app.find.hits = hits;
		app.find.current = Some(0);
		show(&mut app, pane);
		assert!(app.find.pending, "the match waits for its chunk");
		let p = app.session.pane(pane).expect("the pane");
		assert!(p.pending_chunks.contains(&first), "its chunk is asked for");
		assert!(p.hibernated && !p.waking, "finding never wakes it");
		app.session.restart(pane);
		super::super::stage::tests::confirm_restart(&mut app, &client, pane);
		follow(&mut app);
		assert!(app.find.hits.is_empty(), "the restarted terminal has no archived matches");
		assert!(!app.find.pending);
	}
}

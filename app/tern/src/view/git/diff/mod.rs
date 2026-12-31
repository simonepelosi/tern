//! The diff surface: one file's change, whole content or history, expanded
//! over the graph inside a git block while the repository's
//! `RepoSession::open` is set.
//!
//! - [`head`]: the header (path, stats, Diff / File / History, staged /
//!   unstaged, split / unified, hunk navigation, find, stage, Edit, close), the
//!   find bar and the floating bar for picked lines.
//! - [`body`]: the virtualized rows (unified, split, or the provisional file
//!   view of a diff still streaming in; the whole file is the read-only code
//!   view, [`super::editor`]) with background syntax highlighting
//!   ([`stencil_highlight::Job`]), intraline marks, find hits, line picking,
//!   the unchanged lines folded into gap rows around the hunks (and revealed on
//!   demand) and the load / binary / error states; [`model`] maps visual rows
//!   to diff rows.
//! - [`media`]: old / new sides of media changes in two linked media viewers
//!   (pictures, 3D models, PDF, video, audio) and the text, too-large and
//!   missing-LFS cards.
//! - [`rendered`]: a Markdown file's change drawn as documents, its changed
//!   blocks and words marked (Rendered Markdown), in place of the rows.
//! - [`minimap`]: the shared overlay scrollbar (`.kit-bar`) over the rows,
//!   carrying find-hit marks while searching and change bands while every
//!   unchanged line shows.
//! - [`history`]: the file's commits (History mode).
//! - [`phone`]: the page it is on the phone: one control row, a pinned hunk bar
//!   and a floating thumb bar instead of the header and the floating
//!   picked-lines bar; [`sheets`]: its View and changed-files sheets.
//! - [`snippet`]: the selected or picked lines as a patch of just them, for
//!   Send Selection to Agent ([`crate::view::file::send`]).
//! - [`comments`]: a review's comments on lines: the composer, and what the
//!   comments' buttons and the comment key do (the rows under the lines are
//!   [`body`]'s).
//!
//! The surface and its controls stay mounted across changes. The rows bind
//! only the document's demand, using the file blocks' text size.

pub(in crate::view::git) mod body;
mod comments;
mod head;
mod history;
pub mod media;
mod minimap;
mod phone;
pub mod rendered;
mod sheets;
mod snippet;

use stencil_code::find::{FindAction, FindBar, FindBarNodes, FindDirection, FindOption, FindSkin};
use stencil_git::{
	model::Scope,
	repo::{Open, OpenMode},
};
use stencil_i18n::tr;
use stencil_kit::{Scrollbar, ScrollbarHandle};
use stencil_math::Vec2;
use stencil_ui::{Document, EventKind, Key, Modifiers, NodeId, ScrollBehavior, ScrollPhase, ui};

pub use self::{
	body::{
		Land, Step, cursor_hunk, decided, expand_context, land, landing, move_cursor,
		toggle_all_context,
	},
	comments::{comment, target},
	head::{cycle_whitespace, hunk, step_file, toggle_blame},
	sheets::{files_sheet, view_sheet},
	snippet::DiffSnippet,
};
use super::{Origin, dialog, editor};
use crate::{
	session::hosts,
	settings::Settings,
	view::{Tern, diff, file::FileRef},
};

/// Long-lived renderer endpoints: the surface, scroll viewport, virtual
/// model and shared scrollbar. The markup owns the ordinary presentation slots.
#[derive(Clone, Copy, Debug)]
struct Nodes {
	root:   NodeId,
	scroll: NodeId,
	space:  NodeId,
	bar:    Option<ScrollbarHandle>,
}

impl Default for Nodes {
	fn default() -> Self {
		Self {
			root:   NodeId::default(),
			scroll: NodeId::default(),
			space:  NodeId::default(),
			bar:    None,
		}
	}
}

/// Resolve a fixed, direct child of the frame. Never search through the
/// virtualized rows, code editor or media viewers.
fn child(ui: &Document, host: NodeId, class: &str) -> NodeId {
	ui.children(host)
		.iter()
		.copied()
		.find(|&el| ui.has_class(el, class))
		.expect("a mounted diff owns its frame slots")
}

impl Nodes {
	fn body(self, ui: &Document) -> NodeId {
		ui.parent(self.view(ui)).expect("view inside diff body")
	}

	fn view(self, ui: &Document) -> NodeId {
		ui.parent(self.scroll).expect("scroller inside diff view")
	}

	fn history(self, ui: &Document) -> NodeId {
		child(ui, child(ui, self.body(ui), "kd-hist"), "kd-hscr")
	}

	fn history_head(self, ui: &Document) -> NodeId {
		child(ui, child(ui, self.body(ui), "kd-hist"), "kd-hist-h")
	}
}

/// A git block's mounted diff surface.
#[derive(Default)]
pub struct Diff {
	/// Mounted nodes.
	n:        Nodes,
	/// Whether a file was open at the last sync (enter animation).
	open:     bool,
	/// Row state.
	body:     body::Body,
	/// What the scrollbar's change bands stand for.
	bands:    Vec<minimap::Band>,
	/// History list state.
	history:  history::History,
	/// Uploaded image previews.
	media:    media::Media,
	/// A Markdown change drawn rendered.
	rendered: rendered::Rendered,
	/// The unrounded text size (px) while a pinch is under way.
	pinch:    Option<f32>,
	/// The comment being written (a review's).
	draft:    Option<comments::Draft>,
}

/// A step of the diff text size (⌘+ / ⌘- / ⌘0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zoom {
	/// One pixel larger.
	In,
	/// One pixel smaller.
	Out,
	/// The default size.
	Reset,
}

/// Git block `id`'s diff surface.
fn surface(app: &Tern, id: u64) -> Option<&Diff> {
	super::view(app, id).map(|v| &v.diff)
}

/// Git block `id`'s diff surface, mutably.
fn surface_mut(app: &mut Tern, id: u64) -> Option<&mut Diff> {
	super::view_mut(app, id).map(|v| &mut v.diff)
}

/// The document and git block `id`'s diff surface, borrowed at once.
fn split(app: &mut Tern, id: u64) -> Option<(&mut Document, &mut Diff)> {
	let Tern { ui, stage, .. } = app;
	Some((ui, &mut stage.registered_mut::<crate::view::git::GitView>(id)?.diff))
}

/// Git block `id`'s mounted surface nodes.
fn nodes(app: &Tern, id: u64) -> Option<Nodes> {
	surface(app, id).map(|d| d.n)
}

/// The code view's search control owns its inputs and their editing state.
fn find(app: &Tern, id: u64) -> Option<FindBarNodes> {
	app.ui
		.state::<FindBar>(nodes(app, id)?.root)
		.map(FindBar::nodes)
}

/// Mounts block `id`'s (hidden) surface into its surface region.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(surface) = super::view(app, id).map(|v| v.regions.surface) else {
		return;
	};
	let ui = &mut app.ui;
	let mut view = NodeId::default();
	let mut scroll = NodeId::default();
	let mut space = NodeId::default();
	let mut cmt = NodeId::default();
	let root = ui!(retain ui, surface =>
		<div class="kd">
			<header class="kd-head"/>
			<div class="kd-file-notes"/>
			<div class="kd-body">
				<aside class="kd-hist">
					<div class="kd-hist-h"/>
					<div class="kd-hscr"/>
				</aside>
				<div ref={&mut view} class="kd-view">
					<div class="kp-hpin none"/>
					<div class="kd-banners"/>
					<div class="kd-cols"/>
					<div ref={&mut scroll} class="kd-scroll" tabindex="0" role="document" aria-label={tr!("git.diff.diff")}>
						<div ref={&mut space} class="kd-space"/>
					</div>
					<div class="kd-state"/>
				</div>
			</div>
			<div class="kd-foot"/>
			<div ref={&mut cmt} class="cmt"/>
		</div>
	);
	let scrollbar = Scrollbar::attach(ui, view, scroll)
		.add_class(ui, "kd-mini")
		.observe_content(ui, space)
		.on_mark(ui, move |doc, hit| {
			crate::view::defer(doc, move |app| minimap::jump(app, id, hit));
		});
	ui.on(scroll, EventKind::Scroll, move |doc, _| {
		// The minimap and phone pin patch themselves.
		crate::view::defer_tracked(doc, move |app| body::scrolled(app, id));
	});
	ui.on(scroll, EventKind::Wheel, move |doc, ev| diff::rows::wheel(doc, space, ev));
	ui.on(scroll, EventKind::PointerDown, move |doc, ev| body::press(doc, id, ev));
	ui.on(scroll, EventKind::PointerMove, move |doc, ev| body::drag(doc, id, ev));
	ui.on(scroll, EventKind::PointerUp, move |doc, ev| body::release(doc, id, ev));
	ui.on(scroll, EventKind::KeyDown, move |doc, ev| {
		// A focused button among the rows takes its own Enter.
		if ev.target == ev.current && ev.key == Some(Key::Enter) && ev.mods == Modifiers::default() {
			crate::view::defer(doc, move |app| body::enter(app, id));
		}
	});
	head::install(ui, root, id);
	phone::install(ui, root, id);
	comments::install(ui, cmt, id);
	body::install(ui, root, space, id);
	let bar = FindBar::mount(ui, view, FindSkin { root: "kd-find", ..FindSkin::EDITOR }, false);
	let find = bar.nodes();
	ui.set_attr(find.within, "hidden", true);
	ui.set_state(root, bar);
	ui.on_action::<FindAction>(find.root, move |doc, act| {
		match act {
			FindAction::Changed => {
				crate::view::defer(doc, move |app| head::find_input(app, id));
			},
			FindAction::Toggle(opt @ (FindOption::Case | FindOption::Word | FindOption::Regex)) => {
				let opt = *opt;
				crate::view::defer(doc, move |app| head::find_toggle(app, id, opt));
			},
			FindAction::Step(dir) => {
				let delta = if *dir == FindDirection::Next { 1 } else { -1 };
				crate::view::defer(doc, move |app| head::find_step(app, id, delta));
			},
			FindAction::Close => {
				crate::view::defer(doc, move |app| head::find_close(app, id));
			},
			_ => return false,
		}
		true
	});
	ui.set_attr(find.query, "placeholder", tr!("git.diff.find_in_diff"));
	ui.on(find.query, EventKind::KeyDown, move |doc, ev| {
		head::find_arrow(doc, id, ev);
	});
	ui.set_state(root, false);
	if let Some(diff) = surface_mut(app, id) {
		diff.n = Nodes { root, scroll, space, bar: Some(scrollbar) };
	}
	app.ui.on(root, EventKind::Magnify, move |doc, ev| {
		// An image view zooms under its own pinch.
		if ev.is_prevented() || doc.state::<bool>(root) != Some(&true) {
			return;
		}
		ev.prevent();
		let scale = ev.scale;
		let phase = ev.phase;
		let y = ev.y;
		crate::view::defer(doc, move |app| pinch(app, id, scale, phase, y));
	});
}

/// The text size the diff and the whole file show (px): the file blocks'.
pub fn font(app: &Tern) -> u16 {
	let (min, max) = stencil_termview::FONT_RANGE;
	app.session.settings.font_size.clamp(min, max)
}

/// ⌘+ / ⌘- / ⌘0 over block `id`'s open diff: steps the text size
/// (persisted, shared with the file blocks; the interface's moves with it),
/// or zooms the images of a media change.
pub fn zoom(app: &mut Tern, id: u64, step: Zoom) {
	if media::zoom(app, id, step) {
		return;
	}
	let size = font(app);
	match step {
		Zoom::In => set_font(app, id, None, |s| s.zoom_font(size.saturating_add(1))),
		Zoom::Out => set_font(app, id, None, |s| s.zoom_font(size.saturating_sub(1))),
		Zoom::Reset => set_font(app, id, None, Settings::reset_font),
	}
	app.session.save_settings();
	app.render();
}

/// A pinch over block `id`'s diff scales its text about the fingers, saved
/// when the fingers lift (a phaseless Ctrl+wheel pinch step moves at least
/// 1 px).
fn pinch(app: &mut Tern, id: u64, scale: f32, phase: ScrollPhase, y: f32) {
	if open(app, id).is_none() {
		return;
	}
	let now = font(app);
	let base = surface(app, id)
		.and_then(|d| d.pinch)
		.unwrap_or_else(|| f32::from(now));
	let (min, max) = stencil_termview::FONT_RANGE;
	let size = (base * scale).clamp(f32::from(min), f32::from(max));
	let live = matches!(phase, ScrollPhase::Began | ScrollPhase::Changed);
	if let Some(diff) = surface_mut(app, id) {
		diff.pinch = live.then_some(size);
	}
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "a clamped px size")]
	let mut px = size.round() as u16;
	if phase == ScrollPhase::None && px == now && (scale - 1.0).abs() > f32::EPSILON {
		px = if scale > 1.0 {
			now.saturating_add(1)
		} else {
			now.saturating_sub(1)
		};
	}
	set_font(app, id, Some(y), |s| s.zoom_font(px));
	if !live {
		app.session.save_settings();
	}
	app.render();
}

/// Block `id`'s code view asked for text size `px` (its pinch): the shared
/// text size, persisted.
pub fn set_font_size(app: &mut Tern, id: u64, px: u16) {
	let before = app.session.settings.font_size;
	set_font(app, id, None, |s| s.zoom_font(px));
	if app.session.settings.font_size != before {
		app.session.save_settings();
	}
	app.render();
}

/// Changes the font sizes with `resize`, keeping the row of block `id`'s
/// diff at viewport `anchor` (else the top row) where it was.
fn set_font(app: &mut Tern, id: u64, anchor: Option<f32>, resize: impl FnOnce(&mut Settings)) {
	let before = app.session.settings.font_size;
	resize(&mut app.session.settings);
	if app.session.settings.font_size == before {
		return;
	}
	let Some(diff) = surface(app, id) else {
		return;
	};
	let (scroll, old_rh) = (diff.n.scroll, diff.body.row_height());
	let rect = app.ui.rect_now(scroll).raw();
	let Vec2 { x, y: top } = app.ui.node(scroll).scroll;
	let ay = anchor.map_or_default(|y| (y - rect.y).clamp(0.0, rect.h));
	sync(app, id);
	let rh = surface(app, id).map_or_default(|d| d.body.row_height());
	if old_rh > 0.0 && rh > 0.0 {
		let y = ((top + ay) * rh / old_rh - ay).max(0.0);
		app.ui.scroll_to(scroll, x, y, ScrollBehavior::Instant);
	}
}

/// Syncs block `id`'s surface with its repository's open file.
pub fn sync(app: &mut Tern, id: u64) {
	let _span = tracing::trace_span!("diff_sync", id).entered();
	let Some(diff) = surface(app, id) else {
		return;
	};
	let (was, root) = (diff.open, diff.n.root);
	comments::sync(app, id);
	body::file_notes(app, id);
	if open(app, id).is_none() {
		app.ui.set_state(root, false);
		if was {
			if let Some(diff) = surface_mut(app, id) {
				diff.open = false;
			}
			head::sync(app, id);
			head::sync_bar(app, id);
			phone::sync_pin(app, id);
			body::reset(app, id);
			editor::hide(app, id);
			history::reset(app, id);
		}
		return;
	}
	app.ui.set_state(root, true);
	if !was {
		if let Some(diff) = surface_mut(app, id) {
			diff.open = true;
		}
		app.ui.add_class(root, "enter");
		app.ui
			.after_for(root, 450.0, move |doc| doc.remove_class(root, "enter"));
	}
	head::sync(app, id);
	history::sync(app, id);
	let before = unfolded(app, id);
	body::sync(app, id);
	if unfolded(app, id) != before {
		// The header's toggle follows the rows.
		head::sync(app, id);
	}
	head::sync_bar(app, id);
	phone::sync_pin(app, id);
}

/// Whether block `id`'s rows show every unchanged line of their diff; `None`
/// when there is none to reveal.
fn unfolded(app: &Tern, id: u64) -> Option<bool> {
	surface(app, id)?.body.unfolded()
}

/// Gives block `id`'s rows the keys (a review's focus home).
pub fn focus(app: &mut Tern, id: u64) {
	if let Some(n) = nodes(app, id) {
		stencil_kit::focus::focus(&mut app.ui, n.scroll);
	}
}

/// Block `id`'s `.kd-view`, where the whole file's code view mounts.
pub fn view_node(app: &Tern, id: u64) -> Option<NodeId> {
	nodes(app, id).and_then(|n| app.ui.parent(n.scroll))
}

/// Block `id`'s `.kd-hist` history pane, if mounted.
pub fn history_node(app: &Tern, id: u64) -> Option<NodeId> {
	let n = nodes(app, id)?;
	if !app.ui.contains(n.scroll) {
		return None;
	}
	let view = app.ui.parent(n.scroll)?;
	let body = app.ui.parent(view)?;
	app.ui
		.children(body)
		.iter()
		.copied()
		.find(|&el| app.ui.has_class(el, "kd-hist"))
}

/// Re-syncs block `id`'s header (the whole file's change position moved).
pub fn sync_head(app: &mut Tern, id: u64) {
	if surface(app, id).is_some_and(|d| d.open) {
		head::sync(app, id);
	}
}

/// Block `id`'s whole file's counts in the column header.
pub fn file_counts(app: &mut Tern, id: u64) {
	body::file_counts(app, id);
}

/// Applies what landed in the background: re-renders the rows of block
/// `id` in view that gained highlighting spans, draws its rendered Markdown
/// diff once aligned, and answers the sibling files its media viewers asked
/// of git.
pub fn poll(app: &mut Tern, id: u64) {
	if surface(app, id).is_some_and(|d| d.open) {
		body::poll(app, id);
		rendered::poll(app, id);
	}
	media::poll(app, id);
}

/// Whether every row of block `id` in view shows its syntax highlighting
/// (or gets none); `None` while no row shows.
pub fn lit(app: &Tern, id: u64) -> Option<bool> {
	body::lit(app, id)
}

/// Whether block `id`'s surface has room for inline git blame in `open`'s
/// current view mode.
pub fn blame_fits(app: &Tern, id: u64, open: &Open) -> bool {
	body::blame_fits(app, id, open)
}

/// Re-fills block `id`'s rows when the scroller changed size (window
/// resize, inspector drag, pane resize); cheap when nothing changed.
pub fn refit(app: &mut Tern, id: u64) {
	if surface(app, id).is_some_and(|d| d.open) {
		body::refit(app, id);
		history::refit(app, id);
	}
}

/// The picked rows' text of block `id`'s diff for copying: one line per
/// picked change or context row (the new side, the old side for
/// deletions).
pub fn picked_text(app: &Tern, id: u64) -> String {
	let Some(open) = open(app, id) else {
		return String::new();
	};
	let Some(doc) = &open.doc else {
		return String::new();
	};
	open
		.rows
		.iter()
		.filter_map(|&i| doc.rows.get(i).and_then(diff::model::row_text))
		.collect::<Vec<_>>()
		.join("\n")
}

/// The file's lines the picked rows of block `id`'s diff span, first to
/// last: on the new side when any row has a line there, else on the old
/// side. `None` without picked rows, or while no diff shows.
pub fn picked_lines(app: &Tern, id: u64) -> Option<crate::reviews::Lines> {
	open(app, id).filter(|o| !o.rows.is_empty())?;
	body::comment_target(app, id, None)
}

/// Block `id`'s diff selection for an agent: the lines its text selection
/// covers, on the sides it covers, else its picked rows; `None` without
/// either, or while no diff shows.
pub fn snippet(app: &Tern, id: u64) -> Option<DiffSnippet> {
	let open = open(app, id)?;
	let diff = surface(app, id)?;
	let doc = diff.body.doc_ref().filter(|_| diff.open)?;
	let mut picked = body::selected(app, id);
	if picked.is_empty() && open.doc.as_deref().is_some_and(|d| std::ptr::eq(d, doc)) {
		let both = snippet::Picked { old: true, new: true };
		picked = open.rows.iter().map(|&row| (row, both)).collect();
	}
	snippet_of(app, id, &picked)
}

/// The hunks of block `id`'s diff holding any of lines `start..=end` on
/// `side`, whole, for an agent asked about those lines; `None` for lines
/// outside the hunks, or while no diff shows.
pub(super) fn hunk_snippet(
	app: &Tern,
	id: u64,
	side: crate::reviews::Side,
	start: u32,
	end: u32,
) -> Option<DiffSnippet> {
	snippet_of(app, id, &body::hunk_rows(app, id, side, start, end))
}

/// Rows `picked` of block `id`'s diff as a [`DiffSnippet`]; `None` for
/// none, or while no diff shows.
fn snippet_of(
	app: &Tern,
	id: u64,
	picked: &std::collections::BTreeMap<usize, snippet::Picked>,
) -> Option<DiffSnippet> {
	let repo = super::repo(app, id)?;
	let diff = surface(app, id)?;
	let doc = diff.body.doc_ref().filter(|_| diff.open)?;
	let runs = snippet::runs(doc, picked);
	if runs.is_empty() {
		return None;
	}
	let request = &doc.request;
	let subject = match &request.scope {
		Scope::Commit(commit) => repo
			.detail
			.as_ref()
			.filter(|d| d.id == *commit)
			.map(|d| d.subject.as_str())
			.or_else(|| {
				repo
					.snap
					.commits
					.iter()
					.find(|c| c.id == *commit)
					.map(|c| c.subject.as_str())
			}),
		_ => None,
	};
	Some(DiffSnippet {
		file: FileRef {
			host: hosts::host_of(id),
			path: stencil_files::proto::join(&repo.root, request.path.as_bytes()),
		},
		old: request
			.old_path
			.as_ref()
			.map(|old| stencil_files::proto::join(&repo.root, old.as_bytes())),
		scope: snippet::scope_label(&request.scope, subject),
		runs,
	})
}

/// Block `id`'s find bar while it is open: the diff's, else the whole
/// file's code view's.
pub fn find_bar(app: &Tern, id: u64) -> Option<NodeId> {
	let open = open(app, id)?;
	if open.search.is_some() {
		return find(app, id).map(|bar| bar.root);
	}
	(open.mode == OpenMode::File)
		.then(|| editor::find_bar(app, id))
		.flatten()
}

/// Opens find-in-diff in block `id` (switching a whole-file view back to
/// the diff unless the code view finds) and focuses its field.
pub fn open_search(app: &mut Tern, id: u64) {
	let Some(open) = open(app, id) else {
		return;
	};
	let (mode, query) = (open.mode, open.search.as_ref().map(|s| s.query.clone()));
	if mode == OpenMode::File {
		// The code view cannot take the keys while a rendered Markdown file
		// hides it.
		rendered::reset(app, id);
		if editor::open_find(app, id) {
			return;
		}
	}
	// Find searches the rows: a rendered Markdown diff shows them while it
	// is open, the setting left as it is.
	super::with_repo(app, id, |repo, _| {
		if mode == OpenMode::File {
			repo.set_mode(OpenMode::Diff);
		}
		repo.set_diff_search(Some(query.as_deref().unwrap_or("")));
	});
	app.render();
	let Some(input) = find(app, id).map(|n| n.query) else {
		return;
	};
	if let Some(query) = query {
		app.ui.set_input_value(input, &query);
	}
	app.ui.focus(input);
}

/// Jumps from block `id`'s diff, file, or history view to commit `sha` on the
/// repository's graph.
///
/// In a review block (which has no graph), reveals and focuses a non-review git
/// block on the same repository and jumps there. Asks about unsaved inline
/// edits first.
pub fn jump_to_commit(app: &mut Tern, id: u64, sha: &str) {
	if sha.is_empty() {
		return;
	}
	let Some(place) = super::root(app, id) else {
		return;
	};
	let review = super::review::is(app, id);
	let origin = Origin { root: place.clone(), block: (!review).then_some(id) };
	if dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::Jump { target: sha.to_owned() }) {
		app.render();
		return;
	}
	if review {
		if let Some(git_id) = super::reveal(app, &place) {
			if app.session.glimpse().is_some_and(|g| g.pane == id) {
				app.session
					.keep_glimpse(crate::session::file::Where::Default);
			}
			app.session.focus(git_id);
			app.session.repos.with(&place, |repo, _| {
				repo.close_file();
				repo.jump(sha);
			});
			app.render();
		}
		return;
	}
	super::with_repo(app, id, |repo, _| {
		repo.close_file();
		repo.jump(sha);
	});
	app.render();
}

/// The open file of block `id`'s repository.
fn open(app: &Tern, id: u64) -> Option<&Open> {
	super::repo(app, id).and_then(|r| r.open.as_ref())
}

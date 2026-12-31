//! Files' drag and drop.
//!
//! **Out.** A primary press on a row arms ([`arm`]); past [`THRESHOLD`] px
//! of travel the rows leave as a system drag carrying the selection when
//! the pressed row is selected, else that row. A compact row pressed on one
//! of its segments leaves as that segment's folder, else as its last. A
//! Files block's items leave the same way ([`arm_paths`]). A local root's
//! drag carries the absolute paths as files and shell-quoted text; a remote
//! root's only the text. [`DragState::session`] records what is dragged
//! until `DragEnd`, so drops inside the window know a Files drag (and its
//! host) from a Finder one.
//!
//! **Into the tree.** A folder row (a file row: its folder; the empty area:
//! the root) takes a Files drag of the same host (move, ⌥ copy) or files
//! from outside (same volume move, other volume copy, ⌥ copy, ⌘ move) as
//! one undoable operation ([`filetree::run_op`]). Files from outside onto
//! a remote host's tree are uploaded into that folder instead
//! ([`crate::view::transfer::upload`]: a copy, never overwriting; a host
//! whose Tern takes no files says why in a toast). The target folder's row
//! gets `.drop` (`.ft-body.drop` for the root); rows are never dropped on
//! themselves or into their own descendants. Resting 600 ms on a closed
//! folder opens it; within 24 px of the body's top or bottom edge it
//! scrolls.
//!
//! **Between siblings** (Sort by Manual). A Files drag of rows from one
//! folder, all folders or all files, over a row of that folder and kind
//! drops beside it ([`gap`]: a file row's upper or lower half; a folder
//! row's top or bottom quarter, its middle still taking the drop into it):
//! the rows take that place in the folder's manual order
//! ([`filetree::reorder`]), and the row wears `.ins-above` / `.ins-below`
//! meanwhile.
//!
//! **Onto a terminal pane** ([`attach_pane_body`]). Files from anywhere,
//! or a Files drag of the pane's host, land in the zones a dragged pane
//! does ([`panedrag::edge_at`]): toward an edge they open in file blocks
//! split off that side; in the center they are typed at the prompt as
//! quoted paths (relative to the pane's directory inside it) plus a space,
//! and the pane takes focus; a browser block opens the first local file. A
//! terminal whose screen shows a live surface (omp's chat) attaches them in
//! the center and on its composer (the surface's dock, `.sf-dock`)
//! instead: the overlay reads *Attach* (*Attach N files*), and
//! the drop pastes the absolute paths, backslash-escaped as macOS terminals
//! type dropped files, so the program can attach them. While the drag is
//! over the pane, `panedrag`'s overlay (`.tn-drop`) shows where it lands:
//! the half a split takes (*Open right*), or the whole pane (*Attach*,
//! *Insert path*, *Open here*). This machine's files onto another host's
//! terminal are copied there first ([`crate::view::upload`]) and handed
//! over as their copies' paths. Any other drag from another host is
//! refused (as is one onto a host whose Tern takes no files), the pane
//! showing `.no-drop` and a `span.tn-nodrop` hint. Drags without files (a
//! pane's `tern-pane:`) pass by unanswered for `panedrag`.
//!
//! **Onto an editor block**, the same, except that the center opens the
//! files (*Open here*): the first in that block (a dirty one splits
//! instead), each next one split off the one before. A document that takes
//! drops itself (the Markdown editor links them) answers first and keeps
//! them.
//!
//! **Onto the New tab button** ([`attach_new_tab`]), files of the current
//! session's host open each in a tab of its own (the button gets `.drop`);
//! another host's are refused.

use std::path::{Path, PathBuf};

use stencil_files::{model::NodeIx, ops::Op, proto::rel_of};
use stencil_kit::{
	Selection,
	drag::{self, Arm, AutoScroll, Axis},
};
use stencil_ui::{
	Document, DragData, DragOps, DropOp, Event, EventKind, Modifiers, NodeId, PointerButton,
	TimerId, gfx::Vec2, ui,
};

use super::{
	Tern,
	file::{self, FileRef, Open, Where},
};
use crate::{
	browse, filetree,
	layout::{Dir, Place},
	session::hosts::{self, HostId},
	view::panedrag,
};

/// Pointer travel (px) before a press on a row becomes a drag.
const THRESHOLD: f32 = 4.0;
/// How long a drag rests on a closed folder before it opens (ms).
const SPRING_MS: f64 = 600.0;
/// The band (the sheet's px: a row) at the body's top and bottom edges that
/// scrolls.
const EDGE: f32 = 24.0;
/// The fastest edge scroll (the sheet's px per tick).
const SCROLL_MAX: f32 = 14.0;
/// The most files one drop opens in blocks (the tree's multi-open cap).
const OPEN_MAX: usize = 20;

/// What a drag out of the tree carries, until it ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragSession {
	/// The dragged rows' host.
	pub host:  HostId,
	/// Their absolute paths on it.
	pub paths: Vec<PathBuf>,
}

/// Puts back the multi-selection a press collapsed, so the drag it starts
/// shows what it carries.
pub type Restore = Box<dyn FnOnce(&mut Tern)>;

/// An armed press on a row or a Files block's item.
struct Press {
	/// Where it started.
	arm:     Arm,
	/// The pressed files' host.
	host:    HostId,
	/// What a drag would carry.
	paths:   Vec<PathBuf>,
	/// Runs as the drag starts.
	restore: Option<Restore>,
}

/// The drag's view state (on [`super::TreeView::drag`]).
#[derive(Default)]
pub struct DragState {
	/// An armed press.
	press:       Option<Press>,
	/// The drag out of the tree in progress.
	pub session: Option<DragSession>,
	/// Whether a drop target (a row or the body) currently wears `.drop`.
	lit:         bool,
	/// A closed folder waiting to spring open, and its timer.
	spring:      Option<(NodeIx, TimerId)>,
	/// Edge scroll state.
	scroll:      AutoScroll,
	/// A drag is over the tree.
	over:        bool,
	/// The pointer, at the last `DragOver`.
	pointer:     Vec2,
	/// The modifiers at the last `DragOver` (a `Drop` carries none).
	mods:        Modifiers,
}

/// Where a drag comes from.
pub(crate) enum Source {
	/// Rows of this window's tree.
	Files(DragSession),
	/// Files from another app (Finder, Mail…): paths on this machine.
	Outside,
}

/// What highlights for a drop into the tree.
#[derive(Clone, Copy)]
enum Highlight {
	/// The tree body (dropping into the root).
	Body,
	/// Mounted row `usize`.
	Row(usize),
	/// The gap before (`false`) or after (`true`) mounted row `usize`.
	Insert(usize, bool),
}

/// The classes [`light`] puts on a drop target.
const LIT: [&str; 3] = ["drop", "ins-above", "ins-below"];

/// A drop between siblings (Sort by Manual).
struct Reorder {
	/// Their folder.
	dir:    NodeIx,
	/// The dragged rows' entries, in row order.
	moving: Vec<NodeIx>,
	/// The row they land beside.
	anchor: NodeIx,
	/// After it (else before).
	after:  bool,
}

/// Where a drop into the tree lands.
struct Target {
	/// The folder that receives it.
	dir:    PathBuf,
	/// What highlights: its row, the body for the root, nothing when its
	/// row is scrolled away.
	lit:    Option<Highlight>,
	/// The hovered folder when closed (springs open).
	closed: Option<NodeIx>,
	/// A drop between siblings instead of into `dir`.
	order:  Option<Reorder>,
}

/// Drop metadata mirrored onto a mounted `.ft-row` node for synchronous
/// `DragOver`.
#[derive(Clone)]
pub(super) struct RowDropTarget {
	/// The folder a drop on it lands in (its own, or a file's).
	pub dir:     PathBuf,
	/// The entry it shows (a compact chain's first folder).
	pub path:    PathBuf,
	/// A folder's row.
	pub dir_row: bool,
	/// An open folder's row (its children follow it).
	pub open:    bool,
}

/// Drop metadata mirrored onto a `.ft-seg` path crumb for synchronous
/// `DragOver`.
#[derive(Clone)]
pub(super) struct RowDropDir {
	pub dir: PathBuf,
}

/// Pane capabilities mirrored onto `doc.root()` for synchronous
/// `DragEnter`/`DragOver`.
#[derive(Clone, Default)]
struct PaneDropMeta {
	is_file:   bool,
	is_canvas: bool,
	is_page:   bool,
	is_term:   bool,
	upload_ok: bool,
}

/// Tree/session snapshot mirrored onto `doc.root()` for synchronous
/// `DragEnter`/`DragOver`/`Drop`.
#[derive(Clone, Default)]
struct DragMeta {
	session:      Option<DragSession>,
	root_host:    Option<HostId>,
	root_path:    Option<PathBuf>,
	current_host: HostId,
	panes:        stencil_hash::HashMap<u64, PaneDropMeta>,
	/// The folder holding every row the Files drag carries and whether they
	/// are folders, when they may drop between their siblings
	/// ([`dragged_siblings`]).
	siblings:     Option<(PathBuf, bool)>,
}

/// Mirrors the current tree, session and pane drop capabilities onto
/// `doc.root()`.
pub(super) fn sync_meta(app: &mut Tern) {
	let root = app.session.files.root();
	let mut panes = stencil_hash::HashMap::default();
	for p in &app.session.panes {
		#[cfg(native)]
		let upload_ok = crate::view::upload::client(app, hosts::host_of(p.id), "attach").is_ok();
		#[cfg(not(native))]
		let upload_ok = false;
		panes.insert(p.id, PaneDropMeta {
			is_file: p.file().is_some(),
			is_canvas: p.canvas().is_some(),
			is_page: p.page().is_some(),
			is_term: p.term.is_some(),
			upload_ok,
		});
	}
	let siblings = app.tree.drag.session.as_ref().and_then(|s| {
		let root = root.filter(|r| r.key.host == s.host)?;
		let (dir, _, kind) = dragged_siblings(app, &s.paths)?;
		Some((root.abs(&root.shown().0.rel(dir)), kind))
	});
	let meta = DragMeta {
		session: app.tree.drag.session.clone(),
		root_host: root.map(|r| r.key.host),
		root_path: root.map(|r| r.key.path.clone()),
		current_host: app.session.current_host(),
		panes,
		siblings,
	};
	app.ui.set_state(app.ui.root(), meta);
}

/// The dragged rows `paths` as entries of one folder of the shown root, in
/// row order, with that folder and whether they are folders: `None` unless
/// the tree shows a manual order and they are all folders or all files of
/// one folder.
fn dragged_siblings(app: &Tern, paths: &[PathBuf]) -> Option<(NodeIx, Vec<NodeIx>, bool)> {
	if !super::order::manual(app) {
		return None;
	}
	let root = app.session.files.root()?;
	let (tree, flat, _) = root.shown();
	let mut moving = paths
		.iter()
		.map(|p| tree.resolve(&rel_of(&root.key.path, p)?))
		.collect::<Option<Vec<_>>>()?;
	let first = *moving.first()?;
	let (dir, kind) = (tree.parent(first), tree.kind(first).is_dir());
	if dir == NodeIx::NONE
		|| moving
			.iter()
			.any(|&m| tree.parent(m) != dir || tree.kind(m).is_dir() != kind)
	{
		return None;
	}
	moving.sort_by_key(|&m| flat.find(tree, m));
	Some((dir, moving, kind))
}

/// Where a drop at `y` over a row `top`..`top + h` lands among its
/// siblings: before it (`Some(false)`), after it (`Some(true)`), or `None`
/// (into a folder). A file's row splits in halves; a folder's keeps its
/// middle half for the drop into it, and an open one its lower part too
/// (its children show there).
fn gap(y: f32, top: f32, h: f32, dir: bool, open: bool) -> Option<bool> {
	match drag::row_zone(y, top, h, if dir { 0.5 } else { 0.0 }) {
		drag::Zone::Before => Some(false),
		drag::Zone::After if !open => Some(true),
		_ => None,
	}
}

/// Whether a drag over element `node` at `y` drops between its row's
/// siblings ([`DragMeta::siblings`]): the row is of the dragged rows'
/// folder and kind and not one of them, and the pointer is in its [`gap`].
fn reorder_doc(doc: &Document, meta: &DragMeta, node: NodeId, y: f32) -> bool {
	let (Some((dir, kind)), Some(s)) = (&meta.siblings, &meta.session) else {
		return false;
	};
	let Some(row) = doc.closest(node, ".ft-row") else {
		return false;
	};
	let Some(t) = doc.state::<RowDropTarget>(row) else {
		return false;
	};
	let r = doc.rect_now(row).raw();
	t.path.parent() == Some(dir.as_path())
		&& t.dir_row == *kind
		&& !s.paths.contains(&t.path)
		&& gap(y, r.y, r.h, t.dir_row, t.open).is_some()
}

/// The drop between siblings at row `i` for a pointer at `y`, when the
/// Files drag may land there ([`reorder_doc`]'s rule).
fn reorder_at(app: &Tern, i: usize, y: f32) -> Option<Reorder> {
	let s = app.tree.drag.session.as_ref()?;
	let root = app.session.files.root()?;
	if s.host != root.key.host {
		return None;
	}
	let (dir, moving, kind) = dragged_siblings(app, &s.paths)?;
	let (tree, flat, _) = root.shown();
	let r = flat.get(i)?;
	if tree.parent(r.node) != dir || tree.kind(r.node).is_dir() != kind || moving.contains(&r.node) {
		return None;
	}
	let el = super::items(app).and_then(|items| app.ui.item_element(items, i))?;
	let rect = app.ui.rect_now(el).raw();
	let after = gap(y, rect.y, rect.h, kind, kind && tree.is_open(r.tail))?;
	Some(Reorder { dir, moving, anchor: r.node, after })
}

/// Mounts the document-level listeners of a drag out of the tree or a Files
/// block: the travel that starts it, the release that disarms it, its end.
pub fn install(app: &mut Tern) {
	let body = app.ui.body();
	app.ui.on(body, EventKind::PointerMove, |doc, ev| {
		let pt = Vec2::new(ev.x, ev.y);
		crate::view::defer_tracked(doc, move |app| pointermove(app, pt));
	});
	app.ui.on(body, EventKind::PointerUp, |doc, _| {
		crate::view::defer_tracked(doc, |app| app.tree.drag.press = None);
	});
	app.ui
		.on(body, EventKind::DragEnd, |doc, _| crate::view::defer(doc, end));
}

/// Mounts drop handling on the tree.
pub fn attach(app: &mut Tern) {
	let root = app.tree.root;
	app.ui.on(root, EventKind::DragEnter, tree_over);
	app.ui.on(root, EventKind::DragOver, tree_over);
	app.ui.on(root, EventKind::DragLeave, |doc, _| {
		crate::view::defer(doc, |app| {
			app.tree.drag.over = false;
			clear_hover(app);
		});
	});
	app.ui.on(root, EventKind::Drop, tree_drop_event);
}

/// A primary press on row `row` (on `segment` of its compact chain, if any):
/// arms a drag of the selection (when the row is in it) or of the row, which
/// goes as the pressed segment's folder.
pub fn arm(
	app: &mut Tern,
	row: usize,
	segment: Option<u16>,
	button: PointerButton,
	mods: Modifiers,
	x: f32,
	y: f32,
) {
	if button != PointerButton::Primary || mods.secondary {
		return;
	}
	let Some(root) = app.session.files.root() else {
		return;
	};
	let (tree, flat, sel) = root.shown();
	let Some(pressed) = flat.get(row) else {
		return;
	};
	let selected = sel.contains(&pressed.tail);
	let source = segment.map_or(pressed.tail, |k| pressed.segment(tree, k));
	let paths = if selected {
		filetree::top_most(root)
			.into_iter()
			.map(|i| {
				if i == row {
					source
				} else {
					flat.rows()[i].tail
				}
			})
			.map(|node| root.abs(&tree.rel(node)))
			.collect()
	} else {
		vec![root.abs(&tree.rel(source))]
	};
	let restore = (selected && sel.len() > 1).then(|| -> Restore {
		let (sel, key) = (sel.clone(), root.key.clone());
		let filtering = root.filter.as_ref().is_some_and(|f| f.answered);
		Box::new(move |app| reselect(app, sel, &key, filtering))
	});
	let host = root.key.host;
	arm_paths(app, host, paths, Vec2::new(x, y), restore);
}

/// Arms a drag of `paths` on `host` from a primary press at `at` (window
/// px); past [`THRESHOLD`] px of travel it starts, running `restore` first.
pub fn arm_paths(
	app: &mut Tern,
	host: HostId,
	paths: Vec<PathBuf>,
	at: Vec2,
	restore: Option<Restore>,
) {
	if paths.is_empty() {
		return;
	}
	app.tree.drag.press =
		Some(Press { arm: Arm::new(at, THRESHOLD, Axis::Both), host, paths, restore });
}

/// Puts back the tree's multi-selection `sel` that a press on one of its
/// rows collapsed, while the tree still shows root `key`, filtered or not
/// as it was.
fn reselect(app: &mut Tern, mut sel: Selection<NodeIx>, key: &filetree::RootKey, filtering: bool) {
	if let Some(root) = app.session.files.root_mut()
		&& root.key == *key
		&& root.filter.as_ref().is_some_and(|f| f.answered) == filtering
	{
		let (tree, _, current) = root.shown_mut();
		sel.retain(|key| tree.is_live(*key));
		*current = sel;
		app.session.files.generation += 1;
		super::sync_rows(app);
	}
}

/// Past the threshold, an armed press starts the system drag.
fn pointermove(app: &mut Tern, pt: Vec2) {
	let Some(press) = &mut app.tree.drag.press else {
		return;
	};
	if !press.arm.advance(pt) {
		return;
	}
	let Some(Press { host, paths, restore, .. }) = app.tree.drag.press.take() else {
		return;
	};
	// The press selected its row alone; the drag carries (and shows) the
	// selection it was part of.
	if let Some(restore) = restore {
		restore(app);
	}
	let text = paths
		.iter()
		.map(|p| browse::shell_quote(&p.to_string_lossy()))
		.collect::<Vec<_>>()
		.join(" ");
	let (data, allowed) = if hosts::on_this_machine(host) {
		(DragData { files: paths.clone(), text: Some(text), ..DragData::default() }, DragOps::ALL)
	} else {
		(DragData { text: Some(text), ..DragData::default() }, DragOps::COPY.with(DropOp::Move))
	};
	app.tree.drag.session = Some(DragSession { host, paths });
	sync_meta(app);
	super::flyout::dismiss(app);
	app.ui.start_drag(data, None, allowed);
}

/// The drag out ended (dropped, refused or canceled).
fn end(app: &mut Tern) {
	let d = &mut app.tree.drag;
	d.press = None;
	d.session = None;
	d.over = false;
	clear_hover(app);
	sync_meta(app);
}

/// The host of the files `ev` drags (a Files drag's, else this machine's
/// for files from outside); `None` when it drags none.
fn files_host_doc(meta: &DragMeta, ev: &Event) -> Option<HostId> {
	match &meta.session {
		Some(s) => Some(s.host),
		None => (ev.kinds.files > 0).then_some(hosts::LOCAL),
	}
}

/// The host of the files dragged (a Files drag's, else this machine's
/// for files from outside); `None` when it drags none.
fn files_host(app: &Tern, kinds_files: usize) -> Option<HostId> {
	match &app.tree.drag.session {
		Some(s) => Some(s.host),
		None => (kinds_files > 0).then_some(hosts::LOCAL),
	}
}

/// The files drop carries and their host.
fn dropped_files(app: &Tern, files: Vec<PathBuf>) -> (HostId, Vec<PathBuf>) {
	match &app.tree.drag.session {
		Some(s) => (s.host, s.paths.clone()),
		None => (hosts::LOCAL, files),
	}
}

/// What drags `ev`: a Files drag, files from outside, or nothing a drop of
/// files answers.
pub(crate) fn source(doc: &Document, ev: &Event) -> Option<Source> {
	match doc
		.state::<DragMeta>(doc.root())
		.and_then(|m| m.session.as_ref())
	{
		Some(s) => Some(Source::Files(s.clone())),
		None => (ev.kinds.files > 0).then_some(Source::Outside),
	}
}

/// `want` when the source allows it, else another move or copy it does.
fn pick(want: DropOp, allowed: DragOps) -> Option<DropOp> {
	[want, DropOp::Copy, DropOp::Move]
		.into_iter()
		.find(|&op| allowed.contains(op))
}

/// The operation ⌥ (copy) or ⌘ (move) asks for.
const fn forced(mods: Modifiers) -> Option<DropOp> {
	if mods.alt {
		Some(DropOp::Copy)
	} else if mods.primary {
		Some(DropOp::Move)
	} else {
		None
	}
}

/// Whether `items` may go into `dir` by `op`: never into themselves or
/// their descendants, and a move must move something.
fn valid(items: &[PathBuf], dir: &Path, op: DropOp) -> bool {
	!items.is_empty()
		&& !items.iter().any(|p| dir.starts_with(p))
		&& (op != DropOp::Move || items.iter().any(|p| p.parent() != Some(dir)))
}

/// What a drop of the dragged files into folder `dir` on `host` does: the
/// operation the drop `performed` (or ⌥ / ⌘ in `mods` ask for, Finder's
/// volume rule for files from outside) and the files it moves or copies.
/// `None` when the drop may not land there, and when files from outside go
/// to a remote `host`: they upload into `dir` instead, started here.
pub(crate) fn landing(
	app: &mut Tern,
	host: HostId,
	dir: &Path,
	files: Vec<PathBuf>,
	performed: DropOp,
	allowed: DragOps,
	mods: Modifiers,
) -> Option<(DropOp, Vec<PathBuf>)> {
	let single = [DropOp::Copy, DropOp::Move]
		.into_iter()
		.filter(|&op| allowed.contains(op))
		.count()
		== 1;
	let (items, op) = if let Some(s) = &app.tree.drag.session {
		if s.host != host {
			return None;
		}
		let op = if single {
			performed
		} else {
			forced(mods).unwrap_or(DropOp::Move)
		};
		(s.paths.clone(), op)
	} else {
		if !hosts::on_this_machine(host) {
			#[cfg(desktop)]
			crate::view::transfer::upload(app, host, files, dir.to_string_lossy().into_owned(), None);
			#[cfg(not(desktop))]
			let _ = files;
			return None;
		}
		let op = match forced(mods) {
			_ if single => performed,
			Some(op) => op,
			None if same_volume(&files, dir) => DropOp::Move,
			None => DropOp::Copy,
		};
		(files, op)
	};
	valid(&items, dir, op).then_some((op, items))
}

/// The file operation a drop by `op` of `items` into `into` runs.
pub(crate) const fn file_op(op: DropOp, items: Vec<PathBuf>, into: PathBuf) -> Op {
	match op {
		DropOp::Copy | DropOp::Link => Op::Copy { items, into },
		DropOp::Move => Op::Move { items, into },
	}
}

// ------------------------------------------------------------ into the tree

/// A drag over the tree: answers it, highlights the target folder, springs
/// closed folders open and scrolls near the edges.
fn tree_over(doc: &mut Document, ev: &mut Event) {
	let Some(src) = source(doc, ev) else {
		return;
	};
	let meta = doc
		.state::<DragMeta>(doc.root())
		.cloned()
		.unwrap_or_default();
	ev.stop();
	let op = if reorder_doc(doc, &meta, ev.target, ev.y) {
		ev.allowed.contains(DropOp::Move).then_some(DropOp::Move)
	} else {
		let dir = target_dir_doc(doc, &meta, ev.target);
		meta
			.root_host
			.zip(dir)
			.and_then(|(host, dir)| answer(&src, host, dir, ev.allowed, ev.mods))
	};
	ev.set_drop_operation(op);
	let pt = Vec2::new(ev.x, ev.y);
	let mods = ev.mods;
	let ev_target = ev.target;
	let accepted = op.is_some();
	crate::view::defer(doc, move |app| tree_over_apply(app, pt, mods, ev_target, accepted));
}

fn tree_over_apply(app: &mut Tern, pt: Vec2, mods: Modifiers, ev_target: NodeId, accepted: bool) {
	let d = &mut app.tree.drag;
	d.over = true;
	d.pointer = pt;
	d.mods = mods;
	edge_scroll(app, pt.y);
	let target = target_at(app, ev_target, pt.y).filter(|_| accepted);
	light(app, target.as_ref().and_then(|t| t.lit));
	spring(app, target.and_then(|t| t.closed));
}

/// The operation a drop of `src` into folder `dir` on `host` would perform,
/// `None` when refused.
pub(crate) fn answer(
	src: &Source,
	host: HostId,
	dir: &Path,
	allowed: DragOps,
	mods: Modifiers,
) -> Option<DropOp> {
	match src {
		Source::Files(s) => {
			if s.host != host {
				return None;
			}
			let op = pick(forced(mods).unwrap_or(DropOp::Move), allowed)?;
			valid(&s.paths, dir, op).then_some(op)
		},
		Source::Outside => {
			if !hosts::on_this_machine(host) {
				// An upload: a copy (the drop says why a host can't).
				return uploads().then(|| pick(DropOp::Copy, allowed)).flatten();
			}
			// Paths show only on drop: the volume check comes then.
			pick(forced(mods).unwrap_or(DropOp::Move), allowed)
		},
	}
}

/// Whether files from outside dropped on a remote host's tree upload there
/// (desktop windows).
const fn uploads() -> bool {
	cfg!(desktop)
}

/// The folder a drop on element `node` lands in, resolved from DOM metadata.
fn target_dir_doc<'a>(doc: &'a Document, meta: &'a DragMeta, node: NodeId) -> Option<&'a Path> {
	let root_path = meta.root_path.as_deref()?;
	if let Some(row_node) = doc.closest(node, ".ft-row")
		&& let Some(t) = doc.state::<RowDropTarget>(row_node)
	{
		return Some(&t.dir);
	}
	if let Some(seg) = doc.closest(node, ".ft-seg")
		&& let Some(d) = doc.state::<RowDropDir>(seg)
	{
		return Some(&d.dir);
	}
	Some(root_path)
}

/// The folder a drop on element `node` at `y` lands in, or the gap between
/// siblings it takes.
fn target_at(app: &Tern, node: NodeId, y: f32) -> Option<Target> {
	let root = app.session.files.root()?;
	let items = super::items(app)?;
	let row = app.ui.item_index(items, node).or_else(|| {
		app.ui.closest(node, ".ft-seg").and_then(|n| {
			app.ui
				.attr(n, "data-row")
				.and_then(|v| v.text())
				.and_then(|t| t.parse().ok())
		})
	});
	let (tree, flat, _) = root.shown();
	let Some(r) = row.and_then(|i| flat.get(i)) else {
		return Some(Target {
			dir:    root.key.path.clone(),
			lit:    Some(Highlight::Body),
			closed: None,
			order:  None,
		});
	};
	if let Some(i) = row
		&& let Some(order) = reorder_at(app, i, y)
	{
		return Some(Target {
			dir:    root.abs(&tree.rel(order.dir)),
			lit:    Some(Highlight::Insert(i, order.after)),
			closed: None,
			order:  Some(order),
		});
	}
	if tree.kind(r.tail).is_dir() {
		let i = row?;
		return Some(Target {
			dir:    root.abs(&tree.rel(r.tail)),
			lit:    Some(Highlight::Row(i)),
			closed: (!tree.is_open(r.tail)).then_some(r.tail),
			order:  None,
		});
	}
	let parent = tree.parent(r.node);
	let lit = if parent == tree.root() {
		Some(Highlight::Body)
	} else {
		flat.find(tree, parent).map(Highlight::Row)
	};
	Some(Target { dir: root.abs(&tree.rel(parent)), lit, closed: None, order: None })
}

/// Moves the highlight to `target` (`.drop` on a row or the body, or a
/// row's `.ins-above` / `.ins-below`), or clears it.
fn light(app: &mut Tern, target: Option<Highlight>) {
	let row =
		|app: &Tern, i: usize| super::items(app).and_then(|items| app.ui.item_element(items, i));
	let (node, class) = match target {
		Some(Highlight::Body) => {
			let body = super::body(app);
			((body != NodeId::default()).then_some(body), LIT[0])
		},
		Some(Highlight::Row(i)) => (row(app, i), LIT[0]),
		Some(Highlight::Insert(i, after)) => (row(app, i), LIT[if after { 2 } else { 1 }]),
		None => (None, LIT[0]),
	};
	if let Some(new) = node {
		let was_lit = std::mem::replace(&mut app.tree.drag.lit, true);
		if was_lit && app.ui.has_class(new, class) {
			return;
		}
		clear_lit(app, Some((new, class)));
		app.ui.add_class(new, class);
	} else if std::mem::take(&mut app.tree.drag.lit) {
		clear_lit(app, None);
	}
}

/// Removes the [`LIT`] classes from the body and the mounted rows, all but
/// `keep`'s.
fn clear_lit(app: &mut Tern, keep: Option<(NodeId, &str)>) {
	let unlit = |app: &mut Tern, node: NodeId| {
		for class in LIT {
			if keep != Some((node, class)) && app.ui.has_class(node, class) {
				app.ui.remove_class(node, class);
			}
		}
	};
	let body = super::body(app);
	if body != NodeId::default() {
		unlit(app, body);
	}
	if let Some(items) = super::items(app) {
		let mut i = 0;
		while i < app.ui.children(items).len() {
			let child = app.ui.children(items)[i];
			unlit(app, child);
			i += 1;
		}
	}
}

/// Clears the highlight, the spring and the edge scroll.
fn clear_hover(app: &mut Tern) {
	light(app, None);
	spring(app, None);
	app.tree.drag.scroll.stop(&mut app.ui);
}

/// Keeps closed folder `node` waiting to open, or cancels the wait.
fn spring(app: &mut Tern, node: Option<NodeIx>) {
	if app.tree.drag.spring.map(|(n, _)| n) == node {
		return;
	}
	let body = super::body(app);
	if let Some((_, timer)) = app.tree.drag.spring.take() {
		app.ui.cancel_timer_for(body, timer);
	}
	let Some(node) = node else { return };
	let timer = app.ui.after_for(body, SPRING_MS, move |doc| {
		doc.emit(body, super::TreeAction::Spring(node));
	});
	app.tree.drag.spring = Some((node, timer));
}

/// Opens a closed folder after [`SPRING_MS`] of drag hover.
pub(super) fn spring_open(app: &mut Tern, node: NodeIx) {
	if app.tree.drag.spring.is_none_or(|(n, _)| n != node) || !app.tree.drag.over {
		return;
	}
	app.tree.drag.spring = None;
	let row = app.session.files.root().and_then(|r| {
		let (tree, flat, _) = r.shown();
		flat.find(tree, node).filter(|_| !tree.is_open(node))
	});
	if let Some(i) = row {
		super::input::toggle_row(app, i, false);
	}
}

/// Sets the edge scroll speed for a pointer at `y`, starting the tick.
fn edge_scroll(app: &mut Tern, y: f32) {
	let owner = super::body(app);
	let r = app.ui.rect(owner).raw();
	let z = super::zoom::factor(app);
	let speed = drag::edge_speed(y, r.y, r.h, z, EDGE, SCROLL_MAX);
	app.tree
		.drag
		.scroll
		.update(&mut app.ui, owner, speed, |doc| crate::view::defer(doc, tick));
}

/// One edge scroll step; the highlight follows the row now under the
/// pointer.
fn tick(app: &mut Tern) {
	let speed = app.tree.drag.scroll.tick();
	if speed == 0.0 || !app.tree.drag.over {
		return;
	}
	let body = super::body(app);
	if drag::scroll(&mut app.ui, body, speed) {
		super::rows::scrolled(app);
		let (x, y) = (app.tree.drag.pointer.x, app.tree.drag.pointer.y);
		let lit = app
			.ui
			.hit_test(x, y)
			.and_then(|n| target_at(app, n, y))
			.and_then(|t| t.lit);
		if app.tree.drag.lit {
			light(app, lit);
		}
	}
	app.tree
		.drag
		.scroll
		.update(&mut app.ui, body, speed, |doc| crate::view::defer(doc, tick));
}

/// Synchronous `Drop` handler on the tree root.
fn tree_drop_event(doc: &mut Document, ev: &mut Event) {
	let meta = doc
		.state::<DragMeta>(doc.root())
		.cloned()
		.unwrap_or_default();
	let files = ev.data.as_ref().map_or_default(|d| d.files.clone());
	if meta.session.is_none() && files.is_empty() {
		return;
	}
	ev.stop();
	let (x, y, target, performed, allowed) =
		(ev.x, ev.y, ev.target, ev.drop_operation(), ev.allowed);
	crate::view::defer(doc, move |app| tree_drop(app, x, y, target, files, performed, allowed));
}

/// A drop on the tree: moves or copies into the target folder.
fn tree_drop(
	app: &mut Tern,
	x: f32,
	y: f32,
	ev_target: NodeId,
	files: Vec<PathBuf>,
	performed: Option<DropOp>,
	allowed: DragOps,
) {
	let node = app.ui.hit_test(x, y).unwrap_or(ev_target);
	let target = target_at(app, node, y);
	let mods = app.tree.drag.mods;
	app.tree.drag.over = false;
	clear_hover(app);
	let (Some(target), Some(performed)) = (target, performed) else {
		finish_tree(app, drag::Finish::Cancel(None));
		return;
	};
	if let Some(order) = target.order {
		filetree::reorder(&mut app.session, order.dir, &order.moving, order.anchor, order.after);
		finish_tree(app, drag::Finish::Commit(None));
		app.render_files();
		return;
	}
	let Some(host) = app.session.files.root().map(|r| r.key.host) else {
		return;
	};
	let Some((op, items)) = landing(app, host, &target.dir, files, performed, allowed, mods) else {
		return;
	};
	let label = label(op, &items, &target.dir);
	finish_tree(app, drag::Finish::Commit(Some((file_op(op, items, target.dir), label))));
}

/// Applies a validated file drop or clears a refused target.
fn finish_tree(app: &mut Tern, outcome: drag::Finish<Option<(Op, String)>>) {
	drag::finish(
		app,
		outcome,
		|app, operation| {
			if let Some((op, label)) = operation {
				filetree::run_op(&mut app.session, op, label, false, false);
				app.render_files();
			}
		},
		|app, _| clear_hover(app),
		None,
	);
}

/// The toast's headline: "Moved 3 items to src", "Copied a.rs to src".
fn label(op: DropOp, items: &[PathBuf], dir: &Path) -> String {
	let verb = if op == DropOp::Move {
		"Moved"
	} else {
		"Copied"
	};
	let what = match items {
		[one] => one
			.file_name()
			.map_or_else(|| one.display().to_string(), |n| n.to_string_lossy().into_owned()),
		many => format!("{} items", many.len()),
	};
	let to = dir
		.file_name()
		.map_or_else(|| dir.display().to_string(), |n| n.to_string_lossy().into_owned());
	stencil_i18n::tr!(
		"files_carly.files_drag.verb_what_to_to",
		verb = stencil_i18n::Arg::display(&verb),
		what = stencil_i18n::Arg::display(&what),
		to = stencil_i18n::Arg::display(&to)
	)
}

/// Whether every one of `items` is on `dir`'s volume (Finder's rule: a
/// drop there moves, from another volume copies).
#[cfg(unix)]
fn same_volume(items: &[PathBuf], dir: &Path) -> bool {
	use std::os::unix::fs::MetadataExt;
	let Ok(dev) = std::fs::metadata(dir).map(|m| m.dev()) else {
		return false;
	};
	items
		.iter()
		.all(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.dev() == dev))
}

/// Whether every one of `items` is on `dir`'s volume (its drive or share).
#[cfg(not(unix))]
fn same_volume(items: &[PathBuf], dir: &Path) -> bool {
	fn volume(p: &Path) -> Option<std::path::Component<'_>> {
		p.components().next()
	}
	items.iter().all(|p| volume(p) == volume(dir))
}

// ------------------------------------------------------------ onto a pane

/// Makes pane `pane`'s body (`.tn-body`) take dropped files: typed at a
/// terminal's prompt, opened by a browser block.
pub fn attach_pane_body(doc: &mut Document, body: NodeId, pane: u64) {
	doc.on(body, EventKind::DragEnter, move |doc, ev| {
		pane_over_event(doc, pane, body, ev);
	});
	doc.on(body, EventKind::DragOver, move |doc, ev| {
		pane_over_event(doc, pane, body, ev);
	});
	doc.on(body, EventKind::DragLeave, move |doc, _| {
		crate::view::defer(doc, move |app| pane_leave(app, pane));
	});
	doc.on(body, EventKind::Drop, move |doc, ev| {
		pane_drop_event(doc, pane, body, ev);
	});
}

fn pane_verdict_doc(meta: &DragMeta, pane: u64, ev: &Event) -> Option<bool> {
	let p = meta.panes.get(&pane)?;
	if (p.is_file && ev.is_prevented()) || p.is_canvas {
		return None;
	}
	let from = files_host_doc(meta, ev)?;
	let at = hosts::host_of(pane);
	if p.is_page {
		return hosts::on_this_machine(from).then_some(true);
	}
	match reach(from, at, meta.session.is_some(), p.is_term) {
		Some(Reach::There) => Some(true),
		#[cfg(native)]
		Some(Reach::Upload) => Some(p.upload_ok),
		_ => Some(false),
	}
}

fn pane_over_event(doc: &mut Document, pane: u64, body: NodeId, ev: &mut Event) {
	let meta = doc
		.state::<DragMeta>(doc.root())
		.cloned()
		.unwrap_or_default();
	let Some(ok) = pane_verdict_doc(&meta, pane, ev) else {
		return;
	};
	ev.stop();
	if ok {
		ev.set_drop_operation(pick(DropOp::Copy, ev.allowed));
	} else {
		ev.set_drop_operation(None);
	}
	let (ev_target, x, y, kinds_files, prevented) =
		(ev.target, ev.x, ev.y, ev.kinds.files, ev.is_prevented());
	crate::view::defer(doc, move |app| {
		pane_over(app, pane, body, ev_target, x, y, kinds_files, prevented);
	});
}

fn pane_drop_event(doc: &mut Document, pane: u64, body: NodeId, ev: &mut Event) {
	let meta = doc
		.state::<DragMeta>(doc.root())
		.cloned()
		.unwrap_or_default();
	if pane_verdict_doc(&meta, pane, ev).is_none() {
		return;
	}
	ev.stop();
	let (ev_target, x, y, kinds_files, prevented) =
		(ev.target, ev.x, ev.y, ev.kinds.files, ev.is_prevented());
	let files = ev.data.as_ref().map_or_default(|d| d.files.clone());
	crate::view::defer(doc, move |app| {
		pane_drop(app, pane, body, ev_target, x, y, kinds_files, prevented, files);
	});
}

/// Whether pane `pane` takes the drag (`Err`: the refusal's hint); `None`
/// when the drag is not one for it to answer (no files, an editor block).
fn pane_verdict(
	app: &Tern,
	pane: u64,
	kinds_files: usize,
	prevented: bool,
) -> Option<Result<(), String>> {
	let p = app.session.pane(pane)?;
	// The document inside answered (and takes the drop) itself; a canvas
	// takes images, image files and text wherever they land on it.
	if (p.file().is_some() && prevented) || p.canvas().is_some() {
		return None;
	}
	let from = files_host(app, kinds_files)?;
	let at = hosts::host_of(pane);
	if p.page().is_some() {
		return hosts::on_this_machine(from).then_some(Ok(()));
	}
	match reach(from, at, app.tree.drag.session.is_some(), p.term.is_some()) {
		Some(Reach::There) => Some(Ok(())),
		#[cfg(native)]
		Some(Reach::Upload) => Some(crate::view::upload::client(app, at, "attach").map(drop)),
		_ => {
			Some(Err(format!("Files on {} aren't on {}", host_label(app, from), host_label(app, at))))
		},
	}
}

/// How dropped files reach a pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
	/// By their paths: they are on the pane's host.
	There,
	/// Copied to the pane's host first ([`crate::view::upload`]).
	Upload,
}

/// How files on host `from` (`tree`: a Files drag's, else another app's)
/// reach a pane on host `at` (`term`: a terminal): on its host by their
/// paths, those of a remote host only from its own tree; this machine's
/// onto another host's terminal by an upload. `None`: they can't.
const fn reach(from: HostId, at: HostId, tree: bool, term: bool) -> Option<Reach> {
	let local = hosts::on_this_machine(from);
	if from == at && (local || tree) {
		Some(Reach::There)
	} else if local && term {
		Some(Reach::Upload)
	} else {
		None
	}
}

/// How a hint names `host`.
fn host_label(app: &Tern, host: HostId) -> String {
	if hosts::on_this_machine(host) {
		return String::from(hosts::THIS_MACHINE);
	}
	app.session
		.host(host)
		.map_or_else(|| String::from("the other host"), |h| h.name.clone())
}

/// The edge of pane `pane` a drop at `(x, y)` splits (`None`: the pane
/// takes it), as a dragged pane's would ([`panedrag::edge_at`]). Only a
/// pane on the files' host splits (a tab holds one host's blocks), a
/// picture in picture never does, and neither does a drop on omp's
/// composer.
fn pane_edge(
	app: &mut Tern,
	pane: u64,
	body: NodeId,
	target: NodeId,
	x: f32,
	y: f32,
	kinds_files: usize,
) -> Option<Dir> {
	if files_host(app, kinds_files) != Some(hosts::host_of(pane))
		|| app.session.is_pip(pane)
		|| on_composer(app, pane, target)
	{
		return None;
	}
	let r = app.ui.rect(app.stage.pane_root(pane).unwrap_or(body)).raw();
	(r.w > 0.0 && r.h > 0.0)
		.then(|| panedrag::edge_at((x - r.x) / r.w, (y - r.y) / r.h))
		.flatten()
}

/// The text handing pane `pane`'s program `paths`, dropped or pasted.
///
/// Attachments for a TSP program such as omp ([`browse::attach_text`]),
/// else the paths typed at its prompt, shell-quoted, a space after
/// ([`browse::insert_text`]). `None` when the pane is gone.
pub fn paths_text(app: &Tern, pane: u64, paths: &[PathBuf]) -> Option<String> {
	let cwd = &app.session.pane(pane)?.dir.path;
	Some(if has_surface(app, pane) {
		browse::attach_text(cwd, paths)
	} else {
		let mut text = browse::insert_text(cwd, paths);
		text.push(' ');
		text
	})
}

/// Whether `node` is in the dock of pane `pane`'s live surface (omp's
/// composer, at the pane's bottom edge): files dropped there attach
/// wherever it sits, as they would dropped on any chat's input.
fn on_composer(app: &Tern, pane: u64, node: NodeId) -> bool {
	has_surface(app, pane)
		&& app
			.ui
			.inclusive_ancestors(node)
			.any(|n| app.ui.has_class(n, "sf-dock"))
}

/// Whether pane `pane` is a terminal whose screen shows a live surface (a
/// TSP program such as omp owns it): its center and composer take drops as
/// attachments.
fn has_surface(app: &Tern, pane: u64) -> bool {
	app.session
		.pane(pane)
		.and_then(|p| p.term.as_ref())
		.is_some_and(|t| t.screen().surfaces().live().is_some())
}

/// Where a drop on pane `pane` lands (an edge, or the pane: `Swap`) and
/// what the overlay calls it.
fn pane_zone(
	app: &mut Tern,
	pane: u64,
	body: NodeId,
	target: NodeId,
	x: f32,
	y: f32,
	kinds_files: usize,
) -> (Place, String) {
	if let Some(dir) = pane_edge(app, pane, body, target, x, y, kinds_files) {
		let side = match dir {
			Dir::Left => "left",
			Dir::Right => "right",
			Dir::Up => "above",
			Dir::Down => "below",
		};
		return (
			Place::Edge(dir),
			stencil_i18n::tr!(
				"files_carly.files_drag.open_side",
				side = stencil_i18n::Arg::display(&side)
			),
		);
	}
	if app
		.session
		.pane(pane)
		.is_some_and(|p| p.page().is_some() || p.file().is_some())
	{
		return (Place::Swap, stencil_i18n::tr!("files_carly.files_drag.open_here").into_owned());
	}
	let n = app
		.tree
		.drag
		.session
		.as_ref()
		.map_or(kinds_files, |s| s.paths.len());
	let attach = has_surface(app, pane);
	(
		Place::Swap,
		if attach && n > 1 {
			stencil_i18n::tr!("files_carly.files_drag.attach_n_files", n = n)
		} else if attach {
			stencil_i18n::tr!("files_carly.files_drag.attach").into_owned()
		} else if n > 1 {
			stencil_i18n::tr!("files_carly.files_drag.insert_n_paths", n = n)
		} else {
			stencil_i18n::tr!("files_carly.files_drag.insert_path").into_owned()
		},
	)
}

/// A drag over pane `pane`'s body: accepts files, showing where they land
/// (the `panedrag` overlay), or refuses another host's with a hint.
#[expect(clippy::too_many_arguments, reason = "deferred drag-over event snapshot")]
fn pane_over(
	app: &mut Tern,
	pane: u64,
	body: NodeId,
	target: NodeId,
	x: f32,
	y: f32,
	kinds_files: usize,
	prevented: bool,
) {
	let Some(verdict) = pane_verdict(app, pane, kinds_files, prevented) else {
		return;
	};
	match verdict {
		Ok(()) => {
			refusing(app, pane, false);
			let (place, label) = pane_zone(app, pane, body, target, x, y, kinds_files);
			panedrag::show_on_pane(app, Some((pane, place, &label)));
		},
		Err(hint) => {
			panedrag::show_on_pane(app, None);
			ui!(retain &mut app.ui, body =>
				<span class="tn-nodrop" aria-live="polite">{hint.as_str()}</span>
			);
			refusing(app, pane, true);
		},
	}
}

/// Shows pane `pane` refusing the drag (its `.no-drop` hint) or not.
fn refusing(app: &mut Tern, pane: u64, on: bool) {
	if let Some(root) = app.stage.pane_root(pane) {
		app.ui.toggle_class(root, "no-drop", on);
	}
}

/// The drag left pane `pane`'s body: its hint goes, and the overlay when
/// it shows this pane's zone (the next pane's enter comes first and its
/// over re-shows one).
fn pane_leave(app: &mut Tern, pane: u64) {
	refusing(app, pane, false);
	if panedrag::zone_pane(app) == Some(pane) {
		panedrag::show_on_pane(app, None);
	}
}

/// A drop on pane `pane`: on an edge, opens the files in blocks split off
/// that side (the last one focused); else types the paths (a browser block
/// opens the first) and focuses the pane. The keys follow (see
/// [`keys_to_pane`]).
#[expect(clippy::too_many_arguments, reason = "deferred drop event snapshot")]
fn pane_drop(
	app: &mut Tern,
	pane: u64,
	body: NodeId,
	target: NodeId,
	x: f32,
	y: f32,
	kinds_files: usize,
	prevented: bool,
	files: Vec<PathBuf>,
) {
	let Some(verdict) = pane_verdict(app, pane, kinds_files, prevented) else {
		return;
	};
	refusing(app, pane, false);
	panedrag::show_on_pane(app, None);
	if verdict.is_err() {
		return;
	}
	let (host, paths) = dropped_files(app, files);
	let edge = pane_edge(app, pane, body, target, x, y, kinds_files);
	let Some(p) = app.session.pane(pane) else {
		return;
	};
	let editor = p.file().is_some();
	// An edge splits; an editor block's center shows the first file itself.
	let opens = edge
		.map(|dir| Where::Split(pane, dir))
		.or_else(|| editor.then_some(Where::Replace(pane)));
	if let Some(first) = opens {
		// Relative paths read from the pane's directory, as its shell would
		// read them typed.
		let files: Vec<PathBuf> = paths
			.iter()
			.map(|path| crate::pathlink::join(&p.dir.path, path))
			.collect();
		let dir = edge.unwrap_or(Dir::Right);
		if open_files(app, host, &files, |last| last.map_or(first, |l| Where::Split(l, dir))) {
			keys_to_pane(app);
			return;
		}
	}
	if editor {
		return;
	}
	let Some(first) = paths.first() else { return };
	let Some(p) = app.session.pane(pane) else {
		return;
	};
	if p.page().is_some() {
		if let Some(url) = stencil_os::path::file_url(first) {
			app.session.navigate(pane, &url);
		}
	} else if host != hosts::host_of(pane) {
		// This machine's files onto another host's terminal (the verdict
		// lets no other through): their copies there are handed over.
		#[cfg(native)]
		{
			use crate::view::upload::{self, Target};
			upload::start(app, hosts::host_of(pane), paths, Target::Pane { pane, paste: false });
		}
		crate::view::stage::drop_ripple(app, pane, x, y);
	} else if let Some(text) = paths_text(app, pane, &paths) {
		app.paste_into(pane, &text, Vec::new());
		crate::view::stage::drop_ripple(app, pane, x, y);
	}
	app.session.focus(pane);
	keys_to_pane(app);
}

/// Gives the focused pane the keys after a drop: a tree that held them
/// (a drag out of it) lets go, so typing goes where the files went.
fn keys_to_pane(app: &mut Tern) {
	if super::has_focus(app) {
		app.ui.blur();
	}
	app.render();
	crate::view::stage::focus_grid(app);
}

/// Opens the files among `paths` (on `host`) in file blocks, each where
/// `how` says given the block the one before opened in (`None` for the
/// first). At most [`OPEN_MAX`] (the tree's multi-open); false when none
/// opened (folders never open in blocks); one a plugin's route took
/// counts as opened.
fn open_files(
	app: &mut Tern,
	host: HostId,
	paths: &[PathBuf],
	how: impl Fn(Option<u64>) -> Where,
) -> bool {
	let (mut last, mut taken) = (None, false);
	for path in paths.iter().filter(|p| !is_folder(host, p)).take(OPEN_MAX) {
		let open = Open::new(FileRef { host, path: path.clone() }, how(last));
		let opened = file::open_from(app, open, crate::plugins::Origin::Drop);
		taken |= opened != file::Opened::Failed;
		last = opened.block().or(last);
	}
	taken
}

// ------------------------------------------------- onto the New tab button

/// Makes the New tab button `node` take dropped files: each opens in a tab
/// of its own (panes dropped on it are `panedrag`'s).
pub fn attach_new_tab(doc: &mut Document, node: NodeId) {
	let over = move |doc: &mut Document, ev: &mut Event| {
		let meta = doc
			.state::<DragMeta>(doc.root())
			.cloned()
			.unwrap_or_default();
		let Some(fits) = tab_verdict_doc(&meta, ev) else {
			return;
		};
		ev.stop();
		ev.set_drop_operation(pick(DropOp::Copy, ev.allowed).filter(|_| fits));
		doc.toggle_class(node, "drop", fits);
	};
	doc.on(node, EventKind::DragEnter, over);
	doc.on(node, EventKind::DragOver, over);
	doc.on(node, EventKind::DragLeave, move |doc, _| {
		doc.remove_class(node, "drop");
	});
	doc.on(node, EventKind::Drop, move |doc, ev| {
		doc.remove_class(node, "drop");
		let meta = doc
			.state::<DragMeta>(doc.root())
			.cloned()
			.unwrap_or_default();
		let Some(fits) = tab_verdict_doc(&meta, ev) else {
			return;
		};
		ev.stop();
		let files = ev.data.as_ref().map_or_default(|d| d.files.clone());
		crate::view::defer(doc, move |app| {
			let (host, paths) = dropped_files(app, files);
			if fits && open_files(app, host, &paths, |_| Where::Tab) {
				keys_to_pane(app);
			}
		});
	});
}

/// Whether the New tab button takes the files `ev` drags: those on the
/// current session's host (its tabs hold that host's blocks); `None` when
/// it drags none.
fn tab_verdict_doc(meta: &DragMeta, ev: &Event) -> Option<bool> {
	files_host_doc(meta, ev).map(|host| host == meta.current_host)
}

/// Whether `path` on `host` is a folder, as far as this machine can tell.
#[cfg(native)]
fn is_folder(host: HostId, path: &Path) -> bool {
	host == hosts::LOCAL && path.is_dir()
}

/// Never: a browser tab can't tell.
#[cfg(wasm)]
const fn is_folder(_: HostId, _: &Path) -> bool {
	false
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A remote host's slot.
	const BOX: HostId = 2;

	/// Receivers read a `file://` URL as one more file: a drop outside this
	/// window's own drag session would land each file twice.
	#[test]
	fn a_drag_out_carries_each_file_once() {
		let dir = tempfile::tempdir().expect("tmp");
		let session = crate::session::Session::new(
			crate::settings::Settings::default(),
			dir.path().to_path_buf(),
			true,
		);
		let mut app = Tern::new(session);
		let paths = vec![dir.path().join("my notes.md"), dir.path().join("b.png")];
		arm_paths(&mut app, hosts::LOCAL, paths.clone(), Vec2::new(0.0, 0.0), None);
		pointermove(&mut app, Vec2::new(THRESHOLD * 2.0, 0.0));
		let data = &app.ui.input().drag_out().expect("a drag").data;
		assert_eq!(data.files, paths);
		assert_eq!(data.urls, Vec::<String>::new());
	}

	#[test]
	fn this_machines_files_reach_another_hosts_terminal_by_upload() {
		// Finder's files and this machine's Files drag alike.
		assert_eq!(reach(hosts::LOCAL, BOX, false, true), Some(Reach::Upload));
		assert_eq!(reach(hosts::LOCAL, BOX, true, true), Some(Reach::Upload));
		// A remote editor block opens its own host's files only.
		assert_eq!(reach(hosts::LOCAL, BOX, false, false), None);
		assert_eq!(reach(hosts::LOCAL, hosts::LOCAL, false, true), Some(Reach::There));
	}

	#[test]
	fn a_remote_hosts_files_reach_only_its_own_panes() {
		assert_eq!(reach(BOX, BOX, true, true), Some(Reach::There));
		assert_eq!(reach(BOX, 3, true, true), None);
		assert_eq!(reach(BOX, hosts::LOCAL, true, true), None);
	}
}

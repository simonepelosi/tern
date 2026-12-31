//! Per-block filesystem engine for the Files (Explorer) block.
//!
//! Wraps `stencil_files::worker::Worker` (local host) or `FsSession` (remote
//! daemon host) with `Opts { metadata: true, .. }`, providing:
//! - Live-watched directory listings with full entry metadata (`size`, `mtime`,
//!   `mode`, git status)
//! - Ancestor chain listings for Finder Miller Columns mode
//! - Recursive fuzzy filter/search via the engine's path index
//! - Undoable file operations (`rename`, `create`, `move`, `copy`, `trash`,
//!   `delete`, `undo`, `redo`)

use std::path::{Path, PathBuf};

use stencil_files::{
	listing::Listing,
	model::{Load, NodeIx, Tree},
	ops::{Op, Outcome, UndoRecord},
	proto::{Change, Event, Match, Opts, Prio, RelPath, Request, join, rel_of},
};
use stencil_vcs::WorktreeSummary;

use super::model::{EntryItem, columns_base};
use crate::session::{
	Session,
	explorer::ViewMode,
	hosts::{self, HostId},
};

/// Maximum undo history entries kept per Explorer block.
const MAX_UNDO: usize = 32;

/// Local or remote `stencil-files` engine.
enum Engine {
	#[cfg(native)]
	Local(stencil_files::worker::Worker),
	Remote(crate::daemon::client::FsSession),
}

impl Engine {
	fn send(&self, req: Request) {
		match self {
			#[cfg(native)]
			Self::Local(w) => w.send(req),
			Self::Remote(s) => s.send(req),
		}
	}

	fn try_recv(&self) -> Option<Event> {
		match self {
			#[cfg(native)]
			Self::Local(w) => w.try_recv(),
			Self::Remote(s) => s.try_recv(),
		}
	}
}

/// Filter/search state backed by `stencil-files`'s recursive index.
#[derive(Default)]
pub struct SearchState {
	pub query:      String,
	pub generation: u32,
	pub matches:    Vec<Match>,
	pub total:      u32,
	pub indexed:    u32,
	pub done:       bool,
	pub answered:   bool,
}

/// Completed file operation surfaced to the view (for toasts & refreshes).
pub struct OpFinished {
	pub outcome:  Outcome,
	pub was_undo: bool,
	pub was_redo: bool,
}

/// One in-flight file operation.
struct InFlightOp {
	id:       u32,
	was_undo: bool,
	was_redo: bool,
}

/// Per-Explorer-block filesystem session.
pub struct ExplorerBackend {
	pub(super) host: HostId,
	engine:          Option<Engine>,
	/// Index options sent with the current open request, including while it is
	/// in flight.
	options:         Option<Opts>,
	/// The root directory currently opened on `engine`.
	pub root:        PathBuf,
	/// The directory the user is currently browsing (`>= root`).
	pub current:     PathBuf,
	/// Whether the engine opened `root` cleanly.
	pub opened:      bool,
	/// Error opening `root`, if any.
	pub error:       Option<String>,
	/// Git repository root (if `root` is inside one).
	pub repo:        Option<PathBuf>,
	/// Git worktree summary (branch, ahead/behind, counts).
	pub git:         Option<WorktreeSummary>,
	/// Whether filesystem events arrive live.
	pub live:        bool,
	/// Arena tree of listed folders under `root`.
	pub tree:        Tree,
	/// Recursive search state.
	pub search:      SearchState,
	/// Next operation id.
	next_op:         u32,
	/// In-flight operation metadata.
	in_flight:       Vec<InFlightOp>,
	/// Undo stack.
	undo_stack:      Vec<UndoRecord>,
	/// Redo stack.
	redo_stack:      Vec<UndoRecord>,
	/// Bumps whenever listings, statuses, or search results change.
	pub rev:         u64,
}

impl ExplorerBackend {
	/// Creates a new backend for `host` browsing `dir`.
	pub fn new(host: HostId, dir: PathBuf) -> Self {
		Self {
			host,
			engine: None,
			options: None,
			root: dir.clone(),
			current: dir,
			opened: false,
			error: None,
			repo: None,
			git: None,
			live: true,
			tree: Tree::new(),
			search: SearchState::default(),
			next_op: 1,
			in_flight: Vec::new(),
			undo_stack: Vec::new(),
			redo_stack: Vec::new(),
			rev: 0,
		}
	}

	/// Ensures the engine is started and pointed at the appropriate root for
	/// `(dir, mode)`.
	pub fn sync_target(
		&mut self,
		session: &Session,
		wake: stencil_thread::Wake,
		host: HostId,
		dir: &Path,
		mode: ViewMode,
		show_hidden: bool,
		show_ignored: bool,
	) {
		if self.host != host {
			self.engine = None;
			self.host = host;
		}
		if self.engine.is_none() {
			self.engine = start_engine(session, host, wake);
			self.options = None;
			if let Some(eng) = &self.engine {
				eng.send(Request::Shown(true));
			}
			self.opened = false;
		}
		let home =
			(mode == ViewMode::Columns && hosts::on_this_machine(host)).then(crate::session::home_dir);
		let desired_root = match mode {
			ViewMode::Columns => columns_base(dir, self.repo.as_deref(), home.as_deref()),
			ViewMode::List | ViewMode::Grid | ViewMode::Gallery => dir,
		};
		let opts =
			Opts { hidden: show_hidden, search_ignored: show_ignored, metadata: true };
		if self.current != dir {
			dir.clone_into(&mut self.current);
		}
		if desired_root != self.root || self.options.is_none() {
			desired_root.clone_into(&mut self.root);
			self.tree = Tree::new();
			self.opened = false;
			self.error = None;
			self.search = SearchState::default();
			if let Some(eng) = &self.engine {
				eng.send(Request::Open { root: self.root.clone(), opts });
				self.options = Some(opts);
			}
			self.rev += 1;
			return;
		}
		if self.options != Some(opts)
			&& let Some(eng) = &self.engine
		{
			eng.send(Request::SetOpts(opts));
			self.options = Some(opts);
			// The engine drops its index, so request fresh matches even if the
			// text didn't change.
			if !self.search.query.is_empty() {
				let query = std::mem::take(&mut self.search.query);
				self.set_search(query);
			}
		}
		if mode == ViewMode::Columns && self.opened {
			self.request_column_chain();
		}
	}

	/// Forces a fresh listing of the active folder (and git status refresh).
	pub fn refresh(&mut self) {
		if let Some(eng) = &self.engine {
			let rel = rel_of(&self.root, &self.current).unwrap_or_default();
			eng.send(Request::List { dir: rel, prio: Prio::Visible });
			eng.send(Request::Refresh);
		}
	}

	/// Requests listing for a folder relative to `self.root` (used for Miller
	/// Columns and breadcrumb sibling menus).
	pub fn request_list(&mut self, rel: RelPath) {
		if let Some(ix) = self.tree.resolve(&rel) {
			if matches!(self.tree.load(ix), Load::Loading | Load::Loaded) {
				return;
			}
			self.tree.set_loading(ix);
		}
		if let Some(eng) = &self.engine {
			eng.send(Request::List { dir: rel, prio: Prio::Visible });
		}
	}

	/// Requests listings for every folder from `self.root` down to
	/// `self.current`.
	pub fn request_column_chain(&mut self) {
		self.request_list(Vec::new());
		let Some(rel) = rel_of(&self.root, &self.current) else {
			return;
		};
		if rel.is_empty() {
			return;
		}
		let mut acc = Vec::with_capacity(rel.len());
		for part in rel.split(|&b| b == b'/').filter(|p| !p.is_empty()) {
			if !acc.is_empty() {
				acc.push(b'/');
			}
			acc.extend_from_slice(part);
			self.request_list(acc.clone());
		}
	}

	/// Updates the recursive search query (empty clears search).
	pub fn set_search(&mut self, query: String) {
		if self.search.query == query {
			return;
		}
		self.search.query = query.clone();
		self.search.generation = self.search.generation.wrapping_add(1).max(1);
		self.search.matches.clear();
		self.search.total = 0;
		self.search.answered = query.is_empty();
		if let Some(eng) = &self.engine {
			eng.send(Request::Filter {
				generation: self.search.generation,
				query,
				exclude: Vec::new(),
			});
		}
		self.rev += 1;
	}

	/// Runs a file operation on the host engine.
	pub fn run_op(&mut self, op: Op) -> Option<u32> {
		let eng = self.engine.as_ref()?;
		let id = self.next_op;
		self.next_op = self.next_op.wrapping_add(1).max(1);
		self
			.in_flight
			.push(InFlightOp { id, was_undo: false, was_redo: false });
		eng.send(Request::Op { id, change: Change::Run(op) });
		Some(id)
	}

	/// Undoes the most recent undoable file operation.
	pub fn undo(&mut self) -> bool {
		let Some(record) = self.undo_stack.pop() else {
			return false;
		};
		let Some(eng) = &self.engine else {
			self.undo_stack.push(record);
			return false;
		};
		let id = self.next_op;
		self.next_op = self.next_op.wrapping_add(1).max(1);
		self
			.in_flight
			.push(InFlightOp { id, was_undo: true, was_redo: false });
		eng.send(Request::Op { id, change: Change::Revert(record) });
		true
	}

	/// Redoes the most recently undone file operation.
	pub fn redo(&mut self) -> bool {
		let Some(record) = self.redo_stack.pop() else {
			return false;
		};
		let Some(eng) = &self.engine else {
			self.redo_stack.push(record);
			return false;
		};
		let id = self.next_op;
		self.next_op = self.next_op.wrapping_add(1).max(1);
		self
			.in_flight
			.push(InFlightOp { id, was_undo: false, was_redo: true });
		eng.send(Request::Op { id, change: Change::Revert(record) });
		true
	}

	/// Whether any file operation can be undone.
	pub fn can_undo(&self) -> bool {
		!self.undo_stack.is_empty()
	}

	/// Whether any undone file operation can be redone.
	pub fn can_redo(&self) -> bool {
		!self.redo_stack.is_empty()
	}

	/// Drains pending events from the engine; returns `(changed,
	/// completed_ops)`.
	pub fn poll(&mut self) -> (bool, Vec<OpFinished>) {
		let mut changed = false;
		let mut ops = Vec::new();
		let mut events = Vec::new();
		if let Some(eng) = &self.engine {
			while let Some(ev) = eng.try_recv() {
				events.push(ev);
				if events.len() >= 64 {
					break;
				}
			}
		}
		for ev in events {
			changed = true;
			match ev {
				Event::Opened { root, repo, error } => {
					self.root = root;
					self.repo = repo;
					self.error = error;
					self.opened = self.error.is_none();
					if self.opened {
						self.request_column_chain();
					}
				},
				Event::Listed { dir, listing } => {
					if let Some(ix) = self.tree.resolve(&dir) {
						self.tree.merge(ix, &listing);
						// If we are in Columns mode and a child along `self.current`
						// just became resolvable, list it now!
						self.request_column_chain();
					}
				},
				Event::Delta { dir, added, removed } => {
					if let Some(ix) = self.tree.resolve(&dir)
						&& self.tree.load(ix) == Load::Loaded
					{
						let current = kids_listing(&self.tree, ix);
						let full = current.patched(&added, &removed);
						self.tree.merge(ix, &full);
					}
				},
				Event::Failed { dir, error } => {
					if let Some(ix) = self.tree.resolve(&dir) {
						self.tree.fail(ix, error);
					}
				},
				Event::Status { delta, summary, .. } => {
					self.tree.apply_status(&delta);
					self.git = Some(summary);
				},
				Event::Matches { generation, items, total, indexed, done, .. } => {
					if generation == self.search.generation {
						self.search.matches = items;
						self.search.total = total;
						self.search.indexed = indexed;
						self.search.done = done;
						self.search.answered = true;
					}
				},
				Event::OpDone { id, outcome } => {
					let meta = self
						.in_flight
						.iter()
						.position(|o| o.id == id)
						.map(|i| self.in_flight.remove(i));
					let (was_undo, was_redo) = meta.map_or((false, false), |m| (m.was_undo, m.was_redo));
					if let Some(undo) = outcome.record.clone() {
						if was_undo {
							self.redo_stack.push(undo);
						} else {
							self.undo_stack.push(undo);
							if !was_redo {
								self.redo_stack.clear();
							}
							if self.undo_stack.len() > MAX_UNDO {
								self.undo_stack.remove(0);
							}
						}
					}
					ops.push(OpFinished { outcome, was_undo, was_redo });
				},
				Event::Live(on) => {
					self.live = on;
				},
				Event::Resolved { .. } => {},
			}
		}
		if changed {
			self.rev += 1;
		}
		(changed, ops)
	}

	/// Returns the entries of `dir` (relative to `self.root`), filtered by
	/// `show_hidden` and `show_ignored`.
	pub fn entries_in(
		&self,
		rel: &[u8],
		show_hidden: bool,
		show_ignored: bool,
	) -> (Load, Option<String>, Vec<EntryItem>) {
		let Some(ix) = self.tree.resolve(rel) else {
			return (Load::Loading, None, Vec::new());
		};
		let load = self.tree.load(ix);
		let err = self.tree.error(ix).map(str::to_owned);
		let mut items = Vec::with_capacity(self.tree.kids(ix).len());
		for &kid in self.tree.kids(ix) {
			let item = EntryItem::from_tree(self.host, &self.root, &self.tree, kid);
			if !show_hidden && item.is_hidden() {
				continue;
			}
			if !show_ignored && item.is_ignored() {
				continue;
			}
			items.push(item);
		}
		(load, err, items)
	}

	/// Returns the entries of `self.current`.
	pub fn current_entries(
		&self,
		show_hidden: bool,
		show_ignored: bool,
	) -> (Load, Option<String>, Vec<EntryItem>) {
		if let Some(err) = &self.error {
			return (Load::Failed, Some(err.clone()), Vec::new());
		}
		let rel = rel_of(&self.root, &self.current).unwrap_or_default();
		self.entries_in(&rel, show_hidden, show_ignored)
	}

	/// Returns the Miller Columns chain from `self.root` down to `self.current`
	/// (and if a subfolder is selected in the last column, optionally its
	/// preview column).
	pub fn column_chain(&self) -> Vec<(PathBuf, RelPath, Option<Vec<u8>>)> {
		let mut out = Vec::new();
		let rel = rel_of(&self.root, &self.current).unwrap_or_default();
		let parts: Vec<&[u8]> = rel
			.split(|&b| b == b'/')
			.filter(|p| !p.is_empty())
			.collect();
		let mut acc_rel = Vec::new();
		for i in 0..=parts.len() {
			let dir_path = join(&self.root, &acc_rel);
			let active_child = parts.get(i).map(|p| p.to_vec());
			out.push((dir_path, acc_rel.clone(), active_child));
			if let Some(part) = parts.get(i) {
				if !acc_rel.is_empty() {
					acc_rel.push(b'/');
				}
				acc_rel.extend_from_slice(part);
			}
		}
		out
	}
}

/// Reconstructs a `Listing` of `dir`'s currently loaded children in `tree`.
fn kids_listing(tree: &Tree, dir: NodeIx) -> Listing {
	let kids = tree.kids(dir);
	let mut listing = Listing::with_capacity(kids.len());
	for &kid in kids {
		listing.push_meta(
			tree.name(kid),
			tree.kind(kid),
			tree.flags(kid),
			tree.size(kid),
			tree.mtime(kid),
			tree.btime(kid),
			tree.mode(kid),
		);
	}
	listing
}

/// Starts a local `Worker` or remote `FsSession` for `host`.
fn start_engine(session: &Session, host: HostId, wake: stencil_thread::Wake) -> Option<Engine> {
	if hosts::on_this_machine(host) {
		#[cfg(native)]
		{
			let trash = if session.ephemeral() {
				stencil_files::ops::Trash::Sandbox(std::env::temp_dir().join("tern-explorer-trash"))
			} else {
				stencil_files::ops::Trash::System
			};
			let config =
				stencil_files::worker::Config { trash, ..stencil_files::worker::Config::default() };
			return stencil_files::worker::Worker::start(config, wake)
				.ok()
				.map(Engine::Local);
		}
		#[cfg(not(native))]
		{
			let _ = (session, wake);
			return None;
		}
	}
	let _ = wake;
	let daemon = session.files_client(host)?;
	Some(Engine::Remote(daemon.fs_session()))
}

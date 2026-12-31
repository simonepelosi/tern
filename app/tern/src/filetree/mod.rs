//! The Files pane's state (the view is [`crate::view::files`]).
//!
//! Covers which of its tabs shows ([`FilesTab`]); the roots shown recently,
//! each an arena tree with its visible rows, selection and filter; which root
//! the active tab shows (it follows the focused block's project unless the tab
//! pins one); the engines that list, watch and change files (in-process for
//! this machine, the host's daemon for a remote one); undo history; and
//! what survives restarts
//! ([`persist`]).
//!
//! Nothing here blocks: requests go to an engine
//! ([`stencil_files::worker::Worker`] or a daemon session), answers arrive
//! through [`poll`], which merges them and reports what the view must do
//! beyond redrawing ([`Effect`]).
//!
//! The engine's `git status` runs also serve the pane headers ([`covers`]),
//! and go to a git view's repository when one shows the root's ([`lend`]).

pub mod lend;
pub mod persist;

use std::{
	collections::{HashMap, HashSet},
	path::{Path, PathBuf},
	sync::Arc,
};

use serde::{Deserialize, Serialize};
use stencil_files::{
	listing::{Flags, Kind, Listing},
	model::{Flat, Load, NodeIx, Row, Splice, Tree, View},
	ops::{Op, Outcome, UndoRecord},
	proto::{Change, Event, Match, Opts, Prio, RelPath, Request, join, rel_of},
	search::GlobFilter,
	status::StatusMap,
};
use stencil_kit::Selection;
use web_time::Instant;

use crate::session::{
	Session,
	hosts::{HostId, LOCAL},
};

/// Roots kept in memory (a switch back is instant and in place).
const KEPT_ROOTS: usize = 8;
/// Most rows ⌥→ opens at once.
pub const DEEP_LIMIT: usize = 10_000;
/// Most filter results shown.
pub const MATCH_CAP: usize = 5_000;
/// Longest run of listings spliced into the rows one at a time. Each splice
/// passes over every row, so a longer run (a root switched back to, a ⌥→
/// cascade, a watcher storm) merges all its listings and rebuilds the rows
/// once ([`apply_run`]).
const SPLICED_RUN: usize = 4;

/// The toast (headline, detail) ⌥→ shows when it stops at [`DEEP_LIMIT`].
pub(crate) fn deep_stopped() -> (&'static str, String) {
	let keys = crate::view::keymap::chord_label("alt+right");
	("Opened 10,000 rows — stopped", format!("{keys} opens folders up to 10,000 rows at a time"))
}

/// The Files pane's tabs: the file tree, the repository's working-tree
/// changes and its refs (the last two only while the pane follows a git
/// checkout, `crate::view::git`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilesTab {
	/// The file tree.
	#[default]
	Files,
	/// Staging and the commit composer.
	Changes,
	/// Branches, remotes, tags, stashes, worktrees and submodules.
	Refs,
}

/// A root: a folder on a host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RootKey {
	/// The host.
	pub host: HostId,
	/// The folder (absolute on that host).
	pub path: PathBuf,
}

/// An engine: this machine's threads, or a remote daemon's session.
pub enum Backend {
	/// In-process.
	#[cfg(native)]
	Local(stencil_files::worker::Worker),
	/// A daemon's.
	Remote(crate::daemon::client::FsSession),
}

impl Backend {
	/// Sends a request.
	fn send(&self, request: Request) {
		match self {
			#[cfg(native)]
			Self::Local(worker) => worker.send(request),
			Self::Remote(session) => session.send(request),
		}
	}

	/// The next event.
	fn try_recv(&self) -> Option<Event> {
		match self {
			#[cfg(native)]
			Self::Local(worker) => worker.try_recv(),
			Self::Remote(session) => session.try_recv(),
		}
	}
}

/// Which paths contributed to the worker's latest match count.
enum MatchCount {
	/// All matches from a query without effective exclusions or an older engine.
	All(u32),
	/// Matches under the currently configured exclusions.
	Filtered(u32),
	/// Matches under a previous set of exclusions.
	Stale,
}

/// The filter's results as a tree of their own.
pub struct Filtered {
	/// What was typed.
	pub query:      String,
	/// The generation the engine answers for.
	pub generation: u32,
	/// The matches with their folders.
	pub tree:       Tree,
	/// Its rows.
	pub flat:       Flat,
	/// Selection among them.
	pub sel:        Selection<NodeIx>,
	count:          MatchCount,
	/// Match count shown in the pane.
	pub visible:    u32,
	/// Paths indexed so far.
	pub indexed:    u32,
	/// The index is complete.
	pub done:       bool,
	/// How long the last match took (ms).
	pub ms:         f32,
	/// Results arrived for this query.
	pub answered:   bool,
	/// The paths matched (for highlights), by node.
	pub matched:    HashSet<NodeIx>,
	/// Ranked worker matches, kept for immediate projection when settings
	/// change.
	items:          Vec<Match>,
	/// The scroll the tree had before filtering.
	pub scroll:     f32,
}

impl Filtered {
	/// Rebuilds the visible matches and places the cursor on the best one.
	fn rebuild(&mut self, main: &Tree) -> Option<usize> {
		let project = main.has_exclusions() && !matches!(self.count, MatchCount::Filtered(_));
		let mut paths: Vec<_> = self
			.items
			.iter()
			.filter(|m| !project || !main.excludes_path(&m.path))
			.map(|m| (m.path.as_slice(), m.dir))
			.collect();
		self.visible = match self.count {
			MatchCount::Filtered(total) => total,
			MatchCount::All(total) if !project => total,
			// Older engines truncate before local exclusions. Until a fresh
			// answer arrives, stale matches are also limited to retained rows.
			MatchCount::All(_) | MatchCount::Stale => paths.len() as u32,
		};
		let best = paths.first().map(|&(path, _)| path);
		paths.sort_unstable_by(|a, b| a.0.cmp(b.0));
		let (tree, nodes) = Tree::from_paths(paths, main.statuses());
		let best = best.and_then(|path| tree.resolve(path));
		self.tree = tree;
		self.matched = nodes.into_iter().collect();
		let view = View { hidden: true, ignored: true, compact: false, ..View::default() };
		self.flat.rebuild(&self.tree, view);
		let _ = self.flat.take_splices();
		let shown = self.flat.rows();
		self.sel.clear();
		let i = best
			.and_then(|node| self.flat.find(&self.tree, node))
			.or_else(|| shown.iter().position(|r| self.matched.contains(&r.tail)))?;
		self.sel.select_only(shown[i].tail);
		Some(i)
	}
}

/// One root's state.
pub struct Root {
	/// Which root.
	pub key:          RootKey,
	/// Everything listed.
	pub tree:         Tree,
	/// Its visible rows.
	pub flat:         Flat,
	/// Selection over the rows.
	pub sel:          Selection<NodeIx>,
	/// The engine confirmed it.
	pub opened:       bool,
	/// Its repository's root.
	pub repo:         Option<PathBuf>,
	/// Why it can't show.
	pub error:        Option<String>,
	/// Changes arrive live.
	pub live:         bool,
	/// The filter, while one is typed.
	pub filter:       Option<Filtered>,
	/// Folders to open again as they list (restored from the last session).
	pub restore:      HashSet<RelPath>,
	/// The row to scroll to once it lists, with its offset (restored).
	pub restore_top:  Option<(RelPath, f32)>,
	/// Paths to select once they list (restored).
	pub restore_sel:  Vec<RelPath>,
	/// Folders whose listing opens their folders too (⌥→), and how many
	/// rows that may still add.
	pub deep:         (HashSet<NodeIx>, usize),
	/// A path being revealed: its ancestors are listing.
	pub reveal:       Option<(RelPath, bool)>,
	/// The body's scroll offset (px), kept while another root shows.
	pub scroll:       f32,
	/// When listings were asked for, per folder.
	asked:            HashMap<NodeIx, Instant>,
	/// When the root was asked to open.
	opened_at:        Instant,
	/// Time to the first rows (ms).
	pub first_rows:   Option<f32>,
	/// The last listing's round trip (ms).
	pub last_list:    f32,
	/// Status runs and the last one's duration (ms).
	pub status:       (u32, f32),
	/// The repository at a glance (the header's git part).
	pub summary:      Option<crate::gitinfo::Summary>,
	/// When folders were collapsed, in document time (ms): auto-reveal leaves
	/// them alone for 2 s.
	pub collapsed_at: HashMap<NodeIx, f64>,
	/// Rows shown need a full refill (statuses changed).
	pub repaint:      u64,
	/// How the rows changed since the view last drew them, oldest first
	/// (it plays them: [`crate::view::files::rows::Motion`]); a rebuild
	/// clears them.
	pub moved:        Vec<Splice>,
	/// Its host's persistence key ([`host_identity`]): where its folders'
	/// manual orders are kept.
	pub identity:     String,
}

impl Root {
	/// A root not listed yet.
	fn new(key: RootKey) -> Self {
		Self {
			key,
			tree: Tree::new(),
			flat: Flat::default(),
			sel: Selection::default(),
			opened: false,
			repo: None,
			error: None,
			live: true,
			filter: None,
			restore: HashSet::new(),
			restore_top: None,
			restore_sel: Vec::new(),
			deep: (HashSet::new(), 0),
			reveal: None,
			scroll: 0.0,
			asked: HashMap::new(),
			opened_at: Instant::now(),
			first_rows: None,
			last_list: 0.0,
			status: (0, 0.0),
			summary: None,
			collapsed_at: HashMap::new(),
			repaint: 0,
			moved: Vec::new(),
			identity: String::new(),
		}
	}

	/// The rows shown now (the filter's while filtering) with their tree and
	/// selection.
	pub const fn shown(&self) -> (&Tree, &Flat, &Selection<NodeIx>) {
		match &self.filter {
			Some(f) if f.answered => (&f.tree, &f.flat, &f.sel),
			_ => (&self.tree, &self.flat, &self.sel),
		}
	}

	/// [`Self::shown`], mutably.
	pub const fn shown_mut(&mut self) -> (&mut Tree, &mut Flat, &mut Selection<NodeIx>) {
		match &mut self.filter {
			Some(f) if f.answered => (&mut f.tree, &mut f.flat, &mut f.sel),
			_ => (&mut self.tree, &mut self.flat, &mut self.sel),
		}
	}

	/// Rebuilds the rows from the tree at once (a bulk change: nothing
	/// animates; the selection is the caller's to fix).
	pub fn rebuild(&mut self, view: View) {
		self.flat.rebuild(&self.tree, view);
		let _ = self.flat.take_splices();
		self.moved.clear();
	}

	/// Whether the filter's results show.
	pub fn filtering(&self) -> bool {
		self.filter.as_ref().is_some_and(|f| f.answered)
	}

	/// Path `rel` on the root's host.
	pub fn abs(&self, rel: &[u8]) -> PathBuf {
		join(&self.key.path, rel)
	}

	/// Whether the root's first listing arrived.
	pub fn loaded(&self) -> bool {
		self.tree.load(self.tree.root()) == Load::Loaded
	}

	/// Whether the root can't show: it failed to open, or listing its folder
	/// failed (deleted, unmounted, no permission, not a folder). The view
	/// slides the pane away meanwhile ([`crate::view::files::shows`]).
	pub fn failed(&self) -> bool {
		self.error.is_some() || (!self.loaded() && self.tree.error(self.tree.root()).is_some())
	}

	/// Records row changes for the view to play.
	pub fn follow_splices(&mut self) {
		self.moved.extend(self.flat.take_splices());
		if let Some(f) = &mut self.filter {
			let _ = f.flat.take_splices();
		}
	}
}

/// What the view does after [`poll`] beyond redrawing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
	/// A toast.
	Toast {
		/// Headline.
		text:  String,
		/// Detail.
		sub:   String,
		/// An error.
		error: bool,
		/// Offers Undo.
		undo:  bool,
	},
	/// Scroll row `row` into view (centered when far).
	Scroll(usize),
	/// Scroll to the root's restored offset ([`Root::scroll`]).
	Restored,
	/// Files moved: open blocks follow.
	Moved(HostId, PathBuf, PathBuf),
	/// Files went away: open blocks learn.
	Removed(HostId, PathBuf),
	/// Open this new file in a preview block.
	Preview(HostId, PathBuf),
	/// Start renaming the row showing this path.
	Rename(PathBuf),
}

/// Why an operation was asked for.
#[derive(Clone, Debug)]
struct Pending {
	/// Its root.
	host:   HostId,
	/// Do, undo or redo.
	kind:   Step,
	/// What the toast says ("Moved 3 items to Trash").
	label:  String,
	/// Open a single new file as a preview once made.
	open:   bool,
	/// A single suffixed paste opens rename.
	rename: bool,
	/// A permanent delete: what it did is gone, so nothing to select.
	delete: bool,
}

/// What an operation was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
	/// A new operation (joins the undo history).
	Do,
	/// Undoing one (joins redo).
	Undo,
	/// Redoing one (joins undo).
	Redo,
}

/// An undoable step.
#[derive(Clone, Debug)]
pub struct Undoable {
	/// Its host.
	pub host:   HostId,
	/// How to revert it.
	pub record: UndoRecord,
	/// What it did ("Rename files.rs").
	pub label:  String,
}

/// Every root's state, the engines and the history.
#[derive(Default)]
pub struct Files {
	/// Roots, most recent first; the first is the one shown.
	pub roots:          Vec<Root>,
	/// One engine per host in use.
	backends:           Vec<(HostId, Backend)>,
	/// The last Opened root in each engine's ordered event stream. Root-relative
	/// results queued before a switch must not be applied to the new tree.
	stream_roots:       HashMap<HostId, PathBuf>,
	/// Tabs pinned to a root (tab id → root).
	pub pins:           HashMap<u64, RootKey>,
	/// Resolved projects: a block's directory → its workspace root.
	projects:           HashMap<(HostId, PathBuf), PathBuf>,
	/// The directory the root follows (host, dir), resolved or not.
	pub following:      Option<(HostId, PathBuf)>,
	/// A resolution in flight per host.
	resolving:          HashMap<HostId, PathBuf>,
	/// Undo history.
	pub undo:           Vec<Undoable>,
	/// Redo history.
	pub redo:           Vec<Undoable>,
	/// Operations in flight.
	pending:            HashMap<u32, Pending>,
	/// Operation ids.
	next_op:            u32,
	/// Filter generations.
	next_filter:        u32,
	/// The last Files exclusion setting and its compiled patterns.
	exclude:            Vec<String>,
	exclusions:         Option<Arc<GlobFilter>>,
	/// Paths cut to the pasteboard (dimmed until pasted).
	pub cut:            Option<(HostId, Vec<PathBuf>)>,
	/// Bumps on every change the view shows.
	pub generation:     u64,
	/// The pane shows (told to the engines).
	shown:              bool,
	/// Saved expansion per root.
	pub store:          persist::Store,
	/// Headless: trash into a sandbox, no `files.json`.
	pub headless:       bool,
	/// Events applied and folders re-listed (for `state`).
	pub counts:         (u64, u64),
	/// Changes arrive live on the shown root.
	pub live:           bool,
	/// A row to scroll into view at the next sync.
	pub pending_scroll: Option<usize>,
	/// Answers wait in the engines (automation: shoot loading states).
	pub hold:           bool,
	/// Polling instead of watching (automation: the "Not live" state).
	pub polling:        bool,
	/// Paths below the shown root changed on disk, with whether they are
	/// there now (automation: what the tree waits to show).
	pub expect:         Vec<(Vec<u8>, bool)>,
	/// The tab chosen (kept in `files.json`; read when the pane first
	/// shows, [`restore_tab`]).
	pub tab:            FilesTab,
	/// Whose status runs serve the shown root ([`lend`]).
	lend:               lend::Lend,
}

impl Files {
	/// Nothing shown yet (no thread, no file read until the pane first
	/// shows); `headless` sessions keep no `files.json` and trash into a
	/// sandbox.
	pub fn new(headless: bool) -> Self {
		let dir = if headless {
			None
		} else {
			crate::settings::config_dir()
		};
		Self { headless, live: true, store: persist::Store::new(dir), ..Self::default() }
	}

	/// The shown root.
	pub fn root(&self) -> Option<&Root> {
		self.roots.first()
	}

	/// The folder being resolved into a root, before any root shows (its
	/// project lookup is on its way): the view shows it loading, not empty.
	pub fn resolving_dir(&self) -> Option<&Path> {
		if self.root().is_some() {
			return None;
		}
		let (host, dir) = self.following.as_ref()?;
		self.resolving.contains_key(host).then_some(dir.as_path())
	}

	/// The shown root, mutably.
	pub fn root_mut(&mut self) -> Option<&mut Root> {
		self.roots.first_mut()
	}

	/// Whether any operation, listing or filter is still on its way.
	pub fn busy(&self) -> bool {
		!self.pending.is_empty()
			|| !self.resolving.is_empty()
			|| self.root().is_some_and(|r| {
				!r.opened
					|| (r.repo.is_some() && r.status.0 == 0)
					|| !r.asked.is_empty()
					|| r.reveal.is_some()
					|| r
						.filter
						.as_ref()
						.is_some_and(|f| !f.done && !f.query.is_empty())
			})
	}

	/// Sends `request` to host `host`'s engine.
	fn send(&self, host: HostId, request: Request) {
		if let Some((_, b)) = self.backends.iter().find(|(h, _)| *h == host) {
			b.send(request);
		}
	}

	/// Sends the current root's filter, superseding any queued answers.
	fn request_filter(&mut self) {
		let Some(root) = self.roots.first_mut() else {
			return;
		};
		let host = root.key.host;
		self.next_filter = self.next_filter.wrapping_add(1);
		let generation = self.next_filter;
		let query = root.filter.as_mut().map_or_else(String::new, |filter| {
			filter.generation = generation;
			filter.done = false;
			filter.query.clone()
		});
		self.send(host, Request::Filter { generation, query, exclude: self.exclude.clone() });
	}

	/// Asks for folder `node`'s listing.
	pub fn list(&mut self, node: NodeIx, prio: Prio) {
		let Some(root) = self.roots.first_mut() else {
			return;
		};
		if root.tree.load(node) == Load::Loading && root.asked.contains_key(&node) {
			return;
		}
		root.tree.set_loading(node);
		root.asked.insert(node, Instant::now());
		let dir = root.tree.rel(node);
		let host = root.key.host;
		self.send(host, Request::List { dir, prio });
		self.generation += 1;
	}

	/// The listing options the engines use.
	const fn opts(session: &Session) -> Opts {
		let settings = &session.settings.file_tree;
		Opts {
			hidden:         settings.hidden,
			search_ignored: settings.search_ignored,
			metadata:       session.window_chrome().files.sort.by().needs_meta(),
		}
	}
}

/// How `session`'s window shows the rows: the settings, sorted as its own
/// layout says.
pub const fn view_of(session: &Session) -> View {
	let settings = &session.settings.file_tree;
	let layout = &session.window_chrome().files;
	View {
		hidden:     settings.hidden,
		ignored:    settings.ignored,
		compact:    settings.compact,
		by:         layout.sort.by(),
		descending: layout.descending,
	}
}

/// Tern's own background-written folders (logs, state, cache).
///
/// For [`stencil_files::worker::Config::quiet`]: a Files pane on a git
/// checkout holding them (a dotfiles repo at home) runs no `git status` per
/// log line or autosave.
#[cfg(native)]
pub fn quiet_dirs() -> Vec<PathBuf> {
	let mut dirs: Vec<PathBuf> = [
		stencil_trace::log_dir().map(Path::to_path_buf),
		crate::daemon::state_dir(),
		stencil_os::user::Env::current().cache_dir("Tern"),
	]
	.into_iter()
	.flatten()
	.collect();
	dirs.sort();
	dirs.dedup();
	dirs
}

/// Moves host `host`'s engine to its new connection `client`
/// ([`crate::view::reconnect`]).
///
/// The old connection, gone, never answers. The engine's last open and an
/// unanswered resolution go out again on it
/// ([`crate::daemon::client::FsSession::reattach`]).
pub fn reattach(session: &mut Session, host: HostId, client: &crate::daemon::client::Client) {
	for (id, backend) in &mut session.files.backends {
		if *id == host
			&& let Backend::Remote(tree) = backend
			&& tree.reattach(client)
		{
			tracing::debug!(host, "files engine moved to the host's new connection");
		}
	}
}

/// Starts host `host`'s engine when it has none.
fn ensure_backend(session: &mut Session, host: HostId) -> bool {
	if session.files.backends.iter().any(|(h, _)| *h == host) {
		return true;
	}
	let backend = if host == LOCAL && crate::session::hosts::on_this_machine(host) {
		#[cfg(native)]
		{
			if !session.wake_ready() {
				return false;
			}
			let wake = session.waker_for(crate::view::services::Capability::FileTree);
			let trash = if session.files.headless {
				let sandbox = session.files.store.sandbox();
				stencil_files::ops::Trash::Sandbox(sandbox)
			} else {
				stencil_files::ops::Trash::System
			};
			let config =
				stencil_files::worker::Config { trash, quiet: quiet_dirs(), ..Default::default() };
			match stencil_files::worker::Worker::start(config, wake) {
				Ok(worker) => Backend::Local(worker),
				Err(error) => {
					tracing::warn!(host, error = %error, "cannot start filetree worker");
					return false;
				},
			}
		}
		#[cfg(wasm)]
		return false;
	} else {
		let Some(client) = session.files_client(host) else {
			return false;
		};
		Backend::Remote(client.fs_session())
	};
	let shown = session.files.backend_shown(host);
	backend.send(Request::Shown(shown));
	if session.files.polling {
		backend.send(Request::Watch(false));
	}
	session.files.backends.push((host, backend));
	true
}

/// Tells the engines whether the pane shows (hidden, watchers stop after a
/// grace period).
pub fn set_shown(session: &mut Session, shown: bool) {
	let files = &mut session.files;
	if files.shown == shown {
		return;
	}
	files.shown = shown;
	files.send_visibility();
	lend::sync(session);
}

/// The shown root's checkout as its engine last read it, for pane headers.
///
/// A [`crate::gitinfo::Cover`] on this machine while the pane shows (its
/// engine runs status on every change), once a read landed.
#[cfg(native)]
pub fn covers(files: &Files) -> Vec<crate::gitinfo::Cover> {
	let Some(root) = files.root().filter(|r| {
		r.opened
			&& files.backend_shown(r.key.host)
			&& files
				.backends
				.iter()
				.any(|(host, backend)| *host == r.key.host && matches!(backend, Backend::Local(_)))
	}) else {
		return Vec::new();
	};
	let (Some(repo), Some(summary)) = (&root.repo, &root.summary) else {
		return Vec::new();
	};
	vec![crate::gitinfo::Cover {
		root:    repo.clone(),
		summary: summary.clone(),
		reads:   u64::from(root.status.0),
		live:    false,
	}]
}

/// Watches for changes (`true`) or polls shown folders instead.
pub fn set_watching(session: &mut Session, on: bool) {
	let files = &mut session.files;
	files.polling = !on;
	for (_, b) in &files.backends {
		b.send(Request::Watch(on));
	}
}

/// The folder the active tab's root should be: its pin, else the focused
/// block's directory. The flag skips project lookup for an exact root.
pub fn wanted(session: &Session) -> Option<(HostId, PathBuf, bool)> {
	let tab = session.tab()?;
	if let Some(pin) = session.files.pins.get(&tab.id) {
		return Some((pin.host, crate::pathlink::tree_dir(pin.host, &pin.path), true));
	}
	let pane = session.pane(tab.focus)?;
	let host = crate::session::hosts::host_of(pane.id);
	if let Some(file) = pane.file() {
		// A note has no folder: keep the last root.
		return (!file.file.is_note()).then(|| {
			let host = file.file.host;
			let dir = crate::pathlink::tree_dir(host, file.file.dir());
			// Keep the expanded tree when a file inside it takes focus.
			if let Some(root) = session.files.root()
				&& root.key.host == host
				&& !root.failed()
				&& crate::pathlink::below(&dir, &root.key.path).is_some()
			{
				return (host, root.key.path.clone(), true);
			}
			(host, dir, false)
		});
	}
	if pane.dir.host.is_some() {
		// The shell reports a directory on another machine (ssh): keep
		// the last root.
		return None;
	}
	// A Windows host's directory is absolute on any machine, though not to
	// this one's `Path` (`C:\x` has no root on a Mac); `/C:/x`, as OSC 7's
	// `file:` URL writes it, is `C:/x` to that host.
	if let Some(windows) = pane
		.dir
		.path
		.to_str()
		.and_then(crate::pathlink::windows_absolute)
	{
		return Some((host, PathBuf::from(windows), false));
	}
	if !pane.dir.path.has_root() {
		// `~` until the shell reports where it is (a browser tab, a remote
		// host: the home is the daemon's to resolve). `has_root`, not
		// `is_absolute`: wasm32 paths have no absolute form.
		return None;
	}
	Some((host, crate::pathlink::tree_dir(host, &pane.dir.path), false))
}

/// Follows the active tab: resolves the focused block's project (cached,
/// off the UI thread) or its pin, and shows that root.
pub fn follow(session: &mut Session) {
	let Some((host, dir, exact)) = wanted(session) else {
		return;
	};
	if exact {
		show_root(session, RootKey { host, path: dir });
		return;
	}
	if let Some(root) = session.files.projects.get(&(host, dir.clone())).cloned() {
		session.files.following = Some((host, dir));
		show_root(session, RootKey { host, path: root });
		return;
	}
	if session.files.following.as_ref() == Some(&(host, dir.clone()))
		&& session.files.resolving.contains_key(&host)
	{
		return;
	}
	session.files.following = Some((host, dir.clone()));
	if session.files.resolving.contains_key(&host) {
		// One resolution per host at a time: the latest wanted goes next.
		return;
	}
	if ensure_backend(session, host) {
		session.files.resolving.insert(host, dir.clone());
		session.files.send(host, Request::Resolve { dir });
	}
}

/// Shows root `key` (reusing its kept state).
pub fn show_root(session: &mut Session, key: RootKey) {
	sync_exclusions(session);
	if session.files.roots.first().is_some_and(|r| r.key == key) {
		return;
	}
	if !ensure_backend(session, key.host) {
		return;
	}
	let identity = host_identity(session, key.host);
	let old_identity = session
		.files
		.root()
		.map(|r| host_identity(session, r.key.host));
	let files = &mut session.files;
	if let Some(old) = old_identity {
		remember(files, &old, 0);
	}
	let at = files.roots.iter().position(|r| r.key == key);
	let mut root = if let Some(i) = at {
		files.roots.remove(i)
	} else {
		let mut root = Root::new(key.clone());
		if let Some(exclusions) = &files.exclusions {
			root.tree.set_exclusions(Some(Arc::clone(exclusions)));
		}
		if let Some(saved) = files.store.get(&identity, &key.path) {
			root.restore = saved.open.iter().map(|p| p.as_bytes().to_vec()).collect();
			root.restore_top = saved
				.top
				.as_ref()
				.map(|(p, off)| (p.as_bytes().to_vec(), *off));
			root.restore_sel = saved.sel.iter().map(|p| p.as_bytes().to_vec()).collect();
		}
		root
	};
	root.opened = false;
	root.opened_at = Instant::now();
	root.asked.clear();
	root.identity = identity;
	let opts = Files::opts(session);
	let files = &mut session.files;
	files.roots.insert(0, root);
	files.roots.truncate(KEPT_ROOTS);
	files.send(key.host, Request::Open { root: key.path, opts });
	if files
		.root()
		.and_then(|r| r.filter.as_ref())
		.is_some_and(|f| !f.done)
	{
		files.request_filter();
	}
	files.send_visibility();
	files.generation += 1;
}

/// The persistence key of host `host`: `local`, or who acts there.
pub(crate) fn host_identity(session: &Session, host: HostId) -> String {
	if host == LOCAL {
		return String::from("local");
	}
	session.host(host).map_or_default(|h| {
		h.link
			.identity
			.as_ref()
			.map_or_else(|| h.address().to_owned(), ToString::to_string)
	})
}

/// Records root `i`'s expansion, scroll anchor and selection in the store.
fn remember(files: &mut Files, identity: &str, i: usize) {
	let Some(root) = files.roots.get(i) else {
		return;
	};
	if !root.loaded() {
		return;
	}
	let tree = &root.tree;
	let mut open = Vec::new();
	let mut stack = vec![tree.root()];
	while let Some(at) = stack.pop() {
		for &kid in tree.kids(at) {
			if tree.kind(kid).is_dir() && tree.is_open(kid) && tree.load(kid) == Load::Loaded {
				open.push(String::from_utf8_lossy_owned(tree.rel(kid)));
				stack.push(kid);
			}
		}
		if open.len() >= persist::MAX_OPEN {
			break;
		}
	}
	let top_row = (root.scroll / stencil_kit::TREE_ROW) as usize;
	let top = root.flat.get(top_row).map(|r| {
		(
			String::from_utf8_lossy_owned(tree.rel(r.node)),
			root.scroll - top_row as f32 * stencil_kit::TREE_ROW,
		)
	});
	let sel = root
		.flat
		.rows()
		.iter()
		.filter(|r| root.sel.contains(&r.tail))
		.take(64)
		.map(|r| String::from_utf8_lossy_owned(tree.rel(r.tail)))
		.collect();
	let path = root.key.path.clone();
	files
		.store
		.put(identity, &path, persist::Saved { open, top, sel });
}

/// Saves the shown root's state (debounced to disk by the store).
pub fn save_state(session: &mut Session) {
	let Some(host) = session.files.root().map(|r| r.key.host) else {
		return;
	};
	let identity = host_identity(session, host);
	remember(&mut session.files, &identity, 0);
}

/// Picks the tab the pane last showed (the pane's first show).
pub fn restore_tab(session: &mut Session) {
	session.files.tab = session.files.store.tab();
}

/// Shows `tab` and keeps the choice.
pub fn set_tab(session: &mut Session, tab: FilesTab) {
	session.files.tab = tab;
	session.files.store.set_tab(tab);
	let mut chrome = session.window_chrome().clone();
	chrome.files_tab = Some(tab);
	session.set_window_chrome(chrome);
}

/// Pins (or unpins with `None`) the active tab's root. Without a tab there is
/// nothing to pin to: the root only shows.
pub fn pin(session: &mut Session, key: Option<RootKey>) {
	let Some(tab) = session.tab().map(|t| t.id) else {
		if let Some(key) = key {
			show_root(session, key);
			session.files.generation += 1;
		}
		return;
	};
	if let Some(key) = key {
		session.files.pins.insert(tab, key.clone());
		show_root(session, key);
	} else {
		session.files.pins.remove(&tab);
		session.files.following = None;
		follow(session);
	}
	session.files.generation += 1;
}

/// Drains the engines, merges what they sent and says what the view must
/// do; `None` when nothing changed.
pub fn poll(session: &mut Session) -> Option<Vec<Effect>> {
	if session.files.hold {
		return None;
	}
	let mut effects = Vec::new();
	let mut changed = false;
	let hosts: Vec<HostId> = session.files.backends.iter().map(|(h, _)| *h).collect();
	let view = view_of(session);
	for host in hosts {
		let backend = session
			.files
			.backends
			.iter()
			.find(|(h, _)| *h == host)
			.map(|(_, b)| b);
		// Opened delimits each root's results, including a warm replay.
		let events: Vec<Event> =
			backend.map_or_default(|b| std::iter::from_fn(|| b.try_recv()).collect());
		changed |= !events.is_empty();
		if !events.is_empty() {
			tracing::debug!(host, count = events.len(), "filetree event batch received");
		}
		session.files.counts.0 += events.len() as u64;
		// Listings gather into runs; anything else applies alone, in order.
		let mut run = Vec::new();
		for event in events {
			if matches!(event, Event::Listed { .. } | Event::Delta { .. } | Event::Failed { .. }) {
				run.push(event);
				continue;
			}
			apply_run(session, host, &mut run, view, &mut effects);
			apply(session, host, event, view, Rows::Now, &mut effects);
		}
		apply_run(session, host, &mut run, view, &mut effects);
	}
	// An engine's ask wakes the pane with no event.
	lend::sync(session);
	session.files.persist_tick();
	// A status read goes to the pane headers in its checkout now
	// ([`covers`]).
	#[cfg(native)]
	if changed {
		session.watch_git();
	}
	if changed {
		session.files.generation += 1;
		Some(effects)
	} else {
		None
	}
}

impl Files {
	/// Only the current root's host is visible; other hosts keep their
	/// watcher briefly but must not poll or run git status in the background.
	fn send_visibility(&self) {
		for (host, backend) in &self.backends {
			backend.send(Request::Shown(self.backend_shown(*host)));
		}
	}

	fn backend_shown(&self, host: HostId) -> bool {
		self.shown && self.root().is_some_and(|r| r.key.host == host)
	}

	/// Whether root-relative events from this engine belong to the visible tree.
	fn accepts_stream(&self, host: HostId) -> bool {
		self.root().is_some_and(|root| {
			root.key.host == host && self.stream_roots.get(&host) == Some(&root.key.path)
		})
	}

	/// Writes the store when it is due.
	fn persist_tick(&mut self) {
		if !self.headless {
			self.store.flush_due(false);
		}
	}
}

/// When a merged listing reaches the rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rows {
	/// At once, as splices (a short run).
	Now,
	/// Once the run is merged: [`apply_run`] rebuilds them.
	Later,
}

/// Applies a run of listing events (drained): one by one when short,
/// else merged into the tree first and the rows rebuilt once, with the
/// selection carried over by node ([`Held`]) and restores and reveals
/// finished on the new rows.
fn apply_run(
	session: &mut Session,
	host: HostId,
	run: &mut Vec<Event>,
	view: View,
	effects: &mut Vec<Effect>,
) {
	let _span = tracing::trace_span!("filetree_listing_batch", host, count = run.len()).entered();
	if !session.files.accepts_stream(host) {
		run.clear();
		return;
	}
	if run.len() <= SPLICED_RUN {
		for event in run.drain(..) {
			apply(session, host, event, view, Rows::Now, effects);
		}
		return;
	}
	let Some(held) = session
		.files
		.roots
		.first()
		.filter(|r| r.key.host == host)
		.map(Held::of)
	else {
		run.clear();
		return;
	};
	for event in run.drain(..) {
		apply(session, host, event, view, Rows::Later, effects);
	}
	let Some(root) = session.files.roots.first_mut() else {
		return;
	};
	root.rebuild(view);
	held.restore(root);
	restore_view(root, effects);
	finish_reveal(root, view, effects);
}

/// A root's selection by node while its rows are rebuilt: each node with
/// a fingerprint of its folder and name, so a slot a merge freed and
/// reused for another entry is not taken for it.
struct Held {
	/// Selected rows' nodes, ascending by row.
	rows:   Vec<(NodeIx, u64)>,
	/// The cursor row's node.
	cursor: Option<(NodeIx, u64)>,
	/// The anchor row's node.
	anchor: Option<(NodeIx, u64)>,
}

impl Held {
	/// Holds `root`'s selection (its rows must match its tree).
	fn of(root: &Root) -> Self {
		let tree = &root.tree;
		let at = |n: &NodeIx| (*n, fingerprint(tree, *n));
		Self {
			rows:   root.sel.iter().map(at).collect(),
			cursor: root.sel.cursor().map(at),
			anchor: root.sel.anchor().map(at),
		}
	}

	/// Selects the held nodes' rows in `root`'s rebuilt rows (a row holds a
	/// node anywhere along its compact chain); nodes gone drop out.
	fn restore(self, root: &mut Root) {
		let tree = &root.tree;
		let alive = |&(n, print): &(NodeIx, u64)| tree.is_live(n) && fingerprint(tree, n) == print;
		let mut want: HashMap<NodeIx, usize> = HashMap::new();
		for held in self
			.rows
			.iter()
			.chain(&self.cursor)
			.chain(&self.anchor)
			.filter(|h| alive(h))
		{
			want.insert(held.0, usize::MAX);
		}
		if !want.is_empty() {
			for (i, row) in root.flat.rows().iter().enumerate() {
				let mut at = row.tail;
				for _ in 0..=row.span {
					if let Some(slot) = want.get_mut(&at) {
						*slot = i;
					}
					at = tree.parent(at);
				}
			}
		}
		let row_of = |h: &(NodeIx, u64)| want.get(&h.0).copied().filter(|&i| i != usize::MAX);
		let key_of = |h: &(NodeIx, u64)| {
			if !alive(h) {
				return None;
			}
			Some(
				row_of(h)
					.and_then(|i| root.flat.get(i))
					.map_or(h.0, |r| r.tail),
			)
		};
		let rows: Vec<NodeIx> = self.rows.iter().filter_map(key_of).collect();
		let cursor = self.cursor.as_ref().and_then(key_of);
		let anchor = self.anchor.as_ref().and_then(key_of);
		root.sel.reset(rows, cursor, anchor);
	}
}

/// A node's folder and name, hashed.
fn fingerprint(tree: &Tree, ix: NodeIx) -> u64 {
	use std::hash::{Hash, Hasher};
	let mut h = stencil_hash::hasher();
	tree.parent(ix).hash(&mut h);
	tree.name(ix).hash(&mut h);
	h.finish()
}

/// Applies one event from host `host`'s engine; a listing reaches the rows
/// per `rows`.
fn apply(
	session: &mut Session,
	host: HostId,
	event: Event,
	view: View,
	rows: Rows,
	effects: &mut Vec<Effect>,
) {
	if let Event::Resolved { dir, root } = event {
		session.files.resolving.remove(&host);
		session.files.projects.insert((host, dir), root);
		// The latest wanted directory may differ: follow again.
		follow(session);
		return;
	}
	if let Event::OpDone { id, outcome } = event {
		op_done(session, id, outcome, effects);
		return;
	}
	if let Event::Opened { root, .. } = &event {
		session.files.stream_roots.insert(host, root.clone());
	}
	if !session.files.accepts_stream(host) {
		return;
	}
	let files = &mut session.files;
	let Some(root) = files.roots.first_mut().filter(|r| r.key.host == host) else {
		return;
	};
	match event {
		Event::Opened { root: path, repo, error } => {
			if path != root.key.path {
				return;
			}
			root.opened = true;
			root.repo = repo;
			if let Some(error) = &error {
				tracing::warn!(host, path = %path.display(), error = %error, "cannot open filetree root");
			}
			root.error = error;
			root.tree.set_statuses(StatusMap::default());
			if root.error.is_some() {
				return;
			}
			// Re-list everything listed before (a switch back, a reconnect):
			// merges keep every node, so nothing jumps.
			let mut dirs = vec![root.tree.root()];
			let mut i = 0;
			while i < dirs.len() {
				let at = dirs[i];
				i += 1;
				for &kid in root.tree.kids(at) {
					if root.tree.kind(kid).is_dir() && root.tree.load(kid) == Load::Loaded {
						dirs.push(kid);
					}
				}
			}
			let top = root.tree.root();
			let asks: Vec<(NodeIx, Prio)> = dirs
				.into_iter()
				.map(|dir| {
					(
						dir,
						if dir == top || root.tree.is_open(dir) {
							Prio::Visible
						} else {
							Prio::Prefetch
						},
					)
				})
				.collect();
			for (dir, prio) in asks {
				files.list(dir, prio);
			}
		},
		Event::Listed { dir, listing } => {
			listed(files, &dir, &listing, view, rows, effects);
		},
		Event::Delta { dir, added, removed } => {
			let Some(node) = root
				.tree
				.resolve(&dir)
				.filter(|&n| root.tree.load(n) == Load::Loaded)
			else {
				return;
			};
			let current = kids_listing(&root.tree, node);
			let full = current.patched(&added, &removed);
			files.counts.1 += 1;
			listed(files, &dir, &full, view, rows, effects);
		},
		Event::Failed { dir, error } => {
			tracing::warn!(host, path = %root.abs(&dir).display(), error = %error,
				"cannot list filetree folder");
			let Some(node) = root.tree.resolve(&dir) else {
				return;
			};
			root.asked.remove(&node);
			root.tree.fail(node, error);
			if rows == Rows::Now {
				root.flat.refresh(&root.tree, view, node);
				root.follow_splices();
			}
			if root
				.reveal
				.as_ref()
				.is_some_and(|(p, _)| p.starts_with(&dir))
			{
				root.reveal = None;
			}
		},
		Event::Status { delta, summary, ms } => {
			root.status = (root.status.0 + 1, ms);
			// Without a repository of its own a root has no summary: the
			// status only marks nested checkouts' rows.
			root.summary = root.repo.is_some().then_some(summary);
			if !delta.is_empty() {
				root.tree.apply_status(&delta);
				root.repaint += 1;
			}
		},
		Event::Matches { generation, items, total, indexed, done, ms, exclusions_applied } => {
			let Some(filter) = root.filter.as_mut().filter(|f| f.generation == generation) else {
				return;
			};
			filter.count = if exclusions_applied && root.tree.has_exclusions() {
				MatchCount::Filtered(total)
			} else {
				MatchCount::All(total)
			};
			matches(filter, &root.tree, items, total, indexed, done, ms, effects);
		},
		Event::Live(on) => {
			root.live = on;
			files.live = on;
		},
		Event::Resolved { .. } | Event::OpDone { .. } => {},
	}
}

/// A folder's listing arrived (first, full or patched): merge it, keep
/// rows and selection in step (with [`Rows::Now`]; [`apply_run`] does it
/// after a run), and carry on restores, reveals and ⌥→.
fn listed(
	files: &mut Files,
	dir: &[u8],
	listing: &Listing,
	view: View,
	rows: Rows,
	effects: &mut Vec<Effect>,
) {
	let Some(root) = files.roots.first_mut() else {
		return;
	};
	let Some(node) = root.tree.resolve(dir) else {
		return;
	};
	if !root.tree.kind(node).is_dir() {
		return;
	}
	if let Some(at) = root.asked.remove(&node) {
		root.last_list = at.elapsed().as_secs_f32() * 1000.0;
	}
	let first = !root.loaded();
	let held = (rows == Rows::Now).then(|| Held::of(root));
	root.tree.merge(node, listing);
	let order = files.store.order(&root.identity, &root.abs(dir));
	root
		.tree
		.set_ranks(node, order.iter().map(String::as_bytes));
	if first && node == root.tree.root() {
		root.first_rows = Some(root.opened_at.elapsed().as_secs_f32() * 1000.0);
	}
	if rows == Rows::Now {
		if first && node == root.tree.root() {
			root.flat.rebuild(&root.tree, view);
		} else {
			root.flat.refresh(&root.tree, view, node);
		}
		root.follow_splices();
		if let Some(held) = held {
			held.restore(root);
		}
	}
	let mut asks: Vec<(NodeIx, Prio)> = Vec::new();
	// ⌥→ spends its row budget on what each folder it opened lists, and
	// stops opening folders once that runs out.
	let deep = root.deep.0.remove(&node);
	if deep {
		let before = root.deep.1;
		root.deep.1 = before.saturating_sub(root.tree.kids(node).len());
		if before > 0 && root.deep.1 == 0 {
			let (text, sub) = deep_stopped();
			effects.push(Effect::Toast { text: text.to_owned(), sub, error: false, undo: false });
		}
	}
	for j in 0..root.tree.kids(node).len() {
		let kid = root.tree.kids(node)[j];
		if !root.tree.kind(kid).is_dir() || !view.shows(&root.tree, kid) {
			continue;
		}
		let rel = root.tree.rel(kid);
		let restoring = root.restore.remove(&rel);
		let revealing = root
			.reveal
			.as_ref()
			.is_some_and(|(p, _)| p.len() > rel.len() && p.starts_with(&rel) && p[rel.len()] == b'/');
		let deeper = deep && !root.tree.flags(kid).has(Flags::IGNORED) && root.deep.1 > 0;
		if restoring || revealing || deeper {
			root.tree.set_open(kid, true);
			if deeper {
				root.deep.0.insert(kid);
				root.deep.1 = root.deep.1.saturating_sub(root.tree.kids(kid).len());
			}
			if root.tree.load(kid) == Load::Loaded {
				if rows == Rows::Now
					&& let Some(i) = root.flat.find(&root.tree, kid)
				{
					root.flat.expand(&root.tree, view, i);
				}
			} else {
				asks.push((
					kid,
					if revealing {
						Prio::Reveal
					} else if restoring {
						Prio::Restore
					} else {
						Prio::Visible
					},
				));
			}
		}
	}
	// Compact folders: an open folder holding one folder lists it too, so
	// the chain shows as one row.
	if view.compact && root.tree.is_open(node) {
		let mut shown = root
			.tree
			.kids(node)
			.iter()
			.filter(|&&k| view.shows(&root.tree, k));
		if let (Some(&only), None) = (shown.next(), shown.next())
			&& root.tree.kind(only) == Kind::Dir
			&& root.tree.load(only) == Load::Unloaded
		{
			root.tree.set_open(only, true);
			asks.push((only, Prio::Visible));
		}
	}
	if rows == Rows::Now {
		root.follow_splices();
		restore_view(root, effects);
		finish_reveal(root, view, effects);
	}
	for (kid, prio) in asks {
		files.list(kid, prio);
	}
}

/// Applies a restored scroll anchor and selection once their rows exist.
fn restore_view(root: &mut Root, effects: &mut Vec<Effect>) {
	if let Some((path, off)) = root.restore_top.clone()
		&& let Some(node) = root.tree.resolve(&path)
		&& let Some(i) = root.flat.find(&root.tree, node)
	{
		root.restore_top = None;
		root.scroll = i as f32 * stencil_kit::TREE_ROW + off;
		effects.push(Effect::Restored);
	}
	root.restore_sel.retain(|p| !root.tree.excludes_path(p));
	if !root.restore_sel.is_empty() {
		let found: Vec<usize> = root
			.restore_sel
			.iter()
			.filter_map(|p| root.tree.resolve(p))
			.filter_map(|n| root.flat.find(&root.tree, n))
			.collect();
		if !found.is_empty() && found.len() == root.restore_sel.len() {
			root.restore_sel.clear();
			root.sel.clear();
			for (k, i) in found.into_iter().enumerate() {
				let key = root.flat.get(i).unwrap().tail;
				if k == 0 {
					root.sel.select_only(key);
				} else if !root.sel.contains(&key) {
					root.sel.toggle(key);
				}
			}
		}
	}
}

/// Finishes a reveal whose ancestors are listed: selects the row and
/// scrolls it into view.
fn finish_reveal(root: &mut Root, view: View, effects: &mut Vec<Effect>) {
	let Some((path, _)) = root.reveal.clone() else {
		return;
	};
	let (node, exact) = root.tree.nearest(&path);
	if !exact {
		// Ask for the next ancestor when it isn't listing yet.
		return;
	}
	root.reveal = None;
	let _ = view;
	if let Some(i) = root.flat.find(&root.tree, node) {
		// A restored multi-selection holding the row stays.
		let key = root.flat.get(i).unwrap().tail;
		if !root.sel.contains(&key) {
			root.sel.select_only(key);
		}
		effects.push(Effect::Scroll(i));
	}
}

/// Builds `node`'s current children as a listing (to patch deltas onto).
fn kids_listing(tree: &Tree, node: NodeIx) -> Listing {
	let mut out = Listing::with_capacity(tree.kids(node).len());
	for &kid in tree.kids(node) {
		out.push(tree.name(kid), tree.kind(kid), tree.flags(kid));
	}
	out
}

/// Filter results arrived: rebuild the results tree, cursor on the best.
#[expect(clippy::too_many_arguments, reason = "one event's fields")]
fn matches(
	filter: &mut Filtered,
	main: &Tree,
	mut items: Vec<Match>,
	total: u32,
	indexed: u32,
	done: bool,
	ms: f32,
	effects: &mut Vec<Effect>,
) {
	let _span = tracing::trace_span!("filetree_matches", count = items.len(), total).entered();
	filter.indexed = indexed;
	filter.done = done;
	filter.ms = ms;
	filter.answered = true;
	items.truncate(MATCH_CAP);
	filter.items = items;
	if let Some(i) = filter.rebuild(main) {
		effects.push(Effect::Scroll(i));
	}
}

/// Types `query` into the filter (empty clears it).
pub fn set_filter(session: &mut Session, query: &str) {
	let files = &mut session.files;
	let Some(root) = files.roots.first_mut() else {
		return;
	};
	if query.is_empty() {
		root.filter = None;
	} else {
		// Keep showing the last results until the new ones arrive.
		let filter = root.filter.get_or_insert_with(|| Filtered {
			query:      String::new(),
			generation: 0,
			tree:       Tree::new(),
			flat:       Flat::default(),
			sel:        Selection::default(),
			count:      MatchCount::All(0),
			visible:    0,
			indexed:    0,
			done:       false,
			ms:         0.0,
			answered:   false,
			matched:    HashSet::new(),
			items:      Vec::new(),
			scroll:     root.scroll,
		});
		query.clone_into(&mut filter.query);
		filter.ms = 0.0;
	}
	files.request_filter();
	files.generation += 1;
}

/// Starts revealing `rel` (listing its ancestors as needed).
pub fn reveal(session: &mut Session, rel: RelPath, focus: bool) {
	if let Some(root) = session.files.roots.first_mut() {
		root.filter = None;
	}
	open_to(session, rel, focus);
}

/// Opens `rel`'s ancestors in the shown root's rows, listing the first
/// unlisted one, and selects `rel` once it shows (at once when it does).
fn open_to(session: &mut Session, rel: RelPath, focus: bool) {
	let view = view_of(session);
	let files = &mut session.files;
	let Some(root) = files.roots.first_mut() else {
		return;
	};
	if root.tree.excludes_path(&rel) {
		root.reveal = None;
		return;
	}
	// Open every listed ancestor; list the first unlisted one.
	let mut at = root.tree.root();
	let mut asks = Vec::new();
	let parts: Vec<&[u8]> = rel
		.split(|&c| c == b'/')
		.filter(|p| !p.is_empty())
		.collect();
	for (k, part) in parts.iter().enumerate() {
		let last = k + 1 == parts.len();
		let next = root.tree.child(at, part, true).or_else(|| {
			if last {
				root.tree.child(at, part, false)
			} else {
				None
			}
		});
		let Some(next) = next else {
			if root.tree.load(at) != Load::Loaded {
				asks.push(at);
			}
			break;
		};
		if !last {
			root.tree.set_open(next, true);
			if root.tree.load(next) == Load::Loaded {
				if let Some(i) = root.flat.find(&root.tree, next)
					&& root.flat.subtree_end(i) == i + 1
				{
					root.flat.expand(&root.tree, view, i);
				}
			} else {
				asks.push(next);
				break;
			}
		}
		at = next;
	}
	root.follow_splices();
	root.reveal = Some((rel, focus));
	let mut effects = Vec::new();
	finish_reveal(root, view, &mut effects);
	for node in asks {
		files.list(node, Prio::Reveal);
	}
	if let Some(Effect::Scroll(i)) = effects.first() {
		session.files.pending_scroll = Some(*i);
	}
	session.files.generation += 1;
}

/// Runs a file operation; its outcome arrives through [`poll`].
pub fn run_op(session: &mut Session, op: Op, label: String, open: bool, rename: bool) {
	let Some(host) = session.files.root().map(|r| r.key.host) else {
		return;
	};
	run_op_on(session, host, op, label, open, rename);
}

/// [`run_op`] on `host`, whichever root shows now.
pub fn run_op_on(
	session: &mut Session,
	host: HostId,
	op: Op,
	label: String,
	open: bool,
	rename: bool,
) {
	let _span = tracing::debug_span!("filetree_operation").entered();
	let files = &mut session.files;
	files.next_op += 1;
	let id = files.next_op;
	tracing::debug!(id, host, "filetree operation requested");
	let delete = matches!(op, Op::Delete { .. });
	files
		.pending
		.insert(id, Pending { host, kind: Step::Do, label, open, rename, delete });
	files.send(host, Request::Op { id, change: Change::Run(op) });
	files.generation += 1;
}

/// Undoes (`redo == false`) or redoes the last step; `false` when there is
/// none.
pub fn undo(session: &mut Session, redo: bool) -> bool {
	let files = &mut session.files;
	let Some(step) = (if redo {
		files.redo.pop()
	} else {
		files.undo.pop()
	}) else {
		return false;
	};
	files.next_op += 1;
	let id = files.next_op;
	let kind = if redo { Step::Redo } else { Step::Undo };
	files.pending.insert(id, Pending {
		host: step.host,
		kind,
		label: step.label,
		open: false,
		rename: false,
		delete: false,
	});
	files.send(step.host, Request::Op { id, change: Change::Revert(step.record) });
	files.generation += 1;
	true
}

/// An operation finished: history, toast, selection and editor blocks.
fn op_done(session: &mut Session, id: u32, outcome: Outcome, effects: &mut Vec<Effect>) {
	let view = view_of(session);
	let files = &mut session.files;
	let Some(pending) = files.pending.remove(&id) else {
		return;
	};
	let host = pending.host;
	let ok = outcome.errors.is_empty();
	tracing::debug!(
		id,
		host,
		count = outcome.done.len(),
		errors = outcome.errors.len(),
		"filetree operation finished"
	);
	if let Some((path, error)) = outcome.errors.first() {
		tracing::warn!(id, host, path = %path.display(), error = %error,
			count = outcome.errors.len(), failures = ?outcome.errors, "filetree operation failed");
	}
	if let Some(record) = outcome.record.clone() {
		let step = Undoable { host, record: record.clone(), label: pending.label.clone() };
		match pending.kind {
			Step::Do => {
				files.undo.push(step);
				files.redo.clear();
			},
			Step::Undo => files.redo.push(step),
			Step::Redo => files.undo.push(step),
		}
		follow_record(host, &record, effects);
		if let UndoRecord::Renamed { from, to } = &record {
			keep_place(files, host, from, to, view);
		}
	}
	let (text, error) = match (pending.kind, ok) {
		(Step::Do, true) => (pending.label.clone(), false),
		(Step::Undo, true) => (format!("Undid: {}", pending.label), false),
		(Step::Redo, true) => (format!("Redid: {}", pending.label), false),
		(_, false) if outcome.done.is_empty() && outcome.record.is_none() => {
			(format!("Couldn't {}", lower_first(&pending.label)), true)
		},
		(_, false) => (
			stencil_i18n::tr!(
				"cli.filetree_mod.with_errors",
				value_1 = stencil_i18n::Arg::display(&pending.label),
			),
			true,
		),
	};
	// Paths under the shown root read relative to it (the name stays in
	// view where a long absolute path would cut it off).
	let base = files
		.roots
		.first()
		.filter(|r| r.key.host == host)
		.map(|r| r.key.path.clone());
	let shown = |p: &PathBuf| {
		base
			.as_ref()
			.and_then(|b| rel_of(b, p))
			.filter(|rel| !rel.is_empty())
			.map_or_else(|| p.display().to_string(), String::from_utf8_lossy_owned)
	};
	let sub = outcome
		.errors
		.first()
		.map(|(p, e)| format!("{} — {e}", shown(p)))
		.or_else(|| outcome.done.first().filter(|_| !pending.delete).map(shown))
		.unwrap_or_default();
	// A detail the title already says (its file's name) is dropped.
	let sub = if !error && !sub.is_empty() && text.contains(&sub) {
		String::new()
	} else {
		sub
	};
	effects.push(Effect::Toast {
		text,
		sub,
		error,
		undo: pending.kind == Step::Do && outcome.record.is_some(),
	});
	// Select what the operation made: its rows may show already (the
	// watcher can beat the outcome) or wait for a listing, maybe of a
	// folder nobody listed yet (a paste into a closed folder).
	let mut made = None;
	if let Some(root) = files.roots.first_mut().filter(|r| r.key.host == host) {
		let rels: Vec<RelPath> = outcome
			.done
			.iter()
			.filter(|_| !pending.delete)
			.filter_map(|p| rel_of(&root.key.path, p))
			.filter(|rel| !root.tree.excludes_path(rel))
			.collect();
		if let Some(first) = rels.first().cloned() {
			root.restore_sel = rels;
			made = Some(first);
		}
	}
	if pending.open
		&& let [one] = outcome.done.as_slice()
	{
		effects.push(Effect::Preview(host, one.clone()));
	}
	if pending.rename
		&& let [one] = outcome.done.as_slice()
	{
		effects.push(Effect::Rename(one.clone()));
	}
	if let Some(first) = made {
		open_to(session, first, false);
		if let Some(root) = session.files.roots.first_mut() {
			restore_view(root, effects);
		}
	}
	let files = &mut session.files;
	if let Some((cut_host, cut)) = &files.cut
		&& *cut_host == host
		&& matches!(outcome.record, Some(UndoRecord::Moved { .. }))
	{
		let _ = cut;
		files.cut = None;
	}
}

/// A renamed entry keeps its place in its folder's manual order.
fn keep_place(files: &mut Files, host: HostId, from: &Path, to: &Path, view: View) {
	let (Some(dir), Some(old), Some(new)) = (from.parent(), from.file_name(), to.file_name()) else {
		return;
	};
	let Some(root) = files.roots.first_mut().filter(|r| r.key.host == host) else {
		return;
	};
	if to.parent() != Some(dir)
		|| !files.store.rename_in_order(
			&root.identity,
			dir,
			&old.to_string_lossy(),
			&new.to_string_lossy(),
		) {
		return;
	}
	let Some(node) = rel_of(&root.key.path, dir).and_then(|rel| root.tree.resolve(&rel)) else {
		return;
	};
	if root.tree.load(node) == Load::Loaded {
		let order = files.store.order(&root.identity, dir);
		root
			.tree
			.set_ranks(node, order.iter().map(String::as_bytes));
		root.flat.refresh(&root.tree, view, node);
		root.follow_splices();
	}
}

/// Editor blocks follow what a record did.
fn follow_record(host: HostId, record: &UndoRecord, effects: &mut Vec<Effect>) {
	match record {
		UndoRecord::Renamed { from, to } => {
			effects.push(Effect::Moved(host, from.clone(), to.clone()));
		},
		UndoRecord::Moved { pairs } => {
			for (from, to) in pairs {
				effects.push(Effect::Moved(host, from.clone(), to.clone()));
			}
		},
		UndoRecord::Trashed { items } => {
			for t in items {
				effects.push(Effect::Removed(host, t.from.clone()));
			}
		},
		UndoRecord::Created { .. } | UndoRecord::Copied { .. } | UndoRecord::Restored { .. } => {},
	}
}

/// `text` with its first letter lowercased ("Move 3 items" → "move 3
/// items").
fn lower_first(text: &str) -> String {
	let mut chars = text.chars();
	chars
		.next()
		.map_or_default(|c| c.to_lowercase().chain(chars).collect())
}

/// Moves `moving` (shown children of folder `dir`, in row order) before
/// (`after`: after) its child `anchor` in `dir`'s manual order, which is
/// kept for that folder; the rows move to match. Folders stay first.
pub fn reorder(session: &mut Session, dir: NodeIx, moving: &[NodeIx], anchor: NodeIx, after: bool) {
	let view = view_of(session);
	let files = &mut session.files;
	let Some(root) = files.roots.first_mut() else {
		return;
	};
	let tree = &root.tree;
	if root.filtering()
		|| moving.is_empty()
		|| moving.contains(&anchor)
		|| !tree.is_live(dir)
		|| tree.parent(anchor) != dir
		|| moving.iter().any(|&m| tree.parent(m) != dir)
	{
		return;
	}
	let mut order = view.kids(tree, dir).into_owned();
	order.retain(|k| !moving.contains(k));
	let Some(at) = order.iter().position(|&k| k == anchor) else {
		return;
	};
	let at = at + usize::from(after);
	order.splice(at..at, moving.iter().copied());
	let names: Vec<String> = order
		.iter()
		.map(|&k| String::from_utf8_lossy(tree.name(k)).into_owned())
		.collect();
	let path = root.abs(&tree.rel(dir));
	root.tree.set_ranks(dir, names.iter().map(String::as_bytes));
	files.store.set_order(&root.identity, &path, names);
	root.flat.refresh(&root.tree, view, dir);
	root.follow_splices();
	files.generation += 1;
}

/// Rebuilds local projections and refreshes the active filter when exclusions
/// change.
pub fn sync_exclusions(session: &mut Session) {
	let patterns = &session.settings.file_tree.exclude;
	if session.files.exclude == *patterns {
		return;
	}
	let view = view_of(session);
	let files = &mut session.files;
	files.exclude.clone_from(patterns);
	let compiled = GlobFilter::tree_exclusions(patterns);
	files.exclusions = (!compiled.is_empty()).then(|| Arc::new(compiled));
	for root in &mut files.roots {
		root.tree.set_exclusions(files.exclusions.clone());
		root.rebuild(view);
		root.sel.clear();
		if root
			.reveal
			.as_ref()
			.is_some_and(|(p, _)| root.tree.excludes_path(p))
		{
			root.reveal = None;
		}
		if let Some(filter) = &mut root.filter {
			filter.done = false;
			if matches!(filter.count, MatchCount::Filtered(_)) {
				filter.count = MatchCount::Stale;
			}
			if filter.answered {
				let _ = filter.rebuild(&root.tree);
			}
		}
	}
	if files.root().is_some_and(|r| r.filter.is_some()) {
		files.request_filter();
	}
	files.pending_scroll = None;
	files.generation += 1;
}

/// Rebuilds every root's rows (a view setting changed).
pub fn rebuild_rows(session: &mut Session) {
	sync_exclusions(session);
	let _span =
		tracing::trace_span!("filetree_refresh", count = session.files.roots.len()).entered();
	let view = view_of(session);
	let opts = Files::opts(session);
	let files = &mut session.files;
	for root in &mut files.roots {
		root.rebuild(view);
		root.sel.clear();
	}
	for (_, b) in &files.backends {
		b.send(Request::SetOpts(opts));
	}
	files.generation += 1;
}

/// Asks the shown root's engine to re-read git status (window focus, a
/// finished command under the root).
pub fn refresh_status(session: &Session) {
	if let Some(root) = session.files.root() {
		session.files.send(root.key.host, Request::Refresh);
	}
}

/// Every open-state flag along a row's chain.
pub fn set_row_open(tree: &mut Tree, row: Row, open: bool) {
	let mut at = row.tail;
	loop {
		tree.set_open(at, open);
		if at == row.node || at == NodeIx::NONE {
			break;
		}
		at = tree.parent(at);
	}
}

/// Absolute paths of rows `rows` (the tails of compact rows).
pub fn paths_of(root: &Root, rows: impl IntoIterator<Item = usize>) -> Vec<PathBuf> {
	let (tree, flat, _) = root.shown();
	rows
		.into_iter()
		.filter_map(|i| flat.get(i))
		.map(|r| root.abs(&tree.rel(r.tail)))
		.collect()
}

/// The selection normalized to top-most rows (a selected folder swallows
/// its selected descendants).
pub fn top_most(root: &Root) -> Vec<usize> {
	let (_, flat, sel) = root.shown();
	let mut out: Vec<usize> = Vec::new();
	let mut end = 0;
	for (i, row) in flat.rows().iter().enumerate() {
		if !sel.contains(&row.tail) || i < end {
			continue;
		}
		out.push(i);
		end = flat.subtree_end(i);
	}
	out
}

/// Whether `path` is on host `host` under root `root` (for reveal).
pub fn under_root(root: &Root, host: HostId, path: &Path) -> Option<RelPath> {
	(root.key.host == host)
		.then(|| rel_of(&root.key.path, path))
		.flatten()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::session::file::{FileRef, Open, Where};

	#[cfg(native)]
	#[test]
	fn opening_a_file_keeps_the_tree_that_contains_it() {
		let dir = tempfile::tempdir().unwrap();
		let project = dir.path().join("project");
		let repo = project.join("repo");
		let other = dir.path().join("project-other");
		let mut session = Session::new(crate::settings::Settings::default(), dir.path().into(), true);
		session.set_wake(stencil_thread::Wake::Noop);
		show_root(&mut session, RootKey { host: LOCAL, path: project.clone() });
		session.files.root_mut().unwrap().scroll = 120.0;
		for (root, expected) in [(&repo, &project), (&other, &other)] {
			let src = root.join("src");
			session
				.files
				.projects
				.insert((LOCAL, src.clone()), root.clone());
			let file = FileRef::local(src.join("main.rs"));
			session.open_file(&Open::new(file, Where::Tab)).unwrap();
			follow(&mut session);
			let shown = session.files.root().unwrap();
			assert_eq!(&shown.key.path, expected);
			if root == &repo {
				assert_eq!(shown.scroll, 120.0);
			}
		}
	}

	#[test]
	fn a_windows_file_keeps_its_tree_only_while_the_folder_is_readable() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let path = PathBuf::from("C:/Work");
		session
			.files
			.roots
			.push(Root::new(RootKey { host: LOCAL, path: path.clone() }));
		let file = FileRef::local(r"c:\work\repo\src\main.rs");
		let dir = file.dir();
		session.open_file(&Open::new(file, Where::Tab)).unwrap();
		assert_eq!(wanted(&session), Some((LOCAL, path, true)));

		session.files.root_mut().unwrap().error = Some(String::from("Permission denied"));
		assert_eq!(wanted(&session), Some((LOCAL, dir, false)));
	}

	#[cfg(windows)]
	#[test]
	fn local_files_follow_wsl_directories_in_either_spelling() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let id = session.focus_id().unwrap();
		for dir in [r"\mnt\d\work\project", "/mnt/d/work/project"] {
			session.pane_mut(id).unwrap().dir.path = PathBuf::from(dir);
			assert_eq!(wanted(&session), Some((LOCAL, PathBuf::from(r"D:\work\project"), false)));
		}
	}

	#[test]
	fn files_exclusions_are_independent_of_hidden_and_ignored_flags() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let mut root = Root::new(RootKey { host: LOCAL + 1, path: PathBuf::from("/remote/project") });
		let mut listing = Listing::default();
		for (name, flags) in [
			(".github", Flags::HIDDEN),
			(".agent", Flags::HIDDEN),
			("ignored.txt", Flags::IGNORED),
			("report.log", 0),
			("README.md", 0),
		] {
			listing.push(name.as_bytes(), Kind::File, Flags(flags));
		}
		listing.sort();
		root.tree.merge(root.tree.root(), &listing);
		session.files.roots.push(root);
		session.settings.file_tree.exclude =
			vec![".agent".to_owned(), "*.log".to_owned(), "[z-a]".to_owned()];
		rebuild_rows(&mut session);
		let names = |session: &Session| {
			let root = session.files.root().unwrap();
			root
				.flat
				.rows()
				.iter()
				.map(|row| root.tree.name_str(row.tail).into_owned())
				.collect::<Vec<_>>()
		};
		assert_eq!(names(&session), [".github", "ignored.txt", "README.md"]);
		session.settings.file_tree.hidden = false;
		rebuild_rows(&mut session);
		assert_eq!(names(&session), ["ignored.txt", "README.md"]);
		session.settings.file_tree.hidden = true;
		session.settings.file_tree.ignored = false;
		rebuild_rows(&mut session);
		assert_eq!(names(&session), [".github", "README.md"]);
		session.settings.file_tree.exclude.clear();
		rebuild_rows(&mut session);
		assert_eq!(names(&session), [".agent", ".github", "README.md", "report.log"]);
	}

	#[test]
	fn filter_counts_and_generations_follow_exclusion_edits() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		let host = LOCAL + 1;
		let path = PathBuf::from("/remote/project");
		session
			.files
			.roots
			.push(Root::new(RootKey { host, path: path.clone() }));
		session.files.stream_roots.insert(host, path);
		session.settings.file_tree.exclude = vec![String::from("*.log")];
		sync_exclusions(&mut session);
		set_filter(&mut session, "report");
		let generation = session
			.files
			.root()
			.unwrap()
			.filter
			.as_ref()
			.unwrap()
			.generation;
		let event = |session: &mut Session, generation, exclusions_applied, paths: &[&str]| {
			let view = view_of(session);
			apply(
				session,
				host,
				Event::Matches {
					generation,
					items: paths
						.iter()
						.map(|path| Match { path: path.as_bytes().to_vec(), dir: false, score: 1 })
						.collect(),
					total: 6000,
					indexed: 10000,
					done: true,
					ms: 1.0,
					exclusions_applied,
				},
				view,
				Rows::Now,
				&mut Vec::new(),
			);
		};
		let state = |session: &Session| {
			let filter = session.files.root().unwrap().filter.as_ref().unwrap();
			(filter.generation, filter.done, filter.visible)
		};
		// A new engine reports its total even when only part of the ranking is
		// sent.
		event(&mut session, generation, true, &["report.txt"]);
		assert_eq!(state(&session), (generation, true, 6000));
		session.settings.file_tree.exclude = vec![String::from("*.txt")];
		sync_exclusions(&mut session);
		let (next, done, visible) = state(&session);
		assert_ne!(generation, next);
		assert!(!done);
		assert_eq!(visible, 0);
		event(&mut session, generation, true, &["report.txt"]);
		assert_eq!(state(&session), (next, false, 0));
		// An older engine includes excluded paths in both matches and the total.
		event(&mut session, next, false, &["report.txt", "report.log"]);
		assert_eq!(state(&session), (next, true, 1));
		session.settings.file_tree.exclude.clear();
		sync_exclusions(&mut session);
		let (cleared, done, visible) = state(&session);
		assert_ne!(next, cleared);
		assert!(!done);
		assert_eq!(visible, 6000);
		event(&mut session, cleared, false, &["report.txt", "report.log"]);
		assert_eq!(state(&session), (cleared, true, 6000));
	}

	#[test]
	fn only_the_shown_roots_host_runs_periodic_work() {
		let mut files = Files { shown: true, ..Files::default() };
		files
			.roots
			.push(Root::new(RootKey { host: LOCAL, path: PathBuf::from("/a") }));
		assert!(files.backend_shown(LOCAL));
		assert!(!files.backend_shown(LOCAL + 1));
		files
			.roots
			.insert(0, Root::new(RootKey { host: LOCAL + 1, path: PathBuf::from("/b") }));
		assert!(!files.backend_shown(LOCAL), "switching host hides the previous engine");
		assert!(files.backend_shown(LOCAL + 1));
		files.shown = false;
		assert!(!files.backend_shown(LOCAL));
		assert!(!files.backend_shown(LOCAL + 1));
	}

	#[test]
	fn root_relative_results_wait_for_the_matching_opened_boundary() {
		let mut files = Files::default();
		let a = RootKey { host: LOCAL, path: PathBuf::from("/a") };
		let b = RootKey { host: LOCAL, path: PathBuf::from("/b") };
		files.roots.push(Root::new(a.clone()));
		files.stream_roots.insert(LOCAL, a.path.clone());
		assert!(files.accepts_stream(LOCAL));
		files.roots.insert(0, Root::new(b.clone()));
		assert!(!files.accepts_stream(LOCAL), "queued A results cannot update B");
		files.stream_roots.insert(LOCAL, b.path);
		assert!(files.accepts_stream(LOCAL));
		files.roots.swap(0, 1);
		assert!(!files.accepts_stream(LOCAL), "queued B results cannot update A on rapid return");
		files.stream_roots.insert(LOCAL, a.path);
		assert!(files.accepts_stream(LOCAL));
		assert!(!files.accepts_stream(LOCAL + 1), "another host cannot update this tree");
	}

	#[test]
	fn a_permanent_delete_selects_nothing_and_names_what_failed() {
		let mut session =
			Session::new(crate::settings::Settings::default(), std::env::temp_dir(), true);
		session
			.files
			.roots
			.push(Root::new(RootKey { host: LOCAL, path: PathBuf::from("/a") }));
		let gone = PathBuf::from("/a/gone");
		let kept = PathBuf::from("/a/kept");
		let mut finish = |done: Vec<PathBuf>, errors| {
			let op = Op::Delete { items: vec![gone.clone(), kept.clone()] };
			run_op_on(&mut session, LOCAL, op, "Deleted 2 items".to_owned(), false, false);
			let id = session.files.next_op;
			let mut effects = Vec::new();
			let outcome = Outcome { done, errors, ..Outcome::default() };
			op_done(&mut session, id, outcome, &mut effects);
			assert!(session.files.roots[0].restore_sel.is_empty(), "nothing to select or reveal");
			let [Effect::Toast { text, sub, error, undo: false }] = effects.as_slice() else {
				panic!("one toast without Undo");
			};
			Toast { text: text.clone(), sub: sub.clone(), error: *error }
		};

		let partly = finish(vec![gone.clone()], vec![(kept.clone(), "Permission denied".to_owned())]);
		let with_errors = stencil_i18n::tr!(
			"cli.filetree_mod.with_errors",
			value_1 = stencil_i18n::Arg::display(&"Deleted 2 items"),
		);
		assert_eq!(partly, Toast {
			text:  with_errors,
			sub:   "kept — Permission denied".to_owned(),
			error: true,
		});

		let whole = finish(vec![gone.clone(), kept.clone()], Vec::new());
		assert_eq!(whole, Toast {
			text:  "Deleted 2 items".to_owned(),
			sub:   String::new(),
			error: false,
		});
	}

	/// What a toast says.
	#[derive(Debug, PartialEq, Eq)]
	struct Toast {
		text:  String,
		sub:   String,
		error: bool,
	}
}

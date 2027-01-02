//! Off-thread git blame loader for open file blocks.
//!
//! Fetches per-line blame via `stencil_git::blame::blame_path` on a background
//! worker (`Qos::Utility`), caches per document + `disk_seq`, and feeds the
//! resulting [`stencil_code::BlameEntry`] slices to all views bound to that
//! document. On `wasm32` / mobile builds (`#[cfg(not(desktop))]`) this is a
//! clean no-op.

use std::rc::Rc;

use stencil_code::BlameEntry;
use stencil_i18n::tr;

use super::*;

/// Blame data loaded for one open document.
struct Loaded {
	/// `Doc::disk_seq` when this blame was computed.
	disk_seq:  u64,
	/// Repository worktree root (used to open commits in a Git block).
	repo_root: Option<PathBuf>,
	/// Repository-relative path (used for cache invalidation on save).
	#[cfg(desktop)]
	rel_path:  Option<String>,
	/// Converted blame entries for `CodeView::set_blame`.
	entries:   Vec<BlameEntry>,
}

/// Answer produced by the background blame worker.
struct Reply {
	disk_seq:  u64,
	repo_root: Option<PathBuf>,
	#[cfg(desktop)]
	rel_path:  Option<String>,
	blame:     Option<std::sync::Arc<stencil_git::blame::BlameFile>>,
}

/// Window-side blame state owned by [`Files`].
#[derive(Default)]
pub(super) struct BlameManager {
	/// Blame data per open `doc_id`.
	loaded:    HashMap<u64, Loaded>,
	/// In-flight background blame tasks per `doc_id`.
	in_flight: HashMap<u64, (u64, flume::Receiver<Reply>)>,
}

impl BlameManager {
	/// Returns cached blame entries for `doc_id` if already loaded.
	pub(super) fn entries(&self, doc_id: u64) -> Option<&[BlameEntry]> {
		self.loaded.get(&doc_id).map(|l| l.entries.as_slice())
	}

	/// Returns the repository root known for `doc_id`, if any.
	pub(super) fn repo_root(&self, doc_id: u64) -> Option<&Path> {
		self
			.loaded
			.get(&doc_id)
			.and_then(|l| l.repo_root.as_deref())
	}

	/// Drops cached blame for `doc_id` (e.g. after saving edits) and evicts
	/// the process-wide `stencil_git::blame` cache entry so the next tick
	/// fetches fresh blame.
	pub(super) fn invalidate(&mut self, doc_id: u64) {
		self.in_flight.remove(&doc_id);
		#[cfg(desktop)]
		if let Some(prev) = self.loaded.remove(&doc_id)
			&& let (Some(root), Some(rel)) = (prev.repo_root, prev.rel_path)
		{
			stencil_git::blame::shared_cache().invalidate_file(&root, &rel);
		}
		#[cfg(not(desktop))]
		{
			self.loaded.remove(&doc_id);
		}
	}

	/// Drops state for documents that are no longer open.
	pub(super) fn retain(&mut self, open_docs: &[Doc]) {
		self
			.loaded
			.retain(|id, _| open_docs.iter().any(|d| d.id == *id));
		self
			.in_flight
			.retain(|id, _| open_docs.iter().any(|d| d.id == *id));
	}
}

/// Converts an interned [`stencil_git::blame::BlameFile`] into
/// `stencil_code::BlameEntry` rows sharing `Rc<str>` handles per commit.
pub(in crate::view) fn to_code_entries(blame: &stencil_git::blame::BlameFile) -> Vec<BlameEntry> {
	let mut local: Option<(Rc<str>, Rc<str>, Rc<str>)> = None;
	let interned: Vec<BlameEntry> = blame
		.commits
		.iter()
		.map(|c| {
			if c.uncommitted {
				let (empty, author, summary) = local.get_or_insert_with(|| {
					(
						Rc::from(""),
						Rc::from(tr!("git.diff.you").as_ref()),
						Rc::from(tr!("git.diff.uncommitted").as_ref()),
					)
				});
				BlameEntry {
					sha:         Rc::clone(empty),
					author:      Rc::clone(author),
					author_mail: Rc::clone(empty),
					author_time: c.author_time,
					summary:     Rc::clone(summary),
					uncommitted: true,
				}
			} else {
				BlameEntry {
					sha:         Rc::from(c.sha.as_str()),
					author:      Rc::from(c.author.as_str()),
					author_mail: Rc::from(c.author_mail.as_str()),
					author_time: c.author_time,
					summary:     Rc::from(c.summary.as_str()),
					uncommitted: false,
				}
			}
		})
		.collect();
	blame
		.lines
		.iter()
		.filter_map(|line| interned.get(line.commit_idx as usize).cloned())
		.collect()
}

/// Drains finished background blame tasks and starts blame for visible file
/// blocks when inline or gutter blame is enabled.
pub(super) fn tick(app: &mut Tern, visible: &[u64]) {
	// 1. Drain completed blame replies and push to bound views.
	let mut finished: Vec<(u64, Reply)> = Vec::new();
	app.files
		.blame
		.in_flight
		.retain(|&doc_id, (_, rx)| match rx.try_recv() {
			Ok(reply) => {
				finished.push((doc_id, reply));
				false
			},
			Err(flume::TryRecvError::Empty) => true,
			Err(flume::TryRecvError::Disconnected) => false,
		});
	for (doc_id, reply) in finished {
		let entries: Vec<BlameEntry> = reply
			.blame
			.as_deref()
			.map_or_else(Vec::new, to_code_entries);
		let Tern { ui, stage, files, .. } = app;
		for shown in files.blocks.iter().filter(|s| s.doc == doc_id) {
			if let Some(handle) = stage
				.registered::<stencil_editor::FileHandle>(shown.id)
				.copied()
			{
				handle.with_view(ui, |ui, view| view.set_blame(ui, entries.clone()));
			}
		}
		files.blame.loaded.insert(doc_id, Loaded {
			disk_seq: reply.disk_seq,
			repo_root: reply.repo_root,
			#[cfg(desktop)]
			rel_path: reply.rel_path,
			entries,
		});
	}

	// 2. Skip starting new blame work if neither blame UI mode is active.
	let settings = &app.session.settings.files;
	if !settings.git_blame_inline && !settings.git_blame_gutter {
		return;
	}

	// 3. Collect visible local text documents that need fresh blame.
	let mut want: Vec<(u64, u64, PathBuf)> = Vec::new();
	for &id in visible {
		let Some(block) = app.session.pane(id).and_then(Pane::file) else {
			continue;
		};
		if block.is_note()
			|| !block.mode.is_code()
			|| !crate::session::hosts::on_this_machine(block.file.host)
		{
			continue;
		}
		let Some(doc) = app.files.doc_of_block(id) else {
			continue;
		};
		if doc.load != Load::Ready {
			continue;
		}
		let doc_id = doc.id;
		let disk_seq = doc.disk_seq;
		if app
			.files
			.blame
			.loaded
			.get(&doc_id)
			.is_some_and(|l| l.disk_seq == disk_seq)
		{
			continue;
		}
		if app
			.files
			.blame
			.in_flight
			.get(&doc_id)
			.is_some_and(|(seq, _)| *seq == disk_seq)
		{
			continue;
		}
		if !want.iter().any(|(d, ..)| *d == doc_id) {
			want.push((doc_id, disk_seq, block.file.path.clone()));
		}
	}

	let waker = app.files.waker.clone();
	for (doc_id, disk_seq, path) in want {
		let (tx, rx) = flume::bounded(1);
		app.files.blame.in_flight.insert(doc_id, (disk_seq, rx));
		spawn_blame(path, disk_seq, tx, waker.clone());
	}
}

/// Runs cached `git blame --porcelain` off the UI thread.
#[cfg(desktop)]
fn spawn_blame(
	path: PathBuf,
	disk_seq: u64,
	tx: flume::Sender<Reply>,
	waker: stencil_thread::Wake,
) {
	stencil_thread::pool(stencil_thread::Qos::Utility).spawn(move || {
		let reply = match stencil_git::blame::blame_path(&path, stencil_git::GitConfig::default()) {
			Ok((root, rel, blame)) => {
				Reply { disk_seq, repo_root: Some(root), rel_path: Some(rel), blame: Some(blame) }
			},
			Err(error) => {
				tracing::debug!(path = %path.display(), %error, "git blame unavailable");
				Reply { disk_seq, repo_root: None, rel_path: None, blame: None }
			},
		};
		if tx.send(reply).is_ok() {
			waker.wake();
		}
	});
}

/// No local git process on non-desktop targets (wasm32 / mobile).
#[cfg(not(desktop))]
fn spawn_blame(
	_path: PathBuf,
	_disk_seq: u64,
	_tx: flume::Sender<Reply>,
	_waker: stencil_thread::Wake,
) {
}

/// Opens `sha` from block `id`'s blame hover card in a Git block.
pub(super) fn open_commit(app: &mut Tern, id: u64, sha: &str) {
	if sha.is_empty() {
		return;
	}
	let root = app
		.files
		.doc_of_block(id)
		.and_then(|d| app.files.blame.repo_root(d.id).map(Path::to_path_buf))
		.or_else(|| {
			app.session
				.pane(id)
				.and_then(Pane::file)
				.filter(|b| crate::session::hosts::on_this_machine(b.file.host))
				.and_then(|b| b.file.path.parent())
				.and_then(crate::gitinfo::root_of)
		});
	let Some(root) = root else {
		return;
	};
	let place = stencil_git::repos::Place::local(dunce::canonicalize(&root).unwrap_or(root));
	if let Some(git_id) = crate::view::git::reveal(app, &place) {
		app.session.focus(git_id);
		app.session
			.repos
			.with(&place, |repo, _| repo.select_commit(sha, false, false));
		app.render();
	}
}

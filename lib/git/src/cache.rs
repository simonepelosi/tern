//! The on-disk snapshot cache: a bounded copy of the last real [`Snapshot`]
//! of each repository, painted (provisionally) while the first real read
//! runs.
//!
//! A provisional paint shows the first page of history and of each list, so
//! the copy keeps that much ([`trimmed`]): the newest [`CACHED_COMMITS`]
//! commits with up to [`CACHED_LABELS`] labels each, up to [`CACHED_REFS`]
//! local branches, branches of each remote and tags, and up to
//! [`CACHED_FILES`] changed paths with a staged side and as many without.
//! Whole, a snapshot of 65,000 refs and 20,000 changes took 22 MB of JSON,
//! 45 ms to write and 40 ms to read in a debug build. Counts painted from the
//! copy fall short until the real snapshot lands.
//!
//! One JSON file per repository at
//! `<dir>/snapshots-v1/<FNV-1a of the root path>.json`, opening with the
//! format's [`HEADER`], written by a [`Writer`] off the git thread,
//! atomically (temporary file, then rename).

use std::{
	fs,
	io::{self, Write as _},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use parking_lot::Mutex;
use stencil_hash::{Fnv64, HashMap};
use stencil_thread::{Builder, Qos};

use crate::{
	graph,
	model::{Branch, Commit, RefKind, RefLabel, Snapshot, Tag, Working, WorkingFile},
};

/// Commits kept per cached snapshot.
pub const CACHED_COMMITS: usize = 500;

/// Labels kept per cached commit, besides its worktree labels: a row shows a
/// few, then `+N`.
const CACHED_LABELS: usize = 16;

/// Local branches, branches of each remote, and tags kept per cached
/// snapshot: the Refs view's first pages and then some.
const CACHED_REFS: usize = 500;

/// Changed paths with a staged side, and as many without, kept per cached
/// snapshot.
const CACHED_FILES: usize = 1_000;

/// What every cache file opens with, a JSON object `{"version":N,
/// "snapshot":…}` whose `N` is the format version. A file of another
/// version loads as absent without being parsed, like version 1's (a bare,
/// unbounded snapshot); version 2 bounded the lists ([`trimmed`]).
const HEADER: &[u8] = b"{\"version\":2,\"snapshot\":";

/// The cached snapshot of the repository at `root`, marked
/// [`Snapshot::provisional`]; `None` when there is none, it is of another
/// format version, or it is unreadable.
pub fn load(dir: &Path, root: &Path) -> Option<Snapshot> {
	let _span = tracing::debug_span!("cache_load").entered();
	let bytes = fs::read(file(dir, root)).ok()?;
	let Some(json) = bytes
		.strip_prefix(HEADER)
		.and_then(|rest| rest.strip_suffix(b"}"))
	else {
		tracing::debug!(root = %root.display(), "snapshot cache of another version");
		return None;
	};
	let mut snapshot: Snapshot = serde_json::from_slice(json)
		.inspect_err(|error| {
			tracing::warn!(root = %root.display(), error = %error, "unreadable snapshot cache");
		})
		.ok()?;
	if snapshot.path != root {
		return None;
	}
	snapshot.provisional = true;
	Some(snapshot)
}

/// Writes one repository's cache on a detached `git-cache` thread.
///
/// The git thread hands a snapshot over and goes on to its next job. A
/// snapshot handed over while another is written replaces any still
/// waiting: the file ends at the newest.
pub struct Writer {
	/// The cache directory.
	dir:  PathBuf,
	/// The snapshot waiting to be written, shared with the thread.
	slot: Arc<Mutex<Slot>>,
}

/// What a [`Writer`] shares with its thread.
#[derive(Default)]
struct Slot {
	/// The trimmed snapshot to write next.
	next:    Option<Snapshot>,
	/// A thread is writing; it writes [`Self::next`] before it ends.
	writing: bool,
}

impl Writer {
	/// A writer of caches under `dir`.
	pub fn new(dir: PathBuf) -> Self {
		Self { dir, slot: Arc::default() }
	}

	/// The cache directory ([`load`] reads from it).
	pub fn dir(&self) -> &Path {
		&self.dir
	}

	/// Caches `snapshot`: trims it here, which copies only what is kept,
	/// and writes it on the `git-cache` thread, started when none runs. Best
	/// effort: a failed write only costs the next launch its instant paint.
	pub fn store(&self, snapshot: &Snapshot) {
		let trimmed = trimmed(snapshot);
		let mut slot = self.slot.lock();
		slot.next = Some(trimmed);
		if std::mem::replace(&mut slot.writing, true) {
			return;
		}
		drop(slot);
		let (dir, shared) = (self.dir.clone(), Arc::clone(&self.slot));
		let started = Builder::new("git-cache", Qos::Background).spawn(move || {
			loop {
				let next = {
					let mut slot = shared.lock();
					let next = slot.next.take();
					slot.writing = next.is_some();
					next
				};
				let Some(snapshot) = next else { return };
				if let Err(error) = write(&dir, &snapshot) {
					tracing::warn!(dir = %dir.display(), error = %error, "cannot write the snapshot cache");
				}
			}
		});
		if let Err(error) = started {
			*self.slot.lock() = Slot::default();
			tracing::warn!(error = %error, "cannot start the snapshot cache writer");
		}
	}
}

/// Writes `snapshot`, already [`trimmed`], as its repository's cache.
fn write(dir: &Path, snapshot: &Snapshot) -> io::Result<()> {
	let _span = tracing::debug_span!("cache_store").entered();
	let path = file(dir, &snapshot.path);
	if let Some(parent) = path.parent() {
		fs::create_dir_all(parent)?;
	}
	static NEXT: AtomicU64 = AtomicU64::new(0);
	let tmp = path.with_extension(format!(
		"{}.{}.tmp",
		std::process::id(),
		NEXT.fetch_add(1, Ordering::Relaxed)
	));
	let encode = || -> io::Result<()> {
		let mut out = io::BufWriter::new(fs::File::create(&tmp)?);
		out.write_all(HEADER)?;
		serde_json::to_writer(&mut out, snapshot)?;
		out.write_all(b"}")?;
		out.flush()
	};
	let written = encode().and_then(|()| fs::rename(&tmp, &path));
	if written.is_err() {
		let _ = fs::remove_file(&tmp);
	}
	written
}

/// The cache file of the repository at `root`.
fn file(dir: &Path, root: &Path) -> PathBuf {
	let mut hash = Fnv64::new();
	hash.write(root.as_os_str().as_encoded_bytes());
	dir.join("snapshots-v1")
		.join(format!("{:016x}.json", hash.finish()))
}

/// The bounded first page for a cold preview or the disk cache. Recompute
/// lanes and set `has_more` when commits were cut.
pub(crate) fn trimmed(snapshot: &Snapshot) -> Snapshot {
	let kept = snapshot.commits.len().min(CACHED_COMMITS);
	let cut = kept < snapshot.commits.len();
	let commits: Vec<Commit> = snapshot.commits[..kept]
		.iter()
		.map(|commit| Commit {
			id:         commit.id.clone(),
			subject:    commit.subject.clone(),
			summary:    commit.summary.clone(),
			author:     commit.author.clone(),
			email:      commit.email.clone(),
			time:       commit.time,
			parents:    commit.parents.clone(),
			refs:       labels(&commit.refs),
			local:      commit.local,
			signature:  commit.signature.clone(),
			co_authors: commit.co_authors.clone(),
		})
		.collect();
	let layout = if cut {
		graph::layout(&commits, snapshot.head.oid())
	} else {
		snapshot.layout.clone()
	};
	Snapshot {
		path: snapshot.path.clone(),
		name: snapshot.name.clone(),
		head: snapshot.head.clone(),
		branches: branches(&snapshot.branches),
		remotes: snapshot.remotes.clone(),
		tags: tags(&snapshot.tags),
		stashes: snapshot.stashes.clone(),
		worktrees: snapshot.worktrees.clone(),
		submodules: snapshot.submodules.clone(),
		commits,
		layout,
		working: Working { files: files(&snapshot.working.files) },
		has_more: snapshot.has_more || cut,
		limit: if cut { CACHED_COMMITS } else { snapshot.limit },
		refs_sig: snapshot.refs_sig,
		operation: snapshot.operation.clone(),
		provisional: snapshot.provisional,
		commit_gpgsign: snapshot.commit_gpgsign,
		commit_template: snapshot.commit_template.clone(),
		shallow: snapshot.shallow,
		default_branches: snapshot.default_branches.clone(),
	}
}

/// A commit's first [`CACHED_LABELS`] labels, in the order its row shows
/// them (`HEAD`, the checked-out branch, branches, tags), and every worktree
/// label after them: as few as the repository's worktrees.
fn labels(refs: &[RefLabel]) -> Vec<RefLabel> {
	refs
		.iter()
		.enumerate()
		.filter(|(i, label)| *i < CACHED_LABELS || label.kind == RefKind::Worktree)
		.map(|(_, label)| label.clone())
		.collect()
}

/// The first [`CACHED_REFS`] local branches and as many of each remote's,
/// in name order as the lists show them, and the checked-out branch
/// wherever it sorts.
fn branches(branches: &[Branch]) -> Vec<Branch> {
	let mut seen: HashMap<Option<&str>, usize> = HashMap::default();
	branches
		.iter()
		.filter(|branch| {
			let count = seen.entry(branch.remote.as_deref()).or_default();
			*count += 1;
			*count <= CACHED_REFS || branch.current
		})
		.cloned()
		.collect()
}

/// The last [`CACHED_REFS`] tags by name, where version and date names put
/// the newest the tag list shows first.
fn tags(tags: &[Tag]) -> Vec<Tag> {
	tags[tags.len().saturating_sub(CACHED_REFS)..].to_vec()
}

/// The first [`CACHED_FILES`] changed paths with a staged side and as many
/// without, in path order: thousands of unstaged edits leave the staged
/// list whole.
fn files(files: &[WorkingFile]) -> Vec<WorkingFile> {
	let (mut staged, mut other) = (0, 0);
	files
		.iter()
		.filter(|file| {
			let count = if file.staged.is_some() {
				&mut staged
			} else {
				&mut other
			};
			*count += 1;
			*count <= CACHED_FILES
		})
		.cloned()
		.collect()
}

#[cfg(test)]
mod tests {
	use std::time::{Duration, Instant};

	use super::*;
	use crate::model::{Change, Head};

	/// A temp directory removed on drop.
	struct TempDir(PathBuf);

	impl TempDir {
		/// A fresh directory named after `tag`.
		fn new(tag: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("git-git-cache-{tag}-{}", std::process::id()));
			let _ = fs::remove_dir_all(&dir);
			Self(dir)
		}
	}

	impl Drop for TempDir {
		fn drop(&mut self) {
			let _ = fs::remove_dir_all(&self.0);
		}
	}

	/// A linear history of `n` commits, newest first.
	fn history(n: usize) -> Vec<Commit> {
		(0..n)
			.map(|i| Commit {
				id:         format!("{:040x}", n - i),
				subject:    format!("commit {i}"),
				summary:    String::new(),
				author:     "A".into(),
				email:      "a@example.com".into(),
				time:       (n - i) as i64,
				parents:    if i + 1 < n {
					vec![format!("{:040x}", n - i - 1)]
				} else {
					Vec::new()
				},
				refs:       Vec::new(),
				local:      false,
				signature:  None,
				co_authors: Vec::new(),
			})
			.collect()
	}

	/// A snapshot of `n` linear commits at `root`.
	fn snapshot(root: &str, n: usize) -> Snapshot {
		let commits = history(n);
		let head = Head::Branch { name: "main".into(), oid: Some(commits[0].id.clone()) };
		Snapshot {
			path: PathBuf::from(root),
			name: "repo".into(),
			layout: graph::layout(&commits, head.oid()),
			head,
			commits,
			limit: n,
			refs_sig: 42,
			..Snapshot::default()
		}
	}

	/// A label of `kind` named `name`.
	fn label(kind: RefKind, name: String) -> RefLabel {
		RefLabel {
			kind,
			name,
			local: kind == RefKind::Branch,
			remotes: Vec::new(),
			head: false,
			checkout: false,
		}
	}

	/// Branch `name`, of `remote` when given.
	fn branch(name: String, remote: Option<&str>) -> Branch {
		Branch {
			name,
			remote: remote.map(String::from),
			target: format!("{:040x}", 1),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone: false,
			current: false,
		}
	}

	/// `path`, changed in the worktree, and in the index too when `staged`.
	fn change(path: String, staged: bool) -> WorkingFile {
		WorkingFile {
			path,
			old_path: None,
			staged: staged.then_some(Change::Modified),
			unstaged: Some(Change::Modified),
			staged_stat: None,
			unstaged_stat: None,
			conflict: None,
			staged_stamp: 0,
			unstaged_stamp: 0,
		}
	}

	#[test]
	fn round_trip_cuts_to_the_newest_commits_and_is_provisional() {
		let dir = TempDir::new("cut");
		let full = snapshot("/work/some repo ü", 600);
		write(&dir.0, &trimmed(&full)).unwrap();

		let loaded = load(&dir.0, &full.path).unwrap();
		assert!(loaded.provisional && loaded.has_more);
		assert_eq!(loaded.commits.len(), CACHED_COMMITS);
		assert_eq!(loaded.commits[..], full.commits[..CACHED_COMMITS]);
		assert_eq!(loaded.layout.rows.len(), CACHED_COMMITS);
		assert_eq!(loaded.layout.rows[..], full.layout.rows[..CACHED_COMMITS]);
		assert_eq!((loaded.limit, loaded.refs_sig), (CACHED_COMMITS, 42));
		assert_eq!(loaded.head, full.head);

		assert!(load(&dir.0, Path::new("/work/other")).is_none());
	}

	#[test]
	fn small_snapshots_round_trip_unchanged() {
		let dir = TempDir::new("small");
		let small = snapshot("/work/small", 3);
		write(&dir.0, &trimmed(&small)).unwrap();
		write(&dir.0, &trimmed(&small)).unwrap();
		let loaded = load(&dir.0, &small.path).unwrap();
		assert_eq!(Snapshot { provisional: false, ..loaded }, small);

		let entries: Vec<_> = fs::read_dir(dir.0.join("snapshots-v1")).unwrap().collect();
		assert_eq!(entries.len(), 1, "no temporary files left behind");
	}

	#[test]
	fn corrupt_cache_is_ignored() {
		let dir = TempDir::new("corrupt");
		let root = Path::new("/work/corrupt");
		let path = file(&dir.0, root);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(&path, [HEADER, &b"{ not json}"[..]].concat()).unwrap();
		assert!(load(&dir.0, root).is_none());
	}

	#[test]
	fn other_versions_load_as_absent() {
		let dir = TempDir::new("version");
		let snap = snapshot("/work/versioned", 3);
		let path = file(&dir.0, &snap.path);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		let json = serde_json::to_vec(&snap).unwrap();
		// Version 1 wrote the bare snapshot.
		fs::write(&path, &json).unwrap();
		assert!(load(&dir.0, &snap.path).is_none());
		let later = [&b"{\"version\":3,\"snapshot\":"[..], &json[..], &b"}"[..]].concat();
		fs::write(&path, later).unwrap();
		assert!(load(&dir.0, &snap.path).is_none());

		write(&dir.0, &snap).unwrap();
		assert!(load(&dir.0, &snap.path).is_some());
	}

	#[test]
	fn trimming_caps_each_list_at_its_bound() {
		let mut full = snapshot("/work/caps", 2);
		// One label past the cap, then a worktree's; exactly the cap.
		full.commits[0].refs = (0..=CACHED_LABELS)
			.map(|i| label(RefKind::Branch, format!("b{i:03}")))
			.chain([label(RefKind::Worktree, String::from("wt"))])
			.collect();
		full.commits[1].refs = (0..CACHED_LABELS)
			.map(|i| label(RefKind::Tag, format!("t{i:03}")))
			.collect();
		// Locals two past the cap, the checked-out one last; origin one
		// past; upstream exactly at it.
		full.branches = (0..CACHED_REFS + 2)
			.map(|i| branch(format!("l{i:04}"), None))
			.chain((0..=CACHED_REFS).map(|i| branch(format!("origin/r{i:04}"), Some("origin"))))
			.chain((0..CACHED_REFS).map(|i| branch(format!("upstream/r{i:04}"), Some("upstream"))))
			.collect();
		full.branches[CACHED_REFS + 1].current = true;
		full.tags = (0..=CACHED_REFS)
			.map(|i| Tag {
				name:      format!("v{i:04}"),
				target:    format!("{:040x}", 1),
				annotated: false,
				subject:   None,
			})
			.collect();
		// Unstaged paths one past the cap, then a staged one.
		full.working.files = (0..=CACHED_FILES)
			.map(|i| change(format!("a/{i:04}"), false))
			.chain([change(String::from("z/staged"), true)])
			.collect();

		let cached = trimmed(&full);
		let names = |labels: &[RefLabel]| labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>();
		let mut kept = names(&full.commits[0].refs[..CACHED_LABELS]);
		kept.push(String::from("wt"));
		assert_eq!(names(&cached.commits[0].refs), kept);
		assert_eq!(cached.commits[1].refs, full.commits[1].refs);

		let count = |remote: Option<&str>| {
			cached
				.branches
				.iter()
				.filter(|b| b.remote.as_deref() == remote)
				.count()
		};
		assert_eq!(count(None), CACHED_REFS + 1);
		assert!(cached.branches[CACHED_REFS].current, "the checked-out branch past the cap stays");
		assert_eq!(count(Some("origin")), CACHED_REFS);
		assert_eq!(count(Some("upstream")), CACHED_REFS);
		assert_eq!(cached.tags[..], full.tags[1..]);
		assert_eq!(cached.working.files.len(), CACHED_FILES + 1);
		assert_eq!(cached.working.files[..CACHED_FILES], full.working.files[..CACHED_FILES]);
		assert_eq!(cached.working.files[CACHED_FILES].path, "z/staged");
	}

	#[test]
	fn the_writer_ends_at_the_newest_snapshot() {
		let dir = TempDir::new("writer");
		let writer = Writer::new(dir.0.clone());
		let mut snap = snapshot("/work/writer", 3);
		for sig in 1..=20 {
			snap.refs_sig = sig;
			writer.store(&snap);
		}
		let deadline = Instant::now() + Duration::from_secs(10);
		while writer.slot.lock().writing {
			assert!(Instant::now() < deadline, "the writer never finished");
			std::thread::sleep(Duration::from_millis(1));
		}
		assert_eq!(load(&dir.0, &snap.path).map(|s| s.refs_sig), Some(20));
	}
}

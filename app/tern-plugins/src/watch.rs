//! Watching the plugins directory and every package directory.
//!
//! Edits reload the plugins. File-system watches where the platform has them
//! (`stencil_os::watch::tree`, 300 ms latency); a 2 s poll of a
//! fingerprint (paths, sizes, modification times) where it doesn't, or when
//! a watch is not live (network volumes, Linux running out of watches).

use std::{
	fs,
	hash::{Hash, Hasher},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread::{self, JoinHandle},
	time::{Duration, Instant},
};

use stencil_thread::{Builder, Qos, Wake};

use crate::manifest::Installed;

/// How often the fallback poll looks.
const POLL: Duration = Duration::from_secs(2);
/// Deepest directory the fingerprint (and Linux's shallow watches) cover.
pub(crate) const MAX_DEPTH: usize = 8;
/// Most entries the fingerprint reads.
pub(crate) const MAX_ENTRIES: usize = 10_000;
/// Version-control directories: changes inside them (`git status` taking
/// `.git/index.lock`) are not edits to a plugin.
const VCS_DIRS: [&str; 4] = [".git", ".hg", ".svn", ".jj"];

/// Whether `path` lies in a version-control directory ([`VCS_DIRS`]).
pub(crate) fn in_vcs(path: &Path) -> bool {
	path
		.components()
		.any(|c| VCS_DIRS.iter().any(|d| c.as_os_str() == *d))
}

/// Whether `events` has a change outside version-control directories.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn edits(events: &[stencil_os::watch::Event]) -> bool {
	use stencil_os::watch::Event;

	events.iter().any(|e| match e {
		Event::Dir(p) | Event::File(p) | Event::Removed(p) | Event::Rescan(p) => !in_vcs(p),
	})
}

/// Watches a plugins directory and every linked package directory; `dirty()`
/// takes the change flag. Calls `wake` on change.
pub struct Watcher {
	/// Set on change, taken by [`Watcher::dirty`].
	dirty:  Arc<AtomicBool>,
	/// The OS watches (dropped first).
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	_trees: Vec<stencil_os::watch::TreeWatch>,
	/// The fallback poll, when some change could go unseen.
	_poll:  Option<Poll>,
}

impl Watcher {
	/// Starts watching `plugins_dir` and the packages of `installed`.
	#[must_use]
	pub fn new(plugins_dir: &Path, installed: &Installed, wake: Wake) -> Self {
		// A fresh install has none yet: made, so the watch has a tree to
		// see the first plugin arrive in.
		if let Err(error) = fs::create_dir_all(plugins_dir) {
			tracing::debug!(dir = %plugins_dir.display(), %error, "plugins: cannot create the directory");
		}
		let dirty = Arc::new(AtomicBool::new(false));
		let mut roots = vec![plugins_dir.to_path_buf()];
		for package in &installed.packages {
			if !package.dir.starts_with(plugins_dir) {
				roots.push(package.dir.clone());
			}
		}
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		{
			let (trees, live) = trees(plugins_dir, installed, &roots, &dirty, &wake);
			let poll = (!live).then(|| Poll::start(roots, Arc::clone(&dirty), wake));
			Self { dirty, _trees: trees, _poll: poll }
		}
		#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
		{
			let poll = Some(Poll::start(roots, Arc::clone(&dirty), wake));
			Self { dirty, _poll: poll }
		}
	}

	/// Whether anything changed since the last call.
	pub fn dirty(&self) -> bool {
		self.dirty.swap(false, Ordering::AcqRel)
	}
}

/// Tree watches of `roots`, and whether together they see every change.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn trees(
	plugins_dir: &Path,
	installed: &Installed,
	roots: &[PathBuf],
	dirty: &Arc<AtomicBool>,
	wake: &Wake,
) -> (Vec<stencil_os::watch::TreeWatch>, bool) {
	use stencil_os::watch;

	let mut trees = Vec::new();
	let mut live = true;
	for root in roots {
		let (dirty, wake) = (Arc::clone(dirty), wake.clone());
		let sink = move |events: Vec<stencil_os::watch::Event>| {
			if !edits(&events) {
				return;
			}
			dirty.store(true, Ordering::Release);
			wake.wake();
		};
		match watch::tree(root, Duration::from_millis(300), sink) {
			Ok(tree) => {
				if !tree.recursive() {
					let mut dirs = Vec::new();
					if root == plugins_dir {
						for package in installed
							.packages
							.iter()
							.filter(|p| p.dir.starts_with(plugins_dir))
						{
							subdirs(&package.dir, 0, &mut dirs);
						}
						// `.path` targets and symlinked packages may live elsewhere.
						if let Ok(read) = fs::read_dir(plugins_dir) {
							dirs.extend(
								read
									.filter_map(Result::ok)
									.map(|e| e.path())
									.filter(|p| p.is_dir()),
							);
						}
					} else {
						subdirs(root, 0, &mut dirs);
					}
					for dir in dirs {
						tree.add(&dir);
					}
				}
				live &= tree.live();
				trees.push(tree);
			},
			Err(error) => {
				tracing::debug!(root = %root.display(), %error, "plugins: polling instead of watching");
				live = false;
			},
		}
	}
	(trees, live)
}

/// `dir` and its subdirectories, depth-limited.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn subdirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
	if depth > MAX_DEPTH || out.len() > MAX_ENTRIES {
		return;
	}
	out.push(dir.to_path_buf());
	let Ok(read) = fs::read_dir(dir) else {
		return;
	};
	for entry in read.filter_map(Result::ok) {
		if entry.file_type().is_ok_and(|t| t.is_dir()) && !in_vcs(Path::new(&entry.file_name())) {
			subdirs(&entry.path(), depth + 1, out);
		}
	}
}

/// A thread comparing fingerprints every [`POLL`].
struct Poll {
	/// Tells the thread to stop.
	stop:   Arc<AtomicBool>,
	/// The thread.
	thread: Option<JoinHandle<()>>,
}

impl Poll {
	fn start(roots: Vec<PathBuf>, dirty: Arc<AtomicBool>, wake: Wake) -> Self {
		let stop = Arc::new(AtomicBool::new(false));
		let flag = Arc::clone(&stop);
		let thread = Builder::new("tern-plugins-poll", Qos::Background)
			.spawn(move || {
				let mut last = fingerprint(&roots);
				let mut next = Instant::now() + POLL;
				while !flag.load(Ordering::Acquire) {
					thread::sleep(Duration::from_millis(100));
					if Instant::now() < next {
						continue;
					}
					next = Instant::now() + POLL;
					let now = fingerprint(&roots);
					if now != last {
						last = now;
						dirty.store(true, Ordering::Release);
						wake.wake();
					}
				}
			})
			.inspect_err(|error| tracing::warn!(%error, "plugins: cannot start the poll thread"))
			.ok();
		Self { stop, thread }
	}
}

impl Drop for Poll {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Release);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// A hash of every path, size and modification time under `roots`
/// (symlinks followed, depth- and count-limited).
fn fingerprint(roots: &[PathBuf]) -> u64 {
	fn walk(dir: &Path, depth: usize, seen: &mut usize, h: &mut stencil_hash::ContentHasher) {
		let Ok(read) = fs::read_dir(dir) else {
			return;
		};
		let mut entries: Vec<PathBuf> = read
			.filter_map(Result::ok)
			.filter(|e| !in_vcs(Path::new(&e.file_name())))
			.map(|e| e.path())
			.collect();
		entries.sort();
		for path in entries {
			*seen += 1;
			if *seen > MAX_ENTRIES {
				return;
			}
			let Ok(meta) = fs::metadata(&path) else {
				continue;
			};
			path.hash(h);
			meta.len().hash(h);
			meta.modified().ok().hash(h);
			if meta.is_dir() && depth < MAX_DEPTH {
				walk(&path, depth + 1, seen, h);
			} else if path.extension().is_some_and(|e| e == "path") {
				fs::read(&path).ok().hash(h);
			}
		}
	}
	let mut h = stencil_hash::hasher();
	let mut seen = 0;
	for root in roots {
		root.hash(&mut h);
		walk(root, 0, &mut seen, &mut h);
	}
	h.finish()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fingerprint_changes() {
		let tmp = tempfile::tempdir().unwrap();
		let roots = vec![tmp.path().to_path_buf()];
		let a = fingerprint(&roots);
		fs::create_dir(tmp.path().join("p")).unwrap();
		let b = fingerprint(&roots);
		assert_ne!(a, b);
		fs::write(tmp.path().join("p/host.luau"), "x").unwrap();
		let c = fingerprint(&roots);
		assert_ne!(b, c);
		assert_eq!(c, fingerprint(&roots));
	}

	#[test]
	fn version_control_changes_are_not_edits() {
		let tmp = tempfile::tempdir().unwrap();
		let roots = vec![tmp.path().to_path_buf()];
		fs::create_dir(tmp.path().join(".git")).unwrap();
		let before = fingerprint(&roots);
		fs::write(tmp.path().join(".git/index.lock"), "x").unwrap();
		assert_eq!(before, fingerprint(&roots), "the poll ignores .git");
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		{
			let mut dirs = Vec::new();
			subdirs(tmp.path(), 0, &mut dirs);
			assert_eq!(dirs, [tmp.path().to_path_buf()], "no watch inside .git");
		}
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		{
			use stencil_os::watch::Event;

			let lock = tmp.path().join(".git/index.lock");
			assert!(!edits(&[Event::Dir(tmp.path().join(".git")), Event::File(lock)]));
			assert!(edits(&[
				Event::Dir(tmp.path().join(".git")),
				Event::Dir(tmp.path().to_path_buf()),
			]));
		}
	}
}

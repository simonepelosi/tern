//! The file browser behind Go to directory and Insert path.
//!
//! A directory's children for classic `/` navigation, and a bounded background
//! walk of the tree under it for instant fuzzy matching. Both read folders with
//! [`stencil_files::listing::read`] (no `stat` per entry; a symlink to a
//! folder counts as a folder) and list them in Files' order
//! ([`sort_entries`]).
//!
//! The walk runs breadth-first on a worker thread, [`MAX_ENTRIES`] entries
//! and [`MAX_DEPTH`] levels at most, skipping hidden entries, `.git` and
//! whatever git ignores ([`stencil_vcs::git::Excludes`] of the repository
//! holding the root; outside a git repository nothing is ignored, as in
//! git). It sends [`Batch`]es and wakes the window after each; dropping the
//! [`Walk`] (or starting another) stops it at the next directory.
//!
//! [`insert_text`] is the one rule for typing paths at a prompt (Insert
//! path, Files and file drops).
//!
//! The tree is on this machine or on a remote host ([`Source`]): a remote
//! pane's browser asks its host's daemon for the same children and walk
//! ([`crate::daemon::client::Client::list_dir`], which runs this module
//! there), so both arrive as a [`Listing`] drained the same way.

use std::{
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering as AtomicOrdering},
	},
};

use flume::{Receiver, Sender};
use stencil_files::listing::Flags;
use stencil_thread::Wake;

/// Most entries a walk collects.
pub const MAX_ENTRIES: usize = 20_000;
/// Deepest level a walk descends to below its root.
pub const MAX_DEPTH: usize = 10;
/// Entries per batch sent to the window.
#[cfg(native)]
const BATCH: usize = 512;

/// A file or directory below a browsed directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
	/// Its path relative to the browsed directory, `/`-separated.
	pub rel: String,
	/// A directory (following symlinks).
	pub dir: bool,
}

impl Entry {
	/// Its last component.
	pub fn name(&self) -> &str {
		self.rel.rsplit('/').next().unwrap_or(&self.rel)
	}

	/// Its path, listed below `dir`, spelled as `dir`'s host does.
	pub fn under(&self, dir: &Path) -> PathBuf {
		stencil_files::proto::join(dir, self.rel.as_bytes())
	}
}

/// Sorts `entries` into Files' order ([`stencil_files::sort::order`]:
/// directories first, then names naturally, case-insensitively); listings
/// arriving in pieces are re-sorted with it.
pub fn sort_entries(entries: &mut [Entry]) {
	entries
		.sort_by(|a, b| stencil_files::sort::order(a.dir, a.rel.as_bytes(), b.dir, b.rel.as_bytes()));
}

/// `dir`'s children (directories only with `dirs_only`), hidden ones only
/// with `hidden`, directories first. Ignored ones are listed too: `/`
/// navigation goes anywhere.
pub fn children(dir: &Path, dirs_only: bool, hidden: bool) -> Vec<Entry> {
	let Ok(listing) = read(dir, b"", &mut |_, _| false) else {
		return Vec::new();
	};
	listing
		.iter()
		.filter(|e| (hidden || !e.flags.has(Flags::HIDDEN)) && (e.kind.is_dir() || !dirs_only))
		.map(|e| Entry { rel: String::from_utf8_lossy(e.name).into_owned(), dir: e.kind.is_dir() })
		.collect()
}

/// Folder `dir` (`rel` below the walked root) as
/// [`stencil_files::listing::read`] lists it, `ignored` answering git's
/// excludes.
#[cfg(native)]
fn read(
	dir: &Path,
	rel: &[u8],
	ignored: &mut dyn FnMut(&[u8], bool) -> bool,
) -> std::io::Result<stencil_files::listing::Listing> {
	stencil_files::listing::read(dir, rel, false, ignored)
}

/// A browser tab has no filesystem to read.
#[cfg(wasm)]
fn read(
	_dir: &Path,
	_rel: &[u8],
	_ignored: &mut dyn FnMut(&[u8], bool) -> bool,
) -> std::io::Result<stencil_files::listing::Listing> {
	Err(std::io::ErrorKind::Unsupported.into())
}

/// Git's excludes for one walk: the matcher of the git repository holding
/// the root and the root's path in it (`/`-terminated, empty at the top).
#[cfg(native)]
struct Ignores {
	/// The matcher and the root's prefix; `None` outside a git repository
	/// (nothing is ignored there).
	repo: Option<(stencil_vcs::git::Excludes, Vec<u8>)>,
	/// Scratch for the repository-relative path.
	path: Vec<u8>,
}

#[cfg(native)]
impl Ignores {
	/// The excludes of the repository holding `root`, discovered once.
	fn of(root: &Path) -> Self {
		let repo = std::path::absolute(root).ok().and_then(|root| {
			let Ok(Some(stencil_vcs::Repo::Git(git))) = stencil_vcs::detect(&root) else {
				return None;
			};
			let mut prefix = stencil_files::proto::rel_of(git.root(), &root)?;
			if !prefix.is_empty() {
				prefix.push(b'/');
			}
			Some((git.excludes().ok()?, prefix))
		});
		Self { repo, path: Vec::new() }
	}

	/// Whether `rel` (below the root, `/`-separated; a directory with
	/// `dir`) is ignored.
	fn is_ignored(&mut self, rel: &[u8], dir: bool) -> bool {
		let Some((excludes, prefix)) = &mut self.repo else {
			return false;
		};
		self.path.clear();
		self.path.extend_from_slice(prefix);
		self.path.extend_from_slice(rel);
		excludes.is_ignored(&self.path, dir)
	}
}

/// What a walk sends.
#[derive(Debug)]
pub enum Batch {
	/// More entries.
	Entries(Vec<Entry>),
	/// It finished (all walked, or a bound reached).
	Done,
}

/// A walk in progress; dropping it stops the worker.
#[derive(Debug)]
pub struct Walk {
	/// The browsed directory.
	pub root: PathBuf,
	/// Batches from the worker.
	rx:       Receiver<Batch>,
	/// Tells the worker to stop.
	stop:     Arc<AtomicBool>,
}

impl Walk {
	/// Starts walking `root` (directories only with `dirs_only`); `wake`
	/// wakes the window after each batch. Without a worker thread (a browser
	/// tab has no filesystem to walk) the walk is done at once, empty.
	pub fn start(root: PathBuf, dirs_only: bool, wake: Wake) -> Self {
		let (tx, rx) = flume::unbounded();
		let stop = Arc::new(AtomicBool::new(false));
		if !spawn(&root, dirs_only, &stop, &tx, wake) {
			let _ = tx.send(Batch::Done);
		}
		Self { root, rx, stop }
	}

	/// Waits for the worker's next batch (the session daemon forwards a
	/// walk to a window this way); `None` once the worker is gone.
	pub fn recv(&self) -> Option<Batch> {
		self.rx.recv().ok()
	}

	/// Takes what the worker sent so far: new entries, and whether it is
	/// done.
	pub fn drain(&self) -> (Vec<Entry>, bool) {
		let mut out = Vec::new();
		let mut done = false;
		while let Ok(batch) = self.rx.try_recv() {
			match batch {
				Batch::Entries(entries) => out.extend(entries),
				Batch::Done => done = true,
			}
		}
		(out, done)
	}
}

impl Drop for Walk {
	fn drop(&mut self) {
		self.stop.store(true, AtomicOrdering::Relaxed);
	}
}

/// Where a browsed tree lives.
#[derive(Clone, Debug, Default)]
pub enum Source {
	/// This machine's filesystem.
	#[default]
	Local,
	/// A remote host, through its daemon's client.
	Remote(crate::daemon::client::Client),
}

impl Source {
	/// Lists `dir`'s children (directories only with `dirs_only`, hidden
	/// ones only with `hidden`), as [`children`] does; a remote listing
	/// wakes the window through its client.
	pub fn children(&self, dir: &Path, dirs_only: bool, hidden: bool) -> Listing {
		match self {
			Self::Local => Listing::Ready(Some(children(dir, dirs_only, hidden))),
			Self::Remote(client) => {
				let depth = crate::daemon::client::Depth::Children { hidden };
				Listing::Remote(client.list_dir(&dir.to_string_lossy(), depth, dirs_only))
			},
		}
	}

	/// Walks the tree under `root` in the background, as [`Walk`] does.
	pub fn walk(&self, root: &Path, dirs_only: bool, wake: Wake) -> Listing {
		match self {
			Self::Local => Listing::Walk(Walk::start(root.to_path_buf(), dirs_only, wake)),
			Self::Remote(client) => {
				let depth = crate::daemon::client::Depth::Tree;
				Listing::Remote(client.list_dir(&root.to_string_lossy(), depth, dirs_only))
			},
		}
	}

	/// The home directory: this user's, or `~` for the remote user's (its
	/// daemon expands it; the listing's [`Listing::root`] names it).
	pub fn home(&self) -> PathBuf {
		match self {
			Self::Local => crate::session::home_dir(),
			Self::Remote(_) => PathBuf::from("~"),
		}
	}
}

/// Entries of a [`Source`] arriving; dropping it stops the work.
#[derive(Debug)]
pub enum Listing {
	/// Listed at once (local children); taken by the first drain.
	Ready(Option<Vec<Entry>>),
	/// A local walk.
	Walk(Walk),
	/// A remote listing or walk.
	Remote(crate::daemon::client::Listing),
}

impl Listing {
	/// Takes the entries that arrived since the last call, and whether the
	/// listing is complete.
	pub fn drain(&mut self) -> (Vec<Entry>, bool) {
		match self {
			Self::Ready(entries) => (entries.take().unwrap_or_default(), true),
			Self::Walk(walk) => walk.drain(),
			Self::Remote(listing) => listing.drain(),
		}
	}

	/// The absolute directory listed, once known (a remote `~` resolves
	/// here); `None` for local listings, which list what they were given.
	pub fn root(&self) -> Option<PathBuf> {
		match self {
			Self::Ready(_) | Self::Walk(_) => None,
			Self::Remote(listing) => listing.root().map(PathBuf::from),
		}
	}

	/// Why a remote listing failed.
	pub fn error(&self) -> Option<String> {
		match self {
			Self::Ready(_) | Self::Walk(_) => None,
			Self::Remote(listing) => listing.error(),
		}
	}
}

/// Starts the walk's worker thread; false when there is none (a browser
/// tab has no filesystem to walk).
#[cfg(native)]
fn spawn(
	root: &Path,
	dirs_only: bool,
	stop: &Arc<AtomicBool>,
	tx: &Sender<Batch>,
	wake: Wake,
) -> bool {
	let worker = (root.to_path_buf(), Arc::clone(stop), tx.clone());
	stencil_thread::Builder::new("tern-walk", stencil_thread::Qos::User)
		.spawn(move || {
			let (root, stop, tx) = worker;
			run(&root, dirs_only, &stop, &tx, &wake);
		})
		.inspect_err(|error| {
			tracing::error!(error = %error, "cannot start directory walk worker");
		})
		.is_ok()
}

/// A browser tab has no filesystem to walk.
#[cfg(wasm)]
fn spawn(
	_root: &Path,
	_dirs_only: bool,
	_stop: &Arc<AtomicBool>,
	_tx: &Sender<Batch>,
	_wake: Wake,
) -> bool {
	false
}

/// The worker: breadth-first from `root`, batches to `tx`; git's excludes
/// of the repository holding `root` keep ignored entries out and ignored
/// folders unwalked.
#[cfg(native)]
fn run(root: &Path, dirs_only: bool, stop: &AtomicBool, tx: &Sender<Batch>, wake: &Wake) {
	let _span = tracing::debug_span!("directory_walk", path = %root.display()).entered();
	let send = |batch: Batch| {
		let sent = tx.send(batch).is_ok();
		wake.wake();
		sent
	};
	let mut ignores = Ignores::of(root);
	let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), Vec::new(), 0_usize)]);
	let mut batch = Vec::new();
	let mut count = 0;
	while let Some((dir, rel, depth)) = queue.pop_front() {
		if stop.load(AtomicOrdering::Relaxed) {
			return;
		}
		let listing = match read(&dir, &rel, &mut |path, is_dir| ignores.is_ignored(path, is_dir)) {
			Ok(listing) => listing,
			Err(error) => {
				tracing::debug!(path = %dir.display(), error = %error, "cannot walk directory");
				continue;
			},
		};
		for entry in listing.iter() {
			let is_dir = entry.kind.is_dir();
			let skip = entry.flags.has(Flags::HIDDEN) || entry.flags.has(Flags::IGNORED);
			if skip || (dirs_only && !is_dir) {
				continue;
			}
			let mut path = Vec::with_capacity(rel.len() + 1 + entry.name.len());
			path.extend_from_slice(&rel);
			if !path.is_empty() {
				path.push(b'/');
			}
			path.extend_from_slice(entry.name);
			let text = String::from_utf8_lossy(&path).into_owned();
			if is_dir && depth + 1 < MAX_DEPTH {
				let name = stencil_os::path::from_bytes(entry.name);
				queue.push_back((dir.join(name), path, depth + 1));
			}
			batch.push(Entry { rel: text, dir: is_dir });
			count += 1;
			if count >= MAX_ENTRIES {
				send(Batch::Entries(std::mem::take(&mut batch)));
				send(Batch::Done);
				return;
			}
			if batch.len() >= BATCH && !send(Batch::Entries(std::mem::take(&mut batch))) {
				return;
			}
		}
	}
	if !batch.is_empty() {
		send(Batch::Entries(batch));
	}
	send(Batch::Done);
}

/// `path` quoted for a POSIX shell when it needs it (`'it'\''s'`), `~/`
/// kept outside the quotes so the shell still expands it.
pub fn shell_quote(path: &str) -> String {
	let (home, rest) = path
		.strip_prefix("~/")
		.map_or(("", path), |rest| ("~/", rest));
	format!("{home}{}", quote(rest))
}

/// `word` quoted for a POSIX shell when it needs it, as Python's
/// `shlex.quote`: left alone when it is all letters, digits and
/// `@%+=:,./_-`, else single-quoted (`'it'\''s'`).
pub fn quote(word: &str) -> String {
	let plain = !word.is_empty()
		&& word
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c));
	if plain {
		word.to_owned()
	} else {
		format!("'{}'", word.replace('\'', r"'\''"))
	}
}

/// `words` as one command line for a shell: a single word as it is (`--
/// 'make -j8 | tee log'`), several [`quote`]d where they need it. `tern new
/// -- COMMAND…` and `tern -e COMMAND…` take their commands this way.
pub fn command_line(words: &[String]) -> Option<String> {
	match words {
		[] => None,
		[one] => Some(one.clone()),
		_ => Some(words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")),
	}
}

/// The text that types `targets` at a shell prompt in `cwd`: each path
/// relative to `cwd` when inside it (`.` for `cwd` itself), else
/// `~`-abbreviated, [`shell_quote`]d, space-separated.
pub fn insert_text(cwd: &Path, targets: &[PathBuf]) -> String {
	let mut out = String::new();
	for target in targets {
		let text = match target.strip_prefix(cwd) {
			Ok(rel) if rel.is_empty() => String::from("."),
			Ok(rel) => rel.to_string_lossy().into_owned(),
			Err(_) => crate::session::display_path(target),
		};
		if !out.is_empty() {
			out.push(' ');
		}
		out.push_str(&shell_quote(&text));
	}
	out
}

/// `targets` as a macOS terminal types dropped files: absolute (relative ones
/// joined onto `cwd`, see [`crate::pathlink::join`]), backslash-escaped,
/// space-separated.
pub fn attach_text(cwd: &Path, targets: &[PathBuf]) -> String {
	let mut out = String::new();
	for target in targets {
		if !out.is_empty() {
			out.push(' ');
		}
		for c in crate::pathlink::join(cwd, target).to_string_lossy().chars() {
			if matches!(
				c,
				' ' | '\t'
					| '\\'
					| '\''
					| '"'
					| '('
					| ')'
					| '['
					| ']'
					| '{'
					| '}'
					| '&'
					| ';'
					| '<'
					| '>'
					| '|'
					| '?'
					| '*'
					| '!'
					| '$'
					| '`'
			) {
				out.push('\\');
			}
			out.push(c);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn attached_paths_are_absolute_and_backslash_escaped() {
		let cwd = Path::new("/w/My Stuff");
		let targets = [
			PathBuf::from("/Users/me/My Photos/shot 1.png"),
			PathBuf::from("it's \"$HOME\".jpg"),
			PathBuf::from("/a/(b)&c.png"),
		];
		assert_eq!(
			attach_text(cwd, &targets),
			r#"/Users/me/My\ Photos/shot\ 1.png /w/My\ Stuff/it\'s\ \"\$HOME\".jpg /a/\(b\)\&c.png"#
		);
		assert_eq!(attach_text(cwd, &[]), "");
		// A remote Windows host's copy (an upload's) is absolute on a Mac too.
		let cwd = Path::new(r"C:\Users\me\proj");
		let copy = PathBuf::from(r"C:\Users\me/.cache/tern/attachments/00ab/a b.png");
		assert_eq!(attach_text(cwd, &[copy]), r"C:\\Users\\me/.cache/tern/attachments/00ab/a\ b.png");
	}

	#[test]
	fn inserted_paths_are_relative_inside_the_cwd_and_tilde_outside() {
		let cwd = Path::new("/nowhere/work");
		let home = crate::session::home_dir();
		let targets = [
			cwd.join("src/main.rs"),
			cwd.to_path_buf(),
			cwd.join("my notes.txt"),
			home.join("Docs/it's.md"),
		];
		assert_eq!(insert_text(cwd, &targets), r"src/main.rs . 'my notes.txt' ~/'Docs/it'\''s.md'");
		assert_eq!(insert_text(cwd, &[PathBuf::from("/nowhere/workshop")]), "/nowhere/workshop");
		assert_eq!(insert_text(cwd, &[]), "");
	}

	#[test]
	fn walks_skip_what_git_ignores_only_inside_a_repository() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		for folder in ["repo/src", "repo/target", "repo/.hidden", "loose/build"] {
			std::fs::create_dir_all(root.join(folder)).unwrap();
		}
		let files =
			["repo/src/a.rs", "repo/target/out", "repo/x.log", "loose/build/b", "loose/x.log"];
		for file in files {
			std::fs::write(root.join(file), "").unwrap();
		}
		std::fs::write(root.join("repo/.gitignore"), "target/\n*.log\n").unwrap();
		std::fs::write(root.join("loose/.gitignore"), "build/\n*.log\n").unwrap();
		let git = std::process::Command::new("git")
			.args(["init", "-q"])
			.current_dir(root.join("repo"))
			.status();
		assert!(git.unwrap().success());
		let walk = |path: &Path| {
			let walk = Walk::start(path.to_path_buf(), false, Wake::Noop);
			let mut out = Vec::new();
			while let Some(Batch::Entries(entries)) = walk.recv() {
				out.extend(entries.into_iter().map(|e| e.rel));
			}
			out
		};
		assert_eq!(walk(&root.join("repo")), ["src", "src/a.rs"]);
		assert_eq!(walk(&root.join("repo/src")), ["a.rs"]);
		// Outside a repository a stray `.gitignore` ignores nothing.
		assert_eq!(walk(&root.join("loose")), ["build", "x.log", "build/b"]);
	}

	#[test]
	fn children_list_folders_first_in_natural_order() {
		let dir = tempfile::tempdir().unwrap();
		for name in ["file10", "file2", "B", "a"] {
			std::fs::write(dir.path().join(name), "").unwrap();
		}
		std::fs::create_dir(dir.path().join("zdir")).unwrap();
		std::fs::write(dir.path().join(".dot"), "").unwrap();
		let names = |hidden| -> Vec<String> {
			children(dir.path(), false, hidden)
				.into_iter()
				.map(|e| e.rel)
				.collect()
		};
		assert_eq!(names(false), ["zdir", "a", "B", "file2", "file10"]);
		assert_eq!(names(true)[1], ".dot");
		let dirs: Vec<_> = children(dir.path(), true, false)
			.into_iter()
			.map(|e| e.rel)
			.collect();
		assert_eq!(dirs, ["zdir"]);
	}

	#[test]
	fn a_single_command_word_runs_as_the_shell_line_it_is() {
		let words = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
		assert_eq!(
			command_line(&words(&["make -j8 | tee log"])).as_deref(),
			Some("make -j8 | tee log")
		);
		assert_eq!(command_line(&words(&["echo", "a b", ""])).as_deref(), Some("echo 'a b' ''"));
		assert_eq!(command_line(&[]), None);
	}

	#[test]
	fn paths_are_quoted_only_when_the_shell_needs_it() {
		assert_eq!(shell_quote("src/main.rs"), "src/main.rs");
		assert_eq!(shell_quote("~/My Docs/a.txt"), "~/'My Docs/a.txt'");
		assert_eq!(shell_quote("it's"), r"'it'\''s'");
	}
}

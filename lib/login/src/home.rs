//! A private, empty home for the programs of a headless session (a shot's
//! scenario, `serve`, a test's session).
//!
//! While one is [`enter`]ed, the environment [`crate::env::pane`] builds
//! has it as `HOME`, so no program
//! sees the user's (a git identity, a kube context, tools' settings), no
//! shell reads the user's startup files (a prompt theme's clock and load
//! average, async git segments) or shares a history, and temporary files go
//! to its `tmp` (`TMPDIR`), which no other session sees.
//!
//! Each [`Home::new`] makes a fresh one in the system's temporary directory,
//! named after the process with a random part, mode 0700; dropping it
//! removes it. `ZDOTDIR` and the XDG base directories this process may have
//! point inside it too. It holds only startup files that keep no history,
//! each shell's integration (`lib/term/shell`) loading as before: zsh's
//! `.zshrc` and bash's `.bash_profile` and `.bashrc` unset `HISTFILE` (and
//! the `.zshrc` and `.bashrc` set a prompt that names only the directory, the
//! same on every machine), fish's
//! `config.fish` turns on private mode, PowerShell's profile saves no
//! history, xonsh's `rc.xsh` keeps it in memory (the `dummy` backend), and
//! nushell's are empty (present, so none offers to write defaults); its
//! history stays inside.
//!
//! Which home is current ([`current`]): the one the asking thread entered,
//! else the one the process entered last that still lives, else none (a
//! window's programs, which keep the user's home).

use std::{
	cell::RefCell,
	hash::{BuildHasher as _, RandomState},
	io,
	path::{Path, PathBuf},
	sync::{Arc, Weak},
};

use parking_lot::Mutex;

/// The startup files a home holds, relative to it, and their text. zsh's
/// and bash's prompts name only the directory: the system's defaults
/// (macOS's `/etc/zshrc`) name the user and the machine, which would differ
/// from one machine's shots to the next.
const FILES: [(&str, &str); 8] = [
	(".zshrc", "unset HISTFILE\nPS1='%1~ %# '\n"),
	(".bash_profile", "unset HISTFILE\n"),
	(".bashrc", "unset HISTFILE\nPS1='\\W \\$ '\n"),
	(".config/fish/config.fish", "set -g fish_private_mode 1\n"),
	(".config/nushell/env.nu", ""),
	(".config/nushell/config.nu", ""),
	(
		".config/powershell/profile.ps1",
		"if (Get-Command Set-PSReadLineOption -ErrorAction Ignore) { Set-PSReadLineOption \
		 -HistorySaveStyle SaveNothing }\n",
	),
	(".config/xonsh/rc.xsh", "$XONSH_HISTORY_BACKEND = 'dummy'\n"),
];

/// The temporary directory inside a home (`TMPDIR`).
const TMP: &str = "tmp";

/// The home the process [`enter`]ed last.
static LAST: Mutex<Weak<Home>> = Mutex::new(Weak::new());

/// How many removed homes [`REMOVED`] remembers.
const REMEMBERED: usize = 16;

/// The directories of the homes this process removed last. A program
/// killed a moment before its home went can still be writing as it dies
/// (an interpreter making its cache), which makes the directory again:
/// each is removed once more when the next home is made or dropped
/// ([`sweep`]).
static REMOVED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Removes the [`REMOVED`] directories that exist again.
fn sweep() {
	for dir in REMOVED.lock().iter() {
		if dir.exists() {
			unlock(dir);
			let _ = std::fs::remove_dir_all(dir);
		}
	}
}

thread_local! {
	/// The home this thread [`enter`]ed.
	static ENTERED: RefCell<Weak<Home>> = const { RefCell::new(Weak::new()) };
}

/// A private home: a directory of its own, removed when dropped.
#[derive(Debug)]
pub struct Home {
	/// The directory.
	dir:  PathBuf,
	/// Whether the directory outlives this value ([`Home::at`]).
	kept: bool,
}

impl Home {
	/// Makes a fresh, empty home: [`FILES`] and an empty `tmp`.
	///
	/// # Errors
	/// When the directory or a file in it cannot be made.
	pub fn new() -> io::Result<Self> {
		sweep();
		let id = std::process::id();
		let random = RandomState::new().hash_one(id);
		let dir = std::env::temp_dir().join(format!("stencil-home-{id}-{random:016x}"));
		stencil_os::fs::private_dirs().create(&dir)?;
		// Removed again should a step below fail.
		let mut home = Self { dir, kept: false };
		// The temporary directory is reached through a symlink on macOS
		// (`/var`): what keys files by their resolved path (file blocks) must
		// find them under the prefix `HOME` has, to show them as `~/…`.
		home.dir = home.dir.canonicalize()?;
		stencil_os::fs::private_dirs().create(home.tmp())?;
		for (relative, text) in FILES {
			let path = home.dir.join(relative);
			if let Some(parent) = path.parent() {
				stencil_os::fs::private_dirs()
					.recursive(true)
					.create(parent)?;
			}
			std::fs::write(&path, text)?;
		}
		Ok(home)
	}

	/// The home already at `dir`, which stays when this drops: the demo
	/// computer's, on a device whose app has no home of its own to show.
	///
	/// # Errors
	/// When `dir` or its temporary directory cannot be made or resolved.
	pub fn at(dir: &Path) -> io::Result<Self> {
		let home = Self { dir: dir.canonicalize()?, kept: true };
		stencil_os::fs::private_dirs()
			.recursive(true)
			.create(home.tmp())?;
		Ok(home)
	}

	/// The directory: `HOME`.
	pub fn path(&self) -> &Path {
		&self.dir
	}

	/// Whether the directory stays when this drops ([`Home::at`]).
	pub const fn is_kept(&self) -> bool {
		self.kept
	}

	/// Its temporary directory: `TMPDIR`.
	pub fn tmp(&self) -> PathBuf {
		self.dir.join(TMP)
	}

	/// Points `env` at this home: `HOME`, `TMPDIR`, `ZDOTDIR` and the XDG
	/// base directories, each replacing any value it had.
	///
	/// Python writes no bytecode cache (`PYTHONDONTWRITEBYTECODE`): one under
	/// a home that lives as long as its session is never read again, and the
	/// system's Python on macOS writes its as it starts, which a notebook
	/// kernel stopped off the UI thread can still be doing when the home is
	/// removed.
	pub fn apply(&self, env: &mut Vec<(String, String)>) {
		let path = |relative: &str| self.dir.join(relative).to_string_lossy().into_owned();
		let home = self.dir.to_string_lossy().into_owned();
		let vars = [
			("HOME", home.clone()),
			("ZDOTDIR", home),
			("TMPDIR", path(TMP)),
			("XDG_CONFIG_HOME", path(".config")),
			("XDG_DATA_HOME", path(".local/share")),
			("XDG_STATE_HOME", path(".local/state")),
			("XDG_CACHE_HOME", path(".cache")),
			("PYTHONDONTWRITEBYTECODE", String::from("1")),
		];
		for (key, value) in vars {
			match env.iter_mut().find(|(existing, _)| existing == key) {
				Some(entry) => entry.1 = value,
				None => env.push((key.to_owned(), value)),
			}
		}
	}
}

impl Drop for Home {
	fn drop(&mut self) {
		/// How many times removal is tried, [`PAUSE`] apart.
		const TRIES: u32 = 10;
		/// The wait before another try.
		const PAUSE: std::time::Duration = std::time::Duration::from_millis(25);
		if self.kept {
			return;
		}
		sweep();
		{
			let mut removed = REMOVED.lock();
			if removed.len() == REMEMBERED {
				removed.remove(0);
			}
			removed.push(self.dir.clone());
		}
		let mut failed = None;
		for attempt in 0..TRIES {
			match std::fs::remove_dir_all(&self.dir) {
				Ok(()) => return,
				Err(error) if error.kind() == io::ErrorKind::NotFound => return,
				Err(error) => failed = Some(error),
			}
			// A program hung up on a moment ago may still write as it ends
			// (the directory fills again under the removal), and a fixture
			// may have left directories nobody can enter: those are opened
			// up, the rest takes another try.
			unlock(&self.dir);
			if attempt + 1 < TRIES {
				std::thread::sleep(PAUSE);
			}
		}
		if let Some(error) = failed {
			tracing::warn!(%error, path = %self.dir.display(), "cannot remove a private home");
		}
	}
}

/// Gives the owner read, write and search on `dir` and every directory
/// below it (symlinks are not followed), as far as it can.
fn unlock(dir: &Path) {
	use std::os::unix::fs::PermissionsExt as _;

	let Ok(meta) = std::fs::symlink_metadata(dir) else {
		return;
	};
	if !meta.is_dir() {
		return;
	}
	let mut permissions = meta.permissions();
	permissions.set_mode(permissions.mode() | 0o700);
	if std::fs::set_permissions(dir, permissions).is_err() {
		return;
	}
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		unlock(&entry.path());
	}
}

/// Makes `home` current ([`current`]) for this thread, and for the process
/// until another is entered; it stops being so when it drops.
pub fn enter(home: &Arc<Home>) {
	let weak = Arc::downgrade(home);
	ENTERED.with(|entered| *entered.borrow_mut() = weak.clone());
	*LAST.lock() = weak;
}

/// The home programs started now run in ([module docs](self)); `None`
/// keeps the user's.
pub fn current() -> Option<Arc<Home>> {
	ENTERED
		.with(|entered| entered.borrow().upgrade())
		.or_else(|| LAST.lock().upgrade())
}

//! The UI-free git core of Tern's git blocks, through the `git` executable.
//!
//! Reading snapshots, diffs and files (`read`, `diff`; `ovnfs` reads a
//! repository's ovnfs checkouts as worktrees), mutating the repository
//! ([`ops`], `lines`), laying out the commit graph ([`graph`]), the undo
//! journal ([`undo`]), the on-disk snapshot cache (`cache`) and the
//! background worker that runs all of it off the UI thread (`worker`).
//!
//! Every call runs `git -C <root> …` with `LC_ALL=C`, prompts disabled
//! (`GIT_TERMINAL_PROMPT=0`: a missing credential fails instead of hanging)
//! and the identity, SSH and signing settings of [`GitConfig`].
//!
//! Revision resolution, the patch text of commits and commit ranges (UTF-8
//! repositories), and applying UTF-8 line-staging patches go through gitoxide
//! via [`stencil_vcs`] ([`Repo::vcs`]). Staged/unstaged patches,
//! whole-worktree status, history walks, ref listing and every other mutation
//! and network operation stay on the executable (the configured program,
//! identity and signing apply there).
//!
//! Jujutsu: a colocated jj workspace opens like any git worktree and reports
//! [`VcsKind::JjColocated`]; a pure jj workspace (no git checkout at its root)
//! is refused with [`GitError::PureJj`] — Tern drives git and does not write
//! jj's store.

// Settings structs give each field's default after `=` (`#[settings]`).
#![feature(default_field_values)]

pub mod actions;
pub mod ai;
pub mod ai_stage;
pub mod asset;
pub mod avatars;
pub mod blame;
#[cfg(native)]
pub mod builtin;
#[cfg(native)]
pub mod cache;
pub mod diagnostics;
pub mod diff;
#[cfg(native)]
pub mod fastforward;
#[cfg(desktop)]
pub mod fixture;
pub mod forge;
pub mod formatting;
pub mod graph;
mod i18n;
#[cfg(native)]
pub mod lines;
pub mod merge;
pub mod model;
pub mod notes;
#[cfg(desktop)]
pub mod omp;
pub mod ops;
#[cfg(native)]
mod ovnfs;
#[cfg(native)]
pub mod read;
pub mod rebase;
pub mod refs;
pub mod repo;
pub mod repos;
#[cfg(native)]
mod run;
pub mod settings;
#[cfg(native)]
pub mod stream;
pub mod undo;
mod wire;
pub mod worker;

use std::{
	io,
	path::{Component, Path, PathBuf},
};

#[cfg(native)]
pub use run::{base_command, discover, run};
#[cfg(native)]
pub(crate) use run::{output, redact};
use serde::{Deserialize, Serialize};
use stencil_i18n::tr;

/// Whether this build runs git in process.
///
/// That is its own repositories with the `git` executable, worker threads,
/// omp and avatar fetches. A browser tab and iOS start no programs; their
/// repositories run on an attached host, which may be in the app itself and
/// run them on [`builtin`].
pub const IN_PROCESS: bool = cfg!(desktop);

/// A failed git call or repository operation.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
	/// The executable could not be started.
	#[error("{}", spawn_error(.program, .source))]
	Spawn {
		/// The program.
		program: String,
		/// Why.
		source:  std::io::Error,
	},
	/// Non-zero exit; the message is git's stderr (or stdout when stderr is
	/// empty), trimmed.
	#[error("{message}")]
	Failed {
		/// The arguments, for logs.
		args:    String,
		/// Exit code (`None` when killed by a signal).
		code:    Option<i32>,
		/// Trimmed stderr/stdout.
		message: String,
	},
	/// The path is not inside a worktree.
	#[error("{}", not_repo(.path, .detail.as_deref()))]
	NotRepo {
		/// The directory looked up from.
		path:   PathBuf,
		/// What git added to its "not a git repository" (why it stopped
		/// looking).
		detail: Option<String>,
	},
	/// git found the repository holding the path but refuses to open it (an
	/// owner it does not trust, a repository extension it does not know, a
	/// directory it cannot enter).
	#[error("{}", refused_error(.path, .why))]
	Refused {
		/// The directory looked up from.
		path: PathBuf,
		/// git's reason, on one line.
		why:  String,
	},
	/// A filesystem error outside git.
	#[error("{0}")]
	Io(#[from] std::io::Error),
	/// Input rejected before running git (an empty branch name, …).
	#[error("{0}")]
	Invalid(String),
	/// A Jujutsu workspace with no colocated git checkout.
	#[error("{}", pure_jj(.0))]
	PureJj(PathBuf),
	/// No git on `PATH` runs (each one tried, and why).
	#[error("{0}")]
	NoGit(String),
	/// An in-process (gitoxide) read or patch application failed.
	#[error("{0}")]
	Vcs(#[from] stencil_vcs::Error),
}

impl GitError {
	/// When git refused the repository for dubious ownership (`safe.directory`),
	/// returns the directory path git named (or the looked-up path as fallback).
	pub fn untrusted_path(&self) -> Option<PathBuf> {
		match self {
			Self::Refused { path, why } => {
				crate::model::detect_untrusted_repo(why, path).map(|info| info.path)
			},
			Self::Failed { message, .. } => crate::model::parse_dubious_ownership_path(message),
			_ => None,
		}
	}
}

fn spawn_error(program: &str, source: &std::io::Error) -> String {
	tr!("error.spawn", program = program, source = stencil_i18n::Arg::display(source))
}

fn refused_error(path: &std::path::Path, why: &str) -> String {
	tr!("error.refused", path = stencil_i18n::Arg::display(&path.display()), reason = why)
}

fn not_repo(path: &std::path::Path, detail: Option<&str>) -> String {
	let path = path.to_string_lossy();
	if let Some(detail) = detail {
		tr!("error.not-repo-detail", path = path, detail = detail)
	} else {
		tr!("error.not-repo", path = path)
	}
}

fn pure_jj(path: &std::path::Path) -> String {
	tr!("error.pure-jj", path = stencil_i18n::Arg::display(&path.display()))
}

/// Which version control owns a [`Repo`]'s worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcsKind {
	/// Plain git.
	Git,
	/// git colocated with a Jujutsu workspace at the same root: git reads and
	/// writes are safe, and jj imports them on its next command.
	JjColocated,
}

/// A commit identity (Preferences › Profiles).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
	/// `user.name`.
	pub name:  String,
	/// `user.email`.
	pub email: String,
}

/// How git reaches SSH remotes (Preferences › SSH).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ssh {
	/// Use the system agent and `~/.ssh/config` (git's default).
	pub use_agent:   bool,
	/// Private key for `ssh -i` when not using the agent.
	pub private_key: String,
}

/// Text encoding of blobs in diffs and the file view (Preferences ›
/// Encoding, or a per-file override in the diff toolbar).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Encoding {
	/// UTF-8 (invalid bytes become U+FFFD).
	#[default]
	Utf8,
	/// ISO-8859-1: every byte is the code point of the same value.
	Latin1,
	/// Windows-1252 (CP1252).
	Windows1252,
	/// UTF-16 Little Endian.
	Utf16Le,
	/// UTF-16 Big Endian.
	Utf16Be,
}

impl Encoding {
	/// Every supported encoding in toolbar menu order.
	pub const ALL: [Self; 5] =
		[Self::Utf8, Self::Latin1, Self::Windows1252, Self::Utf16Le, Self::Utf16Be];

	/// Display label for toolbars and menus.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Utf8 => "UTF-8",
			Self::Latin1 => "ISO-8859-1",
			Self::Windows1252 => "Windows-1252",
			Self::Utf16Le => "UTF-16 LE",
			Self::Utf16Be => "UTF-16 BE",
		}
	}

	/// Decodes `bytes`.
	pub fn decode(self, bytes: &[u8]) -> String {
		match self {
			Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
			Self::Latin1 => bytes.iter().map(|&b| char::from(b)).collect(),
			Self::Windows1252 => stencil_textbuf::encoding::WINDOWS_1252
				.decode(bytes)
				.0
				.into_owned(),
			Self::Utf16Le => stencil_textbuf::encoding::UTF_16LE
				.decode(bytes)
				.0
				.into_owned(),
			Self::Utf16Be => stencil_textbuf::encoding::UTF_16BE
				.decode(bytes)
				.0
				.into_owned(),
		}
	}
}

/// Settings every git call honors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConfig {
	/// The git executable (Preferences › Experimental), or
	/// `builtin::PROGRAM` for the one in this process.
	pub program:      String,
	/// Author and committer override for commits, tags and merges.
	pub identity:     Option<Identity>,
	/// SSH transport.
	pub ssh:          Ssh,
	/// `commit -S` by default.
	pub sign_commits: bool,
	/// `tag -s` by default.
	pub sign_tags:    bool,
	/// `gpg.program`.
	pub gpg_program:  String,
	/// `user.signingkey` (empty: git's default key).
	pub gpg_key:      String,
	/// Blob text encoding.
	pub encoding:     Encoding,
	/// Automatically stash dirty working-tree changes before pull, checkout,
	/// merge, rebase, cherry-pick, revert and squash, then pop them back.
	#[serde(default)]
	pub auto_stash:   bool,
}

impl GitConfig {
	/// These settings as another machine runs git with them: the identity,
	/// signing choices and encoding carry over; the executable, SSH key and
	/// GPG program are this machine's paths, so that host's own (`git` from
	/// its `PATH`, its SSH agent, `gpg`) run there.
	#[must_use]
	pub fn for_remote(&self) -> Self {
		let local = Self::default();
		Self {
			identity: self.identity.clone(),
			sign_commits: self.sign_commits,
			sign_tags: self.sign_tags,
			gpg_key: self.gpg_key.clone(),
			encoding: self.encoding,
			auto_stash: self.auto_stash,
			..local
		}
	}
}

impl Default for GitConfig {
	fn default() -> Self {
		Self {
			program:      String::from("git"),
			identity:     None,
			ssh:          Ssh { use_agent: true, private_key: String::new() },
			sign_commits: false,
			sign_tags:    false,
			gpg_program:  String::from("gpg"),
			gpg_key:      String::new(),
			encoding:     Encoding::Utf8,
			auto_stash:   false,
		}
	}
}

/// A worktree and the settings to run git in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repo {
	/// The worktree root (`git rev-parse --show-toplevel`).
	pub root:   PathBuf,
	/// Call settings.
	pub config: GitConfig,
}

impl Repo {
	/// The absolute path of worktree file `path` (repository-relative), to
	/// read or delete it.
	///
	/// Like git, never through a symlink: `path` may name one, but nothing
	/// beyond it is in the worktree.
	///
	/// # Errors
	/// [`io::ErrorKind::InvalidInput`] when `path` is empty, absolute or has a
	/// `.` or `..` part; [`io::ErrorKind::NotFound`] when a folder on the way
	/// is a symlink (git reports the files it had there as deleted).
	pub fn abs(&self, path: &str) -> io::Result<PathBuf> {
		let outside = |kind| {
			let root = self.root.display();
			let root = stencil_i18n::Arg::display(&root);
			io::Error::new(kind, tr!("error.path-outside", path = path, root = root))
		};
		let mut abs = self.root.clone();
		let mut parts = Path::new(path).components().peekable();
		// `components` skips every `.` part but a leading one.
		if parts.peek().is_none() || path.split(std::path::is_separator).any(|part| part == ".") {
			return Err(outside(io::ErrorKind::InvalidInput));
		}
		while let Some(part) = parts.next() {
			let Component::Normal(name) = part else {
				return Err(outside(io::ErrorKind::InvalidInput));
			};
			abs.push(name);
			// On Windows a later part can be a drive (`a/C:/b`), which `push`
			// jumps to.
			if !abs.starts_with(&self.root) {
				return Err(outside(io::ErrorKind::InvalidInput));
			}
			if parts.peek().is_some() && abs.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
				return Err(outside(io::ErrorKind::NotFound));
			}
		}
		Ok(abs)
	}
}

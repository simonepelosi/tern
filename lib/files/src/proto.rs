//! What a front end and the engine say to each other.
//!
//! [`Request`]s in, [`Event`]s out, the same whether the engine runs in-process
//! ([`crate::worker::Worker`]) or in a daemon on another host. Both encode
//! to `stencil.files` protobuf (`proto/files.proto`, the schema between
//! builds; `crate::pb` is its generated code) for the daemon's wire
//! ([`Request::encode`], [`Event::encode`]). The enums here are the API;
//! each converts to and from its message, and [`DecodeError`] tells a
//! broken peer ([`DecodeError::Malformed`]) from a newer one
//! ([`DecodeError::Unknown`]).
//!
//! Paths below the root ([`RelPath`]) are raw bytes, `/`-separated, empty
//! for the root; paths in operations are absolute on the engine's host.

use std::path::{Path, PathBuf};

use prost::Message as _;
use stencil_os::{path::from_vec, trash::Trashed};
use stencil_vcs::WorktreeSummary;

use crate::{
	listing::{Flags, Kind, Listing},
	ops::{Op, Outcome, UndoRecord},
	pb,
	status::{Status, StatusDelta},
};

/// A path below the root: raw bytes, `/`-separated, empty for the root.
pub type RelPath = Vec<u8>;

/// Which entries the engine lists and indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opts {
	/// Dotfiles are indexed (listings always carry them, flagged).
	pub hidden:         bool,
	/// Ignored folders are descended by the filter index.
	pub search_ignored: bool,
	/// Listings carry per-entry metadata (`size`, `mtime`, `btime`, `mode`).
	pub metadata:       bool,
}

impl Default for Opts {
	fn default() -> Self {
		Self { hidden: true, search_ignored: false, metadata: false }
	}
}

/// How urgent a listing is (lower first).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Prio {
	/// A folder the user opened.
	#[default]
	Visible  = 0,
	/// A folder on the way to a revealed file.
	Reveal   = 1,
	/// A folder under the pointer (hover prefetch).
	Prefetch = 2,
	/// A folder restored from the last session.
	Restore  = 3,
}

/// A file operation, or undoing one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
	/// Run an operation.
	Run(Op),
	/// Revert a record (undo; reverting the result redoes).
	Revert(UndoRecord),
}

/// Front end → engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
	/// Finds the project of directory `dir`: its git or jj workspace root,
	/// else `dir` itself (answered by [`Event::Resolved`]).
	Resolve {
		/// The directory (a block's working directory).
		dir: PathBuf,
	},
	/// Shows the tree at `root` (replacing any other root).
	Open {
		/// The root folder.
		root: PathBuf,
		/// Listing and index options.
		opts: Opts,
	},
	/// Lists folder `dir` (again): expand, prefetch, reveal, restore.
	List {
		/// The folder.
		dir:  RelPath,
		/// How urgent.
		prio: Prio,
	},
	/// The front end dropped `dir`'s children: stop watching it and forget
	/// its cached listing.
	Forget {
		/// The folder.
		dir: RelPath,
	},
	/// Filters every path under the root by `query` (empty stops).
	Filter {
		/// Tags the answers ([`Event::Matches`]).
		generation: u32,
		/// The query.
		query:      String,
		/// Tree exclusion patterns.
		exclude:    Vec<String>,
	},
	/// Changes files.
	Op {
		/// Tags the answer ([`Event::OpDone`]).
		id:     u32,
		/// What to do.
		change: Change,
	},
	/// New listing and index options.
	SetOpts(Opts),
	/// The pane showed (`true`) or hid: hidden, the watcher stops after a
	/// grace period and git status pauses.
	Shown(bool),
	/// Re-reads git status (window focus, a command finished) once the
	/// watcher's report of the same change could join, 300 ms on.
	Refresh,
	/// Watch for changes (`true`, the default) or poll shown folders every
	/// few seconds instead (volumes whose events can't be trusted).
	Watch(bool),
	/// Stops everything for this root.
	Close,
}

/// A filter result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
	/// Its path.
	pub path:  RelPath,
	/// A folder.
	pub dir:   bool,
	/// Its score (higher is better).
	pub score: i32,
}

/// Engine → front end.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
	/// The project of a directory ([`Request::Resolve`]).
	Resolved {
		/// The directory asked about.
		dir:  PathBuf,
		/// Its workspace root, or `dir`.
		root: PathBuf,
	},
	/// A root opened (or failed to).
	Opened {
		/// The root as the engine sees it (a remote `~` resolved).
		root:  PathBuf,
		/// The repository's root, when the root is in one.
		repo:  Option<PathBuf>,
		/// Why the root can't be shown (missing, not a folder, permission).
		error: Option<String>,
	},
	/// A folder's first listing (or a full replacement).
	Listed {
		/// The folder.
		dir:     RelPath,
		/// Its entries.
		listing: Listing,
	},
	/// What changed in a listed folder.
	Delta {
		/// The folder.
		dir:     RelPath,
		/// New or changed entries.
		added:   Listing,
		/// Names gone, with whether each was a folder.
		removed: Vec<(Vec<u8>, bool)>,
	},
	/// Listing a folder failed.
	Failed {
		/// The folder.
		dir:   RelPath,
		/// The OS's message.
		error: String,
	},
	/// A git status run finished: what changed since the last one (the
	/// first after `Opened` is relative to nothing).
	Status {
		/// The changes (often none).
		delta:   StatusDelta,
		/// The branch, upstream distance and counts (the header's git part).
		summary: WorktreeSummary,
		/// How long `git status` took.
		ms:      f32,
	},
	/// Filter results for `generation` (each replaces the previous).
	Matches {
		/// The query's generation.
		generation:         u32,
		/// The best matches, best first.
		items:              Vec<Match>,
		/// Matches in total.
		total:              u32,
		/// Paths indexed so far.
		indexed:            u32,
		/// The index is complete (results are final for this query).
		done:               bool,
		/// How long matching took.
		ms:                 f32,
		/// Whether the engine applied the tree exclusions before ranking and
		/// counting.
		exclusions_applied: bool,
	},
	/// An operation finished.
	OpDone {
		/// The request's id.
		id:      u32,
		/// What happened.
		outcome: Outcome,
	},
	/// Whether changes on disk arrive live (false: a watcher failed, so
	/// shown folders are re-listed every few seconds instead).
	Live(bool),
}

/// Why bytes did not decode to a message this build handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
	/// Not a message of this schema (bad protobuf, a required part
	/// missing): the sender is broken.
	Malformed,
	/// A message kind or enum value this build does not know: a newer
	/// peer's; ignore it.
	Unknown,
}

// The listing protocol still transports strings rather than error kinds. Keep
// these spellings on the wire; the front end localizes them when drawing.
pub(crate) const LIST_PERMISSION_DENIED: &str = "No permission";
pub(crate) const LIST_NOT_FOUND: &str = "No such file or directory";
pub(crate) const LIST_NOT_A_FOLDER: &str = "Not a folder";
pub(crate) const LIST_LOOP: &str = "Loop";

/// Localizes a known listing or root-open error. Other messages come from
/// the underlying OS and are passed through.
pub fn listing_error_message(message: &str) -> std::borrow::Cow<'_, str> {
	match message {
		LIST_PERMISSION_DENIED => stencil_i18n::tr!("listing.permission_denied"),
		LIST_NOT_FOUND => stencil_i18n::tr!("listing.not_found"),
		LIST_NOT_A_FOLDER => stencil_i18n::tr!("listing.not_a_folder"),
		LIST_LOOP => stencil_i18n::tr!("listing.loop"),
		_ => std::borrow::Cow::Borrowed(message),
	}
}

impl std::fmt::Display for DecodeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&match self {
			Self::Malformed => stencil_i18n::tr!("protocol.malformed"),
			Self::Unknown => stencil_i18n::tr!("protocol.newer"),
		})
	}
}

impl std::error::Error for DecodeError {}

impl Request {
	/// Appends the encoded request to `out`.
	pub fn encode(&self, out: &mut Vec<u8>) {
		pb::Request::from(self)
			.encode(out)
			.expect("a Vec has room for any message");
	}

	/// Decodes a whole request.
	///
	/// # Errors
	/// [`DecodeError::Malformed`] for bytes that are not a request or miss
	/// a required part, [`DecodeError::Unknown`] for a kind or value this
	/// build does not know.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		pb::Request::decode(bytes)
			.map_err(|_| DecodeError::Malformed)?
			.try_into()
	}
}

impl Event {
	/// Appends the encoded event to `out`.
	pub fn encode(&self, out: &mut Vec<u8>) {
		pb::Event::from(self)
			.encode(out)
			.expect("a Vec has room for any message");
	}

	/// Decodes a whole event.
	///
	/// # Errors
	/// [`DecodeError::Malformed`] for bytes that are not an event or miss a
	/// required part, [`DecodeError::Unknown`] for a kind or value this
	/// build does not know.
	pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
		pb::Event::decode(bytes)
			.map_err(|_| DecodeError::Malformed)?
			.try_into()
	}
}

/// `path` on the wire.
fn path(path: &Path) -> Vec<u8> {
	path_bytes(path).into_owned()
}

/// `paths` on the wire.
fn paths(paths: &[PathBuf]) -> Vec<Vec<u8>> {
	paths.iter().map(|p| path(p)).collect()
}

/// The paths of wire `paths`.
fn paths_of(paths: Vec<Vec<u8>>) -> Vec<PathBuf> {
	paths.into_iter().map(from_vec).collect()
}

/// A nested message the schema requires; `Malformed` when it is missing.
fn required<T>(message: Option<T>) -> Result<T, DecodeError> {
	message.ok_or(DecodeError::Malformed)
}

/// The enum value `v` names: `Unknown` past this build's schema.
fn enum_of<E: TryFrom<i32>>(v: i32) -> Result<E, DecodeError> {
	E::try_from(v).map_err(|_| DecodeError::Unknown)
}

impl From<Prio> for pb::Prio {
	fn from(prio: Prio) -> Self {
		match prio {
			Prio::Visible => Self::Visible,
			Prio::Reveal => Self::Reveal,
			Prio::Prefetch => Self::Prefetch,
			Prio::Restore => Self::Restore,
		}
	}
}

impl From<pb::Prio> for Prio {
	fn from(prio: pb::Prio) -> Self {
		match prio {
			pb::Prio::Visible => Self::Visible,
			pb::Prio::Reveal => Self::Reveal,
			pb::Prio::Prefetch => Self::Prefetch,
			pb::Prio::Restore => Self::Restore,
		}
	}
}

impl From<Kind> for pb::Kind {
	fn from(kind: Kind) -> Self {
		match kind {
			Kind::File => Self::File,
			Kind::Dir => Self::Dir,
			Kind::SymlinkDir => Self::SymlinkDir,
			Kind::SymlinkFile => Self::SymlinkFile,
			Kind::Other => Self::Other,
		}
	}
}

impl From<pb::Kind> for Kind {
	fn from(kind: pb::Kind) -> Self {
		match kind {
			pb::Kind::File => Self::File,
			pb::Kind::Dir => Self::Dir,
			pb::Kind::SymlinkDir => Self::SymlinkDir,
			pb::Kind::SymlinkFile => Self::SymlinkFile,
			pb::Kind::Other => Self::Other,
		}
	}
}

impl From<Status> for pb::Status {
	fn from(status: Status) -> Self {
		match status {
			Status::Clean => Self::Clean,
			Status::Untracked => Self::Untracked,
			Status::Staged => Self::Staged,
			Status::Modified => Self::Modified,
			Status::Conflicted => Self::Conflicted,
		}
	}
}

impl From<pb::Status> for Status {
	fn from(status: pb::Status) -> Self {
		match status {
			pb::Status::Clean => Self::Clean,
			pb::Status::Untracked => Self::Untracked,
			pb::Status::Staged => Self::Staged,
			pb::Status::Modified => Self::Modified,
			pb::Status::Conflicted => Self::Conflicted,
		}
	}
}

impl From<Opts> for pb::Opts {
	fn from(opts: Opts) -> Self {
		Self {
			hidden:         opts.hidden,
			search_ignored: opts.search_ignored,
			metadata:       opts.metadata,
		}
	}
}

impl From<pb::Opts> for Opts {
	fn from(opts: pb::Opts) -> Self {
		Self {
			hidden:         opts.hidden,
			search_ignored: opts.search_ignored,
			metadata:       opts.metadata,
		}
	}
}

impl From<&Listing> for pb::Listing {
	fn from(listing: &Listing) -> Self {
		Self {
			entries: listing
				.iter()
				.map(|e| {
					let has_meta = e.flags.has(Flags::META);
					pb::Entry {
						name:    e.name.to_vec(),
						kind:    pb::Kind::from(e.kind) as i32,
						exec:    e.flags.has(Flags::EXEC),
						hidden:  e.flags.has(Flags::HIDDEN),
						ignored: e.flags.has(Flags::IGNORED),
						size:    has_meta.then_some(e.size),
						mtime:   has_meta.then_some(e.mtime),
						mode:    has_meta.then_some(e.mode),
						btime:   has_meta.then_some(e.btime),
					}
				})
				.collect(),
		}
	}
}

impl TryFrom<pb::Listing> for Listing {
	type Error = DecodeError;

	fn try_from(pb: pb::Listing) -> Result<Self, DecodeError> {
		let mut listing = Self::with_capacity(pb.entries.len());
		for e in pb.entries {
			let kind = Kind::from(enum_of::<pb::Kind>(e.kind)?);
			let mut flags = Flags::default();
			for (on, bit) in
				[(e.exec, Flags::EXEC), (e.hidden, Flags::HIDDEN), (e.ignored, Flags::IGNORED)]
			{
				if on {
					flags.0 |= bit;
				}
			}
			if e.size.is_some() || e.mtime.is_some() || e.mode.is_some() {
				flags.0 |= Flags::META;
				listing.push_meta(
					&e.name,
					kind,
					flags,
					e.size.unwrap_or(0),
					e.mtime.unwrap_or(0),
					e.btime.unwrap_or(0),
					e.mode.unwrap_or(0),
				);
			} else {
				listing.push(&e.name, kind, flags);
			}
		}
		Ok(listing)
	}
}

/// `(from, to)` on the wire.
fn pair(from: &Path, to: &Path) -> pb::Pair {
	pb::Pair { from: path(from), to: path(to) }
}

impl From<&Op> for pb::Op {
	fn from(op: &Op) -> Self {
		use pb::op::Kind;
		let kind = match op {
			Op::Rename { from, to } => {
				Kind::Rename(pb::op::Rename { from: path(from), to: path(to) })
			},
			Op::Create { path: p, dir } => Kind::Create(pb::op::Create { path: path(p), dir: *dir }),
			Op::Move { items, into } => {
				Kind::Move(pb::op::Move { items: paths(items), into: path(into) })
			},
			Op::Copy { items, into } => {
				Kind::Copy(pb::op::Copy { items: paths(items), into: path(into) })
			},
			Op::Trash { items } => Kind::Trash(pb::op::Trash { items: paths(items) }),
			Op::Delete { items } => Kind::Delete(pb::op::Delete { items: paths(items) }),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Op> for Op {
	type Error = DecodeError;

	/// An operation without a kind is malformed.
	fn try_from(pb: pb::Op) -> Result<Self, DecodeError> {
		use pb::op::Kind;
		Ok(match required(pb.kind)? {
			Kind::Rename(m) => Self::Rename { from: from_vec(m.from), to: from_vec(m.to) },
			Kind::Create(m) => Self::Create { path: from_vec(m.path), dir: m.dir },
			Kind::Move(m) => Self::Move { items: paths_of(m.items), into: from_vec(m.into) },
			Kind::Copy(m) => Self::Copy { items: paths_of(m.items), into: from_vec(m.into) },
			Kind::Trash(m) => Self::Trash { items: paths_of(m.items) },
			Kind::Delete(m) => Self::Delete { items: paths_of(m.items) },
		})
	}
}

impl From<&UndoRecord> for pb::UndoRecord {
	fn from(record: &UndoRecord) -> Self {
		use pb::undo_record::{Copied, Created, Kind, Moved, Renamed, Restored, Trashed};
		let kind = match record {
			UndoRecord::Renamed { from, to } => {
				Kind::Renamed(Renamed { from: path(from), to: path(to) })
			},
			UndoRecord::Created { paths: p } => Kind::Created(Created { paths: paths(p) }),
			UndoRecord::Moved { pairs } => {
				Kind::Moved(Moved { pairs: pairs.iter().map(|(from, to)| pair(from, to)).collect() })
			},
			UndoRecord::Copied { created } => Kind::Copied(Copied { created: paths(created) }),
			UndoRecord::Trashed { items } => {
				Kind::Trashed(Trashed { items: items.iter().map(|t| pair(&t.from, &t.to)).collect() })
			},
			UndoRecord::Restored { paths: p } => Kind::Restored(Restored { paths: paths(p) }),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::UndoRecord> for UndoRecord {
	type Error = DecodeError;

	/// A record without a kind is malformed.
	fn try_from(pb: pb::UndoRecord) -> Result<Self, DecodeError> {
		use pb::undo_record::Kind;
		Ok(match required(pb.kind)? {
			Kind::Renamed(m) => Self::Renamed { from: from_vec(m.from), to: from_vec(m.to) },
			Kind::Created(m) => Self::Created { paths: paths_of(m.paths) },
			Kind::Moved(m) => Self::Moved {
				pairs: m
					.pairs
					.into_iter()
					.map(|p| (from_vec(p.from), from_vec(p.to)))
					.collect(),
			},
			Kind::Copied(m) => Self::Copied { created: paths_of(m.created) },
			Kind::Trashed(m) => Self::Trashed {
				items: m
					.items
					.into_iter()
					.map(|p| Trashed { from: from_vec(p.from), to: from_vec(p.to) })
					.collect(),
			},
			Kind::Restored(m) => Self::Restored { paths: paths_of(m.paths) },
		})
	}
}

impl From<&Outcome> for pb::Outcome {
	fn from(outcome: &Outcome) -> Self {
		Self {
			record:  outcome.record.as_ref().map(pb::UndoRecord::from),
			done:    paths(&outcome.done),
			errors:  outcome
				.errors
				.iter()
				.map(|(p, message)| pb::outcome::Error { path: path(p), message: message.clone() })
				.collect(),
			touched: paths(&outcome.touched),
		}
	}
}

impl TryFrom<pb::Outcome> for Outcome {
	type Error = DecodeError;

	fn try_from(pb: pb::Outcome) -> Result<Self, DecodeError> {
		Ok(Self {
			record:  pb.record.map(UndoRecord::try_from).transpose()?,
			done:    paths_of(pb.done),
			errors:  pb
				.errors
				.into_iter()
				.map(|e| (from_vec(e.path), e.message))
				.collect(),
			touched: paths_of(pb.touched),
		})
	}
}

impl From<&StatusDelta> for pb::StatusDelta {
	fn from(delta: &StatusDelta) -> Self {
		let changed = |list: &[(Vec<u8>, Status)]| {
			list
				.iter()
				.map(|(path, status)| pb::status_delta::Changed {
					path:   path.clone(),
					status: pb::Status::from(*status) as i32,
				})
				.collect()
		};
		Self {
			changed:    changed(&delta.changed),
			dirs:       delta
				.dirs
				.iter()
				.map(|(path, on)| pb::status_delta::Dir { path: path.clone(), on: *on })
				.collect(),
			aggregates: changed(&delta.aggregates),
		}
	}
}

impl TryFrom<pb::StatusDelta> for StatusDelta {
	type Error = DecodeError;

	fn try_from(pb: pb::StatusDelta) -> Result<Self, DecodeError> {
		let changed = |list: Vec<pb::status_delta::Changed>| {
			list
				.into_iter()
				.map(|c| Ok((c.path, Status::from(enum_of::<pb::Status>(c.status)?))))
				.collect::<Result<_, DecodeError>>()
		};
		Ok(Self {
			changed:    changed(pb.changed)?,
			dirs:       pb.dirs.into_iter().map(|d| (d.path, d.on)).collect(),
			aggregates: changed(pb.aggregates)?,
		})
	}
}

impl From<&WorktreeSummary> for pb::WorktreeSummary {
	fn from(summary: &WorktreeSummary) -> Self {
		Self {
			branch:     summary.branch.clone(),
			commit:     summary.commit.clone(),
			upstream:   summary.upstream.clone(),
			ahead:      summary.ahead,
			behind:     summary.behind,
			staged:     summary.staged,
			modified:   summary.modified,
			untracked:  summary.untracked,
			conflicted: summary.conflicted,
		}
	}
}

impl From<pb::WorktreeSummary> for WorktreeSummary {
	fn from(pb: pb::WorktreeSummary) -> Self {
		Self {
			branch:     pb.branch,
			commit:     pb.commit,
			upstream:   pb.upstream,
			ahead:      pb.ahead,
			behind:     pb.behind,
			staged:     pb.staged,
			modified:   pb.modified,
			untracked:  pb.untracked,
			conflicted: pb.conflicted,
		}
	}
}

impl From<&Match> for pb::Match {
	fn from(m: &Match) -> Self {
		Self { path: m.path.clone(), dir: m.dir, score: m.score }
	}
}

impl From<pb::Match> for Match {
	fn from(pb: pb::Match) -> Self {
		Self { path: pb.path, dir: pb.dir, score: pb.score }
	}
}

impl From<&Request> for pb::Request {
	fn from(request: &Request) -> Self {
		use pb::request::{self, Kind};
		let kind = match request {
			Request::Resolve { dir } => Kind::Resolve(request::Resolve { dir: path(dir) }),
			Request::Open { root, opts } => {
				Kind::Open(request::Open { root: path(root), opts: Some(pb::Opts::from(*opts)) })
			},
			Request::List { dir, prio } => {
				Kind::List(request::List { dir: dir.clone(), prio: pb::Prio::from(*prio) as i32 })
			},
			Request::Forget { dir } => Kind::Forget(request::Forget { dir: dir.clone() }),
			Request::Filter { generation, query, exclude } => Kind::Filter(request::Filter {
				generation: *generation,
				query:      query.clone(),
				exclude:    exclude.clone(),
			}),
			Request::Op { id, change } => Kind::Op(request::Change {
				id:   *id,
				kind: Some(match change {
					Change::Run(op) => request::change::Kind::Run(pb::Op::from(op)),
					Change::Revert(record) => {
						request::change::Kind::Revert(pb::UndoRecord::from(record))
					},
				}),
			}),
			Request::SetOpts(opts) => Kind::SetOpts(pb::Opts::from(*opts)),
			&Request::Shown(on) => Kind::Shown(request::Shown { on }),
			Request::Refresh => Kind::Refresh(request::Refresh {}),
			&Request::Watch(on) => Kind::Watch(request::Watch { on }),
			Request::Close => Kind::Close(request::Close {}),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Request> for Request {
	type Error = DecodeError;

	/// A request without a kind is a newer build's; a change without one
	/// is malformed.
	fn try_from(pb: pb::Request) -> Result<Self, DecodeError> {
		use pb::request::{Kind, change};
		Ok(match pb.kind.ok_or(DecodeError::Unknown)? {
			Kind::Resolve(m) => Self::Resolve { dir: from_vec(m.dir) },
			Kind::Open(m) => Self::Open { root: from_vec(m.root), opts: required(m.opts)?.into() },
			Kind::List(m) => {
				Self::List { dir: m.dir, prio: Prio::from(enum_of::<pb::Prio>(m.prio)?) }
			},
			Kind::Forget(m) => Self::Forget { dir: m.dir },
			Kind::Filter(m) => {
				Self::Filter { generation: m.generation, query: m.query, exclude: m.exclude }
			},
			Kind::Op(m) => Self::Op {
				id:     m.id,
				change: match required(m.kind)? {
					change::Kind::Run(op) => Change::Run(op.try_into()?),
					change::Kind::Revert(record) => Change::Revert(record.try_into()?),
				},
			},
			Kind::SetOpts(m) => Self::SetOpts(m.into()),
			Kind::Shown(m) => Self::Shown(m.on),
			Kind::Refresh(_) => Self::Refresh,
			Kind::Watch(m) => Self::Watch(m.on),
			Kind::Close(_) => Self::Close,
		})
	}
}

impl From<&Event> for pb::Event {
	fn from(event: &Event) -> Self {
		use pb::event::{self, Kind};
		let kind = match event {
			Event::Resolved { dir, root } => {
				Kind::Resolved(event::Resolved { dir: path(dir), root: path(root) })
			},
			Event::Opened { root, repo, error } => Kind::Opened(event::Opened {
				root:  path(root),
				repo:  repo.as_deref().map(path),
				error: error.clone(),
			}),
			Event::Listed { dir, listing } => Kind::Listed(event::Listed {
				dir:     dir.clone(),
				listing: Some(pb::Listing::from(listing)),
			}),
			Event::Delta { dir, added, removed } => Kind::Delta(event::Delta {
				dir:     dir.clone(),
				added:   Some(pb::Listing::from(added)),
				removed: removed
					.iter()
					.map(|(name, dir)| event::delta::Removed { name: name.clone(), dir: *dir })
					.collect(),
			}),
			Event::Failed { dir, error } => {
				Kind::Failed(event::Failed { dir: dir.clone(), error: error.clone() })
			},
			Event::Status { delta, summary, ms } => Kind::Status(event::Status {
				delta:   Some(pb::StatusDelta::from(delta)),
				summary: Some(pb::WorktreeSummary::from(summary)),
				ms:      *ms,
			}),
			Event::Matches { generation, items, total, indexed, done, ms, exclusions_applied } => {
				Kind::Matches(event::Matches {
					generation:         *generation,
					items:              items.iter().map(pb::Match::from).collect(),
					total:              *total,
					indexed:            *indexed,
					done:               *done,
					ms:                 *ms,
					exclusions_applied: *exclusions_applied,
				})
			},
			Event::OpDone { id, outcome } => {
				Kind::OpDone(event::OpDone { id: *id, outcome: Some(pb::Outcome::from(outcome)) })
			},
			&Event::Live(on) => Kind::Live(event::Live { on }),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Event> for Event {
	type Error = DecodeError;

	/// An event without a kind is a newer build's; one missing a required
	/// part (a listing, a delta, an outcome) is malformed.
	fn try_from(pb: pb::Event) -> Result<Self, DecodeError> {
		use pb::event::Kind;
		Ok(match pb.kind.ok_or(DecodeError::Unknown)? {
			Kind::Resolved(m) => Self::Resolved { dir: from_vec(m.dir), root: from_vec(m.root) },
			Kind::Opened(m) => {
				Self::Opened { root: from_vec(m.root), repo: m.repo.map(from_vec), error: m.error }
			},
			Kind::Listed(m) => {
				Self::Listed { dir: m.dir, listing: required(m.listing)?.try_into()? }
			},
			Kind::Delta(m) => Self::Delta {
				dir:     m.dir,
				added:   required(m.added)?.try_into()?,
				removed: m.removed.into_iter().map(|r| (r.name, r.dir)).collect(),
			},
			Kind::Failed(m) => Self::Failed { dir: m.dir, error: m.error },
			Kind::Status(m) => Self::Status {
				delta:   required(m.delta)?.try_into()?,
				summary: required(m.summary)?.into(),
				ms:      m.ms,
			},
			Kind::Matches(m) => Self::Matches {
				generation:         m.generation,
				items:              m.items.into_iter().map(Match::from).collect(),
				total:              m.total,
				indexed:            m.indexed,
				done:               m.done,
				ms:                 m.ms,
				exclusions_applied: m.exclusions_applied,
			},
			Kind::OpDone(m) => {
				Self::OpDone { id: m.id, outcome: required(m.outcome)?.try_into()? }
			},
			Kind::Live(m) => Self::Live(m.on),
		})
	}
}

/// A path's raw bytes (lossless on unix).
///
/// On Windows a path without a drive
/// or UNC prefix is a remote host's POSIX path: its separators go out as
/// `/` ([`wire`]), whatever `PathBuf` joined onto it. Elsewhere (a browser
/// tab) a `\` is part of a name.
pub fn path_bytes(p: &std::path::Path) -> std::borrow::Cow<'_, [u8]> {
	#[cfg(unix)]
	{
		stencil_os::path::to_bytes(p.as_os_str())
	}
	#[cfg(not(unix))]
	{
		match p.to_string_lossy() {
			std::borrow::Cow::Borrowed(s) => match wire(s, cfg!(windows)) {
				std::borrow::Cow::Borrowed(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
				std::borrow::Cow::Owned(s) => std::borrow::Cow::Owned(s.into_bytes()),
			},
			std::borrow::Cow::Owned(s) => {
				std::borrow::Cow::Owned(wire(&s, cfg!(windows)).into_owned().into_bytes())
			},
		}
	}
}

/// `p` as a host's file requests carry it: [`path_bytes`], as text.
pub fn path_string(p: &std::path::Path) -> String {
	match path_bytes(p) {
		std::borrow::Cow::Borrowed(b) => String::from_utf8_lossy(b).into_owned(),
		std::borrow::Cow::Owned(b) => String::from_utf8_lossy_owned(b),
	}
}

/// Whether `path`, as Windows spells paths, starts with a drive (`C:`) or a
/// UNC or verbatim prefix (`\\server\share`, `\\?\C:\`): a Windows path.
/// One without (`/home/me`, `~/src`) is a POSIX path of a remote host.
#[cfg_attr(unix, allow(dead_code, reason = "Windows clients only; tested everywhere"))]
fn windows_prefixed(path: &str) -> bool {
	let b = path.as_bytes();
	(b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()) || path.starts_with(r"\\")
}

/// `path` as a client sends it. A Windows client (`windows`) sends a remote
/// host's POSIX path (no drive or UNC prefix) with the `\` that `PathBuf`
/// joins with on Windows turned back into `/`, and a Windows path as it is;
/// any other client (a browser tab) sends it as it is, `\` and all.
#[cfg_attr(unix, allow(dead_code, reason = "non-unix clients only; tested everywhere"))]
fn wire(path: &str, windows: bool) -> std::borrow::Cow<'_, str> {
	if !windows || windows_prefixed(path) || !path.contains('\\') {
		std::borrow::Cow::Borrowed(path)
	} else {
		std::borrow::Cow::Owned(path.replace('\\', "/"))
	}
}

/// [`join`] off unix: on Windows (`windows`) a Windows root joins with `\`
/// (a verbatim root disables `/` normalization); a remote host's POSIX root,
/// and any root elsewhere (a browser tab), with `/`.
#[cfg_attr(unix, allow(dead_code, reason = "non-unix clients only; tested everywhere"))]
fn join_text(root: &str, rel: &str, windows: bool) -> String {
	let prefixed = windows_prefixed(root);
	let (sep, rel) = if windows && prefixed {
		('\\', std::borrow::Cow::Owned(rel.replace('/', "\\")))
	} else {
		('/', std::borrow::Cow::Borrowed(rel))
	};
	let mut out = String::with_capacity(root.len() + 1 + rel.len());
	out.push_str(root);
	let separated = root.ends_with('/') || (prefixed && root.ends_with('\\'));
	if !out.is_empty() && !separated {
		out.push(sep);
	}
	out.push_str(&rel);
	out
}

/// `root` joined with `/`-separated relative path `rel`.
///
/// On Windows the separators become `\`: a verbatim root (`\\?\C:\…`, what
/// `fs::canonicalize` returns) disables `/` normalization, so `\\?\C:\a/b`
/// fails with `ERROR_INVALID_NAME`.
pub fn join(root: &std::path::Path, rel: &[u8]) -> PathBuf {
	if rel.is_empty() {
		return root.to_path_buf();
	}
	#[cfg(unix)]
	{
		let mut path = path_bytes(root).into_owned();
		if path.last() != Some(&b'/') {
			path.push(b'/');
		}
		path.extend_from_slice(rel);
		from_vec(path)
	}
	#[cfg(not(unix))]
	{
		let (root, rel) = (root.to_string_lossy(), String::from_utf8_lossy(rel));
		PathBuf::from(join_text(&root, &rel, cfg!(windows)))
	}
}

/// `path` relative to `root` as raw bytes, when it is under it.
pub fn rel_of(root: &std::path::Path, path: &std::path::Path) -> Option<RelPath> {
	let rel = path.strip_prefix(root).ok()?;
	let mut out = Vec::new();
	for part in rel.components() {
		if !out.is_empty() {
			out.push(b'/');
		}
		out.extend_from_slice(&path_bytes(std::path::Path::new(part.as_os_str())));
	}
	Some(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A listing with a folder, a symlinked folder, a hidden ignored file
	/// and an executable with a non-UTF-8 name.
	fn listing() -> Listing {
		let mut listing = Listing::default();
		listing.push(b"src", Kind::Dir, Flags(0));
		listing.push(b"link", Kind::SymlinkDir, Flags(0));
		listing.push(b".env", Kind::File, Flags(Flags::HIDDEN | Flags::IGNORED));
		listing.push(b"a\xff.rs", Kind::File, Flags(Flags::EXEC));
		listing.push(b"sock", Kind::Other, Flags(0));
		listing.sort();
		listing
	}

	#[test]
	fn every_request_round_trips() {
		let requests = [
			Request::Resolve { dir: "/w".into() },
			Request::Open {
				root: "/w/p".into(),
				opts: Opts { hidden: false, search_ignored: true, metadata: true },
			},
			Request::List { dir: b"src/x".to_vec(), prio: Prio::Prefetch },
			Request::List { dir: Vec::new(), prio: Prio::Visible },
			Request::Forget { dir: b"src".to_vec() },
			Request::Filter {
				generation: 7,
				query:      "carg".into(),
				exclude:    vec!["target/".into(), "*.log".into()],
			},
			Request::Op {
				id:     1,
				change: Change::Run(Op::Rename { from: "/a".into(), to: "/b".into() }),
			},
			Request::Op {
				id:     2,
				change: Change::Run(Op::Create { path: "/a/d".into(), dir: true }),
			},
			Request::Op {
				id:     3,
				change: Change::Run(Op::Move {
					items: vec!["/a".into(), "/b".into()],
					into:  "/c".into(),
				}),
			},
			Request::Op {
				id:     4,
				change: Change::Run(Op::Copy { items: vec!["/a".into()], into: "/c".into() }),
			},
			Request::Op { id: 5, change: Change::Run(Op::Trash { items: vec!["/a".into()] }) },
			Request::Op { id: 6, change: Change::Run(Op::Delete { items: vec!["/a".into()] }) },
			Request::Op {
				id:     7,
				change: Change::Revert(UndoRecord::Renamed { from: "/a".into(), to: "/b".into() }),
			},
			Request::Op {
				id:     8,
				change: Change::Revert(UndoRecord::Created { paths: vec!["/a".into(), "/b".into()] }),
			},
			Request::Op {
				id:     9,
				change: Change::Revert(UndoRecord::Moved {
					pairs: vec![("/a".into(), "/c/a".into()), ("/b".into(), "/c/b".into())],
				}),
			},
			Request::Op {
				id:     10,
				change: Change::Revert(UndoRecord::Copied { created: vec!["/a copy".into()] }),
			},
			Request::Op {
				id:     11,
				change: Change::Revert(UndoRecord::Trashed {
					items: vec![Trashed { from: "/a".into(), to: "/t/a".into() }],
				}),
			},
			Request::Op {
				id:     12,
				change: Change::Revert(UndoRecord::Restored { paths: vec!["/a".into()] }),
			},
			Request::SetOpts(Opts::default()),
			Request::Shown(true),
			Request::Shown(false),
			Request::Refresh,
			Request::Watch(false),
			Request::Close,
		];
		for r in requests {
			let mut out = Vec::new();
			r.encode(&mut out);
			assert_eq!(Request::decode(&out), Ok(r));
		}
	}

	#[test]
	fn every_event_round_trips() {
		let events = [
			Event::Resolved { dir: "/w/p/src".into(), root: "/w/p".into() },
			Event::Opened { root: "/w".into(), repo: Some("/w".into()), error: None },
			Event::Opened { root: "/w".into(), repo: None, error: Some("No such file".into()) },
			Event::Listed { dir: Vec::new(), listing: listing() },
			Event::Listed { dir: b"empty".to_vec(), listing: Listing::default() },
			Event::Delta {
				dir:     b"src".to_vec(),
				added:   listing(),
				removed: vec![(b"old".to_vec(), true), (b"gone.rs".to_vec(), false)],
			},
			Event::Delta {
				dir:     b"src".to_vec(),
				added:   Listing::default(),
				removed: Vec::new(),
			},
			Event::Failed { dir: b"x".to_vec(), error: "No permission".into() },
			Event::Status {
				delta:   StatusDelta {
					changed:    vec![
						(b"a.rs".to_vec(), Status::Modified),
						(b"b.rs".to_vec(), Status::Clean),
						(b"c.rs".to_vec(), Status::Conflicted),
					],
					dirs:       vec![(b"new".to_vec(), true), (b"old".to_vec(), false)],
					aggregates: vec![(Vec::new(), Status::Modified), (b"src".to_vec(), Status::Staged)],
				},
				summary: WorktreeSummary {
					branch:     Some("main".into()),
					commit:     Some("abc".into()),
					upstream:   Some("origin/main".into()),
					ahead:      2,
					behind:     1,
					staged:     3,
					modified:   1,
					untracked:  4,
					conflicted: 1,
				},
				ms:      12.5,
			},
			Event::Status {
				delta:   StatusDelta::default(),
				summary: WorktreeSummary::default(),
				ms:      0.0,
			},
			Event::Matches {
				generation:         2,
				items:              vec![
					Match { path: b"Cargo.toml".to_vec(), dir: false, score: -3 },
					Match { path: b"src".to_vec(), dir: true, score: 40 },
				],
				total:              40,
				indexed:            1000,
				done:               false,
				ms:                 3.25,
				exclusions_applied: true,
			},
			Event::OpDone {
				id:      1,
				outcome: Outcome {
					record:  Some(UndoRecord::Moved { pairs: vec![("/a".into(), "/b/a".into())] }),
					done:    vec!["/b/a".into()],
					errors:  vec![("/c".into(), "\"c\" already exists".into())],
					touched: vec!["/".into(), "/b".into()],
				},
			},
			Event::OpDone { id: 2, outcome: Outcome::default() },
			Event::Live(false),
			Event::Live(true),
		];
		for ev in events {
			let mut out = Vec::new();
			ev.encode(&mut out);
			assert_eq!(Event::decode(&out), Ok(ev));
		}
	}

	#[test]
	fn old_filter_messages_default_to_no_exclusions() {
		// Request field 5 with a generation (1) and query (2).
		assert_eq!(
			Request::decode(b"\x2a\x07\x08\x07\x12\x03src"),
			Ok(Request::Filter { generation: 7, query: "src".into(), exclude: Vec::new() }),
		);
		// Event field 7 with a generation (1), indexed count (4) and done (5).
		assert_eq!(
			Event::decode(b"\x3a\x06\x08\x07\x20\x0a\x28\x01"),
			Ok(Event::Matches {
				generation:         7,
				items:              Vec::new(),
				total:              0,
				indexed:            10,
				done:               true,
				ms:                 0.0,
				exclusions_applied: false,
			}),
		);
	}

	#[test]
	fn garbage_is_malformed_and_unknown_kinds_are_newer() {
		assert_eq!(Request::decode(&[0xff]), Err(DecodeError::Malformed));
		assert_eq!(Event::decode(&[0xff]), Err(DecodeError::Malformed));
		// Field 1 (`resolve`) with a length past the end.
		assert_eq!(Request::decode(&[0x0a, 0x10, 0x00]), Err(DecodeError::Malformed));

		let empty = pb::Request { kind: None }.encode_to_vec();
		assert_eq!(Request::decode(&empty), Err(DecodeError::Unknown));
		let empty = pb::Event { kind: None }.encode_to_vec();
		assert_eq!(Event::decode(&empty), Err(DecodeError::Unknown));

		let newer_prio = pb::Request {
			kind: Some(pb::request::Kind::List(pb::request::List { dir: Vec::new(), prio: 99 })),
		}
		.encode_to_vec();
		assert_eq!(Request::decode(&newer_prio), Err(DecodeError::Unknown));
	}

	#[test]
	fn required_parts_missing_are_malformed() {
		let no_opts = pb::Request {
			kind: Some(pb::request::Kind::Open(pb::request::Open {
				root: b"/w".to_vec(),
				opts: None,
			})),
		}
		.encode_to_vec();
		assert_eq!(Request::decode(&no_opts), Err(DecodeError::Malformed));

		let no_change = pb::Request {
			kind: Some(pb::request::Kind::Op(pb::request::Change { id: 1, kind: None })),
		}
		.encode_to_vec();
		assert_eq!(Request::decode(&no_change), Err(DecodeError::Malformed));

		let no_op_kind = pb::Request {
			kind: Some(pb::request::Kind::Op(pb::request::Change {
				id:   1,
				kind: Some(pb::request::change::Kind::Run(pb::Op { kind: None })),
			})),
		}
		.encode_to_vec();
		assert_eq!(Request::decode(&no_op_kind), Err(DecodeError::Malformed));

		let no_record_kind = pb::Request {
			kind: Some(pb::request::Kind::Op(pb::request::Change {
				id:   1,
				kind: Some(pb::request::change::Kind::Revert(pb::UndoRecord { kind: None })),
			})),
		}
		.encode_to_vec();
		assert_eq!(Request::decode(&no_record_kind), Err(DecodeError::Malformed));

		let no_listing = pb::Event {
			kind: Some(pb::event::Kind::Listed(pb::event::Listed {
				dir:     Vec::new(),
				listing: None,
			})),
		}
		.encode_to_vec();
		assert_eq!(Event::decode(&no_listing), Err(DecodeError::Malformed));

		let no_outcome = pb::Event {
			kind: Some(pb::event::Kind::OpDone(pb::event::OpDone { id: 1, outcome: None })),
		}
		.encode_to_vec();
		assert_eq!(Event::decode(&no_outcome), Err(DecodeError::Malformed));
	}

	/// A Windows client browsing a Linux host: rows under a POSIX root join
	/// with `/`, and a path `PathBuf` spelled with `\` goes out with `/`, so
	/// the host opens the file rather than a new, empty one.
	#[test]
	fn windows_clients_keep_remote_paths_posix() {
		let join = |root, rel| join_text(root, rel, true);
		assert_eq!(join("/home/me/proj", "src/main.rs"), "/home/me/proj/src/main.rs");
		assert_eq!(join("/", "etc/hosts"), "/etc/hosts");
		assert_eq!(join("~", "notes.md"), "~/notes.md");
		assert_eq!(join(r"C:\work", "src/main.rs"), r"C:\work\src\main.rs");
		assert_eq!(join(r"\\?\C:\work\", "a/b"), r"\\?\C:\work\a\b");
		assert_eq!(join(r"\\box\share", "a"), r"\\box\share\a");

		assert_eq!(wire(r"/home/me/proj\src\main.rs", true), "/home/me/proj/src/main.rs");
		assert_eq!(wire(r"\home\me\x.rs", true), "/home/me/x.rs");
		assert_eq!(wire("/home/me/x.rs", true), "/home/me/x.rs");
		assert_eq!(wire(r"C:\work\x.rs", true), r"C:\work\x.rs");
		assert_eq!(wire(r"\\?\C:\work\x.rs", true), r"\\?\C:\work\x.rs");
	}

	/// A browser tab (neither unix nor Windows) sends a POSIX host's path as
	/// it is: a `\` is part of the file's name, not a separator.
	#[test]
	fn browser_clients_keep_backslashes_in_names() {
		assert_eq!(wire(r"/tmp/a\b.txt", false), r"/tmp/a\b.txt");
		assert_eq!(join_text("/tmp", r"a\b.txt", false), r"/tmp/a\b.txt");
		assert_eq!(join_text(r"/tmp/a\", "b.txt", false), r"/tmp/a\/b.txt");
		assert_eq!(join_text(r"C:\odd", "x", false), r"C:\odd/x");
	}
}

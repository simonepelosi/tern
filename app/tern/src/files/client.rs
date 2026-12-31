//! The window's side of file contents: [`Files`] keeps one link per host
//! (its daemon's file hub, or a hub in process when there is no daemon),
//! and the sync state of every file the window opened.
//!
//! The window's replica of a file (its rope, carets, undo) belongs to the
//! app; `Files` owns what keeps it in step with the hub: the OT client
//! (`stencil_textbuf::ot::Client`: the change in flight, the ones pending,
//! the version acknowledged) and whether the buffer matches the disk. The
//! app applies an edit to its replica at once and hands it to
//! [`Files::edit`]; everything the hub says arrives, after a wake, as
//! [`FileEvent`]s from [`Files::poll`], remote changes already transformed
//! over the window's pending ones so they apply to the replica as it is.
//!
//! A link that drops keeps editing: changes queue. When it is back, each
//! file resumes from the version the window last saw ([`Request::Resume`])
//! and re-sends what was not acknowledged; a link replaced by another (its
//! daemon restarted, a reattach) resumes the same way, and what the old one
//! still says is not heard. A hub that lost the buffer (it
//! restarted without a journal) opens the file afresh:
//! [`FileEvent::Reopened`] tells the app to keep its replica's text and,
//! when it held unsaved text the fresh one lacks, put it back on top
//! ([`super::diff::line_changes`]); nothing is overwritten silently. A
//! note's hub saves whatever its buffer holds, so a note's text goes back
//! to the hub instead ([`Files::keep`], [`Files::recover`]), which weighs it
//! against the file ([`Request::Recover`]). A document that had not loaded
//! yet has nothing to give back and is read again from the start.
//!
//! Save, revert and reopen wait until the window's own changes are
//! acknowledged, so the hub writes (or drops) exactly what the window has.
//!
//! What the window renamed ([`Files::moved`]) it tells the host's hub, again
//! after a dropped link until the hub answered; a document's path is the one
//! its hub last named ([`FileEvent::Moved`]). A hub too old to follow has the
//! file opened at its new path, the text put back over it as after a lost
//! buffer.
//!
//! A read of a file's bytes ([`Files::bytes`]) asks the hub for
//! [`READ_WINDOW`] at a time, the next once the last piece of the one before
//! came, and at most [`READS_IN_FLIGHT`] windows of a host's reads at once:
//! a hub sends what it is asked as fast as its disk reads it, and a host's
//! service ends a link whose replies queue past its budget (16 MiB), so a
//! large file read whole over a slow link took the link down.
//!
//! A binary document has no buffer at the hub: [`Files::watch`] follows its
//! file on disk instead ([`FileEvent::Watched`]), across dropped links, until
//! the document closes.
//!
//! [`Files::search`] finds text in a project on a host
//! ([`FileEvent::Found`] pieces); a window runs one search at a time.

use std::{
	collections::HashMap,
	ops::Range,
	path::{Path, PathBuf},
	sync::Arc,
};

use stencil_files::proto::path_string;
use stencil_textbuf::{ChangeSet, Rope, ot};
use stencil_thread::Wake;

#[cfg(native)]
use super::hub::{Access, Hub, Sink};
use super::wire::{
	DISK, Disk, DiskChange, Error, GitBases, LspDiagnostic, Meta, NOTE_PREFIX, REPLACE,
	ReplaceError, ReplaceTarget, Reply, Request, SaveFailure, Stat as WireStat,
};
use crate::{
	daemon::{
		client::Client,
		wire::{MOVED_LEVEL, RECOVER_LEVEL},
	},
	session::{file::FileRef, hosts::HostId},
};

/// What a link hands the window's [`Files`]: a hub reply, or news of the
/// link itself.
#[derive(Debug)]
pub enum Inbound {
	/// A reply of the host's hub.
	Reply(Reply),
	/// The link dropped; it is trying to come back (changes queue).
	Down,
	/// The link is back (after [`Inbound::Down`]).
	Up,
	/// The link is gone for good.
	Lost,
}

/// Where a link delivers what it hears (called on the link's thread).
pub type LinkSink = Arc<dyn Fn(Inbound) + Send + Sync>;

/// Who made a change the window receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
	/// This window (an acknowledgement).
	Local,
	/// Another window.
	Remote,
	/// The file on disk (a reload, a revert, a reopen).
	Disk,
	/// A project-wide replace applied to an open buffer (undoable in open
	/// editors).
	Replace,
}

/// Only a request lost with its link can be retried on reconnect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
	/// The link dropped the request.
	Interrupted,
	/// A definitive error from the host or local validation.
	Answered,
}

/// What the hubs said, for the app to apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileEvent {
	/// Document `doc` opened (`first`), or its metadata changed (loading
	/// finished, Save As moved it, it reopened in another encoding).
	Meta {
		/// The document ([`Files::open`]'s ticket).
		doc:     u64,
		/// Everything about the file.
		meta:    Meta,
		/// The hub's version of its text.
		version: u64,
		/// The text's size in bytes (the file's while it loads), for
		/// progress.
		size:    u64,
		/// The answer to the open: the text follows as `Chunk`s.
		first:   bool,
	},
	/// `doc`'s file is at another path now, its text and unsaved changes with
	/// it: renamed, or saved elsewhere, by any window.
	Moved {
		/// The document.
		doc: u64,
		/// The path, as the hub names it.
		to:  String,
	},
	/// A piece of `doc`'s text: it replaces the text from `offset` on (a
	/// load that restarted in another encoding sends offset 0 again).
	Chunk {
		/// The document.
		doc:    u64,
		/// Where it goes.
		offset: usize,
		/// The text (shares the in-process hub's leaves).
		text:   stencil_textbuf::Rope,
		/// How much of `total` is loaded.
		done:   u64,
		/// The size to load.
		total:  u64,
	},
	/// `doc`'s text is complete.
	Loaded {
		/// The document.
		doc: u64,
	},
	/// The hub lost `doc`'s buffer while the link was down and opened the
	/// file afresh; its text follows as `Chunk`s. The replica holds the
	/// user's text: keep it, and put it back over the fresh text when it
	/// was `dirty` and differs.
	Reopened {
		/// The document.
		doc:     u64,
		/// Everything about the file now.
		meta:    Meta,
		/// The fresh buffer's version.
		version: u64,
		/// Its size.
		size:    u64,
		/// The replica held text the disk did not: unsaved, or never sent.
		dirty:   bool,
	},
	/// A note's text from a lost buffer that its hub has another text for,
	/// neither known to be the newer one: this window's to keep, as a note of
	/// its own.
	Draft {
		/// The note's host.
		host: HostId,
		/// The text.
		text: Rope,
	},
	/// A save that crossed a rename, of a file closed since, did not reach the
	/// renamed file. It is still at the old path.
	Uncarried {
		/// The renamed file's path, and why where known.
		error: Error,
	},
	/// Bytes [`Files::bytes`] or [`Files::thumbnail`] asked for.
	Bytes {
		/// The request.
		ticket: u64,
		/// Where they sit in the file or preview PNG.
		offset: u64,
		/// The bytes.
		bytes:  bytes::Bytes,
		/// The whole file's or PNG's size.
		size:   u64,
		/// The last piece.
		last:   bool,
	},
	/// What [`Files::stat`] asked.
	Stat {
		/// The request.
		ticket: u64,
		/// The path, canonical when it exists.
		path:   String,
		/// Its metadata.
		stat:   Result<WireStat, Error>,
	},
	/// What the file of `doc`, a document [`Files::watch`] follows, is on
	/// disk now: when the watch starts (again, after a dropped link) and
	/// after every change the hub's watcher sees.
	Watched {
		/// The document.
		doc:  u64,
		/// Its file's metadata.
		stat: Result<WireStat, Error>,
	},
	/// `doc` changed: apply `changes` to the replica and map carets through
	/// them (they are already transformed over the window's pending
	/// changes). An acknowledgement of the window's own change (`ack`)
	/// carries no changes.
	Edited {
		/// The document.
		doc:     u64,
		/// The change to apply.
		changes: ChangeSet,
		/// Whose it is.
		origin:  Origin,
		/// It acknowledges the window's own change.
		ack:     bool,
	},
	/// `doc` was written.
	Saved {
		/// The document.
		doc:   u64,
		/// The file as written.
		disk:  Disk,
		/// The replica matches the disk (nothing changed since).
		clean: bool,
	},
	/// Saving `doc` failed.
	SaveFailed {
		/// The document.
		doc:     u64,
		/// The Save As that failed, `None` for the file's own save; an older hub
		/// tells neither apart ([`Files::names_failed_saves`]).
		to:      Option<String>,
		/// Why.
		failure: SaveFailure,
	},
	/// `doc`'s file changed outside: `Reloaded` after the `Edited` that
	/// brought the replica to the disk's text, `Modified` for the conflict
	/// bar, `Deleted` for the deleted bar, `Binary` when it holds binary
	/// content now or another buffer has its path (`doc` is closed: the file
	/// opens afresh; not `clean`, only this window has the text here).
	Changed {
		/// The document.
		doc:   u64,
		/// The file now.
		disk:  Option<Disk>,
		/// What happened.
		kind:  DiskChange,
		/// The replica matches the disk.
		clean: bool,
	},
	/// The hub will not take changes to `doc` (the host lets this window
	/// only view): the block goes read-only.
	Refused {
		/// The document.
		doc:    u64,
		/// Why.
		reason: String,
	},
	/// `doc`'s stored versions in its repository (`None`: none); `staged`
	/// answers this window's [`Files::stage`].
	Git {
		/// The document.
		doc:    u64,
		/// The index and `HEAD` versions.
		bases:  Option<GitBases>,
		/// A stage ran: staged, or why not.
		staged: Option<Result<(), String>>,
	},
	/// Files search `ticket` ([`Files::search`]) found since its last
	/// piece; `done` ends it.
	Found {
		/// The search.
		ticket: u64,
		/// The folder searched (`files`' paths are below it), as its host
		/// spells it.
		root:   String,
		/// The files, with their matching lines.
		files:  Vec<stencil_files::search::File>,
		/// The search ended.
		done:   bool,
		/// It ended at a bound: the files are the first ones found.
		capped: bool,
	},
	/// Summary of a project-wide replace (`Files::replace`).
	Replaced {
		/// The replace request ticket.
		ticket:               u64,
		/// Number of files modified.
		files_changed:        u32,
		/// Total matches replaced.
		replacements:         u32,
		/// Open buffers updated via OT edits.
		open_buffers_updated: u32,
		/// Any per-file errors.
		errors:               Vec<ReplaceError>,
	},
	/// Answer to a format request (`Files::format`).
	Formatted {
		/// The format request ticket.
		ticket:    u64,
		/// Formatted text (`None` on failure).
		text:      Option<String>,
		/// Formatter name.
		formatter: String,
		/// Error message on failure.
		error:     Option<String>,
	},
	/// Ranked workspace symbols (`Files::workspace_symbols`).
	WorkspaceSymbols {
		/// The workspace symbols request ticket.
		ticket:  u64,
		/// Project root directory.
		root:    String,
		/// Matching symbols, best first.
		symbols: Vec<stencil_files::symbols::WorkspaceSymbol>,
		/// Indexing finished.
		done:    bool,
	},
	/// The image [`Files::save_note_image`] sent is kept with its note.
	NoteImage {
		/// The request.
		ticket: u64,
		/// What the note's text links to.
		name:   String,
	},
	/// Request `ticket` failed (an open: the document is gone).
	Failed {
		/// The request.
		ticket: u64,
		/// Why ([`Error::Binary`]: read it with [`Files::bytes`]).
		error:  Error,
		/// Whether the link lost the request.
		kind:   Failure,
	},
	/// Answer to [`Files::lsp_request`] `ticket`.
	LspResponse {
		/// The request ticket.
		ticket:       u64,
		/// Whether the request succeeded.
		ok:           bool,
		/// JSON payload (or error message string when `!ok`).
		payload_json: String,
	},
	/// Answer to a read-only query by path.
	LspQueryResponse {
		/// The request ticket.
		ticket:       u64,
		/// Whether the request succeeded.
		ok:           bool,
		/// JSON result or an encoded error string.
		payload_json: String,
	},
	/// Diagnostics published by a language server for open document `doc`.
	LspDiagnostics {
		/// The document.
		doc:         u64,
		/// Diagnostics with UTF-8 byte ranges.
		diagnostics: Vec<LspDiagnostic>,
	},
	/// A disconnected host's reported server states are no longer current, and
	/// what the window still meant to send it is not sent.
	LspDisconnected {
		/// The host whose link went away.
		host: HostId,
	},
	/// Language server lifecycle status for an open document on its owning host.
	LspStatus {
		/// The client document resolved from (host, hub handle).
		doc:          u64,
		/// Server registry name.
		server:       String,
		/// Language ID.
		language:     String,
		/// Workspace root path string.
		workspace:    String,
		/// Server status.
		status:       stencil_lsp::ServerStatus,
		/// Negotiated capabilities once ready.
		capabilities: Option<stencil_lsp::types::ServerCapabilities>,
	},
}

/// How a host's hub is reached.
enum Link {
	/// Its daemon.
	Daemon {
		/// What its news carries ([`Files::poll`] hears only the host's
		/// current link).
		id:     u64,
		/// The daemon connection.
		client: Client,
		/// Connected now.
		up:     bool,
	},
	/// A hub in this process (shared by its windows).
	#[cfg(native)]
	Hub {
		/// What its news carries, as a daemon link's.
		id:   u64,
		/// The hub.
		hub:  Arc<Hub>,
		/// This window's connection to it.
		conn: u64,
	},
}

#[cfg(native)]
impl Drop for Link {
	fn drop(&mut self) {
		if let Self::Hub { hub, conn, .. } = self {
			hub.leave(*conn);
		}
	}
}

impl Link {
	/// Sends `request` (dropped while the link is down: opens and documents
	/// are replayed or resumed when it is back, reads fail instead:
	/// [`Files::fail_reads`]).
	fn send(&self, request: Request) {
		match self {
			Self::Daemon { client, up: true, .. } => client.file(request),
			Self::Daemon { up: false, .. } => {},
			#[cfg(native)]
			Self::Hub { hub, conn, .. } => hub.request(*conn, request),
		}
	}

	/// What its news carries.
	const fn id(&self) -> u64 {
		match self {
			Self::Daemon { id, .. } => *id,
			#[cfg(native)]
			Self::Hub { id, .. } => *id,
		}
	}

	/// Whether its hub has buffers follow a rename ([`Request::Moved`]).
	fn follows(&self) -> bool {
		match self {
			Self::Daemon { client, .. } => client.level() >= MOVED_LEVEL,
			#[cfg(native)]
			Self::Hub { .. } => true,
		}
	}

	/// Whether its hub takes [`Request::Recover`].
	fn recovers(&self) -> bool {
		match self {
			Self::Daemon { client, .. } => client.level() >= RECOVER_LEVEL,
			#[cfg(native)]
			Self::Hub { .. } => true,
		}
	}

	/// Whether requests go through now.
	const fn up(&self) -> bool {
		match self {
			Self::Daemon { up, .. } => *up,
			#[cfg(native)]
			Self::Hub { .. } => true,
		}
	}
}

/// A request waiting for its answer.
enum Ticket {
	/// Opening document (same id).
	Open,
	/// Resuming document `doc`.
	Resume(u64),
	/// Resuming document `doc`, asked for once more since: the copy that comes
	/// is let go of, its unsaved text left to the later one.
	Left(u64),
	/// Resuming a document closed since with unsaved changes shown, so asked
	/// about: the copy that comes closes with them.
	Closed(HostId),
	/// Giving note `doc` back the text it had of the lost buffer `handle`, as
	/// this replica of it ([`Lost`]).
	Recover(u64, u64, u64),
	/// Bytes of a file on a host, asked a window at a time.
	Bytes(Reading),
	/// A preview PNG on a host and how many bytes have been accepted.
	Thumbnail(HostId, u64),
	/// A stat of a path on a host.
	Stat(HostId),
	/// A binary document's file followed on a host ([`Files::watch`]), by
	/// the path the hub is asked, and the one it last named.
	Watch(HostId, String, Option<String>),
	/// A project search on a host ([`Files::search`]).
	Search(HostId),
	/// An LSP code-intelligence request on a host ([`Files::lsp_request`]).
	Lsp(HostId),
	LspQuery(HostId),
	/// A project replace on a host ([`Files::replace`]).
	Replace(HostId),
	/// A format request on a host ([`Files::format`]).
	Format(HostId),
	/// A workspace symbol query on a host ([`Files::workspace_symbols`]).
	WorkspaceSymbols(HostId),
	/// An image sent to a note on a host ([`Files::save_note_image`]).
	NoteImage(HostId),
}

impl Ticket {
	/// The host of a one-off request (bytes, a stat, a note's image): not
	/// sent again when its link comes back, so failed when it drops.
	const fn read_on(&self) -> Option<HostId> {
		match self {
			Self::Bytes(Reading { host, .. })
			| Self::Thumbnail(host, _)
			| Self::Stat(host)
			| Self::Search(host)
			| Self::Lsp(host)
			| Self::LspQuery(host)
			| Self::Replace(host)
			| Self::Format(host)
			| Self::WorkspaceSymbols(host)
			| Self::NoteImage(host) => Some(*host),
			Self::Open
			| Self::Resume(_)
			| Self::Left(_)
			| Self::Closed(_)
			| Self::Recover(..)
			| Self::Watch(..) => None,
		}
	}
}

/// The most a read of bytes ([`Files::bytes`]) asks a hub for at once.
pub(super) const READ_WINDOW: u64 = 4 << 20;
/// The most windows of bytes asked of one host's hub and not all come yet:
/// with every other reply, well inside the budget past which its service
/// drops the link.
const READS_IN_FLIGHT: usize = 2;

/// A read of a file's bytes ([`Ticket::Bytes`]).
struct Reading {
	/// The host.
	host:   HostId,
	/// The file, as the hub is asked.
	path:   String,
	/// The first byte not asked for yet.
	next:   u64,
	/// The end of the bytes wanted (clamped by the hub to the file's size).
	end:    u64,
	/// A window was asked for and its last piece has not come.
	asking: bool,
}

/// A request held until the window's own changes are acknowledged.
enum Held {
	/// Save (As).
	Save {
		/// Save As.
		to:          Option<String>,
		/// Overwrite this disk content.
		over:        Option<u64>,
		/// Create missing parent directories.
		create_dirs: bool,
	},
	/// Revert.
	Revert,
	/// Let go of restored text.
	Discard,
	/// Reopen in an encoding.
	Reopen(String),
	/// Let go of the buffer (after the window's last changes reached it).
	Close,
}

/// The largest note given back to a hub whole ([`Request::Recover`]), well
/// inside what one frame may carry; a larger one's own changes go as edits.
const MAX_RECOVER: usize = 64 << 20;

/// Lost buffers whose text is kept per note, for hubs that fail one after
/// the other.
const MAX_LOST: usize = 8;

/// Renames kept per window for hubs that have not answered.
const MAX_RENAMES: usize = 256;

/// A rename this window made that its host's hub has not answered.
struct Rename {
	/// The request.
	id:   u64,
	/// The host.
	host: HostId,
	/// The old path.
	from: String,
	/// The new one.
	to:   String,
	/// It was sent once: what is at the old path may be another file by now.
	sent: bool,
}

/// Whether `path` is a Windows one: only there a backslash separates.
fn is_windows(path: &str) -> bool {
	path.as_bytes().get(1) == Some(&b':') || path.starts_with(r"\\")
}

/// Whether `a` and `b` are one path, whichever way a Windows one separates.
pub fn same_path(a: &str, b: &str) -> bool {
	a == b || is_windows(a) && is_windows(b) && a.replace('\\', "/") == b.replace('\\', "/")
}

/// Where `path` is once `from`, itself or a folder holding it, is `to`.
/// Windows separates with either slash and does not tell case apart.
fn renamed(path: &str, from: &str, to: &str) -> Option<String> {
	let windows = is_windows(path) && is_windows(from);
	let (head, rest) = path.split_at_checked(from.len())?;
	let same = if windows {
		let slashed = |s: &str| s.replace('\\', "/");
		slashed(head).eq_ignore_ascii_case(&slashed(from))
	} else {
		head == from
	};
	(same && (rest.is_empty() || rest.starts_with('/') || windows && rest.starts_with('\\')))
		.then(|| format!("{to}{rest}"))
}

/// A note's text that was not on disk, as far as this window knew, when the
/// buffer it came from was lost: kept until a hub took it back.
struct Lost {
	/// The text (`None` until the app hands it over: [`Files::keep`]).
	text:    Option<Rope>,
	/// [`Doc::base`] then.
	base:    Option<Disk>,
	/// The handle the buffer had.
	handle:  u64,
	/// The replica id the window had in it.
	replica: u64,
	/// The last version of it the window saw.
	version: u64,
	/// The text holds changes that hub never acknowledged.
	pending: bool,
	/// The hub linked now was given it.
	given:   bool,
}

/// One open document's sync state.
struct Doc {
	/// Its host.
	host:          HostId,
	/// Its path (canonical once the hub answered).
	path:          String,
	/// The hub's handle (`None` until the open is answered).
	handle:        Option<u64>,
	/// The window's replica id at the hub.
	replica:       u64,
	/// Pending, in flight, acknowledged.
	sync:          ot::Client,
	/// The hub version that matched the disk.
	clean:         Option<u64>,
	/// Text observed at that clean version, for edits still on the way.
	checkpoint:    Option<(u64, Rope)>,
	/// The latest observed replica matches its checkpoint.
	at_checkpoint: bool,
	/// The disk state the replica grew from (`None`: not known, or the disk
	/// changed under it).
	base:          Option<Disk>,
	/// The replica holds the whole text.
	loaded:        bool,
	/// What the hub last said of the loaded buffer, its version and size: a
	/// text sent whole once more after it starts from there.
	latest:        Option<(Meta, u64, u64)>,
	/// Its file was renamed after the open under way was asked.
	astray:        bool,
	/// A note's texts to give back to its hub, oldest first.
	lost:          Vec<Lost>,
	/// Asked to create the file when missing.
	create:        bool,
	/// The size loading, for progress.
	total:         u64,
	/// Requests waiting for the window's changes to be acknowledged.
	held:          Vec<Held>,
	/// It was read again and the app has not put its text back yet
	/// ([`Files::settled`]): what is held waits for that too.
	settling:      bool,
	/// A resume is answered by this ticket.
	resuming:      Option<u64>,
	/// The hub refused its changes.
	refused:       bool,
}

/// The window's file contents on every host (see the [module docs](self)).
pub struct Files {
	/// Links by host.
	links:      HashMap<HostId, Link>,
	/// What the links heard: the host, the link's id, the news.
	inbox:      flume::Receiver<(HostId, u64, Inbound)>,
	/// The sending end the links push into.
	outbox:     flume::Sender<(HostId, u64, Inbound)>,
	/// Wakes the window when an in-process hub answers.
	wake:       stencil_thread::Later,
	/// Documents by id.
	docs:       HashMap<u64, Doc>,
	/// Documents by host and hub handle.
	by_handle:  HashMap<(HostId, u64), u64>,
	/// Requests in flight by id.
	tickets:    HashMap<u64, Ticket>,
	/// The next ticket.
	next:       u64,
	/// Events not drained yet.
	events:     Vec<FileEvent>,
	/// Note deletions waiting for their host's link.
	deletions:  Vec<(HostId, String)>,
	/// Renames not answered yet, in order.
	renames:    Vec<Rename>,
	/// The paths documents and watches had before renames made with their
	/// link down, by id: a hub too old to follow renames is asked by those.
	before:     HashMap<u64, String>,
	/// Makes this window's renames its own at any hub ([`Request::Moved`]).
	seed:       u64,
	/// Preferences this window has supplied, replayed before documents resume.
	lsp_config: Option<stencil_lsp::LspConfig>,
}

impl std::fmt::Debug for Files {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Files")
			.field("docs", &self.docs.len())
			.finish_non_exhaustive()
	}
}

impl Default for Files {
	fn default() -> Self {
		Self::new()
	}
}

impl Files {
	/// No links, no documents.
	pub fn new() -> Self {
		let (outbox, inbox) = flume::unbounded();
		Self {
			links: HashMap::new(),
			inbox,
			outbox,
			wake: stencil_thread::Later::default(),
			docs: HashMap::new(),
			by_handle: HashMap::new(),
			tickets: HashMap::new(),
			next: 1,
			events: Vec::new(),
			deletions: Vec::new(),
			renames: Vec::new(),
			before: HashMap::new(),
			seed: crate::canvas::client::client_id(),
			lsp_config: None,
		}
	}

	/// How an in-process hub wakes the window (daemon links wake it
	/// themselves).
	pub fn set_wake(&self, wake: Wake) {
		self.wake.set(wake);
	}

	/// Host `host`'s files go through its daemon `client`, in place of any
	/// link it had (ended as [`Self::disconnect`] ends one); documents
	/// already open there resume.
	pub fn connect(&mut self, host: HostId, client: &Client) {
		self.disconnect(host);
		let (id, outbox) = (self.ticket(), self.outbox.clone());
		client.set_files(Some(Arc::new(move |inbound| {
			outbox.send((host, id, inbound)).ok();
		})));
		self
			.links
			.insert(host, Link::Daemon { id, client: client.clone(), up: true });
		self.resume(host);
	}

	/// Host `host`'s files go through `hub`, a hub in this process (one per
	/// process, shared by its windows: [`Hub::start`]), in place of any link
	/// it had; documents already open there resume.
	#[cfg(native)]
	pub fn in_process(&mut self, host: HostId, hub: &Arc<Hub>) {
		self.disconnect(host);
		let (id, outbox, wake) = (self.ticket(), self.outbox.clone(), self.wake.clone());
		let conn = hub.attach(
			Access::Edit,
			Sink::Values(Arc::new(move |reply| {
				outbox.send((host, id, Inbound::Reply(reply))).ok();
				Wake::Later(wake.clone()).wake();
			})),
		);
		self
			.links
			.insert(host, Link::Hub { id, hub: Arc::clone(hub), conn });
		self.resume(host);
	}

	/// Makes in-process hubs write what is not on disk yet ([`Hub::flush`]:
	/// notes saved, other unsaved text journaled) before the process quits;
	/// a daemon's hub outlives the window and writes by itself.
	#[cfg(native)]
	pub fn flush(&self) {
		for link in self.links.values() {
			if let Link::Hub { hub, .. } = link
				&& let Err(error) = hub.flush()
			{
				tracing::error!(error = %error, "cannot write every open file before quitting");
			}
		}
	}

	/// Host `host` is gone (removed, or its daemon lost): its documents
	/// stay, their changes queued, until it connects again; what its link
	/// still says is not heard.
	pub fn disconnect(&mut self, host: HostId) {
		if let Some(link) = self.links.remove(&host) {
			match &link {
				Link::Daemon { client, .. } => client.set_files(None),
				#[cfg(native)]
				Link::Hub { .. } => {},
			}
			self.events.push(FileEvent::LspDisconnected { host });
		}
		self.fail_reads(host, "the host is not connected");
	}

	/// Fails `host`'s reads in flight (bytes, stats) with `why`: its link
	/// dropped them, and unlike opens they are not sent again, so their
	/// askers would wait forever.
	fn fail_reads(&mut self, host: HostId, why: &str) {
		let lost: Vec<u64> = self
			.tickets
			.iter()
			.filter(|(_, t)| t.read_on() == Some(host))
			.map(|(&id, _)| id)
			.collect();
		for ticket in lost {
			self.fail(ticket, Error::Io(why.to_owned()), Failure::Interrupted);
		}
	}

	/// A new ticket.
	const fn ticket(&mut self) -> u64 {
		let ticket = self.next;
		self.next += 1;
		ticket
	}

	/// Opens `file` as text (`create`: a missing file opens as a new, empty
	/// buffer). The ticket names the document from now on; its
	/// [`FileEvent::Meta`] and `Chunk`s follow, or [`FileEvent::Failed`].
	pub fn open(&mut self, file: &FileRef, create: bool) -> u64 {
		let doc = self.ticket();
		let path = path_string(&file.path);
		self.docs.insert(doc, Doc {
			host: file.host,
			path: path.clone(),
			handle: None,
			replica: 0,
			sync: ot::Client::new(0),
			clean: None,
			checkpoint: None,
			at_checkpoint: false,
			base: None,
			loaded: false,
			latest: None,
			astray: false,
			lost: Vec::new(),
			create,
			total: 0,
			held: Vec::new(),
			settling: false,
			resuming: None,
			refused: false,
		});
		self.tickets.insert(doc, Ticket::Open);
		self.ask(file.host, doc, Request::Open { id: doc, path, create });
		doc
	}

	/// Whether requests to host `host`'s hub go through now: it is linked
	/// and its link is up (a read asked otherwise fails at once).
	pub fn reaches(&self, host: HostId) -> bool {
		self.links.get(&host).is_some_and(Link::up)
	}

	/// Reads bytes `range` of `file` (binary files, images): the answer
	/// comes as [`FileEvent::Bytes`] pieces of at most 1 MiB, asked a
	/// window at a time (see the module docs).
	pub fn bytes(&mut self, file: &FileRef, range: Range<u64>) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(
			ticket,
			Ticket::Bytes(Reading {
				host:   file.host,
				path:   path_string(&file.path),
				next:   range.start,
				end:    range.end.max(range.start),
				asking: false,
			}),
		);
		self.ask_reads(file.host);
		ticket
	}

	/// Stops read `ticket` ([`Self::bytes`]): no more of it is asked for,
	/// and what still comes of the window in flight is dropped.
	pub fn cancel_bytes(&mut self, ticket: u64) {
		if let Some(Ticket::Bytes(reading)) = self.tickets.get(&ticket) {
			let host = reading.host;
			self.tickets.remove(&ticket);
			self.ask_reads(host);
		}
	}

	/// Asks `host`'s hub for the next window of its reads waiting, oldest
	/// first, while fewer than [`READS_IN_FLIGHT`] are on their way.
	fn ask_reads(&mut self, host: HostId) {
		loop {
			let mut asking = 0;
			let mut waiting: Option<u64> = None;
			for (&ticket, t) in &self.tickets {
				if let Ticket::Bytes(reading) = t
					&& reading.host == host
				{
					if reading.asking {
						asking += 1;
					} else if waiting.is_none_or(|w| ticket < w) {
						waiting = Some(ticket);
					}
				}
			}
			let Some(ticket) = waiting.filter(|_| asking < READS_IN_FLIGHT) else {
				return;
			};
			let Some(Ticket::Bytes(reading)) = self.tickets.get_mut(&ticket) else {
				return;
			};
			let len = reading.end.saturating_sub(reading.next).min(READ_WINDOW);
			let request =
				Request::Bytes { id: ticket, path: reading.path.clone(), offset: reading.next, len };
			reading.next += len;
			reading.asking = true;
			// A link that is down fails the read, which then waits no more.
			self.ask(host, ticket, request);
		}
	}

	/// Asks the owning host for `file`'s preview PNG, never its source
	/// bytes. An older daemon would ignore the request, so fail it locally.
	pub fn thumbnail(&mut self, file: &FileRef) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Thumbnail(file.host, 0));
		if let Some(Link::Daemon { client, .. }) = self.links.get(&file.host)
			&& client.level() < crate::daemon::wire::THUMBNAIL_LEVEL
		{
			self.fail(
				ticket,
				Error::Io(String::from("the host does not support thumbnails")),
				Failure::Answered,
			);
		} else {
			self.ask(file.host, ticket, Request::Thumbnail {
				id:   ticket,
				path: path_string(&file.path),
			});
		}
		ticket
	}

	/// Has the hub of note `file`'s host keep `png` with it:
	/// [`FileEvent::NoteImage`], or [`FileEvent::Failed`]. An older daemon
	/// would ignore the request, so fail it locally.
	pub fn save_note_image(&mut self, file: &FileRef, png: bytes::Bytes) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::NoteImage(file.host));
		if let Some(Link::Daemon { client, .. }) = self.links.get(&file.host)
			&& client.level() < crate::daemon::wire::NOTE_IMAGE_LEVEL
		{
			self.fail(
				ticket,
				Error::Io(String::from("the host does not keep images with notes")),
				Failure::Answered,
			);
		} else {
			self.ask(file.host, ticket, Request::SaveNoteImage {
				id: ticket,
				path: path_string(&file.path),
				png,
			});
		}
		ticket
	}

	/// What `file` is: [`FileEvent::Stat`].
	pub fn stat(&mut self, file: &FileRef) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Stat(file.host));
		let path = path_string(&file.path);
		self.ask(file.host, ticket, Request::Stat { id: ticket, path });
		ticket
	}

	/// Follows binary document `doc`'s `file` on disk (the hub refused it as
	/// text, [`Error::Binary`], and keeps no buffer for it):
	/// [`FileEvent::Watched`] now and after every change, until `doc`
	/// closes ([`Self::close`]).
	pub fn watch(&mut self, doc: u64, file: &FileRef) {
		if self.tickets.contains_key(&doc) {
			return;
		}
		let path = path_string(&file.path);
		// Without a link now, its next one sends it ([`Self::resume`]).
		if let Some(link) = self.links.get(&file.host) {
			link.send(Request::Watch { id: doc, path: path.clone() });
		}
		self
			.tickets
			.insert(doc, Ticket::Watch(file.host, path, None));
	}

	/// Finds `query` in the files of the project holding `dir` on `host`
	/// using default [`stencil_files::search::SearchOptions`].
	pub fn search(&mut self, host: HostId, dir: &Path, query: &str) -> u64 {
		self.search_with_options(host, dir, query, stencil_files::search::SearchOptions::default())
	}

	/// Finds `query` in the files of the project holding `dir` on `host`
	/// with explicit `options`.
	pub fn search_with_options(
		&mut self,
		host: HostId,
		dir: &Path,
		query: &str,
		options: stencil_files::search::SearchOptions,
	) -> u64 {
		let before: Vec<u64> = self
			.tickets
			.iter()
			.filter(|(_, t)| matches!(t, Ticket::Search(_)))
			.map(|(&id, _)| id)
			.collect();
		for ticket in before {
			self.end_search(ticket);
		}
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Search(host));
		if let Some(Link::Daemon { client, .. }) = self.links.get(&host)
			&& !client.runs_search()
		{
			let why = "the host runs an older Tern that cannot search; update it";
			self.fail(ticket, Error::Io(String::from(why)), Failure::Answered);
			return ticket;
		}
		let request =
			Request::Search { id: ticket, dir: path_string(dir), query: query.to_owned(), options };
		self.ask(host, ticket, request);
		ticket
	}

	/// Stops search `ticket` ([`Self::search`]); nothing more is heard of
	/// it.
	pub fn end_search(&mut self, ticket: u64) {
		let Some(Ticket::Search(host)) = self.tickets.get(&ticket) else {
			return;
		};
		if let Some(link) = self.links.get(host) {
			link.send(Request::EndSearch { id: ticket });
		}
		self.tickets.remove(&ticket);
	}

	/// The effective configuration sent to host hubs, including user command
	/// overrides.
	pub fn lsp_config(&self) -> Option<&stencil_lsp::LspConfig> {
		self.lsp_config.as_ref()
	}

	/// Pushes `config` to every linked host's file hub (if it differs from the
	/// last pushed config).
	pub fn set_lsp_config(&mut self, config: stencil_lsp::LspConfig) {
		if self.lsp_config.as_ref() != Some(&config) {
			for link in self.links.values().filter(|link| link.up()) {
				link.send(Request::LspConfig { config: config.clone() });
			}
			self.lsp_config = Some(config);
		}
	}

	/// Whether position-based requests will see the same text as the local
	/// editor.
	pub fn lsp_synced(&self, doc: u64) -> bool {
		self.docs.get(&doc).is_some_and(|d| {
			d.handle.is_some()
				&& d.resuming.is_none()
				&& d.sync.is_synced()
				&& self.links.get(&d.host).is_some_and(Link::up)
		})
	}

	/// Sends an LSP code-intelligence request for open document `doc`.
	/// Returns `None` if `doc` is not yet bound to a hub handle.
	pub fn lsp_request(
		&mut self,
		doc: u64,
		method: impl Into<String>,
		params_json: impl Into<String>,
	) -> Option<u64> {
		let d = self.docs.get(&doc)?;
		let handle = d.handle?;
		let host = d.host;
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Lsp(host));
		self.ask(host, ticket, Request::LspRequest {
			id: ticket,
			handle,
			path: None,
			method: method.into(),
			params_json: params_json.into(),
		});
		Some(ticket)
	}

	/// Sends a host-wide LSP request (e.g. `restart` or `applyWorkspaceEdit`)
	/// without requiring a specific document handle.
	pub fn lsp_host_request(
		&mut self,
		host: HostId,
		method: impl Into<String>,
		params_json: impl Into<String>,
	) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Lsp(host));
		self.ask(host, ticket, Request::LspRequest {
			id:          ticket,
			handle:      0,
			path:        None,
			method:      method.into(),
			params_json: params_json.into(),
		});
		ticket
	}

	/// Queries a host file without opening an editor for it.
	pub fn lsp_query(
		&mut self,
		host: HostId,
		path: String,
		method: &str,
		params_json: String,
	) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::LspQuery(host));
		self.ask(host, ticket, Request::LspRequest {
			id: ticket,
			handle: 0,
			path: Some(path),
			method: method.to_owned(),
			params_json,
		});
		ticket
	}

	/// Cancels an in-flight LSP request `ticket`.
	pub fn lsp_cancel(&mut self, ticket: u64) {
		if let Some(Ticket::Lsp(host) | Ticket::LspQuery(host)) = self.tickets.remove(&ticket)
			&& let Some(link) = self.links.get(&host)
		{
			link.send(Request::LspCancel { id: ticket });
		}
	}

	/// Replaces matches of `query` with `replacement` in `dir`'s project on
	/// `host` (open buffers updated via OT edits; unopened files written
	/// atomically).
	pub fn replace(
		&mut self,
		host: HostId,
		dir: &Path,
		query: &str,
		replacement: &str,
		options: stencil_files::search::SearchOptions,
		targets: Vec<ReplaceTarget>,
	) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Replace(host));
		let request = Request::Replace {
			id: ticket,
			dir: path_string(dir),
			query: query.to_owned(),
			replacement: replacement.to_owned(),
			options,
			targets,
		};
		self.ask(host, ticket, request);
		ticket
	}

	/// Formats `text` (or its selected byte range) on `host` using the
	/// formatter configured or detected for `path`.
	pub fn format(
		&mut self,
		host: HostId,
		path: &Path,
		text: String,
		selection: Option<Range<usize>>,
		command: Option<String>,
	) -> u64 {
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::Format(host));
		let request =
			Request::Format { id: ticket, path: path_string(path), text, selection, command };
		self.ask(host, ticket, request);
		ticket
	}

	/// Searches workspace symbols in `dir`'s project on `host`.
	pub fn workspace_symbols(&mut self, host: HostId, dir: &Path, query: &str, limit: u32) -> u64 {
		let before: Vec<u64> = self
			.tickets
			.iter()
			.filter(|(_, t)| matches!(t, Ticket::WorkspaceSymbols(_)))
			.map(|(&id, _)| id)
			.collect();
		for ticket in before {
			self.end_workspace_symbols(ticket);
		}
		let ticket = self.ticket();
		self.tickets.insert(ticket, Ticket::WorkspaceSymbols(host));
		let request = Request::WorkspaceSymbols {
			id: ticket,
			dir: path_string(dir),
			query: query.to_owned(),
			limit,
		};
		self.ask(host, ticket, request);
		ticket
	}

	/// Cancels workspace symbol query `ticket`.
	pub fn end_workspace_symbols(&mut self, ticket: u64) {
		let Some(Ticket::WorkspaceSymbols(host)) = self.tickets.get(&ticket) else {
			return;
		};
		if let Some(link) = self.links.get(host) {
			link.send(Request::EndWorkspaceSymbols { id: ticket });
		}
		self.tickets.remove(&ticket);
	}

	/// Sends `request` (answered by `ticket`) to `host`'s hub, or fails
	/// the ticket when the host has no link, or when it is a read and the
	/// link is down (a read is not sent again when it is back).
	fn ask(&mut self, host: HostId, ticket: u64, request: Request) {
		let read = self
			.tickets
			.get(&ticket)
			.is_some_and(|t| t.read_on().is_some());
		match self.links.get(&host) {
			Some(link) if link.up() || !read => link.send(request),
			Some(_) => self.fail(
				ticket,
				Error::Io(stencil_i18n::tr!("cli.files_client.the_host_s_link_is_down").into_owned()),
				Failure::Interrupted,
			),
			None => self.fail(
				ticket,
				Error::Io(stencil_i18n::tr!("cli.files_client.the_host_is_not_connected").into_owned()),
				Failure::Interrupted,
			),
		}
	}

	/// Ends request `ticket` with `error`.
	fn fail(&mut self, ticket: u64, error: Error, kind: Failure) {
		let what = self.tickets.remove(&ticket);
		if matches!(what, Some(Ticket::LspQuery(_))) {
			self.events.push(FileEvent::LspQueryResponse {
				ticket,
				ok: false,
				payload_json: r#""disconnected: the host is not connected""#.to_owned(),
			});
			return;
		}
		if matches!(what, Some(Ticket::Open)) {
			self.forget(ticket);
		}
		self.events.push(FileEvent::Failed { ticket, error, kind });
		if matches!(what, Some(Ticket::Thumbnail(..) | Ticket::NoteImage(_))) {
			// A disconnected or older host never sends a reply to wake the
			// Files subscriber that delivers this request's answer.
			Wake::Later(self.wake.clone()).wake();
		}
	}

	/// Drops document `doc`'s state.
	fn forget(&mut self, doc: u64) {
		if let Some(d) = self.docs.remove(&doc)
			&& let Some(handle) = d.handle
		{
			self.by_handle.remove(&(d.host, handle));
		}
	}

	/// The window changed `doc`'s replica by `changes` (against the text
	/// before them): they go to the hub.
	pub fn edit(&mut self, doc: u64, changes: &ChangeSet) {
		let _span = tracing::trace_span!("file_client_edit", id = doc).entered();
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		d.sync.local(changes);
		d.at_checkpoint = false;
		self.pump(doc);
	}

	/// Reads `doc` again from its hub once its replica is out of step with
	/// it (a change that does not fit the text here): the hub's text comes
	/// as after a lost buffer ([`FileEvent::Reopened`]), and the text here
	/// becomes the conflict's "mine". Applying the change anyway crashed.
	pub fn resync(&mut self, doc: u64) {
		tracing::warn!(id = doc, "file replica out of step with its host; reading it again");
		self.read_again(doc);
	}

	/// Opens `doc` again by its path, in place of the buffer it has.
	fn read_again(&mut self, doc: u64) {
		let old = self.part(doc);
		self.ask_open(doc);
		// The window still shows the file: unsaved changes stay for the open,
		// which the hub may get to after this.
		if let Some(d) = self.docs.get(&doc)
			&& let (Some(handle), Some(link)) = (old, self.links.get(&d.host))
		{
			link.send(Request::Close { handle, replica: d.replica, unseen: true });
		}
	}

	/// Takes `doc` off its hub's buffer, to be opened again under a ticket of
	/// its own; the handle it had.
	fn part(&mut self, doc: u64) -> Option<u64> {
		let ticket = self.ticket();
		let d = self.docs.get_mut(&doc)?;
		if let Some(before) = d.resuming.replace(ticket)
			&& let Some(before) = self.tickets.get_mut(&before)
		{
			*before = Ticket::Left(doc);
		}
		self.tickets.insert(ticket, Ticket::Resume(doc));
		let old = d.handle.take();
		if let Some(handle) = old {
			self.by_handle.remove(&(d.host, handle));
		}
		old
	}

	/// Asks for `doc`, which has no buffer, by its path: under the ticket it
	/// is read again with, else its own.
	fn ask_open(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		d.astray = false;
		let (host, id) = (d.host, d.resuming.unwrap_or(doc));
		let request = Request::Open { id, path: d.path.clone(), create: d.create };
		self.ask(host, id, request);
	}

	/// The app put `doc`'s text back after it was read again
	/// ([`FileEvent::Reopened`], once [`FileEvent::Loaded`]): what was asked
	/// meanwhile goes on. Unless `stands`, the file is not the one the text
	/// was changed from: saves asked before that was known are dropped, and
	/// how many were.
	pub fn settled(&mut self, doc: u64, stands: bool) -> usize {
		let Some(d) = self.docs.get_mut(&doc) else {
			return 0;
		};
		if !std::mem::take(&mut d.settling) {
			return 0;
		}
		let asked = d.held.len();
		if !stands {
			d.held
				.retain(|held| !matches!(held, Held::Save { to: None, .. }));
		}
		let dropped = asked - d.held.len();
		self.pump(doc);
		dropped
	}

	/// `from`, a file or a folder, was renamed or moved to `to` on its host:
	/// the host's buffers of the files there follow, in every window
	/// ([`FileEvent::Moved`]). Nothing for a hub too old to.
	pub fn moved(&mut self, from: &FileRef, to: &FileRef) {
		let id = self.ticket();
		let host = from.host;
		let (from, to) = (path_string(&from.path), path_string(&to.path));
		let link = self.links.get(&host).filter(|l| l.up());
		if link.is_some_and(|l| !l.follows()) {
			return;
		}
		let up = link.is_some();
		// What is asked by its path from now on is asked by the new one; an
		// open under way still names the old one.
		for (&doc, d) in &mut self.docs {
			if d.host == host
				&& d.handle.is_none()
				&& let Some(path) = renamed(&d.path, &from, &to)
			{
				let before = std::mem::replace(&mut d.path, path);
				if !up {
					self.before.entry(doc).or_insert(before);
				}
				d.astray = up;
			}
		}
		for (&id, ticket) in &mut self.tickets {
			if let Ticket::Watch(h, asked, _) = ticket
				&& *h == host
				&& let Some(path) = renamed(asked, &from, &to)
			{
				let before = std::mem::replace(asked, path);
				if !up {
					self.before.entry(id).or_insert(before);
				}
			}
		}
		// Moved on before a hub heard of it: one rename.
		if let Some(last) = self.renames.last_mut()
			&& last.host == host
			&& !last.sent
			&& last.to == from
		{
			last.to = to;
			if last.from == last.to {
				self.renames.pop();
			}
		} else {
			if self.renames.len() == MAX_RENAMES {
				self.renames.remove(0);
			}
			self
				.renames
				.push(Rename { id, host, from, to, sent: false });
		}
		if up {
			self.tell_renames(host, id);
		}
	}

	/// Tells `host`'s hub, linked now, the renames from request `since` on.
	/// One too old to follow them is told nothing, and asked by the paths from
	/// before them.
	fn tell_renames(&mut self, host: HostId, since: u64) {
		let Some(link) = self.links.get(&host).filter(|l| l.up()) else {
			return;
		};
		let follows = link.follows();
		self.before.retain(|id, before| {
			let path = match (self.docs.get_mut(id), self.tickets.get_mut(id)) {
				(Some(d), _) if d.host == host => &mut d.path,
				(None, Some(Ticket::Watch(h, path, _))) if *h == host => path,
				(None, None) => return false,
				_ => return true,
			};
			if !follows {
				*path = std::mem::take(before);
			}
			false
		});
		if follows {
			for r in &mut self.renames {
				if r.host == host && r.id >= since {
					link.send(Request::Moved {
						id:    r.id,
						key:   self.seed.wrapping_add(r.id),
						// Only one told as it is made is about what is there now.
						fresh: since == r.id,
						from:  r.from.clone(),
						to:    r.to.clone(),
					});
					r.sent = true;
				}
			}
		} else {
			self.renames.retain(|r| r.host != host);
		}
	}

	/// Keeps `text`, what note `doc`'s replica held when its buffer was lost
	/// ([`FileEvent::Reopened`]), until a hub took it back; nothing when all
	/// of it was on disk.
	pub fn keep(&mut self, doc: u64, text: Rope) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		let Some(at) = d.lost.iter().position(|l| l.text.is_none()) else {
			return;
		};
		if text.len() > MAX_RECOVER {
			d.lost.remove(at);
			return;
		}
		d.lost[at].text = Some(text);
		if d.lost.len() > MAX_LOST {
			// What a hub had acknowledged is the likelier one to be on disk.
			let at = d.lost.iter().position(|l| !l.pending).unwrap_or(0);
			d.lost.remove(at);
		}
		self.give_back(doc);
	}

	/// Whether note `doc`'s unsaved text goes back through its hub
	/// ([`Self::keep`]), which decides what becomes of it.
	pub fn keeps(&self, doc: u64) -> bool {
		self.docs.get(&doc).is_some_and(Doc::keeps)
	}

	/// Sends the texts note `doc` holds from lost buffers to its hub, once
	/// the note loaded there; each stays until the hub answers.
	fn give_back(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		let (Some(handle), Some(link)) = (d.handle, self.links.get(&d.host)) else {
			return;
		};
		if !link.up() || !link.recovers() || !d.loaded || d.resuming.is_some() || d.refused {
			return;
		}
		for lost in d.lost.iter_mut().filter(|l| !l.given) {
			let Some(text) = &lost.text else {
				continue;
			};
			lost.given = true;
			let id = self.next;
			self.next += 1;
			self
				.tickets
				.insert(id, Ticket::Recover(doc, lost.handle, lost.replica));
			link.send(Request::Recover {
				id,
				handle,
				base: lost.base,
				was: lost.handle,
				replica: lost.replica,
				version: lost.version,
				pending: lost.pending,
				text: text.snapshot(),
			});
		}
	}

	/// Saves `doc` (to `to` for Save As) once the window's changes are
	/// acknowledged; `over` is the disk content hash the user chose to
	/// overwrite after a [`SaveFailure::Changed`].
	pub fn save(&mut self, doc: u64, to: Option<PathBuf>, over: Option<u64>) {
		self.hold(doc, Held::Save { to: to.map(|p| path_string(&p)), over, create_dirs: false });
	}

	/// Whether `doc`'s hub says which save failed ([`FileEvent::SaveFailed`]).
	pub fn names_failed_saves(&self, doc: u64) -> bool {
		let link = self.docs.get(&doc).and_then(|d| self.links.get(&d.host));
		link.is_some_and(|link| match link {
			Link::Daemon { client, .. } => client.level() >= crate::daemon::wire::NOTE_IMAGE_LEVEL,
			#[cfg(native)]
			Link::Hub { .. } => true,
		})
	}

	/// [`Files::save`] that also creates missing parent directories (after
	/// [`Error::MissingParent`], the user chose "Create folders").
	pub fn save_creating(&mut self, doc: u64, to: Option<PathBuf>, over: Option<u64>) {
		self.hold(doc, Held::Save { to: to.map(|p| path_string(&p)), over, create_dirs: true });
	}

	/// Drops `doc`'s unsaved changes: its text becomes the disk's (as an
	/// [`FileEvent::Edited`] from [`Origin::Disk`]).
	pub fn revert(&mut self, doc: u64) {
		self.hold(doc, Held::Revert);
	}

	/// The user does not save `doc`'s unsaved changes: those restored after a
	/// restart go too once the last window closes it. Until then every window
	/// keeps its text, unlike [`Self::revert`].
	pub fn discard(&mut self, doc: u64) {
		self.hold(doc, Held::Discard);
	}

	/// Reads `doc`'s file again in `encoding` (an `encoding_rs` label),
	/// dropping unsaved changes.
	pub fn reopen(&mut self, doc: u64, encoding: &str) {
		self.hold(doc, Held::Reopen(encoding.to_owned()));
	}

	/// The window no longer shows `doc`: the last window closing a file
	/// drops its buffer, saved or not (ask before closing a dirty one), except
	/// restored text nobody changed or let go of ([`Self::discard`]).
	pub fn close(&mut self, doc: u64) {
		if let Some(Ticket::Watch(host, ..)) = self.tickets.get(&doc) {
			if let Some(link) = self.links.get(host) {
				link.send(Request::Unwatch { id: doc });
			}
			self.tickets.remove(&doc);
			return;
		}
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		// Changes not acknowledged yet still go first (a note closed right
		// after typing keeps its last keystrokes), as does text a lost
		// buffer had not written; the hub lets go after.
		let gives = d.keeps() && self.links.get(&d.host).is_none_or(Link::recovers);
		// So does the user's answer while the file is read again, even one the
		// hub has yet to name: a restarted hub keeps what it restored otherwise.
		// Nothing else held is sent any more. Text that had not all come was not
		// what the user answered about.
		let discards = d.sync.is_synced()
			&& !matches!(self.tickets.get(&doc), Some(Ticket::Open))
			&& self.links.get(&d.host).is_some_and(Link::up)
			&& d
				.held
				.iter()
				.any(|h| matches!(h, Held::Revert | Held::Discard));
		if discards {
			d.held = vec![Held::Discard];
			d.settling = false;
		}
		let waits = discards || d.handle.is_some() && (gives || !d.sync.is_synced());
		if waits && !d.refused {
			self.hold(doc, Held::Close);
			return;
		}
		if let (Some(handle), Some(link)) = (d.handle, self.links.get(&d.host)) {
			link.send(Request::Close { handle, replica: d.replica, unseen: self.unseen(doc) });
		}
		self.let_go(doc);
	}

	/// Whether the hub of `doc` may hold unsaved changes this window never
	/// showed, so did not ask about: its text has not all come, or it had none
	/// when its link went and has not heard from the hub since.
	fn unseen(&self, doc: u64) -> bool {
		matches!(self.tickets.get(&doc), Some(Ticket::Open))
			|| self
				.docs
				.get(&doc)
				.is_some_and(|d| d.resuming.is_some() && !d.dirty())
	}

	/// Drops closed document `doc` and the requests it has in flight.
	fn let_go(&mut self, doc: u64) {
		let Some(host) = self.docs.get(&doc).map(|d| d.host) else {
			return;
		};
		let seen = !self.unseen(doc);
		self.tickets.remove(&doc);
		self.tickets.retain(|_, ticket| match ticket {
			Ticket::Resume(d) | Ticket::Left(d) if *d == doc => {
				*ticket = Ticket::Closed(host);
				seen
			},
			Ticket::Recover(d, ..) => *d != doc,
			_ => true,
		});
		self.forget(doc);
	}

	/// Whether `doc`'s replica differs from the file on disk (never for a
	/// note: its hub saves it by itself).
	pub fn dirty(&self, doc: u64) -> bool {
		self.docs.get(&doc).is_some_and(Doc::dirty)
	}

	/// Observes the window's current text after a local edit or once all
	/// drained hub edits have been applied. `None` clears an unusable
	/// checkpoint.
	pub(crate) fn observe_text(&mut self, doc: u64, text: Option<&Rope>) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		let Some((version, text)) = d
			.clean
			.zip(text)
			.filter(|_| d.base.is_some() && d.loaded && d.resuming.is_none() && !d.is_note())
		else {
			d.checkpoint = None;
			d.at_checkpoint = false;
			return;
		};
		if version == d.sync.version() && d.sync.is_synced() {
			if d.checkpoint.as_ref().is_none_or(|(at, _)| *at != version) {
				d.checkpoint = Some((version, text.snapshot()));
			}
			d.at_checkpoint = true;
		} else {
			d.at_checkpoint = d
				.checkpoint
				.as_ref()
				.is_some_and(|(at, saved)| *at == version && saved == text);
		}
	}

	/// Stages `hunk` (a unified-diff hunk of `doc`'s text against its
	/// index) into its repository's index; the answer comes as a
	/// [`FileEvent::Git`] with `staged`.
	pub fn stage(&mut self, doc: u64, hunk: String) {
		let Some(d) = self.docs.get(&doc) else {
			return;
		};
		if let (Some(handle), Some(link)) = (d.handle, self.links.get(&d.host)) {
			link.send(Request::Stage { handle, hunk });
		}
	}

	/// Deletes note `file` (`note:<id>`) on its host for good: its text
	/// and its file. While the host's link is down the deletion waits and
	/// goes when it is back.
	pub fn delete_note(&mut self, file: &FileRef) {
		let path = path_string(&file.path);
		// Changes still on their way to it (a close waiting for them) go
		// with it.
		let gone: Vec<u64> = self
			.docs
			.iter()
			.filter(|(_, d)| d.host == file.host && d.path == path)
			.map(|(&id, _)| id)
			.collect();
		for doc in gone {
			self.let_go(doc);
		}
		match self.links.get(&file.host).filter(|l| l.up()) {
			Some(link) => link.send(Request::DeleteNote { path }),
			None => self.deletions.push((file.host, path)),
		}
	}

	/// Queues `held` for `doc` and sends it when nothing is unacknowledged.
	fn hold(&mut self, doc: u64, held: Held) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		if matches!(held, Held::Save { .. }) {
			d.checkpoint = None;
			d.at_checkpoint = false;
		}
		d.held.push(held);
		self.pump(doc);
	}

	/// Sends `doc`'s next change, or its held requests once it is in sync.
	fn pump(&mut self, doc: u64) {
		let Some(d) = self.docs.get_mut(&doc) else {
			return;
		};
		let (Some(handle), Some(link)) = (d.handle, self.links.get(&d.host)) else {
			return;
		};
		if !link.up() || d.resuming.is_some() || d.refused || d.sync.inflight_seq().is_some() {
			return;
		}
		if let Some(out) = d.sync.send() {
			link.send(Request::Edit {
				handle,
				base: out.base,
				seq: out.seq,
				changes: out.changes.clone(),
			});
			return;
		}
		if !d.sync.is_synced() || d.keeps() && link.recovers() || d.settling {
			return;
		}
		let unseen = matches!(self.tickets.get(&doc), Some(Ticket::Open));
		let mut closed = false;
		for held in std::mem::take(&mut d.held) {
			closed |= matches!(held, Held::Close);
			link.send(match held {
				Held::Save { to, over, create_dirs } => {
					Request::Save { handle, version: d.sync.version(), to, over, create_dirs }
				},
				Held::Revert => Request::Revert { handle },
				Held::Discard => Request::Discard { handle },
				Held::Reopen(encoding) => Request::Reopen { handle, encoding },
				Held::Close => Request::Close { handle, replica: d.replica, unseen },
			});
		}
		if closed {
			self.let_go(doc);
		}
	}

	/// Asks `host`'s hub to pick up every document the window has there
	/// (a link that came back, or a new one), re-sending opens not
	/// answered.
	fn resume(&mut self, host: HostId) {
		// First: watches and documents go on where the renames put them.
		self.tell_renames(host, 0);
		if let Some(link) = self.links.get(&host).filter(|l| l.up()) {
			if let Some(config) = &self.lsp_config {
				link.send(Request::LspConfig { config: config.clone() });
			}
			self.deletions.retain(|(h, path)| {
				let here = *h == host;
				if here {
					link.send(Request::DeleteNote { path: path.clone() });
				}
				!here
			});
			for (&id, ticket) in &self.tickets {
				if let Ticket::Watch(h, path, _) = ticket
					&& *h == host
				{
					link.send(Request::Watch { id, path: path.clone() });
				}
			}
		}
		// What the link before was given and did not answer goes again.
		let docs = &mut self.docs;
		self.tickets.retain(|_, ticket| match ticket {
			Ticket::Recover(d, ..) | Ticket::Left(d) => docs.get(d).is_some_and(|d| d.host != host),
			Ticket::Closed(h) => *h != host,
			_ => true,
		});
		for d in docs.values_mut().filter(|d| d.host == host) {
			for lost in &mut d.lost {
				lost.given = false;
			}
		}
		let docs: Vec<u64> = self
			.docs
			.iter()
			.filter(|(_, d)| d.host == host)
			.map(|(&id, _)| id)
			.collect();
		for doc in docs {
			let d = &self.docs[&doc];
			let Some(handle) = d.handle else {
				self.ask_open(doc);
				continue;
			};
			let ticket = self.ticket();
			let d = self.docs.get_mut(&doc).expect("listed above");
			d.resuming = Some(ticket);
			// The rest of a text cut off as it loaded never comes: catching up
			// from its version would leave the replica a piece of it. A version
			// no buffer has reads it again whole.
			let request = if d.loaded || d.create {
				Request::Resume {
					id: ticket,
					path: d.path.clone(),
					handle,
					replica: d.replica,
					version: if d.loaded { d.sync.version() } else { u64::MAX },
				}
			} else {
				Request::Open { id: ticket, path: d.path.clone(), create: d.create }
			};
			self.tickets.insert(ticket, Ticket::Resume(doc));
			self.ask(host, ticket, request);
		}
	}

	/// What the hubs said since the last call: apply them in order.
	pub fn poll(&mut self) -> impl Iterator<Item = FileEvent> + '_ {
		let _span = tracing::trace_span!("file_client_poll").entered();
		let inbound: Vec<_> = self.inbox.try_iter().collect();
		for (host, link, inbound) in inbound {
			// A link since replaced or dropped: its news is stale (a lost
			// daemon connection's `Lost` would end the new link).
			if self.links.get(&host).is_none_or(|l| l.id() != link) {
				continue;
			}
			match inbound {
				Inbound::Reply(reply) => self.reply(host, reply),
				Inbound::Down => {
					if let Some(Link::Daemon { up, .. }) = self.links.get_mut(&host) {
						*up = false;
					}
					self.events.push(FileEvent::LspDisconnected { host });
					self.fail_reads(host, "the host's link is down");
				},
				Inbound::Up => {
					if let Some(Link::Daemon { up, .. }) = self.links.get_mut(&host) {
						*up = true;
					}
					self.resume(host);
				},
				Inbound::Lost => self.disconnect(host),
			}
		}
		self.events.drain(..)
	}

	/// The document `host`'s `handle` names.
	fn doc_of(&self, host: HostId, handle: u64) -> Option<u64> {
		self.by_handle.get(&(host, handle)).copied()
	}

	/// Applies one reply of `host`'s hub.
	#[expect(clippy::too_many_lines, reason = "one arm per reply, each short")]
	fn reply(&mut self, host: HostId, reply: Reply) {
		tracing::trace!(
			host,
			kind = match &reply {
				Reply::Meta { .. } => "meta",
				Reply::Chunk { .. } => "chunk",
				Reply::Bytes { .. } => "bytes",
				Reply::Stat { .. } => "stat",
				Reply::Edited { .. } => "edited",
				Reply::Saved { .. } => "saved",
				Reply::SaveFailed { .. } => "save_failed",
				Reply::Changed { .. } => "changed",
				Reply::Refused { .. } => "refused",
				Reply::Failed { .. } => "failed",
				Reply::Git { .. } => "git",
				Reply::Resumed { .. } => "resumed",
				Reply::Moved { .. } => "moved",
				Reply::Found { .. } => "found",
				Reply::LspResponse { .. } => "lsp_response",
				Reply::LspDiagnostics { .. } => "lsp_diagnostics",
				Reply::LspStatus { .. } => "lsp_status",
				Reply::Replaced { .. } => "replaced",
				Reply::Formatted { .. } => "formatted",
				Reply::WorkspaceSymbols { .. } => "workspace_symbols",
				Reply::NoteImage { .. } => "note_image",
			},
			"file message received"
		);
		match reply {
			Reply::Meta { id: 0, handle, replica: _, meta, version, size } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let follows = self.links.get(&host).is_some_and(Link::follows);
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				if follows && d.path != meta.path && !d.is_note() {
					self
						.events
						.push(FileEvent::Moved { doc, to: meta.path.clone() });
				}
				d.path.clone_from(&meta.path);
				if meta.clean {
					d.clean = Some(version);
					d.base = meta.disk;
				} else if d.clean == Some(version) {
					// What was saved did not reach the file after all.
					d.clean = None;
				}
				if !meta.clean && d.base != meta.disk {
					d.checkpoint = None;
					d.at_checkpoint = false;
				}
				if d.loaded {
					d.latest = Some((meta.clone(), version, size));
				}
				self
					.events
					.push(FileEvent::Meta { doc, meta, version, size, first: false });
			},
			Reply::Meta { id, handle, replica, meta, version, size } => {
				let resumed = match self.tickets.get(&id) {
					Some(Ticket::Open) => None,
					Some(Ticket::Resume(doc)) => Some(*doc),
					_ => {
						// Closed before the hub answered: let go of the replica.
						let unseen = !matches!(self.tickets.remove(&id), Some(Ticket::Closed(_)));
						if let Some(link) = self.links.get(&host) {
							link.send(Request::Close { handle, replica, unseen });
						}
						return;
					},
				};
				let doc = resumed.unwrap_or(id);
				if resumed.is_some() {
					self.tickets.remove(&id);
				}
				let link = self.links.get(&host);
				let recovers = link.is_some_and(Link::recovers);
				let follows = link.is_some_and(Link::follows);
				let Some(d) = self.docs.get_mut(&doc) else {
					return;
				};
				// Asked by a name the file no longer had: its hub brings the
				// buffer after it, unless nothing was there.
				let wanted = (std::mem::take(&mut d.astray) && meta.disk.is_none())
					.then(|| d.path.clone())
					.filter(|path| !same_path(path, &meta.path));
				// A restarted hub numbers anew: another document may hold the
				// old number already.
				let old = d.handle.replace(handle);
				if let Some(old) = old
					&& self.by_handle.get(&(host, old)) == Some(&doc)
				{
					self.by_handle.remove(&(host, old));
				}
				let dirty = d.restart(old.unwrap_or_default(), &meta, version, recovers);
				d.replica = replica;
				if follows && resumed.is_some() && d.path != meta.path && !d.is_note() {
					self
						.events
						.push(FileEvent::Moved { doc, to: meta.path.clone() });
				}
				d.path.clone_from(&meta.path);
				d.total = size;
				d.resuming = None;
				d.refused = false;
				self.by_handle.insert((host, handle), doc);
				self.events.push(if resumed.is_none() {
					FileEvent::Meta { doc, meta, version, size, first: true }
				} else {
					d.hold_back();
					FileEvent::Reopened { doc, meta, version, size, dirty }
				});
				if let Some(path) = wanted {
					let d = self.docs.get_mut(&doc).expect("looked up above");
					d.path = path;
					self.read_again(doc);
				}
			},
			Reply::Chunk { handle, offset, text, done, last, replica } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let recovers = self.links.get(&host).is_some_and(Link::recovers);
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				// Of a copy closed before it came (an older hub does not say).
				if replica != 0 && replica != d.replica {
					return;
				}
				if offset == 0
					&& d.loaded
					&& let Some((meta, version, size)) = d.latest.take()
				{
					// Too much changed while the text came: the hub sends a newer
					// one whole, which has more of a file than the text here.
					d.restart(handle, &meta, version, recovers);
					d.total = size;
					d.hold_back();
					self
						.events
						.push(FileEvent::Reopened { doc, meta, version, size, dirty: false });
				}
				let total = d.total;
				d.loaded = last;
				let offset = usize::try_from(offset).unwrap_or(usize::MAX);
				self
					.events
					.push(FileEvent::Chunk { doc, offset, text, done, total });
				if last {
					self.tickets.remove(&doc);
					self.events.push(FileEvent::Loaded { doc });
					self.give_back(doc);
					self.pump(doc);
				}
			},
			Reply::Bytes { id, offset, bytes, size, last } => {
				match self.tickets.get_mut(&id) {
					Some(Ticket::Thumbnail(owner, received)) if *owner == host => {
						let end = *received + bytes.len() as u64;
						if offset != *received
							|| size > super::wire::MAX_THUMBNAIL_BYTES
							|| bytes.is_empty()
							|| end > size
							|| last != (end == size)
						{
							self.fail(
								id,
								Error::Io(String::from("invalid thumbnail response")),
								Failure::Answered,
							);
							return;
						}
						*received = end;
					},
					Some(Ticket::Bytes(reading)) if reading.host == host => {
						// A window's last piece: the read goes on with the next,
						// unless it reached the end asked for or the file's.
						if last {
							reading.asking = false;
							let at = offset.saturating_add(bytes.len() as u64);
							let more = at < size.min(reading.end);
							let ended = !more;
							if more {
								reading.next = at;
							}
							if ended {
								self.tickets.remove(&id);
							}
							self.events.push(FileEvent::Bytes {
								ticket: id,
								offset,
								bytes,
								size,
								last: ended,
							});
							self.ask_reads(host);
							return;
						}
					},
					_ => return,
				}
				if last {
					self.tickets.remove(&id);
				}
				self
					.events
					.push(FileEvent::Bytes { ticket: id, offset, bytes, size, last });
			},
			Reply::Stat { id, path, stat } => match self.tickets.get(&id) {
				Some(Ticket::Stat(_)) => {
					self.tickets.remove(&id);
					self.events.push(FileEvent::Stat { ticket: id, path, stat });
				},
				Some(Ticket::Watch(..)) => {
					if stat.is_ok()
						&& let Some(Ticket::Watch(_, asked, named)) = self.tickets.get_mut(&id)
						&& let Some(before) = named.replace(path.clone())
						&& before != path
					{
						asked.clone_from(&path);
						self.events.push(FileEvent::Moved { doc: id, to: path });
					}
					self.events.push(FileEvent::Watched { doc: id, stat });
				},
				_ => {},
			},
			Reply::Edited { handle, version, origin, seq, changes } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				if origin == d.replica && origin != DISK && origin != REPLACE {
					if d.sync.inflight_seq() == Some(seq) {
						d.sync.ack(version);
						self.events.push(FileEvent::Edited {
							doc,
							changes: ChangeSet::default(),
							origin: Origin::Local,
							ack: true,
						});
						self.pump(doc);
					}
					return;
				}
				// Sent for a copy closed before it came: once this one's text has
				// come, the hub sends it every change since, in order.
				if !d.loaded || version != d.sync.version() + 1 {
					return;
				}
				let Some(changes) = d.sync.remote(version, &changes) else {
					self.resync(doc);
					return;
				};
				d.at_checkpoint = false;
				let origin = if origin == DISK {
					Origin::Disk
				} else if origin == REPLACE {
					Origin::Replace
				} else {
					Origin::Remote
				};
				self
					.events
					.push(FileEvent::Edited { doc, changes, origin, ack: false });
			},
			Reply::Saved { handle, version, disk } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				d.clean = Some(version);
				d.base = Some(disk);
				let clean = !d.dirty();
				self.events.push(FileEvent::Saved { doc, disk, clean });
			},
			Reply::SaveFailed { handle, to, failure } => {
				if let Some(doc) = self.doc_of(host, handle) {
					self.events.push(FileEvent::SaveFailed { doc, to, failure });
				}
			},
			Reply::Changed { handle, version, disk, kind } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				match kind {
					DiskChange::Reloaded => {
						d.clean = Some(version);
						d.base = disk;
					},
					DiskChange::Modified | DiskChange::Deleted | DiskChange::Binary => {
						d.checkpoint = None;
						d.at_checkpoint = false;
						if kind == DiskChange::Modified {
							d.base = None;
						}
					},
				}
				// A note is never dirty, yet its text can be in conflict with
				// its file.
				let clean = !(d.dirty() || kind == DiskChange::Modified && d.differs());
				if kind == DiskChange::Binary {
					// The hub let go of the buffer.
					self.let_go(doc);
				}
				self
					.events
					.push(FileEvent::Changed { doc, disk, kind, clean });
			},
			Reply::Refused { handle, reason } => {
				let Some(doc) = self.doc_of(host, handle) else {
					return;
				};
				let d = self.docs.get_mut(&doc).expect("handles name documents");
				d.refused = true;
				d.held.clear();
				self.events.push(FileEvent::Refused { doc, reason });
			},
			Reply::Failed { id, error } => {
				if let Some(at) = self.renames.iter().position(|r| r.id == id) {
					self.renames.remove(at);
					self.events.push(FileEvent::Uncarried { error });
					return;
				}
				if let Some(&Ticket::Recover(doc, was, replica)) = self.tickets.get(&id) {
					self.tickets.remove(&id);
					if let Some(d) = self.docs.get_mut(&doc)
						&& let Some(at) = d
							.lost
							.iter()
							.position(|l| (l.handle, l.replica) == (was, replica))
						&& let Some(text) = d.lost.remove(at).text
					{
						self.events.push(FileEvent::Draft { host, text });
						self.pump(doc);
					}
					return;
				}
				// Asked by the name the file had: once more by the new one.
				let astray = match self.tickets.get(&id) {
					Some(Ticket::Open) => Some(id),
					Some(Ticket::Resume(doc)) => Some(*doc),
					_ => None,
				};
				if let Some(doc) = astray.filter(|doc| self.docs.get(doc).is_some_and(|d| d.astray)) {
					self.ask_open(doc);
					return;
				}
				let doc = match self.tickets.get(&id) {
					Some(Ticket::Resume(doc)) => Some(*doc),
					Some(Ticket::Left(_) | Ticket::Closed(_)) => {
						self.tickets.remove(&id);
						return;
					},
					Some(_) => None,
					None => return,
				};
				match doc {
					// The file cannot be opened afresh: the document fails.
					Some(doc) => {
						self.tickets.remove(&id);
						self.forget(doc);
						self.events.push(FileEvent::Failed {
							ticket: doc,
							error,
							kind: Failure::Answered,
						});
					},
					None => {
						self.fail(id, error, Failure::Answered);
						// A failed read leaves room for another of the host's.
						self.ask_reads(host);
					},
				}
			},
			Reply::Git { handle, bases, staged } => {
				if let Some(doc) = self.doc_of(host, handle) {
					self.events.push(FileEvent::Git { doc, bases, staged });
				}
			},
			Reply::Found { id, root, files, done, capped } => {
				if !matches!(self.tickets.get(&id), Some(Ticket::Search(_))) {
					return;
				}
				if done {
					self.tickets.remove(&id);
				}
				self
					.events
					.push(FileEvent::Found { ticket: id, root, files, done, capped });
			},
			Reply::Replaced { id, files_changed, replacements, open_buffers_updated, errors } => {
				if !matches!(self.tickets.get(&id), Some(Ticket::Replace(_))) {
					return;
				}
				self.tickets.remove(&id);
				self.events.push(FileEvent::Replaced {
					ticket: id,
					files_changed,
					replacements,
					open_buffers_updated,
					errors,
				});
			},
			Reply::Formatted { id, text, formatter, error } => {
				if !matches!(self.tickets.get(&id), Some(Ticket::Format(_))) {
					return;
				}
				self.tickets.remove(&id);
				self
					.events
					.push(FileEvent::Formatted { ticket: id, text, formatter, error });
			},
			Reply::WorkspaceSymbols { id, root, symbols, done } => {
				if !matches!(self.tickets.get(&id), Some(Ticket::WorkspaceSymbols(_))) {
					return;
				}
				if done {
					self.tickets.remove(&id);
				}
				self
					.events
					.push(FileEvent::WorkspaceSymbols { ticket: id, root, symbols, done });
			},
			Reply::NoteImage { id, name } => {
				if matches!(self.tickets.get(&id), Some(Ticket::NoteImage(_))) {
					self.tickets.remove(&id);
					self.events.push(FileEvent::NoteImage { ticket: id, name });
				}
			},
			Reply::Moved { id } => {
				let Some(at) = self.renames.iter().position(|r| r.id == id) else {
					return;
				};
				let r = self.renames.remove(at);
				// A buffer that stayed is still of the old path, whatever its
				// blocks were made to say when the file was renamed.
				for (&doc, d) in &self.docs {
					if d.host == host && d.handle.is_some() && renamed(&d.path, &r.from, &r.to).is_some()
					{
						self
							.events
							.push(FileEvent::Moved { doc, to: d.path.clone() });
					}
				}
			},
			Reply::Resumed { id, handle, version: _ } => {
				let doc = match self.tickets.remove(&id) {
					Some(Ticket::Resume(doc)) => doc,
					Some(Ticket::Recover(doc, was, replica)) => {
						if let Some(d) = self.docs.get_mut(&doc) {
							d.lost.retain(|l| (l.handle, l.replica) != (was, replica));
							self.pump(doc);
						}
						return;
					},
					_ => return,
				};
				let Some(d) = self.docs.get_mut(&doc) else {
					return;
				};
				d.resuming = None;
				let Some(link) = self.links.get(&host) else {
					return;
				};
				// The catch-up acknowledged what the hub had; the rest goes
				// again, under the same sequence numbers.
				if let Some(out) = d.sync.resend_from_acked() {
					link.send(Request::Edit {
						handle,
						base: out.base,
						seq: out.seq,
						changes: out.changes.clone(),
					});
				} else {
					self.pump(doc);
				}
				// What the link dropped of these went unanswered.
				self.give_back(doc);
			},
			Reply::LspResponse { id, ok, payload_json } => match self.tickets.remove(&id) {
				Some(Ticket::LspQuery(_)) => {
					self
						.events
						.push(FileEvent::LspQueryResponse { ticket: id, ok, payload_json });
				},
				Some(Ticket::Lsp(_)) => {
					self
						.events
						.push(FileEvent::LspResponse { ticket: id, ok, payload_json });
				},
				_ => {},
			},
			Reply::LspDiagnostics { handle, diagnostics } => {
				if let Some(doc) = self.doc_of(host, handle) {
					self
						.events
						.push(FileEvent::LspDiagnostics { doc, diagnostics });
				}
			},
			Reply::LspStatus { handle, server, language, workspace, status, capabilities } => {
				if let Some(doc) = self.doc_of(host, handle) {
					self.events.push(FileEvent::LspStatus {
						doc,
						server,
						language,
						workspace,
						status,
						capabilities,
					});
				}
			},
		}
	}
}

impl Doc {
	/// Whether it is a note.
	fn is_note(&self) -> bool {
		self.path.starts_with(NOTE_PREFIX)
	}

	/// Whether the replica differs from the disk.
	fn differs(&self) -> bool {
		(self.clean != Some(self.sync.version()) || !self.sync.is_synced())
			&& !(self.at_checkpoint
				&& self
					.checkpoint
					.as_ref()
					.is_some_and(|(version, _)| self.clean == Some(*version)))
	}

	/// Whether it has text to give back to its hub.
	fn keeps(&self) -> bool {
		self.lost.iter().any(|l| l.text.is_some())
	}

	/// Starts over from the hub's text at `version`, which is still to come,
	/// after the buffer `was`. Whether the replica held text of its own the
	/// app puts back: a note's goes through its hub ([`Files::keep`]), and
	/// with one too old for that (`recovers`) only what it never had counts.
	fn restart(&mut self, was: u64, meta: &Meta, version: u64, recovers: bool) -> bool {
		// A piece of a text is nothing this window wrote.
		let unsaved = self.loaded && self.differs();
		let pending = !self.sync.is_synced();
		if unsaved && self.is_note() && recovers {
			self.lost.push(Lost {
				text: None,
				base: self.base,
				handle: was,
				replica: self.replica,
				version: self.sync.version(),
				pending,
				given: false,
			});
		}
		self.sync = ot::Client::new(version);
		self.clean = meta.clean.then_some(version);
		self.base = meta.disk;
		self.checkpoint = None;
		self.at_checkpoint = false;
		self.loaded = false;
		self.latest = None;
		unsaved && (pending || !self.is_note())
	}

	/// Has what is held wait for the app to put its text back.
	fn hold_back(&mut self) {
		if self.held.iter().any(|h| matches!(h, Held::Close)) {
			// No block shows it any more: only that is left to do, and to let go
			// of what the hub restored if the user did.
			self.held.retain_mut(|h| {
				if matches!(h, Held::Revert) {
					*h = Held::Discard;
				}
				matches!(h, Held::Discard | Held::Close)
			});
		} else if self.is_note() {
			// Asked of the text before; a note saves itself.
			self.held.clear();
		} else {
			self.settling = true;
		}
	}

	/// Whether the user has text to save: never in a note.
	fn dirty(&self) -> bool {
		!self.is_note() && self.differs()
	}
}

#[cfg(all(test, native))]
mod tests {
	use std::time::{Duration, Instant};

	use super::*;
	use crate::{files::diff, session::hosts::LOCAL};

	#[test]
	fn a_rename_reaches_the_paths_below_it_by_the_hosts_rules() {
		let moved = |path, from, to| renamed(path, from, to);
		assert_eq!(moved("/a/b.txt", "/a", "/c").as_deref(), Some("/c/b.txt"));
		assert_eq!(moved("/ab.txt", "/a", "/c"), None);
		assert_eq!(moved(r"/a\b", "/a", "/c"), None, "a name, not a folder");
		assert_eq!(moved(r"C:\Dir\a.txt", "c:/dir", "C:/Dir2").as_deref(), Some(r"C:/Dir2\a.txt"));
		assert_eq!(moved(r"C:\a.txt", r"C:\a.txt", r"C:\A.txt").as_deref(), Some(r"C:\A.txt"));
	}

	/// The hub sends a loaded text whole once more (too much changed as it
	/// went out): cut off then, the piece is not the window's text.
	#[test]
	fn a_second_snapshot_cut_off_is_no_whole_text() {
		let dir = tempfile::tempdir().expect("temp dir");
		let hub = Arc::new(Hub::start(Some(dir.path().join("buffers"))).expect("hub"));
		let mut files = Files::new();
		files.in_process(LOCAL, &hub);
		let doc = files.open(&FileRef::local("note:0a1b2c"), true);
		let meta = Meta {
			path:      String::from("note:0a1b2c"),
			text:      stencil_textbuf::encoding::Meta::default(),
			lossy:     false,
			read_only: false,
			clean:     false,
			restored:  false,
			disk:      None,
		};
		let chunk = |text: &str, last| Reply::Chunk {
			handle: 7,
			offset: 0,
			text: Rope::from(text),
			done: 0,
			last,
			replica: 9,
		};
		for (id, version) in [(doc, 1), (0, 9)] {
			let meta = meta.clone();
			files.reply(LOCAL, Reply::Meta { id, handle: 7, replica: 9, meta, version, size: 5 });
			files.reply(LOCAL, chunk("whole", id == doc));
		}
		let d = &files.docs[&doc];
		assert!(!d.loaded);
		assert_eq!(d.sync.version(), 9, "edits start from the text shown");
		assert_eq!(d.lost.len(), 1, "the whole text before it is kept");
	}

	/// Changes sent for a copy closed before it came reach the one opened since
	/// as its text comes: it takes each once, in order, when its own come.
	#[test]
	fn changes_sent_for_a_closed_copy_are_taken_once_in_order() {
		let hub = Arc::new(Hub::start(None).expect("hub"));
		let mut files = Files::new();
		files.in_process(LOCAL, &hub);
		let doc = files.open(&FileRef::local("/gone/a.txt"), true);
		let meta = Meta {
			path:      String::from("/gone/a.txt"),
			text:      stencil_textbuf::encoding::Meta::default(),
			lossy:     false,
			read_only: false,
			clean:     true,
			restored:  false,
			disk:      None,
		};
		files.reply(LOCAL, Reply::Meta { id: doc, handle: 7, replica: 9, meta, version: 4, size: 2 });
		let chunk = |offset, text: &str, last| Reply::Chunk {
			handle: 7,
			offset,
			text: Rope::from(text),
			done: 0,
			last,
			replica: 9,
		};
		let edited = |version, text: &str| Reply::Edited {
			handle: 7,
			version,
			origin: 3,
			seq: version,
			changes: ChangeSet::from_edits(2, vec![(0..1, Arc::from(text))]).expect("fits"),
		};
		files.reply(LOCAL, chunk(0, "a", false));
		files.reply(LOCAL, edited(5, "b"));
		files.reply(LOCAL, chunk(1, "z", true));
		files.reply(LOCAL, edited(6, "c"));
		// Its own.
		files.reply(LOCAL, edited(5, "b"));
		files.reply(LOCAL, edited(6, "c"));
		let mut text = Rope::from("az");
		let mut taken = Vec::new();
		for event in files.events.drain(..) {
			if let FileEvent::Edited { changes, .. } = event {
				changes.apply(&mut text);
				taken.push(text.to_string());
			}
		}
		assert_eq!(taken, ["bz", "cz"]);
	}

	/// A hub too old to follow a rename (level 101) hears nothing of it, told
	/// as it is made or with the link down: no document lets go of its buffer
	/// or is asked for by the new path, where another window's may be.
	#[test]
	fn a_hub_too_old_to_follow_a_rename_is_asked_nothing_anew() {
		let old_hub = Client::replaying(MOVED_LEVEL - 1);
		let (from, to) = (FileRef::local("/d/old.txt"), FileRef::local("/d/new.txt"));
		let meta = Meta {
			path:      String::from("/d/old.txt"),
			text:      stencil_textbuf::encoding::Meta::default(),
			lossy:     false,
			read_only: false,
			clean:     true,
			restored:  false,
			disk:      None,
		};
		let mut files = Files::new();
		files.connect(LOCAL, &old_hub);
		let doc = files.open(&from, true);
		let opening = files.open(&from, true);
		let watch = files.ticket();
		files.watch(watch, &from);
		let open = Reply::Meta {
			id:      doc,
			handle:  7,
			replica: 9,
			meta:    meta.clone(),
			version: 0,
			size:    0,
		};
		files.reply(LOCAL, open);
		files.reply(LOCAL, Reply::Chunk {
			handle:  7,
			offset:  0,
			text:    Rope::new(),
			done:    0,
			last:    true,
			replica: 9,
		});
		let asked = |files: &Files| {
			let Some(Ticket::Watch(_, watched, _)) = files.tickets.get(&watch) else {
				panic!("still watched");
			};
			assert!(files.renames.is_empty() && files.before.is_empty());
			[&files.docs[&doc].path, &files.docs[&opening].path, watched].map(Clone::clone)
		};
		files.moved(&from, &to);
		assert_eq!(asked(&files), ["/d/old.txt"; 3]);
		let d = &files.docs[&doc];
		assert_eq!((d.handle, d.resuming), (Some(7), None), "kept its buffer");
		// Its save goes out at once.
		files.save(doc, None, None);
		assert!(files.docs[&doc].held.is_empty());

		files.disconnect(LOCAL);
		files.moved(&from, &to);
		files.connect(LOCAL, &old_hub);
		assert_eq!(asked(&files), ["/d/old.txt"; 3]);
		let d = &files.docs[&doc];
		assert_eq!(d.handle, Some(7), "resumes its buffer");
		let id = d.resuming.expect("resuming");
		files.reply(LOCAL, Reply::Meta { id, handle: 8, replica: 9, meta, version: 0, size: 0 });
		assert!(!files.poll().any(|e| matches!(e, FileEvent::Moved { .. })));
	}

	/// The link dropping as a file is read again, and a save asked before the
	/// text is back, lose neither.
	#[test]
	fn a_file_read_again_keeps_its_text_and_saves() {
		let dir = tempfile::tempdir().expect("temp dir");
		let dir = dir.path().canonicalize().expect("canonical");
		let old = dir.join("old.txt");
		std::fs::write(&old, "text\n").expect("write fixture");
		let hub = Arc::new(Hub::start(None).expect("hub"));
		let mut files = Files::new();
		files.in_process(LOCAL, &hub);
		let doc = files.open(&FileRef::local(&old), true);
		let mut rope = Rope::new();
		let mut mine = None;
		let mut again = false;
		let start = Instant::now();
		loop {
			let mut saved = false;
			let events: Vec<FileEvent> = files.poll().collect();
			for event in events {
				match event {
					FileEvent::Reopened { dirty, .. } => mine = dirty.then(|| rope.snapshot()),
					FileEvent::Chunk { offset, text, .. } => {
						let _ = rope.split_off(offset);
						rope.append(text);
					},
					FileEvent::Loaded { .. } if again => {
						let mine = mine.take().expect("the text was unsaved");
						let changes = diff::line_changes(&rope, &mine);
						changes.apply(&mut rope);
						files.edit(doc, &changes);
						files.settled(doc, true);
					},
					FileEvent::Loaded { .. } => {
						let changes = ChangeSet::insert(rope.len(), 0, "unsaved ");
						changes.apply(&mut rope);
						files.edit(doc, &changes);
						files.resync(doc);
						files.save(doc, None, None);
						files.in_process(LOCAL, &hub);
						again = true;
					},
					FileEvent::Saved { .. } => saved = true,
					_ => {},
				}
			}
			if saved {
				break;
			}
			assert!(start.elapsed() < Duration::from_secs(10), "never saved");
			std::thread::sleep(Duration::from_millis(2));
		}
		assert_eq!(std::fs::read_to_string(&old).expect("the file"), "unsaved text\n");
	}

	/// The link drops while an unsaved text still streams to a window that
	/// only opened it: the piece it has is no text of the window's to put
	/// back, and the rest is read again.
	#[test]
	fn a_text_cut_off_as_it_loaded_is_read_again_whole() {
		let dir = tempfile::tempdir().expect("temp dir");
		let file = dir.path().join("a.txt");
		std::fs::write(&file, "whole\ntext\n").expect("write fixture");
		let file = file.canonicalize().expect("canonical");
		let hub = Arc::new(Hub::start(Some(dir.path().join("buffers"))).expect("hub"));
		for path in [path_string(&file), String::from("note:0a1b2c")] {
			let mut files = Files::new();
			files.in_process(LOCAL, &hub);
			let doc = files.open(&FileRef::local(&path), true);
			let meta = Meta {
				path:      path.clone(),
				text:      stencil_textbuf::encoding::Meta::default(),
				lossy:     false,
				read_only: false,
				clean:     false,
				restored:  false,
				disk:      None,
			};
			files.reply(LOCAL, Reply::Meta {
				id: doc,
				handle: 7,
				replica: 9,
				meta,
				version: 3,
				size: 11,
			});
			files.reply(LOCAL, Reply::Chunk {
				handle:  7,
				offset:  0,
				text:    Rope::from("who"),
				done:    3,
				last:    false,
				replica: 9,
			});
			// What the first link answers itself is not heard any more.
			files.in_process(LOCAL, &hub);
			let start = Instant::now();
			let mut unsaved = None;
			loop {
				let events: Vec<FileEvent> = files.poll().collect();
				for event in &events {
					if let FileEvent::Reopened { dirty, .. } = event {
						unsaved = Some(*dirty);
					}
				}
				if events.contains(&FileEvent::Loaded { doc }) {
					break;
				}
				assert!(start.elapsed() < Duration::from_secs(10), "{path} never loaded");
				std::thread::sleep(Duration::from_millis(2));
			}
			assert_eq!(unsaved, Some(false), "{path}");
			assert!(files.docs[&doc].lost.is_empty(), "{path}");
		}
	}
}

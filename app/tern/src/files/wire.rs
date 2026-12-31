//! The file messages of the daemon protocol: what a window asks the file
//! hub of a host ([`Request`]) and what the hub tells it ([`Reply`]).
//!
//! They travel inside the daemon's frames as
//! [`daemon::wire::Request::File`](crate::daemon::wire::Request::File) and
//! [`daemon::wire::Reply::File`](crate::daemon::wire::Reply::File), as the
//! protobuf messages of `proto/files.proto` ([`crate::pb::files`]): the
//! conversions here (`From<&Request>` / `TryFrom<pb::files::Request>` and
//! the same for [`Reply`] and [`Meta`]) are the only place that reads or
//! writes them, and they follow the compatibility rules of
//! [`crate::daemon::wire`] (unknown fields skipped, missing ones default, a
//! kind or enum value this build does not know is
//! [`DecodeError::Unknown`], a broken message [`DecodeError::Malformed`]).
//! An in-process hub takes the same values without encoding them.
//!
//! # The conversation
//!
//! - [`Request::Open`] → [`Reply::Meta`] (the hub's `handle` for the file, the
//!   window's `replica` id, the version, how to decode and save it), then
//!   [`Reply::Chunk`]s of 1 MiB of text, the last marked `last`, so a view
//!   paints before a large file has loaded. In-process windows get the hub's
//!   own rope pieces (the leaves are shared, so the process holds the text
//!   once); daemon frames carry the text. A file the hub already holds (another
//!   block, another window) comes from its buffer, with its unsaved edits. A
//!   binary file is refused with [`Error::Binary`]: it is read by range with
//!   [`Request::Bytes`] → [`Reply::Bytes`], and no buffer is kept;
//!   [`Request::Watch`] follows it on disk instead ([`Reply::Stat`] now and
//!   after every change the watcher sees), until [`Request::Unwatch`].
//! - [`Request::Thumbnail`] → [`Reply::Bytes`] of a bounded preview PNG, never
//!   bytes of the original media.
//! - [`Request::SaveNoteImage`] → [`Reply::NoteImage`]: the hub keeps an image
//!   with a note, and [`Request::Bytes`] of `note:<name>` reads it back.
//! - [`Request::Edit`] carries a window's change against the hub version it
//!   last saw (`base`) with its sequence number; the hub transforms it over the
//!   changes sequenced since, applies it and relays it to every window holding
//!   the file as [`Reply::Edited`] with the new version; its origin takes it as
//!   the acknowledgement of `seq`.
//! - [`Request::Save`] → [`Reply::Saved`] to every window, or
//!   [`Reply::SaveFailed`] to the one saving (with the disk as it is now when
//!   it changed since the buffer last matched it, and a Save As by its path).
//! - The watcher reports outside changes as [`Reply::Changed`]: a clean buffer
//!   follows the disk as an [`Reply::Edited`] with origin [`DISK`] and then
//!   `Changed { kind: Reloaded }`; a dirty one gets `Modified` (the conflict
//!   bar); a removed file `Deleted`; a file that now holds binary content
//!   `Binary`, and the hub keeps no buffer for it any more.
//! - After a dropped link, [`Request::Resume`] asks for the changes since the
//!   version the window last saw ([`Reply::Edited`]s, then [`Reply::Resumed`]);
//!   a hub that no longer holds that history answers as it answers an open,
//!   with a new replica. A window that held text of a note the lost buffer had
//!   not written gives it back with [`Request::Recover`].
//! - The window that renamed or moved a file or folder says so with
//!   [`Request::Moved`]: the hub's buffers follow, each window showing one gets
//!   its [`Reply::Meta`] with the new path, then the asker [`Reply::Moved`].
//!
//! - Once a file is loaded the hub reads its stored versions in its git
//!   checkout and sends [`Reply::Git`] (`None` outside one), then again
//!   whenever the repository's index or `HEAD` changes them: decoded like the
//!   buffer ([`GitBases`]), for the inline diff. [`Request::Stage`] applies one
//!   hunk of the window's text to the index.
//!
//! - [`Request::Search`] finds a piece of text in the files of the project
//!   holding a folder (`stencil_files::search`, on the hub's host):
//!   [`Reply::Found`] pieces as files turn up, the last one `done`. A
//!   connection searches one thing at a time: a newer search ends the one
//!   before, as [`Request::EndSearch`] does.
//!
//! Offsets in text are UTF-8 byte offsets into the buffer; `Meta::text`
//! says how the file's bytes decode to it and encode back.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use stencil_files::{search, symbols};
use stencil_lsp::{
	LspConfig, ServerStatus,
	types::{Diagnostic as LspRawDiagnostic, Documentation, InlayHintLabel, ServerCapabilities},
};
use stencil_textbuf::{
	Rope,
	change::ChangeSet,
	encoding::{Encoding, Eol, Meta as TextMeta},
};

use crate::{daemon::wire::DecodeError, pb::files as pb};

/// The origin of changes that came from the disk (reloads, reverts).
pub const DISK: u64 = 0;

/// The origin of changes applied by a project-wide replace on an open buffer
/// (applied as an undoable edit in open editors while staying OT-synced).
pub const REPLACE: u64 = u64::MAX;

/// Bytes of text per [`Reply::Chunk`] and of file per [`Reply::Bytes`].
pub const CHUNK: usize = 1 << 20;

/// Maximum PNG bytes accepted for a thumbnail: room for a 512 × 512
/// RGBA image including filtering, compression and container overhead.
pub const MAX_THUMBNAIL_BYTES: u64 = 2 << 20;

/// Maximum PNG bytes of an image kept with a note
/// ([`Request::SaveNoteImage`]); the window and the hub both check it.
pub const MAX_NOTE_IMAGE_BYTES: usize = 20 << 20;

/// The path prefix naming a note (`note:<id>`).
pub const NOTE_PREFIX: &str = "note:";

/// The id of note path `path` (`note:<id>`): 1–64 ASCII letters, digits,
/// `-` or `_` (so it is always a plain file name).
pub fn note_id(path: &str) -> Option<&str> {
	path.strip_prefix(NOTE_PREFIX).filter(|id| is_note_id(id))
}

/// Whether `id` can name a note ([`note_id`]).
fn is_note_id(id: &str) -> bool {
	let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
	!id.is_empty() && id.len() <= 64 && id.chars().all(plain)
}

/// Whether `name` is an image a hub keeps with a note: `<note id>-<digits>.png`
/// ([`Reply::NoteImage`]), so always a plain file name.
pub fn is_note_image(name: &str) -> bool {
	image_owner(name).is_some()
}

/// The id of the note that image `name` is kept with ([`is_note_image`]).
pub fn image_owner(name: &str) -> Option<&str> {
	let (id, n) = name.strip_suffix(".png")?.rsplit_once('-')?;
	let numbered = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
	(numbered && is_note_id(id)).then_some(id)
}

/// The kept image ([`is_note_image`]) a note's text means by link target
/// `target`, whose `?query` and `#fragment` name no part of it.
pub fn linked_image(target: &str) -> Option<&str> {
	target
		.split(['#', '?'])
		.next()
		.filter(|name| is_note_image(name))
}

/// A file's state on disk, as the hub last read or wrote it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Disk {
	/// Modification time, nanoseconds since the Unix epoch.
	pub mtime: i64,
	/// Size in bytes.
	pub size:  u64,
	/// The file's inode (0 where the platform has none).
	pub inode: u64,
	/// Content identity: XXH3-64 over the bytes in 1 MiB blocks.
	pub hash:  u64,
}

/// How a file on disk changed ([`Reply::Changed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskChange {
	/// It changed under a dirty buffer (the conflict bar).
	Modified,
	/// It was removed or renamed away.
	Deleted,
	/// The buffer was clean and now matches the disk again (after the
	/// [`Reply::Edited`] from [`DISK`] carrying the difference): an outside
	/// change, a revert, or a reopen in another encoding.
	Reloaded,
	/// A reload (an outside change to a clean buffer, a revert, a reopen)
	/// found binary content: the hub let go of the buffer, and the file is
	/// read by range ([`Request::Bytes`]) as a binary that opens.
	Binary,
}

/// What the hub tells a window about a file it opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
	/// The file's canonical path on the hub's host (its identity there).
	pub path:      String,
	/// How its bytes decode and encode: encoding, BOM, line endings.
	pub text:      TextMeta,
	/// Decoding replaced invalid bytes (a fallback encoding).
	pub lossy:     bool,
	/// The window may not save it: no write permission there, or the host
	/// lets this client only view.
	pub read_only: bool,
	/// The buffer matches the disk.
	pub clean:     bool,
	/// The buffer's unsaved text came from a hot-exit journal.
	pub restored:  bool,
	/// The file on disk; `None` for a new file not saved yet (or removed).
	pub disk:      Option<Disk>,
}

/// A file's stored versions in its repository ([`Reply::Git`]), decoded
/// like its buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitBases {
	/// As staged in the index (`None`: untracked).
	pub index: Option<String>,
	/// As committed at `HEAD` (`None`: not committed).
	pub head:  Option<String>,
	/// A hunk can be staged ([`Request::Stage`]): the index holds the
	/// buffer's bytes as they are (UTF-8, no line-ending conversion).
	pub stage: bool,
}

/// Why a save failed ([`Reply::SaveFailed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveFailure {
	/// The file changed on disk since the buffer last matched it; it now
	/// holds this. Save again with `over` its hash to overwrite it.
	Changed(Disk),
	/// Writing failed.
	Error(Error),
}

/// What a path is ([`Stat`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
	/// A regular file.
	File,
	/// A directory.
	Dir,
	/// Something else (a device, a socket, a pipe).
	Other,
}

/// A path's metadata ([`Request::Stat`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
	/// What it is.
	pub kind:      EntryKind,
	/// Size in bytes.
	pub size:      u64,
	/// Modification time, nanoseconds since the Unix epoch.
	pub mtime:     i64,
	/// This user may not write it.
	pub read_only: bool,
}

/// Why a request failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
	/// No such file (and the open did not ask to create it).
	NotFound,
	/// No permission to read it.
	Denied,
	/// It is a directory.
	Directory,
	/// It is neither a file nor a directory.
	NotFile,
	/// Too large to hold as text (its size in bytes).
	TooLarge(u64),
	/// Binary content: read it by range ([`Request::Bytes`]); its size.
	Binary(u64),
	/// The directory to save into does not exist (save again with
	/// `create_dirs` to create it).
	MissingParent,
	/// Any other failure, as the OS said it.
	Io(String),
}

impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::NotFound => f.write_str("not found"),
			Self::Denied => f.write_str("permission denied"),
			Self::Directory => f.write_str("is a directory"),
			Self::NotFile => f.write_str("not a regular file"),
			Self::TooLarge(size) => write!(f, "too large to open as text ({size} bytes)"),
			Self::Binary(_) => f.write_str("binary file"),
			Self::MissingParent => f.write_str("the folder does not exist"),
			Self::Io(error) => f.write_str(error),
		}
	}
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
	fn from(error: std::io::Error) -> Self {
		match error.kind() {
			std::io::ErrorKind::NotFound => Self::NotFound,
			std::io::ErrorKind::PermissionDenied => Self::Denied,
			std::io::ErrorKind::IsADirectory => Self::Directory,
			_ => Self::Io(error.to_string()),
		}
	}
}

/// An inlay resolved against the hub's text, preserving label-part
/// documentation.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspInlay {
	/// UTF-8 insertion offset in the buffer.
	pub byte:          usize,
	/// One label or a sequence of independently hoverable parts.
	pub label:         InlayHintLabel,
	/// LSP hint kind (type or parameter).
	pub kind:          Option<u8>,
	/// Leave a cell before the label.
	pub padding_left:  bool,
	/// Leave a cell after the label.
	pub padding_right: bool,
	/// Documentation for parts without their own tooltip.
	pub tooltip:       Option<Documentation>,
}

/// Semantic tokens resolved against the hub's text, for the window to color
/// by type.
#[derive(Serialize, Deserialize)]
pub struct LspSemantic {
	/// The server's token type names (its legend).
	pub types:  Vec<String>,
	/// `(start, end, type)`: a UTF-8 byte range in the buffer and an index
	/// into `types`, in text order.
	pub tokens: Vec<(usize, usize, u32)>,
}

/// An LSP diagnostic paired with its UTF-8 byte range in the hub's buffer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspDiagnostic {
	/// Inclusive start byte offset in the buffer.
	pub start:      usize,
	/// Exclusive end byte offset in the buffer.
	pub end:        usize,
	/// Raw LSP diagnostic (preserved for code actions & severity/source).
	pub diagnostic: LspRawDiagnostic,
}

/// Target selection for replacing inside one file under a project root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceTarget {
	/// Relative `/`-separated path below the project root.
	pub path:   String,
	/// Which matches in the file to replace.
	pub filter: search::ReplaceFilter,
}

/// One file that failed during a project-wide replace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceError {
	/// Relative `/`-separated path (or file path).
	pub path:    String,
	/// Error description.
	pub message: String,
}

/// What a window asks a file hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
	/// Open `path` as text: [`Reply::Meta`] then [`Reply::Chunk`]s, or
	/// [`Reply::Failed`] with the window's `id`.
	Open {
		/// The window's id for the answer.
		id:     u64,
		/// Absolute, or `~`/`~/…` for the hub user's home.
		path:   String,
		/// A missing file opens as a new, empty buffer (saving creates it).
		create: bool,
	},
	/// Pick up `handle` again after the link dropped, from `version` (the
	/// last the window saw): [`Reply::Edited`]s since, then
	/// [`Reply::Resumed`]; or, when the hub lost that history, the answer
	/// to an [`Request::Open`] of `path`.
	Resume {
		/// The window's id for the answer.
		id:      u64,
		/// The file's canonical path.
		path:    String,
		/// The handle the window had.
		handle:  u64,
		/// The replica id the window had.
		replica: u64,
		/// The hub version the window last saw.
		version: u64,
	},
	/// Give note `handle` back the text a window held when another buffer of
	/// the note went away before writing it (its hub was replaced):
	/// [`Reply::Resumed`] with `id` once the buffer holds what it lacked of
	/// it, or [`Reply::Failed`] when the buffer has another text neither is
	/// known to be newer than: the window keeps its own. Sent to hubs from
	/// [`RECOVER_LEVEL`] on.
	///
	/// [`RECOVER_LEVEL`]: crate::daemon::wire::RECOVER_LEVEL
	Recover {
		/// The window's id for the answer.
		id:      u64,
		/// The note, as the window has it open now.
		handle:  u64,
		/// The disk state the window's text grew from (`None`: it was in
		/// conflict with the disk). The very file, not its content: a text
		/// typed and undone since leaves the same content.
		base:    Option<Disk>,
		/// The handle the window had in the lost buffer.
		was:     u64,
		/// The replica id the window had in it.
		replica: u64,
		/// The last version of it the window saw.
		version: u64,
		/// The text holds changes the lost buffer never acknowledged.
		pending: bool,
		/// The window's whole text.
		text:    Rope,
	},
	/// Bytes `offset..offset + len` of `path` (clamped to the file), as
	/// [`Reply::Bytes`] pieces of at most [`CHUNK`].
	Bytes {
		/// The window's id for the answer.
		id:     u64,
		/// The file, or `note:<name>` for an image kept with a note
		/// ([`is_note_image`]).
		path:   String,
		/// First byte.
		offset: u64,
		/// How many bytes.
		len:    u64,
	},
	/// A bounded PNG preview of media on this host. [`Reply::Bytes`]
	/// offsets and size describe the PNG, not `path`.
	Thumbnail {
		/// The window's id for the answer.
		id:   u64,
		/// The file.
		path: String,
	},
	/// A change to `handle` made against hub version `base`.
	Edit {
		/// The file.
		handle:  u64,
		/// The hub version the change was made against.
		base:    u64,
		/// The window's sequence number for it (echoed in the
		/// acknowledgement; a re-sent `seq` is acknowledged once).
		seq:     u64,
		/// The change, in `base`'s byte offsets.
		changes: ChangeSet,
	},
	/// Save `handle` (at least `version`) to its file or to `to`.
	Save {
		/// The file.
		handle:      u64,
		/// The version the window saves (the hub writes its own version,
		/// which includes it).
		version:     u64,
		/// Save As: the new path.
		to:          Option<String>,
		/// Overwrite even though the disk changed, when the disk now has
		/// this content hash (the version the user chose to keep theirs
		/// over).
		over:        Option<u64>,
		/// Create missing parent directories.
		create_dirs: bool,
	},
	/// Drop `handle`'s unsaved changes: back to the disk's content.
	Revert {
		/// The file.
		handle: u64,
	},
	/// The user does not save `handle`'s unsaved changes: text restored from a
	/// journal is dropped as any other by the last window closing it.
	Discard {
		/// The file.
		handle: u64,
	},
	/// Read `handle`'s file again in another encoding (a label
	/// `encoding_rs` knows), dropping unsaved changes.
	Reopen {
		/// The file.
		handle:   u64,
		/// The encoding's label.
		encoding: String,
	},
	/// The window no longer shows its copy `replica` of `handle`; the last
	/// window closing it drops the buffer, saved or not (a dirty block asks
	/// before it closes), except text that was `unseen` and restored text nobody
	/// changed or let go of ([`Request::Discard`]).
	Close {
		/// The file.
		handle:  u64,
		/// The replica id [`Reply::Meta`] gave it (0: an older window names
		/// none).
		replica: u64,
		/// The hub may hold unsaved changes the window never showed (the text
		/// had not all come, or the window was catching up with the hub):
		/// nobody was asked about them, so they stay.
		unseen:  bool,
	},
	/// What `path` is: [`Reply::Stat`].
	Stat {
		/// The window's id for the answer.
		id:   u64,
		/// The path.
		path: String,
	},
	/// Delete note `path` (`note:<id>`) for good: its buffer and its file
	/// (a closed note whose Undo expired).
	DeleteNote {
		/// The note's path.
		path: String,
	},
	/// A file or folder was renamed or moved from `from` to `to`: the buffers
	/// of the files there follow, in every window, then [`Reply::Moved`] with
	/// `id`, or [`Reply::Failed`] when they did but a save of a file closed
	/// since could not be brought to the new path. Sent again after a
	/// dropped link until answered; a hub takes each `key` once, and one
	/// undone since moves nothing. Sent to hubs from [`MOVED_LEVEL`] on.
	///
	/// [`MOVED_LEVEL`]: crate::daemon::wire::MOVED_LEVEL
	Moved {
		/// The window's id for the answer.
		id:    u64,
		/// The rename, by a number of its own among all windows'.
		key:   u64,
		/// Told as it was made, not after a dropped link: what is at the old
		/// path now can only have come since.
		fresh: bool,
		/// The old path, absolute.
		from:  String,
		/// The new path, absolute.
		to:    String,
	},
	/// Stage one hunk of `handle`'s text into its repository's index:
	/// `hunk` is the unified-diff hunk against the index (`@@ … @@` and its
	/// lines). The hub answers with fresh [`Reply::Git`] bases (unchanged
	/// ones when the hunk no longer applies).
	Stage {
		/// The file.
		handle: u64,
		/// The hunk.
		hunk:   String,
	},
	/// Follow `path` on disk without a buffer (a binary the window shows
	/// from disk or read by range): [`Reply::Stat`] `id` now and after every
	/// change the watcher sees, until [`Request::Unwatch`] `id`.
	Watch {
		/// The window's id for the answers.
		id:   u64,
		/// The file.
		path: String,
	},
	/// Stop following the file [`Request::Watch`] `id` named.
	Unwatch {
		/// The watch.
		id: u64,
	},
	/// Find `query` in the files of the project holding `dir` (its
	/// repository's root, else `dir`): [`Reply::Found`] pieces, the last
	/// one `done`, or [`Reply::Failed`]. It ends the connection's search
	/// before.
	Search {
		/// The window's id for the answers.
		id:      u64,
		/// The folder, absolute or `~`/`~/…` for the hub user's home.
		dir:     String,
		/// The text or regex to find.
		query:   String,
		/// Search mode, case sensitivity, globs, caps and context options.
		options: search::SearchOptions,
	},
	/// Stop search `id`: nothing more is heard of it.
	EndSearch {
		/// The search.
		id: u64,
	},
	/// Configure daemon-side language servers on this host.
	LspConfig {
		/// Full LSP configuration (when `enabled == false`, all servers stop).
		config: LspConfig,
	},
	/// Run a code-intelligence request against the server for `handle`.
	LspRequest {
		/// The window's id for the answer.
		id:          u64,
		/// The file handle (0 for workspace-wide requests like `restart`).
		handle:      u64,
		/// Absolute path for a read-only query without a file handle.
		path:        Option<String>,
		/// Method name (`completion`, `hover`, `definition`, `rename`, …).
		method:      String,
		/// JSON-encoded request parameters.
		params_json: String,
	},
	/// Cancel an in-flight [`Request::LspRequest`].
	LspCancel {
		/// The request id to cancel.
		id: u64,
	},
	/// Replace matches of `query` with `replacement` across `dir`'s project.
	Replace {
		/// The window's id for the answer.
		id:          u64,
		/// The folder, absolute or `~`/`~/…` for the hub user's home.
		dir:         String,
		/// The pattern to match.
		query:       String,
		/// The replacement text (expands `$1` capture groups in regex mode).
		replacement: String,
		/// Search options used for matching.
		options:     search::SearchOptions,
		/// Optional specific files / lines / match targets (empty = all matching
		/// files).
		targets:     Vec<ReplaceTarget>,
	},
	/// Format `text` (or its selected byte range) using the formatter on the
	/// host holding `path`.
	Format {
		/// The window's id for the answer.
		id:        u64,
		/// The file's path on the host.
		path:      String,
		/// Current buffer contents.
		text:      String,
		/// Optional selected byte range within `text`.
		selection: Option<Range<usize>>,
		/// Optional custom formatter command override from settings.
		command:   Option<String>,
	},
	/// Index and fuzzy-search symbols across `dir`'s project.
	WorkspaceSymbols {
		/// The window's id for the answer.
		id:    u64,
		/// The folder, absolute or `~`/`~/…` for the hub user's home.
		dir:   String,
		/// Fuzzy query (empty lists top symbols).
		query: String,
		/// Maximum number of symbols to return.
		limit: u32,
	},
	/// Stop workspace symbol query `id`.
	EndWorkspaceSymbols {
		/// The query id.
		id: u64,
	},
	/// Keep `png` (at most [`MAX_NOTE_IMAGE_BYTES`]) with note `path`
	/// (`note:<id>`): [`Reply::NoteImage`], or [`Reply::Failed`].
	SaveNoteImage {
		/// The window's id for the answer.
		id:   u64,
		/// The note's path.
		path: String,
		/// The image, encoded as PNG.
		png:  Bytes,
	},
}

/// What a file hub tells a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
	/// A file opened (`id` is the request's), or its metadata changed
	/// (`id` 0: loading finished, Save As moved it, reopened in another
	/// encoding, its permissions changed).
	Meta {
		/// The request's id, 0 for an update.
		id:      u64,
		/// The hub's handle for the file (shared by every window).
		handle:  u64,
		/// The window's replica id: the origin of its edits.
		replica: u64,
		/// Everything about the file.
		meta:    Meta,
		/// The buffer's version.
		version: u64,
		/// The text's size in bytes (the file's size while it loads from
		/// disk), for progress.
		size:    u64,
	},
	/// A piece of `handle`'s text: it replaces the text from `offset` on (a
	/// load that had to start over in another encoding sends offset 0
	/// again).
	Chunk {
		/// The file.
		handle:  u64,
		/// Where it goes in the text.
		offset:  u64,
		/// The text: a piece of the hub's rope (cloning shares its leaves).
		text:    Rope,
		/// How much of `size` ([`Reply::Meta`]) is loaded.
		done:    u64,
		/// The last piece: the text is complete.
		last:    bool,
		/// The replica it is for, as [`Reply::Meta`] named it: a window that
		/// closed the file and opened it again may be sent both texts at once
		/// (0: an older hub does not say).
		replica: u64,
	},
	/// A piece of what [`Request::Bytes`] or [`Request::Thumbnail`] asked for.
	Bytes {
		/// The request.
		id:     u64,
		/// Where they sit in the file or preview PNG.
		offset: u64,
		/// The bytes (a slice of the frame they came in).
		bytes:  Bytes,
		/// The whole file's or PNG's size.
		size:   u64,
		/// The last piece.
		last:   bool,
	},
	/// `handle` changed to `version`: `changes` against the previous
	/// version, from replica `origin` (its acknowledgement of `seq`) or
	/// the disk ([`DISK`]).
	Edited {
		/// The file.
		handle:  u64,
		/// The version it made.
		version: u64,
		/// Whose change it is.
		origin:  u64,
		/// The origin's sequence number (0 from the disk).
		seq:     u64,
		/// The change, in the previous version's byte offsets.
		changes: ChangeSet,
	},
	/// `handle` was written at `version`: it is clean if nothing changed
	/// since.
	Saved {
		/// The file.
		handle:  u64,
		/// The version written.
		version: u64,
		/// The file as written.
		disk:    Disk,
	},
	/// Saving `handle` failed.
	SaveFailed {
		/// The file.
		handle:  u64,
		/// The Save As that failed, by the path it asked for
		/// ([`Request::Save`]'s `to`). `None` for the file's own save, and from a
		/// hub below [`crate::daemon::wire::NOTE_IMAGE_LEVEL`] for either.
		to:      Option<String>,
		/// Why.
		failure: SaveFailure,
	},
	/// `handle`'s file changed outside the hub.
	Changed {
		/// The file.
		handle:  u64,
		/// The buffer's version when it happened.
		version: u64,
		/// The file now (`None` when deleted or binary).
		disk:    Option<Disk>,
		/// What happened.
		kind:    DiskChange,
	},
	/// What [`Request::Stat`] `id` asked, or what the file
	/// [`Request::Watch`] `id` follows is now.
	Stat {
		/// The request.
		id:   u64,
		/// The path, canonical when it exists.
		path: String,
		/// Its metadata.
		stat: Result<Stat, Error>,
	},
	/// The hub will not take this window's changes to `handle` (the host
	/// lets it only view): the block goes read-only.
	Refused {
		/// The file.
		handle: u64,
		/// Why.
		reason: String,
	},
	/// Request `id` ([`Request::Open`], [`Request::Resume`],
	/// [`Request::Bytes`], [`Request::Thumbnail`], [`Request::Search`]) failed.
	Failed {
		/// The request.
		id:    u64,
		/// Why.
		error: Error,
	},
	/// The changes since the version [`Request::Resume`] `id` named came:
	/// the window is in sync at `version` and re-sends what it has not had
	/// acknowledged. Or the hub took the text of [`Request::Recover`] `id`.
	Resumed {
		/// The request.
		id:      u64,
		/// The file.
		handle:  u64,
		/// The buffer's version.
		version: u64,
	},
	/// The buffers follow what [`Request::Moved`] `id` renamed.
	Moved {
		/// The request.
		id: u64,
	},
	/// `handle`'s stored versions in its repository (first read, or the
	/// index or `HEAD` changed them); `None`: it is in no repository, is
	/// untracked or too large.
	Git {
		/// The file.
		handle: u64,
		/// Its stored versions.
		bases:  Option<GitBases>,
		/// This window's [`Request::Stage`] ran: staged, or why not.
		staged: Option<Result<(), String>>,
	},
	/// Files [`Request::Search`] `id` found since its last piece.
	Found {
		/// The search.
		id:     u64,
		/// The folder searched (`files`' paths are below it).
		root:   String,
		/// The files, with their matching lines.
		files:  Vec<search::File>,
		/// The search ended.
		done:   bool,
		/// It ended at a bound: the files are the first ones found.
		capped: bool,
	},
	/// Response to [`Request::LspRequest`] `id`.
	LspResponse {
		/// The request id.
		id:           u64,
		/// Whether the request succeeded.
		ok:           bool,
		/// JSON-encoded payload (or error message string when `!ok`).
		payload_json: String,
	},
	/// Diagnostics published by a language server for open buffer `handle`.
	LspDiagnostics {
		/// The buffer handle.
		handle:      u64,
		/// Current diagnostics (empty clears them).
		diagnostics: Vec<LspDiagnostic>,
	},
	/// Language server lifecycle status update.
	LspStatus {
		/// Optional buffer handle this update applies to (0 for workspace-wide).
		handle:       u64,
		/// Server registry name.
		server:       String,
		/// Language ID.
		language:     String,
		/// Workspace root path string.
		workspace:    String,
		/// Server status.
		status:       ServerStatus,
		/// Negotiated capabilities once ready.
		capabilities: Option<ServerCapabilities>,
	},
	/// Summary of [`Request::Replace`] `id`.
	Replaced {
		/// The request id.
		id:                   u64,
		/// Number of files modified.
		files_changed:        u32,
		/// Total matches replaced.
		replacements:         u32,
		/// Number of open hub buffers updated via OT edits.
		open_buffers_updated: u32,
		/// Any per-file errors encountered.
		errors:               Vec<ReplaceError>,
	},
	/// Answer to [`Request::Format`] `id`.
	Formatted {
		/// The request id.
		id:        u64,
		/// Formatted text (`None` on error).
		text:      Option<String>,
		/// Name of the formatter that ran.
		formatter: String,
		/// Error message if formatting failed.
		error:     Option<String>,
	},
	/// Answer to [`Request::WorkspaceSymbols`] `id`.
	WorkspaceSymbols {
		/// The request id.
		id:      u64,
		/// Project root directory.
		root:    String,
		/// Ranked workspace symbols.
		symbols: Vec<symbols::WorkspaceSymbol>,
		/// Whether indexing finished.
		done:    bool,
	},
	/// Answer to [`Request::SaveNoteImage`] `id`.
	NoteImage {
		/// The request id.
		id:   u64,
		/// The image's file name ([`is_note_image`]): what the note's text
		/// links to.
		name: String,
	},
}

impl From<&Request> for pb::Request {
	fn from(request: &Request) -> Self {
		use pb::request::{self as w, Kind};
		let _span = tracing::trace_span!("file_request_encode").entered();
		let kind = match request {
			Request::Open { id, path, create } => {
				Kind::Open(w::Open { id: *id, path: path.clone(), create: *create })
			},
			Request::Resume { id, path, handle, replica, version } => Kind::Resume(w::Resume {
				id:      *id,
				path:    path.clone(),
				handle:  *handle,
				replica: *replica,
				version: *version,
			}),
			Request::Recover { id, handle, base, was, replica, version, pending, text } => {
				Kind::Recover(w::Recover {
					id:      *id,
					handle:  *handle,
					base:    base.map(pb::Disk::from),
					was:     *was,
					replica: *replica,
					version: *version,
					pending: *pending,
					text:    Bytes::from(text.to_string()),
				})
			},
			Request::Bytes { id, path, offset, len } => Kind::Bytes(w::Bytes {
				id:     *id,
				path:   path.clone(),
				offset: *offset,
				len:    *len,
			}),
			Request::Thumbnail { id, path } => {
				Kind::Thumbnail(w::Thumbnail { id: *id, path: path.clone() })
			},
			Request::Edit { handle, base, seq, changes } => Kind::Edit(w::Edit {
				handle:  *handle,
				base:    *base,
				seq:     *seq,
				changes: Some(put_changes(changes)),
			}),
			Request::Save { handle, version, to, over, create_dirs } => Kind::Save(w::Save {
				handle:      *handle,
				version:     *version,
				to:          to.clone(),
				over:        *over,
				create_dirs: *create_dirs,
			}),
			Request::Revert { handle } => Kind::Revert(w::Revert { handle: *handle }),
			Request::Discard { handle } => Kind::Discard(w::Discard { handle: *handle }),
			Request::Reopen { handle, encoding } => {
				Kind::Reopen(w::Reopen { handle: *handle, encoding: encoding.clone() })
			},
			Request::Close { handle, replica, unseen } => {
				Kind::Close(w::Close { handle: *handle, replica: *replica, unseen: *unseen })
			},
			Request::Stat { id, path } => Kind::Stat(w::Stat { id: *id, path: path.clone() }),
			Request::DeleteNote { path } => Kind::DeleteNote(w::DeleteNote { path: path.clone() }),
			Request::Moved { id, key, fresh, from, to } => Kind::Moved(w::Moved {
				id:    *id,
				from:  from.clone(),
				to:    to.clone(),
				key:   *key,
				fresh: *fresh,
			}),
			Request::Stage { handle, hunk } => {
				Kind::Stage(w::Stage { handle: *handle, hunk: hunk.clone() })
			},
			Request::Watch { id, path } => Kind::Watch(w::Watch { id: *id, path: path.clone() }),
			Request::Unwatch { id } => Kind::Unwatch(w::Unwatch { id: *id }),
			Request::Search { id, dir, query, options } => Kind::Search(w::Search {
				id:      *id,
				dir:     dir.clone(),
				query:   query.clone(),
				options: Some(pb::SearchOptions::from(options)),
			}),
			Request::EndSearch { id } => Kind::EndSearch(w::EndSearch { id: *id }),
			Request::LspConfig { config } => Kind::LspConfig(w::LspConfig {
				config_json: serde_json::to_string(config).unwrap_or_default(),
			}),
			Request::LspRequest { id, handle, path, method, params_json } => {
				Kind::LspRequest(w::LspRequest {
					path:        path.clone(),
					id:          *id,
					handle:      *handle,
					method:      method.clone(),
					params_json: params_json.clone(),
				})
			},
			Request::LspCancel { id } => Kind::LspCancel(w::LspCancel { id: *id }),
			Request::Replace { id, dir, query, replacement, options, targets } => {
				Kind::Replace(w::Replace {
					id:          *id,
					dir:         dir.clone(),
					query:       query.clone(),
					replacement: replacement.clone(),
					options:     Some(pb::SearchOptions::from(options)),
					targets:     targets.iter().map(pb::ReplaceTarget::from).collect(),
				})
			},
			Request::Format { id, path, text, selection, command } => Kind::Format(w::Format {
				id:        *id,
				path:      path.clone(),
				text:      text.clone(),
				sel_start: selection.as_ref().map(|r| r.start as u64),
				sel_end:   selection.as_ref().map(|r| r.end as u64),
				command:   command.clone(),
			}),
			Request::WorkspaceSymbols { id, dir, query, limit } => {
				Kind::WorkspaceSymbols(w::WorkspaceSymbols {
					id:    *id,
					dir:   dir.clone(),
					query: query.clone(),
					limit: *limit,
				})
			},
			Request::EndWorkspaceSymbols { id } => {
				Kind::EndWorkspaceSymbols(w::EndWorkspaceSymbols { id: *id })
			},
			Request::SaveNoteImage { id, path, png } => Kind::SaveNoteImage(w::SaveNoteImage {
				id:   *id,
				path: path.clone(),
				png:  png.clone(),
			}),
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Request> for Request {
	type Error = DecodeError;

	fn try_from(request: pb::Request) -> Result<Self, DecodeError> {
		use pb::request::Kind;
		let _span = tracing::trace_span!("file_request_decode").entered();
		Ok(match request.kind.ok_or(DecodeError::Unknown)? {
			Kind::Open(m) => Self::Open { id: m.id, path: m.path, create: m.create },
			Kind::Resume(m) => Self::Resume {
				id:      m.id,
				path:    m.path,
				handle:  m.handle,
				replica: m.replica,
				version: m.version,
			},
			Kind::Recover(m) => Self::Recover {
				id:      m.id,
				handle:  m.handle,
				base:    m.base.map(Disk::from),
				was:     m.was,
				replica: m.replica,
				version: m.version,
				pending: m.pending,
				text:    Rope::from(std::str::from_utf8(&m.text).map_err(|_| DecodeError::Malformed)?),
			},
			Kind::Bytes(m) => {
				Self::Bytes { id: m.id, path: m.path, offset: m.offset, len: m.len }
			},
			Kind::Thumbnail(m) => Self::Thumbnail { id: m.id, path: m.path },
			Kind::SaveNoteImage(m) => Self::SaveNoteImage { id: m.id, path: m.path, png: m.png },
			Kind::Edit(m) => Self::Edit {
				handle:  m.handle,
				base:    m.base,
				seq:     m.seq,
				changes: get_changes(m.changes.ok_or(DecodeError::Malformed)?)?,
			},
			Kind::Save(m) => Self::Save {
				handle:      m.handle,
				version:     m.version,
				to:          m.to,
				over:        m.over,
				create_dirs: m.create_dirs,
			},
			Kind::Revert(m) => Self::Revert { handle: m.handle },
			Kind::Discard(m) => Self::Discard { handle: m.handle },
			Kind::Reopen(m) => Self::Reopen { handle: m.handle, encoding: m.encoding },
			Kind::Close(m) => Self::Close { handle: m.handle, replica: m.replica, unseen: m.unseen },
			Kind::Stat(m) => Self::Stat { id: m.id, path: m.path },
			Kind::DeleteNote(m) => Self::DeleteNote { path: m.path },
			Kind::Moved(m) => {
				Self::Moved { id: m.id, key: m.key, fresh: m.fresh, from: m.from, to: m.to }
			},
			Kind::Stage(m) => Self::Stage { handle: m.handle, hunk: m.hunk },
			Kind::Watch(m) => Self::Watch { id: m.id, path: m.path },
			Kind::Unwatch(m) => Self::Unwatch { id: m.id },
			Kind::Search(m) => Self::Search {
				id:      m.id,
				dir:     m.dir,
				query:   m.query,
				options: m
					.options
					.map_or_else(search::SearchOptions::default, Into::into),
			},
			Kind::EndSearch(m) => Self::EndSearch { id: m.id },
			Kind::LspConfig(m) => Self::LspConfig {
				config: serde_json::from_str(&m.config_json).map_err(|_| DecodeError::Malformed)?,
			},
			Kind::LspRequest(m) => Self::LspRequest {
				path:        m.path,
				id:          m.id,
				handle:      m.handle,
				method:      m.method,
				params_json: m.params_json,
			},
			Kind::LspCancel(m) => Self::LspCancel { id: m.id },
			Kind::Replace(m) => Self::Replace {
				id:          m.id,
				dir:         m.dir,
				query:       m.query,
				replacement: m.replacement,
				options:     m
					.options
					.map_or_else(search::SearchOptions::default, Into::into),
				targets:     m.targets.into_iter().map(ReplaceTarget::from).collect(),
			},
			Kind::Format(m) => {
				let selection = match (m.sel_start, m.sel_end) {
					(Some(s), Some(e)) => Some(offset(s)?..offset(e)?),
					_ => None,
				};
				Self::Format { id: m.id, path: m.path, text: m.text, selection, command: m.command }
			},
			Kind::WorkspaceSymbols(m) => {
				Self::WorkspaceSymbols { id: m.id, dir: m.dir, query: m.query, limit: m.limit }
			},
			Kind::EndWorkspaceSymbols(m) => Self::EndWorkspaceSymbols { id: m.id },
		})
	}
}

impl From<&Reply> for pb::Reply {
	fn from(reply: &Reply) -> Self {
		use pb::reply::{self as w, Kind};
		let _span = tracing::trace_span!("file_reply_encode").entered();
		let kind = match reply {
			Reply::Meta { id, handle, replica, meta, version, size } => Kind::Meta(w::Meta {
				id:      *id,
				handle:  *handle,
				replica: *replica,
				meta:    Some(pb::Meta::from(meta)),
				version: *version,
				size:    *size,
			}),
			Reply::Chunk { handle, offset, text, done, last, replica } => {
				let mut bytes = Vec::with_capacity(text.len());
				for piece in text.chunks() {
					bytes.extend_from_slice(piece.as_bytes());
				}
				Kind::Chunk(w::Chunk {
					handle:  *handle,
					offset:  *offset,
					text:    Bytes::from(bytes),
					done:    *done,
					last:    *last,
					replica: *replica,
				})
			},
			Reply::Bytes { id, offset, bytes, size, last } => Kind::Bytes(w::Bytes {
				id:     *id,
				offset: *offset,
				bytes:  bytes.clone(),
				size:   *size,
				last:   *last,
			}),
			Reply::Edited { handle, version, origin, seq, changes } => Kind::Edited(w::Edited {
				handle:  *handle,
				version: *version,
				origin:  *origin,
				seq:     *seq,
				changes: Some(put_changes(changes)),
			}),
			Reply::Saved { handle, version, disk } => Kind::Saved(w::Saved {
				handle:  *handle,
				version: *version,
				disk:    Some(pb::Disk::from(*disk)),
			}),
			Reply::SaveFailed { handle, to, failure } => Kind::SaveFailed(w::SaveFailed {
				handle:  *handle,
				to:      to.clone(),
				failure: Some(match failure {
					SaveFailure::Changed(disk) => w::save_failed::Failure::Changed((*disk).into()),
					SaveFailure::Error(error) => w::save_failed::Failure::Error(error.into()),
				}),
			}),
			Reply::Changed { handle, version, disk, kind } => Kind::Changed(w::Changed {
				handle:  *handle,
				version: *version,
				disk:    disk.map(pb::Disk::from),
				kind:    w::DiskChange::from(*kind) as i32,
			}),
			Reply::Stat { id, path, stat } => Kind::Stat(w::Stat {
				id:     *id,
				path:   path.clone(),
				result: Some(match stat {
					Ok(stat) => w::stat::Result::Stat(stat.into()),
					Err(error) => w::stat::Result::Error(error.into()),
				}),
			}),
			Reply::Refused { handle, reason } => {
				Kind::Refused(w::Refused { handle: *handle, reason: reason.clone() })
			},
			Reply::Failed { id, error } => {
				Kind::Failed(w::Failed { id: *id, error: Some(error.into()) })
			},
			Reply::Resumed { id, handle, version } => {
				Kind::Resumed(w::Resumed { id: *id, handle: *handle, version: *version })
			},
			Reply::Moved { id } => Kind::Moved(w::Moved { id: *id }),
			Reply::Git { handle, bases, staged } => {
				let (staged, why) = match staged {
					None => (w::Staged::None, String::new()),
					Some(Ok(())) => (w::Staged::Ok, String::new()),
					Some(Err(why)) => (w::Staged::Failed, why.clone()),
				};
				Kind::Git(w::Git {
					handle: *handle,
					bases: bases.as_ref().map(pb::GitBases::from),
					staged: staged as i32,
					why,
				})
			},
			Reply::Found { id, root, files, done, capped } => Kind::Found(w::Found {
				id:     *id,
				root:   root.clone(),
				files:  files.iter().map(pb::FoundFile::from).collect(),
				done:   *done,
				capped: *capped,
			}),
			Reply::LspResponse { id, ok, payload_json } => Kind::LspResponse(w::LspResponse {
				id:           *id,
				ok:           *ok,
				payload_json: payload_json.clone(),
			}),
			Reply::LspDiagnostics { handle, diagnostics } => Kind::LspDiagnostics(w::LspDiagnostics {
				handle:           *handle,
				diagnostics_json: serde_json::to_string(diagnostics).unwrap_or_default(),
			}),
			Reply::LspStatus { handle, server, language, workspace, status, capabilities } => {
				Kind::LspStatus(w::LspStatus {
					handle:            *handle,
					server:            server.clone(),
					language:          language.clone(),
					workspace:         workspace.clone(),
					status_json:       serde_json::to_string(status).unwrap_or_default(),
					capabilities_json: capabilities
						.as_ref()
						.and_then(|c| serde_json::to_string(c).ok())
						.unwrap_or_default(),
				})
			},
			Reply::Replaced { id, files_changed, replacements, open_buffers_updated, errors } => {
				Kind::Replaced(w::Replaced {
					id:                   *id,
					files_changed:        *files_changed,
					replacements:         *replacements,
					open_buffers_updated: *open_buffers_updated,
					errors:               errors
						.iter()
						.map(|e| pb::ReplaceError { path: e.path.clone(), message: e.message.clone() })
						.collect(),
				})
			},
			Reply::Formatted { id, text, formatter, error } => Kind::Formatted(w::Formatted {
				id:        *id,
				text:      text.clone(),
				formatter: formatter.clone(),
				error:     error.clone(),
			}),
			Reply::WorkspaceSymbols { id, root, symbols, done } => {
				Kind::WorkspaceSymbols(w::WorkspaceSymbols {
					id:      *id,
					root:    root.clone(),
					symbols: symbols.iter().map(pb::WorkspaceSymbol::from).collect(),
					done:    *done,
				})
			},
			Reply::NoteImage { id, name } => {
				Kind::NoteImage(w::NoteImage { id: *id, name: name.clone() })
			},
		};
		Self { kind: Some(kind) }
	}
}

impl TryFrom<pb::Reply> for Reply {
	type Error = DecodeError;

	fn try_from(reply: pb::Reply) -> Result<Self, DecodeError> {
		use pb::reply::{self as w, Kind};
		let _span = tracing::trace_span!("file_reply_decode").entered();
		Ok(match reply.kind.ok_or(DecodeError::Unknown)? {
			Kind::Meta(m) => Self::Meta {
				id:      m.id,
				handle:  m.handle,
				replica: m.replica,
				meta:    Meta::try_from(m.meta.ok_or(DecodeError::Malformed)?)?,
				version: m.version,
				size:    m.size,
			},
			Kind::Chunk(m) => Self::Chunk {
				handle:  m.handle,
				offset:  m.offset,
				text:    Rope::from(std::str::from_utf8(&m.text).map_err(|_| DecodeError::Malformed)?),
				done:    m.done,
				last:    m.last,
				replica: m.replica,
			},
			Kind::Bytes(m) => Self::Bytes {
				id:     m.id,
				offset: m.offset,
				bytes:  m.bytes,
				size:   m.size,
				last:   m.last,
			},
			Kind::Edited(m) => Self::Edited {
				handle:  m.handle,
				version: m.version,
				origin:  m.origin,
				seq:     m.seq,
				changes: get_changes(m.changes.ok_or(DecodeError::Malformed)?)?,
			},
			Kind::Saved(m) => Self::Saved {
				handle:  m.handle,
				version: m.version,
				disk:    m.disk.ok_or(DecodeError::Malformed)?.into(),
			},
			Kind::SaveFailed(m) => Self::SaveFailed {
				handle:  m.handle,
				to:      m.to,
				failure: match m.failure.ok_or(DecodeError::Malformed)? {
					w::save_failed::Failure::Changed(disk) => SaveFailure::Changed(disk.into()),
					w::save_failed::Failure::Error(error) => SaveFailure::Error(Error::try_from(error)?),
				},
			},
			Kind::Changed(m) => Self::Changed {
				handle:  m.handle,
				version: m.version,
				disk:    m.disk.map(Disk::from),
				kind:    DiskChange::try_from(
					w::DiskChange::try_from(m.kind).map_err(|_| DecodeError::Unknown)?,
				)?,
			},
			Kind::Stat(m) => Self::Stat {
				id:   m.id,
				path: m.path,
				stat: match m.result.ok_or(DecodeError::Malformed)? {
					w::stat::Result::Stat(stat) => Ok(Stat::try_from(stat)?),
					w::stat::Result::Error(error) => Err(Error::try_from(error)?),
				},
			},
			Kind::Refused(m) => Self::Refused { handle: m.handle, reason: m.reason },
			Kind::Failed(m) => Self::Failed {
				id:    m.id,
				error: Error::try_from(m.error.ok_or(DecodeError::Malformed)?)?,
			},
			Kind::Resumed(m) => Self::Resumed { id: m.id, handle: m.handle, version: m.version },
			Kind::Moved(m) => Self::Moved { id: m.id },
			Kind::Git(m) => Self::Git {
				handle: m.handle,
				bases:  m.bases.map(GitBases::from),
				staged: match w::Staged::try_from(m.staged).map_err(|_| DecodeError::Unknown)? {
					w::Staged::None => None,
					w::Staged::Ok => Some(Ok(())),
					w::Staged::Failed => Some(Err(m.why)),
				},
			},
			Kind::Found(m) => Self::Found {
				id:     m.id,
				root:   m.root,
				files:  m
					.files
					.into_iter()
					.map(search::File::try_from)
					.collect::<Result<_, _>>()?,
				done:   m.done,
				capped: m.capped,
			},
			Kind::LspResponse(m) => Self::LspResponse {
				id:           m.id,
				ok:           m.ok,
				payload_json: m.payload_json,
			},
			Kind::LspDiagnostics(m) => Self::LspDiagnostics {
				handle:      m.handle,
				diagnostics: serde_json::from_str(&m.diagnostics_json)
					.map_err(|_| DecodeError::Malformed)?,
			},
			Kind::LspStatus(m) => Self::LspStatus {
				handle:       m.handle,
				server:       m.server,
				language:     m.language,
				workspace:    m.workspace,
				status:       serde_json::from_str(&m.status_json)
					.map_err(|_| DecodeError::Malformed)?,
				capabilities: if m.capabilities_json.is_empty() {
					None
				} else {
					serde_json::from_str(&m.capabilities_json).map_err(|_| DecodeError::Malformed)?
				},
			},
			Kind::Replaced(m) => Self::Replaced {
				id:                   m.id,
				files_changed:        m.files_changed,
				replacements:         m.replacements,
				open_buffers_updated: m.open_buffers_updated,
				errors:               m
					.errors
					.into_iter()
					.map(|e| ReplaceError { path: e.path, message: e.message })
					.collect(),
			},
			Kind::Formatted(m) => Self::Formatted {
				id:        m.id,
				text:      m.text,
				formatter: m.formatter,
				error:     m.error,
			},
			Kind::WorkspaceSymbols(m) => Self::WorkspaceSymbols {
				id:      m.id,
				root:    m.root,
				symbols: m
					.symbols
					.into_iter()
					.map(symbols::WorkspaceSymbol::from)
					.collect(),
				done:    m.done,
			},
			Kind::NoteImage(m) => Self::NoteImage { id: m.id, name: m.name },
		})
	}
}

/// A change set as the wire carries it.
fn put_changes(changes: &ChangeSet) -> pb::ChangeSet {
	pb::ChangeSet {
		base_len: changes.base_len() as u64,
		edits:    changes
			.edits()
			.iter()
			.map(|edit| pb::Edit {
				start: edit.range.start as u64,
				end:   edit.range.end as u64,
				text:  String::from(&*edit.text),
			})
			.collect(),
	}
}

/// A change set the wire carried; one that is not sorted, overlaps or
/// reaches past its base is malformed.
fn get_changes(changes: pb::ChangeSet) -> Result<ChangeSet, DecodeError> {
	let base = offset(changes.base_len)?;
	let edits = changes
		.edits
		.into_iter()
		.map(|edit| Ok((offset(edit.start)?..offset(edit.end)?, Arc::from(edit.text))))
		.collect::<Result<Vec<(Range<usize>, Arc<str>)>, DecodeError>>()?;
	ChangeSet::from_edits(base, edits).map_err(|_| DecodeError::Malformed)
}

/// A wire offset as a buffer offset.
fn offset(v: u64) -> Result<usize, DecodeError> {
	usize::try_from(v).map_err(|_| DecodeError::Malformed)
}

impl From<Disk> for pb::Disk {
	fn from(disk: Disk) -> Self {
		Self { mtime: disk.mtime, size: disk.size, inode: disk.inode, hash: disk.hash }
	}
}

impl From<pb::Disk> for Disk {
	fn from(disk: pb::Disk) -> Self {
		Self { mtime: disk.mtime, size: disk.size, inode: disk.inode, hash: disk.hash }
	}
}

impl From<&Meta> for pb::Meta {
	fn from(meta: &Meta) -> Self {
		Self {
			path:          meta.path.clone(),
			encoding:      String::from(meta.text.encoding.name()),
			bom:           meta.text.bom,
			eol:           pb::Eol::from(meta.text.eol) as i32,
			newline:       pb::Eol::from(meta.text.newline) as i32,
			final_newline: meta.text.final_newline,
			lossy:         meta.lossy,
			read_only:     meta.read_only,
			clean:         meta.clean,
			restored:      meta.restored,
			disk:          meta.disk.map(pb::Disk::from),
		}
	}
}

impl TryFrom<pb::Meta> for Meta {
	type Error = DecodeError;

	/// An encoding `encoding_rs` does not know, or unspecified line endings,
	/// are malformed.
	fn try_from(meta: pb::Meta) -> Result<Self, DecodeError> {
		let encoding = Encoding::for_label(meta.encoding.as_bytes()).ok_or(DecodeError::Malformed)?;
		Ok(Self {
			path:      meta.path,
			text:      TextMeta {
				encoding,
				bom: meta.bom,
				eol: eol_of(meta.eol)?,
				newline: eol_of(meta.newline)?,
				final_newline: meta.final_newline,
			},
			lossy:     meta.lossy,
			read_only: meta.read_only,
			clean:     meta.clean,
			restored:  meta.restored,
			disk:      meta.disk.map(Disk::from),
		})
	}
}

impl From<Eol> for pb::Eol {
	fn from(eol: Eol) -> Self {
		match eol {
			Eol::Lf => Self::Lf,
			Eol::CrLf => Self::Crlf,
			Eol::Cr => Self::Cr,
			Eol::Mixed => Self::Mixed,
		}
	}
}

/// The line endings of wire value `value`: unspecified is malformed, a
/// value this build does not know unknown.
fn eol_of(value: i32) -> Result<Eol, DecodeError> {
	Ok(match pb::Eol::try_from(value).map_err(|_| DecodeError::Unknown)? {
		pb::Eol::Unspecified => return Err(DecodeError::Malformed),
		pb::Eol::Lf => Eol::Lf,
		pb::Eol::Crlf => Eol::CrLf,
		pb::Eol::Cr => Eol::Cr,
		pb::Eol::Mixed => Eol::Mixed,
	})
}

impl From<DiskChange> for pb::reply::DiskChange {
	fn from(kind: DiskChange) -> Self {
		match kind {
			DiskChange::Modified => Self::Modified,
			DiskChange::Deleted => Self::Deleted,
			DiskChange::Reloaded => Self::Reloaded,
			DiskChange::Binary => Self::Binary,
		}
	}
}

impl TryFrom<pb::reply::DiskChange> for DiskChange {
	type Error = DecodeError;

	/// Unspecified is malformed.
	fn try_from(kind: pb::reply::DiskChange) -> Result<Self, DecodeError> {
		use pb::reply::DiskChange as Wire;
		Ok(match kind {
			Wire::Unspecified => return Err(DecodeError::Malformed),
			Wire::Modified => Self::Modified,
			Wire::Deleted => Self::Deleted,
			Wire::Reloaded => Self::Reloaded,
			Wire::Binary => Self::Binary,
		})
	}
}

impl From<&Stat> for pb::Stat {
	fn from(stat: &Stat) -> Self {
		Self {
			kind:      match stat.kind {
				EntryKind::File => pb::stat::Kind::File,
				EntryKind::Dir => pb::stat::Kind::Dir,
				EntryKind::Other => pb::stat::Kind::Other,
			} as i32,
			size:      stat.size,
			mtime:     stat.mtime,
			read_only: stat.read_only,
		}
	}
}

impl TryFrom<pb::Stat> for Stat {
	type Error = DecodeError;

	/// An unspecified kind is malformed, one this build does not know
	/// unknown.
	fn try_from(stat: pb::Stat) -> Result<Self, DecodeError> {
		use pb::stat::Kind;
		Ok(Self {
			kind:      match Kind::try_from(stat.kind).map_err(|_| DecodeError::Unknown)? {
				Kind::Unspecified => return Err(DecodeError::Malformed),
				Kind::File => EntryKind::File,
				Kind::Dir => EntryKind::Dir,
				Kind::Other => EntryKind::Other,
			},
			size:      stat.size,
			mtime:     stat.mtime,
			read_only: stat.read_only,
		})
	}
}

impl From<&Error> for pb::Error {
	fn from(error: &Error) -> Self {
		use pb::error::Kind;
		let (kind, size, message) = match error {
			Error::NotFound => (Kind::NotFound, 0, String::new()),
			Error::Denied => (Kind::Denied, 0, String::new()),
			Error::Directory => (Kind::Directory, 0, String::new()),
			Error::NotFile => (Kind::NotFile, 0, String::new()),
			Error::TooLarge(size) => (Kind::TooLarge, *size, String::new()),
			Error::Binary(size) => (Kind::Binary, *size, String::new()),
			Error::MissingParent => (Kind::MissingParent, 0, String::new()),
			Error::Io(message) => (Kind::Io, 0, message.clone()),
		};
		Self { kind: kind as i32, size, message }
	}
}

impl TryFrom<pb::Error> for Error {
	type Error = DecodeError;

	/// An unspecified kind is malformed, one this build does not know
	/// unknown.
	fn try_from(error: pb::Error) -> Result<Self, DecodeError> {
		use pb::error::Kind;
		Ok(match Kind::try_from(error.kind).map_err(|_| DecodeError::Unknown)? {
			Kind::Unspecified => return Err(DecodeError::Malformed),
			Kind::NotFound => Self::NotFound,
			Kind::Denied => Self::Denied,
			Kind::Directory => Self::Directory,
			Kind::NotFile => Self::NotFile,
			Kind::TooLarge => Self::TooLarge(error.size),
			Kind::Binary => Self::Binary(error.size),
			Kind::MissingParent => Self::MissingParent,
			Kind::Io => Self::Io(error.message),
		})
	}
}

impl From<&search::File> for pb::FoundFile {
	fn from(file: &search::File) -> Self {
		let lines = file
			.lines
			.iter()
			.map(|line| pb::FoundLine {
				number: line.number,
				column: line.column,
				text:   line.text.clone(),
				ranges: line.ranges.iter().flat_map(|r| [r.start, r.end]).collect(),
				before: line
					.before
					.iter()
					.map(|c| pb::ContextLine { number: c.number, text: c.text.clone() })
					.collect(),
				after:  line
					.after
					.iter()
					.map(|c| pb::ContextLine { number: c.number, text: c.text.clone() })
					.collect(),
			})
			.collect();
		Self { path: file.path.clone(), lines }
	}
}

impl TryFrom<pb::FoundFile> for search::File {
	type Error = DecodeError;

	/// A match range that is not a pair, runs backwards or past its line
	/// is malformed.
	fn try_from(file: pb::FoundFile) -> Result<Self, DecodeError> {
		let lines = file
			.lines
			.into_iter()
			.map(|line| {
				let (pairs, odd) = line.ranges.as_chunks::<2>();
				let len = line.text.len() as u32;
				if !odd.is_empty() || pairs.iter().any(|&[start, end]| start > end || end > len) {
					return Err(DecodeError::Malformed);
				}
				let ranges = pairs.iter().map(|&[start, end]| start..end).collect();
				let before = line
					.before
					.into_iter()
					.map(|c| search::ContextLine { number: c.number, text: c.text })
					.collect();
				let after = line
					.after
					.into_iter()
					.map(|c| search::ContextLine { number: c.number, text: c.text })
					.collect();
				Ok(search::Line {
					number: line.number,
					column: line.column,
					text: line.text,
					ranges,
					before,
					after,
				})
			})
			.collect::<Result<_, _>>()?;
		Ok(Self { path: file.path, lines })
	}
}

impl From<&search::SearchOptions> for pb::SearchOptions {
	fn from(opts: &search::SearchOptions) -> Self {
		let case_mode = match opts.case_mode {
			search::CaseMode::Smart => 0,
			search::CaseMode::Sensitive => 1,
			search::CaseMode::Insensitive => 2,
		};
		Self {
			regex: opts.regex,
			case_mode,
			whole_word: opts.whole_word,
			include_globs: opts.include_globs.clone(),
			exclude_globs: opts.exclude_globs.clone(),
			include_hidden: opts.include_hidden,
			include_ignored: opts.include_ignored,
			max_lines: opts.max_lines as u32,
			max_file_lines: opts.max_file_lines as u32,
			context_before: opts.context_before,
			context_after: opts.context_after,
			folder_only: opts.folder_only,
		}
	}
}

impl From<pb::SearchOptions> for search::SearchOptions {
	fn from(opts: pb::SearchOptions) -> Self {
		let case_mode = match opts.case_mode {
			1 => search::CaseMode::Sensitive,
			2 => search::CaseMode::Insensitive,
			_ => search::CaseMode::Smart,
		};
		Self {
			regex: opts.regex,
			case_mode,
			whole_word: opts.whole_word,
			include_globs: opts.include_globs,
			exclude_globs: opts.exclude_globs,
			include_hidden: opts.include_hidden,
			include_ignored: opts.include_ignored,
			max_lines: if opts.max_lines == 0 {
				search::MAX_LINES
			} else {
				opts.max_lines as usize
			},
			max_file_lines: if opts.max_file_lines == 0 {
				search::MAX_FILE_LINES
			} else {
				opts.max_file_lines as usize
			},
			context_before: opts.context_before,
			context_after: opts.context_after,
			folder_only: opts.folder_only,
		}
	}
}

impl From<&ReplaceTarget> for pb::ReplaceTarget {
	fn from(target: &ReplaceTarget) -> Self {
		match &target.filter {
			search::ReplaceFilter::All => Self {
				path:         target.path.clone(),
				lines:        Vec::new(),
				single_match: false,
				line:         0,
				match_index:  0,
			},
			search::ReplaceFilter::Lines(lines) => Self {
				path:         target.path.clone(),
				lines:        lines.clone(),
				single_match: false,
				line:         0,
				match_index:  0,
			},
			search::ReplaceFilter::Match { line, index } => Self {
				path:         target.path.clone(),
				lines:        Vec::new(),
				single_match: true,
				line:         *line,
				match_index:  *index as u32,
			},
		}
	}
}

impl From<pb::ReplaceTarget> for ReplaceTarget {
	fn from(target: pb::ReplaceTarget) -> Self {
		let filter = if target.single_match {
			search::ReplaceFilter::Match { line: target.line, index: target.match_index as usize }
		} else if !target.lines.is_empty() {
			search::ReplaceFilter::Lines(target.lines)
		} else {
			search::ReplaceFilter::All
		};
		Self { path: target.path, filter }
	}
}

impl From<&symbols::WorkspaceSymbol> for pb::WorkspaceSymbol {
	fn from(ws: &symbols::WorkspaceSymbol) -> Self {
		Self {
			path:      ws.path.clone(),
			kind:      ws.symbol.kind.code(),
			name:      ws.symbol.name.clone(),
			container: ws.symbol.container.clone(),
			line:      ws.symbol.line,
			column:    ws.symbol.column,
			score:     ws.score,
		}
	}
}

impl From<pb::WorkspaceSymbol> for symbols::WorkspaceSymbol {
	fn from(ws: pb::WorkspaceSymbol) -> Self {
		Self {
			path:   ws.path,
			symbol: symbols::DocumentSymbol {
				kind:      symbols::SymbolKind::from_code(ws.kind),
				name:      ws.name,
				container: ws.container,
				line:      ws.line,
				column:    ws.column,
			},
			score:  ws.score,
		}
	}
}

impl From<&GitBases> for pb::GitBases {
	fn from(bases: &GitBases) -> Self {
		Self { index: bases.index.clone(), head: bases.head.clone(), stage: bases.stage }
	}
}

impl From<pb::GitBases> for GitBases {
	fn from(bases: pb::GitBases) -> Self {
		Self { index: bases.index, head: bases.head, stage: bases.stage }
	}
}

#[cfg(test)]
mod tests {
	use std::ops::Range;

	use stencil_textbuf::encoding::{UTF_16LE, WINDOWS_1252};

	use super::*;
	use crate::daemon::wire::{Reply as DaemonReply, Request as DaemonRequest};

	/// A change set replacing `range` of `base` bytes with `text`.
	fn change(base: usize, range: Range<usize>, text: &str) -> ChangeSet {
		ChangeSet::replace(base, range, text)
	}

	/// A file's metadata with every field set.
	fn meta() -> Meta {
		Meta {
			path:      String::from("/tmp/ünïcode path.rs"),
			text:      TextMeta {
				encoding:      UTF_16LE,
				bom:           true,
				eol:           Eol::Mixed,
				newline:       Eol::CrLf,
				final_newline: false,
			},
			lossy:     true,
			read_only: false,
			clean:     true,
			restored:  true,
			disk:      Some(Disk { mtime: -5, size: 1 << 40, inode: 99, hash: u64::MAX }),
		}
	}

	#[test]
	fn every_file_message_round_trips_through_a_daemon_frame() {
		let meta = meta();
		let disk = meta.disk.unwrap();
		let requests = [
			Request::Open { id: 1, path: String::from("~/a"), create: true },
			Request::Resume {
				id:      2,
				path:    String::from("/a"),
				handle:  3,
				replica: 4,
				version: 5,
			},
			Request::Recover {
				id:      26,
				handle:  27,
				base:    Some(Disk { mtime: -5, size: 7, inode: 9, hash: 28 }),
				was:     29,
				replica: 30,
				version: 31,
				pending: true,
				text:    Rope::from("held ✓\n"),
			},
			Request::Recover {
				id:      26,
				handle:  27,
				base:    None,
				was:     29,
				replica: 30,
				version: 31,
				pending: false,
				text:    Rope::new(),
			},
			Request::Bytes { id: 6, path: String::from("/b"), offset: 7, len: 8 },
			Request::Thumbnail { id: 25, path: String::from("~/movie.mp4") },
			Request::Edit { handle: 9, base: 10, seq: 11, changes: change(20, 3..7, "✓ new") },
			Request::Save {
				handle:      12,
				version:     13,
				to:          Some(String::from("/c")),
				over:        Some(14),
				create_dirs: true,
			},
			Request::Save {
				handle:      12,
				version:     13,
				to:          None,
				over:        None,
				create_dirs: false,
			},
			Request::Revert { handle: 15 },
			Request::Discard { handle: 33 },
			Request::Reopen { handle: 16, encoding: String::from("windows-1252") },
			Request::Close { handle: 17, replica: 35, unseen: true },
			Request::Stat { id: 18, path: String::from("/d") },
			Request::DeleteNote { path: String::from("note:0123abcd") },
			Request::SaveNoteImage {
				id:   36,
				path: String::from("note:0123abcd"),
				png:  Bytes::from_static(b"\x89PNG"),
			},
			Request::Moved {
				id:    32,
				key:   u64::MAX,
				fresh: true,
				from:  String::from("/old"),
				to:    String::from("/new"),
			},
			Request::Stage { handle: 19, hunk: String::from("@@ -1,1 +1,1 @@\n-a\n+b\n") },
			Request::Watch { id: 20, path: String::from("/f.pdf") },
			Request::Unwatch { id: 20 },
			Request::Search {
				id:      21,
				dir:     String::from("~/proj"),
				query:   String::from("fn ünï"),
				options: search::SearchOptions {
					regex:           true,
					case_mode:       search::CaseMode::Sensitive,
					whole_word:      true,
					include_globs:   vec![String::from("*.rs")],
					exclude_globs:   vec![String::from("target/**")],
					include_hidden:  true,
					include_ignored: false,
					max_lines:       5000,
					max_file_lines:  200,
					context_before:  1,
					context_after:   2,
					folder_only:     true,
				},
			},
			Request::EndSearch { id: 21 },
			Request::LspConfig { config: LspConfig { enabled: true, ..LspConfig::default() } },
			Request::LspRequest {
				id:          23,
				handle:      0,
				path:        Some(String::from("/project/main.rs")),
				method:      String::from("definition"),
				params_json: String::from(r#"{"line":2,"col":3}"#),
			},
			Request::LspRequest {
				id:          22,
				handle:      3,
				path:        None,
				method:      String::from("hover"),
				params_json: String::from(r#"{"byte":10}"#),
			},
			Request::LspCancel { id: 22 },
			Request::Replace {
				id:          22,
				dir:         String::from("~/proj"),
				query:       String::from("foo_(\\w+)"),
				replacement: String::from("bar_$1"),
				options:     search::SearchOptions { regex: true, ..search::SearchOptions::default() },
				targets:     vec![ReplaceTarget {
					path:   String::from("src/lib.rs"),
					filter: search::ReplaceFilter::Match { line: 3, index: 1 },
				}],
			},
			Request::Format {
				id:        23,
				path:      String::from("/w/proj/src/lib.rs"),
				text:      String::from("fn main(){}\n"),
				selection: Some(0..11),
				command:   Some(String::from("rustfmt")),
			},
			Request::WorkspaceSymbols {
				id:    24,
				dir:   String::from("~/proj"),
				query: String::from("Engine"),
				limit: 100,
			},
			Request::EndWorkspaceSymbols { id: 24 },
		];
		for request in requests {
			let framed = DaemonRequest::File(request);
			assert_eq!(DaemonRequest::decode(Bytes::from(framed.encode())), Ok(framed));
		}
		let replies = [
			Reply::Meta {
				id:      1,
				handle:  2,
				replica: 3,
				meta:    meta.clone(),
				version: 4,
				size:    5,
			},
			Reply::Meta {
				id:      0,
				handle:  2,
				replica: 3,
				meta:    Meta {
					text: TextMeta { encoding: WINDOWS_1252, ..meta.text },
					disk: None,
					..meta
				},
				version: 4,
				size:    5,
			},
			Reply::Chunk {
				handle:  6,
				offset:  7,
				text:    Rope::from("héllo"),
				done:    8,
				last:    true,
				replica: 36,
			},
			Reply::Bytes {
				id:     9,
				offset: 10,
				bytes:  Bytes::from_static(&[0, 255, 1]),
				size:   11,
				last:   false,
			},
			Reply::Edited {
				handle:  12,
				version: 13,
				origin:  DISK,
				seq:     0,
				changes: change(3, 0..3, ""),
			},
			Reply::Saved { handle: 14, version: 15, disk },
			Reply::SaveFailed { handle: 16, to: None, failure: SaveFailure::Changed(disk) },
			Reply::SaveFailed {
				handle:  16,
				to:      Some(String::from("~/missing/kept.md")),
				failure: SaveFailure::Error(Error::MissingParent),
			},
			Reply::Changed { handle: 17, version: 18, disk: None, kind: DiskChange::Deleted },
			Reply::Changed { handle: 17, version: 18, disk: None, kind: DiskChange::Binary },
			Reply::Changed {
				handle:  17,
				version: 18,
				disk:    Some(disk),
				kind:    DiskChange::Reloaded,
			},
			Reply::Stat {
				id:   19,
				path: String::from("/e"),
				stat: Ok(Stat {
					kind:      EntryKind::Dir,
					size:      20,
					mtime:     -21,
					read_only: true,
				}),
			},
			Reply::Stat {
				id:   19,
				path: String::from("/e"),
				stat: Err(Error::Io(String::from("boom"))),
			},
			Reply::Refused { handle: 22, reason: String::from("view only") },
			Reply::Failed { id: 23, error: Error::Binary(24) },
			Reply::Failed { id: 23, error: Error::TooLarge(25) },
			Reply::Resumed { id: 26, handle: 27, version: 28 },
			Reply::Git { handle: 29, bases: None, staged: None },
			Reply::Moved { id: 32 },
			Reply::Git {
				handle: 30,
				bases:  Some(GitBases {
					index: Some(String::from("staged\n")),
					head:  None,
					stage: true,
				}),
				staged: Some(Ok(())),
			},
			Reply::Git {
				handle: 31,
				bases:  None,
				staged: Some(Err(String::from("hunk does not apply"))),
			},
			Reply::Found {
				id:     32,
				root:   String::from("/w/proj"),
				files:  vec![search::File {
					path:  String::from("src/ünï.rs"),
					lines: vec![search::Line {
						number: 33,
						column: 5,
						text:   String::from("let needle = needle;"),
						ranges: vec![4..10, 13..19],
						before: vec![search::ContextLine { number: 32, text: String::from("prev") }],
						after:  vec![search::ContextLine { number: 34, text: String::from("next") }],
					}],
				}],
				done:   false,
				capped: false,
			},
			Reply::Found {
				id:     32,
				root:   String::from("/w/proj"),
				files:  Vec::new(),
				done:   true,
				capped: true,
			},
			Reply::LspResponse {
				id:           33,
				ok:           true,
				payload_json: String::from(r#"{"contents":"hi"}"#),
			},
			Reply::LspDiagnostics {
				handle:      3,
				diagnostics: vec![LspDiagnostic {
					start:      0,
					end:        5,
					diagnostic: LspRawDiagnostic {
						range:               stencil_lsp::types::Range::default(),
						severity:            Some(stencil_lsp::types::DiagnosticSeverity::Warning),
						code:                None,
						source:              Some(String::from("rustc")),
						message:             String::from("unused variable"),
						tags:                None,
						related_information: None,
						data:                None,
					},
				}],
			},
			Reply::LspStatus {
				handle:       0,
				server:       String::from("rust-analyzer"),
				language:     String::from("rust"),
				workspace:    String::from("/w/proj"),
				status:       ServerStatus::Ready,
				capabilities: Some(ServerCapabilities { hover: true, ..ServerCapabilities::default() }),
			},
			Reply::Replaced {
				id:                   33,
				files_changed:        2,
				replacements:         5,
				open_buffers_updated: 1,
				errors:               vec![ReplaceError {
					path:    String::from("bad.rs"),
					message: String::from("permission denied"),
				}],
			},
			Reply::Formatted {
				id:        34,
				text:      Some(String::from("fn main() {}\n")),
				formatter: String::from("rustfmt"),
				error:     None,
			},
			Reply::WorkspaceSymbols {
				id:      35,
				root:    String::from("/w/proj"),
				symbols: vec![symbols::WorkspaceSymbol {
					path:   String::from("src/lib.rs"),
					symbol: symbols::DocumentSymbol {
						kind:      symbols::SymbolKind::Struct,
						name:      String::from("Engine"),
						container: None,
						line:      10,
						column:    11,
					},
					score:  142,
				}],
				done:    true,
			},
			Reply::NoteImage { id: 36, name: String::from("0123abcd-1.png") },
		];
		for reply in replies {
			let framed = DaemonReply::File(reply);
			assert_eq!(DaemonReply::decode(Bytes::from(framed.encode())), Ok(framed));
		}
	}

	#[test]
	fn only_a_note_id_and_a_number_name_a_note_image() {
		let longest = format!("{}-1.png", "a".repeat(64));
		for name in ["0a1b-1.png", "with-dash_2-10.png", longest.as_str()] {
			assert!(is_note_image(name), "{name}");
		}
		let too_long = format!("{}-1.png", "a".repeat(65));
		for name in [
			"",
			"0a1b.md",
			"0a1b.png",
			"0a1b-.png",
			"-1.png",
			"0a1b-x.png",
			"0a1b-+1.png",
			"0a1b-1.PNG",
			"0a1b-1.png/",
			"../0a1b-1.png",
			"/etc/0a1b-1.png",
			"a\\b-1.png",
			"note:0a1b-1.png",
			too_long.as_str(),
		] {
			assert!(!is_note_image(name), "{name}");
		}
	}

	#[test]
	fn a_change_set_that_is_unsorted_or_past_its_base_is_malformed() {
		let edit = |edits: &[(u64, u64, &str)], base_len: u64| {
			let edits = edits
				.iter()
				.map(|&(start, end, text)| pb::Edit { start, end, text: String::from(text) })
				.collect();
			Request::try_from(pb::Request {
				kind: Some(pb::request::Kind::Edit(pb::request::Edit {
					handle:  1,
					base:    2,
					seq:     3,
					changes: Some(pb::ChangeSet { base_len, edits }),
				})),
			})
		};
		assert!(edit(&[(0, 1, "x"), (3, 4, "y")], 10).is_ok());
		assert_eq!(edit(&[(3, 4, "y"), (0, 1, "x")], 10), Err(DecodeError::Malformed));
		assert_eq!(edit(&[(0, 11, "x")], 10), Err(DecodeError::Malformed));
		assert_eq!(edit(&[(4, 2, "x")], 10), Err(DecodeError::Malformed));
		// Touching edits coalesce; overlapping ones are malformed.
		assert!(edit(&[(0, 1, "x"), (1, 3, "y")], 10).is_ok());
		assert_eq!(edit(&[(0, 2, "x"), (1, 3, "y")], 10), Err(DecodeError::Malformed));
	}

	#[test]
	fn a_newer_peers_values_are_unknown_and_broken_ones_malformed() {
		let failed = |kind: i32| {
			Reply::try_from(pb::Reply {
				kind: Some(pb::reply::Kind::Failed(pb::reply::Failed {
					id:    1,
					error: Some(pb::Error { kind, size: 0, message: String::new() }),
				})),
			})
		};
		assert_eq!(failed(99), Err(DecodeError::Unknown));
		assert_eq!(failed(0), Err(DecodeError::Malformed));
		assert_eq!(failed(1), Ok(Reply::Failed { id: 1, error: Error::NotFound }));
		assert_eq!(Reply::try_from(pb::Reply { kind: None }), Err(DecodeError::Unknown));
		assert_eq!(Request::try_from(pb::Request { kind: None }), Err(DecodeError::Unknown));
		// A reply whose required message is missing.
		let bare = pb::reply::Kind::Meta(pb::reply::Meta { id: 1, ..Default::default() });
		assert_eq!(Reply::try_from(pb::Reply { kind: Some(bare) }), Err(DecodeError::Malformed));
		// Text that is not UTF-8.
		let chunk = pb::reply::Kind::Chunk(pb::reply::Chunk {
			text: Bytes::from_static(&[0xff]),
			..Default::default()
		});
		assert_eq!(Reply::try_from(pb::Reply { kind: Some(chunk) }), Err(DecodeError::Malformed));
	}

	#[test]
	fn a_found_line_whose_ranges_are_unpaired_or_outside_it_is_malformed() {
		let found = |ranges: Vec<u32>| {
			let line = pb::FoundLine {
				number: 1,
				column: 1,
				text: String::from("abc"),
				ranges,
				before: Vec::new(),
				after: Vec::new(),
			};
			let files = vec![pb::FoundFile { path: String::from("a"), lines: vec![line] }];
			let found = pb::reply::Found { id: 1, files, ..Default::default() };
			Reply::try_from(pb::Reply { kind: Some(pb::reply::Kind::Found(found)) })
		};
		assert!(found(vec![0, 3]).is_ok());
		assert_eq!(found(vec![0]), Err(DecodeError::Malformed));
		assert_eq!(found(vec![2, 1]), Err(DecodeError::Malformed));
		assert_eq!(found(vec![1, 4]), Err(DecodeError::Malformed));
	}

	#[test]
	fn a_meta_with_an_unknown_encoding_or_no_line_endings_is_malformed() {
		let good = pb::Meta::from(&meta());
		assert_eq!(Meta::try_from(good.clone()), Ok(meta()));
		let unknown = pb::Meta { encoding: String::from("ebcdic-2026"), ..good.clone() };
		assert_eq!(Meta::try_from(unknown), Err(DecodeError::Malformed));
		assert_eq!(Meta::try_from(pb::Meta { eol: 0, ..good.clone() }), Err(DecodeError::Malformed));
		assert_eq!(Meta::try_from(pb::Meta { newline: 77, ..good }), Err(DecodeError::Unknown));
	}
}

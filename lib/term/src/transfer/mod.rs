//! The kitty file transfer protocol (OSC 5113), terminal side.
//!
//! A program inside the terminal (typically `kitten transfer` on the far end of
//! an ssh session) asks this terminal to read or write files on the machine the
//! terminal runs on. Every message is an `OSC 5113` escape code carrying
//! `key=value` pairs; the keys, the encodings and the status strings are fixed
//! by the protocol.
//!
//! The terminal is a state machine over "sessions", each named by a remote
//! chosen id:
//!
//! * `ac=send` — the remote sends files to this machine. Nothing may be written
//!   until the embedder confirms the transfer, so the session reports
//!   [`TransferAction::Ask`] and waits for [`Transfers::permit`].
//! * `ac=receive` — the remote wants to read files from this machine. The
//!   remote first lists the paths it wants and the session then asks the
//!   embedder for confirmation with that list attached. Once confirmed, the
//!   session answers with a listing of what those paths expand to, and only
//!   names byte-equal to an entry of that listing may then be read: anything
//!   else, including a listed name with extra `..` segments or a trailing
//!   slash, is refused with `EPERM` without touching the file system.
//!
//! Files are created, patched and removed on the calling thread, exactly as
//! kitty does it: [`Transfers::handle`] is synchronous and returns the escape
//! codes to send back to the program. Bulk replies (file contents, rsync
//! signatures) are produced in bounded batches, so after writing a batch the
//! embedder should call [`Transfers::poll`] until it returns nothing.
//!
//! Deliberately left out: bypass values using kitty's `kitty-1` public key
//! scheme cannot be checked without the embedder's private key, so they are
//! treated as a failed bypass and the user is asked instead. `zlib` and `rsync`
//! transmission are both supported.

use std::{
	collections::{HashMap, HashSet, VecDeque},
	fs::{File, Metadata, OpenOptions},
	io::{self, Read, Seek, Write},
	path::{Component, Path, PathBuf},
	time::Duration,
};

use stencil_encoding::{
	base64::{Engine as _, STANDARD},
	hex,
};
use stencil_os::fs::LinkTo;
use web_time::Instant;

mod rsync;
mod zlib;

#[cfg(test)]
mod testutil;

/// Code of the OSC escape that carries a transfer command.
const OSC_CODE: &[u8] = b"5113";
/// Idle time after which a session is dropped, as in kitty.
const EXPIRE_TIME: Duration = Duration::from_mins(10);
/// Largest number of concurrent sessions per direction.
const MAX_ACTIVE_SESSIONS: usize = 10;
/// Largest number of file specs a session may queue.
const MAX_FILE_SPECS: usize = 8192;
/// Largest number of files an outgoing session may queue.
const MAX_QUEUED_FILES: usize = 32768;
/// Largest payload of one `data` command.
const MAX_CHUNK: usize = 4096;
/// Largest amount of bulk payload produced by one call.
const MAX_BULK_BYTES: usize = 256 * 1024;
/// Longest single path component, in bytes.
const MAX_PATH_COMPONENT: usize = 255;
/// Longest path, in bytes.
const MAX_PATH: usize = 4096;
/// Permission bits of a file created without metadata.
#[cfg(unix)]
const DEFAULT_FILE_MODE: u32 = 0o666;
/// Characters allowed in a `safe_string` field.
const SAFE_CHARS: &str = "_:./@-";

/// What the embedder must do after a call into [`Transfers`].
#[derive(Debug)]
pub enum TransferAction {
	/// Bytes of a complete OSC 5113 escape to write to the program.
	Reply(Vec<u8>),
	/// A transfer needs the user's permission; answer with
	/// [`Transfers::permit`] using the request's id.
	Ask(TransferRequest),
	/// The session with this id is over; `ok` reports whether it completed.
	Done {
		/// Session id, as chosen by the remote.
		id: String,
		/// Whether the session completed successfully.
		ok: bool,
	},
}

/// Which way the files of a session flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferDirection {
	/// The remote is sending files to this machine.
	Incoming,
	/// The remote is reading files from this machine.
	Outgoing,
}

/// One file the remote asked for, with the path it resolves to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferPath {
	/// The file id the remote used for this path.
	pub file_id:   String,
	/// The path exactly as the remote sent it.
	pub requested: String,
	/// The local path it resolves to.
	pub resolved:  String,
}

/// Details of a transfer waiting for the user's permission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferRequest {
	/// Session id, to pass back to [`Transfers::permit`].
	pub id:             String,
	/// Which way the files flow.
	pub direction:      TransferDirection,
	/// Number of paths the remote announced; zero when it is sending files,
	/// because the protocol does not let it name them before being allowed to.
	pub expected_paths: usize,
	/// The paths the remote asked for; empty when it is sending files.
	pub paths:          Vec<TransferPath>,
}

/// The actions a remote can request, with the names used on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
	/// `ac=send`: the remote starts sending files to us.
	Send,
	/// `ac=file`: a file's metadata, or a request for a file's data.
	File,
	/// `ac=data`: a chunk of a file, a signature or a delta.
	Data,
	/// `ac=end_data`: the last chunk of the above.
	EndData,
	/// `ac=receive`: the remote starts reading files from us.
	Receive,
	/// `ac=cancel`: the remote abandons the session.
	Cancel,
	/// `ac=status`: the remote answers one of our commands.
	Status,
	/// `ac=finish`: the remote is done sending files.
	Finish,
}

impl Act {
	/// The wire name of this action.
	const fn name(self) -> &'static str {
		match self {
			Self::Send => "send",
			Self::File => "file",
			Self::Data => "data",
			Self::EndData => "end_data",
			Self::Receive => "receive",
			Self::Cancel => "cancel",
			Self::Status => "status",
			Self::Finish => "finish",
		}
	}

	/// Parses a wire name.
	fn parse(name: &str) -> Option<Self> {
		[
			Self::Send,
			Self::File,
			Self::Data,
			Self::EndData,
			Self::Receive,
			Self::Cancel,
			Self::Status,
			Self::Finish,
		]
		.into_iter()
		.find(|act| act.name() == name)
	}
}

/// How a file's data is compressed on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Compression {
	/// Data is sent as is.
	#[default]
	None,
	/// Data is a zlib stream.
	Zlib,
}

impl Compression {
	/// The wire name of this compression.
	const fn name(self) -> &'static str {
		match self {
			Self::None => "none",
			Self::Zlib => "zlib",
		}
	}

	/// Parses a wire name.
	fn parse(name: &str) -> Option<Self> {
		match name {
			"none" => Some(Self::None),
			"zlib" => Some(Self::Zlib),
			_ => None,
		}
	}
}

/// What kind of file system object a file is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FileType {
	/// A regular file.
	#[default]
	Regular,
	/// A directory.
	Directory,
	/// A symbolic link.
	Symlink,
	/// A hard link to another file of the same session.
	Link,
}

impl FileType {
	/// The wire name of this file type.
	const fn name(self) -> &'static str {
		match self {
			Self::Regular => "regular",
			Self::Directory => "directory",
			Self::Symlink => "symlink",
			Self::Link => "link",
		}
	}

	/// Parses a wire name.
	fn parse(name: &str) -> Option<Self> {
		match name {
			"regular" => Some(Self::Regular),
			"directory" => Some(Self::Directory),
			"symlink" => Some(Self::Symlink),
			"link" => Some(Self::Link),
			_ => None,
		}
	}
}

/// How a file's data is transmitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TransmissionType {
	/// The file's bytes are sent as is.
	#[default]
	Simple,
	/// Only a binary delta is sent, based on a block signature.
	Rsync,
}

impl TransmissionType {
	/// The wire name of this transmission type.
	const fn name(self) -> &'static str {
		match self {
			Self::Simple => "simple",
			Self::Rsync => "rsync",
		}
	}

	/// Parses a wire name.
	fn parse(name: &str) -> Option<Self> {
		match name {
			"simple" => Some(Self::Simple),
			"rsync" => Some(Self::Rsync),
			_ => None,
		}
	}
}

/// One transfer command.
///
/// Fields keep kitty's defaults so that serialization can leave them out, and
/// unknown keys are ignored when parsing, as the protocol requires.
#[derive(Clone, Debug)]
struct Ftc {
	action:      Act,
	compression: Compression,
	ftype:       FileType,
	ttype:       TransmissionType,
	id:          String,
	file_id:     String,
	bypass:      String,
	quiet:       i64,
	mtime:       i64,
	permissions: i64,
	size:        i64,
	name:        String,
	status:      String,
	parent:      String,
	data:        Vec<u8>,
}

impl Ftc {
	/// A command with every optional field at its default.
	fn new(action: Act, id: &str) -> Self {
		Self {
			action,
			compression: Compression::None,
			ftype: FileType::Regular,
			ttype: TransmissionType::Simple,
			id: id.to_owned(),
			file_id: String::new(),
			bypass: String::new(),
			quiet: 0,
			mtime: -1,
			permissions: -1,
			size: -1,
			name: String::new(),
			status: String::new(),
			parent: String::new(),
			data: Vec::new(),
		}
	}

	/// A `status` reply carrying one of the protocol's status strings.
	fn status(
		id: &str,
		file_id: &str,
		status: &str,
		name: &str,
		size: i64,
		ttype: TransmissionType,
	) -> Self {
		Self {
			file_id: file_id.to_owned(),
			status: status.to_owned(),
			name: name.to_owned(),
			size,
			ttype,
			..Self::new(Act::Status, id)
		}
	}

	/// Serializes this command as a complete OSC 5113 escape.
	fn serialize(&self) -> Vec<u8> {
		let mut out = Vec::with_capacity(64);
		out.extend_from_slice(b"\x1b]");
		out.extend_from_slice(OSC_CODE);
		let field = |out: &mut Vec<u8>, key: &str, value: &[u8]| {
			out.push(b';');
			out.extend_from_slice(key.as_bytes());
			out.push(b'=');
			out.extend_from_slice(value);
		};
		field(&mut out, "ac", self.action.name().as_bytes());
		if self.compression != Compression::None {
			field(&mut out, "zip", self.compression.name().as_bytes());
		}
		if self.ftype != FileType::Regular {
			field(&mut out, "ft", self.ftype.name().as_bytes());
		}
		if self.ttype != TransmissionType::Simple {
			field(&mut out, "tt", self.ttype.name().as_bytes());
		}
		if !self.id.is_empty() {
			field(&mut out, "id", sanitized(&self.id).as_bytes());
		}
		if !self.file_id.is_empty() {
			field(&mut out, "fid", sanitized(&self.file_id).as_bytes());
		}
		if !self.bypass.is_empty() {
			field(&mut out, "pw", STANDARD.encode(self.bypass.as_bytes()).as_bytes());
		}
		let mut num = std::fmt::NumBuffer::new();
		if self.quiet != 0 {
			field(&mut out, "q", self.quiet.format_into(&mut num).as_bytes());
		}
		if self.mtime != -1 {
			field(&mut out, "mod", self.mtime.format_into(&mut num).as_bytes());
		}
		if self.permissions != -1 {
			field(&mut out, "prm", self.permissions.format_into(&mut num).as_bytes());
		}
		if self.size != -1 {
			field(&mut out, "sz", self.size.format_into(&mut num).as_bytes());
		}
		if !self.name.is_empty() {
			field(&mut out, "n", STANDARD.encode(self.name.as_bytes()).as_bytes());
		}
		if !self.status.is_empty() {
			field(&mut out, "st", STANDARD.encode(self.status.as_bytes()).as_bytes());
		}
		if !self.parent.is_empty() {
			field(&mut out, "pr", sanitized(&self.parent).as_bytes());
		}
		if !self.data.is_empty() {
			field(&mut out, "d", STANDARD.encode(&self.data).as_bytes());
		}
		out.extend_from_slice(b"\x1b\\");
		out
	}

	/// Parses one command payload, the bytes after `5113;`.
	fn parse(payload: &[u8]) -> Option<Self> {
		let text = std::str::from_utf8(payload).ok()?;
		let mut action = None;
		let mut ftc = Self::new(Act::Send, "");
		for item in text.split(';') {
			let Some((key, value)) = item.split_once('=') else {
				continue;
			};
			match key {
				"ac" => action = Act::parse(value),
				"zip" => ftc.compression = Compression::parse(value)?,
				"ft" => ftc.ftype = FileType::parse(value)?,
				"tt" => ftc.ttype = TransmissionType::parse(value)?,
				"id" => ftc.id = sanitized(value),
				"fid" => ftc.file_id = sanitized(value),
				"pw" => ftc.bypass = text_field(value)?,
				"q" => ftc.quiet = value.parse().ok()?,
				"mod" => ftc.mtime = value.parse().ok()?,
				"prm" => ftc.permissions = value.parse().ok()?,
				"sz" => ftc.size = value.parse().ok()?,
				"n" => ftc.name = text_field(value)?,
				"st" => ftc.status = text_field(value)?,
				"pr" => ftc.parent = sanitized(value),
				"d" => ftc.data = STANDARD.decode(value).ok()?,
				_ => (),
			}
		}
		ftc.action = action?;
		Some(ftc)
	}
}

/// Keeps only the characters allowed in a `safe_string` field.
fn sanitized(value: &str) -> String {
	value
		.chars()
		.filter(|c| c.is_ascii_alphanumeric() || SAFE_CHARS.contains(*c))
		.collect()
}

/// The UTF-8 text a base64 field (`pw`, `n`, `st`) carries.
fn text_field(value: &str) -> Option<String> {
	String::from_utf8(STANDARD.decode(value).ok()?).ok()
}

/// A failed transfer step, rendered as one of the protocol's error statuses.
#[derive(Clone, Debug)]
struct TransferError {
	/// The error name, either a protocol status or an `errno` name.
	code:    String,
	/// Human readable explanation, appended after a colon.
	msg:     String,
	/// The file this refers to, when it is about one file.
	file_id: String,
}

impl TransferError {
	/// An error with an explicit status name.
	fn new(code: &str, msg: &str) -> Self {
		Self { code: code.to_owned(), msg: msg.to_owned(), file_id: String::new() }
	}

	/// An error named after the `errno` an OS call failed with.
	///
	/// Errors that do not come from the OS still get the matching status name,
	/// and errors carrying their own explanation, such as a bad zlib stream or
	/// a failed rsync checksum, keep that message.
	fn from_io(err: &io::Error, msg: &str) -> Self {
		if err.raw_os_error().is_some() {
			return Self::new(errno_name(err), msg);
		}
		let code = match err.kind() {
			io::ErrorKind::IsADirectory => "EISDIR",
			io::ErrorKind::NotADirectory => "ENOTDIR",
			io::ErrorKind::NotFound => "ENOENT",
			io::ErrorKind::PermissionDenied => "EPERM",
			io::ErrorKind::AlreadyExists => "EEXIST",
			_ => "EINVAL",
		};
		// Errors without an errno are the ones this module raises itself, and
		// they already say what went wrong.
		Self::new(code, &err.to_string())
	}

	/// Attributes this error to a file.
	fn for_file(mut self, file_id: &str) -> Self {
		file_id.clone_into(&mut self.file_id);
		self
	}

	/// The status string, `CODE` or `CODE:message`.
	fn status(&self) -> String {
		if self.msg.is_empty() {
			self.code.clone()
		} else {
			format!("{}:{}", self.code, self.msg)
		}
	}

	/// The reply that reports this error.
	fn reply(&self, id: &str) -> Ftc {
		Ftc::status(id, &self.file_id, &self.status(), "", -1, TransmissionType::Simple)
	}
}

/// The name of the `errno` an OS call failed with, as kitty reports it.
#[cfg(native)]
fn errno_name(err: &io::Error) -> &'static str {
	let Some(raw) = err.raw_os_error() else {
		return "EFAIL";
	};
	match raw {
		libc::EPERM => "EPERM",
		libc::ENOENT => "ENOENT",
		libc::ESRCH => "ESRCH",
		libc::EINTR => "EINTR",
		libc::EIO => "EIO",
		libc::ENXIO => "ENXIO",
		libc::E2BIG => "E2BIG",
		libc::ENOEXEC => "ENOEXEC",
		libc::EBADF => "EBADF",
		libc::ECHILD => "ECHILD",
		libc::EAGAIN => "EAGAIN",
		libc::ENOMEM => "ENOMEM",
		libc::EACCES => "EACCES",
		libc::EFAULT => "EFAULT",
		libc::EBUSY => "EBUSY",
		libc::EEXIST => "EEXIST",
		libc::EXDEV => "EXDEV",
		libc::ENODEV => "ENODEV",
		libc::ENOTDIR => "ENOTDIR",
		libc::EISDIR => "EISDIR",
		libc::EINVAL => "EINVAL",
		libc::ENFILE => "ENFILE",
		libc::EMFILE => "EMFILE",
		libc::ENOTTY => "ENOTTY",
		libc::ETXTBSY => "ETXTBSY",
		libc::EFBIG => "EFBIG",
		libc::ENOSPC => "ENOSPC",
		libc::ESPIPE => "ESPIPE",
		libc::EROFS => "EROFS",
		libc::EMLINK => "EMLINK",
		libc::EPIPE => "EPIPE",
		libc::EDOM => "EDOM",
		libc::ERANGE => "ERANGE",
		libc::ENAMETOOLONG => "ENAMETOOLONG",
		libc::ENOSYS => "ENOSYS",
		libc::ENOTEMPTY => "ENOTEMPTY",
		libc::ELOOP => "ELOOP",
		libc::EOVERFLOW => "EOVERFLOW",
		_ => "EFAIL",
	}
}

/// The name of the `errno` an OS call failed with: wasm32 has no OS calls,
/// so there is none.
#[cfg(wasm)]
const fn errno_name(_err: &io::Error) -> &'static str {
	"EFAIL"
}

/// The escape codes produced by one call.
#[derive(Default)]
struct Out {
	/// Actions in the order they must be handled.
	actions: Vec<TransferAction>,
	/// Bulk payload produced so far, capped at [`MAX_BULK_BYTES`].
	bulk:    usize,
}

impl Out {
	/// Adds a reply.
	fn reply(&mut self, ftc: &Ftc) {
		self.actions.push(TransferAction::Reply(ftc.serialize()));
	}

	/// Adds a bulk reply, counting its payload against the batch budget.
	fn bulk_reply(&mut self, ftc: &Ftc, payload: usize) {
		self.bulk += payload;
		self.reply(ftc);
	}

	/// Adds a permission request.
	fn ask(&mut self, request: TransferRequest) {
		self.actions.push(TransferAction::Ask(request));
	}

	/// Adds a session completion.
	fn done(&mut self, id: &str, ok: bool) {
		self
			.actions
			.push(TransferAction::Done { id: id.to_owned(), ok });
	}

	/// Whether more bulk payload may be produced in this batch.
	const fn has_room(&self) -> bool {
		self.bulk < MAX_BULK_BYTES
	}
}

/// Resolves a path sent by the remote to a local path.
///
/// A leading `~/` is anchored at the home directory, as are relative paths;
/// `.` and `..` components are resolved lexically. Paths the protocol cannot
/// represent, such as ones with a NUL byte or an over long component, are
/// rejected.
fn resolve_path(name: &str, home: &Path) -> Result<PathBuf, TransferError> {
	if name.is_empty() {
		return Err(TransferError::new("EINVAL", &stencil_i18n::tr!("transfer_mod.empty_path")));
	}
	if name.contains('\0') {
		return Err(TransferError::new(
			"EINVAL",
			&stencil_i18n::tr!("transfer_mod.path_contains_a_nul_byte"),
		));
	}
	if name.len() > MAX_PATH {
		return Err(TransferError::new(
			"EINVAL",
			&stencil_i18n::tr!("transfer_mod.path_is_longer_than_4096_bytes"),
		));
	}
	let expanded = if name == "~" {
		home.to_path_buf()
	} else {
		name.strip_prefix("~/").map_or_else(
			|| {
				let path = PathBuf::from(name);
				if path.is_absolute() {
					path
				} else {
					home.join(path)
				}
			},
			|rest| home.join(rest),
		)
	};
	let resolved = normalize(&expanded);
	for component in resolved.components() {
		if let Component::Normal(part) = component
			&& part.as_encoded_bytes().len() > MAX_PATH_COMPONENT
		{
			return Err(TransferError::new(
				"EINVAL",
				&stencil_i18n::tr!("transfer_mod.path_component_is_longer_than_255_bytes"),
			));
		}
	}
	Ok(resolved)
}

/// Resolves `.` and `..` components without touching the file system.
fn normalize(path: &Path) -> PathBuf {
	let mut out = PathBuf::new();
	for component in path.components() {
		match component {
			Component::CurDir => (),
			Component::ParentDir => {
				out.pop();
			},
			other => out.push(other.as_os_str()),
		}
	}
	out
}

/// Renders a path for the protocol, which only carries UTF-8.
fn path_to_string(path: &Path) -> String {
	path.to_string_lossy().into_owned()
}

/// A lexically relative path from `base` to `target`, both absolute.
fn relative_path(target: &Path, base: &Path) -> PathBuf {
	let mut target_parts = target.components().peekable();
	let mut base_parts = base.components().peekable();
	while target_parts.peek().is_some() && target_parts.peek() == base_parts.peek() {
		target_parts.next();
		base_parts.next();
	}
	let mut out = PathBuf::new();
	for _ in base_parts {
		out.push("..");
	}
	out.extend(target_parts.map(Component::as_os_str));
	if out.is_empty() {
		PathBuf::from(".")
	} else {
		out
	}
}

/// Creates a file for writing, refusing to follow a symbolic link.
fn create_file(path: &Path, mode: Option<u32>) -> io::Result<File> {
	let mut options = OpenOptions::new();
	options.write(true).create(true).truncate(true);
	#[cfg(unix)]
	{
		use std::os::unix::fs::OpenOptionsExt as _;
		options.mode(mode.unwrap_or(DEFAULT_FILE_MODE));
		options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
	}
	#[cfg(not(unix))]
	let _ = mode;
	options.open(path)
}

/// The number of hard links to a file.
#[cfg_attr(
	not(unix),
	expect(clippy::missing_const_for_fn, reason = "only Unix reports hard links")
)]
fn link_count(meta: &Metadata) -> u64 {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		meta.nlink()
	}
	#[cfg(not(unix))]
	{
		let _ = meta;
		1
	}
}

/// The device and inode that identify a file, used to spot hard links; `None`
/// where the platform reports no such identity.
#[cfg_attr(unix, expect(clippy::unnecessary_wraps, reason = "other platforms report no inode"))]
#[cfg_attr(not(unix), expect(clippy::missing_const_for_fn, reason = "only Unix reports inodes"))]
fn inode_key(meta: &Metadata) -> Option<(u64, u64)> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		Some((meta.dev(), meta.ino()))
	}
	#[cfg(not(unix))]
	{
		let _ = meta;
		None
	}
}

/// The modification time of a file, in nanoseconds since the epoch.
fn mtime_nanos(meta: &Metadata) -> i64 {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		meta
			.mtime()
			.saturating_mul(1_000_000_000)
			.saturating_add(meta.mtime_nsec())
	}
	#[cfg(not(unix))]
	{
		meta
			.modified()
			.ok()
			.and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
			.map_or_default(|since| since.as_nanos() as i64)
	}
}

/// The permission bits of a file, ignoring its type.
#[cfg_attr(
	not(unix),
	expect(clippy::missing_const_for_fn, reason = "only Unix has permission bits")
)]
fn mode_bits(meta: &Metadata) -> u32 {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		meta.mode() & 0o7777
	}
	#[cfg(not(unix))]
	{
		let _ = meta;
		0o644
	}
}

/// Applies permission bits to a path, optionally to a symlink itself.
#[cfg_attr(
	not(unix),
	expect(
		clippy::missing_const_for_fn,
		clippy::unnecessary_wraps,
		reason = "only Unix has permission bits to apply, and that can fail"
	)
)]
fn set_mode(path: &Path, mode: u32, symlink: bool) -> io::Result<()> {
	#[cfg(unix)]
	{
		if symlink {
			let bytes = path_to_c_string(path)?;
			// SAFETY: the path is a live NUL terminated string and the flags
			// are the documented ones for fchmodat.
			let rc = unsafe {
				libc::fchmodat(
					libc::AT_FDCWD,
					bytes.as_ptr(),
					mode as libc::mode_t,
					libc::AT_SYMLINK_NOFOLLOW,
				)
			};
			if rc == 0 {
				Ok(())
			} else {
				Err(io::Error::last_os_error())
			}
		} else {
			use std::os::unix::fs::PermissionsExt as _;
			std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
		}
	}
	#[cfg(not(unix))]
	{
		let _ = (path, mode, symlink);
		Ok(())
	}
}

/// Sets the modification and access time of a path from nanoseconds since the
/// epoch, optionally on a symlink itself.
fn set_times(path: &Path, nanos: i64, symlink: bool) -> io::Result<()> {
	#[cfg(not(unix))]
	if symlink {
		return Ok(());
	}
	let since = Duration::from_nanos(nanos.unsigned_abs());
	let time = if nanos < 0 {
		std::time::UNIX_EPOCH.checked_sub(since)
	} else {
		std::time::UNIX_EPOCH.checked_add(since)
	};
	let Some(time) = time else {
		return Err(io::Error::new(io::ErrorKind::InvalidInput, "timestamp out of range"));
	};
	#[cfg(unix)]
	{
		let times = std::fs::FileTimes::new()
			.set_accessed(time)
			.set_modified(time);
		if symlink {
			std::fs::set_times_nofollow(path, times)
		} else {
			std::fs::set_times(path, times)
		}
	}
	#[cfg(not(unix))]
	{
		let file = OpenOptions::new().write(true).open(path)?;
		file.set_times(std::fs::FileTimes::new().set_modified(time))
	}
}

/// Converts a path to a NUL terminated byte string for a libc call.
#[cfg(unix)]
fn path_to_c_string(path: &Path) -> io::Result<std::ffi::CString> {
	use std::os::unix::ffi::OsStrExt as _;
	std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| {
		io::Error::new(
			io::ErrorKind::InvalidInput,
			stencil_i18n::tr!("transfer_mod.path_contains_a_nul_byte_2").into_owned(),
		)
	})
}

/// Whether the remote may read the given path.
#[cfg_attr(
	not(unix),
	expect(clippy::missing_const_for_fn, reason = "only Unix checks read access")
)]
fn is_readable(path: &Path) -> bool {
	#[cfg(unix)]
	{
		let Ok(bytes) = path_to_c_string(path) else {
			return false;
		};
		// SAFETY: the path is a live NUL terminated string.
		let rc = unsafe {
			libc::faccessat(libc::AT_FDCWD, bytes.as_ptr(), libc::R_OK, libc::AT_SYMLINK_NOFOLLOW)
		};
		if rc == 0 {
			return true;
		}
		// A platform that cannot check a symlink itself reports EINVAL; treat
		// that as readable, as the symlink's own bits are meaningless there.
		let errno = io::Error::last_os_error().raw_os_error();
		errno == Some(libc::EINVAL) || errno == Some(libc::ENOTSUP)
	}
	#[cfg(not(unix))]
	{
		let _ = path;
		true
	}
}

/// A destination file of an incoming session.
struct DestFile {
	/// The remote's id for this file.
	file_id:       String,
	/// The local path being written.
	name:          PathBuf,
	/// What kind of object it is.
	ftype:         FileType,
	/// How its data is transmitted.
	ttype:         TransmissionType,
	/// The block size of the rsync signature we sent, when patching.
	block_size:    u32,
	/// Modification time to apply, in nanoseconds since the epoch.
	mtime:         Option<i64>,
	/// Permission bits to apply.
	permissions:   Option<u32>,
	/// Whether the path has to be unlinked before writing.
	needs_unlink:  bool,
	/// The decompressor when the data is compressed.
	zip:           Option<zlib::Decompressor>,
	/// Where the bytes are being written.
	sink:          Sink,
	/// Number of bytes written so far, after decompression.
	bytes_written: u64,
	/// Whether a write failed, after which further data is dropped.
	failed:        bool,
	/// Whether the file is complete.
	closed:        bool,
	/// The accumulated target of a symlink or hard link.
	link_target:   Vec<u8>,
}

/// Where a destination file's bytes go.
enum Sink {
	/// Nothing written yet; the file is created on the first write.
	NotStarted,
	/// A regular file, written directly.
	Plain(File),
	/// An rsync delta applied to a file that already exists.
	Patch(Box<PatchSink>),
	/// A symlink or hard link, whose target is accumulated first.
	Link,
	/// A directory, which never takes data.
	Directory,
}

/// Applies an rsync delta in a temporary file that replaces the target.
struct PatchSink {
	/// The file being patched.
	target:    PathBuf,
	/// The patcher, created together with the temporary file.
	patcher:   Option<rsync::Patcher>,
	/// The temporary file holding the patched content.
	temp_path: Option<PathBuf>,
	/// Whether the temporary file has replaced the target.
	persisted: bool,
}

impl PatchSink {
	/// The patcher, creating the temporary file on first use.
	fn patcher(&mut self, block_size: u32) -> io::Result<&mut rsync::Patcher> {
		if self.patcher.is_none() {
			let dir = self.target.parent().unwrap_or_else(|| Path::new("."));
			let temp_path = create_temp_path(dir);
			let out = create_file(&temp_path, Some(0o600))?;
			let src = File::open(&self.target)?;
			self.temp_path = Some(temp_path);
			self.patcher = Some(rsync::Patcher::new(src, out, block_size));
		}
		self.patcher.as_mut().ok_or_else(|| {
			io::Error::other(stencil_i18n::tr!("transfer_mod.patcher_vanished").into_owned())
		})
	}

	/// Replaces the target with the patched file.
	fn persist(&mut self) -> io::Result<()> {
		let patcher = self.patcher.as_mut().ok_or_else(|| {
			io::Error::other(stencil_i18n::tr!("transfer_mod.no_patched_file").into_owned())
		})?;
		patcher.finish()?;
		let temp_path = self.temp_path.clone().ok_or_else(|| {
			io::Error::other(stencil_i18n::tr!("transfer_mod.no_temporary_file").into_owned())
		})?;
		// Dropping the patcher closes the temporary file before it is renamed.
		self.patcher = None;
		std::fs::rename(&temp_path, &self.target)?;
		self.persisted = true;
		Ok(())
	}
}

impl Drop for PatchSink {
	fn drop(&mut self) {
		if !self.persisted
			&& let Some(path) = self.temp_path.take()
		{
			let _ = std::fs::remove_file(path);
		}
	}
}

/// Builds a temporary file path next to `dir` that does not exist yet.
fn create_temp_path(dir: &Path) -> PathBuf {
	static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
	let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	#[cfg(native)]
	let name = format!(".stencil-transfer-{}-{n}.tmp", std::process::id());
	// wasm32 has no process ids, nor another process to share a directory with.
	#[cfg(wasm)]
	let name = format!(".stencil-transfer-{n}.tmp");
	dir.join(name)
}

impl DestFile {
	/// Prepares to write the file described by an incoming `file` command.
	fn new(ftc: &Ftc, name: PathBuf) -> Self {
		let existing = std::fs::symlink_metadata(&name).ok();
		let needs_unlink = existing
			.as_ref()
			.is_some_and(|meta| meta.file_type().is_symlink() || link_count(meta) > 1);
		let ftype = ftc.ftype;
		let sink = match ftype {
			FileType::Directory => Sink::Directory,
			FileType::Symlink | FileType::Link => Sink::Link,
			FileType::Regular => Sink::NotStarted,
		};
		Self {
			file_id: ftc.file_id.clone(),
			name,
			ftype,
			ttype: TransmissionType::Simple,
			block_size: 0,
			mtime: (ftc.mtime != -1).then_some(ftc.mtime),
			permissions: u32::try_from(ftc.permissions)
				.ok()
				.map(|mode| mode & 0o7777),
			needs_unlink,
			zip: (ftc.compression == Compression::Zlib && ftype == FileType::Regular)
				.then(zlib::Decompressor::new),
			sink,
			bytes_written: 0,
			failed: false,
			closed: ftype == FileType::Directory,
			link_target: Vec::new(),
		}
	}

	/// The path as the protocol carries it.
	fn display_name(&self) -> String {
		path_to_string(&self.name)
	}

	/// Creates the parent directories of the file.
	fn make_parent_dirs(&self) -> io::Result<()> {
		if let Some(parent) = self.name.parent()
			&& !parent.is_empty()
		{
			std::fs::create_dir_all(parent)?;
		}
		Ok(())
	}

	/// Removes an existing file that must not be written through.
	fn unlink_existing(&mut self, force: bool) {
		if force || self.needs_unlink {
			let _ = std::fs::remove_file(&self.name);
			self.needs_unlink = false;
		}
	}

	/// Writes the bytes of one `data` or `end_data` command.
	///
	/// `files` is the rest of the session, needed to resolve links that point
	/// at another file being transferred.
	fn write_data(
		&mut self,
		files: &HashMap<String, Self>,
		data: &[u8],
		is_last: bool,
	) -> io::Result<()> {
		match self.ftype {
			FileType::Directory => Err(io::Error::new(
				io::ErrorKind::IsADirectory,
				stencil_i18n::tr!("transfer_mod.cannot_write_data_to_a_directory_entry").into_owned(),
			)),
			_ if self.closed => Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				stencil_i18n::tr!("transfer_mod.cannot_write_to_a_closed_file").into_owned(),
			)),
			FileType::Symlink | FileType::Link => {
				self.link_target.extend_from_slice(data);
				self.bytes_written += data.len() as u64;
				if is_last {
					self.create_link(files)?;
				}
				Ok(())
			},
			FileType::Regular => self.write_regular(data, is_last),
		}
	}

	/// Writes the bytes of a regular file, decompressing them if needed.
	fn write_regular(&mut self, data: &[u8], is_last: bool) -> io::Result<()> {
		if matches!(self.sink, Sink::NotStarted) {
			self.make_parent_dirs()?;
			self.unlink_existing(false);
			self.sink = match self.ttype {
				TransmissionType::Rsync => Sink::Patch(Box::new(PatchSink {
					target:    self.name.clone(),
					patcher:   None,
					temp_path: None,
					persisted: false,
				})),
				TransmissionType::Simple => Sink::Plain(create_file(&self.name, self.permissions)?),
			};
		}
		self.push_bytes(data, is_last)?;
		if is_last {
			self.finish()?;
		}
		Ok(())
	}

	/// Feeds bytes to whatever is writing this file.
	fn push_bytes(&mut self, data: &[u8], is_last: bool) -> io::Result<()> {
		let written = &mut self.bytes_written;
		let zip = &mut self.zip;
		match &mut self.sink {
			Sink::Plain(file) => {
				if let Some(state) = zip {
					state.decompress(data, is_last, &mut |chunk| {
						file.write_all(chunk)?;
						*written += chunk.len() as u64;
						Ok(())
					})
				} else {
					file.write_all(data)?;
					*written += data.len() as u64;
					Ok(())
				}
			},
			Sink::Patch(patch) => {
				let block_size = self.block_size;
				let patcher = patch.patcher(block_size)?;
				match zip {
					Some(state) => state.decompress(data, is_last, &mut |chunk| patcher.update(chunk)),
					None => patcher.update(data),
				}?;
				*written = patcher.total_data();
				Ok(())
			},
			_ => {
				Err(io::Error::other(stencil_i18n::tr!("transfer_mod.no_writable_sink").into_owned()))
			},
		}
	}

	/// Completes a regular file: stores a patch, closes and sets metadata.
	fn finish(&mut self) -> io::Result<()> {
		if let Sink::Patch(patch) = &mut self.sink {
			patch.persist()?;
			self.bytes_written =
				std::fs::metadata(&self.name).map_or(self.bytes_written, |meta| meta.len());
		}
		if let Sink::Plain(file) = &mut self.sink {
			file.flush()?;
		}
		self.closed = true;
		self.apply_metadata(false)
	}

	/// Creates the symlink or hard link this entry describes.
	fn create_link(&mut self, files: &HashMap<String, Self>) -> io::Result<()> {
		let target = self.link_target(files)?;
		self.make_parent_dirs()?;
		self.unlink_existing(true);
		if self.ftype == FileType::Symlink {
			stencil_os::fs::symlink(&target, &self.name, LinkTo::File)?;
		} else {
			std::fs::hard_link(&target, &self.name)?;
		}
		self.closed = true;
		self.apply_metadata(true)
	}

	/// Resolves the accumulated link data into a target path.
	fn link_target(&self, files: &HashMap<String, Self>) -> io::Result<PathBuf> {
		let text = String::from_utf8_lossy(&self.link_target);
		let unknown = |what: &str| {
			io::Error::new(
				io::ErrorKind::InvalidInput,
				stencil_i18n::tr!("transfer_mod.unknown_link_target_type", what = what),
			)
		};
		if let Some(fid) = text.strip_prefix("fid:") {
			let other = files.get(fid).ok_or_else(|| unknown(fid))?;
			return Ok(if self.ftype == FileType::Symlink {
				let base = self.name.parent().unwrap_or_else(|| Path::new("/"));
				relative_path(&other.name, base)
			} else {
				other.name.clone()
			});
		}
		if let Some(fid) = text.strip_prefix("fid_abs:") {
			return Ok(files.get(fid).ok_or_else(|| unknown(fid))?.name.clone());
		}
		if let Some(rest) = text.strip_prefix("path:") {
			let path = PathBuf::from(rest);
			if path.is_absolute() || self.ftype == FileType::Symlink {
				return Ok(path);
			}
			let base = self.name.parent().unwrap_or_else(|| Path::new("/"));
			return Ok(base.join(path));
		}
		Err(unknown(&text))
	}

	/// Applies the permissions and modification time of this entry.
	fn apply_metadata(&self, symlink: bool) -> io::Result<()> {
		// A platform that cannot change a symlink's own mode or time is not an
		// error, matching kitty.
		if let Some(mode) = self.permissions
			&& let Err(err) = set_mode(&self.name, mode, symlink)
			&& !symlink
		{
			return Err(err);
		}
		if let Some(nanos) = self.mtime
			&& let Err(err) = set_times(&self.name, nanos, symlink)
			&& !symlink
		{
			return Err(err);
		}
		Ok(())
	}
}

/// A file of an outgoing session, read block by block as it is transmitted.
struct SourceFile {
	/// The remote's id for this file.
	file_id:               String,
	/// Whether an rsync signature is still awaited.
	waiting_for_signature: bool,
	/// Whether all of its data has been produced.
	transmitted:           bool,
	/// Size in bytes, as reported by the file system.
	size:                  u64,
	/// The open file, for regular files.
	file:                  Option<File>,
	/// The target of a symlink, which is transmitted instead of contents.
	target:                Option<Vec<u8>>,
	/// The compressor when the data is compressed.
	zip:                   Option<zlib::Compressor>,
	/// The differ when a delta is transmitted.
	differ:                Option<rsync::Differ>,
	/// Scratch space for one uncompressed chunk.
	scratch:               Vec<u8>,
}

impl SourceFile {
	/// Opens the file a `file` command of an outgoing session asks for.
	fn new(ftc: &Ftc) -> io::Result<Self> {
		let path = PathBuf::from(&ftc.name);
		let meta = std::fs::symlink_metadata(&path)?;
		if meta.is_dir() {
			return Err(io::Error::new(
				io::ErrorKind::InvalidInput,
				stencil_i18n::tr!("transfer_mod.cannot_send_a_directory").into_owned(),
			));
		}
		let mut file = Self {
			file_id:               ftc.file_id.clone(),
			waiting_for_signature: ftc.ttype == TransmissionType::Rsync,
			transmitted:           false,
			size:                  meta.len(),
			file:                  None,
			target:                None,
			zip:                   None,
			differ:                None,
			scratch:               Vec::new(),
		};
		if meta.file_type().is_symlink() {
			file.target = Some(
				std::fs::read_link(&path)?
					.as_os_str()
					.as_encoded_bytes()
					.to_vec(),
			);
		} else {
			let handle = File::open(&path)?;
			if ftc.compression == Compression::Zlib {
				file.zip = Some(zlib::Compressor::new());
			}
			if file.waiting_for_signature {
				file.differ = Some(rsync::Differ::new(handle));
			} else {
				file.file = Some(handle);
			}
		}
		Ok(file)
	}

	/// Whether this file can be transmitted without waiting for anything.
	const fn ready(&self) -> bool {
		!self.transmitted && !self.waiting_for_signature
	}

	/// Feeds signature bytes the remote sent for this file.
	///
	/// `is_last` marks the end of the signature, after which the delta can be
	/// produced.
	fn add_signature(
		&mut self,
		file_id: &str,
		data: &[u8],
		is_last: bool,
	) -> Result<(), TransferError> {
		let Some(differ) = self.differ.as_mut() else {
			return Err(TransferError::new(
				"EINVAL",
				&stencil_i18n::tr!("transfer_mod.unexpected_signature", file_id = file_id),
			));
		};
		differ.add_signature_data(data).map_err(|err| {
			TransferError::from_io(&err, &stencil_i18n::tr!("transfer_mod.failed_to_read_signature"))
		})?;
		if is_last {
			differ.finish_signature_data().map_err(|err| {
				TransferError::from_io(
					&err,
					&stencil_i18n::tr!("transfer_mod.failed_to_read_signature"),
				)
			})?;
			self.waiting_for_signature = false;
		}
		Ok(())
	}

	/// Produces the next chunk of this file's data into `out`.
	///
	/// Returns whether this was the last chunk, in which case an `end_data`
	/// command closes the file. An empty payload that is not the last is
	/// reported as "nothing to send".
	fn next_chunk(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
		out.clear();
		let mut raw = std::mem::take(&mut self.scratch);
		let filled = self.fill(&mut raw)?;
		match self.zip.as_mut() {
			Some(zip) => {
				zip.compress(&raw[..filled], out);
				if self.transmitted {
					zip.finish(out);
				}
			},
			None => out.extend_from_slice(&raw[..filled]),
		}
		self.scratch = raw;
		Ok(self.transmitted)
	}

	/// Fills `raw` with the next uncompressed chunk, returning its length.
	fn fill(&mut self, raw: &mut Vec<u8>) -> io::Result<usize> {
		raw.clear();
		if let Some(target) = &self.target {
			raw.extend_from_slice(target);
			self.transmitted = true;
			return Ok(raw.len());
		}
		if let Some(differ) = self.differ.as_mut() {
			let mut has_more = true;
			while has_more && raw.is_empty() {
				has_more = differ.next_op(raw)?;
			}
			if !has_more {
				self.transmitted = true;
			}
			return Ok(raw.len());
		}
		let Some(file) = self.file.as_mut() else {
			self.transmitted = true;
			return Ok(0);
		};
		raw.resize(1 << 20, 0);
		let mut filled = 0;
		while filled < raw.len() {
			match file.read(&mut raw[filled..]) {
				Ok(0) => break,
				Ok(n) => filled += n,
				Err(err) if err.kind() == io::ErrorKind::Interrupted => (),
				Err(err) => return Err(err),
			}
		}
		if filled == 0 || file.stream_position()? >= self.size {
			self.transmitted = true;
		}
		Ok(filled)
	}
}

/// One incoming file whose signature still has to be sent.
struct PendingSignature {
	/// The remote's id for the file.
	file_id: String,
	/// The path to sign.
	path:    PathBuf,
	/// The size the block size is chosen from.
	size:    u64,
}

/// A session in which the remote sends files to this machine.
#[expect(clippy::struct_excessive_bools, reason = "each flag is an independent session option")]
struct ActiveReceive {
	/// Whether the embedder has allowed the transfer.
	accepted:           bool,
	/// Whether an [`TransferAction::Ask`] has been emitted for it.
	asked:              bool,
	/// Whether acknowledgements are sent; `quiet=1` and `quiet=2` turn them off.
	ack:                bool,
	/// Whether error statuses are sent; `quiet=2` turns them off.
	errors:             bool,
	/// The files being written, by the remote's file id.
	files:              HashMap<String, DestFile>,
	/// When the last command arrived.
	last_activity:      Instant,
	/// Signatures still to be sent, in the order they were requested.
	pending_signatures: VecDeque<PendingSignature>,
	/// The signature being sent right now.
	signature:          Option<(String, rsync::Signature)>,
	/// Scratch space for one signature chunk.
	scratch:            Vec<u8>,
}

impl ActiveReceive {
	/// Starts a session described by a `send` command.
	fn new(ftc: &Ftc) -> Self {
		Self {
			accepted:           false,
			asked:              false,
			ack:                ftc.quiet < 1,
			errors:             ftc.quiet < 2,
			files:              HashMap::new(),
			last_activity:      Instant::now(),
			pending_signatures: VecDeque::new(),
			signature:          None,
			scratch:            Vec::new(),
		}
	}
}

/// A generated chunk of outgoing data waiting to be sent in pieces.
struct PendingChunk {
	/// The remote's id for the file this belongs to.
	file_id: String,
	/// The chunk's bytes.
	data:    Vec<u8>,
	/// How many bytes of `data` were sent.
	sent:    usize,
	/// Whether an `end_data` command closes this chunk.
	end:     bool,
}

/// A session in which the remote reads files from this machine.
#[expect(clippy::struct_excessive_bools, reason = "each flag is an independent session option")]
struct ActiveSend {
	/// Number of file specs the remote announced.
	expected:      usize,
	/// Whether the embedder has allowed the transfer.
	accepted:      bool,
	/// Whether an [`TransferAction::Ask`] has been emitted for it.
	asked:         bool,
	/// Whether acknowledgements are sent.
	ack:           bool,
	/// Whether error statuses are sent.
	errors:        bool,
	/// When the last command arrived.
	last_activity: Instant,
	/// The paths the remote asked for, in the order it sent them.
	file_specs:    Vec<(String, String)>,
	/// Files queued for transmission.
	queued:        Vec<SourceFile>,
	/// The file currently being transmitted.
	active:        Option<SourceFile>,
	/// Chunk of a file still to be split into commands.
	pending:       Option<PendingChunk>,
	/// Whether the file listing has been sent.
	metadata_sent: bool,
	/// Names of the entries the listing sent, exactly as sent; the only names
	/// `file` commands may read once the listing is out.
	listed:        HashSet<Box<str>>,
}

impl ActiveSend {
	/// Starts a session described by a `receive` command.
	fn new(ftc: &Ftc) -> Self {
		Self {
			expected:      usize::try_from(ftc.size.max(0)).unwrap_or(0),
			accepted:      false,
			asked:         false,
			ack:           ftc.quiet < 1,
			errors:        ftc.quiet < 2,
			last_activity: Instant::now(),
			file_specs:    Vec::new(),
			queued:        Vec::new(),
			active:        None,
			pending:       None,
			metadata_sent: false,
			listed:        HashSet::new(),
		}
	}

	/// Whether the remote has announced all the paths it wants.
	const fn spec_complete(&self) -> bool {
		self.expected <= self.file_specs.len()
	}

	/// The queued file with the given id.
	fn queued_mut(&mut self, file_id: &str) -> Option<&mut SourceFile> {
		self.queued.iter_mut().find(|file| file.file_id == file_id)
	}

	/// The index of the file that should be transmitted next, if any is ready.
	fn next_ready(&self) -> Option<usize> {
		self.queued.iter().position(SourceFile::ready)
	}

	/// Adds a file the remote asked for once the listing has been sent.
	///
	/// Only names the listing sent are served, compared byte for byte, so the
	/// approval covers exactly what the user saw expanded; any other name is
	/// refused before the file system is consulted, which keeps refusals from
	/// revealing whether the path exists.
	fn add_file(&mut self, ftc: &Ftc) -> Result<(), TransferError> {
		if self.queued.len() > MAX_QUEUED_FILES {
			return Err(TransferError::new(
				"EINVAL",
				&stencil_i18n::tr!("transfer_mod.too_many_queued_files"),
			));
		}
		if !self.listed.contains(ftc.name.as_str()) {
			return Err(TransferError::new(
				"EPERM",
				&stencil_i18n::tr!("transfer_mod.file_was_not_in_the_approved_listing"),
			));
		}
		let file = SourceFile::new(ftc).map_err(|err| {
			TransferError::from_io(&err, &stencil_i18n::tr!("transfer_mod.failed_to_add_send_file"))
				.for_file(&ftc.file_id)
		})?;
		self.queued.retain(|queued| queued.file_id != ftc.file_id);
		self.queued.push(file);
		Ok(())
	}
}

/// The state machine that owns every active transfer session.
pub(crate) struct Transfers {
	receives:        HashMap<String, ActiveReceive>,
	sends:           HashMap<String, ActiveSend>,
	bypass_password: Option<String>,
	home:            PathBuf,
}

impl Default for Transfers {
	fn default() -> Self {
		Self::new()
	}
}

impl Transfers {
	/// Creates a state machine with no sessions.
	///
	/// Relative paths sent by the remote are anchored at `$HOME`, read once
	/// here; use [`Transfers::set_home_dir`] to point transfers elsewhere.
	pub(crate) fn new() -> Self {
		let home = stencil_os::user::home().unwrap_or_else(|| PathBuf::from("/"));
		Self { receives: HashMap::new(), sends: HashMap::new(), bypass_password: None, home }
	}

	/// Sets the password that lets a remote skip the permission prompt.
	///
	/// This is kitty's `file_transfer_confirmation_bypass` option: when it is
	/// set, a remote may prove it knows the password with the `pw` field and
	/// no [`TransferAction::Ask`] is emitted.
	pub(crate) fn set_bypass_password(&mut self, password: Option<String>) {
		self.bypass_password = password;
	}

	/// Sets the directory relative paths are resolved against.
	pub(crate) fn set_home_dir(&mut self, home: PathBuf) {
		self.home = home;
	}

	/// Handles one OSC 5113 payload, the bytes after `5113;`.
	pub(crate) fn handle(&mut self, payload: &[u8]) -> Vec<TransferAction> {
		let _span = tracing::trace_span!("kitty_transfer", bytes = payload.len()).entered();
		let mut out = Out::default();
		self.prune_expired(&mut out);
		if let Some(cmd) = Ftc::parse(payload)
			&& !cmd.id.is_empty()
		{
			self.dispatch(&cmd, &mut out);
		} else {
			tracing::debug!(
				kind = "kitty_transfer",
				bytes = payload.len(),
				"malformed protocol input"
			);
		}
		self.drain(&mut out);
		out.actions
	}

	/// Answers a permission request, see [`TransferAction::Ask`].
	pub(crate) fn permit(&mut self, id: &str, allowed: bool) -> Vec<TransferAction> {
		tracing::debug!(
			kind = "kitty_transfer",
			allowed,
			reason = "user permission",
			"transfer permission resolved"
		);
		let mut out = Out::default();
		if self.receives.contains_key(id) {
			self.confirm_receive(id, allowed, &mut out);
		}
		if self.sends.contains_key(id) {
			self.confirm_send(id, allowed, &mut out);
		}
		self.drain(&mut out);
		out.actions
	}

	/// Produces the next batch of bulk replies.
	///
	/// Call this until it returns an empty vector after writing the previous
	/// batch, so that large files and signatures are streamed out in bounded
	/// pieces.
	pub(crate) fn poll(&mut self) -> Vec<TransferAction> {
		let _span = tracing::trace_span!("kitty_transfer_poll").entered();
		let mut out = Out::default();
		self.drain(&mut out);
		out.actions
	}

	/// Routes a parsed command to the sessions that should see it.
	fn dispatch(&mut self, cmd: &Ftc, out: &mut Out) {
		if cmd.action == Act::Cancel
			&& (self.receives.contains_key(&cmd.id) || self.sends.contains_key(&cmd.id))
		{
			if self.receives.contains_key(&cmd.id) {
				self.handle_receive(cmd, out);
			}
			if self.sends.contains_key(&cmd.id) {
				self.handle_send(cmd, out);
			}
			return;
		}
		if self.receives.contains_key(&cmd.id) || cmd.action == Act::Send {
			self.handle_receive(cmd, out);
		}
		if self.sends.contains_key(&cmd.id) || cmd.action == Act::Receive {
			self.handle_send(cmd, out);
		}
	}

	/// Drops sessions that have been idle for too long.
	fn prune_expired(&mut self, out: &mut Out) {
		let now = Instant::now();
		let expired: Vec<String> = self
			.receives
			.iter()
			.filter(|(_, session)| now.duration_since(session.last_activity) > EXPIRE_TIME)
			.map(|(id, _)| id.clone())
			.collect();
		for id in expired {
			self.drop_receive(&id, false, out);
		}
		let expired: Vec<String> = self
			.sends
			.iter()
			.filter(|(_, session)| now.duration_since(session.last_activity) > EXPIRE_TIME)
			.map(|(id, _)| id.clone())
			.collect();
		for id in expired {
			self.drop_send(&id, false, out);
		}
	}

	/// Ends an incoming session, reporting it to the embedder.
	fn drop_receive(&mut self, id: &str, ok: bool, out: &mut Out) {
		if self.receives.remove(id).is_some() {
			tracing::debug!(kind = "receive", status = ok, "file transfer ended");
			out.done(id, ok);
		}
	}

	/// Ends an outgoing session, reporting it to the embedder.
	fn drop_send(&mut self, id: &str, ok: bool, out: &mut Out) {
		if self.sends.remove(id).is_some() {
			tracing::debug!(kind = "send", status = ok, "file transfer ended");
			out.done(id, ok);
		}
	}

	/// Handles a command for, or starting, an incoming session.
	fn handle_receive(&mut self, cmd: &Ftc, out: &mut Out) {
		if !self.receives.contains_key(&cmd.id) {
			if cmd.action != Act::Send || self.receives.len() >= MAX_ACTIVE_SESSIONS {
				return;
			}
			self
				.receives
				.insert(cmd.id.clone(), ActiveReceive::new(cmd));
			self.start_receive(cmd, out);
			return;
		}
		if cmd.action == Act::Send {
			// A second `send` for a live id aborts the session.
			self.drop_receive(&cmd.id, false, out);
			return;
		}
		if !self
			.receives
			.get(&cmd.id)
			.is_some_and(|session| session.accepted)
		{
			self.drop_receive(&cmd.id, false, out);
			return;
		}
		if let Some(session) = self.receives.get_mut(&cmd.id) {
			session.last_activity = Instant::now();
		}
		match cmd.action {
			Act::Cancel => {
				let ack = self
					.receives
					.get(&cmd.id)
					.is_some_and(|session| session.ack);
				if ack {
					out.reply(&Ftc::status(&cmd.id, "", "CANCELED", "", -1, TransmissionType::Simple));
				}
				self.drop_receive(&cmd.id, false, out);
			},
			Act::File => self.start_dest_file(cmd, out),
			Act::Data | Act::EndData => self.receive_data(cmd, out),
			Act::Finish => self.finish_receive(&cmd.id, out),
			_ => (),
		}
	}

	/// Asks the embedder about a new incoming session, or applies a bypass.
	fn start_receive(&mut self, cmd: &Ftc, out: &mut Out) {
		if let Some(allowed) = self.bypass_allows(&cmd.id, &cmd.bypass) {
			self.confirm_receive(&cmd.id, allowed, out);
			return;
		}
		if let Some(session) = self.receives.get_mut(&cmd.id) {
			session.asked = true;
		}
		out.ask(TransferRequest {
			id:             cmd.id.clone(),
			direction:      TransferDirection::Incoming,
			expected_paths: 0,
			paths:          Vec::new(),
		});
	}

	/// Applies the embedder's answer for an incoming session.
	fn confirm_receive(&mut self, id: &str, allowed: bool, out: &mut Out) {
		let Some(session) = self.receives.get_mut(id) else {
			return;
		};
		if session.accepted {
			return;
		}
		let (ack, errors) = (session.ack, session.errors);
		session.asked = false;
		if !allowed {
			if errors {
				out.reply(&Ftc::status(
					id,
					"",
					"EPERM:User refused the transfer",
					"",
					-1,
					TransmissionType::Simple,
				));
			}
			self.drop_receive(id, false, out);
			return;
		}
		session.accepted = true;
		if ack {
			out.reply(&Ftc::status(id, "", "OK", "", -1, TransmissionType::Simple));
		}
	}

	/// Handles a `file` command: start writing one file of the session.
	fn start_dest_file(&mut self, cmd: &Ftc, out: &mut Out) {
		let Some(session) = self.receives.get_mut(&cmd.id) else {
			return;
		};
		let (ack, errors) = (session.ack, session.errors);
		if session.files.contains_key(&cmd.file_id) {
			if errors {
				let error = TransferError::new(
					"EINVAL",
					&stencil_i18n::tr!("transfer_mod.file_already_exists", file_id = &cmd.file_id),
				)
				.for_file(&cmd.file_id);
				out.reply(&error.reply(&cmd.id));
			}
			return;
		}
		let name = resolve_path(&cmd.name, &self.home).map_err(|error| error.for_file(&cmd.file_id));
		let name = match name {
			Ok(name) => name,
			Err(error) => {
				if errors {
					out.reply(&error.reply(&cmd.id));
				}
				return;
			},
		};
		let mut file = DestFile::new(cmd, name);
		if file.ftype == FileType::Directory {
			if let Err(err) = std::fs::create_dir_all(&file.name) {
				if errors {
					let error = TransferError::from_io(
						&err,
						&stencil_i18n::tr!("transfer_mod.failed_to_create_directory"),
					)
					.for_file(&cmd.file_id);
					out.reply(&error.reply(&cmd.id));
				}
			} else if ack {
				out.reply(&Ftc::status(
					&cmd.id,
					&cmd.file_id,
					"OK",
					&file.display_name(),
					-1,
					TransmissionType::Simple,
				));
			}
			session.files.insert(cmd.file_id.clone(), file);
			return;
		}
		let size = std::fs::symlink_metadata(&file.name).map_or(-1, |meta| meta.len() as i64);
		let patches =
			cmd.ttype == TransmissionType::Rsync && cmd.ftype == FileType::Regular && size > -1;
		if patches {
			file.ttype = TransmissionType::Rsync;
			file.block_size = rsync::block_size_for_file_size(size as u64);
			session.pending_signatures.push_back(PendingSignature {
				file_id: cmd.file_id.clone(),
				path:    file.name.clone(),
				size:    size as u64,
			});
		}
		if ack {
			out.reply(&Ftc::status(
				&cmd.id,
				&cmd.file_id,
				"STARTED",
				&file.display_name(),
				size,
				file.ttype,
			));
		}
		session.files.insert(cmd.file_id.clone(), file);
	}

	/// Handles the data of one file of an incoming session.
	fn receive_data(&mut self, cmd: &Ftc, out: &mut Out) {
		let is_last = cmd.action == Act::EndData;
		let Some(session) = self.receives.get_mut(&cmd.id) else {
			return;
		};
		let (ack, errors) = (session.ack, session.errors);
		let Some(mut file) = session.files.remove(&cmd.file_id) else {
			if errors {
				let error = TransferError::new(
					"EINVAL",
					&stencil_i18n::tr!("transfer_mod.cannot_write_to_a_file_without_first_starting_it"),
				)
				.for_file(&cmd.file_id);
				out.reply(&error.reply(&cmd.id));
			}
			return;
		};
		let before = file.bytes_written;
		if !file.failed {
			match file.write_data(&session.files, &cmd.data, is_last) {
				Ok(()) => {
					if ack {
						if file.closed {
							out.reply(&Ftc::status(
								&cmd.id,
								&file.file_id,
								"OK",
								&file.display_name(),
								file.bytes_written as i64,
								TransmissionType::Simple,
							));
						} else if file.bytes_written > before {
							out.reply(&Ftc::status(
								&cmd.id,
								&file.file_id,
								"PROGRESS",
								"",
								file.bytes_written as i64,
								TransmissionType::Simple,
							));
						}
					}
				},
				Err(err) => {
					file.failed = true;
					if errors {
						let error = TransferError::from_io(
							&err,
							&stencil_i18n::tr!("transfer_mod.failed_to_write_to_file"),
						)
						.for_file(&cmd.file_id);
						out.reply(&error.reply(&cmd.id));
					}
				},
			}
		}
		session.files.insert(cmd.file_id.clone(), file);
	}

	/// Handles `finish`: applies directory metadata and ends the session.
	fn finish_receive(&mut self, id: &str, out: &mut Out) {
		let Some(session) = self.receives.get_mut(id) else {
			return;
		};
		let mut directories: Vec<DestFile> = session
			.files
			.drain()
			.map(|(_, file)| file)
			.filter(|file| file.ftype == FileType::Directory)
			.collect();
		directories.sort_by_key(|file| std::cmp::Reverse(file.name.as_os_str().len()));
		for directory in &directories {
			// Failing to set directory metadata is ignored, as kitty does.
			let _ = directory.apply_metadata(false);
		}
		self.drop_receive(id, true, out);
	}

	/// Handles a command for, or starting, an outgoing session.
	fn handle_send(&mut self, cmd: &Ftc, out: &mut Out) {
		if !self.sends.contains_key(&cmd.id) {
			if cmd.action != Act::Receive || self.sends.len() >= MAX_ACTIVE_SESSIONS {
				return;
			}
			self.sends.insert(cmd.id.clone(), ActiveSend::new(cmd));
			self.start_send(cmd, out);
			return;
		}
		if cmd.action == Act::Receive {
			self.drop_send(&cmd.id, false, out);
			return;
		}
		match cmd.action {
			Act::File => {
				self.handle_send_file(cmd, out);
				return;
			},
			Act::Data | Act::EndData => {
				self.add_signature(cmd, out);
				self.drain_send(&cmd.id, out);
			},
			Act::Status | Act::Finish => {
				self.drop_send(&cmd.id, true, out);
				return;
			},
			_ => (),
		}
		if !self
			.sends
			.get(&cmd.id)
			.is_some_and(|session| session.accepted)
		{
			self.drop_send(&cmd.id, false, out);
			return;
		}
		if let Some(session) = self.sends.get_mut(&cmd.id) {
			session.last_activity = Instant::now();
		}
		if cmd.action == Act::Cancel {
			let ack = self.sends.get(&cmd.id).is_some_and(|session| session.ack);
			if ack {
				out.reply(&Ftc::status(&cmd.id, "", "CANCELED", "", -1, TransmissionType::Simple));
			}
			self.drop_send(&cmd.id, false, out);
		}
	}

	/// Handles a `file` command of an outgoing session.
	fn handle_send_file(&mut self, cmd: &Ftc, out: &mut Out) {
		let Some(session) = self.sends.get_mut(&cmd.id) else {
			return;
		};
		if session.metadata_sent {
			let result = session.add_file(cmd);
			if let Err(error) = result {
				if session.errors {
					out.reply(&error.for_file(&cmd.file_id).reply(&cmd.id));
				}
				self.drop_send(&cmd.id, false, out);
			}
			return;
		}
		if session.file_specs.len() > MAX_FILE_SPECS || session.spec_complete() {
			if session.errors {
				out.reply(
					&TransferError::new(
						"EINVAL",
						&stencil_i18n::tr!("transfer_mod.too_many_file_specs"),
					)
					.reply(&cmd.id),
				);
			}
			self.drop_send(&cmd.id, false, out);
			return;
		}
		session
			.file_specs
			.push((cmd.file_id.clone(), cmd.name.clone()));
		let (accepted, complete) = (session.accepted, session.spec_complete());
		if accepted && complete {
			self.send_metadata(&cmd.id, out);
		} else if !accepted && complete && !session.asked {
			self.ask_outgoing(cmd, out);
		}
	}

	/// Asks the embedder about an outgoing session whose path list has arrived.
	fn ask_outgoing(&mut self, cmd: &Ftc, out: &mut Out) {
		let Some(session) = self.sends.get_mut(&cmd.id) else {
			return;
		};
		let expected = session.expected;
		let paths: Vec<TransferPath> = session
			.file_specs
			.iter()
			.map(|(file_id, name)| {
				let resolved = resolve_path(name, &self.home)
					.map_or_else(|_| name.clone(), |path| path_to_string(&path));
				TransferPath { file_id: file_id.clone(), requested: name.clone(), resolved }
			})
			.collect();
		session.asked = true;
		out.ask(TransferRequest {
			id: cmd.id.clone(),
			direction: TransferDirection::Outgoing,
			expected_paths: expected,
			paths,
		});
	}

	/// Asks the embedder about a new outgoing session, or applies a bypass.
	fn start_send(&mut self, cmd: &Ftc, out: &mut Out) {
		if let Some(allowed) = self.bypass_allows(&cmd.id, &cmd.bypass) {
			self.confirm_send(&cmd.id, allowed, out);
			return;
		}
		// The remote lists the paths it wants before it waits for an answer,
		// so the request is raised once that list is complete; a session that
		// expects no paths is asked about right away.
		if self
			.sends
			.get(&cmd.id)
			.is_some_and(ActiveSend::spec_complete)
		{
			self.ask_outgoing(cmd, out);
		}
	}

	/// Applies the embedder's answer for an outgoing session.
	fn confirm_send(&mut self, id: &str, allowed: bool, out: &mut Out) {
		let Some(session) = self.sends.get_mut(id) else {
			return;
		};
		if session.accepted {
			return;
		}
		let (ack, errors) = (session.ack, session.errors);
		session.asked = false;
		if !allowed {
			if errors {
				out.reply(&Ftc::status(
					id,
					"",
					"EPERM:User refused the transfer",
					"",
					-1,
					TransmissionType::Simple,
				));
			}
			self.drop_send(id, false, out);
			return;
		}
		session.accepted = true;
		if ack {
			out.reply(&Ftc::status(id, "", "OK", "", -1, TransmissionType::Simple));
		}
		if session.spec_complete() {
			self.send_metadata(id, out);
		}
	}

	/// Adds signature bytes the remote sent for one of our files.
	fn add_signature(&mut self, cmd: &Ftc, out: &mut Out) {
		let is_last = cmd.action == Act::EndData;
		let Some(session) = self.sends.get_mut(&cmd.id) else {
			return;
		};
		let errors = session.errors;
		let result = session.queued_mut(&cmd.file_id).map_or_else(
			|| {
				Err(TransferError::new(
					"EINVAL",
					&stencil_i18n::tr!("transfer_mod.unknown_signature_file", file_id = &cmd.file_id),
				))
			},
			|file| file.add_signature(&cmd.file_id, &cmd.data, is_last),
		);
		if let Err(error) = result {
			if errors {
				out.reply(&error.reply(&cmd.id));
			}
			self.drop_send(&cmd.id, false, out);
		}
	}

	/// Sends the file listing for an outgoing session.
	fn send_metadata(&mut self, id: &str, out: &mut Out) {
		let Some(session) = self.sends.get_mut(id) else {
			return;
		};
		if session.metadata_sent {
			return;
		}
		let errors = session.errors;
		let mut sent = false;
		for item in list_files(&session.file_specs, &self.home) {
			sent = true;
			match item {
				Err(error) => {
					if errors {
						out.reply(&error.reply(id));
					}
				},
				Ok(mut ftc) => {
					id.clone_into(&mut ftc.id);
					out.reply(&ftc);
					session.listed.insert(ftc.name.into_boxed_str());
				},
			}
		}
		if sent {
			session.metadata_sent = true;
			out.reply(&Ftc::status(
				id,
				"",
				"OK",
				&path_to_string(&self.home),
				-1,
				TransmissionType::Simple,
			));
		} else {
			if errors {
				out.reply(&Ftc::status(
					id,
					"",
					"ENOENT:No files found",
					"",
					-1,
					TransmissionType::Simple,
				));
			}
			self.drop_send(id, false, out);
		}
	}

	/// Produces the next batch of replies for every session.
	fn drain(&mut self, out: &mut Out) {
		let receives: Vec<String> = self.receives.keys().cloned().collect();
		for id in receives {
			while out.has_room() && self.drain_signature(&id, out) {}
		}
		let sends: Vec<String> = self.sends.keys().cloned().collect();
		for id in sends {
			self.drain_send(&id, out);
		}
	}

	/// Sends file data for one outgoing session, within the batch budget.
	fn drain_send(&mut self, id: &str, out: &mut Out) {
		while out.has_room() {
			let Some(session) = self.sends.get_mut(id) else {
				return;
			};
			if session.pending.is_none() {
				match take_chunk(session) {
					Ok(true) => continue,
					Ok(false) => return,
					Err(err) => {
						let errors = session.errors;
						let file_id = session
							.active
							.as_ref()
							.map_or_default(|file| file.file_id.clone());
						if errors {
							let error = TransferError::from_io(
								&err,
								&stencil_i18n::tr!("transfer_mod.failed_to_read_data_from_file"),
							)
							.for_file(&file_id);
							out.reply(&error.reply(id));
						}
						self.drop_send(id, false, out);
						return;
					},
				}
			}
			let Some(pending) = session.pending.as_mut() else {
				return;
			};
			let file_id = pending.file_id.clone();
			let take = (pending.data.len() - pending.sent).min(MAX_CHUNK);
			let piece = pending.data[pending.sent..pending.sent + take].to_vec();
			pending.sent += take;
			let last = pending.sent == pending.data.len();
			let end = last && pending.end;
			let mut ftc = Ftc::new(if end { Act::EndData } else { Act::Data }, id);
			ftc.file_id = file_id;
			ftc.data = piece;
			out.bulk_reply(&ftc, take);
			if last {
				session.pending = None;
			}
		}
	}

	/// Sends one chunk of a pending signature, returning whether it did.
	fn drain_signature(&mut self, id: &str, out: &mut Out) -> bool {
		let Some(session) = self.receives.get_mut(id) else {
			return false;
		};
		if session.signature.is_none() {
			let Some(pending) = session.pending_signatures.pop_front() else {
				return false;
			};
			match File::open(&pending.path) {
				Ok(file) => {
					session.signature =
						Some((pending.file_id, rsync::Signature::new(file, pending.size)));
				},
				Err(err) => {
					if session.errors {
						let error = TransferError::from_io(
							&err,
							&stencil_i18n::tr!("transfer_mod.failed_to_open_file_to_read_signature"),
						)
						.for_file(&pending.file_id);
						out.reply(&error.reply(id));
					}
					return true;
				},
			}
		}
		let errors = session.errors;
		let mut scratch = std::mem::take(&mut session.scratch);
		let (file_id, more) = match session.signature.as_mut() {
			Some((file_id, signature)) => (file_id.clone(), signature.next_chunk(&mut scratch)),
			None => return false,
		};
		if let Err(err) = more {
			session.signature = None;
			session.scratch = scratch;
			if errors {
				let error = TransferError::from_io(
					&err,
					&stencil_i18n::tr!("transfer_mod.failed_to_read_signature"),
				)
				.for_file(&file_id);
				out.reply(&error.reply(id));
			}
			return true;
		}
		let more = more.unwrap_or(false);
		if more {
			let mut ftc = Ftc::new(Act::Data, id);
			ftc.file_id = file_id;
			ftc.data = std::mem::take(&mut scratch);
			out.bulk_reply(&ftc, ftc.data.len());
			session.scratch = scratch;
			return true;
		}
		session.signature = None;
		session.scratch = scratch;
		let mut ftc = Ftc::new(Act::EndData, id);
		ftc.file_id = file_id;
		out.reply(&ftc);
		true
	}

	/// Whether a remote supplied bypass value proves it knows the password.
	///
	/// `None` means no bypass was attempted, in which case the user is asked.
	fn bypass_allows(&self, id: &str, bypass: &str) -> Option<bool> {
		if bypass.is_empty() {
			return None;
		}
		let Some((scheme, digest)) = bypass.split_once(':') else {
			return Some(false);
		};
		if scheme != "sha256" {
			// kitty's `kitty-1` values can only be checked with the embedder's
			// private key, so they are treated as a failed bypass.
			return Some(false);
		}
		let Some(password) = self.bypass_password.as_ref() else {
			return Some(false);
		};
		let expected = sha256_hex(format!("{id};{password}").as_bytes());
		Some(expected.eq_ignore_ascii_case(digest))
	}
}

/// Generates one chunk of outgoing data for a session, if any is ready.
///
/// Returns whether a chunk was stored in the session's pending slot.
fn take_chunk(session: &mut ActiveSend) -> io::Result<bool> {
	if session.active.is_none() {
		let Some(index) = session.next_ready() else {
			return Ok(false);
		};
		session.active = Some(session.queued.remove(index));
	}
	let Some(mut file) = session.active.take() else {
		return Ok(false);
	};
	let mut payload = Vec::new();
	let is_last = match file.next_chunk(&mut payload) {
		Ok(is_last) => is_last,
		Err(err) => {
			session.active = Some(file);
			return Err(err);
		},
	};
	if payload.is_empty() && !is_last {
		session.active = Some(file);
		return Ok(false);
	}
	let file_id = file.file_id.clone();
	session.pending = Some(PendingChunk { file_id, data: payload, sent: 0, end: is_last });
	if !is_last {
		session.active = Some(file);
	}
	Ok(true)
}

/// The hex digest of the SHA-256 of `data`.
fn sha256_hex(data: &[u8]) -> String {
	use sha2::{Digest as _, Sha256};
	hex::encode(&Sha256::digest(data))
}

/// The file listing an outgoing session answers a `receive` with.
///
/// Every path the remote asked for is resolved and, for directories, walked
/// recursively; then symlinks that point at another listed file and hard links
/// are turned into links between the listed files.
fn list_files(specs: &[(String, String)], home: &Path) -> Vec<Result<Ftc, TransferError>> {
	let mut errors = Vec::new();
	let mut listing = Listing::default();
	for (file_id, spec) in specs {
		let path = match resolve_path(spec, home) {
			Ok(path) => path,
			Err(error) => {
				errors.push(Err(error.for_file(file_id)));
				continue;
			},
		};
		let meta = match std::fs::symlink_metadata(&path) {
			Ok(meta) => meta,
			Err(err) => {
				errors.push(Err(
					TransferError::from_io(&err, &stencil_i18n::tr!("transfer_mod.failed_to_read_spec"))
						.for_file(file_id),
				));
				continue;
			},
		};
		if !is_readable(&path) {
			errors.push(Err(
				TransferError::new(
					"EPERM",
					&stencil_i18n::tr!("transfer_mod.no_permission_to_read_spec"),
				)
				.for_file(file_id),
			));
			continue;
		}
		if let Err(error) = listing.add(file_id, &path, &meta, "") {
			errors.push(Err(error.for_file(file_id)));
		}
	}
	listing.resolve_links();
	let mut out: Vec<Result<Ftc, TransferError>> = errors;
	out.extend(listing.items.into_iter().map(Ok));
	out
}

/// The listed files, with the bookkeeping needed to spot links.
#[derive(Default)]
struct Listing {
	/// The commands to send, in the order they were found.
	items:          Vec<Ftc>,
	/// The index of the first entry of each group of files sharing an inode.
	first_of_group: Vec<usize>,
	/// The group index of every entry.
	group_of_entry: Vec<usize>,
	/// Index of a group by device and inode.
	groups:         HashMap<(u64, u64), usize>,
}

impl Listing {
	/// Adds one path and, for a directory, everything below it.
	///
	/// Errors are returned for the path itself; unreadable directory entries
	/// and entries whose names are not valid UTF-8 are skipped, since the
	/// protocol cannot carry them.
	fn add(
		&mut self,
		file_id: &str,
		path: &Path,
		meta: &Metadata,
		parent: &str,
	) -> Result<(), TransferError> {
		let Some(name) = path.to_str() else {
			return Err(TransferError::new(
				"EINVAL",
				&stencil_i18n::tr!("transfer_mod.path_is_not_valid_utf_8"),
			));
		};
		let file_type = meta.file_type();
		let ftype = if file_type.is_symlink() {
			FileType::Symlink
		} else if file_type.is_dir() {
			FileType::Directory
		} else if file_type.is_file() {
			FileType::Regular
		} else {
			return Err(TransferError::new(
				"EINVAL",
				&stencil_i18n::tr!("transfer_mod.not_a_valid_filetype"),
			));
		};
		let status = self.items.len().to_string();
		let ftc = Ftc {
			file_id: file_id.to_owned(),
			status: status.clone(),
			name: name.to_owned(),
			mtime: mtime_nanos(meta),
			permissions: i64::from(mode_bits(meta)),
			size: meta.len() as i64,
			ftype,
			parent: parent.to_owned(),
			..Ftc::new(Act::File, "")
		};
		self.enter(ftc, inode_key(meta));
		if ftype == FileType::Directory {
			self.add_directory(file_id, path, &status);
		}
		Ok(())
	}

	/// Lists an entry in the group of the file its key identifies. An entry
	/// without a key gets a group of its own: nothing shows that it is a link.
	fn enter(&mut self, ftc: Ftc, key: Option<(u64, u64)>) {
		let index = self.items.len();
		self.items.push(ftc);
		let next_group = self.first_of_group.len();
		let group = match key {
			Some(key) => *self.groups.entry(key).or_insert(next_group),
			None => next_group,
		};
		if group == next_group {
			self.first_of_group.push(index);
		}
		self.group_of_entry.push(group);
	}

	/// Recursively adds the entries of a directory, ignoring failures.
	fn add_directory(&mut self, file_id: &str, path: &Path, parent: &str) {
		let Ok(entries) = std::fs::read_dir(path) else {
			return;
		};
		let mut names: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
		names.sort();
		for child in names {
			let Ok(meta) = std::fs::symlink_metadata(&child) else {
				continue;
			};
			let _ = self.add(file_id, &child, &meta, parent);
		}
	}

	/// Fills in the symlink and hard link information of the listing.
	fn resolve_links(&mut self) {
		// Only groups with a known identity can have links. Scanning the
		// listing for each anonymous singleton would take quadratic time.
		for &group in self.groups.values() {
			let base = self.first_of_group[group];
			if self.items[base].ftype == FileType::Symlink {
				let name = self.items[base].name.clone();
				if let Some(target) = self.symlink_target_index(&name) {
					let status = self.items[target].status.clone();
					self.items[base].data = status.into_bytes();
				}
			}
			if self.items[base].ftype != FileType::Regular {
				continue;
			}
			let base_status = self.items[base].status.clone();
			let duplicates: Vec<usize> = (0..self.items.len())
				.filter(|index| {
					self.group_of_entry.get(*index) == Some(&group)
						&& *index != base
						&& self.items[*index].ftype == FileType::Regular
				})
				.collect();
			for index in duplicates {
				self.items[index].ftype = FileType::Link;
				self.items[index].data = base_status.clone().into_bytes();
			}
		}
	}

	/// The index of the listed entry a symlink resolves to, if it is listed.
	fn symlink_target_index(&self, name: &str) -> Option<usize> {
		let real = std::fs::canonicalize(name).ok()?;
		let meta = std::fs::symlink_metadata(&real).ok()?;
		let group = *self.groups.get(&inode_key(&meta)?)?;
		let index = self.first_of_group[group];
		(self.items[index].ftype != FileType::Symlink).then_some(index)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::transfer::testutil::TempDir;

	/// Base64 of a UTF-8 string, for building payloads by hand.
	fn b64(text: &str) -> String {
		STANDARD.encode(text)
	}

	/// Builds a command payload from `key=value` pairs.
	fn payload(fields: &[(&str, &str)]) -> Vec<u8> {
		fields
			.iter()
			.map(|(key, value)| format!("{key}={value}"))
			.collect::<Vec<_>>()
			.join(";")
			.into_bytes()
	}

	/// Decodes the replies of a batch back into commands.
	fn replies(actions: &[TransferAction]) -> Vec<Ftc> {
		actions
			.iter()
			.filter_map(|action| match action {
				TransferAction::Reply(bytes) => {
					let body = bytes
						.strip_prefix(b"\x1b]5113;")
						.expect("a reply starts with the OSC code");
					let body = body.strip_suffix(b"\x1b\\").expect("a reply ends with ST");
					Ftc::parse(body)
				},
				_ => None,
			})
			.collect()
	}

	/// The `(file_id, status, size)` of every status reply.
	fn statuses(actions: &[TransferAction]) -> Vec<(String, String, i64)> {
		replies(actions)
			.into_iter()
			.filter(|ftc| ftc.action == Act::Status)
			.map(|ftc| (ftc.file_id.clone(), ftc.status.clone(), ftc.size))
			.collect()
	}

	/// The status string of the only status reply of a batch.
	fn one_status(actions: &[TransferAction]) -> String {
		let all = statuses(actions);
		assert_eq!(all.len(), 1, "expected exactly one status, got {all:?}");
		all[0].1.clone()
	}

	/// Every permission request of a batch.
	fn asks(actions: &[TransferAction]) -> Vec<TransferRequest> {
		actions
			.iter()
			.filter_map(|action| match action {
				TransferAction::Ask(request) => Some(request.clone()),
				_ => None,
			})
			.collect()
	}

	/// Every completed session of a batch.
	fn dones(actions: &[TransferAction]) -> Vec<(String, bool)> {
		actions
			.iter()
			.filter_map(|action| match action {
				TransferAction::Done { id, ok } => Some((id.clone(), *ok)),
				_ => None,
			})
			.collect()
	}

	/// The `(action, file_id, payload)` of every data reply of a batch.
	fn chunks(actions: &[TransferAction]) -> Vec<(Act, String, Vec<u8>)> {
		replies(actions)
			.into_iter()
			.filter(|ftc| ftc.action == Act::Data || ftc.action == Act::EndData)
			.map(|ftc| (ftc.action, ftc.file_id, ftc.data))
			.collect()
	}

	/// The concatenated payload of every data reply of a batch.
	fn payloads(actions: &[TransferAction]) -> Vec<u8> {
		chunks(actions)
			.into_iter()
			.flat_map(|(_, _, data)| data)
			.collect()
	}

	/// Drains pending bulk replies into a batch.
	fn drain(t: &mut Transfers, mut actions: Vec<TransferAction>) -> Vec<TransferAction> {
		loop {
			let more = t.poll();
			if more.is_empty() {
				break;
			}
			actions.extend(more);
		}
		actions
	}

	/// Sends one command and drains the replies it causes.
	fn step(t: &mut Transfers, fields: &[(&str, &str)]) -> Vec<TransferAction> {
		let actions = t.handle(&payload(fields));
		drain(t, actions)
	}

	/// Answers a permission request and drains the replies it causes.
	fn answer(t: &mut Transfers, id: &str, allowed: bool) -> Vec<TransferAction> {
		let actions = t.permit(id, allowed);
		drain(t, actions)
	}

	/// A state machine rooted at a temporary directory.
	fn machine(dir: &TempDir) -> Transfers {
		let mut transfers = Transfers::new();
		transfers.set_home_dir(dir.path().to_path_buf());
		transfers
	}

	/// Sends the data of one file of an incoming session in 4096 byte chunks.
	fn send_file_data(
		t: &mut Transfers,
		id: &str,
		file_id: &str,
		data: &[u8],
	) -> Vec<TransferAction> {
		let mut actions = Vec::new();
		let pieces: Vec<&[u8]> = data.chunks(MAX_CHUNK).collect();
		if pieces.is_empty() {
			return step(t, &[("ac", "end_data"), ("id", id), ("fid", file_id)]);
		}
		for (i, piece) in pieces.iter().enumerate() {
			let action = if i + 1 == pieces.len() {
				"end_data"
			} else {
				"data"
			};
			let encoded = STANDARD.encode(piece);
			actions.extend(step(t, &[("ac", action), ("id", id), ("fid", file_id), ("d", &encoded)]));
		}
		actions
	}

	/// The listing entry for one path.
	fn listed(actions: &[TransferAction], name: &Path) -> Ftc {
		let name = path_to_string(name);
		replies(actions)
			.into_iter()
			.find(|ftc| ftc.action == Act::File && ftc.name == name)
			.unwrap_or_else(|| panic!("no listing entry for {name}"))
	}

	/// Opens an outgoing session for `specs` and approves it.
	fn approved_send(t: &mut Transfers, id: &str, specs: &[&Path]) {
		let count = specs.len().to_string();
		step(t, &[("ac", "receive"), ("id", id), ("sz", &count)]);
		for (index, spec) in specs.iter().enumerate() {
			step(t, &[
				("ac", "file"),
				("id", id),
				("fid", &format!("c{index}")),
				("n", &b64(&path_to_string(spec))),
			]);
		}
		answer(t, id, true);
	}

	/// Asks an outgoing session for the contents of `name`.
	fn request(t: &mut Transfers, id: &str, file_id: &str, name: &str) -> Vec<TransferAction> {
		step(t, &[("ac", "file"), ("id", id), ("fid", file_id), ("n", &b64(name))])
	}

	#[test]
	fn wire_format_round_trips() {
		let mut ftc = Ftc::status("s1", "f1", "OK", "/tmp/x", 12, TransmissionType::Rsync);
		ftc.mtime = 123_456_789;
		ftc.permissions = 0o640;
		ftc.quiet = 2;
		ftc.parent = "p1".to_owned();
		ftc.bypass = "sha256:abc".to_owned();
		let bytes = ftc.serialize();
		let body = bytes.strip_prefix(b"\x1b]5113;").expect("prefix");
		let body = body.strip_suffix(b"\x1b\\").expect("suffix");
		let parsed = Ftc::parse(body).expect("a serialized command must parse back");
		assert_eq!(parsed.action, Act::Status);
		assert_eq!(parsed.id, "s1");
		assert_eq!(parsed.file_id, "f1");
		assert_eq!(parsed.status, "OK");
		assert_eq!(parsed.name, "/tmp/x");
		assert_eq!(parsed.size, 12);
		assert_eq!(parsed.ttype, TransmissionType::Rsync);
		assert_eq!(parsed.mtime, 123_456_789);
		assert_eq!(parsed.permissions, 0o640);
		assert_eq!(parsed.quiet, 2);
		assert_eq!(parsed.parent, "p1");
		assert_eq!(parsed.bypass, "sha256:abc");
	}

	#[test]
	fn wire_format_uses_the_documented_field_order() {
		let ftc = Ftc::status("s", "f", "OK", "/tmp/x", 12, TransmissionType::Rsync);
		let expected = format!(
			"\x1b]5113;ac=status;tt=rsync;id=s;fid=f;sz=12;n={};st={}\x1b\\",
			b64("/tmp/x"),
			b64("OK")
		);
		assert_eq!(String::from_utf8(ftc.serialize()).unwrap(), expected);
		let bare = Ftc::new(Act::Finish, "x");
		assert_eq!(
			bare.serialize(),
			b"\x1b]5113;ac=finish;id=x\x1b\\",
			"fields at their default are left out"
		);
	}

	#[test]
	fn parses_the_documented_example() {
		let ftc = Ftc::parse(b"ac=send;id=test;n=c29tZWZpbGU=;sz=3;d=AQID")
			.expect("the documented example parses");
		assert_eq!(ftc.action, Act::Send);
		assert_eq!(ftc.id, "test");
		assert_eq!(ftc.name, "somefile");
		assert_eq!(ftc.size, 3);
		assert_eq!(ftc.data, vec![1, 2, 3]);
	}

	#[test]
	fn parsing_ignores_unknown_and_malformed_items() {
		let ftc = Ftc::parse(b"ac=send;id=x;unknown=1;;tail").expect("unknown keys are ignored");
		assert_eq!(ftc.id, "x");
		assert_eq!(ftc.action, Act::Send);
		assert!(Ftc::parse(b"id=x").is_none(), "an action is required");
		assert!(Ftc::parse(b"ac=nonsense;id=x").is_none(), "an unknown action is refused");
		assert!(Ftc::parse(b"ac=send;zip=gzip").is_none(), "an unknown enum value is refused");
		assert!(Ftc::parse(b"ac=send;sz=abc").is_none(), "a malformed integer is refused");
		assert!(Ftc::parse(b"ac=send;n=!!!").is_none(), "malformed base64 is refused");
		assert!(Ftc::parse(b"ac=send;id=x;d=").is_some(), "an empty payload is fine");
		assert_eq!(Ftc::parse(b"ac=send;id=a b!c").unwrap().id, "abc", "ids are safe strings");
	}

	#[test]
	fn bypass_uses_the_documented_hash() {
		let dir = TempDir::new("bypass");
		let mut t = machine(&dir);
		t.set_bypass_password(Some("mypassword".to_owned()));
		// The example from the protocol document.
		let digest = "sha256:192bd215915eeaa8c2b2a4c0f8f851826497d12b30036d8b5b1b4fc4411caf2c";
		let actions = step(&mut t, &[("ac", "send"), ("id", "mysession"), ("pw", &b64(digest))]);
		assert!(asks(&actions).is_empty(), "a valid bypass must not ask the user");
		assert_eq!(one_status(&actions), "OK");
	}

	#[test]
	fn a_wrong_bypass_is_a_refusal() {
		let dir = TempDir::new("bypass-bad");
		let mut t = machine(&dir);
		t.set_bypass_password(Some("mypassword".to_owned()));
		let actions = step(&mut t, &[("ac", "send"), ("id", "mysession"), ("pw", &b64("sha256:00"))]);
		assert!(asks(&actions).is_empty(), "a wrong bypass is refused without asking");
		assert_eq!(one_status(&actions), "EPERM:User refused the transfer");
		assert_eq!(dones(&actions), vec![("mysession".to_owned(), false)]);
	}

	#[test]
	fn permission_is_asked_for_and_can_be_denied() {
		let dir = TempDir::new("permission");
		let mut t = machine(&dir);
		let actions = step(&mut t, &[("ac", "send"), ("id", "s1")]);
		let asked = asks(&actions);
		assert_eq!(asked, vec![TransferRequest {
			id:             "s1".to_owned(),
			direction:      TransferDirection::Incoming,
			expected_paths: 0,
			paths:          Vec::new(),
		}]);
		assert!(replies(&actions).is_empty(), "nothing is acknowledged before permission");
		let actions = answer(&mut t, "s1", false);
		assert_eq!(one_status(&actions), "EPERM:User refused the transfer");
		assert_eq!(dones(&actions), vec![("s1".to_owned(), false)]);
		// Commands for a dropped session are ignored.
		let dest = dir.join("never");
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		assert!(actions.is_empty(), "a refused session is gone");
		assert!(!dest.exists(), "a refused transfer must not create anything");
	}

	#[test]
	fn incoming_regular_file_is_written_chunk_by_chunk() {
		let dir = TempDir::new("incoming-file");
		let dest = dir.join("out.bin");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		assert_eq!(one_status(&answer(&mut t, "s1", true)), "OK");
		let mtime = 1_600_000_000_123_456_789_i64;
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
			("prm", "420"),
			("mod", &mtime.to_string()),
		]);
		assert_eq!(statuses(&actions), vec![("f1".to_owned(), "STARTED".to_owned(), -1)]);
		let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
		let actions = send_file_data(&mut t, "s1", "f1", &data);
		assert_eq!(std::fs::read(&dest).unwrap(), data);
		let statuses = statuses(&actions);
		assert!(statuses.len() > 1, "a large file must be acknowledged as it goes");
		assert_eq!(statuses.last().unwrap().1, "OK");
		assert_eq!(statuses.last().unwrap().2, data.len() as i64);
		assert_eq!(
			statuses
				.iter()
				.filter(|(_, status, _)| status == "PROGRESS")
				.count(),
			statuses.len() - 1
		);
		let meta = std::fs::metadata(&dest).unwrap();
		assert_eq!(mode_bits(&meta), 0o644, "the requested permissions must be applied");
		assert_eq!(mtime_nanos(&meta), mtime);
		let actions = step(&mut t, &[("ac", "finish"), ("id", "s1")]);
		assert_eq!(dones(&actions), vec![("s1".to_owned(), true)]);
	}

	#[test]
	fn incoming_regular_file_accepts_a_pre_epoch_mtime() {
		let dir = TempDir::new("incoming-pre-epoch");
		let dest = dir.join("old.bin");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		// 100ns aligned, the resolution Windows file systems store.
		let mtime = -2_000_000_000_i64;
		let expected = std::time::UNIX_EPOCH - Duration::from_nanos(mtime.unsigned_abs());
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
			("mod", &mtime.to_string()),
		]);
		assert_eq!(statuses(&actions), vec![("f1".to_owned(), "STARTED".to_owned(), -1)]);
		let data = b"pre-epoch";
		let actions = send_file_data(&mut t, "s1", "f1", data);
		assert_eq!(one_status(&actions), "OK");
		assert_eq!(std::fs::read(&dest).unwrap(), data);
		assert_eq!(std::fs::metadata(&dest).unwrap().modified().unwrap(), expected);
		let actions = step(&mut t, &[("ac", "finish"), ("id", "s1")]);
		assert_eq!(dones(&actions), vec![("s1".to_owned(), true)]);
	}

	#[test]
	fn incoming_regular_file_can_be_compressed() {
		let dir = TempDir::new("incoming-zlib");
		let dest = dir.join("compressed.bin");
		let data: Vec<u8> = (0..20_000u32).map(|i| (i % 97) as u8).collect();
		let mut compressor = zlib::Compressor::new();
		let mut compressed = Vec::new();
		compressor.compress(&data, &mut compressed);
		compressor.finish(&mut compressed);
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
			("zip", "zlib"),
		]);
		let actions = send_file_data(&mut t, "s1", "f1", &compressed);
		assert_eq!(std::fs::read(&dest).unwrap(), data);
		assert_eq!(
			statuses(&actions).last().unwrap().2,
			data.len() as i64,
			"the size reported is the decompressed one"
		);
	}

	#[test]
	fn incoming_creates_directories_links_and_applies_metadata() {
		let dir = TempDir::new("incoming-tree");
		let sub = dir.join("made/dir");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		// A directory.
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "d1"),
			("n", &b64(&path_to_string(&sub))),
			("ft", "directory"),
		]);
		assert_eq!(statuses(&actions), vec![("d1".to_owned(), "OK".to_owned(), -1)]);
		assert!(sub.is_dir(), "the directory must exist");
		// A regular file inside it, used as the target of the links.
		let file = sub.join("file");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&file))),
		]);
		let actions = send_file_data(&mut t, "s1", "f1", b"link payload");
		assert_eq!(one_status(&actions), "OK");
		// A hard link to that file.
		let hard = sub.join("hard");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "l1"),
			("n", &b64(&path_to_string(&hard))),
			("ft", "link"),
		]);
		let actions = send_file_data(&mut t, "s1", "l1", b"fid:f1");
		assert_eq!(std::fs::read(&hard).unwrap(), b"link payload");
		assert_eq!(
			link_count(&std::fs::symlink_metadata(&hard).unwrap()),
			2,
			"a hard link shares the inode"
		);
		assert_eq!(statuses(&actions).last().unwrap().2, b"fid:f1".len() as i64);
		// A symlink by absolute path.
		let sym = sub.join("sym");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "l2"),
			("n", &b64(&path_to_string(&sym))),
			("ft", "symlink"),
		]);
		send_file_data(&mut t, "s1", "l2", b"path:/etc/hosts");
		assert_eq!(std::fs::read_link(&sym).unwrap(), Path::new("/etc/hosts"));
		// A symlink to another transferred file becomes a relative link.
		let rel = sub.join("rel");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "l3"),
			("n", &b64(&path_to_string(&rel))),
			("ft", "symlink"),
		]);
		send_file_data(&mut t, "s1", "l3", b"fid:f1");
		assert_eq!(std::fs::read_link(&rel).unwrap(), Path::new("file"));
		// An unknown link target is an error.
		let bad = sub.join("bad");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "l4"),
			("n", &b64(&path_to_string(&bad))),
			("ft", "symlink"),
		]);
		let actions = send_file_data(&mut t, "s1", "l4", b"nonsense");
		assert!(
			one_status(&actions).starts_with("EINVAL:Unknown link target type"),
			"got {}",
			one_status(&actions)
		);
		// Data for a directory entry is refused.
		let actions = step(&mut t, &[("ac", "data"), ("id", "s1"), ("fid", "d1"), ("d", "")]);
		assert_eq!(one_status(&actions), "EISDIR:Cannot write data to a directory entry");
		// An empty file is still created.
		let empty = sub.join("empty");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f2"),
			("n", &b64(&path_to_string(&empty))),
		]);
		let actions = step(&mut t, &[("ac", "end_data"), ("id", "s1"), ("fid", "f2")]);
		assert_eq!(one_status(&actions), "OK");
		assert_eq!(std::fs::read(&empty).unwrap(), b"");
		let actions = step(&mut t, &[("ac", "finish"), ("id", "s1")]);
		assert_eq!(dones(&actions), vec![("s1".to_owned(), true)]);
	}

	#[test]
	fn incoming_replaces_an_existing_symlink_instead_of_writing_through_it() {
		let dir = TempDir::new("incoming-symlink-dest");
		let outside = dir.join("outside");
		std::fs::write(&outside, b"untouched").unwrap();
		let dest = dir.join("dest");
		stencil_os::fs::symlink(&outside, &dest, LinkTo::File).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		send_file_data(&mut t, "s1", "f1", b"new content");
		assert_eq!(std::fs::read(&dest).unwrap(), b"new content");
		assert!(
			!std::fs::symlink_metadata(&dest)
				.unwrap()
				.file_type()
				.is_symlink(),
			"the symlink must be replaced"
		);
		assert_eq!(
			std::fs::read(&outside).unwrap(),
			b"untouched",
			"the symlink target must not be written"
		);
	}

	#[test]
	fn incoming_rsync_session_patches_an_existing_file() {
		let dir = TempDir::new("incoming-rsync");
		let target = dir.join("target.bin");
		let old: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
		std::fs::write(&target, &old).unwrap();
		let mut want = old.clone();
		for i in 0..10u8 {
			want[usize::from(i) * 500] = b'x' + i;
		}
		let src = dir.join("src.bin");
		std::fs::write(&src, &want).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&target))),
			("tt", "rsync"),
		]);
		let reply = replies(&actions)
			.into_iter()
			.find(|ftc| ftc.action == Act::Status)
			.expect("a status reply");
		assert_eq!(reply.status, "STARTED");
		assert_eq!(reply.ttype, TransmissionType::Rsync, "the terminal must agree to patch");
		assert_eq!(reply.size, old.len() as i64);
		let signature = payloads(&actions);
		assert!(signature.len() > 12, "a signature must follow the STARTED reply");
		// Turn the signature into a delta, the way the remote would.
		let mut differ = rsync::Differ::new(File::open(&src).unwrap());
		differ.add_signature_data(&signature).unwrap();
		differ.finish_signature_data().unwrap();
		let mut delta = Vec::new();
		let mut chunk = Vec::new();
		while differ.next_op(&mut chunk).unwrap() {
			delta.extend_from_slice(&chunk);
		}
		assert!(
			delta.len() < want.len(),
			"a delta must be smaller than the file: {} vs {}",
			delta.len(),
			want.len()
		);
		let actions = send_file_data(&mut t, "s1", "f1", &delta);
		assert_eq!(statuses(&actions).last().unwrap().1, "OK");
		assert_eq!(
			std::fs::read(&target).unwrap(),
			want,
			"the file must be patched, not overwritten"
		);
		let actions = step(&mut t, &[("ac", "finish"), ("id", "s1")]);
		assert_eq!(dones(&actions), vec![("s1".to_owned(), true)]);
	}

	#[test]
	fn incoming_rsync_keeps_the_file_when_the_delta_is_bad() {
		let dir = TempDir::new("incoming-rsync-bad");
		let target = dir.join("target.bin");
		std::fs::write(&target, [b'a'; 4096]).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&target))),
			("tt", "rsync"),
		]);
		// A delta with a Data operation and no checksum, which the terminal
		// must reject.
		let actions = send_file_data(&mut t, "s1", "f1", &[1, 3, 0, 0, 0, b'x', b'y', b'z']);
		let status = one_status(&actions);
		assert!(status.contains("checksum was not received"), "got {status}");
		assert_eq!(
			std::fs::read(&target).unwrap(),
			vec![b'a'; 4096],
			"a failed patch must leave the file alone"
		);
	}

	#[test]
	fn outgoing_session_lists_and_sends_files() {
		let dir = TempDir::new("outgoing");
		let content: Vec<u8> = (0..10_000u32).map(|i| (i % 253) as u8).collect();
		let reg = dir.join("reg.bin");
		std::fs::write(&reg, &content).unwrap();
		let base = dir.join("base");
		std::fs::write(&base, b"base").unwrap();
		let hard = dir.join("hard");
		std::fs::hard_link(&base, &hard).unwrap();
		let link = dir.join("link");
		stencil_os::fs::symlink(&base, &link, LinkTo::File).unwrap();
		let dangling = dir.join("dangling");
		stencil_os::fs::symlink("/nowhere", &dangling, LinkTo::File).unwrap();

		let mut t = machine(&dir);
		let actions = step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "5")]);
		assert!(asks(&actions).is_empty(), "the request waits for the complete path list");
		for (file_id, path) in [("c1", &reg), ("c2", &base), ("c3", &hard), ("c4", &link)] {
			let actions = step(&mut t, &[
				("ac", "file"),
				("id", "r1"),
				("fid", file_id),
				("n", &b64(&path_to_string(path))),
			]);
			assert!(asks(&actions).is_empty(), "the list is not complete yet");
		}
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c5"),
			("n", &b64(&path_to_string(&dangling))),
		]);
		let asked = asks(&actions);
		assert_eq!(asked.len(), 1, "the whole list must be shown to the user");
		assert_eq!(asked[0].direction, TransferDirection::Outgoing);
		assert_eq!(asked[0].expected_paths, 5);
		assert_eq!(asked[0].paths.len(), 5);
		assert_eq!(asked[0].paths[0].file_id, "c1");
		assert_eq!(asked[0].paths[0].requested, path_to_string(&reg));
		assert_eq!(asked[0].paths[0].resolved, path_to_string(&reg));

		let actions = answer(&mut t, "r1", true);
		let statuses = statuses(&actions);
		assert_eq!(
			statuses[0],
			(String::new(), "OK".to_owned(), -1),
			"permission is acknowledged first"
		);
		let last = replies(&actions).pop().expect("a final reply");
		assert_eq!(last.action, Act::Status);
		assert_eq!(last.status, "OK");
		assert_eq!(last.name, path_to_string(dir.path()), "the listing ends with the home directory");

		let entry = listed(&actions, &reg);
		assert_eq!(entry.file_id, "c1");
		assert_eq!(entry.size, content.len() as i64);
		assert_eq!(entry.mtime, mtime_nanos(&std::fs::metadata(&reg).unwrap()));
		assert_eq!(entry.permissions, i64::from(mode_bits(&std::fs::metadata(&reg).unwrap())));
		assert_eq!(entry.ftype, FileType::Regular, "the type of a regular file is left implicit");
		let hard_entry = listed(&actions, &hard);
		let link_entry = listed(&actions, &link);
		assert_eq!(link_entry.ftype, FileType::Symlink);
		if cfg!(unix) {
			let target = listed(&actions, &base).status.into_bytes();
			assert_eq!(hard_entry.ftype, FileType::Link);
			assert_eq!(hard_entry.data, target, "a hard link points at its inode's first entry");
			assert_eq!(link_entry.data, target);
		} else {
			assert_eq!(hard_entry.ftype, FileType::Regular);
			assert!(hard_entry.data.is_empty());
			assert!(link_entry.data.is_empty());
		}
		let dangling_entry = listed(&actions, &dangling);
		assert!(
			dangling_entry.data.is_empty(),
			"a symlink to an unlisted target carries no target id"
		);

		// Reading the regular file back, chunk by chunk.
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		let pieces = chunks(&actions);
		assert!(pieces.len() > 1, "a 10 KB file needs several commands");
		for (action, file_id, data) in &pieces[..pieces.len() - 1] {
			assert_eq!(*action, Act::Data);
			assert_eq!(file_id, "c1");
			assert!(data.len() <= MAX_CHUNK, "data chunks are capped: {}", data.len());
		}
		let (action, _, last_piece) = pieces.last().unwrap();
		assert_eq!(*action, Act::EndData);
		assert_eq!(payloads(&actions), content);
		assert_ne!(*last_piece, Vec::<u8>::new(), "the final command carries the last bytes");

		// A symlink sends its target.
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c4"),
			("n", &b64(&path_to_string(&link))),
		]);
		assert_eq!(payloads(&actions), path_to_string(&base).into_bytes());
		let actions = step(&mut t, &[("ac", "finish"), ("id", "r1")]);
		assert_eq!(dones(&actions), vec![("r1".to_owned(), true)]);
	}

	#[test]
	fn outgoing_lists_distinct_files_and_sends_their_own_contents() {
		let dir = TempDir::new("outgoing-distinct");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "2")]);
		let files = [("c1", "one"), ("c2", "two")];
		for (id, name) in files {
			std::fs::write(dir.join(name), name).unwrap();
			request(&mut t, "r1", id, name);
		}
		let actions = answer(&mut t, "r1", true);
		for (id, name) in files {
			let entry = listed(&actions, &dir.join(name));
			assert_eq!(entry.ftype, FileType::Regular);
			assert!(entry.data.is_empty());
			assert_eq!(payloads(&request(&mut t, "r1", id, &entry.name)), name.as_bytes());
		}
	}

	#[test]
	fn files_without_an_identity_are_not_listed_as_links() {
		// Windows reports no device and inode: nothing shows that two such
		// files are one, so each keeps its own content.
		let entry = |status: &str| Ftc { status: status.to_owned(), ..Ftc::new(Act::File, "") };
		let mut listing = Listing::default();
		listing.enter(entry("0"), Some((1, 7)));
		listing.enter(entry("1"), None);
		listing.enter(entry("2"), None);
		listing.enter(entry("3"), Some((1, 7)));
		listing.resolve_links();

		let types: Vec<FileType> = listing.items.iter().map(|item| item.ftype).collect();
		assert_eq!(
			types,
			[FileType::Regular, FileType::Regular, FileType::Regular, FileType::Link],
			"only the second listing of a known file is a link"
		);
		assert_eq!(listing.items[3].data, b"0", "it points at the first listing of that file");
		assert!(listing.items[1].data.is_empty() && listing.items[2].data.is_empty());
	}

	#[test]
	fn outgoing_session_sends_a_requested_file_compressed() {
		let dir = TempDir::new("outgoing-zlib");
		let content: Vec<u8> = (0..50_000u32).map(|i| (i % 13) as u8).collect();
		let reg = dir.join("compressible");
		std::fs::write(&reg, &content).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		answer(&mut t, "r1", true);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
			("zip", "zlib"),
		]);
		let encoded = payloads(&actions);
		assert!(encoded.len() < content.len(), "the payload should have been compressed");
		let mut decompressor = zlib::Decompressor::new();
		let mut decoded = Vec::new();
		let mut rest = &encoded[..];
		while !rest.is_empty() {
			let take = rest.len().min(1000);
			let (head, tail) = rest.split_at(take);
			let last = tail.is_empty();
			decompressor
				.decompress(head, last, &mut |bytes| {
					decoded.extend_from_slice(bytes);
					Ok(())
				})
				.unwrap();
			rest = tail;
		}
		assert_eq!(decoded, content);
	}

	#[test]
	fn outgoing_session_can_be_refused() {
		let dir = TempDir::new("outgoing-refused");
		let reg = dir.join("reg");
		std::fs::write(&reg, b"secret").unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		assert_eq!(asks(&actions).len(), 1);
		let actions = answer(&mut t, "r1", false);
		assert_eq!(one_status(&actions), "EPERM:User refused the transfer");
		assert_eq!(dones(&actions), vec![("r1".to_owned(), false)]);
	}

	#[test]
	fn outgoing_reports_a_missing_path() {
		let dir = TempDir::new("outgoing-missing");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64("~/definitely/not/here")),
		]);
		let asked = asks(&actions);
		assert_eq!(asked.len(), 1);
		let actions = answer(&mut t, "r1", true);
		let statuses = statuses(&actions);
		let failure = statuses
			.iter()
			.find(|(file_id, ..)| file_id == "c1")
			.expect("the missing path is reported");
		assert!(failure.1.starts_with("ENOENT"), "got {failure:?}");
		assert_eq!(
			statuses.last().unwrap(),
			&(String::new(), "OK".to_owned(), -1),
			"the listing is still terminated"
		);
	}

	#[test]
	fn outgoing_reports_a_directory_request_as_an_error() {
		let dir = TempDir::new("outgoing-dir");
		let sub = dir.join("sub");
		std::fs::create_dir_all(&sub).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(dir.path()))),
		]);
		answer(&mut t, "r1", true);
		// A directory may not be read back.
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c9"),
			("n", &b64(&path_to_string(&sub))),
		]);
		assert_eq!(statuses(&actions), vec![(
			"c9".to_owned(),
			"EINVAL:Cannot send a directory".to_owned(),
			-1
		)]);
		assert_eq!(dones(&actions), vec![("r1".to_owned(), false)]);
	}

	#[test]
	fn outgoing_lists_a_directory_recursively() {
		let dir = TempDir::new("outgoing-tree");
		let sub = dir.join("sub");
		std::fs::create_dir_all(sub.join("inner")).unwrap();
		std::fs::write(sub.join("a"), b"a").unwrap();
		std::fs::write(sub.join("inner/b"), b"bb").unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&sub))),
		]);
		let actions = answer(&mut t, "r1", true);
		let listing: Vec<Ftc> = replies(&actions)
			.into_iter()
			.filter(|ftc| ftc.action == Act::File)
			.collect();
		assert_eq!(listing.len(), 4, "the directory, two files and the inner directory");
		let root = listing
			.iter()
			.find(|ftc| ftc.name == path_to_string(&sub))
			.unwrap();
		assert_eq!(root.ftype, FileType::Directory);
		assert!(root.parent.is_empty(), "the requested directory has no parent entry");
		let inner = listing
			.iter()
			.find(|ftc| ftc.name == path_to_string(&sub.join("inner")))
			.unwrap();
		assert_eq!(inner.parent, root.status, "children name the entry they hang from");
		let file = listing
			.iter()
			.find(|ftc| ftc.name == path_to_string(&sub.join("a")))
			.unwrap();
		assert_eq!(file.parent, root.status);
		assert_eq!(file.file_id, "c1", "every entry keeps the id the remote used");
		let nested = listing
			.iter()
			.find(|ftc| ftc.name == path_to_string(&sub.join("inner/b")))
			.unwrap();
		assert_eq!(nested.parent, inner.status);
	}

	#[test]
	fn outgoing_serves_only_listed_names() {
		let dir = TempDir::new("outgoing-listed");
		let notes = dir.join("notes.txt");
		std::fs::write(&notes, b"notes").unwrap();
		let secret = dir.join("id_ed25519");
		std::fs::write(&secret, b"private key").unwrap();
		let mut t = machine(&dir);

		approved_send(&mut t, "r1", &[notes.as_path()]);
		let actions = request(&mut t, "r1", "f1", &path_to_string(&notes));
		assert_eq!(payloads(&actions), b"notes".to_vec(), "a listed file is sent");
		let actions = request(&mut t, "r1", "f2", &path_to_string(&secret));
		assert!(payloads(&actions).is_empty(), "an unlisted file is not sent");
		let refused = statuses(&actions);
		assert_eq!(refused.len(), 1, "got {refused:?}");
		assert_eq!(refused[0].0, "f2", "the refusal names the requested file");
		assert!(refused[0].1.starts_with("EPERM:"), "got {refused:?}");
		assert_eq!(dones(&actions), vec![("r1".to_owned(), false)]);

		// A missing path is refused identically, so a refusal tells nothing
		// about what exists.
		approved_send(&mut t, "r2", &[notes.as_path()]);
		let actions = request(&mut t, "r2", "f2", &path_to_string(&dir.join("missing")));
		assert_eq!(statuses(&actions), refused);
	}

	#[test]
	fn outgoing_refuses_names_that_leave_the_listing() {
		let dir = TempDir::new("outgoing-escape");
		let shared = dir.join("shared");
		std::fs::create_dir_all(&shared).unwrap();
		std::fs::write(shared.join("a"), b"a").unwrap();
		let private = dir.join("private");
		std::fs::create_dir_all(&private).unwrap();
		std::fs::write(private.join("secret"), b"secret").unwrap();
		let link = shared.join("link");
		stencil_os::fs::symlink(&private, &link, LinkTo::Dir).unwrap();
		let shared_name = path_to_string(&shared);
		let mut t = machine(&dir);

		// Listed entries are served; the listed symlink sends where it points,
		// not what is behind it.
		approved_send(&mut t, "r0", &[shared.as_path()]);
		let actions = request(&mut t, "r0", "f1", &path_to_string(&shared.join("a")));
		assert_eq!(payloads(&actions), b"a".to_vec());
		let actions = request(&mut t, "r0", "f2", &path_to_string(&link));
		assert_eq!(payloads(&actions), path_to_string(&private).into_bytes());

		let outside = [
			format!("{shared_name}/../private/secret"),
			path_to_string(&link.join("secret")),
			path_to_string(&private.join("secret")),
			format!("{shared_name}/a/"),
		];
		for (index, name) in outside.iter().enumerate() {
			let id = format!("r{}", index + 1);
			approved_send(&mut t, &id, &[shared.as_path()]);
			let actions = request(&mut t, &id, "f1", name);
			assert!(payloads(&actions).is_empty(), "{name} must not be sent");
			let refused = statuses(&actions);
			assert_eq!(refused.len(), 1, "{name}: {refused:?}");
			assert_eq!(refused[0].0, "f1", "{name}: {refused:?}");
			assert!(refused[0].1.starts_with("EPERM:"), "{name}: {refused:?}");
			assert_eq!(dones(&actions), vec![(id.clone(), false)]);
		}
	}

	#[test]
	fn outgoing_requests_before_approval_or_after_refusal_read_nothing() {
		let dir = TempDir::new("outgoing-unapproved");
		let notes = dir.join("notes.txt");
		std::fs::write(&notes, b"notes").unwrap();
		let notes_name = path_to_string(&notes);
		let mut t = machine(&dir);

		// Before the answer, a `file` beyond the announced list ends the session.
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		let actions = request(&mut t, "r1", "c1", &notes_name);
		assert_eq!(asks(&actions).len(), 1);
		let actions = request(&mut t, "r1", "c2", &notes_name);
		assert!(payloads(&actions).is_empty(), "nothing is read before approval");
		assert!(one_status(&actions).starts_with("EINVAL:"));
		assert_eq!(dones(&actions), vec![("r1".to_owned(), false)]);

		// A refused session is gone, so later requests are ignored.
		step(&mut t, &[("ac", "receive"), ("id", "r2"), ("sz", "1")]);
		request(&mut t, "r2", "c1", &notes_name);
		answer(&mut t, "r2", false);
		assert!(request(&mut t, "r2", "c1", &notes_name).is_empty());
	}

	#[test]
	fn cancel_is_acknowledged_and_ends_the_session() {
		let dir = TempDir::new("cancel");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		let actions = step(&mut t, &[("ac", "cancel"), ("id", "s1")]);
		assert_eq!(one_status(&actions), "CANCELED");
		assert_eq!(dones(&actions), vec![("s1".to_owned(), false)]);
		// The session is gone.
		assert!(step(&mut t, &[("ac", "cancel"), ("id", "s1")]).is_empty());
	}

	#[test]
	fn quiet_suppresses_acknowledgements_but_not_errors() {
		let dir = TempDir::new("quiet");
		let dest = dir.join("quiet.bin");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1"), ("q", "1")]);
		answer(&mut t, "s1", true);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		assert!(actions.is_empty(), "quiet=1 drops acknowledgements");
		let actions = send_file_data(&mut t, "s1", "f1", b"data");
		assert!(actions.is_empty(), "quiet=1 drops progress and completion");
		assert_eq!(std::fs::read(&dest).unwrap(), b"data");
		// Errors are still reported.
		let actions = step(&mut t, &[("ac", "data"), ("id", "s1"), ("fid", "f1"), ("d", "")]);
		assert_eq!(one_status(&actions), "EINVAL:Cannot write to a closed file");
		// quiet=2 silences errors too.
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s2"), ("q", "2")]);
		let actions = answer(&mut t, "s2", false);
		assert!(replies(&actions).is_empty(), "quiet=2 drops even the refusal");
		assert_eq!(
			dones(&actions),
			vec![("s2".to_owned(), false)],
			"the embedder still learns that the session ended"
		);
	}

	#[test]
	fn malformed_payloads_change_nothing() {
		let dir = TempDir::new("malformed");
		let mut t = machine(&dir);
		for bad in [
			&b""[..],
			b"garbage",
			b"ac=nonsense",
			b"ac=send",
			b"ac=send;id=",
			b"ac=send;id=x;n=!!",
			b"ac=send;id=x;sz=nope",
		] {
			assert!(t.handle(bad).is_empty(), "{:?} must be ignored", String::from_utf8_lossy(bad));
		}
		// A valid session still works afterwards.
		let dest = dir.join("fine");
		let actions = step(&mut t, &[("ac", "send"), ("id", "ok")]);
		assert_eq!(asks(&actions).len(), 1);
		answer(&mut t, "ok", true);
		step(&mut t, &[
			("ac", "file"),
			("id", "ok"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		send_file_data(&mut t, "ok", "f1", b"fine");
		assert_eq!(std::fs::read(&dest).unwrap(), b"fine");
	}

	#[test]
	fn data_for_an_unknown_file_is_an_error() {
		let dir = TempDir::new("unknown-file");
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "send"), ("id", "s1")]);
		answer(&mut t, "s1", true);
		let actions =
			step(&mut t, &[("ac", "data"), ("id", "s1"), ("fid", "nope"), ("d", &b64("x"))]);
		assert_eq!(one_status(&actions), "EINVAL:Cannot write to a file without first starting it");
		// Starting the same file twice is refused.
		let dest = dir.join("twice");
		step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "s1"),
			("fid", "f1"),
			("n", &b64(&path_to_string(&dest))),
		]);
		assert_eq!(one_status(&actions), "EINVAL:The file_id f1 already exists");
	}

	#[test]
	fn too_many_sessions_are_ignored() {
		let dir = TempDir::new("session-limit");
		let mut t = machine(&dir);
		for i in 0..MAX_ACTIVE_SESSIONS {
			let actions = step(&mut t, &[("ac", "send"), ("id", &format!("s{i}"))]);
			assert_eq!(asks(&actions).len(), 1, "session {i} must be offered");
		}
		let actions = step(&mut t, &[("ac", "send"), ("id", "one-too-many")]);
		assert!(actions.is_empty(), "the limit must be enforced");
	}

	#[test]
	fn bulk_replies_are_batched() {
		let dir = TempDir::new("batched");
		let content = vec![7u8; MAX_BULK_BYTES * 2 + 12_345];
		let reg = dir.join("big");
		std::fs::write(&reg, &content).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		answer(&mut t, "r1", true);
		let first = t.handle(&payload(&[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]));
		assert!(
			first.len() < 128,
			"one call must not produce the whole file: {} replies",
			first.len()
		);
		let actions = drain(&mut t, first);
		assert_eq!(payloads(&actions), content, "and the rest must follow through poll()");
	}

	#[test]
	fn a_file_longer_than_one_read_arrives_once_and_in_order() {
		let dir = TempDir::new("in-order");
		// Longer than two reads of the file, and its bytes differ by position:
		// a piece sent twice or out of place changes the payload.
		let content: Vec<u8> = (0..(2u32 << 20) + 12_345)
			.map(|i| (i % 251) as u8)
			.collect();
		let reg = dir.join("big");
		std::fs::write(&reg, &content).unwrap();
		let mut t = machine(&dir);
		step(&mut t, &[("ac", "receive"), ("id", "r1"), ("sz", "1")]);
		step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		answer(&mut t, "r1", true);
		let actions = step(&mut t, &[
			("ac", "file"),
			("id", "r1"),
			("fid", "c1"),
			("n", &b64(&path_to_string(&reg))),
		]);
		assert!(
			chunks(&actions)
				.iter()
				.all(|(_, _, data)| data.len() <= MAX_CHUNK),
			"data chunks are capped"
		);
		assert!(payloads(&actions) == content, "every byte arrives once, in order");
	}

	#[test]
	fn paths_are_resolved_against_home() {
		let home = Path::new("/home/user");
		let resolve = |name: &str| {
			resolve_path(name, home)
				.map(|path| path_to_string(&path))
				.map_err(|error| error.status())
		};
		assert_eq!(resolve("/absolute/path").unwrap(), "/absolute/path");
		assert_eq!(resolve("relative").unwrap(), "/home/user/relative");
		assert_eq!(resolve("~/x").unwrap(), "/home/user/x");
		assert_eq!(resolve("~").unwrap(), "/home/user");
		assert_eq!(resolve("../up").unwrap(), "/home/up");
		assert_eq!(resolve("/a/./b/../c").unwrap(), "/a/c");
		assert_eq!(resolve("/../../etc").unwrap(), "/etc");
		assert_eq!(resolve("").unwrap_err(), "EINVAL:Empty path");
		assert!(resolve("/with\0nul").unwrap_err().starts_with("EINVAL"));
		assert!(
			resolve(&format!("/{}", "x".repeat(MAX_PATH)))
				.unwrap_err()
				.contains("4096")
		);
		let long_component = format!("/{}", "y".repeat(MAX_PATH_COMPONENT + 1));
		assert!(resolve(&long_component).unwrap_err().contains("255"));
	}

	#[test]
	fn relative_path_is_lexical() {
		assert_eq!(relative_path(Path::new("/a/b/c"), Path::new("/a/b")), Path::new("c"));
		assert_eq!(relative_path(Path::new("/a/b/c"), Path::new("/a/b/d")), Path::new("../c"));
		assert_eq!(relative_path(Path::new("/a"), Path::new("/a")), Path::new("."));
		assert_eq!(relative_path(Path::new("/x/y"), Path::new("/a/b")), Path::new("../../x/y"));
	}
}

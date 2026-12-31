//! The non-text sides of a change, and stored files read for a viewer.
//!
//! Media and binaries carry their bytes (Tern's media viewer classifies and
//! shows them: images, SVG, 3D models, PDF, audio, video), Git LFS pointers
//! resolve from the local object store, and files too large to diff stay
//! placeholders, each as an explicit [`Side`] the diff surface can show.
//!
//! [`Sides`] holds both sides of a [`DiffRequest`] on the worker: its
//! [`Sides::sizes_exceed`] is the guard that keeps oversized files out of
//! `git diff` altogether, and [`Sides::load`] classifies the sides of a diff
//! that is binary, names an image or carries an LFS pointer. [`blob`] reads
//! one stored version of a file (`<rev>:<path>`) for a viewer
//! ([`crate::worker::Job::Blob`]): a media node naming a revision, a 3D
//! model's sibling files at its revision.

#[cfg(native)]
use std::{borrow::Cow, io};
use std::{
	fs,
	path::{Path, PathBuf},
	sync::Arc,
};

#[cfg(native)]
use stencil_i18n::tr;
use stencil_image::Format;

use crate::model::Scope;
#[cfg(native)]
use crate::{
	GitError, Repo,
	diff::{EMPTY_TREE, first_parent},
	model::DiffRequest,
};

/// Files larger than this show a placeholder instead of a diff.
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// The largest stored file [`blob`] reads: the media viewer's full tier.
pub const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;
/// The largest canonical Git LFS pointer.
const LFS_POINTER_MAX_BYTES: usize = 1024;
/// The first line of every LFS pointer.
const LFS_VERSION: &str = "version https://git-lfs.github.com/spec/v1";
/// A parsed Git LFS pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsPointer {
	/// The object's SHA-256, 64 lowercase hex digits.
	pub oid:  String,
	/// The object's size in bytes.
	pub size: u64,
}

/// One side of a change that is not plain diffable text (or is, beside a
/// side that is not).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(from = "crate::wire::SideWire")]
pub enum Side {
	/// The file does not exist on this side.
	Empty,
	/// Diffable text of `size` bytes (an LFS object when `lfs` is set).
	Text {
		/// Bytes.
		size: u64,
		/// The LFS object id it was resolved from.
		lfs:  Option<String>,
	},
	/// Content shown as media, not diffed as text: an image or SVG drawing
	/// (by its content, or an SVG by its name) or anything binary, with its
	/// bytes for the viewer to classify and show (`Binary` on the wire, as
	/// older builds name it; empty bytes when an older host sent only the
	/// size).
	#[serde(rename = "Binary")]
	Media {
		/// Bytes.
		size:  u64,
		/// The LFS object id it was resolved from.
		lfs:   Option<String>,
		/// The file (shared with the viewer without a copy).
		#[serde(default, with = "crate::wire::bytes")]
		bytes: Arc<[u8]>,
	},
	/// Larger than [`MAX_FILE_BYTES`]: not read.
	TooLarge {
		/// Bytes.
		size: u64,
		/// The LFS object id (for a too-large LFS object).
		lfs:  Option<String>,
	},
	/// An LFS pointer whose object is not in the local store (not fetched,
	/// or its size does not match).
	LfsMissing {
		/// The object id.
		oid:  String,
		/// The size the pointer records.
		size: u64,
	},
}

impl std::fmt::Debug for Side {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Empty => f.write_str("Empty"),
			Self::Text { size, lfs } => f
				.debug_struct("Text")
				.field("size", size)
				.field("lfs", lfs)
				.finish(),
			Self::Media { size, lfs, .. } => f
				.debug_struct("Media")
				.field("size", size)
				.field("lfs", lfs)
				.finish_non_exhaustive(),
			Self::TooLarge { size, lfs } => f
				.debug_struct("TooLarge")
				.field("size", size)
				.field("lfs", lfs)
				.finish(),
			Self::LfsMissing { oid, size } => f
				.debug_struct("LfsMissing")
				.field("oid", oid)
				.field("size", size)
				.finish(),
		}
	}
}

impl Side {
	/// Whether this side can take part in a text diff.
	pub const fn is_text(&self) -> bool {
		matches!(self, Self::Empty | Self::Text { .. })
	}

	/// The LFS object id behind this side, if any.
	pub fn lfs_oid(&self) -> Option<&str> {
		match self {
			Self::Text { lfs, .. } | Self::Media { lfs, .. } | Self::TooLarge { lfs, .. } => {
				lfs.as_deref()
			},
			Self::LfsMissing { oid, .. } => Some(oid),
			Self::Empty => None,
		}
	}
}

/// Both sides of a media or binary change.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Assets {
	/// The old side.
	pub old: Side,
	/// The new side.
	pub new: Side,
}

impl Assets {
	/// Whether both sides are text (nothing to preview).
	pub const fn is_text(&self) -> bool {
		self.old.is_text() && self.new.is_text()
	}
}

/// One stored version of a file, read for a viewer ([`blob`]).
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Blob {
	/// Its bytes (an LFS pointer already resolved from the local store).
	Bytes {
		/// The file (shared with the viewer without a copy).
		#[serde(with = "crate::wire::bytes")]
		bytes: Arc<[u8]>,
		/// The LFS object id it was resolved from.
		lfs:   Option<String>,
	},
	/// No such object (`<rev>:<path>` does not exist).
	Missing,
	/// Larger than [`MAX_BLOB_BYTES`]: not read.
	TooLarge {
		/// Bytes.
		size: u64,
	},
	/// An LFS pointer whose object is not in the local store (not fetched,
	/// or its size does not match).
	LfsMissing {
		/// The object id.
		oid:  String,
		/// The size the pointer records.
		size: u64,
	},
	/// Git failed (its message).
	Failed(String),
}

impl std::fmt::Debug for Blob {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Bytes { bytes, lfs } => f
				.debug_struct("Bytes")
				.field("len", &bytes.len())
				.field("lfs", lfs)
				.finish(),
			Self::Missing => f.write_str("Missing"),
			Self::TooLarge { size } => f.debug_struct("TooLarge").field("size", size).finish(),
			Self::LfsMissing { oid, size } => f
				.debug_struct("LfsMissing")
				.field("oid", oid)
				.field("size", size)
				.finish(),
			Self::Failed(error) => f.debug_tuple("Failed").field(error).finish(),
		}
	}
}

/// The revision a side of a change under `scope` is stored at.
///
/// Returns git's `<rev>:<path>` revision (`None`: the worktree). The old side
/// of a commit or range is its first parent (`<id>^`), a comparison's its
/// base, the index is `:0`.
/// Viewers read a side's sibling files (a 3D model's textures) from the same
/// place.
pub fn side_rev(scope: &Scope, new: bool) -> Option<String> {
	Some(match (scope, new) {
		(Scope::Commit(id), false) => format!("{id}^"),
		(Scope::Commit(id), true) => id.clone(),
		(Scope::Range { oldest, .. }, false) => format!("{oldest}^"),
		(Scope::Range { newest, .. }, true) => newest.clone(),
		(Scope::Compare { base, .. }, false) => base.clone(),
		(Scope::Compare { tip, .. }, true) => tip.clone(),
		(Scope::Staged, false) => String::from("HEAD"),
		(Scope::Staged, true) | (Scope::Unstaged, false) => String::from(":0"),
		(Scope::Unstaged, true) => return None,
	})
}

/// Where one side's bytes come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// The side does not exist.
	None,
	/// A blob spec for `git cat-file` (`:0:path`, `HEAD:path`, `<id>:path`).
	Blob(String),
	/// A worktree path.
	Worktree(String),
}

#[cfg(native)]
/// One side of a change and what is known of it so far.
#[derive(Debug)]
pub struct Known {
	/// Where its bytes come from.
	pub source: Source,
	/// Its size, once probed or read.
	size:       Size,
	/// A blob's whole content, once read (a worktree side is read from disk
	/// when it is needed).
	bytes:      Option<Vec<u8>>,
}

#[cfg(native)]
impl Known {
	/// The side at `source`, nothing known of it yet.
	const fn new(source: Source) -> Self {
		Self { source, size: Size::Unknown, bytes: None }
	}

	/// Hands over a blob read in full elsewhere (a stream): its bytes, or
	/// `None` when there is no such blob.
	pub fn read(&mut self, bytes: Option<Vec<u8>>) {
		self.size = Size::of(bytes.as_ref().map(|bytes| bytes.len() as u64));
		self.bytes = bytes;
	}

	/// The blob's bytes as read (empty when it does not exist or was not
	/// read).
	pub fn bytes(&self) -> &[u8] {
		self.bytes.as_deref().unwrap_or_default()
	}

	/// The blob spec of a blob side.
	fn spec(&self) -> Option<&str> {
		match &self.source {
			Source::Blob(spec) => Some(spec),
			Source::None | Source::Worktree(_) => None,
		}
	}

	/// What classifying this side starts from (size known): its bytes, a
	/// worktree file read now.
	fn content(&self, repo: &Repo) -> Content<'_> {
		let bytes = match self.size.bytes() {
			None => return Content::Missing,
			Some(size) if size > MAX_FILE_BYTES => return Content::Large(size),
			Some(_) => match &self.source {
				Source::Worktree(path) => worktree_file(repo, path).ok().map(Cow::Owned),
				Source::Blob(_) => self.bytes.as_deref().map(Cow::Borrowed),
				Source::None => None,
			},
		};
		bytes.map_or(Content::Missing, Content::Bytes)
	}
}

#[cfg(native)]
/// The content of worktree file `path` as git compares it: a symlink's target
/// path, never the file it leads to, which may be outside the worktree.
fn worktree_file(repo: &Repo, path: &str) -> io::Result<Vec<u8>> {
	let abs = repo.abs(path)?;
	if fs::symlink_metadata(&abs)?.is_symlink() {
		return Ok(fs::read_link(abs)?.into_os_string().into_encoded_bytes());
	}
	fs::read(abs)
}

#[cfg(native)]
/// What is known of a side's size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Size {
	/// Not looked up yet.
	Unknown,
	/// The side does not exist.
	Missing,
	/// This many bytes.
	Bytes(u64),
}

#[cfg(native)]
impl Size {
	/// `size` looked up (`None`: the side does not exist).
	const fn of(size: Option<u64>) -> Self {
		match size {
			Some(size) => Self::Bytes(size),
			None => Self::Missing,
		}
	}

	/// The bytes, when the side is known to exist.
	const fn bytes(self) -> Option<u64> {
		match self {
			Self::Bytes(size) => Some(size),
			Self::Unknown | Self::Missing => None,
		}
	}
}

#[cfg(native)]
/// A side's content as far as classifying it goes.
enum Content<'a> {
	/// It does not exist (or could not be read).
	Missing,
	/// Larger than [`MAX_FILE_BYTES`] (this many bytes): not read.
	Large(u64),
	/// Its bytes.
	Bytes(Cow<'a, [u8]>),
}

#[cfg(native)]
/// Both sides of a [`DiffRequest`]: where they come from, what is known of
/// them so far, the first parent a commit or range diffs against and, for
/// an unstaged change, whether its path is untracked.
///
/// Lookups are batched and never repeated: [`Self::probe`] answers every
/// unknown size (and whether the path is tracked) with one
/// `git cat-file --batch-check`, [`Self::sizes_exceed`] and [`Self::load`]
/// read the blobs they still need with one `git cat-file --batch`, and a
/// stream hands over the blobs it read in full ([`Known::read`]).
#[derive(Debug)]
pub struct Sides {
	/// The old side.
	pub old:    Known,
	/// The new side.
	pub new:    Known,
	/// The first parent of a commit (of a range's oldest commit); `None` for
	/// a root commit and the other scopes.
	pub parent: Option<String>,
	/// Unstaged: the path is in the worktree but at no index stage, once
	/// probed (`Some(false)` for the other scopes).
	untracked:  Option<bool>,
}

#[cfg(native)]
impl Sides {
	/// The sides of `req`, a commit's or range's first parent looked up;
	/// nothing else is read yet.
	///
	/// # Errors
	/// A failed first-parent lookup.
	pub fn of(repo: &Repo, req: &DiffRequest) -> Result<Self, GitError> {
		let old_path = req.old_path.as_deref().unwrap_or(&req.path);
		let parent = match &req.scope {
			Scope::Commit(id) | Scope::Range { oldest: id, .. } => first_parent(repo, id)?,
			Scope::Compare { .. } | Scope::Staged | Scope::Unstaged => None,
		};
		let tree = |base: Option<&str>| {
			base
				.filter(|base| *base != EMPTY_TREE)
				.map_or(Source::None, |base| Source::Blob(format!("{base}:{old_path}")))
		};
		let (old, new) = match &req.scope {
			Scope::Commit(id) => (tree(parent.as_deref()), Source::Blob(format!("{id}:{}", req.path))),
			Scope::Range { newest, .. } => {
				(tree(parent.as_deref()), Source::Blob(format!("{newest}:{}", req.path)))
			},
			Scope::Compare { base, tip } => {
				(tree(Some(base)), Source::Blob(format!("{tip}:{}", req.path)))
			},
			Scope::Staged => {
				(Source::Blob(format!("HEAD:{old_path}")), Source::Blob(format!(":0:{}", req.path)))
			},
			Scope::Unstaged => {
				(Source::Blob(format!(":0:{old_path}")), Source::Worktree(req.path.clone()))
			},
		};
		Ok(Self {
			old: Known::new(old),
			new: Known::new(new),
			parent,
			untracked: (req.scope != Scope::Unstaged).then_some(false),
		})
	}

	/// Looks up every size not yet known (a worktree side on disk, blobs
	/// with one `git cat-file --batch-check`) and, unstaged, whether
	/// `req.path` is untracked: in the worktree but at no index stage (the
	/// same batch).
	///
	/// # Errors
	/// A failed `git cat-file`.
	pub fn probe(&mut self, repo: &Repo, req: &DiffRequest) -> Result<(), GitError> {
		for known in [&mut self.old, &mut self.new] {
			if known.size == Size::Unknown {
				known.size = match &known.source {
					Source::None => Size::Missing,
					Source::Worktree(path) => Size::of(
						repo
							.abs(path)
							.and_then(fs::symlink_metadata)
							.ok()
							.map(|m| m.len()),
					),
					Source::Blob(_) => Size::Unknown,
				};
			}
		}
		if self.untracked.is_none()
			&& repo
				.abs(&req.path)
				.and_then(fs::symlink_metadata)
				.map_or(true, |m| m.is_dir())
		{
			self.untracked = Some(false);
		}
		let pending = [self.old.size, self.new.size].map(|size| size == Size::Unknown);
		let stages = self.untracked.is_none();
		let mut specs: Vec<String> = [&self.old, &self.new]
			.into_iter()
			.zip(pending)
			.filter_map(|(known, pending)| known.spec().filter(|_| pending).map(str::to_owned))
			.collect();
		if stages {
			specs.extend((0..4).map(|stage| format!(":{stage}:{}", req.path)));
		}
		if specs.is_empty() {
			return Ok(());
		}
		let mut sizes = batch_sizes(repo, &specs)?.into_iter();
		for (known, pending) in [&mut self.old, &mut self.new].into_iter().zip(pending) {
			if pending {
				known.size = Size::of(sizes.next().flatten());
			}
		}
		if stages {
			self.untracked = Some(sizes.all(|size| size.is_none()));
		}
		Ok(())
	}

	/// The larger side's size, as far as known (0 when neither exists).
	pub fn largest(&self) -> u64 {
		self
			.old
			.size
			.bytes()
			.max(self.new.size.bytes())
			.unwrap_or(0)
	}

	/// Whether an unstaged change's path is untracked (once probed).
	pub fn untracked(&self) -> bool {
		self.untracked == Some(true)
	}

	/// The size guard (sizes probed): when either side exceeds
	/// [`MAX_FILE_BYTES`], that side's placeholder beside the other one
	/// classified, else `None`.
	///
	/// # Errors
	/// A failed `git cat-file`.
	pub fn sizes_exceed(&mut self, repo: &Repo) -> Result<Option<Assets>, GitError> {
		if self.largest() <= MAX_FILE_BYTES {
			return Ok(None);
		}
		self.assets(repo).map(Some)
	}

	/// Both sides classified (sizes probed; LFS pointers resolved, media
	/// with their bytes), or `None` when both are diffable text.
	///
	/// # Errors
	/// A failed `git cat-file`.
	pub fn load(&mut self, repo: &Repo) -> Result<Option<Assets>, GitError> {
		let _span = tracing::debug_span!("asset_load").entered();
		let assets = self.assets(repo)?;
		Ok((!assets.is_text()).then_some(assets))
	}

	/// Whether the change has an old and a new side (sizes probed).
	pub const fn both(&self) -> bool {
		self.old.size.bytes().is_some() && self.new.size.bytes().is_some()
	}

	/// Reads the blobs up to [`MAX_FILE_BYTES`] not read yet (sizes probed),
	/// in one `git cat-file --batch`.
	///
	/// # Errors
	/// A failed `git cat-file`.
	pub fn read_blobs(&mut self, repo: &Repo) -> Result<(), GitError> {
		let pending = [&self.old, &self.new].map(|known| {
			known.spec().is_some()
				&& known.bytes.is_none()
				&& known
					.size
					.bytes()
					.is_some_and(|size| size <= MAX_FILE_BYTES)
		});
		let specs: Vec<String> = [&self.old, &self.new]
			.into_iter()
			.zip(pending)
			.filter_map(|(known, pending)| known.spec().filter(|_| pending).map(str::to_owned))
			.collect();
		if !specs.is_empty() {
			let mut blobs = batch_blobs(repo, &specs)?.into_iter();
			for (known, pending) in [&mut self.old, &mut self.new].into_iter().zip(pending) {
				if pending {
					known.bytes = blobs.next().flatten();
				}
			}
		}
		Ok(())
	}

	/// Both sides classified: placeholders over [`MAX_FILE_BYTES`], the
	/// rest read ([`Self::read_blobs`]), the LFS object store looked up only
	/// for a pointer to resolve.
	fn assets(&mut self, repo: &Repo) -> Result<Assets, GitError> {
		self.read_blobs(repo)?;
		let (old, new) = (self.old.content(repo), self.new.content(repo));
		let pointer = |content: &Content<'_>| matches!(content, Content::Bytes(bytes) if parse_lfs_pointer(bytes).is_some());
		let store = if pointer(&old) || pointer(&new) {
			lfs_store(repo)
		} else {
			None
		};
		let side = |content: Content<'_>| match content {
			Content::Missing => Side::Empty,
			Content::Large(size) => Side::TooLarge { size, lfs: None },
			Content::Bytes(bytes) => classify(&bytes, store.as_deref()),
		};
		Ok(Assets { old: side(old), new: side(new) })
	}
}

#[cfg(native)]
/// Whether `spec` fits on one line of a `git cat-file` batch.
fn batchable(spec: &str) -> bool {
	!spec.contains(['\n', '\r'])
}

#[cfg(native)]
/// `specs` as `git cat-file` batch input, one per line.
fn batch_input(specs: &[String]) -> Vec<u8> {
	let mut input = Vec::with_capacity(specs.iter().map(|spec| spec.len() + 1).sum());
	for spec in specs {
		input.extend_from_slice(spec.as_bytes());
		input.push(b'\n');
	}
	input
}

#[cfg(native)]
/// The size of each object `specs` name (`None`: no such object), from one
/// `git cat-file --batch-check` (one `cat-file -s` each when a spec cannot
/// go on a line).
fn batch_sizes(repo: &Repo, specs: &[String]) -> Result<Vec<Option<u64>>, GitError> {
	if !specs.iter().all(|spec| batchable(spec)) {
		return Ok(specs
			.iter()
			.map(|spec| {
				repo
					.git(&["cat-file", "-s", spec])
					.ok()?
					.trim()
					.parse()
					.ok()
			})
			.collect());
	}
	let out = repo.git_bytes(&["cat-file", "--batch-check"], Some(&batch_input(specs)))?;
	let mut lines = out.split(|&byte| byte == b'\n');
	// `<oid> <type> <size>` per spec, or `<spec> missing` (`ambiguous`).
	Ok(specs
		.iter()
		.map(|_| {
			let size = lines.next()?.rsplit(|&byte| byte == b' ').next()?;
			std::str::from_utf8(size).ok()?.parse().ok()
		})
		.collect())
}

#[cfg(native)]
/// The content of each blob `specs` name (`None`: no such blob), from one
/// `git cat-file --batch` (one `cat-file blob` each when a spec cannot go
/// on a line).
fn batch_blobs(repo: &Repo, specs: &[String]) -> Result<Vec<Option<Vec<u8>>>, GitError> {
	if !specs.iter().all(|spec| batchable(spec)) {
		return Ok(specs
			.iter()
			.map(|spec| repo.git_bytes(&["cat-file", "blob", spec], None).ok())
			.collect());
	}
	let out = repo.git_bytes(&["cat-file", "--batch"], Some(&batch_input(specs)))?;
	let mut rest = out.as_slice();
	// `<oid> <type> <size>`, the content and a newline per spec, or
	// `<spec> missing` (`ambiguous`).
	Ok(specs
		.iter()
		.map(|_| {
			let end = rest.iter().position(|&byte| byte == b'\n')?;
			let header = &rest[..end];
			rest = &rest[end + 1..];
			let mut fields = header.rsplitn(3, |&byte| byte == b' ');
			let size: usize = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
			let kind = fields.next()?;
			let content = rest.get(..size)?;
			rest = rest.get(size + 1..).unwrap_or_default();
			(kind == b"blob").then(|| content.to_vec())
		})
		.collect())
}

#[cfg(native)]
/// Reads `spec` (`<rev>:<repo-relative path>`, `:0:<path>` for the index)
/// for a viewer: its bytes up to [`MAX_BLOB_BYTES`], an LFS pointer
/// resolved from the local store.
pub fn blob(repo: &Repo, spec: &str) -> Blob {
	let _span = tracing::debug_span!("blob", spec).entered();
	if spec.contains(['\n', '\0']) {
		return Blob::Failed(tr!("error.not-object-name").into_owned());
	}
	let line = format!("{spec}\n");
	let check = match repo.git_bytes(&["cat-file", "--batch-check"], Some(line.as_bytes())) {
		Ok(out) => String::from_utf8_lossy(&out).trim().to_owned(),
		Err(error) => return Blob::Failed(error.to_string()),
	};
	// `<oid> <type> <size>`, or `<spec> missing` / `<spec> ambiguous`.
	let mut fields = check.rsplitn(3, ' ');
	let (size, kind, oid) = (fields.next(), fields.next(), fields.next());
	let (Some(size), Some(kind), Some(oid)) = (size, kind, oid) else {
		return if check.ends_with(" missing") {
			Blob::Missing
		} else {
			Blob::Failed(tr!("error.object-check", spec = spec, detail = &check))
		};
	};
	if kind != "blob" {
		return Blob::Failed(tr!("error.object-not-file", spec = spec, kind = kind));
	}
	let Ok(size) = size.parse::<u64>() else {
		return Blob::Failed(tr!("error.object-check", spec = spec, detail = &check));
	};
	if size > MAX_BLOB_BYTES {
		return Blob::TooLarge { size };
	}
	let bytes = match repo.git_bytes(&["cat-file", "blob", oid], None) {
		Ok(bytes) => bytes,
		Err(error) => return Blob::Failed(error.to_string()),
	};
	let Some(pointer) = parse_lfs_pointer(&bytes) else {
		return Blob::Bytes { bytes: Arc::from(bytes), lfs: None };
	};
	if pointer.size > MAX_BLOB_BYTES {
		return Blob::TooLarge { size: pointer.size };
	}
	match lfs_object(lfs_store(repo).as_deref(), &pointer) {
		Some(object) => Blob::Bytes { bytes: Arc::from(object), lfs: Some(pointer.oid) },
		None => Blob::LfsMissing { oid: pointer.oid, size: pointer.size },
	}
}

#[cfg(native)]
/// The local LFS object directory: `lfs.storage` (relative to the common
/// git dir) or `<common-dir>/lfs`, plus `objects`.
fn lfs_store(repo: &Repo) -> Option<PathBuf> {
	let common = repo
		.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
		.ok()?;
	let common = PathBuf::from(common.trim());
	let storage = repo
		.git(&["config", "--get", "lfs.storage"])
		.ok()
		.map(|s| s.trim().to_owned())
		.filter(|s| !s.is_empty());
	let root = storage.map_or_else(|| common.join("lfs"), |s| common.join(s));
	Some(root.join("objects"))
}

/// Where `oid` lives under an LFS object directory: `ab/cd/abcd…`.
pub fn lfs_object_path(store: &Path, oid: &str) -> PathBuf {
	store.join(&oid[..2]).join(&oid[2..4]).join(oid)
}

/// Classifies one side's bytes.
///
/// An LFS pointer is resolved from `store` (missing or mis-sized objects
/// become [`Side::LfsMissing`], oversized ones [`Side::TooLarge`]), then
/// images and other NUL-bearing content are media (with their bytes) and
/// the rest is text.
pub fn classify(bytes: &[u8], store: Option<&Path>) -> Side {
	let Some(pointer) = parse_lfs_pointer(bytes) else {
		return content(bytes, None);
	};
	if pointer.size > MAX_FILE_BYTES {
		return Side::TooLarge { size: pointer.size, lfs: Some(pointer.oid) };
	}
	match lfs_object(store, &pointer) {
		Some(object) => content(&object, Some(pointer.oid)),
		None => Side::LfsMissing { oid: pointer.oid, size: pointer.size },
	}
}

/// `pointer`'s object from the LFS object directory `store`, when it is
/// there with the size the pointer records.
fn lfs_object(store: Option<&Path>, pointer: &LfsPointer) -> Option<Vec<u8>> {
	let object = fs::read(lfs_object_path(store?, &pointer.oid)).ok()?;
	(object.len() as u64 == pointer.size).then_some(object)
}

/// Classifies resolved content (see [`classify`]): an image the viewer
/// draws ([`picture`]) or anything with a NUL in its head is media, the
/// rest text.
fn content(bytes: &[u8], lfs: Option<String>) -> Side {
	let size = bytes.len() as u64;
	if picture(bytes) || bytes[..bytes.len().min(stencil_filetype::BINARY_HEAD_BYTES)].contains(&0) {
		Side::Media { size, lfs, bytes: Arc::from(bytes) }
	} else {
		Side::Text { size, lfs }
	}
}

/// Parses a canonical Git LFS pointer (at most 1 KiB, the spec's version
/// line first, a `sha256` oid and a size).
pub fn parse_lfs_pointer(bytes: &[u8]) -> Option<LfsPointer> {
	if bytes.len() > LFS_POINTER_MAX_BYTES {
		return None;
	}
	let text = std::str::from_utf8(bytes).ok()?;
	let mut lines = text.lines();
	if lines.next()? != LFS_VERSION {
		return None;
	}
	let (mut oid, mut size) = (None, None);
	for line in lines {
		if let Some(hex) = line.strip_prefix("oid sha256:") {
			if hex.len() == 64
				&& hex
					.bytes()
					.all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
			{
				oid = Some(hex.to_owned());
			}
		} else if let Some(n) = line.strip_prefix("size ")
			&& !n.is_empty()
			&& n.bytes().all(|b| b.is_ascii_digit())
		{
			size = n.parse().ok();
		}
	}
	Some(LfsPointer { oid: oid?, size: size? })
}

/// Whether `path`'s extension names an image format previews decode (SVG
/// included): its changes show as media even when git diffs them as text.
pub fn path_is_image(path: &str) -> bool {
	path.rsplit_once('.').is_some_and(|(_, ext)| {
		Format::from_extension(ext).is_some()
			|| ext.eq_ignore_ascii_case("svg")
			|| ext.eq_ignore_ascii_case("svgz")
	})
}

/// Whether `bytes` has raster headers or an SVG viewport with a nonempty
/// pixel grid at 1×.
fn picture(bytes: &[u8]) -> bool {
	if Format::sniff(bytes).is_some() {
		return stencil_image::info(bytes).is_ok();
	}
	stencil_svg::probe(bytes).is_some_and(|size| {
		[size.w, size.h]
			.into_iter()
			.all(|side| side > 0.0 && f64::from(side) <= f64::from(u32::MAX))
	})
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgba8;

	use super::*;

	const OID: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";

	fn pointer(size: u64) -> String {
		format!("{LFS_VERSION}\noid sha256:{OID}\nsize {size}\n")
	}

	#[test]
	fn lfs_pointer_parses_only_canonical_pointers() {
		assert_eq!(
			parse_lfs_pointer(pointer(12345).as_bytes()),
			Some(LfsPointer { oid: OID.to_owned(), size: 12345 })
		);
		// CRLF pointers and extra keys still parse.
		let crlf = format!("{LFS_VERSION}\r\next-0-foo sha256:x\r\noid sha256:{OID}\r\nsize 7\r\n");
		assert_eq!(parse_lfs_pointer(crlf.as_bytes()).map(|p| p.size), Some(7));
		// Wrong version line, uppercase or short oid, missing size, oversized.
		assert_eq!(parse_lfs_pointer(b"version 2\noid sha256:aa\nsize 1\n"), None);
		let upper = pointer(1).replace(OID, &OID.to_uppercase());
		assert_eq!(parse_lfs_pointer(upper.as_bytes()), None);
		assert_eq!(parse_lfs_pointer(format!("{LFS_VERSION}\noid sha256:{OID}\n").as_bytes()), None);
		let mut big = pointer(1).into_bytes();
		big.resize(LFS_POINTER_MAX_BYTES + 1, b'\n');
		assert_eq!(parse_lfs_pointer(&big), None);
	}

	#[test]
	fn lfs_pointers_resolve_from_the_store_or_report_why_not() {
		let store = std::env::temp_dir().join(format!("git-lfs-{}", std::process::id()));
		let object = lfs_object_path(&store, OID);
		assert!(object.ends_with(format!("4d/7a/{OID}")));
		fs::create_dir_all(object.parent().unwrap()).unwrap();
		fs::write(&object, b"hello lfs\n").unwrap();

		// Present with the recorded size: the object's content is classified.
		assert_eq!(classify(pointer(10).as_bytes(), Some(&store)), Side::Text {
			size: 10,
			lfs:  Some(OID.to_owned()),
		});
		// Size mismatch or no store: missing.
		let missing = Side::LfsMissing { oid: OID.to_owned(), size: 11 };
		assert_eq!(classify(pointer(11).as_bytes(), Some(&store)), missing);
		assert_eq!(classify(pointer(11).as_bytes(), None), missing);
		// Larger than the guard: never read.
		let huge = MAX_FILE_BYTES + 1;
		assert_eq!(classify(pointer(huge).as_bytes(), Some(&store)), Side::TooLarge {
			size: huge,
			lfs:  Some(OID.to_owned()),
		});
		fs::remove_dir_all(&store).unwrap();
	}

	#[test]
	fn content_is_media_or_text() {
		let mut png = Vec::new();
		let pixels = [Rgba8([255, 0, 0, 255]), Rgba8([0, 0, 255, 128])];
		stencil_image::encode_png(2, 1, &pixels, &mut png).unwrap();
		let media = |bytes: &[u8]| Side::Media {
			size:  bytes.len() as u64,
			lfs:   None,
			bytes: Arc::from(bytes),
		};
		// The raster is recognized by its magic number and headers.
		assert_eq!(classify(&png, None), media(&png));

		let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2.5"><rect width="4" height="2" fill="red"/></svg>"#;
		assert_eq!(classify(svg, None), media(svg), "svg sniffed from its tag");
		assert!(
			path_is_image("icons/Mark.SVG")
				&& path_is_image("icons/Mark.svgz")
				&& path_is_image("a.webp")
				&& path_is_image("a.avif")
				&& path_is_image("a.hdr")
		);
		assert!(!path_is_image("model.stl"));

		assert_eq!(classify(b"a\0b", None), media(b"a\0b"));
		assert_eq!(classify(b"plain", None), Side::Text { size: 5, lfs: None });
		// A broken image is media only when binary; a broken SVG is text.
		let broken = b"\x89PNG\r\n\x1a\n\0junk";
		assert_eq!(classify(broken, None), media(broken));
		assert_eq!(classify(b"<svg", None), Side::Text { size: 4, lfs: None });
	}

	#[test]
	fn sides_revisions_name_where_each_side_is_stored() {
		let commit = Scope::Commit(String::from("abc"));
		assert_eq!(side_rev(&commit, false).as_deref(), Some("abc^"));
		assert_eq!(side_rev(&commit, true).as_deref(), Some("abc"));
		let range = Scope::Range { oldest: String::from("a"), newest: String::from("b") };
		assert_eq!(side_rev(&range, false).as_deref(), Some("a^"));
		assert_eq!(side_rev(&range, true).as_deref(), Some("b"));
		assert_eq!(side_rev(&Scope::Staged, false).as_deref(), Some("HEAD"));
		assert_eq!(side_rev(&Scope::Staged, true).as_deref(), Some(":0"));
		assert_eq!(side_rev(&Scope::Unstaged, false).as_deref(), Some(":0"));
		assert_eq!(side_rev(&Scope::Unstaged, true), None);
	}

	/// A linked image shows what git compares, the link's target path, and one
	/// behind a linked folder is gone: neither is read from outside.
	#[cfg(unix)]
	#[test]
	fn an_image_outside_is_not_read_through_a_link() {
		use std::os::unix::fs::symlink;

		use crate::{diff::tests::TempRepo, model::Whitespace};

		let temp = TempRepo::new();
		let target = TempRepo::new();
		temp.write("a.png", "one");
		temp.write("dir/b.png", "one");
		temp.commit("base");
		target.write("b.png", "outside");
		fs::remove_file(temp.dir.join("a.png")).unwrap();
		fs::remove_dir_all(temp.dir.join("dir")).unwrap();
		symlink(target.dir.join("b.png"), temp.dir.join("a.png")).unwrap();
		symlink(&target.dir, temp.dir.join("dir")).unwrap();

		let repo = temp.repo();
		let new = |path: &str| {
			let req = DiffRequest {
				path:       path.to_owned(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Whitespace::Exact,
			};
			let mut sides = Sides::of(&repo, &req).unwrap();
			sides.probe(&repo, &req).unwrap();
			match sides.new.content(&repo) {
				Content::Bytes(bytes) => Some(String::from_utf8(bytes.into_owned()).unwrap()),
				_ => None,
			}
		};
		assert_eq!(new("a.png").as_deref(), target.dir.join("b.png").to_str());
		assert_eq!(new("dir/b.png"), None);
	}

	#[test]
	fn blobs_read_stored_versions_and_resolve_lfs() {
		use crate::diff::tests::TempRepo;

		let temp = TempRepo::new();
		temp.write("models/part.bin", b"v1\0");
		temp.commit("first");
		temp.write("models/part.bin", b"v2\0");
		temp.git(&["add", "models/part.bin"]);
		let repo = temp.repo();
		let bytes = |b: &[u8]| Blob::Bytes { bytes: Arc::from(b), lfs: None };

		// The commit and the index hold different versions.
		assert_eq!(blob(&repo, "HEAD:models/part.bin"), bytes(b"v1\0"));
		assert_eq!(blob(&repo, ":0:models/part.bin"), bytes(b"v2\0"));
		assert_eq!(blob(&repo, "HEAD:models/none.bin"), Blob::Missing);
		assert_eq!(blob(&repo, "HEAD~5:models/part.bin"), Blob::Missing);
		assert!(matches!(blob(&repo, "HEAD:models"), Blob::Failed(why) if why.contains("tree")));
		assert!(matches!(blob(&repo, "HEAD:a\nb"), Blob::Failed(_)));

		// LFS pointers: resolved from the store, else missing.
		let object = b"lfs model bytes";
		let oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
		let pointer = |size: usize| format!("{LFS_VERSION}\noid sha256:{oid}\nsize {size}\n");
		temp.write("big.glb", pointer(object.len()));
		temp.write("gone.glb", pointer(object.len() + 1));
		temp.commit("lfs");
		let store = temp.dir.join(".git/lfs/objects");
		let path = lfs_object_path(&store, oid);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		fs::write(&path, object).unwrap();
		assert_eq!(blob(&repo, "HEAD:big.glb"), Blob::Bytes {
			bytes: Arc::from(&object[..]),
			lfs:   Some(oid.to_owned()),
		});
		assert_eq!(blob(&repo, "HEAD:gone.glb"), Blob::LfsMissing {
			oid:  oid.to_owned(),
			size: object.len() as u64 + 1,
		});
		let huge = MAX_BLOB_BYTES + 1;
		temp.write("huge.glb", format!("{LFS_VERSION}\noid sha256:{oid}\nsize {huge}\n"));
		temp.git(&["add", "huge.glb"]);
		assert_eq!(blob(&repo, ":0:huge.glb"), Blob::TooLarge { size: huge });
	}
}

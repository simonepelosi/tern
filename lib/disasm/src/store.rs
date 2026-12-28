//! Content-addressed database storage, advisory file locking, and universal
//! Mach-O slice staging.
//!
//! Layout and lock conventions match `/work/pi` (`~/.omp/agent/`) so Tern and
//! `omp`/`pi` share analyzed databases seamlessly without corrupting concurrent
//! opens.

use std::{
	ffi::OsString,
	fs::{self, File, OpenOptions},
	io::{self, Read, Seek, SeekFrom, Write},
	path::{Path, PathBuf},
	sync::LazyLock,
	time::SystemTime,
};

use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use stencil_hash::HashMap;

use crate::{
	error::{DisasmError, Result},
	types::{BackendId, FatSelection, MachOSlice},
};

/// Separator between a universal binary path and the slice to analyze
/// (`<bin>:@<arch>`).
pub const SLICE_SEPARATOR: &str = ":@";

/// Largest plausible `nfat_arch` for a fat Mach-O; Java `.class` files share
/// `0xcafebabe` with major version `>= 45` in bytes `4..8`.
const MAX_FAT_ARCHS: u32 = 30;
/// Size of `fat_header` (magic + `nfat_arch`).
const FAT_HEADER_SIZE: usize = 8;
/// Size of a 32-bit `fat_arch` entry.
const FAT_ARCH_SIZE: usize = 20;
/// Size of a 64-bit `fat_arch_64` entry.
const FAT_ARCH_64_SIZE: usize = 32;
/// Maximum sanitized filename length in store IDs.
const MAX_NAME_LENGTH: usize = 64;
/// Suffix appended to `lock_target` to form the advisory lock file path.
const LOCK_SUFFIX: &str = ".lock";
/// Mask stripping capability bits (e.g. `arm64e` pointer-auth ABI) from
/// `cpusubtype`.
const CPU_SUBTYPE_MASK: u32 = 0x00ff_ffff;

const CPU_TYPE_X86: u32 = 7;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
const CPU_TYPE_ARM: u32 = 12;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_TYPE_ARM64_32: u32 = 0x0200_000c;
const CPU_TYPE_PPC: u32 = 18;
const CPU_TYPE_PPC64: u32 = 0x0100_0012;

/// Where a backend database lives and which binary (or slice) it analyzes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseLocation {
	/// Registry key: `<sha16>-<name>[.<arch>]` for managed DBs,
	/// `<name>-<pathsha8>` for in-place.
	pub id:          String,
	/// Directory holding the database (managed store dir or the user's directory
	/// for in-place).
	pub dir:         PathBuf,
	/// Absolute path the user asked to open (executable or existing
	/// `.i64`/`.idb`/`.bndb`).
	pub source_path: PathBuf,
	/// Path to the staged binary inside `dir`, or the canonical path for an
	/// in-place database.
	pub staged_path: PathBuf,
	/// Path passed to the worker's `open` RPC; finalized by
	/// [`prepare_store_dir`].
	pub open_path:   PathBuf,
	/// Whether the worker must create a new database; finalized by
	/// [`prepare_store_dir`].
	pub is_new:      bool,
	/// Whether this opens a user-owned database in place rather than the managed
	/// store.
	pub is_inplace:  bool,
	/// Base path for [`acquire_lock`] (lock file is `<lock_target>.lock`).
	pub lock_target: PathBuf,
	/// Selected slice and sibling slices when opening a universal (fat) Mach-O
	/// binary.
	pub fat:         Option<FatSelection>,
}

/// Advisory exclusive file lock guard. Unlocks and closes the lock file when
/// dropped.
#[derive(Debug)]
pub struct FileLock {
	/// Path of the `<lock_target>.lock` file.
	path: PathBuf,
	/// Open lock file descriptor holding the advisory lock.
	file: File,
}

impl FileLock {
	/// Path to the underlying `.lock` file.
	pub fn path(&self) -> &Path {
		&self.path
	}
}

impl Drop for FileLock {
	fn drop(&mut self) {
		#[cfg(unix)]
		{
			use std::os::unix::io::AsRawFd as _;
			// SAFETY: `self.file` is an open file descriptor owned by `self` and
			// remains valid for the duration of the `flock` call.
			let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
		}
	}
}

/// Default managed database store root shared with `omp`/`pi`.
///
/// Checks `$PI_CODING_AGENT_DIR`, then `$OMP_AGENT_DIR`, else
/// `<home>/.omp/agent`.
pub fn default_store_root() -> PathBuf {
	for var in ["PI_CODING_AGENT_DIR", "OMP_AGENT_DIR"] {
		if let Some(val) = std::env::var_os(var)
			&& !val.is_empty()
		{
			return PathBuf::from(val);
		}
	}
	home_dir().join(".omp").join("agent")
}

/// Resolve the current user's home directory from standard environment
/// variables.
fn home_dir() -> PathBuf {
	#[cfg(windows)]
	let vars = ["USERPROFILE", "HOME"];
	#[cfg(not(windows))]
	let vars = ["HOME", "USERPROFILE"];

	for var in vars {
		if let Some(val) = std::env::var_os(var)
			&& !val.is_empty()
		{
			return PathBuf::from(val);
		}
	}
	std::env::temp_dir()
}

/// Replace characters outside `[A-Za-z0-9._-]` with `_` and cap at 64 ASCII
/// characters.
pub fn sanitize_database_name(name: &str) -> String {
	name
		.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
				c
			} else {
				'_'
			}
		})
		.take(MAX_NAME_LENGTH)
		.collect()
}

/// lipo-compatible architecture name for a Mach-O `(cpu_type, cpu_subtype)`
/// pair.
fn slice_arch_name(cpu_type: u32, cpu_subtype: u32) -> String {
	let subtype = cpu_subtype & CPU_SUBTYPE_MASK;
	let (family, named) = match cpu_type {
		CPU_TYPE_X86 => ("i386", match subtype {
			3 => Some("i386"),
			_ => None,
		}),
		CPU_TYPE_X86_64 => ("x86_64", match subtype {
			3 => Some("x86_64"),
			8 => Some("x86_64h"),
			_ => None,
		}),
		CPU_TYPE_ARM => ("arm", match subtype {
			0 => Some("arm"),
			6 => Some("armv6"),
			9 => Some("armv7"),
			11 => Some("armv7s"),
			12 => Some("armv7k"),
			_ => None,
		}),
		CPU_TYPE_ARM64 => ("arm64", match subtype {
			0 => Some("arm64"),
			1 => Some("arm64v8"),
			2 => Some("arm64e"),
			_ => None,
		}),
		CPU_TYPE_ARM64_32 => ("arm64_32", match subtype {
			1 => Some("arm64_32"),
			_ => None,
		}),
		CPU_TYPE_PPC => ("ppc", match subtype {
			0 => Some("ppc"),
			_ => None,
		}),
		CPU_TYPE_PPC64 => ("ppc64", match subtype {
			0 => Some("ppc64"),
			_ => None,
		}),
		_ => return format!("cpu{cpu_type}.{subtype}"),
	};
	named.map_or_else(|| format!("{family}.{subtype}"), str::to_owned)
}

/// Host Mach-O `cputype` used to pick the default slice of a universal binary.
const fn host_cpu_type() -> Option<u32> {
	if cfg!(target_arch = "aarch64") {
		Some(CPU_TYPE_ARM64)
	} else if cfg!(target_arch = "x86_64") {
		Some(CPU_TYPE_X86_64)
	} else if cfg!(target_arch = "x86") {
		Some(CPU_TYPE_X86)
	} else if cfg!(target_arch = "arm") {
		Some(CPU_TYPE_ARM)
	} else if cfg!(target_arch = "powerpc64") {
		Some(CPU_TYPE_PPC64)
	} else {
		None
	}
}

/// Read a big-endian `u32` from `buf` at byte offset `off`.
fn read_be_u32(buf: &[u8], off: usize) -> Option<u32> {
	let bytes: [u8; 4] = buf.get(off..off.checked_add(4)?)?.try_into().ok()?;
	Some(u32::from_be_bytes(bytes))
}

/// Read a big-endian `u64` from `buf` at byte offset `off`.
fn read_be_u64(buf: &[u8], off: usize) -> Option<u64> {
	let bytes: [u8; 8] = buf.get(off..off.checked_add(8)?)?.try_into().ok()?;
	Some(u64::from_be_bytes(bytes))
}

/// Parse the slice table of a fat Mach-O (`fat_arch` or `fat_arch_64`) from its
/// leading bytes.
///
/// Returns `None` for anything that is not a fat Mach-O, including Java
/// `.class` files and headers truncated before the end of the slice table.
pub fn parse_fat_slices(header: &[u8]) -> Option<Vec<MachOSlice>> {
	if header.len() < FAT_HEADER_SIZE {
		return None;
	}
	let magic = read_be_u32(header, 0)?;
	let is_64 = match magic {
		0xcafe_babe => false,
		0xcafe_babf => true,
		_ => return None,
	};
	let count = read_be_u32(header, 4)?;
	if !(1..=MAX_FAT_ARCHS).contains(&count) {
		return None;
	}
	let entry_size = if is_64 {
		FAT_ARCH_64_SIZE
	} else {
		FAT_ARCH_SIZE
	};
	let needed = FAT_HEADER_SIZE.checked_add((count as usize).checked_mul(entry_size)?)?;
	if header.len() < needed {
		return None;
	}

	let mut slices = Vec::with_capacity(count as usize);
	for i in 0..(count as usize) {
		let at = FAT_HEADER_SIZE + i * entry_size;
		let cpu_type = read_be_u32(header, at)?;
		let cpu_subtype = read_be_u32(header, at + 4)?;
		let (offset, size) = if is_64 {
			(read_be_u64(header, at + 8)?, read_be_u64(header, at + 16)?)
		} else {
			(u64::from(read_be_u32(header, at + 8)?), u64::from(read_be_u32(header, at + 12)?))
		};
		slices.push(MachOSlice {
			arch: slice_arch_name(cpu_type, cpu_subtype),
			cpu_type,
			offset,
			size,
		});
	}
	Some(slices)
}

/// Read and parse the slice table of a fat Mach-O on disk; returns `Ok(None)`
/// when the file is not a fat Mach-O.
pub fn read_fat_slices(path: &Path) -> Result<Option<Vec<MachOSlice>>> {
	let max_header = FAT_HEADER_SIZE + (MAX_FAT_ARCHS as usize) * FAT_ARCH_64_SIZE;
	let mut file = File::open(path)?;
	let mut buf = vec![0u8; max_header];
	let mut total = 0usize;
	while total < buf.len() {
		let n = file.read(&mut buf[total..])?;
		if n == 0 {
			break;
		}
		total += n;
	}
	buf.truncate(total);
	Ok(parse_fat_slices(&buf))
}

/// Pick the slice named `arch`, or by default the first slice matching the host
/// CPU (falling back to the first slice).
pub fn select_slice<'a>(slices: &'a [MachOSlice], arch: Option<&str>) -> Result<&'a MachOSlice> {
	if slices.is_empty() {
		return Err(DisasmError::UnknownSlice {
			arch:      arch.unwrap_or_default().to_owned(),
			available: String::new(),
		});
	}
	if let Some(wanted) = arch {
		if let Some(found) = slices.iter().find(|s| s.arch == wanted) {
			return Ok(found);
		}
		let available = slices
			.iter()
			.map(|s| s.arch.as_str())
			.collect::<Vec<_>>()
			.join(", ");
		return Err(DisasmError::UnknownSlice { arch: wanted.to_owned(), available });
	}
	if let Some(host) = host_cpu_type()
		&& let Some(found) = slices.iter().find(|s| s.cpu_type == host)
	{
		return Ok(found);
	}
	Ok(&slices[0])
}

/// Cached SHA-256 hash entry keyed by file path, size, and mtime.
struct CachedHash {
	size:  u64,
	mtime: Option<SystemTime>,
	sha:   String,
}

static CONTENT_HASHES: LazyLock<Mutex<HashMap<PathBuf, CachedHash>>> =
	LazyLock::new(|| Mutex::new(HashMap::default()));

/// Compute a lowercase hex SHA-256 digest of a byte slice.
fn sha256_hex(bytes: &[u8]) -> String {
	let digest = Sha256::digest(bytes);
	hex_encode(&digest)
}

/// Lowercase hex encoding helper.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
	const HEX: &[u8; 16] = b"0123456789abcdef";
	let mut out = String::with_capacity(bytes.len() * 2);
	for &b in bytes {
		out.push(char::from(HEX[usize::from(b >> 4)]));
		out.push(char::from(HEX[usize::from(b & 0x0f)]));
	}
	out
}

/// Streaming SHA-256 of a file's contents, cached by `(size, mtime)`.
fn hash_file_content(abs_path: &Path) -> Result<String> {
	let meta = fs::metadata(abs_path)?;
	let size = meta.len();
	let mtime = meta.modified().ok();
	{
		let cache = CONTENT_HASHES.lock();
		if let Some(entry) = cache.get(abs_path)
			&& entry.size == size
			&& entry.mtime == mtime
		{
			return Ok(entry.sha.clone());
		}
	}

	let mut file = File::open(abs_path)?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0u8; 64 * 1024];
	loop {
		let n = file.read(&mut buf)?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
	}
	let sha = hex_encode(&hasher.finalize());
	CONTENT_HASHES
		.lock()
		.insert(abs_path.to_path_buf(), CachedHash { size, mtime, sha: sha.clone() });
	Ok(sha)
}

/// Resolve an absolute lexical path for `path` without requiring the file to
/// exist.
fn resolve_abs_path(path: &Path) -> Result<PathBuf> {
	if path.is_absolute() {
		Ok(path.to_path_buf())
	} else {
		Ok(std::env::current_dir()?.join(path))
	}
}

/// Lock target of an in-place database at `real_path`.
///
/// If the file lives directly inside
/// `<store_root>/<backend.store_dir()>/<id>/`, it shares that directory's `db`
/// lock with managed opens so the same database cannot be opened twice via
/// different paths.
fn in_place_lock_target(backend: BackendId, real_path: &Path, store_root: &Path) -> PathBuf {
	let Some(dir) = real_path.parent() else {
		return real_path.to_path_buf();
	};
	let store_dir = store_root.join(backend.store_dir());
	let real_store_dir = fs::canonicalize(&store_dir).unwrap_or_else(|_| store_dir.clone());
	if dir.parent() == Some(real_store_dir.as_path())
		&& let Some(dir_name) = dir.file_name()
	{
		return store_dir.join(dir_name).join("db");
	}
	real_path.to_path_buf()
}

/// Compute the database location for a binary (content-addressed store, one per
/// slice of a universal binary) or an existing backend database
/// (`.i64`/`.idb`/`.bndb`, opened in place).
pub fn locate_database(
	backend: BackendId,
	source_path: &Path,
	slice_arch: Option<&str>,
	store_root: Option<&Path>,
) -> Result<DatabaseLocation> {
	let abs_path = resolve_abs_path(source_path)?;
	let root = store_root.map_or_else(default_store_root, Path::to_path_buf);
	let is_database = backend.is_database_path(&abs_path);
	let slices = if is_database {
		None
	} else {
		read_fat_slices(&abs_path)?
	};

	if let Some(arch) = slice_arch
		&& slices.is_none()
	{
		return Err(DisasmError::InvalidArgument(format!(
			"{} is not a universal binary; drop {SLICE_SEPARATOR}{arch}",
			abs_path.display()
		)));
	}

	if is_database {
		let real_path = fs::canonicalize(&abs_path).unwrap_or_else(|_| abs_path.clone());
		let path_bytes = stencil_os::path::to_bytes(real_path.as_os_str());
		let path_sha = sha256_hex(&path_bytes);
		let base = real_path
			.file_name()
			.and_then(|n| n.to_str())
			.unwrap_or("db");
		let id = format!("{}-{}", sanitize_database_name(base), &path_sha[..8]);
		let dir = real_path
			.parent()
			.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
		let lock_target = in_place_lock_target(backend, &real_path, &root);
		return Ok(DatabaseLocation {
			id,
			dir,
			source_path: abs_path,
			staged_path: real_path.clone(),
			open_path: real_path,
			is_new: false,
			is_inplace: true,
			lock_target,
			fat: None,
		});
	}

	let base = abs_path
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or("binary");
	let name = sanitize_database_name(base);
	let sha = hash_file_content(&abs_path)?;
	let fat = if let Some(slices) = slices {
		let slice = select_slice(&slices, slice_arch)?.clone();
		Some(FatSelection { slice, slices })
	} else {
		None
	};
	let id = match &fat {
		Some(f) => format!("{}-{name}.{}", &sha[..16], sanitize_database_name(&f.slice.arch)),
		None => format!("{}-{name}", &sha[..16]),
	};
	let dir = root.join(backend.store_dir()).join(&id);
	let staged_path = dir.join(&name);
	let open_path = staged_path.clone();
	let lock_target = dir.join("db");

	Ok(DatabaseLocation {
		id,
		dir,
		source_path: abs_path,
		staged_path,
		open_path,
		is_new: true,
		is_inplace: false,
		lock_target,
		fat,
	})
}

/// Build `<lock_target>.lock` without replacing any existing extension on
/// `lock_target`.
fn lock_file_path(lock_target: &Path) -> PathBuf {
	let mut os = OsString::from(lock_target.as_os_str());
	os.push(LOCK_SUFFIX);
	PathBuf::from(os)
}

/// Acquire a non-blocking advisory exclusive lock on `<lock_target>.lock`.
pub fn acquire_lock(lock_target: &Path) -> Result<FileLock> {
	let path = lock_file_path(lock_target);
	if let Some(parent) = path.parent()
		&& !parent.as_os_str().is_empty()
	{
		fs::create_dir_all(parent)?;
	}

	#[cfg(unix)]
	{
		use std::os::unix::io::AsRawFd as _;
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(&path)
			.map_err(|err| DisasmError::LockFailed {
				path:    path.clone(),
				message: err.to_string(),
			})?;
		// SAFETY: `file` is a valid open file descriptor; `LOCK_EX | LOCK_NB`
		// requests a non-blocking exclusive advisory lock on it.
		let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
		if rc != 0 {
			let err = io::Error::last_os_error();
			let msg = if err.kind() == io::ErrorKind::WouldBlock {
				String::from("database is already locked by another session")
			} else {
				err.to_string()
			};
			return Err(DisasmError::LockFailed { path, message: msg });
		}
		Ok(FileLock { path, file })
	}

	#[cfg(windows)]
	{
		use std::os::windows::fs::OpenOptionsExt as _;
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.share_mode(0)
			.open(&path)
			.map_err(|err| DisasmError::LockFailed {
				path:    path.clone(),
				message: err.to_string(),
			})?;
		Ok(FileLock { path, file })
	}
}

/// Validate an in-place database (refusing while its native GUI has unpacked
/// files beside it) or stage a managed store binary and resolve `loc.open_path`
/// / `loc.is_new`.
///
/// Must be called while holding the [`FileLock`] for `loc.lock_target`.
pub fn prepare_store_dir(backend: BackendId, loc: &mut DatabaseLocation) -> Result<()> {
	if loc.is_inplace {
		if let Some(unpacked_ext) = backend.unpacked_ext()
			&& let Some(stem) = loc.open_path.file_stem()
		{
			let mut unpacked_name = OsString::from(stem);
			unpacked_name.push(unpacked_ext);
			let unpacked_path = loc.dir.join(unpacked_name);
			if unpacked_path.exists() {
				return Err(DisasmError::DatabaseBusy {
					path:    loc.open_path.clone(),
					backend: backend.label().to_owned(),
					reason:  format!("unpacked {unpacked_ext} present"),
				});
			}
		}
		return Ok(());
	}

	fs::create_dir_all(&loc.dir)?;

	let staged_name = loc
		.staged_path
		.file_name()
		.and_then(|n| n.to_str())
		.unwrap_or("binary")
		.to_owned();

	if !loc.staged_path.exists() {
		if let Some(fat) = &loc.fat {
			extract_fat_slice(&loc.source_path, &loc.staged_path, &fat.slice)?;
		} else {
			fs::copy(&loc.source_path, &loc.staged_path)?;
		}
	}

	let mut entries = Vec::new();
	for entry in fs::read_dir(&loc.dir)? {
		let entry = entry?;
		entries.push(entry.file_name());
	}
	entries.sort();

	let db_ext = backend.database_ext();
	let databases: Vec<String> = entries
		.iter()
		.filter_map(|name| name.to_str())
		.filter(|name| name.to_ascii_lowercase().ends_with(db_ext))
		.map(str::to_owned)
		.collect();

	if !databases.is_empty() {
		let canonical = backend.database_name(&staged_name);
		let preferred = databases
			.iter()
			.find(|entry| **entry == canonical)
			.unwrap_or(&databases[0]);
		loc.open_path = loc.dir.join(preferred);
		loc.is_new = false;
		return Ok(());
	}

	// No finished database: remove crashed-creation leftovers while preserving
	// staged input & lock.
	let lock_name = lock_file_path(&loc.lock_target)
		.file_name()
		.map(OsString::from);
	for entry in entries {
		if entry == staged_name.as_str() || lock_name.as_deref() == Some(entry.as_os_str()) {
			continue;
		}
		let path = loc.dir.join(&entry);
		remove_path_best_effort(&path);
	}

	loc.open_path = loc.staged_path.clone();
	loc.is_new = true;
	Ok(())
}

/// Remove any leftover files in a managed store directory after a failed
/// initial database open.
pub fn remove_creation_leftovers(loc: &DatabaseLocation) {
	if loc.is_inplace {
		return;
	}
	let staged_name = loc.staged_path.file_name().map(OsString::from);
	let lock_name = lock_file_path(&loc.lock_target)
		.file_name()
		.map(OsString::from);
	let Ok(read_dir) = fs::read_dir(&loc.dir) else {
		return;
	};
	for entry in read_dir.flatten() {
		let name = entry.file_name();
		if staged_name.as_deref() == Some(name.as_os_str())
			|| lock_name.as_deref() == Some(name.as_os_str())
		{
			continue;
		}
		remove_path_best_effort(&entry.path());
	}
}

/// Extract a single thin Mach-O slice out of a universal binary into `dest`.
fn extract_fat_slice(source_path: &Path, dest: &Path, slice: &MachOSlice) -> Result<()> {
	let mut src = File::open(source_path)?;
	let file_len = src.metadata()?.len();
	let end = slice.offset.checked_add(slice.size);
	if end.is_none_or(|e| e > file_len) {
		return Err(DisasmError::InvalidArgument(format!(
			"{}: {} slice extends past end of file",
			source_path.display(),
			slice.arch
		)));
	}
	src.seek(SeekFrom::Start(slice.offset))?;

	let mut tmp_name = OsString::from(dest.as_os_str());
	tmp_name.push(".tmp");
	let tmp_path = PathBuf::from(tmp_name);

	let mut out = File::create(&tmp_path)?;
	let mut remaining = slice.size;
	let mut buf = vec![0u8; 64 * 1024];
	while remaining > 0 {
		let to_read = (remaining as usize).min(buf.len());
		let n = src.read(&mut buf[..to_read])?;
		if n == 0 {
			let _ = fs::remove_file(&tmp_path);
			return Err(DisasmError::InvalidArgument(format!(
				"{}: unexpected EOF reading {} slice",
				source_path.display(),
				slice.arch
			)));
		}
		out.write_all(&buf[..n])?;
		remaining -= n as u64;
	}
	out.flush()?;
	drop(out);
	fs::rename(&tmp_path, dest)?;
	Ok(())
}

/// Remove a file or directory recursively without failing the caller.
fn remove_path_best_effort(path: &Path) {
	if path.is_dir() {
		let _ = fs::remove_dir_all(path);
	} else {
		let _ = fs::remove_file(path);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn build_fat32_header(entries: &[(u32, u32, u32, u32)]) -> Vec<u8> {
		let mut buf = Vec::new();
		buf.extend_from_slice(&0xcafe_babe_u32.to_be_bytes());
		buf.extend_from_slice(&(entries.len() as u32).to_be_bytes());
		for &(cpu_type, cpu_subtype, offset, size) in entries {
			buf.extend_from_slice(&cpu_type.to_be_bytes());
			buf.extend_from_slice(&cpu_subtype.to_be_bytes());
			buf.extend_from_slice(&offset.to_be_bytes());
			buf.extend_from_slice(&size.to_be_bytes());
			buf.extend_from_slice(&14u32.to_be_bytes()); // align
		}
		buf
	}

	#[test]
	fn parse_fat_slices_decodes_universal_and_rejects_java_class() {
		let fat = build_fat32_header(&[
			(CPU_TYPE_X86_64, 3, 4096, 8192),
			(CPU_TYPE_ARM64, 0x8000_0002, 16384, 12288),
		]);
		let slices = parse_fat_slices(&fat).expect("valid fat Mach-O");
		assert_eq!(slices.len(), 2);
		assert_eq!(slices[0].arch, "x86_64");
		assert_eq!(slices[0].offset, 4096);
		assert_eq!(slices[0].size, 8192);
		assert_eq!(slices[1].arch, "arm64e");
		assert_eq!(slices[1].offset, 16384);
		assert_eq!(slices[1].size, 12288);

		// Java class file: 0xcafebabe + minor=0 + major=65 (u32 BE = 65 >
		// MAX_FAT_ARCHS)
		let mut java = Vec::new();
		java.extend_from_slice(&0xcafe_babe_u32.to_be_bytes());
		java.extend_from_slice(&0u16.to_be_bytes());
		java.extend_from_slice(&65u16.to_be_bytes());
		java.extend_from_slice(&[0u8; 64]);
		assert!(parse_fat_slices(&java).is_none());

		// Truncated slice table
		assert!(parse_fat_slices(&fat[..12]).is_none());
	}

	#[test]
	fn select_slice_matches_explicit_or_host_and_errors_on_unknown() {
		let slices = vec![
			MachOSlice {
				arch:     String::from("x86_64"),
				cpu_type: CPU_TYPE_X86_64,
				offset:   4096,
				size:     1024,
			},
			MachOSlice {
				arch:     String::from("arm64"),
				cpu_type: CPU_TYPE_ARM64,
				offset:   8192,
				size:     2048,
			},
		];
		assert_eq!(select_slice(&slices, Some("x86_64")).unwrap().arch, "x86_64");
		assert_eq!(select_slice(&slices, Some("arm64")).unwrap().arch, "arm64");
		let err = select_slice(&slices, Some("riscv64")).unwrap_err();
		assert!(matches!(err, DisasmError::UnknownSlice { .. }));
		let default_pick = select_slice(&slices, None).unwrap();
		assert!(default_pick.arch == "arm64" || default_pick.arch == "x86_64");
	}

	#[test]
	fn locate_and_prepare_store_dir_handles_staging_existing_db_and_leftovers() {
		let tmp = tempfile::tempdir().unwrap();
		let store_root = tmp.path().join("agent");
		let bin_path = tmp.path().join("hello world.bin");
		fs::write(&bin_path, b"\x7fELF\x02\x01\x01\x00hello").unwrap();

		let mut loc = locate_database(BackendId::Ida, &bin_path, None, Some(&store_root)).unwrap();
		assert!(!loc.is_inplace);
		assert!(loc.is_new);
		assert!(loc.id.ends_with("-hello_world.bin"));
		assert!(loc.dir.starts_with(store_root.join("idbs")));

		let _lock = acquire_lock(&loc.lock_target).unwrap();
		// Second lock attempt fails immediately while held.
		assert!(matches!(acquire_lock(&loc.lock_target), Err(DisasmError::LockFailed { .. })));

		// Plant a crashed leftover before preparing.
		fs::create_dir_all(&loc.dir).unwrap();
		let leftover = loc.dir.join("stale.id0");
		fs::write(&leftover, b"junk").unwrap();

		prepare_store_dir(BackendId::Ida, &mut loc).unwrap();
		assert!(loc.is_new);
		assert!(loc.staged_path.exists());
		assert!(!leftover.exists());

		// Simulate a completed .i64 database and re-prepare.
		let db_file = loc.dir.join("hello_world.bin.i64");
		fs::write(&db_file, b"IDA1").unwrap();
		prepare_store_dir(BackendId::Ida, &mut loc).unwrap();
		assert!(!loc.is_new);
		assert_eq!(loc.open_path, db_file);
	}

	#[test]
	fn prepare_store_dir_extracts_fat_slice_and_guards_inplace_id0() {
		let tmp = tempfile::tempdir().unwrap();
		let store_root = tmp.path().join("agent");

		// Build a synthetic fat binary with two small slices.
		let mut fat = build_fat32_header(&[(CPU_TYPE_X86_64, 3, 64, 8), (CPU_TYPE_ARM64, 0, 72, 8)]);
		fat.resize(64, 0);
		fat.extend_from_slice(b"X86_DATA");
		fat.extend_from_slice(b"ARM_DATA");
		let fat_path = tmp.path().join("universal");
		fs::write(&fat_path, &fat).unwrap();

		let mut loc =
			locate_database(BackendId::Ghidra, &fat_path, Some("arm64"), Some(&store_root)).unwrap();
		assert!(loc.fat.is_some());
		assert!(
			Path::new(&loc.id)
				.extension()
				.is_some_and(|e| e.eq_ignore_ascii_case("arm64"))
		);
		let _lock = acquire_lock(&loc.lock_target).unwrap();
		prepare_store_dir(BackendId::Ghidra, &mut loc).unwrap();
		assert_eq!(fs::read(&loc.staged_path).unwrap(), b"ARM_DATA");

		// In-place IDA database with .id0 companion must be rejected as
		// DatabaseBusy.
		let idb = tmp.path().join("sample.i64");
		let id0 = tmp.path().join("sample.id0");
		fs::write(&idb, b"IDA1").unwrap();
		fs::write(&id0, b"unpacked").unwrap();
		let mut inplace = locate_database(BackendId::Ida, &idb, None, Some(&store_root)).unwrap();
		assert!(inplace.is_inplace);
		let err = prepare_store_dir(BackendId::Ida, &mut inplace).unwrap_err();
		assert!(matches!(err, DisasmError::DatabaseBusy { .. }));
	}
}

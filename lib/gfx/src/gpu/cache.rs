//! What a backend compiled, kept on disk between launches ([`Key`]).
//!
//! That is FXC's bytecode on Direct3D 11, the driver's pipeline cache on
//! Vulkan, its linked programs on OpenGL and a binary archive of the
//! compiled pipelines on Metal, and what naga translated the WGSL to on
//! the last three. Each takes long enough to build that every
//! launch paid for it before its first frame.
//!
//! An entry is a file named by a hash of everything its content depends on,
//! holding a second hash of the same, which tells a collision, and then the
//! content ([`Key::load`], [`Key::store`]). A file the graphics API reads and
//! writes itself (Metal's binary archive) is only placed by its key
//! ([`Key::path`]): it holds no second hash, and the API's own check of the
//! file stands in for it. Whether the content is still good for the driver
//! that reads it is for the backend to check: the key names the driver it
//! came from, and the backend refuses what the driver does not take back.
//! The folder is the app's ([`set_dir`]); without one nothing is kept. A
//! mark that must outlive an app update sits in the folder above it
//! ([`Key::mark`], [`outlives_update`]).

use std::{
	ffi::OsStr,
	hash::{Hash, Hasher},
	path::{Path, PathBuf},
	sync::{
		OnceLock,
		atomic::{AtomicU64, Ordering},
	},
};

use stencil_hash::StableHasher;

/// Bumped when the entry layout changes.
const LAYOUT: u32 = 3;

/// The extension of a mark kept above the store ([`Key::mark`]).
const MARK: &str = "mark";

/// Where entries are kept, once named.
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Per-store sequence so concurrent background writes never share a `.tmp`
/// path.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Keeps what the backends compile in `dir` from now on, and reads it from
/// there instead of compiling the same again. Only the first call counts.
pub fn set_dir(dir: PathBuf) {
	if DIR.set(dir).is_err() {
		tracing::debug!("the shader cache folder was already set");
	}
}

/// The folder entries are kept in, when the app named one.
pub fn dir() -> Option<&'static Path> {
	DIR.get().map(PathBuf::as_path)
}

/// Whether `name`, a file beside the app version's store folder, is a mark
/// a backend keeps across versions ([`Key::mark`]): an app clearing other
/// versions' folders keeps these.
pub fn outlives_update(name: &OsStr) -> bool {
	Path::new(name).extension() == Some(OsStr::new(MARK))
}

/// One entry's place in the cache, and a name for it in memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
	/// The extension of its file: what kind of content it holds.
	kind:  &'static str,
	/// Names its file.
	name:  u64,
	/// Starts its file.
	check: u64,
}

impl Key {
	/// The key of the `kind` of content that `inputs` decide: everything it
	/// was built from and what built it.
	pub fn new(kind: &'static str, inputs: &impl Hash) -> Self {
		let hash = |seed: u8| {
			let mut hasher = StableHasher::with_seed(u64::from(seed));
			(LAYOUT, kind, inputs).hash(&mut hasher);
			hasher.finish()
		};
		Self { kind, name: hash(0), check: hash(1) }
	}

	/// Its file in `dir`: where [`Self::load`] and [`Self::store`] read and
	/// write, or where an API that writes its own files keeps one, which
	/// then is written through a temporary file renamed over it too.
	pub fn path(self, dir: &Path) -> PathBuf {
		dir.join(format!("{:016x}.{}", self.name, self.kind))
	}

	/// A mark for this entry in the folder above `dir`, where it outlives an
	/// app update: an app gives each version its own store folder, while the
	/// key names what the mark is about (the device, the OS build).
	pub fn mark(self, dir: &Path) -> PathBuf {
		dir.parent()
			.unwrap_or(dir)
			.join(format!("{:016x}.{}.{MARK}", self.name, self.kind))
	}

	/// The content cached in `dir` behind the expected check; `None` without
	/// an entry, or with another key's.
	pub fn load(self, dir: &Path) -> Option<Vec<u8>> {
		let path = self.path(dir);
		let mut bytes = std::fs::read(&path).ok()?;
		let check = bytes.first_chunk::<8>().copied().map(u64::from_le_bytes);
		if check != Some(self.check) {
			tracing::warn!(path = %path.display(), "shader cache entry belongs to another key");
			return None;
		}
		bytes.drain(..8);
		Some(bytes)
	}

	/// Writes `content` to its entry in `dir` through a temporary file
	/// renamed over it, so a reader never sees half of one. A failure is
	/// logged: the content is built again next time.
	pub fn store(self, dir: &Path, content: &[u8]) {
		let path = self.path(dir);
		let write = || -> std::io::Result<()> {
			std::fs::create_dir_all(dir)?;
			let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
			let tmp = path.with_extension(format!("{}.{}.{seq}.tmp", self.kind, std::process::id()));
			let mut bytes = Vec::with_capacity(8 + content.len());
			bytes.extend_from_slice(&self.check.to_le_bytes());
			bytes.extend_from_slice(content);
			std::fs::write(&tmp, &bytes)?;
			std::fs::rename(&tmp, &path).inspect_err(|_| {
				let _ = std::fs::remove_file(&tmp);
			})
		};
		if let Err(error) = write() {
			tracing::warn!(path = %path.display(), %error, "cannot keep a shader cache entry");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::Key;

	#[test]
	fn every_input_and_the_kind_change_the_key() {
		let key = Key::new("dxbc", &("source", "main", 0_u32));
		assert_eq!(key, Key::new("dxbc", &("source", "main", 0_u32)));
		for other in [
			Key::new("dxbc", &("other", "main", 0_u32)),
			Key::new("dxbc", &("source", "other", 0_u32)),
			Key::new("dxbc", &("source", "main", 1_u32)),
			Key::new("glpb", &("source", "main", 0_u32)),
		] {
			assert_ne!(key, other);
		}
	}

	#[test]
	fn entries_round_trip_and_another_keys_file_is_a_miss() {
		let dir = std::env::temp_dir().join(format!("stencil-shader-cache-{}", std::process::id()));
		let key = Key::new("bin", &"one");
		assert_eq!(key.load(&dir), None);
		key.store(&dir, &[1, 2, 3]);
		assert_eq!(key.load(&dir), Some(vec![1, 2, 3]));
		// Another key whose file name collides reads the check and misses.
		let other = Key::new("bin", &"two");
		std::fs::copy(key.path(&dir), other.path(&dir)).unwrap();
		assert_eq!(other.load(&dir), None);
		// A file cut short of its check misses.
		std::fs::write(key.path(&dir), [0; 3]).unwrap();
		assert_eq!(key.load(&dir), None);
		let _ = std::fs::remove_dir_all(&dir);
	}
}

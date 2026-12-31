//! WGSL whose translations a backend keeps between launches in the shared
//! store ([`crate::gpu::cache`]).
//!
//! The store also marks each source that parsed and validated. A
//! [`KeptWgsl`] with that mark waits to parse until a stage is missing from
//! the store, so a launch whose shaders were translated before neither
//! parses nor translates them. Only what naga accepted is kept, so a bad
//! source, entry point or override still fails as it did.

use std::{borrow::Cow, hash::Hasher as _, path::Path, sync::OnceLock};

use naga::ShaderStage;
use stencil_hash::StableHasher;

use super::{
	cache::Key,
	shader::{NAGA, Wgsl},
	types::Error,
};

/// Bumped when what the mark of a source stands for changes.
const FORMAT: u32 = 2;

/// A 128-bit digest of a WGSL source, computed once per shader for its keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId([u64; 2]);

impl SourceId {
	/// The digest of `source`.
	pub fn of(source: &str) -> Self {
		let digest = |seed: u64| {
			let mut hasher = StableHasher::with_seed(seed);
			hasher.write(&(source.len() as u64).to_le_bytes());
			hasher.write(source.as_bytes());
			hasher.finish()
		};
		Self([digest(0), digest(1)])
	}
}

/// The key of the mark that `source` parsed and validated.
fn source_key(source: SourceId) -> Key {
	Key::new("wgsl", &(FORMAT, NAGA, source))
}

/// Whether `dir` holds the mark that `source` parsed and validated.
pub fn validated(source: SourceId, dir: &Path) -> bool {
	source_key(source).load(dir).is_some()
}

/// Marks in `dir` that `source` parsed and validated, off the caller's
/// thread.
fn store_validated(source: SourceId, dir: &Path) {
	let dir = dir.to_path_buf();
	stencil_thread::pool(stencil_thread::Qos::Background).spawn(move || {
		source_key(source).store(&dir, &[]);
	});
}

/// `constants` as a key holds them: by name, a later value of a name wins, as
/// in [`Wgsl::stage`]. Values are keyed by their exact bits, so `-0.0`, `0.0`
/// and distinct NaNs stay apart.
pub fn effective<'a>(constants: &[(&'a str, f64)]) -> Vec<(&'a str, u64)> {
	let mut effective: Vec<_> = constants
		.iter()
		.enumerate()
		.filter(|&(at, &(name, _))| !constants[at + 1..].iter().any(|&(later, _)| later == name))
		.map(|(_, &(name, value))| (name, value.to_bits()))
		.collect();
	effective.sort_unstable_by_key(|&(name, _)| name);
	effective
}

/// `stage` as a key holds it, the same whatever naga's order.
pub const fn stage_number(stage: ShaderStage) -> u8 {
	match stage {
		ShaderStage::Vertex => 0,
		ShaderStage::Fragment => 1,
		ShaderStage::Compute => 2,
		ShaderStage::Task => 3,
		ShaderStage::Mesh => 4,
		ShaderStage::RayGeneration => 5,
		ShaderStage::AnyHit => 6,
		ShaderStage::ClosestHit => 7,
		ShaderStage::Miss => 8,
	}
}

/// A valid WGSL module, parsed no earlier than it has to be.
pub struct KeptWgsl {
	/// The shader cache folder its translations are kept in, if any.
	dir:    Option<Cow<'static, Path>>,
	/// The digest of its WGSL, naming its translations in the shader cache.
	digest: SourceId,
	/// Its label and WGSL, while it is not parsed: the shader cache knew it
	/// valid, so it parses when a stage is not in the cache.
	source: Option<(Box<str>, Box<str>)>,
	/// The parsed module, once a stage needed it.
	parsed: OnceLock<Result<Wgsl, Error>>,
}

impl KeptWgsl {
	/// The module of `source`, parsed now unless `dir` marks it valid.
	///
	/// # Errors
	/// As [`Wgsl::parse`].
	pub fn new(label: &str, source: &str, dir: Option<Cow<'static, Path>>) -> Result<Self, Error> {
		let digest = SourceId::of(source);
		let parsed = OnceLock::new();
		let source = if dir.as_deref().is_some_and(|dir| validated(digest, dir)) {
			Some((label.into(), source.into()))
		} else {
			let _ = parsed.set(Ok(Wgsl::parse(label, source)?));
			if let Some(dir) = &dir {
				store_validated(digest, dir);
			}
			None
		};
		Ok(Self { dir, digest, source, parsed })
	}

	/// The parsed module, parsed now if [`Self::new`] left it to the first
	/// stage the shader cache lacks.
	///
	/// # Errors
	/// As [`Wgsl::parse`].
	pub fn get(&self) -> Result<&Wgsl, Error> {
		self
			.parsed
			.get_or_init(|| {
				let (label, source) = self
					.source
					.as_ref()
					.expect("a shader holds its parsed module or its source");
				Wgsl::parse(label, source)
			})
			.as_ref()
			.map_err(Clone::clone)
	}

	/// The shader cache folder its translations are kept in, if any.
	pub fn dir(&self) -> Option<&Path> {
		self.dir.as_deref()
	}

	/// The digest of its WGSL.
	pub const fn digest(&self) -> SourceId {
		self.digest
	}

	/// Whether it has been parsed.
	#[cfg(test)]
	pub fn parsed(&self) -> bool {
		matches!(self.parsed.get(), Some(Ok(_)))
	}
}

//! Linked programs and translated GLSL stages kept on disk between launches
//! in the shared cache ([`crate::gpu::cache`]).
//!
//! Two independent kinds of entries live in the cache:
//!
//! - **Program binaries** ([`KIND`], [`key`], [`encode`], [`decode`]): the
//!   driver's own binary (`glGetProgramBinary`) of each pipeline's program,
//!   read back with `glProgramBinary` instead of compiling and linking its GLSL
//!   again. An entry is the binary's format (4 bytes, little-endian) and then
//!   the binary. Its key is everything the link depends on: the GLSL of both
//!   stages (which states every binding point, attribute location and extension
//!   the program has, so nothing is set on a program between its link and its
//!   use but labels) and the driver that made it (its vendor, renderer and
//!   version strings, which a driver update changes). The driver may still
//!   refuse a binary (a format it no longer reads, a cache it dropped): the
//!   program is then compiled and linked as without an entry, and its binary
//!   replaces the refused one.
//! - **Translated stages** ([`TRANSLATION_KIND`], [`translation_key`],
//!   [`encode_stage`], [`decode_stage`]): the GLSL source, texture-sampler
//!   reflection pairs and first-instance uniform requirement produced by
//!   [`super::translate::translate`] for one WGSL entry point. Cached
//!   independently of whether the driver supports program binaries, both in
//!   memory (so pipelines sharing a stage translate it once per shader) and on
//!   disk (for warm starts).

use std::{path::Path, sync::Arc};

use naga::{ResourceBinding, ShaderStage, back::glsl::BindingMap};
use stencil_hash::StableHasher;

use super::translate::{Dialect, Stage};
use crate::gpu::{
	cache::Key,
	kept::{SourceId, effective, stage_number},
};

/// The extension of program binary entries.
pub const KIND: &str = "glpb";

/// The extension of translated GLSL stage entries.
pub const TRANSLATION_KIND: &str = "glsl";

/// Bumped whenever the GLSL writer, translation options/policies, or the
/// encoded [`Stage`] layout changes in a way other key inputs do not capture.
const TRANSLATION_FORMAT: u32 = 1;

/// The version of naga, whose GLSL writer the translations come from.
const WRITER_REVISION: &str = crate::gpu::shader::NAGA;

/// The key of the program linked from `vertex` and `fragment` (their GLSL)
/// by `driver` (its `GL_VENDOR`, `GL_RENDERER` and `GL_VERSION`).
#[must_use]
pub fn key(driver: &[String; 3], vertex: &str, fragment: &str) -> Key {
	Key::new(KIND, &(driver, vertex, fragment))
}

/// An entry of `binary` in `format`.
#[must_use]
pub fn encode(format: u32, binary: &[u8]) -> Vec<u8> {
	let mut entry = Vec::with_capacity(4 + binary.len());
	entry.extend_from_slice(&format.to_le_bytes());
	entry.extend_from_slice(binary);
	entry
}

/// The format and binary of `entry`; `None` when it holds no binary.
#[must_use]
pub fn decode(mut entry: Vec<u8>) -> Option<(u32, Vec<u8>)> {
	let format = u32::from_le_bytes(*entry.first_chunk::<4>()?);
	entry.drain(..4);
	(!entry.is_empty()).then_some((format, entry))
}

/// The cache key for one translated GLSL stage: the WGSL source identity,
/// stage and entry point, canonical override constants, target GLSL dialect,
/// layout binding assignments, and writer/format revision.
///
/// Note: `BindingMap` is a `BTreeMap<ResourceBinding, u8>`, so iterating it
/// yields bindings in deterministic `(group, binding)` order.
#[must_use]
pub fn translation_key(
	source: SourceId,
	stage: ShaderStage,
	entry: &str,
	constants: &[(&str, f64)],
	dialect: Dialect,
	bindings: &BindingMap,
) -> Key {
	let constants = effective(constants);
	// Wrap the sorted `(ResourceBinding, u8)` stream in a slice-like `Hash`
	// wrapper so every group, binding, and GL slot participates in order.
	struct BindingsHash<'a>(&'a BindingMap);
	impl std::hash::Hash for BindingsHash<'_> {
		fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
			(self.0.len() as u64).hash(state);
			for (rb, &slot) in self.0 {
				rb.group.hash(state);
				rb.binding.hash(state);
				slot.hash(state);
			}
		}
	}
	Key::new(
		TRANSLATION_KIND,
		&(
			TRANSLATION_FORMAT,
			WRITER_REVISION,
			source,
			stage_number(stage),
			entry,
			constants,
			dialect,
			BindingsHash(bindings),
		),
	)
}

/// Encodes a translated [`Stage`] (GLSL source, texture-sampler reflection
/// pairs, and first-instance uniform requirement) for disk storage.
///
/// Wire format (little-endian):
/// - `format: u32` ([`TRANSLATION_FORMAT`])
/// - `flags: u8` (bit 0 = `first_instance`; other bits must be 0)
/// - `pair_count: u32`
/// - `pairs`: each `(tex_group: u32, tex_binding: u32, has_sampler: u8,
///   [sampler_group: u32, sampler_binding: u32])`
/// - `source_len: u32`
/// - `source`: UTF-8 bytes of `stage.source`
/// - `checksum: u64` of the preceding bytes
#[must_use]
pub fn encode_stage(stage: &Stage) -> Vec<u8> {
	let mut out =
		Vec::with_capacity(4 + 1 + 4 + stage.pairs.len() * 17 + 4 + stage.source.len() + 8);
	out.extend_from_slice(&TRANSLATION_FORMAT.to_le_bytes());
	out.push(u8::from(stage.first_instance));
	out.extend_from_slice(&(stage.pairs.len() as u32).to_le_bytes());
	for &(texture, sampler) in &stage.pairs {
		out.extend_from_slice(&texture.group.to_le_bytes());
		out.extend_from_slice(&texture.binding.to_le_bytes());
		if let Some(sampler) = sampler {
			out.push(1);
			out.extend_from_slice(&sampler.group.to_le_bytes());
			out.extend_from_slice(&sampler.binding.to_le_bytes());
		} else {
			out.push(0);
		}
	}
	out.extend_from_slice(&(stage.source.len() as u32).to_le_bytes());
	out.extend_from_slice(stage.source.as_bytes());
	out.extend_from_slice(&stage_checksum(&out).to_le_bytes());
	out
}

fn stage_checksum(bytes: &[u8]) -> u64 {
	let mut hash = StableHasher::with_seed(0);
	hash.update(bytes);
	hash.digest()
}

/// Decodes a cached [`Stage`]; `None` when the bytes are truncated, have
/// trailing garbage, carry an unknown format/flag, or hold invalid UTF-8.
#[must_use]
pub fn decode_stage(bytes: &[u8]) -> Option<Stage> {
	let (mut rest, checksum) = bytes.split_last_chunk::<8>()?;
	if stage_checksum(rest) != u64::from_le_bytes(*checksum) {
		return None;
	}
	let read_u8 = |rest: &mut &[u8]| rest.split_off_first().copied();
	let read_u32 = |rest: &mut &[u8]| {
		let (head, tail) = rest.split_first_chunk::<4>()?;
		*rest = tail;
		Some(u32::from_le_bytes(*head))
	};

	let format = read_u32(&mut rest)?;
	if format != TRANSLATION_FORMAT {
		return None;
	}
	let flags = read_u8(&mut rest)?;
	if flags & !1 != 0 {
		return None;
	}
	let first_instance = (flags & 1) != 0;

	let pair_count = usize::try_from(read_u32(&mut rest)?).ok()?;
	// Each pair takes at least 9 bytes (group + binding + tag), so reject
	// bogus counts before allocating.
	if pair_count > rest.len() / 9 {
		return None;
	}
	let mut pairs = Vec::with_capacity(pair_count);
	for _ in 0..pair_count {
		let tex_group = read_u32(&mut rest)?;
		let tex_binding = read_u32(&mut rest)?;
		let sampler = match read_u8(&mut rest)? {
			0 => None,
			1 => {
				Some(ResourceBinding { group: read_u32(&mut rest)?, binding: read_u32(&mut rest)? })
			},
			_ => return None,
		};
		pairs.push((ResourceBinding { group: tex_group, binding: tex_binding }, sampler));
	}

	let source_len = usize::try_from(read_u32(&mut rest)?).ok()?;
	if rest.len() != source_len || source_len == 0 {
		return None;
	}
	let source = std::str::from_utf8(rest).ok()?.to_owned();
	Some(Stage { source, pairs, first_instance })
}

/// Loads a cached translated [`Stage`] from `dir`; corrupt or unreadable
/// entries log and return `None` so translation falls back cleanly.
#[must_use]
pub fn load_stage(key: Key, dir: &Path) -> Option<Stage> {
	let bytes = key.load(dir)?;
	let stage = decode_stage(&bytes);
	if stage.is_none() {
		tracing::warn!(path = %key.path(dir).display(), "GL translation cache entry is damaged");
	}
	stage
}

/// Encodes and writes `stage` on a background worker, off the pipeline creation
/// path.
pub fn store_stage(key: Key, dir: &Path, stage: Arc<Stage>) {
	let dir = dir.to_path_buf();
	stencil_thread::pool(stencil_thread::Qos::Background).spawn(move || {
		key.store(&dir, &encode_stage(&stage));
	});
}

#[cfg(test)]
mod tests {
	use naga::{ResourceBinding, ShaderStage, back::glsl::BindingMap};

	use super::{decode, decode_stage, encode, encode_stage, key, load_stage, translation_key};
	use crate::gpu::{
		gl::translate::{Class, Dialect, Slots, Stage},
		kept::SourceId,
	};

	fn driver(version: &str) -> [String; 3] {
		["Mesa".to_owned(), "llvmpipe (LLVM 19.1.7, 256 bits)".to_owned(), version.to_owned()]
	}

	#[test]
	fn every_stage_and_the_driver_change_the_key() {
		let one = key(&driver("4.5 (Core Profile) Mesa 25.0.7"), "vs", "fs");
		assert_eq!(one, key(&driver("4.5 (Core Profile) Mesa 25.0.7"), "vs", "fs"));
		for other in [
			key(&driver("4.5 (Core Profile) Mesa 25.0.8"), "vs", "fs"),
			key(&driver("4.5 (Core Profile) Mesa 25.0.7"), "vs 2", "fs"),
			key(&driver("4.5 (Core Profile) Mesa 25.0.7"), "vs", "fs 2"),
			// The stages do not trade places.
			key(&driver("4.5 (Core Profile) Mesa 25.0.7"), "fs", "vs"),
		] {
			assert_ne!(one, other);
		}
	}

	#[test]
	fn entries_round_trip_and_empty_ones_hold_nothing() {
		assert_eq!(decode(encode(0x8740, &[1, 2, 3])), Some((0x8740, vec![1, 2, 3])));
		assert_eq!(decode(encode(1, &[])), None);
		assert_eq!(decode(vec![1, 2]), None);
	}

	fn sample_bindings() -> BindingMap {
		let mut slots = Slots::default();
		slots.add(0, 0, Class::Uniform);
		slots.add(0, 1, Class::Sampler);
		slots.add(1, 0, Class::Texture);
		slots.into_map()
	}

	#[test]
	fn translation_key_separates_variants_and_canonicalizes_overrides() {
		let src_a = SourceId::of("shader a");
		let src_b = SourceId::of("shader b");
		let es31 = Dialect {
			es:              true,
			es32:            false,
			glsl450:         false,
			draw_parameters: false,
		};
		let es32 = Dialect { es32: true, ..es31 };
		let desktop = Dialect { es: false, ..es31 };
		let desktop_dp = Dialect { draw_parameters: true, ..desktop };
		let bindings = sample_bindings();
		let mut alt_bindings = sample_bindings();
		alt_bindings.insert(ResourceBinding { group: 1, binding: 0 }, 3);

		let base = translation_key(
			src_a,
			ShaderStage::Fragment,
			"fs",
			&[("A", 1.0), ("B", 0.0)],
			es31,
			&bindings,
		);
		// Equivalent override order and shadowed earlier duplicate yield the same
		// key.
		assert_eq!(
			base,
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("B", 0.0), ("A", 2.0), ("A", 1.0)],
				es31,
				&bindings,
			)
		);

		// Changing any input produces a distinct key.
		for other in [
			translation_key(
				src_b,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				es31,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Vertex,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				es31,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs_other",
				&[("A", 1.0), ("B", 0.0)],
				es31,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 0.0), ("B", 0.0)],
				es31,
				&bindings,
			),
			translation_key(src_a, ShaderStage::Fragment, "fs", &[("A", 1.0)], es31, &bindings),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", -0.0)],
				es31,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				es32,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				desktop,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				desktop_dp,
				&bindings,
			),
			translation_key(
				src_a,
				ShaderStage::Fragment,
				"fs",
				&[("A", 1.0), ("B", 0.0)],
				es31,
				&alt_bindings,
			),
		] {
			assert_ne!(base, other);
		}
	}

	#[test]
	fn translated_stage_round_trips_and_corruption_misses() {
		let rb = |group, binding| ResourceBinding { group, binding };
		let stage = Stage {
			source:         "#version 310 es\nvoid main() {}\n".to_owned(),
			pairs:          vec![(rb(1, 0), Some(rb(0, 1))), (rb(2, 3), None)],
			first_instance: true,
		};
		let encoded = encode_stage(&stage);
		assert_eq!(decode_stage(&encoded), Some(stage.clone()));

		// Also verify first_instance = false and empty reflection pairs.
		let plain = Stage {
			source:         "#version 430 core\nvoid main() {}\n".to_owned(),
			pairs:          Vec::new(),
			first_instance: false,
		};
		assert_eq!(decode_stage(&encode_stage(&plain)), Some(plain));

		// Corrupt payloads: truncated, trailing byte, bad format, bad flags, bad
		// sampler tag, invalid UTF-8, empty source.
		assert_eq!(decode_stage(&encoded[..encoded.len() - 1]), None);
		let mut trailing = encoded.clone();
		trailing.push(0);
		assert_eq!(decode_stage(&trailing), None);

		let mut bad_format = encoded.clone();
		bad_format[0] ^= 0xff;
		assert_eq!(decode_stage(&bad_format), None);

		let mut bad_flags = encoded.clone();
		bad_flags[4] = 2;
		assert_eq!(decode_stage(&bad_flags), None);

		let mut bad_utf8 = encoded.clone();
		*bad_utf8.last_mut().unwrap() = 0xff;
		assert_eq!(decode_stage(&bad_utf8), None);

		let empty_source =
			Stage { source: String::new(), pairs: Vec::new(), first_instance: false };
		assert_eq!(decode_stage(&encode_stage(&empty_source)), None);

		// Disk round-trip and damaged-file miss through Key.
		let dir =
			std::env::temp_dir().join(format!("stencil-gl-translate-cache-{}", std::process::id()));
		let key = translation_key(
			SourceId::of("wgsl"),
			ShaderStage::Vertex,
			"vs",
			&[],
			Dialect {
				es:              true,
				es32:            false,
				glsl450:         false,
				draw_parameters: false,
			},
			&sample_bindings(),
		);
		assert_eq!(load_stage(key, &dir), None);
		key.store(&dir, &encoded);
		assert_eq!(load_stage(key, &dir), Some(stage));
		// Overwrite payload with truncated bytes under valid check.
		key.store(&dir, &encoded[..5]);
		assert_eq!(load_stage(key, &dir), None);
		let _ = std::fs::remove_dir_all(&dir);
	}
}

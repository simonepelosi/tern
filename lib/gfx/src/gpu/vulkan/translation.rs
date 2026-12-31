//! Each stage's SPIR-V ([`stage_key`]), kept between launches in the shared
//! store ([`crate::gpu::cache`]).

use std::{hash::Hasher as _, path::Path};

use naga::{ShaderStage, back::spv};
use stencil_hash::StableHasher;

use crate::gpu::{
	cache::Key,
	kept::{SourceId, effective, stage_number},
	shader::NAGA,
};

/// Bumped whenever the entries' layout, or what the Vulkan backend does to
/// naga's output (`compile_module`), changes: the writer's options and
/// naga's version ([`NAGA`]) are key inputs of their own.
const FORMAT: u32 = 2;

/// SPIR-V's magic number, the first word of every module.
const MAGIC: u32 = 0x0723_0203;

/// Words of a SPIR-V module's header, the least a module holds.
const HEADER_WORDS: usize = 5;

/// The key of the SPIR-V of `source`'s `entry` for `stage`, its overrides
/// at `constants` (a later value of a name wins), written with `options`
/// (all of them, as their `Debug` form tells them: deterministic while
/// `capabilities`, a hash set, is `None`, as the renderer leaves it).
pub fn stage_key(
	source: SourceId,
	stage: ShaderStage,
	entry: &str,
	constants: &[(&str, f64)],
	options: &spv::Options<'_>,
) -> Key {
	let (stage, constants) = (stage_number(stage), effective(constants));
	let options = format!("{options:?}");
	Key::new("spv", &(FORMAT, NAGA, source, stage, entry, constants, options))
}

/// The SPIR-V words kept in `dir` for `key`; `None` without an entry or
/// with a damaged one ([`decode`]), which the caller translates anew.
pub fn load_stage(key: Key, dir: &Path) -> Option<Vec<u32>> {
	let bytes = key.load(dir)?;
	let words = decode(&bytes);
	if words.is_none() {
		tracing::warn!(path = %key.path(dir).display(), "SPIR-V cache entry is damaged");
	}
	words
}

/// Writes `words` to `key`'s entry in `dir`, off the caller's thread.
pub fn store_stage(key: Key, dir: &Path, words: &[u32]) {
	let dir = dir.to_path_buf();
	let bytes = encode(words);
	stencil_thread::pool(stencil_thread::Qos::Background).spawn(move || {
		key.store(&dir, &bytes);
	});
}

/// A digest of a module's bytes, which an entry carries.
fn checksum(bytes: &[u8]) -> u64 {
	let mut hasher = StableHasher::with_seed(0x5350_5256);
	hasher.write(bytes);
	hasher.finish()
}

/// An entry of `words`: their count and [`checksum`], then the words, all
/// little-endian.
fn encode(words: &[u32]) -> Vec<u8> {
	let body: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
	let mut bytes = Vec::with_capacity(12 + body.len());
	bytes.extend_from_slice(&(words.len() as u32).to_le_bytes());
	bytes.extend_from_slice(&checksum(&body).to_le_bytes());
	bytes.extend_from_slice(&body);
	bytes
}

/// The words of an entry ([`encode`]): `None` unless it holds as many
/// words as it says, they match its checksum and they make at least a
/// SPIR-V header, starting with the magic number.
fn decode(bytes: &[u8]) -> Option<Vec<u32>> {
	let count = u32::from_le_bytes(*bytes.first_chunk::<4>()?) as usize;
	let sum = u64::from_le_bytes(*bytes.get(4..)?.first_chunk::<8>()?);
	let body = bytes.get(12..)?;
	if body.len() != count.checked_mul(4)? || count < HEADER_WORDS || checksum(body) != sum {
		return None;
	}
	let (words, _) = body.as_chunks::<4>();
	let words: Vec<u32> = words.iter().map(|&word| u32::from_le_bytes(word)).collect();
	(words.first() == Some(&MAGIC)).then_some(words)
}

#[cfg(test)]
mod tests {
	use naga::{
		ShaderStage,
		back::spv::{Options, WriterFlags},
	};

	use super::{MAGIC, SourceId, decode, encode, stage_key};

	#[test]
	fn every_input_of_the_writer_changes_the_stage_key() {
		let source = SourceId::of("@vertex fn vs() {}");
		let flags = WriterFlags::FORCE_POINT_SIZE;
		let key = |source, stage, entry, constants: &[(&str, f64)], version, flags| {
			let options = Options { lang_version: version, flags, ..Options::default() };
			stage_key(source, stage, entry, constants, &options)
		};
		let one = key(source, ShaderStage::Vertex, "vs", &[("A", 1.0)], (1, 6), flags);
		assert_eq!(one, key(source, ShaderStage::Vertex, "vs", &[("A", 1.0)], (1, 6), flags));
		// A later value of a name wins, and names are unordered.
		assert_eq!(
			one,
			key(source, ShaderStage::Vertex, "vs", &[("A", 2.0), ("A", 1.0)], (1, 6), flags)
		);
		assert_eq!(
			key(source, ShaderStage::Vertex, "vs", &[("A", 1.0), ("B", 0.0)], (1, 6), flags),
			key(source, ShaderStage::Vertex, "vs", &[("B", 0.0), ("A", 1.0)], (1, 6), flags)
		);
		for other in [
			key(
				SourceId::of("@vertex fn vs() { }"),
				ShaderStage::Vertex,
				"vs",
				&[("A", 1.0)],
				(1, 6),
				flags,
			),
			key(source, ShaderStage::Fragment, "vs", &[("A", 1.0)], (1, 6), flags),
			key(source, ShaderStage::Vertex, "main", &[("A", 1.0)], (1, 6), flags),
			key(source, ShaderStage::Vertex, "vs", &[("A", 0.0)], (1, 6), flags),
			key(source, ShaderStage::Vertex, "vs", &[], (1, 6), flags),
			key(source, ShaderStage::Vertex, "vs", &[("A", 1.0)], (1, 5), flags),
			key(source, ShaderStage::Vertex, "vs", &[("A", 1.0)], (1, 6), flags | WriterFlags::DEBUG),
			stage_key(source, ShaderStage::Vertex, "vs", &[("A", 1.0)], &Options {
				lang_version: (1, 6),
				flags,
				force_loop_bounding: false,
				..Options::default()
			}),
		] {
			assert_ne!(one, other);
		}
	}

	#[test]
	fn only_whole_undamaged_modules_decode() {
		let module = [MAGIC, 0x0001_0600, 0, 9, 0, 0x0003_0011, 1];
		let entry = encode(&module);
		assert_eq!(decode(&entry), Some(module.to_vec()));
		// Cut anywhere, a word short of what it says, or with a bit flipped,
		// the entry is a miss.
		for len in 0..entry.len() {
			assert_eq!(decode(&entry[..len]), None, "cut to {len} bytes");
		}
		let mut flipped = entry.clone();
		*flipped.last_mut().unwrap() ^= 1;
		assert_eq!(decode(&flipped), None);
		let mut longer = entry;
		longer.extend_from_slice(&[0; 4]);
		assert_eq!(decode(&longer), None);
		// A whole, checked entry still has to be SPIR-V.
		assert_eq!(decode(&encode(&[0; 7])), None);
		assert_eq!(decode(&encode(&[MAGIC, 0x0001_0600])), None);
	}
}

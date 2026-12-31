//! Each stage's MSL, kept between launches in the shared store
//! ([`crate::gpu::cache`]) with what else a pipeline takes from naga
//! ([`Translated`]). Metal still compiles the MSL, or finds the pipeline in
//! its archive ([`super::archive`]).

use std::{hash::Hasher as _, path::Path};

use naga::{ShaderStage, back::msl};
use stencil_hash::StableHasher;

use super::pipeline::{SizedArrays, Slots};
use crate::gpu::{
	cache::Key,
	kept::{SourceId, effective, stage_number},
	shader::NAGA,
};

/// Bumped whenever the entries' layout, or what the Metal backend takes from
/// naga (`Shader::translate`), changes: the writer's options and naga's
/// version ([`NAGA`]) are key inputs of their own.
const FORMAT: u32 = 1;

/// A stage in MSL.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Translated {
	/// The name MSL gives the entry point.
	pub(super) name:   String,
	pub(super) source: String,
	/// The runtime-sized arrays it reads.
	pub(super) sized:  Option<SizedArrays>,
}

/// The key of the MSL of `source`'s `entry` for `stage`, its overrides at
/// `constants` (a later value of a name wins), written with `options` (all
/// of them, as their `Debug` form tells them) for a layout of `slots`.
pub(super) fn key(
	source: SourceId,
	stage: ShaderStage,
	entry: &str,
	constants: &[(&str, f64)],
	slots: &Slots,
	options: &msl::Options,
) -> Key {
	let constants = effective(constants);
	let options = format!("{options:?}");
	Key::new(
		"msl",
		&(
			(FORMAT, NAGA, source, stage_number(stage), entry),
			(constants, &slots.groups, slots.sizes, options),
		),
	)
}

/// The MSL kept in `dir` for `key`; `None` without an entry or with a
/// damaged one ([`decode`]), which the caller translates anew.
pub(super) fn load(key: Key, dir: &Path) -> Option<Translated> {
	let bytes = key.load(dir)?;
	let translated = decode(&bytes);
	if translated.is_none() {
		tracing::warn!(path = %key.path(dir).display(), "MSL cache entry is damaged");
	}
	translated
}

/// Writes `translated` to `key`'s entry in `dir`, off the caller's thread.
pub(super) fn store(key: Key, dir: &Path, translated: &Translated) {
	let dir = dir.to_path_buf();
	let bytes = encode(translated);
	stencil_thread::pool(stencil_thread::Qos::Background).spawn(move || {
		key.store(&dir, &bytes);
	});
}

/// A digest of an entry's bytes, which it starts with.
fn checksum(bytes: &[u8]) -> u64 {
	let mut hasher = StableHasher::with_seed(0x4d53_4c00);
	hasher.write(bytes);
	hasher.finish()
}

/// An entry: the [`checksum`] of the rest, the number of runtime-sized
/// arrays, their sizes' slot, each array's group and entry, the length of
/// the entry point's name (little-endian), the name and the MSL.
fn encode(translated: &Translated) -> Vec<u8> {
	let Translated { name, source, sized } = translated;
	let mut bytes = vec![0; 8];
	match sized {
		Some(SizedArrays { slot, entries }) => {
			bytes.extend([entries.len() as u8, *slot]);
			bytes.extend(entries.iter().flat_map(|&(group, entry)| [group, entry]));
		},
		None => bytes.extend([0, 0]),
	}
	bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
	bytes.extend_from_slice(name.as_bytes());
	bytes.extend_from_slice(source.as_bytes());
	let sum = checksum(&bytes[8..]);
	bytes[..8].copy_from_slice(&sum.to_le_bytes());
	bytes
}

/// What [`encode`] wrote; `None` when the bytes do not match their checksum.
fn decode(bytes: &[u8]) -> Option<Translated> {
	let (sum, body) = bytes.split_first_chunk::<8>()?;
	if checksum(body) != u64::from_le_bytes(*sum) {
		return None;
	}
	let (&[arrays, slot], body) = body.split_first_chunk::<2>()?;
	let (entries, body) = body.split_at_checked(usize::from(arrays) * 2)?;
	let (len, body) = body.split_first_chunk::<4>()?;
	let (name, source) = body.split_at_checked(u32::from_le_bytes(*len) as usize)?;
	let (entries, _) = entries.as_chunks::<2>();
	Some(Translated {
		name:   str::from_utf8(name).ok()?.to_owned(),
		source: str::from_utf8(source).ok()?.to_owned(),
		sized:  (arrays > 0).then(|| SizedArrays {
			slot,
			entries: entries
				.iter()
				.map(|&[group, entry]| (group, entry))
				.collect(),
		}),
	})
}

#[cfg(test)]
mod tests {
	use super::{SizedArrays, Translated, decode, encode};

	#[test]
	fn only_whole_undamaged_entries_decode() {
		let sized = SizedArrays { slot: 3, entries: [(0, 1), (1, 0)].into() };
		for sized in [Some(sized), None] {
			let stage =
				Translated { name: "fs_".to_owned(), source: "fragment …".to_owned(), sized };
			let entry = encode(&stage);
			assert!(decode(&entry) == Some(stage));
			for len in 0..entry.len() {
				assert!(decode(&entry[..len]).is_none(), "cut to {len} bytes");
			}
			for at in 0..entry.len() {
				let mut flipped = entry.clone();
				flipped[at] ^= 1;
				assert!(decode(&flipped).is_none(), "a bit flipped in byte {at}");
			}
		}
	}
}

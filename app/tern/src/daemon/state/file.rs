//! The daemon's state on disk ([module docs](super)): a small manifest
//! (`daemon.state`, magic `TDSA`) naming live panes and layout metadata, paired
//! with one incremental, zstd-compressed append-only shard (`TDP1`) per pane in
//! [`panes_dir`] (`panes/` beside `daemon.state`, else `<name>.panes/`).
//!
//! Sharding by pane isolates every save to the panes that actually changed:
//! - A layout-only save writes only the ~20 KiB manifest and touches zero pane
//!   shards.
//! - A pane autosave updates only dirty panes' shards and skips the manifest
//!   entirely when metadata is unchanged.
//! - Idle panes are never read, hashed, copied, or compacted, and their screens
//!   leave memory once their comparison buffer ages out of [`CUT_CACHE_CAP`].
//! - Closed panes reclaim disk space immediately via file removal.
//!
//! Inside each pane's `TDP1` shard, a save appends only the chunks the shard
//! lacks, then a compact binary record and its 16-byte trailer: record length
//! (`u32` LE), xxh3-64 checksum (`u64` LE), and `TDP1`. A crash mid-append
//! leaves the previous valid record intact. Each chunk is a content-defined
//! piece of the pane's screen ([`cut_screen`]), its scrollback tail, or a cold
//! scrollback page ([`stencil_term::split_history`]); screen pieces and
//! scrollback tails are zstd-compressed when compression shrinks them, while
//! already-deflated cold pages stay raw. Each open shard remembers how it last
//! cut its pane ([`Cut`]), so the next save skips unchanged pieces via `memcmp`
//! even across scattered edits (such as ticking `elapsed` nodes) and resyncs
//! after insertions or deletions. Once dead bytes in a shard pass its live
//! bytes by [`PANE_SLACK`], the shard compacts by copying its
//! already-compressed live chunks from disk into a fresh file and atomically
//! renaming it—touching no other pane and re-hashing or re-compressing nothing
//! unchanged.
//!
//! [`read`] also reads legacy monolithic `TDS9` logs and whole-file
//! `TDS8`/`TDS7` states so upgrades restore cleanly.

use std::{
	fs::{File, OpenOptions},
	io::{self, Write as _},
	path::{Path, PathBuf},
};

use bytes::Bytes;
use prost::Message as _;
use stencil_hash::{HashMap, HashSet};
use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use crate::{
	daemon::{
		state::PaneBulk,
		wire::{DecodeError, State},
	},
	pb::daemon as pb,
};

/// Sharded manifest magic (`daemon.state`).
const MANIFEST_MAGIC: &[u8; 4] = b"TDSA";
/// Legacy monolithic append-only state log magic (read-only for upgrades).
const LEGACY_LOG_MAGIC: &[u8; 4] = b"TDS9";
/// Per-pane incremental shard log magic (`panes/<id>`).
const SHARD_MAGIC: &[u8; 4] = b"TDP1";
/// A record trailer's bytes: record length (`u32`), xxh3-64 checksum (`u64`),
/// and its 4-byte magic.
const TRAILER: usize = 4 + 8 + 4;
/// Bytes no save uses that a single pane shard may hold past those its last
/// save uses before the next save compacts that shard.
const PANE_SLACK: u64 = 1 << 20;
/// Cap on cached comparison bytes (`Cut.screen` + `Cut.history`) kept in memory
/// across all open shards; least-recently-updated shards drop their comparison
/// bytes while retaining their chunk index.
const CUT_CACHE_CAP: usize = 32 << 20;
/// Least bytes in a piece of a screen ([`cut_screen`]) but its last.
const PIECE_MIN: usize = 2 << 10;
/// Most bytes in a piece of a screen.
const PIECE_MAX: usize = 64 << 10;
/// The bits of the rolling hash that cut a piece where all of them are zero:
/// 12, so a piece runs about 4 KiB past [`PIECE_MIN`].
const PIECE_CUT: u64 = !(u64::MAX >> 12);
/// Zstd compression level for screen pieces and scrollback tails (fastest).
const ZSTD_LEVEL: i32 = 1;
/// Skip zstd on tiny chunks where frame headers cannot pay off.
const COMPRESS_MIN: usize = 64;
/// Minimum bytes saved before storing a chunk compressed instead of raw.
const COMPRESS_SAVINGS: usize = 16;
/// Upper bound on any single decompressed chunk (guards against corrupt
/// headers).
const MAX_CHUNK_RAW: usize = 64 << 20;
/// Bytes compared per block in [`common_suffix`].
const BLOCK: usize = 256;
/// The rolling hash's value for each byte: splitmix64's sequence, fixed, so
/// every build cuts the same bytes in the same places.
const GEAR: [u64; 256] = gear();

/// Per-pane shard directory for the state file at `path`: `panes/` beside
/// `daemon.state` in the state directory, else `<name>.panes/` beside the state
/// file (matching `buffers` and `resume`).
pub(super) fn panes_dir(path: &Path) -> PathBuf {
	if path.file_name().is_some_and(|name| name == super::FILE) {
		path.with_file_name("panes")
	} else {
		path.with_extension("panes")
	}
}

/// The sharded state store at a path, as the daemon's writer thread saves to
/// it.
pub(super) struct Log<'a> {
	/// The manifest file (`daemon.state` or `<socket>.state`).
	path:         &'a Path,
	/// Per-pane shard directory (`panes/` or `<name>.panes/`).
	dir:          PathBuf,
	/// Open per-pane shards, keyed by pane id.
	shards:       HashMap<u64, Shard>,
	/// `(byte_len, xxh3_64)` of the last manifest written to `path`.
	manifest_sig: Option<(usize, u64)>,
	/// Live pane ids written in the last manifest, for O(panes) orphan removal.
	last_live:    HashSet<u64>,
	/// Whether [`Self::prune_removed`] has swept `dir` once on disk.
	pruned_disk:  bool,
	/// Monotonic counter for LRU eviction of [`Cut`] comparison buffers.
	tick:         u64,
	/// Reusable zstd encoder shared across shards.
	codec:        Codec,
}

impl<'a> Log<'a> {
	/// A sharded store saving to `path` and its companion [`panes_dir`].
	pub(super) fn new(path: &'a Path) -> Self {
		Self {
			path,
			dir: panes_dir(path),
			shards: HashMap::default(),
			manifest_sig: None,
			last_live: HashSet::default(),
			pruned_disk: false,
			tick: 0,
			codec: Codec::new(),
		}
	}

	/// Reads pane `id`'s saved `(screen, history)` from its shard on disk, if
	/// present and valid (used only when [`super::STATE_CAP`] needs to trim an
	/// idle pane's scrollback).
	pub(super) fn read_pane(&self, id: u64) -> Option<(Bytes, Bytes)> {
		let mut decompressor = zstd::bulk::Decompressor::new().ok();
		let mut scratch = Vec::new();
		read_shard(&self.dir.join(id.to_string()), decompressor.as_mut(), &mut scratch)
			.ok()
			.flatten()
	}

	/// Saves a complete `state` (every pane whose bytes differ from its open
	/// shard, plus the manifest if changed); returns total bytes written.
	///
	/// # Errors
	/// When a shard or the manifest cannot be written.
	#[cfg(test)]
	pub(super) fn save(&mut self, state: &State) -> io::Result<usize> {
		let mut written = 0;
		for pane in &state.panes {
			written += self.save_pane(pane.pane, &pane.screen, &pane.history)?;
		}
		written += self.write_manifest(state)?;
		self.prune_removed(&state.panes);
		self.evict_cuts();
		Ok(written)
	}

	/// Saves only the panes in `dirty`, updates the manifest when metadata
	/// changed, and removes shards for panes no longer in `manifest`; returns
	/// total bytes written.
	///
	/// # Errors
	/// When a dirty shard or the manifest cannot be written.
	pub(super) fn save_delta(
		&mut self,
		manifest: &State,
		dirty: &HashMap<u64, PaneBulk>,
	) -> io::Result<usize> {
		let mut written = 0;
		for pane in &manifest.panes {
			if let Some(bulk) = dirty.get(&pane.pane) {
				written += self.save_pane(bulk.pane, &bulk.screen, &bulk.history)?;
			}
		}
		written += self.write_manifest(manifest)?;
		self.prune_removed(&manifest.panes);
		self.evict_cuts();
		Ok(written)
	}

	/// Updates pane `id`'s shard, returning bytes written (zero when unchanged).
	fn save_pane(&mut self, id: u64, screen: &Bytes, history: &Bytes) -> io::Result<usize> {
		self.tick += 1;
		let path = self.dir.join(id.to_string());
		if let Some(mut shard) = self.shards.remove(&id) {
			if !shard.open.stale() && shard.open.unchanged(screen, history) {
				self.shards.insert(id, shard);
				return Ok(0);
			}
			let result = if shard.open.stale() {
				shard.open.compact(&path, screen, history, &mut self.codec)
			} else {
				shard.open.append(screen, history, &mut self.codec)
			};
			match result {
				Ok(written) => {
					shard.touched = self.tick;
					self.shards.insert(id, shard);
					Ok(written)
				},
				Err(error) => Err(error),
			}
		} else {
			let (open, written) = ShardOpen::create(&path, screen, history, &mut self.codec)?;
			self.shards.insert(id, Shard { open, touched: self.tick });
			Ok(written)
		}
	}

	/// Atomically replaces the manifest file when its encoded bytes changed.
	fn write_manifest(&mut self, state: &State) -> io::Result<usize> {
		let (bytes, sum) = encode_manifest(state);
		let sig = (bytes.len(), sum);
		if self.manifest_sig == Some(sig) {
			return Ok(0);
		}
		super::write(self.path, &bytes)?;
		self.manifest_sig = Some(sig);
		Ok(bytes.len())
	}

	/// Removes shards (in memory and on disk) for panes no longer in `panes`.
	/// Runs after the manifest has been atomically renamed so a crash before the
	/// rename never loses a pane still referenced by the previous manifest.
	fn prune_removed(&mut self, panes: &[crate::daemon::wire::PaneState]) {
		let live: HashSet<u64> = panes.iter().map(|pane| pane.pane).collect();
		self.shards.retain(|id, _| live.contains(id));
		if !self.pruned_disk {
			if let Ok(entries) = std::fs::read_dir(&self.dir) {
				for entry in entries.flatten() {
					let keep = entry
						.file_name()
						.to_str()
						.and_then(|name| name.parse::<u64>().ok())
						.is_some_and(|id| live.contains(&id));
					if !keep {
						let _ = std::fs::remove_file(entry.path());
					}
				}
			}
			self.pruned_disk = true;
		} else {
			for &id in &self.last_live {
				if !live.contains(&id) {
					let _ = std::fs::remove_file(self.dir.join(id.to_string()));
				}
			}
		}
		self.last_live = live;
	}

	/// Releases all cached [`Cut`] comparison buffers and shrinks the zstd
	/// scratch buffer after an idle period (shard chunk indices stay intact so
	/// the next save still deduplicates against on-disk chunks).
	pub(super) fn trim_idle(&mut self) {
		self.evict_cuts_to(0);
		self.codec.shrink();
	}

	/// Drops the oldest [`Cut`] comparison buffers until cached bytes across all
	/// open shards are at or below [`CUT_CACHE_CAP`].
	fn evict_cuts(&mut self) {
		self.evict_cuts_to(CUT_CACHE_CAP);
	}

	/// Drops least-recently-updated [`Cut`] buffers down to `cap` bytes.
	fn evict_cuts_to(&mut self, cap: usize) {
		let mut total: usize = self.shards.values().map(Shard::cut_bytes).sum();
		if total <= cap {
			return;
		}
		let mut order: Vec<(u64, u64, usize)> = self
			.shards
			.iter()
			.filter_map(|(&id, shard)| {
				let bytes = shard.cut_bytes();
				(bytes > 0).then_some((shard.touched, id, bytes))
			})
			.collect();
		order.sort_unstable_by_key(|&(touched, ..)| touched);
		for (_, id, bytes) in order {
			if total <= cap {
				break;
			}
			if let Some(shard) = self.shards.get_mut(&id) {
				shard.open.cut = None;
				total -= bytes;
			}
		}
	}
}

/// An open pane shard tracked by [`Log`] with its LRU save tick.
struct Shard {
	open:    ShardOpen,
	touched: u64,
}

impl Shard {
	/// Bytes pinned by this shard's cached comparison buffer.
	const fn cut_bytes(&self) -> usize {
		match &self.open.cut {
			Some(cut) => cut.screen.len() + cut.history.len(),
			None => 0,
		}
	}
}

/// One pane's shard file open for appending, with what its last record uses.
struct ShardOpen {
	/// Append handle to `panes/<id>`.
	file:   File,
	/// Current byte length on disk.
	len:    u64,
	/// Chunks used by the last record, keyed by uncompressed bytes' xxh3-128.
	chunks: HashMap<u128, StoredChunk>,
	/// On-disk bytes of `chunks`.
	live:   u64,
	/// Checksum of the last record written to `file`.
	sum:    u64,
	/// Cached piece layout and comparison bytes (`None` after LRU eviction).
	cut:    Option<Cut>,
}

impl ShardOpen {
	/// Writes a fresh `TDP1` shard at `path` and opens it for appending.
	fn create(
		path: &Path,
		screen: &Bytes,
		history: &Bytes,
		codec: &mut Codec,
	) -> io::Result<(Self, usize)> {
		let mut out = SHARD_MAGIC.to_vec();
		let empty = HashMap::default();
		let laid = lay_out_pane(screen, history, 0, &empty, None, &mut out, codec);
		let sum = append_record(&laid.cut, &mut out);
		super::write(path, &out)?;
		let file = OpenOptions::new().append(true).open(path)?;
		let open = Self {
			file,
			len: out.len() as u64,
			chunks: laid.chunks,
			live: laid.live,
			sum,
			cut: Some(laid.cut),
		};
		Ok((open, out.len()))
	}

	/// Whether dead bytes in this shard have passed live bytes by
	/// [`PANE_SLACK`].
	const fn stale(&self) -> bool {
		self.len.saturating_sub(self.live) > self.live.saturating_add(PANE_SLACK)
	}

	/// Fast check against the cached comparison bytes (`false` when evicted).
	fn unchanged(&self, screen: &[u8], history: &[u8]) -> bool {
		self
			.cut
			.as_ref()
			.is_some_and(|cut| same(&cut.screen, screen) && same(&cut.history, history))
	}

	/// Appends only the chunks `screen`/`history` need that this shard lacks,
	/// plus the new record and trailer; returns bytes appended (zero if equal).
	fn append(&mut self, screen: &Bytes, history: &Bytes, codec: &mut Codec) -> io::Result<usize> {
		let mut out = Vec::new();
		let laid =
			lay_out_pane(screen, history, self.len, &self.chunks, self.cut.as_ref(), &mut out, codec);
		let fresh = out.len();
		let sum = append_record(&laid.cut, &mut out);
		if fresh == 0 && sum == self.sum {
			self.chunks = laid.chunks;
			self.live = laid.live;
			self.cut = Some(laid.cut);
			return Ok(0);
		}
		self.file.write_all(&out)?;
		self.file.sync_data()?;
		self.len += out.len() as u64;
		self.chunks = laid.chunks;
		self.live = laid.live;
		self.sum = sum;
		self.cut = Some(laid.cut);
		Ok(out.len())
	}

	/// Rewrites this shard atomically with only its live chunks, copying
	/// already-stored compressed chunks directly from disk without re-hashing
	/// or re-compressing unchanged pieces.
	fn compact(
		&mut self,
		path: &Path,
		screen: &Bytes,
		history: &Bytes,
		codec: &mut Codec,
	) -> io::Result<usize> {
		let Ok(old_file) = std::fs::read(path) else {
			let (open, written) = Self::create(path, screen, history, codec)?;
			*self = open;
			return Ok(written);
		};
		if (old_file.len() as u64) < self.len {
			let (open, written) = Self::create(path, screen, history, codec)?;
			*self = open;
			return Ok(written);
		}
		let mut fresh = Vec::new();
		let mut laid = lay_out_pane(
			screen,
			history,
			self.len,
			&self.chunks,
			self.cut.as_ref(),
			&mut fresh,
			codec,
		);
		let mut compact = Vec::with_capacity(
			SHARD_MAGIC.len() + laid.live as usize + record_len(&laid.cut) + TRAILER,
		);
		compact.extend_from_slice(SHARD_MAGIC);
		let mut remap: HashMap<u128, StoredChunk> = HashMap::default();
		let old_len = self.len;
		let mut copy = |keyed: &mut Keyed| -> Option<()> {
			if keyed.chunk.len == 0 {
				return Some(());
			}
			if let Some(&mapped) = remap.get(&keyed.key) {
				keyed.chunk = mapped;
				return Some(());
			}
			let len = keyed.chunk.len as usize;
			let bytes = if keyed.chunk.at < old_len {
				let at = usize::try_from(keyed.chunk.at).ok()?;
				old_file.get(at..at.checked_add(len)?)?
			} else {
				let at = usize::try_from(keyed.chunk.at - old_len).ok()?;
				fresh.get(at..at.checked_add(len)?)?
			};
			let new_at = compact.len() as u64;
			compact.extend_from_slice(bytes);
			let mapped =
				StoredChunk { at: new_at, len: keyed.chunk.len, raw_len: keyed.chunk.raw_len };
			remap.insert(keyed.key, mapped);
			keyed.chunk = mapped;
			Some(())
		};
		let copied = laid
			.cut
			.pieces
			.iter_mut()
			.all(|p| copy(&mut p.chunk).is_some())
			&& copy(&mut laid.cut.history_rest).is_some()
			&& laid
				.cut
				.pages
				.iter_mut()
				.all(|p| copy(&mut p.chunk).is_some());
		if !copied {
			let (open, written) = Self::create(path, screen, history, codec)?;
			*self = open;
			return Ok(written);
		}
		let live: u64 = remap.values().map(|chunk| u64::from(chunk.len)).sum();
		let sum = append_record(&laid.cut, &mut compact);
		super::write(path, &compact)?;
		self.file = OpenOptions::new().append(true).open(path)?;
		self.len = compact.len() as u64;
		self.chunks = remap;
		self.live = live;
		self.sum = sum;
		self.cut = Some(laid.cut);
		Ok(compact.len())
	}
}

/// Output of [`lay_out_pane`].
struct LaidPane {
	chunks: HashMap<u128, StoredChunk>,
	live:   u64,
	cut:    Cut,
}

/// A pane's screen and scrollback as a shard record cut them into chunks,
/// reused by the next save for unchanged bytes.
struct Cut {
	/// Screen bytes held to compare the next save against (also keeping their
	/// address valid so pointer equality is sound).
	screen:       Bytes,
	/// Screen pieces ([`cut_screen`]), in order.
	pieces:       Vec<Piece>,
	/// Scrollback bytes, held likewise.
	history:      Bytes,
	/// Scrollback tail (`HistoryParts::rest`) chunk.
	history_rest: Keyed,
	/// Cold scrollback pages, oldest first.
	pages:        Vec<Page>,
}

/// A chunk descriptor stored inside a `TDP1` shard record (16 bytes LE).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StoredChunk {
	/// Byte offset in the shard file.
	at:      u64,
	/// Bytes stored on disk at `at`.
	len:     u32,
	/// Uncompressed length when zstd-compressed; `0` when stored raw.
	raw_len: u32,
}

impl StoredChunk {
	/// Encoded size of one descriptor.
	const BYTES: usize = 16;

	/// Appends this descriptor in little-endian order to `out`.
	fn encode(self, out: &mut Vec<u8>) {
		out.extend_from_slice(&self.at.to_le_bytes());
		out.extend_from_slice(&self.len.to_le_bytes());
		out.extend_from_slice(&self.raw_len.to_le_bytes());
	}

	/// Reads one descriptor from the front of `buf`.
	fn decode(buf: &mut &[u8]) -> Option<Self> {
		let (chunk, rest) = buf.split_first_chunk::<{ Self::BYTES }>()?;
		*buf = rest;
		let (at, tail) = chunk.split_first_chunk::<8>()?;
		let (len, tail) = tail.split_first_chunk::<4>()?;
		let (raw_len, _) = tail.split_first_chunk::<4>()?;
		Some(Self {
			at:      u64::from_le_bytes(*at),
			len:     u32::from_le_bytes(*len),
			raw_len: u32::from_le_bytes(*raw_len),
		})
	}
}

/// A stored chunk paired with its uncompressed bytes' xxh3-128 key.
#[derive(Clone, Copy, Default)]
struct Keyed {
	key:   u128,
	chunk: StoredChunk,
}

/// One piece of a screen: where it ends in the screen, its 8-byte prefix for
/// fast boundary resync, and its stored chunk.
#[derive(Clone, Copy)]
struct Piece {
	end:   usize,
	head:  u64,
	chunk: Keyed,
}

/// One cold scrollback page: its byte span in [`Cut::history`] and its chunk.
#[derive(Clone, Copy)]
struct Page {
	start: usize,
	end:   usize,
	chunk: Keyed,
}

/// Reusable zstd encoder and scratch buffer shared across shard writes.
struct Codec {
	compressor: Option<zstd::bulk::Compressor<'static>>,
	scratch:    Vec<u8>,
}

impl Codec {
	/// Builds a level-[`ZSTD_LEVEL`] encoder; falls back to raw storage if init
	/// fails.
	fn new() -> Self {
		Self { compressor: zstd::bulk::Compressor::new(ZSTD_LEVEL).ok(), scratch: Vec::new() }
	}

	/// Compresses `bytes` into `self.scratch`, returning the compressed slice
	/// only when it saves at least [`COMPRESS_SAVINGS`] bytes.
	fn compress(&mut self, bytes: &[u8]) -> Option<&[u8]> {
		if bytes.len() < COMPRESS_MIN {
			return None;
		}
		let compressor = self.compressor.as_mut()?;
		self.scratch.clear();
		self
			.scratch
			.reserve(zstd::zstd_safe::compress_bound(bytes.len()));
		let n = compressor
			.compress_to_buffer(bytes, &mut self.scratch)
			.ok()?;
		(n.saturating_add(COMPRESS_SAVINGS) <= bytes.len()).then(|| &self.scratch[..n])
	}

	/// Frees oversized scratch allocation once the writer goes idle.
	fn shrink(&mut self) {
		if self.scratch.capacity() > 64 << 10 {
			self.scratch = Vec::new();
		}
	}
}

/// Content-addressed chunk table for one pane save, appending missing chunks to
/// `out` (which goes at `base` in the shard file).
struct Chunks<'a> {
	base:  u64,
	known: &'a HashMap<u128, StoredChunk>,
	out:   &'a mut Vec<u8>,
	used:  HashMap<u128, StoredChunk>,
	codec: &'a mut Codec,
}

impl Chunks<'_> {
	/// Returns the stored chunk for `bytes`, reusing the shard's existing copy
	/// if present or appending (optionally zstd-compressed) to `out`.
	fn put(&mut self, bytes: &[u8], compress: bool) -> Keyed {
		if bytes.is_empty() {
			return Keyed::default();
		}
		let Self { base, known, out, used, codec } = self;
		let key = xxh3_128(bytes);
		let chunk = *used.entry(key).or_insert_with(|| {
			known.get(&key).copied().unwrap_or_else(|| {
				let at = *base + out.len() as u64;
				if compress
					&& let Some(compressed) = codec.compress(bytes)
					&& let (Ok(len), Ok(raw_len)) =
						(u32::try_from(compressed.len()), u32::try_from(bytes.len()))
				{
					out.extend_from_slice(compressed);
					return StoredChunk { at, len, raw_len };
				}
				out.extend_from_slice(bytes);
				StoredChunk { at, len: bytes.len() as u32, raw_len: 0 }
			})
		});
		Keyed { key, chunk }
	}

	/// Records reuse of a chunk already present in the shard's previous record.
	fn keep(&mut self, chunk: Keyed) {
		if chunk.chunk.len > 0 {
			self.used.entry(chunk.key).or_insert(chunk.chunk);
		}
	}
}

/// Cuts `screen` and `history` into chunks, appending only those `known` lacks
/// to `out` (at shard offset `base`).
fn lay_out_pane(
	screen: &Bytes,
	history: &Bytes,
	base: u64,
	known: &HashMap<u128, StoredChunk>,
	old: Option<&Cut>,
	out: &mut Vec<u8>,
	codec: &mut Codec,
) -> LaidPane {
	let mut chunks = Chunks { base, known, out, used: HashMap::default(), codec };
	let pieces = cut_screen(screen, old, &mut chunks);
	let (history_rest, pages) = cut_history(history, old, &mut chunks);
	let used = chunks.used;
	let live = used.values().map(|chunk| u64::from(chunk.len)).sum();
	let cut = Cut { screen: screen.clone(), pieces, history: history.clone(), history_rest, pages };
	LaidPane { chunks: used, live, cut }
}

/// Cuts `history` into its tail (`rest`) and cold pages, reusing `old`'s chunks
/// wherever the scrollback or individual cold pages are unchanged.
fn cut_history(history: &Bytes, old: Option<&Cut>, chunks: &mut Chunks) -> (Keyed, Vec<Page>) {
	if let Some(old) = old.filter(|old| same(&old.history, history)) {
		chunks.keep(old.history_rest);
		for page in &old.pages {
			chunks.keep(page.chunk);
		}
		return (old.history_rest, old.pages.clone());
	}
	if history.is_empty() {
		return (Keyed::default(), Vec::new());
	}
	let parts = stencil_term::split_history(history);
	let history_rest = chunks.put(&parts.rest, true);
	let (old_hist, old_pages) =
		old.map_or((&[][..], &[][..]), |old| (&old.history[..], &old.pages[..]));
	let mut pages = Vec::with_capacity(parts.pages.len());
	let mut old_i = 0;
	for page in parts.pages {
		let range = history.subslice_range(page);
		let (start, end) = range.map_or((0, 0), |r| (r.start, r.end));
		let reused = if pages.is_empty() {
			old_pages
				.iter()
				.position(|prev| old_hist.get(prev.start..prev.end) == Some(page))
				.map(|i| {
					old_i = i + 1;
					old_pages[i].chunk
				})
		} else {
			old_pages
				.get(old_i)
				.filter(|prev| old_hist.get(prev.start..prev.end) == Some(page))
				.map(|prev| {
					old_i += 1;
					prev.chunk
				})
		};
		let chunk = match reused {
			Some(chunk) => {
				chunks.keep(chunk);
				chunk
			},
			// Cold pages are already deflated by `stencil_term::Scrollback`.
			None => chunks.put(page, false),
		};
		pages.push(Page { start, end, chunk });
	}
	(history_rest, pages)
}

/// `screen` in pieces cut where its content says ([`piece_end`]), each a chunk.
/// An edit or a shift (a number growing a digit) changes only the pieces around
/// it; the rest keep their bytes, and so the chunks a save before wrote.
///
/// Reuses pieces from `old` wherever bytes at the tracked offset (or at a
/// nearby shifted boundary, or in the shared tail) match byte-for-byte: a cut
/// depends only on bytes from its piece's start, so matching bytes yield the
/// exact same cut and hash without rolling-hashing, hashing, or compressing
/// them again.
fn cut_screen(screen: &[u8], old: Option<&Cut>, chunks: &mut Chunks) -> Vec<Piece> {
	let Some(old) = old else {
		let mut pieces = Vec::new();
		let mut at = 0;
		while at < screen.len() {
			let end = at + piece_end(&screen[at..]);
			let bytes = &screen[at..end];
			pieces.push(Piece { end, head: head_of(bytes), chunk: chunks.put(bytes, true) });
			at = end;
		}
		return pieces;
	};
	if same(&old.screen, screen) {
		for &piece in &old.pieces {
			chunks.keep(piece.chunk);
		}
		return old.pieces.clone();
	}
	let old_bytes = &old.screen[..];
	let old_pieces = &old.pieces[..];
	let mut pieces = Vec::with_capacity(old_pieces.len());
	let mut at = 0;
	let mut delta: isize = 0;
	let mut old_i = 0;
	let mut suffix: Option<usize> = None;

	while at < screen.len() {
		// 1. Check the old piece at the tracked offset `at - delta`.
		if let Some(old_at) = delta.checked_neg().and_then(|d| at.checked_add_signed(d))
			&& old_at < old_bytes.len()
		{
			while old_i < old_pieces.len() && piece_start(old_pieces, old_i) < old_at {
				old_i += 1;
			}
			while old_i > 0 && piece_start(old_pieces, old_i - 1) >= old_at {
				old_i -= 1;
			}
			if old_i < old_pieces.len()
				&& piece_start(old_pieces, old_i) == old_at
				&& let Some(reused) = try_reuse(old_bytes, old_pieces, old_i, screen, at)
			{
				chunks.keep(reused.chunk);
				pieces.push(reused);
				at = reused.end;
				old_i += 1;
				continue;
			}
		}

		// 2. After an insertion/deletion shifted boundaries, probe nearby old
		// pieces by their 8-byte prefix to re-lock `delta`.
		let head = head_of(&screen[at..]);
		let lo = old_i.saturating_sub(8);
		let hi = (old_i + 32).min(old_pieces.len());
		let mut resynced = false;
		for (offset, &candidate) in old_pieces[lo..hi].iter().enumerate() {
			let j = lo + offset;
			if candidate.head == head
				&& let Some(reused) = try_reuse(old_bytes, old_pieces, j, screen, at)
			{
				delta = at as isize - piece_start(old_pieces, j) as isize;
				chunks.keep(reused.chunk);
				pieces.push(reused);
				at = reused.end;
				old_i = j + 1;
				resynced = true;
				break;
			}
		}
		if resynced {
			continue;
		}

		// 3. After a large insertion/deletion beyond the nearby window, jump to
		// the shared tail once cuts re-align with an old piece boundary.
		let tail = *suffix.get_or_insert_with(|| common_suffix(old_bytes, screen));
		if screen.len() - at <= tail {
			let from = old_bytes.len() - (screen.len() - at);
			let next = match from {
				0 => Some(0),
				_ => old_pieces
					.binary_search_by_key(&from, |piece| piece.end)
					.ok()
					.map(|i| i + 1),
			};
			if let Some(next) = next {
				for &piece in &old_pieces[next..] {
					chunks.keep(piece.chunk);
					pieces.push(Piece { end: piece.end - from + at, ..piece });
				}
				break;
			}
		}

		// 4. Bytes here changed: cut, hash, and compress one fresh piece.
		let end = at + piece_end(&screen[at..]);
		let bytes = &screen[at..end];
		pieces.push(Piece { end, head: head_of(bytes), chunk: chunks.put(bytes, true) });
		at = end;
	}
	pieces
}

/// Start offset of `pieces[idx]` in its screen.
const fn piece_start(pieces: &[Piece], idx: usize) -> usize {
	if idx == 0 { 0 } else { pieces[idx - 1].end }
}

/// Reuses `old_pieces[idx]` at `at` in `screen` when its bytes match verbatim
/// and its cut was not caused by EOF on a shorter screen.
fn try_reuse(
	old: &[u8],
	old_pieces: &[Piece],
	idx: usize,
	screen: &[u8],
	at: usize,
) -> Option<Piece> {
	let piece = old_pieces[idx];
	let start = piece_start(old_pieces, idx);
	let plen = piece.end - start;
	let new_end = at.checked_add(plen)?;
	if piece.end == old.len() && new_end != screen.len() {
		return None;
	}
	(screen.get(at..new_end) == Some(&old[start..piece.end]))
		.then_some(Piece { end: new_end, ..piece })
}

/// First 8 bytes of `bytes` as a native-endian word (zero-padded if shorter).
fn head_of(bytes: &[u8]) -> u64 {
	if let Some(chunk) = bytes.first_chunk::<8>() {
		u64::from_ne_bytes(*chunk)
	} else {
		let mut buf = [0_u8; 8];
		buf[..bytes.len()].copy_from_slice(bytes);
		u64::from_ne_bytes(buf)
	}
}

/// How many bytes `a` and `b` end with alike.
fn common_suffix(a: &[u8], b: &[u8]) -> usize {
	let len = a.len().min(b.len());
	let (a, b) = (&a[a.len() - len..], &b[b.len() - len..]);
	if a.as_ptr() == b.as_ptr() {
		return len;
	}
	let blocks = a
		.rchunks(BLOCK)
		.zip(b.rchunks(BLOCK))
		.take_while(|(a, b)| a == b)
		.count();
	let at = len - (blocks * BLOCK).min(len);
	len - at
		+ a[..at]
			.iter()
			.rev()
			.zip(b[..at].iter().rev())
			.take_while(|(a, b)| a == b)
			.count()
}

/// Whether `a` and `b` hold the same bytes; O(1) when backed by identical
/// memory.
fn same(a: &[u8], b: &[u8]) -> bool {
	(a.as_ptr() == b.as_ptr() && a.len() == b.len()) || a == b
}

/// Where the first of `bytes`' pieces ([`cut_screen`]) ends: after the first
/// point past [`PIECE_MIN`] where a hash of the 64 bytes before it has the
/// [`PIECE_CUT`] bits clear, else at [`PIECE_MAX`] or their end.
fn piece_end(bytes: &[u8]) -> usize {
	let most = bytes.len().min(PIECE_MAX);
	if most <= PIECE_MIN {
		return most;
	}
	// The hash holds the last 64 bytes: start it that far before the first
	// point it may cut at.
	let mut hash = 0_u64;
	for (i, &byte) in bytes.iter().enumerate().take(most).skip(PIECE_MIN - 64) {
		hash = (hash << 1).wrapping_add(GEAR[usize::from(byte)]);
		if i >= PIECE_MIN && hash & PIECE_CUT == 0 {
			return i + 1;
		}
	}
	most
}

/// [`GEAR`]: the first 256 outputs of splitmix64 from zero.
const fn gear() -> [u64; 256] {
	let mut table = [0; 256];
	let mut x = 0_u64;
	let mut i = 0;
	while i < table.len() {
		x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut z = x;
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		table[i] = z ^ (z >> 31);
		i += 1;
	}
	table
}

/// Encoded byte length of `cut`'s shard record body (excluding trailer).
const fn record_len(cut: &Cut) -> usize {
	4 + cut.pieces.len() * StoredChunk::BYTES
		+ StoredChunk::BYTES
		+ 4
		+ cut.pages.len() * StoredChunk::BYTES
}

/// Appends `cut`'s binary record and 16-byte `TDP1` trailer to `out`; returns
/// the record's xxh3-64 checksum.
fn append_record(cut: &Cut, out: &mut Vec<u8>) -> u64 {
	let start = out.len();
	out.reserve(record_len(cut) + TRAILER);
	out.extend_from_slice(&(cut.pieces.len() as u32).to_le_bytes());
	for piece in &cut.pieces {
		piece.chunk.chunk.encode(out);
	}
	cut.history_rest.chunk.encode(out);
	out.extend_from_slice(&(cut.pages.len() as u32).to_le_bytes());
	for page in &cut.pages {
		page.chunk.chunk.encode(out);
	}
	let record = &out[start..];
	let len = record.len() as u32;
	let sum = xxh3_64(record);
	out.extend_from_slice(&len.to_le_bytes());
	out.extend_from_slice(&sum.to_le_bytes());
	out.extend_from_slice(SHARD_MAGIC);
	sum
}

/// Encodes `state` as a metadata-only `TDSA` manifest (clearing `screen` and
/// `history` on the wire copy) plus its payload checksum.
fn encode_manifest(state: &State) -> (Vec<u8>, u64) {
	let mut stored = pb::State::from(state);
	for pane in &mut stored.panes {
		pane.screen = Bytes::new();
		pane.history = Bytes::new();
	}
	let payload = stored.encode_to_vec();
	let sum = xxh3_64(&payload);
	let mut out = Vec::with_capacity(MANIFEST_MAGIC.len() + payload.len() + 8);
	out.extend_from_slice(MANIFEST_MAGIC);
	out.extend_from_slice(&payload);
	out.extend_from_slice(&sum.to_le_bytes());
	(out, sum)
}

/// Decodes a `TDSA` manifest file into a [`State`] (with empty pane screens and
/// histories, ready to populate from [`panes_dir`]).
fn decode_manifest(bytes: &[u8]) -> Result<State, DecodeError> {
	let body = bytes
		.strip_prefix(MANIFEST_MAGIC)
		.ok_or(DecodeError::Malformed)?;
	if body.len() < 8 {
		return Err(DecodeError::Malformed);
	}
	let (payload, sum) = body.split_at(body.len() - 8);
	let sum = sum.first_chunk::<8>().ok_or(DecodeError::Malformed)?;
	if xxh3_64(payload) != u64::from_le_bytes(*sum) {
		return Err(DecodeError::Malformed);
	}
	let state = pb::State::decode(payload).map_err(|_| DecodeError::Malformed)?;
	State::try_from(state)
}

/// Reads the daemon state at `path`, supporting the sharded `TDSA` format as
/// well as legacy monolithic `TDS9` logs and whole `TDS8`/`TDS7` files.
///
/// # Errors
/// When `path` cannot be read or holds no valid state
/// ([`io::ErrorKind::InvalidData`]).
pub(super) fn read(path: &Path) -> io::Result<State> {
	let bytes = Bytes::from(std::fs::read(path)?);
	if bytes.starts_with(MANIFEST_MAGIC) {
		let mut state = decode_manifest(&bytes)
			.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
		let dir = panes_dir(path);
		let mut decompressor = zstd::bulk::Decompressor::new().ok();
		let mut scratch = Vec::new();
		for pane in &mut state.panes {
			match read_shard(&dir.join(pane.pane.to_string()), decompressor.as_mut(), &mut scratch) {
				Ok(Some((screen, history))) => {
					pane.screen = screen;
					pane.history = history;
				},
				Ok(None) => {},
				Err(error) => {
					tracing::warn!(
						pane = pane.pane,
						error = %error,
						"cannot read daemon pane shard; restoring metadata only"
					);
				},
			}
		}
		return Ok(state);
	}
	decode_legacy(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Reads and decodes one `TDP1` pane shard at `path`; returns `Ok(None)` when
/// the shard does not exist.
fn read_shard(
	path: &Path,
	decompressor: Option<&mut zstd::bulk::Decompressor<'_>>,
	scratch: &mut Vec<u8>,
) -> io::Result<Option<(Bytes, Bytes)>> {
	let bytes = match std::fs::read(path) {
		Ok(bytes) => bytes,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(error),
	};
	decode_shard(&bytes, decompressor, scratch)
		.map(Some)
		.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, DecodeError::Malformed))
}

/// Decodes the last valid `TDP1` record in `bytes` into `(screen, history)`.
fn decode_shard(
	bytes: &[u8],
	mut decompressor: Option<&mut zstd::bulk::Decompressor<'_>>,
	scratch: &mut Vec<u8>,
) -> Option<(Bytes, Bytes)> {
	if !bytes.starts_with(SHARD_MAGIC) {
		return None;
	}
	let (at, mut record) = last_record(bytes, SHARD_MAGIC)?;
	let screen_count = take_u32(&mut record)? as usize;
	if screen_count.checked_mul(StoredChunk::BYTES)? > record.len() {
		return None;
	}
	let mut screen_chunks = Vec::with_capacity(screen_count);
	let mut screen_total = 0usize;
	for _ in 0..screen_count {
		let chunk = StoredChunk::decode(&mut record)?;
		screen_total = screen_total.checked_add(chunk_raw_len(chunk)?)?;
		screen_chunks.push(chunk);
	}
	let history_rest = StoredChunk::decode(&mut record)?;
	let page_count = take_u32(&mut record)? as usize;
	if record.len() != page_count.checked_mul(StoredChunk::BYTES)? {
		return None;
	}
	let mut page_chunks = Vec::with_capacity(page_count);
	for _ in 0..page_count {
		page_chunks.push(StoredChunk::decode(&mut record)?);
	}
	let mut screen = Vec::with_capacity(screen_total);
	for chunk in screen_chunks {
		read_chunk(bytes, at, chunk, decompressor.as_deref_mut(), scratch, &mut screen)?;
	}
	let history = if history_rest.len == 0 && page_chunks.is_empty() {
		Bytes::new()
	} else {
		let mut rest = Vec::with_capacity(chunk_raw_len(history_rest)?);
		read_chunk(bytes, at, history_rest, decompressor.as_deref_mut(), scratch, &mut rest)?;
		let mut pages = Vec::with_capacity(page_chunks.len());
		for chunk in page_chunks {
			let mut page = Vec::with_capacity(chunk_raw_len(chunk)?);
			read_chunk(bytes, at, chunk, decompressor.as_deref_mut(), scratch, &mut page)?;
			pages.push(page);
		}
		Bytes::from(stencil_term::join_history(&rest, pages.iter().map(Vec::as_slice)))
	};
	Some((Bytes::from(screen), history))
}

/// Uncompressed length of `chunk`, bounded by [`MAX_CHUNK_RAW`].
fn chunk_raw_len(chunk: StoredChunk) -> Option<usize> {
	let raw = if chunk.raw_len == 0 {
		chunk.len as usize
	} else {
		chunk.raw_len as usize
	};
	(raw <= MAX_CHUNK_RAW).then_some(raw)
}

/// Appends the uncompressed bytes of `chunk` from `file[..end]` into `out`.
fn read_chunk(
	file: &[u8],
	end: usize,
	chunk: StoredChunk,
	decompressor: Option<&mut zstd::bulk::Decompressor<'_>>,
	scratch: &mut Vec<u8>,
	out: &mut Vec<u8>,
) -> Option<()> {
	if chunk.len == 0 && chunk.raw_len == 0 {
		return Some(());
	}
	let at = usize::try_from(chunk.at).ok()?;
	let to = at.checked_add(chunk.len as usize)?;
	if at < SHARD_MAGIC.len() || to > end {
		return None;
	}
	let slice = &file[at..to];
	if chunk.raw_len == 0 {
		out.extend_from_slice(slice);
		return Some(());
	}
	let raw = chunk_raw_len(chunk)?;
	scratch.clear();
	scratch.reserve(raw);
	let decoded = match decompressor {
		Some(dec) => dec.decompress_to_buffer(slice, scratch).ok()?,
		None => zstd::bulk::decompress_to_buffer(slice, scratch).ok()?,
	};
	if decoded != raw {
		return None;
	}
	out.extend_from_slice(&scratch[..decoded]);
	Some(())
}

/// Reads one little-endian `u32` from the front of `buf`.
fn take_u32(buf: &mut &[u8]) -> Option<u32> {
	let (bytes, rest) = buf.split_first_chunk::<4>()?;
	*buf = rest;
	Some(u32::from_le_bytes(*bytes))
}

/// Decodes legacy monolithic state files: `TDS9` logs and older whole-file
/// `TDS8`/`TDS7` states ([`State::decode`]).
fn decode_legacy(bytes: &Bytes) -> Result<State, DecodeError> {
	if !bytes.starts_with(LEGACY_LOG_MAGIC) {
		return State::decode(bytes);
	}
	let (at, record) = last_record(bytes, LEGACY_LOG_MAGIC).ok_or(DecodeError::Malformed)?;
	let saved = pb::Saved::decode(record).map_err(|_| DecodeError::Malformed)?;
	let mut state = State::try_from(saved.state.ok_or(DecodeError::Malformed)?)?;
	if saved.panes.len() != state.panes.len() {
		return Err(DecodeError::Malformed);
	}
	let chunk = |chunk: Option<pb::Chunk>| chunk.and_then(|c| legacy_slice(bytes, at, c));
	for (pane, saved) in state.panes.iter_mut().zip(saved.panes) {
		let screen = saved
			.screen
			.into_iter()
			.map(|piece| legacy_slice(bytes, at, piece))
			.collect::<Option<Vec<_>>>()
			.ok_or(DecodeError::Malformed)?;
		pane.screen = match &screen[..] {
			[whole] => whole.clone(),
			parts => Bytes::from(parts.concat()),
		};
		let history = chunk(saved.history).ok_or(DecodeError::Malformed)?;
		let history = pb::SavedHistory::decode(history).map_err(|_| DecodeError::Malformed)?;
		let pages = history
			.pages
			.into_iter()
			.map(|page| legacy_slice(bytes, at, page))
			.collect::<Option<Vec<_>>>()
			.ok_or(DecodeError::Malformed)?;
		pane.history =
			Bytes::from(stencil_term::join_history(&history.rest, pages.iter().map(|page| &page[..])));
	}
	Ok(state)
}

/// The bytes of legacy `chunk` in `bytes`, if it lies between
/// `LEGACY_LOG_MAGIC` and `end`.
fn legacy_slice(bytes: &Bytes, end: usize, chunk: pb::Chunk) -> Option<Bytes> {
	let at = usize::try_from(chunk.at).ok()?;
	let to = at.checked_add(usize::try_from(chunk.len).ok()?)?;
	(at >= LEGACY_LOG_MAGIC.len() && to <= end).then(|| bytes.slice(at..to))
}

/// The last record in `bytes` whose `magic`-tagged trailer checks out, with its
/// start offset.
fn last_record<'a>(bytes: &'a [u8], magic: &[u8; 4]) -> Option<(usize, &'a [u8])> {
	let mut end = bytes.len();
	while end >= magic.len() + TRAILER {
		if let Some(record) = record_ending(bytes, end, magic) {
			return Some(record);
		}
		end -= 1;
	}
	None
}

/// The record whose trailer ends at `end` in `bytes`, with its start offset, if
/// the trailer checks out.
fn record_ending<'a>(bytes: &'a [u8], end: usize, magic: &[u8; 4]) -> Option<(usize, &'a [u8])> {
	let trailer = bytes.get(end.checked_sub(TRAILER)?..end)?;
	let (len, tail) = trailer.split_first_chunk::<4>()?;
	let (sum, tail) = tail.split_first_chunk::<8>()?;
	let (tag, _) = tail.split_first_chunk::<4>()?;
	if tag != magic {
		return None;
	}
	let start = end
		.checked_sub(TRAILER)?
		.checked_sub(u32::from_le_bytes(*len) as usize)?;
	if start < magic.len() {
		return None;
	}
	let record = &bytes[start..end - TRAILER];
	(xxh3_64(record) == u64::from_le_bytes(*sum)).then_some((start, record))
}

#[cfg(test)]
mod tests {
	use std::ops::Range;

	use stencil_term::{Config, Screen, Theme};

	use super::*;
	use crate::daemon::{
		state::{
			read_state,
			tests::{pane, saved},
		},
		wire::PaneState,
	};

	/// A state of `panes` under one structure.
	fn state(panes: Vec<PaneState>) -> State {
		State {
			next_block: 1,
			layouts: [(String::new(), String::from("{}"))].into(),
			theme: Theme::default(),
			surfaces: None,
			panes,
			showing: HashMap::default(),
		}
	}

	/// `state` as the store gives it back: each scrollback taken apart and put
	/// together again.
	fn as_read(mut state: State) -> State {
		for pane in &mut state.panes {
			let parts = stencil_term::split_history(&pane.history);
			pane.history = Bytes::from(stencil_term::join_history(&parts.rest, parts.pages));
		}
		state
	}

	/// Feeds `screen` the numbered lines `lines`.
	fn feed(screen: &mut Screen, lines: Range<usize>) {
		for n in lines {
			// Varied text, so the pages do not deflate to nothing.
			let noise = n.wrapping_mul(2_654_435_761) % 1_000_003;
			screen.feed(format!("line {n} {noise:x}\r\n").as_bytes());
		}
	}

	/// `len` bytes of xorshift noise from `x`, which nothing compresses or
	/// shares.
	fn noise(x: &mut u64, len: usize) -> Vec<u8> {
		(0..len)
			.map(|_| {
				*x ^= *x << 13;
				*x ^= *x >> 7;
				*x ^= *x << 17;
				*x as u8
			})
			.collect()
	}

	/// The length of the file at `path`.
	fn len(path: &Path) -> u64 {
		std::fs::metadata(path).expect("stat").len()
	}

	/// Total bytes on disk across manifest `path` and every shard in
	/// [`panes_dir`].
	fn disk_bytes(path: &Path) -> u64 {
		let mut total = len(path);
		if let Ok(entries) = std::fs::read_dir(panes_dir(path)) {
			for entry in entries.flatten() {
				total += entry.metadata().map_or(0, |m| m.len());
			}
		}
		total
	}

	/// Path of pane `id`'s shard for manifest `path`.
	fn shard_path(path: &Path, id: u64) -> PathBuf {
		panes_dir(path).join(id.to_string())
	}

	/// `screen` cut as a save after one that cut `old`.
	fn cut_after(screen: &[u8], old: Option<&Cut>) -> Cut {
		let (known, mut out) = (HashMap::default(), Vec::new());
		let mut codec = Codec::new();
		let mut chunks = Chunks {
			base:  0,
			known: &known,
			out:   &mut out,
			used:  HashMap::default(),
			codec: &mut codec,
		};
		let pieces = cut_screen(screen, old, &mut chunks);
		Cut {
			screen: Bytes::copy_from_slice(screen),
			pieces,
			history: Bytes::new(),
			history_rest: Keyed::default(),
			pages: Vec::new(),
		}
	}

	/// Where `cut`'s pieces end, with their bytes' hashes.
	fn ends(cut: &Cut) -> Vec<(usize, u128)> {
		cut.pieces
			.iter()
			.map(|piece| (piece.end, piece.chunk.key))
			.collect()
	}

	#[test]
	fn a_save_writes_only_what_changed_since_the_one_before() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut log = Log::new(&path);
		let mut busy =
			Screen::with_config(80, 5, Config { scrollback_lines: 20_000, ..Config::default() });
		feed(&mut busy, 0..5000);
		let mut state = state(vec![saved(1, &busy), pane(2, 3000)]);
		let whole = log.save(&state).expect("saves");
		assert_eq!(disk_bytes(&path), whole as u64, "the first save writes manifest and shards");
		assert_eq!(read_state(&path).expect("reads"), as_read(state.clone()));
		assert_eq!(log.save(&state).expect("saves"), 0, "nothing changed, nothing written");
		let idle_before = std::fs::read(shard_path(&path, 2)).expect("idle shard");
		// One pane printed: only its shard appends new chunks; the idle pane's
		// shard and the manifest stay untouched.
		feed(&mut busy, 5000..5300);
		state.panes[0] = saved(1, &busy);
		let appended = log.save(&state).expect("saves");
		let history = state.panes[0].history.len();
		assert!(appended > 0 && appended < history / 4, "{appended} of {history} bytes");
		assert_eq!(disk_bytes(&path), (whole + appended) as u64, "appended");
		assert_eq!(
			std::fs::read(shard_path(&path, 2)).expect("idle shard"),
			idle_before,
			"idle pane shard untouched"
		);
		assert_eq!(read_state(&path).expect("reads"), as_read(state.clone()));
		// A new structure alone writes only the small manifest, no shard.
		let shard1_before = len(&shard_path(&path, 1));
		state.layouts.insert(String::from("2"), String::from("{}"));
		assert!(log.save(&state).expect("saves") < 4096);
		assert_eq!(len(&shard_path(&path, 1)), shard1_before, "layout save skips shards");
		assert_eq!(read_state(&path).expect("reads"), as_read(state));
	}

	#[test]
	fn a_save_cut_short_leaves_the_one_before() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut log = Log::new(&path);
		let mut busy = Screen::with_config(80, 5, Config::default());
		feed(&mut busy, 0..1000);
		let before = state(vec![saved(1, &busy)]);
		log.save(&before).expect("saves");
		let shard = shard_path(&path, 1);
		let saved_len = len(&shard);
		feed(&mut busy, 1000..1500);
		let after = state(vec![saved(1, &busy)]);
		let appended = log.save(&after).expect("saves") as u64;
		// A crash cut the shard append short: one byte before its end, or one
		// after it began.
		for cut in [saved_len + appended - 1, saved_len + 1] {
			let file = OpenOptions::new().write(true).open(&shard).expect("opens");
			file.set_len(cut).expect("truncates");
			assert_eq!(read_state(&path).expect("reads"), as_read(before.clone()), "cut at {cut}");
		}
		// The next daemon writes it anew.
		let mut next = Log::new(&path);
		assert_eq!(next.save(&after).expect("saves") as u64, disk_bytes(&path));
		assert_eq!(read_state(&path).expect("reads"), as_read(after));
		std::fs::write(&path, MANIFEST_MAGIC).expect("writes");
		assert_eq!(
			read_state(&path).map_err(|e| e.kind()),
			Err(io::ErrorKind::InvalidData),
			"no manifest is no state"
		);
	}

	#[test]
	fn chunks_no_save_uses_leave_when_they_pile_up() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut log = Log::new(&path);
		// A screen of noise each save on pane 1, while pane 2 stays idle.
		let screen = 1 << 19;
		let mut state = state(vec![pane(1, 300), pane(2, 300)]);
		let mut x = 0x9e37_79b9_7f4a_7c15_u64;
		let mut most = 0;
		state.panes[0].screen = noise(&mut x, screen).into();
		log.save(&state).expect("saves");
		let idle_before = std::fs::read(shard_path(&path, 2)).expect("idle shard");
		for _ in 0..24 {
			state.panes[0].screen = noise(&mut x, screen).into();
			log.save(&state).expect("saves");
			most = most.max(len(&shard_path(&path, 1)));
		}
		// 12 MiB went through pane 1; its shard stayed bounded near PANE_SLACK
		// and pane 2's shard was never touched.
		assert!(most < PANE_SLACK + 4 * screen as u64, "{most} bytes");
		assert_eq!(
			std::fs::read(shard_path(&path, 2)).expect("idle shard"),
			idle_before,
			"compacting pane 1 never rewrites pane 2"
		);
		assert_eq!(read_state(&path).expect("reads"), as_read(state));
	}

	#[test]
	fn a_screen_changed_in_one_place_appends_only_the_pieces_around_it() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut log = Log::new(&path);
		let mut screen = noise(&mut 0x2545_f491_4f6c_dd1d, 1 << 20);
		let mut state = state(vec![pane(1, 10)]);
		state.panes[0].screen = Bytes::from(screen.clone());
		log.save(&state).expect("saves");
		// A byte changed and a digit more in the middle: everything after it
		// shifts.
		screen[1 << 18] ^= 1;
		screen.insert(1 << 19, b'7');
		state.panes[0].screen = Bytes::from(screen.clone());
		let appended = log.save(&state).expect("saves");
		assert!(appended < 4 * PIECE_MAX, "{appended} of {} bytes", screen.len());
		assert_eq!(read_state(&path).expect("reads"), as_read(state));
	}

	#[test]
	fn a_screen_cut_after_another_cuts_as_if_cut_afresh() {
		let old = noise(&mut 0x5851_f42d_4c95_7f2d, 300 << 10);
		let (len, mid) = (old.len(), old.len() / 2);
		let flipped = |at: usize| {
			let mut screen = old.clone();
			screen[at] ^= 1;
			screen
		};
		// Scattered edits simulating ticking `elapsed` ages across a transcript,
		// including one digit growth that shifts every subsequent offset.
		let mut scattered = old.clone();
		for step in (10_000..len - 10_000).step_by(17_000) {
			scattered[step] ^= 0x5a;
		}
		scattered.insert(len / 3, b'9');
		scattered.remove(len * 2 / 3);
		let edits = [
			("the same", old.clone()),
			("a byte changed", flipped(mid)),
			("a byte changed at the start", flipped(3)),
			("a byte changed at the end", flipped(len - 3)),
			("scattered edits with shifts", scattered),
			("bytes inserted", [&old[..mid], b"1234", &old[mid..]].concat()),
			("bytes removed", [&old[..mid], &old[mid + 9..]].concat()),
			("bytes prepended", [&b"prompt"[..], &old].concat()),
			("large prepend", [&noise(&mut 99, 250_000)[..], &old].concat()),
			("grown", [&old[..], &noise(&mut 7, 10_000)].concat()),
			("cut short", old[..mid + 3].to_vec()),
			("shorter than a piece", old[..100].to_vec()),
			("emptied", Vec::new()),
		];
		let before = cut_after(&old, None);
		for (what, screen) in edits {
			let afresh = ends(&cut_after(&screen, None));
			assert_eq!(ends(&cut_after(&screen, Some(&before))), afresh, "{what}");
		}
		let empty = cut_after(&[], None);
		assert_eq!(ends(&cut_after(&old, Some(&empty))), ends(&before), "from nothing");
	}

	#[test]
	fn json_screens_compress_and_compact_losslessly_across_eviction() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut log = Log::new(&path);
		// Repetitive TSP-like JSON screen (~400 KiB raw).
		let mut raw = Vec::new();
		for i in 0..4_000 {
			raw.extend_from_slice(
				format!(
					r#"{{"id":"main/{i}","k":"text","p":{{"text":"turn {i} output line with repeated structure"}}}},"#
				)
				.as_bytes(),
			);
		}
		let mut state = state(vec![pane(1, 20), pane(2, 20)]);
		state.panes[0].screen = Bytes::from(raw.clone());
		state.panes[1].screen = Bytes::from(raw.clone());
		log.save(&state).expect("saves");
		let shard1 = shard_path(&path, 1);
		assert!(
			len(&shard1) < (raw.len() / 3) as u64,
			"expected zstd compression: {} of {} bytes",
			len(&shard1),
			raw.len()
		);
		assert_eq!(read_state(&path).expect("reads"), as_read(state.clone()));

		// Evict all Cut comparison buffers: next unchanged save still writes 0
		// bytes via `known` hash lookup, and a small edit still appends only
		// changed chunks.
		log.evict_cuts_to(0);
		assert_eq!(log.save(&state).expect("saves"), 0, "unchanged after cut eviction");
		let mut edited = raw;
		edited.extend_from_slice(b"{\"id\":\"main/4000\",\"k\":\"text\"}");
		state.panes[0].screen = Bytes::from(edited);
		let appended = log.save(&state).expect("saves");
		assert!(appended > 0 && appended < 32_768, "small compressed append: {appended}");
		assert_eq!(read_state(&path).expect("reads"), as_read(state.clone()));

		// Churn a 250 KiB random prefix while keeping the compressed JSON tail
		// constant so dead bytes trigger organic compaction that copies the
		// already-compressed live JSON chunks from disk.
		let tail = state.panes[0].screen.clone();
		let mut rng = 0x1234_5678_9abc_def0_u64;
		let mut shrank = false;
		let mut prev_len = len(&shard1);
		for _ in 0..10 {
			let mut next = noise(&mut rng, 250_000);
			next.extend_from_slice(&tail);
			state.panes[0].screen = Bytes::from(next);
			log.save(&state).expect("saves");
			let now_len = len(&shard1);
			if now_len < prev_len {
				shrank = true;
			}
			prev_len = now_len;
		}
		assert!(shrank, "shard should compact once dead bytes pass PANE_SLACK");
		assert_eq!(read_state(&path).expect("reads"), as_read(state.clone()));

		// Removing pane 2 deletes its shard from disk.
		state.panes.pop();
		log.save(&state).expect("saves");
		assert!(!shard_path(&path, 2).exists(), "closed pane shard removed");
		assert_eq!(read_state(&path).expect("reads"), as_read(state));
	}

	#[test]
	fn legacy_tds9_state_reads_back_and_upgrades_to_sharded() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut screen = Screen::with_config(80, 5, Config::default());
		feed(&mut screen, 0..400);
		let state = state(vec![saved(1, &screen), pane(2, 100)]);

		// Hand-encode a valid legacy TDS9 file with one screen chunk per pane.
		let mut out = LEGACY_LOG_MAGIC.to_vec();
		let mut saved_panes = Vec::with_capacity(state.panes.len());
		for p in &state.panes {
			let screen_at = out.len() as u64;
			out.extend_from_slice(&p.screen);
			let parts = stencil_term::split_history(&p.history);
			let pages = parts
				.pages
				.into_iter()
				.map(|page| {
					let at = out.len() as u64;
					out.extend_from_slice(page);
					pb::Chunk { at, len: page.len() as u64 }
				})
				.collect();
			let history_bytes =
				pb::SavedHistory { rest: Bytes::from(parts.rest), pages }.encode_to_vec();
			let history_at = out.len() as u64;
			out.extend_from_slice(&history_bytes);
			saved_panes.push(pb::SavedPane {
				screen:  vec![pb::Chunk { at: screen_at, len: p.screen.len() as u64 }],
				history: Some(pb::Chunk { at: history_at, len: history_bytes.len() as u64 }),
			});
		}
		let mut stored = pb::State::from(&state);
		for p in &mut stored.panes {
			p.screen = Bytes::new();
			p.history = Bytes::new();
		}
		let record = pb::Saved { state: Some(stored), panes: saved_panes }.encode_to_vec();
		let sum = xxh3_64(&record);
		out.extend_from_slice(&record);
		out.extend_from_slice(&(record.len() as u32).to_le_bytes());
		out.extend_from_slice(&sum.to_le_bytes());
		out.extend_from_slice(LEGACY_LOG_MAGIC);
		std::fs::write(&path, &out).expect("writes legacy TDS9");

		let loaded = read_state(&path).expect("reads legacy TDS9");
		assert_eq!(loaded, as_read(state.clone()));

		// Saving upgrades to sharded TDSA + TDP1 shards.
		let mut log = Log::new(&path);
		log.save(&loaded).expect("upgrades");
		assert!(
			std::fs::read(&path)
				.expect("manifest")
				.starts_with(MANIFEST_MAGIC)
		);
		assert!(shard_path(&path, 1).exists());
		assert!(shard_path(&path, 2).exists());
		assert_eq!(read_state(&path).expect("reads upgraded"), as_read(state));
	}

	#[test]
	fn trim_idle_releases_cut_buffers_and_oversized_scratch_while_preserving_dedup() {
		let dir = tempfile::tempdir().expect("tmp");
		let path = dir.path().join("daemon.state");
		let mut screen = Screen::with_config(80, 5, Config::default());
		feed(&mut screen, 0..400);
		let state = state(vec![saved(1, &screen)]);
		let mut log = Log::new(&path);
		log.save(&state).expect("save");
		assert!(log.shards[&1].cut_bytes() > 0);
		log.codec.scratch.reserve(256 << 10);
		assert!(log.codec.scratch.capacity() > (64 << 10));

		log.trim_idle();
		assert_eq!(log.shards[&1].cut_bytes(), 0, "Cut buffers released on idle");
		assert_eq!(log.codec.scratch.capacity(), 0, "oversized codec scratch released");
		// Chunk index stays intact, so saving the same state appends zero
		// bytes and reads back identically.
		let appended = log.save(&state).expect("save after trim");
		assert_eq!(appended, 0, "identical save after trim_idle must append zero bytes");
		assert_eq!(read_state(&path).expect("reads"), as_read(state));
	}
}

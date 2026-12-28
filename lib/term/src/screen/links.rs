//! OSC 8 hyperlinks: the pool of ids cells refer to.
//!
//! A printed cell stores only a numeric id ([`crate::cell::Cell::link`], the
//! [`crate::Run::link`] the renderer sees); this module maps it back to the
//! URL. Ids are never reused while a cell may still reference them: the pool
//! only grows, and when it reaches kitty's ceiling the whole pool is compacted
//! and every surviving cell is renumbered.

use std::{borrow::Cow, collections::hash_map::RandomState, hash::BuildHasher as _};

use super::Screen;
use crate::cell::Line;

/// Longest identifier kept from `id=` in the OSC 8 parameters, in bytes.
const MAX_ID_LEN: usize = 256;

/// Longest pool key (`<id>:<url>`) kept, in bytes: 2048 including the
/// terminating NUL, so the key itself is at most 2046 bytes.
const MAX_KEY_LEN: usize = 2046;

/// The pool never holds more ids than fit in a `u16`.
const MAX_HYPERLINKS: usize = u16::MAX as usize;

/// Minimum growth between automatic compactions (kitty collects every 8192
/// additions when the screen has no large linked scrollback).
const ADDS_BEFORE_GC: usize = 8192;

/// Maximum newly allocated pool key+URL bytes between automatic compactions,
/// bounding unprinted OSC 8 churn even when historical scrollback links exist.
const MAX_BYTES_BEFORE_GC: usize = 16 << 20;

/// One pooled hyperlink inside [`HyperlinkPool::arena`].
///
/// The pool stores every `<id>:<url>` key once in `arena`
/// (`key_off..key_off+key_len`) rather than one `Arc<[u8]>` + `HashMap` bucket
/// per link. Valid UTF-8 URLs borrow directly from `arena` with zero extra
/// storage; rare non-UTF-8 URLs set `url_pos = u16::MAX` and keep their lossy
/// UTF-8 decoding in [`HyperlinkPool::lossy`] keyed by id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Entry {
	/// Start of `<id>:<url>` in `arena`.
	key_off: u32,
	/// Byte length of `<id>:<url>` (≤ [`MAX_KEY_LEN`]).
	key_len: u16,
	/// Byte offset of the URL part within the key (right after the first `:`),
	/// or `u16::MAX` when the URL was non-UTF-8 and lives in
	/// [`HyperlinkPool::lossy`].
	url_pos: u16,
}

/// Open-addressed hash index mapping a key's bytes to its 1-based hyperlink id
/// (`0` = empty slot). Backed by `Vec<u16>` (2 bytes/slot) and keyed with
/// `std`'s `SipHash` [`RandomState`] because OSC 8 ids and URLs are untrusted
/// input.
#[derive(Clone, Debug, Default)]
struct Index {
	slots:  Vec<u16>,
	hasher: RandomState,
}

impl Index {
	fn hash_key(&self, key: &[u8]) -> u64 {
		self.hasher.hash_one(key)
	}

	fn ensure_capacity(&mut self, count: usize, entries: &[Entry], arena: &[u8]) {
		// Keep load factor ≤ 0.67.
		let needed = (count.saturating_mul(3) / 2).max(16).next_power_of_two();
		if self.slots.len() >= needed {
			return;
		}
		self.rebuild(needed, entries, arena);
	}

	fn rebuild(&mut self, size: usize, entries: &[Entry], arena: &[u8]) {
		let size = size.max(16).next_power_of_two();
		self.slots.clear();
		self.slots.resize(size, 0);
		let mask = size - 1;
		for (idx, &entry) in entries.iter().enumerate().skip(1) {
			let key = entry_key(entry, arena);
			let mut slot = (self.hash_key(key) as usize) & mask;
			// A snapshot may hold a key under several ids. The last one takes
			// over the key's slot: a slot for each would make one long probe
			// run of them.
			while self.slots[slot] != 0
				&& entry_key(entries[usize::from(self.slots[slot])], arena) != key
			{
				slot = (slot + 1) & mask;
			}
			self.slots[slot] = idx as u16;
		}
	}

	fn get(&self, key: &[u8], entries: &[Entry], arena: &[u8]) -> Option<u32> {
		if self.slots.is_empty() {
			return None;
		}
		let mask = self.slots.len() - 1;
		let mut slot = (self.hash_key(key) as usize) & mask;
		loop {
			let id = self.slots[slot];
			if id == 0 {
				return None;
			}
			if entry_key(entries[usize::from(id)], arena) == key {
				return Some(u32::from(id));
			}
			slot = (slot + 1) & mask;
		}
	}

	fn insert(&mut self, id: u16, key: &[u8], entries: &[Entry], arena: &[u8]) {
		self.ensure_capacity(entries.len().saturating_sub(1), entries, arena);
		let mask = self.slots.len() - 1;
		let mut slot = (self.hash_key(key) as usize) & mask;
		while self.slots[slot] != 0 {
			if self.slots[slot] == id {
				return;
			}
			slot = (slot + 1) & mask;
		}
		self.slots[slot] = id;
	}
}

fn entry_key(entry: Entry, arena: &[u8]) -> &[u8] {
	let start = entry.key_off as usize;
	&arena[start..start + usize::from(entry.key_len)]
}

/// The hyperlinks printed on a screen, indexed by id.
///
/// Id 0 means "no hyperlink" and is never allocated; the first real id is 1,
/// as in kitty.
#[derive(Clone, Debug)]
pub(crate) struct HyperlinkPool {
	/// Entries by id; index 0 is the "no hyperlink" placeholder (allocated
	/// lazily on first insertion so link-free panes allocate zero bytes).
	entries:        Vec<Entry>,
	/// Contiguous byte arena holding all `<id>:<url>` keys.
	arena:          Vec<u8>,
	/// Rare fallback for keys whose URL bytes are not valid UTF-8: `(id,
	/// decoded)`.
	lossy:          Vec<(u16, String)>,
	/// Hash table indexing `entries[1..]` by key bytes.
	index:          Index,
	/// New entries inserted since the last compaction.
	adds_since_gc:  usize,
	/// Key and URL payload bytes inserted since the last compaction.
	bytes_since_gc: usize,
	/// Entry-addition threshold before the next automatic compaction.
	gc_interval:    usize,
}

impl HyperlinkPool {
	/// An empty pool (`id 0` is already taken).
	pub(super) fn new() -> Self {
		Self {
			entries:        Vec::new(),
			arena:          Vec::new(),
			lossy:          Vec::new(),
			index:          Index::default(),
			adds_since_gc:  0,
			bytes_since_gc: 0,
			gc_interval:    ADDS_BEFORE_GC,
		}
	}

	/// Every pooled key, in id order from id 1 (snapshots).
	pub(super) fn keys(&self) -> impl Iterator<Item = &[u8]> {
		self
			.entries
			.iter()
			.skip(1)
			.map(|&e| entry_key(e, &self.arena))
	}

	/// A pool holding `keys` as ids 1, 2, … (from [`HyperlinkPool::keys`]).
	pub(super) fn from_keys(keys: Vec<Vec<u8>>) -> Self {
		let mut pool = Self::new();
		if keys.is_empty() {
			return pool;
		}
		let total_bytes: usize = keys.iter().map(Vec::len).sum();
		pool.entries.reserve_exact(keys.len() + 1);
		pool.arena.reserve_exact(total_bytes);
		for key in keys {
			let _ = pool.push_unindexed(&key);
		}
		let count = pool.entries.len().saturating_sub(1);
		if count > 0 {
			let needed = (count.saturating_mul(3) / 2).max(16).next_power_of_two();
			pool.index.rebuild(needed, &pool.entries, &pool.arena);
		}
		pool
	}

	/// Whether the pool holds no real hyperlink.
	const fn is_empty(&self) -> bool {
		self.entries.len() <= 1
	}

	/// The raw key of `id`.
	fn key(&self, id: u32) -> &[u8] {
		self
			.entries
			.get(id as usize)
			.map_or(&[], |&e| entry_key(e, &self.arena))
	}

	/// The URL of `id`, if it is still known.
	fn url(&self, id: u32) -> Option<&str> {
		if id == 0 {
			return Some("");
		}
		let entry = *self.entries.get(id as usize)?;
		if entry.url_pos == u16::MAX {
			let id16 = id as u16;
			return self
				.lossy
				.binary_search_by_key(&id16, |(k, _)| *k)
				.ok()
				.map(|i| self.lossy[i].1.as_str());
		}
		let key = entry_key(entry, &self.arena);
		let url_bytes = &key[usize::from(entry.url_pos)..];
		// SAFETY: `push_unindexed` verified `url_bytes` is valid UTF-8 whenever
		// `url_pos != u16::MAX`.
		Some(unsafe { std::str::from_utf8_unchecked(url_bytes) })
	}

	/// Appends a pre-built truncated key into `entries`/`arena` without
	/// inserting into `index` yet, returning `(new_id, added_payload_bytes)`.
	fn push_unindexed(&mut self, key: &[u8]) -> Option<(u32, usize)> {
		if self.entries.is_empty() {
			self.entries.push(Entry::default());
		}
		if self.entries.len() >= MAX_HYPERLINKS {
			return None;
		}
		let key = &key[..key.len().min(MAX_KEY_LEN)];
		let new_id = self.entries.len() as u16;
		let key_off = u32::try_from(self.arena.len()).ok()?;
		// Avoid 2× Vec doubling overshoot above 256 KiB (e.g. 2 MiB → 4 MiB).
		if self.arena.capacity() - self.arena.len() < key.len() && self.arena.capacity() >= 256 * 1024
		{
			let grow = key.len().max(256 * 1024);
			self.arena.reserve_exact(grow);
		}
		self.arena.extend_from_slice(key);
		let url_start = memchr::memchr(b':', key).map_or(0, |i| i + 1);
		let (url_pos, added_bytes) = match String::from_utf8_lossy(&key[url_start..]) {
			Cow::Borrowed(_) => (url_start as u16, key.len()),
			Cow::Owned(decoded) => {
				let bytes = key.len() + decoded.len();
				self.lossy.push((new_id, decoded));
				(u16::MAX, bytes)
			},
		};
		self
			.entries
			.push(Entry { key_off, key_len: key.len() as u16, url_pos });
		Some((u32::from(new_id), added_bytes))
	}

	/// Looks up `key` in the index.
	fn get(&self, key: &[u8]) -> Option<u32> {
		self.index.get(key, &self.entries, &self.arena)
	}

	/// Inserts `key` (already verified absent from `self.index`) into the pool,
	/// returning `None` when the pool is full.
	fn insert_new_key(&mut self, key: &[u8]) -> Option<u32> {
		let (new_id, added_bytes) = self.push_unindexed(key)?;
		let stored = entry_key(self.entries[new_id as usize], &self.arena);
		self
			.index
			.insert(new_id as u16, stored, &self.entries, &self.arena);
		self.adds_since_gc += 1;
		self.bytes_since_gc += added_bytes;
		Some(new_id)
	}

	/// The id for (`id`, `url`), adding it to the pool if new. `None` when
	/// the pool is full even after discarding scrollback hyperlinks.
	#[cfg(test)]
	fn id_for(&mut self, id: &[u8], url: &[u8]) -> Option<u32> {
		let mut buf = [0u8; MAX_KEY_LEN];
		let key = write_pool_key(id, url, &mut buf);
		if let Some(found) = self.get(key) {
			return Some(found);
		}
		self.insert_new_key(key)
	}

	/// Whether automatic preserving compaction should run before inserting a
	/// new entry.
	const fn needs_collection(&self) -> bool {
		self.entries.len() >= MAX_HYPERLINKS
			|| self.adds_since_gc >= self.gc_interval
			|| self.bytes_since_gc >= MAX_BYTES_BEFORE_GC
	}

	#[cfg(feature = "bench")]
	pub(crate) fn mem_stats(&self) -> crate::bench::LinkStats {
		let entries_bytes = self.entries.capacity() * size_of::<Entry>()
			+ self.arena.capacity()
			+ self.lossy.capacity() * size_of::<(u16, String)>()
			+ self.lossy.iter().map(|(_, s)| s.capacity()).sum::<usize>();
		let map_bytes = self.index.slots.capacity() * size_of::<u16>();
		crate::bench::LinkStats {
			count: self.entries.len().saturating_sub(1),
			entries_bytes,
			map_bytes,
		}
	}

	/// Replaces the pool with the compacted one built by the caller and sets
	/// the next compaction interval.
	///
	/// When cold pages carry links, scales the next automatic collection
	/// interval to amortize full-scrollback remaps against surviving links
	/// (while [`MAX_BYTES_BEFORE_GC`] and [`MAX_HYPERLINKS`] still bound
	/// unprinted payload churn and pool capacity).
	fn replace(&mut self, mut compacted: Self, has_cold_links: bool) {
		let surviving = compacted.entries.len().saturating_sub(1);
		compacted.adds_since_gc = 0;
		compacted.bytes_since_gc = 0;
		compacted.gc_interval = if has_cold_links {
			surviving.saturating_mul(2).max(ADDS_BEFORE_GC)
		} else {
			ADDS_BEFORE_GC
		};
		if surviving > 0 {
			let needed = (surviving.saturating_mul(3) / 2)
				.max(16)
				.next_power_of_two();
			compacted
				.index
				.rebuild(needed, &compacted.entries, &compacted.arena);
		}
		*self = compacted;
	}
}

/// Formats the pool key into `out`: the identifier truncated to
/// [`MAX_ID_LEN`] bytes, a colon, the URL, truncated to [`MAX_KEY_LEN`] bytes.
#[cfg(test)]
fn write_pool_key<'a>(id: &[u8], url: &[u8], out: &'a mut [u8; MAX_KEY_LEN]) -> &'a [u8] {
	let id = &id[..id.len().min(MAX_ID_LEN)];
	let id_len = id.len();
	out[..id_len].copy_from_slice(id);
	out[id_len] = b':';
	let rest = MAX_KEY_LEN - id_len - 1;
	let url_len = url.len().min(rest);
	out[id_len + 1..id_len + 1 + url_len].copy_from_slice(&url[..url_len]);
	&out[..id_len + 1 + url_len]
}

impl Screen {
	/// The URL of hyperlink `id` (a [`crate::Run::link`]), if it is still
	/// known.
	#[must_use]
	pub fn hyperlink(&self, id: u32) -> Option<&str> {
		self.vt.links.url(id)
	}

	/// The hyperlink printed cells take (0 = none), for tests and the
	/// embedder's own bookkeeping.
	#[must_use]
	pub const fn active_hyperlink(&self) -> u32 {
		self.vt.active_link
	}

	/// OSC 8: makes (`id`, `url`) the hyperlink printed cells take. An empty
	/// `url`, or hyperlinks being disallowed by the config, clears it, as in
	/// kitty.
	pub(super) fn activate_hyperlink(&mut self, id: Option<&[u8]>, url: &[u8]) {
		if !self.config.allow_hyperlinks || url.is_empty() {
			self.vt.active_link = 0;
			return;
		}
		let id = id.unwrap_or_default();
		let id_len = id.len().min(MAX_ID_LEN);
		let url_len = url.len().min(MAX_KEY_LEN - id_len - 1);
		let total = id_len + 1 + url_len;
		let mut stack = [std::mem::MaybeUninit::<u8>::uninit(); MAX_KEY_LEN];
		// SAFETY: we initialize exactly `total` bytes before slicing `..total`.
		let key = unsafe {
			let ptr = stack.as_mut_ptr().cast::<u8>();
			std::ptr::copy_nonoverlapping(id.as_ptr(), ptr, id_len);
			*ptr.add(id_len) = b':';
			std::ptr::copy_nonoverlapping(url.as_ptr(), ptr.add(id_len + 1), url_len);
			std::slice::from_raw_parts(ptr, total)
		};
		if let Some(found) = self.vt.links.get(key) {
			self.vt.active_link = found;
			return;
		}
		if self.vt.links.needs_collection() {
			// When the 16-bit pool is genuinely full, try preserving scrollback
			// first; if nothing was reclaimed (every slot is still live in
			// scrollback), fall through to the scrollback-clearing pass below.
			self.compact_hyperlinks(true, true);
		}
		self.vt.active_link = if let Some(new_id) = self.vt.links.insert_new_key(key) {
			new_id
		} else {
			// Still full: drop the scrollback's hyperlinks (kitty does the
			// same) and try once more.
			self.compact_hyperlinks(false, true);
			self.vt.links.insert_new_key(key).unwrap_or(0)
		};
	}

	/// Compacts the hyperlink pool, keeping the hyperlinks of the scrollback.
	///
	/// Ids are renumbered: read them from the cells again after calling this.
	pub fn garbage_collect_hyperlinks(&mut self) {
		self.touch();
		self.compact_hyperlinks(true, false);
	}

	/// Compacts the hyperlink pool: renumbers the ids the live grid (and,
	/// when `preserve_history`, the scrollback) still references, drops the
	/// rest, and zeroes `active_link` when `clear_active` (the caller is about
	/// to set it, and a compaction cannot know it yet).
	fn compact_hyperlinks(&mut self, preserve_history: bool, clear_active: bool) {
		if self.vt.links.is_empty() {
			self.vt.links.adds_since_gc = 0;
			self.vt.links.bytes_since_gc = 0;
			self.vt.links.gc_interval = ADDS_BEFORE_GC;
			return;
		}
		if clear_active {
			self.vt.active_link = 0;
		}
		let old_len = self.vt.links.entries.len();
		// `remap[old]`: `u16::MAX` = unseen, `0` = dropped, else new 1-based id.
		// `surviving[new]` records the old id in visit order without copying any
		// arena bytes during the scan.
		let mut remap = vec![u16::MAX; old_len];
		let mut surviving: Vec<u16> = vec![0];
		// A hyperlink set but not yet printed is not referenced by any cell,
		// so it would be dropped and `active_link` left dangling; keep it.
		if self.vt.active_link != 0 {
			let old = self.vt.active_link as usize;
			if old < old_len && surviving.len() < MAX_HYPERLINKS {
				let new = surviving.len() as u16;
				surviving.push(old as u16);
				remap[old] = new;
				self.vt.active_link = u32::from(new);
			} else {
				self.vt.active_link = 0;
			}
		}
		// Pages an interactive resize parked come back when it settles.
		let mut parked = self.scroll.deferred_history.as_mut();
		if preserve_history {
			let mut remap_id = |old| map_link_id(old, &mut remap, &mut surviving);
			if let Some(parked) = &mut parked {
				parked.history.remap_links(&mut remap_id);
			}
			self.scroll.history.remap_links(&mut remap_id);
			// Folded and over-budget lines come back into the scrollback.
			self
				.shell
				.elided
				.for_each_mut(&mut |line| remap_line(line, &mut remap, &mut surviving));
		} else {
			// Not preserving them would otherwise leave the scrollback's ids
			// pointing at unrelated hyperlinks of the new pool; kitty leaves
			// them dangling, we clear them.
			let mut clear = |line: &mut Line| {
				if !line.has_links() {
					return false;
				}
				let mut had = false;
				for cell in line.cells_mut() {
					if cell.link() != 0 {
						had = true;
						cell.set_link(0);
					}
				}
				line.set_has_links(false);
				had
			};
			if let Some(parked) = &mut parked {
				parked.history.clear_links();
			}
			self.scroll.history.clear_links();
			self.shell.elided.for_each_mut(&mut clear);
		}
		if let Some(main) = &mut self.scroll.main_stash {
			for line in main.iter_mut() {
				remap_line(line, &mut remap, &mut surviving);
			}
		}
		for line in &mut self.grid {
			remap_line(line, &mut remap, &mut surviving);
		}
		let has_cold_links = preserve_history
			&& (self.scroll.history.has_linked_cold_pages()
				|| self
					.scroll
					.deferred_history
					.as_ref()
					.is_some_and(|parked| parked.history.has_linked_cold_pages()));
		// Zero-copy no-op compaction when every entry survived with its exact id.
		if surviving.len() == old_len
			&& surviving
				.iter()
				.enumerate()
				.skip(1)
				.all(|(new, &old)| usize::from(old) == new)
		{
			let count = old_len.saturating_sub(1);
			self.vt.links.adds_since_gc = 0;
			self.vt.links.bytes_since_gc = 0;
			self.vt.links.gc_interval = if has_cold_links {
				count.saturating_mul(2).max(ADDS_BEFORE_GC)
			} else {
				ADDS_BEFORE_GC
			};
			return;
		}
		// Build the compacted pool with exact precomputed capacity (no doubling
		// waste).
		let count = surviving.len() - 1;
		let mut next_pool = HyperlinkPool::new();
		if count > 0 {
			let exact_arena: usize = surviving
				.iter()
				.skip(1)
				.map(|&old| self.vt.links.key(u32::from(old)).len())
				.sum();
			next_pool.entries.reserve_exact(surviving.len());
			next_pool.arena.reserve_exact(exact_arena);
			for &old in surviving.iter().skip(1) {
				let key = self.vt.links.key(u32::from(old));
				let _ = next_pool.push_unindexed(key);
			}
		}
		self.vt.links.replace(next_pool, has_cold_links);
		// A mirror reads the ids of scrollback pages it has yet to ask for with
		// the links it was given: once they mean others, it starts over.
		if remap
			.iter()
			.enumerate()
			.any(|(old, &new)| new != u16::MAX && usize::from(new) != old)
		{
			self.renumber(0);
		}
	}
}

/// Maps one non-zero hyperlink id `old` into the compacted pool, assigning a
/// fresh sequential id on first sight.
#[inline]
fn map_link_id(old: u32, remap: &mut [u16], surviving: &mut Vec<u16>) -> u32 {
	let idx = old as usize;
	let Some(&mapped) = remap.get(idx) else {
		return 0;
	};
	if mapped != u16::MAX {
		return u32::from(mapped);
	}
	if surviving.len() >= MAX_HYPERLINKS {
		remap[idx] = 0;
		return 0;
	}
	let next = surviving.len() as u16;
	surviving.push(old as u16);
	remap[idx] = next;
	u32::from(next)
}

/// Renumbers the hyperlink of every cell of `line`, adding the old ids it
/// meets to `surviving` as `1, 2, …` in visit order (as kitty does); true
/// when an id changed.
fn remap_line(line: &mut Line, remap: &mut [u16], surviving: &mut Vec<u16>) -> bool {
	if !line.has_links() {
		return false;
	}
	let mut changed = false;
	let mut any_link = false;
	for cell in line.cells_mut() {
		let old = cell.link();
		if old == 0 {
			continue;
		}
		let new = map_link_id(old, remap, surviving);
		changed |= new != old;
		any_link |= new != 0;
		cell.set_link(new);
	}
	line.set_has_links(any_link);
	changed
}

#[cfg(test)]
mod tests {
	use prost::Message as _;

	use super::{HyperlinkPool, Screen};
	use crate::{
		config::Config,
		pb::term as pb,
		screen::{
			pack::{Codec, pack_lines},
			scrollback::PAGE,
		},
	};

	/// Sets the active hyperlink with an OSC 8 escape code (`id` may be
	/// absent, `url` empty to clear it).
	fn set_link(screen: &mut Screen, url: &str, id: Option<&str>) {
		let mut sequence = format!("\x1b]8;id={};{url}", id.unwrap_or(""));
		sequence.push('\u{7}');
		screen.feed(sequence.as_bytes());
	}

	/// The hyperlink ids of one grid row.
	fn ids(screen: &Screen, row: usize) -> Vec<u32> {
		screen.grid[row]
			.cells()
			.iter()
			.map(|cell| cell.link())
			.collect()
	}

	#[test]
	fn printed_cells_carry_the_active_hyperlink() {
		let mut screen = Screen::new(5, 2);
		assert_eq!(ids(&screen, 0), [0, 0, 0, 0, 0]);
		// A wide character takes two cells, both linked.
		set_link(&mut screen, "wide-chars", Some("XX"));
		screen.feed("状".as_bytes());
		assert_eq!(ids(&screen, 0), [1, 1, 0, 0, 0]);
		assert_eq!(screen.hyperlink(1), Some("wide-chars"));
		// A different id and url is a different hyperlink; setting the same
		// pair again finds the same one, not a new id.
		set_link(&mut screen, "url-a", Some("a"));
		screen.feed(b"ab");
		set_link(&mut screen, "url-a", Some("a"));
		screen.feed(b"c");
		assert_eq!(screen.active_hyperlink(), 2);
		assert_eq!(screen.hyperlink(2), Some("url-a"));
		assert_eq!(ids(&screen, 0), [1, 1, 2, 2, 2]);
		// Clearing the link leaves the cells that already carry one alone.
		set_link(&mut screen, "", None);
		screen.feed(b"d");
		assert_eq!(ids(&screen, 0), [1, 1, 2, 2, 2]);
		assert_eq!(ids(&screen, 1), [0, 0, 0, 0, 0]);
		// The public runs carry the id, which is how a renderer finds the
		// link.
		let runs = screen.runs(0);
		assert!(runs.iter().any(|run| run.link == 1 && run.text == "状"), "{runs:?}");
		assert!(runs.iter().any(|run| run.link == 2 && run.text == "abc"), "{runs:?}");
	}

	#[test]
	fn malformed_osc8_is_ignored() {
		let mut screen = Screen::new(3, 2);
		// No `;` at all.
		screen.feed(b"\x1b]8moo\x07");
		assert_eq!(screen.active_hyperlink(), 0);
		screen.feed(b"\x1b]8;moo\x07");
		assert_eq!(screen.active_hyperlink(), 0);
		// The parameters are everything before the first `;` of the payload,
		// so the url may itself contain `;`; the first non-empty `id=` wins.
		screen.feed(b"\x1b]8;moo:x=z:id=xyz:id=abc;http://yay;.com\x07");
		screen.feed(b"a");
		// The same id and url is the same hyperlink.
		screen.feed(b"\x1b]8;id=xyz;http://yay;.com\x07");
		screen.feed(b"b");
		assert_eq!(ids(&screen, 0), [1, 1, 0]);
		assert_eq!(screen.hyperlink(1), Some("http://yay;.com"));
		// `id=` with an empty identifier counts as no id at all.
		screen.feed(b"\x1b[1;3H\x1b]8;id=;http://yay;.com\x07");
		screen.feed(b"c");
		assert_eq!(ids(&screen, 0), [1, 1, 2]);
	}

	#[test]
	fn identifiers_and_urls_are_truncated_like_kitty() {
		// The pool key is `<id truncated to 256 bytes>:<url>`, 2046 bytes
		// long at most.
		let mut screen = Screen::new(3, 2);
		let long = "u".repeat(2048);
		set_link(&mut screen, &long, None);
		screen.feed(b"a");
		assert_eq!(screen.hyperlink(1), Some("u".repeat(2045).as_str()));

		let mut screen = Screen::new(3, 2);
		set_link(&mut screen, &long, Some(&"i".repeat(300)));
		screen.feed(b"a");
		assert_eq!(screen.hyperlink(1), Some("u".repeat(2045 - 256).as_str()));
	}

	#[test]
	fn hyperlinks_can_be_disabled() {
		let config = Config { allow_hyperlinks: false, ..Config::default() };
		let mut screen = Screen::with_config(3, 2, config);
		set_link(&mut screen, "url", Some("id"));
		screen.feed(b"a");
		assert_eq!(screen.active_hyperlink(), 0);
		assert_eq!(ids(&screen, 0), [0, 0, 0]);
	}

	#[test]
	fn garbage_collection_renumbers_live_hyperlinks() {
		let mut screen = Screen::new(5, 3);
		set_link(&mut screen, "1", None);
		screen.feed(b"1");
		set_link(&mut screen, "2", None);
		screen.feed(b"2");
		set_link(&mut screen, "3", None);
		screen.feed(b"3");
		assert_eq!(ids(&screen, 0), [1, 2, 3, 0, 0]);
		// Overwrite the second cell with an unlinked character.
		screen.feed(b"\x1b[1;2H");
		set_link(&mut screen, "", None);
		screen.feed(b"X");
		assert_eq!(ids(&screen, 0), [1, 0, 3, 0, 0]);
		screen.garbage_collect_hyperlinks();
		// The used ids are renumbered in visit order, the dropped one is
		// gone.
		assert_eq!(ids(&screen, 0), [1, 0, 2, 0, 0]);
		assert_eq!(screen.hyperlink(1), Some("1"));
		assert_eq!(screen.hyperlink(2), Some("3"));
		assert_eq!(screen.hyperlink(3), None);
	}

	/// A screen 40 columns wide that printed `links` lines, each its number
	/// linked to it, then `plain` empty ones.
	fn linked_lines(links: usize, plain: usize, scrollback_lines: usize) -> Screen {
		let config = Config { scrollback_lines, ..Config::default() };
		let mut screen = Screen::with_config(40, 10, config);
		for i in 0..links {
			set_link(&mut screen, &format!("url{i}"), None);
			screen.feed(format!("{i}\r\n").as_bytes());
		}
		set_link(&mut screen, "", None);
		screen.feed("\r\n".repeat(plain).as_bytes());
		screen
	}

	/// Each kept line that shows a number, with the URL its link opens.
	fn opened(screen: &Screen) -> Vec<(String, Option<String>)> {
		(0..screen.scroll.history.len())
			.filter_map(|i| {
				let line = screen.scroll.history.get(i)?;
				let text: String = line
					.cells()
					.iter()
					.map(|cell| cell.ch())
					.filter(char::is_ascii_digit)
					.collect();
				let link = line.cells().first()?.link();
				(!text.is_empty()).then(|| (text, screen.hyperlink(link).map(str::to_owned)))
			})
			.collect()
	}

	/// An interactive resize parks the older scrollback until it settles: a
	/// collection meanwhile must renumber its links too, or they open
	/// whatever took their numbers.
	#[test]
	fn a_collection_during_an_interactive_resize_keeps_the_parked_links() {
		let mut screen = linked_lines(2000, 600, 10_000);
		screen.resize_interactive(39, 10);
		assert!(screen.scroll.deferred_history.is_some(), "the older lines are parked");
		set_link(&mut screen, "new", None);
		screen.feed(b"x");
		screen.garbage_collect_hyperlinks();
		screen.settle_reflow();
		let opened = opened(&screen);
		assert_eq!(opened.len(), 2000);
		for (line, url) in opened {
			assert_eq!(url, Some(format!("url{line}")));
		}
	}

	/// A mirror resolves the ids of the scrollback pages it asks for later
	/// with the links of its first snapshot, so a collection that gives links
	/// other ids has to change the generation it asks with.
	#[test]
	fn a_collection_that_renumbers_links_ends_a_mirrors_paging() {
		// The oldest linked lines left the scrollback, so the ids move up.
		let mut screen = linked_lines(500, 100, 400);
		let (generation, end) = (screen.history_generation(), screen.lines_pushed());
		screen.garbage_collect_hyperlinks();
		assert!(!screen.history_numbered_below(generation, end));
		// Nothing moves the second time: the mirror's pages still tile.
		let generation = screen.history_generation();
		screen.garbage_collect_hyperlinks();
		assert!(screen.history_numbered_below(generation, end));
	}

	#[test]
	fn garbage_collection_drops_links_that_left_the_screen() {
		let config = Config { scrollback_lines: 1, ..Config::default() };
		let mut screen = Screen::with_config(5, 3, config);
		set_link(&mut screen, "gone", None);
		screen.feed(b"a");
		set_link(&mut screen, "", None);
		// Scroll the line with the link out of the scrollback.
		for _ in 0..6 {
			screen.feed(b"\r\n");
		}
		screen.garbage_collect_hyperlinks();
		assert_eq!(screen.hyperlink(1), None);
		assert_eq!(screen.hyperlink(2), None);
		// A hyperlink still on the screen survives, renumbered, and the
		// active one is kept alive.
		set_link(&mut screen, "kept", None);
		screen.feed(b"b");
		screen.garbage_collect_hyperlinks();
		assert_eq!(screen.active_hyperlink(), 1);
		assert_eq!(screen.hyperlink(1), Some("kept"));
		assert_eq!(ids(&screen, 2), [1, 0, 0, 0, 0]);
	}

	#[test]
	fn garbage_collection_remaps_cold_scrollback_pages_preserving_urls() {
		let config = Config { scrollback_lines: 600, ..Config::default() };
		let mut screen = Screen::with_config(20, 4, config);
		// Push a dead link that scrolls out past `scrollback_lines`, then
		// several cold pages with links and link-free pages in between.
		set_link(&mut screen, "evicted", None);
		screen.feed(b"evict\r\n");
		set_link(&mut screen, "", None);
		for i in 0..700 {
			if i == 150 {
				set_link(&mut screen, "https://cold-one.example", None);
				screen.feed(b"one\r\n");
				set_link(&mut screen, "", None);
			} else if i == 450 {
				set_link(&mut screen, "https://cold-two.example", None);
				screen.feed("漢\r\n".as_bytes());
				set_link(&mut screen, "", None);
			} else {
				screen.feed(b"plain\r\n");
			}
		}
		set_link(&mut screen, "https://live.example", None);
		screen.feed(b"live");
		set_link(&mut screen, "", None);
		screen.garbage_collect_hyperlinks();
		// Evicted link is dropped; surviving cold and grid links are renumbered
		// 1..=3 in oldest-first visit order.
		assert_eq!(screen.hyperlink(1), Some("https://cold-one.example"));
		assert_eq!(screen.hyperlink(2), Some("https://cold-two.example"));
		assert_eq!(screen.hyperlink(3), Some("https://live.example"));
		assert_eq!(screen.hyperlink(4), None);
		let grid_link = screen.grid[3].cells()[0].link();
		assert_eq!(grid_link, 3);
		let mut cold_links = Vec::new();
		screen.scroll.history.visit(|line| {
			for cell in line.cells() {
				if cell.link() != 0 && cold_links.last() != Some(&cell.link()) {
					cold_links.push(cell.link());
				}
			}
		});
		assert_eq!(cold_links, vec![1, 2]);
	}

	/// Populates `screen` with `count` distinct live hyperlinks distributed
	/// across cold scrollback lines (100 cells per line) so high-occupancy pool
	/// tests run quickly without formatting 65k escape sequences.
	fn populate_scrollback_links(screen: &mut Screen, count: usize) {
		use crate::cell::{Cell, Line, Style};
		let mut next = 0usize;
		while next < count {
			let n = (count - next).min(100);
			let mut cells = Vec::with_capacity(n);
			for i in 0..n {
				let url = format!("https://h.example/{}", next + i);
				let id = screen
					.vt
					.links
					.id_for(b"", url.as_bytes())
					.expect("pool has room");
				cells.push(Cell::text('x', Style::DEFAULT, id));
			}
			screen.scroll.history.push_back(Line::from_cells(cells));
			next += n;
		}
		// Force cold paging beyond the hot tail.
		for _ in 0..300 {
			screen
				.scroll
				.history
				.push_back(Line::blank(10, crate::cell::Color::Default));
		}
	}

	#[test]
	fn high_occupancy_pool_preserves_scrollback_links_until_genuinely_full() {
		let config = Config { scrollback_lines: 2_000, ..Config::default() };
		let mut screen = Screen::with_config(20, 4, config);
		populate_scrollback_links(&mut screen, 63_000);
		assert_eq!(screen.vt.links.entries.len(), 63_001);

		// Re-activating an existing link succeeds without clearing scrollback.
		set_link(&mut screen, "https://h.example/0", None);
		assert_eq!(screen.active_hyperlink(), 1);
		assert_eq!(screen.hyperlink(63_000), Some("https://h.example/62999"));

		// Activating a new link while slots remain preserves every scrollback
		// link even when automatic collection runs.
		screen.vt.links.adds_since_gc = super::ADDS_BEFORE_GC;
		set_link(&mut screen, "https://fresh.example/new", None);
		let new_id = screen.active_hyperlink();
		assert_ne!(new_id, 0);
		assert_eq!(screen.hyperlink(new_id), Some("https://fresh.example/new"));
		assert_eq!(screen.hyperlink(1), Some("https://h.example/0"));
		assert_eq!(screen.hyperlink(63_000), Some("https://h.example/62999"));
	}

	#[test]
	fn full_pool_drops_scrollback_links_only_when_no_slot_remains() {
		let config = Config { scrollback_lines: 2_000, ..Config::default() };
		let mut screen = Screen::with_config(20, 4, config);
		// Reserve 1 slot for a live grid link and fill all remaining slots
		// (`MAX_HYPERLINKS - 2`, since id 0 is the placeholder) in scrollback.
		let scroll_links = super::MAX_HYPERLINKS - 2;
		populate_scrollback_links(&mut screen, scroll_links);
		set_link(&mut screen, "https://grid.example/keep", None);
		screen.feed(b"g");
		assert_eq!(screen.vt.links.entries.len(), super::MAX_HYPERLINKS);

		// Looking up an existing link at full capacity must still preserve all
		// scrollback links.
		set_link(&mut screen, "https://h.example/42", None);
		assert_eq!(screen.hyperlink(screen.active_hyperlink()), Some("https://h.example/42"));
		assert_eq!(screen.vt.links.entries.len(), super::MAX_HYPERLINKS);

		// Inserting one genuinely new link now exhausts the 16-bit pool,
		// dropping scrollback links while preserving the grid link.
		set_link(&mut screen, "https://overflow.example/new", None);
		let new_id = screen.active_hyperlink();
		assert_ne!(new_id, 0);
		assert_eq!(screen.hyperlink(new_id), Some("https://overflow.example/new"));
		let grid_link = screen.grid[0].cells()[0].link();
		assert_ne!(grid_link, 0);
		assert_eq!(screen.hyperlink(grid_link), Some("https://grid.example/keep"));
		assert_eq!(screen.vt.links.entries.len(), 3);

		// Snapshot save + restore and direct scrollback reads must both observe
		// every cleared cold-page cell with link id 0 (no dangling link ids).
		let snap = screen.scroll.history.save();
		let restored = crate::screen::scrollback::Scrollback::restore(snap).expect("valid snapshot");
		restored.visit(|line| {
			assert!(line.cells().iter().all(|c| c.link() == 0));
		});
		screen.scroll.history.visit(|line| {
			assert!(line.cells().iter().all(|c| c.link() == 0));
		});
	}

	/// A restored page whose segments decode one way as snapshot wire bytes
	/// and another as the live format: read as live, its first cell's text
	/// hides a line with a segment of `0x5555_5555_5555_5556` cells, whose
	/// size times three wraps to 2.
	#[test]
	fn a_restored_page_with_live_only_segments_saves_as_it_reads() {
		// The varint of 0x5555_5555_5555_5556, itself valid UTF-8.
		const HUGE: [u8; 9] = [0xd6, 0xaa, 0xd5, 0xaa, 0xd5, 0xaa, 0xd5, 0xaa, 0x55];
		// A line of 0x5555… cells: its cell count, a wide-pair segment, that
		// segment's cell count and 44 bytes of text.
		let mut hidden = HUGE.to_vec();
		hidden.push(0x20);
		hidden.extend(HUGE);
		hidden.push(44);
		hidden.extend([b'x'; 44]);
		// One line of two cells in a wide-pair segment linked to 1: a wide 'A',
		// then a NUL with `hidden` as its combining marks.
		let mut raw = vec![0, 2, 0x24, 1, 2, 1, b'A', 4, 0, hidden.len() as u8];
		raw.extend(hidden);
		raw.extend([0, 0].repeat(PAGE - 1));
		let history = pb::History {
			cols: 20,
			pages: vec![Codec::Deflate.compress(&raw).into_vec()],
			hot: pack_lines(&[]).into_vec(),
			landmarks: vec![pb::Landmarks::default()],
			..pb::History::default()
		};

		let config = Config { scrollback_lines: 2_000, ..Config::default() };
		let mut screen = Screen::with_config(20, 4, config.clone());
		screen
			.restore_history(&history.encode_to_vec())
			.expect("pages stay packed");
		// Filling the pool drops the scrollback's links without unpacking.
		populate_scrollback_links(&mut screen, super::MAX_HYPERLINKS - 1);
		set_link(&mut screen, "https://overflow.example/new", None);

		let saved = screen.save_history();
		let mut copy = Screen::with_config(20, 4, config);
		copy.restore_history(&saved).expect("a valid snapshot");
		let lines = |screen: &Screen| {
			let mut lines = Vec::new();
			screen.scroll.history.visit(|line| lines.push(line.clone()));
			lines
		};
		assert_eq!(lines(&copy), lines(&screen));
	}

	#[test]
	fn one_linked_cold_page_does_not_allow_unbounded_churn() {
		let config = Config { scrollback_lines: 1_000, ..Config::default() };
		let mut screen = Screen::with_config(20, 4, config);
		set_link(&mut screen, "https://historical.example/only", None);
		screen.feed(b"kept\r\n");
		set_link(&mut screen, "", None);
		for _ in 0..400 {
			screen.feed(b"plain\r\n");
		}
		assert!(screen.scroll.history.has_linked_cold_pages());

		// Churn 12,000 large unprinted hyperlinks (~3 KiB each = ~36 MiB if
		// uncollected); automatic GC must keep the pool small while preserving
		// the historical cold link.
		let pad = "a".repeat(1_500);
		for i in 0..12_000 {
			let url = format!("https://churn.example/{i}/{pad}");
			set_link(&mut screen, &url, None);
		}
		assert!(
			screen.vt.links.entries.len() < super::ADDS_BEFORE_GC,
			"expected churn to be collected, got {} entries",
			screen.vt.links.entries.len()
		);
		assert_eq!(screen.hyperlink(1), Some("https://historical.example/only"));
	}

	#[test]
	fn a_restored_key_held_by_several_ids_is_found_at_the_last() {
		let (repeated, other) = (b"a:https://twice.example", b"b:https://once.example");
		let mut keys = vec![repeated.to_vec(); 1_000];
		keys[1] = other.to_vec();
		let mut pool = HyperlinkPool::from_keys(keys.clone());
		assert_eq!(pool.get(repeated), Some(1_000));
		assert_eq!(pool.get(other), Some(2));
		assert!(pool.keys().eq(keys.iter().map(Vec::as_slice)), "every id keeps its key");
		assert_eq!(pool.url(1), Some("https://twice.example"));
		// Probing costs what the taken slots do: one per key, not per id.
		assert_eq!(pool.index.slots.iter().filter(|&&id| id != 0).count(), 2);

		// The index grows past its first size without changing the answer.
		let size = pool.index.slots.len();
		for n in 0..2_000 {
			let url = format!("https://new.example/{n}");
			assert_eq!(pool.id_for(b"", url.as_bytes()), Some(1_001 + n));
		}
		assert!(pool.index.slots.len() > size);
		assert_eq!(pool.get(repeated), Some(1_000));
	}

	#[test]
	fn non_utf8_url_and_identity_gc_preserve_lookup() {
		let mut screen = Screen::new(8, 2);
		screen.feed(b"\x1b]8;id=bad;https://x.io/\xff\xfe\x07a\x1b]8;;\x07");
		assert_eq!(screen.hyperlink(1), Some("https://x.io/\u{fffd}\u{fffd}"));
		screen.garbage_collect_hyperlinks();
		assert_eq!(screen.hyperlink(1), Some("https://x.io/\u{fffd}\u{fffd}"));
		assert_eq!(ids(&screen, 0)[0], 1);
	}
}

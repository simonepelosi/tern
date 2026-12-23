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

/// How many ids may be added before a compaction is considered.
const ADDS_BEFORE_GC: u32 = 8192;

/// One pooled hyperlink inside [`HyperlinkPool::arena`].
///
/// The pool stores every `<id>:<url>` key once in `arena`
/// (`key_off..key_off+key_len`) rather than three separate heap allocations per
/// link (`Entry.key`, `Entry.url`, and a cloned `HashMap` key). When the URL
/// bytes are valid UTF-8 (the common case), `url()` borrows directly from
/// `arena` with zero extra storage; invalid UTF-8 URLs set `url_pos = u16::MAX`
/// and store their lossily decoded form in [`HyperlinkPool::lossy`] keyed by
/// id.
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
/// (`0` = empty slot). Backed by `Vec<u16>` (2 bytes/slot) instead of
/// `HashMap<Vec<u8>, u32>` (~80+ bytes/entry).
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
			while self.slots[slot] != 0 {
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
		// `count` includes the newly pushed entry (id 1..len).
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
	/// Entries by id; index 0 is the "no hyperlink" placeholder.
	entries:       Vec<Entry>,
	/// Contiguous byte arena holding all `<id>:<url>` keys.
	arena:         Vec<u8>,
	/// Rare fallback for keys whose URL bytes are not valid UTF-8: `(id,
	/// decoded)`.
	lossy:         Vec<(u16, String)>,
	/// Hash table indexing `entries[1..]` by key bytes.
	index:         Index,
	/// Ids added since the last compaction.
	adds_since_gc: u32,
	/// Next `adds_since_gc` threshold before attempting another periodic GC.
	/// Starts at [`ADDS_BEFORE_GC`] and backs off when a GC reclaims few ids
	/// (i.e. links are still live in scrollback) so dense link streams do not
	/// decompress and re-pack all 200k scrollback lines every 8k links; resets
	/// to [`ADDS_BEFORE_GC`] as soon as a GC reclaims substantial space.
	next_gc_adds:  u32,
}

impl HyperlinkPool {
	/// An empty pool (`id 0` is already taken).
	pub(super) fn new() -> Self {
		Self {
			entries:       Vec::new(),
			arena:         Vec::new(),
			lossy:         Vec::new(),
			index:         Index::default(),
			adds_since_gc: 0,
			next_gc_adds:  ADDS_BEFORE_GC,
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
		let total_bytes: usize = keys.iter().map(Vec::len).sum();
		pool.entries.reserve(keys.len());
		pool.arena.reserve(total_bytes);
		for key in keys {
			let _ = pool.push_raw(&key);
		}
		pool.adds_since_gc = 0;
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
		let entry = self.entries.get(id as usize)?;
		if entry.url_pos == u16::MAX {
			let id16 = id as u16;
			return self
				.lossy
				.binary_search_by_key(&id16, |(k, _)| *k)
				.ok()
				.map(|i| self.lossy[i].1.as_str());
		}
		let key = entry_key(*entry, &self.arena);
		let url_bytes = &key[usize::from(entry.url_pos)..];
		// Validated on insertion when `url_pos != u16::MAX`.
		std::str::from_utf8(url_bytes).ok()
	}

	/// Appends a pre-built truncated key into the pool without checking for
	/// duplicates. Appends a pre-built truncated key into `entries`/`arena`
	/// without inserting into `index` yet (call [`Index::rebuild`] once after
	/// bulk compaction).
	fn push_unindexed(&mut self, key: &[u8]) -> Option<u32> {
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
		let url_start = key.iter().position(|&b| b == b':').map_or(0, |i| i + 1);
		let url_pos = match String::from_utf8_lossy(&key[url_start..]) {
			Cow::Borrowed(_) => url_start as u16,
			Cow::Owned(decoded) => {
				self.lossy.push((new_id, decoded));
				u16::MAX
			},
		};
		self
			.entries
			.push(Entry { key_off, key_len: key.len() as u16, url_pos });
		Some(u32::from(new_id))
	}

	/// Appends a pre-built truncated key into the pool without checking for
	/// duplicates.
	fn push_raw(&mut self, key: &[u8]) -> Option<u32> {
		let new_id = self.push_unindexed(key)?;
		let key = entry_key(self.entries[new_id as usize], &self.arena);
		self
			.index
			.insert(new_id as u16, key, &self.entries, &self.arena);
		self.adds_since_gc += 1;
		Some(new_id)
	}

	/// The id for (`id`, `url`), adding it to the pool if new. `None` when
	/// the pool is full even after discarding scrollback hyperlinks.
	fn id_for(&mut self, id: &[u8], url: &[u8]) -> Option<u32> {
		let id_len = id.len().min(MAX_ID_LEN);
		let url_len = url.len().min(MAX_KEY_LEN - (id_len + 1));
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
		if let Some(found) = self.index.get(key, &self.entries, &self.arena) {
			return Some(found);
		}
		self.push_raw(key)
	}

	/// Whether the pool is close to full, or enough hyperlinks were added
	/// that a compaction is worth doing (kitty collects every 8192
	/// additions).
	const fn needs_collection(&self) -> bool {
		self.entries.len() >= MAX_HYPERLINKS - 1 || self.adds_since_gc > self.next_gc_adds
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

	/// Replaces the pool with the compacted one built by the caller.
	fn replace(&mut self, mut compacted: Self, prev_count: usize) {
		compacted.adds_since_gc = 0;
		compacted.entries.shrink_to_fit();
		compacted.arena.shrink_to_fit();
		compacted.lossy.shrink_to_fit();
		let count = compacted.entries.len().saturating_sub(1);
		// If compaction freed < 25% of the pool (links are genuinely live in
		// scrollback), double the periodic GC interval up to the pool ceiling
		// so we don't repeatedly unpack and repack 200k lines to save 1%.
		let freed = prev_count.saturating_sub(count);
		compacted.next_gc_adds = if freed * 4 >= prev_count.max(1) {
			ADDS_BEFORE_GC
		} else {
			(self.next_gc_adds.saturating_mul(2)).min(MAX_HYPERLINKS as u32)
		};
		if count > 0 {
			let needed = (count.saturating_mul(3) / 2).max(16).next_power_of_two();
			compacted
				.index
				.rebuild(needed, &compacted.entries, &compacted.arena);
		}
		*self = compacted;
	}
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
		if self.vt.links.needs_collection() {
			self.compact_hyperlinks(true, true);
		}
		self.vt.active_link = if let Some(new_id) = self.vt.links.id_for(id, url) {
			new_id
		} else {
			// Still full: drop the scrollback's hyperlinks (kitty does the
			// same) and try once more.
			self.compact_hyperlinks(false, true);
			self.vt.links.id_for(id, url).unwrap_or(0)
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
			return;
		}
		if clear_active {
			self.vt.active_link = 0;
		}
		// Dense remapping table indexed by old id: 0 = unseen, u16::MAX = dropped
		// (0), otherwise the new 1-based id. `surviving[new]` records the old id
		// in visit order without allocating or copying any arena bytes during the
		// scan.
		let old_len = self.vt.links.entries.len();
		let mut map = vec![0u16; old_len];
		let mut surviving: Vec<u16> = vec![0];
		// A hyperlink set but not yet printed is not referenced by any cell,
		// so it would be dropped and `active_link` left dangling; keep it.
		if self.vt.active_link != 0 {
			let old = self.vt.active_link as usize;
			if old < old_len && surviving.len() < MAX_HYPERLINKS {
				let new = surviving.len() as u16;
				surviving.push(old as u16);
				map[old] = new;
				self.vt.active_link = u32::from(new);
			} else {
				self.vt.active_link = 0;
			}
		}
		if preserve_history {
			self
				.scroll
				.history
				.for_each_linked_mut(|line| remap_line(line, &mut map, &mut surviving));
			// Folded and over-budget lines come back into the scrollback.
			self
				.shell
				.elided
				.for_each_mut(&mut |line| remap_line(line, &mut map, &mut surviving));
		} else {
			// Not preserving them would otherwise leave the scrollback's ids
			// pointing at unrelated hyperlinks of the new pool; kitty leaves
			// them dangling, we clear them.
			let mut clear = |line: &mut Line| {
				if line.cells().iter().all(|c| c.link() == 0) {
					return false;
				}
				for cell in line.cells_mut() {
					cell.set_link(0);
				}
				true
			};
			self.scroll.history.for_each_linked_mut(&mut clear);
			self.shell.elided.for_each_mut(&mut clear);
		}
		if let Some(main) = &mut self.scroll.main_stash {
			for line in main.iter_mut() {
				remap_line(line, &mut map, &mut surviving);
			}
		}
		for line in &mut self.grid {
			remap_line(line, &mut map, &mut surviving);
		}
		let prev_count = old_len.saturating_sub(1);
		// If every entry survived with the exact same id (nothing was freed or
		// renumbered), keep the existing pool with zero arena reallocation.
		if surviving.len() == old_len
			&& surviving
				.iter()
				.enumerate()
				.skip(1)
				.all(|(new, &old)| usize::from(old) == new)
		{
			self.vt.links.adds_since_gc = 0;
			self.vt.links.next_gc_adds =
				(self.vt.links.next_gc_adds.saturating_mul(2)).min(MAX_HYPERLINKS as u32);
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
		self.vt.links.replace(next_pool, prev_count);
	}
}

/// Renumbers the hyperlink of every cell of `line`, adding the old ids it
/// meets to `surviving` as `1, 2, …` in visit order (as kitty does); true
/// when an id changed.
fn remap_line(line: &mut Line, map: &mut [u16], surviving: &mut Vec<u16>) -> bool {
	if line.cells().iter().all(|c| c.link() == 0) {
		return false;
	}
	let mut changed = false;
	for cell in line.cells_mut() {
		let old = cell.link();
		if old == 0 {
			continue;
		}
		let mapped = map.get(old as usize).copied().unwrap_or(u16::MAX);
		if mapped != 0 {
			let new = if mapped == u16::MAX {
				0
			} else {
				u32::from(mapped)
			};
			if new != old {
				changed = true;
				cell.set_link(new);
			}
			continue;
		}
		let new = if surviving.len() < MAX_HYPERLINKS {
			let id = surviving.len() as u16;
			surviving.push(old as u16);
			id
		} else {
			u16::MAX
		};
		if let Some(slot) = map.get_mut(old as usize) {
			*slot = new;
		}
		let new_u32 = if new == u16::MAX { 0 } else { u32::from(new) };
		if new_u32 != old {
			changed = true;
			cell.set_link(new_u32);
		}
	}
	changed
}

#[cfg(test)]
mod tests {
	use super::Screen;
	use crate::config::Config;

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
	fn non_utf8_url_and_identity_gc_preserve_lookup() {
		let mut screen = Screen::new(8, 2);
		screen.feed(b"\x1b]8;id=bad;https://x.io/\xff\xfe\x07a\x1b]8;;\x07");
		assert_eq!(screen.hyperlink(1), Some("https://x.io/\u{fffd}\u{fffd}"));
		// Identity GC keeps ids and lossy URLs intact.
		screen.garbage_collect_hyperlinks();
		assert_eq!(screen.hyperlink(1), Some("https://x.io/\u{fffd}\u{fffd}"));
		assert_eq!(ids(&screen, 0)[0], 1);
	}
}

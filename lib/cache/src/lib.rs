//! A weighted least-recently-used cache, [`Lru`]: each entry carries a cost
//! (its weight), and once the total passes the budget the entries used
//! longest ago go.
//!
//! ```
//! use stencil_cache::Lru;
//!
//! let mut lru = Lru::new(4);
//! lru.insert("a", 1, 2);
//! lru.insert("b", 2, 2);
//! lru.get("a"); // "b" is now the least recently used
//! lru.insert("c", 3, 2); // over budget: "b" goes
//! assert!(lru.contains_key("a") && lru.contains_key("c"));
//! assert!(!lru.contains_key("b"));
//! assert_eq!(lru.weight(), 4);
//! ```

use std::{borrow::Borrow, collections::VecDeque, hash::Hash};

use stencil_hash::HashMap;

/// A least-recently-used cache holding at most `budget` total weight.
///
/// A weight is fixed when the entry is inserted; mutating a value through
/// [`Lru::get`] or [`Lru::retain`] does not change it.
pub struct Lru<K, V> {
	/// The use stamp, weight and value, by key.
	map:    HashMap<K, (u64, usize, V)>,
	/// Uses as `(stamp, key)`, oldest first. A use is stale once its key's
	/// stamp moved on or the key left; stale uses are skipped and, past twice
	/// the kept keys, swept, so a use costs O(1) amortized.
	log:    VecDeque<(u64, K)>,
	/// The next use stamp.
	stamp:  u64,
	/// The sum of the kept weights.
	weight: usize,
	/// The most total weight kept.
	budget: usize,
}

impl<K: Eq + Hash + Clone, V> Lru<K, V> {
	/// An empty cache keeping at most `budget` total weight.
	pub fn new(budget: usize) -> Self {
		Self { map: HashMap::default(), log: VecDeque::new(), stamp: 0, weight: 0, budget }
	}

	/// The value under `key`, now the most recently used.
	pub fn get<Q>(&mut self, key: &Q) -> Option<&mut V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		let owned = self.map.get_key_value(key)?.0.clone();
		let stamp = self.next();
		self.sweep();
		self.log.push_back((stamp, owned));
		let entry = self.map.get_mut(key)?;
		entry.0 = stamp;
		Some(&mut entry.2)
	}

	/// The value under `key`, without counting as a use.
	pub fn peek<Q>(&self, key: &Q) -> Option<&V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		self.map.get(key).map(|e| &e.2)
	}

	/// Whether `key` is kept, without counting as a use.
	pub fn contains_key<Q>(&self, key: &Q) -> bool
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		self.map.contains_key(key)
	}

	/// Keeps `value` of `weight` under `key` as the most recently used,
	/// then drops the least recently used entries while the total weight
	/// passes the budget. Returns the value `key` held before.
	///
	/// A value heavier than the whole budget is not stored (it is dropped);
	/// `key` stops holding what it did, which is returned.
	pub fn insert(&mut self, key: K, value: V, weight: usize) -> Option<V> {
		if weight > self.budget {
			return self.take(&key);
		}
		let stamp = self.next();
		self.log.push_back((stamp, key.clone()));
		let old = self.map.insert(key, (stamp, weight, value));
		let old = old.map(|(_, w, v)| {
			self.weight -= w;
			v
		});
		// The new entry is last in the log. Make room among the older
		// entries before adding its weight, even if the budget is usize::MAX.
		self.evict(self.budget - weight);
		self.weight += weight;
		self.sweep();
		old
	}

	/// Drops the entry under `key`, returning its value.
	pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		let value = self.take(key);
		self.sweep();
		value
	}

	/// Drops the least recently used entry, returning it.
	pub fn pop_lru(&mut self) -> Option<(K, V)> {
		while let Some((stamp, key)) = self.log.pop_front() {
			if self.map.get(&key).is_some_and(|e| e.0 == stamp)
				&& let Some((_, weight, value)) = self.map.remove(&key)
			{
				self.weight -= weight;
				return Some((key, value));
			}
		}
		None
	}

	/// Keeps the entries `f` returns `true` for, in no particular order;
	/// recency is untouched.
	pub fn retain(&mut self, mut f: impl FnMut(&K, &mut V) -> bool) {
		let weight = &mut self.weight;
		self.map.retain(|k, (_, w, v)| {
			let keep = f(k, v);
			if !keep {
				*weight -= *w;
			}
			keep
		});
		self.sweep();
	}

	/// How many entries are kept.
	pub fn len(&self) -> usize {
		self.map.len()
	}

	/// Whether nothing is kept.
	pub fn is_empty(&self) -> bool {
		self.map.is_empty()
	}

	/// The total weight kept.
	pub const fn weight(&self) -> usize {
		self.weight
	}

	/// The most total weight kept.
	pub const fn budget(&self) -> usize {
		self.budget
	}

	/// Sets the budget, dropping the least recently used entries until the
	/// kept weight fits it.
	pub fn set_budget(&mut self, budget: usize) {
		self.budget = budget;
		self.evict(budget);
		self.sweep();
	}

	/// Drops every entry.
	pub fn clear(&mut self) {
		self.map.clear();
		self.log.clear();
		self.weight = 0;
	}

	/// A fresh use stamp.
	const fn next(&mut self) -> u64 {
		let stamp = self.stamp;
		self.stamp += 1;
		stamp
	}

	/// Drops the entry under `key` without sweeping the log.
	fn take<Q>(&mut self, key: &Q) -> Option<V>
	where
		K: Borrow<Q>,
		Q: Eq + Hash + ?Sized,
	{
		let (_, weight, value) = self.map.remove(key)?;
		self.weight -= weight;
		Some(value)
	}

	/// Drops the least recently used entries until the weight fits `limit`.
	fn evict(&mut self, limit: usize) {
		while self.weight > limit && self.pop_lru().is_some() {}
	}

	/// Drops the stale uses once they outnumber the kept keys.
	fn sweep(&mut self) {
		if self.log.len() > 2 * self.map.len() + 64 {
			let map = &self.map;
			self
				.log
				.retain(|(stamp, key)| map.get(key).is_some_and(|e| e.0 == *stamp));
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The keys in eviction order, draining the cache.
	fn drain(lru: &mut Lru<u32, u32>) -> Vec<u32> {
		std::iter::from_fn(|| lru.pop_lru().map(|(k, _)| k)).collect()
	}

	#[test]
	fn evicts_least_recently_used_first() {
		let mut lru = Lru::new(3);
		for k in 1..=3 {
			lru.insert(k, k, 1);
		}
		lru.get(&1);
		lru.insert(4, 4, 1);
		assert!(!lru.contains_key(&2));
		assert_eq!(drain(&mut lru), [3, 1, 4]);
	}

	#[test]
	fn peek_and_contains_do_not_promote() {
		let mut lru = Lru::new(2);
		lru.insert(1, 10, 1);
		lru.insert(2, 20, 1);
		assert_eq!(lru.peek(&1), Some(&10));
		assert!(lru.contains_key(&1));
		lru.insert(3, 30, 1);
		assert!(!lru.contains_key(&1));
		assert_eq!(lru.len(), 2);
	}

	#[test]
	fn get_returns_a_mutable_value() {
		let mut lru = Lru::new(2);
		lru.insert(1, 10, 1);
		*lru.get(&1).unwrap() += 1;
		assert_eq!(lru.peek(&1), Some(&11));
		assert!(lru.get(&9).is_none());
	}

	#[test]
	fn evicts_until_the_weight_fits() {
		let mut lru = Lru::new(10);
		lru.insert(1, 1, 4);
		lru.insert(2, 2, 4);
		lru.insert(3, 3, 3);
		assert_eq!(lru.weight(), 7);
		assert_eq!(drain(&mut lru), [2, 3]);
		assert_eq!(lru.weight(), 0);

		lru.insert(1, 1, 3);
		lru.insert(2, 2, 3);
		lru.insert(3, 3, 3);
		lru.insert(4, 4, 10);
		assert_eq!(lru.len(), 1);
		assert_eq!(lru.weight(), 10);
		assert!(lru.contains_key(&4));
	}

	#[test]
	fn evicts_when_the_combined_weight_exceeds_usize() {
		let heavy = usize::MAX / 2 + 1;
		let mut lru = Lru::new(heavy + 5);
		lru.insert(1, 1, heavy);
		lru.insert(2, 2, 5);
		lru.insert(3, 3, heavy);
		assert_eq!(lru.weight(), heavy + 5);
		assert_eq!(drain(&mut lru), [2, 3]);
		assert_eq!(lru.weight(), 0);
	}

	#[test]
	fn replacing_at_the_weight_limit_only_evicts_the_excess() {
		let mut lru = Lru::new(usize::MAX);
		lru.insert(1, 10, usize::MAX - 1);
		lru.insert(2, 20, 1);
		assert_eq!(lru.insert(1, 11, usize::MAX - 1), Some(10));
		assert_eq!(lru.weight(), usize::MAX);
		assert_eq!(lru.peek(&2), Some(&20));

		assert_eq!(lru.insert(1, 12, usize::MAX), Some(11));
		assert_eq!(lru.weight(), usize::MAX);
		assert_eq!(lru.pop_lru(), Some((1, 12)));
		assert_eq!(lru.weight(), 0);
	}

	#[test]
	fn replacing_adjusts_the_weight_and_returns_the_old_value() {
		let mut lru = Lru::new(10);
		assert_eq!(lru.insert(1, 10, 6), None);
		assert_eq!(lru.insert(1, 11, 2), Some(10));
		assert_eq!(lru.weight(), 2);
		assert_eq!(lru.len(), 1);
		assert_eq!(lru.peek(&1), Some(&11));
	}

	#[test]
	fn replacing_promotes() {
		let mut lru = Lru::new(2);
		lru.insert(1, 1, 1);
		lru.insert(2, 2, 1);
		lru.insert(1, 11, 1);
		lru.insert(3, 3, 1);
		assert!(lru.contains_key(&1) && lru.contains_key(&3));
		assert!(!lru.contains_key(&2));
	}

	#[test]
	fn an_oversized_entry_is_not_stored() {
		let mut lru = Lru::new(5);
		lru.insert(1, 1, 2);
		lru.insert(2, 2, 2);
		assert_eq!(lru.insert(3, 3, 6), None);
		assert!(!lru.contains_key(&3));
		assert_eq!((lru.len(), lru.weight()), (2, 4));

		// Replacing with one drops what the key held.
		assert_eq!(lru.insert(1, 9, 6), Some(1));
		assert!(!lru.contains_key(&1));
		assert_eq!((lru.len(), lru.weight()), (1, 2));
		assert_eq!(drain(&mut lru), [2]);
	}

	#[test]
	fn a_zero_budget_keeps_only_weightless_entries() {
		let mut lru = Lru::new(0);
		lru.insert(1, 1, 1);
		assert!(lru.is_empty());
		lru.insert(2, 2, 0);
		assert_eq!(lru.len(), 1);
	}

	#[test]
	fn many_gets_of_one_key_keep_the_log_bounded() {
		let mut lru = Lru::new(8);
		for k in 0..4 {
			lru.insert(k, k, 1);
		}
		for _ in 0..10_000 {
			lru.get(&0);
			assert!(lru.log.len() <= 2 * lru.map.len() + 65);
		}
		assert_eq!(lru.len(), 4);
		// The stale uses did not disturb the order.
		assert_eq!(drain(&mut lru), [1, 2, 3, 0]);
	}

	#[test]
	fn many_replacements_keep_the_log_bounded() {
		let mut lru = Lru::new(4);
		for i in 0..10_000 {
			lru.insert(i % 3, i, 1);
			assert!(lru.log.len() <= 2 * lru.map.len() + 65);
		}
		assert_eq!(lru.len(), 3);
		assert_eq!(lru.weight(), 3);
	}

	#[test]
	fn remove_keeps_the_weight_consistent() {
		let mut lru = Lru::new(10);
		lru.insert(1, 10, 3);
		lru.insert(2, 20, 4);
		assert_eq!(lru.remove(&1), Some(10));
		assert_eq!(lru.remove(&1), None);
		assert_eq!(lru.weight(), 4);
		// The removed key's use is skipped on eviction.
		lru.insert(1, 11, 3);
		lru.insert(3, 30, 3);
		assert_eq!(lru.weight(), 10);
		assert_eq!(drain(&mut lru), [2, 1, 3]);
	}

	#[test]
	fn remove_of_many_keys_keeps_the_log_bounded() {
		let mut lru = Lru::new(usize::MAX);
		for round in 0..100 {
			for k in 0..100 {
				lru.insert(k, round, 1);
			}
			for k in 0..100 {
				lru.remove(&k);
			}
			assert!(lru.log.len() <= 2 * lru.map.len() + 64);
		}
		assert!(lru.is_empty());
		assert_eq!(lru.weight(), 0);
	}

	#[test]
	fn retain_keeps_the_weight_consistent() {
		let mut lru = Lru::new(100);
		for k in 0..10 {
			lru.insert(k, k, k as usize + 1);
		}
		lru.retain(|k, v| {
			*v += 100;
			k % 2 == 0
		});
		assert_eq!(lru.len(), 5);
		assert_eq!(lru.weight(), 1 + 3 + 5 + 7 + 9);
		assert_eq!(lru.peek(&4), Some(&104));
		assert_eq!(drain(&mut lru), [0, 2, 4, 6, 8]);
	}

	#[test]
	fn set_budget_evicts() {
		let mut lru = Lru::new(10);
		for k in 0..5 {
			lru.insert(k, k, 2);
		}
		lru.get(&0);
		lru.set_budget(4);
		assert_eq!(lru.budget(), 4);
		assert_eq!(lru.weight(), 4);
		assert_eq!(drain(&mut lru), [4, 0]);
	}

	#[test]
	fn clear_empties_everything() {
		let mut lru = Lru::new(10);
		lru.insert(1, 1, 3);
		lru.get(&1);
		lru.clear();
		assert!(lru.is_empty());
		assert_eq!(lru.weight(), 0);
		assert!(lru.log.is_empty());
		assert!(lru.pop_lru().is_none());
		lru.insert(1, 1, 10);
		assert_eq!(lru.weight(), 10);
	}

	#[test]
	fn borrowed_keys_look_up() {
		let mut lru: Lru<String, u32> = Lru::new(2);
		lru.insert("a".to_owned(), 1, 1);
		assert_eq!(lru.peek("a"), Some(&1));
		assert_eq!(lru.get("a").copied(), Some(1));
		assert_eq!(lru.remove("a"), Some(1));
	}
}

//! The elements by the classes and attribute values they carry.
//!
//! When a feature an ancestor compound tests changes on an element, the
//! descendants its active subjects select re-match
//! ([`super::matching::ActiveSubject`]). Nearly every subject names a class or
//! an attribute value few elements carry: looking those up costs what they
//! number, where testing each element below the change costs what the document
//! holds. Moving focus between two long chats activates a hundred subjects
//! that select a few parts of their composers.

use indexmap::IndexSet;
use stencil_hash::{FixedState, HashMap};

use super::{MatchSig, value_hash};
use crate::{
	Atom, Dirty, NodeId, Nodes,
	css::{AttrOp, AttrSelector},
};

/// The most entries a small carrier list checks at once.
const COMPACT_AT: usize = 32;

/// Elements by class and by tested attribute value, as of their last match
/// ([`MatchSig`]). One whose features changed since is marked and re-matches
/// by itself, so a lookup need not know the new ones.
#[derive(Debug, Default)]
pub(super) struct ElementIndex {
	classes: HashMap<Atom, Carriers>,
	/// By name (`id` included), with an entry for each one selectors test.
	attrs:   HashMap<Atom, Values>,
	/// The most nodes the document held since the index was last built.
	peak:    usize,
}

/// Candidates carrying one feature. Lookups must still test them: a candidate
/// may have been freed or no longer carry the feature.
#[derive(Debug)]
pub(super) struct Carriers(CarrierList);

#[derive(Debug)]
enum CarrierList {
	Small(Vec<NodeId>),
	Large(Box<LargeCarriers>),
}

/// Deduplicates on insertion so pruning can advance a little at a time.
#[derive(Debug)]
struct LargeCarriers {
	nodes: IndexSet<NodeId, FixedState>,
	next:  usize,
}

impl Default for Carriers {
	fn default() -> Self {
		Self(CarrierList::Small(Vec::new()))
	}
}

impl Carriers {
	const EMPTY: &'static Self = &Self(CarrierList::Small(Vec::new()));

	/// The number of candidates a lookup would test.
	pub fn len(&self) -> usize {
		match &self.0 {
			CarrierList::Small(nodes) => nodes.len(),
			CarrierList::Large(list) => list.nodes.len(),
		}
	}

	/// Visits candidates without copying the list.
	pub fn iter(&self) -> impl Iterator<Item = NodeId> + '_ {
		let (small, large): (&[NodeId], _) = match &self.0 {
			CarrierList::Small(nodes) => (nodes.as_slice(), None),
			CarrierList::Large(list) => (&[], Some(list.nodes.iter())),
		};
		small.iter().chain(large.into_iter().flatten()).copied()
	}

	/// Adds `node`, spreading pruning of a large list over successive writes.
	fn push(&mut self, node: NodeId, carries: impl Fn(NodeId) -> bool) {
		match &mut self.0 {
			CarrierList::Small(nodes) => {
				if nodes.len() == COMPACT_AT {
					nodes.sort_unstable();
					nodes.dedup();
					nodes.retain(|&e| carries(e));
					if nodes.len() * 2 >= COMPACT_AT {
						let mut indexed =
							IndexSet::with_capacity_and_hasher(nodes.len() + 1, FixedState::default());
						indexed.extend(nodes.iter().copied());
						indexed.insert(node);
						self.0 = CarrierList::Large(Box::new(LargeCarriers { nodes: indexed, next: 0 }));
						return;
					}
				}
				nodes.push(node);
			},
			CarrierList::Large(list) => {
				// Check more than we can add so the cursor catches up with
				// new entries and makes it back around to older ones.
				for _ in 0..2 {
					if list.next >= list.nodes.len() {
						list.next = 0;
					}
					let Some(&candidate) = list.nodes.get_index(list.next) else {
						break;
					};
					if carries(candidate) {
						list.next += 1;
					} else {
						list.nodes.swap_remove_index(list.next);
					}
				}
				list.nodes.insert(node);
			},
		}
	}

	/// Finds one carrier, discarding stale entries in its way. Sweeping the
	/// value map need not visit the rest of a live bucket.
	fn has_live(&mut self, carries: impl Fn(NodeId) -> bool) -> bool {
		loop {
			let last = match &self.0 {
				CarrierList::Small(nodes) => nodes.last(),
				CarrierList::Large(list) => list.nodes.last(),
			};
			let Some(&node) = last else { return false };
			if carries(node) {
				return true;
			}
			match &mut self.0 {
				CarrierList::Small(nodes) => {
					nodes.pop();
				},
				CarrierList::Large(list) => {
					list.nodes.pop();
				},
			}
		}
	}
}

/// The elements carrying one attribute, by its value.
#[derive(Debug, Default)]
struct Values {
	by_value: HashMap<Box<str>, Carriers>,
	bound:    usize,
}

impl Values {
	/// Adds `node` under `value`, first dropping the values no element
	/// carries any more when their number has doubled since it last did (a
	/// counter's attribute takes ever new ones).
	fn push(&mut self, node: NodeId, value: &str, carries: impl Fn(NodeId, u64) -> bool) {
		if let Some(carriers) = self.by_value.get_mut(value) {
			let hash = value_hash(value);
			carriers.push(node, |e| carries(e, hash));
			return;
		}
		if self.by_value.len() >= self.bound.max(COMPACT_AT) {
			self.by_value.retain(|value, carriers| {
				let hash = value_hash(value);
				carriers.has_live(|e| carries(e, hash))
			});
			self.bound = 2 * self.by_value.len();
		}
		self
			.by_value
			.insert(value.into(), Carriers(CarrierList::Small(vec![node])));
	}
}

impl ElementIndex {
	/// Builds the index again when selectors test other attributes than it
	/// holds (`tested`), or when the document lost half its nodes and with
	/// them left the lists full of freed ones.
	pub fn sync<'a>(
		&mut self,
		nodes: &mut Nodes,
		tested: impl ExactSizeIterator<Item = &'a Atom> + Clone,
	) {
		self.peak = self.peak.max(nodes.len());
		if self.attrs.len() == tested.len()
			&& nodes.len() >= self.peak / 2
			&& tested.clone().all(|name| self.attrs.contains_key(name))
		{
			return;
		}
		let old = std::mem::replace(self, Self {
			classes: HashMap::default(),
			attrs:   tested.map(|&name| (name, Values::default())).collect(),
			peak:    nodes.len(),
		});
		// The text of a value replaced since the last match is gone: with it
		// out of the signature, the match its mark leads to files the element
		// even when the value is back by then. That match no longer sees that
		// a removed attribute was there, so everything below re-matches.
		for (_, n) in nodes.iter_mut() {
			let marked = n.dirty.contains(Dirty::STYLE);
			if let Some(cache) = n.style.cache.held_mut()
				&& !cache.sig.attrs.is_empty()
			{
				let now = MatchSig::attributes(&n.attrs);
				let below = &mut cache.rematch_below;
				cache.sig.attrs.retain(|entry| {
					let kept = now.contains(entry);
					*below |= !kept
						&& marked
						&& old.attrs.contains_key(&entry.0)
						&& now.iter().all(|(name, _)| *name != entry.0);
					kept
				});
			}
		}
		let nothing = MatchSig::default();
		for (node, n) in nodes.iter() {
			if n.is_text() {
				continue;
			}
			let sig = &n.style.cache.sig;
			self.file(nodes, node, &nothing, &sig.classes, &sig.attrs);
		}
	}

	/// Files `node` under the `classes` and `attrs` it matches with from now
	/// on and did not at its last match, `sig`.
	pub fn file(
		&mut self,
		nodes: &Nodes,
		node: NodeId,
		sig: &MatchSig,
		classes: &[Atom],
		attrs: &[(Atom, u64)],
	) {
		for class in classes.iter().filter(|c| !sig.classes.contains(c)) {
			self
				.classes
				.entry(*class)
				.or_default()
				.push(node, |e| signed(nodes, e, |sig| sig.classes.contains(class)));
		}
		for entry in attrs.iter().filter(|a| !sig.attrs.contains(a)) {
			let name = entry.0;
			if let Some(values) = self.attrs.get_mut(&name)
				&& let Some(value) = nodes[node].attr(name).and_then(|v| v.text())
			{
				values.push(node, &value, |e, hash| {
					signed(nodes, e, |sig| sig.attrs.contains(&(name, hash)))
				});
			}
		}
	}

	/// The elements that may carry `class`.
	pub fn class(&self, class: Atom) -> &Carriers {
		self.classes.get(&class).unwrap_or(Carriers::EMPTY)
	}

	/// The elements whose attribute `name` may be `value`; `None` when the
	/// index does not hold the attribute.
	pub fn value(&self, name: Atom, value: &str) -> Option<&Carriers> {
		let values = self.attrs.get(&name)?;
		Some(values.by_value.get(value).unwrap_or(Carriers::EMPTY))
	}

	/// The live elements whose attribute `name` was `value` at their last
	/// match.
	pub fn matched<'a>(
		&'a self,
		nodes: &'a Nodes,
		name: Atom,
		value: &str,
	) -> impl Iterator<Item = NodeId> + 'a {
		let entry = (name, value_hash(value));
		self
			.value(name, value)
			.into_iter()
			.flat_map(Carriers::iter)
			.filter(move |&node| signed(nodes, node, |sig| sig.attrs.contains(&entry)))
	}

	/// Adds to `out` the lists of the elements whose attribute `name` may
	/// satisfy `selector`, one per value; false when the index does not hold
	/// the attribute.
	pub fn values<'a>(
		&'a self,
		name: Atom,
		selector: &AttrSelector,
		out: &mut impl Extend<&'a Carriers>,
	) -> bool {
		if selector.op == AttrOp::Equals && !selector.case_insensitive {
			let list = self.value(name, &selector.value);
			out.extend(list);
			return list.is_some();
		}
		let Some(values) = self.attrs.get(&name) else {
			return false;
		};
		out.extend(
			values
				.by_value
				.iter()
				.filter(|(value, _)| selector.matches(Some(value)))
				.map(|(_, carriers)| carriers),
		);
		true
	}
}

/// Whether `test` holds of what live element `node` last matched with.
fn signed(nodes: &Nodes, node: NodeId, test: impl FnOnce(&MatchSig) -> bool) -> bool {
	nodes.get(node).is_some_and(|n| test(&n.style.cache.sig))
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;
	use crate::{Document, Tag};

	#[test]
	fn filing_attribute_values_does_not_rescan_a_live_bucket() {
		const SHARED: &str = "shared";
		const STABLE: usize = 4096;
		const CHANGES: usize = 128;

		let mut doc = Document::new();
		let mut values = Values::default();
		let checks = Cell::new(0);
		let mut peak = 0;
		for _ in 0..STABLE {
			checks.set(0);
			values.push(doc.create(Tag::Div), SHARED, |_, _| {
				checks.update(|n| n + 1);
				true
			});
			peak = peak.max(checks.get());
		}

		let changing = doc.create(Tag::Div);
		let mut last = value_hash(SHARED);
		values.push(changing, SHARED, |_, _| true);
		checks.set(0);
		for n in 0..CHANGES {
			let value = n.to_string();
			values.push(changing, &value, |id, hash| {
				checks.update(|n| n + 1);
				id != changing || hash == last
			});
			last = value_hash(&value);
		}
		assert!(
			peak <= 64 && checks.get() <= 4 * CHANGES,
			"one append checked {peak} carriers; {CHANGES} value changes checked {}",
			checks.get()
		);
		assert!(!values.by_value.contains_key("0"), "retired values were not reclaimed");
		assert_eq!(
			values.by_value[SHARED]
				.iter()
				.filter(|&id| id != changing)
				.count(),
			STABLE
		);
		let current = (CHANGES - 1).to_string();
		assert!(values.by_value[current.as_str()].iter().eq([changing]));

		// Moving back to a popular value cannot leave repeated candidates,
		// even when the pruning cursor has not caught the previous filing.
		for _ in 0..CHANGES {
			values.push(changing, SHARED, |id, hash| id != changing || hash == last);
			last = value_hash(SHARED);
			values.push(changing, &current, |id, hash| id != changing || hash == last);
			last = value_hash(&current);
		}
		assert_eq!(
			values.by_value[SHARED]
				.iter()
				.filter(|&id| id == changing)
				.count(),
			1
		);
	}
}

//! Interned strings for class names, attribute names and selector parts.

use std::{cell::RefCell, rc::Rc};

use stencil_hash::HashMap;

/// An interned string; equality and hashing are integer compares.
///
/// Keeps selector matching cheap. The interner is per thread (the UI is
/// single-threaded) and holds the bounded set of class, attribute and keyframe
/// names used by stylesheets and markup.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Atom(u32);

thread_local! {
	static INTERNER: RefCell<Interner> = RefCell::new(Interner::default());
}

struct Interner {
	ids:     HashMap<Rc<str>, u32>,
	strings: Vec<Rc<str>>,
	recent:  [(usize, u32); RECENT_SLOTS],
}

/// Power-of-two size of the per-thread recent-name cache.
const RECENT_SLOTS: usize = 256;

/// Names interned at fixed indices, so hot paths compare against a constant
/// instead of interning the name each time (index `i` is `Atom(i)`).
const PRESET: [&str; 2] = ["id", crate::SCOPE_ATTR];

impl Default for Interner {
	fn default() -> Self {
		let strings: Vec<Rc<str>> = PRESET.iter().map(|&s| Rc::from(s)).collect();
		let ids = (0..)
			.zip(&strings)
			.map(|(i, s)| (Rc::clone(s), i))
			.collect();
		Self { ids, strings, recent: [(0, 0); RECENT_SLOTS] }
	}
}

impl Atom {
	/// The `id` attribute name.
	pub const ID: Self = Self(0);
	/// The [`crate::SCOPE_ATTR`] attribute name.
	pub(crate) const SCOPE: Self = Self(1);

	/// Interns `s`, returning the same atom for equal strings.
	pub fn new(s: &str) -> Self {
		let addr = s.as_ptr().addr();
		let slot = (addr ^ (addr >> 8) ^ s.len()) & (RECENT_SLOTS - 1);
		INTERNER.with_borrow_mut(|interner| {
			let (recent_addr, recent_id) = interner.recent[slot];
			// A temporary string can reuse an address. Verify against the owned
			// interned text; the cached address is only a hint, never a pointer.
			if recent_addr == addr && &*interner.strings[recent_id as usize] == s {
				return Self(recent_id);
			}
			let id = if let Some(&id) = interner.ids.get(s) {
				id
			} else {
				let text: Rc<str> = Rc::from(s);
				let id = u32::try_from(interner.strings.len()).expect("fewer than 2^32 atoms");
				interner.strings.push(Rc::clone(&text));
				interner.ids.insert(text, id);
				id
			};
			interner.recent[slot] = (addr, id);
			Self(id)
		})
	}

	/// The atom of `s` if it is interned, without interning it.
	pub fn lookup(s: &str) -> Option<Self> {
		INTERNER.with_borrow(|interner| interner.ids.get(s).map(|&id| Self(id)))
	}

	/// A conservative membership bit for small sets of selector names.
	pub(crate) const fn bit(self) -> u64 {
		1 << (self.0 & 63)
	}

	/// The interned text.
	pub fn text(self) -> Rc<str> {
		INTERNER.with_borrow(|interner| Rc::clone(&interner.strings[self.0 as usize]))
	}

	/// Whether the interned text equals `s` (no allocation).
	pub fn is(self, s: &str) -> bool {
		INTERNER.with_borrow(|interner| &*interner.strings[self.0 as usize] == s)
	}
}

impl std::fmt::Debug for Atom {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{:?}", &*self.text())
	}
}

impl From<&str> for Atom {
	fn from(s: &str) -> Self {
		Self::new(s)
	}
}

/// Tests of the recent-name cache.
#[cfg(test)]
mod tests {
	use super::Atom;

	/// A cache hit must not mistake rewritten bytes for the previous name.
	#[test]
	fn interning_rechecks_a_reused_address() {
		let mut bytes = *b"sf-work";
		let work = Atom::new(std::str::from_utf8(&bytes).unwrap());
		bytes.copy_from_slice(b"sf-open");
		let open = Atom::new(std::str::from_utf8(&bytes).unwrap());

		assert_ne!(work, open);
		assert_eq!(open, Atom::new("sf-open"));
	}
}

//! The collapsed folders and remotes of the Refs and Changes trees, probed
//! without building a key per row.

use stencil_hash::HashSet;

/// The keys of the collapsed folders (`prefix + folder path`).
#[derive(Default)]
pub struct Keys(HashSet<String>);

impl Keys {
	/// Collapses `key`, or opens it when it is collapsed.
	pub fn toggle(&mut self, key: &str) {
		if !self.0.remove(key) {
			self.0.insert(key.to_owned());
		}
	}

	/// Explicitly collapses `key`.
	pub fn insert(&mut self, key: String) {
		self.0.insert(key);
	}

	/// Sorted keys for persistence.
	pub fn to_sorted_vec(&self) -> Vec<String> {
		let mut out: Vec<String> = self.0.iter().cloned().collect();
		out.sort();
		out
	}

	/// A prober for one tree build.
	pub const fn probe(&self) -> Probe<'_> {
		Probe { keys: &self.0, buf: String::new() }
	}
}

impl FromIterator<String> for Keys {
	fn from_iter<I: IntoIterator<Item = String>>(keys: I) -> Self {
		Self(keys.into_iter().collect())
	}
}

/// Looks keys up through one reused buffer.
pub struct Probe<'a> {
	/// The collapsed keys.
	keys: &'a HashSet<String>,
	/// The key last probed.
	buf:  String,
}

impl Probe<'_> {
	/// Whether the key made of `parts` joined is collapsed.
	pub fn is_closed(&mut self, parts: &[&str]) -> bool {
		self.buf.clear();
		for part in parts {
			self.buf.push_str(part);
		}
		self.keys.contains(self.buf.as_str())
	}

	/// The key [`Self::is_closed`] last probed.
	pub fn key(&self) -> &str {
		&self.buf
	}
}

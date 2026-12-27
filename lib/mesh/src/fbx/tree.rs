//! The node tree both FBX encodings read into: named nodes holding a list of
//! property values and child nodes, kept in one arena (children linked by
//! sibling indices) so a file of millions of nodes costs two allocations.
//! Binary arrays stay as the file's bytes until a reader asks for them, so
//! the compressed animation curves a model never needs are never inflated.

use std::borrow::Cow;

use miniz_oxide::inflate::decompress_to_vec_zlib_with_limit;

/// One property value of a node.
#[derive(Clone, Debug)]
pub enum Value<'a> {
	/// `Y`, `C`, `I`, `L` (binary) or an integer literal (ASCII).
	Int(i64),
	/// `F`, `D` (binary) or a real literal (ASCII).
	Float(f64),
	/// `S` (binary), a quoted string or a bare word (ASCII).
	Str(&'a [u8]),
	/// `R` (binary) raw bytes.
	Raw(&'a [u8]),
	/// A typed array.
	Array(Array<'a>),
}

/// A typed array property.
#[derive(Clone, Debug)]
pub enum Array<'a> {
	/// A binary `f d l i b c` array: its type code, element count, whether the
	/// data is zlib-compressed, and the data as stored.
	Binary {
		/// `f`, `d`, `l`, `i`, `b` or `c` (bytes, as thumbnails store).
		kind:  u8,
		/// Elements it holds.
		count: usize,
		/// Encoding 1 (zlib); false: raw.
		zlib:  bool,
		/// The elements are big endian (the file's byte order).
		big:   bool,
		/// The bytes as stored.
		data:  &'a [u8],
	},
	/// An ASCII `*N { a: … }` array.
	Numbers(Vec<f64>),
	/// A binary array with an encoding this reader does not know.
	Unreadable,
}

/// The parsed nodes of a file; node 0 is the root holding the top-level
/// nodes.
#[derive(Debug)]
pub struct Tree<'a> {
	/// Every node; children link through `first`/`next`.
	nodes:  Vec<Entry<'a>>,
	/// Every node's values, each node's contiguous.
	values: Vec<Value<'a>>,
}

/// One node in the arena.
#[derive(Debug)]
struct Entry<'a> {
	/// Its name.
	name:  &'a [u8],
	/// Its values in [`Tree::values`].
	start: usize,
	/// End of its values.
	end:   usize,
	/// First child (0: none).
	first: u32,
	/// Last child, for appending (0: none).
	last:  u32,
	/// Next sibling (0: none).
	next:  u32,
}

impl Default for Tree<'_> {
	/// An empty tree (just the root).
	fn default() -> Self {
		let root = Entry { name: b"", start: 0, end: 0, first: 0, last: 0, next: 0 };
		Self { nodes: vec![root], values: Vec::new() }
	}
}

impl<'a> Tree<'a> {
	/// Adds node `name` as the last child of `parent`; values pushed next
	/// belong to it. Returns its id.
	pub fn open(&mut self, parent: u32, name: &'a [u8]) -> u32 {
		let id = u32::try_from(self.nodes.len()).unwrap_or(u32::MAX);
		let at = self.values.len();
		self
			.nodes
			.push(Entry { name, start: at, end: at, first: 0, last: 0, next: 0 });
		if let Some(p) = self.nodes.get_mut(parent as usize) {
			let last = p.last;
			p.last = id;
			if last == 0 {
				p.first = id;
			} else if let Some(l) = self.nodes.get_mut(last as usize) {
				l.next = id;
			}
		}
		id
	}

	/// Appends a value to the node opened last.
	pub fn push(&mut self, value: Value<'a>) {
		self.values.push(value);
		if let Some(node) = self.nodes.last_mut() {
			node.end = self.values.len();
		}
	}

	/// The root node.
	pub const fn root(&self) -> Node<'_, 'a> {
		Node { tree: self, id: 0 }
	}
}

/// A node of a [`Tree`].
#[derive(Clone, Copy, Debug)]
pub struct Node<'t, 'a> {
	/// The tree.
	tree: &'t Tree<'a>,
	/// Its index.
	id:   u32,
}

/// The children of a [`Node`].
pub struct Children<'t, 'a> {
	/// The tree.
	tree: &'t Tree<'a>,
	/// The next child (0: done).
	next: u32,
}

impl<'t, 'a> Iterator for Children<'t, 'a> {
	type Item = Node<'t, 'a>;

	fn next(&mut self) -> Option<Self::Item> {
		if self.next == 0 {
			return None;
		}
		let id = self.next;
		self.next = self.tree.nodes.get(id as usize).map_or_default(|e| e.next);
		Some(Node { tree: self.tree, id })
	}
}

impl<'t, 'a> Node<'t, 'a> {
	/// Its arena entry.
	fn entry(self) -> &'t Entry<'a> {
		&self.tree.nodes[self.id as usize]
	}

	/// Its name.
	pub fn name(self) -> &'a [u8] {
		self.entry().name
	}

	/// Its values.
	pub fn values(self) -> &'t [Value<'a>] {
		let e = self.entry();
		&self.tree.values[e.start..e.end]
	}

	/// Its children in order.
	pub fn children(self) -> Children<'t, 'a> {
		Children { tree: self.tree, next: self.entry().first }
	}

	/// Its first child named `name`.
	pub fn child(self, name: &[u8]) -> Option<Self> {
		self.children().find(|c| c.name() == name)
	}

	/// Its first child named any of `names` (spelling variants).
	pub fn child_any(self, names: &[&[u8]]) -> Option<Self> {
		self.children().find(|c| names.contains(&c.name()))
	}

	/// Value `i` as an integer (reals truncate).
	pub fn int(self, i: usize) -> Option<i64> {
		self.values().get(i).and_then(int)
	}

	/// Value `i` as a string.
	pub fn string(self, i: usize) -> Option<&'a [u8]> {
		match self.values().get(i) {
			Some(&Value::Str(s)) => Some(s),
			_ => None,
		}
	}

	/// Its numbers as reals: its array, or (FBX 6 ASCII) its scalar values.
	pub fn floats(self) -> Option<Vec<f64>> {
		match self.values() {
			[Value::Array(array), ..] => array.floats(),
			values => Some(values.iter().filter_map(float).collect()),
		}
	}

	/// Its numbers as 32-bit integers (out-of-range values become
	/// `i32::MIN`, which no index accepts).
	pub fn ints(self) -> Option<Vec<i32>> {
		match self.values() {
			[Value::Array(array), ..] => array.ints(),
			values => Some(values.iter().filter_map(int).map(narrow).collect()),
		}
	}

	/// The floats of child `name`.
	pub fn child_floats(self, name: &[u8]) -> Option<Vec<f64>> {
		self.child(name).and_then(Node::floats)
	}
}

/// A value as an integer.
pub const fn int(value: &Value) -> Option<i64> {
	match *value {
		Value::Int(i) => Some(i),
		Value::Float(f) if f.is_finite() => Some(f as i64),
		_ => None,
	}
}

/// A value as a real.
pub const fn float(value: &Value) -> Option<f64> {
	match *value {
		Value::Int(i) => Some(i as f64),
		Value::Float(f) => Some(f),
		_ => None,
	}
}

/// `i` as an `i32`, `i32::MIN` when out of range.
fn narrow(i: i64) -> i32 {
	i32::try_from(i).unwrap_or(i32::MIN)
}

impl Array<'_> {
	/// The little-endian element bytes of a binary array (inflated) and the
	/// element type; None when damaged or unreadable.
	fn bytes(&self) -> Option<(u8, Cow<'_, [u8]>)> {
		let Self::Binary { kind, count, zlib, data, .. } = *self else {
			return None;
		};
		let size = match kind {
			b'f' | b'i' => 4,
			b'd' | b'l' => 8,
			_ => 1,
		};
		const MAX_ARRAY_BYTES: usize = 64 << 20;
		let need = count.checked_mul(size)?;
		if need > MAX_ARRAY_BYTES {
			tracing::debug!(need, limit = MAX_ARRAY_BYTES, "fbx array exceeds size limit");
			return None;
		}
		if zlib {
			match decompress_to_vec_zlib_with_limit(data, need) {
				Ok(bytes) => Some((kind, Cow::Owned(bytes))),
				Err(error) => {
					tracing::debug!(status = ?error.status, "fbx array does not inflate");
					None
				},
			}
		} else {
			Some((kind, Cow::Borrowed(data.get(..need).unwrap_or(data))))
		}
	}

	/// The elements as reals.
	pub fn floats(&self) -> Option<Vec<f64>> {
		if let Self::Numbers(n) = self {
			return Some(n.clone());
		}
		let big = self.big();
		let (kind, bytes) = self.bytes()?;
		let w = |c: &[u8; 4]| {
			if big {
				u32::from_be_bytes(*c)
			} else {
				u32::from_le_bytes(*c)
			}
		};
		let l = |c: &[u8; 8]| {
			if big {
				u64::from_be_bytes(*c)
			} else {
				u64::from_le_bytes(*c)
			}
		};
		Some(match kind {
			b'f' => bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|c| f32::from_bits(w(c)) as f64)
				.collect(),
			b'd' => bytes
				.as_chunks::<8>()
				.0
				.iter()
				.map(|c| f64::from_bits(l(c)))
				.collect(),
			b'i' => bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|c| w(c) as i32 as f64)
				.collect(),
			b'l' => bytes
				.as_chunks::<8>()
				.0
				.iter()
				.map(|c| l(c) as i64 as f64)
				.collect(),
			_ => bytes.iter().map(|&b| f64::from(b)).collect(),
		})
	}

	/// Whether a binary array's elements are big endian.
	const fn big(&self) -> bool {
		matches!(self, Self::Binary { big: true, .. })
	}

	/// The elements as 32-bit integers.
	pub fn ints(&self) -> Option<Vec<i32>> {
		if let Self::Numbers(n) = self {
			return Some(
				n.iter()
					.map(|&f| {
						if f.is_finite() {
							narrow(f as i64)
						} else {
							i32::MIN
						}
					})
					.collect(),
			);
		}
		let big = self.big();
		let (kind, bytes) = self.bytes()?;
		let w = |c: &[u8; 4]| {
			if big {
				u32::from_be_bytes(*c)
			} else {
				u32::from_le_bytes(*c)
			}
		};
		let l = |c: &[u8; 8]| {
			if big {
				u64::from_be_bytes(*c)
			} else {
				u64::from_le_bytes(*c)
			}
		};
		Some(match kind {
			b'i' => bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|c| w(c) as i32)
				.collect(),
			b'l' => bytes
				.as_chunks::<8>()
				.0
				.iter()
				.map(|c| narrow(l(c) as i64))
				.collect(),
			b'f' => bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|c| narrow(f32::from_bits(w(c)) as i64))
				.collect(),
			b'd' => bytes
				.as_chunks::<8>()
				.0
				.iter()
				.map(|c| narrow(f64::from_bits(l(c)) as i64))
				.collect(),
			_ => bytes.iter().map(|&b| i32::from(b)).collect(),
		})
	}
}

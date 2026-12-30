//! A persistent B-tree rope over UTF-8 with per-node summaries.
//!
//! # Shape
//!
//! Leaves hold up to [`LEAF_CAP`] bytes inline, sized so a leaf's `Arc`
//! allocation is exactly 2 KiB (an exact allocator size class; see "Memory").
//! A leaf never ends inside a UTF-8 sequence and no two neighboring leaves
//! split a `\r\n` pair, so every leaf's line metrics are exact on their own.
//! Branches hold up to 16 children of one height, with each child's
//! [`Summary`] stored beside it so descents scan one contiguous array. All
//! leaves sit at the same depth; a 100 MB text is ~50k leaves, depth 4.
//!
//! # Persistence
//!
//! Nodes are `Arc`-shared: [`Rope::clone`] / [`Rope::snapshot`] is one
//! refcount bump, and snapshots are immutable values other threads read with
//! no lock. Edits copy only the path they touch (`Arc::make_mut`), so a rope
//! nobody else holds edits in place.
//!
//! # Edits
//!
//! [`Rope::replace`] first tries the in-leaf path: the range sits in one leaf
//! and the result still fits, stays well filled and keeps `\r\n` pairs whole.
//! That is typing, and it touches one leaf plus the summaries on its path.
//! Otherwise it splits the tree at the range ends, builds the new text and
//! concatenates, re-packing only the seams. Concatenation keeps the fill
//! heuristic that two adjacent siblings never fit into one (a pair whose
//! total fits is merged), so fill stays above half after any edit sequence;
//! a fresh build fills leaves to >99%.
//!
//! # Memory
//!
//! A leaf is a 2,048-byte allocation holding 2,030 text bytes (64-bit), and a
//! branch (16 summaries + 16 pointers) is 944 bytes, both exact size classes
//! of the macOS allocator. A built 100 MB text therefore costs ~1.01× in
//! leaves plus ~3 MB of branches.

use std::{borrow::Cow, cmp::Ordering, fmt, mem::MaybeUninit, ops::Range, ptr, sync::Arc};

use smallvec::SmallVec;
use xutf::Text as _;

use crate::{
	change::ChangeSet,
	lines::{self, Point},
};

/// Text bytes per leaf: a 2 KiB `Arc` allocation minus its two counters and
/// the length.
pub const LEAF_CAP: usize = 2048 - 2 * size_of::<usize>() - 2;

/// Children per branch.
const FANOUT: usize = 16;

/// Aggregate metrics of a text span, stored per node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Summary {
	/// UTF-8 bytes.
	pub bytes:      usize,
	/// Unicode scalar values.
	pub chars:      usize,
	/// UTF-16 code units.
	pub utf16:      usize,
	/// Line breaks (`\n`, `\r\n`, lone `\r`).
	pub breaks:     u32,
	/// Chars of the first line (up to the first break).
	pub first_line: u32,
	/// Chars of the last line (after the last break).
	pub last_line:  u32,
	/// The longest line as `(line, chars)`, the first on ties; the line index
	/// is relative to the span's start.
	pub longest:    (u32, u32),
}

impl Summary {
	/// The summary of `s` (whose `\r\n` pairs are whole).
	#[must_use]
	pub fn of(s: &str) -> Self {
		let bytes = s.as_bytes();
		let ascii = bytes.is_ascii();
		let chars_in = |b: &[u8]| if ascii { b.len() } else { lines::char_count(b) };
		let (chars, utf16) = if ascii {
			(bytes.len(), bytes.len())
		} else {
			let chars = lines::char_count(bytes);
			(chars, chars + bytes.iter().filter(|&&b| b >= 0xf0).count())
		};
		let mut row = 0u32;
		let mut start = 0;
		let mut first = 0;
		let mut longest = (0, 0);
		for brk in lines::breaks(bytes) {
			let n = chars_in(&bytes[start..brk.start]) as u32;
			if row == 0 {
				first = n;
			}
			if n > longest.1 {
				longest = (row, n);
			}
			row += 1;
			start = brk.end;
		}
		let last = chars_in(&bytes[start..]) as u32;
		if row == 0 {
			first = last;
		}
		if last > longest.1 {
			longest = (row, last);
		}
		Self {
			bytes: bytes.len(),
			chars,
			utf16,
			breaks: row,
			first_line: first,
			last_line: last,
			longest,
		}
	}
}

impl std::ops::Add for Summary {
	type Output = Self;

	/// The summary of `self`'s span followed by `rhs`'s (whose seam does not
	/// split a `\r\n`).
	fn add(self, rhs: Self) -> Self {
		if self.bytes == 0 {
			return rhs;
		}
		if rhs.bytes == 0 {
			return self;
		}
		let joined = self.last_line + rhs.first_line;
		let mut longest = self.longest;
		if joined > longest.1 {
			longest = (self.breaks, joined);
		}
		if rhs.longest.1 > longest.1 {
			longest = (self.breaks + rhs.longest.0, rhs.longest.1);
		}
		Self {
			bytes: self.bytes + rhs.bytes,
			chars: self.chars + rhs.chars,
			utf16: self.utf16 + rhs.utf16,
			breaks: self.breaks + rhs.breaks,
			first_line: if self.breaks == 0 {
				joined
			} else {
				self.first_line
			},
			last_line: if rhs.breaks == 0 {
				joined
			} else {
				rhs.last_line
			},
			longest,
		}
	}
}

impl std::ops::AddAssign for Summary {
	fn add_assign(&mut self, rhs: Self) {
		*self = *self + rhs;
	}
}

/// Running offsets in every unit during a descent.
#[derive(Clone, Copy, Debug, Default)]
struct Pos {
	/// Bytes before the node.
	bytes:  usize,
	/// Chars before the node.
	chars:  usize,
	/// UTF-16 units before the node.
	utf16:  usize,
	/// Breaks before the node.
	breaks: usize,
}

impl Pos {
	/// Steps over a node summarized by `s`.
	const fn skip(&mut self, s: &Summary) {
		self.bytes += s.bytes;
		self.chars += s.chars;
		self.utf16 += s.utf16;
		self.breaks += s.breaks as usize;
	}
}

/// A leaf: inline UTF-8, the first `len` bytes initialized.
#[derive(Clone)]
struct Leaf {
	/// Initialized bytes.
	len: u16,
	/// Storage; `buf[..len]` is valid UTF-8.
	buf: [MaybeUninit<u8>; LEAF_CAP],
}

impl Leaf {
	/// A shared leaf holding `s` (at most [`LEAF_CAP`] bytes), written in
	/// place without zeroing the tail.
	fn new(s: &str) -> Arc<Self> {
		assert!(s.len() <= LEAF_CAP, "leaf overflow");
		let mut arc = Arc::<Self>::new_uninit();
		let slot = Arc::get_mut(&mut arc)
			.expect("a fresh Arc is unique")
			.as_mut_ptr();
		// SAFETY: `slot` is the unique, aligned, writable allocation of a
		// `Leaf`. We initialize `len` and the first `s.len()` bytes of `buf`;
		// `buf` is `MaybeUninit` so its uninitialized tail is a valid value,
		// which makes the whole `Leaf` initialized for `assume_init`.
		unsafe {
			(&raw mut (*slot).len).write(s.len() as u16);
			(&raw mut (*slot).buf)
				.cast::<u8>()
				.copy_from_nonoverlapping(s.as_ptr(), s.len());
			arc.assume_init()
		}
	}

	/// The leaf's bytes.
	const fn bytes(&self) -> &[u8] {
		// SAFETY: the first `len` bytes of `buf` are initialized (every writer
		// keeps this invariant), and `len <= LEAF_CAP`.
		unsafe { std::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), self.len as usize) }
	}

	/// The leaf's text.
	const fn as_str(&self) -> &str {
		// SAFETY: leaf contents are only ever written from `&str`s cut at char
		// boundaries, so `bytes()` is valid UTF-8.
		unsafe { std::str::from_utf8_unchecked(self.bytes()) }
	}

	/// Replaces `range` (char boundaries) with `text`; the result must fit.
	fn splice(&mut self, range: Range<usize>, text: &str) {
		let len = self.len as usize;
		let new_len = len - range.len() + text.len();
		assert!(new_len <= LEAF_CAP, "leaf overflow");
		self
			.buf
			.copy_within(range.end..len, range.start + text.len());
		self.buf[range.start..range.start + text.len()].write_copy_of_slice(text.as_bytes());
		self.len = new_len as u16;
	}
}

/// A branch's children, all of one kind.
#[derive(Clone)]
enum Kids {
	/// Children are leaves (height 1).
	Leaves(SmallVec<[Arc<Leaf>; FANOUT]>),
	/// Children are branches (height ≥ 2).
	Branches(SmallVec<[Arc<Branch>; FANOUT]>),
}

/// An interior node: up to [`FANOUT`] children and their summaries.
#[derive(Clone)]
struct Branch {
	/// Levels above the leaves (1 = children are leaves).
	height: u8,
	/// `sums[i]` summarizes child `i`.
	sums:   SmallVec<[Summary; FANOUT]>,
	/// The children.
	kids:   Kids,
}

impl Branch {
	/// Number of children.
	fn len(&self) -> usize {
		self.sums.len()
	}

	/// The summary of the whole branch.
	fn total(&self) -> Summary {
		self.sums.iter().fold(Summary::default(), |acc, s| acc + *s)
	}

	/// Child `i` as a borrowed node.
	fn kid(&self, i: usize) -> NodeRef<'_> {
		match &self.kids {
			Kids::Leaves(v) => NodeRef::Leaf(&v[i]),
			Kids::Branches(v) => NodeRef::Branch(&v[i]),
		}
	}

	/// Child `i` as an owned item (a refcount bump).
	fn item(&self, i: usize) -> Item {
		let node = match &self.kids {
			Kids::Leaves(v) => Node::Leaf(v[i].clone()),
			Kids::Branches(v) => Node::Branch(v[i].clone()),
		};
		(node, self.sums[i])
	}

	/// Children `range` as owned items.
	fn items(&self, range: Range<usize>) -> impl Iterator<Item = Item> + '_ {
		range.map(|i| self.item(i))
	}

	/// A branch over `items` (1..=16 of one height).
	fn from_items(items: impl IntoIterator<Item = Item>, kid_height: u8) -> Item {
		let mut sums = SmallVec::new();
		let kids = if kid_height == 0 {
			let mut v = SmallVec::new();
			for (node, sum) in items {
				let Node::Leaf(leaf) = node else {
					unreachable!("mixed heights")
				};
				v.push(leaf);
				sums.push(sum);
			}
			Kids::Leaves(v)
		} else {
			let mut v = SmallVec::new();
			for (node, sum) in items {
				let Node::Branch(b) = node else {
					unreachable!("mixed heights")
				};
				debug_assert_eq!(b.height, kid_height, "mixed heights");
				v.push(b);
				sums.push(sum);
			}
			Kids::Branches(v)
		};
		debug_assert!((1..=FANOUT).contains(&sums.len()));
		let branch = Self { height: kid_height + 1, sums, kids };
		let total = branch.total();
		(Node::Branch(Arc::new(branch)), total)
	}

	/// Replaces `start..end`, which lies inside one leaf of this subtree,
	/// with `text`, copying shared nodes on the way down.
	fn edit(&mut self, start: usize, end: usize, text: &str) {
		let (i, base) = self.kid_reaching(end);
		debug_assert!(start >= base, "edit spans children");
		match &mut self.kids {
			Kids::Leaves(v) => {
				let leaf = Arc::make_mut(&mut v[i]);
				leaf.splice(start - base..end - base, text);
				self.sums[i] = Summary::of(leaf.as_str());
			},
			Kids::Branches(v) => {
				let kid = Arc::make_mut(&mut v[i]);
				kid.edit(start - base, end - base, text);
				self.sums[i] = kid.total();
			},
		}
	}

	/// The first child whose span reaches `end`, and its start offset (an
	/// insertion at a seam goes to the left child).
	fn kid_reaching(&self, end: usize) -> (usize, usize) {
		let mut base = 0;
		let last = self.len() - 1;
		let mut i = 0;
		while i < last && end > base + self.sums[i].bytes {
			base += self.sums[i].bytes;
			i += 1;
		}
		(i, base)
	}
}

/// An owned node.
#[derive(Clone)]
enum Node {
	/// A leaf.
	Leaf(Arc<Leaf>),
	/// A branch.
	Branch(Arc<Branch>),
}

impl Node {
	/// Levels above the leaves.
	fn height(&self) -> u8 {
		match self {
			Self::Leaf(_) => 0,
			Self::Branch(b) => b.height,
		}
	}

	/// Borrowed view.
	fn as_ref(&self) -> NodeRef<'_> {
		match self {
			Self::Leaf(l) => NodeRef::Leaf(l),
			Self::Branch(b) => NodeRef::Branch(b),
		}
	}

	/// Whether two nodes are the same allocation.
	fn same(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Leaf(a), Self::Leaf(b)) => Arc::ptr_eq(a, b),
			(Self::Branch(a), Self::Branch(b)) => Arc::ptr_eq(a, b),
			_ => false,
		}
	}
}

/// A borrowed node.
#[derive(Clone, Copy)]
enum NodeRef<'a> {
	/// A leaf.
	Leaf(&'a Leaf),
	/// A branch.
	Branch(&'a Branch),
}

impl NodeRef<'_> {
	/// Compares aligned trees without visiting shared subtrees. Different
	/// partitions need the rope's chunk-wise comparison.
	fn aligned_eq(self, other: Self) -> Option<bool> {
		match (self, other) {
			(Self::Leaf(a), Self::Leaf(b)) => Some(ptr::eq(a, b) || a.as_str() == b.as_str()),
			(Self::Branch(a), Self::Branch(b)) if ptr::eq(a, b) => Some(true),
			(Self::Branch(a), Self::Branch(b)) if a.height == b.height && a.len() == b.len() => {
				for (i, (x, y)) in a.sums.iter().zip(&b.sums).enumerate() {
					if x.bytes != y.bytes {
						return None;
					}
					if x != y || !a.kid(i).aligned_eq(b.kid(i))? {
						return Some(false);
					}
				}
				Some(true)
			},
			_ => None,
		}
	}
}

/// A node with its summary.
type Item = (Node, Summary);

/// A leaf item holding `s`.
fn leaf_item(s: &str) -> Item {
	(Node::Leaf(Leaf::new(s)), Summary::of(s))
}

/// The largest `n <= max` (with `max < s.len()`) at which a leaf may end:
/// a char boundary not between `\r` and `\n`.
fn leaf_cut(s: &str, max: usize) -> usize {
	let mut n = s.floor_char_boundary(max);
	let b = s.as_bytes();
	if n > 0 && b[n - 1] == b'\r' && b.get(n) == Some(&b'\n') {
		n -= 1;
	}
	n
}

/// Items of height `h` packed into as few balanced branches as needed.
fn regroup(items: SmallVec<[Item; 36]>, kid_height: u8) -> SmallVec<[Item; 4]> {
	let n = items.len();
	let groups = n.div_ceil(FANOUT);
	let mut out = SmallVec::new();
	let mut it = items.into_iter();
	for g in 0..groups {
		let size = n / groups + usize::from(g < n % groups);
		out.push(Branch::from_items(it.by_ref().take(size), kid_height));
	}
	out
}

/// `a` then `b`, both the same height, with their seam re-packed: returns
/// one to three items of that height.
fn merge_pair(a: Item, b: Item) -> SmallVec<[Item; 4]> {
	match (&a.0, &b.0) {
		(Node::Leaf(la), Node::Leaf(lb)) => {
			let (sa, sb) = (la.as_str(), lb.as_str());
			let crlf = sa.ends_with('\r') && sb.starts_with('\n');
			let total = sa.len() + sb.len();
			if total <= LEAF_CAP {
				let mut joined = String::with_capacity(total);
				joined.push_str(sa);
				joined.push_str(sb);
				let sum = if crlf {
					Summary::of(&joined)
				} else {
					a.1 + b.1
				};
				return smallvec::smallvec![(Node::Leaf(Leaf::new(&joined)), sum)];
			}
			if !crlf {
				return smallvec::smallvec![a, b];
			}
			// Keep the pair whole: move the `\n` left, or the `\r` right.
			let mut joined = String::with_capacity(total);
			joined.push_str(sa);
			joined.push_str(sb);
			let cut = if sa.len() < LEAF_CAP {
				sa.len() + 1
			} else {
				sa.len() - 1
			};
			let (left, right) = joined.split_at(cut);
			let mut out: SmallVec<[Item; 4]> = SmallVec::new();
			out.push(leaf_item(left));
			if right.len() <= LEAF_CAP {
				out.push(leaf_item(right));
			} else {
				let mid = leaf_cut(right, right.len() / 2);
				out.push(leaf_item(&right[..mid]));
				out.push(leaf_item(&right[mid..]));
			}
			out
		},
		(Node::Branch(ba), Node::Branch(bb)) => {
			let (na, nb) = (ba.len(), bb.len());
			let (last, first) = (ba.item(na - 1), bb.item(0));
			let seam = merge_pair(last.clone(), first.clone());
			let untouched = seam.len() == 2 && seam[0].0.same(&last.0) && seam[1].0.same(&first.0);
			if untouched && na + nb > FANOUT {
				return smallvec::smallvec![a, b];
			}
			let mut items: SmallVec<[Item; 36]> = ba.items(0..na - 1).collect();
			items.extend(seam);
			items.extend(bb.items(1..nb));
			regroup(items, ba.height - 1)
		},
		_ => unreachable!("merge_pair of different heights"),
	}
}

/// `b` (lower) appended into `a`'s right spine: items of `a`'s height.
fn append(a: &Item, b: Item) -> SmallVec<[Item; 4]> {
	let Node::Branch(ba) = &a.0 else {
		unreachable!("append into a leaf")
	};
	let n = ba.len();
	let last = ba.item(n - 1);
	let tail = if last.0.height() == b.0.height() {
		merge_pair(last, b)
	} else {
		append(&last, b)
	};
	let mut items: SmallVec<[Item; 36]> = ba.items(0..n - 1).collect();
	items.extend(tail);
	regroup(items, ba.height - 1)
}

/// `a` (lower) prepended into `b`'s left spine: items of `b`'s height.
fn prepend(a: Item, b: &Item) -> SmallVec<[Item; 4]> {
	let Node::Branch(bb) = &b.0 else {
		unreachable!("prepend into a leaf")
	};
	let first = bb.item(0);
	let head = if first.0.height() == a.0.height() {
		merge_pair(a, first)
	} else {
		prepend(a, &first)
	};
	let mut items: SmallVec<[Item; 36]> = head.into_iter().collect();
	items.extend(bb.items(1..bb.len()));
	regroup(items, bb.height - 1)
}

/// `a` followed by `b`.
fn concat(a: Item, b: Item) -> Item {
	if a.1.bytes == 0 {
		return b;
	}
	if b.1.bytes == 0 {
		return a;
	}
	let (ha, hb) = (a.0.height(), b.0.height());
	let parts = match ha.cmp(&hb) {
		Ordering::Equal => merge_pair(a, b),
		Ordering::Greater => append(&a, b),
		Ordering::Less => prepend(a, &b),
	};
	let height = ha.max(hb);
	let mut root = if parts.len() == 1 {
		parts.into_iter().next().expect("one part")
	} else {
		Branch::from_items(parts, height)
	};
	collapse(&mut root);
	root
}

/// Optional concatenation.
fn concat_opt(a: Option<Item>, b: Option<Item>) -> Option<Item> {
	match (a, b) {
		(Some(a), Some(b)) => Some(concat(a, b)),
		(a, b) => a.or(b),
	}
}

/// Replaces single-child branches at the root with their child.
fn collapse(root: &mut Item) {
	while let Node::Branch(b) = &root.0
		&& b.len() == 1
	{
		*root = b.item(0);
	}
}

/// 0, 1 or many items of one height as one optional item.
fn pack(items: SmallVec<[Item; 36]>, kid_height: u8) -> Option<Item> {
	match items.len() {
		0 => None,
		1 => items.into_iter().next(),
		_ => Some(Branch::from_items(items, kid_height)),
	}
}

/// Splits `item` at byte `at` (a char boundary).
fn split(item: &Item, at: usize) -> (Option<Item>, Option<Item>) {
	if at == 0 {
		return (None, Some(item.clone()));
	}
	if at >= item.1.bytes {
		return (Some(item.clone()), None);
	}
	match &item.0 {
		Node::Leaf(l) => {
			let s = l.as_str();
			(Some(leaf_item(&s[..at])), Some(leaf_item(&s[at..])))
		},
		Node::Branch(b) => {
			let mut base = 0;
			let mut i = 0;
			while at >= base + b.sums[i].bytes {
				base += b.sums[i].bytes;
				i += 1;
			}
			let kid_height = b.height - 1;
			let left = pack(b.items(0..i).collect(), kid_height);
			if at == base {
				return (left, pack(b.items(i..b.len()).collect(), kid_height));
			}
			let (l, r) = split(&b.item(i), at - base);
			let right = pack(b.items(i + 1..b.len()).collect(), kid_height);
			(concat_opt(left, l), concat_opt(r, right))
		},
	}
}

/// A leaf found by a descent: the leaf, its summary and what precedes it.
struct Found<'a> {
	/// The leaf.
	leaf: &'a Leaf,
	/// Its summary.
	sum:  Summary,
	/// Offsets of its start.
	base: Pos,
}

impl Found<'_> {
	/// Whether the leaf is pure ASCII (every unit equals a byte).
	const fn ascii(&self) -> bool {
		self.sum.chars == self.sum.bytes
	}
}

/// Tree shape statistics (diagnostics and the memory budget).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
	/// Leaves.
	pub leaves:     usize,
	/// Branches.
	pub branches:   usize,
	/// Levels above the leaves.
	pub height:     u8,
	/// Text bytes.
	pub bytes:      usize,
	/// Heap bytes of every node allocation (`Arc` counters included).
	pub heap_bytes: usize,
}

impl Stats {
	/// Mean leaf fill: text bytes over leaf capacity.
	#[must_use]
	pub fn fill(&self) -> f64 {
		if self.leaves == 0 {
			0.0
		} else {
			self.bytes as f64 / (self.leaves * LEAF_CAP) as f64
		}
	}

	/// Heap bytes per text byte.
	#[must_use]
	pub fn overhead(&self) -> f64 {
		if self.bytes == 0 {
			0.0
		} else {
			self.heap_bytes as f64 / self.bytes as f64
		}
	}
}

/// Heap size of one `Arc<T>` allocation (two counters plus the value).
const fn arc_size<T>() -> usize {
	2 * size_of::<usize>() + size_of::<T>()
}

/// A persistent UTF-8 text with O(log n) edits and queries in bytes, chars,
/// UTF-16 units and lines.
#[derive(Clone)]
pub struct Rope {
	/// The root node.
	root: Node,
	/// The whole text's summary.
	sum:  Summary,
}

impl Default for Rope {
	fn default() -> Self {
		Self::new()
	}
}

impl Rope {
	/// An empty rope.
	#[must_use]
	pub fn new() -> Self {
		Self { root: Node::Leaf(Leaf::new("")), sum: Summary::default() }
	}

	/// An immutable view of the current text for another thread or a later
	/// diff: O(1), no copy, unaffected by later edits of `self` (edits copy
	/// the nodes they touch instead of mutating shared ones).
	#[must_use]
	pub fn snapshot(&self) -> Self {
		self.clone()
	}

	/// The root as an item.
	fn item(&self) -> Item {
		(self.root.clone(), self.sum)
	}

	/// Replaces the tree (empty for `None`).
	fn set(&mut self, item: Option<Item>) {
		match item {
			Some((root, sum)) => *self = Self { root, sum },
			None => *self = Self::new(),
		}
	}

	/// Length in bytes.
	#[must_use]
	pub const fn len(&self) -> usize {
		self.sum.bytes
	}

	/// Whether the text is empty.
	#[must_use]
	pub const fn is_empty(&self) -> bool {
		self.sum.bytes == 0
	}

	/// Length in chars.
	#[must_use]
	pub const fn len_chars(&self) -> usize {
		self.sum.chars
	}

	/// Length in UTF-16 code units.
	#[must_use]
	pub const fn len_utf16(&self) -> usize {
		self.sum.utf16
	}

	/// Number of lines: breaks + 1 (an empty text has one empty line, and a
	/// text ending in a break has an empty last line).
	#[must_use]
	pub const fn len_lines(&self) -> usize {
		self.sum.breaks as usize + 1
	}

	/// The whole text's summary.
	#[must_use]
	pub const fn summary(&self) -> Summary {
		self.sum
	}

	/// The longest line as `(line, chars)` (the first on ties), O(1).
	#[must_use]
	pub const fn longest_line(&self) -> (u32, u32) {
		self.sum.longest
	}

	/// Descends to the leaf chosen by `pick(offsets before child, child)`,
	/// which returns whether the target is inside that child (the last child
	/// is taken when none says so).
	fn find(&self, pick: impl Fn(&Pos, &Summary) -> bool) -> Found<'_> {
		let mut base = Pos::default();
		let mut node = self.root.as_ref();
		let mut sum = self.sum;
		loop {
			match node {
				NodeRef::Leaf(leaf) => return Found { leaf, sum, base },
				NodeRef::Branch(b) => {
					let last = b.len() - 1;
					let mut i = 0;
					while i < last && !pick(&base, &b.sums[i]) {
						base.skip(&b.sums[i]);
						i += 1;
					}
					sum = b.sums[i];
					node = b.kid(i);
				},
			}
		}
	}

	/// The leaf holding byte `at` (clamped; a seam belongs to the right leaf,
	/// the end to the last leaf).
	fn find_byte(&self, at: usize) -> Found<'_> {
		self.find(|base, s| at < base.bytes + s.bytes)
	}

	/// The leaf in which line `line` (≥ 1, ≤ breaks) starts, i.e. holding the
	/// end of break `line`.
	fn find_line(&self, line: usize) -> Found<'_> {
		self.find(|base, s| line <= base.breaks + s.breaks as usize)
	}

	/// The byte where line `line` starts (`len()` past the last line).
	#[must_use]
	pub fn line_to_byte(&self, line: usize) -> usize {
		if line == 0 {
			return 0;
		}
		if line > self.sum.breaks as usize {
			return self.len();
		}
		let f = self.find_line(line);
		f.base.bytes
			+ lines::nth_end(f.leaf.bytes(), line - f.base.breaks).expect("summary counts the break")
	}

	/// The line holding byte `at` (clamped to the text): the number of
	/// breaks ending at or before it.
	#[must_use]
	pub fn byte_to_line(&self, at: usize) -> usize {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		f.base.breaks + lines::count_before(f.leaf.bytes(), at - f.base.bytes)
	}

	/// The (line, byte column) of byte `at` (clamped).
	#[must_use]
	pub fn byte_to_point(&self, at: usize) -> Point {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		let bytes = f.leaf.bytes();
		let local = at - f.base.bytes;
		let line = f.base.breaks + lines::count_before(bytes, local);
		let start = match lines::last_break_before(bytes, local) {
			Some(brk) => f.base.bytes + brk.end,
			None => self.line_to_byte(line),
		};
		Point::new(line as u32, (at - start) as u32)
	}

	/// The byte at `p`: its column is clamped to the line's end (before the
	/// terminator) and rounded down to a char boundary; lines past the end
	/// give `len()`.
	#[must_use]
	pub fn point_to_byte(&self, p: Point) -> usize {
		let range = self.line_range(p.line as usize);
		let at = (range.start + p.col as usize).min(range.end);
		self.floor_char(at)
	}

	/// The largest char boundary `<= at` (clamped).
	#[must_use]
	pub fn floor_char(&self, at: usize) -> usize {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		f.base.bytes + f.leaf.as_str().floor_char_boundary(at - f.base.bytes)
	}

	/// The smallest char boundary `>= at` (clamped).
	#[must_use]
	pub fn ceil_char(&self, at: usize) -> usize {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		f.base.bytes + f.leaf.as_str().ceil_char_boundary(at - f.base.bytes)
	}

	/// The line's byte range without its terminator, plus its text when it
	/// lies inside one leaf.
	fn line_slice(&self, line: usize) -> (Range<usize>, Option<&str>) {
		let breaks = self.sum.breaks as usize;
		if line > breaks {
			return (self.len()..self.len(), Some(""));
		}
		let (f, local) = if line == 0 {
			(self.find_byte(0), 0)
		} else {
			let f = self.find_line(line);
			let local = lines::nth_end(f.leaf.bytes(), line - f.base.breaks).expect("counted");
			(f, local)
		};
		let bytes = f.leaf.bytes();
		let start = f.base.bytes + local;
		if let Some(brk) = lines::next_break(bytes, local) {
			let s = &f.leaf.as_str()[local..brk.start];
			return (start..f.base.bytes + brk.start, Some(s));
		}
		if line == breaks && f.base.bytes + bytes.len() == self.len() {
			return (start..self.len(), Some(&f.leaf.as_str()[local..]));
		}
		let end = if line == breaks {
			self.len()
		} else {
			let next = self.line_to_byte(line + 1);
			next - self.terminator_before(next)
		};
		(start..end, None)
	}

	/// Length of the terminator ending at byte `end` (a line start).
	fn terminator_before(&self, end: usize) -> usize {
		let f = self.find_byte(end - 1);
		lines::terminator_before(f.leaf.bytes(), end - f.base.bytes)
	}

	/// Line `line`'s byte range without its terminator (`len()..len()` past
	/// the end).
	#[must_use]
	pub fn line_range(&self, line: usize) -> Range<usize> {
		self.line_slice(line).0
	}

	/// Line `line`'s text without its terminator; borrowed when the line lies
	/// inside one leaf (nearly always), so painting allocates nothing.
	#[must_use]
	pub fn line(&self, line: usize) -> Cow<'_, str> {
		match self.line_slice(line) {
			(_, Some(s)) => Cow::Borrowed(s),
			(range, None) => self.text(range),
		}
	}

	/// Length of line `line`'s terminator: 2 for `\r\n`, 1 for `\n` or `\r`,
	/// 0 on the last line.
	#[must_use]
	pub fn line_end_len(&self, line: usize) -> usize {
		if line >= self.sum.breaks as usize {
			return 0;
		}
		self.terminator_before(self.line_to_byte(line + 1))
	}

	/// The byte offset of char `n` (`len()` past the end).
	#[must_use]
	pub fn char_to_byte(&self, n: usize) -> usize {
		if n >= self.sum.chars {
			return self.len();
		}
		let f = self.find(|base, s| n < base.chars + s.chars);
		let local = n - f.base.chars;
		f.base.bytes
			+ if f.ascii() {
				local
			} else {
				f.leaf.as_str().unit_offset::<u32>(local)
			}
	}

	/// The number of chars before byte `at` (clamped; a char boundary).
	#[must_use]
	pub fn byte_to_char(&self, at: usize) -> usize {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		let local = at - f.base.bytes;
		f.base.chars
			+ if f.ascii() {
				local
			} else {
				lines::char_count(&f.leaf.bytes()[..local])
			}
	}

	/// The byte offset of UTF-16 unit `n` (a low surrogate rounds down to its
	/// char; `len()` past the end).
	#[must_use]
	pub fn utf16_to_byte(&self, n: usize) -> usize {
		if n >= self.sum.utf16 {
			return self.len();
		}
		let f = self.find(|base, s| n < base.utf16 + s.utf16);
		let local = n - f.base.utf16;
		f.base.bytes
			+ if f.ascii() {
				local
			} else {
				f.leaf.as_str().unit_offset::<u16>(local)
			}
	}

	/// The number of UTF-16 units before byte `at` (clamped; a char
	/// boundary).
	#[must_use]
	pub fn byte_to_utf16(&self, at: usize) -> usize {
		let at = at.min(self.len());
		let f = self.find_byte(at);
		let local = at - f.base.bytes;
		f.base.utf16
			+ if f.ascii() {
				local
			} else {
				lines::utf16_count(&f.leaf.bytes()[..local])
			}
	}

	/// The byte at `at`.
	///
	/// # Panics
	///
	/// When `at >= len()`.
	#[must_use]
	pub fn byte(&self, at: usize) -> u8 {
		assert!(at < self.len(), "byte {at} out of range (len {})", self.len());
		let f = self.find_byte(at);
		f.leaf.bytes()[at - f.base.bytes]
	}

	/// Whether `at` is a char boundary (the ends are; offsets past the end
	/// are not).
	#[must_use]
	pub fn is_char_boundary(&self, at: usize) -> bool {
		if at == 0 || at == self.len() {
			return true;
		}
		if at > self.len() {
			return false;
		}
		let f = self.find_byte(at);
		f.leaf.as_str().is_char_boundary(at - f.base.bytes)
	}

	/// The text of `range`: borrowed when inside one leaf.
	///
	/// # Panics
	///
	/// When `range` is out of bounds or not on char boundaries.
	#[must_use]
	pub fn text(&self, range: Range<usize>) -> Cow<'_, str> {
		assert!(range.start <= range.end && range.end <= self.len(), "range {range:?} out of bounds");
		if range.is_empty() {
			return Cow::Borrowed("");
		}
		let f = self.find_byte(range.start);
		let local = range.start - f.base.bytes;
		if range.end <= f.base.bytes + f.sum.bytes {
			return Cow::Borrowed(&f.leaf.as_str()[local..range.end - f.base.bytes]);
		}
		let mut out = String::with_capacity(range.len());
		out.extend(self.chunks_in(range));
		Cow::Owned(out)
	}

	/// A cursor on the leaf holding byte `at` (clamped; a seam belongs to the
	/// right leaf, the end to the last leaf).
	#[must_use]
	pub fn cursor(&self, at: usize) -> Cursor<'_> {
		let at = at.min(self.len());
		let mut stack = SmallVec::new();
		let mut node = self.root.as_ref();
		let mut offset = 0;
		loop {
			match node {
				NodeRef::Leaf(leaf) => return Cursor { stack, leaf, offset },
				NodeRef::Branch(b) => {
					let last = b.len() - 1;
					let mut i = 0;
					while i < last && at >= offset + b.sums[i].bytes {
						offset += b.sums[i].bytes;
						i += 1;
					}
					stack.push((b, i));
					node = b.kid(i);
				},
			}
		}
	}

	/// The text's leaves in order (no empty chunks).
	#[must_use]
	pub fn chunks(&self) -> Chunks<'_> {
		self.chunks_in(0..self.len())
	}

	/// The pieces of `range` in order, borrowed from the leaves.
	///
	/// # Panics
	///
	/// When `range` is out of bounds.
	#[must_use]
	pub fn chunks_in(&self, range: Range<usize>) -> Chunks<'_> {
		assert!(range.start <= range.end && range.end <= self.len(), "range {range:?} out of bounds");
		Chunks { rope: self, front: None, back: None, range }
	}

	/// Lines from line `line` on, as `(start byte, text without terminator)`,
	/// walking leaves once: lines inside a leaf are borrowed, only lines
	/// crossing a leaf seam are assembled.
	#[must_use]
	pub fn lines_at(&self, line: usize) -> Lines<'_> {
		let pos = self.line_to_byte(line);
		Lines {
			cursor: self.cursor(pos),
			pos,
			len: self.len(),
			done: line > self.sum.breaks as usize,
		}
	}

	/// The chars from byte `at` (a char boundary) to the end.
	#[must_use]
	pub fn chars_at(&self, at: usize) -> CharsAt<'_> {
		let cursor = self.cursor(at);
		let local = at.min(self.len()) - cursor.offset();
		CharsAt { chunk: &cursor.chunk()[local..], cursor }
	}

	/// The chars before byte `at` (a char boundary), nearest first.
	#[must_use]
	pub fn chars_before(&self, at: usize) -> CharsBefore<'_> {
		let at = at.min(self.len());
		let mut cursor = self.cursor(at);
		let mut local = at - cursor.offset();
		if local == 0 && cursor.prev_leaf() {
			local = cursor.chunk().len();
		}
		CharsBefore { chunk: &cursor.chunk()[..local], cursor }
	}

	/// A copy of `range` sharing every whole node, O(log n).
	///
	/// # Panics
	///
	/// When `range` is out of bounds or not on char boundaries.
	#[must_use]
	pub fn slice(&self, range: Range<usize>) -> Self {
		self.check_range(&range);
		let (_, rest) = split(&self.item(), range.start);
		let mut out = Self::new();
		out.set(rest.and_then(|r| split(&r, range.len()).0));
		out
	}

	/// Appends `other`, O(log n).
	pub fn append(&mut self, other: Self) {
		let joined = concat(self.item(), other.item());
		self.set(Some(joined));
	}

	/// Splits off and returns the text from `at` on, O(log n).
	///
	/// # Panics
	///
	/// When `at` is out of bounds or not a char boundary.
	pub fn split_off(&mut self, at: usize) -> Self {
		self.check_range(&(at..at));
		let (head, tail) = split(&self.item(), at);
		let mut out = Self::new();
		out.set(tail);
		self.set(head);
		out
	}

	/// Asserts `range` is in bounds and on char boundaries.
	fn check_range(&self, range: &Range<usize>) {
		assert!(range.start <= range.end && range.end <= self.len(), "range {range:?} out of bounds");
		assert!(
			self.is_char_boundary(range.start) && self.is_char_boundary(range.end),
			"range {range:?} not on char boundaries"
		);
	}

	/// Inserts `text` at byte `at`.
	///
	/// # Panics
	///
	/// When `at` is out of bounds or not a char boundary.
	pub fn insert(&mut self, at: usize, text: &str) {
		self.replace(at..at, text);
	}

	/// Removes `range`.
	///
	/// # Panics
	///
	/// When `range` is out of bounds or not on char boundaries.
	pub fn remove(&mut self, range: Range<usize>) {
		self.replace(range, "");
	}

	/// Replaces `range` with `text`: in place inside one leaf when it fits
	/// (typing), else by split and concatenation, O(log n + text).
	///
	/// # Panics
	///
	/// When `range` is out of bounds or not on char boundaries.
	pub fn replace(&mut self, range: Range<usize>, text: &str) {
		let Range { start, end } = range;
		assert!(start <= end && end <= self.len(), "range {range:?} out of bounds");
		if start == end && text.is_empty() {
			return;
		}
		if self.can_edit_in_leaf(start, end, text) {
			match &mut self.root {
				Node::Leaf(l) => {
					let leaf = Arc::make_mut(l);
					leaf.splice(start..end, text);
					self.sum = Summary::of(leaf.as_str());
				},
				Node::Branch(b) => {
					let b = Arc::make_mut(b);
					b.edit(start, end, text);
					self.sum = b.total();
				},
			}
			return;
		}
		self.check_range(&range);
		let (head, rest) = split(&self.item(), start);
		let tail = rest.and_then(|r| split(&r, end - start).1);
		let mid = match text.len() {
			0 => None,
			n if n <= LEAF_CAP => Some(leaf_item(text)),
			_ => Some(Self::from(text).item()),
		};
		self.set(concat_opt(concat_opt(head, mid), tail));
	}

	/// Whether `start..end → text` can be done inside one leaf: the range is
	/// in one leaf on char boundaries, the result fits, does not underfill
	/// against a sibling, and keeps `\r\n` pairs inside leaves.
	fn can_edit_in_leaf(&self, start: usize, end: usize, text: &str) -> bool {
		let mut node = self.root.as_ref();
		let mut base = 0;
		let mut parent: Option<(&Branch, usize)> = None;
		let leaf = loop {
			match node {
				NodeRef::Leaf(leaf) => break leaf,
				NodeRef::Branch(b) => {
					let (i, off) = b.kid_reaching(end - base);
					if start < base + off {
						return false;
					}
					base += off;
					parent = Some((b, i));
					node = b.kid(i);
				},
			}
		};
		let s = leaf.as_str();
		let (ls, le) = (start - base, end - base);
		if !s.is_char_boundary(ls) || !s.is_char_boundary(le) {
			return false;
		}
		let new_len = s.len() - (le - ls) + text.len();
		if new_len > LEAF_CAP {
			return false;
		}
		if let Some((b, i)) = parent {
			if new_len == 0 {
				return false;
			}
			let fits = |j: usize| b.sums[j].bytes + new_len <= LEAF_CAP;
			if new_len < s.len() && ((i > 0 && fits(i - 1)) || (i + 1 < b.len() && fits(i + 1))) {
				return false;
			}
			let bytes = s.as_bytes();
			let first = text.as_bytes().first().or_else(|| bytes.get(le)).copied();
			if ls == 0 && start > 0 && first == Some(b'\n') && self.byte(start - 1) == b'\r' {
				return false;
			}
			let last = if le < bytes.len() {
				bytes.last().copied()
			} else {
				text
					.as_bytes()
					.last()
					.or_else(|| ls.checked_sub(1).map(|j| &bytes[j]))
					.copied()
			};
			if le == bytes.len() && end < self.len() && last == Some(b'\r') && self.byte(end) == b'\n'
			{
				return false;
			}
		}
		true
	}

	/// Applies `changes` (made against this text) in one pass: sparse edits
	/// go through [`Rope::replace`] from the last to the first, so offsets
	/// stay valid and typing-sized edits stay in place; dense ones (more
	/// than one per ~1 KiB) rebuild the text in one streaming pass.
	///
	/// # Panics
	///
	/// When `changes.base_len() != self.len()`.
	pub fn apply(&mut self, changes: &ChangeSet) {
		assert_eq!(changes.base_len(), self.len(), "change set made against another text");
		let edits = changes.edits();
		if edits.len() > 16 && edits.len() * 1024 > self.len() {
			let mut b = Builder::new();
			let mut at = 0;
			for e in edits {
				for chunk in self.chunks_in(at..e.range.start) {
					b.push(chunk);
				}
				b.push(&e.text);
				at = e.range.end;
			}
			for chunk in self.chunks_in(at..self.len()) {
				b.push(chunk);
			}
			*self = b.finish();
			return;
		}
		for e in edits.iter().rev() {
			self.replace(e.range.clone(), &e.text);
		}
	}

	/// Shape statistics: leaves, branches, height, fill and heap bytes.
	#[must_use]
	pub fn stats(&self) -> Stats {
		/// Walks one subtree.
		fn walk(node: NodeRef<'_>, out: &mut Stats) {
			match node {
				NodeRef::Leaf(_) => {
					out.leaves += 1;
					out.heap_bytes += arc_size::<Leaf>();
				},
				NodeRef::Branch(b) => {
					out.branches += 1;
					out.heap_bytes += arc_size::<Branch>();
					for i in 0..b.len() {
						walk(b.kid(i), out);
					}
				},
			}
		}
		let mut out = Stats { height: self.root.height(), bytes: self.len(), ..Stats::default() };
		walk(self.root.as_ref(), &mut out);
		out
	}

	/// Checks every structural invariant (tests).
	#[cfg(test)]
	pub(crate) fn check(&self) {
		/// Checks one subtree; returns its summary.
		fn walk(node: NodeRef<'_>, height: u8, root: bool, prev_cr: &mut bool) -> Summary {
			match node {
				NodeRef::Leaf(l) => {
					assert_eq!(height, 0, "leaves at one depth");
					let s = l.as_str();
					assert!(root || !s.is_empty(), "empty non-root leaf");
					assert!(std::str::from_utf8(l.bytes()).is_ok());
					assert!(!(*prev_cr && s.starts_with('\n')), "\\r\\n split across leaves");
					if !s.is_empty() {
						*prev_cr = s.ends_with('\r');
					}
					Summary::of(s)
				},
				NodeRef::Branch(b) => {
					assert_eq!(b.height, height);
					assert!((1..=FANOUT).contains(&b.len()), "fanout {}", b.len());
					let mut total = Summary::default();
					for i in 0..b.len() {
						let s = walk(b.kid(i), height - 1, false, prev_cr);
						assert_eq!(s, b.sums[i], "stale child summary");
						total += s;
					}
					total
				},
			}
		}
		let s = walk(self.root.as_ref(), self.root.height(), true, &mut false);
		assert_eq!(s, self.sum, "stale root summary");
	}
}

impl From<&str> for Rope {
	fn from(s: &str) -> Self {
		let mut b = Builder::new();
		b.push(s);
		b.finish()
	}
}

impl From<String> for Rope {
	fn from(s: String) -> Self {
		Self::from(s.as_str())
	}
}

impl From<&Rope> for String {
	fn from(r: &Rope) -> Self {
		let mut out = Self::with_capacity(r.len());
		out.extend(r.chunks());
		out
	}
}

impl fmt::Display for Rope {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.chunks().try_for_each(|c| f.write_str(c))
	}
}

impl fmt::Debug for Rope {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		const MAX: usize = 256;
		let head = self.text(0..self.floor_char(MAX));
		write!(f, "Rope({} bytes, {:?}{})", self.len(), head, if self.len() > MAX { "…" } else { "" })
	}
}

impl PartialEq for Rope {
	fn eq(&self, other: &Self) -> bool {
		if self.sum != other.sum {
			return false;
		}
		if let Some(equal) = self.root.as_ref().aligned_eq(other.root.as_ref()) {
			return equal;
		}
		let (mut a, mut b) = (self.chunks(), other.chunks());
		let (mut x, mut y) = (&b""[..], &b""[..]);
		loop {
			if x.is_empty() {
				x = a.next().map_or_default(str::as_bytes);
			}
			if y.is_empty() {
				y = b.next().map_or_default(str::as_bytes);
			}
			if x.is_empty() || y.is_empty() {
				return x.is_empty() && y.is_empty();
			}
			let n = x.len().min(y.len());
			if x[..n] != y[..n] {
				return false;
			}
			(x, y) = (&x[n..], &y[n..]);
		}
	}
}

impl Eq for Rope {}

impl PartialEq<str> for Rope {
	fn eq(&self, other: &str) -> bool {
		self.len() == other.len() && {
			let mut at = 0;
			self.chunks().all(|c| {
				let same = other.as_bytes()[at..at + c.len()] == *c.as_bytes();
				at += c.len();
				same
			})
		}
	}
}

impl PartialEq<&str> for Rope {
	fn eq(&self, other: &&str) -> bool {
		*self == **other
	}
}

/// A position on one leaf, walking leaves in either direction without
/// allocating (depth ≤ 8 lives inline).
#[derive(Clone)]
pub struct Cursor<'a> {
	/// Branches above the leaf and the child index taken in each.
	stack:  SmallVec<[(&'a Branch, usize); 8]>,
	/// The current leaf.
	leaf:   &'a Leaf,
	/// Byte offset of the leaf's start.
	offset: usize,
}

impl<'a> Cursor<'a> {
	/// The current leaf's text.
	#[must_use]
	pub const fn chunk(&self) -> &'a str {
		self.leaf.as_str()
	}

	/// Byte offset of the current leaf's start.
	#[must_use]
	pub const fn offset(&self) -> usize {
		self.offset
	}

	/// Moves to the next leaf; false (unmoved) at the last one.
	pub fn next_leaf(&mut self) -> bool {
		let Some(depth) = self.stack.iter().rposition(|&(b, i)| i + 1 < b.len()) else {
			return false;
		};
		self.offset += self.leaf.len as usize;
		self.stack.truncate(depth + 1);
		let top = self.stack.last_mut().expect("depth exists");
		top.1 += 1;
		let mut node = top.0.kid(top.1);
		loop {
			match node {
				NodeRef::Leaf(leaf) => {
					self.leaf = leaf;
					return true;
				},
				NodeRef::Branch(b) => {
					self.stack.push((b, 0));
					node = b.kid(0);
				},
			}
		}
	}

	/// Moves to the previous leaf; false (unmoved) at the first one.
	pub fn prev_leaf(&mut self) -> bool {
		let Some(depth) = self.stack.iter().rposition(|&(_, i)| i > 0) else {
			return false;
		};
		self.stack.truncate(depth + 1);
		let top = self.stack.last_mut().expect("depth exists");
		top.1 -= 1;
		let mut node = top.0.kid(top.1);
		loop {
			match node {
				NodeRef::Leaf(leaf) => {
					self.leaf = leaf;
					self.offset -= leaf.len as usize;
					return true;
				},
				NodeRef::Branch(b) => {
					let last = b.len() - 1;
					self.stack.push((b, last));
					node = b.kid(last);
				},
			}
		}
	}
}

/// The pieces of a byte range in either direction, see [`Rope::chunks_in`].
#[derive(Clone)]
pub struct Chunks<'a> {
	/// The rope.
	rope:  &'a Rope,
	/// On the leaf holding `range.start`, once iterated forward.
	front: Option<Cursor<'a>>,
	/// On the leaf holding `range.end - 1`, once iterated backward.
	back:  Option<Cursor<'a>>,
	/// Not yet yielded.
	range: Range<usize>,
}

impl<'a> Iterator for Chunks<'a> {
	type Item = &'a str;

	fn next(&mut self) -> Option<&'a str> {
		if self.range.is_empty() {
			return None;
		}
		let (rope, start) = (self.rope, self.range.start);
		let cursor = self.front.get_or_insert_with(|| rope.cursor(start));
		let s = cursor.chunk();
		let from = start - cursor.offset();
		let to = (self.range.end - cursor.offset()).min(s.len());
		self.range.start += to - from;
		if !self.range.is_empty() {
			cursor.next_leaf();
		}
		Some(&s[from..to])
	}
}

impl<'a> DoubleEndedIterator for Chunks<'a> {
	fn next_back(&mut self) -> Option<&'a str> {
		if self.range.is_empty() {
			return None;
		}
		let (rope, end) = (self.rope, self.range.end);
		let cursor = self.back.get_or_insert_with(|| rope.cursor(end - 1));
		let s = cursor.chunk();
		let from = self.range.start.saturating_sub(cursor.offset());
		let to = end - cursor.offset();
		self.range.end -= to - from;
		if !self.range.is_empty() {
			cursor.prev_leaf();
		}
		Some(&s[from..to])
	}
}

/// Lines in order, see [`Rope::lines_at`].
#[derive(Clone)]
pub struct Lines<'a> {
	/// On the leaf holding `pos` (or the last leaf).
	cursor: Cursor<'a>,
	/// Start of the next line.
	pos:    usize,
	/// Text length.
	len:    usize,
	/// The last line was yielded.
	done:   bool,
}

impl<'a> Iterator for Lines<'a> {
	type Item = (usize, Cow<'a, str>);

	fn next(&mut self) -> Option<Self::Item> {
		if self.done {
			return None;
		}
		let start = self.pos;
		let mut chunk = self.cursor.chunk();
		let mut local = start - self.cursor.offset();
		if local == chunk.len() && self.cursor.next_leaf() {
			chunk = self.cursor.chunk();
			local = 0;
		}
		if let Some(brk) = lines::next_break(chunk.as_bytes(), local) {
			self.pos = self.cursor.offset() + brk.end;
			return Some((start, Cow::Borrowed(&chunk[local..brk.start])));
		}
		let mut owned: Option<String> = None;
		let mut piece = &chunk[local..];
		loop {
			if !self.cursor.next_leaf() {
				self.done = true;
				self.pos = self.len;
				return Some((
					start,
					owned.map_or(Cow::Borrowed(piece), |mut s| {
						s.push_str(piece);
						Cow::Owned(s)
					}),
				));
			}
			owned.get_or_insert_default().push_str(piece);
			let chunk = self.cursor.chunk();
			if let Some(brk) = lines::next_break(chunk.as_bytes(), 0) {
				let mut s = owned.expect("started");
				s.push_str(&chunk[..brk.start]);
				self.pos = self.cursor.offset() + brk.end;
				return Some((start, Cow::Owned(s)));
			}
			piece = chunk;
		}
	}
}

/// Chars from a position forward, see [`Rope::chars_at`].
#[derive(Clone)]
pub struct CharsAt<'a> {
	/// Rest of the current leaf.
	chunk:  &'a str,
	/// On the current leaf.
	cursor: Cursor<'a>,
}

impl Iterator for CharsAt<'_> {
	type Item = char;

	fn next(&mut self) -> Option<char> {
		loop {
			let mut it = self.chunk.chars();
			if let Some(c) = it.next() {
				self.chunk = it.as_str();
				return Some(c);
			}
			if !self.cursor.next_leaf() {
				return None;
			}
			self.chunk = self.cursor.chunk();
		}
	}
}

/// Chars before a position, nearest first, see [`Rope::chars_before`].
#[derive(Clone)]
pub struct CharsBefore<'a> {
	/// Unread start of the current leaf.
	chunk:  &'a str,
	/// On the current leaf.
	cursor: Cursor<'a>,
}

impl Iterator for CharsBefore<'_> {
	type Item = char;

	fn next(&mut self) -> Option<char> {
		loop {
			let mut it = self.chunk.chars();
			if let Some(c) = it.next_back() {
				self.chunk = it.as_str();
				return Some(c);
			}
			if !self.cursor.prev_leaf() {
				return None;
			}
			self.chunk = self.cursor.chunk();
		}
	}
}

/// Builds a rope from streamed text in O(n), bottom-up.
///
/// Chunks are whole `&str`s (any split point between chars); a `\r` ending
/// one chunk still pairs with a `\n` starting the next. Leaves come out full
/// (the last two are balanced), branches 16 wide.
pub struct Builder {
	/// The partial leaf being filled.
	buf:    String,
	/// The last complete leaf, held back to balance the tail at `finish`.
	last:   Option<Item>,
	/// `levels[h]`: completed items of height `h` waiting for a parent.
	levels: Vec<SmallVec<[Item; FANOUT]>>,
}

impl Default for Builder {
	fn default() -> Self {
		Self::new()
	}
}

impl Builder {
	/// An empty builder.
	#[must_use]
	pub const fn new() -> Self {
		Self { buf: String::new(), last: None, levels: Vec::new() }
	}

	/// Appends `text`.
	pub fn push(&mut self, text: &str) {
		let mut s = text;
		while !s.is_empty() {
			let room = LEAF_CAP - self.buf.len();
			if s.len() <= room {
				if self.buf.capacity() == 0 {
					self.buf.reserve_exact(LEAF_CAP);
				}
				self.buf.push_str(s);
				return;
			}
			if self.buf.is_empty() {
				let n = leaf_cut(s, LEAF_CAP);
				self.emit(leaf_item(&s[..n]));
				s = &s[n..];
				continue;
			}
			let n = leaf_cut(s, room);
			if n == 0 && self.buf.ends_with('\r') && s.starts_with('\n') {
				// A full buffer ending in `\r` before a `\n`: the `\r` moves on.
				let item = leaf_item(&self.buf[..self.buf.len() - 1]);
				self.emit(item);
				self.buf.clear();
				self.buf.push('\r');
				continue;
			}
			self.buf.push_str(&s[..n]);
			s = &s[n..];
			let item = leaf_item(&self.buf);
			self.emit(item);
			self.buf.clear();
		}
	}

	/// Queues a complete leaf.
	fn emit(&mut self, item: Item) {
		if let Some(prev) = self.last.replace(item) {
			self.push_item(0, prev);
		}
	}

	/// Adds an item of height `level`, packing full levels upward.
	fn push_item(&mut self, level: usize, item: Item) {
		if self.levels.len() <= level {
			self.levels.push(SmallVec::new());
		}
		if self.levels[level].len() == FANOUT {
			let group = std::mem::take(&mut self.levels[level]);
			let packed = Branch::from_items(group, level as u8);
			self.push_item(level + 1, packed);
		}
		self.levels[level].push(item);
	}

	/// Bytes pushed so far.
	#[must_use]
	pub fn len(&self) -> usize {
		let mut n = self.buf.len() + self.last.as_ref().map_or_default(|i| i.1.bytes);
		for level in &self.levels {
			n += level.iter().map(|i| i.1.bytes).sum::<usize>();
		}
		n
	}

	/// Whether nothing was pushed.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// The rope.
	#[must_use]
	pub fn finish(mut self) -> Rope {
		let tail = std::mem::take(&mut self.buf);
		match (self.last.take(), tail.is_empty()) {
			(Some(prev), false) if tail.len() < LEAF_CAP / 2 => {
				let Node::Leaf(l) = &prev.0 else {
					unreachable!("leaf")
				};
				let mut joined = String::with_capacity(l.len as usize + tail.len());
				joined.push_str(l.as_str());
				joined.push_str(&tail);
				if joined.len() <= LEAF_CAP {
					self.push_item(0, leaf_item(&joined));
				} else {
					let mid = leaf_cut(&joined, joined.len() / 2);
					self.push_item(0, leaf_item(&joined[..mid]));
					self.push_item(0, leaf_item(&joined[mid..]));
				}
			},
			(prev, _) => {
				if let Some(prev) = prev {
					self.push_item(0, prev);
				}
				if !tail.is_empty() {
					self.push_item(0, leaf_item(&tail));
				}
			},
		}
		let mut carry: SmallVec<[Item; 4]> = SmallVec::new();
		let mut level = 0;
		loop {
			let mut items: SmallVec<[Item; 36]> = match self.levels.get_mut(level) {
				Some(l) => std::mem::take(l).into_iter().collect(),
				None => SmallVec::new(),
			};
			items.extend(carry.drain(..));
			let higher = self.levels.iter().skip(level + 1).any(|l| !l.is_empty());
			if !higher && items.len() <= 1 {
				let mut rope = Rope::new();
				if let Some(mut root) = items.into_iter().next() {
					collapse(&mut root);
					rope.set(Some(root));
				}
				return rope;
			}
			carry = regroup(items, level as u8);
			level += 1;
		}
	}
}

#[cfg(test)]
mod tests;

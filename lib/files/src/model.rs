//! The tree a front end shows: an arena of nodes that listings merge into
//! ([`Tree`]), and its visible rows ([`Flat`]), updated incrementally.
//!
//! - Nodes live in one `Vec` and are named by [`NodeIx`]; freed slots are
//!   reused. A folder's children are one contiguous run of `Tree::kids` sorted
//!   by [`crate::sort::order`], so resolving a path is a binary search per
//!   component and merging a new listing is a linear walk.
//! - Merging keeps the index of every entry whose name and folder-ness survive,
//!   so selection, open state and scroll anchors stay put through watcher
//!   refreshes and reconnects.
//! - Names are raw bytes in one buffer (non-UTF-8 names survive); the kids and
//!   names buffers are compacted when more than half of them is garbage.
//! - [`Flat`] is the visible order: expanding splices the folder's visible
//!   subtree in, collapsing removes its range, and a folder's refresh rewrites
//!   only its own range. Chains of folders that each hold one folder show as
//!   one row (compact folders) when [`View::compact`] is on.
//! - A [`View`] may show each folder's entries by another key ([`View::by`]):
//!   the rows follow it while `Tree::kids` keeps the name order lookups need. A
//!   manual order is the front end's, set per folder as ranks
//!   ([`Tree::set_ranks`]).

use std::{
	borrow::Cow,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
};

use stencil_hash::HashMap;

use crate::{
	listing::{Flags, Kind, Listing},
	search::GlobFilter,
	sort,
	status::{Status, StatusDelta, StatusMap},
};

/// A generation no [`Tree`] or [`Flat`] in the process has had: a front end
/// that swaps one tree for another (filter results rebuilt per query) must
/// never see an equal generation with different contents.
fn next_generation() -> u64 {
	static NEXT: AtomicU64 = AtomicU64::new(1);
	NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A node of a [`Tree`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeIx(pub u32);

impl NodeIx {
	/// No node.
	pub const NONE: Self = Self(u32::MAX);

	/// The slot index.
	const fn at(self) -> usize {
		self.0 as usize
	}
}

/// Whether a folder's children are known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Load {
	/// Never listed.
	#[default]
	Unloaded,
	/// A listing was asked for.
	Loading,
	/// Listed (children are current as of the last listing).
	Loaded,
	/// Listing failed ([`Tree::error`] has the message).
	Failed,
}

/// Node facts beyond the listing's [`Flags`].
struct Bits;

impl Bits {
	/// Cut to the pasteboard (rendered dim until pasted).
	const CUT: u8 = 4;
	/// Excluded by a tree glob on this entry or one of its folders.
	const EXCLUDED: u8 = 8;
	/// The slot is free.
	const FREE: u8 = 2;
	/// Shown open (expanded).
	const OPEN: u8 = 1;
}

/// One entry (56 bytes).
#[derive(Clone, Copy, Debug)]
struct Node {
	/// Its folder (`NONE` for the root).
	parent:     NodeIx,
	/// Name offset into `Tree::names`.
	name_off:   u32,
	/// Name length.
	name_len:   u16,
	/// Levels below the root's children (the root and its children are 0).
	depth:      u16,
	/// Children: start in `Tree::kids`.
	kids_start: u32,
	/// Children: count.
	kids_len:   u32,
	/// Size in bytes (when `flags.has(Flags::META)`).
	size:       u64,
	/// Modification time in Unix seconds (when `flags.has(Flags::META)`).
	mtime:      i64,
	/// Creation time in Unix seconds (when `flags.has(Flags::META)`).
	btime:      i64,
	/// POSIX permission bits (when `flags.has(Flags::META)`).
	mode:       u32,
	/// What it is.
	kind:       Kind,
	/// Listing state (folders).
	load:       Load,
	/// Listing facts.
	flags:      Flags,
	/// [`Bits`].
	bits:       u8,
	/// Own git status.
	status:     Status,
	/// Strongest status at or below it (folders).
	agg:        Status,
}

/// What a merge changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Merged {
	/// Entries that appeared.
	pub added:   u32,
	/// Entries that went away (with their subtrees).
	pub removed: u32,
}

/// The arena of everything listed under one root.
pub struct Tree {
	/// Every node; free slots have `Bits::FREE`.
	nodes:        Vec<Node>,
	/// Free slots.
	free:         Vec<NodeIx>,
	/// Every name, back to back.
	names:        Vec<u8>,
	/// Bytes of `names` no live node uses.
	name_garbage: usize,
	/// Every folder's children, one sorted run each.
	kids:         Vec<NodeIx>,
	/// Entries of `kids` no run uses.
	kid_garbage:  usize,
	/// Why listings failed.
	errors:       HashMap<NodeIx, String>,
	/// Places in their folder's manual order ([`Self::set_ranks`]).
	ranks:        HashMap<NodeIx, u32>,
	/// Git status of every changed path (paths relative to the root).
	status:       StatusMap,
	/// User exclusions from the visible tree; listings and paths stay intact.
	exclusions:   Option<Arc<GlobFilter>>,
	/// Bumps on every change.
	generation:   u64,
	/// Scratch path buffer.
	scratch:      Vec<u8>,
}

impl Default for Tree {
	fn default() -> Self {
		Self::new()
	}
}

impl Tree {
	/// A tree with only its (unlisted) root.
	pub fn new() -> Self {
		let root = Node {
			parent:     NodeIx::NONE,
			name_off:   0,
			name_len:   0,
			depth:      0,
			kids_start: 0,
			kids_len:   0,
			size:       0,
			mtime:      0,
			btime:      0,
			mode:       0,
			kind:       Kind::Dir,
			load:       Load::Unloaded,
			flags:      Flags(0),
			bits:       Bits::OPEN,
			status:     Status::Clean,
			agg:        Status::Clean,
		};
		Self {
			nodes:        vec![root],
			free:         Vec::new(),
			names:        Vec::new(),
			name_garbage: 0,
			kids:         Vec::new(),
			kid_garbage:  0,
			errors:       HashMap::default(),
			ranks:        HashMap::default(),
			status:       StatusMap::default(),
			exclusions:   None,
			generation:   next_generation(),
			scratch:      Vec::new(),
		}
	}

	/// The root folder.
	pub const fn root(&self) -> NodeIx {
		NodeIx(0)
	}

	/// Bumps on every change (merges, status, open state).
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// Whether `ix` names a live node.
	pub fn is_live(&self, ix: NodeIx) -> bool {
		self
			.nodes
			.get(ix.at())
			.is_some_and(|n| n.bits & Bits::FREE == 0)
	}

	/// Its raw name (empty for the root).
	pub fn name(&self, ix: NodeIx) -> &[u8] {
		let n = &self.nodes[ix.at()];
		&self.names[n.name_off as usize..n.name_off as usize + n.name_len as usize]
	}

	/// Its name for display (lossy only when not UTF-8).
	pub fn name_str(&self, ix: NodeIx) -> Cow<'_, str> {
		String::from_utf8_lossy(self.name(ix))
	}

	/// Its folder (`NONE` for the root).
	pub fn parent(&self, ix: NodeIx) -> NodeIx {
		self.nodes[ix.at()].parent
	}

	/// Its children in order (empty until listed).
	pub fn kids(&self, ix: NodeIx) -> &[NodeIx] {
		let n = &self.nodes[ix.at()];
		&self.kids[n.kids_start as usize..(n.kids_start + n.kids_len) as usize]
	}

	/// What it is.
	pub fn kind(&self, ix: NodeIx) -> Kind {
		self.nodes[ix.at()].kind
	}

	/// Its listing facts (ignored, hidden, executable, metadata).
	pub fn flags(&self, ix: NodeIx) -> Flags {
		self.nodes[ix.at()].flags
	}

	/// Whether per-entry metadata (`size`, `mtime`, `mode`) was populated.
	pub fn has_meta(&self, ix: NodeIx) -> bool {
		self.nodes[ix.at()].flags.has(Flags::META)
	}

	/// Its file size in bytes (0 for folders or when `!has_meta`).
	pub fn size(&self, ix: NodeIx) -> u64 {
		self.nodes[ix.at()].size
	}

	/// Its modification time in Unix seconds (0 when `!has_meta`).
	pub fn mtime(&self, ix: NodeIx) -> i64 {
		self.nodes[ix.at()].mtime
	}

	/// Its creation time in Unix seconds (0 when unknown or `!has_meta`).
	pub fn btime(&self, ix: NodeIx) -> i64 {
		self.nodes[ix.at()].btime
	}

	/// Its POSIX permission mode bits (0 when unavailable or `!has_meta`).
	pub fn mode(&self, ix: NodeIx) -> u32 {
		self.nodes[ix.at()].mode
	}

	/// Its place in its folder's manual order, when it has one.
	pub fn rank(&self, ix: NodeIx) -> Option<u32> {
		self.ranks.get(&ix).copied()
	}

	/// Sets `dir`'s manual order: its children named in `names` take their
	/// places in that order (names it doesn't hold are skipped); the rest
	/// have none (they follow by name under [`sort::By::Manual`]).
	pub fn set_ranks<'a>(&mut self, dir: NodeIx, names: impl IntoIterator<Item = &'a [u8]>) {
		let mut changed = false;
		if !self.ranks.is_empty() {
			let n = &self.nodes[dir.at()];
			let (start, len) = (n.kids_start as usize, n.kids_len as usize);
			for kid in &self.kids[start..start + len] {
				changed |= self.ranks.remove(kid).is_some();
			}
		}
		let mut rank = 0;
		for name in names {
			if let Some(kid) = self
				.child(dir, name, true)
				.or_else(|| self.child(dir, name, false))
			{
				self.ranks.insert(kid, rank);
				rank += 1;
				changed = true;
			}
		}
		if changed {
			self.generation = next_generation();
		}
	}

	/// Its listing state.
	pub fn load(&self, ix: NodeIx) -> Load {
		self.nodes[ix.at()].load
	}

	/// Levels below the root's children.
	pub fn depth(&self, ix: NodeIx) -> u16 {
		self.nodes[ix.at()].depth
	}

	/// Whether it shows open.
	pub fn is_open(&self, ix: NodeIx) -> bool {
		self.nodes[ix.at()].bits & Bits::OPEN != 0
	}

	/// Whether it is cut to the pasteboard.
	pub fn is_cut(&self, ix: NodeIx) -> bool {
		self.nodes[ix.at()].bits & Bits::CUT != 0
	}

	/// Its own git status.
	pub fn status(&self, ix: NodeIx) -> Status {
		self.nodes[ix.at()].status
	}

	/// The strongest git status at or below it.
	pub fn aggregate(&self, ix: NodeIx) -> Status {
		self.nodes[ix.at()].agg
	}

	/// Why listing it failed.
	pub fn error(&self, ix: NodeIx) -> Option<&str> {
		self.errors.get(&ix).map(String::as_str)
	}

	/// The status map (paths relative to the root).
	pub const fn statuses(&self) -> &StatusMap {
		&self.status
	}

	/// Whether the tree has any compiled exclusions.
	pub const fn has_exclusions(&self) -> bool {
		self.exclusions.is_some()
	}

	/// Sets the visible-path exclusions. The caller rebuilds its flat rows.
	pub fn set_exclusions(&mut self, exclusions: Option<Arc<GlobFilter>>) {
		if let Some(filter) = &exclusions {
			let match_path = filter.has_path_exclusions();
			let mut path = std::mem::take(&mut self.scratch);
			// Visit parents before children. Recycled slots need not be in tree
			// order.
			let mut stack = self.kids(self.root()).to_vec();
			while let Some(ix) = stack.pop() {
				let excluded = self.excluded(self.parent(ix)) || {
					let rel = if match_path {
						self.rel_path(ix, &mut path);
						path.as_slice()
					} else {
						self.name(ix)
					};
					filter.excludes_entry(&String::from_utf8_lossy(rel))
				};
				let bits = &mut self.nodes[ix.at()].bits;
				if excluded {
					*bits |= Bits::EXCLUDED;
				} else {
					*bits &= !Bits::EXCLUDED;
				}
				stack.extend_from_slice(self.kids(ix));
			}
			self.scratch = path;
		} else if self.exclusions.is_some() {
			for node in &mut self.nodes {
				node.bits &= !Bits::EXCLUDED;
			}
		}
		self.exclusions = exclusions;
		self.generation = next_generation();
	}

	/// Whether a root-relative path (even one not yet listed) is excluded.
	pub fn excludes_path(&self, rel: &[u8]) -> bool {
		self
			.exclusions
			.as_ref()
			.is_some_and(|filter| filter.excludes_path(&String::from_utf8_lossy(rel)))
	}

	/// Whether this entry or any of its folders is excluded.
	fn excluded(&self, ix: NodeIx) -> bool {
		self.nodes[ix.at()].bits & Bits::EXCLUDED != 0
	}

	/// Whether `ancestor` is `ix` or one of its folders.
	pub fn contains(&self, ancestor: NodeIx, mut ix: NodeIx) -> bool {
		while ix != NodeIx::NONE {
			if ix == ancestor {
				return true;
			}
			ix = self.parent(ix);
		}
		false
	}

	/// Writes `ix`'s path relative to the root (`/`-separated) into `out`.
	pub fn rel_path(&self, ix: NodeIx, out: &mut Vec<u8>) {
		out.clear();
		let mut chain = [NodeIx::NONE; 64];
		let mut deep = Vec::new();
		let mut n = 0;
		let mut at = ix;
		while at != NodeIx::NONE && at != self.root() {
			if n < chain.len() {
				chain[n] = at;
			} else {
				deep.push(at);
			}
			n += 1;
			at = self.parent(at);
		}
		for &node in deep
			.iter()
			.rev()
			.chain(chain[..n.min(chain.len())].iter().rev())
		{
			if !out.is_empty() {
				out.push(b'/');
			}
			out.extend_from_slice(self.name(node));
		}
	}

	/// `ix`'s path relative to the root.
	pub fn rel(&self, ix: NodeIx) -> Vec<u8> {
		let mut out = Vec::new();
		self.rel_path(ix, &mut out);
		out
	}

	/// The node at relative path `rel` (`b""` is the root), if listed.
	pub fn resolve(&self, rel: &[u8]) -> Option<NodeIx> {
		let mut at = self.root();
		if rel.is_empty() {
			return Some(at);
		}
		let mut parts = rel
			.split(|&c| c == b'/')
			.filter(|p| !p.is_empty())
			.peekable();
		while let Some(part) = parts.next() {
			let last = parts.peek().is_none();
			at = self.child(at, part, true).or_else(|| {
				if last {
					self.child(at, part, false)
				} else {
					None
				}
			})?;
		}
		Some(at)
	}

	/// `dir`'s child named `name` (a folder with `is_dir`).
	pub fn child(&self, dir: NodeIx, name: &[u8], is_dir: bool) -> Option<NodeIx> {
		let kids = self.kids(dir);
		kids
			.binary_search_by(|&k| sort::order(self.kind(k).is_dir(), self.name(k), is_dir, name))
			.ok()
			.map(|i| kids[i])
	}

	/// The deepest listed node on the way to `rel` and whether it is `rel`
	/// itself.
	pub fn nearest(&self, rel: &[u8]) -> (NodeIx, bool) {
		let mut at = self.root();
		let mut parts = rel
			.split(|&c| c == b'/')
			.filter(|p| !p.is_empty())
			.peekable();
		while let Some(part) = parts.next() {
			let last = parts.peek().is_none();
			let next = self.child(at, part, true).or_else(|| {
				if last {
					self.child(at, part, false)
				} else {
					None
				}
			});
			match next {
				Some(n) => at = n,
				None => return (at, false),
			}
		}
		(at, true)
	}

	/// Marks `dir` as being listed (it shows a pulse while loading).
	pub fn set_loading(&mut self, dir: NodeIx) {
		let node = &mut self.nodes[dir.at()];
		if node.load != Load::Loaded {
			node.load = Load::Loading;
			self.generation = next_generation();
		}
	}

	/// Records that listing `dir` failed with `error`.
	pub fn fail(&mut self, dir: NodeIx, error: String) {
		self.nodes[dir.at()].load = Load::Failed;
		self.errors.insert(dir, error);
		self.generation = next_generation();
	}

	/// Opens or closes `dir` (only the flag; the [`Flat`] follows with
	/// [`Flat::expand`] / [`Flat::collapse`]).
	pub fn set_open(&mut self, dir: NodeIx, open: bool) {
		let node = &mut self.nodes[dir.at()];
		let bits = if open {
			node.bits | Bits::OPEN
		} else {
			node.bits & !Bits::OPEN
		};
		if bits != node.bits {
			node.bits = bits;
			self.generation = next_generation();
		}
	}

	/// Marks or unmarks `ix` as cut.
	pub fn set_cut(&mut self, ix: NodeIx, cut: bool) {
		let node = &mut self.nodes[ix.at()];
		let bits = if cut {
			node.bits | Bits::CUT
		} else {
			node.bits & !Bits::CUT
		};
		if bits != node.bits {
			node.bits = bits;
			self.generation = next_generation();
		}
	}

	/// Replaces `dir`'s children with `listing`: entries that survive (same
	/// name, same folder-ness) keep their node and subtree, new ones are
	/// added unlisted, missing ones are freed with their subtrees.
	///
	/// Slots freed here are reused only by later merges: before the next
	/// merge, refresh every [`Flat`] of this tree ([`Flat::refresh`]), or
	/// leave them unread until a [`Flat::rebuild`] after the last merge.
	pub fn merge(&mut self, dir: NodeIx, listing: &Listing) -> Merged {
		let mut merged = Merged::default();
		let mut reusable = std::mem::take(&mut self.free);
		let depth = if dir == self.root() {
			0
		} else {
			self.depth(dir) + 1
		};
		let (old_start, old_len) = {
			let n = &self.nodes[dir.at()];
			(n.kids_start as usize, n.kids_len as usize)
		};
		let mut path = std::mem::take(&mut self.scratch);
		self.rel_path(dir, &mut path);
		if !path.is_empty() {
			path.push(b'/');
		}
		let base = path.len();
		let inherited = self.excluded(dir);
		let match_path = !inherited
			&& self
				.exclusions
				.as_deref()
				.is_some_and(GlobFilter::has_path_exclusions);
		let start = self.kids.len();
		let (mut i, mut j) = (0, 0);
		while i < old_len || j < listing.len() {
			let old = (i < old_len).then(|| self.kids[old_start + i]);
			let new = (j < listing.len()).then(|| listing.get(j));
			let order = match (old, new) {
				(Some(o), Some(e)) => {
					sort::order(self.kind(o).is_dir(), self.name(o), e.kind.is_dir(), e.name)
				},
				(Some(_), None) => std::cmp::Ordering::Less,
				_ => std::cmp::Ordering::Greater,
			};
			match order {
				std::cmp::Ordering::Less => {
					self.free_subtree(old.unwrap_or(NodeIx::NONE));
					merged.removed += 1;
					i += 1;
				},
				std::cmp::Ordering::Greater => {
					let e = listing.get(j);
					path.truncate(base);
					path.extend_from_slice(e.name);
					let status = self.status.own(&path);
					let agg = if e.kind.is_dir() {
						self.status.aggregate(&path)
					} else {
						status
					};
					let ix = self.alloc_from(&mut reusable, Node {
						parent: dir,
						name_off: 0,
						name_len: 0,
						depth,
						kids_start: 0,
						kids_len: 0,
						size: e.size,
						mtime: e.mtime,
						btime: e.btime,
						mode: e.mode,
						kind: e.kind,
						load: Load::Unloaded,
						flags: e.flags,
						bits: if inherited { Bits::EXCLUDED } else { 0 },
						status,
						agg,
					});
					self.set_name(ix, e.name);
					if !inherited && let Some(filter) = &self.exclusions {
						let name = self.name(ix);
						let rel = if match_path {
							&path[..base + name.len()]
						} else {
							name
						};
						if filter.excludes_entry(&String::from_utf8_lossy(rel)) {
							self.nodes[ix.at()].bits |= Bits::EXCLUDED;
						}
					}
					self.kids.push(ix);
					merged.added += 1;
					j += 1;
				},
				std::cmp::Ordering::Equal => {
					let (o, e) = (old.unwrap_or(NodeIx::NONE), listing.get(j));
					let node = &mut self.nodes[o.at()];
					node.kind = e.kind;
					node.flags = e.flags;
					node.size = e.size;
					node.mtime = e.mtime;
					node.btime = e.btime;
					node.mode = e.mode;
					self.kids.push(o);
					(i, j) = (i + 1, j + 1);
				},
			}
		}
		self.scratch = path;
		reusable.append(&mut self.free);
		self.free = reusable;
		let node = &mut self.nodes[dir.at()];
		node.kids_start = start as u32;
		node.kids_len = (self.kids.len() - start) as u32;
		node.load = Load::Loaded;
		self.kid_garbage += old_len;
		self.errors.remove(&dir);
		self.generation = next_generation();
		if self.kid_garbage > 4096 && self.kid_garbage * 2 > self.kids.len() {
			self.compact_kids();
		}
		if self.name_garbage > 1 << 16 && self.name_garbage * 2 > self.names.len() {
			self.compact_names();
		}
		merged
	}

	/// Forgets `dir`'s children (collapsed long enough, or its listing is
	/// stale): they are freed and it reads unlisted.
	pub fn unload(&mut self, dir: NodeIx) {
		let kids = self.kids(dir).to_vec();
		for kid in kids {
			self.free_subtree(kid);
		}
		let node = &mut self.nodes[dir.at()];
		self.kid_garbage += node.kids_len as usize;
		node.kids_len = 0;
		node.load = Load::Unloaded;
		self.generation = next_generation();
	}

	/// Applies a status delta: updates the map and every listed node it
	/// names.
	pub fn apply_status(&mut self, delta: &StatusDelta) {
		self.status.apply(delta);
		for (path, status) in &delta.changed {
			if let Some(ix) = self.resolve(path) {
				self.nodes[ix.at()].status = *status;
				if !self.kind(ix).is_dir() {
					self.nodes[ix.at()].agg = *status;
				}
			}
		}
		for (path, _) in &delta.dirs {
			if let Some(ix) = self.resolve(path) {
				self.restatus(ix);
			}
		}
		for (path, status) in &delta.aggregates {
			if let Some(ix) = self.resolve(path) {
				self.nodes[ix.at()].agg = *status;
			}
		}
		self.generation = next_generation();
	}

	/// Replaces every status (a new repository, or none).
	pub fn set_statuses(&mut self, map: StatusMap) {
		self.status = map;
		self.restatus(self.root());
		self.generation = next_generation();
	}

	/// Re-reads `ix`'s subtree's statuses from the map.
	fn restatus(&mut self, ix: NodeIx) {
		let mut stack = vec![ix];
		let mut path = Vec::new();
		while let Some(at) = stack.pop() {
			self.rel_path(at, &mut path);
			let own = self.status.own(&path);
			let dir = self.kind(at).is_dir();
			let agg = if dir {
				self.status.aggregate(&path)
			} else {
				own
			};
			let node = &mut self.nodes[at.at()];
			node.status = own;
			node.agg = agg;
			stack.extend_from_slice(self.kids(at));
		}
	}

	/// Heap bytes held, per part: `(nodes, names, kids)`.
	pub const fn bytes(&self) -> (usize, usize, usize) {
		(
			self.nodes.capacity() * size_of::<Node>(),
			self.names.capacity(),
			self.kids.capacity() * size_of::<NodeIx>(),
		)
	}

	/// How many live nodes it holds (the root included).
	pub const fn len(&self) -> usize {
		self.nodes.len() - self.free.len()
	}

	/// Whether only the root is known.
	pub const fn is_empty(&self) -> bool {
		self.len() <= 1
	}

	/// Builds a fully open tree of `paths` (relative, `/`-separated, with
	/// whether each is a folder): the filter's results with their
	/// ancestors. Statuses come from `status`. Also returns each path's
	/// node, in order (no second lookup per match).
	pub fn from_paths<'a>(
		paths: impl IntoIterator<Item = (&'a [u8], bool)>,
		status: &StatusMap,
	) -> (Self, Vec<NodeIx>) {
		let mut tree = Self::new();
		let mut kids: Vec<Vec<NodeIx>> = vec![Vec::new()];
		let mut index: HashMap<(NodeIx, &'a [u8]), NodeIx> = HashMap::default();
		let paths = paths.into_iter();
		let mut nodes = Vec::with_capacity(paths.size_hint().0);
		for (path, is_dir) in paths {
			let mut at = tree.root();
			let mut parts = path
				.split(|&c| c == b'/')
				.filter(|p| !p.is_empty())
				.peekable();
			let mut end = 0;
			while let Some(part) = parts.next() {
				end += part.len() + usize::from(end > 0);
				let dir = parts.peek().is_some() || is_dir;
				if let Some(&ix) = index.get(&(at, part)) {
					at = ix;
					continue;
				}
				let rel = &path[..end];
				let own = status.own(rel);
				let ix = tree.alloc(Node {
					parent:     at,
					name_off:   0,
					name_len:   0,
					depth:      if at == tree.root() {
						0
					} else {
						tree.depth(at) + 1
					},
					kids_start: 0,
					kids_len:   0,
					size:       0,
					mtime:      0,
					btime:      0,
					mode:       0,
					kind:       if dir { Kind::Dir } else { Kind::File },
					load:       Load::Loaded,
					flags:      Flags(if part.first() == Some(&b'.') {
						Flags::HIDDEN
					} else {
						0
					}),
					bits:       Bits::OPEN,
					status:     own,
					agg:        if dir { status.aggregate(rel) } else { own },
				});
				tree.set_name(ix, part);
				index.insert((at, part), ix);
				if kids.len() <= ix.at() {
					kids.resize(ix.at() + 1, Vec::new());
				}
				kids[at.at()].push(ix);
				at = ix;
			}
			nodes.push(at);
		}
		for (i, mut run) in kids.into_iter().enumerate() {
			run.sort_unstable_by(|&a, &b| {
				sort::order(tree.kind(a).is_dir(), tree.name(a), tree.kind(b).is_dir(), tree.name(b))
			});
			let start = tree.kids.len();
			tree.kids.extend_from_slice(&run);
			let node = &mut tree.nodes[i];
			node.kids_start = start as u32;
			node.kids_len = run.len() as u32;
			node.load = Load::Loaded;
		}
		(tree, nodes)
	}

	/// A slot for `node`, a fresh one (building filter trees).
	fn alloc(&mut self, node: Node) -> NodeIx {
		self.nodes.push(node);
		NodeIx(self.nodes.len() as u32 - 1)
	}

	/// A slot for `node`, reusing one of `free`.
	fn alloc_from(&mut self, free: &mut Vec<NodeIx>, node: Node) -> NodeIx {
		if let Some(ix) = free.pop() {
			self.nodes[ix.at()] = node;
			ix
		} else {
			self.alloc(node)
		}
	}

	/// Stores `name` for `ix`.
	fn set_name(&mut self, ix: NodeIx, name: &[u8]) {
		let node = &mut self.nodes[ix.at()];
		node.name_off = self.names.len() as u32;
		node.name_len = name.len().min(usize::from(u16::MAX)) as u16;
		self
			.names
			.extend_from_slice(&name[..node.name_len as usize]);
	}

	/// Frees `ix` and everything under it.
	fn free_subtree(&mut self, ix: NodeIx) {
		let mut stack = vec![ix];
		while let Some(at) = stack.pop() {
			stack.extend_from_slice(self.kids(at));
			let node = &mut self.nodes[at.at()];
			self.name_garbage += node.name_len as usize;
			self.kid_garbage += node.kids_len as usize;
			node.bits = Bits::FREE;
			node.kids_len = 0;
			node.parent = NodeIx::NONE;
			self.errors.remove(&at);
			self.ranks.remove(&at);
			self.free.push(at);
		}
	}

	/// Rewrites `kids` without garbage.
	fn compact_kids(&mut self) {
		let mut kids = Vec::with_capacity(self.kids.len() - self.kid_garbage);
		for i in 0..self.nodes.len() {
			let node = self.nodes[i];
			if node.bits & Bits::FREE != 0 {
				continue;
			}
			let start = kids.len();
			kids.extend_from_slice(
				&self.kids[node.kids_start as usize..(node.kids_start + node.kids_len) as usize],
			);
			self.nodes[i].kids_start = start as u32;
		}
		self.kids = kids;
		self.kid_garbage = 0;
	}

	/// Rewrites `names` without garbage.
	fn compact_names(&mut self) {
		let mut names = Vec::with_capacity(self.names.len() - self.name_garbage);
		for node in &mut self.nodes {
			if node.bits & Bits::FREE != 0 {
				continue;
			}
			let start = names.len();
			names.extend_from_slice(
				&self.names[node.name_off as usize..node.name_off as usize + node.name_len as usize],
			);
			node.name_off = start as u32;
		}
		self.names = names;
		self.name_garbage = 0;
	}
}

/// Which entries show, and in what order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
	/// Dotfiles show.
	pub hidden:     bool,
	/// Git-ignored entries show (dimmed).
	pub ignored:    bool,
	/// Chains of single-folder folders show as one row.
	pub compact:    bool,
	/// What each folder's entries sort by (folders first).
	pub by:         sort::By,
	/// Newest, last or Z first ([`sort::ordered`]).
	pub descending: bool,
}

impl Default for View {
	fn default() -> Self {
		Self {
			hidden:     true,
			ignored:    true,
			compact:    true,
			by:         sort::By::Name,
			descending: false,
		}
	}
}

impl View {
	/// Whether `ix` shows under these settings.
	pub fn shows(self, tree: &Tree, ix: NodeIx) -> bool {
		let flags = tree.flags(ix);
		(self.hidden || !flags.has(Flags::HIDDEN))
			&& (self.ignored || !flags.has(Flags::IGNORED))
			&& !tree.excluded(ix)
	}

	/// Whether rows follow the tree's own order (names, ascending).
	fn tree_order(self) -> bool {
		self.by == sort::By::Name && !self.descending
	}

	/// How `a` and `b` (children of one folder) order in the rows.
	pub fn cmp(self, tree: &Tree, a: NodeIx, b: NodeIx) -> std::cmp::Ordering {
		if self.tree_order() {
			let (a_dir, b_dir) = (tree.kind(a).is_dir(), tree.kind(b).is_dir());
			return sort::order(a_dir, tree.name(a), b_dir, tree.name(b));
		}
		sort::ordered(self.by, self.descending, &keys(tree, a), &keys(tree, b))
	}

	/// `dir`'s children (shown or not) in row order.
	pub fn kids(self, tree: &Tree, dir: NodeIx) -> Cow<'_, [NodeIx]> {
		let kids = tree.kids(dir);
		if self.tree_order() {
			return Cow::Borrowed(kids);
		}
		let mut kids = kids.to_vec();
		kids.sort_by(|&a, &b| self.cmp(tree, a, b));
		Cow::Owned(kids)
	}

	/// Whether an entry made now (`dir`, `name`: the newest, in no manual
	/// place) would show before `other`.
	pub fn new_before(self, tree: &Tree, dir: bool, name: &[u8], other: NodeIx) -> bool {
		let new = sort::Keys { dir, name, mtime: i64::MAX, btime: i64::MAX, rank: None };
		sort::ordered(self.by, self.descending, &new, &keys(tree, other)).is_lt()
	}
}

/// `ix`'s sort keys.
fn keys(tree: &Tree, ix: NodeIx) -> sort::Keys<'_> {
	sort::Keys {
		dir:   tree.kind(ix).is_dir(),
		name:  tree.name(ix),
		mtime: tree.mtime(ix),
		btime: tree.btime(ix),
		rank:  tree.rank(ix),
	}
}

/// One visible row: a node, or a compact chain `node / … / tail`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
	/// The row's (first) node.
	pub node:  NodeIx,
	/// The chain's last folder (`node` itself unless compacted); opening
	/// the row opens it and its children follow.
	pub tail:  NodeIx,
	/// Indent level.
	pub depth: u16,
	/// Folders the chain spans below `node` (0 unless compacted).
	pub span:  u16,
}

impl Row {
	/// Folder `k` of the row's chain, counted from `node`: `tail` from
	/// `span` on.
	pub fn segment(self, tree: &Tree, k: u16) -> NodeIx {
		(k..self.span).fold(self.tail, |at, _| tree.parent(at))
	}

	/// Whether the row's chain holds `ix` (checked without touching
	/// `tail`, which may have been freed).
	pub fn holds(self, tree: &Tree, ix: NodeIx) -> bool {
		if self.node == ix {
			return true;
		}
		self.span > 0
			&& tree.is_live(ix)
			&& tree.depth(ix) > tree.depth(self.node)
			&& tree.depth(ix) - tree.depth(self.node) <= self.span
			&& tree.contains(self.node, ix)
	}
}

/// A change of the visible rows, for keeping indices into them valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Splice {
	/// First row affected.
	pub at:       usize,
	/// Rows removed there.
	pub removed:  usize,
	/// Rows inserted there.
	pub inserted: usize,
}

/// The visible rows of a [`Tree`] in order.
#[derive(Clone, Debug, Default)]
pub struct Flat {
	/// The rows.
	rows:       Vec<Row>,
	/// Splices since the last [`take_splices`](Self::take_splices).
	splices:    Vec<Splice>,
	/// Bumps on every change.
	generation: u64,
	/// Scratch rows.
	scratch:    Vec<Row>,
}

impl Flat {
	/// The rows.
	pub fn rows(&self) -> &[Row] {
		&self.rows
	}

	/// How many rows show.
	pub const fn len(&self) -> usize {
		self.rows.len()
	}

	/// Whether no rows show.
	pub const fn is_empty(&self) -> bool {
		self.rows.is_empty()
	}

	/// Row `i`.
	pub fn get(&self, i: usize) -> Option<Row> {
		self.rows.get(i).copied()
	}

	/// Bumps on every change.
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// The splices since the last call (a rebuild reports one splice over
	/// everything).
	pub fn take_splices(&mut self) -> Vec<Splice> {
		std::mem::take(&mut self.splices)
	}

	/// Rebuilds every row (after a view setting or root change).
	pub fn rebuild(&mut self, tree: &Tree, view: View) {
		let old = self.rows.len();
		self.rows.clear();
		push_kids(tree, view, tree.root(), 0, &mut self.rows);
		self.changed(0, old, self.rows.len());
	}

	/// The row showing `ix` (its row, or the compact row whose chain holds
	/// it).
	pub fn find(&self, tree: &Tree, ix: NodeIx) -> Option<usize> {
		self.rows.iter().position(|r| r.holds(tree, ix))
	}

	/// The end (exclusive) of row `i`'s subtree.
	pub fn subtree_end(&self, i: usize) -> usize {
		let depth = self.rows[i].depth;
		self.rows[i + 1..]
			.iter()
			.position(|r| r.depth <= depth)
			.map_or(self.rows.len(), |n| i + 1 + n)
	}

	/// Shows row `i`'s children (its tail must be open and listed; open it
	/// with [`Tree::set_open`] first). Returns the rows inserted.
	pub fn expand(&mut self, tree: &Tree, view: View, i: usize) -> usize {
		let row = self.rows[i];
		let end = self.subtree_end(i);
		if end > i + 1 {
			return 0;
		}
		let mut rows = std::mem::take(&mut self.scratch);
		rows.clear();
		if tree.is_open(row.tail) && tree.load(row.tail) == Load::Loaded {
			push_kids(tree, view, row.tail, row.depth + 1, &mut rows);
		}
		let n = rows.len();
		self.rows.splice((i + 1)..=i, rows.iter().copied());
		self.scratch = rows;
		self.changed(i + 1, 0, n);
		n
	}

	/// Hides row `i`'s children. Returns the rows removed.
	pub fn collapse(&mut self, i: usize) -> usize {
		let end = self.subtree_end(i);
		let n = end - i - 1;
		if n > 0 {
			self.rows.drain(i + 1..end);
			self.changed(i + 1, n, 0);
		}
		n
	}

	/// Brings the rows up to date after `dir`'s listing changed (merged or
	/// unloaded): only the rows of `dir`'s own row group are rewritten, and
	/// child folders that survived keep their rows as they were.
	pub fn refresh(&mut self, tree: &Tree, view: View, dir: NodeIx) {
		if dir == tree.root() {
			let len = self.rows.len();
			self.merge_groups(tree, view, dir, 0, 0..len);
			return;
		}
		// The row showing `dir`; when it has none, a compact row may still
		// end at its folder (a chain grows as its last folder is listed).
		let mut at = dir;
		let i = loop {
			if let Some(i) = self.find(tree, at) {
				break i;
			}
			let parent = tree.parent(at);
			let only_child = parent != NodeIx::NONE
				&& parent != tree.root()
				&& tree.kind(at) == Kind::Dir
				&& tree
					.kids(parent)
					.iter()
					.filter(|&&k| view.shows(tree, k))
					.eq([&at]);
			if !only_child {
				return;
			}
			at = parent;
		};
		let row = self.rows[i];
		let tail = chain_end(tree, view, row.node);
		let end = self.subtree_end(i);
		if tail != row.tail {
			let mut rows = std::mem::take(&mut self.scratch);
			rows.clear();
			push_row(tree, view, row.node, row.depth, &mut rows);
			let n = rows.len();
			self.rows.splice(i..end, rows.iter().copied());
			self.scratch = rows;
			self.changed(i, end - i, n);
		} else if at != dir || dir != row.tail {
			// Not shown itself, or inside an unchanged chain.
		} else if tree.is_open(dir) && tree.load(dir) == Load::Loaded {
			self.merge_groups(tree, view, dir, row.depth + 1, i + 1..end);
		} else if end > i + 1 {
			self.collapse(i);
		}
	}

	/// Rewrites rows `range` (the child groups of `dir` at `depth`) for
	/// `dir`'s current children, copying the rows of surviving children.
	/// Splices name only the groups that went, came or changed, so rows
	/// that survive (and a selection on them) keep their identity.
	fn merge_groups(
		&mut self,
		tree: &Tree,
		view: View,
		dir: NodeIx,
		depth: u16,
		range: std::ops::Range<usize>,
	) {
		let mut rows = std::mem::take(&mut self.scratch);
		rows.clear();
		let mut splices = Vec::new();
		// A splice at the current position: the new rows so far, then the
		// old rows from `at` on.
		let mut splice = |made: usize, removed: usize, inserted: usize| {
			if removed + inserted > 0 {
				splices.push(Splice { at: range.start + made, removed, inserted });
			}
		};
		let mut at = range.start;
		for &kid in view.kids(tree, dir).iter() {
			if !view.shows(tree, kid) {
				continue;
			}
			// Drop old groups of children that went away or no longer show
			// (they sort before `kid`, or left the tree).
			while at < range.end
				&& self.rows[at].node != kid
				&& precedes_or_gone(tree, view, self.rows[at].node, kid)
			{
				let end = self.group_end(at, range.end);
				splice(rows.len(), end - at, 0);
				at = end;
			}
			let made = rows.len();
			if at < range.end && self.rows[at].node == kid {
				let end = self.group_end(at, range.end);
				if self.rows[at].tail == chain_end(tree, view, kid) {
					rows.extend_from_slice(&self.rows[at..end]);
				} else {
					push_row(tree, view, kid, depth, &mut rows);
					splice(made, end - at, rows.len() - made);
				}
				at = end;
			} else {
				push_row(tree, view, kid, depth, &mut rows);
				splice(made, 0, rows.len() - made);
			}
		}
		splice(rows.len(), range.end - at, 0);
		if rows[..] != self.rows[range.clone()] {
			self.rows.splice(range, rows.iter().copied());
			self.generation = next_generation();
			self.splices.append(&mut splices);
		}
		rows.clear();
		self.scratch = rows;
	}

	/// The end of the group (a row and its subtree) starting at `at`,
	/// bounded by `limit`.
	fn group_end(&self, at: usize, limit: usize) -> usize {
		self.subtree_end(at).min(limit)
	}

	/// Records a splice.
	fn changed(&mut self, at: usize, removed: usize, inserted: usize) {
		self.generation = next_generation();
		self.splices.push(Splice { at, removed, inserted });
	}
}

/// Whether the old row node `old` sorts before `kid` or is no longer in
/// the tree (so its group is dropped).
fn precedes_or_gone(tree: &Tree, view: View, old: NodeIx, kid: NodeIx) -> bool {
	!tree.is_live(old)
		|| tree.parent(old) != tree.parent(kid)
		|| view.cmp(tree, old, kid) == std::cmp::Ordering::Less
}

/// The last folder of the compact chain starting at `ix`.
pub fn chain_end(tree: &Tree, view: View, ix: NodeIx) -> NodeIx {
	let mut at = ix;
	if !view.compact || tree.kind(ix) != Kind::Dir {
		return at;
	}
	loop {
		if tree.load(at) != Load::Loaded {
			return at;
		}
		let mut shown = tree
			.kids(at)
			.iter()
			.copied()
			.filter(|&k| view.shows(tree, k));
		match (shown.next(), shown.next()) {
			(Some(only), None) if tree.kind(only) == Kind::Dir => at = only,
			_ => return at,
		}
	}
}

/// Pushes `ix`'s row and, when open, its visible subtree.
fn push_row(tree: &Tree, view: View, ix: NodeIx, depth: u16, out: &mut Vec<Row>) {
	let tail = chain_end(tree, view, ix);
	out.push(Row { node: ix, tail, depth, span: tree.depth(tail) - tree.depth(ix) });
	if tree.kind(tail).is_dir() && tree.is_open(tail) && tree.load(tail) == Load::Loaded {
		push_kids(tree, view, tail, depth + 1, out);
	}
}

/// Pushes the visible subtree under folder `dir` at `depth`.
fn push_kids(tree: &Tree, view: View, dir: NodeIx, depth: u16, out: &mut Vec<Row>) {
	for &kid in view.kids(tree, dir).iter() {
		if view.shows(tree, kid) {
			push_row(tree, view, kid, depth, out);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A deterministic pseudo-random sequence.
	struct Rng(u64);

	impl Rng {
		fn next(&mut self, n: usize) -> usize {
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 7;
			self.0 ^= self.0 << 17;
			(self.0 % n as u64) as usize
		}
	}

	fn listing(names: &[(&str, bool)]) -> Listing {
		let mut l = Listing::default();
		for (n, d) in names {
			let flags = if n.starts_with('.') { Flags::HIDDEN } else { 0 };
			l.push(n.as_bytes(), if *d { Kind::Dir } else { Kind::File }, Flags(flags));
		}
		l.sort();
		l
	}

	/// The rows a from-scratch flatten gives.
	fn naive(tree: &Tree, view: View) -> Vec<Row> {
		let mut out = Vec::new();
		push_kids(tree, view, tree.root(), 0, &mut out);
		out
	}

	/// Where old row `i` went through `splices` (`None`: removed).
	fn follow(mut i: usize, splices: &[Splice]) -> Option<usize> {
		for s in splices {
			if i >= s.at + s.removed {
				i = i - s.removed + s.inserted;
			} else if i >= s.at {
				return None;
			}
		}
		Some(i)
	}

	fn names(tree: &Tree, flat: &Flat) -> Vec<String> {
		flat
			.rows()
			.iter()
			.map(|r| {
				let mut s = format!("{}{}", "  ".repeat(r.depth as usize), tree.name_str(r.node));
				let mut at = r.tail;
				let mut chain = Vec::new();
				while at != r.node {
					chain.push(tree.name_str(at).into_owned());
					at = tree.parent(at);
				}
				for c in chain.iter().rev() {
					s.push('/');
					s.push_str(c);
				}
				s
			})
			.collect()
	}

	#[test]
	fn merges_keep_surviving_nodes_and_free_the_rest() {
		let mut tree = Tree::new();
		tree.merge(tree.root(), &listing(&[("src", true), ("b.rs", false), ("a.rs", false)]));
		let src = tree.resolve(b"src").unwrap();
		let a = tree.resolve(b"a.rs").unwrap();
		tree.merge(src, &listing(&[("main.rs", false)]));
		let merged =
			tree.merge(tree.root(), &listing(&[("src", true), ("a.rs", false), ("c.rs", false)]));
		assert_eq!(merged, Merged { added: 1, removed: 1 });
		assert_eq!(tree.resolve(b"src"), Some(src));
		assert_eq!(tree.resolve(b"a.rs"), Some(a));
		assert!(tree.resolve(b"src/main.rs").is_some());
		assert!(tree.resolve(b"b.rs").is_none());
		assert_eq!(tree.rel(tree.resolve(b"src/main.rs").unwrap()), b"src/main.rs");
		// A file replaced by a folder of the same name is a new node.
		tree.merge(tree.root(), &listing(&[("src", false)]));
		assert_ne!(tree.resolve(b"src"), Some(src));
		assert!(!tree.is_live(a));
	}

	#[test]
	fn exclusions_follow_refreshes_and_reused_nodes() {
		let paths = [
			(&b"src/generated/deep/hidden.rs"[..], false),
			(&b"src/retired.tmp"[..], false),
			(&b"elsewhere/generated/visible.rs"[..], false),
		];
		let (mut tree, _) = Tree::from_paths(paths, &StatusMap::default());
		let view = View { compact: false, ..View::default() };
		let shows = |tree: &Tree, path: &[u8]| view.shows(tree, tree.resolve(path).unwrap());
		let src = tree.resolve(b"src").unwrap();
		let generated = tree.resolve(b"src/generated").unwrap();
		let retired = tree.resolve(b"src/retired.tmp").unwrap();
		let filter = GlobFilter::tree_exclusions(
			&["src/generated/", "src/*.tmp", "scratch/"].map(str::to_owned),
		);
		tree.set_exclusions(Some(Arc::new(filter)));
		assert!(!shows(&tree, b"src/generated/deep/hidden.rs"));
		assert!(!shows(&tree, b"src/retired.tmp"));
		assert!(shows(&tree, b"elsewhere/generated/visible.rs"));
		assert!(tree.excludes_path(b"src/generated/deep/unlisted.rs"));
		assert!(!tree.excludes_path(b"elsewhere/generated/unlisted.rs"));

		let mut flat = Flat::default();
		flat.rebuild(&tree, view);
		tree.merge(src, &listing(&[("generated", true), ("scratch", true)]));
		flat.refresh(&tree, view, src);
		tree.merge(
			src,
			&listing(&[
				("generated", true),
				("scratch", true),
				("fresh.rs", false),
				("new.tmp", false),
			]),
		);
		flat.refresh(&tree, view, src);
		assert_eq!(tree.resolve(b"src/fresh.rs"), Some(retired));
		assert!(!shows(&tree, b"src/new.tmp"));
		assert!(!shows(&tree, b"src/scratch"));
		assert_eq!(names(&tree, &flat), [
			"elsewhere",
			"  generated",
			"    visible.rs",
			"src",
			"  fresh.rs",
		]);

		tree.merge(generated, &listing(&[("deep", true), ("new.rs", false)]));
		assert!(!shows(&tree, b"src/generated/new.rs"));
		let filter = GlobFilter::tree_exclusions(&["fresh.rs".to_owned()]);
		tree.set_exclusions(Some(Arc::new(filter)));
		assert!(shows(&tree, b"src/generated/deep/hidden.rs"));
		assert!(shows(&tree, b"src/generated/new.rs"));
		assert!(shows(&tree, b"src/new.tmp"));
		assert!(shows(&tree, b"src/scratch"));
		assert!(!shows(&tree, b"src/fresh.rs"));
		let filter = GlobFilter::tree_exclusions(&["/fresh.rs".to_owned(), "/elsewhere".to_owned()]);
		tree.set_exclusions(Some(Arc::new(filter)));
		assert!(shows(&tree, b"src/fresh.rs"), "a leading slash names the root's own entry");
		assert!(!shows(&tree, b"elsewhere/generated/visible.rs"));
		tree.set_exclusions(None);
		assert!(shows(&tree, b"src/fresh.rs"));
	}

	#[test]
	fn rows_follow_the_sort_key_and_a_manual_order() {
		let entry = |l: &mut Listing, name: &str, dir: bool, mtime: i64| {
			let kind = if dir { Kind::Dir } else { Kind::File };
			l.push_meta(name.as_bytes(), kind, Flags(Flags::META), 0, mtime, mtime, 0);
		};
		let list = |files: &[(&str, i64)]| {
			let mut l = Listing::default();
			entry(&mut l, "lib", true, 1);
			entry(&mut l, "bin", true, 2);
			for &(name, mtime) in files {
				entry(&mut l, name, false, mtime);
			}
			l.sort();
			l
		};
		let mut tree = Tree::new();
		tree.merge(tree.root(), &list(&[("a.md", 30), ("b.md", 10), ("c.md", 20)]));
		let newest = View { by: sort::By::Modified, descending: true, ..View::default() };
		let mut flat = Flat::default();
		flat.rebuild(&tree, newest);
		assert_eq!(names(&tree, &flat), ["bin", "lib", "a.md", "c.md", "b.md"]);
		// b.md is written to: its row moves up in place, folders stay first.
		tree.merge(tree.root(), &list(&[("a.md", 30), ("b.md", 40), ("c.md", 20)]));
		flat.refresh(&tree, newest, tree.root());
		assert_eq!(names(&tree, &flat), ["bin", "lib", "b.md", "a.md", "c.md"]);
		assert_eq!(flat.rows(), naive(&tree, newest));
		// A manual order: placed entries first, the rest by name after them;
		// a new listing keeps the places.
		let manual = View { by: sort::By::Manual, ..View::default() };
		tree.set_ranks(tree.root(), ["c.md", "lib", "gone.md", "a.md"].map(str::as_bytes));
		flat.rebuild(&tree, manual);
		assert_eq!(names(&tree, &flat), ["lib", "bin", "c.md", "a.md", "b.md"]);
		tree.merge(tree.root(), &list(&[("a.md", 30), ("b.md", 40), ("c.md", 20), ("0.md", 5)]));
		flat.refresh(&tree, manual, tree.root());
		assert_eq!(names(&tree, &flat), ["lib", "bin", "c.md", "a.md", "0.md", "b.md"]);
		assert_eq!(flat.rows(), naive(&tree, manual));
	}

	#[test]
	fn compact_chains_and_refresh_breaking_them() {
		let mut tree = Tree::new();
		let view = View::default();
		tree.merge(tree.root(), &listing(&[("crates", true), ("README", false)]));
		let crates = tree.resolve(b"crates").unwrap();
		tree.merge(crates, &listing(&[("tern", true)]));
		let tern = tree.resolve(b"crates/tern").unwrap();
		tree.merge(tern, &listing(&[("src", true), ("Cargo.toml", false)]));
		let mut flat = Flat::default();
		flat.rebuild(&tree, view);
		assert_eq!(names(&tree, &flat), ["crates/tern", "README"]);
		for ix in [crates, tern] {
			tree.set_open(ix, true);
		}
		flat.expand(&tree, view, 0);
		assert_eq!(names(&tree, &flat), ["crates/tern", "  src", "  Cargo.toml", "README"]);
		// A sibling appears in `crates`: the chain breaks, open state stays.
		tree.merge(crates, &listing(&[("tern", true), ("kit", true)]));
		flat.refresh(&tree, view, crates);
		assert_eq!(names(&tree, &flat), [
			"crates",
			"  kit",
			"  tern",
			"    src",
			"    Cargo.toml",
			"README"
		]);
		assert_eq!(flat.rows(), naive(&tree, view));
	}

	#[test]
	fn a_sibling_change_keeps_rows_inside_open_folders() {
		let mut tree = Tree::new();
		let view = View { compact: false, ..View::default() };
		tree.merge(tree.root(), &listing(&[("docs", true), ("notes.txt", false), ("z.txt", false)]));
		let docs = tree.resolve(b"docs").unwrap();
		tree.set_open(docs, true);
		tree.merge(docs, &listing(&[("guide.md", false), ("notes.txt", false)]));
		let mut flat = Flat::default();
		flat.rebuild(&tree, view);
		let _ = flat.take_splices();
		assert_eq!(names(&tree, &flat), ["docs", "  guide.md", "  notes.txt", "notes.txt", "z.txt"]);
		// notes.txt leaves the root: only its row goes.
		tree.merge(tree.root(), &listing(&[("docs", true), ("z.txt", false)]));
		flat.refresh(&tree, view, tree.root());
		let splices = flat.take_splices();
		assert_eq!(names(&tree, &flat), ["docs", "  guide.md", "  notes.txt", "z.txt"]);
		assert_eq!([0, 1, 2, 3, 4].map(|i| follow(i, &splices)), [
			Some(0),
			Some(1),
			Some(2),
			None,
			Some(3)
		]);
	}

	#[test]
	fn random_expand_collapse_and_refresh_match_a_naive_flatten() {
		let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
		for round in 0..40 {
			let mut tree = Tree::new();
			let view = View {
				hidden:     round % 3 != 0,
				ignored:    true,
				compact:    round % 2 == 0,
				by:         sort::By::Name,
				descending: false,
			};
			let mut flat = Flat::default();
			flat.rebuild(&tree, view);
			for _ in 0..200 {
				let before = flat.rows().to_vec();
				let _ = flat.take_splices();
				let dirs: Vec<NodeIx> = (0..tree.nodes.len() as u32)
					.map(NodeIx)
					.filter(|&ix| tree.is_live(ix) && tree.kind(ix).is_dir())
					.collect();
				let dir = dirs[rng.next(dirs.len())];
				match rng.next(3) {
					0 => {
						let n = rng.next(6);
						let names: Vec<(String, bool)> = (0..n)
							.map(|_| {
								let name = format!(
									"{}{}",
									[".", "", "", ""][rng.next(4)],
									["a", "b", "c", "d", "e"][rng.next(5)]
								);
								(name, rng.next(2) == 0)
							})
							.collect();
						let mut uniq: Vec<(&str, bool)> = Vec::new();
						for (name, d) in &names {
							if !uniq.iter().any(|(n, _)| n == name) {
								uniq.push((name, *d));
							}
						}
						tree.merge(dir, &listing(&uniq));
						flat.refresh(&tree, view, dir);
					},
					1 => {
						if let Some(i) = flat.find(&tree, dir) {
							let row = flat.rows()[i];
							let mut at = row.tail;
							if tree.is_open(row.tail) {
								loop {
									tree.set_open(at, false);
									if at == row.node {
										break;
									}
									at = tree.parent(at);
								}
								flat.collapse(i);
							} else {
								loop {
									tree.set_open(at, true);
									if at == row.node {
										break;
									}
									at = tree.parent(at);
								}
								flat.expand(&tree, view, i);
							}
						}
					},
					_ => {
						if dir != tree.root() && rng.next(4) == 0 {
							tree.unload(dir);
							flat.refresh(&tree, view, dir);
						}
					},
				}
				assert_eq!(flat.rows(), naive(&tree, view), "round {round}");
				// Every row the splices keep is still the same row.
				let splices = flat.take_splices();
				for (i, row) in before.iter().enumerate() {
					if let Some(j) = follow(i, &splices) {
						assert_eq!(flat.rows().get(j), Some(row), "round {round}: row {i} → {j}");
					}
				}
			}
		}
	}

	#[test]
	fn status_reaches_new_and_listed_nodes() {
		let mut tree = Tree::new();
		tree.set_statuses(StatusMap::build([(&b"src/a.rs"[..], Status::Modified, false)]));
		tree.merge(tree.root(), &listing(&[("src", true), ("new", true)]));
		let src = tree.resolve(b"src").unwrap();
		assert_eq!(tree.aggregate(src), Status::Modified);
		tree.merge(src, &listing(&[("a.rs", false), ("b.rs", false)]));
		assert_eq!(tree.status(tree.resolve(b"src/a.rs").unwrap()), Status::Modified);
		let old = tree.statuses().clone();
		let new = StatusMap::build([
			(&b"src/b.rs"[..], Status::Staged, false),
			(&b"new"[..], Status::Untracked, true),
		]);
		tree.apply_status(&old.diff(&new));
		assert_eq!(tree.status(tree.resolve(b"src/a.rs").unwrap()), Status::Clean);
		assert_eq!(tree.status(tree.resolve(b"src/b.rs").unwrap()), Status::Staged);
		assert_eq!(tree.aggregate(src), Status::Staged);
		let fresh = tree.resolve(b"new").unwrap();
		tree.merge(fresh, &listing(&[("x", false)]));
		assert_eq!(tree.status(tree.resolve(b"new/x").unwrap()), Status::Untracked);
	}

	#[test]
	fn filter_trees_hold_matches_and_their_folders_in_order() {
		let paths = [
			(&b"src/view/b.rs"[..], false),
			(&b"src/a.rs"[..], false),
			(&b"Cargo.toml"[..], false),
			(&b"src/view"[..], true),
		];
		let (tree, nodes) = Tree::from_paths(paths, &StatusMap::default());
		let mut flat = Flat::default();
		flat.rebuild(&tree, View { compact: false, ..View::default() });
		assert_eq!(names(&tree, &flat), ["src", "  view", "    b.rs", "  a.rs", "Cargo.toml"]);
		// Each path's node, in order: a folder given after a file inside it
		// is the node that file's path made.
		let resolved: Vec<_> = paths.iter().map(|(p, _)| tree.resolve(p)).collect();
		assert_eq!(nodes.into_iter().map(Some).collect::<Vec<_>>(), resolved);
	}
}

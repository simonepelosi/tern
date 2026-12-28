//! A tab's split tree: panes laid out by nested binary splits.
//!
//! A [`Node`] is a pane (leaf) or a [`Split`] of its area between two
//! children along an [`Axis`] at a ratio. Geometry is in fractions of the
//! tab's area ([`Rect`]), so the view positions panes in percentages and
//! only converts to pixels while a divider is dragged. Pane ids and split
//! ids come from one counter in the session, so they never collide.

mod pip;
pub mod sheet;
pub mod tmux;

pub use pip::{
	Corner, FOCUS_GROWTH, Home, MIN_SIZE, Pip, Removed, Side, dock, on_leaf_removed, owned, rebind,
	stack,
};
pub use sheet::{Sheet, Tile};
use stencil_math::Size;
use stencil_window::grammar::Grammar;

/// Most splits from a tab's root down to a pane. A deeper tree, which only
/// a run of splits each inside the last makes (a script or plugin opening
/// block after block beside the newest), is rebuilt balanced over the same
/// panes: its JSON would nest past the 128 levels a layout is read back
/// with (two per split), so the next window would restore nothing and the
/// panes would run on in no tab; and its deepest panes are long invisible.
const MAX_DEPTH: usize = 32;

/// Which way a split divides its area, named for where the new pane goes
/// (`split right|down`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Grammar)]
pub enum Axis {
	/// Side by side (split right): the divider is vertical.
	#[op("right")]
	Row,
	/// Stacked (split down): the divider is horizontal.
	#[op("down")]
	Column,
}

/// A direction to move focus or a divider in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, Grammar)]
pub enum Dir {
	/// Towards the left edge.
	#[op("left")]
	Left,
	/// Towards the right edge.
	#[op("right")]
	Right,
	/// Towards the top edge.
	#[op("up")]
	Up,
	/// Towards the bottom edge.
	#[op("down")]
	Down,
}

impl Dir {
	/// The axis a move in this direction crosses.
	pub const fn axis(self) -> Axis {
		match self {
			Self::Left | Self::Right => Axis::Row,
			Self::Up | Self::Down => Axis::Column,
		}
	}

	/// Whether it points towards the end of its axis (right, down).
	pub const fn forward(self) -> bool {
		matches!(self, Self::Right | Self::Down)
	}

	/// The direction pointing the other way.
	pub const fn opposite(self) -> Self {
		match self {
			Self::Left => Self::Right,
			Self::Right => Self::Left,
			Self::Up => Self::Down,
			Self::Down => Self::Up,
		}
	}
}

/// Where a moved pane lands, relative to the pane it is dropped on, by its
/// words: a side, `center` or a corner (`drag-pane 1 2 br`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Grammar)]
pub enum Place {
	/// Beside it on this side: the two share its area half and half.
	#[op("{side}")]
	Edge(Dir),
	/// In its place; it takes the moved pane's.
	#[op("center")]
	Swap,
	/// Floating over it as a picture in picture in this corner (the
	/// session's move; the tree itself never takes it).
	#[op("{corner}")]
	Float(Corner),
}

/// A rectangle in fractions (0–1) of the tab's area.
pub use stencil_math::Rect;

/// The whole tab area, in fractions.
pub const FULL: Rect = Rect::new(0.0, 0.0, 1.0, 1.0);

/// Minimum-cost assignment of `from` panes to `to` slots: returns the index
/// in `to` each pane in `from` takes, minimizing squared center distance
/// with reading-order displacement as tiebreaker.
fn assign(from: &[(u64, Rect)], to: &[(u64, Rect)]) -> Vec<usize> {
	let n = from.len();
	let cost = |i: usize, j: usize| -> i64 {
		let (a, b) = (from[i].1, to[j].1);
		let dx = (a.x + a.w * 0.5) - (b.x + b.w * 0.5);
		let dy = (a.y + a.h * 0.5) - (b.y + b.h * 0.5);
		#[expect(clippy::cast_possible_truncation, reason = "unit square distance")]
		let dist = ((dx * dx + dy * dy) * 10_000.0).round() as i64;
		dist * 1024 + i64::try_from(i.abs_diff(j)).unwrap_or(i64::MAX)
	};
	// 1-indexed Kuhn-Munkres (Hungarian) algorithm: O(n^3).
	let mut u = vec![0_i64; n + 1];
	let mut v = vec![0_i64; n + 1];
	let mut p = vec![0_usize; n + 1];
	let mut way = vec![0_usize; n + 1];
	for i in 1..=n {
		p[0] = i;
		let mut j0 = 0_usize;
		let mut minv = vec![i64::MAX; n + 1];
		let mut used = vec![false; n + 1];
		loop {
			used[j0] = true;
			let i0 = p[j0];
			let mut delta = i64::MAX;
			let mut j1 = 0_usize;
			for j in 1..=n {
				if used[j] {
					continue;
				}
				let cur = cost(i0 - 1, j - 1) - u[i0] - v[j];
				if cur < minv[j] {
					minv[j] = cur;
					way[j] = j0;
				}
				if minv[j] < delta {
					delta = minv[j];
					j1 = j;
				}
			}
			for j in 0..=n {
				if used[j] {
					u[p[j]] += delta;
					v[j] -= delta;
				} else {
					minv[j] -= delta;
				}
			}
			j0 = j1;
			if p[j0] == 0 {
				break;
			}
		}
		loop {
			let j1 = way[j0];
			p[j0] = p[j1];
			j0 = j1;
			if j0 == 0 {
				break;
			}
		}
	}
	let mut out = vec![0_usize; n];
	for (j, &pane) in p.iter().enumerate().skip(1) {
		out[pane - 1] = j - 1;
	}
	out
}

/// Splits `rect` along `axis` at `ratio`: the first and second part.
fn cut(rect: Rect, axis: Axis, ratio: f32) -> (Rect, Rect) {
	match axis {
		Axis::Row => {
			let w = rect.w * ratio;
			(Rect { w, ..rect }, Rect { x: rect.x + w, w: rect.w - w, ..rect })
		},
		Axis::Column => {
			let h = rect.h * ratio;
			(Rect { h, ..rect }, Rect { y: rect.y + h, h: rect.h - h, ..rect })
		},
	}
}

/// The size along `axis` (width for `Row`, height for `Column`).
const fn extent(rect: Rect, axis: Axis) -> f32 {
	match axis {
		Axis::Row => rect.w,
		Axis::Column => rect.h,
	}
}

/// Smallest share a split gives either side; a [`Floor`] can raise it
/// (and, deep in nested splits, lower it).
pub const MIN_RATIO: f32 = 0.1;

/// A preset size for a pane: its share of the split holding it
/// (`size_pane:…`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
	/// A third.
	Third,
	/// Half.
	Half,
	/// Two thirds.
	TwoThirds,
}

impl Share {
	/// The share as a fraction.
	pub const fn fraction(self) -> f32 {
		match self {
			Self::Third => 1.0 / 3.0,
			Self::Half => 0.5,
			Self::TwoThirds => 2.0 / 3.0,
		}
	}
}

/// The smallest pane, in fractions of the tab's width and height: the
/// absolute minimum every split keeps for the panes on both its sides,
/// however deeply they nest.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Floor {
	/// Width.
	pub w: f32,
	/// Height.
	pub h: f32,
}

impl Floor {
	/// No absolute minimum: only [`MIN_RATIO`] holds (a tab not yet
	/// measured).
	pub const NONE: Self = Self { w: 0.0, h: 0.0 };

	/// The floor for panes at least `min` (width, height) px in a tab
	/// `tab` px; [`Self::NONE`] for an empty tab.
	pub fn new(min: Size, tab: Size) -> Self {
		if tab.w <= 0.0 || tab.h <= 0.0 {
			return Self::NONE;
		}
		Self { w: min.w / tab.w, h: min.h / tab.h }
	}

	/// The minimum along `axis`.
	const fn along(self, axis: Axis) -> f32 {
		match axis {
			Axis::Row => self.w,
			Axis::Column => self.h,
		}
	}
}
/// Geometry tolerance when comparing edges.
const EPS: f32 = 1e-4;

/// Two children sharing an area.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Split {
	/// Stable id (the divider's key while dragging).
	pub id:    u64,
	/// How the area is divided.
	pub axis:  Axis,
	/// The first child's share, `MIN_RATIO..=1 - MIN_RATIO` unless a
	/// [`Floor`] moved the bounds.
	pub ratio: f32,
	/// Left or top child.
	pub a:     Box<Node>,
	/// Right or bottom child.
	pub b:     Box<Node>,
}

impl Split {
	/// The ratios this split may take over an `extent` (fractions of the
	/// tab along its axis) so that both sides keep their [`Node::least`]:
	/// within `MIN_RATIO..=1 - MIN_RATIO` where the floor allows. When the
	/// two minimums do not fit (the window shrank too far) it shares the
	/// area in proportion to them, so every pane gives way alike.
	fn bounds(&self, extent: f32, floor: Floor) -> (f32, f32) {
		let (a, b) = (self.a.least(self.axis, floor), self.b.least(self.axis, floor));
		let (lo, hi) = (a / extent, 1.0 - b / extent);
		if extent <= 0.0 || lo >= hi {
			let r = if a + b > 0.0 { a / (a + b) } else { 0.5 };
			return (r, r);
		}
		let (mlo, mhi) = (lo.max(MIN_RATIO), hi.min(1.0 - MIN_RATIO));
		if mlo <= mhi { (mlo, mhi) } else { (lo, hi) }
	}

	/// Clamps the ratio into [`Self::bounds`] over `area`, then its
	/// children into theirs; true when any ratio changed.
	fn fit(&mut self, area: Rect, floor: Floor) -> bool {
		let (lo, hi) = self.bounds(extent(area, self.axis), floor);
		let ratio = self.ratio.clamp(lo, hi);
		let changed = ratio != self.ratio;
		self.ratio = ratio;
		let (a, b) = cut(area, self.axis, ratio);
		let a = self.a.fit_in(a, floor);
		let b = self.b.fit_in(b, floor);
		changed || a || b
	}
}

/// A pane or a split.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Node {
	/// A pane, by id.
	Leaf(u64),
	/// Two children.
	Split(Split),
}

/// A divider between a split's children.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Divider {
	/// The split it belongs to.
	pub split: u64,
	/// The split's axis (`Row`: a vertical line).
	pub axis:  Axis,
	/// The split's whole area (ratio drags map into it).
	pub area:  Rect,
}

impl Divider {
	/// The divider's position along its axis, in fractions of the tab.
	pub fn at(&self, ratio: f32) -> f32 {
		match self.axis {
			Axis::Row => self.area.x + self.area.w * ratio,
			Axis::Column => self.area.y + self.area.h * ratio,
		}
	}

	/// The split's length along its axis, in fractions of the tab: what a
	/// ratio step of 1 moves the divider by.
	pub const fn span(&self) -> f32 {
		extent(self.area, self.axis)
	}
}

/// Where [`Node::place`] puts a new pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
	/// The pane halved along the axis, the new pane after it.
	Split(u64, Axis),
	/// As [`Placement::Split`], the run of same-axis splits it joins then
	/// sharing its length evenly: a row of two becomes three equal panes.
	Join(u64, Axis),
	/// A column (`Row`) down the whole tab's right edge or a row (`Column`)
	/// across its bottom, sharing the run it joins evenly.
	Edge(Axis),
}

/// The most columns and rows automatic placement fills a tab with before
/// crowding it ([`Node::placement`]).
const GRID: (usize, usize) = (3, 2);

/// The least share of a tab's width a pane stacked under another settles
/// for where the tab is too narrow for the asked pixels.
const SLIVER: f32 = 1.0 / 3.0;

/// How well one option of [`Node::placement`] fits; lower fields win, in
/// order.
#[derive(Clone, Copy, Debug)]
struct Fit {
	/// Rules broken: 0 none, 1 balance, 2 crowding.
	broken: u8,
	/// The tab is neither [rows](Node::is_rows) nor
	/// [columns](Node::columns).
	unruly: bool,
	/// Rows after it.
	rows:   usize,
	/// Columns after it.
	cols:   usize,
	/// Its columns differ in height, but for a pane beside
	/// [two stacked](Node::is_main_and_stack).
	uneven: bool,
}

impl Fit {
	/// Rates the tab laid out `after` (new pane `new`), formerly `before`,
	/// in a tab `tab` px; `None` when a pane it shrinks, or the new one,
	/// ends up smaller than `min` px, or `new` was not placed. Width is let
	/// off twice: a tab of one pane wider than tall splits side by side
	/// whatever that leaves, and a pane stacked under another takes its width
	/// down to a [`SLIVER`] of the tab.
	fn rate(before: &[(u64, Rect)], after: &Node, new: u64, tab: Size, min: Size) -> Option<Self> {
		let (panes, _) = after.layout(FULL);
		let mut fresh = None;
		let mut landscape = false;
		let mut narrowed = false;
		let alone = before.len() == 1;
		for &(id, r) in &panes {
			if id == new {
				fresh = Some(r);
				continue;
			}
			let was = before.iter().find(|&&(b, _)| b == id)?.1;
			let narrower = r.w < was.w - EPS;
			let thin = narrower && r.w * tab.w < min.w;
			let low = r.h < was.h - EPS && r.h * tab.h < min.h;
			if low || thin && !(alone && was.w * tab.w >= was.h * tab.h) {
				return None;
			}
			landscape |= thin;
			narrowed |= narrower;
		}
		let fresh = fresh?;
		let width = if narrowed {
			min.w
		} else {
			min.w.min(tab.w * SLIVER)
		};
		if fresh.h * tab.h < min.h || fresh.w * tab.w < width && !landscape {
			return None;
		}
		let (cols, rows) = (crossing(&panes, Axis::Row), crossing(&panes, Axis::Column));
		let broken = if cols > GRID.0 || rows > GRID.1 {
			2
		} else {
			u8::from(cols > rows + 1)
		};
		let in_rows = after.is_rows();
		Some(Self {
			broken,
			unruly: !in_rows && after.columns().is_none(),
			rows,
			cols,
			uneven: !in_rows && !after.is_main_and_stack(),
		})
	}

	/// Whether it fits better than `other`; ties keep `other`.
	fn beats(&self, other: &Self) -> bool {
		let key = |f: &Self| (f.broken, f.unruly, f.rows, f.cols, f.uneven);
		key(self) < key(other)
	}
}

/// The most panes one line across the tab crosses: along `Row` (a
/// horizontal line) the columns, along `Column` the rows.
fn crossing(panes: &[(u64, Rect)], axis: Axis) -> usize {
	let span = |r: &Rect| match axis {
		Axis::Row => (r.y, r.y + r.h),
		Axis::Column => (r.x, r.x + r.w),
	};
	let crossed = |at: f32| {
		panes
			.iter()
			.filter(|(_, q)| {
				let (lo, hi) = span(q);
				lo <= at && at < hi
			})
			.count()
	};
	panes
		.iter()
		.map(|(_, p)| {
			let (lo, hi) = span(p);
			crossed(lo.midpoint(hi))
		})
		.max()
		.unwrap_or(0)
}

impl Node {
	/// Pane ids in reading order (left to right, top to bottom).
	pub fn leaves(&self) -> Vec<u64> {
		let mut out = Vec::new();
		self.collect(&mut out);
		out
	}

	/// How many panes are under this node.
	pub fn count(&self) -> usize {
		match self {
			Self::Leaf(_) => 1,
			Self::Split(s) => s.a.count() + s.b.count(),
		}
	}

	/// Appends the pane ids under this node to `out`.
	fn collect(&self, out: &mut Vec<u64>) {
		match self {
			Self::Leaf(id) => out.push(*id),
			Self::Split(s) => {
				s.a.collect(out);
				s.b.collect(out);
			},
		}
	}

	/// Renames every pane and split id under this node through `f` (ids
	/// travel to a remote host's daemon in its own namespace).
	pub fn map_ids(&mut self, f: impl Fn(u64) -> u64 + Copy) {
		match self {
			Self::Leaf(id) => *id = f(*id),
			Self::Split(s) => {
				s.id = f(s.id);
				s.a.map_ids(f);
				s.b.map_ids(f);
			},
		}
	}

	/// Whether pane `id` is under this node.
	pub fn contains(&self, id: u64) -> bool {
		match self {
			Self::Leaf(leaf) => *leaf == id,
			Self::Split(s) => s.a.contains(id) || s.b.contains(id),
		}
	}

	/// Where a new pane goes in a tab of `tab` px whose focus is `focus`, on
	/// its own (blocks opening beside the focus, parked panes dealt back).
	/// Joining every pane on either axis, and a new row or column along the
	/// tab's bottom or right edge, are weighed by, in order:
	///
	/// 1. room: the new pane, and every pane it shrinks, keeps `min` px (options
	///    without it are out; a tab of one pane wider than tall may still be
	///    halved side by side whatever width that leaves: the first split of a
	///    landscape tab goes left to right; one stacked under a pane may be as
	///    narrow as it, down to a [`SLIVER`] of the tab);
	/// 2. crowding: at most [`GRID`] columns and rows;
	/// 3. balance: at most one column more than rows (`x x` gets a second row
	///    rather than a third column);
	/// 4. form: the tab stays rows of panes side by side, or columns of one or
	///    two panes;
	/// 5. fewest rows, then fewest columns;
	/// 6. evenness: columns are equally tall, but for the third pane of a tab,
	///    which stacks under the right one and leaves the left one whole;
	/// 7. `focus`, then reading order, the edges last.
	///
	/// When no option keeps room, the largest pane (`focus` on ties) is
	/// halved along its longer side.
	pub fn placement(&self, tab: Size, min: Size, focus: u64) -> Placement {
		const NEW: u64 = u64::MAX;
		let (before, _) = self.layout(FULL);
		let others = before.iter().map(|&(id, _)| id).filter(|&id| id != focus);
		let joins = std::iter::once(focus)
			.chain(others)
			.flat_map(|id| [Axis::Row, Axis::Column].map(|axis| Placement::Join(id, axis)));
		let edges = [Axis::Row, Axis::Column]
			.map(Placement::Edge)
			.into_iter()
			.filter(|_| matches!(self, Self::Split(_)));
		let mut best: Option<(Fit, Placement)> = None;
		for at in joins.chain(edges) {
			let mut after = self.clone();
			after.place(at, NEW, NEW);
			let Some(fit) = Fit::rate(&before, &after, NEW, tab, min) else {
				continue;
			};
			if best.is_none_or(|(b, _)| fit.beats(&b)) {
				best = Some((fit, at));
			}
		}
		if let Some((_, at)) = best {
			return at;
		}
		let (pane, r) = self.largest(FULL, focus);
		let axis = if r.w * tab.w < r.h * tab.h {
			Axis::Column
		} else {
			Axis::Row
		};
		Placement::Split(pane, axis)
	}

	/// Rebuilds this tree into the shape [`Self::placement`] would grow for
	/// its panes in a tab of `tab` px (least room `min`), reusing its split
	/// ids and assigning each pane to the slot nearest where it sat (visual
	/// reading order on ties).
	pub fn relayout(&mut self, tab: Size, min: Size) {
		let (mut current, _) = self.layout(FULL);
		let n = current.len();
		if n <= 1 {
			return;
		}
		let mut ids = Vec::with_capacity(n - 1);
		self.split_ids(&mut ids);
		let mut template = Self::Leaf(0);
		let mut splits = ids.into_iter();
		for slot in 1..n {
			let id = u64::try_from(slot).unwrap_or(u64::MAX);
			let at = template.placement(tab, min, id - 1);
			let split = splits.next().unwrap_or(id);
			template.place(at, id, split);
		}
		let (mut slots, _) = template.layout(FULL);
		#[expect(clippy::cast_possible_truncation, reason = "unit square coordinates")]
		let reading =
			|&(_, r): &(u64, Rect)| ((r.y * 1000.0).round() as i32, (r.x * 1000.0).round() as i32);
		current.sort_by_key(reading);
		slots.sort_by_key(reading);
		let pairs = assign(&current, &slots);
		let mut map = vec![0_u64; n];
		for (pane_idx, slot_idx) in pairs.into_iter().enumerate() {
			if let Ok(slot_id) = usize::try_from(slots[slot_idx].0)
				&& let Some(entry) = map.get_mut(slot_id)
			{
				*entry = current[pane_idx].0;
			}
		}
		template.remap(&map);
		*self = template;
	}

	/// Replaces each placeholder leaf `i` with `map[i]`.
	fn remap(&mut self, map: &[u64]) {
		match self {
			Self::Leaf(id) => {
				if let Some(&pane) = usize::try_from(*id).ok().and_then(|i| map.get(i)) {
					*id = pane;
				}
			},
			Self::Split(s) => {
				s.a.remap(map);
				s.b.remap(map);
			},
		}
	}

	/// Puts new pane `new` where `at` says, as split `split`; false when
	/// `at` splits a pane not in the tree. Past [`MAX_DEPTH`] the tree is
	/// rebuilt balanced.
	pub fn place(&mut self, at: Placement, new: u64, split: u64) -> bool {
		let axis = match at {
			Placement::Split(pane, axis) => return self.split(pane, new, split, axis),
			Placement::Join(pane, axis) => {
				if !self.split_in(pane, new, split, axis) {
					return false;
				}
				axis
			},
			Placement::Edge(axis) => {
				let rest = std::mem::replace(self, Self::Leaf(new));
				*self = Self::Split(Split {
					id: split,
					axis,
					ratio: 0.5,
					a: Box::new(rest),
					b: Box::new(Self::Leaf(new)),
				});
				axis
			},
		};
		self.even_run(split, axis);
		self.keep_shallow();
		true
	}

	/// Gives the panes of the run of `axis` splits holding split `split`
	/// equal shares; false when no run under this node holds it.
	fn even_run(&mut self, split: u64, axis: Axis) -> bool {
		if self.in_run(split, axis) {
			self.even(axis);
			return true;
		}
		match self {
			Self::Leaf(_) => false,
			Self::Split(s) => s.a.even_run(split, axis) || s.b.even_run(split, axis),
		}
	}

	/// Whether split `split` is in the run of `axis` splits this node heads.
	fn in_run(&self, split: u64, axis: Axis) -> bool {
		match self {
			Self::Split(s) if s.axis == axis => {
				s.id == split || s.a.in_run(split, axis) || s.b.in_run(split, axis)
			},
			_ => false,
		}
	}

	/// Gives the panes of the run of `axis` splits this node heads equal
	/// shares.
	fn even(&mut self, axis: Axis) {
		if let Self::Split(s) = self
			&& s.axis == axis
		{
			let (a, b) = (s.a.weight(axis), s.b.weight(axis));
			#[expect(clippy::cast_precision_loss, reason = "pane counts are small")]
			let ratio = a as f32 / (a + b) as f32;
			s.ratio = ratio;
			s.a.even(axis);
			s.b.even(axis);
		}
	}

	/// Whether this node is rows of panes side by side: a run of `Column`
	/// splits over [columns](Self::columns) as tall as each other.
	fn is_rows(&self) -> bool {
		match self {
			Self::Split(s) if s.axis == Axis::Column => s.a.is_rows() && s.b.is_rows(),
			_ => self.columns().is_some_and(|(low, high)| low == high),
		}
	}

	/// The panes in the shortest and the tallest of this node's columns:
	/// a run of `Row` splits over panes and [stacks](Self::is_stack);
	/// `None` when it is anything else.
	fn columns(&self) -> Option<(usize, usize)> {
		match self {
			Self::Leaf(_) => Some((1, 1)),
			Self::Split(s) if s.axis == Axis::Row => {
				let (a, b) = (s.a.columns()?, s.b.columns()?);
				Some((a.0.min(b.0), a.1.max(b.1)))
			},
			Self::Split(_) => self.is_stack().then_some((2, 2)),
		}
	}

	/// Whether this node is one pane over another.
	fn is_stack(&self) -> bool {
		matches!(self, Self::Split(s) if s.axis == Axis::Column
			&& matches!((&*s.a, &*s.b), (Self::Leaf(_), Self::Leaf(_))))
	}

	/// Whether this node is a pane with a [stack](Self::is_stack) right of
	/// it.
	fn is_main_and_stack(&self) -> bool {
		matches!(self, Self::Split(s) if s.axis == Axis::Row
			&& matches!(*s.a, Self::Leaf(_)) && s.b.is_stack())
	}

	/// Finds the largest leaf without materializing pane and divider lists.
	fn largest(&self, area: Rect, preferred: u64) -> (u64, Rect) {
		match self {
			Self::Leaf(id) => (*id, area),
			Self::Split(s) => {
				let (a, b) = cut(area, s.axis, s.ratio);
				let a = s.a.largest(a, preferred);
				let b = s.b.largest(b, preferred);
				let difference = b.1.w * b.1.h - a.1.w * a.1.h;
				if difference > EPS || (difference.abs() <= EPS && b.0 == preferred) {
					b
				} else {
					a
				}
			},
		}
	}

	/// Splits pane `pane` along `axis` with `new` after it, as split
	/// `split`; false when `pane` is not in the tree. Past [`MAX_DEPTH`]
	/// the tree is rebuilt balanced.
	pub fn split(&mut self, pane: u64, new: u64, split: u64, axis: Axis) -> bool {
		let done = self.split_in(pane, new, split, axis);
		self.keep_shallow();
		done
	}

	/// [`Self::split`] without the depth check.
	fn split_in(&mut self, pane: u64, new: u64, split: u64, axis: Axis) -> bool {
		match self {
			Self::Leaf(id) if *id == pane => {
				*self = Self::Split(Split {
					id: split,
					axis,
					ratio: 0.5,
					a: Box::new(Self::Leaf(pane)),
					b: Box::new(Self::Leaf(new)),
				});
				true
			},
			Self::Leaf(_) => false,
			Self::Split(s) => {
				s.a.split_in(pane, new, split, axis) || s.b.split_in(pane, new, split, axis)
			},
		}
	}

	/// The most splits from this node down to a pane.
	fn depth(&self) -> usize {
		match self {
			Self::Leaf(_) => 0,
			Self::Split(s) => 1 + s.a.depth().max(s.b.depth()),
		}
	}

	/// Appends the split ids under this node to `out`, outer first.
	fn split_ids(&self, out: &mut Vec<u64>) {
		if let Self::Split(s) = self {
			out.push(s.id);
			s.a.split_ids(out);
			s.b.split_ids(out);
		}
	}

	/// Rebuilds a tree deeper than [`MAX_DEPTH`] balanced: the same panes
	/// in reading order, each with an equal share, under its own split ids.
	fn keep_shallow(&mut self) {
		if self.depth() <= MAX_DEPTH {
			return;
		}
		let leaves = self.leaves();
		let mut ids = Vec::with_capacity(leaves.len());
		self.split_ids(&mut ids);
		*self = Self::balanced(&leaves, &mut ids.into_iter(), Axis::Row);
	}

	/// A balanced tree over `panes` (at least one), splitting along `axis`
	/// first and alternating, its splits taking ids from `ids`.
	fn balanced(panes: &[u64], ids: &mut impl Iterator<Item = u64>, axis: Axis) -> Self {
		let [first, rest @ ..] = panes else {
			return Self::Leaf(0);
		};
		if rest.is_empty() {
			return Self::Leaf(*first);
		}
		let mid = panes.len() / 2;
		let next = if axis == Axis::Row {
			Axis::Column
		} else {
			Axis::Row
		};
		Self::Split(Split {
			id: ids.next().unwrap_or_default(),
			axis,
			ratio: mid as f32 / panes.len() as f32,
			a: Box::new(Self::balanced(&panes[..mid], ids, next)),
			b: Box::new(Self::balanced(&panes[mid..], ids, next)),
		})
	}

	/// Removes pane `pane`, its sibling taking the parent split's place;
	/// false when it is not in the tree or is the root itself (the caller
	/// closes the tab then).
	pub fn remove(&mut self, pane: u64) -> bool {
		let Self::Split(s) = self else {
			return false;
		};
		let keep = if *s.a == Self::Leaf(pane) {
			std::mem::replace(&mut *s.b, Self::Leaf(0))
		} else if *s.b == Self::Leaf(pane) {
			std::mem::replace(&mut *s.a, Self::Leaf(0))
		} else {
			return s.a.remove(pane) || s.b.remove(pane);
		};
		*self = keep;
		true
	}

	/// Every pane's rectangle within `area` and every divider, in reading
	/// order.
	pub fn layout(&self, area: Rect) -> (Vec<(u64, Rect)>, Vec<Divider>) {
		let _span = tracing::trace_span!("split_layout").entered();
		let mut panes = Vec::new();
		let mut dividers = Vec::new();
		self.lay_out(area, &mut panes, &mut dividers);
		(panes, dividers)
	}

	/// [`Self::layout`] into `panes` and `dividers`.
	fn lay_out(&self, area: Rect, panes: &mut Vec<(u64, Rect)>, dividers: &mut Vec<Divider>) {
		match self {
			Self::Leaf(id) => panes.push((*id, area)),
			Self::Split(s) => {
				let (a, b) = cut(area, s.axis, s.ratio);
				dividers.push(Divider { split: s.id, axis: s.axis, area });
				s.a.lay_out(a, panes, dividers);
				s.b.lay_out(b, panes, dividers);
			},
		}
	}

	/// Split `split`'s ratio.
	pub fn ratio(&self, split: u64) -> Option<f32> {
		match self {
			Self::Leaf(_) => None,
			Self::Split(s) if s.id == split => Some(s.ratio),
			Self::Split(s) => s.a.ratio(split).or_else(|| s.b.ratio(split)),
		}
	}

	/// Every split's id and ratio, outermost first.
	pub fn ratios(&self) -> Vec<(u64, f32)> {
		fn walk(node: &Node, out: &mut Vec<(u64, f32)>) {
			if let Node::Split(s) = node {
				out.push((s.id, s.ratio));
				walk(&s.a, out);
				walk(&s.b, out);
			}
		}
		let mut out = Vec::new();
		walk(self, &mut out);
		out
	}

	/// Sets split `split`'s ratio, clamped so every pane on both sides
	/// keeps `floor` (the splits beneath give way, the nearest panes first
	/// in proportion); false when there is no such split.
	pub fn set_ratio(&mut self, split: u64, ratio: f32, floor: Floor) -> bool {
		self.set_ratio_in(FULL, split, ratio, floor)
	}

	/// [`Self::set_ratio`] for this node laid out over `area`.
	fn set_ratio_in(&mut self, area: Rect, split: u64, ratio: f32, floor: Floor) -> bool {
		let Self::Split(s) = self else {
			return false;
		};
		if s.id == split {
			s.ratio = ratio;
			s.fit(area, floor);
			return true;
		}
		let (a, b) = cut(area, s.axis, s.ratio);
		s.a.set_ratio_in(a, split, ratio, floor) || s.b.set_ratio_in(b, split, ratio, floor)
	}

	/// Pane `pane`'s share (0 to 1) of the split it is a direct child of;
	/// `None` when no split holds it directly.
	pub fn share(&self, pane: u64) -> Option<f32> {
		let Self::Split(s) = self else {
			return None;
		};
		if *s.a == Self::Leaf(pane) {
			Some(s.ratio)
		} else if *s.b == Self::Leaf(pane) {
			Some(1.0 - s.ratio)
		} else {
			s.a.share(pane).or_else(|| s.b.share(pane))
		}
	}

	/// Grows pane `pane` by `step` of the split it is a direct child of (a
	/// negative `step` shrinks it), clamped as [`Self::set_ratio`] clamps;
	/// false when no split holds it directly.
	pub fn grow(&mut self, pane: u64, step: f32, floor: Floor) -> bool {
		self
			.share(pane)
			.is_some_and(|share| self.set_share(pane, share + step, floor))
	}

	/// Gives pane `pane` `share` (a fraction, 0 to 1) of the split it is a
	/// direct child of, clamped as [`Self::set_ratio`] clamps; false when no
	/// split holds it directly (it is missing or the only pane).
	pub fn set_share(&mut self, pane: u64, share: f32, floor: Floor) -> bool {
		self.set_share_in(FULL, pane, share, floor)
	}

	/// [`Self::set_share`] for this node laid out over `area`.
	fn set_share_in(&mut self, area: Rect, pane: u64, share: f32, floor: Floor) -> bool {
		let Self::Split(s) = self else {
			return false;
		};
		let ratio = if *s.a == Self::Leaf(pane) {
			share
		} else if *s.b == Self::Leaf(pane) {
			1.0 - share
		} else {
			let (a, b) = cut(area, s.axis, s.ratio);
			return s.a.set_share_in(a, pane, share, floor) || s.b.set_share_in(b, pane, share, floor);
		};
		s.ratio = ratio;
		s.fit(area, floor);
		true
	}

	/// Clamps every split's ratio so each pane keeps `floor` (after the
	/// tab shrank or the floor grew); true when any ratio changed.
	pub fn fit(&mut self, floor: Floor) -> bool {
		let _span = tracing::trace_span!("split_fit").entered();
		self.fit_in(FULL, floor)
	}

	/// [`Self::fit`] for this node laid out over `area`.
	fn fit_in(&mut self, area: Rect, floor: Floor) -> bool {
		match self {
			Self::Leaf(_) => false,
			Self::Split(s) => s.fit(area, floor),
		}
	}

	/// The least this node can take along `axis` (fractions of the tab)
	/// with every pane under it keeping `floor`: side by side minimums add
	/// up, across the axis the largest counts.
	fn least(&self, axis: Axis, floor: Floor) -> f32 {
		match self {
			Self::Leaf(_) => floor.along(axis),
			Self::Split(s) if s.axis == axis => s.a.least(axis, floor) + s.b.least(axis, floor),
			Self::Split(s) => s.a.least(axis, floor).max(s.b.least(axis, floor)),
		}
	}

	/// Moves the divider nearest to pane `pane` that `dir` crosses by
	/// `step` (a fraction of that split's area), keeping `floor`; false
	/// when no split on the pane's path runs that way.
	pub fn resize(&mut self, pane: u64, dir: Dir, step: f32, floor: Floor) -> bool {
		let Some(divider) = self.nearest_divider(pane, dir.axis()) else {
			return false;
		};
		let ratio = self.ratio(divider.split).unwrap_or(0.5);
		let delta = if dir.forward() { step } else { -step };
		self.set_ratio(divider.split, ratio + delta, floor)
	}

	/// The divider of the deepest split along `axis` on the path from here
	/// to pane `pane` (the one [`Self::resize`] moves).
	pub fn nearest_divider(&self, pane: u64, axis: Axis) -> Option<Divider> {
		self.nearest_divider_in(FULL, pane, axis)
	}

	/// [`Self::nearest_divider`] for this node laid out over `area`.
	fn nearest_divider_in(&self, area: Rect, pane: u64, axis: Axis) -> Option<Divider> {
		let Self::Split(s) = self else {
			return None;
		};
		let (a, b) = cut(area, s.axis, s.ratio);
		let (child, part) = if s.a.contains(pane) {
			(&s.a, a)
		} else if s.b.contains(pane) {
			(&s.b, b)
		} else {
			return None;
		};
		child
			.nearest_divider_in(part, pane, axis)
			.or_else(|| (s.axis == axis).then_some(Divider { split: s.id, axis, area }))
	}

	/// Gives every pane in a run of same-axis splits an equal share, as far
	/// as `floor` lets it.
	pub fn equalize(&mut self, floor: Floor) {
		self.equalize_in(FULL, floor);
	}

	/// [`Self::equalize`] for this node laid out over `area`.
	fn equalize_in(&mut self, area: Rect, floor: Floor) {
		if let Self::Split(s) = self {
			let (a, b) = (s.a.weight(s.axis), s.b.weight(s.axis));
			#[expect(clippy::cast_precision_loss, reason = "pane counts are small")]
			let ratio = a as f32 / (a + b) as f32;
			let (lo, hi) = s.bounds(extent(area, s.axis), floor);
			s.ratio = ratio.clamp(lo, hi);
			let (ra, rb) = cut(area, s.axis, s.ratio);
			s.a.equalize_in(ra, floor);
			s.b.equalize_in(rb, floor);
		}
	}

	/// How many equal shares this node takes along `axis`: the panes of a
	/// run of `axis` splits, down [columns](Self::columns) side by side those
	/// of the tallest, else one.
	fn weight(&self, axis: Axis) -> usize {
		match self {
			Self::Split(s) if s.axis == axis => s.a.weight(axis) + s.b.weight(axis),
			Self::Split(_) if axis == Axis::Column => self.columns().map_or(1, |(_, tallest)| tallest),
			_ => 1,
		}
	}

	/// The pane next to `from` in direction `dir`: of the panes whose edge
	/// touches `from`'s edge on that side, the one overlapping it most
	/// (on ties the nearest center, then the first in reading order).
	pub fn neighbor(&self, from: u64, dir: Dir) -> Option<u64> {
		self.neighbor_by(from, dir, |_| 0)
	}

	/// [`Self::neighbor`] that first prefers the candidate focused most
	/// recently, as tmux, Vim and kitty do: `recency` ranks a pane (higher
	/// is more recent, 0 never focused). Going one way and back then returns
	/// to the pane left, whatever the overlaps of a T-junction.
	pub fn neighbor_by(&self, from: u64, dir: Dir, recency: impl Fn(u64) -> usize) -> Option<u64> {
		let (panes, _) = self.layout(FULL);
		let r = panes.iter().find(|(id, _)| *id == from)?.1;
		let touches = |o: Rect| match dir {
			Dir::Left => (o.x + o.w - r.x).abs() < EPS,
			Dir::Right => (r.x + r.w - o.x).abs() < EPS,
			Dir::Up => (o.y + o.h - r.y).abs() < EPS,
			Dir::Down => (r.y + r.h - o.y).abs() < EPS,
		};
		let overlap = |o: Rect| match dir.axis() {
			Axis::Row => (r.y + r.h).min(o.y + o.h) - r.y.max(o.y),
			Axis::Column => (r.x + r.w).min(o.x + o.w) - r.x.max(o.x),
		};
		let c = r.center();
		let distance = |o: Rect| {
			let o = o.center();
			o.distance(c)
		};
		// Reversed: `max_by` keeps the last of equal elements.
		panes
			.iter()
			.rev()
			.filter(|(id, o)| *id != from && touches(*o) && overlap(*o) > EPS)
			.max_by(|(a_id, a), (b_id, b)| {
				recency(*a_id)
					.cmp(&recency(*b_id))
					.then_with(|| overlap(*a).total_cmp(&overlap(*b)))
					.then_with(|| distance(*b).total_cmp(&distance(*a)))
			})
			.map(|(id, _)| *id)
	}

	/// The pane on the tab's edge opposite `dir`, for a focus move that
	/// wraps around the tab: of the panes along it, the one whose span
	/// across the move holds, or lies nearest to, `from`'s caret. `along`
	/// (0–1) is the caret's place across `from`: its height for ←/→, its
	/// distance from the left for ↑/↓. Ties go to the first in reading order.
	pub fn wrap_neighbor(&self, from: u64, dir: Dir, along: f32) -> Option<u64> {
		let (panes, _) = self.layout(FULL);
		let r = panes.iter().find(|(id, _)| *id == from)?.1;
		// The caret's point on the axis across the move, in tab fractions.
		let at = match dir.axis() {
			Axis::Row => r.y + r.h * along,
			Axis::Column => r.x + r.w * along,
		};
		let opposite = |o: Rect| match dir {
			Dir::Left => (o.x + o.w - 1.0).abs() < EPS,
			Dir::Right => o.x < EPS,
			Dir::Up => (o.y + o.h - 1.0).abs() < EPS,
			Dir::Down => o.y < EPS,
		};
		// Zero while the point lies within the pane's span.
		let gap = |o: Rect| {
			let (lo, hi) = match dir.axis() {
				Axis::Row => (o.y, o.y + o.h),
				Axis::Column => (o.x, o.x + o.w),
			};
			(lo - at).max(at - hi).max(0.0)
		};
		panes
			.iter()
			.filter(|(id, o)| *id != from && opposite(*o))
			.min_by(|(_, a), (_, b)| gap(*a).total_cmp(&gap(*b)))
			.map(|(id, _)| *id)
	}

	/// The pane along this node's `side` edge that `recency` ranks highest
	/// (as [`Self::neighbor_by`] does), else the first along it (the top or
	/// left one): where focus lands coming in from that side.
	pub fn edge(&self, side: Dir, recency: impl Fn(u64) -> usize) -> Option<u64> {
		let (panes, _) = self.layout(FULL);
		let on = |r: Rect| match side {
			Dir::Left => r.x < EPS,
			Dir::Right => (r.x + r.w - 1.0).abs() < EPS,
			Dir::Up => r.y < EPS,
			Dir::Down => (r.y + r.h - 1.0).abs() < EPS,
		};
		let along = |r: Rect| match side.axis() {
			Axis::Row => r.y,
			Axis::Column => r.x,
		};
		panes
			.iter()
			.filter(|(_, r)| on(*r))
			.max_by(|(a, ra), (b, rb)| {
				recency(*a)
					.cmp(&recency(*b))
					.then_with(|| along(*rb).total_cmp(&along(*ra)))
			})
			.map(|(id, _)| *id)
	}

	/// The pane `step` places after `from` in reading order, wrapping.
	pub fn cycle(&self, from: u64, step: isize) -> Option<u64> {
		let leaves = self.leaves();
		let at = leaves.iter().position(|&id| id == from)?;
		let n = leaves.len() as isize;
		Some(leaves[(at as isize + step).rem_euclid(n) as usize])
	}

	/// Puts pane `new` where pane `old` is; false when `old` is not in the
	/// tree.
	pub fn replace(&mut self, old: u64, new: u64) -> bool {
		match self {
			Self::Leaf(id) if *id == old => {
				*id = new;
				true
			},
			Self::Leaf(_) => false,
			Self::Split(s) => s.a.replace(old, new) || s.b.replace(old, new),
		}
	}

	/// Swaps panes `a` and `b`; false (untouched) unless both are in the
	/// tree and differ.
	pub fn swap(&mut self, a: u64, b: u64) -> bool {
		if a == b || !self.contains(a) || !self.contains(b) {
			return false;
		}
		// `a` takes a placeholder while `b` moves into its place.
		self.replace(a, u64::MAX) && self.replace(b, a) && self.replace(u64::MAX, b)
	}

	/// Splits pane `target` with pane `pane` on its `dir` side, half and
	/// half, as split `split`; false when `target` is not in the tree. Past
	/// [`MAX_DEPTH`] the tree is rebuilt balanced.
	pub fn insert(&mut self, target: u64, pane: u64, split: u64, dir: Dir) -> bool {
		let inserted = self.insert_in(target, pane, split, dir);
		self.keep_shallow();
		inserted
	}

	/// [`Self::insert`] without the depth check.
	fn insert_in(&mut self, target: u64, pane: u64, split: u64, dir: Dir) -> bool {
		match self {
			Self::Leaf(id) if *id == target => {
				let (a, b) = if dir.forward() {
					(target, pane)
				} else {
					(pane, target)
				};
				*self = Self::Split(Split {
					id:    split,
					axis:  dir.axis(),
					ratio: 0.5,
					a:     Box::new(Self::Leaf(a)),
					b:     Box::new(Self::Leaf(b)),
				});
				true
			},
			Self::Leaf(_) => false,
			Self::Split(s) => {
				s.a.insert_in(target, pane, split, dir) || s.b.insert_in(target, pane, split, dir)
			},
		}
	}

	/// Moves pane `pane` to `place` relative to pane `target` (an edge
	/// becomes split `split`); the split it leaves collapses into its other
	/// child. False, with the tree untouched, for a drop onto itself or when
	/// either pane is missing.
	pub fn move_pane(&mut self, pane: u64, target: u64, place: Place, split: u64) -> bool {
		if pane == target || !self.contains(pane) || !self.contains(target) {
			return false;
		}
		match place {
			Place::Swap => self.swap(pane, target),
			Place::Edge(dir) => self.remove(pane) && self.insert(target, pane, split, dir),
			Place::Float(_) => false,
		}
	}

	/// Moves pane `pane` to the whole tree's `dir` edge, the rest keeping
	/// the other half, as split `split`. False, untouched, when it is the
	/// only pane or already spans that edge.
	pub fn dock(&mut self, pane: u64, dir: Dir, split: u64) -> bool {
		let (panes, _) = self.layout(FULL);
		let Some(&(_, r)) = panes.iter().find(|(id, _)| *id == pane) else {
			return false;
		};
		let spans = match dir {
			Dir::Left => r.x < EPS && r.h > 1.0 - EPS,
			Dir::Right => r.x + r.w > 1.0 - EPS && r.h > 1.0 - EPS,
			Dir::Up => r.y < EPS && r.w > 1.0 - EPS,
			Dir::Down => r.y + r.h > 1.0 - EPS && r.w > 1.0 - EPS,
		};
		if panes.len() < 2 || spans || !self.remove(pane) {
			return false;
		}
		let rest = std::mem::replace(self, Self::Leaf(pane));
		let (a, b) = if dir.forward() {
			(rest, Self::Leaf(pane))
		} else {
			(Self::Leaf(pane), rest)
		};
		*self = Self::Split(Split {
			id:    split,
			axis:  dir.axis(),
			ratio: 0.5,
			a:     Box::new(a),
			b:     Box::new(b),
		});
		self.keep_shallow();
		true
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_run_of_nested_splits_stays_shallow_enough_to_read_back() {
		let mut root = Node::Leaf(1);
		for pane in 2..=200 {
			assert!(root.split(pane - 1, pane, 1000 + pane, Axis::Row));
		}
		assert!(root.insert(200, 201, 2000, Dir::Down));
		assert!(root.depth() <= MAX_DEPTH, "{}", root.depth());
		assert_eq!(root.leaves(), (1..=201).collect::<Vec<_>>());
		let json = serde_json::to_string(&root).expect("writes");
		assert_eq!(serde_json::from_str::<Node>(&json).expect("reads back"), root);
	}

	/// 1 | (2 / 3): pane 1 left, 2 over 3 on the right.
	fn tree() -> Node {
		let mut root = Node::Leaf(1);
		assert!(root.split(1, 2, 10, Axis::Row));
		assert!(root.split(2, 3, 11, Axis::Column));
		root
	}

	#[test]
	fn splitting_places_the_new_pane_after_the_old_one() {
		let root = tree();
		assert_eq!(root.leaves(), [1, 2, 3]);
		let (panes, dividers) = root.layout(FULL);
		assert_eq!(panes[0], (1, Rect { x: 0.0, y: 0.0, w: 0.5, h: 1.0 }));
		assert_eq!(panes[1], (2, Rect { x: 0.5, y: 0.0, w: 0.5, h: 0.5 }));
		assert_eq!(panes[2], (3, Rect { x: 0.5, y: 0.5, w: 0.5, h: 0.5 }));
		assert_eq!(dividers.len(), 2);
		assert_eq!(dividers[1].at(0.5), 0.5);
		assert!(!tree().split(9, 4, 12, Axis::Row));
	}

	#[test]
	fn automatic_placement_fills_three_columns_of_two_then_crowds_a_row_across() {
		let wide = Size::new(2560.0, 1440.0);
		assert_eq!(grow(wide, 2), [(1, [0, 0, 3, 6]), (2, [3, 0, 3, 6])]);
		// Under the right one, the left one whole.
		assert_eq!(grow(wide, 3), [(1, [0, 0, 3, 6]), (2, [3, 0, 3, 3]), (3, [3, 3, 3, 3])]);
		assert_eq!(grow(wide, 4), [
			(1, [0, 0, 3, 3]),
			(4, [0, 3, 3, 3]),
			(2, [3, 0, 3, 3]),
			(3, [3, 3, 3, 3]),
		]);
		// A third column, the width shared evenly, then a pane under it.
		assert_eq!(grow(wide, 5), [
			(1, [0, 0, 2, 3]),
			(4, [0, 3, 2, 3]),
			(2, [2, 0, 2, 3]),
			(3, [2, 3, 2, 3]),
			(5, [4, 0, 2, 6]),
		]);
		assert_eq!(grow(wide, 6)[4..], [(5, [4, 0, 2, 3]), (6, [4, 3, 2, 3])]);
		// Past three by two: a row across, a third of the height like the two
		// above it, rather than 640px columns.
		assert_eq!(grow(wide, 7), [
			(1, [0, 0, 2, 2]),
			(4, [0, 2, 2, 2]),
			(2, [2, 0, 2, 2]),
			(3, [2, 2, 2, 2]),
			(5, [4, 0, 2, 2]),
			(6, [4, 2, 2, 2]),
			(7, [0, 4, 6, 2]),
		]);
	}

	#[test]
	fn automatic_placement_stacks_a_third_pane_on_the_right_whatever_has_focus() {
		let mut root = Node::Leaf(1);
		assert!(root.split(1, 2, 10, Axis::Row));
		let laptop = Size::new(1500.0, 1000.0);
		let right = Placement::Join(2, Axis::Column);
		assert_eq!(root.placement(laptop, ROOM, 1), right);
		// Dragged to 600px, it still stacks.
		root.set_ratio(10, 0.6, Floor::NONE);
		assert_eq!(root.placement(laptop, ROOM, 2), right);
		// A 300px sliver does not: a row across.
		root.set_ratio(10, 0.8, Floor::NONE);
		assert_eq!(root.placement(laptop, ROOM, 2), Placement::Edge(Axis::Column));
	}

	#[test]
	fn automatic_placement_keeps_a_row_across_under_three_columns() {
		let mut root = Node::Leaf(1);
		assert!(root.place(Placement::Join(1, Axis::Row), 2, 10));
		assert!(root.place(Placement::Join(2, Axis::Row), 3, 11));
		let at = root.placement(Size::new(2560.0, 1440.0), ROOM, 3);
		assert_eq!(at, Placement::Edge(Axis::Column));
	}

	#[test]
	fn automatic_placement_splits_a_narrow_wide_tab_left_to_right_first() {
		let narrow = Size::new(1280.0, 800.0);
		// 640px columns lack the room, but a lone pane wider than tall splits
		// side by side all the same.
		assert_eq!(grow(narrow, 2), [(1, [0, 0, 3, 6]), (2, [3, 0, 3, 6])]);
		// Stacking narrows neither, so both halves then stack at 640px.
		assert_eq!(grow(narrow, 3), [(1, [0, 0, 3, 6]), (2, [3, 0, 3, 3]), (3, [3, 3, 3, 3])]);
		assert_eq!(grow(narrow, 4), [
			(1, [0, 0, 3, 3]),
			(4, [0, 3, 3, 3]),
			(2, [3, 0, 3, 3]),
			(3, [3, 3, 3, 3]),
		]);
	}

	#[test]
	fn automatic_placement_stacks_a_tall_narrow_tab() {
		let tall = Size::new(900.0, 1400.0);
		// Neither 450px columns nor, once two are stacked, anything else has
		// room for a lone portrait pane: it stacks.
		assert_eq!(grow(tall, 2), [(1, [0, 0, 6, 3]), (2, [0, 3, 6, 3])]);
	}

	#[test]
	fn relayout_turns_stacked_pair_side_by_side_and_keeps_portrait_stacked() {
		let mut root = Node::Leaf(2);
		assert!(root.split(2, 3, 77, Axis::Column));
		root.relayout(Size::new(1500.0, 950.0), ROOM);
		let (panes, dividers) = root.layout(FULL);
		assert_eq!(panes, [
			(2, Rect { x: 0.0, y: 0.0, w: 0.5, h: 1.0 }),
			(3, Rect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 }),
		]);
		assert_eq!(dividers.len(), 1);
		assert_eq!(dividers[0].split, 77);

		// A portrait tab stacks the pair back.
		root.relayout(Size::new(900.0, 1400.0), ROOM);
		assert_eq!(root.layout(FULL).0, [
			(2, Rect { x: 0.0, y: 0.0, w: 1.0, h: 0.5 }),
			(3, Rect { x: 0.0, y: 0.5, w: 1.0, h: 0.5 }),
		]);
	}

	#[test]
	fn relayout_fixes_lopsided_shapes_without_scrambling_already_ideal_panes() {
		let wide = Size::new(2560.0, 1440.0);
		let sixths = |root: &Node| -> Vec<(u64, [u8; 4])> {
			#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "sixths")]
			let s = |v: f32| (v * 6.0).round() as u8;
			root
				.layout(FULL)
				.0
				.into_iter()
				.map(|(id, r)| (id, [s(r.x), s(r.y), s(r.w), s(r.h)]))
				.collect()
		};
		let grown = |last: u64| {
			let mut root = Node::Leaf(1);
			for pane in 2..=last {
				let at = root.placement(wide, ROOM, pane - 1);
				assert!(root.place(at, pane, pane + 100));
			}
			root
		};

		// Closing top-right (2) from 2x2 leaves (1/4)|3: 1 takes full left,
		// 3 stays top-right, 4 slides to bottom-right.
		let mut root = grown(4);
		assert!(root.remove(2));
		root.relayout(wide, ROOM);
		assert_eq!(sixths(&root), [(1, [0, 0, 3, 6]), (3, [3, 0, 3, 3]), (4, [3, 3, 3, 3])]);

		// Closing bottom-left (4) from 2x2 leaves 1|(2/3), already ideal.
		let mut root = grown(4);
		assert!(root.remove(4));
		root.relayout(wide, ROOM);
		assert_eq!(sixths(&root), [(1, [0, 0, 3, 6]), (2, [3, 0, 3, 3]), (3, [3, 3, 3, 3])]);

		// Closing the 5th pane leaves an already-ideal 2x2: every pane stays
		// in its own corner.
		let mut root = grown(5);
		assert!(root.remove(5));
		let before = sixths(&root);
		root.relayout(wide, ROOM);
		assert_eq!(sixths(&root), before);

		// Closing 1 from 5 panes leaves 4|(2/3)|5: relayout makes an even 2x2.
		let mut root = grown(5);
		assert!(root.remove(1));
		root.relayout(wide, ROOM);
		assert_eq!(sixths(&root), [
			(4, [0, 0, 3, 3]),
			(3, [0, 3, 3, 3]),
			(2, [3, 0, 3, 3]),
			(5, [3, 3, 3, 3]),
		]);
	}

	#[test]
	fn automatic_placement_keeps_a_console_row_across_the_tab() {
		// 1 over a short console 2: 3 joins 1 rather than taking the right edge.
		let mut root = Node::Leaf(1);
		assert!(root.split(1, 2, 10, Axis::Column));
		root.set_ratio(10, 0.75, Floor::NONE);
		let at = root.placement(Size::new(2560.0, 800.0), ROOM, 2);
		assert_eq!(at, Placement::Join(1, Axis::Row));
	}

	/// The least room the placement tests leave a pane.
	const ROOM: Size = Size::new(800.0, 300.0);

	/// A tab `tab` px grown from pane 1 by automatic placement up to pane
	/// `last`, the newest focused each time, in sixths of the tab (`x`,
	/// `y`, `w`, `h`).
	fn grow(tab: Size, last: u64) -> Vec<(u64, [u8; 4])> {
		let mut root = Node::Leaf(1);
		for pane in 2..=last {
			let at = root.placement(tab, ROOM, pane - 1);
			assert!(root.place(at, pane, pane + 100));
		}
		#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "sixths")]
		let sixths = |v: f32| (v * 6.0).round() as u8;
		let (panes, _) = root.layout(FULL);
		panes
			.into_iter()
			.map(|(id, r)| (id, [sixths(r.x), sixths(r.y), sixths(r.w), sixths(r.h)]))
			.collect()
	}

	#[test]
	fn removing_a_pane_promotes_its_sibling() {
		let mut root = tree();
		assert!(root.remove(2));
		assert_eq!(root.leaves(), [1, 3]);
		assert!(root.remove(1));
		assert_eq!(root, Node::Leaf(3));
		// The root leaf is the caller's to close.
		assert!(!root.remove(3));
		assert!(!tree().remove(7));
	}

	#[test]
	fn neighbors_follow_the_geometry() {
		let root = tree();
		assert_eq!(root.neighbor(1, Dir::Right), Some(2));
		assert_eq!(root.neighbor(3, Dir::Left), Some(1));
		assert_eq!(root.neighbor(2, Dir::Down), Some(3));
		assert_eq!(root.neighbor(3, Dir::Up), Some(2));
		assert_eq!(root.neighbor(1, Dir::Left), None);
		assert_eq!(root.neighbor(2, Dir::Up), None);
	}

	#[test]
	fn neighbor_prefers_the_largest_overlap() {
		let mut root = tree();
		root.set_ratio(11, 0.8, Floor::NONE);
		// Pane 2 covers 80% of pane 1's right edge.
		assert_eq!(root.neighbor(1, Dir::Right), Some(2));
		root.set_ratio(11, 0.2, Floor::NONE);
		assert_eq!(root.neighbor(1, Dir::Right), Some(3));
	}

	#[test]
	fn a_t_junction_goes_back_to_the_pane_focus_came_from() {
		// Pane 1 fills the left half; 2 over 3 on the right.
		let root = tree();
		// Never focused: geometry decides (equal overlaps, reading order).
		assert_eq!(root.neighbor_by(1, Dir::Right, |_| 0), Some(2));
		// Left from 3, then right: back to 3, not 2.
		let recent = |id: u64| usize::from(id == 3);
		assert_eq!(root.neighbor_by(3, Dir::Left, recent), Some(1));
		assert_eq!(root.neighbor_by(1, Dir::Right, recent), Some(3));
		// Recency only picks among the panes on that side.
		assert_eq!(root.neighbor_by(2, Dir::Down, |id| usize::from(id == 1)), Some(3));
	}

	#[test]
	fn coming_in_from_a_side_lands_on_the_pane_along_it_focused_last() {
		// Pane 1 fills the left half; 2 over 3 on the right.
		let root = tree();
		assert_eq!(root.edge(Dir::Left, |_| 0), Some(1));
		assert_eq!(root.edge(Dir::Right, |_| 0), Some(2));
		assert_eq!(root.edge(Dir::Right, |id| usize::from(id == 3)), Some(3));
		// A pane off that edge never wins, however recent.
		assert_eq!(root.edge(Dir::Left, |id| usize::from(id != 1) * 9), Some(1));
		assert_eq!(root.edge(Dir::Down, |_| 0), Some(1));
	}

	#[test]
	fn resize_moves_the_nearest_divider_on_that_axis() {
		let mut root = tree();
		let near = |r: Option<f32>, want: f32| r.is_some_and(|r| (r - want).abs() < EPS);
		assert!(root.resize(3, Dir::Up, 0.1, Floor::NONE));
		assert!(near(root.ratio(11), 0.4));
		assert!(root.resize(3, Dir::Left, 0.1, Floor::NONE));
		assert!(near(root.ratio(10), 0.4));
		assert!(near(root.ratio(11), 0.4));
		// Clamped at the minimum share.
		assert!(root.resize(1, Dir::Left, 5.0, Floor::NONE));
		assert_eq!(root.ratio(10), Some(MIN_RATIO));
		assert!(!Node::Leaf(1).resize(1, Dir::Left, 0.1, Floor::NONE));
	}

	#[test]
	fn a_share_sizes_the_pane_on_either_side_of_its_own_split() {
		let mut root = tree();
		let near = |r: Option<f32>, want: f32| r.is_some_and(|r| (r - want).abs() < EPS);
		// Pane 1 is split 10's first child, pane 3 split 11's second.
		assert!(root.set_share(1, 0.25, Floor::NONE));
		assert!(near(root.ratio(10), 0.25));
		assert!(root.set_share(3, 0.3, Floor::NONE));
		assert!(near(root.ratio(11), 0.7));
		assert!(near(root.ratio(10), 0.25), "only the pane's own split moves");
		// Held to the floor like a dragged divider.
		assert!(root.set_share(1, 0.01, Floor { w: 0.2, h: 0.1 }));
		assert!(near(root.ratio(10), 0.2));
		assert!(!root.set_share(9, 0.5, Floor::NONE));
		assert!(!Node::Leaf(1).set_share(1, 0.5, Floor::NONE));
	}

	#[test]
	fn growing_a_pane_moves_only_its_own_split_its_way() {
		let mut root = tree();
		let near = |r: Option<f32>, want: f32| r.is_some_and(|r| (r - want).abs() < EPS);
		// Pane 3 is split 11's second child: growing it lowers the ratio.
		assert!(root.grow(3, 0.1, Floor::NONE));
		assert!(near(root.share(3), 0.6));
		assert!(near(root.ratio(11), 0.4));
		assert!(near(root.ratio(10), 0.5), "only the pane's own split moves");
		assert!(root.grow(1, -0.1, Floor::NONE));
		assert!(near(root.share(1), 0.4));
		// Held to the floor.
		assert!(root.grow(1, -5.0, Floor { w: 0.2, h: 0.1 }));
		assert!(near(root.share(1), 0.2));
		assert!(!Node::Leaf(1).grow(1, 0.1, Floor::NONE));
		assert_eq!(root.share(9), None);
	}

	/// 1 / (2 / (3 / 4)): four panes stacked by three nested splits.
	fn stacked() -> Node {
		let mut root = Node::Leaf(1);
		assert!(root.split(1, 2, 10, Axis::Column));
		assert!(root.split(2, 3, 11, Axis::Column));
		assert!(root.split(3, 4, 12, Axis::Column));
		root
	}

	/// Every pane's height in `root`, in reading order.
	fn heights(root: &Node) -> Vec<f32> {
		root.layout(FULL).0.iter().map(|(_, r)| r.h).collect()
	}

	/// A floor of a tenth of the tab each way.
	const TENTH: Floor = Floor { w: 0.1, h: 0.1 };

	#[test]
	fn nested_splits_keep_every_pane_above_the_floor() {
		let mut root = stacked();
		// The deepest divider pushed down: pane 4 stops at the floor, not at
		// a tenth of its split's eighth of the tab.
		assert!(root.set_ratio(12, 1.0, TENTH));
		assert!((heights(&root)[3] - 0.1).abs() < EPS);
		// The outer divider pushed down: the panes beneath shrink until each
		// sits at the floor, and no further.
		assert!(root.set_ratio(10, 1.0, TENTH));
		let h = heights(&root);
		assert!((h[0] - 0.7).abs() < EPS, "{h:?}");
		assert!(h[1..].iter().all(|&h| (h - 0.1).abs() < EPS), "{h:?}");
		// And up: pane 1 keeps its floor, the run below keeps theirs.
		assert!(root.set_ratio(10, 0.0, TENTH));
		let h = heights(&root);
		assert!((h[0] - 0.1).abs() < EPS, "{h:?}");
		assert!(h.iter().all(|&h| h >= 0.1 - EPS), "{h:?}");
		// Without a floor the per-split share compounds down the tree.
		let mut bare = stacked();
		for split in [10, 11, 12] {
			bare.set_ratio(split, 1.0, Floor::NONE);
		}
		assert!(heights(&bare)[3] < 0.01);
	}

	#[test]
	fn keyboard_resizing_stops_at_the_floor_across_the_axis() {
		// 1 | (2 / 3): the divider stops where pane 1, or the stack on the
		// right (one floor wide: 2 and 3 sit across the axis), keeps its
		// width.
		let mut root = tree();
		let floor = Floor { w: 0.3, h: 0.1 };
		assert!(root.resize(2, Dir::Right, 5.0, floor));
		assert!((root.ratio(10).unwrap_or_default() - 0.7).abs() < EPS);
		assert!(root.resize(1, Dir::Left, 5.0, floor));
		assert!((root.ratio(10).unwrap_or_default() - 0.3).abs() < EPS);
	}

	#[test]
	fn a_grown_floor_fits_the_tree_and_an_impossible_one_shares_alike() {
		let mut root = stacked();
		for split in [10, 11, 12] {
			root.set_ratio(split, 0.9, Floor::NONE);
		}
		assert!(heights(&root)[3] < 0.1);
		// The window shrank: the dividers make room for every pane.
		assert!(root.fit(TENTH));
		assert!(heights(&root).iter().all(|&h| h >= 0.1 - EPS));
		assert!(!root.fit(TENTH), "fitting twice moves nothing");
		// Too small for four floors: all four panes give way alike.
		assert!(root.fit(Floor { w: 0.5, h: 0.5 }));
		assert!(heights(&root).iter().all(|&h| (h - 0.25).abs() < EPS));
	}

	#[test]
	fn equalize_stays_above_the_floor() {
		// 1 | 5 | (2 / (3 | 4)): equal columns would leave 3 and 4 a sixth
		// each; a fifth-wide floor takes their room from 1 and 5.
		let mut root = tree();
		root.split(3, 4, 12, Axis::Row);
		root.split(1, 5, 13, Axis::Row);
		root.equalize(Floor { w: 0.2, h: 0.1 });
		let widths: Vec<f32> = root.layout(FULL).0.iter().map(|(_, r)| r.w).collect();
		// Reading order: 1, 5, 2, 3, 4.
		for (w, want) in widths.iter().zip([0.3, 0.3, 0.4, 0.2, 0.2]) {
			assert!((w - want).abs() < EPS, "{widths:?}");
		}
	}

	#[test]
	fn equalize_shares_runs_of_the_same_axis() {
		let mut root = tree();
		root.split(3, 4, 12, Axis::Row);
		root.split(1, 5, 13, Axis::Row);
		root.set_ratio(10, 0.9, Floor::NONE);
		root.equalize(Floor::NONE);
		// 1 | 5 | (2 / (3 | 4)): three columns at the top level.
		let (panes, _) = root.layout(FULL);
		let width = |id| {
			panes
				.iter()
				.find(|(p, _)| *p == id)
				.map_or_default(|(_, r)| r.w)
		};
		assert!((width(1) - 1.0 / 3.0).abs() < EPS);
		assert!((width(5) - 1.0 / 3.0).abs() < EPS);
		assert!((width(2) - 1.0 / 3.0).abs() < EPS);
		assert!((width(3) - 1.0 / 6.0).abs() < EPS);
	}

	#[test]
	fn moving_to_an_edge_splits_the_target_on_that_side() {
		let mut root = tree();
		assert!(root.move_pane(1, 3, Place::Edge(Dir::Down), 12));
		// 2 / (3 / 1): pane 1 takes the bottom half of pane 3's old area.
		assert_eq!(root.leaves(), [2, 3, 1]);
		let (panes, _) = root.layout(FULL);
		assert_eq!(panes[2], (1, Rect { x: 0.0, y: 0.75, w: 1.0, h: 0.25 }));
		let mut root = tree();
		assert!(root.move_pane(3, 1, Place::Edge(Dir::Left), 12));
		assert_eq!(root.leaves(), [3, 1, 2]);
	}

	#[test]
	fn swapping_trades_places_and_keeps_the_splits() {
		let mut root = tree();
		assert!(root.move_pane(1, 3, Place::Swap, 12));
		assert_eq!(root.leaves(), [3, 2, 1]);
		assert_eq!(root.ratio(10), Some(0.5));
		assert_eq!(root.ratio(11), Some(0.5));
		assert!(!root.swap(1, 9));
		assert_eq!(root.leaves(), [3, 2, 1]);
	}

	#[test]
	fn dropping_a_pane_onto_itself_changes_nothing() {
		let mut root = tree();
		for place in [Place::Swap, Place::Edge(Dir::Left), Place::Edge(Dir::Down)] {
			assert!(!root.move_pane(2, 2, place, 12));
			assert_eq!(root, tree());
		}
		assert!(!root.move_pane(2, 9, Place::Swap, 12));
		assert_eq!(root, tree());
	}

	#[test]
	fn moving_the_last_pane_of_a_split_collapses_it() {
		let mut root = tree();
		// Pane 3 leaves split 11 (2 / 3): pane 2 takes its whole area.
		assert!(root.move_pane(3, 1, Place::Edge(Dir::Right), 12));
		assert_eq!(root.ratio(11), None);
		assert_eq!(root.leaves(), [1, 3, 2]);
		let (panes, _) = root.layout(FULL);
		assert_eq!(panes[2], (2, Rect { x: 0.5, y: 0.0, w: 0.5, h: 1.0 }));
	}

	#[test]
	fn docking_moves_a_pane_to_the_tabs_edge_once() {
		let mut root = tree();
		assert!(root.dock(2, Dir::Down, 12));
		// (1 | 3) / 2.
		assert_eq!(root.leaves(), [1, 3, 2]);
		assert!(!root.dock(2, Dir::Down, 13));
		assert!(!Node::Leaf(1).dock(1, Dir::Left, 13));
	}

	#[test]
	fn cycling_wraps_in_reading_order() {
		let root = tree();
		assert_eq!(root.cycle(3, 1), Some(1));
		assert_eq!(root.cycle(1, -1), Some(3));
		assert_eq!(root.cycle(9, 1), None);
	}
}

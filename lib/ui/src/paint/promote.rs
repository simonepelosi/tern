//! Automatic isolation of ambient motion: an element with an endless CSS
//! effect, timed text or a continuously repainting painter inside a retained
//! fragment root can paint into a fragment of its own (a barrier, see
//! [`super::emit`]), so a tick records it alone and the
//! recording around it is kept. Paint-only effects promote the element;
//! layer effects (opacity, transforms, filters, shadows), which the
//! recording around a root draws, promote the smallest box holding it.
//! A promoted element demotes a second after the effect stops. A root that
//! continuously repaints unrelated content records the effect with it at no
//! extra cost, while a promoted element would add a canvas to draw each
//! frame. Promotion under such a root pauses until it is calm ([`Load`]).
//! An effect no promotion isolates repaints the root on its ticks, which
//! count toward that load: one that moves now and then (a star's hop every
//! few seconds) leaves the root calm, and the effects promoted beside it
//! isolated, in between. Scrolling and virtual items' independent mount and
//! update cadence do not count toward this load.

use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};

use super::{WalkStamp, convert, emit, look::Look};
use crate::{Document, NodeId, css::Property, layout, retention::Recording, visibility};

/// Largest border-box area (CSS px²) promoted.
const MAX_PROMOTED_AREA: f32 = 65_536.0;
/// A root at most this large (CSS px², 128×128) is cheap to record again and
/// promotes nothing inside it. A tab strip (1280×40) is not.
const MIN_ROOT_AREA: f32 = 16_384.0;
/// Most promoted roots under one enclosing root.
const MAX_PER_ROOT: usize = 4;
/// Most promoted roots in a document.
const MAX_PROMOTED: usize = 16;
/// How long (ms) a promoted root no longer wanted stays one.
const DEMOTE_MS: f64 = 1_000.0;
/// How long (ms) a root found not drawn as a barrier stays refused.
const REFUSE_MS: f64 = 5_000.0;
/// Most elements under a candidate walked for what promotion would reorder.
const SUBTREE_LIMIT: usize = 256;
/// Ink past the border box (CSS px) still counted inside it.
const INK_SLACK: f32 = 0.5;
/// How many builds in a row may repaint something of a root that no
/// promotion under it isolates before promotion under it stops.
const BUSY_BUILDS: u32 = 4;
/// Consecutive builds a painter must request before it is a motion source.
const TIMED_BUILDS: u8 = 3;
/// How long (ms) such a root then goes without such a repaint before
/// promotion under it starts again.
const CALM_MS: f64 = 400.0;

/// The roots promoted automatically ([`sync`]).
#[derive(Default)]
pub(super) struct Promotion {
	/// Promoted roots.
	promoted:    HashMap<NodeId, Promoted>,
	/// Targets not drawn as barriers when promoted, until a document time.
	refused:     HashMap<NodeId, f64>,
	/// The earliest demotion due, while a promoted root idles.
	due:         Option<f64>,
	/// How busy each root with something to promote under it is.
	loads:       HashMap<NodeId, Load>,
	/// A quiet build can still reset a busy streak or advance a cooldown.
	load_live:   bool,
	/// Consecutive builds the painters in the last build asked to repaint.
	timed:       HashMap<NodeId, Timed>,
	/// The running effects at the last assessment.
	sources:     Vec<Source>,
	/// Scratch for the running effects in the next build.
	next:        Vec<Source>,
	/// Layout revision and reaching extensions at the last assessment.
	/// Style, scroll and topology changes clear this explicitly.
	assessed:    Option<(u64, u64)>,
	/// Cached targets under each enclosing root.
	groups:      Vec<Group>,
	/// Repaint walk boundaries from the same assessment as `groups`.
	stops:       HashMap<NodeId, Stop>,
	/// Scratch for the next assessment.
	verdicts:    Verdicts,
	/// Number of assessments, for tests pinning reuse across effect ticks.
	#[cfg(test)]
	assessments: usize,
}

/// What one assessment worked out about the boxes its sources ask to
/// promote. Many sources can share a box (animated spans of a paragraph,
/// dots of a row), whose subtree is then checked once, not once for each.
#[derive(Default)]
struct Verdicts {
	/// Whether a box [`qualifies`], for motion that `moves` ink or not.
	qualified: HashMap<(NodeId, bool), bool>,
	/// The boxes picked as targets, of all groups.
	targets:   HashSet<NodeId>,
}

/// How long a painter has asked for the next build ([`TIMED_BUILDS`]).
#[derive(Default)]
struct Timed {
	/// The last build it asked in.
	frame: u64,
	/// Builds in a row it asked in, up to [`TIMED_BUILDS`].
	run:   u8,
}

/// A repaint source whose ticks may be isolated.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Source {
	/// The element repainting.
	node: NodeId,
	/// What it repaints.
	kind: Motion,
}

/// The paint a source drives, without the values it takes on each tick.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Motion {
	/// Endless CSS tracks: all inside its border box (`inside`), what may
	/// move ink outside it (`moves`), what no promotion isolates (`other`).
	Css { inside: bool, moves: bool, other: bool },
	/// Timed glyph motion of its owner, painted at `anchor`'s formatting
	/// context (old glyphs may paint in another than the owner's).
	Text { anchor: NodeId },
	/// A painter asking for every build ([`TIMED_BUILDS`] in a row).
	Painter,
}

/// A promoted root.
struct Promoted {
	/// Since when (document ms) nothing wanted it.
	idle: Option<f64>,
}

/// How busy a root with promotion targets under it is with repaints of its
/// own: those of nodes it records outside every target (and outside the
/// barrier roots nested in it), found in each build's repainted nodes
/// ([`repainted`]). The effects' own ticks never count, promoted or not, so
/// stopping promotion does not make the root look busy.
#[derive(Default)]
struct Load {
	/// Builds in a row with such a repaint.
	run:    u32,
	/// Since when (document ms) no build had one.
	calm:   Option<f64>,
	/// Whether promotion under the root is stopped: after [`BUSY_BUILDS`]
	/// such builds in a row, until [`CALM_MS`] without one.
	loaded: bool,
}

impl Load {
	/// Notes whether the last build repainted the root for something else
	/// (`busy`), at document time `now`; whether promotion under it is
	/// stopped.
	fn note(&mut self, busy: bool, now: f64) -> bool {
		if busy {
			self.run = self.run.saturating_add(1);
			self.calm = None;
			self.loaded |= self.run >= BUSY_BUILDS;
		} else {
			self.run = 0;
			let since = *self.calm.get_or_insert(now);
			self.loaded &= now - since < CALM_MS;
		}
		self.loaded
	}
}

/// The targets under one enclosing root. An endless effect under it that
/// no target isolates adds none: its repaints count toward the root's load
/// ([`Load`]) as any other repaint of the root does.
struct Group {
	/// The enclosing root.
	root:    NodeId,
	/// What to promote under it.
	targets: SmallVec<[NodeId; 4]>,
	/// A repaint of the surrounding recording in the previous build.
	busy:    bool,
}

impl Group {
	fn can_promote(&self) -> bool {
		!self.targets.is_empty() && self.targets.len() <= MAX_PER_ROOT
	}
}

/// Where a repaint walk stops, apart from live fragment barriers.
enum Stop {
	/// A promotion target or an enclosing root that cannot promote.
	Cutoff,
	/// An enclosing root whose repaints count toward its load.
	Count(usize),
}

impl Promotion {
	/// Indexes cutoffs once per assessment, keeping targets ahead of roots.
	fn index_groups(&mut self) {
		self.stops.clear();
		if !self.groups.iter().any(Group::can_promote) {
			return;
		}
		for (i, group) in self.groups.iter().enumerate() {
			let stop = if group.can_promote() {
				Stop::Count(i)
			} else {
				Stop::Cutoff
			};
			self.stops.insert(group.root, stop);
		}
		for group in &self.groups {
			for &target in &group.targets {
				self.stops.insert(target, Stop::Cutoff);
			}
		}
	}

	/// The app set `node`'s retention: promotion leaves it alone.
	pub(super) fn claim(&mut self, node: NodeId) {
		if self.promoted.remove(&node).is_some() {
			self.invalidate();
		}
	}

	/// Drops a removed node.
	pub(super) fn forget(&mut self, node: NodeId) {
		if !self.promoted.is_empty() {
			self.promoted.remove(&node);
		}
		if !self.refused.is_empty() {
			self.refused.remove(&node);
		}
		if !self.loads.is_empty() {
			self.loads.remove(&node);
		}
		if !self.timed.is_empty() {
			self.timed.remove(&node);
		}
	}

	/// A style or tree change can affect eligibility, even off the target.
	pub(super) const fn invalidate(&mut self) {
		self.assessed = None;
	}
}

/// Whether a demotion is due at the document's time.
pub(super) fn due(doc: &Document) -> bool {
	doc.paint.promotion.due.is_some_and(|at| at <= doc.now)
}

/// What an endless track asks of the recording around its element.
enum Class {
	/// The element paints the change inside its own border box.
	Inside,
	/// The recording around the element reads it; `moves`: it may paint
	/// outside the element's border box.
	Layer { moves: bool },
	/// Cannot be isolated.
	Other,
}

/// The class of an endless track animating `property`; `spill`: the element
/// paints outside its border box (outline, outer shadow).
const fn class(property: Property, spill: bool) -> Class {
	use Property as P;
	match property {
		P::Color if !spill => Class::Inside,
		p if super::inside_only(p) => Class::Inside,
		P::Opacity => Class::Layer { moves: false },
		P::Color
		| P::Transform
		| P::TransformOrigin
		| P::TransformBox
		| P::Translate
		| P::Rotate
		| P::Scale
		| P::Filter
		| P::BoxShadow
		| P::OutlineColor
		| P::OutlineWidth
		| P::OutlineOffset
		| P::OutlineStyle => Class::Layer { moves: true },
		_ => Class::Other,
	}
}

impl Source {
	/// Classifies running endless CSS tracks, ignoring their sampled values
	/// (other than spill for `color`, which can also tint outer decoration).
	fn css(doc: &Document, node: NodeId) -> Option<Self> {
		let n = doc.nodes.get(node)?;
		if doc.anim.value_slots.get(node).is_some() {
			return None;
		}
		let mut tracks = n.anim.endless_tracks().peekable();
		tracks.peek()?;
		let (mut inside, mut moves, mut other) = (true, false, false);
		for property in tracks {
			let spill = property == Property::Color && Look::of_node(n).spill != 0;
			match class(property, spill) {
				Class::Inside => {},
				Class::Layer { moves: m } => {
					inside = false;
					moves |= m;
				},
				Class::Other => {
					inside = false;
					other = true;
				},
			}
		}
		Some(Self { node, kind: Motion::Css { inside, moves, other } })
	}
}

/// Brings the promoted roots up to date before build `frame` paints.
pub(super) fn sync(doc: &mut Document, frame: u64) {
	if doc.paint.fragments.borrow().is_empty() {
		return;
	}
	let mut p = std::mem::take(&mut doc.paint.promotion);
	let now = doc.now;
	let refused = p.refused.len();
	p.refused.retain(|_, until| *until > now);
	if refused != p.refused.len() {
		p.invalidate();
	}
	// Refuse a root the last build drew without a barrier. One not visited
	// (e.g. the plan culled its enclosing virtual item) can still work.
	let last = frame - 1;
	let promoted = p.promoted.len();
	p.promoted.retain(|&t, _| {
		let ineffective = doc
			.paint
			.fragments
			.get_mut()
			.get(&t)
			.is_some_and(|s| s.barrier.is_none() && s.attempted == last);
		if ineffective {
			p.refused.insert(t, now + REFUSE_MS);
			doc.set_recording(t, Recording::Inline);
			tracing::debug!(?t, "promoted root not drawn as a barrier: refused");
		}
		!ineffective
	});
	if p.promoted.len() != promoted {
		p.invalidate();
	}
	let mut next = std::mem::take(&mut p.next);
	next.clear();
	next.extend(
		doc.anim
			.running()
			.iter()
			.filter_map(|&n| Source::css(doc, n)),
	);
	crate::extension::visit_timed_paint(doc, |node, anchor| {
		next.push(Source { node, kind: Motion::Text { anchor } });
	});
	for &(node, scrollbar) in &doc.paint.timed.0 {
		if scrollbar || doc.nodes.get(node).is_none_or(|n| n.painted.is_none()) {
			continue;
		}
		let timed = p.timed.entry(node).or_default();
		if timed.frame == last {
			continue;
		}
		timed.run = if timed.frame + 1 == last {
			(timed.run + 1).min(TIMED_BUILDS)
		} else {
			1
		};
		timed.frame = last;
		if timed.run == TIMED_BUILDS {
			next.push(Source { node, kind: Motion::Painter });
		}
	}
	p.timed.retain(|_, timed| timed.frame == last);
	if next.is_empty() && p.promoted.is_empty() {
		p.sources.clear();
		p.groups.clear();
		p.stops.clear();
		p.loads.clear();
		p.load_live = false;
		p.due = None;
		p.next = next;
		doc.paint.promotion = p;
		return;
	}
	let key = (doc.layout_revision(doc.root()), doc.extensions.reach());
	let mut changed = p.assessed != Some(key) || p.sources != next;
	if changed {
		let mut groups = std::mem::take(&mut p.groups);
		let mut verdicts = std::mem::take(&mut p.verdicts);
		assess_groups(doc, &p, &next, &mut verdicts, &mut groups);
		p.verdicts = verdicts;
		p.loads
			.retain(|root, _| groups.iter().any(|g| g.root == *root));
		p.groups = groups;
		p.index_groups();
		p.assessed = Some(key);
		std::mem::swap(&mut p.sources, &mut next);
		#[cfg(test)]
		{
			p.assessments += 1;
		}
	}
	p.next = next;
	if !changed
		&& p.due.is_none()
		&& !p.load_live
		&& (doc.paint.dirty_nodes.is_empty() || p.stops.is_empty())
	{
		doc.paint.promotion = p;
		return;
	}
	repainted(doc, &mut p, frame);
	p.load_live = false;
	for g in &p.groups {
		if g.can_promote() {
			let load = p.loads.entry(g.root).or_default();
			let was_loaded = load.loaded;
			let loaded = load.note(g.busy, now);
			changed |= was_loaded != loaded;
			p.load_live |= loaded || load.run != 0;
		} else {
			// Nothing to promote under it: its load starts over when there is.
			p.loads.remove(&g.root);
		}
	}
	// Repeated repaints under a root already too busy to promote only
	// advance its load; they do not change which targets are wanted.
	if changed || p.due.is_some() {
		reconcile(doc, &mut p, now);
	}
	doc.paint.promotion = p;
}

fn reconcile(doc: &mut Document, p: &mut Promotion, now: f64) {
	for g in &p.groups {
		if p.loads.get(&g.root).is_some_and(|load| load.loaded) {
			for &t in &g.targets {
				if p.promoted.remove(&t).is_some() {
					doc.set_recording(t, Recording::Inline);
					let root = g.root;
					tracing::debug!(
						?root,
						?t,
						"the root around it records every build: promotion stopped"
					);
				}
			}
		}
	}
	// Preserve group/target order within each priority, without collecting
	// or sorting candidates that cannot make the cap.
	let mut wanted = SmallVec::<[NodeId; MAX_PROMOTED]>::new();
	let mut fresh = SmallVec::<[NodeId; MAX_PROMOTED]>::new();
	for g in &p.groups {
		if !g.can_promote() || p.loads.get(&g.root).is_some_and(|load| load.loaded) {
			continue;
		}
		for &t in &g.targets {
			let priority = if p.promoted.contains_key(&t) {
				&mut wanted
			} else {
				&mut fresh
			};
			if priority.len() < MAX_PROMOTED {
				priority.push(t);
			}
		}
	}
	wanted.extend(fresh.into_iter().take(MAX_PROMOTED - wanted.len()));
	for &t in &wanted {
		if let Some(pr) = p.promoted.get_mut(&t) {
			pr.idle = None;
		} else if !doc.paint.is_fragment(t) {
			doc.set_recording(t, Recording::Fragment);
			p.promoted.insert(t, Promoted { idle: None });
		}
	}
	let mut due: Option<f64> = None;
	p.promoted.retain(|&t, pr| {
		if wanted.contains(&t) {
			return true;
		}
		let since = *pr.idle.get_or_insert(now);
		if now - since >= DEMOTE_MS || !doc.contains(t) {
			// Ignored for a removed node.
			doc.set_recording(t, Recording::Inline);
			return false;
		}
		due = Some(due.map_or(since + DEMOTE_MS, |d| d.min(since + DEMOTE_MS)));
		true
	});
	p.due = due;
	if let Some(at) = due
		&& !doc.occluded
	{
		doc.wake_at(at);
	}
}

/// Assesses the motion sources and removes targets already isolated by a
/// larger target in the same group. Both operations need the tree, not
/// the current frame's repaint list.
fn assess_groups(
	doc: &Document,
	p: &Promotion,
	sources: &[Source],
	verdicts: &mut Verdicts,
	groups: &mut Vec<Group>,
) {
	groups.clear();
	verdicts.qualified.clear();
	verdicts.targets.clear();
	for &source in sources {
		let Some((root, target)) = assess(doc, p, source, &mut verdicts.qualified) else {
			continue;
		};
		let at = groups
			.iter()
			.position(|g| g.root == root)
			.unwrap_or_else(|| {
				groups.push(Group { root, targets: SmallVec::new(), busy: false });
				groups.len() - 1
			});
		if let Some(t) = target
			&& verdicts.targets.insert(t)
		{
			groups[at].targets.push(t);
		}
	}
	// Every target between another and its enclosing root has that root too.
	for g in groups {
		let root = g.root;
		g.targets.retain(|t| {
			!doc
				.ancestors(*t)
				.take_while(|&a| a != root)
				.any(|a| verdicts.targets.contains(&a))
		});
	}
}

/// Marks the groups for which the last build repainted something the root
/// records that no promotion would isolate. A target stops the walk even
/// in a group that cannot promote, and an enclosing root counts its own
/// repaints but
/// stops the walk to roots above it, even if it isn't itself a barrier.
/// Virtual containers also stop the load walk: remounting an item or
/// streaming into it is not evidence that the region around it remains busy.
fn repainted(doc: &mut Document, p: &mut Promotion, frame: u64) {
	let mut remaining = 0;
	for group in &mut p.groups {
		group.busy = false;
		remaining += usize::from(group.can_promote());
	}
	if remaining == 0 {
		return;
	}
	let stamp = WalkStamp::promotion(frame);
	let fragments = doc.paint.fragments.get_mut();
	for &node in &doc.paint.dirty_nodes {
		let mut at = Some(node);
		while let Some(id) = at {
			let Some(n) = doc.nodes.get_mut(id) else {
				break;
			};
			// Parents and actual fragment barriers can change between builds.
			// Only share overlapping walks within this pass.
			let walked = n.paint.walked.get_mut();
			if *walked == stamp {
				break;
			}
			*walked = stamp;
			if doc.virtuals.contains_key(&id) {
				break;
			}
			match p.stops.get(&id) {
				Some(Stop::Count(group)) => {
					p.groups[*group].busy = true;
					remaining -= 1;
					if remaining == 0 {
						return;
					}
					break;
				},
				Some(Stop::Cutoff) => break,
				None => {},
			}
			if fragments.get(&id).is_some_and(|s| s.barrier.is_some()) {
				break;
			}
			at = n.parent;
		}
	}
}

/// Whether `e` or an ancestor is not rendered, or a strict ancestor skips
/// its contents: nothing of `e` paints.
fn hidden(doc: &Document, e: NodeId) -> bool {
	doc.inclusive_ancestors(e).any(|a| {
		let n = doc.node(a);
		convert::display_none(&n.style.computed)
			|| (a != e && (n.layout.skipped() || visibility::skips(n)))
	})
}

/// What a motion source asks of promotion: its enclosing root and a target
/// that isolates it, or no target when it needs the enclosing root to paint.
/// `None` altogether when it asks nothing of a large enclosing root.
/// `qualified` keeps what [`qualifies`] found for each target.
fn assess(
	doc: &Document,
	p: &Promotion,
	source: Source,
	qualified: &mut HashMap<(NodeId, bool), bool>,
) -> Option<(NodeId, Option<NodeId>)> {
	let Source { node: e, kind } = source;
	if !doc.contains(e) || hidden(doc, e) {
		return None;
	}
	let boxed = |n| doc.node(n).layout.has_box;
	let (target, moves) = match kind {
		Motion::Css { inside, moves, other } => {
			let svg = doc.is_svg_content(e);
			if other && !svg {
				// A change no promotion isolates records the root around it
				// again, whatever else is promoted in it.
				let root = doc
					.ancestors(e)
					.find(|&a| doc.paint.is_fragment(a) && !p.promoted.contains_key(&a))?;
				let r = &doc.node(root).layout;
				return (r.width * r.height > MIN_ROOT_AREA).then_some((root, None));
			}
			let target = if inside && !svg && boxed(e) {
				e
			} else {
				doc.ancestors(e).find(|&a| boxed(a))?
			};
			(target, moves || (!inside && svg))
		},
		Motion::Text { anchor } => (clipping_holder(doc, p, e, anchor)?, true),
		Motion::Painter => (clipping_holder(doc, p, e, e)?, true),
	};
	if doc.paint.is_fragment(target) && !p.promoted.contains_key(&target) {
		return None;
	}
	let root = doc
		.ancestors(target)
		.find(|&a| doc.paint.is_fragment(a) && !p.promoted.contains_key(&a))?;
	let r = &doc.node(root).layout;
	if r.width * r.height <= MIN_ROOT_AREA {
		return None;
	}
	let promotes = !p.refused.contains_key(&target)
		&& *qualified
			.entry((target, moves))
			.or_insert_with(|| qualifies(doc, target, moves));
	Some((root, promotes.then_some(target)))
}

/// Text and painters can move ink on each tick without a style or layout
/// change. Find a shared box that already clips it, or an app root already
/// containing it. The owner and the actual paint anchor may differ.
fn clipping_holder(doc: &Document, p: &Promotion, owner: NodeId, anchor: NodeId) -> Option<NodeId> {
	doc.inclusive_ancestors(owner).find(|&a| {
		let n = doc.node(a);
		n.layout.has_box
			&& (Look::of_node(n).clips_both()
				|| (doc.paint.is_fragment(a) && !p.promoted.contains_key(&a)))
			&& doc.inclusive_ancestors(anchor).any(|b| a == b)
	})
}

/// Whether `t` can be promoted: small, drawn at a plain translation,
/// containing what moves in it, and neither reordering nor blending with
/// what is around it. `moves`: its content may paint outside its border box.
fn qualifies(doc: &Document, t: NodeId, moves: bool) -> bool {
	if t == doc.root() || t == doc.body() {
		return false;
	}
	let n = doc.node(t);
	let (w, h) = (n.layout.width, n.layout.height);
	if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 && w * h <= MAX_PROMOTED_AREA) {
		return false;
	}
	let look = Look::of_node(n);
	if look.layer() || look.transform() || look.extensions != 0 || look.basic_clip() {
		return false;
	}
	let clips = look.clips_both();
	if moves && !clips {
		return false;
	}
	// The subtree's size bounds what measuring its ink costs: nothing under
	// a change this build has yet to take in has its ink cached.
	quiet_subtree(doc, t) && (clips || contains_ink(doc, t, w, h)) && !overlaps_sibling(doc, t)
}

#[cfg(test)]
thread_local! {
	/// Ink measurements of candidates, for tests pinning how often one is.
	static MEASURED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether all `t` paints through its content stays inside its border box of
/// `w` × `h`, give or take [`INK_SLACK`].
fn contains_ink(doc: &Document, t: NodeId, w: f32, h: f32) -> bool {
	#[cfg(test)]
	MEASURED.update(|n| n + 1);
	let ink = emit::inner_ink(doc, t);
	!(ink.x < -INK_SLACK
		|| ink.y < -INK_SLACK
		|| ink.x + ink.w > w + INK_SLACK
		|| ink.y + ink.h > h + INK_SLACK)
}

/// A fragment starts with a transparent backdrop, not the content already
/// painted in the enclosing stacking context. Don't promote subtrees that
/// depend on those pixels or escape their stacking order.
fn quiet_subtree(doc: &Document, t: NodeId) -> bool {
	let mut stack: SmallVec<[NodeId; 16]> = doc.children(t).iter().copied().collect();
	let mut seen = 0;
	while let Some(c) = stack.pop() {
		let cn = doc.node(c);
		if cn.is_text() {
			continue;
		}
		seen += 1;
		if seen > SUBTREE_LIMIT {
			return false;
		}
		let style = &*cn.style.computed;
		if convert::display_none(style) {
			continue;
		}
		let look = Look::of_node(cn);
		if (look.positioned() && look.z_set())
			|| look.blends()
			|| convert::has_filters(style, Property::BackdropFilter)
			|| crate::sense::senses(style)
		{
			return false;
		}
		stack.extend(cn.children.iter().copied());
	}
	true
}

/// Whether an element sibling of `t` (in the same layout space) overlaps its
/// border box: promoting `t` paints it after its in-flow siblings.
fn overlaps_sibling(doc: &Document, t: NodeId) -> bool {
	let Some(parent) = doc.parent(t) else {
		return false;
	};
	let space = layout::layout_parent(doc, t);
	let l = &doc.node(t).layout;
	doc.children(parent).iter().any(|&s| {
		if s == t {
			return false;
		}
		let sn = doc.node(s);
		if sn.is_text() || !sn.layout.has_box || layout::layout_parent(doc, s) != space {
			return false;
		}
		let o = &sn.layout;
		l.x < o.x + o.width && o.x < l.x + l.width && l.y < o.y + o.height && o.y < l.y + l.height
	})
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use smallvec::smallvec;

	use super::{Group, Promotion, repainted};
	use crate::{Document, NodeId, Retention, Tag, css::Property, gfx};

	/// Moving a node between builds must use its new ancestry, and its old
	/// dirty ID must stop counting when the node is removed.
	#[test]
	fn repaint_load_uses_the_current_tree() {
		let mut doc = Document::new();
		let [outer, other, target, other_target, failed, dirty] =
			std::array::from_fn(|_| doc.create(Tag::Div));
		doc.append(doc.body(), outer);
		doc.append(doc.body(), other);
		doc.append(outer, target);
		doc.append(outer, failed);
		doc.append(other, other_target);
		doc.append(target, dirty);
		let mut p = Promotion {
			groups: vec![
				Group { root: outer, targets: smallvec![target], busy: false },
				Group { root: other, targets: smallvec![other_target], busy: false },
				Group { root: failed, targets: smallvec![], busy: false },
			],
			..Promotion::default()
		};
		p.index_groups();
		doc.paint.dirty_nodes = vec![dirty, failed];
		repainted(&mut doc, &mut p, 1);
		assert!(
			p.groups.iter().all(|g| !g.busy),
			"a target and a root with nothing to promote both stop the walk"
		);

		doc.append(other, dirty);
		repainted(&mut doc, &mut p, 2);
		assert!(p.groups[1].busy, "the repaint now counts for the new parent");
		assert!(!p.groups[0].busy);
		doc.remove(dirty);
		repainted(&mut doc, &mut p, 3);
		assert!(p.groups.iter().all(|g| !g.busy), "the old dirty ID no longer counts");
	}

	/// Viewport and virtual item work repaint but do not penalize the pane,
	/// even when both happen in one build. Real changes to the pane still do.
	#[test]
	fn scrolling_and_virtual_items_do_not_count_toward_pane_load() {
		let mut doc = Document::new();
		let [pane, target, list, row] = std::array::from_fn(|_| doc.create(Tag::Div));
		doc.append(doc.body(), pane);
		doc.append(pane, target);
		doc.append(pane, list);
		doc.set_uniform_items(list, crate::ItemSelection::Mount, 100, 24.0);
		doc.append(list, row);
		doc.set_mounted_items(list, 0, &[row]);
		super::super::invalidate(&mut doc, 1);

		let mut p = Promotion {
			groups: vec![Group { root: pane, targets: smallvec![target], busy: false }],
			..Promotion::default()
		};
		p.index_groups();
		doc.flag_scroll_paint(pane);
		doc.mark_paint(row);
		assert!(super::super::invalidate(&mut doc, 2), "the viewport must still repaint");
		repainted(&mut doc, &mut p, 3);
		assert!(!p.groups[0].busy);

		for (frame, scroll_first) in [(3, true), (4, false)] {
			if scroll_first {
				doc.flag_scroll_paint(pane);
			}
			doc.mark_paint(pane);
			if !scroll_first {
				doc.flag_scroll_paint(pane);
			}
			super::super::invalidate(&mut doc, frame);
			repainted(&mut doc, &mut p, frame + 1);
			assert!(p.groups[0].busy, "scroll must not hide a change to the pane");
		}
	}

	/// A pane at `(10, 20)` of 400×300 px holding ten text rows and a holder
	/// after them; returns the pane and the holder. `extra` is more CSS.
	/// Value slots are off: they take opacity and transform effects, which
	/// promotion serves only where a slot cannot.
	fn page(doc: &mut Document, extra: &str) -> [NodeId; 2] {
		doc.anim.value_slots.off = true;
		let css = format!(
			"body{{margin:0;font:14px/20px sans-serif}}
			.pane{{position:absolute;left:10px;top:20px;width:400px;height:300px;overflow:hidden;
				background:#eee}}
			.glint{{width:80px;height:16px;
				background:linear-gradient(90deg,#000,#fff,#000);background-size:200% 100%}}
			.on{{animation:sweep 1s linear infinite}}
			@keyframes sweep{{from{{background-position:100% 0}}to{{background-position:0% 0}}}}
			{extra}"
		);
		let errors = doc.add_sheet("t.css", &css);
		assert!(errors.is_empty(), "{errors:?}");
		doc.set_viewport(600.0, 400.0, 2.0);
		let body = doc.body();
		let pane = doc.create(Tag::Div);
		doc.add_class(pane, "pane");
		doc.append(body, pane);
		for i in 0..10 {
			let row = doc.create(Tag::Div);
			doc.append_text(row, &format!("row {i}"));
			doc.append(pane, row);
		}
		let holder = doc.create(Tag::Div);
		doc.append(pane, holder);
		[pane, holder]
	}

	/// A glint `holder` appended to `pane`.
	fn glint(doc: &mut Document, pane: NodeId) -> NodeId {
		let g = doc.create(Tag::Div);
		doc.add_class(g, "glint");
		doc.add_class(g, "on");
		doc.append(pane, g);
		g
	}

	/// Builds the document's scene at `t` ms; the fragments recorded and
	/// reused.
	fn paint(
		doc: &mut Document,
		gpu: &gfx::Gpu,
		renderer: &mut gfx::Renderer,
		t: f64,
	) -> (u32, u32) {
		doc.update(t);
		doc.scene(gpu, renderer);
		let c = std::mem::take(&mut doc.paint_counts);
		(c.recorded, c.reused)
	}

	/// The fragment roots of `doc`, sorted.
	fn roots(doc: &Document) -> Vec<NodeId> {
		let mut roots: Vec<NodeId> = doc.fragment_roots().iter().map(|r| r.0).collect();
		roots.sort_unstable();
		roots
	}

	/// The sorted `nodes`.
	fn sorted<const N: usize>(mut nodes: [NodeId; N]) -> Vec<NodeId> {
		nodes.sort_unstable();
		nodes.to_vec()
	}

	/// An endless paint-only effect inside a retained root promotes its
	/// element, so each tick records it alone and keeps the pane's recording.
	#[test]
	fn an_endless_glint_inside_a_root_records_alone() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, "");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		assert_eq!(paint(&mut doc, &gpu, &mut renderer, 0.0), (2, 0));
		assert_eq!(roots(&doc), sorted([pane, holder]));
		let kept = doc.fragment(pane).expect("the pane records");
		for t in [16.0, 32.0, 48.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 1), "at {t} ms");
			let now = doc.fragment(pane).expect("still recorded");
			assert!(Arc::ptr_eq(&kept, &now), "the pane's recording is kept at {t} ms");
		}
	}

	/// Several endless effects in one pane each record alone on a tick; the
	/// pane's recording is kept.
	#[test]
	fn several_endless_glints_in_one_root_record_only_themselves() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, "");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		let others = [glint(&mut doc, pane), glint(&mut doc, pane)];
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		assert_eq!(roots(&doc), sorted([pane, holder, others[0], others[1]]));
		let kept = doc.fragment(pane).expect("the pane records");
		for t in [16.0, 32.0, 48.0, 64.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (3, 1), "at {t} ms");
			let now = doc.fragment(pane).expect("still recorded");
			assert!(Arc::ptr_eq(&kept, &now), "the pane's recording is kept at {t} ms");
		}
	}

	#[test]
	fn an_unisolated_blending_child_keeps_its_glint_in_the_paint_group() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		for blend in ["normal", "soft-light"] {
			let mut doc = Document::new();
			let [pane, holder] = page(
				&mut doc,
				&format!(
					".group{{isolation:isolate}}.ink{{width:8px;height:8px;background:#48a;\
					 mix-blend-mode:{blend}}}",
				),
			);
			doc.set_retention(pane, Retention::FRAGMENT);
			let group = doc.create(Tag::Div);
			doc.add_class(group, "group");
			doc.append(pane, group);
			doc.append(group, holder);
			doc.add_class(holder, "glint");
			doc.add_class(holder, "on");
			let ink = doc.create(Tag::Div);
			doc.add_class(ink, "ink");
			doc.append(holder, ink);

			paint(&mut doc, &gpu, &mut renderer, 0.0);
			assert_eq!(roots(&doc).contains(&holder), blend == "normal");
		}
	}

	/// Effects sharing a box check it once, and a box with too much under it
	/// is refused before its ink is measured. Checking it again for each
	/// effect froze the window once a box held thousands.
	#[test]
	fn effects_sharing_a_box_measure_it_once() {
		// Lit words (inline, so their box is the holder's) beside plain cells.
		for (cells, measured) in [(4, 1), (super::SUBTREE_LIMIT, 0)] {
			let mut doc = Document::new();
			let [pane, holder] =
				page(&mut doc, ".holder{width:380px;height:90px}.cell{display:inline-block}");
			doc.set_retention(pane, Retention::FRAGMENT);
			doc.add_class(holder, "holder");
			for i in 0..cells + 24 {
				let word = doc.create(Tag::Span);
				doc.add_class(word, if i < cells { "cell" } else { "on" });
				doc.append_text(word, "a ");
				doc.append(holder, word);
			}
			doc.update(0.0);
			super::MEASURED.set(0);
			super::sync(&mut doc, 1);
			assert_eq!(super::MEASURED.get(), measured, "{cells} cells");
			assert_eq!(doc.paint.is_fragment(holder), measured == 1, "{cells} cells");
		}
	}

	/// An authored change can invalidate the assessment even if it did not
	/// change the running effects or any box size.
	#[test]
	fn promotion_reuses_assessments_across_background_ticks() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut doc = Document::new();
		let mut renderer = gfx::Renderer::new(&gpu);
		let [pane, holder] = page(&mut doc, ".muted{background:#aaa}");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		paint(&mut doc, &gpu, &mut renderer, 16.0);
		let assessed = doc.paint.promotion.assessments;
		for t in [32.0, 48.0, 64.0, 80.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 1));
			assert_eq!(doc.paint.promotion.assessments, assessed);
		}
		let sibling = doc.children(pane)[0];
		doc.add_class(sibling, "muted");
		paint(&mut doc, &gpu, &mut renderer, 96.0);
		assert_eq!(doc.paint.promotion.assessments, assessed + 1);
	}

	#[test]
	fn a_continuous_clipped_painter_promotes_after_three_builds() {
		struct Ticker;
		impl crate::Painted for Ticker {
			fn paint(&mut self, cx: &mut crate::PaintCx<'_>) {
				cx.request_frame();
			}
		}
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut doc = Document::new();
		let mut renderer = gfx::Renderer::new(&gpu);
		let [pane, holder] = page(&mut doc, ".ticker{width:40px;height:10px;overflow:hidden}");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "ticker");
		doc.set_painted(holder, Ticker);
		for t in [0.0, 16.0, 32.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 0));
			assert_eq!(roots(&doc), vec![pane]);
		}
		assert_eq!(paint(&mut doc, &gpu, &mut renderer, 48.0), (2, 0));
		let kept = doc.fragment(pane).expect("the pane was recorded");
		assert_eq!(paint(&mut doc, &gpu, &mut renderer, 64.0), (1, 1));
		assert!(Arc::ptr_eq(&kept, &doc.fragment(pane).expect("still recorded")));
	}

	/// A promoted element stays one for a second after its effect stops,
	/// then demotes at the document's wake; an app's own retention is never
	/// undone.
	#[test]
	fn a_promoted_glint_demotes_a_second_after_it_stops() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, "");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		paint(&mut doc, &gpu, &mut renderer, 16.0);
		paint(&mut doc, &gpu, &mut renderer, 32.0);
		doc.remove_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 100.0);
		assert!(roots(&doc).contains(&holder), "kept while it may start again");
		doc.add_class(holder, "on");
		let (_, reused) = paint(&mut doc, &gpu, &mut renderer, 500.0);
		assert_eq!(reused, 1, "the pane is not recorded again");
		doc.remove_class(holder, "on");
		let (_, reused) = paint(&mut doc, &gpu, &mut renderer, 600.0);
		assert_eq!(reused, 1, "the pane is not recorded again");
		doc.update(1650.0);
		assert!(doc.needs_paint(), "the demotion's wake");
		doc.scene(&gpu, &mut renderer);
		let c = std::mem::take(&mut doc.paint_counts);
		assert!(!roots(&doc).contains(&holder), "demoted");
		assert_eq!((c.recorded, c.reused), (1, 0), "the pane records without it");
		// The app claims it.
		doc.add_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 1700.0);
		paint(&mut doc, &gpu, &mut renderer, 1716.0);
		assert!(roots(&doc).contains(&holder), "promoted again");
		doc.set_retention(holder, Retention::FRAGMENT);
		doc.remove_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 1800.0);
		paint(&mut doc, &gpu, &mut renderer, 3800.0);
		assert!(roots(&doc).contains(&holder), "the app's root stays");
	}

	/// Opacity promotes the box holding the element, whose recording then
	/// holds the element's layer.
	#[test]
	fn opacity_promotes_the_box_holding_it() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, wrap] = page(
			&mut doc,
			".wrap{width:24px;height:24px;display:flex}
			.dot{width:10px;height:10px;background:#000}
			.pulse{animation:p 1s linear infinite}
			@keyframes p{from{opacity:1}to{opacity:.2}}",
		);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(wrap, "wrap");
		let dot = doc.create(Tag::Div);
		doc.add_class(dot, "dot");
		doc.add_class(dot, "pulse");
		doc.append(wrap, dot);
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		assert_eq!(roots(&doc), sorted([pane, wrap]));
		let kept = doc.fragment(pane).expect("the pane records");
		for t in [16.0, 32.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 1), "at {t} ms");
			let now = doc.fragment(pane).expect("still recorded");
			assert!(Arc::ptr_eq(&kept, &now), "the pane's recording is kept at {t} ms");
		}
	}

	/// Motion beyond the border box promotes a clipping holder only.
	#[test]
	fn motion_needs_a_clipping_holder() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, wrap] = page(
			&mut doc,
			".wrap{width:24px;height:24px;display:flex}
			.clip{overflow:hidden}
			.dot{width:10px;height:10px;background:#000;animation:s 1s linear infinite}
			@keyframes s{to{transform:rotate(1turn)}}",
		);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(wrap, "wrap");
		let dot = doc.create(Tag::Div);
		doc.add_class(dot, "dot");
		doc.append(wrap, dot);
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		assert_eq!(roots(&doc), vec![pane]);
		for t in [16.0, 32.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 0), "at {t} ms");
		}
		doc.add_class(wrap, "clip");
		paint(&mut doc, &gpu, &mut renderer, 48.0);
		paint(&mut doc, &gpu, &mut renderer, 64.0);
		assert!(roots(&doc).contains(&wrap), "the clipping holder is promoted");
		for t in [80.0, 96.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 1), "at {t} ms");
		}
	}

	/// An effect that cannot be isolated keeps its root recording each tick,
	/// so promotion beside it stops; too many effects or no large root
	/// around them promote nothing.
	#[test]
	fn promotion_needs_a_calm_large_root_and_few_effects() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let extra = ".wide{width:10px;height:10px;animation:w 1s linear infinite}
			@keyframes w{to{width:50px}}
			.small{width:120px;height:100px}";
		// (a) A layout effect beside the glint.
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, extra);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		let wide = doc.create(Tag::Div);
		doc.add_class(wide, "wide");
		doc.append(pane, wide);
		for i in 0..8 {
			paint(&mut doc, &gpu, &mut renderer, f64::from(i) * 16.0);
		}
		assert_eq!(roots(&doc), vec![pane], "a layout effect keeps its root busy");
		for t in [128.0, 144.0] {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 0), "at {t} ms");
		}
		// (b) More glints than a root takes.
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, extra);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		for _ in 0..4 {
			glint(&mut doc, pane);
		}
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		paint(&mut doc, &gpu, &mut renderer, 16.0);
		assert_eq!(roots(&doc), vec![pane], "five glints are too many");
		// (c) No root around it.
		let mut doc = Document::new();
		let [_, holder] = page(&mut doc, extra);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		paint(&mut doc, &gpu, &mut renderer, 16.0);
		assert!(doc.fragment_roots().is_empty(), "the top level is thin already");
		// (d) A small root records cheaply.
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, extra);
		doc.add_class(pane, "small");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		paint(&mut doc, &gpu, &mut renderer, 16.0);
		assert_eq!(roots(&doc), vec![pane], "a small root promotes nothing");
	}

	/// An effect no promotion isolates that moves now and then (a hop every
	/// two seconds) stops promotion beside it only around its hops: between
	/// them the glint records alone and the pane's recording is kept.
	#[test]
	fn an_occasional_unisolated_effect_leaves_promotion_beside_it() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, holder] = page(
			&mut doc,
			".hop{width:10px;height:10px;background:#000;animation:h 2000ms linear infinite}
			@keyframes h{0%,80%,100%{margin-left:0}90%{margin-left:6px}}",
		);
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		let hop = doc.create(Tag::Div);
		doc.add_class(hop, "hop");
		doc.append(pane, hop);
		let mut t = 0.0;
		// Through a hop and the calm after it.
		while t < 2_600.0 {
			paint(&mut doc, &gpu, &mut renderer, t);
			t += 16.0;
		}
		assert_eq!(roots(&doc), sorted([pane, holder]), "promoted between hops");
		let kept = doc.fragment(pane).expect("the pane records");
		for _ in 0..4 {
			assert_eq!(paint(&mut doc, &gpu, &mut renderer, t), (1, 1), "at {t} ms");
			assert!(Arc::ptr_eq(&kept, &doc.fragment(pane).expect("recorded")), "at {t} ms");
			t += 16.0;
		}
	}

	/// While something else in the pane repaints build after build, the
	/// pane records anyway and the glint's promotion stops; once only the
	/// glint repaints for a while it is promoted again and records alone.
	#[test]
	fn promotion_stops_while_the_root_records_anyway() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, holder] = page(&mut doc, "");
		doc.set_retention(pane, Retention::FRAGMENT);
		doc.add_class(holder, "glint");
		doc.add_class(holder, "on");
		let row = doc.children(pane)[0];
		paint(&mut doc, &gpu, &mut renderer, 0.0);
		assert_eq!(roots(&doc), sorted([pane, holder]));
		let mut t = 0.0;
		let mut counts = (0, 0);
		for i in 0..8 {
			t += 16.0;
			let color = if i % 2 == 0 { "#f00" } else { "#00f" };
			doc.style(row).text(Property::BackgroundColor, color);
			counts = paint(&mut doc, &gpu, &mut renderer, t);
		}
		assert_eq!(roots(&doc), vec![pane], "the busy pane holds no promoted root");
		assert_eq!(counts, (1, 0), "the pane records the glint with the row");
		for _ in 0..4 {
			t += 16.0;
			paint(&mut doc, &gpu, &mut renderer, t);
		}
		assert_eq!(roots(&doc), vec![pane], "not at once: the pane may get busy again");
		for _ in 0..40 {
			t += 16.0;
			paint(&mut doc, &gpu, &mut renderer, t);
		}
		assert_eq!(roots(&doc), sorted([pane, holder]), "promoted again in the calm pane");
		assert_eq!(paint(&mut doc, &gpu, &mut renderer, t + 16.0), (1, 1), "it records alone");
	}

	/// An element under a layer rastered at another scale than the device's
	/// paints inline, so its promotion is refused for a while.
	#[test]
	fn a_scaled_layer_refuses_promotion() {
		let Ok(gpu) = gfx::Gpu::new() else {
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let [pane, _] = page(&mut doc, ".zoom{transform:scale(3);transform-origin:0 0}");
		doc.set_retention(pane, Retention::FRAGMENT);
		let zoom = doc.create(Tag::Div);
		doc.add_class(zoom, "zoom");
		doc.append(pane, zoom);
		let holder = glint(&mut doc, zoom);
		for t in [0.0, 16.0, 32.0] {
			paint(&mut doc, &gpu, &mut renderer, t);
		}
		assert!(!roots(&doc).contains(&holder), "refused");
		for t in [1000.0, 3000.0, 4500.0] {
			paint(&mut doc, &gpu, &mut renderer, t);
			assert!(!roots(&doc).contains(&holder), "still refused at {t} ms");
		}
	}
}

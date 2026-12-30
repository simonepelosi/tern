//! Animation: CSS transitions (Blink semantics), CSS `@keyframes` animations
//! and WAAPI-style `animate()` on a document timeline in ms.
//!
//! Every running effect samples to per-property values that form the node's
//! animation overlay ([`NodeAnim`]); the style stage applies the overlay on top
//! of the cascaded base style. Transitions start from [`style_changed`], which
//! the style stage calls with the old and new base styles of a restyled
//! element.
//!
//! Effects composite in this order (later wins): transitions, CSS animations
//! (by `animation-name` position), WAAPI animations (by creation). Keyframe
//! effects keep one track per longhand, so sampling a track is a binary search
//! over its keyframes, which keeps long pre-sampled spring keyframe lists
//! cheap.
//!
//! The engine paces frames, so stylesheets author smooth easings: an effect
//! whose values hold still (a delay, a flat keyframe stretch, a `steps()`
//! plateau) wakes the document at its next change instead of every frame,
//! and the [`FramePolicy`] samples endless effects, and finite ones while the
//! user gives no input, on its pace's grid: repaint-only ones (opacity,
//! colors, shadows, filters) at a slower rate than motion, both slower while
//! the machine saves power. Finite effects answering input run at the
//! display's rate.
//!
//! Under reduced motion ([`Document::reduced_motion`]) motion is gentler,
//! never gone, with no per-sheet rules needed:
//! - a CSS transition of a travel property (`transform`, `translate`, `scale`,
//!   `rotate`, the insets, sizes and their limits, margins, paddings,
//!   `flex-basis`, gaps, grid track lists, `clip-path`, `background-position`,
//!   a stroke's dashes, `-stencil-shape`: `effect::travel`) does not start: the
//!   new value applies at once;
//! - a `@keyframes` or [`Document::animate`] effect holds each travel track on
//!   the keyframe it rests on (where a finite one ends, where an endless one
//!   starts);
//! - everything else (opacity, colors, filters and `backdrop-filter`, shadows,
//!   custom properties) still animates, a finite run capped at 150 ms (endless
//!   ones keep their pace), and springs lose their bounce.
//!
//! Scroll-driven animations (`animation-timeline` other than `auto`) follow
//! the user's own scrolling and are left as they are, and so are
//! [`Document::animate_exact`] animations, whose callers chose their
//! reduced form themselves. Effects already running when the setting turns
//! on finish as they started; CSS ones take the reduced form at their next
//! style change.
//!
//! Every effect, whatever started it, has an [`AnimId`]:
//! [`Document::animations`] lists them and the `anim_*` controls
//! ([`Document::anim_pause`], [`Document::anim_control_all`]…) take any of
//! them.
//!
//! CSS transitions and `@keyframes` animations that end or are canceled are
//! recorded for `transitionend`, `transitioncancel`, `animationend` and
//! `animationcancel` handlers ([`crate::EventKind::TransitionEnd`]…), only
//! while some handler listens for that kind; the next delivery of queued
//! events dispatches them. As in browsers, an effect that never runs (no
//! change, a zero duration, motion a `prefers-reduced-motion` rule turns
//! off) fires nothing.

mod effect;
mod events;
mod inspect;
mod keyframes;
mod pending;
pub(crate) mod scroll_timeline;
pub(crate) mod slots;
#[cfg(test)]
mod tests;
mod timing;
mod transition;
mod waapi;

use std::{rc::Rc, time::Duration};

use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};
use stencil_math::DVec2;

pub(crate) use self::events::Motion;
#[cfg(feature = "inspect")]
pub use self::inspect::{AnimInfo, AnimKind};
use self::{
	effect::{Effect, Kind},
	pending::Pending,
};
pub use self::{
	inspect::AnimControl,
	timing::{Direction, Fill, Timing},
};
use crate::{
	ComputedStyle, Document, NodeId, Nodes,
	css::{self, Keyword, Property, Value},
	style::SheetKeyframes,
};

/// How a document paces its animation frames ([`Document::set_frame_policy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePolicy {
	/// The beat, of document time, that endless animations step on.
	///
	/// Endless CSS animations start on a multiple of it (their start moves
	/// back to the beat at most this far), so the plateaus of every animation
	/// whose step lengths, keyframe offsets and delays are multiples of it
	/// end on the same frames instead of each waking the document on its
	/// own. Painters that
	/// step on their own clock ([`crate::PaintCx::request_frame_at`]) step on
	/// it too ([`Self::beat_floor`]). `None` (or zero) starts each at its own
	/// time.
	pub beat:        Option<Duration>,
	/// How often endless animations (CSS and [`Document::animate`]) sample:
	/// each at the rate its [`Pace`] gives its [`AnimClass`], on that rate's
	/// grid of document time, holding still (no frame) in between. Finite
	/// animations and transitions do too while the user gives no input
	/// ([`Self::interacting`]), except for
	/// [`Document::set_display_rate_animations`]. Otherwise they sample every
	/// frame. Painters that wake on their own clock
	/// ([`crate::PaintCx::request_frame_at`]) wake on the motion grid. Changing
	/// it re-paces running animations at their next sample without restarting
	/// them. Drivers set it every frame ([`Pace::of`]); the default is
	/// [`Pace::Full`].
	pub pace:        Pace,
	/// The user gave input moments ago (drivers hold it for a second): finite
	/// animations and transitions, and the motion of element extensions
	/// (glyph morphs, follow, screen transitions), which often answer that
	/// input, run every frame instead of on the pace's grid
	/// ([`Document::animating`]).
	pub interacting: bool,
	/// The most often anything samples (Hz, dividing 60), from the window's
	/// frame cap; `None`: no cap.
	pub max_hz:      Option<u16>,
}

/// Every rate divides 60 Hz, so the grids nest: a slower grid's ticks are
/// ticks of every faster one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
	/// Every frame, at the display's rate: a stopped timeline (`freeze-anims`,
	/// `motion-at`) shows exactly the time it was put at.
	Full,
	/// Motion at 60 Hz, repaints at 30 Hz: windows and headless sessions.
	Ambient,
	/// The machine saves power: motion at 30 Hz, repaints at 15 Hz.
	Saving,
}

/// What an effect animates, which sets the rate its [`Pace`] samples it at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimClass {
	/// Something moves or resizes (transforms, layout properties).
	Motion,
	/// Every property only repaints in place (`effect::repaint_only`).
	Repaint,
}

impl Pace {
	/// A driver's pace: [`Self::Full`] while its timeline stands still,
	/// [`Self::Saving`] while the machine saves power, else [`Self::Ambient`].
	pub const fn of(saving: bool, frozen: bool) -> Self {
		if frozen {
			Self::Full
		} else if saving {
			Self::Saving
		} else {
			Self::Ambient
		}
	}

	/// The rate (Hz) endless effects of `class` sample at; `None`: every frame.
	pub const fn hz(self, class: AnimClass) -> Option<f64> {
		match (self, class) {
			(Self::Full, _) => None,
			(Self::Ambient, AnimClass::Motion) => Some(60.0),
			(Self::Ambient, AnimClass::Repaint) | (Self::Saving, AnimClass::Motion) => Some(30.0),
			(Self::Saving, AnimClass::Repaint) => Some(15.0),
		}
	}
}

/// Tick `k` of the `hz` grid of document time, as `k × 1000 / hz`: for rates
/// dividing 60 Hz a tick of a slower grid equals the same instant of a faster
/// one bit for bit (the product is exact, the division rounds once).
fn grid_tick(k: f64, hz: f64) -> f64 {
	k * 1000.0 / hz
}

/// The latest tick of the `hz` grid at or before `ms` (one [`DUE_SLACK_MS`]
/// ahead counts as reached).
pub(crate) fn grid_floor(ms: f64, hz: f64) -> f64 {
	grid_tick(((ms + DUE_SLACK_MS) * hz / 1000.0).floor(), hz)
}

/// The first tick of the `hz` grid at or after `ms` (one [`DUE_SLACK_MS`]
/// short counts).
pub(crate) fn grid_ceil(ms: f64, hz: f64) -> f64 {
	grid_tick(((ms - DUE_SLACK_MS) * hz / 1000.0).ceil(), hz)
}

/// The first tick of the `hz` grid (document time, `hz` dividing 60) after
/// `ms`: when something sampled on that grid next changes.
///
/// Apps that animate on their own clock wake then
/// ([`crate::Document::wake_at`]) to draw on the frames the document's paced
/// animations draw on.
pub fn grid_after(ms: f64, hz: f64) -> f64 {
	grid_tick(((ms + DUE_SLACK_MS) * hz / 1000.0).floor() + 1.0, hz)
}

/// The largest divisor of 60 Hz at or below `fps`; `None` from 60 up or at
/// zero.
pub const fn grid_cap(fps: u32) -> Option<u16> {
	match fps {
		0 | 60.. => None,
		30..=59 => Some(30),
		20..=29 => Some(20),
		15..=19 => Some(15),
		12..=14 => Some(12),
		10..=11 => Some(10),
		6..=9 => Some(6),
		5 => Some(5),
		4 => Some(4),
		3 => Some(3),
		2 => Some(2),
		1 => Some(1),
	}
}

impl Default for FramePolicy {
	/// A 50 ms beat, every animation sampled every frame.
	fn default() -> Self {
		Self {
			beat:        Some(Duration::from_millis(50)),
			pace:        Pace::Full,
			interacting: false,
			max_hz:      None,
		}
	}
}

impl FramePolicy {
	/// The pace's sampling rate for `class`, lowered to [`Self::max_hz`];
	/// `None`: every frame.
	pub fn hz(self, class: AnimClass) -> Option<f64> {
		self
			.pace
			.hz(class)
			.map(|hz| self.max_hz.map_or(hz, |max| hz.min(f64::from(max))))
	}

	/// The first tick after `ms` on which effects of `class` sample under
	/// this policy; `None` under [`Pace::Full`].
	pub fn next_tick(self, class: AnimClass, ms: f64) -> Option<f64> {
		self.hz(class).map(|hz| grid_after(ms, hz))
	}

	/// The latest beat at or before `ms` (document time); `ms` itself without
	/// a beat.
	pub fn beat_floor(self, ms: f64) -> f64 {
		self.beat_ms().map_or(ms, |beat| (ms / beat).floor() * beat)
	}

	/// The beat in ms, `None` without one (or a zero one).
	fn beat_ms(self) -> Option<f64> {
		self
			.beat
			.map(|beat| beat.as_secs_f64() * 1000.0)
			.filter(|&beat| beat > 0.0)
	}
}

/// How soon, ms, a node's next change counts as due at a frame: changes on
/// the same beat that floating point puts a hair apart land on one frame
/// instead of two. Half of how far past a jump its frame samples
/// (`effect::PAST_JUMP_MS`), so an early refresh still shows the new step.
const DUE_SLACK_MS: f64 = effect::PAST_JUMP_MS / 2.0;

/// How long new motion in a capped subtree ([`Document::set_motion_cap`])
/// runs as if uncapped before the cap paces it: a transition, a short
/// animation or the first seconds of a loop play smoothly; only motion that
/// keeps going is slowed.
pub const MOTION_CAP_GRACE_MS: f64 = 3000.0;

/// Handle to an effect: an animation started with [`Document::animate`], or
/// a CSS transition or animation ([`Document::animations`]).
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnimId(u64);

/// Play state of an effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnimPlayState {
	/// Advancing with the timeline (including its delay).
	Running,
	/// Paused by [`Document::anim_pause`].
	Paused,
	/// Past its end, holding its fill value.
	Finished,
}

/// One programmatic keyframe for [`Document::animate`]. Typed values move
/// directly into the animation's tracks; only authored CSS needs parsing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Keyframe {
	/// Offset in `0..=1`; `None` spaces keyframes evenly.
	pub offset: Option<f32>,
	/// Easing of the segment from this keyframe to the next (default linear).
	pub easing: Option<css::TimingFunction>,
	/// Declarations in source order. A single-property frame needs no heap
	/// buffer.
	pub props:  SmallVec<[css::Declaration; 1]>,
}

impl Keyframe {
	/// An empty frame at an evenly spaced offset with linear easing.
	pub fn new() -> Self {
		Self::default()
	}

	/// Places the keyframe at `offset` in `0..=1`.
	#[must_use]
	pub const fn at(mut self, offset: f32) -> Self {
		self.offset = Some(offset);
		self
	}

	/// Easing of the segment from this keyframe to the next.
	#[must_use]
	pub const fn ease(mut self, easing: css::TimingFunction) -> Self {
		self.easing = Some(easing);
		self
	}

	/// Sets a typed longhand with the same units as [`crate::Style::set`].
	#[must_use]
	pub fn set(mut self, property: Property, value: impl Into<Value>) -> Self {
		if let Some(decl) = crate::style::typed_declaration(property, value.into()) {
			self.props.push(decl);
		}
		self
	}

	/// Animates the same circular radius on all four corners.
	#[must_use]
	pub fn radius(mut self, radius: impl Into<css::Length>) -> Self {
		let radius = radius.into();
		for &corner in Property::BorderRadius.longhands() {
			self = self.set(corner, Value::Radius(radius.clone(), radius.clone()));
		}
		self
	}

	/// Samples a theme-dependent value when the keyframes are installed.
	#[must_use]
	pub fn bind(mut self, property: Property, binding: impl css::Binding) -> Self {
		self.props.push(css::Declaration::bound(property, binding));
		self
	}

	/// Adds an authored CSS value, including shorthands. Invalid or important
	/// declarations are ignored. Variables resolve against the animated node.
	#[must_use]
	pub fn text(mut self, property: Property, text: &str) -> Self {
		if let Ok(declarations) = css::parse_inline_value(property, text) {
			self
				.props
				.extend(declarations.into_iter().filter(|d| !d.important));
		}
		self
	}
}

/// What a hidden boundary can defer, derived while sampling the effects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Parking {
	#[default]
	None,
	Unstarted,
	Running,
}

/// Playback state between the first effect attaching and the last leaving.
#[derive(Clone, Debug, Default)]
struct Play {
	/// Effects in composite order.
	effects: Vec<Effect>,
	/// Sampled values by property (sorted), applied over the base style.
	overlay: Vec<(Property, Value)>,
	/// Timeline times `[from, until)` over which its last [`refresh`] found
	/// every running effect holding still: [`tick`] skips it in between.
	still:   DVec2,
}

/// Per-node running transitions and animations plus the current overlay.
#[derive(Clone, Debug, Default)]
pub struct NodeAnim {
	/// Effects, overlay and hold-still window. An idle node costs a pointer,
	/// and no pass that only might write allocates.
	play:          Option<Box<Play>>,
	/// Listed in [`AnimState::running`].
	queued:        bool,
	/// Listed in [`AnimState::effect_nodes`].
	indexed:       bool,
	/// Running CSS effects may park, or CSS effects need their first reveal.
	parking:       Parking,
	/// CSS may retarget tracks without changing their effect ids.
	tracks_epoch:  u64,
	/// CSS animations configured while unrendered, awaiting reveal.
	pending_css:   bool,
	/// The element did not render at its last style change (`display: none`
	/// on it or an ancestor).
	hidden:        bool,
	/// The element was disconnected since its last style: its next style
	/// change has no before-change style (no transitions).
	fresh:         bool,
	/// This element's own requested motion cap, and the lowest cap through
	/// its ancestors (zero means uncapped). The latter is propagated on
	/// changes, so sampling never needs to walk the tree.
	motion_cap:    u16,
	effective_cap: u16,
	/// The scroll cache tracks at least one active scroll-driven effect.
	linked:        bool,
	/// Listed in [`AnimState::named`]: the element names scroll timelines
	/// (`scroll-timeline-name`).
	named:         bool,
}

impl NodeAnim {
	/// Samples each running effect at its own local time, as a document
	/// seek would, without finishing it or releasing its tracks. Paused and
	/// finished effects retain their held values.
	pub fn sample_seek(
		&self,
		base: &ComputedStyle,
		now: f64,
		ms: f64,
		out: &mut Vec<(Property, Value)>,
	) {
		out.clear();
		effect::sample_seek(self.effects(), base, now, ms, out);
	}

	/// The longhands its running endless effects animate (CSS
	/// `animation-iteration-count: infinite`, WAAPI `Infinity`), repeats
	/// included.
	pub(crate) fn endless_tracks(&self) -> impl Iterator<Item = Property> + '_ {
		self
			.effects()
			.iter()
			.filter(|e| e.running() && e.timing.iterations.is_infinite())
			.flat_map(|e| e.tracks.iter().map(|t| t.property))
	}

	/// The highest-priority running input for a property, including its
	/// delay. A filling effect alone is not a moving input.
	pub fn running_source(&self, property: Property) -> Option<u64> {
		self.effects().iter().rev().find_map(|effect| {
			(effect.running()
				&& effect
					.tracks
					.binary_search_by_key(&property, |track| track.property)
					.is_ok())
			.then_some(effect.id)
		})
	}

	/// The animated values applied over the base style, sorted by property.
	pub fn overlay(&self) -> &[(Property, Value)] {
		match &self.play {
			Some(play) => &play.overlay,
			None => &[],
		}
	}

	/// Whether an effect currently overrides `property`.
	pub fn animates(&self, property: Property) -> bool {
		self
			.overlay()
			.binary_search_by_key(&property, |(p, _)| *p)
			.is_ok()
	}

	/// Whether any transition or animation is attached (running, paused or
	/// filling).
	pub const fn is_empty(&self) -> bool {
		match &self.play {
			Some(play) => play.effects.is_empty(),
			None => true,
		}
	}

	/// Effects in composite order.
	fn effects(&self) -> &[Effect] {
		match &self.play {
			Some(play) => &play.effects,
			None => &[],
		}
	}

	/// Effects to change in place; allocates nothing.
	fn effects_mut(&mut self) -> &mut [Effect] {
		match &mut self.play {
			Some(play) => &mut play.effects,
			None => &mut [],
		}
	}

	/// The effect list to remove from, when the node holds one; allocates
	/// nothing.
	fn held_effects(&mut self) -> Option<&mut Vec<Effect>> {
		self.play.as_deref_mut().map(|play| &mut play.effects)
	}

	/// Most nodes have a single effect; avoid growing a whole batch of them
	/// when attaching the first one.
	fn play_mut(&mut self) -> &mut Play {
		self.play.get_or_insert_with(|| {
			Box::new(Play { effects: Vec::with_capacity(1), ..Play::default() })
		})
	}

	/// The hold-still window of the last refresh (zero: none).
	fn still(&self) -> DVec2 {
		self.play.as_deref().map_or(DVec2::ZERO, |play| play.still)
	}
}

// The resident part stays small: playback state lives behind `play`.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<NodeAnim>() <= 40);

/// A disconnected root's position in the two-tick restart sequence.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MovePhase {
	/// Waiting for an insertion of the root itself.
	Detached,
	/// Under another detached node: inserting an ancestor may reconnect it.
	Nested,
	/// An insertion may have reconnected it; check on the next tick.
	Queued,
	/// CSS animations have restarted; clear `fresh` on the next tick.
	Restarted,
}

/// Restart state for one disconnected subtree.
struct Moved {
	/// Order of disconnection, kept through repeated moves before a restart.
	order: u64,
	/// Whether an insertion or the next tick can advance the restart.
	phase: MovePhase,
}

/// Document-wide animation state.
#[derive(Default)]
pub struct AnimState {
	/// The nodes whose animated opacity or transform runs in a renderer slot
	/// ([`slots`]).
	pub(crate) value_slots: slots::ValueSlots,
	/// Last issued effect id.
	next_id:                u64,
	/// Live WAAPI animations → their node.
	waapi:                  HashMap<AnimId, NodeId>,
	/// Nodes with effects that advance with time.
	running:                Vec<NodeId>,
	/// Nodes with attached effects (paused/filling included) or CSS effects
	/// awaiting reveal. Hidden boundaries manage them through this sparse
	/// index without traversing their clean descendants.
	effect_nodes:           HashSet<NodeId>,
	/// Earliest [`Effect::next_change`] of the running effects, gathered
	/// since the last [`tick`] (an effect started or restyled after it
	/// included).
	next:                   Option<f64>,
	/// WAAPI animations finished since the last [`Document::take_finished`].
	finished:               Vec<AnimId>,
	/// Reused overlay buffer.
	scratch:                Vec<(Property, Value)>,
	/// `waapi` size that triggers the next stale-entry sweep.
	sweep_at:               usize,
	/// Disconnected roots awaiting re-insertion or `fresh` cleanup.
	moved:                  HashMap<NodeId, Moved>,
	/// Roots to check on the next tick, with their disconnection order.
	move_ready:             Vec<(u64, NodeId)>,
	/// Number of parked roots that may reattach along with an ancestor.
	move_nested:            usize,
	/// Order to issue to the next root added to [`Self::moved`].
	next_move:              u64,
	/// Roots of subtrees [`Document::lift`] detached since the last tick, with
	/// the parent each left first.
	lifted:                 Vec<(NodeId, NodeId)>,
	/// Reused subtree walk stack.
	stack:                  Vec<NodeId>,
	/// Nodes with CSS animations configured while unrendered
	/// ([`NodeAnim::pending_css`]), awaiting a reveal to start.
	pending:                Pending,
	/// Newly parkable or requeued nodes, and candidates whose ancestors moved.
	/// Falls back to the full sparse lists when this queue would cost more.
	park_check:             Vec<NodeId>,
	/// [`hide_deferred`]'s answers per walked node: it or an ancestor hides
	/// ([`crate::style::hidden_boundary_memo`]). Kept across passes; a
	/// boundary that starts or stops hiding ([`crate::style::hiding_changed`])
	/// and a lifted subtree's root ([`lifted`]) drop the answers they may
	/// turn ([`forget_below`]), a disconnected subtree drops its nodes'
	/// answers ([`disconnected`]), a freed node drops its own.
	below_hidden:           HashMap<NodeId, bool>,
	/// Reused ancestor path of that walk.
	path:                   Vec<NodeId>,
	/// Check the sparse lists rather than individual candidates: a lift
	/// changed ancestry, or too many changes accumulated between passes.
	park_all:               bool,
	/// Deferred parking scans that visited the sparse candidate lists.
	#[cfg(test)]
	hide_scans:             u64,
	/// Pending elements looked at after a reveal ([`start_shown`]).
	#[cfg(test)]
	reveal_checks:          u64,
	/// Finished CSS transitions kept for inspection, oldest first, while
	/// [`Document::anim_retain_finished`] is on (`None` otherwise).
	retired:                Option<std::collections::VecDeque<(NodeId, Effect)>>,
	/// One-shot CSS animations that turn around at their current progress.
	reversible:             &'static [&'static str],
	/// Finite CSS animations sampled every refresh even away from input.
	display_rate:           &'static [&'static str],
	/// The document's frame policy ([`Document::set_frame_policy`]).
	policy:                 FramePolicy,
	/// Number of elements with a local motion cap.
	motion_caps:            usize,
	/// The `animation-delay` (ms) each node's descendants' CSS animations run
	/// with instead of their own ([`Document::retime_subtree`]).
	delays:                 HashMap<NodeId, f64>,
	/// Ended and canceled CSS effects awaiting their events.
	pub(crate) motion:      Motion,
	/// Elements naming scroll timelines (`scroll-timeline-name`), in the
	/// order they were first styled so.
	named:                  Vec<NodeId>,
	/// A scroll position changed since the last [`scroll_timeline::sync`]
	/// while effects run on scroll timelines: the next frame flushes to move
	/// them ([`Document::needs_flush`]).
	pub(crate) scroll_due:  bool,
	/// Scroll positions the document doesn't own, `(offset, max)` per
	/// element ([`Document::set_timeline_scroll`]).
	sources:                HashMap<NodeId, (crate::gfx::Vec2, crate::gfx::Vec2)>,
	/// Active scroll-driven effects and their resolved sources.
	scroll_cache:           scroll_timeline::Cache,
}

impl AnimState {
	/// Whether any effect is on a scroll timeline, so cached scroll-timeline
	/// resolutions must be invalidated on a layout change.
	pub(crate) fn has_scroll_linked(&self) -> bool {
		!self.scroll_cache.is_empty()
	}

	/// Invalidates cached scroll-timeline source resolutions after DOM
	/// reparenting, `overflow`/`display` changes, or `has_box` changes.
	pub(crate) fn invalidate_scroll_resolution(&mut self) {
		self.scroll_cache.check_tree();
	}

	/// Without a hidden boundary there need not be a parking pass for many
	/// frames. Never accumulate more stale ids than a full scan would cost.
	fn check_parking(&mut self, node: NodeId) {
		if !self.park_all {
			if self.park_check.len() > self.running.len() + self.pending.len() {
				self.park_all = true;
				self.park_check.clear();
			} else {
				self.park_check.push(node);
			}
		}
	}

	/// Nodes whose effects advance with time (why the document needs frames).
	pub fn running(&self) -> &[NodeId] {
		&self.running
	}

	/// Timeline time (ms) at which the next running effect's value changes
	/// or a capped scroll-driven effect takes its queued input. `None` while
	/// nothing runs: at or before the document's time while some
	/// value changes continuously, later while every running effect holds
	/// still (a start delay, a flat keyframe stretch, a `steps()` plateau, an
	/// endless effect between its ticks: [`FramePolicy::pace`]).
	pub fn next_change(&self) -> Option<f64> {
		let timed = self.next.filter(|_| !self.running.is_empty());
		self
			.scroll_cache
			.next()
			.map_or(timed, |at| Some(timed.map_or(at, |next| next.min(at))))
	}

	/// How many effects were ever started (CSS transitions and animations,
	/// `animate()` ones): a change means a new effect started since.
	pub const fn issued(&self) -> u64 {
		self.next_id
	}

	/// Folds a running effect's next change into [`Self::next_change`].
	fn changes_at(&mut self, at: f64) {
		self.next = Some(self.next.map_or(at, |next| next.min(at)));
	}

	/// A transition on `node` finished: kept while retaining, dropped
	/// otherwise.
	fn retire(&mut self, node: NodeId, effect: Effect) {
		/// Finished transitions kept at most.
		const RETIRED: usize = 512;
		if let Some(retired) = &mut self.retired {
			if retired.len() == RETIRED {
				retired.pop_front();
			}
			retired.push_back((node, effect));
		}
	}
}

impl Document {
	/// The document's frame policy.
	pub const fn frame_policy(&self) -> FramePolicy {
		self.anim.policy
	}

	/// Caps how often motion inside `node`'s subtree samples. CSS and WAAPI
	/// animations, transitions and element-extension motion on `node` and
	/// its descendants step on the `hz` grid of document time, even during
	/// user interaction. `None` removes this node's cap. Nested caps take
	/// the lowest rate. Running effects keep their phase and re-pace at
	/// their next sample. An unchanged cap is cheap to set every frame.
	///
	/// # Panics
	/// A rate must be a nonzero divisor of 60 Hz.
	pub fn set_motion_cap(&mut self, node: NodeId, hz: Option<u16>) {
		let Some(n) = self.nodes.get_mut(node) else {
			return;
		};
		if (n.anim.motion_cap != 0).then_some(n.anim.motion_cap) == hz {
			return;
		}
		assert!(hz.is_none_or(|hz| hz > 0 && 60 % hz == 0), "invalid motion cap");
		if n.anim.motion_cap == 0 {
			self.anim.motion_caps += 1;
		} else if hz.is_none() {
			self.anim.motion_caps -= 1;
		}
		n.anim.motion_cap = hz.unwrap_or(0);
		let parent = n.parent;
		let inherited = parent.map_or(0, |parent| self.nodes[parent].anim.effective_cap);
		propagate_motion_cap(self, node, inherited);
	}

	/// Whether any node has a subtree motion cap.
	const fn has_motion_caps(&self) -> bool {
		self.anim.motion_caps != 0
	}

	/// The lowest motion cap on `node` or its ancestors, if any.
	pub fn motion_cap(&self, node: NodeId) -> Option<u16> {
		if !self.has_motion_caps() {
			return None;
		}
		let hz = self.nodes.get(node)?.anim.effective_cap;
		(hz != 0).then_some(hz)
	}

	/// Sets how the document paces animation frames. Endless CSS animations
	/// started (or resumed) from now on start on its beat; every running
	/// effect is sampled under it from the next [`Self::update`] on, where it
	/// was in its run ([`FramePolicy::pace`]). The window runtime
	/// calls it every frame, so an unchanged policy costs nothing.
	pub fn set_frame_policy(&mut self, policy: FramePolicy) {
		if self.anim.policy == policy {
			return;
		}
		self.anim.policy = policy;
		// A node holding still until its next beat may change at the next
		// frame under the new pacing.
		for &node in &self.anim.running {
			if let Some(n) = self.nodes.get_mut(node)
				&& let Some(play) = n.anim.play.as_deref_mut()
			{
				let now = self.now;
				let cap = n.anim.effective_cap;
				if cap == 0 || play.effects.iter().any(|e| e.cap_at(now, cap) == 0) {
					play.still = DVec2::ZERO;
				} else {
					play.still.y = grid_ceil(now, f64::from(cap));
				}
			}
		}
	}

	/// Treats these named, single-pass CSS animations as reversible state
	/// changes. Switching `animation-direction` between `normal` and
	/// `reverse` without a delay continues at the current point in the
	/// keyframes, at the new duration's speed. Starting in reverse without
	/// a preceding entrance stays at the closed endpoint. Other animations
	/// keep CSS's ordinary behavior of retiming from the original start.
	pub const fn set_reversible_animations(&mut self, names: &'static [&'static str]) {
		self.anim.reversible = names;
	}

	/// Samples newly started finite CSS animations with these names on every
	/// refresh, even without recent input. Use for brief foreground motion;
	/// endless loops still follow [`FramePolicy::pace`].
	pub const fn set_display_rate_animations(&mut self, names: &'static [&'static str]) {
		self.anim.display_rate = names;
	}

	/// Runs the CSS animations of every element below `node` (not
	/// pseudo-elements) as if each entry of their `animation-delay` were
	/// `offset_ms` (negative: that far in), as `animation-delay: <offset>
	/// !important` on `node *` would, without restyling the descendants: only
	/// those with CSS animations update, at the next restyle (a hidden
	/// boundary's subtree on its reveal). The nearest such ancestor wins;
	/// their computed `animation-delay` stays their own. `None` gives them
	/// back their own delays. Ignored for a removed node.
	pub fn retime_subtree(&mut self, node: NodeId, offset_ms: Option<f64>) {
		if !self.contains(node) {
			return;
		}
		let old = match offset_ms {
			Some(ms) => self.anim.delays.insert(node, ms),
			None => self.anim.delays.remove(&node),
		};
		if old != offset_ms {
			crate::style::retime_below(self, node);
		}
	}

	/// Puts every running effect — CSS transitions and animations, WAAPI
	/// animations — at `ms` of its own local time (delay included), and
	/// what the extensions play `ms` into its play
	/// ([`crate::ElementExtension::seek`]: a screen transition): the frame
	/// `ms` into every motion under way, however long ago each started.
	/// Effects `ms` has run past finish (as their end would have them);
	/// paused and finished ones keep their time, including on subsequent
	/// backward seeks. CSS followers replay a running input's curve;
	/// after it finishes, their remaining physical tail is a separate segment.
	///
	/// Drivers pair it with a stopped timeline (the scenario's
	/// `motion-at MS`) so a shot holds a motion mid-way; apps that end a
	/// motion with a timer ([`crate::Document::after_for`]) keep their
	/// mid-motion state, because a stopped timeline fires no timers.
	pub fn seek_animations(&mut self, ms: f64) {
		// Resolve newly authored motion and retain its initial follow state
		// before seeking. Replay inputs before refresh can finish or remove
		// their keyframe tracks.
		self.flush();
		crate::extension::seek(self, ms);
		let now = self.now;
		self.anim.next = None;
		let mut running = std::mem::take(&mut self.anim.running);
		running.retain(|&node| {
			if let Some(n) = self.nodes.get_mut(node) {
				for effect in n.anim.effects_mut().iter_mut().filter(|e| e.running()) {
					effect.seek(now, ms);
				}
			}
			let result = refresh_with_clock(&mut self.nodes, &mut self.anim, now, node, None, true);
			if result.changed {
				self.mark_animated(node);
			}
			if !result.running
				&& let Some(n) = self.nodes.get_mut(node)
			{
				n.anim.queued = false;
			}
			result.running
		});
		running.append(&mut self.anim.running);
		self.anim.running = running;
		crate::painter_animation::seek(self, ms);
		self.flush();
	}

	/// The elements with a finite effect still under way (CSS transitions,
	/// finite CSS and WAAPI animations, delays included; one waiting to start
	/// counts), each with the document time its last such effect ends: what
	/// a driver lets finish before it shoots a document at rest. Endless
	/// animations (spinners, shimmers) are left out, as are paused ones,
	/// element extensions and registered painters.
	pub fn finishing_motion(&self) -> impl Iterator<Item = (NodeId, f64)> + '_ {
		let now = self.now;
		self.anim.running.iter().filter_map(move |&node| {
			let n = self.nodes.get(node)?;
			let end = n
				.anim
				.effects()
				.iter()
				.filter(|e| e.running())
				.filter_map(|e| {
					let total = e.timing.end_time();
					// Held (waiting to start): its local time stands at `hold`.
					let end = e.hold.map_or(e.start + total, |local| now + total - local);
					(total.is_finite() && end > now).then_some(end)
				})
				.reduce(f64::max)?;
			Some((node, end))
		})
	}

	/// Keeps every running effect (CSS transitions and animations, WAAPI
	/// animations) where it is while the document clock moves `ms` on: each
	/// one's start moves `ms` later, so its local time stays put. Drivers call
	/// it before [`Self::set_time`] moves the clock `ms` under a stopped
	/// timeline (the scenario's `advance MS` and `motion-at MS`), so the app's
	/// clock and timers ([`crate::Document::after_for`]) run while style motion
	/// stands still. Element extensions and registered painters run on with the
	/// clock ([`Self::seek_animations`] puts them back).
	pub fn hold_animations(&mut self, ms: f64) {
		if ms <= 0.0 {
			return;
		}
		for &node in &self.anim.running {
			if let Some(n) = self.nodes.get_mut(node) {
				for effect in n
					.anim
					.effects_mut()
					.iter_mut()
					.filter(|e| e.running() && e.hold.is_none())
				{
					effect.start += ms;
				}
			}
		}
	}

	/// Whether a running effect's value changes from one frame to the next:
	/// the document then needs a frame on every refresh. Effects holding
	/// still ask for a frame at their next change instead
	/// ([`Document::update`] schedules it with [`Document::wake_at`]). An
	/// element extension in motion ([`crate::ElementExtension::active`]) counts
	/// too while the policy runs it every frame; otherwise it steps on the
	/// repaint grid ([`Self::extensions_due`]).
	pub fn animating(&self) -> bool {
		if self.anim.next_change().is_some_and(|at| at <= self.now) {
			return true;
		}
		if self.has_motion_caps() {
			crate::extension::motion_due(self).is_some_and(|at| at <= self.now)
		} else {
			self.extension_hz(None).is_none() && crate::extension::active(self)
		}
	}

	/// Whether an element extension is in motion
	/// ([`crate::ElementExtension::active`]: an island morph, a screen
	/// effect), whatever the pace: drivers settling a document before a shot
	/// let it play out.
	pub fn extension_motion(&self) -> bool {
		crate::extension::active(self)
	}

	/// When paced extension motion next steps. Display-rate requests are
	/// already handled by [`Self::animating`].
	pub(crate) fn extensions_due(&self) -> Option<f64> {
		if self.has_motion_caps() {
			crate::extension::motion_due(self).filter(|&at| at > self.now)
		} else {
			let hz = self.extension_hz(None)?;
			crate::extension::active(self).then(|| grid_after(self.now, hz))
		}
	}

	/// The next frame a running element extension needs. `None` for `node`
	/// means document-wide motion. An uncapped extension asks for the
	/// display rate during input or on a full-rate timeline, otherwise for
	/// the frame policy's repaint rate.
	pub fn next_extension_sample(&self, owner: Option<(NodeId, f64)>) -> f64 {
		let cap = owner.and_then(|(node, since)| self.extension_cap(node, since));
		self
			.extension_hz(cap)
			.map_or(self.now, |hz| grid_after(self.now, hz))
	}

	/// The latest motion sample time for a capped extension owner whose
	/// current motion started at `since`, or `None` if the owner can sample
	/// every frame it is called on (uncapped, or within the cap's
	/// [`MOTION_CAP_GRACE_MS`]).
	pub fn capped_extension_time(&self, node: NodeId, since: f64) -> Option<f64> {
		let cap = self.extension_cap(node, since)?;
		self
			.extension_hz(Some(cap))
			.map(|hz| grid_floor(self.now, hz).max(since + MOTION_CAP_GRACE_MS))
	}

	/// The cap on `node`'s motion started at `since`: none while it is
	/// younger than [`MOTION_CAP_GRACE_MS`].
	fn extension_cap(&self, node: NodeId, since: f64) -> Option<u16> {
		self
			.motion_cap(node)
			.filter(|_| self.now - since >= MOTION_CAP_GRACE_MS)
	}

	fn extension_hz(&self, cap: Option<u16>) -> Option<f64> {
		let policy = self.anim.policy;
		let global = if policy.interacting {
			None
		} else {
			policy.hz(AnimClass::Repaint)
		};
		cap.map_or(global, |cap| {
			let cap = f64::from(cap);
			Some(global.map_or(cap, |hz| hz.min(cap)))
		})
	}
}

/// An attached subtree inherits the cap cached on its new parent.
pub(crate) fn motion_reparented(doc: &mut Document, root: NodeId, parent: Option<NodeId>) {
	if doc.anim.motion_caps != 0 {
		let inherited = parent.map_or(0, |parent| doc.nodes[parent].anim.effective_cap);
		propagate_motion_cap(doc, root, inherited);
	}
}

/// Only walk branches whose effective cap changes. A stricter nested cap
/// can leave a whole branch unchanged.
fn propagate_motion_cap(doc: &mut Document, root: NodeId, inherited: u16) {
	fn apply(anim: &mut NodeAnim, inherited: u16) -> bool {
		let cap = match (anim.motion_cap, inherited) {
			(0, cap) | (cap, 0) => cap,
			(own, inherited) => own.min(inherited),
		};
		if anim.effective_cap == cap {
			return false;
		}
		anim.effective_cap = cap;
		true
	}

	let now = doc.now;
	let root_anim = &mut doc.nodes[root].anim;
	if !apply(root_anim, inherited) {
		return;
	}
	let mut earliest: Option<f64> = None;
	let mut scroll_changed = false;
	let cache = &mut doc.anim.scroll_cache;
	let mut repace = |node, anim: &mut NodeAnim| {
		if anim.queued || anim.linked {
			let cap = anim.effective_cap;
			let fresh = anim.effects().iter().any(|e| e.cap_at(now, cap) == 0);
			let due = if cap == 0 || fresh {
				now
			} else {
				grid_ceil(now, f64::from(cap))
			};
			if anim.queued {
				if let Some(play) = anim.play.as_deref_mut() {
					play.still = DVec2::new(now, due);
				}
				earliest = Some(earliest.map_or(due, |at| at.min(due)));
			}
			scroll_changed |= anim.linked && cache.repace(node, due);
		}
	};
	repace(root, root_anim);
	if !doc.nodes[root].children.is_empty() {
		let mut stack = std::mem::take(&mut doc.anim.stack);
		stack.push(root);
		while let Some(node) = stack.pop() {
			let cap = doc.nodes[node].anim.effective_cap;
			for i in 0..doc.nodes[node].children.len() {
				let child = doc.nodes[node].children[i];
				if apply(&mut doc.nodes[child].anim, cap) {
					repace(child, &mut doc.nodes[child].anim);
					if !doc.nodes[child].children.is_empty() {
						stack.push(child);
					}
				}
			}
		}
		doc.anim.stack = stack;
	}
	if let Some(at) = earliest {
		doc.anim.changes_at(at);
		doc.wake_for_motion(at);
	}
	if scroll_changed {
		doc.anim.scroll_cache.update_next();
		if let Some(at) = doc.anim.scroll_cache.next() {
			doc.anim.scroll_due |= at <= now + DUE_SLACK_MS;
			doc.wake_for_motion(at);
		}
	}
}

/// Issues the next effect id.
const fn next_id(counter: &mut u64) -> u64 {
	*counter += 1;
	*counter
}

/// Advances every effect to `doc.now`, updates overlays and marks changed nodes
/// with [`crate::Dirty::ANIMATED`]. Returns whether any effect is still running
/// (needs another frame).
pub(crate) fn tick(doc: &mut Document) -> bool {
	let _span = tracing::trace_span!("animation_tick", count = doc.anim.running.len()).entered();
	let now = doc.now;
	doc.anim.next = None;
	doc.anim.scroll_due |= doc
		.anim
		.scroll_cache
		.next()
		.is_some_and(|at| at <= now + DUE_SLACK_MS);
	if !doc.anim.lifted.is_empty() {
		landed(doc);
	}
	if !doc.anim.move_ready.is_empty() {
		reinserted(doc);
	}
	slots::sweep(doc);
	let mut list = std::mem::take(&mut doc.anim.running);
	list.retain(|&node| {
		if let Some(n) = doc.nodes.get_mut(node) {
			// Nothing changes before its next change: its overlay, finishes and
			// pending starts stand (a pending start changes on every tick).
			let DVec2 { x: from, y: until } = n.anim.still();
			if from <= now && now + DUE_SLACK_MS < until {
				doc.anim.changes_at(until);
				return true;
			}
			let cap = n.anim.effective_cap;
			for effect in n.anim.effects_mut() {
				let cap = effect.cap_at(now, cap);
				if cap == 0 {
					effect.tick_pending(now);
					continue;
				}
				let hz = f64::from(cap);
				let at = grid_floor(now, hz);
				if from > now || at > grid_floor(from, hz) {
					effect.tick_pending(at);
				}
			}
		}
		let result = refresh(&mut doc.nodes, &mut doc.anim, now, node, None);
		slots::refreshed(doc, node, result);
		if !result.running
			&& let Some(n) = doc.nodes.get_mut(node)
		{
			n.anim.queued = false;
		}
		result.running
	});
	list.append(&mut doc.anim.running);
	doc.anim.running = list;
	crate::layout_motion::finish_exits(doc);
	!doc.anim.running.is_empty()
}

/// Called by the style stage after an element's base style was (re)computed.
/// `old` is `None` on the element's first style resolution (insertion: no
/// transitions, but `@keyframes` animations start). Starts, retargets or
/// cancels transitions, restarts animations whose `animation-name` changed,
/// cancels everything when the element stops rendering (`display: none`;
/// below a hidden opted-in boundary they are kept instead: [`hide_deferred`]),
/// and samples new effects at `doc.now` so the first frame is already correct.
pub(crate) fn style_changed(
	doc: &mut Document,
	node: NodeId,
	old: Option<&ComputedStyle>,
	new: &ComputedStyle,
) {
	crate::layout_motion::restyled(doc, node);
	scroll_timeline::restyled(doc, node, old, new);
	let n = &doc.nodes[node];
	let starting = if (old.is_none_or(|s| s.is(Property::Display, Keyword::None))
		|| n.anim.hidden
		|| n.anim.fresh)
		&& !new.is(Property::Display, Keyword::None)
	{
		crate::style::starting_style(doc, node)
	} else {
		None
	};
	let styles = &doc.styles;
	let reduced = doc.reduced_motion;
	restyled(
		&mut doc.nodes,
		&mut doc.anim,
		doc.now,
		reduced,
		node,
		old,
		starting.as_ref(),
		new,
		|name| styles.sheet_keyframes(name),
	);
}

/// [`style_changed`] over split document borrows with an explicit
/// `@keyframes` lookup: the first style change after a re-insertion has no
/// before-change style.
#[allow(clippy::too_many_arguments, reason = "split borrows of the document")]
fn restyled<'k>(
	nodes: &mut Nodes,
	state: &mut AnimState,
	now: f64,
	reduced: bool,
	node: NodeId,
	old: Option<&ComputedStyle>,
	starting: Option<&ComputedStyle>,
	new: &ComputedStyle,
	lookup: impl Fn(&str) -> Option<&'k SheetKeyframes>,
) -> bool {
	let fresh = nodes
		.get_mut(node)
		.is_some_and(|n| std::mem::take(&mut n.anim.fresh));
	update(nodes, state, now, reduced, node, old.filter(|_| !fresh), starting, new, lookup)
}

/// Called when `root` is disconnected from its parent (DOM removal, or the
/// first half of a move such as `append` of an attached node). As in Blink,
/// the subtree loses its computed style: CSS transitions and animations are
/// canceled at once (WAAPI animations survive), the next style change of
/// every node in it starts without a before-change style, and CSS animations
/// start afresh once the subtree is back in the document.
pub(crate) fn disconnected(doc: &mut Document, root: NodeId) {
	let now = doc.now;
	let mut stack = std::mem::take(&mut doc.anim.stack);
	stack.push(root);
	// Only the subtree's ancestors changed: the answers kept for the nodes in
	// it go, the rest still hold.
	let memo = !doc.anim.below_hidden.is_empty();
	while let Some(id) = stack.pop() {
		if memo {
			doc.anim.below_hidden.remove(&id);
		}
		let Some(n) = doc.nodes.get_mut(id) else {
			continue;
		};
		stack.extend_from_slice(&n.children);
		if n.anim.parking != Parking::None {
			doc.anim.check_parking(id);
		}
		n.anim.fresh = true;
		let Some(effects) = n
			.anim
			.held_effects()
			.filter(|effects| !effects.iter().all(|e| matches!(e.kind, Kind::Waapi)))
		else {
			continue;
		};
		doc.anim.motion.drop_css(id, effects);
		if refresh(&mut doc.nodes, &mut doc.anim, now, id, None).changed {
			doc.mark_animated(id);
		}
	}
	doc.anim.stack = stack;
	// `landed` can disconnect a root already inserted under a detached parent.
	let phase = if doc.parent(root).is_some() {
		MovePhase::Nested
	} else {
		MovePhase::Detached
	};
	let state = &mut doc.anim;
	match state.moved.entry(root) {
		std::collections::hash_map::Entry::Occupied(mut entry) => {
			let moved = entry.get_mut();
			if matches!(moved.phase, MovePhase::Queued | MovePhase::Restarted) {
				moved.phase = MovePhase::Queued;
				return;
			}
			state.move_nested -= usize::from(moved.phase == MovePhase::Nested);
			moved.phase = phase;
		},
		std::collections::hash_map::Entry::Vacant(entry) => {
			entry.insert(Moved { order: state.next_move, phase });
			state.next_move += 1;
		},
	}
	state.move_nested += usize::from(phase == MovePhase::Nested);
}

/// Queues a disconnected root once; an already restarted root has a tick
/// booked.
fn queue_move(state: &mut AnimState, node: NodeId) {
	let Some(moved) = state.moved.get_mut(&node) else {
		return;
	};
	match moved.phase {
		MovePhase::Nested => state.move_nested -= 1,
		MovePhase::Detached => {},
		MovePhase::Queued | MovePhase::Restarted => return,
	}
	moved.phase = MovePhase::Queued;
	state.move_ready.push((moved.order, node));
}

/// Flags previously disconnected roots when this subtree gains a parent.
pub(crate) fn inserted(doc: &mut Document, child: NodeId) {
	let state = &mut doc.anim;
	if state.moved.is_empty() {
		return;
	}
	queue_move(state, child);
	// A root can have been inserted into a still-detached subtree on an
	// earlier tick. Then inserting its ancestor also needs to queue the root.
	if state.move_nested != 0 && !doc.nodes[child].children.is_empty() {
		let mut stack = std::mem::take(&mut state.stack);
		stack.extend_from_slice(&doc.nodes[child].children);
		while let Some(id) = stack.pop() {
			queue_move(state, id);
			if state.move_nested == 0 {
				stack.clear();
				break;
			}
			stack.extend_from_slice(&doc.nodes[id].children);
		}
		state.stack = stack;
	}
}

/// Called when [`Document::lift`] detached `root` from `parent`: the next
/// tick decides whether it moved ([`landed`]).
pub(crate) fn lifted(doc: &mut Document, root: NodeId, parent: NodeId) {
	let state = &mut doc.anim;
	state.park_all |=
		state.below_hidden.contains_key(&root) || doc.nodes[root].anim.parking != Parking::None;
	if !state.below_hidden.is_empty() {
		forget_below(&doc.nodes, &mut state.below_hidden, root, &mut state.stack);
	}
	if !doc.anim.lifted.iter().any(|&(lifted, _)| lifted == root) {
		doc.anim.lifted.push((root, parent));
	}
}

/// Tick-time processing of lifted subtrees: those back in the document
/// moved and keep their effects; the rest are disconnected now. One that
/// landed under another parent may have left what hid it, with no `display`
/// change to report it: every pending animation is checked then.
fn landed(doc: &mut Document) {
	let mut reparented = false;
	for (root, parent) in std::mem::take(&mut doc.anim.lifted) {
		if !doc.contains(root) {
			continue;
		}
		if doc.is_attached(root) {
			let state = &mut doc.anim;
			state.park_all |=
				state.below_hidden.contains_key(&root) || doc.nodes[root].anim.parking != Parking::None;
			forget_below(&doc.nodes, &mut state.below_hidden, root, &mut state.stack);
			reparented |= doc.parent(root) != Some(parent);
		} else {
			disconnected(doc, root);
		}
	}
	if reparented && !doc.anim.pending.is_empty() {
		let mut nodes = std::mem::take(&mut doc.anim.stack);
		nodes.extend(doc.anim.pending.nodes());
		start_shown(doc, nodes);
	}
}

/// Tick-time processing of disconnected subtrees: re-attached ones restart
/// their CSS animations from their stored base styles (the style stage only
/// reports changed styles, and a moved element's style is often unchanged);
/// one tick later their `fresh` flags clear; removed ones are dropped.
fn reinserted(doc: &mut Document) {
	let now = doc.now;
	let mut ready = std::mem::take(&mut doc.anim.move_ready);
	let mut stack = std::mem::take(&mut doc.anim.stack);
	// Nested moves can overlap; retain the order in which roots disconnected,
	// independent of the order in which their new parent links were installed.
	ready.sort_unstable_by_key(|&(order, _)| order);
	ready.retain(|&(_, root)| {
		let Some(moved) = doc.anim.moved.get(&root) else {
			return false;
		};
		if moved.phase == MovePhase::Restarted {
			doc.anim.moved.remove(&root);
			stack.push(root);
			while let Some(id) = stack.pop() {
				if let Some(n) = doc.nodes.get_mut(id) {
					n.anim.fresh = false;
					stack.extend_from_slice(&n.children);
				}
			}
			return false;
		}
		if !doc.is_attached(root) {
			let phase = if doc.parent(root).is_some() {
				doc.anim.move_nested += 1;
				MovePhase::Nested
			} else {
				MovePhase::Detached
			};
			doc.anim.moved.get_mut(&root).unwrap().phase = phase;
			return false;
		}
		doc.anim.moved.get_mut(&root).unwrap().phase = MovePhase::Restarted;
		forget_below(&doc.nodes, &mut doc.anim.below_hidden, root, &mut stack);
		stack.push(root);
		while let Some(id) = stack.pop() {
			let Some(n) = doc.nodes.get(id) else {
				continue;
			};
			stack.extend_from_slice(&n.children);
			if n.anim.parking != Parking::None {
				doc.anim.check_parking(id);
			}
			let base = Rc::clone(&n.style.base);
			let starting = n
				.anim
				.fresh
				.then(|| crate::style::starting_style(doc, id))
				.flatten();
			if keyframes::no_animations(&base) && starting.is_none() {
				continue;
			}
			let styles = &doc.styles;
			let reduced = doc.reduced_motion;
			let changed = update(
				&mut doc.nodes,
				&mut doc.anim,
				now,
				reduced,
				id,
				None,
				starting.as_ref(),
				&base,
				|name| styles.sheet_keyframes(name),
			);
			if changed {
				doc.mark_animated(id);
			}
		}
		true
	});
	doc.anim.move_ready = ready;
	doc.anim.stack = stack;
}

/// Starts, retargets and cancels the node's CSS effects for a base style
/// change `old` → `new` (in reduced motion's form when `reduced`: the
/// [module](self) docs); returns whether the overlay changed.
#[allow(clippy::too_many_arguments, reason = "split borrows of the document")]
fn update<'k>(
	nodes: &mut Nodes,
	state: &mut AnimState,
	now: f64,
	reduced: bool,
	node: NodeId,
	old: Option<&ComputedStyle>,
	starting: Option<&ComputedStyle>,
	new: &ComputedStyle,
	lookup: impl Fn(&str) -> Option<&'k SheetKeyframes>,
) -> bool {
	let Some(n) = nodes.get(node) else {
		return false;
	};
	let settings = transition::Settings::new(new);
	if n.anim.is_empty()
		&& !n.anim.pending_css
		&& keyframes::no_animations(new)
		&& ((!n.style.has_starting() && old.is_none()) || !settings.any_positive())
	{
		return false;
	}
	let shown = !new.is(Property::Display, Keyword::None);
	let (hider, delay) = if shown {
		ancestors(nodes, &state.delays, node)
	} else {
		(Some(node), None)
	};
	let rendered = hider.is_none();
	// Out of sight only behind a hidden opted-in boundary: the retained
	// subtree keeps its effects for the reveal ([`hide_deferred`]).
	let retained = shown && !rendered && crate::style::hidden_boundary(nodes, node);
	let Some(n) = nodes.get_mut(node) else {
		return false;
	};
	let anim = &mut n.anim;
	anim.tracks_epoch = anim.tracks_epoch.wrapping_add(1);
	let was_hidden = std::mem::replace(&mut anim.hidden, !rendered);
	let waits = hider.filter(|_| !keyframes::no_animations(new) || n.style.has_starting());
	anim.pending_css = waits.is_some();
	if let Some(hider) = waits {
		state.pending.file(node, hider);
	} else {
		state.pending.remove(node);
	}
	if rendered {
		let old = starting
			.or_else(|| old.filter(|o| !was_hidden && !o.is(Property::Display, Keyword::None)));
		if let Some(old) = old {
			let ids = &mut state.next_id;
			transition::update(
				anim,
				ids,
				&mut state.motion,
				node,
				now,
				old,
				new,
				&settings,
				reduced,
				state.policy,
			);
		}
		keyframes::update(anim, state, node, now, new, delay, reduced, lookup);
		anim.effects_mut().sort_by_key(Effect::order);
	} else if !retained && let Some(effects) = anim.held_effects() {
		// Unrendered elements lose their CSS transitions and animations; WAAPI
		// animations survive, as in browsers.
		state.motion.drop_css(node, effects);
	}
	refresh(nodes, state, now, node, Some(new)).changed
}

/// Starts the CSS animations of elements styled while an ancestor hid them
/// (`display: none`) that render now that `roots` stopped hiding them: the
/// style walk prunes a revealed element's clean subtree, so their unchanged
/// styles never report the reveal. Marks the nodes whose overlay changed;
/// returns whether any did.
///
/// Reads only the elements that waited on `roots` ([`Pending`]). Most pending
/// ones usually stay hidden (an inactive pane's spinners), in memory nothing
/// may have touched for hours.
pub(crate) fn start_revealed(doc: &mut Document, roots: &[NodeId]) -> bool {
	let mut nodes = std::mem::take(&mut doc.anim.stack);
	for &root in roots {
		nodes.extend(doc.anim.pending.behind(root));
	}
	start_shown(doc, nodes)
}

/// Starts the CSS animations of the pending `nodes` that render now and
/// files the others under what still hides them. `nodes` is
/// [`AnimState::stack`], which it gives back. Marks the nodes whose overlay
/// changed; returns whether any did.
fn start_shown(doc: &mut Document, mut nodes: Vec<NodeId>) -> bool {
	#[cfg(test)]
	{
		doc.anim.reveal_checks += nodes.len() as u64;
	}
	let now = doc.now;
	let mut known = HashMap::default();
	let mut changed = false;
	while let Some(node) = nodes.pop() {
		let Some(base) = doc.nodes.get(node).map(|n| Rc::clone(&n.style.base)) else {
			continue;
		};
		if let Some(hider) = hider(&doc.nodes, &mut known, node) {
			doc.anim.pending.file(node, hider);
			continue;
		}
		let styles = &doc.styles;
		let reduced = doc.reduced_motion;
		let starting = crate::style::starting_style(doc, node);
		if update(
			&mut doc.nodes,
			&mut doc.anim,
			now,
			reduced,
			node,
			None,
			starting.as_ref(),
			&base,
			|name| styles.sheet_keyframes(name),
		) {
			doc.mark_animated(node);
			changed = true;
		}
	}
	doc.anim.stack = nodes;
	changed
}

/// What keeps `node` from rendering: itself with a `display: none` base
/// style or the nearest ancestor whose computed style is, the test
/// [`update`] makes ([`ancestors`]); `None` when it renders. `known` keeps
/// the answer for what lies below each ancestor visited, so nodes sharing
/// ancestors walk them once.
fn hider(
	nodes: &Nodes,
	known: &mut HashMap<NodeId, Option<NodeId>>,
	node: NodeId,
) -> Option<NodeId> {
	let n = nodes.get(node)?;
	if n.style.base.is(Property::Display, Keyword::None) {
		return Some(node);
	}
	let mut path = SmallVec::<[NodeId; 16]>::new();
	let mut at = n.parent;
	let result = loop {
		let Some(id) = at else {
			break None;
		};
		if let Some(&hider) = known.get(&id) {
			break hider;
		}
		let Some(ancestor) = nodes.get(id) else {
			break None;
		};
		path.push(id);
		if ancestor.style.computed.is(Property::Display, Keyword::None) {
			break Some(id);
		}
		at = ancestor.parent;
	};
	for id in path {
		known.insert(id, result);
	}
	result
}

/// Cancels the CSS transitions and animations of the elements and generated
/// pseudo-elements below `roots`, elements that just stopped rendering
/// (`display: none`): the style walk prunes a newly hidden element's clean
/// subtree, so their unchanged styles never report it. As for an element
/// styled while hidden ([`update`]), their CSS animations start afresh on
/// the reveal ([`start_revealed`]); behind a hidden opted-in boundary they
/// are kept instead ([`hide_deferred`]), and WAAPI animations survive. Marks
/// the nodes whose overlay changed; returns whether any did.
pub(crate) fn stop_hidden(doc: &mut Document, roots: &[NodeId]) -> bool {
	let mut stack = std::mem::take(&mut doc.anim.stack);
	stack.clear();
	let mut changed = false;
	for &root in roots {
		if doc.nodes.contains_key(root)
			&& !crate::style::hides(&doc.nodes, root)
			&& !crate::style::hidden_boundary(&doc.nodes, root)
		{
			stack.extend_from_slice(&doc.nodes[root].children);
			changed |= stop_below(doc, root, &mut stack);
		}
	}
	doc.anim.stack = stack;
	changed
}

/// [`stop_hidden`] for the elements in `stack`, all below `root`, and their
/// descendants.
fn stop_below(doc: &mut Document, root: NodeId, stack: &mut Vec<NodeId>) -> bool {
	let now = doc.now;
	let mut changed = false;
	while let Some(node) = stack.pop() {
		let Some(n) = doc.nodes.get(node) else {
			continue;
		};
		if crate::style::hides(&doc.nodes, node) {
			continue;
		}
		stack.extend_from_slice(&n.children);
		let has_starting = n.style.has_starting();
		if !has_starting
			&& n
				.anim
				.effects()
				.iter()
				.all(|e| matches!(e.kind, Kind::Waapi))
		{
			continue;
		}
		let animations = has_starting || !keyframes::no_animations(&n.style.base);
		let anim = &mut doc.nodes[node].anim;
		if let Some(effects) = anim.held_effects() {
			doc.anim.motion.drop_css(node, effects);
		}
		if animations {
			anim.hidden = true;
			anim.pending_css = true;
			doc.anim.pending.file(node, root);
		}
		if refresh(&mut doc.nodes, &mut doc.anim, now, node, None).changed {
			doc.mark_animated(node);
			changed = true;
		}
	}
	changed
}

/// Drops the sparse effect entries when a node is freed.
pub(crate) fn freed(state: &mut AnimState, node: NodeId, anim: &NodeAnim) {
	state.motion_caps -= usize::from(anim.motion_cap != 0);
	if !state.moved.is_empty()
		&& let Some(moved) = state.moved.remove(&node)
		&& moved.phase == MovePhase::Nested
	{
		state.move_nested -= 1;
	}
	if anim.linked {
		state.scroll_cache.forget(node);
	}
	if anim.named {
		state.named.retain(|&n| n != node);
		state.scroll_cache.invalidate_resolution();
	}
	if !state.sources.is_empty() && state.sources.remove(&node).is_some() {
		state.scroll_cache.invalidate_resolution();
	}
	state.value_slots.forget(node);
	if !state.below_hidden.is_empty() {
		state.below_hidden.remove(&node);
	}
	if !state.delays.is_empty() {
		state.delays.remove(&node);
	}
	if anim.indexed {
		state.effect_nodes.remove(&node);
	}
	if anim.pending_css {
		state.pending.remove(node);
	}
}

/// Parks the effects below opted-in hidden boundaries
/// ([`crate::retention::Styling::Deferred`]): the retained subtree keeps its
/// CSS transitions and animations, and their timelines go on, but nothing
/// samples them while hidden, so a hidden view costs no frames. The reveal
/// resumes the parked ones where the timeline is and starts the ones never
/// started ([`crate::style::deferred_animation`]); finished and paused ones
/// hold their values meanwhile. WAAPI animations keep advancing. Runs on a
/// restyle while some boundary hides, over only the nodes it can park (still
/// sampled, or with CSS animations never started), not once per hidden pane,
/// clean descendant or filling effect: effects parked by an earlier pass are
/// skipped, and the walk for a hidden boundary above visits each ancestor
/// once while the same boundaries hide and nothing moves, not once per pass.
pub(crate) fn hide_deferred(doc: &mut Document) {
	if doc.anim.park_check.is_empty()
		&& !doc.anim.park_all
		&& !crate::style::hiding_changed_since_park(doc)
	{
		return;
	}
	let all = std::mem::take(&mut doc.anim.park_all);
	#[cfg(test)]
	{
		doc.anim.hide_scans += 1;
	}
	let mut stack = std::mem::take(&mut doc.anim.stack);
	let mut below = std::mem::take(&mut doc.anim.below_hidden);
	let mut path = std::mem::take(&mut doc.anim.path);
	path.clear();
	crate::style::hiding_changed(doc, &mut path);
	// No effect runs and no node awaits a reveal: nothing can be parked this
	// pass, so the sparse walk would only revisit stale candidates. The
	// boundaries that started or stopped hiding still drop their answers.
	if doc.anim.running.is_empty() && doc.anim.pending.is_empty() {
		doc.anim.park_check.clear();
		below.clear();
		doc.anim.stack = stack;
		doc.anim.below_hidden = below;
		doc.anim.path = path;
		return;
	}
	let boundaries_changed = !path.is_empty();
	if !below.is_empty() {
		for &boundary in &path {
			forget_below(&doc.nodes, &mut below, boundary, &mut stack);
		}
	}
	stack.clear();
	// Only a change of ancestry can affect an unchanged candidate. Starting
	// or finishing a transition elsewhere need not scan all running effects.
	if boundaries_changed || all {
		stack.extend(doc.anim.running.iter().copied());
		stack.extend(doc.anim.pending.nodes());
		doc.anim.park_check.clear();
	} else {
		stack.append(&mut doc.anim.park_check);
	}
	let mut parked = false;
	while let Some(node) = stack.pop() {
		let Some(n) = doc.nodes.get(node) else {
			continue;
		};
		let anim = &n.anim;
		// Parked by an earlier pass: off the running list, marked for the reveal.
		if anim.parking == Parking::None
			|| (!anim.queued && crate::style::awaits_reveal(&doc.nodes, node))
			|| !crate::style::hidden_boundary_memo(&doc.nodes, node, &mut below, &mut path)
		{
			continue;
		}
		if anim.parking == Parking::Running {
			parked |= std::mem::take(&mut doc.nodes[node].anim.queued);
		}
		crate::style::deferred_animation(doc, node);
	}
	doc.anim.stack = stack;
	doc.anim.below_hidden = below;
	doc.anim.path = path;
	if parked {
		doc.anim
			.running
			.retain(|node| doc.nodes.get(*node).is_some_and(|n| n.anim.queued));
	}
}

/// Drops the [`AnimState::below_hidden`] answers a change of `node`'s
/// ancestors or of whether it hides may turn: its own and those of the
/// answered descendants down to the hidden boundaries below it, whose
/// answers stand. The memo's walks record every node from where they start
/// up to where they stop ([`crate::style::hidden_boundary_memo`]), so a node
/// without an answer has answered descendants only behind such boundaries.
/// `stack` is scratch.
fn forget_below(
	nodes: &Nodes,
	memo: &mut HashMap<NodeId, bool>,
	node: NodeId,
	stack: &mut Vec<NodeId>,
) {
	let Some(n) = nodes.get(node) else {
		return;
	};
	if memo.remove(&node).is_none() {
		return;
	}
	stack.clear();
	stack.extend_from_slice(&n.children);
	while let Some(id) = stack.pop() {
		if !crate::style::hides(nodes, id) && memo.remove(&id).is_some() {
			stack.extend_from_slice(&nodes[id].children);
		}
	}
}

/// The nearest ancestor whose computed style is `display: none`, and, for an
/// element (not a generated pseudo-element), the delay (ms) the nearest
/// ancestor in `delays` gives its CSS animations
/// ([`Document::retime_subtree`]; meaningful only when no ancestor hides it).
fn ancestors(
	nodes: &Nodes,
	delays: &HashMap<NodeId, f64>,
	node: NodeId,
) -> (Option<NodeId>, Option<f64>) {
	let Some(n) = nodes.get(node) else {
		return (None, None);
	};
	let mut delay = None;
	let mut seek = n.pseudo.is_none() && !delays.is_empty();
	let mut at = n.parent;
	while let Some(id) = at {
		let Some(n) = nodes.get(id) else {
			return (None, delay);
		};
		let style = &n.style.computed;
		if style.is(Property::Display, Keyword::None) {
			return (Some(id), delay);
		}
		if seek && let Some(&ms) = delays.get(&id) {
			delay = Some(ms);
			seek = false;
		}
		at = n.parent;
	}
	(None, delay)
}

/// Re-runs element `node`'s CSS animation update against its unchanged base
/// style after an ancestor's [`Document::retime_subtree`] delay changed
/// (or it moved under another one), as the style change an
/// `animation-delay` rule on it would make; the caller applies the overlay.
pub(crate) fn retime(doc: &mut Document, node: NodeId) {
	let base = Rc::clone(&doc.nodes[node].style.base);
	let styles = &doc.styles;
	let reduced = doc.reduced_motion;
	update(&mut doc.nodes, &mut doc.anim, doc.now, reduced, node, None, None, &base, |name| {
		styles.sheet_keyframes(name)
	});
}

/// Whether element `node` has CSS animations, which a change of an
/// ancestor's [`Document::retime_subtree`] delay retimes ([`retime`]).
pub(crate) fn has_css_animations(anim: &NodeAnim) -> bool {
	anim
		.effects()
		.iter()
		.any(|e| matches!(e.kind, Kind::Css { .. }))
}

/// Whether a CSS transition or finite CSS animation still advances on `root`
/// or under it (pending delays included; paused, scroll-linked and infinite
/// ones never end on their own and don't count): what a class-driven exit
/// ([`crate::ExitTransition::class`]) waits for. Scans the sparse
/// [`AnimState::effect_nodes`] index.
pub(crate) fn css_settling(doc: &Document, root: NodeId) -> bool {
	doc.anim.effect_nodes.iter().any(|&id| {
		doc.nodes.get(id).is_some_and(|n| {
			n.anim.effects().iter().any(|e| {
				matches!(e.kind, Kind::Transition { .. } | Kind::Css { .. })
					&& e.running()
					&& e.timing.active_duration().is_finite()
			})
		}) && doc.inclusive_ancestors(id).any(|p| p == root)
	})
}

/// Strict descendants of `ancestor` that are elements with attached CSS
/// animations, scanned through the sparse [`AnimState::effect_nodes`] index
/// rather than walking every clean descendant of `ancestor`.
pub(crate) fn css_animated_under(
	nodes: &Nodes,
	state: &AnimState,
	ancestor: NodeId,
) -> SmallVec<[NodeId; 8]> {
	let mut out = SmallVec::new();
	if state.effect_nodes.is_empty() {
		return out;
	}
	for &id in &state.effect_nodes {
		let Some(n) = nodes.get(id) else {
			continue;
		};
		if n.pseudo.is_some() || n.is_text() || !has_css_animations(&n.anim) {
			continue;
		}
		let mut at = n.parent;
		while let Some(p) = at {
			if p == ancestor {
				out.push(id);
				break;
			}
			at = nodes.get(p).and_then(|parent| parent.parent);
		}
	}
	out
}

/// Whether element `node`, moved with its base style unchanged, renders
/// under a [`Document::retime_subtree`] delay its CSS animations were not
/// timed with: it then needs [`retime`], as moving it into or out of the
/// reach of an `animation-delay` rule would restyle it.
pub(crate) fn retimes_after_move(nodes: &Nodes, state: &AnimState, node: NodeId) -> bool {
	let n = &nodes[node];
	if !has_css_animations(&n.anim) {
		return false;
	}
	let (hider, delay) = ancestors(nodes, &state.delays, node);
	hider.is_none() && !keyframes::timed_with(&n.anim, &n.style.base, delay)
}

/// Outcome of [`refresh`].
#[derive(Clone, Copy, Debug, Default)]
struct Refresh {
	/// Some effect still advances with time.
	running: bool,
	/// The overlay changed.
	changed: bool,
}

/// Processes finishes at `now`, drops replaced WAAPI animations, re-samples
/// the node's overlay against `base` (the node's stored base style when
/// `None`) and queues the node when it keeps running.
fn refresh(
	nodes: &mut Nodes,
	state: &mut AnimState,
	now: f64,
	node: NodeId,
	base: Option<&ComputedStyle>,
) -> Refresh {
	refresh_with_clock(nodes, state, now, node, base, false)
}

/// Explicit playback controls and document seeks show the requested time
/// immediately; subsequent samples still use the cap.
fn refresh_with_clock(
	nodes: &mut Nodes,
	state: &mut AnimState,
	now: f64,
	node: NodeId,
	base: Option<&ComputedStyle>,
	exact: bool,
) -> Refresh {
	let Some(n) = nodes.get_mut(node) else {
		return Refresh::default();
	};
	let stored;
	let base = if let Some(base) = base {
		base
	} else {
		stored = Rc::clone(&n.style.base);
		&*stored
	};
	let anim = &mut n.anim;
	let cap = anim.effective_cap;
	let policy = state.policy;
	let exact = exact && cap != 0;
	let sample_cap = if exact { 0 } else { cap };
	let sample_policy = if exact {
		FramePolicy::default()
	} else {
		policy
	};

	if let Some(effects) = anim.held_effects() {
		let mut i = 0;
		while i < effects.len() {
			let effect = &mut effects[i];
			let end = effect.timing.end_time();
			if !effect.running()
				|| effect.local(if sample_cap == 0 {
					now
				} else {
					effect.sample_time(now, policy, cap)
				}) < end
			{
				i += 1;
				continue;
			}
			effect.finished = true;
			effect.hold = Some(end);
			match effect.kind {
				Kind::Transition { .. } => {
					let done = effects.remove(i);
					state.motion.ended(node, &done);
					state.retire(node, done);
					continue;
				},
				Kind::Css { .. } => state.motion.ended(node, effect),
				Kind::Waapi => {
					let id = AnimId(effect.id);
					state.finished.push(id);
					if !effect.timing.fill.forwards() {
						effects.remove(i);
						state.waapi.remove(&id);
						continue;
					}
				},
			}
			i += 1;
		}
	}
	remove_replaced(anim, state);
	if anim.is_empty() && !anim.pending_css {
		if std::mem::take(&mut anim.indexed) {
			state.effect_nodes.remove(&node);
		}
	} else if !anim.indexed {
		anim.indexed = true;
		state.effect_nodes.insert(node);
	}

	let mut next: Option<f64> = None;
	let mut waapi = false;
	let mut has_css = false;
	let mut linked = false;
	for e in anim.effects() {
		has_css |= matches!(e.kind, Kind::Css { .. });
		linked |= scroll_timeline::active(e);
		if e.running() {
			waapi |= matches!(e.kind, Kind::Waapi);
			let at = e.next_change(now, policy, cap);
			next = Some(next.map_or(at, |held| held.min(at)));
		}
	}
	// Imperative play/pause/cancel and CSS changes all pass through here.
	if linked || anim.linked {
		anim.linked = linked;
		state.scroll_due |= state.scroll_cache.track(node, anim);
	}
	let running = next.is_some();
	let parking = if running && !waapi {
		Parking::Running
	} else if anim.pending_css && !has_css {
		Parking::Unstarted
	} else {
		Parking::None
	};
	let was = std::mem::replace(&mut anim.parking, parking);
	if parking != Parking::None && (parking != was || (running && !anim.queued)) {
		state.check_parking(node);
	}
	if let Some(at) = next {
		state.changes_at(at);
	}
	// Report the old overlay disappearing even when no effect remains to
	// sample. Paused, filling and canceled CSS effects still own their tracks.
	if anim.is_empty() {
		let changed = !anim.overlay().is_empty();
		anim.play = None;
		return Refresh { running: false, changed };
	}
	let play = anim.play.as_deref_mut().expect("attached effects");
	play.still = DVec2::new(now, next.unwrap_or(now));
	let mut scratch = std::mem::take(&mut state.scratch);
	scratch.clear();
	effect::sample(&play.effects, base, now, sample_policy, sample_cap, &mut scratch);
	let changed = scratch != play.overlay;
	if changed {
		std::mem::swap(&mut scratch, &mut play.overlay);
	}
	scratch.clear();
	state.scratch = scratch;

	if running && !anim.queued {
		anim.queued = true;
		state.running.push(node);
	}
	Refresh { running, changed }
}

/// Web Animations 1 §"Removing replaced animations": a finished, filling WAAPI
/// animation whose every property is also filled by a later finished one no
/// longer contributes and is dropped.
fn remove_replaced(anim: &mut NodeAnim, state: &mut AnimState) {
	let replaceable =
		|e: &Effect| matches!(e.kind, Kind::Waapi) && e.finished && !e.paused && !e.tracks.is_empty();
	let Some(effects) = anim.held_effects() else {
		return;
	};
	if effects.iter().filter(|&e| replaceable(e)).count() < 2 {
		return;
	}
	let mut covered: smallvec::SmallVec<[Property; 8]> = smallvec::SmallVec::new();
	let mut i = effects.len();
	while i > 0 {
		i -= 1;
		let effect = &effects[i];
		if !replaceable(effect) {
			continue;
		}
		if effect.tracks.iter().all(|t| covered.contains(&t.property)) {
			state.waapi.remove(&AnimId(effect.id));
			effects.remove(i);
		} else {
			covered.extend(effect.tracks.iter().map(|t| t.property));
		}
	}
}

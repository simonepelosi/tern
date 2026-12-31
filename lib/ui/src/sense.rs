//! `-stencil-backdrop-sense: none | auto`: an element that senses what lies
//! behind it, so its style can adapt to its backdrop.
//!
//! A sensing element (not inherited, initial `none`) gets statistics of the
//! composited backdrop under its border box: what its `backdrop-filter`
//! would read, before its own paint (it needs no backdrop filter), where the
//! backdrop root (an isolating ancestor, a retained fragment) leaves it
//! transparent taken over the window's background ([`gfx::Sense`] tells
//! the details). From them
//! the engine keeps three pseudo-classes and a custom property:
//!
//! - `:-stencil-backdrop-dark` matches once the backdrop's mean relative
//!   luminance falls below 0.40 and until it rises above 0.50.
//! - `:-stencil-backdrop-light` mirrors it: matches once the mean rises above
//!   0.50 and until it falls below 0.40. Before the first reading neither
//!   matches, so a face that flips with its backdrop keys each side on its own
//!   pseudo-class (`:-stencil-backdrop-light`, not `:-stencil-backdrop-light`)
//!   and shows its default until it knows.
//! - `:-stencil-backdrop-busy` matches once the luminance's standard deviation
//!   across the box rises above 0.12 (text, detail) and until it falls below
//!   0.08.
//! - `--backdrop-color` is set on the element (its inline style) to the
//!   backdrop's mean color, an opaque `rgb()`, which descendants inherit like
//!   any custom property.
//!
//! ```css
//! .pop { -stencil-backdrop-sense: auto; box-shadow: var(--pop-shadow); }
//! .pop:-stencil-backdrop-busy { --pop-shadow: var(--pop-shadow-busy); }
//! .bar:-stencil-backdrop-dark .label { color: white; }
//! .bar:-stencil-backdrop-light .label { color: black; }
//! .chip { background: rgb(from var(--backdrop-color, gray) r g b / 20%); }
//! ```
//!
//! The statistics come from the GPU (`gfx::Layer::sense`, [`gfx::Sense`]):
//! a sensing element paints as a layer, and the renderer reduces the
//! backdrop it reads to a few bytes, read back off the frame's thread. They
//! arrive a frame or two after the frame that sensed, wake the document
//! ([`crate::Document::set_work_wake`]) and apply at its next update, before
//! style. Changed backdrops are sampled together at 25 Hz (40 ms) during
//! active interaction, 4 Hz (250 ms) during steady-state streaming/ambient
//! updates, and 2 Hz (500 ms) while saving power (`Pace::Saving`).
//! The first idle frame catches up to the final backdrop; a stable one
//! needs no more samples. Headless captures sample eagerly and await the
//! readback like other background work (a [`Phase::Render`] and
//! [`Phase::Frame`] settler), so a script shoots the same pixels every run. In
//! the browser (WebGPU) nothing is read back: the pseudo-classes never match
//! and `--backdrop-color` stays unset.

use std::{
	cell::{Cell, OnceCell, RefCell},
	fmt::Write as _,
	rc::{Rc, Weak},
	sync::{Arc, Once},
	time::Duration,
};

use parking_lot::Mutex;
use slotmap::{Key, KeyData};
use smallvec::SmallVec;
use stencil_hash::{HashMap, HashSet};
use stencil_thread::Wake;
use web_time::Instant;

use crate::{
	ComputedStyle, Document, ElementState, NodeId,
	css::{Keyword, Property},
	gfx,
	headless::{self, Phase},
};

/// Mean relative luminance below which a backdrop turns dark (and a light
/// one stops being light).
const DARK_BELOW: f32 = 0.40;
/// Mean relative luminance above which a backdrop turns light (and a dark
/// one stops being dark).
const LIGHT_ABOVE: f32 = 0.50;
/// Luminance standard deviation above which a backdrop turns busy.
const BUSY_ABOVE: f32 = 0.12;
/// Luminance standard deviation below which a busy backdrop calms again.
const CALM_BELOW: f32 = 0.08;
/// The custom property holding the backdrop's mean color.
pub const COLOR_VAR: &str = "--backdrop-color";

/// What a sensing element's backdrop reads as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reading {
	dark:  bool,
	light: bool,
	busy:  bool,
	color: [u8; 3],
}

impl Reading {
	/// The reading `stats` make of this one: each flag turns on past its
	/// threshold and off only past the other one.
	fn next(self, stats: &gfx::BackdropStats) -> Self {
		let dark = if self.dark {
			stats.luminance <= LIGHT_ABOVE
		} else {
			stats.luminance < DARK_BELOW
		};
		let light = if self.light {
			stats.luminance >= DARK_BELOW
		} else {
			stats.luminance > LIGHT_ABOVE
		};
		let busy = if self.busy {
			stats.spread >= CALM_BELOW
		} else {
			stats.spread > BUSY_ABOVE
		};
		Self { dark, light, busy, color: stats.color }
	}
}

/// Where the document's layer statistics arrive, made on its first sensing
/// paint.
#[derive(Default)]
pub(crate) struct Senses {
	hub: OnceCell<Rc<Hub>>,
}

impl std::fmt::Debug for Senses {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Senses")
			.field("on", &self.hub.get().is_some())
			.finish_non_exhaustive()
	}
}

impl Senses {
	fn request(&self, doc: &Document, node: NodeId) -> gfx::Sense {
		let hub = self
			.hub
			.get_or_init(|| Hub::new(Wake::Later(doc.work_wake.clone())));
		let id = id_of(node);
		gfx::Sense {
			id,
			sink: hub.sink.clone(),
			revision: hub.revisions.borrow().get(&id).copied().unwrap_or_default(),
		}
	}
}

/// The statistics of one document's sensing layers as they arrive, and
/// what they read as.
struct Hub {
	sink:        gfx::SenseSink,
	receiver:    flume::Receiver<gfx::Sensed>,
	/// Missing samples, coalesced by node across changing and held frames.
	retry:       Arc<Mutex<HashSet<u64>>>,
	revisions:   RefCell<HashMap<u64, u64>>,
	last_sample: Cell<Option<f64>>,
	/// Per request id ([`id_of`]): the reading and its color as CSS.
	readings:    RefCell<HashMap<u64, (Reading, String)>>,
	/// Per request id, the statistics last delivered: an unchanged backdrop
	/// wakes no frame.
	last:        Arc<Mutex<HashMap<u64, gfx::BackdropStats>>>,
}

thread_local! {
	/// This thread's hubs, which the settler waits on.
	static HUBS: RefCell<Vec<Weak<Hub>>> = const { RefCell::new(Vec::new()) };
}

impl Hub {
	fn new(wake: Wake) -> Rc<Self> {
		static SETTLER: Once = Once::new();
		SETTLER.call_once(|| {
			headless::register(Phase::Frame, settle);
			headless::register(Phase::Render, settle);
		});
		let (sender, receiver) = flume::unbounded();
		let last = Arc::new(Mutex::new(HashMap::<u64, gfx::BackdropStats>::default()));
		let seen = Arc::clone(&last);
		let retry = Arc::new(Mutex::new(HashSet::default()));
		let enqueue = Arc::clone(&retry);
		let notify = wake.clone();
		let sink = gfx::SenseSink::paced(
			move |sensed: gfx::Sensed| {
				let fresh = sensed
					.stats
					.is_some_and(|stats| seen.lock().insert(sensed.id, stats) != Some(stats));
				// Every delivery is sent: the settler counts on one per request.
				if sender.send(sensed).is_ok() && fresh {
					wake.wake();
				}
			},
			move |id| {
				let mut queue = enqueue.lock();
				let wake = queue.is_empty();
				queue.insert(id);
				drop(queue);
				if wake {
					notify.wake();
				}
			},
		);
		let hub = Rc::new(Self {
			sink,
			receiver,
			retry,
			revisions: RefCell::default(),
			last_sample: Cell::new(None),
			readings: RefCell::default(),
			last,
		});
		HUBS.with_borrow_mut(|hubs| {
			hubs.retain(|hub| hub.strong_count() > 0);
			hubs.push(Rc::downgrade(&hub));
		});
		hub
	}

	/// Sample changed backdrops at a paced interval computed from the current
	/// policy against [`Self::last_sample`]: 25 Hz (40 ms) during active
	/// input/scroll, 4 Hz (250 ms) during steady-state streaming or ambient
	/// animations, and 2 Hz (500 ms) while saving power (`Pace::Saving`).
	/// Computing `next` from `last_sample + gap` ensures switching into
	/// `interacting: true` immediately honours the 40 ms cap instead of waiting
	/// out an older 250/500 ms deadline. The first suppressed request wakes the
	/// driver so when moving frames settle we sample the *final* pixels once.
	fn pace(&self, doc: &mut Document, scrolling: bool) {
		let now = doc.now;
		let policy = doc.frame_policy();
		let gap = if policy.interacting {
			40.0
		} else if policy.pace == crate::anim::Pace::Saving {
			500.0
		} else {
			250.0
		};
		let next = self.last_sample.get().map_or(now, |last| last + gap);
		let mut retry = self.retry.lock();
		let defer = now < next && (retry.is_empty() || scrolling || doc.needs_paint());
		self.sink.defer(defer);
		if defer {
			if !retry.is_empty() {
				doc.wake_for_motion(next);
			}
			return;
		}
		self.last_sample.set(Some(now));
		if retry.is_empty() {
			return;
		}
		let mut revisions = self.revisions.borrow_mut();
		revisions.retain(|&id, _| doc.contains(NodeId::from(KeyData::from_ffi(id))));
		for id in retry.drain() {
			let node = NodeId::from(KeyData::from_ffi(id));
			if doc.contains(node) && senses(&doc.node(node).style.computed) {
				*revisions.entry(id).or_default() += 1;
				doc.mark_paint(node);
			}
		}
	}

	/// Files one delivery; whether it changed a reading.
	fn receive(&self, sensed: gfx::Sensed) -> bool {
		let Some(stats) = sensed.stats else {
			return false;
		};
		let mut readings = self.readings.borrow_mut();
		let (reading, text) = readings.entry(sensed.id).or_default();
		let next = reading.next(&stats);
		if next == *reading {
			return false;
		}
		*reading = next;
		let [r, g, b] = next.color;
		text.clear();
		let _ = write!(text, "rgb({r} {g} {b})");
		true
	}

	/// Files what arrived; whether a reading changed.
	fn poll(&self) -> bool {
		self
			.receiver
			.try_iter()
			.fold(false, |any, sensed| self.receive(sensed) | any)
	}

	/// Waits until every request planned for this hub was delivered (at
	/// most [`SETTLE_TIMEOUT`]) and files the deliveries; whether a reading
	/// changed.
	fn settle(&self) -> bool {
		let start = Instant::now();
		let mut any = self.poll();
		// A delivery is sent before its request stops counting, so once none
		// counts, every one is in the channel.
		while self.sink.pending() > 0 {
			if start.elapsed() > SETTLE_TIMEOUT {
				tracing::warn!(
					pending = self.sink.pending(),
					"backdrop senses did not land; shooting without them"
				);
				break;
			}
			if let Ok(sensed) = self.receiver.recv_timeout(SETTLE_POLL) {
				any |= self.receive(sensed);
			}
		}
		self.poll() | any
	}
}

/// How long a headless capture waits for backdrop senses at most.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a waiting capture looks whether the last request was
/// delivered (its delivery may land before it stops counting).
const SETTLE_POLL: Duration = Duration::from_millis(2);

/// The settler of [`Phase::Frame`] and [`Phase::Render`]: waits for this
/// thread's documents' senses; whether a reading changed (the document
/// then updates and renders again).
fn settle() -> bool {
	let hubs: SmallVec<[Rc<Hub>; 2]> =
		HUBS.with_borrow(|hubs| hubs.iter().filter_map(Weak::upgrade).collect());
	hubs.iter().fold(false, |any, hub| hub.settle() | any)
}

/// The request id of `node`.
fn id_of(node: NodeId) -> u64 {
	node.data().as_ffi()
}

/// The sense request of an element styled `style`, for its layer.
pub(crate) fn request(doc: &Document, node: NodeId, style: &ComputedStyle) -> Option<gfx::Sense> {
	senses(style).then(|| doc.senses.request(doc, node))
}

/// Whether `style` senses its backdrop.
pub(crate) fn senses(style: &ComputedStyle) -> bool {
	style.is(Property::StencilBackdropSense, Keyword::Auto)
}

/// Applies the readings that arrived to their elements, before style: their
/// pseudo-class flags and `--backdrop-color` (written again where the app
/// replaced the inline style; unchanged, it restyles nothing). An element
/// that stopped sensing, or left the document, loses them.
pub(crate) fn update(doc: &mut Document) {
	let Some(hub) = doc.senses.hub.get().cloned() else {
		return;
	};
	hub.poll();
	let mut gone: SmallVec<[u64; 2]> = SmallVec::new();
	hub.readings.borrow_mut().retain(|&id, (reading, text)| {
		let node = NodeId::from(KeyData::from_ffi(id));
		let live = doc.contains(node) && senses(&doc.node(node).style.computed);
		if live {
			set_flag(doc, node, ElementState::BACKDROP_DARK, reading.dark);
			set_flag(doc, node, ElementState::BACKDROP_LIGHT, reading.light);
			set_flag(doc, node, ElementState::BACKDROP_BUSY, reading.busy);
			doc.style(node).var(COLOR_VAR, text.as_str());
		} else {
			if doc.contains(node) {
				set_flag(doc, node, ElementState::BACKDROP_DARK, false);
				set_flag(doc, node, ElementState::BACKDROP_LIGHT, false);
				set_flag(doc, node, ElementState::BACKDROP_BUSY, false);
				doc.style(node).clear_var(COLOR_VAR);
			}
			gone.push(id);
		}
		live
	});
	if !gone.is_empty() {
		let mut last = hub.last.lock();
		for id in gone {
			last.remove(&id);
		}
	}
}

/// Decide what this frame can sample after animation and scroll have
/// advanced, so an otherwise idle frame samples the final backdrop now.
pub(crate) fn pace(doc: &mut Document, scrolling: bool) {
	if let Some(hub) = doc.senses.hub.get().cloned() {
		hub.pace(doc, scrolling);
	}
}

/// Sets or clears `flag` on `node`, restyling what it changes.
fn set_flag(doc: &mut Document, node: NodeId, flag: ElementState, on: bool) {
	let state = &mut doc.node_mut(node).element_state;
	if state.contains(flag) == on {
		return;
	}
	state.set(flag, on);
	crate::style::state_changed(doc, node, flag);
	if flag.contains(ElementState::BACKDROP_DARK) {
		crate::paint::vibrancy::appearance_changed(doc, node);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn stats(luminance: f32, spread: f32) -> gfx::BackdropStats {
		gfx::BackdropStats { color: [1, 2, 3], luminance, spread }
	}

	#[test]
	fn darkness_turns_on_below_040_and_off_above_050() {
		let mut r = Reading::default();
		for (luminance, dark) in
			[(0.45, false), (0.39, true), (0.45, true), (0.50, true), (0.51, false), (0.41, false)]
		{
			r = r.next(&stats(luminance, 0.0));
			assert_eq!(r.dark, dark, "at {luminance}");
		}
	}

	#[test]
	fn lightness_mirrors_darkness_and_neither_holds_between_until_crossed() {
		let mut r = Reading::default();
		assert!(!r.light && !r.dark, "no reading: neither");
		for (luminance, light, dark) in [
			(0.45, false, false),
			(0.51, true, false),
			(0.45, true, false),
			(0.40, true, false),
			(0.39, false, true),
			(0.45, false, true),
			(0.51, true, false),
		] {
			r = r.next(&stats(luminance, 0.0));
			assert_eq!((r.light, r.dark), (light, dark), "at {luminance}");
		}
	}

	/// A reading that turns from dark to light re-matches at the next
	/// update, also under a nested rule whose parent names the root
	/// (`html.phone { .bar { … } }`): the dark subtree is tested as an
	/// ancestor of the bar (`:where([data-theme=dark] *)`), which a
	/// `:where([data-theme=dark]) &` written there would need above `html`.
	#[test]
	fn a_reading_turning_light_rematches_a_nested_bar_in_a_dark_subtree() {
		let mut doc = Document::new();
		let errors = doc.add_sheet(
			"t.css",
			"html.phone { .bar { -stencil-backdrop-sense: auto; color-scheme: dark; \
			 &:-stencil-backdrop-dark { color-scheme: dark; } \
			 &:-stencil-backdrop-light:where([data-theme='dark'] *) { color-scheme: light; } } }",
		);
		assert!(errors.is_empty(), "{errors:?}");
		let root = doc.root();
		doc.add_class(root, "phone");
		let lightbox = doc.create(crate::Tag::Div);
		doc.set_attr(lightbox, "data-theme", "dark");
		let body = doc.body();
		doc.append(body, lightbox);
		let bar = doc.create(crate::Tag::Div);
		doc.add_class(bar, "bar");
		doc.append(lightbox, bar);
		let scheme = |doc: &mut Document| {
			doc.flush();
			doc.node(bar)
				.style
				.computed
				.get(Property::ColorScheme)
				.to_string()
		};
		assert_eq!(scheme(&mut doc), "dark");
		let hub = Rc::clone(doc.senses.hub.get_or_init(|| Hub::new(Wake::Noop)));
		let id = id_of(bar);
		let deliver = |doc: &mut Document, luminance: f32| {
			let v = (luminance * 255.0) as u8;
			hub.receive(gfx::Sensed {
				id,
				stats: Some(gfx::BackdropStats { color: [v, v, v], luminance, spread: 0.0 }),
			});
			update(doc);
		};
		deliver(&mut doc, 0.1);
		assert!(
			doc.node(bar)
				.element_state
				.contains(ElementState::BACKDROP_DARK)
		);
		assert_eq!(scheme(&mut doc), "dark");
		deliver(&mut doc, 0.95);
		let state = doc.node(bar).element_state;
		assert!(state.contains(ElementState::BACKDROP_LIGHT), "{state:?}");
		assert!(!state.contains(ElementState::BACKDROP_DARK), "{state:?}");
		assert_eq!(scheme(&mut doc), "light");
	}

	#[test]
	fn busyness_turns_on_above_012_and_off_below_008() {
		let mut r = Reading::default();
		for (spread, busy) in
			[(0.10, false), (0.13, true), (0.09, true), (0.08, true), (0.07, false), (0.11, false)]
		{
			r = r.next(&stats(0.9, spread));
			assert_eq!(r.busy, busy, "at {spread}");
		}
	}

	/// Steady-state streaming samples backdrops at 4 Hz (250 ms), active
	/// interaction at 25 Hz (40 ms), and saving power at 2 Hz (500 ms),
	/// catching up immediately when frames settle and switching immediately
	/// to the 40 ms interactive gap without waiting out an older 500 ms window.
	#[test]
	fn pacing_throttles_readbacks_by_policy_and_recovers_on_settle() {
		let mut doc = Document::new();
		let hub = Rc::clone(doc.senses.hub.get_or_init(|| Hub::new(Wake::Noop)));
		let id = id_of(doc.body());

		// Ambient steady-state: first sample records last_sample = 1000 ms.
		doc.now = 1000.0;
		doc.set_frame_policy(crate::anim::FramePolicy {
			pace: crate::anim::Pace::Ambient,
			interacting: false,
			..Default::default()
		});
		hub.pace(&mut doc, false);
		assert_eq!(hub.last_sample.get(), Some(1000.0));

		// Before +250 ms while still scrolling, retry stays deferred.
		hub.retry.lock().insert(id);
		doc.now = 1100.0;
		hub.pace(&mut doc, true);
		assert!(hub.retry.lock().contains(&id), "scrolling defers retry before 250 ms");

		// Once settled (no scroll, no paint pending), retry flushes immediately.
		doc.now = 1200.0;
		doc.flush();
		doc.paint.dirty = false;
		hub.pace(&mut doc, false);
		assert!(hub.retry.lock().is_empty(), "settled frame drains deferred retries");
		assert_eq!(hub.last_sample.get(), Some(1200.0));

		// Saving pace defers at +400 ms (within 500 ms) while scrolling...
		doc.set_frame_policy(crate::anim::FramePolicy {
			pace: crate::anim::Pace::Saving,
			interacting: false,
			..Default::default()
		});
		hub.retry.lock().insert(id);
		doc.now = 1600.0;
		hub.pace(&mut doc, true);
		assert!(hub.retry.lock().contains(&id), "saving pace defers within 500 ms");

		// ...but switching to interacting immediately honours the 40 ms cap
		// (1600 - 1200 >= 40) instead of waiting until 1700 ms!
		doc.set_frame_policy(crate::anim::FramePolicy {
			pace: crate::anim::Pace::Saving,
			interacting: true,
			..Default::default()
		});
		doc.now = 1600.0;
		hub.pace(&mut doc, true);
		assert!(
			hub.retry.lock().is_empty(),
			"switching to interacting must not wait out an older 500 ms saving deadline"
		);
		assert_eq!(hub.last_sample.get(), Some(1600.0));

		// And while interacting, within 40 ms it still defers and at +40 ms it
		// drains.
		hub.retry.lock().insert(id);
		doc.now = 1630.0;
		hub.pace(&mut doc, true);
		assert!(hub.retry.lock().contains(&id), "interacting defers within 40 ms");
		doc.now = 1640.0;
		hub.pace(&mut doc, true);
		assert!(hub.retry.lock().is_empty(), "interacting drains at +40 ms");
		assert_eq!(hub.last_sample.get(), Some(1640.0));
	}
}

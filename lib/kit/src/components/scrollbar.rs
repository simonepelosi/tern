//! Shared overlay scrollbar component (`.kit-bar`), built on [`crate::rail`]
//! and styled like the chat scrollbar (`styles/scrollbar.css`).
//!
//! Two mounting modes share the same element, painter, floating glass hover
//! platter, corner clearance, fade timing and window-edge grab:
//!
//! - [`Scrollbar::attach`]: attaches to any native CSS `overflow: auto |
//!   scroll` container inside a positioned `frame`, replaces its vertical
//!   engine scrollbar, syncs thumb geometry and inset automatically on scroll
//!   and resize, flashes on user scroll / pointer enter, and drags smoothly
//!   (with track presses centering the thumb and dragging 1:1 by default).
//! - [`Scrollbar::mount`]: mounts a virtual-scroller bar for views that manage
//!   their own scroll offset (disassembly, custom lists), updated via
//!   [`ScrollbarHandle::set_view`] and driven via [`ScrollbarHandle::on_drag`].
//!
//! Hosts with specialized pointer semantics (terminal chat scrubbing, code/hex
//! views) still apply `.kit-bar` and register their edge-press handler via
//! [`Scrollbar::register_edge`], so window-right-edge presses grab every
//! scrollbar uniformly.

use std::rc::Rc;

use stencil_ui::{
	Document, Event, EventKind, NodeId, PointerButton, ScrollBehavior, Tag, TimerId,
	css::{Keyword, Length, Property as P},
};

use crate::rail::{self, Drag, Hit, Mark};

/// How long the overlay scrollbar stays visible after scrolling before fading
/// out (ms), matching the chat scrollbar.
pub const BAR_HOLD_MS: f64 = 900.0;

/// What a primary press on the bare track (outside the thumb and marks) does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackClick {
	/// Centers the thumb under the pointer and immediately drags it 1:1.
	#[default]
	Jump,
	/// Steps one viewport page toward the press.
	Page,
}

/// Callback invoked when a press at the window's right edge forwards into a
/// `.kit-bar` (`Scrollbar::edge_press`).
type EdgeFn = Rc<dyn Fn(&mut Document, &mut Event)>;
/// Callback invoked when a mark on the rail is clicked.
type MarkFn = Rc<dyn Fn(&mut Document, usize)>;
/// Callback invoked when a virtual scrollbar drags or jumps to a new offset.
type DragFn = Rc<dyn Fn(&mut Document, f64)>;

/// Edge-press handler stored on a `.kit-bar` node.
struct EdgeHandler(EdgeFn);

/// Marker stored on an attached native scroller so repeated `attach` calls
/// (e.g. inside `retain` / `sync` views) return the existing bar instead of
/// mounting duplicates.
struct Attached(ScrollbarHandle);

/// Internal state stored on a `.kit-bar` mounted by [`Scrollbar::attach`] or
/// [`Scrollbar::mount`].
struct State {
	/// Backing native scroll container (`None` for virtual scrollbars).
	scroller:    Option<NodeId>,
	/// Positioned ancestor containing both the bar and `scroller`.
	frame:       Option<NodeId>,
	/// Pending auto-fade timer (`BAR_HOLD_MS` after the last scroll/flash).
	timer:       Option<TimerId>,
	/// Bare-track press behavior.
	track_click: TrackClick,
	/// Whether the next `Scroll` event on `scroller` came from programmatic
	/// scrolling and should not flash the bar.
	quiet:       bool,
	/// Last overflow state (so first overflow can flash once).
	had:         bool,
	/// Last inset applied as `--bar-top`, `--bar-right`, `--bar-bottom` (px).
	insets:      [f32; 3],
	/// Optional callback when a rail mark is clicked.
	on_mark:     Option<MarkFn>,
	/// Optional callback when a virtual scrollbar scrolls to a new offset.
	on_drag:     Option<DragFn>,
	/// Last `(view, total, offset)` passed to a virtual scrollbar (for paging).
	virt:        (f64, f64, f64),
}

/// Namespace for mounting and interacting with the shared overlay scrollbar.
pub struct Scrollbar;

/// Lightweight handle to a mounted `.kit-bar`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarHandle {
	bar: NodeId,
}

impl Scrollbar {
	/// Attaches an overlay scrollbar inside `frame` (must be positioned, e.g.
	/// `position: relative`) tracking native scroll container `scroller`.
	///
	/// Replaces `scroller`'s vertical engine scrollbar (a horizontal one
	/// stays), wires scroll/pointer/drag/fade behavior, and registers the bar
	/// for window-right-edge presses.
	pub fn attach(doc: &mut Document, frame: NodeId, scroller: NodeId) -> ScrollbarHandle {
		Self::attach_in(doc, frame, frame, scroller)
	}

	/// Attaches a scrollbar to every scroller under `root` matching the
	/// selector list `lists`, as the pointer first enters it.
	///
	/// For lists whose markup has no place for the bar: it goes beside the
	/// scroller, so outside its mask and clip, placed in the nearest
	/// positioned ancestor. Scrollers with `scrollbar-width: none` are left
	/// alone. Until the pointer comes the engine's own bar shows.
	pub fn adopt(doc: &mut Document, root: NodeId, lists: &'static str) {
		doc.on_capture_event(root, EventKind::PointerEnter, move |doc, ev| {
			let node = ev.target;
			let style = &doc.node(node).style().computed;
			if !matches!(style.keyword(P::OverflowY), Some(Keyword::Auto | Keyword::Scroll))
				|| style.is(P::ScrollbarWidth, Keyword::None)
				|| !doc.matches(node, lists)
				|| doc
					.state::<Attached>(node)
					.is_some_and(|a| doc.contains(a.0.bar))
			{
				return;
			}
			let Some(parent) = doc.parent(node) else {
				return;
			};
			let frame = doc
				.inclusive_ancestors(parent)
				.find(|&n| {
					!doc
						.node(n)
						.style()
						.computed
						.is(P::Position, Keyword::Static)
				})
				.unwrap_or_else(|| doc.root());
			let bar = Self::attach_in(doc, parent, frame, node);
			bar.sync_flash(doc);
		});
	}

	/// [`Self::attach`] with the bar a child of `parent`, whose containing
	/// block is `frame`.
	fn attach_in(
		doc: &mut Document,
		parent: NodeId,
		frame: NodeId,
		scroller: NodeId,
	) -> ScrollbarHandle {
		if let Some(existing) = doc
			.state::<Attached>(scroller)
			.map(|a| a.0)
			.filter(|h| doc.contains(h.bar))
		{
			sync_attached(doc, existing.bar, false);
			return existing;
		}
		doc.replace_vertical_scrollbar(scroller);
		let bar = create_bar(doc, parent, Some(frame), Some(scroller));
		let handle = ScrollbarHandle { bar };
		doc.set_state(scroller, Attached(handle));
		// Watch `bar`'s own box size (never clobbers any host size observer on
		// `scroller`).
		doc.observe_size(bar, move |doc, bar, _| sync_attached(doc, bar, false));
		// The content may have changed since the pointer was last here.
		doc.on_event(bar, EventKind::PointerEnter, move |doc, _| sync_attached(doc, bar, false));
		// The bar lies beside the scroller: a wheel over it scrolls the list.
		doc.on_event(bar, EventKind::Wheel, move |doc, ev| {
			if ev.mods.primary || ev.mods.secondary || !doc.contains(scroller) {
				return;
			}
			ev.prevent();
			ev.stop();
			let at = doc.node(scroller).scroll;
			let to = (at.y + ev.delta.y).clamp(0.0, doc.max_scroll(scroller).y);
			doc.scroll_to(scroller, at.x, to, ScrollBehavior::Instant);
		});
		doc.on_event(scroller, EventKind::Scroll, move |doc, ev| {
			if ev.target != scroller {
				return;
			}
			let quiet = doc
				.state_mut::<State>(bar)
				.is_some_and(|s| std::mem::take(&mut s.quiet));
			sync_attached(doc, bar, false);
			if !ev.anchored && !quiet {
				flash_bar(doc, bar);
			}
		});
		doc.on_event(scroller, EventKind::PointerEnter, move |doc, _| {
			sync_attached(doc, bar, false);
			if doc.has_class(bar, "has") && !rail::held(doc, bar) {
				flash_bar(doc, bar);
			}
		});
		sync_attached(doc, bar, false);
		handle
	}

	/// Mounts a standalone virtual scrollbar into `parent` for views that own
	/// their scroll offset rather than using a native scroll container.
	pub fn mount(doc: &mut Document, parent: NodeId) -> ScrollbarHandle {
		let bar = create_bar(doc, parent, None, None);
		ScrollbarHandle { bar }
	}

	/// Registers a window-edge press handler on custom `.kit-bar` node `bar`
	/// (terminal grids, code views, hex views) so edge-bar forwarding treats
	/// every scrollbar identically.
	pub fn register_edge(
		doc: &mut Document,
		bar: NodeId,
		handler: impl Fn(&mut Document, &mut Event) + 'static,
	) {
		doc.set_state(bar, EdgeHandler(Rc::new(handler)));
	}

	/// Forwards a press between `bar` and the window's right edge into `bar`.
	/// Returns `true` when `bar` was overflowing and claimed the press.
	pub fn edge_press(doc: &mut Document, bar: NodeId, ev: &mut Event) -> bool {
		if doc.state::<State>(bar).and_then(|s| s.scroller).is_some() {
			sync_attached(doc, bar, false);
		}
		if !doc.has_class(bar, "has") {
			return false;
		}
		let Some(handler) = doc.state::<EdgeHandler>(bar).map(|h| Rc::clone(&h.0)) else {
			return false;
		};
		handler(doc, ev);
		true
	}
}

impl ScrollbarHandle {
	/// The `.kit-bar` element node.
	#[must_use]
	pub const fn bar(self) -> NodeId {
		self.bar
	}

	/// Adds an extra CSS class to the `.kit-bar` element (for host-specific
	/// hooks such as `.kd-mini`).
	pub fn add_class(self, doc: &mut Document, class: &str) -> Self {
		doc.add_class(self.bar, class);
		self
	}

	/// Also syncs the scrollbar whenever `content`'s box resizes (e.g. a
	/// scroller's inner canvas or virtual spacer). Never attaches to the
	/// scroller itself.
	pub fn observe_content(self, doc: &mut Document, content: NodeId) -> Self {
		let bar = self.bar;
		doc.observe_size(content, move |doc, _, _| {
			if doc.contains(bar) {
				sync_attached(doc, bar, false);
			}
		});
		self
	}

	/// Sets what pressing the bare track (outside the thumb and marks) does.
	pub fn set_track_click(self, doc: &mut Document, mode: TrackClick) -> Self {
		if let Some(s) = doc.state_mut::<State>(self.bar) {
			s.track_click = mode;
		}
		self
	}

	/// Keeps the scrollbar visible whenever its content overflows (`.always`).
	pub fn set_always(self, doc: &mut Document, on: bool) {
		doc.toggle_class(self.bar, "always", on);
	}

	/// Hides the scrollbar completely (`.never`).
	pub fn set_never(self, doc: &mut Document, on: bool) {
		doc.toggle_class(self.bar, "never", on);
	}

	/// Suppresses the fade-in flash for the next programmatic scroll on an
	/// attached scroller.
	pub fn set_quiet(self, doc: &mut Document) {
		if let Some(s) = doc.state_mut::<State>(self.bar) {
			s.quiet = true;
		}
	}

	/// Sets the tooltip shown off marks.
	pub fn set_title(self, doc: &mut Document, title: Option<&str>) {
		match title {
			Some(t) => doc.set_attr(self.bar, "title", t.to_owned()),
			None => doc.remove_attr(self.bar, "title"),
		}
	}

	/// Sets the marks painted on the rail (e.g. find hits, diagnostics).
	pub fn set_marks(self, doc: &mut Document, marks: impl IntoIterator<Item = Mark>) {
		rail::set_marks(doc, self.bar, marks);
	}

	/// Installs a callback invoked when a rail mark is clicked.
	pub fn on_mark(self, doc: &mut Document, f: impl Fn(&mut Document, usize) + 'static) -> Self {
		if let Some(s) = doc.state_mut::<State>(self.bar) {
			s.on_mark = Some(Rc::new(f));
		}
		self
	}

	/// Installs a callback invoked when a virtual scrollbar drags or jumps to
	/// a new content offset.
	pub fn on_drag(self, doc: &mut Document, f: impl Fn(&mut Document, f64) + 'static) -> Self {
		if let Some(s) = doc.state_mut::<State>(self.bar) {
			s.on_drag = Some(Rc::new(f));
		}
		self
	}

	/// Re-reads an attached scroller's layout, scroll offset and inset inside
	/// its frame, updating `.has` and the thumb geometry.
	pub fn sync(self, doc: &mut Document) {
		sync_attached(doc, self.bar, false);
	}

	/// Re-reads an attached scroller and flashes the bar once if it overflows
	/// for the first time.
	pub fn sync_flash(self, doc: &mut Document) {
		sync_attached(doc, self.bar, true);
	}

	/// Updates a virtual scrollbar's viewport, total extent and offset
	/// (in one content unit, e.g. rows or px) and toggles `.has`.
	pub fn set_view(self, doc: &mut Document, view: f64, total: f64, offset: f64) {
		let bar = self.bar;
		let has = total > view + 0.5 && view > 0.0;
		doc.toggle_class(bar, "has", has);
		if let Some(s) = doc.state_mut::<State>(bar) {
			s.virt = (view, total, offset);
			s.had = has;
		}
		if has {
			rail::set_view(doc, bar, view, total, offset);
		} else {
			rail::set_view(doc, bar, 0.0, 0.0, 0.0);
			rail::release(doc, bar);
			cancel_timer(doc, bar);
			doc.remove_class(bar, "on");
		}
	}

	/// Reveals the scrollbar for [`BAR_HOLD_MS`] before fading back out.
	pub fn flash(self, doc: &mut Document) {
		flash_bar(doc, self.bar);
	}
}

/// Creates a `.kit-bar` node in `parent`, installs [`rail`], wires its
/// pointer events and registers its edge-press handler.
fn create_bar(
	doc: &mut Document,
	parent: NodeId,
	frame: Option<NodeId>,
	scroller: Option<NodeId>,
) -> NodeId {
	let bar = doc.create(Tag::Div);
	doc.add_class(bar, "kit-bar");
	doc.set_attr(bar, "aria-hidden", "true");
	doc.append(parent, bar);
	rail::install(doc, bar, None);
	doc.set_state(bar, State {
		scroller,
		frame,
		timer: None,
		track_click: TrackClick::Jump,
		quiet: false,
		had: false,
		insets: [0.0; 3],
		on_mark: None,
		on_drag: None,
		virt: (0.0, 0.0, 0.0),
	});
	doc.on_event(bar, EventKind::PointerDown, move |doc, ev| bar_down(doc, bar, ev));
	doc.on_event(bar, EventKind::PointerMove, move |doc, ev| bar_move(doc, bar, ev));
	for kind in [EventKind::PointerUp, EventKind::PointerCancel, EventKind::LostPointerCapture] {
		doc.on_event(bar, kind, move |doc, _| bar_up(doc, bar));
	}
	doc.on_event(bar, EventKind::PointerLeave, move |doc, _| rail::hover(doc, bar, None));
	Scrollbar::register_edge(doc, bar, move |doc, ev| bar_down(doc, bar, ev));
	bar
}

/// Syncs an attached scrollbar's overflow state, inset inside its frame, and
/// thumb geometry from `scroller`.
fn sync_attached(doc: &mut Document, bar: NodeId, flash_on_first: bool) {
	let Some((scroller, frame, was_had, old_insets)) = doc
		.state::<State>(bar)
		.and_then(|s| Some((s.scroller?, s.frame?, s.had, s.insets)))
	else {
		return;
	};
	if !doc.contains(scroller) || !doc.contains(frame) {
		// Its list was rebuilt; the next one gets a bar of its own.
		doc.remove(bar);
		return;
	}
	let hidden = doc
		.node(scroller)
		.style()
		.computed
		.is(P::Visibility, Keyword::Hidden);
	let sl = doc.node(scroller).layout();
	let has_box = !hidden && sl.has_box && sl.height > 0.5 && sl.width > 0.5;
	let max = if has_box {
		doc.max_scroll(scroller)[1]
	} else {
		0.0
	};
	let has = has_box && max > 0.5;

	// Align `--bar-top`, `--bar-right`, `--bar-bottom` when `scroller` does
	// not touch an edge of `frame` (e.g. a sibling header or side sheet).
	if has_box {
		let fl = doc.node(frame).layout();
		let root = doc.root();
		let off = doc.offset_in(scroller, root) - doc.offset_in(frame, root);
		let z = doc.node(bar).style().computed.zoom().max(0.01);
		let top = ((off.y + sl.border.top - fl.border.top).max(0.0) / z).round();
		let right = (((fl.width - fl.border.right) - (off.x + sl.width - sl.border.right)).max(0.0)
			/ z)
			.round();
		let bottom =
			(((fl.height - fl.border.bottom) - (off.y + sl.height - sl.border.bottom)).max(0.0) / z)
				.round();
		let next = [top, right, bottom];
		if (next[0] - old_insets[0]).abs() > 0.5
			|| (next[1] - old_insets[1]).abs() > 0.5
			|| (next[2] - old_insets[2]).abs() > 0.5
		{
			if let Some(s) = doc.state_mut::<State>(bar) {
				s.insets = next;
			}
			let mut st = doc.style(bar);
			for (var, i) in [("--bar-top", 0), ("--bar-right", 1), ("--bar-bottom", 2)] {
				if next[i] > 0.5 {
					st.var(var, Length::Px(next[i]));
				} else if old_insets[i] > 0.5 {
					st.var(var, Length::Px(0.0));
				}
			}
		}
	}

	doc.toggle_class(bar, "has", has);
	if let Some(s) = doc.state_mut::<State>(bar) {
		s.had = has;
	}
	if has {
		let client = f64::from(doc.client_size(scroller).h);
		let total = f64::from(doc.scroll_size(scroller).h);
		let offset = f64::from(doc.node(scroller).scroll[1]);
		rail::set_view(doc, bar, client, total, offset);
		if flash_on_first && !was_had {
			flash_bar(doc, bar);
		}
	} else {
		rail::set_view(doc, bar, 0.0, 0.0, 0.0);
		rail::release(doc, bar);
		cancel_timer(doc, bar);
		doc.remove_class(bar, "on");
	}
}

/// Primary press on `.kit-bar`.
fn bar_down(doc: &mut Document, bar: NodeId, ev: &mut Event) {
	if ev.button != PointerButton::Primary {
		return;
	}
	ev.prevent();
	ev.stop();
	ev.keep_focus();
	let Some((track_click, scroller, on_mark, on_drag, virt)) = doc
		.state::<State>(bar)
		.map(|s| (s.track_click, s.scroller, s.on_mark.clone(), s.on_drag.clone(), s.virt))
	else {
		return;
	};
	flash_bar(doc, bar);
	match track_click {
		TrackClick::Jump => match rail::press_jump(doc, bar, ev) {
			Some((Hit::Mark(i), _)) => {
				if let Some(f) = on_mark {
					f(doc, i);
				}
			},
			Some((Hit::Track(_), Some(offset))) => {
				apply_offset(doc, scroller, on_drag.as_ref(), offset);
			},
			_ => {},
		},
		TrackClick::Page => match rail::press(doc, bar, ev) {
			Some(Hit::Mark(i)) => {
				if let Some(f) = on_mark {
					f(doc, i);
				}
			},
			Some(Hit::Track(at)) => {
				let (view, total, cur) = match scroller {
					Some(s) => (
						f64::from(doc.client_size(s).h),
						f64::from(doc.scroll_size(s).h),
						f64::from(doc.node(s).scroll[1]),
					),
					None => virt,
				};
				let page = (view * 0.9).max(1.0);
				let max = (total - view).max(0.0);
				let next = if at < cur { cur - page } else { cur + page }.clamp(0.0, max);
				apply_offset(doc, scroller, on_drag.as_ref(), next);
			},
			Some(Hit::Thumb) | None => {},
		},
	}
}

/// Pointer move on `.kit-bar`: drags a held thumb or updates mark hover.
fn bar_move(doc: &mut Document, bar: NodeId, ev: &Event) {
	if !rail::held(doc, bar) {
		rail::hover(doc, bar, Some(ev.y));
		return;
	}
	let Some((scroller, on_drag)) = doc
		.state::<State>(bar)
		.map(|s| (s.scroller, s.on_drag.clone()))
	else {
		return;
	};
	let Some(Drag::Thumb(offset)) = rail::drag(doc, bar, ev) else {
		return;
	};
	flash_bar(doc, bar);
	apply_offset(doc, scroller, on_drag.as_ref(), offset);
}

/// Release / cancel on `.kit-bar`.
fn bar_up(doc: &mut Document, bar: NodeId) {
	let mark = rail::release(doc, bar);
	if doc.has_class(bar, "has") {
		flash_bar(doc, bar);
	}
	if let Some(i) = mark
		&& let Some(f) = doc.state::<State>(bar).and_then(|s| s.on_mark.clone())
	{
		f(doc, i);
	}
}

/// Applies dragged or jumped `offset` to either a native scroller or a virtual
/// scrollbar's drag callback.
fn apply_offset(
	doc: &mut Document,
	scroller: Option<NodeId>,
	on_drag: Option<&DragFn>,
	offset: f64,
) {
	if let Some(s) = scroller {
		let x = doc.node(s).scroll[0];
		#[expect(clippy::cast_possible_truncation, reason = "scroll offset in px")]
		let y = offset as f32;
		doc.scroll_to(s, x, y, ScrollBehavior::Instant);
	} else if let Some(f) = on_drag {
		f(doc, offset);
	}
}

/// Cancels any pending auto-fade timer on `bar`.
fn cancel_timer(doc: &mut Document, bar: NodeId) {
	if let Some(id) = doc.state_mut::<State>(bar).and_then(|s| s.timer.take()) {
		doc.cancel_timer_for(bar, id);
	}
}

/// Adds `.on` and (re)schedules the `BAR_HOLD_MS` fade timer.
fn flash_bar(doc: &mut Document, bar: NodeId) {
	if !doc.has_class(bar, "has") {
		return;
	}
	cancel_timer(doc, bar);
	doc.add_class(bar, "on");
	let id = doc.after_for(bar, BAR_HOLD_MS, move |doc| {
		if !doc.contains(bar) {
			return;
		}
		if let Some(s) = doc.state_mut::<State>(bar) {
			s.timer = None;
		}
		if !rail::held(doc, bar) {
			doc.remove_class(bar, "on");
		}
	});
	if let Some(s) = doc.state_mut::<State>(bar) {
		s.timer = Some(id);
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use stencil_ui::{InputEvent, Modifiers, Pointer, PointerButton, Tag};

	use super::*;

	fn kit_doc() -> Document {
		let mut doc = Document::new();
		crate::install(&mut doc, &[&crate::testing::GEIST]);
		doc
	}

	fn setup_scroller(
		frame_h: f32,
		content_h: f32,
		head_h: f32,
	) -> (Document, NodeId, NodeId, ScrollbarHandle) {
		let mut doc = kit_doc();
		let css = format!(
			"html,body{{margin:0;height:100%}}.frame{{position:relative;display:flex;flex-direction:\
			 column;width:300px;height:{frame_h}px}}.head{{flex:none;height:{head_h}px}}.\
			 scroll{{flex:1;min-height:0;overflow-y:auto}}.body{{height:{content_h}px}}"
		);
		assert!(doc.add_sheet("sb-test.css", &css).is_empty());
		let body = doc.body();
		let frame = doc.create(Tag::Div);
		doc.add_class(frame, "frame");
		doc.append(body, frame);
		if head_h > 0.0 {
			let head = doc.create(Tag::Div);
			doc.add_class(head, "head");
			doc.append(frame, head);
		}
		let scroller = doc.create(Tag::Div);
		doc.add_class(scroller, "scroll");
		doc.append(frame, scroller);
		let content = doc.create(Tag::Div);
		doc.add_class(content, "body");
		doc.append(scroller, content);
		let bar = Scrollbar::attach(&mut doc, frame, scroller).observe_content(&mut doc, content);
		doc.set_viewport(400.0, 400.0, 1.0);
		for t in [0.0, 16.0] {
			doc.begin_layout_batch();
			doc.update(t);
			doc.finish_layout(|_| {});
		}
		(doc, frame, scroller, bar)
	}

	#[test]
	fn attached_scrollbar_detects_overflow_jumps_on_track_press_and_drags() {
		let (mut doc, _, scroller, bar) = setup_scroller(200.0, 2000.0, 0.0);
		assert!(doc.has_class(bar.bar(), "has"));
		let r = doc.rect(bar.bar()).raw();
		let x = r.x + r.w * 0.5;
		let mid_y = r.y + r.h * 0.5;
		doc.handle_input(InputEvent::PointerDown {
			x,
			y: mid_y,
			button: PointerButton::Primary,
			clicks: 1,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
		doc.update(32.0);
		let mid_scroll = doc.node(scroller).scroll[1];
		assert!((mid_scroll - 900.0).abs() < 30.0, "centered around halfway: {mid_scroll}");
		assert!(rail::held(&doc, bar.bar()), "track press holds the thumb for immediate drag");

		doc.handle_input(InputEvent::PointerMove {
			x,
			y: r.y + r.h,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
		doc.update(48.0);
		assert!((doc.node(scroller).scroll[1] - 1800.0).abs() < 1.0, "drags all the way to the end");
		doc.handle_input(InputEvent::PointerUp {
			x,
			y: r.y + r.h,
			button: PointerButton::Primary,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
		assert!(!rail::held(&doc, bar.bar()));
	}

	#[test]
	fn an_adopted_list_gets_one_bar_beside_it_that_goes_with_it() {
		let mut doc = kit_doc();
		let css = "html,body{margin:0}.frame{position:relative;width:300px;height:230px}.\
		           head{height:30px}.list{height:200px;overflow:auto}.body{width:600px;height:\
		           2000px}";
		assert!(doc.add_sheet("adopt.css", css).is_empty());
		let el = |doc: &mut Document, parent: NodeId, class: &str| {
			let n = doc.create(Tag::Div);
			doc.add_class(n, class);
			doc.append(parent, n);
			n
		};
		let body = doc.body();
		let frame = el(&mut doc, body, "frame");
		el(&mut doc, frame, "head");
		// An unpositioned parent, as most lists have.
		let wrap = el(&mut doc, frame, "wrap");
		let list = el(&mut doc, wrap, "list");
		el(&mut doc, list, "body");
		Scrollbar::adopt(&mut doc, body, ".list");
		doc.set_viewport(400.0, 400.0, 1.0);
		let frame_at = |doc: &mut Document, t: f64| {
			doc.begin_layout_batch();
			doc.update(t);
			doc.finish_layout(|_| {});
		};
		let to = |x: f32, y: f32| InputEvent::PointerMove {
			x,
			y,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		};
		frame_at(&mut doc, 0.0);
		for (i, y) in [100.0, 350.0, 100.0].into_iter().enumerate() {
			doc.handle_input(to(100.0, y));
			frame_at(&mut doc, 16.0 * (i + 1) as f64);
		}
		let bars = doc.query_all(".kit-bar").expect("selector");
		assert_eq!(bars.len(), 1, "entering again adds none");
		assert!(doc.has_class(bars[0], "has"));
		let r = doc.rect(bars[0]).raw();
		assert_eq!((r.y, r.bottom()), (33.0, 227.0), "spans the list, not its frame");
		assert!(doc.max_scroll(list).x > 0.0, "it still scrolls sideways");

		doc.remove(list);
		frame_at(&mut doc, 80.0);
		doc.handle_input(to(r.x + 5.0, 120.0));
		frame_at(&mut doc, 96.0);
		assert!(doc.query_all(".kit-bar").expect("selector").is_empty(), "the bar goes too");
	}

	#[test]
	fn attached_scrollbar_clears_sibling_header_inside_frame() {
		let (mut doc, _, _, bar) = setup_scroller(200.0, 1200.0, 30.0);
		let r = doc.rect(bar.bar()).raw();
		assert!(r.y >= 32.0, "bar clears 30px header + 3px end inset: y={}", r.y);
	}

	#[test]
	fn virtual_scrollbar_drags_via_callback_and_hides_when_content_fits() {
		let mut doc = kit_doc();
		assert!(
			doc.add_sheet(
				"vsb.css",
				"html,body{margin:0;height:100%}.p{position:relative;width:200px;height:200px}"
			)
			.is_empty()
		);
		let p = doc.create(Tag::Div);
		doc.add_class(p, "p");
		let body = doc.body();
		doc.append(body, p);
		let last = Rc::new(Cell::new(-1.0_f64));
		let out = Rc::clone(&last);
		let bar = Scrollbar::mount(&mut doc, p).on_drag(&mut doc, move |_, off| out.set(off));
		bar.set_view(&mut doc, 100.0, 100.0, 0.0);
		assert!(!doc.has_class(bar.bar(), "has"), "hidden when content fits");
		bar.set_view(&mut doc, 100.0, 1100.0, 0.0);
		assert!(doc.has_class(bar.bar(), "has"));
		doc.set_viewport(300.0, 300.0, 1.0);
		doc.update(0.0);
		let r = doc.rect(bar.bar()).raw();
		doc.handle_input(InputEvent::PointerDown {
			x:       r.x + r.w * 0.5,
			y:       r.y + r.h * 0.5,
			button:  PointerButton::Primary,
			clicks:  1,
			pointer: Pointer::MOUSE,
			mods:    Modifiers::default(),
		});
		assert!((last.get() - 500.0).abs() < 30.0, "jumped halfway: {}", last.get());
	}
}

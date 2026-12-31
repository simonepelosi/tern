//! Native views embedded in the document: an element whose box shows a view
//! the host draws over the document (a web page), owned by the driver
//! extension of its kind.
//!
//! The document keeps one slot per such element ([`NativeSlot`]): the
//! element and what the extension keeps for it ([`NativeView`], opaque to
//! the document). The extension keeps its native views in step with the
//! slots after every event and frame, placing each where its element shows
//! ([`Document::native_layers`]); the slot goes with its element.
//!
//! A native view mirrors its element's CSS ([`NativeLayer`]): the per-corner
//! `border-radius`, the ancestors' `overflow` clip, the opacity it composites
//! with (animations included), `pointer-events` (`none`: clicks reach the
//! document under it; `-stencil-wheel` keeps the wheel with the view and lets
//! the rest through), the paint order (views stack like their elements
//! paint), the elements marked as holes painting above it
//! ([`Document::set_native_hole`]), which the view does not cover while they
//! show (a terminal floating over a page), and what else paints above it over
//! it ([`NativeLayer::occluders`]: a menu, a dialog, a floating card), so no
//! element ever has to be listed for a view to make way. Decoration the
//! views may hide ([`Document::set_native_decor`]: a wash dimming a pane, a
//! ring around it) is no occluder.
//!
//! What a view reports reaches its element as [`EventKind::Native`] (with
//! [`Event::native`]) through [`Document::native_event`], bubbling like other
//! events.

use std::{any::Any, ops::Range, rc::Rc};

use stencil_math::{Corners, Mat4, Rect, Size};

use crate::{Document, Event, EventKind, NodeId, input::dispatch};

/// What a native view slot holds for the extension owning its kind of view
/// (a web view's address, title and requests).
pub trait NativeView: Any {
	/// The kind's name: the key dumps file the view under (`web`).
	fn kind(&self) -> &'static str;

	/// What dumps show of the view: names and values (a web view's `url` and
	/// `title`).
	fn fields(&self) -> Vec<(&'static str, String)> {
		Vec::new()
	}

	/// The slot went with its element: releases what the document holds for
	/// the view (its images).
	fn removed(self: Box<Self>, _doc: &mut Document) {}
}

impl dyn NativeView {
	/// The view as a `T`, when it is one.
	pub fn downcast_ref<T: NativeView>(&self) -> Option<&T> {
		(self as &dyn Any).downcast_ref()
	}

	/// The view as a `T`, mutably, when it is one.
	pub fn downcast_mut<T: NativeView>(&mut self) -> Option<&mut T> {
		(self as &mut dyn Any).downcast_mut()
	}
}

/// One element's native view.
pub struct NativeSlot {
	/// The element whose box the view fills.
	pub node:     NodeId,
	/// What the extension owning the view keeps for it.
	pub view:     Box<dyn NativeView>,
	/// The view has keyboard focus and shows: key presses the document's
	/// handlers leave unprevented go on to it (`input::keys::down`).
	pub keyboard: bool,
}

/// How a native view slot's element shows this frame
/// ([`Document::native_layers`]), in viewport CSS px: what an extension keeps
/// its native view in step with.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeLayer {
	/// The element.
	pub node:        NodeId,
	/// The element's box through transforms, where the view lays out; `None`
	/// while it does not show (the element is detached, undisplayed,
	/// invisible, empty or clipped away).
	pub rect:        Option<Rect>,
	/// The element's own box size (before transforms); `Size::ZERO` while it
	/// does not show.
	pub size:        Size,
	/// The element's box-to-viewport matrix (column-major, mapping `(0, 0)
	/// … size` onto the viewport) when it is more than a translation and a
	/// uniform scale (rotated, tilted in perspective, scaled unevenly);
	/// `None` when the view shows at `rect` (scaled by `zoom`).
	pub transform:   Option<Mat4>,
	/// The uniform scale the element shows at (1 unscaled) when it has no
	/// `transform`: the view keeps its layout at `size` and is drawn `zoom`
	/// times as large at `rect`.
	pub zoom:        f32,
	/// Compositor texels per untransformed CSS pixel, independently of
	/// placement.
	pub density:     f32,
	/// A running animation or transition on the element or one of its
	/// ancestors overrides a property that moves or scales it (`transform`,
	/// `translate`, `rotate`, `scale` or `zoom`): where and how large it
	/// shows is changing this frame.
	pub moving:      bool,
	/// `border-radius` per corner (top-left, top-right, bottom-right,
	/// bottom-left), in the element's own box (before `transform`).
	pub radius:      Corners,
	/// The part of `rect` the ancestors' `overflow` clips leave showing;
	/// `None` when they leave all of it.
	pub clip:        Option<Rect>,
	/// The product of the element's and its ancestors' `opacity`
	/// (animations included).
	pub alpha:       f32,
	/// `pointer-events` is neither `none` nor `-stencil-wheel`: the view
	/// takes clicks and moves; else they reach the document under it.
	pub interactive: bool,
	/// The view takes the wheel: it is `interactive`, or the element's
	/// `pointer-events` is `-stencil-wheel`.
	pub wheel:       bool,
	/// The view shows its scrollbars: the element's `scrollbar-width` is not
	/// `none`.
	pub scrollbars:  bool,
	/// A top-layer scrim covers the visible page. It blocks input and
	/// supplies its own backdrop effect over the page in the document.
	pub scrim:       bool,
	/// The holes painting above it that show (neither invisible nor faded
	/// out) and overlap what shows of it: indices into the holes
	/// [`Document::native_layers`] filled.
	pub holes:       Range<usize>,
	/// What paints above it over part of what shows, as boxes (indices into
	/// the boxes [`Document::native_layers`] filled, after the holes): those
	/// with a background, border, shadow, outline, backdrop filter, text or
	/// painted content, other than the element's own content, the holes,
	/// decoration (except a [`Self::scrim`]) and later views' elements
	/// (a box inside another listed is left out). A
	/// view drawn above the document would hide them, so it has to make way
	/// while any is there; one the document draws itself takes no input
	/// there.
	pub occluders:   Range<usize>,
}

impl NativeLayer {
	/// Whether anything paints above it over what shows
	/// ([`Self::occluders`]).
	pub const fn occluded(&self) -> bool {
		self.occluders.start < self.occluders.end
	}
}

/// An element marked as a hole ([`Document::set_native_hole`]) a native view
/// does not cover ([`NativeLayer::holes`]), or a box painting over it
/// ([`NativeLayer::occluders`]), in viewport CSS px.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeHole {
	/// What shows of its box through transforms.
	pub rect:   Rect,
	/// Its `border-radius` per corner (top-left, top-right, bottom-right,
	/// bottom-left).
	pub radius: Corners,
}

/// A document's native view slots and holes.
#[derive(Default)]
pub struct NativeViews {
	/// The slots, in the order they were embedded.
	pub(crate) slots: Vec<NativeSlot>,
	/// The elements marked as holes ([`Document::set_native_hole`]).
	pub(crate) holes: Vec<NodeId>,
	/// Bumped whenever `holes` changes.
	pub(crate) holed: u64,
	/// The elements marked as decoration ([`Document::set_native_decor`]).
	pub(crate) decor: Vec<NodeId>,
}

impl Document {
	/// Every native view slot, in the order they were embedded.
	pub fn native_slots(&self) -> &[NativeSlot] {
		&self.native_views.slots
	}

	/// Element `node`'s native view slot.
	pub fn native_slot(&self, node: NodeId) -> Option<&NativeSlot> {
		self.native_views.slots.iter().find(|s| s.node == node)
	}

	/// Element `node`'s native view slot, mutably.
	pub fn native_slot_mut(&mut self, node: NodeId) -> Option<&mut NativeSlot> {
		self.native_views.slots.iter_mut().find(|s| s.node == node)
	}

	/// Element `node`'s native view slot, given one holding `view()` when it
	/// has none.
	pub fn native_slot_or_embed(
		&mut self,
		node: NodeId,
		view: impl FnOnce() -> Box<dyn NativeView>,
	) -> &mut NativeSlot {
		let slots = &mut self.native_views.slots;
		let at = if let Some(at) = slots.iter().position(|s| s.node == node) {
			at
		} else {
			slots.push(NativeSlot { node, view: view(), keyboard: false });
			slots.len() - 1
		};
		&mut slots[at]
	}

	/// Removes element `node`'s native view slot, handing back its view
	/// (removing the element does too, see [`NativeView::removed`]).
	pub fn unembed_native(&mut self, node: NodeId) -> Option<Box<dyn NativeView>> {
		let slots = &mut self.native_views.slots;
		let at = slots.iter().position(|s| s.node == node)?;
		Some(slots.remove(at).view)
	}

	/// Marks element `node` as a hole in the native views it paints above
	/// (`true`) or unmarks it: the views do not cover it ([`NativeHole`])
	/// while it shows, neither `visibility: hidden` nor faded out to nothing
	/// (its and its ancestors' opacity), so one shown on hover or fading out
	/// leaves the pointer with the view while it is not there to see.
	pub fn set_native_hole(&mut self, node: NodeId, hole: bool) {
		let holes = &mut self.native_views.holes;
		let at = holes.iter().position(|&n| n == node);
		match (at, hole) {
			(None, true) => holes.push(node),
			(Some(at), false) => {
				holes.swap_remove(at);
			},
			_ => return,
		}
		self.native_views.holed += 1;
		self.mark_paint(node);
	}

	/// Whether element `node` is a hole in the native views it paints above
	/// ([`Document::set_native_hole`]).
	pub fn is_native_hole(&self, node: NodeId) -> bool {
		self.native_views.holes.contains(&node)
	}

	/// Marks element `node` as decoration over the native views it paints
	/// above (`true`) or unmarks it: a wash or a ring a view drawn above the
	/// document may hide, so neither it nor its content occludes one
	/// ([`NativeLayer::occluders`]). A view the document draws shows it as
	/// painted. A decorative top layer spanning the visible view is a
	/// [`NativeLayer::scrim`] instead: it blocks input and composites
	/// over the page. An explicit hole ([`Self::set_native_hole`]) still
	/// cuts through.
	pub fn set_native_decor(&mut self, node: NodeId, decor: bool) {
		let marks = &mut self.native_views.decor;
		let at = marks.iter().position(|&n| n == node);
		match (at, decor) {
			(None, true) => marks.push(node),
			(Some(at), false) => {
				marks.swap_remove(at);
			},
			_ => return,
		}
		self.mark_paint(node);
	}

	/// Fills `layers` with how every native view slot's element shows now
	/// (the slots whose element does not paint first, in slot order; then
	/// the rest in paint order, back to front: native views stack that way)
	/// and `holes` with the [`NativeLayer::holes`] they index. Reads the
	/// last paint's order while nothing changed since, else works it out;
	/// the buffers keep their capacity.
	pub fn native_layers(&mut self, layers: &mut Vec<NativeLayer>, holes: &mut Vec<NativeHole>) {
		crate::paint::native_view::layers(self, layers, holes);
	}

	/// Whether a native view has the keyboard ([`NativeSlot::keyboard`]):
	/// key presses the document's handlers leave unprevented go on to it.
	pub(crate) fn native_keyboard(&self) -> bool {
		self
			.native_views
			.slots
			.iter()
			.any(|s| s.keyboard && self.layer_allows(s.node))
	}

	/// Drops the slots, holes and decoration of removed elements, the slots'
	/// views releasing what they hold ([`NativeView::removed`]).
	pub(crate) fn prune_native_views(&mut self) {
		let nodes = &self.nodes;
		let views = &mut self.native_views;
		let holes = views.holes.len();
		views.holes.retain(|&n| nodes.contains_key(n));
		if views.holes.len() != holes {
			views.holed += 1;
		}
		views.decor.retain(|&n| nodes.contains_key(n));
		if views.slots.iter().all(|s| nodes.contains_key(s.node)) {
			return;
		}
		tracing::debug!("removed elements' native view slots pruned");
		let mut gone = Vec::new();
		let mut at = 0;
		while at < views.slots.len() {
			if nodes.contains_key(views.slots[at].node) {
				at += 1;
			} else {
				gone.push(views.slots.remove(at).view);
			}
		}
		for view in gone {
			view.removed(self);
		}
	}
}

impl Document {
	/// Delivers what element `node`'s native view reported:
	/// [`EventKind::Native`] with `payload` ([`Event::native`]) runs at `node`
	/// and bubbles. Returns whether a handler ran.
	pub fn native_event(&mut self, node: NodeId, payload: Rc<dyn Any>) -> bool {
		let mut dispatched = Event::new(EventKind::Native, node);
		dispatched.native = Some(payload);
		dispatch::dispatch(self, &mut dispatched)
	}
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	use stencil_math::{Corners, Rect, Size};

	use super::*;
	use crate::Tag;

	/// A test view.
	struct Pane;

	impl NativeView for Pane {
		fn kind(&self) -> &'static str {
			"pane"
		}
	}

	#[test]
	fn slots_go_with_their_element() {
		let mut doc = Document::new();
		let page = doc.create(Tag::Div);
		doc.append(doc.body(), page);
		doc.native_slot_or_embed(page, || Box::new(Pane));
		doc.native_slot_or_embed(page, || unreachable!("it has one"));
		assert_eq!(doc.native_slots().len(), 1);
		assert!(
			doc.native_slot(page)
				.is_some_and(|s| s.view.downcast_ref::<Pane>().is_some())
		);
		doc.remove(page);
		assert!(doc.native_slots().is_empty());
	}

	/// A 400×300 document whose body holds `.stage` (overflow hidden) and a
	/// page element `page` with a native view, placed by `page_css`.
	fn scene(page_css: &str) -> (Document, NodeId, NodeId) {
		let mut doc = Document::new();
		doc.set_viewport(400.0, 300.0, 1.0);
		let body = doc.body();
		doc.set_style(body, "margin:0");
		let stage = doc.create(Tag::Div);
		doc.set_style(stage, "position:relative;width:400px;height:300px;overflow:hidden");
		doc.append(body, stage);
		let page = doc.create(Tag::Div);
		doc.set_style(page, page_css);
		doc.append(stage, page);
		doc.native_slot_or_embed(page, || Box::new(Pane));
		(doc, stage, page)
	}

	/// `doc`'s layers and holes (with the occluders).
	fn derive(doc: &mut Document) -> (Vec<NativeLayer>, Vec<NativeHole>) {
		let (mut layers, mut holes) = (Vec::new(), Vec::new());
		doc.native_layers(&mut layers, &mut holes);
		(layers, holes)
	}

	#[test]
	fn a_view_mirrors_corners_clip_opacity_and_pointer_events() {
		let (mut doc, stage, page) = scene(
			"position:absolute;left:300px;top:200px;width:200px;height:150px;border-radius:0 0 12px \
			 12px;opacity:.5;pointer-events:none",
		);
		doc.set_style(stage, "position:relative;width:400px;height:300px;overflow:hidden;opacity:.5");
		let (layers, _) = derive(&mut doc);
		let layer = &layers[0];
		assert_eq!(layer.rect, Some(Rect::new(300.0, 200.0, 200.0, 150.0)));
		assert_eq!(layer.radius, Corners::new(0.0, 0.0, 12.0, 12.0), "per corner");
		assert_eq!(layer.clip, Some(Rect::new(300.0, 200.0, 100.0, 100.0)), "the stage clips it");
		assert!((layer.alpha - 0.25).abs() < 1e-6, "own and ancestors' opacity multiply");
		assert!(!layer.interactive && !layer.wheel);
		doc.set_style(
			stage,
			"position:relative;width:400px;height:300px;pointer-events:-stencil-wheel",
		);
		doc.set_style(page, "position:absolute;width:100px;height:100px");
		let layer = derive(&mut doc).0.remove(0);
		assert!(!layer.interactive && layer.wheel, "the wheel alone stays with the view");
		doc.set_style(stage, "position:relative;width:400px;height:300px;pointer-events:none");
		doc.set_style(page, "position:absolute;width:100px;height:100px;pointer-events:auto");
		let layer = derive(&mut doc).0.remove(0);
		assert!(layer.interactive, "pointer-events inherits and can be turned back on");
		assert_eq!(layer.clip, None, "nothing clips it now");
		assert!(layer.scrollbars);
		doc.set_style(page, "position:absolute;width:100px;height:100px;scrollbar-width:none");
		assert!(!derive(&mut doc).0[0].scrollbars, "scrollbar-width:none hides the view's bars");
	}

	#[test]
	fn a_running_animation_fades_the_view() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		doc.update(0.0);
		let fade = crate::anim::Keyframe::new().set(crate::css::Property::Opacity, 0.2);
		doc.animate(page, vec![fade.clone(), fade], crate::anim::Timing {
			duration: 1000.0,
			..crate::anim::Timing::default()
		});
		doc.update(100.0);
		assert!((derive(&mut doc).0[0].alpha - 0.2).abs() < 1e-3);
	}

	#[test]
	fn a_view_under_a_running_scale_animation_reports_moving() {
		let (mut doc, stage, _) = scene("width:100px;height:100px");
		doc.update(0.0);
		let scale = |s| {
			crate::anim::Keyframe::new()
				.set(crate::css::Property::Scale, crate::css::Transform::scale(s))
		};
		doc.animate(stage, vec![scale(1.0), scale(2.0)], crate::anim::Timing {
			duration: 1000.0,
			..crate::anim::Timing::default()
		});
		doc.update(500.0);
		assert!(derive(&mut doc).0[0].moving, "the ancestor's running scale moves the view");
		doc.update(2000.0);
		assert!(!derive(&mut doc).0[0].moving, "once it ended the view rests");
	}

	#[test]
	fn holes_cut_only_where_they_float_above_and_overlap() {
		let (mut doc, stage, page) = scene("position:absolute;left:0;top:0;width:200px;height:200px");
		let hole = |doc: &mut Document, css: &str| {
			let node = doc.create(Tag::Div);
			doc.set_style(node, css);
			doc.set_native_hole(node, true);
			doc.append(stage, node);
			node
		};
		let over = hole(
			&mut doc,
			"position:absolute;left:150px;top:150px;width:100px;height:100px;border-radius:8px",
		);
		hole(&mut doc, "position:absolute;left:300px;top:0;width:50px;height:50px");
		let under = hole(&mut doc, "position:absolute;left:10px;top:10px;width:40px;height:40px");
		doc.set_style(
			under,
			"position:absolute;left:10px;top:10px;width:40px;height:40px;z-index:-1",
		);
		let (layers, holes) = derive(&mut doc);
		let cut = &holes[layers[0].holes.clone()];
		assert_eq!(cut.len(), 1, "the one beside it and the one under it do not cut");
		assert_eq!(cut[0].rect, Rect::new(150.0, 150.0, 100.0, 100.0));
		assert_eq!(cut[0].radius, Corners::splat(8.0));
		// Over the same paint order, the mark alone decides.
		doc.set_native_hole(over, false);
		assert!(derive(&mut doc).0[0].holes.is_empty(), "unmarked, it cuts nothing");
		doc.set_native_hole(over, true);
		assert_eq!(derive(&mut doc).0[0].holes.len(), 1, "marked again, it cuts");
		doc.set_style(page, "position:absolute;left:0;top:0;width:200px;height:200px;z-index:1");
		let (layers, _) = derive(&mut doc);
		assert!(layers[0].holes.is_empty(), "painting above them, nothing cuts it");
		doc.remove(over);
		assert!(!doc.is_native_hole(over), "a removed element is no hole");
	}

	#[test]
	fn a_hole_cuts_only_while_it_shows() {
		let (mut doc, stage, _) = scene("position:absolute;left:0;top:0;width:200px;height:200px");
		let wrap = doc.create(Tag::Div);
		doc.append(stage, wrap);
		let hole = doc.create(Tag::Div);
		let at = "position:absolute;left:50px;top:50px;width:100px;height:100px;background:#fff";
		doc.set_native_hole(hole, true);
		doc.append(wrap, hole);
		let cuts = |doc: &mut Document| {
			let (layers, holes) = derive(doc);
			(holes[layers[0].holes.clone()].len(), layers[0].occluded())
		};
		doc.set_style(hole, at);
		assert_eq!(cuts(&mut doc), (1, false), "shown, it cuts through the page");
		doc.set_style(hole, format!("{at};opacity:0"));
		assert_eq!(cuts(&mut doc), (0, false), "faded out, the page keeps the pointer there");
		doc.set_style(hole, at);
		doc.set_style(wrap, "opacity:0");
		assert_eq!(cuts(&mut doc), (0, false), "an ancestor faded out fades it");
		doc.set_style(wrap, "");
		doc.set_style(hole, format!("{at};visibility:hidden"));
		assert_eq!(cuts(&mut doc), (0, false), "invisible, it cuts nothing");
		let child = doc.create(Tag::Div);
		doc.set_style(child, "position:absolute;inset:0;visibility:visible;background:#000");
		doc.append(hole, child);
		assert_eq!(cuts(&mut doc), (0, true), "what shows inside an invisible hole covers the page");
	}

	#[test]
	fn whatever_paints_above_and_overlaps_occludes() {
		let (mut doc, stage, page) = scene("position:absolute;left:0;top:0;width:200px;height:200px");
		let child = doc.create(Tag::Div);
		doc.set_style(child, "position:absolute;inset:0;background:#fff");
		doc.append(page, child);
		assert!(!derive(&mut doc).0[0].occluded(), "its own content is under it");
		let above = |doc: &mut Document, css: &str| {
			let node = doc.create(Tag::Div);
			doc.set_style(node, css);
			doc.append(stage, node);
			node
		};
		let shell = above(&mut doc, "position:absolute;inset:0");
		assert!(!derive(&mut doc).0[0].occluded(), "a box painting nothing covers nothing");
		let beside = above(
			&mut doc,
			"position:absolute;left:250px;top:0;width:100px;height:100px;background:#000",
		);
		assert!(!derive(&mut doc).0[0].occluded(), "beside it");
		doc.set_style(beside, "position:absolute;left:150px;top:0;width:100px;height:100px");
		assert!(!derive(&mut doc).0[0].occluded(), "transparent");
		doc.append_text(beside, "menu");
		assert!(derive(&mut doc).0[0].occluded(), "its text paints over the page");
		doc.set_style(
			beside,
			"position:absolute;left:150px;top:0;width:100px;height:100px;opacity:0",
		);
		assert!(!derive(&mut doc).0[0].occluded(), "faded out");
		doc.set_native_hole(beside, true);
		doc.set_style(beside, "position:absolute;left:150px;top:0;width:100px;height:100px");
		assert!(!derive(&mut doc).0[0].occluded(), "a hole cuts through instead");
		doc.set_native_hole(beside, false);
		doc.set_native_decor(beside, true);
		assert!(!derive(&mut doc).0[0].occluded(), "decoration the view may hide");
		let wash = above(
			&mut doc,
			"position:absolute;inset:0;background:#000;opacity:.2;pointer-events:none",
		);
		let ring = doc.create(Tag::Div);
		doc.set_style(ring, "position:absolute;inset:0;border:1px solid red");
		doc.append(wash, ring);
		assert!(derive(&mut doc).0[0].occluded(), "a wash over it is cover");
		doc.set_native_decor(wash, true);
		assert!(!derive(&mut doc).0[0].occluded(), "nor is its content");
		doc.remove(wash);
		doc.remove(beside);
		let card = doc.create(Tag::Div);
		doc.set_style(
			card,
			"position:absolute;left:20px;top:20px;width:50px;height:50px;border:1px solid red",
		);
		doc.append(shell, card);
		let (layers, boxes) = derive(&mut doc);
		let cover = &boxes[layers[0].occluders.clone()];
		assert_eq!(cover.len(), 1, "a bordered card inside a bare shell");
		assert_eq!(cover[0].rect, Rect::new(20.0, 20.0, 52.0, 52.0), "its border box");
		doc.set_style(page, "position:absolute;left:0;top:0;width:200px;height:200px;z-index:1");
		assert!(!derive(&mut doc).0[0].occluded(), "painting above it all, nothing covers it");
	}

	/// An effect layer over a page covers it only while it draws something.
	#[test]
	fn a_blank_painted_layer_covers_nothing() {
		struct Fx(bool);
		impl crate::Painted for Fx {
			fn paint(&mut self, _: &mut crate::PaintCx<'_>) {}

			fn blank(&self) -> bool {
				!self.0
			}
		}
		let (mut doc, stage, _) = scene("position:absolute;left:0;top:0;width:200px;height:200px");
		let fx = doc.create(Tag::Div);
		doc.set_style(fx, "position:absolute;inset:0;pointer-events:none");
		doc.append(stage, fx);
		doc.set_painted(fx, Fx(false));
		assert!(!derive(&mut doc).0[0].occluded(), "between effects");
		doc.update_painted::<Fx, _>(fx, |fx| fx.0 = true);
		assert!(derive(&mut doc).0[0].occluded(), "drawing a trail over it");
	}

	#[test]
	fn views_stack_in_paint_order() {
		let (mut doc, stage, back) = scene("position:absolute;width:100px;height:100px;z-index:2");
		let front = doc.create(Tag::Div);
		doc.set_style(front, "position:absolute;width:100px;height:100px;z-index:1");
		doc.append(stage, front);
		doc.native_slot_or_embed(front, || Box::new(Pane));
		let order = |doc: &mut Document| derive(doc).0.iter().map(|l| l.node).collect::<Vec<_>>();
		assert_eq!(order(&mut doc), [front, back], "z-index, not embedding order");
		doc.set_style(front, "position:absolute;width:100px;height:100px;z-index:3");
		assert_eq!(order(&mut doc), [back, front]);
		doc.set_style(back, "display:none");
		let (layers, _) = derive(&mut doc);
		assert_eq!(layers[0].node, back, "views whose element does not paint come first");
		assert_eq!(layers[0].rect, None);
	}

	#[test]
	fn a_uniform_scale_is_a_zoom_and_a_tilt_a_transform() {
		let (mut doc, _, page) = scene(
			"position:absolute;left:10px;top:20px;width:1280px;height:800px;transform-origin:0 \
			 0;transform:scale(.25)",
		);
		let layer = derive(&mut doc).0.remove(0);
		assert_eq!(layer.transform, None);
		assert!((layer.zoom - 0.25).abs() < 1e-6);
		assert_eq!(layer.size, Size::new(1280.0, 800.0), "the view keeps its layout size");
		assert_eq!(layer.rect, Some(Rect::new(10.0, 20.0, 320.0, 200.0)));
		doc.set_style(
			page,
			"position:absolute;width:400px;height:200px;transform:perspective(1400px) rotateY(-4deg)",
		);
		let layer = derive(&mut doc).0.remove(0);
		assert!(layer.transform.is_some());
		assert_eq!(layer.zoom, 1.0);
		doc.set_style(page, "position:absolute;width:400px;height:200px;transform:scale(.5, .25)");
		assert!(derive(&mut doc).0[0].transform.is_some(), "an uneven scale is no uniform zoom");
	}

	#[test]
	fn rotating_a_wide_native_view_does_not_magnify_its_raster() {
		let (mut doc, ..) = scene(
			"position:absolute;left:100px;top:100px;width:80px;height:20px;transform:rotate(90deg)",
		);
		doc.set_viewport(400.0, 300.0, 2.0);
		let layer = derive(&mut doc).0.remove(0);
		let rect = layer.rect.expect("rotated page on screen");
		assert!((rect.w - 20.0).abs() < 1e-4 && (rect.h - 80.0).abs() < 1e-4);
		assert!((layer.density - 2.0).abs() < 1e-4, "a rotation preserves texel density");
	}

	#[test]
	fn native_rect_uses_snapped_edges_and_detaches_at_zero_composited_alpha() {
		let (mut doc, stage, _) =
			scene("position:absolute;left:10.4px;top:20.6px;width:40.4px;height:10.6px");
		let layer = derive(&mut doc).0.remove(0);
		assert_eq!(layer.rect, Some(Rect::new(10.0, 21.0, 41.0, 10.0)));
		assert_eq!(layer.size, Size::new(41.0, 10.0));
		doc.style(stage).text(crate::css::Property::Opacity, "0");
		assert!(derive(&mut doc).0[0].rect.is_none());
	}

	#[test]
	fn reports_bubble_to_handlers() {
		let mut doc = Document::new();
		let log = Rc::new(RefCell::new(Vec::new()));
		let page = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, page);
		let out = log.clone();
		doc.on(body, EventKind::Native, move |_, ev| {
			out.borrow_mut().extend(ev.native::<u32>().copied());
		});
		assert!(doc.native_event(page, Rc::new(7_u32)));
		assert!(doc.native_event(page, Rc::new("other")));
		assert_eq!(*log.borrow(), [7], "handlers read the payloads they know");
	}
}

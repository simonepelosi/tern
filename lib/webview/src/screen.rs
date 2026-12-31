//! A web view element's screen: the child the window's driver keeps last in
//! the element (`div.web-screen`, absolutely positioned over it, its corners
//! the element's), where the document draws the page: the latest frame of a
//! page that shows in the document ([`WebSlot::in_scene`], [`WebSlot::frame`],
//! stretched over the element's box), else, while the page is covered
//! ([`WebSlot::covered`]), its still, blurred by its veil (`div.web-veil`)
//! unless a scrim supplies the backdrop effect. Being last in the element,
//! it draws over the element's own content (a placeholder card, the still the
//! app draws for a frozen page), and under whatever the document paints
//! above the element, as the page would show there.
//!
//! The driver makes it the first time the page shows in the document or is
//! covered ([`sync`]); unembedding the page removes it.

use stencil_platform::WebPixels;
use stencil_ui::{
	AttrValue, Document, NodeId, PaintCx, Painted, Tag,
	gfx::{self, ImageData, ImageFormat},
};

use crate::{WebDocument, WebSlot};

/// The screen's style: over the element's padding box (the element is its
/// containing block) with its corners, passing the pointer through.
const STYLE: &str =
	"position:absolute;inset:0;border-radius:inherit;pointer-events:none;overflow:hidden";
/// The style of the screen's veil (`div.web-veil`, its one child), over what
/// the screen draws: it blurs that in while the page is covered
/// ([`VEILED`]), its edges sharp.
const VEIL: &str = "position:absolute;inset:0;pointer-events:none;transition:backdrop-filter .24s";
/// [`VEIL`] while the page is covered.
const VEILED: &str = "position:absolute;inset:0;pointer-events:none;transition:backdrop-filter \
                      .24s;-webkit-backdrop-filter:blur(12px);backdrop-filter:blur(12px)";

/// Brings element `node`'s screen in step with its slot: made when the page
/// first shows in the document or is covered, kept the element's last child
/// (an app appending content after it would draw over the page), blurred
/// while covered unless the cover is itself a scrim.
pub fn sync(doc: &mut Document, node: NodeId, scrim: bool) {
	let Some(slot) = doc.web_slot(node) else {
		return;
	};
	let veil = slot.covered && !slot.in_scene && !scrim;
	let needed = slot.covered || slot.in_scene;
	let (screen, blurred) = match slot.screen.filter(|&(s, _)| doc.parent(s) == Some(node)) {
		Some(screen) => screen,
		None if needed => (make(doc, node), false),
		None => return,
	};
	if doc.children(node).last() != Some(&screen) {
		doc.append(node, screen);
	}
	if blurred != veil {
		if let Some(&child) = doc.children(screen).first() {
			doc.set_style(child, if veil { VEILED } else { VEIL });
		}
		if let Some(slot) = slot_mut(doc, node) {
			slot.screen = Some((screen, veil));
		}
	}
}

/// Repaints element `node`'s screen, when it has one: its still or what it
/// shows changed.
pub fn repaint(doc: &mut Document, node: NodeId) {
	if let Some((screen, _)) = doc.web_slot(node).and_then(|s| s.screen)
		&& doc.contains(screen)
	{
		doc.mark_paint(screen);
	}
}

/// Makes `pixels`, a new frame of element `node`'s page, the one its screen
/// draws; the frame before goes (the engine has its buffer back once the
/// GPU no longer draws it). Dropped unless the page shows in the document.
pub fn show(doc: &mut Document, node: NodeId, pixels: WebPixels) {
	if !doc.web_slot(node).is_some_and(|s| s.in_scene) {
		return;
	}
	#[cfg(target_os = "macos")]
	let external = matches!(pixels, WebPixels::Surface { .. });
	// Fast path: rewrite dirty regions (or a same-size still) in place on the
	// existing GPU texture instead of reallocating and re-uploading unchanged
	// texels. An engine's own buffer is never written, nor is a frame retired by
	// `Clear`: the slot has none then.
	let existing_mutable = doc.web_slot(node).and_then(|s| {
		#[cfg(target_os = "macos")]
		if s.external_frame {
			return None;
		}
		s.frame
	});
	let (key, size) = match pixels {
		#[cfg(target_os = "macos")]
		WebPixels::Clear => {
			if let Some((key, _)) = slot_mut(doc, node).and_then(|s| {
				s.external_frame = false;
				s.frame.take()
			}) {
				doc.remove_image(key);
				repaint(doc, node);
			}
			return;
		},
		WebPixels::Patch(patch) => {
			let Some((key, size)) = existing_mutable else {
				return;
			};
			if size != [patch.width, patch.height] || patch.regions.is_empty() {
				return;
			}
			for (rect, bytes) in patch.regions {
				let region = gfx::ImageRegion {
					x:      rect.x,
					y:      rect.y,
					width:  rect.width,
					height: rect.height,
				};
				doc.update_image(key, region, &bytes, rect.width as usize * 4);
			}
			replaced(doc, node);
			return;
		},
		WebPixels::Still(still) => {
			let size = [still.width, still.height];
			if let Some((key, _)) = existing_mutable.filter(|&(_, old)| old == size) {
				let region =
					gfx::ImageRegion { x: 0, y: 0, width: still.width, height: still.height };
				doc.update_image(key, region, &still.rgba, still.width as usize * 4);
				replaced(doc, node);
				return;
			}
			let image = ImageData {
				width:  still.width,
				height: still.height,
				format: ImageFormat::Rgba8Premul,
				bytes:  still.rgba,
			};
			(doc.add_image_for(node, image), size)
		},
		#[cfg(target_os = "macos")]
		WebPixels::Surface { surface, release } => {
			let image = gfx::ExternalImage::iosurface(surface, move || drop(release));
			let size = image.size();
			(doc.add_external_image(image), size)
		},
	};
	let old = slot_mut(doc, node).and_then(|s| {
		#[cfg(target_os = "macos")]
		{
			s.external_frame = external;
		}
		s.frame.replace((key, size))
	});
	if let Some((old, _)) = old {
		doc.remove_image(old);
		replaced(doc, node);
	} else {
		sync(doc, node, false);
		repaint(doc, node);
	}
}

/// Repaints element `node`'s screen, whose frame another took the place of:
/// it stretches over the same box and changes no geometry or accessible
/// content ([`sync`] records any tree or style edits). Keeps normal
/// invalidation for a screen the app exposed.
fn replaced(doc: &mut Document, node: NodeId) {
	sync(doc, node, false);
	if let Some((screen, _)) = doc.web_slot(node).and_then(|s| s.screen)
		&& matches!(doc.attr(screen, "aria-hidden"), Some(AttrValue::Str(v)) if v == "true")
	{
		doc.mark_repaint(screen);
	} else {
		repaint(doc, node);
	}
}

/// Makes element `node`'s screen, last in it.
fn make(doc: &mut Document, node: NodeId) -> NodeId {
	let screen = doc.create(Tag::Div);
	doc.add_class(screen, "web-screen");
	doc.set_attr(screen, "aria-hidden", "true");
	doc.set_style(screen, STYLE);
	doc.set_painted(screen, Screen { page: node });
	let veil = doc.create(Tag::Div);
	doc.add_class(veil, "web-veil");
	doc.set_style(veil, VEIL);
	doc.append(screen, veil);
	doc.append(node, screen);
	if let Some(slot) = slot_mut(doc, node) {
		slot.screen = Some((screen, false));
	}
	screen
}

/// Element `node`'s web view slot, mutably.
fn slot_mut(doc: &mut Document, node: NodeId) -> Option<&mut WebSlot> {
	doc.native_slot_mut(node)?.view.downcast_mut()
}

/// Draws page `page` where it shows: its latest frame stretched over the
/// box while it shows in the document (and the app does not hide it), else
/// its still while covered, anchored at the top-left and scaled to cover the
/// box (the screen clips it).
struct Screen {
	/// The page's element.
	page: NodeId,
}

impl Painted for Screen {
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		// Covering scales the still past the box.
		None
	}

	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(slot) = cx.doc.web_slot(self.page) else {
			return;
		};
		let r = cx.content.raw();
		if slot.in_scene {
			let Some(image) = slot
				.frame
				.filter(|_| !slot.hidden)
				.and_then(|(key, _)| cx.image(key))
			else {
				return;
			};
			let radii = cx.radii();
			cx.scene.image(r, radii, image, 1.0, gfx::Sampling::Linear);
			return;
		}
		let Some((key, [w, h])) = slot.still.filter(|_| slot.covered) else {
			return;
		};
		let Some(image) = cx.image(key) else {
			return;
		};
		let (w, h) = (w as f32, h as f32);
		if w <= 0.0 || h <= 0.0 {
			return;
		}
		let cover = (r.w / w).max(r.h / h);
		let rect = gfx::Rect { w: w * cover, h: h * cover, ..r };
		cx.scene
			.image(rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
	}
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn retiring_the_screen_drops_its_frame_and_allows_a_fresh_one() {
	let mut doc = Document::new();
	let node = doc.create(Tag::Div);
	doc.append(doc.body(), node);
	doc.embed_web(node, "https://example.com/");
	doc.set_web_in_scene(node, true);
	let frame = || {
		WebPixels::Still(stencil_platform::WebViewSnapshot {
			width:  1,
			height: 1,
			rgba:   vec![255; 4],
		})
	};
	show(&mut doc, node, frame());
	let old = doc.web_slot(node).unwrap().frame.unwrap().0;
	show(&mut doc, node, WebPixels::Clear);
	assert!(doc.web_slot(node).unwrap().frame.is_none());
	assert!(
		doc.images
			.get(&old)
			.is_none_or(|image| image.size == [0, 0])
	);
	// A patch of the retired frame that comes late has nothing to go into.
	let patch = stencil_platform::WebPatch {
		width:   1,
		height:  1,
		regions: vec![(stencil_platform::WebRect { x: 0, y: 0, width: 1, height: 1 }, vec![9; 4])],
	};
	show(&mut doc, node, WebPixels::Patch(patch));
	assert!(doc.web_slot(node).unwrap().frame.is_none());
	assert!(
		doc.images
			.get(&old)
			.is_none_or(|image| image.size == [0, 0])
	);
	show(&mut doc, node, frame());
	assert_ne!(doc.web_slot(node).unwrap().frame.unwrap().0, old);
}

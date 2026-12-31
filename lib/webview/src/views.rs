//! The document's web views ([`WebDocument::embed_web`]) as the window's
//! native ones ([`Host::create_webview`]), and how each shows.
//!
//! Two paths keep them in step. [`Views::sync`], after every event,
//! wake and frame, carries the document's requests: it creates and destroys
//! views (making a view again in its slot's store when that changes),
//! loads addresses, passes on history, focus, snapshot and Web Inspector
//! requests and website data erasures, and (on hosts whose views do not
//! move with the frame) hides views the app hid right away. Geometry is
//! the frame's: [`Views::stage`] works out every view's [`WebLook`] from
//! the paint order and computed style ([`WebDocument::web_layers`]) and
//! [`Views::push`] hands the host what changed (rectangles, looks,
//! visibility, stacking order), inside the
//! transaction the window presents that frame in, so a page never moves a
//! frame ahead of the chrome drawn around it.
//!
//! A page something painting above it overlaps ([`WebLayer::occluders`]) is
//! covered ([`WebSlot::covered`](crate::WebSlot::covered)): a shown page that
//! takes stills keeps showing until a fresh still arrives (at most
//! [`COVER_WAIT_MS`]), so the cover starts from the page as it last showed;
//! the element's screen ([`crate::screen`]) then draws it blurred and, from
//! the frame after (once that frame painted the still), the native view stays
//! out of sight, live where it was, until nothing overlaps it any more.
//! A scrim supplies its own backdrop effect and leaves the page visible
//! but noninteractive if no still arrives. A
//! still drawn over a box of another size stretches to cover it, the page
//! zoomed and shifted, so a page covered at another size than its still's
//! (its element resized under the cover, or it showed covered) lays out at
//! its element's size out of sight and has its still taken again once that
//! size holds for [`RETAKE_MS`].
//!
//! A page the host draws in the document ([`Host::webview_in_scene`]: its
//! engine renders offscreen and each frame reaches the element's screen) is
//! never covered nor stood in for: the document draws it wherever and
//! however its element shows. Its native view stays placed for input alone,
//! its holes widened by the boxes painting over it ([`WebLayer::occluders`]),
//! so the pointer there reaches the document.
//!
//! Frozen views ([`WebDocument::set_web_frozen`]) stay where they were,
//! invisible and taking no input, while the document draws a still. On hosts
//! that cannot show a web view transformed or translucent ([`Caps`]), such
//! a page shows as a still the driver refreshes every
//! [`STAND_IN_REFRESH_MS`] while it lasts
//! ([`WebSlot::stand_in`](crate::WebSlot::stand_in)).
//!
//! A page the app keeps live while its element does not show
//! ([`WebDocument::set_web_offstage`]) lays out at its size at the window's
//! origin, invisible and taking no input, behind the shown ones, where the
//! host can show pages translucent; elsewhere it hides as any other.

use stencil_math::{Corners, DCorners, Mat4};
use stencil_platform::{Host, Rect, Size, Vec2, WebInspector, WebViewHole, WebViewId, WebViewLook};
use stencil_ui::{
	Document, ImageKey, NativeHole, NodeId,
	css::{Keyword, Property},
};

use crate::{
	WebAddresses, WebDocument, WebLayer, WebNeeds, WebProfile, WebProxy, convert, screen, slot,
};

/// How long a shown page keeps showing once something painting above it
/// overlaps it, while its still is on the way (ms): past it, the page is
/// covered with the still it had (or none).
pub const COVER_WAIT_MS: f64 = 150.0;

/// How long a covered page's box keeps its new size before its still is
/// taken again (ms): long enough for the engine to paint the page laid out
/// at that size, and for a pane's resizing motion to end first.
pub const RETAKE_MS: f64 = 120.0;

/// How often a stand-in still is refreshed while a page shows as one (ms):
/// a transformed or translucent page on a host that cannot show it so. A
/// still of a PiP-sized page costs about 1 ms to take and 0.2 ms to copy
/// (spike S3), so the page stays live-ish at a negligible cost.
pub const STAND_IN_REFRESH_MS: f64 = 500.0;

/// What a host can show of a web view's look.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
	/// Transformed pages ([`WebLayer::transform`]).
	pub transforms: bool,
	/// Translucent pages ([`WebLayer::alpha`] below 1).
	pub alpha:      bool,
}

impl Caps {
	/// `host`'s.
	#[allow(
		clippy::missing_const_for_fn,
		reason = "Linux's Host::webview_alpha asks the compositor, so it is not const there"
	)]
	pub fn of(host: &Host) -> Self {
		Self { transforms: host.webview_transforms(), alpha: host.webview_alpha() }
	}
}

/// How a native view shows, as last pushed: [`WebLayer`] minus the element,
/// holes owned.
#[derive(Clone, Debug, PartialEq)]
pub struct WebLook {
	/// Where the page shows (CSS px; the bounding box of a transformed
	/// page).
	pub rect:          Rect,
	/// The page's own box size.
	pub size:          Size,
	/// Its box-to-viewport matrix when more than a translation and a
	/// uniform scale.
	pub transform:     Option<Mat4>,
	/// Its uniform scale without a `transform`.
	pub zoom:          f32,
	/// Compositor texels per page-box pixel when showing an ordered paint item.
	pub density:       Option<f32>,
	/// A running animation or transition on the element or one of its
	/// ancestors moves or scales it ([`NativeLayer::moving`]): the page is
	/// in motion this frame.
	pub moving:        bool,
	/// Its page zoom.
	pub page_zoom:     f32,
	/// Corner radii (top-left, top-right, bottom-right, bottom-left).
	pub radius:        Corners,
	/// What the ancestors' overflow clips leave showing.
	pub clip:          Option<Rect>,
	/// Opacity.
	pub alpha:         f32,
	/// Kept running out of sight for automation.
	pub offstage:      bool,
	/// Takes clicks and pointer moves.
	pub interactive:   bool,
	/// Takes the wheel.
	pub wheel:         bool,
	/// Shows the page's scrollbars.
	pub scrollbars:    bool,
	/// The page is isolated (a sandboxed frame on the web platform).
	pub isolated:      bool,
	/// A plain Escape is the app's before the page's.
	pub escapes:       bool,
	/// Trackpad pinches go to the web page itself.
	pub pinch_to_page: bool,
	/// What floats above it.
	pub holes:         Vec<NativeHole>,
}

impl WebLook {
	/// Whether it looks like `layer` with `holes` (without allocating).
	fn matches(&self, layer: &WebLayer, rect: Rect, holes: &[NativeHole]) -> bool {
		self.rect == rect
			&& self.size == layer.size
			&& self.transform == layer.transform
			&& self.zoom == layer.zoom
			&& self.density == layer.density
			&& self.moving == layer.moving
			&& self.page_zoom == layer.page_zoom
			&& self.radius == layer.radius
			&& self.clip == layer.clip
			&& self.alpha == layer.alpha
			&& self.offstage == layer.offstage
			&& self.interactive == layer.interactive
			&& self.wheel == layer.wheel
			&& self.scrollbars == layer.scrollbars
			&& self.isolated == layer.isolated
			&& self.escapes == layer.escapes
			&& self.pinch_to_page == layer.pinch_to_page
			&& self.holes == holes
	}

	/// Takes `layer`'s look, reusing the holes' buffer.
	fn assign(&mut self, layer: &WebLayer, rect: Rect, holes: &[NativeHole]) {
		self.rect = rect;
		self.size = layer.size;
		self.transform = layer.transform;
		self.zoom = layer.zoom;
		self.density = layer.density;
		self.moving = layer.moving;
		self.page_zoom = layer.page_zoom;
		self.radius = layer.radius;
		self.clip = layer.clip;
		self.alpha = layer.alpha;
		self.offstage = layer.offstage;
		self.interactive = layer.interactive;
		self.wheel = layer.wheel;
		self.scrollbars = layer.scrollbars;
		self.isolated = layer.isolated;
		self.escapes = layer.escapes;
		self.pinch_to_page = layer.pinch_to_page;
		self.holes.clear();
		self.holes.extend_from_slice(holes);
	}

	/// Whether it differs from `other` by more than where it shows.
	fn restyled(&self, other: &Self) -> bool {
		self.size != other.size
			|| self.transform != other.transform
			|| self.zoom != other.zoom
			|| self.moving != other.moving
			|| self.page_zoom != other.page_zoom
			|| self.radius != other.radius
			|| self.clip != other.clip
			|| self.alpha != other.alpha
			|| self.offstage != other.offstage
			|| self.interactive != other.interactive
			|| self.wheel != other.wheel
			|| self.scrollbars != other.scrollbars
			|| self.isolated != other.isolated
			|| self.escapes != other.escapes
			|| self.pinch_to_page != other.pinch_to_page
			|| self.holes != other.holes
	}
}

/// Where covering a page stands ([`crate::WebSlot::covered`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cover {
	/// Nothing painting above it overlaps it.
	Off,
	/// Something overlaps it since `since` (document ms): the page keeps
	/// showing until a still other than `before` (the one it had) arrives,
	/// or [`COVER_WAIT_MS`] pass.
	Waiting {
		/// When the overlap started.
		since:  f64,
		/// The still the slot had then.
		before: Option<ImageKey>,
	},
	/// Covered: the screen draws the still; `painted` once a frame painted
	/// it, from when the native view stays out of sight.
	On {
		/// A frame painted the still since the page was covered.
		painted: bool,
	},
}

/// One slot's native web view.
struct Live {
	/// The element it fills.
	node:      NodeId,
	/// The host's web view.
	id:        WebViewId,
	/// The store it keeps its data in (its slot's when it was made).
	profile:   WebProfile,
	/// The proxy it loads through ([`WebDocument::web_proxy`] when it was
	/// made).
	proxy:     Option<WebProxy>,
	/// What its addresses load as (its slot's when it was made).
	addresses: Option<WebAddresses>,
	/// What its page needs of the engine (its slot's when it was made).
	needs:     WebNeeds,
	/// Its page may open popups (as pushed).
	popups:    bool,
	/// Whether it shows (as pushed).
	shown:     bool,
	/// Its look as pushed (meaningful once it showed).
	look:      WebLook,
	/// Its look for the next push.
	next:      WebLook,
	/// Whether it should show at the next push.
	show:      bool,
	/// Frozen: kept where it was, invisible, taking no input (as pushed).
	frozen:    bool,
	/// Frozen at the next push.
	freeze:    bool,
	/// Its page shows as a still because it is transformed on a host that
	/// cannot transform web views: when the next still is due (document
	/// ms).
	stand_in:  Option<f64>,
	/// Whether something painting above it covers it.
	cover:     Cover,
	/// While covered, the page's box size its still was last asked for at.
	taken:     Option<Size>,
	/// While covered at another size than [`Self::taken`], when its still
	/// is due again (document ms).
	retake:    Option<f64>,
	/// Its page shows in the document ([`Host::webview_in_scene`]): the
	/// view only takes input.
	in_scene:  bool,
}

impl Live {
	/// Retires the invisible placement of a page nothing keeps live any
	/// more, a staged one included: whether the host is to hear of it now.
	/// A hidden page gets no other rectangle, and the window may not paint
	/// again until it comes back into view.
	///
	/// Only for a page the host `suspends` meanwhile
	/// ([`Host::webview_suspends`]). Any other one draws on muted, and
	/// leaving this state would let a page nobody sees be heard: it stays
	/// until the page shows.
	fn release_offstage(&mut self, slot: &crate::WebSlot, suspends: bool) -> bool {
		if !suspends || slot.offstage.is_some() || !(self.look.offstage || self.next.offstage) {
			return false;
		}
		if self.next.offstage {
			self.next.offstage = false;
			self.show = false;
		}
		std::mem::take(&mut self.look.offstage)
	}
}

/// Whether every frame's geometry commit went out with that frame's
/// present: the debug evidence of transactional web view geometry, read
/// over the control channel (`stats` `webGeometry`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Evidence {
	/// Frames that committed web view geometry.
	pub commits:    u64,
	/// Of those, the ones whose present went out in the same transaction
	/// (the frame presented and the commit carried it).
	pub in_step:    u64,
	/// The frame id of the last commit.
	pub commit_at:  u64,
	/// The frame id of the last present before or with that commit.
	pub present_at: u64,
}

/// A window's native web views, one per web view slot with an address.
#[derive(Default)]
pub struct Views {
	/// The views, in slot order.
	live:       Vec<Live>,
	/// Elements whose view was made since [`Self::take_opened`].
	opened:     Vec<NodeId>,
	/// Elements with an address whose view the host cannot make yet
	/// ([`Host::webviews_ready`]), as of the last [`Self::sync`].
	waiting:    Vec<NodeId>,
	/// Calls handed to a view whose answer is still to come: the view, its
	/// element, the call's id.
	awaited:    Vec<(WebViewId, NodeId, u64)>,
	/// Calls whose view went before they were answered, since
	/// [`Self::take_orphans`]: the element and the call's id.
	orphans:    Vec<(NodeId, u64)>,
	/// Web Inspectors that opened elsewhere than a window of their own,
	/// since [`Self::take_inspectors`]: the element and where it is.
	inspectors: Vec<(NodeId, WebInspector)>,
	/// This frame's layers ([`WebDocument::web_layers`]).
	layers:     Vec<WebLayer>,
	/// Their holes.
	holes:      Vec<NativeHole>,
	/// The stacking order as pushed, back to front.
	order:      Vec<WebViewId>,
	/// The stacking order for the next push.
	next:       Vec<WebViewId>,
	/// The look handed to the host (buffers reused).
	host:       WebViewLook,
	/// Transactional geometry evidence.
	evidence:   Evidence,
	/// Frames staged (the frame ids of the evidence).
	frame:      u64,
}

impl Views {
	/// Brings the host's web views in step with `doc`'s slots, geometry
	/// aside ([`Self::stage`]): creates views once a slot has an address
	/// and the host is ready ([`Self::waiting`] until then; hidden until the
	/// next frame places them; the slot says whether its view takes stills,
	/// [`WebSlot::stills`](crate::WebSlot::stills)),
	/// loads re-pointed addresses, passes on history, focus, snapshot and
	/// Web Inspector requests ([`Self::take_inspectors`]), destroys the
	/// views of slots that went and makes a view again, at its slot's
	/// address, when its slot's store or proxy changed (calls awaited from
	/// the old one go unanswered: [`Self::take_orphans`]), then asks the
	/// host to erase the stores the
	/// document asked to ([`WebDocument::clear_web_data`]) and to ready the
	/// servers it asked to ([`WebDocument::warm_web`]). On hosts whose
	/// views do not move with the frame, views the app hid hide now.
	/// Returns whether a frame is needed to place new views.
	pub fn sync(&mut self, host: &mut Host, doc: &mut Document) -> bool {
		let slots: &Document = doc;
		let (awaited, orphans) = (&mut self.awaited, &mut self.orphans);
		// Elements whose page showed as a still when its view went to be
		// made again: the new view starts showing itself.
		let mut stood_in = Vec::new();
		self.live.retain(|live| {
			let slot = slots.web_slot(live.node);
			let kept = slot.is_some_and(|s| {
				s.profile == live.profile
					&& slots.web_proxy(live.node) == live.proxy.as_ref()
					&& s.addresses == live.addresses
					&& s.needs == live.needs
			});
			if !kept {
				if slot.is_some() {
					tracing::debug!(
						id = live.id.0,
						"remaking a web view in another store or route, or for other needs"
					);
					if live.stand_in.is_some() {
						stood_in.push(live.node);
					}
				} else {
					tracing::debug!(id = live.id.0, "destroying a web view");
				}
				host.destroy_webview(live.id);
				awaited.retain(|&(id, node, call)| {
					let gone = id == live.id;
					if gone {
						orphans.push((node, call));
					}
					!gone
				});
			}
			kept
		});
		for node in stood_in {
			doc.set_web_stand_in(node, false);
		}
		let mut placing = false;
		self.waiting.clear();
		for at in 0..doc.native_slots().len() {
			let node = doc.native_slots()[at].node;
			let Some(slot) = doc.web_slot(node) else {
				continue;
			};
			// Its requests stay the slot's for the sync that makes the view.
			if !slot.url.is_empty()
				&& self.live.iter().all(|l| l.node != node)
				&& !host.webviews_ready()
			{
				self.waiting.push(node);
				continue;
			}
			let requests = doc.take_web_requests(node);
			let Some(slot) = doc.web_slot(node) else {
				continue;
			};
			match self.live.iter_mut().find(|l| l.node == node) {
				Some(live) => {
					// Not part of its look, which waits for the page to show: a
					// tab out of sight can ask for a popup too.
					if slot.popups != live.popups {
						live.popups = slot.popups;
						host.set_webview_popups(live.id, slot.popups);
					}
					if live.release_offstage(slot, host.webview_suspends(live.id)) {
						// Hide before unmuting and leaving offstage mode, so a
						// released page never restarts presentation in between.
						if std::mem::take(&mut live.shown) {
							host.set_webview_visible(live.id, false);
						}
						host_look(&live.look, &mut self.host);
						host.place_webview(live.id, live.look.rect, Some(&self.host));
					}
					if requests.load {
						host.webview_navigate(live.id, &slot.load_url());
					}
					for nav in requests.navs {
						host.webview_go(live.id, convert::host_web_nav(nav));
					}
					// Asked for as the app hides the page (an overlay that
					// shows the page's still opening over it): taken while
					// the page still shows.
					if requests.snapshot {
						host.webview_snapshot(live.id);
					}
					if slot.hidden && live.shown && !host.webviews_in_step() {
						host.set_webview_visible(live.id, false);
						live.shown = false;
					}
					if let Some(focus) = requests.focus {
						host.focus_webview(live.id, focus);
					}
					if requests.inspect
						&& let Some(inspector) = host.inspect_webview(live.id)
					{
						self.inspectors.push((node, inspector));
					}
				},
				// Until it has an address the element shows what the
				// document draws there.
				None if slot.url.is_empty() => {},
				None => {
					let rect = place(doc, node)
						.or_else(|| offstage(doc, node))
						.unwrap_or_default();
					let Some(slot) = doc.web_slot(node) else {
						continue;
					};
					let store = convert::host_web_store(&slot.profile);
					let through = doc.web_proxy(node);
					let proxy = through.map(convert::host_web_proxy);
					let id = host.create_webview(&slot.load_url(), rect, store, proxy, slot.needs);
					tracing::debug!(
						id = id.0,
						store = store.kind(),
						proxied = proxy.is_some(),
						needs = ?slot.needs,
						"created a web view"
					);
					host.set_webview_visible(id, false);
					host.set_webview_popups(id, slot.popups);
					self.opened.push(node);
					// It loads fresh (history commands were for no page), with
					// the focus asked for before it existed.
					if slot.focused {
						host.focus_webview(id, true);
					}
					if requests.snapshot {
						host.webview_snapshot(id);
					}
					if requests.inspect
						&& let Some(inspector) = host.inspect_webview(id)
					{
						self.inspectors.push((node, inspector));
					}
					let look = WebLook {
						rect,
						size: rect.size(),
						transform: None,
						zoom: 1.0,
						density: None,
						moving: false,
						page_zoom: 1.0,
						radius: Corners::ZERO,
						clip: None,
						alpha: 1.0,
						offstage: false,
						interactive: true,
						wheel: true,
						scrollbars: true,
						isolated: slot.isolated,
						escapes: slot.escapes,
						pinch_to_page: slot.pinch_to_page,
						holes: Vec::new(),
					};
					self.live.push(Live {
						node,
						id,
						profile: slot.profile.clone(),
						proxy: through.cloned(),
						addresses: slot.addresses.clone(),
						needs: slot.needs,
						popups: slot.popups,
						shown: false,
						next: look.clone(),
						look,
						show: false,
						frozen: false,
						freeze: false,
						stand_in: None,
						cover: Cover::Off,
						taken: None,
						retake: None,
						in_scene: host.webview_in_scene(id),
					});
					doc.set_web_stills(node, host.webview_stills());
					doc.set_web_in_scene(node, host.webview_in_scene(id));
					placing = true;
				},
			}
		}
		// A page whose engine failed may move to one that draws above the
		// document (the system's), and back.
		for live in &mut self.live {
			let in_scene = host.webview_in_scene(live.id);
			if in_scene != live.in_scene {
				live.in_scene = in_scene;
				doc.set_web_in_scene(live.node, in_scene);
			}
		}
		for profile in slot::take_clears(doc) {
			let store = convert::host_web_store(&profile);
			tracing::debug!(store = store.kind(), "erasing website data");
			host.clear_web_data(store);
		}
		for (profile, url) in slot::take_warms(doc) {
			host.warm_web(convert::host_web_store(&profile), &url);
		}
		placing
	}

	/// Works out how every view should show this frame from `doc`'s paint
	/// order and computed style (call after the frame's paint, so its order
	/// serves); returns whether anything differs from what was pushed
	/// ([`Self::push`] then hands it over). Allocates nothing while nothing
	/// changed. `caps`: whether the host can show a web view transformed
	/// and translucent; a page it cannot show as the element shows is a
	/// still instead (refreshed every [`STAND_IN_REFRESH_MS`] from `now`,
	/// document ms). A page something paints over is covered (see the
	/// [module docs](self)).
	pub fn stage(&mut self, doc: &mut Document, caps: Caps, now: f64) -> bool {
		self.frame += 1;
		if self.live.is_empty() {
			return false;
		}
		doc.web_layers(&mut self.layers, &mut self.holes);
		let mut changed = false;
		self.next.clear();
		for layer in &self.layers {
			let Some(live) = self.live.iter_mut().find(|l| l.node == layer.node) else {
				continue;
			};
			// A page the document draws takes no input where anything paints
			// over it: its holes and the boxes over it (listed after them).
			let holes = if live.in_scene {
				&self.holes[layer.holes.start..layer.occluders.end]
			} else {
				&self.holes[layer.holes.clone()]
			};
			let unshowable = !live.in_scene
				&& ((!caps.transforms && layer.transform.is_some())
					|| (!caps.alpha && layer.alpha < 1.0 && !layer.frozen));
			let stand_in = unshowable && layer.rect.is_some();
			// Out of sight but live: invisible at the window's origin, which
			// only a host showing pages translucent can do (else it hides).
			let rect = layer.rect.or_else(|| {
				(layer.offstage && caps.alpha).then(|| Rect::from_origin_size(Vec2::ZERO, layer.size))
			});
			if stand_in != live.stand_in.is_some() {
				live.stand_in = stand_in.then_some(now);
				doc.set_web_stand_in(live.node, stand_in);
			}
			if let Some(due) = live.stand_in
				&& now >= due
			{
				doc.web_snapshot(live.node);
				live.stand_in = Some(now + STAND_IN_REFRESH_MS);
			}
			let slot = doc.web_slot(live.node);
			let still = slot.and_then(|s| s.still).map(|(key, _)| key);
			let stills = slot.is_some_and(|s| s.stills);
			live.cover = match (layer.occluded() && !live.in_scene, live.cover) {
				(false, _) => Cover::Off,
				(true, Cover::Off) if live.shown && !live.frozen && stills => {
					doc.web_snapshot(live.node);
					live.taken = Some(layer.size);
					Cover::Waiting { since: now, before: still }
				},
				(true, Cover::Waiting { since, before })
					if still == before && now < since + COVER_WAIT_MS =>
				{
					Cover::Waiting { since, before }
				},
				(true, Cover::Off | Cover::Waiting { .. }) => Cover::On { painted: false },
				(true, Cover::On { .. }) => Cover::On { painted: true },
			};
			let covered = matches!(live.cover, Cover::On { .. });
			if live.cover == Cover::Off {
				live.taken = None;
				live.retake = None;
			} else if covered && stills && live.taken != Some(layer.size) {
				live.taken = Some(layer.size);
				live.retake = Some(now + RETAKE_MS);
			}
			if let Some(due) = live.retake
				&& now >= due
			{
				doc.web_snapshot(live.node);
				live.retake = None;
			}
			// Under a scrim, reserve the still as soon as we ask for it.
			// Even past the deadline, don't expose the element's placeholder
			// if the capture is late or fails. The sheet already cuts through.
			doc.set_web_covered(live.node, covered || (layer.scrim && !live.in_scene));
			screen::sync(doc, live.node, layer.scrim);
			live.show = rect.is_some() && !stand_in;
			live.freeze = layer.frozen
				|| (live.cover == Cover::On { painted: true } && (!layer.scrim || still.is_some()));
			if let Some(rect) = rect.filter(|_| live.show) {
				if live.freeze && live.shown && (layer.frozen || live.look.size == layer.size) {
					// Where it was: the still moves instead. A covered page
					// resized lays out at its new size out of sight, for its
					// still to be taken again.
					live.next.clone_from(&live.look);
				} else if !live.next.matches(layer, rect, holes) {
					live.next.assign(layer, rect, holes);
				}
				if live.freeze {
					// Out of sight but live, so it can still take a snapshot
					// and shows its current page the moment it thaws.
					live.next.alpha = 0.0;
					live.next.interactive = false;
					live.next.wheel = false;
				}
				self.next.push(live.id);
			}
			changed |= live.show != live.shown
				|| live.freeze != live.frozen
				|| (live.show && live.next != live.look);
		}
		// A snapshot requested at the deadline needs the app's host sync,
		// even when no native geometry changes and nothing paints.
		if let Some(due) = self.due(now) {
			doc.wake_at(due);
		}
		changed || self.next != self.order
	}

	/// Hands the host what [`Self::stage`] found changed: rectangles, looks,
	/// visibility, then the stacking order.
	pub fn push(&mut self, host: &mut Host) {
		for live in &mut self.live {
			if live.show {
				let restyled = !live.shown || live.next.restyled(&live.look);
				if restyled || live.next.rect != live.look.rect {
					// Rectangle and look in one call: apart, the host would
					// lay the page out once at the new rectangle under the
					// old look (a reflow per pop and dock).
					let look = restyled.then(|| {
						host_look(&live.next, &mut self.host);
						&self.host
					});
					host.place_webview(live.id, live.next.rect, look);
				}
				if !live.shown {
					host.set_webview_visible(live.id, true);
				}
				live.look.clone_from(&live.next);
			} else if live.shown {
				host.set_webview_visible(live.id, false);
			}
			live.shown = live.show;
			live.frozen = live.freeze;
		}
		if self.next != self.order {
			host.order_webviews(&self.next);
			std::mem::swap(&mut self.order, &mut self.next);
		}
	}

	/// Records that this frame committed the geometry it pushed, and
	/// whether it presented inside that commit (`presented`).
	pub const fn committed(&mut self, presented: bool) {
		let frame = self.frame;
		let e = &mut self.evidence;
		e.commits += 1;
		e.commit_at = frame;
		if presented {
			e.present_at = frame;
			e.in_step += 1;
		}
	}

	/// When the views next need a frame for their own sake, after `now`
	/// (document ms).
	pub fn due(&self, now: f64) -> Option<f64> {
		self
			.deadlines(now)
			.filter(|due| *due > now)
			.reduce(f64::min)
	}

	/// Whether the views need the very next frame.
	pub fn overdue(&self, now: f64) -> bool {
		self.deadlines(now).any(|due| due <= now)
	}

	/// The document times (ms) at which the views need a frame: a stand-in
	/// still to refresh, a cover whose wait for a still runs out, or a cover
	/// whose still the next frame paints (`now`).
	fn deadlines(&self, now: f64) -> impl Iterator<Item = f64> + '_ {
		self
			.live
			.iter()
			.flat_map(move |l| {
				let cover = match l.cover {
					Cover::Off | Cover::On { painted: true } => None,
					Cover::Waiting { since, .. } => Some(since + COVER_WAIT_MS),
					Cover::On { painted: false } => Some(now),
				};
				[l.stand_in, cover, l.retake]
			})
			.flatten()
	}

	/// Whether a page waits for a still to cover it with: a still arriving
	/// needs a frame.
	pub fn covering(&self) -> bool {
		self
			.live
			.iter()
			.any(|l| matches!(l.cover, Cover::Waiting { .. }))
	}

	/// The transactional geometry evidence so far; `None` before a frame
	/// staged any (a headless session stages none).
	#[cfg_attr(
		wasm,
		expect(dead_code, reason = "read by the control channel, which the web has not")
	)]
	pub fn evidence(&self) -> Option<Evidence> {
		(self.frame > 0).then_some(self.evidence)
	}

	/// The element host web view `id` fills.
	pub fn node(&self, id: WebViewId) -> Option<NodeId> {
		self.live.iter().find(|l| l.id == id).map(|l| l.node)
	}

	/// The host web view filling element `node`, while it has one.
	pub fn id_of(&self, node: NodeId) -> Option<WebViewId> {
		self.live.iter().find(|l| l.node == node).map(|l| l.id)
	}

	/// The elements whose view waits for the host to be ready to make it:
	/// calls to their pages wait too.
	pub fn waiting(&self) -> &[NodeId] {
		&self.waiting
	}

	/// The elements whose native view [`Self::sync`] made since the last
	/// call, oldest first.
	pub fn take_opened(&mut self) -> Vec<NodeId> {
		std::mem::take(&mut self.opened)
	}

	/// Notes that call `call` on view `id` (element `node`) answers later.
	pub fn await_answer(&mut self, id: WebViewId, node: NodeId, call: u64) {
		self.awaited.push((id, node, call));
	}

	/// Notes that view `id` answered call `call`.
	pub fn answered(&mut self, id: WebViewId, call: u64) {
		self
			.awaited
			.retain(|&(of, _, awaited)| (of, awaited) != (id, call));
	}

	/// Takes the calls whose view went unanswered since the last call: the
	/// element and the call's id, each once.
	pub fn take_orphans(&mut self) -> Vec<(NodeId, u64)> {
		std::mem::take(&mut self.orphans)
	}

	/// Takes the Web Inspectors [`Self::sync`] opened somewhere other than a
	/// window of their own since the last call: the element and where it
	/// is, oldest first.
	pub fn take_inspectors(&mut self) -> Vec<(NodeId, WebInspector)> {
		std::mem::take(&mut self.inspectors)
	}
}

/// `look` as the host's, into `out` (its holes' buffer reused).
fn host_look(look: &WebLook, out: &mut WebViewLook) {
	let f = f64::from;
	out.radius = DCorners::from_array(look.radius.to_array().map(f));
	out.size = look.size;
	out.transform = look
		.transform
		.map(|m| stencil_math::DMat4::from_cols_array(&m.to_cols_array().map(f)));
	out.zoom = f(look.zoom);
	out.density = look.density.map(f);
	out.moving = look.moving;
	out.page_zoom = f(look.page_zoom);
	out.clip = look.clip;
	out.alpha = f(look.alpha);
	out.offstage = look.offstage;
	out.interactive = look.interactive;
	out.wheel = look.wheel;
	out.scrollbars = look.scrollbars;
	out.isolated = look.isolated;
	out.escapes = look.escapes;
	out.pinch_to_page = look.pinch_to_page;
	out.holes.clear();
	out.holes.extend(look.holes.iter().map(|h| WebViewHole {
		rect:   h.rect,
		radius: DCorners::from_array(h.radius.to_array().map(f)),
	}));
}

/// Where element `node`'s web view shows now (`[x, y, w, h]` in viewport CSS
/// px, through transforms and scrolling), `None` while it cannot: the app
/// hides it, or the element is detached, undisplayed, invisible or empty.
pub fn place(doc: &mut Document, node: NodeId) -> Option<Rect> {
	let hidden = doc.web_slot(node).is_none_or(|s| s.hidden);
	if hidden || !doc.is_attached(node) {
		return None;
	}
	let r = doc.rect(node).raw();
	let style = &doc.node(node).style().computed;
	let invisible = style.is(Property::Visibility, Keyword::Hidden)
		|| style.is(Property::Visibility, Keyword::Collapse);
	(!invisible && r.w > 0.0 && r.h > 0.0).then_some(r)
}

/// Where element `node`'s web view stays live out of sight while the
/// element does not show ([`Document::set_web_offstage`]): its page size at
/// the window's origin.
fn offstage(doc: &Document, node: NodeId) -> Option<Rect> {
	let size = doc.web_slot(node)?.offstage?;
	Some(Rect::from_origin_size(Vec2::ZERO, size))
}

#[cfg(test)]
mod tests {
	use stencil_ui::{
		Tag,
		gfx::{ImageData, ImageFormat},
	};

	use super::*;
	use crate::WebEvent;

	const CAPS: Caps = Caps { transforms: true, alpha: true };

	/// A 400×300 document whose page element (200×200 at the origin) has a
	/// shown native view taking stills, and its views.
	fn scene() -> (Document, NodeId, NodeId, Views) {
		let mut doc = Document::new();
		doc.set_viewport(400.0, 300.0, 1.0);
		let body = doc.body();
		doc.set_style(body, "margin:0;position:relative");
		let page = doc.create(Tag::Div);
		doc.set_style(page, "position:absolute;left:0;top:0;width:200px;height:200px");
		doc.append(body, page);
		doc.embed_web(page, "https://a.dev/");
		doc.set_web_stills(page, true);
		let look = WebLook {
			rect:          Rect::new(0.0, 0.0, 200.0, 200.0),
			size:          Size::new(200.0, 200.0),
			transform:     None,
			zoom:          1.0,
			density:       Some(1.0),
			moving:        false,
			page_zoom:     1.0,
			radius:        Corners::ZERO,
			clip:          None,
			alpha:         1.0,
			offstage:      false,
			interactive:   true,
			wheel:         true,
			scrollbars:    true,
			isolated:      false,
			escapes:       false,
			pinch_to_page: false,
			holes:         Vec::new(),
		};
		let mut views = Views::default();
		views.live.push(Live {
			node: page,
			id: WebViewId(1),
			profile: WebProfile::Default,
			proxy: None,
			addresses: None,
			needs: WebNeeds::Basic,
			popups: false,
			shown: true,
			next: look.clone(),
			look,
			show: true,
			frozen: false,
			freeze: false,
			stand_in: None,
			cover: Cover::Off,
			taken: None,
			retake: None,
			in_scene: false,
		});
		let menu = doc.create(Tag::Div);
		doc.set_style(menu, "display:none");
		doc.append(body, menu);
		(doc, page, menu, views)
	}

	/// Stages a frame at `now`, as pushed: whether the page is covered and
	/// whether its native view is out of sight.
	fn frame(doc: &mut Document, views: &mut Views, page: NodeId, now: f64) -> (bool, bool) {
		views.stage(doc, CAPS, now);
		let live = &mut views.live[0];
		live.shown = live.show;
		live.frozen = live.freeze;
		let covered = doc.web_slot(page).is_some_and(|s| s.covered);
		(covered, live.freeze)
	}

	/// The page's still arrives.
	fn still(doc: &mut Document, page: NodeId) {
		let key = doc.add_image_for(page, ImageData {
			width:  2,
			height: 2,
			format: ImageFormat::Rgba8Premul,
			bytes:  vec![255; 16],
		});
		slot::take_in(doc, page, &WebEvent::Snapshot { key, size: [2, 2] });
	}

	#[test]
	fn a_driven_page_goes_offstage_only_while_out_of_sight() {
		let (mut doc, page, _, mut views) = scene();
		doc.set_web_offstage(page, Some(Size::new(200.0, 200.0)));
		frame(&mut doc, &mut views, page, 0.0);
		assert!(!views.live[0].next.offstage);
		doc.set_style(page, "display:none");
		frame(&mut doc, &mut views, page, 10.0);
		assert!(views.live[0].show && views.live[0].next.offstage);
		doc.set_style(page, "width:200px;height:200px");
		frame(&mut doc, &mut views, page, 20.0);
		assert!(!views.live[0].next.offstage);
	}

	#[test]
	fn releasing_a_hidden_driver_retires_the_placement_without_a_visible_frame() {
		let (mut doc, page, _, mut views) = scene();
		doc.set_style(page, "display:none");
		doc.set_web_offstage(page, Some(Size::new(640.0, 480.0)));
		frame(&mut doc, &mut views, page, 0.0);
		let live = &mut views.live[0];
		live.look.clone_from(&live.next);
		assert!(!live.release_offstage(doc.web_slot(page).unwrap(), true));
		doc.set_web_offstage(page, None);
		assert!(live.release_offstage(doc.web_slot(page).unwrap(), true));
		host_look(&live.look, &mut views.host);
		assert!(!views.host.offstage && !live.show);
		assert_eq!(views.host.size, Size::new(640.0, 480.0));
		assert!(
			!live.release_offstage(doc.web_slot(page).unwrap(), true),
			"no further placement until shown again"
		);
		doc.set_style(page, "width:200px;height:200px");
		frame(&mut doc, &mut views, page, 10.0);
		assert!(views.live[0].show && !views.live[0].next.offstage);
	}

	#[test]
	fn a_released_page_that_draws_on_offstage_stays_muted_until_it_shows() {
		let (mut doc, page, _, mut views) = scene();
		doc.set_style(page, "display:none");
		doc.set_web_offstage(page, Some(Size::new(640.0, 480.0)));
		frame(&mut doc, &mut views, page, 0.0);
		let live = &mut views.live[0];
		live.look.clone_from(&live.next);
		doc.set_web_offstage(page, None);
		assert!(!live.release_offstage(doc.web_slot(page).unwrap(), false));
		frame(&mut doc, &mut views, page, 10.0);
		assert!(!views.live[0].show && views.live[0].look.offstage, "hidden, no look pushed");
		doc.set_style(page, "width:200px;height:200px");
		frame(&mut doc, &mut views, page, 20.0);
		assert!(views.live[0].show && !views.live[0].next.offstage);
	}

	#[test]
	fn a_page_something_paints_over_shows_until_its_still_then_hides_behind_it() {
		let (mut doc, page, menu, mut views) = scene();
		assert_eq!(frame(&mut doc, &mut views, page, 0.0), (false, false));
		doc.set_style(
			menu,
			"position:absolute;left:150px;top:10px;width:120px;height:80px;background:#fff",
		);
		assert_eq!(frame(&mut doc, &mut views, page, 10.0), (false, false), "it waits for a still");
		assert!(doc.take_web_requests(page).snapshot, "and asks for one");
		still(&mut doc, page);
		assert_eq!(
			frame(&mut doc, &mut views, page, 20.0),
			(true, false),
			"covered: the next frame paints the still while the page still shows"
		);
		let screen = doc.children(page).last().copied();
		assert!(screen.is_some_and(|s| doc.has_class(s, "web-screen")), "over the element");
		assert_eq!(
			frame(&mut doc, &mut views, page, 30.0),
			(true, true),
			"then the page goes out of sight"
		);
		doc.set_style(menu, "display:none");
		assert_eq!(frame(&mut doc, &mut views, page, 40.0), (false, false), "back at once");
	}

	fn open_sheet(doc: &mut Document, sheet: NodeId) -> NodeId {
		use stencil_ui::top_layer::{InputTrap, LayerTier};

		let scrim = doc.create(Tag::Div);
		doc.set_style(
			scrim,
			"position:fixed;inset:0;background:rgba(0,0,0,.5);backdrop-filter:blur(3px)",
		);
		doc.append(doc.body(), scrim);
		doc.set_native_decor(scrim, true);
		doc.set_style(sheet, "position:fixed;inset:120px 0 0;background:white");
		for node in [scrim, sheet] {
			doc.show_top_layer(node, LayerTier::Sheet, InputTrap::None);
		}
		scrim
	}

	#[test]
	fn a_sheet_keeps_the_page_visible_and_inert_when_capture_is_late() {
		let (mut doc, page, sheet, mut views) = scene();
		let scrim = open_sheet(&mut doc, sheet);
		doc.style(scrim).text(Property::Opacity, "0");
		frame(&mut doc, &mut views, page, 0.0);
		assert!(doc.take_web_requests(page).snapshot);
		assert!(!views.live[0].next.interactive && !views.live[0].next.wheel);
		doc.style(scrim).text(Property::Opacity, "1");
		for now in [COVER_WAIT_MS, COVER_WAIT_MS + 16.0] {
			frame(&mut doc, &mut views, page, now);
			let live = &views.live[0];
			assert!(live.shown && !live.frozen && live.next.alpha > 0.0);
			assert!(!live.next.interactive && !live.next.wheel);
			assert_eq!(live.next.holes.len(), 1);
			assert_eq!(live.next.holes[0].rect, Rect::new(0.0, 120.0, 400.0, 180.0));
		}
		still(&mut doc, page);
		assert!(frame(&mut doc, &mut views, page, COVER_WAIT_MS + 32.0).1);
		doc.remove(sheet);
		doc.remove(scrim);
		assert_eq!(frame(&mut doc, &mut views, page, COVER_WAIT_MS + 48.0), (false, false));
		let look = &views.live[0].next;
		assert!(look.interactive && look.wheel && look.holes.is_empty());
	}

	#[cfg(native)]
	#[test]
	fn a_sheet_dims_the_pages_still_not_its_placeholder() {
		use stencil_ui::{
			color::{Rgba, Rgba8},
			gfx,
		};

		let Ok(gpu) = gfx::Gpu::new() else {
			tracing::warn!("no GPU for sheet readback");
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let (mut doc, page, sheet, mut views) = scene();
		doc.set_style(page, "position:absolute;top:-80px;width:200px;height:400px;background:blue");
		open_sheet(&mut doc, sheet);
		frame(&mut doc, &mut views, page, 0.0);
		still(&mut doc, page);
		assert!(!frame(&mut doc, &mut views, page, 10.0).1);
		doc.update(20.0);
		let scene = doc.scene(&gpu, &mut renderer).clone();
		assert!(frame(&mut doc, &mut views, page, 20.0).1);
		let image =
			renderer.render_to_image(&gpu, &scene, &mut doc.fonts, 400, 300, 1.0, Rgba::WHITE);
		let Rgba8([r, g, b, _]) = image.pixel(50, 50);
		assert!((100..210).contains(&r) && r == g && g == b, "dimmed white still: {r} {g} {b}");
		assert_eq!(image.pixel(50, 150), Rgba8([255; 4]), "sheet above the scrim");
	}

	#[test]
	fn without_a_still_in_time_the_page_is_covered_with_what_it_had() {
		let (mut doc, page, menu, mut views) = scene();
		frame(&mut doc, &mut views, page, 0.0);
		doc.set_style(
			menu,
			"position:absolute;left:0;top:0;width:400px;height:300px;background:rgba(0,0,0,.4)",
		);
		frame(&mut doc, &mut views, page, 10.0);
		assert_eq!(views.due(10.0), Some(10.0 + COVER_WAIT_MS));
		assert!(!views.overdue(10.0));
		let late = 11.0 + COVER_WAIT_MS;
		assert!(views.overdue(late), "the wait ran out");
		views.live[0].retake = Some(late + 5.0);
		assert_eq!(views.due(late), Some(late + 5.0), "a past deadline hides no later one");
		views.live[0].retake = None;
		assert_eq!(frame(&mut doc, &mut views, page, 10.0 + COVER_WAIT_MS), (true, false));
		assert!(views.overdue(10.0 + COVER_WAIT_MS), "the next frame paints the still");
		assert_eq!(frame(&mut doc, &mut views, page, 20.0 + COVER_WAIT_MS), (true, true));
	}

	#[test]
	fn a_page_resized_under_its_cover_lays_out_at_its_new_size_and_is_taken_again() {
		let (mut doc, page, menu, mut views) = scene();
		frame(&mut doc, &mut views, page, 0.0);
		doc.set_style(
			menu,
			"position:absolute;left:0;top:0;width:400px;height:300px;background:rgba(0,0,0,.4)",
		);
		frame(&mut doc, &mut views, page, 10.0);
		assert!(doc.take_web_requests(page).snapshot);
		still(&mut doc, page);
		frame(&mut doc, &mut views, page, 20.0);
		assert_eq!(frame(&mut doc, &mut views, page, 30.0), (true, true));
		assert_eq!(views.live[0].next.rect, Rect::new(0.0, 0.0, 200.0, 200.0), "where it was");

		// Resize after the original cover timeout, with no animation left.
		doc.update(300.0);
		doc.set_style(page, "position:absolute;left:0;top:0;width:300px;height:200px");
		assert_eq!(frame(&mut doc, &mut views, page, 300.0), (true, true), "still covered");
		assert_eq!(
			views.live[0].next.rect,
			Rect::new(0.0, 0.0, 300.0, 200.0),
			"the page lays out at its new size out of sight"
		);
		assert!(!doc.take_web_requests(page).snapshot, "not before the size holds");
		let retake = 300.0 + RETAKE_MS;
		assert_eq!(views.due(300.0), Some(retake));
		doc.wake_at(310.0);
		doc.update(310.0);
		assert_eq!(doc.next_app_timer_due(), Some(retake), "the retake still gets a host sync");
		frame(&mut doc, &mut views, page, retake);
		assert!(doc.take_web_requests(page).snapshot, "then its still is taken again");
		frame(&mut doc, &mut views, page, retake + 10.0);
		assert!(!doc.take_web_requests(page).snapshot, "once");
	}

	#[test]
	fn pinch_to_page_change_stages_and_updates_host_look() {
		let (mut doc, page, _, mut views) = scene();
		frame(&mut doc, &mut views, page, 0.0);
		{
			let live = &mut views.live[0];
			live.look.clone_from(&live.next);
		}
		assert!(!views.live[0].next.pinch_to_page);
		doc.set_web_pinch_to_page(page, true);
		assert!(views.stage(&mut doc, CAPS, 10.0), "toggling pinch_to_page marks dirty");
		assert!(views.live[0].next.pinch_to_page);
		assert!(views.live[0].next.restyled(&views.live[0].look));
		let mut host = WebViewLook::default();
		host_look(&views.live[0].next, &mut host);
		assert!(host.pinch_to_page);
	}
}

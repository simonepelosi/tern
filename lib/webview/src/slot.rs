//! Web views embedded in the document (Electron's `WebContentsView`): an
//! element whose box shows a web page drawn by the system's browser engine.
//!
//! [`WebDocument::embed_web`] gives an element a web view slot (a
//! [`WebSlot`], the document's native view slot of the element): the address
//! the page should show. The [`WebViews`](crate::WebViews) extension owns
//! the native views and keeps them in step with the slots after every event
//! and frame: one view per slot, placed over its element's box, hidden while
//! the element is out of sight or the app hides it
//! ([`WebDocument::set_web_hidden`]: its overlays cover the area, since the
//! page draws above everything the document draws), loading the slot's
//! address when it changes, passing on history commands
//! ([`WebDocument::web_nav`]) and keyboard focus ([`WebDocument::web_focus`];
//! a page may leave a plain Escape to the app,
//! [`WebDocument::set_web_escapes`]),
//! zooming the page as the app asks ([`WebDocument::set_web_page_zoom`]), and
//! gone with the slot ([`WebDocument::unembed_web`], or removing the
//! element). A page the app keeps working with while its element does not
//! show stays live out of sight instead of hiding
//! ([`WebDocument::set_web_offstage`]). A page that plays video or audio
//! says so ([`WebDocument::set_web_needs`]), for hosts whose engine of
//! choice cannot.
//!
//! What the page reports reaches the element as
//! [`EventKind::Native`](stencil_ui::EventKind::Native) carrying a
//! [`WebEvent`] ([`WebEvent::of`]) through [`deliver`], bubbling like other
//! events; headless drivers, which have no web views, play those reports
//! from the scenario's `webview` command.
//!
//! The native view mirrors its element's CSS ([`WebDocument::web_layers`],
//! over the document's [`NativeLayer`]s): the per-corner `border-radius`,
//! the ancestors' `overflow` clip, the opacity it composites with (animations
//! included), `pointer-events` (`none`: clicks reach the document under it;
//! `-stencil-wheel` keeps the wheel with the page and lets the rest through),
//! the paint order (views stack like their elements paint), and the elements
//! marked as holes painting above it
//! ([`Document::set_native_hole`](stencil_ui::Document::set_native_hole)),
//! which the view does not cover while they show (a terminal floating over a
//! page).
//!
//! Where the host's engine draws pages offscreen, a page shows in the
//! document itself ([`WebSlot::in_scene`]): the element's screen draws each
//! frame, so the page stacks, clips, fades and transforms like the rest of
//! the document. Elsewhere it shows in a native view above the document, and
//! anything else the document paints above the page that overlaps it (a
//! menu, a dialog, a floating card: [`WebLayer::occluders`]) would show under
//! the native view, so the driver covers the page while it lasts
//! ([`WebSlot::covered`]): the native view stays live out of sight and the
//! element's screen draws the page's still under a blur or the covering
//! scrim's own backdrop effect. Apps list nothing for
//! this; the paint order decides. The screen is a child the driver keeps
//! last in the element (`div.web-screen`, absolutely positioned over it, so
//! the element is its containing block): it draws the page's frames, or the
//! covered page's still, over the element's own content.
//!
//! Motion a native view cannot follow (scaling, cropping) shows a still of
//! the page instead: [`WebDocument::web_snapshot`] asks for one, which
//! arrives as [`WebEvent::Snapshot`] (an image registered with the
//! document), and [`WebDocument::set_web_frozen`] hides the native view while
//! the document draws the still. Hosts that cannot take one (the web,
//! headless) never answer, nor does a page before its first frame (Linux) or
//! a failed capture; the element's own content shows meanwhile. The native
//! page never shows in a capture of the document (a subtree snapshot): one
//! meant to show the page waits for a still and draws it in the element, as
//! for a frozen view. [`WebDocument::web_capture`] asks for a still whose
//! pixels the app keeps ([`WebDocument::take_web_capture`]), to draw the
//! page before its view shows it another time; [`WebEvent::Painted`] says
//! when the page's own first frame shows.
//!
//! A page whose addresses live elsewhere than where the web view runs (the
//! files and `localhost` of the remote machine a block belongs to) takes a
//! [`WebAddresses`] ([`WebDocument::set_web_addresses`]): the app and the
//! slot keep the addresses as written, the web view loads what the route
//! maps them to, and the addresses it reports come back mapped the other
//! way.

use std::{borrow::Cow, ops::Range, rc::Rc, sync::Arc};

use stencil_math::{Corners, Mat4};
pub use stencil_platform::{WebNeeds, WebProxyProtocol};
use stencil_ui::{
	Document, Event, ImageKey, NativeHole, NativeLayer, NativeView, NodeId,
	gfx::{Rect, Size},
};

/// A history or loading command for a web view ([`WebDocument::web_nav`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebNav {
	/// Back one history entry.
	Back,
	/// Forward one history entry.
	Forward,
	/// Load the page again.
	Reload,
	/// Stop loading.
	Stop,
}

/// What a web view reported (the payload of its element's
/// [`EventKind::Native`](stencil_ui::EventKind::Native), [`WebEvent::of`]).
#[derive(Clone, Debug, PartialEq)]
pub enum WebEvent {
	/// The page's title changed (empty: it has none).
	Title(String),
	/// The address shown changed: a navigation committed, redirected or
	/// moved within the document.
	Url(String),
	/// Loading progressed, `0..=1`; `1` when the page finished loading or
	/// failed.
	Progress(f64),
	/// Loading failed, or the host cannot show web pages: the engine's
	/// message.
	Failed(String),
	/// The page's web process ended (it crashed, stopped responding or went
	/// over its memory limit): the view shows nothing more until a reload or
	/// another load. Unlike [`Self::Failed`], the page that was showing is
	/// gone too.
	Gone(String),
	/// Whether history can go back and forward now.
	History {
		/// [`WebNav::Back`] has somewhere to go.
		back:    bool,
		/// [`WebNav::Forward`] has somewhere to go.
		forward: bool,
	},
	/// The web view gained (`true`) or lost keyboard focus. A gain alone
	/// does not imply a click: the app or the page may have requested it.
	Focus(bool),
	/// A press in the web view gave it keyboard focus, reported instead of
	/// `Focus(true)` when the host can identify the press.
	PointerFocus,
	/// The page asked for a new window (a `target="_blank"` link,
	/// `window.open`) at this address; nothing opens unless the app does, or
	/// lets the page open its popups ([`WebDocument::set_web_popups`]).
	NewWindow(String),
	/// The still asked for with [`WebDocument::web_snapshot`]: `key` is the
	/// image, registered with the document and kept by the slot as its
	/// [`WebSlot::still`]; `size` its device pixels, of the page as it
	/// showed when taken.
	Snapshot {
		/// The image.
		key:  ImageKey,
		/// Width and height in device pixels.
		size: [u32; 2],
	},
	/// The requested still failed, not the page. No new image was installed.
	SnapshotFailed,
	/// The Web Inspector asked for with [`WebDocument::web_inspect`] did not
	/// open in a window of its own: where it is instead.
	Inspector(WebInspector),
	/// The page asked for a security key or passkey (WebAuthn) and the
	/// engine refused it: the app is not entitled to serve them to any site
	/// (macOS `WebKit`), so the user may want the page in another browser.
	SecurityKey,
	/// The page tried to play audio or video the engine cannot load (WebKitGTK
	/// on Linux): what the user can do about it.
	MediaBlocked(String),
	/// The page's icon (favicon): the address of the `<link rel=icon>` it
	/// names, else its origin's `/favicon.ico`. macOS and Windows report it.
	Icon(String),
	/// The page scrolled: `y` is its vertical scroll offset in CSS px,
	/// `down` whether it moved toward the page's end. At most once a frame
	/// while it moves; macOS, iOS, Windows and the web (same-origin frames)
	/// report it, Linux does not.
	Scrolled {
		/// The vertical scroll offset, CSS px from the top.
		y:    f64,
		/// It moved down (toward the page's end) rather than up.
		down: bool,
	},
	/// The page's first frame after a main-frame commit is on screen in the
	/// native view: once per committed navigation. Hosts that cannot tell
	/// (the web, headless, Linux) never report it.
	Painted,
}

impl WebEvent {
	/// What the web view of `ev`'s element reported, when `ev` is a web
	/// view's report.
	pub fn of(ev: &Event) -> Option<&Self> {
		ev.native::<Self>()
	}
}

/// Where a page's Web Inspector is when it does not open in a window of its
/// own ([`WebEvent::Inspector`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebInspector {
	/// A web page at this address, for the app to show (WPE WebKit's
	/// inspector server).
	Page(String),
	/// Nowhere in the app: for the user, where to inspect the page instead
	/// (Safari on a Mac, the browser's developer tools) or why it cannot be.
	Unavailable(String),
}

/// How a web view slot's page shows this frame ([`WebDocument::web_layers`]),
/// in viewport CSS px: what the extension keeps its native view in step with.
#[derive(Clone, Debug, PartialEq)]
pub struct WebLayer {
	/// The element.
	pub node:          NodeId,
	/// The element's box through transforms, where the page lays out;
	/// `None` while it does not show (the app hides it; the element is
	/// detached, undisplayed, invisible, empty or clipped away).
	pub rect:          Option<Rect>,
	/// The element's own box size (before transforms): the size the page
	/// lays out at; while it does not show, the size it stays live at when
	/// [`Self::offstage`].
	pub size:          Size,
	/// It does not show, yet the app keeps its page live out of sight at
	/// `size` ([`WebDocument::set_web_offstage`]): drivers that can show a
	/// page translucent keep the native view laid out at `size`, invisible
	/// (`alpha` 0) and taking no input, behind the shown ones; else it hides.
	pub offstage:      bool,
	/// The element's box-to-viewport matrix (column-major, mapping `(0, 0)
	/// … size` onto the viewport) when it is more than a translation and a
	/// uniform scale (rotated, tilted in perspective, scaled unevenly);
	/// `None` when the page shows at `rect` (scaled by `zoom`).
	pub transform:     Option<Mat4>,
	/// The uniform scale the element shows at (1 unscaled) when it has no
	/// `transform`: the page keeps its layout viewport at `size` and is
	/// drawn `zoom` times as large at `rect` (never reflowed, still
	/// interactive).
	pub zoom:          f32,
	/// Compositor texels per page-box px; offstage pages use the host scale.
	pub density:       Option<f32>,
	/// A running animation or transition on the element or one of its
	/// ancestors moves or scales it ([`NativeLayer::moving`]): the page is
	/// in motion this frame.
	pub moving:        bool,
	/// The page zoom ([`WebDocument::set_web_page_zoom`]; 1: none): the page
	/// lays out at `size` over it and draws its content that many times
	/// larger (reflowed, as a browser's ⌘+ does), then shows at `zoom` or
	/// through `transform` as any page does.
	pub page_zoom:     f32,
	/// `border-radius` per corner (top-left, top-right, bottom-right,
	/// bottom-left), in the element's own box (before `transform`).
	pub radius:        Corners,
	/// The part of `rect` the ancestors' `overflow` clips leave showing;
	/// `None` when they leave all of it.
	pub clip:          Option<Rect>,
	/// The product of the element's and its ancestors' `opacity`
	/// (animations included).
	pub alpha:         f32,
	/// `pointer-events` is neither `none` nor `-stencil-wheel`: the page
	/// takes clicks and moves; else they reach the document under it.
	pub interactive:   bool,
	/// The page takes the wheel: it is `interactive`, or the element's
	/// `pointer-events` is `-stencil-wheel`.
	pub wheel:         bool,
	/// The page shows its scrollbars: the element's `scrollbar-width` is not
	/// `none` (hosts hide them without changing the page's layout).
	pub scrollbars:    bool,
	/// The page is isolated ([`WebDocument::set_web_isolated`]): the web
	/// platform gives its frame an opaque origin; native hosts ignore it.
	pub isolated:      bool,
	/// A plain Escape pressed while the page has the keyboard is the
	/// app's first ([`WebDocument::set_web_escapes`]).
	pub escapes:       bool,
	/// Trackpad pinches over the page go to the web page itself rather than
	/// bubbling up to the host view ([`WebDocument::set_web_pinch_to_page`]).
	pub pinch_to_page: bool,
	/// The document draws a still in its place
	/// ([`WebDocument::set_web_frozen`]): drivers keep the native view where
	/// it was, invisible and taking no input (so it stays live and can still
	/// take a snapshot).
	pub frozen:        bool,
	/// A top-layer scrim supplies the cover's backdrop effect
	/// ([`NativeLayer::scrim`]).
	pub scrim:         bool,
	/// The holes painting above it that show and overlap what shows of it
	/// ([`NativeLayer::holes`]): indices into the holes
	/// [`WebDocument::web_layers`] filled.
	pub holes:         Range<usize>,
	/// What the document paints above it over what shows, as boxes
	/// ([`NativeLayer::occluders`]; indices into the holes
	/// [`WebDocument::web_layers`] filled): drivers cover a page drawn above
	/// the document with its still ([`WebSlot::covered`]) while any is there,
	/// and keep the pointer from a page the document draws there.
	pub occluders:     Range<usize>,
}

impl WebLayer {
	/// Whether anything paints above it over what shows
	/// ([`Self::occluders`]).
	pub const fn occluded(&self) -> bool {
		self.occluders.start < self.occluders.end
	}
}

/// Where a page keeps its cookies, storage and caches
/// ([`WebDocument::set_web_profile`]). Hosts without stores of their own
/// keep every page in the default one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebProfile {
	/// The app's default store, shared by every page that names no other.
	#[default]
	Default,
	/// A persistent store of its own: the same name finds the same data in
	/// every run, and every page naming it shares it.
	Named(String),
	/// A store of the web view's own. On Android, the provider can keep
	/// data on disk until a subsequent app launch.
	Private,
}

/// A proxy that pages load through: one page's
/// ([`WebDocument::set_web_proxy`]) or the whole document's
/// ([`WebDocument::set_web_default_proxy`]).
///
/// Connections go to `host:port` as `protocol` says, with the credentials
/// `user` and `password`. Hosts set a proxy on a whole website data store:
/// with a `realm` (another network the proxy leads into, the same in every
/// run) the page keeps its data in a store of the realm beside its
/// profile's; without one the profile's own store loads through it, all but
/// this machine's own addresses (`localhost`, `127.0.0.1`, `::1`). Hosts
/// that cannot proxy a page (`stencil_platform::webview_proxies`) load it
/// directly.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WebProxy {
	/// Where the proxy leads, when not to the network this machine is on:
	/// names the stores of its pages.
	pub realm:    Option<String>,
	/// What it speaks.
	pub protocol: WebProxyProtocol,
	/// The host it listens on: a name or an IP address (IPv6 without
	/// brackets).
	pub host:     String,
	/// The port it listens on.
	pub port:     u16,
	/// The user name it asks for; empty when it asks for none.
	pub user:     String,
	/// The password it asks for.
	pub password: String,
}

impl WebProxy {
	/// Its address, `scheme://user:password@host:port`, the credentials
	/// (when it asks for any) percent-encoded.
	pub fn url(&self) -> String {
		crate::convert::host_web_proxy(self).url()
	}
}

impl std::fmt::Debug for WebProxy {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("WebProxy")
			.field("realm", &self.realm)
			.field("protocol", &self.protocol)
			.field("host", &self.host)
			.field("port", &self.port)
			.finish_non_exhaustive()
	}
}

/// Maps a page's addresses between how the app writes them and what its web
/// view loads ([`WebAddresses`]).
pub trait WebRoute: Send + Sync {
	/// What the web view loads for `shown`, an address the app showed;
	/// `None`: `shown` itself.
	fn load(&self, shown: &str) -> Option<String>;

	/// What the app shows for `loaded`, an address the web view reported;
	/// `None`: `loaded` itself.
	fn shown(&self, loaded: &str) -> Option<String>;
}

/// A page's [`WebRoute`] ([`WebDocument::set_web_addresses`]). Two are the
/// same when they are the same route.
#[derive(Clone)]
pub struct WebAddresses(pub Arc<dyn WebRoute>);

impl PartialEq for WebAddresses {
	fn eq(&self, other: &Self) -> bool {
		std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
	}
}

impl std::fmt::Debug for WebAddresses {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("WebAddresses(..)")
	}
}

/// One element's web view: what the document wants it to show and what it
/// reported last (the element's native view slot,
/// [`Document::native_slot`](stencil_ui::Document::native_slot)).
#[derive(Clone, Debug, PartialEq)]
pub struct WebSlot {
	/// The element whose box the page fills.
	pub node: NodeId,
	/// The address the page shows or is to load (empty: nothing yet, no web
	/// view).
	pub url: String,
	/// The title the page reported last.
	pub title: String,
	/// The app hides the page ([`WebDocument::set_web_hidden`]).
	pub hidden: bool,
	/// The document draws a still of the page in its place
	/// ([`WebDocument::set_web_frozen`]): the native view does not show.
	pub frozen: bool,
	/// The driver shows a still of the page in its place because the host
	/// cannot show the native view as the element shows (transformed, where
	/// web views cannot be): it hides the view and delivers fresh stills
	/// ([`WebEvent::Snapshot`]) while this lasts.
	pub stand_in: bool,
	/// The driver draws the page's still under something the native view
	/// would hide ([`WebLayer::occluders`]). Without a still the element's
	/// own content shows, except under a [`WebLayer::scrim`], where the
	/// live view remains visible but takes no input.
	pub covered: bool,
	/// The page shows in the document itself: its engine draws it offscreen
	/// and the element's screen draws its latest frame ([`Self::frame`]),
	/// so it stacks, clips, fades and transforms like any content and is
	/// never covered; its native view only takes input where nothing paints
	/// over it. Set by the window's driver, on hosts whose engine allows it.
	pub in_scene: bool,
	/// The latest frame of a page that shows in the document
	/// ([`Self::in_scene`]): its image and device pixel size. The slot owns
	/// it.
	pub frame: Option<(ImageKey, [u32; 2])>,
	/// When a frame is present, whether it is an engine buffer rather
	/// than a bitmap owned by the page element.
	#[cfg(target_os = "macos")]
	pub(crate) external_frame: bool,
	/// Its native view takes stills of the page: [`WebDocument::web_snapshot`]
	/// answers, unless the capture fails (set by the window's driver as it
	/// makes the view, on hosts that take them; never headless or on the
	/// web).
	pub stills: bool,
	/// The latest still of the page ([`WebEvent::Snapshot`]): its image and
	/// device pixel size. The slot owns it: the next still, removing the
	/// slot or [`WebDocument::release_web_still`] removes the image.
	pub still: Option<(ImageKey, [u32; 2])>,
	/// The page has keyboard focus: as last asked
	/// ([`WebDocument::web_focus`]) or reported ([`WebEvent::Focus`],
	/// [`WebEvent::PointerFocus`]).
	pub focused: bool,
	/// Where the page keeps its cookies and storage
	/// ([`WebDocument::set_web_profile`]).
	pub profile: WebProfile,
	/// The proxy of its own the page loads through
	/// ([`WebDocument::set_web_proxy`]; `None`: the document's,
	/// [`WebDocument::web_proxy`]).
	pub proxy: Option<WebProxy>,
	/// What its addresses load as ([`WebDocument::set_web_addresses`];
	/// `None`: as written).
	pub addresses: Option<WebAddresses>,
	/// What the page needs of the engine that draws it
	/// ([`WebDocument::set_web_needs`]).
	pub needs: WebNeeds,
	/// The page zoom asked for ([`WebDocument::set_web_page_zoom`]; 1:
	/// none).
	pub page_zoom: f32,
	/// The page is isolated ([`WebDocument::set_web_isolated`]).
	pub isolated: bool,
	/// A plain Escape is the app's before the page's
	/// ([`WebDocument::set_web_escapes`]).
	pub escapes: bool,
	/// The page may open popups in windows of the engine's own
	/// ([`WebDocument::set_web_popups`]).
	pub popups: bool,
	/// Trackpad pinches go to the web page itself
	/// ([`WebDocument::set_web_pinch_to_page`]).
	pub pinch_to_page: bool,
	/// While the element does not show, the size (CSS px) its page stays
	/// live at out of sight ([`WebDocument::set_web_offstage`]); `None`: it
	/// hides.
	pub offstage: Option<Size>,
	/// Set while `url` changed since the driver last took the slot's
	/// requests (a load owed): the address the page showed before it. A
	/// report of that address meanwhile is the replaced page's, late
	/// ([`take_in`]).
	load: Option<String>,
	/// History and loading commands for the driver.
	navs: Vec<WebNav>,
	/// A keyboard focus change for the driver.
	focus: Option<bool>,
	/// A still was asked for and not taken by the driver yet.
	snapshot: bool,
	/// The Web Inspector was asked for and not opened by the driver yet.
	inspect: bool,
	/// The next still's pixels are kept for the app as this address's
	/// ([`WebDocument::web_capture`]).
	capture: Option<String>,
	/// The pixels kept, until the app takes them
	/// ([`WebDocument::take_web_capture`]).
	captured: Option<WebCapture>,
	/// The element's screen ([`crate::screen`]), once the driver made it,
	/// and whether it is styled blurred.
	pub(crate) screen: Option<(NodeId, bool)>,
}

/// A still's pixels kept for the app ([`WebDocument::web_capture`]).
#[derive(Clone, PartialEq, Eq)]
pub struct WebCapture {
	/// The address the page showed when the still was asked for.
	pub url:    String,
	/// Width in device pixels.
	pub width:  u32,
	/// Height in device pixels.
	pub height: u32,
	/// Tightly packed rows, top to bottom: sRGB RGBA with premultiplied
	/// alpha.
	pub rgba:   Vec<u8>,
}

impl std::fmt::Debug for WebCapture {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "WebCapture({}x{})", self.width, self.height)
	}
}

impl WebSlot {
	/// Element `node`'s slot, with no address yet.
	const fn new(node: NodeId) -> Self {
		Self {
			node,
			url: String::new(),
			title: String::new(),
			hidden: false,
			frozen: false,
			stand_in: false,
			covered: false,
			in_scene: false,
			frame: None,
			#[cfg(target_os = "macos")]
			external_frame: false,
			stills: false,
			still: None,
			focused: false,
			profile: WebProfile::Default,
			proxy: None,
			addresses: None,
			needs: WebNeeds::Basic,
			page_zoom: 1.0,
			isolated: false,
			escapes: false,
			popups: false,
			pinch_to_page: false,
			offstage: None,
			load: None,
			navs: Vec::new(),
			focus: None,
			snapshot: false,
			inspect: false,
			capture: None,
			captured: None,
			screen: None,
		}
	}

	/// Whether its page has the keyboard: focused and not hidden.
	const fn keyboard(&self) -> bool {
		self.focused && !self.hidden
	}

	/// The address its web view loads for [`Self::url`] ([`WebRoute::load`]).
	pub fn load_url(&self) -> Cow<'_, str> {
		self
			.addresses
			.as_ref()
			.and_then(|route| route.0.load(&self.url))
			.map_or(Cow::Borrowed(self.url.as_str()), Cow::Owned)
	}
}

impl NativeView for WebSlot {
	fn kind(&self) -> &'static str {
		"web"
	}

	fn fields(&self) -> Vec<(&'static str, String)> {
		vec![("url", self.url.clone()), ("title", self.title.clone())]
	}

	#[cfg(target_os = "macos")]
	fn removed(self: Box<Self>, doc: &mut Document) {
		// The element already released its still and any bitmap frame.
		if self.external_frame
			&& let Some((key, _)) = self.frame
		{
			doc.remove_image(key);
		}
	}
}

/// What a driver owes a slot's web view ([`WebDocument::take_web_requests`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebRequests {
	/// Load the slot's `url` (it was re-pointed).
	pub load:     bool,
	/// History and loading commands, oldest first.
	pub navs:     Vec<WebNav>,
	/// Give the page keyboard focus (`true`) or hand it back to the
	/// document.
	pub focus:    Option<bool>,
	/// Take a still of the page ([`WebDocument::web_snapshot`]).
	pub snapshot: bool,
	/// Open the page's Web Inspector ([`WebDocument::web_inspect`]).
	pub inspect:  bool,
}

/// What the document keeps for its web views beside their slots
/// ([`Document::ext`]).
#[derive(Default)]
struct WebState {
	/// Stores whose website data is to be erased
	/// ([`WebDocument::clear_web_data`]), oldest first.
	clears: Vec<WebProfile>,
	/// Addresses whose servers are to be readied for a page of a store
	/// ([`WebDocument::warm_web`]), oldest first.
	warms:  Vec<(WebProfile, String)>,
	/// The proxy pages without one of their own load through
	/// ([`WebDocument::set_web_default_proxy`]).
	proxy:  Option<WebProxy>,
	/// The document's native layers, as [`WebDocument::web_layers`] reads
	/// them (capacity kept).
	native: Vec<NativeLayer>,
}

/// A document's web views (implemented for [`Document`], so for every
/// [`Ui`] too).
pub trait WebDocument {
	/// Gives element `node` a web view showing `url`, or points its web view
	/// there (a blank `url` changes nothing: the page has nowhere to go yet).
	/// The element is positioned (`position: relative` or other than
	/// `static`): its screen fills it ([`crate::screen`]).
	fn embed_web(&mut self, node: NodeId, url: &str);

	/// Keeps element `node`'s page in `profile`'s store, giving the element
	/// a slot with no address yet when it has none. A web view made already
	/// in another store is made again in this one: it loads the slot's
	/// address afresh there, its history gone.
	fn set_web_profile(&mut self, node: NodeId, profile: &WebProfile);

	/// Loads element `node`'s page through `proxy` (`None`: the document's,
	/// [`Self::set_web_default_proxy`]), giving the element a slot with no
	/// address yet when it has none. A web view made already another way is
	/// made again this way: it loads the slot's address afresh, its history
	/// gone.
	fn set_web_proxy(&mut self, node: NodeId, proxy: Option<&WebProxy>);

	/// Loads every page of the document without a proxy of its own
	/// ([`Self::set_web_proxy`]) through `proxy` (`None`: directly). It names
	/// no realm: the pages keep the stores they have. Web views made already
	/// another way are made again, as [`Self::set_web_proxy`] says.
	///
	/// Documents of one process share their stores, so they are to agree on
	/// the proxy: a store loads as the last view made in it says.
	fn set_web_default_proxy(&mut self, proxy: Option<&WebProxy>);

	/// The proxy element `node`'s page loads through: its own, else the
	/// document's; `None` when it loads directly or has no web view.
	fn web_proxy(&self, node: NodeId) -> Option<&WebProxy>;

	/// Loads element `node`'s addresses as `addresses` maps them (`None`: as
	/// written), giving the element a slot with no address yet when it has
	/// none. A web view made already with another route is made again: it
	/// loads the slot's address afresh, its history gone.
	fn set_web_addresses(&mut self, node: NodeId, addresses: Option<&WebAddresses>);

	/// Says what element `node`'s page needs of the engine that draws it
	/// (video and audio playback, which Windows' WPE WebKit build lacks, so
	/// such a page is `WebView2`'s there), giving the element a slot with no
	/// address yet when it has none. A web view made already for other needs
	/// is made again: it loads the slot's address afresh, its history gone.
	fn set_web_needs(&mut self, node: NodeId, needs: WebNeeds);

	/// Erases every cookie, storage and cache entry of the store `profile`
	/// names: the driver asks the host at its next sync ([`Private`] is
	/// ignored: that data goes with its view). Once erased, every web view
	/// of this window keeping its data there reloads. Hosts without stores
	/// of their own erase nothing.
	///
	/// [`Private`]: WebProfile::Private
	fn clear_web_data(&mut self, profile: &WebProfile);

	/// Readies the server of `url` for a page about to load it in the store
	/// `profile` names (the user rests on a link, types an address): the
	/// driver asks the host at its next sync, which connects to it ahead of
	/// the page where its engine can (macOS and Windows with ABKit: DNS,
	/// TCP and TLS), else looks its host up (Linux), else does nothing
	/// (the system's `WKWebView` and `WebView2`, iOS, Android, the web). A
	/// [`Private`] store is ignored (each page has its own), and so is an
	/// address that is not `http` or `https`, and every one while the
	/// document has a proxy ([`Self::set_web_default_proxy`]). Not for pages
	/// loaded through one of their own ([`Self::set_web_proxy`]): their
	/// connections are the proxy's.
	///
	/// [`Private`]: WebProfile::Private
	fn warm_web(&mut self, profile: &WebProfile, url: &str);

	/// Zooms element `node`'s page by `zoom` (positive; 1: none) as a
	/// browser's page zoom does: it lays out at its box over `zoom`, its text
	/// and images that many times larger ([`WebLayer::page_zoom`]). Ignored
	/// without a web view.
	fn set_web_page_zoom(&mut self, node: NodeId, zoom: f32);

	/// Isolates element `node`'s page from the app: the web platform loads
	/// it in a sandboxed frame with an opaque origin (scripts run, no
	/// same-origin access, no referrer); native hosts ignore it. Gives the
	/// element a slot with no address yet when it has none
	/// ([`WebLayer::isolated`]).
	fn set_web_isolated(&mut self, node: NodeId, isolated: bool);

	/// Hands a plain Escape pressed while element `node`'s page has the
	/// keyboard to the app before the page (`escapes`): the document's key
	/// handlers get it, and the page only when they leave it unprevented, so
	/// the app can take the keyboard back from a page with it
	/// ([`WebLayer::escapes`]). Hosts that cannot ask first (the web, where
	/// a frame's keys never reach the app) give the page every key. Gives
	/// the element a slot with no address yet when it has none.
	fn set_web_escapes(&mut self, node: NodeId, escapes: bool);

	/// Lets element `node`'s page open the popups the user asks it for (a
	/// click that ends in a `window.open` with a size or position) in windows
	/// of the engine's own, unreported: they keep their `window.opener`, which
	/// sign-in popups answer through. Off (the default), and for every other
	/// new window, the page only asks ([`WebEvent::NewWindow`]). `WebView2`
	/// alone opens any (Windows). Ignored without a web view.
	fn set_web_popups(&mut self, node: NodeId, popups: bool);

	/// Sends trackpad pinches over element `node`'s page to the web page
	/// itself (`pinch_to_page`) instead of bubbling them up to the host view
	/// ([`WebLayer::pinch_to_page`]). Gives the element a slot with no
	/// address yet when it has none.
	fn set_web_pinch_to_page(&mut self, node: NodeId, pinch_to_page: bool);

	/// Keeps element `node`'s page live while the element does not show:
	/// laid out at `size` (CSS px), painting and running its timers as a
	/// shown page does, but invisible and taking no input
	/// ([`WebLayer::offstage`]), for a page something still works with out of
	/// the user's sight (a browser automation drives it). `None` (the
	/// default): the page hides while the element does not show, as a
	/// background tab does. Ignored without a web view.
	fn set_web_offstage(&mut self, node: NodeId, size: Option<Size>);

	/// Removes element `node`'s web view (removing the element does too).
	fn unembed_web(&mut self, node: NodeId);

	/// Drops element `node`'s still ([`WebSlot::still`]) and its image.
	fn release_web_still(&mut self, node: NodeId);

	/// Hands element `node`'s still ([`WebSlot::still`]) over: its image
	/// and device pixel size. The slot forgets it, so it outlives the web
	/// view ([`WebDocument::unembed_web`]). The element still owns the
	/// image until it goes or the taker calls [`Document::release_image_for`]
	/// with `node` and the key.
	fn take_web_still(&mut self, node: NodeId) -> Option<(ImageKey, [u32; 2])>;

	/// Moves element `node`'s web view through its history, reloads or stops
	/// it (ignored without one).
	fn web_nav(&mut self, node: NodeId, nav: WebNav);

	/// Gives element `node`'s web view keyboard focus (`true`) or hands it
	/// back to the document; asking for what it already has does nothing.
	fn web_focus(&mut self, node: NodeId, focus: bool);

	/// Hides element `node`'s web view while `hidden` (app policy: its
	/// overlays cover the element).
	fn set_web_hidden(&mut self, node: NodeId, hidden: bool);

	/// Keeps element `node`'s native web view out of sight while `frozen`
	/// (live, where it was, taking no input): the document draws a still of
	/// the page there instead ([`WebDocument::web_snapshot`]), so motion the
	/// native view cannot follow (scaling, cropping) shows the page moving.
	fn set_web_frozen(&mut self, node: NodeId, frozen: bool);

	/// Marks element `node`'s page as shown by a still the driver keeps
	/// fresh ([`WebSlot::stand_in`]); its element repaints.
	fn set_web_stand_in(&mut self, node: NodeId, stand_in: bool);

	/// Marks element `node`'s page as covered by its still, which something
	/// painting above it overlaps ([`WebSlot::covered`]); its screen
	/// repaints. The driver's own call: apps read the flag.
	fn set_web_covered(&mut self, node: NodeId, covered: bool);

	/// Marks element `node`'s page as one that shows in the document
	/// ([`WebSlot::in_scene`]), or no longer (its last frame goes); its
	/// screen repaints. The window's driver, as the host says.
	fn set_web_in_scene(&mut self, node: NodeId, in_scene: bool);

	/// Marks element `node`'s page as one whose native view takes stills
	/// ([`WebSlot::stills`]): the window's driver, as it makes the view.
	fn set_web_stills(&mut self, node: NodeId, stills: bool);

	/// Asks element `node`'s web view for a still of its page, delivered as
	/// [`WebEvent::Snapshot`] (ignored without one; hosts that cannot take
	/// one never answer).
	fn web_snapshot(&mut self, node: NodeId);

	/// Asks element `node`'s web view for a still as
	/// [`WebDocument::web_snapshot`] does, keeping a copy of its pixels for
	/// the app with the address the page shows now (the one it is leaving,
	/// while a load is owed): [`WebDocument::take_web_capture`] takes them
	/// as its [`WebEvent::Snapshot`] arrives. Ignored without a web view or
	/// a page.
	fn web_capture(&mut self, node: NodeId);

	/// Takes the pixels [`WebDocument::web_capture`] kept of element
	/// `node`'s page.
	fn take_web_capture(&mut self, node: NodeId) -> Option<WebCapture>;

	/// Opens element `node`'s page's Web Inspector (ignored without a web
	/// view): in a window of its own, or where the host says instead
	/// ([`WebEvent::Inspector`]). Headless drivers never open one.
	fn web_inspect(&mut self, node: NodeId);

	/// Fills `layers` with how every web view slot's page shows now (the
	/// ones whose element does not paint first, in slot order; then the
	/// rest in paint order, back to front: native views stack that way) and
	/// `holes` with the [`WebLayer::holes`] they index. Reads the last
	/// paint's order while nothing changed since, else works it out; the
	/// buffers keep their capacity.
	fn web_layers(&mut self, layers: &mut Vec<WebLayer>, holes: &mut Vec<NativeHole>);

	/// Element `node`'s web view slot.
	fn web_slot(&self, node: NodeId) -> Option<&WebSlot>;

	/// Every web view slot, in the order they were embedded.
	fn web_slots(&self) -> impl Iterator<Item = &WebSlot>;

	/// Takes what element `node`'s web view is owed since the driver last
	/// asked: a load of its address, history commands, a focus change, a
	/// still, the Web Inspector.
	fn take_web_requests(&mut self, node: NodeId) -> WebRequests;
}

impl WebDocument for Document {
	fn embed_web(&mut self, node: NodeId, url: &str) {
		let Some(slot) = slot_or_new(self, node) else {
			return;
		};
		if !url.is_empty() && slot.url != url {
			let before = std::mem::replace(&mut slot.url, url.to_owned());
			slot.load.get_or_insert(before);
			tracing::debug!(id = ?node, "web view navigation requested");
		}
	}

	fn set_web_profile(&mut self, node: NodeId, profile: &WebProfile) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.profile != *profile
		{
			slot.profile = profile.clone();
		}
	}

	fn set_web_proxy(&mut self, node: NodeId, proxy: Option<&WebProxy>) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.proxy.as_ref() != proxy
		{
			slot.proxy = proxy.cloned();
		}
	}

	fn set_web_default_proxy(&mut self, proxy: Option<&WebProxy>) {
		debug_assert!(proxy.is_none_or(|p| p.realm.is_none()), "a page of its own names a realm");
		if self.ext_ref::<WebState>().and_then(|s| s.proxy.as_ref()) != proxy {
			let state = self.ext::<WebState>();
			state.proxy = proxy.cloned();
			// Asked for before their connections were the proxy's.
			state.warms.clear();
		}
	}

	fn web_proxy(&self, node: NodeId) -> Option<&WebProxy> {
		let own = self.web_slot(node)?.proxy.as_ref();
		own.or_else(|| self.ext_ref::<WebState>()?.proxy.as_ref())
	}

	fn set_web_addresses(&mut self, node: NodeId, addresses: Option<&WebAddresses>) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.addresses.as_ref() != addresses
		{
			slot.addresses = addresses.cloned();
		}
	}

	fn set_web_needs(&mut self, node: NodeId, needs: WebNeeds) {
		if let Some(slot) = slot_or_new(self, node) {
			slot.needs = needs;
		}
	}

	fn clear_web_data(&mut self, profile: &WebProfile) {
		let clears = &mut self.ext::<WebState>().clears;
		if *profile != WebProfile::Private && !clears.contains(profile) {
			clears.push(profile.clone());
			tracing::debug!("website data erasure requested");
		}
	}

	fn warm_web(&mut self, profile: &WebProfile, url: &str) {
		let state = self.ext::<WebState>();
		if *profile == WebProfile::Private || state.proxy.is_some() {
			return;
		}
		state.warms.retain(|(p, u)| p != profile || u != url);
		state.warms.push((profile.clone(), url.to_owned()));
	}

	fn set_web_page_zoom(&mut self, node: NodeId, zoom: f32) {
		if let Some(slot) = slot_mut(self, node)
			&& slot.page_zoom != zoom
		{
			slot.page_zoom = zoom;
			self.mark_paint(node);
		}
	}

	fn set_web_isolated(&mut self, node: NodeId, isolated: bool) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.isolated != isolated
		{
			slot.isolated = isolated;
			self.mark_paint(node);
		}
	}

	fn set_web_escapes(&mut self, node: NodeId, escapes: bool) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.escapes != escapes
		{
			slot.escapes = escapes;
			self.mark_paint(node);
		}
	}

	fn set_web_popups(&mut self, node: NodeId, popups: bool) {
		if let Some(slot) = slot_mut(self, node) {
			slot.popups = popups;
		}
	}

	fn set_web_pinch_to_page(&mut self, node: NodeId, pinch_to_page: bool) {
		if let Some(slot) = slot_or_new(self, node)
			&& slot.pinch_to_page != pinch_to_page
		{
			slot.pinch_to_page = pinch_to_page;
			self.mark_paint(node);
		}
	}

	fn set_web_offstage(&mut self, node: NodeId, size: Option<Size>) {
		if let Some(slot) = slot_mut(self, node)
			&& slot.offstage != size
		{
			slot.offstage = size;
			self.mark_paint(node);
		}
	}

	fn unembed_web(&mut self, node: NodeId) {
		let Some(slot) = self.web_slot(node) else {
			return;
		};
		if let Some((screen, _)) = slot.screen {
			self.remove(screen);
		}
		self.set_web_in_scene(node, false);
		self.release_web_still(node);
		tracing::debug!(id = ?node, "web view slot removed");
		self.unembed_native(node);
	}

	fn release_web_still(&mut self, node: NodeId) {
		if let Some((key, _)) = self.take_web_still(node) {
			self.release_image_for(node, key);
		}
	}

	fn take_web_still(&mut self, node: NodeId) -> Option<(ImageKey, [u32; 2])> {
		let still = slot_mut(self, node)?.still.take()?;
		crate::screen::repaint(self, node);
		Some(still)
	}

	fn web_nav(&mut self, node: NodeId, nav: WebNav) {
		if let Some(slot) = slot_mut(self, node) {
			slot.navs.push(nav);
		}
	}

	fn web_focus(&mut self, node: NodeId, focus: bool) {
		if let Some(slot) = slot_mut(self, node)
			&& slot.focused != focus
		{
			slot.focused = focus;
			slot.focus = Some(focus);
			sync_keyboard(self, node);
		}
	}

	fn set_web_hidden(&mut self, node: NodeId, hidden: bool) {
		if let Some(slot) = slot_mut(self, node) {
			slot.hidden = hidden;
			sync_keyboard(self, node);
		}
	}

	fn set_web_frozen(&mut self, node: NodeId, frozen: bool) {
		if let Some(slot) = slot_mut(self, node) {
			slot.frozen = frozen;
		}
	}

	fn set_web_stand_in(&mut self, node: NodeId, stand_in: bool) {
		if let Some(slot) = slot_mut(self, node)
			&& slot.stand_in != stand_in
		{
			slot.stand_in = stand_in;
			self.mark_paint(node);
		}
	}

	fn set_web_covered(&mut self, node: NodeId, covered: bool) {
		if let Some(slot) = slot_mut(self, node)
			&& slot.covered != covered
		{
			slot.covered = covered;
			crate::screen::repaint(self, node);
		}
	}

	fn set_web_in_scene(&mut self, node: NodeId, in_scene: bool) {
		let Some(slot) = slot_mut(self, node).filter(|s| s.in_scene != in_scene) else {
			return;
		};
		slot.in_scene = in_scene;
		let frame = if in_scene { None } else { slot.frame.take() };
		if let Some((key, _)) = frame {
			self.remove_image(key);
		}
		crate::screen::repaint(self, node);
	}

	fn set_web_stills(&mut self, node: NodeId, stills: bool) {
		if let Some(slot) = slot_mut(self, node) {
			slot.stills = stills;
		}
	}

	fn web_snapshot(&mut self, node: NodeId) {
		if let Some(slot) = slot_mut(self, node) {
			slot.snapshot = true;
		}
	}

	fn web_capture(&mut self, node: NodeId) {
		if let Some(slot) = slot_mut(self, node) {
			let shown = slot.load.as_ref().unwrap_or(&slot.url);
			if !shown.is_empty() {
				slot.capture = Some(shown.clone());
				slot.snapshot = true;
			}
		}
	}

	fn take_web_capture(&mut self, node: NodeId) -> Option<WebCapture> {
		slot_mut(self, node).and_then(|s| s.captured.take())
	}

	fn web_inspect(&mut self, node: NodeId) {
		if let Some(slot) = slot_mut(self, node) {
			slot.inspect = true;
		}
	}

	fn web_layers(&mut self, layers: &mut Vec<WebLayer>, holes: &mut Vec<NativeHole>) {
		layers.clear();
		let mut native = std::mem::take(&mut self.ext::<WebState>().native);
		self.native_layers(&mut native, holes);
		#[allow(clippy::iter_with_drain, reason = "reuse the native layer buffer each frame")]
		for layer in native.drain(..) {
			let Some(slot) = self.web_slot(layer.node) else {
				continue;
			};
			layers.push(match layer.rect {
				Some(rect) if !slot.hidden => WebLayer {
					node:          layer.node,
					rect:          Some(rect),
					size:          layer.size,
					offstage:      false,
					transform:     layer.transform,
					zoom:          layer.zoom,
					density:       Some(layer.density),
					moving:        layer.moving,
					page_zoom:     slot.page_zoom,
					radius:        layer.radius,
					clip:          layer.clip,
					alpha:         layer.alpha,
					interactive:   layer.interactive,
					wheel:         layer.wheel,
					scrollbars:    layer.scrollbars,
					isolated:      slot.isolated,
					escapes:       slot.escapes,
					pinch_to_page: slot.pinch_to_page,
					frozen:        slot.frozen,
					scrim:         layer.scrim,
					holes:         layer.holes,
					occluders:     layer.occluders,
				},
				_ => hidden(slot),
			});
		}
		self.ext::<WebState>().native = native;
	}

	fn web_slot(&self, node: NodeId) -> Option<&WebSlot> {
		self.native_slot(node)?.view.downcast_ref()
	}

	fn web_slots(&self) -> impl Iterator<Item = &WebSlot> {
		self
			.native_slots()
			.iter()
			.filter_map(|s| s.view.downcast_ref::<WebSlot>())
	}

	fn take_web_requests(&mut self, node: NodeId) -> WebRequests {
		slot_mut(self, node).map_or_default(|slot| WebRequests {
			load:     slot.load.take().is_some(),
			navs:     std::mem::take(&mut slot.navs),
			focus:    slot.focus.take(),
			snapshot: std::mem::take(&mut slot.snapshot),
			inspect:  std::mem::take(&mut slot.inspect),
		})
	}
}

/// Slot `slot`, which does not show this frame: hidden, or live out of
/// sight at its [`WebSlot::offstage`] size (invisible, taking no input).
const fn hidden(slot: &WebSlot) -> WebLayer {
	let (size, offstage) = match slot.offstage {
		Some(size) => (size, true),
		None => (Size::ZERO, false),
	};
	WebLayer {
		node: slot.node,
		rect: None,
		size,
		transform: None,
		zoom: 1.0,
		density: None,
		moving: false,
		page_zoom: slot.page_zoom,
		radius: Corners::ZERO,
		clip: None,
		alpha: if offstage { 0.0 } else { 1.0 },
		interactive: !offstage,
		wheel: !offstage,
		scrollbars: true,
		isolated: slot.isolated,
		escapes: slot.escapes,
		pinch_to_page: slot.pinch_to_page,
		frozen: false,
		offstage,
		scrim: false,
		holes: 0..0,
		occluders: 0..0,
	}
}

/// Element `node`'s web view slot, mutably.
fn slot_mut(doc: &mut Document, node: NodeId) -> Option<&mut WebSlot> {
	doc.native_slot_mut(node)?.view.downcast_mut()
}

/// Element `node`'s web view slot, made (without an address) when it has no
/// native view; `None` when its native view is another kind's.
fn slot_or_new(doc: &mut Document, node: NodeId) -> Option<&mut WebSlot> {
	let made = doc.native_slot(node).is_none();
	let slot = doc
		.native_slot_or_embed(node, || Box::new(WebSlot::new(node)))
		.view
		.downcast_mut();
	if made {
		tracing::debug!(id = ?node, "web view slot created");
	} else if slot.is_none() {
		tracing::warn!(id = ?node, "the element's native view is no web view");
	}
	slot
}

/// Keeps element `node`'s native slot's keyboard flag in step with its web
/// view's focus and visibility.
fn sync_keyboard(doc: &mut Document, node: NodeId) {
	if let Some(native) = doc.native_slot_mut(node)
		&& let Some(keyboard) = native.view.downcast_ref::<WebSlot>().map(WebSlot::keyboard)
	{
		native.keyboard = keyboard;
	}
}

/// Keeps a copy of `still`'s pixels when element `node`'s slot asked for
/// them ([`WebDocument::web_capture`]): the driver, as the still arrives.
pub fn keep_capture(doc: &mut Document, node: NodeId, still: &stencil_platform::WebViewSnapshot) {
	if let Some(slot) = slot_mut(doc, node)
		&& let Some(url) = slot.capture.take()
	{
		slot.captured = Some(WebCapture {
			url,
			width: still.width,
			height: still.height,
			rgba: still.rgba.clone(),
		});
	}
}

/// Takes the stores whose website data the driver is to erase
/// ([`WebDocument::clear_web_data`]), each once, oldest first.
pub fn take_clears(doc: &mut Document) -> Vec<WebProfile> {
	std::mem::take(&mut doc.ext::<WebState>().clears)
}

/// Takes the addresses whose servers the driver is to ready
/// ([`WebDocument::warm_web`]), oldest first.
pub fn take_warms(doc: &mut Document) -> Vec<(WebProfile, String)> {
	std::mem::take(&mut doc.ext::<WebState>().warms)
}

/// `event` from element `node`'s web view with the addresses it carries as
/// the app writes them ([`WebRoute::shown`]).
pub fn shown(doc: &Document, node: NodeId, event: WebEvent) -> WebEvent {
	let Some(route) = doc
		.native_slot(node)
		.and_then(|n| n.view.downcast_ref::<WebSlot>())
		.and_then(|slot| slot.addresses.as_ref())
	else {
		return event;
	};
	match event {
		WebEvent::Url(url) => WebEvent::Url(route.0.shown(&url).unwrap_or(url)),
		WebEvent::NewWindow(url) => WebEvent::NewWindow(route.0.shown(&url).unwrap_or(url)),
		event => event,
	}
}

/// Element `node`'s slot takes in `event`: the title, the address it shows
/// now (nothing to load), its focus and its still (the one it replaces
/// removed). Returns whether `node` has a web view and `event` is news: the
/// address the slot was pointed away from, reported before the driver took
/// that load, is the replaced page's late report (its load finishing as the
/// new address was asked for); it is dropped, so neither the slot nor the
/// app takes it over the address owed.
pub fn take_in(doc: &mut Document, node: NodeId, event: &WebEvent) -> bool {
	let Some(slot) = slot_mut(doc, node) else {
		tracing::debug!(id = ?node, "web view event has no slot");
		return false;
	};
	let mut replaced = None;
	match event {
		WebEvent::Url(url) if !url.is_empty() && slot.load.as_deref() == Some(url.as_str()) => {
			tracing::debug!(id = ?node, "late address report of the replaced page dropped");
			return false;
		},
		WebEvent::Title(title) => title.clone_into(&mut slot.title),
		WebEvent::Url(url) if !url.is_empty() => url.clone_into(&mut slot.url),
		WebEvent::Focus(focused) => slot.focused = *focused,
		WebEvent::PointerFocus => {
			slot.focused = true;
			// A click supersedes a pending return of focus to the document.
			slot.focus = None;
		},
		WebEvent::SnapshotFailed => slot.capture = None,
		WebEvent::Snapshot { key, size } => {
			replaced = slot
				.still
				.replace((*key, *size))
				.map(|(old, _)| old)
				.filter(|old| old != key);
		},
		_ => {},
	}
	if matches!(event, WebEvent::Focus(_) | WebEvent::PointerFocus) {
		sync_keyboard(doc, node);
	}
	if let Some(old) = replaced {
		doc.release_image_for(node, old);
	}
	if matches!(event, WebEvent::Snapshot { .. }) {
		crate::screen::repaint(doc, node);
	}
	true
}

/// Delivers what element `node`'s web view reported: the slot keeps the
/// title and the address it shows now (nothing to load), then
/// [`EventKind::Native`](stencil_ui::EventKind::Native) carrying `event`
/// ([`WebEvent::of`]) runs at `node` and bubbles.
///
/// Returns whether a handler ran; `false` when `node` has no web view or
/// the report is a replaced page's late one ([`take_in`]).
pub fn deliver(doc: &mut Document, node: NodeId, event: WebEvent) -> bool {
	let event = shown(doc, node, event);
	if !take_in(doc, node, &event) {
		return false;
	}
	doc.native_event(node, Rc::new(event))
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	use stencil_ui::{EventKind, Tag};

	use super::*;

	#[test]
	fn slots_load_when_repointed_and_go_with_their_element() {
		let mut doc = Document::new();
		let page = doc.create(Tag::Div);
		doc.append(doc.body(), page);
		doc.embed_web(page, "");
		assert!(!doc.take_web_requests(page).load, "a blank page has nowhere to go");
		doc.embed_web(page, "https://example.com/");
		doc.web_nav(page, WebNav::Reload);
		doc.web_focus(page, true);
		doc.web_focus(page, true);
		doc.web_inspect(page);
		assert_eq!(doc.take_web_requests(page), WebRequests {
			load:     true,
			navs:     vec![WebNav::Reload],
			focus:    Some(true),
			snapshot: false,
			inspect:  true,
		});
		doc.embed_web(page, "https://example.com/");
		assert_eq!(doc.take_web_requests(page), WebRequests::default());
		doc.remove(page);
		assert_eq!(doc.web_slots().count(), 0);
	}

	#[test]
	fn a_focused_shown_page_has_the_keyboard() {
		let mut doc = Document::new();
		let page = doc.create(Tag::Div);
		doc.append(doc.body(), page);
		doc.embed_web(page, "https://example.com/");
		let keyboard = |doc: &Document| doc.native_slot(page).is_some_and(|s| s.keyboard);
		doc.web_focus(page, true);
		assert!(keyboard(&doc));
		doc.set_web_hidden(page, true);
		assert!(!keyboard(&doc), "a hidden page has no keys");
		doc.set_web_hidden(page, false);
		assert!(keyboard(&doc));

		// The user can click back into the page before the driver has
		// applied the document's request to take the keyboard.
		doc.web_focus(page, false);
		deliver(&mut doc, page, WebEvent::PointerFocus);
		assert!(keyboard(&doc));
		assert_eq!(doc.take_web_requests(page).focus, None);
	}

	#[test]
	fn pages_load_through_the_documents_proxy_unless_they_have_their_own() {
		let mut doc = Document::new();
		let [local, remote] = std::array::from_fn(|_| {
			let page = doc.create(Tag::Div);
			doc.append(doc.body(), page);
			doc.embed_web(page, "https://example.com/");
			page
		});
		let upstream = WebProxy {
			realm:    None,
			protocol: WebProxyProtocol::Http,
			host:     String::from("proxy.lan"),
			port:     7890,
			user:     String::new(),
			password: String::new(),
		};
		let host = WebProxy { realm: Some(String::from("me@devbox")), ..upstream.clone() };
		doc.set_web_proxy(remote, Some(&host));
		doc.warm_web(&WebProfile::Default, "https://a.dev/");
		doc.set_web_default_proxy(Some(&upstream));
		doc.warm_web(&WebProfile::Default, "https://b.dev/");
		assert_eq!(doc.web_proxy(local), Some(&upstream));
		assert_eq!(doc.web_proxy(remote), Some(&host));
		assert!(take_warms(&mut doc).is_empty(), "no connection goes around the proxy");
		doc.set_web_default_proxy(None);
		doc.warm_web(&WebProfile::Default, "https://b.dev/");
		assert_eq!(doc.web_proxy(local), None);
		assert_eq!(doc.web_proxy(remote), Some(&host));
		assert_eq!(take_warms(&mut doc).len(), 1);
	}

	#[test]
	fn a_proxys_address_escapes_its_credentials_and_brackets_ipv6() {
		let proxy = |host: &str, user: &str, password: &str| WebProxy {
			realm:    None,
			protocol: WebProxyProtocol::Http,
			host:     host.to_owned(),
			port:     8080,
			user:     user.to_owned(),
			password: password.to_owned(),
		};
		assert_eq!(proxy("127.0.0.1", "", "").url(), "http://127.0.0.1:8080");
		assert_eq!(proxy("::1", "", "").url(), "http://[::1]:8080");
		assert_eq!(
			proxy("proxy.lan", "a b:c@d/é", "tern-1.x_~").url(),
			"http://a%20b%3Ac%40d%2F%C3%A9:tern-1.x_~@proxy.lan:8080"
		);
		let socks = WebProxy { protocol: WebProxyProtocol::Socks5, ..proxy("::1", "me", "p@ss") };
		assert_eq!(socks.url(), "socks5://me:p%40ss@[::1]:8080");
	}

	#[test]
	fn data_erasures_reach_the_driver_once_per_store_and_never_for_private_pages() {
		let mut doc = Document::new();
		let named = WebProfile::Named(String::from("work"));
		doc.clear_web_data(&named);
		doc.clear_web_data(&WebProfile::Private);
		doc.clear_web_data(&WebProfile::Default);
		doc.clear_web_data(&named);
		assert_eq!(take_clears(&mut doc), [named, WebProfile::Default]);
		assert!(take_clears(&mut doc).is_empty());
	}

	/// A 400×300 document whose body holds `.stage` (overflow hidden) and a
	/// page element `page` with a web view, placed by `page_css`.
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
		doc.embed_web(page, "https://example.com/");
		(doc, stage, page)
	}

	/// `doc`'s layers and holes.
	fn derive(doc: &mut Document) -> (Vec<WebLayer>, Vec<NativeHole>) {
		let (mut layers, mut holes) = (Vec::new(), Vec::new());
		doc.web_layers(&mut layers, &mut holes);
		(layers, holes)
	}

	#[test]
	fn isolation_reaches_the_layer() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		assert!(!derive(&mut doc).0[0].isolated, "pages share the app's origin by default");
		doc.set_web_isolated(page, true);
		assert!(derive(&mut doc).0[0].isolated);
		doc.set_web_isolated(page, false);
		assert!(!derive(&mut doc).0[0].isolated);
	}

	#[test]
	fn a_page_that_leaves_escape_to_the_app_says_so_on_its_layer() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		assert!(!derive(&mut doc).0[0].escapes, "a page gets every plain key by default");
		doc.set_web_escapes(page, true);
		assert!(derive(&mut doc).0[0].escapes);
	}

	fn show_frame(doc: &mut Document, page: NodeId, red: u8) {
		use stencil_platform::{WebPixels, WebViewSnapshot};

		let still = WebViewSnapshot { width: 1, height: 1, rgba: vec![red, 0, 0, 255] };
		crate::screen::show(doc, page, WebPixels::Still(still));
	}

	#[test]
	fn web_frames_leave_accessibility_idle_but_page_changes_reach_the_tree() {
		use stencil_ui::a11y::{Pending, accesskit, node_id};

		fn exposed(tree: &accesskit::TreeUpdate, id: NodeId) -> Option<&accesskit::Node> {
			tree
				.nodes
				.iter()
				.find(|(key, _)| *key == node_id(id))
				.map(|(_, node)| node)
		}

		let (mut doc, _, page) = scene("position:relative;width:100px;height:100px");
		doc.set_attr(page, "role", "group");
		doc.set_attr(page, "aria-label", "Browser");
		doc.set_web_in_scene(page, true);
		show_frame(&mut doc, page, 0);
		let (screen, _) = doc.web_slot(page).unwrap().screen.unwrap();
		// Give the screen a name so its absence really tests pruning.
		doc.set_attr(screen, "role", "img");
		doc.set_attr(screen, "aria-label", "Preview");
		doc.update(0.0);
		let tree = doc.accessibility_update(None, true).unwrap();
		assert_eq!(exposed(&tree, page).unwrap().label(), Some("Browser"));
		assert!(exposed(&tree, screen).is_none());

		let generation = doc.generation();
		for red in [16, 32, 48] {
			show_frame(&mut doc, page, red);
			doc.update(f64::from(red));
			assert_eq!(doc.accessibility_pending(None), Pending::None);
			assert!(!doc.accessibility_dirty(None));
		}
		assert_eq!(doc.generation(), generation);

		doc.set_style(page, "position:relative;width:160px;height:100px");
		show_frame(&mut doc, page, 64);
		doc.update(64.0);
		let moved = doc.accessibility_update(None, false).unwrap();
		let bounds = exposed(&moved, page).unwrap().bounds().unwrap();
		assert_eq!(bounds.x1 - bounds.x0, 160.0);

		doc.set_attr(page, "aria-label", "Documentation");
		show_frame(&mut doc, page, 80);
		doc.update(80.0);
		let named = doc.accessibility_update(None, false).unwrap();
		assert_eq!(exposed(&named, page).unwrap().label(), Some("Documentation"));
		assert!(exposed(&named, screen).is_none());

		doc.remove_attr(screen, "aria-hidden");
		doc.update(96.0);
		let shown = doc.accessibility_update(None, false).unwrap();
		assert_eq!(exposed(&shown, screen).unwrap().label(), Some("Preview"));
		assert!(!doc.accessibility_dirty(None));
		show_frame(&mut doc, page, 112);
		assert!(doc.accessibility_dirty(None), "an exposed screen keeps normal invalidation");
	}

	#[cfg(native)]
	#[test]
	fn replacing_a_web_frame_repaints_the_screen_without_layout() {
		use stencil_ui::{
			Dirty,
			color::{Rgba, Rgba8},
			gfx,
		};

		let Ok(gpu) = gfx::Gpu::new() else {
			tracing::warn!("no GPU for web frame readback");
			return;
		};
		let mut renderer = gfx::Renderer::new(&gpu);
		let (mut doc, _, page) = scene("position:relative;width:100px;height:100px");
		doc.set_web_in_scene(page, true);
		for red in [0, 255] {
			show_frame(&mut doc, page, red);
			let (screen, _) = doc.web_slot(page).unwrap().screen.unwrap();
			assert!(doc.node(screen).dirty().contains(Dirty::CONTENT));
			if red != 0 {
				assert!(!doc.needs_flush());
			}
			doc.update(f64::from(red));
			let scene = doc.scene(&gpu, &mut renderer).clone();
			let image =
				renderer.render_to_image(&gpu, &scene, &mut doc.fonts, 400, 300, 1.0, Rgba::WHITE);
			assert_eq!(image.pixel(50, 50), Rgba8([red, 0, 0, 255]));
			assert!(!doc.node(screen).dirty().contains(Dirty::CONTENT));
		}
	}

	#[test]
	fn a_failed_capture_cannot_claim_the_next_unrelated_still() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		assert!(doc.take_web_requests(page).load);
		doc.web_capture(page);
		assert!(doc.take_web_requests(page).snapshot);
		assert!(take_in(&mut doc, page, &WebEvent::SnapshotFailed));
		doc.web_snapshot(page);
		keep_capture(&mut doc, page, &stencil_platform::WebViewSnapshot {
			width:  1,
			height: 1,
			rgba:   vec![255; 4],
		});
		assert!(doc.take_web_capture(page).is_none());
	}

	#[test]
	fn pinch_to_page_reaches_the_layer() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		assert!(!derive(&mut doc).0[0].pinch_to_page, "host pinch handling is the default");
		doc.set_web_pinch_to_page(page, true);
		assert!(derive(&mut doc).0[0].pinch_to_page);
		doc.set_web_pinch_to_page(page, false);
		assert!(!derive(&mut doc).0[0].pinch_to_page);
	}

	#[test]
	fn a_still_handed_over_outlives_its_web_view() {
		let (mut doc, _, page) = scene("width:100px;height:100px");
		let image = |doc: &mut Document| {
			doc.add_image_for(page, stencil_ui::gfx::ImageData {
				width:  1,
				height: 1,
				format: stencil_ui::gfx::ImageFormat::Rgba8Premul,
				bytes:  vec![0; 4],
			})
		};
		let kept = image(&mut doc);
		assert!(take_in(&mut doc, page, &WebEvent::Snapshot { key: kept, size: [1, 1] }));
		assert_eq!(doc.take_web_still(page), Some((kept, [1, 1])));
		assert_eq!(doc.take_web_still(page), None, "the slot forgot it");
		let dropped = image(&mut doc);
		assert!(take_in(&mut doc, page, &WebEvent::Snapshot { key: dropped, size: [1, 1] }));
		doc.unembed_web(page);
		let live = |doc: &Document, key| doc.images.get(&key).is_some_and(|e| e.size != [0, 0]);
		assert!(live(&doc, kept), "the page keeps the handed-over still");
		assert!(!live(&doc, dropped), "a still left with the slot goes with it");
		doc.remove(page);
		assert!(!live(&doc, kept), "the handed-over still goes with the page");
	}

	#[test]
	fn a_hidden_page_shows_no_box() {
		let (mut doc, stage, back) = scene("position:absolute;width:100px;height:100px;z-index:2");
		let front = doc.create(Tag::Div);
		doc.set_style(front, "position:absolute;width:100px;height:100px;z-index:3");
		doc.append(stage, front);
		doc.embed_web(front, "https://example.org/");
		doc.set_web_hidden(back, true);
		let (layers, _) = derive(&mut doc);
		assert_eq!(layers.iter().map(|l| l.node).collect::<Vec<_>>(), [back, front]);
		assert_eq!(layers[0].rect, None, "the app hides it");
		assert!(layers[1].rect.is_some());
	}

	#[test]
	fn an_offstage_page_stays_live_out_of_sight_only_while_its_element_does_not_show() {
		let (mut doc, _, page) = scene("position:absolute;width:300px;height:200px");
		doc.set_web_offstage(page, Some(Size::new(1280.0, 800.0)));
		let shown = derive(&mut doc).0.remove(0);
		assert_eq!(
			shown.rect,
			Some(Rect::new(0.0, 0.0, 300.0, 200.0)),
			"shown, it is where it shows"
		);
		assert_eq!((shown.offstage, shown.interactive, shown.alpha), (false, true, 1.0));
		doc.set_style(page, "display:none");
		let off = derive(&mut doc).0.remove(0);
		assert_eq!((off.rect, off.offstage, off.size), (None, true, Size::new(1280.0, 800.0)));
		assert_eq!((off.alpha, off.interactive, off.wheel), (0.0, false, false), "invisible, inert");
		doc.set_web_offstage(page, None);
		let hidden = derive(&mut doc).0.remove(0);
		assert!(!hidden.offstage && hidden.rect.is_none(), "without a size it hides");
	}

	#[test]
	fn reports_update_the_slot_and_bubble_to_handlers() {
		let mut doc = Document::new();
		let log: Rc<RefCell<Vec<WebEvent>>> = Rc::default();
		let page = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, page);
		let sink = Rc::clone(&log);
		doc.on(body, EventKind::Native, move |_, ev| {
			sink.borrow_mut().extend(WebEvent::of(ev).cloned());
		});
		let url = WebEvent::Url(String::from("https://example.com/next"));
		assert!(!deliver(&mut doc, page, url.clone()), "no web view yet");
		doc.embed_web(page, "https://example.com/");
		doc.take_web_requests(page);
		assert!(deliver(&mut doc, page, url.clone()));
		let title = WebEvent::Title(String::from("Next"));
		assert!(deliver(&mut doc, page, title.clone()));
		assert_eq!(&*log.borrow(), &[url, title]);
		let slot = doc.web_slot(page).expect("the slot");
		assert_eq!((slot.url.as_str(), slot.title.as_str()), ("https://example.com/next", "Next"));
		assert!(!doc.take_web_requests(page).load, "the page is already there");
	}

	/// Loads `file:///…` as `http://host.test/…` and back.
	struct Files;

	impl WebRoute for Files {
		fn load(&self, shown: &str) -> Option<String> {
			shown
				.strip_prefix("file:///")
				.map(|rest| format!("http://host.test/{rest}"))
		}

		fn shown(&self, loaded: &str) -> Option<String> {
			loaded
				.strip_prefix("http://host.test/")
				.map(|rest| format!("file:///{rest}"))
		}
	}

	/// A routed page's web view loads the address its route maps the slot's
	/// to, and what it reports, and asks for as a new window, reaches the
	/// slot and the app as the app writes it; an address the route leaves
	/// alone loads as written.
	#[test]
	fn a_routed_page_loads_mapped_and_reports_as_the_app_writes_it() {
		let mut doc = Document::new();
		let log: Rc<RefCell<Vec<WebEvent>>> = Rc::default();
		let page = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, page);
		let sink = Rc::clone(&log);
		doc.on(body, EventKind::Native, move |_, ev| {
			sink.borrow_mut().extend(WebEvent::of(ev).cloned());
		});
		let route = WebAddresses(Arc::new(Files));
		doc.set_web_addresses(page, Some(&route));
		doc.embed_web(page, "file:///srv/a.html");
		let slot = doc.web_slot(page).expect("the slot");
		assert_eq!(slot.load_url(), "http://host.test/srv/a.html");
		doc.take_web_requests(page);
		let moved = WebEvent::Url(String::from("http://host.test/srv/b.html"));
		assert!(deliver(&mut doc, page, moved));
		let opened = WebEvent::NewWindow(String::from("http://host.test/srv/c.html"));
		assert!(deliver(&mut doc, page, opened));
		assert_eq!(&*log.borrow(), &[
			WebEvent::Url(String::from("file:///srv/b.html")),
			WebEvent::NewWindow(String::from("file:///srv/c.html")),
		]);
		let slot = doc.web_slot(page).expect("the slot");
		assert_eq!(slot.url, "file:///srv/b.html");
		assert!(!doc.take_web_requests(page).load, "the page is already there");
		doc.embed_web(page, "https://example.com/");
		let slot = doc.web_slot(page).expect("the slot");
		assert_eq!(slot.load_url(), "https://example.com/");
	}

	#[test]
	fn dirty_region_patch_updates_existing_frame_in_place_without_reallocating() {
		use stencil_platform::{WebPatch, WebPixels, WebRect, WebViewSnapshot};

		let (mut doc, _, page) = scene("position:relative;width:100px;height:100px");
		doc.set_web_in_scene(page, true);
		let full = WebViewSnapshot { width: 4, height: 4, rgba: vec![0; 4 * 4 * 4] };
		crate::screen::show(&mut doc, page, WebPixels::Still(full));
		let (first_key, first_size) = doc.web_slot(page).unwrap().frame.unwrap();
		assert_eq!(first_size, [4, 4]);

		let patch = WebPatch {
			width:   4,
			height:  4,
			regions: vec![(WebRect { x: 1, y: 1, width: 2, height: 2 }, vec![255; 2 * 2 * 4])],
		};
		crate::screen::show(&mut doc, page, WebPixels::Patch(patch));
		let (after_patch_key, after_patch_size) = doc.web_slot(page).unwrap().frame.unwrap();
		assert_eq!(after_patch_key, first_key, "patch must update existing texture key in place");
		assert_eq!(after_patch_size, [4, 4]);

		// Same-size full frame also updates in place without changing image key.
		let full2 = WebViewSnapshot { width: 4, height: 4, rgba: vec![128; 4 * 4 * 4] };
		crate::screen::show(&mut doc, page, WebPixels::Still(full2));
		assert_eq!(doc.web_slot(page).unwrap().frame.unwrap().0, first_key);

		// A resized frame allocates a new image key.
		let resized = WebViewSnapshot { width: 6, height: 4, rgba: vec![64; 6 * 4 * 4] };
		crate::screen::show(&mut doc, page, WebPixels::Still(resized));
		let (resized_key, resized_size) = doc.web_slot(page).unwrap().frame.unwrap();
		assert_ne!(resized_key, first_key);
		assert_eq!(resized_size, [6, 4]);
	}
}

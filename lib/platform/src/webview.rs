//! Native web views embedded in the window (Electron's `WebContentsView`):
//! a page drawn by the system's browser engine over the app's surface, at a
//! rectangle the app keeps in step with its own layout.
//!
//! [`Host::create_webview`](crate::Host::create_webview) returns a
//! [`WebViewId`]; the app moves, shows, hides, navigates, focuses and
//! destroys it through the other `Host::*webview*` calls, and what the page
//! does comes back as [`Event::WebView`](crate::Event::WebView). macOS embeds
//! a `WKWebView` above the `CAMetalLayer` (where WPE WebKit is installed,
//! `~/.o2/lib/abkit`: the frames of a page of it, in a view there, the engine
//! in an `ABHost` child process of the app; started with
//! `STENCIL_WEBKIT=wpe`: the same, the engine in the app's process),
//! Windows a `WebView2` controller in a
//! child window, Android a `WebView` above the activity's `SurfaceView`,
//! Linux a WPE WebKit page (the installed one when there is
//! one, else the system's, else WebKitGTK 4.1's, rendered
//! offscreen; each loaded at run time) on subsurfaces of the
//! window, the web an `<iframe>` over the canvas (cross-origin frames report
//! no title, history or focus beyond the frame itself).
//!
//! A web view sits above everything the app draws, so the app keeps it out
//! of sight while anything it draws covers the area; a page that shows in
//! the app's scene
//! instead ([`Host::webview_in_scene`](crate::Host::webview_in_scene): WPE
//! WebKit's on macOS) hands its frames to the app
//! ([`WebViewEvent::Frame`]), its view only taking input where the look's
//! holes leave it. Its [`WebViewLook`] mirrors the CSS of
//! the element it fills (corner radii, the ancestors' clip, opacity, pointer
//! input, holes for what floats above it);
//! [`Host::order_webviews`](crate::Host::order_webviews) stacks views like
//! their elements paint;
//! [`Host::begin_geometry`](crate::Host::begin_geometry) and
//! [`Host::commit_geometry`](crate::Host::commit_geometry) bracket a frame's
//! placements so they show with the frame the app presents inside them;
//! [`Host::webview_snapshot`](crate::Host::webview_snapshot) takes a still
//! of the page ([`WebViewEvent::Snapshot`]).

use std::sync::{
	OnceLock,
	atomic::{AtomicU64, Ordering},
};

use crate::Rect;
#[cfg(feature = "webview-drive")]
use crate::{WebAnswer, WebPageEvent};

/// What the app lets its web views' pages do and how they introduce
/// themselves: set once at startup ([`set_webview_policy`]; `#[app(web_views
/// = …)]`), read as each web view is made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebViewPolicy {
	/// The user agent pages see while no
	/// [`WebCall::Agent`](crate::WebCall::Agent) replaces it.
	pub user_agent:       UserAgent,
	/// Whether a page may take the keyboard itself (a script's `focus()`,
	/// `autofocus`, a driver's played click) rather than only through a
	/// click into it or [`Host::focus_webview`](crate::Host::focus_webview).
	/// macOS honors `false` through `WebKit`'s private
	/// `_setShouldSuppressFirstResponderChanges:` (the element still gets the
	/// page's focus); the other hosts leave focus to their engine.
	pub page_takes_focus: bool,
	/// Whether the Web Inspector can attach: Safari's Develop menu, the
	/// context menu's Inspect Element and
	/// [`Host::inspect_webview`](crate::Host::inspect_webview) on macOS and
	/// iOS, developer extras on Linux.
	pub inspectable:      bool,
}

impl WebViewPolicy {
	/// The engine's own user agent, pages taking focus as the engine lets
	/// them, inspectable in developer builds (not `cfg(stencil_shipping)`).
	pub const DEFAULT: Self = Self {
		user_agent:       UserAgent::Engine,
		page_takes_focus: true,
		inspectable:      !cfg!(stencil_shipping),
	};
}

impl Default for WebViewPolicy {
	fn default() -> Self {
		Self::DEFAULT
	}
}

/// The user agent of a web view's pages ([`WebViewPolicy::user_agent`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UserAgent {
	/// The engine's own.
	#[default]
	Engine,
	/// On macOS, `WebKit`'s agent with Safari's tokens appended
	/// (`Version/<installed Safari> Safari/605.1.15`): `WebKit`'s bare agent
	/// ends at `(KHTML, like Gecko)`, which some sites' browser checks read
	/// as an unsupported browser. The engine's own elsewhere.
	SafariCompatible,
}

/// The policy from [`set_webview_policy`].
static POLICY: OnceLock<WebViewPolicy> = OnceLock::new();

/// Sets the web view policy of the process; call before the first web view
/// is made. Later calls are ignored (returns `false`).
pub fn set_webview_policy(policy: WebViewPolicy) -> bool {
	let set = POLICY.set(policy).is_ok();
	if !set {
		tracing::debug!("the web view policy was already set");
	}
	set
}

/// The policy from [`set_webview_policy`], else [`WebViewPolicy::DEFAULT`].
pub fn webview_policy() -> WebViewPolicy {
	POLICY.get().copied().unwrap_or(WebViewPolicy::DEFAULT)
}

/// Whether the app set its web view policy at startup
/// ([`set_webview_policy`]): it shows web views, so their engine may start
/// ahead of the first.
#[cfg(any(target_os = "macos", windows))]
pub fn policy_set() -> bool {
	POLICY.get().is_some()
}

/// Identifies one web view of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WebViewId(pub u64);

impl WebViewId {
	/// A process-unique id.
	#[cfg_attr(test, allow(dead_code, reason = "hosts allocate ids"))]
	pub(crate) fn next() -> Self {
		static NEXT: AtomicU64 = AtomicU64::new(1);
		Self(NEXT.fetch_add(1, Ordering::Relaxed))
	}
}

/// Where a web view keeps its cookies, storage and caches
/// ([`Host::create_webview`](crate::Host::create_webview),
/// [`Host::clear_web_data`](crate::Host::clear_web_data)).
///
/// macOS and Linux honor it. Android requires multi-profile support for
/// non-default stores and uses disk-backed temporary profiles for private
/// pages. The other hosts keep every page in their default store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebStore<'a> {
	/// The app's default store, shared by every page that names no other.
	Default,
	/// A persistent store of its own: the same name finds the same data in
	/// every run, and every page naming it shares it.
	Named(&'a str),
	/// A store of the view's own. Android requests deletion on close
	/// and retries on launch. On macOS and Linux it stays in memory.
	Private,
}

impl WebStore<'_> {
	/// What kind of store it is (`default`, `named` or `private`), for logs:
	/// a name may hold a path, so logs leave it out.
	pub const fn kind(self) -> &'static str {
		match self {
			Self::Default => "default",
			Self::Named(_) => "named",
			Self::Private => "private",
		}
	}
}

/// What a [`WebProxy`] speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebProxyProtocol {
	/// HTTP: every connection a `CONNECT` tunnel (or, for `http:` on Linux,
	/// an absolute-form request), with Basic credentials.
	Http,
	/// SOCKS5 (RFC 1928), with a user name and password (RFC 1929).
	Socks5,
}

impl WebProxyProtocol {
	/// The scheme of its proxies' addresses ([`WebProxy::url`]).
	pub const fn scheme(self) -> &'static str {
		match self {
			Self::Http => "http",
			Self::Socks5 => "socks5",
		}
	}
}

/// A proxy that a web view's pages load through.
///
/// See [`Host::create_webview`](crate::Host::create_webview). Every
/// connection goes to `host:port` as `protocol` says, with the credentials
/// `user` and `password` unless `user` is empty.
///
/// Engines set a proxy on a whole website data store. A proxy leading into
/// another network names it (`realm`, the same in every run): its views
/// keep their data in a store of the realm's own beside the one they name,
/// and it carries every address. One without a realm is only another way
/// out of this machine: its views keep their data in the very store they
/// name, which loads through it for every view until one is made without a
/// proxy, and this machine's own addresses (`localhost`, `127.0.0.1`,
/// `::1`) load directly.
///
/// macOS (14 and later) and Linux honor it; on the other hosts, and older
/// macOS, the page loads directly ([`webview_proxies`]).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct WebProxy<'a> {
	/// Where the proxy leads, when not to the network this machine is on:
	/// names the stores of its views.
	pub realm:    Option<&'a str>,
	/// What it speaks.
	pub protocol: WebProxyProtocol,
	/// The host it listens on: a name or an IP address (IPv6 without
	/// brackets).
	pub host:     &'a str,
	/// The port it listens on.
	pub port:     u16,
	/// The user name it asks for; empty when it asks for none.
	pub user:     &'a str,
	/// The password it asks for.
	pub password: &'a str,
}

impl WebProxy<'_> {
	/// Its address, `scheme://user:password@host:port`, the credentials
	/// (when it asks for any) percent-encoded.
	pub fn url(&self) -> String {
		use std::fmt::Write as _;

		fn encode(out: &mut String, text: &str) {
			for byte in text.bytes() {
				if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
					out.push(char::from(byte));
				} else {
					let _ = write!(out, "%{byte:02X}");
				}
			}
		}
		let mut url = format!("{}://", self.protocol.scheme());
		if !self.user.is_empty() {
			encode(&mut url, self.user);
			url.push(':');
			encode(&mut url, self.password);
			url.push('@');
		}
		let _ = if self.host.contains(':') {
			write!(url, "[{}]:{}", self.host, self.port)
		} else {
			write!(url, "{}:{}", self.host, self.port)
		};
		url
	}
}

impl std::fmt::Debug for WebProxy<'_> {
	/// Without its credentials.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("WebProxy")
			.field("realm", &self.realm)
			.field("protocol", &self.protocol)
			.field("host", &self.host)
			.field("port", &self.port)
			.finish_non_exhaustive()
	}
}

/// Whether this host's web views load through a [`WebProxy`].
///
/// They do on macOS 14 and later (`WKWebsiteDataStore.proxyConfigurations`;
/// on any macOS when the app draws its pages with WPE WebKit in its own
/// process, never when in an `ABHost` process), Linux
/// (`WebKit`'s network proxy settings) and Windows when the app draws its
/// pages with WPE WebKit; Windows otherwise (`WebView2` sets a proxy for a
/// whole browser process), iOS, Android and the web load every page
/// directly.
#[cfg_attr(
	not(any(target_os = "macos", windows)),
	expect(clippy::missing_const_for_fn, reason = "other hosts ask their engine at run time")
)]
pub fn webview_proxies() -> bool {
	#[cfg(target_os = "macos")]
	{
		if crate::mac::wpe::enabled() {
			crate::mac::wpe::proxies()
		} else {
			crate::mac::web_proxies()
		}
	}
	#[cfg(target_os = "linux")]
	{
		true
	}
	#[cfg(windows)]
	{
		crate::win::wpe::enabled() && crate::win::wpe::proxies()
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	{
		false
	}
}

/// Whether this host's web views forward trackpad pinches to web pages
/// ([`WebViewLook::pinch_to_page`]).
///
/// Only macOS WPE WebKit pages translate trackpad pinches to page-level
/// Ctrl+wheel input; system `WKWebView` and other platforms keep host page
/// zoom.
#[cfg_attr(
	not(target_os = "macos"),
	expect(
		clippy::missing_const_for_fn,
		reason = "macOS checks whether WPE is enabled at run time"
	)
)]
pub fn webview_pinch_to_page() -> bool {
	#[cfg(target_os = "macos")]
	{
		crate::mac::wpe::enabled()
	}
	#[cfg(not(target_os = "macos"))]
	{
		false
	}
}

/// What a web view's page needs of the engine that draws it
/// ([`Host::create_webview`](crate::Host::create_webview)).
///
/// Windows honors it: a page that plays video or audio gets `WebView2` where
/// it is installed, unless the installed WPE WebKit build plays media too
/// (it lists `media` among its features). The other hosts' engines serve
/// every page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebNeeds {
	/// Only what any page needs.
	#[default]
	Basic,
	/// Video and audio playback (a media file's player).
	Media,
}

/// A history or loading command for a web view
/// ([`Host::webview_go`](crate::Host::webview_go)).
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

/// What a web view reported ([`Event::WebView`](crate::Event::WebView)).
#[derive(Clone, Debug, PartialEq)]
pub enum WebViewEvent {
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
	/// lets the page open its popups
	/// ([`Host::set_webview_popups`](crate::Host::set_webview_popups)).
	NewWindow(String),
	/// The page asked for a security key or passkey (WebAuthn) and the
	/// engine refused it: on macOS `WebKit` serves them only to apps holding
	/// Apple's browser public-key-credential entitlement.
	SecurityKey,
	/// The page tried to play audio or video the engine cannot load here
	/// (WebKitGTK on Linux, whose pages sit in an offscreen window, where
	/// WebKit never starts media): what the user can do about it.
	MediaBlocked(String),
	/// The page's icon (its favicon): the address of the `<link rel=icon>`
	/// it names (an SVG first, else the size nearest 32 px above it), else
	/// its origin's `/favicon.ico`. Reported as each document starts showing
	/// and again when its icons change; macOS ([`ICON_SCRIPT`]) and Windows
	/// (`WebView2`'s favicon) report it, other hosts never do.
	Icon(String),
	/// The page scrolled (the user or the page itself): `y` is the main
	/// frame's vertical scroll offset in CSS px (its document's, or the
	/// tall element it scrolls in), `down` whether it moved toward the
	/// page's end. Reported at most once a frame while it moves, on macOS
	/// and Windows (a script of the app's in the page), iOS (the scroll
	/// view's `contentOffset`, in points) and the web (same-origin frames
	/// alone); not on Linux.
	Scrolled {
		/// The vertical scroll offset, CSS px from the top.
		y:    f64,
		/// It moved down (toward the page's end) rather than up.
		down: bool,
	},
	/// The page's first frame after a main-frame commit is on screen in the
	/// native view: once per committed navigation. Hosts that cannot tell
	/// never report it.
	Painted,
	/// The still [`Host::webview_snapshot`](crate::Host::webview_snapshot)
	/// asked for.
	Snapshot(WebViewSnapshot),
	/// A requested still could not be produced. The page itself did not
	/// fail: a caller waiting to draw a preview can use its fallback now.
	SnapshotFailed,
	/// A new frame of a page that shows in the app's own scene
	/// ([`Host::webview_in_scene`](crate::Host::webview_in_scene)): the app
	/// draws it where the page's element shows; the page shows nowhere
	/// else.
	Frame(WebFrame),
	/// The answer to [`Host::webview_call`](crate::Host::webview_call)
	/// `call`.
	#[cfg(feature = "webview-drive")]
	Answer {
		/// The caller's id for the call.
		call:   u64,
		/// What it answered, or why it failed.
		result: Result<WebAnswer, String>,
	},
	/// What a driven page reported on its own ([`WebPageEvent`]).
	#[cfg(feature = "webview-drive")]
	Page(WebPageEvent),
	/// The page asked for its context menu (a right-click, the Menu key),
	/// for the app to show: a page whose engine shows none, Linux's engines
	/// and ABKit's on macOS and Windows (`WKWebView` and `WebView2` show
	/// their own). Its rows act on the page through
	/// [`Host::webview_edit`](crate::Host::webview_edit),
	/// [`Host::webview_go`](crate::Host::webview_go) and the clipboard.
	ContextMenu(WebContextMenu),
}

/// What is under the pointer where a page asked for its context menu
/// ([`WebViewEvent::ContextMenu`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WebContextMenu {
	/// Where it opens, in view points: the pointer, or the page's middle
	/// when the pointer is elsewhere (the Menu key).
	pub at:        crate::Vec2,
	/// The address of the link there.
	pub link:      Option<String>,
	/// The address of the image there.
	pub image:     Option<String>,
	/// It is an editable field.
	pub editable:  bool,
	/// It is selected content.
	pub selection: bool,
	/// History can go back.
	pub back:      bool,
	/// History can go forward.
	pub forward:   bool,
}

/// Where a page's Web Inspector is when it does not open in a window of its
/// own ([`Host::inspect_webview`](crate::Host::inspect_webview)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebInspector {
	/// A web page at this address, for the app to show (WPE WebKit's
	/// inspector server).
	Page(String),
	/// Nowhere in the app: for the user, where to inspect the page instead
	/// (Safari on a Mac, the browser's developer tools) or why it cannot be.
	Unavailable(String),
}

/// A frame of a page its engine drew offscreen
/// ([`WebViewEvent::Frame`]), on the main thread. Cloning shares it: the
/// first [`take`](Self::take) has its pixels. `Send`, as every
/// [`Event`](crate::Event) is: hosts queue events from other threads.
#[derive(Clone)]
pub struct WebFrame(std::sync::Arc<parking_lot::Mutex<Option<WebPixels>>>);

impl WebFrame {
	/// A frame of `pixels`.
	pub fn new(pixels: WebPixels) -> Self {
		Self(std::sync::Arc::new(parking_lot::Mutex::new(Some(pixels))))
	}

	/// Its pixels, the first time.
	pub fn take(&self) -> Option<WebPixels> {
		self.0.lock().take()
	}
}

impl PartialEq for WebFrame {
	fn eq(&self, other: &Self) -> bool {
		std::sync::Arc::ptr_eq(&self.0, &other.0)
	}
}

impl std::fmt::Debug for WebFrame {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("WebFrame")
	}
}

/// A sub-rectangle inside a page frame, in device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebRect {
	/// Left edge in device pixels.
	pub x:      u32,
	/// Top edge in device pixels.
	pub y:      u32,
	/// Width in device pixels.
	pub width:  u32,
	/// Height in device pixels.
	pub height: u32,
}

/// Dirty-region updates into a page frame's existing texture
/// ([`WebPixels::Patch`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPatch {
	/// Full frame width in device pixels.
	pub width:   u32,
	/// Full frame height in device pixels.
	pub height:  u32,
	/// Changed sub-rectangles paired with tightly packed premultiplied RGBA8
	/// rows.
	pub regions: Vec<(WebRect, Vec<u8>)>,
}

/// A page frame's pixels ([`WebFrame`]).
pub enum WebPixels {
	/// Retire the frame without replacing it: its presentation is ending.
	#[cfg(target_os = "macos")]
	Clear,
	/// Pixels copied out of the engine's memory.
	Still(WebViewSnapshot),
	/// Partial dirty-region updates into the current frame texture of
	/// `width × height` device pixels.
	Patch(WebPatch),
	/// The engine's GPU buffer: a 32-bit premultiplied BGRA `IOSurface`, top
	/// row first, which the engine draws into again only once `release`
	/// handed it back (macOS).
	#[cfg(target_os = "macos")]
	Surface {
		/// The buffer.
		surface: objc2_core_foundation::CFRetained<objc2_io_surface::IOSurfaceRef>,
		/// Hands it back: drop it once nothing reads the buffer any more
		/// (the GPU work drawing it completed).
		release: WebRelease,
	},
}

#[cfg(target_os = "macos")]
#[expect(
	clippy::non_send_fields_in_send_ty,
	reason = "the IOSurface field is safe to send, as the SAFETY comment explains"
)]
// SAFETY: only `Surface` holds a non-`Send` field, its `IOSurfaceRef`. An
// IOSurface may be read and released on any thread (CF retain counts are
// atomic, and IOSurface guards its buffer itself); `release` is `Send`.
unsafe impl Send for WebPixels {}

/// Hands a page frame's GPU buffer back to its engine as it drops
/// ([`WebPixels::Surface`]): on whichever thread drops it, once.
pub struct WebRelease(Option<Box<dyn FnOnce() + Send>>);

impl WebRelease {
	/// A release that runs `release`.
	pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
		Self(Some(Box::new(release)))
	}
}

impl Drop for WebRelease {
	fn drop(&mut self) {
		if let Some(release) = self.0.take() {
			release();
		}
	}
}

/// A still of a web view's page, in device pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct WebViewSnapshot {
	/// Width in device pixels.
	pub width:  u32,
	/// Height in device pixels.
	pub height: u32,
	/// Tightly packed rows, top to bottom: sRGB RGBA with premultiplied
	/// alpha.
	pub rgba:   Vec<u8>,
}

impl std::fmt::Debug for WebViewSnapshot {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "WebViewSnapshot({}x{})", self.width, self.height)
	}
}

/// How a web view shows over the app's surface, mirroring the CSS of the
/// element it fills
/// ([`Host::place_webview`](crate::Host::place_webview)). Rectangles are
/// in view points, like the view's own.
#[derive(Clone, Debug, PartialEq)]
pub struct WebViewLook {
	/// Corner radii in CSS order (top-left, top-right, bottom-right,
	/// bottom-left), in the page's own box, before `transform` and `zoom`.
	pub radius:        stencil_math::DCorners,
	/// The page's own box (CSS px): its layout viewport under `transform`
	/// or a `zoom` other than 1, taken as is (never derived from the
	/// rectangle, whose division by `zoom` misses a whole px by a float
	/// ulp and reflows the page).
	pub size:          crate::Size,
	/// Column-major 4×4 matrix mapping the page's box (`(0, 0)` to `size`)
	/// onto the view's points (CSS `matrix3d` order) when that is more than
	/// a translation (scaled, rotated, tilted in perspective); the rectangle
	/// the app gives is its bounding box there. `None`: it fills that
	/// rectangle as is. Hosts that cannot transform a web view report so
	/// ([`Host::webview_transforms`](crate::Host::webview_transforms)).
	pub transform:     Option<stencil_math::DMat4>,
	/// The uniform scale (1: none) when it has no `transform`: the page
	/// lays out at `size` and draws `zoom` times as large in the rectangle
	/// the app gives (a scaled-down page keeps its layout, text sizes
	/// included, and stays interactive).
	pub zoom:          f64,
	/// Texels per page-box pixel on the compositor's raster grid. A window
	/// hosting a standalone inspector instead uses its own backing scale.
	pub density:       Option<f64>,
	/// A running animation or transition on the page's element or one of
	/// its ancestors moves or scales it: while `true`, a look that changes
	/// only the device scale keeps the page's current layout scale, so a
	/// motion that scales the page re-lays it out once, at its end
	/// ([`Web::relayout`](crate::webengine::Web::relayout)).
	pub moving:        bool,
	/// The page zoom (1: none), as a browser's ⌘+ zooms: the page lays out
	/// at `size` over it, its text and images that many times larger
	/// (reflowed), then shows at `zoom` or through `transform`.
	pub page_zoom:     f64,
	/// The part of the view's rectangle that shows (the ancestors'
	/// overflow clip); `None`: all of it.
	pub clip:          Option<Rect>,
	/// Opacity, `0..=1`.
	pub alpha:         f64,
	/// A page kept live out of sight for automation; macOS and Linux mute it.
	pub offstage:      bool,
	/// The page takes clicks and pointer moves; else they reach the app's
	/// view under it.
	pub interactive:   bool,
	/// The page takes the wheel (even when not `interactive`).
	pub wheel:         bool,
	/// The page shows its scrollbars; hosts that can hide them do so
	/// without changing its layout (the scrollbar gutter stays).
	pub scrollbars:    bool,
	/// The page is isolated from the app: the web platform sandboxes its
	/// frame (`allow-scripts` only, so an opaque origin) and sends no
	/// referrer; native hosts ignore it.
	pub isolated:      bool,
	/// A plain Escape pressed while the page has the keyboard is the app's
	/// first: it gets the key press as any other, and the page only when the
	/// app leaves it, so the app can take the keyboard back from a page with
	/// it. macOS, Linux and Windows honor it. Their pages otherwise get
	/// plain keys before the app, but for `WebView2`'s, which hands the app
	/// every key that types nothing first: such a page gives it only its
	/// chords, its function keys and this Escape, and keeps its arrows,
	/// Delete, Home and End. The web's frames keep their keys.
	pub escapes:       bool,
	/// Trackpad pinches over the page go to the web page itself, as synthetic
	/// Ctrl+wheel, rather than bubbling up to the host view. Only macOS WPE
	/// WebKit pages honor it ([`webview_pinch_to_page`]).
	pub pinch_to_page: bool,
	/// Areas the view does not cover: what the app draws above it there
	/// shows through.
	pub holes:         Vec<WebViewHole>,
}

impl Default for WebViewLook {
	/// A plain rectangle: square corners, unclipped, opaque, taking input.
	fn default() -> Self {
		Self {
			radius:        stencil_math::DCorners::ZERO,
			size:          crate::Size::default(),
			transform:     None,
			zoom:          1.0,
			density:       None,
			moving:        false,
			page_zoom:     1.0,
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
		}
	}
}

/// The message handler the macOS [`SCROLL_SCRIPT`] posts to, in the app's
/// script world ([`SCRIPT_WORLD`]), out of the page's reach; on Windows,
/// the key of the message it posts (`{"stencilScroll": y}`).
#[cfg(any(target_os = "macos", windows))]
pub const SCROLL_HANDLER: &str = "stencilScroll";

/// A scroll watcher run at the start of the main frame's documents: after
/// `$setup` (which defines `post(y)` or returns), posts the page's vertical
/// scroll offset (CSS px) as it changes, at most once a frame. A page
/// scrolling in a tall element of its own (half the window or more) rather
/// than its document reports that element's offset.
#[cfg(any(target_os = "macos", windows))]
macro_rules! scroll_script {
	($setup:literal) => {
		concat!(
			"(() => {",
			$setup,
			r"
let y = 0, sent = 0, queued = false;
addEventListener('scroll', (e) => {
	const t = e.target;
	const root = t === document || t === document.documentElement || t === document.body;
	if (!root && !(t instanceof Element && t.clientHeight * 2 >= innerHeight)) return;
	y = root ? scrollY : t.scrollTop;
	if (queued) return;
	queued = true;
	requestAnimationFrame(() => {
		queued = false;
		if (Math.abs(y - sent) < 1) return;
		sent = y;
		try { post(y); } catch (_) {}
	});
}, { capture: true, passive: true });
})();"
		)
	};
}

/// The message handler the macOS [`ICON_SCRIPT`] posts to, in the app's
/// script world, out of the page's reach.
#[cfg(target_os = "macos")]
pub const ICON_HANDLER: &str = "stencilIcon";

/// The icon watcher the macOS views run in the app's script world, in the
/// main frame: once the document is parsed, and again as its head changes,
/// posts the page's icon address ([`WebViewEvent::Icon`]) to the
/// [`ICON_HANDLER`] message handler when it differs from the last.
///
/// Of the `<link rel=icon>` (`shortcut icon`, `apple-touch-icon` last) with
/// an `http(s):` or `data:` address, an SVG wins, then the smallest size of
/// 32 px or more, then the largest under it; a page naming none has its
/// origin's `/favicon.ico`, as browsers assume.
#[cfg(target_os = "macos")]
pub const ICON_SCRIPT: &str = r"(() => {
const handlers = globalThis.webkit && webkit.messageHandlers;
const handler = handlers && handlers.stencilIcon;
if (!handler) return;
let sent = null;
const pick = () => {
	let best = '', score = -Infinity;
	for (const link of document.querySelectorAll('link[rel][href]')) {
		const rel = ' ' + link.rel.toLowerCase() + ' ';
		const touch = rel.includes(' apple-touch-icon');
		if (!rel.includes(' icon ') && !touch) continue;
		const href = link.href;
		if (!/^(https?|data):/i.test(href)) continue;
		let s;
		if ((link.type || '').toLowerCase().includes('svg') || /\.svg([?#]|$)/i.test(href)) {
			s = 1000;
		} else {
			const sizes = (link.getAttribute('sizes') || '').split(/\s+/)
				.map((v) => parseInt(v, 10)).filter((n) => n > 0);
			const size = sizes.length ? Math.max(...sizes) : touch ? 180 : 32;
			s = size >= 32 ? 500 - size : size;
		}
		if (touch) s -= 600;
		if (s > score) { score = s; best = href; }
	}
	if (!best && /^https?:$/.test(location.protocol)) best = location.origin + '/favicon.ico';
	return best;
};
const post = () => {
	const icon = pick();
	if (icon === sent) return;
	sent = icon;
	try { handler.postMessage(icon); } catch (_) {}
};
const watch = () => {
	post();
	if (document.head) {
		new MutationObserver(post).observe(document.head, {
			childList: true, subtree: true, attributes: true, attributeFilter: ['href', 'rel', 'sizes', 'type'],
		});
	}
};
if (document.readyState === 'loading') addEventListener('DOMContentLoaded', watch, { once: true });
else watch();
})();";

/// The scroll watcher (`scroll_script!`) the macOS views run in the app's
/// script world: it posts to the [`SCROLL_HANDLER`] message handler.
#[cfg(target_os = "macos")]
pub const SCROLL_SCRIPT: &str = scroll_script!(
	r"
const handlers = globalThis.webkit && webkit.messageHandlers;
const handler = handlers && handlers.stencilScroll;
if (!handler) return;
const post = (y) => handler.postMessage(y);"
);

/// The scroll watcher (`scroll_script!`) the Windows views run in the
/// page's world (`WebView2` has no isolated ones), in the top frame alone:
/// it posts `{"stencilScroll": y}` through `chrome.webview` (the host's
/// `WebMessageReceived`).
#[cfg(windows)]
pub const SCROLL_SCRIPT: &str = scroll_script!(
	r"
if (window !== window.top) return;
const view = globalThis.chrome && chrome.webview;
if (!view || typeof view.postMessage !== 'function') return;
const post = (y) => view.postMessage({ stencilScroll: y });"
);

/// The [`WebViewEvent::Scrolled`] of a page now at offset `y` that was at
/// `last` (which takes `y`); `None` while it has not moved a whole px.
#[cfg(any(target_os = "macos", target_os = "ios", windows, wasm))]
pub fn scrolled(last: &std::cell::Cell<f64>, y: f64) -> Option<WebViewEvent> {
	let was = last.get();
	if !y.is_finite() || (y - was).abs() < 1.0 {
		return None;
	}
	last.set(y);
	Some(WebViewEvent::Scrolled { y, down: y > was })
}

/// The script (run in an isolated content world) showing (`shown`) or
/// hiding a page's root scrollbars without changing its layout: hidden,
/// they keep their gutter but draw transparent (`scrollbar-color`); shown,
/// the page's own colors are back.
///
/// The rule sits in a constructed sheet, which content security policies
/// allow, and never in the page's markup: React compares the attributes of
/// `<html>` with its own as it hydrates. Its layer puts it above the page's
/// unlayered `!important` rules. The document keeps the sheet in a property
/// only the script's world sees.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub const fn scrollbars_script(shown: bool) -> &'static str {
	if shown {
		r"(() => {
const sheet = document.stencilScrollbars;
if (sheet) document.adoptedStyleSheets = [...document.adoptedStyleSheets].filter((s) => s !== sheet);
})()"
	} else {
		r"(() => {
let sheet = document.stencilScrollbars;
if (!sheet) {
	sheet = document.stencilScrollbars = new CSSStyleSheet();
	sheet.replaceSync('@layer{:root{scrollbar-color:transparent transparent!important}}');
}
const sheets = [...document.adoptedStyleSheets];
if (!sheets.includes(sheet)) document.adoptedStyleSheets = [...sheets, sheet];
})()"
	}
}

/// The page playing the video or audio file at `file` (its URL), or `None`
/// when it names another kind of file. `WebKit` shows a media file loaded
/// directly through a player sized once, at the view's first layout; this
/// page's player fits the view as it resizes, centered, never cropped. The
/// Apple hosts load it with the `file:` URL as its base URL, which scopes
/// read access to that one file; `WebView2` serves it from the file's
/// private origin, beside the file alone.
#[cfg(any(target_os = "macos", target_os = "ios", windows))]
pub fn media_page(file: &str) -> Option<String> {
	let path = file.split(['?', '#']).next().unwrap_or(file);
	let kind = stencil_filetype::FileType::from_name(path.rsplit('/').next()?.as_bytes())?;
	let tag = media_tag(kind)?;
	let src = file.replace('&', "&amp;").replace('"', "&quot;");
	Some(format!(
		"<!doctype html><meta charset=utf-8><style>html{{color-scheme:light \
		 dark;height:100%;background:{bg}}}body{{margin:0;height:100%;overflow:hidden}}video,\
		 audio{{position:fixed;inset:0;margin:auto;max-width:100%;max-height:100%}}audio{{width:\
		 min(560px,calc(100% - 48px))}}</style><{tag} src=\"{src}\" controls playsinline \
		 preload=auto></{tag}>",
		bg = if tag == "video" { "#000" } else { "Canvas" },
	))
}

/// Which media element the native web hosts use. A known format need not have
/// browser playback.
#[cfg(any(target_os = "macos", target_os = "ios", windows))]
pub(crate) const fn media_tag(kind: stencil_filetype::FileType) -> Option<&'static str> {
	use stencil_filetype::FileType as F;
	match kind {
		F::Mp4 | F::Mov | F::Webm => Some("video"),
		F::Mp3 | F::M4a | F::Aac | F::Wav | F::Aiff | F::Flac | F::Ogg | F::Opus | F::Caf => {
			Some("audio")
		},
		_ => None,
	}
}

/// The isolated script world the `WebKit` hosts (Apple's, Linux's) and the
/// `WebView2` host run their page scripts in.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux", windows))]
pub const SCRIPT_WORLD: &str = "stencil";

/// An area a web view does not cover ([`WebViewLook::holes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WebViewHole {
	/// The area, in view points.
	pub rect:   Rect,
	/// Its corner radii in CSS order (top-left, top-right, bottom-right,
	/// bottom-left).
	pub radius: stencil_math::DCorners,
}

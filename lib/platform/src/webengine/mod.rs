//! Web engines speaking WebKit's GLib API, loaded at run time and drawn
//! offscreen: WPE WebKit ([`wpe`]: the one installed for the user,
//! `~/.o2/lib/abkit`, else on Linux the system's) and, on Linux, WebKitGTK 4.1
//! (`crate::linux::web::gtk`). One [`engine::Engine`] per process makes
//! [`engine::Page`]s; a page hands its frames to its host's presenter and
//! takes input the host routes to it.
//!
//! What every host shares lives here: loading ([`engine`]), GLib and its
//! main context ([`glib`]), the `WebKitWebView` API both engines export
//! ([`webkit`]), WPE Platform's display and views ([`wpe_platform`]), key
//! strokes ([`keys`]) and page driving ([`drive`], with [`capture`] and
//! [`play`]). A host adds what is its own: where frames show (its
//! [`Presenter`]), how GLib's main context runs inside its loop, and input.
//! Linux's is `crate::linux::web` (Wayland subsurfaces, X11 child windows);
//! macOS's is `crate::mac::wpe` (a layer-backed view) and Windows' is
//! `crate::win::wpe` (a child window). There WPE WebKit draws an app's pages
//! when it is installed; `STENCIL_WEBKIT` overrides that either way (`wpe`,
//! on macOS and Windows also `agent`; any other value keeps the system's web
//! view).
//!
//! On macOS and Windows the engine runs outside the app unless
//! `STENCIL_WEBKIT=wpe` loads it into it: the app's pages are blocks of an
//! `ABHost` child process ([`agent`]), shown by the same hosts
//! (`crate::mac::wpe`, `crate::win::wpe`) from the buffers the host's web
//! processes draw into (macOS) or drawn by them into the page windows
//! (Windows).
//!
//! [`Web`] is one web view's state as both sides see it: the host places
//! and feeds it, the driver reads its layout and grabs its frames.

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
pub mod agent;
#[cfg(feature = "webview-drive")]
pub mod capture;
#[cfg(feature = "webview-drive")]
pub mod drive;
#[cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "the engines' page-driving calls serve only `drive`")
)]
#[cfg_attr(
	not(target_os = "linux"),
	allow(dead_code, reason = "touch and GPU buffers reach pages on Linux alone")
)]
pub mod engine;
#[cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "the engines' page-driving calls serve only `drive`")
)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "WebKitGTK uses more of GLib"))]
pub mod glib;
#[cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "DOM key strokes serve only `play`")
)]
#[cfg_attr(
	not(target_os = "linux"),
	allow(dead_code, reason = "clipboard chords are keys on Linux alone (menu actions on macOS)")
)]
pub mod keys;
#[cfg(feature = "webview-drive")]
pub mod play;
#[cfg(not(target_os = "linux"))]
pub mod pump;
#[cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "the engines' page-driving calls serve only `drive`")
)]
#[cfg_attr(
	not(target_os = "linux"),
	allow(dead_code, reason = "WebKitGTK's pages need more of the shared view")
)]
pub mod webkit;
#[cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "the engines' page-driving calls serve only `drive`")
)]
pub mod wpe;
#[cfg_attr(
	not(target_os = "linux"),
	allow(dead_code, reason = "GPU buffers (and their device) are Linux's")
)]
pub mod wpe_platform;

use std::{
	cell::{Cell, RefCell},
	collections::HashMap,
};

use engine::Page;

#[cfg(any(target_os = "macos", windows))]
use crate::WebStore;
#[cfg(target_os = "linux")]
pub use crate::linux::web::present::Presenter;
#[cfg(target_os = "macos")]
pub use crate::mac::wpe::Presenter;
#[cfg(windows)]
pub use crate::win::wpe::Presenter;
use crate::{
	ClipboardData, DSize, DVec2, WebProxy, WebProxyProtocol, WebViewId, WebViewLook, WebViewSnapshot,
};

/// What erases a store's website data ([`Eraser::running`]): the engine
/// loaded into this process, or the app's running `ABHost`.
#[cfg(any(target_os = "macos", windows))]
pub enum Eraser {
	/// WPE WebKit in this process.
	Engine(&'static engine::Engine),
	/// The app's `ABHost`.
	Host(std::rc::Rc<agent::Host>),
}

#[cfg(any(target_os = "macos", windows))]
impl Eraser {
	/// What serves this process's pages now: the running host (`hosted`:
	/// they are an `ABHost`'s) or the loaded engine. `None` while neither
	/// runs ([`remove`](Self::remove) then).
	pub fn running(hosted: bool) -> Option<Self> {
		if hosted {
			agent::Host::running().map(Self::Host)
		} else {
			engine::Engine::loaded().map(Self::Engine)
		}
	}

	/// Erases every cookie, storage and cache entry of the store kept in
	/// `dir`, then runs `then` (also when it failed, which is logged).
	pub fn clear(&self, dir: &str, then: impl FnOnce() + 'static) {
		match self {
			Self::Engine(engine) => engine.clear(dir, then),
			Self::Host(host) => host.clear(dir, then),
		}
	}

	/// Removes the store kept in `dir` while nothing runs to hold it: the
	/// host's profile (`hosted`) or the engine's directories, on a
	/// background thread.
	pub fn remove(hosted: bool, dir: &str) {
		if hosted {
			agent::remove_profile(dir);
		} else {
			engine::remove_store(dir);
		}
	}
}

/// A [`WebStore`] a web view keeps, to make its page
/// again elsewhere.
#[cfg(any(target_os = "macos", windows))]
pub enum KeptStore {
	/// [`WebStore::Default`].
	Default,
	/// [`WebStore::Named`].
	Named(String),
	/// [`WebStore::Private`].
	Private,
}

#[cfg(any(target_os = "macos", windows))]
impl KeptStore {
	/// Keeps `store`.
	pub fn of(store: WebStore<'_>) -> Self {
		match store {
			WebStore::Default => Self::Default,
			WebStore::Named(name) => Self::Named(name.to_owned()),
			WebStore::Private => Self::Private,
		}
	}

	/// The store kept.
	pub fn get(&self) -> WebStore<'_> {
		match self {
			Self::Default => WebStore::Default,
			Self::Named(name) => WebStore::Named(name),
			Self::Private => WebStore::Private,
		}
	}
}

/// The origin of web address `url` as an address of its own
/// (`scheme://host[:port]/`, scheme and host lowercase, without user
/// information), what warming a server for it connects to; `None` for an
/// address that is not `http` or `https`, or has no host.
pub fn origin(url: &str) -> Option<String> {
	let (scheme, rest) = url.trim().split_once("://")?;
	let scheme = scheme.to_ascii_lowercase();
	if scheme != "http" && scheme != "https" {
		return None;
	}
	let authority = rest.split(['/', '?', '#']).next()?;
	let host_port = authority
		.rsplit_once('@')
		.map_or(authority, |(_, after)| after);
	if host_port.is_empty() || host_port.starts_with(':') {
		return None;
	}
	Some(format!("{scheme}://{}/", host_port.to_ascii_lowercase()))
}

/// How long after warming an origin for a store ([`warm_due`]) it is not
/// warmed again: engines keep an idle connection longer than this.
const WARM_AGAIN: std::time::Duration = std::time::Duration::from_secs(10);

thread_local! {
	/// When each store and origin (`store\norigin`) was last warmed, on the
	/// main thread.
	static WARMED: RefCell<std::collections::HashMap<String, std::time::Instant>> =
		RefCell::default();
}

/// Whether `origin` ([`origin`]) is due to be warmed for the store kept in
/// `store` (its directory, or `ABHost` profile): not within [`WARM_AGAIN`].
/// Returns true at most once per store and origin in that time (main
/// thread).
pub fn warm_due(store: &str, origin: &str) -> bool {
	let now = std::time::Instant::now();
	WARMED.with_borrow_mut(|warmed| {
		warmed.retain(|_, at| now.duration_since(*at) < WARM_AGAIN);
		let key = format!("{store}\n{origin}");
		if warmed.contains_key(&key) {
			return false;
		}
		warmed.insert(key, now);
		true
	})
}

/// The host name of web address `url` ([`origin`]), what a name lookup
/// ahead of a page resolves; `None` for an address [`origin`] refuses and
/// for an IP address, which needs none.
pub fn origin_host(url: &str) -> Option<String> {
	let origin = origin(url)?;
	let authority = origin.split_once("://")?.1.trim_end_matches('/');
	if authority.starts_with('[') {
		return None;
	}
	let host = authority
		.rsplit_once(':')
		.map_or(authority, |(host, _)| host);
	(host.parse::<std::net::Ipv4Addr>().is_err() && !host.is_empty()).then(|| host.to_owned())
}

/// A [`WebProxy`] kept: by a web view, to make its page again elsewhere, and
/// by an engine, for each store it sent through one ([`Routes`]).
#[derive(PartialEq, Eq)]
pub struct KeptProxy {
	/// [`WebProxy::realm`].
	realm:    Option<String>,
	/// [`WebProxy::protocol`].
	protocol: WebProxyProtocol,
	/// [`WebProxy::host`].
	host:     String,
	/// [`WebProxy::port`].
	port:     u16,
	/// [`WebProxy::user`].
	user:     String,
	/// [`WebProxy::password`].
	password: String,
}

impl KeptProxy {
	/// Keeps `proxy`.
	pub fn of(proxy: WebProxy<'_>) -> Self {
		Self {
			realm:    proxy.realm.map(str::to_owned),
			protocol: proxy.protocol,
			host:     proxy.host.to_owned(),
			port:     proxy.port,
			user:     proxy.user.to_owned(),
			password: proxy.password.to_owned(),
		}
	}

	/// The proxy kept.
	pub fn get(&self) -> WebProxy<'_> {
		WebProxy {
			realm:    self.realm.as_deref(),
			protocol: self.protocol,
			host:     &self.host,
			port:     self.port,
			user:     &self.user,
			password: &self.password,
		}
	}
}

/// The proxies an engine's persistent stores load through, by directory: an
/// engine sets a proxy on a whole store, which keeps it until told
/// otherwise.
#[derive(Default)]
pub struct Routes(RefCell<HashMap<String, KeptProxy>>);

impl Routes {
	/// The store kept in `dir` loads through `proxy` from now on (`None`: as
	/// the system does). Whether it did not already: the engine is to be told
	/// then, and only then, since telling it may drop the connections of the
	/// store's other pages.
	pub fn change(&self, dir: &str, proxy: Option<WebProxy<'_>>) -> bool {
		let mut routes = self.0.borrow_mut();
		if routes.get(dir).map(KeptProxy::get) == proxy {
			return false;
		}
		match proxy {
			Some(proxy) => {
				routes.insert(dir.to_owned(), KeptProxy::of(proxy));
			},
			None => {
				routes.remove(dir);
			},
		}
		true
	}
}

/// The scales a page draws at (device px per CSS px): what `ABHost` takes
/// for a block, and what a WPE capture renders its frame at (`capture`).
#[cfg(any(target_os = "macos", windows, target_os = "linux", feature = "webview-drive"))]
pub const SCALES: (f64, f64) = (0.25, 8.0);

/// What a frame the presenter grabbed goes to.
pub type Grabbed = Box<dyn FnOnce(WebViewSnapshot)>;

/// What a presenter asks of the page after a call.
#[derive(Debug, Default)]
pub struct Effects {
	/// GPU buffers to hand back to the engine.
	pub release:    Vec<usize>,
	/// The page may draw its next frame.
	pub frame_done: bool,
	/// The frame [`Presenter::grab`] waited for.
	pub grabbed:    Option<WebViewSnapshot>,
}

/// The system clipboard as a driven page's Edit commands reach it
/// ([`WebEdit`](crate::WebEdit)): the engines' own clipboards are not the
/// system's.
pub trait Clipboard {
	/// What the system clipboard holds.
	fn read(&self) -> ClipboardData;
	/// Puts `data` on the system clipboard.
	fn write(&self, data: &ClipboardData);
}

/// Seconds on the host's monotonic clock: the time of the input events
/// pages get.
pub fn now() -> f64 {
	#[cfg(target_os = "linux")]
	{
		crate::linux::now()
	}
	#[cfg(target_os = "macos")]
	{
		crate::mac::wpe::now()
	}
	#[cfg(windows)]
	{
		crate::win::wpe::now()
	}
}

/// One web view: its page (none when no engine loads) and where it shows.
pub struct Web {
	/// The id the app knows it by.
	pub id:       WebViewId,
	/// The directory of the persistent store its page keeps its data in
	/// ([`engine::store_dir`]); `None`: a private one of its own.
	pub store:    Option<String>,
	/// The directory of the store its page's proxied one sits beside
	/// ([`engine::proxied_name`]), erased with it; `None` for a page
	/// loading directly.
	pub family:   Option<String>,
	/// The page.
	pub page:     RefCell<Option<Page>>,
	/// Where it shows.
	pub present:  RefCell<Presenter>,
	/// Shown by the app.
	pub visible:  Cell<bool>,
	/// What the page was last laid out at: CSS px and device scale.
	pub layout:   Cell<(u32, u32, f64)>,
	/// The page has keyboard focus.
	pub focused:  Cell<bool>,
	/// The host's Wayland input method, installed before the first load.
	#[cfg(target_os = "linux")]
	pub ime:      std::cell::OnceCell<crate::linux::web::ime::Context>,
	/// Its driver, from the first call on.
	#[cfg(feature = "webview-drive")]
	pub driver:   RefCell<Option<drive::Driver>>,
	/// What the frame the presenter grabs goes to.
	pub grabbing: RefCell<Option<Grabbed>>,
}

impl Web {
	/// Gives the page keyboard focus or takes it away.
	pub fn set_focused(&self, focused: bool) {
		self.focused.set(focused);
		self.with_page(|page| page.set_focused(focused));
	}

	/// Runs `f` with the page, if it has one.
	pub fn with_page(&self, f: impl FnOnce(&Page)) {
		if let Ok(page) = self.page.try_borrow()
			&& let Some(page) = page.as_ref()
		{
			f(page);
		}
	}

	/// Carries out what the presenter asked of the page, and hands a grabbed
	/// frame on.
	pub fn apply(&self, effects: Effects) {
		self.with_page(|page| {
			for key in effects.release {
				page.release(key);
			}
			if effects.frame_done {
				page.frame_done();
			}
		});
		if let Some(still) = effects.grabbed {
			let then = self.grabbing.take();
			if let Some(then) = then {
				then(still);
			}
		}
	}

	/// Lays the page out for where it shows with `look`, in a window drawn
	/// at `scale` device px per point: at the look's page box (else its
	/// rectangle over its zoom) over its page zoom, drawn at the window's
	/// compositor density times its page zoom. Standalone host placements
	/// without a compositor density hold the page's scale during motion.
	pub fn relayout(&self, look: &WebViewLook, scale: f64) {
		let rect = self.present.borrow().page();
		let zoom = if look.zoom > 0.0 { look.zoom } else { 1.0 };
		let page_zoom = if look.page_zoom > 0.0 {
			look.page_zoom
		} else {
			1.0
		};
		let css = if look.size.w > 0.0 && look.size.h > 0.0 {
			DSize::new(f64::from(look.size.w), f64::from(look.size.h))
		} else {
			rect.size() / zoom
		} / page_zoom;
		let density = look.density.unwrap_or(scale * zoom);
		// Ordered paint items already hold and settle their chosen density.
		// Only standalone host placements need the legacy scale-only hold.
		let hold = look.density.is_none() && look.moving;
		let layout = page_layout(hold, self.layout.get(), css, density * page_zoom);
		if self.layout.replace(layout) != layout {
			self.with_page(|page| page.resize(layout.0, layout.1, layout.2));
		}
	}

	/// Device px of the page's frames per window point.
	pub fn density(&self) -> DVec2 {
		let page = self.present.borrow().page();
		let (width, height, scale) = self.layout.get();
		DVec2::new(
			f64::from(width) * scale / page.w.max(1.0),
			f64::from(height) * scale / page.h.max(1.0),
		)
	}

	/// `pos` (window points) in device px of the page's frames. (The
	/// Windows host maps its page windows' own pixels instead.)
	#[cfg(not(windows))]
	pub fn to_page(&self, pos: DVec2) -> DVec2 {
		let page = self.present.borrow().page();
		let d = self.density();
		(pos - page.origin()) * d
	}

	/// Stops driving the page, then destroys it, handing back the GPU
	/// buffers in `release` (the ones its presenter still held) first.
	pub fn close(&self, release: Vec<usize>) {
		#[cfg(feature = "webview-drive")]
		if let Some(driver) = self.driver.take() {
			driver.close();
		}
		self.grabbing.take();
		self.with_page(|page| {
			for key in release {
				page.release(key);
			}
		});
		drop(self.page.take());
	}
}

/// The layout [`Web::relayout`] settles the page on: `(CSS width, CSS
/// height, device px per CSS px)`. While `moving`, a look whose page box
/// (`css`) is unchanged from `current` keeps `current`'s device scale, so a
/// motion that scales the page re-lays it out once, at its end; a page box
/// change, a resting look, and a page not laid out yet (`(0, 0, 0.0)`) take
/// all three.
fn page_layout(moving: bool, current: (u32, u32, f64), css: DSize, scale: f64) -> (u32, u32, f64) {
	let next = (css.w.round().max(1.0) as u32, css.h.round().max(1.0) as u32, scale);
	let resized = (next.0, next.1) != (current.0, current.1);
	if moving && current != (0, 0, 0.0) && !resized {
		current
	} else {
		next
	}
}

#[cfg(test)]
mod tests {
	use stencil_math::DSize;

	use super::{Routes, origin, origin_host, page_layout};
	use crate::{WebProxy, WebProxyProtocol};

	#[test]
	fn a_store_changes_route_only_when_its_proxy_does() {
		let routes = Routes::default();
		let proxy = WebProxy {
			realm:    None,
			protocol: WebProxyProtocol::Http,
			host:     "proxy.lan",
			port:     7890,
			user:     "",
			password: "",
		};
		assert!(!routes.change("default", None), "a store starts out direct");
		assert!(routes.change("default", Some(proxy)));
		assert!(!routes.change("default", Some(proxy)), "another page of the store");
		assert!(!routes.change("work", None), "stores route apart");
		assert!(routes.change("default", Some(WebProxy { port: 7891, ..proxy })));
		let socks = WebProxy { protocol: WebProxyProtocol::Socks5, port: 7891, ..proxy };
		assert!(routes.change("default", Some(socks)), "the same port speaking another protocol");
		assert!(routes.change("default", None), "the proxy was taken off");
		assert!(!routes.change("default", None));
	}

	#[test]
	fn a_moving_page_keeps_its_scale_until_its_box_changes() {
		let current = (400, 300, 2.0);
		let css = DSize::new(400.0, 300.0);
		assert_eq!(
			page_layout(true, current, css, 1.9),
			current,
			"a device-scale change alone holds while moving"
		);
		assert_eq!(
			page_layout(true, current, DSize::new(500.0, 300.0), 1.9),
			(500, 300, 1.9),
			"a page box change lays out at once"
		);
		assert_eq!(
			page_layout(false, current, css, 1.9),
			(400, 300, 1.9),
			"a resting page takes the new scale"
		);
		assert_eq!(
			page_layout(true, (0, 0, 0.0), css, 1.9),
			(400, 300, 1.9),
			"before the first layout all three apply"
		);
	}

	#[test]
	fn an_origin_keeps_scheme_host_and_port_only() {
		assert_eq!(
			origin("https://User:pw@Example.COM:8443/a/b?q#f").as_deref(),
			Some("https://example.com:8443/")
		);
		assert_eq!(origin("HTTP://example.com").as_deref(), Some("http://example.com/"));
		assert_eq!(origin("https://example.com?x").as_deref(), Some("https://example.com/"));
		assert_eq!(origin("file:///tmp/a"), None);
		assert_eq!(origin("about:blank"), None);
		assert_eq!(origin("https:///path"), None);
	}

	#[test]
	fn a_lookup_needs_a_host_name() {
		assert_eq!(
			origin_host("https://Docs.example.com:8443/x").as_deref(),
			Some("docs.example.com")
		);
		assert_eq!(origin_host("http://127.0.0.1:8080/"), None);
		assert_eq!(origin_host("http://[::1]:8080/"), None);
	}
}

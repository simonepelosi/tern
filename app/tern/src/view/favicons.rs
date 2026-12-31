//! Browser tabs' icons (favicons).
//!
//! Pages name their icon ([`stencil_kit::browser::Page::icon`]: the
//! web view's report, else the origin's `/favicon.ico`), and the browser
//! views ask the window for the image of each address they have none of
//! ([`stencil_kit::browser::BrowserAction::FetchIcon`]). A worker ([`Icons`])
//! loads it on the network, each address once a window: through the proxy
//! the block's pages load through ([`super::browser::proxy`]),
//! at most [`ICON_BYTES`] within [`ICON_TIMEOUT`], kept only when it reads
//! as an image, and every view gets it as a `data:` image
//! ([`stencil_kit::browser::BrowserView::show_icon`]). Headless sessions
//! load none: their pages' icons come as `data:` images
//! (`webview SELECTOR icon "data:…"`).

use std::{collections::VecDeque, time::Duration};

use flume::{Receiver, Sender};
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_hash::{HashMap, HashSet};
use stencil_thread::{Qos, Wake};
use stencil_webview::WebProxy;

use super::{Tern, services::Capability};

/// How long an icon may take to load.
const ICON_TIMEOUT: Duration = Duration::from_secs(6);

/// The largest icon loaded, in bytes: larger answers are no icon.
const ICON_BYTES: u64 = 512 * 1024;

/// Most cached favicon entries retained per window.
const MAX_ICONS: usize = 256;

/// Most total encoded bytes retained across cached favicons per window.
const MAX_ICON_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Cache and deduplication key: an icon's address paired with the proxy route
/// that fetches it, so a direct failure never suppresses or poisons a
/// remote-routed fetch for the same URL.
type IconKey = (String, Option<WebProxy>);

/// What a view asks the worker: the icon's address, the proxy its page
/// loads through and the window's wake.
type Ask = (String, Option<WebProxy>, Wake);

/// What the worker answers: the cache key and its `data:` image (`None`: it
/// did not load as one).
type Answer = (IconKey, Option<String>);

/// The window's icon loads ([`fetch`], [`poll`]).
#[derive(Default)]
pub struct Icons {
	/// The worker's asks and answers, once it started.
	worker:     Option<(Sender<Ask>, Receiver<Answer>)>,
	/// What each `(url, route)` loaded as (`None`: no image).
	done:       HashMap<IconKey, Option<String>>,
	/// Insertion order of [`Self::done`] for bounded LRU eviction.
	order:      VecDeque<IconKey>,
	/// Total encoded bytes currently stored in [`Self::done`].
	done_bytes: usize,
	/// `(url, route)` pairs with a fetch already queued on [`Self::worker`].
	in_flight:  HashSet<IconKey>,
}

impl Icons {
	/// Inserts `image` for `key` and evicts oldest entries beyond
	/// [`MAX_ICONS`] or [`MAX_ICON_CACHE_BYTES`].
	fn record(&mut self, key: IconKey, image: Option<String>) {
		let added = image.as_ref().map_or(0, String::len);
		if let Some(prev) = self.done.insert(key.clone(), image) {
			self.done_bytes = self
				.done_bytes
				.saturating_sub(prev.as_ref().map_or(0, String::len));
			if let Some(pos) = self.order.iter().position(|u| u == &key) {
				self.order.remove(pos);
			}
		}
		self.done_bytes = self.done_bytes.saturating_add(added);
		self.order.push_back(key);
		while self.done.len() > MAX_ICONS
			|| (self.done_bytes > MAX_ICON_CACHE_BYTES && self.done.len() > 1)
		{
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			if let Some(evicted) = self.done.remove(&oldest) {
				self.done_bytes = self
					.done_bytes
					.saturating_sub(evicted.as_ref().map_or(0, String::len));
			}
		}
	}

	/// Looks up or begins an in-flight fetch for `(url, proxy)`. Returns
	/// `Some(cached)` on cache hit, `None` when a new fetch was registered or
	/// one is already in flight (`queued` says whether to submit to the worker).
	fn lookup_or_queue(&mut self, key: IconKey, can_fetch: bool) -> Result<Option<String>, bool> {
		if let Some(image) = self.done.get(&key).cloned() {
			return Ok(image);
		}
		Err(can_fetch && self.in_flight.insert(key))
	}

	/// Drops cached favicon data URLs on memory pressure.
	pub fn clear(&mut self) {
		self.done.clear();
		self.order.clear();
		self.done_bytes = 0;
	}
}

/// Drops cached favicons on memory pressure, both in the window cache and for
/// non-shown tabs of mounted browser views.
pub fn shed(app: &mut Tern) {
	app.icons.clear();
	let Tern { ui, stage, .. } = app;
	for &web in stage.registered_views::<stencil_kit::browser::Browser>() {
		web.with(ui, |ui, view| view.shed_icons(ui));
	}
	if let Some(web) = super::quicklook::browser(app) {
		web.with(&mut app.ui, |ui, view| view.shed_icons(ui));
	}
}

/// One load and one cache entry per route serve every pane and Quick Look.
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Icons], poll);
}

/// Browser block `id`'s page names icon address `url`: every view on the same
/// proxy route shows the image loaded already, else the worker loads it
/// (started now the first time). Nothing headless.
pub fn fetch(app: &mut Tern, id: u64, url: &str) {
	let proxy = super::browser::proxy(&app.session, id);
	let key = (url.to_owned(), proxy.clone());
	match app
		.icons
		.lookup_or_queue(key.clone(), !app.session.ephemeral())
	{
		Ok(image) => {
			show(app, &proxy, url, image.as_deref());
			return;
		},
		Err(false) => return,
		Err(true) => {},
	}
	if app.icons.worker.is_none() {
		app.icons.worker = start();
	}
	let wake = app.service_wake(Capability::Icons);
	if let Some((asks, _)) = &app.icons.worker {
		if asks.send((url.to_owned(), proxy, wake)).is_err() {
			app.icons.in_flight.remove(&key);
		}
	} else {
		app.icons.in_flight.remove(&key);
	}
}

/// Hands the icons the worker loaded to every browser view on the matching
/// proxy route.
fn poll(app: &mut Tern) {
	while let Some((key, image)) = app
		.icons
		.worker
		.as_ref()
		.and_then(|(_, answers)| answers.try_recv().ok())
	{
		app.icons.in_flight.remove(&key);
		show(app, &key.1, &key.0, image.as_deref());
		app.icons.record(key, image);
	}
}

/// Shows `image` as icon address `url`'s in every browser view whose route
/// matches `proxy`: the stage's and Quick Look's.
fn show(app: &mut Tern, proxy: &Option<WebProxy>, url: &str, image: Option<&str>) {
	let ids = app.stage.registered_ids::<stencil_kit::browser::Browser>();
	for id in ids {
		if super::browser::proxy(&app.session, id) != *proxy {
			continue;
		}
		if let Some(&web) = app.stage.registered::<stencil_kit::browser::Browser>(id) {
			web.with(&mut app.ui, |ui, view| view.show_icon(ui, url, image));
		}
	}
	if let Some(web) = super::quicklook::browser(app)
		&& super::browser::proxy(&app.session, super::quicklook::BLOCK) == *proxy
	{
		web.with(&mut app.ui, |ui, view| view.show_icon(ui, url, image));
	}
}

/// Starts the worker; `None` when its thread does not start (no icons
/// load).
fn start() -> Option<(Sender<Ask>, Receiver<Answer>)> {
	let (ask, asks) = flume::unbounded::<Ask>();
	let (answer, answers) = flume::unbounded();
	let spawned = stencil_thread::Builder::new("tern-icons", Qos::Utility).spawn(move || {
		let direct = agent(None);
		while let Ok((url, proxy, wake)) = asks.recv() {
			let _span = tracing::debug_span!("browser_icon").entered();
			let image = match &proxy {
				Some(proxy) => load(&agent(Some(proxy)), &url),
				None => load(&direct, &url),
			};
			let image = image
				.map_err(|error| tracing::debug!(%error, "browser icon did not load"))
				.ok()
				.flatten();
			if answer.send(((url, proxy), image)).is_err() {
				return;
			}
			wake.wake();
		}
	});
	match spawned {
		Ok(_) => Some((ask, answers)),
		Err(error) => {
			tracing::warn!(%error, "cannot start the browser icon worker");
			None
		},
	}
}

/// An agent loading icons: rustls with the platform's trust store, each
/// load done within [`ICON_TIMEOUT`], through `proxy` when given.
fn agent(proxy: Option<&WebProxy>) -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(ICON_TIMEOUT))
		.proxy(proxy.and_then(super::browser::request_proxy))
		.user_agent(format!("Tern/{}", crate::VERSION))
		.build();
	stencil_thread::ureq::agent(config)
}

/// The icon at `url` as a `data:` image, `None` when it is no image.
fn load(agent: &ureq::Agent, url: &str) -> Result<Option<String>, ureq::Error> {
	let mut response = agent
		.get(url)
		.header("Accept", stencil_filetype::mime::IMAGE_ANY)
		.call()?;
	let bytes = response
		.body_mut()
		.with_config()
		.limit(ICON_BYTES)
		.read_to_vec()?;
	Ok(data_image(&bytes))
}

/// `bytes` as a `data:` image when they read as one: a raster the image
/// decoders know, or SVG.
fn data_image(bytes: &[u8]) -> Option<String> {
	let mime = stencil_image::picture_type(bytes)?.mime();
	Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_images_become_data_images() {
		let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0\x1f\x15\xc4\x89";
		assert!(data_image(png).is_some_and(|d| d.starts_with("data:image/png;base64,")));
		let svg = b"\xef\xbb\xbf<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
		assert!(
			data_image(svg).is_some_and(|d| d.starts_with("data:image/svg+xml;base64,")),
			"an SVG behind a byte-order mark and an XML declaration"
		);
		assert_eq!(data_image(b"<!doctype html><title>404</title>"), None, "an error page");
		assert_eq!(data_image(b"<svgjunk/>"), None, "not the SVG root tag");
		assert_eq!(data_image(b"<?xml version=\"1.0\"?><html><svg/></html>"), None, "nested SVG");
		assert_eq!(data_image(b""), None);
	}

	#[test]
	fn icon_cache_enforces_entry_and_byte_caps() {
		let mut icons = Icons::default();
		for i in 0..(MAX_ICONS + 12) {
			icons.record((format!("https://s{i}.example/favicon.ico"), None), Some("x".repeat(64)));
		}
		assert_eq!(icons.done.len(), MAX_ICONS);
		assert!(
			!icons
				.done
				.contains_key(&(String::from("https://s0.example/favicon.ico"), None))
		);
		assert_eq!(icons.done_bytes, MAX_ICONS * 64);

		// Byte cap evicts older large entries once total exceeds
		// MAX_ICON_CACHE_BYTES.
		let big = "a".repeat(MAX_ICON_CACHE_BYTES / 2);
		icons.record((String::from("https://big1.example/icon"), None), Some(big.clone()));
		icons.record((String::from("https://big2.example/icon"), None), Some(big.clone()));
		icons.record((String::from("https://big3.example/icon"), None), Some(big));
		assert!(icons.done_bytes <= MAX_ICON_CACHE_BYTES);
		assert!(
			!icons
				.done
				.contains_key(&(String::from("https://big1.example/icon"), None))
		);
		assert!(
			icons
				.done
				.contains_key(&(String::from("https://big3.example/icon"), None))
		);

		icons.clear();
		assert!(icons.done.is_empty());
		assert_eq!(icons.done_bytes, 0);
	}

	/// Deduplication and caching are scoped by proxy route: a pending or failed
	/// direct fetch never suppresses or poisons a remote-proxy fetch for the
	/// same URL.
	#[test]
	fn icon_dedup_and_cache_are_scoped_by_proxy_route() {
		let url = String::from("https://internal.example/favicon.ico");
		let remote = Some(WebProxy {
			realm:    Some(String::from("corp")),
			protocol: stencil_webview::WebProxyProtocol::Socks5,
			host:     String::from("127.0.0.1"),
			port:     1080,
			user:     String::new(),
			password: String::new(),
		});
		let direct_key = (url.clone(), None);
		let remote_key = (url, remote);
		let mut icons = Icons::default();

		// Direct request is queued; duplicate direct request is deduplicated,
		// but the same URL on a remote proxy route is NOT suppressed.
		assert_eq!(icons.lookup_or_queue(direct_key.clone(), true), Err(true));
		assert_eq!(icons.lookup_or_queue(direct_key.clone(), true), Err(false));
		assert_eq!(icons.lookup_or_queue(remote_key.clone(), true), Err(true));

		// Direct route fails (None), remote route succeeds (data URL): each
		// route keeps its own cached result independently.
		icons.in_flight.remove(&direct_key);
		icons.record(direct_key.clone(), None);
		icons.in_flight.remove(&remote_key);
		let data = String::from("data:image/png;base64,AAAA");
		icons.record(remote_key.clone(), Some(data.clone()));

		assert_eq!(icons.lookup_or_queue(direct_key, true), Ok(None));
		assert_eq!(icons.lookup_or_queue(remote_key, true), Ok(Some(data)));
	}
}

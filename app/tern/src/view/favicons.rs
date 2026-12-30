//! Browser tabs' icons (favicons).
//!
//! Pages name their icon ([`stencil_kit::browser::Page::icon`]: the
//! web view's report, else the origin's `/favicon.ico`), and the browser
//! views ask the window for the image of each address they have none of
//! ([`stencil_kit::browser::BrowserAction::FetchIcon`]). A worker ([`Icons`])
//! loads it on the network, each address once a window: through the
//! block's host when its pages load from there ([`super::browser::route`]),
//! at most [`ICON_BYTES`] within [`ICON_TIMEOUT`], kept only when it reads
//! as an image, and every view gets it as a `data:` image
//! ([`stencil_kit::browser::BrowserView::show_icon`]). Headless sessions
//! load none: their pages' icons come as `data:` images
//! (`webview SELECTOR icon "data:…"`).

use std::{fmt::Write as _, time::Duration};

use flume::{Receiver, Sender};
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_hash::HashMap;
use stencil_thread::{Qos, Wake};
use stencil_webview::WebProxy;

use super::{Tern, services::Capability};

/// How long an icon may take to load.
const ICON_TIMEOUT: Duration = Duration::from_secs(6);

/// The largest icon loaded, in bytes: larger answers are no icon.
const ICON_BYTES: u64 = 512 * 1024;

/// What a view asks the worker: the icon's address, the proxy its page
/// loads through and the window's wake.
type Ask = (String, Option<WebProxy>, Wake);

/// What the worker answers: the address and its `data:` image (`None`: it
/// did not load as one).
type Answer = (String, Option<String>);

/// The window's icon loads ([`fetch`], [`poll`]).
#[derive(Default)]
pub struct Icons {
	/// The worker's asks and answers, once it started.
	worker: Option<(Sender<Ask>, Receiver<Answer>)>,
	/// What each address loaded as (`None`: no image).
	done:   HashMap<String, Option<String>>,
}

/// One load and one cache entry serve every pane and Quick Look.
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Icons], poll);
}

/// Browser block `id`'s page names icon address `url`: every view shows the
/// image loaded already, else the worker loads it (started now the first
/// time). Nothing headless.
pub fn fetch(app: &mut Tern, id: u64, url: &str) {
	if let Some(image) = app.icons.done.get(url).cloned() {
		show(app, url, image.as_deref());
		return;
	}
	if app.session.ephemeral() {
		return;
	}
	if app.icons.worker.is_none() {
		app.icons.worker = start();
	}
	let proxy = super::browser::route(&app.session, id).map(|(_, proxy)| proxy);
	let wake = app.service_wake(Capability::Icons);
	if let Some((asks, _)) = &app.icons.worker {
		let _ = asks.send((url.to_owned(), proxy, wake));
	}
}

/// Hands the icons the worker loaded to every browser view.
fn poll(app: &mut Tern) {
	while let Some((url, image)) = app
		.icons
		.worker
		.as_ref()
		.and_then(|(_, answers)| answers.try_recv().ok())
	{
		show(app, &url, image.as_deref());
		app.icons.done.insert(url, image);
	}
}

/// Shows `image` as icon address `url`'s in every browser view: the
/// stage's and the peek's.
fn show(app: &mut Tern, url: &str, image: Option<&str>) {
	let Tern { ui, stage, .. } = app;
	for &web in stage.registered_views::<stencil_kit::browser::Browser>() {
		web.with(ui, |ui, view| view.show_icon(ui, url, image));
	}
	if let Some(web) = super::quicklook::browser(app) {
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
			if answer.send((url, image)).is_err() {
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
	let proxy = proxy.and_then(|p| {
		let address =
			format!("http://{}:{}@127.0.0.1:{}", escape(&p.user), escape(&p.password), p.port);
		ureq::Proxy::new(&address).ok()
	});
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(ICON_TIMEOUT))
		.proxy(proxy)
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

/// `text` percent-encoded for a URL's user information.
fn escape(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	for byte in text.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
			out.push(char::from(byte));
		} else {
			let _ = write!(out, "%{byte:02X}");
		}
	}
	out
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
	fn proxy_credentials_are_escaped_into_the_address() {
		assert_eq!(escape("a b:c@d/é"), "a%20b%3Ac%40d%2F%C3%A9");
		assert_eq!(escape("tern-1.x_~"), "tern-1.x_~");
	}
}

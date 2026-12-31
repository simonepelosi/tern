//! Browser views (`.kit-web`, `styles/browser.css`).
//!
//! A web page with a toolbar — back, forward, reload (stop while
//! loading), a new tab, the address field, the profile button, open in the
//! default browser — over the page area, a loading bar along the page's top
//! and a failure note. A page whose security key or passkey request (WebAuthn)
//! the engine refused ([`WebEvent::SecurityKey`]; macOS `WebKit` serves
//! them only to entitled browsers) gets a note under the toolbar offering
//! the default browser, until its next navigation or the note is closed. A
//! page that tried to play audio or video the engine cannot load
//! ([`WebEvent::MediaBlocked`]; WebKitGTK on Linux) gets a note there too,
//! saying what the user can do about it, on the same terms.
//!
//! A view holds its pages as tabs ([`Tabs`]), each in a page area with a web
//! view of its own, the shown one displayed and the others kept live out of
//! sight. The toolbar's + opens a blank tab; from two tabs on, a strip over
//! the toolbar lists them as Chrome's does, each with an icon (a spinner
//! while its page loads), its title and a close button, the shown tab joined
//! to the toolbar. A press shows a tab and a drag moves it along the strip;
//! its × or a middle click closes it; the strip's + or a double click on its
//! free space opens one. What the user does to the tabs ([`TabEdit`]) goes to
//! the host ([`BrowserAction::EditTabs`]), which applies it ([`Tabs::edit`])
//! and shows the result; a page asking for a new window opens a tab beside
//! its own by default ([`BrowserAction::NewWindow`]).
//!
//! The pages keep their cookies, storage and caches in the website data
//! store their [`Page::profile`] names. Hosts with stores to offer name the
//! shown page's on the profile button ([`BrowserView::show_profile`];
//! hidden until then), which wears its face — a guest for the shared store,
//! a mask for a private page, else the name's first letter on its color —
//! and answer its press with a menu ([`BrowserAction::ProfileMenu`]); moving
//! a page to another store makes its web view again there.
//!
//! The page area is the element the window's web view fills
//! ([`Document::embed_web`](stencil_webview::WebDocument::embed_web)); under
//! it, and on its own headless where there is no web view, a card shows the
//! page's title and address. The window's driver (`stencil_window::DocWindow`)
//! creates, places, hides, navigates and focuses the native view; what the
//! page reports reaches the view as `WebView` events and becomes its
//! [`Page`]: title, address, loading bar, history buttons, failure note.
//!
//! Motion the native view cannot follow (scaling or cropping the page area)
//! shows a still of the page instead: [`BrowserView::freeze`] keeps the
//! native view out of sight and draws the page's latest still in the page
//! area (`.kit-web-snap`, top-left anchored, covering it), or the card until
//! one arrives; [`BrowserView::thaw`] shows the native view again and drops
//! the still a frame later. [`BrowserView::prepare`] asks for a still ahead
//! of a freeze (on press, before a drag threshold), so the motion starts on
//! the page rather than the card. Hosts that take no stills (the web,
//! headless) keep the card. A still the window stands in with (a
//! transformed page where web views cannot transform) draws the same way.
//! The app hears each still arrive ([`BrowserAction::PageStill`]): a capture
//! of the view (a thumbnail) waits for it, since the native page never
//! shows in one.
//!
//! A page area never waits empty on an address it showed before: hosts
//! that keep stills of pages ([`PageStills`], [`use_page_stills`]) get one
//! of each page that loaded and showed (half a second after it loaded, at
//! its top, and again as it is left for another address), and a view
//! opening or sent to an address with one draws it in the page area at
//! once, in place of the card, until the page's first frame shows there
//! ([`WebEvent::Painted`]; hosts that never say: shortly after it loaded;
//! at most [`PREVIEW_MS`]). The native view keeps out of sight meanwhile,
//! since it shows another page's frame (a new view, its empty document's).
//! Private pages are neither kept nor recalled.
//!
//! The native view draws above the document, so whatever the app paints
//! over the page (menus, dialogs, floating cards) would show under it: the
//! window's driver covers the page while anything overlaps it
//! ([`stencil_webview::WebSlot::covered`]), drawing its still blurred over
//! the page area; the view lists nothing for it.
//!
//! Where typed text may go is the host's [`BrowserPolicy`]
//! ([`BrowserPolicy`] provided at the view ([`Document::provide`])): a search
//! engine and a suggestion service, or (the default) neither, so the field
//! loads addresses only. The address field loads what it holds on ↵
//! ([`BrowserPolicy::target`]: an address, else a search where the policy has a
//! search engine; the same address reloads), Esc puts the page's address back,
//! and either way the page takes keyboard focus again. ⌘L is the app's
//! shortcut: it calls [`BrowserView::focus_address`]. While the user types, the
//! searches the policy's suggestion service predicts for the text list under
//! the field (`.pop.kit-web-sugg`, cutting through the page): the host fetches
//! them ([`BrowserAction::Predict`], [`BrowserPolicy::predict_url`],
//! [`predictions`]) and hands them back ([`Browser::predicted`]); ↓↑
//! move through them, the field showing the highlighted one, a click or ↵
//! loads it and Esc closes the list. Once typing pauses, the server of what
//! ↵ would load is readied in the page's store (`warm_typed`: its name looked
//! up and connected to where the engine can). [`BrowserView::inspect`]
//! opens the page's Web Inspector, in a window of its own where the platform
//! has one, else where [`BrowserAction::Inspector`] shows it. A mouse's back
//! and forward side buttons anywhere over the view move through the page's
//! history, as in a browser: hosts whose engine ignores them (`WebKit`) hand
//! those presses over the native page to the document, `WebView2` goes
//! through history itself. So does a discrete sideways swipe over the view
//! (what mouse utilities send for the side buttons on macOS), read as
//! `WebKit` reads it, instead of reaching the window.
//!
//! A view keeps itself on its root ([`Browser`]): its handlers find it
//! there, and decide keys, focus and gestures on their own. What only the
//! app can decide leaves the view as a [`BrowserAction`], which the app
//! receives on [`Browser::root`]
//! ([`Document::on_action`](stencil_ui::Document::on_action)). A view shows
//! [`Tabs`] of [`Page`]s: its own, applying reports and tab edits as they come
//! (and, with no app receiving, navigations and new windows too), or the app's,
//! which the app keeps elsewhere (to persist them, or show them in several
//! windows), applies the same actions to and shows with [`BrowserView::show`].
//! Policy stays with the app: it hides the page where it must not show at all
//! ([`Document::set_web_hidden`](stencil_webview::WebDocument::set_web_hidden)
//! on [`BrowserView::page`]) and says when the page should have keyboard focus
//! ([`Document::web_focus`](stencil_webview::WebDocument::web_focus)). A press
//! that focuses the shown page ends its address edit without navigating and
//! bubbles from the page area as a `Native` event ([`WebEvent::PointerFocus`]).
//! A page taking focus without a press hands it back to the address field.
//!
//! ```ignore
//! let web = BrowserView::mount(&mut app.ui, panel, Tabs::new(Page::new(url)));
//! app.ui.provide(web.root(), policy);
//! app.ui.on_action::<BrowserAction>(web.root(), |app: &mut App, action| {
//! 	match action {
//! 		BrowserAction::OpenOutside(url) => app.system.open_url(url),
//! 		BrowserAction::Inspector(WebInspector::Unavailable(why)) => app.toast(why),
//! 		// The app owns its pages (e.g. browser blocks living in its session):
//! 		BrowserAction::Page { tab, event } => {
//! 			if app.session.web_event(tab, event) {
//! 				app.render(); // `web.with(doc, |doc, view| view.show(doc, tabs))`
//! 			}
//! 		},
//! 		_ => return false,
//! 	}
//! 	true
//! });
//! ```

mod tabs;

use std::{cell::Cell, fmt::Write as _, rc::Rc};

use serde_json::Value as Json;
use stencil_hash::{HashMap, HashSet};
use stencil_icons::{Icon, IconHandle};
use stencil_math::Vec2;
use stencil_ui::{
	Document, Event, EventKind, ImageKey, Key, NodeId, PaintCx, Painted, PointerButton,
	RetainedComponent, ScrollPhase, Sheet, SwipeDirection, SwipeKind, Tag, TimerId,
	anim::Fill,
	css::{Image, Length, Property as P, Transform},
	gfx, sheet, ui,
};
use stencil_webview::{
	WebCapture, WebDocument as _, WebEvent, WebInspector, WebNav, WebProfile, WebProxy,
};

pub use self::tabs::{TabEdit, Tabs};
use super::{
	IconButton, Listbox, ListboxAction, ListboxHandle, ListboxReveal, ListboxRow, TextField,
	avatar_background,
};
use crate::{
	drag::{Arm, Axis},
	motion,
};

/// How long a thawed view keeps its still under the native view (ms): one
/// 60 Hz refresh, so the still goes the frame after the page shows again.
const RELEASE_MS: f64 = 1000.0 / 60.0;
/// When a page is reloaded after its web process ended
/// ([`WebEvent::Gone`]), ms after each end in a row: a process that keeps
/// ending is left on its error after the last. Mirrors the file previews'
/// schedule (`stencil_editor`'s `media/external.rs` `RETRIES`).
const RETRIES: [f64; 3] = [2_000.0, 8_000.0, 30_000.0];
/// How long a page must stay up after it loaded (ms) for its next end to
/// count as the first in a row again.
const RETRY_RESET_MS: f64 = 60_000.0;
/// How long the address field's text stays as typed before the server it
/// would load from is readied ([`warm_typed`], ms): typing on passes over
/// the addresses on the way.
const WARM_MS: f64 = 150.0;
/// The predicted searches the address field lists at most.
const PREDICTIONS: usize = 8;
/// How long a page's still kept from before ([`PageStills`]) stands in for
/// it at most (ms), for hosts that never say its first frame shows
/// ([`WebEvent::Painted`]).
pub const PREVIEW_MS: f64 = 3_000.0;
/// How long a kept still stands in for a page that loaded ([`PageStills`],
/// ms) on hosts that never say its first frame shows ([`WebEvent::Painted`]),
/// which comes sooner where they do.
const PAINT_WAIT_MS: f64 = 250.0;
/// How long after a page loaded its still is kept ([`PageStills`], ms):
/// late layout and images settle first.
const CAPTURE_MS: f64 = 500.0;
/// How far a press on a tab moves along the strip before it drags the tab
/// (window px).
const DRAG_PX: f32 = 4.0;
/// How long a tab takes to slide into its new place as a dragged tab
/// passes it (ms).
const SLIDE_MS: f64 = 200.0;

/// A web page as a browser view shows it: its address, what the web view
/// last reported and the zoom the user gave it.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
	/// The address shown: what the page reports, else what was asked for
	/// (empty: a blank page).
	pub url:          String,
	/// The page's title, empty until it reports one.
	pub title:        String,
	/// Load progress (`0..1`) while loading.
	pub loading:      Option<f32>,
	/// History can go back.
	pub back:         bool,
	/// History can go forward.
	pub forward:      bool,
	/// Why the page could not load.
	pub error:        Option<String>,
	/// The page asked for a security key or passkey (WebAuthn) the engine
	/// refused ([`WebEvent::SecurityKey`]) since its navigation started: the
	/// view offers to open it in the default browser.
	pub security_key: bool,
	/// The page tried to play audio or video the engine cannot load
	/// ([`WebEvent::MediaBlocked`]) since its navigation started: what the
	/// user can do about it, which the view shows.
	pub media_hint:   Option<String>,
	/// The website data store the page keeps its cookies, storage and
	/// caches in ([`Document::set_web_profile`](stencil_webview::WebDocument::set_web_profile)):
	/// another one makes the web view again there, loading the address
	/// afresh.
	pub profile:      WebProfile,
	/// The zoom the user gave the page (1: none), on top of any the app
	/// applies; the app sets the product
	/// ([`Document::set_web_page_zoom`](stencil_webview::WebDocument::set_web_page_zoom)).
	pub zoom:         f32,
	/// How many times the page was sent somewhere ([`Page::navigate`],
	/// [`Page::move_to`]), not counting where it went on its own (redirects,
	/// form posts, links clicked in it): hosts showing one page in several
	/// web views follow each other's sends, never each other's addresses,
	/// which each view's own cookies decide.
	pub sent:         u64,
	/// The page's icon (favicon) address: what the web view reported
	/// ([`WebEvent::Icon`]), else its origin's `/favicon.ico` once it loaded,
	/// as browsers assume (`http(s)` pages; empty until then). A page sent
	/// or going to another origin drops it. Hosts load it
	/// ([`BrowserAction::FetchIcon`]) unless it is a `data:` image.
	pub icon:         String,
}

impl Default for Page {
	fn default() -> Self {
		Self {
			url:          String::new(),
			title:        String::new(),
			loading:      None,
			back:         false,
			forward:      false,
			error:        None,
			profile:      WebProfile::Default,
			security_key: false,
			media_hint:   None,
			zoom:         1.0,
			sent:         0,
			icon:         String::new(),
		}
	}
}

impl Page {
	/// A page about to load `url` (blank while empty).
	pub fn new(url: String) -> Self {
		Self { loading: (!url.is_empty()).then_some(0.0), url, ..Self::default() }
	}

	/// Sends the page to `url`: loading it, history, profile and zoom kept.
	pub fn navigate(&mut self, url: &str) {
		*self = Self {
			back: self.back,
			forward: self.forward,
			profile: std::mem::take(&mut self.profile),
			zoom: self.zoom,
			sent: self.sent + 1,
			icon: if same_origin(&self.url, url) {
				std::mem::take(&mut self.icon)
			} else {
				String::new()
			},
			..Self::new(url.to_owned())
		};
	}

	/// Sends the page to `profile`'s store (the web view is made again
	/// there, loading the address afresh); whether it was elsewhere.
	pub fn move_to(&mut self, profile: WebProfile) -> bool {
		if self.profile == profile {
			return false;
		}
		self.profile = profile;
		self.sent += 1;
		true
	}

	/// The page's site: its host without `www.`, the file's name of a page
	/// from disk, or "New page" while blank.
	pub fn site(&self) -> String {
		if let Some(path) = self.url.strip_prefix("file://") {
			let path = path.split(['?', '#']).next().unwrap_or_default();
			let name = path.rsplit('/').next().unwrap_or_default();
			if !name.is_empty() {
				return stencil_encoding::percent::decode_str_lossy(name).into_owned();
			}
		}
		let rest = self
			.url
			.split_once("://")
			.map_or(self.url.as_str(), |(_, rest)| rest);
		let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
		let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
		let host = host.strip_prefix("www.").unwrap_or(host);
		if host.is_empty() || self.url.starts_with("about:") {
			stencil_i18n::tr!("browser.new_page").into_owned()
		} else {
			host.to_owned()
		}
	}

	/// Applies what the web view reported; whether anything shown changed.
	/// A blank page's `about:blank` keeps the address empty (a page that
	/// went there shows it); a navigation starting clears the last failure.
	pub fn apply(&mut self, event: &WebEvent) -> bool {
		let before = self.clone();
		let blank = self.url.is_empty();
		match event {
			WebEvent::Title(title) => title.clone_into(&mut self.title),
			WebEvent::Url(url) if url.is_empty() || (blank && url == "about:blank") => {},
			WebEvent::Url(url) => {
				if !same_origin(&self.url, url) {
					self.icon.clear();
				}
				url.clone_into(&mut self.url);
			},
			WebEvent::Progress(p) if *p >= 1.0 => {
				self.loading = None;
				if self.icon.is_empty()
					&& let Some(origin) = origin(&self.url)
				{
					self.icon = format!("{origin}/favicon.ico");
				}
			},
			WebEvent::Icon(icon) => icon.clone_into(&mut self.icon),
			WebEvent::Progress(p) => {
				if self.loading.is_none() {
					self.error = None;
					self.security_key = false;
					self.media_hint = None;
				}
				self.loading = Some(*p as f32);
			},
			WebEvent::Failed(error) | WebEvent::Gone(error) => {
				self.error = Some(error.clone());
				self.loading = None;
			},
			WebEvent::History { back, forward } => {
				self.back = *back;
				self.forward = *forward;
			},
			WebEvent::SecurityKey => self.security_key = true,
			WebEvent::MediaBlocked(hint) => self.media_hint = Some(hint.clone()),
			WebEvent::Focus(_)
			| WebEvent::PointerFocus
			| WebEvent::NewWindow(_)
			| WebEvent::Snapshot { .. }
			| WebEvent::SnapshotFailed
			| WebEvent::Inspector(_)
			| WebEvent::Scrolled { .. }
			| WebEvent::Painted => {},
		}
		*self != before
	}
}

/// `url`'s origin (`scheme://host[:port]`) when it is an `http(s)` address.
fn origin(url: &str) -> Option<&str> {
	let (scheme, rest) = url.split_once("://")?;
	if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
		return None;
	}
	let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
	(!host.is_empty()).then(|| &url[..scheme.len() + 3 + host.len()])
}

/// Whether two addresses share an `http(s)` origin.
fn same_origin(a: &str, b: &str) -> bool {
	origin(a).is_some_and(|a| origin(b).is_some_and(|b| a.eq_ignore_ascii_case(b)))
}

/// `input` as a web address when it reads as one, else `None`.
///
/// Kept when it names its scheme, `http://` for this machine (`localhost`
/// and its subdomains, IP addresses), else `https://` for a dotted host
/// name. `None` for anything else (words, spaces).
pub fn address(input: &str) -> Option<String> {
	let text = input.trim();
	if text.is_empty() || text.chars().any(char::is_whitespace) {
		return None;
	}
	if let Some((scheme, rest)) = text.split_once("://") {
		let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
			&& scheme
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
		return (scheme_ok && !rest.is_empty()).then(|| text.to_owned());
	}
	if text.starts_with("about:") || text.starts_with("data:") {
		return Some(text.to_owned());
	}
	let host = text.split(['/', '?', '#']).next().unwrap_or_default();
	let name = match host.rsplit_once(':') {
		Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
		_ => host,
	};
	let name = name.trim_start_matches('[').trim_end_matches(']');
	if name.parse::<std::net::IpAddr>().is_ok() {
		return Some(format!("http://{text}"));
	}
	let labels_ok = name
		.split('.')
		.all(|label| !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-'));
	if !labels_ok {
		return None;
	}
	// `localhost` and every name under it are loopback (RFC 6761).
	if name.rsplit('.').next() == Some("localhost") {
		return Some(format!("http://{text}"));
	}
	name.contains('.').then(|| format!("https://{text}"))
}

/// Where a browser view's address field may send what is typed into it
/// ([`BrowserPolicy`] provided at the view ([`Document::provide`])). The
/// default sends it nowhere: text that is no address loads nothing and no
/// searches are predicted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserPolicy {
	/// The search engine's URL, which text that is no address is appended
	/// to (form-encoded) to search for it; `None`: such text loads nothing.
	pub search_url:  Option<&'static str>,
	/// The suggestion service's URL, which typed text is appended to
	/// (form-encoded) for the searches it predicts, answered in the
	/// `OpenSearch` suggestions format ([`predictions`]); `None`: nothing is
	/// predicted.
	pub suggest_url: Option<&'static str>,
}

impl BrowserPolicy {
	/// What the address field loads for `input`: its [`address`], else a
	/// search for it on [`Self::search_url`]; `None` when it is blank, or no
	/// address without a search engine.
	pub fn target(&self, input: &str) -> Option<String> {
		let text = input.trim();
		if text.is_empty() {
			return None;
		}
		address(text).or_else(|| self.search_url.map(|base| with_query(base, text)))
	}

	/// Where [`Self::suggest_url`] predicts the searches starting with `text`
	/// (the address field's text as typed); [`predictions`] reads its
	/// answer. `None` without a suggestion service.
	pub fn predict_url(&self, text: &str) -> Option<String> {
		self.suggest_url.map(|base| with_query(base, text))
	}

	/// Whether the address field's `text` goes out for predicted searches:
	/// only with a suggestion service, and not blank, nor an address naming
	/// its scheme or on this machine (`localhost`, IP addresses), which are
	/// never searches and may be private.
	fn predictable(&self, text: &str) -> bool {
		self.suggest_url.is_some()
			&& !text.trim().is_empty()
			&& address(text).is_none_or(|url| url.starts_with("https://") && !text.contains("://"))
	}
}

/// The predicted searches in an answer from [`BrowserPolicy::predict_url`]
/// (`OpenSearch` suggestions: `["text", ["query", …], …]`), at most eight;
/// none when it reads otherwise.
pub fn predictions(answer: &[u8]) -> Vec<String> {
	let Ok(Json::Array(answer)) = serde_json::from_slice(answer) else {
		return Vec::new();
	};
	let Some(Json::Array(queries)) = answer.into_iter().nth(1) else {
		return Vec::new();
	};
	queries
		.into_iter()
		.filter_map(|query| match query {
			Json::String(query) if !query.trim().is_empty() => Some(query),
			_ => None,
		})
		.take(PREDICTIONS)
		.collect()
}

/// `base` followed by `text` form-encoded (spaces as `+`).
fn with_query(base: &str, text: &str) -> String {
	let mut url = String::from(base);
	for byte in text.bytes() {
		match byte {
			b' ' => url.push('+'),
			b if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') => {
				url.push(char::from(b));
			},
			b => {
				write!(url, "%{b:02X}").ok();
			},
		}
	}
	url
}

/// Where a document's browser views keep stills of the pages they showed,
/// by address and website data store ([`use_page_stills`]; see the module
/// docs). Never asked about private pages.
pub trait PageStills {
	/// The still kept of the page at `url` in `profile`'s store, if any:
	/// premultiplied RGBA8.
	fn recall(&self, url: &str, profile: &WebProfile) -> Option<gfx::ImageData>;

	/// Keeps `still`, of the page in `profile`'s store, as the still of
	/// every address in `urls` (the one it showed, and the one it was sent
	/// to when it redirected there).
	fn remember(&self, urls: &[&str], profile: &WebProfile, still: WebCapture);
}

/// The stills a document's browser views keep ([`use_page_stills`]).
#[derive(Default)]
struct Stills(Option<Rc<dyn PageStills>>);

/// Has the browser views of `ui`'s document keep stills of their pages in
/// `stills` and draw them ahead of the pages they stand for (see the module
/// docs); none are kept by default.
pub fn use_page_stills(ui: &mut Document, stills: impl PageStills + 'static) {
	ui.ext::<Stills>().0 = Some(Rc::new(stills));
}

/// The stills `ui`'s browser views keep, if any.
fn stills(ui: &Document) -> Option<Rc<dyn PageStills>> {
	ui.ext_ref::<Stills>().and_then(|s| s.0.clone())
}

/// What a browser view leaves to its host, emitted from the view's root
/// ([`Document::emit`]; hosts receive it with
/// [`Document::on_action`](stencil_ui::Document::on_action) on
/// [`Browser::root`]). The view decides keys, focus and gestures itself; what
/// reaches the network, the platform or the pages a host keeps goes here.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserAction {
	/// Open `url` in the default browser: hosts route it to the platform
	/// (e.g. `stencil_window::system::System::open_url`).
	OpenOutside(String),
	/// The page of tab `tab` reported its title, address, load progress, a
	/// failure or its history. The view already shows it; hosts keeping the
	/// pages apply it to theirs and show the result ([`BrowserView::show`]).
	Page {
		/// The tab's key.
		tab:   u64,
		/// What it reported.
		event: WebEvent,
	},
	/// The address field asks to load the address (not the one shown) in
	/// the shown tab. Hosts decide whether and where; a view without a host
	/// points its page there ([`BrowserView::navigate`]).
	Navigate(String),
	/// The page of tab `tab` asked for a new window at `url` (a
	/// `target="_blank"` link, `window.open`). A view without a host opens a
	/// tab on it right after `tab` ([`BrowserView::open`]); hosts may open a
	/// view beside instead.
	NewWindow {
		/// The opener's key.
		tab: u64,
		/// The address.
		url: String,
	},
	/// The user did this to the view's tabs (its strip, its + button). The
	/// view already shows it; hosts keeping the pages apply it to theirs
	/// ([`Tabs::edit`]) and show the result.
	EditTabs(TabEdit),
	/// The user dragged tab `tab` of this view onto another view allowing
	/// transfers ([`BrowserView::allow_transfers`]): into a gap of its strip,
	/// or onto its toolbar while it shows one page. Hosts move the tab
	/// ([`Tabs::transfer`]), and its live page with [`Browser::adopt`] when
	/// it goes whole, then show both views' tabs.
	Transfer {
		/// The source tab's key.
		tab: u64,
		/// The receiving view's root.
		to:  NodeId,
		/// The gap, from zero through the receiving tab count.
		at:  usize,
	},
	/// The user typed this into the address field, text that may go out to
	/// the policy's suggestion service ([`BrowserPolicy`]): hosts that reach
	/// it fetch the searches it predicts ([`BrowserPolicy::predict_url`],
	/// [`predictions`]) and list them with [`Browser::predicted`].
	Predict(String),
	/// The view's Web Inspector ([`BrowserView::inspect`]) did not open in a
	/// window of its own: hosts show its page (WPE WebKit serves one) and
	/// tell the user where to inspect instead when it has none.
	Inspector(WebInspector),
	/// The profile button ([`BrowserView::show_profile`]) was pressed: hosts
	/// offer the website data stores in a menu at this button and move the
	/// pages to the one picked (their [`Page::profile`]).
	ProfileMenu(NodeId),
	/// A page names this icon address ([`Page::icon`], never a `data:`
	/// image, asked once per view): hosts that reach the network load it and
	/// hand its image over with [`BrowserView::show_icon`], or `None` when it
	/// could not load. Tabs keep their globe meanwhile.
	FetchIcon(String),
	/// The still requested by [`BrowserView::prepare`], [`BrowserView::freeze`]
	/// or a cover is ready, or the request failed. A host capturing the
	/// view can now draw [`stencil_webview::WebSlot::still`] or its fallback.
	PageStill,
}

/// A mounted browser view: its root, which holds its [`BrowserView`], and
/// the parts of it that stay put.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Browser {
	/// `.kit-web`.
	root:    NodeId,
	/// The address field.
	field:   NodeId,
	/// `.kit-web-bar`.
	toolbar: NodeId,
	/// `.kit-web-view`.
	view:    NodeId,
	/// `.kit-web-pages`.
	area:    NodeId,
}

impl Browser {
	/// `.kit-web`, the view's root: where its [`BrowserAction`]s start and
	/// where a [`BrowserPolicy`] provided ([`Document::provide`]) applies.
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// The address field.
	pub const fn field(self) -> NodeId {
		self.field
	}

	/// The toolbar, where hosts may append controls of their own.
	pub const fn toolbar(self) -> NodeId {
		self.toolbar
	}

	/// `.kit-web-view`, empty: where a host mounts a switch to another view
	/// of what the page shows (a segmented control), before the button
	/// opening it in the default browser.
	pub const fn view_slot(self) -> NodeId {
		self.view
	}

	/// `.kit-web-pages`, holding the tabs' page areas: where hosts listen
	/// for gestures over whichever page shows.
	pub const fn area(self) -> NodeId {
		self.area
	}

	/// The view, while it is mounted.
	pub fn view(self, doc: &Document) -> Option<&BrowserView> {
		view_ref(doc, self.root)
	}

	/// The shown tab's page area ([`BrowserView::page`]), while mounted.
	pub fn page(self, doc: &Document) -> Option<NodeId> {
		self.view(doc).map(BrowserView::page)
	}

	/// Runs `f` on the view with the document; `None` once it is gone.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut BrowserView) -> R,
	) -> Option<R> {
		with_view(doc, self.root, f)
	}

	/// Reparents a live tab after [`Tabs::transfer`] in the same store and
	/// route, before showing the updated models. The page's node is still
	/// the same native view, with its history and form state intact.
	pub fn adopt(self, ui: &mut Document, from: Self, key: u64, new: u64) {
		self.with(ui, |ui, target| {
			from.with(ui, |ui, source| {
				let at = source.views.iter().position(|tab| tab.key == key)?;
				let mut tab = source.views.remove(at);
				tab.key = new;
				ui.set_state(tab.el, TabOwner(target.root, new));
				ui.append(target.pages, tab.el);
				ui.insert_before(target.strip, tab.head, Some(target.strip_add));
				ui.append(target.tiles, tab.tile);
				ui.set_web_frozen(tab.el, target.frozen || tab.preview.is_some());
				ui.set_web_pinch_to_page(tab.el, target.pinch_to_page);
				target.views.push(tab);
				Some(())
			});
		});
	}

	/// Lists `queries`, the searches predicted for `text`
	/// ([`BrowserAction::Predict`]), under the address field: only while the
	/// user is typing `text` there with no prediction highlighted, so late
	/// answers go. None close the list.
	pub fn predicted(self, ui: &mut Document, text: &str, queries: Vec<String>) {
		let highlighted = ui
			.state::<ListboxHandle>(self.root)
			.copied()
			.is_some_and(|handle| handle.selected(ui).is_some());
		let focused = ui.focused();
		if !highlighted
			&& self
				.view(ui)
				.is_some_and(|view| view.typed == text && focused == Some(view.field))
		{
			list(ui, self.root, queries);
		}
	}
}

/// The `data-component` identity of a [`BrowserView`].
pub const BROWSER_HOST: &str = "browser";

/// The [`BrowserView`] component sheet (`:host`, `:host::part(...)`).
pub const BROWSER_SHEET: Sheet = sheet!("kit-browser.css", "../../styles/kit-browser.css");

/// One mounted browser view (see the module docs).
pub struct BrowserView {
	/// `.kit-web`.
	root:          NodeId,
	/// `.kit-web-tabs`: the tab strip, shown with two tabs or more.
	strip:         NodeId,
	/// The strip's + button, after its tabs.
	strip_add:     NodeId,
	/// `.kit-web-bar`.
	bar:           NodeId,
	/// The back button.
	back:          NodeId,
	/// The forward button.
	forward:       NodeId,
	/// The reload (stop while loading) button.
	reload:        NodeId,
	/// The address field.
	field:         NodeId,
	/// `.kit-web-chip`: the profile button.
	chip:          NodeId,
	/// What the profile button wears: its store's face.
	face:          NodeId,
	/// What the profile button names (`None`: hidden).
	store:         Option<String>,
	/// The face the profile button wears, once it shows.
	worn:          Option<Face>,
	/// `.kit-web-via`: where the pages load from.
	via:           NodeId,
	/// Its label.
	via_text:      NodeId,
	/// Where the pages load from and the proxy they load through
	/// ([`BrowserView::show_route`]; `None`: directly).
	route:         Option<(String, WebProxy)>,
	/// `.kit-web-pages`: the tabs' page areas.
	pages:         NodeId,
	/// The loading bar.
	loading:       NodeId,
	/// `.kit-web-grid`: the tab overview ([`BrowserView::show_overview`]).
	grid:          NodeId,
	/// `.kit-web-tiles`: its tiles, one per tab.
	tiles:         NodeId,
	/// `.kit-web-grid-n`: how many tabs there are.
	count:         NodeId,
	/// The tab overview shows.
	overview:      bool,
	/// `.kit-web-key`: the note offering the default browser to a page
	/// whose security key request the engine refused.
	key:           NodeId,
	/// `.kit-web-media`: the note saying what to do about audio or video
	/// the engine cannot load.
	media:         NodeId,
	/// Its text: the shown page's [`Page::media_hint`].
	hint:          NodeId,
	/// `.kit-web-sugg`: the predicted searches under the address field.
	list:          NodeId,
	/// What the user typed into the address field, which the predictions
	/// listed start with (empty while nobody types there).
	typed:         String,
	/// The predicted searches listed.
	predicted:     Vec<String>,
	/// Frozen ([`BrowserView::freeze`]).
	frozen:        bool,
	/// Trackpad pinches over the pages go to the web engine
	/// ([`BrowserView::set_pinch_to_page`]).
	pinch_to_page: bool,
	/// A claimed three-finger swipe moves over it ([`swipe`]): its end is
	/// no discrete swipe.
	fingers:       bool,
	/// The tabs shown.
	tabs:          Tabs,
	/// What the view keeps of each tab, in the tabs' order.
	views:         Vec<TabView>,
	/// A tab pressed in the strip ([`press_tab`]).
	drag:          Option<Drag>,
	/// Another view may exchange tabs with this one.
	transfers:     bool,
	/// The images of the icon addresses pages reported, as the host loaded
	/// them ([`BrowserView::show_icon`]; empty: it could not).
	icons:         HashMap<String, String>,
	/// The icon addresses asked of the host ([`BrowserAction::FetchIcon`]).
	fetching:      HashSet<String>,
}

/// On the page element: handlers and timers follow the tab between views.
#[derive(Clone, Copy)]
struct TabOwner(NodeId, u64);

fn owner(doc: &Document, el: NodeId) -> TabOwner {
	*doc.state::<TabOwner>(el).expect("mounted browser page")
}

/// What a browser view keeps of one of its tabs: its page area, its tab in
/// the strip and how its page fared.
struct TabView {
	/// The tab's key ([`Tabs`]).
	key:       u64,
	/// `.kit-web-page`: the web view's element.
	el:        NodeId,
	/// The card's title.
	title:     NodeId,
	/// The card's address.
	address:   NodeId,
	/// The card's loading or failure note.
	note:      NodeId,
	/// `.kit-web-snap`: where a still of the page draws.
	snap:      NodeId,
	/// `.kit-web-tab`: the tab in the strip.
	head:      NodeId,
	/// The strip tab's title.
	label:     NodeId,
	/// `.kit-web-shot`: the tab's tile in the overview.
	tile:      NodeId,
	/// The tile's title.
	tile_t:    NodeId,
	/// The tile's site, under its icon while it has no still.
	tile_u:    NodeId,
	/// Where the tile draws its page's kept still ([`PageStills`]).
	tile_pic:  NodeId,
	/// The still the tile draws, while the overview shows, shared with its
	/// painter.
	shot:      Drawn,
	/// The icon image the tab wears ([`TabView::wear`]; `None`: the globe).
	worn:      Option<Image>,
	/// The user closed the security key note for the page shown.
	key_shut:  bool,
	/// The user closed the media note for the page shown.
	hint_shut: bool,
	/// Ends of the page's web process in a row ([`RETRIES`]).
	crashes:   usize,
	/// The pending reload after the page's web process ended.
	retry:     Option<TimerId>,
	/// When the page last finished loading (document time).
	up_since:  Option<f64>,
	/// The kept still of the page's address standing in for it until its
	/// first frame ([`PageStills`]).
	preview:   Option<Preview>,
	/// What `.kit-web-snap` draws of `preview`, shared with the painter.
	drawn:     Drawn,
	/// Previews begun, numbering their timers.
	previews:  u64,
	/// The address the page was last sent to (before any redirect).
	asked:     String,
	/// Where the first load since then ended up.
	arrived:   Option<String>,
	/// The page's vertical scroll offset as last reported (CSS px).
	scroll_y:  f64,
	/// Loads finished and addresses sent, numbering the capture timers.
	loads:     u64,
}

/// What the profile button wears for the shown page's store.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Face {
	/// The shared store ([`WebProfile::Default`]): a guest.
	Guest,
	/// A private page ([`WebProfile::Private`]): a mask.
	Private,
	/// A store of its own: its name's first letter on the name's color.
	Letter(String),
}

/// A tab pressed in the strip ([`press_tab`]), dragged along it once the
/// press moves far enough ([`drag_tab`]).
#[derive(Clone, Copy, Debug)]
struct Drag {
	/// The tab's key.
	key:  u64,
	/// The press.
	arm:  Arm,
	/// The pointer's distance from the tab's left edge as pressed (window
	/// px).
	grab: f32,
	/// The destination strip's gap indicator, if outside this strip.
	mark: Option<NodeId>,
}

/// A kept still standing in for a page until its first frame
/// ([`TabView::recall`]): the native view keeps out of sight meanwhile,
/// since it shows another page's frame (a new one, its empty document's).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Preview {
	/// The image.
	key: ImageKey,
	/// Its number ([`TabView::previews`]).
	n:   u64,
}

impl BrowserView {
	/// Mounts a browser view showing `tabs` under `parent`, keeping it on
	/// its root ([`Browser`]).
	///
	/// DOM: `<div class="kit-web">` (`.tabbed` with two tabs or more), then
	/// the tab strip `.kit-web-tabs` (`role="tablist"`, `hidden` with one
	/// tab) holding a `.kit-web-tab` per tab (`role="tab"`; `.on` shown,
	/// `.loading` while its page loads, `.drag` while dragged: icon
	/// `.kit-web-tab-ic`, title `.kit-web-tab-t`, close
	/// `button.kit-web-tab-x`) and the new tab button `button.kit-web-new`.
	/// Then `<div class="kit-web-bar" role="toolbar">`: back, forward, reload
	/// and a new tab (`button.icon-btn.kit-web-btn`, also `.kit-web-back`,
	/// `.kit-web-forward`, `.kit-web-reload` and `.kit-web-add`, which the
	/// strip's + stands for while the strip shows) in `.kit-web-nav`, the
	/// address field (`input.kit-web-url`) with its predicted searches' list
	/// (`.pop.kit-web-sugg`, `.mi` rows, `.sel` highlighted) in
	/// `.kit-web-addr`, where the pages load from (`.kit-web-via`: icon,
	/// `.kit-web-via-t` label; `hidden` until [`Self::show_route`] names
	/// it), the profile button (`button.kit-web-chip`, wearing the store's
	/// face in `.kit-web-chip-face`: `.guest`, `.private` or `.letter`;
	/// `hidden` until [`Self::show_profile`] names it) and open in the
	/// default browser `</div>`.
	/// Between the toolbar and the pages, `.kit-web-key` (`role="status"`,
	/// `hidden` unless the shown [`Page::security_key`]) says the page asked
	/// for a security key the engine refused, with `button.kit-web-key-open`
	/// (open in the default browser) and `button.kit-web-key-x` (close).
	/// Under it, `.kit-web-media` (`role="status"`, `hidden` unless the
	/// shown [`Page::media_hint`]) says what to do about audio or video the
	/// engine cannot load (`.kit-web-media-t`), with
	/// `button.kit-web-media-open` and `button.kit-web-media-x` alike.
	/// Then `<div class="kit-web-pages">` holds each tab's page area,
	/// `.kit-web-page` (the web view's element; `hidden` but the shown
	/// tab's) holding the card (`.kit-web-card`: icon, `.kit-web-t` title,
	/// `.kit-web-u` address, `.kit-web-note`) and `.kit-web-snap` (where a
	/// still of the page draws); after it the loading bar `.kit-web-prog`
	/// along the toolbar's foot (`.on` while the shown page loads). Last, the
	/// tab overview `.kit-web-grid` (`hidden` until
	/// [`Self::show_overview`]; `.overview` on the root meanwhile): its
	/// tiles in `.kit-web-tiles`, a `.kit-web-shot` per tab (`.on` shown,
	/// `.shot` while it draws a kept still): `.kit-web-shot-pic` holding
	/// the site (`.kit-web-shot-u`), the still (`.kit-web-shot-img`) and
	/// close (`button.kit-web-shot-x`), then the title `.kit-web-shot-t`;
	/// under them `.kit-web-grid-bar`: a new tab (`button.kit-web-grid-new`),
	/// the count (`.kit-web-grid-n`) and Done (`button.kit-web-grid-done`).
	/// `.failed` on the root after the shown page failed, `.frozen` while
	/// frozen.
	pub fn mount(ui: &mut Document, parent: NodeId, tabs: Tabs) -> Browser {
		let close = stencil_i18n::tr!("action.close");
		let open_default = stencil_i18n::tr!("browser.open_default");
		let new_label = stencil_i18n::tr!("browser.new_tab");
		let root = ui.create(Tag::Div);
		ui.append(parent, root);
		let mut strip = NodeId::default();
		let mut strip_add = NodeId::default();
		let mut bar = NodeId::default();
		let mut nav = NodeId::default();
		let mut addr = NodeId::default();
		let mut via = NodeId::default();
		let mut via_ic = NodeId::default();
		let mut via_text = NodeId::default();
		let mut chip = NodeId::default();
		let mut face = NodeId::default();
		let mut switch = NodeId::default();
		let mut outside = NodeId::default();
		let mut key = NodeId::default();
		let mut key_ic = NodeId::default();
		let mut key_open = NodeId::default();
		let mut key_x = NodeId::default();
		let mut media = NodeId::default();
		let mut media_ic = NodeId::default();
		let mut hint = NodeId::default();
		let mut media_open = NodeId::default();
		let mut media_x = NodeId::default();
		let mut pages = NodeId::default();
		let mut loading = NodeId::default();
		let mut grid = NodeId::default();
		let mut tiles = NodeId::default();
		let mut grid_new = NodeId::default();
		let mut count = NodeId::default();
		let mut grid_done = NodeId::default();
		ui!(patch ui, root =>
			<div class="kit-web">
				<div ref={&mut strip} class="kit-web-tabs" part="tabs" role="tablist" aria-label={stencil_i18n::tr!("browser.tabs")} hidden>
					<button ref={&mut strip_add} class="kit-web-new" aria-label={new_label.clone()} title={new_label.clone()}/>
				</div>
				<div ref={&mut bar} class="kit-web-bar" part="toolbar" role="toolbar" aria-label={stencil_i18n::tr!("browser.toolbar")}>
					<div ref={&mut nav} class="kit-web-nav"/>
					<div ref={&mut addr} class="kit-web-addr" part="address"/>
					<span ref={&mut via} class="kit-web-via" role="note" hidden>
						<span ref={&mut via_ic} class="kit-web-via-ic" aria-hidden="true"/>
						<span ref={&mut via_text} class="kit-web-via-t"/>
					</span>
					<button ref={&mut chip} class="kit-web-chip" aria-haspopup="menu" hidden>
						<span ref={&mut face} class="kit-web-chip-face" aria-hidden="true"/>
					</button>
					<div ref={&mut switch} class="kit-web-view"/>
					<div ref={&mut outside}/>
				</div>
				<div ref={&mut key} class="kit-web-key" role="status" hidden>
					<span ref={&mut key_ic} class="kit-web-key-ic" aria-hidden="true"/>
					<span class="kit-web-key-t">
						{stencil_i18n::tr!("browser.security_key")}
					</span>
					<button ref={&mut key_open} class="kit-web-key-open">
						{open_default.as_ref()}
					</button>
					<button ref={&mut key_x} class="icon-btn kit-web-btn kit-web-key-x"
						aria-label={close.clone()} title={close.clone()}/>
				</div>
				<div ref={&mut media} class="kit-web-media" role="status" hidden>
					<span ref={&mut media_ic} class="kit-web-media-ic" aria-hidden="true"/>
					<span ref={&mut hint} class="kit-web-media-t"/>
					<button ref={&mut media_open} class="kit-web-media-open">
						{open_default.as_ref()}
					</button>
					<button ref={&mut media_x} class="icon-btn kit-web-btn kit-web-media-x"
						aria-label={close.clone()} title={close}/>
				</div>
				<div ref={&mut pages} class="kit-web-pages" part="pages"/>
				<div ref={&mut loading} class="kit-web-prog"/>
				<div ref={&mut grid} class="kit-web-grid" role="dialog" aria-label={stencil_i18n::tr!("browser.tabs")} hidden>
					<div ref={&mut tiles} class="kit-web-tiles" role="list"/>
					<div class="kit-web-grid-bar">
						<button ref={&mut grid_new} class="kit-web-grid-new" aria-label={new_label.clone()} title={new_label.clone()}/>
						<span ref={&mut count} class="kit-web-grid-n"/>
						<button ref={&mut grid_done} class="kit-web-grid-done" aria-label={stencil_i18n::tr!("action.done")} title={stencil_i18n::tr!("action.done")}/>
					</div>
				</div>
			</div>
		);
		for (icon, node) in [
			(Icon::Plus, strip_add),
			(Icon::Server, via_ic),
			(Icon::Key, key_ic),
			(Icon::X, key_x),
			(Icon::Play, media_ic),
			(Icon::X, media_x),
			(Icon::Plus, grid_new),
			(Icon::Check, grid_done),
		] {
			IconHandle::mount(icon, ui, node);
		}
		let back = IconButton::default()
			.icon(Icon::ArrowLeft)
			.label(stencil_i18n::tr!("navigation.back"))
			.mount_in(ui, nav);
		let forward = IconButton::default()
			.icon(Icon::ArrowRight)
			.label(stencil_i18n::tr!("navigation.forward"))
			.mount_in(ui, nav);
		let reload = IconButton::default()
			.icon(Icon::Refresh)
			.label(stencil_i18n::tr!("browser.reload"))
			.mount_in(ui, nav);
		let add = IconButton::default()
			.icon(Icon::Plus)
			.label(new_label)
			.mount_in(ui, nav);
		let outside_btn = IconButton::default()
			.icon(Icon::Open)
			.label(stencil_i18n::tr!("browser.open_external"))
			.mount_in(ui, outside);
		for button in [back, forward, reload, add, outside_btn] {
			ui.add_class(button, "kit-web-btn");
		}
		// The view's buttons keep their presses from what lies under them.
		for button in [
			back,
			forward,
			reload,
			add,
			outside_btn,
			strip_add,
			chip,
			key_open,
			key_x,
			media_open,
			media_x,
			grid_new,
			grid_done,
		] {
			ui.on_event(button, EventKind::PointerDown, |_, ev| ev.stop());
		}
		ui.add_class(back, "kit-web-back");
		ui.add_class(forward, "kit-web-forward");
		ui.add_class(reload, "kit-web-reload");
		ui.add_class(add, "kit-web-add");
		ui.on_event(back, EventKind::Click, move |doc, _| go(doc, root, Some(WebNav::Back)));
		ui.on_event(forward, EventKind::Click, move |doc, _| go(doc, root, Some(WebNav::Forward)));
		ui.on_event(reload, EventKind::Click, move |doc, _| go(doc, root, None));
		for button in [add, strip_add, grid_new] {
			ui.on_event(button, EventKind::Click, move |doc, _| new_tab(doc, root));
		}
		for button in [outside_btn, key_open, media_open] {
			ui.on_event(button, EventKind::Click, move |doc, _| open_outside(doc, root));
		}
		ui.on_event(chip, EventKind::Click, move |doc, _| profile_menu(doc, root));
		ui.on_event(key_x, EventKind::Click, move |doc, _| shut_key(doc, root));
		ui.on_event(media_x, EventKind::Click, move |doc, _| shut_media(doc, root));
		ui.on_event(grid_done, EventKind::Click, move |doc, _| overview(doc, root, false));
		ui.on_event(strip, EventKind::DblClick, move |doc, ev| strip_click(doc, root, ev));
		ui.on_event(strip, EventKind::PointerMove, move |doc, ev| drag_tab(doc, root, ev));
		ui.on_event(strip, EventKind::PointerUp, move |doc, ev| drop_tab(doc, root, Some(&*ev)));
		ui.on_event(strip, EventKind::PointerCancel, move |doc, _| drop_tab(doc, root, None));
		// The field and list present as everywhere; the view decides what
		// their input, keys and choices do.
		let field = TextField::<()>::default()
			.label(stencil_i18n::tr!("browser.address"))
			.placeholder(stencil_i18n::tr!("browser.address_prompt"))
			.render(ui, addr);
		ui.add_class(field.root, "kit-web-field");
		ui.add_class(field.input, "kit-web-url");
		ui.set_attr(field.input, "role", "combobox");
		ui.set_attr(field.input, "aria-autocomplete", "list");
		ui.on_event(field.input, EventKind::Input, move |doc, _| typed(doc, root));
		ui.on_event(field.input, EventKind::Blur, move |doc, _| unlist(doc, root));
		ui.on_event(field.input, EventKind::KeyDown, move |doc, ev| field_key(doc, root, ev));
		let list = Listbox::new(Vec::new())
			.class("kit-web-sugg")
			.row_class("mi")
			.initial_selection(false)
			.keep_focus(true)
			.input(field.input)
			.empty(|_, _| {})
			.mount(ui, addr);
		ui.receive_action::<ListboxAction>(root, predicted_action);
		ui.add_class(list.root, "pop");
		ui.on_event(list.root, EventKind::PointerDown, |_, ev| ev.stop());
		ui.set_attr(list.root, "aria-label", stencil_i18n::tr!("browser.predictions"));
		ui.set_attr(list.root, "hidden", true);
		ui.set_attr(field.input, "aria-expanded", "false");
		ui.set_state(root, list);
		let mut view = Self {
			root,
			strip,
			strip_add,
			bar,
			back,
			forward,
			reload,
			field: field.input,
			chip,
			face,
			store: None,
			worn: None,
			via,
			via_text,
			route: None,
			pages,
			loading,
			grid,
			tiles,
			count,
			overview: false,
			key,
			media,
			hint,
			list: list.root,
			typed: String::new(),
			predicted: Vec::new(),
			frozen: false,
			pinch_to_page: false,
			fingers: false,
			tabs,
			views: Vec::new(),
			drag: None,
			transfers: false,
			icons: HashMap::default(),
			fetching: HashSet::default(),
		};
		ui.set_native_hole(view.list, true);
		ui.set_native_decor(view.loading, true);
		// Captured: the toolbar's buttons keep their presses from bubbling.
		ui.on_capture_event(root, EventKind::PointerDown, move |doc, ev| side_button(doc, root, ev));
		// Bubbling, before the window's own swipes see it.
		ui.on_event(root, EventKind::Swipe, move |doc, ev| swipe(doc, root, ev));
		let tabs = view.tabs.clone();
		view.render(ui, &tabs);
		let browser =
			Browser { root, field: view.field, toolbar: view.bar, view: switch, area: view.pages };
		ui.set_state(root, Box::new(view));
		ui.attach_component::<Self>(root, ());
		browser
	}

	/// `.kit-web`, the view's root.
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// The toolbar, where hosts may append controls of their own.
	pub const fn toolbar(&self) -> NodeId {
		self.bar
	}

	/// The address field.
	pub const fn field(&self) -> NodeId {
		self.field
	}

	/// The tabs shown.
	pub const fn tabs(&self) -> &Tabs {
		&self.tabs
	}

	/// The shown tab's page area: the element its web view fills (for
	/// [`Document::set_web_hidden`](stencil_webview::WebDocument::set_web_hidden)
	/// and [`Document::web_focus`](stencil_webview::WebDocument::web_focus)).
	pub fn page(&self) -> NodeId {
		self.shown_tab().el
	}

	/// `.kit-web-pages`, holding the tabs' page areas: where hosts listen
	/// for gestures over whichever page shows.
	pub const fn area(&self) -> NodeId {
		self.pages
	}

	/// Every tab's key and page area, in order: for what hosts set on each
	/// web view (its page zoom, keyboard focus, the addresses it reaches).
	pub fn pages(&self) -> impl Iterator<Item = (u64, NodeId)> + '_ {
		self.views.iter().map(|t| (t.key, t.el))
	}

	/// What the view keeps of the shown tab.
	fn shown_tab(&self) -> &TabView {
		&self.views[self.tabs.shown_index()]
	}

	/// What the view keeps of the shown tab, mutably.
	fn shown_tab_mut(&mut self) -> &mut TabView {
		let at = self.tabs.shown_index();
		&mut self.views[at]
	}

	/// Shows `tabs`: the strip, each tab's page area and web view (a new
	/// address loads, drawing its kept still meanwhile, [`PageStills`]; a
	/// tab no longer there goes with its web view), the toolbar and the
	/// loading bar of the shown one. Does nothing when they are shown.
	pub fn show(&mut self, ui: &mut Document, tabs: &Tabs) {
		if self.tabs != *tabs {
			let old = std::mem::replace(&mut self.tabs, tabs.clone());
			self.render(ui, &old);
		}
	}

	/// Lets tabs move between this view and other views that allow it
	/// (hosts showing two side by side): a tab dragged off the strip
	/// onto another's strip, or onto the toolbar of one showing a single
	/// page, goes there ([`BrowserAction::Transfer`]).
	pub const fn allow_transfers(&mut self, on: bool) {
		self.transfers = on;
	}

	/// Shows the profile button for the store the pages keep their data in,
	/// which the host names `label` ("Shared", a profile's name), titled
	/// "Website data: `label`": a guest for the shared store, a mask for a
	/// private page, else `label`'s first letter on its color. `None` hides
	/// it (the default, for hosts without stores). A press asks the host for
	/// its menu ([`BrowserAction::ProfileMenu`]). Does nothing when it says
	/// that already.
	pub fn show_profile(&mut self, ui: &mut Document, label: Option<&str>) {
		if self.store.as_deref() == label {
			return;
		}
		ui.set_attr(self.chip, "hidden", label.is_none());
		if let Some(label) = label {
			let title = stencil_i18n::tr!("browser.website_data", label = label);
			ui.set_attr(self.chip, "title", title.clone());
			ui.set_attr(self.chip, "aria-label", title);
		}
		self.store = label.map(str::to_owned);
		self.render_face(ui);
	}

	/// Loads the pages through `route`'s proxy and says where they load
	/// from: `Some((via, proxy))` shows `.kit-web-via` in the toolbar
	/// labeled `via` (the host the pages load from), titled "Loads from
	/// `via`"; `None` (the default) loads them directly and hides that.
	/// Another proxy makes the web views again, loading their addresses
	/// afresh. Does nothing when it says that already.
	pub fn show_route(&mut self, ui: &mut Document, route: Option<(&str, &WebProxy)>) {
		let same = match (&self.route, route) {
			(None, None) => true,
			(Some((was, kept)), Some((via, proxy))) => was == via && kept == proxy,
			_ => false,
		};
		if same {
			return;
		}
		for tab in &self.views {
			ui.set_web_proxy(tab.el, route.map(|(_, proxy)| proxy));
		}
		ui.set_attr(self.via, "hidden", route.is_none());
		if let Some((via, _)) = route {
			set_text(ui, self.via_text, via);
			let title = stencil_i18n::tr!("browser.loads_from", via = via);
			ui.set_attr(self.via, "title", title.clone());
			ui.set_attr(self.via, "aria-label", title);
		}
		self.route = route.map(|(via, proxy)| (via.to_owned(), proxy.clone()));
	}

	/// Asks for a still of the shown page ahead of a [`Self::freeze`] (on
	/// press, before a drag threshold), so the motion starts on the page.
	/// Nothing while frozen.
	pub fn prepare(&self, ui: &mut Document) {
		if !self.frozen {
			ui.web_snapshot(self.page());
		}
	}

	/// Sends trackpad pinches over the pages to the web page itself instead
	/// of bubbling them up to the host view
	/// ([`Document::set_web_pinch_to_page`](stencil_webview::WebDocument::set_web_pinch_to_page)).
	pub fn set_pinch_to_page(&mut self, ui: &mut Document, pinch_to_page: bool) {
		if self.pinch_to_page == pinch_to_page {
			return;
		}
		self.pinch_to_page = pinch_to_page;
		for tab in &self.views {
			ui.set_web_pinch_to_page(tab.el, pinch_to_page);
		}
	}

	/// Shows a still of the shown page instead of its native view, for
	/// motion it cannot follow (scaling, cropping): the native views stay
	/// live where they were, out of sight and taking no input, from the
	/// next frame; the page area draws the latest still
	/// ([`Self::prepare`]'s), or the card until one arrives (one is asked
	/// for when there is none). Does nothing while frozen.
	pub fn freeze(&mut self, ui: &mut Document) {
		if self.frozen {
			return;
		}
		self.frozen = true;
		for tab in &self.views {
			ui.set_web_frozen(tab.el, true);
		}
		let shown = self.shown_tab();
		if ui.web_slot(shown.el).is_some_and(|s| s.still.is_none()) {
			ui.web_snapshot(shown.el);
		}
		ui.add_class(self.root, "frozen");
		ui.mark_paint(shown.snap);
	}

	/// Shows the native views again (in the next frame, unless something
	/// painting over a page keeps it covered) and drops the stills the
	/// frame after, once the pages show. Does nothing unless frozen.
	pub fn thaw(&mut self, ui: &mut Document) {
		if !self.frozen {
			return;
		}
		self.frozen = false;
		ui.remove_class(self.root, "frozen");
		for tab in &self.views {
			tab.settle(ui, false);
		}
	}

	/// Whether the view is frozen ([`Self::freeze`]).
	pub const fn frozen(&self) -> bool {
		self.frozen
	}

	/// Gives the address field keyboard focus with its text selected (the
	/// app's ⌘L).
	pub fn focus_address(&self, ui: &mut Document) {
		ui.focus(self.field);
		ui.select_input(self.field);
	}

	/// Opens the shown page's Web Inspector: in a window of its own where
	/// the platform has one, else where [`BrowserAction::Inspector`] shows it.
	pub fn inspect(&self, ui: &mut Document) {
		ui.web_inspect(self.page());
	}

	/// Loads the shown page again (the toolbar's reload, the app's ⌘R),
	/// dropping a reload [`TabView::schedule_retry`] still has pending.
	pub fn reload(&mut self, ui: &mut Document) {
		let shown = self.shown_tab_mut();
		if let Some(timer) = shown.retry.take() {
			ui.cancel_timer_for(shown.el, timer);
		}
		ui.web_nav(shown.el, WebNav::Reload);
	}

	/// Closes the predicted searches' list (its rows go as the next list
	/// shows).
	fn close_list(&mut self, ui: &mut Document) {
		if self.predicted.is_empty() {
			return;
		}
		ui.set_attr(self.list, "hidden", true);
		ui.set_attr(self.field, "aria-expanded", "false");
		self.predicted.clear();
	}

	/// Applies what tab `tab`'s page reported to the tabs the view shows,
	/// and shows the result.
	pub fn apply(&mut self, ui: &mut Document, tab: u64, event: &WebEvent) {
		let Some(mut page) = self.tabs.get(tab).cloned() else {
			return;
		};
		if !page.apply(event) {
			return;
		}
		let old = self.tabs.clone();
		if let Some(slot) = self.tabs.get_mut(tab) {
			*slot = page;
		}
		self.render(ui, &old);
	}

	/// Points the shown tab's page at `url`, and shows it loading.
	pub fn navigate(&mut self, ui: &mut Document, url: &str) {
		let old = self.tabs.clone();
		self.tabs.shown_mut().navigate(url);
		self.render(ui, &old);
	}

	/// Opens a tab loading `url` right after tab `after` (at the end when
	/// `None`), keeping its data where the shown tab does, and shows it.
	pub fn open(&mut self, ui: &mut Document, url: &str, after: Option<u64>) {
		let old = self.tabs.clone();
		let profile = self.tabs.shown().profile.clone();
		self
			.tabs
			.open(Page { profile, ..Page::new(url.to_owned()) }, after);
		self.render(ui, &old);
	}

	/// Applies what the user did to the tabs the view shows, and shows the
	/// result.
	pub fn edit(&mut self, ui: &mut Document, edit: TabEdit) {
		let old = self.tabs.clone();
		if self.tabs.edit(edit) {
			self.render(ui, &old);
		}
	}

	/// Syncs the strip, the tabs' page areas and web views, the toolbar and
	/// the loading bar with the tabs, which were `old`: a tab no longer
	/// there goes with its web view, a new one mounts, and a page sent
	/// somewhere draws its address's kept still until its first frame.
	fn render(&mut self, ui: &mut Document, old: &Tabs) {
		let tabs = &self.tabs;
		for gone in self.views.extract_if(.., |t| tabs.get(t.key).is_none()) {
			gone.close(ui);
		}
		let fresh: Vec<u64> = self
			.tabs
			.iter()
			.map(|(key, _)| key)
			.filter(|&key| self.views.iter().all(|t| t.key != key))
			.collect();
		for &key in &fresh {
			let mut tab = TabView::mount(ui, self, key);
			if let Some(page) = self.tabs.get(key) {
				tab.render(ui, page, None, self.frozen);
			}
			self.views.push(tab);
		}
		let frozen = self.frozen;
		for tab in &mut self.views {
			if let Some(page) = self.tabs.get(tab.key)
				&& !fresh.contains(&tab.key)
				// An adopted tab already shows its page in the live view.
				&& let Some(previous) = old.get(tab.key)
				&& previous != page
			{
				tab.render(ui, page, Some(previous), frozen);
			}
		}
		self.views.sort_by_key(|t| self.tabs.index(t.key));
		// The strip lists them in order.
		let (strip, add) = (self.strip, self.strip_add);
		let ordered = ui
			.children(strip)
			.iter()
			.copied()
			.filter(|&node| node != add)
			.eq(self.views.iter().map(|t| t.head));
		if !ordered {
			for tab in &self.views {
				ui.insert_before(strip, tab.head, Some(add));
			}
		}
		let tiled = ui
			.children(self.tiles)
			.iter()
			.copied()
			.eq(self.views.iter().map(|t| t.tile));
		if !tiled {
			for tab in &self.views {
				ui.append(self.tiles, tab.tile);
			}
		}
		let shown = self.tabs.shown_key();
		for tab in &self.views {
			let on = tab.key == shown;
			// The overview covers every page: their web views go meanwhile.
			ui.set_attr(tab.el, "hidden", !on || self.overview);
			ui.toggle_class(tab.head, "on", on);
			ui.toggle_class(tab.tile, "on", on);
			ui.set_attr(tab.head, "aria-selected", if on { "true" } else { "false" });
		}
		for &key in &fresh {
			if self.overview
				&& let (Some(tab), Some(page)) = (self.view_of(key), self.tabs.get(key))
			{
				tab.shoot(ui, page);
			}
		}
		self.prune_icons();
		self.wear_icons(ui);
		let count = stencil_i18n::tr!("browser.tab_count", count = self.tabs.len());
		set_text(ui, self.count, &count);
		let tabbed = self.tabs.len() > 1;
		ui.set_attr(strip, "hidden", !tabbed);
		ui.toggle_class(self.root, "tabbed", tabbed);
		if old.shown_key() != shown {
			// The address field shows the address of the tab shown now.
			if ui.focused() == Some(self.field) {
				ui.blur();
			}
			self.typed.clear();
			self.close_list(ui);
			if frozen {
				ui.mark_paint(self.shown_tab().snap);
			}
		}
		self.render_bar(ui);
	}

	/// Syncs the toolbar, the notes, the loading bar and the profile button
	/// with the shown tab.
	fn render_bar(&mut self, ui: &mut Document) {
		let (page, tab) = (self.tabs.shown(), self.shown_tab());
		ui.sync_input_value(self.field, tab.key, &page.url);
		ui.set_attr(self.back, "disabled", !page.back);
		ui.set_attr(self.forward, "disabled", !page.forward);
		let reload = if page.loading.is_some() {
			IconButton::default()
				.icon(Icon::Stop)
				.label(stencil_i18n::tr!("browser.stop"))
		} else {
			IconButton::default()
				.icon(Icon::Refresh)
				.label(stencil_i18n::tr!("browser.reload"))
		};
		ui.patch_component::<IconButton>(self.reload, reload);
		ui.set_attr(self.key, "hidden", !page.security_key || tab.key_shut);
		set_text(ui, self.hint, page.media_hint.as_deref().unwrap_or_default());
		ui.set_attr(self.media, "hidden", page.media_hint.is_none() || tab.hint_shut);
		ui.toggle_class(self.root, "failed", page.error.is_some());
		ui.toggle_class(self.loading, "on", page.loading.is_some());
		let width = page
			.loading
			.map_or_default(|p| (p * 100.0).clamp(8.0, 100.0));
		ui.style(self.loading).set(P::Width, Length::Percent(width));
		self.render_face(ui);
	}

	/// Dresses the profile button in the shown page's store's face
	/// ([`Self::show_profile`]).
	fn render_face(&mut self, ui: &mut Document) {
		let Some(label) = self.store.as_deref() else {
			return;
		};
		let face = match &self.tabs.shown().profile {
			WebProfile::Default => Face::Guest,
			WebProfile::Private => Face::Private,
			WebProfile::Named(_) => Face::Letter(label.to_owned()),
		};
		if self.worn.as_ref() == Some(&face) {
			return;
		}
		ui.style(self.face).clear(P::Background);
		match &face {
			Face::Guest => {
				ui.reconcile_children(
					self.face,
					std::iter::once((self.face, 0u8, ())),
					|doc, parent, _, _| IconHandle::mount(Icon::User, doc, parent).root,
					|_, _, _, _| {},
				);
			},
			Face::Private => {
				ui.reconcile_children(
					self.face,
					std::iter::once((self.face, 1u8, ())),
					|doc, parent, _, _| IconHandle::mount(Icon::EyeOff, doc, parent).root,
					|_, _, _, _| {},
				);
			},
			Face::Letter(name) => {
				let letter: String = name.chars().take(1).flat_map(char::to_uppercase).collect();
				ui.reconcile_children(
					self.face,
					std::iter::once((self.face, 2u8, letter)),
					|doc, parent, _, letter| doc.append_text(parent, letter),
					|doc, node, _, letter| doc.set_text(node, letter),
				);
				ui.style(self.face)
					.set(P::BackgroundImage, avatar_background(name));
			},
		}
		ui.toggle_class(self.chip, "guest", face == Face::Guest);
		ui.toggle_class(self.chip, "private", face == Face::Private);
		ui.toggle_class(self.chip, "letter", matches!(face, Face::Letter(_)));
		self.worn = Some(face);
	}

	/// Keeps a still of the shown page as it shows now with the host's
	/// [`PageStills`], when it is worth keeping (loaded, at its top, no
	/// private page): for a view about to go (its block closing), taken as
	/// the window next syncs its web views, should the page still be there.
	pub fn keep_still(&self, ui: &mut Document) {
		self.shown_tab().leave(ui, self.tabs.shown());
	}

	/// Shows the tab overview (`open`), as Safari's on iPhone: a grid over
	/// the view of a tile per tab (its page's kept still, [`PageStills`],
	/// else its site, its title under it, a close button), the shown one
	/// marked, over a bar with a new tab button, the tab count and Done.
	/// A tile's press shows its tab and closes the overview. The web views
	/// go while it shows. Does nothing when it shows (or hides) already.
	pub fn show_overview(&mut self, ui: &mut Document, open: bool) {
		if self.overview == open {
			return;
		}
		if open {
			// Kept as the shown page looks now, for the next overview.
			self.shown_tab().leave(ui, self.tabs.shown());
			if ui.focused() == Some(self.field) {
				ui.blur();
			}
		}
		self.overview = open;
		ui.set_attr(self.grid, "hidden", !open);
		ui.toggle_class(self.root, "overview", open);
		let shown = self.tabs.shown_key();
		for tab in &self.views {
			ui.set_attr(tab.el, "hidden", open || tab.key != shown);
			match self.tabs.get(tab.key).filter(|_| open) {
				Some(page) => tab.shoot(ui, page),
				None => tab.unshoot(ui),
			}
		}
	}

	/// Whether the tab overview shows ([`Self::show_overview`]).
	pub const fn overview(&self) -> bool {
		self.overview
	}

	/// Shows `image` (an address the document loads: a `data:` image) as icon
	/// address `url`'s ([`BrowserAction::FetchIcon`]) on every tab whose page
	/// names it, in its strip tab, its tile and its page area's card; `None`:
	/// it could not load, and they keep their globe.
	pub fn show_icon(&mut self, ui: &mut Document, url: &str, image: Option<&str>) {
		self.fetching.remove(url);
		if !self.tabs.iter().any(|(_, page)| page.icon == url) {
			return;
		}
		self
			.icons
			.insert(url.to_owned(), image.unwrap_or_default().to_owned());
		self.wear_icons(ui);
	}

	/// Drops retained icon data URLs and pending-fetch markers for addresses no
	/// live tab in this view currently references.
	pub fn prune_icons(&mut self) {
		self
			.icons
			.retain(|url, _| self.tabs.iter().any(|(_, page)| page.icon == *url));
		self
			.fetching
			.retain(|url| self.tabs.iter().any(|(_, page)| page.icon == *url));
	}

	/// Releases retained icon data URLs of non-shown tabs on memory pressure.
	pub fn shed_icons(&mut self, ui: &mut Document) {
		let shown = self.tabs.shown().icon.clone();
		self.icons.retain(|url, _| *url == shown);
		self.fetching.retain(|url| *url == shown);
		self.wear_icons(ui);
	}

	/// The image of `page`'s icon, once there is one: a `data:` image as is,
	/// else the one the host loaded.
	fn icon_of<'a>(&'a self, page: &'a Page) -> Option<&'a str> {
		if page.icon.starts_with("data:image/") {
			return Some(&page.icon);
		}
		self
			.icons
			.get(&page.icon)
			.map(String::as_str)
			.filter(|image| !image.is_empty())
	}

	/// Has every tab wear its page's icon ([`TabView::wear`]).
	fn wear_icons(&mut self, ui: &mut Document) {
		for at in 0..self.views.len() {
			let image = self
				.tabs
				.get(self.views[at].key)
				.and_then(|page| self.icon_of(page))
				.map(|src| Image::Url(src.into()));
			self.views[at].wear(ui, image);
		}
	}

	/// What the view keeps of tab `key`, if it is open.
	fn view_of(&self, key: u64) -> Option<&TabView> {
		self.views.iter().find(|t| t.key == key)
	}
}

impl TabView {
	/// Mounts tab `key` of `view`: its page area (hidden until it shows,
	/// loading through the view's route and frozen with it) and its tab in
	/// the strip.
	fn mount(ui: &mut Document, view: &BrowserView, key: u64) -> Self {
		let root = view.root;
		let close = stencil_i18n::tr!("browser.close_tab");
		let p_root = ui.create(Tag::Div);
		ui.append(view.pages, p_root);
		let mut p_icon = NodeId::default();
		let mut p_title = NodeId::default();
		let mut p_address = NodeId::default();
		let mut p_note = NodeId::default();
		let mut p_snap = NodeId::default();
		ui!(patch ui, p_root =>
			<div class="kit-web-page" hidden>
				<div class="kit-web-card">
					<span ref={&mut p_icon} class="kit-web-ic"/>
					<div ref={&mut p_title} class="kit-web-t"/>
					<div ref={&mut p_address} class="kit-web-u"/>
					<div ref={&mut p_note} class="kit-web-note"/>
				</div>
				<div ref={&mut p_snap} class="kit-web-snap" aria-hidden="true"/>
			</div>
		);
		IconHandle::mount(Icon::Globe, ui, p_icon);
		ui.set_state(p_root, TabOwner(root, key));
		ui.on_event(p_root, EventKind::Native, move |doc, ev| {
			let TabOwner(root, key) = owner(doc, p_root);
			reported(doc, root, key, ev);
		});
		let h_root = ui.create(Tag::Div);
		ui.insert_before(view.strip, h_root, Some(view.strip_add));
		let mut h_icon = NodeId::default();
		let mut h_label = NodeId::default();
		let mut h_x = NodeId::default();
		ui!(patch ui, h_root =>
			<div class="kit-web-tab" role="tab" aria-selected="false">
				<span ref={&mut h_icon} class="kit-web-tab-ic" aria-hidden="true"/>
				<span ref={&mut h_label} class="kit-web-tab-t"/>
				<button ref={&mut h_x} class="kit-web-tab-x" aria-label={close.clone()} title={close.clone()}/>
			</div>
		);
		IconHandle::mount(Icon::Globe, ui, h_icon);
		IconHandle::mount(Icon::X, ui, h_x);
		ui.on_event(h_root, EventKind::PointerDown, move |doc, ev| {
			let TabOwner(root, key) = owner(doc, p_root);
			press_tab(doc, root, key, ev);
		});
		ui.on_event(h_x, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(h_x, EventKind::Click, move |doc, _| {
			let TabOwner(root, key) = owner(doc, p_root);
			edit_tabs(doc, root, TabEdit::Close(key));
		});
		let t_root = ui.create(Tag::Div);
		ui.append(view.tiles, t_root);
		let mut t_icon = NodeId::default();
		let mut t_host = NodeId::default();
		let mut t_pic = NodeId::default();
		let mut t_x = NodeId::default();
		let mut t_title = NodeId::default();
		ui!(patch ui, t_root =>
			<div class="kit-web-shot" role="listitem">
				<div class="kit-web-shot-pic">
					<span ref={&mut t_icon} class="kit-web-shot-ic" aria-hidden="true"/>
					<span ref={&mut t_host} class="kit-web-shot-u"/>
					<div ref={&mut t_pic} class="kit-web-shot-img" aria-hidden="true"/>
					<button ref={&mut t_x} class="kit-web-shot-x" aria-label={close.clone()} title={close}/>
				</div>
				<div ref={&mut t_title} class="kit-web-shot-t"/>
			</div>
		);
		IconHandle::mount(Icon::Globe, ui, t_icon);
		IconHandle::mount(Icon::X, ui, t_x);
		ui.on_event(t_root, EventKind::Click, move |doc, _| {
			let TabOwner(root, key) = owner(doc, p_root);
			pick_tile(doc, root, key);
		});
		ui.on_event(t_x, EventKind::PointerDown, |_, ev| ev.stop());
		ui.on_event(t_x, EventKind::Click, move |doc, ev| {
			ev.stop();
			let TabOwner(root, key) = owner(doc, p_root);
			edit_tabs(doc, root, TabEdit::Close(key));
		});
		let drawn = Drawn::default();
		ui.set_painted(p_snap, Still { page: p_root, preview: Rc::clone(&drawn) });
		let shot = Drawn::default();
		ui.set_painted(t_pic, Still { page: t_pic, preview: Rc::clone(&shot) });
		if let Some((_, proxy)) = &view.route {
			ui.set_web_proxy(p_root, Some(proxy));
		}
		if view.frozen {
			ui.set_web_frozen(p_root, true);
		}
		if view.pinch_to_page {
			ui.set_web_pinch_to_page(p_root, true);
		}
		Self {
			key,
			el: p_root,
			title: p_title,
			address: p_address,
			note: p_note,
			snap: p_snap,
			head: h_root,
			label: h_label,
			tile: t_root,
			tile_t: t_title,
			tile_u: t_host,
			tile_pic: t_pic,
			shot,
			worn: None,
			key_shut: false,
			hint_shut: false,
			crashes: 0,
			retry: None,
			up_since: None,
			preview: None,
			drawn,
			previews: 0,
			asked: String::new(),
			arrived: None,
			scroll_y: 0.0,
			loads: 0,
		}
	}

	/// Shows `page` in the tab's page area, web view and strip tab, where it
	/// showed `was` (`None`: a new tab). A page sent somewhere keeps a still
	/// of the page it leaves and draws its new address's kept still until
	/// its first frame.
	fn render(&mut self, ui: &mut Document, page: &Page, was: Option<&Page>, frozen: bool) {
		let sent = was.is_none_or(|was| was.sent != page.sent);
		if let Some(was) = was.filter(|_| sent) {
			// Kept as it last showed, while its frame still does.
			self.leave(ui, was);
		}
		// The store is chosen as the web view is made: set before the address.
		ui.set_web_profile(self.el, &page.profile);
		ui.embed_web(self.el, &page.url);
		let title = heading(page);
		set_text(ui, self.title, &title);
		set_text(ui, self.label, &title);
		set_text(ui, self.tile_t, &title);
		set_text(ui, self.tile_u, &page.site());
		ui.set_attr(self.tile, "aria-label", title.clone());
		ui.set_attr(self.head, "title", title);
		ui.toggle_class(self.head, "loading", page.loading.is_some());
		let address = if page.url.is_empty() {
			stencil_i18n::tr!("browser.blank_help")
		} else {
			std::borrow::Cow::Borrowed(page.url.as_str())
		};
		set_text(ui, self.address, &address);
		let note = match (&page.error, page.loading) {
			(Some(error), _) if self.retry.is_some() => {
				stencil_i18n::tr!("browser.reloading", error = error.as_str())
			},
			(Some(error), _) => error.clone(),
			(None, Some(_)) => stencil_i18n::tr!("browser.loading").into_owned(),
			(None, None) => String::new(),
		};
		set_text(ui, self.note, &note);
		if !page.security_key {
			self.key_shut = false;
		}
		if page.media_hint.is_none() {
			self.hint_shut = false;
		}
		if sent {
			self.recall(ui, page, frozen);
		}
	}

	/// Starts showing `page`, just sent to its address: draws the still
	/// kept of it ([`PageStills`]) in the page area until its first frame
	/// shows there ([`WebEvent::Painted`]; on hosts that never say, until
	/// [`PAINT_WAIT_MS`] after it loaded), at most [`PREVIEW_MS`]. The web
	/// view keeps out of sight meanwhile: it shows another page's frame (a
	/// new one, its empty document's, white).
	fn recall(&mut self, ui: &mut Document, page: &Page, frozen: bool) {
		self.end_preview(ui, frozen);
		self.asked.clone_from(&page.url);
		self.arrived = None;
		self.scroll_y = 0.0;
		self.loads += 1;
		if page.url.is_empty() || page.profile == WebProfile::Private {
			return;
		}
		let Some(image) = stills(ui).and_then(|s| s.recall(&page.url, &page.profile)) else {
			return;
		};
		let size = [image.width, image.height];
		// The page area owns it: it goes with the tab, preview or not.
		let img = ui.add_image_for(self.el, image);
		ui.set_web_frozen(self.el, true);
		self.previews += 1;
		let n = self.previews;
		self.preview = Some(Preview { key: img, n });
		self.drawn.set(Some((img, size)));
		ui.mark_paint(self.snap);
		tracing::debug!(width = size[0], height = size[1], "browser still recalled");
		let el = self.el;
		ui.after_for(el, PREVIEW_MS, move |doc| {
			end_preview(doc, el, n, "outlasted its wait");
		});
	}

	/// Ends the preview ([`Self::recall`]): the page shows instead, from
	/// the next frame, and the still goes the frame after.
	fn end_preview(&mut self, ui: &mut Document, frozen: bool) {
		let Some(preview) = self.preview.take() else {
			return;
		};
		self.settle(ui, frozen);
		let (el, img) = (self.el, preview.key);
		ui.after_for(el, RELEASE_MS, move |doc| {
			let TabOwner(root, key) = owner(doc, el);
			with_tab(doc, root, key, |ui, tab, _, _| {
				if tab.drawn.get().is_some_and(|(drawn, _)| drawn == img) {
					tab.drawn.set(None);
					ui.mark_paint(tab.snap);
				}
			});
			doc.release_image_for(el, img);
		});
	}

	/// Shows the native view again (in the next frame) unless it is still
	/// out of sight for a freeze or a preview, and drops the still the frame
	/// after, once the page shows (a page covered meanwhile keeps it: its
	/// cover draws it).
	fn settle(&self, ui: &mut Document, frozen: bool) {
		if frozen || self.preview.is_some() {
			return;
		}
		ui.set_web_frozen(self.el, false);
		let el = self.el;
		ui.after_for(el, RELEASE_MS, move |doc| {
			let TabOwner(root, key) = owner(doc, el);
			with_tab(doc, root, key, |ui, tab, _, frozen| {
				if !frozen && tab.preview.is_none() && !ui.web_slot(tab.el).is_some_and(|s| s.covered) {
					ui.release_web_still(tab.el);
					ui.mark_paint(tab.snap);
				}
			});
		});
	}

	/// Whether a still of `page`, shown now, is worth keeping
	/// ([`PageStills`]): the host keeps them, the page is no private one, it
	/// loaded without failing, shows at its top and its web view takes
	/// stills.
	fn keepable(&self, ui: &Document, page: &Page) -> bool {
		let shown = ui.rect_now(self.el).raw();
		page.profile != WebProfile::Private
			&& page.loading.is_none()
			&& page.error.is_none()
			&& self.scroll_y < 1.0
			&& shown.w > 0.0
			&& shown.h > 0.0
			&& ui
				.web_slot(self.el)
				.is_some_and(|s| s.stills && !s.hidden && !s.url.is_empty())
			&& stills(ui).is_some()
	}

	/// Keeps a still of `page`, being left for another address, while its
	/// frame still shows.
	fn leave(&self, ui: &mut Document, page: &Page) {
		if self.keepable(ui, page) {
			ui.web_capture(self.el);
		}
	}

	/// The page finished loading at `url`: its still is kept [`CAPTURE_MS`]
	/// later, should it still show then ([`Self::keepable`]).
	fn loaded(&mut self, ui: &mut Document, url: &str) {
		if self.arrived.is_none() {
			self.arrived = Some(url.to_owned());
		}
		let el = self.el;
		// A host that never says the page's first frame shows: it has
		// once it loaded and drew.
		if let Some(Preview { n, .. }) = self.preview {
			ui.after_for(self.el, PAINT_WAIT_MS, move |doc| {
				end_preview(doc, el, n, "ended after the load");
			});
		}
		self.loads += 1;
		if stills(ui).is_none() {
			return;
		}
		let n = self.loads;
		ui.after_for(self.el, CAPTURE_MS, move |doc| {
			let TabOwner(root, key) = owner(doc, el);
			with_tab(doc, root, key, |ui, tab, page, _| {
				if tab.loads == n && tab.keepable(ui, page) {
					ui.web_capture(tab.el);
				}
			});
		});
	}

	/// Reloads the page after its web process ended (a crash, the engine's
	/// host restarting), unless it ended [`RETRIES`] times in a row; a page
	/// that stayed up [`RETRY_RESET_MS`] since it loaded starts the count
	/// again. The card says it reloads meanwhile.
	fn schedule_retry(&mut self, ui: &mut Document) {
		if self
			.up_since
			.take()
			.is_some_and(|at| ui.now - at >= RETRY_RESET_MS)
		{
			self.crashes = 0;
		}
		if let Some(timer) = self.retry.take() {
			ui.cancel_timer_for(self.el, timer);
		}
		let Some(&ms) = RETRIES.get(self.crashes) else {
			return;
		};
		self.crashes += 1;
		let el = self.el;
		self.retry = Some(ui.after_for(el, ms, move |doc| {
			let TabOwner(root, key) = owner(doc, el);
			with_tab(doc, root, key, |ui, tab, _, _| {
				if tab.retry.take().is_some() {
					ui.web_nav(tab.el, WebNav::Reload);
				}
			});
		}));
	}

	/// Takes the tab out of its view: its page area with its web view and
	/// timers (a pending preview's still goes with it), its strip tab and
	/// its tile.
	fn close(self, ui: &mut Document) {
		self.unshoot(ui);
		ui.remove(self.el);
		ui.remove(self.head);
		ui.remove(self.tile);
	}

	/// Has the tile draw the still kept of `page` ([`PageStills`]), if any.
	fn shoot(&self, ui: &mut Document, page: &Page) {
		self.unshoot(ui);
		if page.url.is_empty() || page.profile == WebProfile::Private {
			return;
		}
		let Some(image) = stills(ui).and_then(|s| s.recall(&page.url, &page.profile)) else {
			return;
		};
		let size = [image.width, image.height];
		// The tile owns it: it goes with the tile, shot or not.
		let img = ui.add_image_for(self.tile, image);
		self.shot.set(Some((img, size)));
		ui.toggle_class(self.tile, "shot", true);
		ui.mark_paint(self.tile_pic);
	}

	/// Wears `image` (`None`: the globe) as the tab's icon: in its strip
	/// tab, its tile and its page area's card (`.iconed`, the image in
	/// `--kit-web-icon`).
	fn wear(&mut self, ui: &mut Document, image: Option<Image>) {
		if self.worn == image {
			return;
		}
		let css = image.as_ref().map(Image::to_string);
		for node in [self.head, self.tile, self.el] {
			if let Some(css) = &css {
				ui.style(node).var("--kit-web-icon", css);
			}
			ui.toggle_class(node, "iconed", image.is_some());
		}
		self.worn = image;
	}

	/// Lets go of the still the tile draws.
	fn unshoot(&self, ui: &mut Document) {
		if let Some((img, _)) = self.shot.take() {
			ui.release_image_for(self.tile, img);
			ui.toggle_class(self.tile, "shot", false);
			ui.mark_paint(self.tile_pic);
		}
	}
}

/// What a tab is called: its page's title, else its site.
fn heading(page: &Page) -> String {
	let title = page.title.trim();
	if title.is_empty() {
		page.site()
	} else {
		title.to_owned()
	}
}

/// Draws the kept still standing in for the page until its first frame
/// (`preview`, [`PageStills`]), else the still of `page`'s web view
/// ([`stencil_webview::WebSlot::still`]) while the view is frozen or
/// covered, or a still stands in for it: anchored at the top-left, scaled
/// to cover the box (the page area clips it).
struct Still {
	/// The page area.
	page:    NodeId,
	/// The tab's preview ([`TabView::drawn`]).
	preview: Drawn,
}

/// The still a browser tab draws in its page area, when one: its image and
/// device pixel size, shared between the tab and its painter ([`Still`]).
type Drawn = Rc<Cell<Option<(ImageKey, [u32; 2])>>>;

impl Painted for Still {
	fn ink(
		&self,
		_border_box: stencil_ui::PxRect<stencil_ui::LocalPx>,
	) -> Option<stencil_ui::PxRect<stencil_ui::LocalPx>> {
		// Covering scales the still past the box.
		None
	}

	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let still = self.preview.get().or_else(|| {
			let slot = cx.doc.web_slot(self.page)?;
			slot.still.filter(|_| slot.frozen || slot.stand_in)
		});
		let Some((key, [w, h])) = still else {
			return;
		};
		let Some(image) = cx.image(key) else {
			return;
		};
		let (w, h) = (w as f32, h as f32);
		if w <= 0.0 || h <= 0.0 {
			return;
		}
		let r = cx.content.raw();
		let cover = (r.w / w).max(r.h / h);
		let rect = gfx::Rect::from_origin_size(r.origin(), gfx::Size::new(w * cover, h * cover));
		cx.scene
			.image(rect, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
	}
}

/// Replaces element `node`'s text (no text node while empty).
fn set_text(ui: &mut Document, node: NodeId, text: &str) {
	ui.set_text(node, text);
}

impl RetainedComponent for BrowserView {
	type Action = BrowserAction;
	type Props<'a> = Tabs;
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some((BROWSER_HOST, &BROWSER_SHEET));

	fn mount(doc: &mut Document, parent: NodeId, tabs: Tabs) -> (NodeId, ()) {
		let browser = BrowserView::mount(doc, parent, tabs);
		(browser.root, ())
	}

	fn patch(doc: &mut Document, root: NodeId, _: &mut (), tabs: Tabs) {
		with_view(doc, root, |doc, view| view.show(doc, &tabs));
	}
}

/// The browser view rooted at `root`, if it is still mounted.
fn view_ref(doc: &Document, root: NodeId) -> Option<&BrowserView> {
	doc.state::<Box<BrowserView>>(root).map(|view| &**view)
}

/// Runs `f` on the browser view rooted at `root` with the document; `None`
/// once the view is gone.
fn with_view<R>(
	doc: &mut Document,
	root: NodeId,
	f: impl FnOnce(&mut Document, &mut BrowserView) -> R,
) -> Option<R> {
	let mut view = doc.take_state::<Box<BrowserView>>(root)?;
	let result = f(doc, &mut view);
	if doc.contains(root) {
		doc.set_state(root, view);
	}
	Some(result)
}

/// Runs `f` on tab `key` of the view rooted at `root` with the document,
/// its page and whether the view is frozen; `None` once either is gone.
fn with_tab<R>(
	doc: &mut Document,
	root: NodeId,
	key: u64,
	f: impl FnOnce(&mut Document, &mut TabView, &Page, bool) -> R,
) -> Option<R> {
	with_view(doc, root, |doc, view| {
		let frozen = view.frozen;
		let page = view.tabs.get(key)?;
		let tab = view.views.iter_mut().find(|t| t.key == key)?;
		Some(f(doc, tab, page, frozen))
	})
	.flatten()
}

/// A history button (`nav`), or reload (`None`: stop while loading), on the
/// shown tab.
fn go(doc: &mut Document, root: NodeId, nav: Option<WebNav>) {
	with_view(doc, root, |ui, view| match nav {
		Some(nav) => ui.web_nav(view.page(), nav),
		None if view.tabs.shown().loading.is_some() => ui.web_nav(view.page(), WebNav::Stop),
		None => view.reload(ui),
	});
}

/// A press of a mouse's back or forward side button over the view: the
/// shown page goes back or forward in its history.
fn side_button(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let nav = match ev.button {
		PointerButton::Back => WebNav::Back,
		PointerButton::Forward => WebNav::Forward,
		_ => return,
	};
	ev.prevent();
	ev.stop();
	go(doc, root, Some(nav));
}

/// A swipe over the view. A discrete one sideways (a lone `Ended`: AppKit's
/// `swipeWithEvent:`, which mouse utilities send for the side buttons) moves
/// the shown page through its history instead of reaching the window (which
/// switches tabs with it), the way `WebKit` reads it: a positive `deltaX`,
/// which the platform reports as [`SwipeDirection::Left`], goes back
/// (`WebViewImpl::swipeWithEvent`). It claims the swipe only when the history
/// goes that way. A claimed three-finger swipe passes by: its `Changed` steps
/// come before its end.
fn swipe(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.swipe_kind != SwipeKind::Fingers {
		return;
	}
	let phase = ev.phase;
	let Some(Some(phased)) = with_view(doc, root, |_, view| match phase {
		ScrollPhase::Changed => {
			view.fingers = true;
			None
		},
		ScrollPhase::Ended | ScrollPhase::Canceled => Some(std::mem::take(&mut view.fingers)),
		ScrollPhase::Began | ScrollPhase::None => None,
	}) else {
		return;
	};
	if phased || phase != ScrollPhase::Ended {
		return;
	}
	let Some(page) = view_ref(doc, root).map(|view| view.tabs.shown()) else {
		return;
	};
	let (nav, goes) = match ev.swipe {
		Some(SwipeDirection::Left) => (WebNav::Back, page.back),
		Some(SwipeDirection::Right) => (WebNav::Forward, page.forward),
		_ => return,
	};
	if goes {
		ev.prevent();
	}
	ev.stop();
	go(doc, root, Some(nav));
}

/// The profile button: the host's menu at it ([`BrowserAction::ProfileMenu`]).
fn profile_menu(doc: &mut Document, root: NodeId) {
	if let Some(chip) = view_ref(doc, root).map(|view| view.chip) {
		doc.emit(root, BrowserAction::ProfileMenu(chip));
	}
}

/// The user did `edit` to the view's tabs: the view shows it at once and
/// its host applies it to the pages it keeps ([`BrowserAction::EditTabs`]),
/// showing them back.
fn edit_tabs(doc: &mut Document, root: NodeId, edit: TabEdit) {
	with_view(doc, root, |ui, view| view.edit(ui, edit));
	doc.emit(root, BrowserAction::EditTabs(edit));
}

/// A + button: a blank tab opens at the end and shows (the overview
/// closing), its address field taking the keys.
fn new_tab(doc: &mut Document, root: NodeId) {
	edit_tabs(doc, root, TabEdit::New);
	with_view(doc, root, |ui, view| {
		view.show_overview(ui, false);
		view.focus_address(ui);
	});
}

/// Opens or closes the view's tab overview (`open`; its Done closes it).
fn overview(doc: &mut Document, root: NodeId, open: bool) {
	with_view(doc, root, |ui, view| view.show_overview(ui, open));
}

/// A tile of the overview pressed: its tab shows and the overview closes.
fn pick_tile(doc: &mut Document, root: NodeId, key: u64) {
	edit_tabs(doc, root, TabEdit::Select(key));
	overview(doc, root, false);
}

/// A double click on the strip's free space opens a tab, as in browsers.
fn strip_click(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.target == ev.current {
		ev.stop();
		new_tab(doc, root);
	}
}

/// A press on tab `key` in the strip: the middle button closes it; the
/// primary shows it and may drag it along the strip ([`drag_tab`]).
fn press_tab(doc: &mut Document, root: NodeId, key: u64, ev: &mut Event) {
	match ev.button {
		PointerButton::Auxiliary => {
			ev.prevent();
			ev.stop();
			edit_tabs(doc, root, TabEdit::Close(key));
		},
		PointerButton::Primary => {
			ev.stop();
			edit_tabs(doc, root, TabEdit::Select(key));
			let (x, y) = (ev.x, ev.y);
			with_view(doc, root, |ui, view| {
				let Some(head) = view.views.iter().find(|t| t.key == key).map(|t| t.head) else {
					return;
				};
				let grab = x - ui.rect(head).raw().x;
				let axis = if view.transfers {
					Axis::Both
				} else {
					Axis::Horizontal
				};
				let arm = Arm::new(Vec2::new(x, y), DRAG_PX, axis);
				view.drag = Some(Drag { key, arm, grab, mark: None });
				ui.set_pointer_capture(view.strip);
			});
		},
		_ => {},
	}
}

/// Where a tab dragged out of view `root` lands under the pointer (hit
/// tested: the capture holds the events): another view allowing transfers,
/// the gap in its strip and the strip element after the gap, or, over the
/// toolbar of one showing no strip, its end and that toolbar.
fn destination(doc: &Document, root: NodeId, ev: &Event) -> Option<(NodeId, usize, NodeId)> {
	let hit = doc.hit_test(ev.x, ev.y)?;
	let part = doc
		.closest(hit, ".kit-web-tabs")
		.or_else(|| doc.closest(hit, ".kit-web-bar"))?;
	let to = doc.parent(part).filter(|&node| node != root)?;
	let view = view_ref(doc, to).filter(|view| view.transfers)?;
	if part == view.bar {
		return (view.tabs.len() == 1).then_some((to, 1, view.bar));
	}
	let at = view
		.views
		.iter()
		.position(|tab| {
			let r = doc.rect_now(tab.head).raw();
			ev.x < r.x + r.w / 2.0
		})
		.unwrap_or(view.views.len());
	Some((to, at, view.views.get(at).map_or(view.strip_add, |t| t.head)))
}

/// Marks drop place `node` ([`destination`]): the strip element after the
/// gap makes room, a toolbar lights up.
fn mark_drop(doc: &mut Document, node: NodeId, on: bool) {
	let class = if doc.has_class(node, "kit-web-bar") {
		"drop-into"
	} else {
		"drop-before"
	};
	doc.toggle_class(node, class, on);
}

/// The pointer moving over the view's strip with a tab pressed: past
/// [`DRAG_PX`] the tab follows it along the strip, taking the place of each
/// tab whose middle it passes.
fn drag_tab(doc: &mut Document, root: NodeId, ev: &Event) {
	let x = ev.x;
	let Some(Some((key, at, to, head, width, grab, strip, others))) =
		with_view(doc, root, |ui, view| {
			let drag = view.drag.as_mut()?;
			if !drag.arm.advance(Vec2::new(x, ev.y)) {
				return None;
			}
			if view.transfers {
				let mark = destination(ui, root, ev).map(|(_, _, node)| node);
				if mark != drag.mark {
					if let Some(old) = drag.mark.filter(|&old| ui.contains(old)) {
						mark_drop(ui, old, false);
					}
					if let Some(node) = mark {
						mark_drop(ui, node, true);
					}
					drag.mark = mark;
				}
				if ui.closest(ui.hit_test(ev.x, ev.y)?, ".kit-web-tabs") != Some(view.strip) {
					return None;
				}
			}
			let (key, grab) = (drag.key, drag.grab);
			let at = view.tabs.index(key)?;
			let head = view.views[at].head;
			ui.add_class(head, "drag");
			ui.style(head).clear(P::Transform);
			let width = ui.rect(head).raw().w;
			let middle = x - grab + width / 2.0;
			let to = view
				.views
				.iter()
				.enumerate()
				.filter(|&(i, t)| {
					let r = ui.rect(t.head).raw();
					i != at && r.x + r.w / 2.0 < middle
				})
				.count();
			let others: Vec<NodeId> = if to == at {
				Vec::new()
			} else {
				view
					.views
					.iter()
					.filter(|t| t.key != key)
					.map(|t| t.head)
					.collect()
			};
			Some((key, at, to, head, width, grab, view.strip, others))
		})
	else {
		return;
	};
	if to != at {
		// FLIP: the tabs it passes slide from where they were into the places
		// the next layout gives them.
		let zoom = doc.current_zoom(strip);
		let local =
			move |r: gfx::Rect| gfx::Rect::from_origin_size(r.origin() / zoom, r.size() / zoom);
		let before: Vec<(NodeId, gfx::Rect)> = others
			.into_iter()
			.map(|node| (node, local(doc.rect(node).raw())))
			.collect();
		edit_tabs(doc, root, TabEdit::Move(key, to));
		doc.after_layout(strip, move |doc| {
			let slide = motion::timing(SLIDE_MS, motion::OUT, Fill::Backwards);
			for (node, from) in before {
				if doc.contains(node) {
					let to = local(doc.rect(node).raw());
					motion::flip(doc, node, from, to, 1.0, slide.clone());
				}
			}
		});
	}
	with_view(doc, root, |ui, view| {
		let (Some(first), Some(last)) = (view.views.first(), view.views.last()) else {
			return;
		};
		let (start, end) = (ui.rect(first.head).raw().x, ui.rect(last.head).raw().right());
		let slot = ui.rect(head).raw().x;
		let left = (x - grab).clamp(start, (end - width).max(start));
		let zoom = ui.current_zoom(head);
		ui.style(head)
			.set(P::Transform, Transform::translate_x((left - slot) / zoom));
	});
}

/// The press on a tab of the view's strip ended: a dragged tab settles
/// into its place.
fn drop_tab(doc: &mut Document, root: NodeId, ev: Option<&Event>) {
	let transfer = with_view(doc, root, |ui, view| {
		let drag = view.drag.take()?;
		if let Some(old) = drag.mark.filter(|&old| ui.contains(old)) {
			mark_drop(ui, old, false);
		}
		let tab = view.views.iter().find(|t| t.key == drag.key)?;
		ui.remove_class(tab.head, "drag");
		ui.style(tab.head).clear(P::Transform);
		if !view.transfers || !drag.arm.active() {
			return None;
		}
		let (to, at, _) = destination(ui, root, ev?)?;
		Some(BrowserAction::Transfer { tab: drag.key, to, at })
	});
	if let Some(Some(action)) = transfer {
		doc.emit(root, action);
	}
}

/// The security key note's close button: hidden until the shown page asks
/// again after its next navigation.
fn shut_key(doc: &mut Document, root: NodeId) {
	with_view(doc, root, |ui, view| {
		view.shown_tab_mut().key_shut = true;
		ui.set_attr(view.key, "hidden", true);
	});
}

/// The media note's close button: hidden until the shown page tries again
/// after its next navigation.
fn shut_media(doc: &mut Document, root: NodeId) {
	with_view(doc, root, |ui, view| {
		view.shown_tab_mut().hint_shut = true;
		ui.set_attr(view.media, "hidden", true);
	});
}

/// The open button: the shown page in the default browser, which the host
/// reaches ([`BrowserAction::OpenOutside`]).
fn open_outside(doc: &mut Document, root: NodeId) {
	let Some(url) = view_ref(doc, root)
		.map(|view| view.tabs.shown().url.clone())
		.filter(|url| !url.is_empty())
	else {
		return;
	};
	doc.emit(root, BrowserAction::OpenOutside(url));
}

/// The address field shows what the user typed again.
fn restore_typed(doc: &mut Document, root: NodeId) {
	with_view(doc, root, |ui, view| ui.set_input_value(view.field, &view.typed));
}

/// The address field's keys: ↓↑ move through the predicted searches listed
/// and Esc closes their list (the field shows what was typed again); ↵
/// loads what the field holds, and Esc without a list puts the page's
/// address back ([`leave`]).
fn field_key(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let Some(count) = view_ref(doc, root).map(|view| view.predicted.len()) else {
		return;
	};
	let listed = count > 0;
	let plain = !(ev.mods.primary || ev.mods.secondary || ev.mods.alt);
	let handle = doc.state::<ListboxHandle>(root).copied();
	match ev.key {
		Some(Key::Down | Key::Up) if listed && plain => {
			if let Some(handle) = handle {
				let down = ev.key == Some(Key::Down);
				let pick = match (handle.selected(doc), down) {
					(None, true) => Some(0),
					(None, false) => count.checked_sub(1),
					(Some(i), true) => Some(i + 1).filter(|&next| next < count),
					(Some(i), false) => i.checked_sub(1),
				};
				if pick.is_none() {
					restore_typed(doc, root);
				}
				handle.select(doc, pick, ListboxReveal::Nearest);
			}
		},
		Some(Key::Escape) if listed => {
			if handle.is_some_and(|handle| handle.selected(doc).is_some()) {
				restore_typed(doc, root);
			}
			unlist(doc, root);
		},
		Some(Key::Enter) => leave(doc, root, true),
		Some(Key::Escape) => leave(doc, root, false),
		_ => return,
	}
	ev.prevent();
	ev.stop();
}

/// What the predictions' list emits, kept in the view: a highlighted search
/// shows in the address field, an activated one loads as if typed.
fn predicted_action(doc: &mut Document, root: NodeId, action: &ListboxAction) -> bool {
	match *action {
		ListboxAction::Select(row) => {
			with_view(doc, root, |ui, view| {
				if let Some(query) = view.predicted.get(row) {
					ui.set_input_value(view.field, query);
				}
			});
		},
		ListboxAction::Activate(row, _) => choose(doc, root, row),
	}
	true
}

/// Where the view's address field sends what is typed: the policy provided
/// at or above it ([`BrowserPolicy`]), else none.
fn policy(doc: &Document, root: NodeId) -> BrowserPolicy {
	doc.context::<BrowserPolicy>(root)
		.copied()
		.unwrap_or_default()
}

/// The address field's text changed as the user typed: the predictions
/// listed that still start with it stay until the host's arrive
/// ([`BrowserAction::Predict`], [`Browser::predicted`]); text that does not
/// go out lists none.
fn typed(doc: &mut Document, root: NodeId) {
	let policy = policy(doc, root);
	let Some(view) = view_ref(doc, root) else {
		return;
	};
	let text = doc.input_value(view.field).to_owned();
	let ask = policy.predictable(&text);
	let start = text.trim_start().to_lowercase();
	let kept = view
		.predicted
		.iter()
		.filter(|query| ask && query.to_lowercase().starts_with(&start))
		.cloned()
		.collect();
	list(doc, root, kept);
	with_view(doc, root, |_, view| view.typed.clone_from(&text));
	if policy.target(&text).is_some() {
		let typed = text.clone();
		doc.after_for(root, WARM_MS, move |doc| warm_typed(doc, root, &typed));
	}
	if ask {
		doc.emit(root, BrowserAction::Predict(text));
	}
}

/// [`WARM_MS`] after the user typed `text` into the view's address field:
/// unless typing went on or the field was left, readies the server of what
/// ↵ would load ([`BrowserPolicy::target`]: the address, else a search on
/// the search engine, where the predicted searches lead too) in the shown
/// page's store
/// ([`WebDocument::warm_web`](stencil_webview::WebDocument::warm_web)). Not for
/// a page loaded through a proxy.
fn warm_typed(doc: &mut Document, root: NodeId, text: &str) {
	let policy = policy(doc, root);
	let Some(view) = view_ref(doc, root) else {
		return;
	};
	if view.typed != text
		|| doc
			.web_slot(view.page())
			.is_some_and(|slot| slot.proxy.is_some())
	{
		return;
	}
	if let Some(url) = policy.target(text) {
		let profile = view.tabs.shown().profile.clone();
		doc.warm_web(&profile, &url);
	}
}

/// Lists `queries` under the view's address field, none highlighted; none
/// hide the list.
fn list(ui: &mut Document, root: NodeId, queries: Vec<String>) {
	let handle = ui.state::<ListboxHandle>(root).copied();
	if let Some(handle) = handle {
		handle.clear_selection(ui);
	}
	let Some(view) = view_ref(ui, root) else {
		return;
	};
	if queries == view.predicted {
		return;
	}
	let (list, closed) = (view.list, view.predicted.is_empty());
	let rows = queries
		.iter()
		.map(|query| ListboxRow {
			label: query.clone(),
			icon: Some(Icon::Search.to_any()),
			..ListboxRow::default()
		})
		.collect();
	if let Some(handle) = handle {
		handle.set_rows(ui, rows, "");
	}
	let open = !queries.is_empty();
	// A press outside the field and its list closes the list, reaching
	// what it landed on.
	if open
		&& closed
		&& let Some(addr) = ui.parent(list)
	{
		ui.on_outside_press(addr, move |doc| close_list(doc, root));
	}
	let field = view_ref(ui, root).map(|view| view.field);
	ui.set_attr(list, "hidden", !open);
	if let Some(field) = field {
		ui.set_attr(field, "aria-expanded", if open { "true" } else { "false" });
	}
	with_view(ui, root, |_, view| view.predicted = queries);
}

/// A press outside the address field and its list: the list closes and
/// what was typed is forgotten, so late predictions list nothing.
fn close_list(doc: &mut Document, root: NodeId) {
	with_view(doc, root, |ui, view| {
		view.typed.clear();
		view.close_list(ui);
	});
}

/// Closes the predicted searches' list and forgets what was typed, so late
/// predictions list nothing (the field lost focus, Esc).
fn unlist(doc: &mut Document, root: NodeId) {
	with_view(doc, root, |_, view| view.typed.clear());
	list(doc, root, Vec::new());
}

/// A listed prediction activated: it loads as if typed.
fn choose(doc: &mut Document, root: NodeId, row: usize) {
	let chosen = with_view(doc, root, |ui, view| {
		view
			.predicted
			.get(row)
			.map(|query| ui.set_input_value(view.field, query))
			.is_some()
	});
	if chosen == Some(true) {
		leave(doc, root, true);
	}
}

/// Leaves the address field for the shown page, which takes keyboard focus
/// again: loading what the field holds (`load`; a search when it is no
/// address and the policy has a search engine, the same address reloads),
/// else putting the page's address back.
fn leave(doc: &mut Document, root: NodeId, load: bool) {
	unlist(doc, root);
	let Some((field, node, url)) =
		view_ref(doc, root).map(|view| (view.field, view.page(), view.tabs.shown().url.clone()))
	else {
		return;
	};
	let load = if load {
		policy(doc, root).target(doc.input_value(field))
	} else {
		doc.set_input_value(field, &url);
		None
	};
	// Blurred first, so the field shows the address it loads.
	doc.blur();
	doc.web_focus(node, true);
	match load {
		Some(same) if same == url => doc.web_nav(node, WebNav::Reload),
		Some(other) => navigate(doc, root, other),
		None => {},
	}
}

/// The address field asks to load `url` in the shown tab: its host decides
/// ([`BrowserAction::Navigate`]); a view without one points its page there.
fn navigate(doc: &mut Document, root: NodeId, url: String) {
	if !doc.emit(root, BrowserAction::Navigate(url.clone())) {
		with_view(doc, root, |ui, view| view.navigate(ui, &url));
	}
}

/// The page of tab `tab` asked for a new window at `url`: its host decides
/// where ([`BrowserAction::NewWindow`]); a view without one opens a tab on
/// it right after `tab`.
fn new_window(doc: &mut Document, root: NodeId, tab: u64, url: &str) {
	if !doc.emit(root, BrowserAction::NewWindow { tab, url: url.to_owned() }) {
		with_view(doc, root, |ui, view| view.open(ui, url, Some(tab)));
	}
}

/// What tab `tab`'s page reported: the view shows it and its host applies
/// it to the pages it keeps ([`BrowserAction::Page`]).
fn page_event(doc: &mut Document, root: NodeId, tab: u64, event: &WebEvent) {
	with_view(doc, root, |ui, view| view.apply(ui, tab, event));
	doc.emit(root, BrowserAction::Page { tab, event: event.clone() });
}

/// What the page of the view's tab `key` reported (`Native` on its page
/// area).
fn reported(doc: &mut Document, root: NodeId, key: u64, ev: &Event) {
	let Some(event) = WebEvent::of(ev) else {
		return;
	};
	match event {
		WebEvent::PointerFocus | WebEvent::Focus(true) => {
			if let Some(view) = view_ref(doc, root)
				&& doc.focused() == Some(view.field)
			{
				// A native press never blurs the document's field. Autofocus
				// or a late reply to a focus request must not discard its edit.
				if matches!(event, WebEvent::PointerFocus) && view.page() == ev.current {
					leave(doc, root, false);
				} else {
					doc.web_focus(ev.current, false);
				}
			}
		},
		WebEvent::Focus(false) => {},
		WebEvent::NewWindow(url) => new_window(doc, root, key, url),
		WebEvent::Inspector(inspector) => {
			doc.emit(root, BrowserAction::Inspector(inspector.clone()));
		},
		WebEvent::SnapshotFailed => {
			doc.emit(root, BrowserAction::PageStill);
		},
		// The slot keeps it; the still draws once the page area repaints.
		WebEvent::Snapshot { .. } => {
			// One taken to keep ([`PageStills`]) goes there.
			let kept = doc.take_web_capture(ev.current);
			let keeping = kept.is_some();
			if let Some(capture) = kept {
				remember(doc, root, key, ev.current, capture);
			}
			with_tab(doc, root, key, |ui, tab, _, frozen| {
				if keeping
					&& !frozen
					&& tab.preview.is_none()
					&& ui
						.web_slot(tab.el)
						.is_some_and(|s| !s.frozen && !s.stand_in && !s.covered)
				{
					// Nothing draws it: release it here.
					ui.release_web_still(tab.el);
				} else {
					ui.mark_paint(tab.snap);
				}
			});
			doc.emit(root, BrowserAction::PageStill);
		},
		// The page's own frame shows now: the still standing in goes.
		WebEvent::Painted | WebEvent::Failed(_) => {
			with_tab(doc, root, key, |ui, tab, _, frozen| tab.end_preview(ui, frozen));
			page_event(doc, root, key, event);
		},
		WebEvent::Scrolled { y, .. } => {
			with_tab(doc, root, key, |_, tab, _, _| tab.scroll_y = *y);
			page_event(doc, root, key, event);
		},
		WebEvent::Gone(_) => {
			with_tab(doc, root, key, |ui, tab, _, frozen| {
				tab.end_preview(ui, frozen);
				tab.schedule_retry(ui);
			});
			page_event(doc, root, key, event);
		},
		WebEvent::Progress(p) => {
			with_tab(doc, root, key, |ui, tab, page, _| {
				if *p >= 1.0 {
					tab.up_since = Some(ui.now);
					tab.loaded(ui, &page.url);
				} else if let Some(timer) = tab.retry.take() {
					// A load started: the pending reload is moot.
					ui.cancel_timer_for(tab.el, timer);
				}
			});
			page_event(doc, root, key, event);
		},
		other => page_event(doc, root, key, other),
	}
	want_icon(doc, root, key);
}

/// Asks the host for the icon of the view's tab `key` once its page names
/// one the view has no image of ([`BrowserAction::FetchIcon`]).
fn want_icon(doc: &mut Document, root: NodeId, key: u64) {
	let Some(Some(url)) = with_view(doc, root, |_, view| {
		let url = &view.tabs.get(key)?.icon;
		if url.is_empty() || url.starts_with("data:") || view.icons.contains_key(url) {
			return None;
		}
		view.fetching.insert(url.clone()).then(|| url.clone())
	}) else {
		return;
	};
	doc.emit(root, BrowserAction::FetchIcon(url));
}

/// Ends preview `n` of the view's tab `key` ([`TabView::recall`]) if it
/// still shows, logging `why`.
fn end_preview(doc: &mut Document, el: NodeId, n: u64, why: &str) {
	let TabOwner(root, key) = owner(doc, el);
	with_tab(doc, root, key, |ui, tab, _, frozen| {
		if tab.preview.is_some_and(|p| p.n == n) {
			tracing::debug!(why, "browser still ended");
			tab.end_preview(ui, frozen);
		}
	});
}

/// Keeps `capture`, the still taken of the page of the view's tab `key`
/// (element `node`) to keep ([`TabView::keepable`]), with the host's
/// [`PageStills`]: as the address it showed, and as the one it was sent to
/// when its first load redirected there.
fn remember(doc: &mut Document, root: NodeId, key: u64, node: NodeId, capture: WebCapture) {
	let Some(stills) = stills(doc) else {
		return;
	};
	let Some(profile) = doc.web_slot(node).map(|s| s.profile.clone()) else {
		return;
	};
	if profile == WebProfile::Private {
		return;
	}
	let asked = with_tab(doc, root, key, |_, tab, _, _| {
		(tab.arrived.as_deref() == Some(capture.url.as_str())
			&& !tab.asked.is_empty()
			&& tab.asked != capture.url)
			.then(|| tab.asked.clone())
	})
	.flatten();
	let url = capture.url.clone();
	let urls: Vec<&str> = std::iter::once(url.as_str())
		.chain(asked.as_deref())
		.collect();
	tracing::debug!(width = capture.width, height = capture.height, "browser still kept");
	stills.remember(&urls, &profile, capture);
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_webview::WebProxyProtocol;

	use super::*;

	/// The policy the tests' host searches and predicts with.
	const GOOGLE: BrowserPolicy = BrowserPolicy {
		search_url:  Some("https://www.google.com/search?q="),
		suggest_url: Some("https://www.google.com/complete/search?client=firefox&q="),
	};

	#[test]
	fn addresses_gain_a_scheme_only_when_they_read_as_one() {
		assert_eq!(address("example.com").as_deref(), Some("https://example.com"));
		assert_eq!(address(" docs.rs/serde?x=1 ").as_deref(), Some("https://docs.rs/serde?x=1"));
		assert_eq!(address("localhost:3000/app").as_deref(), Some("http://localhost:3000/app"));
		assert_eq!(address("127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
		assert_eq!(address("app-1.localhost:5173").as_deref(), Some("http://app-1.localhost:5173"));
		assert_eq!(address("a..localhost"), None);
		assert_eq!(address("http://example.com").as_deref(), Some("http://example.com"));
		assert_eq!(address("about:blank").as_deref(), Some("about:blank"));
		assert_eq!(address("hello"), None);
		assert_eq!(address("two words.com"), None);
		assert_eq!(address("a..b"), None);
		assert_eq!(address("://x"), None);
		assert_eq!(address(""), None);
	}

	#[test]
	fn text_that_is_no_address_is_searched() {
		assert_eq!(
			GOOGLE.target("rust borrow checker?").as_deref(),
			Some("https://www.google.com/search?q=rust+borrow+checker%3F")
		);
		assert_eq!(GOOGLE.target("example.org").as_deref(), Some("https://example.org"));
		assert_eq!(GOOGLE.target("  "), None);
	}

	#[test]
	fn predictions_read_opensearch_suggestions() {
		assert_eq!(
			GOOGLE.predict_url("café pa&").as_deref(),
			Some("https://www.google.com/complete/search?client=firefox&q=caf%C3%A9+pa%26")
		);
		let answer = br#"["rust bor",["rust borrow checker","","rust borrowing"],[],{"google:suggestsubtypes":[[512],[512]]}]"#;
		assert_eq!(predictions(answer), ["rust borrow checker", "rust borrowing"]);
		let many = format!(
			r#"["a",[{}]]"#,
			(0..12)
				.map(|i| format!(r#""a{i}""#))
				.collect::<Vec<_>>()
				.join(",")
		);
		assert_eq!(predictions(many.as_bytes()).len(), PREDICTIONS);
		assert!(predictions(b"<html>rate limited</html>").is_empty());
		assert!(predictions(br#"["a"]"#).is_empty());
		assert!(predictions(br#"{"a":["b"]}"#).is_empty());
	}

	#[test]
	fn only_text_that_may_be_a_search_goes_out_for_predictions() {
		assert!(GOOGLE.predictable("rust bor"));
		assert!(GOOGLE.predictable("github.co"), "a host name being typed may be a search");
		assert!(!GOOGLE.predictable("  "));
		assert!(!GOOGLE.predictable("https://example.com/a"));
		assert!(!GOOGLE.predictable("localhost:3000"));
		assert!(!GOOGLE.predictable("app.localhost:5173/x"));
		assert!(!GOOGLE.predictable("192.168.1.20"));
		assert!(!GOOGLE.predictable("about:blank"));
	}

	#[test]
	fn reports_update_the_page_and_only_a_blank_page_keeps_no_address() {
		let mut page = Page::new(String::new());
		assert!(!page.apply(&WebEvent::Url(String::from("about:blank"))));
		assert_eq!(page.site(), "New page");
		page = Page::new(String::from("file:///tmp/a%20b.html?tab=2#top"));
		assert_eq!(page.site(), "a b.html");
		page = Page::new(String::from("https://www.example.com/a"));
		assert_eq!(page.loading, Some(0.0));
		assert_eq!(page.site(), "example.com");
		assert!(page.apply(&WebEvent::Title(String::from("Example Domain"))));
		assert!(page.apply(&WebEvent::Progress(1.0)));
		assert_eq!(page.loading, None);
		assert!(!page.apply(&WebEvent::Focus(true)));
		// A page that went to `about:blank` shows it: an address kept from
		// before would make the web view load that again.
		assert!(page.apply(&WebEvent::Url(String::from("about:blank"))));
		assert_eq!(page.url, "about:blank");
	}

	#[test]
	fn a_page_without_an_icon_of_its_own_takes_its_origins_once_loaded() {
		let mut page = Page::new(String::from("https://docs.rs:8443/serde/latest"));
		page.apply(&WebEvent::Progress(1.0));
		assert_eq!(page.icon, "https://docs.rs:8443/favicon.ico");
		page.apply(&WebEvent::Icon(String::from("https://docs.rs/-/static/favicon.svg")));
		page.navigate("https://docs.rs:8443/tokio");
		assert_eq!(page.icon, "https://docs.rs/-/static/favicon.svg", "the same site keeps it");
		page.apply(&WebEvent::Url(String::from("https://github.com/")));
		assert_eq!(page.icon, "", "another site drops it");
		page.navigate("about:blank");
		page.apply(&WebEvent::Progress(1.0));
		assert_eq!(page.icon, "", "no origin, no icon");
	}

	#[test]
	fn a_tab_asks_for_its_icon_once_and_wears_what_loaded() {
		let mut app = app("https://a.dev/");
		let page = the_view(&app).page();
		let report = |app: &mut App, event| {
			stencil_webview::deliver(&mut app.ui, page, event);
			app.ui.update(0.0);
		};
		report(&mut app, WebEvent::Icon(String::from("https://a.dev/icon.png")));
		report(&mut app, WebEvent::Progress(1.0));
		assert_eq!(app.log.borrow().icons, ["https://a.dev/icon.png"], "asked once");
		let head = heads(&app)[0];
		assert!(!app.ui.has_class(head, "iconed"), "the globe until it loads");
		edit(&mut app, |ui, view| {
			view.show_icon(ui, "https://a.dev/icon.png", Some("data:image/png;base64,AAAA"))
		});
		assert!(app.ui.has_class(head, "iconed"));
		assert!(app.ui.has_class(page, "iconed"), "the page's card wears it too");
		// An inline icon needs no loading.
		report(&mut app, WebEvent::Icon(String::from("data:image/svg+xml;base64,PHN2Zy8+")));
		assert_eq!(app.log.borrow().icons.len(), 1);
		assert!(app.ui.has_class(head, "iconed"));
	}

	#[test]
	fn only_sends_count_not_where_the_page_went_on_its_own() {
		let mut page = Page::new(String::from("https://www.google.com/search?q=rust"));
		page.apply(&WebEvent::Url(String::from("https://consent.google.com/ml")));
		assert_eq!(page.sent, 0, "a redirect is no send");
		page.navigate("https://example.com/");
		assert!(page.move_to(WebProfile::Private));
		assert!(!page.move_to(WebProfile::Private), "already there");
		assert_eq!((page.sent, &page.profile), (2, &WebProfile::Private));
	}

	#[derive(Default)]
	struct HostLog {
		/// The texts the view asked predictions for.
		asked:  Vec<String>,
		/// The profile chips pressed.
		chips:  Vec<NodeId>,
		/// The addresses handed to the default browser.
		opened: Vec<String>,
		/// The icon addresses the view asked to load.
		icons:  Vec<String>,
	}

	/// A document hosting one browser view.
	struct App {
		/// The document.
		ui:   Document,
		/// The view.
		view: Option<Browser>,
		/// Recorded host actions.
		log:  Rc<RefCell<HostLog>>,
	}

	/// A document showing a browser view on `url`, receiving what it leaves to
	/// its host.
	fn app(url: &str) -> App {
		let log = Rc::new(RefCell::new(HostLog::default()));
		let mut ui = Document::new();
		crate::install(&mut ui, &[&crate::testing::GEIST]);
		ui.set_viewport(900.0, 600.0, 1.0);
		let body = ui.body();
		let web = BrowserView::mount(&mut ui, body, Tabs::new(Page::new(url.to_owned())));
		ui.provide(web.root(), GOOGLE);
		let sink = Rc::clone(&log);
		ui.on_action::<BrowserAction>(web.root(), move |doc, action| {
			match action {
				BrowserAction::OpenOutside(url) => sink.borrow_mut().opened.push(url.clone()),
				BrowserAction::Predict(text) => sink.borrow_mut().asked.push(text.clone()),
				BrowserAction::ProfileMenu(chip) => sink.borrow_mut().chips.push(*chip),
				BrowserAction::FetchIcon(url) => sink.borrow_mut().icons.push(url.clone()),
				BrowserAction::Navigate(url) => {
					web.with(doc, |ui, view| view.navigate(ui, url));
				},
				BrowserAction::NewWindow { tab, url } => {
					web.with(doc, |ui, view| view.open(ui, url, Some(*tab)));
				},
				_ => return false,
			}
			true
		});
		ui.update(0.0);
		App { ui, view: Some(web), log }
	}

	/// The app's view.
	fn the_view(app: &App) -> &BrowserView {
		app.view
			.and_then(|web| web.view(&app.ui))
			.expect("the view")
	}

	/// Runs `f` on the app's view.
	fn edit<R>(app: &mut App, f: impl FnOnce(&mut Document, &mut BrowserView) -> R) -> R {
		let web = app.view.expect("the view");
		web.with(&mut app.ui, f).expect("the view")
	}

	/// Sends `event` to the app.
	fn input(app: &mut App, event: stencil_ui::InputEvent) {
		app.ui.handle_input(event);
	}

	/// Presses `key`.
	fn key(app: &mut App, key: Key) {
		input(app, stencil_ui::InputEvent::KeyDown {
			key,
			mods: stencil_ui::Modifiers::default(),
			repeat: false,
			physical: Default::default(),
		});
	}

	/// The predicted searches listed under the address field.
	fn listed(app: &App) -> Vec<String> {
		let list = the_view(&app).list;
		if app.ui.attr(list, "hidden").is_some() {
			return Vec::new();
		}
		app.ui
			.children(list)
			.iter()
			.map(|&row| app.ui.text_content(row))
			.collect()
	}

	/// The view's address field.
	fn field(app: &App) -> NodeId {
		the_view(&app).field
	}

	/// Hands the view the searches predicted for `text`.
	fn answer(app: &mut App, text: &str, queries: &[&str]) {
		let queries = queries.iter().map(|&q| q.to_owned()).collect();
		app.view
			.expect("the view")
			.predicted(&mut app.ui, text, queries);
	}

	#[test]
	fn typing_lists_the_predicted_searches_and_arrows_pick_one() {
		let mut app = app("https://a.dev");
		let field = field(&app);
		app.ui.focus(field);
		app.ui.set_input_value(field, "");
		input(&mut app, stencil_ui::InputEvent::Text(String::from("rust b")));
		assert_eq!(app.log.borrow().asked, ["rust b"]);
		answer(&mut app, "rust", &["rust lang"]);
		assert!(listed(&app).is_empty(), "an answer for older text lists nothing");
		answer(&mut app, "rust b", &["rust borrow checker", "rust book"]);
		assert_eq!(listed(&app), ["rust borrow checker", "rust book"]);

		input(&mut app, stencil_ui::InputEvent::Text(String::from("or")));
		assert_eq!(app.log.borrow().asked, ["rust b", "rust bor"]);
		assert_eq!(listed(&app), ["rust borrow checker"], "what still starts with it stays");
		answer(&mut app, "rust bor", &["rust borrow checker", "rust borrowing"]);

		key(&mut app, Key::Down);
		key(&mut app, Key::Down);
		assert_eq!(app.ui.input_value(field), "rust borrowing");
		answer(&mut app, "rust bor", &["rust border"]);
		assert_eq!(listed(&app).len(), 2, "answers wait while one is highlighted");
		key(&mut app, Key::Up);
		key(&mut app, Key::Up);
		assert_eq!(app.ui.input_value(field), "rust bor", "past the top: what was typed");
		key(&mut app, Key::Up);
		assert_eq!(app.ui.input_value(field), "rust borrowing", "up from the field wraps");

		key(&mut app, Key::Enter);
		let view = the_view(&app);
		assert_eq!(view.tabs().shown().url, "https://www.google.com/search?q=rust+borrowing");
		assert!(listed(&app).is_empty());
		answer(&mut app, "rust bor", &["rust borrow checker"]);
		assert!(listed(&app).is_empty(), "a late answer after leaving lists nothing");
	}

	#[test]
	fn pointer_and_arrow_selection_share_the_same_highlight() {
		let mut app = app("https://a.dev");
		let field = field(&app);
		app.ui.focus(field);
		app.ui.set_input_value(field, "");
		input(&mut app, stencil_ui::InputEvent::Text(String::from("rust")));
		answer(&mut app, "rust", &["rust one", "rust two", "rust three"]);
		let root = the_view(&app).root;
		let list = *app.ui.state::<ListboxHandle>(root).unwrap();
		list.select(&mut app.ui, Some(0), ListboxReveal::None);
		key(&mut app, Key::Down);
		assert_eq!(app.ui.input_value(field), "rust two");
		list.select(&mut app.ui, Some(0), ListboxReveal::None);
		assert_eq!(app.ui.input_value(field), "rust one");
		assert_eq!(list.selected(&app.ui), Some(0));
	}

	#[test]
	fn escape_closes_the_predictions_before_putting_the_address_back() {
		let mut app = app("https://a.dev/");
		let field = field(&app);
		app.ui.focus(field);
		app.ui.set_input_value(field, "");
		input(&mut app, stencil_ui::InputEvent::Text(String::from("rust")));
		answer(&mut app, "rust", &["rust language", "rust belt"]);
		key(&mut app, Key::Down);
		key(&mut app, Key::Escape);
		assert!(listed(&app).is_empty());
		assert_eq!(app.ui.input_value(field), "rust", "what was typed comes back");
		assert_eq!(app.ui.focused(), Some(field), "the field keeps focus");
		answer(&mut app, "rust", &["rust language"]);
		assert!(listed(&app).is_empty(), "a late answer lists nothing");
		key(&mut app, Key::Escape);
		assert_eq!(app.ui.input_value(field), "https://a.dev/");
		assert_ne!(app.ui.focused(), Some(field));
	}

	#[test]
	fn clicking_the_shown_page_leaves_the_address_without_navigating() {
		let mut app = app("https://a.dev/");
		let background = the_view(&app).page();
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		edit(&mut app, |ui, view| view.navigate(ui, "https://b.dev/"));
		let page = the_view(&app).page();
		let field = field(&app);
		edit(&mut app, |ui, view| view.focus_address(ui));
		input(&mut app, stencil_ui::InputEvent::Text(String::from("rust")));
		answer(&mut app, "rust", &["rust language"]);

		stencil_webview::deliver(&mut app.ui, page, WebEvent::Focus(false));
		stencil_webview::deliver(&mut app.ui, background, WebEvent::PointerFocus);
		// A page still loading can focus its own input without a press.
		stencil_webview::deliver(&mut app.ui, page, WebEvent::Progress(0.5));
		stencil_webview::deliver(&mut app.ui, page, WebEvent::Focus(true));
		assert_eq!(app.ui.take_web_requests(page).focus, Some(false));
		assert_eq!(app.ui.focused(), Some(field));
		assert_eq!(app.ui.input_value(field), "rust");
		assert_eq!(listed(&app), ["rust language"]);

		stencil_webview::deliver(&mut app.ui, page, WebEvent::PointerFocus);
		assert!(app.ui.web_slot(page).expect("its web view").focused);
		assert_ne!(app.ui.focused(), Some(field));
		assert_eq!(app.ui.input_value(field), "https://b.dev/");
		assert_eq!(the_view(&app).tabs().shown().url, "https://b.dev/");
		answer(&mut app, "rust", &["rust book"]);
		assert!(listed(&app).is_empty());
	}

	#[test]
	fn local_addresses_never_go_out_for_predictions() {
		let mut app = app("");
		let field = field(&app);
		app.ui.focus(field);
		input(&mut app, stencil_ui::InputEvent::Text(String::from("localhost:3000")));
		assert!(app.log.borrow().asked.is_empty());
	}

	/// Presses and releases `button` over the middle of `node`.
	fn press(app: &mut App, node: NodeId, button: PointerButton) {
		use stencil_ui::{InputEvent, Modifiers, Pointer};
		let r = app.ui.rect(node).raw();
		let (x, y) = r.center().into();
		let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
		app.ui
			.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		app.ui
			.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
	}

	#[test]
	fn a_report_arriving_before_a_sent_page_loads_does_not_take_its_address() {
		let mut app = app("about:blank");
		let page = the_view(&app).page();
		// The web view made at about:blank took its address.
		app.ui.take_web_requests(page);
		let report = |app: &mut App, event| {
			stencil_webview::deliver(&mut app.ui, page, event);
			app.ui.update(0.0);
		};
		report(&mut app, WebEvent::Url(String::from("about:blank")));
		report(&mut app, WebEvent::Progress(1.0));
		edit(&mut app, |ui, view| view.navigate(ui, "https://example.com/"));
		// The blank page's load reports again before the web view is pointed
		// at the new address.
		report(&mut app, WebEvent::Url(String::from("about:blank")));
		report(&mut app, WebEvent::Progress(1.0));
		let shown = &the_view(&app).tabs().shown().url;
		assert_eq!(shown, "https://example.com/", "the page keeps the address it was sent to");
		let slot = app.ui.web_slot(page).expect("its web view");
		assert_eq!(slot.url, "https://example.com/");
		assert!(app.ui.take_web_requests(page).load, "the sent address is what loads");
		// Once it loads, the page's own reports count again: one that went to
		// about:blank shows it.
		report(&mut app, WebEvent::Url(String::from("https://example.com/")));
		report(&mut app, WebEvent::Url(String::from("about:blank")));
		assert_eq!(the_view(&app).tabs().shown().url, "about:blank");
		assert!(!app.ui.take_web_requests(page).load, "the page went there itself");
	}

	#[test]
	fn a_refused_security_key_offers_the_default_browser_until_the_next_load() {
		let mut app = app("https://login.example.com");
		let (key, page) = {
			let view = the_view(&app);
			(view.key, view.page())
		};
		let shown = |app: &App| app.ui.attr(key, "hidden").is_none();
		let report = |app: &mut App, event| {
			stencil_webview::deliver(&mut app.ui, page, event);
			app.ui.update(0.0);
		};
		report(&mut app, WebEvent::Progress(1.0));
		assert!(!shown(&app), "hidden until the page asks");
		report(&mut app, WebEvent::SecurityKey);
		assert!(shown(&app));
		let buttons = app.ui.children(key).to_vec();
		press(&mut app, buttons[2], PointerButton::Primary);
		assert_eq!(app.log.borrow().opened, ["https://login.example.com"]);
		press(&mut app, buttons[3], PointerButton::Primary);
		assert!(!shown(&app), "closed");
		report(&mut app, WebEvent::SecurityKey);
		assert!(!shown(&app), "stays closed on the same page");
		report(&mut app, WebEvent::Progress(0.2));
		report(&mut app, WebEvent::Progress(1.0));
		assert!(!shown(&app), "a new load forgets the request");
		report(&mut app, WebEvent::SecurityKey);
		assert!(shown(&app), "and a new request shows the note again");
	}

	#[test]
	fn media_the_engine_cannot_load_says_what_to_do_until_the_next_load() {
		let mut app = app("https://video.example.com");
		let (media, hint, page) = {
			let view = the_view(&app);
			(view.media, view.hint, view.page())
		};
		let shown = |app: &App| app.ui.attr(media, "hidden").is_none();
		let report = |app: &mut App, event| {
			stencil_webview::deliver(&mut app.ui, page, event);
			app.ui.update(0.0);
		};
		let blocked = || WebEvent::MediaBlocked(String::from("Install WPE WebKit"));
		report(&mut app, WebEvent::Progress(1.0));
		assert!(!shown(&app), "hidden until the page plays something");
		report(&mut app, blocked());
		assert!(shown(&app));
		assert_eq!(app.ui.text_content(hint), "Install WPE WebKit");
		let buttons = app.ui.children(media).to_vec();
		press(&mut app, buttons[2], PointerButton::Primary);
		assert_eq!(app.log.borrow().opened, ["https://video.example.com"]);
		press(&mut app, buttons[3], PointerButton::Primary);
		assert!(!shown(&app), "closed");
		report(&mut app, blocked());
		assert!(!shown(&app), "stays closed on the same page");
		report(&mut app, WebEvent::Progress(0.2));
		report(&mut app, WebEvent::Progress(1.0));
		assert!(!shown(&app), "a new load forgets it");
		report(&mut app, blocked());
		assert!(shown(&app), "and the next page's blocked media shows it again");
	}

	#[test]
	fn the_profile_button_wears_its_stores_face_and_asks_the_host_for_its_menu() {
		let mut app = app("https://a.dev");
		let chip = the_view(&app).chip;
		let attr = |app: &App, name: &str| {
			app.ui
				.attr(chip, name)
				.and_then(stencil_ui::AttrValue::text)
				.map(|v| v.into_owned())
		};
		assert!(attr(&app, "hidden").is_some(), "hidden until the host labels it");
		edit(&mut app, |ui, view| view.show_profile(ui, Some("Work")));
		app.ui.update(0.0);
		assert_eq!(attr(&app, "hidden"), None);
		assert_eq!(attr(&app, "title").as_deref(), Some("Website data: Work"));
		assert!(app.ui.has_class(chip, "guest"), "the shared store is a guest");
		press(&mut app, chip, PointerButton::Primary);
		assert_eq!(app.log.borrow().chips, [chip]);
		let face = app.ui.children(chip)[0];
		let wear = |app: &mut App, profile: WebProfile| {
			edit(app, |ui, view| {
				let mut tabs = view.tabs().clone();
				tabs.shown_mut().profile = profile;
				view.show(ui, &tabs);
			});
			app.ui.update(0.0);
		};
		// A store of its own: the name's first letter.
		wear(&mut app, WebProfile::Named(String::from("work")));
		assert!(app.ui.has_class(chip, "letter") && !app.ui.has_class(chip, "guest"));
		assert_eq!(app.ui.text_content(face), "W");
		// A private page wears its own mark.
		wear(&mut app, WebProfile::Private);
		let node = the_view(&app).page();
		assert!(app.ui.has_class(chip, "private") && !app.ui.has_class(chip, "letter"));
		assert_eq!(app.ui.text_content(face), "");
		assert_eq!(app.ui.web_slot(node).map(|s| &s.profile), Some(&WebProfile::Private));
	}

	/// A page loading through a host names it in the toolbar and gives its
	/// web view the proxy; loading directly again hides the name and drops
	/// the proxy.
	#[test]
	fn a_routed_page_names_its_host_and_loads_through_its_proxy() {
		let mut app = app("https://a.dev");
		let (via, node) = {
			let view = the_view(&app);
			(view.via, view.page())
		};
		let attr = |app: &App, name: &str| {
			app.ui
				.attr(via, name)
				.and_then(stencil_ui::AttrValue::text)
				.map(|v| v.into_owned())
		};
		assert!(attr(&app, "hidden").is_some(), "hidden while the page loads directly");
		let proxy = WebProxy {
			realm:    Some(String::from("me@devbox")),
			protocol: WebProxyProtocol::Http,
			host:     String::from("127.0.0.1"),
			port:     4321,
			user:     String::from("tern"),
			password: String::from("secret"),
		};
		edit(&mut app, |ui, view| view.show_route(ui, Some(("devbox", &proxy))));
		app.ui.update(0.0);
		assert_eq!(attr(&app, "hidden"), None);
		assert_eq!(attr(&app, "title").as_deref(), Some("Loads from devbox"));
		assert_eq!(app.ui.web_slot(node).and_then(|s| s.proxy.as_ref()), Some(&proxy));
		edit(&mut app, |ui, view| view.show_route(ui, None));
		app.ui.update(0.0);
		assert!(attr(&app, "hidden").is_some());
		assert_eq!(app.ui.web_slot(node).and_then(|s| s.proxy.as_ref()), None);
	}

	/// The reload button wears one icon, a stop while the page loads.
	#[test]
	fn the_reload_button_turns_into_stop_while_the_page_loads() {
		let mut app = app("https://a.dev");
		let reload = the_view(&app).reload;
		let load = |app: &mut App, loading: Option<f32>| {
			edit(app, |ui, view| {
				let mut tabs = view.tabs().clone();
				tabs.shown_mut().loading = loading;
				view.show(ui, &tabs);
			});
			app.ui.update(0.0);
			let icons = app.ui.children(reload).to_vec();
			assert_eq!(icons.len(), 1, "one icon in the button");
			IconHandle { root: icons[0] }.current(&app.ui)
		};
		assert_eq!(load(&mut app, Some(0.5)), Some(Icon::Stop.any()));
		assert_eq!(load(&mut app, None), Some(Icon::Refresh.any()));
	}

	#[test]
	fn the_side_buttons_move_the_page_through_its_history() {
		let mut app = app("https://a.dev");
		let view = the_view(&app);
		let (page, reload) = (view.page(), view.reload);
		app.ui.take_web_requests(page);

		press(&mut app, page, PointerButton::Back);
		press(&mut app, page, PointerButton::Forward);
		assert_eq!(app.ui.take_web_requests(page).navs, [WebNav::Back, WebNav::Forward]);
		// Over the toolbar too, without pressing the button under the pointer.
		press(&mut app, reload, PointerButton::Back);
		assert_eq!(app.ui.take_web_requests(page).navs, [WebNav::Back]);
		// Other buttons leave history alone.
		press(&mut app, page, PointerButton::Auxiliary);
		press(&mut app, page, PointerButton::Secondary);
		assert!(app.ui.take_web_requests(page).navs.is_empty());
	}

	#[test]
	fn a_discrete_swipe_moves_the_page_through_its_history() {
		use stencil_ui::InputEvent;
		let mut app = app("https://a.dev");
		let page = the_view(&app).page();
		app.ui.take_web_requests(page);
		// The window switches tabs with every swipe it sees.
		let body = app.ui.body();
		app.ui
			.on(body, EventKind::Swipe, |_: &mut Document, ev: &mut Event| {
				if ev.phase == ScrollPhase::Began {
					ev.prevent();
				}
			});
		let r = app.ui.rect(page).raw();
		let (x, y) = r.center().into();
		// What mouse utilities send for the side buttons: lone swipes, back
		// the way `WebKit` goes back.
		for direction in [SwipeDirection::Left, SwipeDirection::Right, SwipeDirection::Up] {
			app.ui.handle_input(InputEvent::Swipe { x, y, direction });
		}
		assert_eq!(app.ui.take_web_requests(page).navs, [WebNav::Back, WebNav::Forward]);
		// Three fingers moving on the trackpad stay the window's swipe.
		for (dx, phase) in
			[(0.0, ScrollPhase::Began), (300.0, ScrollPhase::Changed), (0.0, ScrollPhase::Ended)]
		{
			app.ui
				.handle_input(InputEvent::FingerSwipe { x, y, dx, dy: 0.0, phase });
		}
		assert!(app.ui.take_web_requests(page).navs.is_empty());
	}

	/// The first element under `scope` matching `selector`.
	fn first(app: &App, scope: NodeId, selector: &str) -> NodeId {
		app.ui
			.query_all_in(scope, selector)
			.ok()
			.and_then(|found| found.first().copied())
			.unwrap_or_else(|| panic!("no {selector}"))
	}

	/// The view's strip tabs, in order.
	fn heads(app: &App) -> Vec<NodeId> {
		let view = the_view(&app);
		app.ui
			.children(view.strip)
			.iter()
			.copied()
			.filter(|&n| n != view.strip_add)
			.collect()
	}

	#[test]
	fn the_new_tab_button_opens_a_blank_tab_and_keeps_the_first_page_live() {
		let mut app = app("https://a.dev/");
		let (first, add, strip) = {
			let view = the_view(&app);
			(view.page(), first(&app, view.bar, ".kit-web-add"), view.strip)
		};
		assert!(app.ui.attr(strip, "hidden").is_some(), "one tab: no strip");
		press(&mut app, add, PointerButton::Primary);
		let view = the_view(&app);
		assert_eq!(view.tabs().len(), 2);
		assert_eq!(view.tabs().shown().url, "");
		assert_ne!(view.page(), first, "the new tab has a page area of its own");
		assert!(app.ui.attr(strip, "hidden").is_none());
		assert!(app.ui.has_class(view.root(), "tabbed"));
		assert_eq!(app.ui.focused(), Some(view.field()), "its address takes the keys");
		assert!(app.ui.attr(first, "hidden").is_some(), "the first page area hides");
		let slot = app.ui.web_slot(first).expect("its web view lives on");
		assert_eq!(slot.url, "https://a.dev/");
	}

	#[test]
	fn a_background_tab_reports_into_its_own_tab_only() {
		let mut app = app("https://a.dev/");
		let first = the_view(&app).page();
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		edit(&mut app, |ui, view| view.navigate(ui, "https://b.dev/"));
		stencil_webview::deliver(&mut app.ui, first, WebEvent::Title(String::from("Alpha")));
		app.ui.update(0.0);
		let view = the_view(&app);
		assert_eq!(view.tabs().get(0).map(|p| p.title.as_str()), Some("Alpha"));
		assert_eq!(view.tabs().shown().title, "");
		assert_eq!(app.ui.input_value(view.field()), "https://b.dev/");
		let heads = heads(&app);
		assert_eq!(app.ui.text_content(heads[0]), "Alpha");
		assert_eq!(app.ui.text_content(heads[1]), "b.dev");
	}

	#[test]
	fn a_new_window_opens_a_tab_beside_its_opener() {
		let mut app = app("https://a.dev/");
		let first = the_view(&app).page();
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		stencil_webview::deliver(
			&mut app.ui,
			first,
			WebEvent::NewWindow(String::from("https://c.dev/")),
		);
		app.ui.update(0.0);
		let view = the_view(&app);
		let urls: Vec<&str> = view.tabs().iter().map(|(_, p)| p.url.as_str()).collect();
		assert_eq!(urls, ["https://a.dev/", "https://c.dev/", ""]);
		assert_eq!(view.tabs().shown().url, "https://c.dev/");
	}

	#[test]
	fn closing_a_tab_drops_its_web_view_and_the_last_hides_the_strip() {
		let mut app = app("https://a.dev/");
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		let (second, strip) = {
			let view = the_view(&app);
			(view.views[1].el, view.strip)
		};
		// A middle click closes the tab it lands on.
		let middle = heads(&app)[1];
		press(&mut app, middle, PointerButton::Auxiliary);
		assert!(!app.ui.contains(second), "its page area and web view go");
		assert_eq!(the_view(&app).tabs().len(), 2);
		// So does its × (the shown tab's, here).
		let close = first(&app, heads(&app)[1], ".kit-web-tab-x");
		press(&mut app, close, PointerButton::Primary);
		let view = the_view(&app);
		assert_eq!(view.tabs().shown().url, "https://a.dev/");
		assert!(app.ui.attr(view.page(), "hidden").is_none(), "the one left shows");
		assert!(app.ui.attr(strip, "hidden").is_some());
	}

	#[test]
	fn the_overview_covers_the_pages_and_a_tile_shows_its_tab() {
		let mut app = app("https://a.dev/");
		edit(&mut app, |ui, view| view.navigate(ui, "https://a.dev/"));
		edit(&mut app, |ui, view| view.edit(ui, TabEdit::New));
		edit(&mut app, |ui, view| view.navigate(ui, "https://b.dev/"));
		// The overview covers the view, which a pane gives its height.
		let root = the_view(&app).root();
		app.ui.set_style(root, "height:600px");
		let open = |app: &mut App, open: bool| {
			edit(app, |ui, view| view.show_overview(ui, open));
			app.ui.update(0.0);
		};
		open(&mut app, true);
		let (grid, pages, tiles) = {
			let view = the_view(&app);
			let tiles: Vec<NodeId> = view.views.iter().map(|t| t.tile).collect();
			(view.grid, view.pages().map(|(_, el)| el).collect::<Vec<_>>(), tiles)
		};
		assert!(app.ui.attr(grid, "hidden").is_none());
		assert!(
			pages.iter().all(|&el| app.ui.attr(el, "hidden").is_some()),
			"no web view shows over the overview"
		);
		assert!(app.ui.has_class(tiles[1], "on"), "the shown tab's tile is marked");
		press(&mut app, tiles[0], PointerButton::Primary);
		let view = the_view(&app);
		assert_eq!(view.tabs().shown().url, "https://a.dev/");
		assert!(!view.overview() && app.ui.attr(grid, "hidden").is_some());
		assert!(app.ui.attr(pages[0], "hidden").is_none(), "its page shows again");
		// A tile's × closes its tab and the overview stays.
		open(&mut app, true);
		let close = first(&app, tiles[1], ".kit-web-shot-x");
		press(&mut app, close, PointerButton::Primary);
		let view = the_view(&app);
		assert_eq!(view.tabs().len(), 1);
		assert!(view.overview());
		assert!(!app.ui.contains(tiles[1]));
	}

	#[test]
	fn a_failure_ends_loading_and_the_next_navigation_clears_it() {
		let mut page = Page::new(String::from("https://nowhere.invalid"));
		page.apply(&WebEvent::History { back: true, forward: false });
		page.apply(&WebEvent::Failed(String::from(
			"A server with the specified hostname could not be found.",
		)));
		assert_eq!(page.loading, None);
		assert!(page.error.is_some());
		page.apply(&WebEvent::Progress(0.1));
		assert_eq!(page.error, None);
		assert_eq!(page.loading, Some(0.1));
		page.navigate("https://example.com");
		assert_eq!(page.url, "https://example.com");
		assert!(page.back, "history stays");
	}

	/// A tab dropped on another view in the same store moves its page
	/// element there (its web view, history and all), and each view then
	/// shows the tabs its host gives it.
	#[test]
	fn an_adopted_tab_keeps_its_web_view_in_the_other_view() {
		let mut ui = Document::new();
		crate::install(&mut ui, &[&crate::testing::GEIST]);
		ui.set_viewport(900.0, 600.0, 1.0);
		let body = ui.body();
		let mut from_tabs = Tabs::new(Page::new(String::from("https://a.dev/")));
		let b = from_tabs.open(Page::new(String::from("https://b.dev/")), None);
		let mut to_tabs = Tabs::new(Page::new(String::from("https://c.dev/")));
		let from = BrowserView::mount(&mut ui, body, from_tabs.clone());
		let to = BrowserView::mount(&mut ui, body, to_tabs.clone());
		ui.update(0.0);
		let page = from.page(&ui).expect("b shows");
		let (new, whole) = from_tabs
			.transfer(b, &mut to_tabs, 1, true)
			.expect("b is open");
		assert!(whole, "same store, same route");
		to.adopt(&mut ui, from, b, new);
		from.with(&mut ui, |ui, view| view.show(ui, &from_tabs));
		to.with(&mut ui, |ui, view| view.show(ui, &to_tabs));
		ui.update(0.0);
		assert_eq!(to.page(&ui), Some(page), "the same element, so the same web view");
		assert_eq!(ui.web_slot(page).map(|s| s.url.as_str()), Some("https://b.dev/"));
		let left = from.page(&ui).expect("a shows");
		assert_eq!(ui.web_slot(left).map(|s| s.url.as_str()), Some("https://a.dev/"));
		assert_eq!(to.view(&ui).map(|v| v.tabs().len()), Some(2));
	}

	/// The host decides where the address field leads: an address it
	/// refuses leaves the page where it was, and the page keeps the keys.
	#[test]
	fn an_address_loads_only_where_the_host_lets_it() {
		let mut app = app("https://a.dev/");
		let root = app.view.expect("the view").root();
		app.ui
			.on_action::<BrowserAction>(root, |_: &mut Document, action| {
				matches!(action, BrowserAction::Navigate(_))
			});
		let field = field(&app);
		app.ui.focus(field);
		app.ui.set_input_value(field, "https://b.dev/");
		key(&mut app, Key::Enter);
		app.ui.update(0.0);
		assert_eq!(the_view(&app).tabs().shown().url, "https://a.dev/");
		assert_ne!(app.ui.focused(), Some(field), "the page takes the keys back");
	}

	/// Navigating through many origins retains only icons referenced by live
	/// tabs, ignores icons for URLs no open tab uses, and sheds non-shown tab
	/// icons under memory pressure.
	#[test]
	fn browser_view_prunes_and_sheds_per_view_favicons() {
		let mut ui = Document::new();
		crate::install(&mut ui, &[&crate::testing::GEIST]);
		ui.set_viewport(900.0, 600.0, 1.0);
		let body = ui.body();
		let mut tabs = Tabs::new(Page::new(String::from("https://s0.example/")));
		let browser = BrowserView::mount(&mut ui, body, tabs.clone());

		for i in 0..20 {
			let url = format!("https://s{i}.example/");
			let icon = format!("https://s{i}.example/favicon.ico");
			tabs.shown_mut().navigate(&url);
			tabs.shown_mut().icon = icon.clone();
			browser.with(&mut ui, |ui, view| {
				view.show(ui, &tabs);
				view.show_icon(ui, &icon, Some("data:image/png;base64,AAAA"));
				// An icon for an unrelated URL must not accumulate in this view.
				view.show_icon(
					ui,
					"https://other.example/favicon.ico",
					Some("data:image/png;base64,BBBB"),
				);
			});
			assert_eq!(
				browser.view(&ui).unwrap().icons.len(),
				1,
				"navigating through sites keeps only the live tab's icon"
			);
		}

		// With two open tabs, shed_icons releases the background tab's copy
		// while keeping the shown tab's icon.
		let mut second = Page::new(String::from("https://bg.example/"));
		second.icon = String::from("https://bg.example/favicon.ico");
		tabs.open(second, None);
		browser.with(&mut ui, |ui, view| {
			view.show(ui, &tabs);
			view.show_icon(ui, "https://bg.example/favicon.ico", Some("data:image/png;base64,CCCC"));
		});
		assert_eq!(browser.view(&ui).unwrap().icons.len(), 2);
		browser.with(&mut ui, |ui, view| view.shed_icons(ui));
		assert_eq!(browser.view(&ui).unwrap().icons.len(), 1);
		assert!(
			browser
				.view(&ui)
				.unwrap()
				.icons
				.contains_key("https://bg.example/favicon.ico")
		);
	}
}

//! Browser blocks: panes showing a web page among the terminals, each a
//! [`BrowserView`] over its block's page ([`Page`], kept in the session).
//!
//! Tern keeps the policy: the page is the session's (it persists as the
//! block's address), so what a web view reports lands there. Every window
//! of the session runs its own web view with its own cookies: each follows
//! where another sent the block ([`Page::sent`]: an address loaded, a store
//! picked), never where another's page went on its own. The page
//! hides while one of Tern's overlays covers the stage (a web view draws
//! above everything Tern draws; tab thumbnails freeze a block's view and
//! draw a still of its page, `peek`); the focused block's page has keyboard
//! focus unless its address field holds it; clicking the page focuses the
//! block; ⌘L focuses the address field; ⌘[ ⌘] (PCs Alt+← Alt+→) move the
//! page back and forward and ⌘R (PCs Ctrl+R, F5) reloads it ([`run`]); a
//! page asking for a new window gets
//! a browser block beside, keeping its data in the opener's website data
//! store (a popup the user asked for opens in a window of `WebView2`'s own on
//! Windows, [`sync`]). The profile chip in the address bar names the block's
//! store and switches it ([`super::webdata`]; macOS and Linux). ⌥⌘I and F12
//! open the focused block's Web Inspector ([`inspect`]): in a window of its
//! own, or (WPE WebKit) as a page in a browser block beside, or a toast says
//! where to inspect it instead (iOS, the web). The page zooms with the font
//! size (⌘+ ⌘−) as everything in panes does ([`super::zoom`]), a browser's page
//! zoom, times its own: a pinch over the page zooms it alone, kept with the
//! block's page ([`super::zoom::magnify_page`]).
//!
//! Text typed into an address field that is no address is searched on Google
//! ([`POLICY`]), and goes to Google for the searches it predicts
//! ([`Predictions`]: one worker, the latest text only), listed under the
//! field; not in a browser tab, which cannot read Google's answers across
//! origins.
//!
//! On the phone the toolbar is a glass address pill at the foot of the
//! block, in the thumb's reach (`styles/browser-phone.css`): back, forward,
//! the address and ⋯, whose sheet ([`actions`]) holds Reload, Find on page,
//! Copy link, Share…, Open in Safari, Website data and Web Inspector. While
//! the page is read (the web view reports it scrolling down,
//! [`WebEvent::Scrolled`], [`reading`]) the pill shrinks to a line holding
//! the page's host, centered (`.bw-short`); scrolling up or a tap brings it
//! back.
//!
//! The `browser` world commands open blocks and focus the address field;
//! what a web view would report is the scenario's `webview` (`webview
//! ".tn-pane.on .kit-web-page" title "…"`).

#[cfg(native)]
use std::time::Duration;

#[cfg(native)]
use flume::{Receiver, Sender};
#[cfg(native)]
use stencil_harness::{CommandError, Settle};
#[cfg(desktop)]
use stencil_i18n::Arg;
use stencil_i18n::tr;
#[cfg(desktop)]
use stencil_kit::ToastLevel;
#[cfg(native)]
use stencil_kit::browser::predictions;
use stencil_kit::browser::{
	BROWSER_HOST, Browser, BrowserAction, BrowserPolicy, BrowserView, Page, TabEdit, Tabs, address,
};
use stencil_platform::ShareData;
#[cfg(native)]
use stencil_thread::{Qos, Wake};
use stencil_ui::{
	Document, Event, EventKind, NodeId, ScrollPhase, Sheet,
	css::{Property as P, Transform},
	sheet, ui,
};
use stencil_webview::{WebDocument as _, WebEvent, WebInspector, WebNav, WebProfile, WebProxy};
use stencil_window::grammar::Grammar;
use tern_icons::Icon;

#[cfg(native)]
use super::services::Capability;
use super::{
	Tern,
	commands::Command,
	keymap::BrowserKey,
	phone_sheet::{self, Detent, Dismiss, Row, Spec},
	touch::{self, Haptic},
};
#[cfg(desktop)]
use crate::session::{Toast, hosts::HostId};
use crate::{
	session::{Pane, file::Where},
	settings::LinkTarget,
};

const PHONE: Sheet = sheet!("../../styles/browser-phone.css");

/// Where browser blocks' address fields send what is typed: Google, for
/// searches and the searches it predicts.
pub const POLICY: BrowserPolicy = BrowserPolicy {
	search_url:  Some("https://www.google.com/search?q="),
	suggest_url: Some("https://www.google.com/complete/search?client=firefox&q="),
};

/// Settle time after a `browser` world command (ms).
#[cfg(native)]
const SETTLED_MS: f64 = 450.0;

/// How long Google may take to predict searches: later ones come too late
/// to help.
#[cfg(native)]
const PREDICT_TIMEOUT: Duration = Duration::from_secs(3);

/// The largest answer read from Google's predictions, in bytes.
#[cfg(native)]
const PREDICT_BYTES: u64 = 64 * 1024;

/// What an address field asks the worker: the browser view's id, the text
/// typed and the window's wake.
#[cfg(native)]
type Ask = (u64, String, Wake);

/// What the worker answers: the browser view's id, the text and the
/// searches predicted for it.
#[cfg(native)]
type Answer = (u64, String, Vec<String>);

/// The searches Google predicts for what is typed into address fields
/// ([`BrowserAction::Predict`]).
///
/// A worker started on the first ask fetches for the latest text only,
/// skipping any typed while it waited.
#[cfg(native)]
#[derive(Default)]
pub struct Predictions {
	/// The worker's asks and answers, once it started.
	worker: Option<(Sender<Ask>, Receiver<Answer>)>,
}

/// The stage and Quick Look share the window's prediction worker.
#[cfg(native)]
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Predictions], poll);
}

/// Browser view `id`: its block's, or the peek's.
pub(super) fn web(app: &Tern, id: u64) -> Option<Browser> {
	if id == super::quicklook::BLOCK {
		return super::quicklook::browser(app);
	}
	app.stage.registered::<Browser>(id).copied()
}

/// Runs `f` on browser view `id` with the document.
pub(super) fn with_web<R>(
	app: &mut Tern,
	id: u64,
	f: impl FnOnce(&mut stencil_ui::Document, &mut BrowserView) -> R,
) -> Option<R> {
	web(app, id)?.with(&mut app.ui, f)
}

/// Has browser view `web`, hosted as `id`, search with Google ([`POLICY`])
/// and leave what only Tern decides to it ([`act`]).
pub(super) fn receive(ui: &mut Document, web: Browser, id: u64) {
	ui.provide(web.root(), POLICY);
	ui.on_action::<BrowserAction>(web.root(), move |doc, action| {
		let action = action.clone();
		super::defer(doc, move |app| act(app, id, &action));
		true
	});
}

/// What browser view `id` leaves to Tern.
fn act(app: &mut Tern, id: u64, action: &BrowserAction) {
	match action {
		BrowserAction::OpenOutside(url) => open_outside(app, id, url),
		BrowserAction::Page { tab, event } => page_event(app, id, *tab, event),
		BrowserAction::Navigate(url) => navigate(app, id, url),
		BrowserAction::NewWindow { tab, url } => new_window(app, id, *tab, url),
		BrowserAction::EditTabs(edit) => edit_tabs(app, id, *edit),
		BrowserAction::Transfer { tab, to, at } => transfer(app, id, *tab, *to, *at),
		// The block's website data profiles ([`super::webdata::menu`]).
		BrowserAction::ProfileMenu(chip) => super::webdata::menu(app, id, *chip),
		BrowserAction::Inspector(inspector) => inspect_beside(app, id, inspector),
		// The block's tab thumbnails may be waiting for it.
		BrowserAction::PageStill => super::thumbs::page_still(app, id),
		// Loads it on the icon worker ([`super::favicons`]).
		#[cfg(native)]
		BrowserAction::FetchIcon(url) => super::favicons::fetch(app, id, url),
		#[cfg(native)]
		BrowserAction::Predict(text) => predict(app, id, text),
		#[cfg(not(native))]
		BrowserAction::FetchIcon(_) | BrowserAction::Predict(_) => {},
	}
}

/// Browser view `id`'s shown page `url` opens in the default browser,
/// through the window's system integration (a failure becomes a toast).
/// With Settings › General › Browser's Close after opening in default
/// browser ([`crate::settings::Settings::browser_close_on_open`]) the block's
/// shown tab closes too, the block itself when it is the last; never the
/// peek's page nor a block scripts drive.
fn open_outside(app: &mut Tern, id: u64, url: &str) {
	app.system.open_url(url);
	if !app.session.settings.browser_close_on_open
		|| id == super::quicklook::BLOCK
		|| app.automation.drives(id)
	{
		return;
	}
	let Some((count, shown)) = app
		.session
		.pane(id)
		.and_then(crate::session::Pane::tabs)
		.map(|tabs| (tabs.len(), tabs.shown_key()))
	else {
		return;
	};
	if count > 1 {
		edit_tabs(app, id, TabEdit::Close(shown));
	} else {
		super::guard::close(app, super::guard::Target::Pane(id));
	}
}

/// The session's page takes what tab `tab`'s page reported, and every
/// window shows it (the shown tab's scrolling folds the phone's pill, and a
/// driven block's events record it too). The peek's page is its own: its
/// view shows it already.
fn page_event(app: &mut Tern, id: u64, tab: u64, event: &WebEvent) {
	if let WebEvent::Url(url) = event {
		navigating(id, url);
	}
	if id == super::quicklook::BLOCK {
		return;
	}
	let shown = app
		.session
		.pane(id)
		.and_then(Pane::tabs)
		.is_some_and(|tabs| tabs.shown_key() == tab);
	if shown {
		if let WebEvent::Scrolled { y, down } = *event {
			scrolled(app, id, y, down);
		}
		super::automation::page_event(app, id, event);
	}
	if app.session.web_event(id, tab, event) {
		app.render();
	}
}

/// The session's page goes there, and every window's web view with it
/// ([`load`]); the peek's own page goes there.
fn navigate(app: &mut Tern, id: u64, url: &str) {
	if id == super::quicklook::BLOCK {
		navigating(id, url);
		with_web(app, id, |ui, view| view.navigate(ui, url));
		return;
	}
	load(app, id, url);
}

/// A tab right after the opener's in a block with tabs, else a browser
/// block beside block `id` (beside its owner when it floats); a block
/// scripts drive only reports it.
pub(super) fn new_window(app: &mut Tern, id: u64, tab: u64, url: &str) {
	if super::automation::new_window(app, id, url) {
		return;
	}
	let tabbed = app
		.session
		.pane(id)
		.and_then(Pane::tabs)
		.is_some_and(|tabs| tabs.len() > 1);
	if tabbed && app.session.open_web_tab(id, url, tab) {
		app.render();
		return;
	}
	// The new window keeps its data in its opener's store.
	let profile = opener_profile(app, id);
	// The peek's page opens a browser block beside the block it peeks
	// from.
	let id = if id == super::quicklook::BLOCK {
		let Some(owner) = super::quicklook::owner(app) else {
			return;
		};
		super::quicklook::close(app);
		owner
	} else {
		id
	};
	open_beside(app, id, url, profile);
}

/// The session's tabs take `edit` (every window follows), and the block
/// takes focus. The peek's view applied it to its own tabs already.
pub(super) fn edit_tabs(app: &mut Tern, id: u64, edit: TabEdit) {
	if id == super::quicklook::BLOCK {
		return;
	}
	if app.session.focus_id() != Some(id) {
		app.session.focus(id);
	}
	app.session.edit_tabs(id, edit);
	app.render();
}

/// Applies a drop to both blocks together. Reparenting the page in this
/// window keeps its history; other windows follow the new tab's address.
fn transfer(app: &mut Tern, from: u64, key: u64, root: NodeId, at: usize) {
	let Some(src) = web(app, from) else {
		return;
	};
	let Some((to, dst)) = app
		.stage
		.registered_entries::<Browser>()
		.find_map(|(id, &view)| (view.root() == root).then_some((id, view)))
	else {
		return;
	};
	let Some((new, live)) = app.session.transfer_tab(from, key, to, at) else {
		return;
	};
	if live {
		dst.adopt(&mut app.ui, src, key, new);
	}
	app.session.focus(to);
	app.render();
}

/// The Web Inspector's page opens in a browser block beside block `id`; a
/// toast says where to inspect it when it has none.
fn inspect_beside(app: &mut Tern, id: u64, inspector: &WebInspector) {
	match inspector {
		WebInspector::Page(url) => {
			tracing::debug!(id, "browser inspector opening beside");
			let profile = opener_profile(app, id);
			open_beside(app, id, url, profile);
		},
		// The whole message: it says what to do (the sub-line keeps one
		// short line).
		WebInspector::Unavailable(why) => {
			stencil_kit::toast_level(&mut app.ui, stencil_kit::ToastLevel::Info, why, "");
		},
	}
}

/// Asks the worker ([`Predictions`]), started now the first time.
#[cfg(native)]
fn predict(app: &mut Tern, id: u64, text: &str) {
	let wake = app.service_wake(Capability::Predictions);
	if app.predictions.worker.is_none() {
		app.predictions.worker = start_predicting();
	}
	if let Some((asks, _)) = &app.predictions.worker {
		let _ = asks.send((id, text.to_owned(), wake));
	}
}

/// Starts the prediction worker; `None` when its thread does not start
/// (nothing is predicted).
#[cfg(native)]
fn start_predicting() -> Option<(Sender<Ask>, Receiver<Answer>)> {
	let (ask, asks) = flume::unbounded::<Ask>();
	let (answer, answers) = flume::unbounded();
	let spawned = stencil_thread::Builder::new("tern-predict", Qos::User).spawn(move || {
		let agent = predict_agent();
		while let Ok(mut latest) = asks.recv() {
			// Text typed meanwhile makes the older asks moot.
			while let Ok(newer) = asks.try_recv() {
				latest = newer;
			}
			let (id, text, wake) = latest;
			let _span = tracing::debug_span!("browser_predict").entered();
			// A failure keeps what the field lists.
			let queries = match predict_fetch(&agent, &text) {
				Ok(queries) => queries,
				Err(error) => {
					tracing::debug!(%error, "search predictions failed");
					continue;
				},
			};
			if answer.send((id, text, queries)).is_err() {
				return;
			}
			wake.wake();
		}
	});
	match spawned {
		Ok(_) => Some((ask, answers)),
		Err(error) => {
			tracing::warn!(%error, "cannot start the search prediction worker");
			None
		},
	}
}

/// The HTTP agent asking Google: rustls with the platform's trust store,
/// each request done within [`PREDICT_TIMEOUT`].
#[cfg(native)]
fn predict_agent() -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(PREDICT_TIMEOUT))
		.user_agent(format!("Tern/{}", crate::VERSION))
		.build();
	stencil_thread::ureq::agent(config)
}

/// The searches Google predicts for `text`.
#[cfg(native)]
fn predict_fetch(agent: &ureq::Agent, text: &str) -> Result<Vec<String>, ureq::Error> {
	let Some(url) = POLICY.predict_url(text) else {
		return Ok(Vec::new());
	};
	let mut response = agent.get(url).call()?;
	let answer = response
		.body_mut()
		.with_config()
		.limit(PREDICT_BYTES)
		.read_to_vec()?;
	Ok(predictions(&answer))
}

/// Lists the searches the worker predicted under the address fields that
/// asked (each drops what no longer matches its text).
#[cfg(native)]
fn poll(app: &mut Tern) {
	while let Some((id, text, queries)) = app
		.predictions
		.worker
		.as_ref()
		.and_then(|(_, answers)| answers.try_recv().ok())
	{
		if let Some(web) = web(app, id) {
			web.predicted(&mut app.ui, &text, queries);
		}
	}
}

/// Opens a browser block on `url` beside block `id` (beside its owner when
/// it floats), keeping its page in `profile`'s store.
fn open_beside(app: &mut Tern, id: u64, url: &str, profile: WebProfile) {
	app.session.new_browser_beside(id, url, profile);
	app.render();
}

/// The website data store browser view `id`'s page keeps its data in: its
/// block's, or the peek's own page's.
fn opener_profile(app: &mut Tern, id: u64) -> WebProfile {
	if id == super::quicklook::BLOCK {
		return web(app, id)
			.and_then(|web| web.page(&app.ui))
			.and_then(|page| app.ui.web_slot(page).map(|s| s.profile.clone()))
			.unwrap_or_default();
	}
	app.session
		.pane(id)
		.and_then(Pane::page)
		.map_or_default(|page| page.profile.clone())
}

/// Records only a web address's scheme and host, never credentials or its path.
pub(super) fn navigating(id: u64, url: &str) {
	if !tracing::enabled!(tracing::Level::DEBUG) {
		return;
	}
	if let Some((scheme @ ("http" | "https"), rest)) = url.split_once("://") {
		let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
		let host = authority.rsplit('@').next().unwrap_or("");
		tracing::debug!(id, scheme, host, "browser navigating");
	}
}

/// Points browser block `id`'s page at `url`: every window's web view loads
/// it, or, when this window's already shows that address (a web view never
/// loads the address it shows), reloads it as a browser does.
pub fn load(app: &mut Tern, id: u64, url: &str) {
	navigating(id, url);
	let page = web(app, id).and_then(|web| web.page(&app.ui));
	if let Some(page) = page
		&& app.ui.web_slot(page).is_some_and(|s| s.url == url)
	{
		app.ui.web_nav(page, WebNav::Reload);
		return;
	}
	app.session.navigate(id, url);
	app.render();
}

/// The browser block's stage registration. Its page keeps a still of itself
/// as the pane slides out; its page takes the keys natively, so the block
/// has no key target of its own.
pub(in crate::view) static FACTORY: super::block::Factory = super::block::Factory {
	accepts: |_, pane| pane.tabs().is_some(),
	prepare: None,
	mount:   |mut cx| {
		cx.chrome(Icon::Globe, "web");
		let id = cx.pane.id;
		let tabs = cx.pane.tabs().expect("a browser block");
		let ui = cx.ui;
		let view = mount(ui, cx.slots.body, id, tabs);
		let close = ui!(retain ui, view.toolbar() =>
			<button class="icon-btn kit-web-btn" title={Command::ClosePane.title()} aria-label={tr!("stage.stage.close_block")}><i:x/></button>
		);
		super::stage::closes(ui, close, id);
		Box::new(view)
	},
	sync:    Some(sync_page),
	detach:  Some(|app, id| {
		let Tern { ui, stage, .. } = app;
		if let Some(&web) = stage.registered::<Browser>(id) {
			web.with(ui, |ui, view| view.keep_still(ui));
		}
	}),
	focus:   None,
	fit:     None,
	head:    None,
	phone:   None,
};

/// Brings browser block `id`'s pages to its tabs. They follow the session
/// out of sight too: a page pointed elsewhere in a tab not shown, or a PiP
/// not placed, still loads.
fn sync_page(app: &mut Tern, id: u64) {
	let Tern { ui, stage, session, .. } = app;
	let (Some(&web), Some(tabs)) =
		(stage.registered::<Browser>(id), session.pane(id).and_then(Pane::tabs))
	else {
		return;
	};
	// Its store's name follows switches and session renames.
	let store = super::webdata::chip_label(session, id);
	// Its pages load from its host, named in its toolbar.
	let route = route(session, id);
	// Its host's files and `localhost` load from there.
	#[cfg(native)]
	let served = super::file::served::addresses(session, id);
	web.with(ui, |ui, view| {
		view.show(ui, tabs);
		// The phone's address capsule names the shown page's site.
		if let Some(fld) = ui.parent(view.field()) {
			label(ui, fld, tabs.shown());
		}
		view.show_profile(ui, store.as_deref());
		view.show_route(ui, route.as_ref().map(|(via, proxy)| (via.as_str(), proxy)));
		#[cfg(native)]
		for (_, page) in view.pages() {
			ui.set_web_addresses(page, served.as_ref());
		}
	});
}

/// Actions emitted by the phone's address capsule buttons.
#[derive(Clone, Copy)]
enum CapsuleAction {
	More(NodeId),
	ReloadOrStop,
	Overview,
}

/// Mounts browser block `id`'s view showing `tabs` into its pane body.
fn mount(ui: &mut Document, body: NodeId, id: u64, tabs: &Tabs) -> Browser {
	let view = BrowserView::mount(ui, body, tabs.clone());
	ui.attach_component_sheets(view.root(), BROWSER_HOST, &[super::stage::STAGE, PHONE]);
	#[cfg(target_os = "macos")]
	super::webext::dress(ui, view);
	receive(ui, view, id);
	ui.on_action::<CapsuleAction>(view.root(), move |doc, action| {
		let action = *action;
		super::defer(doc, move |app| match action {
			CapsuleAction::More(more) => actions(app, id, more),
			CapsuleAction::ReloadOrStop => reload_or_stop(app, id),
			CapsuleAction::Overview => overview(app, id),
		});
		true
	});
	ui.set_attr(view.field(), "title", Command::FocusAddress.title());
	ui.on(view.area(), EventKind::Magnify, move |doc, ev| {
		if ev.is_prevented() || doc.closest(ev.current, ".pip:not(.pip-expanded)").is_some() {
			return;
		}
		// The page checks for a prior claim. Snapshot before claiming the
		// original event against the window's font zoom.
		let mut ev_copy = ev.clone();
		if matches!(ev.phase, ScrollPhase::Began | ScrollPhase::Changed) {
			ev.prevent();
		}
		super::defer(doc, move |app| super::zoom::magnify_page(app, id, &mut ev_copy));
	});
	// The phone's address capsule, as Safari's: the page menu leads it,
	// the address is centered over the field while it doesn't have the
	// keys ([`label`]) and reload ends it (the CSS shows them there only).
	if let Some(fld) = ui.parent(view.field()) {
		// The capsule is the address's accessory: a press on what it holds
		// besides the field (the page menu, reload, the centered address,
		// the field's clear button while typing) acts without taking the
		// keys from the address, so its IME composition goes on; the field
		// itself, a true field, still takes focus when pressed.
		ui.set_attr(fld, "data-preserve-focus", "");
		let menu = ui!(retain ui, fld =>
			<button class="bw-menu tp-press tp-btn" aria-label={tr!("stage.browser.more")} title={tr!("stage.browser.more")}
				aria-haspopup="dialog"
				on:pointerdown={|_: &mut Document, ev: &mut Event| ev.stop()}
				on:click={|doc: &mut Document, ev: &mut Event| {
					doc.emit(ev.current, CapsuleAction::More(ev.current));
				}}><i:page-menu/></button>
		);
		ui.insert_before(fld, menu, Some(view.field()));
		let url = label(ui, fld, tabs.shown());
		swipe_tabs(ui, url, view, id);
		ui!(retain ui, fld =>
			<button class="bw-reload tp-press tp-btn" aria-label={tr!("stage.browser.reload")} title={tr!("stage.browser.reload")}
				on:pointerdown={|_: &mut Document, ev: &mut Event| ev.stop()}
				on:click={CapsuleAction::ReloadOrStop}><i:refresh/><i:x/></button>
		);
	}
	// The phone's Tabs button ends the toolbar: the tab overview.
	ui!(retain ui, view.toolbar() =>
		<button class="icon-btn kit-web-btn bw-tabs tp-press tp-btn" aria-label={tr!("stage.browser.tabs")} title={tr!("stage.browser.tabs")}
			aria-haspopup="dialog"
			on:pointerdown={|_: &mut Document, ev: &mut Event| ev.stop()}
			on:click={CapsuleAction::Overview}><i:tab-stack/></button>
	);
	// A tap on the shrunk pill brings it back before anything in it acts:
	// its press neither focuses the address nor reaches a button, and its
	// click only restores the pill.
	let root = view.root();
	ui.on_capture(view.toolbar(), EventKind::PointerDown, move |doc, ev| {
		if doc.has_class(root, "bw-short") {
			ev.stop();
			ev.prevent();
		}
	});
	ui.on_capture(view.toolbar(), EventKind::Click, move |doc, ev| {
		if doc.has_class(root, "bw-short") {
			doc.remove_class(root, "bw-short");
			ev.stop();
			ev.prevent();
		}
	});
	view
}

/// How far a swipe along the phone's address capsule travels (px) before it
/// shows the next or previous tab, as Safari's.
const SWIPE_TAB: f32 = 56.0;

/// A press on the phone's address capsule ([`swipe_tabs`]): where it
/// started and whether it moves along the capsule.
#[derive(Clone, Copy, Debug)]
struct Press {
	/// Where it started (window px).
	x:     f32,
	/// Where it started (window px).
	y:     f32,
	/// It moves along the capsule.
	along: bool,
}

/// The phone's address capsule (`url`, its centered address over the
/// field) of browser block `id`, as Safari's: a tap gives the field the
/// keys, a swipe along it shows the next tab (leftward) or the previous
/// one (rightward), the address following the finger meanwhile.
fn swipe_tabs(ui: &mut Document, url: NodeId, view: Browser, id: u64) {
	ui.on(url, EventKind::PointerDown, |doc, ev| {
		ev.stop();
		doc.set_pointer_capture(ev.current);
		doc.set_state(ev.current, Press { x: ev.x, y: ev.y, along: false });
	});
	ui.on(url, EventKind::PointerMove, move |doc, ev| {
		let Some(mut p) = doc.state::<Press>(ev.current).copied() else {
			return;
		};
		let (dx, dy) = (ev.x - p.x, ev.y - p.y);
		if !p.along
			&& dx.abs() > 10.0
			&& dx.abs() > dy.abs()
			&& view.view(doc).is_some_and(|v| v.pages().nth(1).is_some())
		{
			p.along = true;
			doc.set_state(ev.current, p);
		}
		if p.along {
			let zoom = doc.current_zoom(ev.current);
			doc.style(ev.current)
				.set(P::Transform, Transform::translate_x(dx / zoom));
		}
	});
	ui.on(url, EventKind::PointerUp, move |doc, ev| {
		let Some(p) = doc.take_state::<Press>(ev.current) else {
			return;
		};
		doc.style(ev.current).clear(P::Transform);
		let dx = ev.x - p.x;
		if !p.along {
			super::defer(doc, move |app| {
				if let Some(view) = web(app, id) {
					view.with(&mut app.ui, |ui, view| view.focus_address(ui));
				}
			});
			return;
		}
		if dx.abs() < SWIPE_TAB {
			return;
		}
		super::defer(doc, move |app| {
			let next = app.session.pane(id).and_then(Pane::tabs).and_then(|tabs| {
				let at = tabs.shown_index();
				let to = if dx < 0.0 { at + 1 } else { at.checked_sub(1)? };
				tabs.iter().nth(to).map(|(key, _)| key)
			});
			if let Some(key) = next {
				touch::haptic(app, Haptic::Selection);
				edit_tabs(app, id, TabEdit::Select(key));
			}
		});
	});
	ui.on(url, EventKind::PointerCancel, |doc, ev| {
		doc.take_state::<Press>(ev.current);
		doc.style(ev.current).clear(P::Transform);
	});
}

/// The phone's reload in the address capsule: stops a page loading, else
/// loads it again.
fn reload_or_stop(app: &mut Tern, id: u64) {
	let loading = app
		.session
		.pane(id)
		.and_then(Pane::page)
		.is_some_and(|page| page.loading.is_some());
	with_web(app, id, |ui, view| {
		if loading {
			ui.web_nav(view.page(), WebNav::Stop);
		} else {
			view.reload(ui);
		}
	});
}

/// The phone's Tabs button: browser block `id`'s tab overview, as Safari's.
fn overview(app: &mut Tern, id: u64) {
	with_web(app, id, |ui, view| view.show_overview(ui, true));
}

/// Opens a browser block on `url` (blank, with the address field focused,
/// while empty) beside the focused pane.
pub fn open(app: &mut Tern, url: &str) {
	let _span = tracing::debug_span!("browser_open").entered();
	tracing::debug!("browser block opening");
	navigating(0, url);
	app.session.new_browser(url, Where::Beside);
	app.render();
	if url.is_empty() {
		focus_field(app);
	}
}

/// Where browser block `id`'s pages load from and through what, for its
/// toolbar to name and its web view to use ([`Session::page_route`]):
/// `None` where they load from this machine, and wherever this window's
/// web views take no proxy (`stencil_platform::webview_proxies`: Windows,
/// iOS, Android, macOS before 14), which load them from here as before.
///
/// [`Session::page_route`]: crate::session::Session::page_route
#[cfg_attr(
	wasm,
	expect(clippy::missing_const_for_fn, reason = "native routes through webview proxies")
)]
pub(super) fn route(session: &crate::session::Session, id: u64) -> Option<(String, WebProxy)> {
	#[cfg(wasm)]
	{
		let _ = (session, id);
		None
	}
	#[cfg(native)]
	{
		if !stencil_platform::webview_proxies() {
			return None;
		}
		session.page_route(id)
	}
}

/// Opens web page `url` where web links open (Settings › General › Links,
/// [`crate::settings::Settings::link_target`]): a browser block beside the
/// focused pane, or the default browser.
pub fn open_link(app: &mut Tern, url: &str) {
	let focus = app.session.focus_id().unwrap_or_default();
	if super::github::route(app, focus, url) {
		return;
	}
	if app.session.settings.link_target == LinkTarget::Tern {
		open(app, url);
	} else {
		app.system.open_url(url);
	}
}

/// The pointer rests on link `url` in pane `id`: readies its server, so a
/// click loads its page without the lookup and handshakes.
///
/// Only when a click would open it in a browser block (a web address, links
/// opening in Tern: Settings › General › Links), in the store that block
/// would start in ([`Session::new_page_profile`]); not for a pane of
/// another host, whose pages load through it ([`route`]).
///
/// [`Session::new_page_profile`]: crate::session::Session::new_page_profile
pub fn warm_link(app: &mut Tern, id: u64, url: &str) {
	if !is_web(url) || app.session.settings.link_target != LinkTarget::Tern {
		return;
	}
	let host = crate::session::hosts::host_of(id);
	if !crate::session::hosts::on_this_machine(host) {
		return;
	}
	let Some(pane) = app.session.pane(id) else {
		return;
	};
	let profile = app.session.new_page_profile(&pane.dir.path, host);
	app.ui.warm_web(&profile, url);
}

/// The URL the focused pane offers to open: its selection, when it is an
/// address.
pub fn offered(app: &Tern) -> Option<String> {
	app.session
		.focused()
		.and_then(|p| p.term.as_ref())
		.and_then(|t| t.screen().selection_text())
		.and_then(|text| address(&text))
}

/// Gives the focused browser block's address field keyboard focus, its text
/// selected (⌘L).
pub fn focus_field(app: &mut Tern) {
	if let Some(id) = app.session.focus_id() {
		with_web(app, id, |ui, view| view.focus_address(ui));
	}
}

/// Runs browser key `key` on the focused browser block.
///
/// Back or forward through its page's history (⌘[ ⌘], PCs Alt+← Alt+→:
/// `browser.back`, `browser.forward`), reload (⌘R, PCs Ctrl+R and F5:
/// `browser.reload`), find on the page (PCs Ctrl+F: `browser.find`, the
/// window's find bar), and in a block with tabs Chrome's tab keys: a new tab
/// (⌘T, PCs Ctrl+T), close the shown one (⌘W, PCs Ctrl+W), the next or
/// previous one (⌃Tab ⌃⇧Tab).
pub fn run(app: &mut Tern, key: BrowserKey) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	if key == BrowserKey::Find {
		super::find::open(app);
		return;
	}
	let Some(Some(edit)) = with_web(app, id, |ui, view| {
		let tabs = view.tabs();
		let (shown, at, count) = (tabs.shown_key(), tabs.shown_index(), tabs.len());
		let step = |by: usize| tabs.iter().nth((at + by) % count).map(|(key, _)| key);
		Some(match key {
			BrowserKey::Back => {
				ui.web_nav(view.page(), WebNav::Back);
				return None;
			},
			BrowserKey::Forward => {
				ui.web_nav(view.page(), WebNav::Forward);
				return None;
			},
			BrowserKey::Reload => {
				view.reload(ui);
				return None;
			},
			// Opened above: the find bar is the window's.
			BrowserKey::Find => return None,
			BrowserKey::NewTab => TabEdit::New,
			BrowserKey::CloseTab => TabEdit::Close(shown),
			BrowserKey::NextTab => TabEdit::Select(step(1).unwrap_or(shown)),
			BrowserKey::PrevTab => TabEdit::Select(step(count - 1).unwrap_or(shown)),
		})
	}) else {
		return;
	};
	edit_tabs(app, id, edit);
	if key == BrowserKey::NewTab {
		with_web(app, id, |ui, view| view.focus_address(ui));
	}
}

/// Whether the focused block is a browser block with tabs, where Chrome's
/// tab keys act on them ([`BrowserKey::on_tabs`]).
pub fn tabbed(app: &Tern) -> bool {
	app.session
		.focused()
		.and_then(Pane::tabs)
		.is_some_and(|tabs| tabs.len() > 1)
}

/// Opens the focused browser block's Web Inspector (⌥⌘I, F12).
pub fn inspect(app: &mut Tern) {
	if let Some(id) = app.session.focus_id() {
		with_web(app, id, |ui, view| {
			tracing::debug!("browser inspector requested");
			view.inspect(ui);
		});
	}
}

/// Whether `url` is a web address (`http:` or `https:`), what a browser
/// block shows.
pub fn is_web(url: &str) -> bool {
	url.split_once(':').is_some_and(|(scheme, _)| {
		scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
	})
}

/// Opens `url`, a page of remote host `host`'s `localhost`, in the default
/// browser through a port of this machine's loopback
/// ([`Session::forward_page`](crate::session::Session::forward_page)). A
/// toast says when that is not the page's own port, and why it failed.
#[cfg(desktop)]
pub fn open_forwarded(app: &mut Tern, host: HostId, url: &str) {
	let toast = match app.session.forward_page(host, url) {
		Ok(page) => {
			app.system.open_url(page.url);
			if !page.fresh || page.local == page.port {
				return;
			}
			Toast {
				level: ToastLevel::Info,
				text:  tr!("stage.browser.port_unavailable", port = Arg::display(&page.port)),
				sub:   tr!("stage.browser.opened_on_port", port = Arg::display(&page.local)),
				pane:  None,
			}
		},
		Err(error) => {
			tracing::warn!(error = %error, "cannot forward a page to the default browser");
			Toast {
				level: ToastLevel::Error,
				text:  tr!("stage.browser.forward_failed").into_owned(),
				sub:   error.to_string(),
				pane:  None,
			}
		},
	};
	app.session.out.toast(toast);
	app.render();
}

/// Whether the focused pane is a browser block.
pub fn focused(app: &Tern) -> bool {
	app.session.focused().is_some_and(|p| p.page().is_some())
}

/// The phone: browser block `id`'s page scrolled down (`down`, being read)
/// or back up. Reading shrinks the address pill to a line holding the
/// page's host, centered; scrolling up brings it back.
fn reading(app: &mut Tern, id: u64, down: bool) {
	if !super::phone::on(app) {
		return;
	}
	if let Some(view) = web(app, id) {
		let root = view.root();
		app.ui.toggle_class(root, "bw-short", down);
	}
}

/// The phone capsule's site of browser block `view` showing `page`
/// (`.bw-url`), centered over the field while the field doesn't have the
/// keys, as Safari names it; reload turns stop while the page loads
/// (`.bw-loading`). A blank page leaves the field's placeholder showing
/// (`.bw-lab` off). The stage keeps it in step on every render.
fn label(ui: &mut Document, fld: NodeId, page: &Page) -> NodeId {
	// Safari's capsule names the site alone; the field has the whole
	// address once it takes the keys.
	let text = if page.url.is_empty() {
		String::new()
	} else {
		page.site()
	};
	ui.toggle_class(fld, "bw-lab", !text.is_empty());
	ui.toggle_class(fld, "bw-loading", page.loading.is_some());
	ui!(retain ui, fld => <span class="bw-url" aria-hidden="true">{text}</span>)
}

/// The first element under `root` matching `selector`: a part of the
/// phone's toolbar.
#[cfg(native)]
fn part(ui: &Document, root: NodeId, selector: &str) -> Option<NodeId> {
	ui.query_all_in(root, selector)
		.ok()
		.and_then(|found| found.first().copied())
}

/// How far down a page is read (CSS px) before its pill shrinks: nearer
/// the top it stays whole.
const SHRINK_AFTER: f64 = 48.0;

/// Browser block `id`'s page scrolled to `y` (CSS px), `down` or up
/// ([`WebEvent::Scrolled`]): reading down past [`SHRINK_AFTER`] shrinks the
/// phone's pill, scrolling up or back near the top brings it back.
fn scrolled(app: &mut Tern, id: u64, y: f64, down: bool) {
	let shrink = down && y > SHRINK_AFTER;
	let short = app
		.stage
		.registered::<Browser>(id)
		.is_some_and(|v| app.ui.has_class(v.root(), "bw-short"));
	if shrink != short {
		reading(app, id, shrink);
	}
}

/// The address of browser block `id`'s page.
fn url_of(app: &Tern, id: u64) -> String {
	app.session
		.pane(id)
		.and_then(Pane::page)
		.map_or_default(|page| page.url.clone())
}

/// The phone's page menu of browser block `id` (`more`: its button), as
/// Safari's: Forward (while the page can go forward; the capsule holds
/// back and reload), Find on page, Copy link, Share…, Open in Safari,
/// Website data and Web Inspector.
fn actions(app: &mut Tern, id: u64, more: NodeId) {
	let forward = app
		.session
		.pane(id)
		.and_then(Pane::page)
		.is_some_and(|page| page.forward);
	let url = url_of(app, id);
	let title = app
		.session
		.pane(id)
		.and_then(Pane::page)
		.map(|page| page.title.clone())
		.filter(|t| !t.is_empty())
		.unwrap_or_else(|| tr!("stage.browser.page").into_owned());
	let store = super::webdata::chip_label(&app.session, id);
	let site = app
		.session
		.pane(id)
		.and_then(Pane::page)
		.map_or_default(|page| page.site());
	let spec = Spec::new(title)
		.sub(site)
		.dismiss(Dismiss::Done)
		.at(Detent::Medium)
		.class("bw-actions");
	phone_sheet::open(app, spec, move |app, parts| {
		let ui = &mut app.ui;
		let page = phone_sheet::group(ui, parts.page, &tr!("stage.browser.page"));
		if forward {
			Row::new(tr!("stage.browser.forward"))
				.icon(Icon::ArrowRight)
				.key("forward")
				.on_click(move |doc| {
					super::defer(doc, move |app| {
						phone_sheet::close(app);
						if let Some(page) = web(app, id).and_then(|web| web.page(&app.ui)) {
							app.ui.web_nav(page, WebNav::Forward);
						}
					});
				})
				.mount(ui, page);
		}
		Row::new(tr!("stage.browser.find_on_page"))
			.icon(Icon::Search)
			.key("find")
			.on_click(move |doc| {
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					app.session.focus(id);
					super::find::open(app);
				});
			})
			.mount(ui, page);
		let share = phone_sheet::group(ui, parts.page, &tr!("stage.browser.share"));
		let link = url.clone();
		Row::new(tr!("stage.browser.copy_link"))
			.icon(Icon::Link)
			.key("copy")
			.on_click(move |doc| {
				let link = link.clone();
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					app.ui.copy(link.clone());
					stencil_kit::toast(&mut app.ui, &tr!("stage.browser.copied"), &link);
				});
			})
			.mount(ui, share);
		let link = url.clone();
		Row::new(tr!("stage.browser.share_2"))
			.icon(Icon::Share)
			.key("share")
			.on_click(move |doc| {
				let link = link.clone();
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					let r = app.ui.rect(more).raw();
					let data = ShareData { urls: vec![link.clone()], ..ShareData::default() };
					app.system.share(data, r);
				});
			})
			.mount(ui, share);
		let link = url.clone();
		// Android has no Safari: name the system browser the link opens in.
		let outside = if cfg!(target_os = "android") {
			tr!("phone.path_preview.open_in_browser")
		} else {
			tr!("stage.browser.open_in_safari")
		};
		Row::new(outside)
			.icon(Icon::Compass)
			.key("outside")
			.on_click(move |doc| {
				let link = link.clone();
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					open_outside(app, id, &link);
				});
			})
			.mount(ui, share);
		let tools = phone_sheet::group(ui, parts.page, &tr!("stage.browser.tools"));
		if let Some(store) = store {
			Row::new(tr!("stage.browser.website_data"))
				.icon(Icon::Globe)
				.value(store)
				.chevron()
				.key("data")
				.on_click(move |doc| {
					super::defer(doc, move |app| {
						phone_sheet::close(app);
						super::webdata::menu(app, id, more);
					});
				})
				.mount(ui, tools);
		}
		Row::new(tr!("stage.browser.web_inspector"))
			.icon(Icon::Code)
			.key("inspector")
			.on_click(move |doc| {
				super::defer(doc, move |app| {
					phone_sheet::close(app);
					if let Some(view) = web(app, id) {
						view.with(&mut app.ui, |ui, view| view.inspect(ui));
					}
				});
			})
			.mount(ui, tools);
	});
}

/// Whether one of Tern's overlays holds the keyboard over the stage, so no
/// page may take it. (Where an overlay paints over a page, the window's
/// driver covers that page by itself.)
fn overlay_open(app: &Tern) -> bool {
	app.ui.layer_owns_keys()
		|| super::phone_sheet::is_open(app)
		|| super::palette::is_open(app)
		|| super::search::is_open(app)
		|| super::menus::is_open(app)
		|| super::picker::is_open(app)
		|| super::theme_picker::is_open(app)
		|| super::inbox::is_open(app)
		|| super::quicklook::is_open(app)
		|| super::lightbox::is_open(app)
		|| super::annotate::is_open(app)
		|| super::hud::is_open(app)
		|| super::hosts::popover_open(app)
		|| super::hosts::dialog_open(app)
		|| git_covers(app)
		|| sheet_covers(app)
		|| app.pane_drag.dragging().is_some()
}

/// Whether the stage shows where web views must not: the tab peek or
/// Mission Control pushes it aside (their thumbnails draw its pages'
/// stills, as they showed), or a screen transition plays over the window.
fn away(app: &Tern) -> bool {
	super::peek::is_open(app) || stencil_effects::screen::playing(&app.ui).is_some()
}

/// Whether a git form dialog or commit peek is open.
const fn git_covers(app: &Tern) -> bool {
	super::git::dialog::is_open(app) || super::git::peek::root(app).is_some()
}

/// Whether the Connect from mobile or the Cloud environment sheet is open
/// (the platforms without one have neither).
#[cfg(desktop)]
const fn sheet_covers(app: &Tern) -> bool {
	super::pair::is_open(app) || super::cloud_env::is_open(app)
}

/// Neither sheet exists on the web, iOS and Android.
#[cfg(not(desktop))]
const fn sheet_covers(_: &Tern) -> bool {
	false
}

/// Applies Tern's policy to the web views on the stage before the window
/// syncs them.
///
/// Every one hides while the stage is away or another tab shows, except
/// pages scripts drive, which stay live out of sight
/// ([`super::automation::keep_live`]); whatever paints over a page covers it
/// by itself (the window's driver blurs its still in). Keyboard focus goes
/// to the focused browser block's page unless its address field, the find
/// bar, an overlay or a key sequence under way holds it, else back to the
/// document. Browser pages zoom by the
/// font size's `--tn-zoom` times the block's own page zoom. A block's pages,
/// shown or not, may open popups of their own (sign-in ones need their
/// `window.opener`) unless scripts drive it: those only report them
/// ([`new_window`]).
pub fn sync(app: &mut Tern) {
	let _span = tracing::trace_span!("browser_sync").entered();
	// The find bar floating over the focused block keeps the keys it holds,
	// and the window takes the next key of a sequence a chord began (a page
	// with the keyboard would type `h` of `ctrl+b>h`).
	let overlay =
		overlay_open(app) || super::find::has_focus(app) || super::keys::sequence_under_way(&app.ui);
	let away = away(app);
	let focus = app.session.focus_id();
	let zoom = super::zoom::factor(app);
	let Tern { ui, stage, session, automation, .. } = app;
	let root = stage.root();
	for i in 0..ui.native_slots().len() {
		let page = ui.native_slots()[i].node;
		if ui.web_slot(page).is_none() {
			continue;
		}
		if ui.ancestors(page).any(|a| a == root) {
			ui.set_web_hidden(page, away);
		}
	}
	// Two browser blocks side by side trade tabs by dragging (not one
	// scripts drive: its tabs are the script's).
	let peers = stage.laid().is_some_and(|(_, panes)| {
		panes
			.iter()
			.filter(|(id, _)| stage.registered::<Browser>(*id).is_some())
			.nth(1)
			.is_some()
	});
	for (id, &web) in stage.registered_entries::<Browser>() {
		let want = !overlay && !away && focus == Some(id) && ui.focused() != Some(web.field());
		let tabs = session.pane(id).and_then(Pane::tabs);
		let driven = automation.drives(id);
		web.with(ui, |ui, view| {
			view.allow_transfers(peers && !driven);
			let shown = view.page();
			for (tab, page) in view.pages() {
				ui.web_focus(page, want && page == shown);
				ui.set_web_popups(page, !driven);
				let own = tabs
					.and_then(|tabs| tabs.get(tab))
					.map_or(1.0, |page| page.zoom);
				ui.set_web_page_zoom(page, zoom * own);
			}
		});
	}
	// File blocks showing video or audio in the platform's player:
	// keys go to the page while the block has focus and no field of the
	// block (location, find) holds them.
	for (id, file) in stage.registered_entries::<stencil_editor::FileHandle>() {
		if let Some(view) = file.view(ui)
			&& let Some(external) = view.external().and_then(|handle| handle.get(ui))
		{
			let page = external.page();
			let want = !overlay
				&& !away
				&& focus == Some(id)
				&& view.mode() == stencil_code::Mode::External
				&& !view.editing_location(ui);
			ui.web_focus(page, want);
		}
	}
	super::automation::keep_live(app);
}

/// A `browser` world command.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Opens a browser block on an address or search beside the focused pane.
	///
	/// Without one the block opens blank, its address field focused.
	#[op("browser open [{address}]")]
	Open(Option<String>),
	/// Focuses the focused browser block's address field (⌘L).
	#[op("browser address")]
	Address,
	/// Opens the focused browser block's ⋯ sheet (the phone).
	#[op("browser actions")]
	Actions,
}

impl Script {
	/// Runs it.
	#[cfg(native)]
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		match self {
			Self::Open(input) => {
				let url = input
					.as_deref()
					.and_then(|input| POLICY.target(input))
					.unwrap_or_default();
				open(app, &url);
			},
			Self::Address => {
				app.render();
				focus_field(app);
			},
			Self::Actions => {
				// The page menu leads the address capsule ([`mount`]).
				let more = app.session.focus_id().and_then(|id| {
					let root = web(app, id)?.root();
					Some((id, part(&app.ui, root, ".bw-menu")?))
				});
				let Some((id, more)) = more else {
					return Err(CommandError::Failed(
						tr!("stage.browser.no_browser_block_has_focus").into_owned(),
					));
				};
				actions(app, id, more);
			},
		}
		Ok(Settle::After(SETTLED_MS))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	#[test]
	fn the_font_size_keys_zoom_the_focused_browser_page() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://example.com/", Where::Tab);
		app.render();
		let zoom = |app: &mut Tern| {
			sync(app);
			let page = web(&app, id)
				.and_then(|web| web.page(&app.ui))
				.expect("the block's view");
			app.ui.web_slot(page).expect("its web view").page_zoom
		};
		let before = zoom(&mut app);
		Command::FontUp.run(&mut app);
		let after = zoom(&mut app);
		assert!(after > before, "⌘+ zooms the page ({before} → {after})");
		assert_eq!(after, super::super::zoom::factor(&app), "as the window's chrome");
		Command::FontReset.run(&mut app);
		assert_eq!(zoom(&mut app), 1.0, "⌘0 sets it back");
	}

	/// tern-sdk#423: ⌘F over a browser block takes the keys from the page,
	/// so typing searches instead of running the page's own shortcuts.
	#[test]
	fn the_find_bar_takes_the_keys_from_the_focused_page() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://example.com/", Where::Tab);
		app.render();
		let focused = |app: &mut Tern| {
			sync(app);
			let page = web(app, id)
				.and_then(|web| web.page(&app.ui))
				.expect("the block's view");
			app.ui.web_slot(page).expect("its web view").focused
		};
		assert!(focused(&mut app), "the focused block's page has the keys");
		Command::Find.run(&mut app);
		app.render();
		assert!(super::super::find::has_focus(&app), "⌘F focuses the find field");
		assert!(!focused(&mut app), "the page gives up the keys to the find field");
	}

	/// ⌘W over a browser block asks first; the page gives the keys to the
	/// question, else macOS sends Return to the page instead of Close. Esc
	/// hands them back to the page, not to the block focused before it.
	#[test]
	fn the_close_question_borrows_the_keys_of_the_focused_page() {
		let settings = Settings {
			shell: String::from("/bin/sh"),
			confirm_close: crate::settings::ConfirmClose::Always,
			..Default::default()
		};
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let other = app.session.new_browser("https://example.org/", Where::Tab);
		let id = app
			.session
			.new_browser("https://example.com/", Where::Beside);
		app.render();
		// The address field of the block beside it typed last; a click in
		// the page focuses the block, not an element.
		let field = web(&app, other).expect("the other block's view").field();
		app.ui.focus(field);
		app.render();
		app.session.focus(id);
		app.render();
		let focused = |app: &mut Tern| {
			sync(app);
			let page = web(app, id)
				.and_then(|web| web.page(&app.ui))
				.expect("the block's view");
			app.ui.web_slot(page).expect("its web view").focused
		};
		assert!(focused(&mut app), "the focused block's page has the keys");
		Command::ClosePane.run(&mut app);
		app.render();
		assert!(app.ui.layer_owns_keys(), "⌘W asks first");
		assert!(!focused(&mut app), "the page gives up the keys to the question");
		app.ui.dismiss_top_layer();
		app.render();
		let mine = app.stage.pane_root(id);
		assert!(
			app.ui
				.focused()
				.is_none_or(|f| app.ui.closest(f, ".tn-pane") == mine),
			"Esc gives no other block the keys"
		);
		assert_eq!(app.session.focus_id(), Some(id), "Esc stays on the block");
		assert!(focused(&mut app), "the page takes the keys back");
	}

	#[test]
	fn the_pages_scroll_shrinks_the_phones_address_pill_and_not_the_desktops() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(390.0, 844.0, 3.0);
		let id = app
			.session
			.new_browser("https://www.example.com/a/b", Where::Tab);
		app.render();
		let short = |app: &mut Tern, y: f64, down: bool| {
			page_event(app, id, 0, &WebEvent::Scrolled { y, down });
			let root = web(&app, id).expect("the block's view").root();
			app.ui.has_class(root, "bw-short")
		};
		assert!(!short(&mut app, 640.0, true), "the desktop keeps its toolbar");
		super::super::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		assert!(!short(&mut app, 20.0, true), "near the top the pill stays whole");
		assert!(short(&mut app, 640.0, true), "reading down shrinks it");
		let field = web(&app, id).expect("the block's view").field();
		let fld = app.ui.parent(field).expect("the field's box");
		let label = app
			.ui
			.children(fld)
			.iter()
			.copied()
			.find(|&n| app.ui.has_class(n, "bw-url"))
			.expect("the pill's centered address");
		assert_eq!(app.ui.text_content(label), "example.com", "the host alone");
		assert!(short(&mut app, 1280.0, true), "reading on keeps it short");
		assert!(!short(&mut app, 900.0, false), "scrolling up brings it back");
		assert_eq!(app.ui.text_content(label), "example.com", "the site, as Safari names it");
	}

	#[test]
	fn the_divider_between_two_pages_covers_neither_and_stays_in_reach() {
		let settings = Settings {
			shell: String::from("/bin/sh"),
			layout: crate::settings::Layout::Rail,
			..Default::default()
		};
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.ui.set_viewport(1280.0, 800.0, 2.0);
		let left = app.session.new_browser("https://a.example/", Where::Tab);
		let right = app.session.new_browser("https://b.example/", Where::Beside);
		app.render();
		let (mut layers, mut holes) = (Vec::new(), Vec::new());
		app.ui.native_layers(&mut layers, &mut holes);
		for id in [left, right] {
			let page = web(&app, id)
				.and_then(|web| web.page(&app.ui))
				.expect("the block's view");
			let layer = layers
				.iter()
				.find(|l| l.node == page)
				.expect("its web view");
			let rect = layer.rect.expect("it shows");
			// Something listed as covering it would hide the page behind a
			// blurred still for as long as the split lasts.
			assert!(
				!layer.occluded(),
				"page {id} at {rect:?} is covered by {:?}",
				&holes[layer.occluders.clone()]
			);
			assert!(
				holes[layer.holes.clone()]
					.iter()
					.any(|h| h.rect.h >= rect.h && h.rect.w < 10.0),
				"page {id} leaves the divider at its edge showing and in reach"
			);
		}
	}

	#[test]
	fn a_pinched_page_zooms_alone_on_top_of_the_font_size() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://example.com/", Where::Tab);
		app.render();
		let zoom = |app: &mut Tern| {
			sync(app);
			let page = web(&app, id)
				.and_then(|web| web.page(&app.ui))
				.expect("the block's view");
			app.ui.web_slot(page).expect("its web view").page_zoom
		};
		let factor = super::super::zoom::factor;
		let font = app.session.settings.font_size;
		assert!(app.session.set_page_zoom(id, 1.5));
		assert_eq!(zoom(&mut app), factor(&app) * 1.5, "the page zooms");
		assert_eq!(app.session.settings.font_size, font, "the window does not");
		Command::FontUp.run(&mut app);
		assert!(app.session.settings.font_size > font);
		assert_eq!(zoom(&mut app), factor(&app) * 1.5, "⌘+ still zooms it with the window");
	}

	/// Sign-in popups need windows of the engine's own, but none may open
	/// from a block a script works in: driving it takes them from every tab,
	/// not only the one the script sees.
	#[cfg(native)]
	#[test]
	fn a_blocks_tabs_open_popups_of_their_own_only_while_no_script_drives_it() {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let id = app.session.new_browser("https://a.example/", Where::Tab);
		assert!(app.session.open_web_tab(id, "https://b.example/", 0));
		app.render();
		let popups = |app: &mut Tern| -> Vec<bool> {
			sync(app);
			web(app, id)
				.and_then(|web| web.view(&app.ui))
				.expect("the block's view")
				.pages()
				.map(|(_, page)| app.ui.web_slot(page).expect("its web view").popups)
				.collect()
		};
		let lua = mlua::Lua::new();
		let script = |app: &mut Tern, op: &serde_json::Value| {
			super::super::automation::call(app, &lua, 1, op);
			app.automation.drives(id)
		};
		assert_eq!(popups(&mut app), [true, true]);
		let drive = serde_json::json!({ "op": "dialogs", "block": id, "policy": "default" });
		assert!(script(&mut app, &drive));
		assert_eq!(popups(&mut app), [false, false], "nor does the tab out of sight");
		assert!(!script(&mut app, &serde_json::json!({ "op": "release", "block": id })));
		assert_eq!(popups(&mut app), [true, true], "the pages are the user's again");
	}
}

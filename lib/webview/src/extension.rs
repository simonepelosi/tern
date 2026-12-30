//! [`WebViews`]: the `stencil-window` extension that keeps a document's web
//! view slots ([`WebSlot`](crate::WebSlot)) in step with the window's native
//! web views ([`Views`]), delivers what pages report and hands the app's
//! calls to its pages.

#[cfg(native)]
use std::collections::VecDeque;

#[cfg(native)]
use stencil_platform::WebAnswer;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use stencil_platform::menu::Command;
use stencil_platform::{Event, Host, WebViewEvent, WebViewId};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use stencil_ui::gfx::Vec2;
use stencil_ui::{
	Document, NodeId,
	gfx::{ImageData, ImageFormat},
};
use stencil_window::{Doc, Extension, Lent, Synced};
#[cfg(native)]
use {
	serde_json::{Map, Value as Json},
	stencil_window::{
		Driver,
		grammar::{CommandSet, Token},
	},
};

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::page_menu::{PageAction, PageMenu};
use crate::{
	HasWebViews, WebDocument, WebEvent, WebReport, WebService,
	convert::{self, WebIn},
	screen, slot,
	views::{Caps, Views},
};

/// How many page reports a window keeps for `webreports`.
#[cfg(native)]
const WEB_REPORTS: usize = 500;

/// The web views of one document, as an extension every app showing pages
/// registers (`#[app(extensions = [..., stencil_webview::WebViews])]`): see
/// the [crate docs](crate).
pub struct WebViews {
	/// The window's native views.
	views:    Views,
	/// The last call id the control channel's `webcall` gave out.
	#[cfg(native)]
	calls:    u64,
	/// The `webcall` whose answer the control channel waits for.
	#[cfg(native)]
	awaiting: Option<u64>,
	/// The answer to a `webcall` that arrived last.
	#[cfg(native)]
	answer:   Option<(u64, Result<WebAnswer, String>)>,
	/// The latest reports of the document's driven pages, oldest first.
	#[cfg(native)]
	reports:  VecDeque<(NodeId, Json)>,
	/// The context menu a page asked for, until the window takes it
	/// ([`Extension::menu`]).
	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	asked:    Option<PageMenu>,
	/// The page's context menu the window shows: its row goes to the page.
	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	shown:    Option<PageMenu>,
}

#[cfg_attr(
	wasm,
	expect(clippy::derivable_impls, reason = "native starts call ids past the driver's")
)]
impl Default for WebViews {
	fn default() -> Self {
		Self {
			views: Views::default(),
			#[cfg(native)]
			calls: crate::call::DRIVER_CALLS,
			#[cfg(native)]
			awaiting: None,
			#[cfg(native)]
			answer: None,
			#[cfg(native)]
			reports: VecDeque::new(),
			#[cfg(any(target_os = "linux", target_os = "macos", windows))]
			asked: None,
			#[cfg(any(target_os = "linux", target_os = "macos", windows))]
			shown: None,
		}
	}
}

impl<D: Doc> Extension<D> for WebViews {
	fn synced(&mut self, cx: &mut Synced<'_>) -> bool {
		match cx.host.as_deref_mut() {
			Some(host) => self.sync(host, &mut cx.doc),
			None => answer_headless(&mut cx.doc),
		}
	}

	fn host_event(
		&mut self,
		host: Option<&mut Host>,
		mut doc: Lent<'_>,
		event: Event,
	) -> Result<bool, Event> {
		match event {
			Event::WebView { id, event } => {
				// A page's frame draws with the window's next; the still a
				// cover waits for covers the page in the frame after.
				let redraw = match &event {
					WebViewEvent::Frame(_) => true,
					WebViewEvent::Snapshot(_) => self.views.covering(),
					_ => false,
				};
				let took = self.web_event(&mut doc, id, event);
				if redraw && let Some(host) = host {
					host.request_frame();
				}
				Ok(took)
			},
			other => Err(other),
		}
	}

	fn stage(&mut self, host: &Host, doc: &mut Document, now: f64) -> bool {
		self.views.stage(doc, Caps::of(host), now)
	}

	fn present(&mut self, host: &mut Host, now: f64) {
		self.views.push(host);
		if self.views.overdue(now) {
			host.request_frame();
		}
	}

	fn presented(&mut self, host: &Host, shown: bool) {
		self.views.committed(shown && host.webviews_in_step());
	}

	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	fn menu(&mut self) -> Option<(stencil_platform::Menu, Vec2)> {
		let page = self.asked.take()?;
		let menu = page.menu();
		let at = page.what.at;
		self.shown = Some(page);
		Some((menu, at))
	}

	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	fn menu_ended(&mut self, host: &mut Host, mut doc: Lent<'_>, chosen: Option<&Command>) {
		if let Some(page) = self.shown.take()
			&& let Some(chosen) = chosen
		{
			self.run_page_menu(host, &mut doc, &page, chosen);
		}
	}

	#[cfg(native)]
	fn commands(&self) -> Option<CommandSet> {
		Some(crate::commands::COMMANDS)
	}

	#[cfg(native)]
	fn command(
		&mut self,
		driver: &mut dyn Driver,
		line: &str,
		words: &[Token],
	) -> Result<Option<Json>, String> {
		self.awaiting = None;
		match words.first().map(|t| t.text.as_str()) {
			Some("webview") => crate::commands::webview(driver, &words[1..]),
			Some("webcall") => self.webcall(driver, line),
			Some("webreports") => self.webreports(driver, line),
			head => Err(stencil_i18n::tr!("error.command", command = head.unwrap_or(""))),
		}
	}

	#[cfg(native)]
	fn awaits(&self) -> bool {
		self.awaiting.is_some()
	}

	#[cfg(native)]
	fn reply(&mut self, _driver: &mut dyn Driver) -> Option<Result<Option<Json>, String>> {
		let call = self.awaiting?;
		if self.answer.as_ref().is_none_or(|(id, _)| *id != call) {
			return None;
		}
		self.awaiting = None;
		let (_, result) = self.answer.take()?;
		Some(result.map(|a| Some(crate::call::answer_json(a))))
	}

	#[cfg(native)]
	fn stats(&mut self, doc: &mut Document, stats: &mut Map<String, Json>) {
		stats.insert(String::from("webviews"), crate::commands::webviews_json(doc));
		if let Some(e) = self.views.evidence() {
			// Frames that committed web view geometry, how many presented in
			// the same transaction, and the frame ids of the last commit and
			// of the present it went out with (equal when in step).
			stats.insert(
				String::from("webGeometry"),
				serde_json::json!({
					"commits": e.commits,
					"inStep": e.in_step,
					"commitFrame": e.commit_at,
					"presentFrame": e.present_at,
				}),
			);
		}
	}
}

impl WebViews {
	/// After every event, wake and frame of a window: brings its native
	/// views in step with the document ([`Views::sync`]), tells elements
	/// whose Web Inspector opened elsewhere where it is, then reports the
	/// views that opened and hands the app's queued calls to their pages.
	/// Returns whether a frame is needed to place new views.
	fn sync(&mut self, host: &mut Host, doc: &mut Lent<'_>) -> bool {
		let placing = self.views.sync(host, doc.ui());
		for (node, inspector) in self.views.take_inspectors() {
			let event = WebEvent::Inspector(convert::web_inspector(inspector));
			if deliver(doc, node, event) {
				host.request_frame();
			}
		}
		self.push_calls(host, doc);
		placing
	}

	/// Tells the app which elements' web views just opened, then hands its
	/// queued web calls to their pages, answering at once the ones the host
	/// answers without the page (an element showing no page among them).
	/// Calls to a page still to be made ([`Views::waiting`]) stay queued.
	/// Calls queued in answer go out in the same round; ones left after a
	/// few rounds wait for the next frame.
	fn push_calls(&mut self, host: &mut Host, doc: &mut Lent<'_>) {
		/// Rounds of calls queued in answer to answers before the rest waits.
		const ROUNDS: usize = 8;
		for node in self.views.take_opened() {
			self.report(doc, node, WebReport::Opened);
		}
		for (node, call) in self.views.take_orphans() {
			let result = Err(stencil_i18n::tr!("error.closed").into_owned());
			self.report(doc, node, WebReport::Answer { call, result });
		}
		for _ in 0..ROUNDS {
			let Some(calls) = app(doc).and_then(HasWebViews::web_calls) else {
				return;
			};
			let queued = calls.take(self.views.waiting());
			if queued.is_empty() {
				return;
			}
			for (node, call, op) in queued {
				let answered = match self.views.id_of(node) {
					Some(id) => {
						let answer = host.webview_call(id, call, op);
						if answer.is_none() {
							self.views.await_answer(id, node, call);
						}
						answer
					},
					None => Some(Err(stencil_i18n::tr!("error.missing").into_owned())),
				};
				if let Some(result) = answered {
					self.report(doc, node, WebReport::Answer { call, result });
				}
			}
		}
		host.request_frame();
	}

	/// Web view `id` reported `event`: to the element it fills. A still
	/// becomes an image of the document the element owns (dropped again
	/// when the element is gone). Returns whether it was taken.
	fn web_event(&mut self, doc: &mut Lent<'_>, id: WebViewId, event: WebViewEvent) -> bool {
		let Some(node) = self.views.node(id) else {
			return false;
		};
		let event = match convert::web_event(event) {
			WebIn::Event(event) => event,
			WebIn::Report(report) => {
				if let WebReport::Answer { call, .. } = &report {
					self.views.answered(id, *call);
				}
				self.report(doc, node, report);
				return true;
			},
			// Shown when the window next syncs its menus.
			#[cfg(any(target_os = "linux", target_os = "macos", windows))]
			WebIn::Menu(what) => {
				self.asked = Some(PageMenu { view: id, what });
				return true;
			},
			// No page asks elsewhere: the other hosts' engines show their own.
			#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
			WebIn::Menu(_) => return false,
			WebIn::Frame(frame) => {
				if let Some(pixels) = frame.take() {
					screen::show(doc.ui(), node, pixels);
				}
				return true;
			},
			WebIn::Still(still) => {
				// A late snapshot can reach a page that has already unembedded.
				// Once delivered, the handler may keep the still past unembed.
				let ui = doc.ui();
				if ui.web_slot(node).is_none() {
					return false;
				}
				slot::keep_capture(ui, node, &still);
				let size = [still.width, still.height];
				let key = ui.add_image_for(node, ImageData {
					width:  still.width,
					height: still.height,
					format: ImageFormat::Rgba8Premul,
					bytes:  still.rgba,
				});
				WebEvent::Snapshot { key, size }
			},
		};
		deliver(doc, node, event)
	}

	/// Element `node`'s page reported `report`: to the app, except the
	/// answers to the control channel's own calls, which go to it alone; a
	/// page's own report is remembered for `webreports` too.
	#[cfg_attr(
		wasm,
		expect(
			clippy::needless_pass_by_ref_mut,
			clippy::unused_self,
			reason = "native keeps the control channel's answers and reports"
		)
	)]
	fn report(&mut self, doc: &mut Lent<'_>, node: NodeId, report: WebReport) {
		#[cfg(native)]
		let report = match report {
			WebReport::Answer { call, result } if call >= crate::call::DRIVER_CALLS => {
				self.answer = Some((call, result));
				return;
			},
			WebReport::Page(event) => {
				if self.reports.len() == WEB_REPORTS {
					self.reports.pop_front();
				}
				self
					.reports
					.push_back((node, crate::call::page_json(&event)));
				WebReport::Page(event)
			},
			report => report,
		};
		if let Some(app) = app(doc) {
			app.web_report(node, report);
		}
	}

	/// Carries row `chosen` of the context menu `page` asked for out on its
	/// page: an Edit command as its key would, history, loading the link,
	/// opening it as the page's new window would (to the element, like a
	/// `target="_blank"` link), the clipboard or the Web Inspector.
	#[cfg(any(target_os = "linux", target_os = "macos", windows))]
	fn run_page_menu(&self, host: &mut Host, doc: &mut Lent<'_>, page: &PageMenu, chosen: &Command) {
		let Some(action) = page.action(chosen) else {
			return;
		};
		let id = page.view;
		tracing::debug!(id = id.0, "page context menu row chosen");
		match action {
			PageAction::Edit(command) => host.webview_edit(id, command),
			PageAction::Go(nav) => host.webview_go(id, nav),
			PageAction::Load(url) => host.webview_navigate(id, &url),
			PageAction::Copy(url) => host.set_clipboard_text(&url),
			PageAction::NewWindow(url) => {
				if let Some(node) = self.views.node(id) {
					deliver(doc, node, WebEvent::NewWindow(url));
				}
			},
			PageAction::Inspect => {
				if let Some(node) = self.views.node(id)
					&& let Some(inspector) = host.inspect_webview(id)
				{
					deliver(doc, node, WebEvent::Inspector(convert::web_inspector(inspector)));
				}
			},
		}
	}

	/// `webcall SELECTOR JSON`: runs a web call on the page of the first
	/// element matching `SELECTOR` that embeds one, under a call id of the
	/// channel's own ([`DRIVER_CALLS`](crate::call::DRIVER_CALLS) up),
	/// replying with its answer now or once it arrives
	/// ([`Extension::reply`]). A headless session shows no pages and fails
	/// it.
	#[cfg(native)]
	fn webcall(&mut self, driver: &mut dyn Driver, line: &str) -> Result<Option<Json>, String> {
		let (selector, call) = crate::commands::parse_webcall(line)?;
		let mut cx = driver.synced();
		let Some(host) = cx.host.as_deref_mut() else {
			return Err(stencil_i18n::tr!("error.headless").into_owned());
		};
		let node = crate::commands::web_target(cx.doc.ui(), &selector)?;
		let Some(id) = self.views.id_of(node) else {
			return Err(stencil_i18n::tr!(
				"error.selector_has_no_page",
				selector = format!("{selector:?}"),
			));
		};
		self.calls += 1;
		let number = self.calls;
		if let Some(result) = host.webview_call(id, number, call) {
			return result.map(|a| Some(crate::call::answer_json(a)));
		}
		self.views.await_answer(id, node, number);
		self.awaiting = Some(number);
		Ok(None)
	}

	/// `webreports SELECTOR`: what the page of the first element matching
	/// `SELECTOR` that embeds one reported lately while driven, oldest
	/// first (the last [`WEB_REPORTS`] of the document's pages' reports).
	/// A headless session shows no pages and fails it.
	#[cfg(native)]
	fn webreports(&self, driver: &mut dyn Driver, line: &str) -> Result<Option<Json>, String> {
		let selector = crate::commands::parse_webreports(line)?;
		let mut cx = driver.synced();
		if cx.host.is_none() {
			return Err(stencil_i18n::tr!("error.headless").into_owned());
		}
		let node = crate::commands::web_target(cx.doc.ui(), &selector)?;
		let reports: Vec<&Json> = self
			.reports
			.iter()
			.filter(|(of, _)| *of == node)
			.map(|(_, report)| report)
			.collect();
		Ok(Some(serde_json::json!({ "reports": reports })))
	}
}

/// The document's [`HasWebViews`], when it lists one ([`crate::service`]).
fn app<'a>(doc: &'a mut Lent<'_>) -> Option<&'a mut dyn HasWebViews> {
	let cast = doc.service::<WebService>()?.0;
	cast(doc.any())
}

/// Delivers what element `node`'s web view reported
/// ([`deliver`](crate::deliver) on a lent document): whether a handler ran.
pub fn deliver(doc: &mut Lent<'_>, node: NodeId, event: WebEvent) -> bool {
	let event = slot::shown(doc.ui(), node, event);
	if !slot::take_in(doc.ui(), node, &event) {
		return false;
	}
	doc.native_event(node, event)
}

/// After every frame of a headless session, where no page shows: answers
/// every call the app queued with an error, and drops the servers it asked
/// to ready ([`WebDocument::warm_web`]). Returns whether it answered any.
fn answer_headless(doc: &mut Lent<'_>) -> bool {
	drop(slot::take_warms(doc.ui()));
	let Some(app) = app(doc) else {
		return false;
	};
	let Some(calls) = app.web_calls() else {
		return false;
	};
	let calls = calls.take(&[]);
	for &(node, call, _) in &calls {
		let result = Err(stencil_i18n::tr!("error.headless").into_owned());
		app.web_report(node, WebReport::Answer { call, result });
	}
	!calls.is_empty()
}

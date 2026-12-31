//! `web`: a page's box follows its column and `w`/`h`; its web view starts
//! only once the node shows, private and isolated; a click gives it the
//! keyboard and the host, a press elsewhere or the page itself takes it
//! back; unfocused it goes idle into a still or the placeholder card and a
//! click revives it where it was; failures show the card; the caption
//! follows the page; nothing outlives the node.

use serde_json::{Value, json};
use stencil_term::{Config, Screen};
use stencil_ui::{
	ImageKey, Modifiers, NodeId,
	gfx::{ImageData, ImageFormat},
};
use stencil_webview::{WebDocument as _, WebEvent, WebLayer, WebProfile, deliver};
use tern_surface::{Output, kinds::web};

use crate::support::Pane;

/// Where the pages of these tests live.
const URL: &str = "https://example.com/docs";

/// A pane whose `main` holds a line of text `t` and web node `w` with
/// `props`, synced: everything shows, so the page starts.
fn pane(props: Value) -> Pane {
	let mut pane = Pane::new();
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
		{"id": "t", "k": "text", "p": {"text": "above the page"}},
		{"id": "w", "k": "web", "p": props},
	]}]]));
	pane.sync();
	pane
}

/// The first element matching `selector`.
fn part(pane: &Pane, selector: &str) -> NodeId {
	*pane
		.app
		.ui
		.query_all(selector)
		.expect("selector")
		.first()
		.unwrap_or_else(|| panic!("{selector}"))
}

/// The web view's element.
fn page(pane: &Pane) -> NodeId {
	part(pane, ".sf-web-page")
}

/// Whether node `w`'s element has `class`.
fn is(pane: &Pane, class: &str) -> bool {
	let root = pane.el("w").expect("the node");
	pane.app.ui.has_class(root, class)
}

/// The text of the first element matching `selector`.
fn text(pane: &Pane, selector: &str) -> String {
	pane.app.ui.text_content(part(pane, selector))
}

/// The address the page's web view shows; `None` without a web view.
fn shows(pane: &Pane) -> Option<String> {
	pane
		.app
		.ui
		.web_slot(page(pane))
		.map(|slot| slot.url.clone())
}

/// Whether the page's web view has the keyboard.
fn keyed(pane: &Pane) -> bool {
	pane
		.app
		.ui
		.web_slot(page(pane))
		.is_some_and(|slot| slot.focused)
}

/// How the page's web view shows.
fn layer(pane: &mut Pane) -> WebLayer {
	let page = page(pane);
	let (mut layers, mut holes) = (Vec::new(), Vec::new());
	pane.app.ui.web_layers(&mut layers, &mut holes);
	layers
		.into_iter()
		.find(|layer| layer.node == page)
		.expect("the page's layer")
}

/// Lets `ms` of document time pass: the deadlines due run, then the pane
/// syncs.
fn pass(pane: &mut Pane, ms: f64) {
	pane.now += ms;
	pane.app.ui.update(pane.now);
	pane.app.ui.run_callbacks();
	pane.sync();
}

/// The page reports `event`, as its web view would.
fn report(pane: &mut Pane, event: WebEvent) {
	let page = page(pane);
	assert!(deliver(&mut pane.app.ui, page, event), "the page has a web view");
	pane.sync();
}

/// The page's still arrives, as the window's driver delivers it; its
/// image.
fn still(pane: &mut Pane) -> ImageKey {
	let key = pane.app.ui.add_image_for(page(pane), ImageData {
		width:  4,
		height: 4,
		format: ImageFormat::Rgba8Premul,
		bytes:  vec![255; 64],
	});
	report(pane, WebEvent::Snapshot { key, size: [4, 4] });
	key
}

/// Whether image `key` is still registered with the document.
fn alive(pane: &Pane, key: ImageKey) -> bool {
	pane
		.app
		.ui
		.images
		.get(&key)
		.is_some_and(|image| image.size != [0, 0])
}

/// The addresses the view asked the host to open since the last call.
fn opened(pane: &mut Pane) -> Vec<String> {
	pane
		.view
		.take()
		.into_iter()
		.filter_map(|out| match out {
			Output::Open { target, mods } if mods == Modifiers::default() => Some(target),
			_ => None,
		})
		.collect()
}

/// The host takes the pane's screen anew from a snapshot, as a window does
/// whose link fell behind or came back, and syncs.
fn resnapshot(pane: &mut Pane) {
	let config = Config { surfaces: true, ..Config::default() };
	pane.screen = Screen::restore(&pane.screen.save(), config).expect("restores");
	pane.sync();
}

/// Clicks the page's frame and syncs.
fn click(pane: &mut Pane) {
	let frame = part(pane, ".sf-web-box");
	pane.click(frame);
	pane.sync();
}

#[test]
fn the_box_is_16_by_10_of_its_column_capped_by_the_window_unless_w_and_h_say_otherwise() {
	let mut pane = Pane::new();
	let node = |id: &str, p: Value| json!({"id": id, "k": "web", "p": p});
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
		node("plain", json!({"url": URL})),
		node("wide", json!({"url": URL, "w": "400px"})),
		node("tall", json!({"url": URL, "h": "200"})),
		node("both", json!({"url": URL, "w": 300, "h": "100px"})),
		node("half", json!({"url": URL, "w": "50%"})),
		node("huge", json!({"url": URL, "w": "4000px", "h": "150"})),
		node("junk", json!({"url": URL, "w": "auto", "h": "-3px"})),
	]}]]));
	pane.sync();
	let mut size = |id: &str| {
		let root = pane.el(id).expect("drawn");
		let frame = pane.child(root, "sf-web-box");
		let column = pane.app.ui.rect(root).raw().w;
		let r = pane.app.ui.rect(frame).raw();
		(r.w, r.h, column)
	};
	let near = |a: f32, b: f32| (a - b).abs() < 1.0;

	let (w, h, column) = size("plain");
	assert!(column > 400.0, "a column of {column}px");
	assert!(near(w, column), "as wide as its column: {w} of {column}");
	// 60% of the 600px window.
	assert!(near(h, (w * 0.625).min(360.0)), "16:10, at most 60% of the window: {w}x{h}");

	let (w, h, _) = size("wide");
	assert!(near(w, 400.0) && near(h, 250.0), "w alone keeps 16:10: {w}x{h}");
	let (w, h, _) = size("tall");
	assert!(near(w, 320.0) && near(h, 200.0), "h alone keeps 16:10: {w}x{h}");
	let (w, h, _) = size("both");
	assert!(near(w, 300.0) && near(h, 100.0), "both give the box: {w}x{h}");
	let (w, _, column) = size("half");
	assert!(near(w, column / 2.0), "a percent is of the column: {w} of {column}");
	let (w, h, column) = size("huge");
	assert!(near(w, column) && near(h, 150.0), "never wider than the column: {w}x{h}");
	let (plain, ..) = size("plain");
	let (w, ..) = size("junk");
	assert!(near(w, plain), "lengths that do not read are ignored: {w}");
}

#[test]
fn a_page_starts_only_once_it_shows_private_isolated_and_leaving_escape_to_the_app() {
	let mut pane = Pane::new();
	let mut turn: Vec<Value> = (0..200)
		.map(|i| json!({"id": format!("line{i}"), "k": "text", "p": {"text": format!("line {i}")}}))
		.collect();
	turn.push(json!({"id": "w", "k": "web", "p": {"url": URL}}));
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": [
		{"id": "turn", "k": "col", "c": turn},
	]}]]));
	pane.sync_range(0.0, 300.0);
	assert!(pane.el("w").is_some(), "drawn with its turn");
	assert_eq!(pane.app.ui.web_slots().count(), 0, "far below the viewport: no web view");
	assert!(!is(&pane, "live"));

	// Again: a sync measures what it lays out, the next sees it placed.
	for _ in 0..3 {
		pane.scroll_end();
		pane.sync();
	}
	let slot = pane
		.app
		.ui
		.web_slot(page(&pane))
		.cloned()
		.expect("in view: a web view");
	assert_eq!(slot.url, URL);
	assert_eq!(slot.profile, WebProfile::Private, "a store of its own, never on disk");
	assert!(slot.isolated, "apart from the app");
	assert!(slot.escapes, "Escape is the app's first");
	assert!(!slot.focused, "passive until clicked");
	assert!(is(&pane, "live"));
}

#[test]
fn an_address_no_web_view_loads_shows_only_its_caption() {
	let mut pane = pane(json!({"url": "javascript:alert(1)", "title": "Nope"}));
	assert!(is(&pane, "none"));
	assert_eq!(pane.app.ui.web_slots().count(), 0);
	let frame = part(&pane, ".sf-web-box");
	assert_eq!(pane.app.ui.rect(frame).raw().h, 0.0, "no box for a page that cannot show");
	assert_eq!(text(&pane, ".sf-web-title"), "Nope");
	pane.click(frame);
	pane.sync();
	assert_eq!(pane.app.ui.web_slots().count(), 0, "a click loads nothing either");
}

#[test]
fn a_click_gives_the_page_the_keyboard_and_the_host_or_a_press_elsewhere_takes_it_back() {
	let mut pane = pane(json!({"url": URL}));
	let passive = layer(&mut pane);
	assert!(passive.rect.is_some(), "the page shows");
	assert!(!passive.interactive && !passive.wheel, "clicks and the wheel are the transcript's");
	assert!(!pane.view.web_focused(&pane.app.ui));

	click(&mut pane);
	assert!(keyed(&pane) && is(&pane, "focused"));
	let active = layer(&mut pane);
	assert!(active.interactive && active.wheel, "the page takes the pointer and the wheel");
	assert!(pane.view.web_focused(&pane.app.ui), "the keys are the page's");

	// Escape, as the host hands it over.
	assert!(pane.view.blur_web(&mut pane.app.ui));
	pane.sync();
	assert!(!keyed(&pane) && !is(&pane, "focused"));
	assert!(!layer(&mut pane).interactive, "passive again");
	assert!(!pane.view.web_focused(&pane.app.ui));
	assert!(!pane.view.blur_web(&mut pane.app.ui), "no page has the keyboard");

	click(&mut pane);
	assert!(keyed(&pane));
	let above = pane.el("t").expect("the text");
	pane.click(above);
	pane.sync();
	assert!(!keyed(&pane) && !is(&pane, "focused"), "a press elsewhere in the chat");

	click(&mut pane);
	report(&mut pane, WebEvent::Focus(false));
	assert!(!is(&pane, "focused"), "the page said it lost the keyboard");

	click(&mut pane);
	pane.focused = false;
	pane.sync();
	assert!(!keyed(&pane) && !is(&pane, "focused"), "its pane lost the tab's focus");
}

#[test]
fn a_page_that_takes_the_keyboard_by_itself_hands_it_back() {
	let mut pane = pane(json!({"url": URL}));
	report(&mut pane, WebEvent::Focus(true));
	assert!(!keyed(&pane), "only a click gives a page the keyboard");
	assert!(!is(&pane, "focused"));
	assert!(!pane.view.web_focused(&pane.app.ui));
}

#[test]
fn the_caption_follows_the_page_and_visit_opens_where_it_is() {
	let mut pane = pane(json!({"url": URL, "title": "The docs"}));
	assert_eq!(text(&pane, ".sf-web-title"), "The docs");
	assert_eq!(text(&pane, ".sf-web-host"), "example.com");

	report(&mut pane, WebEvent::Title("Example Domain".into()));
	assert_eq!(text(&pane, ".sf-web-title"), "Example Domain", "the page's own title wins");
	report(&mut pane, WebEvent::Url("https://www.iana.org/help/example-domains".into()));
	assert_eq!(text(&pane, ".sf-web-host"), "iana.org", "it follows the page's navigations");

	pane.view.take();
	let visit = part(&pane, ".sf-web-visit");
	pane.click(visit);
	pane.sync();
	assert_eq!(opened(&mut pane), ["https://www.iana.org/help/example-domains"]);

	report(&mut pane, WebEvent::NewWindow("https://example.org/new".into()));
	assert_eq!(
		opened(&mut pane),
		["https://example.org/new"],
		"a window the page asks for opens as a link does"
	);

	let bare = self::pane(json!({"url": "http://localhost:3000/app"}));
	assert_eq!(text(&bare, ".sf-web-title"), "localhost:3000", "untitled, it goes by its host");
	assert_eq!(text(&bare, ".sf-web-host"), "", "said once");
}

#[test]
fn idle_the_page_becomes_its_still_and_a_click_brings_it_back_where_it_was() {
	let mut pane = pane(json!({"url": URL}));
	let page = page(&pane);
	// A host whose web views take stills.
	pane.app.ui.set_web_stills(page, true);
	report(&mut pane, WebEvent::Url("https://example.com/docs/next".into()));
	pane.app.ui.take_web_requests(page);

	pass(&mut pane, web::IDLE_MS - 1.0);
	assert!(!pane.app.ui.take_web_requests(page).snapshot, "not idle yet");
	pass(&mut pane, 1.0);
	assert!(pane.app.ui.take_web_requests(page).snapshot, "idle: a still is asked for");
	assert!(shows(&pane).is_some(), "the page shows until its still arrives");

	let image = still(&mut pane);
	pass(&mut pane, 0.0);
	assert_eq!(shows(&pane), None, "the web view is gone");
	assert!(is(&pane, "still") && !is(&pane, "live"));
	assert!(alive(&pane, image), "the node keeps the still it draws");

	click(&mut pane);
	assert_eq!(shows(&pane).as_deref(), Some("https://example.com/docs/next"));
	assert!(keyed(&pane) && is(&pane, "focused") && is(&pane, "live"));
	assert!(alive(&pane, image), "under the page until it loaded");
	report(&mut pane, WebEvent::Progress(1.0));
	assert!(!alive(&pane, image) && !is(&pane, "still"), "released once the page drew");
}

#[test]
fn where_no_still_comes_the_card_stands_in() {
	let mut pane = pane(json!({"url": URL, "title": "The docs"}));
	pass(&mut pane, web::IDLE_MS);
	assert_eq!(shows(&pane), None, "a host that takes no stills: gone at once");
	assert!(!is(&pane, "live") && !is(&pane, "still"));
	assert_eq!(text(&pane, ".sf-web-card-t"), "The docs");
	assert_eq!(text(&pane, ".sf-web-card-h"), "example.com");
	assert_eq!(text(&pane, ".sf-web-card-n"), "Click to load");

	click(&mut pane);
	assert_eq!(shows(&pane).as_deref(), Some(URL));
	// A host that takes stills, whose capture never answers.
	let page = page(&pane);
	pane.app.ui.set_web_stills(page, true);
	assert!(pane.view.blur_web(&mut pane.app.ui));
	pass(&mut pane, web::IDLE_MS);
	assert!(shows(&pane).is_some(), "waiting for the still");
	pass(&mut pane, web::STILL_WAIT_MS);
	assert_eq!(shows(&pane), None, "the wait is bounded");
	assert_eq!(text(&pane, ".sf-web-card-n"), "Click to load");
}

#[test]
fn a_focused_page_never_idles_and_its_time_restarts_when_it_loses_the_keyboard() {
	let mut pane = pane(json!({"url": URL}));
	pass(&mut pane, web::IDLE_MS / 2.0);
	click(&mut pane);
	pass(&mut pane, web::IDLE_MS * 3.0);
	assert!(shows(&pane).is_some(), "focused, it stays live");

	assert!(pane.view.blur_web(&mut pane.app.ui));
	pass(&mut pane, web::IDLE_MS - 1.0);
	assert!(shows(&pane).is_some(), "the full time again from losing the keyboard");
	pass(&mut pane, 1.0);
	assert_eq!(shows(&pane), None);
}

#[test]
fn a_failed_load_shows_the_card_with_the_message_and_a_click_tries_again() {
	let mut pane = pane(json!({"url": URL}));
	report(&mut pane, WebEvent::Failed("The server could not be found".into()));
	assert_eq!(shows(&pane), None, "no web view for a page that failed");
	assert!(is(&pane, "failed") && !is(&pane, "live"));
	assert_eq!(text(&pane, ".sf-web-card-n"), "The server could not be found");
	assert_eq!(text(&pane, ".sf-web-err"), "The server could not be found");

	click(&mut pane);
	assert_eq!(shows(&pane).as_deref(), Some(URL));
	assert!(!is(&pane, "failed"));
	assert_eq!(text(&pane, ".sf-web-err"), "");
}

#[test]
fn a_new_url_loads_in_the_live_page() {
	let mut pane = pane(json!({"url": URL}));
	pane.frame(json!([["set", "w", {"url": "https://example.org/other"}]]));
	pane.sync();
	assert_eq!(shows(&pane).as_deref(), Some("https://example.org/other"));
	assert_eq!(text(&pane, ".sf-web-title"), "example.org");
}

#[test]
fn a_block_scrolled_away_and_back_keeps_a_resting_page_resting_and_a_live_one_where_it_was() {
	let blocks = |id: &str| {
		let mut blocks = vec![json!({"id": id, "k": "web", "p": {"url": URL}})];
		blocks.extend((0..200).map(
			|i| json!({"id": format!("line{i}"), "k": "text", "p": {"text": format!("line {i}")}}),
		));
		blocks
	};
	let away_and_back = |pane: &mut Pane| {
		let height = pane.view.height(&mut pane.app.ui);
		pane.sync_range(height - 100.0, height);
		assert!(pane.el("w").is_none(), "out of main's window");
		assert_eq!(pane.app.ui.web_slots().count(), 0, "its web view went with it");
		pane.sync_range(0.0, 300.0);
		pane.sync();
	};

	let mut pane = Pane::new();
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": blocks("w")}]]));
	pane.sync_range(0.0, 300.0);
	report(&mut pane, WebEvent::Url("https://example.com/docs/next".into()));
	away_and_back(&mut pane);
	assert_eq!(
		shows(&pane).as_deref(),
		Some("https://example.com/docs/next"),
		"live again at the address it showed"
	);

	pass(&mut pane, web::IDLE_MS);
	assert_eq!(shows(&pane), None, "idle");
	away_and_back(&mut pane);
	assert_eq!(shows(&pane), None, "scrolling past a resting page starts nothing");
	assert_eq!(text(&pane, ".sf-web-card-n"), "Click to load");
	click(&mut pane);
	assert_eq!(shows(&pane).as_deref(), Some("https://example.com/docs/next"));
}

#[test]
fn removing_the_node_or_the_view_removes_the_web_view_its_still_and_its_deadline() {
	let mut pane = pane(json!({"url": URL}));
	assert_eq!(pane.app.ui.web_slots().count(), 1);
	pane.frame(json!([["del", "w"]]));
	pane.sync();
	assert_eq!(pane.app.ui.web_slots().count(), 0, "the node's web view goes with it");

	// A resting page's still goes with the view.
	let mut pane = self::pane(json!({"url": URL}));
	let page = page(&pane);
	pane.app.ui.set_web_stills(page, true);
	pass(&mut pane, web::IDLE_MS);
	let image = still(&mut pane);
	pass(&mut pane, 0.0);
	assert!(alive(&pane, image));
	let Pane { mut app, view, .. } = pane;
	drop(view.unmount(&mut app.ui));
	assert!(
		app.ui
			.images
			.get(&image)
			.is_none_or(|image| image.size == [0, 0])
	);

	// A live page's web view goes with the view, and its deadline with it.
	let pane = self::pane(json!({"url": URL}));
	let Pane { mut app, view, now, .. } = pane;
	drop(view.unmount(&mut app.ui));
	assert_eq!(app.ui.web_slots().count(), 0);
	let pending = app.ui.next_timer_due();
	assert!(
		pending.is_none_or(|due| due < now + web::IDLE_MS),
		"no idle deadline outlives the view: {pending:?}"
	);
}

#[test]
fn a_page_goes_on_when_its_screen_comes_anew_from_a_snapshot() {
	let mut pane = pane(json!({"url": URL}));
	report(&mut pane, WebEvent::Progress(1.0));
	report(&mut pane, WebEvent::Url("https://example.com/docs/next".into()));
	click(&mut pane);
	let page = page(&pane);
	pane.app.ui.take_web_requests(page);

	resnapshot(&mut pane);
	assert_eq!(self::page(&pane), page, "the same web view");
	assert_eq!(pane.app.ui.web_slots().count(), 1);
	assert!(!pane.app.ui.take_web_requests(page).load, "nothing loads again");
	assert_eq!(shows(&pane).as_deref(), Some("https://example.com/docs/next"));
	assert!(keyed(&pane) && is(&pane, "focused") && is(&pane, "live"));
	assert!(layer(&mut pane).rect.is_some(), "it shows in the redrawn node");

	// The redrawn node hears the page, gives up its keyboard and idles.
	report(&mut pane, WebEvent::Title("Next".into()));
	assert_eq!(text(&pane, ".sf-web-title"), "Next");
	assert!(pane.view.blur_web(&mut pane.app.ui));
	resnapshot(&mut pane);
	pass(&mut pane, web::IDLE_MS);
	assert_eq!(shows(&pane), None, "idle after its time");
	resnapshot(&mut pane);
	assert_eq!(shows(&pane), None, "a resting page stays resting");
	click(&mut pane);
	assert_eq!(shows(&pane).as_deref(), Some("https://example.com/docs/next"));
}

#[test]
fn a_snapshot_with_another_address_points_the_page_there_and_one_without_the_node_ends_it() {
	let mut pane = pane(json!({"url": URL}));
	let page = page(&pane);
	pane.frame(json!([["set", "w", {"url": "https://example.org/other"}]]));
	resnapshot(&mut pane);
	assert_eq!(self::page(&pane), page);
	assert_eq!(shows(&pane).as_deref(), Some("https://example.org/other"));

	pane.frame(json!([["del", "w"]]));
	resnapshot(&mut pane);
	assert_eq!(pane.app.ui.web_slots().count(), 0);
	assert!(!pane.app.ui.contains(page), "its element goes with it");
}

#[test]
fn a_program_started_anew_starts_its_page_anew() {
	let mut pane = pane(json!({"url": URL}));
	let page = page(&pane);
	pane.screen = self::pane(json!({"url": URL})).screen;
	pane.sync();
	assert_ne!(self::page(&pane), page);
	assert_eq!(pane.app.ui.web_slots().count(), 1);
}

#[test]
fn a_page_out_of_the_window_after_a_snapshot_goes_and_comes_back_where_it_was() {
	let mut pane = Pane::new();
	let mut blocks = vec![json!({"id": "w", "k": "web", "p": {"url": URL}})];
	blocks.extend(
		(0..200).map(
			|i| json!({"id": format!("line{i}"), "k": "text", "p": {"text": format!("line {i}")}}),
		),
	);
	pane.frame(json!([["add", "main", "s1", null, {"id": "main", "k": "col", "c": blocks}]]));
	pane.sync_range(0.0, 300.0);
	report(&mut pane, WebEvent::Url("https://example.com/docs/next".into()));
	let height = pane.view.height(&mut pane.app.ui);

	let config = Config { surfaces: true, ..Config::default() };
	pane.screen = Screen::restore(&pane.screen.save(), config).expect("restores");
	for _ in 0..3 {
		pane.sync_range(height - 100.0, height);
	}
	assert!(pane.el("w").is_none(), "out of main's window");
	assert_eq!(pane.app.ui.web_slots().count(), 0, "no web view waits for good");
	for _ in 0..3 {
		pane.sync_range(0.0, 300.0);
	}
	assert_eq!(shows(&pane).as_deref(), Some("https://example.com/docs/next"));
}

//! The web views' command words ([`COMMANDS`]): the scenario's `webview`,
//! which plays a page's reports to its element (headless there is no page,
//! so this is how scripts show one), and the control channel's `webcall`
//! and `webreports`, which drive a window's page and list what driven pages
//! reported; plus the `webviews` entry of `stats` ([`webviews_json`]).

use serde_json::{Value as Json, json};
use stencil_harness::dump;
use stencil_ui::{Document, NativeHole, NodeId};
use stencil_window::{
	Driver,
	grammar::{Args, CommandSet, Form, Token},
};

use crate::{WebDocument, WebEvent, WebInspector, WebLayer, call::WebCall, extension::deliver};

/// The command words the web views own.
pub const COMMANDS: CommandSet = CommandSet::new("webview", &[
	Form::localized("webview", "SEL EVENT...", "command.webview", crate::i18n::t),
	Form::localized("webcall", "SEL JSON", "command.webcall", webcall_help),
	Form::localized("webreports", "SEL", "command.webreports", crate::i18n::t),
]);

/// Splices in the unchanged JSON example after translating the description.
fn webcall_help(key: &str) -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!(key, example = r#"{"op":"eval","function":"() => document.title"}"#).into()
}

/// `webview SELECTOR EVENT…` (`args`: the words after `webview`): the web
/// view of the first element matching `SELECTOR` (one token: quote
/// selectors with spaces) reports `EVENT`, as a page would: its title, the
/// address it shows, load progress `0..=1` (`1`: done), a failure, whether
/// history goes back and forward (`true`/`false`), keyboard focus, a new
/// window it asks for, where its Web Inspector is when it did not open in a
/// window of its own, a security key (WebAuthn) request the engine could not
/// serve, audio or video the engine cannot load, a scroll to offset `Y` (CSS
/// px) moving down or up, its first frame after a commit on screen.
/// Delivered to the targeted document, which then updates.
///
/// # Errors
/// The words do not read, or no match has a web view.
pub fn webview(driver: &mut dyn Driver, args: &[Token]) -> Result<Option<Json>, String> {
	let (selector, event) = parse_webview(args)?;
	{
		let mut cx = driver.synced();
		let node = web_target(cx.doc.ui(), &selector)?;
		deliver(&mut cx.doc, node, event);
	}
	driver.changed();
	Ok(None)
}

/// Reads `SELECTOR title|url|failed|new-window|inspector-page|
/// inspector-unavailable|media-blocked|icon "TEXT"`, `SELECTOR loading P`,
/// `SELECTOR history BACK FORWARD`, `SELECTOR focus on|off`, `SELECTOR
/// pointer-focus`, `SELECTOR scrolled Y down|up`, `SELECTOR security-key`
/// and `SELECTOR painted` (the words after `webview`).
fn parse_webview(args: &[Token]) -> Result<(String, WebEvent), String> {
	let [selector, kind, value @ ..] = args else {
		return Err(stencil_i18n::tr!("error.usage").into_owned());
	};
	let text = || match value {
		[text] => Ok(text.text.clone()),
		_ => Err(stencil_i18n::tr!("error.event_text", kind = &kind.text)),
	};
	let flag = |t: &Token, yes: &str, no: &str| match t.text.as_str() {
		w if w == yes => Ok(true),
		w if w == no => Ok(false),
		w => Err(stencil_i18n::tr!(
			"error.event_flag",
			kind = &kind.text,
			yes = yes,
			no = no,
			word = format!("{w:?}"),
		)),
	};
	let event = match kind.text.as_str() {
		"title" => WebEvent::Title(text()?),
		"url" => WebEvent::Url(text()?),
		"failed" => WebEvent::Failed(text()?),
		"gone" => WebEvent::Gone(text()?),
		"new-window" => WebEvent::NewWindow(text()?),
		"inspector-page" => WebEvent::Inspector(WebInspector::Page(text()?)),
		"inspector-unavailable" => WebEvent::Inspector(WebInspector::Unavailable(text()?)),
		"media-blocked" => WebEvent::MediaBlocked(text()?),
		"icon" => WebEvent::Icon(text()?),
		"loading" => {
			let args = Args { head: "webview loading", args: value };
			args.arity(1)?;
			let p = args.num(0, "P")?;
			if !(0.0..=1.0).contains(&p) {
				return Err(stencil_i18n::tr!("error.progress", p = p));
			}
			WebEvent::Progress(p)
		},
		"history" => match value {
			[back, forward] => WebEvent::History {
				back:    flag(back, "true", "false")?,
				forward: flag(forward, "true", "false")?,
			},
			_ => return Err(stencil_i18n::tr!("error.history").into_owned()),
		},
		"focus" => match value {
			[on] => WebEvent::Focus(flag(on, "on", "off")?),
			_ => return Err(stencil_i18n::tr!("error.focus").into_owned()),
		},
		"pointer-focus" => {
			Args { head: "webview pointer-focus", args: value }.arity(0)?;
			WebEvent::PointerFocus
		},
		"scrolled" => match value {
			[y, way] => {
				let y = Args { head: "webview scrolled", args: std::slice::from_ref(y) }.num(0, "Y")?;
				WebEvent::Scrolled { y, down: flag(way, "down", "up")? }
			},
			_ => return Err(stencil_i18n::tr!("error.scrolled").into_owned()),
		},
		"security-key" => {
			Args { head: "webview security-key", args: value }.arity(0)?;
			WebEvent::SecurityKey
		},
		"painted" => {
			Args { head: "webview painted", args: value }.arity(0)?;
			WebEvent::Painted
		},
		_ => return Err(stencil_i18n::tr!("error.usage").into_owned()),
	};
	Ok((selector.text.clone(), event))
}

/// What follows the command word of `line`, trimmed.
fn rest(line: &str) -> &str {
	let line = line.trim();
	line
		.split_once(char::is_whitespace)
		.map_or("", |(_, rest)| rest.trim())
}

/// Reads `webcall SELECTOR JSON` (the JSON form of [`crate::call`]; the
/// selector is everything before the JSON's `{`).
///
/// # Errors
/// No selector, bad JSON, or JSON that is no call.
pub fn parse_webcall(line: &str) -> Result<(String, WebCall), String> {
	let rest = rest(line);
	match rest.find('{') {
		Some(at) if !rest[..at].trim().is_empty() => serde_json::from_str::<Json>(&rest[at..])
			.map_err(|e| stencil_i18n::tr!("error.call_json", error = e.to_string()))
			.and_then(|call| {
				crate::call::parse_call(&call)
					.map_err(|e| stencil_i18n::tr!("error.call_failed", error = e,))
			})
			.map(|call| (rest[..at].trim().to_owned(), call)),
		_ => Err(stencil_i18n::tr!("error.webcall").into_owned()),
	}
}

/// Reads `webreports SELECTOR`.
///
/// # Errors
/// No selector.
pub fn parse_webreports(line: &str) -> Result<String, String> {
	match rest(line) {
		"" => Err(stencil_i18n::tr!("error.webreports").into_owned()),
		selector => Ok(selector.to_owned()),
	}
}

/// The first element matching `selector` that has a web view
/// ([`WebDocument::embed_web`]): where `webview` delivers.
///
/// # Errors
/// The selector does not parse, or none of its matches has a web view.
pub fn web_target(doc: &mut Document, selector: &str) -> Result<NodeId, String> {
	dump::query(doc, selector)?
		.into_iter()
		.find(|&n| doc.web_slot(n).is_some())
		.ok_or_else(|| stencil_i18n::tr!("error.no_view", selector = selector))
}

/// The document's web views, in the order they were embedded.
///
/// As a window would show them (headless, which has none, reports the same):
/// the element (class path), the address, the title the page reported, whether
/// the app hides it, whether it has keyboard focus, where it shows (`box`,
/// CSS px; `null` while out of sight), its place in the stacking order
/// (`order`, 0 at the back; `null` while out of sight), its corner
/// `radius` (top-left, top-right, bottom-right, bottom-left), the `clip`
/// its ancestors leave (`null`: none), its `alpha`, whether it takes
/// clicks (`interactive`) and the wheel (`wheel`), whether its page shows
/// scrollbars (`scrollbars`), its box-to-viewport
/// `transform` (column-major; `null` for a translation with a uniform
/// scale) and whether that tilts it off the axes (`tilted`), the page
/// `zoom` a uniform scale shows it at (layout kept), the `holes` cut for what
/// floats above it (`box`, `radius`), whether the app froze it (`frozen`) and
/// whether a still stands in for it (`standIn`).
pub fn webviews_json(doc: &mut Document) -> Json {
	let mut layers: Vec<WebLayer> = Vec::new();
	let mut holes: Vec<NativeHole> = Vec::new();
	doc.web_layers(&mut layers, &mut holes);
	doc.web_slots()
		.map(|s| s.node)
		.map(|node| {
			let slot = doc.web_slot(node).cloned();
			let layer = layers.iter().find(|l| l.node == node);
			let order = layers
				.iter()
				.filter(|l| l.rect.is_some())
				.position(|l| l.node == node && l.rect.is_some());
			let shown = layer.filter(|l| l.rect.is_some());
			let tilted = shown.and_then(|l| l.transform).is_some_and(|m| {
				// Anything but scale and translation: rotation, skew or
				// perspective.
				let m = m.to_cols_array();
				m[1] != 0.0
					|| m[2] != 0.0
					|| m[3] != 0.0
					|| m[4] != 0.0
					|| m[6] != 0.0
					|| m[7] != 0.0
					|| m[8] != 0.0
					|| m[9] != 0.0
					|| m[11] != 0.0
			});
			json!({
				"element": dump::paths(doc, node).0,
				"url": slot.as_ref().map(|s| &s.url),
				"title": slot.as_ref().map(|s| &s.title),
				"hidden": slot.as_ref().is_some_and(|s| s.hidden),
				"focused": slot.as_ref().is_some_and(|s| s.focused),
				"box": shown.map(|l| l.rect.map(|r| r.to_array())),
				"order": order,
				"radius": shown.map(|l| l.radius.to_array()),
				"clip": shown
					.and_then(|l| l.clip)
					.map(|r| [r.x, r.y, r.w, r.h]),
				"alpha": shown.map(|l| l.alpha),
				"interactive": shown.map(|l| l.interactive),
				"wheel": shown.map(|l| l.wheel),
				"scrollbars": shown.map(|l| l.scrollbars),
				"transform": shown.and_then(|l| l.transform).map(|m| m.to_cols_array().to_vec()),
				"zoom": shown.map(|l| l.zoom),
				"pageZoom": shown.map(|l| l.page_zoom),
				"tilted": tilted,
				"holes": shown.map_or_else(Vec::new, |l| {
					holes[l.holes.clone()]
						.iter()
						.map(|h| json!({ "box": h.rect.to_array(), "radius": h.radius.to_array() }))
						.collect()
				}),
				"occluders": shown.map_or_else(Vec::new, |l| {
					holes[l.occluders.clone()]
						.iter()
						.map(|h| json!({ "box": h.rect.to_array(), "radius": h.radius.to_array() }))
						.collect()
				}),
				"frozen": slot.as_ref().is_some_and(|s| s.frozen),
				"standIn": slot.as_ref().is_some_and(|s| s.stand_in),
				"covered": slot.as_ref().is_some_and(|s| s.covered),
				"inScene": slot.as_ref().is_some_and(|s| s.in_scene),
			})
		})
		.collect()
}

#[cfg(test)]
mod tests {
	use stencil_window::grammar::tokenize;

	use super::*;

	/// `line`'s `webview` words read.
	fn read(line: &str) -> Result<(String, WebEvent), String> {
		let words = tokenize(line)?;
		assert_eq!(words[0].text, "webview");
		parse_webview(&words[1..])
	}

	#[test]
	fn webview_reports_parse() {
		let page = |event| Ok((String::from(".page"), event));
		assert_eq!(
			read("webview \".tn-pane.on .kit-web-page\" title \"Example Domain\""),
			Ok((
				String::from(".tn-pane.on .kit-web-page"),
				WebEvent::Title("Example Domain".to_owned())
			))
		);
		assert_eq!(
			read("webview .page url https://example.com/"),
			page(WebEvent::Url("https://example.com/".to_owned()))
		);
		assert_eq!(read("webview .page loading 0.5"), page(WebEvent::Progress(0.5)));
		assert_eq!(read("webview .page loading 1"), page(WebEvent::Progress(1.0)));
		assert_eq!(
			read("webview .page failed \"Not \\\"found\\\"\""),
			page(WebEvent::Failed("Not \"found\"".to_owned()))
		);
		assert_eq!(
			read("webview .page history true false"),
			page(WebEvent::History { back: true, forward: false })
		);
		assert_eq!(read("webview .page focus on"), page(WebEvent::Focus(true)));
		assert_eq!(read("webview .page pointer-focus"), page(WebEvent::PointerFocus));
		assert_eq!(
			read("webview .page new-window \"https://x.dev/a b\""),
			page(WebEvent::NewWindow("https://x.dev/a b".to_owned()))
		);
		assert_eq!(read("webview .page title \"\""), page(WebEvent::Title(String::new())));
		assert_eq!(
			read("webview .page inspector-page http://127.0.0.1:9222/"),
			page(WebEvent::Inspector(WebInspector::Page("http://127.0.0.1:9222/".to_owned())))
		);
		assert_eq!(
			read("webview .page inspector-unavailable \"Use Safari\""),
			page(WebEvent::Inspector(WebInspector::Unavailable("Use Safari".to_owned())))
		);
		assert_eq!(read("webview .page security-key"), page(WebEvent::SecurityKey));
		assert_eq!(read("webview .page painted"), page(WebEvent::Painted));
		assert_eq!(
			read("webview .page media-blocked \"Install WPE WebKit\""),
			page(WebEvent::MediaBlocked("Install WPE WebKit".to_owned()))
		);
		assert_eq!(
			read("webview .page scrolled 640 down"),
			page(WebEvent::Scrolled { y: 640.0, down: true })
		);
		assert_eq!(
			read("webview .page scrolled 0 up"),
			page(WebEvent::Scrolled { y: 0.0, down: false })
		);
		let error = |line| read(line).unwrap_err();
		assert!(read("webview .page").is_err());
		assert!(read("webview .page reload").is_err());
		assert_eq!(error("webview .page title a b"), "webview title: expected one \"TEXT\"");
		assert_eq!(error("webview .page loading 2"), "webview loading: P must be in [0, 1], got 2");
		assert_eq!(
			error("webview .page loading soon"),
			"webview loading: expected number for P, got \"soon\""
		);
		assert_eq!(error("webview .page scrolled 640"), "webview scrolled: expected Y down|up");
		assert_eq!(
			error("webview .page scrolled 640 sideways"),
			"webview scrolled: expected down|up, got \"sideways\""
		);
		assert_eq!(
			error("webview .page history true"),
			"webview history: expected BACK FORWARD (true|false)"
		);
		assert_eq!(
			error("webview .page history yes no"),
			"webview history: expected true|false, got \"yes\""
		);
		assert_eq!(
			error("webview .page focus maybe"),
			"webview focus: expected on|off, got \"maybe\""
		);
	}

	#[test]
	fn webcall_reads_a_selector_and_a_call() {
		assert_eq!(
			parse_webcall(r#"webcall .page iframe {"op":"agent","value":"x"}"#),
			Ok((String::from(".page iframe"), WebCall::Agent(Some("x".to_owned()))))
		);
		assert!(parse_webcall(r#"webcall {"op":"pdf"}"#).is_err(), "a selector is needed");
		assert!(parse_webcall(r#"webcall .p {"op":"fly"}"#).is_err());
		assert_eq!(parse_webreports("webreports  .page "), Ok(String::from(".page")));
		assert!(parse_webreports("webreports").is_err());
	}
}

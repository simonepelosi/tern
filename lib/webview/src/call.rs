//! Driving the document's web views: [`WebCalls`] queues operations on an
//! element's page ([`WebCall`]).
//!
//! The drivers hand them to the element's native view and deliver the
//! answers, and what driven pages report on their own, to
//! [`HasWebViews::web_report`](crate::HasWebViews::web_report) as
//! [`WebReport`]s.
//!
//! The JSON form of calls, answers and page reports ([`parse_call`],
//! [`answer_json`], [`page_json`]) is what the `webcall` control command and
//! apps relaying calls from other processes speak. A call is an object named
//! by its `op`:
//!
//! | `op` | fields | answer |
//! |---|---|---|
//! | `eval` | `function` (a function expression's source), `args`? (array), `world`? (`page`/`isolated`), `frame`? | `{"value": …}`, `{}` for `undefined` |
//! | `capture` | `rect`? (`{x, y, width, height}`), `full`?, `scale`? (1), `format`? (`png`/`jpeg`), `quality`? (80) | `{"data": base64, "mime", "width", "height"}` |
//! | `pdf` | | `{"data": base64, "mime"}` |
//! | `input` | `events`: `{"type":"mouse","action":"move"/"down"/"up","x","y","button"?,"clicks"?,"mods"?}`, `{"type":"wheel","x","y","dx"?,"dy"?,"mods"?}`, `{"type":"key","action":"down"/"up","key","code"?,"text"?,"mods"?}`, `{"type":"text","text"}` | `{}` |
//! | `edit` | `action` (`copy`/`cut`/`paste`/`selectAll`/`undo`/`redo`) | `{}` |
//! | `cookies` | | `{"cookies": [cookie]}` |
//! | `setCookie` | `cookie` | `{}` |
//! | `deleteCookie` | `name`, `domain`, `path`? (`/`) | `{}` |
//! | `scripts` | `scripts`: `[{"source","world"?,"frames"? (`main`/`all`),"at"? (`start`/`end`)}]` | `{}` |
//! | `agent`, `media` | `value` (string or `null`) | `{}` |
//! | `appearance` | `value` (`dark`/`light`/`null`) | `{}` |
//! | `dialogs` | `report` | `{}` |
//! | `dialog` | `accept`, `text`? | `{}` |
//! | `files` | `paths` (array or `null`) | `{}` |
//! | `downloads` | `dir` (string or `null`) | `{}` |
//! | `allow` | `hosts` (array or `null`) | `{}` |
//! | `credentials` | `username`, `password` (both absent: clear) | `{}` |
//! | `insecure` | `value` | `{}` |
//! | `find` | `text` (empty: end the search), `backwards`? (absent: a new query from the top; `true`/`false`: the previous/next match) | `{"count", "current"}` where the engine counts (`current` 1-based or `null`), else `{}` |
//!
//! An app's browser executor may add the following app-level operations (not
//! accepted by [`parse_call`]); their evals use the isolated world and `act`
//! follows ref resolution with the trusted `input`/`edit` calls above:
//!
//! | `op` | fields | answer |
//! |---|---|---|
//! | `snapshot` | `block`, optional caps/root/format below | `{url,title,tree\|text,more,frames}` |
//! | `act` | `block`, `action`, `ref`, action arguments below | `{done:true,url,title}` |
//! | `pick` | `block` | `{picked,url,title}` or `{cancelled:true,url,title}` |
//!
//! Snapshot accepts `root` (ref/CSS), `depth`, `nodes` (400, max 3000),
//! `mode` (`outline`/`text`) and `format` (`tree`/`text`); defaults are
//! outline and tree. Frames are `{title?,src}`. Act accepts `click`, `fill`,
//! `press`, `select`, `check`, `uncheck`, `hover` and `scroll`. Fill/select
//! require `text` (select's option value), press requires `keys` (a chord
//! or chord array), scroll accepts `dx`/`dy` (default 0/600 CSS px).
//! Stale refs answer `not_found`.
//! Pick waits for a user click (Escape cancels); `picked` is
//! `{ref,selector,tag,role,name?,text?,value?,box}`, its ref good for `act`.
//!
//! `snapshot` does not enable app dialog handling or create a driven-block
//! entry. Any native eval still installs the platform driver. Refs survive
//! snapshots of the same document, not navigation. Password values are masked;
//! iframe addresses are listed rather than entered. Key chords use `+`, e.g.
//! `Meta+a`, `Enter`, or `["Tab","Shift+Tab"]`. `select` dispatches DOM
//! `input`/`change` events because native select popups cannot be driven.
//!
//! `mods` lists `shift`, `ctrl`, `alt` and `meta`. A cookie is
//! `{"name","value","domain","path","expires" (Unix seconds or
//! null),"httpOnly","secure","sameSite" (or null)}`. Page reports are objects
//! named by their `type`: `message`, `frame`, `dialog`, `chooser`, `download`,
//! `response`, `committed`, `loaded` and `blocked` ([`page_json`]).

use std::path::PathBuf;

use serde_json::{Map, Value as Json, json};
use stencil_encoding::base64::{Engine as _, STANDARD};
pub use stencil_platform::{
	DialogKind, DownloadState, ImageEncoding, Modifiers, PointerAction, PointerButton, WebAnswer,
	WebCall, WebCookie, WebEdit, WebInput, WebPageEvent, WebScript, WebWorld,
};
use stencil_ui::NodeId;

/// Call ids from here up are the drivers' own (the `webcall` control
/// command's): their answers never reach the document.
pub const DRIVER_CALLS: u64 = 1 << 63;

/// Operations the app queued on its web views' pages, by element: kept by
/// the app ([`HasWebViews::web_calls`](crate::HasWebViews::web_calls)) and
/// handed to the element's native view after every event, wake and frame.
#[derive(Debug, Default)]
pub struct WebCalls {
	/// Calls not handed over yet: the element, the call's id, the call.
	queued: Vec<(NodeId, u64, WebCall)>,
	/// The last id given out.
	last:   u64,
}

impl WebCalls {
	/// Queues `op` on element `node`'s page; its answer reaches
	/// [`HasWebViews::web_report`](crate::HasWebViews::web_report) as
	/// [`WebReport::Answer`] under the returned id (an error when the element
	/// shows no page).
	pub fn call(&mut self, node: NodeId, op: WebCall) -> u64 {
		self.last += 1;
		self.queued.push((node, self.last, op));
		self.last
	}

	/// Takes the queued calls, oldest first, leaving those to `waiting`
	/// elements queued.
	pub(crate) fn take(&mut self, waiting: &[NodeId]) -> Vec<(NodeId, u64, WebCall)> {
		self
			.queued
			.extract_if(.., |(node, ..)| !waiting.contains(node))
			.collect()
	}
}

/// What an element's web view tells the app
/// ([`HasWebViews::web_report`](crate::HasWebViews::web_report)).
#[derive(Clone, Debug, PartialEq)]
pub enum WebReport {
	/// A native view now shows the element's page (first made, or made
	/// again): calls reach it from here on, and settings calls made for an
	/// earlier view must be made again.
	Opened,
	/// The answer to the call with this id ([`WebCalls::call`]).
	Answer {
		/// The call's id.
		call:   u64,
		/// What it answered, or why it failed.
		result: Result<WebAnswer, String>,
	},
	/// What the driven page reported on its own.
	Page(WebPageEvent),
}

/// The call JSON `op` describes (see the [module docs](self)).
///
/// # Errors
/// A message naming the field when `op` is not a call: an unknown `op`, a
/// missing or mistyped field, an unknown name.
pub fn parse_call(op: &Json) -> Result<WebCall, String> {
	let name = str_field(op, "op")?;
	Ok(match name {
		"eval" => WebCall::Eval {
			function: str_field(op, "function")?.to_owned(),
			args:     match op.get("args") {
				None | Some(Json::Null) => String::from("[]"),
				Some(args @ Json::Array(_)) => args.to_string(),
				Some(_) => return Err(stencil_i18n::tr!("call.eval_args").into_owned()),
			},
			world:    world(op)?,
			frame:    opt_str(op, "frame")?.map(str::to_owned),
		},
		"capture" => WebCall::Capture {
			rect:   op
				.get("rect")
				.filter(|r| !r.is_null())
				.map(rect)
				.transpose()?,
			full:   opt_bool(op, "full")?.unwrap_or(false),
			scale:  opt_f64(op, "scale")?.unwrap_or(1.0),
			format: match opt_str(op, "format")?.unwrap_or("png") {
				"png" => ImageEncoding::Png,
				"jpeg" | "jpg" => {
					let quality = opt_f64(op, "quality")?.unwrap_or(80.0).clamp(1.0, 100.0);
					// Clamped to 1..=100 above.
					#[expect(
						clippy::cast_possible_truncation,
						clippy::cast_sign_loss,
						reason = "clamped"
					)]
					ImageEncoding::Jpeg(quality.round() as u8)
				},
				other => {
					return Err(stencil_i18n::tr!("call.capture_format", other = format!("{other:?}"),));
				},
			},
		},
		"pdf" => WebCall::Pdf,
		"input" => {
			let events = op
				.get("events")
				.and_then(Json::as_array)
				.ok_or_else(|| stencil_i18n::tr!("call.input_events").into_owned())?;
			WebCall::Input(events.iter().map(input).collect::<Result<_, _>>()?)
		},
		"edit" => WebCall::Edit(match str_field(op, "action")? {
			"copy" => WebEdit::Copy,
			"cut" => WebEdit::Cut,
			"paste" => WebEdit::Paste,
			"selectAll" => WebEdit::SelectAll,
			"undo" => WebEdit::Undo,
			"redo" => WebEdit::Redo,
			other => return Err(stencil_i18n::tr!("call.edit_action", other = format!("{other:?}"))),
		}),
		"cookies" => WebCall::Cookies,
		"setCookie" => WebCall::SetCookie(cookie(
			op.get("cookie")
				.ok_or_else(|| stencil_i18n::tr!("call.cookie_missing",).into_owned())?,
		)?),
		"deleteCookie" => WebCall::DeleteCookie {
			name:   str_field(op, "name")?.to_owned(),
			domain: str_field(op, "domain")?.to_owned(),
			path:   opt_str(op, "path")?.unwrap_or("/").to_owned(),
		},
		"scripts" => {
			let scripts = op
				.get("scripts")
				.and_then(Json::as_array)
				.ok_or_else(|| stencil_i18n::tr!("call.scripts_array").into_owned())?;
			WebCall::Scripts(scripts.iter().map(script).collect::<Result<_, _>>()?)
		},
		"agent" => WebCall::Agent(opt_str(op, "value")?.map(str::to_owned)),
		"appearance" => WebCall::Appearance(match opt_str(op, "value")? {
			None => None,
			Some("dark") => Some(true),
			Some("light") => Some(false),
			Some(other) => {
				return Err(stencil_i18n::tr!("call.appearance", other = format!("{other:?}")));
			},
		}),
		"media" => WebCall::Media(opt_str(op, "value")?.map(str::to_owned)),
		"dialogs" => WebCall::Dialogs(bool_field(op, "report")?),
		"dialog" => WebCall::Dialog {
			accept: bool_field(op, "accept")?,
			text:   opt_str(op, "text")?.map(str::to_owned),
		},
		"files" => WebCall::Files(match op.get("paths") {
			None | Some(Json::Null) => None,
			Some(Json::Array(paths)) => Some(
				paths
					.iter()
					.map(|p| {
						p.as_str()
							.map(PathBuf::from)
							.ok_or_else(|| stencil_i18n::tr!("call.file_path").into_owned())
					})
					.collect::<Result<_, _>>()?,
			),
			Some(_) => return Err(stencil_i18n::tr!("call.files_paths").into_owned()),
		}),
		"downloads" => WebCall::Downloads(opt_str(op, "dir")?.map(PathBuf::from)),
		"allow" => WebCall::Allow(match op.get("hosts") {
			None | Some(Json::Null) => None,
			Some(Json::Array(hosts)) => Some(
				hosts
					.iter()
					.map(|h| {
						h.as_str()
							.map(str::to_owned)
							.ok_or_else(|| stencil_i18n::tr!("call.allowed_host").into_owned())
					})
					.collect::<Result<_, _>>()?,
			),
			Some(_) => return Err(stencil_i18n::tr!("call.allow_hosts").into_owned()),
		}),
		"credentials" => {
			WebCall::Credentials(match (opt_str(op, "username")?, opt_str(op, "password")?) {
				(Some(user), Some(password)) => Some((user.to_owned(), password.to_owned())),
				(None, None) => None,
				_ => {
					return Err(stencil_i18n::tr!("call.credentials_pair").into_owned());
				},
			})
		},
		"insecure" => WebCall::Insecure(bool_field(op, "value")?),
		"find" => WebCall::Find {
			text:      str_field(op, "text")?.to_owned(),
			backwards: op.get("backwards").and_then(Json::as_bool),
		},
		other => return Err(stencil_i18n::tr!("call.unknown", other = format!("{other:?}"))),
	})
}

/// `answer` as JSON (see the [module docs](self)); image and PDF bytes as
/// base64.
pub fn answer_json(answer: WebAnswer) -> Json {
	match answer {
		WebAnswer::Done | WebAnswer::Value(None) => json!({}),
		WebAnswer::Find { count, current } => json!({ "count": count, "current": current }),
		WebAnswer::Value(Some(text)) => {
			json!({ "value": serde_json::from_str::<Json>(&text).unwrap_or(Json::String(text)) })
		},
		WebAnswer::Image { data, mime, width, height } => {
			json!({ "data": STANDARD.encode(data), "mime": mime, "width": width, "height": height })
		},
		WebAnswer::Pdf(data) => {
			json!({ "data": STANDARD.encode(data), "mime": stencil_filetype::mime::APPLICATION_PDF })
		},
		WebAnswer::Cookies(cookies) => {
			json!({ "cookies": cookies.iter().map(cookie_json).collect::<Vec<_>>() })
		},
	}
}

/// `event` as JSON: an object named by its `type` (see the
/// [module docs](self)).
pub fn page_json(event: &WebPageEvent) -> Json {
	match event {
		WebPageEvent::Message { body, world, main, url } => json!({
			"type": "message", "body": body, "world": world_name(*world), "main": main, "url": url,
		}),
		WebPageEvent::Frame { name, main, url } => {
			json!({ "type": "frame", "name": name, "main": main, "url": url })
		},
		WebPageEvent::Dialog { kind, message, default, url } => {
			let kind = match kind {
				DialogKind::Alert => "alert",
				DialogKind::Confirm => "confirm",
				DialogKind::Prompt => "prompt",
				DialogKind::BeforeUnload => "beforeunload",
			};
			json!({ "type": "dialog", "kind": kind, "message": message, "default": default, "url": url })
		},
		WebPageEvent::Chooser { multiple, directories } => {
			json!({ "type": "chooser", "multiple": multiple, "directories": directories })
		},
		WebPageEvent::Download { id, url, path, state } => {
			let mut out = json!({
				"type": "download",
				"id": id,
				"url": url,
				"path": path.as_ref().map(|p| p.to_string_lossy()),
			});
			let (state, error) = match state {
				DownloadState::Started => ("started", None),
				DownloadState::Finished => ("finished", None),
				DownloadState::Failed(error) => ("failed", Some(error)),
			};
			out["state"] = json!(state);
			if let Some(error) = error {
				out["error"] = json!(error);
			}
			out
		},
		WebPageEvent::Response { url, status, mime, headers, main } => {
			let mut map = Map::new();
			for (name, value) in headers {
				match map.get_mut(name) {
					Some(Json::String(kept)) => {
						kept.push_str(", ");
						kept.push_str(value);
					},
					_ => {
						map.insert(name.clone(), json!(value));
					},
				}
			}
			json!({
				"type": "response", "url": url, "status": status, "mime": mime, "headers": map, "main": main,
			})
		},
		WebPageEvent::Committed(url) => json!({ "type": "committed", "url": url }),
		WebPageEvent::Loaded(url) => json!({ "type": "loaded", "url": url }),
		WebPageEvent::Blocked(url) => json!({ "type": "blocked", "url": url }),
	}
}

/// `cookie` as JSON.
fn cookie_json(cookie: &WebCookie) -> Json {
	json!({
		"name": cookie.name,
		"value": cookie.value,
		"domain": cookie.domain,
		"path": cookie.path,
		"expires": cookie.expires,
		"httpOnly": cookie.http_only,
		"secure": cookie.secure,
		"sameSite": cookie.same_site,
	})
}

/// The cookie JSON `value` describes.
fn cookie(value: &Json) -> Result<WebCookie, String> {
	Ok(WebCookie {
		name:      str_field(value, "name")?.to_owned(),
		value:     str_field(value, "value")?.to_owned(),
		domain:    str_field(value, "domain")?.to_owned(),
		path:      opt_str(value, "path")?.unwrap_or("/").to_owned(),
		expires:   opt_f64(value, "expires")?,
		http_only: opt_bool(value, "httpOnly")?.unwrap_or(false),
		secure:    opt_bool(value, "secure")?.unwrap_or(false),
		same_site: opt_str(value, "sameSite")?.map(str::to_owned),
	})
}

/// The script JSON `value` describes.
fn script(value: &Json) -> Result<WebScript, String> {
	Ok(WebScript {
		source:     str_field(value, "source")?.to_owned(),
		world:      world(value)?,
		all_frames: match opt_str(value, "frames")?.unwrap_or("main") {
			"main" => false,
			"all" => true,
			other => {
				return Err(stencil_i18n::tr!("call.script_frames", other = format!("{other:?}")));
			},
		},
		at_end:     match opt_str(value, "at")?.unwrap_or("start") {
			"start" => false,
			"end" => true,
			other => return Err(stencil_i18n::tr!("call.script_time", other = format!("{other:?}"))),
		},
	})
}

/// The input step JSON `value` describes.
fn input(value: &Json) -> Result<WebInput, String> {
	let x = || f64_field(value, "x");
	let y = || f64_field(value, "y");
	Ok(match str_field(value, "type")? {
		"mouse" => {
			let action = match str_field(value, "action")? {
				"move" => PointerAction::Move,
				"down" => PointerAction::Down,
				"up" => PointerAction::Up,
				other => {
					return Err(stencil_i18n::tr!("call.mouse_action", other = format!("{other:?}"),));
				},
			};
			let button = match opt_str(value, "button")?.unwrap_or("left") {
				"left" => PointerButton::Primary,
				"right" => PointerButton::Secondary,
				"middle" => PointerButton::Auxiliary,
				other => {
					return Err(stencil_i18n::tr!("call.mouse_button", other = format!("{other:?}"),));
				},
			};
			let clicks = opt_f64(value, "clicks")?.map_or_else(
				|| u32::from(action != PointerAction::Move),
				|n| {
					// Click counts are small non-negative integers.
					#[expect(
						clippy::cast_possible_truncation,
						clippy::cast_sign_loss,
						reason = "clamped"
					)]
					let n = n.clamp(0.0, 16.0) as u32;
					n
				},
			);
			WebInput::Mouse { action, x: x()?, y: y()?, button, clicks, mods: mods(value)? }
		},
		"wheel" => WebInput::Wheel {
			x:    x()?,
			y:    y()?,
			dx:   opt_f64(value, "dx")?.unwrap_or(0.0),
			dy:   opt_f64(value, "dy")?.unwrap_or(0.0),
			mods: mods(value)?,
		},
		"key" => WebInput::Key {
			down: match str_field(value, "action")? {
				"down" => true,
				"up" => false,
				other => {
					return Err(stencil_i18n::tr!("call.key_action", other = format!("{other:?}")));
				},
			},
			key:  str_field(value, "key")?.to_owned(),
			code: opt_str(value, "code")?.map(str::to_owned),
			text: opt_str(value, "text")?.map(str::to_owned),
			mods: mods(value)?,
		},
		"text" => WebInput::Text(str_field(value, "text")?.to_owned()),
		other => return Err(stencil_i18n::tr!("call.input_type", other = format!("{other:?}"))),
	})
}

/// The modifiers `value`'s `mods` lists.
fn mods(value: &Json) -> Result<Modifiers, String> {
	let mut mods = Modifiers::default();
	let Some(names) = value.get("mods").filter(|m| !m.is_null()) else {
		return Ok(mods);
	};
	let names = names
		.as_array()
		.ok_or_else(|| stencil_i18n::tr!("call.input_mods").into_owned())?;
	for name in names {
		match name
			.as_str()
			.ok_or_else(|| stencil_i18n::tr!("call.input_mod_name").into_owned())?
		{
			"shift" => mods.shift = true,
			"ctrl" | "control" => mods.secondary = true,
			"alt" | "option" => mods.alt = true,
			"meta" | "cmd" | "command" => mods.primary = true,
			other => {
				return Err(stencil_i18n::tr!("call.input_modifier", other = format!("{other:?}")));
			},
		}
	}
	Ok(mods)
}

/// The rectangle JSON `value` describes.
fn rect(value: &Json) -> Result<stencil_platform::Rect, String> {
	Ok(stencil_platform::Rect::new(
		f64_field(value, "x")? as f32,
		f64_field(value, "y")? as f32,
		f64_field(value, "width")? as f32,
		f64_field(value, "height")? as f32,
	))
}

/// `value`'s `world` (default: the page's).
fn world(value: &Json) -> Result<WebWorld, String> {
	match opt_str(value, "world")?.unwrap_or("page") {
		"page" => Ok(WebWorld::Page),
		"isolated" => Ok(WebWorld::Isolated),
		other => Err(stencil_i18n::tr!("call.world", other = format!("{other:?}"))),
	}
}

/// `world`'s JSON name.
const fn world_name(world: WebWorld) -> &'static str {
	match world {
		WebWorld::Page => "page",
		WebWorld::Isolated => "isolated",
	}
}

/// `value`'s string field `key`.
fn str_field<'a>(value: &'a Json, key: &str) -> Result<&'a str, String> {
	value
		.get(key)
		.and_then(Json::as_str)
		.ok_or_else(|| stencil_i18n::tr!("call.string_field", key = key))
}

/// `value`'s string field `key`, when present and not `null`.
fn opt_str<'a>(value: &'a Json, key: &str) -> Result<Option<&'a str>, String> {
	match value.get(key) {
		None | Some(Json::Null) => Ok(None),
		Some(Json::String(s)) => Ok(Some(s)),
		Some(_) => Err(stencil_i18n::tr!("call.string_field", key = key)),
	}
}

/// `value`'s boolean field `key`.
fn bool_field(value: &Json, key: &str) -> Result<bool, String> {
	value
		.get(key)
		.and_then(Json::as_bool)
		.ok_or_else(|| stencil_i18n::tr!("call.boolean_field", key = key))
}

/// `value`'s boolean field `key`, when present and not `null`.
fn opt_bool(value: &Json, key: &str) -> Result<Option<bool>, String> {
	match value.get(key) {
		None | Some(Json::Null) => Ok(None),
		Some(Json::Bool(b)) => Ok(Some(*b)),
		Some(_) => Err(stencil_i18n::tr!("call.boolean_field", key = key)),
	}
}

/// `value`'s number field `key`.
fn f64_field(value: &Json, key: &str) -> Result<f64, String> {
	value
		.get(key)
		.and_then(Json::as_f64)
		.ok_or_else(|| stencil_i18n::tr!("call.number_field", key = key))
}

/// `value`'s number field `key`, when present and not `null`.
fn opt_f64(value: &Json, key: &str) -> Result<Option<f64>, String> {
	match value.get(key) {
		None | Some(Json::Null) => Ok(None),
		Some(n) => n
			.as_f64()
			.map(Some)
			.ok_or_else(|| stencil_i18n::tr!("call.number_field", key = key)),
	}
}

#[cfg(test)]
mod tests {
	use stencil_ui::{Document, Tag};

	use super::*;

	/// Calls to a page still to be made outlast the rounds before it is, in
	/// order, without holding up other pages' calls.
	#[test]
	fn calls_to_a_waiting_page_stay_queued() {
		let mut doc = Document::new();
		let (waiting, open) = (doc.create(Tag::Div), doc.create(Tag::Div));
		let mut calls = WebCalls::default();
		let first = calls.call(waiting, WebCall::Dialogs(true));
		let other = calls.call(open, WebCall::Dialogs(true));
		let second = calls.call(waiting, WebCall::Dialogs(false));
		let ids = |taken: Vec<(NodeId, u64, WebCall)>| -> Vec<u64> {
			taken.into_iter().map(|(_, id, _)| id).collect()
		};
		assert_eq!(ids(calls.take(&[waiting])), [other]);
		assert_eq!(ids(calls.take(&[waiting])), [0; 0]);
		assert_eq!(ids(calls.take(&[])), [first, second]);
	}

	/// `find` without `backwards` is a new search, with it a step; its
	/// answer carries the engine's count.
	#[test]
	fn find_parses_a_search_and_a_step() {
		let find = |backwards| WebCall::Find { text: String::from("lock"), backwards };
		assert_eq!(parse_call(&json!({ "op": "find", "text": "lock" })), Ok(find(None)));
		assert_eq!(
			parse_call(&json!({ "op": "find", "text": "lock", "backwards": true })),
			Ok(find(Some(true)))
		);
		assert!(parse_call(&json!({ "op": "find" })).is_err());
		assert_eq!(
			answer_json(WebAnswer::Find { count: 3, current: None }),
			json!({ "count": 3, "current": null })
		);
	}

	#[test]
	fn calls_parse_with_their_defaults_and_refuse_bad_fields() {
		let eval = parse_call(&json!({ "op": "eval", "function": "() => 1" })).expect("an eval");
		assert_eq!(eval, WebCall::Eval {
			function: String::from("() => 1"),
			args:     String::from("[]"),
			world:    WebWorld::Page,
			frame:    None,
		});
		let press = parse_call(&json!({
			"op": "input",
			"events": [{ "type": "mouse", "action": "down", "x": 3, "y": 4, "mods": ["shift", "meta"] }],
		}))
		.expect("input");
		let WebCall::Input(events) = press else {
			panic!("an input call")
		};
		let WebInput::Mouse { clicks, button, mods, .. } = &events[0] else {
			panic!("a mouse step")
		};
		assert_eq!(
			(*clicks, *button, mods.shift, mods.primary, mods.secondary),
			(1, PointerButton::Primary, true, true, false)
		);
		assert!(parse_call(&json!({ "op": "eval" })).is_err(), "eval needs a function");
		assert!(parse_call(&json!({ "op": "capture", "format": "gif" })).is_err());
		assert!(parse_call(&json!({ "op": "credentials", "username": "a" })).is_err());
		assert!(parse_call(&json!({ "op": "teleport" })).is_err());
		assert_eq!(
			parse_call(&json!({ "op": "capture", "format": "jpeg", "quality": 250 }))
				.expect("a capture"),
			WebCall::Capture {
				rect:   None,
				full:   false,
				scale:  1.0,
				format: ImageEncoding::Jpeg(100),
			}
		);
	}

	#[test]
	fn answers_carry_values_and_bytes_as_json() {
		assert_eq!(answer_json(WebAnswer::Value(None)), json!({}));
		assert_eq!(
			answer_json(WebAnswer::Value(Some(String::from("[1,\"a\"]")))),
			json!({ "value": [1, "a"] })
		);
		let image = answer_json(WebAnswer::Image {
			data:   vec![1, 2, 3],
			mime:   "image/png",
			width:  2,
			height: 1,
		});
		assert_eq!(image, json!({ "data": "AQID", "mime": "image/png", "width": 2, "height": 1 }));
		let response = page_json(&WebPageEvent::Response {
			url:     String::from("https://a.test/"),
			status:  200,
			mime:    String::from("text/html"),
			headers: vec![
				(String::from("set-cookie"), String::from("a=1")),
				(String::from("set-cookie"), String::from("b=2")),
			],
			main:    true,
		});
		assert_eq!(response["headers"]["set-cookie"], json!("a=1, b=2"));
	}
}

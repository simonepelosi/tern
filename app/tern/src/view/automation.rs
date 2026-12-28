//! Browser automation: the window's side of the daemon's browser relay.
//!
//! Scripts (omp in a pane, `tern browser`; [`crate::daemon`], "Browser
//! automation") open browser pictures in picture over a block and drive
//! their pages; each op arrives as a [`BrowserCall`] from this machine's
//! daemon, or from a remote host's whose own windows run none (its scripts
//! in a pane this window shows), and is answered with `{"ok": …}` or
//! [`browser_error`].
//!
//! A remote host's ops reach only that host's blocks: `open` floats over
//! one of its panes, `blocks` lists its browser blocks, the rest take them
//! alone; the block ids they send and get are its daemon's
//! ([`tag_ids`], [`native_ids`]). Its pages load through the host
//! ([`crate::session::Session::pages_through`]: a window that cannot route
//! them so answers `unsupported`), and nothing reaches this machine beyond
//! the page: `open` and `goto` load http, https and `about:blank`
//! addresses, and `files`, `downloads`, a `clipboard` read and an `edit`
//! paste answer `unsupported` (a clipboard write is what `tern copy` from
//! the host does already).
//!
//! Lua window contexts share this executor through VM-owned awaitables;
//! resetting a VM drops its pending answers, never retargeting a new VM.
//!
//! Tern-level ops work on the session and the view: `open` floats a browser
//! block over `owner` (a `PiP`'s owner when `owner` floats) without taking
//! focus, in its own website data store (`profile`, default `agent`) at a
//! page layout size of its own, or with `how` docks it by `owner` (a split
//! `beside` or `below` it, or `over` it: its slot until the page closes),
//! taking focus, and answers once the page takes calls;
//! `blocks` lists every browser block of the window (the user's too: any
//! of them takes the ops below), `close`, `release` (scripts stop driving
//! the block, which stays), `state`, `goto` (the address the page shows
//! reloads it), `nav`, `viewport`, `dialogs` (the
//! policy this window applies to dialogs as they open), `dialog`, `files`
//! (answers a held chooser, else presets the next; `null` then drops the
//! preset), `events` and
//! `clipboard`. Any other op with a `block` is a runtime call
//! ([`stencil_webview::call`]'s table) handed to the block's page through
//! the document's [`WebCalls`].
//!
//! `snapshot` reads the DOM in an isolated world, preserving document-local
//! element refs for `act` (click/fill/press/select/check/uncheck/hover/scroll).
//! `pick` waits in the same world for the user to click an element (Escape
//! cancels) and answers its ref, selector, role, name, text and box.
//! Like `state` and `blocks`, it never enables Tern's driving or dialog
//! policy. Lua `events` only reads an existing ring; daemon `events` retains
//! its original behavior of arming reports. Native eval still installs the
//! platform browser driver.
//!
//! A block is driven from its first acting runtime op on: its page reports what
//! it does ([`WebReport::Page`]) and its web view's own reports (address,
//! title, progress, failures, history, new windows) into an event ring the
//! `events` op reads by sequence number; a driven page asking for a new
//! window is only reported. Whenever a driven block's native view opens
//! (first made, or made again) the executor turns dialog reports on and
//! replays the settings ops scripts sent (`scripts`, `agent`,
//! `appearance`, `media`, `downloads`, `allow`, `credentials`,
//! `insecure`), in order, the last of each kind. While a driven block is not
//! on screen (another tab shows, an overlay covers it) its page stays live
//! out of sight at its page size ([`keep_live`]), so scripts see the page
//! laid out and running as the user would; `release` ends all of this (the
//! daemon sends it for a JSON script that disconnects, [`crate::daemon`]).
//!
//! Scripts are at work on a driven block ([`Automation::busy`]) while an op
//! on it is in flight and for [`BUSY_MS`] after one comes or is answered.
//! Meanwhile a page they opened, not one of the user's they took over
//! ([`Automation::adopted`]), shows in the tab the user looks at as well
//! (`super::pip`'s guests).
//!
//! Only macOS, Linux and Windows drive pages: elsewhere every op answers
//! `unsupported`. A headless session shows no pages: `open` answers as soon
//! as the page refused its first call, and runtime ops fail with the
//! headless error.

use std::collections::{HashMap, VecDeque};

#[cfg(native)]
use mlua::Lua;
use serde_json::{Value as Json, json};
use stencil_i18n::tr;
use stencil_kit::browser::{Browser, Page};
use stencil_platform::Host;
use stencil_ui::{Document, NodeId, TimerId, gfx::Size};
use stencil_webview::{
	WebCalls, WebDocument as _, WebEvent, WebNav, WebProfile, WebReport,
	call::{self as webcall, DialogKind, WebCall, WebPageEvent, WebWorld},
};
#[cfg(native)]
use tern_plugins::vm::Awaitable;

use super::Tern;
use crate::{
	daemon::browser_error,
	layout::{Corner, Dir},
	session::{
		BrowserCall, Caller, DRIVES_PAGES, Dock, Pane,
		hosts::{self, HostId, LOCAL},
	},
	settings::LinkTarget,
};

/// How long an `open` waits for its page to take calls (ms).
const OPEN_MS: f64 = 10_000.0;
/// How long scripts count as at work on a block after an op on it comes
/// or is answered (ms): long enough to bridge the steps of one task.
const BUSY_MS: f64 = 4_000.0;
/// Events each driven block keeps.
const RING: usize = 4096;
/// The page layout size an `open` gives by default (CSS px).
const DEFAULT_SIZE: Size = Size::new(1280.0, 800.0);
/// The largest page layout size scripts may ask for (CSS px, each side).
const MAX_SIZE: f64 = 16_384.0;
/// The runtime ops that change a page's settings: remembered per block and
/// replayed on a new native view.
const SETTINGS: [&str; 8] =
	["scripts", "agent", "appearance", "media", "downloads", "allow", "credentials", "insecure"];

/// Why an op failed: its error kind and message.
#[derive(Debug)]
struct Fail {
	/// `invalid`, `not_found`, `unsupported`, `js` or `failed`.
	kind:    &'static str,
	/// What went wrong.
	message: String,
}

impl Fail {
	/// A failure of `kind`.
	fn new(kind: &'static str, message: impl Into<String>) -> Self {
		Self { kind, message: message.into() }
	}

	/// A request that does not read.
	fn invalid(message: impl Into<String>) -> Self {
		Self::new("invalid", message)
	}
}

/// An op's result, or why it failed.
type Answer = Result<Json, Fail>;

/// How the window answers a driven page's dialogs as they open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
	/// Alerts and leave-page questions accepted at once, confirms and
	/// prompts held for `dialog`.
	Default,
	/// Every dialog accepted (a prompt with its default answer).
	Accept,
	/// Every dialog dismissed.
	Dismiss,
}

/// A driven block's events, oldest first, numbered from 1.
#[derive(Debug)]
struct Ring {
	/// At most [`RING`] events with their numbers.
	events: VecDeque<(u64, Json)>,
	/// The next event's number.
	next:   u64,
}

impl Ring {
	/// An empty ring.
	const fn new() -> Self {
		Self { events: VecDeque::new(), next: 1 }
	}

	/// Adds `event` (a JSON object) under the next number, dropping the
	/// oldest past [`RING`].
	fn push(&mut self, mut event: Json) {
		if let Json::Object(fields) = &mut event {
			fields.insert(String::from("seq"), json!(self.next));
		}
		self.events.push_back((self.next, event));
		self.next += 1;
		if self.events.len() > RING {
			self.events.pop_front();
		}
	}

	/// The events numbered after `after`, the number to ask after next time
	/// and how many of the ones asked for the ring dropped already.
	fn since(&self, after: u64) -> Json {
		let events: Vec<&Json> = self
			.events
			.iter()
			.filter(|(seq, _)| *seq > after)
			.map(|(_, event)| event)
			.collect();
		let oldest = self.events.front().map_or(self.next, |(seq, _)| *seq);
		json!({
			"events": events,
			"next": self.next - 1,
			"dropped": oldest.saturating_sub(after.saturating_add(1)),
		})
	}
}

/// A browser block scripts drive.
#[derive(Debug)]
struct Driven {
	/// The block.
	block:    u64,
	/// The settings ops sent (op name, the op), the last of each kind, in
	/// the order sent.
	settings: Vec<(String, Json)>,
	/// How dialogs are answered.
	policy:   Policy,
	/// A dialog waits for `dialog`.
	dialog:   bool,
	/// A file chooser waits for `files`.
	chooser:  bool,
	/// The files call the next file chooser gets ([`WebCall::Files`]).
	preset:   Option<WebCall>,
	/// What happened.
	ring:     Ring,
	/// A native view shows the page (it reported [`WebReport::Opened`]).
	opened:   bool,
	/// The size (CSS px) its page last laid out at on screen, docked.
	size:     Option<Size>,
	/// Scripts took it over from the user (their first op on a block they
	/// did not `open`).
	adopted:  bool,
	/// The document time (ms) it stays busy until ([`touch`]).
	busy:     f64,
	/// The browser view's one pending check for the end of script activity.
	idle:     Option<(NodeId, TimerId)>,
}

/// What a script's answer to a held dialog or file chooser consumed: held
/// again when the page refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Held {
	/// A dialog ([`Driven::dialog`]).
	Dialog,
	/// A file chooser ([`Driven::chooser`]).
	Chooser,
}

/// Where an automation answer belongs; a Lua handle does not keep its VM state
/// alive.
#[derive(Clone, Debug)]
enum To {
	/// A request relayed by the daemon.
	Script(Caller),
	/// An awaitable owned by the original Lua VM, never a replacement VM.
	#[cfg(native)]
	Lua { lua: Lua, id: u64 },
}

#[cfg(native)]
impl To {
	/// Whether this answer belongs to the Lua VM being reset.
	fn owns(&self, lua: &Lua) -> bool {
		matches!(self, Self::Lua { lua: owner, .. }
			if owner.weak() == lua.weak())
	}
}

/// What a runtime call's answer is for.
#[derive(Clone, Debug)]
enum Waiting {
	/// A script's op on `block` (`eval`: a failure is the script's throw
	/// once a page shows).
	Relay {
		/// Where its answer goes.
		to:    To,
		/// The block.
		block: u64,
		/// It is an `eval`.
		eval:  bool,
		/// It answers a held dialog or chooser.
		held:  Option<Held>,
	},
	/// A snapshot, without dialog reports or a driven-block entry.
	Read { to: To, block: u64 },
	/// Resolving an action's isolated-world ref before trusted input.
	Act { to: To, block: u64, node: NodeId, op: Json },
	/// An action's native steps, played in order and stopped on failure.
	Steps { to: To, block: u64, node: NodeId, calls: VecDeque<WebCall> },
	/// The first call on an `open`ed block's page: its answer means the
	/// page takes calls.
	Arm {
		/// The block.
		block: u64,
	},
	/// The window's own on `block`'s page (dialog reports, replays, policy
	/// answers).
	Own {
		/// The block.
		block: u64,
	},
}

impl Waiting {
	/// Whether it answers a script's op (not the window's own call).
	const fn asked(&self) -> bool {
		!matches!(self, Self::Arm { .. } | Self::Own { .. })
	}

	/// The block whose page the call went to.
	const fn block(&self) -> u64 {
		match self {
			Self::Relay { block, .. }
			| Self::Read { block, .. }
			| Self::Act { block, .. }
			| Self::Steps { block, .. }
			| Self::Arm { block }
			| Self::Own { block } => *block,
		}
	}
}

/// An `open` waiting for its page.
#[derive(Debug)]
struct Opening {
	/// The block it made.
	block:   u64,
	/// Where its answer goes.
	to:      To,
	/// The address it opened.
	url:     String,
	/// The opening deadline on the browser view, canceled when answered.
	timeout: (NodeId, TimerId),
}

/// The executor's state: the document's web calls and what they are for,
/// the driven blocks, pending opens and clipboard reads.
#[derive(Debug, Default)]
pub struct Automation {
	/// Calls on the pages, for the window to hand over.
	web:     WebCalls,
	/// Blocks scripts drive.
	blocks:  Vec<Driven>,
	/// What each call in flight is for.
	waiting: HashMap<u64, Waiting>,
	/// `open`s waiting for their page.
	opening: Vec<Opening>,
	/// Clipboard ops waiting for the host, in the order they came: the
	/// text to write, or `None` to read.
	clips:   Vec<(To, Option<String>)>,
}

impl Automation {
	/// The calls queued on the pages
	/// ([`stencil_webview::HasWebViews::web_calls`]).
	pub const fn web_calls(&mut self) -> &mut WebCalls {
		&mut self.web
	}

	/// Whether scripts drive browser block `block`.
	pub fn drives(&self, block: u64) -> bool {
		self.blocks.iter().any(|d| d.block == block)
	}

	/// Whether scripts drive block `block` and are at work on it at
	/// document time `now`: an op on it in flight, or one that came or was
	/// answered in the last [`BUSY_MS`].
	pub fn busy(&self, block: u64, now: f64) -> bool {
		let Some(driven) = self.blocks.iter().find(|d| d.block == block) else {
			return false;
		};
		driven.busy > now
			|| self.opening.iter().any(|o| o.block == block)
			|| self
				.waiting
				.values()
				.any(|w| w.asked() && w.block() == block)
	}

	/// Whether scripts drive block `block` having taken it over from the
	/// user, rather than opening it.
	pub fn adopted(&self, block: u64) -> bool {
		self.blocks.iter().any(|d| d.block == block && d.adopted)
	}
}

/// Runs the ops the daemons relayed since the last poll ([`Tern::poll`]).
pub fn run(app: &mut Tern) {
	let _span = tracing::trace_span!("automation_batch").entered();
	forget_gone(app);
	for BrowserCall { caller, json } in app.session.out.take_browser_calls() {
		let mut op = serde_json::from_str::<Json>(&json).unwrap_or(Json::Null);
		tag_ids(caller.host(), &mut op);
		let to = To::Script(caller);
		if let Some(answer) = execute(app, &to, &op) {
			reply(app, &to, answer);
		}
	}
}

/// Runs a browser operation for an awaitable held by `lua`.
#[cfg(native)]
pub fn call(app: &mut Tern, lua: &Lua, id: u64, op: &Json) {
	let to = To::Lua { lua: lua.clone(), id };
	if let Some(answer) = execute(app, &to, op) {
		reply(app, &to, answer);
	}
}

/// Drops in-flight answers belonging to a reset VM; late native results are
/// ignored.
#[cfg(native)]
pub fn cancel(app: &mut Tern, lua: &Lua) {
	app.automation.waiting.retain(|_, waiting| match waiting {
		Waiting::Relay { to, .. }
		| Waiting::Read { to, .. }
		| Waiting::Act { to, .. }
		| Waiting::Steps { to, .. } => !to.owns(lua),
		Waiting::Arm { .. } | Waiting::Own { .. } => true,
	});
	for opening in app.automation.opening.extract_if(.., |o| o.to.owns(lua)) {
		let (owner, timer) = opening.timeout;
		app.ui.cancel_timer_for(owner, timer);
	}
	app.automation.clips.retain(|(to, _)| !to.owns(lua));
}

/// Runs the clipboard ops waiting for the host, in the order they came
/// ([`stencil_window::Doc::sync`]).
pub fn sync(app: &mut Tern, host: &mut Host) {
	for (to, write) in std::mem::take(&mut app.automation.clips) {
		let answer = match write {
			Some(text) => {
				host.set_clipboard_text(&text);
				json!({})
			},
			None => json!({ "text": host.clipboard_text() }),
		};
		reply(app, &to, Ok(answer));
	}
}

/// What element `node`'s web view reported
/// ([`stencil_webview::HasWebViews::web_report`]).
pub fn report(app: &mut Tern, node: NodeId, report: WebReport) {
	match report {
		WebReport::Answer { call, result } => answered(app, call, result),
		WebReport::Opened => {
			let Some(block) = block_of_node(app, node) else {
				return;
			};
			let Some(driven) = app.automation.blocks.iter_mut().find(|d| d.block == block) else {
				return;
			};
			driven.opened = true;
			let settings: Vec<Json> = driven.settings.iter().map(|(_, op)| op.clone()).collect();
			let web = &mut app.automation.web;
			let mut own = vec![web.call(node, WebCall::Dialogs(true))];
			own.extend(
				settings
					.iter()
					.filter_map(|op| webcall::parse_call(op).ok())
					.map(|op| web.call(node, op)),
			);
			app.automation
				.waiting
				.extend(own.into_iter().map(|id| (id, Waiting::Own { block })));
			finish_open(app, block);
		},
		WebReport::Page(event) => {
			if let Some(block) = block_of_node(app, node) {
				page_report(app, block, node, &event);
			}
		},
	}
}

/// Records what driven block `block`'s web view reported of its page
/// (address, title, progress, a failure, history); nothing for other
/// blocks.
pub fn page_event(app: &mut Tern, block: u64, event: &WebEvent) {
	let event = match event {
		WebEvent::Url(url) => json!({ "type": "url", "url": url }),
		WebEvent::Title(title) => json!({ "type": "title", "title": title }),
		WebEvent::Progress(value) => json!({ "type": "progress", "value": value }),
		WebEvent::Failed(message) => json!({ "type": "failed", "message": message }),
		WebEvent::Gone(message) => json!({ "type": "gone", "message": message }),
		WebEvent::History { back, forward } => {
			json!({ "type": "history", "back": back, "forward": forward })
		},
		_ => return,
	};
	if let Some(driven) = app.automation.blocks.iter_mut().find(|d| d.block == block) {
		driven.ring.push(event);
	}
}

/// Block `block`'s page asked for a new window at `url`: recorded, and
/// `true` (nothing opens), when scripts drive it.
pub fn new_window(app: &mut Tern, block: u64, url: &str) -> bool {
	let Some(driven) = app.automation.blocks.iter_mut().find(|d| d.block == block) else {
		return false;
	};
	driven.ring.push(json!({ "type": "newWindow", "url": url }));
	true
}

/// Sends `answer` where `to` says.
fn reply(app: &Tern, to: &To, answer: Answer) {
	tracing::debug!(
		success = answer.is_ok(),
		kind = answer.as_ref().err().map(|fail| fail.kind),
		"automation operation answered"
	);
	match to {
		To::Script(caller) => {
			let json = match answer {
				Ok(mut value) => {
					if caller.host() != LOCAL {
						native_ids(&mut value);
					}
					json!({ "ok": value }).to_string()
				},
				Err(fail) => browser_error(fail.kind, &fail.message),
			};
			app.session.answer_browser(caller, json);
		},
		#[cfg(native)]
		To::Lua { lua, id } => {
			let value = match answer {
				Ok(value) => json!({ "ok": value }),
				Err(fail) => json!({ "error": { "kind": fail.kind, "message": fail.message } }),
			};
			Awaitable::settle(
				lua,
				*id,
				tern_plugins::api::json::from_json(lua, &value).map_err(|e| e.to_string()),
			);
		},
	}
}

/// Runs `op` from `to`: its answer, or `None` when it comes later.
fn execute(app: &mut Tern, to: &To, op: &Json) -> Option<Answer> {
	if !DRIVES_PAGES {
		return Some(Err(Fail::new(
			"unsupported",
			tr!("stage.automation.browser_automation_needs_tern_on_macos"),
		)));
	}
	if !op.is_object() {
		return Some(Err(Fail::invalid(tr!("stage.automation.a_browser_op_is_a_json"))));
	}
	let Some(name) = op.get("op").and_then(Json::as_str) else {
		return Some(Err(Fail::invalid(tr!("stage.automation.op_names_the_operation"))));
	};
	let _span = tracing::debug_span!("automation_op", kind = name).entered();
	tracing::debug!(kind = name, "automation operation received");
	let host = host_of_caller(to);
	if host != LOCAL {
		if !app.session.pages_through(host) {
			return Some(Err(Fail::new(
				"unsupported",
				tr!("stage.automation.remote_host_pages_load_here"),
			)));
		}
		if let Err(fail) = remote_may(name, op) {
			return Some(Err(fail));
		}
	}
	match name {
		"open" => open(app, to, op).err().map(Err),
		"blocks" => Some(Ok(blocks(app, host))),
		"clipboard" => clipboard(app, to, op),
		_ => match block_of(app, host, op) {
			Err(fail) => Some(Err(fail)),
			Ok(block) => {
				let answer = on_block(app, to, block, name, op);
				touch(app, block);
				answer
			},
		},
	}
}

/// The host whose blocks `to` may drive: a script's daemon's, this
/// machine's for a Lua window context.
const fn host_of_caller(to: &To) -> HostId {
	match to {
		To::Script(caller) => caller.host(),
		#[cfg(native)]
		To::Lua { .. } => LOCAL,
	}
}

/// Block id `id` as a script of host `host` says it: its daemon's own for
/// a remote host's ([`tag_ids`]).
const fn said_id(host: HostId, id: u64) -> u64 {
	if host == LOCAL { id } else { hosts::native(id) }
}

/// Whether a remote host's script may run op `name` (`op`) here: not one
/// that reaches this machine's files or clipboard, nor an address that
/// would load from this machine rather than through the host.
fn remote_may(name: &str, op: &Json) -> Result<(), Fail> {
	let reaches = match name {
		"files" | "downloads" => true,
		"clipboard" => op.get("text").is_none_or(Json::is_null),
		"edit" => op.get("action").and_then(Json::as_str) == Some("paste"),
		_ => false,
	};
	if reaches {
		return Err(Fail::new(
			"unsupported",
			tr!("stage.automation.remote_host_op_reaches_this_machine", op = name),
		));
	}
	let url = match name {
		"open" | "goto" => op.get("url").and_then(Json::as_str).unwrap_or_default(),
		_ => "",
	};
	if url.is_empty() || loads_through_host(url) {
		Ok(())
	} else {
		Err(Fail::new("unsupported", tr!("stage.automation.remote_host_url_scheme", op = name)))
	}
}

/// Whether `url` loads through a remote host's page proxy: http and https
/// addresses, and the blank page, which loads nothing.
fn loads_through_host(url: &str) -> bool {
	let url = url.trim();
	url.eq_ignore_ascii_case("about:blank")
		|| url.split_once(':').is_some_and(|(scheme, _)| {
			scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
		})
}

/// Op `op` from host `host`'s script with its daemon's ids (`owner`,
/// `block`) as this window tags them; a script of this machine's says them
/// so already.
fn tag_ids(host: HostId, op: &mut Json) {
	if host == LOCAL {
		return;
	}
	for key in ["owner", "block"] {
		if let Some(id) = op.get_mut(key)
			&& let Some(tagged) = id.as_u64().map(|n| hosts::tagged(host, n))
		{
			*id = json!(tagged);
		}
	}
}

/// Answer `answer` to a remote host's script with the block ids it holds
/// (an `open`'s `block`, `blocks`' `block` and `owner`) as its daemon
/// knows them.
fn native_ids(answer: &mut Json) {
	let untag = |entry: &mut Json| {
		for key in ["block", "owner"] {
			if let Some(id) = entry.get_mut(key)
				&& let Some(native) = id.as_u64().map(hosts::native)
			{
				*id = json!(native);
			}
		}
	};
	untag(answer);
	if let Some(blocks) = answer.get_mut("blocks").and_then(Json::as_array_mut) {
		blocks.iter_mut().for_each(untag);
	}
}

/// Runs op `name` (`op`) from `to` on browser block `block`: its answer, or
/// `None` when it comes later.
fn on_block(app: &mut Tern, to: &To, block: u64, name: &str, op: &Json) -> Option<Answer> {
	let Some(node) = app
		.stage
		.registered::<stencil_kit::browser::Browser>(block)
		.and_then(|web| web.page(&app.ui))
	else {
		return Some(Err(no_block(host_of_caller(to), block)));
	};
	let target = Target { to, block, node };
	match name {
		"close" => Some(Ok(close(app, block))),
		"release" => Some(Ok(release(app, block, node))),
		"state" => Some(Ok(state(app, block, node))),
		"snapshot" => snapshot(app, &target, op).err().map(Err),
		"act" => act(app, &target, op).err().map(Err),
		"pick" => {
			pick(app, &target);
			None
		},
		"goto" => Some(goto(app, block, op)),
		"nav" => Some(nav(app, node, op)),
		"viewport" => Some(viewport(app, block, op)),
		"dialogs" => Some(dialogs(app, block, node, op)),
		"events" => {
			let after = op.get("after").and_then(Json::as_u64).unwrap_or(0);
			let answer = match to {
				To::Script(_) => driven(app, block, node).ring.since(after),
				#[cfg(native)]
				To::Lua { .. } => app
					.automation
					.blocks
					.iter()
					.find(|d| d.block == block)
					.map_or_else(|| Ring::new().since(after), |d| d.ring.since(after)),
			};
			Some(Ok(answer))
		},
		"dialog" | "files" => {
			let answer = match webcall::parse_call(op) {
				Ok(answer) => answer,
				Err(message) => return Some(Err(Fail::invalid(message))),
			};
			let driven = driven(app, block, node);
			let (held, flag) = if name == "dialog" {
				(Held::Dialog, &mut driven.dialog)
			} else {
				(Held::Chooser, &mut driven.chooser)
			};
			if std::mem::take(flag) {
				send(app, &target, name, answer, Some(held));
				return None;
			}
			match answer {
				_ if held == Held::Dialog => {
					Some(Err(Fail::new("failed", tr!("stage.automation.no_dialog_is_open"))))
				},
				// No chooser is open: files arm the next one, `null` disarms.
				WebCall::Files(None) => {
					driven.preset = None;
					Some(Ok(json!({})))
				},
				files => {
					driven.preset = Some(files);
					Some(Ok(json!({})))
				},
			}
		},
		_ => match webcall::parse_call(op) {
			Ok(web) => {
				remember(driven(app, block, node), name, op);
				send(app, &target, name, web, None);
				None
			},
			Err(message) => Some(Err(Fail::invalid(message))),
		},
	}
}

/// Where a script's runtime call goes: its caller, the block and the
/// block's page element.
struct Target<'a> {
	/// Where the answer goes.
	to:    &'a To,
	/// The block.
	block: u64,
	/// Its page element.
	node:  NodeId,
}

/// Isolated-world snapshot and action-ref resolution.
const SNAPSHOT: &str = include_str!("automation/snapshot.js");

/// Evaluates the shared DOM reader in its private, document-local world.
fn dom_call(op: &Json) -> WebCall {
	WebCall::Eval {
		function: SNAPSHOT.to_owned(),
		args:     json!([op]).to_string(),
		world:    WebWorld::Isolated,
		frame:    None,
	}
}

/// Queues a read without making the block driven.
fn snapshot(app: &mut Tern, target: &Target<'_>, op: &Json) -> Result<(), Fail> {
	for field in ["depth", "nodes"] {
		if let Some(value) = op.get(field)
			&& value.as_u64().is_none()
		{
			return Err(Fail::invalid(format!("snapshot: `{field}` is a nonnegative integer")));
		}
	}
	for (field, allowed) in [("mode", ["outline", "text"]), ("format", ["tree", "text"])] {
		if let Some(value) = op.get(field)
			&& !value.as_str().is_some_and(|value| allowed.contains(&value))
		{
			return Err(Fail::invalid(format!("snapshot: unknown `{field}`")));
		}
	}
	if let Some(root) = op.get("root")
		&& !root.is_string()
	{
		return Err(Fail::invalid(tr!("stage.automation.snapshot_root_is_a_ref_or")));
	}
	let id = app.automation.web.call(target.node, dom_call(op));
	app.automation
		.waiting
		.insert(id, Waiting::Read { to: target.to.clone(), block: target.block });
	Ok(())
}

/// Puts the page in element-picker mode (hover highlights, a click picks,
/// Escape cancels) without making the block driven; answers the picked
/// element's snapshot ref or `{cancelled: true}`. A newer pick on the page
/// cancels a waiting one.
fn pick(app: &mut Tern, target: &Target<'_>) {
	let id = app
		.automation
		.web
		.call(target.node, dom_call(&json!({ "op": "pick" })));
	app.automation
		.waiting
		.insert(id, Waiting::Read { to: target.to.clone(), block: target.block });
}

/// Resolves a stable ref before dispatching trusted native input.
fn act(app: &mut Tern, target: &Target<'_>, op: &Json) -> Result<(), Fail> {
	let action = op
		.get("action")
		.and_then(Json::as_str)
		.ok_or_else(|| Fail::invalid(tr!("stage.automation.act_action_names_the_action")))?;
	if !matches!(
		action,
		"click" | "fill" | "press" | "select" | "check" | "uncheck" | "hover" | "scroll"
	) {
		return Err(Fail::invalid(tr!("stage.automation.act_unknown_action")));
	}
	if op
		.get("ref")
		.and_then(Json::as_str)
		.is_none_or(str::is_empty)
	{
		return Err(Fail::invalid(tr!("stage.automation.act_ref_names_a_snapshot_element")));
	}
	if matches!(action, "fill" | "select") && !op.get("text").is_some_and(Json::is_string) {
		return Err(Fail::invalid(tr!("stage.automation.act_text_is_required")));
	}
	if action == "press" {
		press_events(op, false)?;
	}
	for field in ["dx", "dy"] {
		if let Some(value) = op.get(field)
			&& value.as_f64().is_none()
		{
			return Err(Fail::invalid(format!("act: `{field}` is a number")));
		}
	}
	driven(app, target.block, target.node);
	let id = app.automation.web.call(target.node, dom_call(op));
	app.automation.waiting.insert(id, Waiting::Act {
		to:    target.to.clone(),
		block: target.block,
		node:  target.node,
		op:    op.clone(),
	});
	Ok(())
}

/// Key chords, one string or an array of strings, as native key down/up pairs.
fn press_events(op: &Json, generate: bool) -> Result<Vec<webcall::WebInput>, Fail> {
	let keys = op
		.get("keys")
		.ok_or_else(|| Fail::invalid(tr!("stage.automation.act_press_keys_is_required")))?;
	let chords = match keys {
		Json::String(_) => std::slice::from_ref(keys),
		Json::Array(keys) => keys.as_slice(),
		_ => return Err(Fail::invalid(tr!("stage.automation.act_press_keys_is_a_chord"))),
	};
	if chords.is_empty() {
		return Err(Fail::invalid(tr!("stage.automation.act_press_keys_must_not_be")));
	}
	let mut events = Vec::with_capacity(if generate { chords.len() * 2 } else { 0 });
	for chord in chords {
		let chord = chord
			.as_str()
			.ok_or_else(|| Fail::invalid(tr!("stage.automation.act_press_keys_holds_strings")))?;
		let (parts, key) = chord.rsplit_once('+').unwrap_or(("", chord));
		if key.is_empty() {
			return Err(Fail::invalid(tr!("stage.automation.act_press_empty_key")));
		}
		let mut mods = stencil_ui::Modifiers::default();
		for part in parts.split('+').filter(|part| !part.is_empty()) {
			if part.eq_ignore_ascii_case("shift") {
				mods.shift = true;
			} else if part.eq_ignore_ascii_case("ctrl") || part.eq_ignore_ascii_case("control") {
				mods.secondary = true;
			} else if part.eq_ignore_ascii_case("alt") || part.eq_ignore_ascii_case("option") {
				mods.alt = true;
			} else if part.eq_ignore_ascii_case("meta")
				|| part.eq_ignore_ascii_case("cmd")
				|| part.eq_ignore_ascii_case("command")
			{
				mods.primary = true;
			} else {
				return Err(Fail::invalid(tr!("stage.automation.act_press_unknown_modifier")));
			}
		}
		let key = match key {
			"Space" => " ",
			"Esc" => "Escape",
			other => other,
		};
		if generate {
			for down in [true, false] {
				events.push(webcall::WebInput::Key {
					down,
					key: key.to_owned(),
					code: None,
					text: None,
					mods,
				});
			}
		}
	}
	Ok(events)
}

/// A DOM eval's payload, including structured stale-ref and invalid-target
/// failures.
fn dom_answer(result: Result<webcall::WebAnswer, String>) -> Answer {
	let value = webcall::answer_json(result.map_err(|message| Fail::new("failed", message))?)
		.get("value")
		.cloned()
		.ok_or_else(|| Fail::new("failed", tr!("stage.automation.dom_reader_returned_no_value")))?;
	if let Some(error) = value.get("error") {
		let kind = match error.get("kind").and_then(Json::as_str) {
			Some("not_found") => "not_found",
			_ => "invalid",
		};
		return Err(Fail::new(
			kind,
			error
				.get("message")
				.and_then(Json::as_str)
				.unwrap_or("DOM operation failed"),
		));
	}
	Ok(value)
}

/// Plays action steps in order, retaining the final DOM facts as its result.
fn action_steps(op: &Json, point: &Json) -> Result<VecDeque<WebCall>, Fail> {
	let mut calls = VecDeque::new();
	if point.get("skip") != Some(&Json::Bool(true)) {
		let action = op["action"].as_str().unwrap_or_default();
		let x = point["x"]
			.as_f64()
			.ok_or_else(|| Fail::new("failed", tr!("stage.automation.no_element_center")))?;
		let y = point["y"]
			.as_f64()
			.ok_or_else(|| Fail::new("failed", tr!("stage.automation.no_element_center")))?;
		let mods = stencil_ui::Modifiers::default();
		let mouse = |action| webcall::WebInput::Mouse {
			action,
			x,
			y,
			button: stencil_ui::PointerButton::Primary,
			clicks: u32::from(action != webcall::PointerAction::Move),
			mods,
		};
		let mut events = vec![mouse(webcall::PointerAction::Move)];
		if matches!(action, "click" | "fill" | "check" | "uncheck") {
			events.push(mouse(webcall::PointerAction::Down));
			events.push(mouse(webcall::PointerAction::Up));
		}
		if action == "press" {
			events.extend(press_events(op, true)?);
		}
		if action == "scroll" {
			events.push(webcall::WebInput::Wheel {
				x,
				y,
				dx: op.get("dx").and_then(Json::as_f64).unwrap_or(0.0),
				dy: op.get("dy").and_then(Json::as_f64).unwrap_or(600.0),
				mods,
			});
		}
		calls.push_back(WebCall::Input(events));
		if action == "fill" {
			calls.push_back(WebCall::Edit(webcall::WebEdit::SelectAll));
			calls.push_back(WebCall::Input(vec![webcall::WebInput::Text(
				op["text"].as_str().unwrap_or_default().to_owned(),
			)]));
		}
	}
	calls.push_back(WebCall::Eval {
		function: String::from("() => ({done:true,url:location.href,title:document.title})"),
		args:     String::from("[]"),
		world:    WebWorld::Isolated,
		frame:    None,
	});
	Ok(calls)
}

/// Queues the next native action step.
fn step(app: &mut Tern, to: To, block: u64, node: NodeId, mut calls: VecDeque<WebCall>) {
	if let Some(call) = calls.pop_front() {
		let id = app.automation.web.call(node, call);
		app.automation
			.waiting
			.insert(id, Waiting::Steps { to, block, node, calls });
	}
}

/// `open`: a browser block floating over `owner`, answered once its page
/// takes calls (or after [`OPEN_MS`] without, closed again, as `failed`).
/// With `show: false` it is parked before it ever mounts: it never shows
/// or takes the focus, and its page stays live at `width` × `height`
/// ([`keep_live`]) until the user deals it. With `how` it docks by `owner`
/// instead ([`Dock`]: `beside`, `below`, `over`) and takes the focus, its
/// page laid out at the block's size.
///
/// # Errors
/// A request that does not read (`how` with `corner` or `show: false`
/// among them), an owner in no tab of this window, or (`unsupported`) a
/// docked web page of a pane on this machine while web links open in the
/// default browser ([`LinkTarget::Browser`]), which its program opens
/// there.
fn open(app: &mut Tern, to: &To, op: &Json) -> Result<(), Fail> {
	let owner = op
		.get("owner")
		.and_then(Json::as_u64)
		.ok_or_else(|| Fail::invalid(tr!("stage.automation.open_owner_names_the_block_to")))?;
	let url = match op.get("url") {
		None | Some(Json::Null) => "about:blank",
		Some(Json::String(url)) if url.is_empty() => "about:blank",
		Some(Json::String(url)) => url,
		Some(_) => return Err(Fail::invalid(tr!("stage.automation.open_url_must_be_a_string"))),
	}
	.to_owned();
	let corner = match op.get("corner") {
		None | Some(Json::Null) => None,
		Some(corner) => Some(
			corner
				.as_str()
				.and_then(Corner::parse)
				.ok_or_else(|| Fail::invalid(tr!("stage.automation.open_corner_is_tl_tr_bl")))?,
		),
	};
	let width = size_field(op, "width")?.unwrap_or_else(|| f64::from(DEFAULT_SIZE.w));
	let height = size_field(op, "height")?.unwrap_or_else(|| f64::from(DEFAULT_SIZE.h));
	let profile = match op.get("profile") {
		// Settings › General › Browser's store for agents' pages.
		None => app.session.agent_page_profile(owner),
		Some(Json::Null) => WebProfile::Default,
		Some(Json::String(name)) if !name.is_empty() => WebProfile::Named(name.clone()),
		Some(_) => return Err(Fail::invalid(tr!("stage.automation.open_profile_must_be_a_name"))),
	};
	let show = match op.get("show") {
		None | Some(Json::Null) => true,
		Some(Json::Bool(show)) => *show,
		Some(_) => return Err(Fail::invalid(tr!("stage.automation.open_show_must_be_true_or"))),
	};
	let dock = match op.get("how") {
		None | Some(Json::Null) => None,
		Some(how) => Some(match how.as_str() {
			Some("beside") => Dock::Side(Dir::Right),
			Some("below") => Dock::Side(Dir::Down),
			Some("over") => Dock::Over,
			_ => return Err(Fail::invalid(tr!("stage.automation.open_how_is_beside_below_or"))),
		}),
	};
	if dock.is_some() && (corner.is_some() || !show) {
		return Err(Fail::invalid(tr!("stage.automation.open_corner_and_show_false_place")));
	}
	let missing = || {
		let owner = said_id(host_of_caller(to), owner);
		Fail::new("not_found", format!("no block {owner} in this window's tabs"))
	};
	if hosts::host_of(owner) != host_of_caller(to) {
		return Err(missing());
	}
	// A page docked by its pane (`how`) is one a program there opens for
	// the user to look at, as a link clicked in its output: with web links
	// opening in the default browser (Settings › General › Links) it is
	// refused, and the program opens it there itself. Only for a pane on
	// this machine: the default browser does not reach another host's
	// `localhost`, which a browser block does.
	if dock.is_some()
		&& app.session.settings.link_target == LinkTarget::Browser
		&& super::browser::is_web(&url)
		&& hosts::on_this_machine(hosts::host_of(owner))
	{
		return Err(Fail::new(
			"unsupported",
			"web links open in the default browser here (Settings › General › Links): open the page \
			 there",
		));
	}
	let page = Page { profile, ..Page::new(url.clone()) };
	#[expect(clippy::cast_possible_truncation, reason = "page sizes are small")]
	let natural = Size::new(width as f32, height as f32);
	let block = match dock {
		Some(dock) => app.session.open_browser_by(owner, page, dock),
		None => {
			app.session
				.open_browser_pip(owner, page, corner.unwrap_or(Corner::BottomRight), natural)
		},
	}
	.ok_or_else(missing)?;
	if !show {
		// Parked before the render that mounts it: nothing flashes.
		app.session.park_pane(block);
	}
	app.render();
	let Some((root, node)) = app
		.stage
		.registered::<Browser>(block)
		.and_then(|web| web.page(&app.ui).map(|node| (web.root(), node)))
	else {
		app.session.close_pane(block);
		app.render();
		return Err(Fail::new("failed", tr!("stage.automation.the_browser_block_did_not_mount")));
	};
	let mut driven = Driven::new(block);
	if !show {
		// No picture in picture keeps its page size: the block does.
		driven.size = Some(natural);
	}
	app.automation.blocks.push(driven);
	// At work on it, a shown one shows wherever the user looks
	// (`super::pip`'s guests); a parked one stays in the deck.
	touch(app, block);
	let arm = app.automation.web.call(node, WebCall::Dialogs(true));
	app.automation.waiting.insert(arm, Waiting::Arm { block });
	let timer = app.ui.after_for(root, OPEN_MS, move |doc| {
		super::defer(doc, move |app| open_timed_out(app, block));
	});
	app.automation
		.opening
		.push(Opening { block, to: to.clone(), url, timeout: (root, timer) });
	Ok(())
}

/// Page size field `name` of `op`, if given: CSS px from 1 to
/// [`MAX_SIZE`].
fn size_field(op: &Json, name: &str) -> Result<Option<f64>, Fail> {
	match op.get(name) {
		None | Some(Json::Null) => Ok(None),
		Some(value) => value
			.as_f64()
			.filter(|v| (1.0..=MAX_SIZE).contains(v))
			.map(Some)
			.ok_or_else(|| Fail::invalid(format!("`{name}` must be 1 to {MAX_SIZE} CSS px"))),
	}
}

/// Answers the `open` that made block `block` with `answer` (the block and
/// its address when `None`), if it still waits.
fn finish_open_with(app: &mut Tern, block: u64, answer: Option<Fail>) {
	let Some(at) = app.automation.opening.iter().position(|o| o.block == block) else {
		return;
	};
	let Opening { to, url, timeout: (owner, timer), .. } = app.automation.opening.swap_remove(at);
	app.ui.cancel_timer_for(owner, timer);
	let answer = answer.map_or_else(|| Ok(json!({ "block": block, "url": url })), Err);
	reply(app, &to, answer);
	touch(app, block);
}

/// Answers the `open` that made block `block`: its page takes calls.
fn finish_open(app: &mut Tern, block: u64) {
	finish_open_with(app, block, None);
}

/// Block `block`'s page never took a call: its `open` fails and the block
/// goes.
fn open_timed_out(app: &mut Tern, block: u64) {
	if !app.automation.opening.iter().any(|o| o.block == block) {
		return;
	}
	let message = format!("the page did not open within {} s", OPEN_MS / 1000.0);
	finish_open_with(app, block, Some(Fail::new("failed", message)));
	app.session.close_pane(block);
	app.render();
}

/// The browser block of host `host` `op`'s `block` names in this window.
fn block_of(app: &Tern, host: HostId, op: &Json) -> Result<u64, Fail> {
	let block = op
		.get("block")
		.and_then(Json::as_u64)
		.ok_or_else(|| Fail::invalid(tr!("stage.automation.block_names_the_browser_block")))?;
	let browser = hosts::host_of(block) == host
		&& app.session.pane(block).and_then(Pane::page).is_some()
		&& app
			.stage
			.registered::<stencil_kit::browser::Browser>(block)
			.is_some();
	if browser {
		Ok(block)
	} else {
		Err(no_block(host, block))
	}
}

/// Block `block` is no browser block of this window, said to a script of
/// host `host` ([`said_id`]).
fn no_block(host: HostId, block: u64) -> Fail {
	let block = said_id(host, block);
	Fail::new("not_found", format!("no browser block {block} in this window"))
}

/// The browser block whose page element is `node`.
fn block_of_node(app: &Tern, node: NodeId) -> Option<u64> {
	app.stage
		.registered_entries::<stencil_kit::browser::Browser>()
		.find(|(_, web)| web.page(&app.ui) == Some(node))
		.map(|(block, _)| block)
}

/// Block `block` (page element `node`) as driven: made driven on its first
/// op (its page reports dialogs from then on).
fn driven(app: &mut Tern, block: u64, node: NodeId) -> &mut Driven {
	if let Some(at) = app.automation.blocks.iter().position(|d| d.block == block) {
		return &mut app.automation.blocks[at];
	}
	// A block the user opened: its page is most likely showing.
	let opened = app.ui.web_slot(node).is_some_and(|s| !s.url.is_empty());
	let own = app.automation.web.call(node, WebCall::Dialogs(true));
	app.automation.waiting.insert(own, Waiting::Own { block });
	app.automation
		.blocks
		.push(Driven { opened, adopted: true, ..Driven::new(block) });
	let at = app.automation.blocks.len() - 1;
	&mut app.automation.blocks[at]
}

impl Driven {
	/// Block `block`, opened by scripts and driven from now on.
	const fn new(block: u64) -> Self {
		Self {
			block,
			settings: Vec::new(),
			policy: Policy::Default,
			dialog: false,
			chooser: false,
			preset: None,
			ring: Ring::new(),
			opened: false,
			size: None,
			adopted: false,
			busy: 0.0,
			idle: None,
		}
	}

	/// Keep one check per browser even when an operation outlasts the busy
	/// interval.
	fn check_idle(&mut self, doc: &mut Document, owner: NodeId, wait: f64) {
		let block = self.block;
		let timer = doc.after_for(owner, wait, move |doc| {
			super::defer(doc, move |app| settle(app, block, owner));
		});
		self.idle = Some((owner, timer));
	}

	fn cancel_idle(&self, doc: &mut Document) {
		if let Some((owner, timer)) = self.idle {
			doc.cancel_timer_for(owner, timer);
		}
	}
}

/// Scripts are at work on driven block `block`: busy
/// ([`Automation::busy`]) for [`BUSY_MS`] more. A page they opened, idle
/// until now, shows in other tabs again (`super::pip`'s guests) until
/// [`settle`] finds them done.
fn touch(app: &mut Tern, block: u64) {
	let now = app.ui.now;
	let Some(driven) = app.automation.blocks.iter_mut().find(|d| d.block == block) else {
		return;
	};
	let woke = driven.busy <= now && !driven.adopted;
	driven.busy = now + BUSY_MS;
	if woke {
		if driven.idle.is_none()
			&& let Some(web) = app.stage.registered::<Browser>(block)
		{
			driven.check_idle(&mut app.ui, web.root(), BUSY_MS);
		}
		app.render();
	}
}

/// Hides driven block `block` from other tabs once scripts are done with
/// it ([`touch`]), else looks again when they may be.
fn settle(app: &mut Tern, block: u64, owner: NodeId) {
	let now = app.ui.now;
	let Some(at) = app
		.automation
		.blocks
		.iter()
		.position(|d| d.block == block && d.idle.is_some_and(|(node, _)| node == owner))
	else {
		return;
	};
	let driven = &mut app.automation.blocks[at];
	driven.idle = None;
	let wait = if driven.busy > now {
		driven.busy - now
	} else if app.automation.busy(block, now) {
		// An op in flight: its answer touches the block again.
		BUSY_MS
	} else {
		app.render();
		return;
	};
	app.automation.blocks[at].check_idle(&mut app.ui, owner, wait);
}

/// Keeps the pages scripts drive live while their block is not on screen
/// (run before the window syncs its web views).
///
/// Each lays out out of sight ([`stencil_ui::Document::set_web_offstage`])
/// at a picture in picture's page size, else the size the block last showed
/// at, else [`DEFAULT_SIZE`]. Undriven pages hide as background tabs do.
pub fn keep_live(app: &mut Tern) {
	let Tern { automation, stage, session, ui, .. } = app;
	for driven in &mut automation.blocks {
		let Some(node) = stage
			.registered::<stencil_kit::browser::Browser>(driven.block)
			.and_then(|web| web.page(ui))
		else {
			continue;
		};
		let natural = session.pip(driven.block).and_then(|p| p.natural);
		if natural.is_none() {
			let rect = ui.rect(node).raw();
			if rect.w > 0.0 && rect.h > 0.0 {
				driven.size = Some(rect.size());
			}
		}
		let size = natural.or(driven.size).unwrap_or(DEFAULT_SIZE);
		ui.set_web_offstage(node, Some(size));
	}
}

/// Forgets what scripts did with browser blocks that are gone.
///
/// A block closed by a script, the user or another window (checked on
/// every poll and render): an `open` still waiting for it fails, its calls
/// in flight answer `not_found` now (the page's late answers are dropped),
/// and its events, settings and presets go.
pub fn forget_gone(app: &mut Tern) {
	let Tern { automation, session, ui, .. } = app;
	let gone = |block: u64| session.pane(block).and_then(Pane::page).is_none();
	let any_gone = automation.blocks.iter().any(|d| gone(d.block))
		|| automation.opening.iter().any(|o| gone(o.block))
		|| automation.waiting.values().any(|w| gone(w.block()));
	if !any_gone {
		return;
	}
	for driven in automation.blocks.extract_if(.., |d| gone(d.block)) {
		driven.cancel_idle(ui);
	}
	let closed: Vec<Opening> = automation
		.opening
		.extract_if(.., |o| gone(o.block))
		.collect();
	let lost: Vec<_> = automation
		.waiting
		.extract_if(|_, waiting| gone(waiting.block()))
		.filter_map(|(_, waiting)| match waiting {
			Waiting::Relay { to, block, .. }
			| Waiting::Read { to, block }
			| Waiting::Act { to, block, .. }
			| Waiting::Steps { to, block, .. } => Some((to, block)),
			Waiting::Arm { .. } | Waiting::Own { .. } => None,
		})
		.collect();
	for Opening { to, timeout: (owner, timer), .. } in closed {
		app.ui.cancel_timer_for(owner, timer);
		reply(
			app,
			&to,
			Err(Fail::new("failed", tr!("stage.automation.the_browser_block_closed_before_its"))),
		);
	}
	for (to, block) in lost {
		let host = host_of_caller(&to);
		reply(app, &to, Err(no_block(host, block)));
	}
}

/// `blocks`: every browser block of host `host` in this window, docked or
/// floating, the user's and scripts': its address and title, the block it
/// floats over (`null` docked), whether it is on screen and whether
/// scripts drive it.
fn blocks(app: &Tern, host: HostId) -> Json {
	let visible = app.session.tab().map_or_default(|t| t.visible());
	let blocks: Vec<Json> = app
		.stage
		.registered_entries::<stencil_kit::browser::Browser>()
		.filter(|&(block, _)| hosts::host_of(block) == host)
		.filter_map(|(block, _)| {
			let page = app.session.pane(block)?.page()?;
			Some(json!({
				"block": block,
				"url": shown_url(page),
				"title": page.title,
				"owner": app.session.pip(block).map(|p| p.owner),
				"shown": shown(app, &visible, block),
				"driven": app.automation.drives(block),
			}))
		})
		.collect();
	json!({ "blocks": blocks })
}

/// Whether block `block`'s page is on screen: among the `visible` blocks of
/// the tab shown or a picture in picture shown there (an agent's from
/// another tab too), and no overlay hides or covers it.
fn shown(app: &Tern, visible: &[u64], block: u64) -> bool {
	(visible.contains(&block) || app.pip.on_screen(block))
		&& app
			.stage
			.registered::<stencil_kit::browser::Browser>(block)
			.and_then(|web| web.page(&app.ui))
			.is_some_and(|page| {
				app.ui
					.web_slot(page)
					.is_some_and(|s| !s.hidden && !s.covered)
			})
}

/// The address `page` shows (`about:blank` while blank).
fn shown_url(page: &Page) -> &str {
	if page.url.is_empty() {
		"about:blank"
	} else {
		&page.url
	}
}

/// `close`: the block goes, its page with it (what scripts did with it
/// goes as the render forgets it, [`forget_gone`]).
fn close(app: &mut Tern, block: u64) -> Json {
	app.session.close_pane(block);
	app.render();
	json!({})
}

/// `release`: scripts stop driving block `block` (page element `node`),
/// which stays: a dialog or file chooser held for them is dismissed, the
/// page settings they gave go back to the defaults, its dialogs and new
/// windows are the user's again and its events go. Nothing for a block
/// scripts do not drive.
fn release(app: &mut Tern, block: u64, node: NodeId) -> Json {
	let Some(at) = app.automation.blocks.iter().position(|d| d.block == block) else {
		return json!({});
	};
	let driven = app.automation.blocks.swap_remove(at);
	driven.cancel_idle(&mut app.ui);
	if app.automation.opening.iter().any(|o| o.block == block) {
		let failure = Fail::new("failed", "browser automation released before the page opened");
		finish_open_with(app, block, Some(failure));
	}
	let mut calls = Vec::new();
	if driven.dialog {
		calls.push(WebCall::Dialog { accept: false, text: None });
	}
	if driven.chooser {
		calls.push(WebCall::Files(None));
	}
	calls.extend(
		driven
			.settings
			.iter()
			.filter_map(|(name, _)| default_setting(name)),
	);
	calls.push(WebCall::Dialogs(false));
	for call in calls {
		let id = app.automation.web.call(node, call);
		app.automation.waiting.insert(id, Waiting::Own { block });
	}
	app.ui.set_web_offstage(node, None);
	// Undriven, it shows only in its own tab again.
	app.render();
	json!({})
}

/// The call putting settings op `name` ([`SETTINGS`]) back to its default.
fn default_setting(name: &str) -> Option<WebCall> {
	Some(match name {
		"scripts" => WebCall::Scripts(Vec::new()),
		"agent" => WebCall::Agent(None),
		"appearance" => WebCall::Appearance(None),
		"media" => WebCall::Media(None),
		"downloads" => WebCall::Downloads(None),
		"allow" => WebCall::Allow(None),
		"credentials" => WebCall::Credentials(None),
		"insecure" => WebCall::Insecure(false),
		_ => return None,
	})
}

/// `state`: what block `block`'s page (element `node`) shows.
fn state(app: &mut Tern, block: u64, node: NodeId) -> Json {
	// A parked block lays its page out at the size it keeps out of sight
	// ([`keep_live`]).
	let parked = || {
		app.session
			.parked(block)
			.then(|| {
				app.automation
					.blocks
					.iter()
					.find(|d| d.block == block)?
					.size
			})
			.flatten()
	};
	let size = super::pip::expanded_page(app, block)
		.or_else(|| app.session.pip(block).and_then(|p| p.natural))
		.or_else(parked)
		.unwrap_or_else(|| app.ui.rect(node).raw().size());
	let (width, height) = (f64::from(size.w), f64::from(size.h));
	let visible = app.session.tab().map_or_default(|t| t.visible());
	let shown = shown(app, &visible, block);
	let focused = app.ui.web_slot(node).is_some_and(|s| s.focused);
	let Some(page) = app.session.pane(block).and_then(Pane::page) else {
		return json!({});
	};
	json!({
		"url": shown_url(page),
		"title": page.title,
		"loading": page.loading.is_some(),
		"progress": page.loading.map_or(1.0, f64::from),
		"back": page.back,
		"forward": page.forward,
		"width": width,
		"height": height,
		"shown": shown,
		"focused": focused,
		"error": page.error,
	})
}

/// `goto`: block `block`'s page loads `url` ([`super::browser::load`]: it
/// reloads when it shows `url` already).
fn goto(app: &mut Tern, block: u64, op: &Json) -> Answer {
	let url = op
		.get("url")
		.and_then(Json::as_str)
		.filter(|u| !u.is_empty())
		.ok_or_else(|| Fail::invalid(tr!("stage.automation.goto_url_is_the_address_to")))?;
	super::browser::load(app, block, url);
	Ok(json!({}))
}

/// `nav`: back, forward, reload or stop on page element `node`.
fn nav(app: &mut Tern, node: NodeId, op: &Json) -> Answer {
	let nav = match op.get("go").and_then(Json::as_str) {
		Some("back") => WebNav::Back,
		Some("forward") => WebNav::Forward,
		Some("reload") => WebNav::Reload,
		Some("stop") => WebNav::Stop,
		_ => return Err(Fail::invalid(tr!("stage.automation.nav_go_is_back_forward_reload"))),
	};
	app.ui.web_nav(node, nav);
	Ok(json!({}))
}

/// `viewport`: floating or parked driven block `block`'s page layout size.
fn viewport(app: &mut Tern, block: u64, op: &Json) -> Answer {
	let (Some(width), Some(height)) = (size_field(op, "width")?, size_field(op, "height")?) else {
		return Err(Fail::invalid(tr!("stage.automation.viewport_width_and_height_are_the")));
	};
	#[expect(clippy::cast_possible_truncation, reason = "page sizes are small")]
	let natural = Size::new(width as f32, height as f32);
	if app.session.parked(block)
		&& let Some(driven) = app.automation.blocks.iter_mut().find(|d| d.block == block)
	{
		// Out of sight, its page lays out at this size ([`keep_live`]).
		driven.size = Some(natural);
		app.render();
		return Ok(json!({}));
	}
	if !app.session.is_pip(block) {
		return Err(Fail::new("failed", tr!("stage.automation.the_block_is_docked_its_page")));
	}
	app.session.set_pip_natural(block, natural);
	app.render();
	Ok(json!({}))
}

/// `dialogs`: how block `block`'s dialogs are answered as they open.
fn dialogs(app: &mut Tern, block: u64, node: NodeId, op: &Json) -> Answer {
	let policy = match op.get("policy").and_then(Json::as_str) {
		Some("default") => Policy::Default,
		Some("accept") => Policy::Accept,
		Some("dismiss") => Policy::Dismiss,
		_ => return Err(Fail::invalid(tr!("stage.automation.dialogs_policy_is_accept_dismiss_or"))),
	};
	driven(app, block, node).policy = policy;
	Ok(json!({}))
}

/// `clipboard`: writes `text` to the system clipboard, or reads it; both
/// run in [`sync`] in the order they came.
fn clipboard(app: &mut Tern, to: &To, op: &Json) -> Option<Answer> {
	let write = match op.get("text") {
		None | Some(Json::Null) => None,
		Some(Json::String(text)) => Some(text.clone()),
		Some(_) => {
			return Some(Err(Fail::invalid(tr!("stage.automation.clipboard_text_must_be_a_string"))));
		},
	};
	app.automation.clips.push((to.clone(), write));
	None
}

/// Remembers runtime op `name` (`op`) on `driven` when it is a setting, to
/// replay on new native views.
fn remember(driven: &mut Driven, name: &str, op: &Json) {
	if SETTINGS.contains(&name) {
		driven.settings.retain(|(kind, _)| kind != name);
		driven.settings.push((name.to_owned(), op.clone()));
	}
}

/// Hands runtime call `web` (op `name`) to `target`'s page, answered when
/// the page answers; `held`: it answers a held dialog or chooser, held
/// again if the page refuses it.
fn send(app: &mut Tern, target: &Target<'_>, name: &str, web: WebCall, held: Option<Held>) {
	let id = app.automation.web.call(target.node, web);
	let waiting =
		Waiting::Relay { to: target.to.clone(), block: target.block, eval: name == "eval", held };
	app.automation.waiting.insert(id, waiting);
}

/// The page answered call `id`.
fn answered(app: &mut Tern, id: u64, result: Result<webcall::WebAnswer, String>) {
	let Some(waiting) = app.automation.waiting.remove(&id) else {
		return;
	};
	if waiting.asked() {
		touch(app, waiting.block());
	}
	match waiting {
		Waiting::Relay { to, block, eval, held } => {
			let driven = app.automation.blocks.iter_mut().find(|d| d.block == block);
			let shown = driven.as_ref().is_some_and(|d| d.opened);
			if let (Err(_), Some(driven), Some(held)) = (&result, driven, held) {
				match held {
					Held::Dialog => driven.dialog = true,
					Held::Chooser => driven.chooser = true,
				}
			}
			let answer = result
				.map(webcall::answer_json)
				.map_err(|message| Fail::new(if eval && shown { "js" } else { "failed" }, message));
			reply(app, &to, answer);
		},
		Waiting::Read { to, .. } => reply(app, &to, dom_answer(result)),
		Waiting::Act { to, block, node, op } => {
			match dom_answer(result).and_then(|point| action_steps(&op, &point)) {
				Ok(calls) => step(app, to, block, node, calls),
				Err(fail) => reply(app, &to, Err(fail)),
			}
		},
		Waiting::Steps { to, block, node, calls } => {
			if calls.is_empty() {
				reply(app, &to, dom_answer(result));
			} else if let Err(message) = result {
				reply(app, &to, Err(Fail::new("failed", message)));
			} else {
				step(app, to, block, node, calls);
			}
		},
		// Answered either way: the page takes calls (a headless session's
		// refuse them all).
		Waiting::Arm { block } => finish_open(app, block),
		Waiting::Own { .. } => {},
	}
}

/// Records what driven block `block`'s page (element `node`) reported,
/// answering a dialog or file chooser at once as the policy or a preset
/// says.
fn page_report(app: &mut Tern, block: u64, node: NodeId, event: &WebPageEvent) {
	let Some(at) = app.automation.blocks.iter().position(|d| d.block == block) else {
		return;
	};
	#[cfg(target_os = "macos")]
	if matches!(event, WebPageEvent::Committed(_)) {
		super::thumbs::page_committed(app, block, node);
	}
	let mut json = webcall::page_json(event);
	let driven = &mut app.automation.blocks[at];
	let answer = match event {
		WebPageEvent::Dialog { kind, default, .. } => {
			let accept = match (driven.policy, kind) {
				(Policy::Accept, _)
				| (Policy::Default, DialogKind::Alert | DialogKind::BeforeUnload) => Some(true),
				(Policy::Dismiss, _) => Some(false),
				(Policy::Default, DialogKind::Confirm | DialogKind::Prompt) => None,
			};
			json["handled"] = match accept {
				Some(true) => json!("accepted"),
				Some(false) => json!("dismissed"),
				None => Json::Null,
			};
			driven.dialog = accept.is_none();
			accept.map(|accept| WebCall::Dialog { accept, text: default.clone().filter(|_| accept) })
		},
		WebPageEvent::Chooser { .. } => {
			let preset = driven.preset.take();
			json["handled"] = json!(preset.is_some());
			driven.chooser = preset.is_none();
			preset
		},
		_ => None,
	};
	driven.ring.push(json);
	if let Some(answer) = answer {
		let id = app.automation.web.call(node, answer);
		app.automation.waiting.insert(id, Waiting::Own { block });
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_ring_numbers_events_keeps_the_newest_and_counts_what_a_reader_missed() {
		let mut ring = Ring::new();
		for n in 0..RING + 10 {
			ring.push(json!({ "type": "n", "n": n }));
		}
		let all = ring.since(0);
		assert_eq!(all["events"].as_array().map(Vec::len), Some(RING));
		assert_eq!(all["events"][0]["seq"], 11, "the ten oldest went");
		assert_eq!(all["dropped"], 10);
		assert_eq!(all["next"], RING + 10);
		let tail = ring.since(RING as u64 + 8);
		assert_eq!(tail["events"].as_array().map(Vec::len), Some(2));
		assert_eq!(tail["dropped"], 0);
		let past = ring.since(u64::MAX);
		assert_eq!((past["events"].as_array().map(Vec::len), &past["dropped"]), (Some(0), &json!(0)));
	}

	#[test]
	fn a_remote_hosts_script_says_its_daemons_ids_and_reaches_nothing_of_this_machine() {
		let host: HostId = 3;
		let tag = |id| hosts::tagged(host, id);
		// Its ids come in as this window's tags of that host, whatever
		// tag it tried to name; this machine's scripts' pass as they are.
		let mut op = json!({ "op": "open", "owner": 7, "url": "https://example.com" });
		tag_ids(host, &mut op);
		assert_eq!(op["owner"], tag(7));
		let mut forged = json!({ "op": "state", "block": hosts::tagged(5, 9) });
		tag_ids(host, &mut forged);
		assert_eq!(forged["block"], tag(9), "another host's block stays out of reach");
		let mut local = json!({ "op": "state", "block": hosts::tagged(5, 9) });
		tag_ids(LOCAL, &mut local);
		assert_eq!(local["block"], hosts::tagged(5, 9));
		// Its answers go back with its daemon's ids.
		let mut opened = json!({ "block": tag(12), "url": "https://example.com/" });
		native_ids(&mut opened);
		assert_eq!(opened, json!({ "block": 12, "url": "https://example.com/" }));
		let mut listed = json!({ "blocks": [
			{ "block": tag(12), "owner": tag(7), "url": "https://example.com/" },
			{ "block": tag(13), "owner": null },
		] });
		native_ids(&mut listed);
		assert_eq!(
			listed,
			json!({ "blocks": [
				{ "block": 12, "owner": 7, "url": "https://example.com/" },
				{ "block": 13, "owner": null },
			] })
		);
		assert_eq!((said_id(host, tag(12)), said_id(LOCAL, tag(12))), (12, tag(12)));

		// Pages load through the host; what would load from this machine,
		// read its files or clipboard, or write its disk is refused.
		for url in ["https://example.com", "HTTP://127.0.0.1:8765/report.html", "about:blank", ""] {
			assert!(remote_may("goto", &json!({ "url": url })).is_ok(), "{url}");
		}
		assert!(remote_may("open", &json!({ "owner": 7 })).is_ok(), "a blank page");
		for url in ["file:///etc/passwd", "javascript:alert(1)", "data:text/html,x", "example.com"] {
			let refused = remote_may("goto", &json!({ "url": url })).expect_err(url);
			assert_eq!(refused.kind, "unsupported");
			assert!(remote_may("open", &json!({ "owner": 7, "url": url })).is_err(), "{url}");
		}
		for (name, op) in [
			("files", json!({ "paths": ["/Users/me/.ssh/id_ed25519"] })),
			("downloads", json!({ "dir": "/Users/me" })),
			("clipboard", json!({})),
			("edit", json!({ "action": "paste" })),
		] {
			assert_eq!(remote_may(name, &op).map_err(|f| f.kind), Err("unsupported"), "{name}");
		}
		for (name, op) in [
			("clipboard", json!({ "text": "from the host" })),
			("edit", json!({ "action": "copy" })),
			("eval", json!({ "expression": "1" })),
			("snapshot", json!({})),
		] {
			assert!(remote_may(name, &op).is_ok(), "{name}");
		}
	}

	#[cfg(native)]
	#[test]
	fn lua_owner_check_handles_multiple_vms() {
		let lua_a = Lua::new();
		let lua_b = Lua::new();
		let to_a = To::Lua { lua: lua_a.clone(), id: 1 };
		assert!(to_a.owns(&lua_a));
		assert!(!to_a.owns(&lua_b));
	}
}

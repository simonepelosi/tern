//! The browser automation relay (see the [module docs](super)): scripts'
//! [`Request::Browser`] ops go to one window (a local one, else a remote
//! client showing the script's session) as
//! [`Reply::BrowserCall`]s under daemon-allocated call ids, and the
//! window's [`Request::BrowserAnswer`] goes back to the script as
//! [`Reply::Browser`] under the script's own id.
//!
//! Pages live in the windows, so each block an `open` made is pinned to the
//! window that made it (its answer's `ok.block`) until a `close` of it
//! succeeds or the window leaves; later ops on it go there. The relay reads
//! nothing of an op but its `op` and `block`, nor of an answer but an
//! `open`'s `ok.block` and whether a `close` or `release` succeeded; an
//! answer that is not JSON reaches the script as a `failed` error, so every
//! answer is JSON (a JSON script's frame embeds it as it is). It never times
//! out: callers do.
//!
//! A JSON script (omp) holds a session ([`Relay::session`]): the blocks its
//! ops named, or its `open`s made, and did not `close` or `release` go back
//! to the user when it leaves, as a `release` of each to the window its last
//! op on it went to (unless another session still holds it), so a script
//! that died never leaves a page driven. `tern browser` runs one op per
//! connection: what it drives stays driven until a `release`.
//!
//! Beside it, the open relay: a CLI's [`Request::Open`] (`tern open` in a
//! daemon pane, whose window halves' routes should see it) goes to one
//! window that takes opens as [`Reply::OpenCall`], and each of the window's
//! [`Request::OpenAnswer`]s goes back as [`Reply::Open`] until the call
//! ends: on `failed`, `closed`, `transferred` (`tern download`, `tern
//! upload`), `drafted` (`tern mcp`), or `opened` when the request does not
//! `wait`. A window leaving ends its calls as `failed`; with no window to
//! take it, the CLI hears `{"unrouted":true}` at once and opens itself.
//!
//! And the control relay: a CLI's [`Request::Control`] (`tern ctl` in a
//! daemon pane) goes to the local window showing that pane as
//! [`Reply::ControlCall`], and that window's one [`Request::ControlAnswer`]
//! goes back verbatim as [`Reply::Control`]. With no such window, or when it
//! leaves, the CLI hears a control-protocol error line, as it does at once
//! for `quit`: a pane never ends the window it runs in, which is what an
//! agent stopping a `tern serve` it started without `--control` would do.
//!
//! [`Request::Browser`]: super::wire::Request::Browser
//! [`Request::BrowserAnswer`]: super::wire::Request::BrowserAnswer
//! [`Request::Open`]: super::wire::Request::Open
//! [`Request::OpenAnswer`]: super::wire::Request::OpenAnswer
//! [`Request::Control`]: super::wire::Request::Control
//! [`Request::ControlAnswer`]: super::wire::Request::ControlAnswer

use std::collections::HashMap;

use serde_json::Value as Json;

use super::{browser_error, wire::Reply};

/// Connection numbers are reused on restart. The epoch is a decimal string
/// on the JSON boundary so JavaScript clients need not round a u64.
#[derive(Clone, Copy, Debug)]
pub(super) struct BrowserClient {
	pub epoch: u64,
	pub conn:  u64,
}

/// What a relayed op's successful answer does to the pins and to what its
/// script's session holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pin {
	/// An `open`: pin the block it answers with to its window; the session
	/// holds it.
	Open,
	/// A `close` of this block: unpin it; the session holds it no more.
	Close(u64),
	/// A `release` of this block: the session holds it no more.
	Release(u64),
	/// Nothing.
	Keep,
}

/// An op relayed to a window and not answered yet.
#[derive(Debug)]
struct Relayed {
	/// The script's connection; `None` for the relay's own `release` of a
	/// block a leaving session held, whose answer goes nowhere.
	script: Option<u64>,
	/// The script's id for the answer.
	id:     u64,
	/// The window it went to.
	window: u64,
	/// What its answer does to the pins.
	pin:    Pin,
}

/// An open relayed to a window and not ended yet.
#[derive(Debug)]
struct Opening {
	/// The CLI's connection.
	cli:    u64,
	/// The CLI's id for the answers.
	id:     u64,
	/// The window it went to.
	window: u64,
	/// The request waits for its blocks to close (`opened` does not end it).
	wait:   bool,
}

/// A control line relayed to a window and not answered yet.
#[derive(Debug)]
struct Controlling {
	/// The CLI's connection.
	cli:    u64,
	/// The CLI's id for the answer.
	id:     u64,
	/// The window it went to.
	window: u64,
}

/// The relay's state: ops, opens and control lines in flight and pinned
/// blocks.
#[derive(Debug, Default)]
pub(super) struct Relay {
	/// Ops relayed and not answered, by call id.
	calls:    HashMap<u64, Relayed>,
	/// Opens relayed and not ended, by call id.
	opens:    HashMap<u64, Opening>,
	/// Control lines relayed and not answered, by call id.
	controls: HashMap<u64, Controlling>,
	/// The last call id given out (ops, opens and control lines share them).
	last:     u64,
	/// The window each automated block lives in, by block.
	pins:     HashMap<u64, u64>,
	/// What each JSON script's session holds, by connection: the blocks it
	/// named, each with the window its last op on it went to.
	sessions: HashMap<u64, HashMap<u64, u64>>,
}

/// The answer a CLI's open gets when no window takes it.
const UNROUTED: &str = "{\"unrouted\":true}";

/// A frame for a client: its connection and the reply.
pub(super) type Frame = (u64, Reply);

impl Relay {
	/// Script `script` holds a session (a JSON script, omp): the blocks its
	/// ops name go back to the user when it leaves ([`Self::left`]).
	pub(super) fn session(&mut self, script: u64) {
		self.sessions.entry(script).or_default();
	}

	/// Script `script`'s op `id` (`json`): the frame to send, a
	/// [`Reply::BrowserCall`] to the window `choose` picks, given the window
	/// the op's `block` is pinned to (it checks that one is still connected,
	/// else falls back to another), the pane the op's `owner` names and the
	/// client an `on_client` op asks for; or at once a [`Reply::Browser`] to
	/// the script: `list`'s answer to `clients`, or an error when the op is
	/// malformed or no window is there to run it.
	pub(super) fn ask(
		&mut self,
		script: u64,
		id: u64,
		mut json: String,
		list: impl FnOnce() -> String,
		choose: impl FnOnce(Option<u64>, (Option<u64>, Option<BrowserClient>)) -> Option<u64>,
	) -> Frame {
		let _span = tracing::trace_span!("browser_relay", id, bytes = json.len()).entered();
		let Ok(Json::Object(mut op)) = serde_json::from_str::<Json>(&json) else {
			tracing::warn!(id, "malformed browser operation");
			let error = browser_error("invalid", "a browser op is a JSON object");
			return (script, Reply::Browser { id, json: error });
		};
		if op.get("op").and_then(Json::as_str) == Some("clients") {
			return (script, Reply::Browser { id, json: list() });
		}
		// A distinct op, not an optional field: an older daemon must not silently
		// execute the request in the local window's login instead.
		let client = if op.get("op").and_then(Json::as_str) == Some("on_client") {
			let epoch = op
				.get("epoch")
				.and_then(Json::as_str)
				.and_then(|s| s.parse().ok());
			let (Some(epoch), Some(conn), Some(Json::Object(inner))) =
				(epoch, op.get("conn").and_then(Json::as_u64), op.remove("request"))
			else {
				let error =
					browser_error("invalid", "on_client requires an epoch, connection id and request");
				return (script, Reply::Browser { id, json: error });
			};
			op = inner;
			json = serde_json::to_string(&op).expect("a parsed JSON object");
			Some(BrowserClient { epoch, conn })
		} else {
			None
		};
		let block = op.get("block").and_then(Json::as_u64);
		// A block the script took over stays with its window when the script's
		// own pane moves to another.
		let held = self.sessions.get(&script);
		let pinned = block.and_then(|b| self.pins.get(&b).or_else(|| held?.get(&b)).copied());
		let owner = op.get("owner").and_then(Json::as_u64);
		let Some(window) = choose(pinned, (owner, client)) else {
			if client.is_some() {
				let error = browser_error(
					"no_window",
					"that client cannot run this request: take its epoch and connection from `clients` \
					 again, and pick one that shows the request's session and holds its block",
				);
				return (script, Reply::Browser { id, json: error });
			}
			let error = browser_error(
				"no_window",
				"no Tern window is open to show the browser: none on this machine runs browser ops, \
				 and no Tern connected from another machine shows this session",
			);
			return (script, Reply::Browser { id, json: error });
		};
		let pin = match (op.get("op").and_then(Json::as_str), block) {
			(Some("open"), _) => Pin::Open,
			(Some("close"), Some(block)) => Pin::Close(block),
			(Some("release"), Some(block)) => Pin::Release(block),
			_ => Pin::Keep,
		};
		if let (Some(block), Some(held)) = (block, self.sessions.get_mut(&script)) {
			held.insert(block, window);
		}
		let call = self.call(Relayed { script: Some(script), id, window, pin });
		(window, Reply::BrowserCall { call, json })
	}

	/// A fresh call id for `relayed`, remembered until answered.
	fn call(&mut self, relayed: Relayed) -> u64 {
		self.last += 1;
		self.calls.insert(self.last, relayed);
		self.last
	}

	/// Client `from`'s answer `json` to call `call`: the frame for the
	/// script that asked, once, and only from the window the call went to
	/// (anything else is dropped). A successful `open` pins its block to
	/// that window; a successful `close` unpins its block. An answer that is
	/// not JSON becomes a `failed` error.
	pub(super) fn answer(&mut self, from: u64, call: u64, json: String) -> Option<Frame> {
		let _span = tracing::trace_span!("browser_reply", id = call, bytes = json.len()).entered();
		if self.calls.get(&call)?.window != from {
			return None;
		}
		let relayed = self.calls.remove(&call)?;
		let answer = match serde_json::from_str::<Json>(&json) {
			Ok(answer) => answer,
			Err(error) => {
				tracing::warn!(
					id = call,
					line = error.line(),
					column = error.column(),
					"malformed browser reply"
				);
				let error = browser_error("failed", "the Tern window's answer is not JSON");
				return Some((relayed.script?, Reply::Browser { id: relayed.id, json: error }));
			},
		};
		let held = relayed.script.and_then(|s| self.sessions.get_mut(&s));
		match (relayed.pin, answer.get("ok")) {
			(Pin::Open, Some(ok)) => {
				if let Some(block) = ok.get("block").and_then(Json::as_u64) {
					self.pins.insert(block, from);
					if let Some(held) = held {
						held.insert(block, from);
					}
				}
			},
			(Pin::Close(block), Some(_)) => {
				self.pins.remove(&block);
				if let Some(held) = held {
					held.remove(&block);
				}
			},
			(Pin::Release(block), Some(_)) => {
				if let Some(held) = held {
					held.remove(&block);
				}
			},
			_ => {},
		}
		Some((relayed.script?, Reply::Browser { id: relayed.id, json }))
	}

	/// CLI `cli`'s open `id` (`request`, `open::Request` JSON): the frame
	/// to send, a [`Reply::OpenCall`] to `window`, or with no window at once
	/// a [`Reply::Open`] of [`UNROUTED`] to the CLI.
	pub(super) fn open(&mut self, cli: u64, id: u64, request: String, window: Option<u64>) -> Frame {
		let _span = tracing::trace_span!("open_relay", id, bytes = request.len()).entered();
		let Some(window) = window else {
			return (cli, Reply::Open { id, reply: String::from(UNROUTED) });
		};
		let wait = serde_json::from_str::<Json>(&request)
			.ok()
			.and_then(|r| r.get("wait").and_then(Json::as_bool))
			.unwrap_or(false);
		self.last += 1;
		let call = self.last;
		self.opens.insert(call, Opening { cli, id, window, wait });
		(window, Reply::OpenCall { call, request })
	}

	/// Client `from`'s answer `reply` (`open::Reply` JSON) to open call
	/// `call`: the frame for the CLI that asked, only from the window the
	/// call went to (anything else is dropped). The call ends on `failed`,
	/// `closed`, `transferred`, `drafted`, or `opened` when the request does
	/// not wait; an answer that is not JSON reaches the CLI as `failed` and
	/// ends it.
	pub(super) fn open_answer(&mut self, from: u64, call: u64, reply: String) -> Option<Frame> {
		let _span = tracing::trace_span!("open_reply", id = call, bytes = reply.len()).entered();
		let opening = self.opens.get(&call)?;
		if opening.window != from {
			return None;
		}
		let (cli, id, wait) = (opening.cli, opening.id, opening.wait);
		let kind = serde_json::from_str::<Json>(&reply).ok().map(|answer| {
			answer
				.get("reply")
				.and_then(Json::as_str)
				.unwrap_or_default()
				.to_owned()
		});
		let (reply, ends) = match kind.as_deref() {
			None => {
				tracing::warn!(id = call, "malformed open reply");
				(open_failed("the Tern window's answer is not JSON"), true)
			},
			Some("failed" | "closed" | "transferred" | "drafted") => (reply, true),
			Some("opened") => (reply, !wait),
			Some(_) => (reply, false),
		};
		if ends {
			self.opens.remove(&call);
		}
		Some((cli, Reply::Open { id, reply }))
	}

	/// CLI `cli`'s control line `id` (`line`): the frame to send, a
	/// [`Reply::ControlCall`] to `window`, or with no window, or for `quit`,
	/// at once a [`Reply::Control`] error to the CLI.
	pub(super) fn control(&mut self, cli: u64, id: u64, line: String, window: Option<u64>) -> Frame {
		let _span = tracing::trace_span!("control_relay", id, bytes = line.len()).entered();
		if line.split_whitespace().next() == Some("quit") {
			let reply = control_failed(
				"`tern ctl quit` in a pane does not quit the Tern window showing it; to stop a `tern \
				 serve` or a window started with --control EP, pass that --control EP",
			);
			return (cli, Reply::Control { id, reply });
		}
		let Some(window) = window else {
			let reply = control_failed("no Tern window on this machine shows this pane");
			return (cli, Reply::Control { id, reply });
		};
		self.last += 1;
		let call = self.last;
		self.controls.insert(call, Controlling { cli, id, window });
		(window, Reply::ControlCall { call, line })
	}

	/// Client `from`'s reply line `reply` to control call `call`: the frame
	/// for the CLI that asked, once, and only from the window the call went
	/// to (anything else is dropped). The line passes through verbatim.
	pub(super) fn control_answer(&mut self, from: u64, call: u64, reply: String) -> Option<Frame> {
		let _span = tracing::trace_span!("control_reply", id = call, bytes = reply.len()).entered();
		if self.controls.get(&call)?.window != from {
			return None;
		}
		let controlling = self.controls.remove(&call)?;
		Some((controlling.cli, Reply::Control { id: controlling.id, reply }))
	}

	/// Client `client` left: the calls a window held fail as
	/// `window_closed`, its opens as `failed` and its control lines with an
	/// error line (frames for their scripts and CLIs) and its pins go; a
	/// script's or CLI's calls are forgotten (late answers are dropped), and
	/// a session's blocks no other session holds go back to the user (a
	/// `release` frame to each one's window).
	pub(super) fn left(&mut self, client: u64) -> Vec<Frame> {
		self.pins.retain(|_, window| *window != client);
		for held in self.sessions.values_mut() {
			held.retain(|_, window| *window != client);
		}
		let mut frames = Vec::new();
		if let Some(held) = self.sessions.remove(&client) {
			for (block, window) in held {
				if self
					.sessions
					.values()
					.any(|other| other.contains_key(&block))
				{
					continue;
				}
				let json = serde_json::json!({ "op": "release", "block": block }).to_string();
				let call = self.call(Relayed { script: None, id: 0, window, pin: Pin::Keep });
				frames.push((window, Reply::BrowserCall { call, json }));
			}
		}
		self.controls.retain(|_, controlling| {
			if controlling.window == client {
				let reply = control_failed("the Tern window left");
				frames.push((controlling.cli, Reply::Control { id: controlling.id, reply }));
				return false;
			}
			controlling.cli != client
		});
		self.opens.retain(|_, opening| {
			if opening.window == client {
				let reply = open_failed("the window left");
				frames.push((opening.cli, Reply::Open { id: opening.id, reply }));
				return false;
			}
			opening.cli != client
		});
		self.calls.retain(|_, relayed| {
			if relayed.window == client {
				if let Some(script) = relayed.script {
					let error =
						browser_error("window_closed", "the Tern window showing the browser closed");
					frames.push((script, Reply::Browser { id: relayed.id, json: error }));
				}
				return false;
			}
			relayed.script != Some(client)
		});
		frames
	}
}

/// An `open::Reply` `failed` with `error`, as JSON.
fn open_failed(error: &str) -> String {
	serde_json::json!({ "reply": "failed", "error": error }).to_string()
}

/// A control-protocol error line with `error`.
fn control_failed(error: &str) -> String {
	serde_json::json!({ "ok": false, "error": error }).to_string()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The JSON of a [`Reply::Browser`] to `to`, else a panic.
	fn browser(frame: Frame, to: u64) -> (u64, Json) {
		match frame {
			(conn, Reply::Browser { id, json }) if conn == to => {
				(id, serde_json::from_str(&json).expect("answers are JSON"))
			},
			other => panic!("not a browser answer to {to}: {other:?}"),
		}
	}

	/// The call id of a [`Reply::BrowserCall`] to `to`, else a panic.
	fn call(frame: Frame, to: u64) -> u64 {
		match frame {
			(conn, Reply::BrowserCall { call, .. }) if conn == to => call,
			other => panic!("not a call to {to}: {other:?}"),
		}
	}

	#[test]
	fn opens_pin_their_block_until_it_closes_and_answers_come_from_the_callee_only() {
		let mut relay = Relay::default();
		let (script, window, other) = (1, 2, 3);
		let open = call(
			relay.ask(
				script,
				7,
				String::from(r#"{"op":"open","owner":5}"#),
				|| unreachable!(),
				|_, _| Some(window),
			),
			window,
		);
		assert_eq!(
			relay.answer(other, open, String::from(r#"{"ok":{"block":9}}"#)),
			None,
			"not its call"
		);
		let (id, answer) = browser(
			relay
				.answer(window, open, String::from(r#"{"ok":{"block":9}}"#))
				.expect("answered"),
			script,
		);
		assert_eq!((id, answer["ok"]["block"].as_u64()), (7, Some(9)));
		assert_eq!(relay.answer(window, open, String::from("{}")), None, "answered once");
		// The pinned window is offered for the block; another op is not.
		let state = call(
			relay.ask(
				script,
				8,
				String::from(r#"{"op":"state","block":9}"#),
				|| unreachable!(),
				|pinned, _| {
					assert_eq!(pinned, Some(window));
					pinned
				},
			),
			window,
		);
		relay.answer(window, state, String::from(r#"{"ok":{}}"#));
		relay.ask(
			script,
			9,
			String::from(r#"{"op":"blocks"}"#),
			|| unreachable!(),
			|pinned, _| {
				assert_eq!(pinned, None);
				Some(other)
			},
		);
		// A failed close keeps the pin; a successful one drops it.
		let close = call(
			relay.ask(
				script,
				10,
				String::from(r#"{"op":"close","block":9}"#),
				|| unreachable!(),
				|p, _| p,
			),
			window,
		);
		relay.answer(window, close, browser_error("failed", "no"));
		let close = call(
			relay.ask(
				script,
				11,
				String::from(r#"{"op":"close","block":9}"#),
				|| unreachable!(),
				|p, _| p,
			),
			window,
		);
		relay.answer(window, close, String::from(r#"{"ok":{}}"#));
		relay.ask(
			script,
			12,
			String::from(r#"{"op":"state","block":9}"#),
			|| unreachable!(),
			|pinned, _| {
				assert_eq!(pinned, None);
				Some(window)
			},
		);
	}

	#[test]
	fn a_window_leaving_fails_its_calls_and_a_script_leaving_forgets_its_own() {
		let mut relay = Relay::default();
		let (script, window) = (1, 2);
		let (_, bad) = browser(
			relay.ask(script, 1, String::from("[1]"), || unreachable!(), |_, _| Some(window)),
			script,
		);
		assert_eq!(bad["error"]["kind"], "invalid");
		let (_, none) = browser(
			relay.ask(script, 2, String::from(r#"{"op":"blocks"}"#), || unreachable!(), |_, _| None),
			script,
		);
		assert_eq!(none["error"]["kind"], "no_window");
		let open = call(
			relay.ask(
				script,
				3,
				String::from(r#"{"op":"open","owner":1}"#),
				|| unreachable!(),
				|_, _| Some(window),
			),
			window,
		);
		relay.answer(window, open, String::from(r#"{"ok":{"block":4}}"#));
		let broken = call(
			relay.ask(
				script,
				7,
				String::from(r#"{"op":"blocks"}"#),
				|| unreachable!(),
				|_, _| Some(window),
			),
			window,
		);
		let (_, failed) = browser(
			relay
				.answer(window, broken, String::from(r#"{"ok":"#))
				.expect("answered"),
			script,
		);
		assert_eq!(failed["error"]["kind"], "failed", "an answer that is not JSON");
		call(
			relay.ask(
				script,
				4,
				String::from(r#"{"op":"state","block":4}"#),
				|| unreachable!(),
				|p, _| p,
			),
			window,
		);
		let frames = relay.left(window);
		assert_eq!(frames.len(), 1);
		let (id, closed) = browser(frames.into_iter().next().expect("one"), script);
		assert_eq!((id, closed["error"]["kind"].as_str()), (4, Some("window_closed")));
		relay.ask(
			script,
			5,
			String::from(r#"{"op":"state","block":4}"#),
			|| unreachable!(),
			|pinned, _| {
				assert_eq!(pinned, None, "its pins went with it");
				None
			},
		);
		let late = call(
			relay.ask(
				script,
				6,
				String::from(r#"{"op":"blocks"}"#),
				|| unreachable!(),
				|_, _| Some(3),
			),
			3,
		);
		assert!(relay.left(script).is_empty());
		assert_eq!(relay.answer(3, late, String::from(r#"{"ok":{}}"#)), None, "its script is gone");
	}

	/// The blocks the `release` calls among `frames` hand back, as (window,
	/// block, call id), sorted.
	fn releases(frames: Vec<Frame>) -> Vec<(u64, u64, u64)> {
		let mut released: Vec<_> = frames
			.into_iter()
			.map(|frame| match frame {
				(window, Reply::BrowserCall { call, json }) => {
					let op: Json = serde_json::from_str(&json).expect("ops are JSON");
					assert_eq!(op["op"], "release", "{op}");
					(window, op["block"].as_u64().expect("a block"), call)
				},
				other => panic!("not a call: {other:?}"),
			})
			.collect();
		released.sort_unstable();
		released
	}

	#[test]
	fn a_session_leaving_hands_back_what_it_still_holds_and_a_cli_leaving_nothing() {
		let mut relay = Relay::default();
		let (omp, other, cli, window, second) = (1, 2, 3, 10, 11);
		relay.session(omp);
		relay.session(other);
		let op = |relay: &mut Relay, script, json: &str, to: u64, answer: &str| {
			let call =
				call(relay.ask(script, 1, String::from(json), || unreachable!(), |_, _| Some(to)), to);
			relay.answer(to, call, String::from(answer));
		};
		op(&mut relay, omp, r#"{"op":"open","owner":1}"#, window, r#"{"ok":{"block":4}}"#);
		op(&mut relay, omp, r#"{"op":"goto","block":5}"#, second, r#"{"ok":{}}"#);
		op(&mut relay, omp, r#"{"op":"state","block":6}"#, window, r#"{"ok":{}}"#);
		op(&mut relay, omp, r#"{"op":"close","block":6}"#, window, r#"{"ok":{}}"#);
		op(&mut relay, omp, r#"{"op":"release","block":7}"#, window, r#"{"ok":{}}"#);
		op(&mut relay, omp, r#"{"op":"release","block":9}"#, window, &browser_error("failed", ""));
		op(&mut relay, omp, r#"{"op":"goto","block":8}"#, window, r#"{"ok":{}}"#);
		op(&mut relay, other, r#"{"op":"state","block":8}"#, window, r#"{"ok":{}}"#);
		op(&mut relay, cli, r#"{"op":"goto","block":12}"#, window, r#"{"ok":{}}"#);

		assert!(relay.left(cli).is_empty(), "one op per connection: it keeps what it drives");
		let released = releases(relay.left(omp));
		assert_eq!(
			released.iter().map(|&(w, b, _)| (w, b)).collect::<Vec<_>>(),
			[(window, 4), (window, 9), (second, 5)],
			"closed and released blocks went already; another session still holds 8"
		);
		let (to, _, call) = released[0];
		assert_eq!(relay.answer(to, call, String::from(r#"{"ok":{}}"#)), None, "nobody waits");
		let released = releases(relay.left(other));
		assert_eq!(released.iter().map(|&(w, b, _)| (w, b)).collect::<Vec<_>>(), [(window, 8)]);

		// A window leaving takes its blocks out of what sessions hold.
		relay.session(omp);
		op(&mut relay, omp, r#"{"op":"goto","block":5}"#, second, r#"{"ok":{}}"#);
		let next = |relay: &mut Relay, script| {
			let mut pinned = None;
			let json = String::from(r#"{"op":"state","block":5}"#);
			let frame = relay.ask(
				script,
				2,
				json,
				|| unreachable!(),
				|at, _| {
					pinned = at;
					Some(second)
				},
			);
			relay.answer(second, self::call(frame, second), String::from(r#"{"ok":{}}"#));
			pinned
		};
		assert_eq!(next(&mut relay, omp), Some(second), "it stays with the window it was found in");
		assert_eq!(next(&mut relay, cli), None, "no other script's hold decides");
		assert!(relay.left(second).is_empty());
		assert!(relay.left(omp).is_empty());
	}

	/// The call id of a [`Reply::ControlCall`] to `to`, else a panic.
	fn control_call(frame: Frame, to: u64) -> u64 {
		match frame {
			(conn, Reply::ControlCall { call, .. }) if conn == to => call,
			other => panic!("not a control call to {to}: {other:?}"),
		}
	}

	/// Panics unless `frame` is a failed [`Reply::Control`] to `to`
	/// answering `id`, with an error the CLI prints.
	fn assert_control_failed(frame: Frame, to: u64, id: u64) {
		match frame {
			(conn, Reply::Control { id: answered, reply }) if conn == to && answered == id => {
				let reply: Json = serde_json::from_str(&reply).expect("replies are JSON");
				assert_eq!(reply["ok"], false);
				assert!(reply["error"].as_str().is_some_and(|e| !e.is_empty()), "{reply}");
			},
			other => panic!("not a control answer {id} to {to}: {other:?}"),
		}
	}

	#[test]
	fn a_control_line_without_a_window_fails_at_once() {
		let mut relay = Relay::default();
		assert_control_failed(relay.control(1, 4, String::from("tree"), None), 1, 4);
	}

	/// `quit` never reaches the window showing the pane: it would close the
	/// Tern the CLI runs in.
	#[test]
	fn a_pane_never_quits_its_window() {
		let mut relay = Relay::default();
		let (cli, window) = (1, 2);
		assert_control_failed(relay.control(cli, 8, String::from("quit"), Some(window)), cli, 8);
		assert_control_failed(relay.control(cli, 9, String::from(" quit "), Some(window)), cli, 9);
		assert!(relay.left(window).is_empty(), "nothing was relayed");
	}

	#[test]
	fn control_answers_come_from_the_callee_only_once_and_verbatim() {
		let mut relay = Relay::default();
		let (cli, window, other) = (1, 2, 3);
		let call = control_call(relay.control(cli, 5, String::from("tree"), Some(window)), window);
		assert_eq!(relay.control_answer(other, call, String::from(r#"{"ok":true}"#)), None);
		assert_eq!(
			relay.control_answer(window, call, String::from("not json")),
			Some((cli, Reply::Control { id: 5, reply: String::from("not json") }))
		);
		assert_eq!(relay.control_answer(window, call, String::from(r#"{"ok":true}"#)), None);
	}

	#[test]
	fn a_window_leaving_fails_its_control_lines_and_a_cli_leaving_forgets_its_own() {
		let mut relay = Relay::default();
		let (cli, window, other) = (1, 2, 3);
		control_call(relay.control(cli, 6, String::from("tree"), Some(window)), window);
		let frames = relay.left(window);
		assert_eq!(frames.len(), 1);
		assert_control_failed(frames.into_iter().next().expect("one"), cli, 6);
		let late = control_call(relay.control(cli, 7, String::from("tree"), Some(other)), other);
		assert!(relay.left(cli).is_empty());
		assert_eq!(relay.control_answer(other, late, String::from(r#"{"ok":true}"#)), None);
	}

	/// The call id of a [`Reply::OpenCall`] to `to`, else a panic.
	fn open_call(frame: Frame, to: u64) -> u64 {
		match frame {
			(conn, Reply::OpenCall { call, .. }) if conn == to => call,
			other => panic!("not an open call to {to}: {other:?}"),
		}
	}

	/// The `reply` kind of a [`Reply::Open`] to `to` answering `id`, else a
	/// panic.
	fn opened(frame: Option<Frame>, to: u64, id: u64) -> String {
		match frame {
			Some((conn, Reply::Open { id: answered, reply })) if conn == to && answered == id => {
				let reply: Json = serde_json::from_str(&reply).expect("answers are JSON");
				reply["reply"].as_str().unwrap_or("unrouted").to_owned()
			},
			other => panic!("not an open answer {id} to {to}: {other:?}"),
		}
	}

	#[test]
	fn opens_go_back_until_they_end_and_a_departing_window_fails_them() {
		let mut relay = Relay::default();
		let (cli, window, other) = (1, 2, 3);
		assert_eq!(
			relay.open(cli, 4, String::from("{}"), None),
			(cli, Reply::Open { id: 4, reply: String::from(UNROUTED) }),
			"no window"
		);
		// Without `wait`, `opened` ends the call; only its window answers.
		let quick =
			open_call(relay.open(cli, 5, String::from(r#"{"files":[]}"#), Some(window)), window);
		assert_eq!(relay.open_answer(other, quick, String::from(r#"{"reply":"opened"}"#)), None);
		let answer =
			relay.open_answer(window, quick, String::from(r#"{"reply":"opened","blocks":[1]}"#));
		assert_eq!(opened(answer, cli, 5), "opened");
		assert_eq!(relay.open_answer(window, quick, String::from(r#"{"reply":"closed"}"#)), None);
		// With `wait`, it runs on through `dirty` until `closed`.
		let waiting =
			open_call(relay.open(cli, 6, String::from(r#"{"wait":true}"#), Some(window)), window);
		for (answer, kind) in [
			(r#"{"reply":"opened","blocks":[1]}"#, "opened"),
			(r#"{"reply":"dirty","dirty":true}"#, "dirty"),
			(r#"{"reply":"closed","discarded":false}"#, "closed"),
		] {
			assert_eq!(opened(relay.open_answer(window, waiting, answer.into()), cli, 6), kind);
		}
		assert_eq!(relay.open_answer(window, waiting, String::from(r#"{"reply":"dirty"}"#)), None);
		// An answer that is not JSON fails it.
		let broken = open_call(relay.open(cli, 7, String::from("{}"), Some(window)), window);
		assert_eq!(opened(relay.open_answer(window, broken, String::from("{")), cli, 7), "failed");
		// The window leaving fails what it held; a CLI leaving forgets its own.
		open_call(relay.open(cli, 8, String::from(r#"{"wait":true}"#), Some(window)), window);
		let frames = relay.left(window);
		assert_eq!(frames.len(), 1);
		assert_eq!(opened(frames.into_iter().next(), cli, 8), "failed");
		let late = open_call(relay.open(cli, 9, String::from("{}"), Some(other)), other);
		assert!(relay.left(cli).is_empty());
		assert_eq!(relay.open_answer(other, late, String::from(r#"{"reply":"opened"}"#)), None);
	}

	#[test]
	fn a_transfer_ends_when_the_window_says_where_the_files_went() {
		let mut relay = Relay::default();
		let (cli, window) = (1, 2);
		let request = String::from(r#"{"files":[],"transfer":{"kind":"upload","dir":"/srv"}}"#);
		let call = open_call(relay.open(cli, 4, request, Some(window)), window);
		let done = r#"{"reply":"transferred","paths":["/srv/a.txt"]}"#;
		assert_eq!(opened(relay.open_answer(window, call, done.into()), cli, 4), "transferred");
		assert_eq!(relay.open_answer(window, call, done.into()), None, "ended");
		assert!(relay.left(window).is_empty(), "nothing left to fail");
	}
}

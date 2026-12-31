//! Remote live audio (the TSP feature `live-audio`,
//! `docs/src/protocol/live-audio.md`): a pane program's voice call whose
//! microphone, speaker and WebRTC peer a viewer on another machine hosts,
//! while the program signals and converses.
//!
//! The pane's authoritative screen hands the daemon the program's `hello`
//! and `live-*` queries ([`stencil_term::LiveQuery`]) instead of answering
//! them. The daemon tells the program which viewers can host its audio
//! (`audio-endpoints`: the [`ClientKind::Remote`] clients at
//! [`wire::LIVE_AUDIO_LEVEL`] that said [`Request::LiveAudio`] and show
//! the pane, `active` the one whose user typed into it last), binds a call
//! to the viewer its `live-offer` names (the call's owner), routes every
//! later query of the call to that owner ([`Reply::LiveCall`]) and writes
//! its answers ([`Request::LiveReply`]) back as the queries' `r`. The
//! owner's levels and end ([`Request::LiveEvent`]) reach the program as
//! `live-levels` and `live-ended`; anyone else's are dropped. A call
//! stays its owner's while its user moves to another tab or window (only
//! the endpoints list follows what viewers show): an owner that leaves
//! ends its calls (the program hears `live-ended`, and what they still
//! waited on is answered with an error), as does the program or pane
//! going away.

use std::collections::HashMap;

use serde_json::{Value, json};
use stencil_term::LiveQuery;

use super::*;
use crate::daemon::wire::{LiveAsk, LiveEvent, LiveOp};

#[cfg(test)]
mod tests;

/// Why a call ended when its owner disconnected.
const OWNER_LEFT: &str = "the viewer hosting the call disconnected";
/// Why a query of a call no viewer hosts failed.
const NO_CALL: &str = "no such call";
/// Why a `live-offer` naming no endpoint of the pane failed.
const NO_ENDPOINT: &str = "no such audio endpoint";
/// Why a second `live-offer` of a call failed.
const OFFERED: &str = "the call is already offered";
/// What a query still waiting when its call ended is answered.
const ENDED: &str = "the call ended";

/// Every pane's live audio.
#[derive(Default)]
pub(super) struct Lives {
	/// By pane.
	panes: BTreeMap<u64, PaneLive>,
}

/// One pane's live audio.
#[derive(Default)]
struct PaneLive {
	/// What its program was last told in `audio-endpoints`; `None` before
	/// it was (or since its `hello`).
	told:  Option<Told>,
	/// Its calls by the program's token (std's map: the program names
	/// them).
	calls: HashMap<String, Call>,
}

/// An `audio-endpoints` event's content.
#[derive(PartialEq, Eq)]
struct Told {
	/// The endpoints' connections and labels, by connection.
	endpoints: Vec<(u64, String)>,
	/// The one whose user typed into the pane last.
	active:    Option<u64>,
}

/// One call: who hosts its media and what the program waits on.
struct Call {
	/// The viewer's connection.
	owner: u64,
	/// The queries routed to it and not yet answered, oldest first.
	asked: Vec<LiveOp>,
}

/// Whether `bytes` a client sent a pane ([`Request::Input`]) are its
/// user's typing, not what its view says on its own: TSP events and acks,
/// focus reports and mouse reports.
pub(super) fn typed(bytes: &[u8]) -> bool {
	!(bytes.starts_with(b"\x1b_")
		|| bytes.starts_with(b"\x1b[<")
		|| bytes.starts_with(b"\x1b[M")
		|| bytes == b"\x1b[I"
		|| bytes == b"\x1b[O")
}

/// Whether `client` hosts live audio: a desktop Tern on another machine
/// that said so ([`Request::LiveAudio`]).
fn hosts_audio(client: &Client) -> bool {
	client.conn.ready
		&& client.conn.kind == ClientKind::Remote
		&& client.conn.version >= wire::LIVE_AUDIO_LEVEL
		&& client.offers.live_audio
}

/// A level as the program reads it: three decimals.
fn level(value: f32) -> f64 {
	(f64::from(value.clamp(0.0, 1.0)) * 1000.0).round() / 1000.0
}

impl Daemon {
	/// Client `from` says it hosts live audio ([`Request::LiveAudio`]):
	/// counted for a remote one at [`wire::LIVE_AUDIO_LEVEL`].
	pub(super) fn live_offered(&mut self, from: u64) {
		if let Some(client) = self.clients.get_mut(&from)
			&& client.conn.kind == ClientKind::Remote
			&& client.conn.version >= wire::LIVE_AUDIO_LEVEL
		{
			client.offers.live_audio = true;
			self.live_endpoints_all();
		}
	}

	/// Routes what pane `pane`'s program asked since its last output
	/// ([`stencil_term::Screen::take_live_queries`]); a program gone ends
	/// its calls.
	pub(super) fn live_output(&mut self, pane: u64) {
		let Some(p) = self.panes.get_mut(&pane) else {
			return;
		};
		let queries = p.term.screen_mut().take_live_queries();
		let speaks = p.term.screen().live_audio();
		for query in queries {
			self.live_query(pane, query);
		}
		if !speaks
			&& let Some(live) = self.live.panes.get_mut(&pane)
			&& (live.told.is_some() || !live.calls.is_empty())
		{
			live.told = None;
			self.live_close_all(pane, None);
		}
	}

	/// One of pane `pane`'s program's queries.
	fn live_query(&mut self, pane: u64, query: LiveQuery) {
		match query {
			LiveQuery::Hello => {
				if let Some(live) = self.live.panes.get_mut(&pane) {
					live.told = None;
				}
				self.live_endpoints(pane);
			},
			LiveQuery::Offer { call, endpoint } => {
				let owner = endpoint.parse::<u64>().ok().filter(|id| {
					self
						.clients
						.get(id)
						.is_some_and(|c| hosts_audio(c) && c.view.shown.contains(&pane))
				});
				let live = self.live.panes.entry(pane).or_default();
				let owner = match owner {
					None => Err(NO_ENDPOINT),
					Some(_) if live.calls.contains_key(&call) => Err(OFFERED),
					Some(owner) => Ok(owner),
				};
				match owner {
					Ok(owner) => {
						live
							.calls
							.insert(call.clone(), Call { owner, asked: vec![LiveOp::Offer] });
						self.send(owner, &Reply::LiveCall { pane, call, ask: LiveAsk::Offer });
					},
					Err(error) => self.live_reply(pane, LiveOp::Offer, &call, None, Some(error)),
				}
			},
			LiveQuery::Answer { call, sdp } => self.live_ask(pane, call, LiveAsk::Answer { sdp }),
			LiveQuery::Mute { call, muted } => self.live_ask(pane, call, LiveAsk::Mute { muted }),
			LiveQuery::Close { call } => self.live_ask(pane, call, LiveAsk::Close),
		}
	}

	/// Routes `ask` to the owner of pane `pane`'s call `call`; with none,
	/// answers it at once, with an error but for a `live-close`.
	fn live_ask(&mut self, pane: u64, call: String, ask: LiveAsk) {
		let op = ask.op();
		let Some(owned) = self
			.live
			.panes
			.get_mut(&pane)
			.and_then(|live| live.calls.get_mut(&call))
		else {
			let error = (op != LiveOp::Close).then_some(NO_CALL);
			self.live_reply(pane, op, &call, None, error);
			return;
		};
		owned.asked.push(op);
		let owner = owned.owner;
		self.send(owner, &Reply::LiveCall { pane, call, ask });
	}

	/// Client `from`'s answer to query `op` of pane `pane`'s call `call`
	/// ([`Request::LiveReply`]), written to the program if it owns the call
	/// and the query waits. The call ends with its `live-close`, or with a
	/// `live-offer` that failed.
	pub(super) fn live_answered(
		&mut self,
		from: u64,
		pane: u64,
		call: &str,
		op: LiveOp,
		sdp: Option<String>,
		error: Option<String>,
	) {
		let Some(live) = self.live.panes.get_mut(&pane) else {
			return;
		};
		let Some(owned) = live.calls.get_mut(call).filter(|c| c.owner == from) else {
			return;
		};
		let Some(at) = owned.asked.iter().position(|&asked| asked == op) else {
			return;
		};
		owned.asked.remove(at);
		let sdp = sdp.filter(|_| op == LiveOp::Offer && error.is_none());
		self.live_reply(pane, op, call, sdp.as_deref(), error.as_deref());
		if op == LiveOp::Close || (op == LiveOp::Offer && error.is_some()) {
			self.live_end(pane, call, None, false);
		}
	}

	/// What client `from` tells pane `pane`'s program of its call `call`
	/// ([`Request::LiveEvent`]): dropped unless it owns the call.
	pub(super) fn live_heard(&mut self, from: u64, pane: u64, call: &str, event: LiveEvent) {
		let owns = self
			.live
			.panes
			.get(&pane)
			.and_then(|live| live.calls.get(call))
			.is_some_and(|c| c.owner == from);
		if !owns {
			return;
		}
		match event {
			LiveEvent::Levels { input, output } => {
				let event = json!({
					"ev": "live-levels",
					"call": call,
					"input": level(input),
					"output": level(output),
				});
				self.live_tell(pane, &event);
			},
			LiveEvent::Ended { error } => self.live_end(pane, call, error.as_deref(), true),
		}
	}

	/// Client `client` is gone: its calls end and it is no longer an endpoint.
	pub(super) fn live_left(&mut self, client: u64) {
		let mut ended = Vec::new();
		for (&pane, live) in &mut self.live.panes {
			ended.extend(
				live
					.calls
					.iter()
					.filter(|(_, c)| c.owner == client)
					.map(|(call, _)| (pane, call.clone())),
			);
		}
		ended.sort_unstable();
		for (pane, call) in ended {
			self.live_end(pane, &call, Some(OWNER_LEFT), true);
		}
		self.live_endpoints_all();
	}

	/// A client said which panes it shows ([`Request::Shown`]): the panes'
	/// endpoints may have changed. The calls it hosts go on, of panes it no
	/// longer shows too: its user only moved to another tab or window.
	pub(super) fn live_shown(&mut self) {
		self.live_endpoints_all();
	}

	/// Pane `pane` is gone: its calls' owners stop their media.
	pub(super) fn live_dropped(&mut self, pane: u64) {
		self.live_close_all(pane, None);
		self.live.panes.remove(&pane);
	}

	/// Ends every call of pane `pane`, telling its owner to stop its media;
	/// the program hears `live-ended` with `error`, if it still listens.
	fn live_close_all(&mut self, pane: u64, error: Option<&str>) {
		let mut calls: Vec<(String, u64)> = self.live.panes.get(&pane).map_or_default(|live| {
			live
				.calls
				.iter()
				.map(|(call, c)| (call.clone(), c.owner))
				.collect()
		});
		calls.sort_unstable();
		for (call, owner) in calls {
			self.send(owner, &Reply::LiveCall { pane, call: call.clone(), ask: LiveAsk::Close });
			self.live_end(pane, &call, error, true);
		}
	}

	/// Forgets pane `pane`'s call `call`: what it still waits on is answered
	/// with `error` (but a `live-close`, answered plainly), and with `told`
	/// the program hears `live-ended`.
	fn live_end(&mut self, pane: u64, call: &str, error: Option<&str>, told: bool) {
		let Some(ended) = self
			.live
			.panes
			.get_mut(&pane)
			.and_then(|live| live.calls.remove(call))
		else {
			return;
		};
		for op in ended.asked {
			let error = (op != LiveOp::Close).then(|| error.unwrap_or(ENDED));
			self.live_reply(pane, op, call, None, error);
		}
		if told {
			let mut event = json!({"ev": "live-ended", "call": call});
			if let Some(error) = error {
				event["error"] = json!(error);
			}
			self.live_tell(pane, &event);
		}
	}

	/// Writes the `r` of query `op` of pane `pane`'s call `call` to its
	/// program.
	fn live_reply(
		&mut self,
		pane: u64,
		op: LiveOp,
		call: &str,
		sdp: Option<&str>,
		error: Option<&str>,
	) {
		let mut reply = json!({"r": op.name(), "call": call});
		if let Some(sdp) = sdp {
			reply["sdp"] = json!(sdp);
		}
		if let Some(error) = error {
			reply["error"] = json!(error);
		}
		if let Some(p) = self.panes.get_mut(&pane) {
			p.term.respond(|s| s.live_reply(&reply));
		}
	}

	/// Writes live audio event `event` to pane `pane`'s program.
	fn live_tell(&mut self, pane: u64, event: &Value) {
		if let Some(p) = self.panes.get_mut(&pane) {
			p.term.respond(|s| s.live_event(event));
		}
	}

	/// Tells every pane's program that speaks live audio its endpoints, if
	/// they changed.
	fn live_endpoints_all(&mut self) {
		let panes: Vec<u64> = self
			.panes
			.iter()
			.filter(|(_, p)| p.term.screen().live_audio())
			.map(|(&pane, _)| pane)
			.collect();
		for pane in panes {
			self.live_endpoints(pane);
		}
	}

	/// Tells pane `pane`'s program, if it speaks live audio, the viewers
	/// that can host its audio (`audio-endpoints`), unless it was told just
	/// that last.
	pub(super) fn live_endpoints(&mut self, pane: u64) {
		let Some(p) = self
			.panes
			.get(&pane)
			.filter(|p| p.term.screen().live_audio())
		else {
			return;
		};
		let mut endpoints: Vec<(u64, String)> = self
			.clients
			.iter()
			.filter(|(_, c)| hosts_audio(c) && c.view.shown.contains(&pane))
			.map(|(&id, c)| (id, c.conn.identity.label()))
			.collect();
		endpoints.sort_unstable();
		let live = self.live.panes.entry(pane).or_default();
		let active = p
			.typist
			.filter(|typist| endpoints.iter().any(|(id, _)| id == typist));
		let told = Told { endpoints, active };
		if live.told.as_ref() == Some(&told) {
			return;
		}
		let list: Vec<Value> = told
			.endpoints
			.iter()
			.map(|(id, label)| json!({"id": id.to_string(), "label": label}))
			.collect();
		let mut event = json!({"ev": "audio-endpoints", "endpoints": list});
		if let Some(active) = told.active {
			event["active"] = json!(active.to_string());
		}
		live.told = Some(told);
		self.live_tell(pane, &event);
	}
}

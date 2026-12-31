//! A hosted Carly's API as data: what a window sends the agent its host's
//! daemon runs for it ([`Request`]) and what comes back ([`Reply`]).
//!
//! Built on every target: a browser tab or an iOS window drives a Carly on
//! another machine with these, and the host's [`crate::worker::Worker`]
//! answers them.

use jiff::SignedDuration;
use serde::{Deserialize, Serialize};

use crate::{
	event::{Answer, Attachment, Event, Tool},
	prompt,
	schedule::{self, TaskId},
};

/// What a window asks its hosted Carly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
	/// Hold the hosted Carly of this client's user and window key (the first
	/// message; again after a reconnect).
	Open(Open),
	/// Ask her `text` with what the user attached, the window's context ahead.
	Ask {
		/// The question.
		text:     String,
		/// The attachments, each with the number the window shows it by.
		attached: Vec<(u32, Attachment)>,
		/// The window's context.
		context:  String,
	},
	/// A user-clicked canvas action.
	Act {
		/// The action's payload.
		text:    String,
		/// The window's context.
		context: String,
	},
	/// Run scheduled task `id` (refused as [`Event::Dropped`] while busy).
	RunTask {
		/// The task.
		id:      TaskId,
		/// Its title.
		title:   String,
		/// Its prompt.
		text:    String,
		/// The window's context.
		context: String,
	},
	/// Send the conversation so far ([`Event::History`]).
	History,
	/// Start a new conversation.
	NewConversation,
	/// Stop the running turn.
	Abort,
	/// Answer host tool call `id`.
	Answer {
		/// The call.
		id:     String,
		/// The answer.
		answer: Answer,
	},
	/// Use this model selector from the next request on (empty: host's choice).
	SetModel(String),
	/// The heartbeat's interval (`None`: off).
	SetHeartbeat(Option<SignedDuration>),
	/// Mutations the window's schedule mirror journaled, numbered by `seq`.
	Schedule {
		/// The batch's number, increasing.
		seq: u64,
		/// The mutations, in order.
		ops: Vec<schedule::Op>,
	},
	/// Start realtime voice over the window's own WebRTC offer: the window
	/// owns the microphone and speaker, the host the signaling and Carly.
	/// Answered [`Voice::Answer`](crate::event::Voice::Answer), or
	/// [`Voice::CallEnded`](crate::event::Voice::CallEnded) when it fails.
	VoiceConnect {
		/// The window's name for the call, which its answer and end repeat. No
		/// other window's call may share it: Carly can change hands meanwhile.
		call:      String,
		/// The window's SDP offer (never blank).
		sdp_offer: String,
		/// The voice's name (empty: the host's setting).
		voice:     String,
	},
	/// Stop the realtime voice.
	VoiceStop,
}

/// How a window holds its hosted Carly ([`Request::Open`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Open {
	/// Take her from another client that holds her (`false`: answered
	/// [`Reply::Elsewhere`] then).
	pub take:      bool,
	/// The last reply `seq` this window process saw; `None` from a new
	/// process.
	pub seen:      Option<u64>,
	/// The omp model selector, empty to use the host's own setting.
	pub model:     String,
	/// What the window says about itself (its build's guide).
	pub host:      prompt::Host,
	/// The window build's host tools.
	pub tools:     Vec<Tool>,
	/// The heartbeat's interval.
	pub heartbeat: Option<SignedDuration>,
}

/// What a hosted Carly reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
	/// Held. `fresh`: a new agent, so work the window had in flight is gone.
	Opened {
		/// The memory folder's path on the host.
		workspace: String,
		/// A new agent.
		fresh:     bool,
		/// Her state.
		state:     State,
	},
	/// Another client holds her (`Open { take: false }`).
	Elsewhere,
	/// Another client took her.
	Taken,
	/// What the agent said ([`Event::Reply`] coalesced to the newest) and her
	/// state after.
	Events {
		/// The batch's number on its way to the window (the daemon's).
		seq:    u64,
		/// The events, in order.
		events: Vec<Event>,
		/// Her state after them.
		state:  State,
	},
	/// The host's schedule, with every op up to `applied` in it.
	Schedule {
		/// The host's schedule.
		snapshot: schedule::Snapshot,
		/// The last [`Request::Schedule`] `seq` applied.
		applied:  u64,
	},
	/// Could not open: no config or cache folder, or too many hosted Carlys.
	Failed(String),
}

/// A hosted agent's state, as the window mirrors it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
	/// A job or turn is in flight or waiting.
	pub busy:         bool,
	/// The conversation's identity ([`crate::Agent::conversation`]).
	pub conversation: u64,
	/// The current turn's identity ([`crate::Agent::turn`]).
	pub turn:         u64,
	/// She holds her key's lease: the window fires its tasks.
	pub lease:        bool,
}

#[cfg(test)]
mod tests {
	use std::borrow::Cow;

	use serde_json::json;

	use super::*;
	use crate::event::Origin;

	#[test]
	fn requests_and_replies_round_trip_through_json() {
		let open = Open {
			take:      true,
			seen:      Some(4),
			model:     String::from("@smol"),
			host:      prompt::Host { name: String::from("Tern"), guide: String::from("Tabs.") },
			tools:     vec![Tool {
				name:        Cow::Borrowed("read_block"),
				label:       Cow::Borrowed("Read block"),
				description: String::from("Reads a block."),
				parameters:  json!({ "type": "object" }),
			}],
			heartbeat: Some(SignedDuration::from_mins(30)),
		};
		let requests = [
			Request::Open(open),
			Request::Ask {
				text:     String::from("hi"),
				attached: vec![(1, Attachment::Text(String::from("pasted")))],
				context:  String::from("Focused: block 3"),
			},
			Request::RunTask {
				id:      TaskId(0),
				title:   String::from("Heartbeat"),
				text:    String::new(),
				context: String::new(),
			},
			Request::Answer { id: String::from("h-1"), answer: Answer::ok("done") },
			Request::SetHeartbeat(None),
			Request::Schedule { seq: 2, ops: vec![schedule::Op::Remove(TaskId(3))] },
			Request::VoiceConnect {
				call:      String::from("c-1"),
				sdp_offer: String::from("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"),
				voice:     String::from("marin"),
			},
			Request::VoiceStop,
		];
		for request in requests {
			let text = serde_json::to_string(&request).unwrap();
			assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
		}
		let state =
			State { busy: true, conversation: 1, turn: 2, lease: true };
		let replies = [
			Reply::Opened { workspace: String::from("/home/u/.config/carly"), fresh: true, state },
			Reply::Elsewhere,
			Reply::Taken,
			Reply::Events {
				seq: 9,
				events: vec![Event::Started(Origin::User), Event::Reply(String::from("Hi"))],
				state,
			},
			Reply::Schedule { snapshot: schedule::Schedule::mirror().snapshot(), applied: 2 },
			Reply::Failed(String::from("Too many Carly windows on this host")),
		];
		for reply in replies {
			let text = serde_json::to_string(&reply).unwrap();
			assert_eq!(serde_json::from_str::<Reply>(&text).unwrap(), reply);
		}
	}
}

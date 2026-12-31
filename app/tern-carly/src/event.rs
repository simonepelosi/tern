//! What crosses between Carly and her window.
//!
//! The host's tools, their calls and answers, attachments and the
//! [`Event`]s the agent reports. Built on every target, serializable, so a
//! window can drive a Carly hosted on another machine.

use std::{borrow::Cow, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{history, schedule::TaskId};

/// A tool the host runs: what omp shows the model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
	/// Its name (`read_block`).
	pub name:        Cow<'static, str>,
	/// A short human label (`Read block`).
	pub label:       Cow<'static, str>,
	/// What it does, for the model.
	pub description: String,
	/// Its arguments' JSON schema.
	pub parameters:  Value,
}

/// Where a turn came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
	/// Typed into the popup.
	User,
	/// Delegated by the realtime voice, or a run omp started on its own with
	/// no prompt of Carly's in flight.
	Voice,
	/// A user clicked an action in a Carly-owned canvas.
	Action,
	/// A scheduled task (id zero is the heartbeat).
	Task(TaskId),
	/// The memory flush before a new conversation (silent).
	Flush,
}

impl Origin {
	/// Whether the window shows the turn as it happens.
	pub const fn shown(self) -> bool {
		matches!(self, Self::User | Self::Voice | Self::Action | Self::Task(_))
	}
}

/// Where a tool call of the shown turn is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolState {
	/// Running.
	Running,
	/// Finished.
	Done,
	/// Failed.
	Failed,
}

/// A host tool call to run and answer (`Agent::answer`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
	/// The call's id (what the answer names).
	pub id:     String,
	/// The tool.
	pub name:   String,
	/// Its arguments.
	pub args:   Value,
	/// What started the turn that requested this call.
	pub origin: Origin,
}

/// A tool's answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
	/// What the model reads.
	pub text:   String,
	/// Pictures the model sees after the text (a canvas region).
	pub images: Vec<Image>,
	/// The call failed (`text` says why).
	pub error:  bool,
}

impl Answer {
	/// A successful answer.
	pub fn ok(text: impl Into<String>) -> Self {
		Self { text: text.into(), images: Vec::new(), error: false }
	}

	/// A failure.
	pub fn err(text: impl Into<String>) -> Self {
		Self { text: text.into(), images: Vec::new(), error: true }
	}

	/// The answer with `image` shown after its text.
	#[must_use]
	pub fn with_image(mut self, image: Image) -> Self {
		self.images.push(image);
		self
	}
}

/// Something the user attached to a question (a paste into the host's
/// field); [`crate::prompt::attached`] says how the message carries it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Attachment {
	/// Pasted text, quoted in the message.
	Text(String),
	/// An image omp sends beside the message for the model to see.
	Image(Image),
	/// A file she reaches by its path (a video, a document).
	File(PathBuf),
}

/// An image for the model, as omp's RPC `images` carry it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
	/// Its MIME type (`image/png`).
	pub mime: String,
	/// Its bytes, base64.
	pub data: String,
}

impl Image {
	/// The image as an omp content block (a prompt's `images`, a tool
	/// result's `content`).
	#[cfg(native)]
	pub(crate) fn content(self) -> Value {
		serde_json::json!({ "type": "image", "data": self.data, "mimeType": self.mime })
	}
}

/// The realtime voice's state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Voice {
	/// Connecting, listening, speaking, working, muted or error.
	Phase(String),
	/// Microphone and speaker levels (0–1).
	Levels(f32, f32),
	/// What the user is saying (final once the turn ends).
	Heard(String, bool),
	/// What Carly is saying.
	Said(String, bool),
	/// The voice stopped, with why when it failed.
	Ended(Option<String>),
	/// omp's answer to a window's
	/// [`VoiceConnect`](crate::remote::Request::VoiceConnect).
	Answer {
		/// The window's name for the call.
		call: String,
		/// The SDP answer.
		sdp:  String,
	},
	/// A window's call stopped.
	CallEnded {
		/// The window's name for the call.
		call:  String,
		/// Why, when it failed.
		error: Option<String>,
	},
}

/// Dictation into the host's field (`Agent::dictation_start`): omp's
/// speech-to-text records the microphone and transcribes, asking Carly
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dictation {
	/// `starting` (opening the microphone, loading the speech model),
	/// `recording` or `transcribing`.
	Phase(String),
	/// The transcript so far, replacing the one before.
	Heard(String),
	/// The capture ended with its transcript, and why when it failed.
	Ended(String, Option<String>),
}

/// What the window hears from the agent (`Agent::poll`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
	/// A shown turn started.
	Started(Origin),
	/// The shown turn's reply so far (Markdown, whole).
	Reply(String),
	/// A tool of the shown turn started or ended: its call id and label.
	Tool(String, String, ToolState),
	/// A host tool to run.
	Call(Call),
	/// omp gave up on a call the host has not answered yet.
	Cancel(String),
	/// A shown turn ended: its reply, and the error when it failed.
	Done(Origin, String, Option<String>),
	/// A shown prompt ended before omp got it (stopped, or omp failed to
	/// start or died first), with why. Each `Agent::poll` gives its drops
	/// newest first, so a dropped question or action is the newest one still
	/// waiting; the turn under way ends with its own [`Event::Done`].
	Dropped(Origin, String),
	/// Task `id` (the heartbeat) ran no prompt: its checklist is empty.
	Skipped(TaskId),
	/// The realtime voice.
	Voice(Voice),
	/// Dictation.
	Dictation(Dictation),
	/// omp could not start or stopped with work in flight.
	Failed(String),
	/// The conversation so far, oldest exchange first, for the window to show
	/// (`Agent::history`), or why omp could not tell.
	History(Result<Vec<history::Exchange>, String>),
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::prompt::{Asked, Mention, MentionKind, Request};

	#[test]
	fn every_event_round_trips_through_json() {
		let call = Call {
			id:     String::from("c1"),
			name:   String::from("read_block"),
			args:   json!({ "id": 3 }),
			origin: Origin::Task(TaskId(2)),
		};
		let exchange = history::Exchange {
			asked: Request {
				kind:        Asked::Task { id: TaskId(0), title: String::from("Heartbeat") },
				context:     String::from("Focused: block 3"),
				text:        String::from("check"),
				attachments: vec![Mention { n: 1, kind: MentionKind::Image, body: String::new() }],
			},
			steps: vec![history::Step {
				id:    String::from("t1"),
				label: String::from("Read block"),
				state: ToolState::Failed,
			}],
			reply: String::from("All clear"),
			error: Some(String::from("boom")),
			at:    Some(jiff::Timestamp::UNIX_EPOCH),
		};
		let events = [
			Event::Started(Origin::User),
			Event::Started(Origin::Voice),
			Event::Started(Origin::Action),
			Event::Started(Origin::Flush),
			Event::Reply(String::from("Hi **there**")),
			Event::Tool(String::from("t1"), String::from("Read block"), ToolState::Running),
			Event::Tool(String::from("t1"), String::from("Read block"), ToolState::Done),
			Event::Call(call),
			Event::Cancel(String::from("c1")),
			Event::Done(Origin::Task(TaskId(0)), String::from("HEARTBEAT_OK"), None),
			Event::Done(Origin::User, String::new(), Some(String::from("failed"))),
			Event::Dropped(Origin::Action, String::from("stopped")),
			Event::Skipped(TaskId(0)),
			Event::Voice(Voice::Phase(String::from("listening"))),
			Event::Voice(Voice::Levels(0.25, 0.5)),
			Event::Voice(Voice::Heard(String::from("hello"), true)),
			Event::Voice(Voice::Said(String::from("hi"), false)),
			Event::Voice(Voice::Answer {
				call: String::from("c-1"),
				sdp:  String::from("v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n"),
			}),
			Event::Voice(Voice::CallEnded { call: String::from("c-1"), error: None }),
			Event::Voice(Voice::Ended(Some(String::from("no microphone")))),
			Event::Voice(Voice::Ended(None)),
			Event::Dictation(Dictation::Phase(String::from("recording"))),
			Event::Dictation(Dictation::Heard(String::from("open the"))),
			Event::Dictation(Dictation::Ended(String::new(), Some(String::from("stt off")))),
			Event::Failed(String::from("omp exited")),
			Event::History(Ok(vec![exchange])),
			Event::History(Err(String::from("not ready"))),
		];
		for event in events {
			let json = serde_json::to_string(&event).expect("an event serializes");
			let back: Event = serde_json::from_str(&json).expect("an event deserializes");
			assert_eq!(back, event, "{json}");
		}
	}

	#[test]
	fn tools_and_answers_round_trip_through_json() {
		let tool = Tool {
			name:        Cow::Borrowed("read_block"),
			label:       Cow::Borrowed("Read block"),
			description: String::from("Reads a block."),
			parameters:  json!({ "type": "object" }),
		};
		let json = serde_json::to_string(&tool).expect("a tool serializes");
		assert_eq!(serde_json::from_str::<Tool>(&json).expect("a tool deserializes"), tool);
		let answer = Answer::ok("done")
			.with_image(Image { mime: String::from("image/png"), data: String::from("iVBO") });
		let json = serde_json::to_string(&answer).expect("an answer serializes");
		assert_eq!(serde_json::from_str::<Answer>(&json).expect("an answer deserializes"), answer);
		for attachment in
			[Attachment::Text(String::from("pasted")), Attachment::File(PathBuf::from("/tmp/a.mov"))]
		{
			let json = serde_json::to_string(&attachment).expect("serializes");
			assert_eq!(serde_json::from_str::<Attachment>(&json).expect("deserializes"), attachment);
		}
	}
}

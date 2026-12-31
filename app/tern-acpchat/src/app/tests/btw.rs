//! Side questions (`/btw`).

use super::{super::btw::Step, *};
use crate::model::{Aside, AsideStatus};

/// `initialize`'s answer from an Antigravity that forks sessions.
fn init() -> Value {
	json!({
		"protocolVersion": 1,
		"agentInfo": {"name": "Antigravity ACP Server", "version": "1.6.4"},
		"agentCapabilities": {"loadSession": true,
			"sessionCapabilities": {"fork": {}, "close": {}, "list": {}}},
	})
}

/// Select options at these values.
fn config(values: &[(&str, &str)]) -> Value {
	values
		.iter()
		.map(|(id, value)| {
			json!({"id": id, "name": id, "type": "select", "currentValue": value,
				"options": [{"value": value, "name": value}]})
		})
		.collect()
}

impl Chat {
	/// The side questions' notes.
	fn asides(&self) -> Vec<&Aside> {
		self
			.app
			.transcript
			.items()
			.iter()
			.filter_map(|item| match &item.entry {
				Entry::Aside(aside) => Some(&**aside),
				_ => None,
			})
			.collect()
	}

	/// The agent answers the one side question's request in flight at `step`.
	fn aside_reply(&mut self, step: Step, result: Result<Value, RpcError>) {
		self.reply(|p| matches!(p, Pending::Aside { step: s, .. } if *s == step), result);
	}

	/// Asks `/btw question` and has the agent fork the session as `fork`.
	fn ask_aside(&mut self, question: &str, fork: &str) {
		self.submit(&format!("/btw {question}"), Delivery::Interrupt);
		self.aside_reply(Step::Fork, Ok(json!({"sessionId": fork})));
	}

	/// The notices on screen.
	fn notices(&self) -> Vec<&str> {
		self
			.app
			.transcript
			.items()
			.iter()
			.filter_map(|item| match &item.entry {
				Entry::Notice { text, .. } => Some(text.as_str()),
				_ => None,
			})
			.collect()
	}
}

#[test]
fn a_side_question_is_answered_in_its_note_while_the_turn_goes_on() {
	let mut chat = Chat::with(init());
	chat.submit("work", Delivery::Interrupt);
	chat.stream("working");
	chat.ask_aside("why?", "fork");

	let sent = chat.wire(3);
	assert_eq!(sent[1]["method"], "session/fork");
	assert_eq!(sent[1]["params"]["sessionId"], "s1");
	assert_eq!(sent[2]["method"], "session/prompt");
	assert_eq!(sent[2]["params"]["sessionId"], "fork");
	let prompt = sent[2]["params"]["prompt"].as_array().expect("blocks");
	assert_eq!(prompt.last().expect("the question")["text"], "why?");

	chat.stream_in("fork", "Let me look.");
	chat.update_in(
		"fork",
		json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Read a.rs",
			"kind": "read", "status": "in_progress"}),
	);
	assert_eq!(chat.asides()[0].call.as_ref().expect("a call").1, "Read a.rs");
	chat.update_in(
		"fork",
		json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"}),
	);
	assert_eq!(chat.asides()[0].call, None);
	chat.stream_in("fork", "Because.");
	chat.update_in("fork", json!({"sessionUpdate": "session_info_update", "title": "Side"}));
	chat.stream(" still");

	// The answer ends the note alone: the turn runs on, and nothing of it
	// reached the chat.
	chat.aside_reply(Step::Ask, Ok(json!({"stopReason": "end_turn"})));
	let aside = chat.asides()[0];
	assert_eq!(aside.answer, "Let me look.\n\nBecause.");
	assert_eq!(aside.status, AsideStatus::Done);
	assert_eq!(chat.running(), Some(false));
	assert!(chat.says("working still"));
	assert!(!chat.says("Because."));
	assert_eq!(chat.cards(), 1);
	assert_eq!(chat.app.transcript.session.title, None);
	let sent = chat.wire(4);
	assert_eq!(sent[3]["method"], "session/close");
	assert_eq!(sent[3]["params"]["sessionId"], "fork");
	assert!(sent.iter().all(|m| m["method"] != "session/cancel"));

	// What the closed fork still sends goes nowhere.
	chat.stream_in("fork", "late");
	assert_eq!(chat.asides()[0].answer, "Let me look.\n\nBecause.");
	assert!(!chat.says("late"));
}

#[test]
fn a_side_question_the_agent_cant_take_says_so_and_stays_out_of_the_chat() {
	// An Antigravity from before it forked sessions.
	let mut chat = Chat::agy();
	chat.submit("/btw why?", Delivery::Interrupt);
	assert!(chat.asides().is_empty());
	assert!(chat.notices()[0].contains("/btw"), "{:?}", chat.notices());
	assert_eq!(chat.running(), None);
	chat.submit("next", Delivery::Interrupt);
	assert_eq!(chat.prompted(1), ["next"], "only the next prompt went out");

	// It forks, but not this session.
	let mut chat = Chat::with(init());
	chat.submit("/btw why?", Delivery::Interrupt);
	let refusal = RpcError::new(-32603, "forking is not supported");
	chat.aside_reply(Step::Fork, Err(refusal));
	let AsideStatus::Failed(why) = &chat.asides()[0].status else {
		panic!("the note failed");
	};
	assert!(why.contains("/btw") && why.contains("forking is not supported"), "{why}");
	assert_eq!(chat.running(), None);

	// Without a question there is nothing to fork for.
	chat.submit("/btw", Delivery::Interrupt);
	assert_eq!(chat.asides().len(), 1);
	chat.submit("next", Delivery::Interrupt);
	assert_eq!(chat.sent(2), ["session/fork", "session/prompt"]);
}

#[test]
fn another_agents_btw_goes_to_the_agent() {
	let mut chat = Chat::with(json!({
		"protocolVersion": 1,
		"agentInfo": {"name": "claude-agent-acp", "version": "1.0.0"},
		"agentCapabilities": {"sessionCapabilities": {"fork": {}}},
	}));
	chat.app.launch.agent.id = "claude".to_owned();
	chat.app.transcript.session.commands = vec![acp::AvailableCommand::new("btw", "Theirs")];
	let listed = |chat: &Chat| {
		let commands = chat.app.all_commands();
		let btw = commands.into_iter().filter(|c| c.name == "btw");
		btw.map(|c| c.about).collect::<Vec<_>>()
	};
	assert_eq!(listed(&chat), ["Theirs"]);
	chat.submit("/btw why?", Delivery::Interrupt);
	assert_eq!(chat.prompted(1), ["/btw why?"]);
}

#[test]
fn the_fork_gets_the_sessions_settings_before_the_question() {
	let mut chat = Chat::with(init());
	let open = [("model", "orchestrator"), ("orchestrator_planner", "neon"), ("mode", "plan")];
	chat.app.transcript.session.config = serde_json::from_value(config(&open)).expect("options");
	chat.submit("/btw why?", Delivery::Interrupt);
	// The planner shows only once the model is the orchestrator.
	let fork = json!({"sessionId": "fork",
		"configOptions": config(&[("model", "neon"), ("mode", "plan")])});
	chat.aside_reply(Step::Fork, Ok(fork));
	let set = &chat.wire(2)[1]["params"];
	assert_eq!((&set["sessionId"], &set["configId"]), (&json!("fork"), &json!("model")));
	assert_eq!(set["value"], "orchestrator");
	let set =
		config(&[("model", "orchestrator"), ("orchestrator_planner", "carbon"), ("mode", "plan")]);
	chat.aside_reply(Step::Configure, Ok(json!({"configOptions": set})));
	assert_eq!(chat.wire(3)[2]["params"]["configId"], "orchestrator_planner");
	// A value that doesn't take is set once, not forever.
	chat.aside_reply(Step::Configure, Ok(json!({"configOptions": set})));
	assert_eq!(chat.wire(4)[3]["method"], "session/prompt");
}

#[test]
fn stopping_a_side_question_leaves_the_turn_alone() {
	let mut chat = Chat::with(init());
	chat.submit("work", Delivery::Interrupt);
	chat.ask_aside("why?", "fork");
	chat.stream_in("fork", "Because");
	let id = chat.app.transcript.items().last().expect("the note").id;
	chat.act(&format!("main.e{id}.head.tools.btw-stop"), "btw-stop", Value::Null);
	assert_eq!(chat.asides()[0].status, AsideStatus::Stopped);
	assert_eq!(chat.asides()[0].answer, "Because");
	assert_eq!(chat.running(), Some(false));
	let sent = chat.wire(5);
	let stops: Vec<_> = sent[3..]
		.iter()
		.map(|m| (m["method"].as_str(), m["params"]["sessionId"].as_str()))
		.collect();
	assert_eq!(stops, [
		(Some("session/cancel"), Some("fork")),
		(Some("session/close"), Some("fork"))
	]);
	chat.aside_reply(Step::Ask, Ok(json!({"stopReason": "cancelled"})));

	// Stopped before the fork was made: it closes unasked.
	chat.submit("/btw and?", Delivery::Interrupt);
	assert!(chat.app.stop_asides());
	chat.aside_reply(Step::Fork, Ok(json!({"sessionId": "fork2"})));
	let sent = chat.wire(7);
	assert_eq!(sent[6]["method"], "session/close");
	assert_eq!(sent[6]["params"]["sessionId"], "fork2");
	assert_eq!(chat.running(), Some(false));
}

#[test]
fn what_a_side_question_asks_the_user_is_declined_without_a_sheet() {
	let mut chat = Chat::with(init());
	chat.ask_aside("why?", "fork");
	let request = |session: &str| {
		serde_json::from_value(json!({"sessionId": session,
			"toolCall": {"toolCallId": "c1", "title": "rm", "kind": "execute", "status": "pending"},
			"options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
				{"optionId": "deny", "name": "Deny", "kind": "reject_once"}]}))
		.expect("a permission request")
	};
	let ask = Event::Permission { id: json!(7), request: request("fork") };
	chat.app.event(&mut chat.ui, ask);
	chat.app.show_waiting();
	assert!(chat.app.requests.blocker().is_none());
	let answer = &chat.wire(3)[2];
	assert_eq!(answer["id"], 7);
	assert_eq!(answer["result"]["outcome"]["optionId"], "deny");

	// The chat's own still ask.
	let ask = Event::Permission { id: json!(8), request: request("s1") };
	chat.app.event(&mut chat.ui, ask);
	chat.app.show_waiting();
	assert!(chat.app.requests.blocker().is_some());
}

#[test]
fn leaving_the_session_stops_its_side_questions() {
	let mut chat = Chat::with(init());
	chat.ask_aside("why?", "fork");
	chat.app.new_session();
	chat.reply(|p| matches!(p, Pending::New(..)), Ok(json!({"sessionId": "s2"})));
	assert!(!chat.app.stop_asides(), "none runs any more");
	chat.wire_until(|sent| {
		let closed = |id: &str| {
			sent
				.iter()
				.any(|m| m["method"] == "session/close" && m["params"]["sessionId"] == id)
		};
		closed("fork") && closed("s1")
	});

	// The agent exits: the note doesn't wait for an answer.
	chat.ask_aside("again?", "fork2");
	let closed = Event::Closed { status: None, stderr: Vec::new() };
	chat.app.event(&mut chat.ui, closed);
	assert_eq!(chat.asides()[0].status, AsideStatus::Stopped);
}

#[test]
fn side_questions_sessions_are_neither_listed_nor_continued() {
	let mut chat = Chat::with(init());
	chat.ask_aside("why?", "fork");
	chat.app.session.id = None;
	let request = Request {
		what:   Pending::Newest,
		method: acp::AGENT_METHOD_NAMES.session_list,
		params: Value::Null,
	};
	let sessions = json!({"sessions": [
		{"sessionId": "s1", "cwd": "/w", "updatedAt": "2026-12-01T00:00:00Z"},
		{"sessionId": "fork", "cwd": "/w", "updatedAt": "2026-12-02T00:00:00Z"},
	]});
	chat.app.answer(&mut chat.ui, request, Ok(sessions));
	assert_eq!(chat.app.session.opening, Some(acp::SessionId::new("s1")));
}

#[test]
fn a_page_of_side_questions_alone_is_followed_to_the_chats_behind_it() {
	let mut chat = Chat::with(init());
	chat.ask_aside("why?", "fork");
	chat.app.session.id = None;
	chat.app.list(None, Pending::Newest);
	let forks = json!({"sessions": [{"sessionId": "fork", "cwd": "/w"}], "nextCursor": "p2"});
	chat.reply(|p| matches!(p, Pending::Newest), Ok(forks));
	assert_eq!(chat.app.session.opening, None);
	let chats = json!({"sessions": [{"sessionId": "s1", "cwd": "/w"}]});
	chat.reply(|p| matches!(p, Pending::Newest), Ok(chats));
	assert_eq!(chat.app.session.opening, Some(acp::SessionId::new("s1")));
}

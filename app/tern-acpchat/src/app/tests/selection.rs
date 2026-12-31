//! Antigravity can answer both load and resume with Neon (High) regardless
//! of the chat's last model and thinking level. Exercise distinct clients
//! sharing only Tern's state directory.

use super::*;
use crate::{Start, transcript::Fork};

fn neon(level: &str) -> Value {
	let mut reply = agy_session();
	reply["configOptions"][1]["currentValue"] = json!(level);
	reply
}

fn chat_in(state: &Path, load: bool) -> Chat {
	let mut chat = Chat::with(json!({
		"protocolVersion": 1,
		"agentCapabilities": {"loadSession": load, "sessionCapabilities": {"resume": {}, "fork": {}}}
	}));
	chat.app.launch.state_dir = state.to_owned();
	chat.app.transcript.session.config =
		serde_json::from_value(neon("high")["configOptions"].take()).expect("Neon options");
	chat
}

fn reopen(chat: &mut Chat, id: &str, reply: Value) {
	chat.app.session.id = None;
	chat.app.launch.start = Start::Resume(id.to_owned());
	chat.app.open_start();
	chat.reply(|p| matches!(p, Pending::Load(_) | Pending::Resume(_)), Ok(reply));
}

fn setting(p: &Pending) -> bool {
	matches!(p, Pending::SetConfig { .. })
}

fn cycle(chat: &mut Chat) {
	chat
		.app
		.input(&mut chat.ui, tern_sdk::Input::Key(chord("shift+tab")));
}

#[test]
fn neon_extra_survives_restarts_before_the_first_prompt_and_can_be_changed_back() {
	let state = tempfile::tempdir().unwrap();
	let mut original = chat_in(state.path(), true);
	cycle(&mut original);
	assert_eq!(original.wire(1)[0]["params"]["value"], "xhigh");
	original.reply(setting, Ok(neon("xhigh")));
	drop(original);

	for load in [true, false] {
		let mut chat = chat_in(state.path(), load);
		chat.app.launch.prompt = Some("next".into());
		reopen(&mut chat, "s1", neon("high"));
		let method = if load {
			"session/load"
		} else {
			"session/resume"
		};
		assert_eq!(chat.sent(2), [method, "session/set_config_option"]);
		let params = &chat.wire(2)[1]["params"];
		assert_eq!(params["sessionId"], "s1");
		assert_eq!(params["configId"], "thought_level");
		assert_eq!(params["value"], "xhigh");
		assert_eq!(texts(&chat.app.prompts.queue), ["next"]);
		chat.reply(setting, Ok(neon("xhigh")));
		assert_eq!(chat.app.active_effort().unwrap().name, "Extra");
		assert_eq!(chat.prompted(1), ["next"]);
		chat.answer(Some("next"), Ok(json!({"stopReason": "end_turn"})));
		if !load {
			cycle(&mut chat);
			assert_eq!(chat.wire(4)[3]["params"]["value"], "high");
			chat.reply(setting, Ok(neon("high")));
		}
	}
	let mut chat = chat_in(state.path(), true);
	reopen(&mut chat, "s1", neon("high"));
	assert!(!chat.app.settling());
	assert_eq!(chat.app.active_effort().unwrap().name, "High");
}

#[test]
fn a_neon_pick_belongs_only_to_the_confirming_chat_and_yields_to_launch_flags() {
	let state = tempfile::tempdir().unwrap();
	let mut original = chat_in(state.path(), true);
	cycle(&mut original);
	original.reply(setting, Ok(neon("xhigh")));
	cycle(&mut original);
	original.reply(setting, Err(RpcError::new(-32603, "refused")));
	assert_eq!(original.app.active_effort().unwrap().name, "Extra");
	for (session, effort, custom) in
		[("s2", None, false), ("s1", Some("high"), false), ("s1", None, true)]
	{
		let mut chat = chat_in(state.path(), true);
		if custom {
			chat.app.launch.agent.source = Source::Custom;
		}
		chat.app.launch.effort = effort.map(str::to_owned);
		reopen(&mut chat, session, neon("high"));
		assert!(!chat.app.settling());
		assert_eq!(chat.app.active_effort().unwrap().name, "High");
	}
	let mut chat = chat_in(state.path(), true);
	reopen(&mut chat, "s1", neon("high"));
	assert_eq!(chat.wire(2)[1]["params"]["value"], "xhigh");
	// A successful response can still report a different actual value.
	chat.reply(setting, Ok(neon("high")));
	let mut again = chat_in(state.path(), true);
	reopen(&mut again, "s1", neon("high"));
	assert!(!again.app.settling());
}

#[test]
fn a_restored_model_offers_its_levels_only_after_it_is_selected() {
	let state = tempfile::tempdir().unwrap();
	let options = |model, level, levels: &[&str]| {
		json!({
			"configOptions": [agy_models(model), agy_levels(level, levels)]
		})
	};
	let neon = || options("gemini-4-neon", "high", &["high", "xhigh"]);
	let carbon = |level| options("gemini-4-carbon", level, &["low", "medium", "high"]);
	let mut chat = chat_in(state.path(), true);
	reopen(&mut chat, "s1", neon());
	chat.app.apply_model("Gemini Carbon", None, By::User);
	chat.reply(setting, Ok(carbon("low")));
	for (arg, want) in [(None, "low"), (Some("medium"), "medium")] {
		let mut next = chat_in(state.path(), true);
		next.app.launch.effort = arg.map(str::to_owned);
		reopen(&mut next, "s1", neon());
		assert_eq!(next.wire(2)[1]["params"]["value"], "gemini-4-carbon");
		next.reply(setting, Ok(carbon("high")));
		assert_eq!(next.wire(3)[2]["params"]["value"], want);
		next.reply(setting, Ok(carbon(want)));
		assert_eq!(next.app.active_model(), Some("Gemini Carbon"));
		assert_eq!(&*next.app.active_effort().unwrap().value.0, want);
	}
	let mut refused = chat_in(state.path(), true);
	refused.app.launch.prompt = Some("next".into());
	reopen(&mut refused, "s1", neon());
	assert_eq!(refused.app.active_model(), Some("Gemini Carbon"));
	refused.reply(setting, Err(RpcError::new(-32603, "refused")));
	assert_eq!(refused.app.active_model(), Some("Gemini Neon"));
	assert_eq!(refused.ring().unwrap().0, "high");
	assert_eq!(refused.prompted(1), ["next"]);

	let mut explicit = chat_in(state.path(), true);
	explicit.app.launch.model = Some("Gemini Neon".into());
	reopen(&mut explicit, "s1", neon());
	assert_eq!(explicit.app.active_model(), Some("Gemini Neon"));
	assert!(!explicit.app.settling());
}

#[test]
fn a_cancelled_restore_keeps_the_reported_level_and_releases_the_prompt() {
	let state = tempfile::tempdir().unwrap();
	let mut original = chat_in(state.path(), true);
	cycle(&mut original);
	original.reply(setting, Ok(json!({})));
	let mut chat = chat_in(state.path(), true);
	chat.app.launch.prompt = Some("go".into());
	reopen(&mut chat, "s1", neon("high"));
	assert_eq!(chat.app.active_effort().unwrap().name, "Extra");
	chat.reply(setting, Err(RpcError::new(RpcError::REQUEST_CANCELLED, "cancelled")));
	assert_eq!(chat.ring().unwrap().0, "high");
	assert_eq!(chat.prompted(1), ["go"]);
}

#[test]
fn a_late_confirmation_is_saved_only_for_its_own_chat() {
	let state = tempfile::tempdir().unwrap();
	let mut chat = chat_in(state.path(), true);
	cycle(&mut chat);
	chat.app.reopen(acp::SessionId::new("s2"));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
	chat.submit("second chat", Delivery::Interrupt);
	assert_eq!(chat.prompted(1), ["second chat"]);
	chat.reply(setting, Ok(neon("xhigh")));
	assert_eq!(chat.ring().unwrap().0, "high");

	let mut first = chat_in(state.path(), true);
	reopen(&mut first, "s1", neon("high"));
	assert_eq!(first.wire(2)[1]["params"]["value"], "xhigh");
	let mut second = chat_in(state.path(), true);
	reopen(&mut second, "s2", neon("high"));
	assert!(!second.app.settling());
}

#[test]
fn deleting_a_chat_forgets_its_level_even_if_a_pick_is_still_in_flight() {
	let state = tempfile::tempdir().unwrap();
	let mut chat = chat_in(state.path(), true);
	cycle(&mut chat);
	chat.reply(setting, Ok(neon("xhigh")));
	cycle(&mut chat);
	let late = chat.app.requests.ids(setting)[0];
	chat.app.reopen(acp::SessionId::new("s2"));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
	let id = acp::SessionId::new("s1");
	chat.app.request(
		acp::AGENT_METHOD_NAMES.session_delete,
		&acp::DeleteSessionRequest::new(id.clone()),
		Pending::Delete(id),
	);
	chat.reply(|p| matches!(p, Pending::Delete(_)), Ok(json!({})));
	chat
		.app
		.event(&mut chat.ui, Event::Answer { id: late, result: Ok(neon("xhigh")) });
	let mut reused = chat_in(state.path(), true);
	reopen(&mut reused, "s1", neon("high"));
	assert!(!reused.app.settling());
	assert_eq!(reused.ring().unwrap().0, "high");
}

#[test]
fn an_effort_answer_cannot_cross_a_session_switch() {
	let state = tempfile::tempdir().unwrap();
	let mut chat = chat_in(state.path(), true);
	cycle(&mut chat);
	chat.app.reopen(acp::SessionId::new("s2"));
	chat.reply(setting, Ok(neon("xhigh")));
	chat.reply(|p| matches!(p, Pending::Load(_)), Err(RpcError::new(-32603, "refused")));
	assert_eq!(chat.app.active_effort().unwrap().name, "Extra");
	cycle(&mut chat);
	let late = chat.app.requests.ids(setting)[0];
	chat.app.reopen(acp::SessionId::new("s2"));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
	chat
		.app
		.event(&mut chat.ui, Event::Answer { id: late, result: Ok(neon("xhigh")) });
	assert_eq!(chat.app.active_effort().unwrap().name, "High");
	assert!(!chat.app.settling());
	let mut again = chat_in(state.path(), true);
	reopen(&mut again, "s1", neon("high"));
	assert_eq!(again.wire(2)[1]["params"]["value"], "xhigh");
}

/// Chat `s1` in `state`, whose level the user set to Extra.
fn extra(state: &Path) -> Chat {
	let mut chat = chat_in(state, true);
	cycle(&mut chat);
	chat.reply(setting, Ok(neon("xhigh")));
	chat
}

/// The session and value of the last setting `chat` sent, its `count`th
/// message.
fn set(chat: &Chat, count: usize) -> (Value, Value) {
	let mut sent = chat.wire(count).pop().expect("a message");
	assert_eq!(sent["method"], "session/set_config_option");
	(sent["params"]["sessionId"].take(), sent["params"]["value"].take())
}

#[test]
fn a_fork_opens_on_the_level_of_the_chat_it_copies() {
	let state = tempfile::tempdir().unwrap();
	drop(extra(state.path()));
	// `/fork` opens the copy in a pane of its own, so with another agy, which
	// knows nothing of the level.
	let forked = |to: &str, effort: Option<&str>| {
		let mut chat = chat_in(state.path(), true);
		chat.app.session.id = None;
		chat.app.launch.start = Start::Fork("s1".to_owned());
		chat.app.launch.effort = effort.map(str::to_owned);
		chat.app.open_start();
		chat.reply(|p| matches!(p, Pending::Fork(_)), Ok(json!({"sessionId": to})));
		chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
		chat
	};
	assert_eq!(set(&forked("s2", None), 3), (json!("s2"), json!("xhigh")));

	// Launched on the level agy opens with, the copy needs no request, and is
	// still on that level the next time.
	assert!(!forked("s3", Some("high")).app.settling());
	let mut again = chat_in(state.path(), true);
	reopen(&mut again, "s3", neon("high"));
	assert!(!again.app.settling());
}

#[test]
fn a_rewound_chat_keeps_its_level() {
	let state = tempfile::tempdir().unwrap();
	// The agy that cuts a chat keeps its level; the one that reopens the cut
	// chat later doesn't.
	let mut chat = extra(state.path());
	chat.app.fork_session(acp::SessionId::new("s1"), None);
	chat.reply(|p| matches!(p, Pending::Fork(_)), Ok(json!({"sessionId": "s2"})));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("xhigh")));
	assert!(!chat.app.settling());
	let mut woken = chat_in(state.path(), true);
	reopen(&mut woken, "s2", neon("high"));
	assert_eq!(set(&woken, 2), (json!("s2"), json!("xhigh")));

	// Before the first prompt there is nothing to cut at: the chat goes on in
	// a new session.
	let mut chat = extra(state.path());
	chat.submit("first", Delivery::Interrupt);
	chat.answer(Some("first"), Ok(json!({"stopReason": "end_turn"})));
	let first = (0..chat.app.transcript.items().len())
		.find(|&i| chat.app.transcript.user_text(i) == Some("first"))
		.expect("the prompt");
	chat.app.rewind(first);
	let new = |id: &str| {
		let mut reply = neon("high");
		reply["sessionId"] = json!(id);
		Ok(reply)
	};
	chat.reply(|p| matches!(p, Pending::New(..)), new("s3"));
	assert_eq!(set(&chat, 4), (json!("s3"), json!("xhigh")));
	chat.reply(setting, Ok(neon("xhigh")));

	// `/new` is another chat, not this one going on: it starts on the last
	// pick.
	chat.app.new_session();
	chat.reply(|p| matches!(p, Pending::New(..)), new("s4"));
	assert_eq!(set(&chat, 6), (json!("s4"), json!("xhigh")));
}

#[test]
fn a_rewind_goes_on_from_what_its_own_chat_is_on() {
	let state = tempfile::tempdir().unwrap();
	drop(extra(state.path()));
	// Launched on High, which leaves the saved Extra alone.
	let mut chat = chat_in(state.path(), true);
	chat.app.launch.effort = Some("high".to_owned());
	reopen(&mut chat, "s1", neon("high"));
	chat.app.fork_session(acp::SessionId::new("s1"), None);
	chat.reply(|p| matches!(p, Pending::Fork(_)), Ok(json!({"sessionId": "s2"})));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
	assert!(!chat.app.settling());

	// The user opens another chat before agy refuses to cut this one.
	let mut chat = extra(state.path());
	let cut = Fork::Cursor("before:step-3".to_owned());
	chat
		.app
		.fork_session(acp::SessionId::new("s1"), Some((&cut, 0)));
	chat.app.reopen(acp::SessionId::new("s4"));
	chat.reply(|p| matches!(p, Pending::Load(_)), Ok(neon("high")));
	chat.reply(|p| matches!(p, Pending::Fork(_)), Err(RpcError::new(-32603, "refused")));
	let mut new = neon("high");
	new["sessionId"] = json!("s5");
	chat.reply(|p| matches!(p, Pending::New(..)), Ok(new));
	assert_eq!(set(&chat, 5), (json!("s5"), json!("xhigh")));
}

/// agy tells `session` it is on `options`.
fn tell(chat: &mut Chat, session: &str, mut options: Value) {
	let options = options["configOptions"].take();
	chat.update_in(
		session,
		json!({"sessionUpdate": "config_option_update", "configOptions": options}),
	);
}

#[test]
fn a_model_named_with_its_level_is_remembered() {
	let state = tempfile::tempdir().unwrap();
	let mut chat = chat_in(state.path(), true);
	chat.app.session.legacy = legacy::Models::from_response(&agy_session());
	assert!(chat.app.local(&mut chat.ui, "model", "Gemini Neon (XHigh)"));
	chat.reply(|p| matches!(p, Pending::SetLegacyModel { .. }), Ok(json!({})));
	tell(&mut chat, "s1", neon("xhigh"));
	let mut again = chat_in(state.path(), true);
	reopen(&mut again, "s1", neon("high"));
	assert_eq!(set(&again, 2), (json!("s1"), json!("xhigh")));
}

#[test]
fn a_restore_cut_short_keeps_the_saved_level() {
	let state = tempfile::tempdir().unwrap();
	let options = |model, level| json!({"configOptions": [agy_models(model), agy_levels(level, &["low", "high"])]});
	let reopened = || {
		let mut chat = chat_in(state.path(), true);
		reopen(&mut chat, "s1", options("gemini-4-neon", "high"));
		chat
	};
	let mut chat = reopened();
	chat.app.apply_model("Gemini Carbon", None, By::User);
	chat.reply(setting, Ok(options("gemini-4-carbon", "low")));
	// agy tells the model it is on before the level is back, and the chat
	// closes there.
	let mut chat = reopened();
	chat.reply(setting, Ok(options("gemini-4-carbon", "high")));
	tell(&mut chat, "s1", options("gemini-4-carbon", "high"));
	drop(chat);
	let mut chat = reopened();
	chat.reply(setting, Ok(options("gemini-4-carbon", "high")));
	assert_eq!(set(&chat, 3), (json!("s1"), json!("low")));
}

#[test]
fn a_launch_model_antigravity_lacks_leaves_the_saved_choice() {
	let state = tempfile::tempdir().unwrap();
	drop(extra(state.path()));
	let mut chat = chat_in(state.path(), true);
	chat.app.launch.model = Some("Retired".to_owned());
	reopen(&mut chat, "s1", neon("high"));
	assert!(!chat.app.settling());
	let mut again = chat_in(state.path(), true);
	reopen(&mut again, "s1", neon("high"));
	assert_eq!(set(&again, 2), (json!("s1"), json!("xhigh")));
}

#[test]
fn a_chat_with_no_saved_level_reopens_on_the_configured_one() {
	let state = tempfile::tempdir().unwrap();
	let folder = state.path().join(".gemini/antigravity-cli");
	std::fs::create_dir_all(&folder).unwrap();
	std::fs::write(folder.join("settings.json"), r#"{"model": "Gemini Neon (XHigh)"}"#).unwrap();
	let configured = |load| {
		let mut chat = chat_in(state.path(), load);
		chat.app.home = Some(state.path().to_owned());
		chat
	};
	// One started in agy's own terminal UI, say.
	for (id, load) in [("s1", true), ("s2", false)] {
		let mut chat = configured(load);
		reopen(&mut chat, id, neon("high"));
		chat.reply(setting, Ok(neon("high")));
		assert_eq!(set(&chat, 3), (json!(id), json!("xhigh")));
	}
	// A chat launched on the model agy opens with needs no request, and is
	// still on it the next time.
	let mut chat = configured(true);
	chat.app.launch.model = Some("Gemini Neon".to_owned());
	reopen(&mut chat, "s3", neon("high"));
	assert!(!chat.app.settling());
	let mut again = configured(true);
	reopen(&mut again, "s3", neon("high"));
	assert!(!again.app.settling());
}

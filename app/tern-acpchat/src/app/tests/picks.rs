//! What new chats start on: the model and thinking level last picked.

use super::*;
use crate::picks::Picks;

const LEVELS: [&str; 3] = ["low", "high", "xhigh"];

/// Neon at high, as agy opens every session.
fn neon() -> [Value; 2] {
	[agy_models("gemini-4-neon"), agy_levels("high", &LEVELS)]
}

/// Carbon at `level`, which has no xhigh.
fn carbon(level: &str) -> [Value; 2] {
	[agy_models("gemini-4-carbon"), agy_levels(level, &["low", "high"])]
}

fn picks(model: Option<&str>, effort: Option<&str>) -> Picks {
	Picks { model: model.map(str::to_owned), effort: effort.map(str::to_owned) }
}

/// What `chat`'s agent has kept.
fn kept(chat: &Chat) -> Picks {
	Picks::load(&chat.app.launch.state_dir, &chat.app.launch.agent.id)
}

/// The agent agrees to the option change out, now on `config`.
fn agrees(chat: &mut Chat, config: &[Value]) {
	chat.reply(|p| matches!(p, Pending::SetConfig { .. }), Ok(json!({"configOptions": config})));
}

/// The values of the option changes sent, once `count` went out.
fn set(chat: &Chat, count: usize) -> Vec<String> {
	let values = |sent: &[Value]| -> Vec<String> {
		sent
			.iter()
			.filter(|m| m["method"] == "session/set_config_option")
			.map(|m| m["params"]["value"].as_str().expect("a value").to_owned())
			.collect()
	};
	values(&chat.wire_until(|sent| values(sent).len() >= count))
}

fn settling(chat: &Chat) -> bool {
	chat.app.settling()
}

fn warned(chat: &Chat) -> bool {
	chat
		.app
		.transcript
		.items()
		.iter()
		.any(|item| matches!(item.entry, Entry::Notice { tone: Tone::Warning, .. }))
}

/// A chat whose first session opened on Neon at high with `preset`.
fn starting(preset: Preset, launch: impl FnOnce(&mut Launch)) -> Chat {
	let mut chat = agy_choosing(&[]);
	launch(&mut chat.app.launch);
	let config = serde_json::from_value(json!(neon())).expect("options");
	let id = acp::SessionId::new("s1");
	chat.app.adopt(&mut chat.ui, id, None, Some(config), preset);
	chat
}

#[test]
fn a_new_session_starts_on_the_picked_model_and_level() {
	let mut chat = agy_choosing(&neon());
	chat.app.apply_model("Gemini Carbon", None, By::User);
	assert_eq!(kept(&chat), Picks::default(), "the agent hasn't agreed yet");
	agrees(&mut chat, &carbon("high"));
	assert_eq!(kept(&chat), picks(Some("gemini-4-carbon"), Some("high")));
	chat
		.app
		.input(&mut chat.ui, tern_sdk::Input::Key(chord("shift+tab")));
	agrees(&mut chat, &carbon("low"));
	let picked = picks(Some("gemini-4-carbon"), Some("low"));
	assert_eq!(kept(&chat), picked);

	chat.app.new_session();
	chat.reply(
		|p| matches!(p, Pending::New(..)),
		Ok(json!({"sessionId": "s2", "configOptions": neon()})),
	);
	assert_eq!(set(&chat, 3)[2], "gemini-4-carbon");
	agrees(&mut chat, &carbon("high"));
	assert_eq!(set(&chat, 4)[3], "low");
	agrees(&mut chat, &carbon("low"));
	assert!(!settling(&chat));
	assert_eq!(kept(&chat), picked);
}

#[test]
fn only_what_the_user_picked_and_the_agent_took_is_kept() {
	let mut refused = agy_choosing(&neon());
	refused.app.apply_model("Gemini Carbon", None, By::User);
	let error = RpcError { code: -32602, message: "no".to_owned(), data: None };
	refused.reply(|p| matches!(p, Pending::SetConfig { .. }), Err(error));
	assert_eq!(kept(&refused), Picks::default());

	let mut flagged = starting(Preset::default(), |launch| {
		launch.model = Some("Gemini Carbon".to_owned());
	});
	agrees(&mut flagged, &carbon("high"));
	assert_eq!(kept(&flagged), Picks::default());
	// A level picked there doesn't make the flag's model the default.
	flagged
		.app
		.input(&mut flagged.ui, tern_sdk::Input::Key(chord("shift+tab")));
	agrees(&mut flagged, &carbon("low"));
	assert_eq!(kept(&flagged), picks(None, Some("low")));
}

#[test]
fn a_model_picked_at_a_level_replaces_the_level_picked_before() {
	let mut chat = agy_choosing(&neon());
	picks(Some("gemini-4-neon"), Some("low"))
		.save(&chat.app.launch.state_dir, "agy")
		.expect("saved");
	chat.app.apply_model("Gemini Neon (XHigh)", None, By::User);
	chat.reply(|p| matches!(p, Pending::SetLegacyModel { .. }), Ok(json!({})));
	assert_eq!(kept(&chat), picks(Some("gemini-4-neon-xhigh"), None));

	let mut next = starting(Preset { picks: kept(&chat), configured: None }, |_| {});
	assert_eq!(set(&next, 1), ["gemini-4-neon"]);
	agrees(&mut next, &neon());
	assert_eq!(set(&next, 2)[1], "xhigh");
}

#[test]
fn a_new_session_falls_back_where_the_picks_dont_fit() {
	let configured = || Some("Gemini Carbon (Low)".to_owned());

	// The picked model goes before the agent's settings, even when the
	// session is on it already.
	let on_it = starting(
		Preset { picks: picks(Some("gemini-4-neon"), None), configured: configured() },
		|_| {},
	);
	assert!(!settling(&on_it));

	// A model the agent dropped leaves its settings in charge, of the level
	// too.
	let mut retired = starting(
		Preset { picks: picks(Some("retired"), Some("high")), configured: configured() },
		|_| {},
	);
	assert_eq!(set(&retired, 1), ["gemini-4-carbon"]);
	agrees(&mut retired, &carbon("high"));
	assert_eq!(set(&retired, 2)[1], "low");
	assert!(!warned(&retired));

	// The model has no such level: it keeps its own, without a warning.
	let mut lacking = starting(
		Preset { picks: picks(Some("gemini-4-carbon"), Some("xhigh")), configured: None },
		|_| {},
	);
	agrees(&mut lacking, &carbon("high"));
	assert!(!settling(&lacking));
	assert!(!warned(&lacking));

	// `--effort` goes before the picked level.
	let effort = starting(Preset { picks: picks(None, Some("low")), configured: None }, |launch| {
		launch.effort = Some("xhigh".to_owned());
	});
	assert_eq!(set(&effort, 1), ["xhigh"]);
}

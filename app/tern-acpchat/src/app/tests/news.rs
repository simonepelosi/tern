//! The agent's release notes in the chat, read through a stand-in for the
//! network.

use std::{
	ffi::OsStr,
	fs,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
};

use super::{
	super::news::{News, quiet},
	*,
};
use crate::Start;

const CHANGELOG: &str = "# Changelog\n\n## 1.6.2\n\n- Added sandboxes\n- Fixed the hint\n\n## \
                         1.6.1\n\n- Fixed a crash\n\n## 1.6.0\n\n- Older news\n";

/// `initialize`'s answer from Antigravity 1.6.2.
fn init() -> Value {
	json!({
		"protocolVersion": 1,
		"agentInfo": {"name": "Antigravity ACP Server", "version": "1.6.2"},
	})
}

impl Chat {
	/// A chat that shows new release notes, with `seen` the last version seen
	/// and `served` what the notes' URL answers; and how often it was asked.
	fn updated(seen: Option<&str>, served: Option<&'static str>) -> (Self, Arc<AtomicUsize>) {
		let mut chat = Self::opening();
		chat.app.launch.whats_new = true;
		let calls = Arc::new(AtomicUsize::new(0));
		let count = Arc::clone(&calls);
		chat.app.news.fetch = Arc::new(move |_| {
			count.fetch_add(1, Ordering::Relaxed);
			served
				.map(|text| text.as_bytes().to_vec())
				.ok_or_else(|| "offline".to_owned())
		});
		if let Some(seen) = seen {
			let path = chat.app.seen_path();
			fs::create_dir_all(path.parent().expect("a directory")).expect("the state directory");
			fs::write(path, seen).expect("the seen version");
		}
		(chat, calls)
	}

	/// The agent answers `initialize`.
	fn initialized(&mut self) {
		let request = Request {
			what:   Pending::Initialize,
			method: acp::AGENT_METHOD_NAMES.initialize,
			params: Value::Null,
		};
		self.app.answer(&mut self.ui, request, Ok(init()));
	}

	/// The session it asked for opens as `id`.
	fn session(&mut self, id: &str) {
		self.reply(|p| matches!(p, Pending::New(..)), Ok(json!({"sessionId": id})));
	}

	/// The user unfolds node `id`, as Tern reports it.
	fn unfold(&mut self, id: &str) {
		self.app.render(&mut self.ui);
		let event = json!({"ev": "toggle", "sf": SURFACE, "id": id, "collapsed": false});
		self
			.input
			.send(format!("\x1b_tsp;e;{event}\x1b\\").into_bytes())
			.expect("the terminal");
		let input = self
			.ui
			.tern
			.next(Some(Duration::ZERO))
			.expect("reading the terminal")
			.expect("the toggle");
		self.app.input(&mut self.ui, input);
	}

	/// The release notes being read arrive, or there are none.
	fn news_settled(&mut self) {
		let deadline = Instant::now() + Duration::from_secs(30);
		while self.app.news.launch.is_some() || self.app.news.asked.is_some() {
			assert!(Instant::now() < deadline, "the notes never settled");
			self.app.drain_news();
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	/// The next new chat with this agent, now that the notes' URL answers
	/// `served`.
	fn next_chat(&mut self, served: &'static str) {
		self.app.transcript.clear();
		self.app.launch.start = Start::New;
		self.app.news = News::new("test");
		self.app.news.fetch = Arc::new(move |_| Ok(served.as_bytes().to_vec()));
		self.app.check_news();
		self.news_settled();
	}

	/// The release notes being read are there to be shown.
	fn news_read(&self) {
		let deadline = Instant::now() + Duration::from_secs(30);
		let news = &self.app.news;
		while news.launch.as_ref().is_some_and(|rx| rx.is_empty())
			|| news.asked.as_ref().is_some_and(|rx| rx.is_empty())
		{
			assert!(Instant::now() < deadline, "the notes never came");
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	/// The version recorded as seen.
	fn seen(&self) -> Option<String> {
		fs::read_to_string(self.app.seen_path()).ok()
	}

	/// The release note cards: their place and how many releases they cover.
	fn news_cards(&self) -> Vec<(usize, usize)> {
		self
			.app
			.transcript
			.items()
			.iter()
			.enumerate()
			.filter_map(|(at, item)| match &item.entry {
				Entry::News(Some(notes)) => Some((at, notes.releases)),
				_ => None,
			})
			.collect()
	}
}

#[test]
fn an_updated_agent_shows_its_notes_once_after_the_welcome() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	chat.app.transcript.notice(Tone::Info, "later");
	chat.news_settled();
	chat.session("s1");
	assert!(matches!(chat.app.transcript.get(0), Some(Entry::Welcome)));
	assert_eq!(chat.news_cards(), [(1, 2)]);
	assert_eq!(chat.seen().as_deref(), Some("1.6.2"));
	// The notes are the user's alone.
	assert_eq!(chat.app.transcript.last_assistant_text(), None);
	chat.submit("hi", Delivery::Interrupt);
	assert_eq!(chat.prompted(1), ["hi"]);
	assert!(!format!("{:?}", chat.wire(1)).contains("sandboxes"));
	// `/new` starts without them.
	chat.answer(Some("hi"), Ok(json!({"stopReason": "end_turn"})));
	chat.submit("/new", Delivery::Interrupt);
	chat.session("s2");
	chat.news_settled();
	assert!(chat.news_cards().is_empty());
}

#[test]
fn notes_go_first_without_a_welcome() {
	let (mut chat, _) = Chat::updated(Some("1.6.1"), Some(CHANGELOG));
	chat.app.transcript.clear();
	chat.app.transcript.notice(Tone::Info, "later");
	chat.initialized();
	chat.news_settled();
	assert_eq!(chat.news_cards(), [(0, 1)]);
}

#[test]
fn notes_that_come_after_a_prompt_wait_for_the_next_chat() {
	for opened in [true, false] {
		let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
		chat.initialized();
		if opened {
			chat.session("s1");
		}
		// Without a session yet, the prompt waits in the queue.
		chat.submit("hi", Delivery::Interrupt);
		chat.news_settled();
		assert!(chat.news_cards().is_empty());
		assert_eq!(chat.seen().as_deref(), Some("1.6.0"));
	}
}

#[test]
fn notes_wait_while_a_draft_is_unsent() {
	for send in [false, true] {
		let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
		chat.initialized();
		chat.session("s1");
		chat.app.draft.composer.set("hel", None);
		chat.news_read();
		chat.app.drain_news();
		assert!(chat.news_cards().is_empty());
		chat.app.draft.composer.set("", None);
		if send {
			chat.submit("hello", Delivery::Interrupt);
		}
		chat.app.drain_news();
		let (cards, seen) = if send {
			(vec![], "1.6.0")
		} else {
			(vec![(1, 2)], "1.6.2")
		};
		assert_eq!(chat.news_cards(), cards);
		assert_eq!(chat.seen().as_deref(), Some(seen));
	}
}

#[test]
fn asked_for_notes_wait_for_a_draft_only_before_the_conversation() {
	let (mut chat, _) = Chat::updated(None, Some(CHANGELOG));
	chat.app.launch.whats_new = false;
	chat.initialized();
	chat.session("s1");
	chat.submit("/changelog", Delivery::Interrupt);
	chat.app.draft.composer.set("hel", None);
	chat.news_read();
	chat.app.drain_news();
	assert!(chat.news_cards().is_empty());
	chat.app.draft.composer.set("", None);
	chat.submit("hello", Delivery::Interrupt);
	chat.app.draft.composer.set("more", None);
	chat.app.drain_news();
	assert_eq!(chat.news_cards().len(), 1);
}

#[test]
fn notes_another_chat_showed_meanwhile_stay_away() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	chat.news_read();
	fs::write(chat.app.seen_path(), "1.6.3").expect("the seen version");
	chat.app.drain_news();
	assert!(chat.news_cards().is_empty());
	assert_eq!(chat.seen().as_deref(), Some("1.6.3"));
}

#[test]
fn notes_that_come_after_another_session_opened_stay_away() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	chat.session("s1");
	chat.submit("/new", Delivery::Interrupt);
	chat.session("s2");
	chat.news_settled();
	assert!(chat.news_cards().is_empty());
	assert_eq!(chat.seen().as_deref(), Some("1.6.0"));
}

#[test]
fn a_failed_download_is_silent_and_retried() {
	let (mut chat, calls) = Chat::updated(Some("1.6.0"), None);
	chat.initialized();
	chat.news_settled();
	assert_eq!(calls.load(Ordering::Relaxed), 1);
	assert_eq!(chat.app.transcript.items().len(), 1, "only the welcome");
	assert_eq!(chat.seen().as_deref(), Some("1.6.0"));
}

#[test]
fn a_version_with_nothing_new_is_recorded_without_a_download() {
	// A first run, the same version, a downgrade.
	for seen in [None, Some("1.6.2"), Some("1.7.0")] {
		let (mut chat, calls) = Chat::updated(seen, Some(CHANGELOG));
		chat.initialized();
		chat.news_settled();
		assert!(chat.news_cards().is_empty());
		assert_eq!(calls.load(Ordering::Relaxed), 0);
		assert_eq!(chat.seen().as_deref(), Some("1.6.2"));
	}
}

#[test]
fn a_version_not_listed_yet_shows_once_it_is() {
	let (mut chat, _) = Chat::updated(Some("1.6.1"), Some("## 1.6.1\n\n- Old\n"));
	chat.initialized();
	chat.news_settled();
	assert!(chat.news_cards().is_empty());
	assert_eq!(chat.seen().as_deref(), Some("1.6.1"));
	chat.next_chat(CHANGELOG);
	assert_eq!(chat.news_cards(), [(0, 1)]);
	assert_eq!(chat.seen().as_deref(), Some("1.6.2"));
}

#[test]
fn a_release_listed_before_the_installed_one_leaves_that_unseen() {
	let listed = "## 1.6.1\n\n- Fixed a crash\n\n## 1.6.0\n\n- Older news\n";
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(listed));
	chat.initialized();
	chat.news_settled();
	assert_eq!(chat.news_cards(), [(1, 1)]);
	assert_eq!(chat.seen().as_deref(), Some("1.6.1"));
	chat.next_chat(CHANGELOG);
	assert_eq!(chat.news_cards(), [(0, 1)]);
	assert_eq!(chat.seen().as_deref(), Some("1.6.2"));
}

#[test]
fn an_unknown_version_records_nothing() {
	let (mut chat, calls) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	let request = Request {
		what:   Pending::Initialize,
		method: acp::AGENT_METHOD_NAMES.initialize,
		params: Value::Null,
	};
	let init = json!({"protocolVersion": 1, "agentInfo": {"name": "Agy", "version": "dev"}});
	chat.app.answer(&mut chat.ui, request, Ok(init));
	chat.news_settled();
	assert!(chat.news_cards().is_empty());
	assert_eq!(calls.load(Ordering::Relaxed), 0);
	assert_eq!(chat.seen().as_deref(), Some("1.6.0"));
}

#[test]
fn only_a_new_chat_with_the_setting_on_looks_for_notes() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.app.launch.whats_new = false;
	chat.initialized();
	assert!(chat.app.news.launch.is_none());
	for start in [
		Start::Resume("s0".to_owned()),
		Start::Fork("s0".to_owned()),
		Start::Continue,
		Start::Pick(None),
	] {
		let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
		chat.app.launch.start = start;
		chat.initialized();
		assert!(chat.app.news.launch.is_none());
	}
}

#[test]
fn claude_without_nonessential_traffic_downloads_nothing_by_itself() {
	assert!(quiet("claude", Some(OsStr::new("1"))));
	assert!(!quiet("claude", Some(OsStr::new(""))));
	assert!(!quiet("claude", None));
	assert!(!quiet("codex", Some(OsStr::new("1"))));
}

#[test]
fn changelog_shows_the_recent_notes_whatever_the_setting() {
	let (mut chat, _) = Chat::updated(Some("1.6.2"), Some(CHANGELOG));
	chat.app.launch.whats_new = false;
	chat.initialized();
	chat.session("s1");
	let commands = chat.app.all_commands();
	assert_eq!(commands.iter().filter(|c| c.name == "changelog").count(), 1);

	chat.app.transcript.notice(Tone::Info, "earlier");
	chat.submit("/changelog", Delivery::Interrupt);
	chat.news_settled();
	assert_eq!(chat.news_cards(), [(chat.app.transcript.items().len() - 1, 3)]);
	assert_eq!(chat.cards(), 0, "nothing went to the agent");
}

#[test]
fn a_chat_shows_one_card_and_keeps_every_index() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	chat.news_settled();
	chat.session("s1");
	assert_eq!(chat.news_cards(), [(1, 2)]);
	chat.submit("hi", Delivery::Interrupt);
	chat.answer(Some("hi"), Ok(json!({"stopReason": "end_turn"})));
	let prompt = |chat: &Chat| {
		let items = chat.app.transcript.items();
		items
			.iter()
			.position(|item| matches!(item.entry, Entry::User(_)))
	};
	let at = prompt(&chat);
	for _ in 0..2 {
		chat.submit("/changelog", Delivery::Interrupt);
		chat.news_settled();
		chat.app.render(&mut chat.ui);
		assert_eq!(chat.news_cards(), [(chat.app.transcript.items().len() - 1, 3)]);
		assert_eq!(prompt(&chat), at);
	}
	// A failed one leaves the card alone.
	chat.app.news.fetch = Arc::new(|_| Err("offline".to_owned()));
	fs::remove_dir_all(chat.app.launch.dirs.cache.join("news")).expect("the cached notes");
	let shown = chat.news_cards();
	chat.submit("/changelog", Delivery::Interrupt);
	chat.news_settled();
	assert_eq!(chat.news_cards(), shown);
}

#[test]
fn notes_asked_for_before_the_launch_card_stay_the_only_ones() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	let launch = chat.app.news.launch.take();
	chat.submit("/changelog", Delivery::Interrupt);
	chat.news_settled();
	chat.app.news.launch = launch;
	chat.news_settled();
	assert_eq!(chat.news_cards().len(), 1);
	assert_eq!(chat.seen().as_deref(), Some("1.6.0"), "the next chat shows them");
}

#[test]
fn changelog_says_when_the_notes_cant_be_loaded() {
	let (mut chat, _) = Chat::updated(None, None);
	chat.app.launch.whats_new = false;
	chat.initialized();
	chat.submit("/changelog", Delivery::Interrupt);
	chat.news_settled();
	let last = chat.app.transcript.items().last().expect("a notice");
	assert!(matches!(&last.entry, Entry::Notice { text, .. } if text.contains("Antigravity")));
}

#[test]
fn an_agent_keeps_its_own_changelog() {
	for source in [Source::BuiltIn, Source::Custom] {
		let (mut chat, _) = Chat::updated(None, Some(CHANGELOG));
		chat.app.launch.agent.source = source;
		chat.initialized();
		chat.session("s1");
		chat.app.transcript.session.commands =
			vec![acp::AvailableCommand::new("changelog", "The agent's own")];
		let commands = chat.app.all_commands();
		let own: Vec<_> = commands.iter().filter(|c| c.name == "changelog").collect();
		assert_eq!(own.len(), 1);
		assert_eq!(own[0].about, "The agent's own");
		chat.submit("/changelog", Delivery::Interrupt);
		assert_eq!(chat.prompted(1), ["/changelog"]);
	}
}

#[test]
fn a_group_unfolds_and_stays_open() {
	let (mut chat, _) = Chat::updated(Some("1.6.0"), Some(CHANGELOG));
	chat.initialized();
	chat.news_settled();
	let card = format!("main.e{}", chat.app.transcript.items()[1].id);
	let folded = |chat: &Chat| {
		[0, 1].map(|group| {
			let id = chat.app.transcript.items()[1].id;
			chat
				.app
				.transcript
				.fold(&format!("news-{id}/{group}"))
				.unwrap_or(true)
		})
	};
	assert_eq!(folded(&chat), [true, true]);
	let before = chat.app.transcript.items()[1].rev;
	chat.unfold(&format!("{card}.g1"));
	assert_eq!(folded(&chat), [true, false]);
	assert!(chat.app.transcript.items()[1].rev > before, "the card redraws");
}

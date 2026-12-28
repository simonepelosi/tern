//! The whole chat over a real terminal model: what it draws, what it asks,
//! and what it does to the files.

use std::{
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

use flume::Sender;
use parking_lot::Mutex;
use serde_json::{Value, json};
use stencil_term::{Config, Document, Node, Screen, status::State};
use tempfile::TempDir;

use super::Agent;
use crate::{Event, Launch, Program as _, Size, Tty};

/// An agent at work in a terminal, and the folder it works in.
struct Rig {
	screen: Arc<Mutex<Screen>>,
	events: Sender<Event>,
	dir:    TempDir,
	ended:  flume::Receiver<i32>,
}

impl Rig {
	/// The agent `pace` times as slow as in life, on the sample project.
	fn new(pace: f64) -> Self {
		let dir = tempfile::tempdir().unwrap();
		std::fs::create_dir_all(dir.path().join("src")).unwrap();
		std::fs::write(dir.path().join("src/greet.py"), super::project::program("Hello")).unwrap();
		std::fs::write(dir.path().join("README.md"), "# hello\n\nA sample.\n").unwrap();
		let size = Size { cols: 80, rows: 24 };
		let screen = Arc::new(Mutex::new(Screen::with_config(80, 24, Config {
			surfaces: true,
			..Config::default()
		})));
		let (events, received) = flume::unbounded();
		let (end, ended) = flume::bounded(1);
		let launch = Launch {
			program: "omp".into(),
			args: Vec::new(),
			cwd: dir.path().to_path_buf(),
			home: dir.path().to_path_buf(),
			env: Vec::new(),
			size,
		};
		let (shown, answers) = (Arc::clone(&screen), events.clone());
		stencil_thread::Builder::new("test-demo-agent", stencil_thread::Qos::User)
			.spawn(move || {
				let tty = Tty::new(size, received, move |bytes| {
					let mut screen = shown.lock();
					screen.feed(bytes);
					let mut answer = screen.take_replies();
					if let Some(surface) = screen.surfaces().live() {
						let ack = json!({ "ev": "ack", "sf": surface.id(), "s": surface.seq() });
						answer.extend(format!("\x1b_tsp;e;{ack}\x1b\\").bytes());
					}
					let _ = answers.send(Event::Input(answer));
				});
				let _ = end.send(Agent { name: "omp".into(), pace }.run(&tty, &launch));
			})
			.expect("the agent's thread");
		let rig = Self { screen, events, dir, ended };
		rig.until("a composer", |doc| find(doc, |n| n.role() == Some("omp.composer.send")).is_some());
		rig
	}

	/// Waits until the chat's document passes `test`.
	fn until(&self, what: &str, test: impl Fn(&Document) -> bool) {
		let end = Instant::now() + Duration::from_secs(10);
		loop {
			let screen = self.screen.lock();
			let live = screen.surfaces().live();
			if live.is_some_and(|surface| test(surface.doc())) {
				return;
			}
			if Instant::now() > end {
				let mut all = String::new();
				if let Some(surface) = live {
					dump(surface.doc(), surface.doc().root(), 0, &mut all);
				}
				panic!("no {what} in\n{all}");
			}
			drop(screen);
			std::thread::sleep(Duration::from_millis(2));
		}
	}

	/// Waits until the agent is at its prompt after `turns` turns.
	fn rested(&self, turns: usize) {
		self.until("rest", |doc| {
			count(doc, "omp.turn.usage") == turns && count(doc, "omp.working") == 0
		});
	}

	/// Reports `event` of the chat's surface.
	fn event(&self, mut event: Value) {
		event["sf"] = json!("s:1");
		self
			.events
			.send(Event::Input(format!("\x1b_tsp;e;{event}\x1b\\").into_bytes()))
			.unwrap();
	}

	/// Sends `text` through the composer.
	fn send(&self, text: &str) {
		self.event(json!({ "ev": "send", "id": super::view::INPUT, "text": text }));
	}

	/// Clicks the node with `role` whose id ends in `key`, by its own name
	/// for a click, as Tern does.
	fn press(&self, role: &str, key: &str) {
		let wanted = |n: &Node| n.role() == Some(role) && n.id().ends_with(key);
		self.until(key, |doc| find(doc, wanted).is_some());
		let (id, act) = {
			let screen = self.screen.lock();
			let doc = screen.surfaces().live().unwrap().doc();
			let node = find(doc, wanted).unwrap();
			(node.id().to_owned(), node.prop("actions").unwrap()["click"].clone())
		};
		self.event(json!({ "ev": "action", "id": id, "act": act }));
	}

	fn state(&self) -> Option<State> {
		self
			.screen
			.lock()
			.status()
			.current()
			.map(|record| record.state)
	}

	fn file(&self, path: &str) -> Option<String> {
		std::fs::read_to_string(self.dir.path().join(path)).ok()
	}

	fn says(&self, text: &str) {
		self.until(text, |doc| {
			let mut all = String::new();
			dump(doc, doc.root(), 0, &mut all);
			all.contains(text)
		});
	}
}

fn find<'d>(doc: &'d Document, test: impl Fn(&Node) -> bool) -> Option<&'d Node> {
	let mut stack = vec![doc.root()];
	while let Some(node) = stack.pop() {
		if test(node) {
			return Some(node);
		}
		stack.extend(doc.children(node));
	}
	None
}

fn count(doc: &Document, role: &str) -> usize {
	let mut stack = vec![doc.root()];
	let mut count = 0;
	while let Some(node) = stack.pop() {
		count += usize::from(node.role() == Some(role));
		stack.extend(doc.children(node));
	}
	count
}

fn dump(doc: &Document, node: &Node, depth: usize, out: &mut String) {
	out.push_str(&"  ".repeat(depth));
	let props = Value::Object(node.props().clone());
	out.push_str(&format!("{} {props} {}\n", node.id(), node.text()));
	for child in doc.children(node) {
		dump(doc, child, depth + 1, out);
	}
}

#[test]
fn a_waiting_approval_blocks_the_agent_and_a_denial_keeps_the_edit() {
	let rig = Rig::new(0.0);
	rig.send("Change the greeting to Howdy");
	rig.until("permission", |doc| count(doc, "omp.overlay.permission") == 1);
	assert_eq!(rig.state(), Some(State::Blocked));
	assert!(
		rig.file("src/greet.py")
			.unwrap()
			.contains("f\"Howdy, {name}!\"")
	);
	rig.press("omp.btn", ".deny");
	rig.rested(1);
	assert_eq!(rig.state(), Some(State::Done));
	rig.says("I didn't run it");

	rig.send("undo");
	rig.rested(2);
	assert!(
		rig.file("src/greet.py")
			.unwrap()
			.contains("f\"Hello, {name}!\"")
	);
}

#[test]
fn an_interrupt_stops_at_once_and_gives_the_queue_back() {
	let rig = Rig::new(1.0);
	rig.send("Change the greeting");
	rig.until("thought", |doc| count(doc, "omp.thinking.live") == 1);
	rig.send("and then add a test");
	rig.until("queue", |doc| count(doc, "omp.queue.item") == 1);
	let asked = Instant::now();
	rig.events.send(Event::Input(b"\x1b[27u".to_vec())).unwrap();
	rig.rested(1);
	assert!(asked.elapsed() < Duration::from_millis(500));
	assert_eq!(rig.state(), Some(State::Idle));
	rig.until("the queued prompt in the draft", |doc| {
		doc.get(super::view::INPUT)
			.is_some_and(|input| input.prop("text") == Some(&json!("and then add a test")))
			&& count(doc, "omp.queue.item") == 0
			&& count(doc, "omp.thinking.live") == 0
	});
	assert!(rig.file("src/greet.py").unwrap().contains("Hello"));
}

#[test]
fn a_plan_changes_nothing_until_it_is_approved() {
	let rig = Rig::new(0.0);
	rig.send("make a plan");
	rig.until("plan", |doc| count(doc, "omp.overlay.planReview") == 1);
	assert_eq!(rig.state(), Some(State::Blocked));
	rig.event(json!({ "ev": "activate", "id": "layer.plan.body.options",
		"item": "layer.plan.body.options.o1" }));
	rig.rested(1);
	assert!(!rig.file("src/greet.py").unwrap().contains("part_of_day"));

	rig.send("also greet the cat");
	rig.until("plan", |doc| count(doc, "omp.overlay.planReview") == 1);
	rig.says("Your note: also greet the cat");
	// As a notification answers: a plain click on the button by its key.
	rig.event(json!({ "ev": "action", "id": "layer.plan.body.actions.approve", "act": "click" }));
	rig.press("omp.btn", ".allow");
	rig.rested(2);
	assert!(
		rig.file("src/greet.py")
			.unwrap()
			.contains("def part_of_day(")
	);
	assert!(rig.file("tests/test_part_of_day.py").is_some());
}

#[test]
fn a_picked_answer_is_the_one_acted_on() {
	let rig = Rig::new(0.0);
	rig.send("ask me a question");
	rig.until("question", |doc| count(doc, "omp.overlay.ask") == 1);
	let list = {
		let screen = rig.screen.lock();
		let doc = screen.surfaces().live().unwrap().doc();
		find(doc, |n| n.role() == Some("omp.ask.options"))
			.unwrap()
			.id()
			.to_owned()
	};
	rig.event(json!({ "ev": "select", "id": list, "item": format!("{list}.2") }));
	rig.press("omp.btn", ".submit");
	rig.press("omp.btn", ".deny");
	rig.rested(1);
	assert!(rig.file("src/greet.py").unwrap().contains("Ahoy"));
}

#[test]
fn both_subagents_finish_and_their_transcripts_open_and_close() {
	let rig = Rig::new(0.0);
	rig.send("review this with two subagents");
	rig.rested(1);
	rig.until("tray", |doc| {
		count(doc, "omp.tray.card") == 2
			&& find(doc, |n| n.role() == Some("omp.tray"))
				.is_some_and(|tray| tray.prop("quiet") == Some(&json!(true)))
	});
	rig.event(
		json!({ "ev": "action", "id": "dock.tray", "act": "tray.open", "value": "DocsReview" }),
	);
	rig.until("the agent's view", |doc| {
		count(doc, "omp.composer.focus") == 1 && count(doc, "omp.user") == 0
	});
	rig.says("no section on running");
	rig.press("omp.composer.exit", ".exit");
	rig.until("the conversation", |doc| {
		count(doc, "omp.composer.focus") == 0 && count(doc, "omp.user") == 1
	});
}

#[test]
fn an_unknown_prompt_offers_three_things_and_a_tap_runs_one() {
	let rig = Rig::new(0.0);
	rig.send("Book me a flight");
	rig.rested(1);
	rig.says("I don't have a script for that");
	let node = {
		let screen = rig.screen.lock();
		let doc = screen.surfaces().live().unwrap().doc();
		let node = find(doc, |n| {
			n.prop("items")
				.and_then(Value::as_array)
				.is_some_and(|i| i.len() == 3)
		})
		.expect("three offers");
		(node.id().to_owned(), node.prop("items").unwrap()[2]["id"].clone())
	};
	rig.event(json!({ "ev": "activate", "id": node.0, "item": node.1 }));
	rig.rested(2);
	rig.says("Both are back");
}

#[test]
fn commands_pick_a_model_clear_and_leave() {
	let rig = Rig::new(0.0);
	rig.send("/model");
	rig.until("picker", |doc| doc.get("layer.picker").is_some());
	rig.event(json!({ "ev": "activate", "id": "layer.picker", "item": "demo/make-believe-swift" }));
	rig.says("Make-Believe 1 Swift");
	rig.until("no picker", |doc| doc.get("layer.picker").is_none());
	rig.event(json!({ "ev": "action", "id": "dock.composer.editor.bar.effort",
		"act": "thinking.set", "value": "off" }));
	rig.send("explain this project");
	rig.rested(1);
	rig.until("no thought", |doc| count(doc, "omp.thinking") == 0);
	rig.send("/clear");
	rig.until("an empty chat", |doc| count(doc, "omp.user") == 0);
	rig.send("/exit");
	assert_eq!(rig.ended.recv_timeout(Duration::from_secs(5)), Ok(0));
	assert_eq!(rig.state(), None, "the status goes with the program");
}

#[test]
fn a_hangup_ends_the_agent_while_it_asks() {
	let rig = Rig::new(0.0);
	rig.send("change the greeting");
	rig.until("permission", |doc| count(doc, "omp.overlay.permission") == 1);
	rig.events.send(Event::Hangup).unwrap();
	assert_eq!(rig.ended.recv_timeout(Duration::from_secs(5)), Ok(0));
	assert!(Path::new(rig.dir.path()).join("src/greet.py").is_file());
}

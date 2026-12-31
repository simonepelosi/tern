//! Folds opened and closed in a chat: the head pressed keeps its place, and
//! the view follows the end again only while it still shows it.

use serde_json::{Value, json};

use super::*;

/// How long a fold is given to open and settle (ms), past any motion.
const SETTLED_MS: f64 = 1200.0;
/// The section most tests press.
const SECTION: &str = "[data-id='sec'] > .sf-section-head";

/// A window on one chat pane, and the clock its frames are drawn on.
pub(super) struct Chat {
	pub(super) app: Tern,
	pane:           u64,
	seq:            u64,
	now:            f64,
}

/// `n` lines of text, the ids starting with `id`.
pub(super) fn lines(id: &str, n: usize) -> Vec<Value> {
	(0..n)
		.map(
			|i| json!({"id": format!("{id}{i}"), "k": "text", "p": {"text": format!("{id} line {i}")}}),
		)
		.collect()
}

/// A card holding section `sec` of `n` lines.
fn card(n: usize, collapsed: bool) -> Value {
	json!({"id": "card", "k": "card", "p": {"title": "News"}, "c": [
		{"id": "sec", "k": "section",
			"p": {"title": "Details", "collapsible": true, "collapsed": collapsed},
			"c": lines("body", n)},
	]})
}

impl Chat {
	/// A chat of `above` lines, then `last`, at rest at its end.
	pub(super) fn new(above: usize, last: Vec<Value>) -> Self {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let pane = app.session.focus_id().unwrap();
		let mut chat = Self { app, pane, seq: 0, now: 0.0 };
		chat.feed(b"\x1b_tsp;o;{\"id\":\"s1\",\"mode\":\"inline\",\"chat\":true}\x1b\\");
		let mut nodes = lines("above", above);
		nodes.extend(last);
		chat.ops(&json!([
			["add", "main", "s1", null, {"id": "main", "k": "col", "c": nodes}],
			["add", "dock", "s1", null, {"id": "dock", "k": "col", "c": [
				{"id": "composer", "k": "col", "p": {"composerPart": "composer"}, "c": [
					{"id": "ed", "k": "editor", "p": {"text": ""}},
				]},
			]}],
			["focus", "ed"],
		]));
		chat.play(SETTLED_MS);
		assert!(chat.follows(), "a chat first shown follows its end");
		chat
	}

	pub(super) fn feed(&mut self, bytes: &[u8]) {
		self.app.stage.reclaim_terms(&mut self.app.session);
		let pane = self.app.session.pane_mut(self.pane).unwrap();
		pane.term.as_mut().unwrap().screen_mut().feed(bytes);
		self.app.render();
	}

	/// What the program sends as one frame.
	fn ops(&mut self, ops: &Value) {
		self.seq += 1;
		let frame = json!({"sf": "s1", "s": self.seq, "ops": ops});
		self.feed(format!("\x1b_tsp;f;{frame}\x1b\\").as_bytes());
	}

	/// The program says `n` more lines.
	fn say(&mut self, id: &str, n: usize) {
		let ops: Vec<Value> = lines(id, n)
			.into_iter()
			.map(|line| json!(["add", line["id"], "main", null, line]))
			.collect();
		self.ops(&json!(ops));
	}

	fn frame(&mut self) {
		self.now += 16.0;
		frame_at(&mut self.app, self.now);
	}

	pub(super) fn play(&mut self, ms: f64) {
		let end = self.now + ms;
		while self.now < end {
			self.frame();
		}
	}

	pub(super) fn el(&self, selector: &str) -> NodeId {
		let found = self.app.ui.query_all(selector).unwrap();
		*found
			.first()
			.unwrap_or_else(|| panic!("{selector} is drawn"))
	}

	fn y(&self, selector: &str) -> f32 {
		self.app.ui.rect_now(self.el(selector)).raw().y
	}

	/// Presses the middle of the first match, as a pointer does.
	fn press(&mut self, selector: &str) {
		let el = self.el(selector);
		let c = self.app.ui.rect_now(el).raw().center();
		let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
		let at = (c.x, c.y);
		for event in [
			InputEvent::PointerMove { x: at.0, y: at.1, pointer, mods },
			InputEvent::PointerDown { x: at.0, y: at.1, button, clicks: 1, pointer, mods },
			InputEvent::PointerUp { x: at.0, y: at.1, button, pointer, mods },
		] {
			self.input(event);
		}
	}

	/// Hands the window `event`, the grid holding its terminal meanwhile.
	pub(super) fn input(&mut self, event: InputEvent) {
		self.app.stage.lend_terms(&mut self.app.session);
		self.app.ui.handle_input(event);
		deliver(&mut self.app);
		self.app.stage.reclaim_terms(&mut self.app.session);
	}

	/// Plays `ms`, holding the first match to `y` on every frame.
	fn stays(&mut self, selector: &str, y: f32, ms: f64) {
		let end = self.now + ms;
		let from = self.now;
		while self.now < end {
			self.frame();
			let at = self.y(selector);
			assert!(
				(at - y).abs() <= 1.0,
				"{selector} was at {y}, and at {at} {} ms on",
				self.now - from
			);
		}
	}

	/// Presses the first match, which stays put on every frame until settled.
	fn press_in_place(&mut self, selector: &str) {
		let y = self.y(selector);
		self.press(selector);
		self.stays(selector, y, SETTLED_MS);
	}

	fn follows(&self) -> bool {
		self
			.app
			.stage
			.grid(&self.app.ui, self.pane)
			.unwrap()
			.follows()
	}

	fn pill(&self) -> bool {
		let pill = self.el(".tv-back");
		self.app.ui.has_class(pill, "scrolled")
	}

	/// Whether the transcript ends right above the dock.
	fn at_end(&self) -> bool {
		let ui = &self.app.ui;
		let end = ui.rect_now(self.el(".sf-main")).raw().bottom();
		let top = ui.rect_now(self.el(".tv-dock")).raw().y;
		(end - top).abs() < 1.5
	}

	pub(super) fn scroll_by(&mut self, lines: i32) {
		self.app.stage.reclaim_terms(&mut self.app.session);
		let pane = self.app.session.pane_mut(self.pane).unwrap();
		let term = pane.term.as_mut().unwrap();
		let handle = self.app.stage.grid_handle(self.pane).unwrap();
		handle.with_grid(&mut self.app.ui, |grid, ui| grid.scroll_by(ui, term, lines));
		self.frame();
	}

	fn released(&self) {
		assert!(!self.follows(), "what opened runs past the bottom");
		assert!(self.pill(), "the pill offers the way back");
	}
}

#[test]
fn opening_a_tall_section_at_the_end_keeps_its_head_in_place() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	chat.released();
}

#[test]
fn output_after_a_tall_section_opened_leaves_the_view_until_it_goes_back() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	let y = chat.y(SECTION);
	chat.say("more", 10);
	chat.stays(SECTION, y, 300.0);
	chat.released();

	// Scrolling back to the end follows again.
	chat.scroll_by(-10_000);
	assert!(chat.follows() && chat.at_end() && !chat.pill());
	chat.say("later", 10);
	chat.play(300.0);
	assert!(chat.at_end(), "it follows what comes next");
}

#[test]
fn the_pill_and_sending_follow_again_after_a_section_opened() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	chat.press(".tv-back");
	chat.play(SETTLED_MS);
	assert!(chat.follows() && chat.at_end(), "the pill goes back to the end");

	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	chat.input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	chat.play(300.0);
	assert!(chat.follows() && chat.at_end(), "sending goes back to the end");
}

#[test]
fn output_while_a_section_opens_neither_moves_nor_follows() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	let y = chat.y(SECTION);
	chat.press(SECTION);
	for n in 0..20 {
		chat.say(&format!("s{n}-"), 1);
		chat.stays(SECTION, y, 16.0);
	}
	chat.stays(SECTION, y, SETTLED_MS);
	chat.released();
}

#[test]
fn a_section_that_fits_opens_in_place_and_the_view_follows_again() {
	// Short of a screen, the end stays in view however the section opens.
	let mut chat = Chat::new(3, vec![card(4, true)]);
	chat.press_in_place(SECTION);
	assert!(chat.follows() && !chat.pill());
	chat.say("more", 60);
	chat.play(300.0);
	assert!(chat.at_end(), "it follows what comes next");
}

#[test]
fn a_fresh_chat_shorter_than_its_pane_opens_a_tall_section_in_place() {
	let mut chat = Chat::new(2, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	chat.released();
}

#[test]
fn closing_a_section_at_the_end_keeps_following() {
	let mut chat = Chat::new(60, vec![card(80, false)]);
	// Its last lines show, its head is far above: the key closes it.
	let head = chat.el(SECTION);
	chat.app.ui.click(head);
	deliver(&mut chat.app);
	chat.play(SETTLED_MS);
	assert!(chat.follows() && chat.at_end() && !chat.pill());
}

#[test]
fn closing_an_opened_section_follows_again_once_the_end_shows() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.press_in_place(SECTION);
	chat.released();
	chat.press_in_place(SECTION);
	assert!(chat.follows() && chat.at_end() && !chat.pill());
}

#[test]
fn closing_a_section_scrolled_back_keeps_its_head_while_content_follows() {
	let mut nodes = vec![card(80, true)];
	nodes.extend(lines("below", 60));
	let mut chat = Chat::new(60, nodes);
	let drawn = |chat: &Chat| {
		let found = chat.app.ui.query_all(SECTION).unwrap();
		found.first().is_some_and(|_| chat.y(SECTION) > 200.0)
	};
	while !drawn(&chat) {
		chat.scroll_by(5);
	}
	assert!(!chat.follows());
	chat.press_in_place(SECTION);
	chat.press_in_place(SECTION);
	assert!(!chat.follows(), "the lines below still run past the bottom");
}

#[test]
fn a_section_its_program_opens_leaves_the_view_at_the_end() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.ops(&json!([["set", "sec", {"collapsed": false}]]));
	chat.play(SETTLED_MS);
	assert!(chat.follows() && chat.at_end() && !chat.pill());
}

#[test]
fn find_opens_a_section_to_its_match_and_not_in_place() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	chat.app.stage.reclaim_terms(&mut chat.app.session);
	crate::view::find::open(&mut chat.app);
	crate::view::find::set_query(&mut chat.app, "body line 70");
	chat.app.render();
	chat.play(SETTLED_MS);
	let y = chat.y(".sf-find-mark");
	let dock = chat.y(".tv-dock");
	assert!((0.0..dock).contains(&y), "the match at {y} shows above the dock at {dock}");
}

#[test]
fn a_work_run_opens_in_place() {
	let tool = |i: usize| {
		json!({"id": format!("t{i}"), "k": "tool", "p": {"role": "omp.tool.bash",
			"title": format!("Step {i}"), "status": "done"}})
	};
	let mut nodes: Vec<Value> = vec![json!({"id": "q", "k": "md", "p": {"text": "Why?"}})];
	nodes.extend((0..60).map(tool));
	nodes.push(json!({"id": "a", "k": "md", "p": {"text": "Because."}}));
	let mut chat = Chat::new(60, nodes);
	chat.press_in_place(".sf-work-head");
	chat.released();
}

#[test]
fn a_tool_preview_shows_all_in_place() {
	let text = (0..90).map(|i| format!("row {i}\n")).collect::<String>();
	let mut chat = Chat::new(60, vec![json!({"id": "t", "k": "tool", "p": {
		"role": "omp.tool.bash", "title": "Bash", "status": "done",
		"collapsible": true, "collapsed": true, "preview": {"lines": 3},
	}, "c": [{"id": "out", "k": "text", "p": {"text": text}}]})]);
	let head = "[data-id='t'] .sf-tool-head";
	let y = chat.y(head);
	chat.press("[data-id='t'] .sf-tool-more");
	chat.stays(head, y, SETTLED_MS);
	chat.released();
}

#[test]
fn a_section_opened_right_before_its_tab_hides_settles_when_it_shows() {
	let mut chat = Chat::new(60, vec![card(80, true)]);
	let y = chat.y(SECTION);
	chat.press(SECTION);
	chat.app.stage.reclaim_terms(&mut chat.app.session);
	chat.app.session.new_tab();
	chat.app.render();
	chat.play(300.0);
	chat.app.stage.reclaim_terms(&mut chat.app.session);
	chat.app.session.select_tab(0);
	chat.app.render();
	chat.play(SETTLED_MS);
	let at = chat.y(SECTION);
	assert!((at - y).abs() <= 1.0, "the head was at {y} and is at {at}");
	chat.released();
}

#[test]
fn an_empty_chat_with_its_dock_in_the_middle_shows_the_head_of_what_opens() {
	let mut welcome = card(80, true);
	welcome["p"]["role"] = json!("omp.welcome");
	let mut chat = Chat::new(0, vec![welcome]);
	assert!(chat.app.ui.has_class(chat.el(".sf-slot"), "open"), "the dock sits over its slot");
	let y = chat.y(SECTION);
	chat.press(SECTION);
	// The card is centered: growing, it takes the room above its head, and
	// the view starts at its top.
	let end = chat.now + SETTLED_MS;
	while chat.now < end {
		chat.frame();
		let at = chat.y(SECTION);
		assert!((0.0..=y).contains(&at), "the head was at {y} and is at {at}");
	}
	chat.released();
	chat.press(SECTION);
	chat.play(SETTLED_MS);
	assert!((chat.y(SECTION) - y).abs() <= 1.0);
	assert!(chat.follows() && !chat.pill());
}

#[test]
fn a_trace_line_eases_open_in_place() {
	let mut chat = Chat::new(60, vec![json!({"id": "t", "k": "trace", "p": {"lines": [
		{"id": "l1", "icon": "terminal", "title": "Ran", "target": "git log", "status": "done"},
	]}, "c": [{"id": "out", "k": "col", "p": {"key": "l1"}, "c": lines("out", 80)}]})]);
	chat.press_in_place(".sf-trace-row");
	chat.released();
}

#[test]
fn a_step_of_a_thought_eases_open_in_place() {
	let long = "A long line of reasoning that goes on. ".repeat(400);
	let text = format!("**Reading the module**\n\n{long}\n\n**Writing the module**\n\nDone.");
	let mut chat = Chat::new(60, vec![json!({"id": "th", "k": "section", "p": {
		"role": "omp.thinking", "head": "Thought for 4s", "collapsible": true, "collapsed": false,
	}, "c": [{"id": "reason", "k": "md", "p": {"text": text}}]})]);
	// On its own, not a line of the work run.
	chat.app.session.settings.surface_fold_work = false;
	chat.app.render();
	chat.play(SETTLED_MS);
	// Its head is far above: folded from the keyboard first.
	let head = chat.el(".sf-step-head");
	chat.app.ui.click(head);
	deliver(&mut chat.app);
	chat.play(SETTLED_MS);
	assert!(chat.follows());
	chat.press_in_place(".sf-step-head");
	chat.released();
}

#[test]
fn a_long_code_block_expands_in_place() {
	let text = (0..90)
		.map(|i| format!("let x{i} = {i};\n"))
		.collect::<String>();
	let mut chat = Chat::new(60, vec![json!({"id": "c", "k": "code", "p": {
		"lang": "rust", "text": text, "preview": {"lines": 5},
	}})]);
	let y = chat.y("[data-id='c']");
	chat.press("[data-id='c'] .sf-code-more");
	chat.stays("[data-id='c']", y, SETTLED_MS);
	chat.released();
}

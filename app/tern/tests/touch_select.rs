//! Which controls a finger reaches and who receives the next keystroke.
//! A terminal selection stays put with the keyboard down; a text field
//! keeps its input through a scope change and a keyboard resize.
//!
//! Replay marked output from the top row so the finger lands on the same
//! text regardless of the machine's shell, prompt and startup notices.

use serde_json::json;
use stencil_harness::{Session, Viewport};
use stencil_image::{Format, Limits, decode};
use stencil_math::{Rect, Vec2};
use stencil_ui::{
	InputEvent, Modifiers, Pointer, PointerButton, PointerType, Tag,
	color::{Rgb8, Rgba},
	css::{Keyword, Property},
};
use stencil_window::{Doc, Json};
use tern::{session, settings::Settings, view::Tern};

use crate::checkout;

/// Runs control line `line`; panics on an error.
fn run(session: &mut Session<Tern>, line: &str) -> Option<Json> {
	let (result, _) = session.control(line);
	result.unwrap_or_else(|e| panic!("{line}: {e}"))
}

/// Feed a completed command's output without waiting for a shell prompt or
/// a directory refresh. OSC 133 keeps the block boundaries selectable.
fn output(dir: &tempfile::TempDir, text: &str) -> String {
	let path = dir.path().join("output.txt");
	let block = format!("\\e[2J\\e[H\\e]133;C\\a{text}\\e]133;D;0\\a");
	std::fs::write(&path, block).expect("write terminal output");
	format!("feed {:?}", path.to_str().expect("test path"))
}

/// A menu mounted above the visible grid can exist without being tappable.
fn assert_tappable(session: &mut Session<Tern>, selector: &str) {
	let ui = &session.app().ui;
	let buttons = ui.query_all(selector).expect("selector");
	let &[button] = buttons.as_slice() else {
		panic!("expected one {selector}, got {}", buttons.len());
	};
	let at = ui.rect_now(button).raw().center();
	assert!(
		ui.hit_test(at.x, at.y)
			.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == button)),
		"{selector} is not tappable at {at:?}"
	);
}

#[test]
fn a_long_press_selection_in_a_phone_terminal_keeps_the_keyboard_down() {
	let dir = tempfile::tempdir().expect("fixtures and shots");
	let args = vec![String::from("--dir"), checkout::crate_dir().display().to_string()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 3.0 };
	session
		.open("touch-select", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	// The finger holds `error` on the top row, off the path link below.
	let feed = output(
		&dir,
		"error[E0425]: cannot find value `total` in this scope\n --> src/main.rs:12:5\n",
	);
	for line in [
		"phone",
		"home-indicator 34",
		&feed,
		r#"expect "error[E0425]""#,
		"wait 300",
		"touch down 1 40 70",
		"wait 600",
		"touch up 1 40 70",
		"wait 300",
	] {
		run(&mut session, line);
	}
	assert!(session.app().ui.query_all(".ph-typing").unwrap().is_empty(), "the keyboard stays down");
	assert_tappable(&mut session, ".ts-block");
}

#[test]
fn panning_away_from_the_handles_keeps_the_terminal_selection() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	run(&mut session, &output(&dir, &"word\n".repeat(80)));
	for line in [
		"wait 300",
		"touch down 1 20 420",
		"wait 600",
		"touch up 1 20 420",
		"wait 300",
		"touch down 2 255 495",
		"touch move 2 255 595 steps 8",
		"touch up 2 255 595",
	] {
		run(&mut session, line);
	}
	let pane = session.app().session.focused().unwrap();
	let screen = pane.term.as_ref().unwrap().screen();
	assert!(screen.display_offset() > 0, "the pan scrolls into history");
	assert_eq!(screen.selection_text().as_deref(), Some("word"));
}

fn numbered_lines(prefix: &str, count: usize) -> impl Iterator<Item = Json> {
	(0..count)
		.map(move |i| json!({"id": format!("{prefix}{i}"), "k": "text", "p": {"text": format!("{prefix} line {i}")}}))
}

const FINGER: Pointer =
	Pointer { kind: PointerType::Touch, id: 1, pressure: 0.5, ..Pointer::MOUSE };

struct SelectionChat {
	app: Tern,
	now: f64,
}

impl SelectionChat {
	fn new(lines: Vec<Json>) -> Self {
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(session::Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let open = json!({"id": "s:1", "mode": "inline", "chat": true});
		let frame = json!({"sf": "s:1", "s": 1, "ops": [
			["add", "main", "s:1", null, {"id": "main", "k": "col", "c": lines}],
			["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": [
				{"id": "ed", "k": "editor", "p": {"text": "composer sentinel"}}
			]}]
		]});
		let pane = app.session.focus_id().unwrap();
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		term
			.screen_mut()
			.feed(format!("\x1b_tsp;o;{open}\x1b\\\x1b_tsp;f;{frame}\x1b\\").as_bytes());
		app.render();
		let mut chat = Self { app, now: 0.0 };
		chat.play(1200.0);
		chat
	}

	fn play(&mut self, ms: f64) {
		let until = self.now + ms;
		while self.now < until {
			self.now += 16.0;
			Doc::tick(&mut self.app, self.now);
			stencil_window::update(&mut self.app, self.now);
		}
	}

	fn scroll(&mut self, lines: i32) {
		let app = &mut self.app;
		app.render();
		let pane = app.session.focus_id().unwrap();
		let term = app.session.pane_mut(pane).unwrap().term.as_mut().unwrap();
		let grid = app.stage.grid_handle(pane).unwrap();
		grid.with_grid(&mut app.ui, |grid, ui| grid.scroll_by(ui, term, lines));
		self.play(16.0);
	}

	fn rect(&self, selector: &str) -> Rect {
		let ui = &self.app.ui;
		ui.rect_now(ui.query_all(selector).unwrap()[0]).raw()
	}

	fn word(&self, selector: &str, from: f32, to: f32) -> Vec2 {
		let ui = &self.app.ui;
		let line = ui
			.query_all(selector)
			.unwrap()
			.into_iter()
			.map(|n| ui.rect_now(n).raw())
			.find(|r| r.center().y > from && r.center().y < to)
			.expect("a line of text in view");
		Vec2::new(line.x + 12.0, line.center().y)
	}

	fn down(&mut self, p: Vec2, pointer: Pointer) {
		Doc::ui(&mut self.app).handle_input(InputEvent::PointerDown {
			x: p.x,
			y: p.y,
			button: PointerButton::Primary,
			clicks: 1,
			pointer,
			mods: Modifiers::default(),
		});
	}

	fn hold(&mut self, p: Vec2) {
		self.down(p, FINGER);
		self.play(600.0);
		assert_eq!(self.selected(), "reply", "the long press selects a word");
	}

	fn move_to(&mut self, p: Vec2, pointer: Pointer) {
		Doc::ui(&mut self.app).handle_input(InputEvent::PointerMove {
			x: p.x,
			y: p.y,
			pointer,
			mods: Modifiers::default(),
		});
	}

	fn up(&mut self, p: Vec2, pointer: Pointer) {
		Doc::ui(&mut self.app).handle_input(InputEvent::PointerUp {
			x: p.x,
			y: p.y,
			button: PointerButton::Primary,
			pointer,
			mods: Modifiers::default(),
		});
	}

	fn selected(&self) -> String {
		stencil_ui::input::selection_text(&self.app.ui)
	}
}

enum ChatEdge {
	Top,
	Bottom,
}

fn finger_drag_at_chat_edge(edge: ChatEdge) {
	let mut chat = SelectionChat::new(numbered_lines("reply", 300).collect());
	chat.scroll(130);
	chat.play(300.0);
	let top = chat.rect(".tv-rows").y;
	let bottom = chat.rect(".tv-dock").y;
	let word = chat.word("[data-id^='reply']", f32::midpoint(top, bottom), bottom - 44.0);
	chat.hold(word);
	let (inside, outside, direction) = match edge {
		ChatEdge::Top => (top + 4.0, top - 12.0, 1.0),
		ChatEdge::Bottom => (bottom - 4.0, bottom + 12.0, -1.0),
	};
	for y in [inside, outside] {
		chat.move_to(Vec2::new(word.x, y), FINGER);
		let shown = chat.selected();
		let at = chat.rect(".sf-main").y;
		chat.play(500.0);
		let now = chat.rect(".sf-main").y;
		assert!((now - at) * direction > 0.0, "holding at y={y} should scroll");
		let held = chat.selected();
		assert!(held.len() > shown.len(), "selection extends into the text scrolled in");
		assert!(held.lines().all(|line| line.starts_with("reply")), "{held:?}");
		match edge {
			ChatEdge::Top => assert_eq!(held.lines().next_back(), shown.lines().next_back()),
			ChatEdge::Bottom => assert_eq!(held.lines().next(), shown.lines().next()),
		}
	}

	chat.move_to(word, FINGER);
	let at = chat.rect(".sf-main").y;
	chat.play(500.0);
	assert_eq!(chat.rect(".sf-main").y, at, "leaving the edge stops the scroll");

	let p = Vec2::new(word.x, outside);
	chat.move_to(p, FINGER);
	chat.play(96.0);
	chat.up(p, FINGER);
	let at = chat.rect(".sf-main").y;
	let selected = chat.selected();
	chat.play(500.0);
	assert_eq!(chat.rect(".sf-main").y, at, "lifting the finger stops the scroll");
	assert_eq!(chat.selected(), selected);
}

#[test]
fn a_finger_held_inside_the_top_edge_scrolls_the_chat_back() {
	finger_drag_at_chat_edge(ChatEdge::Top);
}

#[test]
fn a_finger_held_inside_the_bottom_edge_scrolls_the_chat_on() {
	finger_drag_at_chat_edge(ChatEdge::Bottom);
}

#[test]
fn a_finger_must_move_before_a_chat_selection_scrolls() {
	let mut chat = SelectionChat::new(numbered_lines("reply", 300).collect());
	chat.scroll(130);
	chat.play(300.0);
	let bottom = chat.rect(".tv-dock").y;
	let word = chat.word("[data-id^='reply']", bottom - 43.0, bottom - 2.0);
	let at = chat.rect(".sf-main").y;
	chat.hold(word);
	assert_eq!(chat.rect(".sf-main").y, at, "a resting long press does not scroll");
	chat.move_to(word + Vec2::new(4.0, 0.0), FINGER);
	chat.play(500.0);
	assert_eq!(chat.rect(".sf-main").y, at, "a nudge does not scroll");
	chat.move_to(word + Vec2::new(24.0, 0.0), FINGER);
	chat.play(400.0);
	assert!(chat.rect(".sf-main").y < at, "a drag arms scrolling");
}

#[test]
fn a_mouse_selection_still_scrolls_only_outside_the_chat_edge() {
	let mut chat = SelectionChat::new(numbered_lines("reply", 300).collect());
	chat.scroll(130);
	chat.play(300.0);
	let bottom = chat.rect(".tv-dock").y;
	let word = chat.word("[data-id^='reply']", bottom - 200.0, bottom - 80.0);
	chat.down(word, Pointer::MOUSE);
	chat.move_to(Vec2::new(word.x, bottom - 4.0), Pointer::MOUSE);
	let at = chat.rect(".sf-main").y;
	chat.play(300.0);
	assert_eq!(chat.rect(".sf-main").y, at);
	chat.move_to(Vec2::new(word.x, bottom + 12.0), Pointer::MOUSE);
	let shown = chat.selected();
	chat.play(400.0);
	assert!(chat.rect(".sf-main").y < at);
	assert!(chat.selected().len() > shown.len());
}

const SELECTION_BOX: &str = "[data-id='box'] > .sf-scroll-view";

fn chat_with_selection_box(rows: usize, n: usize, offset: f32) -> SelectionChat {
	let mut lines: Vec<Json> = numbered_lines("above", 100).collect();
	lines.push(json!({"id": "box", "k": "scroll",
		"p": {"max": {"h": format!("{rows}lines")}},
		"c": numbered_lines("inside", n).collect::<Vec<_>>()}));
	lines.extend(numbered_lines("below", 40));
	let mut chat = SelectionChat::new(lines);
	for _ in 0..180 {
		chat.scroll(1);
		chat.play(32.0);
		let ui = &chat.app.ui;
		if let Some(&node) = ui.query_all(SELECTION_BOX).unwrap().first()
			&& ui.rect_now(node).raw().bottom() >= chat.rect(".tv-dock").y + offset
		{
			return chat;
		}
	}
	panic!("scroll box did not reach the chat edge");
}

#[test]
fn a_finger_selection_scrolls_an_inner_box_before_the_chat() {
	let mut chat = chat_with_selection_box(6, 18, -30.0);
	let rect = chat.rect(SELECTION_BOX);
	let bottom = chat.rect(".tv-dock").y;
	let word = chat.word("[data-id^='inside']", rect.y, rect.bottom() - 30.0);
	chat.down(word, FINGER);
	chat.play(600.0);
	assert_eq!(chat.selected(), "inside");
	chat.move_to(Vec2::new(word.x, rect.bottom().min(bottom) - 4.0), FINGER);
	let scroll = |chat: &SelectionChat| {
		let ui = &chat.app.ui;
		let node = ui.query_all(SELECTION_BOX).unwrap()[0];
		(ui.node(node).scroll[1], ui.max_scroll(node)[1])
	};
	chat.play(96.0);
	assert!(scroll(&chat).0 > 0.0, "the inner box takes the drag");
	assert_eq!(chat.rect(SELECTION_BOX).y, rect.y, "the chat waits");
	chat.play(2200.0);
	let (at, max) = scroll(&chat);
	assert_eq!(at, max);
	assert!(chat.rect(SELECTION_BOX).y < rect.y, "then the chat scrolls");
}

#[test]
fn a_finger_selection_scrolls_the_chat_to_reach_a_clipped_inner_edge() {
	let mut chat = chat_with_selection_box(30, 60, 75.0);
	let rect = chat.rect(SELECTION_BOX);
	let bottom = chat.rect(".tv-dock").y;
	let word = chat.word("[data-id^='inside']", rect.y, bottom - 50.0);
	chat.down(word, FINGER);
	chat.play(600.0);
	assert_eq!(chat.selected(), "inside");
	chat.move_to(Vec2::new(word.x, bottom - 4.0), FINGER);
	chat.play(500.0);
	let ui = &chat.app.ui;
	let node = ui.query_all(SELECTION_BOX).unwrap()[0];
	assert!(ui.rect_now(node).raw().y < rect.y, "the chat brings the box edge into reach");
	assert!(ui.node(node).scroll[1] > 0.0, "then the box scrolls");
}

#[test]
fn a_tablet_long_press_selects_shell_output_in_the_desktop_layout() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 1180.0, height: 820.0, scale: 2.0 };
	session
		.open("tablet-select", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	let feed = output(&dir, &"selectable output\n".repeat(10));
	for line in [
		"phone",
		"layout tiles",
		&feed,
		r#"expect "selectable output""#,
		"wait 300",
		"touch down 1 50 120",
		"wait 600",
		"touch up 1 50 120",
		"wait 300",
	] {
		run(&mut session, line);
	}
	assert_tappable(&mut session, ".ts-copy");
}

fn phone(dir: &tempfile::TempDir) -> Session<Tern> {
	phone_in(dir, dir.path())
}

/// A phone whose shell starts in `folder`, which a file page's Back names.
fn phone_in(dir: &tempfile::TempDir, folder: &std::path::Path) -> Session<Tern> {
	let args = vec![String::from("--dir"), folder.to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 844.0, scale: 3.0 };
	session
		.open("phone-input", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "phone");
	run(&mut session, "ready");
	session
}

fn tap(session: &mut Session<Tern>, selector: &str) {
	let ui = &session.app().ui;
	let node = ui.query_all(selector).unwrap()[0];
	let at = ui.rect_now(node).raw().center();
	tap_at(session, at.x, at.y);
}

fn tap_at(session: &mut Session<Tern>, x: f32, y: f32) {
	run(session, &format!("touch tap 1 {x} {y}"));
	run(session, "wait 300");
}

#[test]
fn a_phone_chat_can_return_from_less_than_a_screen_back_and_follow_output() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	let play = "surface-play \"goldens/fixtures/omp-scrollback.jsonl\"";
	run(&mut session, &format!("{play} until s:1#134"));
	let at_end = |s: &mut Session<Tern>| s.app().ui.query_all(".tv.scrolled").unwrap().is_empty();
	assert!(at_end(&mut session));
	run(&mut session, "scroll 10");
	run(&mut session, "wait 500");
	assert!(!at_end(&mut session));
	assert_tappable(&mut session, ".tv-back");
	tap(&mut session, ".tv-back");
	run(&mut session, &format!("{play} from s:1#134 until s:1#138"));
	run(&mut session, "wait 800");
	assert!(at_end(&mut session), "the tap reached the live end");
	run(&mut session, &format!("{play} from s:1#138 until s:1#141"));
	assert!(at_end(&mut session), "the view followed the reply");
}

/// The button leaves where it stood instead of dropping onto the composer
/// while still visible, and once gone takes no taps.
#[test]
fn a_phone_chats_latest_button_fades_out_above_the_composer() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = scrolled_back(&dir);
	let rect = |s: &mut Session<Tern>, selector: &str| {
		let ui = &s.app().ui;
		ui.rect_now(ui.query_all(selector).unwrap()[0]).raw()
	};
	let opacity = |s: &mut Session<Tern>| {
		let ui = &s.app().ui;
		let button = ui.query_all(".tv-back").unwrap()[0];
		let style = &ui.node(button).style().computed;
		style.number(Property::Opacity).unwrap_or(1.0)
	};
	let button = rect(&mut session, ".tv-back");
	let dock = rect(&mut session, ".tv-dock");
	assert!(dock.h > 40.0 && button.bottom() <= dock.y, "shown above the composer");
	let at = button.center();
	run(&mut session, &format!("touch tap 1 {} {}", at.x, at.y));
	let left = (0..200).any(|_| {
		run(&mut session, "wait 8");
		session
			.app()
			.ui
			.query_all(".tv-back.scrolled")
			.unwrap()
			.is_empty()
	});
	assert!(left, "the tap reached the live end");
	assert!(opacity(&mut session) > 0.5, "it fades instead of vanishing");
	for _ in 0..12 {
		assert_eq!(rect(&mut session, ".tv-back"), button, "it fades where it stood");
		run(&mut session, "wait 16");
	}
	assert!(opacity(&mut session) < 0.01, "it is gone");
	let ui = &session.app().ui;
	let hit = ui.hit_test(at.x, at.y).expect("the transcript");
	assert!(ui.closest(hit, ".tv-back").is_none(), "nothing unseen takes the tap");
}

/// A phone chat scrolled back, so its button to the newest message shows.
fn scrolled_back(dir: &tempfile::TempDir) -> Session<Tern> {
	let mut session = phone(dir);
	run(&mut session, "surface-play \"goldens/fixtures/omp-scrollback.jsonl\" until s:1#134");
	run(&mut session, "scroll 10");
	run(&mut session, "wait 500");
	session
}

/// The button's face and its arrow's ink, as drawn while content of `color`
/// fills the transcript behind it.
fn latest_over(session: &mut Session<Tern>, color: Rgba) -> (Rgb8, Rgb8) {
	let ui = &mut session.app().ui;
	let button = ui.query_all(".tv-back.scrolled").unwrap()[0];
	let view = ui.parent(button).expect("the chat's view");
	let content = ui.create(Tag::Div);
	ui.style(content)
		.set(Property::Position, Keyword::Absolute)
		.set(Property::Left, 0.0)
		.set(Property::Top, 0.0)
		.text(Property::Width, "100%")
		.text(Property::Height, "100%")
		.set(Property::ZIndex, 3)
		.set(Property::BackgroundColor, color);
	ui.append(view, content);
	let shot = run(session, "shot latest").expect("shot replies");
	let png = std::fs::read(shot["png"].as_str().expect("png path")).expect("the shot");
	let image = decode(Format::Png, &png, Limits::NONE).expect("a PNG");
	let ui = &mut session.app().ui;
	let icon = ui.query_all(".tv-back.scrolled .ico").unwrap()[0];
	let at = ui.rect_now(icon).raw();
	ui.remove(content);
	let px = |v: f32| (v * 3.0).round() as u32;
	// The arrow leaves the corners of its box to the face.
	let face = image.pixel(px(at.x), px(at.y)).rgb();
	let ink = (px(at.y)..px(at.bottom()))
		.flat_map(|y| (px(at.x)..px(at.right())).map(move |x| (x, y)))
		.map(|(x, y)| image.pixel(x, y).rgb())
		.max_by(|a, b| a.contrast(face).total_cmp(&b.contrast(face)))
		.expect("the arrow's box");
	(face, ink)
}

/// The arrow reads on its face over a dark screenshot in a light theme and
/// over a light one in a dark theme.
#[test]
fn a_phone_chats_latest_arrow_reads_over_content_of_the_other_tone() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = scrolled_back(&dir);
	for (appearance, content) in [("light", Rgba::BLACK), ("dark", Rgba::WHITE)] {
		run(&mut session, &format!("appearance {appearance}"));
		for increased in ["off", "on"] {
			run(&mut session, &format!("increase-contrast {increased}"));
			let (face, ink) = latest_over(&mut session, content);
			let contrast = ink.contrast(face);
			assert!(
				contrast >= 3.0,
				"{appearance}, increased contrast {increased}: {ink:?} on {face:?} is {contrast:.2}:1"
			);
		}
	}
}

/// "Latest" on a phone is the arrow alone, named for a screen reader. Beside it
/// the words of a "Worked for" row and of a step stay in sight, and the row
/// opens from everywhere outside the button's own target.
#[test]
fn a_phone_chats_latest_arrow_leaves_the_rows_beside_it_open() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	run(&mut session, "size 320 568 3");
	run(&mut session, "surface-play \"goldens/fixtures/omp-scrollback.jsonl\" until s:1#134");
	let mut beside = 0;
	for _ in 0..12 {
		run(&mut session, "scroll 1");
		run(&mut session, "wait 500");
		let ui = &session.app().ui;
		let button = ui.query_all(".tv-back").unwrap()[0];
		let name = ui.attr(button, "aria-label").and_then(|v| v.text());
		assert_eq!(name.as_deref(), Some("Latest"));
		let target = ui.rect_now(button).raw();
		assert_eq!((target.w, target.h), (44.0, 44.0));
		let dashes = ui.rect_now(ui.query_all(".tv-bar").unwrap()[0]).raw();
		let dock = ui.rect_now(ui.query_all(".tv-dock").unwrap()[0]).raw();
		assert!(target.right() <= dashes.x && target.bottom() <= dock.y);
		for words in ui.query_all(".sf-work-label, .sf-work-text").unwrap() {
			let row = ui
				.closest(words, ".sf-work-head, .sf-work-line")
				.expect("a row");
			let at = ui.rect_now(row).raw();
			let y = at.center().y;
			if y <= target.y || y >= target.bottom() {
				continue;
			}
			beside += 1;
			assert!(ui.rect_now(words).raw().right() <= target.x, "its words stay in sight");
			for x in [at.x + 4.0, target.x - 2.0, target.right() + 2.0] {
				let hit = ui.hit_test(x, y).expect("a row");
				assert_eq!(ui.closest(hit, ".sf-work-head, .sf-work-line"), Some(row));
			}
		}
	}
	assert!(beside > 0, "rows passed beside the button");
}

#[test]
fn a_desktop_chat_keeps_its_own_button_back_to_the_live_screen() {
	let dir = tempfile::tempdir().expect("shots");
	let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
	let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1100.0, height: 700.0, scale: 2.0 };
	session
		.open("desktop-latest", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "ready");
	run(&mut session, "surface-play \"goldens/fixtures/omp-scrollback.jsonl\" until s:1#134");
	run(&mut session, "scroll 10");
	run(&mut session, "wait 500");
	let ui = &session.app().ui;
	let button = ui.query_all(".tv-back.scrolled").unwrap()[0];
	let name = ui.attr(button, "aria-label").and_then(|v| v.text());
	assert_eq!(name.as_deref(), Some("Back to the live screen"));
	assert_eq!(ui.rect_now(button).raw().h, 28.0);
}

fn value(session: &mut Session<Tern>, selector: &str) -> String {
	let ui = &session.app().ui;
	ui.input_value(ui.query_all(selector).unwrap()[0])
		.to_owned()
}

fn keyboard_up(session: &mut Session<Tern>) {
	run(session, "home-indicator 0");
	run(session, "size 390 470 3");
	run(session, "wait 700");
}

fn typing(session: &mut Session<Tern>) -> bool {
	let ui = &session.app().ui;
	ui.focused()
		.is_some_and(|node| ui.has_class(node, "tv-input"))
}

#[test]
fn full_width_chat_bars_clear_the_home_indicator_and_keyboard_on_phones() {
	for (style, size) in [("Spine", 13), ("Console", 13), ("Console", 10)] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = phone(&dir);
		run(&mut session, "home-indicator 34");
		run(&mut session, &format!("ui-font-size {size}"));
		run(&mut session, &format!(r#"palette "Chat style: {style}""#));
		run(&mut session, "key Enter");
		run(&mut session, r#"surface-play "goldens/fixtures/omp-chat.jsonl" until 3"#);
		run(&mut session, "wait 900");
		for folded in [true, false] {
			if !folded {
				tap(&mut session, ".sf-folded .sf-caption");
				keyboard_up(&mut session);
				assert!(typing(&mut session));
			}
			let ui = &session.app().ui;
			let rect = |sel| ui.rect_now(ui.query_all(sel).unwrap()[0]).raw();
			let bar = rect("[data-role='omp.composer.bar']");
			let foot = if folded { 844.0 - 34.0 } else { 470.0 };
			assert!(
				bar.x >= 0.0 && bar.x + bar.w <= 390.0 && bar.y + bar.h <= foot,
				"{style}: bar {bar:?} spills past the sides or foot ({foot})"
			);
			let mark = rect("[data-role='omp.composer.context'] .sf-mt-mark > svg");
			assert!(mark.y + mark.h <= bar.y, "{style}: context mark {mark:?} in bar {bar:?}");
		}
	}
}

#[test]
fn a_tap_on_interactive_console_output_keeps_the_keyboard_input_focused() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	run(&mut session, r#"surface-play "goldens/fixtures/omp-console-minimized.jsonl" until 1"#);
	run(&mut session, "wait 700");
	tap(&mut session, "[data-id='con.screen']");
	assert!(typing(&mut session));
}

/// Play through `frame` and return the command for continuing the recording.
fn play_picker(session: &mut Session<Tern>, name: &str, frame: u32) -> String {
	let play = format!(r#"surface-play "goldens/fixtures/omp-picker-{name}.jsonl""#);
	run(session, &format!("{play} until s:1#{frame}"));
	run(session, "wait 900");
	play
}

#[test]
fn a_slash_command_hands_the_keyboard_to_search_but_not_to_a_choice_list() {
	for (name, before, open, search) in [("sessions", 10, 12, true), ("copy", 69, 70, false)] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = phone(&dir);
		let play = play_picker(&mut session, name, before);
		tap(&mut session, "[data-role='omp.editor']");
		assert!(typing(&mut session), "{name}: typing the command");
		tap(&mut session, ".ph-strip .sf-item");
		assert!(typing(&mut session), "{name}: picking a suggestion");
		run(&mut session, &format!("{play} from s:1#{before} until s:1#{open}"));
		run(&mut session, "wait 700");
		assert_eq!(typing(&mut session), search, "{name}: keyboard after the command");
	}
}

#[test]
fn a_picker_opened_for_browsing_takes_typing_on_the_first_search_tap() {
	for (name, frame) in [("switch", 4), ("sessions", 12), ("models-search", 16)] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = phone(&dir);
		play_picker(&mut session, name, frame);
		assert!(!typing(&mut session), "{name}: opening alone must not summon the keyboard");
		tap(&mut session, ".pk-search");
		assert!(typing(&mut session), "{name}: the search has the keyboard");
		keyboard_up(&mut session);
		assert_tappable(&mut session, ".pk-search");
		assert!(typing(&mut session), "{name}: still typing after the keyboard rose");
		if name == "models-search" {
			tap(&mut session, ".pk-segb");
			assert!(typing(&mut session), "changing the scope keeps the keyboard");
			// Replacing the recorded query asks the program to clear its
			// search before forwarding the text, not edit the composer.
			run(&mut session, "key Meta+a");
			run(&mut session, r#"commit "opus""#);
			let state = run(&mut session, "state").unwrap();
			let events = state["focused"]["surface_events"].as_array().unwrap();
			assert!(events.iter().any(|e| e["act"] == "clear"), "{events:?}");
		}
	}
}

#[test]
fn tablet_picker_search_takes_a_tap_above_the_text() {
	for (name, frame) in [("switch", 4), ("sessions", 12)] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = phone(&dir);
		run(&mut session, "size 1024 768 2");
		run(&mut session, "layout tiles");
		play_picker(&mut session, name, frame);
		let ui = &session.app().ui;
		let field = ui.query_all(".pk-search").unwrap()[0];
		let at = ui.rect_now(field).raw().center();
		run(&mut session, &format!("touch tap 1 {} {}", at.x, at.y - 20.0));
		assert!(typing(&mut session), "{name}: the top of the search row types");
	}
}

#[test]
fn a_tap_below_the_tablet_grip_reaches_the_terminal() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	run(&mut session, "size 1280 800 2");
	run(&mut session, "layout rail");
	run(&mut session, "wait 500");
	let ui = &session.app().ui;
	let grip = ui.rect_now(ui.query_all(".tn-grip").unwrap()[0]).raw();
	tap_at(&mut session, grip.center().x, grip.bottom() + 16.0);
	assert!(typing(&mut session), "the drag target stole a tap on the terminal");
	tap(&mut session, ".tn-grip");
	assert_eq!(run(&mut session, "state").unwrap()["menu"], true);
}

/// The touch layouts: the phone shell, a phone on its side and a tablet, both
/// of which keep the desktop's layout.
const LAYOUTS: [(&str, &str, bool); 3] = [
	("phone", "size 390 844 3", true),
	("phone on its side", "size 844 390 3", false),
	("tablet", "size 1180 820 2", false),
];

/// A touch client in the layout `size` gives it.
fn touch_layout(dir: &tempfile::TempDir, size: &str, shell: bool) -> Session<Tern> {
	let mut session = phone(dir);
	run(&mut session, size);
	run(&mut session, "wait 500");
	let ui = &session.app().ui;
	assert_eq!(ui.has_class(ui.root(), "tn-phone"), shell, "{size}: the phone shell");
	session
}

/// Fills the pane with a chat, or a terminal's output, that overflows it.
fn overflow(session: &mut Session<Tern>, dir: &tempfile::TempDir, chat: bool) {
	if chat {
		run(session, r#"surface-play "goldens/fixtures/omp-scrollback.jsonl" until s:1#141"#);
	} else {
		run(session, &output(dir, &"scrollback\n".repeat(200)));
		run(session, r#"expect "scrollback""#);
	}
	run(session, "wait 900");
}

/// Where a finger reaches the pane's scrollbar, near its outer edge: scrolled
/// first, since it may take touches only while it shows.
fn scrollbar(session: &mut Session<Tern>) -> (f32, f32) {
	run(session, "scroll 3");
	run(session, "wait 100");
	let ui = &session.app().ui;
	let bar = ui.query_all(".tv-bar.has").unwrap()[0];
	let r = ui.rect_now(bar).raw();
	let (x, y) = (r.right() - 4.0, r.center().y);
	let hit = ui.hit_test(x, y).expect("the scrollbar");
	assert_eq!(ui.closest(hit, ".tv-bar"), Some(bar), "the scrollbar takes the touch");
	(x, y)
}

/// Presses the scrollbar (`tap`, `hold` or `drag`) and checks that typing is
/// `on` or off as the finger lands, before it lifts and after.
fn press_scrollbar(session: &mut Session<Tern>, layout: &str, press: &str, on: bool) {
	let check = |session: &mut Session<Tern>, when: &str| {
		assert_eq!(
			(typing(session), engaged(session)),
			(on, on),
			"{layout}: a {press} on the scrollbar, {when}: (field focused, typing)"
		);
	};
	let (x, mut y) = scrollbar(session);
	run(session, &format!("touch down 1 {x} {y}"));
	check(session, "landed");
	match press {
		"hold" => drop(run(session, "wait 700")),
		"drag" => {
			y -= 60.0;
			run(session, &format!("touch move 1 {x} {y} steps 6"));
		},
		_ => {},
	}
	check(session, "before it lifts");
	run(session, &format!("touch up 1 {x} {y}"));
	run(session, "wait 300");
	check(session, "lifted");
}

fn engaged(session: &mut Session<Tern>) -> bool {
	run(session, "state").unwrap()["softkeys"]["typing"] == true
}

#[test]
fn a_chats_scrollbar_never_raises_the_keyboard_and_its_composer_does() {
	for (layout, size, shell) in LAYOUTS {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = touch_layout(&dir, size, shell);
		overflow(&mut session, &dir, true);
		press_scrollbar(&mut session, layout, "drag", false);
		press_scrollbar(&mut session, layout, "hold", false);
		tap(&mut session, "[data-role='omp.editor']");
		assert!(typing(&mut session) && engaged(&mut session), "{layout}: the composer types");
		let (x, y) = scrollbar(&mut session);
		run(&mut session, &format!("touch down 1 {x} {y}"));
		assert!(typing(&mut session), "{layout}: the field stays while the finger is down");
		// Held, the finger grabs the rail; the keyboard going down under its
		// drag would resize the track and jump to another turn.
		run(&mut session, "wait 400");
		run(&mut session, &format!("touch move 1 {x} {} steps 6", y - 60.0));
		assert!(
			typing(&mut session) && engaged(&mut session),
			"{layout}: the keyboard stays up until the drag lifts"
		);
		run(&mut session, &format!("touch up 1 {x} {}", y - 60.0));
		run(&mut session, "wait 300");
		assert!(
			!typing(&mut session) && !engaged(&mut session),
			"{layout}: the keyboard goes down as the finger lifts"
		);
		press_scrollbar(&mut session, layout, "tap", false);
	}
}

/// Where a finger reaches a message of the chat, clear of its scrollbar.
fn transcript(session: &mut Session<Tern>) -> (f32, f32) {
	let ui = &session.app().ui;
	let pane = ui.rect_now(ui.query_all(".tv").unwrap()[0]).raw();
	let x = pane.center().x;
	let y = (0..40)
		.map(|step| (step as f32).mul_add(4.0, pane.y + 60.0))
		.find(|&y| {
			ui.hit_test(x, y)
				.is_some_and(|hit| ui.closest(hit, ".tv-block").is_some())
		})
		.expect("a message on screen");
	(x, y)
}

/// The message of the chat at (`x`, `y`).
fn message_at(session: &mut Session<Tern>, x: f32, y: f32) -> stencil_ui::NodeId {
	let ui = &session.app().ui;
	let hit = ui.hit_test(x, y).expect("the chat");
	ui.closest(hit, ".tv-block").expect("a message")
}

/// Where `node`'s top edge is on screen.
fn top(session: &mut Session<Tern>, node: stencil_ui::NodeId) -> f32 {
	session.app().ui.rect_now(node).raw().y
}

#[test]
fn a_chat_scrolls_under_the_keyboard_and_a_tap_on_it_puts_it_away() {
	for (layout, size, shell) in LAYOUTS {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = touch_layout(&dir, size, shell);
		overflow(&mut session, &dir, true);
		tap(&mut session, "[data-role='omp.editor']");
		if shell {
			keyboard_up(&mut session);
		}
		assert!(typing(&mut session) && engaged(&mut session), "{layout}: the composer types");

		let (x, y) = transcript(&mut session);
		let message = message_at(&mut session, x, y);
		let before = top(&mut session, message);
		run(&mut session, &format!("touch down 1 {x} {y}"));
		run(&mut session, &format!("touch move 1 {x} {} steps 8", y + 130.0));
		assert!(
			typing(&mut session) && engaged(&mut session),
			"{layout}: the keyboard stays while the finger scrolls"
		);
		run(&mut session, "wait 200");
		run(&mut session, &format!("touch up 1 {x} {}", y + 130.0));
		run(&mut session, "wait 300");
		assert!(
			typing(&mut session) && engaged(&mut session),
			"{layout}: the keyboard stays once the finger lifts"
		);
		assert!(
			top(&mut session, message) > before + 60.0,
			"{layout}: the message follows the finger"
		);

		let (x, y) = transcript(&mut session);
		tap_at(&mut session, x, y);
		assert!(
			!typing(&mut session) && !engaged(&mut session),
			"{layout}: a tap on the chat puts the keyboard away"
		);
		let (x, y) = transcript(&mut session);
		run(&mut session, &format!("touch down 1 {x} {y}"));
		run(&mut session, &format!("touch move 1 {x} {} steps 8", y + 60.0));
		run(&mut session, &format!("touch up 1 {x} {}", y + 60.0));
		run(&mut session, "wait 300");
		assert!(
			!typing(&mut session) && !engaged(&mut session),
			"{layout}: scrolling with the keyboard down leaves it down"
		);
	}
}

#[test]
fn a_finger_catching_a_flicked_chat_keeps_the_keyboard() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	overflow(&mut session, &dir, true);
	tap(&mut session, "[data-role='omp.editor']");
	keyboard_up(&mut session);
	let (x, y) = transcript(&mut session);
	run(&mut session, &format!("touch down 1 {x} {y}"));
	run(&mut session, &format!("touch move 1 {x} {} steps 5", y + 150.0));
	run(&mut session, &format!("touch up 1 {x} {}", y + 150.0));
	let message = message_at(&mut session, x, y);
	let lifted = top(&mut session, message);
	run(&mut session, "wait 50");
	assert!(top(&mut session, message) > lifted, "the flick coasts on");
	run(&mut session, &format!("touch tap 1 {x} {y}"));
	assert!(typing(&mut session) && engaged(&mut session), "catching the flick is no tap");
	run(&mut session, "wait 300");
	tap_at(&mut session, x, y);
	assert!(!typing(&mut session) && !engaged(&mut session), "a tap at rest puts it away");
}

#[test]
fn pulling_the_drawer_in_puts_the_keyboard_away() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	overflow(&mut session, &dir, true);
	tap(&mut session, "[data-role='omp.editor']");
	keyboard_up(&mut session);
	assert!(typing(&mut session) && engaged(&mut session));
	run(&mut session, "touch down 1 4 200");
	run(&mut session, "touch move 1 260 200 steps 8");
	run(&mut session, "touch up 1 260 200");
	run(&mut session, "wait 600");
	assert!(!typing(&mut session) && !engaged(&mut session), "the drawer takes no typing");
}

#[test]
fn a_terminals_scrollbar_neither_raises_the_keyboard_nor_puts_it_away() {
	for (layout, size, shell) in LAYOUTS {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = touch_layout(&dir, size, shell);
		overflow(&mut session, &dir, false);
		for press in ["tap", "hold", "drag"] {
			press_scrollbar(&mut session, layout, press, false);
		}
		let (x, y) = scrollbar(&mut session);
		tap_at(&mut session, x - 150.0, y);
		assert!(typing(&mut session) && engaged(&mut session), "{layout}: the cells type");
		for press in ["tap", "hold", "drag"] {
			press_scrollbar(&mut session, layout, press, true);
		}
	}
}

#[test]
fn native_surface_fields_and_program_owned_codes_receive_their_own_input() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	let path = dir.path().join("fields.jsonl");
	let open = json!({"t": 0, "dir": "out", "verb": "o", "body": {"id": "s:1", "mode": "inline"}});
	let frame = json!({"t": 1, "dir": "out", "verb": "f", "body": {"sf": "s:1", "s": 1, "ops": [
		["add", "dock", "s:1", null, {"id": "dock", "k": "col", "c": [
			{"id": "name", "k": "el", "p": {"tag": "input", "placeholder": "Name"}},
			{"id": "note", "k": "el", "p": {"tag": "textarea", "placeholder": "Notes"}},
			{"id": "locked", "k": "otp", "p": {"disabled": true}},
			{"id": "code", "k": "otp", "p": {"text": ""}},
			{"id": "done", "k": "button", "p": {"text": "Done", "actions": {"click": "finish"}}}
		]}]
	]}});
	std::fs::write(&path, format!("{open}\n{frame}\n")).unwrap();
	run(&mut session, &format!("surface-play {path:?} until 1"));
	run(&mut session, "wait 700");
	tap(&mut session, "[data-id='locked'] .sf-otp-cell:nth-child(2)");
	assert!(!typing(&mut session));
	tap(&mut session, "[data-id='code'] .sf-otp-cell:nth-child(2)");
	assert!(typing(&mut session), "the code takes program input");
	for field in ["input.sf-el", "textarea.sf-el"] {
		tap(&mut session, field);
		run(&mut session, r#"commit "local""#);
		assert_eq!(value(&mut session, field), "local", "{field} lost typing to the terminal");
	}

	// Briefly focusing the grid on press would move Done by a whole
	// accessory row and make the finger miss it on release.
	let ui = &session.app().ui;
	let done = ui.query_all("[data-id='done']").unwrap()[0];
	let at = ui.rect_now(done).raw().center();
	run(&mut session, &format!("touch down 1 {} {}", at.x, at.y));
	run(&mut session, "wait 100");
	assert!(!typing(&mut session));
	run(&mut session, &format!("touch up 1 {} {}", at.x, at.y));
	run(&mut session, "wait 300");
	let state = run(&mut session, "state").unwrap();
	let events = state["focused"]["surface_events"].as_array().unwrap();
	assert!(events.iter().any(|e| e["act"] == "finish"), "{events:?}");
}

#[test]
fn mentions_keep_typing_through_a_scope_change_and_insertion() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	let play = r#"surface-play "goldens/fixtures/phone-omp-mention-bar.jsonl""#;
	run(&mut session, &format!("{play} until 1"));
	run(&mut session, "wait 600");
	tap(&mut session, "[data-role='omp.editor']");
	keyboard_up(&mut session);
	run(&mut session, &format!("{play} from 1 until 2"));
	run(&mut session, "wait 900");
	tap(&mut session, ".pk-sb:not(.off)");
	run(&mut session, &format!("{play} from 2 until 3"));
	run(&mut session, "wait 700");
	assert!(typing(&mut session), "switching scopes folded the composer");
	tap(&mut session, ".pk-row.sel");
	let state = run(&mut session, "state").unwrap();
	let events = state["focused"]["surface_events"].as_array().unwrap();
	assert!(events.iter().any(|e| e["act"] == "scope"));
	assert!(events.iter().any(|e| e["ev"] == "activate"));
	assert!(typing(&mut session), "inserting a mention ended typing");
}

#[test]
fn search_decoration_and_scope_taps_keep_the_query_editable() {
	let dir = tempfile::tempdir().unwrap();
	std::fs::create_dir(dir.path().join("src")).expect("create nested folder for search scope");
	let mut session = phone(&dir);
	run(&mut session, "files page src");
	run(&mut session, "wait 600");
	tap(&mut session, ".fb-spill");
	keyboard_up(&mut session);
	run(&mut session, r#"commit "r""#);
	// The folder scope sits between the root and ignored scopes.
	let here = ".fb-chip:nth-child(2):not(:last-child)";
	tap(&mut session, here);
	let ui = &session.app().ui;
	assert_eq!(ui.query_all(".fb-chip[aria-checked='true']").unwrap(), ui.query_all(here).unwrap());
	run(&mut session, r#"commit "s""#);
	assert_eq!(value(&mut session, ".fb-sin"), "rs");
	tap(&mut session, ".fb-spill .ico");
	run(&mut session, r#"commit "t""#);
	assert_eq!(value(&mut session, ".fb-sin"), "rst");
}

#[test]
fn a_phone_editor_key_is_not_a_parked_terminal() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	run(&mut session, "file scratch sample.rs");
	run(&mut session, "file goto 26");
	keyboard_up(&mut session);
	tap_at(&mut session, 220.0, 200.0);
	let before = run(&mut session, "state").unwrap();
	let ui = &session.app().ui;
	let key = ui
		.query_all(".ed-key")
		.unwrap()
		.into_iter()
		.find(|&key| ui.text_content(key) == ")")
		.expect("closing parenthesis");
	let at = ui.rect_now(key).raw().center();
	tap_at(&mut session, at.x, at.y);
	let after = run(&mut session, "state").unwrap();
	assert_eq!(after["focused"]["id"], before["focused"]["id"]);
	assert_ne!(after["file_blocks"][0]["caret"], before["file_blocks"][0]["caret"]);
}

#[test]
fn a_phone_filter_owns_its_whole_row_and_stays_above_the_sheet_footer() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	run(&mut session, "sqlite fixture sample");
	run(&mut session, "wait 700");
	tap(&mut session, ".sqp-filter input");
	run(&mut session, r#"commit "tr""#);
	assert_eq!(value(&mut session, ".sqp-filter input"), "tr", "pane grip stole the press");
	run(&mut session, "sqlite phone table tracks");
	run(&mut session, "sqlite phone filter album_id");
	run(&mut session, "wait 700");
	tap(&mut session, ".sqp-vin");
	run(&mut session, r#"commit "1""#);
	keyboard_up(&mut session);
	assert_tappable(&mut session, ".sqp-vin");
	let ui = &session.app().ui;
	let rect = |sel| ui.rect_now(ui.query_all(sel).unwrap()[0]).raw();
	let field = rect(".sqp-vin");
	let foot = rect(".ps-sheet > .ps-foot");
	assert!(field.y >= 0.0 && field.bottom() <= foot.y, "field {field:?}, footer {foot:?}");
	tap(&mut session, ".sqp-cchip:nth-child(3)");
	run(&mut session, r#"commit "2""#);
	assert_eq!(value(&mut session, ".sqp-vin"), "12");
}

/// The names of the drawer's sessions, top to bottom.
fn drawer_sessions(session: &mut Session<Tern>) -> Vec<String> {
	let ui = &session.app().ui;
	let names = ui.query_all(".dw-space .dw-sn .lbl").unwrap();
	names.iter().map(|&n| ui.text_content(n)).collect()
}

#[test]
fn the_drawer_keeps_its_order_and_reveals_the_session_picked_in_it() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
	let viewport = Viewport { width: 390.0, height: 550.0, scale: 2.0 };
	session
		.open("drawer", dir.path().to_path_buf(), viewport, false, "")
		.expect("tern boots");
	run(&mut session, "phone");
	run(&mut session, "home-indicator 34");
	run(&mut session, "ready");
	// The first session shows its second tab, which its head stands well over.
	run(&mut session, "tab new");
	run(&mut session, "ready");
	for i in 1..=6 {
		run(&mut session, &format!("session new project{i}"));
		run(&mut session, "ready");
	}
	run(&mut session, "click .ph-menu");
	run(&mut session, "wait 600");
	// The newest session shows, last in the list, which opens scrolled to it.
	let before = drawer_sessions(&mut session);
	assert_eq!(before.len(), 7);
	assert_eq!(before[6], "project6");
	assert_drawer_shows_the_session(&mut session);
	let ui = &mut session.app().ui;
	let second = ui.query_all(".dw-space .dw-tab").unwrap()[1];
	let nav = ui.get_element_by_id("tn-dw-nav").unwrap();
	assert!(
		ui.rect_now(second).raw().y < ui.rect_now(nav).raw().y,
		"the first session is off screen"
	);
	ui.scroll_into_view(second, stencil_ui::ScrollBlock::Nearest);
	let at = ui.rect(second).raw().center();
	run(&mut session, &format!("click {} {}", at.x, at.y));
	run(&mut session, "wait 600");
	assert_eq!(session.app().session.current_space().name, before[0]);
	run(&mut session, "click .ph-menu");
	run(&mut session, "wait 600");
	assert_eq!(drawer_sessions(&mut session), before, "the picked session moved");
	assert_drawer_shows_the_session(&mut session);
}

/// The current session's head and tab lie whole within the drawer's list,
/// clear of the home indicator.
fn assert_drawer_shows_the_session(session: &mut Session<Tern>) {
	let ui = &session.app().ui;
	let nav = ui.get_element_by_id("tn-dw-nav").unwrap();
	let visible = ui.rect_now(nav).raw();
	for selector in [".dw-space.on .dw-sh", ".dw-tab.on"] {
		let row = ui.rect_now(ui.query_all(selector).unwrap()[0]).raw();
		let clear = row.y >= visible.y && row.bottom() <= visible.bottom() - 34.0;
		assert!(clear, "{selector} off screen: {row:?} in {visible:?}");
	}
}

/// The narrowest phone, its keyboard down.
fn narrow(dir: &tempfile::TempDir) -> Session<Tern> {
	let mut session = phone(dir);
	run(&mut session, "size 320 568 3");
	run(&mut session, "wait 300");
	session
}

/// Every `selector` takes a tap and lies whole within the screen's width.
fn assert_in_reach(session: &mut Session<Tern>, selector: &str) {
	let ui = &session.app().ui;
	let nodes = ui.query_all(selector).unwrap();
	assert!(!nodes.is_empty(), "no {selector}");
	for node in nodes {
		let rect = ui.rect_now(node).raw();
		assert!(rect.x >= 0.0 && rect.right() <= 320.0, "{selector} is cut off: {rect:?}");
		let at = rect.center();
		assert!(
			ui.hit_test(at.x, at.y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == node)),
			"{selector} is covered at {at:?}"
		);
	}
}

fn editing(session: &mut Session<Tern>) -> bool {
	!session
		.app()
		.ui
		.query_all(".ph-editing")
		.unwrap()
		.is_empty()
}

#[test]
fn done_ends_editing_on_the_narrowest_phone_even_with_a_long_name_or_a_conflict() {
	let dir = tempfile::tempdir().unwrap();
	let long = dir
		.path()
		.join("a_file_name_much_longer_than_the_top_bar.rs");
	std::fs::write(&long, "fn main() {}\n".repeat(20)).unwrap();
	let open = format!("file open {:?}", long.to_str().unwrap());
	let conflict = [
		"file scratch sample.rs",
		"file select 2833 2835",
		r#"type "14""#,
		r#"file disk-line 26 "pub const RETRY_MS: u64 = 2_000;""#,
	];
	for (name, lines) in
		[("long name", vec![open.as_str(), "file wait"]), ("conflict", conflict.to_vec())]
	{
		let mut session = narrow(&dir);
		for line in lines {
			run(&mut session, line);
		}
		run(&mut session, "wait 300");
		if !editing(&mut session) {
			assert_in_reach(&mut session, ".ph-add");
			tap(&mut session, ".ed-ph-edit");
		}
		assert!(editing(&mut session), "{name}: editing");
		assert_in_reach(&mut session, "#tn-ph-back");
		assert_in_reach(&mut session, ".fp-done");
		tap(&mut session, ".fp-done");
		assert!(!editing(&mut session), "{name}: Done did not end editing");
	}
}

#[test]
fn comparing_with_the_disk_keeps_each_choice_clear_of_the_footer() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = narrow(&dir);
	for line in [
		"file scratch sample.rs",
		"file select 2833 2835",
		r#"type "14""#,
		r#"file disk-line 26 "pub const RETRY_MS: u64 = 2_000;""#,
		"file choose compare",
		"wait 600",
	] {
		run(&mut session, line);
	}
	assert_in_reach(&mut session, ".ed-cmp-all");
	assert_in_reach(&mut session, ".ed-cmp-use");
	let ui = &mut session.app().ui;
	let foot = ui.rect_now(ui.query_all(".ed-cmp-foot").unwrap()[0]).raw();
	let first = ui.query_all(".ed-cmp-keep").unwrap()[0];
	ui.scroll_into_view(first, stencil_ui::ScrollBlock::Nearest);
	let keep = ui.rect(first).raw();
	assert!(keep.bottom() <= foot.y, "Keep mine {keep:?} under the footer {foot:?}");
}

#[test]
fn comparing_shows_no_cut_off_choice_in_a_long_translation() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = narrow(&dir);
	for line in [
		"home-indicator 34",
		"locale de",
		"file scratch sample.rs",
		"file select 2833 2835",
		r#"type "14""#,
		r#"file disk-line 26 "pub const RETRY_MS: u64 = 2_000;""#,
		"wait 600",
	] {
		run(&mut session, line);
	}
	assert_in_reach(&mut session, ".ed-dc-btn");
	run(&mut session, "file choose compare");
	run(&mut session, "wait 600");
	let ui = &session.app().ui;
	let card = ui.rect_now(ui.query_all(".ed-bars").unwrap()[0]).raw();
	for choice in ui.query_all(".ed-dc-btn").unwrap() {
		let rect = ui.rect_now(choice).raw();
		assert!(
			rect.h <= 0.0 || rect.bottom() <= card.bottom() + 0.5,
			"{:?} {rect:?} is cut off by the card {card:?}",
			ui.text_content(choice)
		);
	}
	// Compare's own foot still decides for the whole file.
	assert_in_reach(&mut session, ".ed-cmp-all");
	assert_in_reach(&mut session, ".ed-cmp-use");
}

/// A phone `width` wide editing sample.rs, the keyboard up.
fn code_keys(dir: &tempfile::TempDir, width: u32) -> Session<Tern> {
	let mut session = phone(dir);
	run(&mut session, "file scratch sample.rs");
	run(&mut session, "file goto 26");
	run(&mut session, "home-indicator 0");
	run(&mut session, &format!("size {width} 470 3"));
	run(&mut session, "wait 700");
	tap_at(&mut session, 220.0, 200.0);
	session
}

/// Asserts that Find is whole on screen, a finger wide, and that a tap
/// anywhere across it opens Find rather than typing a key.
fn assert_find_key(session: &mut Session<Tern>, when: &str) {
	let ui = &session.app().ui;
	let find = ui.query_all(".ed-key.find").unwrap()[0];
	let rect = ui.rect_now(find).raw();
	let width = ui.rect_now(ui.body()).raw().w;
	assert!(rect.x >= 0.0 && rect.right() <= width, "{when}: Find {rect:?} is off a {width} screen");
	assert!(rect.w >= 44.0 && rect.h >= 44.0, "{when}: Find is {rect:?}");
	let y = rect.center().y;
	for x in [rect.x + 1.0, rect.center().x, rect.right() - 1.0] {
		assert!(
			ui.hit_test(x, y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == find)),
			"{when}: a tap on Find at {x} lands on another key"
		);
	}
}

#[test]
fn find_stays_on_screen_beside_the_editor_keys_at_every_phone_width() {
	let dir = tempfile::tempdir().unwrap();
	for width in [320, 360, 390, 430] {
		let mut session = code_keys(&dir, width);
		assert_find_key(&mut session, &format!("at {width}"));
		let ui = &session.app().ui;
		for key in ui.query_all(".ed-key").unwrap() {
			assert!(ui.rect_now(key).raw().w >= 44.0, "at {width}: a key is too narrow for a finger");
		}
		tap(&mut session, ".ed-key.find");
		assert_tappable(&mut session, ".find-bar.dock.on .find-done");
	}
}

#[test]
fn docked_find_takes_the_file_bars_place_in_markdown_and_hex() {
	let dir = tempfile::tempdir().unwrap();
	for (name, text) in [("notes.md", "# Notes\n"), ("bytes.bin", "\0abc")] {
		let path = dir.path().join(name);
		std::fs::write(&path, text).unwrap();
		let mut session = phone(&dir);
		open_page(&mut session, &path);
		tap(&mut session, ".ed-ph-find");
		keyboard_up(&mut session);
		assert_tappable(&mut session, ".find-bar.dock.on .find-button.down");
		tap(&mut session, ".find-bar.dock.on .find-done");
		assert!(
			session
				.app()
				.ui
				.query_all(".find-bar.dock.on")
				.unwrap()
				.is_empty(),
			"{name}"
		);
	}
}

#[test]
fn a_swipe_along_the_editor_keys_reaches_every_key_and_types_nothing() {
	let dir = tempfile::tempdir().unwrap();
	for width in [320, 390] {
		let mut session = code_keys(&dir, width);
		let before = run(&mut session, "state").unwrap();
		let ui = &session.app().ui;
		let keys = ui.query_all(".ed-key:not(.find)").unwrap();
		let y = ui.rect_now(keys[0]).raw().center().y;
		for _ in 0..2 {
			run(&mut session, &format!("touch down 1 250 {y}"));
			run(&mut session, &format!("touch move 1 20 {y} steps 12"));
			run(&mut session, &format!("touch up 1 20 {y}"));
			run(&mut session, "wait 900");
		}
		let after = run(&mut session, "state").unwrap();
		assert_eq!(after["file_blocks"], before["file_blocks"], "at {width}: the swipe typed");
		assert!(editing(&mut session), "at {width}: the keyboard went down");
		assert_find_key(&mut session, &format!("at {width}, swiped"));
		let ui = &session.app().ui;
		let last = *keys.last().unwrap();
		let find = ui.query_all(".ed-key.find").unwrap()[0];
		let (last, find) = (ui.rect_now(last).raw(), ui.rect_now(find).raw());
		assert!(last.right() <= find.x, "at {width}: the last key {last:?} lies under Find {find:?}");
		let caret = after["file_blocks"][0]["caret"].clone();
		tap_at(&mut session, last.center().x, y);
		let typed = run(&mut session, "state").unwrap();
		assert_ne!(typed["file_blocks"][0]["caret"], caret, "at {width}: the last key does not type");
	}
}

/// Every button of the terminal menu's page lies whole inside the pill, which
/// clips what runs past it, holds its whole label and takes a tap.
fn assert_menu_whole(session: &mut Session<Tern>, items: &[&str], when: &str) {
	let ui = &session.app().ui;
	let only = |selector: &str| {
		let nodes = ui.query_all(selector).unwrap();
		assert_eq!(nodes.len(), 1, "{when}: {selector}");
		nodes[0]
	};
	let pill = ui.rect_now(only(".ts-pill")).raw();
	for item in items {
		let button = only(item);
		let rect = ui.rect_now(button).raw();
		assert!(
			rect.w >= 43.5 && rect.x >= pill.x - 0.5 && rect.right() <= pill.right() + 0.5,
			"{when}: {item} {rect:?} is cut off by the menu {pill:?}"
		);
		let (room, label) = (ui.client_size(button), ui.scroll_size(button));
		assert!(
			label.w <= room.w + 0.5 && label.h <= room.h + 0.5,
			"{when}: the label of {item} needs {label:?}, has {room:?}"
		);
		let at = rect.center();
		assert!(
			ui.hit_test(at.x, at.y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == button)),
			"{when}: {item} is covered at {at:?}"
		);
	}
}

#[test]
fn every_page_of_the_terminal_menu_is_whole_on_every_phone_width() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	let feed = output(&dir, "error[E0425]: cannot find value `total` in this scope\n");
	run(&mut session, &feed);
	run(&mut session, r#"expect "error[E0425]""#);
	// The languages with the widest labels, and English.
	// Holding the other word opens the menu afresh with the keyboard still
	// down: a tap beside the selection would raise it.
	let mut words = [40, 145].into_iter().cycle();
	for language in ["en", "ru", "el", "de", "it", "uk", "hu", "fr", "nl", "ro"] {
		run(&mut session, &format!("locale {language}"));
		for size in [
			"320 568", "375 667", "390 844", "393 852", "402 874", "430 932", "480 844", "500 844",
			"520 844",
		] {
			let when = format!("{language} at {size}");
			let x = words.next().unwrap();
			for line in [
				&format!("size {size} 3"),
				"wait 300",
				&format!("touch down 1 {x} 70"),
				"wait 600",
				&format!("touch up 1 {x} 70"),
				"wait 400",
			] {
				run(&mut session, line);
			}
			let first = [".ts-copy", ".ts-paste", ".ts-line", ".ts-block", ".ts-arrow.next"];
			assert!(!typing(&mut session), "{when}: the keyboard is down");
			assert_menu_whole(&mut session, &first, &when);
			tap(&mut session, ".ts-arrow.next");
			run(&mut session, "wait 400");
			assert_menu_whole(&mut session, &[".ts-arrow.prev", ".ts-find", ".ts-more"], &when);
			tap(&mut session, ".ts-arrow.prev");
			run(&mut session, "wait 400");
			assert_menu_whole(&mut session, &first, &when);
		}
	}
}

#[test]
fn the_terminal_menu_keeps_its_full_size_where_its_labels_fit() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	let feed = output(&dir, "error[E0425]: cannot find value `total` in this scope\n");
	run(&mut session, &feed);
	run(&mut session, r#"expect "error[E0425]""#);
	let labels = [".ts-copy", ".ts-paste", ".ts-line", ".ts-block"];
	let mut roomy = Vec::new();
	let mut words = [40, 145].into_iter().cycle();
	for size in ["590 844", "375 667", "390 844", "402 874"] {
		let x = words.next().unwrap();
		for line in [
			&format!("size {size} 3"),
			"wait 300",
			&format!("touch down 1 {x} 70"),
			"wait 600",
			&format!("touch up 1 {x} 70"),
			"wait 400",
		] {
			run(&mut session, line);
		}
		let ui = &session.app().ui;
		let widths: Vec<f32> = labels
			.iter()
			.map(|label| ui.rect_now(ui.query_all(label).unwrap()[0]).raw().w)
			.collect();
		if roomy.is_empty() {
			roomy = widths;
		} else {
			assert!(
				widths.iter().zip(&roomy).all(|(a, b)| (a - b).abs() < 0.5),
				"at {size}: {widths:?}, with room {roomy:?}"
			);
		}
	}
}

#[test]
fn reading_markdown_keeps_find_but_only_offers_edit_in_source() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("notes.md");
	std::fs::write(&path, "# Notes\n\nText\n").unwrap();
	let mut session = narrow(&dir);
	session.app().session.settings.files.markdown_editing = false;
	run(&mut session, "file autosave off");
	run(&mut session, &format!("file open {:?}", path.to_str().unwrap()));
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	assert_in_reach(&mut session, ".ed-ph-find");
	run(&mut session, "expect-node .ed-ph-edit[hidden]");
	run(&mut session, "file mode source");
	run(&mut session, "wait 400");
	assert_in_reach(&mut session, ".ed-ph-edit");
	tap(&mut session, ".ed-ph-edit");
	run(&mut session, "type Change");
	tap(&mut session, ".fp-done");
	run(&mut session, "file mode rendered");
	run(&mut session, "wait 400");
	assert_in_reach(&mut session, ".ed-ph-save");
	tap(&mut session, ".ed-ph-save");
	run(&mut session, "file wait saved");
	assert!(std::fs::read_to_string(&path).unwrap().contains("Change"));
	run(&mut session, "expect-node .ed-ph-edit[hidden]");
}

#[test]
fn a_markdown_page_keeps_find_both_views_and_edit_in_reach() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("notes.md");
	std::fs::write(&path, "# Notes\n\nText\n").unwrap();
	// A label of two words wraps; Russian's one long word can't.
	for language in ["en", "uk", "ru"] {
		let mut session = narrow(&dir);
		run(&mut session, &format!("locale {language}"));
		run(&mut session, &format!("file open {:?}", path.to_str().unwrap()));
		run(&mut session, "file wait");
		run(&mut session, "wait 400");
		for control in [".ed-ph-find", ".ed-modes .seg button", ".ed-ph-edit"] {
			assert_in_reach(&mut session, control);
		}
		pill_controls(&mut session, language);
		assert_segments_whole(&mut session, language);
	}
}

/// Each segment of the pill's view switch holds its whole label.
fn assert_segments_whole(session: &mut Session<Tern>, when: &str) {
	let ui = &session.app().ui;
	for segment in ui.query_all(".ed-modes .seg button").unwrap() {
		let (room, label) = (ui.client_size(segment), ui.scroll_size(segment));
		assert!(
			label.w <= room.w + 0.5 && label.h <= room.h + 0.5,
			"{when}: {:?} needs {label:?}, has {room:?}",
			ui.text_content(segment)
		);
	}
}

#[test]
fn save_short_of_room_drops_to_a_whole_glyph_that_saves() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("notes.md");
	std::fs::write(&path, "# Notes\n\nText\n").unwrap();
	let mut session = narrow(&dir);
	run(&mut session, "locale el");
	run(&mut session, "file autosave off");
	run(&mut session, &format!("file open {:?}", path.to_str().unwrap()));
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	tap(&mut session, ".ed-ph-edit");
	run(&mut session, r#"type "zz""#);
	run(&mut session, "wait 300");
	tap(&mut session, ".fp-done");
	run(&mut session, "wait 400");
	assert_in_reach(&mut session, ".ed-ph-save");
	pill_controls(&mut session, "unsaved");
	let ui = &session.app().ui;
	let save = ui.rect_now(ui.query_all(".ed-ph-save").unwrap()[0]).raw();
	let glyphs = ui.query_all(".ed-ph-save .ico").unwrap();
	let &[glyph] = glyphs.as_slice() else {
		panic!("Save has no glyph to fall back to: its label is cut");
	};
	let glyph = ui.rect_now(glyph).raw();
	// As tall as the button, the glyph leaves the label's line out of sight;
	// alone on its line, it stands in the middle.
	assert!(glyph.y >= save.y && glyph.bottom() <= save.bottom(), "{glyph:?} in {save:?}");
	assert!((glyph.center().x - save.center().x).abs() < 1.0, "{glyph:?} in {save:?}");
	tap(&mut session, ".ed-ph-save");
	run(&mut session, "file wait saved");
	assert!(std::fs::read_to_string(&path).unwrap().contains("zz"), "Save did not save");
}

#[test]
fn a_picture_page_keeps_share_clear_of_the_view_switch() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("icon.svg");
	let drawing = r#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64"/></svg>"#;
	std::fs::write(&path, drawing).unwrap();
	// Long zoom labels (fr, nl), and the longest switch (uk).
	for language in ["fr", "nl", "uk", "en"] {
		let mut session = phone(&dir);
		run(&mut session, "home-indicator 34");
		run(&mut session, &format!("locale {language}"));
		run(&mut session, &format!("file open {:?}", path.to_str().unwrap()));
		run(&mut session, "file wait");
		// Without a home indicator the pill keeps the same width at 320.
		for (home, size) in
			[(34, "390 844"), (34, "320 568"), (0, "320 568"), (34, "360 780"), (34, "430 932")]
		{
			run(&mut session, &format!("home-indicator {home}"));
			run(&mut session, &format!("size {size} 3"));
			run(&mut session, "wait 300");
			let when = format!("{language} at {size}");
			let shown = pill_controls(&mut session, &when);
			let names: Vec<_> = shown.iter().map(|(name, ..)| *name).collect();
			assert_eq!(names, [".ed-img-info", ".ed-zchip", ".mode-seg", ".ed-ph-share"], "{when}");
			assert_segments_whole(&mut session, &when);
			for control in names {
				assert_tappable(&mut session, control);
			}
		}
	}
}

/// The top bar's Back shows its label, not the chevron alone.
fn assert_back_is_named(session: &mut Session<Tern>, when: &str) {
	let ui = &session.app().ui;
	let rect = |id| ui.rect_now(ui.get_element_by_id(id).unwrap()).raw();
	let (back, label) = (rect("tn-ph-back"), rect("tn-ph-to"));
	assert!(
		label.w > 0.0
			&& label.x >= back.x
			&& label.right() <= back.right()
			&& label.y >= back.y
			&& label.bottom() <= back.bottom(),
		"{when}: the label {label:?} is cut off by Back {back:?}"
	);
}

#[test]
fn back_keeps_its_label_while_a_long_file_name_can_still_shorten() {
	let dir = tempfile::tempdir().unwrap();
	let folder = dir.path().join("tern");
	std::fs::create_dir(&folder).unwrap();
	for name in ["twenty_two_chars_abc.rs", "a_file_name_much_longer_than_the_top_bar.rs"] {
		let mut session = phone_in(&dir, &folder);
		let path = folder.join(name);
		std::fs::write(&path, "fn main() {}\n").unwrap();
		run(&mut session, &format!("file open {:?}", path.to_str().unwrap()));
		run(&mut session, "file wait");
		for size in ["390 844 3", "430 932 3"] {
			run(&mut session, &format!("size {size}"));
			run(&mut session, "wait 400");
			assert_back_is_named(&mut session, &format!("{name} at {size}"));
			assert_tappable(&mut session, ".ph-add");
		}
		run(&mut session, "size 390 844 3");
		run(&mut session, "wait 400");
		tap(&mut session, ".ed-ph-edit");
		assert!(editing(&mut session), "{name}: editing");
		assert_back_is_named(&mut session, &format!("{name} while editing"));
		assert_tappable(&mut session, ".fp-done");
	}
}

#[test]
fn back_names_the_main_chat_beside_a_subagent_on_the_narrowest_phone() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = narrow(&dir);
	run(&mut session, r#"surface-play "goldens/fixtures/phone-nav-subagent.jsonl""#);
	run(&mut session, "wait 700");
	assert_tappable(&mut session, ".ph-agent");
	assert_back_is_named(&mut session, "subagent");
	assert_in_reach(&mut session, ".ph-add");
}

#[test]
fn the_changes_chip_gives_way_to_the_view_switch_on_the_narrowest_phone() {
	let dir = tempfile::tempdir().unwrap();
	// Short labels leave the count its room.
	let mut session = narrow(&dir);
	run(&mut session, "file fixture gitmd");
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	pill_controls(&mut session, "en");
	assert_tappable(&mut session, ".ed-chip.git");
	// Long ones don't.
	let mut session = narrow(&dir);
	run(&mut session, "locale uk");
	run(&mut session, "file fixture gitmd");
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	let ui = &session.app().ui;
	let chip = ui.query_all(".ed-chip.git").unwrap()[0];
	assert!(!ui.text_content(chip).is_empty(), "the file has changes");
	let rect = ui.rect_now(chip).raw();
	assert!(rect.w <= 0.0, "the chip crowds the view switch: {rect:?}");
	for control in [".ed-ph-find", ".ed-modes .seg button", ".ed-ph-edit"] {
		assert_in_reach(&mut session, control);
	}
	// A code file has no switch: its count stays.
	let mut session = narrow(&dir);
	run(&mut session, "file fixture git");
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	assert_tappable(&mut session, ".ed-chip.git");
}

/// The file page of `fixture` on a phone with a home indicator.
fn file_page(dir: &tempfile::TempDir, fixture: &str) -> Session<Tern> {
	let mut session = phone(dir);
	run(&mut session, "home-indicator 34");
	run(&mut session, &format!("file fixture {fixture}"));
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	session
}

/// The boxes of the pill's shown controls, from its start to its end; none
/// runs into the next or past the pill.
fn pill_controls(session: &mut Session<Tern>, when: &str) -> Vec<(&'static str, f32, f32)> {
	let ui = &session.app().ui;
	let mut shown = Vec::new();
	for selector in [
		".ed-ph-find",
		".ed-img-info",
		".ed-zchip",
		".ed-chip.git",
		".ed-ph-step",
		".mode-seg",
		".ed-tb-add",
		".ed-ph-info",
		".ed-ph-share",
		".ed-ph-save",
		".ed-ph-edit",
	] {
		for node in ui.query_all(selector).unwrap() {
			let rect = ui.rect_now(node).raw();
			if rect.w > 0.0 {
				shown.push((selector, rect.x, rect.right()));
			}
		}
	}
	for pair in shown.windows(2) {
		assert!(pair[0].2 <= pair[1].1 + 0.5, "{when}: overlap in {shown:?}");
	}
	let bar = ui.rect_now(ui.query_all(".ed-bar").unwrap()[0]).raw();
	assert!(
		shown
			.iter()
			.all(|&(_, start, end)| start >= bar.x - 0.5 && end <= bar.right() + 0.5),
		"{when}: {shown:?} run past the pill {bar:?}"
	);
	shown
}

#[test]
fn the_change_count_and_steppers_stay_beside_the_view_switch_where_they_fit() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = file_page(&dir, "gitmd");
	for (width, steppers) in [(360, 0), (390, 0), (430, 0), (540, 2), (600, 2)] {
		run(&mut session, &format!("size {width} 800 3"));
		run(&mut session, "wait 300");
		let when = format!("at {width}");
		let shown = pill_controls(&mut session, &when);
		let count = |name| {
			shown
				.iter()
				.filter(|(selector, ..)| *selector == name)
				.count()
		};
		assert_eq!(count(".ed-ph-step"), steppers, "{when}: {shown:?}");
		assert_eq!(count(".ed-chip.git"), 1, "{when}: {shown:?}");
		assert_tappable(&mut session, ".ed-chip.git");
	}
	// Without a switch the steppers fit the narrowest phone.
	let mut session = file_page(&dir, "git");
	run(&mut session, "size 320 568 3");
	run(&mut session, "wait 300");
	let shown = pill_controls(&mut session, "a code file at 320");
	assert_eq!(shown.len(), 5, "{shown:?}");
}

/// A committed Markdown file in `dir` with `count` paragraphs edited since,
/// each a change of its own.
fn changed_notes(dir: &tempfile::TempDir, count: usize) -> std::path::PathBuf {
	let folder = dir.path().join(format!("changes-{count}"));
	std::fs::create_dir(&folder).unwrap();
	let path = folder.join("notes.md");
	let notes = |edited: usize| {
		let paragraph = |n| format!("Paragraph {n}{}", if n < edited { " edited" } else { "" });
		(0..count + 3)
			.map(paragraph)
			.collect::<Vec<_>>()
			.join("\n\n")
			+ "\n"
	};
	std::fs::write(&path, notes(0)).unwrap();
	for args in [&["init", "-q"][..], &["add", "."], &["commit", "-q", "-m", "notes"]] {
		let status = std::process::Command::new("git")
			.args(["-c", "user.name=Tern", "-c", "user.email=tern@example.com"])
			.args(["-c", "commit.gpgsign=false"])
			.args(args)
			.current_dir(&folder)
			.status()
			.unwrap();
		assert!(status.success(), "git {args:?}");
	}
	std::fs::write(&path, notes(count)).unwrap();
	path
}

#[test]
fn a_long_change_count_stays_whole_and_clear_of_the_view_switch() {
	let dir = tempfile::tempdir().unwrap();
	for count in [120, 1200] {
		let path = changed_notes(&dir, count);
		// Labels that leave the chip no more than its reserved room.
		for language in ["de", "uk"] {
			let mut session = phone(&dir);
			run(&mut session, "home-indicator 34");
			run(&mut session, &format!("locale {language}"));
			open_page(&mut session, &path);
			for size in ["360 780", "390 844", "430 932"] {
				run(&mut session, &format!("size {size} 3"));
				run(&mut session, "wait 300");
				let when = format!("{count} changes in {language} at {size}");
				pill_controls(&mut session, &when);
				assert_tappable(&mut session, ".ed-chip.git");
				let ui = &session.app().ui;
				let number = ui.query_all(".ed-chip-n").unwrap()[0];
				assert_eq!(ui.text_content(number), count.to_string(), "{when}");
				let chip = ui.rect_now(ui.query_all(".ed-chip.git").unwrap()[0]).raw();
				let shown = ui.rect_now(number).raw();
				let (room, label) = (ui.client_size(number), ui.scroll_size(number));
				assert!(
					label.w <= room.w + 0.5 && shown.x >= chip.x && shown.right() <= chip.right(),
					"{when}: {label:?} is cut to {shown:?} in {chip:?}"
				);
			}
		}
	}
}

#[test]
fn the_file_bar_keeps_the_shared_inset_and_a_fingers_height() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("notes.md");
	std::fs::write(&path, "# Notes\n\nText\n").unwrap();
	let mut session = phone(&dir);
	run(&mut session, "home-indicator 34");
	open_page(&mut session, &path);
	for (width, height) in
		[(375.0_f32, 56.0_f32), (390.0, 56.0), (429.0, 56.0), (430.0, 48.0), (590.0, 48.0)]
	{
		run(&mut session, &format!("size {width} 844 3"));
		run(&mut session, "wait 300");
		let ui = &session.app().ui;
		let bar = ui.rect_now(ui.query_all(".ed-bar").unwrap()[0]).raw();
		// 38px, the island's inset over a home indicator; the bar's ends are
		// round.
		assert!((bar.x - 38.0).abs() < 0.5, "at {width}: {bar:?}");
		assert!((width - bar.right() - 38.0).abs() < 0.5, "at {width}: {bar:?}");
		assert!((bar.h - height).abs() < 0.5, "at {width}: {bar:?}");
	}
}

#[test]
fn a_byte_picked_low_on_a_hex_page_ends_above_the_inspector() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("counted.bin");
	// NULs open it in hex; no row is all zero, so none folds.
	let bytes: Vec<u8> = (0..4096_u32).map(|i| (i % 256) as u8).collect();
	std::fs::write(&path, bytes).unwrap();
	for (width, height) in [(390, 844), (430, 932)] {
		for (home, font) in [(34, 13), (0, 13), (0, 18)] {
			let when = format!("at {width} with a home indicator of {home}, UI font {font}");
			let mut session = phone(&dir);
			run(&mut session, &format!("ui-font-size {font}"));
			run(&mut session, &format!("home-indicator {home}"));
			run(&mut session, &format!("size {width} {height} 3"));
			open_page(&mut session, &path);
			tap_at(&mut session, 200.0, (height - 154) as f32);
			// The inspector rises into place.
			run(&mut session, "wait 800");
			let ui = &session.app().ui;
			let cell = ui.query_all(".ed-hx-b.on").unwrap();
			assert_eq!(cell.len(), 1, "{when}: one byte is picked");
			let cell = ui.rect_now(cell[0]).raw();
			let card = ui.rect_now(ui.query_all(".ed-hx-insp").unwrap()[0]).raw();
			assert!(card.h > 0.0, "{when}: the inspector shows");
			assert!(cell.bottom() <= card.y, "{when}: {card:?} covers the picked {cell:?}");

			// The last byte must still be reachable with the inspector open.
			run(&mut session, "wheel 0 100000");
			run(&mut session, "wait 300");
			let last_row = |session: &mut Session<Tern>| {
				let ui = &session.app().ui;
				let rows = ui.query_all(".ed-hx-row").unwrap();
				ui.rect_now(*rows.last().unwrap()).raw()
			};
			let last = last_row(&mut session);
			assert!(last.bottom() <= card.y, "{when}: {card:?} covers the last row {last:?}");
			tap_at(&mut session, 200.0, last.center().y);
			// Tapping the picked byte again closes the inspector. The last row
			// fills its place but still clears the bar.
			tap(&mut session, ".ed-hx-b.on");
			let last = last_row(&mut session);
			let ui = &session.app().ui;
			let bar = ui.rect_now(ui.query_all(".ed-bar").unwrap()[0]).raw();
			let gap = bar.y - last.bottom();
			assert!((8.0..=24.0).contains(&gap), "{when}: {gap}px from the last row to the bar");
		}
	}
}

/// Asserts that every shown node of `selectors` is 44px wide and high, and
/// that a tap by its top and bottom edge still hits it.
fn assert_finger_sized(session: &mut Session<Tern>, selectors: &[&str], when: &str) {
	let ui = &session.app().ui;
	for selector in selectors {
		let mut shown = 0;
		for node in ui.query_all(selector).unwrap() {
			let rect = ui.rect_now(node).raw();
			if rect.w <= 0.0 {
				continue;
			}
			shown += 1;
			assert!(rect.w >= 43.9 && rect.h >= 43.9, "{when}: {selector} is {rect:?}");
			for y in [rect.y + 1.0, rect.bottom() - 1.0] {
				assert!(
					ui.hit_test(rect.center().x, y)
						.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|el| el == node)),
					"{when}: a tap at {y} misses {selector} {rect:?}"
				);
			}
		}
		assert!(shown > 0, "{when}: no {selector}");
	}
}

#[test]
fn the_file_bars_controls_are_finger_sized_on_a_narrow_phone() {
	let dir = tempfile::tempdir().unwrap();
	let fixtures = checkout::crate_dir().join("goldens/fixtures");
	let (find, modes) = (".ed-ph-find", ".mode-seg");
	for (file, controls) in [
		("files/notes.md", &[find, modes, ".ed-ph-edit"][..]),
		("files/icon.svg", &[modes, ".ed-img-info", ".ed-zchip", ".ed-ph-share"][..]),
		("files/models/scene.wrl", &[".ed-mdl-home", ".ed-mdl-navchip", ".ed-ph-info"][..]),
		("sqlite/people.csv", &[find, modes, ".ed-tb-add"][..]),
	] {
		let mut session = phone(&dir);
		run(&mut session, "home-indicator 34");
		open_page(&mut session, &fixtures.join(file));
		for size in ["320 568", "360 780", "390 844", "429 932"] {
			run(&mut session, &format!("size {size} 3"));
			run(&mut session, "wait 300");
			assert_finger_sized(&mut session, controls, &format!("{file} at {size}"));
		}
	}
	let mut session = file_page(&dir, "gitmd");
	for size in ["360 780", "390 844", "429 932"] {
		run(&mut session, &format!("size {size} 3"));
		run(&mut session, "wait 300");
		assert_finger_sized(&mut session, &[".ed-chip.git"], &format!("changes at {size}"));
	}
	let mut session = phone(&dir);
	run(&mut session, "home-indicator 34");
	run(&mut session, "file scratch rows.rs");
	run(&mut session, "wait 500");
	for size in ["320 568", "390 844", "429 932"] {
		run(&mut session, &format!("size {size} 3"));
		run(&mut session, "wait 300");
		let when = format!("a conflict at {size}");
		assert_finger_sized(&mut session, &[".ed-mg-step", ".ed-mg-stage"], &when);
	}
}

#[test]
fn a_models_navigation_chip_is_a_finger_wide_on_a_narrow_phone() {
	let dir = tempfile::tempdir().unwrap();
	let mut session = phone(&dir);
	run(&mut session, "home-indicator 34");
	run(&mut session, "locale da");
	let scene = checkout::crate_dir().join("goldens/fixtures/files/models/scene.wrl");
	run(&mut session, &format!("file open {scene:?}"));
	run(&mut session, "file wait");
	run(&mut session, "wait 400");
	for size in ["390 844", "360 780", "320 568"] {
		run(&mut session, &format!("size {size} 3"));
		run(&mut session, "wait 300");
		assert_tappable(&mut session, ".ed-mdl-navchip");
		let ui = &session.app().ui;
		let chip = ui
			.rect_now(ui.query_all(".ed-mdl-navchip").unwrap()[0])
			.raw();
		let bar = ui.rect_now(ui.query_all(".ed-bar").unwrap()[0]).raw();
		assert!(chip.w >= 44.0, "at {size}: {chip:?}");
		assert!(chip.x >= bar.x && chip.right() <= bar.right(), "at {size}: {chip:?} in {bar:?}");
	}
}

/// Opens `path` as a file page.
fn open_page(session: &mut Session<Tern>, path: &std::path::Path) {
	run(session, &format!("file open {:?}", path.to_str().unwrap()));
	run(session, "file wait");
	run(session, "wait 400");
}

/// The pill's last shown control and the room between it and the pill's end.
fn pill_end(session: &mut Session<Tern>, when: &str) -> (&'static str, f32) {
	let shown = pill_controls(session, when);
	let &(last, _, end) = shown.last().unwrap();
	let ui = &session.app().ui;
	let bar = ui.rect_now(ui.query_all(".ed-bar").unwrap()[0]).raw();
	(last, bar.right() - end)
}

const PHONES: [&str; 3] = ["320 568", "390 844", "430 932"];

#[test]
fn the_view_switch_ends_the_file_bar_where_a_page_has_no_end_button() {
	let dir = tempfile::tempdir().unwrap();
	let files = [
		("data.json", "{\"name\": \"example\", \"port\": 8080}\n"),
		("package.json", "{\"name\": \"example\", \"version\": \"1.0.0\"}\n"),
		("flow.mmd", "flowchart LR\n  A --> B\n"),
	];
	let mut faults = Vec::new();
	for (name, text) in files {
		let path = dir.path().join(name);
		std::fs::write(&path, text).unwrap();
		let mut session = phone(&dir);
		run(&mut session, "home-indicator 34");
		open_page(&mut session, &path);
		for size in PHONES {
			run(&mut session, &format!("size {size} 3"));
			run(&mut session, "wait 300");
			let when = format!("{name} at {size}");
			let (last, gap) = pill_end(&mut session, &when);
			assert_eq!(last, ".mode-seg", "{when}");
			// The bar's own padding, 12px at most.
			if gap > 12.5 {
				faults.push(format!("{when}: {gap}px after the switch"));
			}
		}
	}
	assert!(faults.is_empty(), "{faults:#?}");
}

#[test]
fn a_tables_add_button_comes_and_goes_with_the_table() {
	let dir = tempfile::tempdir().unwrap();
	let path = dir.path().join("people.csv");
	std::fs::write(&path, "name,city\nAda,London\n").unwrap();
	// Text that can't be edited has no Edit to take the button's place.
	let mut locked = std::fs::metadata(&path).unwrap().permissions();
	locked.set_readonly(true);
	std::fs::set_permissions(&path, locked).unwrap();
	let mut session = phone(&dir);
	run(&mut session, "home-indicator 34");
	open_page(&mut session, &path);
	for size in PHONES {
		run(&mut session, &format!("size {size} 3"));
		run(&mut session, "wait 300");
		for (view, end) in [(1, ".mode-seg"), (0, ".ed-tb-add")] {
			let ui = &session.app().ui;
			let segment = ui.query_all(".ed-modes .seg button").unwrap()[view];
			let at = ui.rect_now(segment).raw().center();
			tap_at(&mut session, at.x, at.y);
			run(&mut session, "wait 400");
			let when = format!("view {view} at {size}");
			let (last, gap) = pill_end(&mut session, &when);
			assert_eq!(last, end, "{when}");
			assert!(gap <= 12.5, "{when}: {gap}px after {last}");
		}
		assert_tappable(&mut session, ".ed-tb-add");
	}
}

#[test]
fn pages_with_an_end_button_keep_it_at_the_file_bars_end() {
	let dir = tempfile::tempdir().unwrap();
	let fixtures = checkout::crate_dir().join("goldens/fixtures/files");
	for (file, button) in [
		("notes.md", ".ed-ph-edit"),
		("icon.svg", ".ed-ph-share"),
		("models/scene.wrl", ".ed-ph-info"),
	] {
		let mut session = phone(&dir);
		run(&mut session, "home-indicator 34");
		open_page(&mut session, &fixtures.join(file));
		for size in PHONES {
			run(&mut session, &format!("size {size} 3"));
			run(&mut session, "wait 300");
			let when = format!("{file} at {size}");
			let (last, gap) = pill_end(&mut session, &when);
			assert_eq!(last, button, "{when}");
			assert!(gap <= 12.5, "{when}: {gap}px after {last}");
			assert_tappable(&mut session, button);
		}
	}
}

/// Android's Back reaches Hosts as Escape, a key that lets focus show: the
/// drawer it brings back looks as one a finger opened, with no focus ring
/// down its edge.
#[test]
fn back_from_hosts_shows_the_phone_drawer_without_a_focus_ring() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	let ring = |session: &mut Session<Tern>| {
		let ui = &session.app().ui;
		let drawer = ui.query_all("#tn-drawer.tn-dw").unwrap()[0];
		assert_eq!(ui.focused(), Some(drawer), "the open drawer holds the keyboard");
		ui.node(drawer)
			.style()
			.computed
			.get(Property::BoxShadow)
			.clone()
	};
	for line in ["click .ph-menu", "wait 600"] {
		run(&mut session, line);
	}
	let tapped = ring(&mut session);
	for line in ["click .dw-card", "wait 600", "key Escape", "wait 600"] {
		run(&mut session, line);
	}
	assert_eq!(ring(&mut session), tapped);
}

/// The open drawer slides the panel off screen: a question about closing one
/// of its rows must stay where a finger reaches it.
#[test]
fn closing_a_tab_from_the_phone_drawer_asks_on_screen() {
	let dir = tempfile::tempdir().expect("shots");
	let mut session = phone(&dir);
	for line in ["confirm-close always", "tab new", "ready", "click .ph-menu", "wait 600"] {
		run(&mut session, line);
	}
	let tabs = |session: &mut Session<Tern>| {
		session
			.app()
			.ui
			.query_all("#tn-drawer .dw-tab")
			.unwrap()
			.len()
	};
	assert_eq!(tabs(&mut session), 2);
	for (answer, left) in [(".mdl-cancel", 2), (".mdl-go", 1)] {
		let ui = &session.app().ui;
		let row = ui
			.rect_now(ui.query_all("#tn-drawer .dw-tab").unwrap()[0])
			.raw();
		let (x, y) = (row.right() - 20.0, row.center().y);
		for line in [
			format!("touch down 1 {x} {y}"),
			format!("touch move 1 {} {y} steps 8", x - 140.0),
			format!("touch up 1 {} {y}", x - 140.0),
			String::from("wait 600"),
		] {
			run(&mut session, &line);
		}
		tap(&mut session, ".ph-sw-act[data-tone='close']");
		let ui = &session.app().ui;
		let card = ui.rect_now(ui.query_all(".mdl-alert").unwrap()[0]).raw();
		assert!(card.x >= 0.0 && card.right() <= 390.0, "the question is off screen: {card:?}");
		assert_tappable(&mut session, answer);
		tap(&mut session, answer);
		assert_eq!(tabs(&mut session), left, "{answer}");
	}
}

/// The + menu rises over the message field once a draft has grown it. Where
/// the system's own text interaction edits that field (iOS), a tap on a row
/// is still the row's, however tall the field under it; beside the menu the
/// field keeps its touches. Each row asks for its picker, and putting that
/// away keeps the draft and the keys.
#[test]
fn the_attach_menu_takes_taps_over_a_field_of_any_height() {
	let chat =
		std::fs::read_to_string(checkout::crate_dir().join("goldens/fixtures/omp-chat.jsonl"))
			.expect("the chat");
	for (lines, open) in [(0, true), (2, true), (18, true), (18, false)] {
		let dir = tempfile::tempdir().expect("shots");
		let mut session = phone(&dir);
		let draft = vec!["a line of the draft"; lines].join("\n");
		let held = json!({ "text": draft, "cursor": draft.len() }).to_string();
		let empty = r#""text":"","cursor":0,"placeholder""#;
		let features = r#""features":["send"]"#;
		assert!(chat.contains(empty) && chat.contains(features), "the recording changed");
		let held = held.trim_start_matches('{').trim_end_matches('}');
		// An omp of today takes edits, so its field is the host's to edit.
		let grown = chat
			.replace(empty, &format!("{held},\"placeholder\""))
			.replace(features, r#""features":["edit","undo","send"]"#);
		let path = dir.path().join("chat.jsonl");
		std::fs::write(&path, grown).expect("write the chat");
		run(&mut session, &format!("surface-play {:?} until 3", path.to_str().expect("test path")));
		run(&mut session, r#"feed "goldens/fixtures/paste-events.txt""#);
		run(&mut session, "wait 300");
		tap(&mut session, "[data-role='omp.editor']");
		if open {
			keyboard_up(&mut session);
		}
		let ui = &mut session.app().ui;
		let mut config = *ui.host_config();
		config.caps.text_interaction = true;
		ui.set_host_config(config);
		run(&mut session, "wait 100");
		assert!(typing(&mut session), "{lines} lines: the field has the keys");

		for source in ["photos", "camera", "files"] {
			tap(&mut session, ".sf-attach");
			let ui = &mut session.app().ui;
			let input = ui.focused().expect("the field keeps the keys");
			let host = ui
				.host_text(input)
				.expect("the draft is the host's to edit")
				.clone();
			assert_eq!(host.text, draft);
			let rows = ui.query_all(".tn-attach-menu .mi").expect("selector");
			let at = ["photos", "camera", "files"]
				.iter()
				.position(|&s| s == source);
			let row = ui.rect_now(rows[at.expect("a row")]).raw();
			let tap = row.center();
			if lines == 18 {
				assert!(
					host.frame.y < tap.y && tap.y < host.frame.bottom(),
					"{source}: {row:?} lies over the field {:?}",
					host.frame
				);
			}
			assert!(!ui.host_takes_touch(tap), "{lines} lines, {source}: the tap is the row's");
			tap_at(&mut session, tap.x, tap.y);
			let dialogs = session.app().system.dialogs().count();
			assert_eq!(dialogs, 1, "{lines} lines: {source} asks for its picker");
			run(&mut session, "dialog cancel");
			run(&mut session, "wait 100");
			assert!(typing(&mut session), "{lines} lines, {source}: the keys are back");
		}
		let ui = &mut session.app().ui;
		let input = ui.focused().expect("the field");
		let host = ui.host_text(input).expect("still hosted").clone();
		assert_eq!(host.text, draft, "the draft stays");
		assert!(ui.host_takes_touch(host.frame.center()), "{lines} lines: the bare field's touch");
	}
}

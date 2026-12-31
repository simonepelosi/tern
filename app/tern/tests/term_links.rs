//! Which clicks open a file path in terminal output, and which stay the
//! terminal's: real presses on a grid showing marked output, so the shell's
//! prompt and startup notices don't matter.

use serde_json::Value;
use stencil_harness::{Session, Viewport};
use stencil_math::Vec2;
use stencil_platform::{DragData, DropOp, Event, Modifiers, ScrollPhase, SwipeDirection};
use stencil_window::{
	App, Doc, Lent,
	system::{HasSystem as _, Notification},
};
use tern::{settings::LinkClick, view::Tern};

/// A point on the output's top row, inside what it starts with.
const AT: &str = "60 58";

/// Where the fingers are: in the pane, off the path.
const FINGERS: Vec2 = Vec2::new(60.0, 400.0);

struct Window {
	session: Session<Tern>,
	/// Holds `src/main.rs` and `notes.txt`; the pane's directory.
	dir:     tempfile::TempDir,
}

impl Window {
	fn new(name: &str, clicks: LinkClick) -> Self {
		let dir = tempfile::tempdir().expect("a folder");
		std::fs::create_dir(dir.path().join("src")).expect("a folder in it");
		std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").expect("a file");
		std::fs::write(dir.path().join("notes.txt"), "notes\n").expect("a file");
		let args = vec![String::from("--dir"), dir.path().to_string_lossy().into_owned()];
		let mut session = Session::<Tern>::new(args).expect("a GPU and a boot");
		let viewport = Viewport { width: 1280.0, height: 800.0, scale: 1.0 };
		session
			.open(name, dir.path().join("shots"), viewport, false, "")
			.expect("tern boots");
		session.app().session.settings.link_click = clicks;
		let mut window = Self { session, dir };
		window.run("ready");
		window
	}

	/// Runs control line `line`; panics on an error.
	fn run(&mut self, line: &str) -> Option<Value> {
		let (result, _) = self.session.control(line);
		result.unwrap_or_else(|e| panic!("{line}: {e}"))
	}

	/// The path of `src/main.rs`.
	fn main(&self) -> String {
		dunce::canonicalize(self.dir.path().join("src/main.rs"))
			.expect("the main file")
			.to_string_lossy()
			.into_owned()
	}

	/// Clears the grid and shows `text` from its top row, as a running
	/// command's output.
	fn show(&mut self, text: &str) {
		// `feed` interprets \a and \e, including in Windows directory names.
		#[cfg(windows)]
		let text = text.replace('\\', "/");
		self.feed(&format!("\\e[2J\\e[H\\e]133;C\\a{text}"));
	}

	fn feed(&mut self, bytes: &str) {
		let file = self.dir.path().join("output");
		std::fs::write(&file, bytes).expect("write terminal output");
		self.run(&format!("feed {:?}", file.to_str().expect("a UTF-8 path")));
	}

	/// The path underlined under the pointer, after moving it to [`AT`].
	fn hovered(&mut self) -> Option<String> {
		self.run(&format!("move {AT}"));
		self.run("link-read");
		let link = &self.run("state").expect("a state")["term_link"];
		(link["underlined"] == true).then(|| link["path"].as_str().expect("a path").to_owned())
	}

	/// The files open in blocks once every click had its time.
	fn opened(&mut self) -> Vec<String> {
		// A ⌘-click opens when its existence check answers, if that is within
		// the click's window: settle it before the wait runs app time past that
		// window faster than the check runs.
		self.run("link-read");
		let double_click = stencil_platform::double_click_time().as_millis();
		self.run(&format!("wait {}", double_click + 600));
		self.run("link-read");
		self.run("state").expect("a state")["file_blocks"]
			.as_array()
			.expect("the file blocks")
			.iter()
			.map(|block| block["path"].as_str().expect("a path").to_owned())
			.collect()
	}

	/// Switches the single lens to Raw and returns a point on its first
	/// character.
	#[cfg(unix)]
	fn lens_raw_point(&mut self) -> String {
		self.run("hover .sf-block");
		self.run("click .sf-block-opt:last-child");
		let ui = &mut self.session.app().ui;
		let mini = ui
			.query_all(".sf-block[data-view=raw] .tv-mini")
			.expect("valid selector");
		let [mini] = mini.as_slice() else {
			panic!("expected one Raw terminal, got {mini:?}");
		};
		let r = ui.rect(*mini).raw();
		// In the first row: the output's newline leaves an empty one below.
		format!("{} {}", r.x + 5.0, r.y + 5.0)
	}

	/// Host event `event`, as the window hands it over: to the extensions,
	/// then the document.
	fn host(&mut self, event: Event) {
		let app = self.session.app();
		let left = Tern::extensions::<Tern>().host_event(None, Lent::new(app), event);
		match left {
			Ok(_) => {},
			Err(Event::Menu(id)) => app.menu_action(&id),
			Err(event) => {
				let input = stencil_window::translate(event).expect("input");
				app.ui().handle_input(input);
			},
		}
	}

	/// The focused terminal's selection.
	fn selected(&mut self) -> Value {
		self.run("state").expect("a state")["focused"]["selection"].clone()
	}
}

/// Three fingers moving `(dx, dy)` across the trackpad, from landing to
/// lifting.
fn fingers(dx: f64, dy: f64) -> [Event; 3] {
	[(0.0, 0.0, ScrollPhase::Began), (dx, dy, ScrollPhase::Changed), (0.0, 0.0, ScrollPhase::Ended)]
		.map(|(dx, dy, phase)| Event::FingerSwipe { pos: FINGERS, dx, dy, phase })
}

/// Three fingers claiming a swipe down (the tab peek), `dy` points so far and
/// barely moving.
fn claimed(dy: f64) -> [Event; 3] {
	[(0.0, ScrollPhase::Began), (dy, ScrollPhase::Changed), (1.0, ScrollPhase::Changed)]
		.map(|(dy, phase)| Event::FingerSwipe { pos: FINGERS, dx: 0.0, dy, phase })
}

const LIFT: Event =
	Event::FingerSwipe { pos: FINGERS, dx: 0.0, dy: 0.0, phase: ScrollPhase::Ended };

/// Whether the file of a clicked path still opens when `events` follow the
/// click, with Three-finger swipes on or off (`swipes`).
fn opens_despite(events: impl IntoIterator<Item = Event>, swipes: bool) -> bool {
	opens_after(swipes, |window| events.into_iter().for_each(|event| window.host(event)))
}

/// [`opens_despite`], for what `then` does after the click.
fn opens_after(swipes: bool, then: impl FnOnce(&mut Window)) -> bool {
	let mut window = Window::new("term-links-elsewhere", LinkClick::Click);
	let app = window.session.app();
	app.session.settings.three_finger_swipes = swipes;
	app.render();
	let main = window.main();
	window.show(&format!("{main}:1:4 is here"));
	assert_eq!(window.hovered(), Some(main));
	window.run(&format!("click {AT}"));
	then(&mut window);
	!window.opened().is_empty()
}

#[test]
fn a_click_on_a_file_path_follows_the_open_links_with_setting() {
	for clicks in [LinkClick::Click, LinkClick::Command] {
		let mut window = Window::new("term-links-setting", clicks);
		let main = window.main();
		window.show(&format!("{main}:1:4 is here"));
		let plain = (clicks == LinkClick::Click).then(|| main.clone());
		assert_eq!(window.hovered(), plain, "{clicks:?}: the underline");
		window.run(&format!("click {AT}"));
		assert_eq!(window.opened(), Vec::from_iter(plain), "{clicks:?}: a click");
		if clicks == LinkClick::Command {
			window.run(&format!("click {AT} meta"));
			assert_eq!(window.opened(), [main], "{clicks:?}: with the modifier");
		}
	}
}

#[cfg(unix)]
#[test]
fn raw_command_output_opens_a_listed_file_with_the_modifier() {
	let mut window = Window::new("term-links-lens-raw", LinkClick::Command);
	window.run("run \"ls -1 notes.txt\" done");
	window.run("run \"cd src\" done");
	let at = window.lens_raw_point();
	window.run(&format!("click {at}"));
	assert!(window.opened().is_empty(), "a plain click must not open");
	window.run(&format!("click {at} meta"));
	let notes = dunce::canonicalize(window.dir.path().join("notes.txt")).expect("the listed file");
	assert_eq!(window.opened(), [notes.to_string_lossy()]);
}

#[cfg(unix)]
#[test]
fn raw_command_output_keeps_double_click_selection_when_plain_links_are_on() {
	let mut window = Window::new("term-links-lens-plain", LinkClick::Click);
	window.run("run \"ls -1 ./src/main.rs\" done");
	let at = window.lens_raw_point();
	window.run(&format!("dblclick {at}"));
	assert!(window.opened().is_empty(), "a double click must not open");
	assert!(!stencil_ui::input::selection_text(&window.session.app().ui).is_empty());
	window.run(&format!("click {at}"));
	assert_eq!(window.opened(), [window.main()]);
}

#[test]
fn other_presses_on_a_file_path_stay_the_terminals() {
	let mut window = Window::new("term-links-gestures", LinkClick::Click);
	// One terminal word regardless of the temp directory or drive prefix.
	let main = "src/main.rs";
	let none = Vec::<String>::new();

	window.show(&format!("{main} is here"));
	assert_eq!(window.hovered(), Some(window.main()));
	window.run(&format!("dblclick {AT}"));
	assert_eq!(window.opened(), none, "a double click");
	assert_eq!(window.selected(), main, "it selects the path");

	for line in [&format!("down {AT}"), "move 90 58", "up 90 58"] {
		window.run(line);
	}
	assert_eq!(window.opened(), none, "a drag");
	let dragged = window.selected();
	let dragged = dragged.as_str().expect("the drag selects");
	assert!(!dragged.is_empty() && main.contains(dragged), "{dragged:?}");

	window.run(&format!("click {AT} shift"));
	assert_eq!(window.opened(), none, "⇧ extends the selection");

	// A program tracking the mouse gets the click.
	window.feed("\\e[?1000h\\e[?1006h");
	assert_eq!(window.hovered(), None, "a tracking program");
	window.run(&format!("click {AT}"));
	assert_eq!(window.opened(), none, "a tracking program");
	window.feed("\\e[?1000l\\e[?1006l");

	// In the command being typed a click places the caret.
	window.feed(&format!("\\e[?25h\\e[2J\\e[H\\e]133;D;0\\a\\e]133;A\\a$ \\e]133;B\\a{main}"));
	assert_eq!(window.hovered(), None, "a command being typed");
	window.run(&format!("click {AT}"));
	assert_eq!(window.opened(), none, "a command being typed");
}

#[test]
fn a_click_gives_way_to_what_the_user_does_next() {
	let none = Vec::<String>::new();
	for next in ["type \"a\"", "commit \"a\"", "key Escape", "click 60 400"] {
		let mut window = Window::new("term-links-next", LinkClick::Click);
		let main = window.main();
		window.show(&format!("{main}:1:4 is here"));
		assert_eq!(window.hovered(), Some(main));
		window.run(&format!("click {AT}"));
		window.run(next);
		assert_eq!(window.opened(), none, "{next}");
	}

	// Another tab comes to the front without a key or a press.
	let mut window = Window::new("term-links-away", LinkClick::Click);
	let main = window.main();
	window.show(&format!("{main}:1:4 is here"));
	assert_eq!(window.hovered(), Some(main));
	window.run(&format!("click {AT}"));
	let tern = window.session.app();
	tern.session.new_tab();
	let focus = tern.session.focus_id();
	assert_eq!(window.opened(), none, "a tab switch");
	assert_eq!(window.session.app().session.focus_id(), focus, "the new tab keeps the focus");
}

/// What the user does without a press or key in the window takes the click
/// back too.
#[test]
fn a_click_gives_way_to_what_comes_without_a_press_or_key() {
	let pos = FINGERS;
	let text = DragData { text: Some(String::from("dropped")), ..DragData::default() };
	let cases = [
		("a menu's Settings", vec![Event::Menu(String::from("settings"))]),
		("a drop", vec![Event::Drop { pos, data: text, op: DropOp::Copy }]),
		("a swipe", vec![Event::Swipe { pos, direction: SwipeDirection::Down }]),
		("three fingers swiping", fingers(0.0, 300.0).into()),
		("three fingers still swiping", claimed(300.0).into()),
		("three fingers leaving the tab peek open", [&claimed(100.0)[..], &[LIFT]].concat()),
		("a clicked notification", vec![Event::NotificationClicked {
			id:     String::from("carly"),
			action: None,
		}]),
	];
	let mut opened = Vec::new();
	for (what, events) in cases {
		if opens_despite(events, true) {
			opened.push(what);
		}
	}
	// The command reaches the app without a host event.
	let command = opens_after(true, |window| {
		let id = String::from("carly");
		let posted = Notification { id, ..Notification::default() };
		window.session.app().system().notify(posted);
		window.run("notification-click carly");
	});
	if command {
		opened.push("the notification-click command");
	}
	assert!(opened.is_empty(), "the file opened after {opened:?}");
}

/// Three fingers on the trackpad that make no swipe leave the click alone.
#[test]
fn a_click_outlasts_fingers_that_make_no_swipe() {
	let pos = FINGERS;
	let discrete = |direction| Event::Swipe { pos, direction };
	let scroll = |dy, phase| Event::Scroll {
		pos,
		dx: 0.0,
		dy,
		precise: true,
		phase,
		momentum: ScrollPhase::None,
		mods: Modifiers::default(),
	};
	// A palm beside the two scrolling fingers makes the third touch.
	let scrolling = |touches: Vec<Event>| {
		let mut events = vec![scroll(-10.0, ScrollPhase::Began), scroll(-40.0, ScrollPhase::Changed)];
		events.extend(touches);
		events.push(scroll(0.0, ScrollPhase::Ended));
		events
	};
	// Its motion may arrive before the first scroll step.
	let palm_first = [&claimed(300.0)[..], &[
		scroll(-10.0, ScrollPhase::Began),
		scroll(0.0, ScrollPhase::Ended),
		LIFT,
	]]
	.concat();
	let cases = [
		("a palm moving before a scroll", palm_first, true),
		("a swipe lifted short", [&claimed(26.0)[..], &[LIFT]].concat(), true),
		("a swipe with nowhere to go", fingers(0.0, -300.0).into(), true),
		("a discrete swipe with no peek to close", vec![discrete(SwipeDirection::Up)], true),
		("a discrete swipe with no other tab", vec![discrete(SwipeDirection::Left)], true),
		("a palm moving during a scroll", scrolling(fingers(0.0, 300.0).into()), true),
		("a discrete swipe during a scroll", scrolling(vec![discrete(SwipeDirection::Down)]), true),
		("a short move", fingers(0.0, -10.0).into(), true),
		("a diagonal move", fingers(-200.0, -200.0).into(), true),
		("three fingers with swipes off", fingers(0.0, 300.0).into(), false),
		("a discrete swipe with swipes off", vec![discrete(SwipeDirection::Down)], false),
	];
	let mut dropped = Vec::new();
	for (what, events, swipes) in cases {
		if !opens_despite(events, swipes) {
			dropped.push(what);
		}
	}
	assert!(dropped.is_empty(), "the file did not open after {dropped:?}");
}

#[test]
fn a_bare_word_naming_a_file_opens_only_with_the_modifier() {
	let mut window = Window::new("term-links-bare", LinkClick::Click);
	window.show("notes.txt");
	assert_eq!(window.hovered(), None);
	window.run(&format!("click {AT}"));
	assert_eq!(window.opened(), Vec::<String>::new());
	window.run(&format!("click {AT} meta"));
	assert_eq!(window.opened().len(), 1);
}

#[test]
fn a_quoted_name_needs_no_folder_or_modifier() {
	let mut window = Window::new("term-links-quoted", LinkClick::Click);
	window.show(r#""late notes.txt""#);
	assert_eq!(window.hovered(), None);
	let late = window.dir.path().join("late notes.txt");
	std::fs::write(&late, "").expect("a file with spaces");
	window.run("move 60 400");
	let late = dunce::canonicalize(late).unwrap();
	assert_eq!(window.hovered(), Some(late.to_string_lossy().into_owned()));

	window.show(r#""notes.txt""#);
	let notes = dunce::canonicalize(window.dir.path().join("notes.txt")).unwrap();
	let notes = notes.to_string_lossy().into_owned();
	assert_eq!(window.hovered().as_ref(), Some(&notes));
	window.run(&format!("click {AT}"));
	assert_eq!(window.opened(), [notes]);
}

#[test]
fn a_path_is_looked_up_again_once_the_pointer_left_it() {
	let mut window = Window::new("term-links-later", LinkClick::Click);
	let late = window.main().replace("main.rs", "late.rs");
	window.show(&late);
	assert_eq!(window.hovered(), None);
	std::fs::write(&late, "").expect("the file, written later");
	window.run("move 60 400");
	assert_eq!(window.hovered(), Some(late));
}

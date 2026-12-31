//! The questions a phone asks before something is lost: a long one is read
//! whole by scrolling it, over buttons that stay in reach.

use std::path::PathBuf;

use stencil_git::{ops::Op, repos::Place};
use stencil_ui::{
	Document, InputEvent, Modifiers, NodeId, Pointer, PointerButton, PointerType, TextPos,
};
use stencil_window::Doc;
use tern::{
	session::Session,
	settings::Settings,
	view::{Tern, git, phone, term_run},
};

const FINGER: Pointer =
	Pointer { kind: PointerType::Touch, id: 1, pressure: 0.5, ..Pointer::MOUSE };

/// The bottom sheet, git's action sheet and the terminal's: each one's
/// scroller, title, details, red answer and Cancel.
const KINDS: [(&str, [&str; 5]); 3] = [
	("sheet", [".ps-body", ".ps-title", ".kp-confirm-s", ".ps-row.bad", ".ps-cancel"]),
	("git", [".gp-cq", ".gp-ct", ".gp-cb", ".gp-ca.bad", ".gp-cancelb"]),
	("term", [".ta-cf-head", ".ta-cf-t", ".ta-cf-m", ".ta-cf-act", ".ta-cf-cancel"]),
];

/// Tern as a phone shows it.
struct Phone {
	app: Tern,
	now: f64,
}

impl Phone {
	fn new() -> Self {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(390.0, 844.0, 1.0);
		phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		Self { app, now: 0.0 }
	}

	/// Lets `frames` frames pass, 50 ms apart.
	fn pass(&mut self, frames: u32) {
		for _ in 0..frames {
			self.now += 50.0;
			Doc::tick(&mut self.app, self.now);
			stencil_window::update(&mut self.app, self.now);
		}
	}

	/// Asks about `name` on a `w` × `h` px screen. The bottom sheet words its
	/// own details; the others take `details`.
	fn ask(&mut self, kind: &str, (w, h): (f32, f32), name: &str, details: &str) {
		let app = &mut self.app;
		app.ui.set_viewport(w, h, 1.0);
		let origin = git::Origin::repo(Place::local(PathBuf::from("/tmp")));
		match kind {
			"sheet" => git::changes::confirm_discard(app, &origin, &[name.to_owned()]),
			"git" => ask_git(app, origin, name, details, name, "Keep it"),
			_ => {
				let c = term_run::Confirm::new(name, "Clear", |_: &mut Tern| {}).machine(details);
				term_run::confirm(app, c);
			},
		}
		self.pass(20);
	}

	/// The one element `selector` matches.
	fn one(&self, selector: &str) -> NodeId {
		let [node] = self.app.ui.query_all(selector).expect("a selector")[..] else {
			panic!("one {selector}");
		};
		node
	}

	/// Puts a finger down at `x`, `y`, drags it `up` px up and lifts it.
	fn drag(&mut self, x: f32, y: f32, up: f32) {
		let (button, pointer, mods) = (PointerButton::Primary, FINGER, Modifiers::default());
		let ui = &mut self.app.ui;
		ui.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
		self.pass(1);
		if up > 0.0 {
			for part in [0.25, 0.5, 0.75, 1.0] {
				let y = y - up * part;
				let ui = &mut self.app.ui;
				ui.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
				self.pass(1);
			}
		}
		let ui = &mut self.app.ui;
		ui.handle_input(InputEvent::PointerUp { x, y: y - up, button, pointer, mods });
		self.pass(20);
	}
}

/// Asks in git's action sheet, with a red `action` and a `safer` one.
fn ask_git(
	app: &mut Tern,
	origin: git::Origin,
	title: &str,
	body: &str,
	action: &str,
	safer: &str,
) {
	let tag = || Op::DeleteTag(String::from("v1"));
	git::pages::confirm(app, git::pages::Confirm {
		title:  title.to_owned(),
		body:   body.to_owned(),
		lines:  Vec::new(),
		action: action.to_owned(),
		op:     (origin, tag()),
		safer:  Some((safer.to_owned(), tag())),
	});
}

/// Whether `node`'s text is laid out to its last character, inside its box.
fn whole(ui: &Document, node: NodeId) -> bool {
	let mut text = node;
	while let Some(&child) = ui.children(text).last() {
		text = child;
	}
	let len = ui.text_content(text).len();
	let chars = ui.char_rects(TextPos::new(ui, text, 0), TextPos::new(ui, text, len));
	let room = ui.rect_now(node).raw();
	chars.last().is_some_and(|(_, range, _)| range.end == len)
		&& chars.iter().all(|(_, _, r)| {
			r.x >= room.x - 0.5
				&& r.right() <= room.right() + 0.5
				&& r.y >= room.y - 0.5
				&& r.bottom() <= room.bottom() + 0.5
		})
}

/// Panics unless a finger reaches all of `buttons` on a `w` × `h` px screen.
#[track_caller]
fn assert_in_reach(ui: &Document, buttons: &[NodeId], (w, h): (f32, f32), at: &str) {
	for &button in buttons {
		let r = ui.rect_now(button).raw();
		assert!(
			r.x >= 0.0 && r.right() <= w && r.y >= 0.0 && r.bottom() <= h,
			"{at}: a button at {r:?} is off the screen"
		);
		let c = r.center();
		assert!(
			ui.hit_test(c.x, c.y)
				.is_some_and(|hit| ui.inclusive_ancestors(hit).any(|n| n == button)),
			"{at}: the button at {r:?} is covered"
		);
	}
}

#[test]
fn a_long_confirmation_scrolls_whole_over_its_buttons() {
	let long = "a_name_without_a_break_".repeat(70);
	let mut phone = Phone::new();
	for size in [(320.0, 568.0), (390.0, 844.0), (568.0, 320.0)] {
		for (kind, parts) in KINDS {
			let at = format!("{kind} at {size:?}");
			phone.ask(kind, size, &long, &long);
			let [scroller, title, details, action, cancel] = parts.map(|s| phone.one(s));
			let mut buttons = vec![action, cancel];
			if kind == "git" {
				buttons.push(phone.one(".gp-ca:not(.bad):not(.gp-cancelb)"));
			}
			let ui = &phone.app.ui;
			for text in [title, details] {
				assert!(whole(ui, text), "{at} cuts its text");
				let r = ui.rect_now(text).raw();
				assert!(r.x >= 0.0 && r.right() <= size.0, "{at}: {r:?} is wider than the screen");
			}
			let room = ui.rect_now(scroller).raw();
			let over = ui.rect_now(action).raw().y;
			let top = ui.rect_now(title).raw().y;
			assert!(room.y >= 0.0 && top >= room.y, "{at} opens past its start");
			assert_in_reach(ui, &buttons, size, &at);

			let end = |phone: &Phone| phone.app.ui.rect_now(details).raw().bottom();
			assert!(end(&phone) > over, "{at}: the text is not long enough to scroll");
			let half = (over - room.y) / 2.0;
			for _ in 0..60 {
				if end(&phone) <= over + 0.5 {
					break;
				}
				phone.drag(room.center().x, room.y + half, half);
			}
			let end = end(&phone);
			assert!(end <= over + 0.5, "{at}: the end at {end} stays under the answer at {over}");
			assert_in_reach(&phone.app.ui, &buttons, size, &at);

			let c = phone.app.ui.rect_now(cancel).raw().center();
			phone.drag(c.x, c.y, 0.0);
			let left = phone.app.ui.query_all(parts[4]).expect("a selector");
			assert!(left.is_empty(), "{at}: Cancel leaves the question up");
		}
	}
}

#[test]
fn a_short_confirmation_has_nothing_to_scroll() {
	let mut phone = Phone::new();
	for (kind, parts) in KINDS {
		phone.ask(kind, (320.0, 568.0), "notes.txt", "This can't be undone.");
		let [scroller, _, details, action, cancel] = parts.map(|s| phone.one(s));
		let ui = &phone.app.ui;
		let hidden = ui.max_scroll(scroller)[1];
		// The bottom sheet is laid out at Large and shows its page's height.
		assert!(kind == "sheet" || hidden < 1.0, "{kind}: {hidden} px are hidden");
		let gap = ui.rect_now(action).raw().y - ui.rect_now(details).raw().bottom();
		assert!((0.0..48.0).contains(&gap), "{kind}: {gap} px over the answer");
		let c = ui.rect_now(cancel).raw().center();
		phone.drag(c.x, c.y, 0.0);
	}
}

/// The safer answer is named nowhere else in the sheet.
#[test]
fn git_answers_of_three_lines_show_whole() {
	let mut phone = Phone::new();
	let origin = git::Origin::repo(Place::local(PathBuf::from("/tmp")));
	let action = "Delete origin/feature/phone-confirmation-sheets";
	let safer = "Réinitialiser en conservant mes modifications, y compris celles qui ne sont pas \
	             encore indexées";
	ask_git(&mut phone.app, origin, "Delete it?", "Gone.", action, safer);
	phone.pass(20);
	let answers = [".gp-ca.bad", ".gp-ca:not(.bad):not(.gp-cancelb)"].map(|s| phone.one(s));
	let ui = &phone.app.ui;
	let cut: Vec<_> = answers
		.into_iter()
		.filter(|&answer| !whole(ui, answer))
		.map(|answer| ui.text_content(answer))
		.collect();
	assert!(cut.is_empty(), "cut: {cut:?}");
}

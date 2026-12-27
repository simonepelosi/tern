//! Text dragged over in a chat: held past the transcript's edge, the pane
//! scrolls that way and the selection follows into what scrolls in.

use super::{
	folds::{Chat, lines},
	*,
};

/// How long the pointer is held still past an edge (ms).
const HOLD_MS: f64 = 1500.0;

/// Fewest lines a hold scrolls in.
const SCROLLED: usize = 5;

impl Chat {
	/// A chat with a box of 60 lines showing `rows` of them amid its text,
	/// scrolled so the box's top is `y` or more down the window, and the box.
	fn with_box(rows: usize, y: f32) -> (Self, NodeId) {
		let mut nodes = vec![serde_json::json!({"id": "box", "k": "scroll",
			"p": {"max": {"h": format!("{rows}lines")}}, "c": lines("in", 60)})];
		nodes.extend(lines("below", 100));
		let mut chat = Self::new(100, nodes);
		let inner = loop {
			chat.scroll_by(5);
			let found = chat
				.app
				.ui
				.query_all("[data-id='box'] > .sf-scroll-view")
				.unwrap();
			if let Some(&inner) = found.first()
				&& chat.app.ui.rect_now(inner).raw().y > y
			{
				break inner;
			}
		};
		chat.play(300.0);
		(chat, inner)
	}

	fn drag_to(&mut self, x: f32, y: f32) {
		self.input(InputEvent::PointerMove {
			x,
			y,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	/// Presses the primary button on the text at (`x`, `y`).
	fn grab(&mut self, x: f32, y: f32) {
		self.drag_to(x, y);
		self.input(InputEvent::PointerDown {
			x,
			y,
			button: PointerButton::Primary,
			clicks: 1,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	fn let_go(&mut self, x: f32, y: f32) {
		self.input(InputEvent::PointerUp {
			x,
			y,
			button: PointerButton::Primary,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	/// The transcript's visible top and bottom, and an x over its text.
	fn view(&self) -> (f32, f32, f32) {
		let ui = &self.app.ui;
		let rows = ui.rect_now(self.el(".tv-rows")).raw();
		let dock = ui.rect_now(self.el(".tv-dock")).raw();
		let text = ui.rect_now(self.el(".sf-main")).raw();
		(rows.y, dock.y, text.x + 40.0)
	}

	/// The numbers of the `above` lines the selection holds.
	fn selected(&self) -> Vec<usize> {
		stencil_ui::input::selection_text(&self.app.ui)
			.lines()
			.filter_map(|line| line.rsplit(' ').next()?.parse().ok())
			.collect()
	}
}

/// The selection is one run of lines without gaps.
fn assert_run(lines: &[usize]) {
	assert!(lines.array_windows().all(|&[a, b]| b == a + 1), "a run without gaps: {lines:?}");
}

#[test]
fn a_drag_held_above_a_chat_scrolls_back_and_selects_what_scrolls_in() {
	let mut chat = Chat::new(300, Vec::new());
	let (top, bottom, x) = chat.view();
	chat.grab(x, f32::midpoint(top, bottom));
	chat.drag_to(x, top + 4.0);
	let shown = chat.selected();
	chat.drag_to(x, top - 12.0);
	chat.play(HOLD_MS);
	let held = chat.selected();
	assert_run(&held);
	assert!(held[0] + SCROLLED < shown[0], "from line {} on, past {}", held[0], shown[0]);
	assert_eq!(held.last(), shown.last(), "the pressed end stays");

	// Back inside, it rests; let go past the edge, it does too.
	chat.drag_to(x, bottom - 60.0);
	chat.play(100.0);
	let inside = chat.selected();
	chat.play(HOLD_MS);
	assert_eq!(chat.selected(), inside, "inside the edges nothing scrolls");
	chat.drag_to(x, top - 12.0);
	chat.play(200.0);
	chat.let_go(x, top - 12.0);
	let done = chat.selected();
	let main = chat.app.ui.rect_now(chat.el(".sf-main")).raw().y;
	chat.play(HOLD_MS);
	assert_eq!(chat.selected(), done);
	assert_eq!(chat.app.ui.rect_now(chat.el(".sf-main")).raw().y, main, "the release ends it");
}

#[test]
fn a_drag_held_below_a_chat_scrolls_on_and_selects_what_scrolls_in() {
	let mut chat = Chat::new(300, Vec::new());
	chat.scroll_by(200);
	chat.play(300.0);
	let (top, bottom, x) = chat.view();
	chat.grab(x, f32::midpoint(top, bottom));
	chat.drag_to(x, bottom - 4.0);
	let shown = chat.selected();
	chat.drag_to(x, bottom + 12.0);
	chat.play(HOLD_MS);
	let held = chat.selected();
	assert_run(&held);
	assert_eq!(held.first(), shown.first(), "the pressed end stays");
	let (last, was) = (held[held.len() - 1], shown[shown.len() - 1]);
	assert!(last > was + SCROLLED, "to line {last}, past {was}");
}

#[test]
fn a_drag_past_a_box_that_scrolls_itself_scrolls_the_chat_only_once_it_ends() {
	let (mut chat, inner) = Chat::with_box(6, 200.0);
	let (_, bottom, _) = chat.view();
	let rect = chat.app.ui.rect_now(inner).raw();
	assert!(rect.bottom() < bottom, "the box shows whole: {rect:?}");
	chat.grab(rect.x + 20.0, rect.y + 10.0);
	chat.drag_to(rect.x + 20.0, bottom + 12.0);
	let at = |chat: &Chat| chat.app.ui.node(inner).scroll[1];
	let end = chat.app.ui.max_scroll(inner)[1];
	chat.play(64.0);
	assert!(at(&chat) > 0.0 && at(&chat) < end, "the box scrolls");
	assert_eq!(chat.app.ui.rect_now(inner).raw().y, rect.y, "and the chat waits");
	chat.play(HOLD_MS);
	assert_eq!(at(&chat), end);
	assert!(chat.app.ui.rect_now(inner).raw().y < rect.y - 100.0, "then the chat scrolls");
}

#[test]
fn a_drag_in_a_box_running_past_the_edge_scrolls_the_chat_until_the_box_ends() {
	let (mut chat, inner) = Chat::with_box(30, 400.0);
	let (_, bottom, _) = chat.view();
	let rect = chat.app.ui.rect_now(inner).raw();
	assert!(rect.bottom() > bottom + 40.0, "the box runs past the edge: {rect:?}");
	chat.grab(rect.x + 20.0, rect.y + 10.0);
	chat.drag_to(rect.x + 20.0, bottom + 12.0);
	chat.play(HOLD_MS);
	let now = chat.app.ui.rect_now(inner).raw();
	assert!(now.bottom() <= bottom + 12.0, "the chat brings the box's end in: {now:?}");
	assert!(chat.app.ui.node(inner).scroll[1] > 0.0, "then the box scrolls");
}

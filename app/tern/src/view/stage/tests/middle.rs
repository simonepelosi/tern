//! A chat scrolled with the middle button, where the host has the gesture.

use super::{folds::Chat, *};

impl Chat {
	fn middle(&mut self, down: bool, x: f32, y: f32) {
		let (button, pointer, mods) =
			(PointerButton::Auxiliary, Pointer::MOUSE, Modifiers::default());
		self.input(if down {
			InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods }
		} else {
			InputEvent::PointerUp { x, y, button, pointer, mods }
		});
	}

	fn point(&mut self, x: f32, y: f32) {
		self.input(InputEvent::PointerMove {
			x,
			y,
			pointer: Pointer::MOUSE,
			mods: Modifiers::default(),
		});
	}

	fn text_y(&self) -> f32 {
		self.app.ui.rect_now(self.el(".sf-main")).raw().y
	}
}

#[test]
fn a_middle_click_scrolls_a_chat_even_while_its_program_tracks_the_mouse() {
	let mut chat = Chat::new(300, Vec::new());
	let mut config = *chat.app.ui.host_config();
	config.caps.middle_scroll = true;
	chat.app.ui.set_host_config(config);
	// As a ConPTY does for any program reading mouse input.
	chat.feed(b"\x1b[?1003h\x1b[?1006h");
	let rows = chat.app.ui.rect_now(chat.el(".tv-rows")).raw();
	let (x, y) = (rows.center().x, rows.center().y);

	chat.point(x, y);
	chat.middle(true, x, y);
	chat.middle(false, x, y);
	let rest = chat.text_y();
	chat.play(300.0);
	assert_eq!(chat.text_y(), rest, "it waits for the pointer to move");
	chat.point(x, y - 120.0);
	chat.play(500.0);
	let back = chat.text_y();
	assert!(back > rest + 20.0, "back through the chat: {rest} to {back}");
	chat.point(x, y + 60.0);
	chat.play(200.0);
	assert!(chat.text_y() < back, "and on again");

	chat.input(InputEvent::KeyDown {
		key:      Key::Escape,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: stencil_ui::Physical::default(),
	});
	let done = chat.text_y();
	chat.play(300.0);
	assert_eq!(chat.text_y(), done, "Esc ends it");
}

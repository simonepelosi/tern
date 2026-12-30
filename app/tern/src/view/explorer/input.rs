//! Keyboard navigation and shortcuts for the Files (Explorer) block.

use stencil_ui::{Document, Event, Key, Modifiers, NodeId};

use super::ops;
use crate::{
	session::explorer::ViewMode,
	view::{Tern, defer, keymap},
};

/// Both keys move items to the trash. Show the usual one for this keyboard.
pub(super) fn trash_key() -> &'static str {
	if keymap::names_keys(keymap::keyboard()) {
		"delete"
	} else {
		"cmd+backspace"
	}
}

/// Handles `KeyDown` synchronously on `Document` (preventing/stopping consumed
/// keys immediately) and defers the state update to `Tern`.
pub fn on_key_doc(doc: &mut Document, root: NodeId, pane_id: u64, ev: &mut Event) {
	let Some(key) = ev.key else {
		return;
	};
	let input_focused = doc
		.focused()
		.is_some_and(|f| super::views::is_input(doc, f));
	if input_focused {
		if key == Key::Escape {
			ev.prevent();
			ev.stop();
			defer(doc, move |app| {
				if let Some(view) = app
					.stage
					.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
				{
					if view.renaming.is_some() {
						ops::cancel_rename(app, pane_id);
						super::focus_content(app, pane_id);
						return;
					}
					if view.editing_path {
						view.editing_path = false;
						app.render();
						super::focus_content(app, pane_id);
						return;
					}
				}
				super::clear_filter(app, pane_id);
				super::focus_content(app, pane_id);
			});
		}
		return;
	}

	let primary = ev.mods.primary;
	let shift = ev.mods.shift;
	let alt = ev.mods.alt;
	let ql_open = doc
		.component_state::<super::views::ExplorerPane>(root)
		.is_some_and(super::views::ExplorerProps::ql_open);

	let consumed = if ql_open
		&& !primary
		&& matches!(
			key,
			Key::Escape | Key::Space | Key::Down | Key::Right | Key::Up | Key::Left | Key::Enter
		) {
		true
	} else if primary {
		matches!(
			key,
			Key::Char(
				'1' | '2'
					| '3'
					| '4'
					| 'f'
					| 'F'
					| 'l'
					| 'L'
					| '['
					| ']'
					| 'a'
					| 'A'
					| 'c'
					| 'C'
					| 'x'
					| 'X'
					| 'v'
					| 'V'
					| 'd'
					| 'D'
					| 'z'
					| 'Z'
					| 'r'
					| 'R'
					| '.'
			) | Key::Up
				| Key::Backspace
				| Key::Delete
		) || (shift && matches!(key, Key::Char('n' | 'N')))
			|| (alt && matches!(key, Key::Char('p' | 'P' | 's' | 'S')))
	} else {
		matches!(
			key,
			Key::Down
				| Key::Up
				| Key::Right
				| Key::Left
				| Key::Home
				| Key::End
				| Key::Enter
				| Key::Space
				| Key::Char('/')
				| Key::Backspace
				| Key::Delete
				| Key::F(2)
				| Key::Escape
		) || matches!(key, Key::Char(ch) if !ch.is_control() && !alt)
	};

	if consumed {
		ev.prevent();
		ev.stop();
		let mods = ev.mods;
		defer(doc, move |app| on_key(app, pane_id, key, mods));
	}
}

/// Handles `KeyDown` inside an Explorer block.
pub fn on_key(app: &mut Tern, pane_id: u64, key: Key, mods: Modifiers) {
	let primary = mods.primary;
	let shift = mods.shift;
	let alt = mods.alt;

	// Full-pane Quick Look overlay shortcuts
	let ql_open = app
		.stage
		.registered::<crate::view::explorer::ExplorerView>(pane_id)
		.is_some_and(|v| v.quicklook_open);
	if ql_open {
		match key {
			Key::Escape | Key::Space if !primary => {
				super::toggle_quicklook(app, pane_id);
				return;
			},
			Key::Down | Key::Right if !primary => {
				move_selection(app, pane_id, 1, false);
				return;
			},
			Key::Up | Key::Left if !primary => {
				move_selection(app, pane_id, -1, false);
				return;
			},
			Key::Enter if !primary => {
				if let Some(entry) = app
					.stage
					.registered::<crate::view::explorer::ExplorerView>(pane_id)
					.and_then(|v| v.primary_selected().cloned())
				{
					super::toggle_quicklook(app, pane_id);
					ops::activate_entry(app, pane_id, &entry, alt);
				}
				return;
			},
			_ => {},
		}
	}

	// Primary-modifier (⌘ / ⌃) shortcuts
	if primary {
		match key {
			Key::Char('1') => set_mode(app, pane_id, ViewMode::Grid),
			Key::Char('2') => set_mode(app, pane_id, ViewMode::List),
			Key::Char('3') => set_mode(app, pane_id, ViewMode::Columns),
			Key::Char('4') => set_mode(app, pane_id, ViewMode::Gallery),
			Key::Char('f') | Key::Char('F') => super::focus_filter(app, pane_id),
			Key::Char('l') | Key::Char('L') => super::start_path_edit(app, pane_id),
			Key::Char('[') => ops::go_back(app, pane_id),
			Key::Char(']') => ops::go_forward(app, pane_id),
			Key::Up => ops::go_up(app, pane_id),
			Key::Char('a') | Key::Char('A') => select_all(app, pane_id),
			Key::Char('c') | Key::Char('C') => ops::copy_selected(app, pane_id),
			Key::Char('x') | Key::Char('X') => ops::cut_selected(app, pane_id),
			Key::Char('v') | Key::Char('V') => ops::paste_into(app, pane_id, None),
			Key::Char('d') | Key::Char('D') => ops::duplicate_selected(app, pane_id),
			Key::Char('n') | Key::Char('N') if shift => ops::create_new(app, pane_id, true),
			Key::Char('z') | Key::Char('Z') if shift => ops::redo(app, pane_id),
			Key::Char('z') | Key::Char('Z') => ops::undo(app, pane_id),
			Key::Char('r') | Key::Char('R') => {
				if let Some(v) = app
					.stage
					.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
				{
					v.backend.refresh();
				}
				app.render();
			},
			Key::Char('.') => {
				app.session.update_explorer(pane_id, |b| {
					b.show_hidden = !b.show_hidden;
				});
				app.render();
			},
			Key::Char('p') | Key::Char('P') if alt => {
				app.session.update_explorer(pane_id, |b| {
					b.preview_open = !b.preview_open;
				});
				app.render();
			},
			Key::Backspace | Key::Delete => ops::trash_selected(app, pane_id),
			_ => return,
		}
		return;
	}

	// Unmodified navigation & actions
	let mode = app
		.session
		.pane(pane_id)
		.and_then(|p| p.explorer())
		.map_or(ViewMode::Grid, |b| b.mode);
	let tiled = app
		.stage
		.registered::<crate::view::explorer::ExplorerView>(pane_id)
		.is_some_and(|v| v.stage.tiled());

	match key {
		Key::Down | Key::Up if tiled => grid_step(app, pane_id, key == Key::Down, shift),
		Key::Down => move_selection(app, pane_id, 1, shift),
		Key::Up => move_selection(app, pane_id, -1, shift),
		Key::Right => match mode {
			ViewMode::Grid | ViewMode::Gallery => move_selection(app, pane_id, 1, shift),
			ViewMode::Columns | ViewMode::List => {
				if let Some(entry) = app
					.stage
					.registered::<crate::view::explorer::ExplorerView>(pane_id)
					.and_then(|v| v.primary_selected().cloned())
					&& entry.is_dir()
				{
					ops::navigate(app, pane_id, entry.path);
				}
			},
		},
		Key::Left => match mode {
			ViewMode::Grid | ViewMode::Gallery => move_selection(app, pane_id, -1, shift),
			ViewMode::Columns | ViewMode::List => ops::go_up(app, pane_id),
		},
		Key::Home => jump_selection(app, pane_id, true, shift),
		Key::End => jump_selection(app, pane_id, false, shift),
		Key::Enter => {
			if let Some(entry) = app
				.stage
				.registered::<crate::view::explorer::ExplorerView>(pane_id)
				.and_then(|v| v.primary_selected().cloned())
			{
				ops::activate_entry(app, pane_id, &entry, alt);
			}
		},
		Key::Space => super::toggle_quicklook(app, pane_id),
		Key::Backspace => ops::go_up(app, pane_id),
		Key::Delete => ops::trash_selected(app, pane_id),
		Key::F(2) => ops::start_rename(app, pane_id, None),
		Key::Char('/') => super::focus_filter(app, pane_id),
		Key::Escape => {
			if let Some(view) = app
				.stage
				.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
			{
				if !view.filter.is_empty() {
					super::clear_filter(app, pane_id);
				} else {
					view.selected.clear();
					app.render();
				}
			}
		},
		// Type-ahead jump by starting character
		Key::Char(ch) if !ch.is_control() && !alt => {
			type_ahead(app, pane_id, ch);
		},
		_ => {},
	}
}

fn set_mode(app: &mut Tern, pane_id: u64, mode: ViewMode) {
	app.session.update_explorer(pane_id, |b| b.mode = mode);
	app.render();
}

fn select_all(app: &mut Tern, pane_id: u64) {
	if let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	{
		view.selected.clear();
		for entry in &view.visible {
			view.selected.insert(entry.path.clone());
		}
		if view.cursor.is_none() && !view.visible.is_empty() {
			view.cursor = Some(0);
		}
	}
	app.render();
}

fn move_selection(app: &mut Tern, pane_id: u64, delta: isize, extend: bool) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	else {
		return;
	};
	let len = view.visible.len();
	if len == 0 {
		return;
	}
	let next = match view.cursor {
		Some(cur) => {
			let target = cur as isize + delta;
			target.clamp(0, (len - 1) as isize) as usize
		},
		None => {
			if delta >= 0 {
				0
			} else {
				len - 1
			}
		},
	};
	apply_cursor(view, next, extend);
	app.render();
}

fn jump_selection(app: &mut Tern, pane_id: u64, start: bool, extend: bool) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	else {
		return;
	};
	let len = view.visible.len();
	if len == 0 {
		return;
	}
	let next = if start { 0 } else { len - 1 };
	apply_cursor(view, next, extend);
	app.render();
}

fn apply_cursor(view: &mut super::ExplorerView, next: usize, extend: bool) {
	if extend {
		let anchor = view.anchor.unwrap_or(view.cursor.unwrap_or(next));
		view.anchor = Some(anchor);
		view.selected.clear();
		let (lo, hi) = if anchor <= next {
			(anchor, next)
		} else {
			(next, anchor)
		};
		for i in lo..=hi {
			if let Some(e) = view.visible.get(i) {
				view.selected.insert(e.path.clone());
			}
		}
	} else {
		view.selected.clear();
		view.anchor = Some(next);
		if let Some(e) = view.visible.get(next) {
			view.selected.insert(e.path.clone());
		}
	}
	view.cursor = Some(next);
	view.scroll_cursor_into_view = true;
}

/// Whether `name` starts with the folded `prefix`, folding the name one char at
/// a time exactly as the typed prefix was built, without allocating.
fn name_starts_with(name: &str, prefix: &str) -> bool {
	let mut name = name.chars().flat_map(stencil_i18n::search_lowercase);
	prefix.chars().all(|p| name.next() == Some(p))
}

fn type_ahead(app: &mut Tern, pane_id: u64, ch: char) {
	let now = app.ui.now;
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	else {
		return;
	};
	if now - view.type_ahead_at > 750.0 {
		view.type_ahead.clear();
	}
	view.type_ahead_at = now;
	view.type_ahead.extend(stencil_i18n::search_lowercase(ch));
	let prefix = view.type_ahead.clone();
	let found = view
		.visible
		.iter()
		.position(|e| name_starts_with(&e.name, &prefix));
	if let Some(idx) = found {
		apply_cursor(view, idx, false);
		app.render();
	}
}

/// Moves the cursor one row of tiles down (or up) as the Grid or the wrapped
/// Gallery strip shows them, keeping its column; nothing past the first and
/// last rows.
fn grid_step(app: &mut Tern, pane_id: u64, down: bool, extend: bool) {
	let Some(view) = app
		.stage
		.registered_mut::<crate::view::explorer::ExplorerView>(pane_id)
	else {
		return;
	};
	let next = match view.cursor {
		Some(cur) => view.stage.grid_step(cur, down),
		None => view
			.visible
			.len()
			.checked_sub(1)
			.map(|last| if down { 0 } else { last }),
	};
	if let Some(next) = next {
		apply_cursor(view, next, extend);
		app.render();
	}
}

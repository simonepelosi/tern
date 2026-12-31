//! Global keyboard shortcuts cheatsheet modal (`Cmd+/` / `Ctrl+Alt+/`).
//!
//! Displays live, grouped bindings read directly from [`super::keymap`] via
//! [`super::prefs::keyboard::cheatsheet_groups`], respecting user `keybinds`,
//! presets, and loaded plugins. Search filters across group names, command
//! labels, scope hints, keymap ids, and keycap labels; `Escape`, pressing the
//! toggle chord again, or clicking the backdrop dismisses the modal.

use std::rc::Rc;

use stencil_i18n::tr;
use stencil_kit::{Dialog, DialogHandle, DialogSize, Kbds, Side};
use stencil_ui::{Document, Event, EventKind, NodeId, Sheet, sheet, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	keymap::Action,
	prefs,
	prefs::keyboard::{self, PluginCommands, ShortcutGroup, ShortcutItem},
};

/// The cheatsheet's stylesheet (`styles/shortcuts.css`).
const SHEET: Sheet = sheet!("../../styles/shortcuts.css");

/// Mounted state of the keyboard shortcuts cheatsheet modal.
#[derive(Default)]
pub struct Shortcuts {
	/// The open kit dialog.
	dialog: Option<DialogHandle>,
	/// Container holding the rendered groups inside `.mdl-body`.
	list:   Option<NodeId>,
	/// Current search query.
	query:  String,
	/// Snapshot of live grouped shortcuts captured when opened.
	groups: Vec<ShortcutGroup>,
}

/// Whether the cheatsheet modal is currently open.
#[must_use]
pub fn is_open(app: &Tern) -> bool {
	app.shortcuts.dialog.is_some_and(|d| d.is_open(&app.ui))
}

/// Toggles the cheatsheet modal open or closed.
pub fn toggle(app: &mut Tern) {
	if is_open(app) {
		close(app);
	} else {
		open(app);
	}
}

/// Closes the cheatsheet modal if open.
pub fn close(app: &mut Tern) {
	if let Some(dialog) = app.shortcuts.dialog {
		dialog.close(&mut app.ui);
	}
	closed(app);
}

/// Opens the cheatsheet modal; a no-op if already open.
pub fn open(app: &mut Tern) {
	if is_open(app) {
		return;
	}
	let plugins: PluginCommands = app
		.plugins
		.commands()
		.iter()
		.map(|cmd| (Rc::from(cmd.action.as_str()), cmd.clone()))
		.collect();
	let groups = keyboard::cheatsheet_groups(&app.session.settings, &plugins, app.plugins.keys());
	app.shortcuts.groups = groups;
	app.shortcuts.query.clear();

	let scope = app.ui.body();
	let dialog = Dialog::new(tr!("core.shortcuts.title"))
		.icon(Icon::Keyboard)
		.size(DialogSize::Lg)
		.no_cancel()
		.dismiss_on_backdrop()
		.button(tr!("core.shortcuts.customize"), Side::Lead, |doc| {
			super::defer(doc, |app| {
				close(app);
				prefs::open(app, Some(prefs::Page::Keyboard));
			});
		})
		.on_close(|doc| super::defer(doc, closed))
		.open(&mut app.ui, scope);
	app.ui.add_class(dialog.card, "tn-sc-card");
	app.ui
		.attach_component_sheets(dialog.card, "tn-shortcuts", &[SHEET]);
	app.ui.on(dialog.card, EventKind::KeyDown, move |doc, ev| {
		if let Some(press) = ev.key_press()
			&& super::keys::binds(&press, &Action::Run(Command::KeyboardShortcuts))
		{
			ev.prevent();
			ev.stop();
			dialog.dismiss(doc);
		}
	});

	let mut search_node = None;
	let mut list_node = None;
	let placeholder = tr!("core.shortcuts.search_placeholder");
	ui!(patch &mut app.ui, dialog.body =>
		<div class="tn-sc-root">
			<div class="tn-sc-find">
				<i:search/>
				<input ref={&mut search_node} class="tn-sc-search" type="search"
					placeholder={placeholder}
					aria-label={tr!("core.shortcuts.search_placeholder")}
					on:input={|doc: &mut Document, ev: &mut Event| {
						let query = doc.input_value(ev.current).to_owned();
						super::defer(doc, move |app| set_query(app, query));
					}}/>
			</div>
			<div ref={&mut list_node} class="tn-sc-groups"/>
		</div>
	);

	app.shortcuts.dialog = Some(dialog);
	app.shortcuts.list = list_node;
	render_groups(app);
	if let Some(input) = search_node {
		app.ui.focus(input);
	}
	app.render();
}

/// Clears state after the dialog closes.
fn closed(app: &mut Tern) {
	app.shortcuts.dialog = None;
	app.shortcuts.list = None;
	app.shortcuts.query.clear();
	app.shortcuts.groups.clear();
}

/// Updates the search filter and re-renders the visible shortcut groups.
fn set_query(app: &mut Tern, query: String) {
	if app.shortcuts.query == query {
		return;
	}
	app.shortcuts.query = query;
	render_groups(app);
	app.render();
}

/// Whether `item` inside group `group_title` matches the lowercased filter
/// tokens in `terms`.
fn matches_query(group_title: &str, item: &ShortcutItem, terms: &[&str]) -> bool {
	if terms.is_empty() {
		return true;
	}
	let group = group_title.to_lowercase();
	let label = item.label.to_lowercase();
	let hint = item.hint.to_lowercase();
	let action = item.action.to_lowercase();
	let caps: Vec<String> = item
		.chords
		.iter()
		.map(|c| {
			c.iter()
				.map(AsRef::as_ref)
				.collect::<Vec<_>>()
				.join(" ")
				.to_lowercase()
		})
		.collect();
	terms.iter().all(|term| {
		group.contains(term)
			|| label.contains(term)
			|| hint.contains(term)
			|| action.contains(term)
			|| caps.iter().any(|c| c.contains(term))
	})
}

/// Strips a trailing raw internal action/setting identifier (such as
/// ` · goto_tab:N`) from `hint` so the shortcuts modal only shows clean,
/// human-readable copy.
fn display_hint(hint: &str) -> &str {
	let trimmed = hint.trim();
	let Some((head, tail)) = trimmed.rsplit_once(" · ") else {
		return trimmed;
	};
	let tail = tail.trim();
	let is_internal_id = !tail.is_empty()
		&& (tail.contains('_') || tail.contains(':'))
		&& tail
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-'));
	if is_internal_id {
		head.trim_end()
	} else {
		trimmed
	}
}

/// Re-renders the filtered shortcut groups into [`Shortcuts::list`].
fn render_groups(app: &mut Tern) {
	let Some(list) = app.shortcuts.list.filter(|&n| app.ui.contains(n)) else {
		return;
	};
	let query_lower = app.shortcuts.query.trim().to_lowercase();
	let terms: Vec<&str> = query_lower.split_whitespace().collect();
	let filtered: Vec<(usize, &str, Vec<&ShortcutItem>)> = app
		.shortcuts
		.groups
		.iter()
		.enumerate()
		.filter_map(|(gi, group)| {
			let items: Vec<&ShortcutItem> = group
				.items
				.iter()
				.filter(|item| matches_query(&group.title, item, &terms))
				.collect();
			(!items.is_empty()).then_some((gi, group.title.as_str(), items))
		})
		.collect();

	ui!(patch &mut app.ui, list =>
		<div class="tn-sc-groups">
			if filtered.is_empty() {
				<p class="tn-sc-empty">{tr!("core.shortcuts.no_matches")}</p>
			} else {
				for (gi, title, items) in filtered, key = format!("{gi}:{title}") {
					<section class="tn-sc-group">
						<h3 class="tn-sc-head">{title}</h3>
						<div class="tn-sc-rows">
							for item in items, key = (item.action.clone(), item.label.clone()) {
								<div class="tn-sc-row">
									<div class="tn-sc-meta">
										<span class="tn-sc-lbl">{item.label.as_str()}</span>
										if !display_hint(&item.hint).is_empty() {
											<span class="tn-sc-hint">{display_hint(&item.hint)}</span>
										}
									</div>
									<div class="tn-sc-keys">
										for (ci, chord) in item.chords.iter().enumerate(), key = ci {
											<Kbds keys={chord.as_slice()}/>
										}
									</div>
								</div>
							}
						</div>
					</section>
				}
			}
		</div>
	);
}

#[cfg(test)]
mod tests {
	use super::display_hint;

	#[test]
	fn display_hint_strips_trailing_internal_action_ids() {
		assert_eq!(
			display_hint("Record modifiers with a digit; ⌘0 shows the tenth. · goto_tab:N"),
			"Record modifiers with a digit; ⌘0 shows the tenth."
		);
		assert_eq!(display_hint("Switch directly to tab 1–9"), "Switch directly to tab 1–9");
		assert_eq!(display_hint("In browser blocks."), "In browser blocks.");
		assert_eq!(display_hint("Switch focus · In shell blocks"), "Switch focus · In shell blocks");
		assert_eq!(display_hint("Custom key row · extra_keys"), "Custom key row");
	}
}

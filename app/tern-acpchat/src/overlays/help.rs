//! `/help` (← Hermes `help.tsx`): the keyboard shortcuts and every slash
//! command, local and the agent's, in omp's hotkeys sheet
//! (`omp.overlay.hotkeys`).

use serde_json::json;
use tern_sdk::{Key, Node, ui};

use crate::{
	msg::Msg,
	overlay::{Action, Button, Overlay, Step, actions_row},
	overlays::completion::Command,
};

/// The help sheet's key.
pub const KEY: &str = "help";

/// A group of shortcuts: its stable id, title key and `(keys, action)` rows.
type Group = (&'static str, &'static str, &'static [(&'static [&'static str], &'static str)]);

/// The shortcuts the chat handles, by group.
const HOTKEYS: &[Group] = &[
	("Editing", "overlays_help.editing", &[
		(&["enter"], "overlays_help.send_message"),
		(&["ctrl+enter", "ctrl+q"], "overlays_help.send_after_the_turn"),
		(&["shift+enter", "alt+enter", "ctrl+j"], "overlays_help.new_line"),
		(&["up", "down"], "overlays_help.move_between_lines_browse_history"),
		(&["tab"], "overlays_help.accept_the_completion"),
		(&["alt+left", "alt+right", "alt+b", "alt+f"], "overlays_help.move_by_word"),
		(&["ctrl+a", "ctrl+e"], "overlays_help.start_end_of_line"),
		(&["ctrl+w", "alt+backspace"], "overlays_help.delete_word_backwards"),
		(&["ctrl+u"], "overlays_help.delete_to_start_of_line"),
		(&["alt+d"], "overlays_help.delete_word_forward"),
		(&["ctrl+k"], "overlays_help.delete_to_end_of_line"),
		(&["ctrl+y"], "overlays_help.paste_the_last_deleted_text"),
		(&["ctrl+z", "ctrl+_", "shift+ctrl+z"], "overlays_help.undo_redo"),
		(&["ctrl+v"], "overlays_help.paste_text_or_an_image"),
		(&["ctrl+r"], "overlays_help.search_prompt_history"),
	]),
	("Control", "overlays_help.control", &[
		(&["escape"], "overlays_help.close_the_completion_stop_the_turn"),
		(&["escape"], "overlays_help.clear_the_draft_twice"),
		(&["alt+m"], "overlays_help.switch_mode"),
		(&["alt+p"], "overlays_help.switch_model"),
		(&["shift+tab", "alt+t"], "overlays_help.change_thinking_level"),
		(&["ctrl+o"], "overlays_help.show_every_tool_output"),
		(&["ctrl+t"], "overlays_help.show_hide_the_to_do_list"),
		(&["alt+up"], "overlays_help.edit_the_last_queued_prompt"),
		(&["?"], "overlays_help.show_shortcuts_empty_prompt"),
		(&["ctrl+c"], "overlays_help.clear_the_draft_stop_exit_twice"),
		(&["ctrl+d"], "overlays_help.exit_empty_prompt"),
	]),
];

/// The help sheet.
pub struct Help {
	/// Local commands, then the agent's.
	commands: Vec<Command>,
	/// The agent's name, heading its commands.
	agent:    String,
	/// How many of `commands` are local.
	local:    usize,
}

impl Help {
	/// The sheet listing `local` commands and `agent`'s.
	pub fn new(local: Vec<Command>, agent: &str, theirs: Vec<Command>) -> Self {
		let count = local.len();
		let mut commands = local;
		commands.extend(theirs);
		Self { commands, agent: agent.to_owned(), local: count }
	}
}

/// A key/action table.
fn table(head: &str, rows: Vec<serde_json::Value>) -> Node<Msg> {
	ui::node("table")
		.key("table")
		.role("omp.hotkeys.table")
		.prop(
			"cols",
			json!([{"head": head, "id": "keys"}, {"grow": 1, "head": stencil_i18n::tr!("overlays_help.action").into_owned(), "id": "action"}]),
		)
		.prop("rows", rows)
}

impl Overlay for Help {
	fn key(&self) -> &str {
		KEY
	}

	fn node(&self, _id: &str) -> Node<Msg> {
		let keys = HOTKEYS.iter().map(|(id, title, rows)| {
			let rows = rows
				.iter()
				.enumerate()
				.map(|(i, (keys, action))| {
					let mut spans = Vec::new();
					for (j, k) in keys.iter().enumerate() {
						if j > 0 {
							spans.push(json!({"s": "dim", "t": " "}));
						}
						spans.push(json!({"s": "key", "t": k}));
					}
					json!({"id": i.to_string(), "cells": {"keys": spans, "action": [{"t": stencil_i18n::tr!(action)}]}})
				})
				.collect();
			ui::section()
				.head(stencil_i18n::tr!(*title).into_owned())
				.key(format!("keys-{id}"))
				.role("omp.hotkeys.group")
				.child(table(&stencil_i18n::tr!("overlays_help.key"), rows))
		});
		let (local, theirs) = self.commands.split_at(self.local);
		let commands = [("Tern", local), (self.agent.as_str(), theirs)]
			.into_iter()
			.filter(|(_, list)| !list.is_empty())
			.map(|(group, list)| {
				let rows = list
					.iter()
					.enumerate()
					.map(|(i, Command { name, about, .. })| {
						json!({
							"id": i.to_string(),
							"cells": {"keys": [{"s": "", "t": format!("/{name}")}], "action": [{"t": about}]},
						})
					})
					.collect();
				ui::section()
					.head(group)
					.key(format!("cmd-{group}"))
					.role("omp.hotkeys.group")
					.child(table(&stencil_i18n::tr!("overlays_help.command"), rows))
			});
		ui::overlay()
			.anchor(ui::Anchor::Center)
			.head(stencil_i18n::tr!("overlays_help.commands_and_shortcuts").into_owned())
			.size("lg")
			.modal(true)
			.key(KEY)
			.role("omp.overlay.hotkeys")
			.child(
				ui::col()
					.gap("lg")
					.key("body")
					.children(keys)
					.children(commands)
					.child(actions_row(KEY, &[Button {
						act:     "close",
						label:   &stencil_i18n::tr!("overlays_help.close"),
						keys:    &["escape"],
						hint:    "escape",
						primary: false,
					}])),
			)
			.into()
	}

	fn key_press(&mut self, key: &Key) -> Step {
		if key.is("escape") || key.is("enter") || key.is("q") {
			Step::Close
		} else {
			Step::Stay
		}
	}

	fn action(&mut self, action: Action) -> Step {
		match action {
			Action::Act(act) if act == "close" => Step::Close,
			_ => Step::Stay,
		}
	}
}

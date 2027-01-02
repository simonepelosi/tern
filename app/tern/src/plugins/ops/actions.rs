//! Palette discovery and ordinary action dispatch: Carly's `actions` and
//! `run_command` tools and `cx.actions`.

use serde_json::{Value, json};

use crate::{
	session::file::Where,
	view::{Tern, commands::Command},
};

/// The id prefix of a palette "New <title> block" row (`block:hello.counter`).
const BLOCK: &str = "block:";

/// Discovery retains unavailable rows and the direct tool's original fields.
pub fn rows(app: &Tern) -> Vec<Value> {
	let mut rows: Vec<_> = Command::ALL
		.into_iter()
		.map(|command| {
			json!({ "id": command.id(), "label": command.label(),
			"group": "Tern", "kind": "builtin" })
		})
		.collect();
	for command in app.plugins.commands() {
		rows.push(json!({ "id": command.action, "label": command.title,
			"group": command.group, "kind": "plugin", "icon": command.icon }));
	}
	// The palette's "New <title> block" rows for the current host's blocks.
	let s = &app.session;
	if let Some(host) = s.host(s.current_host()) {
		for entry in host.plugins.catalog.ready() {
			for block in entry.blocks.iter().filter(|block| block.palette) {
				rows.push(json!({ "id": format!("{BLOCK}{}.{}", entry.id, block.id),
					"label": stencil_i18n::tr!(
						"cli.plugins_ops_actions.new_block",
						value_1 = stencil_i18n::Arg::display(&(block.localized_title())),
					),
					"group": entry.localized_name(),
					"kind": "plugin", "icon": block.icon }));
			}
		}
	}
	for (chord, action) in &app.plugins.keys().binds {
		if !rows
			.iter()
			.any(|row| row["id"].as_str() == Some(action.as_str()))
		{
			rows.push(json!({ "id": action, "label": action, "group": "Plugin keybinds",
				"kind": "plugin", "chord": chord }));
		}
	}
	rows
}

/// Matches every whitespace-separated word against id, label and group.
pub fn matches(row: &Value, query: &str) -> bool {
	let text = format!("{} {} {}", row["id"], row["label"], row["group"]).to_lowercase();
	query.split_whitespace().all(|word| text.contains(word))
}

/// Runs an id or unique exact palette label through the ordinary handler.
pub fn run(app: &mut Tern, action: &str, args: Option<&Value>) -> Result<String, String> {
	let rows = rows(app);
	let by_id = rows.iter().find(|row| row["id"].as_str() == Some(action));
	let matching: Vec<_> = rows
		.iter()
		.filter(|row| {
			row["label"]
				.as_str()
				.is_some_and(|label| label.eq_ignore_ascii_case(action))
		})
		.collect();
	let row = if let Some(row) = by_id {
		row
	} else {
		match matching.as_slice() {
			[row] => row,
			[] => {
				if args.is_none() && crate::plugins::run_action(app, action) {
					return Ok(stencil_i18n::tr!(
						"cli.plugins_ops_actions.ran",
						action = stencil_i18n::Arg::display(&action),
					));
				}
				return Err(stencil_i18n::tr!(
					"cli.plugins_ops_actions.unknown_action_actions_lists_action_ids",
					action = stencil_i18n::Arg::display(&action),
				));
			},
			_ => {
				return Err(stencil_i18n::tr!(
					"cli.plugins_ops_actions.ambiguous_action_label_use_its_id",
					action = stencil_i18n::Arg::display(&action),
				));
			},
		}
	};
	let id = row["id"].as_str().unwrap_or_default();
	if Command::from_id(id).is_some() {
		return run_command(app, id, args);
	}
	if args.is_some() {
		return Err(format!("Action {id} takes no arguments"));
	}
	if let Some(kind) = id.strip_prefix(BLOCK) {
		let host = app.session.current_host();
		let opened = app
			.session
			.new_plugin_block(host, kind, Vec::new(), None, Where::Default);
		app.render();
		return match opened {
			Some(_) => Ok(stencil_i18n::tr!(
				"cli.plugins_ops_actions.ran_2",
				value_1 = stencil_i18n::Arg::display(&(row["label"].as_str().unwrap_or(id))),
			)),
			None => Err(stencil_i18n::tr!(
				"cli.plugins_ops_actions.no_ready_plugin_here_defines_block_type",
				kind = stencil_i18n::Arg::display(&kind),
			)),
		};
	}
	if crate::plugins::run_action(app, id) {
		Ok(stencil_i18n::tr!(
			"cli.plugins_ops_actions.ran_2",
			value_1 = stencil_i18n::Arg::display(&(row["label"].as_str().unwrap_or(id))),
		))
	} else {
		Err(stencil_i18n::tr!(
			"cli.plugins_ops_actions.action_is_no_longer_registered",
			id = stencil_i18n::Arg::display(&id),
		))
	}
}

/// Runs a builtin using Carly's noninteractive close semantics.
pub fn run_command(app: &mut Tern, id: &str, args: Option<&Value>) -> Result<String, String> {
	if let Some(command) = Command::from_id(id) {
		if let Some(args) = args {
			#[cfg(native)]
			if matches!(command, Command::ReportIssue) {
				return crate::view::report::action(app, args);
			}
			#[cfg(wasm)]
			let _ = args;
			return Err(format!("Action {id} takes no arguments"));
		}
		match command {
			Command::ClosePane => {
				if let Some(pane) = app.session.focus_id() {
					crate::view::file::close_now(app, pane);
				}
			},
			Command::CloseTab => {
				if app.session.tab().is_some() {
					app.session.close_tab(app.session.nav.active);
				}
			},
			Command::CloseSession => app.session.close_space(app.session.space),
			_ => crate::view::window::run_command(app, command),
		}
		return Ok(stencil_i18n::tr!(
			"cli.plugins_ops_actions.ran_2",
			value_1 = stencil_i18n::Arg::display(&(command.label())),
		));
	}
	let ids: Vec<_> = Command::ALL
		.into_iter()
		.map(|c| format!("{} ({})", c.id(), c.label()))
		.collect();
	Err(stencil_i18n::tr!(
		"cli.plugins_ops_actions.unknown_command_commands",
		id = stencil_i18n::Arg::display(&id),
		value_2 = stencil_i18n::Arg::display(&(ids.join(", "))),
	))
}

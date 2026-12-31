//! Carly's hands in Tern: the host tools her agent calls through omp.
//!
//! [`definitions`] are what omp shows the model, [`run`] runs one against
//! this window's session, and [`context`] is what each request carries: the
//! time and the block the user was looking at when they called her, with
//! the end of its screen.
//!
//! Blocks are named as `tern` scripts name them ([`Session::resolve`]): an
//! id, `@focused`, a title or a program name. Typing into a terminal can
//! wait for the command it submits ([`Wait`]): the answer then comes when
//! the shell reports it finished (OSC 133), or at the deadline, with the
//! screen's last lines.
//!
//! [`Session::resolve`]: crate::session::Session::resolve

use std::{fmt::Write as _, sync::LazyLock, time::Duration};

use serde_json::{Value, json};
use stencil_term::CaptureFormat;
use tern_carly::{Answer, Call, Tool};
use web_time::Instant;

use super::super::Tern;
#[cfg(test)]
use super::super::commands::Command;
use crate::{
	daemon::wire,
	plugins::ops::{
		self, Caller,
		procs::{Inventory, ProcessWait, process_error, process_signal},
	},
	session::{Arrange, Body, Pane, Rest, Session, TabGroup, display_path, hosts},
};

/// Lines a finished `send_input` wait shows.
const WAIT_LINES: usize = 40;

/// The longest `send_input` wait.
const MAX_WAIT: Duration = Duration::from_mins(2);

/// The shortest wait after a submit: output gets a moment to arrive.
const MIN_SETTLE: Duration = Duration::from_millis(250);

/// What capability a host tool call requires from a window plugin
/// (`tern.tools`).
#[derive(Clone, Copy)]
pub enum Access {
	/// Read-only (`tools`).
	Read,
	/// Mutating (`tools.write`).
	Write,
	/// Read or write depending on the call's arguments (`tools` or
	/// `tools.write`).
	ByArgs(fn(&Value) -> bool),
}

impl Access {
	/// Whether a call with `args` mutates host state (`tools.write`).
	pub fn writes(self, args: &Value) -> bool {
		match self {
			Self::Read => false,
			Self::Write => true,
			Self::ByArgs(check) => check(args),
		}
	}

	/// The access label reported by `tern.tools.list()`.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Read => "read",
			Self::Write => "write",
			Self::ByArgs(_) => "read_write",
		}
	}
}

/// Which callers see a built-in host tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
	/// Exposed to both Carly and `tern.tools`.
	Shared,
	/// Exposed to `tern.tools` everywhere, and to Carly where she has no `lua`
	/// tool (web).
	Direct,
	/// Carly's conversation-local Lua VM (not exposed to `tern.tools`, since
	/// plugins already run in Luau with `cx`).
	#[cfg(native)]
	CarlyOnly,
}

/// A host tool's schema, access classification and window implementation.
pub struct Builtin {
	/// What Carly and `tern.tools.list()` expose.
	pub tool:       Tool,
	/// Runs the call in this window on behalf of `caller`.
	pub run:        fn(&mut Tern, &Call, &Caller) -> Outcome,
	/// Capability level required for window plugins.
	pub access:     Access,
	/// Which callers see this tool.
	pub visibility: Visibility,
}

impl Builtin {
	/// Whether Carly's agent sees this tool on the current target.
	pub const fn visible_to_carly(&self) -> bool {
		match self.visibility {
			Visibility::Shared => true,
			#[cfg(wasm)]
			Visibility::Direct => true,
			#[cfg(native)]
			Visibility::Direct => false,
			#[cfg(native)]
			Visibility::CarlyOnly => true,
		}
	}

	/// Whether window plugins see this tool through `tern.tools`.
	pub const fn visible_to_plugins(&self) -> bool {
		match self.visibility {
			Visibility::Shared | Visibility::Direct => true,
			#[cfg(native)]
			Visibility::CarlyOnly => false,
		}
	}

	/// Whether invoking this tool with `args` requires `tools.write`.
	pub fn writes(&self, args: &Value) -> bool {
		self.access.writes(args)
	}
}

/// The schemas and implementations of Tern's built-in host tools.
pub static BUILTINS: LazyLock<Vec<Builtin>> = LazyLock::new(build_registry);

/// The tools Carly's agent sees.
pub fn definitions() -> Vec<Tool> {
	BUILTINS
		.iter()
		.filter(|builtin| builtin.visible_to_carly())
		.map(|builtin| builtin.tool.clone())
		.collect()
}

/// The host tools exposed to window plugins through `tern.tools`.
pub fn plugin_builtins() -> impl Iterator<Item = &'static Builtin> {
	BUILTINS
		.iter()
		.filter(|builtin| builtin.visible_to_plugins())
}

/// Looks up a host tool exposed to window plugins by `name`.
pub fn find_plugin_tool(name: &str) -> Option<&'static Builtin> {
	plugin_builtins().find(|builtin| builtin.tool.name == name)
}

fn arg_str<'a>(args: &'a Value, key: &str) -> &'a str {
	args
		.get(key)
		.and_then(Value::as_str)
		.unwrap_or_default()
		.trim()
}

fn arg<'a>(call: &'a Call, key: &str) -> &'a str {
	arg_str(&call.args, key)
}

/// What Carly is told about Tern: with Lua on the desktop and iOS.
#[cfg(native)]
pub const GUIDE: &str = include_str!("prompt.md");

/// What Carly is told about Tern in a browser tab: the direct tools in
/// place of Lua.
#[cfg(wasm)]
pub const GUIDE: &str = include_str!("prompt-web.md");

/// The tools omp's agent sees.
fn build_registry() -> Vec<Builtin> {
	let action_args = json!({
		"type": "object",
		"description": "Only for report_issue. Prefills the feedback dialog. Set submit to true only when the user explicitly asks to send; sends without a screenshot or log.",
		"properties": {
			"text": { "type": "string" },
			"kind": { "type": "string", "enum": ["issue", "feature", "performance"] },
			"submit": { "type": "boolean" }
		},
		"additionalProperties": false
	});
	let block = json!({
		"type": "string",
		"description": "A block id (not a tab id), @focused (the block the user is on), a title or a program name (zsh, cargo, omp). Default @focused."
	});
	let mut builtins = vec![
		Builtin {
			run:        |app, call, _| match arg(call, "object") {
				"processes" => processes(app, &call.args),
				"settings" => settings(app, &call.args),
				_ => inspect(app, &call.args).into(),
			},
			access:     Access::Read,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "inspect".into(),
				label:       "Inspect Tern objects".into(),
				description: String::from(
					"Inspect structured Tern objects without moving focus: window/current session or \
					 all sessions, hosts with identity and connection state, tabs with split layouts, \
					 panes (including agents, files, boards and screen blocks), every setting's value \
					 and which the user changed (with prefix, also their type, choices, range, side \
					 and description; plus the theme names; with host, the settings a remote host \
					 keeps itself, as it saved them), or cached process samples from this machine (not \
					 remote hosts). For a block's contents use object=block or read_block. Processes \
					 use the existing background sampler, never sample synchronously; the first sample \
					 waits up to 10 seconds, later calls can return cached data.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"object": { "type": "string", "enum": ["window","sessions","hosts","tabs","panes","agents","settings","processes","block"], "default": "window" },
						"all_sessions": { "type": "boolean", "description": "Include tabs/panes from every session; sessions always lists every session." },
						"host": { "type": ["string","integer"], "description": "object=settings: a remote host by name or id, to list the settings that machine keeps itself (side host or both). Default: this window's settings." },
						"prefix": { "type": "string", "description": "object=settings: only the settings whose dotted keys start with it (a key such as keybinds, a section such as notebook, or font for font_size and font_family), each with its type, choices, range, side and description." },
						"block": block,
						"rows": { "type": "integer", "minimum": 1, "maximum": 500 },
						"from": { "type": "integer", "minimum": 1 },
						"lines": { "type": "integer", "minimum": 1, "maximum": 2000 },
						"max_chars": { "type": "integer", "minimum": 1, "maximum": 64000 },
						"scrollback": { "type": "boolean" }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, _| configure(app, &call.args),
			access:     Access::Write,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "configure".into(),
				label:       "Configure preferences".into(),
				description: String::from(
					"Change persisted settings in one patch. Keys and values are the ones inspect \
					 object=settings lists: dotted keys (nested objects work too), each value of the \
					 type, choices and range it lists with prefix, null only where nullable. The whole \
					 patch validates before applying through Tern's normal save path: an unknown key \
					 or invalid value rejects all of it. Shell and new-block settings affect future \
					 blocks; scrollback updates live terminals. With host, the patch goes to that \
					 remote machine's own settings, which its daemon saves: only settings of side host \
					 or both (inspect object=settings with the same host lists them); its shell, start \
					 folder and agent settings apply to blocks started there from then on. Answers \
					 with the changed settings' new values.",
				),
				parameters:  json!({
					"type": "object",
					"additionalProperties": false,
					"required": ["settings"],
					"properties": {
						"settings": {
							"type": "object",
							"description": "Setting keys from inspect object=settings to their new values.",
							"additionalProperties": true
						},
						"host": { "type": ["string","integer"], "description": "A remote host by name or id, to change the settings that machine keeps itself. Default: this window's settings." }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, _| actions(app, &call.args).into(),
			access:     Access::ByArgs(|args| !arg_str(args, "action").is_empty()),
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "actions".into(),
				label:       "Discover or run actions".into(),
				description: String::from(
					"Discover every built-in and registered plugin palette action by id, label and \
					 group, including currently hidden palette rows and function keybind actions. With \
					 action, execute its id or exact label through the ordinary handler. An ambiguous \
					 label needs its id. Query filters discovery by words, not execution.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"query": { "type": "string" },
						"action": { "type": "string" },
						"args": action_args.clone()
					}
				}),
			},
		},
		Builtin {
			access:     Access::ByArgs(|args| !matches!(arg_str(args, "operation"), "" | "list")),
			visibility: Visibility::Shared,
			run:        |app, call, _| match arg(call, "operation") {
				"" | "list" => processes(app, &call.args),
				"signal" => process_signal(app, hosts::LOCAL, &call.args).into(),
				operation => Answer::err(
					process_error(
						"invalid_input",
						format!("Unknown process operation `{operation}`."),
						None,
						None,
					)
					.to_string(),
				)
				.into(),
			},
			tool:       Tool {
				name:        "processes".into(),
				label:       "Manage processes".into(),
				description: String::from(
					"List this machine's processes (PID, name, command and usage) through the cached \
					 background sampler, or signal one positive PID directly. Remote hosts are not \
					 targeted. Signal operations report ordinary OS errors; Windows supports only \
					 terminate and kill. List waits up to 10 seconds for an initial sample.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"operation": { "type": "string", "enum": ["list","signal"], "default": "list" },
						"pid": { "type": "integer", "minimum": 1, "maximum": u32::MAX, "description": "The process id to signal." },
						"signal": { "type": "string", "enum": ["terminate","kill","interrupt","hangup","stop","continue"] },
						"rows": { "type": "integer", "minimum": 1, "maximum": 500 },
						"from": { "type": "integer", "minimum": 1 },
						"max_chars": { "type": "integer", "minimum": 1, "maximum": 64000 }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, _| session(app, &call.args).into(),
			access:     Access::ByArgs(|args| !matches!(arg_str(args, "operation"), "" | "list")),
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "session".into(),
				label:       "Manage sessions".into(),
				description: String::from(
					"List, switch, create, rename or close Tern sessions directly, without a picker. A \
					 session is its numeric id or exact name (default current). Create switches to the \
					 new session and opens its first tab. Close ends its programs.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"operation": { "type": "string", "enum": ["list","switch","create","rename","close"], "default": "list" },
						"session": { "type": ["string","integer"] },
						"name": { "type": "string" }
					}
				}),
			},
		},
		Builtin {
			run:        arrange,
			access:     Access::Write,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "arrange".into(),
				label:       "Arrange tabs".into(),
				description: String::from(
					"Rename, recolor, reorder and regroup tabs in one call without opening a picker. \
					 Blocks move between tabs (parked ones leave the deck); tabs left empty close \
					 without ending programs. Use ids or block specs from the window outline; a tab's \
					 id is on its `Tab N [id]` line, its blocks' ids under it. Empty blocks means \
					 rename-only: {tabs:[{tab:12, name:\"Logs\", blocks:[]}]}. Focus stays on the same \
					 block. The listed tabs trade places in the order given and new ones follow them; \
					 other tabs keep theirs, so a rename moves nothing. Unmentioned blocks stay put \
					 unless rest is last (a final Other tab).",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"session": { "type": ["string", "integer"], "description": "Destination session id or name; default current." },
						"rest": { "type": "string", "enum": ["keep", "last"] },
						"tabs": { "type": "array", "items": {
							"type": "object",
							"properties": {
								"tab": { "type": ["string", "integer"], "description": "The tab's id from the outline (number or text), or its title words. Omitted: the tab holding most of the blocks." },
								"name": { "type": "string", "description": "Pins the tab's title until renamed, whatever runs there later; omit it to let the tab follow its focused block's title (a name repeating that title pins nothing)." },
								"color": { "type": "string", "enum": ["red","orange","yellow","green","teal","blue","purple","pink"] },
								"split": { "type": "string", "enum": ["columns","rows","grid"] },
								"blocks": { "type": "array", "items": { "type": ["string","integer"] } }
							},
							"required": ["blocks"]
						} }
					},
					"required": ["tabs"]
				}),
			},
		},
		Builtin {
			run:        |app, call, _| read_block(app, &call.args).into(),
			access:     Access::Read,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "read_block".into(),
				label:       "Read block".into(),
				description: String::from(
					"Read what a block shows: a terminal's screen (its last lines, optionally with \
					 scrollback), a file's text (unsaved edits included), a browser's address and \
					 title, or native git/database/notebook/board/process/profile/screen data.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"block": block,
						"lines": { "type": "integer", "description": "How many text lines (default 60, at most 2000)." },
						"rows": { "type": "integer", "description": "Native data records (default 25, at most 500)." },
						"from": { "type": "integer", "description": "First file line, one-based." },
						"max_chars": { "type": "integer", "description": "Text characters (default 8000, at most 64000)." },
						"scrollback": { "type": "boolean", "description": "Include the terminal's history above the screen." }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, caller| send_input(app, &call.args, caller),
			access:     Access::Write,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "send_input".into(),
				label:       "Type".into(),
				description: String::from(
					"Type into a terminal block: keys first (each like ctrl+c, up, enter, tab, \
					 escape), then text, then Enter when submit is set. With wait_ms, wait for the \
					 output (until the shell reports the command finished, or the time runs out) and \
					 return the screen's last lines.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"block": block,
						"text": { "type": "string", "description": "Text to type (several lines are pasted)." },
						"keys": { "type": "array", "items": { "type": "string" }, "description": "Keys to press before the text." },
						"submit": { "type": "boolean", "description": "Press Enter after the text." },
						"wait_ms": { "type": "integer", "description": "Wait up to this long for output (0 to 120000)." }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, _| {
				run_command(app, arg(call, "command"), call.args.get("args")).into()
			},
			access:     Access::Write,
			visibility: Visibility::Shared,
			tool:       Tool {
				name:        "run_command".into(),
				label:       "Run command".into(),
				description: String::from(
					"Run one of Tern's own commands by id (zoom, split_right, split_down, \
					 new_git_block, new_browser_block, next_layout, preferences, files, find, …). \
					 Commands use Tern's ordinary handlers; closing directly ends the target as the \
					 window plugin API does. An unknown id answers with every command id.",
				),
				parameters:  json!({
					"type": "object",
					"properties": { "command": { "type": "string" }, "args": action_args },
					"required": ["command"]
				}),
			},
		},
	];
	#[cfg(native)]
	builtins.push(Builtin {
		tool:       super::lua::definition(),
		run:        |app, call, _| super::lua::run(app, call),
		access:     Access::Write,
		visibility: Visibility::CarlyOnly,
	});
	builtins.extend(direct());
	builtins.extend(super::canvas::builtins());
	builtins
}

/// The direct tools for what Carly's Lua VM does on native: `open`, `agents`
/// and `tasks`, exposed to Carly on web and to window plugins via `tern.tools`.
fn direct() -> [Builtin; 3] {
	let how = json!({
		"type": "string",
		"enum": ["default","beside","below","tab","replace","preview"],
		"description": "Where a file opens (default: Tern's default place)."
	});
	[
		Builtin {
			run:        open,
			access:     Access::Write,
			visibility: Visibility::Direct,
			tool:       Tool {
				name:        "open".into(),
				label:       "Open".into(),
				description: String::from(
					"Show something in the window: switch to a session, a tab of the current session \
					 (its id, one-based position or title words) or a block (focus it, switching to \
					 its tab), open a URL (where Settings › Links says: a browser block beside the \
					 focused block by default; external opens the system browser) or a file on a host \
					 in a file block (`~` is the host's home; line places the caret). Several fields \
					 apply in order: session, tab, block, url, file. Answers with the window outline.",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"session": { "type": ["string","integer"], "description": "Session id or name to switch to." },
						"tab": { "type": ["string","integer"], "description": "The tab's id from the outline (number or text), or its title words." },
						"block": { "type": "string", "description": "A block id, title or program name to focus." },
						"url": { "type": "string" },
						"external": { "type": "boolean", "description": "Open the URL in the system browser." },
						"file": { "type": "string", "description": "A file path on host." },
						"host": { "type": ["string","integer"], "description": "The file's host by name or id (default: the current session's)." },
						"line": { "type": "integer", "minimum": 1 },
						"how": how
					}
				}),
			},
		},
		Builtin {
			run:        agents,
			access:     Access::Write,
			visibility: Visibility::Direct,
			tool:       Tool {
				name:        "agents".into(),
				label:       "Coding agents".into(),
				description: String::from(
					"Start a coding agent (omp, or Settings' agent command) in its own block with a \
					 task, never by typing into a shell; or prompt a running agent block. Start \
					 answers with the new block's id at once; the prompt goes in once the agent is \
					 ready, and the block glows while it works on your prompts. Read its answer with \
					 read_block or inspect object=agents.",
				),
				parameters:  json!({
					"type": "object",
					"required": ["prompt"],
					"properties": {
						"operation": { "type": "string", "enum": ["start","prompt"], "default": "start" },
						"prompt": { "type": "string", "description": "The task or message." },
						"cwd": { "type": "string", "description": "start: the directory (default the focused block's; `~` is home)." },
						"command": { "type": "string", "description": "start: the agent command (default Settings')." },
						"how": { "type": "string", "enum": ["split","tab","replace_if_alone"], "description": "start: where the block opens (default Settings')." },
						"block": { "type": "string", "description": "prompt: the agent block (id, title or program)." }
					}
				}),
			},
		},
		Builtin {
			run:        |app, call, caller| tasks(app, &call.args, caller).into(),
			access:     Access::ByArgs(|args| !matches!(arg_str(args, "operation"), "" | "list")),
			visibility: Visibility::Direct,
			tool:       Tool {
				name:        "tasks".into(),
				label:       "Scheduled tasks".into(),
				description: String::from(
					"Schedule, list or cancel your durable tasks (reminders and recurring prompts), \
					 never a waiting tool call. A task runs its prompt as a new turn of yours when it \
					 is due, so make the prompt self-contained. when: `in 20m`, `at 15:00`, `every 5m` \
					 (five minutes at least), `daily 09:00`, `weekdays 09:00`, `mon,thu 18:30`. List \
					 shows every window's tasks with their next run and history; cancel takes a task \
					 id (the heartbeat, 0, is edited in Settings).",
				),
				parameters:  json!({
					"type": "object",
					"properties": {
						"operation": { "type": "string", "enum": ["schedule","list","cancel"], "default": "list" },
						"title": { "type": "string" },
						"when": { "type": "string" },
						"prompt": { "type": "string" },
						"once": { "type": "boolean" },
						"block": { "type": "integer", "description": "schedule: the block the task is about." },
						"id": { "type": "integer", "minimum": 1, "description": "cancel: the task." }
					}
				}),
			},
		},
	]
}

/// Carly's turn as an arrangement caller (one Undo per turn).
fn caller(app: &Tern, call: &Call) -> Caller {
	Caller::Carly {
		origin: call.origin,
		turn:   app
			.carly
			.brain
			.as_ref()
			.map_or_default(super::brain::Brain::turn),
	}
}

/// `open`.
fn open(app: &mut Tern, call: &Call, caller: &Caller) -> Outcome {
	match open_in(app, call, caller) {
		Ok(()) => {
			let mut answer = String::from("Window outline:\n");
			outline(app, &mut answer);
			Answer::ok(answer.trim_end()).into()
		},
		Err(why) => Answer::err(why).into(),
	}
}

fn open_in(app: &mut Tern, call: &Call, caller: &Caller) -> Result<(), String> {
	let args = &call.args;
	let text = |key: &str| text_arg(args, key);
	if ["session", "tab", "block", "url", "file"]
		.iter()
		.all(|key| args.get(*key).is_none_or(Value::is_null))
	{
		return Err(String::from("Name a session, tab, block, url or file to open."));
	}
	ops::layout::begin(app, caller);
	if let Some(session) = args.get("session").filter(|v| !v.is_null()) {
		ops::places::change_session(
			app,
			&json!({ "operation": "switch", "session": session }),
			None,
		)?;
	}
	match args.get("tab") {
		None | Some(Value::Null) => {},
		Some(Value::String(spec)) => {
			let id = find_tab(&app.session, spec, app.session.space)
				.ok_or_else(|| app.session.no_tab(spec, app.session.space))?;
			ops::layout::select_tab(app, id)?;
		},
		Some(value) => {
			let id = value.as_u64().ok_or("tab must be an id or a tab spec")?;
			ops::layout::select_tab(app, id)?;
		},
	}
	if let Some(spec) = text("block") {
		let id = app
			.session
			.resolve(&spec)
			.ok_or_else(|| app.session.no_block(&spec))?;
		app.session.focus(id);
	}
	if let Some(url) = text("url") {
		if args.get("external").and_then(Value::as_bool) == Some(true) {
			app.system.open_url(&url);
		} else {
			ops::layout::open(app, &url, None)?;
		}
	}
	if let Some(path) = text("file") {
		let host = host_arg(app, args)?.unwrap_or_else(|| app.session.current_host());
		let line = args
			.get("line")
			.and_then(Value::as_u64)
			.and_then(|line| u32::try_from(line).ok())
			.map(Into::into);
		let how = match text("how") {
			None => crate::session::file::Where::Default,
			Some(name) => crate::plugins::how(&name, app.session.focus_id())
				.ok_or_else(|| format!("unknown how `{name}`"))?,
		};
		let path =
			ops::layout::launch_dir(host, Some(std::path::Path::new(&path)), std::path::Path::new(""));
		let file = crate::session::file::FileRef { host, path };
		super::super::file::open(app, crate::session::file::Open { file, line, col: None, how })
			.ok_or("The file did not open: its host is not attached.")?;
	}
	Ok(())
}

/// A call's nonblank string argument `key`, trimmed.
fn text_arg(args: &Value, key: &str) -> Option<String> {
	args
		.get(key)
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|s| !s.is_empty())
		.map(str::to_owned)
}

/// `agents`.
fn agents(app: &mut Tern, call: &Call, caller: &Caller) -> Outcome {
	let result = match text_arg(&call.args, "operation").as_deref() {
		None | Some("start") => start_agent(app, call, caller),
		Some("prompt") => prompt_agent(app, &call.args, caller),
		Some(operation) => Err(format!("Unknown agents operation `{operation}` (start or prompt).")),
	};
	result.map_or_else(Answer::err, json_answer).into()
}

/// `agents operation=start`: `cx.agents:start`'s op.
fn start_agent(app: &mut Tern, call: &Call, caller: &Caller) -> Result<Value, String> {
	let args = &call.args;
	let placement = text_arg(args, "how")
		.as_deref()
		.map(ops::agents::placement)
		.transpose()?;
	let cwd = match text_arg(args, "cwd") {
		Some(cwd) => ops::layout::launch_dir(
			app.session.current_host(),
			Some(std::path::Path::new(&cwd)),
			std::path::Path::new(""),
		),
		None => app.session.start_dir(),
	};
	let prompt = text_arg(args, "prompt").unwrap_or_default();
	ops::layout::begin(app, caller);
	let id = ops::agents::start(
		app,
		cwd,
		text_arg(args, "command"),
		prompt,
		placement,
		caller.is_carly(),
	)?;
	Ok(
		json!({ "block": id, "state": "starting", "note": "The prompt goes in once the agent is ready." }),
	)
}

/// `agents operation=prompt`: `cx.agents:ask`'s op.
fn prompt_agent(app: &mut Tern, args: &Value, caller: &Caller) -> Result<Value, String> {
	let spec = text_arg(args, "block").ok_or("prompt needs the agent's block")?;
	let id = app
		.session
		.resolve(&spec)
		.ok_or_else(|| app.session.no_block(&spec))?;
	if app.session.pane(id).is_none_or(|pane| !pane.is_agent()) {
		return Err(format!("Block {id} runs no agent."));
	}
	let prompt = text_arg(args, "prompt").unwrap_or_default();
	ops::agents::ask(app, id, &prompt, caller.is_carly())?;
	Ok(json!({ "block": id, "state": "prompted" }))
}

/// `tasks`: prompt-only tasks through the schedule Lua's `tern.carly`
/// uses.
fn tasks(app: &mut Tern, args: &Value, caller: &Caller) -> Answer {
	use tern_carly::schedule::TaskId;

	match args
		.get("operation")
		.and_then(Value::as_str)
		.unwrap_or("list")
	{
		"list" => json_answer(json!({ "tasks": super::tasks::info(app) })),
		"schedule" => {
			let mut spec = serde_json::Map::new();
			for key in ["title", "when", "prompt", "once"] {
				if let Some(value) = args.get(key).filter(|v| !v.is_null()) {
					spec.insert(key.to_owned(), value.clone());
				}
			}
			if let Some(block) = args.get("block").filter(|v| !v.is_null()) {
				spec.insert(String::from("pane"), block.clone());
			}
			if spec
				.get("prompt")
				.and_then(Value::as_str)
				.is_none_or(|p| p.trim().is_empty())
			{
				return Answer::err("prompt: required");
			}
			super::tasks::add(app, Value::Object(spec), caller.by()).map_or_else(Answer::err, |id| {
				json_answer(json!({ "scheduled": id.0, "tasks": super::tasks::info(app) }))
			})
		},
		"cancel" => {
			let Some(id) = args
				.get("id")
				.and_then(Value::as_u64)
				.and_then(|id| u32::try_from(id).ok())
			else {
				return Answer::err("id: expected a task id");
			};
			if super::tasks::cancel(app, TaskId(id)) {
				json_answer(json!({ "cancelled": id }))
			} else {
				Answer::err(format!("No task {id} to cancel (the heartbeat is edited in Settings)."))
			}
		},
		operation => {
			Answer::err(format!("Unknown tasks operation `{operation}` (schedule, list or cancel)."))
		},
	}
}

/// A terminal tool call waiting for command output.
#[derive(Clone, Debug)]
pub struct Wait {
	/// The terminal block.
	pane:     u64,
	/// When the input went in.
	started:  Instant,
	/// When the answer comes regardless.
	deadline: Instant,
	/// How the wait ends early: the identity of a newly started command.
	settle:   Settle,
}

/// How a [`Wait`] may end before its deadline.
#[derive(Clone, Debug)]
enum Settle {
	/// Only at the deadline (no submit, or a shell that reports nothing).
	Deadline,
	/// Once a command started after submission has finished. A predecessor
	/// already running when input was sent cannot satisfy this identity.
	Finished(u64),
}

/// What a tool call does now.
pub enum Outcome {
	/// Its answer.
	Now(Answer),
	/// It waits for a terminal's output ([`finish`]).
	Wait(Pending),
}

/// A host tool waiting for terminal output, a Lua coroutine, a process
/// sample, a host's settings or a canvas picture.
pub enum Pending {
	/// A terminal's command output.
	Term(Wait),
	/// A sliced Lua call.
	#[cfg(native)]
	Lua(super::lua::LuaCall),
	/// The process monitor's first snapshot.
	Processes(ProcessWait),
	/// A remote host's daemon answering for its settings.
	HostPrefs(ops::settings::HostWait),
	/// A canvas shot's picture being drawn.
	Shot(super::canvas::ShotWait),
}

impl Pending {
	/// Advances a pending tool until it can answer.
	pub fn step(&mut self, app: &mut Tern, now: Instant) -> Option<Answer> {
		match self {
			Self::Term(wait) => finish(app, wait, now),
			#[cfg(native)]
			Self::Lua(call) => super::lua::step(app, call, now),
			Self::Processes(wait) => wait.step(app, now),
			Self::HostPrefs(wait) => wait.step(app, now),
			Self::Shot(wait) => wait.step(now),
		}
	}

	/// The next poll needed for this tool.
	pub fn due(&self, app: &Tern, now: Instant) -> bool {
		match self {
			Self::Term(wait) => finish(app, wait, now).is_some(),
			#[cfg(native)]
			Self::Lua(call) => call.due(now),
			Self::Processes(wait) => wait.due(now),
			Self::HostPrefs(wait) => wait.due(app, now),
			Self::Shot(wait) => wait.due(now),
		}
	}

	/// The next driver slice, process poll or terminal deadline.
	#[cfg(wasm)]
	pub const fn deadline(&self) -> Instant {
		match self {
			Self::Term(wait) => deadline(wait),
			Self::Processes(wait) => wait.deadline(),
			Self::HostPrefs(wait) => wait.deadline(),
			Self::Shot(wait) => wait.deadline(),
		}
	}

	/// The next driver slice, process poll or terminal deadline.
	#[cfg(native)]
	pub fn deadline(&self) -> Instant {
		match self {
			Self::Term(wait) => deadline(wait),
			Self::Lua(call) => call.next(),
			Self::Processes(wait) => wait.deadline(),
			Self::HostPrefs(wait) => wait.deadline(),
			Self::Shot(wait) => wait.deadline(),
		}
	}
}

impl From<Answer> for Outcome {
	fn from(answer: Answer) -> Self {
		Self::Now(answer)
	}
}

/// Runs Carly's `call` in the window through the shared host-tool dispatcher.
pub fn run(app: &mut Tern, call: &Call) -> Outcome {
	let caller = caller(app, call);
	run_as(app, call, &caller)
}

/// Runs `call` in the window on behalf of `caller`.
pub fn run_as(app: &mut Tern, call: &Call, caller: &Caller) -> Outcome {
	let builtin = BUILTINS.iter().find(|builtin| {
		builtin.tool.name == call.name
			&& if caller.is_carly() {
				builtin.visible_to_carly()
			} else {
				builtin.visible_to_plugins()
			}
	});
	if let Some(builtin) = builtin {
		run_builtin(app, builtin, call, caller)
	} else {
		app.render();
		Answer::err(format!("Tern has no tool `{}`", call.name)).into()
	}
}

/// Runs resolved `builtin` for `caller` and re-renders the window.
pub fn run_builtin(app: &mut Tern, builtin: &Builtin, call: &Call, caller: &Caller) -> Outcome {
	let outcome = (builtin.run)(app, call, caller);
	app.render();
	outcome
}

/// The answer to `wait` once it is due at `now`: the shell finished the
/// command (after [`MIN_SETTLE`]), the deadline passed, or the block went.
pub fn finish(app: &Tern, wait: &Wait, now: Instant) -> Option<Answer> {
	let Some(pane) = app.session.pane(wait.pane) else {
		return Some(Answer::err(format!("block {} closed", wait.pane)));
	};
	let finished = match &wait.settle {
		Settle::Deadline => false,
		Settle::Finished(before) => {
			command_finished(pane, *before) && now >= wait.started + MIN_SETTLE
		},
	};
	if !finished && now < wait.deadline {
		return None;
	}
	let mut out = String::new();
	if finished {
		if let Some(last) = &pane.commands.last {
			let _ = writeln!(
				out,
				"`{}` finished with status {} in {:.1}s.",
				last.line,
				last.status,
				last.took.as_secs_f32()
			);
		}
	} else if pane.commands.running.is_some() {
		let _ = writeln!(
			out,
			"Still running after {:.1}s.",
			now.duration_since(wait.started).as_secs_f32()
		);
	}
	out.push_str(&screen_tail(pane, WAIT_LINES, false).unwrap_or_default());
	Some(Answer::ok(out.trim_end().to_owned()))
}

/// Waits for a pane's current command or the requested output deadline.
pub fn settle(app: &Tern, pane: u64, ms: u64) -> Result<Wait, String> {
	let block = app
		.session
		.pane(pane)
		.ok_or_else(|| format!("block {pane} closed"))?;
	let started = Instant::now();
	Ok(Wait {
		pane,
		started,
		deadline: started + Duration::from_millis(ms).min(MAX_WAIT),
		settle: if block.commands.running.is_some() && block.commands.generation > 0 {
			Settle::Finished(block.commands.generation - 1)
		} else {
			Settle::Deadline
		},
	})
}

/// When `wait` is due at the latest.
pub const fn deadline(wait: &Wait) -> Instant {
	wait.deadline
}

/// The context a request carries: the time, where the user is, and the
/// block they were looking at (`target`) with the end of its screen (never
/// an agent's: its transcript is another conversation).
pub fn context(app: &mut Tern, target: Option<u64>) -> String {
	let plugin_context = crate::plugins::carly_context(app);
	let s = &app.session;
	let mut out = String::new();
	let now = stencil_time::clock::zoned();
	let _ = writeln!(out, "Time: {}", now.strftime("%A %-d %B %Y, %H:%M"));
	let space = s
		.spaces
		.iter()
		.find(|x| x.id == s.space)
		.map_or_default(|x| x.name.as_str());
	let tabs = s.space_tabs(s.space);
	if let Some(at) = tabs.iter().position(|&i| i == s.nav.active) {
		let _ = writeln!(
			out,
			"Window: session \"{space}\", tab {} of {} \"{}\"",
			at + 1,
			tabs.len(),
			s.tab_title(&s.tabs[s.nav.active])
		);
	}
	out.push_str("Window outline:\n");
	outline(app, &mut out);
	// A Carly block is this conversation: it shows her nothing new.
	let Some(pane) = target.and_then(|id| s.pane(id)).filter(|p| !p.is_carly()) else {
		out.push_str("Looking at: no block");
		out.push_str(&plugin_context);
		return out;
	};
	let _ = writeln!(out, "Looking at: {}", describe(app, pane));
	// An agent's screen is its own conversation; pasted here, its replies
	// (refusals included) would read as Carly's.
	if pane.is_agent() {
		out.push_str(
			"What it shows: an agent session; its transcript is not shared here (read the block if \
			 the request needs it)",
		);
		out.push_str(&plugin_context);
		return out.trim_end().to_owned();
	}
	let caps = super::super::read::Caps {
		lines: 15,
		rows: 8,
		chars: 1500,
		scrollback: false,
		..super::super::read::Caps::default()
	};
	if let Some(value) = super::super::read::read(app, pane.id, &caps) {
		let text = super::super::read::text(super::super::read::kind(pane), &value, caps.chars);
		let _ = write!(out, "What it shows:\n```\n{text}\n```");
	}
	out.push_str(&plugin_context);
	out.trim_end().to_owned()
}

fn outline(app: &Tern, out: &mut String) {
	let s = &app.session;
	let mut lines = 0;
	let mut emit = |line: String| {
		if lines == 40 {
			out.push_str("…\n");
			return false;
		}
		lines += 1;
		for c in line.chars().take(240) {
			out.push(c);
		}
		out.push('\n');
		true
	};
	for space in &s.spaces {
		if !emit(format!(
			"Session \"{}\"{}",
			space.name,
			if space.id == s.space {
				" (current)"
			} else {
				""
			}
		)) {
			return;
		}
		for index in s.space_tabs(space.id) {
			let tab = &s.tabs[index];
			if !emit(format!(
				"  Tab {} [{}] \"{}\"{}{}",
				s.tab_number(tab.id).unwrap_or_default(),
				tab.id,
				s.tab_title(tab),
				if index == s.nav.active && tab.space == s.space {
					" (active)"
				} else {
					""
				},
				tab.color.map_or_default(|c| format!(" ({})", c.key()))
			)) {
				return;
			}
			if let Some(layout) = s.tree(tab.id) {
				let mut line = format!("    Tree: {}", layout.root.outline());
				for float in layout.floats {
					let _ = write!(
						line,
						"; {} floats over {} ({})",
						float.pane,
						float.over,
						ops::layout::corner_name(float.corner)
					);
				}
				if !emit(line) {
					return;
				}
			}
			for id in tab.blocks() {
				if let Some(pane) = s.pane(id)
					&& !emit(format!(
						"    {}{}",
						describe(app, pane),
						if Some(id) == s.focus_id() {
							" ← focused"
						} else {
							""
						}
					)) {
					return;
				}
			}
		}
		if space.park.is_empty() {
			continue;
		}
		if !emit(String::from("  Parked")) {
			return;
		}
		for pane in space.park.cards().filter_map(|id| s.pane(id)) {
			if !emit(format!("    {}", describe(app, pane))) {
				return;
			}
		}
	}
}

/// One line saying what block `pane` is: id, kind, title, directory and
/// state.
pub fn describe(app: &Tern, pane: &Pane) -> String {
	let mut out = format!("[{}] {} \"{}\"", pane.id, kind(pane), pane.label());
	match &pane.body {
		Body::Browser(tabs) => {
			let page = tabs.shown();
			let _ = write!(out, " · {}", page.url);
			if page.loading.is_some() {
				out.push_str(" · loading");
			}
			if tabs.len() > 1 {
				let _ = write!(out, " · {} tabs", tabs.len());
			}
		},
		Body::File(f) => {
			let _ = write!(out, " · {}", display_path(&f.file.path));
			if f.dirty {
				out.push_str(" · unsaved changes");
			}
		},
		Body::Git(g) => {
			let _ = write!(out, " · {}", display_path(&g.root));
		},
		Body::Program if pane.plugin.is_none() => {
			let _ = write!(out, " · {}", display_path(&pane.dir.path));
			if let Some(run) = pane
				.commands
				.running
				.as_ref()
				.filter(|r| !r.line.is_empty())
			{
				let _ = write!(out, " · running `{}`", run.line);
			} else if let Some(last) = &pane.commands.last {
				let _ = write!(out, " · last `{}` exited {}", last.line, last.status);
			}
			if let Some(status) = pane.exited {
				let _ = write!(out, " · program exited {status}");
			}
			if let Some(error) = &pane.error {
				let _ = write!(out, " · could not start: {error}");
			}
		},
		// This conversation, which works nowhere in particular.
		Body::Carly => {},
		_ => {
			let _ = write!(out, " · {}", display_path(&pane.dir.path));
		},
	}
	if app.session.is_pip(pane.id) {
		out.push_str(" · floating");
	}
	if pane.signals.alert.is_some() {
		out.push_str(" · needs attention");
	}
	out
}

/// What kind of block `pane` is, in words.
fn kind(pane: &Pane) -> &'static str {
	match &pane.body {
		Body::Program if pane.plugin.is_some() => "plugin block",
		Body::Program if pane.is_agent() => "agent terminal",
		Body::Program => "terminal",
		Body::Browser(_) => "browser",
		Body::File(_) => "file",
		Body::Procs(_) => "task manager",
		Body::Git(_) => "git",
		Body::Sqlite(_) => "database",
		Body::Notebook(_) => "notebook",
		Body::Board(_) => "board",
		Body::Canvas(_) => "canvas",
		Body::Screen(_) => "screen",
		Body::Profile(_) => "profile",
		Body::Disasm(_) => "disassembler",
		Body::Carly => "Carly chat",
		Body::Workplane(_) => "Workplane",
		Body::Chooser => "block chooser",
		Body::Explorer(_) => "files",
		Body::GitHub(_) => "github",
	}
}

/// A bounded page of high-level objects.
fn page(mut values: impl Iterator<Item = Value>, caps: &super::super::read::Caps) -> Value {
	let from = caps.from.unwrap_or(1).saturating_sub(1);
	let skipped = values.by_ref().take(from).count();
	let rows: Vec<_> = values.by_ref().take(caps.rows).collect();
	let more = values.count();
	let total = skipped + rows.len() + more;
	json!({ "rows": rows, "first": skipped + 1, "total": total, "more": more })
}

/// Session metadata is independent of which tab is visible.
fn sessions(app: &Tern, caps: &super::super::read::Caps) -> Value {
	ops::places::sessions(app, caps)
}

/// The `processes` inventory and `inspect object=processes`: this window's
/// machine's.
fn processes(app: &mut Tern, args: &Value) -> Outcome {
	match ops::procs::inspect(app, hosts::LOCAL, args) {
		Inventory::Now(answer) => answer.into(),
		Inventory::Wait(wait) => Outcome::Wait(Pending::Processes(wait)),
	}
}

/// Structured object inspection reuses the shared typed block reader.
fn inspect(app: &Tern, args: &Value) -> Answer {
	let caps = super::super::read::Caps::clamp(args);
	let object = args
		.get("object")
		.and_then(Value::as_str)
		.unwrap_or("window");
	if object == "block" {
		let id = match resolve(app, args.get("block").and_then(Value::as_str).unwrap_or("")) {
			Ok(id) => id,
			Err(answer) => return answer,
		};
		return super::super::read::read(app, id, &caps)
			.map_or_else(|| Answer::err(format!("block {id} is gone")), json_answer);
	}
	let all = args
		.get("all_sessions")
		.and_then(Value::as_bool)
		.unwrap_or(false);
	let s = &app.session;
	let tabs = || {
		page(
			s.tabs
				.iter()
				.enumerate()
				.filter(|(_, tab)| all || tab.space == s.space)
				.map(|(index, tab)| {
					json!({
						"id": tab.id, "session": tab.space, "host": hosts::host_of(tab.id),
						"position": s.tab_number(tab.id), "title": s.tab_title(tab), "name": tab.name,
						"color": tab.color.map(|color| color.key()), "active": index == s.nav.active,
						"focused": tab.focus, "zoomed": tab.zoomed, "layout": tab.root,
						"floating": tab.pips, "panes": tab.blocks(), "visible": tab.visible(),
					})
				}),
			&caps,
		)
	};
	let panes = || {
		page(
			s.panes
				.iter()
				.filter(|pane| {
					s.pane_space(pane.id)
						.is_some_and(|space| all || space == s.space)
				})
				.map(|pane| ops::agents::pane_info(app, pane)),
			&caps,
		)
	};
	let host_list = || ops::places::host_list(app, &caps);
	json_answer(match object {
		"window" => json!({
			"current_session": s.space, "active_tab": s.tab().map(|tab| tab.id),
			"focused_pane": s.focus_id(), "sessions": sessions(app, &caps),
			"hosts": host_list(), "tabs": tabs(), "panes": panes(),
			"processes": super::super::procs::state(app),
		}),
		"sessions" => sessions(app, &caps),
		"hosts" => host_list(),
		"tabs" => tabs(),
		"panes" => panes(),
		"agents" => ops::agents::inspect(app, &caps, ops::agents::AgentScope { all_sessions: all }),
		_ => return Answer::err(format!("Unknown inspect object `{object}`.")),
	})
}

fn json_answer(value: Value) -> Answer {
	Answer::ok(value.to_string())
}

/// `inspect object="settings"`: the [`ops::settings::overview`] of the
/// settings starting with `prefix`, the theme ids `theme_dark` and
/// `theme_light` take, and whether changes persist.
fn preferences(app: &Tern, prefix: &str) -> Result<Value, String> {
	let mut answer = ops::settings::overview(&app.session.settings, prefix)?;
	answer.insert(String::from("themes"), json!(app.session.themes.ids()));
	answer.insert(String::from("ephemeral"), json!(app.session.ephemeral()));
	Ok(Value::Object(answer))
}

/// `inspect object="settings"`: the window's, or with `host` a remote
/// host's own once its daemon answers.
fn settings(app: &mut Tern, args: &Value) -> Outcome {
	let prefix = args
		.get("prefix")
		.and_then(Value::as_str)
		.unwrap_or_default();
	match remote_host(app, args) {
		Ok(None) => preferences(app, prefix)
			.map_or_else(Answer::err, json_answer)
			.into(),
		Ok(Some(host)) => host_wait(ops::settings::inspect_host(app, host, prefix)),
		Err(why) => Answer::err(why).into(),
	}
}

/// `configure`: the window's settings, or with `host` a remote host's own
/// once its daemon saved them.
fn configure(app: &mut Tern, args: &Value) -> Outcome {
	let Some(patch) = args.get("settings").and_then(Value::as_object) else {
		return Answer::err("configure takes a settings object.").into();
	};
	match remote_host(app, args) {
		Ok(None) => match ops::settings::configure(app, patch) {
			Ok(changed) => json_answer(json!({
				"settings": changed,
				"ephemeral": app.session.ephemeral(),
			}))
			.into(),
			Err(error) => Answer::err(error).into(),
		},
		Ok(Some(host)) => host_wait(ops::settings::configure_host(app, host, patch)),
		Err(why) => Answer::err(why).into(),
	}
}

/// Waits for a remote host's daemon, or answers why it can't.
fn host_wait(wait: Result<ops::settings::HostWait, String>) -> Outcome {
	wait.map_or_else(|why| Answer::err(why).into(), |wait| Outcome::Wait(Pending::HostPrefs(wait)))
}

/// The host a call's `host` names (its name or id); `None` without one.
fn host_arg(app: &Tern, args: &Value) -> Result<Option<hosts::HostId>, String> {
	let spec = match args.get("host") {
		None | Some(Value::Null) => return Ok(None),
		Some(spec) => spec,
	};
	app.session
		.hosts()
		.iter()
		.find(|host| match spec {
			Value::String(name) => host.name == *name || host.id.to_string() == *name,
			value => value.as_u64() == Some(u64::from(host.id)),
		})
		.map(|host| Some(host.id))
		.ok_or_else(|| format!("No host {spec}; inspect object=hosts lists them."))
}

/// The remote host a settings call's `host` names; `None` for the window's
/// own settings (no host, or this machine).
fn remote_host(app: &Tern, args: &Value) -> Result<Option<hosts::HostId>, String> {
	Ok(host_arg(app, args)?.filter(|&host| host != hosts::LOCAL))
}

fn actions(app: &mut Tern, args: &Value) -> Answer {
	use crate::plugins::ops::actions;
	if let Some(action) = args.get("action").and_then(Value::as_str) {
		return match actions::run(app, action, args.get("args")) {
			Ok(message) => Answer::ok(message),
			Err(message) => Answer::err(message),
		};
	}
	let query = args
		.get("query")
		.and_then(Value::as_str)
		.unwrap_or("")
		.to_lowercase();
	let rows = actions::rows(app)
		.into_iter()
		.filter(|row| actions::matches(row, &query))
		.collect::<Vec<_>>();
	json_answer(json!({ "actions": rows }))
}

fn session(app: &mut Tern, args: &Value) -> Answer {
	ops::places::session(app, args).map_or_else(Answer::err, json_answer)
}

/// The block `spec` names (empty: the focused one).
fn resolve(app: &Tern, spec: &str) -> Result<u64, Answer> {
	let spec = if spec.is_empty() { "@focused" } else { spec };
	app.session
		.resolve(spec)
		.ok_or_else(|| Answer::err(app.session.no_block(spec)))
}

/// The direct grouping tool and the Lua API use the same Rust arrangement
/// operation.
fn arrange(app: &mut Tern, call: &Call, caller: &Caller) -> Outcome {
	let spec = match arrange_spec(&app.session, &call.args) {
		Ok(spec) => spec,
		Err(why) => return Answer::err(why).into(),
	};
	ops::layout::begin(app, caller);
	match app.session.arrange(&spec) {
		Ok(_) => {
			let mut answer = String::from("Window outline:\n");
			outline(app, &mut answer);
			Answer::ok(answer.trim_end()).into()
		},
		Err(why) => Answer::err(why).into(),
	}
}

/// The tab `spec` names in session `space`: its id (the outline's `Tab N
/// [id]`, written as text), else title words. Never a position: in a young
/// session a tab's id and another tab's position are both small numbers,
/// and models write ids as text.
fn find_tab(s: &Session, spec: &str, space: u64) -> Option<u64> {
	match spec.trim().parse::<u64>() {
		Ok(id) => s
			.tabs
			.iter()
			.find(|t| t.id == id && t.space == space)
			.map(|t| t.id),
		Err(_) => s.find_tab(spec, space),
	}
}

fn arrange_spec(s: &Session, args: &Value) -> Result<Arrange, String> {
	let session = match args.get("session") {
		None | Some(Value::Null) => None,
		Some(Value::String(spec)) => Some(
			s.find_space(spec)
				.ok_or_else(|| format!("unknown session `{spec}`"))?,
		),
		Some(value) => Some(value.as_u64().ok_or("session must be an id or name")?),
	};
	let space = session.unwrap_or(s.space);
	let rest = match args.get("rest").and_then(Value::as_str) {
		None | Some("keep") => Rest::Keep,
		Some("last") => Rest::Last,
		Some(name) => return Err(format!("unknown rest `{name}` (keep or last)")),
	};
	let groups = args
		.get("tabs")
		.and_then(Value::as_array)
		.ok_or("tabs must be an array")?;
	let mut tabs = Vec::with_capacity(groups.len());
	for group in groups {
		let tab = match group.get("tab") {
			None | Some(Value::Null) => None,
			Some(Value::String(spec)) => {
				Some(find_tab(s, spec, space).ok_or_else(|| s.no_tab(spec, space))?)
			},
			Some(value) => Some(value.as_u64().ok_or("tab must be an id or tab spec")?),
		};
		let values = group
			.get("blocks")
			.and_then(Value::as_array)
			.ok_or("blocks must be an array")?;
		let mut blocks = Vec::with_capacity(values.len());
		for value in values {
			blocks.push(match value {
				Value::String(spec) => s.resolve(spec).ok_or_else(|| s.no_block(spec))?,
				value => value
					.as_u64()
					.ok_or("blocks must contain ids or block specs")?,
			});
		}
		let name = group
			.get("name")
			.map(|v| v.as_str().map(str::to_owned).ok_or("name must be a string"))
			.transpose()?;
		let color = group
			.get("color")
			.map(|v| {
				v.as_str()
					.ok_or("color must be a string")
					.map_err(str::to_owned)
					.and_then(ops::layout::parse_color)
			})
			.transpose()?;
		let split = group
			.get("split")
			.map(|v| {
				v.as_str()
					.ok_or("split must be a string")
					.map_err(str::to_owned)
					.and_then(ops::layout::grouping)
			})
			.transpose()?;
		tabs.push(TabGroup { tab, name, color, blocks, split });
	}
	Ok(Arrange { session, tabs, rest })
}

/// `read_block`.
fn read_block(app: &Tern, args: &Value) -> Answer {
	let spec = args
		.get("block")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.trim();
	let id = match resolve(app, spec) {
		Ok(id) => id,
		Err(answer) => return answer,
	};
	let mut caps = super::super::read::Caps::clamp(args);
	caps.scrollback = args
		.get("scrollback")
		.and_then(Value::as_bool)
		.unwrap_or(false);
	let Some(value) = super::super::read::read(app, id, &caps) else {
		return Answer::err(format!("block {id} is gone"));
	};
	Answer::ok(super::super::read::text(
		value["kind"].as_str().unwrap_or_default(),
		&value,
		caps.chars,
	))
}

/// `send_input`.
fn send_input(app: &mut Tern, args: &Value, caller: &Caller) -> Outcome {
	let spec = args
		.get("block")
		.and_then(Value::as_str)
		.unwrap_or_default()
		.trim();
	let id = match resolve(app, spec) {
		Ok(id) => id,
		Err(answer) => return answer.into(),
	};
	let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
	let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(false);
	let keys: Vec<&str> = args
		.get("keys")
		.and_then(Value::as_array)
		.map_or_default(|keys| keys.iter().filter_map(Value::as_str).collect());
	let wait = wait_of(args);
	let mut combos = Vec::with_capacity(keys.len());
	for key in &keys {
		match wire::parse_combo(key).and_then(|(name, mods)| Some((wire::key_named(&name)?, mods))) {
			Some(combo) => combos.push(combo),
			None => return Answer::err(format!("unknown key `{key}`")).into(),
		}
	}
	let Some(pane) = app.session.pane(id) else {
		return Answer::err(format!("block {id} is gone")).into();
	};
	let label = describe(app, pane);
	let settle = if submit {
		Settle::Finished(pane.commands.generation)
	} else {
		Settle::Deadline
	};
	let Some(term) = app
		.session
		.pane_mut(id)
		.filter(|p| p.alive())
		.and_then(|p| p.term.as_mut())
	else {
		return Answer::err(format!("{label} runs no program to type into")).into();
	};
	for (key, mods) in combos {
		let _ = term.press(key, mods);
	}
	if text.contains('\n') {
		term.paste(text, Vec::new());
	} else if !text.is_empty() {
		term.write(text.as_bytes());
	}
	if submit {
		term.write(b"\r");
	}
	// Only Carly's prompt is her turn (its edge glow), as with `cx:run`.
	if submit
		&& caller.is_carly()
		&& !text.trim().is_empty()
		&& let Some(pane) = app.session.pane_mut(id)
	{
		pane.carly_prompted();
	}
	if wait.is_zero() {
		return Answer::ok(format!("Typed into {label}.")).into();
	}
	let started = Instant::now();
	Outcome::Wait(Pending::Term(Wait { pane: id, started, deadline: started + wait, settle }))
}

/// A call's `wait_ms`, at most [`MAX_WAIT`] (none: zero).
fn wait_of(args: &Value) -> Duration {
	args
		.get("wait_ms")
		.and_then(Value::as_u64)
		.map_or(Duration::ZERO, |ms| Duration::from_millis(ms).min(MAX_WAIT))
}

/// `run_command`.
fn run_command(app: &mut Tern, id: &str, args: Option<&Value>) -> Answer {
	match ops::actions::run_command(app, id, args) {
		Ok(message) => Answer::ok(message),
		Err(message) => Answer::err(message),
	}
}

/// The last `lines` lines of `pane`'s terminal (its exited program's, once
/// it ended), above them its history with `scrollback`; `None` for a block
/// without one.
fn screen_tail(pane: &Pane, lines: usize, scrollback: bool) -> Option<String> {
	let term = pane.term.as_ref().or(pane.ended.as_ref())?;
	Some(tail_of(
		&term
			.screen()
			.capture(CaptureFormat::Text, stencil_term::Capture { scrollback, surfaces: true }),
		lines,
	))
}

/// The last `lines` lines of `text`, a note of how many came before.
fn tail_of(text: &str, lines: usize) -> String {
	let all: Vec<&str> = text.trim_end().lines().collect();
	let skip = all.len().saturating_sub(lines);
	let mut out = String::new();
	if skip > 0 {
		let _ = writeln!(out, "[… {skip} earlier lines]");
	}
	out.push_str(&all[skip..].join("\n"));
	out
}

/// A completion belongs to this submission only if its start came later.
fn command_finished(pane: &Pane, before: u64) -> bool {
	pane.commands.running.is_none() && pane.commands.finished.is_some_and(|id| id > before)
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;

	fn command_app() -> Tern {
		let settings = crate::settings::Settings {
			shell: String::from("/bin/sh"),
			confirm_close: crate::settings::ConfirmClose::Never,
			..Default::default()
		};
		Tern::new(Session::new(settings, std::env::temp_dir(), true))
	}

	#[test]
	fn process_sample_answers_carly_without_a_timer_tick() {
		if !stencil_procs::SUPPORTED {
			return;
		}
		let mut app = command_app();
		app.deliver_services();
		super::super::run_call(&mut app, &Call {
			id:     String::from("list"),
			name:   String::from("processes"),
			args:   json!({}),
			origin: tern_carly::Origin::User,
		});
		app.deliver_services();
		assert_eq!(app.carly.waits.len(), 1, "waiting for a sample with rates");

		app.procs.land(hosts::LOCAL, stencil_procs::Snapshot {
			seq:    9,
			procs:  Vec::new(),
			totals: stencil_procs::Totals::default(),
			took:   Duration::ZERO,
		});
		app.service_wake(crate::view::services::Capability::Procs)
			.wake();
		app.deliver_services();
		assert!(app.carly.waits.is_empty(), "the sample should settle the tool call");
	}

	#[test]
	fn picker_commands_use_the_ordinary_command_handler() {
		for command in [Command::Rename, Command::RenameSession] {
			let mut ordinary = command_app();
			let mut carly = command_app();
			command.run(&mut ordinary);
			let answer = run_command(&mut carly, command.id(), None);
			assert!(!answer.error, "{}: {}", command.id(), answer.text);
			assert!(super::super::super::menus::editing(&ordinary));
			assert_eq!(
				super::super::super::menus::editing(&carly),
				super::super::super::menus::editing(&ordinary),
				"{} opens the same rename field",
				command.id()
			);
		}
	}

	#[test]
	fn close_commands_match_ordinary_immediate_close_results() {
		for command in [Command::ClosePane, Command::CloseTab, Command::CloseSession] {
			let mut ordinary = command_app();
			let mut carly = command_app();
			let ordinary_target = ordinary.session.focus_id().unwrap();
			let carly_target = carly.session.focus_id().unwrap();
			command.run(&mut ordinary);
			let answer = run_command(&mut carly, command.id(), None);
			assert!(!answer.error, "{}: {}", command.id(), answer.text);
			assert!(ordinary.session.pane(ordinary_target).is_none());
			assert_eq!(
				carly.session.pane(carly_target).is_none(),
				ordinary.session.pane(ordinary_target).is_none(),
				"{} closes the same target",
				command.id()
			);
			assert_eq!(carly.session.tabs.len(), ordinary.session.tabs.len());
		}
	}

	#[test]
	fn close_commands_do_not_request_interactive_confirmation() {
		for command in [Command::ClosePane, Command::CloseTab, Command::CloseSession] {
			let mut app = command_app();
			app.session.settings.confirm_close = crate::settings::ConfirmClose::Always;
			let target = app.session.focus_id().unwrap();
			let answer = run_command(&mut app, command.id(), None);
			assert!(!answer.error, "{}: {}", command.id(), answer.text);
			assert!(app.session.pane(target).is_none(), "{}", command.id());
			assert!(app.session.tabs.is_empty(), "{}", command.id());
		}
	}

	#[test]
	fn unknown_command_lists_every_builtin_without_filtering() {
		let answer = run_command(&mut command_app(), "not_a_command", None);
		assert!(answer.error);
		assert!(answer.text.starts_with("Unknown command `not_a_command`."));
		for command in Command::ALL {
			assert!(answer.text.contains(command.id()), "{}", command.id());
		}
	}

	#[test]
	fn terminal_input_targets_a_non_focused_pane() {
		use std::sync::Arc;

		use parking_lot::Mutex;

		struct Input(Arc<Mutex<Vec<u8>>>);

		impl stencil_term::Link for Input {
			fn write(&mut self, bytes: &[u8]) {
				self.0.lock().extend_from_slice(bytes);
			}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn paste(&mut self, text: &str, _: Vec<(String, Vec<u8>)>) {
				self.write(text.as_bytes());
			}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}

		let mut app = command_app();
		let anchor = app.session.focus_id().unwrap();
		app.session.new_tab();
		let target = app.session.focus_id().unwrap();
		assert_ne!(target, anchor);
		app.session.focus(anchor);
		let input = Arc::new(Mutex::new(Vec::new()));
		let inbox = stencil_term::Inbox::new();
		let screen = stencil_term::Screen::with_config(
			80,
			24,
			crate::profile::config(
				stencil_term::Theme::default(),
				crate::profile::SCROLLBACK_LINES,
				Arc::new(tern_lens::Registry::default()),
			),
		);
		app.session.pane_mut(target).unwrap().term =
			Some(stencil_term::Terminal::remote(screen, Input(input.clone()), &inbox));
		let Outcome::Now(answer) = send_input(
			&mut app,
			&json!({"block": target.to_string(), "text": "echo elsewhere", "submit": true}),
			&Caller::Plugin(String::from("helper")),
		) else {
			panic!("input without a wait must answer immediately");
		};
		assert!(!answer.error, "{}", answer.text);
		assert_eq!(&*input.lock(), b"echo elsewhere\r");
		assert_eq!(app.session.focus_id(), Some(anchor));
	}

	#[test]
	fn an_interrupted_predecessor_cannot_complete_replacement_input() {
		let mut session = crate::session::Session::new(
			crate::settings::Settings::default(),
			PathBuf::from("/tmp"),
			true,
		);
		let id = session.focus_id().unwrap();
		let pane = session.pane_mut(id).unwrap();
		pane.commands.generation = 7;
		pane.commands.finished = Some(7);
		pane.commands.last = Some(crate::session::Finished {
			line:   "same command".into(),
			status: 130,
			took:   Duration::from_secs(2),
		});
		let mut app = Tern::new(session);
		let started = Instant::now();
		let wait = Wait {
			pane: id,
			started,
			deadline: started + Duration::from_secs(10),
			settle: Settle::Finished(7),
		};
		let now = started + MIN_SETTLE;
		assert!(finish(&app, &wait, now).is_none(), "predecessor finished during prompt hook");
		let pane = app.session.pane_mut(id).unwrap();
		pane.commands.generation = 8;
		pane.commands.running =
			Some(crate::session::Running { line: "same command".into(), started });
		assert!(finish(&app, &wait, now).is_none());
		let pane = app.session.pane_mut(id).unwrap();
		pane.commands.running = None;
		pane.commands.finished = Some(8);
		pane.commands.last.as_mut().unwrap().status = 0;
		let answer = finish(&app, &wait, now).unwrap();
		assert!(!answer.error);
		assert!(answer.text.contains("status 0"), "same text and duration, different lifecycle");
	}

	#[test]
	fn inspect_all_sessions_keeps_non_agent_panes() {
		let mut app = command_app();
		app.session.new_space(Some("Other".into()));
		for all in [false, true] {
			for object in ["window", "panes"] {
				let answer = inspect(
					&app,
					&json!({
						"object": object,
						"all_sessions": all,
					}),
				);
				assert!(!answer.error, "{}", answer.text);
				let value: Value = serde_json::from_str(&answer.text).unwrap();
				let panes = if object == "window" {
					&value["panes"]
				} else {
					&value
				};
				assert_eq!(
					panes["rows"].as_array().unwrap().len(),
					if all { 2 } else { 1 },
					"{object}: {value}"
				);
			}
		}
	}

	#[test]
	fn request_outline_covers_inactive_tabs_and_command_status() {
		let mut app = command_app();
		let failed = app.session.focus_id().unwrap();
		app.session.rename_tab(Some("Build"));
		app.session.pane_mut(failed).unwrap().commands.last = Some(crate::session::Finished {
			line:   "false".into(),
			status: 1,
			took:   Duration::from_secs(1),
		});
		app.session.new_tab();
		app.session.rename_tab(Some("Workers"));
		let running = app.session.focus_id().unwrap();
		app.session.pane_mut(running).unwrap().commands.running =
			Some(crate::session::Running { line: "sleep 3600".into(), started: Instant::now() });
		app.session.split(crate::layout::Axis::Row);
		let parked = app.session.focus_id().unwrap();
		assert!(app.session.park_pane(parked));
		let text = context(&mut app, Some(running));
		assert!(text.contains(&format!("  Parked\n    [{parked}] terminal")), "{text}");
		assert!(text.contains("Session \"Build\" (current)"), "{text}");
		assert!(text.contains("\"Build\""), "{text}");
		assert!(text.contains("\"Workers\" (active)"), "{text}");
		assert!(text.contains("Tree:"), "{text}");
		assert!(text.contains(&format!("[{failed}] terminal")), "{text}");
		assert!(text.contains("last `false` exited 1"), "{text}");
		assert!(text.contains("running `sleep 3600`"), "{text}");
		assert!(text.contains("← focused"), "{text}");
	}

	#[test]
	fn request_context_leaves_out_agent_screens() {
		let mut app = command_app();
		let pane = app.session.focus_id().unwrap();
		app.session.pane_mut(pane).unwrap().commands.running =
			Some(crate::session::Running { line: "omp".into(), started: Instant::now() });
		let text = context(&mut app, Some(pane));
		assert!(text.contains("an agent session; its transcript is not shared"), "{text}");
		assert!(!text.contains("```"), "{text}");
	}

	#[test]
	fn tails_note_what_they_leave_out() {
		assert_eq!(tail_of("a\nb\nc\n\n", 2), "[… 1 earlier lines]\nb\nc");
		assert_eq!(tail_of("a\nb", 5), "a\nb");
	}

	/// Runs web tool `name` (the direct tools the web client lists) on `app`.
	fn direct_call(app: &mut Tern, name: &str, args: Value) -> Answer {
		let call = Call {
			id: String::from("t"),
			name: name.to_owned(),
			args,
			origin: tern_carly::Origin::User,
		};
		let tools = direct();
		let builtin = tools
			.iter()
			.find(|builtin| builtin.tool.name == name)
			.expect("direct tool");
		let caller = caller(app, &call);
		match (builtin.run)(app, &call, &caller) {
			Outcome::Now(answer) => answer,
			Outcome::Wait(_) => panic!("{name} answers at once"),
		}
	}

	#[test]
	fn open_focuses_a_block_in_another_tab_and_switches_tabs() {
		let mut app = command_app();
		let first = app.session.focus_id().unwrap();
		let first_tab = app.session.nav.active;
		app.session.new_tab();
		let second = app.session.focus_id().unwrap();
		let second_tab = app.session.tab().expect("the second tab").id;
		assert_ne!(first, second);

		let answer = direct_call(&mut app, "open", json!({ "block": first.to_string() }));
		assert!(!answer.error, "{}", answer.text);
		assert_eq!(app.session.focus_id(), Some(first));
		assert_eq!(app.session.nav.active, first_tab);

		let answer = direct_call(&mut app, "open", json!({ "tab": second_tab.to_string() }));
		assert!(!answer.error, "{}", answer.text);
		assert_eq!(app.session.focus_id(), Some(second));

		assert!(direct_call(&mut app, "open", json!({})).error);
		assert!(direct_call(&mut app, "open", json!({ "block": "no such block" })).error);
	}

	#[test]
	fn open_shows_a_url_in_a_browser_block() {
		let mut app = command_app();
		let before = app.session.panes.len();
		let answer = direct_call(&mut app, "open", json!({ "url": "https://example.com/" }));
		assert!(!answer.error, "{}", answer.text);
		assert_eq!(app.session.panes.len(), before + 1);
		let page = app
			.session
			.focused()
			.and_then(Pane::page)
			.expect("a focused browser block");
		assert_eq!(page.url, "https://example.com/");
	}

	#[test]
	fn agents_starts_an_agent_block_owning_its_prompt() {
		let mut app = command_app();
		let answer = direct_call(
			&mut app,
			"agents",
			json!({ "prompt": "fix the build", "cwd": "/tmp", "how": "tab" }),
		);
		assert!(!answer.error, "{}", answer.text);
		let reply: Value = serde_json::from_str(&answer.text).unwrap();
		let id = reply["block"].as_u64().expect("block id");
		let pane = app.session.pane(id).expect("agent block");
		assert_eq!(super::super::super::read::kind(pane), "agent");
		assert_eq!(pane.agent.prompt.as_ref().map(|p| p.text()), Some("fix the build"));
		assert!(pane.agent.pending && pane.agent.carly_turn);
		assert_eq!(app.session.focus_id(), Some(id));

		let busy = direct_call(
			&mut app,
			"agents",
			json!({ "operation": "prompt", "block": id.to_string(), "prompt": "and again" }),
		);
		assert!(busy.error, "a pending prompt is not overwritten");
		let shell = app.session.panes.iter().find(|p| p.id != id).unwrap().id;
		let not_agent = direct_call(
			&mut app,
			"agents",
			json!({ "operation": "prompt", "block": shell.to_string(), "prompt": "hi" }),
		);
		assert!(not_agent.error, "{}", not_agent.text);
		assert!(direct_call(&mut app, "agents", json!({ "prompt": "x", "how": "sideways" })).error);
	}

	#[test]
	fn only_carlys_agent_prompts_are_her_turn() {
		let mut app = command_app();
		let tools = direct();
		let agents = tools
			.iter()
			.find(|builtin| builtin.tool.name == "agents")
			.expect("agents");
		let run = |app: &mut Tern, args: Value, caller: &Caller| {
			let call = Call {
				id: String::from("t"),
				name: String::from("agents"),
				args,
				origin: tern_carly::Origin::User,
			};
			match (agents.run)(app, &call, caller) {
				Outcome::Now(answer) => answer,
				Outcome::Wait(_) => panic!("agents answers at once"),
			}
		};
		let plugin = Caller::Plugin(String::from("helper"));
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		let answer = run(&mut app, json!({ "prompt": "fix the build", "how": "tab" }), &plugin);
		assert!(!answer.error, "{}", answer.text);
		let reply: Value = serde_json::from_str(&answer.text).unwrap();
		let id = reply["block"].as_u64().expect("block id");
		let pane = app.session.pane_mut(id).expect("agent block");
		assert!(pane.agent.pending && !pane.agent.carly_turn, "a plugin's agent is not hers");
		for (caller, hers) in [(&plugin, false), (&carly, true)] {
			let pane = app.session.pane_mut(id).expect("agent block");
			(pane.agent.prompt, pane.agent.pending, pane.agent.carly_turn) = (None, false, false);
			let prompt =
				json!({ "operation": "prompt", "block": id.to_string(), "prompt": "and again" });
			let answer = run(&mut app, prompt, caller);
			assert!(!answer.error, "{}", answer.text);
			assert_eq!(app.session.pane(id).expect("agent block").agent.carly_turn, hers);
		}
	}

	#[test]
	fn tasks_schedules_lists_and_cancels_prompt_tasks() {
		let mut app = command_app();
		let answer = direct_call(
			&mut app,
			"tasks",
			json!({ "operation": "schedule", "title": "Stand-up", "when": "in 20m",
				"prompt": "Remind the user: stand-up starts now." }),
		);
		assert!(!answer.error, "{}", answer.text);
		let reply: Value = serde_json::from_str(&answer.text).unwrap();
		let id = reply["scheduled"].as_u64().expect("task id");
		assert_ne!(id, 0);

		let listed = direct_call(&mut app, "tasks", json!({ "operation": "list" }));
		let listed: Value = serde_json::from_str(&listed.text).unwrap();
		let task = listed["tasks"]
			.as_array()
			.unwrap()
			.iter()
			.find(|t| t["id"] == id)
			.expect("listed");
		assert_eq!(task["title"], "Stand-up");
		assert_eq!(task["by"], "carly");
		assert!(task["check"].is_null());

		assert!(
			direct_call(
				&mut app,
				"tasks",
				json!({ "operation": "schedule", "title": "No prompt", "when": "in 5m" })
			)
			.error
		);
		let cancelled = direct_call(&mut app, "tasks", json!({ "operation": "cancel", "id": id }));
		assert!(!cancelled.error, "{}", cancelled.text);
		let listed = super::super::tasks::info(&app);
		assert!(listed.as_array().unwrap().iter().all(|t| t["id"] != id));
		assert!(direct_call(&mut app, "tasks", json!({ "operation": "cancel", "id": id })).error);
	}

	#[test]
	fn every_tool_has_an_object_schema_and_a_unique_name() {
		let mut tools = definitions();
		tools.extend(direct().into_iter().map(|builtin| builtin.tool));
		let mut names: Vec<&str> = tools.iter().map(|t| &*t.name).collect();
		names.sort_unstable();
		names.dedup();
		assert_eq!(names.len(), tools.len());
		for tool in &tools {
			assert_eq!(tool.parameters["type"], "object", "{}", tool.name);
			for required in tool.parameters["required"].as_array().into_iter().flatten() {
				let key = required.as_str().unwrap_or_default();
				assert!(tool.parameters["properties"].get(key).is_some(), "{}: {key}", tool.name);
			}
		}
	}
}

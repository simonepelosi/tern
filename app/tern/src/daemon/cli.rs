//! `tern ls`, `tern split`, `tern wait`, `tern open` …: the session daemon from
//! the command line.
//!
//! Built over [`super::script`] and [`super::open`] ([`SYNTAX`] lists them);
//! `tern plugin` over [`crate::plugins::cli`], `tern agents` over
//! [`super::agents`].
//! Blocks are named by id, `@focused`, title or program name, as
//! `session/block` to look in one session. Output is short and plain; `--json`
//! prints what any command found or did as JSON instead.

use std::{
	fmt::Write as _,
	io::{self, Write as _},
	path::Path,
	process::ExitCode,
	time::{Duration, Instant, SystemTime},
};

use serde::Serialize;
use stencil_term::{CaptureFormat, Mods, MouseAction, MouseButton};

use super::{
	agents,
	client::{Client, Restarted},
	open::{self, Place, Target},
	script::{self, Block, Created, Inspection, Launch, Move, Script, Tree},
	wire::{self, ClientKind, Events, ProcessInfo, Until},
};
use crate::{
	layout::{Axis, Corner, Dir},
	plugins::cli as plugin,
};

/// The commands, as `tern <command>` (`crate::completion` completes each).
pub(crate) const COMMANDS: [&str; 36] = [
	"ls",
	"inspect",
	"new",
	"split",
	"run",
	"move",
	"pip",
	"dock",
	"park",
	"unpark",
	"rename",
	"focus",
	"close",
	"kill",
	"wait",
	"keep-open",
	"hibernate",
	"wake",
	"keep-awake",
	"send",
	"capture",
	"process",
	"agents",
	"events",
	"open",
	"review",
	"db",
	"browser",
	"plugin",
	"restart",
	"reopen",
	"quick",
	"copy",
	"download",
	"upload",
	"record",
];

/// Every command's syntax, a line each (some take two), as `tern <command>
/// --help` and a wrong call show them (`crate::completion` completes every
/// flag they name).
pub(crate) const SYNTAX: [(&str, &str); 54] = [
	("ls", "tern ls [--json]                          "),
	("inspect", "tern inspect [--json]                     "),
	("new", "tern new session NAME [LAUNCH]                "),
	("new", "tern new tab [SESSION [--create]] [--no-agent] [LAUNCH]  "),
	("split", "tern split BLOCK right|down [--no-agent] [LAUNCH]  "),
	("run", "tern run BLOCK COMMAND...                 "),
	("move", "tern move BLOCK below|above|left-of|right-of BLOCK"),
	("move", "tern move BLOCK tab N|new-tab"),
	("move", "tern move BLOCK window KEY [--whole-tab]"),
	("pip", "tern pip BLOCK [--over BLOCK] [--corner tl|tr|bl|br]"),
	("dock", "tern dock BLOCK [left|right|up|down]      "),
	("park", "tern park BLOCK                           "),
	("unpark", "tern unpark BLOCK [SESSION] [--no-focus]  "),
	("rename", "tern rename SESSION|BLOCK NAME            "),
	("focus", "tern focus BLOCK                          "),
	("close", "tern close BLOCK"),
	("kill", "tern kill session SESSION"),
	("wait", "tern wait BLOCK [--until exit|prompt|idle=MS] [--timeout SECONDS]"),
	("keep-open", "tern keep-open BLOCK on|off"),
	("hibernate", "tern hibernate BLOCK"),
	("wake", "tern wake BLOCK"),
	("keep-awake", "tern keep-awake BLOCK on|off"),
	("send", "tern send BLOCK keys COMBO... | text TEXT | paste TEXT"),
	("send", "tern send BLOCK mouse press|release|move COL ROW [--button B] [--mods M]"),
	("capture", "tern capture BLOCK [--html|--ansi] [--scrollback] [--surfaces]"),
	("process", "tern process BLOCK [--json]"),
	("agents", "tern agents [--all-windows] [--json]      "),
	("agents", "tern agents transcript AGENT [--last N] [--json]"),
	("agents", "tern agents wait AGENT [--until STATE,...] [--timeout SECONDS] [--json]"),
	("events", "tern events [--filter KIND,...]           "),
	("open", "tern open [--split right|down|--tab|--preview] [--wait] PATH[:LINE[:COL]]..."),
	("review", "tern review [--base REF] [--name NAME] [--focus] [DIR]"),
	(
		"db",
		"tern db PATH|--project FILE [--read-only] [--sql FILE]... [--table T] [--import-csv \
		 FILE]...",
	),
	("browser", "tern browser JSON [--timeout SECONDS]     "),
	("browser", "tern browser extension add PATH|ZIP       "),
	("browser", "tern browser extension list | remove ID   "),
	("plugin", "tern plugin list                          "),
	("plugin", "tern plugin reload [ID]                   "),
	("plugin", "tern plugin dir                           "),
	("plugin", "tern plugin install SRC [--force]         "),
	("plugin", "tern plugin remove ID"),
	("plugin", "tern plugin link DIR | unlink ID          "),
	("plugin", "tern plugin types DIR                     "),
	("plugin", "tern plugin test DIR [SCENARIO...] [--out DIR]"),
	("plugin", "                                          "),
	("plugin", "      "),
	("restart", "tern restart [--json]                     "),
	("reopen", "tern reopen [KEY...] [--json]             "),
	("quick", "tern quick                                "),
	("copy", "tern copy [TEXT...]                       "),
	("download", "tern download PATH...                     "),
	("upload", "tern upload [DIR]                         "),
	("record", "tern record [DIR]                         "),
	("record", "tern record stop                          "),
];

/// Descriptions paired with the syntax entries, separate from completion words.
const SYNTAX_DESCRIPTIONS: [Option<&str>; SYNTAX.len()] = [
	Some("daemon.cli.ls_summary"),
	Some("daemon.cli.inspect_summary"),
	Some("daemon.cli.new_summary"),
	Some("daemon.cli.new_summary_2"),
	Some("daemon.cli.split_summary"),
	Some("daemon.cli.run_summary"),
	None,
	None,
	None,
	None,
	Some("daemon.cli.dock_summary"),
	Some("daemon.cli.park_summary"),
	Some("daemon.cli.unpark_summary"),
	Some("daemon.cli.rename_summary"),
	Some("daemon.cli.focus_summary"),
	None,
	None,
	None,
	None,
	None,
	None,
	None,
	None,
	None,
	None,
	None,
	Some("daemon.cli.agents_summary"),
	None,
	None,
	Some("daemon.cli.events_summary"),
	None,
	None,
	None,
	Some("daemon.cli.browser_summary"),
	Some("daemon.cli.browser_extension_add_summary"),
	Some("daemon.cli.browser_extension_list_summary"),
	Some("daemon.cli.plugin_summary"),
	Some("daemon.cli.plugin_summary_2"),
	Some("daemon.cli.plugin_summary_3"),
	Some("daemon.cli.plugin_summary_4"),
	None,
	Some("daemon.cli.plugin_summary_5"),
	Some("daemon.cli.plugin_summary_6"),
	None,
	Some("daemon.cli.plugin_test_summary"),
	Some("daemon.cli.plugin_summary_7"),
	Some("daemon.cli.restart_summary"),
	Some("daemon.cli.reopen_summary"),
	Some("daemon.cli.quick_summary"),
	Some("daemon.cli.copy_summary"),
	Some("daemon.cli.download_summary"),
	Some("daemon.cli.upload_summary"),
	Some("daemon.cli.record_summary"),
	Some("daemon.cli.record_summary_2"),
];

/// Which window's sessions a command works on.
fn window_note() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("daemon.cli.window_note")
}

/// What LAUNCH means, for commands that start a block.
fn launch_note() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("daemon.cli.launch_note")
}

/// What BLOCK means, for commands that name one.
fn block_note() -> std::borrow::Cow<'static, str> {
	stencil_i18n::tr!("daemon.cli.block_note")
}

/// Details of the commands that have more to say than their syntax.
const DETAILS: [(&str, &str); 20] = [
	("record", "daemon.cli.record_details"),
	("move", "daemon.cli.move_details"),
	("download", "daemon.cli.download_details"),
	("upload", "daemon.cli.upload_details"),
	("copy", "daemon.cli.copy_details"),
	("capture", "daemon.cli.capture_details"),
	("quick", "daemon.cli.quick_details"),
	("wait", "daemon.cli.wait_details"),
	("agents", "daemon.cli.agents_details"),
	("pip", "daemon.cli.pip_details"),
	("dock", "daemon.cli.dock_details"),
	("park", "daemon.cli.park_details"),
	("unpark", "daemon.cli.unpark_details"),
	("open", "daemon.cli.open_details"),
	("review", "daemon.cli.review_details"),
	("db", "daemon.cli.db_details"),
	("browser", "daemon.cli.browser_details"),
	("plugin", "daemon.cli.plugin_details"),
	("reopen", "daemon.cli.reopen_details"),
	("restart", "daemon.cli.restart_details"),
];

/// `tern <name>`'s usage: its syntax, what its words mean and its details,
/// then where every command is listed. An unknown `name` gets the commands'
/// names instead of a syntax.
fn usage(name: &str) -> String {
	if name == "debug" {
		return stencil_i18n::tr!("daemon.cli.debug_crash_pane_crashes_pane_s").into_owned();
	}
	let lines: Vec<&str> = SYNTAX
		.iter()
		.filter(|(n, _)| *n == name)
		.map(|(_, l)| *l)
		.collect();
	let mut text = if lines.is_empty() {
		stencil_i18n::tr!(
			"daemon.cli.command_command",
			value_1 = stencil_i18n::Arg::display(&COMMANDS.join(", ")),
		)
	} else {
		SYNTAX
			.iter()
			.zip(SYNTAX_DESCRIPTIONS)
			.filter(|((command, _), _)| *command == name)
			.map(|((_, syntax), key)| match key {
				Some(key) => format!("{syntax}{}", crate::i18n::t(key)),
				None => (*syntax).to_owned(),
			})
			.collect::<Vec<_>>()
			.join("\n")
	};
	if lines.iter().any(|l| l.contains("LAUNCH")) {
		text.push_str("\n\n");
		text.push_str(&launch_note());
	}
	if lines
		.iter()
		.any(|l| l.contains("BLOCK") || l.contains("SESSION"))
	{
		text.push_str("\n\n");
		text.push_str(&block_note());
	}
	if let Some((_, details)) = DETAILS.iter().find(|(n, _)| *n == name) {
		text.push_str("\n\n");
		text.push_str(&crate::i18n::tf(details, &[]));
	}
	// The plugins directory, restarts and the quick terminal are the
	// machine's, not a window's, and reopen names its windows itself;
	// transfers go to the window showing the pane.
	if !matches!(name, "plugin" | "restart" | "reopen" | "quick" | "download" | "upload") {
		text.push_str("\n\n");
		text.push_str(&window_note());
	}
	text.push_str(&stencil_i18n::tr!("daemon.cli.help_footer"));
	text
}

/// Flags that take a value.
const VALUED: [&str; 18] = [
	"--window",
	"--cwd",
	"--until",
	"--timeout",
	"--filter",
	"--button",
	"--mods",
	"--over",
	"--corner",
	"--split",
	"--sql",
	"--table",
	"--import-csv",
	"--project",
	"--last",
	"--out",
	"--base",
	"--name",
];
/// The flags of a block's launch.
const SESSION_LAUNCH: [&str; 3] = ["--cwd", "--keep-open", "--end-on-success"];
const LAUNCH: [&str; 4] = ["--cwd", "--keep-open", "--end-on-success", "--no-agent"];
/// The flags of `tern new tab SESSION`: [`LAUNCH`]'s, and making SESSION
/// when it is missing.
const NEW_TAB: [&str; 5] = ["--create", "--cwd", "--keep-open", "--end-on-success", "--no-agent"];

/// Whether `tern <name>` is one of these commands.
pub fn handles(name: &str) -> bool {
	name == "debug" || COMMANDS.contains(&name)
}

/// Runs `tern <command> …` (the process's arguments).
pub fn main() -> ExitCode {
	let mut raw = std::env::args().skip(1);
	let name = raw.next().unwrap_or_default();
	let _span = tracing::debug_span!("script_command", kind = %name).entered();
	let outcome = Args::parse(raw).map_err(Fail::Usage).and_then(|args| {
		if args.has("--help") || args.words.iter().any(|w| w == "-h") {
			out(&usage(&name));
			return Ok(ExitCode::SUCCESS);
		}
		run(&name, &args)
	});
	finish(&name, outcome)
}

/// `tern <name>`'s exit code for `outcome`, saying on standard error why it
/// failed.
fn finish(name: &str, outcome: Result<ExitCode, Fail>) -> ExitCode {
	match outcome {
		Ok(code) => code,
		Err(Fail::Usage(why)) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.cli.message_2",
					name = stencil_i18n::Arg::display(&name),
					why = stencil_i18n::Arg::display(&why),
					usage = stencil_i18n::Arg::display(&usage(name)),
				)
			);
			ExitCode::from(2)
		},
		Err(Fail::Io(error)) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.cli.message_3",
					name = stencil_i18n::Arg::display(&name),
					error = stencil_i18n::Arg::display(&error),
				)
			);
			ExitCode::from(if error.kind() == io::ErrorKind::TimedOut {
				124
			} else {
				1
			})
		},
	}
}

/// Why a command failed.
#[derive(Debug)]
enum Fail {
	/// It was called wrong (exit code 2, with the usage).
	Usage(String),
	/// It could not be done.
	Io(io::Error),
}

impl From<io::Error> for Fail {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

/// A command's words, flags and what follows `--`.
#[derive(Debug, Default)]
struct Args {
	/// Words, in order.
	words:   Vec<String>,
	/// `--name` or `--name value` flags.
	flags:   Vec<(String, Option<String>)>,
	/// The words after `--`.
	command: Vec<String>,
}

impl Args {
	/// Sorts `raw` into words, flags (`--name=value` or, for [`VALUED`]
	/// ones, `--name value`) and the words after `--`.
	fn parse(raw: impl IntoIterator<Item = String>) -> Result<Self, String> {
		let mut args = Self::default();
		let mut raw = raw.into_iter();
		while let Some(arg) = raw.next() {
			if arg == "--" {
				args.command.extend(raw);
				break;
			}
			if !arg.starts_with("--") {
				args.words.push(arg);
			} else if let Some((name, value)) = arg.split_once('=') {
				args.flags.push((name.to_owned(), Some(value.to_owned())));
			} else if VALUED.contains(&arg.as_str()) {
				let value = raw.next().ok_or_else(|| {
					stencil_i18n::tr!("daemon.cli.takes_value", arg = stencil_i18n::Arg::display(&arg),)
				})?;
				args.flags.push((arg, Some(value)));
			} else {
				args.flags.push((arg, None));
			}
		}
		Ok(args)
	}

	/// Fails for flags other than `allowed`, `--json` and `--window`.
	fn allow(&self, allowed: &[&str]) -> Result<(), Fail> {
		self
			.flags
			.iter()
			.find(|(name, _)| {
				name != "--json" && name != "--window" && !allowed.contains(&name.as_str())
			})
			.map_or(Ok(()), |(name, _)| {
				Err(Fail::Usage(stencil_i18n::tr!(
					"daemon.cli.unknown_flag",
					name = stencil_i18n::Arg::display(&name),
				)))
			})
	}

	/// The window key to work on: `--window`, else the [`script::window`]
	/// of the pane this runs in.
	fn window(&self) -> String {
		self
			.value("--window")
			.map_or_else(script::window, str::to_owned)
	}

	/// A script connected for the window key to work on: `--window`'s (a
	/// key that has no window fails, naming the keys that do,
	/// [`Script::check_window`]), else the window of the pane this runs in
	/// ([`Script::connect_here`]).
	fn script(&self) -> Result<Script, Fail> {
		let Some(key) = self.value("--window") else {
			return Ok(Script::connect_cli_here()?);
		};
		let script = Script::connect_cli(key)?;
		script.check_window(key)?;
		Ok(script)
	}

	/// Fails when `--window` names a key that has no window of a daemon
	/// that answers ([`Self::script`]); with no daemon there is nothing to
	/// check (opening starts Tern).
	fn check_window(&self) -> Result<(), Fail> {
		if let Some(key) = self.value("--window")
			&& let Ok(script) = Script::connect(key)
		{
			script.check_window(key)?;
		}
		Ok(())
	}

	/// Whether flag `name` is given.
	fn has(&self, name: &str) -> bool {
		self.flags.iter().any(|(n, _)| n == name)
	}

	/// Every value of repeatable flag `name`, in order.
	fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
		self
			.flags
			.iter()
			.filter(move |(n, _)| n == name)
			.filter_map(|(_, v)| v.as_deref())
	}

	/// Flag `name`'s value.
	fn value(&self, name: &str) -> Option<&str> {
		self
			.flags
			.iter()
			.find(|(n, _)| n == name)
			.and_then(|(_, v)| v.as_deref())
	}

	/// Launch flags. The words after `--` travel separately until the
	/// script knows which shell the block would run.
	fn launch(&self, here: bool) -> Launch {
		let cwd = self.value("--cwd").map(str::to_owned).or_else(|| {
			here
				.then(|| std::env::current_dir().ok())
				.flatten()
				.map(|d| d.to_string_lossy().into_owned())
		});
		Launch {
			command: None,
			no_agent: self.has("--no-agent"),
			cwd,
			keep_open: self.has("--keep-open"),
			end_on_success: self.has("--end-on-success"),
		}
	}

	/// `--timeout`'s seconds, if given.
	fn timeout(&self) -> Result<Option<Duration>, Fail> {
		self
			.value("--timeout")
			.map(|s| {
				s.parse::<f64>()
					.ok()
					.and_then(|secs| Duration::try_from_secs_f64(secs).ok())
					.ok_or_else(|| {
						Fail::Usage(stencil_i18n::tr!(
							"daemon.cli.timeout_takes_seconds",
							s = stencil_i18n::Arg::display(&s),
						))
					})
			})
			.transpose()
	}

	/// The text a command types: its words from `from` on, else the words
	/// after `--`, joined by spaces.
	fn text(&self, from: usize) -> String {
		let words = self.words.get(from..).unwrap_or_default();
		if words.is_empty() {
			self.command.join(" ")
		} else {
			words.join(" ")
		}
	}
}

/// Runs command `name` with `args`.
fn run(name: &str, args: &Args) -> Result<ExitCode, Fail> {
	let json = args.has("--json");
	let words: Vec<&str> = args.words.iter().map(String::as_str).collect();
	match (name, words.as_slice()) {
		("debug", ["crash-pane"]) => {
			if !args.flags.is_empty() || !args.command.is_empty() {
				return Err(Fail::Usage(
					stencil_i18n::tr!("daemon.cli.crash_pane_takes_no_flags_arguments",).into_owned(),
				));
			}
			open::crash_pane()?;
			Ok(ExitCode::SUCCESS)
		},
		("ls", []) => {
			args.allow(&[])?;
			let tree = args.script()?.tree();
			if json {
				print_json(&tree)?;
			} else {
				out(&tree_text(&tree, false));
			}
			Ok(ExitCode::SUCCESS)
		},
		("inspect", []) => {
			args.allow(&[])?;
			let inspection = args.script()?.inspect();
			if json {
				print_json(&inspection)?;
			} else {
				out(&inspection_text(&inspection));
			}
			Ok(ExitCode::SUCCESS)
		},
		("new", ["session", session]) => {
			args.allow(&SESSION_LAUNCH)?;
			let created =
				args
					.script()?
					.new_session_with_args(session, &args.launch(true), &args.command)?;
			print_created(created, json)?;
			Ok(ExitCode::SUCCESS)
		},
		("new", ["tab", session]) if args.has("--create") => {
			args.allow(&NEW_TAB)?;
			let created =
				args
					.script()?
					.new_tab_in_named(session, &args.launch(true), &args.command)?;
			print_created(created, json)?;
			Ok(ExitCode::SUCCESS)
		},
		("new", ["tab", rest @ ..]) if rest.len() <= 1 => {
			args.allow(&LAUNCH)?;
			let mut script = args.script()?;
			let session = match rest {
				[session] => script.session(session)?,
				_ => script.shown_session()?,
			};
			let created = script.new_tab_with_args(session, &args.launch(true), &args.command)?;
			print_created(created, json)?;
			Ok(ExitCode::SUCCESS)
		},
		("split", [block, dir]) => {
			args.allow(&LAUNCH)?;
			let axis = match *dir {
				"right" => Axis::Row,
				"down" => Axis::Column,
				_ => {
					return Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.split_goes_right_down",
						dir = stencil_i18n::Arg::display(&dir),
					)));
				},
			};
			let mut script = args.script()?;
			let block = script.resolve(block)?;
			let created = script.split_with_args(block, axis, &args.launch(false), &args.command)?;
			print_created(created, json)?;
			Ok(ExitCode::SUCCESS)
		},
		("run", [block, ..]) => {
			args.allow(&[])?;
			let command = args.text(1);
			if command.is_empty() {
				return Err(Fail::Usage(
					stencil_i18n::tr!("daemon.cli.run_takes_command").into_owned(),
				));
			}
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.run(block, &command)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("move", [block, to @ ..]) => {
			args.allow(&["--whole-tab"])?;
			let mut script = args.script()?;
			let pane = script.resolve(block)?;
			let to = match to {
				["tab", n] => Move::Tab(n.parse().map_err(|_| {
					Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.no_tab_number",
						n = stencil_i18n::Arg::display(&n),
					))
				})?),
				["new-tab"] => Move::NewTab,
				["window", key] => {
					Move::Window { key: (*key).to_owned(), tab: args.has("--whole-tab") }
				},
				[side, target] => {
					let dir = match *side {
						"below" => Dir::Down,
						"above" => Dir::Up,
						"left-of" => Dir::Left,
						"right-of" => Dir::Right,
						_ => {
							let why = stencil_i18n::tr!(
								"daemon.cli.block_goes_below_above_left_right",
								side = stencil_i18n::Arg::display(&side),
							);
							return Err(Fail::Usage(why));
						},
					};
					Move::Beside(dir, script.resolve_near(target, Some(pane))?)
				},
				_ => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.move_takes_where_block_goes",).into_owned(),
					));
				},
			};
			script.move_block(pane, to)?;
			done(json, "block", pane)?;
			Ok(ExitCode::SUCCESS)
		},
		("pip", [block]) => {
			args.allow(&["--over", "--corner"])?;
			let corner = args
				.value("--corner")
				.map(|c| {
					let why = || {
						Fail::Usage(stencil_i18n::tr!(
							"daemon.cli.corner_tl_tr_bl_br",
							c = stencil_i18n::Arg::display(&c),
						))
					};
					Corner::parse(c).ok_or_else(why)
				})
				.transpose()?;
			let mut script = args.script()?;
			let pane = script.resolve(block)?;
			let over = args
				.value("--over")
				.map(|over| script.resolve_near(over, Some(pane)))
				.transpose()?;
			script.pip(pane, over, corner)?;
			done(json, "block", pane)?;
			Ok(ExitCode::SUCCESS)
		},
		("dock", [block, side @ ..]) if side.len() <= 1 => {
			args.allow(&[])?;
			let dir = side
				.first()
				.map(|side| match *side {
					"left" => Ok(Dir::Left),
					"right" => Ok(Dir::Right),
					"up" => Ok(Dir::Up),
					"down" => Ok(Dir::Down),
					_ => {
						let why = stencil_i18n::tr!(
							"daemon.cli.block_docks_left_right_up_down",
							side = stencil_i18n::Arg::display(&side),
						);
						Err(Fail::Usage(why))
					},
				})
				.transpose()?;
			let mut script = args.script()?;
			let pane = script.resolve(block)?;
			script.dock(pane, dir)?;
			done(json, "block", pane)?;
			Ok(ExitCode::SUCCESS)
		},
		("park", [block]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let pane = script.resolve(block)?;
			script.park(pane)?;
			done(json, "block", pane)?;
			Ok(ExitCode::SUCCESS)
		},
		("unpark", [block, session @ ..]) if session.len() <= 1 => {
			args.allow(&["--no-focus"])?;
			let mut script = args.script()?;
			let pane = script.resolve(block)?;
			let session = session
				.first()
				.map(|session| script.session(session))
				.transpose()?;
			script.unpark(pane, session, !args.has("--no-focus"))?;
			done(json, "block", pane)?;
			Ok(ExitCode::SUCCESS)
		},
		("rename", ["session", session, name]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let session = script.session(session)?;
			script.rename_session(session, name)?;
			done(json, "session", session)?;
			Ok(ExitCode::SUCCESS)
		},
		("rename", ["tab", block, name]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let block = script.resolve(block)?;
			script.rename_tab(block, Some(*name))?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("rename", [target, name]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			if let Ok(session) = script.session(target) {
				script.rename_session(session, name)?;
				done(json, "session", session)?;
				return Ok(ExitCode::SUCCESS);
			}
			let block = script.resolve(target)?;
			script.rename_tab(block, Some(*name))?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("focus", [block]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let block = script.resolve(block)?;
			script.focus(block)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("close", [block]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let block = script.resolve(block)?;
			script.close(block)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("kill", ["session", session]) => {
			args.allow(&[])?;
			let mut script = args.script()?;
			let session = script.session(session)?;
			script.kill_session(session)?;
			done(json, "session", session)?;
			Ok(ExitCode::SUCCESS)
		},
		("wait", [block]) => {
			args.allow(&["--until", "--timeout"])?;
			let until = until(args.value("--until").unwrap_or("exit"))?;
			let timeout = args.timeout()?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			let status = script.wait(block, until, timeout)?;
			if json {
				print_json(&serde_json::json!({ "block": block, "status": status }))?;
			}
			Ok(status.map_or(ExitCode::SUCCESS, |s| ExitCode::from(u8::try_from(s).unwrap_or(1))))
		},
		#[cfg(target_os = "macos")]
		("browser", ["extension", "add", path]) => {
			args.allow(&[])?;
			let added = crate::webext::add(std::path::Path::new(path))?;
			if json {
				print_json(&serde_json::json!({
					"id": added.id,
					"name": added.name,
					"version": added.version,
					"dir": added.dir,
				}))?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.extension_added",
					name = stencil_i18n::Arg::display(&added.name),
					version = stencil_i18n::Arg::display(&added.version),
					id = stencil_i18n::Arg::display(&added.id),
				));
			}
			Ok(ExitCode::SUCCESS)
		},
		#[cfg(target_os = "macos")]
		("browser", ["extension", "remove", id]) => {
			args.allow(&[])?;
			crate::webext::remove(id)?;
			if json {
				print_json(&serde_json::json!({ "removed": id }))?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.extension_removed",
					id = stencil_i18n::Arg::display(&id),
				));
			}
			Ok(ExitCode::SUCCESS)
		},
		#[cfg(target_os = "macos")]
		("browser", ["extension", "list"]) => {
			args.allow(&[])?;
			let installed = crate::webext::installed();
			if json {
				let list: Vec<_> = installed
					.iter()
					.map(|e| {
						serde_json::json!({
							"id": e.id,
							"name": e.name,
							"version": e.version,
							"dir": e.dir,
						})
					})
					.collect();
				print_json(&list)?;
			} else if installed.is_empty() {
				out(&stencil_i18n::tr!("daemon.cli.no_extensions"));
			} else {
				let lines: Vec<String> = installed
					.iter()
					.map(|e| {
						format!("{}\t{} {}", e.id, e.name, e.version)
							.trim_end()
							.to_owned()
					})
					.collect();
				out(&lines.join("\n"));
			}
			Ok(ExitCode::SUCCESS)
		},
		#[cfg(not(target_os = "macos"))]
		("browser", ["extension", ..]) => Err(Fail::Io(io::Error::new(
			io::ErrorKind::Unsupported,
			stencil_i18n::tr!("daemon.cli.extensions_macos_only").into_owned(),
		))),
		("browser", [op]) => {
			args.allow(&["--timeout"])?;
			let timeout = args.timeout()?;
			let answer = args.script()?.browser(op, timeout)?;
			out(&answer);
			let ok =
				serde_json::from_str::<serde_json::Value>(&answer).is_ok_and(|a| a.get("ok").is_some());
			Ok(if ok {
				ExitCode::SUCCESS
			} else {
				ExitCode::FAILURE
			})
		},
		("keep-open", [block, on]) => {
			args.allow(&[])?;
			let on = match *on {
				"on" => true,
				"off" => false,
				_ => {
					return Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.keep_open_off",
						on = stencil_i18n::Arg::display(&on),
					)));
				},
			};
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.keep_open(block, on)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("hibernate", [block]) => {
			args.allow(&[])?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.hibernate(block)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("wake", [block]) => {
			args.allow(&[])?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.wake(block)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("keep-awake", [block, on]) => {
			args.allow(&[])?;
			let on = match *on {
				"on" => true,
				"off" => false,
				_ => {
					return Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.keep_awake_off",
						on = stencil_i18n::Arg::display(&on),
					)));
				},
			};
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.keep_awake(block, on)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("send", [block, "keys", combos @ ..]) if !combos.is_empty() => {
			args.allow(&[])?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.send_keys(block, combos)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("send", [block, how @ ("text" | "paste"), ..]) => {
			args.allow(&[])?;
			let text = args.text(2);
			let script = args.script()?;
			let block = script.resolve(block)?;
			if *how == "text" {
				script.type_text(block, &text)?;
			} else {
				script.paste(block, &text)?;
			}
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("send", [block, "mouse", action, col, row]) => {
			args.allow(&["--button", "--mods"])?;
			let (action, button, cell, mods) = mouse(args, action, (*col, *row))?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			script.mouse(block, action, button, cell, mods)?;
			done(json, "block", block)?;
			Ok(ExitCode::SUCCESS)
		},
		("open", _) => {
			args.allow(&["--wait", "--split", "--tab", "--preview"])?;
			let place = match (args.value("--split"), args.has("--tab"), args.has("--preview")) {
				(None, false, false) => Place::Default,
				(Some("right"), false, false) => Place::Right,
				(Some("down"), false, false) => Place::Down,
				(Some(dir), false, false) => {
					return Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.split_goes_right_down",
						dir = stencil_i18n::Arg::display(&dir),
					)));
				},
				(None, true, false) => Place::Tab,
				(None, false, true) => Place::Preview,
				_ => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.pick_one_split_tab_preview",).into_owned(),
					));
				},
			};
			let cwd = std::env::current_dir()?;
			let files: Vec<Target> = args
				.words
				.iter()
				.chain(&args.command)
				.map(|word| Target::parse(word, &cwd))
				.collect();
			if files.is_empty() {
				return Err(Fail::Usage(stencil_i18n::tr!("daemon.cli.open_takes_file").into_owned()));
			}
			args.check_window()?;
			let opened = open::open(&files, place, args.has("--wait"), args.value("--window"))?;
			if json {
				print_json(&opened)?;
			}
			Ok(if opened.discarded {
				ExitCode::FAILURE
			} else {
				ExitCode::SUCCESS
			})
		},
		("review", words) if words.len() <= 1 => {
			args.allow(&["--base", "--name", "--focus"])?;
			let cwd = std::env::current_dir()?;
			let dir = cwd.join(words.first().copied().unwrap_or("."));
			let path = dunce::canonicalize(&dir).unwrap_or(dir);
			if !path.is_dir() {
				return Err(Fail::Usage(stencil_i18n::tr!(
					"daemon.cli.review_takes_a_directory",
					dir = stencil_i18n::Arg::display(&path.display()),
				)));
			}
			let review = open::Review {
				path:  path.to_string_lossy().into_owned(),
				base:  args.value("--base").map(str::to_owned),
				name:  args
					.value("--name")
					.map(str::trim)
					.filter(|name| !name.is_empty())
					.map(str::to_owned),
				focus: args.has("--focus"),
			};
			args.check_window()?;
			let opened = open::open_review(&review, args.value("--window"))?;
			if json {
				print_json(&opened)?;
			}
			Ok(ExitCode::SUCCESS)
		},
		("db", words) => {
			args.allow(&[
				"--read-only",
				"--sql",
				"--table",
				"--import-csv",
				"--project",
				"--split",
				"--tab",
			])?;
			let place = match (args.value("--split"), args.has("--tab")) {
				(None, false) => Place::Default,
				(Some("right"), false) => Place::Right,
				(Some("down"), false) => Place::Down,
				(Some(dir), false) => {
					return Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.split_goes_right_down",
						dir = stencil_i18n::Arg::display(&dir),
					)));
				},
				(None, true) => Place::Tab,
				_ => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.pick_one_split_tab",).into_owned(),
					));
				},
			};
			let cwd = std::env::current_dir()?;
			let absolute = |p: &str| {
				let path = cwd.join(p);
				dunce::canonicalize(&path).unwrap_or(path)
			};
			let path = match (words, args.value("--project")) {
				([path], None) => absolute(path),
				([], Some(project)) => absolute(project),
				([], None) => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.db_takes_database_file",).into_owned(),
					));
				},
				_ => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.db_takes_one_database_file_project",).into_owned(),
					));
				},
			};
			let files =
				|flag: &str| -> Vec<std::path::PathBuf> { args.values(flag).map(&absolute).collect() };
			let db = open::Database {
				path:      path.to_string_lossy().into_owned(),
				read_only: args.has("--read-only"),
				startup:   crate::session::sqlite::Startup {
					project:    false,
					sql:        files("--sql"),
					table:      args.value("--table").map(str::to_owned),
					import_csv: files("--import-csv"),
				},
			};
			args.check_window()?;
			let opened = open::open_database(&db, place, args.value("--window"))?;
			if json {
				print_json(&opened)?;
			}
			Ok(ExitCode::SUCCESS)
		},
		("capture", [block]) => {
			args.allow(&["--html", "--ansi", "--scrollback", "--surfaces"])?;
			let format = match (args.has("--html"), args.has("--ansi")) {
				(true, true) => {
					return Err(Fail::Usage(
						stencil_i18n::tr!("daemon.cli.pick_html_ansi",).into_owned(),
					));
				},
				(true, false) => CaptureFormat::Html,
				(false, true) => CaptureFormat::Ansi,
				(false, false) => CaptureFormat::Text,
			};
			let script = args.script()?;
			let block = script.resolve(block)?;
			let text = script.capture(block, format, stencil_term::Capture {
				scrollback: args.has("--scrollback"),
				surfaces:   args.has("--surfaces"),
			})?;
			if json {
				print_json(&serde_json::json!({ "block": block, "text": text }))?;
			} else {
				out(&text);
			}
			Ok(ExitCode::SUCCESS)
		},
		("process", [block]) => {
			args.allow(&[])?;
			let script = args.script()?;
			let block = script.resolve(block)?;
			let process = script.process(block)?;
			if json {
				print_json(&process)?;
			} else {
				out(&process_text(&process));
			}
			Ok(ExitCode::SUCCESS)
		},
		("agents", []) => {
			args.allow(&["--all-windows"])?;
			let everywhere = args.has("--all-windows");
			let script = args.script()?;
			let rows = if everywhere {
				agents::everywhere(&script)?
			} else {
				agents::list(&script)?
			};
			if json {
				print_json(&rows)?;
			} else {
				out(&agents::text(&rows, everywhere));
			}
			Ok(ExitCode::SUCCESS)
		},
		("agents", ["transcript", agent]) => {
			args.allow(&["--last"])?;
			let last = args
				.value("--last")
				.map(|n| {
					n.parse::<u16>().map_err(|_| {
						Fail::Usage(stencil_i18n::tr!(
							"daemon.cli.last_takes_a_count",
							n = stencil_i18n::Arg::display(&n),
						))
					})
				})
				.transpose()?;
			let messages = agents::transcript(&args.script()?, agent, last)?;
			if json {
				print_json(&messages)?;
			} else {
				out(&agents::transcript_text(&messages));
			}
			Ok(ExitCode::SUCCESS)
		},
		("agents", ["wait", agent]) => {
			args.allow(&["--until", "--timeout"])?;
			let until = args
				.value("--until")
				.unwrap_or("idle")
				.split(',')
				.try_fold(agents::Until::default(), |until, word| match word.trim() {
					"idle" => Ok(agents::Until { idle: true, ..until }),
					"waiting_input" => Ok(agents::Until { waiting_input: true, ..until }),
					_ => Err(Fail::Usage(stencil_i18n::tr!(
						"daemon.cli.agents_until",
						word = stencil_i18n::Arg::display(&word),
					))),
				})?;
			let timeout = args.timeout()?.unwrap_or(agents::WAIT);
			let row = agents::wait(&args.script()?, agent, until, timeout)?;
			if json {
				print_json(&row)?;
			} else {
				// Told which states end the wait, it says which one did.
				if args.has("--until") {
					out(row["state"].as_str().unwrap_or_default());
				}
				if let Some(message) = row["last_message"].as_str() {
					out(message);
				}
			}
			Ok(ExitCode::SUCCESS)
		},
		("events", []) => {
			args.allow(&["--filter"])?;
			let events = match args.value("--filter") {
				Some(names) => names.split(',').try_fold(Events::NONE, |set, name| {
					Events::named(name.trim())
						.map(|kind| set.with(kind))
						.ok_or_else(|| {
							Fail::Usage(stencil_i18n::tr!(
								"daemon.cli.no_event_called",
								name = stencil_i18n::Arg::display(&name),
							))
						})
				})?,
				None => Events::ALL,
			};
			let script = args.script()?;
			let feed = script.events(events);
			let mut stdout = io::stdout().lock();
			while let Some(event) = feed.recv() {
				let line = serde_json::to_string(&event).map_err(io::Error::other)?;
				// Whoever reads stopped reading.
				if writeln!(stdout, "{line}")
					.and_then(|()| stdout.flush())
					.is_err()
				{
					return Ok(ExitCode::SUCCESS);
				}
			}
			Err(Fail::Io(io::Error::new(
				io::ErrorKind::ConnectionAborted,
				stencil_i18n::tr!("daemon.cli.session_stopped",).into_owned(),
			)))
		},
		("restart", []) => {
			args.allow(&[])?;
			restart(json)
		},
		("record", ["stop"]) => {
			args.allow(&[])?;
			record(args, None, true)
		},
		("record", rest) if rest.len() <= 1 => {
			args.allow(&[])?;
			let cwd = std::env::current_dir()?;
			let dir = rest.first().map(|dir| cwd.join(dir));
			record(args, dir.as_deref(), false)
		},
		("quick", []) => {
			args.allow(&[])?;
			quick()
		},
		("reopen", keys) => {
			args.allow(&[])?;
			let keys = keys
				.iter()
				.copied()
				.chain(args.value("--window"))
				.map(str::to_owned)
				.collect();
			reopen(keys, json)
		},
		("download", _) => {
			args.allow(&[])?;
			let cwd = std::env::current_dir()?;
			let files = args
				.words
				.iter()
				.chain(&args.command)
				.map(|word| remote(&cwd, word))
				.collect::<Result<Vec<_>, _>>()?;
			if files.is_empty() {
				return Err(Fail::Usage(
					stencil_i18n::tr!("daemon.cli.download_takes_file_folder",).into_owned(),
				));
			}
			let paths = open::transfer(open::Transfer::Download { files })?;
			transferred(&paths, json)
		},
		("upload", words) if words.len() <= 1 && args.command.is_empty() => {
			args.allow(&[])?;
			let cwd = std::env::current_dir()?;
			let dir = words.first().map_or_else(|| cwd.clone(), |w| cwd.join(w));
			let dir = dunce::canonicalize(&dir)
				.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", dir.display())))?;
			if !dir.is_dir() {
				return Err(Fail::Usage(stencil_i18n::tr!(
					"daemon.cli.folder",
					dir = stencil_i18n::Arg::display(&dir.display()),
				)));
			}
			let dir = dir.to_string_lossy().into_owned();
			let paths = open::transfer(open::Transfer::Upload { dir })?;
			transferred(&paths, json)
		},
		("copy", _) => {
			args.allow(&[])?;
			let text = (!args.words.is_empty() || !args.command.is_empty()).then(|| args.text(0));
			super::copy::copy(text.as_deref())?;
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["list"]) => {
			args.allow(&[])?;
			let catalog = plugin::catalog(&args.window());
			if json {
				print_json(&catalog)?;
			} else {
				out(&plugin::text(&catalog));
			}
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["reload", rest @ ..]) if rest.len() <= 1 => {
			args.allow(&[])?;
			let id = rest.first().map_or_default(|id| *id);
			let catalog = plugin::reload(&args.window(), id)?;
			if json {
				print_json(&catalog)?;
			} else {
				out(&plugin::text(&catalog));
			}
			Ok(if plugin::healthy(&catalog) {
				ExitCode::SUCCESS
			} else {
				ExitCode::FAILURE
			})
		},
		("plugin", ["dir"]) => {
			args.allow(&[])?;
			let dir = plugin::plugins_dir()?;
			if json {
				print_json(&serde_json::json!({ "dir": dir }))?;
			} else {
				out(&dir.display().to_string());
			}
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["install", source]) => {
			args.allow(&["--force"])?;
			let added = plugin::install(source, args.has("--force"))?;
			if let Some(warning) = &added.warning {
				stencil_trace::errln!(
					"{}",
					stencil_i18n::tr!(
						"daemon.cli.warning",
						name = stencil_i18n::Arg::display(&name),
						warning = stencil_i18n::Arg::display(&warning),
					)
				);
			}
			if json {
				print_json(&added)?;
			} else {
				let commit = added
					.commit
					.as_deref()
					.map_or_default(|c| format!(" ({})", crate::short_commit(c)));
				out(&stencil_i18n::tr!(
					"daemon.cli.installed",
					id = stencil_i18n::Arg::display(&added.id),
					version = stencil_i18n::Arg::display(&added.version),
					commit = stencil_i18n::Arg::display(&commit),
					dir = stencil_i18n::Arg::display(&added.dir.display()),
				));
			}
			reloaded(&args.window(), json);
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["remove", id]) => {
			args.allow(&[])?;
			let dir = plugin::remove(id)?;
			if json {
				print_json(&serde_json::json!({ "removed": dir }))?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.removed",
					id = stencil_i18n::Arg::display(&id),
					dir = stencil_i18n::Arg::display(&dir.display()),
				));
			}
			reloaded(&args.window(), json);
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["link", dir]) => {
			args.allow(&[])?;
			let added = plugin::link(dir)?;
			if json {
				print_json(&added)?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.linked",
					id = stencil_i18n::Arg::display(&added.id),
					version = stencil_i18n::Arg::display(&added.version),
					dir = stencil_i18n::Arg::display(&added.dir.display()),
				));
			}
			reloaded(&args.window(), json);
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["unlink", id]) => {
			args.allow(&[])?;
			let file = plugin::unlink(id)?;
			if json {
				print_json(&serde_json::json!({ "removed": file }))?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.unlinked",
					id = stencil_i18n::Arg::display(&id),
					file = stencil_i18n::Arg::display(&file.display()),
				));
			}
			reloaded(&args.window(), json);
			Ok(ExitCode::SUCCESS)
		},
		("plugin", ["types", dir]) => {
			args.allow(&[])?;
			let file = plugin::types(dir)?;
			if json {
				print_json(&serde_json::json!({ "file": file }))?;
			} else {
				out(&stencil_i18n::tr!(
					"daemon.cli.wrote",
					file = stencil_i18n::Arg::display(&file.display()),
				));
			}
			Ok(ExitCode::SUCCESS)
		},
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		("plugin", ["test", dir, scenarios @ ..]) => {
			args.allow(&["--out"])?;
			Ok(plugin::test(dir, scenarios, args.value("--out"))?)
		},
		_ => Err(Fail::Usage(if handles(name) {
			stencil_i18n::tr!(
				"daemon.cli.takes_other_arguments",
				name = stencil_i18n::Arg::display(&name),
			)
		} else {
			stencil_i18n::tr!("daemon.cli.no_command", name = stencil_i18n::Arg::display(&name))
		})),
	}
}

/// After a change to the plugins directory: reloads the daemon serving
/// `window` and says what came of it (to standard error under `--json`).
fn reloaded(window: &str, json: bool) {
	let note = plugin::apply(window);
	if json {
		if !note.is_empty() {
			stencil_trace::errln!("{note}");
		}
	} else {
		out(&note);
	}
}

/// What `--until` names: `exit`, `prompt` or `idle=MS`.
fn until(word: &str) -> Result<Until, Fail> {
	wire::until_named(word).ok_or_else(|| {
		Fail::Usage(stencil_i18n::tr!(
			"daemon.cli.until_exit_prompt_idle_ms",
			word = stencil_i18n::Arg::display(&word),
		))
	})
}

/// A mouse request's action, button, cell and modifiers.
type MouseArgs = (MouseAction, Option<MouseButton>, (u16, u16), Mods);

/// The pointer event `tern send BLOCK mouse ACTION COL ROW` describes: a
/// press or release of `--button` (default left), or a move holding it
/// (default none), with `--mods`.
fn mouse(args: &Args, action: &str, (col, row): (&str, &str)) -> Result<MouseArgs, Fail> {
	let action = wire::mouse_action_named(action).ok_or_else(|| {
		Fail::Usage(stencil_i18n::tr!(
			"daemon.cli.mouse_press_release_move",
			action = stencil_i18n::Arg::display(&action),
		))
	})?;
	let button = match args.value("--button") {
		None if action == MouseAction::Motion => None,
		None => Some(MouseButton::Left),
		Some(name) => Some(wire::mouse_button_named(name).ok_or_else(|| {
			Fail::Usage(stencil_i18n::tr!(
				"daemon.cli.no_mouse_button",
				name = stencil_i18n::Arg::display(&name),
			))
		})?),
	};
	let mods = args.value("--mods").unwrap_or_default();
	let mods = wire::parse_mods(mods).ok_or_else(|| {
		Fail::Usage(stencil_i18n::tr!(
			"daemon.cli.no_modifiers",
			mods = stencil_i18n::Arg::display(&mods),
		))
	})?;
	let cell = |s: &str| {
		s.parse::<u16>().map_err(|_| {
			Fail::Usage(stencil_i18n::tr!("daemon.cli.no_cell", s = stencil_i18n::Arg::display(&s),))
		})
	};
	Ok((action, button, (cell(col)?, cell(row)?), mods))
}

/// How long the session daemon's new image gets to answer once a restart
/// handed it over.
const RESTARTED: Duration = Duration::from_secs(10);

/// `tern restart`: has this machine's daemon restart Tern
/// ([`Client::restart`]) and says what restarted, or that no Tern runs.
fn restart(json: bool) -> Result<ExitCode, Fail> {
	let socket = script::socket().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("daemon.cli.no_directory_s_socket",).into_owned(),
		)
	})?;
	let (client, welcome) = match Client::connect_as(&socket, ClientKind::Cli, "") {
		Ok(connected) => connected,
		Err(error)
			if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
		{
			if json {
				print_json(&serde_json::json!({ "running": false }))?;
			} else {
				out(&stencil_i18n::tr!("daemon.cli.isn_running"));
			}
			return Ok(ExitCode::SUCCESS);
		},
		Err(error) => return Err(error.into()),
	};
	if welcome.version < wire::RESTART_LEVEL {
		return Err(Fail::Io(io::Error::new(
			io::ErrorKind::Unsupported,
			stencil_i18n::tr!("daemon.cli.session_predates_restart_run_restart_session",).into_owned(),
		)));
	}
	// An older daemon answers at once, with how many windows it told.
	let counts = welcome.version >= wire::RELAUNCHED_LEVEL;
	let Restarted { windows, failed, kept } = client.restart()?;
	if kept.is_none() {
		reconnect(&socket)?;
	}
	let told = windows.saturating_add(failed);
	if json {
		let (relaunched, failed) = if counts {
			(Some(windows), Some(failed))
		} else {
			(None, None)
		};
		print_json(&serde_json::json!({
			"running": true,
			"windows": told,
			"relaunched": relaunched,
			"failed": failed,
			"kept": kept,
		}))?;
		return Ok(ExitCode::SUCCESS);
	}
	let mut said = Vec::new();
	if told == 0 {
		said.push(stencil_i18n::tr!("daemon.cli.no_window_restart").into_owned());
	} else if !counts {
		said.push(stencil_i18n::tr!("daemon.cli.restart_pending", count = told));
	} else {
		if windows > 0 {
			said.push(stencil_i18n::tr!("daemon.cli.restart_done", count = windows));
		}
		if failed > 0 {
			said.push(stencil_i18n::tr!("daemon.cli.restart_unresponsive", count = failed));
		}
	}
	said.push(match kept {
		None => stencil_i18n::tr!("daemon.cli.session_runs_build_installed_now_every").into_owned(),
		Some(why) => {
			stencil_i18n::tr!("daemon.cli.session_kept_build", why = stencil_i18n::Arg::display(&why),)
		},
	});
	out(&said.join("; "));
	Ok(ExitCode::SUCCESS)
}

/// `tern record [DIR]` (`stop`: `tern record stop`): starts (or stops) the
/// recording of the window `--window` names, else the window showing the
/// pane it runs in, through the daemon's control relay
/// ([`crate::record`]), and says where it goes.
fn record(args: &Args, dir: Option<&Path>, stop: bool) -> Result<ExitCode, Fail> {
	let socket = script::socket().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("daemon.cli.no_directory_s_socket",).into_owned(),
		)
	})?;
	let key = args
		.value("--window")
		.map_or_else(script::window, str::to_owned);
	let (client, welcome) = Client::connect_as(&socket, ClientKind::Cli, &key)?;
	if welcome.version < wire::CONTROL_LEVEL {
		return Err(Fail::Io(io::Error::new(
			io::ErrorKind::Unsupported,
			stencil_i18n::tr!("daemon.cli.session_predates_record_run_restart_session",).into_owned(),
		)));
	}
	// Each answer is the control protocol's JSON: `ok`, else its `error`.
	let ask = |line: &str| -> Result<serde_json::Value, Fail> {
		Ok(script::answered(&client.control(line, None)?)?)
	};
	let recording =
		|state: &serde_json::Value| state["recording"]["dir"].as_str().map(str::to_owned);
	if stop {
		let dir = recording(&ask("state")?);
		ask("session-record stop")?;
		let dir = dir.unwrap_or_default();
		if args.has("--json") {
			print_json(&serde_json::json!({ "dir": dir }))?;
		} else {
			out(&stencil_i18n::tr!(
				"daemon.cli.recorded_into",
				dir = stencil_i18n::Arg::display(&dir),
			));
		}
		return Ok(ExitCode::SUCCESS);
	}
	let line = match dir {
		Some(dir) => format!(
			"session-record start {}",
			std::fmt::from_fn(|f| stencil_window::grammar::word(f, &dir.to_string_lossy()))
		),
		None => String::from("session-record start"),
	};
	ask(&line)?;
	let dir = recording(&ask("state")?).unwrap_or_default();
	if args.has("--json") {
		print_json(&serde_json::json!({ "dir": dir }))?;
	} else {
		out(&stencil_i18n::tr!(
			"daemon.cli.recording_into_record_stop_ends",
			dir = stencil_i18n::Arg::display(&dir),
		));
	}
	Ok(ExitCode::SUCCESS)
}

/// How long `tern reopen` waits for the daemon to say which windows it
/// keeps.
const SUMMARY_WAIT: Duration = Duration::from_secs(10);

/// `tern reopen [KEY]...`: has a window on this machine open the windows
/// of keys `keys` again, in place, their sessions as the daemon keeps them
/// while no window shows them (every window kept so when `keys` names
/// none), as the tray's Reopen Window does ([`wire::Show::Window`]); a key
/// a window shows already brings that window forward. A key the daemon
/// keeps nothing for fails, naming the keys it has. With no window to ask,
/// starts Tern ([`launched`]) and sends the requested keys to it.
fn reopen(keys: Vec<String>, json: bool) -> Result<ExitCode, Fail> {
	let socket = script::socket().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("daemon.cli.no_directory_s_socket",).into_owned(),
		)
	})?;
	let (client, welcome) = match Client::connect_as(&socket, ClientKind::Cli, "") {
		Ok(connected) => connected,
		Err(error)
			if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
		{
			return Err(Fail::Io(io::Error::new(
				io::ErrorKind::NotFound,
				stencil_i18n::tr!("daemon.cli.isn_running_session_keeps_no_window",).into_owned(),
			)));
		},
		Err(error) => return Err(error.into()),
	};
	if welcome.version < wire::TRAY_LEVEL {
		return Err(Fail::Io(io::Error::new(
			io::ErrorKind::Unsupported,
			stencil_i18n::tr!("daemon.cli.session_predates_reopen_run_restart_session",).into_owned(),
		)));
	}
	let summary = client
		.attend()
		.and_then(|feed| feed.recv_timeout(SUMMARY_WAIT))
		.ok_or_else(|| {
			io::Error::new(
				io::ErrorKind::TimedOut,
				stencil_i18n::tr!("daemon.cli.session_did_say_which_windows_keeps",).into_owned(),
			)
		})?;
	let held = |key: &String| summary.kept.contains(key) || summary.attached.contains(key);
	let mut wanted = if keys.is_empty() {
		summary.kept.clone()
	} else {
		keys
	};
	// Each window once: asked twice, one key would open two windows.
	wanted.sort_unstable();
	wanted.dedup();
	if let Some(unknown) = wanted.iter().find(|&key| !held(key)) {
		let mut known: Vec<String> = summary
			.kept
			.iter()
			.chain(&summary.attached)
			.map(|key| format!("{key:?}"))
			.collect();
		known.sort_unstable();
		known.dedup();
		return Err(Fail::Io(io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!(
				"daemon.cli.no_window_key_session_keeps_windows",
				unknown = format!("{:?}", unknown),
				known = stencil_i18n::Arg::display(&known.join(", ")),
			),
		)));
	}
	let mut started = false;
	for key in &wanted {
		let show = |daemon: &Client| {
			daemon
				.show(wire::Show::Window(key.clone()))
				.map_err(io::Error::other)
		};
		if !show(&client)? {
			if started {
				return Err(
					io::Error::other(
						stencil_i18n::tr!("daemon.cli.window_closed_before_reopen_requested_windows",)
							.into_owned(),
					)
					.into(),
				);
			}
			let _ = launched(&socket, show)?;
			started = true;
		}
	}
	if json {
		print_json(&serde_json::json!({ "reopened": wanted, "started": started }))?;
		return Ok(ExitCode::SUCCESS);
	}
	let names: Vec<String> = wanted
		.iter()
		.map(|key| {
			if key.is_empty() {
				stencil_i18n::tr!("daemon.cli.window_1").into_owned()
			} else {
				stencil_i18n::tr!("daemon.cli.window_2", key = stencil_i18n::Arg::display(&key))
			}
		})
		.collect();
	if names.is_empty() {
		out(&stencil_i18n::tr!("daemon.cli.every_window_whose_sessions_keeps_open"));
	} else if started {
		out(&stencil_i18n::tr!(
			"daemon.cli.started_which_reopens",
			names = stencil_i18n::Arg::display(&names.join(", ")),
		));
	} else {
		out(&stencil_i18n::tr!(
			"daemon.cli.reopening",
			names = stencil_i18n::Arg::display(&names.join(", ")),
		));
	}
	Ok(ExitCode::SUCCESS)
}

/// `tern quick`: has a window on this machine show the quick terminal, or
/// hide it while it has focus ([`wire::Show::Quick`]). With none to ask,
/// starts Tern ([`crate::tray::launch`]) and asks its window once one
/// attaches (within [`crate::tray::LAUNCH_WAIT`]).
fn quick() -> Result<ExitCode, Fail> {
	let socket = script::socket().ok_or_else(|| {
		io::Error::new(
			io::ErrorKind::NotFound,
			stencil_i18n::tr!("daemon.cli.no_directory_s_socket",).into_owned(),
		)
	})?;
	let asked = |client: &Client| client.show(wire::Show::Quick).map_err(io::Error::other);
	match Client::connect_as(&socket, ClientKind::Cli, "") {
		Ok((client, welcome)) => {
			if welcome.version < wire::QUICK_LEVEL {
				return Err(Fail::Io(io::Error::new(
					io::ErrorKind::Unsupported,
					stencil_i18n::tr!("daemon.cli.session_predates_quick_run_restart_session",)
						.into_owned(),
				)));
			}
			if asked(&client)? {
				return Ok(ExitCode::SUCCESS);
			}
		},
		Err(error)
			if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {},
		Err(error) => return Err(error.into()),
	}
	launched(&socket, asked)
}

/// Starts Tern for `tern quick` and asks (`asked`) the window that
/// attaches to the daemon on `socket` (the daemon too, when it was not
/// running).
///
/// # Errors
/// When Tern cannot start, or no window attaches in time.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn launched(socket: &Path, asked: impl Fn(&Client) -> io::Result<bool>) -> Result<ExitCode, Fail> {
	crate::tray::launch().map_err(io::Error::other)?;
	let deadline = Instant::now() + crate::tray::LAUNCH_WAIT;
	let mut client = None;
	while Instant::now() < deadline {
		if client.is_none() {
			client = Client::connect_as(socket, ClientKind::Cli, "")
				.ok()
				.map(|(client, _)| client);
		}
		if let Some(client) = &client
			&& asked(client)?
		{
			return Ok(ExitCode::SUCCESS);
		}
		std::thread::sleep(Duration::from_millis(50));
	}
	Err(Fail::Io(io::Error::new(
		io::ErrorKind::TimedOut,
		stencil_i18n::tr!("daemon.cli.no_window_attached_time",).into_owned(),
	)))
}

/// Without a tray's launcher, `tern quick` with no window to ask only
/// says so.
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn launched(
	_socket: &Path,
	_asked: impl Fn(&Client) -> io::Result<bool>,
) -> Result<ExitCode, Fail> {
	Err(Fail::Io(io::Error::new(
		io::ErrorKind::NotFound,
		stencil_i18n::tr!("daemon.cli.isn_running",).into_owned(),
	)))
}

/// `tern daemon stop`: stops the session daemon on `socket` for its user
/// ([`stop_daemon`]); a failure, or why the daemon refused, goes to
/// standard error as any command's here does ([`finish`]).
pub(super) fn stop(socket: &Path) -> ExitCode {
	finish("daemon stop", stop_daemon(socket))
}

/// Has the session daemon on `socket` stop for its user
/// ([`Client::shutdown`], confirmed: typing the command is the
/// confirmation), says what stops with it and waits for it to be gone
/// ([`Client::await_stop`]); with none running there it only says so.
///
/// # Errors
/// When the daemon refuses (its reason), cannot be asked, or is still
/// there after the wait.
fn stop_daemon(socket: &Path) -> Result<ExitCode, Fail> {
	let client = match Client::connect_as(socket, ClientKind::Cli, "") {
		Ok((client, _)) => client,
		Err(error)
			if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
		{
			out(&stencil_i18n::tr!("daemon.cli.no_session_running"));
			return Ok(ExitCode::SUCCESS);
		},
		Err(error) => return Err(error.into()),
	};
	match client.shutdown(true).map_err(io::Error::other)? {
		wire::Stop::Stopping { programs, working } => out(&stops(programs, working)),
		// A confirmed request is never asked to confirm.
		wire::Stop::Confirm { .. } => {
			return Err(
				io::Error::other(
					stencil_i18n::tr!("daemon.cli.session_asked_again_whether_stop",).into_owned(),
				)
				.into(),
			);
		},
		wire::Stop::Refused { reason } => return Err(io::Error::other(reason).into()),
	}
	client.await_stop(socket).map_err(io::Error::other)?;
	Ok(ExitCode::SUCCESS)
}

/// What stopping a daemon with `running` programs, `working` of them
/// agents mid-turn, ends: the line `tern daemon stop` prints.
fn stops(running: u32, working: u32) -> String {
	match (running, working) {
		(0, _) => stencil_i18n::tr!("daemon.cli.stops_session_no_program_running").into_owned(),
		(_, 0) => stencil_i18n::tr!("daemon.cli.stop_programs", running = running),
		_ => stencil_i18n::tr!(
			"daemon.cli.stop_programs_and_agents",
			running = running,
			working = working,
		),
	}
}

/// Waits, up to [`RESTARTED`], for the daemon's new image on `socket` to
/// answer.
///
/// # Errors
/// When it never does.
fn reconnect(socket: &Path) -> io::Result<()> {
	let deadline = Instant::now() + RESTARTED;
	loop {
		match Client::connect_as(socket, ClientKind::Cli, "") {
			Ok(_) => return Ok(()),
			Err(error) if Instant::now() >= deadline => {
				let why = stencil_i18n::tr!(
					"daemon.cli.session_did_come_back",
					error = stencil_i18n::Arg::display(&error),
				);
				return Err(io::Error::new(error.kind(), why));
			},
			Err(_) => std::thread::sleep(Duration::from_millis(20)),
		}
	}
}

/// Writes `text` to standard output (a reader that went away is fine).
fn out(text: &str) {
	let mut stdout = io::stdout().lock();
	let newline = if text.is_empty() || text.ends_with('\n') {
		""
	} else {
		"\n"
	};
	let _ = write!(stdout, "{text}{newline}").and_then(|()| stdout.flush());
}

/// The file or folder `word` names (relative to `cwd`) for `tern
/// download`: absolute, and whether a folder.
fn remote(cwd: &Path, word: &str) -> Result<open::Remote, Fail> {
	let path = cwd.join(word);
	let path = dunce::canonicalize(&path)
		.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
	Ok(open::Remote { dir: path.is_dir(), path: path.to_string_lossy().into_owned() })
}

/// What a transfer put where: a path a line, or them as JSON.
fn transferred(paths: &[String], json: bool) -> Result<ExitCode, Fail> {
	if json {
		print_json(&paths)?;
	} else {
		out(&paths.join("\n"));
	}
	Ok(ExitCode::SUCCESS)
}

/// Prints `value` as JSON.
fn print_json(value: &impl Serialize) -> Result<(), Fail> {
	out(&serde_json::to_string_pretty(value).map_err(io::Error::other)?);
	Ok(())
}

/// What a new session, tab or split made: the new block's id, or all of
/// it as JSON.
fn print_created(created: Created, json: bool) -> Result<(), Fail> {
	if json {
		print_json(&created)
	} else {
		out(&created.block.to_string());
		Ok(())
	}
}

/// A command that changed `what` (`block`, `session`) `id`: nothing to
/// say, or which one as JSON.
fn done(json: bool, what: &str, id: u64) -> Result<(), Fail> {
	if json {
		print_json(&serde_json::json!({ what: id }))
	} else {
		Ok(())
	}
}

/// `path` with the home directory as `~`.
fn tilde(path: &str) -> String {
	let home = crate::session::home_dir();
	let home = home.to_string_lossy();
	match path.strip_prefix(&*home) {
		Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
			format!("~{rest}")
		},
		_ => path.to_owned(),
	}
}

/// One block's line: id, label, directory, size, state; with `detail` its
/// program too.
fn block_line(block: &Block, detail: bool) -> String {
	let mut line = format!("    {:>4}  {}  {}", block.id, block.label(), tilde(&block.cwd));
	if detail && !block.program.is_empty() {
		let mut argv = vec![block.program.clone()];
		argv.extend(block.args.iter().cloned());
		line.push_str("  $ ");
		line.push_str(&crate::browse::command_line(&argv).unwrap_or_default());
	}
	if block.cols > 0 {
		write!(line, "  {}×{}", block.cols, block.rows).ok();
	}
	if let Some(pip) = &block.pip {
		write!(
			line,
			"{}",
			stencil_i18n::tr!(
				"daemon.cli.pip",
				corner = stencil_i18n::Arg::display(&pip.corner),
				owner = stencil_i18n::Arg::display(&pip.owner),
			)
		)
		.ok();
		if let Some(side) = pip.stashed {
			write!(
				line,
				"{}",
				stencil_i18n::tr!("daemon.cli.stashed", side = stencil_i18n::Arg::display(&side),)
			)
			.ok();
		}
	}
	if block.focused {
		line.push_str(&stencil_i18n::tr!("daemon.cli.focused"));
	}
	if let Some(status) = block.exited {
		write!(
			line,
			"{}",
			stencil_i18n::tr!("daemon.cli.exited", status = stencil_i18n::Arg::display(&status),)
		)
		.ok();
	}
	if block.keep_open {
		line.push_str(&stencil_i18n::tr!("daemon.cli.keep_open"));
	}
	// Named as `tern hibernate` and `tern keep-awake` name them.
	if block.hibernated {
		line.push_str(&stencil_i18n::tr!("daemon.cli.hibernated"));
	}
	if block.keep_awake {
		line.push_str(&stencil_i18n::tr!("daemon.cli.keep_awake"));
	}
	if block.end_on_success {
		line.push_str(&stencil_i18n::tr!("daemon.cli.end_success"));
	}
	if !block.live
		&& block.browser.is_none()
		&& block.file.is_none()
		&& !block.procs
		&& block.git.is_none()
		&& block.sqlite.is_none()
		&& block.notebook.is_none()
		&& block.board.is_none()
		&& block.screen.is_none()
		&& block.profile.is_none()
		&& !block.chooser
		&& !block.workplane
	{
		line.push_str(&stencil_i18n::tr!("daemon.cli.gone"));
	}
	line
}

/// The sessions, tabs and blocks, indented; `(shown)` marks the session and
/// tab the last window to publish showed.
fn tree_text(tree: &Tree, detail: bool) -> String {
	let mut lines = Vec::new();
	for session in &tree.sessions {
		let shown = if session.shown {
			stencil_i18n::tr!("daemon.cli.shown",)
		} else {
			std::borrow::Cow::Borrowed("")
		};
		lines.push(format!("{}{shown}", session.name));
		for tab in &session.tabs {
			let name = tab.name.as_ref().map_or_default(|n| format!(" \"{n}\""));
			let shown = if tab.shown {
				stencil_i18n::tr!("daemon.cli.shown",)
			} else {
				std::borrow::Cow::Borrowed("")
			};
			let zoomed = if tab.zoomed {
				stencil_i18n::tr!("daemon.cli.zoomed",)
			} else {
				std::borrow::Cow::Borrowed("")
			};
			lines.push(stencil_i18n::tr!(
				"daemon.cli.tab",
				number = stencil_i18n::Arg::display(&tab.number),
				name = stencil_i18n::Arg::display(&name),
				shown = stencil_i18n::Arg::display(&shown),
				zoomed = stencil_i18n::Arg::display(&zoomed),
			));
			lines.extend(tab.blocks.iter().map(|b| block_line(b, detail)));
		}
		if !session.parked.is_empty() {
			lines.push(stencil_i18n::tr!("daemon.cli.parked").into_owned());
			lines.extend(session.parked.iter().map(|b| block_line(b, detail)));
		}
	}
	if !tree.detached.is_empty() {
		lines.push(stencil_i18n::tr!("daemon.cli.no_tab").into_owned());
		lines.extend(tree.detached.iter().map(|b| block_line(b, detail)));
	}
	if lines.is_empty() {
		lines.push(stencil_i18n::tr!("daemon.cli.no_sessions").into_owned());
	}
	lines.join("\n")
}

/// The tree with every block's program, then every client.
fn inspection_text(inspection: &Inspection) -> String {
	let now = SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or_default(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
	let mut text = tree_text(&inspection.tree, true);
	text.push_str(&stencil_i18n::tr!("daemon.cli.clients"));
	for client in &inspection.clients {
		let kind = match client.kind {
			ClientKind::Window => stencil_i18n::tr!("daemon.cli.window"),
			ClientKind::Cli => stencil_i18n::tr!("daemon.cli.script"),
			ClientKind::Remote => stencil_i18n::tr!("daemon.cli.message"),
			ClientKind::Tray => stencil_i18n::tr!("daemon.cli.tray"),
		};
		let secs = now.saturating_sub(client.since) / 1000;
		let age = match secs {
			0..60 => stencil_i18n::tr!("daemon.cli.s", secs = stencil_i18n::Arg::display(&secs)),
			60..3600 => stencil_i18n::tr!(
				"daemon.cli.ms",
				value_1 = stencil_i18n::Arg::display(&(secs / 60)),
				value_2 = stencil_i18n::Arg::display(&(secs % 60)),
			),
			_ => stencil_i18n::tr!(
				"daemon.cli.hm",
				value_1 = stencil_i18n::Arg::display(&(secs / 3600)),
				value_2 = stencil_i18n::Arg::display(&(secs / 60 % 60)),
			),
		};
		// The window key, as `--window` takes it.
		let key = client
			.window
			.as_deref()
			.map_or_default(|k| format!(" {}", script::spell_window(k)));
		write!(
			text,
			"{}",
			stencil_i18n::tr!(
				"daemon.cli.message_4",
				conn = format!("{:>4}", client.conn),
				kind = stencil_i18n::Arg::display(&kind),
				key = stencil_i18n::Arg::display(&key),
				identity = stencil_i18n::Arg::display(&client.identity),
				age = stencil_i18n::Arg::display(&age),
			)
		)
		.ok();
	}
	text
}

/// A block's program and the job in front of it, a line each.
fn process_text(process: &ProcessInfo) -> String {
	let line = |label: &str, p: Option<&wire::Proc>| {
		p.map_or_else(
			|| stencil_i18n::tr!("daemon.cli.none", label = stencil_i18n::Arg::display(&label)),
			|p| {
				let argv = if p.argv.is_empty() {
					p.name.clone()
				} else {
					p.argv.join(" ")
				};
				let cwd = p
					.cwd
					.as_deref()
					.map_or_default(|c| format!("  {}", tilde(c)));
				format!("{label}  {:>6}  {argv}{cwd}", p.pid)
			},
		)
	};
	format!(
		"{}\n{}",
		line(&stencil_i18n::tr!("daemon.cli.program"), process.child.as_ref()),
		line(&stencil_i18n::tr!("daemon.cli.front"), process.foreground.as_ref())
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `words` as owned strings.
	fn strings(words: &[&str]) -> Vec<String> {
		words.iter().map(|w| (*w).to_owned()).collect()
	}
	#[test]
	fn usage_shows_only_the_command() {
		for name in COMMANDS {
			assert!(SYNTAX.iter().any(|(n, _)| *n == name), "{name} has no syntax");
		}
		let send = usage("send");
		assert!(send.contains("tern send BLOCK keys") && send.contains("tern send BLOCK mouse"));
		assert!(!send.contains("tern split") && !send.contains("LAUNCH is"));
		assert!(usage("split").contains("LAUNCH is"));
		assert!(usage("nope").starts_with("tern COMMAND, a COMMAND of ls, inspect"));
	}

	#[test]
	fn i18n_browser_help_preserves_protocol_examples() {
		let browser = usage("browser");
		assert!(browser.contains(r#"{"error": {"kind", "message"}}"#));
		assert!(!browser.contains("{{"));
	}

	#[test]
	fn db_takes_repeated_sql_and_csv_files_in_order() {
		let args = Args::parse(strings(&[
			"app.db",
			"--sql",
			"a.sql",
			"--table",
			"t",
			"--sql=b.sql",
			"--import-csv",
			"x.csv",
			"--read-only",
		]))
		.expect("parse");
		assert_eq!(args.words, ["app.db"]);
		assert_eq!(args.values("--sql").collect::<Vec<_>>(), ["a.sql", "b.sql"]);
		assert_eq!(args.values("--import-csv").collect::<Vec<_>>(), ["x.csv"]);
		assert_eq!(args.value("--table"), Some("t"));
		assert!(args.has("--read-only"));
	}

	#[test]
	fn flags_values_and_the_command_after_the_separator_are_told_apart() {
		let args = Args::parse(strings(&[
			"shell",
			"right",
			"--cwd",
			"/tmp",
			"--keep-open",
			"--json",
			"--",
			"make",
			"--cwd",
			"it's",
		]))
		.expect("parses");
		assert_eq!(args.words, ["shell", "right"]);
		assert_eq!(args.value("--cwd"), Some("/tmp"));
		assert!(args.has("--keep-open") && args.has("--json"));
		let launch = args.launch(false);
		let (_, argv, _) = launch.resolve(String::from("/bin/sh"), &args.command);
		assert_eq!(argv, ["-c", r"make --cwd 'it'\''s'"]);
		assert!(launch.keep_open);
		assert!(Args::parse(strings(&["x", "--until"])).is_err(), "a valued flag needs its value");
		assert!(args.allow(&["--cwd"]).is_err(), "--keep-open is not allowed there");
	}

	#[test]
	fn cmd_launch_preserves_the_program_and_arguments_without_a_shell() {
		for words in [
			&["cmd.exe", "/c", "echo hi"][..],
			&["python", "argvprobe.py", "a b", r#"c "d" e"#, "k&l"],
			&[r"C:\Program Files\tool.exe", r"C:\tools\x.py", r"C:\a b\", "", "%PATH%", "--"],
		] {
			let args =
				Args::parse(strings(&["tab", "--"]).into_iter().chain(strings(words))).expect("parses");
			let (program, argv, command) = args
				.launch(true)
				.resolve(String::from(r"C:\Windows\System32\CMD.EXE"), &args.command);
			assert_eq!(program, words[0]);
			assert_eq!(argv, &words[1..]);
			assert_eq!(command, None, "no shell text to reinterpret on restart");
		}
	}

	#[test]
	fn cmd_launch_reaches_the_terminal() {
		#[cfg(windows)]
		let (words, expected) = (strings(&["--", "cmd.exe", "/c", "echo hi"]), "hi");
		#[cfg(unix)]
		let (words, expected) = (
			strings(&[
				"--",
				"/bin/sh",
				"-c",
				r#"printf '[%s]' "$@""#,
				"probe",
				"a b",
				r#"c "d" e"#,
				"k&l",
				r"C:\tools\x.py",
				"",
			]),
			r#"[a b][c "d" e][k&l][C:\tools\x.py][]"#,
		);
		let args = Args::parse(words).expect("parses");
		let (program, argv, _) = args
			.launch(false)
			.resolve(String::from("cmd.exe"), &args.command);
		let argv: Vec<_> = argv.iter().map(String::as_str).collect();
		let mut term = stencil_term::Terminal::spawn_command(
			&program,
			&argv,
			&std::env::temp_dir(),
			80,
			8,
			stencil_thread::Wake::Noop,
		)
		.expect("spawn");
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			term.pump();
			let output = term
				.screen()
				.capture(CaptureFormat::Text, stencil_term::Capture::default());
			if output.trim() == expected && term.exit_status() == Some(0) {
				break;
			}
			assert!(Instant::now() < deadline, "unexpected output: {output:?}");
			std::thread::sleep(Duration::from_millis(10));
		}
	}

	#[test]
	fn launch_keeps_shell_commands_and_other_shells() {
		let resolve = |shell: &str, words: &[&str]| {
			let args =
				Args::parse(strings(&["--"]).into_iter().chain(strings(words))).expect("parses");
			args.launch(false).resolve(shell.to_owned(), &args.command)
		};
		let (program, argv, command) = resolve("cmd", &["echo hello & echo world"]);
		assert_eq!(program, "cmd");
		assert_eq!(argv, ["/c", "echo hello & echo world"]);
		assert_eq!(command.as_deref(), Some("echo hello & echo world"));
		assert_eq!(resolve("cmd", &[]), (String::from("cmd"), Vec::new(), None));
		let (program, argv, _) = resolve("cmd.exe", &["echo", "hello"]);
		assert_eq!(program, "cmd.exe");
		assert_eq!(argv, ["/c", "echo hello"]);
		let (program, argv, _) = resolve("pwsh.exe", &[r"C:\a b\x.exe", "it's"]);
		assert_eq!(program, "pwsh.exe");
		assert_eq!(argv, ["-c", r"& 'C:\a b\x.exe' 'it''s'"]);
	}
}

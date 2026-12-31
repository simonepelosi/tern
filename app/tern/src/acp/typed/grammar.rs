//! What a built-in agent's CLI typed with its arguments asks of Tern's chat
//! ([`chat`]).
//!
//! Each CLI's table lists every flag it documents that doesn't need its own
//! interface: those the chat honors (the session to open, a first prompt,
//! the model, effort and mode, directories), those its agent gets as typed
//! ([`Does::Agent`]: Antigravity's and Copilot's ACP servers take their
//! own flags, Claude Code its CLI's through `_meta.claudeCode.options`,
//! Codex config overrides through `CODEX_CONFIG`), and those only the CLI's
//! own screen shows. Anything else (print modes, subcommands, background,
//! cloud and worktree sessions, flags of a newer version) runs the CLI.

use std::{iter::Peekable, path::PathBuf, slice::Iter};

use serde_json::{Map, Value, json};
use tern_acpchat::{Forward, Start};

use self::{Does::*, Takes::*};
use crate::acp::Chat;

/// What the chat opens with for agent CLI `cli` typed with `args`; `None`
/// when they ask for something only the CLI itself does.
pub(super) fn chat(cli: &str, args: &[String]) -> Option<Chat> {
	match cli {
		"claude" => read::<Claude>(args),
		"codex" => read::<Codex>(args),
		"copilot" => read::<Copilot>(args),
		"agy" => read::<Agy>(args),
		"vibe" => read::<Vibe>(args),
		"opencode" => read::<OpenCode>(args),
		"pi" => read::<Pi>(args),
		_ => None,
	}
}

/// How a CLI's parser spells options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
	/// Clap's and commander's: `--long`, `-s`, `--long=VALUE`.
	Gnu,
	/// Go's `flag` package: one dash or two, `-name=VALUE`, a switch turned
	/// off with `-name=false`.
	Go,
}

/// How many arguments a flag takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Takes {
	/// None (`--verbose`).
	Nothing,
	/// One (`--model opus`, `--model=opus`).
	One,
	/// One when the next argument isn't an option (`--resume [ID]`).
	Maybe,
	/// One, then every argument up to the next option (`--add-dir A B`).
	Many,
}

/// What the chat makes of a flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
	/// Opens the newest session.
	Continue,
	/// Opens a session ([`resume`]).
	Resume,
	/// Sends a first prompt.
	Prompt,
	/// Selects a model.
	Model,
	/// Selects a reasoning effort.
	Effort,
	/// Selects a mode.
	Mode,
	/// Adds directories to the session.
	AddDir,
	/// Runs the session in another directory.
	Cwd,
	/// Goes to the agent ([`Grammar::agent`]).
	Agent,
	/// Goes to the agent as [`Does::Agent`] does, and lets it act without
	/// asking, outside its sandbox or with the user's credentials.
	Grant,
	/// Means something particular to the CLI ([`Grammar::own`]).
	Own,
	/// Nothing: only the CLI's own screen shows it, or the chat does it
	/// anyway.
	Ignore,
}

/// One flag of an agent CLI.
#[derive(Debug)]
struct Flag {
	/// Its names, the long one first (`--model`, `-m`).
	names: &'static [&'static str],
	/// What it takes.
	takes: Takes,
	/// What the chat makes of it.
	does:  Does,
}

impl Flag {
	/// Its long name.
	const fn name(&self) -> &'static str {
		self.names[0]
	}
}

/// A table row.
const fn flag(names: &'static [&'static str], takes: Takes, does: Does) -> Flag {
	Flag { names, takes, does }
}

/// The arguments still to read.
type Args<'a> = Peekable<Iter<'a, String>>;

/// One CLI's reading of its arguments; every method's `None` runs the CLI.
trait Grammar: Default {
	/// How its parser spells options.
	const STYLE: Style;
	/// Its flags that don't need its own interface.
	const FLAGS: &'static [Flag];

	/// A [`Does::Agent`] or [`Does::Grant`] flag with its values, put in
	/// `chat.forward`.
	fn agent(&mut self, _chat: &mut Chat, _flag: &'static Flag, _values: Vec<String>) -> Option<()> {
		None
	}

	/// A [`Does::Own`] flag with its values.
	fn own(&mut self, _chat: &mut Chat, _flag: &'static Flag, _values: Vec<String>) -> Option<()> {
		None
	}

	/// A positional argument.
	fn word(&mut self, _chat: &mut Chat, _word: &str) -> Option<()> {
		None
	}

	/// The chat, once every argument is read.
	fn finish(self, chat: Chat) -> Option<Chat> {
		Some(chat)
	}
}

/// `args` read by grammar `G`.
fn read<G: Grammar>(args: &[String]) -> Option<Chat> {
	let mut grammar = G::default();
	let mut chat = Chat::default();
	let mut args = args.iter().peekable();
	while let Some(arg) = args.next() {
		if arg == "--" {
			for word in args.by_ref() {
				grammar.word(&mut chat, word)?;
			}
			break;
		}
		match parse(G::STYLE, G::FLAGS, arg, &mut args)? {
			Read::Word => grammar.word(&mut chat, arg)?,
			Read::Off => {},
			Read::Flag(flag, values) => match flag.does {
				Ignore => {},
				Agent | Grant => grammar.agent(&mut chat, flag, values)?,
				Own => grammar.own(&mut chat, flag, values)?,
				does => honor(&mut chat, does, values)?,
			},
		}
	}
	grammar.finish(chat)
}

/// One argument as its CLI's parser reads it.
enum Read {
	/// A positional argument.
	Word,
	/// A switch turned off (`-sandbox=false`): nothing.
	Off,
	/// A flag of the table and its values.
	Flag(&'static Flag, Vec<String>),
}

/// `arg` read in `style` against `flags`, taking its values from `rest`;
/// `None` for a flag not in them or one missing its value.
fn parse(style: Style, flags: &'static [Flag], arg: &str, rest: &mut Args<'_>) -> Option<Read> {
	if arg.len() < 2 || !arg.starts_with('-') {
		return Some(Read::Word);
	}
	let (name, inline) = match arg.split_once('=') {
		Some((name, value)) if style == Style::Go || name.starts_with("--") => (name, Some(value)),
		_ => (arg, None),
	};
	let flag = flags.iter().find(|flag| match style {
		Style::Gnu => flag.names.contains(&name),
		Style::Go => {
			let bare = name.trim_start_matches('-');
			flag
				.names
				.iter()
				.any(|known| known.trim_start_matches('-') == bare)
		},
	})?;
	let values = match (flag.takes, inline) {
		(Nothing, None) => Vec::new(),
		(Nothing, Some(value)) if style == Style::Go => {
			if !go_bool(value)? {
				return Some(Read::Off);
			}
			Vec::new()
		},
		(Nothing, Some(_)) => return None,
		(_, Some(value)) => vec![value.to_owned()],
		(One, None) => vec![rest.next()?.clone()],
		(Maybe, None) => rest
			.next_if(|next| !next.is_empty() && !next.starts_with('-'))
			.cloned()
			.into_iter()
			.collect(),
		(Many, None) => {
			let mut values = vec![rest.next()?.clone()];
			while let Some(value) = rest.next_if(|next| !(next.len() > 1 && next.starts_with('-'))) {
				values.push(value.clone());
			}
			values
		},
	};
	Some(Read::Flag(flag, values))
}

/// A boolean as Go's `strconv.ParseBool` reads it.
fn go_bool(text: &str) -> Option<bool> {
	match text {
		"1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
		"0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
		_ => None,
	}
}

/// Applies a flag every CLI means the same by: a session, a prompt, a
/// model, effort or mode, directories.
fn honor(chat: &mut Chat, does: Does, values: Vec<String>) -> Option<()> {
	// Each is a word, a name or a path: none is empty.
	if values.iter().any(String::is_empty) {
		return None;
	}
	let first = values.first().cloned();
	match does {
		Continue => set_start(chat, Start::Continue)?,
		Resume => set_start(chat, resume(first))?,
		Prompt if chat.prompt.is_some() => return None,
		Prompt => chat.prompt = first,
		Model => chat.model = first,
		Effort => chat.effort = first,
		Mode => chat.mode = first,
		AddDir => chat.add_dirs.extend(values.into_iter().map(PathBuf::from)),
		Cwd => chat.cwd = first.map(PathBuf::from),
		Agent | Grant | Own | Ignore => return None,
	}
	Some(())
}

/// Sets `chat`'s start; `None` when an earlier argument set one.
fn set_start(chat: &mut Chat, start: Start) -> Option<()> {
	(chat.start == Start::New).then(|| chat.start = start)
}

/// The session `--resume [VALUE]` opens: the picker without a value, the
/// session a session id names, else the picker searching for the name.
fn resume(value: Option<String>) -> Start {
	match value {
		None => Start::Pick(None),
		Some(id) if is_uuid(&id) => Start::Resume(id),
		Some(name) => Start::Pick(Some(name)),
	}
}

/// Whether `text` is a UUID, as every built-in agent's session ids are.
fn is_uuid(text: &str) -> bool {
	text.len() == 36
		&& text.char_indices().all(|(at, c)| match at {
			8 | 13 | 18 | 23 => c == '-',
			_ => c.is_ascii_hexdigit(),
		})
}

/// `flag` with `values` as an ACP server's own arguments, spelled for
/// `style`.
fn server_args(style: Style, flag: &Flag, values: Vec<String>, args: &mut Vec<String>) {
	match style {
		Style::Go if values.is_empty() => args.push(flag.name().to_owned()),
		// A Go flag's value can't be taken for an option this way.
		Style::Go => args.extend(
			values
				.iter()
				.map(|value| format!("{}={value}", flag.name())),
		),
		Style::Gnu => {
			args.push(flag.name().to_owned());
			args.extend(values);
		},
	}
}

/// Claude Code's subcommands: a first positional naming one isn't a prompt.
const CLAUDE_COMMANDS: &[&str] = &[
	"agents",
	"attach",
	"auth",
	"auto-mode",
	"config",
	"doctor",
	"gateway",
	"import",
	"install",
	"kill",
	"login",
	"logout",
	"logs",
	"mcp",
	"migrate-installer",
	"plugin",
	"plugins",
	"purge",
	"respawn",
	"rm",
	"setup-token",
	"stop",
	"ultrareview",
	"update",
	"upgrade",
];

/// `claude`: the session (`-c`, `-r [ID|NAME]`, forked with
/// `--fork-session`), one prompt, `--model`, `--effort`,
/// `--permission-mode` (`--dangerously-skip-permissions` outranks it, as in
/// Claude Code), `--add-dir`, the system prompt flags (`_meta.systemPrompt`)
/// and the flags its CLI takes in a session (`extraArgs`).
#[derive(Default)]
struct Claude {
	/// `--dangerously-skip-permissions`.
	bypass:  bool,
	/// `--fork-session`.
	fork:    bool,
	/// `--system-prompt`.
	system:  Option<String>,
	/// `--append-system-prompt`.
	append:  Option<String>,
	/// `--exclude-dynamic-system-prompt-sections`.
	exclude: bool,
	/// Flags for the CLI under the adapter, by name without dashes.
	args:    Map<String, Value>,
}

impl Grammar for Claude {
	const FLAGS: &'static [Flag] = &[
		flag(&["--add-dir"], Many, AddDir),
		flag(&["--continue", "-c"], Nothing, Continue),
		flag(&["--resume", "-r"], Maybe, Resume),
		flag(&["--model"], One, Model),
		flag(&["--effort"], One, Effort),
		flag(&["--permission-mode"], One, Mode),
		flag(&["--dangerously-skip-permissions"], Nothing, Own),
		flag(&["--fork-session"], Nothing, Own),
		flag(&["--system-prompt"], One, Own),
		flag(&["--append-system-prompt"], One, Own),
		flag(&["--exclude-dynamic-system-prompt-sections"], Nothing, Own),
		// The chat offers Bypass Permissions anyway.
		flag(&["--allow-dangerously-skip-permissions"], Nothing, Ignore),
		flag(&["--verbose"], Nothing, Ignore),
		flag(&["--ax-screen-reader"], Nothing, Ignore),
		flag(&["--prompt-suggestions"], Maybe, Ignore),
		flag(&["--agent"], One, Agent),
		flag(&["--agents"], One, Agent),
		flag(&["--allowedTools", "--allowed-tools"], Many, Agent),
		flag(&["--disallowedTools", "--disallowed-tools"], Many, Agent),
		flag(&["--tools"], Many, Agent),
		flag(&["--betas"], Many, Agent),
		flag(&["--fallback-model"], One, Agent),
		flag(&["--mcp-config"], Many, Agent),
		flag(&["--strict-mcp-config"], Nothing, Agent),
		flag(&["--settings"], One, Agent),
		flag(&["--setting-sources"], One, Agent),
		flag(&["--plugin-dir"], One, Agent),
		flag(&["--plugin-url"], One, Agent),
		flag(&["--system-prompt-snapshot"], One, Agent),
		flag(&["--disable-slash-commands"], Nothing, Agent),
		flag(&["--bare"], Nothing, Agent),
		flag(&["--safe-mode"], Nothing, Agent),
		flag(&["--restricted"], Nothing, Agent),
		flag(&["--brief"], Nothing, Agent),
		flag(&["--chrome"], Nothing, Agent),
		flag(&["--no-chrome"], Nothing, Agent),
		flag(&["--ide"], Nothing, Agent),
		flag(&["--name", "-n"], One, Agent),
		flag(&["--autocompact"], One, Agent),
		flag(&["--debug", "-d"], Maybe, Agent),
		flag(&["--debug-file"], One, Agent),
	];
	const STYLE: Style = Style::Gnu;

	fn agent(&mut self, _chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let key = flag.name().trim_start_matches('-').to_owned();
		// One value per flag: a list's values joined as the SDK joins them,
		// a second plugin or MCP config left to the CLI.
		let value = match values.as_slice() {
			[] => Value::Null,
			[value] => Value::String(value.clone()),
			_ if flag.name() == "--mcp-config" => return None,
			_ => Value::String(values.join(",")),
		};
		let Some(old) = self.args.get_mut(&key) else {
			self.args.insert(key, value);
			return Some(());
		};
		match (old, value) {
			// One per flag: a second plugin or MCP config can't go.
			_ if matches!(flag.name(), "--mcp-config" | "--plugin-dir" | "--plugin-url") => {
				return None;
			},
			// Lists add up, as Claude Code's parser adds them up.
			(Value::String(list), Value::String(more)) if flag.takes == Many => {
				list.push(',');
				list.push_str(&more);
			},
			(old, value) => *old = value,
		}
		Some(())
	}

	fn own(&mut self, _chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let value = values.into_iter().next();
		match flag.name() {
			"--dangerously-skip-permissions" => self.bypass = true,
			"--fork-session" => self.fork = true,
			"--system-prompt" => self.system = value,
			"--append-system-prompt" => self.append = value,
			"--exclude-dynamic-system-prompt-sections" => self.exclude = true,
			_ => return None,
		}
		Some(())
	}

	fn word(&mut self, chat: &mut Chat, word: &str) -> Option<()> {
		if word.is_empty() || chat.prompt.is_some() || CLAUDE_COMMANDS.contains(&word) {
			return None;
		}
		chat.prompt = Some(word.to_owned());
		Some(())
	}

	fn finish(self, mut chat: Chat) -> Option<Chat> {
		if self.bypass {
			chat.mode = Some("bypassPermissions".to_owned());
		}
		if self.fork {
			// The chat forks a session it names, not the newest or a picked one.
			let Start::Resume(id) = chat.start else {
				return None;
			};
			chat.start = Start::Fork(id);
		}
		let meta = &mut chat.forward.meta;
		if !self.args.is_empty() {
			meta.insert("claudeCode".to_owned(), json!({"options": {"extraArgs": self.args}}));
		}
		let prompt = match (self.system, self.append) {
			(Some(system), Some(append)) => Some(json!(format!("{system}\n\n{append}"))),
			(Some(system), None) => Some(json!(system)),
			(None, append) if append.is_some() || self.exclude => {
				let mut preset = Map::new();
				if let Some(append) = append {
					preset.insert("append".to_owned(), json!(append));
				}
				if self.exclude {
					preset.insert("excludeDynamicSections".to_owned(), json!(true));
				}
				Some(Value::Object(preset))
			},
			(None, _) => None,
		};
		if let Some(prompt) = prompt {
			meta.insert("systemPrompt".to_owned(), prompt);
		}
		Some(chat)
	}
}

/// Codex's subcommands besides `resume` and `fork`: a first positional
/// naming one isn't a prompt.
const CODEX_COMMANDS: &[&str] = &[
	"agents",
	"exec",
	"e",
	"review",
	"login",
	"logout",
	"mcp",
	"mcp-server",
	"plugin",
	"app-server",
	"remote-control",
	"app",
	"completion",
	"update",
	"doctor",
	"sandbox",
	"debug",
	"apply",
	"a",
	"queue",
	"archive",
	"delete",
	"unarchive",
	"migrate-rollouts",
	"migrate-nfs-db",
	"cloud",
	"exec-server",
	"features",
	"help",
	"proto",
];

/// Which session command `codex` was typed with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Session {
	/// `resume`.
	Resume,
	/// `fork`.
	Fork,
}

/// `codex`: `resume` (`--last`, a session, or neither) or `fork SESSION`,
/// a prompt (after the session), `-m`, `--add-dir`, `-C`, the approval and
/// sandbox flags that make one of the chat's modes, and config overrides
/// (`-c`, `--enable`, `--disable`, `--search`) through `CODEX_CONFIG`.
#[derive(Default)]
struct Codex {
	/// `resume` or `fork`, typed first.
	command:  Option<Session>,
	/// The session `resume` or `fork` names.
	session:  Option<String>,
	/// `--last`.
	last:     bool,
	/// Whether a positional came.
	worded:   bool,
	/// `-s`.
	sandbox:  Option<String>,
	/// `-a`.
	approval: Option<String>,
	/// `--approve-for-me`.
	review:   bool,
	/// `--yolo`.
	bypass:   bool,
	/// Config overrides by dotted key.
	config:   Map<String, Value>,
}

impl Grammar for Codex {
	const FLAGS: &'static [Flag] = &[
		flag(&["--model", "-m"], One, Model),
		flag(&["--add-dir"], One, AddDir),
		flag(&["--cd", "-C"], One, Cwd),
		flag(&["--sandbox", "-s"], One, Own),
		flag(&["--ask-for-approval", "-a"], One, Own),
		flag(&["--approve-for-me"], Nothing, Own),
		flag(&["--dangerously-bypass-approvals-and-sandbox", "--yolo"], Nothing, Own),
		flag(&["--last"], Nothing, Own),
		flag(&["--config", "-c"], One, Agent),
		flag(&["--enable"], One, Agent),
		flag(&["--disable"], One, Agent),
		flag(&["--search"], Nothing, Agent),
		// The chat's session picker lists every folder on Tab.
		flag(&["--all"], Nothing, Ignore),
		flag(&["--include-non-interactive"], Nothing, Ignore),
		flag(&["--no-alt-screen"], Nothing, Ignore),
		// The adapter runs its own app server.
		flag(&["--no-daemon"], Nothing, Ignore),
	];
	const STYLE: Style = Style::Gnu;

	fn agent(&mut self, _chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let value = values.into_iter().next();
		let (key, value) = match flag.name() {
			"--config" => {
				let value = value?;
				let (key, value) = value.split_once('=')?;
				(key.trim().to_owned(), toml_value(value))
			},
			"--enable" => (format!("features.{}", value?), Value::Bool(true)),
			"--disable" => (format!("features.{}", value?), Value::Bool(false)),
			"--search" => ("web_search".to_owned(), json!("live")),
			_ => return None,
		};
		if key.is_empty() || key.ends_with('.') {
			return None;
		}
		self.config.insert(key, value);
		Some(())
	}

	fn own(&mut self, _chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let value = values.into_iter().next();
		match flag.name() {
			"--sandbox" => self.sandbox = value,
			"--ask-for-approval" => self.approval = value,
			"--approve-for-me" => self.review = true,
			"--dangerously-bypass-approvals-and-sandbox" => self.bypass = true,
			"--last" => self.last = true,
			_ => return None,
		}
		Some(())
	}

	fn word(&mut self, chat: &mut Chat, word: &str) -> Option<()> {
		let first = !self.worded;
		self.worded = true;
		if word.is_empty() {
			return None;
		}
		match word {
			"resume" if first => self.command = Some(Session::Resume),
			"fork" if first => self.command = Some(Session::Fork),
			_ if first && CODEX_COMMANDS.contains(&word) => return None,
			_ if self.command.is_some() && self.session.is_none() && !self.last => {
				self.session = Some(word.to_owned());
			},
			_ if chat.prompt.is_some() => return None,
			_ => chat.prompt = Some(word.to_owned()),
		}
		Some(())
	}

	fn finish(self, mut chat: Chat) -> Option<Chat> {
		let start = match (self.command, self.session, self.last) {
			(None, None, false) => None,
			(Some(Session::Resume), None, false) => Some(Start::Pick(None)),
			(Some(Session::Resume), None, true) => Some(Start::Continue),
			(Some(Session::Resume), session @ Some(_), false) => Some(resume(session)),
			(Some(Session::Fork), Some(id), false) if is_uuid(&id) => Some(Start::Fork(id)),
			// `--last` without a command, forking the newest or a picked one.
			_ => return None,
		};
		if let Some(start) = start {
			chat.start = start;
		}
		// The approval and sandbox flags as one of codex-acp's modes
		// (Read-only, Workspace access, Auto review, Full access); a mix none
		// is stays the CLI's.
		let mode =
			match (self.sandbox.as_deref(), self.approval.as_deref(), self.review, self.bypass) {
				(None, None, false, false) => None,
				(None, None, false, true)
				| (Some("danger-full-access"), Some("never"), false, false) => Some("agent-full-access"),
				(None | Some("workspace-write"), None, true, false) => Some("agent"),
				(
					Some(mode @ ("read-only" | "workspace-write")),
					None | Some("on-request"),
					false,
					false,
				) => Some(mode),
				_ => return None,
			};
		if let Some(mode) = mode {
			chat.mode = Some(mode.to_owned());
		}
		if !self.config.is_empty() {
			let config = Value::Object(self.config).to_string();
			chat.forward.env.push(("CODEX_CONFIG".to_owned(), config));
		}
		Some(chat)
	}
}

/// A `-c key=value` value as Codex reads it: TOML, else the text itself.
fn toml_value(text: &str) -> Value {
	toml::from_str::<toml::Table>(&format!("value = {text}"))
		.ok()
		.and_then(|mut table| table.remove("value"))
		.and_then(|value| serde_json::to_value(value).ok())
		.unwrap_or_else(|| Value::String(text.to_owned()))
}

/// `copilot`: the session (`--continue`, `-r [ID|NAME]`), `-i PROMPT`,
/// `--model`, `--effort`, `--mode`, `--plan` or `--autopilot`, `-C`,
/// `--add-dir`, and the flags its ACP server takes itself (permissions,
/// tools, URLs, MCP servers, agents, instructions, sandbox).
///
/// A reopened chat gets its server's flags again, but for an MCP config
/// given inline, which may hold credentials. The grants typed beside one
/// stay behind with it: they were given for the servers it set up, whose
/// names may mean others without it, and Copilot doesn't start on a
/// `--mcp-github-auth` for a missing one. What restricts it always goes.
#[derive(Default)]
struct Copilot {
	/// `--mode`.
	mode:       Option<String>,
	/// `--plan`.
	plan:       bool,
	/// `--autopilot`.
	autopilot:  bool,
	/// Whether an `--additional-mcp-config` came as JSON, not as `@FILE`.
	inline_mcp: bool,
	/// The server's flags without the grants and inline MCP configs.
	ungranted:  Vec<String>,
}

impl Grammar for Copilot {
	const FLAGS: &'static [Flag] = &[
		flag(&["--continue"], Nothing, Continue),
		flag(&["--resume", "-r"], Maybe, Resume),
		flag(&["--model"], One, Model),
		flag(&["--effort", "--reasoning-effort"], One, Effort),
		flag(&["--interactive", "-i"], One, Prompt),
		flag(&["--add-dir"], One, AddDir),
		flag(&["-C"], One, Cwd),
		flag(&["--mode"], One, Own),
		flag(&["--plan"], Nothing, Own),
		flag(&["--autopilot"], Nothing, Own),
		flag(&["--banner"], Nothing, Ignore),
		flag(&["--no-banner"], Nothing, Ignore),
		flag(&["--no-color"], Nothing, Ignore),
		flag(&["--mouse"], Maybe, Ignore),
		flag(&["--no-mouse"], Nothing, Ignore),
		flag(&["--plain-diff"], Nothing, Ignore),
		flag(&["--screen-reader"], Nothing, Ignore),
		flag(&["--stream"], One, Ignore),
		flag(&["--yolo"], Nothing, Grant),
		flag(&["--allow-all"], Nothing, Grant),
		flag(&["--allow-all-tools"], Nothing, Grant),
		flag(&["--allow-all-paths"], Nothing, Grant),
		flag(&["--allow-all-urls"], Nothing, Grant),
		flag(&["--allow-all-mcp-server-instructions"], Nothing, Grant),
		flag(&["--allow-tool"], Many, Grant),
		flag(&["--deny-tool"], Many, Agent),
		flag(&["--allow-url"], Many, Grant),
		flag(&["--deny-url"], Many, Agent),
		flag(&["--available-tools"], Many, Agent),
		flag(&["--excluded-tools"], Many, Agent),
		flag(&["--secret-env-vars"], Many, Agent),
		flag(&["--agent"], One, Agent),
		flag(&["--additional-mcp-config"], One, Agent),
		flag(&["--add-github-mcp-tool"], One, Agent),
		flag(&["--add-github-mcp-toolset"], One, Agent),
		flag(&["--enable-all-github-mcp-tools"], Nothing, Agent),
		flag(&["--disable-builtin-mcps"], Nothing, Agent),
		flag(&["--disable-mcp-server"], One, Agent),
		flag(&["--enable-mcp-server"], One, Agent),
		flag(&["--mcp-github-auth"], One, Grant),
		flag(&["--no-custom-instructions"], Nothing, Agent),
		flag(&["--no-ask-user"], Nothing, Agent),
		flag(&["--enable-memory"], Nothing, Agent),
		flag(&["--plugin-dir"], One, Agent),
		flag(&["--sandbox"], Nothing, Agent),
		flag(&["--no-sandbox"], Nothing, Grant),
		flag(&["--bash-env"], Maybe, Agent),
		flag(&["--no-bash-env"], Nothing, Agent),
		flag(&["--disallow-temp-dir"], Nothing, Agent),
		flag(&["--context"], One, Agent),
		flag(&["--max-ai-credits"], One, Agent),
		flag(&["--max-autopilot-continues"], One, Agent),
		flag(&["--experimental"], Nothing, Agent),
		flag(&["--no-experimental"], Nothing, Agent),
		flag(&["--disable-client-telemetry"], Nothing, Agent),
		flag(&["--no-auto-update"], Nothing, Agent),
		flag(&["--log-dir"], One, Agent),
		flag(&["--log-level"], One, Agent),
		flag(&["--name", "-n"], One, Agent),
	];
	const STYLE: Style = Style::Gnu;

	fn agent(&mut self, chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let inline_mcp = flag.name() == "--additional-mcp-config"
			&& values.iter().any(|value| !value.starts_with('@'));
		let Forward { args, resume, .. } = &mut chat.forward;
		let at = args.len();
		server_args(Self::STYLE, flag, values, args);
		if inline_mcp {
			self.inline_mcp = true;
			return Some(());
		}
		resume.extend_from_slice(&args[at..]);
		if flag.does != Grant {
			self.ungranted.extend_from_slice(&args[at..]);
		}
		Some(())
	}

	fn own(&mut self, _chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		match flag.name() {
			"--mode" => self.mode = values.into_iter().next(),
			"--plan" => self.plan = true,
			"--autopilot" => self.autopilot = true,
			_ => return None,
		}
		Some(())
	}

	fn finish(self, mut chat: Chat) -> Option<Chat> {
		// The chat's modes are named as `--mode` names them, but for
		// `interactive`, the first.
		let mode = match (self.mode.as_deref(), self.plan, self.autopilot) {
			(None | Some("interactive"), false, false) => None,
			(None, true, false) | (Some("plan"), false, false) => Some("plan"),
			(None | Some("autopilot"), false, true) | (Some("autopilot"), false, false) => {
				Some("autopilot")
			},
			// Plan then autopilot (`--plan --mode autopilot`), clashes, unknown
			// modes.
			_ => return None,
		};
		if self.inline_mcp {
			chat.forward.resume = self.ungranted;
		}
		if let Some(mode) = mode {
			chat.mode = Some(mode.to_owned());
		}
		Some(chat)
	}
}

/// `agy`: the session (`-c`, `-r`/`--conversation [ID]`), `-i PROMPT`,
/// `--model`, `--effort`, `--mode`, `--add-dir`, and the flags `agy acp`
/// takes itself.
#[derive(Default)]
struct Agy;

impl Grammar for Agy {
	const FLAGS: &'static [Flag] = &[
		flag(&["--continue", "-c"], Nothing, Continue),
		flag(&["--conversation", "--resume", "-r"], Maybe, Resume),
		flag(&["--model"], One, Model),
		flag(&["--effort"], One, Effort),
		flag(&["--mode"], One, Mode),
		flag(&["--prompt-interactive", "-i"], One, Prompt),
		flag(&["--add-dir"], One, AddDir),
		flag(&["--agent"], One, Agent),
		flag(&["--dangerously-skip-permissions"], Nothing, Agent),
		flag(&["--sandbox"], Nothing, Agent),
		flag(&["--log-file"], One, Agent),
	];
	const STYLE: Style = Style::Go;

	fn agent(&mut self, chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let Forward { args, resume, .. } = &mut chat.forward;
		let at = args.len();
		server_args(Self::STYLE, flag, values, args);
		resume.extend_from_slice(&args[at..]);
		Some(())
	}
}

/// Vibe's subcommands: a positional naming one isn't a prompt (`update`
/// replays as `--check-upgrade`).
const VIBE_COMMANDS: &[&str] =
	&["config", "help", "logout", "mcp", "run-server", "status", "stop", "update"];

/// `vibe`: a prompt, `--resume [ID]` (a picker without one), `--model`,
/// `--thinking` and `--approval-policy`. Everything else runs the CLI:
/// `--continue`/`-c` opens the terminal's own last session, which the
/// chat's newest-in-folder can't match; `--trust` trusts one invocation,
/// which ACP can't carry; `--model`/`--thinking` beside a resume are its
/// usage error; and subcommands and programmatic flags (`-p`, `--worktree`,
/// `--session-id`, tool filters, output formats and limits) are its own.
/// `vibe-acp`, the ACP entry point installed beside `vibe`, takes no flags.
#[derive(Default)]
struct Vibe;

impl Grammar for Vibe {
	const FLAGS: &'static [Flag] = &[
		flag(&["--resume"], Maybe, Own),
		flag(&["--model"], One, Model),
		flag(&["--thinking"], One, Effort),
		flag(&["--approval-policy"], One, Mode),
	];
	const STYLE: Style = Style::Gnu;

	fn own(&mut self, chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		match flag.name() {
			// Vibe resumes the exact session an id names or shows its picker;
			// it never searches, so a value that is no id runs the CLI.
			"--resume" => set_start(chat, match values.into_iter().next() {
				None => Start::Pick(None),
				Some(id) if is_uuid(&id) => Start::Resume(id),
				Some(_) => return None,
			}),
			_ => return None,
		}
	}

	fn word(&mut self, chat: &mut Chat, word: &str) -> Option<()> {
		if word.is_empty() || chat.prompt.is_some() || VIBE_COMMANDS.contains(&word) {
			return None;
		}
		chat.prompt = Some(word.to_owned());
		Some(())
	}

	fn finish(self, chat: Chat) -> Option<Chat> {
		// `--model` and `--thinking` apply to a new session only: Vibe's CLI
		// refuses them with `--continue` or `--resume`.
		if chat.start != Start::New && (chat.model.is_some() || chat.effort.is_some()) {
			return None;
		}
		Some(chat)
	}
}

/// `opencode`: the session (`-c`, `-s ID`), `-p PROMPT` and a folder to
/// open. Everything else runs the CLI: `opencode acp` takes neither `--auto`
/// nor `--server`, and `mini`, `run` and the other subcommands are its own.
#[derive(Default)]
struct OpenCode;

impl Grammar for OpenCode {
	const FLAGS: &'static [Flag] = &[
		flag(&["--continue", "-c"], Nothing, Continue),
		flag(&["--session", "-s"], One, Own),
		flag(&["--prompt", "-p"], One, Prompt),
		// `opencode acp` runs a private server anyway.
		flag(&["--standalone"], Nothing, Ignore),
	];
	const STYLE: Style = Style::Gnu;

	fn own(&mut self, chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		match flag.name() {
			// OpenCode's ids aren't UUIDs, and it never searches by name.
			"--session" => {
				let id = values
					.into_iter()
					.next()
					.filter(|id| id.starts_with("ses_"))?;
				set_start(chat, Start::Resume(id))
			},
			_ => None,
		}
	}

	fn word(&mut self, chat: &mut Chat, word: &str) -> Option<()> {
		// A bare word may be a subcommand of any version, so only one spelled
		// as a path is the folder.
		let path = matches!(word, "." | "..") || word.contains(std::path::is_separator);
		if !path || chat.cwd.is_some() {
			return None;
		}
		chat.cwd = Some(PathBuf::from(word));
		Some(())
	}
}

/// Pi's subcommands: a positional naming one isn't a prompt.
const PI_COMMANDS: &[&str] =
	&["auth", "config", "help", "install", "list", "mcp", "remove", "uninstall", "update"];

/// The thinking levels Pi accepts (`--thinking`, and the `:<level>` suffix of
/// `--model`).
const PI_THINKING: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `pi`: the session (`-c`/`--continue`, `-r`/`--resume`, `--session <id>`),
/// a prompt, `--model`/`--provider` and `--thinking`. Everything else runs
/// the CLI: `--fork` (the adapter has no `session/fork`), `--session-id`,
/// `--no-session`, `--session-dir` and `--agent-dir`, print/JSON/RPC modes,
/// exports, listings, tool, extension and theme flags and subcommands only
/// Pi's own interface handles.
#[derive(Default)]
struct Pi {
	/// `--provider`, which needs `--model` beside it.
	provider: Option<String>,
	/// `--model`, once seen: a provider/id or a pattern (Pi's `--model`
	/// also accepts fuzzy names), resolved by the chat against the model
	/// option's values and names.
	model:    bool,
	/// The `:<thinking>` suffix of `--model`.
	suffix:   Option<String>,
	/// Whether `--thinking` was given: it outranks the model's suffix.
	thinking: bool,
}

impl Grammar for Pi {
	const FLAGS: &'static [Flag] = &[
		flag(&["--continue", "-c"], Nothing, Continue),
		flag(&["--resume", "-r"], Nothing, Resume),
		flag(&["--session"], One, Own),
		flag(&["--model"], One, Own),
		flag(&["--provider"], One, Own),
		flag(&["--thinking"], One, Own),
	];
	const STYLE: Style = Style::Gnu;

	fn own(&mut self, chat: &mut Chat, flag: &'static Flag, values: Vec<String>) -> Option<()> {
		let value = values.into_iter().next();
		match flag.name() {
			// Only a full session id names the session the adapter can
			// reopen; a path or partial id searches and runs the CLI.
			"--session" => set_start(chat, match value {
				Some(id) if is_uuid(&id) => Start::Resume(id),
				_ => return None,
			})?,
			"--provider" => self.provider = Some(value.filter(|value| !value.is_empty())?),
			"--model" => {
				let value = value.filter(|value| !value.is_empty())?;
				self.model = true;
				// `provider/model:high`: the suffix is a thinking level when
				// it is one Pi knows; anything else stays part of the model.
				let (model, suffix) = match value.rsplit_once(':') {
					Some((model, level)) if !model.is_empty() && PI_THINKING.contains(&level) => {
						(model.to_owned(), Some(level.to_owned()))
					},
					_ => (value, None),
				};
				chat.model = Some(model);
				self.suffix = suffix;
			},
			"--thinking" => {
				let level = value.filter(|level| PI_THINKING.contains(&level.as_str()))?;
				self.thinking = true;
				chat.effort = Some(level);
			},
			_ => return None,
		}
		Some(())
	}

	fn word(&mut self, chat: &mut Chat, word: &str) -> Option<()> {
		if word.is_empty()
			|| word.starts_with('@')
			|| chat.prompt.is_some()
			|| PI_COMMANDS.contains(&word)
		{
			return None;
		}
		chat.prompt = Some(word.to_owned());
		Some(())
	}

	fn finish(self, mut chat: Chat) -> Option<Chat> {
		if !self.model {
			// `--provider` needs `--model`; no model is nothing to select.
			return self.provider.is_none().then_some(chat);
		}
		let model = chat.model.take()?;
		chat.model = Some(match self.provider {
			// `--provider` restricts which provider `--model` means.
			Some(provider) if !model.contains('/') => format!("{provider}/{model}"),
			// A model that already names a provider beside `--provider` is
			// ambiguous; let Pi's own parser decide.
			Some(_) => return None,
			None => model,
		});
		if let Some(suffix) = self.suffix
			&& !self.thinking
		{
			chat.effort = Some(suffix);
		}
		Some(chat)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::acp::args::{Invocation, parse};

	/// The chat for `cli` typed with `args`.
	fn typed(cli: &str, args: &[&str]) -> Option<Chat> {
		let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
		chat(cli, &args)
	}

	fn at(start: Start) -> Chat {
		Chat { start, ..Chat::default() }
	}

	#[expect(clippy::unnecessary_wraps, reason = "fills the chat's optional fields")]
	fn text(text: &str) -> Option<String> {
		Some(text.to_owned())
	}

	fn words(words: &[&str]) -> Vec<String> {
		words.iter().map(|&word| word.to_owned()).collect()
	}

	fn dirs(dirs: &[&str]) -> Vec<PathBuf> {
		dirs.iter().map(PathBuf::from).collect()
	}

	/// A chat whose agent gets `args` on its ACP server's command line, and
	/// `resume` of them when Tern reopens it.
	fn serving(args: &[&str], resume: &[&str]) -> Chat {
		let forward = Forward { args: words(args), resume: words(resume), ..Forward::default() };
		Chat { forward, ..Chat::default() }
	}

	const ID: &str = "0193d7a2-5c1e-7f00-8a6b-3c2d1e0f9a8b";

	#[test]
	fn sessions_open_by_id_by_name_or_from_the_picker() {
		let cases: Vec<(&str, &[&str], Option<Chat>)> = vec![
			("claude", &["-c"], Some(at(Start::Continue))),
			("claude", &["--resume"], Some(at(Start::Pick(None)))),
			("claude", &["-r", ID], Some(at(Start::Resume(ID.into())))),
			("claude", &["--resume=auth refactor"], Some(at(Start::Pick(text("auth refactor"))))),
			("claude", &["-r", ID, "--fork-session"], Some(at(Start::Fork(ID.into())))),
			("claude", &["-c", "--fork-session"], None),
			("claude", &["-c", "-r"], None),
			("codex", &["resume"], Some(at(Start::Pick(None)))),
			("codex", &["resume", "--last", "--all"], Some(at(Start::Continue))),
			(
				"codex",
				&["resume", "--last", "go on"],
				Some(Chat { prompt: text("go on"), ..at(Start::Continue) }),
			),
			(
				"codex",
				&["resume", ID, "go on"],
				Some(Chat { prompt: text("go on"), ..at(Start::Resume(ID.into())) }),
			),
			("codex", &["resume", "my-thread"], Some(at(Start::Pick(text("my-thread"))))),
			("codex", &["fork", ID], Some(at(Start::Fork(ID.into())))),
			("codex", &["fork"], None),
			("codex", &["fork", "--last"], None),
			("codex", &["--last"], None),
			("copilot", &["--continue"], Some(at(Start::Continue))),
			("copilot", &["-r"], Some(at(Start::Pick(None)))),
			("copilot", &["--resume=0cb916d"], Some(at(Start::Pick(text("0cb916d"))))),
			("copilot", &["--continue", "--resume"], None),
			("agy", &["-c"], Some(at(Start::Continue))),
			("agy", &["--resume"], Some(at(Start::Pick(None)))),
			("agy", &["-resume", "-c"], None),
			("agy", &["-conversation", ID], Some(at(Start::Resume(ID.into())))),
			("agy", &["--conversation=", "-c"], None),
			("agy", &["-c=false", "-r", ID], Some(at(Start::Resume(ID.into())))),
			("vibe", &["--resume"], Some(at(Start::Pick(None)))),
			("vibe", &["--resume", ID], Some(at(Start::Resume(ID.into())))),
			("opencode", &["-c"], Some(at(Start::Continue))),
			("opencode", &["--session=ses_d61a8c1b"], Some(at(Start::Resume("ses_d61a8c1b".into())))),
			("opencode", &["-c", "-s", "ses_d61a8c1b"], None),
			("pi", &["-c"], Some(at(Start::Continue))),
			("pi", &["--continue"], Some(at(Start::Continue))),
			("pi", &["-r"], Some(at(Start::Pick(None)))),
			("pi", &["--resume"], Some(at(Start::Pick(None)))),
			("pi", &["--session", ID], Some(at(Start::Resume(ID.into())))),
			("pi", &["--session", "abc"], None),
			("pi", &["-c", "--session", ID], None),
		];
		for (cli, args, want) in cases {
			assert_eq!(typed(cli, args), want, "{cli} {args:?}");
		}
	}

	#[test]
	fn the_chat_takes_prompts_models_modes_and_folders() {
		let cases: Vec<(&str, &[&str], Option<Chat>)> = vec![
			("claude", &["fix it"], Some(Chat { prompt: text("fix it"), ..Chat::default() })),
			("claude", &["one", "two"], None),
			(
				"claude",
				&["-c", "--model=opus", "--effort", "max", "go on"],
				Some(Chat {
					model: text("opus"),
					effort: text("max"),
					prompt: text("go on"),
					..at(Start::Continue)
				}),
			),
			(
				"claude",
				&["--dangerously-skip-permissions", "--permission-mode", "plan"],
				Some(Chat { mode: text("bypassPermissions"), ..Chat::default() }),
			),
			(
				"claude",
				&["--allow-dangerously-skip-permissions", "--permission-mode=plan", "--verbose"],
				Some(Chat { mode: text("plan"), ..Chat::default() }),
			),
			(
				"claude",
				&["--add-dir", "../a", "b", "-c"],
				Some(Chat { add_dirs: dirs(&["../a", "b"]), ..at(Start::Continue) }),
			),
			(
				"claude",
				&["--add-dir=../a", "fix it"],
				Some(Chat { add_dirs: dirs(&["../a"]), prompt: text("fix it"), ..Chat::default() }),
			),
			(
				"claude",
				&["--add-dir", "/x", "fix it"],
				Some(Chat { add_dirs: dirs(&["/x", "fix it"]), ..Chat::default() }),
			),
			("claude", &["--add-dir"], None),
			("claude", &["--add-dir", "a", ""], None),
			("claude", &["--model="], None),
			(
				"claude",
				&["--", "-weird prompt"],
				Some(Chat { prompt: text("-weird prompt"), ..Chat::default() }),
			),
			(
				"codex",
				&["-m", "o3", "-C", "../app", "--add-dir=/b", "fix it"],
				Some(Chat {
					model: text("o3"),
					cwd: Some(PathBuf::from("../app")),
					add_dirs: dirs(&["/b"]),
					prompt: text("fix it"),
					..Chat::default()
				}),
			),
			("codex", &["fix it", "resume"], None),
			("codex", &["--yolo"], Some(Chat { mode: text("agent-full-access"), ..Chat::default() })),
			(
				"codex",
				&["-a", "never", "--sandbox=danger-full-access", "--no-alt-screen"],
				Some(Chat { mode: text("agent-full-access"), ..Chat::default() }),
			),
			("codex", &["-s", "read-only"], Some(Chat { mode: text("read-only"), ..Chat::default() })),
			("codex", &["--approve-for-me"], Some(Chat { mode: text("agent"), ..Chat::default() })),
			("codex", &["-s", "danger-full-access"], None),
			("codex", &["--yolo", "-s", "read-only"], None),
			(
				"copilot",
				&["--plan", "-i", "fix it", "--model", "gpt-6.2-sol", "--effort=high", "-C", "/w"],
				Some(Chat {
					mode: text("plan"),
					prompt: text("fix it"),
					model: text("gpt-6.2-sol"),
					effort: text("high"),
					cwd: Some(PathBuf::from("/w")),
					..Chat::default()
				}),
			),
			(
				"copilot",
				&["--mode", "autopilot"],
				Some(Chat { mode: text("autopilot"), ..Chat::default() }),
			),
			("copilot", &["--mode=interactive", "--no-color"], Some(Chat::default())),
			("copilot", &["--plan", "--mode", "autopilot"], None),
			("copilot", &["--plan", "--autopilot"], None),
			(
				"agy",
				&["-mode", "plan", "--model=gemini-4-neon", "-i", "go", "-add-dir", "../lib"],
				Some(Chat {
					mode: text("plan"),
					model: text("gemini-4-neon"),
					prompt: text("go"),
					add_dirs: dirs(&["../lib"]),
					..Chat::default()
				}),
			),
			("vibe", &["fix it"], Some(Chat { prompt: text("fix it"), ..Chat::default() })),
			("vibe", &["one", "two"], None),
			(
				"vibe",
				&["--model", "mistral-large", "--thinking", "high", "go on"],
				Some(Chat {
					model: text("mistral-large"),
					effort: text("high"),
					prompt: text("go on"),
					..Chat::default()
				}),
			),
			(
				"vibe",
				&["--approval-policy", "auto", "fix it"],
				Some(Chat { mode: text("auto"), prompt: text("fix it"), ..Chat::default() }),
			),
			("opencode", &[], Some(Chat::default())),
			(
				"opencode",
				&["--standalone", "../app", "-p", "fix it"],
				Some(Chat {
					cwd: Some(PathBuf::from("../app")),
					prompt: text("fix it"),
					..Chat::default()
				}),
			),
			("opencode", &["."], Some(Chat { cwd: Some(PathBuf::from(".")), ..Chat::default() })),
			("opencode", &["./a", "./b"], None),
			("pi", &["fix it"], Some(Chat { prompt: text("fix it"), ..Chat::default() })),
			("pi", &["one", "two"], None),
			(
				"pi",
				&["--model", "openai/gpt-5.2", "--thinking", "high", "go on"],
				Some(Chat {
					model: text("openai/gpt-5.2"),
					effort: text("high"),
					prompt: text("go on"),
					..Chat::default()
				}),
			),
			(
				"pi",
				&["--model", "openai/gpt-5.2:high", "go on"],
				Some(Chat {
					model: text("openai/gpt-5.2"),
					effort: text("high"),
					prompt: text("go on"),
					..Chat::default()
				}),
			),
			(
				"pi",
				&["--model", "openai/gpt-5.2:high", "--thinking", "low", "go on"],
				Some(Chat {
					model: text("openai/gpt-5.2"),
					effort: text("low"),
					prompt: text("go on"),
					..Chat::default()
				}),
			),
			(
				"pi",
				&["--provider", "openai", "--model", "gpt-5.2", "hi"],
				Some(Chat { model: text("openai/gpt-5.2"), prompt: text("hi"), ..Chat::default() }),
			),
			("pi", &["--model", "sonnet"], Some(Chat { model: text("sonnet"), ..Chat::default() })),
			(
				"pi",
				&["--provider", "anthropic", "--model", "sonnet", "fix it"],
				Some(Chat {
					model: text("anthropic/sonnet"),
					prompt: text("fix it"),
					..Chat::default()
				}),
			),
			("pi", &["--thinking", "high"], Some(Chat { effort: text("high"), ..at(Start::New) })),
		];
		for (cli, args, want) in cases {
			assert_eq!(typed(cli, args), want, "{cli} {args:?}");
		}
	}

	#[test]
	fn a_reopened_copilot_keeps_its_restrictions_but_no_credentials() {
		const INLINE: &str = r#"{"mcpServers":{"x":{"headers":{"Authorization":"Bearer s3cret"}}}}"#;
		// What is typed, and the flags its server gets again.
		let cases: &[(&[&str], &[&str])] = &[
			(&["--continue", "-i", "only once", "--plan", "--sandbox"], &["--sandbox"]),
			(&["--allow-tool", "shell(git:*)", "write", "--deny-tool=shell(git push)", "--yolo"], &[
				"--allow-tool",
				"shell(git:*)",
				"write",
				"--deny-tool",
				"shell(git push)",
				"--yolo",
			]),
			(&["--additional-mcp-config", "@mcp.json", "--allow-all-tools"], &[
				"--additional-mcp-config",
				"@mcp.json",
				"--allow-all-tools",
			]),
			// Grants typed beside inline servers stay behind with them, on
			// either side of them.
			(
				&[
					"--allow-all",
					"--deny-tool",
					"shell(rm)",
					"x(drop)",
					"--additional-mcp-config",
					INLINE,
					"--no-sandbox",
					"--mcp-github-auth",
					"x=https://example.com",
					"--allow-url",
					"example.com",
					"--available-tools",
					"shell",
				],
				&["--deny-tool", "shell(rm)", "x(drop)", "--available-tools", "shell"],
			),
			(&["--yolo", &["--additional-mcp-config=", INLINE].concat()], &[]),
		];
		for (args, kept) in cases {
			let mut chat = typed("copilot", args).expect("a chat");
			assert_eq!(chat.forward.resume, words(kept), "{args:?}");
			// Reopening one, and again, asks for the same and sends nothing.
			for id in ["s:1", "s:2"] {
				let mut argv = chat.forward.resume.clone();
				argv.extend(["--resume".to_owned(), format!("copilot:{id}")]);
				let reopened = Chat { start: Start::Resume(id.into()), ..serving(kept, kept) };
				chat = reopened.clone();
				assert_eq!(
					parse(argv),
					Ok(Invocation::Direct { agent: "copilot".into(), chat: reopened }),
					"{args:?}"
				);
			}
		}
		// Nothing a chat doesn't report comes in this way.
		for args in [
			&["--sandbox", "--resume", "claude:s"][..],
			&["--sandbox", "--resume", "copilot:"],
			&["--sandbox", "--fork", "copilot:s"],
			&["--sandbox", "-i", "again", "--resume", "copilot:s"],
			&["--additional-mcp-config", INLINE, "--resume", "copilot:s"],
			&["--unknown", "--resume", "copilot:s"],
		] {
			assert!(parse(words(args)).is_err(), "{args:?}");
		}
	}

	#[test]
	fn a_reopened_antigravity_keeps_normalized_server_flags_without_the_prompt() {
		let mut chat = typed("agy", &[
			"-c",
			"-i",
			"only once",
			"-dangerously-skip-permissions=true",
			"-sandbox=false",
			"-agent",
			"code reviewer",
			"-log-file",
			"-weird.log",
		])
		.expect("a chat");
		let flags =
			["--dangerously-skip-permissions", "--agent=code reviewer", "--log-file=-weird.log"];
		assert_eq!(chat.forward.args, flags);
		for id in ["s:1", "s:2"] {
			let mut argv = chat.forward.resume;
			argv.extend(["--resume".to_owned(), format!("agy:{id}")]);
			let Invocation::Direct { agent, chat: reopened } = parse(argv).expect("reopens") else {
				panic!("not a direct resume");
			};
			assert_eq!(agent, "agy");
			assert_eq!(reopened, Chat { start: Start::Resume(id.into()), ..serving(&flags, &flags) });
			chat = reopened;
		}
	}

	#[test]
	fn agents_get_the_flags_only_they_apply() {
		let cases: Vec<(&str, &[&str], Option<Chat>)> = vec![
			("agy", &["-sandbox=true"], Some(serving(&["--sandbox"], &["--sandbox"]))),
			(
				"copilot",
				&["--yolo", "--allow-tool", "shell(git)", "write", "--deny-tool=shell(rm)", "-n", "x"],
				Some({
					let args = [
						"--yolo",
						"--allow-tool",
						"shell(git)",
						"write",
						"--deny-tool",
						"shell(rm)",
						"--name",
						"x",
					];
					serving(&args, &args)
				}),
			),
			(
				"copilot",
				&["--bash-env", "--mouse", "off"],
				Some(serving(&["--bash-env"], &["--bash-env"])),
			),
		];
		for (cli, args, want) in cases {
			assert_eq!(typed(cli, args), want, "{cli} {args:?}");
		}

		// Claude Code's go through its adapter to its CLI, the system prompt
		// its own way.
		let claude = typed("claude", &[
			"--allowedTools",
			"Bash(git *)",
			"Edit",
			"--allowed-tools=Read",
			"-n",
			"auth",
			"--strict-mcp-config",
			"-d",
			"--append-system-prompt",
			"Be terse.",
			"--exclude-dynamic-system-prompt-sections",
			"fix it",
		])
		.expect("a chat");
		assert_eq!(claude.prompt, text("fix it"));
		assert_eq!(
			Value::Object(claude.forward.meta),
			json!({
				"claudeCode": {"options": {"extraArgs": {
					"allowedTools": "Bash(git *),Edit,Read",
					"name": "auth",
					"strict-mcp-config": null,
					"debug": null,
				}}},
				"systemPrompt": {"append": "Be terse.", "excludeDynamicSections": true},
			})
		);
		let replaced =
			typed("claude", &["--system-prompt", "You review.", "--append-system-prompt=Short."])
				.expect("a chat");
		assert_eq!(replaced.forward.meta["systemPrompt"], json!("You review.\n\nShort."));
		assert_eq!(typed("claude", &["--plugin-dir", "a", "--plugin-dir", "b"]), None);
		assert_eq!(typed("claude", &["--mcp-config", "a.json", "b.json"]), None);

		// Codex's become config overrides, values read as TOML.
		let codex = typed("codex", &[
			"-c",
			"model_reasoning_effort=\"high\"",
			"--config=sandbox_workspace_write.network_access=true",
			"-c",
			"notify=[\"say\", \"done\"]",
			"-c",
			"profile=fast mode",
			"--enable",
			"unified_exec",
			"--disable=web_search_request",
			"--search",
		])
		.expect("a chat");
		let [(name, config)] = codex.forward.env.as_slice() else {
			panic!("one variable: {:?}", codex.forward.env);
		};
		assert_eq!(name, "CODEX_CONFIG");
		assert_eq!(
			serde_json::from_str::<Value>(config).expect("JSON"),
			json!({
				"model_reasoning_effort": "high",
				"sandbox_workspace_write.network_access": true,
				"notify": ["say", "done"],
				"profile": "fast mode",
				"features.unified_exec": true,
				"features.web_search_request": false,
				"web_search": "live",
			})
		);
		assert_eq!(typed("codex", &["-c", "no-equals"]), None);
	}

	#[test]
	fn what_only_the_cli_does_runs_the_cli() {
		let cases: &[(&str, &[&str])] = &[
			("claude", &["-p", "hi"]),
			("claude", &["mcp", "list"]),
			("claude", &["auth"]),
			("claude", &["--bg"]),
			("claude", &["-w", "feature"]),
			("claude", &["--session-id", ID]),
			("claude", &["--verbose=1"]),
			("claude", &["-cr"]),
			("codex", &["exec", "x"]),
			("codex", &["review"]),
			("codex", &["-i", "shot.png"]),
			("codex", &["--profile", "work"]),
			("codex", &["--oss"]),
			("copilot", &["-p", "hi"]),
			("copilot", &["hi"]),
			("copilot", &["--worktree"]),
			("copilot", &["--acp"]),
			("agy", &["-p", "hi"]),
			("agy", &["models"]),
			("agy", &["--project", "x"]),
			("agy", &["-sandbox=maybe"]),
			("vibe", &["-c"]),
			("vibe", &["--continue"]),
			("vibe", &["--trust"]),
			("vibe", &["--trust", "fix it"]),
			("vibe", &["update"]),
			("vibe", &["mcp", "list"]),
			("vibe", &["--resume=auth refactor"]),
			("vibe", &["--resume", ID, "--model", "mistral-large"]),
			("vibe", &["--resume", "--thinking", "high"]),
			("vibe", &["-p", "hi"]),
			("vibe", &["--prompt", "hi"]),
			("vibe", &["--worktree", "my-feature"]),
			("vibe", &["--session-id", ID]),
			("vibe", &["--output", "json"]),
			("vibe", &["--max-turns", "5"]),
			("vibe", &["--auto-approve"]),
			("vibe", &["--yolo"]),
			("vibe", &["--agent", "reviewer"]),
			("opencode", &["acp"]),
			("opencode", &["run", "fix it"]),
			("opencode", &["some-later-subcommand"]),
			("opencode", &["--session", "my-session"]),
			("opencode", &["--auto"]),
			("opencode", &["--server", "http://localhost:4096"]),
			("opencode", &["--model", "anthropic/claude-sonnet-5-5"]),
			("pi", &["-p", "hi"]),
			("pi", &["--print", "hi"]),
			("pi", &["--mode", "json", "hi"]),
			("pi", &["--mode", "rpc"]),
			("pi", &["--export", "a.jsonl"]),
			("pi", &["--list-models"]),
			("pi", &["--no-session"]),
			("pi", &["--session-id", ID]),
			("pi", &["--session", "abc"]),
			("pi", &["--fork", ID]),
			("pi", &["--fork", "abc"]),
			("pi", &["--provider", "openai"]),
			("pi", &["--provider", "openai", "--model", "openai/gpt-5.2"]),
			("pi", &["--thinking", "extreme"]),
			("pi", &["install", "x"]),
			("pi", &["update"]),
			("pi", &["mcp", "list"]),
			("pi", &["@a.png", "hi"]),
			("pi", &["one", "two"]),
			("pi", &["--api-key", "sk-x", "--model", "openai/gpt-5.2"]),
			("pi", &["-e", "./ext.ts"]),
			("gemini", &["--model", "pro"]),
		];
		for (cli, args) in cases {
			assert_eq!(typed(cli, args), None, "{cli} {args:?}");
		}
	}
}

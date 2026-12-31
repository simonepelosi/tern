//! Environment markers and personal tools: the shell runs inside something (a
//! nix shell, a toolbox container, a file manager, vim, chezmoi) or a tool has
//! something to say (todo.txt, timewarrior, taskwarrior). Ports of p10k's
//! elements as zsh's emulation drew them
//! (`lib/term/shell/zsh/native-prompt-segments`): same states, default
//! colors, icons and content.

use std::{
	path::{Path, PathBuf},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use stencil_term::prompt_bar::model::Generic;

use crate::{Cx, Family, Out, Segment, Watch};

/// p10k's default foreground on the dark color scheme (zsh's `_npp_color1`).
const COLOR1: &str = "0";

/// The family's segments, in the designer's order.
pub(super) fn all() -> Vec<&'static dyn Segment> {
	vec![
		&NIX_SHELL,
		&TOOLBOX,
		&RANGER,
		&YAZI,
		&NNN,
		&LF,
		&XPLR,
		&VIM_SHELL,
		&MIDNIGHT_COMMANDER,
		&CHEZMOI_SHELL,
		&PER_DIRECTORY_HISTORY,
		&TODO,
		&TIMEWARRIOR,
		&TASKWARRIOR,
		&NORDVPN,
	]
}

/// How long a taskwarrior or todo.txt query may take.
const TOOL_TIMEOUT: Duration = Duration::from_secs(2);

/// One generic segment, as zsh's `_npp_segment STATE BG FG ICON CONTENT`.
fn segment(state: &str, bg: &str, fg: &str, icon: &str, content: impl Into<String>) -> Out {
	Out::Segments(vec![Generic {
		state:   state.into(),
		bg:      bg.into(),
		fg:      fg.into(),
		icon:    icon.into(),
		content: content.into(),
		tone:    String::new(),
	}])
}

/// The shell's variable `name` when it is set and not empty.
fn var<'a>(cx: &'a Cx<'_>, name: &str) -> Option<&'a str> {
	cx.env(name).filter(|v| !v.is_empty())
}

/// `path` with a leading `~` expanded to the home directory (zsh's tilde
/// expansion).
fn expand_tilde(path: &str, home: Option<&Path>) -> PathBuf {
	match (path.strip_prefix('~'), home) {
		(Some(""), Some(home)) => home.to_path_buf(),
		(Some(rest), Some(home)) if rest.starts_with('/') => home.join(&rest[1..]),
		_ => PathBuf::from(path),
	}
}

/// `~/rest`, or None without a home directory.
fn in_home(cx: &Cx<'_>, rest: &str) -> Option<PathBuf> {
	cx.home().map(|home| home.join(rest))
}

/// Seconds since the epoch.
fn now() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or_default(|d| d.as_secs() as i64)
}

/// What a marker shows while its variable is set.
#[derive(Clone, Copy)]
enum Shows {
	/// The variable's value.
	Value,
	/// The value, hidden while it is `0` (file-manager nesting levels).
	NonZero,
	/// Only the icon.
	Icon,
}

/// A marker drawn while one environment variable is set: the shell runs inside
/// a file manager, an editor or `chezmoi cd`.
pub struct Marker {
	name:      &'static str,
	title_key: &'static str,
	about_key: &'static str,
	/// The variable, as a one-element list (it is also the watch list).
	env:       &'static [&'static str],
	shows:     Shows,
	bg:        &'static str,
	fg:        &'static str,
	icon:      &'static str,
	/// The sample's content.
	sample:    &'static str,
}

impl Marker {
	/// The segment for the variable's value `value`.
	fn draw(&self, value: &str) -> Out {
		let content = match self.shows {
			Shows::Value | Shows::NonZero => value,
			Shows::Icon => "",
		};
		segment("", self.bg, self.fg, self.icon, content)
	}
}

impl Segment for Marker {
	fn name(&self) -> &'static str {
		self.name
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(self.title_key)
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!(self.about_key)
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch { env: self.env, ..Watch::NONE }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		match (var(cx, self.env[0]), self.shows) {
			(None, _) | (Some("0"), Shows::NonZero) => Out::Hidden,
			(Some(value), _) => self.draw(value),
		}
	}

	fn sample(&self) -> Out {
		self.draw(self.sample)
	}
}

/// `ranger`: the ranger nesting level when the shell was started from ranger.
static RANGER: Marker = Marker {
	name:      "ranger",
	title_key: "environment.ranger",
	about_key: "environment.the_ranger_nesting_level_hidden_unless_the_shell_was_started",
	env:       &["RANGER_LEVEL"],
	shows:     Shows::Value,
	bg:        COLOR1,
	fg:        "yellow",
	icon:      "RANGER_ICON",
	sample:    "1",
};

/// `yazi`: the yazi nesting level when the shell was started from yazi.
static YAZI: Marker = Marker {
	name:      "yazi",
	title_key: "environment.yazi",
	about_key: "environment.the_yazi_nesting_level_hidden_unless_the_shell_was_started_f",
	env:       &["YAZI_LEVEL"],
	shows:     Shows::Value,
	bg:        COLOR1,
	fg:        "yellow",
	icon:      "YAZI_ICON",
	sample:    "1",
};

/// `nnn`: the nnn nesting level when the shell was started from nnn.
static NNN: Marker = Marker {
	name:      "nnn",
	title_key: "environment.nnn",
	about_key: "environment.the_nnn_nesting_level_hidden_unless_the_shell_was_started_fr",
	env:       &["NNNLVL"],
	shows:     Shows::NonZero,
	bg:        "6",
	fg:        COLOR1,
	icon:      "NNN_ICON",
	sample:    "1",
};

/// `lf`: the lf nesting level when the shell was started from lf.
static LF: Marker = Marker {
	name:      "lf",
	title_key: "environment.lf",
	about_key: "environment.the_lf_nesting_level_hidden_unless_the_shell_was_started_fro",
	env:       &["LF_LEVEL"],
	shows:     Shows::NonZero,
	bg:        "6",
	fg:        COLOR1,
	icon:      "LF_ICON",
	sample:    "1",
};

/// `xplr`: marks a shell started from xplr.
static XPLR: Marker = Marker {
	name:      "xplr",
	title_key: "environment.xplr",
	about_key: "environment.marks_a_shell_started_from_the_xplr_file_manager_hidden_othe",
	env:       &["XPLR_PID"],
	shows:     Shows::Icon,
	bg:        "6",
	fg:        COLOR1,
	icon:      "XPLR_ICON",
	sample:    "",
};

/// `vim_shell`: marks a shell started from vim (`:shell`, `:terminal`).
static VIM_SHELL: Marker = Marker {
	name:      "vim_shell",
	title_key: "environment.vim_shell",
	about_key: "environment.marks_a_shell_started_from_vim_shell_or_terminal_hidden_othe",
	env:       &["VIMRUNTIME"],
	shows:     Shows::Icon,
	bg:        "green",
	fg:        COLOR1,
	icon:      "VIM_ICON",
	sample:    "",
};

/// `midnight_commander`: marks a shell started from Midnight Commander.
static MIDNIGHT_COMMANDER: Marker = Marker {
	name:      "midnight_commander",
	title_key: "environment.midnight_commander",
	about_key: "environment.marks_a_shell_started_from_midnight_commander_hidden_otherwi",
	env:       &["MC_TMPDIR"],
	shows:     Shows::Icon,
	bg:        COLOR1,
	fg:        "yellow",
	icon:      "MIDNIGHT_COMMANDER_ICON",
	sample:    "",
};

/// `chezmoi_shell`: marks a shell started by `chezmoi cd`.
static CHEZMOI_SHELL: Marker = Marker {
	name:      "chezmoi_shell",
	title_key: "environment.chezmoi_shell",
	about_key: "environment.marks_a_shell_started_by_chezmoi_cd_hidden_otherwise",
	env:       &["CHEZMOI"],
	shows:     Shows::Icon,
	bg:        "blue",
	fg:        COLOR1,
	icon:      "CHEZMOI_ICON",
	sample:    "",
};

/// `nix_shell`: the nix-shell kind (`pure`/`impure`) inside a nix shell.
pub struct NixShell;

/// The `nix_shell` segment.
static NIX_SHELL: NixShell = NixShell;

impl NixShell {
	/// The segment for `IN_NIX_SHELL`'s value (zsh shows only `pure` and
	/// `impure`; other values draw the icon).
	fn draw(kind: &str) -> Out {
		let content = match kind {
			"pure" => stencil_i18n::tr!("environment.pure"),
			"impure" => stencil_i18n::tr!("environment.impure"),
			_ => "".into(),
		};
		segment("", "4", COLOR1, "NIX_SHELL_ICON", content)
	}
}

impl Segment for NixShell {
	fn name(&self) -> &'static str {
		"nix_shell"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.nix_shell")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.whether_the_nix_shell_is_pure_or_impure_hidden_outside_a_nix")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch { env: &["IN_NIX_SHELL"], ..Watch::NONE }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		// p10k's NIX_SHELL_INFER_FROM_PATH defaults to off: only IN_NIX_SHELL
		// counts.
		match var(cx, "IN_NIX_SHELL") {
			None | Some("0") => Out::Hidden,
			Some(kind) => Self::draw(kind),
		}
	}

	fn sample(&self) -> Out {
		Self::draw("impure")
	}
}

/// `toolbox`: the toolbox or distrobox container the shell runs in.
pub struct Toolbox;

/// The `toolbox` segment.
static TOOLBOX: Toolbox = Toolbox;

/// The file podman puts into every container (toolbox reads its `name=`).
const CONTAINERENV: &str = "/run/.containerenv";

/// The container name in a `.containerenv` file: its one `name=` line, unquoted
/// (p10k's `_p9k_init_toolbox`).
fn containerenv_name(text: &str) -> Option<String> {
	let mut names = text.lines().filter_map(|line| line.strip_prefix("name="));
	let name = unquote(names.next()?);
	(names.next().is_none() && !name.is_empty()).then_some(name)
}

/// zsh's `(Q)`: removes one level of shell quoting (quotes and backslashes).
fn unquote(text: &str) -> String {
	let mut out = String::with_capacity(text.len());
	let mut chars = text.chars();
	let mut quote = None;
	while let Some(c) = chars.next() {
		match (quote, c) {
			(None, '\'' | '"') => quote = Some(c),
			(Some(q), c) if c == q => quote = None,
			(None | Some('"'), '\\') => out.extend(chars.next()),
			(_, c) => out.push(c),
		}
	}
	out
}

impl Toolbox {
	/// The container's name.
	fn name(cx: &Cx<'_>) -> Option<String> {
		if let Some(text) = cx.read(Path::new(CONTAINERENV)) {
			return containerenv_name(&text);
		}
		var(cx, "DISTROBOX_ENTER_PATH")?;
		// zsh compared its host name (`%m`, the container's inside distrobox)
		// with `$NAME`; distrobox also exports the container's name as
		// CONTAINER_ID, which is what the host-side engine sees of it.
		let name = var(cx, "CONTAINER_ID").unwrap_or_else(|| cx.host().hostname.as_str());
		(!name.is_empty() && name.starts_with(cx.env("NAME").unwrap_or(""))).then(|| name.to_owned())
	}
}

impl Segment for Toolbox {
	fn name(&self) -> &'static str {
		"toolbox"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.toolbox")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.the_toolbox_or_distrobox_container_the_shell_runs_in_hidden_")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch { env: &["DISTROBOX_ENTER_PATH", "CONTAINER_ID", "NAME"], ..Watch::NONE }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		Self::name(cx).map_or(Out::Hidden, |name| segment("", COLOR1, "yellow", "TOOLBOX_ICON", name))
	}

	fn sample(&self) -> Out {
		segment(
			"",
			COLOR1,
			"yellow",
			"TOOLBOX_ICON",
			stencil_i18n::tr!("environment_preview.fedora_toolbox_40"),
		)
	}
}

/// `per_directory_history`: whether oh-my-zsh's per-directory-history uses the
/// global or the directory's history.
pub struct PerDirectoryHistory;

/// The `per_directory_history` segment.
static PER_DIRECTORY_HISTORY: PerDirectoryHistory = PerDirectoryHistory;

impl PerDirectoryHistory {
	/// The segment for the global (`true`) or local history.
	fn draw(global: bool) -> Out {
		if global {
			segment("GLOBAL", "3", COLOR1, "HISTORY_ICON", stencil_i18n::tr!("environment.global"))
		} else {
			segment("LOCAL", "5", COLOR1, "HISTORY_ICON", stencil_i18n::tr!("environment.local"))
		}
	}
}

impl Segment for PerDirectoryHistory {
	fn name(&self) -> &'static str {
		"per_directory_history"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.per_directory_history")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.whether_oh_my_zsh_s_per_directory_history_uses_the_global_or")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch {
			env: &["PER_DIRECTORY_HISTORY_TOGGLE", "_per_directory_history_is_global"],
			..Watch::NONE
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if var(cx, "PER_DIRECTORY_HISTORY_TOGGLE").is_none() {
			return Out::Hidden;
		}
		Self::draw(cx.env("_per_directory_history_is_global") == Some("true"))
	}

	fn sample(&self) -> Out {
		Self::draw(false)
	}
}

/// `nordvpn`: p10k disabled this segment (romkatv/powerlevel10k#2860,
/// `prompt_nordvpn` returns before doing anything), so, as in zsh, it never
/// draws; it exists so layouts naming it stay valid. Its sample is what p10k
/// drew while connected.
pub struct Nordvpn;

/// The `nordvpn` segment.
static NORDVPN: Nordvpn = Nordvpn;

impl Segment for Nordvpn {
	fn name(&self) -> &'static str {
		"nordvpn"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.nordvpn")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.the_nordvpn_server_while_connected_never_shown_as_powerlevel")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch::NONE
	}

	fn compute(&self, _cx: &Cx<'_>) -> Out {
		Out::Hidden
	}

	fn sample(&self) -> Out {
		segment(
			"CONNECTED",
			"blue",
			"white",
			"NORDVPN_ICON",
			stencil_i18n::tr!("environment_preview.us8731_nordvpn_com"),
		)
	}
}

/// `todo`: the todo.txt task count (`filtered/total` when they differ).
pub struct Todo;

/// The `todo` segment.
static TODO: Todo = Todo;

/// Prints the `TODO_FILE` of the todo.txt config `$1`, run as `bash -c SCRIPT
/// TODO_SH CONFIG` (p10k's init sources the config the same way, with `$0` the
/// todo.sh binary).
const TODO_FILE_SCRIPT: &str =
	r#"source "$1" >/dev/null 2>&1 </dev/null; printf "%s" "$TODO_FILE""#;

/// The `filtered` and `total` counts in the last line of `todo.sh -p ls`
/// (`TODO: 3 of 5 tasks shown`).
fn todo_counts(listing: &str) -> Option<(u64, u64)> {
	let last = listing.rsplit('\n').next()?;
	let rest = last.strip_prefix("TODO: ")?;
	let (filtered, rest) = rest.split_once(" of ")?;
	let (total, _) = rest.split_once(' ')?;
	let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
	(digits(filtered) && digits(total))
		.then(|| Some((filtered.parse().ok()?, total.parse().ok()?)))?
}

/// The todo segment for these counts.
fn todo_draw(filtered: u64, total: u64) -> Out {
	// p10k's TODO_HIDE_ZERO_TOTAL and TODO_HIDE_ZERO_FILTERED default to off:
	// zero counts show.
	let text = if total == filtered {
		total.to_string()
	} else {
		format!("{filtered}/{total}")
	};
	segment("", "grey50", COLOR1, "TODO_ICON", text)
}

impl Todo {
	/// The todo.txt CLI (`todo.sh` or `todo-txt`), its name, and the global
	/// config it falls back to.
	fn command(cx: &Cx<'_>) -> Option<(PathBuf, &'static str, &'static str)> {
		[("todo.sh", "/etc/todo/config"), ("todo-txt", "/etc/todo-txt/config")]
			.into_iter()
			.find_map(|(name, global)| cx.which(name).map(|path| (path, name, global)))
	}

	/// The config todo.sh reads: the first that exists of `TODOTXT_CFG_FILE`,
	/// `~/.todo/config`, `~/todo.cfg`, `~/.todo.cfg`,
	/// `$XDG_CONFIG_HOME/todo/config`, `todo.cfg` beside the binary and the
	/// global config.
	fn config(cx: &Cx<'_>, command: &Path, global: &str) -> Option<PathBuf> {
		let home = cx.home();
		let config_home = var(cx, "XDG_CONFIG_HOME")
			.map(PathBuf::from)
			.or_else(|| in_home(cx, ".config"));
		let candidates = [
			var(cx, "TODOTXT_CFG_FILE").map(PathBuf::from),
			home.map(|h| h.join(".todo/config")),
			home.map(|h| h.join("todo.cfg")),
			home.map(|h| h.join(".todo.cfg")),
			config_home.map(|d| d.join("todo/config")),
			command.parent().map(|d| d.join("todo.cfg")),
			Some(PathBuf::from(var(cx, "TODOTXT_GLOBAL_CFG_FILE").unwrap_or(global))),
		];
		// Reading through cx records every candidate: creating an earlier one
		// later recomputes.
		candidates
			.into_iter()
			.flatten()
			.find(|path| cx.read(path).is_some())
	}
}

impl Segment for Todo {
	fn name(&self) -> &'static str {
		"todo"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.todo_txt")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.how_many_todo_txt_tasks_there_are_shown_total_when_filtered_")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch {
			env: &[
				"TODOTXT_CFG_FILE",
				"TODOTXT_GLOBAL_CFG_FILE",
				"XDG_CONFIG_HOME",
				"TODO_DIR",
				"TODO_FILE",
			],
			prompt: true,
			..Watch::NONE
		}
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		let Some((command, name, global)) = Self::command(cx) else {
			return Out::Hidden;
		};
		let Some(config) = Self::config(cx, &command, global) else {
			return Out::Hidden;
		};
		let (Some(command_arg), Some(config_arg)) = (command.to_str(), config.to_str()) else {
			return Out::Hidden;
		};
		let Some(file) = cx
			.run_keyed("bash", &["-c", TODO_FILE_SCRIPT, command_arg, config_arg], &[&config])
			.filter(|file| !file.is_empty())
		else {
			return Out::Hidden;
		};
		let file = expand_tilde(&file, cx.home());
		if cx.read(&file).is_none() {
			return Out::Hidden;
		}
		cx.run_keyed(name, &["-p", "ls"], &[&file])
			.and_then(|listing| todo_counts(&listing))
			.map_or(Out::Hidden, |(filtered, total)| todo_draw(filtered, total))
	}

	fn sample(&self) -> Out {
		todo_draw(3, 5)
	}
}

/// `timewarrior`: the tags of the running timewarrior interval.
pub struct Timewarrior;

/// The `timewarrior` segment.
static TIMEWARRIOR: Timewarrior = Timewarrior;

/// The tags of a timewarrior data file whose last line is an open interval
/// (`inc 20261006T081500Z # tag "two"`): the text after `#`, trimmed of spaces;
/// None when nothing runs.
fn running_tags(data: &str) -> Option<String> {
	let last = data.trim_end_matches('\n').rsplit('\n').next()?;
	let rest = last.strip_prefix("inc ")?;
	// zsh's `[^ ]## (| #\#(*))`: the start, then nothing or spaces, `#` and the
	// tags.
	let run = rest.find(' ').unwrap_or(rest.len());
	if run == 0 {
		return None;
	}
	let tags = if run == rest.len() {
		""
	} else if let Some(tags) = rest[run..].trim_start_matches(' ').strip_prefix('#') {
		tags
	} else {
		// zsh backtracks into the start, leaving at least one character before
		// `#`.
		let hash = rest[..run].rfind('#').filter(|&at| at > 0)?;
		&rest[hash + 1..]
	};
	Some(tags.trim_matches(' ').to_owned())
}

/// The timewarrior segment for these tags.
fn timewarrior_draw(tags: &str) -> Out {
	segment("", "grey", "255", "TIMEWARRIOR_ICON", tags)
}

impl Timewarrior {
	/// Timewarrior's data directory: `$TIMEWARRIORDB/data`,
	/// `~/.timewarrior/data` or `${XDG_DATA_HOME:-~/.local/share}/timewarrior/
	/// data`.
	fn data_dir(cx: &Cx<'_>) -> Option<PathBuf> {
		let db = match var(cx, "TIMEWARRIORDB") {
			Some(db) => PathBuf::from(db),
			None => match in_home(cx, ".timewarrior").filter(|dir| dir.is_dir()) {
				Some(dir) => dir,
				None => var(cx, "XDG_DATA_HOME")
					.map(PathBuf::from)
					.or_else(|| in_home(cx, ".local/share"))?
					.join("timewarrior"),
			},
		};
		Some(db.join("data"))
	}

	/// The newest monthly data file (`2026-10.data`): the greatest
	/// `<digits>-<digits>.data` name.
	fn newest_file(dir: &Path) -> Option<PathBuf> {
		let monthly = |name: &str| {
			name
				.strip_suffix(".data")
				.and_then(|stem| stem.split_once('-'))
				.is_some_and(|(a, b)| {
					[a, b]
						.iter()
						.all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
				})
		};
		std::fs::read_dir(dir)
			.ok()?
			.flatten()
			.filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
			.filter_map(|entry| entry.file_name().into_string().ok())
			.filter(|name| monthly(name))
			.max()
			.map(|name| dir.join(name))
	}
}

impl Segment for Timewarrior {
	fn name(&self) -> &'static str {
		"timewarrior"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.timewarrior")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.the_tags_of_the_interval_timewarrior_is_tracking_hidden_whil")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch { env: &["TIMEWARRIORDB", "XDG_DATA_HOME"], prompt: true, ..Watch::NONE }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("timew").is_none() {
			return Out::Hidden;
		}
		let Some(dir) = Self::data_dir(cx) else {
			return Out::Hidden;
		};
		// A new month's file changes the directory.
		cx.depend(&dir);
		Self::newest_file(&dir)
			.and_then(|file| cx.read(&file))
			.and_then(|data| running_tags(&data))
			.map_or(Out::Hidden, |tags| timewarrior_draw(&tags))
	}

	fn sample(&self) -> Out {
		timewarrior_draw("stencil")
	}
}

/// `taskwarrior`: the overdue and pending task counts (`!overdue/pending`).
pub struct Taskwarrior {
	/// The counts of the last data seen, with when they go stale (p10k's
	/// taskwarrior cache).
	cache: Mutex<Option<TaskCounts>>,
}

/// The `taskwarrior` segment.
static TASKWARRIOR: Taskwarrior = Taskwarrior { cache: Mutex::new(None) };

/// The `rc.` overrides p10k passes to every `task` query.
const TASK_PLAIN: [&str; 2] = ["rc.color=0", "rc._forcecolor=0"];

/// Taskwarrior's counts for one state of its data.
#[derive(Clone, Debug, PartialEq)]
struct TaskCounts {
	/// The data they were counted from: the data files' and taskrc's stats,
	/// TASKRC and TASKDATA.
	key:      TaskKey,
	/// `task +OVERDUE count`, when positive.
	overdue:  Option<String>,
	/// `task +PENDING count`, when positive.
	pending:  Option<String>,
	/// The epoch second the next pending task falls due (0 = none): the counts
	/// are stale from then on.
	next_due: i64,
}

/// What taskwarrior's counts depend on.
#[derive(Clone, Debug, PartialEq)]
struct TaskKey {
	/// Each data file and taskrc with its mtime and size (None = missing).
	files:    Vec<(PathBuf, Option<(SystemTime, u64)>)>,
	taskrc:   Option<String>,
	taskdata: Option<String>,
}

/// `path`'s mtime and size, None when it is missing.
fn stat(path: &Path) -> Option<(SystemTime, u64)> {
	let meta = std::fs::metadata(path).ok()?;
	Some((meta.modified().ok()?, meta.len()))
}

/// The data directory in `task show data.location`: the one `data.location`
/// line's value, `~` expanded.
fn task_data_dir(show: &str, home: Option<&Path>) -> Option<PathBuf> {
	let mut dirs = show.lines().filter_map(|line| {
		let rest = line.strip_prefix("data.location")?;
		let dir = rest.trim_start();
		(dir.len() < rest.len() && !dir.is_empty()).then_some(dir)
	});
	let dir = dirs.next()?;
	dirs.next().is_none().then(|| expand_tilde(dir, home))
}

/// A `task … count` output when it is a positive count (zsh's `<1->`).
fn positive_count(text: &str) -> Option<String> {
	(!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && text.bytes().any(|b| b != b'0'))
		.then(|| text.to_owned())
}

/// The earliest due date in a list of `due.epoch` values, pushed a minute ahead
/// when it already passed (p10k's `_p9k_taskwarrior_init_data`); 0 when the
/// list is empty or holds anything but numbers.
fn next_due(list: &str, now: i64) -> i64 {
	let number = |word: &str| {
		let digits = word.strip_prefix('-').unwrap_or(word);
		let (int, frac) = digits.split_once('.').unwrap_or((digits, "0"));
		let all = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
		(all(int) && all(frac))
			.then(|| word.parse::<f64>().ok())
			.flatten()
	};
	let words: Vec<&str> = list.split_whitespace().collect();
	let Some(numbers) = words
		.iter()
		.map(|word| number(word))
		.collect::<Option<Vec<f64>>>()
	else {
		return 0;
	};
	match numbers.into_iter().reduce(f64::min) {
		Some(due) if (due as i64) > now => due as i64,
		Some(_) => now + 60,
		None => 0,
	}
}

/// The taskwarrior segment for these counts; None without any.
fn taskwarrior_draw(overdue: Option<&str>, pending: Option<&str>) -> Out {
	let text = match (overdue, pending) {
		(Some(overdue), Some(pending)) => format!("!{overdue}/{pending}"),
		(Some(overdue), None) => format!("!{overdue}"),
		(None, Some(pending)) => pending.to_owned(),
		(None, None) => return Out::Hidden,
	};
	segment("", "6", COLOR1, "TASKWARRIOR_ICON", text)
}

impl Taskwarrior {
	/// Counts pending and overdue tasks with `task`, and when the next pending
	/// task falls due.
	fn count(cx: &Cx<'_>, key: TaskKey, now: i64) -> TaskCounts {
		let count = |tag: &str| {
			let args = [tag, "count", TASK_PLAIN[0], TASK_PLAIN[1]];
			cx.run_fresh("task", &args, TOOL_TIMEOUT)
				.and_then(|out| positive_count(&out))
		};
		let overdue = count("+OVERDUE");
		let pending = count("+PENDING");
		let number = |count: &Option<String>| {
			count
				.as_deref()
				.and_then(|c| c.parse::<u64>().ok())
				.unwrap_or(0)
		};
		let next = if number(&pending) > number(&overdue) {
			let args = [
				"+PENDING",
				"-OVERDUE",
				"list",
				"rc.verbose=nothing",
				TASK_PLAIN[0],
				TASK_PLAIN[1],
				"rc.report.list.labels=",
				"rc.report.list.columns=due.epoch",
			];
			cx.run_fresh("task", &args, TOOL_TIMEOUT)
				.map_or_default(|list| next_due(&list, now))
		} else {
			0
		};
		TaskCounts { key, overdue, pending, next_due: next }
	}
}

impl Segment for Taskwarrior {
	fn name(&self) -> &'static str {
		"taskwarrior"
	}

	fn title(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.taskwarrior")
	}

	fn about(&self) -> std::borrow::Cow<'static, str> {
		stencil_i18n::tr!("environment.taskwarrior_s_overdue_and_pending_task_counts_overdue_pendin")
	}

	fn family(&self) -> Family {
		Family::Environment
	}

	fn watch(&self) -> Watch {
		Watch { env: &["TASKRC", "TASKDATA"], prompt: true, ..Watch::NONE }
	}

	fn compute(&self, cx: &Cx<'_>) -> Out {
		if cx.which("task").is_none() {
			return Out::Hidden;
		}
		let taskrc =
			var(cx, "TASKRC").map_or_else(|| in_home(cx, ".taskrc"), |rc| Some(PathBuf::from(rc)));
		let Some(taskrc) = taskrc else {
			return Out::Hidden;
		};
		let mut show_args = vec!["show", "data.location"];
		show_args.extend(TASK_PLAIN);
		let Some(dir) = cx
			.run_keyed("task", &show_args, &[&taskrc])
			.and_then(|show| task_data_dir(&show, cx.home()))
		else {
			return Out::Hidden;
		};
		let files = [
			dir.join("pending.data"),
			dir.join("completed.data"),
			dir.join("taskchampion.sqlite3"),
			taskrc,
		];
		for file in &files {
			cx.depend(file);
		}
		let key = TaskKey {
			files:    files
				.iter()
				.map(|path| (path.clone(), stat(path)))
				.collect(),
			taskrc:   cx.env("TASKRC").map(str::to_owned),
			taskdata: cx.env("TASKDATA").map(str::to_owned),
		};
		let now = now();
		let cached = self
			.cache
			.lock()
			.clone()
			.filter(|counts| counts.key == key && (counts.next_due == 0 || counts.next_due > now));
		let counts = cached.unwrap_or_else(|| {
			let counts = Self::count(cx, key, now);
			*self.cache.lock() = Some(counts.clone());
			counts
		});
		taskwarrior_draw(counts.overdue.as_deref(), counts.pending.as_deref())
	}

	fn sample(&self) -> Out {
		taskwarrior_draw(Some("1"), Some("4"))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::testing::Fixture;

	/// The one generic segment of `out`.
	fn one(out: Out) -> Generic {
		match out {
			Out::Segments(mut segments) if segments.len() == 1 => segments.remove(0),
			other => panic!("expected one segment, got {other:?}"),
		}
	}

	/// A generic segment with these fields.
	fn generic(state: &str, bg: &str, fg: &str, icon: &str, content: &str) -> Generic {
		Generic {
			state:   state.into(),
			bg:      bg.into(),
			fg:      fg.into(),
			icon:    icon.into(),
			content: content.into(),
			tone:    String::new(),
		}
	}

	/// `seg` computed in a scratch directory with these shell variables.
	fn compute(seg: &dyn Segment, env: &[(&str, &str)]) -> Out {
		let dir = tempfile::tempdir().unwrap();
		Fixture::new(dir.path(), env).compute(seg)
	}

	#[test]
	fn markers_show_while_their_variable_is_set() {
		assert_eq!(compute(&RANGER, &[]), Out::Hidden);
		assert_eq!(
			one(compute(&RANGER, &[("RANGER_LEVEL", "2")])),
			generic("", "0", "yellow", "RANGER_ICON", "2")
		);
		assert_eq!(
			one(compute(&YAZI, &[("YAZI_LEVEL", "1")])),
			generic("", "0", "yellow", "YAZI_ICON", "1")
		);
		assert_eq!(one(compute(&NNN, &[("NNNLVL", "3")])), generic("", "6", "0", "NNN_ICON", "3"));
		assert_eq!(one(compute(&LF, &[("LF_LEVEL", "1")])), generic("", "6", "0", "LF_ICON", "1"));
		assert_eq!(
			one(compute(&XPLR, &[("XPLR_PID", "4242")])),
			generic("", "6", "0", "XPLR_ICON", "")
		);
		assert_eq!(
			one(compute(&VIM_SHELL, &[("VIMRUNTIME", "/usr/share/vim")])),
			generic("", "green", "0", "VIM_ICON", "")
		);
		assert_eq!(
			one(compute(&MIDNIGHT_COMMANDER, &[("MC_TMPDIR", "/tmp/mc-me")])),
			generic("", "0", "yellow", "MIDNIGHT_COMMANDER_ICON", "")
		);
		assert_eq!(
			one(compute(&CHEZMOI_SHELL, &[("CHEZMOI", "1")])),
			generic("", "blue", "0", "CHEZMOI_ICON", "")
		);
	}

	#[test]
	fn nesting_level_zero_hides_nnn_and_lf_only() {
		assert_eq!(compute(&NNN, &[("NNNLVL", "0")]), Out::Hidden);
		assert_eq!(compute(&LF, &[("LF_LEVEL", "0")]), Out::Hidden);
		assert_eq!(compute(&LF, &[("LF_LEVEL", "")]), Out::Hidden);
		assert_eq!(one(compute(&RANGER, &[("RANGER_LEVEL", "0")])).content, "0");
	}

	#[test]
	fn nix_shell_shows_pure_or_impure() {
		assert_eq!(compute(&NIX_SHELL, &[]), Out::Hidden);
		assert_eq!(compute(&NIX_SHELL, &[("IN_NIX_SHELL", "0")]), Out::Hidden);
		assert_eq!(
			one(compute(&NIX_SHELL, &[("IN_NIX_SHELL", "pure")])),
			generic("", "4", "0", "NIX_SHELL_ICON", "pure")
		);
		assert_eq!(one(compute(&NIX_SHELL, &[("IN_NIX_SHELL", "impure")])).content, "impure");
		assert_eq!(one(compute(&NIX_SHELL, &[("IN_NIX_SHELL", "1")])).content, "");
	}

	#[test]
	fn containerenv_names_the_toolbox() {
		let env = "engine=\"podman-4.9\"\nname=\"fedora-toolbox-40\"\nid=\"abc\"\n";
		assert_eq!(containerenv_name(env).as_deref(), Some("fedora-toolbox-40"));
		assert_eq!(containerenv_name("name='it'\\''s'\n").as_deref(), Some("it's"));
		assert_eq!(containerenv_name("name=a\nname=b\n"), None);
		assert_eq!(containerenv_name("name=\"\"\n"), None);
		assert_eq!(containerenv_name("engine=podman\n"), None);
	}

	#[test]
	fn distrobox_shows_its_container_matching_name() {
		if Path::new(CONTAINERENV).exists() {
			// Running in a container: its own name wins, as in zsh.
			return;
		}
		let entered =
			[("DISTROBOX_ENTER_PATH", "/usr/bin/distrobox-enter"), ("CONTAINER_ID", "dev-arch")];
		assert_eq!(compute(&TOOLBOX, &[("CONTAINER_ID", "dev-arch")]), Out::Hidden);
		assert_eq!(
			one(compute(&TOOLBOX, &entered)),
			generic("", "0", "yellow", "TOOLBOX_ICON", "dev-arch")
		);
		let named = [entered[0], entered[1], ("NAME", "dev")];
		assert_eq!(one(compute(&TOOLBOX, &named)).content, "dev-arch");
		let other = [entered[0], entered[1], ("NAME", "work")];
		assert_eq!(compute(&TOOLBOX, &other), Out::Hidden);
	}

	#[test]
	fn per_directory_history_shows_global_or_local() {
		assert_eq!(compute(&PER_DIRECTORY_HISTORY, &[]), Out::Hidden);
		let toggle = ("PER_DIRECTORY_HISTORY_TOGGLE", "^G");
		assert_eq!(
			one(compute(&PER_DIRECTORY_HISTORY, &[toggle])),
			generic("LOCAL", "5", "0", "HISTORY_ICON", "local")
		);
		assert_eq!(
			one(compute(&PER_DIRECTORY_HISTORY, &[
				toggle,
				("_per_directory_history_is_global", "true")
			])),
			generic("GLOBAL", "3", "0", "HISTORY_ICON", "global")
		);
	}

	#[test]
	fn nordvpn_never_draws() {
		assert_eq!(compute(&NORDVPN, &[("NORDVPN", "1")]), Out::Hidden);
		assert_eq!(one(NORDVPN.sample()).state, "CONNECTED");
	}

	#[test]
	fn todo_counts_read_the_summary_line() {
		assert_eq!(todo_counts("1 a\n2 b\n--\nTODO: 2 of 2 tasks shown"), Some((2, 2)));
		assert_eq!(todo_counts("--\nTODO: 0 of 5 tasks shown"), Some((0, 5)));
		assert_eq!(todo_counts("TODO: 2 of 2 tasks shown\nextra"), None);
		assert_eq!(todo_counts("TODO: x of 2 tasks shown"), None);
		assert_eq!(one(todo_draw(2, 2)), generic("", "grey50", "0", "TODO_ICON", "2"));
		assert_eq!(one(todo_draw(1, 3)).content, "1/3");
		assert_eq!(one(todo_draw(0, 0)).content, "0");
	}

	#[test]
	fn timewarrior_tags_come_from_an_open_interval() {
		assert_eq!(
			running_tags("inc 20261006T081500Z # stencil \"code review\"\n").as_deref(),
			Some("stencil \"code review\"")
		);
		assert_eq!(running_tags("inc 20261006T081500Z\n\n").as_deref(), Some(""));
		assert_eq!(running_tags("inc 20261006T081500Z   #   a  ").as_deref(), Some("a"));
		// zsh's greedy start takes a `#` without a space before it, and
		// backtracks to one only when it must.
		assert_eq!(running_tags("inc 20261006T081500Z#x").as_deref(), Some(""));
		assert_eq!(running_tags("inc 20261006T081500Z#x - y").as_deref(), Some("x - y"));
		assert_eq!(running_tags("inc 20261006T081500Z - 20261006T091500Z # done"), None);
		assert_eq!(
			running_tags("inc 20261005T081500Z # a\ninc 20261006T081500Z - 20261006T091500Z"),
			None
		);
		assert_eq!(running_tags(""), None);
	}

	#[test]
	fn timewarrior_backtracks_past_whole_characters() {
		assert_eq!(running_tags("inc é x"), None);
		assert_eq!(running_tags("inc #tag x"), None, "an interval needs a start");
		assert_eq!(running_tags("inc é#réunion x").as_deref(), Some("réunion x"));
	}

	#[test]
	fn task_queries_parse_like_p10k() {
		let home = Path::new("/home/me");
		assert_eq!(task_data_dir("\ndata.location  ~/.task\n", Some(home)), Some(home.join(".task")));
		assert_eq!(
			task_data_dir("data.location /var/tasks", Some(home)),
			Some(PathBuf::from("/var/tasks"))
		);
		assert_eq!(task_data_dir("data.location\n", Some(home)), None);
		assert_eq!(task_data_dir("data.location a\ndata.location b", Some(home)), None);
		assert_eq!(positive_count("12"), Some("12".into()));
		assert_eq!(positive_count("0"), None);
		assert_eq!(positive_count("No matches."), None);
		assert_eq!(next_due("2000 1500.5 3000", 1000), 1500);
		assert_eq!(next_due("900", 1000), 1060);
		assert_eq!(next_due("", 1000), 0);
		assert_eq!(next_due("2000 soon", 1000), 0);
		assert_eq!(
			one(taskwarrior_draw(Some("1"), Some("4"))),
			generic("", "6", "0", "TASKWARRIOR_ICON", "!1/4")
		);
		assert_eq!(one(taskwarrior_draw(None, Some("4"))).content, "4");
		assert_eq!(one(taskwarrior_draw(Some("2"), None)).content, "!2");
		assert_eq!(taskwarrior_draw(None, None), Out::Hidden);
	}

	#[test]
	fn samples_draw() {
		for seg in all() {
			assert_eq!(seg.family(), Family::Environment);
			assert!(matches!(seg.sample(), Out::Segments(_)), "{}", seg.name());
		}
	}

	/// Tool fixtures run shell scripts.
	#[cfg(unix)]
	mod tools {
		use std::os::unix::fs::PermissionsExt;

		use super::*;

		/// A home directory with a `bin` of fake tools on PATH.
		struct Home {
			dir: tempfile::TempDir,
		}

		impl Home {
			fn new() -> Self {
				let home = Self { dir: tempfile::tempdir().unwrap() };
				std::fs::create_dir(home.path("bin")).unwrap();
				home
			}

			fn path(&self, rest: &str) -> PathBuf {
				self.dir.path().join(rest)
			}

			/// Writes `rest` (creating its directories).
			fn file(&self, rest: &str, text: &str) {
				let path = self.path(rest);
				std::fs::create_dir_all(path.parent().unwrap()).unwrap();
				std::fs::write(path, text).unwrap();
			}

			/// Installs `bin/<name>` running this sh script.
			fn tool(&self, name: &str, script: &str) {
				let path = self.path(&format!("bin/{name}"));
				std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
				std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
			}

			/// `seg` computed with HOME and PATH set to this home, plus `env`.
			fn compute(&self, seg: &dyn Segment, env: &[(&str, &str)]) -> Out {
				let home = self.dir.path().to_str().unwrap().to_owned();
				let path = format!("{}:/bin:/usr/bin", self.path("bin").to_str().unwrap());
				let mut all = vec![("HOME", home.as_str()), ("PATH", path.as_str())];
				all.extend_from_slice(env);
				Fixture::new(self.dir.path(), &all).compute(seg)
			}
		}

		#[test]
		fn todo_counts_the_config_s_todo_file() {
			let home = Home::new();
			home.tool(
				"todo.sh",
				"[ \"$1 $2\" = '-p ls' ] || exit 1\necho '1 write tests'\necho --\necho 'TODO: 2 of 3 \
				 tasks shown'",
			);
			assert_eq!(home.compute(&TODO, &[]), Out::Hidden, "no config");
			home.file(
				".todo/config",
				"export TODO_DIR=\"$HOME/notes\"\nexport TODO_FILE=\"$TODO_DIR/todo.txt\"\n",
			);
			assert_eq!(home.compute(&TODO, &[]), Out::Hidden, "no todo file");
			home.file("notes/todo.txt", "write tests\nship\nrest\n");
			assert_eq!(one(home.compute(&TODO, &[])), generic("", "grey50", "0", "TODO_ICON", "2/3"));
		}

		#[test]
		fn todo_hides_without_todo_sh() {
			let home = Home::new();
			home.file(".todo/config", "export TODO_FILE=\"$HOME/todo.txt\"\n");
			home.file("todo.txt", "a\n");
			assert_eq!(home.compute(&TODO, &[]), Out::Hidden);
		}

		#[test]
		fn timewarrior_shows_the_running_interval_s_tags() {
			let home = Home::new();
			let db = home.path("tw");
			let db = db.to_str().unwrap();
			home.file("tw/data/2026-09.data", "inc 20260930T080000Z # old\n");
			home.file(
				"tw/data/2026-10.data",
				"inc 20261005T080000Z - 20261005T090000Z # a\ninc 20261006T081500Z # stencil review\n",
			);
			assert_eq!(home.compute(&TIMEWARRIOR, &[("TIMEWARRIORDB", db)]), Out::Hidden, "no timew");
			home.tool("timew", "exit 0");
			assert_eq!(
				one(home.compute(&TIMEWARRIOR, &[("TIMEWARRIORDB", db)])),
				generic("", "grey", "255", "TIMEWARRIOR_ICON", "stencil review")
			);
			home.file(
				"tw/data/2026-10.data",
				"inc 20261006T081500Z - 20261006T091500Z # stencil review\n",
			);
			assert_eq!(home.compute(&TIMEWARRIOR, &[("TIMEWARRIORDB", db)]), Out::Hidden, "stopped");
		}

		#[test]
		fn timewarrior_finds_its_xdg_data_directory() {
			let home = Home::new();
			home.tool("timew", "exit 0");
			home.file(".local/share/timewarrior/data/2026-10.data", "inc 20261006T081500Z\n");
			assert_eq!(one(home.compute(&TIMEWARRIOR, &[])).content, "");
		}

		#[test]
		fn taskwarrior_shows_overdue_and_pending_counts() {
			let home = Home::new();
			home.file(".taskrc", "data.location=~/tasks\n");
			home.file("tasks/pending.data", "[]\n");
			home.file("counts", "1 4\n");
			home.tool(
				"task",
				"read overdue pending < \"$HOME/counts\"\ncase \"$1 $2\" in\n'show data.location') \
				 printf 'data.location  %s\\n' '~/tasks' ;;\n'+OVERDUE count') echo \"$overdue\" \
				 ;;\n'+PENDING count') echo \"$pending\" ;;\n'+PENDING -OVERDUE') echo 4102444800 \
				 4102444900 ;;\n*) exit 1 ;;\nesac",
			);
			assert_eq!(
				one(home.compute(&TASKWARRIOR, &[])),
				generic("", "6", "0", "TASKWARRIOR_ICON", "!1/4")
			);
			// Unchanged data: the counts are not asked again.
			home.file("counts", "0 9\n");
			assert_eq!(one(home.compute(&TASKWARRIOR, &[])).content, "!1/4");
			// Changed data: counted again; no overdue tasks shows only the pending
			// count.
			home.file("tasks/pending.data", "[1]\n");
			assert_eq!(one(home.compute(&TASKWARRIOR, &[])).content, "9");
			home.file("counts", "0 0\n");
			home.file("tasks/pending.data", "[]\n");
			assert_eq!(home.compute(&TASKWARRIOR, &[]), Out::Hidden);
		}
	}
}

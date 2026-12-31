//! `tern __complete WORD…`: the candidates for the last word of a `tern`
//! command line.
//!
//! The shell integration (`lib/term/shell`) completes `tern` by asking the
//! Tern that started the shell ([`crate::settings::EXE_ENV`]), a build that
//! knows what it completes.
//!
//! The words are the line's after `tern`; the last is the word being
//! completed, empty for a new one (as are `""` and `''`: PowerShell 5 drops
//! empty arguments, so its completer quotes them). The answer is a line per
//! candidate, `GROUP\tWORD\tDESCRIPTION`, which the shell narrows to what was
//! typed, and at most one directive:
//!
//! | line | the shell |
//! |---|---|
//! | `:files` | also completes file names |
//! | `:dirs` | also completes directory names |
//! | `:line N` | completes the words from the `N`th on (from 0) as a command line of their own, and nothing else |
//!
//! [`ROOT`] is the command line a person types: what Tern runs for itself
//! (`tern sandbox`, `tern cloud`, `tern remote login`, `tern acp --typed=`)
//! is left out. Blocks, sessions and window keys come from the session daemon
//! when one runs; plugins, hosts and agents from this machine.

use std::{io, process::ExitCode};

use crate::daemon::{
	remote,
	script::{self, Script, Tree},
	wire::{ClientKind, Events},
};

/// A command, or one of a command's verbs (`tern plugin install`).
#[derive(Debug, PartialEq, Eq)]
struct Cmd {
	/// What is typed.
	name:     &'static str,
	/// What it does.
	about:    &'static str,
	/// Its flags; a verb also takes its command's (the window's own, on
	/// [`ROOT`], stay there).
	flags:    &'static [Flag],
	/// Its flags that do not carry over to verbs.
	local:    &'static [Flag],
	/// Its words, in order.
	args:     &'static [Arg],
	/// What every word after `args` is (`None`: there are none).
	rest:     Option<Arg>,
	/// Its verbs.
	verbs:    &'static [Self],
	/// The word the verbs take the place of: `send BLOCK keys …` has them
	/// second, `rename session …` first, instead of `rename TARGET NAME`.
	verbs_at: usize,
	/// What the words after `--` are (`None`: `--` is a word like any).
	dashes:   Option<Arg>,
	/// Its own word starts a command line: `tern ssh …` completes as `ssh …`.
	program:  bool,
}

/// A flag, `--name` or `--name VALUE`.
#[derive(Debug, PartialEq, Eq)]
struct Flag {
	/// What is typed.
	name:  &'static str,
	/// What it does.
	about: &'static str,
	/// What its value is; `None`: it takes none.
	value: Option<Arg>,
	/// It may be given more than once.
	many:  bool,
}

/// What a word can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arg {
	/// One of these words, each with what it means.
	Words(&'static [(&'static str, &'static str)]),
	/// Any of these words, separated by commas.
	List(&'static [(&'static str, &'static str)]),
	/// Event kinds, separated by commas (`tern events --filter`).
	Events,
	/// A block: its id, or `@focused`.
	Block,
	/// A session's name.
	Session,
	/// A session or a block.
	Target,
	/// A window's key.
	Window,
	/// An installed plugin's id.
	Plugin,
	/// A remote host: a saved one, or one `~/.ssh/config` names.
	Host,
	/// An agent `tern acp` knows.
	Agent,
	/// A page of the book (`tern docs`).
	Page,
	/// A file or a directory.
	Path,
	/// A directory.
	Dir,
	/// Anything: nothing to offer.
	Text,
	/// A command line of its own, from this word to the end.
	Line,
}

impl Cmd {
	/// What word `slot` (counting from 0, verbs aside) is.
	fn arg(&self, slot: usize) -> Option<Arg> {
		self.args.get(slot).copied().or(self.rest)
	}
}

/// Command `name`, doing `about`, without flags, words or verbs.
const fn cmd(name: &'static str, about: &'static str) -> Cmd {
	Cmd {
		name,
		about,
		flags: &[],
		local: &[],
		args: &[],
		rest: None,
		verbs: &[],
		verbs_at: 0,
		dashes: None,
		program: false,
	}
}

/// Flag `name`, doing `about`, without a value.
const fn flag(name: &'static str, about: &'static str) -> Flag {
	Flag { name, about, value: None, many: false }
}

/// Flag `name`, doing `about`, with a `value`.
const fn valued(name: &'static str, about: &'static str, value: Arg) -> Flag {
	Flag { name, about, value: Some(value), many: false }
}

/// The scripting commands' `--json`.
const JSON: Flag = flag("--json", "print what it found or did as JSON");
/// The scripting commands' `--window KEY`.
const WINDOW: Flag =
	valued("--window", "work on the sessions of the window with this key", Arg::Window);
/// A new block's directory.
const CWD: Flag = valued("--cwd", "start it in this directory", Arg::Dir);
/// A new block that stays.
const KEEP_OPEN: Flag = flag("--keep-open", "keep it once its program exits");
/// A new block whose success ends its session.
const END_ON_SUCCESS: Flag = flag("--end-on-success", "end its session once it exits 0");
/// How long a command waits.
const TIMEOUT: Flag = valued("--timeout", "give up after this many seconds", Arg::Text);
/// The scripting commands' flags, with a block's launch.
const SESSION_LAUNCH: &[Flag] = &[JSON, WINDOW, CWD, KEEP_OPEN, END_ON_SUCCESS];
const LAUNCH: &[Flag] = &[
	JSON,
	WINDOW,
	CWD,
	KEEP_OPEN,
	END_ON_SUCCESS,
	flag("--no-agent", "keep the command out of agent lists"),
];
/// The scripting commands' flags.
const SCRIPT: &[Flag] = &[JSON, WINDOW];

/// Where `split` and `--split` put a block.
const SIDES: &[(&str, &str)] = &[("right", "beside it, on the right"), ("down", "below it")];
/// Modifier names (`--mods`).
const MODS: &[(&str, &str)] = &[
	("ctrl", "Control"),
	("alt", "Option (Alt)"),
	("shift", "Shift"),
	("meta", "Command (Super)"),
	("hyper", "Hyper"),
];
/// Key names `tern send … keys` takes besides characters, each after
/// modifiers as in `ctrl+c`.
const KEYS: &[(&str, &str)] = &[
	("enter", "Return"),
	("escape", "Escape"),
	("tab", "Tab"),
	("space", "Space"),
	("backspace", "Backspace"),
	("delete", "Forward delete"),
	("insert", "Insert"),
	("up", "Up arrow"),
	("down", "Down arrow"),
	("left", "Left arrow"),
	("right", "Right arrow"),
	("home", "Home"),
	("end", "End"),
	("pageup", "Page Up"),
	("pagedown", "Page Down"),
	("menu", "Menu"),
];

/// `tern …`: a window, or a command.
static ROOT: Cmd = Cmd {
	flags: &[
		valued("--dir", "the directory a fresh session starts in", Arg::Dir),
		valued("-e", "open a tab running this command", Arg::Line),
		valued("--control", "also serve the automation endpoint (a socket or port)", Arg::Text),
		flag("--version", "this build's version and commit"),
		flag("--help", "how to use tern"),
	],
	rest: Some(Arg::Path),
	verbs: COMMANDS,
	..cmd("tern", "a window with a tab in DIR, or FILE in a tab")
};

/// What `tern` runs besides a window.
const COMMANDS: &[Cmd] = &[
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			valued("--split", "in a new block on this side", Arg::Words(SIDES)),
			flag("--tab", "in a new tab"),
			flag("--preview", "in the tab's preview block, keeping the focus"),
			flag("--wait", "return once every block it opened closes"),
		],
		rest: Some(Arg::Path),
		dashes: Some(Arg::Path),
		..cmd("open", "show files in file blocks beside this one")
	},
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			valued("--base", "the branch, tag or commit to compare with", Arg::Text),
			valued("--name", "a name for the review tab", Arg::Text),
			flag("--focus", "show the review tab and focus it"),
		],
		args: &[Arg::Dir],
		..cmd("review", "open a branch review against a base in a new tab")
	},
	Cmd { flags: SCRIPT, ..cmd("ls", "sessions, tabs and blocks") },
	Cmd { flags: SCRIPT, ..cmd("inspect", "sessions, every pane and every client") },
	Cmd {
		flags: SCRIPT,
		verbs: &[
			Cmd {
				flags: SESSION_LAUNCH,
				args: &[Arg::Text],
				dashes: Some(Arg::Line),
				..cmd("session", "a session with one tab")
			},
			Cmd {
				flags: &[
					JSON,
					WINDOW,
					flag("--create", "make the session when it is missing"),
					CWD,
					KEEP_OPEN,
					END_ON_SUCCESS,
					flag("--no-agent", "keep the command out of agent lists"),
				],
				args: &[Arg::Session],
				dashes: Some(Arg::Line),
				..cmd("tab", "a tab, in the session shown unless named")
			},
		],
		..cmd("new", "a session or a tab")
	},
	Cmd {
		flags: LAUNCH,
		args: &[Arg::Block, Arg::Words(SIDES)],
		dashes: Some(Arg::Line),
		..cmd("split", "a block beside a block")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block, Arg::Line],
		dashes: Some(Arg::Line),
		..cmd("run", "type a command and Enter in a block")
	},
	Cmd {
		flags: &[JSON, WINDOW, flag("--whole-tab", "move the block's whole tab (window KEY)")],
		args: &[Arg::Block],
		verbs: &[
			Cmd { args: &[Arg::Block], ..cmd("below", "below a block") },
			Cmd { args: &[Arg::Block], ..cmd("above", "above a block") },
			Cmd { args: &[Arg::Block], ..cmd("left-of", "left of a block") },
			Cmd { args: &[Arg::Block], ..cmd("right-of", "right of a block") },
			Cmd { args: &[Arg::Text], ..cmd("tab", "into its session's tab N") },
			cmd("new-tab", "out into a tab of its own"),
			Cmd { args: &[Arg::Window], ..cmd("window", "into a new tab of another window") },
		],
		verbs_at: 1,
		..cmd("move", "move a block")
	},
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			valued("--over", "float over this block", Arg::Block),
			valued(
				"--corner",
				"in this corner",
				Arg::Words(&[
					("tl", "top left"),
					("tr", "top right"),
					("bl", "bottom left"),
					("br", "bottom right"),
				]),
			),
		],
		args: &[Arg::Block],
		..cmd("pip", "float a block as a picture in picture")
	},
	Cmd {
		flags: SCRIPT,
		args: &[
			Arg::Block,
			Arg::Words(&[
				("left", "on the left"),
				("right", "on the right"),
				("up", "above"),
				("down", "below"),
			]),
		],
		..cmd("dock", "put a picture in picture back into the split")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block],
		..cmd("park", "take a block out of its tab, its program running")
	},
	Cmd {
		flags: &[JSON, WINDOW, flag("--no-focus", "leave the tab the window shows")],
		args: &[Arg::Block, Arg::Session],
		..cmd("unpark", "bring a parked block back in a tab of its own")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Target, Arg::Text],
		verbs: &[Cmd { args: &[Arg::Session, Arg::Text], ..cmd("session", "a session") }, Cmd {
			args: &[Arg::Block, Arg::Text],
			..cmd("tab", "a block's tab")
		}],
		..cmd("rename", "a session, or a block's tab")
	},
	Cmd { flags: SCRIPT, args: &[Arg::Block], ..cmd("focus", "show a block in its window") },
	Cmd { flags: SCRIPT, args: &[Arg::Block], ..cmd("close", "close a block") },
	Cmd {
		flags: SCRIPT,
		verbs: &[Cmd { args: &[Arg::Session], ..cmd("session", "a session and its programs") }],
		..cmd("kill", "end a session")
	},
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			valued(
				"--until",
				"until its program exits, prompts or is idle (idle=MS)",
				Arg::Words(&[
					("exit", "its program exits (the default)"),
					("prompt", "its shell prompts"),
				]),
			),
			TIMEOUT,
		],
		args: &[Arg::Block],
		..cmd("wait", "wait for a block, exiting with its program's status")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block, Arg::Words(&[("on", "keep it"), ("off", "close it as usual")])],
		..cmd("keep-open", "keep a block once its program exits")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block],
		..cmd("hibernate", "put a block to sleep, its program stopped until it wakes")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block],
		..cmd("wake", "run a sleeping block's program again")
	},
	Cmd {
		flags: SCRIPT,
		args: &[
			Arg::Block,
			Arg::Words(&[("on", "keep it awake"), ("off", "let it sleep when idle")]),
		],
		..cmd("keep-awake", "keep a block from going to sleep")
	},
	Cmd {
		flags: SCRIPT,
		args: &[Arg::Block],
		verbs: &[
			Cmd { rest: Some(Arg::Words(KEYS)), ..cmd("keys", "key combos, such as ctrl+c") },
			Cmd { rest: Some(Arg::Text), ..cmd("text", "type text") },
			Cmd { rest: Some(Arg::Text), ..cmd("paste", "paste text") },
			Cmd {
				flags: &[
					valued(
						"--button",
						"the button",
						Arg::Words(&[
							("left", "the left button"),
							("middle", "the middle button"),
							("right", "the right button"),
							("wheel-up", "the wheel, up"),
							("wheel-down", "the wheel, down"),
							("wheel-left", "the wheel, left"),
							("wheel-right", "the wheel, right"),
						]),
					),
					valued("--mods", "modifiers held, joined by +", Arg::Words(MODS)),
				],
				args: &[
					Arg::Words(&[
						("press", "press a button"),
						("release", "release a button"),
						("move", "move the pointer"),
					]),
					Arg::Text,
					Arg::Text,
				],
				..cmd("mouse", "a mouse action at a cell")
			},
		],
		verbs_at: 1,
		..cmd("send", "keys, text or the mouse to a block")
	},
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			flag("--html", "as HTML"),
			flag("--ansi", "with its escape sequences"),
			flag("--scrollback", "with the scrollback"),
			flag("--surfaces", "with surfaces' text"),
		],
		args: &[Arg::Block],
		..cmd("capture", "a block's screen as text")
	},
	Cmd { flags: SCRIPT, args: &[Arg::Block], ..cmd("process", "a block's processes") },
	Cmd {
		flags: SCRIPT,
		local: &[flag("--all-windows", "the agents of every window")],
		verbs: &[
			Cmd {
				flags: &[valued("--last", "how many messages", Arg::Text)],
				args: &[Arg::Block],
				..cmd("transcript", "the last messages of an agent's conversation")
			},
			Cmd {
				flags: &[
					valued(
						"--until",
						"until it is in one of these states, joined by commas",
						Arg::List(&[
							("idle", "it is idle (the default)"),
							("waiting_input", "it needs your input"),
						]),
					),
					TIMEOUT,
				],
				args: &[Arg::Block],
				..cmd("wait", "wait until an agent is idle and print its last message")
			},
		],
		..cmd("agents", "a window's agents and their state")
	},
	Cmd {
		flags: &[JSON, WINDOW, valued("--filter", "only these kinds, joined by commas", Arg::Events)],
		..cmd("events", "the daemon's events as JSON lines")
	},
	Cmd {
		flags: &[
			JSON,
			WINDOW,
			valued("--project", "a .sqbpro project instead", Arg::Path),
			flag("--read-only", "open it read-only"),
			Flag { many: true, ..valued("--sql", "run this SQL file", Arg::Path) },
			valued("--table", "show this table in Browse", Arg::Text),
			Flag { many: true, ..valued("--import-csv", "import this CSV file", Arg::Path) },
			valued("--split", "in a new block on this side", Arg::Words(SIDES)),
			flag("--tab", "in a new tab"),
		],
		args: &[Arg::Path],
		..cmd("db", "a SQLite database in a database block")
	},
	Cmd {
		flags: &[JSON, WINDOW, TIMEOUT],
		args: &[Arg::Text],
		..cmd("browser", "a browser automation op (JSON) and its answer")
	},
	Cmd {
		flags: SCRIPT,
		verbs: &[
			cmd("list", "plugins, how they loaded, problems"),
			Cmd { args: &[Arg::Plugin], ..cmd("reload", "load every plugin again, or one") },
			cmd("dir", "where plugins are installed"),
			Cmd {
				flags: &[flag("--force", "replace an installed copy")],
				args: &[Arg::Dir],
				..cmd("install", "from a git URL or a directory")
			},
			Cmd { args: &[Arg::Plugin], ..cmd("remove", "uninstall a plugin") },
			Cmd { args: &[Arg::Dir], ..cmd("link", "use a plugin where it is") },
			Cmd { args: &[Arg::Plugin], ..cmd("unlink", "stop using a linked plugin") },
			Cmd { args: &[Arg::Dir], ..cmd("types", "write DIR/tern.d.luau for luau-lsp") },
			Cmd {
				flags: &[valued("--out", "write the shots here", Arg::Dir)],
				args: &[Arg::Dir],
				rest: Some(Arg::Path),
				..cmd("test", "run a package's scenarios headless")
			},
		],
		..cmd("plugin", "manage plugins")
	},
	Cmd { flags: &[JSON], ..cmd("restart", "restart Tern as installed now") },
	Cmd {
		flags: &[JSON],
		rest: Some(Arg::Window),
		..cmd("reopen", "open again a window whose sessions Tern keeps")
	},
	cmd("quick", "show the quick terminal, or hide it while it has focus"),
	Cmd { rest: Some(Arg::Text), ..cmd("copy", "text to the clipboard of the machine you sit at") },
	Cmd {
		flags: &[JSON],
		rest: Some(Arg::Path),
		..cmd("download", "files of this host to the Downloads folder of the machine you sit at")
	},
	Cmd {
		flags: &[JSON],
		args: &[Arg::Dir],
		..cmd("upload", "files of the machine you sit at into a folder of this host")
	},
	Cmd {
		flags: &[JSON, WINDOW],
		args: &[Arg::Dir],
		..cmd("record", "record this window's session into a folder (`stop` ends it)")
	},
	Cmd { flags: &[JSON], ..cmd("whoami", "the identity chain of this pane") },
	#[cfg(unix)]
	Cmd { program: true, ..cmd("ssh", "ssh, carrying Tern's terminfo entry to the host") },
	Cmd {
		program: true,
		..cmd("plain", "a command with its own terminal interface, not Tern's native one")
	},
	Cmd {
		flags: &[
			valued("--resume", "resume this session", Arg::Text),
			valued("--fork", "fork this session", Arg::Text),
			flag("--continue", "continue the last session"),
			flag("--sessions", "pick a session"),
			valued("--model", "with this model", Arg::Text),
			valued("--mode", "in this mode", Arg::Text),
			valued("--prompt", "send this prompt first", Arg::Text),
			Flag { many: true, ..valued("--add-dir", "let it use this directory too", Arg::Dir) },
		],
		args: &[Arg::Agent],
		..cmd("acp", "an agent's chat in this pane")
	},
	cmd("mcp", "the MCP server agents draft feedback to Tern with"),
	Cmd {
		flags: &[
			valued("--model", "with this model", Arg::Text),
			valued(
				"--thinking",
				"at this thinking level",
				Arg::Words(&[
					("off", "no thinking"),
					("minimal", "the least"),
					("low", "a little (the default)"),
					("medium", "some"),
					("high", "a lot"),
				]),
			),
		],
		rest: Some(Arg::Text),
		..cmd("ask", "ask omp a question in this pane (what a ? line runs)")
	},
	Cmd {
		flags: &[JSON, flag("--pane", "in a file block of the running Tern")],
		args: &[Arg::Page],
		verbs: &[Cmd {
			flags: &[valued("--limit", "at most this many hits", Arg::Text)],
			rest: Some(Arg::Text),
			..cmd("search", "the sections holding every word")
		}],
		..cmd("docs", "Tern's manual: the pages, a page, or a search")
	},
	Cmd { args: &[Arg::Text], ..cmd("perf", "where Tern's time went, from background profiling") },
	Cmd {
		args: &[Arg::Words(&[
			("issue", "something went wrong"),
			("feature", "request a feature"),
			("performance", "report slowness"),
		])],
		flags: &[
			valued("--message", "report text instead of standard input", Arg::Text),
			valued("--screenshot", "attach an image", Arg::Path),
			flag("--no-log", "omit Tern's recent log"),
			JSON,
		],
		..cmd("report", "send feedback to the Tern team")
	},
	Cmd {
		verbs: &[Cmd {
			flags: &[valued("--name", "save it under this name", Arg::Text)],
			args: &[Arg::Path],
			..cmd(
				"import",
				"a terminalcolors.com page, or a Ghostty or Alacritty scheme's URL or file",
			)
		}],
		..cmd("themes", "terminal color schemes as Tern themes")
	},
	Cmd {
		flags: &[
			valued("--socket", "listen on this socket", Arg::Path),
			flag("--login", "start it in the background unless it runs"),
		],
		..cmd("daemon", "the session daemon keeping programs alive between windows")
	},
	Cmd { verbs: REMOTE, ..cmd("remote", "serve sessions over the network, reach other hosts") },
	Cmd {
		verbs: &[Cmd {
			flags: &[
				valued("--listen", "on this ADDR:PORT", Arg::Text),
				valued("--token", "the token file", Arg::Path),
				valued("--assets", "the web client from this directory", Arg::Dir),
				Flag { many: true, ..valued("--allow-origin", "accept this origin", Arg::Text) },
				#[cfg(unix)]
				valued("--access", "the access policy file", Arg::Path),
			],
			..cmd("serve", "serve the web client and the daemon")
		}],
		..cmd("web", "the web client, for browsers")
	},
	Cmd {
		flags: &[
			valued("--control", "the endpoint of a window or serve", Arg::Text),
			valued("--file", "play this scenario file", Arg::Path),
		],
		rest: Some(Arg::Text),
		..cmd("ctl", "a control command for the window showing this pane")
	},
	Cmd {
		flags: &[
			valued("--out", "write them here", Arg::Dir),
			valued("--size", "at WxH[@SCALE]", Arg::Text),
			valued("--scale", "at this scale", Arg::Text),
			valued(
				"--theme",
				"in this theme",
				Arg::Words(&[("light", "light"), ("dark", "dark"), ("both", "each")]),
			),
			flag("--flat", "straight into --out"),
		],
		rest: Some(Arg::Path),
		..cmd("shot", "render scenarios offscreen to PNGs")
	},
	Cmd {
		flags: &[
			valued("--run", "run a trusted local production script with host access", Arg::Path),
			valued("--out", "write the video or image here", Arg::Path),
			valued("--still", "render one beat", Arg::Text),
			valued("--sheet", "render a sheet of comma-separated beats", Arg::Text),
			valued("--from", "start at this beat", Arg::Text),
			valued("--to", "stop at this beat", Arg::Text),
			valued("--plan", "write the resolved timeline", Arg::Path),
			valued("--cache", "reuse renders here", Arg::Dir),
			valued("--dir", "start Tern in this directory", Arg::Dir),
			flag("--fresh", "render without reusing cached takes"),
			flag("--recut", "keep matching captures from earlier builds"),
			flag("--draft", "render a quick preview"),
			flag("--mute", "omit the soundtrack"),
		],
		rest: Some(Arg::Path),
		..cmd("film", "render a Lua film or a local tern record session")
	},
	Cmd {
		flags: &[
			valued("--control", "on this endpoint", Arg::Text),
			valued("--out", "shots go here", Arg::Dir),
		],
		..cmd("serve", "a headless session for development")
	},
	Cmd {
		flags: &[
			valued("--out", "write it here", Arg::Dir),
			valued("--version", "this version", Arg::Text),
			valued("--exe", "this executable", Arg::Path),
			valued("--icns", "this icon", Arg::Path),
		],
		..cmd("bundle", "package Tern as an app bundle")
	},
	cmd("register", "make Tern the handler of its URL schemes and file types"),
	cmd("unregister", "undo register"),
	Cmd {
		args: &[Arg::Words(&[("dev", "the developer tooling")])],
		..cmd("help", "how to use tern")
	},
];

/// `tern remote`'s verbs.
const REMOTE: &[Cmd] = &[
	Cmd {
		flags: &[
			flag("--user", "serve your own sessions, not the system's"),
			valued("--listen", "on this ADDR:PORT", Arg::Text),
			valued("--access", "the access policy file", Arg::Path),
			valued("--authorized-keys", "the authorized keys file (with --user)", Arg::Path),
			valued("--state-dir", "keep its state here", Arg::Dir),
			valued(
				"--relay",
				"this relay (URL)",
				Arg::Words(&[("none", "no relay: direct connections only")]),
			),
			valued("--relay-ca", "trust this certificate for the relay", Arg::Path),
			flag("--no-stun", "ask no public STUN server for its address"),
			flag("--no-portmap", "ask the router for no port mapping"),
		],
		..cmd("serve", "the network service in front of session daemons")
	},
	Cmd {
		flags: &[
			flag("--user", "for you alone"),
			#[cfg(not(windows))]
			valued("--prefix", "install it under this directory", Arg::Dir),
			valued("--state-dir", "keep its state here", Arg::Dir),
			#[cfg(not(windows))]
			Flag { many: true, ..valued("--allow", "let this user in", Arg::Text) },
		],
		..cmd("install", "install the network service")
	},
	Cmd { args: &[Arg::Host], ..cmd("update", "update this machine's service, or a host's") },
	Cmd { args: &[Arg::Host, Arg::Text], ..cmd("trust", "pin a host's fingerprint") },
	Cmd { args: &[Arg::Host], ..cmd("setup", "set a host up over ssh") },
	Cmd {
		flags: &[Flag {
			many: true,
			..valued("--addr", "advertise this IP:PORT in the pairing code", Arg::Text)
		}],
		..cmd("pair", "a code that pairs a phone with this computer")
	},
	Cmd {
		flags: &[
			flag("--host", "check this machine's service instead"),
			#[cfg(not(windows))]
			valued(
				"--mode",
				"the service's kind",
				Arg::Words(&[("system", "the system service"), ("user", "a user's")]),
			),
			valued("--state-dir", "its state directory", Arg::Dir),
			valued("--access", "its access policy file", Arg::Path),
			valued("--key", "the key it should have (SHA256:…)", Arg::Text),
			valued("--user", "for this account", Arg::Text),
			valued("--authorized-keys", "its authorized keys file", Arg::Path),
			valued("--port", "on this port", Arg::Text),
		],
		args: &[Arg::Host],
		..cmd("doctor", "find out why a host can't be reached")
	},
	cmd("hosts", "the hosts you added"),
	Cmd { args: &[Arg::Host], ..cmd("forget", "forget a host you added") },
	Cmd { args: &[Arg::Host], ..cmd("windows", "a host's windows and what they run") },
	Cmd { args: &[Arg::Host, Arg::Text], ..cmd("attach", "show a host's running window in Tern") },
	cmd("discover", "hosts on your networks"),
];

/// What the word being completed can be.
#[derive(Debug, PartialEq, Eq)]
enum Want {
	/// A flag of these.
	Flag(Vec<&'static Flag>),
	/// A word: one of `verbs`, or an `arg`.
	Word {
		/// The verbs that fit here.
		verbs: &'static [Cmd],
		/// What else the word is.
		arg:   Option<Arg>,
	},
	/// A flag's value.
	Value(Arg),
	/// The words from this one on are a command line of their own.
	Line(usize),
}

/// Word `raw` as given: `""` and `''` are empty.
fn unquote(raw: &str) -> &str {
	if raw == "\"\"" || raw == "''" {
		""
	} else {
		raw
	}
}

/// What the last of `words` (the line's after `tern`) can be, and the window
/// key a `--window` before it names.
fn want(words: &[String]) -> (Want, Option<&str>) {
	let (current, done) = words
		.split_last()
		.map_or_default(|(current, done)| (unquote(current), done));
	let mut cmd: &'static Cmd = &ROOT;
	// The verbs given; the root's flags are the window's alone.
	let mut chain: Vec<&'static Cmd> = Vec::new();
	let mut slot = 0;
	let mut given: Vec<&str> = Vec::new();
	let mut window = None;
	let mut i = 0;
	while let Some(word) = done.get(i).map(|w| unquote(w)) {
		i += 1;
		if word == "--"
			&& let Some(arg) = cmd.dashes
		{
			return match arg {
				Arg::Line => (Want::Line(i), window),
				arg => (Want::Word { verbs: &[], arg: Some(arg) }, window),
			};
		}
		if word.len() > 1 && word.starts_with('-') {
			let name = word.split_once('=').map_or(word, |(name, _)| name);
			let Some(flag) = flags(&chain).into_iter().find(|f| f.name == name) else {
				continue;
			};
			given.push(flag.name);
			let Some(value) = flag.value.filter(|_| name.len() == word.len()) else {
				continue;
			};
			if value == Arg::Line {
				return (Want::Line(i), window);
			}
			match done.get(i) {
				None => return (Want::Value(value), window),
				Some(next) => {
					if flag.name == WINDOW.name {
						window = Some(unquote(next));
					}
					i += 1;
				},
			}
			continue;
		}
		if slot == cmd.verbs_at
			&& let Some(verb) = cmd.verbs.iter().find(|v| v.name == word)
		{
			if verb.program {
				return (Want::Line(i - 1), window);
			}
			cmd = verb;
			chain.push(verb);
			slot = 0;
			continue;
		}
		if cmd.arg(slot) == Some(Arg::Line) {
			return (Want::Line(i - 1), window);
		}
		slot += 1;
	}
	if current.starts_with('-') {
		let flags = flags(&chain)
			.into_iter()
			.filter(|f| f.many || !given.contains(&f.name))
			.collect();
		return (Want::Flag(flags), window);
	}
	let arg = cmd.arg(slot);
	if arg == Some(Arg::Line) {
		return (Want::Line(done.len()), window);
	}
	let verbs = if slot == cmd.verbs_at { cmd.verbs } else { &[] };
	(Want::Word { verbs, arg }, window)
}

/// The flags a command line of these verbs takes: theirs, or the window's
/// before any.
fn flags(chain: &[&'static Cmd]) -> Vec<&'static Flag> {
	match chain {
		[] => ROOT.flags.iter().collect(),
		[parents @ .., cmd] => parents
			.iter()
			.chain(std::iter::once(cmd))
			.flat_map(|cmd| cmd.flags)
			.chain(cmd.local)
			.collect(),
	}
}

/// What a candidate is, which shells show as its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
	/// A command or verb.
	Commands,
	/// A flag.
	Options,
	/// A value from a fixed set.
	Values,
	/// A block.
	Blocks,
	/// A session.
	Sessions,
	/// A window key.
	Windows,
	/// A plugin.
	Plugins,
	/// A remote host.
	Hosts,
	/// An ACP agent.
	Agents,
}

impl Group {
	/// The group's name: a zsh completion tag, which Tern's completion list
	/// reads for an icon (`commands`, `options`, `values`, `hosts`).
	const fn tag(self) -> &'static str {
		match self {
			Self::Commands => "commands",
			Self::Options => "options",
			Self::Values => "values",
			Self::Blocks => "blocks",
			Self::Sessions => "sessions",
			Self::Windows => "windows",
			Self::Plugins => "plugins",
			Self::Hosts => "hosts",
			Self::Agents => "agents",
		}
	}
}

/// A candidate.
#[derive(Debug, PartialEq, Eq)]
struct Item {
	/// Its group.
	group: Group,
	/// The word.
	word:  String,
	/// What it is.
	about: String,
}

/// Which names a shell completes besides the candidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paths {
	/// Files and directories.
	Files,
	/// Directories.
	Dirs,
}

/// What `tern __complete` prints.
#[derive(Debug, Default, PartialEq, Eq)]
struct Answer {
	/// The candidates, in order.
	items: Vec<Item>,
	/// File or directory names too.
	paths: Option<Paths>,
	/// The words from this one on are a command line of their own.
	line:  Option<usize>,
}

impl Answer {
	/// Adds a candidate.
	fn add(&mut self, group: Group, word: impl Into<String>, about: impl Into<String>) {
		self
			.items
			.push(Item { group, word: word.into(), about: about.into() });
	}

	/// Writes it as the module docs describe; a candidate whose word holds a
	/// tab or line break is left out, such characters in a description
	/// become spaces.
	fn write(&self, out: &mut impl io::Write) -> io::Result<()> {
		for item in &self.items {
			if item.word.chars().any(char::is_control) {
				continue;
			}
			let about: String = item
				.about
				.chars()
				.map(|c| if c.is_control() { ' ' } else { c })
				.collect();
			writeln!(out, "{}\t{}\t{about}", item.group.tag(), item.word)?;
		}
		match self.paths {
			Some(Paths::Files) => writeln!(out, ":files")?,
			Some(Paths::Dirs) => writeln!(out, ":dirs")?,
			None => {},
		}
		if let Some(at) = self.line {
			writeln!(out, ":line {at}")?;
		}
		Ok(())
	}
}

/// The candidates for `want`; `current` is the word being completed,
/// `window` the window key `--window` gave.
fn answer(want: Want, current: &str, window: Option<&str>) -> Answer {
	let mut answer = Answer::default();
	match want {
		Want::Flag(flags) => {
			for flag in flags {
				answer.add(Group::Options, flag.name, flag.about);
			}
		},
		Want::Word { verbs, arg } => {
			for verb in verbs {
				answer.add(Group::Commands, verb.name, verb.about);
			}
			if let Some(arg) = arg {
				offer(&mut answer, arg, current, window);
			}
		},
		Want::Value(arg) => offer(&mut answer, arg, current, window),
		Want::Line(at) => answer.line = Some(at),
	}
	answer
}

/// Adds what a word of kind `arg` can be.
fn offer(answer: &mut Answer, arg: Arg, current: &str, window: Option<&str>) {
	match arg {
		Arg::Words(words) => {
			for (word, about) in words {
				answer.add(Group::Values, *word, *about);
			}
		},
		Arg::List(words) => list(answer, current, words.iter().copied()),
		Arg::Events => list(answer, current, Events::names().map(|kind| (kind, ""))),
		Arg::Block | Arg::Session | Arg::Target | Arg::Window => {
			let connected = match window {
				Some(key) => Script::connect(key),
				None => Script::connect_here(),
			};
			// No daemon, no blocks.
			let Ok(script) = connected else {
				return;
			};
			let tree = script.tree();
			if matches!(arg, Arg::Session | Arg::Target) {
				sessions(answer, &tree);
			}
			if matches!(arg, Arg::Block | Arg::Target) {
				blocks(answer, &tree);
			}
			if arg == Arg::Window {
				windows(answer, &script);
			}
		},
		Arg::Plugin => {
			for plugin in crate::plugins::cli::local().plugins {
				answer.add(Group::Plugins, plugin.id, plugin.name);
			}
		},
		Arg::Host => hosts(answer),
		Arg::Agent => {
			for agent in crate::acp::agents() {
				answer.add(Group::Agents, agent.id, agent.name);
			}
		},
		Arg::Page => {
			for page in tern_docs::pages() {
				answer.add(Group::Values, page.path, page.title);
			}
		},
		Arg::Path => answer.paths = Some(Paths::Files),
		Arg::Dir => answer.paths = Some(Paths::Dirs),
		// The walk ends at a command line ([`want`]).
		Arg::Text | Arg::Line => {},
	}
}

/// Those of `words`, each with what it means, that `current` does not list
/// before its last comma, after the ones it does.
fn list<'a>(
	answer: &mut Answer,
	current: &str,
	words: impl IntoIterator<Item = (&'a str, &'static str)>,
) {
	let listed = current.rfind(',').map_or_default(|at| &current[..=at]);
	let taken: Vec<&str> = listed.split(',').map(str::trim).collect();
	for (word, about) in words {
		if !taken.contains(&word) {
			answer.add(Group::Values, format!("{listed}{word}"), about);
		}
	}
}

/// Every session in `tree`, by name.
fn sessions(answer: &mut Answer, tree: &Tree) {
	for session in &tree.sessions {
		let tabs = session.tabs.len();
		let about = if tabs == 1 {
			String::from("1 tab")
		} else {
			format!("{tabs} tabs")
		};
		answer.add(Group::Sessions, &session.name, about);
	}
}

/// `@focused` and every block in `tree`, by id, described by its label and
/// where it is.
fn blocks(answer: &mut Answer, tree: &Tree) {
	answer.add(Group::Blocks, script::FOCUSED, "the focused block of the tab shown");
	for session in &tree.sessions {
		for tab in &session.tabs {
			for block in &tab.blocks {
				let about = format!("{} ({} › tab {})", block.label(), session.name, tab.number);
				answer.add(Group::Blocks, block.id.to_string(), about);
			}
		}
		for block in &session.parked {
			let about = format!("{} ({} › parked)", block.label(), session.name);
			answer.add(Group::Blocks, block.id.to_string(), about);
		}
	}
	for block in &tree.detached {
		answer.add(Group::Blocks, block.id.to_string(), block.label());
	}
}

/// The keys of the windows `script`'s daemon serves, as `--window` takes
/// them.
fn windows(answer: &mut Answer, script: &Script) {
	let mut seen: Vec<&str> = Vec::new();
	let clients = script.inspect().clients;
	for client in &clients {
		let Some(key) = client.window.as_deref() else {
			continue;
		};
		if client.kind == ClientKind::Cli || seen.contains(&key) {
			continue;
		}
		seen.push(key);
		let about = if key.is_empty() {
			"the first window"
		} else {
			"a window"
		};
		answer.add(Group::Windows, script::spell_window(key), about);
	}
}

/// The hosts the user added, then those `~/.ssh/config` names.
fn hosts(answer: &mut Answer) {
	let mut seen: Vec<String> = Vec::new();
	for host in remote::hosts() {
		let spec = host.spec.to_string();
		answer.add(Group::Hosts, &spec, host.name.unwrap_or_default());
		seen.push(spec);
	}
	for host in stencil_net::proof::ssh_config::ssh_hosts(&crate::session::home_dir()) {
		if !seen.contains(&host) {
			answer.add(Group::Hosts, &host, "from ~/.ssh/config");
		}
	}
}

/// Runs `tern __complete WORD…` (the process's arguments).
pub fn main() -> ExitCode {
	let words: Vec<String> = std::env::args_os()
		.skip(2)
		.map(|arg| arg.to_string_lossy().into_owned())
		.collect();
	let current = words.last().map_or_default(|word| unquote(word));
	let (want, window) = want(&words);
	let answer = answer(want, current, window);
	// A shell that stopped reading has moved on.
	let _ = answer.write(&mut io::stdout().lock());
	ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
	use super::*;

	/// What the last of `line`'s words (split on spaces; a trailing space
	/// starts an empty one) can be.
	fn at(line: &str) -> Want {
		let words: Vec<String> = line.split(' ').map(str::to_owned).collect();
		want(&words).0
	}

	/// Command `name` of `cmds`.
	fn find(cmds: &'static [Cmd], name: &str) -> &'static Cmd {
		cmds
			.iter()
			.find(|c| c.name == name)
			.unwrap_or_else(|| panic!("no {name}"))
	}

	#[test]
	fn every_scripting_command_completes_with_every_flag_its_usage_names() {
		for name in crate::daemon::cli::COMMANDS {
			find(COMMANDS, name);
		}
		for (name, syntax) in crate::daemon::cli::SYNTAX {
			let cmd = find(COMMANDS, name);
			let mut all: Vec<&Flag> = cmd.flags.iter().collect();
			all.extend(cmd.local);
			all.extend(cmd.verbs.iter().flat_map(|verb| verb.flags));
			for (at, _) in syntax.match_indices("--") {
				let named: String = syntax[at..]
					.chars()
					.take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
					.collect();
				if named != "--" {
					assert!(all.iter().any(|f| f.name == named), "tern {name} {named}");
				}
			}
		}
	}

	#[test]
	fn the_first_word_is_a_command_or_a_path() {
		assert_eq!(at(""), Want::Word { verbs: COMMANDS, arg: Some(Arg::Path) });
		assert_eq!(at("src "), Want::Word { verbs: &[], arg: Some(Arg::Path) });
	}

	#[test]
	fn words_follow_the_command_and_its_verbs() {
		assert_eq!(at("split 12 "), Want::Word { verbs: &[], arg: Some(Arg::Words(SIDES)) });
		let send = find(COMMANDS, "send");
		assert_eq!(at("send "), Want::Word { verbs: &[], arg: Some(Arg::Block) });
		assert_eq!(at("send 12 "), Want::Word { verbs: send.verbs, arg: None });
		assert_eq!(at("send 12 keys ctrl+c "), Want::Word {
			verbs: &[],
			arg:   Some(Arg::Words(KEYS)),
		});
		let rename = find(COMMANDS, "rename");
		assert_eq!(at("rename "), Want::Word { verbs: rename.verbs, arg: Some(Arg::Target) });
		assert_eq!(at("rename session "), Want::Word { verbs: &[], arg: Some(Arg::Session) });
		assert_eq!(at("rename work "), Want::Word { verbs: &[], arg: Some(Arg::Text) });
		assert_eq!(at("focus 12 "), Want::Word { verbs: &[], arg: None });
	}

	#[test]
	fn a_flag_takes_its_value_and_the_words_go_on_after_it() {
		assert_eq!(at("open --split "), Want::Value(Arg::Words(SIDES)));
		assert_eq!(at("wait --timeout 5 "), Want::Word { verbs: &[], arg: Some(Arg::Block) });
		assert_eq!(at("wait --timeout=5 "), Want::Word { verbs: &[], arg: Some(Arg::Block) });
		assert_eq!(at("wait --json "), Want::Word { verbs: &[], arg: Some(Arg::Block) });
		assert_eq!(want(&["focus", "--window", "2", ""].map(String::from)).1, Some("2"));
	}

	#[test]
	fn flags_are_the_verbs_and_commands_given_not_yet_used() {
		let Want::Flag(flags) = at("send 12 mouse --json -") else {
			panic!("not flags")
		};
		let names: Vec<&str> = flags.iter().map(|f| f.name).collect();
		assert_eq!(names, ["--window", "--button", "--mods"]);
		let Want::Flag(flags) = at("db x.db --sql a.sql --") else {
			panic!("not flags")
		};
		assert!(flags.iter().any(|f| f.name == "--sql"), "--sql may repeat");
		assert_eq!(at("remote pair --addr "), Want::Value(Arg::Text));
		let Want::Flag(flags) = at("remote pair --addr 192.0.2.10:8376 --") else {
			panic!("not flags")
		};
		assert!(flags.iter().any(|f| f.name == "--addr"), "--addr may repeat");
		let Want::Flag(flags) = at("-") else {
			panic!("not flags")
		};
		assert!(flags.iter().any(|f| f.name == "--dir"), "the window's own");
		let Want::Flag(flags) = at("ls -") else {
			panic!("not flags")
		};
		assert!(flags.iter().all(|f| f.name != "--dir"), "not a command's");
	}

	#[test]
	fn agents_all_windows_is_only_offered_for_listing() {
		let candidates = |line| {
			answer(at(line), "--", None)
				.items
				.into_iter()
				.map(|item| item.word)
				.collect::<Vec<_>>()
		};
		assert_eq!(candidates("agents --"), ["--json", "--window", "--all-windows"]);
		assert_eq!(candidates("agents transcript 7 --"), ["--json", "--window", "--last"]);
		assert_eq!(candidates("agents wait 7 --"), ["--json", "--window", "--until", "--timeout"]);
	}

	#[test]
	fn command_lines_complete_as_their_own() {
		assert_eq!(at("-e "), Want::Line(1));
		assert_eq!(at("-e vi"), Want::Line(1));
		assert_eq!(at("run 12 "), Want::Line(2));
		assert_eq!(at("run 12 git ch"), Want::Line(2));
		assert_eq!(at("split 12 right --cwd /tmp -- htop -"), Want::Line(6));
		assert_eq!(at("open -- -"), Want::Word { verbs: &[], arg: Some(Arg::Path) });
		#[cfg(unix)]
		assert_eq!(at("ssh -p 22 host"), Want::Line(0));
	}

	#[test]
	fn the_answer_is_tab_separated_lines_then_a_directive() {
		let mut answer = Answer::default();
		answer.add(Group::Sessions, "quiet ember", "2 tabs\nmore");
		answer.add(Group::Blocks, "bad\tword", "");
		answer.paths = Some(Paths::Dirs);
		answer.line = Some(3);
		let mut out = Vec::new();
		answer.write(&mut out).unwrap();
		assert_eq!(
			String::from_utf8(out).unwrap(),
			"sessions\tquiet ember\t2 tabs more\n:dirs\n:line 3\n"
		);
	}

	#[test]
	fn a_comma_list_continues_without_repeats() {
		let words = |line: &str, current: &str| -> Vec<String> {
			let Want::Value(arg) = at(line) else {
				panic!("not a value")
			};
			let mut answer = Answer::default();
			offer(&mut answer, arg, current, None);
			answer.items.into_iter().map(|i| i.word).collect()
		};
		let kinds = words("events --filter ", "bell,pane_sp");
		assert!(kinds.iter().any(|kind| kind == "bell,pane_spawned"));
		assert!(!kinds.iter().any(|kind| kind == "bell,bell"));
		assert_eq!(words("agents wait --until ", "idle,wa"), ["idle,waiting_input"]);
	}
}

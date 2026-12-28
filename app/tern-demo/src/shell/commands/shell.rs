//! Commands of the shell itself: variables, aliases, scripts, manuals.

use std::fs;

use super::{Command, Cx, PROGRAMS, USAGE, all, find, manual};
use crate::shell::{
	io::Done,
	parse::quote,
	run::{Runner, is_runnable, program_name},
	state::State,
	vfs::why,
};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "help",
		about:   "list what is here",
		usage:   "[command]",
		options: &[],
		run:     help,
	},
	Command {
		name:    "man",
		about:   "show a command's manual",
		usage:   "command",
		options: &[],
		run:     man,
	},
	Command {
		name:    "history",
		about:   "list the lines typed",
		usage:   "",
		options: &[],
		run:     history,
	},
	Command {
		name:    "which",
		about:   "say what a command is",
		usage:   "command ...",
		options: &[],
		run:     which,
	},
	Command {
		name:    "type",
		about:   "say what a command is",
		usage:   "command ...",
		options: &[],
		run:     which,
	},
	Command {
		name:    "alias",
		about:   "give a command line a short name",
		usage:   "[name=value ...]",
		options: &[],
		run:     alias,
	},
	Command {
		name:    "unalias",
		about:   "forget a short name",
		usage:   "name ...",
		options: &[],
		run:     unalias,
	},
	Command {
		name:    "export",
		about:   "set a variable for programs to see",
		usage:   "[name[=value] ...]",
		options: &[],
		run:     export,
	},
	Command {
		name:    "unset",
		about:   "forget a variable",
		usage:   "name ...",
		options: &[],
		run:     unset,
	},
	Command {
		name:    "env",
		about:   "list variables, or run a command with more",
		usage:   "[name=value ...] [command ...]",
		options: &[],
		run:     env,
	},
	Command {
		name:    "xargs",
		about:   "run a command with input as its arguments",
		usage:   "[-n count] [-I mark] [command ...]",
		options: &[
			("-n count", "So many arguments at a time."),
			("-I mark", "Once per line, put where the mark stands."),
		],
		run:     xargs,
	},
	Command {
		name:    "source",
		about:   "run a file's lines in this shell",
		usage:   "file",
		options: &[],
		run:     source,
	},
	Command {
		name:    "sh",
		about:   "run a script in a shell of its own",
		usage:   "[-c line | file] [argument ...]",
		options: &[],
		run:     sh,
	},
	Command {
		name:    "test",
		about:   "compare values and look at files",
		usage:   "[-defnrswxz value | left operator right]",
		options: &[
			("-e, -f, -d, -s, -x", "The file is there; is a file; a directory; not empty; a program."),
			("-n, -z", "The text is not empty; is."),
			("=, !=", "Texts are the same, or not."),
			("-eq, -ne, -lt, -le, -gt, -ge", "Compare numbers."),
		],
		run:     test,
	},
	Command { name: "true", about: "succeed", usage: "", options: &[], run: |_| Ok(0) },
	Command { name: "false", about: "fail", usage: "", options: &[], run: |_| Ok(1) },
	Command {
		name:    "clear",
		about:   "clear the screen",
		usage:   "",
		options: &[],
		run:     clear,
	},
	Command {
		name:    "exit",
		about:   "leave the shell",
		usage:   "[code]",
		options: &[],
		run:     exit,
	},
];

fn help(cx: &mut Cx<'_>) -> Done {
	if !cx.args.is_empty() {
		return man(cx);
	}
	let bold = |text: &str, screen: bool| {
		if screen {
			format!("\x1b[1m{text}\x1b[0m")
		} else {
			text.to_owned()
		}
	};
	let screen = cx.io.is_screen();
	write!(
		cx.io,
		"This is the demo computer. It lives inside Tern: no network, and nothing leaves this \
		 device. Its files are real, so Tern's Files and Git show what you do here.\n"
	)?;
	let agents = [("Agents", PROGRAMS.to_vec())];
	let groups = all()
		.iter()
		.map(|group| {
			let rows = group
				.commands
				.iter()
				.map(|command| (command.name, command.about))
				.collect();
			(group.title, rows)
		})
		.chain(agents);
	for (title, rows) in groups {
		write!(cx.io, "\n{}\n", bold(title, screen))?;
		for (name, about) in rows {
			write!(cx.io, "  {name:<9}{about}\n")?;
		}
	}
	write!(
		cx.io,
		"\nTab completes names, the up arrow brings back lines, and `man ls` tells more about ls.\n"
	)?;
	Ok(0)
}

fn man(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	// `man 1 ls` names a section first; there is only one.
	let Some(name) = args.iter().rfind(|arg| !arg.starts_with('-')) else {
		write!(
			cx.io,
			"What manual page do you want?\nFor example, try 'man ls'. `help` lists them.\n"
		)?;
		return Ok(1);
	};
	if let Some(command) = find(name) {
		cx.io.write(manual(command).as_bytes())?;
		return Ok(0);
	}
	if let Some((name, about)) = PROGRAMS.iter().find(|(program, _)| program == name) {
		write!(cx.io, "{name} - {about}\n")?;
		return Ok(0);
	}
	cx.io.error(&format!("No manual entry for {name}\n"))?;
	Ok(1)
}

fn history(cx: &mut Cx<'_>) -> Done {
	let lines = cx.shell.state.history.lock().clone();
	for (i, line) in lines.iter().enumerate() {
		write!(cx.io, "{:>5}  {}\n", i + 1, line.replace('\n', "\\n"))?;
	}
	Ok(0)
}

fn which(cx: &mut Cx<'_>) -> Done {
	/// Commands that change the shell and so are part of it.
	const BUILTIN: &[&str] = &[
		"alias", "cd", "echo", "exit", "export", "false", "history", "pwd", "source", "test", "true",
		"type", "unalias", "unset", "which",
	];
	let mut code = 0;
	for name in cx.args {
		if let Some(value) = cx.shell.state.aliases.get(name).cloned() {
			write!(cx.io, "{name}: aliased to {value}\n")?;
			continue;
		}
		if let Some(program) = program_name(name) {
			if BUILTIN.contains(&program) {
				write!(cx.io, "{program}: shell built-in command\n")?;
				continue;
			}
			if find(program).is_some() || crate::machine::program(program).is_some() {
				write!(cx.io, "/usr/bin/{program}\n")?;
				continue;
			}
		} else if cx
			.path(name)
			.is_ok_and(|path| path.is_file() && is_runnable(&path))
		{
			write!(cx.io, "{name}\n")?;
			continue;
		}
		write!(cx.io, "{name} not found\n")?;
		code = 1;
	}
	Ok(code)
}

fn alias(cx: &mut Cx<'_>) -> Done {
	if cx.args.is_empty() {
		for (name, value) in cx.shell.state.aliases.clone() {
			write!(cx.io, "{name}={}\n", quote(&value))?;
		}
	}
	let mut code = 0;
	for arg in cx.args {
		if let Some((name, value)) = arg.split_once('=') {
			cx.shell
				.state
				.aliases
				.insert(name.to_owned(), value.to_owned());
		} else if let Some(value) = cx.shell.state.aliases.get(arg).cloned() {
			write!(cx.io, "{arg}={}\n", quote(&value))?;
		} else {
			code = 1;
		}
	}
	Ok(code)
}

fn unalias(cx: &mut Cx<'_>) -> Done {
	let mut code = 0;
	for name in cx.args {
		if cx.shell.state.aliases.remove(name).is_none() {
			code = cx.fail(&format!("no such hash table element: {name}"))?;
		}
	}
	Ok(code)
}

/// Whether `name` can name a variable.
fn is_name(name: &str) -> bool {
	!name.is_empty()
		&& !name.starts_with(|c: char| c.is_ascii_digit())
		&& name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn export(cx: &mut Cx<'_>) -> Done {
	if cx.args.is_empty() {
		return list(cx, true);
	}
	for arg in cx.args {
		let (name, value) = arg
			.split_once('=')
			.map_or((arg.as_str(), None), |(n, v)| (n, Some(v)));
		if !is_name(name) {
			return cx.fail(&format!("not valid in this context: {name}"));
		}
		let value = value
			.map(ToOwned::to_owned)
			.or_else(|| cx.shell.state.value(name))
			.unwrap_or_default();
		cx.shell.state.export(name, &value);
	}
	Ok(0)
}

fn unset(cx: &mut Cx<'_>) -> Done {
	for name in cx.args {
		cx.shell.state.unset(name);
	}
	Ok(0)
}

/// Prints the variables programs see, `quoted` for a shell to read back.
fn list(cx: &mut Cx<'_>, quoted: bool) -> Done {
	let mut text = String::new();
	for (name, value) in cx.shell.state.exported() {
		let value = if quoted {
			quote(value)
		} else {
			value.to_owned()
		};
		text.push_str(&format!("{name}={value}\n"));
	}
	cx.io.write(text.as_bytes())?;
	Ok(0)
}

fn env(cx: &mut Cx<'_>) -> Done {
	let mut args = cx.args;
	let mut state = cx.shell.state.clone();
	while let [set, rest @ ..] = args
		&& let Some((name, value)) = set.split_once('=')
	{
		state.export(name, value);
		args = rest;
	}
	in_own(cx, state, |cx| {
		if args.is_empty() {
			list(cx, false)
		} else {
			cx.start(args.to_vec())
		}
	})
}

/// Runs `work` with `state` as the shell's, which stays as it was.
fn in_own(cx: &mut Cx<'_>, mut state: State, work: impl FnOnce(&mut Cx<'_>) -> Done) -> Done {
	std::mem::swap(cx.shell.state, &mut state);
	let done = work(cx);
	std::mem::swap(cx.shell.state, &mut state);
	done
}

fn xargs(cx: &mut Cx<'_>) -> Done {
	// Options end at the command, whose own must stay its own.
	let mut args = cx.args;
	let (mut most, mut mark) = (usize::MAX, None);
	while let [flag, rest @ ..] = args
		&& let Some(letters) = flag.strip_prefix('-')
	{
		args = rest;
		let (letter, value) = letters.split_at(letters.len().min(1));
		if letter == "0" || letter == "r" {
			continue;
		}
		let value = if value.is_empty() {
			let [value, rest @ ..] = args else {
				return cx.misused(&format!("option requires an argument -- {letter}"));
			};
			args = rest;
			value.as_str()
		} else {
			value
		};
		match letter {
			"n" => match value.parse() {
				Ok(count) if count > 0 => most = count,
				_ => return cx.misused("-n takes a number"),
			},
			"I" => mark = Some(value.to_owned()),
			_ => return cx.misused(&format!("invalid option -- {letter}")),
		}
	}
	let command = if args.is_empty() {
		vec!["echo".to_owned()]
	} else {
		args.to_vec()
	};
	let input = String::from_utf8_lossy(&cx.io.read_all()?).into_owned();
	let mut code = 0;
	if let Some(mark) = mark {
		for line in input.lines().filter(|line| !line.trim().is_empty()) {
			let words = command
				.iter()
				.map(|word| word.replace(&mark, line.trim()))
				.collect();
			code = code.max(cx.start(words)?);
		}
		return Ok(code);
	}
	// `find -print0` ends names with a zero.
	let words: Vec<&str> = if input.contains('\0') {
		input.split('\0').filter(|word| !word.is_empty()).collect()
	} else {
		input.split_whitespace().collect()
	};
	for some in words.chunks(most.min(words.len().max(1))) {
		let line = command
			.iter()
			.cloned()
			.chain(some.iter().map(|&word| word.to_owned()))
			.collect();
		code = code.max(cx.start(line)?);
	}
	Ok(code)
}

fn source(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let [name, ..] = args else {
		return cx.misused("not enough arguments");
	};
	let text = match cx.path(name).and_then(fs::read_to_string) {
		Ok(text) => text,
		Err(error) => return cx.fail(&format!("{}: {name}", why(&error).to_lowercase())),
	};
	let out = cx.io.out.clone();
	cx.shell.line(&text, &out)
}

fn sh(cx: &mut Cx<'_>) -> Done {
	let mut args = cx.args;
	let mut line = None;
	while let [flag, rest @ ..] = args
		&& let Some(letters) = flag.strip_prefix('-')
	{
		args = rest;
		if letters.ends_with('c') {
			let [text, rest @ ..] = args else {
				return cx.misused("-c needs a command line");
			};
			line = Some(text.clone());
			args = rest;
			break;
		}
	}
	let script = match (line, args) {
		(Some(line), _) => {
			// The first argument after the line is `$0`.
			args = args.get(1..).unwrap_or_default();
			line
		},
		(None, [name, rest @ ..]) => match cx.path(name).and_then(fs::read_to_string) {
			Ok(text) => {
				args = rest;
				text
			},
			Err(error) => return cx.trouble(name, &error),
		},
		(None, []) => {
			if cx.io.screen().is_some() && cx.io.is_keyboard() {
				let words = ["zsh".to_owned()];
				let shell = Box::new(crate::shell::Shell);
				return cx.shell.program(shell, &words, &mut cx.io);
			}
			String::from_utf8_lossy(&cx.io.read_all()?).into_owned()
		},
	};
	let mut state = cx.shell.state.clone();
	state.args = args.to_vec();
	let (out, err) = (cx.io.out.clone(), cx.io.err.clone());
	let code = Runner { state: &mut state, term: cx.shell.term, cancel: cx.shell.cancel, err }
		.line(&script, &out)?;
	Ok(state.exit.unwrap_or(code))
}

/// Whether the words of a `test` hold; `None` when they make no sense.
fn holds(cx: &Cx<'_>, words: &[&str]) -> Option<bool> {
	let number = |text: &str| text.trim().parse::<i64>().ok();
	Some(match *words {
		[] => false,
		[text] => !text.is_empty(),
		["!", ref rest @ ..] => !holds(cx, rest)?,
		["-z", text] => text.is_empty(),
		["-n", text] => !text.is_empty(),
		["-L" | "-h", name] => cx.link_path(name).is_ok_and(|path| path.is_symlink()),
		[flag, name] if flag.starts_with('-') => {
			let path = cx.path(name).ok().filter(|path| path.exists());
			match flag {
				"-e" | "-r" | "-w" => path.is_some(),
				"-f" => path.is_some_and(|path| path.is_file()),
				"-d" => path.is_some_and(|path| path.is_dir()),
				"-s" => path.is_some_and(|path| path.metadata().is_ok_and(|meta| meta.len() > 0)),
				"-x" => path.is_some_and(|path| path.is_dir() || is_runnable(&path)),
				_ => return None,
			}
		},
		[left, "=" | "==", right] => left == right,
		[left, "!=", right] => left != right,
		[left, operator, right] => {
			let order = number(left)?.cmp(&number(right)?);
			match operator {
				"-eq" => order.is_eq(),
				"-ne" => order.is_ne(),
				"-lt" => order.is_lt(),
				"-le" => order.is_le(),
				"-gt" => order.is_gt(),
				"-ge" => order.is_ge(),
				_ => return None,
			}
		},
		_ => return None,
	})
}

fn test(cx: &mut Cx<'_>) -> Done {
	let mut words: Vec<&str> = cx.args.iter().map(String::as_str).collect();
	if words.last() == Some(&"]") {
		words.pop();
	}
	match holds(cx, &words) {
		Some(holds) => Ok(i32::from(!holds)),
		None => {
			cx.say("condition expected")?;
			Ok(USAGE)
		},
	}
}

fn clear(cx: &mut Cx<'_>) -> Done {
	cx.io.write(b"\x1b[H\x1b[2J\x1b[3J")?;
	Ok(0)
}

fn exit(cx: &mut Cx<'_>) -> Done {
	let code = match cx.args {
		[] => cx.shell.state.code,
		[code, ..] => match code.parse() {
			Ok(code) => code,
			Err(_) => return cx.fail(&format!("bad number: {code}")),
		},
	};
	cx.shell.state.exit = Some(code);
	Ok(code)
}

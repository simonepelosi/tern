//! Commands for projects: `git`, `python3`, `pytest`, `npm`, `serve`.

use std::{
	fs,
	path::{Path, PathBuf},
	time::{Duration, Instant},
};

use super::{Command, Cx, serve, walk::entries};
use crate::{
	python::{self, Host, Interp},
	shell::{
		io::{Done, Halt},
		line::{self, Line, Prompt},
		screen::fit,
	},
};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "git",
		about:   "keep versions of a project",
		usage:   "command [argument ...]",
		options: &[
			("status, diff, log", "What changed, how, and what was committed."),
			("add file, commit -m text", "Choose changes and commit them."),
			("switch -c name, merge name", "Start a branch; bring one in."),
			("help", "Every command."),
		],
		run:     git,
	},
	Command {
		name:    "python3",
		about:   "run Python",
		usage:   "[-c text | -m module | file] [argument ...]",
		options: &[
			("(nothing)", "Type Python line by line; ⌃D leaves."),
			("-m pytest", "Run a project's tests."),
			("-m http.server", "As serve."),
		],
		run:     python3,
	},
	Command {
		name:    "pytest",
		about:   "run a Python project's tests",
		usage:   "[-qvx] [-k word] [file | directory ...]",
		options: &[
			("-v, -q", "Say more, or less."),
			("-x", "Stop at the first failure."),
			("-k word", "Only tests with the word in their name."),
		],
		run:     pytest,
	},
	Command {
		name:    "serve",
		about:   "show this directory in a browser",
		usage:   "[port]",
		options: &[("port", "8000 or the next free one without it.")],
		run:     serve::serve,
	},
	Command {
		name:    "npm",
		about:   "run the scripts of a package.json",
		usage:   "test | start | run [script]",
		options: &[],
		run:     npm,
	},
	Command {
		name:    "cargo",
		about:   "say why Rust projects do not build here",
		usage:   "",
		options: &[],
		run:     cargo,
	},
];

/// `arg` of `git` with paths below the home by their real names; the path
/// itself as an error when it leads out of the home.
fn real_arg(cx: &Cx<'_>, arg: &str) -> Result<String, String> {
	let (option, path) = match arg.split_once('=') {
		Some((option, value)) if option.starts_with("--") => (&arg[..=option.len()], value),
		_ => ("", arg),
	};
	let climbs = path.split('/').any(|name| name == "..");
	if !path.starts_with('/') && !climbs || path.contains(char::is_whitespace) {
		return Ok(arg.to_owned());
	}
	match cx.path(path) {
		Ok(real) if path.starts_with('/') => Ok(format!("{option}{}", real.display())),
		Ok(_) => Ok(arg.to_owned()),
		Err(error) if error.get_ref().is_some() => Err(path.to_owned()),
		Err(_) => Ok(arg.to_owned()),
	}
}

fn git(cx: &mut Cx<'_>) -> Done {
	let mut args = Vec::with_capacity(cx.args.len());
	let mut is_message = false;
	for arg in cx.args {
		if is_message {
			args.push(arg.clone());
			is_message = false;
			continue;
		}
		// `-m`, `-am`: a message is no path, whatever it says.
		is_message =
			arg == "--message" || arg.starts_with('-') && !arg.starts_with("--") && arg.ends_with('m');
		match real_arg(cx, arg) {
			Ok(arg) => args.push(arg),
			Err(path) => {
				cx.io
					.error(&format!("fatal: '{path}' is outside the home, all there is here\n"))?;
				return Ok(128);
			},
		}
	}
	if wants_editor(&args) {
		match message(cx)? {
			Some(text) => args.extend(["-m".to_owned(), text]),
			None => {
				cx.io
					.error("Aborting commit due to empty commit message.\n")?;
				return Ok(1);
			},
		}
	}
	let input = if cx.io.is_fed() {
		Some(cx.io.read_all()?)
	} else {
		None
	};
	cx.io.flush()?;
	let output = run_git(cx, &args, input.as_deref());
	let vfs = cx.shell.state.vfs.clone();
	// Paths git prints are real ones; what is no text holds none.
	let shown = |bytes: Vec<u8>| match String::from_utf8(bytes) {
		Ok(text) => vfs.scrub(&text).into_bytes(),
		Err(error) => error.into_bytes(),
	};
	cx.io.write(&shown(output.stdout))?;
	let errors = shown(output.stderr);
	if !errors.is_empty() {
		cx.io.error(&String::from_utf8_lossy(&errors))?;
	}
	Ok(output.code)
}

/// Runs `git` with `args` as the shell's user.
fn run_git(cx: &Cx<'_>, args: &[String], input: Option<&[u8]>) -> stencil_git::builtin::Output {
	let state = &cx.shell.state;
	let home = state.vfs.home().to_string_lossy().into_owned();
	let columns = cx.io.cols().to_string();
	let mut env = vec![("HOME", home.as_str()), ("COLUMNS", columns.as_str())];
	if cx.io.is_screen() {
		env.push(("GIT_PAGER_IN_USE", "1"));
	}
	env.extend(state.exported().filter(|(name, _)| {
		// Not those that name places: they could lead out of the home.
		name.starts_with("GIT_AUTHOR_") || name.starts_with("GIT_COMMITTER_")
	}));
	let args: Vec<&str> = args.iter().map(String::as_str).collect();
	stencil_git::builtin::run_env(&state.cwd, &args, input, &env)
}

/// Whether `git args` is a commit whose message is still to be written.
fn wants_editor(args: &[String]) -> bool {
	let [command, options @ ..] = args else {
		return false;
	};
	command == "commit"
		&& !options.iter().any(|option| {
			["--message", "--file", "--no-edit", "--fixup", "--reuse-message", "--dry-run", "--help"]
				.iter()
				.any(|given| option.starts_with(given))
				|| option.starts_with('-')
					&& !option.starts_with("--")
					&& option.contains(['m', 'F', 'C', 'h'])
		})
}

/// Has the user write a commit's message; `None` when it is left empty.
fn message(cx: &mut Cx<'_>) -> Done<Option<String>> {
	let words = |line: &str| line.split(' ').map(ToOwned::to_owned).collect::<Vec<_>>();
	let dir = run_git(cx, &words("rev-parse --absolute-git-dir"), None);
	let dir = PathBuf::from(String::from_utf8_lossy(&dir.stdout).trim());
	let file = dir.join("COMMIT_EDITMSG");
	if dir.as_os_str().is_empty() || !dir.starts_with(cx.shell.state.vfs.home()) {
		// No repository: git says so itself.
		return Ok(Some(String::new()));
	}
	let status = run_git(cx, &words("-c color.ui=never status"), None);
	let status = String::from_utf8_lossy(&status.stdout).into_owned();
	let mut text = String::from(
		"\n# Write what changed above, then save and leave.\n# Lines that start with # are left \
		 out.\n#\n",
	);
	for line in status.lines() {
		text.push_str(format!("# {line}").trim_end());
		text.push('\n');
	}
	if let Err(error) = fs::write(&file, text) {
		cx.trouble("COMMIT_EDITMSG", &error)?;
		return Ok(None);
	}
	let shown = cx.shell.state.vfs.show(&file);
	cx.start(vec!["nano".to_owned(), shown])?;
	let written = fs::read_to_string(&file).unwrap_or_default();
	let lines: Vec<&str> = written
		.lines()
		.filter(|line| !line.starts_with('#'))
		.collect();
	let written = lines.join("\n").trim().to_owned();
	Ok((!written.is_empty()).then_some(written))
}

/// A Python program's way to the terminal.
struct Console<'c, 'a> {
	/// The command it runs in.
	cx:   &'c mut Cx<'a>,
	/// What stopped it.
	halt: Option<Halt>,
}

impl Console<'_, '_> {
	/// Keeps what stopped the program; whether it goes on.
	fn went<T>(&mut self, done: Done<T>) -> Option<T> {
		match done {
			Ok(value) => Some(value),
			Err(halt) => {
				self.halt.get_or_insert(halt);
				None
			},
		}
	}
}

impl Host for Console<'_, '_> {
	fn write(&mut self, text: &str) {
		if self.halt.is_none() {
			let text = self.cx.shell.state.vfs.scrub(text);
			let done = self.cx.io.write(text.as_bytes());
			self.went(done);
		}
	}

	fn pause(&mut self, time: Duration) -> bool {
		if self.halt.is_some() {
			return false;
		}
		let done = if time.is_zero() {
			self.cx.io.look()
		} else {
			self.cx.io.sleep(time)
		};
		self.went(done).is_some()
	}

	fn input(&mut self, prompt: &str) -> Option<String> {
		self.write(prompt);
		let line = self.cx.io.read_line();
		let line = self.went(line)??;
		Some(
			String::from_utf8_lossy(&line)
				.trim_end_matches(['\r', '\n'])
				.to_owned(),
		)
	}
}

/// An interpreter in the shell's directory.
fn interp(cx: &Cx<'_>) -> Interp {
	Interp::new(cx.shell.state.cwd.clone()).home(cx.shell.state.vfs.home())
}

/// Runs `work` with a console, then says what stopped it.
fn with_console<T>(cx: &mut Cx<'_>, work: impl FnOnce(&mut Console<'_, '_>) -> T) -> Done<T> {
	let mut console = Console { cx, halt: None };
	let value = work(&mut console);
	console.halt.map_or(Ok(value), Err)
}

fn python3(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let at = args
		.iter()
		.take_while(|arg| matches!(arg.as_str(), "-u" | "-i" | "-B" | "-q"))
		.count();
	let source = match &args[at..] {
		[flag, ..] if flag == "-V" || flag == "--version" => {
			write!(cx.io, "Python 3 (Tern's own, for the demo computer)\n")?;
			return Ok(0);
		},
		[flag, source, ..] if flag == "-c" => source.clone(),
		[flag, module, rest @ ..] if flag == "-m" => {
			return match module.as_str() {
				"pytest" => {
					let mut words = vec!["pytest".to_owned()];
					words.extend_from_slice(rest);
					cx.start(words)
				},
				"http.server" => serve::run(cx, rest.first().and_then(|port| port.parse().ok())),
				_ => cx.fail(&format!("module {module} cannot be run on the demo computer")),
			};
		},
		[flag] if flag == "-c" || flag == "-m" => {
			return cx.misused(&format!("argument expected for the {flag} option"));
		},
		[name, rest @ ..] if name != "-" => {
			let path = match cx.path(name) {
				Ok(path) if path.is_file() => path,
				Ok(_) => {
					cx.fail(&format!("can't open file '{name}': [Errno 2] No such file or directory"))?;
					return Ok(2);
				},
				Err(error) => return cx.trouble(name, &error),
			};
			let mut interp = interp(cx);
			return with_console(cx, |console| interp.run_file(&path, rest, console));
		},
		_ if cx.io.is_keyboard() && cx.io.screen().is_some() => return repl(cx),
		_ => String::from_utf8_lossy(&cx.io.read_all()?).into_owned(),
	};
	let mut interp = interp(cx);
	match with_console(cx, |console| interp.run(&source, console))? {
		Ok(_) => Ok(0),
		Err(failure) => {
			cx.flushed_error(&failure.to_string())?;
			Ok(1)
		},
	}
}

impl Cx<'_> {
	/// Prints the traceback `text`.
	fn flushed_error(&mut self, text: &str) -> Done<()> {
		let text = self.shell.state.vfs.scrub(text.trim_end());
		self.io.error(&format!("{text}\n"))
	}
}

/// Python typed line by line.
fn repl(cx: &mut Cx<'_>) -> Done {
	let Some(term) = cx.io.screen() else {
		return Ok(1);
	};
	write!(cx.io, "Python 3, Tern's own for the demo computer. exit() or ⌃D leaves.\n")?;
	let mut interp = interp(cx);
	let mut history: Vec<String> = Vec::new();
	let prompt = |text: &str| Prompt { text: text.to_owned(), width: text.len() };
	loop {
		cx.io.flush()?;
		if !term.fresh.get() {
			cx.io.write(b"\n")?;
			cx.io.flush()?;
		}
		let mut source = match line::read(term, &prompt(">>> "), &history, None) {
			Line::Typed(line) => line,
			Line::Interrupted => {
				cx.io.write(b"KeyboardInterrupt\n")?;
				continue;
			},
			Line::End => return Ok(0),
		};
		// A block goes on until an empty line, as Python has it.
		let mut open = python::incomplete(&source);
		while open {
			match line::read(term, &prompt("... "), &history, None) {
				Line::Typed(line) => {
					let ends = line.trim().is_empty();
					source.push('\n');
					source.push_str(&line);
					open = !ends || python::incomplete(&source);
				},
				Line::Interrupted => {
					source.clear();
					break;
				},
				Line::End => return Ok(0),
			}
		}
		let source = source.trim_end();
		if source.is_empty() {
			continue;
		}
		if matches!(source, "exit()" | "quit()" | "exit" | "quit") {
			return Ok(0);
		}
		if history.last().is_none_or(|last| last != source) {
			history.push(source.to_owned());
		}
		match with_console(cx, |console| interp.run(source, console))? {
			Ok(Some(value)) => write!(cx.io, "{value}\n")?,
			Ok(None) => {},
			Err(failure) => cx.flushed_error(&failure.to_string())?,
		}
	}
}

/// A test found in a file.
struct Test {
	/// Its name, with its class: `TestGreet::test_name`.
	name:  String,
	/// The Python that runs it.
	call:  String,
	/// What it asks for, if it takes arguments.
	needs: Option<String>,
}

/// The tests `source` defines, in order.
fn tests(source: &str) -> Vec<Test> {
	let mut class: Option<&str> = None;
	let mut found = Vec::new();
	for line in source.lines() {
		let indent = line.len() - line.trim_start().len();
		let text = line.trim_start();
		if indent == 0 && !text.is_empty() && !text.starts_with(['#', ')']) {
			class = text
				.strip_prefix("class ")
				.map(|rest| rest.split(['(', ':']).next().unwrap_or(rest).trim())
				.filter(|name| name.starts_with("Test"));
		}
		let Some((name, rest)) = text
			.strip_prefix("def ")
			.and_then(|rest| rest.split_once('('))
		else {
			continue;
		};
		if !name.starts_with("test") || indent > 0 && class.is_none() {
			continue;
		}
		let takes = rest.split(')').next().unwrap_or_default().trim();
		let takes = if class.is_some() {
			takes
				.trim_start_matches("self")
				.trim_start_matches([',', ' '])
		} else {
			takes
		};
		found.push(Test {
			name:  class.map_or_else(|| name.to_owned(), |class| format!("{class}::{name}")),
			call:  class.map_or_else(|| format!("{name}()"), |class| format!("{class}().{name}()")),
			needs: (!takes.is_empty()).then(|| takes.to_owned()),
		});
	}
	found
}

/// Adds the test files at and below `path` to `found`.
fn test_files(path: &Path, found: &mut Vec<PathBuf>) {
	for (name, path) in entries(path) {
		if name.starts_with('.') || path.is_symlink() {
			continue;
		}
		if path.is_dir() {
			if !matches!(name.as_str(), "node_modules" | "venv" | "__pycache__") {
				test_files(&path, found);
			}
		} else if name
			.strip_suffix(".py")
			.is_some_and(|stem| stem.starts_with("test_") || stem.ends_with("_test"))
		{
			found.push(path);
		}
	}
}

/// Collects what a test prints, for when it fails.
struct Quiet<'q, 'c, 'a> {
	/// Its way to the terminal, for ⌃C.
	console: &'q mut Console<'c, 'a>,
	/// What it printed.
	printed: String,
}

impl Host for Quiet<'_, '_, '_> {
	fn write(&mut self, text: &str) {
		self.printed.push_str(text);
	}

	fn pause(&mut self, time: Duration) -> bool {
		self.console.pause(time)
	}
}

/// `title` in the middle of a rule of `sign`.
fn rule(title: &str, sign: &str, cols: usize) -> String {
	let left = cols.saturating_sub(title.chars().count() + 2);
	let (before, after) = (left / 2, left - left / 2);
	format!("{} {title} {}", sign.repeat(before.max(1)), sign.repeat(after.max(1)))
}

/// Python that makes a file's imports work as pytest does: from its own
/// directory and the project's, and the sources beside it.
fn paths(root: &Path, file: &Path) -> String {
	let dirs = [root.join("src"), root.to_path_buf(), file.parent().unwrap_or(root).to_path_buf()];
	let mut text = String::from("import sys\n");
	for dir in dirs.iter().filter(|dir| dir.is_dir()) {
		let quoted = dir
			.to_string_lossy()
			.replace('\\', "\\\\")
			.replace('"', "\\\"");
		text.push_str(&format!("sys.path.insert(0, \"{quoted}\")\n"));
	}
	text
}

fn pytest(cx: &mut Cx<'_>) -> Done {
	/// pytest's exit codes.
	const FAILED: i32 = 1;
	const NONE: i32 = 5;
	let long = [("verbose", 'v'), ("quiet", 'q'), ("exitfirst", 'x')];
	let Some(mut options) = cx.options("vqxs", "k", &long)? else {
		return Ok(4);
	};
	let started = Instant::now();
	let (verbose, quiet) = (options.has('v'), options.has('q'));
	let (root, cols) = (cx.shell.state.cwd.clone(), cx.io.cols());
	if options.rest.is_empty() {
		options.rest.push(".".to_owned());
	}
	let mut files = Vec::new();
	for name in &options.rest {
		let name = name.split("::").next().unwrap_or(name);
		match cx.path(name) {
			Ok(path) if path.is_dir() => test_files(&path, &mut files),
			Ok(path) if path.is_file() => files.push(path),
			_ => {
				cx.io
					.error(&format!("ERROR: file or directory not found: {name}\n"))?;
				return Ok(4);
			},
		}
	}
	let mut suites = Vec::new();
	for path in files {
		let source = fs::read_to_string(&path).unwrap_or_default();
		let mut tests = tests(&source);
		if let Some(word) = options.value('k') {
			tests.retain(|test| test.name.contains(word));
		}
		let shown = path
			.strip_prefix(&root)
			.unwrap_or(&path)
			.display()
			.to_string();
		// `file.py::test_name` asks for one test.
		let asked: Vec<&str> = options
			.rest
			.iter()
			.filter_map(|name| name.split_once("::"))
			.filter(|(file, _)| cx.path(file).is_ok_and(|asked| asked == path))
			.map(|(_, test)| test)
			.collect();
		if !asked.is_empty() {
			tests.retain(|test| asked.contains(&test.name.as_str()));
		}
		suites.push((path, shown, source, tests));
	}
	let total: usize = suites.iter().map(|(_, _, _, tests)| tests.len()).sum();
	if !quiet {
		let project = cx.shell.state.vfs.show(&root);
		write!(cx.io, "{}\n", rule("test session starts", "=", cols))?;
		write!(
			cx.io,
			"platform demo -- Python 3, pytest as the demo computer has it\nrootdir: {project}\n"
		)?;
		write!(cx.io, "collected {total} item{}\n\n", if total == 1 { "" } else { "s" })?;
	}
	let (mut done, mut passed) = (0, 0);
	let mut failures: Vec<(String, String)> = Vec::new();
	'files: for (path, shown, source, tests) in &suites {
		if tests.is_empty() {
			continue;
		}
		let mut interp = Interp::new(root.clone()).home(cx.shell.state.vfs.home());
		let mut marks = String::new();
		if !verbose && !quiet {
			write!(cx.io, "{shown} ")?;
		}
		let loaded = with_console(cx, |console| {
			let mut quiet = Quiet { console, printed: String::new() };
			interp
				.run(&paths(&root, path), &mut quiet)
				.and_then(|_| interp.run(source, &mut quiet))
				.map(|_| ())
				.map_err(|failure| failure.to_string())
		})?;
		for test in tests {
			let mut printed = String::new();
			let result = match (&loaded, &test.needs) {
				(Err(problem), _) => Err(problem.clone()),
				(_, Some(needs)) => {
					Err(format!("fixtures are not on the demo computer: this test takes {needs}"))
				},
				_ => with_console(cx, |console| {
					let mut quiet = Quiet { console, printed: String::new() };
					let result = interp.run(&test.call, &mut quiet);
					printed = quiet.printed;
					result.map(|_| ()).map_err(|failure| failure.to_string())
				})?,
			};
			done += 1;
			let id = format!("{shown}::{}", test.name);
			let good = result.is_ok();
			let color = |text: &str, code: &str, screen: bool| {
				if screen {
					format!("\x1b[{code}m{text}\x1b[0m")
				} else {
					text.to_owned()
				}
			};
			let screen = cx.io.is_screen();
			if verbose {
				let word = if good {
					color("PASSED", "32", screen)
				} else {
					color("FAILED", "31", screen)
				};
				write!(cx.io, "{id} {word} [{:>3}%]\n", done * 100 / total.max(1))?;
			} else {
				let mark = if good {
					color(".", "32", screen)
				} else {
					color("F", "31", screen)
				};
				cx.io.write(mark.as_bytes())?;
				marks.push('.');
			}
			// Each shows as it ends.
			cx.io.flush()?;
			match result {
				Ok(()) => passed += 1,
				Err(mut problem) => {
					if !printed.is_empty() {
						let title = rule("Captured stdout call", "-", cols);
						problem = format!("{}\n{title}\n{}", problem.trim_end(), printed.trim_end());
					}
					failures.push((id, problem));
					if options.has('x') {
						cx.io.write(b"\n")?;
						break 'files;
					}
				},
			}
		}
		if !verbose && !quiet {
			let used = shown.chars().count() + 1 + marks.len();
			let gap = cols.saturating_sub(used + 6);
			write!(cx.io, "{:gap$}[{:>3}%]\n", "", done * 100 / total.max(1))?;
		}
	}
	if quiet {
		cx.io.write(b"\n")?;
	}
	if !failures.is_empty() {
		write!(cx.io, "\n{}\n", rule("FAILURES", "=", cols))?;
		let vfs = cx.shell.state.vfs.clone();
		for (id, problem) in &failures {
			let name = id.split_once("::").map_or(id.as_str(), |(_, name)| name);
			write!(cx.io, "{}\n{}\n", rule(name, "_", cols), vfs.scrub(problem.trim_end()))?;
		}
		write!(cx.io, "{}\n", rule("short test summary info", "=", cols))?;
		for (id, problem) in &failures {
			let why = problem.lines().find(|line| {
				line
					.split([':', ' '])
					.next()
					.is_some_and(|word| word.ends_with("Error"))
			});
			let row =
				format!("FAILED {id}{}", why.map_or_else(String::new, |why| format!(" - {why}")));
			write!(cx.io, "{}\n", fit(&row, cols.max(id.len() + 7)))?;
		}
	}
	let seconds = started.elapsed().as_secs_f64();
	let summary = match (failures.len(), passed) {
		(0, 0) => format!("no tests ran in {seconds:.2}s"),
		(0, passed) => format!("{passed} passed in {seconds:.2}s"),
		(failed, 0) => format!("{failed} failed in {seconds:.2}s"),
		(failed, passed) => format!("{failed} failed, {passed} passed in {seconds:.2}s"),
	};
	let line = if quiet {
		summary
	} else {
		rule(&summary, "=", cols)
	};
	let code = if !failures.is_empty() {
		FAILED
	} else if passed == 0 {
		NONE
	} else {
		0
	};
	if cx.io.is_screen() {
		let color = if code == 0 { "32" } else { "31" };
		write!(cx.io, "\x1b[{color}m{line}\x1b[0m\n")?;
	} else {
		write!(cx.io, "{line}\n")?;
	}
	Ok(code)
}

fn npm(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let script = match args {
		[command, rest @ ..] => match command.as_str() {
			"test" | "t" => "test",
			"start" => "start",
			"run" | "run-script" => rest.first().map_or("", String::as_str),
			"-v" | "--version" => {
				write!(cx.io, "npm's scripts only, for the demo computer\n")?;
				return Ok(0);
			},
			_ => {
				return cx.fail(&format!(
					"`npm {command}` needs the network or Node.js, which the demo computer does not \
					 have"
				));
			},
		},
		[] => return cx.misused("name a command"),
	};
	let file = cx
		.shell
		.state
		.cwd
		.ancestors()
		.take_while(|dir| dir.starts_with(cx.shell.state.vfs.home()))
		.map(|dir| dir.join("package.json"))
		.find(|file| file.is_file());
	let Some(file) = file else {
		return cx.fail("no package.json here or above");
	};
	let package = fs::read_to_string(&file)
		.map_err(|error| error.to_string())
		.and_then(|text| {
			serde_json::from_str::<serde_json::Value>(&text).map_err(|error| error.to_string())
		});
	let package = match package {
		Ok(package) => package,
		Err(problem) => return cx.fail(&format!("package.json: {problem}")),
	};
	let scripts = package
		.get("scripts")
		.and_then(|scripts| scripts.as_object());
	if script.is_empty() {
		write!(cx.io, "Scripts available via `npm run`:\n")?;
		for (name, line) in scripts.into_iter().flatten() {
			write!(cx.io, "  {name}\n    {}\n", line.as_str().unwrap_or_default())?;
		}
		return Ok(0);
	}
	let line = scripts
		.and_then(|scripts| scripts.get(script))
		.and_then(|line| line.as_str());
	let Some(line) = line else {
		return cx.fail(&format!("Missing script: \"{script}\""));
	};
	let field = |name: &str| {
		package
			.get(name)
			.and_then(|value| value.as_str())
			.unwrap_or_default()
	};
	write!(cx.io, "\n> {}@{} {script}\n> {line}\n\n", field("name"), field("version"))?;
	cx.io.flush()?;
	// The script runs where the package is, in a shell of its own.
	let mut state = cx.shell.state.clone();
	if let Some(dir) = file.parent() {
		state.enter(dir.to_path_buf());
	}
	let out = cx.io.out.clone();
	std::mem::swap(cx.shell.state, &mut state);
	let done = cx.shell.line(line, &out);
	std::mem::swap(cx.shell.state, &mut state);
	done
}

fn cargo(cx: &mut Cx<'_>) -> Done {
	cx.fail(
		"Rust is not on the demo computer: it has no compiler. Python runs here (python3, pytest); \
		 connect your own computer to build Rust.",
	)
}

#[cfg(test)]
mod checks {
	use super::tests;

	#[test]
	fn tests_are_found_in_functions_and_classes() {
		let found = tests(
			"def helper():\n\tdef test_inner(): pass\ndef test_a():\n    pass\nclass TestB:\n    def \
			 test_c(self):\n        pass\n    def test_d(self, tmp_path): pass\nclass Other:\n    \
			 def test_e(self): pass\n",
		);
		let names: Vec<&str> = found.iter().map(|test| test.name.as_str()).collect();
		assert_eq!(names, ["test_a", "TestB::test_c", "TestB::test_d"]);
		assert_eq!(found[1].call, "TestB().test_c()");
		assert_eq!(found[2].needs.as_deref(), Some("tmp_path"));
	}
}

//! A git that runs in this process, on gitoxide: for devices that cannot
//! start programs.
//!
//! [`run`] takes a `git` command line and answers with the exit code and the
//! bytes git would have printed. It reads and writes ordinary repositories:
//! git itself carries on from anything it leaves behind, a stopped rebase
//! included. It starts nothing: no hooks, filters, pagers, editors or
//! transports. A remote is another repository on the same disk; everything
//! else fails as git does without a network. A command or an option it does
//! not know is refused before anything is written.
//!
//! The engine of this crate runs on it where [`crate::GitConfig::program`]
//! is [`PROGRAM`], and always where no program can be started.

mod apply;
mod args;
mod branch;
mod commit;
mod config;
mod diff;
mod files;
mod format;
mod git;
mod graph;
mod help;
mod index;
mod log;
mod merge;
mod plumbing;
mod refs;
mod remote;
mod rev;
mod stash;
mod status;
mod tag;
mod text;
mod worktree;

use std::{
	cell::RefCell,
	ffi::OsStr,
	fmt,
	path::{Path, PathBuf},
	process::Command,
};

use parking_lot::RwLock;

use self::{args::Args, git::Git};

/// The [`crate::GitConfig::program`] that names this git instead of an
/// executable.
pub const PROGRAM: &str = "builtin:git";

/// The home whose `.gitconfig` commands read, unless they carry `HOME`.
static HOME: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Sets the home directory whose `.gitconfig` [`run`] reads and
/// `git config --global` writes; without one there is no global
/// configuration (this process's own is never read). From then on it also
/// answers for `git` where no program can be started.
pub fn set_home(home: &Path) {
	*HOME.write() = Some(home.to_path_buf());
	stencil_vcs::git::set_in_process(|dir, args| {
		let args: Vec<&str> = args.iter().map(String::as_str).collect();
		let output = run(dir, &args, None);
		(output.code, output.stdout)
	});
}

/// What a command answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
	/// The exit code.
	pub code:   i32,
	/// What it printed.
	pub stdout: Vec<u8>,
	/// Its errors and progress.
	pub stderr: Vec<u8>,
}

/// Runs `git <args>` in `dir` with `input` on its stdin.
pub fn run(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Output {
	run_env(dir, args, input, &[])
}

/// [`run`] with environment variables: git's own (`GIT_AUTHOR_DATE`, …),
/// `HOME`, `COLUMNS`, and `GIT_PAGER_IN_USE` for a reader that is a terminal
/// (colors and ref names in the log, as git decides them itself). This
/// process's environment is never read.
pub fn run_env(dir: &Path, args: &[&str], input: Option<&[u8]>, env: &[(&str, &str)]) -> Output {
	let mut cx = Cx::new(
		dir.to_path_buf(),
		input,
		env.iter()
			.map(|&(name, value)| (name.to_owned(), value.to_owned()))
			.collect(),
	);
	let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
	let code = match dispatch(&mut cx, &args) {
		Ok(()) => 0,
		Err(die) => {
			cx.err.borrow_mut().extend_from_slice(die.text.as_bytes());
			die.code
		},
	};
	Output { code, stdout: cx.out.into_inner(), stderr: cx.err.into_inner() }
}

/// Whether git calls configured to run `program` run in this process.
pub(crate) fn selected(program: &str) -> bool {
	cfg!(not(hosts)) || program == PROGRAM
}

/// Runs what `command` describes (its arguments, directory and set
/// variables), which is never started.
pub(crate) fn run_command(command: &Command, input: Option<&[u8]>) -> Output {
	let lossy = |text: &OsStr| text.to_string_lossy().into_owned();
	let args: Vec<String> = command.get_args().map(lossy).collect();
	let args: Vec<&str> = args.iter().map(String::as_str).collect();
	let env: Vec<(String, String)> = command
		.get_envs()
		.filter_map(|(name, value)| Some((lossy(name), lossy(value?))))
		.collect();
	let env: Vec<(&str, &str)> = env
		.iter()
		.map(|(name, value)| (name.as_str(), value.as_str()))
		.collect();
	run_env(command.get_current_dir().unwrap_or(Path::new("/")), &args, input, &env)
}

/// Why a command ended early: its exit code and what it says on stderr
/// (whole lines, or nothing).
#[derive(Debug)]
struct Die {
	code: i32,
	text: String,
}

/// A command's result.
type Res<T = ()> = Result<T, Die>;

/// `fatal: <why>`, exit code 128.
fn fatal(why: impl fmt::Display) -> Die {
	Die { code: 128, text: format!("fatal: {why}\n") }
}

/// `error: <why>`, exit code 1.
fn error(why: impl fmt::Display) -> Die {
	Die { code: 1, text: format!("error: {why}\n") }
}

/// Exit code `code`, everything said already.
const fn quiet(code: i32) -> Die {
	Die { code, text: String::new() }
}

/// Any failure below git's own checks (the filesystem, gitoxide), as fatal.
trait OrDie<T> {
	/// The value, or the failure as `fatal: …`.
	fn die(self) -> Res<T>;
}

impl<T, E: fmt::Display> OrDie<T> for Result<T, E> {
	fn die(self) -> Res<T> {
		self.map_err(fatal)
	}
}

/// What a command runs with: its directory, environment, input and what it
/// printed so far.
pub(crate) struct Cx<'a> {
	/// The directory it runs in (`-C` applied).
	cwd:     PathBuf,
	/// Its environment.
	env:     Vec<(String, String)>,
	/// Its stdin.
	input:   &'a [u8],
	/// `-c key=value`, in order (`None`: a bare key).
	set:     Vec<(String, Option<String>)>,
	/// `--literal-pathspecs`.
	literal: bool,
	out:     RefCell<Vec<u8>>,
	err:     RefCell<Vec<u8>>,
}

/// Prints to the command's stdout as `print!` does.
macro_rules! out {
	($cx:expr, $($arg:tt)*) => {
		$cx.say(format_args!($($arg)*))
	};
}

/// Prints to the command's stderr as `eprint!` does.
macro_rules! err {
	($cx:expr, $($arg:tt)*) => {
		$cx.warn(format_args!($($arg)*))
	};
}
use err;
use out;

impl<'a> Cx<'a> {
	const fn new(cwd: PathBuf, input: Option<&'a [u8]>, env: Vec<(String, String)>) -> Self {
		Self {
			cwd,
			env,
			input: match input {
				Some(input) => input,
				None => &[],
			},
			set: Vec::new(),
			literal: false,
			out: RefCell::new(Vec::new()),
			err: RefCell::new(Vec::new()),
		}
	}

	/// Prints formatted text.
	fn say(&self, text: fmt::Arguments<'_>) {
		use std::io::Write as _;
		// Writing to memory cannot fail.
		let _ = self.out.borrow_mut().write_fmt(text);
	}

	/// Prints formatted text on stderr.
	fn warn(&self, text: fmt::Arguments<'_>) {
		use std::io::Write as _;
		let _ = self.err.borrow_mut().write_fmt(text);
	}

	/// Prints bytes.
	fn put(&self, bytes: &[u8]) {
		self.out.borrow_mut().extend_from_slice(bytes);
	}

	/// The variable `name`, unless unset or empty.
	fn var(&self, name: &str) -> Option<&str> {
		self
			.env
			.iter()
			.rev()
			.find(|(key, _)| key == name)
			.map(|(_, value)| value.as_str())
			.filter(|value| !value.is_empty())
	}

	/// The home directory, where there is one.
	fn home(&self) -> Option<PathBuf> {
		self
			.var("HOME")
			.map(PathBuf::from)
			.or_else(|| HOME.read().clone())
	}

	/// `path` as the command means it: from its directory, `~/` from home.
	fn path(&self, path: &str) -> PathBuf {
		match (path.strip_prefix("~/"), self.home()) {
			(Some(rest), Some(home)) => home.join(rest),
			_ => self.cwd.join(path),
		}
	}

	/// Whether a terminal reads the output.
	fn terminal(&self) -> bool {
		self.var("GIT_PAGER_IN_USE").is_some_and(config::is_true)
	}
}

/// Reads git's own options, then runs the command.
fn dispatch(cx: &mut Cx<'_>, args: &[String]) -> Res {
	let mut at = 0;
	let value = |at: usize, name: &str| {
		args
			.get(at + 1)
			.ok_or_else(|| Die { code: 129, text: format!("error: no value given for {name}\n") })
	};
	while let Some(arg) = args.get(at) {
		match arg.as_str() {
			"-C" => {
				let dir = value(at, "-C")?;
				if !dir.is_empty() {
					let to = cx.cwd.join(dir);
					if !to.is_dir() {
						return Err(fatal(format_args!(
							"cannot change to '{dir}': {}",
							if to.exists() {
								"Not a directory"
							} else {
								"No such file or directory"
							}
						)));
					}
					cx.cwd = to;
				}
				at += 1;
			},
			"-c" => {
				let set = value(at, "-c")?;
				let (key, value) = match set.split_once('=') {
					Some((key, value)) => (key, Some(value.to_owned())),
					None => (set.as_str(), None),
				};
				cx.set.push((config::normal(key)?, value));
				at += 1;
			},
			"--literal-pathspecs" => cx.literal = true,
			"--no-pager" | "-P" | "--no-optional-locks" | "--no-replace-objects" => {},
			"-p" | "--paginate" => {},
			"--version" | "-v" => return help::version(cx),
			"--help" | "-h" => return help::help(cx, args.get(at + 1).map(String::as_str)),
			option if option.starts_with('-') => {
				return Err(Die {
					code: 129,
					text: format!("unknown option: {option}\n{}", help::USAGE),
				});
			},
			_ => break,
		}
		at += 1;
	}
	let Some(name) = args.get(at) else {
		out!(cx, "{}", help::overview());
		return Err(quiet(1));
	};
	let (name, rest) = expand_alias(cx, name, &args[at + 1..])?;
	command(cx, &name, &rest)
}

/// The command `name` stands for, `alias.<name>` applied; one that would run
/// a shell command is refused.
fn expand_alias(cx: &Cx<'_>, name: &str, rest: &[String]) -> Res<(String, Vec<String>)> {
	if help::known(name) {
		return Ok((name.to_owned(), rest.to_vec()));
	}
	let config = Git::find(cx).map_or_else(
		|_| config::Config::global(cx),
		|found| config::Config::load(cx, Some(&found.common)),
	)?;
	let Some(alias) = config.get(&format!("alias.{}", name.to_ascii_lowercase())) else {
		return Ok((name.to_owned(), rest.to_vec()));
	};
	if alias.starts_with('!') {
		return Err(fatal(format_args!(
			"alias '{name}' runs a program: this git starts no programs"
		)));
	}
	let mut words = args::words(alias)
		.ok_or_else(|| fatal(format_args!("bad alias.{name} string: unclosed quote")))?
		.into_iter();
	let to = words
		.next()
		.ok_or_else(|| fatal(format_args!("empty alias for {name}")))?;
	Ok((to, words.chain(rest.iter().cloned()).collect()))
}

/// Runs the command `name` with its arguments.
fn command(cx: &mut Cx<'_>, name: &str, rest: &[String]) -> Res {
	if rest
		.first()
		.is_some_and(|arg| arg == "--help" || arg == "-h")
	{
		return help::help(cx, Some(name));
	}
	let mut args = Args::new(rest);
	let args = &mut args;
	// The commands that need no repository.
	match name {
		"help" => return help::help(cx, rest.first().map(String::as_str)),
		"version" => return help::version(cx),
		"init" => return git::init(cx, args),
		"clone" => return remote::clone(cx, args),
		"config" => return config::command(cx, args),
		"check-ref-format" => return refs::check_ref_format(args),
		"diff" if Git::find(cx).is_err() => {
			return Err(Die {
				code: 129,
				text: String::from(
					"warning: Not a git repository. This git compares files inside one only\nusage: \
					 git diff --no-index [<options>] <path> <path>\n",
				),
			});
		},
		"ls-remote" => return remote::ls_remote(cx, args),
		_ if !help::known(name) => return Err(help::unknown(name)),
		_ => {},
	}
	let git = &Git::open(cx)?;
	match name {
		"add" | "stage" => files::add(git, args),
		"apply" => apply::apply(git, args),
		"branch" => branch::branch(git, args),
		"cat-file" => plumbing::cat_file(git, args),
		"check-ignore" => plumbing::check_ignore(git, args),
		"checkout" => branch::checkout(git, args),
		"clean" => files::clean(git, args),
		"commit" => commit::commit(git, args),
		"diff" if rest.iter().any(|arg| arg == "--no-index") => diff::no_index(git, args),
		"diff" => diff::diff(git, args),
		"diff-tree" => diff::diff_tree(git, args),
		"fetch" => remote::fetch(git, args),
		"for-each-ref" => refs::for_each_ref(git, args),
		"format-patch" => log::format_patch(git, args),
		"log" | "whatchanged" => log::log(git, args),
		"ls-files" => plumbing::ls_files(git, args),
		"ls-tree" => plumbing::ls_tree(git, args),
		"merge" => merge::merge(git, args),
		"merge-base" => plumbing::merge_base(git, args),
		"mv" => files::mv(git, args),
		"pull" => remote::pull(git, args),
		"push" => remote::push(git, args),
		"reflog" => log::reflog(git, args),
		"remote" => remote::remote(git, args),
		"reset" => files::reset(git, args),
		"restore" => files::restore(git, args),
		"rev-list" => log::rev_list(git, args),
		"rev-parse" => plumbing::rev_parse(git, args),
		"rm" => files::rm(git, args),
		"shortlog" => log::shortlog(git, args),
		"show" => log::show(git, args),
		"show-ref" => refs::show_ref(git, args),
		"stash" => stash::stash(git, args),
		"status" => status::status(git, args),
		"switch" => branch::switch(git, args),
		"symbolic-ref" => refs::symbolic_ref(git, args),
		"tag" => tag::tag(git, args),
		"update-ref" => refs::update_ref(git, args),
		"worktree" => plumbing::worktree(git, args),
		// Every known name has its arm above.
		_ => Err(fatal(format_args!("cannot handle {name}"))),
	}
}

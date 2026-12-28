//! Commands that go through directories: `find`, `tree`, and the table's
//! rows of `grep` and `rg`.

use std::{
	fs::{self, Metadata},
	path::{Path, PathBuf},
	time::{Duration, SystemTime},
};

use super::{Command, Cx, USAGE, grep};
use crate::shell::{glob::wild, io::Done};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "find",
		about:   "find files by name, kind, size and age",
		usage:   "[directory ...] [test ...] [action]",
		options: &[
			("-name pattern, -iname pattern", "Files whose name matches, -iname in any case."),
			("-path pattern", "Files whose whole path matches."),
			("-type f|d|l", "Files, directories or links."),
			("-size [+-]n[ckM]", "Files of that size, larger (+) or smaller (-)."),
			("-mtime [+-]n", "Files changed that many days ago."),
			("-empty", "Empty files and directories."),
			("-maxdepth n, -mindepth n", "How deep to look."),
			("!, -not, -o", "Not the next test; either of two tests."),
			("-delete", "Remove what is found."),
			("-exec command {} ;", "Run a command for each; end with + to run it once for all."),
		],
		run:     find,
	},
	Command {
		name:    "tree",
		about:   "show directories as a tree",
		usage:   "[-ad] [-L depth] [directory ...]",
		options: &[
			("-a", "Show names that start with a dot too."),
			("-d", "Only directories."),
			("-L depth", "Only so many directories deep."),
		],
		run:     tree,
	},
	Command {
		name:    "grep",
		about:   "find lines that match a pattern",
		usage:   "[-EFHLchilnoqrvwx] [-A n] [-B n] [-C n] [-e pattern] [pattern] [file ...]",
		options: &[
			("-i", "Any case."),
			("-r", "Go through directories."),
			("-n", "Show line numbers."),
			("-v", "Lines that do not match."),
			("-l, -L, -c", "Only names of files that match, that do not, or how often."),
			("-o", "Only what matched."),
			("-w, -x", "Whole words; whole lines."),
			("-E, -F", "Extended patterns; plain text."),
			("-A n, -B n, -C n", "Lines after, before or around each match."),
		],
		run:     grep::grep,
	},
	Command {
		name:    "rg",
		about:   "find lines that match a pattern in all files here",
		usage:   "[-FNSciloqvw] [-g glob] [-A n] [-B n] [-C n] pattern [path ...]",
		options: &[
			("-i, -S", "Any case; -S only when the pattern is all lowercase."),
			("-g glob", "Only files whose name matches; !glob leaves them out."),
			("-l, -c", "Only names of files, or how many lines match."),
			("-F", "Plain text rather than a pattern."),
			("--files", "List the files it would look in."),
			("--hidden", "Look in names that start with a dot too."),
		],
		run:     grep::rg,
	},
];

/// The entries of the directory at `path`, by name.
pub(super) fn entries(path: &Path) -> Vec<(String, PathBuf)> {
	let mut entries: Vec<(String, PathBuf)> = fs::read_dir(path)
		.into_iter()
		.flatten()
		.flatten()
		.map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path()))
		.collect();
	entries.sort_unstable();
	entries
}

/// What `find` asks of a file.
enum Test {
	/// The name or, with `whole`, the path matches a pattern.
	Name { pattern: String, whole: bool, lower: bool },
	/// The kind: `f`, `d` or `l`.
	Kind(char),
	/// A count compared: larger, smaller or the same.
	Size { sign: Option<char>, count: u64, unit: u64 },
	/// Days since it changed.
	Age { sign: Option<char>, days: u64 },
	/// Nothing in it.
	Empty,
	/// Not the test.
	Not(Box<Self>),
	/// Every test, in order.
	All(Vec<Self>),
	/// Any of two.
	Either(Box<Self>, Box<Self>),
	/// Prints it.
	Print { end: char },
	/// Removes it.
	Delete,
	/// Runs a command with it; with `all`, once for everything found.
	Run { words: Vec<String>, all: bool },
}

/// How deep `find` looks.
struct Depth {
	/// The first level tested.
	least: usize,
	/// The last level tested.
	most:  usize,
}

/// Reads `find`'s tests.
struct Reader<'a> {
	/// The arguments left.
	args:  std::iter::Peekable<std::slice::Iter<'a, String>>,
	/// How deep to look.
	depth: Depth,
	/// Whether an action was given, so nothing is printed besides.
	acts:  bool,
}

impl Reader<'_> {
	/// Tests joined by `-o`.
	fn either(&mut self) -> Result<Test, String> {
		let left = self.all()?;
		if self
			.args
			.next_if(|arg| *arg == "-o" || *arg == "-or")
			.is_some()
		{
			return Ok(Test::Either(Box::new(left), Box::new(self.either()?)));
		}
		Ok(left)
	}

	/// Tests one after the other.
	fn all(&mut self) -> Result<Test, String> {
		let mut tests = Vec::new();
		while self
			.args
			.peek()
			.is_some_and(|arg| !matches!(arg.as_str(), "-o" | "-or" | ")"))
		{
			tests.extend(self.one()?);
		}
		Ok(Test::All(tests))
	}

	/// The value of the test `name`.
	fn value(&mut self, name: &str) -> Result<String, String> {
		self
			.args
			.next()
			.cloned()
			.ok_or_else(|| format!("{name}: requires additional arguments"))
	}

	/// A number that may start with `+` or `-`, and what follows it.
	fn number(&mut self, name: &str) -> Result<(Option<char>, u64, String), String> {
		let value = self.value(name)?;
		let sign = value.chars().next().filter(|c| matches!(c, '+' | '-'));
		let digits = value.trim_start_matches(['+', '-']);
		let end = digits
			.find(|c: char| !c.is_ascii_digit())
			.unwrap_or(digits.len());
		let count = digits[..end]
			.parse()
			.map_err(|_| format!("{name}: {value}: illegal number"))?;
		Ok((sign, count, digits[end..].to_owned()))
	}

	/// One test; `None` for a word that only changes how it is done.
	fn one(&mut self) -> Result<Option<Test>, String> {
		let Some(arg) = self.args.next() else {
			return Ok(None);
		};
		Ok(Some(match arg.as_str() {
			"(" => {
				let inner = self.either()?;
				if self.args.next().is_none_or(|arg| arg != ")") {
					return Err("missing closing ')'".to_owned());
				}
				inner
			},
			"!" | "-not" => match self.one()? {
				Some(test) => Test::Not(Box::new(test)),
				None => return Err("!: no following expression".to_owned()),
			},
			"-a" | "-and" | "-true" => return Ok(None),
			"-name" | "-iname" | "-path" | "-wholename" | "-ipath" => {
				let lower = arg.starts_with("-i");
				let pattern = self.value(arg)?;
				Test::Name {
					pattern: if lower {
						pattern.to_lowercase()
					} else {
						pattern
					},
					whole: !arg.ends_with("name") || arg == "-wholename",
					lower,
				}
			},
			"-type" => match self.value(arg)?.as_str() {
				"f" => Test::Kind('f'),
				"d" => Test::Kind('d'),
				"l" => Test::Kind('l'),
				other => return Err(format!("-type: {other}: unknown type")),
			},
			"-size" => {
				let (sign, count, unit) = self.number(arg)?;
				let unit = match unit.as_str() {
					"c" => 1,
					"k" => 1024,
					"M" => 1024 * 1024,
					"G" => 1024 * 1024 * 1024,
					"" | "b" => 512,
					_ => return Err(format!("-size: {unit}: unknown unit")),
				};
				Test::Size { sign, count, unit }
			},
			"-mtime" => {
				let (sign, days, _) = self.number(arg)?;
				Test::Age { sign, days }
			},
			"-empty" => Test::Empty,
			"-maxdepth" => {
				self.depth.most = usize::try_from(self.number(arg)?.1).unwrap_or(usize::MAX);
				return Ok(None);
			},
			"-mindepth" => {
				self.depth.least = usize::try_from(self.number(arg)?.1).unwrap_or(usize::MAX);
				return Ok(None);
			},
			"-print" | "-print0" => {
				self.acts = true;
				Test::Print { end: if arg == "-print" { '\n' } else { '\0' } }
			},
			"-delete" => {
				self.acts = true;
				Test::Delete
			},
			"-exec" => {
				self.acts = true;
				let mut words = Vec::new();
				loop {
					match self.args.next().map(String::as_str) {
						Some(";") => break Test::Run { words, all: false },
						Some("+") if words.last().is_some_and(|word| word == "{}") => {
							break Test::Run { words, all: true };
						},
						Some(word) => words.push(word.to_owned()),
						None => return Err("-exec: no terminating \";\" or \"+\"".to_owned()),
					}
				}
			},
			other => return Err(format!("{other}: unknown primary or operator")),
		}))
	}
}

/// Whether `value` is as `sign` and `count` ask.
fn compared(sign: Option<char>, value: u64, count: u64) -> bool {
	match sign {
		Some('+') => value > count,
		Some(_) => value < count,
		None => value == count,
	}
}

/// A `find` at work.
struct Find {
	/// What it asks.
	test:  Test,
	/// How deep.
	depth: Depth,
	/// What was found for `-exec … +`.
	found: Vec<String>,
	/// Its exit code.
	code:  i32,
}

impl Find {
	/// Tests the file at `path`, called `name`, and what is below it.
	fn visit(&mut self, cx: &mut Cx<'_>, path: &Path, name: &str, level: usize) -> Done<()> {
		cx.io.look()?;
		let Ok(meta) = path.symlink_metadata() else {
			return Ok(());
		};
		// What is removed or renamed must be done after what is inside.
		let inside_first = has_delete(&self.test);
		let test = std::mem::replace(&mut self.test, Test::Empty);
		if !inside_first && level >= self.depth.least {
			self.check(cx, &test, path, name, &meta)?;
		}
		self.test = test;
		if meta.is_dir() && level < self.depth.most {
			for (leaf, path) in entries(path) {
				let name = format!("{}/{leaf}", name.trim_end_matches('/'));
				self.visit(cx, &path, &name, level + 1)?;
			}
		}
		if inside_first && level >= self.depth.least {
			let test = std::mem::replace(&mut self.test, Test::Empty);
			self.check(cx, &test, path, name, &meta)?;
			self.test = test;
		}
		Ok(())
	}

	/// Whether the file is as `test` asks; does what it says on the way.
	fn check(
		&mut self,
		cx: &mut Cx<'_>,
		test: &Test,
		path: &Path,
		name: &str,
		meta: &Metadata,
	) -> Done<bool> {
		Ok(match test {
			Test::Name { pattern, whole, lower } => {
				let text = if *whole {
					name
				} else {
					name.rsplit('/').next().unwrap_or(name)
				};
				if *lower {
					wild(pattern, &text.to_lowercase())
				} else {
					wild(pattern, text)
				}
			},
			Test::Kind(kind) => match kind {
				'd' => meta.is_dir(),
				'l' => meta.is_symlink(),
				_ => meta.is_file(),
			},
			Test::Size { sign, count, unit } => compared(*sign, meta.len().div_ceil(*unit), *count),
			Test::Age { sign, days } => {
				/// A day.
				const DAY: Duration = Duration::from_hours(24);
				let age = meta
					.modified()
					.ok()
					.and_then(|time| SystemTime::now().duration_since(time).ok())
					.unwrap_or_default();
				compared(*sign, age.as_secs() / DAY.as_secs(), *days)
			},
			Test::Empty if meta.is_dir() => {
				fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
			},
			Test::Empty => meta.is_file() && meta.len() == 0,
			Test::Not(test) => !self.check(cx, test, path, name, meta)?,
			Test::All(tests) => {
				for test in tests {
					if !self.check(cx, test, path, name, meta)? {
						return Ok(false);
					}
				}
				true
			},
			Test::Either(left, right) => {
				self.check(cx, left, path, name, meta)? || self.check(cx, right, path, name, meta)?
			},
			Test::Print { end } => {
				write!(cx.io, "{name}{end}")?;
				true
			},
			Test::Delete => {
				if path == cx.shell.state.vfs.home() || name == "." {
					return Ok(true);
				}
				let gone = if meta.is_dir() {
					fs::remove_dir(path)
				} else {
					fs::remove_file(path)
				};
				if let Err(error) = &gone {
					self.code = cx.trouble(name, error)?;
				}
				gone.is_ok()
			},
			Test::Run { all: true, .. } => {
				self.found.push(name.to_owned());
				true
			},
			Test::Run { words, .. } => {
				let words = words.iter().map(|word| word.replace("{}", name)).collect();
				cx.start(words)? == 0
			},
		})
	}
}

/// Whether `test` removes files.
fn has_delete(test: &Test) -> bool {
	match test {
		Test::Delete => true,
		Test::Not(test) => has_delete(test),
		Test::All(tests) => tests.iter().any(has_delete),
		Test::Either(left, right) => has_delete(left) || has_delete(right),
		_ => false,
	}
}

/// The command `-exec … +` runs in `test`.
fn run_for_all(test: &Test) -> Option<&[String]> {
	match test {
		Test::Run { words, all: true } => Some(words),
		Test::All(tests) => tests.iter().find_map(run_for_all),
		Test::Either(left, right) => run_for_all(left).or_else(|| run_for_all(right)),
		_ => None,
	}
}

fn find(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let split = args
		.iter()
		.position(|arg| arg.starts_with('-') || matches!(arg.as_str(), "(" | "!"))
		.unwrap_or(args.len());
	let (places, tests) = args.split_at(split);
	let mut reader = Reader {
		args:  tests.iter().peekable(),
		depth: Depth { least: 0, most: usize::MAX },
		acts:  false,
	};
	let test = match reader.either() {
		Ok(_) if reader.args.peek().is_some() => return cx.fail("unexpected ')'"),
		Ok(test) => test,
		Err(problem) => return cx.fail(&problem),
	};
	let test = if reader.acts {
		test
	} else {
		Test::All(vec![test, Test::Print { end: '\n' }])
	};
	let mut find = Find { test, depth: reader.depth, found: Vec::new(), code: 0 };
	let here = [".".to_owned()];
	for place in if places.is_empty() { &here } else { places } {
		match cx
			.link_path(place)
			.and_then(|path| Ok((path.symlink_metadata()?, path)))
		{
			Ok((_, path)) => find.visit(cx, &path, place, 0)?,
			Err(error) => find.code = cx.trouble(place, &error)?,
		}
	}
	if !find.found.is_empty()
		&& let Some(words) = run_for_all(&find.test)
	{
		let mut words = words[..words.len() - 1].to_vec();
		words.append(&mut find.found);
		find.code = find.code.max(cx.start(words)?);
	}
	Ok(find.code)
}

/// Counts what `tree` showed.
#[derive(Default)]
struct Counts {
	/// Directories.
	dirs:  usize,
	/// Files.
	files: usize,
}

fn tree(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("adCF", "L", &[])? else {
		return Ok(USAGE);
	};
	let depth = match options.value('L').map(str::parse::<usize>) {
		None => usize::MAX,
		Some(Ok(depth)) if depth > 0 => depth,
		Some(_) => return cx.fail("Invalid level, must be greater than 0."),
	};
	let places = if options.rest.is_empty() {
		vec![".".to_owned()]
	} else {
		options.rest.clone()
	};
	let mut counts = Counts::default();
	let mut code = 0;
	for place in places {
		match cx.path(&place) {
			Ok(path) if path.is_dir() => {
				let name = colored(cx, &place, true);
				write!(cx.io, "{name}\n")?;
				branch(cx, &options, &path, "", depth, &mut counts)?;
			},
			Ok(_) => {
				write!(cx.io, "{place}  [error opening dir]\n")?;
				code = 2;
			},
			Err(error) => code = cx.trouble(&place, &error)?,
		}
	}
	let plural = |count: usize, one: &str, many: &str| {
		format!("{count} {}", if count == 1 { one } else { many })
	};
	write!(cx.io, "\n{}", plural(counts.dirs, "directory", "directories"))?;
	if !options.has('d') {
		write!(cx.io, ", {}", plural(counts.files, "file", "files"))?;
	}
	cx.io.write(b"\n")?;
	Ok(code)
}

/// `name` in the color of a directory, on a terminal.
fn colored(cx: &Cx<'_>, name: &str, dir: bool) -> String {
	if dir && cx.io.is_screen() {
		format!("\x1b[34m{name}\x1b[0m")
	} else {
		name.to_owned()
	}
}

/// Prints what is in `dir`, each line after `indent`.
fn branch(
	cx: &mut Cx<'_>,
	options: &super::Options,
	dir: &Path,
	indent: &str,
	depth: usize,
	counts: &mut Counts,
) -> Done<()> {
	let mut shown = entries(dir);
	shown.retain(|(name, path)| {
		(options.has('a') || !name.starts_with('.')) && (!options.has('d') || path.is_dir())
	});
	let last = shown.len().saturating_sub(1);
	for (i, (name, path)) in shown.into_iter().enumerate() {
		let is_dir = path.is_dir();
		let (twig, below) = if i == last {
			("└── ", "    ")
		} else {
			("├── ", "│   ")
		};
		let label = colored(cx, &name, is_dir);
		write!(cx.io, "{indent}{twig}{label}\n")?;
		if is_dir {
			counts.dirs += 1;
			if depth > 1 && !path.is_symlink() {
				branch(cx, options, &path, &format!("{indent}{below}"), depth - 1, counts)?;
			}
		} else {
			counts.files += 1;
		}
	}
	Ok(())
}

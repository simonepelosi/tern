//! Commands on files: `ls`, `cp`, `mv`, `rm`, `mkdir`, `touch`, `du` and the
//! like.

use std::{
	fs::{self, Metadata},
	io,
	path::{Path, PathBuf},
	time::SystemTime,
};

use jiff::{Timestamp, ToSpan, Zoned, tz::TimeZone};

use super::{Command, Cx, USAGE, human};
use crate::shell::{io::Done, run::is_runnable, state::USER, vfs::why};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "ls",
		about:   "list files",
		usage:   "[-1AaFhlRrSt] [file ...]",
		options: &[
			("-a", "Show names that start with a dot too; -A leaves out . and .."),
			("-l", "One file per line with its mode, owner, size and time."),
			("-1", "One name per line."),
			("-R", "Go into directories."),
			("-h", "Sizes as 1.2K rather than in bytes."),
			("-t, -S, -r", "Newest first, largest first, or the other way around."),
			("-F", "Mark directories, programs and links."),
			("-d", "Show directories themselves, not what is in them."),
		],
		run:     ls,
	},
	Command {
		name:    "cd",
		about:   "change directory",
		usage:   "[directory | -]",
		options: &[],
		run:     cd,
	},
	Command {
		name:    "pwd",
		about:   "print the directory",
		usage:   "",
		options: &[],
		run:     pwd,
	},
	Command {
		name:    "mkdir",
		about:   "make directories",
		usage:   "[-pv] directory ...",
		options: &[("-p", "Make the directories above it too.")],
		run:     mkdir,
	},
	Command {
		name:    "rmdir",
		about:   "remove empty directories",
		usage:   "directory ...",
		options: &[],
		run:     rmdir,
	},
	Command {
		name:    "touch",
		about:   "make empty files, or set their time to now",
		usage:   "[-c] file ...",
		options: &[("-c", "Do not make files that are not there.")],
		run:     touch,
	},
	Command {
		name:    "cp",
		about:   "copy files",
		usage:   "[-Rfnv] source ... target",
		options: &[
			("-R, -r", "Copy directories with all in them."),
			("-n", "Do not replace files."),
			("-v", "Say what is copied."),
		],
		run:     cp,
	},
	Command {
		name:    "mv",
		about:   "move or rename files",
		usage:   "[-fnv] source ... target",
		options: &[("-n", "Do not replace files."), ("-v", "Say what is moved.")],
		run:     mv,
	},
	Command {
		name:    "rm",
		about:   "remove files",
		usage:   "[-dfRv] file ...",
		options: &[
			("-R, -r", "Remove directories with all in them."),
			("-f", "Say nothing about files that are not there."),
			("-v", "Say what is removed."),
		],
		run:     rm,
	},
	Command {
		name:    "chmod",
		about:   "change who may read, write and run files",
		usage:   "mode file ...",
		options: &[("mode", "Letters as in +x or u+w, or a number as in 755.")],
		run:     chmod,
	},
	Command {
		name:    "du",
		about:   "show how much room files take",
		usage:   "[-ahs] [-d depth] [file ...]",
		options: &[
			("-h", "Sizes as 1.2K."),
			("-s", "Only the total of each."),
			("-a", "Files too, not only directories."),
			("-d depth", "Only so many directories deep."),
		],
		run:     du,
	},
	Command { name: "df", about: "show the disk", usage: "[-h]", options: &[], run: df },
];

/// Half a year, after which `ls -l` shows the year instead of the time.
const OLD_MONTHS: i64 = 6;

/// A file `ls` shows.
struct Shown {
	/// Its name as shown.
	name: String,
	/// Where it is.
	path: PathBuf,
	/// What it is, links not followed.
	meta: Metadata,
}

/// The mode, link count and 512-byte blocks of a file.
#[cfg(unix)]
fn unix(meta: &Metadata) -> (u32, u64, u64) {
	use std::os::unix::fs::MetadataExt;
	(meta.mode(), meta.nlink(), meta.blocks())
}

/// The mode, link count and 512-byte blocks of a file.
#[cfg(not(unix))]
fn unix(meta: &Metadata) -> (u32, u64, u64) {
	(if meta.is_dir() { 0o755 } else { 0o644 }, 1, meta.len().div_ceil(512))
}

/// `drwxr-xr-x` for a file.
fn mode(meta: &Metadata) -> String {
	let bits = unix(meta).0;
	let mut out = String::from(if meta.is_dir() {
		"d"
	} else if meta.is_symlink() {
		"l"
	} else {
		"-"
	});
	for (i, letter) in "rwxrwxrwx".chars().enumerate() {
		out.push(if bits & (0o400 >> i) != 0 {
			letter
		} else {
			'-'
		});
	}
	out
}

/// When a file changed, as `ls -l` shows it.
fn time(meta: &Metadata, now: &Zoned) -> String {
	let changed = meta
		.modified()
		.ok()
		.and_then(|time| Timestamp::try_from(time).ok())
		.unwrap_or_default()
		.to_zoned(TimeZone::system());
	let old = now
		.checked_sub(OLD_MONTHS.months())
		.is_ok_and(|limit| changed < limit);
	changed
		.strftime(if old { "%b %e  %Y" } else { "%b %e %H:%M" })
		.to_string()
}

/// A name as a terminal can show it.
fn printable(name: &str) -> String {
	name
		.chars()
		.map(|c| if c.is_control() { '?' } else { c })
		.collect()
}

impl Shown {
	/// Its name in its color, if `color`, with the mark of `-F` if `mark`.
	fn label(&self, color: bool, mark: bool) -> String {
		let runnable = !self.meta.is_dir() && !self.meta.is_symlink() && is_runnable(&self.path);
		let (code, sign) = if self.meta.is_dir() {
			("34", "/")
		} else if self.meta.is_symlink() {
			("35", "@")
		} else if runnable {
			("31", "*")
		} else {
			("", "")
		};
		let sign = if mark { sign } else { "" };
		if color && !code.is_empty() {
			format!("\x1b[{code}m{}\x1b[39;49m{sign}", self.name)
		} else {
			format!("{}{sign}", self.name)
		}
	}
}

fn ls(cx: &mut Cx<'_>) -> Done {
	let long = [("all", 'a'), ("almost-all", 'A'), ("recursive", 'R'), ("color", 'G')];
	let Some(mut options) = cx.options("1AaCFGhlRrStdp", "", &long)? else {
		return Ok(USAGE);
	};
	if options.rest.is_empty() {
		options.rest.push(".".to_owned());
	}
	let mut failed = false;
	let (mut files, mut dirs) = (Vec::new(), Vec::new());
	for name in &options.rest {
		let found = cx.link_path(name).and_then(|path| {
			let meta = path.symlink_metadata()?;
			// A link to a directory is listed as the directory.
			match meta.is_symlink().then(|| cx.path(name)) {
				Some(Ok(real)) if !options.has('l') && real.is_dir() => {
					Ok((real.clone(), real.symlink_metadata()?))
				},
				_ => Ok((path, meta)),
			}
		});
		match found {
			Ok((path, meta)) => {
				let dir = meta.is_dir() && !options.has('d');
				let shown = Shown { name: printable(name), path, meta };
				if dir {
					dirs.push(shown)
				} else {
					files.push(shown)
				}
			},
			Err(error) => {
				failed = true;
				cx.trouble(name, &error)?;
			},
		}
	}
	let titles = options.has('R') || options.rest.len() > 1;
	let mut first = files.is_empty();
	if !files.is_empty() {
		list(cx, &options, files, false)?;
	}
	sort(&options, &mut dirs);
	dirs.reverse();
	while let Some(dir) = dirs.pop() {
		if !first {
			cx.io.write(b"\n")?;
		}
		if titles && !(first && dir.name == ".") {
			write!(cx.io, "{}:\n", dir.name)?;
		}
		first = false;
		let entries = match fs::read_dir(&dir.path) {
			Ok(entries) => entries,
			Err(error) => {
				failed = true;
				cx.trouble(&dir.name, &error)?;
				continue;
			},
		};
		let all = options.has('a');
		let mut shown: Vec<Shown> = entries
			.flatten()
			.filter_map(|entry| {
				let name = entry.file_name().to_string_lossy().into_owned();
				let hidden = name.starts_with('.') && !all && !options.has('A');
				(!hidden).then_some(())?;
				Some(Shown { name: printable(&name), meta: entry.metadata().ok()?, path: entry.path() })
			})
			.collect();
		if options.has('R') {
			let mut below: Vec<Shown> = shown
				.iter()
				.filter(|file| file.meta.is_dir())
				.map(|file| Shown {
					name: format!("{}/{}", dir.name.trim_end_matches('/'), file.name),
					path: file.path.clone(),
					meta: file.meta.clone(),
				})
				.collect();
			sort(&options, &mut below);
			dirs.extend(below.into_iter().rev());
		}
		if all && !options.has('A') {
			// The home's own parent is outside; it shows as the home does.
			let above = if dir.path == cx.shell.state.vfs.home() {
				dir.path.clone()
			} else {
				dir.path.parent().unwrap_or(&dir.path).to_path_buf()
			};
			for (name, path) in [(".", dir.path.clone()), ("..", above)] {
				if let Ok(meta) = path.symlink_metadata() {
					shown.push(Shown { name: name.to_owned(), path, meta });
				}
			}
		}
		list(cx, &options, shown, true)?;
	}
	Ok(i32::from(failed))
}

/// Puts `files` in the order asked for.
fn sort(options: &super::Options, files: &mut [Shown]) {
	files.sort_by(|a, b| a.name.cmp(&b.name));
	if options.has('S') {
		files.sort_by_key(|file| std::cmp::Reverse(file.meta.len()));
	} else if options.has('t') {
		files.sort_by_key(|file| std::cmp::Reverse(file.meta.modified().ok()));
	}
	if options.has('r') {
		files.reverse();
	}
}

/// Prints `files` as `options` ask; `total` heads a long list with its size.
fn list(cx: &mut Cx<'_>, options: &super::Options, mut files: Vec<Shown>, total: bool) -> Done<()> {
	sort(options, &mut files);
	let screen = cx.io.is_screen();
	let color = screen || options.has('G');
	let mark = options.has('F') || options.has('p');
	if options.has('l') {
		return list_long(cx, options, &files, total, color, mark);
	}
	if !screen && !options.has('C') || options.has('1') {
		for file in &files {
			write!(cx.io, "{}\n", file.label(color, mark))?;
		}
		return Ok(());
	}
	let extra = usize::from(mark);
	let widest = files
		.iter()
		.map(|file| xutf::width_str(&file.name))
		.max()
		.unwrap_or(0);
	let width = widest + extra + 2;
	// The last column needs no gap after it.
	let columns = ((cx.io.cols() + 2) / width).max(1);
	let rows = files.len().div_ceil(columns);
	for row in 0..rows {
		let mut gap = 0;
		for file in files.iter().skip(row).step_by(rows) {
			write!(cx.io, "{:gap$}{}", "", file.label(color, mark))?;
			let sign = file.label(false, mark).len() - file.name.len();
			gap = width - xutf::width_str(&file.name) - sign;
		}
		cx.io.write(b"\n")?;
	}
	Ok(())
}

/// `ls -l`.
fn list_long(
	cx: &mut Cx<'_>,
	options: &super::Options,
	files: &[Shown],
	total: bool,
	color: bool,
	mark: bool,
) -> Done<()> {
	let size = |meta: &Metadata| {
		if options.has('h') {
			human(meta.len())
		} else {
			meta.len().to_string()
		}
	};
	if total {
		let blocks: u64 = files.iter().map(|file| unix(&file.meta).2).sum();
		write!(cx.io, "total {blocks}\n")?;
	}
	let width = files
		.iter()
		.map(|file| size(&file.meta).len())
		.max()
		.unwrap_or(0);
	let links = files
		.iter()
		.map(|file| unix(&file.meta).1.to_string().len())
		.max()
		.unwrap_or(0);
	let now = Zoned::now();
	for file in files {
		write!(
			cx.io,
			"{}  {:>links$} {USER}  staff  {:>width$} {} {}",
			mode(&file.meta),
			unix(&file.meta).1,
			size(&file.meta),
			time(&file.meta, &now),
			file.label(color, mark)
		)?;
		if file.meta.is_symlink()
			&& let Ok(target) = fs::read_link(&file.path)
		{
			let target = cx.shell.state.vfs.scrub(&target.to_string_lossy());
			write!(cx.io, " -> {}", printable(&target))?;
		}
		cx.io.write(b"\n")?;
	}
	Ok(())
}

fn cd(cx: &mut Cx<'_>) -> Done {
	let state = &cx.shell.state;
	let (name, dir) = match cx.args {
		[] => ("~", Ok(state.vfs.home().to_path_buf())),
		[name] if name == "-" => ("-", Ok(state.before.clone())),
		[name] => (name.as_str(), cx.path(name)),
		_ => return cx.fail("too many arguments"),
	};
	let dir = dir.and_then(|dir| {
		if dir.metadata()?.is_dir() {
			Ok(dir)
		} else {
			Err(io::ErrorKind::NotADirectory.into())
		}
	});
	match dir {
		Ok(dir) => {
			cx.shell.state.enter(dir);
			if name == "-" {
				let shown = cx.shell.state.vfs.tilde(&cx.shell.state.cwd);
				write!(cx.io, "{shown}\n")?;
			}
			Ok(0)
		},
		Err(error) => cx.fail(&format!("{}: {name}", why(&error).to_lowercase())),
	}
}

fn pwd(cx: &mut Cx<'_>) -> Done {
	let shown = cx.shell.state.vfs.show(&cx.shell.state.cwd);
	write!(cx.io, "{shown}\n")?;
	Ok(0)
}

fn mkdir(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("pv", "m", &[("parents", 'p'), ("verbose", 'v')])? else {
		return Ok(USAGE);
	};
	if options.rest.is_empty() {
		return cx.misused("missing operand");
	}
	let mut code = 0;
	for name in &options.rest {
		let made = if options.has('p') {
			make_all(cx, name)
		} else {
			cx.path(name).and_then(fs::create_dir)
		};
		match made {
			Ok(()) if options.has('v') => write!(cx.io, "{name}\n")?,
			Ok(()) => {},
			Err(error) => code = cx.trouble(name, &error)?,
		}
	}
	Ok(code)
}

/// Makes the directory `name` and those above it.
fn make_all(cx: &Cx<'_>, name: &str) -> io::Result<()> {
	// Each part on its own: a path is only known to stay inside the home
	// once what is above it is there.
	let ends = name
		.match_indices('/')
		.map(|(at, _)| at)
		.chain([name.len()]);
	for end in ends.filter(|&end| end > 0) {
		let path = match cx.path(&name[..end]) {
			// `/Users` is above the home and not to be made.
			Err(_) if name.starts_with('/') && end < name.len() => continue,
			path => path?,
		};
		if !path.is_dir() {
			fs::create_dir(&path)?;
		}
	}
	Ok(())
}

fn rmdir(cx: &mut Cx<'_>) -> Done {
	if cx.args.is_empty() {
		return cx.misused("missing operand");
	}
	let mut code = 0;
	for name in cx.args {
		let removed = cx.link_path(name).and_then(|path| {
			if path == cx.shell.state.vfs.home() {
				return Err(io::ErrorKind::PermissionDenied.into());
			}
			fs::remove_dir(path)
		});
		if let Err(error) = removed {
			code = cx.trouble(name, &error)?;
		}
	}
	Ok(code)
}

fn touch(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("cam", "", &[("no-create", 'c')])? else {
		return Ok(USAGE);
	};
	if options.rest.is_empty() {
		return cx.misused("missing operand");
	}
	let mut code = 0;
	for name in &options.rest {
		let touched = cx.path(name).and_then(|path| {
			if path.is_dir() {
				return fs::File::open(path)?.set_modified(SystemTime::now());
			}
			if options.has('c') && !path.exists() {
				return Ok(());
			}
			fs::OpenOptions::new()
				.create(true)
				.append(true)
				.open(path)?
				.set_modified(SystemTime::now())
		});
		if let Err(error) = touched {
			code = cx.trouble(name, &error)?;
		}
	}
	Ok(code)
}

/// The sources and the target of `cp` and `mv`, and whether the target is a
/// directory to put them in. `None` when they make no sense, which the user
/// was told.
fn operands(cx: &mut Cx<'_>, names: &[String]) -> Done<Option<(Vec<String>, String, bool)>> {
	let Some((target, sources)) = names
		.split_last()
		.filter(|(_, sources)| !sources.is_empty())
	else {
		cx.misused("missing operand")?;
		return Ok(None);
	};
	let into = cx.path(target).is_ok_and(|path| path.is_dir());
	if !into && (sources.len() > 1 || target.ends_with('/')) {
		cx.fail(&format!("{target}: Not a directory"))?;
		return Ok(None);
	}
	Ok(Some((sources.to_vec(), target.clone(), into)))
}

/// The name of `source` put into the directory `target`.
fn inside(cx: &Cx<'_>, source: &str, target: &str) -> io::Result<(String, PathBuf)> {
	let dir = cx.path(target)?;
	let real = cx.link_path(source)?;
	let leaf = real.file_name().unwrap_or_default();
	let shown = format!("{}/{}", target.trim_end_matches('/'), leaf.to_string_lossy());
	let path = dir.join(leaf);
	// A link there leads where it leads: ask the way again.
	Ok((
		shown.clone(),
		if path.is_symlink() {
			cx.path(&shown)?
		} else {
			path
		},
	))
}

fn cp(cx: &mut Cx<'_>) -> Done {
	let long = [("recursive", 'r'), ("force", 'f'), ("no-clobber", 'n'), ("verbose", 'v')];
	let Some(options) = cx.options("Rrafnvpi", "", &long)? else {
		return Ok(USAGE);
	};
	let deep = options.has('R') || options.has('r') || options.has('a');
	let Some((sources, target, into)) = operands(cx, &options.rest)? else {
		return Ok(1);
	};
	let mut code = 0;
	for source in sources {
		let paths = cx.path(&source).and_then(|from| {
			from.metadata()?;
			let to = if into {
				inside(cx, &source, &target)?
			} else {
				(target.clone(), cx.path(&target)?)
			};
			Ok((from, to))
		});
		let (from, (shown, to)) = match paths {
			Ok(paths) => paths,
			Err(error) => {
				code = cx.trouble(&source, &error)?;
				continue;
			},
		};
		if from == to {
			code = cx.fail(&format!("{shown} and {source} are identical (not copied)."))?;
		} else if from.is_dir() && !deep {
			code = cx.fail(&format!("{source} is a directory (not copied)."))?;
		} else if to.starts_with(&from) {
			code = cx.fail(&format!("{source}: unable to copy a directory into itself, {shown}"))?;
		} else if options.has('n') && to.exists() {
			code = 1;
		} else {
			let verbose = options.has('v');
			code = code.max(copy(cx, &from, &to, &source, &shown, verbose)?);
		}
	}
	Ok(code)
}

/// Copies the file or directory at `from` to `to`, links as links.
fn copy(cx: &mut Cx<'_>, from: &Path, to: &Path, source: &str, shown: &str, verbose: bool) -> Done {
	cx.io.look()?;
	if verbose {
		write!(cx.io, "{source} -> {shown}\n")?;
	}
	let copied = from.symlink_metadata().and_then(|meta| {
		// A link in the way is replaced, not followed: it may lead outside.
		if to.is_symlink() {
			fs::remove_file(to)?;
		}
		if meta.is_dir() {
			if !to.is_dir() {
				fs::create_dir(to)?;
			}
			return fs::read_dir(from).map(Some);
		}
		if to.is_dir() {
			return Err(io::ErrorKind::IsADirectory.into());
		}
		if meta.is_symlink() {
			stencil_os::fs::copy_link(from, to)?;
		} else {
			fs::copy(from, to)?;
		}
		Ok(None)
	});
	let mut code = 0;
	match copied {
		Ok(entries) => {
			for entry in entries.into_iter().flatten().flatten() {
				let name = entry.file_name();
				let leaf = name.to_string_lossy();
				code = code.max(copy(
					cx,
					&entry.path(),
					&to.join(&name),
					&format!("{source}/{leaf}"),
					&format!("{shown}/{leaf}"),
					verbose,
				)?);
			}
		},
		Err(error) => code = cx.trouble(shown, &error)?,
	}
	Ok(code)
}

fn mv(cx: &mut Cx<'_>) -> Done {
	let long = [("force", 'f'), ("no-clobber", 'n'), ("verbose", 'v')];
	let Some(options) = cx.options("fnvi", "", &long)? else {
		return Ok(USAGE);
	};
	let Some((sources, target, into)) = operands(cx, &options.rest)? else {
		return Ok(1);
	};
	let mut code = 0;
	for source in sources {
		let moved = cx.link_path(&source).and_then(|from| {
			from.symlink_metadata()?;
			let (shown, to) = if into {
				inside(cx, &source, &target)?
			} else {
				(target.clone(), cx.path(&target)?)
			};
			if from == to || (options.has('n') && to.exists()) {
				return Ok(None);
			}
			if to.starts_with(&from) {
				return Err(io::ErrorKind::InvalidInput.into());
			}
			fs::rename(&from, &to)?;
			Ok(Some((shown, from, to)))
		});
		match moved {
			Ok(Some((shown, from, to))) => {
				follow(cx, &from, &to);
				if options.has('v') {
					write!(cx.io, "{source} -> {shown}\n")?;
				}
			},
			Ok(None) => {},
			Err(error) => {
				code = cx.fail(&format!("rename {source} to {target}: {}", why(&error)))?;
			},
		}
	}
	Ok(code)
}

/// Keeps the shell in its directory when that moved from `from` to `to`, as
/// a real one stays by the directory itself.
fn follow(cx: &mut Cx<'_>, from: &Path, to: &Path) {
	if let Ok(rest) = cx.shell.state.cwd.strip_prefix(from) {
		let cwd = if rest.as_os_str().is_empty() {
			to.to_path_buf()
		} else {
			to.join(rest)
		};
		let before = cx.shell.state.before.clone();
		cx.shell.state.enter(cwd);
		cx.shell.state.before = before;
	}
}

fn rm(cx: &mut Cx<'_>) -> Done {
	let long = [("recursive", 'r'), ("force", 'f'), ("verbose", 'v'), ("dir", 'd')];
	let Some(options) = cx.options("Rrfvdi", "", &long)? else {
		return Ok(USAGE);
	};
	let force = options.has('f');
	if options.rest.is_empty() {
		return if force {
			Ok(0)
		} else {
			cx.misused("missing operand")
		};
	}
	let deep = options.has('R') || options.has('r');
	let mut code = 0;
	for name in &options.rest {
		let path = cx
			.link_path(name)
			.and_then(|path| Ok((path.symlink_metadata()?, path)));
		let (meta, path) = match path {
			Ok(found) => found,
			Err(error) if force && error.kind() == io::ErrorKind::NotFound => continue,
			Err(error) => {
				code = cx.trouble(name, &error)?;
				continue;
			},
		};
		let leaf = name
			.trim_end_matches('/')
			.rsplit('/')
			.next()
			.unwrap_or_default();
		if path == cx.shell.state.vfs.home() {
			code = cx.fail("the home directory may not be removed; `rm -rf ~/*` empties it")?;
			continue;
		}
		if matches!(leaf, "." | "..") {
			code = cx.fail("\".\" and \"..\" may not be removed")?;
			continue;
		}
		if meta.is_dir() && !deep && !options.has('d') {
			code = cx.fail(&format!("{name}: is a directory"))?;
			continue;
		}
		if meta.is_dir() && deep {
			code = code.max(remove_all(cx, &path, name, options.has('v'))?);
			continue;
		}
		let removed = if meta.is_dir() {
			fs::remove_dir(&path)
		} else {
			fs::remove_file(&path)
		};
		match removed {
			Ok(()) if options.has('v') => write!(cx.io, "{name}\n")?,
			Ok(()) => {},
			Err(error) => code = cx.trouble(name, &error)?,
		}
	}
	Ok(code)
}

/// Removes the directory at `path` and all in it, links themselves.
fn remove_all(cx: &mut Cx<'_>, path: &Path, name: &str, verbose: bool) -> Done {
	cx.io.look()?;
	let mut code = 0;
	for entry in fs::read_dir(path).into_iter().flatten().flatten() {
		let name = format!("{name}/{}", entry.file_name().to_string_lossy());
		if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
			code = code.max(remove_all(cx, &entry.path(), &name, verbose)?);
		} else if let Err(error) = fs::remove_file(entry.path()) {
			code = cx.trouble(&name, &error)?;
		} else if verbose {
			write!(cx.io, "{name}\n")?;
		}
	}
	if let Err(error) = fs::remove_dir(path) {
		return cx.trouble(name, &error);
	}
	if verbose {
		write!(cx.io, "{name}\n")?;
	}
	Ok(code)
}

/// The mode `text` makes of `bits`: `755`, `+x`, `u+w,go-r`; `None` when it
/// is none.
fn changed_mode(text: &str, bits: u32) -> Option<u32> {
	if text.starts_with(|c: char| c.is_ascii_digit()) {
		return u32::from_str_radix(text, 8)
			.ok()
			.filter(|mode| *mode <= 0o7777);
	}
	let mut bits = bits & 0o7777;
	for clause in text.split(',') {
		let at = clause.find(['+', '-', '='])?;
		let who = &clause[..at];
		let mut mask = 0;
		for c in who.chars() {
			mask |= match c {
				'u' => 0o700,
				'g' => 0o070,
				'o' => 0o007,
				'a' => 0o777,
				_ => return None,
			};
		}
		if who.is_empty() {
			mask = 0o777;
		}
		let mut set = 0;
		for c in clause[at + 1..].chars() {
			set |= match c {
				'r' => 0o444,
				'w' => 0o222,
				'x' => 0o111,
				_ => return None,
			};
		}
		match clause.as_bytes()[at] {
			b'+' => bits |= set & mask,
			b'-' => bits &= !(set & mask),
			_ => bits = bits & !mask | set & mask,
		}
	}
	Some(bits)
}

fn chmod(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let [mode, files @ ..] = args else {
		return cx.misused("missing operand");
	};
	if files.is_empty() {
		return cx.misused("missing operand");
	}
	if changed_mode(mode, 0).is_none() {
		return cx.fail(&format!("Invalid file mode: {mode}"));
	}
	let mut code = 0;
	for name in files {
		let set = cx.path(name).and_then(|path| {
			let bits = changed_mode(mode, unix(&path.metadata()?).0).unwrap_or_default();
			set_mode(&path, bits)
		});
		if let Err(error) = set {
			code = cx.trouble(name, &error)?;
		}
	}
	Ok(code)
}

/// Sets the mode of the file at `path`.
#[cfg(unix)]
fn set_mode(path: &Path, bits: u32) -> io::Result<()> {
	use std::os::unix::fs::PermissionsExt;
	fs::set_permissions(path, fs::Permissions::from_mode(bits))
}

/// Sets the mode of the file at `path`: only whether it may be written.
#[cfg(not(unix))]
fn set_mode(path: &Path, bits: u32) -> io::Result<()> {
	let mut permissions = path.metadata()?.permissions();
	permissions.set_readonly(bits & 0o222 == 0);
	fs::set_permissions(path, permissions)
}

/// The 512-byte blocks of everything at `path`, without printing.
fn blocks(path: &Path) -> u64 {
	let Ok(meta) = path.symlink_metadata() else {
		return 0;
	};
	let own = unix(&meta).2;
	if !meta.is_dir() {
		return own;
	}
	let entries = fs::read_dir(path).into_iter().flatten().flatten();
	own + entries.map(|entry| blocks(&entry.path())).sum::<u64>()
}

fn du(cx: &mut Cx<'_>) -> Done {
	let long = [("human-readable", 'h'), ("summarize", 's'), ("all", 'a'), ("max-depth", 'd')];
	let Some(mut options) = cx.options("ahsk", "d", &long)? else {
		return Ok(USAGE);
	};
	let depth = match options.value('d').map(str::parse) {
		_ if options.has('s') => 0,
		Some(Ok(depth)) => depth,
		Some(Err(_)) => return cx.misused("the depth must be a number"),
		None => usize::MAX,
	};
	if options.rest.is_empty() {
		options.rest.push(".".to_owned());
	}
	let mut code = 0;
	for name in &options.rest {
		match cx
			.path(name)
			.and_then(|path| Ok((path.symlink_metadata()?, path)))
		{
			Ok((_, path)) => {
				measure(cx, &options, &path, name, depth, true)?;
			},
			Err(error) => code = cx.trouble(name, &error)?,
		}
	}
	Ok(code)
}

/// Prints the size of what is at `path`, down to `depth`; its blocks.
fn measure(
	cx: &mut Cx<'_>,
	options: &super::Options,
	path: &Path,
	name: &str,
	depth: usize,
	top: bool,
) -> Done<u64> {
	cx.io.look()?;
	let meta = path.symlink_metadata().ok();
	let dir = meta.as_ref().is_some_and(Metadata::is_dir);
	let mut total = meta.map_or(0, |meta| unix(&meta).2);
	if dir {
		let mut entries: Vec<PathBuf> = fs::read_dir(path)
			.into_iter()
			.flatten()
			.flatten()
			.map(|entry| entry.path())
			.collect();
		entries.sort_unstable();
		for entry in entries {
			let leaf = entry
				.file_name()
				.unwrap_or_default()
				.to_string_lossy()
				.into_owned();
			total += if depth == 0 {
				blocks(&entry)
			} else {
				let name = format!("{}/{leaf}", name.trim_end_matches('/'));
				measure(cx, options, &entry, &name, depth - 1, false)?
			};
		}
	}
	if dir || top || options.has('a') {
		let size = if options.has('h') {
			format!("{:>4}", human(total * 512))
		} else if options.has('k') {
			total.div_ceil(2).to_string()
		} else {
			total.to_string()
		};
		write!(cx.io, "{size}\t{name}\n")?;
	}
	Ok(total)
}

fn df(cx: &mut Cx<'_>) -> Done {
	if cx.options("hk", "", &[])?.is_none() {
		return Ok(USAGE);
	}
	let used = human(blocks(cx.shell.state.vfs.home()) * 512);
	write!(
		cx.io,
		"Filesystem    Used Mounted on\ndemo       {used:>7} {}\n\nThe demo computer has no disk of \
		 its own: its files are kept in the app.\n",
		crate::shell::vfs::HOME
	)?;
	Ok(0)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn modes_change_as_chmod_words_them() {
		assert_eq!(changed_mode("+x", 0o644), Some(0o755));
		assert_eq!(changed_mode("go-r,u=rw", 0o755), Some(0o611));
		assert_eq!(changed_mode("700", 0o644), Some(0o700));
		assert_eq!(changed_mode("banana", 0o644), None);
	}
}

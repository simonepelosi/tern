//! Branches: `branch`, `checkout` and `switch`.

use gix::bstr::ByteSlice as _;

use super::{
	Die, Res,
	args::{Arg, Args},
	commit, config, diff, err, error, fatal, files,
	format::{self, GREEN, RED, paint},
	git::{Git, Id, Tree},
	out, quiet,
	refs::{self, Filter, Head, Ref, branch_name, short},
	worktree::{Move, Paths, Work},
};

/// What `git branch` was asked to do besides listing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Do {
	List,
	Create,
	Delete,
	Move,
	Copy,
	Track,
	Untrack,
	Current,
}

/// `git branch`.
pub fn branch(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut what = None;
	let (mut force, mut remotes, mut all, mut silent) = (false, false, false, false);
	let mut verbose = 0;
	let mut form = None;
	let mut asked = None;
	let mut up = None;
	let mut track = None;
	let mut filter = Filter::default();
	let mut names: Vec<&str> = Vec::new();
	let mut filtered = false;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('d') | Arg::Long("delete") => what = Some(Do::Delete),
			Arg::Short('D') => (what, force) = (Some(Do::Delete), true),
			Arg::Short('m') | Arg::Long("move") => what = Some(Do::Move),
			Arg::Short('M') => (what, force) = (Some(Do::Move), true),
			Arg::Short('c') | Arg::Long("copy") => what = Some(Do::Copy),
			Arg::Short('C') => (what, force) = (Some(Do::Copy), true),
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Short('l') | Arg::Long("list") => what = Some(Do::List),
			Arg::Short('r') | Arg::Long("remotes") => remotes = true,
			Arg::Short('a') | Arg::Long("all") => all = true,
			Arg::Short('v') | Arg::Long("verbose") => verbose += 1,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('u') | Arg::Long("set-upstream-to") => {
				what = Some(Do::Track);
				up = Some(args.value()?);
			},
			Arg::Long("unset-upstream") => what = Some(Do::Untrack),
			Arg::Long("show-current") => what = Some(Do::Current),
			Arg::Short('t') | Arg::Long("track") => track = Some(true),
			Arg::Long("no-track") => track = Some(false),
			Arg::Long("format") => form = Some(args.value()?),
			Arg::Long("sort") => filter.sort.push(args.value()?),
			Arg::Long("color") => asked = Some(args.attached().is_none_or(|when| when == "always")),
			Arg::Long("no-color") => asked = Some(false),
			Arg::Long("no-column" | "column" | "abbrev" | "no-abbrev") => drop(args.attached()),
			Arg::Long("edit-description") => return Err(args.refused("this git starts no editor")),
			Arg::Long(name) => {
				if !filter.option(git, name, args)? {
					return Err(args.unknown());
				}
				filtered = true;
			},
			Arg::Dashes => {},
			Arg::Value(name) => names.push(name),
			Arg::Short(_) => return Err(args.unknown()),
		}
	}
	let listing = names.is_empty() || filtered;
	match what.unwrap_or(if listing { Do::List } else { Do::Create }) {
		Do::List => {
			let color = git.color(asked, "branch");
			list(git, &names, &filter, form, (remotes, all, verbose), color)
		},
		Do::Current => {
			if let Some(name) = git.head()?.branch() {
				out!(git, "{name}\n");
			}
			Ok(())
		},
		Do::Create => {
			let (name, from) = match names.as_slice() {
				[name] => (*name, None),
				[name, from] => (*name, Some(*from)),
				_ => {
					return Err(Die {
						code: 129,
						text: String::from(
							"usage: git branch [<options>] [-f] <branch-name> [<start-point>]\n",
						),
					});
				},
			};
			create(git, name, from, force, track)
		},
		Do::Delete => delete(git, &names, remotes, force, silent),
		Do::Move | Do::Copy => {
			let copy = what == Some(Do::Copy);
			let head = git.head()?;
			let (from, to) = match names.as_slice() {
				[to] => (
					head
						.branch()
						.ok_or_else(|| fatal("cannot rename the current branch while not on any"))?,
					*to,
				),
				[from, to] => (*from, *to),
				_ => return Err(fatal("branch name required")),
			};
			rename(git, from, to, force, copy)
		},
		Do::Track | Do::Untrack => {
			let head = git.head()?;
			let name = match names.first() {
				Some(name) => *name,
				None => head.branch().ok_or_else(|| {
					fatal("could not set upstream of HEAD when it does not point to any branch")
				})?,
			};
			if git.lookup(&format!("refs/heads/{name}"))?.is_none() {
				return Err(fatal(format_args!("branch '{name}' does not exist")));
			}
			let Some(up) = up else {
				if git.upstream(name).is_none() {
					return Err(fatal(format_args!("branch '{name}' has no upstream information")));
				}
				config::set_local(git, &format!("branch.{name}.remote"), None)?;
				return config::set_local(git, &format!("branch.{name}.merge"), None);
			};
			let full = git
				.full_name(up)?
				.filter(|full| full.starts_with("refs/heads/") || full.starts_with("refs/remotes/"))
				.ok_or_else(|| {
					fatal(format_args!("the requested upstream branch '{up}' does not exist"))
				})?;
			follow(git, name, &full, silent)
		},
	}
}

/// Lists branches.
fn list(
	git: &Git<'_>,
	patterns: &[&str],
	filter: &Filter<'_>,
	form: Option<&str>,
	(remotes, all, verbose): (bool, bool, u8),
	color: bool,
) -> Res {
	let mut found = Vec::new();
	if !remotes || all {
		found.extend(git.refs("refs/heads/")?);
	}
	if remotes || all {
		found.extend(git.refs("refs/remotes/")?);
	}
	found.retain(|r| {
		patterns.is_empty()
			|| patterns.iter().any(|pattern| {
				gix::glob::wildmatch(
					pattern.as_bytes().as_bstr(),
					short(&r.name).as_bytes().as_bstr(),
					gix::glob::wildmatch::Mode::empty(),
				)
			})
	});
	filter.apply(git, &mut found)?;
	if let Some(form) = form {
		for r in &found {
			git.put(&refs::expand(git, r, form, Some(color))?);
			git.put(b"\n");
		}
		return Ok(());
	}
	let head = git.head()?;
	let elsewhere: Vec<(String, std::path::PathBuf)> = git
		.worktrees()?
		.into_iter()
		.filter(|tree| Some(tree.path.as_path()) != git.root().ok())
		.filter_map(|tree| match tree.head {
			Head::Branch { name, .. } => Some((name, tree.path)),
			Head::Detached(_) => None,
		})
		.collect();
	let detached = match head {
		Head::Detached(id) if (!remotes || all) && patterns.is_empty() => Some(id),
		_ => None,
	};
	let away = |git: &Git<'_>, id: Id| -> String {
		if git.dir.join("rebase-merge").is_dir() {
			let name =
				std::fs::read_to_string(git.dir.join("rebase-merge/head-name")).unwrap_or_default();
			return format!("(no branch, rebasing {})", short(name.trim()));
		}
		let (word, name) = detached_name(git, id);
		format!("(HEAD detached {word} {name})")
	};
	// `remotes/origin/main` once local branches are listed too.
	let shown = |r: &Ref| -> String {
		let name = short(&r.name);
		if all && r.name.starts_with("refs/remotes/") {
			format!("remotes/{name}")
		} else {
			name.to_owned()
		}
	};
	let mut rows: Vec<(Option<&Ref>, String, Id)> = Vec::new();
	if let Some(id) = detached {
		rows.push((None, away(git, id), id));
	}
	rows.extend(found.iter().map(|r| (Some(r), shown(r), r.id)));
	let width = rows
		.iter()
		.map(|(_, name, _)| name.chars().count())
		.max()
		.unwrap_or(0);
	for (r, name, id) in rows {
		let (mark, code) = match r {
			None => ("* ", GREEN),
			Some(r) if matches!(&head, Head::Branch { name, .. } if *name == r.name) => ("* ", GREEN),
			Some(r) if elsewhere.iter().any(|(name, _)| *name == r.name) => ("+ ", format::CYAN),
			Some(r) if r.name.starts_with("refs/remotes/") => ("  ", RED),
			Some(_) => ("  ", ""),
		};
		let code = if color { code } else { "" };
		out!(git, "{mark}");
		if verbose == 0 || r.is_some_and(|r| r.symref.is_some()) {
			let pad = if verbose > 0 {
				width.saturating_sub(name.chars().count())
			} else {
				0
			};
			out!(git, "{}{}", paint(code, &name), " ".repeat(pad));
			if let Some(to) = r.and_then(|r| r.symref.as_deref()) {
				out!(git, " -> {}", short(to));
			}
			out!(git, "\n");
			continue;
		}
		let pad = " ".repeat(width - name.chars().count());
		let commit = git.commit(git.peel(id)?.1)?;
		let mut follows = String::new();
		if let Some(up) = r
			.and_then(|r| r.name.strip_prefix("refs/heads/"))
			.and_then(|name| git.upstream(name))
		{
			let distance = match git.lookup(&up.track)? {
				None => String::from("gone"),
				Some(theirs) => {
					let (ahead, behind) = git.ahead_behind(commit.id, git.peel(theirs)?.1)?;
					let mut parts = Vec::new();
					if ahead > 0 {
						parts.push(format!("ahead {ahead}"));
					}
					if behind > 0 {
						parts.push(format!("behind {behind}"));
					}
					parts.join(", ")
				},
			};
			if verbose > 1 {
				let name = paint(if color { "\x1b[34m" } else { "" }, short(&up.track));
				follows = if distance.is_empty() {
					format!("[{name}] ")
				} else {
					format!("[{name}: {distance}] ")
				};
			} else if !distance.is_empty() {
				follows = format!("[{distance}] ");
			}
		}
		let mut place = String::new();
		if verbose > 1
			&& let Some(r) = r
			&& let Some((_, path)) = elsewhere.iter().find(|(name, _)| *name == r.name)
		{
			place = format!("({}) ", paint(if color { format::CYAN } else { "" }, path.display()));
		}
		out!(
			git,
			"{}{pad} {} {place}{follows}{}\n",
			paint(code, &name),
			git.short(commit.id),
			commit.subject()
		);
	}
	Ok(())
}

/// How git names a detached `HEAD` at `id`: `at` or `from`, and where.
pub fn detached_name(git: &Git<'_>, id: Id) -> (&'static str, String) {
	let from = git.log_of("HEAD").ok().and_then(|log| {
		log.iter()
			.find_map(|line| line.message.strip_prefix("checkout: moving from "))
			.and_then(|moved| moved.split_once(" to "))
			.map(|(_, to)| to.to_owned())
	});
	let Some(name) = from else {
		return ("at", git.short(id));
	};
	let there = git
		.rev(&name)
		.and_then(|to| git.peel(to).ok())
		.map(|(_, to)| to);
	let named = matches!(git.full_name(&name), Ok(Some(full)) if full.starts_with("refs/"));
	let shown = match there {
		Some(to) if !named => git.short(to),
		_ => name,
	};
	(if there == Some(id) { "at" } else { "from" }, shown)
}

/// Makes branch `name` at `from` (`HEAD`).
fn create(git: &Git<'_>, name: &str, from: Option<&str>, force: bool, track: Option<bool>) -> Res {
	let full = branch_name(name)?;
	let old = git.lookup(&full)?;
	if old.is_some() && !force {
		return Err(fatal(format_args!("a branch named '{name}' already exists")));
	}
	if old.is_some()
		&& let Some(tree) = held(git, &full)?
	{
		return Err(fatal(format_args!(
			"cannot force update the branch '{name}' used by worktree at '{}'",
			tree.display()
		)));
	}
	let head = git.head()?;
	let spec = from.unwrap_or("HEAD");
	let id = match git.rev(spec) {
		Some(_) => git.need_commit(spec)?,
		None if from.is_none() => {
			return Err(fatal(format_args!(
				"not a valid object name: '{}'",
				head.branch().unwrap_or("HEAD")
			)));
		},
		None => return Err(fatal(format_args!("not a valid object name: '{spec}'"))),
	};
	let whence = match from {
		Some(from) => from.to_owned(),
		None => head.branch().unwrap_or("HEAD").to_owned(),
	};
	if old.is_some() {
		git.update(&full, id, Some(old), &format!("branch: Reset to {whence}"))?;
	} else {
		git.update(&full, id, Some(None), &format!("branch: Created from {whence}"))?;
	}
	track_start(git, name, from, track)
}

/// Makes the new branch `name` follow where it started, when that is a
/// remote branch or `track` says so.
fn track_start(git: &Git<'_>, name: &str, from: Option<&str>, track: Option<bool>) -> Res {
	let Some(from) = from.filter(|_| track != Some(false)) else {
		return Ok(());
	};
	let full = git.full_name(from)?;
	let remote = full.as_ref().filter(|full| {
		full.starts_with("refs/remotes/") && git.config.bool("branch.autosetupmerge", true)
	});
	match (remote, full.as_ref().filter(|full| full.starts_with("refs/heads/")), track) {
		(Some(full), ..) | (None, Some(full), Some(true)) => follow(git, name, full, false),
		(None, None, Some(true)) => Err(fatal(format_args!(
			"cannot set up tracking information; starting point '{from}' is not a branch"
		))),
		_ => Ok(()),
	}
}

/// Makes branch `name` follow ref `full`.
pub fn follow(git: &Git<'_>, name: &str, full: &str, silent: bool) -> Res {
	let (remote, merge) = if full.starts_with("refs/heads/") {
		(String::from("."), full.to_owned())
	} else {
		git.config
			.subsections("remote", "fetch")
			.into_iter()
			.find_map(|remote| {
				let key = format!("remote.{remote}.fetch");
				git.config.all(&key).find_map(|spec| {
					let (from, to) = spec.trim_start_matches('+').split_once(':')?;
					Some((remote.to_owned(), refs::map(&format!("{to}:{from}"), full)?))
				})
			})
			.ok_or_else(|| {
				fatal(format_args!(
					"cannot set up tracking information; starting point '{}' is not a branch",
					short(full)
				))
			})?
	};
	if remote == "." && merge == format!("refs/heads/{name}") {
		err!(git, "warning: not setting branch '{name}' as its own upstream\n");
		return Ok(());
	}
	config::set_local(git, &format!("branch.{name}.remote"), Some(&remote))?;
	config::set_local(git, &format!("branch.{name}.merge"), Some(&merge))?;
	if !silent {
		out!(git, "branch '{name}' set up to track '{}'.\n", short(full));
	}
	Ok(())
}

/// The worktree that has ref `full` checked out.
fn held(git: &Git<'_>, full: &str) -> Res<Option<std::path::PathBuf>> {
	Ok(git
		.worktrees()?
		.into_iter()
		.find(|tree| matches!(&tree.head, Head::Branch { name, .. } if name == full) && !tree.bare)
		.map(|tree| tree.path))
}

/// Deletes branches; each that cannot be is said, the others go.
fn delete(git: &Git<'_>, names: &[&str], remotes: bool, force: bool, silent: bool) -> Res {
	if names.is_empty() {
		return Err(fatal("branch name required"));
	}
	let kind = if remotes {
		"refs/remotes/"
	} else {
		"refs/heads/"
	};
	let head = git.head()?;
	let mut failed = false;
	for name in names {
		let name = match name.strip_prefix("@{-").and_then(|n| n.strip_suffix('}')) {
			Some(back) => git
				.previous(back.parse().unwrap_or(0))
				.unwrap_or_else(|| (*name).to_owned()),
			None => (*name).to_owned(),
		};
		let full = format!("{kind}{name}");
		if let Some(tree) = held(git, &full)? {
			err!(
				git,
				"error: cannot delete branch '{name}' used by worktree at '{}'\n",
				tree.display()
			);
			failed = true;
			continue;
		}
		let Some(id) = git.lookup(&full)? else {
			let what = if remotes {
				"remote-tracking branch"
			} else {
				"branch"
			};
			err!(git, "error: {what} '{name}' not found\n");
			failed = true;
			continue;
		};
		if !remotes && !force {
			let into = match git
				.upstream(&name)
				.map(|up| git.lookup(&up.track))
				.transpose()?
				.flatten()
			{
				Some(id) => Some(id),
				None => head.id(),
			};
			let merged = match into {
				Some(into) => git.is_ancestor(id, git.peel(into)?.1)?,
				None => false,
			};
			if !merged {
				err!(
					git,
					"error: the branch '{name}' is not fully merged\nhint: If you are sure you want to \
					 delete it, run 'git branch -D {name}'\nhint: Disable this message with \"git \
					 config set advice.forceDeleteBranch false\"\n"
				);
				failed = true;
				continue;
			}
		}
		git.delete(&full)?;
		if !remotes {
			config::move_section(git, &format!("branch.{name}"), None)?;
		}
		if !silent {
			let what = if remotes {
				"remote-tracking branch"
			} else {
				"branch"
			};
			out!(git, "Deleted {what} {name} (was {}).\n", git.short(id));
		}
	}
	if failed { Err(quiet(1)) } else { Ok(()) }
}

/// Renames (or copies) branch `from` to `to`, with its log and settings.
fn rename(git: &Git<'_>, from: &str, to: &str, force: bool, copy: bool) -> Res {
	let (old, new) = (format!("refs/heads/{from}"), branch_name(to)?);
	let head = git.head()?;
	let current = matches!(&head, Head::Branch { name, .. } if *name == old);
	let Some(id) = git.lookup(&old)? else {
		if current && !copy {
			// Nothing committed yet: only `HEAD` says the name.
			return git.symref("HEAD", &new);
		}
		return Err(fatal(format_args!("no branch named '{from}'")));
	};
	if old == new {
		return Ok(());
	}
	if git.lookup(&new)?.is_some() {
		if !force {
			return Err(fatal(format_args!("a branch named '{to}' already exists")));
		}
		if let Some(tree) = held(git, &new)? {
			return Err(fatal(format_args!(
				"cannot force update the branch '{to}' used by worktree at '{}'",
				tree.display()
			)));
		}
		git.delete(&new)?;
	}
	let log = git.log_of(&old)?;
	let verb = if copy { "copied" } else { "renamed" };
	let why = format!("Branch: {verb} {old} to {new}");
	// `a` and `a/b` cannot both be there: the old name goes first then.
	let nested = new.starts_with(&format!("{old}/")) || old.starts_with(&format!("{new}/"));
	if nested && !copy {
		if current {
			git.detach(id, &why)?;
		}
		git.delete(&old)?;
	}
	git.update(&new, id, Some(None), &why)?;
	if !log.is_empty() {
		let mut lines = git.log_of(&new)?;
		for line in &mut lines {
			line.old = id;
		}
		lines.extend(log);
		git.write_log(&new, &lines)?;
	}
	if !copy {
		if current {
			git.symref("HEAD", &new)?;
			git.note("HEAD", id, id, &why)?;
		}
		for tree in git.worktrees()?.into_iter().skip(1) {
			if matches!(&tree.head, Head::Branch { name, .. } if *name == old) {
				return Err(fatal(format_args!(
					"branch '{from}' is checked out at '{}'",
					tree.path.display()
				)));
			}
		}
		if !nested {
			git.delete(&old)?;
		}
		config::move_section(git, &format!("branch.{from}"), Some(&format!("branch.{to}")))?;
	} else if let Some(up) = git.upstream(from) {
		config::set_local(git, &format!("branch.{to}.remote"), Some(&up.remote))?;
		config::set_local(git, &format!("branch.{to}.merge"), Some(&up.merge))?;
	}
	Ok(())
}

/// Where `checkout` or `switch` goes.
struct Target<'a> {
	/// The branch to be on; `None`: the commit itself.
	branch: Option<String>,
	/// The commit; `None`: a branch with none yet.
	id:     Option<Id>,
	/// It as typed.
	name:   &'a str,
}

/// What `checkout` and `switch` were asked.
#[derive(Default)]
struct Request<'a> {
	create: Option<&'a str>,
	/// An existing branch may be moved (`-B`, `-C`).
	reset:  bool,
	detach: bool,
	orphan: Option<&'a str>,
	force:  bool,
	merge:  bool,
	silent: bool,
	track:  Option<bool>,
	guess:  bool,
}

/// `git switch`.
pub fn switch(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut request = Request { guess: true, ..Request::default() };
	let mut names: Vec<&str> = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('c') | Arg::Long("create") => request.create = Some(args.value()?),
			Arg::Short('C') | Arg::Long("force-create") => {
				request.create = Some(args.value()?);
				request.reset = true;
			},
			Arg::Short('d') | Arg::Long("detach") => request.detach = true,
			Arg::Long("orphan") => request.orphan = Some(args.value()?),
			Arg::Short('f') | Arg::Long("force" | "discard-changes") => request.force = true,
			Arg::Short('m') | Arg::Long("merge") => request.merge = true,
			Arg::Short('q') | Arg::Long("quiet") => request.silent = true,
			Arg::Short('t') | Arg::Long("track") => {
				let _ = args.attached();
				request.track = Some(true);
			},
			Arg::Long("no-track") => request.track = Some(false),
			Arg::Long("guess") => request.guess = true,
			Arg::Long("no-guess") => request.guess = false,
			Arg::Long("progress" | "no-progress" | "ignore-other-worktrees") | Arg::Dashes => {},
			Arg::Value(name) => names.push(name),
			_ => return Err(args.unknown()),
		}
	}
	if names.len() > 1 {
		return Err(fatal(format_args!("only one reference expected, {} given.", names.len())));
	}
	let name = names.first().copied();
	if name.is_none() && request.create.is_none() && request.orphan.is_none() && !request.detach {
		return Err(fatal("missing branch or commit argument"));
	}
	go(git, name, &request, true)
}

/// `git checkout`.
pub fn checkout(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut request = Request { guess: true, ..Request::default() };
	let mut values: Vec<&str> = Vec::new();
	let mut paths: Vec<&str> = Vec::new();
	let mut dashed = false;
	let mut stage = 0;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('b') => request.create = Some(args.value()?),
			Arg::Short('B') => {
				request.create = Some(args.value()?);
				request.reset = true;
			},
			Arg::Short('d') | Arg::Long("detach") => request.detach = true,
			Arg::Long("orphan") => request.orphan = Some(args.value()?),
			Arg::Short('f') | Arg::Long("force") => request.force = true,
			Arg::Short('m') | Arg::Long("merge") => request.merge = true,
			Arg::Short('q') | Arg::Long("quiet") => request.silent = true,
			Arg::Short('t') | Arg::Long("track") => {
				let _ = args.attached();
				request.track = Some(true);
			},
			Arg::Long("no-track") => request.track = Some(false),
			Arg::Long("guess") => request.guess = true,
			Arg::Long("no-guess") => request.guess = false,
			Arg::Long("ours") | Arg::Short('2') => stage = 2,
			Arg::Long("theirs") | Arg::Short('3') => stage = 3,
			Arg::Long("progress" | "no-progress" | "ignore-other-worktrees" | "overlay") => {},
			Arg::Short('p') | Arg::Long("patch") => {
				return Err(args.refused("this git asks nothing; name the files to check out"));
			},
			Arg::Dashes => dashed = true,
			Arg::Value(value) if dashed => paths.push(value),
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	// `<tree> -- <paths>`, `<tree> <paths>`, `<paths>`, or a branch.
	let mut tree: Option<&str> = None;
	if dashed && !paths.is_empty() || values.len() > 1 {
		if let Some((first, rest)) = values.split_first() {
			if git.rev(first).is_some() {
				tree = Some(first);
				paths.splice(0..0, rest.iter().copied());
			} else if dashed {
				return Err(fatal(format_args!("invalid reference: {first}")));
			} else {
				paths.splice(0..0, values.iter().copied());
			}
		}
	} else if let [one] = values.as_slice()
		&& request.create.is_none()
		&& request.orphan.is_none()
		&& git.rev(one).is_none()
		&& *one != "-"
		&& guess(git, one)?.is_none()
	{
		paths.push(one);
	}
	if !paths.is_empty() {
		if request.create.is_some() || request.detach || request.orphan.is_some() {
			return Err(fatal(format_args!(
				"'{}' is not a commit and a branch '{}' cannot be created from it",
				paths[0],
				request.create.unwrap_or_default()
			)));
		}
		let named = Paths::new(git, &paths)?;
		let id = tree.map(|spec| git.need_tree(spec)).transpose()?;
		let count = files::checkout_paths(git, id, &named, false, stage)?;
		if !dashed && !request.silent {
			let from = match (tree, id) {
				(Some(spec), Some(_)) => git.short(git.need(spec)?),
				_ => String::from("the index"),
			};
			err!(git, "Updated {count} path{} from {from}\n", if count == 1 { "" } else { "s" });
		}
		return Ok(());
	}
	go(git, values.first().copied(), &request, false)
}

/// The remote branch `name` stands for, when exactly one remote has it.
fn guess(git: &Git<'_>, name: &str) -> Res<Option<String>> {
	if !refs::valid(&format!("refs/heads/{name}")) {
		return Ok(None);
	}
	let mut found = Vec::new();
	for remote in git.config.subsections("remote", "url") {
		if let Some(track) = git.tracking(remote, &format!("refs/heads/{name}"))
			&& git.lookup(&track)?.is_some()
		{
			found.push(track);
		}
	}
	Ok(if found.len() == 1 { found.pop() } else { None })
}

/// Goes to `name` as `request` says; `strict`: as `switch` does, which
/// detaches only when told.
fn go(git: &Git<'_>, name: Option<&str>, request: &Request<'_>, strict: bool) -> Res {
	let work = Work::new(git)?;
	let index = git.index()?;
	if !index.unmerged().is_empty() && !request.force {
		let list: String = index
			.unmerged()
			.iter()
			.map(|path| format!("{path}: needs merge\n"))
			.collect();
		git.put(list.as_bytes());
		return Err(error("you need to resolve your current index first"));
	}
	drop(index);
	if strict && !request.force {
		for (file, what) in [
			("MERGE_HEAD", "merging"),
			("CHERRY_PICK_HEAD", "cherry-picking"),
			("REVERT_HEAD", "reverting"),
			("rebase-merge", "rebasing"),
		] {
			if git.dir.join(file).exists() {
				let quit = match what {
					"merging" => "merge",
					"cherry-picking" => "cherry-pick",
					"reverting" => "revert",
					_ => "rebase",
				};
				return Err(fatal(format_args!(
					"cannot switch branch while {what}\nConsider \"git {quit} --quit\" or \"git \
					 worktree add\"."
				)));
			}
		}
	}
	let head = git.head()?;
	if let Some(new) = request.orphan {
		let full = branch_name(new)?;
		if git.lookup(&full)?.is_some() {
			return Err(fatal(format_args!("a branch named '{new}' already exists")));
		}
		if strict {
			// `switch --orphan` starts empty.
			let mut index = git.lock_index()?;
			let old = head
				.id()
				.map(|id| git.tree(git.commit(id)?.tree))
				.transpose()?;
			work.shift(&mut index, &old.unwrap_or_default(), &Tree::new(), Move::Checkout)?;
			index.save(git)?;
		}
		git.symref("HEAD", &full)?;
		if !request.silent {
			err!(git, "Switched to a new branch '{new}'\n");
		}
		return Ok(());
	}
	let typed = name.unwrap_or("HEAD");
	let mut target = find(git, typed, &head, request, strict)?;
	let created = match request.create {
		Some(new) => Some((branch_name(new)?, new.to_owned(), name)),
		None => match &target.branch {
			// A remote's branch of that name: a local one to follow it.
			Some(full) if full.starts_with("refs/remotes/") => {
				Some((branch_name(typed)?, typed.to_owned(), Some(typed)))
			},
			_ => None,
		},
	};
	let tracked = target
		.branch
		.take_if(|full| full.starts_with("refs/remotes/"));
	if let Some((full, new, _)) = &created {
		if git.lookup(full)?.is_some() {
			if !request.reset {
				return Err(fatal(format_args!("a branch named '{new}' already exists")));
			}
			if held(git, full)?.is_some_and(|tree| Some(tree.as_path()) != git.root().ok()) {
				return Err(fatal(format_args!("'{new}' is already used by another worktree")));
			}
		}
		target.branch = Some(full.clone());
	} else if let Some(full) = &target.branch
		&& let Some(tree) = held(git, full)?
		&& Some(tree.as_path()) != git.root().ok()
	{
		return Err(fatal(format_args!(
			"'{}' is already used by worktree at '{}'",
			short(full),
			tree.display()
		)));
	}
	// The files first: a refusal leaves everything as it was.
	let old_tree = head
		.id()
		.map(|id| git.commit(id))
		.transpose()?
		.map(|commit| commit.tree);
	let new_tree = target
		.id
		.map(|id| git.commit(id))
		.transpose()?
		.map(|commit| commit.tree);
	let load = |id: Option<Id>| {
		id.map(|id| git.tree(id))
			.transpose()
			.map(Option::unwrap_or_default)
	};
	if request.force {
		let mut index = git.lock_index()?;
		work.force(&mut index, &load(new_tree)?)?;
		index.save(git)?;
	} else if old_tree != new_tree {
		let mut index = git.lock_index()?;
		let (old, new) = (load(old_tree)?, load(new_tree)?);
		match work.shift(&mut index, &old, &new, Move::Checkout) {
			Ok(()) => index.save(git)?,
			Err(_) if request.merge => {
				return Err(fatal("-m: this git merges no local changes; commit or stash them first"));
			},
			Err(die) => return Err(die),
		}
	}
	let from = match &head {
		Head::Branch { .. } => head.branch().unwrap_or_default().to_owned(),
		Head::Detached(id) => id.to_string(),
	};
	if let Some((full, new, from)) = &created {
		let id = target
			.id
			.ok_or_else(|| fatal("You are on a branch yet to be born"))?;
		let old = git.lookup(full)?;
		let whence = from.unwrap_or("HEAD");
		let why = if old.is_some() {
			format!("branch: Reset to {whence}")
		} else {
			format!("branch: Created from {whence}")
		};
		git.update(full, id, Some(old), &why)?;
		if let Some(remote) = &tracked {
			if request.track != Some(false) {
				follow(git, new, remote, request.silent)?;
			}
		} else {
			track_start(git, new, *from, request.track)?;
		}
	}
	let same =
		matches!((&head, &target.branch), (Head::Branch { name, .. }, Some(to)) if name == to);
	if let Head::Detached(old) = &head
		&& !request.silent
		&& target.id != Some(*old)
	{
		left_behind(git, *old, target.id)?;
	}
	match &target.branch {
		Some(full) => {
			let to = short(full);
			if !same || created.is_some() {
				git.attach(full, &format!("checkout: moving from {from} to {to}"))?;
			}
			if !request.silent {
				if created.is_some() && !request.reset {
					err!(git, "Switched to a new branch '{to}'\n");
				} else if same {
					err!(
						git,
						"{} '{to}'\n",
						if created.is_some() {
							"Reset branch"
						} else {
							"Already on"
						}
					);
				} else if created.is_some() {
					err!(git, "Switched to and reset branch '{to}'\n");
				} else {
					err!(git, "Switched to branch '{to}'\n");
				}
			}
		},
		None => {
			let id = target
				.id
				.ok_or_else(|| fatal("You are on a branch yet to be born"))?;
			let name = if typed == "HEAD" {
				id.to_string()
			} else {
				target.name.to_owned()
			};
			git.detach(id, &format!("checkout: moving from {from} to {name}"))?;
			if !request.silent {
				if matches!(head, Head::Branch { .. })
					&& !request.detach
					&& git.config.bool("advice.detachedhead", true)
				{
					err!(git, "{}", advice(target.name));
				}
				err!(git, "HEAD is now at {} {}\n", git.short(id), git.commit(id)?.subject());
			}
		},
	}
	commit::forget_state(git)?;
	if !request.silent && request.create.is_none() {
		if !request.force {
			changes(git, &work, target.id)?;
		}
		if tracked.is_none()
			&& let Some(full) = &target.branch
		{
			let text = super::status::distance(git, short(full))?;
			git.put(text.as_bytes());
		}
	} else if !request.silent && !request.force {
		changes(git, &work, target.id)?;
	}
	Ok(())
}

/// What `typed` means to `checkout` or `switch`. A remote's branch comes
/// back as such, for a local one to be made.
fn find<'a>(
	git: &Git<'_>,
	typed: &'a str,
	head: &Head,
	request: &Request<'_>,
	strict: bool,
) -> Res<Target<'a>> {
	if typed == "HEAD" {
		let branch = match head {
			Head::Branch { name, .. } if !request.detach => Some(name.clone()),
			_ => None,
		};
		return Ok(Target { branch, id: head.id(), name: typed });
	}
	let back = if typed == "-" { "@{-1}" } else { typed };
	if let Some(n) = back.strip_prefix("@{-").and_then(|n| n.strip_suffix('}')) {
		let name = n
			.parse()
			.ok()
			.and_then(|n| git.previous(n))
			.ok_or_else(|| fatal(format_args!("invalid reference: {back}")))?;
		let full = format!("refs/heads/{name}");
		if let Some(id) = git.lookup(&full)? {
			let branch = (!request.detach).then_some(full);
			return Ok(Target { branch, id: Some(git.peel(id)?.1), name: typed });
		}
		return Ok(Target { branch: None, id: Some(git.need_commit(&name)?), name: typed });
	}
	let full = format!("refs/heads/{typed}");
	if let Some(id) = git.lookup(&full)? {
		let branch = (!request.detach && request.create.is_none()).then_some(full);
		return Ok(Target { branch, id: Some(git.peel(id)?.1), name: typed });
	}
	if request.create.is_none()
		&& !request.detach
		&& request.guess
		&& git.rev(typed).is_none()
		&& let Some(remote) = guess(git, typed)?
	{
		let id = git.need_commit(&remote)?;
		return Ok(Target { branch: Some(remote), id: Some(id), name: typed });
	}
	if git.rev(typed).is_none() {
		return Err(fatal(format_args!("invalid reference: {typed}")));
	}
	if strict && !request.detach && request.create.is_none() {
		let kind = match git.full_name(typed)? {
			Some(full) if full.starts_with("refs/tags/") => "tag",
			Some(full) if full.starts_with("refs/remotes/") => "remote branch",
			_ => "commit",
		};
		return Err(Die {
			code: 128,
			text: format!(
				"fatal: a branch is expected, got {kind} '{typed}'\nhint: If you want to detach HEAD \
				 at the commit, try again with the --detach option.\n"
			),
		});
	}
	Ok(Target { branch: None, id: Some(git.need_commit(typed)?), name: typed })
}

/// Lists the local changes that came along.
fn changes(git: &Git<'_>, work: &Work<'_>, to: Option<Id>) -> Res {
	let index = git.index()?;
	let tree = to.map(|id| git.tree_of(id)).transpose()?;
	let (gone, came) = diff::staged(git, &index, tree, &Paths::default())?;
	let (old, new) = diff::unstaged(work, &index, &Paths::default())?;
	let mut lines: std::collections::BTreeMap<_, char> = std::collections::BTreeMap::new();
	for path in gone.keys().chain(came.keys()) {
		let status = match (gone.contains_key(path), came.contains_key(path)) {
			(true, false) => 'D',
			(false, _) => 'A',
			_ => 'M',
		};
		lines.insert(path, status);
	}
	for path in old.keys().chain(new.keys()) {
		if new.contains_key(path) {
			lines.entry(path).or_insert('M');
		} else {
			lines.insert(path, 'D');
		}
	}
	for (path, status) in lines {
		out!(git, "{status}\t{}\n", format::quoted(git, path.as_bstr()));
	}
	Ok(())
}

/// Says which commits no branch holds once detached `HEAD` leaves `old`.
fn left_behind(git: &Git<'_>, old: Id, new: Option<Id>) -> Res {
	let mut walk = super::rev::Walk::default();
	walk.range.include.push(old);
	walk.range.exclude.extend(new);
	for r in git.refs("refs/")? {
		if let (gix::objs::Kind::Commit, id) = git.peel(r.id)? {
			walk.range.exclude.push(id);
		}
	}
	let lost = git.walk(&walk)?;
	if lost.is_empty() {
		err!(git, "Previous HEAD position was {} {}\n", git.short(old), git.commit(old)?.subject());
		return Ok(());
	}
	let count = lost.len();
	let (s, it) = if count == 1 {
		("", "it")
	} else {
		("s", "them")
	};
	let mut text = format!(
		"Warning: you are leaving {count} commit{s} behind, not connected to\nany of your \
		 branches:\n\n"
	);
	for shown in lost.iter().take(4) {
		text += &format!("  {} {}\n", git.short(shown.commit.id), shown.commit.subject());
	}
	if count > 4 {
		text += &format!(" ... and {} more.\n", count - 4);
	}
	text += &format!(
		"\nIf you want to keep {it} by creating a new branch, this may be a good time\nto do so \
		 with:\n\n git branch <new-branch-name> {}\n\n",
		git.short(old)
	);
	err!(git, "{text}");
	Ok(())
}

/// What git says to who detaches `HEAD`.
fn advice(name: &str) -> String {
	format!(
		"Note: switching to '{name}'.\n\nYou are in 'detached HEAD' state. You can look around, \
		 make experimental\nchanges and commit them, and you can discard any commits you make in \
		 this\nstate without impacting any branches by switching back to a branch.\n\nIf you want \
		 to create a new branch to retain commits you create, you may\ndo so (now or later) by \
		 using -c with the switch command. Example:\n\n  git switch -c <new-branch-name>\n\nOr undo \
		 this operation with:\n\n  git switch -\n\nTurn off this advice by setting config variable \
		 advice.detachedHead to false\n\n"
	)
}

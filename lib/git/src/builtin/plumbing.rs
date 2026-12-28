//! The commands programs read: `cat-file`, `ls-files`, `ls-tree`,
//! `merge-base`, `rev-parse`, `check-ignore` and `worktree list`.

use gix::{
	bstr::{BStr, ByteSlice as _},
	objs::Kind,
};

use super::{
	Die, Res,
	args::{Arg, Args},
	diff, fatal,
	format::{self, relative_path},
	git::{DIR, Git, Id},
	out, quiet,
	refs::Head,
	worktree::{Others, Paths, Work},
};

/// `git cat-file`.
pub fn cat_file(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut how = None;
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short(c @ ('e' | 's' | 't' | 'p')) => how = Some(c),
			Arg::Long(which @ ("batch" | "batch-check")) if args.attached().is_none() => {
				return batch(git, which == "batch");
			},
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let (kind, spec) = match (how, values.as_slice()) {
		(Some(_), [spec]) => (None, *spec),
		(None, [kind, spec]) => (Some(*kind), *spec),
		_ => {
			return Err(Die {
				code: 129,
				text: String::from("usage: git cat-file (-e | -p | -t | -s | <type>) <object>\n"),
			});
		},
	};
	let id = git
		.rev(spec)
		.ok_or_else(|| fatal(format_args!("Not a valid object name {spec}")))?;
	let Some((found, size)) = git.header(id) else {
		return Err(if how == Some('e') {
			quiet(1)
		} else {
			fatal("git cat-file: could not get object info")
		});
	};
	match how {
		Some('e') => {},
		Some('s') => out!(git, "{size}\n"),
		Some('t') => out!(git, "{found}\n"),
		Some(_) if found == Kind::Tree => print_tree(git, id)?,
		Some(_) => git.put(&git.object(id)?.1),
		None => {
			let mut id = id;
			if kind != Some("tag") {
				id = match kind {
					Some("tree") => git.tree_of(id)?,
					_ => git.peel(id)?.1,
				};
			}
			let (found, data) = git.object(id)?;
			if kind != Some(found.to_string().as_str()) {
				return Err(fatal(format_args!("git cat-file {spec}: bad file")));
			}
			git.put(&data);
		},
	}
	Ok(())
}

fn print_tree(git: &Git<'_>, id: Id) -> Res {
	for (name, node) in git.entries(id)? {
		let kind = if node.mode == DIR { "tree" } else { "blob" };
		out!(git, "{:06o} {kind} {}\t", node.mode, node.id);
		git.put(&format::quoted(git, name.as_bstr()));
		git.put(b"\n");
	}
	Ok(())
}

/// `cat-file --batch` and `--batch-check`: an object per line of input.
fn batch(git: &Git<'_>, content: bool) -> Res {
	for line in git.input.lines() {
		let spec = line.to_str_lossy();
		let found = git.rev(&spec).and_then(|id| Some((id, git.header(id)?)));
		let Some((id, (kind, size))) = found else {
			out!(git, "{spec} missing\n");
			continue;
		};
		out!(git, "{id} {kind} {size}\n");
		if content {
			git.put(&git.object(id)?.1);
			git.put(b"\n");
		}
	}
	Ok(())
}

/// `git ls-files`.
pub fn ls_files(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut nul, mut others, mut ignored, mut stage) = (false, false, false, false);
	let (mut modified, mut deleted, mut cached, mut unmerged) = (false, false, false, false);
	let (mut standard, mut must) = (false, false);
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('z') => nul = true,
			Arg::Short('o') | Arg::Long("others") => others = true,
			Arg::Short('i') | Arg::Long("ignored") => ignored = true,
			Arg::Short('s') | Arg::Long("stage") => stage = true,
			Arg::Short('m') | Arg::Long("modified") => modified = true,
			Arg::Short('d') | Arg::Long("deleted") => deleted = true,
			Arg::Short('c') | Arg::Long("cached") => cached = true,
			Arg::Short('u') | Arg::Long("unmerged") => (unmerged, stage) = (true, true),
			Arg::Long("exclude-standard") => standard = true,
			Arg::Long("error-unmatch") => must = true,
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	let work = Work::new(git)?;
	let index = git.index()?;
	// Without paths, the directory it runs in.
	let paths = if typed.is_empty() && !git.prefix.is_empty() {
		Paths::new(git, &["."])?
	} else {
		Paths::new(git, &typed)?
	};
	if must
		&& let Some(missing) = paths.missing(index.entries.iter().map(|entry| entry.path.as_bstr()))
	{
		return Err(Die {
			code: 1,
			text: format!(
				"error: pathspec '{missing}' did not match any file(s) known to git\nDid you forget \
				 to 'git add'?\n"
			),
		});
	}
	let print = |path: &BStr| {
		if nul {
			let prefix = git.prefix.as_bytes();
			git.put(path.strip_prefix(prefix).unwrap_or(path));
			git.put(b"\0");
		} else {
			git.put(&relative_path(git, path));
			git.put(b"\n");
		}
	};
	if others {
		let mut found = if ignored {
			Vec::new()
		} else {
			work.others(&index, Others::All)?
		};
		if ignored || !standard {
			found.extend(work.others(&index, Others::Ignored)?);
			found.sort_unstable();
		}
		for path in found {
			if paths.has(path.as_bstr()) {
				print(path.as_bstr());
			}
		}
	}
	if (others || modified || deleted) && !cached && !stage {
		if !modified && !deleted {
			return Ok(());
		}
		let (old, new) = diff::unstaged(&work, &index, &paths)?;
		for path in old.keys() {
			if modified || !new.contains_key(path) {
				print(path.as_bstr());
			}
		}
		return Ok(());
	}
	for entry in &index.entries {
		if !paths.has(entry.path.as_bstr()) || unmerged && entry.stage == 0 {
			continue;
		}
		if stage {
			out!(git, "{:06o} {} {}\t", entry.node.mode, entry.node.id, entry.stage);
		}
		print(entry.path.as_bstr());
	}
	Ok(())
}

/// `git ls-tree`.
pub fn ls_tree(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut recurse, mut nul, mut names, mut whole) = (false, false, false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('r') => recurse = true,
			Arg::Short('z') => nul = true,
			Arg::Long("name-only" | "name-status") => names = true,
			Arg::Long("full-tree" | "full-name") => whole = true,
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let (spec, typed) = values.split_first().ok_or_else(|| Die {
		code: 129,
		text: String::from("usage: git ls-tree [<options>] <tree-ish> [<path>...]\n"),
	})?;
	let id = match git.rev(spec) {
		Some(id) => git.tree_of(id)?,
		None => return Err(fatal(format_args!("Not a valid object name {spec}"))),
	};
	let paths = if typed.is_empty() && (whole || git.prefix.is_empty()) {
		Paths::default()
	} else if typed.is_empty() {
		Paths::new(git, &["."])?
	} else {
		Paths::new(git, typed)?
	};
	let entries = if recurse {
		git.tree(id)?.into_iter().collect()
	} else {
		git.entries(id)?
	};
	for (path, node) in entries {
		if !paths.has(path.as_bstr()) {
			continue;
		}
		if !names {
			let kind = match node.mode {
				DIR => "tree",
				super::git::MODULE => "commit",
				_ => "blob",
			};
			out!(git, "{:06o} {kind} {}\t", node.mode, node.id);
		}
		if nul {
			git.put(&path);
			git.put(b"\0");
		} else {
			git.put(&format::quoted(git, path.as_bstr()));
			git.put(b"\n");
		}
	}
	Ok(())
}

/// `git merge-base`.
pub fn merge_base(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut all, mut ancestor) = (false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('a') | Arg::Long("all") => all = true,
			Arg::Long("is-ancestor") => ancestor = true,
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let [a, b] = values.as_slice() else {
		return Err(Die {
			code: 129,
			text: String::from("usage: git merge-base [-a | --all] <commit> <commit>\n"),
		});
	};
	let commit = |spec: &str| {
		git.need_commit(spec)
			.map_err(|_| fatal(format_args!("Not a valid object name {spec}")))
	};
	let (a, b) = (commit(a)?, commit(b)?);
	if ancestor {
		return if git.is_ancestor(a, b)? {
			Ok(())
		} else {
			Err(quiet(1))
		};
	}
	let bases = git.merge_bases(a, b)?;
	if bases.is_empty() {
		return Err(quiet(1));
	}
	for base in bases.iter().take(if all { usize::MAX } else { 1 }) {
		out!(git, "{base}\n");
	}
	Ok(())
}

/// `git rev-parse`.
pub fn rev_parse(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut verify, mut silent, mut short, mut absolute) = (false, false, None, false);
	let (mut abbrev, mut symbolic) = (false, false);
	let mut any = false;
	let mut dashed = false;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("verify") => verify = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("short") => {
				short = Some(args.attached().and_then(|len| len.parse().ok()));
				verify = true;
			},
			Arg::Long("abbrev-ref") => {
				let _ = args.attached();
				abbrev = true;
			},
			Arg::Long("symbolic-full-name") => symbolic = true,
			Arg::Long("path-format") => absolute = args.value()? == "absolute",
			Arg::Long("show-toplevel") => out!(git, "{}\n", git.root()?.display()),
			Arg::Long("absolute-git-dir") => out!(git, "{}\n", git.dir.display()),
			Arg::Long(which @ ("git-dir" | "git-common-dir")) => {
				let dir = if which == "git-dir" {
					&git.dir
				} else {
					&git.common
				};
				let nested = git.root().is_ok_and(|root| root.join(".git") == *dir);
				if nested && !absolute && git.prefix.is_empty() {
					out!(git, ".git\n");
				} else {
					out!(git, "{}\n", dir.display());
				}
			},
			Arg::Long("is-inside-work-tree") => out!(git, "{}\n", git.root().is_ok()),
			Arg::Long("is-inside-git-dir") => out!(git, "{}\n", git.is_bare()),
			Arg::Long("is-bare-repository") => {
				out!(git, "{}\n", git.config.bool("core.bare", false));
			},
			Arg::Long("is-shallow-repository") => out!(git, "false\n"),
			Arg::Long("show-prefix") => out!(git, "{}\n", git.prefix),
			Arg::Long("show-cdup") => {
				out!(git, "{}\n", "../".repeat(git.prefix.matches('/').count()));
			},
			Arg::Long("show-object-format") => out!(git, "{}\n", git.repo.object_hash()),
			Arg::Dashes => dashed = true,
			Arg::Value(value) if dashed => out!(git, "{value}\n"),
			Arg::Value(spec) => {
				any = true;
				if abbrev || symbolic {
					let full = name_of(git, spec)?;
					match full {
						Some(full) if full == "HEAD" => out!(git, "HEAD\n"),
						Some(full) if abbrev => out!(git, "{}\n", git.shorten(&full)?),
						Some(full) => out!(git, "{full}\n"),
						None if git.rev(spec).is_some() => {
							if abbrev {
								out!(git, "\n");
							}
						},
						None => return Err(missing(git, spec)),
					}
					continue;
				}
				if !verify && spec.contains("..") && !spec.contains(':') {
					let mut range = super::rev::Range::default();
					if git.range(&mut range, spec, false)? {
						for id in range.include.iter().rev() {
							out!(git, "{id}\n");
						}
						for id in &range.exclude {
							out!(git, "^{id}\n");
						}
						continue;
					}
				}
				match git.rev(spec) {
					Some(id) => match short {
						Some(len) => out!(git, "{}\n", git.short_to(id, len)),
						None => out!(git, "{id}\n"),
					},
					None if silent => return Err(quiet(1)),
					None if verify => return Err(fatal("Needed a single revision")),
					None => return Err(super::rev::unknown(spec)),
				}
			},
			_ => return Err(args.unknown()),
		}
	}
	if verify && !any {
		return Err(if silent {
			quiet(1)
		} else {
			fatal("Needed a single revision")
		});
	}
	Ok(())
}

/// The full name of the ref `spec` means, `@{upstream}` included.
fn name_of(git: &Git<'_>, spec: &str) -> Res<Option<String>> {
	for suffix in ["@{upstream}", "@{u}"] {
		if let Some(name) = spec.strip_suffix(suffix) {
			let head = git.head()?;
			let branch = if matches!(name, "" | "HEAD") {
				head.branch().unwrap_or_default().to_owned()
			} else {
				name.strip_prefix("refs/heads/").unwrap_or(name).to_owned()
			};
			return match git.upstream(&branch) {
				Some(up) if git.lookup(&up.track)?.is_some() => Ok(Some(up.track)),
				_ => Err(fatal(format_args!("no upstream configured for branch '{branch}'"))),
			};
		}
	}
	if spec == "HEAD" {
		return Ok(Some(match git.head()? {
			Head::Branch { name, id: Some(_) } => name,
			Head::Branch { id: None, .. } => return Err(missing(git, spec)),
			Head::Detached(_) => String::from("HEAD"),
		}));
	}
	git.full_name(spec)
}

/// The refusal of a name that is none, after git echoes it.
fn missing(git: &Git<'_>, spec: &str) -> Die {
	out!(git, "{spec}\n");
	super::rev::unknown(spec)
}

/// `git check-ignore`.
pub fn check_ignore(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut silent = false;
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	let work = Work::new(git)?;
	let index = git.index()?;
	let mut any = false;
	for path in typed {
		let paths = Paths::new(git, &[path])?;
		let Some((_, at)) = paths.plain().next() else {
			continue;
		};
		if !index.has(at) && work.ignored(at)? {
			any = true;
			if !silent {
				out!(git, "{path}\n");
			}
		}
	}
	if any { Ok(()) } else { Err(quiet(1)) }
}

/// `git worktree list`.
pub fn worktree(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut porcelain, mut list) = (false, false);
	while let Some(arg) = args.next() {
		match arg {
			Arg::Value("list") => list = true,
			Arg::Long("porcelain") => porcelain = true,
			Arg::Value(verb) if !list => {
				return Err(fatal(format_args!(
					"'git worktree {verb}' is not available: this git only lists worktrees. Nothing \
					 was changed"
				)));
			},
			_ => return Err(args.unknown()),
		}
	}
	let trees = git.worktrees()?;
	if porcelain {
		for tree in trees {
			out!(git, "worktree {}\n", tree.path.display());
			if tree.bare {
				out!(git, "bare\n");
			} else {
				let id = tree.head.id().unwrap_or_else(|| git.null());
				out!(git, "HEAD {id}\n");
				match &tree.head {
					Head::Branch { name, .. } => out!(git, "branch {name}\n"),
					Head::Detached(_) => out!(git, "detached\n"),
				}
			}
			if let Some(why) = &tree.locked {
				out!(git, "{}\n", format!("locked {}", why.trim()).trim_end());
			}
			if tree.prunable {
				out!(git, "prunable gitdir file points to non-existent location\n");
			}
			out!(git, "\n");
		}
		return Ok(());
	}
	let width = trees
		.iter()
		.map(|tree| tree.path.display().to_string().len())
		.max()
		.unwrap_or(0);
	for tree in trees {
		let path = tree.path.display().to_string();
		if tree.bare {
			out!(git, "{path:<width$} (bare)\n");
			continue;
		}
		let id = git.short(tree.head.id().unwrap_or_else(|| git.null()));
		match tree.head.branch() {
			Some(name) => out!(git, "{path:<width$} {id} [{name}]\n"),
			None => out!(git, "{path:<width$} {id} (detached HEAD)\n"),
		}
	}
	Ok(())
}

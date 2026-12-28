//! Moving files between the worktree, the index and a commit: `add`, `rm`,
//! `mv`, `restore`, `reset` and `clean`.

use std::collections::BTreeSet;

use gix::{
	bstr::{BStr, BString, ByteSlice as _, ByteVec as _},
	index::entry::Stat,
};

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	commit, diff, err, error, fatal,
	format::{self, relative_path},
	git::{EXEC, FILE, Git, Id, MODULE, Node, Tree},
	index::Index,
	merge, out, quiet,
	worktree::{Move, Others, Paths, Work},
};

/// Stages what became of the tracked files of `paths`: changed or gone.
pub fn update_tracked(git: &Git<'_>, work: &Work<'_>, index: &mut Index, paths: &Paths) -> Res {
	let time = index.time;
	let mut stale: Vec<(BString, u32)> = Vec::new();
	for entry in &index.entries {
		if !paths.has(entry.path.as_bstr()) || entry.skipped() {
			continue;
		}
		if entry.stage > 0 || entry.intended() || work.node(entry, time)? != Some(entry.node) {
			stale.push((entry.path.clone(), entry.node.mode));
		}
	}
	stale.dedup_by(|a, b| a.0 == b.0);
	for (path, mode) in stale {
		stage(git, work, index, path.as_bstr(), Some(mode))?;
	}
	Ok(())
}

/// Stages the file at `path`, or its absence.
fn stage(
	git: &Git<'_>,
	work: &Work<'_>,
	index: &mut Index,
	path: &BStr,
	known: Option<u32>,
) -> Res {
	if known == Some(MODULE) || path.ends_with(b"/") {
		let path = path.strip_suffix(b"/").unwrap_or(path).as_bstr();
		let head = super::git::at(&work.at(path))
			.and_then(|dir| {
				gix::open::Options::isolated()
					.open_path_as_is(true)
					.open(dir)
					.ok()
			})
			.and_then(|repo| repo.to_thread_local().head_id().ok().map(gix::Id::detach));
		match head {
			Some(id) => {
				if known.is_none() {
					err!(git, "warning: adding embedded git repository: {path}\n");
				}
				index.put(path, Node { mode: MODULE, id }, work.stat(path));
			},
			None if work.look(path).is_some() => {
				return Err(Die {
					code: 128,
					text: format!(
						"error: '{path}/' does not have a commit checked out\nfatal: adding files \
						 failed\n"
					),
				});
			},
			None => {
				index.remove(path);
			},
		}
		return Ok(());
	}
	match work.store(path, known)? {
		Some((node, stat)) => index.put(path, node, stat),
		None => {
			index.remove(path);
		},
	}
	Ok(())
}

/// `git add`.
pub fn add(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut all, mut update, mut dry, mut loud) = (false, false, false, false);
	let (mut force, mut intent, mut mode) = (false, false, None);
	let mut typed: Vec<&str> = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('A') | Arg::Long("all") => all = true,
			Arg::Short('u') | Arg::Long("update") => update = true,
			Arg::Short('n') | Arg::Long("dry-run") => dry = true,
			Arg::Short('v') | Arg::Long("verbose") => loud = true,
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Short('N') | Arg::Long("intent-to-add") => intent = true,
			Arg::Long("chmod") => {
				mode = Some(match args.value()? {
					"+x" => EXEC,
					"-x" => FILE,
					other => {
						return Err(fatal(format_args!(
							"--chmod param '{other}' must be either -x or +x"
						)));
					},
				});
			},
			Arg::Long("ignore-errors" | "sparse" | "renormalize" | "refresh") => {},
			Arg::Short('p' | 'i' | 'e') | Arg::Long("patch" | "interactive" | "edit") => {
				return Err(args.refused("this git asks nothing; name the files to add"));
			},
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	if typed.is_empty() && !all && !update {
		err!(
			git,
			"Nothing specified, nothing added.\nhint: Maybe you wanted to say 'git add .'?\nhint: \
			 Disable this message with \"git config set advice.addEmptyPathspec false\"\n"
		);
		return Ok(());
	}
	let work = Work::new(git)?;
	let paths = Paths::new(git, &typed)?;
	let mut index = git.lock_index()?;
	let others = if update {
		Vec::new()
	} else {
		let mut others = work.others(&index, Others::All)?;
		if force {
			others.extend(work.others(&index, Others::Ignored)?);
		}
		others.retain(|path| paths.has(path.as_bstr()));
		others
	};
	if let Some(missing) = paths.missing(
		index
			.entries
			.iter()
			.map(|entry| entry.path.as_bstr())
			.chain(others.iter().map(|path| path.as_bstr())),
	) {
		// An empty directory is there, and adds nothing.
		let mut ignored = Vec::new();
		let mut there = false;
		for (name, path) in paths.plain() {
			if path.is_empty() || work.look(path).is_some_and(|meta| meta.is_dir()) {
				there |= name == missing;
			} else if work.look(path).is_some() && work.ignored(path)? {
				ignored.push(path.to_string());
			}
		}
		if !ignored.is_empty() {
			return Err(Die {
				code: 1,
				text: format!(
					"The following paths are ignored by one of your .gitignore files:\n{}\nhint: Use \
					 -f if you really want to add them.\nhint: Disable this message with \"git config \
					 set advice.addIgnoredFile false\"\n",
					ignored.join("\n")
				),
			});
		}
		if !there {
			return Err(fatal(format_args!("pathspec '{missing}' did not match any files")));
		}
	}
	let time = index.time;
	let mut changed: Vec<(BString, Option<u32>)> = Vec::new();
	for entry in &index.entries {
		if paths.has(entry.path.as_bstr())
			&& (entry.stage > 0 || entry.intended() || work.node(entry, time)? != Some(entry.node))
		{
			changed.push((entry.path.clone(), Some(entry.node.mode)));
		}
	}
	changed.dedup_by(|a, b| a.0 == b.0);
	changed.extend(others.into_iter().map(|path| (path, None)));
	changed.sort();
	for (path, known) in &changed {
		if dry || loud {
			let gone = work.look(path.as_bstr()).is_none();
			out!(git, "{} '{path}'\n", if gone { "remove" } else { "add" });
		}
		if dry {
			continue;
		}
		if intent && known.is_none() {
			let empty = Node { mode: FILE, id: git.hash(gix::objs::Kind::Blob, b"")? };
			index.put(path.as_bstr(), empty, Stat::default());
			let at = index.range(path.as_bstr()).start;
			index.entries[at].flags |= gix::index::entry::Flags::INTENT_TO_ADD;
			continue;
		}
		stage(git, &work, &mut index, path.as_bstr(), *known)?;
	}
	if let Some(mode) = mode {
		for entry in &mut index.entries {
			if paths.has(entry.path.as_bstr()) && matches!(entry.node.mode, FILE | EXEC) {
				entry.node.mode = mode;
			}
		}
	}
	if dry { Ok(()) } else { index.save(git) }
}

/// `git rm`.
pub fn rm(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut cached, mut recurse, mut force, mut silent) = (false, false, false, false);
	let (mut dry, mut lenient) = (false, false);
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("cached") => cached = true,
			Arg::Short('r') => recurse = true,
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('n') | Arg::Long("dry-run") => dry = true,
			Arg::Long("ignore-unmatch") => lenient = true,
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	if typed.is_empty() {
		return Err(fatal("No pathspec was given. Which files should I remove?"));
	}
	let paths = Paths::new(git, &typed)?;
	let mut index = git.lock_index()?;
	if let Some(missing) = paths.missing(index.entries.iter().map(|entry| entry.path.as_bstr())) {
		if lenient {
			// Whatever does match still goes.
		} else {
			return Err(fatal(format_args!("pathspec '{missing}' did not match any files")));
		}
	}
	if !recurse
		&& let Some((name, _)) = paths
			.plain()
			.find(|(_, path)| index.has_below(path) || path.is_empty())
	{
		return Err(fatal(format_args!("not removing '{name}' recursively without -r")));
	}
	let work = Work::new(git)?;
	let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
	let head = head.map(|id| git.tree(id)).transpose()?.unwrap_or_default();
	let time = index.time;
	let (mut both, mut staged, mut local) = (Vec::new(), Vec::new(), Vec::new());
	let mut gone: Vec<BString> = Vec::new();
	for entry in &index.entries {
		if !paths.has(entry.path.as_bstr()) {
			continue;
		}
		gone.push(entry.path.clone());
		if force || entry.stage > 0 {
			continue;
		}
		let on_disk = work.node(entry, time)?;
		let differs = on_disk.is_some_and(|node| node != entry.node);
		let new = head.get(&entry.path) != Some(&entry.node);
		match (differs, new) {
			(true, true) => both.push(entry.path.clone()),
			(false, true) if !cached && on_disk.is_some() => staged.push(entry.path.clone()),
			(true, false) if !cached => local.push(entry.path.clone()),
			_ => {},
		}
	}
	gone.dedup();
	let mut text = String::new();
	for (files, one, many, way) in [
		(
			&both,
			"file has staged content different from both the\nfile and the HEAD",
			"files have staged content different from both the\nfile and the HEAD",
			"(use -f to force removal)",
		),
		(
			&staged,
			"file has changes staged in the index",
			"files have changes staged in the index",
			"(use --cached to keep the file, or -f to force removal)",
		),
		(
			&local,
			"file has local modifications",
			"files have local modifications",
			"(use --cached to keep the file, or -f to force removal)",
		),
	] {
		if files.is_empty() {
			continue;
		}
		text += &format!("error: the following {}:\n", if files.len() == 1 { one } else { many });
		for file in files {
			text += &format!("    {file}\n");
		}
		text += way;
		text.push('\n');
	}
	if !text.is_empty() {
		return Err(Die { code: 1, text });
	}
	for path in &gone {
		if !silent {
			out!(git, "rm '{path}'\n");
		}
		if dry {
			continue;
		}
		if !cached {
			work.remove(path.as_bstr())?;
		}
		index.remove(path.as_bstr());
	}
	if dry { Ok(()) } else { index.save(git) }
}

/// `git mv`.
pub fn mv(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut force, mut skip, mut dry, mut loud) = (false, false, false, false);
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Short('k') => skip = true,
			Arg::Short('n') | Arg::Long("dry-run") => dry = true,
			Arg::Short('v') | Arg::Long("verbose") => loud = true,
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	let Some((to, from)) = typed.split_last().filter(|(_, from)| !from.is_empty()) else {
		return Err(Die {
			code: 129,
			text: String::from("usage: git mv [-v] [-f] [-n] [-k] <source>... <destination>\n"),
		});
	};
	let work = Work::new(git)?;
	let mut index = git.lock_index()?;
	let one = |typed: &str| -> Res<BString> {
		let paths = Paths::new(git, &[typed])?;
		paths
			.plain()
			.next()
			.map(|(_, path)| path.to_owned())
			.ok_or_else(|| fatal(format_args!("bad path '{typed}'")))
	};
	let target = one(to)?;
	let into = target.is_empty() || work.at(target.as_bstr()).is_dir();
	if !into && from.len() > 1 {
		return Err(fatal(format_args!("destination '{to}' is not a directory")));
	}
	let mut moves = Vec::new();
	for typed in from {
		let source = one(typed)?;
		let mut dest = target.clone();
		if into {
			if !dest.is_empty() {
				dest.push(b'/');
			}
			let name = source.rfind_byte(b'/').map_or(0, |slash| slash + 1);
			dest.push_str(&source[name..]);
		}
		let bad = |why: &str| fatal(format_args!("{why}, source={source}, destination={dest}"));
		let there = work.look(source.as_bstr());
		let failure = if there.is_none() {
			Some(bad("bad source"))
		} else if !index.has(source.as_bstr()) && !index.has_below(source.as_bstr()) {
			Some(bad("not under version control"))
		} else if index.sides(source.as_bstr()).iter().any(Option::is_some) {
			Some(bad("conflicted"))
		} else if dest.starts_with(&[source.as_slice(), b"/"].concat()) || dest == source {
			Some(bad("can not move directory into itself"))
		} else if work.look(dest.as_bstr()).is_some() && !force {
			Some(bad("destination exists"))
		} else if !work
			.at(dest.as_bstr())
			.parent()
			.is_some_and(std::path::Path::is_dir)
		{
			Some(bad("destination directory does not exist"))
		} else {
			None
		};
		match failure {
			None => moves.push((source, dest)),
			Some(_) if skip => {},
			Some(failure) => return Err(failure),
		}
	}
	for (source, dest) in moves {
		if dry || loud {
			out!(git, "Renaming {source} to {dest}\n");
		}
		if dry {
			continue;
		}
		std::fs::rename(work.at(source.as_bstr()), work.at(dest.as_bstr()))
			.map_err(|error| fatal(format_args!("renaming '{source}' failed: {error}")))?;
		work.prune(&work.at(source.as_bstr()));
		let below = [source.as_slice(), b"/"].concat();
		let (moved, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut index.entries)
			.into_iter()
			.partition(|entry| entry.path == source || entry.path.starts_with(&below));
		index.entries = kept;
		for entry in moved {
			let mut path = dest.clone();
			path.push_str(&entry.path[source.len()..]);
			// The same content under another name: its stat is read again.
			index.put(path.as_bstr(), entry.node, Stat::default());
		}
	}
	if dry {
		return Ok(());
	}
	refresh(&work, &mut index)?;
	index.save(git)
}

/// Takes the stat of every file that holds what its entry says.
pub fn refresh(work: &Work<'_>, index: &mut Index) -> Res {
	let time = index.time;
	for at in 0..index.entries.len() {
		let entry = &index.entries[at];
		if entry.stage == 0
			&& !entry.intended()
			&& entry.stat == Stat::default()
			&& work.node(entry, time)? == Some(entry.node)
		{
			index.entries[at].stat = work.stat(index.entries[at].path.as_bstr());
		}
	}
	Ok(())
}

/// Checks `paths` out of the index, or of tree `source` (into the index
/// too); `exact`: files `source` lacks go. How many it wrote.
pub fn checkout_paths(
	git: &Git<'_>,
	source: Option<Id>,
	paths: &Paths,
	exact: bool,
	stage: u8,
) -> Res<usize> {
	let work = Work::new(git)?;
	let mut index = git.lock_index()?;
	let time = index.time;
	let tree = source.map(|id| git.tree(id)).transpose()?;
	let known: Vec<BString> = match &tree {
		Some(tree) if !exact => tree.keys().cloned().collect(),
		Some(tree) => tree
			.keys()
			.cloned()
			.chain(index.entries.iter().map(|entry| entry.path.clone()))
			.collect(),
		None => index
			.entries
			.iter()
			.map(|entry| entry.path.clone())
			.collect(),
	};
	if let Some(missing) = paths.missing(known.iter().map(|path| path.as_bstr())) {
		return Err(error(format_args!(
			"pathspec '{missing}' did not match any file(s) known to git"
		)));
	}
	let mut todo: Vec<(BString, Option<Node>)> = Vec::new();
	let mut unmerged = Vec::new();
	match &tree {
		Some(tree) => {
			for (path, node) in tree {
				if paths.has(path.as_bstr()) {
					todo.push((path.clone(), Some(*node)));
				}
			}
			if exact {
				let mut gone: Vec<BString> = index
					.entries
					.iter()
					.filter(|entry| !tree.contains_key(&entry.path) && paths.has(entry.path.as_bstr()))
					.map(|entry| entry.path.clone())
					.collect();
				gone.dedup();
				todo.extend(gone.into_iter().map(|path| (path, None)));
			}
		},
		None => {
			for entry in &index.entries {
				if !paths.has(entry.path.as_bstr()) || entry.intended() {
					continue;
				}
				if entry.stage == 0 {
					todo.push((entry.path.clone(), Some(entry.node)));
				} else if entry.stage == stage {
					todo.push((entry.path.clone(), Some(entry.node)));
				} else if stage == 0 {
					unmerged.push(entry.path.clone());
				}
			}
		},
	}
	unmerged.dedup();
	if !unmerged.is_empty() {
		return Err(Die {
			code: 1,
			text: unmerged
				.iter()
				.map(|path| format!("error: path '{path}' is unmerged\n"))
				.collect(),
		});
	}
	let mut count = 0;
	for (path, node) in todo {
		let entry = index.get(path.as_bstr()).cloned();
		let Some(node) = node else {
			work.remove(path.as_bstr())?;
			index.remove(path.as_bstr());
			count += 1;
			continue;
		};
		if let Some(entry) = &entry
			&& entry.node == node
			&& work.node(entry, time)? == Some(node)
		{
			continue;
		}
		let stat = work.write(path.as_bstr(), node)?;
		count += 1;
		if source.is_some() || entry.is_some() {
			index.put(path.as_bstr(), node, stat);
		}
	}
	index.save(git)?;
	Ok(count)
}

/// `git restore`.
pub fn restore(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut staged, mut worktree) = (false, false);
	let mut source = None;
	let mut stage = 0;
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('S') | Arg::Long("staged") => staged = true,
			Arg::Short('W') | Arg::Long("worktree") => worktree = true,
			Arg::Short('s') | Arg::Long("source") => source = Some(args.value()?),
			Arg::Short('q') | Arg::Long("quiet" | "progress" | "no-progress" | "no-overlay") => {},
			Arg::Long("ours") | Arg::Short('2') => stage = 2,
			Arg::Long("theirs") | Arg::Short('3') => stage = 3,
			Arg::Short('p') | Arg::Long("patch") => {
				return Err(args.refused("this git asks nothing; name the files to restore"));
			},
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	if typed.is_empty() {
		return Err(fatal("you must specify path(s) to restore"));
	}
	let paths = Paths::new(git, &typed)?;
	if !staged {
		let tree = source.map(|spec| git.need_tree(spec)).transpose()?;
		let Some(tree) = tree else {
			return checkout_paths(git, None, &paths, true, stage).map(drop);
		};
		// Into the worktree alone: the index stays as it is.
		let work = Work::new(git)?;
		let tree = git.tree(tree)?;
		let index = git.index()?;
		let known = tree
			.keys()
			.map(|path| path.as_bstr())
			.chain(index.entries.iter().map(|entry| entry.path.as_bstr()));
		if let Some(missing) = paths.missing(known) {
			return Err(error(format_args!(
				"pathspec '{missing}' did not match any file(s) known to git"
			)));
		}
		for entry in &index.entries {
			if paths.has(entry.path.as_bstr()) && !tree.contains_key(&entry.path) {
				work.remove(entry.path.as_bstr())?;
			}
		}
		for (path, node) in &tree {
			if paths.has(path.as_bstr()) {
				work.write(path.as_bstr(), *node)?;
			}
		}
		return Ok(());
	}
	let tree = match source {
		Some(spec) => Some(git.need_tree(spec)?),
		None => git.head()?.id().map(|id| git.tree_of(id)).transpose()?,
	};
	if worktree {
		let tree = tree.unwrap_or_else(|| git.empty_tree());
		return checkout_paths(git, Some(tree), &paths, true, 0).map(drop);
	}
	let work = Work::new(git)?;
	let mut index = git.lock_index()?;
	let tree = tree.map(|id| git.tree(id)).transpose()?.unwrap_or_default();
	let known = tree
		.keys()
		.map(|path| path.as_bstr())
		.chain(index.entries.iter().map(|entry| entry.path.as_bstr()));
	if let Some(missing) = paths.missing(known) {
		return Err(error(format_args!(
			"pathspec '{missing}' did not match any file(s) known to git"
		)));
	}
	unstage(&mut index, &tree, &paths);
	refresh(&work, &mut index)?;
	index.save(git)
}

/// Makes the index hold what `tree` does of `paths`.
fn unstage(index: &mut Index, tree: &Tree, paths: &Paths) {
	let mut kept = Vec::with_capacity(index.entries.len());
	let mut same: BTreeSet<BString> = BTreeSet::new();
	for entry in std::mem::take(&mut index.entries) {
		if !paths.has(entry.path.as_bstr()) {
			kept.push(entry);
		} else if entry.stage == 0 && tree.get(&entry.path) == Some(&entry.node) && !entry.intended()
		{
			same.insert(entry.path.clone());
			kept.push(entry);
		}
	}
	index.entries = kept;
	let fresh = tree
		.iter()
		.filter(|(path, _)| paths.has(path.as_bstr()) && !same.contains(*path))
		.map(|(path, node)| super::index::Entry {
			path:  path.clone(),
			node:  *node,
			stage: 0,
			stat:  Stat::default(),
			flags: gix::index::entry::Flags::empty(),
		});
	index.entries.extend(fresh);
	index
		.entries
		.sort_by(|a, b| (&a.path, a.stage).cmp(&(&b.path, b.stage)));
}

/// How much `git reset` moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
	Soft,
	Mixed,
	Hard,
	Merge,
	Keep,
}

/// `git reset`.
pub fn reset(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut mode = None;
	let (mut silent, mut intent) = (false, false);
	let mut spec: Option<&str> = None;
	let mut typed: Vec<&str> = Vec::new();
	let dashed = args.dashes_ahead();
	let mut after = false;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("soft") => mode = Some(Mode::Soft),
			Arg::Long("mixed") => mode = Some(Mode::Mixed),
			Arg::Long("hard") => mode = Some(Mode::Hard),
			Arg::Long("merge") => mode = Some(Mode::Merge),
			Arg::Long("keep") => mode = Some(Mode::Keep),
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("no-quiet" | "refresh" | "no-refresh") => {},
			Arg::Short('N') | Arg::Long("intent-to-add") => intent = true,
			Arg::Short('p') | Arg::Long("patch") => {
				return Err(args.refused("this git asks nothing; name the files to reset"));
			},
			Arg::Dashes => after = true,
			Arg::Value(value) if !after && spec.is_none() && typed.is_empty() => {
				if git.rev(value).is_some_and(|id| git.has(id)) {
					spec = Some(value);
				} else if dashed || !git.cwd.join(value).exists() && !tracked(git, value)? {
					return Err(super::rev::unknown(value));
				} else {
					typed.push(value);
				}
			},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	let name = spec.unwrap_or("HEAD");
	let old = git.head()?.id();
	if !typed.is_empty() {
		if let Some(mode) = mode.filter(|mode| *mode != Mode::Mixed) {
			let mode = format!("{mode:?}").to_ascii_lowercase();
			return Err(fatal(format_args!("Cannot do {mode} reset with paths.")));
		}
		let tree = if spec.is_none() && old.is_none() {
			Tree::new()
		} else {
			git.tree(git.need_tree(name)?)?
		};
		let paths = Paths::new(git, &typed)?;
		let work = Work::new(git)?;
		let mut index = git.lock_index()?;
		unstage(&mut index, &tree, &paths);
		refresh(&work, &mut index)?;
		index.save(git)?;
		return if silent { Ok(()) } else { report(git, &work) };
	}
	let mode = mode.unwrap_or(Mode::Mixed);
	if mode == Mode::Soft {
		if git.dir.join("MERGE_HEAD").exists() || !git.index()?.unmerged().is_empty() {
			return Err(fatal("Cannot do a soft reset in the middle of a merge."));
		}
		let to = git.need_commit(name)?;
		return moved(git, old, to, name);
	}
	if spec.is_none() && old.is_none() {
		let work = Work::new(git)?;
		let mut index = git.lock_index()?;
		if mode == Mode::Hard {
			work.force(&mut index, &Tree::new())?;
		} else {
			index.entries.clear();
		}
		return index.save(git);
	}
	let to = git.need_commit(name)?;
	let new = git.tree(git.commit(to)?.tree)?;
	let work = Work::new(git)?;
	match mode {
		Mode::Hard => {
			let mut index = git.lock_index()?;
			work.force(&mut index, &new)?;
			index.save(git)?;
		},
		Mode::Merge => reset_merge(git, &work, to)?,
		Mode::Keep => {
			if git.dir.join("MERGE_HEAD").exists() {
				return Err(fatal("Cannot do a keep reset in the middle of a merge."));
			}
			let mut index = git.lock_index()?;
			let from = old
				.map(|id| git.tree(git.commit(id)?.tree))
				.transpose()?
				.unwrap_or_default();
			work
				.shift(&mut index, &from, &new, Move::Reset)
				.map_err(|die| Die {
					code: 128,
					text: format!(
						"{}fatal: Could not reset index file to revision '{name}'.\n",
						die.text
					),
				})?;
			// What was staged is so no more; the worktree keeps it.
			unstage(&mut index, &new, &Paths::default());
			refresh(&work, &mut index)?;
			index.save(git)?;
		},
		_ => {
			let mut index = git.lock_index()?;
			let added: Vec<BString> = index
				.entries
				.iter()
				.filter(|entry| intent && !new.contains_key(&entry.path))
				.map(|entry| entry.path.clone())
				.collect();
			unstage(&mut index, &new, &Paths::default());
			for path in added {
				let empty = Node { mode: FILE, id: git.hash(gix::objs::Kind::Blob, b"")? };
				index.put(path.as_bstr(), empty, Stat::default());
				let at = index.range(path.as_bstr()).start;
				index.entries[at].flags |= gix::index::entry::Flags::INTENT_TO_ADD;
			}
			refresh(&work, &mut index)?;
			index.save(git)?;
		},
	}
	moved(git, old, to, name)?;
	commit::forget_state(git)?;
	match mode {
		Mode::Hard if !silent => {
			out!(git, "HEAD is now at {} {}\n", git.short(to), git.commit(to)?.subject());
		},
		Mode::Mixed if !silent => report(git, &work)?,
		_ => {},
	}
	Ok(())
}

/// Whether the index has a file at or below what `typed` names.
fn tracked(git: &Git<'_>, typed: &str) -> Res<bool> {
	let paths = Paths::new(git, &[typed])?;
	Ok(git
		.index()?
		.entries
		.iter()
		.any(|entry| paths.has(entry.path.as_bstr())))
}

/// Moves the branch from `old` to `to`, as `reset` logs it.
fn moved(git: &Git<'_>, old: Option<Id>, to: Id, name: &str) -> Res {
	if let Some(old) = old {
		merge::save_orig(git, old)?;
	}
	git.advance(to, &format!("reset: moving to {name}"))
}

/// Lists what is unstaged after a reset.
fn report(git: &Git<'_>, work: &Work<'_>) -> Res {
	let index = git.index()?;
	let (gone, came) = diff::unstaged(work, &index, &Paths::default())?;
	let mut lines: Vec<(BString, char)> = gone
		.keys()
		.map(|path| (path.clone(), if came.contains_key(path) { 'M' } else { 'D' }))
		.collect();
	lines.extend(index.unmerged().into_iter().map(|path| (path, 'U')));
	lines.extend(
		came
			.keys()
			.filter(|path| !gone.contains_key(*path))
			.map(|path| (path.clone(), 'A')),
	);
	lines.sort();
	if !lines.is_empty() {
		out!(git, "Unstaged changes after reset:\n");
	}
	for (path, status) in lines {
		out!(git, "{status}\t{}\n", format::quoted(git, path.as_bstr()));
	}
	Ok(())
}

/// Puts the index and the files the operation touched back to commit `to`,
/// keeping changes it did not touch (`reset --merge`, `merge --abort`).
pub fn reset_merge(git: &Git<'_>, work: &Work<'_>, to: Id) -> Res {
	let mut index = git.lock_index()?;
	let new = git.tree(git.commit(to)?.tree)?;
	let time = index.time;
	let mut paths: Vec<BString> = index
		.entries
		.iter()
		.map(|entry| entry.path.clone())
		.collect();
	paths.extend(new.keys().cloned());
	paths.sort_unstable();
	paths.dedup();
	let mut todo = Vec::new();
	for path in paths {
		let target = new.get(&path).copied();
		if let Some(entry) = index.get(path.as_bstr()) {
			if Some(entry.node) == target {
				continue;
			}
			if work
				.node(entry, time)?
				.is_some_and(|node| node != entry.node)
			{
				return Err(Die {
					code: 128,
					text: format!(
						"error: Entry '{path}' not uptodate. Cannot merge.\nfatal: Could not reset \
						 index file to revision 'HEAD'.\n"
					),
				});
			}
		}
		todo.push((path, target));
	}
	for (path, target) in &todo {
		if target.is_none() {
			work.remove(path.as_bstr())?;
			index.remove(path.as_bstr());
		}
	}
	for (path, target) in todo {
		if let Some(node) = target {
			let stat = work.write(path.as_bstr(), node)?;
			index.put(path.as_bstr(), node, stat);
		}
	}
	index.save(git)
}

/// `git clean`.
pub fn clean(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut force, mut dirs, mut dry, mut silent) = (0, false, false, false);
	let (mut ignored, mut only_ignored) = (false, false);
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('f') | Arg::Long("force") => force += 1,
			Arg::Short('d') => dirs = true,
			Arg::Short('n') | Arg::Long("dry-run") => dry = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('x') => ignored = true,
			Arg::Short('X') => only_ignored = true,
			Arg::Short('i') | Arg::Long("interactive") => {
				return Err(args.refused("this git asks nothing; use -n to look first"));
			},
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			_ => return Err(args.unknown()),
		}
	}
	if !dry && force == 0 && git.config.bool("clean.requireforce", true) {
		return Err(fatal("clean.requireForce is true and -f not given: refusing to clean"));
	}
	let work = Work::new(git)?;
	let paths = Paths::new(git, &typed)?;
	let index = git.index()?;
	let mut found = Vec::new();
	if !only_ignored {
		found.extend(work.others(&index, Others::Folded)?);
	}
	if ignored || only_ignored {
		found.extend(work.others(&index, Others::Ignored)?);
	}
	found.sort_unstable();
	for path in found {
		let folder = path.ends_with(b"/");
		if !paths.has(path.as_bstr())
			|| !git.prefix.is_empty() && !path.starts_with(git.prefix.as_bytes())
			|| folder && !dirs && paths.is_empty()
		{
			continue;
		}
		let shown = relative_path(git, path.as_bstr());
		let at = work.at(path.strip_suffix(b"/").unwrap_or(&path).as_bstr());
		if folder && at.join(".git").exists() && force < 2 {
			if !silent {
				out!(git, "{} repository {shown}\n", if dry { "Would skip" } else { "Skipping" });
			}
			continue;
		}
		if !silent {
			out!(git, "{} {shown}\n", if dry { "Would remove" } else { "Removing" });
		}
		if dry {
			continue;
		}
		if folder {
			// Ignored files in it stay, and so does it then.
			if ignored || only_ignored {
				std::fs::remove_dir_all(&at).die()?;
			} else {
				let mut below = work.others(&index, Others::All)?;
				below.retain(|file| file.starts_with(&path));
				for file in below {
					work.remove(file.as_bstr())?;
				}
				empty_dirs(&at);
			}
		} else {
			work.remove(path.as_bstr())?;
		}
	}
	if git.dir.join("index.lock").exists() {
		return Err(quiet(1));
	}
	Ok(())
}

/// Removes `dir` and the directories below it that hold nothing.
fn empty_dirs(dir: &std::path::Path) {
	for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
		if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
			empty_dirs(&entry.path());
		}
	}
	// Refused for a directory that holds something.
	let _ = std::fs::remove_dir(dir);
}

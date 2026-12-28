//! `git stash`: changes put away as commits and brought back.

use gix::bstr::{BString, ByteSlice as _};

use super::{
	Die, Res,
	args::{Arg, Args},
	diff, error, fatal, files,
	git::{Git, Id, Tree},
	index::Index,
	log, merge, out,
	refs::{Head, short},
	status,
	text::{Favor, Names},
	worktree::{Move, Others, Paths, Work},
};

/// The ref whose log is the list.
const STASH: &str = "refs/stash";

/// `git stash`.
pub fn stash(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut verb = None;
	let (mut untracked, mut silent) = (false, false);
	let mut message: Option<String> = None;
	let mut values: Vec<&str> = Vec::new();
	let mut paths: Vec<&str> = Vec::new();
	let mut dashed = false;
	let mut options = diff::Options::new(git);
	while let Some(arg) = args.next() {
		match arg {
			Arg::Value("list") if verb.is_none() => {
				return log::list_log(git, STASH, "%gd: %gs", args);
			},
			Arg::Value(word) if verb.is_none() && !dashed => verb = Some(word),
			Arg::Short('u') | Arg::Long("include-untracked") => untracked = true,
			Arg::Short('m') | Arg::Long("message") => message = Some(args.value()?.to_owned()),
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("no-keep-index") => {},
			Arg::Dashes => dashed = true,
			Arg::Value(value) if dashed => paths.push(value),
			Arg::Value(value) => values.push(value),
			arg if verb == Some("show") => {
				if !options.option(arg, args)? {
					return Err(args.unknown());
				}
			},
			_ => return Err(args.unknown()),
		}
	}
	let entry = |values: &[&str]| -> Res<(usize, Id)> {
		let name = values.first().copied().unwrap_or("stash@{0}");
		let at = name
			.strip_prefix("stash@{")
			.or_else(|| name.strip_prefix("refs/stash@{"))
			.and_then(|rest| rest.strip_suffix('}'))
			.unwrap_or(name)
			.parse::<usize>()
			.map_err(|_| fatal(format_args!("'{name}' is not a stash reference")))?;
		let log = git.log_of(STASH)?;
		if log.is_empty() {
			return Err(error("No stash entries found."));
		}
		let line = log
			.get(at)
			.ok_or_else(|| error(format_args!("stash@{{{at}}} is not a valid reference")))?;
		Ok((at, line.new))
	};
	match verb.unwrap_or("push") {
		"push" => {
			paths.splice(0..0, values);
			push(git, message, untracked, silent, &paths)
		},
		"save" => {
			let message = message.or_else(|| (!values.is_empty()).then(|| values.join(" ")));
			push(git, message, untracked, silent, &[])
		},
		"apply" => {
			let (_, id) = entry(&values)?;
			apply(git, id, silent)
		},
		"pop" => {
			let (at, id) = entry(&values)?;
			apply(git, id, silent)?;
			drop_entry(git, at, id, silent)
		},
		"drop" => {
			let (at, id) = entry(&values)?;
			drop_entry(git, at, id, silent)
		},
		"clear" => match git.lookup(STASH)? {
			Some(_) => git.delete(STASH),
			None => Ok(()),
		},
		"show" => {
			let (_, id) = entry(&values)?;
			let commit = git.commit(id)?;
			if !options.any() {
				options.stat = true;
			}
			options.color = git.color(options.asked_color, "diff");
			let base = commit
				.parents
				.first()
				.map(|id| git.tree_of(*id))
				.transpose()?;
			let (gone, came) = git.changed(base, Some(commit.tree))?;
			let sides = diff::Sides::stored(git);
			git.put(&sides.print(sides.pairs(gone, came, options.renames)?, &options)?);
			Ok(())
		},
		verb => Err(fatal(format_args!(
			"'git stash {verb}' is not available: this git knows push, list, show, apply, pop, drop \
			 and clear. Nothing was changed"
		))),
	}
}

/// Puts changes away.
fn push(
	git: &Git<'_>,
	message: Option<String>,
	untracked: bool,
	silent: bool,
	typed: &[&str],
) -> Res {
	let head = git.head()?;
	let base = head
		.id()
		.ok_or_else(|| error("You do not have the initial commit yet"))?;
	let work = Work::new(git)?;
	let paths = Paths::new(git, typed)?;
	let mut index = git.lock_index()?;
	merge::unresolved(git, "Stashing")?;
	let old = git.commit(base)?;
	let old_tree = git.tree(old.tree)?;
	let others: Vec<BString> = if untracked {
		let mut others = work.others(&index, Others::All)?;
		others.retain(|path| paths.has(path.as_bstr()) && !path.ends_with(b"/"));
		others
	} else {
		Vec::new()
	};
	if let Some(missing) = paths.missing(
		index
			.entries
			.iter()
			.map(|entry| entry.path.as_bstr())
			.chain(old_tree.keys().map(|path| path.as_bstr()))
			.chain(others.iter().map(|path| path.as_bstr())),
	) {
		return Err(error(format_args!(
			"pathspec ':(prefix:0){missing}' did not match any file(s) known to git\nDid you forget \
			 to 'git add'?"
		)));
	}
	// The files as they are now, of the paths meant; the others as committed.
	let time = index.time;
	let mut tree: Tree = old_tree
		.iter()
		.filter(|(path, _)| !paths.has(path.as_bstr()))
		.map(|(path, node)| (path.clone(), *node))
		.collect();
	for entry in &index.entries {
		if !paths.has(entry.path.as_bstr()) {
			continue;
		}
		let node = match work.node(entry, time)? {
			Some(node) if node == entry.node => Some(node),
			Some(_) => work
				.store(entry.path.as_bstr(), Some(entry.node.mode))?
				.map(|(node, _)| node),
			None => None,
		};
		if let Some(node) = node {
			tree.insert(entry.path.clone(), node);
		}
	}
	let staged = index.tree();
	let staged_changes = staged
		.iter()
		.any(|(path, node)| paths.has(path.as_bstr()) && old_tree.get(path) != Some(node));
	if tree == old_tree && others.is_empty() && !staged_changes {
		if !silent {
			out!(git, "No local changes to save\n");
		}
		return Ok(());
	}
	let on = match &head {
		Head::Branch { name, .. } => short(name).to_owned(),
		Head::Detached(_) => String::from("(no branch)"),
	};
	let at = format!("{on}: {} {}", git.short(base), old.subject());
	let who = git.committer()?;
	let author = git.author(None)?;
	let index_tree = index.write_tree(git)?;
	let index_commit =
		git.write_commit(index_tree, &[base], &author, &who, format!("index on {at}\n").as_bytes())?;
	let mut parents = vec![base, index_commit];
	if !others.is_empty() {
		let mut files = Tree::new();
		for path in &others {
			if let Some((node, _)) = work.store(path.as_bstr(), None)? {
				files.insert(path.clone(), node);
			}
		}
		let tree = write(git, &files)?;
		let text = format!("untracked files on {at}\n");
		parents.push(git.write_commit(tree, &[], &author, &who, text.as_bytes())?);
	}
	let title = match &message {
		Some(message) => format!("On {on}: {message}"),
		None => format!("WIP on {at}"),
	};
	let id = git.write_commit(
		write(git, &tree)?,
		&parents,
		&author,
		&who,
		format!("{title}\n").as_bytes(),
	)?;
	git.update(STASH, id, Some(git.lookup(STASH)?), &title)?;
	// Kept: only now are the files put back.
	for path in &others {
		work.remove(path.as_bstr())?;
	}
	let mut target: Tree = staged
		.into_iter()
		.filter(|(path, _)| !paths.has(path.as_bstr()))
		.collect();
	target.extend(
		old_tree
			.into_iter()
			.filter(|(path, _)| paths.has(path.as_bstr())),
	);
	put_back(&work, &mut index, &target, &paths)?;
	index.save(git)?;
	if !silent {
		out!(git, "Saved working directory and index state {title}\n");
	}
	Ok(())
}

/// Makes the files of `paths` hold what `target` does, in the index and the
/// worktree; the others are left alone.
fn put_back(work: &Work<'_>, index: &mut Index, target: &Tree, paths: &Paths) -> Res {
	let time = index.time;
	let gone: Vec<BString> = index
		.entries
		.iter()
		.map(|entry| entry.path.clone())
		.filter(|path| paths.has(path.as_bstr()) && !target.contains_key(path))
		.collect();
	for path in gone {
		work.remove(path.as_bstr())?;
		index.remove(path.as_bstr());
	}
	for (path, node) in target {
		if !paths.has(path.as_bstr()) {
			continue;
		}
		if let Some(entry) = index.get(path.as_bstr())
			&& entry.node == *node
			&& work.node(entry, time)? == Some(*node)
		{
			continue;
		}
		let stat = work.write(path.as_bstr(), *node)?;
		index.put(path.as_bstr(), *node, stat);
	}
	Ok(())
}

fn write(git: &Git<'_>, tree: &Tree) -> Res<Id> {
	git.write_tree(tree.iter().map(|(path, node)| (path.as_bstr(), *node)))
}

/// Brings the changes of stash `id` back into the worktree.
fn apply(git: &Git<'_>, id: Id, silent: bool) -> Res {
	let commit = git.commit(id)?;
	let base = *commit
		.parents
		.first()
		.ok_or_else(|| fatal(format_args!("'{id}' is not a stash-like commit")))?;
	merge::unresolved(git, "Applying a stash")?;
	let work = Work::new(git)?;
	let mut index = git.lock_index()?;
	let ours = index.tree();
	let names =
		Names { base: "Stash base", ours: "Updated upstream", theirs: "Stashed changes" };
	let merged = merge::trees(
		git,
		&git.tree(git.commit(base)?.tree)?,
		&ours,
		&git.tree(commit.tree)?,
		names,
		Favor::None,
	)?;
	if !merged.clashes.is_empty() {
		return Err(merge::conflicting(&merged, "the stash"));
	}
	let others = match commit.parents.get(2) {
		Some(id) => git.tree(git.commit(*id)?.tree)?,
		None => Tree::new(),
	};
	let there: Vec<&BString> = others
		.keys()
		.filter(|path| work.look(path.as_bstr()).is_some())
		.collect();
	if !there.is_empty() {
		let mut text: String = there
			.iter()
			.map(|path| format!("{path} already exists, no checkout\n"))
			.collect();
		text += "error: could not restore untracked files from stash\n";
		return Err(Die { code: 1, text });
	}
	work.shift(&mut index, &ours, &merged.tree, Move::Merge)?;
	for (path, node) in &others {
		work.write(path.as_bstr(), *node)?;
	}
	// Brought back unstaged, but for files that are new.
	for (path, node) in &ours {
		if index.get(path.as_bstr()).map(|entry| entry.node) != Some(*node) {
			index.put(path.as_bstr(), *node, gix::index::entry::Stat::default());
		}
	}
	files::refresh(&work, &mut index)?;
	index.save(git)?;
	if !silent {
		status::long(git, &Paths::default())?;
	}
	Ok(())
}

/// Drops entry `at` (`id`) from the list.
fn drop_entry(git: &Git<'_>, at: usize, id: Id, silent: bool) -> Res {
	let mut lines = git.log_of(STASH)?;
	if at >= lines.len() || lines[at].new != id {
		return Err(error("the stash list changed meanwhile; nothing was dropped"));
	}
	let gone = lines.remove(at);
	// Each line starts where the one before it ended.
	if at > 0 {
		lines[at - 1].old = gone.old;
	}
	match lines.first().map(|line| line.new) {
		None => git.delete(STASH)?,
		Some(top) => {
			git.update(STASH, top, None, "stash: dropped")?;
			git.write_log(STASH, &lines)?;
		},
	}
	if !silent {
		out!(git, "Dropped refs/stash@{{{at}}} ({id})\n");
	}
	Ok(())
}

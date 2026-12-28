//! Merging: three trees into one, and `git merge`.

use std::collections::{BTreeMap, BTreeSet};

use gix::{
	bstr::{BString, ByteSlice as _, ByteVec as _},
	merge::blob::builtin_driver::text::ConflictStyle,
	objs::Kind,
};

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	commit, diff, err, fatal,
	git::{EXEC, FILE, Git, Id, LINK, MODULE, Node, Tree},
	out,
	text::{self, Favor, Names},
	worktree::{Move, Work},
};

/// A path in conflict: base, ours and theirs.
pub type Clash = (BString, [Option<Node>; 3]);

/// What merging made of three trees.
#[derive(Debug, Default)]
pub struct Merged {
	/// The files, those in conflict with markers.
	pub tree:    Tree,
	/// The paths in conflict.
	pub clashes: Vec<Clash>,
	/// What git says about it (`Auto-merging …`, `CONFLICT …`), by path.
	pub notes:   Vec<(BString, String)>,
}

/// One side's view of the files of the base.
struct Side<'t> {
	tree:  &'t Tree,
	/// Where a file of the base went, when it was renamed.
	moved: BTreeMap<BString, BString>,
}

impl<'t> Side<'t> {
	fn new(git: &Git<'_>, base: &Tree, tree: &'t Tree) -> Res<Self> {
		let differs = |a: &Tree, b: &Tree| -> Tree {
			a.iter()
				.filter(|(path, node)| b.get(*path) != Some(*node))
				.map(|(path, node)| (path.clone(), *node))
				.collect()
		};
		let empty = git.hash(Kind::Blob, b"")?;
		let moved = diff::pairs(git, differs(base, tree), differs(tree, base), true)?
			.into_iter()
			// Every empty file looks like every other.
			.filter(|pair| pair.status == 'R' && pair.old.is_none_or(|node| node.id != empty))
			.map(|pair| (pair.old_path, pair.new_path))
			.collect();
		Ok(Self { tree, moved })
	}

	/// Where the file of the base at `path` is on this side.
	fn find(&self, path: &BString) -> Option<(BString, Node)> {
		if let Some(node) = self.tree.get(path) {
			return Some((path.clone(), *node));
		}
		let to = self.moved.get(path)?;
		Some((to.clone(), *self.tree.get(to)?))
	}
}

/// A merge of trees under way.
struct Merger<'m, 'g> {
	git:    &'m Git<'g>,
	names:  Names<'m>,
	favor:  Favor,
	style:  ConflictStyle,
	/// Longer in the made-up base of a merge with several.
	marker: u8,
	merged: Merged,
	/// Files placed so far, and whose they were (`false`: ours).
	placed: BTreeMap<BString, (Node, bool)>,
}

/// Merges `ours` and `theirs`, both grown from `base`.
pub fn trees(
	git: &Git<'_>,
	base: &Tree,
	ours: &Tree,
	theirs: &Tree,
	names: Names<'_>,
	favor: Favor,
) -> Res<Merged> {
	merge_with(git, base, ours, theirs, names, favor, 7)
}

fn merge_with(
	git: &Git<'_>,
	base: &Tree,
	ours: &Tree,
	theirs: &Tree,
	names: Names<'_>,
	favor: Favor,
	marker: u8,
) -> Res<Merged> {
	let style = match git.config.get("merge.conflictstyle") {
		Some("diff3") => ConflictStyle::Diff3,
		Some("zdiff3") => ConflictStyle::ZealousDiff3,
		_ => ConflictStyle::Merge,
	};
	let mut merger = Merger {
		git,
		names,
		favor,
		style,
		marker,
		merged: Merged::default(),
		placed: BTreeMap::new(),
	};
	merger.run(base, &Side::new(git, base, ours)?, &Side::new(git, base, theirs)?)?;
	let mut merged = merger.merged;
	merged.notes.sort_by(|a, b| a.0.cmp(&b.0));
	merged.clashes.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(merged)
}

impl Merger<'_, '_> {
	fn note(&mut self, path: &BString, note: String) {
		self.merged.notes.push((path.clone(), note));
	}

	fn run(&mut self, base: &Tree, ours: &Side<'_>, theirs: &Side<'_>) -> Res {
		let mut seen_ours: BTreeSet<BString> = BTreeSet::new();
		let mut seen_theirs: BTreeSet<BString> = BTreeSet::new();
		for (path, node) in base {
			let (a, b) = (ours.find(path), theirs.find(path));
			seen_ours.extend(a.iter().map(|(path, _)| path.clone()));
			seen_theirs.extend(b.iter().map(|(path, _)| path.clone()));
			match (a, b) {
				(None, None) => {},
				(Some(a), Some(b)) => self.both(path, *node, a, b)?,
				(Some(a), None) => self.one(path, *node, a, true)?,
				(None, Some(b)) => self.one(path, *node, b, false)?,
			}
		}
		let new = |tree: &Tree, seen: &BTreeSet<BString>| -> Vec<(BString, Node)> {
			tree
				.iter()
				.filter(|(path, _)| !seen.contains(*path) && !base.contains_key(*path))
				.map(|(path, node)| (path.clone(), *node))
				.collect()
		};
		for (path, node) in new(ours.tree, &seen_ours) {
			self.place(path, node, false)?;
		}
		for (path, node) in new(theirs.tree, &seen_theirs) {
			self.place(path, node, true)?;
		}
		self.untangle();
		self.merged.tree = std::mem::take(&mut self.placed)
			.into_iter()
			.map(|(path, (node, _))| (path, node))
			.collect();
		Ok(())
	}

	/// Puts a file at `path`; `theirs`: whose it is. Another one there
	/// already came from the other side.
	fn place(&mut self, path: BString, node: Node, theirs: bool) -> Res {
		let Some(&(other, _)) = self.placed.get(&path) else {
			self.placed.insert(path, (node, theirs));
			return Ok(());
		};
		if other == node {
			return Ok(());
		}
		let (a, b) = if theirs { (other, node) } else { (node, other) };
		let (merged, clash) = self.content(&path, None, a, b, None)?;
		if clash {
			self.note(&path, format!("CONFLICT (add/add): Merge conflict in {path}\n"));
			self
				.merged
				.clashes
				.push((path.clone(), [None, Some(a), Some(b)]));
		}
		self.placed.insert(path, (merged, false));
		Ok(())
	}

	/// A file both sides kept, each at its path.
	fn both(&mut self, path: &BString, base: Node, a: (BString, Node), b: (BString, Node)) -> Res {
		let labels = (a.0 != b.0).then(|| {
			(format!("{}:{}", self.names.ours, a.0), format!("{}:{}", self.names.theirs, b.0))
		});
		let to = if a.0 == b.0 || b.0 == *path {
			a.0.clone()
		} else if a.0 == *path {
			b.0.clone()
		} else {
			// Renamed twice, to different names: both stay.
			let (merged, _) = self.content(path, Some(base), a.1, b.1, labels)?;
			let note = format!(
				"CONFLICT (rename/rename): {path} renamed to {} in {} and to {} in {}.\n",
				a.0, self.names.ours, b.0, self.names.theirs
			);
			self.note(path, note);
			self
				.merged
				.clashes
				.push((path.clone(), [Some(base), None, None]));
			self
				.merged
				.clashes
				.push((a.0.clone(), [None, Some(a.1), None]));
			self
				.merged
				.clashes
				.push((b.0.clone(), [None, None, Some(b.1)]));
			self.place(a.0, merged, false)?;
			return self.place(b.0, merged, true);
		};
		let (merged, clash) = self.content(&to, Some(base), a.1, b.1, labels)?;
		if clash {
			self.note(&to, format!("CONFLICT (content): Merge conflict in {to}\n"));
			self
				.merged
				.clashes
				.push((to.clone(), [Some(base), Some(a.1), Some(b.1)]));
		}
		self.place(to, merged, false)
	}

	/// A file only one side kept; `ours`: which.
	fn one(&mut self, path: &BString, base: Node, kept: (BString, Node), ours: bool) -> Res {
		let (to, node) = kept;
		if to == *path && node == base {
			return Ok(());
		}
		let (with, without) = if ours {
			(self.names.ours, self.names.theirs)
		} else {
			(self.names.theirs, self.names.ours)
		};
		if to != *path {
			let note = format!(
				"CONFLICT (rename/delete): {path} renamed to {to} in {with}, but deleted in \
				 {without}.\n"
			);
			self.note(&to, note);
		}
		if to == *path || node != base {
			let note = format!(
				"CONFLICT (modify/delete): {to} deleted in {without} and modified in {with}.  Version \
				 {with} of {to} left in tree.\n"
			);
			self.note(&to, note);
		}
		let sides = if ours {
			[Some(base), Some(node), None]
		} else {
			[Some(base), None, Some(node)]
		};
		self.merged.clashes.push((to.clone(), sides));
		self.place(to, node, !ours)
	}

	/// The content of `path` merged, and whether that failed.
	fn content(
		&mut self,
		path: &BString,
		base: Option<Node>,
		a: Node,
		b: Node,
		labels: Option<(String, String)>,
	) -> Res<(Node, bool)> {
		let regular = |mode: u32| matches!(mode, FILE | EXEC);
		let known = base.map(|node| node.mode);
		let mode = if known == Some(a.mode) {
			b.mode
		} else {
			a.mode
		};
		if a.id == b.id && (a.mode == b.mode || base.is_some()) {
			return Ok((Node { mode, id: a.id }, false));
		}
		if !regular(a.mode) || !regular(b.mode) {
			if base == Some(a) {
				return Ok((b, false));
			}
			if base == Some(b) {
				return Ok((a, false));
			}
			if a.mode != MODULE && a.mode != LINK || a.mode != b.mode {
				let note =
					format!("CONFLICT (distinct types): {path} had different types on each side\n");
				self.note(path, note);
			}
			return Ok((if self.favor == Favor::Theirs { b } else { a }, self.favor == Favor::None));
		}
		if base.map(|node| node.id) == Some(a.id) {
			return Ok((Node { mode, id: b.id }, false));
		}
		if base.map(|node| node.id) == Some(b.id) {
			return Ok((Node { mode, id: a.id }, false));
		}
		self.note(path, format!("Auto-merging {path}\n"));
		let old = match base {
			Some(node) if regular(node.mode) => self.git.blob(node.id)?,
			_ => Vec::new(),
		};
		let (ours, theirs) = (self.git.blob(a.id)?, self.git.blob(b.id)?);
		if [&old, &ours, &theirs]
			.into_iter()
			.any(|data| text::is_binary(data))
		{
			return Ok(match self.favor {
				Favor::Ours => (Node { mode, id: a.id }, false),
				Favor::Theirs => (Node { mode, id: b.id }, false),
				Favor::None => {
					let note = format!(
						"warning: Cannot merge binary files: {path} ({} vs. {})\n",
						self.names.ours, self.names.theirs
					);
					self.note(path, note);
					(Node { mode, id: a.id }, true)
				},
			});
		}
		let names = match &labels {
			Some((ours, theirs)) => Names { ours, theirs, ..self.names },
			None => self.names,
		};
		let (data, clash) =
			text::merge(&old, &ours, &theirs, names, self.style, self.favor, self.marker);
		Ok((Node { mode, id: self.git.write(Kind::Blob, &data)? }, clash))
	}

	/// Moves a file aside where the other side has a directory.
	fn untangle(&mut self) {
		let paths: Vec<BString> = self.placed.keys().cloned().collect();
		for path in &paths {
			let mut dir = path.clone();
			dir.push(b'/');
			let below = self
				.placed
				.range(dir.clone()..)
				.next()
				.is_some_and(|(next, _)| next.starts_with(&dir));
			if !below {
				continue;
			}
			let Some((node, theirs)) = self.placed.remove(path) else {
				continue;
			};
			let name = if theirs {
				self.names.theirs
			} else {
				self.names.ours
			};
			let mut to = path.clone();
			to.push_str(format!("~{}", name.replace('/', "_")));
			while self.placed.contains_key(&to) {
				to.push_str("_0");
			}
			let note = format!(
				"CONFLICT (file/directory): directory in the way of {path} from {name}; moving it to \
				 {to} instead.\n"
			);
			self.note(path, note);
			let mut found = false;
			for (clash, _) in &mut self.merged.clashes {
				if clash == path {
					clash.clone_from(&to);
					found = true;
				}
			}
			if !found {
				let sides = if theirs {
					[None, None, Some(node)]
				} else {
					[None, Some(node), None]
				};
				self.merged.clashes.push((to.clone(), sides));
			}
			self.placed.insert(to, (node, theirs));
		}
	}
}

/// The tree both commits grew from: their merge base's, or its like made of
/// several.
fn base_tree(git: &Git<'_>, bases: &[Id], depth: u8) -> Res<Tree> {
	let Some((&first, rest)) = bases.split_last() else {
		return Ok(Tree::new());
	};
	let mut tree = git.tree(git.commit(first)?.tree)?;
	let mut merged = first;
	for &next in rest.iter().rev() {
		let below = base_tree(git, &git.merge_bases(merged, next)?, depth + 1)?;
		let other = git.tree(git.commit(next)?.tree)?;
		let names = Names {
			base:   "merged common ancestors",
			ours:   "Temporary merge branch 1",
			theirs: "Temporary merge branch 2",
		};
		tree = merge_with(git, &below, &tree, &other, names, Favor::None, 9 + 2 * depth)?.tree;
		merged = next;
	}
	Ok(tree)
}

/// Merges commit `theirs` into commit `ours`.
pub fn commits(git: &Git<'_>, ours: Id, theirs: Id, names: Names<'_>, favor: Favor) -> Res<Merged> {
	let bases = git.merge_bases(ours, theirs)?;
	let base = base_tree(git, &bases, 0)?;
	let short;
	let base_name = match bases.as_slice() {
		[] => "empty tree",
		[one] => {
			short = git.short(*one);
			&short
		},
		_ => "merged common ancestors",
	};
	trees(
		git,
		&base,
		&git.tree(git.commit(ours)?.tree)?,
		&git.tree(git.commit(theirs)?.tree)?,
		Names { base: base_name, ..names },
		favor,
	)
}

/// The refusal of a merge that conflicts, before anything is written;
/// `what` is merged.
pub fn conflicting(merged: &Merged, what: &str) -> Die {
	let mut text: String = merged
		.notes
		.iter()
		.filter(|(_, note)| !note.starts_with("Auto-merging"))
		.map(|(_, note)| note.as_str())
		.collect();
	text += &format!(
		"error: {what} conflicts with the files here, and this git resolves no conflicts. Nothing \
		 was changed\n"
	);
	Die { code: 1, text }
}

/// Refuses to start while paths are in conflict; `doing`: git's verb.
pub fn unresolved(git: &Git<'_>, doing: &str) -> Res {
	if git.index()?.unmerged().is_empty() {
		return Ok(());
	}
	Err(Die {
		code: 128,
		text: format!(
			"error: {doing} is not possible because you have unmerged files.\nhint: Fix them up in \
			 the work tree, and then use 'git add/rm <file>'\nhint: as appropriate to mark \
			 resolution and make a commit.\nfatal: Exiting because of an unresolved conflict.\n"
		),
	})
}

/// How a merge may end.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Forward {
	/// By moving the branch forward where that is enough.
	Allowed,
	Only,
	Never,
}

/// What `git merge` was asked.
pub struct Request<'a> {
	pub forward:   Forward,
	pub message:   Option<String>,
	pub squash:    bool,
	pub commit:    bool,
	pub silent:    bool,
	pub stat:      bool,
	pub favor:     Favor,
	pub unrelated: bool,
	/// The commit's name in messages and markers.
	pub name:      &'a str,
	/// The reflog's words before the outcome.
	pub action:    String,
}

/// The first line of the merge commit of `name`.
fn title(git: &Git<'_>, name: &str) -> Res<String> {
	let full = git.full_name(name)?;
	let mut text = match full.as_deref() {
		Some(full) if full.starts_with("refs/heads/") => format!("Merge branch '{name}'"),
		Some(full) if full.starts_with("refs/remotes/") => {
			format!("Merge remote-tracking branch '{name}'")
		},
		Some(full) if full.starts_with("refs/tags/") => format!("Merge tag '{name}'"),
		_ => format!("Merge commit '{name}'"),
	};
	text += &into(git)?;
	if let Some(id) = full
		.filter(|full| full.starts_with("refs/tags/"))
		.and(git.rev(name))
		&& matches!(git.header(id), Some((Kind::Tag, _)))
	{
		text += "\n\n";
		text += git.tag(id)?.message.to_str_lossy().trim_end();
	}
	text.push('\n');
	Ok(text)
}

/// ` into <branch>`, unless it is the main one.
pub fn into(git: &Git<'_>) -> Res<String> {
	Ok(match git.head()?.branch() {
		Some("master") => String::new(),
		Some("main") => String::new(),
		Some(branch) => format!(" into {branch}"),
		None => String::from(" into HEAD"),
	})
}

/// `git merge`.
pub fn merge(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut request = Request {
		forward:   match git.config.get("merge.ff") {
			Some("only") => Forward::Only,
			Some("false" | "no") => Forward::Never,
			_ => Forward::Allowed,
		},
		message:   None,
		squash:    false,
		commit:    true,
		silent:    false,
		stat:      git.config.bool("merge.stat", true),
		favor:     Favor::None,
		unrelated: false,
		name:      "",
		action:    String::new(),
	};
	let mut names = Vec::new();
	let mut verb = None;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("ff") => request.forward = Forward::Allowed,
			Arg::Long("no-ff") => request.forward = Forward::Never,
			Arg::Long("ff-only") => request.forward = Forward::Only,
			Arg::Long("squash") => request.squash = true,
			Arg::Long("no-squash") => request.squash = false,
			Arg::Long("commit") => request.commit = true,
			Arg::Long("no-commit") => request.commit = false,
			Arg::Long(
				"no-edit" | "no-verify" | "no-gpg-sign" | "no-log" | "no-progress" | "no-autostash",
			)
			| Arg::Dashes => {},
			Arg::Long("edit") | Arg::Short('e') => {
				return Err(args.refused("this git starts no editor; use -m <message>"));
			},
			Arg::Short('m') | Arg::Long("message") => {
				let text = args.value()?;
				let message = request.message.get_or_insert_default();
				if !message.is_empty() {
					message.push('\n');
				}
				message.push_str(text);
				message.push('\n');
			},
			Arg::Short('F') | Arg::Long("file") => {
				let path = git.path(args.value()?);
				request.message = Some(std::fs::read_to_string(path).die()?);
			},
			Arg::Short('q') | Arg::Long("quiet") => request.silent = true,
			Arg::Short('v') | Arg::Long("verbose") => {},
			Arg::Short('n') | Arg::Long("no-stat") => request.stat = false,
			Arg::Long("stat") => request.stat = true,
			Arg::Short('s') | Arg::Long("strategy") => {
				let name = args.value()?;
				if !matches!(name, "ort" | "recursive" | "resolve") {
					return Err(args.refused("this git merges with 'ort' only"));
				}
			},
			Arg::Short('X') | Arg::Long("strategy-option") => {
				request.favor = match args.value()? {
					"ours" => Favor::Ours,
					"theirs" => Favor::Theirs,
					other => return Err(fatal(format_args!("unknown strategy option: -X{other}"))),
				};
			},
			Arg::Long("allow-unrelated-histories") => request.unrelated = true,
			Arg::Short('S') | Arg::Long("gpg-sign") => return Err(commit::unsigned()),
			Arg::Long(which @ ("abort" | "continue" | "quit")) => verb = Some(which),
			Arg::Value(name) => names.push(name),
			_ => return Err(args.unknown()),
		}
	}
	if let Some(verb) = verb {
		return Err(fatal(format_args!(
			"'git merge --{verb}' is not available: this git leaves no merge unfinished. Nothing was \
			 changed"
		)));
	}
	unresolved(git, "Merging")?;
	if git.dir.join("MERGE_HEAD").exists() {
		return Err(fatal(
			"You have not concluded your merge (MERGE_HEAD exists).\nPlease, commit your changes \
			 before you merge.",
		));
	}
	if git.dir.join("CHERRY_PICK_HEAD").exists() {
		return Err(fatal(
			"You have not concluded your cherry-pick (CHERRY_PICK_HEAD exists).\nPlease, commit your \
			 changes before you merge.",
		));
	}
	let up;
	let name = match names.as_slice() {
		[name] => *name,
		[] => {
			let head = git.head()?;
			let branch = head
				.branch()
				.ok_or_else(|| fatal("No remote for the current branch."))?;
			up = git
				.upstream(branch)
				.ok_or_else(|| fatal("No remote for the current branch."))?;
			super::refs::short(&up.track)
		},
		_ => return Err(fatal("this git merges one branch at a time")),
	};
	request.name = name;
	request.action = format!("merge {name}");
	let theirs = match git.rev(name).map(|id| git.peel(id)).transpose()? {
		Some((Kind::Commit, id)) => id,
		_ => {
			return Err(Die {
				code: 1,
				text: format!("merge: {name} - not something we can merge\n"),
			});
		},
	};
	if request.message.is_none() {
		request.message = Some(title(git, name)?);
	}
	join(git, theirs, &request)
}

/// Merges commit `theirs` into the branch checked out, as `request` says.
pub fn join(git: &Git<'_>, theirs: Id, request: &Request<'_>) -> Res {
	let work = Work::new(git)?;
	let Some(ours) = git.head()?.id() else {
		// Nothing yet: the branch starts there.
		let mut index = git.lock_index()?;
		let new = git.tree(git.commit(theirs)?.tree)?;
		work.shift(&mut index, &Tree::new(), &new, Move::Merge)?;
		index.save(git)?;
		return git.advance(theirs, "initial pull");
	};
	if git.is_ancestor(theirs, ours)? {
		if !request.silent {
			out!(git, "Already up to date.\n");
		}
		return Ok(());
	}
	let ff = git.is_ancestor(ours, theirs)?;
	if request.forward == Forward::Only && !ff {
		return Err(Die {
			code: 128,
			text: String::from(
				"hint: Diverging branches can't be fast-forwarded, you need to either:\nhint:\nhint: \
				 \tgit merge --no-ff\nhint:\nhint: or:\nhint:\nhint: \tgit rebase\nhint:\nhint: \
				 Disable this message with \"git config set advice.diverging false\"\nfatal: Not \
				 possible to fast-forward, aborting.\n",
			),
		});
	}
	let (old, new) = (git.commit(ours)?.tree, git.commit(theirs)?.tree);
	if ff && request.forward != Forward::Never {
		if !request.silent {
			out!(git, "Updating {}..{}\n", git.short(ours), git.short(theirs));
		}
		let mut index = git.lock_index()?;
		work.shift(&mut index, &git.tree(old)?, &git.tree(new)?, Move::Merge)?;
		index.save(git)?;
		if request.squash {
			squash_message(git, ours, theirs)?;
			if !request.silent {
				out!(git, "Fast-forward\nSquash commit -- not updating HEAD\n");
			}
		} else {
			save_orig(git, ours)?;
			git.advance(theirs, &format!("{}: Fast-forward", request.action))?;
			if !request.silent {
				out!(git, "Fast-forward\n");
			}
		}
		return stat(git, old, new, request);
	}
	if !request.unrelated && git.merge_bases(ours, theirs)?.is_empty() {
		return Err(fatal("refusing to merge unrelated histories"));
	}
	let ours_tree = git.tree(old)?;
	let index = git.index()?;
	let staged = index.tree();
	let dirty: Vec<String> = ours_tree
		.keys()
		.chain(staged.keys())
		.filter(|path| ours_tree.get(*path) != staged.get(*path))
		.map(ToString::to_string)
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();
	if !dirty.is_empty() {
		return Err(Die {
			code: 2,
			text: format!(
				"error: Your local changes to the following files would be overwritten by merge:\n  \
				 {}\nMerge with strategy ort failed.\n",
				dirty.join(" ")
			),
		});
	}
	let committer = if request.commit && !request.squash {
		Some(git.committer()?)
	} else {
		None
	};
	let names = Names { base: "", ours: "HEAD", theirs: request.name };
	let merged = commits(git, ours, theirs, names, request.favor)?;
	if !merged.clashes.is_empty() {
		return Err(conflicting(&merged, &format!("'{}'", request.name)));
	}
	let mut index = git.lock_index()?;
	work
		.shift(&mut index, &ours_tree, &merged.tree, Move::Merge)
		.map_err(|die| Die { code: 2, text: die.text + "Merge with strategy ort failed.\n" })?;
	index.save(git)?;
	for (_, note) in &merged.notes {
		if note.starts_with("warning:") {
			err!(git, "{note}");
		} else {
			out!(git, "{note}");
		}
	}
	save_orig(git, ours)?;
	let message = request.message.clone().unwrap_or_default();
	if request.squash {
		squash_message(git, ours, theirs)?;
		out!(git, "Squash commit -- not updating HEAD\n");
		out!(git, "Automatic merge went well; stopped before committing as requested\n");
		return Ok(());
	}
	let Some(committer) = committer else {
		start(git, theirs, request)?;
		std::fs::write(git.dir.join("MERGE_MSG"), message).die()?;
		out!(git, "Automatic merge went well; stopped before committing as requested\n");
		return Ok(());
	};
	let tree = git.write_tree(
		merged
			.tree
			.iter()
			.map(|(path, node)| (path.as_bstr(), *node)),
	)?;
	let id = git.write_commit(
		tree,
		&[ours, theirs],
		&git.author(None)?,
		&committer,
		commit::cleaned(message.as_bytes(), false).as_bytes(),
	)?;
	let what = "Merge made by the 'ort' strategy.";
	git.advance(id, &format!("{}: {what}", request.action))?;
	if !request.silent {
		out!(git, "{what}\n");
	}
	stat(git, old, tree, request)
}

/// Notes the merge of `theirs` as under way.
fn start(git: &Git<'_>, theirs: Id, request: &Request<'_>) -> Res {
	std::fs::write(git.dir.join("MERGE_HEAD"), format!("{theirs}\n")).die()?;
	let mode = if request.forward == Forward::Never {
		"no-ff"
	} else {
		""
	};
	std::fs::write(git.dir.join("MERGE_MODE"), mode).die()
}

/// Remembers where the branch was, as `ORIG_HEAD`.
pub fn save_orig(git: &Git<'_>, id: Id) -> Res {
	std::fs::write(git.dir.join("ORIG_HEAD"), format!("{id}\n")).die()
}

/// Leaves the squashed commits' messages for the next commit.
fn squash_message(git: &Git<'_>, ours: Id, theirs: Id) -> Res {
	let mut walk = super::rev::Walk::default();
	walk.range.include.push(theirs);
	walk.range.exclude.push(ours);
	let style = super::format::Style::new(git);
	let mut text = b"Squashed commit of the following:\n".to_vec();
	for shown in git.walk(&walk)? {
		text.push(b'\n');
		text.extend(style.commit(&shown, None)?);
	}
	std::fs::write(git.dir.join("SQUASH_MSG"), text).die()
}

/// What the merge changed, in short.
fn stat(git: &Git<'_>, old: Id, new: Id, request: &Request<'_>) -> Res {
	if request.silent || !request.stat {
		return Ok(());
	}
	let mut options = diff::Options::new(git);
	options.stat = true;
	options.summary = true;
	options.color = git.color(None, "diff");
	let (gone, came) = git.changed(Some(old), Some(new))?;
	let sides = diff::Sides::stored(git);
	git.put(&sides.print(sides.pairs(gone, came, options.renames)?, &options)?);
	Ok(())
}

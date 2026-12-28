//! Revisions: what a name on the command line means, and walking history.

use std::{
	collections::{BinaryHeap, VecDeque},
	rc::Rc,
};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	objs::Kind,
};
use stencil_hash::{HashMap, HashSet};

use super::{
	Die, Res, fatal,
	git::{Commit, Git, Id},
	refs::Head,
	worktree::Paths,
};

/// The commits a command line names.
#[derive(Clone, Debug, Default)]
pub struct Range {
	/// Whose history is meant.
	pub include: Vec<Id>,
	/// Whose is not.
	pub exclude: Vec<Id>,
	/// `a...b`: both ends.
	pub ends:    Option<(Id, Id)>,
}

/// The order commits come in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
	/// By date.
	#[default]
	Default,
	/// By date, no parent before its children.
	Date,
	/// Lines of history together, no parent before its children.
	Topo,
}

/// A commit to show.
#[derive(Clone, Debug)]
pub struct Shown {
	pub commit:  Rc<Commit>,
	/// Its parents among the commits shown (all of them, unless paths leave
	/// some out).
	pub parents: Vec<Id>,
	/// `>`; `<` and `>` by side in a symmetric range; `-` for a boundary.
	pub mark:    char,
	/// The paths it is shown for, when they moved (`--follow`).
	pub paths:   Option<Paths>,
}

/// Which commits to walk.
#[derive(Default)]
pub struct Walk {
	pub range:        Range,
	pub order:        Order,
	pub reverse:      bool,
	pub max:          Option<usize>,
	pub skip:         usize,
	pub first_parent: bool,
	/// At least, at most so many parents.
	pub min_parents:  usize,
	pub max_parents:  Option<usize>,
	/// Whose author or committer line matches.
	pub author:       Vec<regex::bytes::Regex>,
	pub committer:    Vec<regex::bytes::Regex>,
	/// Whose message matches.
	pub grep:         Vec<regex::bytes::Regex>,
	pub since:        Option<i64>,
	pub until:        Option<i64>,
	pub paths:        Paths,
	/// Parents stand for the ones left out (`--graph`, `--parents`).
	pub rewrite:      bool,
	/// Follow the one path across renames.
	pub follow:       bool,
	/// Only what changed the number of times this occurs (`-S`).
	pub pickaxe:      Option<BString>,
}

/// The refusal of a word that is no revision.
pub fn unknown(spec: &str) -> Die {
	fatal(format_args!(
		"ambiguous argument '{spec}': unknown revision or path not in the working tree.\nUse '--' \
		 to separate paths from revisions, like this:\n'git <command> [<revision>...] -- \
		 [<file>...]'"
	))
}

impl Git<'_> {
	/// The object `spec` names.
	pub fn rev(&self, spec: &str) -> Option<Id> {
		if spec.is_empty() || spec.starts_with('-') {
			return None;
		}
		if let Some(id) = self.id(spec) {
			return Some(id);
		}
		if let Some(at) = spec.find("@{") {
			let (name, rest) = spec.split_at(at);
			let (inner, rest) = rest[2..].split_once('}')?;
			if matches!(inner.to_ascii_lowercase().as_str(), "u" | "upstream" | "push") {
				let to = self.upstream(self.branch_of(name)?.as_str())?.track;
				return self.rev(&format!("{to}{rest}"));
			}
			if let Some(back) = inner.strip_prefix('-')
				&& name.is_empty()
			{
				let to = self.previous(back.parse().ok()?)?;
				let to = if self.lookup(&format!("refs/heads/{to}")).ok()?.is_some() {
					format!("refs/heads/{to}")
				} else {
					to
				};
				return self.rev(&format!("{to}{rest}"));
			}
			if let Ok(back) = inner.parse::<usize>() {
				let name = if name.is_empty() {
					match self.head().ok()? {
						Head::Branch { name, .. } => name,
						Head::Detached(_) => String::from("HEAD"),
					}
				} else {
					self.full_name(name).ok()??
				};
				let log = self.log_of(&name).ok()?;
				let id = match log.get(back) {
					Some(line) => line.new,
					// The first line's old value counts as one more.
					None if back > 0 && back == log.len() => {
						log.last().map(|line| line.old).filter(|id| !id.is_null())?
					},
					None => {
						return if back == 0 {
							self.rev(&format!("{name}{rest}"))
						} else {
							None
						};
					},
				};
				return self.rev(&format!("{id}{rest}"));
			}
		}
		if let Some(text) = spec.strip_prefix(":/") {
			let mut tips: Vec<Id> = self.refs("refs/").ok()?.into_iter().map(|r| r.id).collect();
			tips.extend(self.head().ok()?.id());
			let mut walk = Walk { max: Some(1), ..Walk::default() };
			walk.grep.push(regex::bytes::Regex::new(text).ok()?);
			walk.range.include = tips
				.into_iter()
				.filter_map(|id| self.peel(id).ok())
				.filter(|(kind, _)| *kind == Kind::Commit)
				.map(|(_, id)| id)
				.collect();
			return self.walk(&walk).ok()?.first().map(|shown| shown.commit.id);
		}
		if let Some(rest) = spec.strip_prefix(':') {
			// `:path`, `:2:path`: from the index, read fresh.
			let (stage, path) = match rest.as_bytes() {
				[stage @ b'0'..=b'3', b':', ..] => (stage - b'0', &rest[2..]),
				_ => (0, rest),
			};
			let path = match path.strip_prefix("./") {
				Some(below) => format!("{}{below}", self.prefix),
				None => path.to_owned(),
			};
			let index = self.index().ok()?;
			return index.entries[index.range(BStr::new(&path))]
				.iter()
				.find(|entry| entry.stage == stage)
				.map(|entry| entry.node.id);
		}
		if let Some((tree, path)) = spec.split_once(':') {
			let tree = self.rev(&format!("{tree}^{{tree}}"))?;
			let path = match path.strip_prefix("./") {
				Some(below) => format!("{}{below}", self.prefix),
				None => path.to_owned(),
			};
			return self
				.node_at(tree, path.trim_end_matches('/'))
				.ok()?
				.map(|node| node.id);
		}
		self
			.repo
			.rev_parse_single(BStr::new(spec))
			.ok()
			.map(gix::Id::detach)
	}

	/// What stands at `path` in tree `id`: a file or a directory.
	pub fn node_at(&self, id: Id, path: &str) -> Res<Option<super::git::Node>> {
		let mut node = super::git::Node { mode: super::git::DIR, id };
		for part in path.split('/').filter(|part| !part.is_empty()) {
			if node.mode != super::git::DIR {
				return Ok(None);
			}
			match self
				.entries(node.id)?
				.into_iter()
				.find(|(name, _)| name == part)
			{
				Some((_, found)) => node = found,
				None => return Ok(None),
			}
		}
		Ok(Some(node))
	}

	/// The branch `name` means before `@{upstream}`, by short name.
	fn branch_of(&self, name: &str) -> Option<String> {
		if name.is_empty() || name == "HEAD" || name == "@" {
			return self.head().ok()?.branch().map(str::to_owned);
		}
		let short = name.strip_prefix("refs/heads/").unwrap_or(name);
		self
			.lookup(&format!("refs/heads/{short}"))
			.ok()?
			.map(|_| short.to_owned())
	}

	/// What was checked out `back` switches ago: a branch's short name, or
	/// a commit.
	pub fn previous(&self, back: usize) -> Option<String> {
		self
			.log_of("HEAD")
			.ok()?
			.iter()
			.filter_map(|line| line.message.strip_prefix("checkout: moving from "))
			.filter_map(|moved| moved.split_once(" to "))
			.nth(back.checked_sub(1)?)
			.map(|(from, _)| from.to_owned())
	}

	/// [`Self::rev`], refused in git's words when it names nothing.
	pub fn need(&self, spec: &str) -> Res<Id> {
		self.rev(spec).ok_or_else(|| unknown(spec))
	}

	/// The commit `spec` leads to.
	pub fn need_commit(&self, spec: &str) -> Res<Id> {
		match self.peel(self.need(spec)?)? {
			(Kind::Commit, id) => Ok(id),
			(kind, id) => Err(Die {
				code: 128,
				text: format!(
					"error: object {id} is a {kind}, not a commit\nfatal: bad revision '{spec}'\n"
				),
			}),
		}
	}

	/// The tree `spec` leads to.
	pub fn need_tree(&self, spec: &str) -> Res<Id> {
		self.tree_of(self.need(spec)?)
	}

	/// The tree `id` leads to.
	pub fn tree_of(&self, id: Id) -> Res<Id> {
		match self.peel(id)? {
			(Kind::Commit, id) => Ok(self.commit(id)?.tree),
			(Kind::Tree, id) => Ok(id),
			(kind, id) => Err(fatal(format_args!("object {id} is a {kind}, not a tree"))),
		}
	}

	/// Adds the commits `spec` names to `range`: a revision, `^a`, `a..b`,
	/// `a...b`, `a^!` or `a^@`; `not`: after `--not`. Whether it names any.
	pub fn range(&self, range: &mut Range, spec: &str, not: bool) -> Res<bool> {
		let commit = |spec: &str| -> Res<Option<Id>> {
			let spec = if spec.is_empty() { "HEAD" } else { spec };
			let Some(id) = self.rev(spec) else {
				return Ok(None);
			};
			if !self.has(id) {
				return Err(fatal(format_args!("bad object {spec}")));
			}
			Ok(Some(self.peel(id)?)
				.filter(|(kind, _)| *kind == Kind::Commit)
				.map(|(_, id)| id))
		};
		let (yes, no) = if not {
			(&mut range.exclude, &mut range.include)
		} else {
			(&mut range.include, &mut range.exclude)
		};
		if let Some(spec) = spec.strip_prefix('^') {
			return Ok(match commit(spec)? {
				Some(id) => {
					no.push(id);
					true
				},
				None => false,
			});
		}
		if let Some((a, b)) = spec.split_once("...") {
			let (Some(a), Some(b)) = (commit(a)?, commit(b)?) else {
				return Ok(false);
			};
			yes.extend([a, b]);
			no.extend(self.merge_bases(a, b)?);
			range.ends = Some((a, b));
			return Ok(true);
		}
		if let Some((a, b)) = spec.split_once("..")
			&& spec != ".."
		{
			let (Some(a), Some(b)) = (commit(a)?, commit(b)?) else {
				return Ok(false);
			};
			no.push(a);
			yes.push(b);
			return Ok(true);
		}
		if let Some(spec) = spec.strip_suffix("^!") {
			let Some(id) = commit(spec)? else {
				return Ok(false);
			};
			yes.push(id);
			no.extend(&self.commit(id)?.parents);
			return Ok(true);
		}
		if let Some(spec) = spec.strip_suffix("^@") {
			let Some(id) = commit(spec)? else {
				return Ok(false);
			};
			yes.extend(&self.commit(id)?.parents);
			return Ok(true);
		}
		Ok(match commit(spec)? {
			Some(id) => {
				yes.push(id);
				true
			},
			None => false,
		})
	}

	/// Every commit reachable from `tips`, them included.
	pub fn ancestors(&self, tips: impl IntoIterator<Item = Id>) -> Res<HashSet<Id>> {
		let mut seen = HashSet::default();
		let mut todo: Vec<Id> = tips.into_iter().collect();
		while let Some(id) = todo.pop() {
			if seen.insert(id) {
				todo.extend(&self.commit(id)?.parents);
			}
		}
		Ok(seen)
	}

	/// Whether `old` is `new` or in its history.
	pub fn is_ancestor(&self, old: Id, new: Id) -> Res<bool> {
		let mut seen = HashSet::default();
		let mut todo = VecDeque::from([new]);
		while let Some(id) = todo.pop_front() {
			if id == old {
				return Ok(true);
			}
			if seen.insert(id) {
				todo.extend(&self.commit(id)?.parents);
			}
		}
		Ok(false)
	}

	/// The best common ancestors of `a` and `b`, newest first.
	pub fn merge_bases(&self, a: Id, b: Id) -> Res<Vec<Id>> {
		let (ours, theirs) = (self.ancestors([a])?, self.ancestors([b])?);
		let mut best: HashSet<Id> = ours.intersection(&theirs).copied().collect();
		let common: Vec<Id> = best.iter().copied().collect();
		for id in common {
			for parent in &self.commit(id)?.parents {
				best.remove(parent);
			}
		}
		let mut bases: Vec<(i64, Id)> = best
			.into_iter()
			.map(|id| Ok((self.commit(id)?.committer.time, id)))
			.collect::<Res<_>>()?;
		bases.sort_unstable_by(|a, b| b.cmp(a));
		Ok(bases.into_iter().map(|(_, id)| id).collect())
	}

	/// The commits of `walk`, in the order they are shown.
	pub fn walk(&self, walk: &Walk) -> Res<Vec<Shown>> {
		if walk.follow
			&& let Some(path) = walk.paths.single()
		{
			return self.walk_following(walk, path.to_owned());
		}
		let hidden = self.ancestors(walk.range.exclude.iter().copied())?;
		let limit = if walk.order == Order::Default && !walk.reverse && !walk.rewrite {
			walk.max.map(|max| max + walk.skip)
		} else {
			None
		};
		// The walk by date: each commit with the parents to go on with, and
		// whether it changes nothing of the paths.
		let mut found: Vec<(Rc<Commit>, Vec<Id>, bool)> = Vec::new();
		let mut seen = HashSet::default();
		let mut queue = BinaryHeap::new();
		let mut turn = 0_u64;
		let mut push = |queue: &mut BinaryHeap<_>, id: Id| -> Res {
			if !hidden.contains(&id) && seen.insert(id) {
				turn += 1;
				queue.push((self.commit(id)?.committer.time, std::cmp::Reverse(turn), id));
			}
			Ok(())
		};
		for &id in &walk.range.include {
			push(&mut queue, id)?;
		}
		let mut count = 0;
		while let Some((time, _, id)) = queue.pop() {
			if walk.since.is_some_and(|since| time < since) && walk.order == Order::Default {
				continue;
			}
			let commit = self.commit(id)?;
			let mut parents = commit.parents.clone();
			if walk.first_parent {
				parents.truncate(1);
			}
			let same = !walk.paths.is_empty() && self.simplify(&commit, &mut parents, &walk.paths)?;
			for &parent in &parents {
				push(&mut queue, parent)?;
			}
			count += usize::from(!same && self.wanted(walk, &commit)?);
			found.push((commit, parents, same));
			if limit.is_some_and(|limit| count >= limit) {
				break;
			}
		}
		if walk.order != Order::Default {
			found = sorted(found, walk.order);
		}
		if walk.rewrite && !walk.paths.is_empty() {
			let at: HashMap<Id, (Vec<Id>, bool)> = found
				.iter()
				.map(|(commit, parents, same)| (commit.id, (parents.clone(), *same)))
				.collect();
			for (_, parents, same) in &mut found {
				for parent in parents.iter_mut() {
					// The nearest ancestor that is shown.
					while let Some((next, true)) = at.get(parent)
						&& next.len() == 1
					{
						*parent = next[0];
					}
				}
				let mut unique = HashSet::default();
				parents.retain(|parent| {
					unique.insert(*parent)
						&& !matches!(at.get(parent), Some((next, true)) if next.is_empty())
				});
				// A merge of lines that both show joins them.
				if parents.len() > 1 {
					*same = false;
				}
			}
		}
		let sides = match walk.range.ends {
			Some((left, _)) => Some(self.ancestors([left])?),
			None => None,
		};
		let mut shown = Vec::new();
		let mut skip = walk.skip;
		for (commit, parents, same) in found {
			if same || !self.wanted(walk, &commit)? {
				continue;
			}
			if skip > 0 {
				skip -= 1;
				continue;
			}
			if walk.max.is_some_and(|max| shown.len() >= max) {
				break;
			}
			let left = sides.as_ref().is_some_and(|left| left.contains(&commit.id));
			let mark = if left { '<' } else { '>' };
			let parents = if walk.rewrite {
				parents
			} else {
				commit.parents.clone()
			};
			shown.push(Shown { commit, parents, mark, paths: None });
		}
		if walk.reverse {
			shown.reverse();
		}
		Ok(shown)
	}

	/// Whether `commit` passes the filters of `walk` but the paths.
	fn wanted(&self, walk: &Walk, commit: &Commit) -> Res<bool> {
		let count = commit.parents.len();
		let time = commit.committer.time;
		let any = |list: &[regex::bytes::Regex], text: &[u8]| {
			list.is_empty() || list.iter().any(|pattern| pattern.is_match(text))
		};
		let who = |sig: &super::git::Sig| format!("{} <{}>", sig.name, sig.email);
		Ok(count >= walk.min_parents
			&& walk.max_parents.is_none_or(|max| count <= max)
			&& walk.since.is_none_or(|since| time >= since)
			&& walk.until.is_none_or(|until| time <= until)
			&& (walk.author.is_empty() || any(&walk.author, who(&commit.author).as_bytes()))
			&& (walk.committer.is_empty() || any(&walk.committer, who(&commit.committer).as_bytes()))
			&& any(&walk.grep, &commit.message)
			&& match &walk.pickaxe {
				Some(text) => self.counts_change(commit, text, &walk.paths)?,
				None => true,
			})
	}

	/// Whether `commit` changes how often `text` occurs in a file.
	fn counts_change(&self, commit: &Commit, text: &BString, paths: &Paths) -> Res<bool> {
		if commit.parents.len() > 1 {
			return Ok(false);
		}
		let old = commit
			.parents
			.first()
			.map(|id| self.tree_of(*id))
			.transpose()?;
		let (gone, came) = self.changed(old, Some(commit.tree))?;
		let count = |node: Option<&super::git::Node>| -> Res<usize> {
			match node {
				Some(node) if node.mode != super::git::MODULE => {
					Ok(self.blob(node.id)?.find_iter(text).count())
				},
				_ => Ok(0),
			}
		};
		for path in gone.keys().chain(came.keys()) {
			if paths.has(path.as_bstr()) && count(gone.get(path))? != count(came.get(path))? {
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// Whether `commit` leaves `paths` as its parents have them; a merge that
	/// took them whole from one parent goes on with that one alone.
	fn simplify(&self, commit: &Commit, parents: &mut Vec<Id>, paths: &Paths) -> Res<bool> {
		let differs = |parent: Option<Id>| -> Res<bool> {
			let old = parent.map(|id| self.tree_of(id)).transpose()?;
			let (gone, came) = self.changed(old, Some(commit.tree))?;
			Ok(gone
				.keys()
				.chain(came.keys())
				.any(|path| paths.has(path.as_bstr())))
		};
		if parents.is_empty() {
			return Ok(!differs(None)?);
		}
		for &parent in &*parents {
			if !differs(Some(parent))? {
				*parents = vec![parent];
				return Ok(true);
			}
		}
		Ok(false)
	}

	/// The commits that touched the file at `path`, under the names it had.
	fn walk_following(&self, walk: &Walk, mut path: BString) -> Res<Vec<Shown>> {
		let inner = Walk {
			range: walk.range.clone(),
			order: walk.order,
			first_parent: walk.first_parent,
			..Walk::default()
		};
		let mut shown = Vec::new();
		let mut skip = walk.skip;
		for found in self.walk(&inner)? {
			let commit = &found.commit;
			// A merge brings no change of its own.
			if commit.parents.len() > 1 {
				continue;
			}
			let old = commit
				.parents
				.first()
				.map(|id| self.tree_of(*id))
				.transpose()?;
			let (gone, came) = self.changed(old, Some(commit.tree))?;
			if !gone.contains_key(&path) && !came.contains_key(&path) {
				continue;
			}
			let mut paths = Paths::literal(path.as_bstr());
			let is = path.clone();
			if !gone.contains_key(&path) && !gone.is_empty() {
				let from = super::diff::pairs(self, gone, came, true)?
					.into_iter()
					.find(|pair| pair.new_path == is && pair.old_path != is);
				if let Some(pair) = from {
					paths = Paths::literal(is.as_bstr()).and(pair.old_path.as_bstr());
					path = pair.old_path;
				}
			}
			if !self.wanted(walk, commit)? {
				continue;
			}
			if skip > 0 {
				skip -= 1;
				continue;
			}
			if walk.max.is_some_and(|max| shown.len() >= max) {
				break;
			}
			shown.push(Shown { paths: Some(paths), ..found });
		}
		if walk.reverse {
			shown.reverse();
		}
		Ok(shown)
	}
}

/// `found` with every parent after its children.
fn sorted(
	found: Vec<(Rc<Commit>, Vec<Id>, bool)>,
	order: Order,
) -> Vec<(Rc<Commit>, Vec<Id>, bool)> {
	let at: HashMap<Id, usize> = found
		.iter()
		.enumerate()
		.map(|(at, (commit, ..))| (commit.id, at))
		.collect();
	let mut waiting = vec![0_usize; found.len()];
	for (_, parents, _) in &found {
		for parent in parents {
			if let Some(&at) = at.get(parent) {
				waiting[at] += 1;
			}
		}
	}
	// By date (then as pushed), or the last pushed first.
	let mut ready: BinaryHeap<(i64, i64, usize)> = BinaryHeap::new();
	let mut turn = 0_i64;
	let key = |at: usize, turn: &mut i64| {
		*turn += 1;
		match order {
			Order::Topo => (0, *turn, at),
			_ => (found[at].0.committer.time, -*turn, at),
		}
	};
	let mut tips: Vec<usize> = (0..found.len()).filter(|&at| waiting[at] == 0).collect();
	if order == Order::Topo {
		tips.reverse();
	}
	for at in tips {
		ready.push(key(at, &mut turn));
	}
	let mut order = Vec::with_capacity(found.len());
	while let Some((_, _, next)) = ready.pop() {
		order.push(next);
		for parent in &found[next].1 {
			if let Some(&at) = at.get(parent) {
				waiting[at] -= 1;
				if waiting[at] == 0 {
					ready.push(key(at, &mut turn));
				}
			}
		}
	}
	let mut found: Vec<Option<_>> = found.into_iter().map(Some).collect();
	order
		.into_iter()
		.filter_map(|at| found[at].take())
		.collect()
}

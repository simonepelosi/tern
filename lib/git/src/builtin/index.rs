//! The index: the files staged for the next commit.

use std::{io::Write as _, ops::Range};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	index::entry::{Flags, Mode, Stat},
};

use super::{
	OrDie as _, Res, fatal,
	git::{Git, Id, Node, Tree},
};

/// A staged file.
#[derive(Clone, Debug)]
pub struct Entry {
	pub path:  BString,
	pub node:  Node,
	/// 0, or which side of a conflict it is: 1 base, 2 ours, 3 theirs.
	pub stage: u8,
	/// The worktree file's when it was last seen holding this content.
	pub stat:  Stat,
	/// Intent to add, skip-worktree and assume-valid.
	pub flags: Flags,
}

impl Entry {
	/// Whether only the intent to add the file is recorded.
	pub const fn intended(&self) -> bool {
		self.flags.contains(Flags::INTENT_TO_ADD)
	}

	/// Whether the worktree is not looked at for it.
	pub const fn skipped(&self) -> bool {
		self.flags.contains(Flags::SKIP_WORKTREE) || self.flags.contains(Flags::ASSUME_VALID)
	}
}

/// A moment: seconds since the epoch, and nanoseconds.
pub type Time = (i64, u32);

/// The entries in path order, and the lock held to replace them.
pub struct Index {
	pub entries: Vec<Entry>,
	/// When the file was written: an entry as new may hide a later change.
	pub time:    Time,
	lock:        Option<gix::lock::File>,
}

impl Git<'_> {
	/// Reads the index.
	pub fn index(&self) -> Res<Index> {
		let file = gix::index::File::at_or_default(
			self.repo.index_path(),
			self.repo.object_hash(),
			false,
			gix::index::decode::Options::default(),
		)
		.map_err(|error| fatal(format_args!("index file corrupt: {error}")))?;
		if file.is_sparse() {
			return Err(fatal("this git reads no sparse index; run git sparse-checkout disable"));
		}
		let keep = Flags::INTENT_TO_ADD | Flags::SKIP_WORKTREE | Flags::ASSUME_VALID;
		Ok(Index {
			entries: file
				.entries()
				.iter()
				.map(|entry| Entry {
					path:  entry.path(&file).to_owned(),
					node:  Node { mode: entry.mode.bits(), id: entry.id },
					stage: entry.stage_raw() as u8,
					stat:  entry.stat,
					flags: entry.flags & keep,
				})
				.collect(),
			time:    (file.timestamp().unix_seconds(), file.timestamp().nanoseconds()),
			lock:    None,
		})
	}

	/// Reads the index to change it: nobody else can until it is saved or
	/// dropped.
	pub fn lock_index(&self) -> Res<Index> {
		let path = self.repo.index_path();
		// Locked before the read, so no other writer's entries get lost.
		let lock = gix::lock::File::acquire_to_update_resource(
			&path,
			gix::lock::acquire::Fail::Immediately,
			None,
			0,
		)
		.map_err(|_| {
			fatal(format_args!(
				"Unable to create '{}.lock': File exists.\n\nAnother git process seems to be running \
				 in this repository, or the lock file may be stale",
				path.display()
			))
		})?;
		Ok(Index { lock: Some(lock), ..self.index()? })
	}
}

impl Index {
	/// An index of `tree`, in memory only.
	pub fn of(tree: Tree) -> Self {
		Self {
			entries: tree
				.into_iter()
				.map(|(path, node)| Entry {
					path,
					node,
					stage: 0,
					stat: Stat::default(),
					flags: Flags::empty(),
				})
				.collect(),
			time:    (0, 0),
			lock:    None,
		}
	}

	/// Replaces the index file and lets go of the lock.
	pub fn save(&mut self, git: &Git<'_>) -> Res {
		let Some(lock) = self.lock.take() else {
			return Err(fatal("the index is not locked"));
		};
		let mut state = gix::index::State::new(git.repo.object_hash());
		for entry in &self.entries {
			let mode = Mode::from_bits(entry.node.mode)
				.ok_or_else(|| fatal(format_args!("invalid mode for '{}'", entry.path)))?;
			let mut flags = entry.flags | Flags::from_bits_retain(u32::from(entry.stage) << 12);
			if flags.intersects(Flags::INTENT_TO_ADD | Flags::SKIP_WORKTREE) {
				flags |= Flags::EXTENDED;
			}
			state.dangerously_push_entry(entry.stat, entry.node.id, flags, mode, entry.path.as_bstr());
		}
		let file = gix::index::File::from_state(state, git.repo.index_path());
		let mut out = std::io::BufWriter::with_capacity(1 << 16, lock);
		file
			.write_to(&mut out, gix::index::write::Options::default())
			.die()?;
		out.flush().die()?;
		let lock = out.into_inner().die()?;
		lock.commit().map_err(|error| fatal(error.error))?;
		Ok(())
	}

	/// The entries of `path`, whatever their stage.
	pub fn range(&self, path: &BStr) -> Range<usize> {
		let start = self
			.entries
			.partition_point(|entry| entry.path.as_bstr() < path);
		let len = self.entries[start..]
			.iter()
			.take_while(|entry| entry.path == path)
			.count();
		start..start + len
	}

	/// The merged entry of `path`.
	pub fn get(&self, path: &BStr) -> Option<&Entry> {
		self.entries[self.range(path)]
			.first()
			.filter(|entry| entry.stage == 0)
	}

	/// Whether `path` has an entry of any stage.
	pub fn has(&self, path: &BStr) -> bool {
		!self.range(path).is_empty()
	}

	/// Whether any entry is below directory `dir` (no trailing slash).
	pub fn has_below(&self, dir: &BStr) -> bool {
		let mut dir = dir.to_owned();
		dir.push(b'/');
		let at = self.entries.partition_point(|entry| entry.path < dir);
		self
			.entries
			.get(at)
			.is_some_and(|entry| entry.path.starts_with(&dir))
	}

	/// Drops every entry of `path`; whether there was one.
	pub fn remove(&mut self, path: &BStr) -> bool {
		let range = self.range(path);
		let found = !range.is_empty();
		self.entries.drain(range);
		found
	}

	/// Stages `node` at `path`, replacing every stage of it and whatever it
	/// cannot stand beside (a file where it needs a directory, files below
	/// it).
	pub fn put(&mut self, path: &BStr, node: Node, stat: Stat) {
		self.clear_way(path);
		let range = self.range(path);
		self.entries.splice(range, [Entry {
			path: path.to_owned(),
			node,
			stage: 0,
			stat,
			flags: Flags::empty(),
		}]);
	}

	/// Drops what cannot stand beside a file at `path`.
	fn clear_way(&mut self, path: &BStr) {
		for (slash, _) in path.iter().enumerate().filter(|&(_, &b)| b == b'/') {
			self.remove(path[..slash].as_bstr());
		}
		if self.has_below(path) {
			let mut dir = path.to_owned();
			dir.push(b'/');
			self.entries.retain(|entry| !entry.path.starts_with(&dir));
		}
	}

	/// The sides of `path`'s conflict: base, ours and theirs.
	pub fn sides(&self, path: &BStr) -> [Option<Node>; 3] {
		let mut sides = [None; 3];
		for entry in &self.entries[self.range(path)] {
			if let Some(at) = usize::from(entry.stage).checked_sub(1) {
				sides[at] = Some(entry.node);
			}
		}
		sides
	}

	/// The paths in conflict.
	pub fn unmerged(&self) -> Vec<BString> {
		let mut paths: Vec<BString> = self
			.entries
			.iter()
			.filter(|entry| entry.stage > 0)
			.map(|entry| entry.path.clone())
			.collect();
		paths.dedup();
		paths
	}

	/// The staged files as a tree (conflicts and intents left out).
	pub fn tree(&self) -> Tree {
		self
			.entries
			.iter()
			.filter(|entry| entry.stage == 0 && !entry.intended())
			.map(|entry| (entry.path.clone(), entry.node))
			.collect()
	}

	/// Stores the staged files as a tree.
	///
	/// # Errors
	/// While a path is in conflict.
	pub fn write_tree(&self, git: &Git<'_>) -> Res<Id> {
		if let Some(path) = self.unmerged().first() {
			return Err(super::Die {
				code: 128,
				text: format!(
					"{path}: unmerged ({})\nfatal: git-write-tree: error building trees\n",
					git.null()
				),
			});
		}
		git.write_tree(
			self
				.entries
				.iter()
				.filter(|entry| !entry.intended())
				.map(|entry| (entry.path.as_bstr(), entry.node)),
		)
	}
}

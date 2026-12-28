//! The worktree: what its files hold, writing and removing them, moving
//! from one tree to another without losing a change, and paths given on the
//! command line.

use std::{
	cell::RefCell,
	collections::BTreeSet,
	fs,
	io::{Read as _, Write as _},
	path::{Path, PathBuf},
};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	filter::plumbing::{
		driver::apply::Delay,
		pipeline::convert::{ToGitOutcome, ToWorktreeOutcome, to_worktree},
	},
	index::entry::{Mode, Stat, stat},
	objs::Kind,
};

use super::{
	Die, OrDie as _, Res, fatal,
	git::{EXEC, FILE, Git, LINK, MODULE, Node, Tree},
	index::{Entry, Index, Time},
};

/// What stands in the way of moving the worktree, and how git words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Move {
	/// Switching branches.
	Checkout,
	/// Merging, picking, applying a stash.
	Merge,
	/// `reset --keep` and `--merge`.
	Reset,
}

impl Move {
	/// git's refusal over the `changed` and the `untracked` files in the way.
	fn refusal(self, changed: &[BString], untracked: &[BString], removed: &[BString]) -> Die {
		let (verb, before) = match self {
			Self::Checkout => ("checkout", "switch branches"),
			Self::Merge => ("merge", "merge"),
			Self::Reset => ("reset", "reset"),
		};
		let list =
			|paths: &[BString]| -> String { paths.iter().map(|path| format!("\t{path}\n")).collect() };
		let mut text = String::new();
		if !changed.is_empty() {
			text += &format!(
				"error: Your local changes to the following files would be overwritten by \
				 {verb}:\n{}Please commit your changes or stash them before you {before}.\n",
				list(changed)
			);
		}
		if !removed.is_empty() {
			text += &format!(
				"error: The following untracked working tree files would be removed by \
				 {verb}:\n{}Please move or remove them before you {before}.\n",
				list(removed)
			);
		}
		if !untracked.is_empty() {
			text += &format!(
				"error: The following untracked working tree files would be overwritten by \
				 {verb}:\n{}Please move or remove them before you {before}.\n",
				list(untracked)
			);
		}
		text.push_str("Aborting\n");
		Die { code: 1, text }
	}
}

/// Which files a listing of the worktree names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Others {
	/// Untracked files, a directory without any tracked one as itself.
	Folded,
	/// Every untracked file.
	All,
	/// Ignored files, a wholly ignored directory as itself.
	Ignored,
}

/// `path` as this system spells it.
fn native(path: &BStr) -> &Path {
	#[cfg(unix)]
	return Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path));
	// A name that is no UTF-8 cannot be on this disk.
	#[cfg(not(unix))]
	return Path::new(path.to_str().unwrap_or("\u{fffd}"));
}

/// The worktree of a repository.
pub struct Work<'g> {
	git:      &'g Git<'g>,
	/// Its root directory.
	pub root: PathBuf,
	/// Line endings and `ident`, once a file needs them.
	filter:   RefCell<Option<gix::filter::Pipeline<'g>>>,
	/// Whether any file may need them.
	filters:  bool,
	/// Whether the executable bit counts.
	modes:    bool,
}

impl<'g> Work<'g> {
	/// The worktree of `git`.
	pub fn new(git: &'g Git<'g>) -> Res<Self> {
		let root = git.root()?.to_path_buf();
		let set = |key: &str| {
			git.config
				.get(key)
				.is_some_and(|value| value != "false" && value != "native")
		};
		let filters = set("core.autocrlf")
			|| set("core.eol")
			|| set("core.attributesfile")
			|| git.common.join("info/attributes").exists()
			|| root.join(".gitattributes").exists()
			|| git
				.index()?
				.entries
				.iter()
				.any(|entry| entry.path.ends_with(b".gitattributes"));
		Ok(Self {
			root,
			filter: RefCell::new(None),
			filters,
			modes: cfg!(unix) && git.config.bool("core.filemode", true),
			git,
		})
	}

	/// The absolute path of `path`.
	pub fn at(&self, path: &BStr) -> PathBuf {
		self.root.join(native(path))
	}

	/// The file at `path` itself: `None` when there is none, or when a
	/// symlink stands in for one of its directories.
	pub fn look(&self, path: &BStr) -> Option<fs::Metadata> {
		for (slash, _) in path.iter().enumerate().filter(|&(_, &b)| b == b'/') {
			let dir = fs::symlink_metadata(self.at(path[..slash].as_bstr())).ok()?;
			if !dir.is_dir() {
				return None;
			}
		}
		fs::symlink_metadata(self.at(path)).ok()
	}

	/// The stat an index entry keeps of the file at `path`.
	pub fn stat(&self, path: &BStr) -> Stat {
		gix::index::fs::Metadata::from_path_no_follow(&self.at(path))
			.ok()
			.and_then(|meta| Stat::from_fs(&meta).ok())
			.unwrap_or_default()
	}

	/// The mode a file with `meta` is committed with; `known`: the one it has
	/// in the index.
	fn mode(&self, meta: &fs::Metadata, known: Option<u32>) -> u32 {
		if meta.is_symlink() {
			return LINK;
		}
		if !self.modes {
			return known.filter(|&mode| mode == EXEC).unwrap_or(FILE);
		}
		#[cfg(unix)]
		if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o100 != 0 {
			return EXEC;
		}
		FILE
	}

	/// The file at `path` as it would be committed: its mode and content.
	/// `None` for no file; a directory is none.
	pub fn read(&self, path: &BStr, known: Option<u32>) -> Res<Option<(u32, Vec<u8>)>> {
		let Some(meta) = self.look(path) else {
			return Ok(None);
		};
		if meta.is_dir() {
			return Ok(None);
		}
		let mode = self.mode(&meta, known);
		let at = self.at(path);
		if mode == LINK {
			let to = fs::read_link(&at).die()?;
			return Ok(Some((mode, to.into_os_string().into_encoded_bytes())));
		}
		if !meta.is_file() {
			return Ok(None);
		}
		let bytes = fs::read(&at)
			.map_err(|error| fatal(format_args!("could not open '{path}' for reading: {error}")))?;
		Ok(Some((mode, self.clean(path, bytes)?)))
	}

	/// The pipeline between stored and worktree content.
	fn filtered<T>(&self, run: impl FnOnce(&mut gix::filter::Pipeline<'g>) -> Res<T>) -> Res<T> {
		let mut filter = self.filter.borrow_mut();
		let filter = match &mut *filter {
			Some(filter) => filter,
			none => none.insert(self.git.repo.filter_pipeline(None).die()?.0),
		};
		run(filter)
	}

	/// Worktree content as it is stored.
	fn clean(&self, path: &BStr, bytes: Vec<u8>) -> Res<Vec<u8>> {
		if !self.filters {
			return Ok(bytes);
		}
		let index = gix::index::State::new(self.git.repo.object_hash());
		let changed = self.filtered(|filter| {
			Ok(
				match filter
					.convert_to_git(bytes.as_slice(), native(path), &index)
					.die()?
				{
					ToGitOutcome::Unchanged(_) => None,
					ToGitOutcome::Buffer(changed) => Some(changed.to_vec()),
					ToGitOutcome::Process(mut read) => {
						let mut changed = Vec::new();
						read.read_to_end(&mut changed).die()?;
						Some(changed)
					},
				},
			)
		})?;
		Ok(changed.unwrap_or(bytes))
	}

	/// Stored content as it is checked out.
	fn smudge(&self, path: &BStr, bytes: Vec<u8>) -> Res<Vec<u8>> {
		if !self.filters {
			return Ok(bytes);
		}
		let changed = self.filtered(|filter| {
			let options = to_worktree::Options { can_delay: Delay::Forbid, ..Default::default() };
			Ok(match filter.convert_to_worktree(&bytes, path, options).die()? {
				ToWorktreeOutcome::Unchanged(_) => None,
				ToWorktreeOutcome::Buffer(changed) => Some(changed.to_vec()),
				mut process @ ToWorktreeOutcome::Process(_) => {
					let mut changed = Vec::new();
					process.read_to_end(&mut changed).die()?;
					Some(changed)
				},
			})
		})?;
		Ok(changed.unwrap_or(bytes))
	}

	/// What the worktree holds for `entry`: `None` when the file is gone.
	/// Unchanged by its stat, it is not read; `time`: when the index was
	/// written.
	pub fn node(&self, entry: &Entry, time: Time) -> Res<Option<Node>> {
		if entry.skipped() {
			return Ok(Some(entry.node));
		}
		let Some(meta) = self.look(entry.path.as_bstr()) else {
			return Ok(None);
		};
		if entry.node.mode == MODULE {
			if !meta.is_dir() {
				return Ok(None);
			}
			// Its own `HEAD`, once it is checked out.
			let head = super::git::at(&self.at(entry.path.as_bstr()))
				.and_then(|dir| {
					gix::open::Options::isolated()
						.open_path_as_is(true)
						.open(dir)
						.ok()
				})
				.and_then(|repo| repo.to_thread_local().head_id().ok().map(gix::Id::detach));
			return Ok(Some(Node { mode: MODULE, id: head.unwrap_or(entry.node.id) }));
		}
		if entry.stage == 0 && !entry.intended() {
			let options = stat::Options::default();
			let now = self.stat(entry.path.as_bstr());
			if entry.stat.matches(&now, options)
				&& time > (i64::from(entry.stat.mtime.secs), entry.stat.mtime.nsecs)
				&& self.mode(&meta, Some(entry.node.mode)) == entry.node.mode
			{
				return Ok(Some(entry.node));
			}
		}
		let Some((mode, data)) = self.read(entry.path.as_bstr(), Some(entry.node.mode))? else {
			return Ok(None);
		};
		Ok(Some(Node { mode, id: self.git.hash(Kind::Blob, &data)? }))
	}

	/// Stores the file at `path` as a blob; `None` when there is no file.
	pub fn store(&self, path: &BStr, known: Option<u32>) -> Res<Option<(Node, Stat)>> {
		// Taken before the content: a change after it shows as one.
		let stat = self.stat(path);
		let Some((mode, data)) = self.read(path, known)? else {
			return Ok(None);
		};
		Ok(Some((Node { mode, id: self.git.write(Kind::Blob, &data)? }, stat)))
	}

	/// Checks `node` out at `path`, over whatever file is there; the stat for
	/// its index entry.
	pub fn write(&self, path: &BStr, node: Node) -> Res<Stat> {
		checked(path)?;
		let at = self.at(path);
		// Directories first; a file standing where one goes was checked to be
		// in nobody's way.
		for (slash, _) in path.iter().enumerate().filter(|&(_, &b)| b == b'/') {
			let dir = self.at(path[..slash].as_bstr());
			match fs::symlink_metadata(&dir) {
				Ok(meta) if meta.is_dir() => {},
				Ok(_) => {
					fs::remove_file(&dir).die()?;
					fs::create_dir(&dir).die()?;
				},
				Err(_) => fs::create_dir(&dir).die()?,
			}
		}
		if node.mode == MODULE {
			fs::create_dir_all(&at).die()?;
			return Ok(self.stat(path));
		}
		let data = self.git.blob(node.id)?;
		match fs::symlink_metadata(&at) {
			// Empty, unless everything is being forced.
			Ok(meta) if meta.is_dir() => fs::remove_dir_all(&at).die()?,
			Ok(_) => fs::remove_file(&at)
				.map_err(|error| fatal(format_args!("unable to unlink old '{path}': {error}")))?,
			Err(_) => {},
		}
		if node.mode == LINK {
			#[cfg(unix)]
			std::os::unix::fs::symlink(native(data.as_bstr()), &at).die()?;
			#[cfg(not(unix))]
			fs::write(&at, &data).die()?;
			return Ok(self.stat(path));
		}
		let data = self.smudge(path, data)?;
		let mut options = fs::OpenOptions::new();
		options.write(true).create_new(true);
		#[cfg(unix)]
		std::os::unix::fs::OpenOptionsExt::mode(
			&mut options,
			if node.mode == EXEC { 0o777 } else { 0o666 },
		);
		options
			.open(&at)
			.and_then(|mut file| file.write_all(&data))
			.map_err(|error| fatal(format_args!("unable to create file {path}: {error}")))?;
		Ok(self.stat(path))
	}

	/// Removes the file at `path` and the directories that leaves empty.
	pub fn remove(&self, path: &BStr) -> Res {
		let Some(meta) = self.look(path) else {
			return Ok(());
		};
		let at = self.at(path);
		if meta.is_dir() {
			// A submodule's directory: only if it holds nothing.
			let _ = fs::remove_dir(&at);
		} else {
			fs::remove_file(&at)
				.map_err(|error| fatal(format_args!("unable to unlink '{path}': {error}")))?;
		}
		self.prune(&at);
		Ok(())
	}

	/// Removes the empty directories above `at`, but the root and the one the
	/// command runs in.
	pub fn prune(&self, at: &Path) {
		for dir in at.ancestors().skip(1) {
			if dir == self.root
				|| self.git.cwd.starts_with(dir)
				|| self.root.join(&self.git.prefix).starts_with(dir)
				|| fs::remove_dir(dir).is_err()
			{
				return;
			}
		}
	}

	/// The untracked or ignored files `which` names, in path order; a
	/// directory ends in `/`.
	pub fn others(&self, index: &Index, which: Others) -> Res<Vec<BString>> {
		let state = gix::index::State::new(self.git.repo.object_hash());
		let mut ignores = self
			.git
			.repo
			.excludes(
				&state,
				None,
				gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
			)
			.die()?;
		let mut found = Vec::new();
		let mut walk = Walk { work: self, index, which, ignores: &mut ignores, found: &mut found };
		walk.dir(&BString::default(), false)?;
		found.sort_unstable();
		Ok(found)
	}

	/// Moves the index and the worktree from tree `old` to tree `new`. A
	/// change that would be lost refuses the move before anything is written.
	pub fn shift(&self, index: &mut Index, old: &Tree, new: &Tree, why: Move) -> Res {
		let mut paths: Vec<&BString> = old.keys().chain(new.keys()).collect();
		paths.sort_unstable();
		paths.dedup();
		paths.retain(|path| old.get(*path) != new.get(*path));
		let (mut changed, mut untracked) = (Vec::new(), Vec::new());
		let mut todo: Vec<(&BString, Option<Node>)> = Vec::new();
		let time = index.time;
		for path in paths {
			let (from, to) = (old.get(path).copied(), new.get(path).copied());
			if index.range(path.as_bstr()).len() > 1 {
				changed.push(path.clone());
				continue;
			}
			let entry = index.get(path.as_bstr());
			let staged = entry.map(|entry| entry.node);
			if staged == to && (staged.is_some() || self.look(path.as_bstr()).is_none()) {
				continue;
			}
			if staged != from {
				if to.is_some() || staged.is_some() {
					changed.push(path.clone());
				}
				continue;
			}
			match entry {
				Some(entry) => match self.node(entry, time)? {
					Some(node) if Some(node) != staged => {
						changed.push(path.clone());
						continue;
					},
					// A directory of untracked files may stand where it was.
					None
						if self.look(path.as_bstr()).is_some_and(|meta| meta.is_dir())
							&& to.is_some() =>
					{
						untracked.push(path.clone());
						continue;
					},
					_ => {},
				},
				None if to.is_none() => continue,
				None => {},
			}
			todo.push((path, to));
		}
		let leaving: BTreeSet<&BStr> = todo
			.iter()
			.filter(|(_, to)| to.is_none())
			.map(|(path, _)| path.as_bstr())
			.collect();
		for (path, to) in &todo {
			if to.is_some() && index.get(path.as_bstr()).is_none() {
				self.in_the_way(index, path.as_bstr(), &leaving, &mut untracked)?;
			}
		}
		if !changed.is_empty() || !untracked.is_empty() {
			untracked.sort_unstable();
			untracked.dedup();
			return Err(why.refusal(&changed, &untracked, &[]));
		}
		for (path, to) in &todo {
			if to.is_none() {
				self.remove(path.as_bstr())?;
				index.remove(path.as_bstr());
			}
		}
		for (path, to) in todo {
			if let Some(node) = to {
				let stat = self.write(path.as_bstr(), node)?;
				index.put(path.as_bstr(), node, stat);
			}
		}
		Ok(())
	}

	/// Adds the untracked files that checking out a new file at `path` would
	/// overwrite. Ignored files count as expendable, as git has it, and those
	/// `leaving` go first.
	fn in_the_way(
		&self,
		index: &Index,
		path: &BStr,
		leaving: &BTreeSet<&BStr>,
		untracked: &mut Vec<BString>,
	) -> Res {
		for (slash, _) in path.iter().enumerate().filter(|&(_, &b)| b == b'/') {
			let dir = path[..slash].as_bstr();
			match self.look(dir) {
				None => return Ok(()),
				Some(meta) if meta.is_dir() => {},
				Some(_) => {
					if !leaving.contains(dir) && !self.ignored(dir)? {
						untracked.push(dir.to_owned());
					}
					return Ok(());
				},
			}
		}
		let Some(meta) = self.look(path) else {
			return Ok(());
		};
		if !meta.is_dir() {
			if !self.ignored(path)? {
				untracked.push(path.to_owned());
			}
			return Ok(());
		}
		let mut dirs = vec![path.to_owned()];
		while let Some(dir) = dirs.pop() {
			for name in fs::read_dir(self.at(dir.as_bstr())).die()? {
				let name = name.die()?;
				let mut below = dir.clone();
				below.push(b'/');
				below.extend_from_slice(name.file_name().as_encoded_bytes());
				if name.file_type().die()?.is_dir() {
					dirs.push(below);
				} else if !(index.has(below.as_bstr()) && leaving.contains(below.as_bstr())) {
					untracked.push(path.to_owned());
					return Ok(());
				}
			}
		}
		Ok(())
	}

	/// Whether the untracked file at `path` is ignored.
	pub fn ignored(&self, path: &BStr) -> Res<bool> {
		let state = gix::index::State::new(self.git.repo.object_hash());
		let mut ignores = self
			.git
			.repo
			.excludes(
				&state,
				None,
				gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
			)
			.die()?;
		for (slash, _) in path.iter().enumerate().filter(|&(_, &b)| b == b'/') {
			if ignores
				.at_entry(path[..slash].as_bstr(), Some(Mode::DIR))
				.die()?
				.is_excluded()
			{
				return Ok(true);
			}
		}
		Ok(ignores
			.at_entry(path, Some(Mode::FILE))
			.die()?
			.is_excluded())
	}

	/// Makes the index and every tracked file hold `new`, whatever changed;
	/// untracked files stay unless they stand in a tracked one's place.
	pub fn force(&self, index: &mut Index, new: &Tree) -> Res {
		let time = index.time;
		let mut gone: Vec<BString> = index
			.entries
			.iter()
			.filter(|entry| !new.contains_key(&entry.path))
			.map(|entry| entry.path.clone())
			.collect();
		gone.dedup();
		let mut stale = Vec::new();
		for (path, node) in new {
			checked(path.as_bstr())?;
			let same = match index.get(path.as_bstr()) {
				Some(entry) => entry.node == *node && self.node(entry, time)? == Some(*node),
				None => false,
			};
			if !same {
				stale.push((path, *node));
			}
		}
		for path in gone {
			self.remove(path.as_bstr())?;
			index.remove(path.as_bstr());
		}
		for (path, node) in stale {
			let stat = self.write(path.as_bstr(), node)?;
			index.put(path.as_bstr(), node, stat);
		}
		Ok(())
	}
}

/// Refuses a path no checkout may write to.
fn checked(path: &BStr) -> Res {
	let bad = path.is_empty()
		|| path.split(|&b| b == b'/').any(|part| {
			part.is_empty()
				|| part == b"."
				|| part == b".."
				|| part.eq_ignore_ascii_case(b".git")
				|| cfg!(windows) && part.iter().any(|b| matches!(b, b'\\' | b':'))
		});
	if bad {
		Err(fatal(format_args!("invalid path '{path}'")))
	} else {
		Ok(())
	}
}

/// A walk over the worktree for [`Work::others`].
struct Walk<'w, 'g> {
	work:    &'w Work<'g>,
	index:   &'w Index,
	which:   Others,
	ignores: &'w mut gix::AttributeStack<'g>,
	found:   &'w mut Vec<BString>,
}

impl Walk<'_, '_> {
	/// Lists directory `dir` (empty: the root; else ending in `/`), all of
	/// it untracked or not.
	fn dir(&mut self, dir: &BString, untracked: bool) -> Res {
		let at = self.work.at(dir.as_bstr());
		let list = match fs::read_dir(&at) {
			Ok(list) => list,
			Err(error) => {
				super::err!(self.work.git, "warning: could not open directory '{dir}': {error}\n");
				return Ok(());
			},
		};
		for name in list {
			let name = name.die()?;
			let bytes = name.file_name();
			let bytes = bytes.as_encoded_bytes();
			if bytes == b".git" {
				continue;
			}
			let mut path = dir.clone();
			path.extend_from_slice(bytes);
			let is_dir = name.file_type().die()?.is_dir();
			if self.index.has(path.as_bstr()) {
				continue;
			}
			let tracked = is_dir && !untracked && self.index.has_below(path.as_bstr());
			let mode = if is_dir { Mode::DIR } else { Mode::FILE };
			let ignored = self
				.ignores
				.at_entry(path.as_bstr(), Some(mode))
				.die()?
				.is_excluded();
			if is_dir {
				path.push(b'/');
			}
			if tracked {
				self.dir(&path, false)?;
			} else if ignored {
				if self.which == Others::Ignored && (!is_dir || self.any(&path)?) {
					self.found.push(path);
				}
			} else if !is_dir {
				if self.which != Others::Ignored {
					self.found.push(path);
				}
			} else if name.path().join(".git").exists() {
				// Another repository: named, never entered.
				if self.which != Others::Ignored {
					self.found.push(path);
				}
			} else if self.which == Others::Folded {
				// Named once it holds a file that counts.
				let before = self.found.len();
				self.dir(&path, true)?;
				if self.found.len() > before {
					self.found.truncate(before);
					self.found.push(path);
				}
			} else {
				self.dir(&path, true)?;
			}
		}
		Ok(())
	}

	/// Whether directory `dir` holds any file.
	fn any(&self, dir: &BString) -> Res<bool> {
		let mut dirs = vec![self.work.at(dir.as_bstr())];
		while let Some(dir) = dirs.pop() {
			for name in fs::read_dir(dir).die()? {
				let name = name.die()?;
				if !name.file_type().die()?.is_dir() {
					return Ok(true);
				}
				dirs.push(name.path());
			}
		}
		Ok(false)
	}
}

/// Paths named on the command line.
#[derive(Clone, Debug, Default)]
pub struct Paths {
	specs: Vec<Spec>,
}

/// One of them.
#[derive(Clone, Debug)]
struct Spec {
	/// As typed.
	typed:   String,
	/// From the root, no trailing slash; empty for all of it.
	path:    BString,
	/// It has wildcards to match.
	glob:    bool,
	/// `*` stops at `/`.
	shallow: bool,
	/// `:!path`: what the others name but these.
	exclude: bool,
	/// Letter case is ignored.
	icase:   bool,
	/// Only a directory (it ended in `/`).
	dir:     bool,
}

impl Paths {
	/// Reads `typed`, from the directory the command runs in.
	///
	/// # Errors
	/// A path outside the repository.
	pub fn new(git: &Git<'_>, typed: &[&str]) -> Res<Self> {
		let specs = typed
			.iter()
			.map(|&typed| {
				if typed.is_empty() {
					return Err(fatal(
						"empty string is not a valid pathspec. please use . instead if you meant to \
						 match all paths",
					));
				}
				let mut spec = Spec {
					typed:   typed.to_owned(),
					path:    BString::default(),
					glob:    !git.literal,
					shallow: false,
					exclude: false,
					icase:   false,
					dir:     typed.ends_with('/'),
				};
				let mut path = typed;
				let mut top = false;
				if !git.literal
					&& let Some(magic) = typed.strip_prefix(':')
				{
					if let Some((words, rest)) = magic
						.strip_prefix('(')
						.and_then(|magic| magic.split_once(')'))
					{
						for word in words.split(',') {
							match word {
								"top" => top = true,
								"literal" => spec.glob = false,
								"glob" => spec.shallow = true,
								"exclude" => spec.exclude = true,
								"icase" => spec.icase = true,
								"" => {},
								other => {
									return Err(fatal(format_args!(
										"Invalid pathspec magic '{other}' in '{typed}'"
									)));
								},
							}
						}
						path = rest;
					} else {
						path = magic;
						while let Some(c) = path.chars().next() {
							match c {
								'/' => top = true,
								'!' | '^' => spec.exclude = true,
								':' => {
									path = &path[1..];
									break;
								},
								_ => break,
							}
							path = &path[1..];
						}
					}
				}
				spec.path = place(git, path, top)
					.ok_or_else(|| {
						let root = git.root().map_or_else(|_| &*git.dir, |root| root);
						fatal(format_args!(
							"{typed}: '{typed}' is outside repository at '{}'",
							root.display()
						))
					})?
					.into();
				spec.glob &= spec.path.find_byteset(b"*?[\\").is_some();
				Ok(spec)
			})
			.collect::<Res<_>>()?;
		Ok(Self { specs })
	}

	/// The one file at `path` from the root.
	pub fn literal(path: &BStr) -> Self {
		Self {
			specs: vec![Spec {
				typed:   path.to_string(),
				path:    path.to_owned(),
				glob:    false,
				shallow: false,
				exclude: false,
				icase:   false,
				dir:     false,
			}],
		}
	}

	/// These and the one file at `path`.
	pub fn and(mut self, path: &BStr) -> Self {
		self.specs.append(&mut Self::literal(path).specs);
		self
	}

	/// Whether none were named (everything is meant).
	pub const fn is_empty(&self) -> bool {
		self.specs.is_empty()
	}

	/// The only path named, when it is a plain one.
	pub fn single(&self) -> Option<&BStr> {
		match self.specs.as_slice() {
			[spec] if !spec.glob && !spec.exclude => Some(spec.path.as_bstr()),
			_ => None,
		}
	}

	/// Whether `path` is among them (everything is, when none were named).
	pub fn has(&self, path: &BStr) -> bool {
		if self.specs.is_empty() {
			return true;
		}
		let only_excludes = self.specs.iter().all(|spec| spec.exclude);
		(only_excludes
			|| self
				.specs
				.iter()
				.any(|spec| !spec.exclude && spec.has(path)))
			&& !self.specs.iter().any(|spec| spec.exclude && spec.has(path))
	}

	/// The first path named that none of `known` is at or below, as typed.
	pub fn missing<'k>(&self, known: impl Iterator<Item = &'k BStr> + Clone) -> Option<&str> {
		self
			.specs
			.iter()
			.find(|spec| !spec.exclude && !known.clone().any(|path| spec.has(path)))
			.map(|spec| spec.typed.as_str())
	}

	/// Every plain path named, as typed and from the root.
	pub fn plain(&self) -> impl Iterator<Item = (&str, &BStr)> {
		self
			.specs
			.iter()
			.filter(|spec| !spec.exclude && !spec.glob)
			.map(|spec| (spec.typed.as_str(), spec.path.as_bstr()))
	}
}

impl Spec {
	/// Whether it names `path` or a directory above it.
	fn has(&self, path: &BStr) -> bool {
		if self.path.is_empty() {
			return true;
		}
		let file = path.strip_suffix(b"/").unwrap_or(path);
		let same = |a: &[u8], b: &[u8]| {
			if self.icase {
				a.eq_ignore_ascii_case(b)
			} else {
				a == b
			}
		};
		if same(file, &self.path) {
			return !self.dir || path.ends_with(b"/") || file.len() != path.len();
		}
		if file.len() > self.path.len()
			&& file[self.path.len()] == b'/'
			&& same(&file[..self.path.len()], &self.path)
		{
			return true;
		}
		if !self.glob {
			return false;
		}
		let mut mode = gix::glob::wildmatch::Mode::empty();
		if self.shallow {
			mode |= gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL;
		}
		if self.icase {
			mode |= gix::glob::wildmatch::Mode::IGNORE_CASE;
		}
		gix::glob::wildmatch(self.path.as_bstr(), file.as_bstr(), mode)
	}
}

/// `path` from the root, `None` when it leaves the repository; `top`: it is
/// from the root already.
pub fn place(git: &Git<'_>, path: &str, top: bool) -> Option<String> {
	let whole = if Path::new(path).is_absolute() {
		let root = git.root().ok()?;
		let at = Path::new(path);
		let below = at
			.strip_prefix(root)
			.ok()
			.map(Path::to_path_buf)
			.or_else(|| {
				// Through a symlink (`/tmp`), or in another spelling.
				let mut rest = PathBuf::new();
				for dir in at.ancestors() {
					if let Ok(real) = dir.canonicalize() {
						return Some(real.join(rest).strip_prefix(root).ok()?.to_path_buf());
					}
					rest = Path::new(dir.file_name()?).join(rest);
				}
				None
			})?;
		below.to_string_lossy().into_owned()
	} else if top {
		path.to_owned()
	} else {
		format!("{}{path}", git.prefix)
	};
	let mut parts: Vec<&str> = Vec::new();
	for part in whole.split('/') {
		match part {
			"" | "." => {},
			".." => {
				parts.pop()?;
			},
			part => parts.push(part),
		}
	}
	Some(parts.join("/"))
}

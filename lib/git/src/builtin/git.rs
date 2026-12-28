//! The open repository: finding it, its objects, and who and when a commit
//! is made by.

use std::{
	cell::RefCell,
	collections::BTreeMap,
	ops::Deref,
	path::{Path, PathBuf},
	rc::Rc,
};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	objs::Kind,
	prelude::ObjectIdExt as _,
};
use stencil_hash::HashMap;

use super::{
	Cx, Die, OrDie as _, Res,
	args::{Arg, Args},
	config::{self, Config},
	fatal, format, out,
};

/// An object id.
pub type Id = gix::ObjectId;

/// The mode of a directory in a tree.
pub const DIR: u32 = 0o040_000;
/// The mode of an executable file.
pub const EXEC: u32 = 0o100_755;
/// The mode of a file.
pub const FILE: u32 = 0o100_644;
/// The mode of a symlink.
pub const LINK: u32 = 0o120_000;
/// The mode of a submodule's commit.
pub const MODULE: u32 = 0o160_000;

/// A file in a tree: its mode and content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Node {
	pub mode: u32,
	pub id:   Id,
}

/// Every file of a tree by its whole path.
pub type Tree = BTreeMap<BString, Node>;

/// Where a repository is.
#[derive(Clone, Debug)]
pub struct Found {
	/// This worktree's git directory.
	pub dir:    PathBuf,
	/// The directory every worktree shares.
	pub common: PathBuf,
	/// The worktree; `None` in a bare repository or inside `.git`.
	pub root:   Option<PathBuf>,
}

/// A name, an address and a time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sig {
	pub name:  BString,
	pub email: BString,
	/// Seconds since the epoch.
	pub time:  i64,
	/// The zone, as written: `+0200` is 200.
	pub zone:  i32,
}

impl Sig {
	/// Reads `Name <email> seconds zone`.
	pub fn parse(line: &[u8]) -> Self {
		let open = line.find_byte(b'<').unwrap_or(line.len());
		let close = line.rfind_byte(b'>').unwrap_or(line.len());
		let mut rest = line
			.get(close + 1..)
			.unwrap_or_default()
			.to_str_lossy()
			.into_owned();
		rest = rest.trim().to_owned();
		let (time, zone) = rest.split_once(' ').unwrap_or((&rest, "0"));
		Self {
			name:  line[..open].trim().into(),
			email: line.get(open + 1..close).unwrap_or_default().trim().into(),
			time:  time.parse().unwrap_or(0),
			zone:  zone.parse().unwrap_or(0),
		}
	}

	/// The zone in seconds east of UTC.
	pub const fn offset(&self) -> i32 {
		(self.zone / 100 * 60 + self.zone % 100) * 60
	}
}

impl std::fmt::Display for Sig {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let sign = if self.zone < 0 { '-' } else { '+' };
		write!(f, "{} <{}> {} {sign}{:04}", self.name, self.email, self.time, self.zone.abs())
	}
}

/// A commit.
#[derive(Clone, Debug)]
pub struct Commit {
	pub id:        Id,
	pub tree:      Id,
	pub parents:   Vec<Id>,
	pub author:    Sig,
	pub committer: Sig,
	pub message:   BString,
}

impl Commit {
	/// The first paragraph on one line.
	pub fn subject(&self) -> BString {
		format::subject(self.message.as_bstr())
	}
}

/// An annotated tag.
#[derive(Clone, Debug)]
pub struct TagObject {
	pub target:  Id,
	pub kind:    BString,
	pub name:    BString,
	pub tagger:  Option<Sig>,
	pub message: BString,
}

/// A command's repository.
pub(crate) struct Git<'a> {
	cx:         &'a Cx<'a>,
	/// The object and ref store.
	pub repo:   gix::Repository,
	/// This worktree's git directory.
	pub dir:    PathBuf,
	/// The shared one.
	pub common: PathBuf,
	root:       Option<PathBuf>,
	/// The command's directory below the root: empty, or ending in `/`.
	pub prefix: String,
	/// The configuration in effect.
	pub config: Config,
	commits:    RefCell<HashMap<Id, Rc<Commit>>>,
}

impl<'a> Deref for Git<'a> {
	type Target = Cx<'a>;

	fn deref(&self) -> &Self::Target {
		self.cx
	}
}

/// Whether `dir` is a git directory.
fn is_git_dir(dir: &Path) -> bool {
	dir.join("HEAD").symlink_metadata().is_ok()
		&& (dir.join("commondir").is_file()
			|| dir.join("objects").is_dir() && dir.join("refs").is_dir())
}

/// The git directory a `.git` file names.
fn gitfile(file: &Path) -> Res<PathBuf> {
	let text = std::fs::read_to_string(file).die()?;
	let to = text
		.trim_end()
		.strip_prefix("gitdir: ")
		.ok_or_else(|| fatal(format_args!("invalid gitfile format: {}", file.display())))?;
	let dir = file.parent().unwrap_or(Path::new("")).join(to);
	if is_git_dir(&dir) {
		Ok(dir.canonicalize().unwrap_or(dir))
	} else {
		Err(fatal(format_args!("not a git repository: {}", dir.display())))
	}
}

/// The repository at `path` itself: a worktree, a git directory or a bare
/// repository (what a remote's URL names).
pub fn at(path: &Path) -> Option<PathBuf> {
	let nested = path.join(".git");
	if is_git_dir(&nested) {
		return Some(nested);
	}
	if nested.is_file() {
		return gitfile(&nested).ok();
	}
	is_git_dir(path).then(|| path.to_path_buf())
}

impl<'a> Git<'a> {
	/// The repository holding the command's directory.
	pub fn find(cx: &Cx<'_>) -> Res<Found> {
		let cwd = cx.cwd.canonicalize().map_err(|error| {
			fatal(format_args!("Unable to read current working directory: {error}"))
		})?;
		for at in cwd.ancestors() {
			let nested = at.join(".git");
			let (dir, root) = if is_git_dir(&nested) {
				(nested, Some(at.to_path_buf()))
			} else if nested.is_file() {
				(gitfile(&nested)?, Some(at.to_path_buf()))
			} else if is_git_dir(at) {
				(at.to_path_buf(), None)
			} else {
				continue;
			};
			let common = match std::fs::read_to_string(dir.join("commondir")) {
				Ok(to) => {
					let common = dir.join(to.trim_end());
					common.canonicalize().unwrap_or(common)
				},
				Err(_) => dir.clone(),
			};
			return Ok(Found { dir, common, root });
		}
		Err(fatal("not a git repository (or any of the parent directories): .git"))
	}

	/// Opens the repository holding the command's directory.
	pub fn open(cx: &'a Cx<'a>) -> Res<Self> {
		Self::open_at(cx, Self::find(cx)?)
	}

	/// Opens `found`.
	pub fn open_at(cx: &'a Cx<'a>, found: Found) -> Res<Self> {
		let config = Config::load(cx, Some(&found.common))?;
		understood(&config)?;
		let overrides = config
			.beyond_local()
			.into_iter()
			.filter(|set| set.starts_with("core."))
			.map(|set| match set.split_once("=~/") {
				Some((key, rest)) => format!("{key}={}", cx.path(&format!("~/{rest}")).display()),
				None => set,
			});
		let mut repo = gix::open::Options::isolated()
			.with(gix::sec::Trust::Full)
			.open_path_as_is(true)
			.config_overrides(overrides)
			.open(&found.dir)
			.die()?
			.to_thread_local();
		// A filter is a program.
		let mut snapshot = repo.config_snapshot_mut();
		let drivers: Vec<_> = snapshot
			.sections_and_ids_by_name("filter")
			.into_iter()
			.flatten()
			.map(|(_, id)| id)
			.collect();
		if drivers.is_empty() {
			snapshot.forget();
		} else {
			for id in drivers {
				snapshot.remove_section_by_id(id);
			}
			snapshot.commit().die()?;
		}
		repo.object_cache_size_if_unset(4 << 20);
		let root = found.root.filter(|_| !config.bool("core.bare", false));
		let cwd = cx.cwd.canonicalize().unwrap_or_else(|_| cx.cwd.clone());
		let mut prefix = root
			.as_ref()
			.and_then(|root| cwd.strip_prefix(root).ok())
			.map_or_default(|below| below.to_string_lossy().into_owned());
		if !prefix.is_empty() {
			prefix.push('/');
		}
		Ok(Self {
			cx,
			repo,
			dir: found.dir,
			common: found.common,
			root,
			prefix,
			config,
			commits: RefCell::default(),
		})
	}

	/// The worktree.
	pub fn root(&self) -> Res<&Path> {
		self
			.root
			.as_deref()
			.ok_or_else(|| fatal("this operation must be run in a work tree"))
	}

	/// Whether there is no worktree here.
	pub const fn is_bare(&self) -> bool {
		self.root.is_none()
	}

	/// Whether to color what `key` (`color.<key>`) names, `asked` for with
	/// `--color`.
	pub fn color(&self, asked: Option<bool>, key: &str) -> bool {
		if let Some(asked) = asked {
			return asked;
		}
		match self
			.config
			.get(&format!("color.{key}"))
			.or_else(|| self.config.get("color.ui"))
		{
			Some("always") => true,
			Some(value) if value != "auto" && !config::is_true(value) => false,
			_ => self.terminal(),
		}
	}

	/// Whether a person reads the output: a terminal does, or colors were
	/// asked for on the command line.
	pub fn shown(&self) -> bool {
		self.terminal()
			|| self
				.set
				.iter()
				.any(|(key, value)| key == "color.ui" && value.as_deref() == Some("always"))
	}

	// ── Objects ─────────────────────────────────────────────────────────────

	/// The id written as `hex`.
	pub fn id(&self, hex: &str) -> Option<Id> {
		(hex.len() == self.repo.object_hash().len_in_hex())
			.then(|| Id::from_hex(hex.as_bytes()).ok())
			.flatten()
	}

	/// The id of nothing.
	pub fn null(&self) -> Id {
		self.repo.object_hash().null()
	}

	/// The empty tree.
	pub fn empty_tree(&self) -> Id {
		Id::empty_tree(self.repo.object_hash())
	}

	/// Whether the object is here.
	pub fn has(&self, id: Id) -> bool {
		self.repo.has_object(id)
	}

	/// The object `id`.
	pub fn object(&self, id: Id) -> Res<(Kind, Vec<u8>)> {
		let mut object = self
			.repo
			.find_object(id)
			.map_err(|_| fatal(format_args!("unable to read {id}")))?;
		Ok((object.kind, std::mem::take(&mut object.data)))
	}

	/// The kind and size of object `id`.
	pub fn header(&self, id: Id) -> Option<(Kind, u64)> {
		if id == self.empty_tree() {
			return Some((Kind::Tree, 0));
		}
		let header = self.repo.find_header(id).ok()?;
		Some((header.kind(), header.size()))
	}

	/// The content of blob `id`.
	pub fn blob(&self, id: Id) -> Res<Vec<u8>> {
		let (kind, data) = self.object(id)?;
		if kind == Kind::Blob {
			Ok(data)
		} else {
			Err(fatal(format_args!("{id} is not a blob")))
		}
	}

	/// Stores an object.
	pub fn write(&self, kind: Kind, data: &[u8]) -> Res<Id> {
		let id = self.hash(kind, data)?;
		if self.has(id) {
			return Ok(id);
		}
		gix::objs::Write::write_buf(&self.repo, kind, data).die()
	}

	/// The id `data` has as an object.
	pub fn hash(&self, kind: Kind, data: &[u8]) -> Res<Id> {
		gix::objs::compute_hash(self.repo.object_hash(), kind, data).die()
	}

	/// The id in its shortest unambiguous form (at least seven digits).
	pub fn short(&self, id: Id) -> String {
		self.short_to(id, None)
	}

	/// [`Self::short`] of at least `len` digits.
	pub fn short_to(&self, id: Id, len: Option<usize>) -> String {
		if self.has(id) {
			let short = id.attach(&self.repo).shorten_or_id().to_string();
			match len {
				None => return short,
				Some(len) if short.len() <= len => {},
				Some(_) => return short,
			}
		}
		id.to_hex_with_len(len.unwrap_or(7).max(4)).to_string()
	}

	/// The commit `id`.
	pub fn commit(&self, id: Id) -> Res<Rc<Commit>> {
		if let Some(commit) = self.commits.borrow().get(&id) {
			return Ok(Rc::clone(commit));
		}
		let (kind, data) = self.object(id)?;
		if kind != Kind::Commit {
			return Err(error_kind(id, kind, "commit"));
		}
		let mut commit = Commit {
			id,
			tree: self.empty_tree(),
			parents: Vec::new(),
			author: Sig::parse(b""),
			committer: Sig::parse(b""),
			message: BString::default(),
		};
		let (headers, message) = split_headers(&data);
		commit.message = message.into();
		for line in headers.lines() {
			let (key, value) = line.split_once_str(" ").unwrap_or((line, b""));
			match key {
				b"tree" => commit.tree = Id::from_hex(value).die()?,
				b"parent" => commit.parents.push(Id::from_hex(value).die()?),
				b"author" => commit.author = Sig::parse(value),
				b"committer" => commit.committer = Sig::parse(value),
				_ => {},
			}
		}
		let commit = Rc::new(commit);
		self.commits.borrow_mut().insert(id, Rc::clone(&commit));
		Ok(commit)
	}

	/// The annotated tag `id`.
	pub fn tag(&self, id: Id) -> Res<TagObject> {
		let (kind, data) = self.object(id)?;
		if kind != Kind::Tag {
			return Err(error_kind(id, kind, "tag"));
		}
		let (headers, message) = split_headers(&data);
		let mut tag = TagObject {
			target:  self.null(),
			kind:    BString::default(),
			name:    BString::default(),
			tagger:  None,
			message: message.into(),
		};
		for line in headers.lines() {
			let (key, value) = line.split_once_str(" ").unwrap_or((line, b""));
			match key {
				b"object" => tag.target = Id::from_hex(value).die()?,
				b"type" => tag.kind = value.into(),
				b"tag" => tag.name = value.into(),
				b"tagger" => tag.tagger = Some(Sig::parse(value)),
				_ => {},
			}
		}
		Ok(tag)
	}

	/// What `id` leads to with tags followed: its kind and id.
	pub fn peel(&self, mut id: Id) -> Res<(Kind, Id)> {
		loop {
			match self.header(id) {
				Some((Kind::Tag, _)) => id = self.tag(id)?.target,
				Some((kind, _)) => return Ok((kind, id)),
				None => return Err(fatal(format_args!("bad object {id}"))),
			}
		}
	}

	/// Stores a commit.
	pub fn write_commit(
		&self,
		tree: Id,
		parents: &[Id],
		author: &Sig,
		committer: &Sig,
		message: &[u8],
	) -> Res<Id> {
		use std::fmt::Write as _;
		let mut head = format!("tree {tree}\n");
		for parent in parents {
			let _ = writeln!(head, "parent {parent}");
		}
		let _ = write!(head, "author {author}\ncommitter {committer}\n\n");
		let mut data = head.into_bytes();
		data.extend_from_slice(message);
		self.write(Kind::Commit, &data)
	}

	/// The entries of tree `id`: name, mode and id, in tree order.
	pub fn entries(&self, id: Id) -> Res<Vec<(BString, Node)>> {
		let (kind, data) = self.object(id)?;
		if kind != Kind::Tree {
			return Err(error_kind(id, kind, "tree"));
		}
		let bad = || fatal(format_args!("corrupt tree {id}"));
		let len = self.repo.object_hash().len_in_bytes();
		let mut rest = data.as_slice();
		let mut entries = Vec::new();
		while !rest.is_empty() {
			let nul = rest.find_byte(0).ok_or_else(bad)?;
			let (mode, name) = rest[..nul].split_once_str(" ").ok_or_else(bad)?;
			let mode = u32::from_str_radix(mode.to_str().map_err(|_| bad())?, 8).map_err(|_| bad())?;
			let id = rest.get(nul + 1..=nul + len).ok_or_else(bad)?;
			let id = Id::try_from(id).map_err(|_| bad())?;
			entries.push((name.into(), Node { mode, id }));
			rest = &rest[nul + 1 + len..];
		}
		Ok(entries)
	}

	/// Every file below tree `id`.
	pub fn tree(&self, id: Id) -> Res<Tree> {
		let mut files = Tree::new();
		self.tree_into(id, &BString::default(), &mut files)?;
		Ok(files)
	}

	fn tree_into(&self, id: Id, below: &BString, files: &mut Tree) -> Res {
		for (name, node) in self.entries(id)? {
			let mut path = below.clone();
			path.extend_from_slice(&name);
			if node.mode == DIR {
				path.push(b'/');
				self.tree_into(node.id, &path, files)?;
			} else {
				files.insert(path, node);
			}
		}
		Ok(())
	}

	/// The files that differ between two trees (`None`: an empty one),
	/// looking only into directories that differ.
	pub fn changed(&self, old: Option<Id>, new: Option<Id>) -> Res<(Tree, Tree)> {
		let (mut gone, mut came) = (Tree::new(), Tree::new());
		self.changed_below(old, new, &BString::default(), &mut gone, &mut came)?;
		Ok((gone, came))
	}

	fn changed_below(
		&self,
		old: Option<Id>,
		new: Option<Id>,
		below: &BString,
		gone: &mut Tree,
		came: &mut Tree,
	) -> Res {
		if old == new {
			return Ok(());
		}
		let entries = |id: Option<Id>| -> Res<BTreeMap<BString, Node>> {
			id.map_or_else(|| Ok(BTreeMap::new()), |id| Ok(self.entries(id)?.into_iter().collect()))
		};
		let (old, new) = (entries(old)?, entries(new)?);
		let mut names: Vec<&BString> = old.keys().chain(new.keys()).collect();
		names.sort_unstable();
		names.dedup();
		for name in names {
			let (a, b) = (old.get(name), new.get(name));
			if a == b {
				continue;
			}
			let mut path = below.clone();
			path.extend_from_slice(name);
			let dir = |node: Option<&Node>| node.filter(|node| node.mode == DIR).map(|node| node.id);
			let file = |node: Option<&Node>| node.filter(|node| node.mode != DIR).copied();
			if let Some(node) = file(a) {
				gone.insert(path.clone(), node);
			}
			if let Some(node) = file(b) {
				came.insert(path.clone(), node);
			}
			if dir(a).is_some() || dir(b).is_some() {
				path.push(b'/');
				self.changed_below(dir(a), dir(b), &path, gone, came)?;
			}
		}
		Ok(())
	}

	/// Stores the tree holding `files`.
	pub fn write_tree<'t>(&self, files: impl IntoIterator<Item = (&'t BStr, Node)>) -> Res<Id> {
		let files: Vec<(&BStr, Node)> = files.into_iter().collect();
		self.write_level(&files, 0)
	}

	/// Stores the directory whose files, `files`, share their first `skip`
	/// bytes.
	fn write_level(&self, files: &[(&BStr, Node)], skip: usize) -> Res<Id> {
		use std::io::Write as _;
		// Sort key (a directory sorts with its slash), name and node.
		let mut level: Vec<(Vec<u8>, &[u8], Node)> = Vec::new();
		let mut at = 0;
		while at < files.len() {
			let (path, node) = files[at];
			let rest = &path[skip..];
			let Some(slash) = rest.find_byte(b'/') else {
				level.push((rest.to_vec(), rest, node));
				at += 1;
				continue;
			};
			let dir = &path[..=skip + slash];
			let end = at
				+ files[at..]
					.iter()
					.take_while(|(path, _)| path.starts_with(dir))
					.count();
			let id = self.write_level(&files[at..end], dir.len())?;
			level.push((rest[..=slash].to_vec(), &rest[..slash], Node { mode: DIR, id }));
			at = end;
		}
		level.sort_unstable_by(|a, b| a.0.cmp(&b.0));
		let mut data = Vec::new();
		for (_, name, node) in level {
			let _ = write!(data, "{:o} ", node.mode);
			data.extend_from_slice(name);
			data.push(0);
			data.extend_from_slice(node.id.as_bytes());
		}
		self.write(Kind::Tree, &data)
	}

	// ── Who and when ────────────────────────────────────────────────────────

	/// Who commits, now.
	pub fn committer(&self) -> Res<Sig> {
		self.identity("COMMITTER", "committer", None)
	}

	/// Who wrote the change, at `date` where given.
	pub fn author(&self, date: Option<&str>) -> Res<Sig> {
		self.identity("AUTHOR", "author", date)
	}

	fn identity(&self, var: &str, key: &str, date: Option<&str>) -> Res<Sig> {
		let ask = |env: &str, name: &str| {
			self
				.var(&format!("GIT_{var}_{env}"))
				.or_else(|| self.config.get(&format!("{key}.{name}")))
				.or_else(|| self.config.get(&format!("user.{name}")))
				.or_else(|| self.var("EMAIL").filter(|_| name == "email"))
		};
		let (Some(name), Some(email)) = (ask("NAME", "name"), ask("EMAIL", "email")) else {
			let whose = if var == "AUTHOR" {
				"Author"
			} else {
				"Committer"
			};
			return Err(Die {
				code: 128,
				text: format!(
					"{whose} identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n  git \
					 config --global user.email \"you@example.com\"\n  git config --global user.name \
					 \"Your Name\"\n\nto set your account's default identity.\nOmit --global to set \
					 the identity only in this repository.\n\nfatal: unable to auto-detect email \
					 address\n"
				),
			});
		};
		let clean = |text: &str| -> BString {
			text
				.trim_matches(|c: char| c.is_ascii_control() || ".,:;<>\"\\' ".contains(c))
				.replace(['\n', '<', '>'], "")
				.into()
		};
		let name = clean(name);
		if name.is_empty() {
			return Err(fatal(format_args!("empty ident name (for <{email}>) not allowed")));
		}
		let env = format!("GIT_{var}_DATE");
		let (time, zone) = match date.or_else(|| self.var(&env)) {
			Some(date) => format::parse_date(date)
				.ok_or_else(|| fatal(format_args!("invalid date format: {date}")))?,
			None => format::now(),
		};
		Ok(Sig { name, email: clean(email), time, zone })
	}
}

fn error_kind(id: Id, kind: Kind, wanted: &str) -> Die {
	Die {
		code: 128,
		text: format!("error: object {id} is a {kind}, not a {wanted}\nfatal: bad object {id}\n"),
	}
}

/// The header lines and the message of a commit or tag.
fn split_headers(data: &[u8]) -> (&[u8], &[u8]) {
	data.split_once_str("\n\n").unwrap_or((data, b""))
}

/// Refuses a repository in a format this git does not read.
fn understood(config: &Config) -> Res {
	let version: i64 = config
		.get("core.repositoryformatversion")
		.and_then(|value| value.trim().parse().ok())
		.unwrap_or(0);
	if version > 1 {
		return Err(fatal(format_args!("Expected git repo version <= 1, found {version}")));
	}
	if config
		.get("extensions.refstorage")
		.is_some_and(|name| name != "files")
	{
		return Err(fatal("this git reads no reftable repositories"));
	}
	if version == 1 {
		let unknown: Vec<String> = config
			.below("extensions.")
			.filter(|name| {
				!matches!(
					*name,
					"noop"
						| "preciousobjects"
						| "partialclone"
						| "worktreeconfig"
						| "objectformat"
						| "refstorage"
						| "relativeworktrees"
				)
			})
			.map(|name| format!("\t{name}\n"))
			.collect();
		if !unknown.is_empty() {
			return Err(Die {
				code: 128,
				text: format!(
					"fatal: unknown repository extension{} found:\n{}",
					if unknown.len() == 1 { "" } else { "s" },
					unknown.concat()
				),
			});
		}
	}
	Ok(())
}

/// `git init`.
pub fn init(cx: &Cx<'_>, args: &mut Args<'_>) -> Res {
	let config = Config::global(cx)?;
	let mut branch = config
		.get("init.defaultbranch")
		.unwrap_or("main")
		.to_owned();
	let (mut named, mut bare, mut silent, mut hash) = (false, false, false, "sha1");
	let mut dir = None;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('b') | Arg::Long("initial-branch") => {
				args.value()?.clone_into(&mut branch);
				named = true;
			},
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("bare") => bare = true,
			Arg::Long("object-format") => hash = args.value()?,
			Arg::Long("template") => drop(args.attached()),
			Arg::Long("separate-git-dir" | "shared" | "ref-format") => {
				return Err(args.refused("not supported by this git"));
			},
			Arg::Dashes => {},
			Arg::Value(path) if dir.is_none() => dir = Some(path),
			_ => return Err(args.unknown()),
		}
	}
	let dir = dir.map_or_else(|| cx.cwd.clone(), |dir| cx.path(dir));
	std::fs::create_dir_all(&dir)
		.map_err(|error| fatal(format_args!("cannot mkdir {}: {error}", dir.display())))?;
	let dir = dir.canonicalize().die()?;
	let (at, again) = create(&dir, &branch, bare, hash)?;
	if again && named {
		super::err!(cx, "warning: re-init: ignored --initial-branch={branch}\n");
	}
	if !silent {
		let what = if again {
			"Reinitialized existing"
		} else {
			"Initialized empty"
		};
		out!(cx, "{what} Git repository in {}/\n", at.display());
	}
	Ok(())
}

/// Makes a repository in `dir` on `branch`: its git directory, and whether
/// it was there already.
pub fn create(dir: &Path, branch: &str, bare: bool, hash: &str) -> Res<(PathBuf, bool)> {
	if !super::refs::valid(&format!("refs/heads/{branch}")) || branch.starts_with('-') {
		return Err(fatal(format_args!("invalid initial branch name: '{branch}'")));
	}
	if !matches!(hash, "sha1" | "sha256") {
		return Err(fatal(format_args!("unknown hash algorithm '{hash}'")));
	}
	let at = if bare {
		dir.to_path_buf()
	} else {
		dir.join(".git")
	};
	if is_git_dir(&at) {
		return Ok((at, true));
	}
	for below in ["objects/info", "objects/pack", "refs/heads", "refs/tags", "info"] {
		std::fs::create_dir_all(at.join(below)).die()?;
	}
	let version = u8::from(hash == "sha256");
	let mut text = format!(
		"[core]\n\trepositoryformatversion = {version}\n\tfilemode = {}\n\tbare = {bare}\n",
		cfg!(unix)
	);
	if !bare {
		text.push_str("\tlogallrefupdates = true\n");
	}
	if version == 1 {
		text.push_str("[extensions]\n\tobjectformat = sha256\n");
	}
	for (name, text) in [
		("config", text.as_str()),
		("description", "Unnamed repository; edit this file 'description' to name the repository.\n"),
		(
			"info/exclude",
			"# git ls-files --others --exclude-from=.git/info/exclude\n# Lines that start with '#' \
			 are comments.\n",
		),
		// Last: a directory without it is no repository.
		("HEAD", &format!("ref: refs/heads/{branch}\n")),
	] {
		std::fs::write(at.join(name), text).die()?;
	}
	Ok((at, false))
}

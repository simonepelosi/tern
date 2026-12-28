//! References: reading, moving and logging them, a branch's upstream, and
//! the commands over them.

use std::{fmt::Write as _, io::Write as _};

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	refs::{
		FullName, Target,
		transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog},
	},
};

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	fatal,
	format::{self, DateMode},
	git::{Git, Id, Sig},
	out, quiet,
};

/// What `HEAD` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Head {
	/// A branch, by full name; no id before its first commit.
	Branch { name: String, id: Option<Id> },
	/// A commit.
	Detached(Id),
}

impl Head {
	/// The commit checked out.
	pub const fn id(&self) -> Option<Id> {
		match self {
			Self::Branch { id, .. } => *id,
			Self::Detached(id) => Some(*id),
		}
	}

	/// The branch checked out, by short name.
	pub fn branch(&self) -> Option<&str> {
		match self {
			Self::Branch { name, .. } => Some(name.strip_prefix("refs/heads/").unwrap_or(name)),
			Self::Detached(_) => None,
		}
	}
}

/// A reference.
#[derive(Clone, Debug)]
pub struct Ref {
	/// Its full name.
	pub name:   String,
	/// The object it leads to (tags not followed).
	pub id:     Id,
	/// The ref it stands for (`origin/HEAD`).
	pub symref: Option<String>,
}

/// One line of a reflog.
#[derive(Clone, Debug)]
pub struct LogLine {
	pub old:     Id,
	pub new:     Id,
	pub who:     Sig,
	pub message: String,
}

/// What a branch follows.
#[derive(Clone, Debug)]
pub struct Upstream {
	/// The remote (`.`: this repository).
	pub remote: String,
	/// The branch there, by full name.
	pub merge:  String,
	/// The ref here that follows it, by full name.
	pub track:  String,
}

/// Whether git accepts `name` as a ref's full name.
pub fn valid(name: &str) -> bool {
	!name.is_empty()
		&& name.contains('/')
		&& !name.ends_with(['.', '/'])
		&& !name.contains("..")
		&& !name.contains("@{")
		&& name.split('/').all(|part| {
			!part.is_empty()
				&& !part.starts_with('.')
				&& !std::path::Path::new(part)
					.extension()
					.is_some_and(|ext| ext == "lock")
		})
		&& !name
			.bytes()
			.any(|b| b <= b' ' || b == 0x7f || b"~^:?*[\\".contains(&b))
}

/// The short form of a full ref name (`main`, `origin/main`, `v1`).
pub fn short(name: &str) -> &str {
	["refs/heads/", "refs/tags/", "refs/remotes/", "refs/"]
		.iter()
		.find_map(|kind| name.strip_prefix(kind))
		.unwrap_or(name)
}

impl Git<'_> {
	/// What `HEAD` names.
	pub fn head(&self) -> Res<Head> {
		let head = self.repo.head().die()?;
		Ok(match head.kind {
			gix::head::Kind::Symbolic(r) => {
				let name = r.name.as_bstr().to_string();
				let id = self.lookup(&name)?;
				Head::Branch { name, id }
			},
			gix::head::Kind::Unborn(name) => {
				Head::Branch { name: name.as_bstr().to_string(), id: None }
			},
			gix::head::Kind::Detached { target, .. } => Head::Detached(target),
		})
	}

	/// The commit checked out.
	///
	/// # Errors
	/// Before the first commit.
	pub fn head_id(&self) -> Res<Id> {
		self.head()?.id().ok_or_else(|| {
			fatal(
				"ambiguous argument 'HEAD': unknown revision or path not in the working tree.\nUse \
				 '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- \
				 [<file>...]'",
			)
		})
	}

	/// Every ref whose full name starts with `prefix`, by name; broken ones
	/// are left out.
	pub fn refs(&self, prefix: &str) -> Res<Vec<Ref>> {
		let mut found = Vec::new();
		for r in self.repo.references().die()?.all().die()? {
			let Ok(r) = r else {
				continue;
			};
			let name = r.name().as_bstr().to_string();
			if !name.starts_with(prefix) || !name.starts_with("refs/") {
				continue;
			}
			let symref = match r.target() {
				gix::refs::TargetRef::Symbolic(to) => Some(to.as_bstr().to_string()),
				gix::refs::TargetRef::Object(_) => None,
			};
			let id = match r.try_id() {
				Some(id) => id.detach(),
				None => match self.lookup(symref.as_deref().unwrap_or_default())? {
					Some(id) => id,
					None => continue,
				},
			};
			found.push(Ref { name, id, symref });
		}
		found.sort_unstable_by(|a, b| a.name.cmp(&b.name));
		Ok(found)
	}

	/// What the ref with full name `name` leads to (tags not followed).
	pub fn lookup(&self, name: &str) -> Res<Option<Id>> {
		if name != "HEAD" && !valid(name) {
			return Ok(None);
		}
		let Some(mut r) = self.repo.try_find_reference(name).die()? else {
			return Ok(None);
		};
		for _ in 0..5 {
			if let Some(id) = r.try_id() {
				return Ok(Some(id.detach()));
			}
			match r.follow() {
				Some(Ok(next)) => r = next,
				_ => return Ok(None),
			}
		}
		Ok(None)
	}

	/// The branch, remote branch or tag `name` names, by full name.
	pub fn full_name(&self, name: &str) -> Res<Option<String>> {
		if name == "HEAD" || name == "@" {
			return Ok(Some(String::from("HEAD")));
		}
		for form in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
			let full = format!("{form}{name}");
			if (full.starts_with("refs/") || full.ends_with("_HEAD")) && self.lookup(&full)?.is_some()
			{
				return Ok(Some(full));
			}
		}
		let head = format!("refs/remotes/{name}/HEAD");
		Ok(self.lookup(&head)?.map(|_| head))
	}

	/// The shortest name that means only `name`.
	pub fn shorten<'n>(&self, name: &'n str) -> Res<&'n str> {
		let brief = short(name);
		for kind in ["refs/tags/", "refs/heads/", "refs/remotes/"] {
			if !name.starts_with(kind) && self.lookup(&format!("{kind}{brief}"))?.is_some() {
				return Ok(name.strip_prefix("refs/").unwrap_or(name));
			}
			if name.starts_with(kind) {
				break;
			}
		}
		Ok(brief)
	}

	/// Moves ref `name` to `new`, noting `why` in its log. `old`: what it
	/// must lead to until then (`Some(None)`: it must not exist).
	pub fn update(&self, name: &str, new: Id, old: Option<Option<Id>>, why: &str) -> Res {
		if old == Some(None) && name != "HEAD" {
			self.free(name)?;
		}
		let expected = match old {
			None => PreviousValue::Any,
			Some(None) => PreviousValue::MustNotExist,
			Some(Some(old)) => PreviousValue::MustExistAndMatch(Target::Object(old)),
		};
		self.edit(vec![RefEdit {
			change: Change::Update {
				log: LogChange {
					mode:                RefLog::AndReference,
					force_create_reflog: name == "refs/stash",
					message:             why.lines().next().unwrap_or_default().into(),
				},
				expected,
				new: Target::Object(new),
			},
			name:   full(name)?,
			deref:  name == "HEAD",
		}])
	}

	/// Moves the branch checked out (or a detached `HEAD`) to `new`.
	pub fn advance(&self, new: Id, why: &str) -> Res {
		let old = self.head()?.id();
		self.update("HEAD", new, old.map(Some), why)
	}

	/// Refuses a new ref whose name another ref takes a part of.
	fn free(&self, name: &str) -> Res {
		let below = format!("{name}/");
		let clash = self
			.refs("refs/")?
			.into_iter()
			.find(|r| r.name.starts_with(&below) || name.starts_with(&format!("{}/", r.name)));
		match clash {
			Some(r) => Err(fatal(format_args!(
				"cannot lock ref '{name}': '{}' exists; cannot create '{name}'",
				r.name
			))),
			None => Ok(()),
		}
	}

	/// Applies `edits` together or not at all.
	pub fn edit(&self, edits: Vec<RefEdit>) -> Res {
		let who = self.log_sig();
		let time =
			format!("{} {}{:04}", who.time, if who.zone < 0 { '-' } else { '+' }, who.zone.abs());
		self
			.repo
			.edit_references_as(
				edits,
				Some(gix::actor::SignatureRef {
					name:  who.name.as_bstr(),
					email: who.email.as_bstr(),
					time:  &time,
				}),
			)
			.die()?;
		Ok(())
	}

	/// Who moves refs: the committer, or nobody in particular.
	fn log_sig(&self) -> Sig {
		self.committer().unwrap_or_else(|_| {
			let (time, zone) = format::now();
			Sig { name: "unknown".into(), email: "unknown@localhost".into(), time, zone }
		})
	}

	/// Deletes ref `name` and its log.
	pub fn delete(&self, name: &str) -> Res {
		self.edit(vec![RefEdit {
			change: Change::Delete { expected: PreviousValue::Any, log: RefLog::AndReference },
			name:   full(name)?,
			deref:  false,
		}])
	}

	/// Puts `HEAD` on branch `name` (full), noting `why`.
	pub fn attach(&self, name: &str, why: &str) -> Res {
		let old = self.head()?.id();
		self.symref("HEAD", name)?;
		if let Some(new) = self.lookup(name)? {
			self.note("HEAD", old.unwrap_or_else(|| self.null()), new, why)?;
		}
		Ok(())
	}

	/// Makes `name` stand for ref `to`.
	pub fn symref(&self, name: &str, to: &str) -> Res {
		self.edit(vec![RefEdit {
			change: Change::Update {
				log:      LogChange::default(),
				expected: PreviousValue::Any,
				new:      Target::Symbolic(full(to)?),
			},
			name:   full(name)?,
			deref:  false,
		}])
	}

	/// Puts `HEAD` on commit `id` itself, noting `why`.
	pub fn detach(&self, id: Id, why: &str) -> Res {
		let old = self.head()?;
		self.edit(vec![RefEdit {
			change: Change::Update {
				log:      LogChange {
					mode:                RefLog::AndReference,
					force_create_reflog: false,
					message:             why.into(),
				},
				expected: PreviousValue::Any,
				new:      Target::Object(id),
			},
			name:   full("HEAD")?,
			deref:  false,
		}])?;
		if let Head::Branch { id: Some(from), .. } = old {
			// Written from nowhere, as `HEAD` held no id before.
			let mut lines = self.log_of("HEAD")?;
			if let Some(last) = lines.first_mut() {
				last.old = from;
				self.write_log("HEAD", &lines)?;
			}
		}
		Ok(())
	}

	/// Adds a line to the log of `name`.
	pub fn note(&self, name: &str, old: Id, new: Id, why: &str) -> Res {
		if self.is_bare() || !self.config.bool("core.logallrefupdates", true) {
			return Ok(());
		}
		let path = self.log_path(name);
		if let Some(dir) = path.parent() {
			std::fs::create_dir_all(dir).die()?;
		}
		let why = why.lines().next().unwrap_or_default();
		std::fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(path)
			.and_then(|mut file| {
				file.write_all(format!("{old} {new} {}\t{why}\n", self.log_sig()).as_bytes())
			})
			.die()
	}

	fn log_path(&self, name: &str) -> std::path::PathBuf {
		let dir = if name.starts_with("refs/") {
			&self.common
		} else {
			&self.dir
		};
		dir.join("logs").join(name)
	}

	/// The log of `name`, newest first; empty without one.
	pub fn log_of(&self, name: &str) -> Res<Vec<LogLine>> {
		let text = match std::fs::read(self.log_path(name)) {
			Ok(text) => text,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
			Err(error) => return Err(fatal(error)),
		};
		let mut lines: Vec<LogLine> = text
			.lines()
			.filter_map(|line| {
				let (head, message) = line.split_once_str("\t").unwrap_or((line, b""));
				let mut parts = head.splitn(3, |&b| b == b' ');
				Some(LogLine {
					old:     Id::from_hex(parts.next()?).ok()?,
					new:     Id::from_hex(parts.next()?).ok()?,
					who:     Sig::parse(parts.next()?),
					message: message.to_str_lossy().into_owned(),
				})
			})
			.collect();
		lines.reverse();
		Ok(lines)
	}

	/// Replaces the log of `name` by `lines`, newest first.
	pub fn write_log(&self, name: &str, lines: &[LogLine]) -> Res {
		let text: String = lines
			.iter()
			.rev()
			.map(|line| format!("{} {} {}\t{}\n", line.old, line.new, line.who, line.message))
			.collect();
		let mut lock = gix::lock::File::acquire_to_update_resource(
			self.log_path(name),
			gix::lock::acquire::Fail::Immediately,
			None,
			0,
		)
		.die()?;
		lock.write_all(text.as_bytes()).die()?;
		lock.commit().map_err(|error| fatal(error.error))?;
		Ok(())
	}

	/// What branch `name` (short) follows.
	pub fn upstream(&self, name: &str) -> Option<Upstream> {
		let remote = self
			.config
			.get(&format!("branch.{name}.remote"))?
			.to_owned();
		let merge = self.config.get(&format!("branch.{name}.merge"))?.to_owned();
		let track = if remote == "." {
			merge.clone()
		} else {
			self.tracking(&remote, &merge)?
		};
		Some(Upstream { remote, merge, track })
	}

	/// The ref here that follows `name` (full) of `remote`.
	pub fn tracking(&self, remote: &str, name: &str) -> Option<String> {
		let key = format!("remote.{remote}.fetch");
		self.config.all(&key).find_map(|spec| map(spec, name))
	}

	/// How many commits `ours` has that `theirs` lacks, and the reverse.
	pub fn ahead_behind(&self, ours: Id, theirs: Id) -> Res<(usize, usize)> {
		if ours == theirs {
			return Ok((0, 0));
		}
		let (a, b) = (self.ancestors([ours])?, self.ancestors([theirs])?);
		Ok((a.difference(&b).count(), b.difference(&a).count()))
	}

	/// The repository's worktrees: the main one, then the linked ones.
	pub fn worktrees(&self) -> Res<Vec<Worktree>> {
		let main = if self.dir == self.common {
			self.root().ok().map(std::path::Path::to_path_buf)
		} else {
			self.common.parent().map(std::path::Path::to_path_buf)
		};
		let bare = self.config.bool("core.bare", false) || main.is_none();
		let read = |dir: &std::path::Path| -> Head {
			let text = std::fs::read_to_string(dir.join("HEAD")).unwrap_or_default();
			let text = text.trim();
			match text.strip_prefix("ref: ") {
				Some(name) => {
					Head::Branch { name: name.to_owned(), id: self.lookup(name).ok().flatten() }
				},
				None => Head::Detached(Id::from_hex(text.as_bytes()).unwrap_or_else(|_| self.null())),
			}
		};
		let mut trees = vec![Worktree {
			path: main.unwrap_or_else(|| self.common.clone()),
			head: read(&self.common),
			bare,
			locked: None,
			prunable: false,
		}];
		let mut linked: Vec<_> = std::fs::read_dir(self.common.join("worktrees"))
			.into_iter()
			.flatten()
			.filter_map(|dir| Some(dir.ok()?.path()))
			.collect();
		linked.sort_unstable();
		for dir in linked {
			let Ok(to) = std::fs::read_to_string(dir.join("gitdir")) else {
				continue;
			};
			let file = dir.join(to.trim_end());
			trees.push(Worktree {
				path:     file.parent().unwrap_or(&file).to_path_buf(),
				head:     read(&dir),
				bare:     false,
				locked:   std::fs::read_to_string(dir.join("locked")).ok(),
				prunable: !file.exists(),
			});
		}
		Ok(trees)
	}
}

/// One worktree of a repository.
pub struct Worktree {
	pub path:     std::path::PathBuf,
	pub head:     Head,
	pub bare:     bool,
	/// Why it is locked, when it is.
	pub locked:   Option<String>,
	/// Its directory is gone.
	pub prunable: bool,
}

fn full(name: &str) -> Res<FullName> {
	FullName::try_from(name).map_err(|_| fatal(format_args!("'{name}' is not a valid ref name")))
}

/// Where refspec `spec` puts ref `name`, when it takes it.
pub fn map(spec: &str, name: &str) -> Option<String> {
	let (from, to) = spec.trim_start_matches('+').split_once(':')?;
	if to.is_empty() {
		return None;
	}
	match (from.split_once('*'), to.split_once('*')) {
		(Some((head, tail)), Some((to_head, to_tail))) => {
			let part = name.strip_prefix(head)?.strip_suffix(tail)?;
			Some(format!("{to_head}{part}{to_tail}"))
		},
		(None, None) => (from == name).then(|| to.to_owned()),
		_ => None,
	}
}

/// `git check-ref-format`.
pub fn check_ref_format(args: &mut Args<'_>) -> Res {
	let (mut branch, mut one_level) = (false, false);
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("branch") => branch = true,
			Arg::Long("allow-onelevel") => one_level = true,
			Arg::Long("normalize") => {},
			Arg::Value(name) if branch => {
				return if valid(&format!("refs/heads/{name}")) && !name.starts_with('-') {
					Ok(())
				} else {
					Err(fatal(format_args!("'{name}' is not a valid branch name")))
				};
			},
			Arg::Value(name) => {
				let ok = valid(name) || one_level && valid(&format!("refs/{name}"));
				return if ok { Ok(()) } else { Err(quiet(1)) };
			},
			_ => return Err(args.unknown()),
		}
	}
	Err(Die { code: 129, text: String::from("usage: git check-ref-format <refname>\n") })
}

/// `git show-ref`.
pub fn show_ref(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut verify, mut silent, mut head, mut deref) = (false, false, false, false);
	let mut kinds: Vec<&str> = Vec::new();
	let mut hash = None;
	let mut names = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("verify" | "exists") => verify = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("head") => head = true,
			Arg::Long("heads" | "branches") => kinds.push("refs/heads/"),
			Arg::Long("tags") => kinds.push("refs/tags/"),
			Arg::Short('d') | Arg::Long("dereference") => deref = true,
			Arg::Short('s') | Arg::Long("hash") => {
				hash = Some(args.attached().and_then(|n| n.parse().ok()));
			},
			Arg::Value(name) => names.push(name),
			Arg::Dashes => {},
			_ => return Err(args.unknown()),
		}
	}
	let show = |name: &str, id: Id| -> Res {
		if silent {
			return Ok(());
		}
		match hash {
			Some(len) => {
				out!(git, "{}\n", len.map_or_else(|| id.to_string(), |len| git.short_to(id, Some(len))))
			},
			None => out!(git, "{id} {name}\n"),
		}
		if deref && matches!(git.header(id), Some((gix::objs::Kind::Tag, _))) {
			out!(git, "{} {name}^{{}}\n", git.peel(id)?.1);
		}
		Ok(())
	};
	if verify {
		for name in names {
			let id = git
				.lookup(name)?
				.filter(|_| name.starts_with("refs/") || name == "HEAD");
			match id {
				Some(id) => show(name, id)?,
				None if silent => return Err(quiet(1)),
				None => return Err(fatal(format_args!("'{name}' - not a valid ref"))),
			}
		}
		return Ok(());
	}
	let mut found = false;
	if head && let Some(id) = git.head()?.id() {
		show("HEAD", id)?;
		found = true;
	}
	for r in git.refs("refs/")? {
		let kind = kinds.is_empty() || kinds.iter().any(|kind| r.name.starts_with(kind));
		let named = names.is_empty()
			|| names
				.iter()
				.any(|name| r.name == *name || r.name.ends_with(&format!("/{name}")));
		if kind && named {
			show(&r.name, r.id)?;
			found = true;
		}
	}
	if found { Ok(()) } else { Err(quiet(1)) }
}

/// `git symbolic-ref`.
pub fn symbolic_ref(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut silent, mut brief, mut delete) = (false, false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Long("short") => brief = true,
			Arg::Short('d') | Arg::Long("delete") => delete = true,
			Arg::Short('m') => drop(args.value()?),
			Arg::Long("recurse" | "no-recurse") | Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	match values.as_slice() {
		[name] if delete => git.delete(name),
		[name] => {
			let to = git
				.repo
				.try_find_reference(*name)
				.ok()
				.flatten()
				.and_then(|r| match r.target() {
					gix::refs::TargetRef::Symbolic(to) => Some(to.as_bstr().to_string()),
					gix::refs::TargetRef::Object(_) => None,
				});
			match to {
				Some(to) if brief => out!(git, "{}\n", git.shorten(&to)?),
				Some(to) => out!(git, "{to}\n"),
				None if silent => return Err(quiet(1)),
				None => return Err(fatal(format_args!("ref {name} is not a symbolic ref"))),
			}
			Ok(())
		},
		[name, to] => {
			if *name == "HEAD" && !to.starts_with("refs/") {
				return Err(fatal("Refusing to point HEAD outside of refs/"));
			}
			git.symref(name, to)
		},
		_ => Err(Die { code: 129, text: String::from("usage: git symbolic-ref <name> [<ref>]\n") }),
	}
}

/// `git update-ref`.
pub fn update_ref(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut stdin, mut nul, mut delete, mut why) = (false, false, false, "");
	let mut no_deref = false;
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("stdin") => stdin = true,
			Arg::Short('z') => nul = true,
			Arg::Short('d') => delete = true,
			Arg::Short('m') => why = args.value()?,
			Arg::Long("no-deref") => no_deref = true,
			Arg::Long("create-reflog") | Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	// `Some(None)`: it must not exist.
	let old = |text: &str| -> Res<Option<Option<Id>>> {
		if text.is_empty() {
			return Ok(None);
		}
		let id = git.need(text)?;
		Ok(Some((!id.is_null()).then_some(id)))
	};
	let edit = |name: &str, new: Option<Id>, old: Option<Option<Id>>| -> Res<RefEdit> {
		if name != "HEAD" && !valid(name) {
			return Err(fatal(format_args!("invalid ref format: {name}")));
		}
		let expected = match old {
			None => PreviousValue::Any,
			Some(None) => PreviousValue::MustNotExist,
			Some(Some(id)) => PreviousValue::MustExistAndMatch(Target::Object(id)),
		};
		Ok(RefEdit {
			change: match new {
				Some(new) => Change::Update {
					log: LogChange {
						mode:                RefLog::AndReference,
						force_create_reflog: false,
						message:             why.into(),
					},
					expected,
					new: Target::Object(new),
				},
				None => Change::Delete { expected, log: RefLog::AndReference },
			},
			name:   full(name)?,
			deref:  !no_deref && name == "HEAD",
		})
	};
	if !stdin {
		return match values.as_slice() {
			[name] if delete => git.edit(vec![edit(name, None, None)?]),
			[name, was] if delete => git.edit(vec![edit(name, None, old(was)?)?]),
			[name, new] => git.edit(vec![edit(name, Some(git.need(new)?), None)?]),
			[name, new, was] => {
				let (new, was) = (git.need(new)?, old(was)?);
				if let Some(Some(was)) = was
					&& let Some(is) = git.lookup(name)?
					&& is != was
				{
					return Err(fatal(format_args!(
						"update_ref failed for ref '{name}': cannot lock ref '{name}': is at {is} but \
						 expected {was}"
					)));
				}
				git.edit(vec![edit(name, Some(new), was)?])
			},
			_ => Err(Die { code: 129, text: String::from("usage: git update-ref <ref> <new>\n") }),
		};
	}
	let text = git.input.to_str_lossy().into_owned();
	let mut edits = Vec::new();
	let mut change = |verb: &str, name: &str, rest: &mut dyn FnMut() -> Res<String>| -> Res {
		match verb {
			"create" => {
				let new = git.need(&rest()?)?;
				if git.lookup(name)?.is_some() {
					return Err(fatal(format_args!(
						"cannot lock ref '{name}': reference already exists"
					)));
				}
				edits.push(edit(name, Some(new), Some(None))?);
			},
			"update" => {
				let new = git.need(&rest()?)?;
				let was = rest()?;
				edits.push(edit(name, Some(new), old(&was)?)?);
			},
			"delete" => {
				let was = rest()?;
				edits.push(edit(name, None, old(&was)?)?);
			},
			verb => return Err(fatal(format_args!("unknown command: {verb}"))),
		}
		Ok(())
	};
	if nul {
		let mut fields = text.split_terminator('\0');
		while let Some(field) = fields.next() {
			let (verb, name) = field.split_once(' ').unwrap_or((field, ""));
			change(verb, name, &mut || {
				fields
					.next()
					.map(str::to_owned)
					.ok_or_else(|| fatal(format_args!("{verb} {name}: unexpected end of input")))
			})?;
		}
	} else {
		for line in text.lines() {
			let mut words = line.split(' ');
			let verb = words.next().unwrap_or_default();
			let name = words.next().unwrap_or_default();
			change(verb, name, &mut || Ok(words.next().unwrap_or_default().to_owned()))?;
		}
	}
	git.edit(edits)
}

// ── for-each-ref ────────────────────────────────────────────────────────────

/// Which refs a listing shows, in what order.
#[derive(Default)]
pub struct Filter<'a> {
	/// Commits a ref must hold.
	pub contains:  Vec<Id>,
	/// Commits it must not.
	pub lacks:     Vec<Id>,
	/// Commits it must be in.
	pub merged:    Option<Id>,
	pub unmerged:  Option<Id>,
	/// Objects it must be at.
	pub points_at: Vec<Id>,
	pub sort:      Vec<&'a str>,
}

impl Filter<'_> {
	/// Drops the refs that do not pass, and sorts the rest.
	pub fn apply(&self, git: &Git<'_>, refs: &mut Vec<Ref>) -> Res {
		let mut keep = Vec::with_capacity(refs.len());
		let merged = self.merged.map(|id| git.ancestors([id])).transpose()?;
		let unmerged = self.unmerged.map(|id| git.ancestors([id])).transpose()?;
		for r in refs.iter() {
			let (kind, id) = git.peel(r.id)?;
			let commit = kind == gix::objs::Kind::Commit;
			let mut ok = self.points_at.is_empty()
				|| self.points_at.contains(&r.id)
				|| self.points_at.contains(&id);
			ok &= merged
				.as_ref()
				.is_none_or(|set| commit && set.contains(&id));
			ok &= unmerged
				.as_ref()
				.is_none_or(|set| commit && !set.contains(&id));
			if ok && !(self.contains.is_empty() && self.lacks.is_empty()) {
				let holds = if commit {
					git.ancestors([id])?
				} else {
					Default::default()
				};
				ok = (self.contains.is_empty() || self.contains.iter().any(|id| holds.contains(id)))
					&& !self.lacks.iter().any(|id| holds.contains(id));
			}
			keep.push(ok);
		}
		let mut at = 0;
		refs.retain(|_| {
			at += 1;
			keep[at - 1]
		});
		for key in self.sort.iter().rev() {
			let (down, key) = match key.strip_prefix('-') {
				Some(key) => (true, key),
				None => (false, *key),
			};
			let key_of = |r: &Ref| -> Res<(i64, String)> {
				let text = match key {
					"refname" => r.name.clone(),
					"version:refname" | "v:refname" => return Ok((0, version_key(&r.name))),
					"creatordate" | "committerdate" | "authordate" | "taggerdate" => {
						let text = expand(git, r, &format!("%({key}:unix)"), None)?;
						return Ok((text.to_str_lossy().parse().unwrap_or(0), String::new()));
					},
					key => expand(git, r, &format!("%({key})"), None)?.to_string(),
				};
				Ok((0, text))
			};
			let mut keyed = std::mem::take(refs)
				.into_iter()
				.map(|r| Ok((key_of(&r)?, r)))
				.collect::<Res<Vec<_>>>()?;
			keyed.sort_by(|a, b| if down { b.0.cmp(&a.0) } else { a.0.cmp(&b.0) });
			refs.extend(keyed.into_iter().map(|(_, r)| r));
		}
		Ok(())
	}

	/// Reads a listing option shared by `branch`, `tag` and `for-each-ref`;
	/// whether it was one.
	pub fn option<'a>(&mut self, git: &Git<'_>, name: &str, args: &mut Args<'a>) -> Res<bool>
	where
		Self: Sized,
	{
		let commit = |args: &mut Args<'a>| -> Res<Id> {
			// The commit may be left out: `HEAD`.
			let value = args.attached().map_or_else(|| args.value().ok(), Some);
			git.need_commit(value.unwrap_or("HEAD"))
		};
		match name {
			"contains" => self.contains.push(commit(args)?),
			"no-contains" => self.lacks.push(commit(args)?),
			"merged" => self.merged = Some(commit(args)?),
			"no-merged" => self.unmerged = Some(commit(args)?),
			"points-at" => self.points_at.push(git.need(args.value()?)?),
			_ => return Ok(false),
		}
		Ok(true)
	}
}

/// `name` with its numbers padded, so text order is version order.
fn version_key(name: &str) -> String {
	let mut key = String::new();
	let mut digits = String::new();
	for c in name.chars().chain(['\0']) {
		if c.is_ascii_digit() {
			digits.push(c);
			continue;
		}
		if !digits.is_empty() {
			let _ = write!(key, "{digits:0>20}");
			digits.clear();
		}
		key.push(c);
	}
	key
}

/// `git for-each-ref`.
pub fn for_each_ref(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut form = "%(objectname) %(objecttype)\t%(refname)";
	let mut count = usize::MAX;
	let mut filter = Filter::default();
	let mut patterns = Vec::new();
	let mut asked = None;
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("format") => form = args.value()?,
			Arg::Long("count") => count = args.number()?,
			Arg::Long("sort") => filter.sort.push(args.value()?),
			Arg::Long("color") => asked = Some(args.attached().is_none_or(|when| when == "always")),
			Arg::Long(name) => {
				if !filter.option(git, name, args)? {
					return Err(args.unknown());
				}
			},
			Arg::Value(pattern) => patterns.push(pattern),
			Arg::Dashes => {},
			Arg::Short(_) => return Err(args.unknown()),
		}
	}
	let mut refs = git.refs("refs/")?;
	refs.retain(|r| {
		patterns.is_empty()
			|| patterns.iter().any(|pattern| {
				let pattern = pattern.trim_end_matches('/');
				r.name == pattern
					|| r
						.name
						.strip_prefix(pattern)
						.is_some_and(|rest| rest.starts_with('/'))
					|| pattern.contains(['*', '?', '['])
						&& gix::glob::wildmatch(
							BStr::new(pattern),
							BStr::new(&r.name),
							gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
						)
			})
	});
	filter.apply(git, &mut refs)?;
	let color = git.color(asked, "ui");
	for r in refs.iter().take(count) {
		git.put(&expand(git, r, form, Some(color))?);
		git.put(b"\n");
	}
	Ok(())
}

/// `form` filled in for `r`; `color`: whether `%(color:…)` does.
pub fn expand(git: &Git<'_>, r: &Ref, form: &str, color: Option<bool>) -> Res<BString> {
	/// An open `%(if)`.
	struct If {
		/// What `%(if:equals=…)` compares with, and whether it must be equal.
		test:  Option<(String, bool)>,
		/// The text when the condition began, put back at its end.
		outer: BString,
		/// The branch taken, once `%(then)` decided.
		taken: Option<bool>,
		/// What the branch taken said.
		kept:  BString,
	}
	let mut text = BString::default();
	let mut ifs: Vec<If> = Vec::new();
	let mut rest = form;
	while let Some(at) = rest.find('%') {
		text.extend_from_slice(rest[..at].as_bytes());
		rest = &rest[at + 1..];
		if let Some(after) = rest.strip_prefix('%') {
			text.push(b'%');
			rest = after;
			continue;
		}
		let Some((atom, after)) = rest.strip_prefix('(').and_then(|rest| rest.split_once(')')) else {
			match rest
				.get(..2)
				.and_then(|hex| u8::from_str_radix(hex, 16).ok())
			{
				Some(byte) => {
					text.push(byte);
					rest = &rest[2..];
				},
				None => text.push(b'%'),
			}
			continue;
		};
		rest = after;
		let bad =
			|what: &str| fatal(format_args!("format: %({what}) atom used without a %(if) atom"));
		match atom {
			"then" => {
				let open = ifs.last_mut().ok_or_else(|| bad("then"))?;
				let condition = std::mem::take(&mut text);
				let holds = match &open.test {
					Some((value, equal)) => (condition == value.as_str()) == *equal,
					None => !condition.trim().is_empty(),
				};
				open.taken = Some(holds);
			},
			"else" => {
				let open = ifs.last_mut().ok_or_else(|| bad("else"))?;
				let said = std::mem::take(&mut text);
				if open.taken == Some(true) {
					open.kept = said;
				}
				open.taken = open.taken.map(|taken| !taken);
			},
			"end" => {
				let open = ifs.pop().ok_or_else(|| bad("end"))?;
				let said = std::mem::replace(&mut text, open.outer);
				text.extend_from_slice(if open.taken == Some(true) {
					&said
				} else {
					&open.kept
				});
			},
			atom if atom == "if" || atom.starts_with("if:") => {
				let test = atom.strip_prefix("if:").map(|test| {
					test
						.strip_prefix("equals=")
						.map(|value| (value.to_owned(), true))
						.or_else(|| Some((test.strip_prefix("notequals=")?.to_owned(), false)))
						.ok_or_else(|| fatal(format_args!("unrecognized %(if) argument: {test}")))
				});
				ifs.push(If {
					test:  test.transpose()?,
					outer: std::mem::take(&mut text),
					taken: None,
					kept:  BString::default(),
				});
			},
			atom => {
				if let Some(name) = atom.strip_prefix("color:") {
					let code = format::color(name)
						.ok_or_else(|| fatal(format_args!("unrecognized color: %(color:{name})")))?;
					if color == Some(true) {
						text.extend_from_slice(code.as_bytes());
					}
				} else {
					text.extend_from_slice(&atom_value(git, r, atom)?);
				}
			},
		}
	}
	if !ifs.is_empty() {
		return Err(fatal("format: %(end) atom missing"));
	}
	text.extend_from_slice(rest.as_bytes());
	Ok(text)
}

/// What `%(<atom>)` stands for.
fn atom_value(git: &Git<'_>, r: &Ref, atom: &str) -> Res<BString> {
	use gix::objs::Kind;
	let (deref, atom) = match atom.strip_prefix('*') {
		Some(atom) => (true, atom),
		None => (false, atom),
	};
	let (name, option) = atom.split_once(':').unwrap_or((atom, ""));
	let named = |full: &str| -> Res<String> {
		Ok(match option.split_once('=') {
			_ if option.is_empty() => full.to_owned(),
			None if option == "short" => git.shorten(full)?.to_owned(),
			Some(("lstrip" | "strip", n)) => {
				let n: usize = n.parse().unwrap_or(0);
				full
					.splitn(n + 1, '/')
					.nth(n)
					.unwrap_or_default()
					.to_owned()
			},
			_ => return Err(fatal(format_args!("unrecognized %({name}) argument: {option}"))),
		})
	};
	let kind = git.header(r.id).map(|(kind, _)| kind);
	if deref && kind != Some(Kind::Tag) {
		return Ok(BString::default());
	}
	let id = if deref { git.peel(r.id)?.1 } else { r.id };
	let kind = if deref {
		git.header(id).map(|(kind, _)| kind)
	} else {
		kind
	};
	let empty = BString::default();
	match name {
		"refname" => return Ok(named(&r.name)?.into()),
		"symref" => {
			return Ok(match &r.symref {
				Some(to) => named(to)?.into(),
				None => empty,
			});
		},
		"objectname" => {
			return Ok(match option.split_once('=') {
				_ if option.is_empty() => id.to_string(),
				Some(("short", len)) => git.short_to(id, len.parse().ok()),
				_ => git.short(id),
			}
			.into());
		},
		"objecttype" => return Ok(kind.map_or_default(|kind| kind.to_string()).into()),
		"objectsize" => {
			return Ok(git
				.header(id)
				.map_or_default(|(_, size)| size.to_string())
				.into());
		},
		"HEAD" => {
			let current = matches!(git.head()?, Head::Branch { name, .. } if name == r.name);
			return Ok(if current { "*" } else { " " }.into());
		},
		"upstream" | "push" => {
			let Some(up) = r
				.name
				.strip_prefix("refs/heads/")
				.and_then(|branch| git.upstream(branch))
			else {
				return Ok(empty);
			};
			if option.starts_with("track") {
				let bare = option.contains("nobracket");
				let Some(theirs) = git.lookup(&up.track)? else {
					return Ok(if option.starts_with("trackshort") {
						empty
					} else if bare {
						"gone".into()
					} else {
						"[gone]".into()
					});
				};
				let (ahead, behind) = git.ahead_behind(git.peel(r.id)?.1, git.peel(theirs)?.1)?;
				if option.starts_with("trackshort") {
					return Ok(match (ahead, behind) {
						(0, 0) => "=",
						(_, 0) => ">",
						(0, _) => "<",
						_ => "<>",
					}
					.into());
				}
				let mut parts = Vec::new();
				if ahead > 0 {
					parts.push(format!("ahead {ahead}"));
				}
				if behind > 0 {
					parts.push(format!("behind {behind}"));
				}
				let text = parts.join(", ");
				return Ok(if bare || text.is_empty() {
					text
				} else {
					format!("[{text}]")
				}
				.into());
			}
			return Ok(match option {
				"remotename" => up.remote,
				"remoteref" => up.merge,
				_ => named(&up.track)?,
			}
			.into());
		},
		"worktreepath" => {
			for tree in git.worktrees()? {
				if matches!(&tree.head, Head::Branch { name, .. } if *name == r.name) {
					return Ok(tree.path.display().to_string().into());
				}
			}
			return Ok(empty);
		},
		_ => {},
	}
	// The rest reads the object.
	let (message, author, committer, tagger, tree, parents) = match kind {
		Some(Kind::Commit) => {
			let commit = git.commit(id)?;
			(
				commit.message.clone(),
				Some(commit.author.clone()),
				Some(commit.committer.clone()),
				None,
				Some(commit.tree),
				commit.parents.clone(),
			)
		},
		Some(Kind::Tag) => {
			let tag = git.tag(id)?;
			(tag.message, None, None, tag.tagger, None, Vec::new())
		},
		_ => (empty.clone(), None, None, None, None, Vec::new()),
	};
	let who = |sig: Option<Sig>, part: &str| -> Res<BString> {
		let Some(sig) = sig else {
			return Ok(BString::default());
		};
		Ok(match part {
			"" => sig.to_string().into(),
			"name" => sig.name,
			"email" => match option {
				"trim" => sig.email,
				"localpart" => sig
					.email
					.to_string()
					.split('@')
					.next()
					.unwrap_or_default()
					.into(),
				_ => format!("<{}>", sig.email).into(),
			},
			_ => {
				let mode = if option.is_empty() {
					DateMode::Default
				} else {
					DateMode::parse(option)?
				};
				mode.show(&sig).into()
			},
		})
	};
	for (prefix, sig) in [
		("author", &author),
		("committer", &committer),
		("tagger", &tagger),
		(
			"creator",
			if tagger.is_some() {
				&tagger
			} else {
				&committer
			},
		),
	] {
		if let Some(part) = name.strip_prefix(prefix)
			&& matches!(part, "" | "name" | "email" | "date")
		{
			return who(sig.clone(), part);
		}
	}
	Ok(match (name, option) {
		("tree", "") => tree.map_or_default(|id| id.to_string()).into(),
		("parent", "") => parents
			.iter()
			.map(Id::to_string)
			.collect::<Vec<_>>()
			.join(" ")
			.into(),
		("subject", "") | ("contents", "subject") => format::subject(message.as_bstr()),
		("subject", "sanitize") => format::slug(format::subject(message.as_bstr()).as_bstr()).into(),
		("body", "") | ("contents", "body") => format::body(message.as_bstr()).to_owned(),
		("contents", "") => message,
		_ => return Err(fatal(format_args!("unknown field name: {atom}"))),
	})
}

/// Refuses a branch name git does not take.
pub fn branch_name(name: &str) -> Res<String> {
	let full = format!("refs/heads/{name}");
	if valid(&full) && !name.starts_with('-') && name != "HEAD" {
		Ok(full)
	} else {
		Err(fatal(format_args!("'{name}' is not a valid branch name")))
	}
}

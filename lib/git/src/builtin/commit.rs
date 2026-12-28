//! `git commit`.

use gix::bstr::{BString, ByteSlice as _};

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	diff, fatal, files,
	format::{self, DateMode},
	git::{Git, Id, Sig, Tree},
	index::Index,
	merge, out, quiet,
	refs::Head,
	status,
	worktree::{Paths, Work},
};

/// The files git leaves while a commit is prepared by an operation.
const STATE: [&str; 7] = [
	"MERGE_HEAD",
	"MERGE_MSG",
	"MERGE_MODE",
	"SQUASH_MSG",
	"CHERRY_PICK_HEAD",
	"REVERT_HEAD",
	"AUTO_MERGE",
];

/// The refusal to sign.
pub fn unsigned() -> Die {
	Die {
		code: 128,
		text: String::from(
			"error: cannot run gpg: this git starts no programs\nerror: gpg failed to sign the \
			 data\nfatal: failed to write commit object\n",
		),
	}
}

/// Forgets the operation under way.
pub fn forget_state(git: &Git<'_>) -> Res {
	for name in STATE {
		match std::fs::remove_file(git.dir.join(name)) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(fatal(error)),
			_ => {},
		}
	}
	Ok(())
}

/// `text` without blanks at line ends, blank lines at either end and more
/// than one between; `comments`: lines starting with `#` go too.
pub fn cleaned(text: &[u8], comments: bool) -> BString {
	let mut clean: Vec<u8> = Vec::with_capacity(text.len());
	let mut blank = false;
	for line in text.lines() {
		if comments && line.starts_with(b"#") {
			continue;
		}
		let line = line.trim_end();
		if line.is_empty() {
			blank = !clean.is_empty();
			continue;
		}
		if std::mem::take(&mut blank) {
			clean.push(b'\n');
		}
		clean.extend_from_slice(line);
		clean.push(b'\n');
	}
	clean.into()
}

/// What `git commit` was asked.
#[derive(Default)]
struct Request<'a> {
	message:       Option<Vec<u8>>,
	all:           bool,
	amend:         bool,
	only:          bool,
	include:       bool,
	allow_empty:   bool,
	allow_silence: bool,
	signoff:       bool,
	silent:        bool,
	dry:           bool,
	reset_author:  bool,
	author:        Option<&'a str>,
	date:          Option<&'a str>,
	/// The commit whose author and date to take (`-C`).
	like:          Option<Id>,
	/// `--cleanup`: comments go too, or nothing does.
	cleanup:       Option<&'a str>,
}

/// `git commit`.
#[expect(clippy::too_many_lines, reason = "one command, step by step")]
pub fn commit(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut request = Request::default();
	let mut paths: Vec<&str> = Vec::new();
	let mut edits = true;
	let add = |message: &mut Option<Vec<u8>>, text: &[u8]| {
		let message = message.get_or_insert_default();
		if !message.is_empty() {
			message.push(b'\n');
		}
		message.extend_from_slice(text);
		if !text.ends_with(b"\n") {
			message.push(b'\n');
		}
	};
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('m') | Arg::Long("message") => {
				add(&mut request.message, args.value()?.as_bytes());
			},
			Arg::Short('F') | Arg::Long("file") => {
				let name = args.value()?;
				if name == "-" {
					add(&mut request.message, git.input);
				} else {
					let text = std::fs::read(git.path(name)).map_err(|error| {
						fatal(format_args!("could not read log file '{name}': {error}"))
					})?;
					add(&mut request.message, &text);
				}
			},
			Arg::Short('a') | Arg::Long("all") => request.all = true,
			Arg::Long("amend") => request.amend = true,
			Arg::Long("no-edit") => edits = false,
			Arg::Short('o') | Arg::Long("only") => request.only = true,
			Arg::Short('i') | Arg::Long("include") => request.include = true,
			Arg::Long("allow-empty") => request.allow_empty = true,
			Arg::Long("allow-empty-message") => request.allow_silence = true,
			Arg::Short('s') | Arg::Long("signoff") => request.signoff = true,
			Arg::Short('q') | Arg::Long("quiet") => request.silent = true,
			Arg::Long("dry-run") => request.dry = true,
			Arg::Long("reset-author") => request.reset_author = true,
			Arg::Long("author") => request.author = Some(args.value()?),
			Arg::Long("date") => request.date = Some(args.value()?),
			Arg::Short('C') | Arg::Long("reuse-message") => {
				let id = git.need_commit(args.value()?)?;
				request.like = Some(id);
				request.message = Some(git.commit(id)?.message.to_vec());
			},
			Arg::Long(kind @ ("fixup" | "squash")) => {
				let id = git.need_commit(args.value()?)?;
				let subject = git.commit(id)?.subject();
				add(&mut request.message, format!("{kind}! {subject}").as_bytes());
			},
			Arg::Long("cleanup") => request.cleanup = Some(args.value()?),
			Arg::Short('n' | 'v') => {},
			Arg::Long("no-verify" | "no-gpg-sign" | "no-post-rewrite" | "no-status" | "verbose") => {},
			Arg::Short('S') | Arg::Long("gpg-sign") => return Err(unsigned()),
			Arg::Short('e')
			| Arg::Long("edit")
			| Arg::Short('p')
			| Arg::Long("patch" | "interactive") => {
				return Err(args.refused("this git asks nothing; use -m <message>"));
			},
			Arg::Dashes => {},
			Arg::Value(path) => paths.push(path),
			_ => return Err(args.unknown()),
		}
	}
	if git.config.bool("commit.gpgsign", false) {
		return Err(unsigned());
	}
	if request.all && !paths.is_empty() {
		return Err(fatal(format_args!("paths '{} ...' with -a does not make sense", paths[0])));
	}
	let work = Work::new(git)?;
	let head = git.head()?;
	let old = head.id().map(|id| git.commit(id)).transpose()?;
	if request.amend && old.is_none() {
		return Err(fatal("You have nothing yet to amend."));
	}
	let merging = git.dir.join("MERGE_HEAD");
	if request.amend && merging.exists() {
		return Err(fatal("You are in the middle of a merge -- cannot amend."));
	}
	if request.amend && git.dir.join("CHERRY_PICK_HEAD").exists() {
		return Err(fatal("You are in the middle of a cherry-pick -- cannot amend."));
	}
	let mut index = git.lock_index()?;
	let paths = Paths::new(git, &paths)?;
	if request.all {
		files::update_tracked(git, &work, &mut index, &Paths::default())?;
	}
	if !index.unmerged().is_empty() && !(request.include && !paths.is_empty()) {
		for path in index.unmerged() {
			out!(git, "U\t{path}\n");
		}
		return merge::unresolved(git, "Committing");
	}
	// What is committed: the index, or `HEAD` with the paths named (or with
	// nothing, for `--only` alone).
	let mut picked: Option<Index> = None;
	if !paths.is_empty() {
		if merging.exists() && !request.include {
			return Err(fatal("cannot do a partial commit during a merge."));
		}
		let tree = old
			.as_ref()
			.map(|old| git.tree(old.tree))
			.transpose()?
			.unwrap_or_default();
		if let Some(missing) = paths.missing(
			index
				.entries
				.iter()
				.map(|entry| entry.path.as_bstr())
				.chain(tree.keys().map(|path| path.as_bstr())),
		) {
			return Err(Die {
				code: 1,
				text: format!("error: pathspec '{missing}' did not match any file(s) known to git\n"),
			});
		}
		files::update_tracked(git, &work, &mut index, &paths)?;
		if !request.include {
			picked = Some(with_paths(&index, tree, &paths));
		}
	} else if request.only && request.amend {
		let tree = old
			.as_ref()
			.map(|old| git.tree(old.tree))
			.transpose()?
			.unwrap_or_default();
		picked = Some(with_paths(&index, tree, &paths));
	} else if request.only || request.include {
		return Err(fatal("No paths with --include/--only does not make sense."));
	}
	let tree = picked.as_ref().unwrap_or(&index).write_tree(git)?;
	let mut parents: Vec<Id> = if request.amend {
		old.as_ref().map_or_default(|old| old.parents.clone())
	} else {
		head.id().into_iter().collect()
	};
	let mut from = "commit";
	let mut like = request.like;
	if let Ok(text) = std::fs::read_to_string(&merging) {
		for line in text.lines() {
			parents.push(git.need_commit(line)?);
		}
		from = "commit (merge)";
	} else if let Ok(text) = std::fs::read_to_string(git.dir.join("CHERRY_PICK_HEAD")) {
		like = like.or(git.rev(text.trim()));
		from = "commit (cherry-pick)";
	}
	if request.amend {
		from = "commit (amend)";
	} else if parents.is_empty() {
		from = "commit (initial)";
	}
	// Whether anything is committed at all.
	let base = parents
		.first()
		.map(|id| Ok::<_, Die>(git.commit(*id)?.tree))
		.transpose()?
		.unwrap_or_else(|| git.empty_tree());
	let empty = tree == base && parents.len() < 2;
	if request.dry || empty && !request.allow_empty && !(request.amend && parents.is_empty()) {
		if request.amend && !request.dry {
			index.save(git)?;
			out!(
				git,
				"You asked to amend the most recent commit, but doing so would make\nit empty. You \
				 can repeat your command with --allow-empty, or you can\nremove the commit entirely \
				 with \"git reset HEAD^\".\n"
			);
			return Err(quiet(1));
		}
		if !request.dry {
			index.save(git)?;
		}
		drop(index);
		if !request.silent {
			status::long(git, &Paths::default())?;
		}
		return if request.dry && !empty {
			Ok(())
		} else {
			Err(quiet(1))
		};
	}
	let mut message = match request.message {
		Some(message) => message,
		None if request.amend && !edits => old.as_ref().map_or_default(|old| old.message.to_vec()),
		None => {
			let prepared = ["MERGE_MSG", "SQUASH_MSG"]
				.iter()
				.find_map(|name| std::fs::read(git.dir.join(name)).ok())
				.filter(|_| !edits);
			prepared.ok_or_else(|| Die {
				code: 1,
				text: String::from(
					"error: this git starts no editor\nPlease supply the message using either -m or -F \
					 option.\n",
				),
			})?
		},
	};
	if request.cleanup != Some("verbatim") {
		message = cleaned(&message, request.cleanup == Some("strip")).into();
	}
	let committer = git.committer()?;
	if request.signoff {
		let line = format!("Signed-off-by: {} <{}>\n", committer.name, committer.email);
		if !message.ends_with(line.as_bytes()) {
			let trailers = message
				.trim_end()
				.lines()
				.last()
				.is_some_and(|line| line.starts_with(b"Signed-off-by: "));
			if !trailers {
				message.push(b'\n');
			}
			message.extend_from_slice(line.as_bytes());
		}
	}
	if message.trim().is_empty() && !request.allow_silence {
		return Err(Die {
			code: 1,
			text: String::from("Aborting commit due to empty commit message.\n"),
		});
	}
	let mut author = match (request.amend.then_some(old.as_ref()).flatten(), like) {
		_ if request.reset_author => git.author(None)?,
		(_, Some(like)) => git.commit(like)?.author.clone(),
		(Some(old), None) => old.author.clone(),
		(None, None) => git.author(None)?,
	};
	if let Some(who) = request.author {
		let read = Sig::parse(who.as_bytes());
		if !who.contains('<') || read.name.is_empty() {
			return Err(fatal(format_args!(
				"--author '{who}' is not 'Name <email>' and matches no existing author"
			)));
		}
		(author.name, author.email) = (read.name, read.email);
	}
	if let Some(date) = request.date {
		(author.time, author.zone) = format::parse_date(date)
			.ok_or_else(|| fatal(format_args!("invalid date format: {date}")))?;
	}
	let id = git.write_commit(tree, &parents, &author, &committer, &message)?;
	std::fs::write(git.dir.join("COMMIT_EDITMSG"), &message).die()?;
	// The index first: a branch moved without it would show changes undone.
	index.save(git)?;
	let subject = format::subject(message.as_bstr());
	git.advance(id, &format!("{from}: {subject}"))?;
	forget_state(git)?;
	if !request.silent {
		summary(git, id, request.amend || request.date.is_some())?;
	}
	Ok(())
}

/// `tree` as an index, with the entries of `paths` (when any are named) as
/// `index` has them.
fn with_paths(index: &Index, mut tree: Tree, paths: &Paths) -> Index {
	if !paths.is_empty() {
		tree.retain(|path, _| !paths.has(path.as_bstr()));
		tree.extend(
			index
				.tree()
				.into_iter()
				.filter(|(path, _)| paths.has(path.as_bstr())),
		);
	}
	Index::of(tree)
}

/// Prints what was committed: `[main abc1234] Subject` and what changed.
pub fn summary(git: &Git<'_>, id: Id, dated: bool) -> Res {
	let commit = git.commit(id)?;
	let on = match git.head()? {
		Head::Branch { name, .. } => super::refs::short(&name).to_owned(),
		Head::Detached(_) => String::from("detached HEAD"),
	};
	let root = if commit.parents.is_empty() {
		" (root-commit)"
	} else {
		""
	};
	out!(git, "[{on}{root} {}] {}\n", git.short(id), commit.subject());
	let (a, c) = (&commit.author, &commit.committer);
	if (&a.name, &a.email) != (&c.name, &c.email) {
		out!(git, " Author: {} <{}>\n", a.name, a.email);
	}
	if dated {
		out!(git, " Date: {}\n", DateMode::Default.show(a));
	}
	if commit.parents.len() < 2 {
		let old = commit
			.parents
			.first()
			.map(|id| git.tree_of(*id))
			.transpose()?;
		let (gone, came) = git.changed(old, Some(commit.tree))?;
		let mut options = diff::Options::new(git);
		options.shortstat = true;
		options.summary = true;
		let sides = diff::Sides::stored(git);
		git.put(&sides.print(sides.pairs(gone, came, options.renames)?, &options)?);
	}
	Ok(())
}

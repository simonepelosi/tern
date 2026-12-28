//! `git status`, in all its formats.

use std::collections::BTreeMap;

use gix::bstr::{BStr, BString, ByteSlice as _, ByteVec as _};

use super::{
	Res,
	args::{Arg, Args},
	branch::detached_name,
	diff::{self, Pair, Sides},
	fatal,
	format::{self, GREEN, RED, RESET, paint},
	git::{Git, Node},
	index::Index,
	out,
	refs::{Head, short},
	worktree::{Others, Paths, Work},
};

/// Everything a status says.
pub struct Status {
	pub index:     Index,
	/// Between `HEAD` and the index.
	pub staged:    Vec<Pair>,
	/// Between the index and the worktree.
	pub unstaged:  Vec<Pair>,
	pub unmerged:  Vec<BString>,
	pub untracked: Vec<BString>,
	pub ignored:   Vec<BString>,
}

impl Status {
	/// Reads it; `others`: which untracked files, if any.
	pub fn read(
		git: &Git<'_>,
		work: &Work<'_>,
		paths: &Paths,
		renames: bool,
		others: Option<Others>,
		ignored: bool,
	) -> Res<Self> {
		let index = git.index()?;
		let head = git.head()?.id().map(|id| git.tree_of(id)).transpose()?;
		// Renames are looked for among everything: the other name may be
		// outside the paths asked for.
		let least = renames.then_some(30_000);
		let (gone, came) = diff::staged(git, &index, head, &Paths::default())?;
		let mut staged = Sides::stored(git).pairs(gone, came, least)?;
		staged.retain(|pair| paths.has(pair.path()));
		let (old, new) = diff::unstaged(work, &index, paths)?;
		let unstaged = Sides::on_disk(git, work).pairs(old, new, None)?;
		let list = |which: Others| -> Res<Vec<BString>> {
			let mut found = work.others(&index, which)?;
			found.retain(|path| paths.has(path.as_bstr()) || below(paths, path.as_bstr()));
			Ok(found)
		};
		let untracked = others.map(list).transpose()?.unwrap_or_default();
		let ignored = if ignored {
			list(Others::Ignored)?
		} else {
			Vec::new()
		};
		let mut unmerged = index.unmerged();
		unmerged.retain(|path| paths.has(path.as_bstr()));
		Ok(Self { index, staged, unstaged, unmerged, untracked, ignored })
	}

	/// The two letters of a path in conflict.
	fn conflict(&self, path: &BStr) -> [u8; 2] {
		let [base, ours, theirs] = self.index.sides(path).map(|side| side.is_some());
		*match (base, ours, theirs) {
			(true, false, false) => b"DD",
			(false, true, false) => b"AU",
			(true, true, false) => b"UD",
			(false, false, true) => b"UA",
			(true, false, true) => b"DU",
			(false, true, true) => b"AA",
			_ => b"UU",
		}
	}
}

/// Whether a path asked for is inside the untracked directory `dir`.
fn below(paths: &Paths, dir: &BStr) -> bool {
	dir.ends_with(b"/") && paths.plain().any(|(_, path)| path.starts_with(dir))
}

/// How far branch `name` is from what it follows, as `status` says it.
pub fn distance(git: &Git<'_>, name: &str) -> Res<String> {
	let Some(up) = git.upstream(name) else {
		return Ok(String::new());
	};
	let them = short(&up.track);
	let Some(theirs) = git.lookup(&up.track)? else {
		return Ok(format!(
			"Your branch is based on '{them}', but the upstream is gone.\n  (use \"git branch \
			 --unset-upstream\" to fixup)\n"
		));
	};
	let Some(ours) = git.lookup(&format!("refs/heads/{name}"))? else {
		return Ok(String::new());
	};
	let (ahead, behind) = git.ahead_behind(git.peel(ours)?.1, git.peel(theirs)?.1)?;
	let s = |n: usize| if n == 1 { "" } else { "s" };
	Ok(match (ahead, behind) {
		(0, 0) => format!("Your branch is up to date with '{them}'.\n"),
		(_, 0) => format!(
			"Your branch is ahead of '{them}' by {ahead} commit{}.\n  (use \"git push\" to publish \
			 your local commits)\n",
			s(ahead)
		),
		(0, _) => format!(
			"Your branch is behind '{them}' by {behind} commit{}, and can be fast-forwarded.\n  (use \
			 \"git pull\" to update your local branch)\n",
			s(behind)
		),
		_ => format!(
			"Your branch and '{them}' have diverged,\nand have {ahead} and {behind} different \
			 commits each, respectively.\n  (use \"git pull\" if you want to integrate the remote \
			 branch with yours)\n"
		),
	})
}

/// The form of a status.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
	Long,
	Short,
	V1,
	V2,
}

/// `git status`.
pub fn status(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut form = if git.config.bool("status.short", false) {
		Form::Short
	} else {
		Form::Long
	};
	let mut branch = git.config.bool("status.branch", false);
	let mut asked_branch = None;
	let mut stashes = git.config.bool("status.showstash", false);
	let mut nul = false;
	let mut ignored = false;
	let mut renames = true;
	let mut others = match git.config.get("status.showuntrackedfiles") {
		Some("no" | "false") => None,
		Some("all") => Some(Others::All),
		_ => Some(Others::Folded),
	};
	let mut asked = None;
	let mut typed = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('s') | Arg::Long("short") => form = Form::Short,
			Arg::Long("long") => form = Form::Long,
			Arg::Long("porcelain") => {
				form = match args.attached() {
					None | Some("v1" | "1") => Form::V1,
					Some("v2" | "2") => Form::V2,
					Some(other) => {
						return Err(fatal(format_args!("unsupported porcelain version '{other}'")));
					},
				};
			},
			Arg::Short('b') | Arg::Long("branch") => asked_branch = Some(true),
			Arg::Long("no-branch") => asked_branch = Some(false),
			Arg::Long("show-stash") => stashes = true,
			Arg::Short('z') | Arg::Long("null") => nul = true,
			Arg::Short('u') | Arg::Long("untracked-files") => {
				others = match args.attached().unwrap_or("all") {
					"no" => None,
					"normal" => Some(Others::Folded),
					"all" => Some(Others::All),
					other => {
						return Err(fatal(format_args!("Invalid untracked files mode '{other}'")));
					},
				};
			},
			Arg::Long("ignored") => ignored = args.attached().is_none_or(|mode| mode != "no"),
			Arg::Long("no-renames") => renames = false,
			Arg::Short('M') | Arg::Long("renames" | "find-renames") => {
				let _ = args.attached();
			},
			Arg::Long("ahead-behind" | "no-ahead-behind" | "no-column" | "ignore-submodules") => {
				let _ = args.attached();
			},
			Arg::Dashes => {},
			Arg::Value(path) => typed.push(path),
			Arg::Long("color") => asked = Some(true),
			_ => return Err(args.unknown()),
		}
	}
	if nul && form == Form::Long {
		form = Form::V1;
	}
	if matches!(form, Form::V1 | Form::V2) {
		branch = false;
	}
	let branch = asked_branch.unwrap_or(branch);
	let paths = Paths::new(git, &typed)?;
	let work = Work::new(git)?;
	let status = Status::read(git, &work, &paths, renames, others, ignored)?;
	let color = !matches!(form, Form::V1 | Form::V2) && git.color(asked, "status");
	match form {
		Form::Long => print_long(git, &status, color, others.is_some(), stashes),
		Form::Short | Form::V1 => brief(git, &status, branch, nul, color, form == Form::Short),
		Form::V2 => porcelain(git, &work, &status, branch, stashes, nul),
	}
}

/// The long status, as `git commit` prints it when there is nothing to
/// commit.
pub fn long(git: &Git<'_>, paths: &Paths) -> Res {
	let work = Work::new(git)?;
	let status = Status::read(git, &work, paths, true, Some(Others::Folded), false)?;
	print_long(git, &status, git.color(None, "status"), true, false)
}

/// One path of the short formats.
struct Row<'s> {
	letters: [u8; 2],
	from:    Option<&'s BStr>,
}

fn brief(
	git: &Git<'_>,
	status: &Status,
	branch: bool,
	nul: bool,
	color: bool,
	relative: bool,
) -> Res {
	let end = if nul { "\0" } else { "\n" };
	let paint = |code: &str, text: String| if color { paint(code, text) } else { text };
	if branch {
		let mut line = paint("", String::from("## "));
		match git.head()? {
			Head::Branch { name, id } => {
				let name = short(&name);
				if id.is_none() {
					line += "No commits yet on ";
				}
				line += &paint(GREEN, name.to_owned());
				if let Some(up) = git.upstream(name) {
					line += "...";
					line += &paint(RED, short(&up.track).to_owned());
					let theirs = git.lookup(&up.track)?;
					match (id, theirs) {
						(_, None) => line += &format!(" [{}]", paint(RED, String::from("gone"))),
						(Some(ours), Some(theirs)) => {
							let (ahead, behind) = git.ahead_behind(ours, git.peel(theirs)?.1)?;
							let mut parts = Vec::new();
							if ahead > 0 {
								parts.push(format!("ahead {}", paint(GREEN, ahead.to_string())));
							}
							if behind > 0 {
								parts.push(format!("behind {}", paint(RED, behind.to_string())));
							}
							if !parts.is_empty() {
								line += &format!(" [{}]", parts.join(", "));
							}
						},
						_ => {},
					}
				}
			},
			Head::Detached(_) => line += &paint(RED, String::from("HEAD (no branch)")),
		}
		out!(git, "{line}{end}");
	}
	let mut rows: BTreeMap<&BStr, Row<'_>> = BTreeMap::new();
	for pair in &status.staged {
		rows.insert(pair.path(), Row {
			letters: [pair.status as u8, b' '],
			from:    (pair.status == 'R').then(|| pair.old_path.as_bstr()),
		});
	}
	for pair in &status.unstaged {
		rows
			.entry(pair.path())
			.or_insert(Row { letters: *b"  ", from: None })
			.letters[1] = pair.status as u8;
	}
	for path in &status.unmerged {
		let letters = status.conflict(path.as_bstr());
		rows.insert(path.as_bstr(), Row { letters, from: None });
	}
	let name = |path: &BStr| -> BString {
		if nul {
			return path.to_owned();
		}
		let quoted = if relative {
			format::relative_path(git, path)
		} else {
			format::quoted(git, path)
		};
		if quoted.contains(&b' ') && !quoted.starts_with(b"\"") {
			let mut text = BString::from("\"");
			text.push_str(&quoted);
			text.push(b'"');
			return text;
		}
		quoted
	};
	for (path, row) in rows {
		let conflict = status.unmerged.iter().any(|unmerged| unmerged == path);
		let [x, y] = row.letters.map(|letter| char::from(letter).to_string());
		let x = if x == " " {
			x
		} else {
			paint(if conflict { RED } else { GREEN }, x)
		};
		let y = if y == " " { y } else { paint(RED, y) };
		let mut line = BString::from(format!("{x}{y} "));
		match row.from {
			Some(from) if nul => {
				line.push_str(path);
				line.push(0);
				line.push_str(from);
			},
			Some(from) => {
				line.push_str(name(from));
				line.push_str(" -> ");
				line.push_str(name(path));
			},
			None => line.push_str(name(path)),
		}
		line.push_str(end);
		git.put(&line);
	}
	for (mark, paths) in [("??", &status.untracked), ("!!", &status.ignored)] {
		for path in paths {
			out!(git, "{} ", paint(RED, mark.to_owned()));
			git.put(&name(path.as_bstr()));
			out!(git, "{end}");
		}
	}
	Ok(())
}

fn porcelain(
	git: &Git<'_>,
	work: &Work<'_>,
	status: &Status,
	branch: bool,
	stashes: bool,
	nul: bool,
) -> Res {
	let end = if nul { "\0" } else { "\n" };
	if branch {
		let head = git.head()?;
		let id = head
			.id()
			.map_or_else(|| String::from("(initial)"), |id| id.to_string());
		out!(git, "# branch.oid {id}{end}");
		out!(git, "# branch.head {}{end}", head.branch().unwrap_or("(detached)"));
		if let Some(up) = head.branch().and_then(|name| git.upstream(name)) {
			out!(git, "# branch.upstream {}{end}", short(&up.track));
			if let (Some(ours), Some(theirs)) = (head.id(), git.lookup(&up.track)?) {
				let (ahead, behind) = git.ahead_behind(ours, git.peel(theirs)?.1)?;
				out!(git, "# branch.ab +{ahead} -{behind}{end}");
			}
		}
	}
	if stashes {
		let count = git.log_of("refs/stash")?.len();
		if count > 0 {
			out!(git, "# stash {count}{end}");
		}
	}
	/// What the two diffs say of a path.
	#[derive(Default, Clone, Copy)]
	struct Row<'s> {
		staged:   Option<&'s Pair>,
		unstaged: Option<&'s Pair>,
	}
	let mut rows: BTreeMap<&BStr, Row<'_>> = BTreeMap::new();
	for pair in &status.staged {
		rows.entry(pair.path()).or_default().staged = Some(pair);
	}
	for pair in &status.unstaged {
		rows.entry(pair.path()).or_default().unstaged = Some(pair);
	}
	let name = |path: &BStr| {
		if nul {
			path.to_owned()
		} else {
			format::quoted(git, path)
		}
	};
	let mode = |node: Option<Node>| node.map_or(0, |node| node.mode);
	let id = |node: Option<Node>| node.map_or_else(|| git.null(), |node| node.id);
	for (path, row) in rows {
		let entry = status.index.get(path);
		let index = entry
			.filter(|entry| !entry.intended())
			.map(|entry| entry.node);
		let head = row.staged.map_or(index, |pair| pair.old);
		let tree = match row.unstaged {
			Some(pair) => pair.new,
			None => index,
		};
		let letter = |pair: Option<&Pair>| pair.map_or('.', |pair| pair.status);
		let module = [head, index, tree]
			.into_iter()
			.flatten()
			.any(|node| node.mode == super::git::MODULE);
		let sub = if module {
			let moved = tree.map(|node| node.id) != index.map(|node| node.id);
			if moved { "SC.." } else { "S..." }
		} else {
			"N..."
		};
		let from = row.staged.filter(|pair| pair.status == 'R');
		let mut line = format!(
			"{} {}{} {sub} {:06o} {:06o} {:06o} {} {} ",
			if from.is_some() { '2' } else { '1' },
			letter(row.staged),
			letter(row.unstaged),
			mode(head),
			mode(index),
			mode(tree),
			id(head),
			id(index),
		);
		if let Some(pair) = from {
			line += &format!("R{} ", pair.score * 100 / 60_000);
		}
		git.put(line.as_bytes());
		git.put(&name(path));
		if let Some(pair) = from {
			git.put(if nul { b"\0" } else { b"\t" });
			git.put(&name(pair.old_path.as_bstr()));
		}
		git.put(end.as_bytes());
	}
	for path in &status.unmerged {
		let sides = status.index.sides(path.as_bstr());
		let known = sides.iter().flatten().next().map(|node| node.mode);
		let tree = work
			.read(path.as_bstr(), known)?
			.map_or(0, |(mode, _)| mode);
		let letters = status.conflict(path.as_bstr());
		let letters = letters.as_bstr();
		out!(
			git,
			"u {letters} N... {:06o} {:06o} {:06o} {tree:06o} {} {} {} ",
			mode(sides[0]),
			mode(sides[1]),
			mode(sides[2]),
			id(sides[0]),
			id(sides[1]),
			id(sides[2]),
		);
		git.put(&name(path.as_bstr()));
		git.put(end.as_bytes());
	}
	for (mark, paths) in [("?", &status.untracked), ("!", &status.ignored)] {
		for path in paths {
			out!(git, "{mark} ");
			git.put(&name(path.as_bstr()));
			git.put(end.as_bytes());
		}
	}
	Ok(())
}

/// The operation under way, as the long status tells it.
fn operation(git: &Git<'_>, unmerged: bool, text: &mut String) -> Res {
	let read = |name: &str| {
		std::fs::read_to_string(git.dir.join(name))
			.ok()
			.map(|text| text.trim_end().to_owned())
	};
	let brief = |hex: &str| {
		git.id(hex)
			.map_or_else(|| hex.to_owned(), |id| git.short(id))
	};
	if git.dir.join("MERGE_HEAD").exists() {
		*text += if unmerged {
			"You have unmerged paths.\n  (fix conflicts and run \"git commit\")\n  (use \"git merge \
			 --abort\" to abort the merge)\n\n"
		} else {
			"All conflicts fixed but you are still merging.\n  (use \"git commit\" to conclude \
			 merge)\n\n"
		};
	} else if git.dir.join("rebase-merge").is_dir() {
		let onto = brief(&read("rebase-merge/onto").unwrap_or_default());
		let name = read("rebase-merge/head-name").unwrap_or_default();
		let commands = |file: &str| -> Vec<String> {
			read(file)
				.unwrap_or_default()
				.lines()
				.filter(|line| !line.is_empty() && !line.starts_with('#'))
				.map(|line| {
					let mut words = line.splitn(3, ' ');
					let verb = words.next().unwrap_or_default();
					let id = brief(words.next().unwrap_or_default());
					format!("{verb} {id} {}", words.next().unwrap_or_default())
				})
				.collect()
		};
		let done = commands("rebase-merge/done");
		let left = commands("rebase-merge/git-rebase-todo");
		*text += &format!("interactive rebase in progress; onto {onto}\n");
		let s = |n: usize| if n == 1 { "" } else { "s" };
		if done.is_empty() {
			*text += "No commands done.\n";
		} else {
			let n = done.len();
			*text += &format!("Last command{} done ({n} command{} done):\n", s(n), s(n));
			for line in &done[n.saturating_sub(2)..] {
				*text += &format!("   {line}\n");
			}
			if n > 2 {
				*text += &format!("  (see more in file {}/rebase-merge/done)\n", ".git");
			}
		}
		if left.is_empty() {
			*text += "No commands remaining.\n";
		} else {
			let n = left.len();
			*text += &format!("Next command{} to do ({n} remaining command{}):\n", s(n), s(n));
			for line in left.iter().take(2) {
				*text += &format!("   {line}\n");
			}
			*text += "  (use \"git rebase --edit-todo\" to view and edit)\n";
		}
		*text += &format!("You are currently rebasing branch '{}' on '{onto}'.\n", short(&name));
		*text += if unmerged {
			"  (fix conflicts and then run \"git rebase --continue\")\n  (use \"git rebase --skip\" \
			 to skip this patch)\n  (use \"git rebase --abort\" to check out the original branch)\n\n"
		} else {
			"  (all conflicts fixed: run \"git rebase --continue\")\n\n"
		};
	} else {
		for (file, doing, verb, noun) in [
			("CHERRY_PICK_HEAD", "cherry-picking", "cherry-pick", "cherry-pick"),
			("REVERT_HEAD", "reverting", "revert", "revert"),
		] {
			let Some(id) = read(file) else {
				continue;
			};
			let now = if unmerged {
				format!("fix conflicts and run \"git {verb} --continue\"")
			} else {
				format!("all conflicts fixed: run \"git {verb} --continue\"")
			};
			*text += &format!(
				"You are currently {doing} commit {}.\n  ({now})\n  (use \"git {verb} --skip\" to \
				 skip this patch)\n  (use \"git {verb} --abort\" to cancel the {noun} operation)\n\n",
				brief(&id)
			);
		}
	}
	Ok(())
}

fn print_long(git: &Git<'_>, status: &Status, color: bool, untracked: bool, stashes: bool) -> Res {
	let hints = git.config.bool("advice.statushints", true);
	let mut text = String::new();
	let head = git.head()?;
	match &head {
		Head::Branch { .. } => {
			let name = head.branch().unwrap_or_default();
			text += &format!("On branch {name}\n");
			let distance = distance(git, name)?;
			if !distance.is_empty() {
				text += &distance;
				text.push('\n');
			}
		},
		Head::Detached(id) => {
			if !git.dir.join("rebase-merge").is_dir() {
				let (word, name) = detached_name(git, *id);
				let words = format!("HEAD detached {word} ");
				text += &if color { paint(RED, words) } else { words };
				text += &format!("{name}\n");
			}
		},
	}
	operation(git, !status.unmerged.is_empty(), &mut text)?;
	if head.id().is_none() {
		text += "\nNo commits yet\n\n";
	}
	git.put(text.as_bytes());
	let from_head = head.id().is_some();
	let line = |code: &str, what: &str, width: usize, name: &BString| {
		let mut line = BString::from(format!("{:<width$}", format!("{what}:")));
		line.push_str(name);
		git.put(b"\t");
		if color {
			git.put(code.as_bytes());
			git.put(&line);
			git.put(RESET.as_bytes());
		} else {
			git.put(&line);
		}
		git.put(b"\n");
	};
	let word = |pair: &Pair| match pair.status {
		'A' => "new file",
		'D' => "deleted",
		'R' => "renamed",
		'T' => "typechange",
		_ => "modified",
	};
	let name = |path: &BStr| format::relative_path(git, path);
	if !status.staged.is_empty() {
		out!(git, "Changes to be committed:\n");
		if hints && !git.dir.join("MERGE_HEAD").exists() {
			if from_head {
				out!(git, "  (use \"git restore --staged <file>...\" to unstage)\n");
			} else {
				out!(git, "  (use \"git rm --cached <file>...\" to unstage)\n");
			}
		}
		for pair in &status.staged {
			let mut shown = name(pair.path());
			if pair.status == 'R' {
				let to = std::mem::replace(&mut shown, name(pair.old_path.as_bstr()));
				shown.push_str(" -> ");
				shown.push_str(to);
			}
			line(GREEN, word(pair), 12, &shown);
		}
		out!(git, "\n");
	}
	if !status.unmerged.is_empty() {
		out!(git, "Unmerged paths:\n");
		let gone = status
			.unmerged
			.iter()
			.any(|path| matches!(&status.conflict(path.as_bstr()), b"UD" | b"DU" | b"DD"));
		let both = status
			.unmerged
			.iter()
			.all(|path| matches!(&status.conflict(path.as_bstr()), b"DD"));
		if hints {
			if !git.dir.join("MERGE_HEAD").exists() {
				out!(git, "  (use \"git restore --staged <file>...\" to unstage)\n");
			}
			out!(
				git,
				"{}",
				if both {
					"  (use \"git rm <file>...\" to mark resolution)\n"
				} else if gone {
					"  (use \"git add/rm <file>...\" as appropriate to mark resolution)\n"
				} else {
					"  (use \"git add <file>...\" to mark resolution)\n"
				}
			);
		}
		for path in &status.unmerged {
			let what = match &status.conflict(path.as_bstr()) {
				b"DD" => "both deleted",
				b"AU" => "added by us",
				b"UD" => "deleted by them",
				b"UA" => "added by them",
				b"DU" => "deleted by us",
				b"AA" => "both added",
				_ => "both modified",
			};
			line(RED, what, 17, &name(path.as_bstr()));
		}
		out!(git, "\n");
	}
	if !status.unstaged.is_empty() {
		out!(git, "Changes not staged for commit:\n");
		if hints {
			let gone = status.unstaged.iter().any(|pair| pair.status == 'D');
			let verb = if gone { "add/rm" } else { "add" };
			out!(
				git,
				"  (use \"git {verb} <file>...\" to update what will be committed)\n  (use \"git \
				 restore <file>...\" to discard changes in working directory)\n"
			);
		}
		for pair in &status.unstaged {
			line(RED, word(pair), 12, &name(pair.path()));
		}
		out!(git, "\n");
	}
	for (title, verb, paths) in
		[("Untracked files", "add", &status.untracked), ("Ignored files", "add -f", &status.ignored)]
	{
		if paths.is_empty() {
			continue;
		}
		out!(git, "{title}:\n");
		if hints {
			out!(git, "  (use \"git {verb} <file>...\" to include in what will be committed)\n");
		}
		for path in paths {
			git.put(b"\t");
			let shown = name(path.as_bstr());
			if color {
				git.put(RED.as_bytes());
				git.put(&shown);
				git.put(RESET.as_bytes());
			} else {
				git.put(&shown);
			}
			git.put(b"\n");
		}
		out!(git, "\n");
	}
	let committable = !status.staged.is_empty();
	if !untracked && committable {
		out!(
			git,
			"Untracked files not listed{}\n",
			if hints {
				" (use -u option to show untracked files)"
			} else {
				""
			}
		);
	}
	if !committable {
		let last = if !status.unstaged.is_empty() || !status.unmerged.is_empty() {
			if hints {
				"no changes added to commit (use \"git add\" and/or \"git commit -a\")\n"
			} else {
				"no changes added to commit\n"
			}
		} else if !status.untracked.is_empty() {
			if hints {
				"nothing added to commit but untracked files present (use \"git add\" to track)\n"
			} else {
				"nothing added to commit but untracked files present\n"
			}
		} else if !from_head {
			if hints {
				"nothing to commit (create/copy files and use \"git add\" to track)\n"
			} else {
				"nothing to commit\n"
			}
		} else if !untracked {
			if hints {
				"nothing to commit (use -u to show untracked files)\n"
			} else {
				"nothing to commit\n"
			}
		} else if git.dir.join("MERGE_HEAD").exists() {
			""
		} else {
			"nothing to commit, working tree clean\n"
		};
		out!(git, "{last}");
	}
	if stashes {
		let count = git.log_of("refs/stash")?.len();
		if count > 0 {
			let s = if count == 1 { "entry" } else { "entries" };
			out!(git, "Your stash currently has {count} {s}\n");
		}
	}
	Ok(())
}

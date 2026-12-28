//! Remotes: repositories on the same disk. Anything on a network fails as
//! git does without one.

use std::path::{Path, PathBuf};

use gix::objs::Kind;
use stencil_hash::HashSet;

use super::{
	Cx, Die, OrDie as _, Res,
	args::{Arg, Args},
	branch, config, err, error, fatal,
	git::{self, DIR, Found, Git, Id, MODULE},
	merge::{self, Forward, Request},
	out, quiet,
	refs::{Head, map, short, valid},
	text::Favor,
	worktree::Work,
};

/// Where `url` is on this disk, from `base`; else git's words for a host
/// that cannot be reached.
fn locate(cx: &Cx<'_>, base: &Path, url: &str) -> Res<PathBuf> {
	if let Some(path) = url.strip_prefix("file://") {
		return Ok(PathBuf::from(path));
	}
	let host = |rest: &str| -> String {
		let host = rest.split('/').next().unwrap_or_default();
		let host = host.rsplit('@').next().unwrap_or_default();
		host.split(':').next().unwrap_or_default().to_owned()
	};
	let ssh = |host: String| Die {
		code: 128,
		text: format!(
			"ssh: Could not resolve hostname {host}: nodename nor servname provided, or not \
			 known\nfatal: Could not read from remote repository.\n\nPlease make sure you have the \
			 correct access rights\nand the repository exists.\n"
		),
	};
	if let Some((scheme, rest)) = url.split_once("://") {
		return Err(match scheme {
			"http" | "https" => {
				let shown = crate::redact(url);
				fatal(format_args!(
					"unable to access '{}/': Could not resolve host: {}",
					shown.trim_end_matches('/'),
					host(rest)
				))
			},
			"ssh" | "git+ssh" => ssh(host(rest)),
			"git" => fatal(format_args!(
				"unable to look up {} (port 9418) (nodename nor servname provided, or not known)",
				host(rest)
			)),
			scheme => fatal(format_args!("Unable to find remote helper for '{scheme}'")),
		});
	}
	// `host:path`, unless a slash comes first.
	if let Some(colon) = url.find(':')
		&& !url[..colon].contains('/')
	{
		return Err(ssh(host(&url[..colon])));
	}
	Ok(match (url.strip_prefix("~/"), cx.home()) {
		(Some(rest), Some(home)) => home.join(rest),
		_ => base.join(url),
	})
}

/// Runs `with` on the repository `url` names.
fn visit<T>(cx: &Cx<'_>, base: &Path, url: &str, with: impl FnOnce(&Git<'_>) -> Res<T>) -> Res<T> {
	let path = locate(cx, base, url)?;
	let mut bare = path.clone().into_os_string();
	bare.push(".git");
	let dir = git::at(&path)
		.or_else(|| git::at(Path::new(&bare)))
		.ok_or_else(|| Die {
			code: 128,
			text: format!(
				"fatal: '{url}' does not appear to be a git repository\nfatal: Could not read from \
				 remote repository.\n\nPlease make sure you have the correct access rights\nand the \
				 repository exists.\n"
			),
		})?;
	let there = Cx::new(path, None, cx.env.clone());
	let found = Found { dir: dir.clone(), common: dir, root: None };
	with(&Git::open_at(&there, found)?)
}

/// The directory a remote's path is from.
fn base<'g>(git: &'g Git<'_>) -> &'g Path {
	git.root().unwrap_or(&git.common)
}

/// Copies everything `tips` lead to and `to` lacks. An object goes after
/// all it names, so one that is there is there whole, whatever stops the
/// copy.
fn copy(from: &Git<'_>, to: &Git<'_>, tips: &[Id]) -> Res {
	let mut done: HashSet<Id> = HashSet::default();
	// Each object, and whether what it names went before.
	let mut todo: Vec<(Id, bool)> = tips.iter().map(|id| (*id, false)).collect();
	while let Some((id, ready)) = todo.pop() {
		if done.contains(&id) || !ready && to.has(id) {
			continue;
		}
		if ready {
			let (kind, data) = from.object(id)?;
			to.write(kind, &data)?;
			done.insert(id);
			continue;
		}
		todo.push((id, true));
		match from.header(id) {
			Some((Kind::Commit, _)) => {
				let commit = from.commit(id)?;
				todo.push((commit.tree, false));
				todo.extend(commit.parents.iter().map(|id| (*id, false)));
			},
			Some((Kind::Tag, _)) => todo.push((from.tag(id)?.target, false)),
			Some((Kind::Tree, _)) => {
				for (_, node) in from.entries(id)? {
					if node.mode == DIR || node.mode != MODULE {
						todo.push((node.id, false));
					}
				}
			},
			Some((Kind::Blob, _)) => {},
			None => return Err(fatal(format_args!("bad object {id}"))),
		}
	}
	Ok(())
}

/// The URL as fetch and push show it.
fn shown(url: &str) -> &str {
	let url = url.trim_end_matches('/');
	url.strip_suffix(".git").unwrap_or(url)
}

/// What a fetch brings.
struct Fetch<'a> {
	prune:  bool,
	/// `None`: tags of what is fetched; else all, or none.
	tags:   Option<bool>,
	silent: bool,
	specs:  Vec<&'a str>,
}

/// Fetches from `name`, a remote or a URL.
fn fetch_from(git: &Git<'_>, name: &str, request: &Fetch<'_>) -> Res {
	let url = git
		.config
		.get(&format!("remote.{name}.url"))
		.unwrap_or(name)
		.to_owned();
	let named = git.config.get(&format!("remote.{name}.url")).is_some();
	let key = format!("remote.{name}.fetch");
	let configured: Vec<String> = git.config.all(&key).map(str::to_owned).collect();
	let mut specs: Vec<String> = Vec::new();
	for spec in &request.specs {
		let (force, plain) = match spec.strip_prefix('+') {
			Some(plain) => ("+", plain),
			None => ("", *spec),
		};
		let (from, to) = plain.split_once(':').unwrap_or((plain, ""));
		let from = if from.starts_with("refs/") || from == "HEAD" {
			from.to_owned()
		} else {
			format!("refs/heads/{from}")
		};
		let to = if to.is_empty() || to.starts_with("refs/") {
			to.to_owned()
		} else {
			format!("refs/heads/{to}")
		};
		specs.push(format!("{force}{from}:{to}"));
	}
	let asked = !specs.is_empty();
	if !asked {
		specs.clone_from(&configured);
		if specs.is_empty() {
			specs.push(String::from("HEAD:"));
		}
	}
	let current = git.head()?.branch().map(str::to_owned);
	let merges = current
		.as_deref()
		.and_then(|branch| git.upstream(branch))
		.filter(|up| up.remote == name)
		.map(|up| up.merge);
	visit(git, base(git), &url, |there| {
		let theirs = there.refs("refs/")?;
		let head = there.head()?;
		let find = |full: &str| {
			if full == "HEAD" {
				head.id()
			} else {
				theirs.iter().find(|r| r.name == full).map(|r| r.id)
			}
		};
		// What to bring: its name there, its id, the ref here, may it jump.
		let mut wants: Vec<(String, Id, Option<String>, bool)> = Vec::new();
		for spec in &specs {
			let force = spec.starts_with('+');
			let plain = spec.trim_start_matches('+');
			let (from, to) = plain.split_once(':').unwrap_or((plain, ""));
			if from.contains('*') {
				for r in &theirs {
					if let Some(to) = map(plain, &r.name) {
						wants.push((r.name.clone(), r.id, Some(to), force));
					}
				}
				continue;
			}
			let id = find(from)
				.ok_or_else(|| fatal(format_args!("couldn't find remote ref {}", short(from))))?;
			let mut to = (!to.is_empty()).then(|| to.to_owned());
			let mut force = force;
			if to.is_none() && asked {
				to = configured.iter().find_map(|spec| map(spec, from));
				force = true;
			}
			wants.push((from.to_owned(), id, to, force));
		}
		let ids: Vec<Id> = wants.iter().map(|(_, id, ..)| *id).collect();
		copy(there, git, &ids)?;
		if request.tags != Some(false) {
			for r in &theirs {
				if !r.name.starts_with("refs/tags/") || git.lookup(&r.name)?.is_some() {
					continue;
				}
				let follows = named && git.has(there.peel(r.id)?.1);
				if request.tags == Some(true) || follows {
					copy(there, git, &[r.id])?;
					wants.push((r.name.clone(), r.id, Some(r.name.clone()), false));
				}
			}
		}
		let mut lines: Vec<(char, String, String, String, &str)> = Vec::new();
		let mut heads = String::new();
		let mut failed = false;
		for (from, id, to, force) in &wants {
			let merge = if asked {
				true
			} else {
				merges.as_ref() == Some(from)
			};
			let kind = if from.starts_with("refs/tags/") {
				format!("tag '{}' of ", short(from))
			} else if from == "HEAD" {
				String::new()
			} else {
				format!("branch '{}' of ", short(from))
			};
			let line =
				format!("{id}\t{}\t{kind}{}\n", if merge { "" } else { "not-for-merge" }, shown(&url));
			if merge {
				heads.insert_str(0, &line);
			} else {
				heads += &line;
			}
			let Some(to) = to else {
				lines.push((
					'*',
					String::from("branch"),
					short(from).to_owned(),
					String::from("FETCH_HEAD"),
					"",
				));
				continue;
			};
			let old = git.lookup(to)?;
			if old == Some(*id) {
				continue;
			}
			let mut line = |mark: char, what: String, why: &'static str| {
				lines.push((mark, what, short(from).to_owned(), short(to).to_owned(), why));
			};
			let Some(old) = old else {
				let what = if to.starts_with("refs/tags/") {
					"[new tag]"
				} else {
					"[new branch]"
				};
				git.update(to, *id, Some(None), "fetch: storing head")?;
				line('*', what.to_owned(), "");
				continue;
			};
			if current
				.as_ref()
				.is_some_and(|branch| *to == format!("refs/heads/{branch}"))
				&& !git.is_bare()
			{
				return Err(fatal(format_args!(
					"refusing to fetch into branch '{to}' checked out at '{}'",
					base(git).display()
				)));
			}
			let (a, b) = (git.short(old), git.short(*id));
			let forward = git.peel(old)?.0 == Kind::Commit
				&& git.is_ancestor(git.peel(old)?.1, git.peel(*id)?.1)?;
			if forward {
				git.update(to, *id, Some(Some(old)), "fetch: fast-forward")?;
				line(' ', format!("{a}..{b}"), "");
			} else if *force {
				git.update(to, *id, Some(Some(old)), "fetch: forced-update")?;
				line('+', format!("{a}...{b}"), "  (forced update)");
			} else {
				failed = true;
				line('!', String::from("[rejected]"), "  (non-fast-forward)");
			}
		}
		if request.prune {
			for spec in &configured {
				let Some((from, to)) = spec.trim_start_matches('+').split_once(':') else {
					continue;
				};
				let back = format!("{to}:{from}");
				for r in git.refs(to.split('*').next().unwrap_or(to))? {
					if r.symref.is_none()
						&& let Some(from) = map(&back, &r.name)
						&& find(&from).is_none()
					{
						git.delete(&r.name)?;
						lines.push((
							'-',
							String::from("[deleted]"),
							String::from("(none)"),
							short(&r.name).to_owned(),
							"",
						));
					}
				}
			}
		}
		if named
			&& !asked
			&& let Head::Branch { name: theirs_head, id: Some(_) } = &head
		{
			let own = format!("refs/remotes/{name}/HEAD");
			if let Some(track) = git.tracking(name, theirs_head)
				&& git.repo.try_find_reference(own.as_str()).die()?.is_none()
				&& git.lookup(&track)?.is_some()
			{
				git.symref(&own, &track)?;
			}
		}
		std::fs::write(git.dir.join("FETCH_HEAD"), heads).die()?;
		if !request.silent && !lines.is_empty() {
			let width = lines
				.iter()
				.map(|line| line.2.len())
				.max()
				.unwrap_or(0)
				.max(10);
			err!(git, "From {}\n", shown(&url));
			for (mark, what, from, to, why) in lines {
				err!(git, " {mark} {what:<17} {from:<width$} -> {to}{why}\n");
			}
		}
		if failed { Err(quiet(1)) } else { Ok(()) }
	})
}

/// `git fetch`.
pub fn fetch(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut request = Fetch {
		prune:  git.config.bool("fetch.prune", false),
		tags:   None,
		silent: false,
		specs:  Vec::new(),
	};
	let mut all = false;
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("all") => all = true,
			Arg::Short('p') | Arg::Long("prune") => request.prune = true,
			Arg::Long("no-prune") => request.prune = false,
			Arg::Short('t') | Arg::Long("tags") => request.tags = Some(true),
			Arg::Long("no-tags") => request.tags = Some(false),
			Arg::Short('q') | Arg::Long("quiet") => request.silent = true,
			Arg::Short('v') | Arg::Long("verbose" | "progress" | "no-progress") | Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	if all {
		let remotes: Vec<String> = git
			.config
			.subsections("remote", "url")
			.into_iter()
			.map(str::to_owned)
			.collect();
		for name in &remotes {
			if remotes.len() > 1 && !request.silent {
				out!(git, "Fetching {name}\n");
			}
			fetch_from(git, name, &request)?;
		}
		return Ok(());
	}
	let (name, specs) = match values.split_first() {
		Some((name, specs)) => ((*name).to_owned(), specs.to_vec()),
		None => (default_remote(git)?, Vec::new()),
	};
	request.specs = specs;
	fetch_from(git, &name, &request)
}

/// The remote meant when none is named.
fn default_remote(git: &Git<'_>) -> Res<String> {
	let head = git.head()?;
	Ok(head
		.branch()
		.and_then(|branch| git.config.get(&format!("branch.{branch}.remote")))
		.unwrap_or("origin")
		.to_owned())
}

/// `git push`.
#[expect(clippy::too_many_lines, reason = "one command, step by step")]
pub fn push(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut force, mut lease, mut delete, mut track) = (false, false, false, false);
	let (mut tags, mut all, mut silent, mut dry) = (false, false, false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Long("force-with-lease") if args.attached().is_none() => lease = true,
			Arg::Short('d') | Arg::Long("delete") => delete = true,
			Arg::Short('u') | Arg::Long("set-upstream") => track = true,
			Arg::Long("tags") => tags = true,
			Arg::Long("all" | "branches") => all = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('n') | Arg::Long("dry-run") => dry = true,
			Arg::Short('v') | Arg::Long("verbose" | "no-verify" | "progress" | "no-progress") => {},
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let name = match values.first() {
		Some(name) => (*name).to_owned(),
		None => default_remote(git)?,
	};
	let url = git
		.config
		.get(&format!("remote.{name}.pushurl"))
		.or_else(|| git.config.get(&format!("remote.{name}.url")))
		.unwrap_or(&name)
		.to_owned();
	let head = git.head()?;
	// What goes where: the ref here, its id (`None`: delete), the ref there.
	let mut moves: Vec<(String, Option<Id>, String, bool)> = Vec::new();
	let specs = values.get(1..).unwrap_or_default();
	let whole = |spec: &str| -> Res<String> {
		if spec == "HEAD" {
			return head
				.branch()
				.map(|branch| format!("refs/heads/{branch}"))
				.ok_or_else(|| {
					fatal(
						"You are not currently on a branch.\nTo push the history leading to the current \
						 (detached HEAD)\nstate now, use\n\n    git push <remote> \
						 HEAD:<name-of-remote-branch>",
					)
				});
		}
		Ok(git
			.full_name(spec)?
			.unwrap_or_else(|| format!("refs/heads/{spec}")))
	};
	for spec in specs {
		let (jump, spec) = match spec.strip_prefix('+') {
			Some(spec) => (true, spec),
			None => (false, *spec),
		};
		if delete {
			let full = if spec.starts_with("refs/") {
				spec.to_owned()
			} else if git.lookup(&format!("refs/tags/{spec}"))?.is_some()
				&& git.lookup(&format!("refs/heads/{spec}"))?.is_none()
			{
				format!("refs/tags/{spec}")
			} else {
				format!("refs/heads/{spec}")
			};
			moves.push((String::new(), None, full, true));
			continue;
		}
		let (from, to) = spec.split_once(':').unwrap_or((spec, spec));
		if from.is_empty() {
			let to = if to.starts_with("refs/") {
				to.to_owned()
			} else {
				format!("refs/heads/{to}")
			};
			moves.push((String::new(), None, to, true));
			continue;
		}
		let Some(id) = git.rev(from) else {
			return Err(Die {
				code: 1,
				text: format!(
					"error: src refspec {from} does not match any\nerror: failed to push some refs to \
					 '{url}'\n"
				),
			});
		};
		let to = if to.starts_with("refs/") {
			to.to_owned()
		} else if to == from {
			whole(from)?
		} else {
			format!("refs/heads/{to}")
		};
		moves.push((whole(from).unwrap_or_else(|_| from.to_owned()), Some(id), to, jump));
	}
	for (on, kind) in [(all, "refs/heads/"), (tags, "refs/tags/")] {
		if on {
			for r in git.refs(kind)? {
				moves.push((r.name.clone(), Some(r.id), r.name, false));
			}
		}
	}
	if moves.is_empty() && !all && !tags {
		let branch = head.branch().ok_or_else(|| {
			fatal(
				"You are not currently on a branch.\nTo push the history leading to the current \
				 (detached HEAD)\nstate now, use\n\n    git push <remote> \
				 HEAD:<name-of-remote-branch>\n",
			)
		})?;
		let id = head.id().ok_or_else(|| Die {
			code: 1,
			text: format!(
				"error: src refspec {branch} does not match any\nerror: failed to push some refs to \
				 '{url}'\n"
			),
		})?;
		let full = format!("refs/heads/{branch}");
		let to = match git.upstream(branch) {
			Some(up) if up.remote == name => up.merge,
			_ if track || git.config.bool("push.autosetupremote", false) => {
				track = true;
				full.clone()
			},
			_ => {
				return Err(fatal(format_args!(
					"The current branch {branch} has no upstream branch.\nTo push the current branch \
					 and set the remote as upstream, use\n\n    git push --set-upstream {name} \
					 {branch}\n"
				)));
			},
		};
		moves.push((full, Some(id), to, false));
	}
	visit(git, base(git), &url, |there| {
		let mut lines = Vec::new();
		let mut failed = false;
		let mut hint = "";
		let mut plan: Vec<(Option<Id>, Option<Id>, &str)> = Vec::new();
		for (from, id, to, jump) in &moves {
			if !valid(to) {
				return Err(fatal(format_args!("invalid refspec '{to}'")));
			}
			let old = there.lookup(to)?;
			let named = if from.is_empty() {
				short(to).to_owned()
			} else {
				format!("{} -> {}", short(from), short(to))
			};
			if old == *id {
				if id.is_none() {
					return Err(Die {
						code: 1,
						text: format!(
							"error: unable to delete '{}': remote ref does not exist\nerror: failed to \
							 push some refs to '{url}'\n",
							short(to)
						),
					});
				}
				continue;
			}
			let mut reject = |what: &str, why: &str| {
				lines.push(format!(" ! {what:<17} {named} ({why})\n"));
				failed = true;
			};
			if !there.config.bool("core.bare", false)
				&& matches!(there.head()?, Head::Branch { name, .. } if name == *to)
			{
				reject("[remote rejected]", "branch is currently checked out");
				continue;
			}
			let Some(id) = id else {
				lines.push(format!(" - {:<17} {named}\n", "[deleted]"));
				plan.push((None, old, to));
				continue;
			};
			let Some(old) = old else {
				let what = if to.starts_with("refs/tags/") {
					"[new tag]"
				} else if to.starts_with("refs/heads/") {
					"[new branch]"
				} else {
					"[new reference]"
				};
				lines.push(format!(" * {what:<17} {named}\n"));
				plan.push((Some(*id), None, to));
				continue;
			};
			if to.starts_with("refs/tags/") && !force && !jump {
				reject("[rejected]", "already exists");
				continue;
			}
			if lease && !force && !jump {
				let seen = git
					.tracking(&name, to)
					.map(|track| git.lookup(&track))
					.transpose()?;
				if seen.flatten() != Some(old) {
					reject("[rejected]", "stale info");
					continue;
				}
			}
			let known = git.has(old);
			let forward = known && git.is_ancestor(git.peel(old)?.1, git.peel(*id)?.1)?;
			let (a, b) = (there.short(old), git.short(*id));
			if forward {
				lines.push(format!("   {:<17} {named}\n", format!("{a}..{b}")));
			} else if force || lease || *jump {
				lines.push(format!(" + {:<17} {named} (forced update)\n", format!("{a}...{b}")));
			} else {
				reject(
					"[rejected]",
					if known {
						"non-fast-forward"
					} else {
						"fetch first"
					},
				);
				hint = if known {
					"hint: Updates were rejected because the tip of your current branch is \
					 behind\nhint: its remote counterpart. If you want to integrate the remote \
					 changes,\nhint: use 'git pull' before pushing again.\nhint: See the 'Note about \
					 fast-forwards' in 'git push --help' for details.\n"
				} else {
					"hint: Updates were rejected because the remote contains work that you do \
					 not\nhint: have locally. This is usually caused by another repository pushing \
					 to\nhint: the same ref. If you want to integrate the remote changes, use\nhint: \
					 'git pull' before pushing again.\nhint: See the 'Note about fast-forwards' in 'git \
					 push --help' for details.\n"
				};
				continue;
			}
			plan.push((Some(*id), Some(old), to));
		}
		if !dry {
			let tips: Vec<Id> = plan.iter().filter_map(|(id, ..)| *id).collect();
			copy(git, there, &tips)?;
			for (id, old, to) in plan {
				match id {
					Some(id) => there.update(to, id, Some(old), "push")?,
					None => there.delete(to)?,
				}
				if let Some(here) = git.tracking(&name, to) {
					match id {
						Some(id) => git.update(&here, id, None, "update by push")?,
						None if git.lookup(&here)?.is_some() => git.delete(&here)?,
						None => {},
					}
				}
			}
		}
		if lines.is_empty() {
			if !silent {
				err!(git, "Everything up-to-date\n");
			}
		} else if !silent || failed {
			err!(git, "To {url}\n{}", lines.concat());
		}
		if failed {
			err!(git, "error: failed to push some refs to '{url}'\n{hint}");
		}
		Ok(failed)
	})
	.and_then(|failed| {
		if failed {
			return Err(quiet(1));
		}
		if track && !dry {
			for (from, id, to, _) in &moves {
				let (Some(branch), Some(_)) = (from.strip_prefix("refs/heads/"), id) else {
					continue;
				};
				config::set_local(git, &format!("branch.{branch}.remote"), Some(&name))?;
				config::set_local(git, &format!("branch.{branch}.merge"), Some(to))?;
				if !silent {
					out!(git, "branch '{branch}' set up to track '{name}/{}'.\n", short(to));
				}
			}
		}
		Ok(())
	})
}

/// `git pull`.
pub fn pull(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut forward = match git.config.get("pull.ff") {
		Some("only") => Some(Forward::Only),
		_ => None,
	};
	let (mut rebase, mut chosen, mut silent) =
		(git.config.get("pull.rebase").map(config::is_true), false, false);
	let mut fetching = Fetch { prune: false, tags: None, silent: false, specs: Vec::new() };
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("ff") => (forward, chosen) = (Some(Forward::Allowed), true),
			Arg::Long("no-ff") => (forward, chosen) = (Some(Forward::Never), true),
			Arg::Long("ff-only") => forward = Some(Forward::Only),
			Arg::Short('r') | Arg::Long("rebase") => {
				rebase = Some(args.attached().is_none_or(|value| value != "false"));
			},
			Arg::Long("no-rebase") => (rebase, chosen) = (Some(false), true),
			Arg::Short('p') | Arg::Long("prune") => fetching.prune = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('v') | Arg::Long("no-edit" | "verbose" | "no-verify") | Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	chosen |= rebase == Some(false);
	fetching.silent = silent;
	merge::unresolved(git, "Pulling")?;
	let head = git.head()?;
	let branch = head.branch().map(str::to_owned);
	let up = branch.as_deref().and_then(|branch| git.upstream(branch));
	let (name, theirs) = match (values.as_slice(), up) {
		([], Some(up)) => {
			if up.remote != "." {
				fetch_from(git, &up.remote, &fetching)?;
			}
			let id = git
				.lookup(&up.track)?
				.ok_or_else(|| fatal(format_args!("couldn't find remote ref {}", short(&up.merge))))?;
			(format!("{}\t{}", short(&up.merge), up.remote), id)
		},
		([], None) => {
			let text = match &branch {
				Some(branch) => format!(
					"There is no tracking information for the current branch.\nPlease specify which \
					 branch you want to merge with.\nSee git-pull(1) for details.\n\n    git pull \
					 <remote> <branch>\n\nIf you wish to set tracking information for this branch you \
					 can do so with:\n\n    git branch --set-upstream-to=<remote>/<branch> {branch}\n\n"
				),
				None => String::from(
					"You are not currently on a branch.\nPlease specify which branch you want to merge \
					 with.\nSee git-pull(1) for details.\n\n    git pull <remote> <branch>\n\n",
				),
			};
			return Err(Die { code: 1, text });
		},
		([remote, rest @ ..], up) => {
			let from = match rest {
				[one] => (*one).to_owned(),
				[] => match up.filter(|up| up.remote == *remote) {
					Some(up) => short(&up.merge).to_owned(),
					None => return Err(fatal(format_args!("name the branch of '{remote}' to pull"))),
				},
				_ => return Err(fatal("this git pulls one branch at a time")),
			};
			fetching.specs = vec![from.as_str()];
			fetch_from(git, remote, &fetching)?;
			let text = std::fs::read_to_string(git.dir.join("FETCH_HEAD")).die()?;
			let id = text
				.split('\t')
				.next()
				.and_then(|hex| git.id(hex))
				.ok_or_else(|| fatal("nothing was fetched"))?;
			(format!("{from}\t{remote}"), id)
		},
	};
	let theirs = git.peel(theirs)?.1;
	if let Some(ours) = head.id()
		&& forward != Some(Forward::Only)
		&& !git.is_ancestor(ours, theirs)?
		&& !git.is_ancestor(theirs, ours)?
	{
		if rebase == Some(true) {
			return Err(fatal(
				"this git does not rebase; 'git pull --no-rebase' merges instead. Your branch was not \
				 changed",
			));
		}
		if !chosen {
			return Err(Die {
				code: 128,
				text: String::from(
					"hint: You have divergent branches and need to specify how to reconcile \
					 them.\nhint: Use one of these:\nhint:\nhint:   git pull --no-rebase  # \
					 merge\nhint:   git pull --ff-only    # fast-forward only\nhint:\nfatal: Need to \
					 specify how to reconcile divergent branches.\n",
				),
			});
		}
	}
	let (from, remote) = name.split_once('\t').unwrap_or((&name, ""));
	let of = match git.config.get(&format!("remote.{remote}.url")) {
		Some(url) => format!(" of {}", shown(url)),
		None if remote == "." => String::new(),
		None => format!(" of {}", shown(remote)),
	};
	let message = format!("Merge branch '{from}'{of}{}\n", merge::into(git)?);
	merge::join(git, theirs, &Request {
		forward: forward.unwrap_or(Forward::Allowed),
		message: Some(message),
		squash: false,
		commit: true,
		silent,
		stat: true,
		favor: Favor::None,
		unrelated: false,
		name: &theirs.to_string(),
		action: String::from("pull"),
	})
}

/// `git clone`.
pub fn clone(cx: &Cx<'_>, args: &mut Args<'_>) -> Res {
	let (mut bare, mut silent, mut branch, mut remote) = (false, false, None, "origin");
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("bare") => bare = true,
			Arg::Short('q') | Arg::Long("quiet") => silent = true,
			Arg::Short('b') | Arg::Long("branch") => branch = Some(args.value()?),
			Arg::Short('o') | Arg::Long("origin") => remote = args.value()?,
			Arg::Short('l') | Arg::Long("local" | "no-local" | "no-hardlinks" | "progress") => {},
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let (url, dest) = match values.as_slice() {
		[url] => (*url, None),
		[url, dest] => (*url, Some(*dest)),
		_ => return Err(fatal("You must specify a repository to clone.")),
	};
	let own = shown(url).rsplit(['/', ':']).next().unwrap_or(url);
	let name = match dest {
		Some(dest) => dest.to_owned(),
		None if bare => format!("{own}.git"),
		None => own.to_owned(),
	};
	let at = cx.path(&name);
	if std::fs::read_dir(&at).is_ok_and(|mut list| list.next().is_some()) || at.is_file() {
		return Err(fatal(format_args!(
			"destination path '{name}' already exists and is not an empty directory."
		)));
	}
	if !silent {
		err!(cx, "Cloning into {}'{name}'...\n", if bare { "bare repository " } else { "" });
	}
	// The other side first: nothing is made when it cannot be reached.
	let path = locate(cx, &cx.cwd, url)?;
	let head = visit(cx, &cx.cwd, url, |there| there.head())
		.map_err(|_| fatal(format_args!("repository '{url}' does not exist")))?;
	let made = !at.exists();
	let result = fill(cx, &at, &path, url, &head, (bare, branch, remote));
	if result.is_err() && made {
		let _ = std::fs::remove_dir_all(&at);
	}
	result?;
	if !silent {
		err!(cx, "done.\n");
	}
	Ok(())
}

/// Makes the clone of `path` in `at`.
fn fill(
	cx: &Cx<'_>,
	at: &Path,
	path: &Path,
	url: &str,
	head: &Head,
	(bare, branch, remote): (bool, Option<&str>, &str),
) -> Res {
	let current = match (branch, head) {
		(Some(branch), _) => branch.to_owned(),
		(None, Head::Branch { name, .. }) => short(name).to_owned(),
		(None, Head::Detached(_)) => String::from("main"),
	};
	std::fs::create_dir_all(at).die()?;
	let (dir, _) = git::create(at, &current, bare, "sha1")?;
	let inner = Cx::new(at.to_path_buf(), None, cx.env.clone());
	let found =
		Found { dir: dir.clone(), common: dir, root: (!bare).then(|| at.to_path_buf()) };
	{
		let new = Git::open_at(&inner, found.clone())?;
		// An absolute URL: the clone may be anywhere.
		let stored = if url.contains("://") {
			url.to_owned()
		} else {
			path
				.canonicalize()
				.unwrap_or_else(|_| path.to_path_buf())
				.display()
				.to_string()
		};
		config::set_local(&new, &format!("remote.{remote}.url"), Some(&stored))?;
		let spec = if bare {
			String::from("+refs/heads/*:refs/heads/*")
		} else {
			format!("+refs/heads/*:refs/remotes/{remote}/*")
		};
		config::set_local(&new, &format!("remote.{remote}.fetch"), Some(&spec))?;
	}
	let new = Git::open_at(&inner, found)?;
	fetch_from(&new, remote, &Fetch {
		prune:  false,
		tags:   Some(true),
		silent: true,
		specs:  Vec::new(),
	})?;
	if bare {
		return Ok(());
	}
	let track = format!("refs/remotes/{remote}/{current}");
	let Some(id) = new.lookup(&track)? else {
		if branch.is_some() {
			return Err(fatal(format_args!("Remote branch {current} not found in upstream {remote}")));
		}
		err!(cx, "warning: You appear to have cloned an empty repository.\n");
		return Ok(());
	};
	let work = Work::new(&new)?;
	let mut index = new.lock_index()?;
	work.force(&mut index, &new.tree(new.commit(id)?.tree)?)?;
	index.save(&new)?;
	new.advance(id, &format!("clone: from {url}"))?;
	branch::follow(&new, &current, &track, true)
}

/// `git ls-remote`.
pub fn ls_remote(cx: &Cx<'_>, args: &mut Args<'_>) -> Res {
	let (mut heads, mut tags) = (false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("heads" | "branches") => heads = true,
			Arg::Short('t') | Arg::Long("tags") => tags = true,
			Arg::Short('q') | Arg::Long("quiet" | "refs") | Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let name = values.first().copied().unwrap_or("origin");
	let (from, url) = match Git::open(cx) {
		Ok(git) => {
			let url = git
				.config
				.get(&format!("remote.{name}.url"))
				.unwrap_or(name)
				.to_owned();
			(base(&git).to_path_buf(), url)
		},
		Err(_) => (cx.cwd.clone(), name.to_owned()),
	};
	visit(cx, &from, &url, |there| {
		let all = !heads && !tags;
		if all && let Some(id) = there.head()?.id() {
			out!(cx, "{id}\tHEAD\n");
		}
		for r in there.refs("refs/")? {
			if all
				|| heads && r.name.starts_with("refs/heads/")
				|| tags && r.name.starts_with("refs/tags/")
			{
				out!(cx, "{}\t{}\n", r.id, r.name);
				if let Some((Kind::Tag, _)) = there.header(r.id) {
					out!(cx, "{}\t{}^{{}}\n", there.peel(r.id)?.1, r.name);
				}
			}
		}
		Ok(())
	})
}

/// `git remote`.
pub fn remote(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut loud, mut pushes, mut fetches) = (false, false, false);
	let mut values = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('v') | Arg::Long("verbose") => loud = true,
			Arg::Long("push") => pushes = true,
			Arg::Short('f') => fetches = true,
			Arg::Dashes => {},
			Arg::Value(value) => values.push(value),
			_ => return Err(args.unknown()),
		}
	}
	let mut remotes = git.config.subsections("remote", "url");
	remotes.sort_unstable();
	let exists = |name: &str| -> Res {
		if remotes.contains(&name) {
			Ok(())
		} else {
			Err(Die { code: 2, text: format!("error: No such remote '{name}'\n") })
		}
	};
	let url = |name: &str, push: bool| -> String {
		git.config
			.get(&format!("remote.{name}.pushurl"))
			.filter(|_| push)
			.or_else(|| git.config.get(&format!("remote.{name}.url")))
			.unwrap_or_default()
			.to_owned()
	};
	match values.as_slice() {
		[] => {
			for name in remotes {
				if loud {
					out!(
						git,
						"{name}\t{} (fetch)\n{name}\t{} (push)\n",
						url(name, false),
						url(name, true)
					);
				} else {
					out!(git, "{name}\n");
				}
			}
			Ok(())
		},
		["add", name, url] => {
			if remotes.contains(name) {
				return Err(Die { code: 3, text: format!("error: remote {name} already exists.\n") });
			}
			if !valid(&format!("refs/remotes/{name}/x")) {
				return Err(fatal(format_args!("'{name}' is not a valid remote name")));
			}
			config::set_local(git, &format!("remote.{name}.url"), Some(url))?;
			config::set_local(
				git,
				&format!("remote.{name}.fetch"),
				Some(&format!("+refs/heads/*:refs/remotes/{name}/*")),
			)?;
			if fetches {
				return Err(error(format_args!("added; now run git fetch {name}")));
			}
			Ok(())
		},
		["remove" | "rm", name] => {
			exists(name)?;
			for r in git.refs("refs/heads/")? {
				let branch = short(&r.name);
				if git.config.get(&format!("branch.{branch}.remote")) == Some(name) {
					config::set_local(git, &format!("branch.{branch}.remote"), None)?;
					config::set_local(git, &format!("branch.{branch}.merge"), None)?;
				}
			}
			for r in git.refs(&format!("refs/remotes/{name}/"))? {
				git.delete(&r.name)?;
			}
			config::move_section(git, &format!("remote.{name}"), None).map(drop)
		},
		["get-url", name] => {
			exists(name)?;
			out!(git, "{}\n", url(name, pushes));
			Ok(())
		},
		["set-url", name, url] => {
			exists(name)?;
			let key = if pushes { "pushurl" } else { "url" };
			config::set_local(git, &format!("remote.{name}.{key}"), Some(url))
		},
		[verb, ..] => Err(fatal(format_args!(
			"'git remote {verb}' is not available: this git knows add, remove, get-url and set-url. \
			 Nothing was changed"
		))),
	}
}

//! Repository automation over the git block's read engine and shared mutation
//! worker.

use std::{
	collections::HashSet,
	path::{Path, PathBuf},
	rc::Rc,
	time::{Duration, Instant},
};

use mlua::{AnyUserData, Lua, Table, UserData, UserDataMethods, Value};
use serde_json::{Value as Json, json};
use stencil_git::{
	GitConfig, Repo, blame,
	merge::{self, BinarySelection, ConflictKind, Diff3Side, MergeDoc, MergeHunk},
	model::{Change, Operation, Rev, ReviewSource, Scope, Snapshot, Working, WorkingFile, short},
	ops::Op,
	read,
	rebase::{RebaseMode, RebaseOperation, RebaseStep, reset_reword_or_squash_chain},
	repo::MergeSession,
	repos::{Opening, Place},
};

use super::{Caller, Shared, app_id, borrow, lua_id, resolve_spec};
use crate::{
	plugins::pending,
	reviews::{Lines, Side},
	session::{
		git::annotations::{Note, Set, Source, Tone, WorktreeSide},
		hosts,
	},
	view::{
		Tern,
		git::{
			self,
			review::{self, Showing},
		},
	},
};

/// The scoped repository API shared by plugins and Carly.
pub(super) struct GitCx<'a> {
	/// The window holding shared repository workers.
	pub(super) app:    Shared<'a>,
	/// The caller, determining the annotation owner namespace.
	pub(super) caller: Rc<Caller>,
}

impl UserData for GitCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("review", |lua, cx, pane: Value| {
			let app = borrow(&cx.app)?;
			let Some(id) =
				super::read::resolve(&app, pane)?.filter(|&id| hosts::host_of(id) == hosts::LOCAL)
			else {
				return Ok(None);
			};
			let Some(shown) = review::showing(&app, id) else {
				return Ok(None);
			};
			let lines = review::lines(&app, id, &shown);
			review_table(lua, shown, lines).map(Some)
		});
		methods.add_method("annotate", |_, cx, (first, second): (Value, Option<Table>)| {
			let (pane, spec) = match (first, second) {
				(Value::Table(spec), None) => (Value::Nil, spec),
				(pane, Some(spec)) => (pane, spec),
				_ => return Err(annotation_error("expected `(pane, spec)` or `(spec)`")),
			};
			let allow_owner = !matches!(cx.caller.as_ref(), Caller::Plugin(_));
			let owner = annotation_owner(cx.caller.as_ref(), &spec)?;
			let repo = annotation_repo(&spec)?;
			let set = annotations(&spec, allow_owner)?;
			let mut app = borrow(&cx.app)?;
			let Some(id) = resolve_local_git_pane(&app, pane)? else {
				return Ok(false);
			};
			if let Some(repo) = &repo
				&& !app.session.pane(id).is_some_and(|pane| {
					pane
						.git()
						.is_some_and(|git| Path::new(&*git.root.to_string_lossy()) == repo.as_path())
				}) {
				return Ok(false);
			}
			if let Some(guard) = &set.source
				&& !guard.matches(git::annotation_selection(&app, id))
			{
				return Ok(false);
			}
			let Some(pane) = app.session.pane_mut(id).filter(|pane| pane.git().is_some()) else {
				return Ok(false);
			};
			if pane.git_annotations.set(&owner, set) {
				app.session.version += 1;
			}
			Ok(true)
		});
		methods.add_method("conflicts", |lua, cx, target: Value| {
			let mut app = borrow(&cx.app)?;
			let dir = directory(&app, target)?;
			if let Some(repo) = app
				.session
				.repos
				.get(&Place::local(dir.clone()))
				.filter(|repo| repo.ready && !repo.snap.provisional)
			{
				let answer = conflicts_json(
					&repo.snap.working,
					repo.snap.operation.as_ref(),
					repo.merge.as_ref(),
				);
				return immediate_json(lua, &mut app, "git conflicts", answer);
			}
			background_dir(lua, &mut app, dir, Read::Conflicts)
		});
		methods.add_method("conflict", |lua, cx, (target, rel_path): (Value, String)| {
			if !in_worktree(&rel_path) {
				return Err(mlua::Error::runtime(
					"cx.git:conflict: `path` must be a literal repository-relative path",
				));
			}
			let mut app = borrow(&cx.app)?;
			let dir = directory(&app, target)?;
			if let Some(merge) = app
				.session
				.repos
				.get(&Place::local(dir.clone()))
				.and_then(|repo| repo.merge.as_ref())
				.filter(|merge| merge.path == rel_path)
				&& let Some(doc) = &merge.doc
			{
				let answer = conflict_doc_json(doc, merge.binary_selection);
				return immediate_json(lua, &mut app, "git conflict", answer);
			}
			background_dir(lua, &mut app, dir, Read::Conflict { path: rel_path })
		});
		methods.add_method(
			"blame",
			|lua, cx, (target, rel_path, opts): (Value, String, Option<Table>)| {
				if !in_worktree(&rel_path) {
					return Err(mlua::Error::runtime(
						"cx.git:blame: `path` must be a literal repository-relative path",
					));
				}
				let from_line = option::<u32>(opts.as_ref(), "from_line")?;
				let to_line = option::<u32>(opts.as_ref(), "to_line")?;
				if from_line == Some(0) {
					return Err(mlua::Error::runtime("cx.git:blame: `from_line` must be >= 1"));
				}
				if to_line == Some(0) {
					return Err(mlua::Error::runtime("cx.git:blame: `to_line` must be >= 1"));
				}
				if let (Some(from), Some(to)) = (from_line, to_line)
					&& from > to
				{
					return Err(mlua::Error::runtime(
						"cx.git:blame: `from_line` must not exceed `to_line`",
					));
				}
				let limit = option::<usize>(opts.as_ref(), "limit")?;
				if limit == Some(0) {
					return Err(mlua::Error::runtime("cx.git:blame: `limit` must be >= 1"));
				}
				let limit = limit.unwrap_or(DEFAULT_BLAME_RANGES).min(MAX_BLAME_RANGES);
				let rev = option::<String>(opts.as_ref(), "rev")?;
				background(lua, cx, target, Read::Blame {
					path: rel_path,
					rev,
					from_line,
					to_line,
					limit,
				})
			},
		);
		methods.add_method("propose_commit", |_, cx, (pane, spec): (Value, Table)| {
			let draft = parse_commit_proposal(&spec)?;
			let mut app = borrow(&cx.app)?;
			let Some(id) = resolve_local_git_pane(&app, pane)? else {
				return Ok(false);
			};
			let Some(repo) = git::repo_mut(&mut app, id) else {
				return Ok(false);
			};
			if !repo.propose_message(draft.summary, draft.body, draft.amend) {
				return Err(proposal_error(
					"propose_commit",
					"the user is writing a commit message there; ask them to clear it first",
				));
			}
			app.render();
			Ok(true)
		});
		methods.add_method("propose_rebase", |lua, cx, (pane, spec): (Value, Table)| {
			let draft = parse_rebase_proposal(&spec)?;
			let mut app = borrow(&cx.app)?;
			let Some(id) = resolve_local_git_pane(&app, pane)? else {
				return immediate_json(lua, &mut app, "git rebase plan", json!(false));
			};
			let session = open_rebase_proposal(&mut app, id, &draft)
				.map_err(|why| proposal_error("propose_rebase", &why))?;
			app.render();
			pending::hold(lua, &mut app, "git rebase plan", Some(deadline()), move |app, _| {
				let closed = || Some(Err(String::from("the plan was closed or could not be read")));
				let Some(repo) = git::repo_mut(app, id) else {
					return closed();
				};
				let Some(plan) = repo.rebase.as_ref().filter(|r| r.session_id == session) else {
					return closed();
				};
				if plan.loading {
					return None;
				}
				let steps = if draft.mode == RebaseMode::Rebase && !linear(&repo.snap, &plan.steps) {
					Err(String::from("a merge lies after the base, which a rebase would flatten"))
				} else {
					proposed_steps(&plan.steps, &draft.steps)
				};
				let steps = match steps {
					Ok(steps) => steps,
					Err(why) => {
						repo.cancel_rebase();
						app.render();
						return Some(Err(why));
					},
				};
				repo.edit_rebase(|plan| {
					plan.steps = steps;
					plan.version += 1;
				});
				app.render();
				Some(Ok(json!(true)))
			})
		});
		methods.add_method("repo", |lua, cx, target: Value| background(lua, cx, target, Read::Repo));
		methods.add_method("status", |lua, cx, repo: Value| background(lua, cx, repo, Read::Status));
		methods.add_method("log", |lua, cx, (repo, opts): (Value, Option<Table>)| {
			let limit = option::<usize>(opts.as_ref(), "limit")?.unwrap_or(50);
			if limit > stencil_git::repo::MAX_LIMIT {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_git.git_log_limit_must_be_at_most").into_owned(),
				));
			}
			background(lua, cx, repo, Read::Log { limit, path: option(opts.as_ref(), "path")? })
		});
		methods.add_method("diff", |lua, cx, (repo, opts): (Value, Option<Table>)| {
			let rev: Option<String> = option(opts.as_ref(), "rev")?;
			let staged = option::<bool>(opts.as_ref(), "staged")?.unwrap_or(false);
			if staged && rev.is_some() {
				return Err(mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_git.git_diff_takes_staged_or_rev_not")
						.into_owned(),
				));
			}
			background(lua, cx, repo, Read::Diff { path: option(opts.as_ref(), "path")?, rev, staged })
		});
		methods
			.add_method("branches", |lua, cx, repo: Value| background(lua, cx, repo, Read::Branches));
		methods.add_method("stage", |lua, cx, (repo, paths): (Value, Vec<String>)| {
			mutate(lua, cx, repo, Op::Stage(paths))
		});
		methods.add_method("unstage", |lua, cx, (repo, paths): (Value, Vec<String>)| {
			mutate(lua, cx, repo, Op::Unstage(paths))
		});
		methods.add_method(
			"commit",
			|lua, cx, (repo, message, opts): (Value, String, Option<Table>)| {
				let (summary, body) = message.split_once('\n').unwrap_or((&message, ""));
				mutate(lua, cx, repo, Op::Commit {
					summary:   summary.to_owned(),
					body:      body.trim_start_matches('\n').to_owned(),
					amend:     option::<bool>(opts.as_ref(), "amend")?.unwrap_or(false),
					push:      false,
					no_verify: option::<bool>(opts.as_ref(), "no_verify")?.unwrap_or(false),
					gpg_sign:  option::<bool>(opts.as_ref(), "gpg_sign")?,
				})
			},
		);
		methods.add_method(
			"checkout",
			|lua, cx, (repo, name, opts): (Value, String, Option<Table>)| {
				let op = if option::<bool>(opts.as_ref(), "detached")?.unwrap_or(false) {
					Op::CheckoutDetached(name)
				} else {
					Op::Checkout(name)
				};
				mutate(lua, cx, repo, op)
			},
		);
		methods.add_method(
			"create_branch",
			|lua, cx, (repo, name, opts): (Value, String, Option<Table>)| {
				mutate(lua, cx, repo, Op::CreateBranch { name, at: option(opts.as_ref(), "at")? })
			},
		);
		methods.add_method("stash_push", |lua, cx, (repo, opts): (Value, Option<Table>)| {
			mutate(lua, cx, repo, Op::Stash(option(opts.as_ref(), "message")?))
		});
		methods.add_method("stash_pop", |lua, cx, (repo, opts): (Value, Option<Table>)| {
			mutate(lua, cx, repo, Op::StashPop(option::<usize>(opts.as_ref(), "index")?.unwrap_or(0)))
		});
		methods.add_method("open", |lua, cx, (repo, opts): (Value, Option<Table>)| {
			let mut app = borrow(&cx.app)?;
			let dir = Place::local(directory(&app, repo)?);
			let how =
				option::<String>(opts.as_ref(), "how")?.unwrap_or_else(|| String::from("default"));
			let how = crate::plugins::how(&how, app.session.focus_id()).ok_or_else(|| {
				mlua::Error::runtime(
					stencil_i18n::tr!("cli.plugins_cx_git.unknown_git_block_placement").into_owned(),
				)
			})?;
			pending::hold(lua, &mut app, "git open", Some(deadline()), move |app, _| {
				match app.session.repos.open(&dir) {
					Opening::Finding => None,
					Opening::Failed(error) => Some(Err(error)),
					Opening::Open(root) => {
						let id = app.session.new_git(root, how);
						app.render();
						Some(Ok(json!(lua_id(id))))
					},
				}
			})
		});
	}
}

const NOTES_MAX: usize = 256;
const FILES_MAX: usize = 512;

fn annotation_error(why: &str) -> mlua::Error {
	mlua::Error::runtime(format!("cx.git:annotate: {why}"))
}

fn fields(table: &Table, allowed: &[&str]) -> mlua::Result<()> {
	for entry in table.pairs::<Value, Value>() {
		let (key, _) = entry?;
		let Value::String(key) = key else {
			return Err(annotation_error("field names must be strings"));
		};
		let key = key.to_str()?;
		if !allowed.contains(&key.as_ref()) {
			return Err(annotation_error(&format!("unknown field {key:?}")));
		}
	}
	Ok(())
}

fn text(value: Value, field: &str, max: usize) -> mlua::Result<mlua::LuaString> {
	match value {
		Value::String(s) if s.as_bytes().len() <= max => Ok(s),
		_ => Err(annotation_error(&format!("`{field}` must be a string of at most {max} bytes"))),
	}
}

/// Whether `path` names a file inside a repository's working tree.
fn in_worktree(path: &str) -> bool {
	!path.contains('\0')
		&& !Path::new(path).is_absolute()
		&& path
			.split('/')
			.all(|part| !matches!(part, "" | "." | "..") && !part.eq_ignore_ascii_case(".git"))
}

fn path(value: Value) -> mlua::Result<String> {
	let value = text(value, "path", 4096)?;
	let path = value.to_str()?;
	if !in_worktree(&path) {
		return Err(annotation_error("paths must be literal repository-relative Git paths"));
	}
	Ok(path.to_owned())
}

fn table(value: Value, field: &str) -> mlua::Result<Option<Table>> {
	match value {
		Value::Nil => Ok(None),
		Value::Table(table) => Ok(Some(table)),
		_ => Err(annotation_error(&format!("`{field}` must be a table"))),
	}
}

/// The repository a replacement is for. Moving a pane to another one drops
/// its notes, so only the call itself has to be checked against it.
fn annotation_repo(spec: &Table) -> mlua::Result<Option<PathBuf>> {
	let repo = match spec.raw_get::<Value>("repo")? {
		Value::Nil => return Ok(None),
		value => text(value, "repo", 4096)?,
	};
	let repo = PathBuf::from(&*repo.to_str()?);
	if !repo.is_absolute() {
		return Err(annotation_error("`repo` must be the absolute path of a repository's root"));
	}
	Ok(Some(repo))
}

fn annotation_source(spec: &Table) -> mlua::Result<Source> {
	let name = |field: &str| {
		let value = text(spec.raw_get(field)?, field, 4096)?;
		let name = value.to_str()?;
		if name.trim().is_empty() || !single_line(&name) {
			return Err(annotation_error(&format!("`{field}` must be a nonblank single line")));
		}
		Ok(name.to_owned())
	};
	let kind = text(spec.raw_get("kind")?, "kind", 8)?;
	match kind.to_str()?.as_ref() {
		"worktree" => {
			fields(spec, &["kind", "side"])?;
			let side = match spec.raw_get::<Value>("side")? {
				Value::Nil => None,
				value => Some(match text(value, "side", 8)?.to_str()?.as_ref() {
					"staged" => WorktreeSide::Staged,
					"unstaged" => WorktreeSide::Unstaged,
					_ => return Err(annotation_error("worktree `side` must be `staged` or `unstaged`")),
				}),
			};
			Ok(Source::Worktree(side))
		},
		"commit" => {
			fields(spec, &["kind", "commit"])?;
			Ok(Source::Commit(name("commit")?))
		},
		"range" => {
			fields(spec, &["kind", "oldest", "newest"])?;
			Ok(Source::Range { oldest: name("oldest")?, newest: name("newest")? })
		},
		"branch" => {
			fields(spec, &["kind", "tip", "base"])?;
			let base = match spec.raw_get::<Value>("base")? {
				Value::Nil => None,
				_ => Some(name("base")?),
			};
			Ok(Source::Branch { tip: name("tip")?, base })
		},
		_ => Err(annotation_error("source `kind` must be `worktree`, `commit`, `range` or `branch`")),
	}
}

fn line(value: Value, field: &str) -> mlua::Result<u32> {
	match value {
		Value::Integer(n) => u32::try_from(n).ok().filter(|&n| n != 0),
		Value::Number(n) if (1.0..=f64::from(u32::MAX)).contains(&n) && n.fract() == 0.0 => {
			Some(n as u32)
		},
		_ => None,
	}
	.ok_or_else(|| {
		annotation_error(&format!("`{field}` must be a positive whole number up to 4294967295"))
	})
}

fn single_line(text: &str) -> bool {
	!text
		.chars()
		.any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

/// Default maximum blame ranges returned by `cx.git:blame`.
const DEFAULT_BLAME_RANGES: usize = 500;
/// Hard ceiling on blame ranges returned by `cx.git:blame`.
const MAX_BLAME_RANGES: usize = 2000;
/// Maximum steps accepted in one `cx.git:propose_rebase` draft plan.
const MAX_REBASE_STEPS: usize = 512;

/// Derives the annotation owner namespace for `caller`. Plugins are strictly
/// isolated to their own id; agent/Carly callers use `"agent:carly"` or a
/// validated `"agent:<name>"` namespace.
fn annotation_owner(caller: &Caller, spec: &Table) -> mlua::Result<String> {
	match caller {
		Caller::Plugin(owner) => {
			if !matches!(spec.raw_get::<Value>("owner")?, Value::Nil) {
				return Err(annotation_error("plugins cannot override `owner`"));
			}
			Ok(owner.clone())
		},
		Caller::Carly { .. } => match spec.raw_get::<Value>("owner")? {
			Value::Nil => Ok(String::from("agent:carly")),
			value => {
				let raw = text(value, "owner", 64)?;
				let name = raw.to_str()?;
				let name = name.trim();
				if name.is_empty() || !single_line(name) {
					return Err(annotation_error("`owner` must be a nonblank single line"));
				}
				if let Some(suffix) = name.strip_prefix("agent:") {
					let suffix = suffix.trim();
					if suffix.is_empty() {
						return Err(annotation_error(
							"`owner` must include a nonblank name after `agent:`",
						));
					}
					Ok(format!("agent:{suffix}"))
				} else {
					Ok(format!("agent:{name}"))
				}
			},
		},
	}
}

/// Resolves a local Git pane id for annotations and draft proposals
/// (`annotate`, `propose_commit`, `propose_rebase`). When `pane` is `nil`,
/// falls back to the focused or newest open local Git pane.
fn resolve_local_git_pane(app: &Tern, pane: Value) -> mlua::Result<Option<u64>> {
	if matches!(pane, Value::Nil) {
		let ok = |p: &crate::session::Pane| hosts::host_of(p.id) == hosts::LOCAL && p.git().is_some();
		if let Some(focused) = app.session.focused()
			&& ok(focused)
		{
			return Ok(Some(focused.id));
		}
		if let Some(tab) = app.session.focus_id().and_then(|id| app.session.tab_of(id))
			&& let Some(p) = app
				.session
				.panes
				.iter()
				.rev()
				.find(|p| ok(p) && app.session.tab_of(p.id) == Some(tab))
		{
			return Ok(Some(p.id));
		}
		return Ok(app.session.panes.iter().rev().find(|p| ok(p)).map(|p| p.id));
	}
	Ok(super::read::resolve(app, pane)?
		.filter(|&id| hosts::host_of(id) == hosts::LOCAL)
		.filter(|&id| app.session.pane(id).is_some_and(|p| p.git().is_some())))
}

fn tone(value: Value) -> mlua::Result<Tone> {
	if value.is_nil() {
		return Ok(Tone::Info);
	}
	match text(value, "tone", 7)?.to_str()?.as_ref() {
		"info" => Ok(Tone::Info),
		"warning" => Ok(Tone::Warning),
		"error" => Ok(Tone::Error),
		"success" => Ok(Tone::Success),
		_ => Err(annotation_error("`tone` must be `info`, `warning`, `error` or `success`")),
	}
}

/// Decode a whole replacement before touching the pane. Read raw table
/// entries so metatables cannot add fields or disguise a sparse array.
fn annotations(spec: &Table, allow_owner: bool) -> mlua::Result<Set> {
	let allowed: &[&str] = if allow_owner {
		&["repo", "source", "notes", "files", "clear", "owner"]
	} else {
		&["repo", "source", "notes", "files", "clear"]
	};
	fields(spec, allowed)?;
	let clear = match spec.raw_get::<Value>("clear")? {
		Value::Nil => false,
		Value::Boolean(b) => b,
		_ => return Err(annotation_error("`clear` must be a boolean")),
	};
	let source = table(spec.raw_get("source")?, "source")?
		.as_ref()
		.map(annotation_source)
		.transpose()?;
	let mut set = Set { source, ..Set::default() };
	if clear {
		let has_notes = table(spec.raw_get("notes")?, "notes")?
			.is_some_and(|t| t.pairs::<Value, Value>().next().is_some());
		let has_files = table(spec.raw_get("files")?, "files")?
			.is_some_and(|t| t.pairs::<Value, Value>().next().is_some());
		if has_notes || has_files {
			return Err(annotation_error("`clear = true` cannot be combined with notes or files"));
		}
		return Ok(set);
	}
	if let Some(notes) = table(spec.raw_get("notes")?, "notes")? {
		let (mut count, mut last) = (0, 0);
		for entry in notes.pairs::<Value, Value>() {
			let (index, _) = entry?;
			let Value::Integer(index) = index else {
				return Err(annotation_error("`notes` must be a dense array"));
			};
			if !(1..=NOTES_MAX as mlua::Integer).contains(&index) {
				return Err(annotation_error("`notes` must be a dense array of at most 256 notes"));
			}
			last = last.max(index as usize);
			count += 1;
		}
		if count != last {
			return Err(annotation_error("`notes` must be a dense array"));
		}
		for index in 1..=count {
			let Some(note) = table(notes.raw_get(index)?, "note")? else {
				return Err(annotation_error("`notes` must be a dense array"));
			};
			fields(&note, &["path", "id", "side", "from", "to", "quote", "title", "text", "tone"])?;
			let path = path(note.raw_get("path")?)?;
			let id = text(note.raw_get("id")?, "id", 128)?;
			let id = id.to_str()?.to_owned();
			if id.is_empty() {
				return Err(annotation_error("note ids must be nonempty and unique"));
			}
			let side = text(note.raw_get("side")?, "side", 3)?;
			let side = match side.to_str()?.as_ref() {
				"old" => Side::Old,
				"new" => Side::New,
				_ => return Err(annotation_error("`side` must be `old` or `new`")),
			};
			let from = match note.raw_get::<Value>("from")? {
				Value::Nil => None,
				value => Some(line(value, "from")?),
			};
			let line = line(note.raw_get("to")?, "to")?;
			if from.is_some_and(|from| from > line) {
				return Err(annotation_error("`from` must not be after `to`"));
			}
			let title = match note.raw_get::<Value>("title")? {
				Value::Nil => None,
				value => {
					let title = text(value, "title", 200)?;
					let title = title.to_str()?;
					if !single_line(&title) {
						return Err(annotation_error(
							"`title` must be a single line without control characters",
						));
					}
					Some(title.to_owned())
				},
			};
			let quote = match note.raw_get::<Value>("quote")? {
				Value::Nil => None,
				value => {
					let quote = text(value, "quote", 4096)?;
					let quote = quote.to_str()?;
					if quote.contains(['\r', '\n']) {
						return Err(annotation_error("`quote` must be one line"));
					}
					Some(quote.to_owned())
				},
			};
			let tone = tone(note.raw_get("tone")?)?;
			let text = text(note.raw_get("text")?, "text", 2048)?;
			let text = text.to_str()?;
			if text.trim().is_empty() {
				return Err(annotation_error("note text must not be blank"));
			}
			set.notes.entry(path).or_default().push(Note {
				id,
				side,
				line,
				from,
				quote,
				title,
				text: text.to_owned(),
				tone,
			});
		}
		let mut ids = HashSet::with_capacity(count);
		if set
			.notes
			.values()
			.flatten()
			.any(|note| !ids.insert(note.id.as_str()))
		{
			return Err(annotation_error("note ids must be nonempty and unique"));
		}
	}
	if let Some(files) = table(spec.raw_get("files")?, "files")? {
		for entry in files.pairs::<Value, Value>() {
			if set.files.len() == FILES_MAX {
				return Err(annotation_error("`files` can have at most 512 badges"));
			}
			let (key, fields_value) = entry?;
			let path = path(key)?;
			let Value::Table(file) = fields_value else {
				return Err(annotation_error("each `files` value must be a table with a `badge`"));
			};
			fields(&file, &["badge", "tone"])?;
			let badge = text(file.raw_get("badge")?, "badge", 8 * 4)?;
			let badge = badge.to_str()?;
			if badge.is_empty() || badge.chars().count() > 8 || !single_line(&badge) {
				return Err(annotation_error(
					"badges must have 1–8 characters and no control characters",
				));
			}
			set.files
				.insert(path, (badge.to_owned(), tone(file.raw_get("tone")?)?));
		}
	}
	Ok(set)
}

/// A typed option from a Lua options table.
fn option<T: mlua::FromLua>(opts: Option<&Table>, key: &str) -> mlua::Result<Option<T>> {
	opts.map_or(Ok(None), |opts| opts.get(key))
}

/// Resolves a repo descriptor, local pane id/spec, or path without running git.
fn directory(app: &Tern, target: Value) -> mlua::Result<PathBuf> {
	let pane = |id| {
		if hosts::host_of(id) != hosts::LOCAL {
			return Err(mlua::Error::runtime(
				stencil_i18n::tr!("cli.plugins_cx_git.git_operates_on_local_repositories").into_owned(),
			));
		}
		let pane = app.session.pane(id).ok_or_else(|| {
			mlua::Error::runtime(stencil_i18n::tr!("cli.plugins_cx_git.git_no_such_pane").into_owned())
		})?;
		Ok(pane
			.git()
			.map_or_else(|| pane.dir.path.clone(), |g| g.root.clone()))
	};
	match target {
		Value::Integer(id) => pane(app_id(id)),
		Value::Number(id)
			if id.is_finite() && id.fract() == 0.0 && id >= 0.0 && id <= (1u64 << 53) as f64 =>
		{
			pane(app_id(id as i64))
		},
		Value::Table(repo) => directory(app, Value::String(repo.get::<mlua::LuaString>("root")?)),
		Value::String(text) => {
			let text = text.to_str()?;
			if let Some(id) = resolve_spec(&app.session, &text) {
				return pane(id);
			}
			if text.starts_with('@') || text.is_empty() {
				return Err(mlua::Error::runtime(stencil_i18n::tr!(
					"cli.plugins_cx_git.git_no_repository_or_pane",
					text = stencil_i18n::Arg::display(&text),
				)));
			}
			let path = PathBuf::from(text.as_ref());
			if path.is_absolute() {
				Ok(path)
			} else {
				if app
					.session
					.focused()
					.is_some_and(|p| hosts::host_of(p.id) != hosts::LOCAL)
				{
					return Err(mlua::Error::runtime(
						stencil_i18n::tr!("cli.plugins_cx_git.relative_git_paths_need_a_local_pane")
							.into_owned(),
					));
				}
				let base = app
					.session
					.focused()
					.map_or_else(|| app.session.start_dir(), |p| p.dir.path.clone());
				Ok(base.join(path))
			}
		},
		_ => Err(mlua::Error::runtime(
			stencil_i18n::tr!("cli.plugins_cx_git.git_expects_a_repository_path_pane_id").into_owned(),
		)),
	}
}

/// Validated draft commit composer state for `cx.git:propose_commit`.
struct CommitProposal {
	summary: String,
	body:    String,
	amend:   bool,
}

fn proposal_error(method: &str, why: &str) -> mlua::Error {
	mlua::Error::runtime(format!("cx.git:{method}: {why}"))
}

fn check_fields(table: &Table, method: &str, allowed: &[&str]) -> mlua::Result<()> {
	for entry in table.pairs::<Value, Value>() {
		let (key, _) = entry?;
		let Value::String(key) = key else {
			return Err(proposal_error(method, "field names must be strings"));
		};
		let key = key.to_str()?;
		if !allowed.contains(&key.as_ref()) {
			return Err(proposal_error(method, &format!("unknown field {key:?}")));
		}
	}
	Ok(())
}

fn parse_commit_proposal(spec: &Table) -> mlua::Result<CommitProposal> {
	check_fields(spec, "propose_commit", &["summary", "body", "amend"])?;
	let summary = match spec.raw_get::<Value>("summary")? {
		Value::String(s) if s.as_bytes().len() <= 4096 => s.to_str()?.to_owned(),
		_ => {
			return Err(proposal_error(
				"propose_commit",
				"`summary` must be a string of at most 4096 bytes",
			));
		},
	};
	if summary.trim().is_empty() || !single_line(&summary) {
		return Err(proposal_error("propose_commit", "`summary` must be a nonblank single line"));
	}
	let body = match spec.raw_get::<Value>("body")? {
		Value::Nil => String::new(),
		Value::String(s) if s.as_bytes().len() <= 65_536 => s.to_str()?.to_owned(),
		_ => {
			return Err(proposal_error(
				"propose_commit",
				"`body` must be a string of at most 65536 bytes",
			));
		},
	};
	let amend = match spec.raw_get::<Value>("amend")? {
		Value::Nil => false,
		Value::Boolean(b) => b,
		_ => return Err(proposal_error("propose_commit", "`amend` must be a boolean")),
	};
	Ok(CommitProposal { summary, body, amend })
}

struct ProposedStep {
	sha:       String,
	operation: RebaseOperation,
	message:   Option<String>,
}

struct RebaseProposal {
	mode:       RebaseMode,
	onto:       Option<String>,
	/// `None`: as Settings › Git has it.
	auto_stash: Option<bool>,
	steps:      Vec<ProposedStep>,
}

fn parse_rebase_proposal(spec: &Table) -> mlua::Result<RebaseProposal> {
	check_fields(spec, "propose_rebase", &["onto", "steps", "mode", "auto_stash"])?;
	let mode = match spec.raw_get::<Value>("mode")? {
		Value::Nil => RebaseMode::Rebase,
		Value::String(s) => match s.to_str()?.as_ref() {
			"rebase" => RebaseMode::Rebase,
			"cherry-pick" => RebaseMode::CherryPick,
			_ => {
				return Err(proposal_error(
					"propose_rebase",
					"`mode` must be `rebase` or `cherry-pick`",
				));
			},
		},
		_ => return Err(proposal_error("propose_rebase", "`mode` must be a string")),
	};
	let onto = match spec.raw_get::<Value>("onto")? {
		Value::Nil => None,
		Value::String(s) if s.as_bytes().len() <= 4096 => {
			let onto = s.to_str()?;
			if onto.trim().is_empty() || !single_line(&onto) {
				return Err(proposal_error("propose_rebase", "`onto` must be a nonblank single line"));
			}
			Some(onto.to_owned())
		},
		_ => return Err(proposal_error("propose_rebase", "`onto` must be a string")),
	};
	let auto_stash = match spec.raw_get::<Value>("auto_stash")? {
		Value::Nil => None,
		Value::Boolean(b) => Some(b),
		_ => return Err(proposal_error("propose_rebase", "`auto_stash` must be a boolean")),
	};
	let Value::Table(steps_tbl) = spec.raw_get::<Value>("steps")? else {
		return Err(proposal_error("propose_rebase", "`steps` must be a non-empty array"));
	};
	let (mut count, mut last) = (0usize, 0usize);
	for entry in steps_tbl.pairs::<Value, Value>() {
		let (index, _) = entry?;
		let Value::Integer(index) = index else {
			return Err(proposal_error("propose_rebase", "`steps` must be a dense array"));
		};
		if !(1..=MAX_REBASE_STEPS as mlua::Integer).contains(&index) {
			return Err(proposal_error(
				"propose_rebase",
				"`steps` must be a dense array of at most 512 steps",
			));
		}
		last = last.max(index as usize);
		count += 1;
	}
	if count == 0 || count != last {
		return Err(proposal_error("propose_rebase", "`steps` must be a non-empty dense array"));
	}
	let mut steps = Vec::with_capacity(count);
	let mut non_drop_seen = false;
	for index in 1..=count {
		let Value::Table(row) = steps_tbl.raw_get::<Value>(index)? else {
			return Err(proposal_error("propose_rebase", "each step must be a table"));
		};
		check_fields(&row, "propose_rebase", &["sha", "action", "message"])?;
		let sha = match row.raw_get::<Value>("sha")? {
			Value::String(s)
				if (4..=64).contains(&s.as_bytes().len())
					&& s.as_bytes().iter().all(u8::is_ascii_hexdigit) =>
			{
				s.to_str()?.to_ascii_lowercase()
			},
			_ => return Err(proposal_error("propose_rebase", "`sha` must be a commit id")),
		};
		let operation = match row.raw_get::<Value>("action")? {
			Value::Nil => RebaseOperation::Pick,
			Value::String(s) => match s.to_str()?.as_ref() {
				"pick" => RebaseOperation::Pick,
				"reword" => RebaseOperation::Reword,
				"squash" => RebaseOperation::Squash,
				"drop" => RebaseOperation::Drop,
				_ => {
					return Err(proposal_error(
						"propose_rebase",
						"`action` must be `pick`, `reword`, `squash` or `drop`",
					));
				},
			},
			_ => return Err(proposal_error("propose_rebase", "`action` must be a string")),
		};
		let message = match row.raw_get::<Value>("message")? {
			Value::Nil => None,
			Value::String(s) if s.as_bytes().len() <= 65_536 => {
				let msg = s.to_str()?;
				if msg.trim().is_empty() {
					return Err(proposal_error("propose_rebase", "`message` must not be blank"));
				}
				Some(msg.to_owned())
			},
			_ => return Err(proposal_error("propose_rebase", "`message` must be a string")),
		};
		if operation == RebaseOperation::Squash && !non_drop_seen {
			return Err(proposal_error("propose_rebase", "cannot squash the first non-drop step"));
		}
		if !operation.is_drop() {
			non_drop_seen = true;
		}
		steps.push(ProposedStep { sha, operation, message });
	}
	if !non_drop_seen {
		return Err(proposal_error("propose_rebase", "at least one non-drop step is required"));
	}
	Ok(RebaseProposal { mode, onto, auto_stash, steps })
}

/// Opens git block `id`'s rebase panel on the commits `draft` covers, as the
/// user would, and returns its session: git lists them with their whole
/// messages, and [`proposed_steps`] then lays the draft over them. The user
/// starts it or not.
fn open_rebase_proposal(app: &mut Tern, id: u64, draft: &RebaseProposal) -> Result<u64, String> {
	let auto_stash = draft
		.auto_stash
		.unwrap_or(app.session.settings.git.auto_stash_on_rebase);
	let unsaved =
		git::root(app, id).is_some_and(|root| git::editor::dirty_block_for(app, &root).is_some());
	if unsaved {
		return Err(String::from("a file edited there has unsaved changes"));
	}
	let repo = git::repo_mut(app, id)
		.filter(|repo| repo.ready && !repo.snap.provisional)
		.ok_or("the repository is still loading")?;
	if repo.rebase.is_some() {
		return Err(String::from("another plan is open there; ask the user to close it first"));
	}
	if repo.snap.operation.is_some() {
		return Err(String::from("a merge, rebase or cherry-pick is in progress there"));
	}
	match draft.mode {
		RebaseMode::CherryPick => {
			repo.start_interactive_cherry_pick(draft.steps.iter().map(|s| s.sha.clone()).collect());
		},
		RebaseMode::Rebase => {
			let base = match &draft.onto {
				Some(onto) => Some(onto.clone()),
				// The parent of the oldest commit named (`None`: it is a root).
				None => repo
					.snap
					.commits
					.iter()
					.rev()
					.find(|c| draft.steps.iter().any(|s| c.id.starts_with(&s.sha)))
					.ok_or("none of the commits is in the history loaded there; name `onto`")?
					.parents
					.first()
					.cloned(),
			};
			let label = base.as_deref().map_or_else(
				|| String::from("root"),
				|base| {
					repo
						.snap
						.branches
						.iter()
						.find(|b| b.name == base || b.target == base)
						.map_or_else(
							|| {
								let id = base.len() == 40 && base.bytes().all(|b| b.is_ascii_hexdigit());
								let shown = if id { short(base) } else { base };
								shown.to_owned()
							},
							|b| b.name.clone(),
						)
				},
			);
			repo.start_interactive_rebase(base, label, auto_stash);
		},
	}
	repo
		.rebase
		.as_ref()
		.map(|plan| plan.session_id)
		.ok_or_else(|| String::from("the plan could not be opened"))
}

/// Whether the commits `listed` from a base to `HEAD` follow one another: git
/// lists none of the merges between, and a rebase leaves them out.
fn linear(snap: &Snapshot, listed: &[RebaseStep]) -> bool {
	let mut below: Option<&str> = None;
	for step in listed {
		let Some(commit) = snap.commits.iter().find(|c| c.id == step.sha) else {
			return false;
		};
		if commit.parents.len() > 1
			|| below.is_some_and(|below| commit.parents.first().map(String::as_str) != Some(below))
		{
			return false;
		}
		below = Some(&step.sha);
	}
	below == snap.head.oid()
}

/// The steps of the plan git listed as `proposed` orders and changes them.
///
/// Every commit listed has to be named, since one left out of a rebase is
/// dropped from the branch: a proposal says so with `drop`.
fn proposed_steps(
	listed: &[RebaseStep],
	proposed: &[ProposedStep],
) -> Result<Vec<RebaseStep>, String> {
	let mut rest = listed.to_vec();
	let mut steps = Vec::with_capacity(rest.len());
	for want in proposed {
		let at = rest
			.iter()
			.position(|step| step.sha.starts_with(&want.sha))
			.ok_or_else(|| {
				format!("{} is named twice or is not one of the commits after the base", want.sha)
			})?;
		let mut step = rest.remove(at);
		step.operation = want.operation;
		if want.operation == RebaseOperation::Reword {
			step.message = Some(
				want
					.message
					.clone()
					.unwrap_or_else(|| step.original_message.clone()),
			);
		}
		steps.push(step);
	}
	if let Some(missing) = rest.first() {
		return Err(format!(
			"`steps` leaves out {} commits after the base, {} first; name them all, with `action = \
			 \"drop\"` for those to remove",
			rest.len(),
			short(&missing.sha),
		));
	}
	// The panel's rule: a commit others are squashed into is a `Reword` with
	// the messages joined, unless the proposal wrote its own.
	for idx in 0..steps.len() {
		if steps[idx].operation == RebaseOperation::Squash
			&& let Some(prev) = stencil_git::rebase::next_non_drop_index(&steps, idx, -1)
			&& steps[prev].operation == RebaseOperation::Pick
		{
			steps[prev].operation = RebaseOperation::Reword;
			reset_reword_or_squash_chain(&mut steps, prev);
		}
	}
	Ok(steps)
}

/// Bounds repository discovery and worker startup, not the git mutation itself.
fn deadline() -> Instant {
	Instant::now() + Duration::from_secs(120)
}

/// One background read through the git block engine.
enum Read {
	Repo,
	Status,
	Log {
		limit: usize,
		path:  Option<String>,
	},
	Diff {
		path:   Option<String>,
		rev:    Option<String>,
		staged: bool,
	},
	Branches,
	Conflicts,
	Conflict {
		path: String,
	},
	Blame {
		path:      String,
		rev:       Option<String>,
		from_line: Option<u32>,
		to_line:   Option<u32>,
		limit:     usize,
	},
}

/// Returns an already-settled awaitable from in-memory data with zero worker
/// threads or subprocesses.
fn immediate_json(
	lua: &Lua,
	app: &mut Tern,
	kind: &'static str,
	value: Json,
) -> mlua::Result<AnyUserData> {
	let mut value = Some(value);
	pending::hold(lua, app, kind, None, move |_, _| value.take().map(Ok))
}

/// Runs a potentially expensive read off the window thread.
fn background(
	lua: &Lua,
	cx: &GitCx<'_>,
	target: Value,
	request: Read,
) -> mlua::Result<AnyUserData> {
	let mut app = borrow(&cx.app)?;
	let dir = directory(&app, target)?;
	background_dir(lua, &mut app, dir, request)
}

/// Spawns `request` against `dir` off the window thread.
fn background_dir(
	lua: &Lua,
	app: &mut Tern,
	dir: PathBuf,
	request: Read,
) -> mlua::Result<AnyUserData> {
	let config = app.session.repos.settings().git_config();
	let (sender, receiver) = flume::unbounded();
	stencil_thread::Builder::new("git-api-read", stencil_thread::Qos::User)
		.spawn(move || {
			let answer = read_at(dir, config, request).map_err(|e| e.to_string());
			let _ = sender.send(answer);
		})
		.map_err(mlua::Error::external)?;
	pending::hold(lua, app, "git read", Some(deadline()), move |_, _| match receiver.try_recv() {
		Ok(answer) => Some(answer),
		Err(flume::TryRecvError::Empty) => None,
		Err(error) => Some(Err(error.to_string())),
	})
}

/// Uses the existing git read/diff engines, including configured identity and
/// encoding.
fn read_at(dir: PathBuf, config: GitConfig, request: Read) -> Result<Json, stencil_git::GitError> {
	let repo = Repo::open(&dir, config)?;
	Ok(match request {
		Read::Repo => repo_json(&read::snapshot(&repo, 0)?),
		Read::Status => {
			let (working, operation) = read::status(&repo)?;
			json!({"staged": files(&working, |f| f.staged.is_some()),
				"unstaged": files(&working, |f| f.unstaged.is_some()),
				"conflicts": files(&working, |f| f.conflict.is_some()),
				"operation": operation.map(|op| op.kind.as_str())})
		},
		Read::Log { limit, path } => {
			let commits = match path {
				Some(path) => read::file_history(&repo, &path, limit)?,
				None => read::snapshot(&repo, limit)?.commits,
			};
			json!(commits)
		},
		Read::Branches => json!(read::snapshot(&repo, 0)?.branches),
		Read::Diff { path, rev, staged } => {
			let scope = match rev {
				Some(rev) => Scope::Commit(repo.vcs()?.resolve_ref(&rev)?.ok_or_else(|| {
					stencil_git::GitError::Invalid(stencil_i18n::tr!(
						"cli.plugins_cx_git.unknown_revision",
						rev = stencil_i18n::Arg::display(&rev),
					))
				})?),
				None if staged => Scope::Staged,
				None => Scope::Unstaged,
			};
			Json::String(read::patch_path(&repo, &scope, path.as_deref(), usize::MAX)?)
		},
		Read::Conflicts => {
			let (working, operation) = read::status(&repo)?;
			conflicts_json(&working, operation.as_ref(), None)
		},
		Read::Conflict { path } => {
			let doc = merge::read_conflict(&repo, &path)?;
			conflict_doc_json(&doc, BinarySelection::None)
		},
		Read::Blame { path, rev, from_line, to_line, limit } => {
			let rev = match rev {
				Some(rev) => Rev::Commit(repo.vcs()?.resolve_ref(&rev)?.ok_or_else(|| {
					stencil_git::GitError::Invalid(stencil_i18n::tr!(
						"cli.plugins_cx_git.unknown_revision",
						rev = stencil_i18n::Arg::display(&rev),
					))
				})?),
				None => Rev::Worktree,
			};
			let blame_file = blame::cached_blame_at(&repo, &path, &rev)?;
			blame_json(&path, &blame_file, from_line, to_line, limit)
		},
	})
}

/// Structured conflict path summary shared by RAM cache hits and background
/// reads.
fn conflicts_json(
	working: &Working,
	operation: Option<&Operation>,
	merge: Option<&MergeSession>,
) -> Json {
	let mut seen = HashSet::new();
	let mut entries = Vec::new();
	let active_path = merge.map(|m| m.path.as_str());
	let active_unresolved = merge.and_then(|m| {
		m.doc
			.as_ref()
			.map(|doc| doc.unresolved_count(m.binary_selection))
	});

	for f in &working.files {
		if f.conflict.is_some()
			|| f.staged == Some(Change::Conflicted)
			|| f.unstaged == Some(Change::Conflicted)
		{
			seen.insert(f.path.as_str());
			let active = active_path == Some(f.path.as_str());
			entries.push(json!({
				"path": f.path,
				"old_path": f.old_path,
				"kind": f.conflict.map_or("conflicted", stencil_git::model::Conflict::as_str),
				"active": active,
				"unresolved_hunks": if active { active_unresolved } else { None },
			}));
		}
	}
	if let Some(op) = operation {
		for path in &op.conflicts {
			if seen.insert(path.as_str()) {
				let active = active_path == Some(path.as_str());
				entries.push(json!({
					"path": path,
					"old_path": null,
					"kind": "conflicted",
					"active": active,
					"unresolved_hunks": if active { active_unresolved } else { None },
				}));
			}
		}
	}
	json!({
		"operation": operation.map(|op| op.kind.as_str()),
		"count": entries.len(),
		"active_file": active_path,
		"unresolved_hunks": active_unresolved,
		"files": entries,
	})
}

/// Structured 3-way conflict document projection for `cx.git:conflict`.
fn conflict_doc_json(doc: &MergeDoc, binary_selection: BinarySelection) -> Json {
	let unresolved = doc.unresolved_count(binary_selection);
	let side_json = |meta: &merge::SideMeta| {
		json!({
			"oid": meta.oid,
			"branch": meta.branch,
			"label": meta.label,
		})
	};
	let binary_meta = |side: Option<&merge::BinarySide>| {
		side.map(|b| {
			json!({
				"size": b.size,
				"mode": b.mode,
				"mime": b.mime,
			})
		})
	};
	let mut out = json!({
		"path": doc.path,
		"operation": doc.operation.map(stencil_git::model::OperationKind::as_str),
		"conflict_count": doc.conflict_count(),
		"unresolved_count": unresolved,
		"resolved": unresolved == 0,
		"left": side_json(&doc.left),
		"right": side_json(&doc.right),
	});
	match &doc.kind {
		ConflictKind::AutoResolvableText { .. } => {
			out["kind"] = json!("auto_resolvable_text");
			out["hunks"] = json!([]);
		},
		ConflictKind::Text { hunks } => {
			let mut items = Vec::new();
			let mut ours_line = 1usize;
			let mut theirs_line = 1usize;
			let mut base_line = 1usize;
			let mut index = 0usize;
			for hunk in hunks {
				match hunk {
					MergeHunk::Common(lines) => {
						let n = lines.len();
						ours_line += n;
						theirs_line += n;
						base_line += n;
					},
					MergeHunk::Conflict(chunk) => {
						let resolved = !chunk.has_unresolved_conflict();
						let output = resolved.then(|| {
							chunk
								.output
								.iter()
								.map(|p| p.content.as_str())
								.collect::<Vec<_>>()
						});
						items.push(json!({
							"index": index,
							"ours": chunk.left_lines,
							"theirs": chunk.right_lines,
							"base": chunk.ancestor_lines,
							"resolved": resolved,
							"output": output,
							"ours_start": ours_line,
							"theirs_start": theirs_line,
							"base_start": base_line,
						}));
						ours_line += chunk.left_lines.len();
						theirs_line += chunk.right_lines.len();
						base_line += chunk.ancestor_lines.len();
						index += 1;
					},
				}
			}
			out["kind"] = json!("text");
			out["hunks"] = json!(items);
		},
		ConflictKind::ModifyDelete {
			has_ancestor,
			modified_side,
			modified_mode,
			ancestor_mode,
			both_deleted,
		} => {
			out["kind"] = json!("modify_delete");
			out["hunks"] = json!([]);
			out["detail"] = json!({
				"has_ancestor": has_ancestor,
				"modified_side": match modified_side {
					Diff3Side::Left => "ours",
					Diff3Side::Right => "theirs",
					Diff3Side::Output => "output",
				},
				"modified_mode": modified_mode,
				"ancestor_mode": ancestor_mode,
				"both_deleted": both_deleted,
			});
		},
		ConflictKind::Image { ancestor, left, right } => {
			out["kind"] = json!("image");
			out["hunks"] = json!([]);
			out["ours"] = json!(binary_meta(left.as_ref()));
			out["theirs"] = json!(binary_meta(right.as_ref()));
			out["base"] = json!(binary_meta(ancestor.as_ref()));
		},
		ConflictKind::Binary { ancestor, left, right } => {
			out["kind"] = json!("binary");
			out["hunks"] = json!([]);
			out["ours"] = json!(binary_meta(left.as_ref()));
			out["theirs"] = json!(binary_meta(right.as_ref()));
			out["base"] = json!(binary_meta(ancestor.as_ref()));
		},
		ConflictKind::MixedBinaryText => {
			out["kind"] = json!("mixed_binary_text");
			out["hunks"] = json!([]);
		},
	}
	out
}

/// Collapses contiguous same-commit blame lines within `[from_line..=to_line]`
/// into bounded ranges for `cx.git:blame`.
fn blame_json(
	path: &str,
	blame_file: &blame::BlameFile,
	from_line: Option<u32>,
	to_line: Option<u32>,
	limit: usize,
) -> Json {
	let total_lines = blame_file.lines.len();
	let start = from_line.unwrap_or(1);
	let end = to_line.unwrap_or(u32::MAX);

	struct BlameRange<'a> {
		commit:      &'a str,
		author:      &'a str,
		time:        i64,
		line_start:  u32,
		line_end:    u32,
		summary:     &'a str,
		uncommitted: bool,
	}

	let mut ranges: Vec<BlameRange<'_>> = Vec::new();
	let mut total_ranges = 0usize;
	let mut last_seen: Option<(u32, u32)> = None;
	for (line, commit) in blame_file.iter_lines() {
		if line.final_line < start || line.final_line > end {
			continue;
		}
		let extends = last_seen.is_some_and(|(prev_commit, prev_end)| {
			prev_commit == line.commit_idx && prev_end.saturating_add(1) == line.final_line
		});
		if extends {
			last_seen = Some((line.commit_idx, line.final_line));
			if total_ranges <= limit
				&& let Some(prev) = ranges.last_mut()
			{
				prev.line_end = line.final_line;
			}
			continue;
		}
		last_seen = Some((line.commit_idx, line.final_line));
		total_ranges += 1;
		if ranges.len() < limit {
			ranges.push(BlameRange {
				commit:      commit.sha.as_str(),
				author:      commit.author.as_str(),
				time:        commit.author_time,
				line_start:  line.final_line,
				line_end:    line.final_line,
				summary:     commit.summary.as_str(),
				uncommitted: commit.uncommitted,
			});
		}
	}

	let actual_from = ranges.first().map_or(start, |r| r.line_start);
	let actual_to = ranges.last().map_or(0, |r| r.line_end);
	let more_ranges = total_ranges.saturating_sub(ranges.len());
	let rows: Vec<Json> = ranges
		.into_iter()
		.map(|r| {
			json!({
				"commit": r.commit,
				"author": r.author,
				"time": r.time,
				"line_start": r.line_start,
				"line_end": r.line_end,
				"summary": r.summary,
				"uncommitted": r.uncommitted,
			})
		})
		.collect();
	json!({
		"path": path,
		"total_lines": total_lines,
		"from_line": actual_from,
		"to_line": actual_to,
		"truncated": more_ranges > 0,
		"more_ranges": more_ranges,
		"ranges": rows,
	})
}

/// The repository's human-facing identity and upstream state.
fn repo_json(snap: &Snapshot) -> Json {
	let branch = snap.branches.iter().find(|b| b.current);
	json!({"root": snap.path, "branch": snap.head.branch(), "head": snap.head.oid(),
		"upstream": branch.and_then(|b| b.upstream.as_deref()),
		"ahead": branch.map_or_default(|b| b.ahead), "behind": branch.map_or_default(|b| b.behind),
		"operation": snap.operation.as_ref().map(|op| op.kind.as_str())})
}

/// Status files retain both sides and rename/conflict details.
fn files(working: &Working, include: impl Fn(&WorkingFile) -> bool) -> Vec<Json> {
	working
		.files
		.iter()
		.filter(|f| include(f))
		.map(|f| {
			json!({"path": f.path, "old_path": f.old_path,
			"staged": f.staged.map(|c| c.as_str()), "unstaged": f.unstaged.map(|c| c.as_str()),
			"staged_stat": f.staged_stat, "unstaged_stat": f.unstaged_stat,
			"conflict": f.conflict.map(|c| c.as_str())})
		})
		.collect()
}

/// Sends mutations through the same serialized worker, journal and refresh as
/// git blocks.
fn mutate(lua: &Lua, cx: &GitCx<'_>, target: Value, op: Op) -> mlua::Result<AnyUserData> {
	let mut app = borrow(&cx.app)?;
	let dir = Place::local(directory(&app, target)?);
	let mut op = Some(op);
	let mut receiver = None;
	let starting = Instant::now();
	pending::hold(lua, &mut app, "git mutation", None, move |app, now| {
		if receiver.is_none() {
			let root = match app.session.repos.open(&dir) {
				Opening::Finding => {
					return (now.duration_since(starting) > Duration::from_secs(120)).then(|| {
						Err(
							stencil_i18n::tr!("cli.plugins_cx_git.git_repository_discovery_timed_out")
								.into_owned(),
						)
					});
				},
				Opening::Failed(error) => return Some(Err(error)),
				Opening::Open(root) => root,
			};
			let repo = app.session.repos.get_mut(&root)?;
			if !repo.ready {
				return (now.duration_since(starting) > Duration::from_secs(120)).then(|| {
					Err(
						stencil_i18n::tr!("cli.plugins_cx_git.git_repository_loading_timed_out")
							.into_owned(),
					)
				});
			}
			match repo.run_observed(op.take().expect("mutation queued once")) {
				Ok(answer) => receiver = Some(answer),
				Err(error) => return Some(Err(error)),
			}
			app.render();
		}
		match receiver.as_ref()?.try_recv() {
			Ok(answer) => Some(answer.map(Json::String)),
			Err(flume::TryRecvError::Empty) => None,
			Err(error) => Some(Err(error.to_string())),
		}
	})
}

/// What `cx.git:review` answers for `shown` and its picked `lines`.
fn review_table(lua: &Lua, shown: Showing, lines: Option<Lines>) -> mlua::Result<Table> {
	let source = lua.create_table()?;
	match shown.source {
		None => {
			source.set("kind", "worktree")?;
			source.set("side", shown.side)?;
		},
		Some(ReviewSource::Branch { tip, base }) => {
			source.set("kind", "branch")?;
			source.set("tip", tip)?;
			source.set("base", base)?;
		},
		Some(ReviewSource::Commit(commit)) => {
			source.set("kind", "commit")?;
			source.set("commit", commit)?;
		},
		Some(ReviewSource::Range { oldest, newest }) => {
			source.set("kind", "range")?;
			source.set("oldest", oldest)?;
			source.set("newest", newest)?;
		},
	}
	let out = lua.create_table()?;
	out.set("repo", shown.root.root.to_string_lossy())?;
	out.set("source", source)?;
	out.set("path", shown.path)?;
	if let Some(lines) = lines {
		let at = lua.create_table()?;
		at.set("side", match lines.side {
			Side::Old => "old",
			Side::New => "new",
		})?;
		at.set("from", lines.start)?;
		at.set("to", lines.end)?;
		at.set("quote", lines.quote)?;
		out.set("lines", at)?;
	}
	out.set("viewed", lua.create_sequence_from(shown.viewed.iter().map(String::as_str))?)?;
	Ok(out)
}

#[cfg(test)]
mod tests {
	use std::time::{SystemTime, UNIX_EPOCH};

	use stencil_git::{
		notes::Notes,
		repo::{Quiet, RepoSession, Selection},
	};
	use stencil_thread::Later;

	use super::*;

	/// A repository with its own identity and configuration, removed after the
	/// test.
	struct Fixture(Repo);

	impl Fixture {
		fn new() -> Self {
			let unique = SystemTime::now()
				.duration_since(UNIX_EPOCH)
				.unwrap()
				.as_nanos();
			let dir =
				std::env::temp_dir().join(format!("tern-git-api-{}-{unique}", std::process::id()));
			let config = GitConfig {
				identity: Some(stencil_git::Identity {
					name:  String::from("Test"),
					email: String::from("test@example.com"),
				}),
				..GitConfig::default()
			};
			let root = stencil_git::ops::init(&config, &dir, "main").unwrap();
			let repo = Repo { root, config };
			repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
			Self(repo)
		}

		fn read(&self, request: Read) -> Json {
			read_at(self.0.root.clone(), self.0.config.clone(), request).unwrap()
		}

		fn write(&self, path: &str, text: &str) {
			std::fs::write(self.0.root.join(path), text).unwrap();
		}
	}

	impl Drop for Fixture {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0.root);
		}
	}

	#[test]
	fn git_namespace_validates_targets_options_and_registry_for_both_callers() {
		let lua = Lua::new();
		let session = crate::session::Session::new(
			crate::settings::Settings::default(),
			PathBuf::from("/tmp"),
			true,
		);
		let mut app = Tern::new(session);
		for caller in
			[super::super::Caller::Plugin(String::from("git-test")), super::super::Caller::Carly {
				origin: tern_carly::Origin::Task(tern_carly::schedule::TaskId(0)),
				turn:   1,
			}] {
			super::super::scoped(&lua, &mut app, &caller, |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(
					r#"
					assert(cx.git ~= nil)
					local ok, err = pcall(function() cx.git:repo(999999) end)
					assert(not ok and string.find(tostring(err), "no such pane", 1, true))
					ok, err = pcall(function() cx.git:log(".", {limit=100001}) end)
					assert(not ok and string.find(tostring(err), "at most 100000", 1, true))
					ok, err = pcall(function() cx.git:diff(".", {staged=true, rev="HEAD"}) end)
					assert(not ok and string.find(tostring(err), "not both", 1, true))
					ok, err = pcall(function() cx.git:open(".", {how="diagonal"}) end)
					assert(not ok and string.find(tostring(err), "placement", 1, true))
					ok, err = pcall(function() cx.git:conflict(".", "") end)
					assert(not ok and string.find(tostring(err), "repository-relative", 1, true))
					ok, err = pcall(function() cx.git:conflict(".", "../outside") end)
					assert(not ok and string.find(tostring(err), "repository-relative", 1, true))
					ok, err = pcall(function() cx.git:blame(".", "/etc/hosts") end)
					assert(not ok and string.find(tostring(err), "repository-relative", 1, true))
					ok, err = pcall(function() cx.git:blame(".", "a.txt", {from_line=0}) end)
					assert(not ok and string.find(tostring(err), "from_line", 1, true))
					ok, err = pcall(function() cx.git:blame(".", "a.txt", {from_line=5, to_line=2}) end)
					assert(not ok and string.find(tostring(err), "exceed", 1, true))
					ok, err = pcall(function() cx.git:blame(".", "a.txt", {limit=0}) end)
					assert(not ok and string.find(tostring(err), "limit", 1, true))
					assert(not cx.git:propose_commit(999999, {summary="ok"}))
					ok, err = pcall(function() cx.git:propose_commit(999999, {summary="  "}) end)
					assert(not ok and string.find(tostring(err), "propose_commit", 1, true))
					ok, err = pcall(function() cx.git:propose_rebase(999999, {steps={}}) end)
					assert(not ok and string.find(tostring(err), "propose_rebase", 1, true))
				"#,
				)
				.exec()
			})
			.unwrap();
		}
	}

	#[test]
	fn git_annotations_replace_atomically_and_stay_with_their_owner_and_pane() {
		let dir = tempfile::tempdir().unwrap();
		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			dir.path().into(),
			true,
		));
		let terminal = app.session.focus_id().unwrap();
		let root = Place::local(dir.path().into());
		let git = app.session.open_git(root.clone());
		let review = app.session.review_git(root, None);
		let lua = Lua::new();
		lua.globals().set("git_pane", lua_id(git)).unwrap();
		lua.globals()
			.set("terminal_pane", lua_id(terminal))
			.unwrap();
		lua.globals()
			.set("remote_id", lua_id(hosts::tagged(1, git)))
			.unwrap();

		let run = |app: &mut Tern, caller: &Caller, code: &str| {
			super::super::scoped(&lua, app, caller, |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(code).exec()
			})
			.unwrap();
		};
		let alpha = Caller::Plugin("alpha".into());
		let beta = Caller::Plugin("beta".into());
		let carly = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };

		run(
			&mut app,
			&alpha,
			r#"
			path = "src/[odd]\nfile.rs"
			note = {path = path, id = "same", side = "new", to = 42, text = "check"}
			spec = {notes = {note}, files = {[path] = {badge = "α"}}}
			assert(cx.git:annotate(git_pane, spec))
			assert(cx.git:annotate("@focused", {files = {[path] = {badge = "review"}}}))
			assert(not cx.git:annotate(terminal_pane, {}))
			assert(not cx.git:annotate(999999, {}))
			assert(not cx.git:annotate(remote_id, {}))
		"#,
		);
		run(
			&mut app,
			&beta,
			r#"
			local resolved = table.clone(note)
			resolved.tone = "success"
			assert(cx.git:annotate(tostring(git_pane), {
				notes = {resolved}, files = {[path] = {badge = "β", tone = "success"}},
			}))
		"#,
		);
		let snapshot = app.session.pane(git).unwrap().git_annotations.clone();
		let version = app.session.version;
		run(
			&mut app,
			&alpha,
			r#"
			assert(cx.git:annotate(git_pane, spec))
			local function reject(value)
				local ok, err = pcall(function() cx.git:annotate(git_pane, value) end)
				assert(not ok and string.find(tostring(err), "cx.git:annotate", 1, true))
			end
			reject({owner = "beta", files = {}})
			reject({clear = "yes"})
			reject({clear = true, files = {[path] = {badge = "x"}}})
			reject({notes = {[1] = note, [3] = note}})
			reject({notes = {note, note}})
			reject({notes = {note, extra = note}})
			reject({repo = "", files = {}})
			reject({repo = "src", files = {}})
			reject({repo = {root = "/"}, files = {}})
			reject({notes = {note, {path = "src/file", id = "bad", side = "new", to = 0, text = "x"}}})
			reject({notes = {{path = "src/file", id = "blank", side = "new", to = 1, text = "\n "}}})
			local function bad_note(from, title)
				reject({notes = {{path = path, id = "bad", side = "new", to = 42,
					from = from, title = title, text = "check"}}})
			end
			bad_note(43, nil)
			bad_note(0, nil)
			bad_note(1.5, nil)
			bad_note("1", nil)
			bad_note(nil, "two\nlines")
			bad_note(nil, "separator" .. utf8.char(0x2028))
			bad_note(nil, string.rep("é", 101))
			bad_note(nil, false)
			reject({source = {kind = "worktree", side = "both"}})
			reject({source = {kind = "commit"}})
			reject({source = {kind = "range", newest = "b", oldest = ""}})
			reject({source = {kind = "branch", tip = "feature", base = true}})
			reject({notes = {note}, files = {[path] = {badge = "changed"}, ["../bad"] = {badge = "x"}}})
			reject({files = {[path] = {badge = "a\nb"}}})
			reject({files = {[path] = {badge = "x", tone = "good"}}})
			local bad = table.clone(note)
			bad.tone = "good"
			reject({notes = {bad}})
			bad.tone = nil
			bad.quote = "two\nlines"
			reject({notes = {bad}})
			reject({files = {[path] = "x"}})
			reject({files = {[path] = {badge = "αβγδεζηθι"}}})
			reject({notes = {[257] = note}})
			local files = {}
			for i = 1, 513 do files["file" .. i] = {badge = "x"} end
			reject({files = files})
		"#,
		);
		assert_eq!(app.session.version, version);
		assert!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.same(&snapshot)
		);
		assert_eq!(
			snapshot
				.badges("src/[odd]\nfile.rs", None)
				.collect::<Vec<_>>(),
			[("alpha", "α", Tone::Info), ("beta", "β", Tone::Success)]
		);
		let path = "src/[odd]\nfile.rs";
		let notes: Vec<_> = snapshot
			.notes(path, None)
			.map(|(owner, n)| (owner.as_ref(), n.id.as_str(), n.side, n.line, n.text.as_str(), n.tone))
			.collect();
		assert_eq!(notes, [
			("alpha", "same", Side::New, 42, "check", Tone::Info),
			("beta", "same", Side::New, 42, "check", Tone::Success),
		]);

		run(
			&mut app,
			&alpha,
			r#"
			assert(cx.git:annotate(git_pane, {files = {["new.rs"] = {badge = "new"}}}))
		"#,
		);
		let badges = &app.session.pane(git).unwrap().git_annotations;
		assert_eq!(
			badges
				.badges("src/[odd]\nfile.rs", None)
				.collect::<Vec<_>>(),
			[("beta", "β", Tone::Success)]
		);
		assert_eq!(badges.badges("new.rs", None).collect::<Vec<_>>(), [("alpha", "new", Tone::Info)]);
		assert_eq!(
			badges
				.notes(path, None)
				.map(|(owner, _)| owner.as_ref())
				.collect::<Vec<_>>(),
			["beta"]
		);
		run(&mut app, &alpha, "assert(cx.git:annotate(git_pane, {}))");
		assert!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.badges("new.rs", None)
				.next()
				.is_none()
		);
		assert_eq!(
			app.session
				.pane(review)
				.unwrap()
				.git_annotations
				.badges("src/[odd]\nfile.rs", None)
				.collect::<Vec<_>>(),
			[("alpha", "review", Tone::Info)]
		);
		crate::plugins::notes::forget(&mut app, "alpha");
		assert!(app.session.pane(review).unwrap().git_annotations.is_empty());
		assert_eq!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.badges("src/[odd]\nfile.rs", None)
				.collect::<Vec<_>>(),
			[("beta", "β", Tone::Success)]
		);

		// Agent / Carly callers use deterministic `agent:*` namespaces without
		// touching plugin namespaces, support `{ clear = true }` and omitted
		// `pane`, and only target local Git panes (GitHub panes return false).
		let github_pane = app.session.open_github(
			crate::github::Target::Pull {
				repo:   crate::github::Repo::new("stencil-hq", "tern"),
				number: 91,
				tab:    crate::github::PullTab::Files,
			},
			crate::session::file::Where::Tab,
		);
		lua.globals()
			.set("github_pane", lua_id(github_pane))
			.unwrap();
		run(
			&mut app,
			&carly,
			r#"
			local agent_note = {path = path, id = "a1", side = "new", to = 10, text = "check nil", tone = "warning"}
			assert(cx.git:annotate(git_pane, {notes = {agent_note}, files = {[path] = {badge = "AI"}}}))
			assert(cx.git:annotate(git_pane, {owner = "omp", files = {[path] = {badge = "omp"}}}))
			-- GitHub panes do not render git_annotations yet, so annotate returns false.
			assert(not cx.git:annotate(github_pane, {
				owner = "agent:omp",
				notes = {{path = "src/lib.rs", id = "pr1", side = "new", to = 5, text = "PR note"}},
				files = {["src/lib.rs"] = {badge = "PR"}},
			}))
			assert(not cx.git:annotate(github_pane, {repo = "/tmp/repo", files = {}}))
			assert(not cx.git:annotate(github_pane, {source = {kind = "worktree"}, files = {}}))
			-- Omitted pane skips the focused GitHub pane and targets a local Git pane.
			assert(cx.git:annotate({owner = "omitted", files = {["omitted.rs"] = {badge = "OK"}}}))
			local ok, err = pcall(function() cx.git:annotate(git_pane, {owner = "  ", files = {}}) end)
			assert(not ok and string.find(tostring(err), "cx.git:annotate", 1, true))
			ok, err = pcall(function() cx.git:annotate(git_pane, {owner = "agent:", files = {}}) end)
			assert(not ok and string.find(tostring(err), "cx.git:annotate", 1, true))
			ok, err = pcall(function() cx.git:annotate(git_pane, {owner = "agent:   ", files = {}}) end)
			assert(not ok and string.find(tostring(err), "cx.git:annotate", 1, true))
		"#,
		);
		let git_marks = &app.session.pane(git).unwrap().git_annotations;
		assert_eq!(git_marks.badges(path, None).collect::<Vec<_>>(), [
			("agent:carly", "AI", Tone::Info),
			("agent:omp", "omp", Tone::Info),
			("beta", "β", Tone::Success)
		]);
		assert_eq!(
			git_marks
				.notes(path, None)
				.map(|(owner, n)| (owner.as_ref(), n.id.as_str(), n.tone))
				.collect::<Vec<_>>(),
			[("agent:carly", "a1", Tone::Warning), ("beta", "same", Tone::Success)]
		);
		assert!(
			app.session
				.pane(github_pane)
				.unwrap()
				.git_annotations
				.is_empty()
		);
		assert_eq!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.badges("omitted.rs", None)
				.collect::<Vec<_>>(),
			[("agent:omitted", "OK", Tone::Info)]
		);
		run(
			&mut app,
			&carly,
			r#"
			assert(cx.git:annotate(git_pane, {clear = true}))
			assert(cx.git:annotate(git_pane, {owner = "omp", notes = {}, files = {}}))
			assert(not cx.git:annotate(github_pane, {owner = "omp", clear = true}))
			assert(cx.git:annotate(nil, {owner = "omitted", clear = true}))
		"#,
		);
		assert_eq!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.badges(path, None)
				.collect::<Vec<_>>(),
			[("beta", "β", Tone::Success)]
		);
		assert!(
			app.session
				.pane(git)
				.unwrap()
				.git_annotations
				.badges("omitted.rs", None)
				.next()
				.is_none()
		);
		assert!(
			app.session
				.pane(github_pane)
				.unwrap()
				.git_annotations
				.is_empty()
		);
	}

	/// Every repository has a working tree: `source` alone cannot tell the
	/// one a late answer is about from the one the pane shows by then.
	#[test]
	fn late_annotations_miss_the_repository_a_pane_moved_to() {
		let dir = tempfile::tempdir().unwrap();
		let next = tempfile::tempdir().unwrap();
		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			dir.path().into(),
			true,
		));
		let id = app
			.session
			.review_git(Place::local(dir.path().into()), None);
		let lua = Lua::new();
		lua.globals().set("pane", lua_id(id)).unwrap();
		let run = |app: &mut Tern, code: &str| {
			super::super::scoped(&lua, app, &Caller::Plugin("late".into()), |cx| {
				lua.globals().set("cx", cx)?;
				lua.load(code).exec()
			})
			.unwrap();
		};
		run(
			&mut app,
			r#"
			local r = cx.git:review(pane)
			spec = {repo = r.repo, source = r.source, files = {["a.txt"] = {badge = "1"}}}
			assert(cx.git:annotate(pane, spec))
		"#,
		);
		assert!(!app.session.pane(id).unwrap().git_annotations.is_empty());

		app.session.navigate_git(id, next.path().into());
		run(&mut app, "assert(not cx.git:annotate(pane, spec))");
		assert!(app.session.pane(id).unwrap().git_annotations.is_empty());
		run(
			&mut app,
			r#"
			spec.repo = cx.git:review(pane).repo
			assert(cx.git:annotate(pane, spec))
		"#,
		);
		assert!(!app.session.pane(id).unwrap().git_annotations.is_empty());
	}

	#[test]
	fn named_guards_compare_range_endpoints_and_an_explicit_branch_base() {
		let lua = Lua::new();
		let parse = |src: &str| {
			let spec = lua.load(src).eval::<Table>().unwrap();
			annotations(&spec, false).unwrap().source.unwrap()
		};
		let branch = Some(Source::Branch { tip: "feature", base: Some("main") });
		let other_base = Some(Source::Branch { tip: "feature", base: Some("release") });
		let any_base = parse(r#"return {source = {kind = "branch", tip = "feature"}}"#);
		let main = parse(r#"return {source = {kind = "branch", tip = "feature", base = "main"}}"#);
		assert!(main.matches(branch));
		assert!(!main.matches(other_base));
		assert!(any_base.matches(other_base));
		assert!(any_base.matches(Some(Source::Branch { tip: "feature", base: None })));
		assert!(!any_base.matches(Some(Source::Branch { tip: "unrelated", base: Some("main") })));

		let range = parse(r#"return {source = {kind = "range", oldest = "a", newest = "b"}}"#);
		assert!(range.matches(Some(Source::Range { oldest: "a", newest: "b" })));
		assert!(!range.matches(Some(Source::Range { oldest: "a", newest: "c" })));
		assert!(!range.matches(Some(Source::Range { oldest: "b", newest: "a" })));
		assert!(!range.matches(Some(Source::Commit("b"))));
	}

	#[test]
	fn git_reads_preserve_literal_paths_both_status_sides_and_unborn_history() {
		let f = Fixture::new();
		assert_eq!(f.read(Read::Repo)["branch"], "main");
		assert_eq!(f.read(Read::Log { limit: 50, path: None }), json!([]));
		let path = "line\n[one].txt";
		f.write(path, "first\n");
		let unstaged = f.read(Read::Status);
		assert_eq!(unstaged["unstaged"][0]["path"], path);
		let patch = f.read(Read::Diff { path: Some(path.into()), staged: false, rev: None });
		assert!(patch.as_str().unwrap().contains("+first"));
		stencil_git::ops::execute(&f.0, &Op::Stage(vec![path.into()])).unwrap();
		let staged = f.read(Read::Diff { path: Some(path.into()), staged: true, rev: None });
		assert!(staged.as_str().unwrap().contains("+first"));
		f.write(path, "second\n");
		let status = f.read(Read::Status);
		assert_eq!(status["staged"][0]["path"], path);
		assert_eq!(status["unstaged"][0]["path"], path);
		assert_eq!(status["staged"][0]["staged"], "added");
		assert!(status["conflicts"].as_array().unwrap().is_empty());
	}

	#[test]
	fn git_shared_worker_commits_amends_switches_and_stashes_with_fresh_reads() {
		let f = Fixture::new();
		let mut session = RepoSession::open(
			f.0.root.clone(),
			f.0.config.clone(),
			None,
			&Later::default(),
			stencil_git::model::RefVisibility::default(),
		);
		let mut notes = Notes::default();
		let start = Instant::now();
		while !session.ready {
			assert!(start.elapsed() < Duration::from_secs(15));
			session.poll(&mut notes, Quiet::default());
			std::thread::sleep(Duration::from_millis(5));
		}
		let run = |session: &mut RepoSession, notes: &mut Notes, op| {
			let result = session.run_observed(op).unwrap();
			let start = Instant::now();
			loop {
				session.poll(notes, Quiet::default());
				match result.try_recv() {
					Ok(result) => return result,
					Err(error) => assert!(matches!(error, flume::TryRecvError::Empty), "{error}"),
				}
				assert!(start.elapsed() < Duration::from_secs(15));
				std::thread::sleep(Duration::from_millis(5));
			}
		};
		f.write("a.txt", "base\n");
		run(&mut session, &mut notes, Op::Stage(vec!["a.txt".into()])).unwrap();
		run(&mut session, &mut notes, Op::Commit {
			summary:   "base".into(),
			body:      "full message".into(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		})
		.unwrap();
		run(&mut session, &mut notes, Op::Commit {
			summary:   "amended".into(),
			body:      String::new(),
			amend:     true,
			push:      false,
			no_verify: false,
			gpg_sign:  None,
		})
		.unwrap();
		let log = f.read(Read::Log { limit: 1, path: Some("a.txt".into()) });
		assert_eq!(log[0]["subject"], "amended");
		let patch = f.read(Read::Diff {
			path:   Some("a.txt".into()),
			staged: false,
			rev:    Some("HEAD".into()),
		});
		assert!(patch.as_str().unwrap().contains("+base"));
		run(&mut session, &mut notes, Op::CreateBranch { name: "topic".into(), at: None }).unwrap();
		assert_eq!(f.read(Read::Repo)["branch"], "topic");
		run(&mut session, &mut notes, Op::Checkout("main".into())).unwrap();
		assert_eq!(f.read(Read::Branches).as_array().unwrap().len(), 2);
		f.write("a.txt", "changed\n");
		f.write("untracked.txt", "untracked\n");
		run(&mut session, &mut notes, Op::Stash(Some("saved".into()))).unwrap();
		assert!(
			f.read(Read::Status)["unstaged"]
				.as_array()
				.unwrap()
				.is_empty()
		);
		run(&mut session, &mut notes, Op::StashPop(0)).unwrap();
		assert_eq!(f.read(Read::Status)["unstaged"].as_array().unwrap().len(), 2);
		run(&mut session, &mut notes, Op::Stage(vec!["a.txt".into()])).unwrap();
		run(&mut session, &mut notes, Op::Unstage(vec!["a.txt".into()])).unwrap();
		assert!(
			f.read(Read::Status)["staged"]
				.as_array()
				.unwrap()
				.is_empty()
		);
		assert!(run(&mut session, &mut notes, Op::Checkout("missing".into())).is_err());
		assert!(
			read_at(f.0.root.clone(), f.0.config.clone(), Read::Diff {
				path:   None,
				staged: false,
				rev:    Some("missing".into()),
			})
			.is_err()
		);
	}

	#[test]
	fn proposals_stay_drafts_and_keep_what_the_user_wrote() {
		let f = Fixture::new();
		for (idx, msg, body) in [
			(1, "first commit", ""),
			(2, "second commit", "second commit body detail"),
			(3, "third commit", ""),
		] {
			f.write("log.txt", &format!("step {idx}\n"));
			stencil_git::ops::execute(&f.0, &Op::Stage(vec!["log.txt".into()])).unwrap();
			stencil_git::ops::execute(&f.0, &Op::Commit {
				summary:   msg.into(),
				body:      body.into(),
				amend:     false,
				push:      false,
				no_verify: false,
				gpg_sign:  Some(false),
			})
			.unwrap();
		}
		let head_before = f.0.head_oid();
		let log = f.read(Read::Log { limit: 10, path: None });
		let commits = log.as_array().unwrap();
		assert_eq!(commits.len(), 3);
		let oldest = commits[2]["id"].as_str().unwrap().to_owned();
		let middle = commits[1]["id"].as_str().unwrap().to_owned();
		let newest = commits[0]["id"].as_str().unwrap().to_owned();

		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			f.0.root.clone(),
			true,
		));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		let terminal = app.session.focus_id().unwrap();
		let root = Place::local(f.0.root.clone());
		let git_pane = app.session.open_git(root.clone());
		let start = Instant::now();
		loop {
			let _ = app.session.repos.open(&root);
			app.poll();
			app.render();
			if git::repo(&app, git_pane).is_some_and(|r| r.ready && r.snap.commits.len() >= 3) {
				break;
			}
			assert!(start.elapsed() < Duration::from_secs(15), "timed out loading repo");
			std::thread::sleep(Duration::from_millis(10));
		}

		let lua = Lua::new();
		lua.globals().set("git_pane", lua_id(git_pane)).unwrap();
		lua.globals()
			.set("terminal_pane", lua_id(terminal))
			.unwrap();
		lua.globals()
			.set("remote_id", lua_id(hosts::tagged(1, git_pane)))
			.unwrap();
		lua.globals().set("oldest", oldest.as_str()).unwrap();
		lua.globals().set("middle", middle.as_str()).unwrap();
		lua.globals().set("newest", newest.as_str()).unwrap();

		let caller = Caller::Carly { origin: tern_carly::Origin::User, turn: 1 };
		let prev_stamp = git::repo(&app, git_pane).unwrap().composer.stamp;
		super::super::scoped(&lua, &mut app, &caller, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				assert(not cx.git:propose_commit(terminal_pane, {summary = "x"}))
				assert(not cx.git:propose_commit(remote_id, {summary = "x"}))
				assert(cx.git:propose_commit(git_pane, {
					summary = "feat: draft commit",
					body = "Body line 1\nBody line 2",
					amend = true,
				}))
				local ok, err = pcall(function()
					cx.git:propose_commit(git_pane, {summary = "line1\nline2"})
				end)
				assert(not ok and string.find(tostring(err), "single line", 1, true))
				ok, err = pcall(function()
					cx.git:propose_commit(git_pane, {summary = "ok", no_verify = true})
				end)
				assert(not ok and string.find(tostring(err), "unknown field", 1, true))
			"#,
			)
			.exec()
		})
		.unwrap();

		let repo = git::repo(&app, git_pane).unwrap();
		assert_eq!(repo.composer.summary, "feat: draft commit");
		assert_eq!(repo.composer.body, "Body line 1\nBody line 2");
		assert!(repo.composer.amend);
		assert!(repo.composer.stamp > prev_stamp);
		assert_eq!(repo.sel, Selection::Wip);
		assert!(repo.running.is_empty(), "propose_commit must never execute Op::Commit");
		assert_eq!(f.0.head_oid(), head_before);

		// The user's own message is never replaced.
		git::repo_mut(&mut app, git_pane)
			.unwrap()
			.set_summary("what I typed");
		super::super::scoped(&lua, &mut app, &caller, |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local ok, err = pcall(function() cx.git:propose_commit(git_pane, {summary = "x"}) end)
				assert(not ok and string.find(tostring(err), "clear it first", 1, true))
				local function reject(spec)
					local ok, err = pcall(function() cx.git:propose_rebase(git_pane, spec) end)
					assert(not ok and string.find(tostring(err), "propose_rebase", 1, true))
				end
				reject({steps = {}})
				reject({steps = {{sha = middle, action = "drop"}}})
				reject({steps = {{sha = middle, action = "squash"}}})
				reject({steps = {{sha = middle, action = "fixup"}}})
				reject({steps = {{sha = "--exec=true", action = "pick"}}})
				reject({steps = {{sha = middle, action = "pick"}}, bogus = true})
			"#,
			)
			.exec()
		})
		.unwrap();
		assert_eq!(git::repo(&app, git_pane).unwrap().composer.summary, "what I typed");

		let step =
			|sha: &str, operation| ProposedStep { sha: sha.to_owned(), operation, message: None };
		let draft = RebaseProposal {
			mode:       RebaseMode::Rebase,
			onto:       None,
			auto_stash: Some(true),
			steps:      vec![
				step(&middle, RebaseOperation::Pick),
				step(&newest, RebaseOperation::Squash),
			],
		};
		let session = open_rebase_proposal(&mut app, git_pane, &draft).unwrap();
		assert!(
			open_rebase_proposal(&mut app, git_pane, &draft).is_err(),
			"an open plan is never replaced"
		);
		let start = Instant::now();
		while git::repo(&app, git_pane)
			.unwrap()
			.rebase
			.as_ref()
			.expect("the plan stays open")
			.loading
		{
			app.poll();
			assert!(start.elapsed() < Duration::from_secs(15), "timed out listing commits");
			std::thread::sleep(Duration::from_millis(10));
		}
		let repo = git::repo(&app, git_pane).unwrap();
		let plan = repo.rebase.as_ref().unwrap();
		assert_eq!(plan.session_id, session);
		assert_eq!(plan.base, oldest, "the parent of the oldest commit named");
		assert!(plan.auto_stash);

		assert!(linear(&repo.snap, &plan.steps));
		assert!(!linear(&repo.snap, &plan.steps[..1]), "the commit at HEAD is not listed");

		// A squash keeps the whole messages.
		let steps = proposed_steps(&plan.steps, &draft.steps).unwrap();
		assert_eq!(steps[0].operation, RebaseOperation::Reword);
		let message = steps[0].message.as_deref().unwrap();
		assert!(message.contains("second commit body detail"), "{message}");
		assert!(message.contains("third commit"), "{message}");
		// A commit left out would be dropped from the branch.
		assert!(proposed_steps(&plan.steps, &[step(&newest, RebaseOperation::Pick)]).is_err());
		let dropped = [step(&newest, RebaseOperation::Pick), step(&middle, RebaseOperation::Drop)];
		assert!(proposed_steps(&plan.steps, &dropped).is_ok());
		assert!(repo.running.is_empty(), "a proposal runs nothing");
		assert_eq!(f.0.head_oid(), head_before);
	}

	#[test]
	fn git_conflicts_conflict_and_blame_reads_return_structured_on_demand_data() {
		// 1. Merge conflict reads (`conflicts` and 3-way `conflict` hunks).
		let cf = Fixture::new();
		cf.write("shared.txt", "line1\nbase\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "base".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		cf.0.git(&["checkout", "-b", "side"]).unwrap();
		cf.write("shared.txt", "line1\ntheirs\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "side change".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		cf.0.git(&["checkout", "main"]).unwrap();
		cf.write("shared.txt", "line1\nours\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "main change".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		assert!(cf.0.git(&["merge", "side"]).is_err(), "merge must produce conflict");

		let summary = cf.read(Read::Conflicts);
		assert_eq!(summary["operation"], "merge");
		assert_eq!(summary["count"], 1);
		assert_eq!(summary["files"][0]["path"], "shared.txt");
		assert_eq!(summary["files"][0]["kind"], "both modified");

		let detail = cf.read(Read::Conflict { path: String::from("shared.txt") });
		assert_eq!(detail["path"], "shared.txt");
		assert_eq!(detail["operation"], "merge");
		assert_eq!(detail["kind"], "text");
		assert_eq!(detail["resolved"], false);
		assert_eq!(detail["conflict_count"], 1);
		assert_eq!(detail["unresolved_count"], 1);
		let hunk = &detail["hunks"][0];
		assert_eq!(hunk["ours"], json!(["ours"]));
		assert_eq!(hunk["theirs"], json!(["theirs"]));
		assert_eq!(hunk["base"], json!(["base"]));
		assert_eq!(hunk["ours_start"], 2);
		assert_eq!(hunk["resolved"], false);

		// In-RAM MergeSession cache reflects resolved state without git I/O.
		let mut doc = merge::read_conflict(&cf.0, "shared.txt").unwrap();
		doc.conflict_mut(0).unwrap().take_chunk(Diff3Side::Left);
		let resolved = conflict_doc_json(&doc, BinarySelection::None);
		assert_eq!(resolved["resolved"], true);
		assert_eq!(resolved["unresolved_count"], 0);
		assert_eq!(resolved["hunks"][0]["resolved"], true);
		assert_eq!(resolved["hunks"][0]["output"], json!(["ours"]));

		let (working, operation) = read::status(&cf.0).unwrap();
		let mut merge_session = MergeSession::loading(String::from("shared.txt"));
		merge_session.doc = Some(doc);
		let cached_summary = conflicts_json(&working, operation.as_ref(), Some(&merge_session));
		assert_eq!(cached_summary["active_file"], "shared.txt");
		assert_eq!(cached_summary["unresolved_hunks"], 0);
		assert_eq!(cached_summary["files"][0]["active"], true);

		// 2. On-demand blame reads with collapsing, line slicing, and range cap.
		let bf = Fixture::new();
		bf.write("blame.txt", "a1\na2\n");
		stencil_git::ops::execute(&bf.0, &Op::Stage(vec!["blame.txt".into()])).unwrap();
		stencil_git::ops::execute(&bf.0, &Op::Commit {
			summary:   "commit one".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		bf.write("blame.txt", "a1\na2\nb3\nb4\n");
		stencil_git::ops::execute(&bf.0, &Op::Stage(vec!["blame.txt".into()])).unwrap();
		stencil_git::ops::execute(&bf.0, &Op::Commit {
			summary:   "commit two".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		bf.write("blame.txt", "a1\na2\nb3\nb4\nc5\n");
		stencil_git::ops::execute(&bf.0, &Op::Stage(vec!["blame.txt".into()])).unwrap();
		stencil_git::ops::execute(&bf.0, &Op::Commit {
			summary:   "commit three".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();

		let full = bf.read(Read::Blame {
			path:      String::from("blame.txt"),
			rev:       None,
			from_line: None,
			to_line:   None,
			limit:     DEFAULT_BLAME_RANGES,
		});
		assert_eq!(full["total_lines"], 5);
		assert_eq!(full["truncated"], false);
		assert_eq!(full["more_ranges"], 0);
		let ranges = full["ranges"].as_array().unwrap();
		assert_eq!(ranges.len(), 3);
		assert_eq!(
			(ranges[0]["line_start"].as_u64(), ranges[0]["line_end"].as_u64()),
			(Some(1), Some(2))
		);
		assert_eq!(ranges[0]["summary"], "commit one");
		assert_eq!(ranges[0]["author"], "Test");
		assert_eq!(
			(ranges[1]["line_start"].as_u64(), ranges[1]["line_end"].as_u64()),
			(Some(3), Some(4))
		);
		assert_eq!(ranges[1]["summary"], "commit two");
		assert_eq!(
			(ranges[2]["line_start"].as_u64(), ranges[2]["line_end"].as_u64()),
			(Some(5), Some(5))
		);
		assert_eq!(ranges[2]["summary"], "commit three");

		let sliced = bf.read(Read::Blame {
			path:      String::from("blame.txt"),
			rev:       None,
			from_line: Some(2),
			to_line:   Some(4),
			limit:     DEFAULT_BLAME_RANGES,
		});
		let sliced_ranges = sliced["ranges"].as_array().unwrap();
		assert_eq!(sliced_ranges.len(), 2);
		assert_eq!(
			(sliced_ranges[0]["line_start"].as_u64(), sliced_ranges[0]["line_end"].as_u64()),
			(Some(2), Some(2))
		);
		assert_eq!(
			(sliced_ranges[1]["line_start"].as_u64(), sliced_ranges[1]["line_end"].as_u64()),
			(Some(3), Some(4))
		);

		let capped = bf.read(Read::Blame {
			path:      String::from("blame.txt"),
			rev:       None,
			from_line: None,
			to_line:   None,
			limit:     1,
		});
		assert_eq!(capped["ranges"].as_array().unwrap().len(), 1);
		assert_eq!(capped["truncated"], true);
		assert_eq!(capped["more_ranges"], 2);

		// Symbolic refs resolve to commit OIDs (so moving `HEAD` is never stale),
		// and unknown revisions fail cleanly.
		let at_head = bf.read(Read::Blame {
			path:      String::from("blame.txt"),
			rev:       Some(String::from("HEAD")),
			from_line: None,
			to_line:   None,
			limit:     DEFAULT_BLAME_RANGES,
		});
		assert_eq!(at_head["total_lines"], 5);
		bf.write("blame.txt", "a1\na2\nb3\nb4\nc5\nd6\n");
		stencil_git::ops::execute(&bf.0, &Op::Stage(vec!["blame.txt".into()])).unwrap();
		stencil_git::ops::execute(&bf.0, &Op::Commit {
			summary:   "commit four".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		let at_new_head = bf.read(Read::Blame {
			path:      String::from("blame.txt"),
			rev:       Some(String::from("HEAD")),
			from_line: None,
			to_line:   None,
			limit:     DEFAULT_BLAME_RANGES,
		});
		assert_eq!(at_new_head["total_lines"], 6);
		assert_eq!(at_new_head["ranges"][3]["summary"], "commit four");

		let bad_rev = read_at(bf.0.root.clone(), bf.0.config.clone(), Read::Blame {
			path:      String::from("blame.txt"),
			rev:       Some(String::from("no-such-ref")),
			from_line: None,
			to_line:   None,
			limit:     DEFAULT_BLAME_RANGES,
		});
		assert!(bad_rev.is_err());
	}

	#[test]
	fn git_conflicts_skips_ram_fast_path_for_provisional_snapshot() {
		use tern_plugins::{
			clock::Clock,
			vm::{Awaitable, Context, Owner, Profile, Setup, Vm},
		};

		let cf = Fixture::new();
		cf.write("shared.txt", "line1\nbase\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "base".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		cf.0.git(&["checkout", "-b", "side"]).unwrap();
		cf.write("shared.txt", "line1\ntheirs\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "side change".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		cf.0.git(&["checkout", "main"]).unwrap();
		cf.write("shared.txt", "line1\nours\nline3\n");
		stencil_git::ops::execute(&cf.0, &Op::Stage(vec!["shared.txt".into()])).unwrap();
		stencil_git::ops::execute(&cf.0, &Op::Commit {
			summary:   "main change".into(),
			body:      String::new(),
			amend:     false,
			push:      false,
			no_verify: false,
			gpg_sign:  Some(false),
		})
		.unwrap();
		assert!(cf.0.git(&["merge", "side"]).is_err(), "merge must produce conflict");

		let mut app = Tern::new(crate::session::Session::new(
			crate::settings::Settings::default(),
			cf.0.root.clone(),
			true,
		));
		app.session.set_wake(stencil_thread::Wake::Noop);
		let root = Place::local(cf.0.root.clone());
		let git_pane = app.session.open_git(root.clone());
		let start = Instant::now();
		loop {
			let _ = app.session.repos.open(&root);
			app.poll();
			if app.session.repos.get(&root).is_some() {
				break;
			}
			assert!(start.elapsed() < Duration::from_secs(15), "timed out opening repo");
			std::thread::sleep(Duration::from_millis(10));
		}

		// Replace the repo's snapshot with an empty provisional cache snapshot
		// (has_snapshot() == true, ready == false, snap.provisional == true).
		let repo = app.session.repos.get_mut(&root).unwrap();
		repo.ready = false;
		repo.set_snapshot(Rc::new(Snapshot { provisional: true, ..Snapshot::default() }));
		assert!(repo.has_snapshot());

		let vm_dir = tempfile::tempdir().expect("vm tempdir");
		let vm = Vm::new(Setup {
			context: Context::Window,
			owner:   Owner {
				id: String::from("test"),
				name: String::from("Test"),
				dir: vm_dir.path().to_path_buf(),
				..Owner::default()
			},
			data:    vm_dir.path().join("data"),
			wake:    stencil_thread::Wake::Noop,
			clock:   Clock::default(),
			profile: Profile::Plugin,
		})
		.expect("vm");
		vm.lua()
			.globals()
			.set("git_pane", lua_id(git_pane))
			.unwrap();
		let caller = Caller::Plugin(String::from("test"));
		let data = super::super::scoped(vm.lua(), &mut app, &caller, |cx| {
			vm.lua().globals().set("cx", cx)?;
			vm.lua()
				.load("return cx.git:conflicts(git_pane)")
				.eval::<AnyUserData>()
		})
		.expect("conflicts call");
		let id = data.borrow::<Awaitable>().expect("awaitable").id;
		let deadline = Instant::now() + Duration::from_secs(10);
		let value = loop {
			crate::plugins::pending::poll(&mut app);
			if let Some(outcome) = vm.outcome(id) {
				break outcome.expect("conflicts outcome");
			}
			assert!(Instant::now() < deadline, "conflicts never settled");
			std::thread::sleep(Duration::from_millis(5));
		};
		let tbl = value.as_table().expect("conflicts table");
		assert_eq!(tbl.get::<String>("operation").unwrap(), "merge");
		assert_eq!(tbl.get::<usize>("count").unwrap(), 1);
		let files: Table = tbl.get("files").unwrap();
		let first: Table = files.get(1).unwrap();
		assert_eq!(first.get::<String>("path").unwrap(), "shared.txt");
	}
}

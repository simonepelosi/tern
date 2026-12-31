//! Read-first GitHub pull request & issue cache API exposed as `cx.github`.
//!
//! Every read method (`pr`, `files`, `diff`, `threads`, `checks`) pulls on
//! demand strictly from `app.github`'s in-memory cache with zero network or
//! subprocess calls, returning `nil` when the requested item is not cached.
//! `open` opens or navigates a GitHub block using Tern's existing block helper.

use std::fmt::Write as _;

use mlua::{Table, UserData, UserDataMethods, Value};
use serde_json::{Value as Json, json};
use stencil_git::model::RowKind;
use tern_plugins::api::json;

use super::{Shared, borrow, lua_id, resolve_spec};
use crate::{
	github::{
		PullTab, Query, Repo, RunFilter, State, Target,
		diff::{Change, FileDiff},
		model::{Actor, Check, Outcome, Pull, ReviewComment, ReviewRequest},
	},
	session::{Pane, file::Where},
	view::{
		Tern,
		github::{self, ReviewThread},
	},
};

/// Maximum unified diff bytes returned by `cx.github:diff` before truncating.
const DIFF_MAX_BYTES: usize = 64 * 1024;

/// The scoped GitHub cache API shared by plugins and Carly.
pub(super) struct GitHubCx<'a> {
	/// The window holding the GitHub cache and session panes.
	pub(super) app: Shared<'a>,
}

impl UserData for GitHubCx<'_> {
	fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
		methods.add_method("pr", |lua, cx, target: Value| {
			let app = borrow(&cx.app)?;
			let Some(resolved) = resolve_pull(&app, target)? else {
				return Ok(Value::Nil);
			};
			let Some(pull) = app
				.github
				.get::<Pull>(&Query::Pull(resolved.repo.clone(), resolved.number))
			else {
				return Ok(Value::Nil);
			};
			json::from_json(lua, &pr_json(&resolved, pull))
		});
		methods.add_method("files", |lua, cx, target: Value| {
			let app = borrow(&cx.app)?;
			let Some(resolved) = resolve_pull(&app, target)? else {
				return Ok(Value::Nil);
			};
			let Some(files) = files_json(&app, &resolved) else {
				return Ok(Value::Nil);
			};
			json::from_json(lua, &files)
		});
		methods.add_method("diff", |lua, cx, (target, path): (Value, String)| {
			let app = borrow(&cx.app)?;
			let Some(resolved) = resolve_pull(&app, target)? else {
				return Ok(Value::Nil);
			};
			let Some(diffs) = app
				.github
				.get::<Vec<FileDiff>>(&Query::Diff(resolved.repo, resolved.number))
			else {
				return Ok(Value::Nil);
			};
			let Some(file) = diffs.iter().find(|f| f.path == path).or_else(|| {
				diffs
					.iter()
					.find(|f| f.from.as_deref() == Some(path.as_str()))
			}) else {
				return Ok(Value::Nil);
			};
			lua.create_string(format_file_diff(file)).map(Value::String)
		});
		methods.add_method("threads", |lua, cx, (target, opts): (Value, Option<Table>)| {
			let outdated = option::<bool>(opts.as_ref(), "outdated")?.unwrap_or(true);
			let app = borrow(&cx.app)?;
			let Some(resolved) = resolve_pull(&app, target)? else {
				return Ok(Value::Nil);
			};
			let Some(comments) = app
				.github
				.get::<Vec<ReviewComment>>(&Query::ReviewComments(resolved.repo, resolved.number))
			else {
				return Ok(Value::Nil);
			};
			let list: Vec<Json> = github::review_threads(comments)
				.into_iter()
				.filter(|t| outdated || !t.outdated())
				.map(|t| thread_json(&t))
				.collect();
			json::from_json(lua, &Json::Array(list))
		});
		methods.add_method("checks", |lua, cx, target: Value| {
			let app = borrow(&cx.app)?;
			let Some(resolved) = resolve_pull(&app, target)? else {
				return Ok(Value::Nil);
			};
			let Some(pull) = app
				.github
				.get::<Pull>(&Query::Pull(resolved.repo, resolved.number))
			else {
				return Ok(Value::Nil);
			};
			let list: Vec<Json> = pull
				.status_check_rollup
				.iter()
				.map(|check| check_json(&app, check))
				.collect();
			json::from_json(lua, &Json::Array(list))
		});
		methods.add_method("open", |_, cx, (target, opts): (Value, Option<Table>)| {
			let target = parse_open_target(target)?;
			let mut app = borrow(&cx.app)?;
			let focus = app.session.focus_id();
			let id = match parse_open_how(opts.as_ref(), focus)? {
				OpenPlacement::Here(Some(focused))
					if app.session.pane(focused).is_some_and(Pane::is_github) =>
				{
					github::navigate(&mut app, focused, target);
					focused
				},
				OpenPlacement::Here(focused) => {
					let how = focused.map_or(Where::Default, Where::Replace);
					github::open_where(&mut app, target, how)
				},
				OpenPlacement::Where(how) => github::open_where(&mut app, target, how),
			};
			Ok(lua_id(id))
		});
	}
}

/// A resolved pull request reference, optionally tied to an open GitHub pane.
struct ResolvedPull {
	/// Its repository.
	repo:   Repo,
	/// Its PR number.
	number: u64,
	/// Open GitHub block showing this PR, when one exists.
	pane:   Option<u64>,
	/// Active tab on that block, if known.
	tab:    Option<PullTab>,
}

/// Where `cx.github:open` places a target.
enum OpenPlacement {
	/// Reuse the focused GitHub block in place, or replace the focused pane.
	Here(Option<u64>),
	/// Open via [`github::open_where`].
	Where(Where),
}

/// Reads an optional typed field from a Lua options table.
fn option<T: mlua::FromLua>(opts: Option<&Table>, key: &str) -> mlua::Result<Option<T>> {
	opts.map_or(Ok(None), |opts| opts.get(key))
}

/// Finds an open GitHub pane showing `(repo, number)`, preferring the focused
/// pane.
fn find_pane_for_pull(app: &Tern, repo: &Repo, number: u64) -> Option<(u64, PullTab)> {
	let matches = |pane: &Pane| match &pane.github()?.target {
		Target::Pull { repo: r, number: n, tab } if r == repo && *n == number => {
			Some((pane.id, *tab))
		},
		_ => None,
	};
	app.session
		.focused()
		.and_then(matches)
		.or_else(|| app.session.panes.iter().find_map(matches))
}

/// Pull request shown by GitHub block `id`, if any.
fn pull_from_pane(app: &Tern, id: u64) -> Option<ResolvedPull> {
	let Target::Pull { repo, number, tab } = app.session.pane(id)?.github()?.target.clone() else {
		return None;
	};
	Some(ResolvedPull { repo, number, pane: Some(id), tab: Some(tab) })
}

/// Resolves a PR target from `nil` (focused pane), a pane id, a resolve spec
/// (`"@focused"`), a PR URL, or a `{ owner, repo, number }` table.
fn resolve_pull(app: &Tern, target: Value) -> mlua::Result<Option<ResolvedPull>> {
	match target {
		Value::Nil => Ok(app
			.session
			.focus_id()
			.and_then(|id| pull_from_pane(app, id))),
		Value::Integer(_) | Value::Number(_) => {
			Ok(super::read::resolve(app, target)?.and_then(|id| pull_from_pane(app, id)))
		},
		Value::String(s) => {
			let text = s.to_str()?;
			if let Some(Target::Pull { repo, number, tab }) = Target::parse(&text) {
				let found = find_pane_for_pull(app, &repo, number);
				return Ok(Some(ResolvedPull {
					repo,
					number,
					pane: found.map(|(id, _)| id),
					tab: found.map(|(_, t)| t).or(Some(tab)),
				}));
			}
			Ok(resolve_spec(&app.session, &text).and_then(|id| pull_from_pane(app, id)))
		},
		Value::Table(spec) => {
			let repo = parse_repo_table(&spec)?;
			let number = parse_positive_u64(&spec, "number")?;
			let found = find_pane_for_pull(app, &repo, number);
			Ok(Some(ResolvedPull {
				repo,
				number,
				pane: found.map(|(id, _)| id),
				tab: found.map(|(_, t)| t),
			}))
		},
		_ => Err(mlua::Error::runtime(
			"cx.github: target must be a pane id, resolve spec, PR URL, or { owner, repo, number } \
			 table",
		)),
	}
}

/// Parses `{ owner, repo }` (or `{ repo = "owner/name" }`) from `spec`.
fn parse_repo_table(spec: &Table) -> mlua::Result<Repo> {
	let owner: Option<String> = spec.get("owner")?;
	let repo: Option<String> = spec.get("repo")?;
	let name: Option<String> = spec.get("name")?;
	if let Some(owner) = owner {
		if owner.is_empty() {
			return Err(mlua::Error::runtime("cx.github: spec requires `owner` and `repo`"));
		}
		let repo = repo
			.or(name)
			.filter(|s| !s.is_empty())
			.ok_or_else(|| mlua::Error::runtime("cx.github: spec requires `repo`"))?;
		return Repo::validated(&owner, &repo).ok_or_else(|| {
			mlua::Error::runtime(
				"cx.github: `owner` and `repo` must be valid GitHub repository segments",
			)
		});
	}
	if let Some(full) = repo.filter(|s| !s.trim().is_empty()) {
		return Repo::parse(&full).ok_or_else(|| {
			mlua::Error::runtime(
				"cx.github: spec requires `owner` and `repo` (or `repo = \"owner/name\"`)",
			)
		});
	}
	Err(mlua::Error::runtime("cx.github: spec requires `owner` and `repo`"))
}

/// Parses a positive integer field `field` from `spec`.
fn parse_positive_u64(spec: &Table, field: &str) -> mlua::Result<u64> {
	parse_optional_positive_u64(spec, field)?.ok_or_else(|| {
		mlua::Error::runtime(format!("cx.github: `{field}` must be a positive integer"))
	})
}

/// Parses an optional positive integer field `field` from `spec`.
fn parse_optional_positive_u64(spec: &Table, field: &str) -> mlua::Result<Option<u64>> {
	match spec.get::<Value>(field)? {
		Value::Nil => Ok(None),
		Value::Integer(n) if n > 0 => Ok(Some(n.cast_unsigned())),
		Value::Number(n)
			if n.is_finite() && n.fract() == 0.0 && n >= 1.0 && n <= (1u64 << 53) as f64 =>
		{
			Ok(Some(n as u64))
		},
		_ => Err(mlua::Error::runtime(format!("cx.github: `{field}` must be a positive integer"))),
	}
}

/// Parses an optional pull request tab name.
fn parse_pull_tab(tab: Option<&str>) -> mlua::Result<PullTab> {
	match tab.map(str::to_ascii_lowercase).as_deref() {
		None | Some("conversation" | "convo") => Ok(PullTab::Conversation),
		Some("commits") => Ok(PullTab::Commits),
		Some("checks") => Ok(PullTab::Checks),
		Some("files" | "changes") => Ok(PullTab::Files),
		Some(other) => {
			Err(mlua::Error::runtime(format!("cx.github:open: unknown pull request tab `{other}`")))
		},
	}
}

/// Parses a URL string or table spec into a [`Target`] for `cx.github:open`.
fn parse_open_target(target: Value) -> mlua::Result<Target> {
	match target {
		Value::String(s) => {
			let text = s.to_str()?;
			Target::parse(&text).ok_or_else(|| {
				mlua::Error::runtime(format!(
					"cx.github:open: `{text}` is not a supported GitHub page URL"
				))
			})
		},
		Value::Table(spec) => {
			if let Some(url) = spec.get::<Option<String>>("url")? {
				return Target::parse(&url).ok_or_else(|| {
					mlua::Error::runtime(format!(
						"cx.github:open: `{url}` is not a supported GitHub page URL"
					))
				});
			}
			let repo = parse_repo_table(&spec)?;
			if !matches!(spec.get::<Value>("run")?, Value::Nil) {
				let id = parse_positive_u64(&spec, "run")?;
				let job = parse_optional_positive_u64(&spec, "job")?;
				return Ok(Target::Run { repo, id, job });
			}
			if !matches!(spec.get::<Value>("number")?, Value::Nil) {
				let number = parse_positive_u64(&spec, "number")?;
				let kind = spec
					.get::<Option<String>>("kind")?
					.or(spec.get::<Option<String>>("page")?);
				match kind.map(|k| k.to_ascii_lowercase()).as_deref() {
					None | Some("pull" | "pr") => {
						let tab = parse_pull_tab(spec.get::<Option<String>>("tab")?.as_deref())?;
						return Ok(Target::Pull { repo, number, tab });
					},
					Some("issue") => return Ok(Target::Issue { repo, number }),
					Some(other) => {
						return Err(mlua::Error::runtime(format!(
							"cx.github:open: unknown kind `{other}` (expected pull, pr, or issue)"
						)));
					},
				}
			}
			if let Some(page) = spec.get::<Option<String>>("page")? {
				return match page.to_ascii_lowercase().as_str() {
					"pulls" => Ok(Target::Pulls { repo, state: State::Open, query: String::new() }),
					"issues" => Ok(Target::Issues { repo, state: State::Open, query: String::new() }),
					"runs" | "actions" => Ok(Target::Runs { repo, filter: RunFilter::default() }),
					other => {
						Err(mlua::Error::runtime(format!("cx.github:open: unknown page `{other}`")))
					},
				};
			}
			Err(mlua::Error::runtime(
				"cx.github:open: spec requires `url`, `number`, `run`, or `page`",
			))
		},
		_ => Err(mlua::Error::runtime("cx.github:open: target must be a GitHub URL or spec table")),
	}
}

/// Parses `opts.how` for `cx.github:open`.
fn parse_open_how(opts: Option<&Table>, focus: Option<u64>) -> mlua::Result<OpenPlacement> {
	match option::<String>(opts, "how")?.as_deref() {
		None | Some("beside" | "split" | "default") => Ok(OpenPlacement::Where(Where::Beside)),
		Some("tab") => Ok(OpenPlacement::Where(Where::Tab)),
		Some("here" | "replace") => Ok(OpenPlacement::Here(focus)),
		Some("below") => Ok(OpenPlacement::Where(Where::Below)),
		Some(other) => Err(mlua::Error::runtime(format!(
			"cx.github:open: unknown placement `{other}` (expected beside, tab, here, or below)"
		))),
	}
}

/// Serializes cached PR metadata for `cx.github:pr`.
fn pr_json(resolved: &ResolvedPull, pull: &Pull) -> Json {
	let mergeable = if !pull.mergeable.is_empty() {
		pull.mergeable.to_ascii_lowercase()
	} else if !pull.merge_state_status.is_empty() {
		pull.merge_state_status.to_ascii_lowercase()
	} else {
		String::from("unknown")
	};
	let mut reviewers: Vec<Json> = pull
		.latest_reviews
		.iter()
		.filter_map(|r| {
			let login = r.author.as_ref().map(Actor::shown)?;
			Some(json!({
				"login": login,
				"state": r.state.to_ascii_lowercase(),
			}))
		})
		.collect();
	for req in &pull.review_requests {
		let login = req.shown();
		if !login.is_empty() {
			reviewers.push(json!({
				"login": login,
				"state": "requested",
			}));
		}
	}
	json!({
		"owner": resolved.repo.owner,
		"repo": resolved.repo.name,
		"number": pull.number,
		"title": pull.title,
		"body": pull.body,
		"url": pull.url,
		"state": pull.state.to_ascii_lowercase(),
		"draft": pull.is_draft,
		"author": pull.author.as_ref().map(Actor::shown),
		"base": pull.base_ref_name,
		"head": pull.head_label(),
		"head_sha": pull.head_ref_oid,
		"mergeable": mergeable,
		"merge_state": pull.merge_state_status.to_ascii_lowercase(),
		"review_decision": pull.review_decision.to_ascii_lowercase(),
		"additions": pull.additions,
		"deletions": pull.deletions,
		"changed_files": pull.changed_files,
		"commits": pull.commits.len(),
		"created_at": pull.created_at,
		"updated_at": pull.updated_at,
		"labels": pull.labels.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(),
		"assignees": pull.assignees.iter().map(Actor::shown).collect::<Vec<_>>(),
		"reviewers": reviewers,
		"requested_reviewers": pull
			.review_requests
			.iter()
			.map(ReviewRequest::shown)
			.filter(|s| !s.is_empty())
			.collect::<Vec<_>>(),
		"active_tab": resolved.tab.map(|t| format!("{t:?}").to_ascii_lowercase()),
	})
}

/// Lowercase status string for [`Change`].
const fn change_status(change: Change) -> &'static str {
	match change {
		Change::Added => "added",
		Change::Modified => "modified",
		Change::Deleted => "deleted",
		Change::Renamed => "renamed",
		Change::Copied => "copied",
	}
}

/// Serializes cached changed files for `cx.github:files`.
fn files_json(app: &Tern, resolved: &ResolvedPull) -> Option<Json> {
	let viewed = |path: &str| {
		resolved
			.pane
			.is_some_and(|pane| github::file_viewed(app, pane, path))
	};
	if let Some(diffs) = app
		.github
		.get::<Vec<FileDiff>>(&Query::Diff(resolved.repo.clone(), resolved.number))
	{
		let list: Vec<Json> = diffs
			.iter()
			.map(|f| {
				json!({
					"path": f.path,
					"from": f.from,
					"status": change_status(f.change),
					"additions": f.adds,
					"deletions": f.dels,
					"binary": f.binary,
					"viewed": viewed(&f.path),
				})
			})
			.collect();
		return Some(Json::Array(list));
	}
	let pull = app
		.github
		.get::<Pull>(&Query::Pull(resolved.repo.clone(), resolved.number))?;
	let list: Vec<Json> = pull
		.files
		.iter()
		.map(|f| {
			json!({
				"path": f.path,
				"status": change_status(Change::of(&f.change_type)),
				"additions": f.additions,
				"deletions": f.deletions,
				"viewed": viewed(&f.path),
			})
		})
		.collect();
	Some(Json::Array(list))
}

/// Reconstructs a bounded unified diff patch string from a cached [`FileDiff`].
fn format_file_diff(file: &FileDiff) -> String {
	let old_path = file.from.as_deref().unwrap_or(&file.path);
	let mut out = String::new();
	let _ = writeln!(out, "diff --git a/{old_path} b/{}", file.path);
	if let Some((old_mode, new_mode)) = &file.modes {
		let _ = writeln!(out, "old mode {old_mode}");
		let _ = writeln!(out, "new mode {new_mode}");
	}
	if let Some(from) = &file.from {
		if file.change == Change::Copied {
			let _ = writeln!(out, "copy from {from}");
			let _ = writeln!(out, "copy to {}", file.path);
		} else {
			let _ = writeln!(out, "rename from {from}");
			let _ = writeln!(out, "rename to {}", file.path);
		}
	}
	if file.binary {
		let _ = writeln!(out, "Binary files a/{old_path} and b/{} differ", file.path);
		return out;
	}
	let Some(doc) = &file.doc else {
		return out;
	};
	let old_hdr = if file.change == Change::Added {
		String::from("/dev/null")
	} else {
		format!("a/{old_path}")
	};
	let new_hdr = if file.change == Change::Deleted {
		String::from("/dev/null")
	} else {
		format!("b/{}", file.path)
	};
	let _ = writeln!(out, "--- {old_hdr}");
	let _ = writeln!(out, "+++ {new_hdr}");

	let mut next_hunk = 0usize;
	let mut pending_adds: Vec<&str> = Vec::new();
	let flush_adds = |out: &mut String, adds: &mut Vec<&str>| {
		for line in adds.drain(..) {
			out.push('+');
			out.push_str(line);
			out.push('\n');
			if out.len() > DIFF_MAX_BYTES {
				break;
			}
		}
	};
	for (idx, row) in doc.rows.iter().enumerate() {
		match row.kind {
			RowKind::Hunk => {
				flush_adds(&mut out, &mut pending_adds);
				let hunk = if let Some(h) = doc.hunks.get(next_hunk).filter(|h| h.row == idx) {
					next_hunk += 1;
					Some(h)
				} else {
					doc.hunks.iter().find(|h| h.row == idx)
				};
				if let Some(hunk) = hunk {
					out.push_str(&hunk.header);
					out.push('\n');
				}
			},
			RowKind::Context => {
				flush_adds(&mut out, &mut pending_adds);
				if let Some(line) = row.new.as_ref().or(row.old.as_ref()) {
					out.push(' ');
					out.push_str(line.source());
					out.push('\n');
				}
			},
			RowKind::Deleted => {
				if let Some(line) = &row.old {
					out.push('-');
					out.push_str(line.source());
					out.push('\n');
				}
			},
			RowKind::Changed => {
				if let Some(line) = &row.old {
					out.push('-');
					out.push_str(line.source());
					out.push('\n');
				}
				if let Some(line) = &row.new {
					pending_adds.push(line.source());
				}
			},
			RowKind::Added => {
				flush_adds(&mut out, &mut pending_adds);
				if let Some(line) = &row.new {
					out.push('+');
					out.push_str(line.source());
					out.push('\n');
				}
			},
		}
		if out.len() > DIFF_MAX_BYTES {
			break;
		}
	}
	if out.len() <= DIFF_MAX_BYTES {
		flush_adds(&mut out, &mut pending_adds);
	}
	if out.len() > DIFF_MAX_BYTES {
		let mut end = DIFF_MAX_BYTES;
		while end > 0 && !out.is_char_boundary(end) {
			end -= 1;
		}
		if let Some(nl) = out[..end].rfind('\n') {
			end = nl + 1;
		}
		out.truncate(end);
		out.push_str("... [truncated]\n");
	}
	out
}

/// Serializes one review thread for `cx.github:threads`.
fn thread_json(thread: &ReviewThread<'_>) -> Json {
	let root = thread.root;
	let replies: Vec<Json> = thread
		.replies
		.iter()
		.map(|r| {
			json!({
				"id": r.id,
				"author": r.user.as_ref().map_or("ghost", Actor::shown),
				"body": r.body,
				"created_at": r.created_at,
				"url": r.html_url,
			})
		})
		.collect();
	json!({
		"id": root.id,
		"file": root.path,
		"line": root.line.or(root.original_line),
		"start_line": root.start_line.or(root.original_start_line),
		"side": root.side.as_deref().unwrap_or("RIGHT"),
		"author": root.user.as_ref().map_or("ghost", Actor::shown),
		"body": root.body,
		"outdated": thread.outdated(),
		"created_at": root.created_at,
		"url": root.html_url,
		"replies": replies,
	})
}

/// Lowercase outcome label for [`Outcome`].
const fn outcome_str(outcome: Outcome) -> &'static str {
	match outcome {
		Outcome::Pending => "pending",
		Outcome::Success => "success",
		Outcome::Failure => "failure",
		Outcome::Cancelled => "cancelled",
		Outcome::Skipped => "skipped",
		Outcome::Neutral => "neutral",
		Outcome::ActionRequired => "action_required",
	}
}

/// Serializes one check run or commit status for `cx.github:checks`.
fn check_json(app: &Tern, check: &Check) -> Json {
	let (status, conclusion) = if check.kind == "StatusContext" {
		(check.state.to_ascii_lowercase(), check.state.to_ascii_lowercase())
	} else {
		(check.status.to_ascii_lowercase(), check.conclusion.to_ascii_lowercase())
	};
	let excerpt = github::cached_check_excerpt(app, check);
	let mut obj = json!({
		"name": check.label(),
		"status": status,
		"conclusion": conclusion,
		"outcome": outcome_str(check.outcome()),
		"url": check.link(),
	});
	if let Some(map) = obj.as_object_mut()
		&& let Some(excerpt) = excerpt
	{
		map.insert("summary".into(), json!(excerpt));
	}
	obj
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use mlua::Lua;

	use super::*;
	use crate::{github::Source, plugins::ops::Caller, session::Session, settings::Settings};

	fn settle_github(app: &mut Tern) {
		for _ in 0..500 {
			let _ = app.github.poll(0.0);
			if !app.github.busy() {
				return;
			}
			std::thread::sleep(Duration::from_millis(2));
		}
		panic!("github fixture queries never settled");
	}

	fn seeded_app() -> (Tern, tempfile::TempDir, u64) {
		let dir = tempfile::tempdir().expect("tempdir");
		let repo_dir = dir.path().join("stencil-hq/tern");
		std::fs::create_dir_all(&repo_dir).expect("repo dir");
		let pull = json!({
			"number": 91,
			"title": "feat: bridge",
			"body": "Full PR description here.",
			"state": "OPEN",
			"isDraft": false,
			"author": {"login": "grace"},
			"baseRefName": "main",
			"headRefName": "bridge",
			"headRefOid": "abc1234",
			"mergeable": "MERGEABLE",
			"mergeStateStatus": "CLEAN",
			"reviewDecision": "APPROVED",
			"additions": 10,
			"deletions": 2,
			"changedFiles": 2,
			"url": "https://github.com/stencil-hq/tern/pull/91",
			"labels": [{"name": "enhancement"}],
			"assignees": [{"login": "ada"}],
			"latestReviews": [{"author": {"login": "linus"}, "state": "APPROVED"}],
			"reviewRequests": [{"login": "mira"}],
			"files": [
				{"path": "src/lib.rs", "additions": 8, "deletions": 2, "changeType": "MODIFIED"},
				{"path": "src/huge.txt", "additions": 2, "deletions": 0, "changeType": "ADDED"},
			],
			"commits": [{"oid": "abc1234", "messageHeadline": "init"}],
			"statusCheckRollup": [
				{
					"__typename": "CheckRun",
					"workflowName": "CI",
					"name": "test",
					"status": "COMPLETED",
					"conclusion": "FAILURE",
					"detailsUrl": "https://github.com/stencil-hq/tern/actions/runs/7001/job/8002",
				},
				{
					"__typename": "CheckRun",
					"workflowName": "CI",
					"name": "lint",
					"status": "COMPLETED",
					"conclusion": "SUCCESS",
					"detailsUrl": "https://github.com/stencil-hq/tern/actions/runs/7001/job/8001",
				},
			],
		});
		let mut huge_diff = String::from(
			"diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 \
			 @@\n-old_line();\n+new_line();\n keep();\ndiff --git a/src/huge.txt b/src/huge.txt\nnew \
			 file mode 100644\n--- /dev/null\n+++ b/src/huge.txt\n@@ -0,0 +1,2000 @@\n",
		);
		for i in 0..2000 {
			let _ = writeln!(huge_diff, "+line-{i:04}-{}", "x".repeat(48));
		}
		let comments = json!([
			{
				"id": 10,
				"path": "src/lib.rs",
				"line": 2,
				"original_line": 2,
				"side": "RIGHT",
				"user": {"login": "ada"},
				"body": "Please rename new_line",
				"html_url": "https://github.com/stencil-hq/tern/pull/91#discussion_r10",
			},
			{
				"id": 11,
				"in_reply_to_id": 10,
				"path": "src/lib.rs",
				"line": 2,
				"side": "RIGHT",
				"user": {"login": "grace"},
				"body": "Good catch",
			},
			{
				"id": 12,
				"path": "src/lib.rs",
				"line": null,
				"original_line": 5,
				"side": "RIGHT",
				"user": {"login": "linus"},
				"body": "Outdated comment",
			},
		]);
		let run_json =
			json!({"id": 7001, "display_title": "CI", "status": "completed", "conclusion": "failure"});
		let jobs_json = json!({
			"jobs": [{
				"id": 8002,
				"run_id": 7001,
				"name": "test",
				"status": "completed",
				"conclusion": "failure",
				"steps": [
					{"name": "Run cargo test", "status": "completed", "conclusion": "failure", "number": 1},
				],
			}],
		});
		let artifacts_json = json!({"artifacts": []});
		let annotations_json = json!([{
			"path": "src/lib.rs",
			"start_line": 2,
			"end_line": 2,
			"annotation_level": "failure",
			"message": "assertion `left == right` failed",
		}]);
		let job_log =
			"test\tRun cargo test\t2026-12-20T17:55:18.00Z thread 'main' panicked at src/lib.rs:2\n";

		std::fs::write(repo_dir.join("pull-91.json"), pull.to_string()).expect("pull");
		std::fs::write(repo_dir.join("pull-91.diff"), huge_diff).expect("diff");
		std::fs::write(repo_dir.join("review-comments-91.json"), comments.to_string())
			.expect("comments");
		std::fs::write(repo_dir.join("run-7001.json"), run_json.to_string()).expect("run");
		std::fs::write(repo_dir.join("run-7001-jobs.json"), jobs_json.to_string()).expect("jobs");
		std::fs::write(repo_dir.join("run-7001-artifacts.json"), artifacts_json.to_string())
			.expect("artifacts");
		std::fs::write(repo_dir.join("annotations-8002.json"), annotations_json.to_string())
			.expect("annotations");
		std::fs::write(repo_dir.join("log-8002.txt"), job_log).expect("log");

		let mut app = Tern::new(Session::new(Settings::default(), dir.path().to_owned(), true));
		app.github
			.start(Source::Fixtures(dir.path().to_owned()), stencil_thread::Wake::default());
		let repo = Repo::new("stencil-hq", "tern");
		for q in [
			Query::Pull(repo.clone(), 91),
			Query::Diff(repo.clone(), 91),
			Query::ReviewComments(repo.clone(), 91),
			Query::Run(repo.clone(), 7001),
			Query::Log { repo: repo.clone(), run: 7001, job: 8002 },
		] {
			app.github.want(&q, 0.0, f64::INFINITY);
		}
		settle_github(&mut app);
		let id = app
			.session
			.open_github(Target::Pull { repo, number: 91, tab: PullTab::Files }, Where::Tab);
		(app, dir, id)
	}

	#[test]
	fn lua_github_reads_cached_pr_files_diff_threads_checks_and_opens_tabs() {
		let (mut app, _dir, pr_pane) = seeded_app();
		let lua = Lua::new();
		lua.globals().set("pr_pane", lua_id(pr_pane)).unwrap();
		let rev_before = app.github.rev;
		super::super::scoped(&lua, &mut app, &Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local pr = cx.github:pr("@focused")
				assert(pr ~= nil)
				assert(pr.number == 91 and pr.state == "open" and pr.draft == false)
				assert(pr.body == "Full PR description here.")
				assert(pr.base == "main" and pr.head == "bridge" and pr.mergeable == "mergeable")
				assert(pr.labels[1] == "enhancement")
				assert(#pr.reviewers == 2)
				assert(pr.reviewers[1].login == "linus" and pr.reviewers[1].state == "approved")
				assert(pr.reviewers[2].login == "mira" and pr.reviewers[2].state == "requested")

				-- Spec table lookup works without a pane id.
				local by_spec = cx.github:pr({ owner = "stencil-hq", repo = "tern", number = 91 })
				assert(by_spec ~= nil and by_spec.number == 91)

				-- Uncached PR returns nil without spawning network calls.
				assert(cx.github:pr({ owner = "stencil-hq", repo = "tern", number = 999 }) == nil)

				local files = cx.github:files(pr_pane)
				assert(#files == 2)
				assert(files[1].path == "src/lib.rs" and files[1].status == "modified")
				assert(files[1].additions == 1 and files[1].deletions == 1)
				assert(files[1].viewed == false)

				local patch = cx.github:diff("@focused", "src/lib.rs")
				assert(type(patch) == "string")
				assert(string.find(patch, "-old_line()", 1, true) ~= nil)
				assert(string.find(patch, "+new_line()", 1, true) ~= nil)
				assert(cx.github:diff("@focused", "missing.rs") == nil)

				-- Huge single-file diffs are bounded cleanly.
				local huge = cx.github:diff("@focused", "src/huge.txt")
				assert(type(huge) == "string" and #huge <= 66000)
				assert(string.find(huge, "... [truncated]", 1, true) ~= nil)

				local all_threads = cx.github:threads("@focused")
				assert(#all_threads == 2)
				assert(all_threads[1].file == "src/lib.rs" and all_threads[1].line == 2)
				assert(all_threads[1].author == "ada" and all_threads[1].outdated == false)
				assert(#all_threads[1].replies == 1)
				assert(all_threads[2].outdated == true)

				local current = cx.github:threads("@focused", { outdated = false })
				assert(#current == 1 and current[1].id == 10)

				local checks = cx.github:checks("@focused")
				assert(#checks == 2)
				assert(checks[1].name == "CI / test" and checks[1].conclusion == "failure")
				assert(string.find(checks[1].summary, "Run cargo test", 1, true) ~= nil)
				assert(string.find(checks[1].summary, "assertion `left == right` failed", 1, true) ~= nil)
				assert(string.find(checks[1].summary, "panicked at src/lib.rs:2", 1, true) ~= nil)
				assert(checks[2].name == "CI / lint" and checks[2].conclusion == "success")
			"#,
			)
			.exec()
		})
		.expect("cx.github read Lua calls succeed");
		assert!(!app.github.busy());
		assert_eq!(app.github.rev, rev_before);

		super::super::scoped(&lua, &mut app, &Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				-- Open in place, in a new tab, and via spec table.
				local same = cx.github:open(
					{ owner = "stencil-hq", repo = "tern", number = 91, tab = "checks" },
					{ how = "here" }
				)
				assert(same == pr_pane)
				local tabbed = cx.github:open(
					"https://github.com/stencil-hq/tern/issues/86",
					{ how = "tab" }
				)
				assert(tabbed ~= pr_pane)
			"#,
			)
			.exec()
		})
		.expect("cx.github open Lua calls succeed");
		settle_github(&mut app);
		let pr_target = app
			.session
			.pane(pr_pane)
			.and_then(Pane::github)
			.map(|b| b.target.clone());
		assert_eq!(
			pr_target,
			Some(Target::Pull {
				repo:   Repo::new("stencil-hq", "tern"),
				number: 91,
				tab:    PullTab::Checks,
			})
		);
	}

	#[test]
	fn lua_github_rejects_malicious_owner_and_repo_segments() {
		let (mut app, _dir, _pr_pane) = seeded_app();
		let lua = Lua::new();
		super::super::scoped(&lua, &mut app, &Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				local bad_specs = {
					{ owner = "../..", repo = "etc", number = 1 },
					{ owner = "a", repo = "b/../../user#", number = 1 },
					{ owner = "a/b", repo = "c", number = 1 },
					{ owner = "a", repo = "..", number = 1 },
					{ owner = "a", repo = "b?per_page=1", number = 1 },
					{ repo = "https://github.com/../..", number = 1 },
					{ owner = "github.com:..", repo = "..", number = 1 },
					{ owner = "github.com:-flag", repo = "x", number = 1 },
					{ repo = "https://github.com/a/b%2F..%2F..%2Fuser", number = 1 },
					{ owner = "orgs", repo = "tern", number = 1 },
					{ repo = "orgs/tern", number = 1 },
					{ owner = "-flag", repo = "x", number = 1 },
					{ owner = " a", repo = "b", number = 1 },
					{ owner = "a", repo = "b c", number = 1 },
					{ owner = "a", repo = "b%2Fc", number = 1 },
				}
				for _, spec in ipairs(bad_specs) do
					local ok_pr, err_pr = pcall(function() cx.github:pr(spec) end)
					assert(not ok_pr and string.find(tostring(err_pr), "cx.github", 1, true))
					local ok_open, err_open = pcall(function() cx.github:open(spec) end)
					assert(not ok_open and string.find(tostring(err_open), "cx.github", 1, true))
				end
			"#,
			)
			.exec()
		})
		.expect("malicious owner/repo specs must be rejected");
		assert!(!app.github.busy());
	}

	#[test]
	fn lua_github_open_validates_kind() {
		let (mut app, _dir, _pr_pane) = seeded_app();
		let lua = Lua::new();
		super::super::scoped(&lua, &mut app, &Caller::Plugin("test".into()), |cx| {
			lua.globals().set("cx", cx)?;
			lua.load(
				r#"
				for _, bad_kind in ipairs({ "discussion", "bogus", "" }) do
					local ok, err = pcall(function()
						cx.github:open({ owner = "stencil-hq", repo = "tern", number = 91, kind = bad_kind })
					end)
					assert(not ok and string.find(tostring(err), "unknown kind", 1, true))
				end
				-- Valid kinds: nil, "pull", "pr", "issue"
				assert(cx.github:open({ owner = "stencil-hq", repo = "tern", number = 91, kind = "pr" }, { how = "here" }) ~= nil)
				assert(cx.github:open({ owner = "stencil-hq", repo = "tern", number = 91, kind = "pull" }, { how = "here" }) ~= nil)
				assert(cx.github:open({ owner = "stencil-hq", repo = "tern", number = 86, kind = "issue" }, { how = "here" }) ~= nil)
			"#,
			)
			.exec()
		})
		.expect("cx.github:open kind validation");
	}
}

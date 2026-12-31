//! Git context menus, and the external-tool actions they offer.
//!
//! Menus: commit, branch, branch folder, tag, stash, file, ref drop and
//! picked diff rows, each about a repository ([`Origin`]); a file's and the
//! rows' end with the plugins' items (`tern.git`). Actions: copy,
//! reveal, open in the default app and the external editor (for a
//! repository on this machine, [`here`]), a shell block in the repository
//! and a remote's web page where web links open. The menus are
//! Tern's popovers ([`crate::view::menus`]): one is open at a time, and
//! input outside it or Escape closes it.

use std::{
	path::{Path, PathBuf},
	rc::Rc,
};

use stencil_git::{
	merge::ConflictSide,
	model::{
		Change, Commit, DiffRequest, Head, PullMode, ResetMode, ReviewSource, Scope, Snapshot,
		SubmoduleState, Worktree, WorktreeKind,
	},
	notes::Level,
	ops::{Op, StashVerb},
	repo::{OpenMode, RowAction, Selection},
};
use stencil_i18n::tr;
use stencil_kit::{MenuHandle, MenuItem};
#[cfg(desktop)]
use stencil_os::console::windowless;
use stencil_ui::NodeId;
use tern_icons::Icon;

use super::{
	Origin,
	dialog::{AfterUnsaved, Form, guard_unsaved},
};
use crate::{
	layout::Axis,
	plugins::{self, GitInput, GitSpot},
	view::Tern,
};

/// Opens `items` with the top-left corner at viewport (`x`, `y`), shifted
/// to stay on screen; replaces any open menu. `None` without items (the
/// open menu still closes).
pub fn open_at(app: &mut Tern, x: f32, y: f32, items: Vec<MenuItem>) -> Option<MenuHandle> {
	if items.is_empty() {
		crate::view::menus::close(app);
		return None;
	}
	let handle = crate::view::menus::open_at(app, x, y, items);
	skin(app, handle.root);
	Some(handle)
}

fn skin(app: &mut Tern, root: NodeId) {
	app.ui.add_class(root, "gb-menu");
	app.ui
		.attach_component_sheets(root, stencil_kit::POPUP_HOST, &[super::DIALOG]);
}

/// Opens `items` under toggle control `anchor`, left-aligned with it, or
/// closes them on its second click ([`crate::view::menus::toggle_at`]).
pub fn toggle_below(app: &mut Tern, anchor: NodeId, items: Vec<MenuItem>) {
	if items.is_empty() {
		crate::view::menus::close(app);
		return;
	}
	let r = app.ui.rect_now(anchor).raw();
	if let Some(handle) = crate::view::menus::toggle_at(app, anchor, r.x, r.y + r.h + 6.0, items) {
		skin(app, handle.root);
	}
}

/// Runs `op` in `origin`'s repository and re-renders.
fn run(app: &mut Tern, origin: &Origin, op: Op) {
	super::run(app, origin, op);
	app.render();
}

/// The checked-out branch name of `origin`'s repository (`None` when
/// detached or not open).
fn current(app: &Tern, origin: &Origin) -> Option<String> {
	app.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.snap.head.branch().map(str::to_owned))
}

/// Opens a git block on `origin`'s repository unless the action came from
/// one: what follows shows in a block (the inspector, the diff surface).
fn reveal(app: &mut Tern, origin: &Origin) {
	if origin.block.is_none() {
		super::reveal(app, &origin.root);
	}
}

/// Returns the linked worktree that currently has local branch `branch`
/// checked out, if any.
pub(super) fn worktree_holding_branch<'a>(
	snap: &'a Snapshot,
	branch: &str,
) -> Option<&'a Worktree> {
	snap
		.worktrees
		.iter()
		.find(|w| w.kind == WorktreeKind::Linked && w.branch.as_deref() == Some(branch))
}

/// Opens linked worktree `path` (retargeting the git block on `from`, or
/// revealing a block on `path`).
pub(super) fn open_worktree(app: &mut Tern, from: &stencil_git::repos::Place, path: &Path) {
	let to = from.at(path.to_path_buf());
	if let Some(id) = super::block_for(app, from) {
		super::navigate(app, id, &to);
	} else {
		super::reveal(app, &to);
		app.render();
	}
}

/// Attaches a right-click (and macOS Ctrl+click) text-editing context menu
/// (`Cut`, `Copy`, `Paste`, `Select All`, plus platform spelling suggestions
/// for non-secret fields) to native text input `node`. Idempotent per node.
pub(super) fn attach_text_field_menu(doc: &mut stencil_ui::Document, node: NodeId, secret: bool) {
	if node == NodeId::default() || !doc.contains(node) {
		return;
	}
	#[derive(Clone, Copy)]
	struct TextFieldMenuBound;
	if doc.state::<TextFieldMenuBound>(node).is_some() {
		return;
	}
	doc.set_state(node, TextFieldMenuBound);
	doc.on(node, stencil_ui::EventKind::PointerDown, move |doc, ev| {
		let context = ev.button == stencil_ui::PointerButton::Secondary
			|| (cfg!(target_os = "macos")
				&& ev.button == stencil_ui::PointerButton::Primary
				&& ev.mods.secondary);
		if !context {
			return;
		}
		ev.prevent();
		ev.stop();
		let (x, y) = (ev.x, ev.y);
		doc.focus(node);
		crate::view::defer(doc, move |app| {
			if !crate::view::phone::on(app) {
				open_text_field_menu(app, node, x, y, secret);
			}
		});
	});
}

/// Opens the context menu for native text field `node` at viewport `(x, y)`:
/// prefers the platform spelling + edit menu when available (for non-secret
/// fields), falling back to a Tern popover with Cut, Copy, Paste, Select All.
pub(super) fn open_text_field_menu(app: &mut Tern, node: NodeId, x: f32, y: f32, secret: bool) {
	if !app.ui.contains(node) {
		return;
	}
	if !secret && stencil_spelling::text_field_menu(app, node, x, y) {
		return;
	}
	let input = app.ui.node(node).input();
	let value = input.value();
	let (start, end) = (input.anchor().min(input.caret()), input.anchor().max(input.caret()));
	let has_sel = start != end;
	let has_text = !value.is_empty();
	let all_selected = has_text && start == 0 && end == value.len();

	let run_cmd =
		move |label: &str, icon: Icon, keys: &str, cmd: stencil_ui::EditCommand, disabled: bool| {
			MenuItem::new(label)
				.lead(icon)
				.sub(crate::view::menus::spelled(keys))
				.disabled(disabled)
				.on_click(move |doc: &mut stencil_ui::Document| {
					crate::view::defer(doc, move |app| {
						if app.ui.contains(node) {
							app.ui.focus(node);
							app.ui.handle_input(stencil_ui::InputEvent::Command(cmd));
						}
					});
				})
		};
	let items = vec![
		run_cmd(
			&tr!("core.menus.cut"),
			Icon::Scissors,
			"cmd+x",
			stencil_ui::EditCommand::Cut,
			secret || !has_sel,
		),
		run_cmd(
			&tr!("core.menus.copy"),
			Icon::Copy,
			"cmd+c",
			stencil_ui::EditCommand::Copy,
			secret || !has_sel,
		),
		MenuItem::new(tr!("core.menus.paste"))
			.lead(Icon::Clipboard)
			.sub(crate::view::menus::spelled("cmd+v"))
			.on_click(move |doc: &mut stencil_ui::Document| {
				crate::view::defer(doc, move |app| {
					if app.ui.contains(node) {
						app.ui.focus(node);
						app.input.paste = Some(crate::view::Paste::Text);
					}
				});
			}),
		MenuItem::separator(),
		run_cmd(
			&tr!("core.menus.select_all"),
			Icon::Selection,
			"cmd+a",
			stencil_ui::EditCommand::SelectAll,
			!has_text || all_selected,
		),
	];
	open_at(app, x, y, items);
}

/// Splits an upstream ref (`origin/feature/x`) into `(remote, remote_branch)`,
/// matching the longest configured remote name in `snap` first.
fn split_upstream(snap: &Snapshot, upstream: &str) -> Option<(String, String)> {
	let best = snap
		.remotes
		.iter()
		.filter_map(|r| {
			let rest = upstream.strip_prefix(r.name.as_str())?.strip_prefix('/')?;
			(!rest.is_empty()).then_some((r.name.as_str(), rest))
		})
		.max_by_key(|(r, _)| r.len());
	if let Some((remote, branch)) = best {
		return Some((remote.to_owned(), branch.to_owned()));
	}
	let (remote, branch) = upstream.split_once('/')?;
	(!remote.is_empty() && !branch.is_empty()).then(|| (remote.to_owned(), branch.to_owned()))
}

/// Percent-encodes a URL path or query component according to RFC 3986
/// unreserved characters (`A-Z`, `a-z`, `0-9`, `-`, `_`, `.`, `~`), optionally
/// keeping `/` path separators intact.
fn percent_encode(input: &str, keep_slash: bool) -> String {
	use std::fmt::Write as _;
	let mut out = String::with_capacity(input.len());
	for byte in input.bytes() {
		if byte.is_ascii_alphanumeric()
			|| matches!(byte, b'-' | b'_' | b'.' | b'~')
			|| (keep_slash && byte == b'/')
		{
			out.push(byte as char);
		} else {
			let _ = write!(out, "%{byte:02X}");
		}
	}
	out
}

/// Lowercased host portion of a normalized `http(s)://host/path` web page URL.
fn page_host(page: &str) -> String {
	page
		.split_once("://")
		.map_or(page, |(_, rest)| rest)
		.split('/')
		.next()
		.unwrap_or_default()
		.to_ascii_lowercase()
}

/// Resolves `(remote_name, web_page)` for a branch/tag, preferring `remote`,
/// then `upstream`'s remote, then `origin`, then the first remote with a web
/// page.
fn remote_page_for(
	snap: &Snapshot,
	remote: Option<&str>,
	upstream: Option<&str>,
) -> Option<(String, String)> {
	let lookup = |name: &str| {
		snap
			.remotes
			.iter()
			.find(|r| r.name == name)
			.and_then(|r| remote_page(&r.url).map(|p| (r.name.clone(), p)))
	};
	if let Some(name) = remote {
		return lookup(name);
	}
	if let Some(up) = upstream
		&& let Some((name, _)) = split_upstream(snap, up)
		&& let Some(found) = lookup(&name)
	{
		return Some(found);
	}
	lookup("origin").or_else(|| {
		snap
			.remotes
			.iter()
			.find_map(|r| remote_page(&r.url).map(|p| (r.name.clone(), p)))
	})
}

/// Web URL for viewing commit `id` on `page`.
fn commit_web_url(page: &str, id: &str) -> String {
	let host = page_host(page);
	if host.contains("gitlab") {
		format!("{page}/-/commit/{id}")
	} else if host.contains("bitbucket") {
		format!("{page}/commits/{id}")
	} else {
		format!("{page}/commit/{id}")
	}
}

/// Whether the history from `head` down to `target` holds no merge commit: a
/// rebase of it onto `target` keeps every commit. `commits` list children
/// before their parents (`git log --date-order`).
pub(super) fn linear_since(commits: &[Commit], head: &str, target: &str) -> bool {
	let mut at = head;
	for commit in commits {
		if at == target {
			return true;
		}
		if commit.id == at {
			let [parent] = commit.parents.as_slice() else {
				return false;
			};
			at = parent;
		}
	}
	at == target
}

/// Whether single commit `id` can be dropped via `Op::DropCommits` (must be a
/// non-merge commit with a parent, reachable from `HEAD`, with no merges above
/// it on `HEAD`'s ancestry path).
fn can_drop_commit(snap: &Snapshot, id: &str) -> bool {
	let Some(head_oid) = snap.head.oid() else {
		return false;
	};
	snap
		.commits
		.iter()
		.find(|c| c.id == id)
		.is_some_and(|c| c.parents.len() == 1)
		&& stencil_git::rebase::reword_descendants(&snap.commits, head_oid, id).is_some()
}

/// Resolves friendly `(current_ref, incoming_ref)` display labels from
/// `snap.head` and `snap.operation` for conflict menus.
fn conflict_side_labels(snap: &Snapshot) -> (Option<String>, Option<String>) {
	let current = match &snap.head {
		Head::Branch { name, .. } if !name.is_empty() => Some(name.clone()),
		Head::Branch { oid: Some(oid), .. } | Head::Detached { oid } if !oid.is_empty() => {
			Some(stencil_git::model::short(oid).to_owned())
		},
		_ => None,
	};
	let incoming = snap
		.operation
		.as_ref()
		.and_then(|op| op.incoming.as_deref())
		.filter(|oid| !oid.is_empty())
		.map(|oid| {
			snap
				.branches
				.iter()
				.find(|b| {
					b.target == oid && b.remote.is_none() && snap.head.branch() != Some(b.name.as_str())
				})
				.or_else(|| {
					snap
						.branches
						.iter()
						.find(|b| b.target == oid && !(b.remote.is_some() && b.short() == "HEAD"))
				})
				.map(|b| b.name.clone())
				.or_else(|| {
					snap
						.tags
						.iter()
						.find(|t| t.target == oid)
						.map(|t| t.name.clone())
				})
				.unwrap_or_else(|| stencil_git::model::short(oid).to_owned())
		});
	(current, incoming)
}

/// Web URL for viewing `branch` on `page`.
fn branch_web_url(page: &str, branch: &str) -> String {
	let encoded = percent_encode(branch, true);
	if page_host(page).contains("bitbucket") {
		format!("{page}/src/{encoded}")
	} else {
		format!("{page}/tree/{encoded}")
	}
}

/// Web URL for viewing `tag` on `page`.
fn tag_web_url(page: &str, tag: &str) -> String {
	let encoded = percent_encode(tag, true);
	let host = page_host(page);
	if host.contains("gitlab") {
		format!("{page}/-/tags/{encoded}")
	} else if host.contains("bitbucket") {
		format!("{page}/src/{encoded}")
	} else {
		format!("{page}/releases/tag/{encoded}")
	}
}

/// Web URL for opening or starting a pull / merge request on `page`.
fn pr_web_url(page: &str, source: Option<&str>, target: Option<&str>) -> String {
	let host = page_host(page);
	if host.contains("gitlab") {
		return match (source, target) {
			(Some(s), Some(t)) => format!(
				"{page}/-/merge_requests/new?merge_request[source_branch]={}&\
				 merge_request[target_branch]={}",
				percent_encode(s, false),
				percent_encode(t, false),
			),
			(Some(s), None) => format!(
				"{page}/-/merge_requests/new?merge_request[source_branch]={}",
				percent_encode(s, false),
			),
			(None, _) => format!("{page}/-/merge_requests/new"),
		};
	}
	if host.contains("bitbucket") {
		return match source {
			Some(s) => format!("{page}/pull-requests/new?source={}", percent_encode(s, false)),
			None => format!("{page}/pull-requests/new"),
		};
	}
	match (source, target) {
		(Some(s), Some(t)) => {
			format!(
				"{page}/compare/{}...{}?expand=1",
				percent_encode(t, true),
				percent_encode(s, true)
			)
		},
		(Some(s), None) => format!("{page}/compare/{}?expand=1", percent_encode(s, true)),
		(None, _) => format!("{page}/compare"),
	}
}

/// Opens the pull / merge request creation page for `remote` on the web.
pub(super) fn open_remote_pr(
	app: &mut Tern,
	origin: &Origin,
	remote: &str,
	source: Option<&str>,
	target: Option<&str>,
) {
	let url = app.session.repos.get(&origin.root).and_then(|r| {
		let page = r
			.snap
			.remotes
			.iter()
			.find(|x| x.name == remote)
			.and_then(|x| remote_page(&x.url))?;
		Some(pr_web_url(&page, source, target))
	});
	if let Some(url) = url {
		crate::view::browser::open_link(app, &url);
	}
}

// ------------------------------------------------------------------ commit

/// The commit menu for `id`.
pub fn commit(app: &mut Tern, origin: &Origin, id: &str, x: f32, y: f32) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let snap = Rc::clone(&repo.snap);
	let head = snap.head.oid();
	let is_head = head == Some(id);
	let is_ancestor = head
		.and_then(|head| stencil_git::rebase::descendants_of(&snap.commits, head, id))
		.is_some();
	let can_interactive_rebase = !phone
		&& !is_head
		&& repo.rebase.is_none()
		&& head.is_some_and(|head| linear_since(&snap.commits, head, id));
	let can_reword = !phone
		&& repo.rebase.is_none()
		&& head
			.and_then(|head| stencil_git::rebase::reword_descendants(&snap.commits, head, id))
			.is_some();
	let subject = snap
		.commits
		.iter()
		.find(|c| c.id == id)
		.map_or_default(|c| c.subject.clone());
	let pick_shas: Vec<String> = match &repo.sel {
		Selection::Commits { ids, .. } if ids.len() > 1 && ids.iter().any(|i| i == id) => {
			ids.iter().rev().cloned().collect()
		},
		_ => vec![id.to_owned()],
	};
	// The commits selected with it are reviewed/acted on as one batch.
	let batch: Option<Vec<String>> = match &repo.sel {
		Selection::Commits { ids, .. } if ids.len() > 1 && ids.iter().any(|i| i == id) => {
			Some(ids.clone())
		},
		_ => None,
	};
	let batch_contiguous = batch
		.as_ref()
		.is_some_and(|ids| repo.is_contiguous_selection(ids));
	let batch_cherry_pick = batch
		.as_ref()
		.is_some_and(|ids| !ids.is_empty() && ids.iter().all(|id| head != Some(id.as_str())));
	let batch_squash = batch
		.as_ref()
		.filter(|ids| repo.can_squash_selection(ids))
		.map(|ids| {
			let commits: Vec<_> = ids
				.iter()
				.filter_map(|i| snap.commits.iter().find(|c| &c.id == i).cloned())
				.collect();
			let (summary, body) = super::inspector::squash_prefill(&commits);
			(ids[ids.len() - 1].clone(), ids[0].clone(), ids.len(), summary, body)
		});
	let can_drop_single = batch.is_none() && repo.rebase.is_none() && can_drop_commit(&snap, id);
	let batch_drop: Option<Vec<String>> = batch
		.as_ref()
		.filter(|ids| {
			repo.rebase.is_none()
				&& !ids.is_empty()
				&& ids.iter().all(|cid| can_drop_commit(&snap, cid))
		})
		.map(|ids| ids.iter().rev().cloned().collect());
	let review = match &batch {
		Some(ids) if batch_contiguous => {
			ReviewSource::Range { oldest: ids[ids.len() - 1].clone(), newest: ids[0].clone() }
		},
		_ => ReviewSource::Commit(id.to_owned()),
	};
	let review_label = match &review {
		ReviewSource::Range { .. } => tr!("git.menus.review_selected_commits").into_owned(),
		_ => tr!("git.menus.review").into_owned(),
	};
	let branch = current(app, origin).unwrap_or_else(|| String::from("HEAD"));
	let id = id.to_owned();
	let mut items = vec![MenuItem::new(review_label).lead(Icon::Diff).on_click({
		let o = origin.clone();
		move |doc| {
			let (o, review) = (o.clone(), review.clone());
			crate::view::defer(doc, move |app| super::review::open(app, &o.root, Some(review)));
		}
	})];
	if batch.is_none()
		&& !is_head
		&& is_ancestor
		&& let Some(head_oid) = head.map(str::to_owned)
	{
		items.push(item(&tr!("git.menus.compare_against_working_tree"), Icon::Diff, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| {
				super::review::open(
					app,
					&o.root,
					Some(ReviewSource::Branch { tip: head_oid.clone(), base: Some(id.clone()) }),
				);
			}
		}));
	}
	items.extend([
		item(&tr!("git.menus.explain_with_ai"), Icon::Sparkle, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| {
				reveal(app, &o);
				app.session
					.repos
					.with(&o.root, |repo, _| repo.select_commit(&id, false, false));
				app.session.repos.ask_ai_commit(&o.root);
				app.render();
			}
		}),
		MenuItem::separator(),
	]);
	// The checked-out commit has no Checkout.
	if !is_head {
		items.push(item(&tr!("git.menus.checkout"), Icon::Commit, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| run(app, &o, Op::CheckoutDetached(id.clone()))
		}));
	}
	items.extend([
		item(&tr!("git.menus.create_branch_here"), Icon::Branch, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| {
				if let Some(block) = o.block
					&& !crate::view::phone::on(app)
				{
					super::graph::start_create_ref(app, block, &id, super::graph::CreateRefKind::Branch);
				} else {
					super::dialog::open(app, &o, Form::CreateBranch { at: Some(id.clone()) });
				}
			}
		}),
		item(&tr!("git.menus.create_tag_here"), Icon::Tag, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| {
				if let Some(block) = o.block
					&& !crate::view::phone::on(app)
				{
					super::graph::start_create_ref(app, block, &id, super::graph::CreateRefKind::Tag);
				} else {
					super::dialog::open(app, &o, Form::CreateTag { at: id.clone() });
				}
			}
		}),
	]);
	if batch.is_none() {
		items.push(item(&tr!("git.menus.create_worktree_from_commit"), Icon::Folder, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| super::dialog::open(app, &o, Form::AddWorktree { target: Some(id.clone()) })
		}));
		let branches_here: Vec<_> = snap
			.branches
			.iter()
			.filter(|b| b.target == id && !(b.remote.is_some() && b.short() == "HEAD"))
			.collect();
		if branches_here.len() > 1 {
			const MAX_COMMIT_BRANCHES: usize = 10;
			let vis = app
				.session
				.settings
				.git
				.visibility(&super::repo_settings_key(app, &origin.root));
			let stand = super::pages::lineage(&snap, &id);
			let mut branch_menus =
				Vec::with_capacity(branches_here.len().min(MAX_COMMIT_BRANCHES) + 2);
			for b in branches_here.iter().take(MAX_COMMIT_BRANCHES) {
				let mut sub = Vec::new();
				let full = b.name.clone();
				let full_ref = b.full_name();
				if !b.current {
					let held_wt = (b.remote.is_none())
						.then(|| worktree_holding_branch(&snap, &b.name).map(|w| w.path.clone()))
						.flatten();
					if let Some(wt_path) = held_wt {
						let from = origin.root.clone();
						sub.push(item(&tr!("git.refs.open_worktree"), Icon::Open, move |app| {
							open_worktree(app, &from, &wt_path);
						}));
					} else {
						let (o, f) = (origin.clone(), full.clone());
						sub.push(item(&tr!("git.menus.checkout"), Icon::Check, move |app| {
							run(app, &o, Op::Checkout(f.clone()));
						}));
					}
					if !stand.merged {
						let (o, f) = (origin.clone(), full.clone());
						sub.push(
							MenuItem::new(tr!(
								"git.menus.merge_full_into_cur",
								full = &full,
								cur = stencil_i18n::Arg::display(&branch)
							))
							.lead(Icon::Merge)
							.on_click(move |doc| {
								let (o, f) = (o.clone(), f.clone());
								crate::view::defer(doc, move |app| run(app, &o, Op::Merge(f)));
							}),
						);
						let (o, f) = (origin.clone(), full.clone());
						sub.push(
							MenuItem::new(tr!(
								"git.menus.rebase_cur_onto_full",
								cur = stencil_i18n::Arg::display(&branch),
								full = &full
							))
							.lead(Icon::Rebase)
							.on_click(move |doc| {
								let (o, f) = (o.clone(), f.clone());
								crate::view::defer(doc, move |app| run(app, &o, Op::Rebase(f)));
							}),
						);
					}
				}
				if !phone {
					let pin_label = if vis.is_pinned(&full_ref) {
						tr!("git.menus.unpin_from_left")
					} else {
						tr!("git.menus.pin_to_left")
					};
					let (o, f_ref) = (origin.clone(), full_ref);
					sub.push(item(&pin_label, Icon::Pin, move |app| {
						super::edit_visibility(app, &o, |v| v.toggle_pin(&f_ref));
					}));
				}
				if !b.current {
					sub.push(MenuItem::separator());
					if let Some(rem) = &b.remote {
						let (o, r, n) = (origin.clone(), rem.clone(), b.short().to_owned());
						sub.push(
							item(&tr!("git.menus.delete_on_remote"), Icon::Trash, move |app| {
								super::dialog::open(app, &o, Form::Confirm {
									title:  tr!(
										"git.menus.delete_r_n",
										r = stencil_i18n::Arg::display(&r),
										n = stencil_i18n::Arg::display(&n)
									),
									body:   tr!(
										"git.menus.runs_git_push_r_delete_n",
										r = stencil_i18n::Arg::display(&r),
										n = stencil_i18n::Arg::display(&n)
									),
									action: tr!("git.menus.delete").into_owned(),
									danger: true,
									op:     Op::DeleteRemoteBranch { remote: r.clone(), name: n.clone() },
								});
							})
							.danger(),
						);
					} else {
						let (o, n) = (origin.clone(), b.name.clone());
						sub.push(
							item(&tr!("git.menus.delete_ellipsis"), Icon::Trash, move |app| {
								super::dialog::open(app, &o, Form::Confirm {
									title:  tr!("git.menus.delete_n", n = stencil_i18n::Arg::display(&n)),
									body:   tr!("git.menus.the_branch_reference_is_removed_undo")
										.into_owned(),
									action: tr!("git.menus.delete").into_owned(),
									danger: true,
									op:     Op::DeleteBranches(vec![n.clone()]),
								});
							})
							.danger(),
						);
					}
				}
				branch_menus.push(MenuItem::submenu(b.name.clone(), sub).lead(Icon::Branch));
			}
			if branches_here.len() > MAX_COMMIT_BRANCHES {
				branch_menus.push(MenuItem::separator());
				branch_menus.push(
					MenuItem::new(tr!(
						"git.refs.count_more",
						count = branches_here.len() - MAX_COMMIT_BRANCHES
					))
					.disabled(true),
				);
			}
			items.push(
				MenuItem::submenu(
					tr!("git.menus.branches_count", count = branches_here.len()),
					branch_menus,
				)
				.lead(Icon::Branch),
			);
		}
	}
	items.push(MenuItem::separator());
	if let Some(ids) = &batch {
		if batch_cherry_pick {
			let cherry_ids: Vec<String> = ids.iter().rev().cloned().collect();
			let n = cherry_ids.len();
			items.push(item(&tr!("git.menus.cherry_pick_n_commits", n = n), Icon::Cherry, {
				let o = origin.clone();
				move |app| run(app, &o, Op::CherryPickMany(cherry_ids.clone()))
			}));
			if !phone {
				items.push(item(&tr!("git.rebase.interactive_cherry_pick"), Icon::Cherry, {
					let (o, shas) = (origin.clone(), pick_shas);
					move |app| super::rebase::start_cherry_pick(app, &o, shas.clone())
				}));
			}
		}
		if let Some((oldest, newest, count, summary, body)) = batch_squash {
			items.push(item(&tr!("git.menus.squash_n_commits", n = count), Icon::Layers, {
				let o = origin.clone();
				move |app| {
					super::dialog::open(app, &o, Form::Squash {
						oldest: oldest.clone(),
						newest: newest.clone(),
						count,
						summary: summary.clone(),
						body: body.clone(),
					});
				}
			}));
		}
		if let Some(drop_ids) = batch_drop {
			let n = drop_ids.len();
			items.push(
				item(&tr!("git.menus.drop_n_commits", n = n), Icon::Trash, {
					let o = origin.clone();
					move |app| {
						super::dialog::open(app, &o, Form::Confirm {
							title:  tr!("git.menus.drop_n_commits_title", n = n),
							body:   tr!("git.menus.drop_n_commits_body", n = n),
							action: tr!("git.menus.drop").into_owned(),
							danger: true,
							op:     Op::DropCommits(drop_ids.clone()),
						});
					}
				})
				.danger(),
			);
		}
	} else if is_head {
		let o = origin.clone();
		items.push(item(&tr!("git.menus.edit_message"), Icon::Pen, move |app| {
			super::dialog::edit_message(app, &o);
		}));
	} else {
		if can_reword {
			items.push(item(&tr!("git.rebase.reword_commit"), Icon::Pen, {
				let (o, id) = (origin.clone(), id.clone());
				move |app| {
					reveal(app, &o);
					app.session
						.repos
						.with(&o.root, |repo, _| repo.select_commit(&id, false, false));
					app.render();
					let block_id = o.block.or_else(|| {
						super::mounted(app)
							.into_iter()
							.find(|&bid| super::root(app, bid).as_ref() == Some(&o.root))
					});
					if let Some(bid) = block_id {
						super::inspector::start_inline_reword(app, bid);
					}
				}
			}));
		}
		if can_interactive_rebase {
			let short_id = stencil_git::model::short(&id).to_owned();
			items.push(
				MenuItem::new(tr!(
					"git.rebase.interactive_rebase_onto",
					branch = stencil_i18n::Arg::display(&branch),
					target = stencil_i18n::Arg::display(&short_id)
				))
				.lead(Icon::Rebase)
				.on_click({
					let (o, id, label) = (origin.clone(), id.clone(), short_id);
					move |doc| {
						let (o, id, label) = (o.clone(), id.clone(), label.clone());
						crate::view::defer(doc, move |app| {
							super::rebase::start_interactive(app, &o, Some(id), label);
						});
					}
				}),
			);
		}
		// HEAD is already on its branch: no cherry-pick of it.
		items.push(item(&tr!("git.menus.cherry_pick"), Icon::Cherry, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| run(app, &o, Op::CherryPick(id.clone()))
		}));
		if !phone {
			items.push(item(&tr!("git.rebase.interactive_cherry_pick"), Icon::Cherry, {
				let (o, shas) = (origin.clone(), pick_shas);
				move |app| super::rebase::start_cherry_pick(app, &o, shas.clone())
			}));
		}
	}
	if can_drop_single {
		let short_id = stencil_git::model::short(&id).to_owned();
		items.push(
			item(&tr!("git.menus.drop_commit"), Icon::Trash, {
				let (o, id) = (origin.clone(), id.clone());
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!("git.menus.drop_commit_title", sha = &short_id),
						body:   tr!("git.menus.drop_commit_body").into_owned(),
						action: tr!("git.menus.drop").into_owned(),
						danger: true,
						op:     Op::DropCommits(vec![id.clone()]),
					});
				}
			})
			.danger(),
		);
	}
	items.push(item(&tr!("git.menus.revert"), Icon::Revert, {
		let (o, id) = (origin.clone(), id.clone());
		move |app| run(app, &o, Op::Revert(id.clone()))
	}));
	// Reset's modes, past a soft reset to HEAD (which moves nothing).
	items.push(reset_submenu(origin, &branch, &id, is_head));
	let mut copies = vec![
		item(&tr!("git.menus.copy_sha"), Icon::Hash, {
			let id = id.clone();
			move |app| copy(app, &id)
		}),
		item(&tr!("git.menus.copy_message"), Icon::Message, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| {
				let detail = app
					.session
					.repos
					.get(&o.root)
					.and_then(|r| r.detail.clone())
					.filter(|d| d.id == id);
				let text = detail.map_or_else(
					|| subject.clone(),
					|d| {
						if d.body.is_empty() {
							d.subject.clone()
						} else {
							format!("{}\n\n{}", d.subject, d.body)
						}
					},
				);
				copy(app, &text);
			}
		}),
	];
	if let Some((_, page)) = remote_page_for(&snap, None, None) {
		let link = commit_web_url(&page, &id);
		copies.push(item(&tr!("git.menus.copy_link_to_commit"), Icon::Link, move |app| {
			copy(app, &link);
		}));
	}
	items.extend([
		MenuItem::separator(),
		MenuItem::submenu(tr!("git.menus.copy"), copies).lead(Icon::Copy),
		item(&tr!("git.menus.save_as_patch"), Icon::Download, {
			let o = origin.clone();
			move |app| super::dialog::open(app, &o, Form::SavePatch { id: id.clone() })
		}),
	]);
	open_at(app, x, y, items);
}

// ---------------------------------------------------------------- branches

/// Builds the `Reset <branch> to here` submenu (Soft / Mixed / Hard).
fn reset_submenu(origin: &Origin, branch: &str, to: &str, is_head: bool) -> MenuItem {
	let mut modes = Vec::new();
	for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
		let (label, note) = match mode {
			ResetMode::Soft if is_head => continue,
			ResetMode::Soft => (tr!("git.menus.reset_keep_all"), "soft"),
			ResetMode::Mixed => (tr!("git.menus.reset_keep_working_copy"), "mixed"),
			ResetMode::Hard => (tr!("git.menus.reset_discard_all"), "hard"),
		};
		let (o, to, branch) = (origin.clone(), to.to_owned(), branch.to_owned());
		let entry = MenuItem::new(label).sub(note).on_click(move |doc| {
			let (o, to, branch) = (o.clone(), to.clone(), branch.clone());
			crate::view::defer(doc, move |app| {
				if mode == ResetMode::Hard {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.menus.reset_hard_title",
							branch = &branch,
							commit = stencil_git::model::short(&to)
						),
						body:   String::from(tr!("git.menus.every_uncommitted_change_in_the_working")),
						action: tr!("git.menus.reset_hard_2").into_owned(),
						danger: true,
						op:     Op::Reset { to, mode },
					});
				} else {
					run(app, &o, Op::Reset { to, mode });
				}
			});
		});
		modes.push(if mode == ResetMode::Hard {
			entry.danger()
		} else {
			entry
		});
	}
	MenuItem::submenu(tr!("git.menus.reset_branch_here", branch = branch), modes).lead(Icon::Rewind)
}

/// The branch menu for local branch `name`, or remote-tracking
/// `remote/name` when `remote` is set.
pub fn branch(app: &mut Tern, origin: &Origin, name: &str, remote: Option<&str>, x: f32, y: f32) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let snap = Rc::clone(&repo.snap);
	let current = snap.head.branch().map(str::to_owned);
	let here = current.as_deref() == Some(name) && remote.is_none();
	let cur = current.unwrap_or_else(|| String::from("HEAD"));
	let full = remote.map_or_else(|| name.to_owned(), |r| format!("{r}/{name}"));
	let full_ref =
		remote.map_or_else(|| format!("refs/heads/{name}"), |r| format!("refs/remotes/{r}/{name}"));
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let branch_entry = snap.branches.iter().find(|b| {
		b.remote.as_deref() == remote && (b.name == full || (remote.is_none() && b.name == name))
	});
	let tip = branch_entry.map(|b| b.target.clone());
	let upstream = branch_entry.and_then(|b| b.upstream.clone());
	let upstream_gone = branch_entry.is_some_and(|b| b.gone);
	let held_wt = (remote.is_none() && !here)
		.then(|| worktree_holding_branch(&snap, name).cloned())
		.flatten();
	let checkout_wt = (!here)
		.then(|| worktree_holding_branch(&snap, name).cloned())
		.flatten();
	let web_info = remote_page_for(&snap, remote, upstream.as_deref());
	let mut items = Vec::new();
	if here {
		if !snap.remotes.is_empty() {
			let current_pull = app.session.settings.git.pull_mode;
			let pull_modes = [
				(PullMode::FastForward, tr!("git.menus.pull_ff")),
				(PullMode::FastForwardOnly, tr!("git.menus.pull_ff_only")),
				(PullMode::Merge, tr!("git.menus.pull_merge")),
				(PullMode::Rebase, tr!("git.menus.pull_rebase")),
			];
			let pull_items: Vec<MenuItem> = pull_modes
				.into_iter()
				.map(|(mode, label)| {
					let o = origin.clone();
					let icon = if mode == current_pull {
						Icon::Check
					} else {
						Icon::Pull
					};
					item(&label, icon, move |app| {
						run(app, &o, Op::Pull(mode));
					})
				})
				.collect();
			items.push(MenuItem::submenu(tr!("git.menus.pull"), pull_items).lead(Icon::Pull));
			let o = origin.clone();
			items.push(item(&tr!("git.menus.push"), Icon::Push, move |app| {
				run(app, &o, Op::Push { force: false });
			}));
			let (o, b_name, cur_up) = (origin.clone(), name.to_owned(), upstream.clone());
			items.push(item(&tr!("git.menus.set_upstream"), Icon::Branch, move |app| {
				super::dialog::open(app, &o, Form::SetUpstream {
					branch:  b_name.clone(),
					current: cur_up.clone(),
				});
			}));
		}
		let o = origin.clone();
		items.push(item(&tr!("git.menus.apply_patch"), Icon::File, move |app| {
			super::dialog::open(app, &o, Form::ApplyPatch);
		}));
		items.push(MenuItem::separator());
	}
	let (o, f) = (origin.clone(), full.clone());
	items.push(item(&tr!("git.menus.review"), Icon::Diff, move |app| {
		let branch = ReviewSource::Branch { tip: f.clone(), base: None };
		super::review::open(app, &o.root, Some(branch));
	}));
	items.push(MenuItem::separator());
	if !here {
		if let Some(wt) = &checkout_wt {
			let (from, wt_path) = (origin.root.clone(), wt.path.clone());
			items.push(item(&tr!("git.refs.open_worktree"), Icon::Open, move |app| {
				open_worktree(app, &from, &wt_path);
			}));
		} else {
			let (o, f) = (origin.clone(), full.clone());
			items.push(item(&tr!("git.menus.checkout"), Icon::Check, move |app| {
				run(app, &o, Op::Checkout(f.clone()));
			}));
		}
		// Merge, rebase and fast-forward show only where they would move
		// HEAD.
		let stand = tip
			.as_deref()
			.map_or(super::pages::Lineage::UNKNOWN, |t| super::pages::lineage(&snap, t));
		if !stand.merged {
			let (o, f) = (origin.clone(), full.clone());
			items.push(
				MenuItem::new(tr!(
					"git.menus.merge_full_into_cur",
					full = &full,
					cur = stencil_i18n::Arg::display(&cur)
				))
				.lead(Icon::Merge)
				.on_click(move |doc| {
					let (o, f) = (o.clone(), f.clone());
					crate::view::defer(doc, move |app| run(app, &o, Op::Merge(f)));
				}),
			);
			let (o, f) = (origin.clone(), full.clone());
			items.push(
				MenuItem::new(tr!(
					"git.menus.rebase_cur_onto_full",
					cur = stencil_i18n::Arg::display(&cur),
					full = &full
				))
				.lead(Icon::Rebase)
				.on_click(move |doc| {
					let (o, f) = (o.clone(), f.clone());
					crate::view::defer(doc, move |app| run(app, &o, Op::Rebase(f)));
				}),
			);
		}
		if !phone && !stand.ahead && tip.as_deref() != snap.head.oid() {
			let (o, f) = (origin.clone(), full.clone());
			items.push(
				MenuItem::new(tr!(
					"git.rebase.interactive_rebase_onto",
					branch = stencil_i18n::Arg::display(&cur),
					target = &full
				))
				.lead(Icon::Rebase)
				.on_click(move |doc| {
					let (o, f) = (o.clone(), f.clone());
					crate::view::defer(doc, move |app| {
						super::rebase::start_interactive(app, &o, Some(f.clone()), f);
					});
				}),
			);
		}
		if stand.ahead {
			let (o, f) = (origin.clone(), full.clone());
			items.push(
				MenuItem::new(tr!(
					"git.menus.fast_forward_cur_to_full",
					cur = stencil_i18n::Arg::display(&cur),
					full = &full
				))
				.lead(Icon::Push)
				.on_click(move |doc| {
					let (o, f) = (o.clone(), f.clone());
					crate::view::defer(doc, move |app| run(app, &o, Op::FastForward(f)));
				}),
			);
		}
		items.push(MenuItem::separator());
	}
	if remote.is_none() {
		let (o, at) = (origin.clone(), tip.clone());
		items.push(item(&tr!("git.menus.create_branch_here"), Icon::Branch, move |app| {
			if let (Some(block), Some(sha)) = (o.block, at.as_deref())
				&& !crate::view::phone::on(app)
			{
				super::graph::start_create_ref(app, block, sha, super::graph::CreateRefKind::Branch);
			} else {
				super::dialog::open(app, &o, Form::CreateBranch { at: at.clone() });
			}
		}));
		if held_wt.is_none() {
			let (o, target) = (origin.clone(), name.to_owned());
			items.push(item(
				&tr!("git.menus.create_worktree_from_branch"),
				Icon::Folder,
				move |app| {
					super::dialog::open(app, &o, Form::AddWorktree { target: Some(target.clone()) });
				},
			));
		}
		let (o, n) = (origin.clone(), name.to_owned());
		items.push(item(&tr!("git.menus.rename"), Icon::Pen, move |app| {
			super::dialog::open(app, &o, Form::RenameBranch { name: n.clone() });
		}));
		if !here && (!snap.remotes.is_empty() || upstream.is_some()) {
			let (o, b_name, cur_up) = (origin.clone(), name.to_owned(), upstream.clone());
			items.push(item(&tr!("git.menus.set_upstream"), Icon::Branch, move |app| {
				super::dialog::open(app, &o, Form::SetUpstream {
					branch:  b_name.clone(),
					current: cur_up.clone(),
				});
			}));
		}
	} else {
		let (o, target) = (origin.clone(), full.clone());
		items.push(item(&tr!("git.menus.create_worktree_from_branch"), Icon::Folder, move |app| {
			super::dialog::open(app, &o, Form::AddWorktree { target: Some(target.clone()) });
		}));
	}
	if let Some((_, page)) = &web_info {
		let pr_branch = if remote.is_none() {
			upstream
				.as_deref()
				.and_then(|u| split_upstream(&snap, u).map(|(_, b)| b))
				.unwrap_or_else(|| name.to_owned())
		} else {
			name.to_owned()
		};
		let pr_url = pr_web_url(page, Some(&pr_branch), None);
		items.push(item(&tr!("git.menus.start_pull_request"), Icon::Globe, move |app| {
			crate::view::browser::open_link(app, &pr_url);
		}));
	}
	if let Some(tip) = &tip
		&& !here
	{
		items.push(reset_submenu(origin, &cur, tip, false));
	}
	if !phone {
		items.push(MenuItem::separator());
		let pin_label = if vis.is_pinned(&full_ref) {
			tr!("git.menus.unpin_from_left")
		} else {
			tr!("git.menus.pin_to_left")
		};
		let (o, f_ref) = (origin.clone(), full_ref.clone());
		items.push(item(&pin_label, Icon::Pin, move |app| {
			super::edit_visibility(app, &o, |v| v.toggle_pin(&f_ref));
		}));
		let parent_hidden = remote.is_some_and(|r| vis.is_remote_hidden(r));
		let parent_soloed = remote.is_some_and(|r| vis.is_remote_soloed(r));
		let soloing = vis.is_soloing();
		let inherited_blank = (!soloing && parent_hidden) || parent_soloed;
		let soloed = vis.solo_refs.iter().any(|r| r == &full_ref) || parent_soloed;
		let solo_label = if soloed {
			tr!("git.menus.unsolo")
		} else {
			tr!("git.menus.solo")
		};
		let (o, f_ref) = (origin.clone(), full_ref.clone());
		items.push(
			item(&solo_label, Icon::Crosshair, move |app| {
				super::edit_visibility(app, &o, |v| v.toggle_solo_ref(&f_ref));
			})
			.disabled(inherited_blank),
		);
		if !here {
			let hidden = vis.exclude_refs.iter().any(|r| r == &full_ref) || parent_hidden;
			let (hide_label, hide_icon) = if hidden {
				(tr!("git.menus.show_in_graph"), Icon::Eye)
			} else {
				(tr!("git.menus.hide_in_graph"), Icon::EyeOff)
			};
			let (o, f_ref) = (origin.clone(), full_ref);
			items.push(
				item(&hide_label, hide_icon, move |app| {
					super::edit_visibility(app, &o, |v| v.toggle_hide_ref(&f_ref));
				})
				.disabled(soloing || inherited_blank),
			);
		}
		if vis.is_filtered() {
			let o = origin.clone();
			if vis.is_soloing() {
				items.push(item(&tr!("git.menus.unsolo_all"), Icon::Eye, move |app| {
					super::edit_visibility(app, &o, |v| v.clear_solo());
				}));
			} else {
				items.push(item(&tr!("git.menus.show_all_refs"), Icon::Eye, move |app| {
					super::edit_visibility(app, &o, |v| v.reset_filters());
				}));
			}
		}
	}
	items.push(MenuItem::separator());
	items.push(item(&tr!("git.menus.copy_name"), Icon::Copy, move |app| copy(app, &full)));
	if let Some((_, page)) = &web_info {
		let link_branch = if remote.is_none() {
			upstream
				.as_deref()
				.and_then(|u| split_upstream(&snap, u).map(|(_, b)| b))
				.unwrap_or_else(|| name.to_owned())
		} else {
			name.to_owned()
		};
		let link = branch_web_url(page, &link_branch);
		items.push(item(&tr!("git.menus.copy_link_to_branch"), Icon::Link, move |app| {
			copy(app, &link);
		}));
	}
	if remote.is_none() && !here {
		items.push(MenuItem::separator());
		if let Some(wt) = held_wt {
			items.extend(worktree_remove_items(origin, &snap, &wt));
		} else {
			let (o, n) = (origin.clone(), name.to_owned());
			items.push(
				item(&tr!("git.menus.delete_ellipsis"), Icon::Trash, move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!("git.menus.delete_n", n = stencil_i18n::Arg::display(&n)),
						body:   tr!("git.menus.the_branch_reference_is_removed_undo").into_owned(),
						action: tr!("git.menus.delete").into_owned(),
						danger: true,
						op:     Op::DeleteBranches(vec![n.clone()]),
					});
				})
				.danger(),
			);
			if !upstream_gone
				&& let Some(up) = &upstream
				&& let Some((rem, rem_branch)) = split_upstream(&snap, up)
			{
				let (o, n) = (origin.clone(), name.to_owned());
				items.push(
					item(&tr!("git.menus.delete_local_and_remote"), Icon::Trash, move |app| {
						super::dialog::open(app, &o, Form::Confirm {
							title:  tr!(
								"git.menus.delete_local_and_remote_title",
								local = stencil_i18n::Arg::display(&n),
								remote = stencil_i18n::Arg::display(&rem),
								remote_branch = stencil_i18n::Arg::display(&rem_branch),
							),
							body:   tr!(
								"git.menus.delete_local_and_remote_body",
								local = stencil_i18n::Arg::display(&n),
								remote = stencil_i18n::Arg::display(&rem),
								remote_branch = stencil_i18n::Arg::display(&rem_branch),
							),
							action: tr!("git.menus.delete").into_owned(),
							danger: true,
							op:     Op::DeleteBranchBoth {
								name:          n.clone(),
								remote:        rem.clone(),
								remote_branch: rem_branch.clone(),
							},
						});
					})
					.danger(),
				);
			}
		}
	} else if let Some(r) = remote {
		let (o, r, n) = (origin.clone(), r.to_owned(), name.to_owned());
		items.push(MenuItem::separator());
		items.push(
			item(&tr!("git.menus.delete_on_remote"), Icon::Trash, move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!(
						"git.menus.delete_r_n",
						r = stencil_i18n::Arg::display(&r),
						n = stencil_i18n::Arg::display(&n)
					),
					body:   tr!(
						"git.menus.runs_git_push_r_delete_n",
						r = stencil_i18n::Arg::display(&r),
						n = stencil_i18n::Arg::display(&n)
					),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op:     Op::DeleteRemoteBranch { remote: r.clone(), name: n.clone() },
				});
			})
			.danger(),
		);
	}
	open_at(app, x, y, items);
}

/// Batch context menu for multi-selected local branches in the Refs tab.
pub fn branches_batch(app: &mut Tern, origin: &Origin, names: Vec<String>, x: f32, y: f32) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let snap = Rc::clone(&repo.snap);
	let mut free = Vec::new();
	let mut held = Vec::new();
	for name in &names {
		let is_held = snap.head.branch() == Some(name.as_str())
			|| snap
				.worktrees
				.iter()
				.any(|w| w.kind == WorktreeKind::Linked && w.branch.as_deref() == Some(name.as_str()));
		if is_held {
			held.push(name.clone());
		} else {
			free.push(name.clone());
		}
	}
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let soloing = vis.is_soloing();
	let full_refs: Vec<String> = names.iter().map(|n| format!("refs/heads/{n}")).collect();
	let hideable_refs: Vec<String> = names
		.iter()
		.filter(|name| snap.head.branch() != Some(name.as_str()))
		.map(|n| format!("refs/heads/{n}"))
		.collect();
	let any_hidden = hideable_refs
		.iter()
		.any(|r| vis.is_ref_hidden(r, None, false));
	let any_visible = hideable_refs
		.iter()
		.any(|r| !vis.is_ref_hidden(r, None, false));
	let any_soloed = full_refs.iter().any(|r| vis.is_ref_soloed(r, None));
	let any_unsoloed = full_refs.iter().any(|r| !vis.is_ref_soloed(r, None));
	let mut items = Vec::new();
	if any_hidden {
		let label = tr!("git.refs.show_count_branches", count = hideable_refs.len());
		let (o, refs) = (origin.clone(), hideable_refs.clone());
		items.push(
			item(&label, Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| {
					v.exclude_refs.retain(|r| !refs.iter().any(|k| k == r));
				});
			})
			.disabled(soloing),
		);
	}
	if any_visible {
		let label = tr!("git.refs.hide_count_branches", count = hideable_refs.len());
		let (o, refs) = (origin.clone(), hideable_refs);
		items.push(
			item(&label, Icon::EyeOff, move |app| {
				super::edit_visibility(app, &o, |v| {
					for r in &refs {
						if !v.exclude_refs.iter().any(|x| x == r) {
							v.exclude_refs.push(r.clone());
						}
					}
				});
			})
			.disabled(soloing),
		);
	}
	if any_unsoloed {
		let label = tr!("git.refs.solo_count_branches", count = full_refs.len());
		let (o, refs) = (origin.clone(), full_refs.clone());
		items.push(item(&label, Icon::CircleDashed, move |app| {
			super::edit_visibility(app, &o, |v| {
				v.smart_branches = false;
				for r in &refs {
					if !v.solo_refs.iter().any(|x| x == r) {
						v.solo_refs.push(r.clone());
					}
				}
			});
		}));
	}
	if any_soloed {
		let label = tr!("git.refs.unsolo_count_branches", count = full_refs.len());
		let (o, refs) = (origin.clone(), full_refs);
		items.push(item(&label, Icon::CircleDashed, move |app| {
			super::edit_visibility(app, &o, |v| {
				v.solo_refs.retain(|r| !refs.iter().any(|k| k == r));
			});
		}));
	}
	if !free.is_empty() {
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		let label = tr!("git.refs.delete_count_branches", count = free.len());
		let o = origin.clone();
		items.push(
			item(&label, Icon::Trash, move |app| {
				let title = tr!("git.refs.delete_count_branches", count = free.len());
				let deleted =
					tr!("git.menus.value_are_removed_undo_restores_them", value = names_line(&free));
				let kept = match held.as_slice() {
					[] => String::new(),
					[one] => tr!("git.menus.one_stays_it_is_checked_out", one = one),
					all => tr!("git.menus.value_stay_they_are_checked_out", value = names_line(all)),
				};
				super::dialog::open(app, &o, Form::Confirm {
					title,
					body: format!("{deleted}{kept}"),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op: Op::DeleteBranches(free.clone()),
				});
			})
			.danger(),
		);
	}
	open_at(app, x, y, items);
}

/// Context menu for a Detached HEAD row in the Refs tab.
pub fn detached_head(app: &mut Tern, origin: &Origin, oid: &str, x: f32, y: f32) {
	let id = oid.to_owned();
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let is_soloed = vis.is_ref_soloed("HEAD", None);
	let soloing = vis.is_soloing();
	let is_hidden = vis.exclude_refs.iter().any(|r| r == "HEAD");
	let (hide_label, hide_icon) = if is_hidden {
		(tr!("git.menus.show_in_graph"), Icon::Eye)
	} else {
		(tr!("git.menus.hide_in_graph"), Icon::EyeOff)
	};
	let items = vec![
		item(&tr!("git.menus.create_branch_here"), Icon::Branch, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| super::dialog::open(app, &o, Form::CreateBranch { at: Some(id.clone()) })
		}),
		item(&tr!("git.menus.create_tag_here"), Icon::Tag, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| super::dialog::open(app, &o, Form::CreateTag { at: id.clone() })
		}),
		item(&tr!("git.menus.create_worktree_from_commit"), Icon::Folder, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| super::dialog::open(app, &o, Form::AddWorktree { target: Some(id.clone()) })
		}),
		MenuItem::separator(),
		item(&tr!("git.menus.edit_message"), Icon::Pen, {
			let o = origin.clone();
			move |app| super::dialog::edit_message(app, &o)
		}),
		item(&tr!("git.menus.cherry_pick"), Icon::Cherry, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| run(app, &o, Op::CherryPick(id.clone()))
		}),
		item(&tr!("git.menus.revert"), Icon::Revert, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| run(app, &o, Op::Revert(id.clone()))
		}),
		reset_submenu(origin, "HEAD", &id, true),
		MenuItem::separator(),
		item(&tr!("git.menus.copy_sha"), Icon::Hash, {
			let id = id.clone();
			move |app| copy(app, &id)
		}),
		item(&tr!("git.menus.save_as_patch"), Icon::Download, {
			let (o, id) = (origin.clone(), id.clone());
			move |app| super::dialog::open(app, &o, Form::SavePatch { id: id.clone() })
		}),
		MenuItem::separator(),
		MenuItem::new(tr!("git.refs.solo_in_graph"))
			.checked(is_soloed)
			.on_click({
				let o = origin.clone();
				move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::edit_visibility(app, &o, |v| v.toggle_solo_ref("HEAD"));
					});
				}
			}),
		item(&hide_label, hide_icon, {
			let o = origin.clone();
			move |app| super::edit_visibility(app, &o, |v| v.toggle_hide_ref("HEAD"))
		})
		.disabled(soloing),
	];
	open_at(app, x, y, items);
}

/// Builds the destructive removal items for linked worktree `wt`:
/// `Remove worktree`, `Remove worktree & delete branch`, and (when the branch
/// tracks a live remote branch) `Remove worktree & delete local + remote
/// branch`.
fn worktree_remove_items(origin: &Origin, snap: &Snapshot, wt: &Worktree) -> Vec<MenuItem> {
	let mut items = vec![
		item(&tr!("git.refs.remove_worktree"), Icon::Trash, {
			let (o, p, name) = (origin.clone(), wt.path.clone(), wt.name.clone());
			move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.refs.remove_worktree_name", name = &name),
					body:   tr!("git.refs.remove_worktree_body").into_owned(),
					action: tr!("git.refs.remove").into_owned(),
					danger: true,
					op:     Op::WorktreeRemove { path: p.clone(), force: false },
				});
			}
		})
		.danger(),
	];
	if let Some(branch_name) = wt.branch.clone() {
		items.push(
			item(&tr!("git.refs.remove_worktree_and_branch"), Icon::Trash, {
				let (o, p, name, b) =
					(origin.clone(), wt.path.clone(), wt.name.clone(), branch_name.clone());
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.refs.remove_worktree_and_branch_title",
							name = &name,
							branch = &b,
						),
						body:   tr!("git.refs.remove_worktree_and_branch_body", branch = &b),
						action: tr!("git.refs.remove").into_owned(),
						danger: true,
						op:     Op::WorktreeRemoveWithBranch {
							path:          p.clone(),
							branch:        b.clone(),
							delete_remote: None,
							force:         false,
						},
					});
				}
			})
			.danger(),
		);
		let upstream_remote = snap
			.branches
			.iter()
			.find(|b| b.remote.is_none() && b.name == branch_name && !b.gone)
			.and_then(|b| b.upstream.as_deref())
			.and_then(|u| split_upstream(snap, u));
		if let Some((rem, rem_branch)) = upstream_remote {
			items.push(
				item(&tr!("git.refs.remove_worktree_and_both_branches"), Icon::Trash, {
					let (o, p, name, b) =
						(origin.clone(), wt.path.clone(), wt.name.clone(), branch_name);
					move |app| {
						super::dialog::open(app, &o, Form::Confirm {
							title:  tr!(
								"git.refs.remove_worktree_and_both_branches_title",
								name = &name,
								branch = &b,
							),
							body:   tr!(
								"git.refs.remove_worktree_and_both_branches_body",
								branch = &b,
								remote = &rem,
								remote_branch = &rem_branch,
							),
							action: tr!("git.refs.remove").into_owned(),
							danger: true,
							op:     Op::WorktreeRemoveWithBranch {
								path:          p.clone(),
								branch:        b.clone(),
								delete_remote: Some((rem.clone(), rem_branch.clone())),
								force:         false,
							},
						});
					}
				})
				.danger(),
			);
		}
	}
	items
}

/// Context menu for a worktree row in the Refs tab.
pub fn worktree(app: &mut Tern, origin: &Origin, path: &Path, x: f32, y: f32) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let snap = Rc::clone(&repo.snap);
	let Some(wt) = snap.worktrees.iter().find(|w| w.path == path).cloned() else {
		return;
	};
	let mut items = vec![
		item(&tr!("git.refs.open_worktree"), Icon::Open, {
			let (from, wt_path) = (origin.root.clone(), wt.path.clone());
			move |app| open_worktree(app, &from, &wt_path)
		}),
		item(&tr!("git.refs.open_worktree_new_tab"), Icon::Open, {
			let to = origin.root.at(wt.path.clone());
			move |app| {
				app.session
					.new_git(to.clone(), crate::session::file::Where::Tab);
				app.render();
			}
		}),
		item(&tr!("git.menus.copy_path"), Icon::Copy, {
			let text = wt.path.display().to_string();
			move |app| copy(app, &text)
		}),
	];
	if wt.kind == WorktreeKind::Linked {
		items.push(MenuItem::separator());
		let lock_label = if wt.locked {
			tr!("git.refs.unlock_worktree")
		} else {
			tr!("git.refs.lock_worktree")
		};
		let lock_icon = if wt.locked { Icon::Unlock } else { Icon::Lock };
		items.push(item(&lock_label, lock_icon, {
			let (o, p, lock) = (origin.clone(), wt.path.clone(), !wt.locked);
			move |app| {
				let op = if lock {
					Op::WorktreeLock { path: p.clone(), reason: None }
				} else {
					Op::WorktreeUnlock(p.clone())
				};
				run(app, &o, op);
			}
		}));
		if wt.prunable {
			items.push(item(&tr!("git.refs.prune_worktrees"), Icon::Scissors, {
				let o = origin.clone();
				move |app| run(app, &o, Op::WorktreePrune)
			}));
		}
		items.push(MenuItem::separator());
		items.extend(worktree_remove_items(origin, &snap, &wt));
	}
	open_at(app, x, y, items);
}

/// Context menu for a submodule row in the Refs tab.
pub fn submodule(app: &mut Tern, origin: &Origin, path: &str, x: f32, y: f32) {
	let Some(sub) = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.snap.submodules.iter().find(|s| s.path == path))
		.cloned()
	else {
		return;
	};
	let mut items = Vec::new();
	if sub.state != SubmoduleState::Uninitialized && !sub.deleted {
		items.push(item(&tr!("git.refs.open_submodule"), Icon::Open, {
			let (from, rel) = (origin.root.clone(), sub.path.clone());
			move |app| {
				let to = from.at(stencil_files::proto::join(&from.root, rel.as_bytes()));
				if let Some(id) = super::block_for(app, &from) {
					super::navigate(app, id, &to);
				} else {
					super::reveal(app, &to);
					app.render();
				}
			}
		}));
	}
	if sub.state == SubmoduleState::Uninitialized {
		items.push(item(&tr!("git.refs.initialize_submodule"), Icon::Download, {
			let (o, p) = (origin.clone(), sub.path.clone());
			move |app| {
				run(app, &o, Op::SubmoduleUpdate {
					path:      Some(p.clone()),
					init:      true,
					recursive: false,
				});
			}
		}));
	}
	if !sub.deleted {
		items.push(item(&tr!("git.refs.update_submodule"), Icon::Refresh, {
			let (o, p) = (origin.clone(), sub.path.clone());
			move |app| {
				run(app, &o, Op::SubmoduleUpdate {
					path:      Some(p.clone()),
					init:      false,
					recursive: false,
				});
			}
		}));
		items.push(item(&tr!("git.refs.sync_submodule"), Icon::Refresh, {
			let (o, p) = (origin.clone(), sub.path.clone());
			move |app| run(app, &o, Op::SubmoduleSync(Some(p.clone())))
		}));
		if sub.added || matches!(sub.state, SubmoduleState::Modified | SubmoduleState::Conflicted) {
			items.push(item(&tr!("git.refs.commit_submodule_changes"), Icon::Commit, {
				let (o, p) = (origin.clone(), sub.path.clone());
				move |app| {
					super::dialog::open(app, &o, Form::CommitSubmodule { path: p.clone() });
				}
			}));
		}
		items.push(item(&tr!("git.refs.edit_submodule_url"), Icon::Pen, {
			let (o, p, url) = (origin.clone(), sub.path.clone(), sub.url.clone().unwrap_or_default());
			move |app| {
				super::dialog::open(app, &o, Form::EditSubmoduleUrl {
					path: p.clone(),
					url:  url.clone(),
				});
			}
		}));
	}
	items.push(MenuItem::separator());
	items.push(item(&tr!("git.menus.copy_path"), Icon::Copy, {
		let p = sub.path.clone();
		move |app| copy(app, &p)
	}));
	if let Some(url) = sub.url {
		items.push(item(&tr!("git.refs.copy_url"), Icon::Link, move |app| copy(app, &url)));
	}
	items.push(MenuItem::separator());
	if !sub.deleted
		&& (sub.dirty || matches!(sub.state, SubmoduleState::Modified | SubmoduleState::Conflicted))
	{
		items.push(
			item(&tr!("git.refs.discard_submodule_changes"), Icon::Revert, {
				let (o, p) = (origin.clone(), sub.path.clone());
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!("git.refs.discard_submodule_title", path = &p),
						body:   tr!("git.refs.discard_submodule_body").into_owned(),
						action: tr!("git.menus.discard").into_owned(),
						danger: true,
						op:     Op::SubmoduleDiscard(p.clone()),
					});
				}
			})
			.danger(),
		);
	}
	items.push(
		item(&tr!("git.refs.remove_submodule"), Icon::Trash, {
			let (o, p) = (origin.clone(), sub.path.clone());
			move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.refs.remove_submodule_title", path = &p),
					body:   tr!("git.refs.remove_submodule_body").into_owned(),
					action: tr!("git.refs.remove").into_owned(),
					danger: true,
					op:     Op::SubmoduleRemove(p.clone()),
				});
			}
		})
		.danger(),
	);
	open_at(app, x, y, items);
}

/// The local branches under a branch folder, as its menu deletes them.
#[derive(Debug, Default, PartialEq, Eq)]
struct FolderBranches {
	/// Deletable: checked out in no worktree.
	free: Vec<String>,
	/// The deletable ones whose upstream is gone.
	gone: Vec<String>,
	/// Checked out here or in a linked worktree (git refuses to delete them).
	held: Vec<String>,
}

impl FolderBranches {
	/// The local branches of `snap` under folder `path` (`feature/ui`: every
	/// `feature/ui/…`, never `feature/uix`).
	fn of(snap: &Snapshot, path: &str) -> Self {
		let mut folder = Self::default();
		let under = snap.branches.iter().filter(|b| {
			b.remote.is_none()
				&& b
					.name
					.strip_prefix(path)
					.is_some_and(|rest| rest.starts_with('/'))
		});
		for b in under {
			// An ovnfs checkout's branch is its own repository's.
			let held = b.current
				|| snap.worktrees.iter().any(|w| {
					w.kind == WorktreeKind::Linked && w.branch.as_deref() == Some(b.name.as_str())
				});
			if held {
				folder.held.push(b.name.clone());
				continue;
			}
			if b.gone {
				folder.gone.push(b.name.clone());
			}
			folder.free.push(b.name.clone());
		}
		folder
	}
}

/// The menu for branch folder `path` (`feature/ui`) in the Refs tab: delete
/// every branch under it, or only those whose upstream is gone (the
/// checked-out ones stay); copy its prefix.
pub fn branch_folder(app: &mut Tern, origin: &Origin, path: &str, x: f32, y: f32) {
	let Some((folder, all_refs, hideable_refs)) = app.session.repos.get(&origin.root).map(|r| {
		let under = r.snap.branches.iter().filter(|b| {
			b.remote.is_none()
				&& b
					.name
					.strip_prefix(path)
					.is_some_and(|rest| rest.starts_with('/'))
		});
		let mut all_refs = Vec::new();
		let mut hideable_refs = Vec::new();
		for b in under {
			let full = b.full_name();
			if !b.current {
				hideable_refs.push(full.clone());
			}
			all_refs.push(full);
		}
		(FolderBranches::of(&r.snap, path), all_refs, hideable_refs)
	}) else {
		return;
	};
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let prefix = format!("{path}/");
	let FolderBranches { free, gone, held } = folder;
	let mut items = Vec::new();
	if !all_refs.is_empty() {
		let all_soloed = all_refs
			.iter()
			.all(|name| vis.solo_refs.iter().any(|r| r == name));
		let solo_label = if all_soloed {
			tr!("git.menus.unsolo")
		} else {
			tr!("git.menus.solo")
		};
		let (o, refs) = (origin.clone(), all_refs);
		items.push(item(&solo_label, Icon::Crosshair, move |app| {
			super::edit_visibility(app, &o, |v| v.toggle_solo_refs(&refs));
		}));
	}
	if !hideable_refs.is_empty() {
		let all_hidden = hideable_refs
			.iter()
			.all(|name| vis.exclude_refs.iter().any(|r| r == name));
		let (hide_label, hide_icon) = if all_hidden {
			(tr!("git.menus.show_in_graph"), Icon::Eye)
		} else {
			(tr!("git.menus.hide_in_graph"), Icon::EyeOff)
		};
		let (o, refs) = (origin.clone(), hideable_refs);
		items.push(item(&hide_label, hide_icon, move |app| {
			super::edit_visibility(app, &o, |v| v.toggle_hide_refs(&refs));
		}));
	}
	if vis.is_filtered() {
		let o = origin.clone();
		if vis.is_soloing() {
			items.push(item(&tr!("git.menus.unsolo_all"), Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| v.clear_solo());
			}));
		} else {
			items.push(item(&tr!("git.menus.show_all_refs"), Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| v.reset_filters());
			}));
		}
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	let p = prefix.clone();
	items.push(item(&tr!("git.menus.copy_prefix"), Icon::Copy, move |app| copy(app, &p)));
	// Nothing deletable (every branch under it checked out): no Delete.
	if !free.is_empty() {
		items.push(MenuItem::separator());
		if !gone.is_empty() && gone.len() < free.len() {
			let label = tr!("git.menus.delete_gone_count", count = gone.len());
			let (o, p, h) = (origin.clone(), prefix.clone(), held.clone());
			items.push(
				item(&label, Icon::Trash, move |app| {
					confirm_delete(app, &o, &p, &tr!("git.menus.gone_branches"), gone.clone(), &h);
				})
				.danger(),
			);
		}
		let label = tr!("git.menus.delete_count", count = free.len());
		let o = origin.clone();
		items.push(
			item(&label, Icon::Trash, move |app| {
				confirm_delete(app, &o, &prefix, &tr!("git.menus.branches"), free.clone(), &held);
			})
			.danger(),
		);
	}
	open_at(app, x, y, items);
}

/// Asks before deleting `names`, the `what` (`branches`, `gone branches`)
/// under `prefix`; the body also names the `held` ones that stay.
fn confirm_delete(
	app: &mut Tern,
	origin: &Origin,
	prefix: &str,
	what: &str,
	names: Vec<String>,
	held: &[String],
) {
	let (title, deleted) = match names.as_slice() {
		[one] => {
			(tr!("git.menus.delete_one", one = one), tr!("git.menus.one_removed_undo", name = one))
		},
		all => (
			tr!(
				"git.menus.delete_count_what_under_prefix",
				count = all.len(),
				what = what,
				prefix = prefix
			),
			tr!("git.menus.value_are_removed_undo_restores_them", value = names_line(all)),
		),
	};
	let kept = match held {
		[] => String::new(),
		[one] => tr!("git.menus.one_stays_it_is_checked_out", one = one),
		all => tr!("git.menus.value_stay_they_are_checked_out", value = names_line(all)),
	};
	super::dialog::open(app, origin, Form::Confirm {
		title,
		body: format!("{deleted}{kept}"),
		action: tr!("git.menus.delete").into_owned(),
		danger: true,
		op: Op::DeleteBranches(names),
	});
}

/// `a`, `a and b`, `a, b and c`, or the first three `and N more`.
pub(super) fn names_line(names: &[String]) -> String {
	const SHOWN: usize = 3;
	match names {
		[] => String::new(),
		[one] => one.clone(),
		[init @ .., last] if names.len() <= SHOWN => {
			tr!("git.menus.value_and_last", value = init.join(", "), last = last)
		},
		_ => tr!(
			"git.menus.value_and_count_more",
			value = names[..SHOWN].join(", "),
			count = names.len() - SHOWN
		),
	}
}

/// The tag menu.
pub fn tag(app: &mut Tern, origin: &Origin, name: &str, x: f32, y: f32) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let snap = Rc::clone(&repo.snap);
	let tag_entry = snap.tags.iter().find(|t| t.name == name);
	let target = tag_entry.map(|t| t.target.as_str());
	let tag_subject = tag_entry
		.and_then(|t| t.subject.clone())
		.unwrap_or_default();
	let cur = snap
		.head
		.branch()
		.map_or_else(|| String::from("HEAD"), str::to_owned);
	let n = name.to_owned();
	let mut items = Vec::new();
	// Checkout hides where HEAD is detached at the tag, Merge/Rebase where HEAD
	// already holds it.
	let detached_here = matches!(&snap.head, Head::Detached { oid } if Some(oid.as_str()) == target);
	if !detached_here {
		items.push(item(&tr!("git.menus.checkout"), Icon::Tag, {
			let (o, n) = (origin.clone(), n.clone());
			move |app| run(app, &o, Op::CheckoutDetached(n.clone()))
		}));
	}
	if !target.is_some_and(|t| super::pages::lineage(&snap, t).merged) {
		items.push(item(&tr!("git.menus.merge_into_current_branch"), Icon::Merge, {
			let (o, n) = (origin.clone(), n.clone());
			move |app| run(app, &o, Op::Merge(n.clone()))
		}));
		items.push(
			MenuItem::new(tr!(
				"git.menus.rebase_cur_onto_full",
				cur = stencil_i18n::Arg::display(&cur),
				full = stencil_i18n::Arg::display(&n),
			))
			.lead(Icon::Rebase)
			.on_click({
				let (o, n) = (origin.clone(), n.clone());
				move |doc| {
					let (o, n) = (o.clone(), n.clone());
					crate::view::defer(doc, move |app| run(app, &o, Op::Rebase(n)));
				}
			}),
		);
		if !phone {
			items.push(
				MenuItem::new(tr!(
					"git.rebase.interactive_rebase_onto",
					branch = stencil_i18n::Arg::display(&cur),
					target = stencil_i18n::Arg::display(&n),
				))
				.lead(Icon::Rebase)
				.on_click({
					let (o, n) = (origin.clone(), n.clone());
					move |doc| {
						let (o, n) = (o.clone(), n.clone());
						crate::view::defer(doc, move |app| {
							super::rebase::start_interactive(app, &o, Some(n.clone()), n);
						});
					}
				}),
			);
		}
	}
	// One remote: Push to it; several: a Push to submenu of them + All remotes.
	let several = snap.remotes.len() > 1;
	let mut pushes: Vec<MenuItem> = snap
		.remotes
		.iter()
		.map(|remote| {
			let label = if several {
				remote.name.clone()
			} else {
				tr!("git.menus.push_to_remote", remote = stencil_i18n::Arg::display(&remote.name))
			};
			let (o, remote, n) = (origin.clone(), remote.name.clone(), n.clone());
			item(&label, Icon::Push, move |app| {
				run(app, &o, Op::PushTag { remote: remote.clone(), name: n.clone() });
			})
		})
		.collect();
	if several {
		pushes.push(MenuItem::separator());
		pushes.push(item(&tr!("git.menus.push_tag_all_remotes"), Icon::Push, {
			let (o, n) = (origin.clone(), n.clone());
			move |app| run(app, &o, Op::PushTagAll(n.clone()))
		}));
		items.push(MenuItem::submenu(tr!("git.menus.push_to"), pushes).lead(Icon::Push));
	} else {
		items.extend(pushes);
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	if let Some(target_oid) = target {
		let (o, at) = (origin.clone(), target_oid.to_owned());
		items.push(item(&tr!("git.menus.create_branch_here"), Icon::Branch, move |app| {
			super::dialog::open(app, &o, Form::CreateBranch { at: Some(at.clone()) });
		}));
		items.push(item(&tr!("git.menus.create_worktree_from_commit"), Icon::Folder, {
			let (o, n) = (origin.clone(), n.clone());
			move |app| super::dialog::open(app, &o, Form::AddWorktree { target: Some(n.clone()) })
		}));
		if snap.head.oid() != Some(target_oid) {
			items.push(item(&tr!("git.menus.cherry_pick"), Icon::Cherry, {
				let (o, oid) = (origin.clone(), target_oid.to_owned());
				move |app| run(app, &o, Op::CherryPick(oid.clone()))
			}));
		}
		items.push(item(&tr!("git.menus.revert"), Icon::Revert, {
			let (o, oid) = (origin.clone(), target_oid.to_owned());
			move |app| run(app, &o, Op::Revert(oid.clone()))
		}));
		items.push(reset_submenu(origin, &cur, target_oid, false));
		items.push(MenuItem::separator());
	}
	items.push(item(&tr!("git.menus.annotate_tag"), Icon::Pen, {
		let (o, n, message) = (origin.clone(), n.clone(), tag_subject);
		move |app| {
			super::dialog::open(app, &o, Form::AnnotateTag {
				name:    n.clone(),
				message: message.clone(),
			});
		}
	}));
	if !phone {
		items.push(MenuItem::separator());
		let full_ref = format!("refs/tags/{name}");
		let vis = app
			.session
			.settings
			.git
			.visibility(&super::repo_settings_key(app, &origin.root));
		let soloing = vis.is_soloing();
		let soloed = vis.solo_refs.iter().any(|r| r == &full_ref);
		let solo_label = if soloed {
			tr!("git.menus.unsolo")
		} else {
			tr!("git.menus.solo")
		};
		let (o, f_ref) = (origin.clone(), full_ref.clone());
		items.push(item(&solo_label, Icon::Crosshair, move |app| {
			super::edit_visibility(app, &o, |v| v.toggle_solo_ref(&f_ref));
		}));
		let hidden = vis.exclude_refs.iter().any(|r| r == &full_ref);
		let (hide_label, hide_icon) = if hidden {
			(tr!("git.menus.show_in_graph"), Icon::Eye)
		} else {
			(tr!("git.menus.hide_in_graph"), Icon::EyeOff)
		};
		let (o, f_ref) = (origin.clone(), full_ref);
		items.push(
			item(&hide_label, hide_icon, move |app| {
				super::edit_visibility(app, &o, |v| v.toggle_hide_ref(&f_ref));
			})
			.disabled(soloing),
		);
		if vis.is_filtered() {
			let o = origin.clone();
			if vis.is_soloing() {
				items.push(item(&tr!("git.menus.unsolo_all"), Icon::Eye, move |app| {
					super::edit_visibility(app, &o, |v| v.clear_solo());
				}));
			} else {
				items.push(item(&tr!("git.menus.show_all_refs"), Icon::Eye, move |app| {
					super::edit_visibility(app, &o, |v| v.reset_filters());
				}));
			}
		}
	}
	items.push(MenuItem::separator());
	let copied = n.clone();
	items.push(item(&tr!("git.menus.copy_name"), Icon::Copy, move |app| copy(app, &copied)));
	if let Some((_, page)) = remote_page_for(&snap, None, None) {
		let link = tag_web_url(&page, &n);
		items.push(item(&tr!("git.menus.copy_link_to_tag"), Icon::Link, move |app| {
			copy(app, &link);
		}));
	}
	items.push(MenuItem::separator());
	items.push(
		item(&tr!("git.menus.delete_ellipsis"), Icon::Trash, {
			let (o, n) = (origin.clone(), n.clone());
			move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.menus.delete_tag_n", n = stencil_i18n::Arg::display(&n)),
					body:   tr!("git.menus.only_the_local_tag_is_removed").into_owned(),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op:     Op::DeleteTag(n.clone()),
				});
			}
		})
		.danger(),
	);
	if snap.remotes.len() == 1 {
		let rem = snap.remotes[0].name.clone();
		let (o, n) = (origin.clone(), n);
		items.push(
			item(&tr!("git.menus.delete_tag_on_remote"), Icon::Trash, move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!(
						"git.menus.delete_tag_on_remote_title",
						tag = stencil_i18n::Arg::display(&n),
						remote = stencil_i18n::Arg::display(&rem),
					),
					body:   tr!(
						"git.menus.delete_tag_on_remote_body",
						tag = stencil_i18n::Arg::display(&n),
						remote = stencil_i18n::Arg::display(&rem),
					),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op:     Op::DeleteTagRemote { remote: rem.clone(), name: n.clone() },
				});
			})
			.danger(),
		);
	} else if snap.remotes.len() > 1 {
		let mut del_remotes: Vec<MenuItem> = snap
			.remotes
			.iter()
			.map(|remote| {
				let (o, rem, n) = (origin.clone(), remote.name.clone(), n.clone());
				item(&remote.name, Icon::Trash, move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.menus.delete_tag_on_remote_title",
							tag = stencil_i18n::Arg::display(&n),
							remote = stencil_i18n::Arg::display(&rem),
						),
						body:   tr!(
							"git.menus.delete_tag_on_remote_body",
							tag = stencil_i18n::Arg::display(&n),
							remote = stencil_i18n::Arg::display(&rem),
						),
						action: tr!("git.menus.delete").into_owned(),
						danger: true,
						op:     Op::DeleteTagRemote { remote: rem.clone(), name: n.clone() },
					});
				})
				.danger()
			})
			.collect();
		del_remotes.push(MenuItem::separator());
		del_remotes.push(
			item(&tr!("git.menus.all_remotes"), Icon::Trash, {
				let (o, n) = (origin.clone(), n);
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.menus.delete_tag_all_remotes_title",
							tag = stencil_i18n::Arg::display(&n),
						),
						body:   tr!(
							"git.menus.delete_tag_all_remotes_body",
							tag = stencil_i18n::Arg::display(&n),
						),
						action: tr!("git.menus.delete").into_owned(),
						danger: true,
						op:     Op::DeleteTagAllRemotes(n.clone()),
					});
				}
			})
			.danger(),
		);
		items.push(
			MenuItem::submenu(tr!("git.menus.delete_tag_on_remote"), del_remotes).lead(Icon::Trash),
		);
	}
	open_at(app, x, y, items);
}

/// The stash menu for `stash@{index}`.
pub fn stash(app: &mut Tern, origin: &Origin, index: usize, x: f32, y: f32) {
	let Some((target, message)) = app
		.session
		.repos
		.get(&origin.root)
		.and_then(|r| r.snap.stashes.iter().find(|s| s.index == index))
		.map(|s| (s.target.clone(), s.message.clone()))
	else {
		return;
	};
	let entry = |verb: StashVerb| Op::StashEntry { verb, index, target: target.clone() };
	let mut items = vec![
		item(&tr!("git.menus.apply"), Icon::Download, {
			let (o, op) = (origin.clone(), entry(StashVerb::Apply));
			move |app| run(app, &o, op.clone())
		}),
		item(&tr!("git.menus.pop"), Icon::Rewind, {
			let (o, op) = (origin.clone(), entry(StashVerb::Pop));
			move |app| run(app, &o, op.clone())
		}),
		MenuItem::separator(),
		item(&tr!("git.menus.create_branch_from_stash"), Icon::Branch, {
			let (o, target) = (origin.clone(), target.clone());
			move |app| {
				super::dialog::open(app, &o, Form::CreateBranchFromStash {
					index,
					target: target.clone(),
				});
			}
		}),
		item(&tr!("git.menus.edit_stash_message"), Icon::Pen, {
			let (o, target) = (origin.clone(), target.clone());
			move |app| {
				super::dialog::open(app, &o, Form::EditStashMessage {
					index,
					target: target.clone(),
					message: message.clone(),
				});
			}
		}),
	];
	let dropped = entry(StashVerb::Drop);
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let full_ref = format!("refs/stash/{target}");
	let is_hidden = vis.is_ref_hidden(&full_ref, None, false);
	let soloing = vis.is_soloing();
	items.push(MenuItem::separator());
	items.push(
		MenuItem::new(tr!("git.refs.hide_in_graph"))
			.checked(is_hidden)
			.disabled(soloing)
			.on_click({
				let o = origin.clone();
				move |doc| {
					let (o, f_ref) = (o.clone(), full_ref.clone());
					crate::view::defer(doc, move |app| {
						super::edit_visibility(app, &o, |v| v.toggle_hide_ref(&f_ref));
					});
				}
			}),
	);
	items.extend([
		MenuItem::separator(),
		item(&tr!("git.menus.drop_ellipsis"), Icon::Trash, {
			let (o, dropped) = (origin.clone(), dropped);
			move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.menus.drop_stash_2", stash = format!("stash@{{{index}}}")),
					body:   tr!("git.menus.the_stashed_changes_are_deleted").into_owned(),
					action: tr!("git.menus.drop").into_owned(),
					danger: true,
					op:     dropped.clone(),
				});
			}
		})
		.danger(),
	]);
	open_at(app, x, y, items);
}

/// Batch context menu for multi-selected stashes in the Refs tab.
pub fn stashes_batch(app: &mut Tern, origin: &Origin, targets: Vec<String>, x: f32, y: f32) {
	if targets.is_empty() {
		return;
	}
	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let soloing = vis.is_soloing();
	let full_refs: Vec<String> = targets.iter().map(|t| format!("refs/stash/{t}")).collect();
	let any_hidden = full_refs.iter().any(|r| vis.is_ref_hidden(r, None, false));
	let any_visible = full_refs.iter().any(|r| !vis.is_ref_hidden(r, None, false));
	let mut items = Vec::new();
	if any_hidden {
		let label = tr!("git.refs.show_count_stashes", count = full_refs.len());
		let (o, refs) = (origin.clone(), full_refs.clone());
		items.push(
			item(&label, Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| {
					v.exclude_refs.retain(|r| !refs.iter().any(|k| k == r));
				});
			})
			.disabled(soloing),
		);
	}
	if any_visible {
		let label = tr!("git.refs.hide_count_stashes", count = full_refs.len());
		let (o, refs) = (origin.clone(), full_refs);
		items.push(
			item(&label, Icon::EyeOff, move |app| {
				super::edit_visibility(app, &o, |v| {
					for r in &refs {
						if !v.exclude_refs.iter().any(|x| x == r) {
							v.exclude_refs.push(r.clone());
						}
					}
				});
			})
			.disabled(soloing),
		);
	}
	if !items.is_empty() {
		items.push(MenuItem::separator());
	}
	let count = targets.len();
	let label = tr!("git.refs.delete_count_stashes", count = count);
	let o = origin.clone();
	items.push(
		item(&label, Icon::Trash, move |app| {
			super::dialog::open(app, &o, Form::Confirm {
				title:  tr!("git.refs.delete_count_stashes", count = count),
				body:   tr!("git.menus.the_stashed_changes_are_deleted").into_owned(),
				action: tr!("git.menus.drop").into_owned(),
				danger: true,
				op:     Op::StashDropMany(targets.clone()),
			});
		})
		.danger(),
	);
	open_at(app, x, y, items);
}

/// Graph ref visibility & pin options menu (anchored below `anchor`).
pub fn visibility(app: &mut Tern, origin: &Origin, anchor: NodeId) {
	let items = visibility_items(app, origin, None);
	toggle_below(app, anchor, items);
}

/// Right-click menu for a Refs section header (`Branches`, `Remotes`, `Tags`):
/// toggle hiding that ref category, Smart Branches, or reset.
pub fn ref_section(app: &mut Tern, origin: &Origin, kind: super::refs::Kind, x: f32, y: f32) {
	let items = visibility_items(app, origin, Some(kind));
	open_at(app, x, y, items);
}

/// Menu items for ref visibility controls (all categories, or focused on
/// `section` when opened from a Refs section header).
fn visibility_items(
	app: &Tern,
	origin: &Origin,
	section: Option<super::refs::Kind>,
) -> Vec<MenuItem> {
	use super::refs::Kind;

	let vis = app
		.session
		.settings
		.git
		.visibility(&super::repo_settings_key(app, &origin.root));
	let mut items = Vec::new();
	let smart_label = if vis.smart_branches {
		tr!("git.menus.disable_smart_branches")
	} else {
		tr!("git.menus.enable_smart_branches")
	};
	let o = origin.clone();
	items.push(item(&smart_label, Icon::Sparkle, move |app| {
		super::edit_visibility(app, &o, |v| v.toggle_smart_branches());
	}));
	items.push(MenuItem::separator());

	let show_kind = |k: Kind| section.is_none() || section == Some(k);
	if show_kind(Kind::Branches) {
		let (label, icon) = if vis.exclude_heads {
			(tr!("git.menus.show_local_branches"), Icon::Eye)
		} else {
			(tr!("git.menus.hide_local_branches"), Icon::EyeOff)
		};
		let o = origin.clone();
		items.push(item(&label, icon, move |app| {
			super::edit_visibility(app, &o, |v| v.exclude_heads = !v.exclude_heads);
		}));
	}
	if show_kind(Kind::Remotes) {
		let (label, icon) = if vis.exclude_remotes {
			(tr!("git.menus.show_remote_branches"), Icon::Eye)
		} else {
			(tr!("git.menus.hide_remote_branches"), Icon::EyeOff)
		};
		let o = origin.clone();
		items.push(item(&label, icon, move |app| {
			super::edit_visibility(app, &o, |v| v.exclude_remotes = !v.exclude_remotes);
		}));
	}
	if show_kind(Kind::Tags) {
		let (label, icon) = if vis.exclude_tags {
			(tr!("git.menus.show_tags"), Icon::Eye)
		} else {
			(tr!("git.menus.hide_tags"), Icon::EyeOff)
		};
		let o = origin.clone();
		items.push(item(&label, icon, move |app| {
			super::edit_visibility(app, &o, |v| v.exclude_tags = !v.exclude_tags);
		}));
	}
	if vis.is_filtered() {
		items.push(MenuItem::separator());
		let o = origin.clone();
		if vis.is_soloing() {
			items.push(item(&tr!("git.menus.unsolo_all"), Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| v.clear_solo());
			}));
		} else {
			items.push(item(&tr!("git.menus.show_all_refs"), Icon::Eye, move |app| {
				super::edit_visibility(app, &o, |v| v.reset_filters());
			}));
		}
	}
	if let Some(pin_name) = vis.pinned_display_name() {
		items.push(MenuItem::separator());
		let o = origin.clone();
		items.push(item(
			&tr!("git.menus.jump_to_pinned_value", value = pin_name),
			Icon::Pin,
			move |app| super::jump_pinned(app, &o),
		));
		let o = origin.clone();
		items.push(item(&tr!("git.menus.unpin_from_left"), Icon::X, move |app| {
			super::edit_visibility(app, &o, |v| v.unpin());
		}));
	}
	items
}

// ------------------------------------------------------------------- files

/// Which list a file row belongs to (the menu differs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileScope {
	/// Unstaged working-tree changes.
	Unstaged,
	/// Staged changes.
	Staged,
	/// A committed file (in a commit or range).
	Committed,
}

/// The file menu for `path`: the working tree's stage (or unstage), stash
/// and ignore; its history, blame, editing and the apps here; its path; then
/// discard and delete; then the plugins' items.
pub fn file(app: &mut Tern, origin: &Origin, path: &str, scope: FileScope, x: f32, y: f32) {
	file_in_scope(app, origin, path, scope, None, x, y);
}

/// Like [`file`], carrying the list's explicit [`Scope`] (when opened from a
/// commit, range, review, or working-tree file list) so Blame, Save file as
/// patch, and Open in external diff target the exact revision.
pub fn file_in_scope(
	app: &mut Tern,
	origin: &Origin,
	path: &str,
	scope: FileScope,
	diff_scope: Option<Scope>,
	x: f32,
	y: f32,
) {
	let p = path.to_owned();
	let wip = scope != FileScope::Committed;
	let mut items = Vec::new();
	if let Some(review_block) = origin.block.filter(|&id| super::review::is(app, id)) {
		let is_reviewed = super::review::showing(app, review_block)
			.is_some_and(|s| s.viewed.iter().any(|v| v == path));
		let (label, icon) = if is_reviewed {
			(tr!("git.menus.mark_unreviewed"), Icon::CircleDashed)
		} else {
			(tr!("git.menus.mark_reviewed"), Icon::Check)
		};
		let p_rev = p.clone();
		items.push(item(&label, icon, move |app| {
			super::review::toggle_read(app, review_block, std::slice::from_ref(&p_rev));
		}));
		items.push(MenuItem::separator());
	}
	let is_conflicted = scope == FileScope::Unstaged
		&& app
			.session
			.repos
			.get(&origin.root)
			.is_some_and(|r| r.is_conflicted(path));
	let in_conflict_op = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(|r| r.snap.operation.is_some());
	if is_conflicted {
		let (current_ref, incoming_ref) = app
			.session
			.repos
			.get(&origin.root)
			.map_or_default(|r| conflict_side_labels(&r.snap));
		let take_current_label = match current_ref {
			Some(name) => tr!("git.merge.take_current_ref", name = &name),
			None => tr!("git.merge.take_current").into_owned(),
		};
		let take_incoming_label = match incoming_ref {
			Some(name) => tr!("git.merge.take_incoming_ref", name = &name),
			None => tr!("git.merge.take_incoming").into_owned(),
		};
		let phone = crate::view::phone::on(app);
		if !phone {
			items.push(item(&tr!("git.merge.open_resolver"), Icon::Merge, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| {
					if guard_unsaved(app, &o, AfterUnsaved::OpenConflict { path: p.clone() }) {
						return;
					}
					reveal(app, &o);
					app.session
						.repos
						.with(&o.root, |repo, _| repo.open_conflict(&p));
					app.render();
				}
			}));
		}
		items.push(item(&take_current_label, Icon::Check, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| {
				super::dialog::open(app, &o, Form::TakeSide {
					paths: vec![p.clone()],
					side:  ConflictSide::Ours,
				});
			}
		}));
		items.push(item(&take_incoming_label, Icon::Check, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| {
				super::dialog::open(app, &o, Form::TakeSide {
					paths: vec![p.clone()],
					side:  ConflictSide::Theirs,
				});
			}
		}));
		items.push(item(&tr!("git.merge.mark_resolved"), Icon::Plus, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| run(app, &o, Op::Stage(vec![p.clone()]))
		}));
		if cfg!(desktop) && !phone && here(origin) {
			items.push(item(&tr!("git.merge.external_merge_tool"), Icon::Open, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| open_external_merge_tool(app, &o, &p)
			}));
		}
		items.push(MenuItem::separator());
	}
	let resolved_scope = diff_scope.or_else(|| match scope {
		FileScope::Unstaged => Some(Scope::Unstaged),
		FileScope::Staged => Some(Scope::Staged),
		FileScope::Committed => app
			.session
			.repos
			.get(&origin.root)
			.and_then(|r| r.sel.commit().map(|c| Scope::Commit(c.to_owned()))),
	});
	match scope {
		FileScope::Unstaged if !is_conflicted => {
			items.push(item(&tr!("git.menus.stage"), Icon::Plus, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| run(app, &o, Op::Stage(vec![p.clone()]))
			}));
		},
		FileScope::Unstaged => {},
		FileScope::Staged => {
			items.push(item(&tr!("git.menus.unstage"), Icon::Minus, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| run(app, &o, Op::Unstage(vec![p.clone()]))
			}));
			if in_conflict_op {
				items.push(item(&tr!("git.menus.mark_as_conflicted"), Icon::Warn, {
					let (o, p) = (origin.clone(), p.clone());
					move |app| confirm_mark_conflicted(app, &o, vec![p.clone()])
				}));
			}
		},
		FileScope::Committed => {
			if let Some(Scope::Commit(commit_oid)) = &resolved_scope {
				let is_stash = app
					.session
					.repos
					.get(&origin.root)
					.is_some_and(|r| r.snap.stashes.iter().any(|s| s.target == *commit_oid));
				let (label, icon) = if is_stash {
					(tr!("git.menus.cherry_pick_file_from_stash"), Icon::Cherry)
				} else {
					(tr!("git.menus.restore_file_from_commit"), Icon::Revert)
				};
				let (o, commit, p) = (origin.clone(), commit_oid.clone(), p.clone());
				items.push(item(&label, icon, move |app| {
					restore_files(app, &o, &commit, vec![p.clone()]);
				}));
			}
		},
	}
	if wip {
		if !is_conflicted {
			items.push(item(&tr!("git.menus.stash"), Icon::Stash, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| run(app, &o, Op::StashFile(p.clone()))
			}));
		}
		items.extend(ignore_item(app, origin, &p));
	}
	if let Some(patch_scope) = resolved_scope.clone() {
		items.push(item(&tr!("git.menus.save_file_as_patch"), Icon::Download, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| {
				super::dialog::open(app, &o, Form::SaveChanges {
					scope: patch_scope.clone(),
					path:  p.clone(),
				});
			}
		}));
	}
	if wip || resolved_scope.is_some() {
		items.push(MenuItem::separator());
	}
	items.push(item(&tr!("git.menus.history"), Icon::History, {
		let (o, p) = (origin.clone(), p.clone());
		move |app| {
			let request = DiffRequest {
				path:       p.clone(),
				old_path:   None,
				scope:      Scope::Unstaged,
				whitespace: Default::default(),
			};
			if guard_unsaved(app, &o, AfterUnsaved::OpenFile {
				request: request.clone(),
				mode:    OpenMode::History,
			}) {
				return;
			}
			reveal(app, &o);
			app.session
				.repos
				.with(&o.root, |repo, _| repo.open_file(request, OpenMode::History));
			app.render();
		}
	}));
	let is_new_or_untracked = match scope {
		FileScope::Unstaged => app.session.repos.get(&origin.root).is_some_and(|r| {
			r.snap.working.files.iter().any(|f| {
				f.path == path
					&& (matches!(f.unstaged, Some(Change::Untracked | Change::Added))
						|| f.staged == Some(Change::Added))
			})
		}),
		FileScope::Staged => app.session.repos.get(&origin.root).is_some_and(|r| {
			r.snap
				.working
				.files
				.iter()
				.any(|f| f.path == path && f.staged == Some(Change::Added))
		}),
		FileScope::Committed => false,
	};
	if !is_new_or_untracked && !crate::view::phone::on(app) {
		items.push(item(&tr!("git.menus.blame"), Icon::Commit, {
			let (o, p, blame_scope) =
				(origin.clone(), p.clone(), resolved_scope.clone().unwrap_or(Scope::Unstaged));
			move |app| {
				app.session.settings.git.diff_blame = true;
				app.session.save_settings();
				let request = DiffRequest {
					path:       p.clone(),
					old_path:   None,
					scope:      blame_scope.clone(),
					whitespace: Default::default(),
				};
				if guard_unsaved(app, &o, AfterUnsaved::OpenFile {
					request: request.clone(),
					mode:    OpenMode::File,
				}) {
					return;
				}
				reveal(app, &o);
				app.session.repos.with(&o.root, |repo, _| {
					repo.open_file(request, OpenMode::File);
					repo.load_blame();
				});
				app.render();
			}
		}));
	}
	if wip && super::editor::can_edit(app, origin, &p) {
		let (o, p) = (origin.clone(), p.clone());
		items.push(
			MenuItem::new(tr!("git.menus.edit"))
				.lead(Icon::Pen)
				.on_click(move |doc| {
					let (o, p) = (o.clone(), p.clone());
					crate::view::defer(doc, move |app| super::editor::start(app, &o, &p));
				}),
		);
	}
	#[cfg(desktop)]
	if here(origin) {
		items.push(item(&tr!("git.menus.open_in_external_diff"), Icon::Diff, {
			let (o, p, diff_scope) = (origin.clone(), p.clone(), resolved_scope);
			move |app| external_diff_in(app, &o, &p, diff_scope.clone())
		}));
	}
	if here(origin) {
		this_machine_items(app, origin, &p, &mut items);
	}
	items.push(item(&tr!("git.menus.copy_path"), Icon::Copy, {
		// The path on its host (a remote host's is copied as text all the same).
		let abs = stencil_files::proto::join(&origin.root.root, p.as_bytes())
			.display()
			.to_string();
		move |app| copy(app, &abs)
	}));
	if wip {
		items.push(MenuItem::separator());
	}
	if scope == FileScope::Unstaged && !is_conflicted {
		items.push(
			item(&tr!("git.menus.discard_changes"), Icon::Revert, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.menus.discard_changes_to_value",
							value = super::fmt::split_path(&p).1
						),
						body:   tr!("git.menus.the_file_returns_to_its_staged").into_owned(),
						action: tr!("git.menus.discard").into_owned(),
						danger: true,
						op:     Op::Discard(vec![p.clone()]),
					});
				}
			})
			.danger(),
		);
	}
	if scope == FileScope::Staged {
		items.push(
			item(&tr!("git.menus.unstage_and_discard"), Icon::Revert, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!(
							"git.menus.unstage_and_discard_title",
							value = super::fmt::split_path(&p).1
						),
						body:   tr!("git.menus.unstage_and_discard_body").into_owned(),
						action: tr!("git.menus.discard").into_owned(),
						danger: true,
						op:     Op::UnstageAndDiscard(vec![p.clone()]),
					});
				}
			})
			.danger(),
		);
	}
	if wip {
		let o = origin.clone();
		items.push(
			item(&tr!("git.menus.delete_ellipsis"), Icon::Trash, move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.menus.delete_value", value = super::fmt::split_path(&p).1),
					body:   tr!("git.menus.the_file_is_removed_from_disk").into_owned(),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op:     Op::DeleteFile(p.clone()),
				});
			})
			.danger(),
		);
	}
	plugin_items(app, GitSpot::File, &mut items, || GitInput {
		path: Some(path.to_owned()),
		..origin.plugin_input(app)
	});
	open_at(app, x, y, items);
}

/// Restores `paths` from `commit`, asking first when that writes over
/// uncommitted changes.
fn restore_files(app: &mut Tern, origin: &Origin, commit: &str, paths: Vec<String>) {
	let edited: Vec<String> = app.session.repos.get(&origin.root).map_or_default(|r| {
		r.snap
			.working
			.files
			.iter()
			.filter(|f| paths.contains(&f.path))
			.map(|f| f.path.clone())
			.collect()
	});
	let op = Op::RestoreFilesFromCommit { commit: commit.to_owned(), paths };
	if edited.is_empty() {
		run(app, origin, op);
		return;
	}
	super::dialog::open(app, origin, Form::Confirm {
		title: tr!("git.menus.replace_changes_title", value = names_line(&edited)),
		body: tr!("git.menus.replace_changes_body", commit = stencil_git::model::short(commit)),
		action: tr!("git.menus.replace").into_owned(),
		danger: true,
		op,
	});
}

/// Asks before the conflict in `paths` takes the place of its resolution.
fn confirm_mark_conflicted(app: &mut Tern, origin: &Origin, paths: Vec<String>) {
	super::dialog::open(app, origin, Form::Confirm {
		title:  tr!("git.menus.mark_conflicted_title", value = names_line(&paths)),
		body:   tr!("git.menus.mark_conflicted_body").into_owned(),
		action: tr!("git.menus.mark_as_conflicted").into_owned(),
		danger: true,
		op:     Op::MarkConflicted(paths),
	});
}

/// Adds the plugins' items at `spot` to a menu about `input`, after Tern's
/// own.
fn plugin_items(
	app: &Tern,
	spot: GitSpot,
	items: &mut Vec<MenuItem>,
	input: impl FnOnce() -> GitInput,
) {
	let entries = app.plugins.git_entries(spot);
	if entries.is_empty() {
		return;
	}
	let input = Rc::new(input());
	items.push(MenuItem::separator());
	items.extend(entries.iter().map(|b| {
		let icon = tern_surface::icons::named(&b.icon).unwrap_or(Icon::Puzzle);
		let (plugin, id, input) = (b.plugin.clone(), b.id.clone(), Rc::clone(&input));
		item(&b.title, icon, move |app| {
			plugins::git_entry(app, spot, &plugin, &id, &input);
		})
	}));
}

/// Computes the `.gitignore` choices for repository-relative `p` as
/// `(submenu_label, single_label, pattern)` tuples: the file itself while
/// untracked, all files of its extension, and all files in its folder when in
/// a subdirectory.
fn ignore_choices(untracked: bool, p: &str) -> Vec<(String, String, String)> {
	let mut out = Vec::new();
	if untracked {
		out.push((
			super::fmt::split_path(p).1.to_owned(),
			tr!("git.menus.ignore").into_owned(),
			p.to_owned(),
		));
	}
	if let Some(ext) = Path::new(p).extension().and_then(|e| e.to_str()) {
		out.push((
			tr!("git.menus.ignore_ext_files", ext = ext),
			tr!("git.menus.ignore_all_ext_files", ext = ext),
			format!("*.{ext}"),
		));
	}
	if let Some(dir) = p.rsplit_once('/').map(|(d, _)| d).filter(|d| !d.is_empty()) {
		out.push((
			tr!("git.menus.ignore_all_files_in_folder").into_owned(),
			tr!("git.menus.ignore_all_files_in_folder_single", dir = dir),
			format!("{dir}/*"),
		));
	}
	out
}

/// The file menu's Ignore for `p`: the file itself while untracked (a
/// tracked file stays tracked whatever `.gitignore` says), every file of its
/// extension, and all files in its parent folder when inside a subdirectory;
/// a submenu when two or more apply.
fn ignore_item(app: &Tern, origin: &Origin, p: &str) -> Option<MenuItem> {
	let untracked = app.session.repos.get(&origin.root).is_some_and(|r| {
		r.snap
			.working
			.files
			.iter()
			.any(|f| f.path == p && f.unstaged == Some(Change::Untracked))
	});
	let choices = ignore_choices(untracked, p);
	let make = |label: &str, pattern: String, show_sub: bool| {
		let o = origin.clone();
		let sub_text = pattern.clone();
		let entry = item(label, Icon::Eye, move |app| run(app, &o, Op::Ignore(pattern.clone())));
		if show_sub { entry.sub(sub_text) } else { entry }
	};
	match choices.as_slice() {
		[] => None,
		[(_, single_label, pattern)] => Some(make(single_label, pattern.clone(), false)),
		many => Some(
			MenuItem::submenu(
				tr!("git.menus.ignore"),
				many
					.iter()
					.map(|(sub_label, _, pattern)| {
						make(sub_label, pattern.clone(), pattern.ends_with("/*"))
					})
					.collect(),
			)
			.lead(Icon::Eye),
		),
	}
}

/// The menu for files `paths` picked together in a list of `scope`'s
/// changes: review toggle, resolve/stage/unstage, stash, ignore, copy paths,
/// discard, and delete.
pub fn files(
	app: &mut Tern,
	origin: &Origin,
	paths: Vec<String>,
	scope: FileScope,
	x: f32,
	y: f32,
) {
	let count = paths.len();
	let wip = scope != FileScope::Committed;
	let mut items = Vec::new();
	if let Some(review_block) = origin.block.filter(|&id| super::review::is(app, id)) {
		let all_reviewed = super::review::showing(app, review_block)
			.is_some_and(|s| paths.iter().all(|p| s.viewed.iter().any(|v| v == p)));
		let (label, icon) = if all_reviewed {
			(tr!("git.menus.mark_count_unreviewed", count = count), Icon::CircleDashed)
		} else {
			(tr!("git.menus.mark_count_reviewed", count = count), Icon::Check)
		};
		let p_rev = paths.clone();
		items.push(item(&label, icon, move |app| {
			super::review::toggle_read(app, review_block, &p_rev);
		}));
		items.push(MenuItem::separator());
	}
	let in_conflict_op = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(|r| r.snap.operation.is_some());
	let mut all_conflicted = false;
	match scope {
		FileScope::Unstaged => {
			let conflicted: Vec<String> = app.session.repos.get(&origin.root).map_or_default(|r| {
				paths
					.iter()
					.filter(|p| r.is_conflicted(p))
					.cloned()
					.collect()
			});
			all_conflicted = !conflicted.is_empty() && conflicted.len() == paths.len();
			if !conflicted.is_empty() {
				let n = conflicted.len();
				items.push(item(&tr!("git.menus.take_current_count", count = n), Icon::Check, {
					let (o, paths) = (origin.clone(), conflicted.clone());
					move |app| {
						super::dialog::open(app, &o, Form::TakeSide {
							paths: paths.clone(),
							side:  ConflictSide::Ours,
						});
					}
				}));
				items.push(item(&tr!("git.menus.take_incoming_count", count = n), Icon::Check, {
					let (o, paths) = (origin.clone(), conflicted.clone());
					move |app| {
						super::dialog::open(app, &o, Form::TakeSide {
							paths: paths.clone(),
							side:  ConflictSide::Theirs,
						});
					}
				}));
				items.push(item(&tr!("git.menus.mark_count_resolved", count = n), Icon::Check, {
					let o = origin.clone();
					move |app| run(app, &o, Op::Stage(conflicted.clone()))
				}));
			}
			if !all_conflicted {
				items.push(item(&tr!("git.menus.stage_count_files", count = count), Icon::Plus, {
					let (o, p) = (origin.clone(), paths.clone());
					move |app| run(app, &o, Op::Stage(p.clone()))
				}));
			}
		},
		FileScope::Staged => {
			items.push(item(&tr!("git.menus.unstage_count_files", count = count), Icon::Minus, {
				let (o, p) = (origin.clone(), paths.clone());
				move |app| run(app, &o, Op::Unstage(p.clone()))
			}));
			if in_conflict_op {
				items.push(item(&tr!("git.menus.mark_count_conflicted", count = count), Icon::Warn, {
					let (o, p) = (origin.clone(), paths.clone());
					move |app| confirm_mark_conflicted(app, &o, p.clone())
				}));
			}
		},
		FileScope::Committed => {
			if let Some((commit_oid, is_stash)) = app.session.repos.get(&origin.root).and_then(|r| {
				let oid = r.sel.commit()?.to_owned();
				let is_stash = r.snap.stashes.iter().any(|s| s.target == oid);
				Some((oid, is_stash))
			}) {
				let (label, icon) = if is_stash {
					(tr!("git.menus.cherry_pick_count_files_from_stash", count = count), Icon::Cherry)
				} else {
					(tr!("git.menus.restore_count_files_from_commit", count = count), Icon::Revert)
				};
				let (o, p) = (origin.clone(), paths.clone());
				items.push(item(&label, icon, move |app| {
					restore_files(app, &o, &commit_oid, p.clone());
				}));
				items.push(MenuItem::separator());
			}
		},
	}
	if wip && !all_conflicted {
		items.push(item(&tr!("git.menus.stash_count_files", count = count), Icon::Stash, {
			let (o, p) = (origin.clone(), paths.clone());
			move |app| run(app, &o, Op::StashFiles { paths: p.clone(), message: None })
		}));
	}
	if scope == FileScope::Unstaged {
		let untracked: Vec<String> = app.session.repos.get(&origin.root).map_or_default(|r| {
			paths
				.iter()
				.filter(|p| {
					r.snap
						.working
						.files
						.iter()
						.any(|f| &f.path == *p && f.unstaged == Some(Change::Untracked))
				})
				.cloned()
				.collect()
		});
		if !untracked.is_empty() {
			let ignore_count = untracked.len();
			items.push(item(&tr!("git.menus.ignore_count_files", count = ignore_count), Icon::Eye, {
				let o = origin.clone();
				move |app| run(app, &o, Op::IgnoreMany(untracked.clone()))
			}));
		}
	}
	// The paths on their host, a line each.
	let abs = paths
		.iter()
		.map(|p| {
			stencil_files::proto::join(&origin.root.root, p.as_bytes())
				.display()
				.to_string()
		})
		.collect::<Vec<_>>()
		.join("\n");
	items.push(item(&tr!("git.menus.copy_paths"), Icon::Copy, move |app| copy(app, &abs)));
	if wip {
		items.push(MenuItem::separator());
		if scope == FileScope::Unstaged && !all_conflicted {
			let (o, p) = (origin.clone(), paths.clone());
			items.push(
				item(&tr!("git.menus.discard_changes"), Icon::Revert, move |app| {
					super::changes::confirm_discard(app, &o, &p);
				})
				.danger(),
			);
		}
		if scope == FileScope::Staged {
			let (o, p) = (origin.clone(), paths.clone());
			items.push(
				item(
					&tr!("git.menus.unstage_and_discard_count", count = count),
					Icon::Revert,
					move |app| {
						super::dialog::open(app, &o, Form::Confirm {
							title:  tr!("git.menus.unstage_and_discard_count_title", count = count),
							body:   tr!("git.menus.unstage_and_discard_count_body", count = count),
							action: tr!("git.menus.discard").into_owned(),
							danger: true,
							op:     Op::UnstageAndDiscard(p.clone()),
						});
					},
				)
				.danger(),
			);
		}
		let o = origin.clone();
		items.push(
			item(&tr!("git.menus.delete_count_files", count = count), Icon::Trash, move |app| {
				super::dialog::open(app, &o, Form::Confirm {
					title:  tr!("git.menus.delete_count_files_title", count = count),
					body:   tr!("git.menus.delete_count_files_body", count = count),
					action: tr!("git.menus.delete").into_owned(),
					danger: true,
					op:     Op::DeleteFiles(paths.clone()),
				});
			})
			.danger(),
		);
	}
	open_at(app, x, y, items);
}

/// The folder menu for `path` in a list of `scope`'s changes, `files` the
/// list's files under it: the working tree's stage, stash and ignore for
/// them all, a patch of the changes there; the folder's terminal, editor,
/// file manager, new file and path; then discard.
pub fn folder(
	app: &mut Tern,
	origin: &Origin,
	path: &str,
	files: Vec<String>,
	scope: Option<Scope>,
	x: f32,
	y: f32,
) {
	let p = path.to_owned();
	let wip = matches!(&scope, Some(Scope::Unstaged | Scope::Staged));
	let mut items = Vec::new();
	let mut discard = None;
	match &scope {
		Some(Scope::Unstaged) => {
			let conflicted: Vec<String> = app.session.repos.get(&origin.root).map_or_default(|r| {
				files
					.iter()
					.filter(|f| r.is_conflicted(f))
					.cloned()
					.collect()
			});
			if !conflicted.is_empty() {
				items.push(item(&tr!("git.menus.mark_conflicted_files_resolved"), Icon::Check, {
					let o = origin.clone();
					move |app| run(app, &o, Op::Stage(conflicted.clone()))
				}));
			}
			items.push(item(&tr!("git.menus.stage"), Icon::Plus, {
				let (o, files) = (origin.clone(), files.clone());
				move |app| run(app, &o, Op::Stage(files.clone()))
			}));
			let o = origin.clone();
			discard = Some(
				item(&tr!("git.menus.discard_changes"), Icon::Revert, move |app| {
					super::changes::confirm_discard(app, &o, &files);
				})
				.danger(),
			);
		},
		Some(Scope::Staged) => {
			items.push(item(&tr!("git.menus.unstage"), Icon::Minus, {
				let (o, files) = (origin.clone(), files.clone());
				move |app| run(app, &o, Op::Unstage(files.clone()))
			}));
			let (o, discard_files, folder_label) = (origin.clone(), files, p.clone());
			discard = Some(
				item(&tr!("git.menus.unstage_and_discard_all"), Icon::Revert, move |app| {
					super::dialog::open(app, &o, Form::Confirm {
						title:  tr!("git.menus.unstage_and_discard_folder_title", path = &folder_label),
						body:   tr!("git.menus.unstage_and_discard_body").into_owned(),
						action: tr!("git.menus.discard").into_owned(),
						danger: true,
						op:     Op::UnstageAndDiscard(discard_files.clone()),
					});
				})
				.danger(),
			);
		},
		Some(Scope::Commit(commit_oid)) => {
			if !files.is_empty() {
				let is_stash = app
					.session
					.repos
					.get(&origin.root)
					.is_some_and(|r| r.snap.stashes.iter().any(|s| s.target == *commit_oid));
				let (label, icon) = if is_stash {
					(tr!("git.menus.cherry_pick_folder_from_stash"), Icon::Cherry)
				} else {
					(tr!("git.menus.restore_folder_from_commit"), Icon::Revert)
				};
				let (o, commit, paths) = (origin.clone(), commit_oid.clone(), files);
				items.push(item(&label, icon, move |app| {
					restore_files(app, &o, &commit, paths.clone());
				}));
			}
		},
		Some(Scope::Range { .. } | Scope::Compare { .. }) | None => {},
	}
	if wip {
		items.push(item(&tr!("git.menus.stash"), Icon::Stash, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| run(app, &o, Op::StashFile(p.clone()))
		}));
		items.push(item(&tr!("git.menus.ignore"), Icon::Eye, {
			// Anchored: `/a/` ignores the root's `a`, not every `a` below it.
			let (o, pattern) = (origin.clone(), format!("/{p}/"));
			move |app| run(app, &o, Op::Ignore(pattern.clone()))
		}));
	}
	if let Some(scope) = scope {
		items.push(item(&tr!("git.menus.save_as_patch"), Icon::Download, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| {
				let form = Form::SaveChanges { scope: scope.clone(), path: p.clone() };
				super::dialog::open(app, &o, form);
			}
		}));
		items.push(MenuItem::separator());
	}
	if wip {
		items.push(item(&tr!("git.menus.open_terminal_here"), Icon::Terminal, {
			let (o, p) = (origin.clone(), p.clone());
			move |app| external_terminal(app, &o, Some(&p))
		}));
		if here(origin) {
			items.extend(editor_item(app, origin, &p));
			items.push(item(
				&stencil_platform::in_file_manager_label(&tr!("git.menus.open")),
				Icon::Folder,
				{
					let (o, p) = (origin.clone(), p.clone());
					move |app| open_default(app, &o, &p)
				},
			));
			items.push(item(&tr!("git.menus.new_file"), Icon::FilePlus, {
				let (o, p) = (origin.clone(), p.clone());
				move |app| new_file_in(app, &o, &p)
			}));
		}
	}
	items.push(item(&tr!("git.menus.copy_path"), Icon::Copy, {
		let abs = stencil_files::proto::join(&origin.root.root, p.as_bytes())
			.display()
			.to_string();
		move |app| copy(app, &abs)
	}));
	if let Some(discard) = discard {
		items.extend([MenuItem::separator(), discard]);
	}
	open_at(app, x, y, items);
}

/// Opens the palette on folder `dir` of `origin`'s repository, on this
/// machine ([`here`]), for the name of a new file there: the file it opens
/// is written on its first save.
fn new_file_in(app: &mut Tern, origin: &Origin, dir: &str) {
	let query = format!("{}/", absolute(origin, Some(dir)).display());
	crate::view::palette::open(app);
	crate::view::palette::set_query(app, &query);
}

/// "Open in" the external editor for `p` of `origin`'s repository, when
/// one is set (desktop).
fn editor_item(app: &Tern, origin: &Origin, p: &str) -> Option<MenuItem> {
	#[cfg(desktop)]
	{
		let editor = app.session.settings.git.external_editor.trim();
		if !editor.is_empty() {
			let label = editor.split_whitespace().next().unwrap_or("editor");
			let (o, p) = (origin.clone(), p.to_owned());
			return Some(
				MenuItem::new(tr!("git.menus.open_in_label", label = label))
					.lead(Icon::Code)
					.on_click(move |doc| {
						let (o, p) = (o.clone(), p.clone());
						crate::view::defer(doc, move |app| external_editor(app, &o, Some(&p)));
					}),
			);
		}
	}
	#[cfg(not(desktop))]
	let _ = (app, origin, p);
	None
}

/// The file menu's items for apps on this machine: the external editor,
/// the default app and the file manager.
fn this_machine_items(app: &Tern, origin: &Origin, p: &str, items: &mut Vec<MenuItem>) {
	items.extend(editor_item(app, origin, p));
	items.push(item(&tr!("git.menus.open_with_default_app"), Icon::Open, {
		let (o, p) = (origin.clone(), p.to_owned());
		move |app| open_default(app, &o, &p)
	}));
	items.push(item(
		&stencil_platform::in_file_manager_label(&tr!("git.menus.show")),
		Icon::Folder,
		{
			let (o, p) = (origin.clone(), p.to_owned());
			move |app| reveal_file(app, &o, &p)
		},
	));
}

// -------------------------------------------------------------------- drop

/// A dragged or targeted ref.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefTarget {
	/// Branch (local short or `remote/name`), tag name, remote name (when
	/// `remote_header`), or commit OID (when `detached`).
	pub name:          String,
	/// A tag.
	pub tag:           bool,
	/// Coalesced remote branches sharing this pill (e.g. `["origin/main"]`).
	pub remotes:       Vec<String>,
	/// True when targeting a remote header row (e.g. `origin`) in Refs.
	pub remote_header: bool,
	/// True when targeting a Detached HEAD chip or row (`name` holds its OID).
	pub detached:      bool,
}

impl RefTarget {
	/// A local or remote branch ref (with optional coalesced remotes).
	pub fn branch(name: impl Into<String>) -> Self {
		Self {
			name:          name.into(),
			tag:           false,
			remotes:       Vec::new(),
			remote_header: false,
			detached:      false,
		}
	}

	/// A local branch coalesced with one or more remote branches.
	pub fn coalesced(name: impl Into<String>, remotes: Vec<String>) -> Self {
		Self { name: name.into(), tag: false, remotes, remote_header: false, detached: false }
	}

	/// A tag ref.
	pub fn tag(name: impl Into<String>) -> Self {
		Self {
			name:          name.into(),
			tag:           true,
			remotes:       Vec::new(),
			remote_header: false,
			detached:      false,
		}
	}

	/// A remote header row (`origin`, `upstream`, …) in the Refs panel.
	pub fn remote_header(remote: impl Into<String>) -> Self {
		Self {
			name:          remote.into(),
			tag:           false,
			remotes:       Vec::new(),
			remote_header: true,
			detached:      false,
		}
	}

	/// A Detached HEAD chip or row pointing at commit `oid`.
	pub fn detached(oid: impl Into<String>) -> Self {
		Self {
			name:          oid.into(),
			tag:           false,
			remotes:       Vec::new(),
			remote_header: false,
			detached:      true,
		}
	}
}

/// Resolves one entry in [`RefTarget::remotes`] into `(remote, remote_branch,
/// full_display)`. Accepts both explicit `"remote/branch"` strings and bare
/// remote names (paired with `target_branch`).
fn resolve_coalesced_remote(
	snap: &Snapshot,
	target_branch: &str,
	entry: &str,
) -> Option<(String, String, String)> {
	if let Some(b) = snap
		.branches
		.iter()
		.find(|b| b.remote.is_some() && b.name == entry)
	{
		let remote = b.remote.clone()?;
		let branch = b.short().to_owned();
		return Some((remote, branch, b.name.clone()));
	}
	if let Some((remote, branch)) = split_upstream(snap, entry) {
		return Some((remote, branch, entry.to_owned()));
	}
	if snap.remotes.iter().any(|r| r.name == entry) && !target_branch.is_empty() {
		return Some((
			entry.to_owned(),
			target_branch.to_owned(),
			format!("{entry}/{target_branch}"),
		));
	}
	None
}

/// Collects deduplicated `(remote, remote_branch, full_display)` targets for a
/// branch or coalesced pill drop target.
fn collect_target_remotes(snap: &Snapshot, target: &RefTarget) -> Vec<(String, String, String)> {
	if target.tag || target.remote_header || target.detached {
		return Vec::new();
	}
	let mut out: Vec<(String, String, String)> = Vec::new();
	let mut push_unique = |item: (String, String, String)| {
		if !out.iter().any(|(r, b, _)| *r == item.0 && *b == item.1) {
			out.push(item);
		}
	};
	let own_remote = snap
		.branches
		.iter()
		.find(|b| b.remote.is_some() && b.name == target.name)
		.and_then(|b| Some((b.remote.clone()?, b.short().to_owned(), b.name.clone())));
	let short_branch = own_remote
		.as_ref()
		.map_or_else(|| target.name.clone(), |(_, b, _)| b.clone());
	if let Some(own) = own_remote {
		push_unique(own);
	}
	for entry in &target.remotes {
		if let Some(resolved) = resolve_coalesced_remote(snap, &short_branch, entry) {
			push_unique(resolved);
		}
	}
	out
}

/// Opens the context menu for dropping ref `source` onto ref `target`.
///
/// Offers merge (into any local branch), rebase onto, interactive rebase,
/// fast-forward, push to remote / coalesced remotes / remote header, start PR,
/// and reset HEAD to target.
pub fn drop_ref(
	app: &mut Tern,
	origin: &Origin,
	source: &RefTarget,
	target: &RefTarget,
	x: f32,
	y: f32,
) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let snap = Rc::clone(&repo.snap);
	let head = match &snap.head {
		Head::Branch { name, .. } => Some(name.clone()),
		Head::Detached { .. } => None,
	};
	let local = |r: &RefTarget| {
		!r.tag
			&& !r.remote_header
			&& !r.detached
			&& snap
				.branches
				.iter()
				.any(|b| b.remote.is_none() && b.name == r.name)
	};
	let source_local = local(source);
	let s = source.name.clone();
	let mut items = Vec::new();

	// Remote header drop target (`origin`, `upstream`, …): push local branch.
	if target.remote_header {
		let remote = target.name.clone();
		if source_local {
			let (o, local_name, rem) = (origin.clone(), s.clone(), remote.clone());
			items.push(
				MenuItem::new(tr!(
					"git.menus.push_s_to_t",
					s = stencil_i18n::Arg::display(&local_name),
					t = stencil_i18n::Arg::display(&rem)
				))
				.lead(Icon::Push)
				.on_click(move |doc| {
					let (o, local, remote) = (o.clone(), local_name.clone(), rem.clone());
					crate::view::defer(doc, move |app| {
						run(app, &o, Op::PushBranch {
							local: local.clone(),
							remote,
							remote_branch: local,
						});
					});
				}),
			);
			if let Some(page) = snap
				.remotes
				.iter()
				.find(|r| r.name == remote)
				.and_then(|r| remote_page(&r.url))
			{
				let pr_url = pr_web_url(&page, Some(&s), None);
				let (o, local_name, rem) = (origin.clone(), s, remote);
				items.push(
					MenuItem::new(tr!(
						"git.menus.push_s_and_start_pr",
						s = stencil_i18n::Arg::display(&local_name),
					))
					.lead(Icon::Push)
					.on_click(move |doc| {
						let (o, local, remote, url) =
							(o.clone(), local_name.clone(), rem.clone(), pr_url.clone());
						crate::view::defer(doc, move |app| {
							super::push_and_open_link(
								app,
								&o,
								Op::PushBranch { local: local.clone(), remote, remote_branch: local },
								url,
							);
						});
					}),
				);
			}
		}
		if items.is_empty() {
			app.session.repos.notes.push(
				Level::Info,
				tr!("git.menus.nothing_to_do"),
				format!("{} → {}", source.name, target.name),
			);
			app.render();
			return;
		}
		open_at(app, x, y, items);
		return;
	}

	// Detached HEAD drop target (`name` holds commit OID).
	if target.detached {
		let oid = target.name.clone();
		let short_oid = stencil_git::model::short(&oid).to_owned();
		if source_local {
			let (o, s_name, t_oid) = (origin.clone(), s.clone(), oid.clone());
			items.push(
				MenuItem::new(tr!(
					"git.menus.rebase_s_onto_t",
					s = stencil_i18n::Arg::display(&s_name),
					t = stencil_i18n::Arg::display(&short_oid)
				))
				.lead(Icon::Rebase)
				.on_click(move |doc| {
					let (o, source, target) = (o.clone(), s_name.clone(), t_oid.clone());
					crate::view::defer(doc, move |app| {
						run(app, &o, Op::RebaseOnto { source, target });
					});
				}),
			);
			if !crate::view::phone::on(app) {
				let (o, s_name, t_oid, t_label) =
					(origin.clone(), s.clone(), oid.clone(), short_oid.clone());
				items.push(
					MenuItem::new(tr!(
						"git.rebase.interactive_rebase_onto",
						branch = stencil_i18n::Arg::display(&s_name),
						target = stencil_i18n::Arg::display(&short_oid)
					))
					.lead(Icon::Rebase)
					.on_click(move |doc| {
						let (o, s_name, t_oid, t_label) =
							(o.clone(), s_name.clone(), t_oid.clone(), t_label.clone());
						crate::view::defer(doc, move |app| {
							super::rebase::start_interactive_branch(app, &o, &s_name, t_oid, t_label);
						});
					}),
				);
			}
			if head.as_deref() == Some(s.as_str()) {
				items.push(MenuItem::separator());
				items.push(reset_submenu(origin, &s, &oid, false));
			}
		}
		if items.is_empty() {
			app.session.repos.notes.push(
				Level::Info,
				tr!("git.menus.nothing_to_do"),
				format!("{} → {}", source.name, short_oid),
			);
			app.render();
			return;
		}
		open_at(app, x, y, items);
		return;
	}

	let target_local = local(target);
	let target_remotes = collect_target_remotes(&snap, target);
	let target_oid = if target.tag {
		snap
			.tags
			.iter()
			.find(|t| t.name == target.name)
			.map(|t| t.target.clone())
	} else {
		snap
			.branches
			.iter()
			.find(|b| b.name == target.name)
			.map(|b| b.target.clone())
	};
	let same_ref = !source.tag && !target.tag && source.name == target.name;
	let t = target.name.clone();
	let s_label = if source.detached {
		stencil_git::model::short(&source.name).to_owned()
	} else {
		s.clone()
	};

	if target_local && !same_ref {
		let (o, s, t) = (origin.clone(), s.clone(), t.clone());
		items.push(
			MenuItem::new(tr!(
				"git.menus.fast_forward_t_to_s",
				t = stencil_i18n::Arg::display(&t),
				s = stencil_i18n::Arg::display(&s_label)
			))
			.lead(Icon::FastForward)
			.on_click(move |doc| {
				let (o, s, t) = (o.clone(), s.clone(), t.clone());
				crate::view::defer(doc, move |app| {
					run(app, &o, Op::FastForwardTo { source: s, target: t });
				});
			}),
		);
		let is_target_head = head.as_deref() == Some(target.name.as_str());
		let (o, s, t) = (origin.clone(), source.name.clone(), target.name.clone());
		items.push(
			MenuItem::new(tr!(
				"git.menus.merge_s_into_t",
				s = stencil_i18n::Arg::display(&s_label),
				t = stencil_i18n::Arg::display(&t)
			))
			.lead(Icon::Merge)
			.on_click(move |doc| {
				let (o, s, t) = (o.clone(), s.clone(), t.clone());
				crate::view::defer(doc, move |app| {
					let op = if is_target_head {
						Op::Merge(s)
					} else {
						Op::MergeInto { source: s, target: t }
					};
					run(app, &o, op);
				});
			}),
		);
	}
	if source_local && !same_ref {
		let (o, s, t) = (origin.clone(), s.clone(), t);
		items.push(
			MenuItem::new(tr!(
				"git.menus.rebase_s_onto_t",
				s = stencil_i18n::Arg::display(&s),
				t = stencil_i18n::Arg::display(&t)
			))
			.lead(Icon::Rebase)
			.on_click(move |doc| {
				let (o, s, t) = (o.clone(), s.clone(), t.clone());
				crate::view::defer(doc, move |app| {
					run(app, &o, Op::RebaseOnto { source: s, target: t });
				});
			}),
		);
		if !crate::view::phone::on(app) {
			let (o, s, t) = (origin.clone(), source.name.clone(), target.name.clone());
			items.push(
				MenuItem::new(tr!(
					"git.rebase.interactive_rebase_onto",
					branch = stencil_i18n::Arg::display(&s),
					target = stencil_i18n::Arg::display(&t)
				))
				.lead(Icon::Rebase)
				.on_click(move |doc| {
					let (o, s, t) = (o.clone(), s.clone(), t.clone());
					crate::view::defer(doc, move |app| {
						super::rebase::start_interactive_branch(app, &o, &s, t.clone(), t);
					});
				}),
			);
		}
	}
	if !target_remotes.is_empty() {
		let source_branch = if source_local {
			s.clone()
		} else {
			snap
				.branches
				.iter()
				.find(|b| b.remote.is_some() && b.name == source.name)
				.map_or_else(
					|| {
						source
							.name
							.split_once('/')
							.map_or_else(|| source.name.clone(), |(_, short)| short.to_owned())
					},
					|b| b.short().to_owned(),
				)
		};
		if target_remotes.len() == 1 {
			let (remote, remote_branch, full_display) = &target_remotes[0];
			if source_local {
				let (o, local_name, rem, rem_branch) =
					(origin.clone(), s.clone(), remote.clone(), remote_branch.clone());
				items.push(
					MenuItem::new(tr!(
						"git.menus.push_s_to_t",
						s = stencil_i18n::Arg::display(&local_name),
						t = stencil_i18n::Arg::display(full_display)
					))
					.lead(Icon::Push)
					.on_click(move |doc| {
						let (o, local, remote, remote_branch) =
							(o.clone(), local_name.clone(), rem.clone(), rem_branch.clone());
						crate::view::defer(doc, move |app| {
							run(app, &o, Op::PushBranch { local, remote, remote_branch });
						});
					}),
				);
			}
			if !source.tag
				&& !source.detached
				&& let Some(page) = snap
					.remotes
					.iter()
					.find(|r| r.name == *remote)
					.and_then(|r| remote_page(&r.url))
			{
				let pr_url = pr_web_url(&page, Some(&source_branch), Some(remote_branch));
				if source_local {
					let (o, local_name, rem, url) =
						(origin.clone(), source_branch, remote.clone(), pr_url.clone());
					items.push(
						MenuItem::new(tr!(
							"git.menus.push_s_and_start_pr",
							s = stencil_i18n::Arg::display(&local_name),
						))
						.lead(Icon::Push)
						.on_click(move |doc| {
							let (o, local, remote, url) =
								(o.clone(), local_name.clone(), rem.clone(), url.clone());
							crate::view::defer(doc, move |app| {
								super::push_and_open_link(
									app,
									&o,
									Op::PushBranch { local: local.clone(), remote, remote_branch: local },
									url,
								);
							});
						}),
					);
				}
				items.push(item(&tr!("git.menus.start_pull_request"), Icon::Globe, move |app| {
					crate::view::browser::open_link(app, &pr_url);
				}));
			}
		} else {
			if source_local {
				let push_sub: Vec<MenuItem> = target_remotes
					.iter()
					.map(|(remote, remote_branch, full_display)| {
						let (o, local_name, rem, rem_branch) =
							(origin.clone(), s.clone(), remote.clone(), remote_branch.clone());
						item(full_display, Icon::Push, move |app| {
							run(app, &o, Op::PushBranch {
								local:         local_name.clone(),
								remote:        rem.clone(),
								remote_branch: rem_branch.clone(),
							});
						})
					})
					.collect();
				items.push(
					MenuItem::submenu(
						tr!("git.menus.push_s_to", s = stencil_i18n::Arg::display(&s)),
						push_sub,
					)
					.lead(Icon::Push),
				);
			}
			if !source.tag && !source.detached {
				let pr_targets: Vec<_> = target_remotes
					.iter()
					.filter_map(|(remote, remote_branch, full_display)| {
						let page = snap
							.remotes
							.iter()
							.find(|r| r.name == *remote)
							.and_then(|r| remote_page(&r.url))?;
						let url = pr_web_url(&page, Some(&source_branch), Some(remote_branch));
						Some((remote.clone(), full_display.clone(), url))
					})
					.collect();
				if pr_targets.len() == 1 {
					let (remote, _, pr_url) = &pr_targets[0];
					if source_local {
						let (o, local_name, rem, url) =
							(origin.clone(), source_branch, remote.clone(), pr_url.clone());
						items.push(
							MenuItem::new(tr!(
								"git.menus.push_s_and_start_pr",
								s = stencil_i18n::Arg::display(&local_name),
							))
							.lead(Icon::Push)
							.on_click(move |doc| {
								let (o, local, remote, url) =
									(o.clone(), local_name.clone(), rem.clone(), url.clone());
								crate::view::defer(doc, move |app| {
									super::push_and_open_link(
										app,
										&o,
										Op::PushBranch { local: local.clone(), remote, remote_branch: local },
										url,
									);
								});
							}),
						);
					}
					let pr_url = pr_url.clone();
					items.push(item(&tr!("git.menus.start_pull_request"), Icon::Globe, move |app| {
						crate::view::browser::open_link(app, &pr_url);
					}));
				} else if pr_targets.len() > 1 {
					let pr_sub: Vec<MenuItem> = pr_targets
						.into_iter()
						.map(|(_, full_display, url)| {
							item(&full_display, Icon::Globe, move |app| {
								crate::view::browser::open_link(app, &url);
							})
						})
						.collect();
					items.push(
						MenuItem::submenu(tr!("git.menus.start_pull_request"), pr_sub).lead(Icon::Globe),
					);
				}
			}
		}
	}
	if source_local
		&& !same_ref
		&& head.as_deref() == Some(s.as_str())
		&& let Some(oid) = target_oid
	{
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		items.push(reset_submenu(origin, &s, &oid, false));
	}
	if items.is_empty() {
		app.session.repos.notes.push(
			Level::Info,
			tr!("git.menus.nothing_to_do"),
			format!("{} → {}", source.name, target.name),
		);
		app.render();
		return;
	}
	open_at(app, x, y, items);
}

/// The menu for the rows picked in git block `id`'s diff: stage or
/// unstage, copy, then discard; then the plugins' items.
pub fn rows(app: &mut Tern, id: u64, x: f32, y: f32) {
	let Some(open) = super::repo(app, id).and_then(|r| r.open.as_ref()) else {
		return;
	};
	let path = open.request.path.clone();
	let lines = tr!("git.menus.count_plural_one_line_other_lines", count = open.rows.len());
	let mut items = Vec::new();
	let mut discard = None;
	match open.request.scope {
		Scope::Unstaged => {
			items.push(apply_item(
				id,
				tr!("git.menus.stage_lines", lines = &lines),
				Icon::Plus,
				RowAction::Stage,
			));
			discard = Some(
				apply_item(
					id,
					tr!("git.menus.discard_lines", lines = &lines),
					Icon::Revert,
					RowAction::Discard,
				)
				.danger(),
			);
		},
		Scope::Staged => {
			items.push(apply_item(
				id,
				tr!("git.menus.unstage_lines", lines = &lines),
				Icon::Minus,
				RowAction::Unstage,
			));
		},
		_ => {},
	}
	items.push(item(&tr!("git.menus.copy_lines"), Icon::Copy, move |app| {
		let text = super::diff::picked_text(app, id);
		copy(app, &text);
	}));
	if let Some(discard) = discard {
		items.extend([MenuItem::separator(), discard]);
	}
	if let (Some(origin), Some(lines)) = (Origin::block(app, id), super::diff::picked_lines(app, id))
	{
		plugin_items(app, GitSpot::Lines, &mut items, || GitInput {
			path: Some(path),
			lines: Some(lines),
			..origin.plugin_input(app)
		});
	}
	open_at(app, x, y, items);
}

/// A menu item applying `action` to the rows picked in git block `id`'s
/// diff (discard confirms).
fn apply_item(id: u64, label: String, icon: Icon, action: RowAction) -> MenuItem {
	MenuItem::new(label).lead(icon).on_click(move |doc| {
		crate::view::defer(doc, move |app| {
			if action == RowAction::Discard {
				if let Some(origin) = Origin::block(app, id) {
					super::dialog::open(app, &origin, Form::DiscardRows);
				}
				return;
			}
			super::with_repo(app, id, |repo, notes| repo.apply_rows(action, notes));
			app.render();
		});
	})
}

/// A labeled item with a leading icon.
fn item(label: &str, icon: Icon, f: impl Fn(&mut Tern) + 'static) -> MenuItem {
	let f = Rc::new(f);
	MenuItem::new(label).lead(icon).on_click(move |doc| {
		let f = Rc::clone(&f);
		crate::view::defer(doc, move |app| f(app));
	})
}

// ------------------------------------------------------------ externals

/// Copies `text` to the clipboard and says so.
pub fn copy(app: &mut Tern, text: &str) {
	app.ui.copy(text.to_owned());
	let shown: String = text.chars().take(48).collect();
	app.session
		.repos
		.notes
		.push(Level::Success, tr!("git.menus.copied"), shown);
	app.render();
}

/// Whether `origin`'s repository is on this machine, where its files open
/// in other apps here (the external editor, the default app, the file
/// manager); those actions show only then.
pub const fn here(origin: &Origin) -> bool {
	crate::session::hosts::on_this_machine(origin.root.host)
}

/// The absolute path of repository-relative `path` in `origin`'s
/// repository (the repository root when `None`); [`here`] holds.
fn absolute(origin: &Origin, path: Option<&str>) -> PathBuf {
	let root = &origin.root.root;
	path.map_or_else(|| root.clone(), |p| root.join(p))
}

/// Runs a user-configured command line (`code --wait`) with `arg`. The
/// window has no console, so on Windows the tool gets none: editors set
/// here are GUI programs, often behind a `.cmd` shim (`code`) whose
/// `cmd.exe` would otherwise flash a console window.
#[cfg(desktop)]
pub(crate) fn spawn_line(app: &mut Tern, line: &str, arg: &Path, what: &str) {
	let mut parts = line.split_whitespace();
	let Some(program) = parts.next() else {
		app.session.repos.notes.push(
			Level::Info,
			tr!("git.menus.no_what_configured", what = what),
			tr!("git.menus.set_one_in_preferences_git"),
		);
		app.render();
		return;
	};
	let mut command = std::process::Command::new(program);
	windowless(&mut command).args(parts).arg(arg);
	match command.spawn() {
		Ok(child) => {
			tracing::debug!(program, pid = child.id(), kind = what, "started an external tool");
			reap(child);
		},
		Err(error) => {
			tracing::warn!(program, kind = what, error = %error, "cannot start an external tool");
			app.session.repos.notes.push(
				Level::Error,
				tr!("git.menus.could_not_open_the_what", what = what),
				error.to_string(),
			);
			app.render();
		},
	}
}

/// Waits for `child` on a thread of its own: an exited child nobody waits
/// for stays in the process table until Tern quits.
#[cfg(desktop)]
fn reap(mut child: std::process::Child) {
	let waiting = stencil_thread::Builder::new("tern-tool-wait", stencil_thread::Qos::Utility)
		.spawn(move || drop(child.wait()));
	if let Err(error) = waiting {
		tracing::warn!(%error, "cannot wait for an external tool");
	}
}

/// Opens `path` (or the repository) of `origin`'s repository, on this
/// machine ([`here`]), in the external editor.
#[cfg(desktop)]
pub fn external_editor(app: &mut Tern, origin: &Origin, path: Option<&str>) {
	let target = absolute(origin, path);
	let line = app.session.settings.git.external_editor.clone();
	spawn_line(app, &line, &target, &tr!("git.menus.editor"));
}

/// Whether `name` is a safe bare `git difftool --tool=<name>` identifier.
#[cfg(desktop)]
fn is_safe_difftool_name(name: &str) -> bool {
	!name.is_empty()
		&& !name.starts_with('-')
		&& name
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Splits a configured command string into tokens, honoring single and double
/// quotes so executable paths containing spaces stay intact.
#[cfg(desktop)]
fn split_command_tokens(input: &str) -> Vec<String> {
	let mut tokens = Vec::new();
	let mut current = String::new();
	let mut quote: Option<char> = None;
	let mut in_token = false;
	for ch in input.chars() {
		match quote {
			Some(q) if ch == q => {
				quote = None;
			},
			Some(_) => {
				current.push(ch);
				in_token = true;
			},
			None if ch == '\'' || ch == '"' => {
				quote = Some(ch);
				in_token = true;
			},
			None if ch.is_whitespace() => {
				if in_token {
					tokens.push(std::mem::take(&mut current));
					in_token = false;
				}
			},
			None => {
				current.push(ch);
				in_token = true;
			},
		}
	}
	if in_token {
		tokens.push(current);
	}
	tokens
}

/// POSIX single-quote escapes `token` so `/bin/sh` treats every character as
/// literal data.
#[cfg(desktop)]
fn posix_shell_quote(token: &str) -> String {
	let mut out = String::with_capacity(token.len() + 2);
	out.push('\'');
	for ch in token.chars() {
		if ch == '\'' {
			out.push_str("'\\''");
		} else {
			out.push(ch);
		}
	}
	out.push('\'');
	out
}

/// The variables git sets for a diff tool's command, as a command line names
/// them, and how they stand in double quotes in it.
#[cfg(desktop)]
const DIFFTOOL_VARS: [(&str, &str); 8] = [
	("${LOCAL}", "\"$LOCAL\""),
	("$LOCAL", "\"$LOCAL\""),
	("${REMOTE}", "\"$REMOTE\""),
	("$REMOTE", "\"$REMOTE\""),
	("${MERGED}", "\"$MERGED\""),
	("$MERGED", "\"$MERGED\""),
	("${BASE}", "\"$BASE\""),
	("$BASE", "\"$BASE\""),
];

/// Quotes `token` for `/bin/sh`, all but the [`DIFFTOOL_VARS`] in it
/// literally.
#[cfg(desktop)]
fn quote_difftool_token(token: &str) -> String {
	let mut out = String::with_capacity(token.len() + 2);
	let mut rest = token;
	while !rest.is_empty() {
		let next = DIFFTOOL_VARS
			.iter()
			.filter_map(|&(name, quoted)| Some((rest.find(name)?, name, quoted)))
			.min_by_key(|&(at, ..)| at);
		let Some((at, name, quoted)) = next else {
			break;
		};
		if at > 0 {
			out.push_str(&posix_shell_quote(&rest[..at]));
		}
		out.push_str(quoted);
		rest = &rest[at + name.len()..];
	}
	if !rest.is_empty() || out.is_empty() {
		out.push_str(&posix_shell_quote(rest));
	}
	out
}

/// Builds a safe `/bin/sh` command string for `difftool.tern.cmd`: git's
/// variables ([`DIFFTOOL_VARS`]) stay, everything else is literal, and both
/// files follow when the line names neither.
#[cfg(desktop)]
fn build_difftool_cmd(tool: &str) -> Option<String> {
	if !tool.contains("$LOCAL")
		&& !tool.contains("$REMOTE")
		&& !tool.contains("${LOCAL}")
		&& !tool.contains("${REMOTE}")
		&& std::path::Path::new(tool).is_file()
	{
		return Some(format!("{} \"$LOCAL\" \"$REMOTE\"", posix_shell_quote(tool)));
	}
	let tokens = split_command_tokens(tool);
	if tokens.is_empty() {
		return None;
	}
	let mut parts: Vec<String> = tokens.iter().map(|t| quote_difftool_token(t)).collect();
	if !parts
		.iter()
		.any(|p| p.contains("\"$LOCAL\"") || p.contains("\"$REMOTE\""))
	{
		parts.push(String::from("\"$LOCAL\""));
		parts.push(String::from("\"$REMOTE\""));
	}
	Some(parts.join(" "))
}

/// Validates a revision/OID passed to `git difftool` so leading `-` cannot
/// inject options such as `--extcmd=...`.
#[cfg(desktop)]
fn validate_diff_rev(rev: &str) -> Result<&str, &'static str> {
	if rev.is_empty()
		|| rev.starts_with('-')
		|| rev.chars().any(|c| c.is_control() || c.is_whitespace())
	{
		return Err("invalid revision for external diff");
	}
	Ok(rev)
}

/// Builds the argument vector passed to `git` for launching an external diff
/// tool on `path`, taken literally (`[id].tsx` is no pattern). A configured
/// command goes on git's command line, which no repository's config overrides.
#[cfg(desktop)]
fn build_external_diff_args(
	tool: &str,
	scope: Option<&Scope>,
	parent_of: impl Fn(&str) -> String,
	path: &str,
) -> Result<Vec<String>, &'static str> {
	let tool = tool.trim();
	let mut args = vec!["--literal-pathspecs".to_owned()];
	if tool.is_empty() {
		args.extend(["difftool", "--no-prompt"].map(str::to_owned));
	} else if is_safe_difftool_name(tool) {
		args.extend(["difftool".to_owned(), "--no-prompt".to_owned(), format!("--tool={tool}")]);
	} else {
		let cmd = build_difftool_cmd(tool).ok_or("invalid external diff tool")?;
		args.extend([
			"-c".to_owned(),
			format!("difftool.tern.cmd={cmd}"),
			"difftool".to_owned(),
			"--no-prompt".to_owned(),
			"--tool=tern".to_owned(),
		]);
	}
	match scope {
		Some(Scope::Staged) => {
			args.push("--cached".to_owned());
		},
		Some(Scope::Commit(oid)) => {
			let oid = validate_diff_rev(oid)?;
			let base = parent_of(oid);
			validate_diff_rev(&base)?;
			args.push(base);
			args.push(oid.to_owned());
		},
		Some(Scope::Range { oldest, newest }) => {
			let oldest = validate_diff_rev(oldest)?;
			let newest = validate_diff_rev(newest)?;
			let base = parent_of(oldest);
			validate_diff_rev(&base)?;
			args.push(base);
			args.push(newest.to_owned());
		},
		Some(Scope::Compare { base, tip }) => {
			let base = validate_diff_rev(base)?;
			let tip = validate_diff_rev(tip)?;
			args.push(base.to_owned());
			args.push(tip.to_owned());
		},
		_ => {},
	}
	args.push("--".to_owned());
	args.push(path.to_owned());
	Ok(args)
}

/// Opens `path` of `origin`'s repository, on this machine ([`here`]), in the
/// configured external diff tool (or `git difftool` when none is set). Git is
/// found, run and waited for on a thread of its own; a failure comes back as a
/// note ([`super::poll`]).
#[cfg(desktop)]
pub fn external_diff(app: &mut Tern, origin: &Origin, path: &str) {
	external_diff_in(app, origin, path, None);
}

/// Like [`external_diff`], accepting an explicit diff [`Scope`] when triggered
/// from a file list whose file is not yet open in the diff surface.
#[cfg(desktop)]
fn external_diff_in(app: &mut Tern, origin: &Origin, path: &str, explicit_scope: Option<Scope>) {
	if !here(origin) {
		return;
	}
	let git_settings = &app.session.settings.git;
	let custom_git =
		if git_settings.use_git_executable && !git_settings.git_executable.trim().is_empty() {
			Some(git_settings.git_executable.trim().to_owned())
		} else {
			None
		};
	let tool = git_settings.external_diff_tool.trim().to_owned();
	let repo = app.session.repos.get(&origin.root);
	let scope = explicit_scope.or_else(|| {
		repo
			.and_then(|r| r.open.as_ref())
			.filter(|o| o.request.path == path)
			.map(|o| o.request.scope.clone())
	});
	let parent_of = |oid: &str| -> String {
		let parents = repo.and_then(|r| {
			r.detail
				.as_ref()
				.filter(|d| d.id == oid)
				.map(|d| d.parents.as_slice())
				.or_else(|| {
					r.snap
						.commits
						.iter()
						.find(|c| c.id == oid)
						.map(|c| c.parents.as_slice())
				})
		});
		match parents {
			Some([]) => stencil_git::diff::EMPTY_TREE.to_owned(),
			Some([first, ..]) => first.clone(),
			None => format!("{oid}^"),
		}
	};
	let what = tr!("git.menus.diff_tool");
	let args = match build_external_diff_args(&tool, scope.as_ref(), parent_of, path) {
		Ok(args) => args,
		Err(error) => {
			app.session.repos.notes.push(
				Level::Error,
				tr!("git.menus.could_not_open_the_what", what = &what),
				error,
			);
			app.render();
			return;
		},
	};
	let root = origin.root.root.clone();
	let (tx, rx) = flume::bounded(1);
	let wake = app
		.session
		.waker_for(crate::view::services::Capability::Git);
	let started =
		stencil_thread::Builder::new("tern-difftool", stencil_thread::Qos::User).spawn(move || {
			if let Err(error) = run_difftool(custom_git, &root, &args) {
				tracing::warn!(%error, "external diff tool failed");
				let _ = tx.send(error);
				wake.wake();
			}
		});
	match started {
		Ok(_) => app.git.pending_diff_tools.push(rx),
		Err(error) => {
			tracing::warn!(path, %error, "cannot spawn external diff tool thread");
			app.session.repos.notes.push(
				Level::Error,
				tr!("git.menus.could_not_open_the_what", what = &what),
				error.to_string(),
			);
			app.render();
		},
	}
}

/// Runs git (`custom`, else the one found) with difftool arguments `args` in
/// `root` until the tool exits.
#[cfg(desktop)]
fn run_difftool(custom: Option<String>, root: &Path, args: &[String]) -> Result<(), String> {
	use std::{io::Read as _, process::Stdio};

	/// How much of what git and the tool say is kept for the note.
	const SAID: u64 = 4096;
	let program = match custom {
		Some(bin) => std::ffi::OsString::from(bin),
		None => stencil_vcs::git::program::program()?.into_owned(),
	};
	let mut command = std::process::Command::new(&program);
	stencil_vcs::git::program::with_login_path(&mut command);
	for inherited in stencil_vcs::git::AMBIENT_OVERRIDES {
		command.env_remove(inherited);
	}
	// A terminal tool has no terminal here: it ends rather than waits for one.
	windowless(&mut command)
		.current_dir(root)
		.args(args)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped());
	let mut child = command.spawn().map_err(|error| error.to_string())?;
	tracing::debug!(program = %program.display(), pid = child.id(), "started external diff tool");
	let mut said = Vec::new();
	if let Some(mut stderr) = child.stderr.take() {
		let _ = stderr.by_ref().take(SAID).read_to_end(&mut said);
		let _ = std::io::copy(&mut stderr, &mut std::io::sink());
	}
	let status = child.wait().map_err(|error| error.to_string())?;
	if status.success() {
		return Ok(());
	}
	let said = String::from_utf8_lossy(&said);
	let said = said.trim();
	Err(if said.is_empty() {
		status.to_string()
	} else {
		said.to_owned()
	})
}

/// Opens `path` of `origin`'s repository, on this machine ([`here`]), in the
/// configured external merge tool (or `git mergetool`) without blocking the UI
/// or the repository's git worker thread.
#[cfg(desktop)]
pub(super) fn open_external_merge_tool(app: &mut Tern, origin: &Origin, path: &str) {
	if !here(origin) {
		return;
	}
	if app
		.git
		.pending_merge_tools
		.iter()
		.any(|(root, pending_path, _)| *root == origin.root && pending_path == path)
	{
		return;
	}
	let git_settings = &app.session.settings.git;
	let tool = git_settings.external_merge_tool.trim().to_owned();
	let delete_orig = git_settings.delete_orig_after_merge;
	let repo = stencil_git::Repo {
		root:   std::path::PathBuf::from(&origin.root.root),
		config: git_settings.git_config(),
	};
	let path_owned = path.to_owned();
	let (tx, rx) = flume::bounded(1);
	let wake = app
		.session
		.waker_for(crate::view::services::Capability::Git);
	match stencil_thread::Builder::new("tern-mergetool", stencil_thread::Qos::User).spawn(
		move || {
			let res =
				stencil_git::ops::launch_external_merge_tool(&repo, &path_owned, &tool, delete_orig)
					.map_err(|e| e.to_string());
			let _ = tx.send(res);
			wake.wake();
		},
	) {
		Ok(_) => {
			app.git
				.pending_merge_tools
				.push((origin.root.clone(), path.to_owned(), rx));
		},
		Err(error) => {
			tracing::warn!(path, %error, "cannot spawn external merge tool thread");
			app.session.repos.notes.push(
				Level::Error,
				tr!("git.menus.could_not_open_the_what", what = &tr!("git.merge.external_merge_tool")),
				error.to_string(),
			);
			app.render();
		},
	}
}

/// External merge tool launch is desktop-only.
#[cfg(not(desktop))]
pub(super) fn open_external_merge_tool(_app: &mut Tern, _origin: &Origin, _path: &str) {}

/// Opens a shell block in `path` (or the root) of `origin`'s repository
/// beside the focused pane (Open terminal here).
pub fn external_terminal(app: &mut Tern, origin: &Origin, path: Option<&str>) {
	app.session.split_in(Axis::Row, absolute(origin, path));
	app.render();
}

/// Opens `path` of `origin`'s repository, on this machine ([`here`]),
/// with the system's default application.
pub fn open_default(app: &mut Tern, origin: &Origin, path: &str) {
	app.system.open_path(absolute(origin, Some(path)));
}

/// Shows `path` of `origin`'s repository, on this machine ([`here`]), in
/// Finder / Explorer.
pub fn reveal_file(app: &mut Tern, origin: &Origin, path: &str) {
	app.system.reveal_path(absolute(origin, Some(path)));
}

/// Opens remote `name`'s web page where web links open (a browser block or
/// the default browser; nothing without one).
pub fn open_remote(app: &mut Tern, origin: &Origin, name: &str) {
	let page = app.session.repos.get(&origin.root).and_then(|r| {
		r.snap
			.remotes
			.iter()
			.find(|x| x.name == name)
			.and_then(|x| remote_page(&x.url))
	});
	if let Some(page) = page {
		crate::view::browser::open_link(app, &page);
	}
}

/// The web page of a git remote at `url`: `https://host/path` (`http://`
/// kept) without `.git`, for `http(s)://`, `ssh://`, `git://` and scp-like
/// (`git@host:path`) remotes; `None` for local paths and other schemes.
pub fn remote_page(url: &str) -> Option<String> {
	let url = url.trim();
	let (scheme, host, path) = match url.split_once("://") {
		Some((scheme @ ("https" | "http"), rest)) => {
			let (authority, path) = rest.split_once('/')?;
			let host = authority
				.rsplit_once('@')
				.map_or(authority, |(_, host)| host);
			(scheme, host, path)
		},
		Some(("ssh" | "git" | "git+ssh" | "ssh+git", rest)) => {
			let (authority, path) = rest.split_once('/')?;
			let host = authority
				.rsplit_once('@')
				.map_or(authority, |(_, host)| host);
			// The SSH port is no web server's.
			("https", host.split(':').next()?, path)
		},
		Some(_) => return None,
		None => {
			let (authority, path) = url.split_once(':')?;
			let remote = (authority.contains('.') || authority.contains('@'))
				&& !authority.contains(['/', '\\']);
			if !remote {
				return None;
			}
			(
				"https",
				authority
					.rsplit_once('@')
					.map_or(authority, |(_, host)| host),
				path,
			)
		},
	};
	let path = path.trim_matches('/');
	let path = path.strip_suffix(".git").unwrap_or(path);
	(!host.is_empty() && !path.is_empty()).then(|| format!("{scheme}://{host}/{path}"))
}

#[cfg(test)]
mod tests {
	use std::{
		path::Path,
		process::Command,
		time::{Duration, Instant},
	};

	use stencil_git::{
		model::{Branch, Worktree},
		repos::Place,
	};

	use super::*;
	use crate::{plugins::load_entry, session::Session, settings::Settings, view::git};

	/// Runs `git args` in `dir`.
	fn run_git(dir: &Path, args: &[&str]) {
		let out = Command::new("git")
			.args(args)
			.current_dir(dir)
			.output()
			.expect("git runs");
		assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
	}

	/// Polls background results until `done` holds.
	fn settle(app: &mut Tern, done: impl Fn(&Tern) -> bool) {
		let start = Instant::now();
		while !done(app) {
			assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for the worker");
			std::thread::sleep(Duration::from_millis(10));
			app.poll();
			app.render();
		}
	}

	/// The nodes matching `selector`, in document order.
	fn all(app: &Tern, selector: &str) -> Vec<NodeId> {
		app.ui.query_all(selector).expect("a selector")
	}

	/// Clicks the open menu's last item, which reads `label`.
	fn click_last(app: &mut Tern, label: &str) {
		let last = *all(app, ".gb-menu .mi").last().expect("an open menu");
		assert_eq!(app.ui.text_content(last), label);
		assert!(app.ui.click(last));
		app.drain_deferred();
	}

	/// What the plugin of the test below was last called with.
	fn heard(app: &Tern) -> &str {
		&app.plugins.git_entries(GitSpot::Toolbar)[0].title
	}

	/// Opens `path`'s unstaged diff in block `id` and picks every change of
	/// it, first to last.
	fn pick_all(app: &mut Tern, id: u64, path: &str) {
		let request = DiffRequest {
			path:       path.to_owned(),
			old_path:   None,
			scope:      Scope::Unstaged,
			whitespace: Default::default(),
		};
		git::with_repo(app, id, |repo, _| repo.open_file(request, OpenMode::Diff));
		app.render();
		let doc = |app: &Tern| git::repo(app, id)?.open.as_ref()?.doc.clone();
		settle(app, |app| doc(app).is_some_and(|d| d.request.path == path));
		let doc = doc(app).expect("a diff");
		let changed = |r: &stencil_git::model::DiffRow| {
			r.old.is_none() || r.new.is_none() || {
				r.old.as_ref().map(|l| &l.text) != r.new.as_ref().map(|l| &l.text)
			}
		};
		let rows = 1..doc.rows.len();
		let first = rows
			.clone()
			.find(|&i| changed(&doc.rows[i]))
			.expect("a change");
		let last = rows
			.rev()
			.find(|&i| changed(&doc.rows[i]))
			.expect("a change");
		git::with_repo(app, id, |repo, _| {
			repo.pick_row(first, false, false);
			repo.pick_row(last, true, false);
		});
		app.render();
	}

	#[cfg(desktop)]
	#[test]
	fn push_swaps_the_glyph_in_place_until_the_worker_answers() {
		use stencil_ui::css::{Property, PseudoElement};

		for (phone, selector, count_selector) in
			[(false, ".gb-tb.sy:last-child", ".gb-tb.sy .n"), (true, ".gp-push", ".gp-push .gp-c")]
		{
			let dir = tempfile::tempdir().expect("a directory");
			let work = stencil_git::fixture::repo(dir.path()).expect("orbit with a local origin");
			let mut app = Tern::new(Session::new(Settings::default(), work.clone(), true));
			app.session.set_wake(stencil_thread::Wake::Noop);
			if phone {
				app.ui.set_viewport(390.0, 844.0, 3.0);
				app.ui.set_reduced_motion(true);
				crate::view::phone::Script::Phone(None)
					.run(&mut app)
					.expect("phone");
			} else {
				app.ui.set_viewport(1440.0, 900.0, 1.0);
			}
			let id = app.session.open_git(Place::local(work));
			app.render();
			settle(&mut app, |app| git::repo(app, id).is_some_and(|r| r.ready));
			app.ui.update(1000.0);

			let push = all(&app, selector)[0];
			let glyph = all(&app, &format!("{selector} .ico"))[0];
			let spinner = |app: &Tern| {
				app.ui
					.node(push)
					.children
					.iter()
					.copied()
					.find(|&child| app.ui.node(child).pseudo == Some(PseudoElement::Before))
			};
			let count = |app: &Tern| {
				let n = all(app, count_selector)[0];
				assert!(app.ui.visible(n));
				assert_eq!(app.ui.text_content(n), "2");
				(app.ui.offset_in(n, app.ui.root()), app.ui.box_size(n))
			};
			assert!(app.ui.visible(glyph));
			assert!(spinner(&app).is_none());
			let slot = app.ui.box_size(glyph);
			let offset = app.ui.offset_in(glyph, push);
			let before = count(&app);

			// Only poll after inspecting the pending frame, even if the local push
			// already finished.
			assert!(app.ui.click(push));
			app.drain_deferred();
			app.render();
			app.ui.update(1100.0);
			let ring = spinner(&app).expect("busy Push shows a spinner");
			assert!(app.ui.visible(ring) && !app.ui.visible(glyph));
			assert_eq!(app.ui.box_size(ring), slot);
			assert_eq!(app.ui.offset_in(ring, push), offset);
			assert_eq!(count(&app), before);
			assert!(app.ui.client_size(ring).w < slot.w, "the ring has a border");
			let effects = app.ui.animations();
			if phone {
				assert!(
					!effects
						.iter()
						.any(|a| a.node == ring && a.properties.contains(&Property::Opacity))
				);
			} else {
				assert!(
					effects
						.iter()
						.any(|a| a.node == ring && a.properties.contains(&Property::Transform))
				);
			}

			settle(&mut app, |app| git::repo(app, id).is_some_and(|r| r.running.is_empty()));
			app.ui.update(1200.0);
			assert!(spinner(&app).is_none());
			assert!(app.ui.visible(glyph));
		}
	}

	/// A plugin's button ends the toolbar and its items end the menus of a
	/// changed file and of picked lines. A click hands it the repository, the
	/// file and the lines: on the new side when one is there, on the old side
	/// when all were removed. They go with the plugin.
	#[test]
	fn plugin_entries_follow_terns_and_hear_what_was_clicked() {
		let dir = tempfile::tempdir().expect("a directory");
		let work = dir.path().join("work");
		std::fs::create_dir(&work).expect("a folder");
		run_git(&work, &["init", "-q", "-b", "main"]);
		run_git(&work, &["config", "user.name", "Test"]);
		run_git(&work, &["config", "user.email", "test@example.com"]);
		run_git(&work, &["config", "commit.gpgsign", "false"]);
		std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n").expect("write");
		std::fs::write(work.join("b.txt"), "1\n2\n3\n4\n").expect("write");
		run_git(&work, &["add", "-A"]);
		run_git(&work, &["commit", "-q", "-m", "first"]);
		std::fs::write(work.join("a.txt"), "1\ntwo\n3\n4\nfive\n").expect("write");
		std::fs::write(work.join("b.txt"), "1\n4\n").expect("write");

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, work.clone(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		let id = app.session.open_git(Place::local(work));
		app.render();
		settle(&mut app, |app| git::repo(app, id).is_some_and(|r| r.ready));
		let own = all(&app, ".gb-tools button").len();
		let origin = Origin::block(&app, id).expect("a repository");

		let entry = r#"
			local tern = require("tern")
			local function hear(what)
				return function(info, cx)
					assert(cx ~= nil)
					tern.git.button({ id = "say", title = table.concat({ what, tostring(info.pane), info.root,
						tostring(info.path), tostring(info.side), tostring(info.from), tostring(info.to) }, "|"),
						run = function() end })
				end
			end
			for _, name in { "button", "file_item", "line_item" } do
				local ok, err = pcall(tern.git[name], { id = "bad id", title = "x", run = hear("") })
				assert(not ok and string.find(tostring(err), "tern.git." .. name .. ": bad id", 1, true))
			end
			tern.git.button({ id = "say", title = "Say", run = hear("button") })
			tern.git.file_item({ id = "say", title = "File", run = hear("file") })
			tern.git.line_item({ id = "say", title = "Lines", run = hear("lines") })
		"#;
		load_entry(&mut app, dir.path(), "probe", entry);
		app.render();
		let buttons = all(&app, ".gb-tools button");
		assert_eq!(buttons.len(), own + 1);
		let button = *buttons.last().expect("the plugin's button");
		assert!(app.ui.has_class(button, "gb-plugin"));
		assert!(app.ui.click(button));
		app.drain_deferred();
		let root = origin.root.root.display().to_string();
		let pane = plugins::ops::lua_id(id);
		assert_eq!(heard(&app), format!("button|{pane}|{root}|nil|nil|nil|nil"));
		let shown = *all(&app, ".gb-plugin").last().expect("the button stays");
		assert_eq!(
			app.ui
				.attr(shown, "title")
				.and_then(|v| v.text())
				.as_deref(),
			Some(heard(&app)),
			"what the click registered shows at once"
		);

		file(&mut app, &origin, "a.txt", FileScope::Unstaged, 200.0, 200.0);
		click_last(&mut app, "File");
		assert_eq!(heard(&app), format!("file|{pane}|{root}|a.txt|nil|nil|nil"));
		let tab = Origin::repo(origin.root.clone());
		file(&mut app, &tab, "a.txt", FileScope::Unstaged, 200.0, 200.0);
		click_last(&mut app, "File");
		assert_eq!(heard(&app), format!("file|nil|{root}|a.txt|nil|nil|nil"));

		pick_all(&mut app, id, "a.txt");
		rows(&mut app, id, 200.0, 200.0);
		click_last(&mut app, "Lines");
		assert_eq!(heard(&app), format!("lines|{pane}|{root}|a.txt|new|2|5"));
		pick_all(&mut app, id, "b.txt");
		rows(&mut app, id, 200.0, 200.0);
		click_last(&mut app, "Lines");
		assert_eq!(heard(&app), format!("lines|{pane}|{root}|b.txt|old|2|3"));

		// An item clicked after its plugin went does nothing.
		rows(&mut app, id, 200.0, 200.0);
		let last = *all(&app, ".gb-menu .mi").last().expect("an open menu");
		load_entry(&mut app, dir.path(), "probe", "");
		app.ui.click(last);
		app.drain_deferred();
		app.render();
		assert!(all(&app, ".gb-plugin, .gb-plugins").is_empty());
		file(&mut app, &origin, "a.txt", FileScope::Unstaged, 200.0, 200.0);
		let last = *all(&app, ".gb-menu .mi").last().expect("an open menu");
		assert!(app.ui.text_content(last).starts_with("Delete"));
	}

	/// A branch tipped at a dummy commit.
	fn branch(name: &str, remote: Option<&str>, gone: bool, current: bool) -> Branch {
		Branch {
			name: name.to_owned(),
			remote: remote.map(str::to_owned),
			target: String::from("0123456789abcdef0123456789abcdef01234567"),
			upstream: None,
			ahead: 0,
			behind: 0,
			gone,
			current,
		}
	}

	#[test]
	fn folder_holds_only_its_deletable_locals() {
		let snap = Snapshot {
			branches: vec![
				branch("feature/ui/a", None, true, false),
				branch("feature/ui/deep/b", None, false, false),
				branch("feature/ui/here", None, false, true),
				branch("feature/ui/linked", None, true, false),
				branch("feature/uix", None, false, false),
				// Remote `feature`'s `ui/c`: remote-tracking names carry the
				// remote.
				branch("feature/ui/c", Some("feature"), false, false),
			],
			worktrees: vec![
				Worktree {
					name:          String::from("linked"),
					path:          "/tmp/linked".into(),
					branch:        Some(String::from("feature/ui/linked")),
					head:          None,
					changes:       0,
					diff_counts:   stencil_git::model::DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Linked,
				},
				// A checkout on a branch of the same name holds nothing here.
				Worktree {
					name:          String::from("agent"),
					path:          "/tmp/agent".into(),
					branch:        Some(String::from("feature/ui/a")),
					head:          None,
					changes:       0,
					diff_counts:   stencil_git::model::DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Checkout,
				},
			],
			..Snapshot::default()
		};
		let names = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
		assert_eq!(FolderBranches::of(&snap, "feature/ui"), FolderBranches {
			free: names(&["feature/ui/a", "feature/ui/deep/b"]),
			gone: names(&["feature/ui/a"]),
			held: names(&["feature/ui/here", "feature/ui/linked"]),
		});
	}

	#[test]
	fn remotes_map_to_their_web_pages() {
		let page = remote_page;
		assert_eq!(
			page("git@github.com:can1357/stencil.git").as_deref(),
			Some("https://github.com/can1357/stencil")
		);
		assert_eq!(
			page("https://github.com/can1357/stencil.git").as_deref(),
			Some("https://github.com/can1357/stencil")
		);
		assert_eq!(
			page("ssh://git@gitlab.example.com:2222/team/app.git").as_deref(),
			Some("https://gitlab.example.com/team/app")
		);
		assert_eq!(
			page("http://localhost:3000/me/repo").as_deref(),
			Some("http://localhost:3000/me/repo")
		);
		assert_eq!(page("/srv/git/repo.git"), None);
		assert_eq!(page("../other"), None);
		assert_eq!(page("C:\\repos\\x"), None);
		assert_eq!(page("file:///srv/repo"), None);
	}

	#[cfg(desktop)]
	#[test]
	fn external_diff_args_reject_option_injection_quote_commands_and_handle_roots() {
		let empty = stencil_git::diff::EMPTY_TREE;
		let root_parent = |oid: &str| {
			if oid == "root123" {
				empty.to_owned()
			} else {
				format!("{oid}^")
			}
		};

		// Rejects leading '-' refs (flag injection).
		assert!(
			build_external_diff_args(
				"meld",
				Some(&Scope::Compare {
					base: String::from("--extcmd=touch /tmp/pwn"),
					tip:  String::from("HEAD"),
				}),
				root_parent,
				"a.rs",
			)
			.is_err()
		);
		assert!(
			build_external_diff_args(
				"meld",
				Some(&Scope::Commit(String::from("--output=x"))),
				root_parent,
				"a.rs",
			)
			.is_err()
		);

		// Root commit diffs against EMPTY_TREE instead of root123^.
		assert_eq!(
			build_external_diff_args(
				"meld",
				Some(&Scope::Commit(String::from("root123"))),
				root_parent,
				"a.rs",
			)
			.unwrap(),
			vec![
				"--literal-pathspecs",
				"difftool",
				"--no-prompt",
				"--tool=meld",
				empty,
				"root123",
				"--",
				"a.rs"
			]
		);

		// Shell metacharacters are single-quoted verbatim; $LOCAL/$REMOTE stay
		// quoted vars.
		let args = build_external_diff_args(
			"code --wait --diff $LOCAL $(id) $REMOTE",
			None,
			root_parent,
			"a.rs",
		)
		.unwrap();
		assert_eq!(
			args[2],
			"difftool.tern.cmd='code' '--wait' '--diff' \"$LOCAL\" '$(id)' \"$REMOTE\""
		);

		// Bare tool with path separator uses safely quoted cmd instead of
		// --tool=.
		let args =
			build_external_diff_args("/usr/local/bin/ksdiff", None, root_parent, "a.rs").unwrap();
		assert_eq!(args[2], "difftool.tern.cmd='/usr/local/bin/ksdiff' \"$LOCAL\" \"$REMOTE\"");

		// A variable inside a word is still git's.
		assert_eq!(
			build_difftool_cmd("tool --left=$LOCAL --right=${REMOTE} $MERGED").as_deref(),
			Some("'tool' '--left='\"$LOCAL\" '--right='\"$REMOTE\" \"$MERGED\"")
		);
	}

	#[test]
	fn worktree_holding_branch_and_web_urls_resolve_cleanly() {
		let snap = Snapshot {
			remotes: vec![stencil_git::model::Remote {
				name:     String::from("origin"),
				url:      String::from("git@github.com:team/repo.git"),
				push_url: None,
			}],
			worktrees: vec![
				Worktree {
					name:          String::from("linked"),
					path:          "/tmp/wt-feat".into(),
					branch:        Some(String::from("feat/x")),
					head:          None,
					changes:       0,
					diff_counts:   stencil_git::model::DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Linked,
				},
				Worktree {
					name:          String::from("checkout"),
					path:          "/tmp/co-main".into(),
					branch:        Some(String::from("main")),
					head:          None,
					changes:       0,
					diff_counts:   stencil_git::model::DiffCounts::default(),
					locked:        false,
					locked_reason: None,
					prunable:      false,
					kind:          WorktreeKind::Checkout,
				},
			],
			..Snapshot::default()
		};
		assert_eq!(
			worktree_holding_branch(&snap, "feat/x").map(|w| w.path.as_path()),
			Some(Path::new("/tmp/wt-feat"))
		);
		assert!(worktree_holding_branch(&snap, "main").is_none());
		assert_eq!(
			split_upstream(&snap, "origin/feat/x"),
			Some((String::from("origin"), String::from("feat/x")))
		);
		assert_eq!(
			branch_web_url("https://github.com/team/repo", "feat/my branch"),
			"https://github.com/team/repo/tree/feat/my%20branch"
		);
		assert_eq!(
			tag_web_url("https://github.com/team/repo", "v1.0.0"),
			"https://github.com/team/repo/releases/tag/v1.0.0"
		);
		assert_eq!(
			pr_web_url("https://github.com/team/repo", Some("feat/x"), Some("main")),
			"https://github.com/team/repo/compare/main...feat/x?expand=1"
		);
		assert_eq!(
			pr_web_url("https://gitlab.com/team/repo", Some("feat/x"), Some("main")),
			"https://gitlab.com/team/repo/-/merge_requests/new?merge_request[source_branch]=feat%2Fx&merge_request[target_branch]=main"
		);
	}

	#[test]
	fn commit_web_url_and_can_drop_commit_cover_linear_root_merge_and_off_branch() {
		assert_eq!(
			commit_web_url("https://github.com/team/repo", "abc123"),
			"https://github.com/team/repo/commit/abc123"
		);
		assert_eq!(
			commit_web_url("https://gitlab.com/team/repo", "abc123"),
			"https://gitlab.com/team/repo/-/commit/abc123"
		);
		assert_eq!(
			commit_web_url("https://bitbucket.org/team/repo", "abc123"),
			"https://bitbucket.org/team/repo/commits/abc123"
		);

		let mk = |id: &str, parents: Vec<String>| Commit {
			id: id.to_owned(),
			subject: String::new(),
			summary: String::new(),
			author: String::new(),
			email: String::new(),
			time: 0,
			parents,
			refs: Vec::new(),
			local: false,
			signature: None,
			co_authors: Vec::new(),
		};
		let root = "0".repeat(40);
		let c1 = "1".repeat(40);
		let c2 = "2".repeat(40);
		let side = "3".repeat(40);
		let merge = "4".repeat(40);

		let linear_snap = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(c2.clone()) },
			commits: vec![
				mk(&c2, vec![c1.clone()]),
				mk(&c1, vec![root.clone()]),
				mk(&side, vec![root.clone()]),
				mk(&root, Vec::new()),
			],
			..Snapshot::default()
		};
		assert!(can_drop_commit(&linear_snap, &c2));
		assert!(can_drop_commit(&linear_snap, &c1));
		assert!(!can_drop_commit(&linear_snap, &root), "root commit cannot be dropped");
		assert!(!can_drop_commit(&linear_snap, &side), "off-branch commit cannot be dropped");

		let merge_snap = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(merge.clone()) },
			commits: vec![
				mk(&merge, vec![c1.clone(), side.clone()]),
				mk(&c1, vec![root.clone()]),
				mk(&side, vec![root.clone()]),
				mk(&root, Vec::new()),
			],
			..Snapshot::default()
		};
		assert!(!can_drop_commit(&merge_snap, &merge), "merge commit cannot be dropped");
		assert!(!can_drop_commit(&merge_snap, &c1), "commit below a merge cannot be dropped");

		// A rebase flattens the merges it goes over: it is offered only where
		// there are none.
		assert!(linear_since(&linear_snap.commits, &c2, &root));
		assert!(!linear_since(&linear_snap.commits, &c2, &side), "not below HEAD");
		assert!(linear_since(&merge_snap.commits, &merge, &merge));
		assert!(!linear_since(&merge_snap.commits, &merge, &c1), "a merge lies between");
	}

	#[test]
	fn conflict_side_labels_resolve_head_incoming_branch_and_short_oid_fallback() {
		use stencil_git::model::{Operation, OperationKind};

		let main_oid = "a".repeat(40);
		let feat_oid = "b1234567890abcdef1234567890abcdef1234567".to_owned();
		let anon_oid = "c9876543210abcdef1234567890abcdef1234567".to_owned();

		let snap_named = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(main_oid.clone()) },
			branches: vec![
				Branch { target: main_oid.clone(), ..branch("main", None, false, true) },
				Branch { target: feat_oid.clone(), ..branch("feat/login", None, false, false) },
			],
			operation: Some(Operation {
				kind:      OperationKind::Merge,
				conflicts: vec![String::from("a.txt")],
				incoming:  Some(feat_oid),
			}),
			..Snapshot::default()
		};
		assert_eq!(
			conflict_side_labels(&snap_named),
			(Some(String::from("main")), Some(String::from("feat/login")))
		);

		let snap_detached = Snapshot {
			head: Head::Detached { oid: main_oid.clone() },
			operation: Some(Operation {
				kind:      OperationKind::CherryPick,
				conflicts: vec![String::from("a.txt")],
				incoming:  Some(anon_oid.clone()),
			}),
			..Snapshot::default()
		};
		assert_eq!(
			conflict_side_labels(&snap_detached),
			(
				Some(stencil_git::model::short(&main_oid).to_owned()),
				Some(stencil_git::model::short(&anon_oid).to_owned()),
			)
		);

		let snap_no_incoming = Snapshot {
			head: Head::Branch { name: String::from("main"), oid: Some(main_oid) },
			operation: Some(Operation {
				kind:      OperationKind::Merge,
				conflicts: vec![String::from("a.txt")],
				incoming:  None,
			}),
			..Snapshot::default()
		};
		assert_eq!(conflict_side_labels(&snap_no_incoming), (Some(String::from("main")), None));
	}

	#[test]
	fn ignore_choices_include_all_files_in_folder_only_for_subdirectories() {
		let patterns = |untracked: bool, p: &str| -> Vec<String> {
			ignore_choices(untracked, p)
				.into_iter()
				.map(|(_, _, pat)| pat)
				.collect()
		};
		assert_eq!(patterns(true, "notes.txt"), vec!["notes.txt", "*.txt"]);
		assert_eq!(patterns(true, "src/ui/notes.txt"), vec!["src/ui/notes.txt", "*.txt", "src/ui/*"]);
		assert_eq!(patterns(false, "src/ui/Makefile"), vec!["src/ui/*"]);
		assert!(patterns(false, "Makefile").is_empty());
	}

	#[test]
	fn collect_target_remotes_handles_single_multi_and_bare_remote_entries() {
		let snap = Snapshot {
			remotes: vec![
				stencil_git::model::Remote {
					name:     String::from("origin"),
					url:      String::from("https://github.com/team/repo.git"),
					push_url: None,
				},
				stencil_git::model::Remote {
					name:     String::from("upstream"),
					url:      String::from("https://github.com/org/repo.git"),
					push_url: None,
				},
			],
			branches: vec![
				branch("main", None, false, true),
				branch("origin/main", Some("origin"), false, false),
				branch("upstream/main", Some("upstream"), false, false),
			],
			..Snapshot::default()
		};

		let single = RefTarget::coalesced("main", vec![String::from("origin/main")]);
		assert_eq!(collect_target_remotes(&snap, &single), vec![(
			String::from("origin"),
			String::from("main"),
			String::from("origin/main"),
		)]);

		let multi = RefTarget::coalesced("main", vec![
			String::from("origin"),
			String::from("upstream/main"),
			String::from("origin/main"),
		]);
		assert_eq!(collect_target_remotes(&snap, &multi), vec![
			(String::from("origin"), String::from("main"), String::from("origin/main")),
			(String::from("upstream"), String::from("main"), String::from("upstream/main")),
		]);

		assert!(collect_target_remotes(&snap, &RefTarget::remote_header("origin")).is_empty());
		assert!(collect_target_remotes(&snap, &RefTarget::detached("0123456789")).is_empty());
	}

	#[test]
	fn drop_ref_and_commit_and_text_field_menus_expose_expected_parity_items() {
		let dir = tempfile::tempdir().expect("a directory");
		let work = dir.path().join("work");
		std::fs::create_dir(&work).expect("a folder");
		run_git(&work, &["init", "-q", "-b", "main"]);
		run_git(&work, &["config", "user.name", "Test"]);
		run_git(&work, &["config", "user.email", "test@example.com"]);
		run_git(&work, &["config", "commit.gpgsign", "false"]);
		std::fs::write(work.join("a.txt"), "one\n").expect("write");
		run_git(&work, &["add", "-A"]);
		run_git(&work, &["commit", "-q", "-m", "root"]);
		std::fs::write(work.join("a.txt"), "two\n").expect("write");
		run_git(&work, &["add", "-A"]);
		run_git(&work, &["commit", "-q", "-m", "second"]);
		run_git(&work, &["branch", "feat"]);
		run_git(&work, &["remote", "add", "origin", "https://github.com/team/repo.git"]);
		run_git(&work, &["remote", "add", "upstream", "https://github.com/org/repo.git"]);
		run_git(&work, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
		run_git(&work, &["update-ref", "refs/remotes/upstream/main", "HEAD"]);

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, work.clone(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1440.0, 900.0, 1.0);
		let id = app.session.open_git(Place::local(work));
		app.render();
		settle(&mut app, |app| git::repo(app, id).is_some_and(|r| r.ready));
		let origin = Origin::block(&app, id).expect("a repository");
		let head_oid = git::repo(&app, id)
			.and_then(|r| r.snap.head.oid().map(str::to_owned))
			.expect("head oid");

		let menu_labels = |app: &Tern| -> Vec<String> {
			all(app, ".gb-menu .mi")
				.into_iter()
				.map(|n| app.ui.text_content(n))
				.collect()
		};

		// 1. Non-HEAD local target merge + interactive rebase.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("main"),
			&RefTarget::branch("feat"),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Merge main into feat")), "{labels:?}");
		assert!(
			labels
				.iter()
				.any(|l| l.contains("Interactive rebase main onto feat")),
			"{labels:?}"
		);

		// 2. Non-HEAD source interactive rebase.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("feat"),
			&RefTarget::branch("main"),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(
			labels
				.iter()
				.any(|l| l.contains("Interactive rebase feat onto main")),
			"{labels:?}"
		);

		// 3. Coalesced single remote target includes Push + PR alongside Merge.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("feat"),
			&RefTarget::coalesced("main", vec![String::from("origin/main")]),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Merge feat into main")), "{labels:?}");
		assert!(
			labels
				.iter()
				.any(|l| l.contains("Push feat to origin/main")),
			"{labels:?}"
		);
		assert!(
			labels
				.iter()
				.any(|l| l.contains("Push feat & start pull request")),
			"{labels:?}"
		);
		assert!(labels.iter().any(|l| l.contains("Start pull request")), "{labels:?}");

		// 4. Coalesced multi-remote target exposes "Push feat to…" submenu.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("feat"),
			&RefTarget::coalesced("main", vec![
				String::from("origin/main"),
				String::from("upstream/main"),
			]),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Push feat to…")), "{labels:?}");

		// 5. Remote header drop target.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("feat"),
			&RefTarget::remote_header("origin"),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Push feat to origin")), "{labels:?}");
		assert!(
			labels
				.iter()
				.any(|l| l.contains("Push feat & start pull request")),
			"{labels:?}"
		);

		// 6. Detached HEAD drop target.
		drop_ref(
			&mut app,
			&origin,
			&RefTarget::branch("main"),
			&RefTarget::detached(&head_oid),
			100.0,
			100.0,
		);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Rebase main onto ")), "{labels:?}");
		assert!(labels.iter().any(|l| l.contains("Reset main here")), "{labels:?}");

		// 7. Single commit menu offers Drop commit… on non-root HEAD commit.
		commit(&mut app, &origin, &head_oid, 100.0, 100.0);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.contains("Drop commit…")), "{labels:?}");

		// 8. Dialog text field exposes Cut/Copy/Paste/Select All menu.
		git::dialog::open(&mut app, &origin, Form::EditSubmoduleUrl {
			path: String::from("vendor/lib"),
			url:  String::from("https://github.com/team/lib.git"),
		});
		let input = *all(&app, "#dlg input").first().expect("dialog input");
		// `secret = true` exercises the Tern DOM popover fallback
		// deterministically even on macOS where
		// `stencil_spelling::text_field_menu` handles non-secret fields natively.
		open_text_field_menu(&mut app, input, 120.0, 120.0, true);
		let labels = menu_labels(&app);
		assert!(labels.iter().any(|l| l.starts_with("Cut")), "{labels:?}");
		assert!(labels.iter().any(|l| l.starts_with("Copy")), "{labels:?}");
		assert!(labels.iter().any(|l| l.starts_with("Paste")), "{labels:?}");
		assert!(labels.iter().any(|l| l.starts_with("Select All")), "{labels:?}");
	}
}

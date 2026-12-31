//! A git block's toolbar, a row across the top of the block.
//!
//! It shows the checked-out branch (with ahead / behind; a click switches
//! branches),
//! the sync group (fetch, pull with its mode menu, push), undo / redo and
//! quick actions (new branch, stash, pop, more), as compact icon buttons in
//! `.gb-tools`. Fetch, pull and push spin while they run. The plugins'
//! buttons (`tern.git.button`) are a group of their own at the end.

use std::hash::{Hash as _, Hasher as _};

use stencil_git::{
	model::{Head, LfsOp, PullMode, Record, short},
	ops::Op,
	repo::{PendingKind, RepoSession},
	undo::UndoGuard,
};
use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, ui};
use tern_icons::Icon;

use super::{Origin, dialog::Form, menus};
use crate::{
	plugins::{self, GitSpot, PaneButton},
	view::Tern,
};

/// Cached toolbar sync and tooltip state for one git block so unchanged renders
/// and unrelated `repo.version` bumps skip formatting `undo_preview` /
/// `redo_preview` / keymap strings and patching [`ToolbarView`].
#[derive(Default)]
pub struct Toolbar {
	last:           Option<SyncKey>,
	undo_tip_cache: Option<(UndoTipKey, (String, String))>,
	last_rendered:  Option<RenderedKey>,
}

#[derive(Clone, PartialEq)]
struct SyncKey {
	host:         NodeId,
	repo_version: Option<u64>,
	ready:        bool,
	busy:         (bool, bool, bool),
	maintenance:  bool,
	undo_len:     usize,
	redo_len:     usize,
	undo_guard:   UndoGuard,
	undo_top:     Option<Record>,
	redo_top:     Option<Record>,
	back_sig:     u64,
	pull_mode:    PullMode,
	labels:       bool,
	extra_sig:    u64,
	i18n_rev:     u64,
	keymap_rev:   crate::view::keymap::Revision,
}

#[derive(Clone, PartialEq)]
struct UndoTipKey {
	has_repo:   bool,
	undo_len:   usize,
	redo_len:   usize,
	undo_guard: UndoGuard,
	undo_top:   Option<Record>,
	redo_top:   Option<Record>,
	i18n_rev:   u64,
	keymap_rev: crate::view::keymap::Revision,
}

#[derive(Clone, PartialEq)]
struct RenderedKey {
	host:       NodeId,
	tools:      Tools,
	i18n_rev:   u64,
	keymap_rev: crate::view::keymap::Revision,
}

fn hash_back(path: Option<&std::path::PathBuf>) -> u64 {
	let mut h = stencil_hash::hasher();
	path.hash(&mut h);
	h.finish()
}

fn hash_extra(extra: &[PaneButton]) -> u64 {
	let mut h = stencil_hash::hasher();
	extra.len().hash(&mut h);
	for b in extra {
		b.plugin.hash(&mut h);
		b.id.hash(&mut h);
		b.title.hash(&mut h);
		b.icon.hash(&mut h);
	}
	h.finish()
}

/// What the branch button and the counts show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Tools {
	/// The repository Back returns to (its name).
	back:        Option<String>,
	/// HEAD's label and whether detached.
	head:        Option<(String, bool)>,
	/// Ahead / behind the upstream.
	ab:          (u32, u32),
	/// Active pull mode (shown in Pull tooltip).
	pull_mode:   PullMode,
	/// Show concise text labels beside toolbar action icons.
	labels:      bool,
	/// Only a complete snapshot allows repository actions.
	ready:       bool,
	/// Whether fetch, pull and push are running.
	busy:        (bool, bool, bool),
	/// Whether repository maintenance is running.
	maintenance: bool,
	/// Undo / redo available (respecting [`stencil_git::undo::UndoGuard`]).
	undo:        (bool, bool),
	/// Final tooltips for Undo / Redo (with shortcut only when permitted).
	undo_tip:    (String, String),
	/// The plugins' buttons.
	extra:       Vec<PaneButton>,
}

/// Actions emitted by controls in [`ToolbarView`].
#[derive(Clone)]
enum ToolbarAction {
	Back,
	Branches,
	Fetch,
	Pull,
	PullMenu(NodeId),
	Push,
	Undo,
	Redo,
	NewBranch,
	Stash,
	PopStash,
	MoreMenu(NodeId),
	/// A plugin's button.
	Plugin {
		plugin: String,
		id:     String,
	},
}

/// Retained component for a git block's top toolbar.
struct ToolbarView;

impl RetainedComponent for ToolbarView {
	type Action = ToolbarAction;
	type Props<'a> = Tools;
	type State = Tools;

	fn mount(doc: &mut Document, parent: NodeId, props: Tools) -> (NodeId, Tools) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		stencil_kit::Toolbar::attach(doc, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut Tools, props: Tools) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut Tools) {
		let has_repo = state.head.is_some();
		let (fetch, pull, push) = state.busy;
		let (ahead, behind) = state.ab;
		let labels = state.labels;
		let detached = state.head.as_ref().is_some_and(|(_, d)| *d);
		let back_title = state
			.back
			.as_deref()
			.map(|name| tr!("git.toolbar.back_to_name", name = name));
		let fetch_title = (!labels).then(|| {
			super::titled(&tr!("git.toolbar.fetch_all_remotes"), crate::view::keymap::GitKey::Fetch)
		});
		let pull_title = (!labels).then(|| {
			let mode = state.pull_mode.label();
			if behind > 0 {
				tr!("git.toolbar.pull_mode_behind", mode = &mode, count = behind)
			} else {
				tr!("git.toolbar.pull_mode", mode = &mode)
			}
		});
		let push_title = (!labels).then(|| {
			if ahead > 0 {
				tr!("git.toolbar.push_ahead", count = ahead)
			} else {
				tr!("git.toolbar.push").into_owned()
			}
		});
		let branch_title = (!labels).then(|| {
			super::titled(&tr!("git.toolbar.new_branch"), crate::view::keymap::GitKey::NewBranch)
		});
		let stash_title = (!labels).then(|| tr!("git.toolbar.stash_changes").into_owned());
		let pop_title = (!labels).then(|| tr!("git.toolbar.pop_stash").into_owned());
		ui!(patch doc, root =>
			<div class="gb-tb-root" class:with-labels={labels} style="display:contents">
				<button class="icon-btn gb-tb" class:gone={state.back.is_none()}
					aria-label={tr!("git.toolbar.back")} title={back_title}
					on:click={ToolbarAction::Back}><i:back/></button>
				<button class="gb-tb-branch" class:gone={!has_repo} class:detached={detached}
					disabled={!state.ready}
					title={tr!("git.toolbar.switch_branch")}
					on:click={ToolbarAction::Branches}>
					if let Some((head, _)) = &state.head {
						<i:branch/>
						<span class="nm">{head.clone()}</span>
						if state.ab != (0, 0) {
							<span class="ab">
								if ahead > 0 { <span>"↑"<b>{ahead}</b></span> }
								if behind > 0 { <span>"↓"<b>{behind}</b></span> }
							</span>
						}
					}
				</button>
				<div class="gb-grp" role="group" aria-label={tr!("git.toolbar.sync")}>
					<button class="icon-btn gb-tb sy" class:labeled={labels} class:busy={fetch} disabled={!state.ready}
						aria-label={tr!("git.toolbar.fetch_all_remotes")}
						title={fetch_title}
						on:click={ToolbarAction::Fetch}>
						<i:fetch/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.fetch_short")}</span> }
					</button>
					<button class="icon-btn gb-tb sy" class:labeled={labels} class:busy={pull} disabled={!state.ready}
						aria-label={tr!("git.toolbar.pull")} title={pull_title}
						on:click={ToolbarAction::Pull}>
						<i:pull/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.pull")}</span> }
						if behind > 0 { <span class="n">{behind}</span> }
					</button>
					<button class="icon-btn gb-tb sy chev" disabled={!state.ready}
						aria-label={tr!("git.toolbar.pull_options")}
						title={tr!("git.toolbar.pull_options")}
						on:click={|doc: &mut Document, ev: &mut stencil_ui::Event| {
							doc.emit(ev.current, ToolbarAction::PullMenu(ev.current));
						}}><i:chev/></button>
					<button class="icon-btn gb-tb sy" class:labeled={labels} class:busy={push} disabled={!state.ready}
						aria-label={tr!("git.toolbar.push")} title={push_title}
						on:click={ToolbarAction::Push}>
						<i:push/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.push")}</span> }
						if ahead > 0 { <span class="n">{ahead}</span> }
					</button>
				</div>
				<div class="gb-grp" role="group" aria-label={tr!("git.toolbar.history")}>
					<button class="icon-btn gb-tb" class:labeled={labels} disabled={!state.undo.0}
						aria-label={tr!("git.toolbar.undo")} title={state.undo_tip.0.as_str()}
						on:click={ToolbarAction::Undo}>
						<i:undo/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.undo")}</span> }
					</button>
					<button class="icon-btn gb-tb" class:labeled={labels} disabled={!state.undo.1}
						aria-label={tr!("git.toolbar.redo")} title={state.undo_tip.1.as_str()}
						on:click={ToolbarAction::Redo}>
						<i:redo/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.redo")}</span> }
					</button>
				</div>
				<div class="gb-grp" class:no-repo={!has_repo} role="group"
					aria-label={tr!("git.toolbar.actions")}>
					<button class="icon-btn gb-tb" class:labeled={labels} disabled={!state.ready}
						aria-label={tr!("git.toolbar.new_branch")} title={branch_title}
						on:click={ToolbarAction::NewBranch}>
						<i:branch/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.branch_short")}</span> }
					</button>
					<button class="icon-btn gb-tb" class:labeled={labels} disabled={!state.ready}
						aria-label={tr!("git.toolbar.stash_changes")}
						title={stash_title}
						on:click={ToolbarAction::Stash}>
						<i:stash/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.stash_short")}</span> }
					</button>
					<button class="icon-btn gb-tb" class:labeled={labels} disabled={!state.ready}
						aria-label={tr!("git.toolbar.pop_stash")}
						title={pop_title}
						on:click={ToolbarAction::PopStash}>
						<i:rewind/>
						if labels { <span class="gb-tb-lbl">{tr!("git.toolbar.pop_short")}</span> }
					</button>
					<button class="icon-btn gb-tb" disabled={!state.ready}
						aria-label={tr!("git.toolbar.more_actions")}
						title={tr!("git.toolbar.more_actions")}
						on:click={|doc: &mut Document, ev: &mut stencil_ui::Event| {
							doc.emit(ev.current, ToolbarAction::MoreMenu(ev.current));
						}}><i:more/></button>
				</div>
				if has_repo && !state.extra.is_empty() {
					<div class="gb-grp gb-plugins" role="group" aria-label={tr!("prefs.plugins.plugins")}>
						for b in &state.extra, key = (b.plugin.clone(), b.id.clone()) {
							<button class="icon-btn gb-tb gb-plugin"
								data-plugin={b.plugin.as_str()} data-id={b.id.as_str()}
								aria-label={b.title.as_str()} title={b.title.as_str()}
								on:click={ToolbarAction::Plugin { plugin: b.plugin.clone(), id: b.id.clone() }}>
								<Icon props={tern_surface::icons::named(&b.icon).unwrap_or(Icon::Puzzle)}/>
							</button>
						}
					</div>
				}
				if state.maintenance {
					<div class="gb-tb-busy" role="status">
						<span class="gb-working">{tr!("git.toolbar.optimizing")}</span>
					</div>
				}
			</div>
		);
	}
}

/// Runs `f` with git block `id`'s repository, from that block.
fn act(app: &mut Tern, id: u64, f: impl FnOnce(&mut Tern, &Origin)) {
	if let Some(origin) = Origin::block(app, id) {
		f(app, &origin);
	}
}

/// Handles a [`ToolbarAction`] for git block `id`.
fn on_action(app: &mut Tern, id: u64, action: &ToolbarAction) {
	match action {
		ToolbarAction::Back => super::back(app, id),
		ToolbarAction::Branches => act(app, id, super::palette::branches),
		ToolbarAction::Fetch => act(app, id, |app, origin| {
			app.session.repos.fetch(&origin.root);
			app.render();
		}),
		ToolbarAction::Pull => act(app, id, |app, origin| {
			super::pull(app, origin, None);
			app.render();
		}),
		ToolbarAction::PullMenu(anchor) => pull_menu(app, id, *anchor),
		ToolbarAction::Push => act(app, id, |app, origin| {
			super::run(app, origin, Op::Push { force: false });
			app.render();
		}),
		ToolbarAction::Undo => act(app, id, undo),
		ToolbarAction::Redo => act(app, id, redo),
		ToolbarAction::NewBranch => act(app, id, new_branch),
		ToolbarAction::Stash => act(app, id, |app, origin| {
			super::run(app, origin, Op::Stash(None));
			app.render();
		}),
		ToolbarAction::PopStash => act(app, id, |app, origin| {
			super::run(app, origin, Op::StashPop(0));
			app.render();
		}),
		ToolbarAction::MoreMenu(anchor) => more_menu(app, id, *anchor),
		ToolbarAction::Plugin { plugin, id: button } => act(app, id, |app, origin| {
			let git = origin.plugin_input(app);
			plugins::git_entry(app, GitSpot::Toolbar, plugin, button, &git);
		}),
	}
}

/// Formats the Undo and Redo button tooltips for `repo`.
fn format_undo_tips(repo: Option<&RepoSession>) -> (String, String) {
	repo.map_or_else(
		|| (tr!("git.toolbar.undo").into_owned(), tr!("git.toolbar.redo").into_owned()),
		|r| {
			let guard = r.undo_guard();
			let undo_label = if guard.rebase_in_progress() && !r.undo.is_empty() {
				tr!("git.toolbar.undo_blocked_rebase").into_owned()
			} else {
				let base = r
					.undo_preview()
					.map_or_else(|| tr!("git.toolbar.undo"), std::borrow::Cow::Owned);
				if guard.allows_undo_redo() {
					super::titled(&base, crate::view::keymap::GitKey::Undo)
				} else {
					base.into_owned()
				}
			};
			let redo_label = if guard.rebase_in_progress() && !r.redo.is_empty() {
				tr!("git.toolbar.redo_blocked_rebase").into_owned()
			} else {
				let base = r
					.redo_preview()
					.map_or_else(|| tr!("git.toolbar.redo"), std::borrow::Cow::Owned);
				if guard.allows_undo_redo() {
					super::titled(&base, crate::view::keymap::GitKey::Redo)
				} else {
					base.into_owned()
				}
			};
			(undo_label, redo_label)
		},
	)
}

/// What git block `id`'s toolbar shows, reusing pre-formatted `undo_tip`.
fn tools_with_tips(app: &Tern, id: u64, undo_tip: (String, String)) -> Tools {
	let repo = super::repo(app, id);
	let head = repo.map(|r| match &r.snap.head {
		Head::Branch { name, .. } => (name.clone(), false),
		Head::Detached { oid } => (short(oid).to_owned(), true),
	});
	let ab = repo
		.and_then(|r| r.snap.branches.iter().find(|b| b.current))
		.map_or_default(|b| (b.ahead, b.behind));
	let busy = repo.map_or_default(sync_running);
	let maintenance = repo.is_some_and(RepoSession::maintenance_pending);
	let undo = repo.map_or_default(|r| (r.can_undo(), r.can_redo()));
	let back = app
		.session
		.pane(id)
		.and_then(|p| p.git()?.back.last())
		.map(|root| {
			root
				.file_name()
				.map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned())
		});
	let ready = repo.is_some_and(|r| r.ready);
	let pull_mode = app.session.settings.git.pull_mode;
	let labels = app.session.settings.git.show_toolbar_labels;
	let extra = app.plugins.git_entries(GitSpot::Toolbar).to_vec();
	Tools { back, head, ab, pull_mode, labels, ready, busy, maintenance, undo, undo_tip, extra }
}

/// Whether this repository's fetch, pull and push controls are busy, in that
/// order.
pub(super) fn sync_running(repo: &RepoSession) -> (bool, bool, bool) {
	let (mut fetch, mut pull, mut push) = (false, false, false);
	for p in &repo.running {
		match repo.pending_kind(p.ticket) {
			Some(PendingKind::Fetch) => fetch = true,
			Some(PendingKind::Pull) => pull = true,
			Some(PendingKind::Push | PendingKind::PushTag | PendingKind::CommitAndPush) => {
				push = true;
			},
			_ => {},
		}
	}
	(fetch, pull, push)
}

/// Syncs git block `id`'s branch, counts and states.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId) {
	let _span = tracing::trace_span!("git_toolbar_sync", id).entered();
	let mounted = !app.ui.children(host).is_empty();
	let i18n_rev = stencil_i18n::revision();
	let keymap_rev = crate::view::keymap::revision();
	let pull_mode = app.session.settings.git.pull_mode;
	let labels = app.session.settings.git.show_toolbar_labels;
	let back_sig = hash_back(app.session.pane(id).and_then(|p| p.git()?.back.last()));
	let extra_sig = hash_extra(app.plugins.git_entries(GitSpot::Toolbar));
	let (has_repo, repo_version, ready, busy, maintenance, undo_len, redo_len, undo_guard) = {
		let repo = super::repo(app, id);
		(
			repo.is_some(),
			repo.map(|r| r.version),
			repo.is_some_and(|r| r.ready),
			repo.map_or_default(sync_running),
			repo.is_some_and(RepoSession::maintenance_pending),
			repo.map_or(0, |r| r.undo.len()),
			repo.map_or(0, |r| r.redo.len()),
			repo.map_or_default(RepoSession::undo_guard),
		)
	};
	let unchanged = mounted
		&& super::view(app, id).is_some_and(|view| {
			let repo = super::repo(app, id);
			let undo_top = repo.and_then(|r| r.undo.last());
			let redo_top = repo.and_then(|r| r.redo.last());
			view.toolbar.last.as_ref().is_some_and(|last| {
				last.host == host
					&& last.repo_version == repo_version
					&& last.ready == ready
					&& last.busy == busy
					&& last.maintenance == maintenance
					&& last.undo_len == undo_len
					&& last.redo_len == redo_len
					&& last.undo_guard == undo_guard
					&& last.undo_top.as_ref() == undo_top
					&& last.redo_top.as_ref() == redo_top
					&& last.back_sig == back_sig
					&& last.pull_mode == pull_mode
					&& last.labels == labels
					&& last.extra_sig == extra_sig
					&& last.i18n_rev == i18n_rev
					&& last.keymap_rev == keymap_rev
			})
		});
	if unchanged {
		return;
	}
	let (undo_top_clone, redo_top_clone) = {
		let repo = super::repo(app, id);
		(repo.and_then(|r| r.undo.last().cloned()), repo.and_then(|r| r.redo.last().cloned()))
	};
	let cached_tip = super::view(app, id).and_then(|view| {
		let (key, tips) = view.toolbar.undo_tip_cache.as_ref()?;
		(key.has_repo == has_repo
			&& key.undo_len == undo_len
			&& key.redo_len == redo_len
			&& key.undo_guard == undo_guard
			&& key.undo_top == undo_top_clone
			&& key.redo_top == redo_top_clone
			&& key.i18n_rev == i18n_rev
			&& key.keymap_rev == keymap_rev)
			.then(|| tips.clone())
	});
	let undo_tip = if let Some(tips) = cached_tip {
		tips
	} else {
		let tips = format_undo_tips(super::repo(app, id));
		if let Some(view) = super::view_mut(app, id) {
			view.toolbar.undo_tip_cache = Some((
				UndoTipKey {
					has_repo,
					undo_len,
					redo_len,
					undo_guard,
					undo_top: undo_top_clone.clone(),
					redo_top: redo_top_clone.clone(),
					i18n_rev,
					keymap_rev: keymap_rev.clone(),
				},
				tips.clone(),
			));
		}
		tips
	};
	let next = tools_with_tips(app, id, undo_tip);
	let sync_key = SyncKey {
		host,
		repo_version,
		ready,
		busy,
		maintenance,
		undo_len,
		redo_len,
		undo_guard,
		undo_top: undo_top_clone,
		redo_top: redo_top_clone,
		back_sig,
		pull_mode,
		labels,
		extra_sig,
		i18n_rev,
		keymap_rev: keymap_rev.clone(),
	};
	let mut should_render = true;
	if let Some(view) = super::view_mut(app, id) {
		view.toolbar.last = Some(sync_key);
		if mounted
			&& view.toolbar.last_rendered.as_ref().is_some_and(|r| {
				r.host == host
					&& r.i18n_rev == i18n_rev
					&& r.keymap_rev == keymap_rev
					&& r.tools == next
			}) {
			should_render = false;
		} else {
			view.toolbar.last_rendered =
				Some(RenderedKey { host, tools: next.clone(), i18n_rev, keymap_rev });
		}
	}
	if !should_render {
		return;
	}
	ui!(retain &mut app.ui, host =>
		<ToolbarView props={next} on:action={move |doc, _, action: &ToolbarAction| {
			let action = action.clone();
			crate::view::defer(doc, move |app| on_action(app, id, &action));
			true
		}}/>
	);
}

/// Undoes the newest recorded operation in `origin`'s repository.
pub fn undo(app: &mut Tern, origin: &Origin) {
	app.session
		.repos
		.with(&origin.root, |repo, notes| repo.undo(notes));
	app.render();
}

/// Redoes the newest undone operation in `origin`'s repository.
pub fn redo(app: &mut Tern, origin: &Origin) {
	app.session
		.repos
		.with(&origin.root, |repo, notes| repo.redo(notes));
	app.render();
}

/// Opens the non-blocking inline new-branch prompt (on desktop git blocks) or
/// falls back to the new-branch dialog at `HEAD` (or the selected commit).
pub fn new_branch(app: &mut Tern, origin: &Origin) {
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let at = repo.sel.commit().map(str::to_owned);
	super::prompt::open(app, origin, super::prompt::PromptRequest::create_branch(at));
}

/// Git block `id`'s pull-mode menu: pulls with the picked mode and
/// remembers it.
fn pull_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let current = app.session.settings.git.pull_mode;
	let items = PullMode::ALL
		.into_iter()
		.map(|mode| {
			let origin = origin.clone();
			MenuItem::new(mode.label())
				.checked(mode == current)
				.on_click(move |doc| {
					let origin = origin.clone();
					crate::view::defer(doc, move |app| {
						app.session.settings.git.pull_mode = mode;
						app.session.save_settings();
						super::pull(app, &origin, Some(mode));
						app.render();
					});
				})
		})
		.collect();
	menus::toggle_below(app, anchor, items);
}

/// Git block `id`'s more actions: fetch, new branch, stash, add remote,
/// LFS operations, the repository in a terminal or an external editor, the
/// staged changes.
fn more_menu(app: &mut Tern, id: u64, anchor: NodeId) {
	let Some(origin) = Origin::block(app, id) else {
		return;
	};
	let o = origin.clone();
	let mut items = vec![
		MenuItem::new(tr!("git.toolbar.fetch_all_remotes"))
			.lead(Icon::Fetch)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					app.session.repos.fetch(&o.root);
					app.render();
				});
			}),
	];
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.create_branch"))
			.lead(Icon::Branch)
			.sub(crate::view::menus::chord(&crate::view::keymap::shown_caps(
				&crate::view::keymap::Action::Git(crate::view::keymap::GitKey::NewBranch),
			)))
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| new_branch(app, &o));
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.stash_changes"))
			.lead(Icon::Stash)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::run(app, &o, Op::Stash(None));
					app.render();
				});
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.add_remote"))
			.lead(Icon::Globe)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| super::dialog::open(app, &o, Form::AddRemote));
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.clean_up_branches"))
			.lead(Icon::Trash)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::dialog::open(app, &o, Form::BranchCleanup);
				});
			}),
	);
	let shallow = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(|r| r.snap.shallow);
	if shallow {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.toolbar.deepen_history"))
				.lead(Icon::Download)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::Deepen(50));
						app.render();
					});
				}),
		);
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.toolbar.unshallow_repository"))
				.lead(Icon::Download)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::Unshallow);
						app.render();
					});
				}),
		);
	}
	items.push(MenuItem::separator());
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.add_submodule"))
			.lead(Icon::Layers)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| super::dialog::open(app, &o, Form::AddSubmodule));
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.update_submodules"))
			.lead(Icon::Download)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::run(app, &o, Op::SubmoduleUpdate {
						path:      None,
						init:      true,
						recursive: true,
					});
					app.render();
				});
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.sync_submodules"))
			.lead(Icon::Refresh)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::run(app, &o, Op::SubmoduleSync(None));
					app.render();
				});
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.add_worktree"))
			.lead(Icon::Folder)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::dialog::open(app, &o, Form::AddWorktree { target: None });
				});
			}),
	);
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.prune_worktrees"))
			.lead(Icon::Trash)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					super::run(app, &o, Op::WorktreePrune);
					app.render();
				});
			}),
	);
	items.push(MenuItem::separator());
	let labels_on = app.session.settings.git.show_toolbar_labels;
	items.push(
		MenuItem::new(tr!("git.toolbar.show_button_labels"))
			.lead(if labels_on { Icon::Check } else { Icon::List })
			.on_click(|doc| {
				crate::view::defer(doc, |app| {
					app.session.settings.git.show_toolbar_labels =
						!app.session.settings.git.show_toolbar_labels;
					app.session.save_settings();
					app.render();
				});
			}),
	);
	let bottom =
		app.session.settings.git.inspector_dock == stencil_git::settings::InspectorDock::Bottom;
	items.push(
		MenuItem::new(if bottom {
			tr!("git.toolbar.dock_details_right")
		} else {
			tr!("git.toolbar.dock_details_bottom")
		})
		.lead(Icon::Split)
		.on_click(|doc| {
			crate::view::defer(doc, |app| {
				let dock = &mut app.session.settings.git.inspector_dock;
				*dock = match *dock {
					stencil_git::settings::InspectorDock::Right => {
						stencil_git::settings::InspectorDock::Bottom
					},
					stencil_git::settings::InspectorDock::Bottom => {
						stencil_git::settings::InspectorDock::Right
					},
				};
				app.session.save_settings();
				app.render();
			});
		}),
	);
	items.push(MenuItem::separator());
	for lfs in LfsOp::ALL {
		let o = origin.clone();
		items.push(
			MenuItem::new(format!("LFS {}", lfs.as_str()))
				.lead(Icon::Database)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| {
						super::run(app, &o, Op::Lfs(lfs));
						app.render();
					});
				}),
		);
	}
	items.push(MenuItem::separator());
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.palette.perform_repo_maintenance"))
			.lead(Icon::Wrench)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| {
					let can_run = app
						.session
						.repos
						.get(&o.root)
						.is_some_and(|repo| repo.ready && !repo.maintenance_pending());
					if can_run {
						app.session.repos.notes.push(
							stencil_git::notes::Level::Info,
							tr!("git.palette.running_repo_maintenance"),
							tr!("git.palette.optimizing_repo_detail"),
						);
						super::run(app, &o, Op::Maintenance);
						app.render();
					}
				});
			}),
	);
	items.push(MenuItem::separator());
	let o = origin.clone();
	items.push(
		MenuItem::new(tr!("git.toolbar.open_terminal_here"))
			.lead(Icon::Terminal)
			.on_click(move |doc| {
				let o = o.clone();
				crate::view::defer(doc, move |app| menus::external_terminal(app, &o, None));
			}),
	);
	#[cfg(desktop)]
	if menus::here(&origin) {
		let o = origin.clone();
		items.push(
			MenuItem::new(tr!("git.toolbar.open_in_external_editor"))
				.lead(Icon::Open)
				.on_click(move |doc| {
					let o = o.clone();
					crate::view::defer(doc, move |app| menus::external_editor(app, &o, None));
				}),
		);
	}
	let staged = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(|r| r.snap.working.staged().next().is_some());
	if staged {
		items.push(
			MenuItem::new(tr!("git.toolbar.view_staged_changes"))
				.lead(Icon::Diff)
				.on_click(move |doc| {
					let origin = origin.clone();
					crate::view::defer(doc, move |app| {
						app.session
							.repos
							.with(&origin.root, |repo, _| repo.select_wip());
						super::changes::show(app, &origin);
						app.render();
					});
				}),
		);
	}
	menus::toggle_below(app, anchor, items);
}

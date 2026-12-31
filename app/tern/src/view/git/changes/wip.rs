//! The working tree: unstaged and staged changes.
//!
//! Unstaged offers Stage all (Stage selected for checked rows) and Staged
//! offers Unstage all. Rows carry a checkbox (unstaged), the
//! status pill and hover actions (Stage / discard, Unstage). An operation
//! in progress (merge, rebase…) shows as a banner with its conflicts; a
//! clean tree shows a calm empty state. The composer sits under the lists
//! ([`super::composer`]).

use std::hash::{Hash, Hasher};

use stencil_git::{
	model::{Change, Operation, Scope, Working, Worktree, WorktreeKind},
	ops::Op,
	repo::{Only, RepoSession},
	repos::Place,
};
use stencil_i18n::tr;
use stencil_kit::Empty;
use stencil_ui::{Document, NodeId, Tag, ui};
use tern_icons::Icon;

use super::files::{self, Entry, ListKind, Pick, Sheet};
use crate::view::{
	Tern,
	git::{self, Origin, dialog, dialog::Form, fmt},
	touch::{self, Haptic},
};

/// Actions emitted by working-tree header, section, and staging controls.
#[derive(Clone)]
enum WipAction {
	OpenStash(Origin),
	OpenAiStage(Origin),
	PhoneAiStage(Sheet),
	DismissAiStage(Sheet),
	UndoAiStage(Sheet),
	ReviewCheckout(Place),
	Run(Origin, Op),
	RunHaptic(Origin, Op),
}

fn on_wip_action(doc: &mut Document, node: NodeId) {
	doc.on_action::<WipAction>(node, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
}

fn handle_action(app: &mut Tern, act: &WipAction) -> bool {
	match act {
		WipAction::OpenStash(origin) => dialog::open(app, origin, Form::Stash),
		WipAction::OpenAiStage(origin) => dialog::open(app, origin, Form::AiStage),
		WipAction::PhoneAiStage(sheet) => super::sheets::ai_stage(app, *sheet),
		WipAction::DismissAiStage(sheet) => {
			if let Some(origin) = sheet.origin(app) {
				app.session
					.repos
					.with(&origin.root, |repo, _| repo.dismiss_ai_stage());
			}
			app.render();
		},
		WipAction::UndoAiStage(sheet) => {
			if let Some(origin) = sheet.origin(app) {
				app.session.repos.with(&origin.root, |repo, notes| {
					repo.undo(notes);
					repo.dismiss_ai_stage();
				});
			}
			touch::haptic(app, Haptic::Light);
			app.render();
		},
		WipAction::ReviewCheckout(root) => {
			// The rows stand in the Files pane: its presses leave the review
			// open, as they do a file's diff.
			crate::view::glimpse::set_invoker(app, app.tree.root);
			git::review::open(app, root, None);
		},
		WipAction::Run(origin, op) => {
			git::run(app, origin, op.clone());
			app.render();
		},
		WipAction::RunHaptic(origin, op) => {
			git::run(app, origin, op.clone());
			touch::haptic(app, Haptic::Medium);
			app.render();
		},
	}
	true
}

/// What the working-tree frame shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WipFrame {
	/// Fingerprint of the status.
	status:     u64,
	/// Checked paths.
	checked:    usize,
	/// The kind of change each list shows alone.
	only:       Only,
	/// The operation in progress.
	op:         Option<Operation>,
	/// Files as a tree.
	tree:       bool,
	/// Whether an AI staging banner is present and still blocks Stage.
	stage_busy: Option<bool>,
	/// Fingerprint of the dirty ovnfs checkout rows, only in Files › Changes.
	checkouts:  Option<u64>,
	/// A clean tree's next step: commits ahead of the upstream (`None`
	/// without one), and whether there is a remote to fetch.
	next:       Option<(Option<u32>, bool)>,
}

/// A cheap fingerprint of `working` (paths, renames and both sides).
pub(in crate::view::git) fn fingerprint(working: &Working) -> u64 {
	let mut h = stencil_hash::hasher();
	for f in &working.files {
		f.path.hash(&mut h);
		f.old_path.hash(&mut h);
		f.staged.hash(&mut h);
		f.unstaged.hash(&mut h);
		f.staged_stat.hash(&mut h);
		f.unstaged_stat.hash(&mut h);
	}
	working.files.len().hash(&mut h);
	h.finish()
}

/// The working-tree frame, including related checkouts in the Files pane.
pub fn frame(repo: &RepoSession, tree: bool, sheet: Sheet) -> WipFrame {
	let working = &repo.snap.working;
	let mut checkouts = None;
	if sheet == Sheet::Changes {
		for w in dirty_checkouts(repo) {
			(&w.path, &w.name, w.changes).hash(checkouts.get_or_insert_with(stencil_hash::hasher));
		}
	}
	WipFrame {
		status: fingerprint(working),
		checked: repo.checked.len(),
		only: repo.only,
		op: repo.snap.operation.clone(),
		tree,
		next: (!working.is_dirty()).then(|| {
			let snap = &repo.snap;
			let ahead = snap
				.branches
				.iter()
				.find(|b| b.current && b.upstream.is_some())
				.map(|b| b.ahead);
			(ahead, !snap.remotes.is_empty())
		}),
		stage_busy: repo.staging.as_ref().map(|s| s.done.is_none()),
		checkouts: checkouts.map(|h| h.finish()),
	}
}

fn dirty_checkouts(repo: &RepoSession) -> impl Iterator<Item = &Worktree> {
	repo
		.snap
		.worktrees
		.iter()
		.filter(|w| w.kind == WorktreeKind::Checkout && w.changes > 0)
}

/// Mounts the working tree's lists into `sheet`'s body and its header
/// buttons into `acts`.
pub fn mount(app: &mut Tern, sheet: Sheet, acts: NodeId, f: &WipFrame) {
	let (Some(origin), Some(scroll)) = (sheet.origin(app), sheet.panel(app).map(|p| p.lists.scroll))
	else {
		return;
	};
	let Some(repo) = app.session.repos.get(&origin.root) else {
		return;
	};
	let working = &repo.snap.working;
	let unstaged_all: Vec<Entry> = working
		.files
		.iter()
		.filter_map(|w| w.unstaged.map(|c| Entry::working(w, c, w.unstaged_stat)))
		.collect();
	let staged_all: Vec<Entry> = working
		.files
		.iter()
		.filter_map(|w| w.staged.map(|c| Entry::working(w, c, w.staged_stat)))
		.collect();
	let dirty = working.is_dirty();
	let phone = crate::view::phone::on(app);
	let checked = (!phone && f.checked > 0).then(|| repo.checked.iter().cloned().collect());

	let unstaged_n = unstaged_all.len();
	let staged_n = staged_all.len();
	let mut specs = Vec::with_capacity(8);
	let compact_clean = !dirty && !phone && f.checkouts.is_some();
	if dirty && phone {
		specs.push(("tools", Tag::Div));
	}
	if f.op.is_some() {
		specs.push(("op", Tag::Section));
	}
	if f.stage_busy.is_some() {
		specs.push(("staging", Tag::Section));
	}
	if dirty {
		specs.push(("unstaged", Tag::Section));
		if unstaged_n > 0 {
			specs.push(("unstaged_list", Tag::Div));
		}
		specs.push(("staged", Tag::Section));
		if staged_n > 0 {
			specs.push(("staged_list", Tag::Div));
		}
	} else if phone {
		specs.push(("clean", Tag::Div));
	} else if !compact_clean {
		specs.push(("empty", Tag::Div));
	}
	if f.checkouts.is_some() {
		specs.push(("checkouts", Tag::Section));
	}

	on_wip_action(&mut app.ui, scroll);
	let mut slots = super::reconcile_slots(&mut app.ui, scroll, &specs).into_iter();
	if f.checkouts.is_some() {
		let slot = slots.next_back().expect("checkouts section");
		mount_checkouts(&mut app.ui, slot, &origin.root, repo, compact_clean);
	}
	let mut next_slot = || slots.next().expect("working tree section");

	if dirty && !phone {
		let act_slots = super::reconcile_slots(&mut app.ui, acts, &[
			("wip_mode", Tag::Div),
			("wip_stash", Tag::Button),
		]);
		files::mount_mode(app, act_slots[0], true);
		let stash_btn = act_slots[1];
		on_wip_action(&mut app.ui, stash_btn);
		ui!(patch &mut app.ui, stash_btn =>
			<button class="icon-btn" title={tr!("git.changes_wip.stash_changes")}
				aria-label={tr!("git.changes_wip.stash_changes_2")}
				on:click={WipAction::OpenStash(origin.clone())}><i:stash/></button>
		);
	} else {
		super::reconcile_slots(&mut app.ui, acts, &[]);
	}

	if dirty && phone {
		let s = next_slot();
		super::phone::tools(app, sheet, s, unstaged_n + staged_n);
	}
	if let Some(op) = &f.op {
		let s = next_slot();
		mount_operation(app, s, op);
	}
	if f.stage_busy.is_some() {
		let card = next_slot();
		if let Some(panel) = sheet.panel_mut(app) {
			panel.staging = Some(card);
		}
	}
	if !dirty && phone {
		let s = next_slot();
		super::phone::clean(app, sheet, s, f.next);
		return;
	}
	if !dirty {
		if compact_clean {
			return;
		}
		let s = next_slot();
		let props = Empty::default()
			.icon(Icon::Check)
			.title(tr!("git.changes_wip.working_tree_clean"))
			.body(tr!("git.changes_wip.nothing_to_commit_edits_new_files"))
			.skin(stencil_kit::EmptySkin {
				root: "ki-empty",
				icon: "ring",
				title: "t",
				body: "s",
				..Default::default()
			});
		ui!(patch &mut app.ui, s => <div><Empty props={props}/></div>);
		return;
	}

	// Unstaged.
	let unstaged_sec = next_slot();
	let only_unstaged = f.only.unstaged;
	let ai_busy = f.stage_busy == Some(true);
	let phone_stage = (phone && unstaged_n > 0).then(|| match only_unstaged {
		Some(kind) => {
			let paths: Vec<_> = unstaged_all
				.iter()
				.filter(|e| e.change == Some(kind))
				.map(|e| e.path.clone())
				.collect();
			let count = paths.len();
			let label = kind.label();
			(
				Op::Stage(paths),
				tr!("git.changes_wip.stage_count_label", count = count, label = &label),
				tr!("git.changes_wip.stage_every_label_file", label = &label),
			)
		},
		None => (
			Op::StageAll,
			tr!("git.changes_wip.stage_all").into_owned(),
			tr!("git.changes_wip.stage_every_change").into_owned(),
		),
	});
	let stat = if phone {
		None
	} else {
		files::line_totals(&unstaged_all)
	};
	let mut unstaged_lines = None;
	let mut unstaged_counts = None;
	let checked_k = f.checked;
	ui!(patch &mut app.ui, unstaged_sec =>
		<section class="ki-sec ki-group">
		<div class="ki-ghead">
			<span class="ki-gtitle">{tr!("git.changes_wip.unstaged")}</span>
			<span class="ki-fn">{unstaged_n.to_string()}</span>
			<span class="grow"/>
			<span class="ki-gtools">
				if let Some(checked) = checked {
					<button class="btn sm on" on:click={WipAction::Run(origin.clone(), Op::Stage(checked))}>
						<i:plus/>{tr!("git.changes_wip.stage_selected_k", k = checked_k)}
					</button>
				} else if !phone && unstaged_n > 0 {
					<button class="btn sm ki-stage-all" on:click={WipAction::Run(origin.clone(), Op::StageAll)}>
						{tr!("git.changes_wip.stage_all")}
					</button>
				}
				if let Some((stage_op, stage_label, stage_title)) = phone_stage {
					<button class="kp-pill ai tp-press tp-btn" disabled={ai_busy}
						title={tr!("git.changes_wip.stage_only_the_changes_a_description")}
						on:click={WipAction::PhoneAiStage(sheet)}>
						<i:sparkle/>{tr!("git.changes_wip.ai_stage")}
					</button>
					<button class="btn sm tint kp-pill tp-press tp-btn" title={stage_title}
						on:click={WipAction::RunHaptic(origin.clone(), stage_op)}>
						{stage_label}
					</button>
				} else if unstaged_n > 0 {
					<button class="icon-btn ki-aistage" disabled={ai_busy}
						title={tr!("git.changes_wip.ai_stage_stage_only_the_changes")}
						aria-label={tr!("git.changes_wip.ai_stage")}
						on:click={WipAction::OpenAiStage(origin.clone())}>
						<i:wand/>
					</button>
					if stat.is_some() {
						<span ref={&mut unstaged_lines} class="ki-lines"/>
					}
				}
			</span>
		</div>
		if phone {
			if unstaged_n > 0 {
				<div ref={&mut unstaged_counts} class="ki-counts"/>
			} else {
				<div class="ki-counts"><span class="ki-none">{tr!("git.changes_wip.no_unstaged_changes")}</span></div>
			}
		}
		</section>
	);
	if let (Some(node), Some(stat)) = (unstaged_lines, stat) {
		files::patch_line_totals(&mut app.ui, node, stat);
	}
	if let Some(counts_slot) = unstaged_counts {
		let pick = Pick { root: origin.root.clone(), scope: Scope::Unstaged, only: only_unstaged };
		files::mount_counts(app, counts_slot, &unstaged_all, Some(&pick));
	}
	if unstaged_n > 0 {
		let unstaged = narrow(unstaged_all, only_unstaged.filter(|_| phone));
		let list_slot = next_slot();
		files::mount(app, sheet, list_slot, ListKind::Unstaged, unstaged);
	}

	// Staged.
	let staged_sec = next_slot();
	let only_staged = f.only.staged;
	let staged = narrow(staged_all.clone(), only_staged);
	let (unstage_op, unstage_label, unstage_title) = match only_staged {
		Some(kind) => {
			let label = kind.label();
			(
				Op::Unstage(staged.iter().map(|e| e.path.clone()).collect()),
				tr!("git.changes_wip.unstage_count_label", count = staged.len(), label = &label),
				tr!("git.changes_wip.unstage_every_label_file", label = &label),
			)
		},
		None => (
			Op::UnstageAll,
			tr!("git.changes_wip.unstage_all").into_owned(),
			tr!("git.changes_wip.unstage_everything").into_owned(),
		),
	};
	let mut staged_counts = None;
	ui!(patch &mut app.ui, staged_sec =>
		<section class="ki-sec ki-group staged">
		<div class="ki-ghead">
			<span class="ki-gtitle">{tr!("git.changes_wip.staged")}</span>
			<span class="ki-fn">{staged_n.to_string()}</span>
			<span class="grow"/>
			<span class="ki-gtools">
				if staged_n > 0 {
					<button class="btn sm kp-pill tp-press tp-btn" title={unstage_title}
						on:click={WipAction::RunHaptic(origin.clone(), unstage_op)}>
						{unstage_label}
					</button>
				}
			</span>
		</div>
		if staged_n > 0 {
			<div ref={&mut staged_counts} class="ki-counts"/>
		} else {
			<div class="ki-counts"><span class="ki-none">{tr!("git.changes_wip.stage_files_to_include_them_in")}</span></div>
		}
		</section>
	);
	if let Some(counts_slot) = staged_counts {
		let pick = Pick { root: origin.root.clone(), scope: Scope::Staged, only: only_staged };
		files::mount_counts(app, counts_slot, &staged_all, Some(&pick));
	}
	if staged_n > 0 {
		let list_slot = next_slot();
		files::mount(app, sheet, list_slot, ListKind::Staged, staged);
	}
}

fn mount_checkouts(
	doc: &mut Document,
	slot: NodeId,
	root: &Place,
	repo: &RepoSession,
	clean: bool,
) {
	let icon = git::ref_label::CHECKOUT;
	ui!(patch doc, slot =>
		<section class="ki-sec ki-group ki-checkouts" class:compact={clean}>
			if clean {
				<div class="ki-clean-note">{tr!("git.changes_wip.working_tree_clean")}</div>
			}
			<div class="ki-ghead"><span class="ki-gtitle">{tr!("git.changes_wip.checkouts")}</span></div>
			for w in dirty_checkouts(repo), key = w.path.clone() {
				<button class="ki-row" type="button"
					aria-label={format!("{} · {}", w.name,
						tr!("git.pages.count_plural_one_changed_file_other", count = w.changes))}
					on:click={WipAction::ReviewCheckout(root.at(w.path.clone()))}>
					<i:{icon}/>
					<span class="ki-name">{w.name.as_str()}</span>
					<span class="ki-fn">{w.changes.to_string()}</span>
					<i:chev-r/>
				</button>
			}
		</section>
	);
}

/// `entries` as a list showing only `only` changes shows them (`None`:
/// all of them).
fn narrow(mut entries: Vec<Entry>, only: Option<Change>) -> Vec<Entry> {
	if let Some(kind) = only {
		entries.retain(|e| e.change == Some(kind));
	}
	entries
}

/// The same retained banner shows progress with Cancel, then the outcome
/// with Dismiss. Progress changes do not rebuild either file list.
pub fn sync_staging(app: &mut Tern, sheet: Sheet) {
	let Some(card) = sheet.panel(app).and_then(|p| p.staging) else {
		return;
	};
	let Some(root) = sheet.root(app) else { return };
	let Some(s) = app
		.session
		.repos
		.get(&root)
		.and_then(|repo| repo.staging.as_ref())
	else {
		return;
	};
	let quoted = format!("\u{201c}{}\u{201d}", s.instruction);
	let running = s.done.is_none();
	let ok = matches!(&s.done, Some(Ok(_)));
	let err = matches!(&s.done, Some(Err(_)));
	let show_undo =
		matches!(&s.done, Some(Ok(outcome)) if outcome.any()) && crate::view::phone::on(app);
	let (title_text, sub_text) = match &s.done {
		None => {
			(tr!("git.changes_wip.staging_with_ai_quoted", quoted = &quoted), s.progress.as_str())
		},
		Some(Ok(outcome)) => (outcome.message(&s.instruction), quoted.as_str()),
		Some(Err(error)) => (tr!("git.changes_wip.ai_staging_failed").into_owned(), error.as_str()),
	};
	let (close_title, close_aria) = if running {
		(
			tr!("git.changes_wip.cancel").into_owned(),
			tr!("git.changes_wip.cancel_ai_staging").into_owned(),
		)
	} else {
		let d = tr!("git.changes_wip.dismiss").into_owned();
		(d.clone(), d)
	};
	ui!(patch &mut app.ui, card =>
		<section class="ki-sec ki-ai" class:run={running} class:ok={ok} class:err={err}>
		<span class="ki-ai-ic">
			if running {
				<span class="ki-spin"/>
			} else if ok {
				<span class="ico-w"><i:wand/></span>
			} else {
				<span class="ico-w"><i:warn/></span>
			}
		</span>
		<div class="ki-ai-t">
			<div class="ttl">{title_text}</div>
			<div class="sub">{sub_text}</div>
		</div>
		if show_undo {
			<button class="kp-pill tp-press tp-btn" on:click={WipAction::UndoAiStage(sheet)}>
				{tr!("git.changes_wip.undo")}
			</button>
		}
		<button class="icon-btn" title={close_title} aria-label={close_aria}
			on:click={WipAction::DismissAiStage(sheet)}><i:x/></button>
		</section>
	);
}

/// The in-progress operation banner.
fn mount_operation(app: &mut Tern, slot: NodeId, op: &Operation) {
	let title = tr!("git.changes_wip.value_in_progress", value = fmt::capitalize(&op.kind.label()));
	let text = if op.conflicts.is_empty() {
		tr!("git.changes_wip.all_conflicts_resolved_commit_to_finish").into_owned()
	} else {
		tr!("git.changes_wip.count_to_resolve_stage_a_file", count = op.conflicts.len())
	};
	ui!(patch &mut app.ui, slot =>
		<section class="ki-sec ki-conf ki-op">
			<div class="ttl"><i:warn/>{title}</div>
			<div class="sub">{text}</div>
		</section>
	);
}

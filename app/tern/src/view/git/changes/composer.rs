//! The commit composer docked under the working-tree lists: a borderless
//! summary (with its 72-character countdown) and description (with
//! `Co-authored-by:` completion), then one action row — the ✦ Write it glyph
//! (compose with AI), the Amend glyph toggle, the GPG sign toggle, and the
//! Commit split button with its options menu (Commit, Stage all and commit,
//! Commit and push, Skip hooks `--no-verify`, Sign commit GPG, and Add
//! co-author; ⌘⏎ commits staged changes, ⇧⌘⏎ commits and pushes, from the
//! fields and from the file lists). An empty form's Commit writes the message
//! first. The summary is one line: a long one ends in an ellipsis at rest and
//! scrolls sideways under the caret while focused. The description grows with
//! its text to ten lines and scrolls past that. When the form keeps Commit
//! off, the note under the fields says why: nothing staged in a changed tree,
//! or no summary. A running Write it spins on the control that started it,
//! never on both: Commit when it generates an empty form's message, else
//! Write it. While git stopped in an operation, its own buttons ([`OpButton`])
//! stand above the row, or in its place for a merge.
//!
//! The fields share a draft across sheets. Prefill, AI and commit completion
//! start a new draft; ordinary model echoes leave the field's edit state alone.
//!
//! On the phone (git-changes-11, 12) it rests folded into a pill at the
//! foot of the Changes page, as omp's chat composer does: the draft's
//! summary (or "Commit summary…"), ✦ and the white Commit N, under a meter
//! line naming what is staged and what Amend would rewrite. A tap spreads it
//! over the keyboard into the card (summary with its count, description,
//! the ✦ Write it glyph, named Rewrite once there is a message, the Amend
//! glyph toggle, and the split Commit N | ⌄ with Commit and push); ⌄ or a
//! tap on the list folds it back, the draft kept. A commit folds it, and its
//! toast offers Push.

use stencil_git::{
	model::{
		CoAuthor, OperationKind, append_co_author_trailer, apply_co_author_completion,
		co_author_query, has_co_author, recent_authors,
	},
	ops::Op,
	repo::{AiAsk, AiState, PendingKind, RepoSession},
};
use stencil_i18n::tr;
use stencil_kit::{
	FieldAction, MenuItem, Segmented, SegmentedAction, SubmitPolicy, TextArea, TextAreaAction,
	TextField,
};
use stencil_ui::{
	Document, EditCommand, EventKind, InputEvent, Key, NodeId, PointerButton, Tag, ui,
};
use tern_icons::Icon;

use super::files::Sheet;
use crate::view::{
	Tern,
	git::{self, menus},
	keymap,
	touch::{self, Haptic},
};

/// The conventional subject length limit.
const LIMIT: usize = 72;

/// Maximum distinct repo authors gathered for `Co-authored-by:` suggestions.
const MAX_CO_AUTHORS: usize = 50;

/// Maximum inline `Co-authored-by:` completions displayed at once.
const MAX_INLINE_SUGGESTIONS: usize = 6;

/// Whether the working-tree composer commits staged files or creates a stash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ComposerMode {
	#[default]
	Commit,
	Stash,
}

/// Actions emitted by the composer's controls onto its root node.
#[derive(Clone)]
enum ComposerAction {
	Summary(Sheet, String),
	Body(Sheet, String),
	DismissAi(Sheet),
	AskAi(Sheet),
	ToggleAmend(Sheet),
	ToggleGpgSign(Sheet),
	SetMode(Sheet, ComposerMode),
	Commit(Sheet),
	Stash(Sheet),
	Options(Sheet, NodeId),
	PickCoAuthor(Sheet, CoAuthor),
	Spread(Sheet, bool),
	PhoneGo(Sheet),
	RunOp(Sheet, Op),
}

struct ScrollFoldSite;
struct CommitKeySite;

/// Active inline `Co-authored-by:` completion state for the description field.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CoAuthorSuggest {
	line_start: usize,
	line_end:   usize,
	items:      Vec<CoAuthor>,
	selected:   usize,
}

/// Cached recent repo author with pre-lowercased `"Name <email>"` search key.
struct CachedCoAuthor {
	author: CoAuthor,
	key:    String,
}

/// Interaction state owned by the mounted composer, never the draft.
struct Editing {
	/// Focus target for the sheet's commit shortcut.
	summary:          NodeId,
	/// Mounted description `<textarea>` input node.
	body:             NodeId,
	/// The phone pill's disclosure; desktop has no pill.
	spread:           Option<bool>,
	/// Commit vs Stash mode (desktop).
	mode:             ComposerMode,
	/// The empty form's Commit started Write it.
	by_commit:        bool,
	/// A running phone commit owes a completion toast.
	committing:       bool,
	/// Last observed `repo.composer.stamp`; a change clears inline completion.
	stamp:            u64,
	/// Active inline `Co-authored-by:` suggestions while typing in description.
	co_author:        Option<CoAuthorSuggest>,
	/// Monotonic revision bumped when `co_author` changes.
	co_rev:           u64,
	/// Cached recent co-authors keyed by `repo.history()`.
	co_authors_cache: Option<(u64, Vec<CachedCoAuthor>)>,
}

pub(super) fn summary(app: &Tern, sheet: Sheet) -> Option<NodeId> {
	let root = sheet.panel(app)?.composer?;
	Some(app.ui.state::<Editing>(root)?.summary)
}

fn on_composer_action(doc: &mut Document, node: NodeId) {
	doc.on_action::<ComposerAction>(node, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
}

fn handle_action(app: &mut Tern, act: &ComposerAction) -> bool {
	match act {
		ComposerAction::Summary(sheet, text) => typed_summary(app, *sheet, text),
		ComposerAction::Body(sheet, text) => typed_body(app, *sheet, text),
		ComposerAction::DismissAi(sheet) => {
			if let Some(origin) = sheet.origin(app) {
				app.session
					.repos
					.with(&origin.root, |repo, _| repo.dismiss_ai());
			}
			app.render();
		},
		ComposerAction::AskAi(sheet) => {
			let mode = current_mode(app, *sheet);
			if let Some(origin) = sheet.origin(app) {
				if mode == ComposerMode::Stash {
					app.session.repos.ask_ai_stash(&origin.root);
				} else {
					app.session.repos.ask_ai_compose(&origin.root);
				}
			}
			app.render();
		},
		ComposerAction::ToggleAmend(sheet) => {
			if let Some(origin) = sheet.origin(app) {
				app.session
					.repos
					.with(&origin.root, |repo, _| repo.toggle_amend());
			}
			app.render();
		},
		ComposerAction::ToggleGpgSign(sheet) => {
			let global_sign = app.session.settings.git.sign_commits_by_default;
			if let Some(origin) = sheet.origin(app) {
				app.session
					.repos
					.with(&origin.root, |repo, _| repo.toggle_gpg_sign(global_sign));
			}
			app.render();
		},
		ComposerAction::SetMode(sheet, mode) => {
			if let Some(root) = sheet.panel(app).and_then(|p| p.composer)
				&& let Some(edit) = app.ui.state_mut::<Editing>(root)
			{
				edit.mode = *mode;
				if *mode == ComposerMode::Stash && edit.co_author.take().is_some() {
					edit.co_rev = edit.co_rev.wrapping_add(1);
				}
			}
			sync(app, *sheet);
		},
		ComposerAction::Commit(sheet) => commit(app, *sheet, false),
		ComposerAction::Stash(sheet) => stash(app, *sheet),
		ComposerAction::Options(sheet, anchor) => options(app, *sheet, *anchor),
		ComposerAction::PickCoAuthor(sheet, author) => complete_co_author(app, *sheet, author),
		ComposerAction::Spread(sheet, open) => spread(app, *sheet, *open),
		ComposerAction::PhoneGo(sheet) => {
			let ready = sheet
				.repo(app)
				.is_some_and(|r| r.composer.amend || !r.composer.summary.trim().is_empty());
			if ready {
				commit(app, *sheet, false);
			} else {
				spread(app, *sheet, true);
			}
		},
		ComposerAction::RunOp(sheet, op) => {
			if let Some(origin) = sheet.origin(app) {
				git::run(app, &origin, op.clone());
			}
			app.render();
		},
	}
	true
}

/// Removes `sheet`'s composer (it shows another repository: the next sync
/// mounts a fresh one filled from it).
pub fn unmount(app: &mut Tern, sheet: Sheet) {
	if let Some(root) = sheet.panel_mut(app).and_then(|p| p.composer.take()) {
		app.ui.remove(root);
	}
}

/// Mounts, updates or removes `sheet`'s composer with its working-tree
/// frame.
pub fn sync(app: &mut Tern, sheet: Sheet) {
	if !super::shows_wip(app, sheet) {
		unmount(app, sheet);
		return;
	}
	let Some(place) = sheet.root(app) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let global_sign = app.session.settings.git.sign_commits_by_default;
	let Some(panel) = sheet.panel(app) else {
		return;
	};
	let (foot, scroll) = (panel.foot, panel.lists.scroll);
	let mut mounted = panel.composer;
	if let Some(root) = mounted
		&& app
			.ui
			.state::<Editing>(root)
			.is_some_and(|e| e.spread.is_some() != phone)
	{
		unmount(app, sheet);
		mounted = None;
	}
	let Some(repo) = app.session.repos.get(&place) else {
		return;
	};
	let doc = &mut app.ui;
	let root = mounted.unwrap_or_else(|| {
		let root = doc.create(Tag::Div);
		doc.append(foot, root);
		on_composer_action(doc, root);
		if phone {
			on_composer_action(doc, scroll);
			doc.bind_event::<ScrollFoldSite, _>(scroll, EventKind::PointerDown, move |doc, _| {
				doc.emit(scroll, ComposerAction::Spread(sheet, false))
			});
		} else {
			doc.bind_event::<CommitKeySite, _>(scroll, EventKind::KeyDown, move |doc, ev| {
				if !doc.contains(root) || ev.key != Some(Key::Enter) || ev.mods.alt {
					return;
				}
				let cmd = ev.mods.primary || ev.mods.secondary;
				if !cmd {
					return;
				}
				let shift = ev.mods.shift;
				ev.prevent();
				ev.stop();
				crate::view::defer(doc, move |app| {
					if super::shows_wip(app, sheet) {
						submit(app, sheet, shift);
					}
				});
			});
		}
		root
	});
	let busy = repo.running.iter().any(|p| {
		matches!(repo.pending_kind(p.ticket), Some(PendingKind::Commit | PendingKind::CommitAndPush))
	});
	let ai = compose_task(repo);
	let gpg_signed = repo.effective_gpg_sign(global_sign);
	let mut finished = false;
	let (spread, mode, by_commit, co_author, co_rev) =
		if let Some(edit) = doc.state_mut::<Editing>(root) {
			edit.by_commit &= matches!(ai, Some(AiState::Loading));
			finished = edit.committing && !busy;
			edit.committing = phone && busy;
			if edit.stamp != repo.composer.stamp {
				edit.stamp = repo.composer.stamp;
				if edit.co_author.take().is_some() {
					edit.co_rev = edit.co_rev.wrapping_add(1);
				}
			}
			(
				edit.spread,
				if phone {
					ComposerMode::Commit
				} else {
					edit.mode
				},
				edit.by_commit,
				edit.co_author.clone(),
				edit.co_rev,
			)
		} else {
			(phone.then_some(false), ComposerMode::Commit, false, None, 0)
		};
	let revision = (
		repo.version,
		repo.composer.stamp,
		repo.checked.len(),
		spread,
		mode,
		by_commit,
		gpg_signed,
		co_rev,
		stencil_i18n::revision(),
	);
	doc.memo::<Editing, _>(root, revision, |doc, root| {
		let (sum_node, body_node) = patch(
			doc,
			sheet,
			root,
			repo,
			spread,
			mode,
			busy,
			by_commit,
			gpg_signed,
			co_author.as_ref(),
		);
		if mounted.is_none() {
			let (summary, body) = bind_fields(doc, sheet, root, sum_node, body_node);
			doc.set_state(root, Editing {
				summary,
				body,
				spread,
				mode,
				by_commit,
				committing: phone && busy,
				stamp: repo.composer.stamp,
				co_author: None,
				co_rev: 0,
				co_authors_cache: None,
			});
		}
	});
	if mounted.is_none() {
		sheet
			.panel_mut(app)
			.expect("mounted composer panel")
			.composer = Some(root);
	}
	if finished {
		committed(app, sheet);
	}
}

/// A commit (or amend) ran on the phone: on success, the composer folds and
/// the plain "Committed abc1234" note becomes a toast offering Push; a
/// failure keeps the draft (its error toast says why).
fn committed(app: &mut Tern, sheet: Sheet) {
	let Some(place) = sheet.origin(app).map(|origin| origin.root) else {
		return;
	};
	let Some(commit) = app.session.out.take_commit_toast(&place) else {
		touch::haptic(app, Haptic::Error);
		return;
	};
	touch::haptic(app, Haptic::Success);
	spread(app, sheet, false);
	let Some(repo) = sheet.repo(app) else {
		return;
	};
	let branch = repo.snap.head.branch().unwrap_or("HEAD").to_owned();
	let verb = if commit.amend {
		tr!("git.changes_composer.amended")
	} else {
		tr!("git.changes_composer.committed")
	};
	let title = if commit.push == Some(true) {
		tr!("git.changes_composer.verb_and_pushed_to_branch", verb = &verb, branch = &branch)
	} else {
		tr!("git.changes_composer.verb_to_branch", verb = &verb, branch = &branch)
	};
	let sha = stencil_git::model::short(&commit.id);
	let subject = repo
		.snap
		.commits
		.first()
		.filter(|c| c.id == commit.id)
		.map_or("", |c| c.summary.as_str());
	let sub = format!("{sha} {subject}").trim().to_owned();
	if commit.push.is_some() {
		stencil_kit::toast_level(&mut app.ui, stencil_kit::ToastLevel::Success, &title, &sub);
		return;
	}
	stencil_kit::toast_action(
		&mut app.ui,
		stencil_kit::ToastLevel::Success,
		&title,
		&sub,
		&tr!("git.changes_composer.push"),
		"",
		move |doc| {
			crate::view::defer(doc, move |app| {
				if let Some(origin) = sheet.origin(app) {
					git::run(app, &origin, Op::Push { force: false });
				}
				touch::haptic(app, Haptic::Light);
				app.render();
			});
		},
	);
}

/// Spreads (`open`) or folds `sheet`'s phone composer; spreading focuses
/// the summary, the draft staying either way.
pub fn spread(app: &mut Tern, sheet: Sheet, open: bool) {
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	let Some(edit) = app.ui.state_mut::<Editing>(root) else {
		return;
	};
	if edit.spread != Some(!open) {
		return;
	}
	edit.spread = Some(open);
	let summary = edit.summary;
	sync(app, sheet);
	if open {
		app.ui.focus(summary);
	} else if app
		.ui
		.focused()
		.is_some_and(|f| app.ui.ancestors(f).any(|a| a == root))
	{
		app.ui.blur();
	}
}

/// Syncs every sheet's composer, so the others on the repository show what
/// was just typed in one.
pub(in crate::view::git) fn sync_every(app: &mut Tern) {
	let blocks = git::mounted(app).into_iter().map(Sheet::Block);
	for sheet in blocks.chain([Sheet::Changes]) {
		sync(app, sheet);
	}
}

fn compose_task(repo: &RepoSession) -> Option<&AiState> {
	repo
		.ai
		.as_ref()
		.filter(|a| matches!(a.task, AiAsk::Compose | AiAsk::StashMessage))
		.map(|a| &a.state)
}

/// Current mode (`Commit` vs `Stash`) of `sheet`'s composer. While git
/// stopped in an operation there is only Commit.
fn current_mode(app: &Tern, sheet: Sheet) -> ComposerMode {
	if sheet
		.repo(app)
		.is_some_and(|repo| repo.snap.operation.is_some())
	{
		return ComposerMode::Commit;
	}
	sheet
		.panel(app)
		.and_then(|p| p.composer)
		.and_then(|root| app.ui.state::<Editing>(root))
		.map_or(ComposerMode::Commit, |e| e.mode)
}

/// A button that ends or goes on with the operation git stopped in.
struct OpButton {
	/// What it says.
	label:  String,
	/// What it does.
	action: ComposerAction,
	/// It waits for the conflicts to be resolved.
	off:    bool,
	/// It throws the operation's work away.
	danger: bool,
}

/// The buttons of the operation `repo` stopped in.
fn op_buttons(repo: &RepoSession, sheet: Sheet) -> Option<Vec<OpButton>> {
	let op = repo.snap.operation.as_ref()?;
	let conflicts = !op.conflicts.is_empty();
	let run = |op| ComposerAction::RunOp(sheet, op);
	let go_on = |label, action| OpButton { label, action, off: conflicts, danger: false };
	let abort = |label| OpButton { label, action: run(Op::Abort), off: false, danger: true };
	Some(match op.kind {
		OperationKind::Merge => {
			let c = &repo.composer;
			// Continue takes git's own message, never the one written here.
			let commit = if c.amend || c.summary.trim().is_empty() {
				run(Op::Continue)
			} else {
				ComposerAction::Commit(sheet)
			};
			vec![
				go_on(tr!("git.merge.commit_and_merge").into_owned(), commit),
				abort(tr!("git.merge.abort_merge").into_owned()),
			]
		},
		OperationKind::Rebase => {
			let mut buttons =
				vec![go_on(tr!("git.merge.continue_rebase").into_owned(), run(Op::Continue))];
			// Skip resets the worktree: not over what was edited where the
			// rebase stopped for just that.
			if conflicts || !repo.snap.working.is_dirty() {
				buttons.push(OpButton {
					label:  tr!("git.merge.skip_commit").into_owned(),
					action: run(Op::Skip),
					off:    false,
					danger: false,
				});
			}
			buttons.push(abort(tr!("git.merge.abort_rebase").into_owned()));
			buttons
		},
		OperationKind::CherryPick | OperationKind::Revert => {
			let label = op.kind.label();
			vec![
				go_on(tr!("git.merge.continue_op", op = &label), run(Op::Continue)),
				abort(tr!("git.merge.abort_op", op = &label)),
			]
		},
	})
}

/// Patch directly from the repository. Neither the message nor the working
/// tree is copied into a second view model.
#[expect(
	clippy::too_many_arguments,
	reason = "renders directly from borrowed session + sheet state"
)]
fn patch(
	doc: &mut Document,
	sheet: Sheet,
	root: NodeId,
	repo: &RepoSession,
	spread: Option<bool>,
	mode: ComposerMode,
	busy: bool,
	by_commit: bool,
	gpg_signed: bool,
	co_author: Option<&CoAuthorSuggest>,
) -> (NodeId, NodeId) {
	let task = compose_task(repo);
	let c = &repo.composer;
	let phone = spread.is_some();
	let op_bar = (!phone).then(|| op_buttons(repo, sheet)).flatten();
	let in_conflict_op = op_bar.is_some();
	// A merge's own button commits it; a stopped rebase, cherry-pick or
	// revert can also take a commit of its own.
	let merging = in_conflict_op
		&& repo
			.snap
			.operation
			.as_ref()
			.is_some_and(|op| op.kind == OperationKind::Merge);
	let stashing = !phone && !in_conflict_op && mode == ComposerMode::Stash;
	let summary = c.summary.trim();
	let len = c.summary.trim_end().chars().count();
	let remaining = LIMIT as isize - len as isize;
	let staged = repo.snap.working.staged().count();
	let checked = repo.checked.len();
	let dirty = repo.snap.working.is_dirty();
	let generate = !stashing && empty_form(repo) && dirty;
	let ai = matches!(task, Some(AiState::Loading));
	let error = match task {
		Some(AiState::Failed(e)) => Some(e.as_str()),
		_ => None,
	};
	let ai_label = if stashing {
		tr!("git.changes_composer.write_stash_message")
	} else if phone && !summary.is_empty() {
		tr!("git.changes_composer.rewrite")
	} else {
		tr!("git.changes_composer.write_it")
	};
	let label = if stashing {
		if !dirty {
			tr!("git.changes_composer.nothing_to_stash").into_owned()
		} else if checked > 0 {
			tr!("git.changes_composer.stash_selected_count", count = checked)
		} else {
			tr!("git.changes_composer.stash_all").into_owned()
		}
	} else if busy {
		tr!("git.changes_composer.committing").into_owned()
	} else if by_commit {
		tr!("git.changes_composer.writing_message").into_owned()
	} else if generate {
		tr!("git.changes_composer.commit").into_owned()
	} else if c.amend {
		String::from(if phone {
			tr!("git.changes_composer.amend")
		} else {
			tr!("git.changes_composer.amend_commit")
		})
	} else if staged == 0 {
		tr!("git.changes_composer.nothing_to_commit").into_owned()
	} else if phone {
		tr!("git.changes_composer.commit_value", value = staged)
	} else {
		tr!("git.changes_composer.commit_count", count = staged)
	};
	let can = if stashing {
		dirty
	} else {
		repo.can_commit() || generate
	};
	let off = !can || busy || ai;
	let ai_off = if stashing {
		ai || !dirty
	} else {
		ai || (!generate && staged == 0 && !c.amend)
	};
	let chev_off = busy || ai;
	let why = if stashing || in_conflict_op || can || busy || ai {
		None
	} else if !c.amend && staged == 0 {
		dirty.then(|| tr!("git.changes_composer.stage_changes_to_commit_them"))
	} else {
		Some(tr!("git.changes_composer.add_a_summary_to_commit"))
	};
	let pushed = c.amend
		&& repo
			.snap
			.branches
			.iter()
			.any(|b| b.current && b.upstream.is_some() && b.ahead == 0);
	let rewrites = repo.snap.head.oid().filter(|_| pushed).map(|id| {
		tr!(
			"git.changes_composer.amending_sha_pushed_needs_a_force",
			sha = stencil_git::model::short(id)
		)
	});
	let rewrite_note = rewrites.as_ref().filter(|_| !phone && !stashing);
	let show_note = error.is_some()
		|| why.is_some()
		|| rewrite_note.is_some()
		|| (!stashing && (remaining < 0 || c.no_verify));

	let phone_meter = phone.then(|| {
		let staged_text = if staged == 0 {
			tr!("git.changes_composer.nothing_staged").into_owned()
		} else {
			let (added, removed) = repo
				.snap
				.working
				.files
				.iter()
				.filter_map(|f| f.staged_stat)
				.fold((0, 0), |(a, d), (fa, fd)| (a + fa, d + fd));
			tr!(
				"git.changes_composer.value_staged_value2_value3",
				value = staged,
				value2 = added,
				value3 = removed
			)
		};
		let amend = match (&rewrites, repo.snap.head.oid()) {
			(Some(rewrites), _) => rewrites.clone(),
			(None, Some(id)) if c.amend => tr!(
				"git.changes_composer.amending_sha_not_pushed_yet",
				sha = stencil_git::model::short(id)
			),
			_ => tr!("git.changes_composer.amend_off").into_owned(),
		};
		let pill_text = if summary.is_empty() {
			tr!("git.changes_composer.commit_summary")
		} else {
			std::borrow::Cow::Borrowed(summary)
		};
		let pill_label = if busy {
			tr!("git.changes_composer.committing").into_owned()
		} else if ai {
			tr!("git.changes_composer.writing").into_owned()
		} else if c.amend {
			tr!("git.changes_composer.amend").into_owned()
		} else if generate {
			tr!("git.changes_composer.commit").into_owned()
		} else {
			tr!("git.changes_composer.commit_value", value = staged)
		};
		(staged_text, amend, pushed, pill_text, pill_label)
	});

	let mut sum_node = NodeId::default();
	let mut body_node = NodeId::default();
	let mode_seg = (!phone && !in_conflict_op).then(|| {
		Segmented::default()
			.option("commit", tr!("git.changes_composer.commit"))
			.option("stash", tr!("git.dialog.stash"))
			.value(if stashing { "stash" } else { "commit" })
	});
	let sum_placeholder = if stashing {
		tr!("git.changes_composer.stash_message_placeholder")
	} else {
		tr!("git.changes_composer.summary")
	};

	ui!(patch doc, root =>
		<div class="ki-composer" class:kp-cm={phone} class:fold={spread == Some(false)} class:stash-mode={stashing}>
		if let Some(seg_props) = mode_seg {
			<div class="ki-cm-mode">
				<Segmented props={seg_props} class="ki-seg"
					aria-label={tr!("git.changes_composer.composer_mode")}
					on:action={move |doc, node, act: &SegmentedAction| {
						let SegmentedAction::Select(val) = act;
						let next = if val == "stash" {
							ComposerMode::Stash
						} else {
							ComposerMode::Commit
						};
						doc.emit(node, ComposerAction::SetMode(sheet, next));
						true
					}}/>
			</div>
		}
		if let Some((staged_txt, amend_txt, pushed, pill_text, pill_label)) = phone_meter {
			<div class="kp-cm-meter" aria-hidden="true">
				<span class="st" class:on={staged > 0}>{staged_txt}</span>
				<span class="am" class:on={c.amend} class:warn={pushed}>{amend_txt}</span>
			</div>
			<div class="kp-cm-pill">
				<button class="kp-cm-open" aria-label={tr!("git.changes_composer.write_the_commit_message")}
					on:click={ComposerAction::Spread(sheet, true)}>
					<span class="kp-cm-text" class:ph={summary.is_empty()}>{pill_text}</span>
				</button>
				<button class="kp-cm-ai tp-press tp-btn"
					title={tr!("git.changes_composer.write_the_message_from_the_staged")}
					aria-label={tr!("git.changes_composer.write_the_message_with_ai")}
					on:click={ComposerAction::AskAi(sheet)}><i:sparkle/></button>
				<button class="kp-cm-go tp-press tp-btn" class:busy={busy || ai} disabled={off}
					on:click={ComposerAction::PhoneGo(sheet)}>
					<span class="ki-spin"/><span>{pill_label}</span>
				</button>
			</div>
			<div class="kp-cm-top">
				<span class="t">{tr!("git.changes_composer.commit")}</span>
				<button class="kp-cm-fold tp-press tp-btn"
					title={tr!("git.changes_composer.fold_the_draft_stays")}
					aria-label={tr!("git.changes_composer.fold_the_composer")}
					on:click={ComposerAction::Spread(sheet, false)}><i:chev/></button>
			</div>
		}
		<div class="ki-cm-sum">
			<TextField ref={&mut sum_node} class="ki-sum-frame"
				on:action={move |doc, node, act: &FieldAction| match act {
					FieldAction::Input(text) => doc.emit(node, ComposerAction::Summary(sheet, text.clone())),
					FieldAction::Submit(_) | FieldAction::Escape => false,
				}}
				props={TextField::default()
					.value(c.summary.as_str())
					.key(c.stamp)
					.placeholder(sum_placeholder)
					.label(tr!("git.changes_composer.commit_summary_2"))}/>
			<span class="ki-count72" class:warn={!stashing && remaining < 0} class:zero={len == 0}
				title={tr!("git.changes_composer.summary_characters_remaining")}>
				{if stashing || phone { len.to_string() } else { remaining.to_string() }}
			</span>
		</div>
		<div class="ki-desc-wrap" hidden={stashing}>
			<TextArea ref={&mut body_node} class="ki-desc-frame"
				on:action={move |doc, node, act: &TextAreaAction| {
					let TextAreaAction::Input(text) = act;
					doc.emit(node, ComposerAction::Body(sheet, text.clone()))
				}}
				props={TextArea::default()
					.value(c.body.as_str())
					.key(c.stamp)
					.placeholder(tr!("git.changes_composer.why_this_change"))
					.label(tr!("git.changes_composer.commit_description"))
					.spellcheck(false)
					.min_rows(2)
					.max_rows(10)
					.submit_policy(SubmitPolicy::Never)}/>
		</div>
		if let Some(suggest) = co_author.filter(|s| !phone && !stashing && !s.items.is_empty()) {
			<div class="ki-coauthors" role="listbox" aria-label={tr!("git.changes_composer.co_authors")}>
				for (idx, author) in suggest.items.iter().enumerate(), key = author.email.clone() {
					<button class="ki-coauthor" class:sel={idx == suggest.selected} role="option"
						data-preserve-focus=""
						aria-selected={if idx == suggest.selected { "true" } else { "false" }}
						on:pointerdown={|_, ev| ev.prevent()}
						on:click={ComposerAction::PickCoAuthor(sheet, author.clone())}>
						<i:user/>
						<span class="nm">{author.name.as_str()}</span>
						<span class="em">{author.email.as_str()}</span>
					</button>
				}
			</div>
		}
		<div class="ki-cm-note" class:show={show_note} class:err={error.is_some()}>
			if let Some(error) = error {
				<span class="t"><i:warn/>{error}</span>
				<button class="ki-mini" title={tr!("git.changes_composer.dismiss")}
					aria-label={tr!("git.changes_composer.dismiss")}
					on:click={ComposerAction::DismissAi(sheet)}><i:x/></button>
			} else if let Some(why) = why {
				<span class="t">{why}</span>
			} else if !stashing && c.no_verify {
				<span class="t warn"><i:warn/>{tr!("git.changes_composer.skipping_hooks_note")}</span>
			} else if let Some(rewrites) = rewrite_note {
				<span class="t warn"><i:warn/>{rewrites.as_str()}</span>
			} else if !stashing && remaining < 0 {
				<span class="t warn">{tr!("git.changes_composer.summary_is_value_characters_over_limit", value = len - LIMIT, limit = LIMIT)}</span>
			}
		</div>
		if let Some(btns) = op_bar {
			<div class="ki-op-bar">
				for (idx, btn) in btns.into_iter().enumerate(), key = idx {
					<button class="btn sm ki-op-btn" class:primary={!btn.danger} class:danger={btn.danger}
						disabled={btn.off || busy}
						on:click={btn.action}>
						{btn.label}
					</button>
				}
			</div>
		}
		if !merging {
			<div class="ki-cm-act">
				<button class="ki-cm-t ai" class:busy={ai && !by_commit} disabled={ai_off}
					title={if stashing {
						tr!("git.changes_composer.write_stash_message_hint")
					} else {
						tr!("git.changes_composer.write_the_message_from_the_staged")
					}}
					aria-label={ai_label}
					on:click={ComposerAction::AskAi(sheet)}>
					<i:sparkle/><span class="ki-spin"/>
				</button>
				if !stashing {
					<button class="ki-cm-t amend" class:on={c.amend} role="switch" data-preserve-focus=""
						aria-checked={if c.amend { "true" } else { "false" }}
						title={tr!("git.changes_composer.amend_the_last_commit_its_message")}
						aria-label={tr!("git.changes_composer.amend")}
						on:click={ComposerAction::ToggleAmend(sheet)}>
						<i:amend/>
					</button>
				}
				if !phone && !stashing {
					<button class="ki-cm-t sign" class:on={gpg_signed} role="switch" data-preserve-focus=""
						aria-checked={if gpg_signed { "true" } else { "false" }}
						title={tr!("git.changes_composer.sign_commit_gpg")}
						aria-label={tr!("git.changes_composer.sign_commit_gpg")}
						on:click={ComposerAction::ToggleGpgSign(sheet)}>
						<i:lock/>
					</button>
				}
				<div class="ki-split">
					<button class="btn sm ki-commit" class:busy={busy || by_commit} disabled={off}
						title={(!stashing).then(commit_title)}
						on:click={if stashing { ComposerAction::Stash(sheet) } else { ComposerAction::Commit(sheet) }}>
						<span class="ki-spin"/><span>{label}</span>
					</button>
					<button class="btn sm ki-chev" hidden={stashing || (phone && generate)} disabled={if phone { off } else { chev_off }}
						title={tr!("git.changes_composer.commit_options")}
						aria-label={tr!("git.changes_composer.commit_options")}
						on:click={move |doc: &mut Document, ev| doc.emit(ev.current, ComposerAction::Options(sheet, ev.current))}>
						<i:chev/>
					</button>
				</div>
			</div>
		}
		</div>
	);
	(sum_node, body_node)
}

/// Bind the two native editor inputs once. Enter targets the description
/// directly; `Cmd+Enter` commits staged changes, `Cmd+Shift+Enter` commits
/// and pushes; right-click opens the editable text context menu; arrow keys,
/// Tab, Enter and Escape drive inline `Co-authored-by:` completion in the
/// description.
fn bind_fields(
	doc: &mut Document,
	sheet: Sheet,
	root: NodeId,
	sum_node: NodeId,
	body_node: NodeId,
) -> (NodeId, NodeId) {
	let summary = doc
		.component_state::<TextField>(sum_node)
		.expect("mounted composer summary")
		.field()
		.input;
	let body = doc
		.component_state::<TextArea>(body_node)
		.expect("mounted composer body")
		.area()
		.input;
	doc.add_class(summary, "ki-summary");
	doc.add_class(body, "ki-desc");
	for node in [summary, body] {
		doc.on(node, EventKind::KeyDown, move |doc, ev| {
			let cmd = ev.mods.primary || ev.mods.secondary;
			let shift = ev.mods.shift;
			if node == body
				&& doc
					.state::<Editing>(root)
					.is_some_and(|e| e.co_author.is_some())
			{
				match ev.key {
					Some(Key::Down) if !cmd && !ev.mods.alt => {
						ev.prevent();
						ev.stop();
						crate::view::defer(doc, move |app| move_co_author(app, sheet, 1));
						return;
					},
					Some(Key::Up) if !cmd && !ev.mods.alt => {
						ev.prevent();
						ev.stop();
						crate::view::defer(doc, move |app| move_co_author(app, sheet, -1));
						return;
					},
					Some(Key::Escape) => {
						ev.prevent();
						ev.stop();
						crate::view::defer(doc, move |app| dismiss_co_author(app, sheet));
						return;
					},
					Some(Key::Enter | Key::Tab) if !cmd && !shift && !ev.mods.alt => {
						ev.prevent();
						ev.stop();
						crate::view::defer(doc, move |app| accept_selected_co_author(app, sheet));
						return;
					},
					_ => {},
				}
			}
			if node == body
				&& matches!(
					ev.key,
					Some(
						Key::Left
							| Key::Right
							| Key::Up
							| Key::Down
							| Key::Home
							| Key::End
							| Key::PageUp
							| Key::PageDown
					)
				) {
				crate::view::defer(doc, move |app| refresh_co_author_suggest(app, sheet));
				return;
			}
			if ev.key != Some(Key::Enter) || ev.mods.alt {
				return;
			}
			if cmd || node == summary {
				ev.prevent();
				ev.stop();
				if cmd {
					crate::view::defer(doc, move |app| submit(app, sheet, shift));
				} else {
					crate::view::defer(doc, move |app| {
						if current_mode(app, sheet) == ComposerMode::Stash {
							stash(app, sheet);
						} else {
							app.ui.focus(body);
						}
					});
				}
			}
		});
		doc.on(node, EventKind::PointerDown, move |doc, ev| {
			let context = ev.button == PointerButton::Secondary
				|| (cfg!(target_os = "macos")
					&& ev.button == PointerButton::Primary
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
					open_field_menu(app, node, x, y);
				}
			});
		});
	}
	doc.on(body, EventKind::Blur, move |doc, _| {
		if doc
			.state::<Editing>(root)
			.is_some_and(|e| e.co_author.is_some())
		{
			crate::view::defer(doc, move |app| dismiss_co_author(app, sheet));
		}
	});
	doc.on(body, EventKind::Click, move |doc, _| {
		crate::view::defer(doc, move |app| refresh_co_author_suggest(app, sheet));
	});
	(summary, body)
}

/// Standard editable text context menu (`Cut`, `Copy`, `Paste`, `Select All`)
/// for the composer's summary and description inputs.
fn open_field_menu(app: &mut Tern, node: NodeId, x: f32, y: f32) {
	if !app.ui.contains(node) {
		return;
	}
	let input = app.ui.node(node).input();
	let value = input.value();
	let (start, end) = (input.anchor().min(input.caret()), input.anchor().max(input.caret()));
	let has_sel = start != end;
	let has_text = !value.is_empty();
	let all_selected = has_text && start == 0 && end == value.len();

	let run = move |label: &str, icon: Icon, keys: &str, cmd: EditCommand, disabled: bool| {
		MenuItem::new(label)
			.lead(icon)
			.sub(crate::view::menus::spelled(keys))
			.disabled(disabled)
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if app.ui.contains(node) {
						app.ui.focus(node);
						app.ui.handle_input(InputEvent::Command(cmd));
					}
				});
			})
	};
	let items = vec![
		run(&tr!("core.menus.cut"), Icon::Scissors, "cmd+x", EditCommand::Cut, !has_sel),
		run(&tr!("core.menus.copy"), Icon::Copy, "cmd+c", EditCommand::Copy, !has_sel),
		MenuItem::new(tr!("core.menus.paste"))
			.lead(Icon::Clipboard)
			.sub(crate::view::menus::spelled("cmd+v"))
			.on_click(move |doc: &mut Document| {
				crate::view::defer(doc, move |app| {
					if app.ui.contains(node) {
						app.ui.focus(node);
						app.input.paste = Some(crate::view::Paste::Text);
					}
				});
			}),
		MenuItem::separator(),
		run(
			&tr!("core.menus.select_all"),
			Icon::Selection,
			"cmd+a",
			EditCommand::SelectAll,
			!has_text || all_selected,
		),
	];
	menus::open_at(app, x, y, items);
}

/// The commit button's title: its field keys for the keyboard in effect.
fn commit_title() -> String {
	let commit = keymap::chord_label("cmd+enter");
	let push = keymap::chord_label("shift+cmd+enter");
	tr!("git.changes_composer.commit_commit_commit_and_push_push", commit = &commit, push = &push)
}

/// The summary typed into `sheet`'s composer (one line: the field takes a
/// pasted line break as a space).
fn typed_summary(app: &mut Tern, sheet: Sheet, text: &str) {
	if let Some(origin) = sheet.origin(app) {
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.set_summary(text));
		git::graph::sync_wip_summary_every(app, &origin.root);
	}
	sync_every(app);
}

/// The description typed into `sheet`'s composer; updates inline
/// `Co-authored-by:` suggestions when the caret is on a trailer line.
fn typed_body(app: &mut Tern, sheet: Sheet, text: &str) {
	if let Some(origin) = sheet.origin(app) {
		app.session
			.repos
			.with(&origin.root, |repo, _| repo.set_body(text));
	}
	update_co_author_suggest(app, sheet, text);
	sync_every(app);
}

/// Builds the pre-lowercased recent co-author cache for `repo`.
fn build_co_authors_cache(repo: &RepoSession) -> Vec<CachedCoAuthor> {
	recent_authors(&repo.snap.commits, MAX_CO_AUTHORS)
		.into_iter()
		.map(|author| {
			let key = format!("{} <{}>", author.name, author.email).to_ascii_lowercase();
			CachedCoAuthor { author, key }
		})
		.collect()
}

/// Ensures `Editing.co_authors_cache` matches `repo.history()`.
fn ensure_co_authors_cache(app: &mut Tern, sheet: Sheet, root: NodeId) -> bool {
	let Some(history) = sheet.repo(app).map(RepoSession::history) else {
		return false;
	};
	let stale = app.ui.state::<Editing>(root).is_none_or(|e| {
		e.co_authors_cache
			.as_ref()
			.is_none_or(|(h, _)| *h != history)
	});
	if stale {
		let Some(built) = sheet.repo(app).map(build_co_authors_cache) else {
			return false;
		};
		if let Some(edit) = app.ui.state_mut::<Editing>(root) {
			edit.co_authors_cache = Some((history, built));
		}
	}
	true
}

/// Filters cached co-authors by `query`, skipping authors already in `text`.
fn filter_cached_co_authors(
	authors: &[CachedCoAuthor],
	text: &str,
	line_start: usize,
	line_end: usize,
	query: &str,
) -> Option<CoAuthorSuggest> {
	let needle = query.trim().to_ascii_lowercase();
	let items: Vec<CoAuthor> = authors
		.iter()
		.filter(|entry| needle.is_empty() || entry.key.contains(&needle))
		.filter(|entry| !has_co_author(text, &entry.author))
		.take(MAX_INLINE_SUGGESTIONS)
		.map(|entry| entry.author.clone())
		.collect();
	(!items.is_empty()).then_some(CoAuthorSuggest { line_start, line_end, items, selected: 0 })
}

/// Recomputes inline `Co-authored-by:` suggestions after a caret move in
/// `sheet`'s description field, re-syncing only if the popup changed.
fn refresh_co_author_suggest(app: &mut Tern, sheet: Sheet) {
	if crate::view::phone::on(app) {
		return;
	}
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	let Some((body_node, before_rev)) = app.ui.state::<Editing>(root).map(|e| (e.body, e.co_rev))
	else {
		return;
	};
	if !app.ui.contains(body_node) || app.ui.focused() != Some(body_node) {
		return;
	}
	let caret = app.ui.node(body_node).input().caret();
	let query = co_author_query(app.ui.input_value(body_node), caret);
	let next = match query {
		Some((line_start, line_end, query)) if ensure_co_authors_cache(app, sheet, root) => {
			let text = app.ui.input_value(body_node);
			app.ui
				.state::<Editing>(root)
				.and_then(|e| e.co_authors_cache.as_ref())
				.and_then(|(_, authors)| {
					filter_cached_co_authors(authors, text, line_start, line_end, &query)
				})
		},
		_ => None,
	};
	if let Some(edit) = app.ui.state_mut::<Editing>(root)
		&& edit.co_author != next
	{
		edit.co_author = next;
		edit.co_rev = edit.co_rev.wrapping_add(1);
	}
	if app
		.ui
		.state::<Editing>(root)
		.is_some_and(|e| e.co_rev != before_rev)
	{
		sync(app, sheet);
	}
}

/// Recomputes the inline `Co-authored-by:` dropdown state from the caret
/// position inside `sheet`'s description field.
fn update_co_author_suggest(app: &mut Tern, sheet: Sheet, text: &str) {
	if crate::view::phone::on(app) {
		return;
	}
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	let Some(body_node) = app.ui.state::<Editing>(root).map(|e| e.body) else {
		return;
	};
	let caret = if app.ui.contains(body_node) {
		app.ui.node(body_node).input().caret()
	} else {
		text.len()
	};
	let next = match co_author_query(text, caret) {
		Some((line_start, line_end, query)) if ensure_co_authors_cache(app, sheet, root) => app
			.ui
			.state::<Editing>(root)
			.and_then(|e| e.co_authors_cache.as_ref())
			.and_then(|(_, authors)| {
				filter_cached_co_authors(authors, text, line_start, line_end, &query)
			}),
		_ => None,
	};
	if let Some(edit) = app.ui.state_mut::<Editing>(root)
		&& edit.co_author != next
	{
		edit.co_author = next;
		edit.co_rev = edit.co_rev.wrapping_add(1);
	}
}

fn move_co_author(app: &mut Tern, sheet: Sheet, delta: isize) {
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	if let Some(edit) = app.ui.state_mut::<Editing>(root)
		&& let Some(suggest) = &mut edit.co_author
		&& !suggest.items.is_empty()
	{
		let len = suggest.items.len() as isize;
		suggest.selected = ((suggest.selected as isize + delta).rem_euclid(len)) as usize;
		edit.co_rev = edit.co_rev.wrapping_add(1);
	}
	sync(app, sheet);
}

fn dismiss_co_author(app: &mut Tern, sheet: Sheet) {
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	if let Some(edit) = app.ui.state_mut::<Editing>(root)
		&& edit.co_author.take().is_some()
	{
		edit.co_rev = edit.co_rev.wrapping_add(1);
	}
	sync(app, sheet);
}

fn accept_selected_co_author(app: &mut Tern, sheet: Sheet) {
	let author = sheet
		.panel(app)
		.and_then(|p| p.composer)
		.and_then(|root| app.ui.state::<Editing>(root))
		.and_then(|e| e.co_author.as_ref())
		.and_then(|s| s.items.get(s.selected).cloned());
	if let Some(author) = author {
		complete_co_author(app, sheet, &author);
	}
}

fn complete_co_author(app: &mut Tern, sheet: Sheet, author: &CoAuthor) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	let Some(root) = sheet.panel(app).and_then(|p| p.composer) else {
		return;
	};
	let (body_node, span) = {
		let Some(edit) = app.ui.state_mut::<Editing>(root) else {
			return;
		};
		let span = edit.co_author.take().map(|s| (s.line_start, s.line_end));
		edit.co_rev = edit.co_rev.wrapping_add(1);
		(edit.body, span)
	};
	let mut caret_chars = None;
	app.session.repos.with(&origin.root, |repo, _| {
		if let Some((line_start, line_end)) = span {
			let (updated, caret) =
				apply_co_author_completion(&repo.composer.body, line_start, line_end, author);
			caret_chars = Some(updated[..caret].chars().count());
			repo.replace_body(&updated);
		} else {
			let updated = append_co_author_trailer(&repo.composer.body, author);
			caret_chars = Some(updated.chars().count());
			repo.replace_body(&updated);
		}
	});
	sync_every(app);
	if app.ui.contains(body_node) {
		app.ui.focus(body_node);
		if let Some(pos) = caret_chars {
			app.ui.select_input_range(body_node, pos, pos);
		}
	}
}

/// Appends a `Co-authored-by:` trailer from the Commit options menu.
fn insert_co_author(app: &mut Tern, sheet: Sheet, author: &CoAuthor) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	let body_node = sheet
		.panel(app)
		.and_then(|p| p.composer)
		.and_then(|root| app.ui.state::<Editing>(root))
		.map(|e| e.body);
	let mut end_chars = None;
	app.session.repos.with(&origin.root, |repo, _| {
		let updated = append_co_author_trailer(&repo.composer.body, author);
		end_chars = Some(updated.chars().count());
		repo.replace_body(&updated);
	});
	sync_every(app);
	if let Some(body_node) = body_node
		&& app.ui.contains(body_node)
	{
		app.ui.focus(body_node);
		if let Some(pos) = end_chars {
			app.ui.select_input_range(body_node, pos, pos);
		}
	}
}

/// ⌘⏎ in `sheet`'s fields and lists, and ⇧⌘⏎ (`push`).
fn submit(app: &mut Tern, sheet: Sheet, push: bool) {
	if current_mode(app, sheet) == ComposerMode::Stash {
		stash(app, sheet);
	} else {
		commit(app, sheet, push);
	}
}

/// Commits (and pushes when `push`); an empty form instead generates the
/// message (`omp git`'s empty commit form).
fn commit(app: &mut Tern, sheet: Sheet, push: bool) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	if app.session.repos.get(&origin.root).is_some_and(empty_form) {
		app.session.repos.ask_ai_compose(&origin.root);
		if let Some(root) = sheet.panel(app).and_then(|p| p.composer)
			&& let Some(edit) = app.ui.state_mut::<Editing>(root)
		{
			edit.by_commit = true;
		}
	} else {
		app.session
			.repos
			.with(&origin.root, |repo, notes| repo.commit(push, notes));
	}
	app.render();
}

/// Stages all unstaged changes (if any) and commits; an empty form instead
/// generates the message.
fn commit_all(app: &mut Tern, sheet: Sheet) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	if app.session.repos.get(&origin.root).is_some_and(empty_form) {
		app.session.repos.ask_ai_compose(&origin.root);
		if let Some(root) = sheet.panel(app).and_then(|p| p.composer)
			&& let Some(edit) = app.ui.state_mut::<Editing>(root)
		{
			edit.by_commit = true;
		}
	} else {
		app.session
			.repos
			.with(&origin.root, |repo, notes| repo.commit_all(notes));
	}
	app.render();
}

/// Stashes either the checked unstaged files (partial stash) or every change,
/// using the composer summary as the optional stash message (which the
/// repository clears once the stash is made).
fn stash(app: &mut Tern, sheet: Sheet) {
	let Some(origin) = sheet.origin(app) else {
		return;
	};
	let (paths, message) = match app.session.repos.get(&origin.root) {
		Some(repo) if repo.snap.working.is_dirty() => {
			let msg = repo.composer.summary.trim();
			let msg = (!msg.is_empty()).then(|| msg.to_owned());
			let paths: Vec<String> = repo.checked.iter().cloned().collect();
			(paths, msg)
		},
		_ => return,
	};
	let op = if paths.is_empty() {
		Op::Stash(message)
	} else {
		Op::StashFiles { paths, message }
	};
	git::run(app, &origin, op);
	app.render();
}

/// Whether the composer is empty (no summary, no body, not amending).
fn empty_form(repo: &RepoSession) -> bool {
	let c = &repo.composer;
	!c.amend && c.summary.trim().is_empty() && c.body.trim().is_empty()
}

/// The Commit button's options menu.
fn options(app: &mut Tern, sheet: Sheet, anchor: NodeId) {
	let global_sign = app.session.settings.git.sign_commits_by_default;
	let Some(repo) = sheet.repo(app) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	let can = repo.can_commit();
	// Staging everything would commit the markers of files in conflict.
	let can_all = repo.can_commit_all() && repo.snap.conflict_count() == 0;
	if phone && !can {
		return;
	}
	let no_verify = repo.composer.no_verify;
	let gpg_signed = repo.effective_gpg_sign(global_sign);
	let co_authors: Vec<CoAuthor> = if phone {
		Vec::new()
	} else if let Some(root) = sheet.panel(app).and_then(|p| p.composer)
		&& ensure_co_authors_cache(app, sheet, root)
	{
		let body = sheet.repo(app).map_or("", |r| r.composer.body.as_str());
		app.ui
			.state::<Editing>(root)
			.and_then(|e| e.co_authors_cache.as_ref())
			.map_or_else(Vec::new, |(_, authors)| {
				authors
					.iter()
					.take(15)
					.filter(|entry| !has_co_author(body, &entry.author))
					.map(|entry| entry.author.clone())
					.collect()
			})
	} else {
		sheet.repo(app).map_or_else(Vec::new, |repo| {
			recent_authors(&repo.snap.commits, 15)
				.into_iter()
				.filter(|a| !has_co_author(&repo.composer.body, a))
				.collect()
		})
	};

	let mut items = if phone {
		vec![
			MenuItem::new(tr!("git.changes_composer.commit_and_push"))
				.lead(Icon::Push)
				.disabled(!can)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit(app, sheet, true))),
			MenuItem::new(tr!("git.changes_composer.commit"))
				.lead(Icon::Check)
				.disabled(!can)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit(app, sheet, false))),
			MenuItem::new(tr!("git.changes_composer.stage_all_and_commit"))
				.lead(Icon::Plus)
				.disabled(!can_all)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit_all(app, sheet))),
		]
	} else {
		vec![
			MenuItem::new(tr!("git.changes_composer.commit"))
				.lead(Icon::Check)
				.sub(crate::view::menus::spelled("cmd+enter"))
				.disabled(!can)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit(app, sheet, false))),
			MenuItem::new(tr!("git.changes_composer.stage_all_and_commit"))
				.lead(Icon::Plus)
				.disabled(!can_all)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit_all(app, sheet))),
			MenuItem::new(tr!("git.changes_composer.commit_and_push"))
				.lead(Icon::Push)
				.sub(crate::view::menus::spelled("shift+cmd+enter"))
				.disabled(!can)
				.on_click(move |doc| crate::view::defer(doc, move |app| commit(app, sheet, true))),
		]
	};
	items.extend([
		MenuItem::separator(),
		MenuItem::new(tr!("git.changes_composer.skip_hooks"))
			.checked(no_verify)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					if let Some(origin) = sheet.origin(app) {
						app.session
							.repos
							.with(&origin.root, |repo, _| repo.toggle_no_verify());
					}
					app.render();
				});
			}),
		MenuItem::new(tr!("git.changes_composer.sign_commit_gpg"))
			.checked(gpg_signed)
			.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					let global_sign = app.session.settings.git.sign_commits_by_default;
					if let Some(origin) = sheet.origin(app) {
						app.session
							.repos
							.with(&origin.root, |repo, _| repo.toggle_gpg_sign(global_sign));
					}
					app.render();
				});
			}),
	]);
	if !co_authors.is_empty() {
		let sub: Vec<MenuItem> = co_authors
			.into_iter()
			.map(|author| {
				let label = author.name.clone();
				let email = author.email.clone();
				MenuItem::new(label)
					.lead(Icon::User)
					.sub(email)
					.on_click(move |doc| {
						let author = author.clone();
						crate::view::defer(doc, move |app| insert_co_author(app, sheet, &author));
					})
			})
			.collect();
		items.push(MenuItem::separator());
		items
			.push(MenuItem::submenu(tr!("git.changes_composer.add_co_author"), sub).lead(Icon::Users));
	}
	menus::toggle_below(app, anchor, items);
}

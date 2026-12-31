//! One commit (or stash entry) and ranges of commits.
//!
//! Commit: the message in a resizable box (drag the grip under it; double
//! click resets; "Show more" expands a long body), author and committer,
//! parents as jump chips, merge conflicts, the AI panel (explanation or a
//! proposed message, applied with a reword when the commit is `HEAD`), and
//! the files with the Path / Tree and All files toggles. Stash entries add
//! Apply / Pop / Drop. Range: the selected commits and their combined
//! files.

use std::rc::Rc;

use stencil_git::{
	model::{
		Commit, CommitDetail, Oid, RangeDetail, RefKind, RefLabel, ReviewSource, Snapshot, Stash,
		short,
	},
	ops::{Op, StashVerb},
	rebase::{reword_chars_left, reword_descendants, update_message_enabled},
	repo::{AiAsk, AiPanel, AiState, RepoSession},
	settings::{FileListMode, GitSettings},
};
use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{
	FieldAction, Segmented, SegmentedAction, SubmitPolicy, TextArea, TextAreaAction, TextField,
};
use stencil_markdown_view::{MarkdownAction, MarkdownView};
use stencil_ui::{
	Document, Event, Key, NodeId, Tag,
	css::{Keyword as K, Property as P},
	ui,
};
use tern_icons::Icon;

use super::{
	super::changes::{
		self,
		files::{self, Entry, ListKind, Sheet},
	},
	DetailMode, HeadActions, Same,
};
use crate::view::{
	Tern,
	git::{
		self, Origin,
		avatar::AuthorAvatar,
		code,
		dialog::{self, Form},
		fmt, menus,
		peek::{self, HoverCommit},
		ref_label,
	},
};

/// Actions emitted by detail sections, headers, and phone pills.
#[derive(Clone)]
enum DetailAction {
	AskAiCommit(u64),
	AskAiExplain(u64),
	SetDetailMode(u64, DetailMode),
	JumpTo(u64, Oid),
	JumpToWip(u64),
	Copy(String),
	Run(Origin, Op),
	CompareRange(Origin, Oid, Oid),
	PhonePopStash(u64, Origin, Op),
	PhoneDropStash(u64, usize),
	PhoneRunSuccess(Origin, Op),
	PhoneMore(u64, Oid, NodeId),
	PhoneCopySha(NodeId, String),
	PushCommit(u64, Oid),
	OpenDialog(Origin, Form),
	ToggleMore(u64, NodeId, NodeId),
	/// Shows the next page of ref pills in block `id`'s message section.
	MoreRefs(u64, NodeId),
	DismissAi(u64),
	ToggleAllFiles(u64),
	RangeCommitClick(u64, Oid),
	StartReword(u64),
	RewordSummary(u64, String),
	RewordBody(u64, String),
	CancelReword(u64),
	SubmitReword(u64, Origin, Oid),
}

/// A successful copy lasts for this SHA row's lifetime or until the timer
/// fires.
struct Copied;

pub(super) fn on_detail_action(doc: &mut Document, node: NodeId) {
	doc.on_action::<DetailAction>(node, |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| {
			handle_action(app, &act);
		});
		true
	});
}

fn handle_action(app: &mut Tern, act: &DetailAction) -> bool {
	match act {
		DetailAction::AskAiCommit(id) => {
			if let Some(root) = git::root(app, *id) {
				app.session.repos.ask_ai_commit(&root);
			}
			app.render();
		},
		DetailAction::AskAiExplain(id) => {
			if let Some(root) = git::root(app, *id) {
				app.session.repos.ask_ai_explain(&root);
			}
			app.render();
		},
		DetailAction::SetDetailMode(id, mode) => {
			if let Some(view) = git::view_mut(app, *id) {
				view.inspector.mode = *mode;
			}
			if *mode == DetailMode::Explain
				&& let Some(root) = git::root(app, *id)
			{
				let needs = app.session.repos.get(&root).is_some_and(|r| {
					let sel = r.sel.commit();
					!r.ai
						.as_ref()
						.is_some_and(|a| a.task == AiAsk::Explain && a.commit.as_deref() == sel)
				});
				if needs {
					app.session.repos.ask_ai_explain(&root);
				}
			}
			app.render();
		},
		DetailAction::JumpTo(id, commit) => {
			peek::close_hover(app);
			if let Some(origin) = Origin::block(app, *id)
				&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::Jump {
					target: commit.clone(),
				}) {
				app.render();
				return true;
			}
			git::with_repo(app, *id, |repo, _| {
				repo.close_file();
				repo.jump(commit);
			});
			app.render();
		},
		DetailAction::JumpToWip(id) => {
			if let Some(origin) = Origin::block(app, *id)
				&& dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::ShowWip)
			{
				app.render();
				return true;
			}
			git::with_repo(app, *id, |repo, _| {
				repo.close_file();
				repo.select_wip();
			});
			app.render();
		},
		DetailAction::Copy(text) => menus::copy(app, text),
		DetailAction::Run(origin, op) => {
			git::run(app, origin, op.clone());
			app.render();
		},
		DetailAction::CompareRange(origin, oldest, newest) => {
			git::review::open(
				app,
				&origin.root,
				Some(ReviewSource::Range { oldest: oldest.clone(), newest: newest.clone() }),
			);
		},
		DetailAction::PhonePopStash(id, origin, op) => {
			git::run(app, origin, op.clone());
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Success);
			git::phone_pop(app, *id, 1);
		},
		DetailAction::PhoneDropStash(id, index) => {
			git::pages::drop_stash(app, *id, *index);
		},
		DetailAction::PhoneRunSuccess(origin, op) => {
			git::run(app, origin, op.clone());
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Success);
			app.render();
		},
		DetailAction::PhoneMore(id, commit, btn) => {
			let rect = app.ui.rect_now(*btn).raw();
			let groups = git::pages::commit_actions(app, *id, commit);
			git::pages::menu(app, git::pages::Anchor::Above(rect), None, groups);
		},
		DetailAction::PhoneCopySha(button, sha) => {
			menus::copy(app, sha);
			crate::view::touch::haptic(app, crate::view::touch::Haptic::Success);
			let doc = &mut app.ui;
			let button = *button;
			if doc.contains(button) {
				doc.set_state(button, Copied);
				copy_glyph(doc, button);
				doc.debounce(button, 1500.0, move |doc| {
					let _ = doc.take_state::<Copied>(button);
					copy_glyph(doc, button);
				});
			}
		},
		DetailAction::PushCommit(id, to) => git::pages::push_commit(app, *id, to),
		DetailAction::OpenDialog(origin, form) => {
			dialog::open(app, origin, form.clone());
		},
		DetailAction::MoreRefs(id, sec) => more_refs(app, *id, *sec),
		DetailAction::ToggleMore(id, body, more) => {
			if let Some(m) = msg(app, *id) {
				m.open = !m.open;
				if m.open {
					m.height = None;
				}
			}
			sync_message(app, *id, *body, *more);
		},
		DetailAction::DismissAi(id) => {
			git::with_repo(app, *id, |repo, _| repo.dismiss_ai());
			app.render();
		},
		DetailAction::ToggleAllFiles(id) => {
			git::with_repo(app, *id, |repo, _| repo.toggle_all_files());
			app.render();
		},
		DetailAction::RangeCommitClick(id, commit) => {
			peek::close_hover(app);
			// On the phone the commit's page pushes over the range's.
			if crate::view::phone::on(app) {
				git::pages::push_commit(app, *id, commit);
				return true;
			}
			git::with_repo(app, *id, |repo, _| repo.select_commit(commit, false, false));
			app.render();
		},
		DetailAction::StartReword(id) => start_inline_reword(app, *id),
		DetailAction::RewordSummary(id, text) => {
			if let Some(m) = msg(app, *id)
				&& let Some(rw) = &mut m.reword
			{
				rw.summary.clone_from(text);
				rw.dirty = true;
			}
			sync_reword_controls(app, *id);
		},
		DetailAction::RewordBody(id, text) => {
			if let Some(m) = msg(app, *id)
				&& let Some(rw) = &mut m.reword
			{
				rw.body.clone_from(text);
				rw.dirty = true;
			}
			sync_reword_controls(app, *id);
		},
		DetailAction::CancelReword(id) => {
			cancel_inline_reword(app, *id);
		},
		DetailAction::SubmitReword(id, origin, sha) => {
			let valid = msg(app, *id).is_some_and(|m| {
				m.reword
					.as_ref()
					.is_some_and(|rw| rw.sha == *sha && update_message_enabled(&rw.summary, &rw.body))
			});
			if !valid {
				return true;
			}
			if let Some(rw) = msg(app, *id).and_then(|m| {
				m.reword_focused = 0;
				m.reword.take()
			}) {
				let (summary, body) = if rw.summary.trim().is_empty() {
					let mut lines = rw.body.trim().lines();
					let first = lines.next().unwrap_or_default().to_owned();
					let rest = lines.collect::<Vec<_>>().join("\n");
					(first, rest)
				} else {
					(rw.summary, rw.body)
				};
				git::run(app, origin, Op::RewordCommit { sha: sha.clone(), summary, body });
				app.render();
			}
		},
	}
	true
}

/// Inline historical commit reword draft inside the Commit Detail message box.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InlineReword {
	/// Commit being reworded.
	sha:      Oid,
	/// Live summary draft.
	summary:  String,
	/// Live body draft.
	body:     String,
	/// Draft stamp for `TextField` / `TextArea`.
	stamp:    u64,
	/// Whether the draft was hydrated from full `CommitDetail` (vs. the
	/// single-line graph summary while detail was still loading).
	hydrated: bool,
	/// Whether the user has edited summary or body yet.
	dirty:    bool,
}

/// Shortest message box when dragged (px).
const MSG_MIN: f32 = 36.0;
/// Tallest message box when dragged (px).
const MSG_MAX: f32 = 900.0;

/// The commit message box's user-selected size and current gesture.
#[derive(Debug, Default)]
pub struct MessageBox {
	/// Height set by dragging the grip (kept across commits).
	height:         Option<f32>,
	/// Expanded to the full body.
	open:           bool,
	/// Grip drag: pointer y, box height (px at the sheet's zoom) and the
	/// zoom at press.
	drag:           Option<(f32, f32, stencil_ui::Zoom)>,
	/// Ref pill pages past the first opened, and the commit they are of.
	refs:           Option<(Oid, usize)>,
	/// Inline historical reword draft (desktop only). One that was edited
	/// outlives a look at another commit and shows again at its own.
	reword:         Option<InlineReword>,
	/// Monotonic stamp for opening inline reword drafts.
	stamp:          u64,
	/// Last inline reword stamp whose summary field was auto-focused.
	reword_focused: u64,
	/// Last mounted message section node, for in-place inline reword updates.
	sec:            NodeId,
	/// Last mounted header reword Pencil button, for syncing active state.
	reword_btn:     NodeId,
	/// Mounted reword summary character counter, patched in place on keystroke.
	reword_chars:   NodeId,
	/// Mounted reword submit button, patched in place on keystroke.
	reword_save:    NodeId,
}

/// Ref pills the message shows before its `+N more` pill; each click on it
/// shows [`git::refs::PAGE`] more.
const REF_PILLS: usize = 24;

/// The ref pills of `refs` shown with `pages` pages past the first opened,
/// in pill order, and how many the `+N more` pill stands for.
fn pill_refs(refs: &[RefLabel], pages: usize) -> (Vec<&RefLabel>, usize) {
	let shown: Vec<&RefLabel> = ordered_refs(refs)
		.take(REF_PILLS + pages * git::refs::PAGE)
		.collect();
	let hidden = refs.len() - shown.len();
	(shown, hidden)
}

/// Pill order: `HEAD`, local branches, worktrees, tags, then remote
/// branches.
const fn ref_rank(label: &RefLabel) -> u8 {
	if label.head {
		return 0;
	}
	match label.kind {
		RefKind::Head => 0,
		RefKind::Branch if label.local => 1,
		RefKind::Worktree => 2,
		RefKind::Tag => 3,
		RefKind::Branch => 4,
	}
}

/// `refs` in pill order ([`ref_rank`], then as listed), lazily: taking the
/// first few reads every ref a few times and copies none.
fn ordered_refs(refs: &[RefLabel]) -> impl Iterator<Item = &RefLabel> {
	(0..=4).flat_map(move |rank| refs.iter().filter(move |r| ref_rank(r) == rank))
}

/// Shows the next page of ref pills in block `id`'s message section `sec`.
fn more_refs(app: &mut Tern, id: u64, sec: NodeId) {
	let Some(view) = git::view_mut(app, id) else {
		return;
	};
	let phone = view.inspector.phone;
	let shown = view.inspector.shown.take();
	if let Some(super::Frame::Commit(c)) = &shown {
		let m = &mut view.inspector.msg;
		m.refs = Some(match m.refs.take() {
			Some((oid, pages)) if oid == c.id => (oid, pages + 1),
			_ => (c.id.clone(), 1),
		});
		if let Some(origin) = Origin::block(app, id) {
			let detail = c.detail.as_ref().map(|d| d.0.as_ref());
			mount_message(app, id, sec, c, detail, &origin, phone);
		}
	}
	if let Some(view) = git::view_mut(app, id) {
		view.inspector.shown = shown;
	}
}

impl MessageBox {
	/// Keep the user's height but start a new message collapsed.
	pub fn reset(&mut self) {
		self.open = false;
		self.drag = None;
		self.reword.take_if(|rw| !rw.dirty);
	}
}

/// Closes an active inline historical reword form inside block `id`'s
/// inspector. Returns `true` if one was open.
pub fn cancel_inline_reword(app: &mut Tern, id: u64) -> bool {
	let was_open = git::view_mut(app, id).is_some_and(|view| {
		let Some(super::Frame::Commit(c)) = &view.inspector.shown else {
			return false;
		};
		let m = &mut view.inspector.msg;
		m.reword.take_if(|rw| rw.sha == c.id).is_some()
	});
	if was_open {
		remount_message(app, id);
	}
	was_open
}

/// Opens inline historical reword inside block `id`'s Commit Detail message
/// section for the currently shown commit.
pub fn start_inline_reword(app: &mut Tern, id: u64) {
	if git::repo(app, id).is_some_and(|r| r.rebase.is_some()) {
		return;
	}
	let Some(view) = git::view(app, id) else {
		return;
	};
	if view.inspector.phone {
		return;
	}
	let Some(super::Frame::Commit(c)) = &view.inspector.shown else {
		return;
	};
	if c.stash.is_some() || c.descendants.is_none() {
		return;
	}
	let (summary, body, hydrated) = match (&c.detail, &c.commit) {
		(Some(d), _) => (d.0.subject.clone(), d.0.body.clone(), true),
		(None, Some(commit)) => (commit.subject.clone(), commit.summary.clone(), false),
		(None, None) => (String::new(), String::new(), false),
	};
	let sha = c.id.clone();
	if let Some(m) = msg(app, id) {
		// Asked for again, an open draft keeps its text and takes the focus.
		if m.reword.as_ref().is_some_and(|rw| rw.sha == sha) {
			m.reword_focused = 0;
		} else {
			m.stamp += 1;
			m.reword =
				Some(InlineReword { sha, summary, body, stamp: m.stamp, hydrated, dirty: false });
		}
	}
	remount_message(app, id);
}

/// Re-patches block `id`'s message section in place when inline reword toggles
/// or updates.
fn remount_message(app: &mut Tern, id: u64) {
	let Some((phone, sec, reword_btn, reword_sha)) = git::view(app, id).map(|v| {
		(
			v.inspector.phone,
			v.inspector.msg.sec,
			v.inspector.msg.reword_btn,
			v.inspector.msg.reword.as_ref().map(|rw| rw.sha.clone()),
		)
	}) else {
		return;
	};
	if sec == NodeId::default() || !app.ui.contains(sec) {
		return;
	}
	let shown = git::view_mut(app, id).and_then(|v| v.inspector.shown.take());
	if let Some(super::Frame::Commit(c)) = &shown
		&& let Some(origin) = Origin::block(app, id)
	{
		let detail = c.detail.as_ref().map(|d| d.0.as_ref());
		mount_message(app, id, sec, c, detail, &origin, phone);
		if reword_btn != NodeId::default() && app.ui.contains(reword_btn) {
			let active =
				!phone && c.descendants.is_some() && reword_sha.as_deref() == Some(c.id.as_str());
			app.ui.toggle_class(reword_btn, "on", active);
			app.ui
				.set_attr(reword_btn, "aria-pressed", if active { "true" } else { "false" });
		}
	}
	if let Some(view) = git::view_mut(app, id) {
		view.inspector.shown = shown;
	}
}

/// Updates only the inline reword counter and submit button in place on
/// keystroke instead of remounting the entire message section.
fn sync_reword_controls(app: &mut Tern, id: u64) {
	let Some((chars_node, save_node, left, can_save)) = git::view(app, id).and_then(|v| {
		let m = &v.inspector.msg;
		let rw = m.reword.as_ref()?;
		Some((
			m.reword_chars,
			m.reword_save,
			reword_chars_left(rw.summary.chars().count()),
			update_message_enabled(&rw.summary, &rw.body),
		))
	}) else {
		return;
	};
	if chars_node != NodeId::default() && app.ui.contains(chars_node) {
		app.ui.set_text(chars_node, &left.to_string());
		app.ui.toggle_class(chars_node, "over", left < 0);
	}
	if save_node != NodeId::default() && app.ui.contains(save_node) {
		if can_save {
			app.ui.remove_attr(save_node, "disabled");
		} else {
			app.ui.set_attr(save_node, "disabled", true);
		}
	}
}

/// Block `id`'s message box.
fn msg(app: &mut Tern, id: u64) -> Option<&mut MessageBox> {
	git::view_mut(app, id).map(|v| &mut v.inspector.msg)
}

/// What a commit frame shows.
#[derive(Clone, Debug, PartialEq)]
pub struct CommitFrame {
	/// The commit.
	pub id:       Oid,
	/// Its detail, once loaded.
	detail:       Option<Same<CommitDetail>>,
	/// Its graph row (refs, unpushed), when loaded.
	commit:       Option<Row>,
	/// The stash entry it is.
	stash:        Option<Stash>,
	/// It is `HEAD`.
	head:         bool,
	/// Number of descendant commits above this commit on `HEAD`'s history
	/// (`Some(0)` for `HEAD`, `Some(n)` for an ancestor, `None` if off-branch).
	descendants:  Option<usize>,
	/// The AI panel about it.
	ai:           Option<AiPanel>,
	/// Active file-list display mode.
	mode:         FileListMode,
	/// Sort flat file lists by file name.
	sort_by_name: bool,
	/// Inline file filter text.
	filter:       String,
	/// Active inspector mode (`Details` vs `Explain`).
	detail_mode:  DetailMode,
	/// "All files".
	all:          bool,
	/// Changed file count in the working tree (for the WIP quick-jump banner).
	wip_files:    usize,
}

/// A graph row read through the shared snapshot, so a frame build copies no
/// ref list.
#[derive(Clone)]
struct Row {
	/// The snapshot holding the row.
	snap: Rc<Snapshot>,
	/// The row's index in `snap.commits`.
	i:    usize,
}

impl std::ops::Deref for Row {
	type Target = Commit;

	fn deref(&self) -> &Commit {
		&self.snap.commits[self.i]
	}
}

/// Equal when it is the same snapshot's row; only a new snapshot compares
/// the rows themselves (refs included), once per refresh.
impl PartialEq for Row {
	fn eq(&self, other: &Self) -> bool {
		(Rc::ptr_eq(&self.snap, &other.snap) && self.i == other.i) || **self == **other
	}
}

impl std::fmt::Debug for Row {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Row({}, {} refs)", self.id, self.refs.len())
	}
}

/// Computes the reword-descendants count for `id` when no rebase is active.
pub(super) fn descendants(repo: &RepoSession, id: &str) -> Option<usize> {
	repo
		.rebase
		.is_none()
		.then(|| {
			repo
				.snap
				.head
				.oid()
				.and_then(|head| reword_descendants(&repo.snap.commits, head, id))
		})
		.flatten()
}

/// The frame for commit `id`.
pub fn frame(
	repo: &RepoSession,
	id: &str,
	settings: &GitSettings,
	filter: &str,
	detail_mode: DetailMode,
	descendants: Option<usize>,
) -> CommitFrame {
	CommitFrame {
		id: id.to_owned(),
		detail: repo
			.detail
			.as_ref()
			.filter(|d| d.id == id)
			.map(|d| Same(Rc::clone(d))),
		commit: repo
			.snap
			.commits
			.iter()
			.position(|c| c.id == id)
			.map(|i| Row { snap: Rc::clone(&repo.snap), i }),
		stash: repo.snap.stashes.iter().find(|s| s.target == id).cloned(),
		head: repo.snap.head.oid() == Some(id),
		descendants,
		ai: repo.ai.clone().filter(|a| {
			a.commit.as_deref() == Some(id) && !matches!(a.task, AiAsk::Compose | AiAsk::StashMessage)
		}),
		mode: settings.file_list_mode(),
		sort_by_name: settings.file_sort_by_name,
		filter: filter.to_owned(),
		detail_mode,
		all: repo.all_files,
		wip_files: repo.snap.working.files.len(),
	}
}

/// Commit and stash pages share the message, people, conflicts and files.
/// The phone puts the explanation inside the message and actions in a pill.
pub fn mount(app: &mut Tern, id: u64, c: &CommitFrame, pill: Option<NodeId>) {
	let (Some(origin), Some(scroll)) =
		(Origin::block(app, id), git::view(app, id).map(|v| v.inspector.panel.lists.scroll))
	else {
		return;
	};
	let phone = pill.is_some();
	let tag = match &c.stash {
		Some(s) => format!("stash@{{{}}}", s.index),
		None => short(&c.id).to_owned(),
	};
	if phone {
		super::mount_phone_head(app, id, &tag, c.stash.is_none() && c.commit.is_some());
	} else {
		let (icon, label) = match &c.stash {
			Some(_) => (Icon::Stash, tr!("git.inspector_detail.stash")),
			None => (Icon::Commit, tr!("git.inspector_detail.commit")),
		};
		let acts = super::mount_head(app, id, icon, &label, &tag, HeadActions::Commit);
		mount_head_actions(app, id, acts, c);
	}

	let detail = c.detail.as_ref().map(|d| d.0.as_ref());
	if !phone && c.stash.is_none() && c.detail_mode == DetailMode::Explain {
		let mut specs = vec![("commit_mode", Tag::Section), ("commit_msg", Tag::Section)];
		if c.ai.is_some() {
			specs.push(("commit_ai", Tag::Section));
		} else {
			specs.push(("commit_explain_empty", Tag::Section));
		}
		let slots = changes::reconcile_slots(&mut app.ui, scroll, &specs);
		mount_mode_bar(&mut app.ui, id, slots[0], c.detail_mode);
		mount_message(app, id, slots[1], c, detail, &origin, false);
		if let Some(ai) = &c.ai {
			mount_ai(app, id, slots[2], ai, c.id.as_str(), c.head, c.descendants);
		} else {
			ui!(patch &mut app.ui, slots[2] =>
				<section class="ki-sec ki-ai">
					<div class="ki-ai-body">
						<button class="btn sm accent" on:click={DetailAction::AskAiExplain(id)}>
							<i:sparkle/>{tr!("git.inspector_detail.explain_with_ai")}
						</button>
					</div>
				</section>
			);
		}
		return;
	}
	let has_people = detail.is_some() || c.commit.is_some();
	let conflicts = detail.map_or(&[][..], |d| d.conflicts.as_slice());
	let show_mode = !phone && c.stash.is_none();
	let show_wip_jump = !phone && c.wip_files > 0;
	let mut specs = Vec::with_capacity(9);
	if show_mode {
		specs.push(("commit_mode", Tag::Section));
	}
	if show_wip_jump {
		specs.push(("commit_wip_jump", Tag::Section));
	}
	specs.push(("commit_msg", Tag::Section));
	if has_people {
		specs.push(("commit_people", Tag::Section));
	}
	if detail.is_some() {
		specs.push((if phone { "pcommit_meta" } else { "commit_meta" }, Tag::Section));
	}
	if !conflicts.is_empty() {
		specs.push(("commit_conf", Tag::Section));
	}
	if !phone && c.ai.is_some() {
		specs.push(("commit_ai", Tag::Section));
	}
	if detail.is_some() {
		specs.push(("commit_fhead", Tag::Section));
		specs.push(("commit_list", Tag::Div));
	} else {
		specs.push(("commit_skel", Tag::Section));
	}
	let slots = changes::reconcile_slots(&mut app.ui, scroll, &specs);
	let mut slots = slots.into_iter();
	let mut next = || slots.next().expect("commit section");
	if show_mode {
		mount_mode_bar(&mut app.ui, id, next(), c.detail_mode);
	}
	if show_wip_jump {
		mount_wip_jump(&mut app.ui, id, next(), c.wip_files);
	}
	mount_message(app, id, next(), c, detail, &origin, phone);
	if let Some(d) = detail {
		mount_people(app, next(), &d.author, &d.email, d.time, Some(d));
		if phone {
			mount_phone_meta(app, id, next(), d, c.stash.is_some());
		} else {
			mount_meta(app, id, next(), d, c.stash.is_some());
		}
	} else if let Some(commit) = &c.commit {
		mount_people(app, next(), &commit.author, &commit.email, commit.time, None);
	}
	if !conflicts.is_empty() {
		mount_conflicts(app, next(), conflicts);
	}
	if !phone && let Some(ai) = &c.ai {
		mount_ai(app, id, next(), ai, c.id.as_str(), c.head, c.descendants);
	}
	if let Some(d) = detail {
		let mut entries: Vec<Entry> = d.files.iter().map(Entry::committed).collect();
		if !phone
			&& c.all
			&& let Some(tree) = &d.tree
		{
			let changed: HashSet<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
			entries.extend(
				tree
					.iter()
					.filter(|p| !changed.contains(p.as_str()))
					.map(|p| Entry::unchanged(p)),
			);
		}
		let all = (!phone).then_some((c.all, c.all && d.tree.is_none()));
		mount_files_head(app, id, next(), &entries, d.files.len(), &c.filter, all);
		files::mount(app, Sheet::Block(id), next(), ListKind::Commit(c.id.clone()), entries);
	} else {
		mount_skeleton(app, next());
	}
	if let Some(pill) = pill {
		mount_pill(&mut app.ui, id, pill, c, detail, origin);
	}
}

/// Quick-jump banner shown at the top of historical commit detail when the
/// working tree has uncommitted changes.
fn mount_wip_jump(doc: &mut Document, id: u64, sec: NodeId, count: usize) {
	let label = tr!("git.inspector_detail.wip_files_changed", count = count);
	ui!(patch doc, sec =>
		<section class="ki-sec ki-wip-banner">
			<button class="ki-wip-jump" on:click={DetailAction::JumpToWip(id)}>
				<span class="ki-wj-ic"><i:diff/></span>
				<span class="ki-wj-text">{label}</span>
				<span class="ki-wj-go">{tr!("git.inspector_detail.view_changes")}<i:chev-r/></span>
			</button>
		</section>
	);
}

/// `verb` on the stash entry `stash`, by its commit: its place in the stack
/// moves when another one is pushed or popped meanwhile.
fn stash_op(stash: &Stash, verb: StashVerb) -> Op {
	Op::StashEntry { verb, index: stash.index, target: stash.target.clone() }
}

fn mount_message(
	app: &mut Tern,
	id: u64,
	sec: NodeId,
	c: &CommitFrame,
	detail: Option<&CommitDetail>,
	origin: &Origin,
	phone: bool,
) {
	let (subject, body) = match (detail, &c.commit, &c.stash) {
		(Some(d), ..) => (d.subject.as_str(), d.body.as_str()),
		(None, Some(commit), _) => (commit.subject.as_str(), commit.summary.as_str()),
		(None, None, Some(s)) => (s.message.as_str(), ""),
		(None, None, None) => ("", ""),
	};
	let subject = if phone && c.stash.is_some() {
		subject
			.split_once(": ")
			.filter(|(lead, _)| lead.starts_with("On ") || lead.starts_with("WIP on "))
			.map_or(subject, |(_, s)| s)
	} else {
		subject
	};
	let refs = c.commit.as_ref().map_or(&[][..], |c| c.refs.as_slice());
	let pages = msg(app, id)
		.and_then(|m| m.refs.as_ref())
		.filter(|(oid, _)| *oid == c.id)
		.map_or(0, |(_, pages)| *pages);
	let (shown, hidden) = pill_refs(refs, pages);
	let pills: Vec<_> = shown
		.into_iter()
		.map(|r| ref_label::describe(r, ref_label::Style::Inspector))
		.collect();
	let stash_on = c.stash.as_ref().filter(|_| phone).and_then(|stash| {
		stash
			.message
			.strip_prefix("WIP on ")
			.or_else(|| stash.message.strip_prefix("On "))
			.and_then(|r| r.split_once(": "))
			.map(|(b, _)| format!("on {b}"))
	});
	let stash_acts = c.stash.as_ref().filter(|_| !phone);
	let local = c.commit.as_ref().is_some_and(|c| c.local);
	let loading = c.ai.as_ref().is_some_and(|a| a.state == AiState::Loading);
	let has_body = !body.trim().is_empty();
	let mut subject_node = NodeId::default();
	let mut body_node = NodeId::default();
	let mut more = NodeId::default();
	let mut reword_sum_node = NodeId::default();
	let mut reword_body_node = NodeId::default();
	let mut reword_chars_node = NodeId::default();
	let mut reword_save_node = NodeId::default();
	let mut ai_slot = None;
	let reword_draft = if let Some(m) = msg(app, id) {
		m.sec = sec;
		if phone || c.descendants.is_none() {
			if c.descendants.is_none() {
				m.reword.take_if(|rw| rw.sha == c.id);
			}
			None
		} else {
			if let (Some(d), Some(rw)) = (detail, m.reword.as_mut())
				&& rw.sha == c.id
				&& !rw.hydrated
				&& !rw.dirty
			{
				rw.summary.clone_from(&d.subject);
				rw.body.clone_from(&d.body);
				rw.hydrated = true;
				m.stamp += 1;
				rw.stamp = m.stamp;
			}
			m.reword.as_ref().filter(|rw| rw.sha == c.id).cloned()
		}
	} else {
		None
	};
	let dragging = msg(app, id).is_some_and(|m| m.drag.is_some());
	let reword_view = reword_draft.as_ref().map(|rw| {
		(
			rw,
			reword_chars_left(rw.summary.chars().count()),
			update_message_enabled(&rw.summary, &rw.body),
			rw.sha.clone(),
			origin.clone(),
			origin.clone(),
			rw.sha.clone(),
		)
	});
	let has_refs = !refs.is_empty();
	let has_stash_on = stash_on.is_some();
	let show_refs = has_refs || has_stash_on || (phone && local);
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-msg" class:gp-cmsg={phone}>
			if show_refs {
				<div class="ki-refs">
					for (base, kind_cls, text, icon) in pills, key = (kind_cls, text.clone()) {
						<span class={format!("{base} {kind_cls}")}>
							<i:{icon}/>
							<span>{text}</span>
						</span>
					}
					if hidden > 0 {
						<button class="ki-ref more" on:click={DetailAction::MoreRefs(id, sec)}>
							<span>{git::refs::more_label(hidden)}</span>
						</button>
					}
					if let Some(on) = stash_on {
						<span class="gp-np st">{on}</span>
					}
					if phone && local {
						<span class="gp-np"><i:push/>{tr!("git.inspector_detail.not_pushed")}</span>
					}
				</div>
			}
			if let Some(stash) = stash_acts {
				<div class="ki-stash-acts">
					<button class="btn sm tint"
						title={tr!("git.inspector_detail.apply_the_stash_keeping_it")}
						on:click={DetailAction::Run(origin.clone(), stash_op(stash, StashVerb::Apply))}>
						<i:download/>{tr!("git.inspector_detail.apply")}
					</button>
					<button class="btn sm tint"
						title={tr!("git.inspector_detail.apply_the_stash_and_drop_it")}
						on:click={DetailAction::Run(origin.clone(), stash_op(stash, StashVerb::Pop))}>
						<i:rewind/>{tr!("git.inspector_detail.pop")}
					</button>
					<button class="btn sm bad"
						title={tr!("git.inspector_detail.delete_the_stash")}
						on:click={DetailAction::OpenDialog(origin.clone(), Form::Confirm {
							title:  tr!("git.inspector_detail.drop_stash", stash = format!("stash@{{{}}}", stash.index)),
							body:   tr!("git.inspector_detail.the_stashed_changes_are_deleted").into_owned(),
							action: tr!("git.inspector_detail.drop_2").into_owned(),
							danger: true,
							op:     stash_op(stash, StashVerb::Drop),
						})}>
						<i:trash/>{tr!("git.inspector_detail.drop")}
					</button>
				</div>
			}
			<h2 ref={&mut subject_node} class="ki-subject"/>
			if !phone && local {
				<div class="ki-local"><i:push/>{tr!("git.inspector_detail.not_pushed_yet")}</div>
			}
			if let Some((rw, left, can_save, rw_sha, rw_origin, key_origin, key_sha)) = reword_view {
				<div class="ki-reword"
					on:keydown={move |doc: &mut Document, ev: &mut Event| {
						match ev.key {
							Some(Key::Escape) => {
								ev.prevent();
								ev.stop();
								doc.emit(ev.current, DetailAction::CancelReword(id));
							},
							Some(Key::Enter) if ev.mods.primary || ev.mods.secondary => {
								ev.prevent();
								ev.stop();
								doc.emit(
									ev.current,
									DetailAction::SubmitReword(id, key_origin.clone(), key_sha.clone()),
								);
							},
							_ => {},
						}
					}}>
					<div class="ki-reword-top">
						<span class="ki-reword-lbl">{tr!("git.rebase.reword_title")}</span>
						<span ref={&mut reword_chars_node} class="kr-chars" class:over={left < 0}>{left.to_string()}</span>
					</div>
					if let Some(descendants) = c.descendants && descendants > 0 {
						<div class="ki-reword-warn">
							<i:warn/>
							<span>{tr!("git.rebase.reword_downstream_warning", count = descendants)}</span>
						</div>
					}
					<TextField
						ref={&mut reword_sum_node}
						props={TextField::default()
							.value(rw.summary.as_str())
							.key(rw.stamp)
							.placeholder(tr!("git.rebase.summary_placeholder"))
							.label(tr!("git.rebase.summary_placeholder"))}
						on:action={move |doc, node, act: &FieldAction| match act {
							FieldAction::Input(v) => {
								doc.emit(node, DetailAction::RewordSummary(id, v.clone()))
							},
							FieldAction::Submit(_) => {
								doc.emit(
									node,
									DetailAction::SubmitReword(id, rw_origin.clone(), rw_sha.clone()),
								)
							},
							FieldAction::Escape => doc.emit(node, DetailAction::CancelReword(id)),
						}}/>
					<TextArea
						ref={&mut reword_body_node}
						props={TextArea::default()
							.value(rw.body.as_str())
							.key(rw.stamp)
							.placeholder(tr!("git.rebase.description_placeholder"))
							.label(tr!("git.rebase.description_placeholder"))
							.spellcheck(false)
							.min_rows(3)
							.max_rows(8)
							.submit_policy(SubmitPolicy::Never)}
						on:action={move |doc, node, act: &TextAreaAction| {
							let TextAreaAction::Input(v) = act;
							doc.emit(node, DetailAction::RewordBody(id, v.clone()))
						}}/>
					<div class="ki-reword-acts">
						<button class="btn sm" on:click={DetailAction::CancelReword(id)}>
							{tr!("git.rebase.cancel")}
						</button>
						<button ref={&mut reword_save_node} class="btn sm accent" disabled={!can_save}
							on:click={DetailAction::SubmitReword(id, origin.clone(), rw.sha.clone())}>
							{tr!("git.rebase.update_message")}
						</button>
					</div>
				</div>
			}
			if has_body {
				<div class="ki-bodybox">
					<pre ref={&mut body_node} class="ki-body"/>
					<div class="ki-msg-foot">
						<button ref={&mut more} class="ki-more" on:click={move |doc: &mut Document, ev| {
							doc.emit(ev.current, DetailAction::ToggleMore(id, body_node, ev.current));
						}}/>
						<div class="ki-grip" class:dragging={dragging}
							title={tr!("git.inspector_detail.drag_to_resize_double_click_to")}
							on:pointerdown={move |doc, ev| start_drag(doc, ev, id, body_node)}
							on:pointermove={move |doc, ev| drag(doc, ev, id, body_node, more)}
							on:pointerup={move |doc, ev| end_drag(doc, ev, id)}
							on:dblclick={move |doc, _| reset_size(doc, id, body_node, more)}>
							<i/>
						</div>
					</div>
				</div>
			}
			if phone && c.stash.is_none() {
				<button class="gp-explain tp-press" class:busy={loading} on:click={DetailAction::AskAiCommit(id)}>
					<i:sparkle/>
					<span>{if loading { tr!("git.inspector_detail.explaining") } else { tr!("git.inspector_detail.explain_with_ai") }}</span>
				</button>
				if c.ai.is_some() && !loading {
					<section ref={&mut ai_slot} class="ki-sec ki-ai"/>
				}
			}
		</section>
	);
	code::set_text(&mut app.ui, subject_node, subject);
	if let Some(m) = msg(app, id) {
		m.reword_chars = reword_chars_node;
		m.reword_save = reword_save_node;
	}
	if has_body {
		code::set_text(&mut app.ui, body_node, body.trim_end());
		sync_message(app, id, body_node, more);
	} else if let Some(m) = msg(app, id) {
		m.open = false;
		m.drag = None;
	}
	if let (Some(ai_node), Some(ai)) = (ai_slot, &c.ai) {
		mount_ai(app, id, ai_node, ai, c.id.as_str(), c.head, c.descendants);
	}
	if reword_sum_node != NodeId::default()
		&& let Some(input) = app
			.ui
			.component_state::<TextField>(reword_sum_node)
			.map(|tf| tf.field().input)
	{
		menus::attach_text_field_menu(&mut app.ui, input, false);
	}
	if reword_body_node != NodeId::default()
		&& let Some(input) = app
			.ui
			.component_state::<TextArea>(reword_body_node)
			.map(|ta| ta.area().input)
	{
		menus::attach_text_field_menu(&mut app.ui, input, false);
	}
	if reword_sum_node != NodeId::default()
		&& let Some(rw) = &reword_draft
	{
		let should_focus = msg(app, id).is_some_and(|m| m.reword_focused != rw.stamp);
		if should_focus {
			if let Some(m) = msg(app, id) {
				m.reword_focused = rw.stamp;
			}
			let in_reword = app
				.ui
				.focused()
				.is_some_and(|f| app.ui.closest(f, ".ki-reword").is_some());
			if !in_reword
				&& let Some(input) = app
					.ui
					.component_state::<TextField>(reword_sum_node)
					.map(|tf| tf.field().input)
			{
				app.ui.focus(input);
			}
		}
	}
}

/// Phone toolbar: stash actions, or commit actions appropriate to its push
/// state.
fn mount_pill(
	doc: &mut Document,
	id: u64,
	pill: NodeId,
	c: &CommitFrame,
	detail: Option<&CommitDetail>,
	origin: Origin,
) {
	let local = c.commit.as_ref().is_some_and(|c| c.local);
	let more_commit = c.id.clone();
	ui!(patch doc, pill =>
		<div class="gp-pill gp-cpill" class:gp-tools={c.stash.is_none()} role="toolbar"
			aria-label={tr!("git.inspector_detail.value_actions", value = short(&c.id))}>
			if let Some(stash) = &c.stash {
				<button class="gp-b tp-press tp-btn"
					on:click={DetailAction::PhoneRunSuccess(origin.clone(), stash_op(stash, StashVerb::Apply))}>
					<i:download/>{tr!("git.inspector_detail.apply")}
				</button>
				<button class="gp-b gp-prim tp-press tp-btn"
					on:click={DetailAction::PhonePopStash(id, origin, stash_op(stash, StashVerb::Pop))}>
					<i:rewind/>{tr!("git.inspector_detail.pop")}
				</button>
				<button class="gp-b gp-bad tp-press tp-btn"
					on:click={DetailAction::PhoneDropStash(id, stash.index)}>
					{tr!("git.inspector_detail.drop")}
				</button>
			} else {
				if !c.head {
					<button class="gp-b tp-press tp-btn"
						on:click={DetailAction::PhoneRunSuccess(origin.clone(), Op::CheckoutDetached(c.id.clone()))}>
						<i:commit/><span>{tr!("git.inspector_detail.checkout")}</span>
					</button>
				}
				<button class="gp-b tp-press tp-btn"
					on:click={DetailAction::OpenDialog(origin.clone(), Form::CreateBranch { at: Some(c.id.clone()) })}>
					<i:branch/><span>{tr!("git.inspector_detail.branch")}</span>
				</button>
				if c.head && local {
					<button class="gp-b tp-press tp-btn"
						on:click={DetailAction::OpenDialog(origin.clone(), Form::CreateTag { at: c.id.clone() })}>
						<i:tag/><span>{tr!("git.inspector_detail.tag")}</span>
					</button>
					<button class="gp-b tp-press tp-btn"
						on:click={DetailAction::OpenDialog(origin, Form::EditMessage {
							summary: detail.map_or_default(|d| d.subject.clone()),
							body: detail.map_or_default(|d| d.body.clone()),
						})}>
						<i:pen/><span>{tr!("git.inspector_detail.reword")}</span>
					</button>
				} else if !c.head {
					<button class="gp-b tp-press tp-btn"
						on:click={DetailAction::PhoneRunSuccess(origin, Op::CherryPick(c.id.clone()))}>
						<i:cherry/><span>{tr!("git.inspector_detail.cherry_pick")}</span>
					</button>
				}
				<button class="gp-b gp-dots tp-press tp-btn"
					aria-label={tr!("git.inspector_detail.more_actions")}
					title={tr!("git.inspector_detail.more_actions")}
					on:click={move |doc: &mut Document, ev| {
						doc.emit(ev.current, DetailAction::PhoneMore(id, more_commit.clone(), ev.current));
					}}>
					<i:more/>
				</button>
			}
		</div>
	);
}

fn copy_glyph(doc: &mut Document, button: NodeId) {
	let done = doc.state::<Copied>(button).is_some();
	ui!(retain doc, button =>
		<span class="gp-kvi" class:done={done}>
			<i:{if done { Icon::Check } else { Icon::Copy }}/>
		</span>
	);
}

/// The phone's card of the SHA (a tap copies it, its glyph drawing a check)
/// and the parents (or a stash's base): a tap pushes one's page.
fn mount_phone_meta(app: &mut Tern, id: u64, sec: NodeId, d: &CommitDetail, stash: bool) {
	let key = if stash {
		tr!("git.inspector_detail.base")
	} else {
		tr!("git.inspector_detail.parent")
	};
	let repo = git::root(app, id).and_then(|root| app.session.repos.get(&root));
	let rows = parents(d, stash).iter().map(|p| {
		let subject = repo
			.and_then(|r| r.snap.commits.iter().find(|c| c.id == *p))
			.map_or("", |c| c.subject.as_str());
		(p, subject)
	});
	// Key the copy row by SHA so switching commits also retires its feedback
	// timer.
	let mut copy = NodeId::default();
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec gp-kv">
			for sha in std::iter::once(d.id.clone()), key = sha.clone() {
				<button ref={&mut copy} class="gp-kvr tp-press" aria-label={tr!("git.inspector_detail.copy_sha")}
					on:click={move |doc: &mut Document, ev| {
						doc.emit(ev.current, DetailAction::PhoneCopySha(ev.current, sha.clone()));
					}}>
					<span class="k">{tr!("git.inspector_detail.sha")}</span>
					<span class="v">{&d.id}</span>
				</button>
			}
			for (p, subject) in rows, key = p.clone() {
				<button class="gp-kvr tp-press" title={tr!("git.inspector_detail.open_p", p = p)}
					on:click={DetailAction::PushCommit(id, p.clone())}>
					<span class="k">{key.as_ref()}</span>
					<span class="v"><b>{short(p)}</b><code::Subject props={("s", subject)}/></span>
					<span class="gp-kvi"><i:chev-r/></span>
				</button>
			}
		</section>
	);
	copy_glyph(&mut app.ui, copy);
}

fn parents(d: &CommitDetail, stash: bool) -> &[Oid] {
	if stash {
		&d.parents[..d.parents.len().min(1)]
	} else {
		&d.parents
	}
}

/// Details / Explain segmented switcher shown in its own strip below `.ki-head`
/// so the header title and commit SHA chip never collide at narrow widths.
fn mount_mode_bar(doc: &mut Document, id: u64, sec: NodeId, mode: DetailMode) {
	let seg = Segmented::default()
		.option("details", tr!("git.inspector_detail.details_tab"))
		.option("explain", tr!("git.inspector_detail.explain_tab"))
		.value(match mode {
			DetailMode::Details => "details",
			DetailMode::Explain => "explain",
		});
	ui!(patch doc, sec =>
		<section class="ki-sec ki-mode-row">
			<Segmented props={seg} class="ki-seg ki-mode-seg"
				aria-label={tr!("git.inspector_detail.panel_mode")}
				on:action={move |doc, node, act: &SegmentedAction| {
					let SegmentedAction::Select(val) = act;
					let next = if val == "explain" {
						DetailMode::Explain
					} else {
						DetailMode::Details
					};
					doc.emit(node, DetailAction::SetDetailMode(id, next));
					true
				}}/>
		</section>
	);
}

/// The header's reword, AI, jump-to-graph and copy actions.
fn mount_head_actions(app: &mut Tern, id: u64, acts: NodeId, c: &CommitFrame) {
	let loading = c.ai.as_ref().is_some_and(|a| a.state == AiState::Loading);
	let local = c.commit.as_ref().is_some_and(|c| c.local);
	let ai_title = if local {
		tr!("git.inspector_detail.improve_this_message_with_ai")
	} else {
		tr!("git.inspector_detail.explain_this_commit_with_ai")
	};
	let show_jump = c.stash.is_none() && c.commit.is_some();
	let show_reword = c.stash.is_none() && c.descendants.is_some();
	let reword_open = show_reword
		&& git::view(app, id)
			.and_then(|v| v.inspector.msg.reword.as_ref())
			.is_some_and(|rw| rw.sha == c.id);
	let mut reword_btn = NodeId::default();
	ui!(patch &mut app.ui, acts =>
		<div class="ki-hacts">
			if show_reword {
				<button ref={&mut reword_btn} class="icon-btn ki-reword-btn"
					class:on={reword_open}
					aria-pressed={if reword_open { "true" } else { "false" }}
					title={tr!("git.rebase.reword_commit")}
					aria-label={tr!("git.rebase.reword_commit")}
					on:click={DetailAction::StartReword(id)}>
					<i:pen/>
				</button>
			}
			<button class="icon-btn ki-ai-btn" class:busy={loading} title={ai_title.as_ref()}
				aria-label={ai_title.as_ref()} on:click={DetailAction::AskAiCommit(id)}>
				<i:sparkle/>
				if loading { <span class="ki-spin"/> }
			</button>
			if show_jump {
				<button class="icon-btn" title={tr!("git.inspector_detail.show_in_graph")}
					aria-label={tr!("git.inspector_detail.show_in_graph")}
					on:click={DetailAction::JumpTo(id, c.id.clone())}>
					<i:commit/>
				</button>
			}
			<button class="icon-btn" title={tr!("git.inspector_detail.copy_commit_sha")}
				aria-label={tr!("git.inspector_detail.copy_commit_sha")}
				on:click={DetailAction::Copy(c.id.clone())}>
				<i:copy/>
			</button>
		</div>
	);
	if let Some(m) = msg(app, id) {
		m.reword_btn = reword_btn;
	}
}

fn start_drag(doc: &mut Document, ev: &mut Event, id: u64, body: NodeId) {
	let y0 = ev.y;
	let target = ev.current;
	ev.prevent();
	doc.set_pointer_capture(target);
	doc.add_class(target, "dragging");
	crate::view::defer(doc, move |app| {
		// Heights are px at the sheet's zoom, the pointer moves in window px.
		let z = app.ui.zoom_of(body);
		let h = z.local(app.ui.rect_now(body).raw().h);
		if let Some(m) = msg(app, id) {
			m.drag = Some((y0, h, z));
			m.open = false;
		}
	});
}

fn drag(doc: &mut Document, ev: &Event, id: u64, body: NodeId, more: NodeId) {
	let y = ev.y;
	crate::view::defer(doc, move |app| {
		let Some(m) = msg(app, id) else {
			return;
		};
		let Some((y0, h0, z)) = m.drag else {
			return;
		};
		m.height = Some((h0 + z.local(y - y0)).clamp(MSG_MIN, MSG_MAX).round());
		sync_message(app, id, body, more);
	});
}

fn end_drag(doc: &mut Document, ev: &Event, id: u64) {
	let target = ev.current;
	crate::view::defer(doc, move |app| {
		if msg(app, id).and_then(|m| m.drag.take()).is_some() {
			app.ui.remove_class(target, "dragging");
			files::refill(app, Sheet::Block(id));
		}
	});
}

fn reset_size(doc: &mut Document, id: u64, body: NodeId, more: NodeId) {
	crate::view::defer(doc, move |app| {
		if let Some(m) = msg(app, id) {
			m.height = None;
			m.open = false;
		}
		sync_message(app, id, body, more);
	});
}

/// Stored on the commit message body so the overflow observer is registered
/// once per mounted `<pre>` instead of re-registered on every sync or drag.
#[derive(Clone, Copy)]
struct MessageOverflow {
	more: NodeId,
	open: bool,
}

/// Apply the chosen height and refresh overflow when text or available width
/// changes.
fn sync_message(app: &mut Tern, id: u64, body: NodeId, more: NodeId) {
	let Some(m) = git::view(app, id).map(|v| &v.inspector.msg) else {
		return;
	};
	let (open, height) = (m.open, m.height);
	let ui = &mut app.ui;
	match (open, height) {
		(true, _) => {
			ui.style(body)
				.set(P::MaxHeight, K::None)
				.set(P::Height, K::Auto);
		},
		(false, Some(h)) => {
			ui.style(body).set(P::MaxHeight, K::None).set(P::Height, h);
		},
		(false, None) => {
			ui.style(body).clear(P::MaxHeight).clear(P::Height);
		},
	}
	let label = if open {
		tr!("git.inspector_detail.show_less")
	} else {
		tr!("git.inspector_detail.show_more")
	};
	ui!(patch ui, more =>
		<button class="ki-more" aria-expanded={if open { "true" } else { "false" }}>{label}</button>
	);
	let fresh = ui.state::<MessageOverflow>(body).is_none();
	ui.set_state(body, MessageOverflow { more, open });
	if fresh {
		ui.observe_size(body, |doc, body, _| {
			let Some(&MessageOverflow { more, open }) = doc.state::<MessageOverflow>(body) else {
				return;
			};
			let overflow = doc.max_scroll(body)[1] > 0.5;
			doc.toggle_class(body, "cut", !open && overflow);
			doc.toggle_class(more, "show", open || overflow);
		});
	} else {
		ui.renotify_size(body);
	}
}

/// Keep the same author row as a graph summary acquires its full detail.
fn mount_people(
	app: &mut Tern,
	sec: NodeId,
	author: &str,
	email: &str,
	time: i64,
	detail: Option<&CommitDetail>,
) {
	app.git.avatars.request(&app.session.repos, email);
	let committer = detail.filter(|d| d.committer != author || d.committer_email != email);
	if let Some(d) = committer {
		app.git
			.avatars
			.request(&app.session.repos, &d.committer_email);
	}
	let co_authors: Vec<_> = detail.map_or_default(|d| {
		d.co_authors
			.iter()
			.filter(|co| !co.email.eq_ignore_ascii_case(email))
			.cloned()
			.collect()
	});
	for co in &co_authors {
		app.git.avatars.request(&app.session.repos, &co.email);
	}
	let images = app.git.avatars.images();
	let now = fmt::now();
	let date = fmt::date(time);
	let ago = stencil_time::ago(now, time, stencil_time::Format::COMPACT);
	let when = if now.saturating_sub(time) < 60 || ago == "now" {
		format!("{date} · {ago}")
	} else {
		tr!("git.inspector_detail.value_value2_ago", value = &date, value2 = &ago)
	};
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-people">
			<div class="ki-person">
				<AuthorAvatar name={author} email={email} class="lg" images={images.clone()}/>
				<div class="who">
					<div class="nm"><b>{author}</b><span class="em">{email}</span></div>
					<div class="when" title={date}>{when}</div>
				</div>
			</div>
			if let Some(d) = committer {
				<div class="ki-committer">
					<span class="k">{tr!("git.inspector_detail.committed_by")}</span>
					<AuthorAvatar name={d.committer.clone()} email={d.committer_email.clone()} class="sm" images={images.clone()}/>
					<span class="v" title={format!("{} <{}>", d.committer, d.committer_email)}>
						<b>{&d.committer}</b>{format!(" · {}", fmt::date(d.commit_time))}
					</span>
				</div>
			} else if let Some(d) = detail.filter(|d| d.commit_time != time) {
				<div class="ki-committer">
					<span class="k">{tr!("git.inspector_detail.committed")}</span>
					<span class="v">{fmt::date(d.commit_time)}</span>
				</div>
			}
			if !co_authors.is_empty() {
				<div class="ki-coauthors">
					<span class="k">{tr!("git.inspector_detail.co_authored_by")}</span>
					<div class="list">
						for co in co_authors, key = co.email.clone() {
							<div class="ki-coauthor">
								<AuthorAvatar name={co.name.clone()} email={co.email.clone()} class="sm" images={images.clone()}/>
								<b>{co.name}</b>
								<span class="em">{co.email}</span>
							</div>
						}
					</div>
				</div>
			}
		</section>
	);
}

/// The SHA, signature badge, and parents (with passive commit hover cards).
fn mount_meta(app: &mut Tern, id: u64, sec: NodeId, d: &CommitDetail, stash: bool) {
	let shown = parents(d, stash);
	let parent_label = if stash {
		tr!("git.inspector_detail.base")
	} else if d.parents.len() > 1 {
		tr!("git.inspector_detail.parents")
	} else {
		tr!("git.inspector_detail.parent")
	};
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-meta">
			<div class="ki-kv">
				<span class="k">{tr!("git.inspector_detail.sha")}</span>
				<span class="v sha">{&d.id}</span>
				if let Some(sig) = &d.signature {
					<button class={format!("git-sig {}", peek::sig_tone(sig.status))}
						aria-label={peek::sig_title(sig.status)}
						title={peek::sig_title(sig.status)}
						on:click={{
							let sig = sig.clone();
							move |doc: &mut Document, ev: &mut Event| {
								ev.stop();
								let anchor = ev.current;
								let sig = sig.clone();
								crate::view::defer(doc, move |app| peek::open_signature(app, anchor, &sig));
							}
						}}
						on:pointerenter={{
							let sig = sig.clone();
							move |doc: &mut Document, ev: &mut Event| {
								let anchor = ev.current;
								let sig = sig.clone();
								crate::view::defer_tracked(doc, move |app| peek::hover_signature(app, anchor, sig));
							}
						}}
						on:pointerleave={|doc: &mut Document, ev: &mut Event| {
							let anchor = ev.current;
							crate::view::defer_tracked(doc, move |app| peek::leave_signature(app, anchor));
						}}>
						<i:{peek::sig_icon(sig.status)}/>
					</button>
				}
				<button class="ki-mini" title={tr!("git.inspector_detail.copy_sha")}
					aria-label={tr!("git.inspector_detail.copy_sha")}
					on:click={DetailAction::Copy(d.id.clone())}>
					<i:copy/>
				</button>
			</div>
			<div class="ki-kv">
				<span class="k">{parent_label}</span>
				<span class="v chips">
					if shown.is_empty() {
						<span class="ki-none">{tr!("git.inspector_detail.none_root_commit")}</span>
					} else {
						for p in shown, key = p.clone() {
							<button class="ki-sha"
								on:click={DetailAction::JumpTo(id, p.clone())}
								on:pointerenter={{
									let sha = p.clone();
									move |doc: &mut Document, ev: &mut Event| {
										let anchor = ev.current;
										let sha = sha.clone();
										crate::view::defer_tracked(doc, move |app| {
											peek::hover_commit_repo(app, id, &sha, anchor);
										});
									}
								}}
								on:pointerleave={|doc: &mut Document, ev: &mut Event| {
									let anchor = ev.current;
									crate::view::defer_tracked(doc, move |app| peek::leave_hover(app, anchor));
								}}>
								<i:commit/>{short(p)}
							</button>
						}
					}
				</span>
			</div>
		</section>
	);
}

/// A merge's conflicted paths.
fn mount_conflicts(app: &mut Tern, sec: NodeId, conflicts: &[String]) {
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-conf">
			<div class="ttl"><i:warn/>{tr!("git.inspector_detail.conflicts_resolved_in_merge", count = conflicts.len())}</div>
			<ul>
				for path in conflicts, key = path.clone() {
					<li>{path}</li>
				}
			</ul>
		</section>
	);
}

/// The AI panel: spinner, explanation, proposed message or error.
fn mount_ai(
	app: &mut Tern,
	id: u64,
	sec: NodeId,
	ai: &AiPanel,
	sha: &str,
	head: bool,
	descendants: Option<usize>,
) {
	let title = match ai.task {
		AiAsk::Explain => tr!("git.inspector_detail.explanation"),
		AiAsk::Recompose | AiAsk::Compose | AiAsk::StashMessage => {
			tr!("git.inspector_detail.suggested_message")
		},
	};
	let origin = if head || descendants.is_some() {
		Origin::block(app, id)
	} else {
		None
	};
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-ai">
			<div class="ki-ai-head">
				<i:sparkle/><span class="ttl">{title}</span>
				if let AiState::Text(text) = &ai.state {
					<button class="ki-mini" title={tr!("git.inspector_detail.copy_explanation_as_markdown")}
						aria-label={tr!("git.inspector_detail.copy_explanation")}
						on:click={DetailAction::Copy(text.clone())}><i:copy/></button>
				}
				<button class="ki-mini" title={tr!("git.inspector_detail.dismiss")}
					aria-label={tr!("git.inspector_detail.dismiss")}
					on:click={DetailAction::DismissAi(id)}><i:x/></button>
			</div>
			<div class="ki-ai-body">
				match &ai.state {
					AiState::Loading => {
						<div class="ki-ai-wait">
							<div class="row"><span class="ki-spin"/>{tr!("git.inspector_detail.reading_the_change")}</div>
							<i class="bar w1"/><i class="bar w2"/><i class="bar w3"/>
						</div>
					},
					AiState::Text(text) => {
						<MarkdownView
							props={MarkdownView::default().source(text.as_str())}
							on:action={move |doc, node, act: &MarkdownAction| {
								if let MarkdownAction::Copy(code) = act {
									doc.emit(node, DetailAction::Copy(code.clone()));
									return true;
								}
								false
							}}/>
					},
					AiState::Message { summary, body } => {
						<div class="ki-ai-msg">
							<div class="sum">{summary}</div>
							if !body.trim().is_empty() { <pre class="bd">{body}</pre> }
							<div class="acts">
								if let Some(o) = origin {
									<button class="btn sm accent"
										title={if head {
											tr!("git.inspector_detail.reword_head_tip")
										} else {
											tr!("git.inspector_detail.reword_commit_tip")
										}}
										on:click={DetailAction::Run(o, if head {
											Op::Reword { summary: summary.clone(), body: body.clone() }
										} else {
											Op::RewordCommit {
												sha:     sha.to_owned(),
												summary: summary.clone(),
												body:    body.clone(),
											}
										})}>
										<i:check/>
										if head {
											{tr!("git.inspector_detail.reword_head")}
										} else {
											{tr!("git.inspector_detail.reword_commit")}
										}
									</button>
								}
								<button class="btn sm"
									title={tr!("git.inspector_detail.copy_suggested_tip")}
									on:click={DetailAction::Copy(if body.trim().is_empty() {
									summary.clone()
								} else {
									format!("{summary}\n\n{body}")
								})}>
									<i:copy/>{tr!("git.inspector_detail.copy")}
								</button>
								if !head && descendants.is_none() {
									<span class="note">{tr!("git.inspector_detail.only_head_can_be_reworded_here")}</span>
								}
							</div>
						</div>
					},
					AiState::Failed(error) => {
						<div class="ki-ai-err"><i:warn/><span>{error}</span></div>
					},
				}
			</div>
		</section>
	);
}

/// The files header: title and count, the list toggles, inline filter, then the
/// counts by change kind. `all` is the All files toggle state and whether the
/// tree is still loading (`None`: no toggle).
fn mount_files_head(
	app: &mut Tern,
	id: u64,
	sec: NodeId,
	entries: &[Entry],
	changed: usize,
	filter: &str,
	all: Option<(bool, bool)>,
) {
	let phone = crate::view::phone::on(app);
	let mut mode_slot = NodeId::default();
	let mut filter_slot = None;
	let mut counts = NodeId::default();
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-fsec">
			<div class="ki-fhead">
				<span class="ki-ftitle">{tr!("git.inspector_detail.files")}</span>
				<span class="ki-fn">{changed.to_string()}</span>
				<span class="grow"/>
				<span class="ki-ftools">
					if let Some((on, loading)) = all {
						<button class="ki-toggle" class:on={on}
							title={tr!("git.inspector_detail.show_every_file_of_the_commit")}
							on:click={DetailAction::ToggleAllFiles(id)}>
							<span class="ki-cb" class:on={on}><i:check/></span>{tr!("git.inspector_detail.all_files")}
							if loading { <span class="ki-spin"/> }
						</button>
					}
					<span ref={&mut mode_slot}/>
				</span>
			</div>
			if !phone {
				<div ref={&mut filter_slot}/>
			}
			<div ref={&mut counts} class="ki-counts"/>
		</section>
	);
	files::mount_mode(app, mode_slot, true);
	if let Some(slot) = filter_slot {
		let (matched, total) = files::filter_count(entries, filter);
		files::mount_filter(app, Sheet::Block(id), slot, matched, total);
	}
	files::mount_counts(app, counts, entries, None);
}

/// Placeholder rows while the detail loads.
fn mount_skeleton(app: &mut Tern, sec: NodeId) {
	ui!(patch &mut app.ui, sec =>
		<section class="ki-sec ki-skel">
			<i class="bar w2"/><i class="bar w1"/><i class="bar w3"/><i class="bar w2"/>
		</section>
	);
}

// ------------------------------------------------------------------ range

/// What a multi-commit range or non-contiguous batch frame shows.
#[derive(Clone, Debug, PartialEq)]
pub struct RangeFrame {
	/// Selected ids, newest first.
	pub ids:         Vec<Oid>,
	/// The combined detail (range or batch), once loaded.
	range:           Option<Same<RangeDetail>>,
	/// The selected commits' graph rows.
	commits:         Vec<Commit>,
	/// Active file-list display mode.
	mode:            FileListMode,
	/// Sort flat file lists by file name.
	sort_by_name:    bool,
	/// Inline file filter text.
	filter:          String,
	/// Changed file count in the working tree (for the WIP quick-jump banner).
	wip_files:       usize,
	/// Whether the selected commits are contiguous in the graph.
	contiguous:      bool,
	/// Whether the selection is a valid linear chain at `HEAD` that can be
	/// squashed.
	can_squash:      bool,
	/// Whether cherry-picking the selected commits is applicable.
	can_cherry_pick: bool,
}

/// The frame for the selected `ids`.
pub fn range_frame(
	repo: &RepoSession,
	ids: &[Oid],
	settings: &GitSettings,
	filter: &str,
) -> RangeFrame {
	let head = repo.snap.head.oid();
	let snap_commits = &repo.snap.commits;
	let indices: Vec<Option<usize>> = if ids.is_empty() {
		Vec::new()
	} else if ids.len() > 4 {
		let needed: HashSet<&str> = ids.iter().map(String::as_str).collect();
		let mut pos_by_id: HashMap<&str, usize> =
			HashMap::with_capacity_and_hasher(needed.len(), Default::default());
		for (idx, commit) in snap_commits.iter().enumerate() {
			if needed.contains(commit.id.as_str()) {
				pos_by_id.entry(commit.id.as_str()).or_insert(idx);
				if pos_by_id.len() == needed.len() {
					break;
				}
			}
		}
		ids.iter()
			.map(|id| pos_by_id.get(id.as_str()).copied())
			.collect()
	} else {
		let mut found = vec![None; ids.len()];
		let mut remaining = ids.len();
		for (idx, commit) in snap_commits.iter().enumerate() {
			for (slot, id) in ids.iter().enumerate() {
				if found[slot].is_none() && commit.id == *id {
					found[slot] = Some(idx);
					remaining -= 1;
				}
			}
			if remaining == 0 {
				break;
			}
		}
		found
	};
	let contiguous = indices.len() >= 2
		&& indices.first().copied().flatten().is_some_and(|start| {
			indices
				.iter()
				.enumerate()
				.all(|(offset, &at)| start.checked_add(offset) == at)
		});
	let can_squash = ids.len() >= 2
		&& !repo.snap.working.is_dirty()
		&& head == Some(ids[0].as_str())
		&& indices.windows(2).enumerate().all(|(i, pair)| {
			pair[0].is_some_and(|idx| {
				let commit = &snap_commits[idx];
				commit.parents.len() == 1 && commit.parents[0] == ids[i + 1]
			})
		})
		&& indices
			.last()
			.copied()
			.flatten()
			.is_some_and(|idx| snap_commits[idx].parents.len() == 1);
	let range = repo.range.as_ref().and_then(|r| {
		let matches = if contiguous {
			r.ids.is_empty()
				&& ids.first().is_some_and(|newest| r.newest == *newest)
				&& ids.last().is_some_and(|oldest| r.oldest == *oldest)
		} else {
			r.ids == ids
		};
		matches.then(|| Same(Rc::clone(r)))
	});
	let commits = indices
		.iter()
		.filter_map(|&idx| idx.map(|i| snap_commits[i].clone()))
		.collect();
	RangeFrame {
		ids: ids.to_vec(),
		range,
		commits,
		mode: settings.file_list_mode(),
		sort_by_name: settings.file_sort_by_name,
		filter: filter.to_owned(),
		wip_files: repo.snap.working.files.len(),
		contiguous,
		can_squash,
		can_cherry_pick: !ids.is_empty() && ids.iter().all(|id| head != Some(id.as_str())),
	}
}

/// Default squashed commit message `(summary, body)` from selected commits
/// (oldest first).
pub(in crate::view::git) fn squash_prefill(commits: &[Commit]) -> (String, String) {
	let mut ordered = commits.iter().rev();
	let summary = ordered.next().map_or_default(|c| c.subject.clone());
	let body = ordered
		.map(|c| c.subject.as_str())
		.filter(|s| !s.is_empty())
		.collect::<Vec<_>>()
		.join("\n\n");
	(summary, body)
}

/// Mounts a range's or batch's header and body into block `id`'s inspector.
pub fn mount_range(app: &mut Tern, id: u64, f: &RangeFrame) {
	let (Some(origin), Some(scroll)) =
		(Origin::block(app, id), git::view(app, id).map(|v| v.inspector.panel.lists.scroll))
	else {
		return;
	};
	let n = f.ids.len();
	let (newest, oldest) = (f.ids[0].clone(), f.ids[n - 1].clone());
	let span = format!("{}..{}", short(&oldest), short(&newest));
	let head_tag = if f.contiguous {
		span.clone()
	} else {
		tr!("git.inspector_detail.batch").into_owned()
	};
	super::mount_head(
		app,
		id,
		Icon::Layers,
		&tr!("git.inspector_detail.n_commits", n = n),
		&head_tag,
		HeadActions::Range,
	);
	let authors: HashSet<&str> = f.commits.iter().map(|c| c.email.as_str()).collect();
	let (first, last) = (
		f.commits.iter().map(|c| c.time).min().unwrap_or_default(),
		f.commits.iter().map(|c| c.time).max().unwrap_or_default(),
	);
	let now = fmt::now();
	let when = if fmt::short_date(first, now) == fmt::short_date(last, now) {
		fmt::short_date(first, now)
	} else {
		format!("{} – {}", fmt::short_date(first, now), fmt::short_date(last, now))
	};
	let cherry_ids: Vec<Oid> = f.ids.iter().rev().cloned().collect();
	let (squash_summary, squash_body) = squash_prefill(&f.commits);
	let phone = crate::view::phone::on(app);
	let has_acts = !phone && (f.can_cherry_pick || f.can_squash || f.contiguous);
	for c in &f.commits {
		app.git.avatars.request(&app.session.repos, &c.email);
	}
	let images = app.git.avatars.images();
	let show_wip_jump = !phone && f.wip_files > 0;
	let mut specs = Vec::with_capacity(4);
	if show_wip_jump {
		specs.push(("range_wip_jump", Tag::Section));
	}
	specs.push(("range_msg", Tag::Section));
	if f.range.is_some() {
		specs.push(("range_fhead", Tag::Section));
		specs.push(("range_list", Tag::Div));
	} else {
		specs.push(("range_skel", Tag::Section));
	}
	let mut slots = changes::reconcile_slots(&mut app.ui, scroll, &specs).into_iter();
	if show_wip_jump {
		mount_wip_jump(&mut app.ui, id, slots.next().expect("wip jump"), f.wip_files);
	}
	let range_sec = slots.next().expect("range msg");
	ui!(patch &mut app.ui, range_sec =>
		<section class="ki-sec ki-msg ki-range">
			<h2 class="ki-subject">{tr!("git.inspector_detail.n_commits_selected", n = n)}</h2>
			<div class="ki-range-meta">
				if f.contiguous {
					<span>{span}</span>
					<span class="dot">"·"</span>
				}
				<span>{tr!("git.inspector_detail.count_plural_one_author_other_authors", count = authors.len())}</span>
				<span class="dot">"·"</span>
				<span>{when}</span>
			</div>
			if has_acts {
				<div class="ki-range-acts">
					if f.can_cherry_pick {
						<button class="btn sm tint"
							on:click={DetailAction::Run(origin.clone(), Op::CherryPickMany(cherry_ids))}>
							<i:cherry/>{tr!("git.inspector_detail.cherry_pick_selected")}
						</button>
					}
					if f.can_squash {
						<button class="btn sm"
							on:click={DetailAction::OpenDialog(origin.clone(), Form::Squash {
								oldest: oldest.clone(),
								newest: newest.clone(),
								count: n,
								summary: squash_summary,
								body: squash_body,
							})}>
							<i:layers/>{tr!("git.inspector_detail.squash")}
						</button>
					}
					if f.contiguous {
						<button class="btn sm"
							on:click={DetailAction::CompareRange(origin, oldest.clone(), newest.clone())}>
							<i:diff/>{tr!("git.inspector_detail.compare")}
						</button>
					}
				</div>
			}
			<div class="ki-commits">
				for c in &f.commits, key = c.id.clone() {
					<button class="ki-crow"
						on:click={DetailAction::RangeCommitClick(id, c.id.clone())}
						on:pointerenter={{
							let hover = HoverCommit::from_commit(c);
							move |doc: &mut Document, ev: &mut Event| {
								let anchor = ev.current;
								let hover = hover.clone();
								crate::view::defer_tracked(doc, move |app| peek::hover_commit(app, anchor, hover));
							}
						}}
						on:pointerleave={|doc: &mut Document, ev: &mut Event| {
							let anchor = ev.current;
							crate::view::defer_tracked(doc, move |app| peek::leave_hover(app, anchor));
						}}>
						<AuthorAvatar name={c.author.as_str()} email={c.email.as_str()} class="sm" images={images.clone()}/>
						<code::Subject props={("s", c.subject.as_str())}/>
						<span class="h">{short(&c.id)}</span>
					</button>
				}
			</div>
		</section>
	);
	match &f.range {
		Some(range) => {
			let entries: Vec<Entry> = if f.contiguous {
				range.0.files.iter().map(Entry::committed).collect()
			} else {
				range
					.0
					.files
					.iter()
					.enumerate()
					.map(|(i, file)| {
						let mut entry = Entry::committed(file);
						entry.commit = range.0.file_commits.get(i).cloned();
						entry
					})
					.collect()
			};
			mount_files_head(
				app,
				id,
				slots.next().expect("range files head"),
				&entries,
				entries.len(),
				&f.filter,
				None,
			);
			let list_kind = if f.contiguous {
				ListKind::Range { oldest, newest }
			} else {
				ListKind::Batch(f.ids.clone())
			};
			files::mount(
				app,
				Sheet::Block(id),
				slots.next().expect("range files list"),
				list_kind,
				entries,
			);
		},
		None => mount_skeleton(app, slots.next().expect("range skeleton")),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn label(kind: RefKind, name: &str, local: bool, head: bool) -> RefLabel {
		RefLabel {
			kind,
			name: name.to_owned(),
			local,
			remotes: if local {
				Vec::new()
			} else {
				vec![String::from("origin")]
			},
			head,
			checkout: false,
		}
	}

	#[test]
	fn ref_pills_put_head_then_locals_tags_and_remotes() {
		let refs = [
			label(RefKind::Branch, "r1", false, false),
			label(RefKind::Tag, "v1", false, false),
			label(RefKind::Branch, "dev", true, false),
			label(RefKind::Branch, "r2", false, false),
			label(RefKind::Branch, "main", true, true),
			label(RefKind::Tag, "v2", false, false),
		];
		let names: Vec<&str> = ordered_refs(&refs).map(|r| r.name.as_str()).collect();
		assert_eq!(names, ["main", "dev", "v1", "v2", "r1", "r2"]);
	}

	#[test]
	fn ref_pills_stop_at_the_page() {
		let page = REF_PILLS + git::refs::PAGE;
		let refs: Vec<RefLabel> = (0..=page)
			.map(|i| label(RefKind::Tag, &format!("v{i}"), false, false))
			.collect();
		let count = |refs: &[RefLabel], pages| {
			let (shown, hidden) = pill_refs(refs, pages);
			(shown.len(), hidden)
		};
		assert_eq!(count(&refs[..REF_PILLS], 0), (REF_PILLS, 0), "exactly a page: no more pill");
		assert_eq!(count(&refs[..=REF_PILLS], 0), (REF_PILLS, 1));
		assert_eq!(count(&refs, 1), (page, 1));
		let (shown, hidden) = pill_refs(&refs, 2);
		assert_eq!(hidden, 0);
		assert_eq!(
			shown.last().map(|r| r.name.clone()),
			Some(format!("v{page}")),
			"in listing order"
		);
	}

	/// A refresh that adds a tag to the selected commit yields an unequal row,
	/// while the same snapshot's row stays equal without comparing refs.
	#[test]
	fn row_notices_ref_change() {
		let commit = |refs| Commit {
			id: "a".repeat(40),
			subject: String::new(),
			summary: String::new(),
			author: String::new(),
			email: String::new(),
			time: 0,
			parents: Vec::new(),
			refs,
			local: false,
			signature: None,
			co_authors: Vec::new(),
		};
		let snap = |refs| Rc::new(Snapshot { commits: vec![commit(refs)], ..Snapshot::default() });
		let old = Row { snap: snap(Vec::new()), i: 0 };
		assert!(old == old.clone());
		assert!(old == Row { snap: snap(Vec::new()), i: 0 });
		let tagged = Row { snap: snap(vec![label(RefKind::Tag, "v1", true, false)]), i: 0 };
		assert!(old != tagged);
	}
}

//! Non-blocking inline toolbar prompt queue and 1000ms-delayed activity bar
//! for git blocks.
//!
//! [`PromptQueue`] slides an inline input directly over `.gb-tools` for fast
//! branch creation, rename, tag, and stash-message prompts without opening a
//! modal dialog; `Escape` cancels the active prompt and advances the queue.
//!
//! [`ActivityBar`] tracks long-running git operations (fetch, pull, push,
//! deepen, submodule, worktree, …) against `ui.now`: operations completing in
//! under [`ACTIVITY_DELAY_MS`] (1000 ms) never appear, and hovering the bar
//! pauses dismissal until the pointer leaves.

use std::{cell::Cell, collections::VecDeque, rc::Rc};

use stencil_git::{
	model::{Oid, PullMode, Snapshot, short},
	ops::Op,
	repo::RepoSession,
};
use stencil_i18n::tr;
use stencil_kit::{Dialog as KitDialog, DialogHandle, Side as DialogSide};
use stencil_ui::{Document, Event, Key, NodeId, ui};
use tern_icons::Icon;

use super::{Origin, dialog};
use crate::view::Tern;

/// Delay before the bottom activity bar appears for a long-running operation.
pub const ACTIVITY_DELAY_MS: f64 = 1000.0;

/// Whether a rejected push operation can safely offer recovery (`Pull & Retry`
/// and `Force Push (--force-with-lease)`): always for
/// [`Op::Push { force: false }`], and for [`Op::PushBranch`] only when `local`
/// is the checked-out `HEAD` branch targeting its configured upstream (or
/// default remote with matching branch name).
fn can_recover_push(snap: Option<&Snapshot>, op: &Op) -> bool {
	force_push_op(snap, op).is_some()
}

/// Returns the `--force-with-lease` retry operation for a rejected push when
/// safe to offer: always for [`Op::Push { force: false }`], and for
/// [`Op::PushBranch`] when `local` is the checked-out `HEAD` branch targeting
/// its configured upstream (or default remote with matching branch name).
fn force_push_op(snap: Option<&Snapshot>, op: &Op) -> Option<Op> {
	match op {
		Op::Push { force: false } => Some(Op::Push { force: true }),
		Op::PushBranch { local, remote, remote_branch } => {
			let snap = snap?;
			if snap.head.branch() != Some(local.as_str()) {
				return None;
			}
			let branch = snap
				.branches
				.iter()
				.find(|b| b.remote.is_none() && b.name == *local)?;
			let target = format!("{remote}/{remote_branch}");
			let matches_upstream = branch.upstream.as_deref() == Some(target.as_str());
			let matches_default = branch.upstream.is_none()
				&& local == remote_branch
				&& (remote == "origin" || snap.remotes.len() == 1);
			(matches_upstream || matches_default).then_some(Op::Push { force: true })
		},
		_ => None,
	}
}

/// Concise single-line summary extracted from git's push rejection stderr.
fn push_rejected_summary(detail: &str) -> String {
	let picked = detail
		.lines()
		.map(str::trim)
		.find(|line| {
			let lower = line.to_ascii_lowercase();
			!line.is_empty()
				&& (lower.contains("rejected")
					|| lower.contains("non-fast-forward")
					|| lower.contains("fetch first"))
		})
		.or_else(|| detail.lines().map(str::trim).find(|line| !line.is_empty()))
		.unwrap_or_default();
	let mut out: String = picked.chars().take(96).collect();
	if picked.chars().count() > 96 {
		out.push('…');
	}
	out
}

/// One non-blocking inline toolbar prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
	/// Create and check out a new branch at `at` (or `HEAD`).
	CreateBranch {
		/// Optional start commit.
		at: Option<Oid>,
	},
	/// Rename local branch `from`.
	RenameBranch {
		/// Current branch name.
		from: String,
	},
	/// Create a lightweight tag at commit `at`.
	CreateTag {
		/// Target commit.
		at: Oid,
	},
	/// Stash all working-tree changes with an optional message.
	StashMessage,
	/// Non-fast-forward push rejection recovery prompt (`Pull & Retry` /
	/// `Force Push (--force-with-lease)`).
	PushRejected {
		/// The rejected push operation to retry after pulling.
		op:     Op,
		/// Git's stderr detail.
		detail: String,
	},
}

/// A queued prompt entry with its initial field text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptRequest {
	/// What the prompt creates or runs.
	pub kind:    PromptKind,
	/// Initial text in the input.
	pub initial: String,
}

impl PromptRequest {
	/// New branch prompt.
	pub const fn create_branch(at: Option<Oid>) -> Self {
		Self { kind: PromptKind::CreateBranch { at }, initial: String::new() }
	}

	/// Rename branch prompt prefilled with `from`.
	pub fn rename_branch(from: String) -> Self {
		Self { initial: from.clone(), kind: PromptKind::RenameBranch { from } }
	}

	/// New tag prompt at commit `at`.
	pub const fn create_tag(at: Oid) -> Self {
		Self { kind: PromptKind::CreateTag { at }, initial: String::new() }
	}

	/// Stash message prompt.
	pub const fn stash_message() -> Self {
		Self { kind: PromptKind::StashMessage, initial: String::new() }
	}

	/// Non-fast-forward push rejection recovery prompt.
	pub const fn push_rejected(op: Op, detail: String) -> Self {
		Self { kind: PromptKind::PushRejected { op, detail }, initial: String::new() }
	}

	/// Leading icon for the inline bar.
	pub const fn icon(&self) -> Icon {
		match self.kind {
			PromptKind::CreateBranch { .. } => Icon::Branch,
			PromptKind::RenameBranch { .. } => Icon::Pen,
			PromptKind::CreateTag { .. } => Icon::Tag,
			PromptKind::StashMessage => Icon::Stash,
			PromptKind::PushRejected { .. } => Icon::Warn,
		}
	}

	/// Short prompt label shown before the input.
	pub fn label(&self) -> String {
		match &self.kind {
			PromptKind::CreateBranch { at: Some(id) } => {
				tr!("git.prompt.branch_at", commit = short(id))
			},
			PromptKind::CreateBranch { at: None } => tr!("git.prompt.new_branch").into_owned(),
			PromptKind::RenameBranch { from } => tr!("git.prompt.rename_branch", name = from),
			PromptKind::CreateTag { at } => tr!("git.prompt.tag_at", commit = short(at)),
			PromptKind::StashMessage => tr!("git.prompt.stash_message").into_owned(),
			PromptKind::PushRejected { .. } => tr!("git.prompt.push_rejected").into_owned(),
		}
	}

	/// Input placeholder text.
	pub fn placeholder(&self) -> String {
		match &self.kind {
			PromptKind::CreateBranch { .. } => tr!("git.dialog.feature_my_change").into_owned(),
			PromptKind::RenameBranch { .. } => tr!("git.dialog.new_name").into_owned(),
			PromptKind::CreateTag { .. } => String::from("v1.0.0"),
			PromptKind::StashMessage => tr!("git.prompt.optional_message").into_owned(),
			PromptKind::PushRejected { .. } => String::new(),
		}
	}

	/// Primary confirm button text.
	pub fn confirm_label(&self) -> String {
		match &self.kind {
			PromptKind::CreateBranch { .. } => tr!("git.dialog.create").into_owned(),
			PromptKind::RenameBranch { .. } => tr!("git.dialog.rename").into_owned(),
			PromptKind::CreateTag { .. } => tr!("git.dialog.create").into_owned(),
			PromptKind::StashMessage => tr!("git.dialog.stash").into_owned(),
			PromptKind::PushRejected { .. } => tr!("git.prompt.pull_and_retry").into_owned(),
		}
	}
}

/// FIFO queue of inline toolbar prompts for one git block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptQueue {
	queue:          VecDeque<PromptRequest>,
	/// Current text in the active prompt's input.
	pub value:      String,
	/// Inline validation message, if any.
	pub error:      Option<String>,
	/// Monotonic generation bumped whenever the active prompt changes.
	pub revision:   u64,
	/// Whether the newly opened prompt input still needs initial focus.
	pub want_focus: bool,
}

impl PromptQueue {
	/// Enqueues `req`; if idle, opens it immediately.
	pub fn enqueue(&mut self, req: PromptRequest) {
		if matches!(req.kind, PromptKind::PushRejected { .. })
			&& let Some(existing) = self
				.queue
				.iter_mut()
				.find(|r| matches!(r.kind, PromptKind::PushRejected { .. }))
		{
			*existing = req;
			self.revision = self.revision.wrapping_add(1);
			return;
		}
		let was_empty = self.queue.is_empty();
		if was_empty {
			self.value.clone_from(&req.initial);
			self.error = None;
			self.revision = self.revision.wrapping_add(1);
			self.want_focus = !matches!(req.kind, PromptKind::PushRejected { .. });
		}
		self.queue.push_back(req);
	}

	/// The currently active prompt at the head of the queue.
	pub fn active(&self) -> Option<&PromptRequest> {
		self.queue.front()
	}

	/// Number of queued prompts including the active one.
	pub const fn len(&self) -> usize {
		self.queue.len()
	}

	/// Whether no prompt is active.
	pub const fn is_empty(&self) -> bool {
		self.queue.is_empty()
	}

	/// Updates the active input text and clears any stale validation error.
	pub fn set_value(&mut self, value: String) {
		self.value = value;
		self.error = None;
	}

	/// Validates the current value against existing branch/tag names and
	/// produces the resulting [`Op`] without mutating the queue.
	pub fn validate(
		&self,
		existing_branches: &[&str],
		existing_tags: &[&str],
	) -> Result<Op, String> {
		let Some(req) = self.active() else {
			return Err(String::new());
		};
		let text = self.value.trim();
		match &req.kind {
			PromptKind::CreateBranch { at } => {
				if let Some(err) = dialog::ref_name_error(text) {
					return Err(err.into_owned());
				}
				if existing_branches.contains(&text) {
					return Err(tr!("git.dialog.a_branch_named_name_already_exists", name = text));
				}
				Ok(Op::CreateBranch { name: text.to_owned(), at: at.clone() })
			},
			PromptKind::RenameBranch { from } => {
				if let Some(err) = dialog::ref_name_error(text) {
					return Err(err.into_owned());
				}
				if text == from {
					return Err(tr!("git.dialog.enter_a_different_name").into_owned());
				}
				if existing_branches.contains(&text) {
					return Err(tr!("git.dialog.a_branch_named_to_already_exists", to = text));
				}
				Ok(Op::RenameBranch { from: from.clone(), to: text.to_owned() })
			},
			PromptKind::CreateTag { at } => {
				if let Some(err) = dialog::ref_name_error(text) {
					return Err(err.into_owned());
				}
				if existing_tags.contains(&text) {
					return Err(tr!("git.dialog.a_tag_named_name_already_exists", name = text));
				}
				Ok(Op::CreateTag { name: text.to_owned(), at: at.clone(), message: None })
			},
			PromptKind::StashMessage => {
				let msg = (!text.is_empty()).then(|| text.to_owned());
				Ok(Op::Stash(msg))
			},
			PromptKind::PushRejected { op, .. } => Ok(op.clone()),
		}
	}

	/// Validates and pops the active prompt, advancing to the next queued one.
	pub fn submit(
		&mut self,
		existing_branches: &[&str],
		existing_tags: &[&str],
	) -> Result<Op, String> {
		match self.validate(existing_branches, existing_tags) {
			Ok(op) => {
				self.advance();
				Ok(op)
			},
			Err(err) => {
				self.error = Some(err.clone());
				Err(err)
			},
		}
	}

	/// Cancels the active prompt (`Escape`), advancing to the next queued one.
	/// Returns `true` if a prompt was active and cancelled.
	pub fn cancel(&mut self) -> bool {
		if self.queue.is_empty() {
			return false;
		}
		self.advance();
		true
	}

	fn advance(&mut self) {
		self.queue.pop_front();
		self.error = None;
		self.revision = self.revision.wrapping_add(1);
		if let Some(next) = self.queue.front() {
			self.value.clone_from(&next.initial);
			self.want_focus = !matches!(next.kind, PromptKind::PushRejected { .. });
		} else {
			self.value.clear();
			self.want_focus = false;
		}
	}
}

/// 1000ms-delayed bottom activity bar state driven strictly by `ui.now`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActivityBar {
	/// `ui.now` timestamp when the current long-running op started.
	started_ms:      Option<f64>,
	/// Display label of the running operation.
	pub label:       String,
	/// Whether the bar is currently visible.
	pub visible:     bool,
	/// Whether the pointer is hovering the bar (pauses dismissal).
	pub hovered:     bool,
	/// Operation finished while hovered; dismiss as soon as pointer leaves.
	pending_dismiss: bool,
	/// A reveal timer is already scheduled for the current `started_ms`.
	pub timer_armed: bool,
}

impl ActivityBar {
	/// Updates activity state for `now_ms` (`ui.now`) and the current running
	/// operation label (if any). Returns `Some(wait_ms)` when a reveal timer
	/// should be scheduled for the remaining delay before showing.
	pub fn sync(&mut self, now_ms: f64, running_label: Option<&str>) -> Option<f64> {
		if let Some(label) = running_label {
			self.pending_dismiss = false;
			if self.label != label {
				self.label.clear();
				self.label.push_str(label);
			}
			let started = *self.started_ms.get_or_insert(now_ms);
			let elapsed = (now_ms - started).max(0.0);
			if elapsed >= ACTIVITY_DELAY_MS {
				self.visible = true;
				self.timer_armed = false;
				None
			} else {
				let remaining = (ACTIVITY_DELAY_MS - elapsed).max(1.0);
				if self.timer_armed {
					None
				} else {
					self.timer_armed = true;
					Some(remaining)
				}
			}
		} else {
			self.started_ms = None;
			self.timer_armed = false;
			if self.visible && self.hovered {
				self.pending_dismiss = true;
			} else {
				self.visible = false;
				self.pending_dismiss = false;
				self.label.clear();
			}
			None
		}
	}

	/// Updates hover state; returns `true` when leaving the bar completes a
	/// deferred dismissal.
	pub fn set_hovered(&mut self, hovered: bool) -> bool {
		self.hovered = hovered;
		if !hovered && self.pending_dismiss {
			self.visible = false;
			self.pending_dismiss = false;
			self.label.clear();
			return true;
		}
		false
	}

	/// Marks a scheduled reveal timer as fired so the next sync re-evaluates.
	pub const fn timer_fired(&mut self) {
		self.timer_armed = false;
	}

	/// Clears all running, visible, hover, and timer state (used when entering
	/// phone mode so a previously hovered desktop bar never revives as a stuck
	/// ghost bar upon returning to desktop).
	pub fn reset(&mut self) {
		self.started_ms = None;
		self.label.clear();
		self.visible = false;
		self.hovered = false;
		self.pending_dismiss = false;
		self.timer_armed = false;
	}
}

/// Actions emitted by the inline toolbar prompt bar.
#[derive(Clone)]
enum InlineAction {
	Input(String),
	Submit,
	PullAndRetry,
	ForcePush,
	Cancel,
}

/// Currently open no-block / phone push-rejected recovery modal, stored on
/// `<body>` so repeated rejections replace it cleanly.
struct PushRejectedModal(Option<DialogHandle>);

/// Closes any currently open push-rejected recovery modal.
fn close_push_rejected_modal(ui: &mut Document) {
	let body = ui.body();
	if let Some(handle) = ui
		.state_mut::<PushRejectedModal>(body)
		.and_then(|m| m.0.take())
	{
		handle.close(ui);
	}
}

/// Opens a modal recovery alert offering `Pull & Retry` alongside
/// `Force Push (--force-with-lease)` when no desktop git block is mounted (or
/// on the phone).
fn open_push_rejected_modal(app: &mut Tern, origin: &Origin, op: Op, detail: &str) {
	let force_op = force_push_op(app.session.repos.get(&origin.root).map(|r| &*r.snap), &op);
	if force_op.is_none() {
		return;
	}
	close_push_rejected_modal(&mut app.ui);
	let body_text = if detail.trim().is_empty() {
		tr!("git.prompt.push_rejected_body").into_owned()
	} else {
		push_rejected_summary(detail)
	};
	let slot: Rc<Cell<Option<DialogHandle>>> = Rc::new(Cell::new(None));
	let close_slot = Rc::clone(&slot);
	let pull_slot = Rc::clone(&slot);
	let pull_origin = origin.clone();
	let retry_op = op;
	let mut modal = KitDialog::new(tr!("git.prompt.push_rejected"))
		.icon(Icon::Warn)
		.alert()
		.dismiss_on_backdrop()
		.primary(tr!("git.prompt.pull_and_retry"), move |doc| {
			let handle = pull_slot.take();
			let origin = pull_origin.clone();
			let retry_op = retry_op.clone();
			crate::view::defer(doc, move |app| {
				if let Some(h) = handle {
					h.close(&mut app.ui);
				}
				let body = app.ui.body();
				if let Some(state) = app.ui.state_mut::<PushRejectedModal>(body) {
					state.0 = None;
				}
				let mode = match app.session.settings.git.pull_mode {
					PullMode::FetchAll => PullMode::FastForward,
					other => other,
				};
				let block = origin.block.unwrap_or(0);
				if dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::PullAndRetryPush {
					block,
					mode,
					op: retry_op.clone(),
				}) {
					app.render();
					return;
				}
				start_pull_and_retry(app, block, &origin, mode, retry_op);
			});
		})
		.on_close(move |doc| {
			close_slot.set(None);
			crate::view::defer(doc, |app| {
				let body = app.ui.body();
				if let Some(state) = app.ui.state_mut::<PushRejectedModal>(body) {
					state.0 = None;
				}
				app.render();
			});
		});
	if let Some(force_op) = force_op {
		let force_slot = Rc::clone(&slot);
		let force_origin = origin.clone();
		modal = modal.button(tr!("git.prompt.force_push_lease"), DialogSide::Trail, move |doc| {
			let handle = force_slot.take();
			let origin = force_origin.clone();
			let force_op = force_op.clone();
			crate::view::defer(doc, move |app| {
				if let Some(h) = handle {
					h.close(&mut app.ui);
				}
				let body = app.ui.body();
				if let Some(state) = app.ui.state_mut::<PushRejectedModal>(body) {
					state.0 = None;
				}
				confirm_force_push(app, &origin, force_op);
			});
		});
	}
	let body = app.ui.body();
	let handle = modal.open(&mut app.ui, body);
	slot.set(Some(handle));
	app.ui.set_state(body, PushRejectedModal(Some(handle)));
	app.ui
		.attach_component_sheets(handle.layer, stencil_kit::DIALOG_HOST, &[
			super::DIALOG,
			super::REPO_PHONE,
		]);
	ui!(retain &mut app.ui, handle.body => <p class="dlg-text">{body_text}</p>);
}

/// Asks before `op` (a force push) runs: once a fetch, automatic ones
/// included, has seen what others pushed, the lease no longer protects it.
fn confirm_force_push(app: &mut Tern, origin: &Origin, op: Op) {
	dialog::open(app, origin, dialog::Form::Confirm {
		title: tr!("git.palette.force_push").into_owned(),
		body: tr!("git.palette.force_push_warning").into_owned(),
		action: tr!("git.palette.force_push_2").into_owned(),
		danger: true,
		op,
	});
}

/// Enqueues an inline toolbar prompt on git block `id` (or falls back to a
/// modal dialog when the action did not originate from a mounted git block).
pub fn open(app: &mut Tern, origin: &Origin, req: PromptRequest) {
	if !crate::view::phone::on(app)
		&& let Some(id) = origin.block
		&& let Some(view) = super::view_mut(app, id)
	{
		view.prompts.enqueue(req);
		app.render();
		return;
	}
	let form = match req.kind {
		PromptKind::CreateBranch { at } => dialog::Form::CreateBranch { at },
		PromptKind::RenameBranch { from } => dialog::Form::RenameBranch { name: from },
		PromptKind::CreateTag { at } => dialog::Form::CreateTag { at },
		PromptKind::StashMessage => dialog::Form::Stash,
		PromptKind::PushRejected { op, detail } => {
			open_push_rejected_modal(app, origin, op, &detail);
			return;
		},
	};
	dialog::open(app, origin, form);
}

/// Cancels the active inline prompt on git block `id`, returning `true` if one
/// was open.
pub fn cancel(app: &mut Tern, id: u64) -> bool {
	let Some(view) = super::view_mut(app, id) else {
		return false;
	};
	if !view.prompts.cancel() {
		return false;
	}
	app.render();
	if !is_open(app, id) {
		super::graph::focus(app, id);
	}
	true
}

/// Whether git block `id` currently shows an active inline toolbar prompt.
pub fn is_open(app: &Tern, id: u64) -> bool {
	!crate::view::phone::on(app) && super::view(app, id).is_some_and(|v| !v.prompts.is_empty())
}

/// Memoized render key stored on `.gb-tools` (`host`) so [`sync_overlay`]
/// skips `ui!(retain ...)` when nothing changed or when no prompt is active
/// and the overlay is already hidden.
#[derive(PartialEq, Eq)]
struct OverlayMemo {
	active_key: Option<(u64, usize, bool)>,
	error:      Option<String>,
	phone:      bool,
	i18n_rev:   u64,
}

/// Syncs the inline prompt overlay inside `.gb-tools` for git block `id`.
pub(super) fn sync_overlay(app: &mut Tern, id: u64, host: NodeId) {
	let phone = crate::view::phone::on(app);
	// Drain any non-fast-forward push rejection reported by this block's repo.
	if let Some(root) = super::root(app, id)
		&& let Some(rejected) = app
			.session
			.repos
			.get_mut(&root)
			.and_then(RepoSession::take_push_rejected)
	{
		if phone {
			if let Some(origin) = Origin::block(app, id) {
				open(app, &origin, PromptRequest::push_rejected(rejected.op, rejected.detail));
			}
		} else if let Some(view) = super::view_mut(app, id) {
			view
				.prompts
				.enqueue(PromptRequest::push_rejected(rejected.op, rejected.detail));
		}
	}

	let Some(view) = super::view(app, id) else {
		return;
	};
	let has_active = !phone && !view.prompts.is_empty();
	// Fast path: when no prompt is active and the overlay is already hidden
	// (or has never been mounted on `host`), skip `ui!(retain ...)` entirely.
	if !has_active
		&& app
			.ui
			.state::<OverlayMemo>(host)
			.is_none_or(|m| m.active_key.is_none())
	{
		return;
	}

	let i18n_rev = stencil_i18n::revision();
	let snap = super::repo(app, id).map(|r| &*r.snap);
	let active_key = if has_active {
		let recoverable = view.prompts.active().is_some_and(|req| match &req.kind {
			PromptKind::PushRejected { op, .. } => can_recover_push(snap, op),
			_ => false,
		});
		Some((view.prompts.revision, view.prompts.len(), recoverable))
	} else {
		None
	};
	if !view.prompts.want_focus
		&& app.ui.state::<OverlayMemo>(host).is_some_and(|m| {
			m.active_key == active_key
				&& m.error.as_deref() == view.prompts.error.as_deref()
				&& m.phone == phone
				&& m.i18n_rev == i18n_rev
		}) {
		return;
	}

	let active = (!phone).then(|| view.prompts.active().cloned()).flatten();
	let value = view.prompts.value.clone();
	let error = view.prompts.error.clone();
	let queued = view.prompts.len();
	let revision = view.prompts.revision;
	let want_focus = view.prompts.want_focus;
	let push_rejected_meta = active.as_ref().and_then(|req| match &req.kind {
		PromptKind::PushRejected { op, detail } => {
			let recoverable = can_recover_push(snap, op);
			Some((push_rejected_summary(detail), recoverable, recoverable))
		},
		_ => None,
	});
	app.ui.toggle_class(host, "prompt-open", active.is_some());

	struct InlineBound;
	if app.ui.state::<InlineBound>(host).is_none() {
		app.ui.set_state(host, InlineBound);
		app.ui.on_action::<InlineAction>(host, move |doc, act| {
			let act = act.clone();
			crate::view::defer(doc, move |app| handle_inline(app, id, host, &act));
			true
		});
	}

	let mut input_node = NodeId::default();
	ui!(retain &mut app.ui, host =>
		<div class="gb-prompt" class:open={active.is_some()} role="region"
			aria-label={tr!("git.prompt.inline_prompt")}>
			if let Some(req) = &active {
				<span class="gb-pr-ic"><i:{req.icon()}/></span>
				<span class="gb-pr-lbl">{req.label()}</span>
				if queued > 1 {
					<span class="gb-pr-q">{format!("1/{queued}")}</span>
				}
				if let Some((summary, recoverable, can_force)) = &push_rejected_meta {
					if !summary.is_empty() {
						<span class="gb-pr-err" role="alert">{summary.as_str()}</span>
					}
					if *recoverable {
						<button class="btn sm accent gb-pr-ok" on:click={InlineAction::PullAndRetry}>
							{tr!("git.prompt.pull_and_retry")}
						</button>
					}
					if *can_force {
						<button class="btn sm bad" on:click={InlineAction::ForcePush}>
							{tr!("git.prompt.force_push_lease")}
						</button>
					}
				} else {
					<input ref={&mut input_node} class="gb-pr-in"
						class:bad={error.is_some()}
						type="text"
						placeholder={req.placeholder()}
						autocomplete="off"
						spellcheck="false"
						on:pointerdown={|doc: &mut Document, ev: &mut Event| {
							super::graph::on_text_field_context(doc, ev);
						}}
						on:input={|doc: &mut Document, ev: &mut Event| {
							let v = doc.input_value(ev.current).to_owned();
							doc.emit(ev.current, InlineAction::Input(v));
						}}
						on:keydown={|doc: &mut Document, ev: &mut Event| {
							match ev.key {
								Some(Key::Enter) => {
									ev.prevent();
									ev.stop();
									doc.emit(ev.current, InlineAction::Submit);
								},
								Some(Key::Escape) => {
									ev.prevent();
									ev.stop();
									doc.emit(ev.current, InlineAction::Cancel);
								},
								_ => {},
							}
						}}/>
					if let Some(err) = &error {
						<span class="gb-pr-err" role="alert">{err.as_str()}</span>
					}
					<button class="btn sm accent gb-pr-ok" on:click={InlineAction::Submit}>
						{req.confirm_label()}
					</button>
				}
				<button class="icon-btn gb-pr-x"
					aria-label={tr!("git.changes_wip.cancel")}
					title={tr!("git.inspector.close_esc")}
					on:click={InlineAction::Cancel}><i:x/></button>
			}
		</div>
	);

	app.ui.set_state(host, OverlayMemo {
		active_key,
		error: active.as_ref().and(error),
		phone,
		i18n_rev,
	});

	if active.is_some() && app.ui.contains(input_node) {
		struct PromptRev(u64);
		let reset = app
			.ui
			.state::<PromptRev>(input_node)
			.is_none_or(|r| r.0 != revision);
		if reset {
			app.ui.set_state(input_node, PromptRev(revision));
			app.ui.set_input_value(input_node, &value);
		}
		if want_focus {
			if let Some(view) = super::view_mut(app, id) {
				view.prompts.want_focus = false;
			}
			app.ui.focus(input_node);
		}
	}
}

/// Cancels any active push-rejection prompt on git block `id`, starts an
/// observed pull with `mode`, and queues `retry_op` to run if the pull
/// succeeds.
pub(super) fn start_pull_and_retry(
	app: &mut Tern,
	id: u64,
	origin: &Origin,
	mode: PullMode,
	retry_op: Op,
) {
	let snap = app.session.repos.get(&origin.root).map(|r| &*r.snap);
	if !can_recover_push(snap, &retry_op) {
		return;
	}
	if let Some(view) = super::view_mut(app, id)
		&& matches!(view.prompts.active().map(|r| &r.kind), Some(PromptKind::PushRejected { .. }))
	{
		view.prompts.cancel();
	}
	let observed = app
		.session
		.repos
		.get_mut(&origin.root)
		.and_then(|repo| repo.run_observed(Op::Pull(mode)).ok());
	if let Some(rx) = observed {
		super::queue_push_retry(app, origin.clone(), rx, retry_op);
	} else {
		super::pull(app, origin, Some(mode));
	}
	app.render();
	if super::view(app, id).is_some() && !is_open(app, id) {
		super::graph::focus(app, id);
	}
}

fn handle_inline(app: &mut Tern, id: u64, host: NodeId, act: &InlineAction) {
	match act {
		InlineAction::Input(text) => {
			let cleared_error = super::view_mut(app, id).is_some_and(|view| {
				let had_error = view.prompts.error.is_some();
				view.prompts.set_value(text.clone());
				had_error
			});
			if cleared_error && app.ui.contains(host) {
				sync_overlay(app, id, host);
			}
		},
		InlineAction::Cancel => {
			cancel(app, id);
		},
		InlineAction::PullAndRetry => {
			let Some(origin) = Origin::block(app, id) else {
				return;
			};
			let snap = app.session.repos.get(&origin.root).map(|r| &*r.snap);
			let retry_op = super::view(app, id).and_then(|v| match &v.prompts.active()?.kind {
				PromptKind::PushRejected { op, .. } if can_recover_push(snap, op) => Some(op.clone()),
				_ => None,
			});
			let Some(retry_op) = retry_op else {
				return;
			};
			let mode = match app.session.settings.git.pull_mode {
				PullMode::FetchAll => PullMode::FastForward,
				other => other,
			};
			if dialog::guard_unsaved(app, &origin, dialog::AfterUnsaved::PullAndRetryPush {
				block: id,
				mode,
				op: retry_op.clone(),
			}) {
				app.render();
				return;
			}
			start_pull_and_retry(app, id, &origin, mode, retry_op);
		},
		InlineAction::ForcePush => {
			let Some(origin) = Origin::block(app, id) else {
				return;
			};
			let snap = app.session.repos.get(&origin.root).map(|r| &*r.snap);
			let force_op = super::view(app, id).and_then(|v| match &v.prompts.active()?.kind {
				PromptKind::PushRejected { op, .. } => force_push_op(snap, op),
				_ => None,
			});
			let Some(force_op) = force_op else {
				return;
			};
			if let Some(view) = super::view_mut(app, id) {
				view.prompts.cancel();
			}
			confirm_force_push(app, &origin, force_op);
		},
		InlineAction::Submit => {
			let Some(origin) = Origin::block(app, id) else {
				return;
			};
			let (branches, tags): (Vec<String>, Vec<String>) =
				app.session.repos.get(&origin.root).map_or_default(|r| {
					let b = r
						.snap
						.branches
						.iter()
						.filter(|b| b.remote.is_none())
						.map(|b| b.name.clone())
						.collect();
					let t = r.snap.tags.iter().map(|t| t.name.clone()).collect();
					(b, t)
				});
			let b_refs: Vec<&str> = branches.iter().map(String::as_str).collect();
			let t_refs: Vec<&str> = tags.iter().map(String::as_str).collect();
			let submitted = super::view_mut(app, id).map(|v| v.prompts.submit(&b_refs, &t_refs));
			match submitted {
				Some(Ok(op)) => {
					super::run(app, &origin, op);
					app.render();
					if !is_open(app, id) {
						super::graph::focus(app, id);
					}
				},
				Some(Err(_)) => app.render(),
				None => {},
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn prompt_queue_enqueues_validates_submits_and_cancels_in_fifo_order() {
		let mut q = PromptQueue::default();
		assert!(q.is_empty());
		assert!(!q.cancel());

		q.enqueue(PromptRequest::create_branch(None));
		q.enqueue(PromptRequest::rename_branch(String::from("dev")));
		q.enqueue(PromptRequest::create_tag(String::from("deadbeef1234567890")));
		assert_eq!(q.len(), 3);
		assert!(matches!(q.active().unwrap().kind, PromptKind::CreateBranch { at: None }));

		// Invalid branch name keeps prompt open and records an error.
		q.set_value(String::from("bad branch name"));
		assert!(q.submit(&["main"], &[]).is_err());
		assert!(q.error.is_some());
		assert_eq!(q.len(), 3);

		// Duplicate branch name is rejected.
		q.set_value(String::from("main"));
		assert!(q.submit(&["main"], &[]).is_err());

		// Valid branch submits and advances to the queued rename prompt
		// (prefilled with "dev").
		q.set_value(String::from("feat/inline"));
		let op = q.submit(&["main"], &[]).unwrap();
		assert_eq!(op, Op::CreateBranch { name: String::from("feat/inline"), at: None });
		assert_eq!(q.len(), 2);
		assert_eq!(q.value, "dev");
		assert!(q.error.is_none());

		// Escape cancels rename and advances to tag prompt.
		assert!(q.cancel());
		assert_eq!(q.len(), 1);
		assert!(matches!(q.active().unwrap().kind, PromptKind::CreateTag { .. }));
		assert_eq!(q.value, "");

		// Tag validates duplicates and succeeds on fresh tag.
		q.set_value(String::from("v1.0.0"));
		assert!(q.submit(&[], &["v1.0.0"]).is_err());
		q.set_value(String::from("v1.1.0"));
		let op = q.submit(&[], &["v1.0.0"]).unwrap();
		assert_eq!(op, Op::CreateTag {
			name:    String::from("v1.1.0"),
			at:      String::from("deadbeef1234567890"),
			message: None,
		});
		assert!(q.is_empty());
	}

	#[test]
	fn activity_bar_delays_1000ms_and_pauses_dismissal_while_hovered() {
		let mut bar = ActivityBar::default();
		// Fast op finishes before 1000ms -> never visible.
		let wait = bar.sync(100.0, Some("Fetching…"));
		assert_eq!(wait, Some(1000.0));
		assert!(!bar.visible);
		assert_eq!(bar.sync(500.0, None), None);
		assert!(!bar.visible);

		// Long op crosses 1000ms threshold -> becomes visible.
		assert_eq!(bar.sync(2000.0, Some("Pushing…")), Some(1000.0));
		assert!(!bar.visible);
		bar.timer_fired();
		assert_eq!(bar.sync(2600.0, Some("Pushing…")), Some(400.0));
		assert!(!bar.visible);
		bar.timer_fired();
		assert_eq!(bar.sync(3000.0, Some("Pushing…")), None);
		assert!(bar.visible);
		assert_eq!(bar.label, "Pushing…");

		// Op finishes while hovered -> stays visible until pointer leaves.
		assert!(!bar.set_hovered(true));
		assert_eq!(bar.sync(3200.0, None), None);
		assert!(bar.visible, "hover pauses dismissal");

		// Pointer leaves -> completes deferred dismissal.
		assert!(bar.set_hovered(false));
		assert!(!bar.visible);
		assert!(bar.label.is_empty());
	}

	#[test]
	fn push_rejected_recovery_guard_and_queue_dedup() {
		assert!(can_recover_push(None, &Op::Push { force: false }));
		assert!(!can_recover_push(None, &Op::Push { force: true }));
		let push_branch = Op::PushBranch {
			local:         String::from("feat"),
			remote:        String::from("origin"),
			remote_branch: String::from("feat"),
		};
		assert!(!can_recover_push(None, &push_branch));
		assert_eq!(
			push_rejected_summary("To origin\n ! [rejected] main -> main (non-fast-forward)"),
			"! [rejected] main -> main (non-fast-forward)"
		);

		let snap = Snapshot {
			head: stencil_git::model::Head::Branch {
				name: String::from("feat"),
				oid:  Some(String::from("1111111")),
			},
			branches: vec![stencil_git::model::Branch {
				name:     String::from("feat"),
				remote:   None,
				target:   String::from("1111111"),
				upstream: Some(String::from("origin/feat")),
				ahead:    1,
				behind:   1,
				gone:     false,
				current:  true,
			}],
			remotes: vec![stencil_git::model::Remote {
				name:     String::from("origin"),
				url:      String::from("https://github.com/acme/repo.git"),
				push_url: None,
			}],
			..Snapshot::default()
		};
		// Op::Push { force: false } always yields Force Push.
		assert_eq!(force_push_op(None, &Op::Push { force: false }), Some(Op::Push { force: true }));
		assert_eq!(force_push_op(Some(&snap), &Op::Push { force: true }), None);
		// Op::PushBranch targeting HEAD's own upstream yields Force Push.
		assert_eq!(force_push_op(Some(&snap), &push_branch), Some(Op::Push { force: true }));
		// Op::PushBranch targeting a non-HEAD branch or different remote does NOT
		// silently force-push HEAD.
		assert_eq!(
			force_push_op(Some(&snap), &Op::PushBranch {
				local:         String::from("other"),
				remote:        String::from("origin"),
				remote_branch: String::from("other"),
			}),
			None
		);
		assert_eq!(
			force_push_op(Some(&snap), &Op::PushBranch {
				local:         String::from("feat"),
				remote:        String::from("upstream"),
				remote_branch: String::from("feat"),
			}),
			None
		);

		let mut q = PromptQueue::default();
		q.enqueue(PromptRequest::push_rejected(
			Op::Push { force: false },
			String::from("! [rejected] main -> main (non-fast-forward)"),
		));
		assert_eq!(q.len(), 1);
		assert!(!q.want_focus);
		// Second push rejection (including PushBranch) replaces in place rather
		// than stacking duplicates.
		q.enqueue(PromptRequest::push_rejected(
			push_branch.clone(),
			String::from("! [rejected] feat -> feat (fetch first)"),
		));
		assert_eq!(q.len(), 1);
		assert_eq!(
			q.active().map(|r| &r.kind),
			Some(&PromptKind::PushRejected {
				op:     push_branch,
				detail: String::from("! [rejected] feat -> feat (fetch first)"),
			})
		);
		assert!(q.cancel());
		assert!(q.is_empty());
	}
}

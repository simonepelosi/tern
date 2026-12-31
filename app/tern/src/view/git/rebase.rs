//! Visual Interactive Rebase and Interactive Cherry-Pick panel
//! (`PendingInteractiveRebasePanel`).
//!
//! Mounts inside a git block's `.gb-rebase` region over the commit graph while
//! [`RepoSession::rebase`] is active. Storage is chronological (oldest first);
//! the list renders newest-at-top, auto-selects the oldest commit on open, and
//! keeps the right-hand Commit Detail inspector synced with the selected row.

use std::time::Duration;

use stencil_git::{
	model::short,
	notes::{Level, Notes},
	ops::Op,
	rebase::{
		REBASE_DRAG_DISTANCE, REBASE_ROW_HEIGHT, RebaseMode, RebaseOperation, RebaseSession,
		available_operations, reword_chars_left, update_message_enabled, visual_to_chronological,
	},
	repo::RepoSession,
};
use stencil_i18n::tr;
use stencil_kit::{
	FieldAction, MenuItem, SubmitPolicy, TextArea, TextAreaAction, TextField,
	drag::{self, Arm, AutoScroll, Axis},
};
use stencil_math::Vec2;
use stencil_ui::{Document, Event, Key, NodeId, PointerButton, ui};
use tern_icons::Icon;

use super::{
	Origin,
	avatar::AuthorAvatar,
	dialog::{self, AfterUnsaved},
	editor, menus,
};
use crate::view::Tern;

/// Placeholder rows while the plan's commits load.
const SKELETON_ROWS: usize = 6;

/// Pointer drag-and-drop state for reordering rebase rows.
#[derive(Clone, Debug)]
struct RebaseDrag {
	/// Visual index (newest-at-top) of the pressed row.
	from_vis: usize,
	/// Current target visual index, once dragging.
	to_vis:   usize,
	/// 20px vertical arming guard before drag engages.
	arm:      Arm,
	/// Last viewport pointer position (for edge auto-scroll).
	pointer:  Vec2,
	/// Cached zoom factor of `.kr-list` captured at [`drag_arm`].
	zoom:     f32,
	/// Edge auto-scroll timer state.
	scroll:   AutoScroll,
}

/// Pending non-HEAD interactive rebase waiting for `Op::Checkout(source)` to
/// succeed, and for the snapshot that shows it, before opening the interactive
/// rebase plan onto `target`.
struct PendingRebaseStart {
	rx:           flume::Receiver<Result<String, String>>,
	/// The checkout succeeded.
	checked_out:  bool,
	source:       String,
	target:       String,
	target_label: String,
}

type ShownKey = (bool, u64, u64, Option<(usize, usize)>, u64);

/// Mounted interactive rebase panel state per git block.
#[derive(Default)]
pub struct RebasePanel {
	/// `.kr-body` scroller (focus target & pointer capture target during drag).
	body:          NodeId,
	/// `.kr-list` row container.
	list:          NodeId,
	/// Active row drag, if any.
	drag:          Option<RebaseDrag>,
	/// Last rendered revision (`(active, session_id, version, drag_vis, i18n)`).
	shown:         Option<ShownKey>,
	/// Last rendered reword stamp (focuses the summary field once on open).
	reword:        u64,
	/// `.kr-chars` counter node in the active reword popover (updated directly
	/// on keystrokes without bumping `RebaseSession::version`).
	reword_chars:  NodeId,
	/// `Update Message` confirm button in the active reword popover (disabled
	/// attr toggled directly on keystrokes).
	reword_ok:     NodeId,
	/// Pending checkout-then-interactive-rebase continuation.
	pending_start: Option<PendingRebaseStart>,
}

/// Actions emitted by controls inside the rebase panel.
#[derive(Clone)]
enum RebaseAction {
	Reset(u64),
	Cancel(u64),
	Start(u64),
	ToggleAutoStash(u64),
	SelectRow(u64, String),
	OpenReword(u64, usize),
	OpenOpMenu(u64, usize, NodeId),
	RowMenu(u64, usize, usize, f32, f32),
	RewordSummary(u64, String),
	RewordBody(u64, String),
	RewordCancel(u64),
	RewordConfirm(u64),
}

/// Installs action and pointer listeners on git block `id`'s `.gb-rebase` host.
pub fn mount(app: &mut Tern, id: u64) {
	let Some(host) = super::view(app, id).map(|v| v.regions.rebase) else {
		return;
	};
	app.ui.on_action::<RebaseAction>(host, move |doc, act| {
		let act = act.clone();
		crate::view::defer(doc, move |app| handle_action(app, &act));
		true
	});
}

/// Polls any pending non-HEAD checkout waiting to open Interactive Rebase on
/// block `id`.
fn poll_pending_start(app: &mut Tern, id: u64) {
	let Some(mut pending) = super::view_mut(app, id).and_then(|v| v.rebase.pending_start.take())
	else {
		return;
	};
	if !pending.checked_out {
		match pending.rx.try_recv() {
			Ok(Ok(_)) => pending.checked_out = true,
			Ok(Err(_)) | Err(flume::TryRecvError::Disconnected) => return,
			Err(flume::TryRecvError::Empty) => {},
		}
	}
	// A plan is made for the HEAD it starts from and closes when that moves:
	// one made before the snapshot of the checkout would close right away. It
	// closes the open file too, so it waits for edits begun meanwhile.
	let landed = pending.checked_out
		&& super::root(app, id).is_some_and(|root| editor::dirty_block_for(app, &root).is_none())
		&& super::repo(app, id)
			.is_some_and(|r| r.snap.head.branch() == Some(pending.source.as_str()));
	if !landed {
		if let Some(view) = super::view_mut(app, id) {
			view.rebase.pending_start = Some(pending);
		}
		return;
	}
	if crate::view::phone::on(app) {
		return;
	}
	cancel_drag(app, id);
	let auto_stash = app.session.settings.git.auto_stash_on_rebase;
	super::with_repo(app, id, |repo, notes| {
		if !keeps_open_plan(repo, notes) {
			repo.start_interactive_rebase(Some(pending.target), pending.target_label, auto_stash);
		}
	});
}

/// Whether the user changed anything in `session`'s plan.
fn worked_on(session: &RebaseSession) -> bool {
	session.is_modified() || session.rewording_sha.is_some()
}

/// Whether `repo` has a plan the user worked on, which a new one must not
/// replace; says so in `notes`.
fn keeps_open_plan(repo: &RepoSession, notes: &mut Notes) -> bool {
	let kept = repo.rebase.as_ref().is_some_and(worked_on);
	if kept {
		notes.push(Level::Info, tr!("git.rebase.plan_open"), tr!("git.rebase.plan_open_detail"));
	}
	kept
}

/// [`keeps_open_plan`] for `origin`'s repository.
fn refuse_new_plan(app: &mut Tern, origin: &Origin) -> bool {
	let mut refused = false;
	app.session.repos.with(&origin.root, |repo, notes| {
		refused = keeps_open_plan(repo, notes);
	});
	refused
}

/// Takes the message being typed in an open reword popover into the plan,
/// before something else closes the popover.
fn settle_reword(session: &mut RebaseSession) {
	if session.rewording_sha.is_some() && !session.confirm_reword() {
		session.cancel_reword();
	}
}

/// Syncs block `id`'s interactive rebase panel with its repository session.
pub fn sync(app: &mut Tern, id: u64) {
	poll_pending_start(app, id);
	let Some(host) = super::view(app, id).map(|v| v.regions.rebase) else {
		return;
	};
	let phone = crate::view::phone::on(app);
	// A phone has no planner: a plan the user worked on waits for the wide
	// layout (a tablet turned back).
	if phone
		&& super::repo(app, id)
			.and_then(|r| r.rebase.as_ref())
			.is_some_and(|s| !worked_on(s))
	{
		super::with_repo(app, id, |repo, _| repo.cancel_rebase());
	}
	let (has_session, session_id, version) = if phone {
		(false, 0, 0)
	} else {
		super::repo(app, id)
			.and_then(|r| r.rebase.as_ref())
			.map_or((false, 0, 0), |s| (true, s.session_id, s.version))
	};
	let drag_vis = super::view(app, id)
		.and_then(|v| v.rebase.drag.as_ref())
		.filter(|d| d.arm.active())
		.map(|d| (d.from_vis, d.to_vis));
	let key = (has_session, session_id, version, drag_vis, stencil_i18n::revision());
	let prev_shown = super::view(app, id).and_then(|v| v.rebase.shown);
	if prev_shown == Some(key) {
		return;
	}
	let was_open = prev_shown.is_some_and(|(open, ..)| open);
	if !has_session {
		cancel_drag(app, id);
		if let Some(view) = super::view_mut(app, id) {
			view.rebase.shown = Some(key);
			view.rebase.body = NodeId::default();
			view.rebase.list = NodeId::default();
			view.rebase.reword = 0;
			view.rebase.reword_chars = NodeId::default();
			view.rebase.reword_ok = NodeId::default();
		}
		ui!(patch &mut app.ui, host => <div class="gb-rebase"/>);
		return;
	}

	let Tern { ui, stage, session: app_session, git: git_state, .. } = app;
	let Some(view) = stage.registered_mut::<super::GitView>(id) else {
		return;
	};
	let Some(session) = app_session
		.repos
		.get(&view.root)
		.and_then(|r| r.rebase.as_ref())
	else {
		return;
	};

	for step in &session.steps {
		if !step.email.is_empty() {
			git_state.avatars.request(&app_session.repos, &step.email);
		}
	}
	let images = git_state.avatars.images();
	let mode = session.mode;
	let count = session.steps.len();
	let active_count = stencil_git::rebase::final_rebase_plan(&session.steps).len();
	let can_start = !session.loading && active_count > 0;
	let can_reset = !session.loading && session.is_modified();
	let head_icon = match mode {
		RebaseMode::Rebase => Icon::Rebase,
		RebaseMode::CherryPick => Icon::Cherry,
	};
	let title = match mode {
		RebaseMode::Rebase => tr!("git.rebase.title_rebase"),
		RebaseMode::CherryPick => tr!("git.rebase.title_cherry_pick"),
	};
	let cancel_lbl = match mode {
		RebaseMode::Rebase => tr!("git.rebase.cancel_rebase"),
		RebaseMode::CherryPick => tr!("git.rebase.cancel_cherry_pick"),
	};
	let start_lbl = match mode {
		RebaseMode::Rebase => tr!("git.rebase.start_rebase"),
		RebaseMode::CherryPick => tr!("git.rebase.start_cherry_pick"),
	};

	let len = session.steps.len();
	let is_rewording = session.rewording_sha.is_some();
	let visual_rows: Vec<_> = (0..len)
		.map(|vis| {
			let chron = visual_to_chronological(vis, len);
			let step = &session.steps[chron];
			let selected = session.selected_sha.as_deref() == Some(step.sha.as_str());
			let rewording = session.rewording_sha.as_deref() == Some(step.sha.as_str());
			let flip_up = vis + 2 >= len && vis > 0;
			let flip_top = (flip_up && vis < 7).then_some(-((vis as f32) * REBASE_ROW_HEIGHT + 4.0));
			let dragging = drag_vis.is_some_and(|(from, _)| from == vis);
			let drop_above = drag_vis.is_some_and(|(from, to)| to == vis && from > vis);
			let drop_below = drag_vis.is_some_and(|(from, to)| to == vis && from < vis);
			(
				vis,
				chron,
				step.clone(),
				step.sha.clone(),
				selected,
				rewording,
				flip_up,
				flip_top,
				dragging,
				drop_above,
				drop_below,
			)
		})
		.collect();

	let chars_left = reword_chars_left(session.reword_summary.chars().count());
	let can_update = update_message_enabled(&session.reword_summary, &session.reword_body);
	let reword_stamp = session.reword_stamp;

	let mut body_node = NodeId::default();
	let mut list_node = NodeId::default();
	let mut reword_sum_node = NodeId::default();
	let mut reword_body_node = NodeId::default();
	let mut reword_chars_node = NodeId::default();
	let mut reword_ok_node = NodeId::default();

	let head_cls = format!("kr-chip l{}", session.head_lane % 10);
	let base_cls = format!("kr-chip l{}", session.base_lane % 10);

	ui!(patch ui, host =>
		<div class="gb-rebase">
			<header class="kr-head">
				<span class="kr-head-ico"><i:{head_icon}/></span>
				<span class="kr-title">{title}</span>
				<div class="kr-sub">
					if mode == RebaseMode::Rebase {
						if let Some(branch) = &session.head_branch {
							<span>{tr!("git.rebase.rebasing")}</span>
							<span class={head_cls.as_str()}><i:branch/><span>{branch.as_str()}</span></span>
							<span>{tr!("git.rebase.onto")}</span>
							<span class={base_cls.as_str()}><span>{session.base_label.as_str()}</span></span>
						} else {
							<span class="kr-sub-txt">
								{tr!("git.rebase.rebasing_count_onto", count = count, base = session.base_label.as_str())}
							</span>
						}
					} else {
						<span class="kr-sub-txt">
							{tr!("git.rebase.cherry_picking_count_onto", count = count, base = session.base_label.as_str())}
						</span>
					}
				</div>
				<div class="kr-head-acts">
					if mode == RebaseMode::Rebase {
						<button class="kr-autostash" class:on={session.auto_stash}
							role="switch" aria-checked={if session.auto_stash { "true" } else { "false" }}
							on:click={RebaseAction::ToggleAutoStash(id)}>
							<i:{if session.auto_stash { Icon::Check } else { Icon::Stash }}/>
							<span>{tr!("git.rebase.auto_stash")}</span>
						</button>
					}
					<button class="btn sm" disabled={!can_reset}
						on:click={RebaseAction::Reset(id)}>
						{tr!("git.rebase.reset")}
					</button>
					<button class="btn sm" on:click={RebaseAction::Cancel(id)}>
						{cancel_lbl}
					</button>
					<button class="btn sm accent" disabled={!can_start}
						on:click={RebaseAction::Start(id)}>
						{start_lbl}
					</button>
				</div>
			</header>

			<div ref={&mut body_node} class="kr-body" class:rewording={is_rewording} tabindex="0"
				on:keydown={move |doc: &mut Document, ev: &mut Event| on_body_key(doc, id, ev)}
				on:pointermove={move |doc: &mut Document, ev: &mut Event| {
					if doc.input().pressed() != Some(PointerButton::Primary) {
						return;
					}
					let (x, y) = (ev.x, ev.y);
					crate::view::defer_tracked(doc, move |app| drag_move(app, id, x, y));
				}}
				on:pointerup={move |doc: &mut Document, ev: &mut Event| {
					if ev.button == PointerButton::Primary {
						crate::view::defer(doc, move |app| drag_end(app, id));
					}
				}}
				on:pointercancel={move |doc: &mut Document, _| {
					crate::view::defer(doc, move |app| {
						cancel_drag(app, id);
					});
				}}
				on:lostpointercapture={move |doc: &mut Document, _| {
					crate::view::defer(doc, move |app| {
						cancel_drag(app, id);
					});
				}}>
				if session.loading {
					<div class="kr-loading" role="status" aria-label={tr!("git.rebase.loading_commits")}>
						for i in 0..SKELETON_ROWS, key = i {
							<div class="kr-sk" style:animation-delay={Duration::from_millis(i as u64 * 70)}>
								<span class="kr-sk-op"/>
								<span class="kr-sk-av"/>
								<span class="kr-sk-msg" style:width={(i * 53 % 160) + 160}/>
							</div>
						}
					</div>
				} else {
					<div ref={&mut list_node} class="kr-list" role="listbox">
						for (vis, chron, step, click_sha, selected, rewording, flip_up, flip_top, dragging, drop_above, drop_below) in visual_rows, key = step.sha.clone() {
							<div class={row_class(step.operation, step.lane)}
								class:sel={selected}
								class:dragging={dragging}
								class:drop-above={drop_above}
								class:drop-below={drop_below}
								role="option"
								aria-selected={if selected { "true" } else { "false" }}
								on:pointerdown={move |doc: &mut Document, ev: &mut Event| {
									if ev.button == PointerButton::Secondary
										|| (ev.button == PointerButton::Primary && ev.mods.secondary)
									{
										ev.prevent();
										ev.stop();
										doc.emit(ev.current, RebaseAction::RowMenu(id, vis, chron, ev.x, ev.y));
									} else if ev.button == PointerButton::Primary {
										// Do not arm row drag from the operation dropdown or reword popover.
										if doc.closest(ev.target, ".kr-op, .kr-reword-pop").is_some() {
											return;
										}
										let point = Vec2::new(ev.x, ev.y);
										crate::view::defer_tracked(doc, move |app| drag_arm(app, id, vis, point));
									}
								}}
								on:click={move |doc: &mut Document, ev: &mut Event| {
									if doc.closest(ev.target, ".kr-op, .kr-reword-pop").is_some() {
										return;
									}
									doc.emit(ev.current, RebaseAction::SelectRow(id, click_sha.clone()));
								}}
								on:dblclick={move |doc: &mut Document, ev: &mut Event| {
									if doc.closest(ev.target, ".kr-op, .kr-reword-pop").is_some() {
										return;
									}
									doc.emit(ev.current, RebaseAction::OpenReword(id, chron));
								}}>
								<button class="kr-op"
									on:pointerdown={|_, ev: &mut Event| ev.stop()}
									on:click={move |doc: &mut Document, ev: &mut Event| {
										ev.stop();
										doc.emit(ev.current, RebaseAction::OpenOpMenu(id, chron, ev.current));
									}}>
									<span>{op_label(step.operation)}</span>
									<i:chev/>
								</button>
								<div class="kr-node">
									<span class="kr-sq-ico"><i:corner-down-left/></span>
									<span class="kr-av">
										<AuthorAvatar name={step.author.as_str()} email={step.email.as_str()} class="sm" images={images.clone()}/>
									</span>
									<span class="kr-streak"/>
								</div>
								<div class="kr-msg-wrap">
									<span class="kr-msg">{step.displayed_summary()}</span>
									<span class="kr-sha">{short(&step.sha)}</span>
									if rewording {
										<div class="kr-reword-pop" class:flip-up={flip_up} class:clamp={flip_top.is_some()} style:top={flip_top}
											on:pointerdown={|_, ev: &mut Event| ev.stop()}
											on:click={|_, ev: &mut Event| ev.stop()}
											on:dblclick={|_, ev: &mut Event| ev.stop()}
											on:keydown={move |doc: &mut Document, ev: &mut Event| {
												if ev.key == Some(Key::Escape) {
													ev.prevent();
													ev.stop();
													doc.emit(ev.current, RebaseAction::RewordCancel(id));
												} else if ev.key == Some(Key::Enter) && (ev.mods.primary || ev.mods.secondary) {
													ev.prevent();
													ev.stop();
													doc.emit(ev.current, RebaseAction::RewordConfirm(id));
												}
											}}>
											<div class="kr-reword-head">
												<span class="kr-reword-title">{tr!("git.rebase.reword_title")}</span>
												<span ref={&mut reword_chars_node} class="kr-chars" class:over={chars_left < 0}>{chars_left.to_string()}</span>
											</div>
											<TextField ref={&mut reword_sum_node} class="kr-reword-sum"
												on:action={move |doc, node, act: &FieldAction| match act {
													FieldAction::Input(text) => {
														doc.emit(node, RebaseAction::RewordSummary(id, text.clone()))
													},
													FieldAction::Escape => {
														doc.emit(node, RebaseAction::RewordCancel(id))
													},
													FieldAction::Submit(_) => false,
												}}
												props={TextField::default()
													.value(session.reword_summary.as_str())
													.key(reword_stamp)
													.placeholder(tr!("git.rebase.summary_placeholder"))
													.label(tr!("git.rebase.summary_placeholder"))}/>
											<TextArea ref={&mut reword_body_node} class="kr-reword-body"
												on:action={move |doc, node, act: &TextAreaAction| {
													let TextAreaAction::Input(text) = act;
													doc.emit(node, RebaseAction::RewordBody(id, text.clone()))
												}}
												props={TextArea::default()
													.value(session.reword_body.as_str())
													.key(reword_stamp)
													.placeholder(tr!("git.rebase.description_placeholder"))
													.label(tr!("git.rebase.description_placeholder"))
													.spellcheck(false)
													.min_rows(4)
													.max_rows(12)
													.submit_policy(SubmitPolicy::Never)}/>
											<div class="kr-reword-acts">
												<button class="btn sm" on:click={RebaseAction::RewordCancel(id)}>
													{tr!("git.rebase.cancel")}
												</button>
												<button ref={&mut reword_ok_node} class="btn sm accent" disabled={!can_update}
													on:click={RebaseAction::RewordConfirm(id)}>
													{tr!("git.rebase.update_message")}
												</button>
											</div>
										</div>
									}
								</div>
							</div>
						}
					</div>
				}
			</div>
		</div>
	);

	let has_reword_pop = reword_sum_node != NodeId::default();
	let prev_stamp = view.rebase.reword;
	view.rebase.shown = Some(key);
	view.rebase.body = body_node;
	view.rebase.list = list_node;
	view.rebase.reword = if has_reword_pop { reword_stamp } else { 0 };
	view.rebase.reword_chars = reword_chars_node;
	view.rebase.reword_ok = reword_ok_node;

	// Wire right-click text-editing menus onto the inline reword fields.
	if reword_sum_node != NodeId::default()
		&& let Some(input) = ui
			.component_state::<TextField>(reword_sum_node)
			.map(|tf| tf.field().input)
	{
		menus::attach_text_field_menu(ui, input, false);
	}
	if reword_body_node != NodeId::default()
		&& let Some(input) = ui
			.component_state::<TextArea>(reword_body_node)
			.map(|ta| ta.area().input)
	{
		menus::attach_text_field_menu(ui, input, false);
	}

	// Auto-focus the summary input when the inline reword popover freshly opens.
	if has_reword_pop && reword_stamp != prev_stamp {
		if let Some(input) = ui
			.component_state::<TextField>(reword_sum_node)
			.map(|tf| tf.field().input)
		{
			ui.focus(input);
		}
	} else if !was_open && ui.contains(body_node) {
		ui.focus(body_node);
	}
}

/// Focuses block `id`'s interactive rebase list.
pub fn focus(app: &mut Tern, id: u64) {
	if let Some(body) = super::view(app, id).map(|v| v.rebase.body)
		&& app.ui.contains(body)
	{
		app.ui.focus(body);
	}
}

/// Whether git block `id` has an active interactive rebase panel open.
pub fn is_open(app: &Tern, id: u64) -> bool {
	!crate::view::phone::on(app) && super::repo(app, id).is_some_and(|r| r.rebase.is_some())
}

/// Whether git block `id`'s inline reword popover is currently open.
pub fn is_rewording(app: &Tern, id: u64) -> bool {
	!crate::view::phone::on(app)
		&& super::repo(app, id)
			.and_then(|r| r.rebase.as_ref())
			.is_some_and(|s| s.rewording_sha.is_some())
}

/// Cancels any active row drag in block `id`; returns true if a drag was
/// active.
pub fn cancel_drag(app: &mut Tern, id: u64) -> bool {
	let Some(mut drag) = super::view_mut(app, id).and_then(|v| v.rebase.drag.take()) else {
		return false;
	};
	let active = drag.arm.active();
	drag.scroll.stop(&mut app.ui);
	if active {
		app.ui.release_pointer_capture();
		sync_drag_classes(app, id, Some((drag.from_vis, drag.to_vis)), None);
	}
	active
}

/// Dispatches keyboard shortcuts on the rebase list (`p`/`r`/`s`/`d`,
/// `Cmd/Ctrl+↑`/`↓`, `↑`/`↓`/`j`/`k`). Suppressed while the inline reword
/// popover is open.
fn on_body_key(doc: &mut Document, id: u64, ev: &mut Event) {
	if doc.closest(ev.target, ".kr-reword-pop").is_some() {
		return;
	}
	let Some(key) = ev.key else {
		return;
	};
	let cmd = ev.mods.primary || ev.mods.secondary;
	let plain = !ev.mods.primary && !ev.mods.secondary && !ev.mods.alt;
	enum RebaseKey {
		Op(RebaseOperation),
		MoveUp,
		MoveDown,
		Step(isize),
	}
	let action = if cmd && !ev.mods.alt && !ev.mods.shift {
		match key {
			Key::Up => Some(RebaseKey::MoveUp),
			Key::Down => Some(RebaseKey::MoveDown),
			_ => None,
		}
	} else if plain && !ev.mods.shift {
		match key.lowercase() {
			Key::Char('p') => Some(RebaseKey::Op(RebaseOperation::Pick)),
			Key::Char('r') => Some(RebaseKey::Op(RebaseOperation::Reword)),
			Key::Char('s') => Some(RebaseKey::Op(RebaseOperation::Squash)),
			Key::Char('d') => Some(RebaseKey::Op(RebaseOperation::Drop)),
			Key::Up | Key::Char('k') => Some(RebaseKey::Step(-1)),
			Key::Down | Key::Char('j') => Some(RebaseKey::Step(1)),
			_ => None,
		}
	} else {
		None
	};
	let Some(action) = action else {
		return;
	};
	ev.prevent();
	ev.stop();
	crate::view::defer(doc, move |app| {
		if is_rewording(app, id) {
			return;
		}
		match action {
			RebaseKey::Op(op) => {
				super::with_repo(app, id, |repo, notes| {
					repo.set_selected_rebase_op(op, notes);
				});
			},
			RebaseKey::MoveUp => {
				super::with_repo(app, id, |repo, _| {
					repo.edit_rebase(|r| {
						r.move_selected_up();
					});
				});
			},
			RebaseKey::MoveDown => {
				super::with_repo(app, id, |repo, _| {
					repo.edit_rebase(|r| {
						r.move_selected_down();
					});
				});
			},
			RebaseKey::Step(delta) => {
				super::with_repo(app, id, |repo, _| repo.step_rebase_selection(delta));
			},
		}
		app.render();
	});
}

fn handle_action(app: &mut Tern, act: &RebaseAction) {
	match act {
		RebaseAction::Reset(id) => {
			super::with_repo(app, *id, |repo, _| {
				repo.edit_rebase(RebaseSession::reset);
			});
			app.render();
		},
		RebaseAction::Cancel(id) => {
			cancel_drag(app, *id);
			if let Some(view) = super::view_mut(app, *id) {
				view.rebase.pending_start = None;
			}
			super::with_repo(app, *id, |repo, _| repo.cancel_rebase());
			app.render();
			super::graph::focus(app, *id);
		},
		RebaseAction::Start(id) => {
			cancel_drag(app, *id);
			super::with_repo(app, *id, |repo, notes| {
				repo.edit_rebase(settle_reword);
				repo.commit_rebase(notes);
			});
			app.render();
			super::graph::focus(app, *id);
		},
		RebaseAction::ToggleAutoStash(id) => {
			super::with_repo(app, *id, |repo, _| {
				repo.edit_rebase(|r| {
					r.auto_stash = !r.auto_stash;
					r.version += 1;
				});
			});
			app.render();
		},
		RebaseAction::SelectRow(id, sha) => {
			super::with_repo(app, *id, |repo, _| repo.select_rebase_sha(sha));
			app.render();
		},
		RebaseAction::OpenReword(id, chron) => {
			super::with_repo(app, *id, |repo, notes| {
				if let Some(r) = &repo.rebase
					&& r.rewording_sha.is_some()
				{
					return;
				}
				if let Some(sha) = repo
					.rebase
					.as_ref()
					.and_then(|r| r.steps.get(*chron))
					.map(|s| s.sha.clone())
				{
					repo.select_rebase_sha(&sha);
				}
				let res = repo.edit_rebase(|r| r.change_operation(*chron, RebaseOperation::Reword));
				if matches!(res, Some(Err(_))) {
					notes.push(Level::Error, tr!("git.rebase.update_failed"), "");
				}
			});
			app.render();
		},
		RebaseAction::OpenOpMenu(id, chron, anchor) => {
			open_op_menu(app, *id, *chron, *anchor);
		},
		RebaseAction::RowMenu(id, vis, chron, x, y) => {
			open_row_menu(app, *id, *vis, *chron, *x, *y);
		},
		RebaseAction::RewordSummary(id, text) => {
			let mut state = None;
			super::with_repo(app, *id, |repo, _| {
				if let Some(r) = &mut repo.rebase {
					r.reword_summary.clone_from(text);
					let chars_left = reword_chars_left(r.reword_summary.chars().count());
					let can_update = update_message_enabled(&r.reword_summary, &r.reword_body);
					state = Some((chars_left, can_update));
				}
			});
			if let Some((chars_left, can_update)) = state {
				sync_reword_controls(app, *id, Some(chars_left), can_update);
			}
		},
		RebaseAction::RewordBody(id, text) => {
			let mut can_update = None;
			super::with_repo(app, *id, |repo, _| {
				if let Some(r) = &mut repo.rebase {
					r.reword_body.clone_from(text);
					can_update = Some(update_message_enabled(&r.reword_summary, &r.reword_body));
				}
			});
			if let Some(can_update) = can_update {
				sync_reword_controls(app, *id, None, can_update);
			}
		},
		RebaseAction::RewordCancel(id) => {
			super::with_repo(app, *id, |repo, _| {
				repo.edit_rebase(RebaseSession::cancel_reword);
			});
			app.render();
			focus(app, *id);
		},
		RebaseAction::RewordConfirm(id) => {
			let mut ok = false;
			super::with_repo(app, *id, |repo, _| {
				ok = repo
					.edit_rebase(RebaseSession::confirm_reword)
					.unwrap_or(false);
			});
			if ok {
				app.render();
				focus(app, *id);
			}
		},
	}
}

/// Opens the operation dropdown under `anchor` for chronological step `chron`.
fn open_op_menu(app: &mut Tern, id: u64, chron: usize, anchor: NodeId) {
	let Some(session) = super::repo(app, id).and_then(|r| r.rebase.as_ref()) else {
		return;
	};
	let avail = available_operations(&session.steps, chron);
	let current = session.steps.get(chron).map(|s| s.operation);
	let items: Vec<MenuItem> = RebaseOperation::ALL
		.into_iter()
		.map(|op| {
			let key = op.shortcut().to_ascii_uppercase().to_string();
			let mut item = MenuItem::new(op_label(op))
				.keys(&key)
				.disabled(!avail.allows(op));
			if current == Some(op) {
				item = item.lead(Icon::Check);
			}
			item.on_click(move |doc| {
				crate::view::defer(doc, move |app| {
					apply_step_op(app, id, chron, op);
				});
			})
		})
		.collect();
	menus::toggle_below(app, anchor, items);
}

/// Opens the right-click context menu for row `(vis, chron)`.
fn open_row_menu(app: &mut Tern, id: u64, vis: usize, chron: usize, x: f32, y: f32) {
	let Some(session) = super::repo(app, id).and_then(|r| r.rebase.as_ref()) else {
		return;
	};
	let Some(step) = session.steps.get(chron) else {
		return;
	};
	let sha = step.sha.clone();
	let op = step.operation;
	let len = session.steps.len();
	let avail = available_operations(&session.steps, chron);
	let rewording = session.rewording_sha.is_some();

	super::with_repo(app, id, |repo, _| repo.select_rebase_sha(&sha));
	app.render();

	let mut items = Vec::new();
	if op != RebaseOperation::Pick && avail.pick {
		items.push(
			MenuItem::new(tr!("git.rebase.ctx_pick"))
				.keys("P")
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						apply_step_op(app, id, chron, RebaseOperation::Pick);
					});
				}),
		);
	}
	if !rewording {
		items.push(
			MenuItem::new(tr!("git.rebase.ctx_reword"))
				.keys("R")
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						apply_step_op(app, id, chron, RebaseOperation::Reword);
					});
				}),
		);
	}
	if op != RebaseOperation::Squash && avail.squash {
		items.push(
			MenuItem::new(tr!("git.rebase.ctx_squash"))
				.keys("S")
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						apply_step_op(app, id, chron, RebaseOperation::Squash);
					});
				}),
		);
	}
	if op != RebaseOperation::Drop && avail.drop {
		items.push(
			MenuItem::new(tr!("git.rebase.ctx_drop"))
				.keys("D")
				.danger()
				.on_click(move |doc| {
					crate::view::defer(doc, move |app| {
						apply_step_op(app, id, chron, RebaseOperation::Drop);
					});
				}),
		);
	}
	if vis > 0 || vis + 1 < len {
		if !items.is_empty() {
			items.push(MenuItem::separator());
		}
		if vis > 0 {
			items.push(
				MenuItem::new(tr!("git.rebase.ctx_move_up"))
					.lead(Icon::ArrowUp)
					.on_click(move |doc| {
						crate::view::defer(doc, move |app| {
							super::with_repo(app, id, |repo, _| {
								repo.edit_rebase(|r| {
									settle_reword(r);
									r.move_visual(vis, vis - 1);
								});
							});
							app.render();
						});
					}),
			);
		}
		if vis + 1 < len {
			items.push(
				MenuItem::new(tr!("git.rebase.ctx_move_down"))
					.lead(Icon::ArrowDown)
					.on_click(move |doc| {
						crate::view::defer(doc, move |app| {
							super::with_repo(app, id, |repo, _| {
								repo.edit_rebase(|r| {
									settle_reword(r);
									r.move_visual(vis, vis + 1);
								});
							});
							app.render();
						});
					}),
			);
		}
	}
	menus::open_at(app, x, y, items);
}

fn apply_step_op(app: &mut Tern, id: u64, chron: usize, op: RebaseOperation) {
	super::with_repo(app, id, |repo, notes| {
		repo.edit_rebase(settle_reword);
		if op == RebaseOperation::Reword
			&& let Some(sha) = repo
				.rebase
				.as_ref()
				.and_then(|r| r.steps.get(chron))
				.map(|s| s.sha.clone())
		{
			repo.select_rebase_sha(&sha);
		}
		let res = repo.edit_rebase(|r| r.change_operation(chron, op));
		if matches!(res, Some(Err(_))) {
			notes.push(Level::Error, tr!("git.rebase.update_failed"), "");
		}
	});
	app.render();
}

/// Updates the active reword popover's `.kr-chars` counter and `Update Message`
/// disabled attribute directly in place without bumping
/// `RebaseSession::version` or re-rendering the rebase list.
fn sync_reword_controls(app: &mut Tern, id: u64, chars_left: Option<isize>, can_update: bool) {
	let Some((chars_node, ok_node)) =
		super::view(app, id).map(|v| (v.rebase.reword_chars, v.rebase.reword_ok))
	else {
		return;
	};
	if let Some(left) = chars_left
		&& app.ui.contains(chars_node)
	{
		app.ui.set_text(chars_node, &left.to_string());
		app.ui.toggle_class(chars_node, "over", left < 0);
	}
	if app.ui.contains(ok_node) {
		if can_update {
			app.ui.remove_attr(ok_node, "disabled");
		} else {
			app.ui.set_attr(ok_node, "disabled", true);
		}
	}
}

/// Toggles `.dragging`, `.drop-above`, and `.drop-below` directly on the
/// affected `.kr-list` row `NodeId`s and keeps `RebasePanel::shown`'s drag
/// visual tuple in step without calling `app.render()`.
fn sync_drag_classes(
	app: &mut Tern,
	id: u64,
	prev: Option<(usize, usize)>,
	next: Option<(usize, usize)>,
) {
	let Tern { ui, stage, .. } = app;
	let Some(view) = stage.registered_mut::<super::GitView>(id) else {
		return;
	};
	if let Some((_, _, _, shown_drag, _)) = &mut view.rebase.shown {
		*shown_drag = next;
	}
	let list = view.rebase.list;
	if !ui.contains(list) {
		return;
	}
	let mut touched = [usize::MAX; 4];
	let mut count = 0usize;
	for pair in [prev, next].into_iter().flatten() {
		for vis in [pair.0, pair.1] {
			if !touched[..count].contains(&vis) {
				touched[count] = vis;
				count += 1;
			}
		}
	}
	for &vis in &touched[..count] {
		let Some(&row) = ui.children(list).get(vis) else {
			continue;
		};
		let dragging = next.is_some_and(|(from, _)| from == vis);
		let drop_above = next.is_some_and(|(from, to)| to == vis && from > vis);
		let drop_below = next.is_some_and(|(from, to)| to == vis && from < vis);
		ui.toggle_class(row, "dragging", dragging);
		ui.toggle_class(row, "drop-above", drop_above);
		ui.toggle_class(row, "drop-below", drop_below);
	}
}

// ---- Pointer drag-and-drop reordering (`20px` engage distance + auto-scroll)

fn drag_arm(app: &mut Tern, id: u64, vis: usize, point: Vec2) {
	if is_rewording(app, id) {
		return;
	}
	cancel_drag(app, id);
	let zoom = super::view(app, id)
		.map(|v| v.rebase.list)
		.filter(|&list| app.ui.contains(list))
		.map_or(1.0, |list| app.ui.zoom_of(list).factor().max(0.01));
	if let Some(view) = super::view_mut(app, id) {
		view.rebase.drag = Some(RebaseDrag {
			from_vis: vis,
			to_vis: vis,
			arm: Arm::new(point, REBASE_DRAG_DISTANCE, Axis::Vertical),
			pointer: point,
			zoom,
			scroll: AutoScroll::default(),
		});
	}
}

fn drag_move(app: &mut Tern, id: u64, x: f32, y: f32) {
	let Some(view) = super::view(app, id) else {
		return;
	};
	let Some(drag_state) = view.rebase.drag.as_ref() else {
		return;
	};
	if app.ui.input().pressed() != Some(PointerButton::Primary) {
		cancel_drag(app, id);
		return;
	}
	let body = view.rebase.body;
	let list = view.rebase.list;
	let zoom = drag_state.zoom;
	let prev_drag = drag_state
		.arm
		.active()
		.then_some((drag_state.from_vis, drag_state.to_vis));
	let len = super::repo(app, id)
		.and_then(|r| r.rebase.as_ref())
		.map_or(0, |s| s.steps.len());
	if len <= 1 || !app.ui.contains(body) || !app.ui.contains(list) {
		return;
	}
	let was_active = prev_drag.is_some();
	let point = Vec2::new(x, y);
	let now_active = super::view_mut(app, id)
		.and_then(|v| v.rebase.drag.as_mut())
		.is_some_and(|d| d.arm.advance(point));
	if !now_active {
		return;
	}
	if !was_active {
		drag::capture(&mut app.ui, body);
	}
	let list_rect = app.ui.rect_now(list).raw();
	let row_h = REBASE_ROW_HEIGHT * zoom;
	let rel_y = (y - list_rect.y).max(0.0);
	let target_vis = ((rel_y / row_h).floor() as usize).min(len - 1);

	let body_rect = app.ui.rect_now(body).raw();
	let speed = if app.ui.max_scroll(body)[1] > 0.0 {
		drag::edge_speed(y, body_rect.y, body_rect.h, zoom, 28.0, 12.0)
	} else {
		0.0
	};

	let mut next_drag = None;
	if let Some(view) = super::view_mut(app, id)
		&& let Some(d) = &mut view.rebase.drag
	{
		let changed = !was_active || d.to_vis != target_vis;
		d.to_vis = target_vis;
		if changed {
			next_drag = Some((d.from_vis, d.to_vis));
		}
		d.pointer = point;
		let mut scroll = d.scroll;
		scroll.update(&mut app.ui, body, speed, move |doc| {
			crate::view::defer(doc, move |app| scroll_tick(app, id));
		});
		if let Some(d) = super::view_mut(app, id).and_then(|v| v.rebase.drag.as_mut()) {
			d.scroll = scroll;
		}
	}
	if let Some(next) = next_drag {
		sync_drag_classes(app, id, prev_drag, Some(next));
	}
}

fn scroll_tick(app: &mut Tern, id: u64) {
	let Some((body, point, speed)) = super::view_mut(app, id).and_then(|v| {
		let d = v.rebase.drag.as_mut()?;
		let speed = d.scroll.tick();
		Some((v.rebase.body, d.pointer, speed))
	}) else {
		return;
	};
	if speed == 0.0 || !app.ui.contains(body) {
		return;
	}
	drag::scroll(&mut app.ui, body, speed);
	drag_move(app, id, point.x, point.y);
}

fn drag_end(app: &mut Tern, id: u64) {
	let Some(mut drag) = super::view_mut(app, id).and_then(|v| v.rebase.drag.take()) else {
		return;
	};
	drag.scroll.stop(&mut app.ui);
	if !drag.arm.active() {
		return;
	}
	app.ui.release_pointer_capture();
	sync_drag_classes(app, id, Some((drag.from_vis, drag.to_vis)), None);
	if drag.from_vis != drag.to_vis {
		super::with_repo(app, id, |repo, _| {
			repo.edit_rebase(|r| r.move_visual(drag.from_vis, drag.to_vis));
		});
		app.render();
	}
}

/// Starts Interactive Rebase of local branch `source` onto `target`.
///
/// Displays `target_label` in the header chip. When `source` is not currently
/// checked out, checks out `source` first and opens Interactive Rebase once
/// the checkout succeeds.
pub fn start_interactive_branch(
	app: &mut Tern,
	origin: &Origin,
	source: &str,
	target: String,
	target_label: String,
) {
	if crate::view::phone::on(app) {
		return;
	}
	let is_head = app
		.session
		.repos
		.get(&origin.root)
		.is_some_and(|r| r.snap.head.branch() == Some(source));
	if is_head {
		start_interactive(app, origin, Some(target), target_label);
		return;
	}
	if refuse_new_plan(app, origin)
		|| dialog::guard_unsaved(app, origin, AfterUnsaved::InteractiveRebaseBranch {
			source:       source.to_owned(),
			target:       target.clone(),
			target_label: target_label.clone(),
		}) {
		app.render();
		return;
	}
	let id = origin
		.block
		.filter(|&id| super::view(app, id).is_some())
		.or_else(|| super::reveal(app, &origin.root));
	if let Some(id) = id
		&& super::view(app, id).is_none()
	{
		app.render();
	}
	let mut rx = None;
	app.session.repos.with(&origin.root, |repo, notes| {
		match repo.run_observed(Op::Checkout(source.to_owned())) {
			Ok(receiver) => rx = Some(receiver),
			Err(err) => notes.push(Level::Info, err, String::new()),
		}
	});
	if let (Some(id), Some(rx)) = (id, rx)
		&& let Some(view) = super::view_mut(app, id)
	{
		view.rebase.pending_start = Some(PendingRebaseStart {
			rx,
			checked_out: false,
			source: source.to_owned(),
			target,
			target_label,
		});
	}
	app.render();
}

/// Starts Interactive Rebase for `origin` onto `base` (`base_label` shown in
/// the header chip), revealing a git block if needed.
pub fn start_interactive(
	app: &mut Tern,
	origin: &Origin,
	base: Option<String>,
	base_label: String,
) {
	if crate::view::phone::on(app) {
		return;
	}
	if refuse_new_plan(app, origin)
		|| dialog::guard_unsaved(app, origin, AfterUnsaved::InteractiveRebase {
			base:  base.clone(),
			label: base_label.clone(),
		}) {
		app.render();
		return;
	}
	let auto_stash = app.session.settings.git.auto_stash_on_rebase;
	let id = origin
		.block
		.filter(|&id| super::view(app, id).is_some())
		.or_else(|| super::reveal(app, &origin.root));
	if let Some(id) = id {
		cancel_drag(app, id);
	}
	app.session.repos.with(&origin.root, |repo, _| {
		repo.start_interactive_rebase(base, base_label, auto_stash);
	});
	app.render();
	if let Some(id) = id {
		focus(app, id);
	}
}

/// Starts Interactive Cherry-Pick for `shas` (ordered oldest-first).
pub fn start_cherry_pick(app: &mut Tern, origin: &Origin, shas: Vec<String>) {
	if crate::view::phone::on(app) {
		return;
	}
	if refuse_new_plan(app, origin)
		|| dialog::guard_unsaved(app, origin, AfterUnsaved::InteractiveCherryPick(shas.clone()))
	{
		app.render();
		return;
	}
	let id = origin
		.block
		.filter(|&id| super::view(app, id).is_some())
		.or_else(|| super::reveal(app, &origin.root));
	if let Some(id) = id {
		cancel_drag(app, id);
	}
	app.session.repos.with(&origin.root, |repo, _| {
		repo.start_interactive_cherry_pick(shas);
	});
	app.render();
	if let Some(id) = id {
		focus(app, id);
	}
}

fn row_class(op: RebaseOperation, lane: u8) -> String {
	let op_cls = match op {
		RebaseOperation::Pick => "op-pick",
		RebaseOperation::Reword => "op-reword",
		RebaseOperation::Squash => "op-squash",
		RebaseOperation::Drop => "op-drop",
	};
	format!("kr-row {op_cls} l{}", lane % 10)
}

fn op_label(op: RebaseOperation) -> std::borrow::Cow<'static, str> {
	match op {
		RebaseOperation::Pick => tr!("git.rebase.op_pick"),
		RebaseOperation::Reword => tr!("git.rebase.op_reword"),
		RebaseOperation::Squash => tr!("git.rebase.op_squash"),
		RebaseOperation::Drop => tr!("git.rebase.op_drop"),
	}
}

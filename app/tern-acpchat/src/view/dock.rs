//! The `dock` region (← Hermes `view/dock.tsx`), top to bottom as omp's:
//! the running-subagents pill, the steering and queued prompts, the working
//! row while a turn runs, and the composer (`omp.editor`) with its
//! context meter, attachment chips, the model chip (the thought level's
//! ring folded in) and mode chip, the session cost, and Send / Stop.
//! Roles match omp's so
//! Tern's composer styles apply.

use std::path::PathBuf;

use serde_json::Value;
use stencil_acp::{
	acp,
	ext::{AuthKind, AuthStatus, LimitStatus, RateLimit},
};
use tern_sdk::{
	Node,
	ui::{self, Actions},
	wire::Edit,
};

use crate::{
	composer::{Attachment, Composer, media_kind},
	msg::Msg,
	transcript::{Cost, Limits, Observed, Transcript},
	view::{self, compact},
};

/// A prompt waiting to be sent, with the images pasted for it.
#[derive(Clone, Debug)]
pub struct Queued {
	/// What the user wrote.
	pub text:        String,
	/// The images it carries.
	pub attachments: Vec<Attachment>,
	/// When it reaches the agent.
	pub delivery:    Delivery,
	/// An interrupt waiting for a command to run, or the command itself.
	pub held:        bool,
}

/// When a prompt submitted while a turn runs reaches the agent, as omp's
/// defaults have it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
	/// Enter: now. The agent takes it into the turn as a steer when it can,
	/// else the turn stops and the prompt goes next. A command the agent
	/// can't run from a steer waits for the turn to end instead, as does what
	/// follows it.
	Interrupt,
	/// Ctrl+Enter or Ctrl+Q: once the turn ends, behind every prompt that
	/// interrupts it.
	FollowUp,
}

/// What a dock node asks of the app.
#[derive(Clone, Debug)]
pub enum Action {
	/// Native editing replaced a range of the composer's text.
	Edit(Edit),
	/// Undo in the composer.
	Undo,
	/// Tern submitted this text through the composer (`send`).
	Send(String),
	/// The Send button.
	Submit,
	/// Stop the turn.
	Stop,
	/// Open the model switcher.
	Model,
	/// Step the thought level.
	Effort,
	/// Open the mode picker.
	Mode,
	/// Open the agent's session settings.
	Config,
	/// Pull the last queued prompt back into the composer.
	Unqueue,
	/// Remove attachment `.0`.
	Detach(u64),
	/// Open the subagent roster.
	Agents,
	/// Show the next pair of running commands.
	NextJobs,
	/// Open the transcript of this launch call.
	View(String),
	/// Reveal the launch in the main transcript.
	Task(String),
	/// Switch by the unique name the tray and composer show.
	Focus(String),
	/// Return to the parent's draft.
	Back,
	/// Move the chat to this folder, picked from Tern's folder chip
	/// (`session.move`).
	Move(PathBuf),
}

/// The working row's state.
pub struct Busy<'a> {
	/// What the agent is doing.
	pub label: &'a str,
	/// Ms the turn had run when the row first showed (Tern clocks it on).
	pub age:   i64,
}

/// What the dock shows.
pub struct Dock<'a> {
	/// The composer.
	pub composer:    &'a Composer,
	/// The placeholder (the session's title when named, else the ask hint).
	pub placeholder: ui::Text,
	/// Whether Tern may submit through the composer.
	pub sendable:    bool,
	/// Whether the composer is read-only (no session, signed out, exited).
	pub readonly:    bool,
	/// The working row, while a turn runs.
	pub busy:        Option<Busy<'a>>,
	/// Prompts waiting for the turn to end.
	pub queued:      &'a [Queued],
	/// The steer sent into the running turn, not yet answered.
	pub steering:    Option<&'a str>,
	/// Who the agent is signed in as, when it said.
	pub account:     Option<&'a AuthStatus>,
	/// The parent, whose subagents stay accessible in a child.
	pub transcript:  &'a Transcript,
	/// The account's usage limits the dock shows.
	pub limits:      &'a Limits,
	/// The host can display a live tray above the composer.
	pub tray:        bool,
	/// The read-only child being viewed, if any.
	pub child:       Option<Observed<'a>>,
	/// Wall-clock time for the tray's elapsed clocks.
	pub now:         u64,
	/// The model chip's text.
	pub model:       &'a str,
	/// The thought level, when the agent has one: the ring draws its value,
	/// the tooltip says its name.
	pub effort:      Option<&'a acp::SessionConfigSelectOption>,
	/// The mode's name, when there are two or more.
	pub mode:        Option<&'a str>,
	/// Context tokens used and the window, when known.
	pub context:     Option<(u64, u64)>,
	/// What the session cost so far, in its currency.
	pub cost:        Option<&'a Cost>,
	/// The completion's ghost text.
	pub ghost:       &'a str,
	/// The composer folds to its one row: a docked question over it holds
	/// the keys.
	pub folded:      bool,
}

/// The message dock nodes send.
const fn msg(action: Action) -> Msg {
	Msg::Dock(action)
}

/// The `dock` region's nodes: the agents pill, the queue, the working row
/// and the composer's column: the `dialog` (a docked question) over the
/// composer. The status line under the pill stays (empty) while subagents
/// outlive the turn, so the pill never sits on the composer's top edge,
/// where the context meter's labels are.
pub fn nodes(cx: &Dock<'_>, dialog: Option<Node<Msg>>) -> Vec<Node<Msg>> {
	let mut nodes = Vec::new();
	let observed = cx.transcript.observed().next().is_some();
	let tray = cx.tray && observed;
	let running = cx.transcript.running_subagents();
	let mut jobs = cx.transcript.jobs();
	let first = jobs.next();
	let second = jobs.next();
	let count = usize::from(first.is_some()) + usize::from(second.is_some()) + jobs.count();
	let show_agents = !tray && (running > 0 || observed);
	if show_agents || first.is_some() {
		nodes.push(counters(show_agents.then_some(running), first, count));
	}
	if cx.child.is_none() && (!cx.queued.is_empty() || cx.steering.is_some()) {
		nodes.push(queue(cx.steering, cx.queued));
	}
	if cx.busy.is_some() || running > 0 || observed {
		let mut status = ui::col().key("hud").role("omp.hud.status");
		if cx.child.is_none()
			&& let Some(busy) = &cx.busy
		{
			status = status.child(working(busy));
		}
		if tray || first.is_some() {
			nodes.push(
				ui::row()
					.key("activity")
					.role("omp.hud.activity")
					.align("center")
					.child(status)
					.into(),
			);
		} else {
			nodes.push(status.into());
		}
	}
	if let Some(first) = first {
		let mut list = ui::col().key("jobs").role("omp.hud.jobs");
		let hook = cx.child.is_none() && cx.busy.is_some();
		for job in [Some(first), second].into_iter().flatten() {
			list = list.child(job_row(job, cx.now, hook));
		}
		if count > 2 {
			let mut more = ui::row()
				.key("more")
				.role("omp.hud.job.more")
				.align("center");
			if hook {
				more = more.child(ui::row().key("hook").role("omp.hud.job.hook"));
			}
			list = list.child(
				more
					.on_click(msg(Action::NextJobs))
					.child(ui::text(format!("+{}", count - 2)).key("count"))
					.child(ui::icon("chevron-right").key("next")),
			);
		}
		nodes.push(list.into());
	}
	if tray {
		nodes.push(super::tray::node(cx.transcript, cx.now));
	}
	nodes.push(column(cx, dialog));
	nodes
}

/// The composer's column (a layout transition, so the dialog fades in over
/// the composer and, answered, sinks back into it): the question the agent
/// waits on in `omp.dock.dialog`, then the composer.
fn column(cx: &Dock<'_>, dialog: Option<Node<Msg>>) -> Node<Msg> {
	let mut col = ui::col().key("composer").transition(ui::Transition::Layout);
	if let Some(dialog) = dialog {
		col = col.child(
			ui::col()
				.key("dialog")
				.role("omp.dock.dialog")
				.motion_key("dialog")
				.child(dialog),
		);
	}
	col.child(composer(cx)).into()
}

/// The agents segment opens the roster; the terminal opens the first
/// command or pages through the jobs when more than two are running.
fn counters(agents: Option<usize>, job: Option<&crate::model::Tool>, jobs: usize) -> Node<Msg> {
	let mut pill = ui::row()
		.align("center")
		.key("running")
		.role("omp.hud.pill");
	if let Some(count) = agents {
		let label = if count == 0 {
			stencil_i18n::tr!("overlays_roster.agents").into_owned()
		} else {
			stencil_i18n::tr!("view_dock.running_agents", count = count)
		};
		pill = pill.child(
			ui::row()
				.align("center")
				.gap("xs")
				.key("agents")
				.role("omp.hud.seg")
				.title(label.clone())
				.aria(label)
				.actions(Actions::new().click("agents.open"))
				.on_click(msg(Action::Agents))
				.child(ui::icon("users").key("icon").tone("accent"))
				.child(
					ui::text(count.to_string())
						.key("count")
						.hidden(count == 0)
						.wrap("none"),
				),
		);
	}
	if let Some(job) = job {
		let action = if jobs > 2 {
			Action::NextJobs
		} else {
			Action::Task(job.id.clone())
		};
		let label = format!("{} · {jobs}", stencil_i18n::tr!("view_tools_shell.running"));
		pill = pill.child(
			ui::row()
				.align("center")
				.key("processes")
				.role("omp.hud.seg")
				.aria(label.clone())
				.title(label)
				.on_click(msg(action))
				.child(ui::icon("terminal").key("icon").tone("accent"))
				.child(ui::text(jobs.to_string()).key("count").wrap("none")),
		);
	}
	ui::row()
		.justify("end")
		.key("agents-hud")
		.role("omp.hud")
		.child(pill)
		.into()
}

fn job_row(tool: &crate::model::Tool, now: u64, hook: bool) -> Node<Msg> {
	let mut row = ui::row()
		.key(super::tools::key(&tool.id))
		.role("omp.hud.job")
		.align("center")
		.on_click(msg(Action::Task(tool.id.clone())));
	if hook {
		row = row.child(ui::row().key("hook").role("omp.hud.job.hook"));
	}
	let label = ["description", "toolSummary", "command", "CommandLine"]
		.iter()
		.find_map(|key| super::tools::input(tool, key))
		.unwrap_or(&tool.title)
		.trim()
		.lines()
		.next()
		.unwrap_or("Bash");
	row.child(ui::row().key("dot").role("omp.hud.job.dot"))
		.child(
			ui::text(&label[..label.floor_char_boundary(240)])
				.key("name")
				.role("omp.hud.job.name")
				.truncate("end")
				.wrap("none"),
		)
		.child(
			ui::elapsed()
				.key("time")
				.role("omp.hud.job.time")
				.age(i64::try_from(now.saturating_sub(tool.started)).unwrap_or(i64::MAX))
				.format("short"),
		)
		.into()
}

/// The working row: spinner, elapsed time, label and Stop.
fn working(busy: &Busy<'_>) -> Node<Msg> {
	ui::row()
		.align("center")
		.gap("sm")
		.key("working")
		.role("omp.working")
		.child(
			ui::spinner()
				.key("spinner")
				.style("starburst")
				.tone("accent"),
		)
		.child(ui::elapsed().key("elapsed").age(busy.age).format("short"))
		.child(ui::text("·").key("sep").role("omp.working.sep"))
		.child(
			ui::shimmer(ui::span(busy.label).style("muted"))
				.key("label")
				.mode("classic")
				.prop("palette", serde_json::json!({"high": "accent", "low": "dim", "mid": "muted"}))
				.role("omp.working.label"),
		)
		.child(ui::row().grow(1.0).key("fill"))
		.child(
			ui::row()
				.align("center")
				.gap("xs")
				.key("stop")
				.role("omp.working.stop")
				.title(stencil_i18n::tr!("view_dock.stop_esc").into_owned())
				.on_click(msg(Action::Stop))
				.child(ui::kbd(["esc"]).key("k"))
				.child(ui::text(stencil_i18n::tr!("view_dock.stop").into_owned()).key("t")),
		)
		.into()
}

/// The steer in flight then the queued prompts; once a prompt is queued, the
/// first pill holds Edit, which takes the last queued prompt back.
fn queue(steering: Option<&str>, queued: &[Queued]) -> Node<Msg> {
	let pills = steering
		.into_iter()
		.map(|t| (t, stencil_i18n::tr!("view_dock.steering").into_owned()))
		.chain(
			queued
				.iter()
				.map(|q| (q.text.as_str(), stencil_i18n::tr!("view_dock.queued").into_owned())),
		);
	ui::col()
		.gap("xs")
		.key("queue")
		.role("omp.queue")
		.children(pills.enumerate().map(|(i, (text, group))| {
			let flat = text
				.split('\n')
				.map(str::trim)
				.collect::<Vec<_>>()
				.join(" ↵ ");
			let mut row = ui::row()
				.align("center")
				.gap("sm")
				.key(format!("q{i}"))
				.role("omp.queue.item")
				.title(group)
				.child(ui::icon("corner-down-right").key("icon"))
				.child(
					ui::text(flat)
						.grow(1.0)
						.key("text")
						.truncate("end")
						.wrap("none"),
				);
			if i == 0 && !queued.is_empty() {
				row = row.child(
					ui::row()
						.align("center")
						.gap("xs")
						.key("edit")
						.role("omp.queue.edit")
						.title(stencil_i18n::tr!("view_dock.edit").into_owned())
						.on_click(msg(Action::Unqueue))
						.child(ui::kbd(["alt", "up"]).key("k"))
						.child(ui::text(stencil_i18n::tr!("view_dock.edit").into_owned()).key("t")),
				);
			}
			row
		}))
		.into()
}

/// The composer: meter, chips, editor and bar.
fn composer(cx: &Dock<'_>) -> Node<Msg> {
	let mut col = ui::col()
		.key("editor")
		.role("omp.editor")
		.prop("composerPart", "composer")
		.prop("markdown", true)
		.prop("foldUnfocused", true)
		.on_action_with("session.move", |a| {
			let dir = a.value.as_ref().and_then(Value::as_str).unwrap_or_default();
			msg(Action::Move(PathBuf::from(dir)))
		});
	if cx.folded {
		col = col.prop("folded", true);
	}
	for agent in cx.transcript.observed() {
		col =
			col.on_action(format!("focus:{}", agent.name), msg(Action::View(agent.tool.id.clone())));
	}
	if let Some(child) = cx.child {
		return col.child(super::tray::header(child)).into();
	}
	if let Some((used, size)) = cx.context.filter(|(_, size)| *size > 0) {
		let share = used as f64 / size as f64;
		let percent = (share * 100.0).round();
		col = col.child(
			ui::meter()
				.key("context")
				.role("omp.composer.context")
				.style("bar")
				.prop("value", share)
				.label(format!("{percent}%"))
				.total(compact(size))
				.prop("thresholds", serde_json::json!({"warn": 0.6, "bad": 0.85}))
				.prop(
					"title",
					stencil_i18n::tr!(
						"view_dock.context_used",
						percent = percent,
						used = compact(used),
						total = compact(size)
					),
				),
		);
	}
	let attachments = cx.composer.attachments();
	col = col.child(
		ui::row()
			.gap("sm")
			.hidden(attachments.is_empty())
			.key("chips")
			.role("omp.composer.chips")
			.prop("composerPart", "attachments")
			.wrap(true)
			.children(
				attachments
					.iter()
					.enumerate()
					.map(|(i, (id, a))| attachment_chip(*id, i, a)),
			),
	);
	let mut editor = ui::editor()
		.key("input")
		.text(cx.composer.text.as_str())
		.cursor(cx.composer.cursor)
		.placeholder(cx.placeholder.clone())
		.sendable(cx.sendable)
		.readonly(cx.readonly)
		.prop("maxLines", 18)
		.on_edit(|e| msg(Action::Edit(e.clone())))
		.on_undo(msg(Action::Undo))
		.on_send(|text| msg(Action::Send(text.to_owned())));
	if !cx.ghost.is_empty() {
		editor = editor.ghost(cx.ghost);
	}
	col = col.child(
		ui::row()
			.align("start")
			.gap("sm")
			.key("line")
			.role("omp.composer.line")
			.prop("composerPart", "fold-row")
			.child(editor),
	);
	col.child(bar(cx)).into()
}

/// An ordinary image node opens Tern's image viewer on click. Removal is
/// a separate target in the chip head, never a click on the picture.
fn attachment_chip(id: u64, index: usize, attachment: &Attachment) -> Node<Msg> {
	let key = format!("a{id}");
	let (mime, preview) = match attachment {
		Attachment::Media { path, kind } => {
			return ui::attachment(
				path
					.file_name()
					.unwrap_or_default()
					.to_string_lossy()
					.into_owned(),
			)
			.key(key)
			.role("omp.composer.chip")
			.prop("variant", "pill")
			.prop("kind", media_kind(*kind))
			.prop("mime", kind.mime())
			.prop("path", path.to_string_lossy())
			.prop("removable", true)
			.on_action("remove", msg(Action::Detach(id)))
			.into();
		},
		Attachment::Image { mime, preview, .. } => (mime, preview),
	};
	let label = stencil_i18n::tr!("view_dock.image_number", number = index + 1);
	let Some(preview) = preview else {
		return ui::attachment(label)
			.key(key)
			.prop("variant", "pill")
			.prop("mime", mime.as_str())
			.prop("removable", true)
			.on_action("remove", msg(Action::Detach(id)))
			.into();
	};
	let mut picture = ui::image()
		.key("picture")
		.blob(preview.blob.as_str())
		.prop("alt", label);
	let caption = match preview.size {
		Some((w, h)) => {
			picture = picture.prop("w", w).prop("h", h);
			format!("{w}×{h}")
		},
		None => mime.clone(),
	};
	ui::card()
		.key(key)
		.role("omp.composer.chip")
		.prop("kind", "image")
		.head(format!("#{}", index + 1))
		.end(
			ui::icon("x")
				.title(stencil_i18n::tr!("view_dock.remove_image").into_owned())
				.on_click(msg(Action::Detach(id))),
		)
		.child(picture)
		.child(ui::text(caption).key("size"))
		.into()
}

/// The model chip (its click opens the model switcher), the thought level
/// folded in as omp's compact one: the level's ring stands in for the model
/// icon, its own target (a click steps the level).
fn model(cx: &Dock<'_>) -> Node<Msg> {
	let chip = ui::row()
		.align("center")
		.gap("xs")
		.key("model")
		.role("omp.composer.model")
		.prop("composerPart", "model")
		.title(stencil_i18n::tr!("view_dock.model_title", model = cx.model))
		.on_click(msg(Action::Model));
	let lead: Node<Msg> = match cx.effort {
		Some(effort) => ui::effort(&*effort.value.0)
			.key("effort")
			.role("omp.composer.model.effort")
			.title(stencil_i18n::tr!("view_dock.thinking_title", effort = effort.name.as_str()))
			.on_click(msg(Action::Effort))
			.into(),
		None => ui::icon("model").key("icon").into(),
	};
	chip
		.child(lead)
		.child(ui::text(cx.model).key("name").wrap("none"))
		.child(ui::icon("chev").key("chev"))
		.into()
}

/// The composer's bottom bar.
fn bar(cx: &Dock<'_>) -> Node<Msg> {
	let mut bar = ui::row()
		.align("center")
		.gap("sm")
		.key("bar")
		.role("omp.composer.bar")
		.prop("composerPart", "bar")
		.prop("responsive", true)
		.child(model(cx));
	if let Some(mode) = cx.mode {
		bar = bar.child(
			ui::row()
				.align("center")
				.gap("xs")
				.key("mode")
				.role("omp.composer.mode")
				.title(stencil_i18n::tr!("view_dock.mode_title", mode = mode))
				.on_click(msg(Action::Mode))
				.child(ui::text(mode).key("name").wrap("none")),
		);
	}
	if crate::config::has_extra(&cx.transcript.session.config) {
		bar = bar.child(
			ui::row()
				.key("config")
				.role("omp.composer.mode")
				.align("center")
				.title(stencil_i18n::tr!("overlays_picker.title_config").into_owned())
				.on_click(msg(Action::Config))
				.child(ui::icon("gear").key("icon")),
		);
	}
	let mut extras = ui::status()
		.grow(1.0)
		.key("extras")
		.role("omp.composer.extras")
		.prop("composerPart", "extras")
		.transparent(true);
	if let Some(account) = cx.account {
		let (label, style) = match account.kind {
			AuthKind::None => (stencil_i18n::tr!("view_dock.not_signed_in").into_owned(), "warning"),
			_ => (account.label.clone(), "muted"),
		};
		let known: Vec<&str> = account
			.account
			.iter()
			.flat_map(|a| [&a.email, &a.organization, &a.plan])
			.filter_map(|f| f.as_deref())
			.collect();
		let title = if known.is_empty() {
			account.detail.clone().unwrap_or_else(|| label.clone())
		} else {
			known.join(" · ")
		};
		extras = extras.child(
			ui::seg(ui::span(label).style(style))
				.icon("user")
				.key("account")
				.prop("priority", 3)
				.role("omp.composer.fact")
				.title(title),
		);
	}
	let limits = cx.limits;
	if limits.five_hour.is_some() || limits.seven_day.is_some() {
		for (key, window) in [("5h", &limits.five_hour), ("7d", &limits.seven_day)] {
			let active = window.as_ref().filter(|l| current_limit(l, cx.now));
			let (text, style) = plan_fact(key, active);
			let mut seg = ui::seg(ui::span(text).style(style))
				.key(key)
				.prop("priority", 5)
				.role("omp.composer.fact");
			if let Some(at) = active.and_then(|l| l.resets_at).and_then(reset_time) {
				seg = seg.title(stencil_i18n::tr!("view_dock.resets_at", time = at));
			}
			extras = extras.child(seg);
		}
	}
	if let Some(limit) = limits.other.as_ref().filter(|l| current_limit(l, cx.now))
		&& let Some((text, style)) = limit_fact(limit)
	{
		let mut seg = ui::seg(ui::span(text).style(style))
			.icon("gauge")
			.key("limit")
			.prop("priority", 5)
			.role("omp.composer.fact");
		if let Some(at) = limit.resets_at.and_then(reset_time) {
			seg = seg.title(stencil_i18n::tr!("view_dock.resets_at", time = at));
		}
		extras = extras.child(seg);
	}
	bar = bar.child(extras);
	if let Some(cost) = cx.cost.filter(|c| c.amount > 0.0) {
		bar = bar.child(
			ui::text(view::money(cost))
				.key("usage")
				.role("omp.composer.usage")
				.prop("composerPart", "usage")
				.title(stencil_i18n::tr!("view_dock.session_cost").into_owned())
				.wrap("none"),
		);
	}
	if cx.busy.is_some() {
		bar = bar.child(
			ui::text(stencil_i18n::tr!("view_dock.stop").into_owned())
				.key("stop")
				.role("omp.composer.stop")
				.title(stencil_i18n::tr!("view_dock.stop_esc").into_owned())
				.tone("error")
				.on_click(msg(Action::Stop)),
		);
	} else {
		bar = bar.child(
			ui::kbd(["enter"])
				.key("send")
				.role("omp.composer.send")
				.title(stencil_i18n::tr!("view_dock.send").into_owned())
				.on_click(msg(Action::Submit)),
		);
	}
	bar.into()
}

fn current_limit(limit: &RateLimit, now: u64) -> bool {
	let now = i64::try_from(now / 1_000).unwrap_or(i64::MAX);
	limit.resets_at.is_none_or(|at| at > now)
}

/// Only a reported utilization is a percentage. A context window, plan
/// label or the other window's usage says nothing about this one.
fn plan_fact(window: &str, limit: Option<&RateLimit>) -> (String, &'static str) {
	let Some(limit) = limit else {
		return (format!("{window} N/A"), "muted");
	};
	if limit.status == LimitStatus::Rejected {
		return (format!("{window} {}", stencil_i18n::tr!("view_dock.limit_reached")), "error");
	}
	let style =
		if limit.status == LimitStatus::Warning || limit.utilization.is_some_and(|u| u >= 0.8) {
			"warning"
		} else {
			"muted"
		};
	let text = match limit.utilization {
		Some(u) => format!("{window} {:.0}%", u * 100.0),
		None => format!("{window} N/A"),
	};
	(text, style)
}

/// The rate-limit fact and its style, shown only near or at the limit
/// (warning, rejected, or ≥ 80% used).
fn limit_fact(limit: &RateLimit) -> Option<(String, &'static str)> {
	let window = limit.window.as_deref().map(window_name);
	let named = |what: &str| match &window {
		Some(w) => format!("{w} {what}"),
		None => what.to_owned(),
	};
	if limit.status == LimitStatus::Rejected {
		return Some((named(&stencil_i18n::tr!("view_dock.limit_reached")), "error"));
	}
	if !crate::transcript::near_limit(limit) {
		return None;
	}
	let text = match limit.utilization {
		Some(u) => {
			stencil_i18n::tr!(
				"view_dock.limit_percent",
				percent = (u * 100.0).round(),
				limit = named(&stencil_i18n::tr!("view_dock.limit"))
			)
		},
		None => stencil_i18n::tr!(
			"view_dock.near_limit",
			limit = named(&stencil_i18n::tr!("view_dock.limit"))
		),
	};
	Some((text, "warning"))
}

/// A short name for a rate-limit window (`five_hour` → `5h`).
fn window_name(window: &str) -> String {
	match window {
		"five_hour" => "5h".to_owned(),
		"seven_day" => "7d".to_owned(),
		"seven_day_opus" => "7d Opus".to_owned(),
		"seven_day_sonnet" => "7d Sonnet".to_owned(),
		other => other.replace('_', " "),
	}
}

/// A weekly reset needs the day as well as local time.
fn reset_time(at: i64) -> Option<String> {
	let at = jiff::Timestamp::from_second(at).ok()?;
	Some(
		at.to_zoned(jiff::tz::TimeZone::system())
			.strftime("%a %H:%M")
			.to_string(),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A five-hour limit with `status` and `utilization`.
	fn limit(status: LimitStatus, utilization: Option<f64>) -> RateLimit {
		RateLimit { status, window: Some("five_hour".into()), utilization, resets_at: None }
	}

	#[test]
	fn limit_fact_shows_only_near_or_at_the_limit() {
		assert_eq!(limit_fact(&limit(LimitStatus::Allowed, Some(0.79))), None);
		assert_eq!(
			limit_fact(&limit(LimitStatus::Allowed, Some(0.82))),
			Some(("82% of 5h limit".to_owned(), "warning"))
		);
		assert_eq!(
			limit_fact(&limit(LimitStatus::Warning, Some(0.5))),
			Some(("50% of 5h limit".to_owned(), "warning"))
		);
		assert_eq!(
			limit_fact(&limit(LimitStatus::Rejected, Some(1.0))),
			Some(("5h limit reached".to_owned(), "error"))
		);
	}

	/// The nodes under `node` (itself included) with role `role`.
	fn with_role<'a>(node: &'a Node<Msg>, role: &str) -> Vec<&'a Node<Msg>> {
		let mut out = Vec::new();
		let mut stack = vec![node];
		while let Some(n) = stack.pop() {
			if n.props().get("role").and_then(serde_json::Value::as_str) == Some(role) {
				out.push(n);
			}
			stack.extend(n.child_nodes());
		}
		out
	}

	/// The dock of an idle chat over `transcript` at t=10s.
	fn dock_nodes(transcript: &Transcript, composer: &Composer) -> Vec<Node<Msg>> {
		let cx = Dock {
			composer,
			placeholder: "".into(),
			sendable: true,
			readonly: false,
			busy: None,
			queued: &[],
			steering: None,
			account: None,
			transcript,
			limits: &transcript.session.limits,
			tray: false,
			child: None,
			now: 10_000,
			model: "Model",
			effort: None,
			mode: None,
			context: None,
			cost: None,
			ghost: "",
			folded: false,
		};
		nodes(&cx, None)
	}

	fn apply(t: &mut Transcript, update: serde_json::Value, now: u64) {
		let update = serde_json::from_value(update).expect("valid update");
		t.apply(update, now, &mut |_, _| None);
	}

	/// A running shell call; `background` is Claude's `run_in_background`.
	fn bash(id: &str, command: &str, background: bool) -> serde_json::Value {
		serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": "Bash",
			"kind": "execute", "status": "in_progress",
			"rawInput": {"command": command, "description": format!("Run {command}"),
				"run_in_background": background},
			"_meta": {"claudeCode": {"toolName": "Bash"}}})
	}

	#[test]
	fn running_commands_show_above_the_composer_and_only_background_ones_outlive_the_turn() {
		let mut t = Transcript::new();
		let composer = Composer::new(crate::history::History::default());
		t.submit("start it", 0, 1_000);
		for (i, command) in ["sleep 90", "cargo build", "ls", "make"]
			.into_iter()
			.enumerate()
		{
			apply(&mut t, bash(&format!("c{i}"), command, i == 0), 2_000);
		}
		let nodes = dock_nodes(&t, &composer);
		let jobs: Vec<_> = nodes
			.iter()
			.flat_map(|n| with_role(n, "omp.hud.job"))
			.collect();
		assert_eq!(jobs.len(), 2, "two lines, then +N");
		let more = nodes
			.iter()
			.flat_map(|n| with_role(n, "omp.hud.job.more"))
			.count();
		assert_eq!(more, 1);
		let segs: Vec<_> = nodes
			.iter()
			.flat_map(|n| with_role(n, "omp.hud.seg"))
			.collect();
		assert_eq!(segs.len(), 1, "no agents segment without subagents");
		assert_eq!(segs[0].child_nodes()[1].props()["text"], "4");
		t.next_jobs();
		let names: Vec<_> = t.jobs().map(|j| j.id.as_str()).collect();
		assert_eq!(names, ["c2", "c3", "c0", "c1"], "the next page leads");

		t.end_turn(
			crate::transcript::End::Response(serde_json::json!({"stopReason": "end_turn"})),
			3_000,
		);
		let names: Vec<_> = t.jobs().map(|j| j.id.as_str()).collect();
		assert_eq!(names, ["c0"], "only the backgrounded command outlives its turn");
		let nodes = dock_nodes(&t, &composer);
		assert_eq!(
			nodes
				.iter()
				.flat_map(|n| with_role(n, "omp.hud.job"))
				.count(),
			1
		);

		apply(
			&mut t,
			serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "c0", "status": "completed"}),
			9_000,
		);
		assert_eq!(t.jobs().count(), 0);
		let nodes = dock_nodes(&t, &composer);
		assert!(nodes.iter().all(|n| with_role(n, "omp.hud").is_empty()), "nothing left running");
	}

	#[test]
	fn dropped_media_can_be_removed_before_sending_an_attachment_only_prompt() {
		use tern_sdk::{View, reconcile::Doc, wire::Op};

		let dir = tempfile::tempdir().unwrap();
		let paths = ["clip.mp4", "voice note.mp3"].map(|name| {
			let path = dir.path().join(name);
			std::fs::write(&path, b"clip").unwrap();
			path
				.to_string_lossy()
				.replace('\\', "\\\\")
				.replace(' ', "\\ ")
		});
		let mut composer = Composer::new(crate::history::History::default());
		composer.edit_draft(&Edit { text: paths.join(" "), ..Edit::default() });
		let render = |composer: &Composer| {
			let nodes = dock_nodes(&Transcript::new(), composer);
			let row = with_role(&nodes[0], "omp.composer.chips")[0];
			Doc::from_view(View::new().dock(row.clone())).unwrap()
		};
		let before = render(&composer);
		let chips = before.regions()[1].as_ref().unwrap().children();
		assert_eq!(chips[0].props()["name"], "clip.mp4");
		assert_eq!(chips[0].props()["removable"], true);
		composer.detach(composer.attachments()[0].0);
		let after = render(&composer);
		assert_eq!(before.ops(&after, "chat"), [Op::Del { id: chips[0].id().to_owned() }]);
		let remaining = after.regions()[1].as_ref().unwrap().children();
		assert_eq!(remaining[0].id(), chips[1].id());
		assert_eq!(remaining[0].props()["name"], "voice note.mp3");
		assert_eq!(remaining[0].props()["removable"], true);
		let prompt = crate::prompt::build(
			&composer.take(),
			dir.path(),
			composer.take_attachments(),
			&stencil_acp::acp::PromptCapabilities::new().audio(true),
		);
		assert!(matches!(prompt.blocks.as_slice(), [stencil_acp::acp::ContentBlock::Audio(_)]));
		let sent = view::attachment(&prompt.media[0], "sent".into());
		assert_eq!(sent.props()["name"], "voice note.mp3");
		assert_eq!(sent.props()["mime"], "audio/mpeg");
	}

	#[test]
	fn a_command_whose_terminal_stays_open_outlives_its_turn_until_the_terminal_exits() {
		let mut t = Transcript::new();
		t.submit("serve it", 0, 1_000);
		let mut call = bash("s", "bun dev", false);
		call["_meta"]["terminal_info"] = serde_json::json!({"terminal_id": "s"});
		apply(&mut t, call, 2_000);
		apply(
			&mut t,
			serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "s", "status": "completed",
				"_meta": {"terminal_output": {"terminal_id": "s", "data": "Command running in background with ID: b1"}}}),
			2_500,
		);
		t.end_turn(
			crate::transcript::End::Response(serde_json::json!({"stopReason": "end_turn"})),
			3_000,
		);
		assert_eq!(t.jobs().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["s"]);

		apply(
			&mut t,
			serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "s",
				"_meta": {"terminal_exit": {"terminal_id": "s", "exit_code": null, "signal": null}}}),
			9_000,
		);
		assert_eq!(t.jobs().count(), 0, "an exit without a code still ends it");
	}

	#[test]
	fn a_monitor_watch_outlives_its_turn_until_the_agent_goes_away() {
		let mut t = Transcript::new();
		t.submit("watch the build", 0, 1_000);
		apply(
			&mut t,
			serde_json::json!({"sessionUpdate": "tool_call", "toolCallId": "m", "title": "Monitor",
				"kind": "other", "status": "in_progress",
				"rawInput": {"command": "tail -f build.log", "description": "build progress"},
				"_meta": {"claudeCode": {"toolName": "Monitor"}}}),
			2_000,
		);
		assert_eq!(t.jobs().count(), 0);
		apply(
			&mut t,
			serde_json::json!({"sessionUpdate": "tool_call_update", "toolCallId": "m", "status": "completed",
				"_meta": {"claudeCode": {"toolName": "Monitor"}, "terminal_info": {"terminal_id": "m"}}}),
			2_100,
		);
		t.end_turn(
			crate::transcript::End::Response(serde_json::json!({"stopReason": "end_turn"})),
			3_000,
		);
		assert_eq!(t.jobs().map(|j| j.id.as_str()).collect::<Vec<_>>(), ["m"]);

		t.agent_gone(9_000);
		assert_eq!(t.jobs().count(), 0);
		assert!(!t.tool("m").is_some_and(crate::model::Tool::detached));
	}

	#[test]
	fn a_pasted_image_shows_its_thumbnail_and_size_and_removes_from_its_corner() {
		let mut image = Attachment::new(b"not decodable".to_vec(), "image/png".into());
		image.upload_preview(|_, _| Some("blob1".into()));
		let chip = attachment_chip(0, 0, &image);
		assert_eq!(chip.props()["role"], "omp.composer.chip");
		let picture = chip
			.child_nodes()
			.iter()
			.find(|n| n.kind() == "image")
			.expect("the picture");
		assert_eq!(picture.props()["blob"], "blob1");
		assert!(picture.props().get("w").is_none(), "an unreadable header has no size");
		let caption = chip
			.child_nodes()
			.iter()
			.find(|n| n.props()["key"] == "size");
		assert_eq!(caption.map(|n| n.props()["text"].clone()), Some("image/png".into()));

		let plain = attachment_chip(1, 1, &Attachment::new(Vec::new(), "image/png".into()));
		assert_eq!(plain.kind(), "attachment", "without an upload, the pill");
	}

	#[test]
	fn plan_windows_show_their_share_or_na() {
		let at = |status, utilization| RateLimit {
			status,
			window: Some("seven_day".into()),
			utilization,
			resets_at: None,
		};
		assert_eq!(plan_fact("7d", None), ("7d N/A".to_owned(), "muted"));
		assert_eq!(
			plan_fact("7d", Some(&at(LimitStatus::Allowed, Some(0.08)))),
			("7d 8%".to_owned(), "muted")
		);
		assert_eq!(
			plan_fact("7d", Some(&at(LimitStatus::Allowed, None))),
			("7d N/A".to_owned(), "muted")
		);
		assert_eq!(plan_fact("7d", Some(&at(LimitStatus::Allowed, Some(0.9)))).1, "warning");
		assert_eq!(plan_fact("7d", Some(&at(LimitStatus::Rejected, None))).1, "error");
		let mut past = at(LimitStatus::Rejected, Some(1.0));
		past.resets_at = Some(5);
		assert!(!current_limit(&past, 6_000), "a window that reset no longer counts");
		assert!(current_limit(&past, 4_000));
	}

	#[test]
	fn window_names_shorten_known_windows_and_humanize_others() {
		assert_eq!(window_name("seven_day_opus"), "7d Opus");
		assert_eq!(window_name("seven_day"), "7d");
		assert_eq!(window_name("overage_monthly"), "overage monthly");
	}

	#[test]
	fn working_row_orders_spinner_elapsed_sep_then_label() {
		let row = working(&Busy { label: "Working", age: 2_400 });
		let children: Vec<(&str, Option<&str>)> = row
			.child_nodes()
			.iter()
			.map(|n| (n.kind(), n.props().get("role").and_then(serde_json::Value::as_str)))
			.collect();
		assert_eq!(children, [
			("spinner", None),
			("elapsed", None),
			("text", Some("omp.working.sep")),
			("shimmer", Some("omp.working.label")),
			("row", None),
			("row", Some("omp.working.stop")),
		]);
	}
}

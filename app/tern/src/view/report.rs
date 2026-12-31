//! Report performance issue and Report issue or feature request… (the
//! palette): the window's side of [`crate::report`].
//!
//! Report performance issue starts a profile of Tern
//! ([`stencil_trace::profile`]) for [`PROFILE_MS`]: a glass pill in the
//! window's top-right corner reads Profiling and counts the time down
//! beside a breathing red dot, with Finish now and Cancel, and a notice in
//! the middle of the window asks the user to do what felt slow, fading
//! after [`NOTICE_MS`] (it takes no input: the pointer goes through to the
//! window). When the time is up, or on Finish now (also the command again),
//! the profile stops and the pill reads Sending… (Saving… in a development
//! build) until the report is filed. Cancel deletes the profile.
//!
//! Report issue or feature request… opens a dialog: Issue or Feature
//! request in its header, a text box, and an optional screenshot from the
//! window or a file. Drag on the preview to black out private regions.
//! Carly, plugins and agents ([`draft`]) may fill it in; an agent's draft
//! leaves the log out unless the user ticks it.
//!
//! Every report carries the window's size and scale, its glass and whether
//! the machine saves power ([`facts`]); a performance report also the frames
//! the windows drew while profiling ([`stencil_window::perf::profiled_frames`],
//! in the trace and summed up in its facts). The profile itself holds the
//! spans, each thread's stack samples and the frames' CPU and GPU times
//! ([`stencil_trace::profile`]).
//!
//! Filing runs on a worker ([`crate::report::file`]); a toast says where
//! the report went: sent, saved or kept for a later launch. On a desktop, a
//! report left on disk offers its folder, and in a development build every
//! performance report there offers Fix it, which starts an agent on it in
//! Tern's checkout.
//!
//! A phone reports the same way, without a Stencil account; its images come
//! from the photo library.

use std::{borrow::Cow, path::PathBuf, time::Duration};
#[cfg(desktop)]
use std::{iter, path::Path};

use serde::Deserialize;
use stencil_color::{Rgb8, Rgba};
use stencil_i18n::tr;
use stencil_image::{Bitmap, PremulBitmap};
#[cfg(desktop)]
use stencil_kit::ToastAction;
use stencil_kit::{
	Checkbox, CheckboxHandle, Dialog, DialogHandle, DialogSize, SubmitPolicy, TextArea,
	TextAreaAction, TextAreaHandle, ToastLevel, ToastSpec,
};
use stencil_thread::{Builder, Qos};
use stencil_trace::profile::Stopping;
use stencil_ui::{
	Blob, Document, Event, EventKind, ImageKey, NodeId, PaintCx, Painted, PointerButton,
	RetainedComponent, TimerId,
	gfx::{self, ImageData, ImageFormat},
	ui,
};
use tern_icons::Icon;

use super::Tern;
#[cfg(desktop)]
use super::stage;
use crate::{
	daemon::open::Feedback as Drafted,
	report::{self, Draft, Filed, Kind, Log},
};
#[cfg(desktop)]
use crate::{plugins::ops::agents, settings::AgentPlacement};

/// How long a performance report profiles (ms).
const PROFILE_MS: f64 = 20_000.0;
/// How long the notice shows before it fades (ms).
const NOTICE_MS: f64 = 3_500.0;
/// How long the notice takes to fade (ms; report.css `tnPerfOut`).
const NOTICE_FADE_MS: f64 = 240.0;
/// Allow high-density displays to show a crisp preview without uploading the
/// full image.
const THUMB_MAX: u32 = 1024;

/// Report.css: the profiling pill and its notice (on their own roots), the
/// banners stack it pushes down, the kit dialog it opens and the toast
/// offering Fix it.
const REPORT: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/report.css");
/// The `data-component` identity of the profiling pill and the notice.
const PERF_HOST: &str = "tn-perf";

/// The window's reports: the performance profiling, the issue dialog and
/// the reports on their way.
#[derive(Default)]
pub struct View {
	/// Refresh rate reported by this window's host.
	pub(super) refresh_hz: Option<f64>,
	/// The performance profiling, until its report is filed.
	perf:                  Option<Perf>,
	/// The Report issue dialog, while it shows.
	dialog:                Option<Feedback>,
}

/// A performance profiling: the profile, the pill counting down and the
/// notice.
struct Perf {
	/// The profile; `None` once stopped, while the report is filed.
	profile: Option<Profile>,
	/// When it started (document ms).
	started: f64,
	/// The pill ([`PerfPill`]).
	pill:    NodeId,
	/// The notice (`.tn-perf-notice-layer`) and the timer that fades it,
	/// until it fades.
	notice:  Option<(NodeId, TimerId)>,
}

/// The profiling's pill (`.tn-perf`): Profiling and the seconds left, then
/// what filing the report says. Its buttons and its time running out reach
/// the window as [`PillAction`]s.
struct PerfPill;

/// What the pill shows.
struct PillState {
	/// When the profiling started (document ms).
	started: f64,
	/// What filing says (Sending report…) once the profile stopped.
	filing:  Option<String>,
}

/// Finish now and Cancel, and the time running out (Finish).
#[derive(Clone, Copy)]
enum PillAction {
	Finish,
	Cancel,
}

impl RetainedComponent for PerfPill {
	type Action = std::convert::Infallible;
	type Props<'a> = f64;
	type State = PillState;

	const SHEET: Option<(&'static str, &'static stencil_ui::Sheet)> = Some((PERF_HOST, &REPORT));

	fn mount(doc: &mut Document, parent: NodeId, started: f64) -> (NodeId, PillState) {
		let root = doc.create(stencil_ui::Tag::Div);
		doc.append(parent, root);
		(root, PillState { started, filing: None })
	}

	fn patch(_: &mut Document, _: NodeId, state: &mut PillState, started: f64) {
		state.started = started;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut PillState) {
		let left = PROFILE_MS - (doc.now - state.started);
		let secs = (left / 1000.0).ceil().max(0.0);
		let time = state
			.filing
			.is_none()
			.then(|| super::record::clock(Duration::from_secs_f64(secs)));
		let label = state
			.filing
			.as_deref()
			.map_or_else(|| tr!("stage.report.profiling"), Cow::from);
		ui!(patch doc, root =>
			<div class="tn-perf" class:filing={state.filing.is_some()} role="status"
				aria-label={tr!("stage.report.profiling_tern")} on:pointerdown={|_, ev| ev.stop()}>
				<span class="tn-perf-dot" aria-hidden="true"/>
				<span class="tn-perf-label">{label}</span>
				<span class="tn-perf-time" role="timer">{time}</span>
				<button class="tn-perf-btn" type="button" title={tr!("stage.report.finish_now")}
					aria-label={tr!("stage.report.finish_profiling_now")}
					on:click={PillAction::Finish}><i:stop/></button>
				<button class="tn-perf-btn" type="button" title={tr!("stage.report.cancel_profiling")}
					aria-label={tr!("stage.report.cancel_profiling")}
					on:click={PillAction::Cancel}><i:x/></button>
			</div>
		);
		if state.filing.is_some() {
			return;
		}
		// Just past the moment the shown second changes.
		let wait = if left > 0.0 {
			left - (secs - 1.0) * 1000.0 + 1.0
		} else {
			0.0
		};
		let started = state.started;
		// The pill's next-second timer.
		doc.debounce(root, wait, move |doc| {
			if PROFILE_MS - (doc.now - started) <= 0.0 {
				doc.emit(root, PillAction::Finish);
			} else {
				doc.invalidate(root);
			}
		});
	}
}

/// A profile this window started. It stops when dropped, its trace file
/// deleted, unless [`Profile::stop`] stopped it first.
struct Profile(Option<PathBuf>);

impl Profile {
	/// Starts recording every span and event of Tern.
	fn start() -> Result<Self, String> {
		stencil_trace::profile::start(None).map(|path| Self(Some(path)))
	}

	/// Stops it, its writer finishing the trace file; `None` when something
	/// else stopped it first (the control protocol's `trace stop`).
	fn stop(mut self) -> Option<Stopping> {
		let path = self.0.take()?;
		stop_if_recording(&path)
	}
}

impl Drop for Profile {
	fn drop(&mut self) {
		if let Some(stopping) = self.0.take().and_then(|path| stop_if_recording(&path)) {
			stopping.discard();
		}
	}
}

/// Stops the profile recording into `path` (none other).
fn stop_if_recording(path: &PathBuf) -> Option<Stopping> {
	(stencil_trace::profile::recording().as_ref() == Some(path))
		.then(stencil_trace::profile::stop)
		.flatten()
}

/// The Report issue or feature request… dialog.
struct Feedback {
	/// The dialog.
	handle:  DialogHandle,
	/// The text box.
	area:    TextAreaHandle,
	/// Issue or feature request.
	kind:    Kind,
	/// The Screenshot button.
	add:     NodeId,
	/// The screenshot attached.
	shot:    Option<Shot>,
	/// A capture or file decode must finish before Send.
	loading: bool,
	/// Include Tern's recent log (on until the user leaves it out).
	log:     CheckboxHandle,
}

/// A screenshot attached to a report.
struct Shot {
	/// The window as it showed.
	image:   Bitmap,
	/// Its chip in the text box (`.tn-fb-shot`).
	chip:    NodeId,
	/// Preview and its blacked-out regions.
	preview: NodeId,
}

/// Whether a performance profiling runs (Report performance issue reads
/// Finish profiling).
pub fn profiling(app: &Tern) -> bool {
	app.report
		.perf
		.as_ref()
		.is_some_and(|perf| perf.profile.is_some())
}

/// Whether Report performance issue runs: none is being filed.
pub fn performance_available(app: &Tern) -> bool {
	app.report.perf.is_none() || profiling(app)
}

/// Report performance issue: starts profiling, or finishes the profiling
/// under way.
pub fn performance(app: &mut Tern) {
	if profiling(app) {
		finish(app);
		return;
	}
	if app.report.perf.is_some() {
		return;
	}
	let profile = match Profile::start() {
		Ok(profile) => profile,
		Err(error) => {
			tracing::warn!(%error, "cannot start profiling");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.report.can_t_profile_tern"),
				&error,
			);
			return;
		},
	};
	tracing::info!("profiling started");
	let ui = &mut app.ui;
	let body = ui.body();
	let started = ui.now;
	let pill = ui.mount_component::<PerfPill>(body, started);
	ui.on_action::<PillAction>(pill, |doc, action| {
		let action = *action;
		super::defer(doc, move |app| match action {
			PillAction::Finish => finish(app),
			PillAction::Cancel => cancel(app),
		});
		true
	});
	let lead =
		tr!("stage.report.tern_is_profiling_itself_for_seconds", seconds = PROFILE_MS / 1000.0,);
	let notice = ui!(retain ui, body =>
		<div class="tn-perf-notice-layer">
			<div class="tn-perf-notice" role="status" aria-live="polite">
				<span class="tn-perf-notice-ic" aria-hidden="true"><i:activity/></span>
				<div class="tn-perf-notice-t">{tr!("stage.report.reproduce_the_slowness_now")}</div>
				<div class="tn-perf-notice-s">{lead}</div>
			</div>
		</div>
	);
	ui.attach_component_sheets(notice, PERF_HOST, &[REPORT]);
	sheets(ui);
	ui.add_class(body, "tn-perf-on");
	let fade = ui.after_for(notice, NOTICE_MS, |doc| super::defer(doc, fade_notice));
	app.report.perf =
		Some(Perf { profile: Some(profile), started, pill, notice: Some((notice, fade)) });
	app.render();
}

/// Fades the notice away.
fn fade_notice(app: &mut Tern) {
	let Some((notice, fade)) = app.report.perf.as_mut().and_then(|perf| perf.notice.take()) else {
		return;
	};
	app.ui.cancel_timer_for(notice, fade);
	app.ui.add_class(notice, "out");
	app.ui.after_for(notice, NOTICE_FADE_MS, move |doc| {
		if doc.contains(notice) {
			doc.remove(notice);
		}
	});
}

/// Stops the profile and files its report; the pill says so meanwhile.
fn finish(app: &mut Tern) {
	let now = app.ui.now;
	let Some(perf) = app.report.perf.as_mut() else {
		return;
	};
	let Some(profile) = perf.profile.take() else {
		return;
	};
	let took =
		Duration::from_secs_f64(((now - perf.started) / 1000.0).clamp(0.0, PROFILE_MS / 1000.0));
	let pill = perf.pill;
	fade_notice(app);
	let mut facts = facts(app);
	// Before the profile stops: the summary goes into it too.
	if let Some(frames) = stencil_window::perf::profiled_frames() {
		tracing::info!(%frames, "frames drawn while profiling");
		facts.extend(frame_facts(&frames));
	}
	let Some(trace) = profile.stop() else {
		clear_perf(app);
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("stage.report.profiling_stopped_early"),
			&tr!("stage.report.something_else_stopped_tern_s_profile"),
		);
		return;
	};
	tracing::info!(trace = %trace.path().display(), secs = took.as_secs_f64(), "profiling finished");
	let saying = if report::sends() {
		tr!("stage.report.sending_report")
	} else {
		tr!("stage.report.saving_report")
	};
	app.ui
		.update_component::<PerfPill, _>(pill, |_, pill| pill.filing = Some(saying.into_owned()));
	let draft = Draft {
		kind: Kind::Performance,
		message: String::new(),
		trace: None,
		screenshot: None,
		facts,
		log: Log::Window,
	};
	file(app, draft, Some((trace, took)));
	app.render();
}

/// What every report says of the window: its size (CSS px) and scale, its
/// glass, how many panes it shows and whether the machine saves power.
fn facts(app: &Tern) -> Vec<(&'static str, String)> {
	let viewport = app.ui.viewport;
	let settings = &app.session.settings;
	let mut facts = vec![
		("window", format!("{}x{} @{}x", viewport.w, viewport.h, app.ui.scale)),
		("material", format!("{:?}", settings.material).to_lowercase()),
		("opacity", settings.opacity.to_string()),
		("blur", settings.blur.to_string()),
		("panes", app.session.panes.len().to_string()),
		("saving_power", stencil_platform::saving_power().to_string()),
	];
	if let Some(hz) = app.report.refresh_hz {
		facts.push(("display_refresh_hz", hz.to_string()));
	}
	facts
}

/// The headline numbers of the frames' summary
/// ([`stencil_window::perf::profiled_frames`]): how many, their CPU time
/// (p50, p95) and GPU time (p95), and how many missed a refresh.
fn frame_facts(frames: &serde_json::Value) -> Vec<(&'static str, String)> {
	[
		("frames", &frames["frames"]),
		("frame_cpu_p50_ms", &frames["cpu"]["p50"]),
		("frame_cpu_p95_ms", &frames["cpu"]["p95"]),
		("frame_gpu_p95_ms", &frames["gpu"]["p95"]),
		("frames_dropped", &frames["dropped"]),
		("display_pacing", &frames["displays"]),
	]
	.into_iter()
	.filter(|(_, value)| !value.is_null())
	.map(|(key, value)| (key, value.to_string()))
	.collect()
}

/// Cancels the profiling: the profile and its trace go.
fn cancel(app: &mut Tern) {
	if profiling(app) {
		tracing::info!("profiling canceled");
		clear_perf(app);
		app.render();
	}
}

/// Takes the profiling's pill and notice down; its profile, if still
/// recording, stops and goes ([`Profile`]'s drop).
fn clear_perf(app: &mut Tern) {
	let Some(perf) = app.report.perf.take() else {
		return;
	};
	if let Some((notice, fade)) = perf.notice {
		app.ui.cancel_timer_for(notice, fade);
	}
	for node in [Some(perf.pill), perf.notice.map(|(notice, _)| notice)]
		.into_iter()
		.flatten()
	{
		if app.ui.contains(node) {
			app.ui.remove(node);
		}
	}
	let body = app.ui.body();
	app.ui.remove_class(body, "tn-perf-on");
}

/// Registers [`REPORT`] for the hosts it styles beyond its own pill and
/// notice: the banners stack it pushes down, the kit dialog it opens and
/// the dialog's field text box.
fn sheets(ui: &mut Document) {
	ui.add_component_sheet(stencil_kit::components::banners::BANNERS_HOST, &REPORT);
	ui.add_component_sheet(stencil_kit::DIALOG_HOST, &REPORT);
	ui.add_component_sheet("field", &REPORT);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
	kind:   Option<Kind>,
	#[serde(default)]
	text:   String,
	#[serde(default)]
	submit: bool,
}

/// What the dialog opens with.
struct Opening {
	/// Issue, Feature request or Performance.
	kind: Kind,
	/// The text box's words.
	text: String,
	/// Whether Tern's recent log goes along until the user says otherwise.
	log:  bool,
}

/// Carly and plugins may draft feedback, or explicitly submit only the
/// supplied words. Never inherit a window's draft, screenshot or log.
pub(crate) fn action(app: &mut Tern, args: &serde_json::Value) -> Result<String, String> {
	let Action { kind, text, submit } = Action::deserialize(args).map_err(|e| e.to_string())?;
	let kind = kind.unwrap_or(Kind::Issue);
	if submit {
		fits(&text)?;
		if text.trim().is_empty() {
			return Err("Submitting feedback requires nonempty text".into());
		}
		if app.session.ephemeral() {
			return Err(tr!("stage.report.this_session_keeps_no_files").into_owned());
		}
		let draft = Draft {
			kind,
			message: text,
			trace: None,
			screenshot: None,
			facts: facts(app),
			log: Log::None,
		};
		file(app, draft, None);
		return Ok(if report::sends() {
			tr!("stage.report.sending_report").into_owned()
		} else {
			tr!("stage.report.saving_report").into_owned()
		});
	}
	prefill(app, Opening { kind, text, log: true })?;
	Ok(title(kind).into_owned())
}

/// Opens what an agent drafted (`tern mcp`): its words alone, for the user
/// to edit and send.
pub(super) fn draft(app: &mut Tern, draft: Drafted) -> Result<(), String> {
	prefill(app, Opening { kind: draft.topic.into(), text: draft.text, log: false })
}

/// Whether a report takes all of `text`.
fn fits(text: &str) -> Result<(), String> {
	(text.len() <= report::MAX_MESSAGE).ok_or_else(|| "Report text exceeds 16 KiB".into())
}

/// Opens the dialog with words someone else wrote, never over a draft.
fn prefill(app: &mut Tern, opening: Opening) -> Result<(), String> {
	fits(&opening.text)?;
	if app
		.report
		.dialog
		.as_ref()
		.is_some_and(|d| d.handle.is_open(&app.ui))
	{
		return Err("A feedback draft is already open".into());
	}
	super::palette::close(app);
	open(app, opening);
	Ok(())
}

/// Report issue or feature request…: opens the dialog, or focuses it.
pub fn feedback(app: &mut Tern) {
	if let Some(dialog) = &app.report.dialog
		&& dialog.handle.is_open(&app.ui)
	{
		dialog.area.focus(&mut app.ui);
		return;
	}
	open(app, Opening { kind: Kind::Issue, text: String::new(), log: true });
}

fn open(app: &mut Tern, Opening { kind, text, log }: Opening) {
	let enabled = !text.trim().is_empty();
	let (subtitle, send) = if report::sends() {
		(tr!("stage.report.to_the_tern_team"), tr!("stage.report.send"))
	} else {
		(tr!("stage.report.saved_in_the_logs_folder"), tr!("stage.report.save"))
	};
	let ui = &mut app.ui;
	sheets(ui);
	let scope = ui.body();
	let mut tabs = vec![
		(Kind::Issue.id().to_owned(), tr!("stage.report.issue").into_owned()),
		(Kind::Feature.id().to_owned(), tr!("stage.report.feature_request").into_owned()),
	];
	if kind == Kind::Performance {
		tabs.push((kind.id().to_owned(), tr!("stage.report.performance").into_owned()));
	}
	let handle = Dialog::new(title(kind))
		.subtitle(subtitle)
		.icon(Icon::Message)
		.size(DialogSize::Md)
		.tabs(tabs, kind.id(), |doc, value| {
			let value = value.to_owned();
			super::defer(doc, move |app| set_kind(app, &value));
		})
		.primary(send, |doc| super::defer(doc, submit))
		.on_close(|doc| super::defer(doc, closed))
		.open(ui, scope);
	ui.add_class(handle.card, "tn-fb");
	let area_node = ui.mount_component::<TextArea>(
		handle.body,
		TextArea::default()
			.value(text)
			.placeholder(placeholder(kind))
			.label(tr!("stage.report.report"))
			.min_rows(6)
			.max_rows(14)
			.submit_policy(SubmitPolicy::Never),
	);
	let area = ui
		.component_state::<TextArea>(area_node)
		.expect("mounted TextArea")
		.area();
	ui.on_action::<TextAreaAction>(area.root, |doc, action| {
		let TextAreaAction::Input(text) = action;
		let enabled = !text.trim().is_empty();
		super::defer(doc, move |app| {
			if let Some(dialog) = &app.report.dialog {
				dialog
					.handle
					.set_primary_enabled(&mut app.ui, enabled && !dialog.loading);
			}
		});
		true
	});
	let add = ui!(retain ui, area.bottom =>
		<button class="btn sm quiet tn-fb-add" type="button"
			on:click={|doc, _| super::defer(doc, shoot)}><i:plus/>{tr!("stage.report.screenshot")}</button>
	);
	ui!(retain ui, area.bottom =>
		<button class="btn sm quiet tn-fb-pick" type="button"
			on:click={|doc, _| super::defer(doc, pick)}>{tr!("stage.report.choose_image")}</button>
	);
	let log = Checkbox::<()>::default()
		.label(tr!("stage.report.include_tern_s_recent_log"))
		.checked(log)
		.render(ui, handle.body);
	ui.add_class(log.root, "tn-fb-log");
	ui!(retain ui, handle.body =>
		<p class="tn-fb-note">{tr!("stage.report.tern_adds_its_version_and_your_system")}</p>
	);
	handle.set_primary_enabled(ui, enabled);
	area.focus(ui);
	app.report.dialog = Some(Feedback { handle, area, kind, add, shot: None, loading: false, log });
}

/// The dialog's title for `kind`.
fn title(kind: Kind) -> std::borrow::Cow<'static, str> {
	if kind == Kind::Feature {
		tr!("stage.report.request_feature")
	} else {
		tr!("stage.report.report_issue")
	}
}

/// The text box's placeholder for `kind`.
fn placeholder(kind: Kind) -> std::borrow::Cow<'static, str> {
	if kind == Kind::Feature {
		tr!("stage.report.feature_prompt")
	} else {
		tr!("stage.report.issue_prompt")
	}
}

/// The header switched between Issue and Feature request.
fn set_kind(app: &mut Tern, value: &str) {
	let Some(dialog) = app.report.dialog.as_mut() else {
		return;
	};
	dialog.kind = if value == Kind::Feature.id() {
		Kind::Feature
	} else if value == Kind::Performance.id() {
		Kind::Performance
	} else {
		Kind::Issue
	};
	dialog.handle.set_title(&mut app.ui, &title(dialog.kind));
	app.ui
		.set_attr(dialog.area.input, "placeholder", placeholder(dialog.kind));
	dialog.area.focus(&mut app.ui);
}

/// The image a picker answered with.
enum Picked {
	/// A file (a desktop's file picker).
	File(PathBuf),
	/// A picture's contents (a phone's photo library, which names no paths).
	Contents(Blob),
}

impl Picked {
	/// The first of a picker's `files` and `blobs`; `None` when canceled.
	fn first(files: Vec<PathBuf>, blobs: Vec<Blob>) -> Option<Self> {
		let file = files.into_iter().next().map(Self::File);
		file.or_else(|| blobs.into_iter().next().map(Self::Contents))
	}

	/// Decodes it; runs on a worker.
	fn load(self) -> std::io::Result<Bitmap> {
		match self {
			Self::File(path) => report::load_image(&path),
			Self::Contents(blob) => report::decode_image(&blob.bytes),
		}
	}
}

/// Native picker. Its answer and the decoder's result belong to this
/// particular draft, not the next one opened in the same window.
fn pick(app: &mut Tern) {
	use stencil_window::system::{DialogResult, FileFilter, OpenDialog, PickSource};
	let Some(dialog) = app.report.dialog.as_ref().filter(|d| !d.loading) else {
		return;
	};
	let layer = dialog.handle.layer;
	let picker = OpenDialog {
		filters: vec![FileFilter {
			name:       tr!("blocks.canvas.images").into_owned(),
			extensions: stencil_image::Format::all_extensions()
				.map(String::from)
				.collect(),
		}],
		source: PickSource::Photos,
		..OpenDialog::default()
	};
	app.system
		.open_dialog_then(picker, move |app: &mut Tern, result| {
			if let DialogResult::Open { files, blobs } = result
				&& let Some(picked) = Picked::first(files, blobs)
				&& let Some(dialog) = app.report.dialog.as_mut()
				&& dialog.handle.layer == layer
				&& !dialog.loading
			{
				dialog.loading = true;
				dialog.handle.set_busy(&mut app.ui, true);
				let (tx, rx) = flume::bounded(1);
				let wake = app.ui.receive(layer, rx, move |doc, result| {
					super::defer(doc, move |app| attach(app, layer, result));
				});
				let spawned = Builder::new("tern-report-image", Qos::Utility).spawn(move || {
					let result = picked.load().map(|image| (thumbnail(&image), image));
					if tx.send(result).is_ok() {
						wake.wake();
					}
				});
				if let Err(error) = spawned {
					attach(app, layer, Err(error));
				}
			}
		});
}

/// Takes the window without the dialog and attaches it.
fn shoot(app: &mut Tern) {
	let Some(dialog) = app.report.dialog.as_mut().filter(|d| !d.loading) else {
		return;
	};
	dialog.loading = true;
	let layer = dialog.handle.layer;
	app.ui.add_class(layer, "tn-fb-shooting");
	app.ui.screenshot(
		|capture| capture.plain(),
		move |doc, image| {
			if doc.contains(layer) {
				doc.remove_class(layer, "tn-fb-shooting");
			}
			let image = Bitmap { width: image.width, height: image.height, pixels: image.pixels };
			let result = if image.width == 0 || image.height == 0 {
				Err(std::io::Error::other("Empty capture"))
			} else {
				Ok((thumbnail(&image), image))
			};
			super::defer(doc, move |app| attach(app, layer, result));
		},
	);
	app.render();
}

/// Replace only on success; a failed decode leaves the previous masks intact.
fn attach(app: &mut Tern, layer: NodeId, result: std::io::Result<(PremulBitmap, Bitmap)>) {
	let Some(dialog) = app
		.report
		.dialog
		.as_mut()
		.filter(|dialog| dialog.handle.layer == layer && dialog.handle.is_open(&app.ui))
	else {
		return;
	};
	let ui = &mut app.ui;
	dialog.loading = false;
	dialog.handle.set_busy(ui, false);
	let enabled = !dialog.area.value(ui).trim().is_empty();
	dialog.handle.set_primary_enabled(ui, enabled);
	let (small, image) = match result {
		Ok(images) => images,
		Err(error) => {
			stencil_kit::toast_level(
				ui,
				ToastLevel::Error,
				&tr!("stage.report.image_failed"),
				&error.to_string(),
			);
			return;
		},
	};
	if let Some(old) = dialog.shot.take() {
		ui.remove(old.chip);
	}
	let mut img = NodeId::default();
	let mut undo = NodeId::default();
	let chip = ui!(retain ui, dialog.area.leading =>
		<div class="tn-fb-shot">
			<span ref={&mut img} class="tn-fb-img" role="img"
				aria-label={tr!("stage.report.screenshot")}/>
			<div class="tn-fb-tools">
				<span>{tr!("stage.report.drag_to_redact")}</span>
				<button ref={&mut undo} class="btn sm quiet tn-fb-undo" type="button" hidden
					on:click={|doc, _| super::defer(doc, undo_mask)}>{tr!("stage.report.undo")}</button>
			</div>
			<button class="tn-fb-x" type="button" title={tr!("stage.report.remove_screenshot")}
				aria-label={tr!("stage.report.remove_screenshot")}
				on:click={|doc, _| super::defer(doc, detach)}><i:x/></button>
		</div>
	);
	let thumb = ui.add_image_for(img, ImageData {
		width:  small.width,
		height: small.height,
		format: ImageFormat::Rgba8Premul,
		bytes:  small.pixels.iter().flat_map(|px| px.0).collect(),
	});
	ui.set_painted(img, Thumb {
		key: thumb,
		aspect: image.width as f32 / image.height as f32,
		masks: Vec::new(),
		drag: None,
		undo,
	});
	for kind in [
		EventKind::PointerDown,
		EventKind::PointerMove,
		EventKind::PointerUp,
		EventKind::PointerCancel,
		EventKind::LostPointerCapture,
	] {
		ui.on(img, kind, mask_event);
	}
	ui.set_attr(dialog.add, "hidden", true);
	dialog.shot = Some(Shot { image, chip, preview: img });
	dialog.area.focus(ui);
	app.render();
}

/// Removes the attached screenshot.
fn detach(app: &mut Tern) {
	let Some(dialog) = app.report.dialog.as_mut() else {
		return;
	};
	let Some(shot) = dialog.shot.take() else {
		return;
	};
	app.ui.remove(shot.chip);
	app.ui.remove_attr(dialog.add, "hidden");
	dialog.area.focus(&mut app.ui);
	app.render();
}

/// `image` halved until its long side fits [`THUMB_MAX`], premultiplied.
fn thumbnail(image: &Bitmap) -> PremulBitmap {
	let mut small = stencil_image::halve_premul(image);
	while small.width.max(small.height) > THUMB_MAX {
		small = stencil_image::halve(&small);
	}
	small
}

/// A mask uses fractions of the uncropped image, independent of display
/// scale, thumbnail resolution and the window's size.
#[derive(Clone, Copy)]
struct Mask {
	start: [f32; 2],
	end:   [f32; 2],
}

impl Mask {
	fn bounds(self) -> [f32; 4] {
		let [x, y] = self.start;
		let [u, v] = self.end;
		[x.min(u), y.min(v), x.max(u), y.max(v)]
	}

	fn apply(self, image: &mut Bitmap) {
		let [left, top, right, bottom] = self.bounds();
		let w = image.width as usize;
		let h = image.height as f32;
		let x = (left * w as f32).floor() as usize..(right * w as f32).ceil() as usize;
		for row in (top * h).floor() as usize..(bottom * h).ceil() as usize {
			image.pixels[row * w + x.start..row * w + x.end].fill(Rgb8::BLACK.opaque());
		}
	}
}

struct Thumb {
	key:    ImageKey,
	aspect: f32,
	masks:  Vec<Mask>,
	drag:   Option<(u32, Mask)>,
	undo:   NodeId,
}

impl Thumb {
	fn fit(&self, area: gfx::Rect) -> gfx::Rect {
		let w = area.w.min(area.h * self.aspect);
		let h = w / self.aspect;
		gfx::Rect::new(area.x + (area.w - w) * 0.5, area.y + (area.h - h) * 0.5, w, h)
	}

	fn regions(&self) -> impl Iterator<Item = Mask> + '_ {
		self
			.masks
			.iter()
			.copied()
			.chain(self.drag.map(|(_, mask)| mask))
	}

	fn redact(&self, image: &mut Bitmap) {
		for mask in self.regions() {
			mask.apply(image);
		}
	}
}

impl Painted for Thumb {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(image) = cx.image(self.key) else {
			return;
		};
		let r = self.fit(cx.content.raw());
		cx.scene
			.image(r, gfx::Radii::ZERO, image, 1.0, gfx::Sampling::Linear);
		for mask in self.regions() {
			let [x, y, u, v] = mask.bounds();
			let rect = gfx::Rect::new(r.x + x * r.w, r.y + y * r.h, (u - x) * r.w, (v - y) * r.h);
			cx.scene
				.fill(rect, gfx::Radii::ZERO, &gfx::Paint::Solid(Rgba::BLACK));
		}
	}
}

fn mask_event(doc: &mut Document, ev: &mut Event) {
	let node = ev.current;
	let area = doc.rect(node).raw();
	let Some(thumb) = doc.painted::<Thumb>(node) else {
		return;
	};
	let rect = thumb.fit(area);
	let drag = thumb.drag;
	let undo = thumb.undo;
	drop(thumb);
	let id = ev.pointer.id;
	let point =
		[((ev.x - rect.x) / rect.w).clamp(0.0, 1.0), ((ev.y - rect.y) / rect.h).clamp(0.0, 1.0)];
	if ev.kind == EventKind::PointerDown && ev.button == PointerButton::Primary && drag.is_none() {
		ev.keep_focus();
		ev.prevent();
		ev.stop();
		doc.set_pointer_capture(node);
		doc.update_painted::<Thumb, _>(node, |t| {
			t.drag = Some((id, Mask { start: point, end: point }));
		});
	} else if let Some((pointer, mut mask)) = drag
		&& pointer == id
	{
		ev.stop();
		if matches!(ev.kind, EventKind::PointerMove | EventKind::PointerUp) {
			mask.end = point;
		}
		if ev.kind == EventKind::PointerMove {
			doc.update_painted::<Thumb, _>(node, |t| t.drag = Some((id, mask)));
		} else {
			let [x, y, u, v] = mask.bounds();
			doc.update_painted::<Thumb, _>(node, |t| {
				t.drag = None;
				if x < u && y < v {
					t.masks.push(mask);
				}
			});
			if x < u && y < v {
				doc.remove_attr(undo, "hidden");
			}
			if ev.kind == EventKind::PointerUp {
				doc.release_pointer_capture();
			}
		}
	}
}

fn undo_mask(app: &mut Tern) {
	let Some(shot) = app.report.dialog.as_ref().and_then(|d| d.shot.as_ref()) else {
		return;
	};
	if let Some(Some(undo)) = app.ui.update_painted::<Thumb, _>(shot.preview, |t| {
		t.masks.pop();
		t.masks.is_empty().then_some(t.undo)
	}) {
		app.ui.set_attr(undo, "hidden", true);
	}
}

/// Send: files the report and closes the dialog (a blank one shakes).
fn submit(app: &mut Tern) {
	let Some(dialog) = &app.report.dialog else {
		return;
	};
	if dialog.loading {
		return;
	}
	let message = dialog.area.value(&app.ui);
	if message.trim().is_empty() {
		dialog.handle.shake(&mut app.ui);
		return;
	}
	let Some(dialog) = app.report.dialog.take() else {
		return;
	};
	let log = if dialog.log.checked(&app.ui) {
		Log::Window
	} else {
		Log::None
	};
	// Never fall back to the original if the preview disappeared.
	let screenshot = dialog.shot.and_then(|mut shot| {
		let preview = app.ui.painted::<Thumb>(shot.preview)?;
		preview.redact(&mut shot.image);
		Some(shot.image)
	});
	dialog.handle.close(&mut app.ui);
	let facts = facts(app);
	file(app, Draft { kind: dialog.kind, message, trace: None, screenshot, facts, log }, None);
	app.render();
}

/// The user dismissed the dialog (Esc, Cancel, ×).
fn closed(app: &mut Tern) {
	app.report.dialog = None;
	app.render();
}

/// Files `draft` on a worker, with `profile`'s trace (and how long it
/// recorded) once its writer has finished it; [`filed`] says where it went.
/// The window's body owns the worker's channel, so a closed window drops
/// the answer.
/// A session that leaves no files behind (headless) files nothing.
fn file(app: &mut Tern, mut draft: Draft, profile: Option<(Stopping, Duration)>) {
	let profiled = profile.is_some();
	if app.session.ephemeral() {
		if let Some((trace, _)) = profile {
			trace.discard();
		}
		filed(
			app,
			profiled,
			&Filed::Lost(tr!("stage.report.this_session_keeps_no_files").into_owned()),
		);
		return;
	}
	let token = token(app);
	let (tx, rx) = flume::bounded(1);
	let owner = app.ui.body();
	let wake = app.ui.receive(owner, rx, move |doc, report| {
		super::defer(doc, move |app| {
			filed(app, profiled, &report);
			app.render();
		});
	});
	let spawned = Builder::new("tern-report", Qos::Utility).spawn(move || {
		draft.trace = profile.and_then(|(trace, took)| Some((trace.wait()?.path, took)));
		// A desktop's crash reports gathered them at launch.
		#[cfg(not(desktop))]
		crate::facts::gather();
		let filed = report::file(draft, token);
		if tx.send(filed).is_ok() {
			wake.wake();
		}
	});
	if let Err(error) = spawned {
		filed(app, profiled, &Filed::Lost(error.to_string()));
	}
}

/// Gets the account's access token on the worker, when the window has one.
#[cfg(desktop)]
fn token(app: &Tern) -> impl FnOnce() -> Option<String> + Send + use<> {
	let access = super::account::access(app);
	move || access?.token(report::TOKEN_WAIT).ok()
}

/// A phone has no Stencil account: its reports go without a token.
#[cfg(not(desktop))]
const fn token(_: &Tern) -> impl FnOnce() -> Option<String> + Send + use<> {
	|| None
}

/// A toast saying where a report went; a performance profile's
/// pill goes. On a desktop, a report saved here offers to show its folder
/// and, a performance report in a development build, Fix it ([`offer`]).
fn filed(app: &mut Tern, profiled: bool, filed: &Filed) {
	if profiled {
		clear_perf(app);
	}
	// The updater's build identity, independent of where the app was
	// launched and whether TERN_REPORTS overrides delivery.
	let fix = profiled && crate::commit().is_none();
	let (level, text, sub, dir) = match filed {
		Filed::Sent(dir, _) => (
			ToastLevel::Success,
			tr!("stage.report.report_sent"),
			tr!("stage.report.thanks_for_helping_make_tern_better"),
			fix.then_some(dir),
		),
		Filed::Saved(dir) => (
			ToastLevel::Info,
			tr!("stage.report.report_saved"),
			Cow::Owned(dir.display().to_string()),
			Some(dir),
		),
		Filed::Later(dir, why) => (
			ToastLevel::Info,
			tr!("stage.report.report_not_sent_yet"),
			Cow::Owned(tr!("stage.report.tern_sends_it_at_a_later_launch", why = why)),
			fix.then_some(dir),
		),
		Filed::Refused(dir, status) => (
			ToastLevel::Error,
			tr!("stage.report.the_report_was_not_accepted"),
			Cow::Owned(tr!("stage.report.the_build_service_answered_it_is_saved", status = *status)),
			Some(dir),
		),
		Filed::Lost(why) => (
			ToastLevel::Error,
			tr!("stage.report.couldn_t_save_the_report"),
			Cow::Borrowed(why.as_str()),
			None,
		),
	};
	let toast = ToastSpec { level, text: &text, sub: &sub, ..ToastSpec::default() };
	#[cfg(desktop)]
	if let Some(dir) = dir {
		offer(app, toast, dir, fix);
		return;
	}
	// A phone's app folder shows in no file manager.
	#[cfg(not(desktop))]
	let _ = dir;
	toast.show(&mut app.ui);
}

/// Shows `toast` with a button revealing the report's folder `dir` and, for
/// `fix`, Fix it ([`fix_it`]).
#[cfg(desktop)]
fn offer(app: &mut Tern, toast: ToastSpec<'_>, dir: &Path, fix: bool) {
	let reveal_label = stencil_platform::reveal_label();
	let fix_label = tr!("stage.report.fix_it");
	let action = fix.then(|| {
		let dir = dir.to_owned();
		ToastAction {
			label:    &fix_label,
			keys:     "",
			primary:  true,
			on_click: Box::new(move |doc| {
				let dir = dir.clone();
				super::defer(doc, move |app| fix_report(app, dir));
			}),
		}
	});
	let dir = dir.to_owned();
	let reveal = ToastAction {
		label:    &reveal_label,
		keys:     "",
		primary:  false,
		on_click: Box::new(move |doc| {
			let dir = dir.clone();
			super::defer(doc, move |app| app.system.reveal_path(dir));
		}),
	};
	if let Some(toast) = toast.actions(&mut app.ui, iter::once(reveal).chain(action))
		&& fix
	{
		app.ui
			.attach_component_sheets(toast, stencil_kit::TOAST_HOST, &[REPORT]);
		app.ui.add_class(toast, "tn-fix");
	}
}

/// Prefer the checkout being run. An installed developer bundle can be
/// outside every checkout, with Finder's working directory.
#[cfg(desktop)]
fn checkout() -> Option<PathBuf> {
	let source = stencil_harness::SourceCrate { package: env!("CARGO_PKG_NAME"), source: file!() };
	let workspace = |tern: &Path| {
		tern
			.ancestors()
			.find(|dir| dir.join("Cargo.lock").is_file() && dir.join(source.source).is_file())
			.map(Path::to_owned)
	};
	let root = source.dir().as_deref().and_then(workspace);
	// Finder starts an installed developer bundle outside every checkout. Never
	// embed a build machine's source path in a shipping binary, nor where it
	// only makes each checkout build its own tern.
	#[cfg(all(target_os = "macos", not(stencil_shipping)))]
	let root = root.or_else(|| workspace(Path::new(env!("CARGO_MANIFEST_DIR"))));
	root
}

/// Resolve the agent's working directory only on click. If the checkout
/// moved, let the developer choose it rather than using the active project.
#[cfg(desktop)]
fn fix_report(app: &mut Tern, dir: PathBuf) {
	if let Some(root) = checkout() {
		fix_it(app, root, &dir);
		return;
	}
	let dialog = stencil_window::system::OpenDialog {
		title: Some(format!("Tern — {}", tr!("git.dialog.choose_a_folder"))),
		button: Some(tr!("stage.report.fix_it").into_owned()),
		pick: stencil_window::system::Pick::Directories,
		..stencil_window::system::OpenDialog::default()
	};
	app.system
		.open_dialog_then(dialog, move |app: &mut Tern, result| {
			if let stencil_window::system::DialogResult::Open { files, .. } = result
				&& let Some(root) = files.into_iter().next()
			{
				let source = root.join(file!());
				if source.is_file() {
					fix_it(app, root, &dir);
				} else {
					stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Error,
						&tr!("stage.report.couldn_t_start_the_agent"),
						&tr!("git.folders.value_does_not_exist", value = source.display().to_string()),
					);
				}
			}
		});
}

/// Fix it: starts Settings' agent in checkout `root`, in a tab of its own,
/// on the performance report saved in `dir` ([`report::fix_prompt`]); the
/// agent takes focus.
#[cfg(desktop)]
fn fix_it(app: &mut Tern, root: PathBuf, dir: &Path) {
	let prompt = report::fix_prompt(dir);
	match agents::start(app, root, None, prompt, Some(AgentPlacement::NewTab), false) {
		Ok(pane) => {
			tracing::info!(pane, report = %dir.display(), "agent started on a performance report");
			app.render();
			stage::focus_grid(app);
		},
		Err(error) => {
			tracing::warn!(%error, "cannot start an agent on a performance report");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.report.couldn_t_start_the_agent"),
				&error,
			);
		},
	}
}

#[cfg(test)]
#[test]
fn report_action_prefills_without_sending_or_replacing_a_draft() {
	use serde_json::json;

	use crate::{plugins::ops::actions, session::Session, settings::Settings};

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	let args = json!({"kind": "feature", "text": "Allow this\non mobile"});
	actions::run(&mut app, "report_issue", Some(&args)).unwrap();
	let dialog = app.report.dialog.as_ref().unwrap();
	assert_eq!(dialog.kind, Kind::Feature);
	assert_eq!(dialog.area.value(&app.ui), "Allow this\non mobile");
	assert!(
		app.ui
			.attr(dialog.handle.primary.unwrap(), "disabled")
			.is_none()
	);
	assert!(actions::run(&mut app, "report_issue", Some(&json!({"text":"replace"}))).is_err());
	let dialog = app.report.dialog.as_ref().unwrap();
	assert_eq!(dialog.area.value(&app.ui), "Allow this\non mobile");
}

#[cfg(test)]
#[test]
fn an_agents_draft_leaves_the_log_out_and_never_replaces_a_draft() {
	use crate::{daemon::open::Topic, session::Session, settings::Settings};

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	let drafted = |topic, text: &str| Drafted { topic, text: text.into() };
	assert!(draft(&mut app, drafted(Topic::Issue, &"x".repeat(report::MAX_MESSAGE + 1))).is_err());
	assert!(app.report.dialog.is_none());

	draft(&mut app, drafted(Topic::Feature, "Tabs in rows")).unwrap();
	assert!(draft(&mut app, drafted(Topic::Issue, "replace")).is_err());
	let dialog = app.report.dialog.as_ref().unwrap();
	assert_eq!(dialog.kind, Kind::Feature);
	assert_eq!(dialog.area.value(&app.ui), "Tabs in rows");
	assert!(!dialog.log.checked(&app.ui));
}

#[cfg(test)]
#[test]
fn report_action_requires_explicit_boolean_submit_and_valid_text() {
	use serde_json::json;

	use crate::{plugins::ops::actions, session::Session, settings::Settings};

	let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
	for args in [
		json!({"text":"message", "submit":"true"}),
		json!({"submit":true, "text":"  "}),
		json!({"kind":"wrong"}),
		json!({"text":"message", "send":true}),
	] {
		assert!(actions::run_command(&mut app, "report_issue", Some(&args)).is_err());
	}
	let args = json!({"kind":"performance", "text":"slow", "submit":true});
	let error = actions::run_command(&mut app, "report_issue", Some(&args)).unwrap_err();
	assert_eq!(error, tr!("stage.report.this_session_keeps_no_files"));
	assert!(app.report.dialog.is_none());
}

#[cfg(test)]
#[test]
fn a_phones_picked_picture_loads_from_its_contents_and_canceling_picks_none() {
	let image = Bitmap { width: 2, height: 1, pixels: vec![Rgb8::WHITE.opaque(); 2] };
	let blob = |bytes: Vec<u8>| Blob {
		name:  String::from("IMG_1.png"),
		mime:  String::from("image/png"),
		bytes: bytes.into(),
	};
	let png = report::screenshot_png(&image).unwrap();
	let loaded = Picked::first(Vec::new(), vec![blob(png)])
		.unwrap()
		.load()
		.unwrap();
	assert_eq!((loaded.width, loaded.height, loaded.pixels), (2, 1, image.pixels));
	let broken = Picked::first(Vec::new(), vec![blob(b"not a picture".to_vec())]).unwrap();
	assert!(broken.load().is_err());
	assert!(Picked::first(Vec::new(), Vec::new()).is_none());
}

#[cfg(test)]
#[test]
fn report_redaction_blacks_out_full_pixels_in_the_uploaded_png() {
	let white = Rgb8::WHITE.opaque();
	let mut image = Bitmap { width: 8, height: 4, pixels: vec![white; 32] };
	// Drag up and left, partly covering each edge pixel.
	Mask { start: [0.74, 0.73], end: [0.26, 0.27] }.apply(&mut image);
	Mask { start: [0.875, 0.75], end: [1.0, 1.0] }.apply(&mut image);
	let png = report::screenshot_png(&image).unwrap();
	let saved =
		stencil_image::decode(stencil_image::Format::Png, &png, stencil_image::Limits::NONE).unwrap();
	for (i, &pixel) in saved.pixels.iter().enumerate() {
		let covered = ((2..6).contains(&(i % 8)) && (1..3).contains(&(i / 8))) || i == 31;
		assert_eq!(pixel, if covered { Rgb8::BLACK.opaque() } else { white }, "pixel {i}");
	}
}

#[cfg(test)]
#[test]
fn saved_profile_starts_the_agent_in_tern_not_the_profiled_project() {
	use crate::{session::Session, settings::Settings};

	let project = tempfile::tempdir().unwrap();
	let settings = Settings { agent_command: String::from("cat"), ..Settings::default() };
	let mut app = Tern::new(Session::new(settings, project.path().to_owned(), true));
	let dir = project.path().join("reports/performance");
	filed(&mut app, true, &Filed::Saved(dir.clone()));
	let buttons = app.ui.query_all(".toast-act.primary").unwrap();
	if crate::commit().is_some() {
		assert!(buttons.is_empty());
		return;
	}
	let [fix] = buttons[..] else {
		panic!("a saved development profile should offer Fix it");
	};
	assert!(app.ui.click(fix));
	app.drain_deferred();
	let pane = app.session.focused().unwrap();
	assert!(pane.dir.path.join(file!()).is_file(), "{}", pane.dir.path.display());
	assert!(
		pane
			.agent
			.prompt
			.as_ref()
			.is_some_and(|p| p.text().contains(&dir.display().to_string()))
	);
}

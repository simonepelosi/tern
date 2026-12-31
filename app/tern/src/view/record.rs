//! Pane recordings, uploaded to live.omp.sh as clips.
//!
//! Record pane (the palette, a terminal's pane menu) has the pane's daemon
//! write what its program writes into an `.ompcast` v2 clip
//! ([`crate::daemon::wire::Request::Record`]); Stop recording uploads it.
//!
//! While a pane is recorded, its edge glows red (stage.css
//! `.tn-pane.recording`, over the agent glow; dimmed and still while paused)
//! and a glass pill floats in its top-right corner in every window showing
//! it ([`Pill`]): a pulsing dot, the length (`m:ss`, ticked by a timer on the
//! document clock, [`tick`]), Pause or Resume and Stop. A recording that
//! reached the clip's limits says so and waits to be stopped.
//!
//! Recording needs a Stencil account: signed out, Record pane starts
//! signing in and says why. The clip comes back to the window that stopped
//! it (or started it, when the pane ended it): a worker posts it to
//! `{TERN_LIVE_URL or https://live.omp.sh}/api/clips` with the account's
//! token while the pill reads Uploading, then the clip's link goes on the
//! clipboard and a toast offers to open it. A clip that can't go up is
//! saved under Tern's state directory (`recordings/`), and the toast names
//! the file.

use std::time::Duration;

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_kit::ToastLevel;
use stencil_ui::{Document, NodeId, TimerId, ui};
use tern_icons::Icon;

use super::Tern;
#[cfg(desktop)]
use super::services::Capability;
use crate::{
	daemon::{
		client::{Client, Recorded, Recording},
		wire::{self, RecordAction, RecordPhase},
	},
	session::{
		Session,
		hosts::{self, host_of, native},
	},
};

/// The live clip service when `TERN_LIVE_URL` names none.
#[cfg(desktop)]
const DEFAULT_LIVE_URL: &str = "https://live.omp.sh";
/// Overrides the live clip service's origin (a local one for tests).
#[cfg(desktop)]
const LIVE_URL_ENV: &str = "TERN_LIVE_URL";
/// How long an upload may take, headers and body (30 MiB on a slow link).
#[cfg(desktop)]
const UPLOAD_TIMEOUT: Duration = Duration::from_mins(5);
/// How long the account worker may take for a token.
#[cfg(desktop)]
const TOKEN_WAIT: Duration = Duration::from_secs(30);

/// What this window does with recordings: the clips it uploads.
#[derive(Default)]
pub struct Recorder {
	/// Panes whose clip this window is uploading (their pill reads
	/// Uploading).
	uploading: Vec<u64>,
	/// Where each pane's recording stood when the window last rendered:
	/// news that changes it renders again ([`poll`]).
	seen:      HashMap<u64, RecordPhase>,
	/// The uploads under way.
	#[cfg(desktop)]
	uploads:   Vec<flume::Receiver<Uploaded>>,
}

#[cfg(desktop)]
pub(in crate::view) fn install(app: &mut Tern) {
	app.subscribe(app.stage.root(), &[Capability::Recordings], poll_uploads);
}

/// What the pill shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
	/// Recording: the dot pulses and the time runs.
	Recording,
	/// Paused: the dot and time stand.
	Paused,
	/// The clip is full: it waits to be stopped.
	Full,
	/// The clip is on its way up.
	Uploading,
}

#[derive(Clone)]
struct PillAction(u64, RecordAction);

/// A pane's floating recording control (`.tn-rec`).
pub struct Pill {
	/// Where the control and its timer live.
	host:  NodeId,
	timer: Option<TimerId>,
}

impl Pill {
	/// An empty control in `body`.
	pub fn mount(ui: &mut Document, body: NodeId) -> Self {
		let host = ui!(retain ui, body => <div class="tn-rec-host"/>);
		ui.on_action::<PillAction>(host, |doc, action| {
			let PillAction(id, action) = action.clone();
			super::defer(doc, move |app| act(app, id, action));
			true
		});
		Self { host, timer: None }
	}

	/// Shows `look` for pane `id`, its recording at `elapsed`.
	fn show(&mut self, ui: &mut Document, id: u64, look: Option<Look>, elapsed: Duration) {
		ui!(patch ui, self.host =>
			<div class="tn-rec-host">
				if let Some(look) = look {
					<div class="tn-rec" role="toolbar" aria-label={tr!("stage.record.recording")}
						class:on={look == Look::Recording} class:paused={look == Look::Paused}
						class:full={look == Look::Full} class:uploading={look == Look::Uploading}
						on:pointerdown={|_, ev| ev.stop()}>
						<span class="tn-rec-dot" aria-hidden="true"/>
						if look != Look::Uploading {
							<span class="tn-rec-time" role="timer">{clock(elapsed)}</span>
						}
						<span class="tn-rec-note">{match look {
							Look::Recording => std::borrow::Cow::Borrowed(""),
							Look::Paused => tr!("stage.record.paused"),
							Look::Full => tr!("stage.record.limit_reached"),
							Look::Uploading => tr!("stage.record.uploading"),
						}}</span>
						if look == Look::Recording {
							<button class="tn-rec-btn" type="button" title={tr!("stage.record.pause_recording")}
								aria-label={tr!("stage.record.pause_recording")}
								on:click={PillAction(id, RecordAction::Pause)}><i:pause/></button>
						} else if look == Look::Paused {
							<button class="tn-rec-btn" type="button" title={tr!("stage.record.resume_recording")}
								aria-label={tr!("stage.record.resume_recording")}
								on:click={PillAction(id, RecordAction::Resume)}><i:play/></button>
						}
						if look != Look::Uploading {
							<button class="tn-rec-btn tn-rec-stop" type="button" title={tr!("stage.record.stop_recording_and_upload")}
								aria-label={tr!("stage.record.stop_recording")}
								on:click={PillAction(id, RecordAction::Stop)}><i:stop/></button>
						}
					</div>
				}
			</div>
		);
		if look != Some(Look::Recording) {
			if let Some(timer) = self.timer.take() {
				ui.cancel_timer_for(self.host, timer);
			}
		} else if self.timer.is_none() {
			let into = u64::try_from(elapsed.as_millis() % 1000).unwrap_or(0);
			// Just past the second, so it reads the new one.
			let wait = (1000 - into + 5) as f64;
			self.timer = Some(
				ui.after_for(self.host, wait, move |doc| super::defer(doc, move |app| tick(app, id))),
			);
		}
	}
}

/// `elapsed` as `m:ss` (`h:mm:ss` past an hour).
pub(super) fn clock(elapsed: Duration) -> String {
	let secs = elapsed.as_secs();
	let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
	if h > 0 {
		format!("{h}:{m:02}:{s:02}")
	} else {
		format!("{m}:{s:02}")
	}
}

/// The daemon client of pane `id`'s host.
fn client(session: &Session, id: u64) -> Option<&Client> {
	session.screen_client(host_of(id))
}

/// Pane `id`'s recording as its daemon last said; `None` while it is not
/// recorded.
pub fn recording(session: &Session, id: u64) -> Option<Recording> {
	client(session, id)?.recording(native(id))
}

/// Whether pane `id` can be recorded: it runs a program, on a host whose
/// daemon records panes.
fn recordable(session: &Session, id: u64) -> bool {
	session.pane(id).is_some_and(|p| p.term.is_some())
		&& client(session, id).is_some_and(|c| c.level() >= wire::RECORD_LEVEL)
}

/// Whether the pane menu offers Record pane or Stop recording for pane
/// `id`.
pub fn offered(app: &Tern, id: u64) -> bool {
	recording(&app.session, id).is_some() || (cfg!(native) && recordable(&app.session, id))
}

/// Whether Record pane runs for the focused pane (the palette lists it).
pub fn available(app: &Tern) -> bool {
	app.session.focus_id().is_some_and(|id| offered(app, id))
}

/// Whether the focused pane is recorded: Record pane reads Stop recording.
pub fn focused_recording(app: &Tern) -> bool {
	app.session
		.focus_id()
		.is_some_and(|id| recording(&app.session, id).is_some())
}

/// Record pane on the focused pane ([`toggle`]).
pub fn toggle_focused(app: &mut Tern) {
	if let Some(id) = app.session.focus_id() {
		toggle(app, id);
	}
}

/// Starts recording pane `id`, or stops recording it.
pub fn toggle(app: &mut Tern, id: u64) {
	if recording(&app.session, id).is_some() {
		act(app, id, RecordAction::Stop);
	} else {
		start(app, id);
	}
}

/// Starts recording pane `id`, titled as the pane: signed out, signs in
/// first.
fn start(app: &mut Tern, id: u64) {
	if !super::account::signed_in(app) {
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&tr!("stage.record.sign_in_to_record_panes"),
			&tr!("stage.record.recordings_upload_to_live_omp_sh_with"),
		);
		super::account::sign_in(app);
		return;
	}
	let Some(title) = app.session.pane(id).map(crate::session::Pane::label) else {
		return;
	};
	act(app, id, RecordAction::Start { title });
}

/// Asks pane `id`'s daemon to do `action` to its recording.
fn act(app: &mut Tern, id: u64, action: RecordAction) {
	let sent = client(&app.session, id).map(|client| client.record(native(id), action));
	match sent {
		Some(Ok(())) => {},
		Some(Err(error)) => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.record.can_t_record_this_pane"),
				&error.to_string(),
			);
		},
		None => {
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.record.can_t_record_this_pane"),
				&tr!("stage.record.its_host_is_not_connected"),
			);
		},
	}
	app.render();
}

/// Shows pane `id`'s recording on its pane (`root`'s classes, the glow) and
/// in its control.
pub(super) fn sync_pane(
	ui: &mut Document,
	root: NodeId,
	pill: &mut Pill,
	id: u64,
	session: &Session,
	recorder: &Recorder,
) {
	let state = recording(session, id);
	let look = match state.map(|r| r.phase) {
		Some(RecordPhase::Recording) => Some(Look::Recording),
		Some(RecordPhase::Paused) => Some(Look::Paused),
		Some(RecordPhase::Full) => Some(Look::Full),
		None => recorder.uploading.contains(&id).then_some(Look::Uploading),
	};
	ui.toggle_class(root, "recording", state.is_some());
	ui.toggle_class(root, "rec-still", matches!(look, Some(Look::Paused | Look::Full)));
	ui.toggle_class(root, "rec-shown", look.is_some());
	pill.show(ui, id, look, state.map_or_default(|r| r.elapsed));
}

/// The time on pane `id`'s control is due a new second.
fn tick(app: &mut Tern, id: u64) {
	let state = recording(&app.session, id);
	let Tern { ui, stage, .. } = app;
	let Some(pill) = stage.record_pill(id) else {
		return;
	};
	pill.timer = None;
	// Other phases render when the session reports the transition.
	if let Some(r) = state.filter(|r| r.phase == RecordPhase::Recording) {
		pill.show(ui, id, Some(Look::Recording), r.elapsed);
	}
}

/// Takes what the daemons said of recordings: clips that came back to this
/// window go up; true when a recording's state changed, so the window
/// renders.
pub fn poll(app: &mut Tern) -> bool {
	let mut ended = Vec::new();
	for host in app.session.hosts() {
		if let Some(client) = host.link.client() {
			ended.extend(
				client
					.take_recorded()
					.into_iter()
					.map(|r| (hosts::tagged(host.id, r.pane), r)),
			);
		}
	}
	let mut changed = !ended.is_empty();
	for (id, recorded) in ended {
		finished(app, id, recorded);
	}
	let now: HashMap<u64, RecordPhase> = app
		.session
		.panes
		.iter()
		.filter_map(|p| Some((p.id, recording(&app.session, p.id)?.phase)))
		.collect();
	if now != app.recorder.seen {
		app.recorder.seen = now;
		changed = true;
	}
	changed
}

/// A recording of pane `id` ended with its clip, or why there is none.
fn finished(app: &mut Tern, id: u64, recorded: Recorded) {
	match recorded.cast {
		Ok(cast) => {
			tracing::info!(pane = id, bytes = cast.len(), "pane recording to upload");
			upload(app, id, cast);
		},
		Err(error) => {
			tracing::warn!(pane = id, %error, "pane recording failed");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.record.recording_failed"),
				&error,
			);
		},
	}
}

/// How a clip went: its link, or why it didn't go up and where it was
/// saved (or why it wasn't).
#[cfg(native)]
type Clip = Result<String, (String, Result<std::path::PathBuf, String>)>;

/// What an upload came to.
#[cfg(desktop)]
struct Uploaded {
	/// The pane recorded.
	pane: u64,
	/// How it went.
	clip: Clip,
}

/// How the worker gets the account's token.
#[cfg(desktop)]
enum Bearer {
	/// From the account worker.
	Access(crate::account::Access),
	/// A scenario's signed-in account (`account signed-in`): no worker, so
	/// a stand-in token, for a local clip service.
	Scripted,
}

#[cfg(desktop)]
impl Bearer {
	/// A fresh token.
	fn token(&self) -> Result<String, String> {
		match self {
			Self::Access(access) => access.token(TOKEN_WAIT),
			Self::Scripted => Ok(String::from("scripted")),
		}
	}
}

/// Posts pane `id`'s clip `cast` to the live clip service on a worker;
/// [`poll_uploads`] takes the outcome.
#[cfg(desktop)]
fn upload(app: &mut Tern, id: u64, cast: bytes::Bytes) {
	let bearer = super::account::access(app)
		.map(Bearer::Access)
		.or_else(|| super::account::scripted_in(app).then_some(Bearer::Scripted));
	let Some(bearer) = bearer else {
		failed_upload(
			app,
			id,
			&cast,
			tr!("stage.record.sign_in_to_stencil_to_upload_recordings").into_owned(),
		);
		return;
	};
	let (tx, rx) = flume::bounded(1);
	let wake = app.service_wake(Capability::Recordings);
	let worker = cast.clone();
	let spawned = stencil_thread::Builder::new("tern-clip-upload", stencil_thread::Qos::Utility)
		.spawn(move || {
			let _span = tracing::debug_span!("clip_upload", bytes = worker.len()).entered();
			let clip = post(&bearer, &worker).map_err(|error| {
				tracing::warn!(%error, "cannot upload a recording");
				let saved = save(&worker);
				(error, saved)
			});
			if tx.send(Uploaded { pane: id, clip }).is_ok() {
				wake.wake();
			}
		});
	match spawned {
		Ok(_) => {
			app.recorder.uploads.push(rx);
			app.recorder.uploading.push(id);
		},
		Err(error) => failed_upload(app, id, &cast, error.to_string()),
	}
}

/// A clip that can't go up from this window: saved, and a toast says
/// where.
#[cfg(native)]
fn failed_upload(app: &mut Tern, id: u64, cast: &[u8], error: String) {
	let saved = save(cast);
	report(app, id, Err((error, saved)));
}

/// A window that can't upload (no account here): the clip is saved, and a
/// toast says where.
#[cfg(all(native, not(desktop)))]
fn upload(app: &mut Tern, id: u64, cast: bytes::Bytes) {
	failed_upload(
		app,
		id,
		&cast,
		tr!("stage.record.uploading_recordings_needs_tern_for_the_desktop").into_owned(),
	);
}

/// A browser tab keeps no files: the clip is dropped, and a toast says so.
#[cfg(wasm)]
fn upload(app: &mut Tern, _id: u64, _cast: bytes::Bytes) {
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("stage.record.couldn_t_keep_the_recording"),
		&tr!("stage.record.stop_recordings_in_tern_for_the_desktop"),
	);
}

/// The live clip service's origin.
#[cfg(desktop)]
fn live_url() -> String {
	std::env::var(LIVE_URL_ENV)
		.ok()
		.map(|v| v.trim().trim_end_matches('/').to_owned())
		.filter(|v| !v.is_empty())
		.unwrap_or_else(|| DEFAULT_LIVE_URL.to_owned())
}

/// Posts gzipped clip `cast` (`POST /api/clips`): its link, or the
/// service's error.
#[cfg(desktop)]
fn post(bearer: &Bearer, cast: &[u8]) -> Result<String, String> {
	let token = bearer.token()?;
	let origin = live_url();
	let mut response = crate::service::http_agent(Some(UPLOAD_TIMEOUT))
		.post(format!("{origin}/api/clips"))
		.header("Authorization", &format!("Bearer {token}"))
		.header("Content-Type", stencil_filetype::mime::APPLICATION_X_NDJSON)
		.header("Content-Encoding", "gzip")
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
		.send(cast)
		.map_err(|e| {
			tr!(
				"stage.record.could_not_reach",
				origin = AsRef::<str>::as_ref(&origin),
				e = stencil_i18n::Arg::display(&e),
			)
		})?;
	let status = response.status().as_u16();
	let body = response.body_mut().read_to_vec().map_err(|e| {
		tr!(
			"stage.record.could_not_read_the_answer_from",
			origin = AsRef::<str>::as_ref(&origin),
			e = stencil_i18n::Arg::display(&e),
		)
	})?;
	answer(status, &body)
}

/// The clip's link from the service's answer `body` of `status`, else its
/// error.
#[cfg(desktop)]
fn answer(status: u16, body: &[u8]) -> Result<String, String> {
	let json: Option<serde_json::Value> = serde_json::from_slice(body).ok();
	let field = |key: &str| {
		json
			.as_ref()
			.and_then(|j| j.get(key))
			.and_then(serde_json::Value::as_str)
			.map(str::to_owned)
	};
	if (200..300).contains(&status) {
		return field("url")
			.filter(|url| url.starts_with("https://") || url.starts_with("http://"))
			.ok_or_else(|| tr!("stage.record.the_clip_service_gave_no_link").into_owned());
	}
	Err(
		field("error")
			.unwrap_or_else(|| tr!("stage.record.the_clip_service_answered", status = status,)),
	)
}

/// Saves clip `cast` under the state directory's `recordings/`: its path.
#[cfg(native)]
fn save(cast: &[u8]) -> Result<std::path::PathBuf, String> {
	let dir = crate::daemon::state_dir()
		.ok_or_else(|| tr!("stage.record.tern_has_no_state_directory").into_owned())?
		.join("recordings");
	std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
	let stamp = jiff::Timestamp::now().strftime("%Y%m%d-%H%M%S");
	let mut path = dir.join(format!("Tern-{stamp}.ompcast.gz"));
	let mut n = 1;
	while path.exists() {
		n += 1;
		path = dir.join(format!("tern-{stamp}-{n}.ompcast.gz"));
	}
	std::fs::write(&path, cast).map_err(|e| e.to_string())?;
	Ok(path)
}

/// Takes the uploads that finished: the link goes on the clipboard, and a
/// toast offers to open it or says what went wrong.
#[cfg(desktop)]
fn poll_uploads(app: &mut Tern) {
	let mut done = Vec::new();
	app.recorder.uploads.retain(|rx| match rx.try_recv() {
		Ok(uploaded) => {
			done.push(uploaded);
			false
		},
		Err(flume::TryRecvError::Empty) => true,
		Err(flume::TryRecvError::Disconnected) => false,
	});
	if done.is_empty() {
		return;
	}
	for uploaded in done {
		report(app, uploaded.pane, uploaded.clip);
	}
	app.render();
}

/// Says how pane `id`'s clip went: its link copied, or the error and where
/// it was saved.
#[cfg(native)]
fn report(app: &mut Tern, id: u64, clip: Clip) {
	app.recorder.uploading.retain(|&pane| pane != id);
	match clip {
		Ok(url) => {
			tracing::info!(pane = id, %url, "recording uploaded");
			app.system.set_clipboard(stencil_window::ClipboardData {
				text: Some(url.clone()),
				..stencil_window::ClipboardData::default()
			});
			let open = url.clone();
			stencil_kit::toast_action(
				&mut app.ui,
				ToastLevel::Success,
				&tr!("stage.record.clip_uploaded"),
				&tr!("stage.record.link_copied", url = AsRef::<str>::as_ref(&url)),
				&tr!("stage.record.open"),
				"",
				move |doc| {
					let open = open.clone();
					super::defer(doc, move |app| app.system.open_url(open));
				},
			);
		},
		Err((error, saved)) => {
			let sub = match saved {
				Ok(path) => tr!(
					"stage.record.saved_to",
					error = stencil_i18n::Arg::display(&error),
					path_display = stencil_i18n::Arg::display(&(path.display())),
				),
				Err(why) => tr!(
					"stage.record.not_saved",
					error = stencil_i18n::Arg::display(&error),
					why = stencil_i18n::Arg::display(&why),
				),
			};
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&tr!("stage.record.couldn_t_upload_the_clip"),
				&sub,
			);
		},
	}
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;

	#[test]
	fn the_clock_reads_minutes_and_seconds_then_hours() {
		assert_eq!(clock(Duration::from_millis(999)), "0:00");
		assert_eq!(clock(Duration::from_secs(75)), "1:15");
		assert_eq!(clock(Duration::from_secs(3_725)), "1:02:05");
	}

	#[test]
	fn the_service_answer_gives_the_link_or_its_error() {
		let created = br#"{"id":"AbCdEf12","url":"https://live.omp.sh/c/AbCdEf12"}"#;
		assert_eq!(answer(201, created), Ok(String::from("https://live.omp.sh/c/AbCdEf12")));
		assert_eq!(
			answer(413, br#"{"error":"clip too large"}"#),
			Err(String::from("clip too large"))
		);
		assert_eq!(answer(503, b"busy"), Err(String::from("The clip service answered 503")));
		assert!(answer(201, br#"{"url":"javascript:alert(1)"}"#).is_err(), "only web links");
	}
}

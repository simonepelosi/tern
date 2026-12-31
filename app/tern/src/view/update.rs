//! Updates in the window: the [`Updater`] ([`crate::update`]) checks and
//! downloads in the background; the window says so only when there is
//! something to do.
//!
//! A desktop window starts the updater once it can be woken
//! ([`start`], with the account's tokens from [`super::account::access`]);
//! headless runs, the web client and iOS never do, except when a scenario
//! puts a status in place (`update …`, [`Script`]). [`poll`] applies what
//! the updater reports. The first time a build is ready (or another
//! window installed one) an "Update ready" toast offers Restart; from then
//! on a "Restart to update" pill sits in the chrome of every layout
//! (hidden behind the sign-in card; it arrives once with a settling color field
//! and its label resolving, [`arrive`]), the palette offers "Restart to update"
//! and the macOS app menu's "Check for Updates…" reads "Restart to Update".
//! Automatic checks and downloads say nothing; one the user asked for
//! ([`check`]) answers with a toast once it settles.
//!
//! [`restart`] installs the ready build, starts it and quits (the session
//! daemon keeps every program, so the new window reattaches to them);
//! with "Update automatically" on quitting installs it too (`window`), off
//! it stays ready for Restart. Neither waits on the UI thread: renaming the
//! installation and starting the new Tern can take seconds (Windows scans a
//! new executable before it runs), so a worker does them and the process
//! exits once it is done ([`stencil_platform::before_exit`]). Preferences ›
//! General › Updates
//! ([`section`]) shows this build, where the update stands, the Check or
//! Restart button and "Update automatically".
//!
//! Once an update installed, the build it replaced is kept: the Updates row
//! and the palette offer "Go back to <version>" ([`go_back`]), which
//! reinstalls it, skips the build it leaves until a newer one ships, and
//! starts Tern again as Restart to Update does.

use std::{convert::Infallible, fmt, str::FromStr};

use serde_json::{Value, json};
use stencil_harness::{CommandError, Settle};
use stencil_kit::{
	Meter, ToastLevel,
	prefs::{Prefs, PrefsModel, actions, section as prefs_section, switch, switch_with_note},
};
use stencil_ui::{Document, NodeId, RetainedComponent, Sheet, Tag, TimerId, sheet, ui};
use stencil_window::grammar::{Arg, Grammar};
use tern_icons::Icon;

use super::{
	Tern, inbox,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::update::{self, Back, Relaunch, Release, Status, Updater};

/// The window's side of the updater.
#[derive(Debug, Default)]
pub struct View {
	/// The updater, in a desktop window.
	updater:    Option<Updater>,
	/// What it last reported (or a scenario put in place).
	status:     Option<Status>,
	/// The release a restart would bring as of the last settled status:
	/// it stays ready on disk while the updater checks or downloads a
	/// newer one ([`pending`]).
	ready:      Option<Release>,
	/// The user asked (Check for Updates): the next settled status
	/// answers with a toast.
	asked:      bool,
	/// The release the "Update ready" toast announced.
	announced:  Option<String>,
	/// Restart Tern or Restart to Update (which installed the build): the
	/// quit starts Tern again ([`quitting`]).
	relaunch:   Option<Relaunch>,
	/// Automatic checks as the updater was last told.
	auto:       bool,
	/// The way back to the build the installed one replaced (or a
	/// scenario's).
	back:       Back,
	/// Restart to Update's install under way on a worker: what it answers
	/// ([`restart`], [`poll`]).
	installing: Option<flume::Receiver<Result<Option<Release>, String>>>,
	/// Startup held back the daemon and saved sessions.
	recovering: bool,
}

/// How long a chrome pill's arrival runs (ms): its color field settles
/// and its label resolves (`.arrive` in `update.css`, `cloud.css`). A
/// timer rather than `animationend`: the label's reveal is a text effect,
/// not a CSS animation, and the pill the layout hides runs no animation to
/// end.
const ARRIVE_MS: f64 = 1600.0;

const UPDATE: Sheet = sheet!("../../styles/update.css", effects);

pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.stage.root();
	app.subscribe(owner, &[Capability::Update], poll);
	reactive::install::<View>(&mut app.ui, owner, ());
	mount_pills::<RestartPill>(app);
}

/// Update chrome and preferences inputs provided on the document root.
#[derive(Clone, PartialEq)]
pub(super) struct UpdateState {
	pub show:       bool,
	pub restart:    bool,
	pub title:      String,
	pub busy:       bool,
	pub label:      String,
	pub tone:       &'static str,
	pub icon:       Icon,
	pub words:      String,
	pub progress:   Option<f64>,
	/// The Go back button's label, while there is a way back.
	pub back:       Option<String>,
	pub recovering: bool,
}

/// Snapshot of the update UI inputs for retained components.
pub(super) fn snapshot(app: &Tern) -> UpdateState {
	let ready = pending(app);
	let show = ready.is_some() && !super::account::is_shown(app);
	let restart = ready.is_some();
	let title = ready.map_or_default(|release| {
		stencil_i18n::tr!(
			"core.update_view.tern_l_is_ready_restart_to_update",
			l = stencil_i18n::Arg::display(&release.label())
		)
	});
	let (busy, label) = if restart {
		(
			app.desktop.update.installing.is_some(),
			stencil_i18n::tr!("core.update_view.restart_to_update").into_owned(),
		)
	} else {
		match app.desktop.update.status {
			Some(Status::Downloading { .. }) => {
				(true, stencil_i18n::tr!("core.update_view.downloading").into_owned())
			},
			Some(Status::Preparing { .. }) => {
				(true, stencil_i18n::tr!("core.update_view.preparing").into_owned())
			},
			Some(Status::Checking) => {
				(true, stencil_i18n::tr!("core.update_view.checking").into_owned())
			},
			_ => (false, stencil_i18n::tr!("core.update_view.check_for_updates").into_owned()),
		}
	};
	let (tone, icon, words) = describe(app);
	let progress = match &app.desktop.update.status {
		Some(
			Status::Downloading { received: done, total, .. } | Status::Preparing { done, total, .. },
		) if *total > 0 => {
			#[expect(clippy::cast_precision_loss, reason = "a progress fraction")]
			let fraction = *done as f64 / *total as f64;
			Some(fraction)
		},
		_ => None,
	};
	let back = back_label(app);
	let recovering = app.desktop.update.recovering;
	UpdateState { show, restart, title, busy, label, tone, icon, words, progress, back, recovering }
}

/// Mounts a button twice: in the tab bar before the inbox bell, and in the
/// sidebar above the tab filter. CSS shows one of the two. In the sidebar,
/// later mounts go on top, so Send to cloud appears above Restart to update
/// without moving it. Each button owns its lifetime and timer.
pub(super) fn mount_pills<V>(app: &mut Tern)
where
	V: for<'a> RetainedComponent<Props<'a> = ()>,
{
	let bar = inbox::badge_button(app).and_then(|bell| Some((app.ui.parent(bell)?, Some(bell))));
	let foot = super::vtabs::foot(app);
	let sidebar = (foot, app.ui.children(foot).first().copied());
	for (parent, before) in bar.into_iter().chain([sidebar]) {
		let ui = &mut app.ui;
		let pill = ui.create(Tag::Button);
		ui.insert_before(parent, pill, before);
		ui.set_attr(pill, "hidden", true);
		ui.mount_component::<V>(pill, ());
	}
}

/// Starts the updater in a desktop window (the account worker runs:
/// [`super::account::attach`]); elsewhere nothing.
pub fn start(app: &mut Tern, wake: stencil_thread::Wake) {
	if app.desktop.update.recovering || app.desktop.update.updater.is_some() {
		return;
	}
	let Some(access) = super::account::access(app) else {
		return;
	};
	let auto = app.session.settings.auto_update;
	match Updater::start(access, auto, wake) {
		Ok(updater) => {
			app.desktop.update.updater = Some(updater);
			app.desktop.update.auto = auto;
			app.bar.set_bar(super::window::menu_bar(app));
			app.render();
		},
		Err(e) => tracing::warn!(error = %e, "cannot start updater"),
	}
}

/// Whether the window's updater keeps asking for a build whose patch its
/// last check found pending ([`Updater::following`]): what the window that
/// takes over from this one resumes ([`resume`]).
#[cfg(desktop)]
pub(super) fn following(app: &Tern) -> bool {
	app.desktop
		.update
		.updater
		.as_ref()
		.is_some_and(Updater::following)
}

/// Has the updater this window started go on with what the window before
/// it left under way ([`following`]).
#[cfg(desktop)]
pub(super) fn resume(app: &Tern) {
	if let Some(updater) = &app.desktop.update.updater {
		updater.follow();
	}
}

/// Applies what the updater reported since the last poll, and Restart to
/// Update's install once it is done.
pub fn poll(app: &mut Tern) {
	let Some(updater) = &app.desktop.update.updater else {
		return;
	};
	let (back, status) = (updater.poll_back(), updater.poll());
	if let Some(back) = back {
		app.desktop.update.back = back;
		if status.is_none() {
			app.render();
		}
	}
	if let Some(status) = status {
		apply(app, status);
	}
	installed(app);
}

/// Restart to Update's install finished: Tern starts again with the build
/// it installed, or the window stays and says why it couldn't.
fn installed(app: &mut Tern) {
	let Some(outcome) = &app.desktop.update.installing else {
		return;
	};
	let outcome = match outcome.try_recv() {
		Ok(outcome) => outcome,
		Err(flume::TryRecvError::Empty) => return,
		// The worker ended without a word: it panicked, mid-install or not.
		Err(flume::TryRecvError::Disconnected) => Err(String::new()),
	};
	app.desktop.update.installing = None;
	match outcome {
		Ok(_) => {
			app.desktop.update.relaunch = Some(Relaunch::Update);
			app.quit = true;
		},
		Err(message) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&stencil_i18n::tr!("core.update_view.couldn_t_install_the_update"),
			&message,
		),
	}
	app.render();
}

/// Takes `status` in: announces a release the first time it is pending,
/// answers a check the user asked for once it settles, and shows it.
fn apply(app: &mut Tern, status: Status) {
	let menu = (applies(app), pending(app).is_some());
	let settled =
		!matches!(status, Status::Checking | Status::Downloading { .. } | Status::Preparing { .. });
	if settled {
		app.desktop.update.ready = status.pending().cloned();
	}
	app.desktop.update.status = Some(status);
	let fresh = app
		.desktop
		.update
		.status
		.as_ref()
		.and_then(Status::pending)
		.filter(|release| {
			app.desktop.update.asked
				|| app.desktop.update.announced.as_deref() != Some(release.id.as_str())
		});
	if let Some(release) = fresh.cloned() {
		app.desktop.update.asked = false;
		announce(app, &release);
	} else if settled && std::mem::take(&mut app.desktop.update.asked) {
		answer(app);
	}
	if menu != (applies(app), pending(app).is_some()) {
		app.bar.set_bar(super::window::menu_bar(app));
	}
	app.render();
}

/// The "Update ready" toast, with Restart.
fn announce(app: &mut Tern, release: &Release) {
	app.desktop.update.announced = Some(release.id.clone());
	stencil_kit::toast_action(
		&mut app.ui,
		ToastLevel::Info,
		&stencil_i18n::tr!("core.update_view.update_ready"),
		&if app.session.settings.auto_update {
			stencil_i18n::tr!(
				"core.update_view.tern_value1_installs_when_you_quit",
				value1 = stencil_i18n::Arg::display(&(release.label()))
			)
		} else {
			stencil_i18n::tr!(
				"core.update_view.restart_to_install_tern_value1",
				value1 = stencil_i18n::Arg::display(&(release.label()))
			)
		},
		&stencil_i18n::tr!("core.update_view.restart"),
		"",
		|doc| crate::view::defer(doc, restart),
	);
}

/// Answers Check for Updates with where the update stands.
fn answer(app: &mut Tern) {
	let (level, text, sub) = match app.desktop.update.status.clone() {
		None => (
			ToastLevel::Info,
			stencil_i18n::tr!("core.update_view.tern_can_t_check_for_updates"),
			stencil_i18n::tr!("core.update_view.updates_are_off_in_this_window").into_owned(),
		),
		Some(Status::Idle { .. }) => match &app.desktop.update.back.skipped {
			Some(skipped) => (
				ToastLevel::Info,
				stencil_i18n::tr!("core.update_view.no_newer_build_yet"),
				skipping(skipped),
			),
			None => (
				ToastLevel::Info,
				stencil_i18n::tr!("core.update_view.tern_is_up_to_date"),
				crate::this_build(),
			),
		},
		Some(Status::Waiting) => (
			ToastLevel::Info,
			stencil_i18n::tr!("core.update_view.an_update_is_on_its_way"),
			stencil_i18n::tr!("core.update_view.tern_downloads_it_in_a_few_minutes").into_owned(),
		),
		Some(Status::Failed(message)) => (
			ToastLevel::Error,
			stencil_i18n::tr!("core.update_view.couldn_t_check_for_updates"),
			message,
		),
		Some(Status::Unsupported(message)) => {
			(ToastLevel::Info, stencil_i18n::tr!("core.update_view.updates_aren_t_available"), message)
		},
		Some(Status::Ready(release) | Status::Installed(release)) => {
			announce(app, &release);
			return;
		},
		Some(Status::Checking | Status::Downloading { .. } | Status::Preparing { .. }) => return,
	};
	stencil_kit::toast_level(&mut app.ui, level, &text, &sub);
}

/// Check for Updates: asks the updater now and answers once it settles;
/// a build already pending, or none that could be, answers at once.
pub fn check(app: &mut Tern) {
	tracing::info!("update check requested");
	let busy = matches!(
		app.desktop.update.status,
		Some(Status::Checking | Status::Downloading { .. } | Status::Preparing { .. })
	);
	let settled = matches!(
		app.desktop.update.status,
		Some(Status::Unsupported(_) | Status::Ready(_) | Status::Installed(_))
	);
	if !settled && let Some(updater) = &app.desktop.update.updater {
		updater.check();
		app.desktop.update.asked = true;
	} else if busy && app.desktop.update.updater.is_none() {
		// A scenario's status: the next one it puts in place answers.
		app.desktop.update.asked = true;
	} else {
		answer(app);
	}
}

/// Restart to Update: installs the ready build, starts it and quits.
pub fn restart(app: &mut Tern) {
	let _span = tracing::debug_span!("update_restart").entered();
	if app.desktop.update.updater.is_none() {
		// A scenario's status: nothing on disk to install.
		stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Info,
			&stencil_i18n::tr!("core.update_view.tern_can_t_restart_to_update"),
			&stencil_i18n::tr!("core.update_view.updates_are_off_in_this_window"),
		);
		return;
	}
	if app.desktop.update.installing.is_some() {
		// The install under way restarts once it is done.
		return;
	}
	let (done, outcome) = flume::bounded(1);
	let wake = app.service_wake(Capability::Update);
	let spawned = stencil_thread::Builder::new("tern-update-install", stencil_thread::Qos::User)
		.spawn(move || {
			if done.send(update::install()).is_ok() {
				wake.wake();
			}
		});
	match spawned {
		Ok(worker) => {
			// A quit meanwhile exits only once the swap is done or rolled
			// back, never with the installation half replaced.
			stencil_platform::before_exit(move || {
				let _ = worker.join();
			});
			app.desktop.update.installing = Some(outcome);
		},
		Err(error) => {
			tracing::error!(%error, "cannot start the update install");
			stencil_kit::toast_level(
				&mut app.ui,
				ToastLevel::Error,
				&stencil_i18n::tr!("core.update_view.couldn_t_install_the_update"),
				&error.to_string(),
			);
		},
	}
	app.render();
}

/// Go back to the build the installed one replaced: reinstalls it, starts
/// it and quits, as Restart to Update does. The build it leaves stays
/// skipped until a newer one ships ([`update::go_back`]).
pub fn go_back(app: &mut Tern) {
	let _span = tracing::debug_span!("update_go_back").entered();
	let result = if !app.desktop.update.recovering && app.desktop.update.updater.is_none() {
		// A scenario's way back: nothing on disk to install.
		Err(stencil_i18n::tr!("core.update_view.updates_are_off_in_this_window").into_owned())
	} else {
		update::go_back()
	};
	match result {
		Ok(release) => {
			tracing::info!(release = %release.label(), "going back to the previous build");
			app.desktop.update.back = Back::default();
			app.desktop.update.relaunch = Some(Relaunch::Update);
			app.quit = true;
			app.render();
		},
		Err(message) => stencil_kit::toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&stencil_i18n::tr!("core.update_view.couldn_t_go_back"),
			&message,
		),
	}
}

/// The build Go back would install: offered while an update keeps the one
/// it replaced, and nothing is checked or downloaded meanwhile (a build
/// made ready under it would install over the way back).
pub fn way_back(app: &Tern) -> Option<&Release> {
	if matches!(
		app.desktop.update.status,
		Some(Status::Checking | Status::Downloading { .. } | Status::Preparing { .. })
	) {
		return None;
	}
	app.desktop.update.back.previous.as_ref()
}

fn back_label(app: &Tern) -> Option<String> {
	way_back(app).map(|release| {
		stencil_i18n::tr!(
			"core.update_view.go_back_to_value1",
			value1 = stencil_i18n::Arg::display(&release.version)
		)
	})
}

/// Explains why no sessions are open and offers the same rollback as Settings.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(super) fn recovery(app: &mut Tern) {
	use stencil_window::system::{DialogResult, MessageBox, MessageKind};

	app.desktop.update.recovering = true;
	app.desktop.update.back = update::saved_back();
	let back = back_label(app);
	let buttons = [
		Some(stencil_i18n::tr!("core.update_view.stay_in_recovery_mode").into_owned()),
		Some(stencil_i18n::tr!("core.update_view.restore_sessions").into_owned()),
		back,
	]
	.into_iter()
	.flatten()
	.collect();
	super::ask::message_box_then(
		app,
		MessageBox {
			kind: MessageKind::Warning,
			title: None,
			message: stencil_i18n::tr!("core.update_view.tern_started_in_recovery_mode").into_owned(),
			detail: Some(
				stencil_i18n::tr!("core.update_view.your_sessions_were_kept_but_not_reopened")
					.into_owned(),
			),
			buttons,
			default: 0,
			cancel: Some(0),
			checkbox: None,
		},
		|app, result| match result {
			DialogResult::Message { button: 1, .. } => restore_sessions(app),
			DialogResult::Message { button: 2, .. } => go_back(app),
			_ => {},
		},
	);
	app.render();
}

pub(super) const fn recovering(app: &Tern) -> bool {
	app.desktop.update.recovering
}

fn restore_sessions(app: &mut Tern) {
	#[cfg(any(target_os = "macos", target_os = "linux", windows))]
	if std::mem::take(&mut app.desktop.update.recovering) {
		app.session
			.restore_windows(update::restored_windows().unwrap_or_default());
		app.session.resume_daemon();
		start(app, app.service_wake(Capability::Update));
		app.render();
	}
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	let _ = app;
}

/// What the status line says of the build a Go back left.
fn skipping(skipped: &Release) -> String {
	stencil_i18n::tr!(
		"core.update_view.skipping_value1_which_you_went_back_from",
		value1 = stencil_i18n::Arg::display(&skipped.label())
	)
}

/// Restart Tern: quits this window (unsaved text journaled, programs left
/// running in the session daemon) and starts Tern again, which reattaches
/// to them.
pub fn relaunch(app: &mut Tern) {
	app.desktop.update.relaunch = Some(Relaunch::Restart);
	app.quit = true;
	app.render();
}

/// Handles updates and relaunch when the window quits.
///
/// Its unsaved text is journaled; a build downloaded meanwhile installs when
/// Update automatically is on (off, it stays ready:
/// only Restart to Update installs it, [`restart`] before it quits), and
/// after Restart Tern or Restart to Update Tern starts again (only now, so
/// it finds everything this window kept). A worker does both while the
/// windows close, and the process exits once it is done.
pub fn quitting(app: &Tern) {
	let finish = Finish {
		auto:     !app.desktop.update.recovering && app.session.settings.auto_update,
		relaunch: app.desktop.update.relaunch.map(|why| {
			if app.desktop.update.recovering {
				// This window has no saved key of its own to pass on.
				return (why, update::restored_windows().unwrap_or_default(), update::Place::current());
			}
			// The windows the new Tern shows: every window of this process
			// still open as it quits, or this one alone when none could be
			// woken.
			let mut windows = super::windows::open_keys();
			if windows.is_empty() {
				windows.push(app.session.window_key().to_owned());
			}
			(why, windows, update::Place::current())
		}),
	};
	let job = finish.clone();
	match stencil_thread::Builder::new("tern-update-quit", stencil_thread::Qos::User)
		.spawn(move || job.run())
	{
		Ok(worker) => stencil_platform::before_exit(move || {
			let _ = worker.join();
		}),
		Err(error) => {
			tracing::warn!(%error, "cannot start the quit's update worker; finishing on the way out");
			stencil_platform::before_exit(move || finish.run());
		},
	}
}

/// What the last window's quit leaves to do ([`quitting`]).
#[derive(Clone, Debug)]
struct Finish {
	/// Update automatically: the ready build installs.
	auto:     bool,
	/// Restart Tern or Restart to Update: why, the windows the new Tern
	/// shows, and where.
	relaunch: Option<(Relaunch, Vec<String>, update::Place)>,
}

impl Finish {
	/// Installs, then starts Tern again: the new Tern is the build installed.
	fn run(self) {
		if let Err(message) = update::install_on_quit(self.auto) {
			tracing::error!(error = %message, "cannot install update");
		}
		if let Some((why, windows, place)) = self.relaunch
			&& let Err(message) = update::relaunch(why, &windows, &place)
		{
			tracing::error!(error = %message, "cannot relaunch application");
		}
	}
}

/// Whether the window's quit starts Tern again (Restart Tern, Restart to
/// Update, `tern restart`).
pub const fn relaunches(app: &Tern) -> bool {
	app.desktop.update.relaunch.is_some()
}

/// Whether the window updates: a running updater, or a scenario's status.
pub const fn applies(app: &Tern) -> bool {
	app.desktop.update.updater.is_some() || app.desktop.update.status.is_some()
}

/// Whether another window installed a newer build than this one runs.
pub const fn behind(app: &Tern) -> bool {
	matches!(app.desktop.update.status, Some(Status::Installed(_)))
}

/// The release a restart would install, if one is ready.
///
/// The release a restart would bring, when there is one. A check or a
/// download under way leaves the one already ready in place (installing it
/// still works), so the pills and the menu bar keep it rather than leave
/// and come back with every check (hourly, every two minutes while a newer
/// build waits for its patch), shifting the tab bar each time.
pub fn pending(app: &Tern) -> Option<&Release> {
	match &app.desktop.update.status {
		Some(Status::Checking | Status::Downloading { .. } | Status::Preparing { .. }) => {
			app.desktop.update.ready.as_ref()
		},
		status => status.as_ref().and_then(Status::pending),
	}
}

impl Reaction for View {
	type Props = ();

	const PHASE: Phase = Phase::Effects;

	fn react(app: &mut Tern, _: NodeId, (): &(), _: Change) {
		let auto = app.session.settings.auto_update;
		if app.desktop.update.auto != auto
			&& let Some(updater) = &app.desktop.update.updater
		{
			updater.set_auto(auto);
			app.desktop.update.auto = auto;
		}
		super::managed::follow(app);
		let show = pending(app).is_some() && !super::account::is_shown(app);
		app.ui.toggle_class(app.ui.root(), "tn-update", show);
	}
}

struct RestartPill;

impl RetainedComponent for RestartPill {
	type Action = Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-update", &UPDATE));

	fn mount(_doc: &mut Document, pill: NodeId, (): ()) -> (NodeId, ()) {
		(pill, ())
	}

	fn patch(_doc: &mut Document, _pill: NodeId, _state: &mut (), (): ()) {}

	fn render(doc: &mut Document, pill: NodeId, _state: &mut ()) {
		let Some(state) = doc.use_context::<UpdateState>(pill).cloned() else {
			return;
		};
		arrive(doc, pill, state.show);
		if !state.show && !doc.children(pill).is_empty() {
			return;
		}
		ui!(patch doc, pill =>
			<button class="tn-up" title={state.title} aria-label={stencil_i18n::tr!("core.update_view.restart_to_update")}
				on:click={|doc, _| crate::view::defer(doc, restart)}>
				<span class="tn-up-fx" aria-hidden="true"/>
				<i:download/><span class="lbl">{stencil_i18n::tr!("core.update_view.restart_to_update")}</span>
			</button>
		);
	}
}

/// The timer belongs to the pill, including when a layout hides it during
/// the arrival. A quick hide and re-show gets a fresh animation.
pub(super) fn arrive(ui: &mut Document, pill: NodeId, show: bool) {
	struct Arrival(TimerId);

	if show == ui.attr(pill, "hidden").is_none() {
		return;
	}
	if let Some(end) = ui.take_state::<Arrival>(pill) {
		ui.cancel_timer_for(pill, end.0);
	}
	ui.toggle_class(pill, "arrive", show);
	if show {
		ui.remove_attr(pill, "hidden");
		let end = ui.after_for(pill, ARRIVE_MS, move |doc| {
			doc.remove_class(pill, "arrive");
			doc.take_state::<Arrival>(pill);
		});
		ui.set_state(pill, Arrival(end));
	} else {
		ui.set_attr(pill, "hidden", true);
	}
}

/// Where the update stands, for the status line (and the Version widget's
/// card): a tone class, an icon and the words.
pub fn describe(app: &Tern) -> (&'static str, Icon, String) {
	if recovering(app) {
		return (
			"warn",
			Icon::Warn,
			stencil_i18n::tr!("core.update_view.saved_sessions_weren_t_reopened").into_owned(),
		);
	}
	match &app.desktop.update.status {
		None if app.desktop.update.updater.is_none() => {
			("", Icon::Info, stencil_i18n::tr!("core.update_view.off_in_headless_runs").into_owned())
		},
		Some(Status::Idle { .. }) if let Some(skipped) = &app.desktop.update.back.skipped => {
			("", Icon::Undo, skipping(skipped))
		},
		None | Some(Status::Idle { checked: 0 }) => {
			("", Icon::Clock, stencil_i18n::tr!("core.update_view.not_checked_yet").into_owned())
		},
		Some(Status::Idle { checked }) => (
			"ok",
			Icon::Check,
			stencil_i18n::tr!(
				"core.update_view.up_to_date_checked_value1",
				value1 = stencil_i18n::Arg::display(
					&(stencil_time::ago(
						i64::try_from(crate::account::now().saturating_sub(*checked)).unwrap_or(i64::MAX),
						0,
						stencil_time::Format::PROSE,
					))
				)
			),
		),
		Some(Status::Checking) => {
			("", Icon::Fetch, stencil_i18n::tr!("core.update_view.checking_for_updates").into_owned())
		},
		Some(Status::Waiting) => (
			"",
			Icon::Clock,
			stencil_i18n::tr!("core.update_view.an_update_is_on_its_way_downloading_in_a")
				.into_owned(),
		),
		Some(Status::Downloading { release, received, total }) => {
			let words = if let Some(percent) = received.saturating_mul(100).checked_div(*total) {
				stencil_i18n::tr!(
					"core.update_view.downloading_value1_value2",
					value1 = stencil_i18n::Arg::display(&(release.label())),
					value2 = stencil_i18n::Arg::display(&(percent.min(100)))
				)
			} else {
				stencil_i18n::tr!(
					"core.update_view.downloading_value1",
					value1 = stencil_i18n::Arg::display(&(release.label()))
				)
			};
			("", Icon::Download, words)
		},
		Some(Status::Preparing { release, done, total }) => {
			let words = if let Some(percent) = done.saturating_mul(100).checked_div(*total) {
				stencil_i18n::tr!(
					"core.update_view.preparing_value1_value2",
					value1 = stencil_i18n::Arg::display(&(release.label())),
					value2 = stencil_i18n::Arg::display(&(percent.min(100)))
				)
			} else {
				stencil_i18n::tr!(
					"core.update_view.preparing_value1",
					value1 = stencil_i18n::Arg::display(&(release.label()))
				)
			};
			("", Icon::Download, words)
		},
		Some(Status::Ready(release) | Status::Installed(release)) => (
			"ok",
			Icon::Download,
			stencil_i18n::tr!(
				"core.update_view.value1_is_ready_restart_to_update",
				value1 = stencil_i18n::Arg::display(&(release.label()))
			),
		),
		Some(Status::Failed(message)) => ("warn", Icon::Warn, message.clone()),
		Some(Status::Unsupported(message)) => ("", Icon::Info, message.clone()),
	}
}

/// Preferences › General › Updates: the status line, this build with the
/// Check or Restart button, Update automatically, the same for the tools
/// Tern manages, and What's new after an update.
pub fn section<M: PrefsModel<Settings = crate::settings::Settings>>(
	doc: &mut Document,
	prefs: Prefs,
	model: &mut M,
) {
	let sec = prefs_section(doc, prefs, &stencil_i18n::tr!("core.update_view.updates"));
	status_line(doc, sec, None);
	let ctl = actions(
		doc,
		prefs,
		sec,
		&stencil_i18n::tr!(
			"core.update_view.tern_value1",
			value1 = stencil_i18n::Arg::display(&(crate::this_build()))
		),
		&stencil_i18n::tr!("core.update_view.new_builds_come_from_build_stencil_so_restart_to"),
	);
	doc.mount_component::<UpdateControl>(ctl, ());
	switch_with_note(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("core.update_view.update_automatically"),
		&stencil_i18n::tr!("core.update_view.check_hourly"),
		Some(|on| {
			if on {
				stencil_i18n::tr!("core.update_view.install_on_quit")
			} else {
				stencil_i18n::tr!("core.update_view.manual_update")
			}
		}),
		|s| s.auto_update,
		|s, v| s.auto_update = v,
	);
	switch_with_note(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("core.update_view.update_tools_automatically"),
		&stencil_i18n::tr!("core.update_view.keep_tools_updated"),
		Some(|on| {
			if on {
				stencil_i18n::tr!("core.update_view.install_tools")
			} else {
				stencil_i18n::tr!("core.update_view.manual_tools")
			}
		}),
		|s| s.update_tools,
		|s, v| s.update_tools = v,
	);
	switch(
		doc,
		prefs,
		model,
		sec,
		&stencil_i18n::tr!("core.update_view.show_whats_new_after_updating"),
		&stencil_i18n::tr!("core.update_view.whats_new_hint"),
		|s| s.whats_new,
		|s, v| s.whats_new = v,
	);
}

/// The Updates section's button: Restart to Update while a build is
/// pending, else Check for Updates.
fn press(app: &mut Tern) {
	if pending(app).is_some() {
		restart(app);
	} else {
		check(app);
	}
}

/// Updates and the managed tools share the same preference status line.
pub(super) fn status_line(
	doc: &mut Document,
	section: NodeId,
	tool: Option<&'static crate::managed::Tool>,
) {
	let line = doc.create(Tag::Div);
	doc.append(section, line);
	doc.mount_component::<StatusLine>(line, tool);
}

struct StatusLine;

impl RetainedComponent for StatusLine {
	type Action = Infallible;
	type Props<'a> = Option<&'static crate::managed::Tool>;
	type State = Option<&'static crate::managed::Tool>;

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-update", &UPDATE));

	fn mount(_doc: &mut Document, line: NodeId, tool: Self::Props<'_>) -> (NodeId, Self::State) {
		(line, tool)
	}

	fn patch(_doc: &mut Document, _line: NodeId, state: &mut Self::State, tool: Self::Props<'_>) {
		*state = tool;
	}

	fn render(doc: &mut Document, line: NodeId, tool: &mut Self::State) {
		let (tone, icon, words, progress) = match *tool {
			Some(tool) => {
				let Some(state) = doc.use_context::<super::managed::ManagedState>(line) else {
					return;
				};
				let Some(entry) = state.for_tool(tool) else {
					return;
				};
				(entry.tone, entry.icon, entry.words.clone(), None)
			},
			None => {
				let Some(state) = doc.use_context::<UpdateState>(line) else {
					return;
				};
				(state.tone, state.icon, state.words.clone(), state.progress)
			},
		};
		ui!(patch doc, line =>
			<div class="pf-status tn-up-line" class:ok={tone == "ok"} class:warn={tone == "warn"}>
				<Icon props={icon}/><span class="tn-up-say">{words}</span>
				if let Some(value) = progress {
					<Meter props={Meter::new(&stencil_i18n::tr!("core.update_view.download"), value)}/>
				}
			</div>
		);
	}
}

struct UpdateControl;

impl RetainedComponent for UpdateControl {
	type Action = Infallible;
	type Props<'a> = ();
	type State = ();

	const SHEET: Option<(&'static str, &'static Sheet)> = Some(("tn-update", &UPDATE));

	fn mount(_doc: &mut Document, ctl: NodeId, (): ()) -> (NodeId, ()) {
		(ctl, ())
	}

	fn patch(_doc: &mut Document, _ctl: NodeId, _state: &mut (), (): ()) {}

	fn render(doc: &mut Document, ctl: NodeId, _state: &mut ()) {
		let Some(state) = doc.use_context::<UpdateState>(ctl).cloned() else {
			return;
		};
		ui!(retain doc, ctl =>
			<button class="btn sm" hidden={!state.recovering}
				on:click={|doc, _| crate::view::defer(doc, restore_sessions)}>
				{stencil_i18n::tr!("core.update_view.restore_sessions")}
			</button>
		);
		// Always in place (hidden while there is no way back), so the
		// buttons keep their order.
		let hidden = state.back.is_none();
		let back = state.back.unwrap_or_default();
		ui!(retain doc, ctl =>
			<button class="btn sm quiet" hidden={hidden}
				on:click={|doc, _| crate::view::defer(doc, go_back)}>
				<i:undo/>{back}
			</button>
		);
		ui!(retain doc, ctl =>
			<button class="btn sm" class:busy={state.busy} class:tint={state.restart}
				disabled={state.busy} hidden={state.recovering}
				on:click={|doc, _| crate::view::defer(doc, press)}>
				<Icon props={if state.restart { Icon::Download } else { Icon::Fetch }}/>{state.label}
			</button>
		);
	}
}

/// The update for `state`.
pub fn state(app: &Tern) -> Value {
	let v = &app.desktop.update;
	let (name, release, received, total, message) = match &v.status {
		None if v.updater.is_none() => ("off", None, None, None, None),
		None => ("idle", None, None, None, None),
		Some(Status::Idle { .. }) => ("idle", None, None, None, None),
		Some(Status::Checking) => ("checking", None, None, None, None),
		Some(Status::Waiting) => ("waiting", None, None, None, None),
		Some(Status::Downloading { release, received, total }) => {
			("downloading", Some(release), Some(*received), Some(*total), None)
		},
		Some(Status::Preparing { release, done, total }) => {
			("preparing", Some(release), Some(*done), Some(*total), None)
		},
		Some(Status::Ready(release)) => ("ready", Some(release), None, None, None),
		Some(Status::Installed(release)) => ("installed", Some(release), None, None, None),
		Some(Status::Failed(message)) => ("failed", None, None, None, Some(message)),
		Some(Status::Unsupported(message)) => ("unsupported", None, None, None, Some(message)),
	};
	json!({
		"status": name,
		"release": release.map(Release::label),
		"received": received,
		"total": total,
		"message": message,
		"asked": v.asked,
		"announced": v.announced,
		"recovering": v.recovering,
		"previous": way_back(app).map(Release::label),
		"skipped": v.back.skipped.as_ref().map(Release::label),
	})
}

/// The `update` world command: puts a status in place as if the updater
/// reported it (with a fixed release), without the network.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Shows the auto update up to date, checked just now.
	#[op("update idle")]
	Idle,
	/// Shows the auto update checking.
	#[op("update checking")]
	Checking,
	/// Shows the auto update downloading, this far along.
	#[op("update downloading {percent}")]
	Downloading(Percent),
	/// Shows the downloaded update being made ready, this far along.
	#[op("update preparing {percent}")]
	Preparing(Percent),
	/// Shows a newer build waiting for its patch from the build service.
	#[op("update waiting")]
	Waiting,
	/// Shows the auto update downloaded; the toast announces it.
	#[op("update ready")]
	Ready,
	/// Shows the auto update installed by another window.
	#[op("update installed")]
	Installed,
	/// Shows the auto update failed with the message.
	#[op("update failed {message}")]
	Failed(String),
	/// Shows the auto update unsupported, saying why.
	#[op("update unsupported {message}")]
	Unsupported(String),
	/// Shows an earlier build kept to go back to, up to date otherwise.
	#[op("update back")]
	Back,
	/// Shows the build a Go back left skipped, up to date otherwise.
	#[op("update skipped")]
	Skipped,
}

/// How far a scripted download is: a whole percent, 0 to 100.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Percent(u8);

impl FromStr for Percent {
	type Err = &'static str;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		s.parse::<u8>()
			.ok()
			.filter(|&p| p <= 100)
			.map(Self)
			.ok_or("a percent is 0 to 100")
	}
}

impl fmt::Display for Percent {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0)
	}
}

impl Arg for Percent {}

/// The fake release scenarios update to, and its size (bytes).
fn sample() -> (Release, u64) {
	let release = Release {
		id:         String::from("20260930-120000-abcdef0"),
		version:    String::from("0.2.0"),
		commit:     String::from("abcdef0123456789"),
		created_at: String::from("2026-09-30T12:00:00Z"),
	};
	(release, 48_000_000)
}

impl Script {
	/// Puts the status in place and settles.
	///
	/// # Errors
	/// None: every status applies.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let (release, size) = sample();
		let status = match self {
			Self::Idle => Status::Idle { checked: crate::account::now() },
			Self::Checking => Status::Checking,
			Self::Downloading(Percent(percent)) => {
				Status::Downloading { release, received: size / 100 * u64::from(*percent), total: size }
			},
			Self::Preparing(Percent(percent)) => {
				Status::Preparing { release, done: size / 100 * u64::from(*percent), total: size }
			},
			Self::Waiting => Status::Waiting,
			Self::Ready => Status::Ready(release),
			Self::Installed => Status::Installed(release),
			Self::Failed(message) => Status::Failed(message.clone()),
			Self::Unsupported(message) => Status::Unsupported(message.clone()),
			Self::Back => {
				let previous = Release {
					id:         String::from("20260915-120000-0fedcba"),
					version:    String::from("0.1.9"),
					commit:     String::from("0fedcba987654321"),
					created_at: String::from("2026-09-15T12:00:00Z"),
				};
				app.desktop.update.back = Back { previous: Some(previous), skipped: None };
				Status::Idle { checked: crate::account::now() }
			},
			Self::Skipped => {
				app.desktop.update.back = Back { previous: None, skipped: Some(release) };
				Status::Idle { checked: crate::account::now() }
			},
		};
		apply(app, status);
		Ok(Settle::After(450.0))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{session::Session, settings::Settings};

	/// A ready build stays pending, its pill in place, while the updater
	/// checks or downloads a newer one, and goes once a check settles with
	/// none.
	#[test]
	fn a_check_keeps_the_ready_build_pending() {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (release, size) = sample();
		apply(&mut app, Status::Ready(release.clone()));
		assert_eq!(pending(&app), Some(&release));
		apply(&mut app, Status::Checking);
		assert_eq!(pending(&app), Some(&release), "checking");
		apply(&mut app, Status::Downloading {
			release:  release.clone(),
			received: 0,
			total:    size,
		});
		assert_eq!(pending(&app), Some(&release), "downloading a newer build");
		apply(&mut app, Status::Preparing { release: release.clone(), done: 0, total: size });
		assert_eq!(pending(&app), Some(&release), "preparing a newer build");
		apply(&mut app, Status::Idle { checked: 0 });
		assert_eq!(pending(&app), None, "settled with none");
		apply(&mut app, Status::Checking);
		assert_eq!(pending(&app), None, "nothing was ready");
	}

	/// Go back is offered only while no check or download runs: a build made
	/// ready under it would install over the way back on quit.
	#[test]
	fn going_back_waits_for_a_check_to_settle() {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (release, size) = sample();
		app.desktop.update.back = Back { previous: Some(release.clone()), skipped: None };
		apply(&mut app, Status::Idle { checked: 1 });
		assert_eq!(way_back(&app), Some(&release));
		apply(&mut app, Status::Checking);
		assert_eq!(way_back(&app), None, "checking");
		apply(&mut app, Status::Downloading {
			release:  release.clone(),
			received: 0,
			total:    size,
		});
		assert_eq!(way_back(&app), None, "downloading");
		apply(&mut app, Status::Failed(String::from("offline")));
		assert_eq!(way_back(&app), Some(&release), "settled");
	}

	/// Restart to Update installs on a worker and quits only once that
	/// install succeeded: one that failed, or a worker that died, leaves the
	/// window open, saying so, and ready for another try.
	#[test]
	fn restart_to_update_quits_once_its_install_succeeded() {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (done, outcome) = flume::bounded(1);
		app.desktop.update.installing = Some(outcome);
		installed(&mut app);
		assert!(!app.quit && app.desktop.update.installing.is_some(), "still installing");
		done
			.send(Err(String::from("Access is denied. (os error 5)")))
			.unwrap();
		installed(&mut app);
		assert!(!app.quit && app.desktop.update.relaunch.is_none(), "the failed install stays");
		assert!(app.desktop.update.installing.is_none(), "Restart to Update can try again");

		let (done, outcome) = flume::bounded::<Result<Option<Release>, String>>(1);
		app.desktop.update.installing = Some(outcome);
		drop(done);
		installed(&mut app);
		assert!(!app.quit && app.desktop.update.installing.is_none(), "the worker died");

		let (done, outcome) = flume::bounded(1);
		app.desktop.update.installing = Some(outcome);
		done.send(Ok(Some(sample().0))).unwrap();
		installed(&mut app);
		assert!(app.quit);
		assert_eq!(app.desktop.update.relaunch, Some(Relaunch::Update));
	}
}

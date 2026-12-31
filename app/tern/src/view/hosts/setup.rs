//! Setting a machine up over SSH from Add remote host ([`super`]): a host
//! picked from `~/.ssh/config`, or one a plain connect could not reach or
//! log in to, is set up by [`Setup`] (`tern remote setup`) on its worker
//! thread while the dialog shows its five steps — Log in, Check the host,
//! Install Tern, Start the service, Connect — each pending, active (with
//! the engine's latest note under it), done or failed. Once done the host
//! is added already pinned (no trust prompt) under the name the user
//! typed, and the dialog follows it to Connected like any other. A
//! failure offers Retry and, when ssh wanted a password or a confirmation
//! the window cannot give, Open in terminal: a tab on this machine running
//! `tern remote setup` where ssh can ask.

use stencil_i18n::tr;
use stencil_kit::Kbd;
use stencil_ui::{NodeId, ui};
use tern_icons::Icon;

use super::{
	DialogAction, Tern, address, cancel_dialog, drop_pending, show_error, sync_dialog, verifying,
};
use crate::{
	daemon::remote::{self, HostSpec, Setup, SetupDone, SetupEvent, SetupOptions, SetupStep},
	session::hosts::HostState,
};

/// The steps in order, with what the dialog calls them.
fn steps() -> [(SetupStep, std::borrow::Cow<'static, str>); 5] {
	[
		(SetupStep::Login, tr!("blocks.hosts.log_in")),
		(SetupStep::Inspect, tr!("blocks.hosts.check_the_host")),
		(SetupStep::Install, tr!("blocks.hosts.install_tern")),
		(SetupStep::Service, tr!("blocks.hosts.start_the_service")),
		(SetupStep::Route, tr!("blocks.hosts.connect")),
	]
}

/// What the setup step shows.
struct View {
	/// What ssh was given (`spark`, `me@box`).
	destination: String,
	/// The step running, or the one that failed.
	step:        SetupStep,
	/// The engine's latest note on it.
	note:        String,
	/// Why it failed, and whether ssh needs a terminal to ask in.
	failed:      Option<(String, bool)>,
	/// Set up and added: the window is connecting to it.
	done:        bool,
}

/// A setup the dialog follows.
pub(super) struct Run {
	/// The engine (`None`: staged by a scenario, which feeds its events).
	setup: Option<Setup>,
	/// What it shows.
	view:  View,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
	Back,
	Terminal,
	Retry,
}

impl Action {
	pub(super) fn run(self, app: &mut Tern) {
		match self {
			Self::Back => back(app),
			Self::Terminal => open_terminal(app),
			Self::Retry => retry(app),
		}
	}
}

/// Whether a setup shows in the dialog.
pub(super) const fn showing(app: &Tern) -> bool {
	app.hosts.dialog.setup.is_some()
}

/// What ssh is given for Tern address `address`: its user and host, without
/// Tern's UDP port (ssh has its own, from `~/.ssh/config`).
fn destination(address: &str) -> String {
	match address.parse::<HostSpec>() {
		Ok(spec) => match spec.user {
			Some(user) => format!("{user}@{}", spec.host),
			None => spec.host,
		},
		Err(_) => address.to_owned(),
	}
}

/// Whether setting up the host typed as `typed` sets up the one `old` names:
/// the same address, and the same user unless `old` leaves it to the host.
fn names(old: &HostSpec, typed: &HostSpec) -> bool {
	old.host == typed.host
		&& old.port == typed.port
		&& (old.user.is_none() || old.user == typed.user)
}

/// Set up: sets up the host typed in the dialog over SSH. A host the
/// dialog waited on that failed leaves the window first: setting up adds it
/// again, pinned, and once that connects it replaces the one saved before.
/// Another machine the window had before the dialog stays in it.
pub(super) fn start_typed(app: &mut Tern) {
	app.hosts.dialog.error = None;
	let typed = address(app);
	if typed.is_empty() {
		show_error(app, &tr!("blocks.hosts.type_a_host_name_or_pick_one_below"));
		return;
	}
	let spec = typed.parse().ok();
	let same = |old: &HostSpec| spec.as_ref().is_some_and(|typed| names(old, typed));
	let d = &mut app.hosts.dialog;
	let failed = d
		.pending
		.and_then(|host| app.session.resolve_host(host))
		.and_then(|host| app.session.host_spec(host.id));
	if !d.ours && !failed.as_ref().is_some_and(same) {
		d.pending = None;
	}
	// An earlier setup's own host may be the one that failed now: the host
	// that setup was to replace comes first.
	d.replaces = [d.replaces.take(), failed].into_iter().flatten().find(same);
	drop_pending(app);
	start(app, &destination(&typed));
}

/// Starts setting `destination` up and shows its steps.
fn start(app: &mut Tern, destination: &str) {
	cancel(app);
	let wake = app.service_wake(crate::view::services::Capability::Hosts);
	let started = crate::daemon::remote::known_hosts_path()
		.ok_or_else(|| tr!("blocks.hosts.tern_has_no_config_directory_to_pin_the_host").into_owned())
		.and_then(|known_hosts| {
			let options = SetupOptions { interactive: false, known_hosts };
			Setup::start(destination, options, wake).map_err(|e| e.to_string())
		});
	let (setup, failed) = match started {
		Ok(setup) => (Some(setup), None),
		Err(error) => {
			tracing::warn!(error = %error, "cannot start host setup");
			(None, Some((error, false)))
		},
	};
	app.hosts.dialog.setup = Some(Run {
		setup,
		view: View {
			destination: destination.to_owned(),
			step: SetupStep::Login,
			note: String::new(),
			failed,
			done: false,
		},
	});
	app.render();
}

/// Shows a setup of `destination` with no engine behind it (automation:
/// scenarios feed its events with [`apply`]).
pub(super) fn stage(app: &mut Tern, destination: &str) {
	cancel(app);
	app.hosts.dialog.setup = Some(Run {
		setup: None,
		view:  View {
			destination: destination.to_owned(),
			step:        SetupStep::Login,
			note:        String::new(),
			failed:      None,
			done:        false,
		},
	});
	sync_dialog(app);
}

/// Takes the running setup's news (called on wakes).
pub(super) fn poll(app: &mut Tern) {
	let events = app
		.hosts
		.dialog
		.setup
		.as_ref()
		.and_then(|r| r.setup.as_ref())
		.map_or_default(Setup::poll);
	if !events.is_empty() {
		apply(app, events);
	}
}

/// Applies setup `events` in order: steps and notes move the list on, a
/// failure stops it, and once done the host is added and connected.
pub(super) fn apply(app: &mut Tern, events: Vec<SetupEvent>) {
	for event in events {
		let Some(run) = app.hosts.dialog.setup.as_mut() else {
			return;
		};
		let view = &mut run.view;
		match event {
			SetupEvent::Step(step) => {
				view.step = step;
				view.note.clear();
			},
			SetupEvent::Note(note) => view.note = note,
			SetupEvent::Failed { step, error, needs_terminal } => {
				view.step = step;
				view.failed = Some((error, needs_terminal));
				run.setup = None;
			},
			SetupEvent::Done(SetupDone { spec, name }) => {
				run.setup = None;
				view.step = SetupStep::Route;
				view.note =
					tr!("blocks.hosts.connecting_to_name", name = stencil_i18n::Arg::display(&name));
				let saved = remote::hosts().iter().any(|h| h.spec == spec);
				let replaces = app.hosts.dialog.replaces.clone();
				let shown = app.session.hosts().len();
				match app.session.add_set_up_host(&spec, &name, replaces) {
					Ok(id) => {
						view.done = true;
						let host = app.session.host(id).expect("just added").instance();
						app.hosts.dialog.pending = Some(host);
						app.hosts.dialog.ours = !saved || app.session.hosts().len() > shown;
						app.hosts.dialog.added = (!saved).then_some(host);
					},
					Err(error) => view.failed = Some((error, false)),
				}
			},
		}
	}
	app.render();
}

/// Kills the running setup, if any; the dialog stops following it.
pub(super) fn cancel(app: &mut Tern) {
	if let Some(run) = app.hosts.dialog.setup.take()
		&& let Some(setup) = run.setup
	{
		setup.cancel();
	}
}

/// Cancel (Esc) on the setup step: a running setup stops and the dialog
/// goes back to the address; a host already set up keeps connecting in
/// the background and the dialog closes. Esc on the key to verify refuses
/// the host, as that step's Cancel does.
pub(super) fn back(app: &mut Tern) {
	if verifying(app) {
		cancel_dialog(app);
		return;
	}
	let done = app
		.hosts
		.dialog
		.setup
		.as_ref()
		.is_some_and(|r| r.view.done && r.view.failed.is_none());
	if done {
		// The dialog can no longer drop the new host, so its saved entry stays:
		// the one it stands in for need not wait for it to connect.
		if let Some(host) = app
			.hosts
			.dialog
			.pending
			.take()
			.and_then(|h| app.session.resolve_host(h))
		{
			app.session.forget_replaced(host.id);
		}
		cancel_dialog(app);
		return;
	}
	cancel(app);
	app.render();
	let host = app.hosts.dialog.host;
	app.ui.focus(host);
}

/// Retry: sets the same destination up again, or connects again to the
/// host it already set up.
pub(super) fn retry(app: &mut Tern) {
	let Some(run) = app.hosts.dialog.setup.as_mut() else {
		return;
	};
	if run.view.done
		&& let Some(host) = app
			.hosts
			.dialog
			.pending
			.and_then(|h| app.session.resolve_host(h))
	{
		run.view.failed = None;
		run.view.note = tr!("blocks.hosts.connecting").into_owned();
		app.session.retry_host(host.id);
		app.render();
		return;
	}
	let destination = run.view.destination.clone();
	start(app, &destination);
}

/// Open in terminal: a new tab on this machine runs `tern remote setup`
/// for the destination, where ssh can ask for a password; the dialog
/// closes.
fn open_terminal(app: &mut Tern) {
	let Some(destination) = app
		.hosts
		.dialog
		.setup
		.as_ref()
		.map(|r| r.view.destination.clone())
	else {
		return;
	};
	let exe = crate::exe().unwrap_or("tern").to_owned();
	let mut words = vec![exe, String::from("remote"), String::from("setup")];
	if let Some(old) = &app.hosts.dialog.replaces {
		words.extend([String::from("--replaces"), old.to_string()]);
	}
	words.push(destination);
	cancel_dialog(app);
	app.session.open_here(&words);
	app.render();
	super::super::stage::focus_grid(app);
}

/// The key ↵ presses on the setup step: Open in terminal or Retry once it
/// failed; nothing while it runs.
pub(super) fn enter(app: &mut Tern) {
	let failed = app
		.hosts
		.dialog
		.setup
		.as_ref()
		.and_then(|r| r.view.failed.as_ref().map(|(_, terminal)| *terminal));
	match failed {
		Some(true) => open_terminal(app),
		Some(false) => retry(app),
		None => {},
	}
}

/// Follows the host a finished setup added (its connection failing shows
/// as the Connect step failing) and shows the steps; `hidden`: another
/// step of the dialog shows instead.
pub(super) fn sync(app: &mut Tern, hidden: bool) {
	let d = &mut app.hosts.dialog;
	if let Some(run) = d.setup.as_mut()
		&& run.view.done
	{
		match d
			.pending
			.and_then(|host| app.session.resolve_host(host))
			.map(|h| &h.link.state)
		{
			Some(HostState::Failed(error)) if run.view.failed.is_none() => {
				run.view.failed = Some((error.clone(), false));
			},
			Some(HostState::Connecting) => run.view.failed = None,
			_ => {},
		}
	}
	let view = d.setup.as_ref().filter(|_| !hidden).map(|run| &run.view);
	let ui = &mut app.ui;
	let foot = d.sheet.as_ref().map(|sheet| sheet.foot);
	let phone = foot.is_some();
	let failure = view.and_then(|v| v.failed.as_ref());
	let terminal = failure.is_some_and(|(_, needs_terminal)| *needs_terminal);
	let root = ui!(retain ui, d.card =>
		<div class="tn-hd-step" hidden={view.is_none()}>
			if let Some(view) = view {
				<div class="tn-hd-head">
					<span class="tn-hd-ic" aria-hidden="true"><i:terminal/></span>
					<div>
						<div class="tn-hd-t">{
							if failure.is_some() {
								tr!("blocks.hosts.could_not_set_up_host", host = &view.destination)
							} else {
								tr!("blocks.hosts.setting_up_host", host = &view.destination)
							}
						}</div>
						<div class="tn-hd-s">{tr!("blocks.hosts.tern_logs_in_with_ssh_installs_itself_there_for")}</div>
					</div>
				</div>
				<ol class="tn-hd-steps" aria-label={tr!("blocks.hosts.setup_steps")}>
					for (step, label, status, note) in progress(view), key = step as u8 {
						<li class={format!("tn-hd-stp {status}")}
							aria-label={tr!("blocks.hosts.label_said", label = &label, said = &step_label(status))}
							aria-current={if status == "act" { "step" } else { "false" }}>
							<span class="mk" aria-hidden="true"><i:check class="ok"/><i:x class="no"/></span>
							<div class="tx">
								<span class="lb">{label}</span>
								<span class="nt" hidden={note.is_empty()}>{note}</span>
							</div>
						</li>
					}
				</ol>
				if let Some((error, _)) = failure {
					<div class="tn-hd-err" role="alert">{error}</div>
				}
				if phone && terminal {
					<div class="tn-hs-note tn-hd-how">{format!(
						"Open in terminal runs tern remote setup {} in a new tab on {}, where ssh can ask you.",
						view.destination, crate::session::hosts::THIS_MACHINE
					)}</div>
				}
			}
		</div>
	);
	let mut back = NodeId::default();
	let mut open = NodeId::default();
	let mut retry = NodeId::default();
	let parent = foot.unwrap_or(root);
	let actions = ui!(retain ui, parent =>
		<div class={if phone { "tn-hs-foot" } else { "tn-hd-foot" }} hidden={view.is_none()}>
			if view.is_some() {
				if phone {
					<button ref={&mut back} class="tn-hs-pill tp-press" hidden={failure.is_some()}
						on:click={DialogAction::Setup(Action::Back)}>{tr!("blocks.hosts.back")}</button>
					<button ref={&mut open} class="tn-hs-pill tp-press" hidden={!terminal}
						on:click={DialogAction::Setup(Action::Terminal)}><i:terminal/>{tr!("blocks.hosts.open_in_terminal")}</button>
					<button ref={&mut retry} class="ps-primary tp-press" hidden={failure.is_none()}
						on:click={DialogAction::Setup(Action::Retry)}><i:refresh/>{tr!("blocks.hosts.retry")}</button>
				} else {
					<span class="grow"/>
					<button ref={&mut back} class="btn sm quiet"
						on:click={DialogAction::Setup(Action::Back)}>{tr!("blocks.hosts.cancel")}<Kbd key="esc"/></button>
					<button ref={&mut open} class="btn sm" hidden={!terminal}
						title={tr!("blocks.hosts.run_tern_remote_setup_in_a_new_tab_where")}
						on:click={DialogAction::Setup(Action::Terminal)}>{tr!("blocks.hosts.open_in_terminal")}<Kbd key="↵"/></button>
					<button ref={&mut retry} class="btn sm tn-hd-retry" class:quiet={terminal} hidden={failure.is_none()}
						on:click={DialogAction::Setup(Action::Retry)}>{tr!("blocks.hosts.retry")}<Kbd key="↵"/></button>
				}
			}
		</div>
	);
	// Focus only when a step first takes over or the failure action changes.
	// A progress note must never steal the keyboard or repeat a haptic.
	let focus = view.map(|_| match failure {
		Some(_) if terminal => Action::Terminal,
		Some(_) => Action::Retry,
		None => Action::Back,
	});
	let changed = ui.memo::<Run, _>(actions, focus, |ui, _| match focus {
		Some(Action::Back) => ui.focus(back),
		Some(Action::Terminal) => ui.focus(open),
		Some(Action::Retry) => ui.focus(retry),
		None => {},
	});
	if changed && phone && failure.is_some() {
		crate::view::touch::haptic(app, crate::view::touch::Haptic::Error);
	}
}

/// The setup engine reports just the active step and its latest note.
fn progress(
	view: &View,
) -> impl Iterator<Item = (SetupStep, std::borrow::Cow<'static, str>, &'static str, &str)> {
	let steps = steps();
	let at = steps
		.iter()
		.position(|(step, _)| *step == view.step)
		.expect("setup step");
	steps
		.into_iter()
		.enumerate()
		.map(move |(i, (step, label))| {
			let status = match i.cmp(&at) {
				std::cmp::Ordering::Less => "done",
				std::cmp::Ordering::Equal if view.failed.is_some() => "fail",
				std::cmp::Ordering::Equal => "act",
				std::cmp::Ordering::Greater => "pend",
			};
			let note = if status == "act" {
				view.note.as_str()
			} else {
				""
			};
			(step, label, status, note)
		})
}

fn step_label(status: &str) -> std::borrow::Cow<'static, str> {
	match status {
		"done" => tr!("blocks.hosts.done"),
		"fail" => tr!("blocks.hosts.failed"),
		"act" => tr!("blocks.hosts.in_progress"),
		_ => tr!("blocks.hosts.to_do"),
	}
}

/// The setup's state for automation.
pub(super) fn state(app: &Tern) -> serde_json::Value {
	let Some(run) = &app.hosts.dialog.setup else {
		return serde_json::Value::Null;
	};
	let v = &run.view;
	serde_json::json!({
		"destination": v.destination,
		"step": format!("{:?}", v.step),
		"note": v.note,
		"failed": v.failed.as_ref().map(|(e, _)| e),
		"needs_terminal": v.failed.as_ref().is_some_and(|(_, t)| *t),
		"done": v.done,
	})
}

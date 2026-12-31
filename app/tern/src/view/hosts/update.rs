//! Updating a remote host from the window.
//!
//! Settings › Hosts shows Update on a connected host whose Tern is older than
//! this one, or on every host a development build could update
//! ([`Host::upgrade`](crate::session::hosts::Host::upgrade)), and so does the
//! palette's Update remote host… ([`super::Pick::Update`]).
//!
//! A service updates over its link ([`HostUpdate`]), signed in to Stencil or
//! not: the host downloads and installs the newest build of its target (a
//! user's own service the one this machine resolved, the system service the
//! one it fetches itself) and its service starts again as it.
//! The host's row says how the download goes, a toast how it ended, and
//! once the link reconnects to the new build the button goes. A service
//! from before it updated over the link gets a tab on the host running
//! `tern remote update` (with `sudo`, which asks for the password, for the
//! system service).

use std::collections::HashMap;

use stencil_i18n::tr;
use stencil_kit::ToastLevel;

use super::Tern;
use crate::{
	daemon::remote::{HostUpdate, Service, UpdateEvent, Upgrade},
	session::hosts::{HostId, HostState},
};

/// What a host's update shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
	/// Under way: what the host is doing.
	Running(String),
	/// The host installed Tern `version`; its service is starting again as
	/// it (until its link says so, the host offers no update).
	Installed(String),
	/// Why it failed (Update tries again).
	Failed(String),
}

/// An update the window follows.
struct Run {
	/// The engine (`None`: staged by a scenario, or ended).
	engine:    Option<HostUpdate>,
	/// What it shows.
	status:    Status,
	/// The build the service reported when the update started.
	started:   Service,
	/// The version being installed, once the build index has answered.
	target:    Option<String>,
	/// Whether this update began without a request from the user.
	automatic: bool,
}

impl Run {
	/// Whether the host has reached the update's version since it began.
	fn superseded(&self, service: &Service) -> bool {
		(service.version != self.started.version || service.commit != self.started.commit)
			&& self
				.target
				.as_ref()
				.is_some_and(|version| !service.older_than(version))
	}

	fn status(&self, service: Option<&Service>) -> Option<&Status> {
		match &self.status {
			Status::Installed(version)
				if service.is_some_and(|service| !service.older_than(version)) =>
			{
				None
			},
			Status::Failed(_) if service.is_some_and(|service| self.superseded(service)) => None,
			status => Some(status),
		}
	}
}

/// The updates the window follows, by host.
#[derive(Default)]
pub struct Updates(HashMap<HostId, Run>);

/// What host `id`'s update shows, if one is under way or ended in a way
/// still worth saying (an install, until the host's link says it runs it).
pub fn status(app: &Tern, id: HostId) -> Option<Status> {
	let host = app.session.host(id)?;
	app.hosts
		.updates
		.0
		.get(&id)?
		.status(host.service().as_ref())
		.cloned()
}

/// Forget finished updates which the host's new connection supersedes.
pub fn reconcile(app: &mut Tern) {
	app.hosts.updates.0.retain(|&id, run| {
		app.session
			.host(id)
			.is_some_and(|host| run.status(host.service().as_ref()).is_some())
	});
}

/// How host `id` is updated now: it is connected, runs an older Tern (any
/// Tern, to a development build), and no update of it is under way or
/// waiting on its service to start again.
pub fn offered(app: &Tern, id: HostId) -> Option<Upgrade> {
	let host = app
		.session
		.host(id)
		.filter(|h| h.link.state == HostState::Connected)?;
	let upgrade = host.upgrade()?;
	match status(app, id) {
		Some(Status::Running(_) | Status::Installed(_)) => None,
		Some(Status::Failed(_)) | None => Some(upgrade),
	}
}

/// Whether some host is offered an update (the palette lists Update remote
/// host… then).
pub fn any(app: &Tern) -> bool {
	app.session
		.hosts()
		.iter()
		.any(|h| offered(app, h.id).is_some())
}

/// Updates host `id` unasked, as its own Update automatically setting says.
///
/// `auto_update` is each machine's own: a host without a window of its own
/// updates when a window reaches it, when it runs an older Tern whose
/// service updates over the link. Otherwise its Update button stays the
/// way (a service from before it updated over the link takes a tab there).
/// A development build, which can't tell an older Tern from a newer one,
/// updates no host unasked.
pub fn auto(app: &mut Tern, id: HostId) {
	let over_link = offered(app, id).is_some_and(|upgrade| upgrade.command().is_none());
	if crate::release().is_some() && over_link {
		start_update(app, id, true);
	}
}

/// Updates host `id` the way its service takes it: over the link, else in
/// a tab there running `tern remote update`.
pub fn start(app: &mut Tern, id: HostId) {
	start_update(app, id, false);
}

fn start_update(app: &mut Tern, id: HostId, automatic: bool) {
	let Some(host) = app.session.host(id) else {
		return;
	};
	let (Some(upgrade), Some(service), Some(spec)) =
		(offered(app, id), host.service(), app.session.host_spec(id))
	else {
		return;
	};
	if let Some(command) = upgrade.command() {
		tracing::info!(host = id, command, "remote host update opened in a tab there");
		super::super::prefs::close(app);
		app.session.open_on(id, command.to_owned());
		app.render();
		super::super::stage::focus_grid(app);
		return;
	}
	let wake = app.service_wake(crate::view::services::Capability::Hosts);
	let (engine, status) = match HostUpdate::start(spec, service.target.clone(), wake) {
		Ok(engine) => {
			(Some(engine), Status::Running(tr!("blocks.hosts.finding_the_newest_build").into_owned()))
		},
		Err(error) => {
			tracing::warn!(error = %error, "cannot start remote host update");
			(None, Status::Failed(error.to_string()))
		},
	};
	app.hosts.updates.0.insert(id, Run {
		engine,
		status,
		started: service,
		target: crate::release().map(str::to_owned),
		automatic,
	});
	app.render();
}

/// Takes the running updates' news (called on wakes).
pub fn poll(app: &mut Tern) {
	let news: Vec<(HostId, Vec<UpdateEvent>)> = app
		.hosts
		.updates
		.0
		.iter()
		.filter_map(|(&id, run)| Some((id, run.engine.as_ref()?.poll())))
		.filter(|(_, events)| !events.is_empty())
		.collect();
	for (id, events) in news {
		apply(app, id, events);
	}
}

/// Applies host `id`'s update `events` in order: the download moves its
/// row on, the end says so in a toast too.
fn apply(app: &mut Tern, id: HostId, events: Vec<UpdateEvent>) {
	let Some(host) = app.session.host(id) else {
		app.hosts.updates.0.remove(&id);
		return;
	};
	let name = host.name.clone();
	let service = host.service();
	for event in events {
		let Some(run) = app.hosts.updates.0.get_mut(&id) else {
			break;
		};
		let status = match event {
			UpdateEvent::Downloading { build, downloaded, size } => {
				run.target = build.split(' ').next().map(str::to_owned);
				Some(Status::Running(downloading(&build, downloaded, size)))
			},
			UpdateEvent::Installed(build) => {
				stencil_kit::toast(
					&mut app.ui,
					&tr!(
						"blocks.hosts.updated_name_to_tern_build",
						name = stencil_i18n::Arg::display(&name),
						build = stencil_i18n::Arg::display(&build)
					),
					&tr!("blocks.hosts.its_service_starts_again_as_the_new_build_your"),
				);
				let version = build.split(' ').next().unwrap_or_default().to_owned();
				Some(Status::Installed(version))
			},
			UpdateEvent::Current(build) => {
				stencil_kit::toast(
					&mut app.ui,
					&tr!("blocks.hosts.name_is_up_to_date", name = stencil_i18n::Arg::display(&name)),
					&tr!(
						"blocks.hosts.it_runs_tern_build_the_newest_build",
						build = stencil_i18n::Arg::display(&build)
					),
				);
				None
			},
			UpdateEvent::Busy => {
				if !run.automatic {
					stencil_kit::toast_level(
						&mut app.ui,
						ToastLevel::Info,
						&name,
						&tr!("blocks.hosts.update_already_under_way"),
					);
				}
				None
			},
			UpdateEvent::Failed(_)
				if service
					.as_ref()
					.is_some_and(|service| run.superseded(service)) =>
			{
				None
			},
			UpdateEvent::Failed(why) => {
				stencil_kit::toast_level(
					&mut app.ui,
					ToastLevel::Error,
					&tr!("blocks.hosts.could_not_update_name", name = stencil_i18n::Arg::display(&name)),
					&why,
				);
				Some(Status::Failed(why))
			},
		};
		let ended = !matches!(status, Some(Status::Running(_)));
		match status {
			Some(status) => {
				run.status = status;
				if ended {
					run.engine = None;
				}
			},
			None => {
				app.hosts.updates.0.remove(&id);
			},
		}
	}
	app.render();
}

/// The row's line while the host downloads `build`.
fn downloading(build: &str, downloaded: u64, size: u64) -> String {
	if downloaded == 0 || size == 0 {
		return tr!(
			"blocks.hosts.downloading_tern_build_there",
			build = stencil_i18n::Arg::display(&build)
		);
	}
	#[expect(clippy::cast_precision_loss, reason = "sizes in MB for people")]
	let (done, total) = (downloaded as f64 / 1e6, size as f64 / 1e6);
	tr!(
		"blocks.hosts.downloading_tern_build_there_done_of_total_mb",
		build = stencil_i18n::Arg::display(&build),
		done = format!("{done:.1}"),
		total = format!("{total:.1}")
	)
}

/// What the row says under the host's name for `status`.
pub fn describe(status: &Status) -> String {
	match status {
		Status::Running(note) => note.clone(),
		Status::Installed(version) => {
			tr!(
				"blocks.hosts.installed_tern_version_its_service_is_starting_again",
				version = stencil_i18n::Arg::display(&version)
			)
		},
		Status::Failed(why) => {
			tr!("blocks.hosts.update_failed_why", why = stencil_i18n::Arg::display(&why))
		},
	}
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::{session::Session, settings::Settings};

	fn service(version: &str) -> Service {
		Service {
			version: version.to_owned(),
			commit: format!("build-{version}"),
			updates: true,
			..Service::default()
		}
	}

	fn updating() -> (Tern, HostId) {
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		let id = app.session.stage_host("me@devbox").expect("a host");
		let started = service("1.0.1");
		app.session.set_host_service(id, started.clone());
		app.session.set_host_state(id, HostState::Connected);
		app.hosts.updates.0.insert(id, Run {
			engine: None,
			status: Status::Running(String::from("downloading")),
			started,
			target: Some(String::from("1.0.3")),
			automatic: true,
		});
		(app, id)
	}

	#[test]
	fn an_update_failure_clears_only_after_the_host_reaches_the_target() {
		let (mut app, id) = updating();
		let why = String::from("connection lost");
		apply(&mut app, id, vec![UpdateEvent::Failed(why.clone())]);
		assert_eq!(status(&app, id), Some(Status::Failed(why.clone())));
		app.session.set_host_service(id, service("1.0.2"));
		reconcile(&mut app);
		assert_eq!(status(&app, id), Some(Status::Failed(why)));
		app.session.set_host_service(id, service("1.0.3"));
		reconcile(&mut app);
		assert_eq!(status(&app, id), None);
		// Once reconciled, the error cannot reappear on a later connection.
		app.session.set_host_service(id, service("1.0.1"));
		assert_eq!(status(&app, id), None);
	}

	#[test]
	fn a_late_failure_and_another_local_windows_update_leave_no_failure_status() {
		let (mut app, id) = updating();
		app.session.set_host_service(id, service("1.0.4"));
		apply(&mut app, id, vec![UpdateEvent::Failed(String::from("connection lost"))]);
		assert_eq!(status(&app, id), None);
		let (mut app, id) = updating();
		apply(&mut app, id, vec![UpdateEvent::Busy]);
		assert_eq!(status(&app, id), None);
	}
}

//! Updating a remote host's Tern from this machine over its link: the
//! Update button in Settings › Hosts, Update remote host… in the palette
//! ([`HostUpdate`]) and `tern remote update HOST` ([`main`]).
//!
//! The host's service says what it is at every login
//! ([`Service`](super::Service)): its version, its build target, and how it
//! takes an update over the link. This machine asks the build service for
//! the newest build of the host's target (it answers anyone: no Stencil
//! account is involved) and, over a login that starts no session, sends a
//! user's own packaged service the build, its checksum and its short-lived
//! link (`update::over_link`), or has the system service, which installs as
//! root no build a client names, fetch the newest build itself
//! (`update::fetched`). The service downloads, checks and installs it,
//! reporting the download, and starts again as the new build.
//! Its windows reconnect at once, and its session daemons become the new
//! build in place, every program running on.

use std::{
	fs::{File, TryLockError},
	io,
	path::Path,
	process::ExitCode,
};

use flume::Receiver;

use super::{
	HostSpec, SavedHost,
	client::{self, Options},
	hosts,
	proto::Build,
};
use crate::update;

/// What a [`HostUpdate`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEvent {
	/// The host is downloading `build` (`0.5.2 (abcdef0)`): bytes so far
	/// and its size.
	Downloading {
		/// The build.
		build:      String,
		/// Bytes downloaded.
		downloaded: u64,
		/// Its size.
		size:       u64,
	},
	/// The host installed the build and its service starts again as it.
	Installed(String),
	/// The host runs that build, the newest, already.
	Current(String),
	/// Another window on this machine is updating the service.
	Busy,
	/// Why it failed.
	Failed(String),
}

/// An update of a host's service under way on a thread of its own,
/// reporting [`UpdateEvent`]s and waking whoever polls.
#[derive(Debug)]
pub struct HostUpdate {
	/// What the thread reports.
	events: Receiver<UpdateEvent>,
}

impl HostUpdate {
	/// Updates the service at `spec`, whose build target is `target`, to the
	/// newest build there. `wake` is called at every event.
	///
	/// # Errors
	/// The thread could not start.
	pub fn start(spec: HostSpec, target: String, wake: stencil_thread::Wake) -> io::Result<Self> {
		let (tx, events) = flume::unbounded();
		stencil_thread::Builder::new("tern-remote-update", stencil_thread::Qos::User).spawn(
			move || {
				let _span = tracing::debug_span!("remote_host_update", host = %spec.name()).entered();
				let mut emit = |event| {
					let _ = tx.send(event);
					wake.wake();
				};
				let ended = run(&spec, &target, &Options::default(), update::newest, &mut emit);
				emit(ended);
			},
		)?;
		Ok(Self { events })
	}

	/// The events reported since the last poll, in order.
	pub fn poll(&self) -> Vec<UpdateEvent> {
		let mut events = Vec::new();
		while let Ok(event) = self.events.try_recv() {
			events.push(event);
		}
		events
	}
}

/// Claims an update of this service across processes sharing a config
/// directory. Aliases pinned to the same host key share a lock. Keep the
/// file in place so that contenders always lock the same file.
fn update_lease(spec: &HostSpec, known_hosts: &Path) -> io::Result<Option<File>> {
	let authority = spec.authority();
	let host = spec
		.endpoint_id()
		.map(|id| id.fingerprint())
		.or_else(|| stencil_net::pins::KnownHosts::at(known_hosts).pinned(&authority));
	let key = host.as_deref().unwrap_or(&authority);
	let dir = known_hosts.with_file_name("remote-updates");
	stencil_os::fs::private_dirs()
		.recursive(true)
		.create(&dir)?;
	let path = dir.join(format!("{:016x}.lock", stencil_hash::stable_hash(key.as_bytes())));
	let file = stencil_os::fs::open_no_follow(
		&path,
		stencil_os::fs::private_files()
			.write(true)
			.create(true)
			.truncate(false),
	)?;
	match file.try_lock() {
		Ok(()) => Ok(Some(file)),
		Err(TryLockError::WouldBlock) => Ok(None),
		Err(TryLockError::Error(error)) => Err(error),
	}
}

/// Resolves the newest build of `target` and has the service at `spec`
/// install it, `emit`ting the download; how it ended.
fn run(
	spec: &HostSpec,
	target: &str,
	options: &Options,
	newest: impl FnOnce(&str) -> Result<update::Offer, String>,
	emit: &mut dyn FnMut(UpdateEvent),
) -> UpdateEvent {
	// Hold the lease on the worker, even if its window closes meanwhile.
	let _lease = match update_lease(spec, &options.known_hosts) {
		Ok(Some(lease)) => Some(lease),
		Ok(None) => {
			tracing::info!(host = %spec.name(), "remote host update already under way in another window");
			return UpdateEvent::Busy;
		},
		Err(error) => {
			// The host itself still serializes updates.
			tracing::warn!(host = %spec.name(), %error, "cannot claim remote update lease; continuing");
			None
		},
	};
	tracing::info!(host = %spec.name(), "remote host update started");
	let offer = match newest(target) {
		Ok(offer) => offer,
		Err(why) => return UpdateEvent::Failed(why),
	};
	let label = offer.release.label();
	emit(UpdateEvent::Downloading {
		build:      label.clone(),
		downloaded: 0,
		size:       offer.size,
	});
	let build = Build::from(&offer);
	let mut progress = |downloaded, size| {
		emit(UpdateEvent::Downloading { build: label.clone(), downloaded, size });
	};
	let outcome = client::update_service(spec, options, &build, &mut progress);
	match outcome {
		Ok(true) => {
			tracing::info!(build = %label, "remote host updated");
			UpdateEvent::Installed(label)
		},
		Ok(false) => UpdateEvent::Current(label),
		Err(why) => {
			tracing::warn!(error = %why, "remote host update failed");
			UpdateEvent::Failed(why)
		},
	}
}

/// The host `name` names: a saved host's name or address, else an address.
fn resolve(name: &str) -> Result<HostSpec, String> {
	hosts()
		.into_iter()
		.find(|SavedHost { spec, name: saved }| {
			saved.as_deref() == Some(name) || spec.to_string() == name
		})
		.map(|saved| saved.spec)
		.map_or_else(|| name.parse::<HostSpec>().map_err(|e| e.to_string()), Ok)
}

/// `tern remote update HOST`: brings remote host `HOST`'s service to the
/// newest build of its target over its link; for a service that takes no
/// update over the link, says what to run there.
pub(super) fn main(args: &[String]) -> ExitCode {
	let fail = |message: &str| {
		stencil_trace::errln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_upgrade.update",
				message = stencil_i18n::Arg::display(&message),
			)
		);
		ExitCode::FAILURE
	};
	let [host] = args else {
		stencil_trace::errln!("{}", stencil_i18n::tr!("daemon.remote_upgrade.usage_update_host"));
		return ExitCode::from(2);
	};
	let spec = match resolve(host) {
		Ok(spec) => spec,
		Err(why) => {
			stencil_trace::errln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.update_2",
					why = stencil_i18n::Arg::display(&why),
				)
			);
			return ExitCode::from(2);
		},
	};
	let options = Options::default();
	let service = match client::service_of(&spec, &options) {
		Ok(service) => service,
		Err(why) => return fail(&why),
	};
	if !(service.updates || service.fetches) {
		let run = if service.system {
			"sudo tern remote update"
		} else {
			"tern remote update"
		};
		return fail(&stencil_i18n::tr!(
			"daemon.remote_upgrade.runs_which_takes_no_update_link",
			host = stencil_i18n::Arg::display(&host),
			describe = stencil_i18n::Arg::display(&service.describe()),
			run = stencil_i18n::Arg::display(&run),
		));
	}
	let offer = match update::newest(&service.target) {
		Ok(offer) => offer,
		Err(why) => return fail(&why),
	};
	let label = offer.release.label();
	if offer.release.commit == service.commit {
		stencil_trace::outln!(
			"{}",
			stencil_i18n::tr!(
				"daemon.remote_upgrade.runs_newest_build",
				host = stencil_i18n::Arg::display(&host),
				label = stencil_i18n::Arg::display(&label),
			)
		);
		return ExitCode::SUCCESS;
	}
	#[expect(clippy::cast_precision_loss, reason = "a size in MB for people")]
	let mb = offer.size as f64 / 1e6;
	stencil_trace::outln!(
		"{}",
		stencil_i18n::tr!(
			"daemon.remote_upgrade.downloads_mb",
			host = stencil_i18n::Arg::display(&host),
			label = stencil_i18n::Arg::display(&label),
			mb = format!("{:.1}", mb),
			describe = stencil_i18n::Arg::display(&service.describe()),
		)
	);
	match client::update_service(&spec, &options, &Build::from(&offer), &mut |_, _| {}) {
		Ok(true) => {
			stencil_trace::outln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.installed_service_starts_again_windows_reconnect",
					host = stencil_i18n::Arg::display(&host),
					label = stencil_i18n::Arg::display(&label),
				)
			);
			ExitCode::SUCCESS
		},
		Ok(false) => {
			stencil_trace::outln!(
				"{}",
				stencil_i18n::tr!(
					"daemon.remote_upgrade.runs_newest_build",
					host = stencil_i18n::Arg::display(&host),
					label = stencil_i18n::Arg::display(&label),
				)
			);
			ExitCode::SUCCESS
		},
		Err(why) => fail(&why),
	}
}

#[cfg(test)]
mod tests {
	use stencil_net::pins::KnownHosts;

	use super::*;

	#[test]
	fn a_second_window_does_not_start_an_update_while_the_host_is_leased() {
		let dir = tempfile::tempdir().expect("tmp");
		let options = Options { known_hosts: dir.path().join("known_hosts"), ..Options::default() };
		let first: HostSpec = "me@devbox".parse().expect("host");
		let alias: HostSpec = "other@192.0.2.1".parse().expect("alias");
		let other: HostSpec = "me@buildbox".parse().expect("another host");
		let pins = KnownHosts::at(&options.known_hosts);
		let fingerprint = "SHA256:Vn8Rt2Lw5Kq1Xz7Mp3Hs9Bd4Fj6Gc0Ya2Ue8Ti1Ro5";
		pins.trust(&first.authority(), fingerprint).expect("pin");
		pins
			.trust(&alias.authority(), fingerprint)
			.expect("pin alias");
		let lease = update_lease(&first, &options.known_hosts)
			.expect("lock")
			.expect("first lease");
		assert_eq!(
			run(
				&alias,
				"unused",
				&options,
				|_| panic!("a second build lookup started"),
				&mut |_| panic!("a second update started")
			),
			UpdateEvent::Busy,
		);
		assert!(
			update_lease(&other, &options.known_hosts)
				.expect("lock")
				.is_some()
		);
		drop(lease);
		assert!(
			update_lease(&alias, &options.known_hosts)
				.expect("lock")
				.is_some()
		);
	}

	#[test]
	fn a_lease_io_error_does_not_prevent_a_build_lookup() {
		let dir = tempfile::tempdir().expect("tmp");
		let options = Options { known_hosts: dir.path().join("known_hosts"), ..Options::default() };
		// A regular file at the lease directory makes creating it fail even
		// when the tests run with elevated permissions.
		File::create(dir.path().join("remote-updates")).expect("block lease directory");
		let spec: HostSpec = "me@devbox".parse().expect("host");
		let failure = String::from("build index unavailable");
		assert_eq!(
			run(
				&spec,
				"test-target",
				&options,
				|target| {
					assert_eq!(target, "test-target");
					Err(failure.clone())
				},
				&mut |_| panic!("a failed build lookup emits no download")
			),
			UpdateEvent::Failed(failure),
		);
	}
}

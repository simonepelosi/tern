//! Moving a host to its new key.
//!
//! A host that ran Tern before hybrid (Ed448 + ML-DSA-44) host keys keeps
//! its legacy Ed25519 key beside the hybrid one it made on its next start,
//! and the old key vouches for the new one in the host's certificate (an
//! alias, [`stencil_net::tls::Presented::alias`]) until
//! [`stencil_net::LEGACY_UNTIL`]. A client whose pin names the old key
//! accepts the new one through it, and once logged in moves the host to the
//! new key everywhere this device keeps it ([`rekey`]): the next connection
//! dials the new endpoint id and checks the new key, and nobody is asked.

use std::{io, path::Path};

use stencil_net::{NodeId, pins::KnownHosts};

use super::spec;
use crate::settings::Settings;

/// Moves the host whose key was `old` to its new key `new`, which `old`
/// vouched for on a connection that logged in.
///
/// Every store of this device moves: `known_hosts` at `known_hosts` (each
/// authority pinned to `old` pinned to `new`, the authority that is
/// `old`'s endpoint id becoming `new`'s), the direct addresses beside it,
/// the hosts file, the windows picked on the host and the host shown last,
/// the quieted and private hosts of the settings, and the cloud machines.
/// Each store is replaced atomically and only when it named `old`; one
/// that cannot be written is logged, and the others still move. Blocks.
pub fn rekey(old: NodeId, new: NodeId, known_hosts: &Path) {
	let _span = tracing::debug_span!("remote_rekey").entered();
	tracing::info!(old = %old.short(), new = %new.short(), "remote host moved to its new key");
	let (old_id, new_id) = (old.to_string(), new.to_string());
	let pins = KnownHosts::at(known_hosts).rekey(
		&old.fingerprint(),
		&new.fingerprint(),
		Some((&old_id, &new_id)),
	);
	let failed = |store: &str, error: &io::Error| {
		tracing::warn!(store, error = %error, "cannot move the host to its new key");
	};
	if let Err(error) = pins {
		failed("known_hosts", &error);
	}
	super::addresses::rekey(&super::addresses::beside(known_hosts), old, new);
	if let Err(error) = spec::rekey_saved(old, new) {
		failed("hosts", &error);
	}
	if let Err(error) = rekey_settings_file(old, new) {
		failed("settings", &error);
	}
	#[cfg(desktop)]
	if let Err(error) = rekey_machines(old, new) {
		failed("cloud machines", &error);
	}
}

/// Moves the host of key `old` to `new` in `settings`' quieted and private
/// hosts (one listed under both stays once); whether either changed.
pub fn rekey_settings(settings: &mut Settings, old: NodeId, new: NodeId) -> bool {
	let mut moved = false;
	for list in [&mut settings.quiet_hosts, &mut settings.private_hosts] {
		let mut changed = false;
		for address in list.iter_mut() {
			if let Some(rekeyed) = spec::rekeyed_address(address, old, new) {
				*address = rekeyed;
				changed = true;
			}
		}
		if changed {
			let mut kept: Vec<String> = Vec::with_capacity(list.len());
			list.retain(|address| {
				let first = !kept.contains(address);
				if first {
					kept.push(address.clone());
				}
				first
			});
			moved = true;
		}
	}
	moved
}

/// [`rekey_settings`] on the settings saved in Tern's config directory,
/// saved again when they changed.
fn rekey_settings_file(old: NodeId, new: NodeId) -> io::Result<()> {
	let Some(dir) = crate::settings::config_dir() else {
		return Ok(());
	};
	let mut settings = Settings::load_from(&dir);
	let previous = crate::settings::Preferences::from(&settings);
	if rekey_settings(&mut settings, old, new) {
		settings.save_now(previous)?;
	}
	Ok(())
}

/// Moves the host of key `old` to `new` in the cloud machines' records.
#[cfg(desktop)]
fn rekey_machines(old: NodeId, new: NodeId) -> io::Result<()> {
	let mut store = match crate::cloud::machines::Store::load() {
		Ok(store) => store,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(error),
	};
	store
		.rename_hosts(|host| spec::rekeyed_address(host, old, new))
		.map(|_| ())
}

#[cfg(all(test, desktop))]
mod tests {
	use super::*;
	use crate::cloud::{
		machines::{Machine, ProviderId, SentTab, Store},
		tab::Layout,
	};

	/// A host that proved its new key moves to it in every store of this
	/// device: its pins (by endpoint id and by name), its direct address,
	/// the hosts file, the settings' quieted and private hosts and the
	/// cloud machines; what names other hosts stays.
	#[test]
	fn a_rekey_moves_the_host_in_every_store() {
		let dir = tempfile::tempdir().expect("tmp");
		// SAFETY: nextest runs each test in a process of its own; nothing
		// else reads the environment here.
		unsafe { std::env::set_var(crate::settings::CONFIG_DIR_ENV, dir.path()) };
		let (old, new) = (NodeId::legacy_from_seed(&[1; 32]), NodeId::from_seed(&[1; 32]));
		let other = NodeId::from_seed(&[2; 32]);
		let known_hosts = dir.path().join("known_hosts");
		let known = KnownHosts::at(&known_hosts);
		known
			.trust(&old.to_string(), &old.fingerprint())
			.expect("pin");
		known.trust("box:8376", &old.fingerprint()).expect("pin");
		known
			.trust(&other.to_string(), &other.fingerprint())
			.expect("pin");
		let addresses = super::super::addresses::beside(&known_hosts);
		let addr = std::net::SocketAddr::from(([192, 168, 1, 2], 8376));
		super::super::addresses::remember(&addresses, old, addr);
		std::fs::write(dir.path().join("hosts"), format!("me@{old}\tWork\nme@{other}\n"))
			.expect("hosts");
		let settings = Settings {
			quiet_hosts: vec![format!("me@{old}"), format!("me@{other}")],
			private_hosts: vec![format!("me@{old}")],
			..Settings::default()
		};
		settings
			.save_now(crate::settings::Preferences::from(&Settings::default()))
			.expect("settings");
		let machine = |host: String| Machine {
			provider: ProviderId::Stencil,
			sandbox: String::from("sandbox"),
			host,
			name: String::from("project"),
			checkouts: Vec::new(),
			tab: SentTab {
				name:   None,
				color:  None,
				layout: Layout::Pane(0),
				focus:  0,
				panes:  Vec::new(),
			},
		};
		Store::load()
			.expect("store")
			.upsert(machine(format!("me@{old}")))
			.expect("machine");

		rekey(old, new, &known_hosts);

		assert_eq!(known.entries(), vec![
			(new.to_string(), new.fingerprint()),
			(String::from("box:8376"), new.fingerprint()),
			(other.to_string(), other.fingerprint()),
		]);
		assert_eq!(super::super::addresses::remembered(&addresses, new), Some(addr));
		assert_eq!(super::super::addresses::remembered(&addresses, old), None);
		let hosts: Vec<(String, Option<String>)> = spec::hosts()
			.into_iter()
			.map(|h| (h.spec.to_string(), h.name))
			.collect();
		assert_eq!(hosts, vec![
			(format!("me@{new}"), Some(String::from("Work"))),
			(format!("me@{other}"), None),
		]);
		let settings = Settings::load_from(dir.path());
		assert_eq!(settings.quiet_hosts, vec![format!("me@{new}"), format!("me@{other}")]);
		assert_eq!(settings.private_hosts, vec![format!("me@{new}")]);
		let store = Store::load().expect("store");
		assert_eq!(store.host(&format!("me@{new}")).map(|m| m.sandbox.as_str()), Some("sandbox"));
	}
}

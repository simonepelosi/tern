//! What a remote host's Tern service says of itself ([`Service`], with
//! every acceptance of a login) and whether this Tern offers to update it
//! ([`Service::upgrade`]).
//!
//! A service says its version, its commit, its build target, whether it is
//! the system service, how it takes an update over the link (a packaged
//! service that may write its installation does: a user's own installs the
//! build the client resolved, the system service only the newest build it
//! fetches itself) and whether it connects to addresses for the login
//! (browser blocks' pages, `super::pages`). One from before updates over
//! the link says nothing: the link records it as [`Service::default`], no
//! version, older than every build that says.

use tern_plugins::version::older;

/// What a host's Tern service is, as it said when the link logged in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Service {
	/// The Tern version it runs (`0.5.2`); empty from a service too old to
	/// say.
	pub version: String,
	/// The commit it was built from; empty for a development build.
	pub commit:  String,
	/// Its target on the build service (`linux-x86_64`).
	pub target:  String,
	/// It is the system service (root), not a user's own.
	pub system:  bool,
	/// It installs a build the client resolved, sent over the link (a
	/// user's own service).
	pub updates: bool,
	/// It installs the newest build it fetches itself when the client asks
	/// over the link (the system service, which installs no build a client
	/// names).
	pub fetches: bool,
	/// It connects to addresses for this login, as its access policy's
	/// `forward` allows: browser blocks on the host load their pages
	/// through it (`super::pages`).
	pub forward: bool,
}

/// How a host's service is brought to the newest build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upgrade {
	/// Over the link: the service downloads the newest build of its target
	/// (the one this Tern resolved, or for the system service the one it
	/// fetches itself), swaps it in and restarts as it; windows reconnect at
	/// once and sessions carry on.
	Link,
	/// `tern remote update` in a tab on the host (`sudo` for the system
	/// service, which installs only as root): a service from before it
	/// updated over the link takes none over it.
	Command {
		/// Run it with `sudo`.
		sudo: bool,
	},
}

impl Upgrade {
	/// The command line a tab on the host runs for it (`None`: over the
	/// link).
	pub const fn command(self) -> Option<&'static str> {
		match self {
			Self::Link => None,
			Self::Command { sudo: false } => Some("tern remote update"),
			Self::Command { sudo: true } => Some("sudo tern remote update"),
		}
	}
}

impl Service {
	/// The service predates updates over the link: it said nothing.
	pub const fn silent(&self) -> bool {
		self.version.is_empty()
	}

	/// How to update it when it runs a Tern older than `ours` (this Tern's
	/// release, [`crate::release`]), else `None`. A silent service is older
	/// than any. `ours` is `None` from a development build, which can't
	/// tell an older release from a newer one: every service it could
	/// update is offered one (the update says when the host is up to date).
	/// A development build on the host is someone's choice and never
	/// offered one, nor a user's service that cannot update itself (not a
	/// package, or a folder it cannot write).
	pub fn upgrade(&self, ours: Option<&str>) -> Option<Upgrade> {
		if self.silent() {
			return Some(Upgrade::Command { sudo: false });
		}
		if self.commit.is_empty() || ours.is_some_and(|ours| !self.older_than(ours)) {
			return None;
		}
		if self.updates || self.fetches {
			Some(Upgrade::Link)
		} else if self.system {
			Some(Upgrade::Command { sudo: true })
		} else {
			None
		}
	}

	/// Whether it runs a Tern before `version` (a silent one does).
	pub fn older_than(&self, version: &str) -> bool {
		self.silent() || older(&self.version, version)
	}

	/// What it runs, for people: `Tern 0.5.0`, or `an older Tern`.
	pub fn describe(&self) -> String {
		if self.silent() {
			String::from("an older Tern")
		} else {
			format!("Tern {}", self.version)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn versions_compare_part_by_part_and_releases_follow_their_pre_releases() {
		assert!(older("0.5.1", "0.5.2"));
		assert!(older("0.4.5", "0.5.0"));
		assert!(older("0.9.9", "0.10.0"), "numerically, not as text");
		assert!(older("0.5", "0.5.1"), "missing parts are 0");
		assert!(older("0.5.2-rc.1", "0.5.2"));
		assert!(!older("0.5.2", "0.5.2"));
		assert!(!older("0.5.2+abc", "0.5.2"), "build metadata counts for nothing");
		assert!(!older("0.5.3", "0.5.2"));
		assert!(!older("0.5.2", "0.5.2-rc.1"));
		assert!(!older("nightly", "0.5.2"), "not a version");
		assert!(!older("0.5.1", ""));
	}

	#[test]
	fn only_an_older_packaged_service_is_offered_an_update_and_the_way_fits_it() {
		let user = |version: &str, updates: bool| Service {
			version: version.to_owned(),
			commit: String::from("abcdef0123"),
			target: String::from("linux-x86_64"),
			updates,
			..Service::default()
		};
		let system =
			|version: &str, fetches: bool| Service { system: true, fetches, ..user(version, false) };
		let ours = Some("0.5.2");
		// A user's own service, and the system service that fetches its
		// build itself, update over the link.
		assert_eq!(user("0.5.1", true).upgrade(ours), Some(Upgrade::Link));
		assert_eq!(system("0.5.1", true).upgrade(ours), Some(Upgrade::Link));
		// A system service from before it fetched installs only as root.
		let sudo = system("0.5.1", false).upgrade(ours);
		assert_eq!(sudo, Some(Upgrade::Command { sudo: true }));
		assert_eq!(sudo.and_then(Upgrade::command), Some("sudo tern remote update"));
		// A service that says nothing predates updates over the link.
		let silent = Service::default();
		assert!(silent.silent());
		assert_eq!(silent.upgrade(ours), Some(Upgrade::Command { sudo: false }));
		assert_eq!(silent.describe(), "an older Tern");
		// The same version or a newer one, a development build, and a user's
		// service that cannot update itself are offered nothing.
		assert_eq!(user("0.5.2", true).upgrade(ours), None);
		assert_eq!(system("0.6.0", true).upgrade(ours), None);
		let dev = Service { commit: String::new(), ..user("0.5.1", true) };
		assert_eq!(dev.upgrade(ours), None);
		assert_eq!(user("0.5.1", false).upgrade(ours), None);
		assert_eq!(user("0.5.1", true).describe(), "Tern 0.5.1");
		// A development build here can't tell older from newer: whatever
		// could be updated is offered, a newer release's included.
		assert_eq!(user("99.0.0", true).upgrade(None), Some(Upgrade::Link));
		assert_eq!(system("99.0.0", false).upgrade(None), Some(Upgrade::Command { sudo: true }));
		assert_eq!(dev.upgrade(None), None);
		assert_eq!(user("99.0.0", false).upgrade(None), None);
	}
}

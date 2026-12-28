//! The service's access policy file, `access.toml`: stencil-net's
//! [`Policy`] and two switches of Tern's own:
//!
//! ```toml
//! # Hosts without libpam may allow logins and remote updates; with the
//! # default ("required") a missing libpam refuses both.
//! pam = "optional"
//! # Where the service connects for a login's browser blocks (`super::pages`):
//! # "any" (the default), "private", "local" or "off".
//! forward = "private"
//! ```
//!
//! Any other key is an error, as in the policy proper: a typo must not
//! silently drop a restriction.

use std::{net::IpAddr, path::Path};

use serde::Deserialize;
use stencil_net::policy::Policy;

/// Whether logins need a PAM session (system mode).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Pam {
	/// No libpam, no login (the default: fail closed).
	#[default]
	Required,
	/// Hosts without libpam log users in without a session.
	Optional,
}

/// Where the service connects for a logged-in client
/// ([`super::proto::Open::Dial`]): the addresses a name resolves to are
/// checked, and only those allowed are tried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Forward {
	/// Anywhere this host reaches (the default: a login runs programs as
	/// its user, which reach as far).
	#[default]
	Any,
	/// This host and private networks: loopback, IPv4 private, shared
	/// (100.64.0.0/10) and link-local addresses, IPv6 unique local and
	/// link-local ones.
	Private,
	/// This host alone: loopback addresses.
	Local,
	/// Nowhere: browser blocks load their pages on the client's machine.
	Off,
}

impl Forward {
	/// Whether it lets the service connect to `ip`.
	pub(super) const fn allows(self, ip: IpAddr) -> bool {
		let ip = ip.to_canonical();
		match self {
			Self::Any => true,
			Self::Off => false,
			Self::Local => ip.is_loopback(),
			Self::Private => {
				ip.is_loopback()
					|| match ip {
						IpAddr::V4(v4) => {
							let [a, b, ..] = v4.octets();
							v4.is_private() || v4.is_link_local() || (a == 100 && (b & 0xc0) == 64)
						},
						IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
					}
			},
		}
	}
}

/// The top-level keys Tern adds to the policy's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Switches {
	/// Whether a login needs PAM.
	#[serde(default)]
	pub pam:     Pam,
	/// Where the service connects for a login.
	#[serde(default)]
	pub forward: Forward,
}

/// Parses a policy file's text (tests; the service [`load`]s its file).
///
/// # Errors
/// When it is not TOML of this shape (unknown keys included).
#[cfg(test)]
pub(super) fn parse(text: &str) -> Result<(Policy, Switches), String> {
	let (policy, rest) = Policy::parse(text)?;
	Ok((policy, switches(rest)?))
}

/// The policy at `path` ([`Policy::load`]: deny-all when the file does not
/// exist) and Tern's switches there.
///
/// # Errors
/// When it exists but cannot be read or parsed.
pub(super) fn load(path: &Path) -> Result<(Policy, Switches), String> {
	let (policy, rest) = Policy::load(path)?;
	let switches = switches(rest).map_err(|e| format!("{}: {e}", path.display()))?;
	Ok((policy, switches))
}

/// Tern's switches among the policy's unknown top-level keys, which must
/// hold nothing else.
fn switches(rest: toml::Table) -> Result<Switches, String> {
	rest.try_into::<Switches>().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
	use stencil_net::policy::{Method, Privilege};

	use super::*;

	/// The policy module docs' example.
	const EXAMPLE: &str = r#"
		[[allow]]
		method = "tailscale"
		identity = "alice@github"
		users = ["alice"]

		[[allow]]
		method = "ssh-key"
		identity = "*"
		users = ["*"]

		[[allow]]
		method = "ssh-key"
		identity = "SHA256:root-key"
		users = ["root"]
	"#;

	#[test]
	fn no_file_denies_everything_and_typos_are_errors() {
		let dir = tempfile::tempdir().expect("tmp");
		let (none, switches) = load(&dir.path().join("access.toml")).expect("missing is fine");
		assert!(!none.allows(Method::SshKey, "SHA256:x", "can", Privilege::User));
		assert!(none.is_empty(), "a missing file admits nobody");
		assert_eq!(switches.pam, Pam::Required, "PAM is required unless relaxed");
		let commented = format!("# {}", EXAMPLE.replace('\n', "\n# "));
		assert!(parse(&commented).expect("parses").0.is_empty(), "only comments: nobody");
		assert!(
			parse("[[allow]]\nidentity = \"*\"\nusers = []\n")
				.expect("parses")
				.0
				.is_empty(),
			"a rule naming no user admits nobody"
		);
		assert!(!parse(EXAMPLE).expect("parses").0.is_empty());
		assert!(
			parse("[[allow]]\nidentity = \"*\"\nuser = [\"can\"]\n").is_err(),
			"`user` is not `users`"
		);
		assert!(parse("[[allow]]\nmethod = \"password\"\nidentity = \"*\"\nusers = []\n").is_err());
		assert!(parse("pam = \"sometimes\"\n").is_err());
		assert!(parse("forward = \"lan\"\n").is_err(), "not a forward setting");
		assert!(parse("tailscael = true\n").is_err(), "an unknown top-level key");
		let (relaxed, switches) =
			parse("tailscale = true\npam = \"optional\"\nforward = \"local\"\n").expect("parses");
		assert!(relaxed.tailscale());
		assert_eq!(switches, Switches { pam: Pam::Optional, forward: Forward::Local });
	}

	/// Forwarding goes anywhere unless the policy narrows it: to private
	/// networks, to this host alone, or nowhere; an IPv4 address mapped
	/// into IPv6 counts as itself.
	#[test]
	fn forwarding_reaches_as_far_as_the_policy_says() {
		let ip = |s: &str| s.parse::<IpAddr>().expect("an address");
		let (_, switches) = parse("").expect("parses");
		assert_eq!(switches.forward, Forward::Any, "anywhere by default");
		let local = ["127.0.0.1", "::1", "::ffff:127.0.0.1"];
		let private = [
			"10.1.2.3",
			"172.16.0.9",
			"192.168.1.20",
			"100.100.1.1",
			"169.254.1.1",
			"fd7a::1",
			"fe80::1",
		];
		let public = ["1.1.1.1", "100.128.0.1", "172.32.0.1", "2606:4700::1111"];
		for at in local {
			let near = [Forward::Any, Forward::Private, Forward::Local];
			assert!(near.iter().all(|f| f.allows(ip(at))), "{at}");
			assert!(!Forward::Off.allows(ip(at)), "{at}");
		}
		for at in private {
			assert!(Forward::Private.allows(ip(at)) && Forward::Any.allows(ip(at)), "{at}");
			assert!(!Forward::Local.allows(ip(at)), "{at}");
		}
		for at in public {
			assert!(Forward::Any.allows(ip(at)), "{at}");
			assert!(!Forward::Private.allows(ip(at)) && !Forward::Local.allows(ip(at)), "{at}");
		}
	}
}

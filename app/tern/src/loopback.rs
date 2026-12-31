//! Loopback names and addresses: a machine's own `localhost`.
//!
//! Web links to one can open in Tern while others open in the default browser
//! ([`crate::settings::LinkTarget::Localhost`]), and a remote host's pages can
//! reach this machine's instead of the host's (`crate::daemon::remote`'s
//! `pages`).

use std::net::IpAddr;

use url::Url;

/// What to connect to for `host` when it is a loopback name or address:
/// `localhost` for `localhost` and its subdomains (every loopback address the
/// name resolves to, `::1` and `127.0.0.1`), the address itself for a loopback
/// one (IPv6 without brackets); `None` for any other host.
pub fn target(host: &str) -> Option<&str> {
	let last = host.rsplit_once('.').map_or(host, |(_, last)| last);
	if last.eq_ignore_ascii_case("localhost") {
		return Some("localhost");
	}
	host
		.parse::<IpAddr>()
		.is_ok_and(|ip| ip.to_canonical().is_loopback())
		.then_some(host)
}

/// Whether the host of address `url`, read as a browser reads it, is a
/// loopback one ([`target`]).
pub fn is_url(url: &str) -> bool {
	Url::parse(url).is_ok_and(|url| {
		url.host_str()
			.is_some_and(|host| target(host.trim_matches(['[', ']'])).is_some())
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Names that merely contain `localhost` are other hosts.
	#[test]
	fn loopback_names_and_addresses_have_a_target() {
		for (host, here) in [
			("localhost", Some("localhost")),
			("LocalHost", Some("localhost")),
			("app.localhost", Some("localhost")),
			("127.0.0.1", Some("127.0.0.1")),
			("127.3.2.1", Some("127.3.2.1")),
			("::1", Some("::1")),
			("::ffff:127.0.0.1", Some("::ffff:127.0.0.1")),
			("localhost.example.com", None),
			("mylocalhost", None),
			("10.0.0.1", None),
			("::2", None),
			("example.com", None),
		] {
			assert_eq!(target(host), here, "{host}");
		}
	}

	/// Only the host counts: not a user name, path or query that reads like
	/// a loopback one.
	#[test]
	fn addresses_are_loopback_by_their_host_alone() {
		for (url, loopback) in [
			("http://localhost:5173/", true),
			("HTTPS://LOCALHOST", true),
			("http://127.0.0.1:8080/callback?code=1", true),
			("http://[::1]:3000/a", true),
			("http://user:pass@localhost/", true),
			("http://localhost@example.com/", false),
			("https://example.com/?next=http://localhost:3000", false),
			("https://localhost.example.com/", false),
			("http://192.168.1.10:3000/", false),
			("http://[::2]/", false),
			("localhost:3000", false),
			("not an address", false),
		] {
			assert_eq!(is_url(url), loopback, "{url}");
		}
	}
}

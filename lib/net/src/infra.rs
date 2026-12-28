//! Where a node's relay is and how it is reached ([`Infra`]): the relay
//! itself, and the HTTP(S) proxy the network may require ([`ProxyMode`],
//! [`proxy_for`]).

use std::net::IpAddr;

use stencil_i18n::tr;
use url::Url;

use crate::relay::RelayTarget;

/// Where a node's relay is, and the proxy it is reached through. The
/// embedding app names its relay; [`Infra::none`] has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Infra {
	/// The relay (`None`: direct ways only).
	pub relay: Option<RelayTarget>,
	/// Which HTTP(S) proxy the relay is reached through.
	pub proxy: ProxyMode,
}

/// Which HTTP(S) proxy a node reaches its relay through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyMode {
	/// The one the environment names ([`proxy_for`]).
	Environment,
	/// This one.
	Url(Url),
	/// None: straight to the relay.
	Off,
}

impl Infra {
	/// The relay at `url`, trusted through the OS trust store and reached
	/// through the environment's proxy.
	pub fn relay(url: Url) -> Self {
		Self { relay: Some(RelayTarget::new(url)), proxy: ProxyMode::Environment }
	}

	/// No relay: direct ways only.
	pub const fn none() -> Self {
		Self { relay: None, proxy: ProxyMode::Environment }
	}
}

impl ProxyMode {
	/// The proxy to reach `target` through: none, this one, or the one the
	/// environment names ([`proxy_for`]).
	///
	/// # Errors
	/// When the environment names a proxy the relay link cannot use.
	pub fn for_target(&self, target: &Url) -> Result<Option<Url>, ProxyError> {
		match self {
			Self::Environment => proxy_for(target),
			Self::Url(proxy) => Ok(Some(proxy.clone())),
			Self::Off => Ok(None),
		}
	}
}

/// Why the proxy the environment names cannot be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProxyError {
	/// It is not an `http://` or `https://` URL (a SOCKS proxy, say).
	#[error(
		"{}",
		tr!(
			"proxy.scheme",
			var = *.var,
			proxy = .proxy,
			http = "http://",
			https = "https://",
		)
	)]
	Scheme {
		/// The variable that named it.
		var:   &'static str,
		/// The proxy, without its credentials.
		proxy: String,
	},
	/// It is no URL.
	#[error("{}", tr!("proxy.invalid", var = *.var))]
	Invalid {
		/// The variable that named it.
		var:   &'static str,
		/// Why it does not parse.
		#[source]
		error: url::ParseError,
	},
}

/// The HTTP(S) proxy the environment names for `target`.
///
/// Picked as reqwest
/// picks it: `HTTPS_PROXY` for an `https` target, `HTTP_PROXY` for `http`,
/// else `ALL_PROXY` (each also in lower case), and none when `NO_PROXY`
/// lists the target's host (`*`, a domain with its subdomains, an IP
/// address or network). A proxy without a scheme is `http://`. `Ok(None)`:
/// no proxy.
///
/// On macOS, where none of those variables is set (a launchd service, an
/// app opened from the Dock), falls back to [`system_proxy_for`].
///
/// # Errors
/// When the proxy named is not an `http` or `https` URL (the relay link
/// tunnels with `CONNECT` only).
pub fn proxy_for(target: &Url) -> Result<Option<Url>, ProxyError> {
	if let Some(proxy) = system_proxy_for(target.as_str()) {
		return Ok(Some(proxy));
	}
	proxy_in(target, |name| std::env::var(name).ok())
}

/// The manual macOS system proxy for `target`, when no proxy environment
/// overrides are set. None on other platforms or when macOS bypasses the URL.
#[must_use]
pub fn system_proxy_for(target: &str) -> Option<Url> {
	cfg_select! {
		target_os = "macos" => {
			if PROXY_NAMES
				.iter()
				.any(|name| std::env::var_os(name).is_some())
			{
				return None;
			}
			let proxy = stencil_os::net::system_http_proxy(target)?;
			Url::parse(&proxy).ok()
		},
		_ => {
			let _ = target;
			None
		},
	}
}

/// Every variable [`proxy_in`] reads.
#[cfg(target_os = "macos")]
const PROXY_NAMES: [&str; 8] = [
	"HTTPS_PROXY",
	"https_proxy",
	"HTTP_PROXY",
	"http_proxy",
	"ALL_PROXY",
	"all_proxy",
	"NO_PROXY",
	"no_proxy",
];

/// [`proxy_for`] with the environment variables `var` gives.
fn proxy_in(target: &Url, var: impl Fn(&str) -> Option<String>) -> Result<Option<Url>, ProxyError> {
	// The first of the pair that is set counts, even blank (none then).
	let first = |names: [&'static str; 2]| {
		names
			.into_iter()
			.find_map(|name| Some((name, var(name)?)))
			.filter(|(_, value)| !value.trim().is_empty())
	};
	let Some(host) = target.host_str() else {
		return Ok(None);
	};
	if first(["NO_PROXY", "no_proxy"]).is_some_and(|(_, list)| bypasses(&list, host)) {
		return Ok(None);
	}
	let specific = match target.scheme() {
		"https" => first(["HTTPS_PROXY", "https_proxy"]),
		"http" => first(["HTTP_PROXY", "http_proxy"]),
		_ => None,
	};
	let Some((var, raw)) = specific.or_else(|| first(["ALL_PROXY", "all_proxy"])) else {
		return Ok(None);
	};
	let raw = raw.trim();
	let parsed = if raw.contains("://") {
		Url::parse(raw)
	} else {
		Url::parse(&format!("http://{raw}"))
	};
	match parsed {
		Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
			Ok(Some(url))
		},
		Ok(url) => Err(ProxyError::Scheme { var, proxy: shown(&url) }),
		Err(error) => Err(ProxyError::Invalid { var, error }),
	}
}

/// Whether the `NO_PROXY` list `list` names `host` (as reqwest reads it).
fn bypasses(list: &str, host: &str) -> bool {
	let host = host.trim_start_matches('[').trim_end_matches(']');
	let ip = host.parse::<IpAddr>().ok();
	list
		.split(',')
		.map(str::trim)
		.filter(|entry| !entry.is_empty())
		.any(|entry| {
			if entry == "*" {
				return true;
			}
			if let Some(ip) = ip {
				return in_network(entry, ip);
			}
			let domain = entry.strip_prefix('.').unwrap_or(entry);
			// The domain itself, or a subdomain (`.` right before it).
			host.eq_ignore_ascii_case(domain)
				|| (host.len() > domain.len()
					&& host.as_bytes()[host.len() - domain.len() - 1] == b'.'
					&& host
						.get(host.len() - domain.len()..)
						.is_some_and(|tail| tail.eq_ignore_ascii_case(domain)))
		})
}

/// Whether `ip` is the address `entry` or in its network (`10.0.0.0/8`).
fn in_network(entry: &str, ip: IpAddr) -> bool {
	let (net, bits) = entry
		.split_once('/')
		.map_or((entry, None), |(net, bits)| (net, Some(bits)));
	let Ok(net) = net.parse::<IpAddr>() else {
		return false;
	};
	let Some(bits) = bits else {
		return net == ip;
	};
	let Ok(bits) = bits.parse::<u32>() else {
		return false;
	};
	let (net, ip, width) = match (net, ip) {
		(IpAddr::V4(net), IpAddr::V4(ip)) => {
			(u128::from(u32::from(net)), u128::from(u32::from(ip)), 32)
		},
		(IpAddr::V6(net), IpAddr::V6(ip)) => (u128::from(net), u128::from(ip), 128),
		_ => return false,
	};
	bits <= width && (net ^ ip).unbounded_shr(width - bits) == 0
}

/// `url` without its credentials, for logs and errors.
pub(crate) fn shown(url: &Url) -> String {
	let mut url = url.clone();
	let _ = url.set_username("");
	let _ = url.set_password(None);
	url.to_string()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// [`proxy_in`] for `target` with the variables `vars` set.
	fn proxy(target: &str, vars: &[(&str, &str)]) -> Result<Option<String>, ProxyError> {
		let target = Url::parse(target).expect("url");
		proxy_in(&target, |name| {
			vars
				.iter()
				.find(|(n, _)| *n == name)
				.map(|(_, v)| (*v).to_owned())
		})
		.map(|p| p.map(|u| u.to_string()))
	}

	#[test]
	fn the_relay_goes_through_the_proxy_the_environment_names_for_it() {
		let relay = "https://my.omp.sh/";
		assert_eq!(proxy(relay, &[]), Ok(None));
		// An https target takes HTTPS_PROXY, not HTTP_PROXY; ALL_PROXY else.
		assert_eq!(
			proxy(relay, &[("HTTP_PROXY", "http://plain:1"), ("HTTPS_PROXY", "http://corp:3128")]),
			Ok(Some(String::from("http://corp:3128/")))
		);
		assert_eq!(proxy(relay, &[("HTTP_PROXY", "http://plain:1")]), Ok(None));
		assert_eq!(
			proxy(relay, &[("all_proxy", "corp:8080")]),
			Ok(Some(String::from("http://corp:8080/")))
		);
		assert_eq!(
			proxy("http://127.0.0.1:9/", &[("http_proxy", "http://u:p@corp:1")]),
			Ok(Some(String::from("http://u:p@corp:1/")))
		);
		// NO_PROXY: the host, a parent domain, `*`, an address or network.
		let https = ("HTTPS_PROXY", "http://corp:3128");
		for no in ["my.omp.sh", ".omp.sh", "omp.sh", "*", "example.com, OMP.sh"] {
			assert_eq!(proxy(relay, &[https, ("NO_PROXY", no)]), Ok(None), "{no}");
		}
		for no in ["mp.sh", "other.omp.sh", "10.0.0.0/8"] {
			assert!(proxy(relay, &[https, ("no_proxy", no)]).is_ok_and(|p| p.is_some()), "{no}");
		}
		let ip = "https://10.1.2.3/";
		assert_eq!(proxy(ip, &[https, ("NO_PROXY", "10.0.0.0/8")]), Ok(None));
		assert_eq!(proxy(ip, &[https, ("NO_PROXY", "10.1.2.3")]), Ok(None));
		assert!(proxy(ip, &[https, ("NO_PROXY", "10.1.3.0/24")]).is_ok_and(|p| p.is_some()));
		// The relay link cannot use a SOCKS proxy: said, credentials left out.
		let socks =
			proxy(relay, &[("ALL_PROXY", "socks5://me:secret@corp:1080")]).expect_err("socks");
		assert_eq!(socks, ProxyError::Scheme {
			var:   "ALL_PROXY",
			proxy: String::from("socks5://corp:1080"),
		});
	}
}

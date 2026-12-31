//! The proxy web pages load through ([`BrowserProxy`]), as the settings
//! spell it.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use stencil_encoding::percent;
use stencil_webview::{WebProxy, WebProxyProtocol};
use url::{Host, Url};

/// An HTTP or SOCKS5 proxy's address
/// ([`Settings::browser_proxy`](super::Settings::browser_proxy)).
///
/// Reads `http://user:password@host:port` and the same with `socks5://`; the
/// scheme (HTTP), the credentials (percent-encoded where they hold `@`, `:`
/// or `/`) and the port (80, for SOCKS5 1080) may be left out. Writes the
/// address it read, scheme and port always there.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BrowserProxy(WebProxy);

/// Why a text is no [`BrowserProxy`]: it is no `http` or `socks5` address, or
/// one with more than a proxy's (a path, a query, a password without a user).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a proxy address (http://user:password@host:port or socks5://…)")]
pub struct NotProxy;

impl BrowserProxy {
	/// It as pages take it: of no realm, so they keep the stores they have.
	pub const fn web(&self) -> &WebProxy {
		&self.0
	}

	/// Its address without the user name and password, to show elsewhere.
	pub fn without_login(&self) -> String {
		WebProxy { user: String::new(), password: String::new(), ..self.0.clone() }.url()
	}
}

impl FromStr for BrowserProxy {
	type Err = NotProxy;

	fn from_str(text: &str) -> Result<Self, NotProxy> {
		let text = text.trim();
		let url = if text.contains("://") {
			Url::parse(text)
		} else {
			Url::parse(&format!("http://{text}"))
		}
		.map_err(|_| NotProxy)?;
		let (protocol, port) = match url.scheme() {
			"http" => (WebProxyProtocol::Http, 80),
			"socks5" => (WebProxyProtocol::Socks5, 1080),
			_ => return Err(NotProxy),
		};
		let more =
			!matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some();
		let nameless = url.username().is_empty() && url.password().is_some();
		if more || nameless {
			return Err(NotProxy);
		}
		// `Url` reads a host as one only after the web's schemes, `http` but
		// not `socks5`.
		let host = url.host_str().ok_or(NotProxy)?;
		let host = match Host::parse(host).map_err(|_| NotProxy)? {
			Host::Domain(name) => name,
			Host::Ipv4(ip) => ip.to_string(),
			Host::Ipv6(ip) => ip.to_string(),
		};
		// NUL ends the strings the engines take.
		let decode = |text: &str| {
			percent::decode_str_strict(text)
				.filter(|text| !text.contains('\0'))
				.map(|text| text.into_owned())
				.ok_or(NotProxy)
		};
		Ok(Self(WebProxy {
			realm: None,
			protocol,
			host,
			port: url.port().unwrap_or(port),
			user: decode(url.username())?,
			password: decode(url.password().unwrap_or_default())?,
		}))
	}
}

impl TryFrom<String> for BrowserProxy {
	type Error = NotProxy;

	fn try_from(text: String) -> Result<Self, NotProxy> {
		text.parse()
	}
}

impl From<BrowserProxy> for String {
	fn from(proxy: BrowserProxy) -> Self {
		proxy.0.url()
	}
}

impl fmt::Display for BrowserProxy {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0.url())
	}
}

impl fmt::Debug for BrowserProxy {
	/// Without its credentials.
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settings::Settings;

	fn read(text: &str) -> Option<String> {
		text
			.parse::<BrowserProxy>()
			.ok()
			.map(|proxy| proxy.to_string())
	}

	#[test]
	fn addresses_read_with_or_without_scheme_port_and_credentials() {
		for (typed, address) in [
			("http://127.0.0.1:7890", "http://127.0.0.1:7890"),
			(" 127.0.0.1:7890/ ", "http://127.0.0.1:7890"),
			("localhost:7890", "http://localhost:7890"),
			("HTTP://Proxy.Corp", "http://proxy.corp:80"),
			("http://[::1]:8080", "http://[::1]:8080"),
			("http://me@proxy.lan:3128", "http://me:@proxy.lan:3128"),
			("http://me:p%40ss@proxy.lan:3128", "http://me:p%40ss@proxy.lan:3128"),
			("socks5://127.0.0.1:1080", "socks5://127.0.0.1:1080"),
			("SOCKS5://Proxy.Corp/", "socks5://proxy.corp:1080"),
			("socks5://proxy.lan:80", "socks5://proxy.lan:80"),
			("socks5://me:p%40ss@[0:0::1]:1080", "socks5://me:p%40ss@[::1]:1080"),
		] {
			assert_eq!(read(typed).as_deref(), Some(address), "{typed}");
			assert_eq!(read(address).as_deref(), Some(address), "{address} reads back");
		}
		let proxy = "http://me:p%40ss@[::1]:3128"
			.parse::<BrowserProxy>()
			.expect("a proxy");
		let web = proxy.web();
		assert_eq!((web.host.as_str(), web.password.as_str()), ("::1", "p@ss"));
		assert!(!format!("{proxy:?}").contains("p@ss"), "logs leave the password out");
	}

	#[test]
	fn other_addresses_are_refused() {
		for typed in [
			"",
			"http://",
			"https://proxy.lan:443",
			"socks4://127.0.0.1:1080",
			"socks5://",
			"socks5://:1080",
			"socks5://two%20words:1080",
			"socks5://proxy.lan:1080/proxy.pac",
			"socks5://:secret@proxy.lan:1080",
			"http://proxy.lan:99999",
			"http://proxy.lan/proxy.pac",
			"http://proxy.lan:80?x",
			"http://:secret@proxy.lan:80",
			"http://a%00b:c@proxy.lan:80",
			"two words",
		] {
			assert_eq!(read(typed), None, "{typed}");
		}
	}

	#[test]
	fn an_unreadable_saved_proxy_leaves_the_other_settings() {
		let load = |proxy: &str| -> Settings {
			Settings::parse(format!(r#"{{"browser_proxy":"{proxy}","font_size":15}}"#).as_bytes())
		};
		let settings = load("http://127.0.0.1:7890");
		assert_eq!(
			settings.browser_proxy.map(String::from).as_deref(),
			Some("http://127.0.0.1:7890")
		);
		let settings = load("socks4://127.0.0.1:1080");
		assert_eq!((settings.browser_proxy, settings.font_size), (None, 15));
	}
}

//! Requests to Stencil's services, from any native target.
//!
//! The HTTP client ([`http_agent`], [`build_http_agent`]), the build
//! service's origin ([`build_url`]), this build's name there ([`target`]) and
//! what its answer to a report means for the copy kept here ([`keep`]).

use std::time::Duration;

mod tcp;

/// Environment variable naming another build service origin (a local one
/// in development).
pub const BUILD_URL_ENV: &str = "TERN_BUILD_URL";

/// The build service when [`BUILD_URL_ENV`] is unset.
pub const DEFAULT_BUILD_URL: &str = "https://build.stencil.so";

/// How long a service may take to start answering.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// The HTTP agent for Stencil: rustls with the platform's trust store,
/// connecting within 10 s, non-2xx statuses as responses, redirects not
/// followed, over TCP connections that read an answer the server reset
/// after rather than fail ([`tcp`]). `total` bounds each request, headers
/// and body (`None`: only the body, within an hour: a download).
pub(crate) fn http_agent(total: Option<Duration>) -> ureq::Agent {
	http_agent_with(total, None)
}

/// The build and account services' agent for `url`, falling back to macOS proxy
/// settings only when the process has no proxy environment overrides.
pub(crate) fn build_http_agent(url: &str, total: Option<Duration>) -> ureq::Agent {
	let proxy = stencil_net::infra::system_proxy_for(url)
		.and_then(|proxy| ureq::Proxy::new(proxy.as_str()).ok());
	http_agent_with(total, proxy)
}

/// Shares the Stencil transport, keeping ureq's environment proxy unless
/// a system proxy has been selected for this request.
fn http_agent_with(total: Option<Duration>, system_proxy: Option<ureq::Proxy>) -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(total)
		.timeout_connect(Some(Duration::from_secs(10)))
		.timeout_recv_response(Some(RESPONSE_TIMEOUT))
		.timeout_recv_body(total.is_none().then_some(Duration::from_hours(1)))
		.http_status_as_error(false)
		.max_redirects(0)
		.user_agent(format!("Tern/{}", crate::VERSION));
	let config = if let Some(proxy) = system_proxy {
		config.proxy(Some(proxy))
	} else {
		config
	};
	ureq::Agent::with_parts(config.build(), tcp::connector(), stencil_thread::ureq::Resolver)
}

/// The build service origin: [`BUILD_URL_ENV`] when set, else
/// [`DEFAULT_BUILD_URL`]; without a trailing slash.
pub fn build_url() -> String {
	std::env::var(BUILD_URL_ENV)
		.ok()
		.map(|v| v.trim().trim_end_matches('/').to_owned())
		.filter(|v| !v.is_empty())
		.unwrap_or_else(|| DEFAULT_BUILD_URL.to_owned())
}

/// This build's target on the build service (`{platform}-{arch}`).
pub const fn target() -> &'static str {
	if cfg!(target_os = "macos") {
		if cfg!(target_arch = "aarch64") {
			"macos-arm64"
		} else {
			"macos-x86_64"
		}
	} else if cfg!(target_os = "windows") {
		if cfg!(target_arch = "aarch64") {
			"windows-arm64"
		} else {
			"windows-x86_64"
		}
	} else if cfg!(target_os = "android") {
		if cfg!(target_arch = "aarch64") {
			"android-arm64"
		} else {
			"android-x86_64"
		}
	} else if cfg!(target_os = "ios") {
		"ios-arm64"
	} else if cfg!(target_env = "musl") {
		if cfg!(target_arch = "aarch64") {
			"linux-musl-arm64"
		} else {
			"linux-musl-x86_64"
		}
	} else if cfg!(target_arch = "aarch64") {
		"linux-arm64"
	} else {
		"linux-x86_64"
	}
}

/// Whether a report the build service answered `status` for (`None`: it
/// was not reached) stays for a later run: rate limits, server errors and
/// the network pass; anything else (taken, malformed, too large, unknown
/// product) won't change.
pub(crate) const fn keep(status: Option<u16>) -> bool {
	match status {
		None => true,
		Some(status) => matches!(status, 408 | 429 | 500..=599),
	}
}

/// A `0`-or-`1` environment override's verdict (`TERN_REPORTS`,
/// `TERN_CRASH_REPORTS`): `Some` for `0` or `1`.
pub(crate) fn forced(value: Option<&str>) -> Option<bool> {
	match value?.trim() {
		"0" => Some(false),
		"1" => Some(true),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn taken_or_refused_reports_go_and_unreachable_or_busy_ones_stay() {
		for status in [202, 200, 400, 404, 413] {
			assert!(!keep(Some(status)), "{status} deletes");
		}
		for status in [None, Some(429), Some(500), Some(502), Some(503), Some(408)] {
			assert!(keep(status), "{status:?} keeps");
		}
	}

	#[test]
	fn the_variable_forces_either_way_and_anything_else_defers() {
		assert_eq!(forced(Some("0")), Some(false));
		assert_eq!(forced(Some(" 1 ")), Some(true));
		assert_eq!(forced(Some("yes")), None);
		assert_eq!(forced(None), None);
	}
}

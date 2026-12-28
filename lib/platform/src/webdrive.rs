//! What the hosts driving pages share ([`WebCall`](crate::WebCall)): macOS
//! (`WKWebView`) and Linux (WPE WebKit, WebKitGTK) run the same engine, so
//! the scripts they inject and the policies they apply are written once;
//! Windows (`WebView2`) shares the eval wrapper, the allowed-host matching,
//! download names and the page's measure (content rule lists are
//! `WebKit`'s alone).
//!
//! [`WebCall::Eval`](crate::WebCall::Eval) runs [`eval_body`], an async
//! function body (`callAsyncJavaScript`,
//! `webkit_web_view_call_async_javascript_function`) taking the call's
//! arguments as the JSON text [`ARGS`]; it comes back as text tagged by its
//! first letter, which [`tagged`] reads.
#![cfg_attr(
	not(feature = "webview-drive"),
	allow(dead_code, reason = "only the page drivers use most of it")
)]

use std::path::{Path, PathBuf};

#[cfg(feature = "webview-drive")]
use crate::WebAnswer;

/// The handler scripts post messages to.
pub const MESSAGE: &str = "stencil";
/// The handler scripts name their frame with.
pub const FRAME: &str = "stencilFrame";
/// [`eval_body`]'s argument holding the call's arguments (JSON).
pub const ARGS: &str = "__stencilArgs";

/// The most pixels a [`WebCall::Capture`](crate::WebCall::Capture) image
/// may have (a 16384 px square).
pub const MAX_PIXELS: f64 = 16384.0 * 16384.0;

/// The page's document size (CSS px), as `width,height`.
pub const EXTENT: &str = "(() => { const d = document.documentElement, b = document.body; return \
                          [Math.max(d.scrollWidth, b ? b.scrollWidth : 0, innerWidth), \
                          Math.max(d.scrollHeight, b ? b.scrollHeight : 0, innerHeight)].join(); \
                          })()";

/// The async function body calling `function` (a function expression's
/// source) with the arguments [`ARGS`] holds, awaiting a returned promise.
/// It returns text tagged by its first letter: `u` undefined, `v` JSON, `n`
/// not JSON (why), `e` thrown (what, with the stack).
pub fn eval_body(function: &str) -> String {
	format!(
		"const f = (\n{function}\n);\nlet value;\ntry {{ value = await f.apply(undefined, \
		 JSON.parse({ARGS})); }}\ncatch (e) {{\n\tif (e !== null && typeof e === 'object' && \
		 'message' in e)\n\t\treturn 'e' + (e.name || 'Error') + ': ' + e.message + '\\n' + \
		 (e.stack || '');\n\treturn 'eUncaught ' + String(e);\n}}\nif (value === undefined) return \
		 'u';\nlet text;\ntry {{ text = JSON.stringify(value); }} catch (e) {{ return 'n' + \
		 String(e && e.message || e); }}\nreturn text === undefined ? 'na ' + typeof value + ' is \
		 not JSON' : 'v' + text;"
	)
}

/// The answer an [`eval_body`]'s tagged text stands for.
#[cfg(feature = "webview-drive")]
pub fn tagged(text: &str) -> Result<WebAnswer, String> {
	let (tag, rest) = text.split_at(text.chars().next().map_or_default(char::len_utf8));
	match tag {
		"u" => Ok(WebAnswer::Value(None)),
		"v" => Ok(WebAnswer::Value(Some(rest.to_owned()))),
		"n" => {
			tracing::debug!("an eval result is not JSON");
			Err(format!("eval: the result is not JSON: {rest}"))
		},
		"e" => {
			tracing::debug!("an eval threw");
			Err(rest.to_owned())
		},
		_ => {
			tracing::warn!(len = text.len(), "an eval returned an unexpected tagged result");
			Err(format!("eval: unexpected result {text:?}"))
		},
	}
}

/// A path in `dir` for a file suggested as `name` that no file has yet:
/// `name`, then `name (1)`, `name (2)`, … before its extension.
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
	let name = Path::new(name)
		.file_name()
		.map_or_else(|| String::from("download"), |n| n.to_string_lossy().into_owned());
	let path = dir.join(&name);
	if !path.exists() {
		return path;
	}
	let (stem, extension) = match name.rsplit_once('.') {
		Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
		_ => (name.as_str(), String::new()),
	};
	(1..u32::MAX)
		.map(|n| dir.join(format!("{stem} ({n}){extension}")))
		.find(|p| !p.exists())
		.unwrap_or(path)
}

/// The URL's host without credentials, port or IPv6 brackets, for TLS and logs.
#[cfg(feature = "webview-drive")]
pub fn host_of(uri: &str) -> Option<String> {
	let url = url::Url::parse(uri).ok()?;
	Some(url.host_str()?.trim_matches(['[', ']']).to_owned())
}

/// A validated host policy shared by desktop navigation and resource filters.
#[cfg(feature = "webview-drive")]
pub struct AllowedHosts(Vec<(bool, String)>);

#[cfg(feature = "webview-drive")]
impl AllowedHosts {
	/// Canonicalizes host names and IP addresses; only domain names accept `*.`.
	pub fn new(hosts: Vec<String>) -> Result<Self, String> {
		use url::Host;

		let mut entries = Vec::with_capacity(hosts.len());
		for entry in hosts {
			let (subdomains, host) = entry
				.strip_prefix("*.")
				.map_or((false, entry.as_str()), |host| (true, host));
			let host = host.trim_end_matches('.');
			let parsed = host.parse().map(Host::Ipv6).or_else(|_| Host::parse(host));
			match parsed {
				Ok(host) if !subdomains || matches!(host, Host::Domain(_)) => {
					entries.push((subdomains, host.to_string()));
				},
				_ => return Err(format!("allow: invalid host {entry:?}")),
			}
		}
		Ok(Self(entries))
	}

	/// Permits only HTTP(S) URLs without user information, to an allowed host.
	pub fn permits(&self, uri: &str) -> bool {
		let Ok(url) = url::Url::parse(uri) else {
			return false;
		};
		if !matches!(url.scheme(), "http" | "https")
			|| !url.username().is_empty()
			|| url.password().is_some()
		{
			return false;
		}
		url.host_str().is_some_and(|host| {
			let host = host.trim_end_matches('.');
			self.0.iter().any(|(subdomains, name)| {
				host == name
					|| (*subdomains && host.strip_suffix(name).is_some_and(|p| p.ends_with('.')))
			})
		})
	}

	/// Compiles the same HTTP(S) authority policy into WebKit content rule JSON.
	pub fn rules(&self) -> String {
		let mut rules = Vec::with_capacity(self.0.len() + 1);
		rules.push(serde_json::json!({"trigger": {"url-filter": ".*"}, "action": {"type": "block"}}));
		for (subdomains, host) in &self.0 {
			let escaped: String = host
				.chars()
				.flat_map(|c| {
					let special = ".*+?^$()[]{}|\\/".contains(c);
					[special.then_some('\\'), Some(c)].into_iter().flatten()
				})
				.collect();
			let prefix = if *subdomains { r"([^/:@?#\\]*\.)?" } else { "" };
			// WebKit matches the serialized URL, which always has a path for
			// HTTP(S). Requiring its slash also rules out userinfo after a port.
			let filter = format!(r"^https?://{prefix}{escaped}\.*(:[0-9]+)?/");
			rules.push(serde_json::json!({
				"trigger": {"url-filter": filter},
				"action": {"type": "ignore-previous-rules"},
			}));
		}
		serde_json::Value::Array(rules).to_string()
	}
}

/// An exclusively created, owner-only directory for an engine's temporary
/// output.
#[cfg(feature = "webview-drive")]
pub fn web_scratch() -> std::io::Result<tempfile::TempDir> {
	let mut temp = tempfile::Builder::new();
	temp.prefix("stencil-web-");
	#[cfg(unix)]
	{
		use std::{fs::Permissions, os::unix::fs::PermissionsExt};

		temp.permissions(Permissions::from_mode(0o700));
	}
	temp.tempdir()
}

/// FNV-1a of `text`: a short stable name for a rule list.
#[cfg_attr(windows, allow(dead_code, reason = "WebView2 has no content rule lists"))]
pub fn fnv(text: &str) -> u64 {
	stencil_hash::fnv1a_64(text.as_bytes())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(feature = "webview-drive")]
	#[test]
	fn navigation_and_webkit_resources_use_the_same_host_policy() {
		let hosts = AllowedHosts::new(
			["Allowed.Example.", "*.test.dev", "::1", "bücher.example", "127.0.0.1"]
				.map(String::from)
				.into(),
		)
		.unwrap();
		let rules: Vec<serde_json::Value> = serde_json::from_str(&hosts.rules()).unwrap();
		let filters: Vec<_> = rules
			.iter()
			.map(|rule| {
				let pattern = rule["trigger"]["url-filter"].as_str().unwrap();
				let action = rule["action"]["type"].as_str().unwrap();
				(
					regex::RegexBuilder::new(pattern)
						.case_insensitive(true)
						.build()
						.unwrap(),
					action,
				)
			})
			.collect();
		for (uri, allowed) in [
			("HTTPS://allowed.example?x=1", true),
			("http://allowed.example.:8443/a", true),
			("https://www.allowed.example/", false),
			("https://test.dev/", true),
			("https://a.b.test.dev/", true),
			("https://attest.dev/", false),
			("https://allowed.example.other.invalid/", false),
			("http://[0:0:0:0:0:0:0:1]:80/", true),
			("https://bücher.example/", true),
			("http://127.1/", true),
			(r"https://other.invalid\@allowed.example/a", false),
			("https://allowed.example:123@other.invalid/a", false),
			("https://other.invalid@a.test.dev/a", false),
			("https://user:pass@allowed.example/a", false),
			("https://allowed.example/a@b", true),
			("file:///tmp/local.html", false),
			("file://allowed.example/a", false),
			("data:text/html,test", false),
			("javascript:void(0)", false),
			("about:blank", false),
			("ftp://allowed.example/a", false),
		] {
			assert_eq!(hosts.permits(uri), allowed, "navigation: {uri}");
			let serialized = url::Url::parse(uri).unwrap();
			let action = filters
				.iter()
				.rfind(|(filter, _)| filter.is_match(serialized.as_str()))
				.map(|(_, action)| *action);
			let expected = if allowed {
				"ignore-previous-rules"
			} else {
				"block"
			};
			assert_eq!(action, Some(expected), "content rule: {uri}");
		}
		assert!(!hosts.permits("https://allowed.example:invalid/"));
		assert!(
			!AllowedHosts::new(Vec::new())
				.unwrap()
				.permits("https://allowed.example/")
		);
	}

	#[cfg(feature = "webview-drive")]
	#[test]
	fn host_entries_cannot_name_an_authority_or_wildcard_ip() {
		for invalid in ["", "*.127.0.0.1", "example.com:80", "example.com/a", "user@example.com"] {
			assert!(AllowedHosts::new(vec![invalid.into()]).is_err(), "{invalid}");
		}
	}

	#[cfg(all(feature = "webview-drive", unix))]
	#[test]
	fn engine_scratch_is_private_and_removes_partial_output_on_drop() {
		use std::{fs, os::unix::fs::PermissionsExt};

		let first = web_scratch().unwrap();
		let second = web_scratch().unwrap();
		assert_ne!(first.path(), second.path());
		assert_eq!(fs::metadata(first.path()).unwrap().permissions().mode() & 0o777, 0o700);
		let path = first.path().to_owned();
		fs::write(path.join("partial.pdf"), b"partial print").unwrap();
		drop(first);
		assert!(!path.exists());
		assert!(second.path().is_dir());
	}

	#[cfg(feature = "webview-drive")]
	#[test]
	fn eval_results_decode_by_tag() {
		assert_eq!(tagged("u"), Ok(WebAnswer::Value(None)));
		assert_eq!(tagged("v[1,2]"), Ok(WebAnswer::Value(Some(String::from("[1,2]")))));
		assert_eq!(tagged("eTypeError: x\nf@"), Err(String::from("TypeError: x\nf@")));
		assert!(tagged("nBigInt").is_err_and(|e| e.contains("not JSON")));
	}

	#[test]
	fn downloads_never_replace_files() {
		let dir = std::env::temp_dir().join(format!("stencil-unique-{}", std::process::id()));
		std::fs::create_dir_all(&dir).expect("temp dir");
		assert_eq!(unique_path(&dir, "../a.txt"), dir.join("a.txt"), "only the file name counts");
		std::fs::write(dir.join("a.txt"), "").expect("write");
		assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (1).txt"));
		std::fs::write(dir.join("a (1).txt"), "").expect("write");
		assert_eq!(unique_path(&dir, "a.txt"), dir.join("a (2).txt"));
		std::fs::remove_dir_all(&dir).expect("clean up");
	}
}

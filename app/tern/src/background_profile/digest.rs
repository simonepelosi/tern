//! The profile digest: every 12 hours the last days' aggregates go to an
//! endpoint the user configured, for a bot of theirs to look for something
//! worth optimizing.
//!
//! Off unless background profiling is on and both the endpoint
//! ([`crate::settings::Settings::profile_digest_url`]) and its token (in the
//! secret store under [`TOKEN_ACCOUNT`]) are set. The token counts only for
//! the endpoint it was entered for ([`secret`]). The scheduler asks after a
//! window; `perf.db` decides who sends and when
//! ([`super::store::Store::claim_digest`]), so any number of windows and
//! processes send one digest. The report is `tern perf`'s in English, without
//! names that hold the user's own data ([`super::report::digest`]).

use std::time::Duration;

use serde::Serialize;
use url::Url;

use super::{report, store::Store};
use crate::settings::secret;

/// Secret-store account (`stencil_secrets::secrets()`) holding the
/// endpoint's bearer token.
pub const TOKEN_ACCOUNT: &str = "profile-digest-token";
/// The budget of one request.
const TIMEOUT: Duration = Duration::from_secs(30);

/// What is posted.
#[derive(Serialize)]
struct Body<'a> {
	/// The format's version.
	v:      u32,
	/// The digest, the same for every try.
	id:     &'a str,
	/// The application.
	app:    &'static str,
	/// The running build.
	build:  &'a str,
	/// `<os>-<arch>`.
	target: &'static str,
	/// The oldest window reported, in Unix seconds.
	since:  i64,
	/// The newest window reported, in Unix seconds.
	until:  i64,
	/// The report, in Markdown.
	report: &'a str,
}

/// The endpoint `text` names, `None` unless it is an `http(s)` URL.
pub fn endpoint(text: &str) -> Option<Url> {
	Url::parse(text.trim())
		.ok()
		.filter(|url| matches!(url.scheme(), "http" | "https"))
}

/// The token saved for `endpoint`, `None` when there is none, it was entered
/// for another endpoint, or the store fails. May block on the keychain.
pub fn token(endpoint: &Url) -> Option<String> {
	secret::get(TOKEN_ACCOUNT, endpoint.as_str()).unwrap_or_else(|error| {
		tracing::warn!(%error, "cannot read the profile digest token");
		None
	})
}

/// Sends the digest due at `now` (epoch ms), if any. `token` is asked only
/// when one is due.
pub fn send(
	store: &mut Store,
	endpoint: &Url,
	token: impl FnOnce() -> Option<String>,
	now: i64,
) -> rusqlite::Result<()> {
	if !store.digest_due(now)? {
		return Ok(());
	}
	let (Some(token), Some(id)) = (token(), crate::random()) else {
		return Ok(());
	};
	let Some(id) = store.claim_digest(&format!("{id:032x}"), now)? else {
		return Ok(());
	};
	let Some(digest) = report::digest(store.conn(), now)? else {
		return store.end_digest(&id, now);
	};
	let build = stencil_i18n::with_locale(stencil_i18n::Locale::EN, crate::this_build);
	let status = post(endpoint, &token, &Body {
		v:      1,
		id:     &id,
		app:    "tern",
		build:  &build,
		target: crate::service::target(),
		since:  digest.since,
		until:  digest.until,
		report: &digest.report,
	});
	if crate::service::keep(status) {
		// Still pending: a later try sends it under the same id.
		return Ok(());
	}
	store.end_digest(&id, now)
}

/// Posts `body`: the endpoint's status, `None` when it was not reached.
fn post(endpoint: &Url, token: &str, body: &Body<'_>) -> Option<u16> {
	let agent = crate::service::http_agent(Some(TIMEOUT));
	let answer = agent
		.post(endpoint.as_str())
		.header("Authorization", &format!("Bearer {token}"))
		.content_type("application/json")
		.send(serde_json::to_vec(body).expect("plain fields serialize"));
	match answer {
		Ok(answer) => {
			let status = answer.status().as_u16();
			if answer.status().is_success() {
				tracing::debug!(status, "sent the profile digest");
			} else {
				tracing::warn!(status, endpoint = %shown(endpoint), "the profile digest was not taken");
			}
			Some(status)
		},
		Err(error) => {
			// ureq quotes a URL it cannot use, userinfo included.
			let error = match error {
				ureq::Error::BadUri(_) => "unusable URL".to_owned(),
				error => error.to_string(),
			};
			tracing::warn!(error, endpoint = %shown(endpoint), "cannot send the profile digest");
			None
		},
	}
}

/// `endpoint` as the log shows it: without what may hold a credential.
fn shown(endpoint: &Url) -> String {
	format!("{}{}", endpoint.origin().ascii_serialization(), endpoint.path())
}

#[cfg(test)]
mod tests {
	use std::{
		io::{Read as _, Write as _},
		net::{Ipv4Addr, TcpListener, TcpStream},
		path::Path,
		sync::{Arc, Barrier},
		time::Duration,
	};

	use parking_lot::Mutex;
	use stencil_thread::{Builder, Qos};
	use stencil_trace::summary::{Frame, Span, Stack, Summary, Thread};

	use super::*;

	const NOW: i64 = 1_765_800_000_000; // 2025-12-15
	const MINUTE: i64 = 60_000;
	const HOUR: i64 = 60 * MINUTE;

	/// A request a [`Server`] took: its head and its body.
	type Request = (String, serde_json::Value);

	/// A local endpoint answering every request with a fixed response.
	struct Server {
		url:   Url,
		taken: Arc<Mutex<Vec<Request>>>,
	}

	impl Server {
		/// Answers with `status` and the extra `header` line.
		fn start(status: u16, header: &str) -> Self {
			let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
			let port = listener.local_addr().unwrap().port();
			let taken = Arc::new(Mutex::new(Vec::new()));
			let (into, header) = (Arc::clone(&taken), header.to_owned());
			Builder::new("digest-server", Qos::User)
				.spawn(move || {
					while let Ok((mut stream, _)) = listener.accept() {
						into.lock().push(read(&mut stream));
						write!(
							stream,
							"HTTP/1.1 {status} Test\r\n{header}Content-Length: 0\r\nConnection: \
							 close\r\n\r\n"
						)
						.unwrap();
					}
				})
				.unwrap();
			let url = Url::parse(&format!("http://127.0.0.1:{port}/intake/owner/repo")).unwrap();
			Self { url, taken }
		}

		fn send(&self, store: &mut Store, now: i64) {
			send(store, &self.url, || Some("s3cret".to_owned()), now).unwrap();
		}

		fn ids(&self) -> Vec<String> {
			self
				.taken
				.lock()
				.iter()
				.map(|(_, body)| body["id"].as_str().unwrap().to_owned())
				.collect()
		}
	}

	/// Reads one request with a `Content-Length` body.
	fn read(stream: &mut TcpStream) -> Request {
		let (mut request, mut chunk) = (Vec::new(), [0; 4096]);
		loop {
			let n = stream.read(&mut chunk).unwrap();
			assert!(n > 0, "request cut short");
			request.extend_from_slice(&chunk[..n]);
			let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
				continue;
			};
			let head = String::from_utf8(request[..end].to_vec())
				.unwrap()
				.to_ascii_lowercase();
			let length: usize = head
				.lines()
				.find_map(|line| line.strip_prefix("content-length: "))
				.unwrap()
				.parse()
				.unwrap();
			if request.len() >= end + 4 + length {
				return (head, serde_json::from_slice(&request[end + 4..]).unwrap());
			}
		}
	}

	/// A window whose main thread ran `tern::view::style`, and one thread per
	/// name in `others` with a span.
	fn record(store: &mut Store, at: i64, others: &[&str]) {
		let span = Span {
			target: "stencil_ui::frame",
			name:   "style",
			count:  3,
			total:  Duration::from_millis(6),
			own:    Duration::from_millis(4),
		};
		let mut threads = vec![Thread {
			name:    "main".to_owned(),
			samples: 12,
			busy:    12,
			spans:   vec![span.clone()],
			stacks:  vec![Stack { frames: vec![0, 1], samples: 12 }],
		}];
		threads.extend(others.iter().map(|name| Thread {
			name:    (*name).to_owned(),
			samples: 5,
			busy:    5,
			spans:   vec![span.clone()],
			stacks:  Vec::new(),
		}));
		let frames = ["main", "tern::view::style"]
			.map(|name| Frame { function: name.into(), module: "tern".into() })
			.to_vec();
		let summary = Summary { wall: Duration::from_secs(10), frames, threads };
		store.record(at, "1.0.7 (3f2a91c)", &summary, None).unwrap();
	}

	fn memory() -> Store {
		let mut store = Store::open(Path::new(":memory:")).unwrap();
		record(&mut store, NOW - MINUTE, &[]);
		store
	}

	#[test]
	fn a_digest_goes_out_every_twelve_hours_when_something_was_sampled() {
		let server = Server::start(202, "");
		let mut store = memory();
		server.send(&mut store, NOW);
		record(&mut store, NOW + HOUR, &[]);
		server.send(&mut store, NOW + 12 * HOUR - 1);
		assert_eq!(server.ids().len(), 1, "not due yet");
		server.send(&mut store, NOW + 12 * HOUR);
		assert_eq!(server.ids().len(), 2);
		server.send(&mut store, NOW + 24 * HOUR);
		assert_eq!(server.ids().len(), 2, "nothing new");

		let taken = server.taken.lock();
		let (head, body) = &taken[0];
		assert!(head.starts_with("post /intake/owner/repo http/1.1"), "{head}");
		assert!(head.contains("authorization: bearer s3cret"), "{head}");
		assert!(head.contains("content-type: application/json"), "{head}");
		let id = body["id"].as_str().unwrap();
		assert!(id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{id}");
		assert_ne!(id, taken[1].1["id"], "each digest has its own id");
		assert_eq!((&body["v"], &body["app"]), (&1.into(), &"tern".into()));
		let sampled = (NOW - MINUTE) / 1000;
		assert_eq!((&body["since"], &body["until"]), (&sampled.into(), &sampled.into()));
		assert!(
			body["report"]
				.as_str()
				.unwrap()
				.contains("tern::view::style")
		);
	}

	#[test]
	fn stores_racing_on_one_file_send_one_digest() {
		let server = Server::start(202, "");
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("perf.db");
		record(&mut Store::open(&path).unwrap(), NOW - MINUTE, &[]);
		let ready = Arc::new(Barrier::new(2));
		let senders = [0, 5].map(|skew| {
			let (ready, path, url) = (Arc::clone(&ready), path.clone(), server.url.clone());
			Builder::new("digest-sender", Qos::User)
				.spawn(move || {
					let mut store = Store::open(&path).unwrap();
					// Both saw it due before either claims it.
					let token = || {
						ready.wait();
						Some("s3cret".to_owned())
					};
					send(&mut store, &url, token, NOW + skew).unwrap();
				})
				.unwrap()
		});
		for sender in senders {
			sender.join().unwrap();
		}
		assert_eq!(server.ids().len(), 1);
	}

	#[test]
	fn a_failed_try_is_repeated_after_a_quarter_hour_under_its_id() {
		let server = Server::start(503, "");
		let mut store = memory();
		server.send(&mut store, NOW);
		server.send(&mut store, NOW + 15 * MINUTE - 1);
		assert_eq!(server.ids().len(), 1);
		server.send(&mut store, NOW + 15 * MINUTE);
		let ids = server.ids();
		assert_eq!(ids.len(), 2);
		assert_eq!(ids[0], ids[1]);
		// Taken at last: the next one is due 12 hours from there.
		let up = Server::start(202, "");
		up.send(&mut store, NOW + HOUR);
		assert_eq!(up.ids(), ids[..1]);
		record(&mut store, NOW + 2 * HOUR, &[]);
		up.send(&mut store, NOW + 12 * HOUR);
		assert_eq!(up.ids().len(), 1);
		up.send(&mut store, NOW + 13 * HOUR);
		assert_eq!(up.ids().len(), 2);
	}

	#[test]
	fn a_refused_digest_waits_for_the_next_slot() {
		for status in [401, 404, 413, 422] {
			let server = Server::start(status, "");
			let mut store = memory();
			server.send(&mut store, NOW);
			record(&mut store, NOW + MINUTE, &[]);
			server.send(&mut store, NOW + HOUR);
			assert_eq!(server.ids().len(), 1, "{status} is not retried");
			server.send(&mut store, NOW + 12 * HOUR);
			let ids = server.ids();
			assert_eq!(ids.len(), 2, "{status}");
			assert_ne!(ids[0], ids[1], "{status}");
		}
	}

	#[test]
	fn a_redirect_is_not_followed() {
		let other = Server::start(202, "");
		let server = Server::start(307, &format!("Location: {}\r\n", other.url));
		server.send(&mut memory(), NOW);
		assert_eq!(server.ids().len(), 1);
		assert!(other.ids().is_empty(), "the token went to another host");
	}

	#[test]
	fn a_token_goes_only_to_the_endpoint_it_was_entered_for() {
		let entered = endpoint("https://example.com/intake/a/b").unwrap();
		stencil_secrets::secrets()
			.set(TOKEN_ACCOUNT, secret::bind(entered.as_str(), "s3cret").as_bytes())
			.unwrap();
		assert_eq!(token(&entered).as_deref(), Some("s3cret"));
		for changed in ["https://evil.example/intake/a/b", "https://example.com/intake/a/c"] {
			assert_eq!(token(&endpoint(changed).unwrap()), None, "{changed}");
		}
	}

	#[test]
	fn a_missing_token_claims_nothing() {
		let server = Server::start(202, "");
		let mut store = memory();
		send(&mut store, &server.url, || None, NOW).unwrap();
		assert!(server.ids().is_empty());
		server.send(&mut store, NOW);
		assert_eq!(server.ids().len(), 1);
	}

	#[test]
	fn a_clock_set_back_does_not_block_digests() {
		let server = Server::start(202, "");
		let mut store = memory();
		record(&mut store, NOW + 400 * 24 * HOUR, &[]);
		server.send(&mut store, NOW + 400 * 24 * HOUR);
		record(&mut store, NOW, &[]);
		server.send(&mut store, NOW);
		assert_eq!(server.ids().len(), 2);
	}

	#[test]
	fn the_users_own_names_stay_out_of_the_report() {
		let server = Server::start(202, "");
		let mut store = Store::open(Path::new(":memory:")).unwrap();
		record(&mut store, NOW - MINUTE, &[
			"plugin acme-notes",
			"tern-remote-build.example.com",
			"lsp-e-acme-server",
			"lsp-r-acme-server",
			"lsp-acme-group",
			"frag-planner-*",
		]);
		server.send(&mut store, NOW);
		let taken = server.taken.lock();
		let report = taken[0].1["report"].as_str().unwrap();
		for private in ["acme", "example.com"] {
			assert!(!report.contains(private), "{report}");
		}
		for kept in ["plugin *", "tern-remote-*", "lsp-*", "frag-planner-*"] {
			assert!(report.contains(kept), "{kept}: {report}");
		}
	}

	#[test]
	fn the_log_shows_no_credentials_of_the_endpoint() {
		let url = endpoint(" https://user:pass@example.com:8443/intake/a/b?key=k#f ").unwrap();
		assert_eq!(shown(&url), "https://example.com:8443/intake/a/b");
		assert_eq!(endpoint("example.com/intake"), None);
		assert_eq!(endpoint("file:///etc/hosts"), None);
	}
}

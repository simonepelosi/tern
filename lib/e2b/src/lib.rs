//! Blocking E2B lifecycle and envd file access for Tern's cloud handoff.
//!
//! The same client speaks to a self-hosted E2B API with an API key or Stencil's
//! facade with a refreshable bearer token. Uploads stream directly from a
//! reader; redirects are disabled so credentials never follow a provider
//! redirect.
//!
//! ```ignore
//! use stencil_e2b::{Auth, Client, Config, Sandboxes};
//! use std::time::Duration;
//! let client = Client::new(Config {
//!     api: "http://localhost:3000".into(),
//!     sandbox: Sandboxes::Base("http://localhost:3000".into()),
//!     auth: Auth::ApiKey("team-key".into()),
//!     timeout: Duration::from_secs(30),
//! });
//! let machines = client.list(&Default::default(), &[])?;
//! ```

mod api;
mod envd;
mod error;
mod i18n;

use std::{sync::Arc, time::Duration};

use serde::de::DeserializeOwned;
use stencil_i18n::{Arg, tr};

pub use crate::{
	api::{Connected, Created, Keepalive, Listed, NewSandbox, Sandbox, SnapshotInfo, State},
	envd::SandboxRef,
	error::{Error, Result},
};

/// Supplies Stencil access tokens, optionally refreshing a refused token.
pub trait TokenSource: Send + Sync {
	/// Returns a token; `refresh` bypasses any cached access token.
	///
	/// # Errors
	/// Returns a diagnostic when a token cannot be obtained.
	fn token(&self, refresh: bool) -> std::result::Result<String, String>;
}

/// Credentials for lifecycle API calls (never forwarded to envd).
#[derive(Clone)]
pub enum Auth {
	/// A self-hosted team's API key, sent as `X-API-Key`.
	ApiKey(String),
	/// Stencil's bearer token source; a 401 triggers exactly one refresh and
	/// retry.
	Bearer(Arc<dyn TokenSource>),
}

/// How requests reach a sandbox's envd service on port 49983.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sandboxes {
	/// Base URL, with `E2b-Sandbox-Id` and `E2b-Sandbox-Port` routing headers.
	Base(String),
	/// Domain routed by the host `https://49983-<sandbox-id>.<domain>`.
	Domain(String),
}

/// Provider endpoints, credentials and the total request budget.
#[derive(Clone)]
pub struct Config {
	/// E2B API base URL, optionally including a facade prefix such as
	/// `/api/e2b`.
	pub api:     String,
	/// The provider's envd routing scheme.
	pub sandbox: Sandboxes,
	/// Lifecycle API credentials.
	pub auth:    Auth,
	/// Total deadline per HTTP attempt, including response-body reads.
	pub timeout: Duration,
}

/// A blocking, thread-safe client sharing an HTTP connection pool.
#[derive(Clone)]
pub struct Client {
	/// Endpoints and lifecycle credentials.
	pub(crate) config: Config,
	/// Shared, deadline-bound HTTP transport.
	pub(crate) agent:  ureq::Agent,
}

impl Client {
	/// Creates a client with platform-trusted TLS and no automatic redirects.
	pub fn new(config: Config) -> Self {
		let agent = http_agent(config.timeout);
		Self { config, agent }
	}

	/// Sends a replayable API request, refreshing a refused bearer token once.
	pub(crate) fn request(
		&self,
		method: &str,
		path: &str,
		body: &str,
		idempotency: Option<&str>,
	) -> Result<(u16, Vec<u8>)> {
		let _span = tracing::debug_span!("e2b_http", method, path).entered();
		let url = format!("{}{path}", self.config.api.trim_end_matches('/'));
		let send = |refresh| match &self.config.auth {
			Auth::ApiKey(key) => {
				send_api(&self.agent, method, &url, body, "X-API-Key", key, idempotency)
			},
			Auth::Bearer(source) => {
				let bearer = format!("Bearer {}", source.token(refresh).map_err(Error::Unreachable)?);
				send_api(&self.agent, method, &url, body, "Authorization", &bearer, idempotency)
			},
		};
		match send(false) {
			Err(Error::Unauthorized) if matches!(&self.config.auth, Auth::Bearer(_)) => send(true),
			result => result,
		}
	}
}

/// Uses the platform trust store and disables credential-bearing redirects.
pub(crate) fn http_agent(timeout: Duration) -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(timeout))
		.timeout_connect(Some(timeout.min(Duration::from_secs(10))))
		.http_status_as_error(false)
		.max_redirects(0)
		.build();
	stencil_thread::ureq::agent(config)
}

/// Sends one API request with exactly one authentication header.
pub(crate) fn send_api(
	agent: &ureq::Agent,
	method: &str,
	url: &str,
	body: &str,
	header: &str,
	credential: &str,
	idempotency: Option<&str>,
) -> Result<(u16, Vec<u8>)> {
	let mut request = ureq::http::Request::builder()
		.method(method)
		.uri(url)
		.header(header, credential)
		.header("Accept", stencil_filetype::mime::APPLICATION_JSON);
	if method == "POST" {
		request = request.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON);
	}
	if let Some(key) = idempotency {
		request = request.header("Idempotency-Key", key);
	}
	let request = request
		.body(body)
		.map_err(|error| Error::Malformed(error.to_string()))?;
	let response = agent
		.run(request)
		.map_err(|error| Error::Unreachable(error.to_string()))?;
	response_bytes(response)
}

/// Reads an API answer, translating non-2xx envelopes to typed errors.
pub(crate) fn response_bytes(
	mut response: ureq::http::Response<ureq::Body>,
) -> Result<(u16, Vec<u8>)> {
	let status = response.status().as_u16();
	let body = response.body_mut().read_to_vec().map_err(|error| {
		Error::Unreachable(tr!("error.read-answer", error = Arg::display(&error)))
	})?;
	if (200..300).contains(&status) {
		Ok((status, body))
	} else {
		Err(Error::refusal(status, &body))
	}
}

/// Rejects an otherwise successful answer with the wrong protocol status.
pub(crate) fn expect(status: u16, expected: u16) -> Result<()> {
	if status == expected {
		Ok(())
	} else {
		Err(Error::Malformed(tr!("error.expected-http", expected = expected, status = status)))
	}
}

/// Checks the expected status and decodes a successful JSON answer.
pub(crate) fn decode<T: DeserializeOwned>(status: u16, expected: u16, body: &[u8]) -> Result<T> {
	expect(status, expected)?;
	serde_json::from_slice(body).map_err(|error| Error::Malformed(error.to_string()))
}

/// Encodes a path/query component using JavaScript `encodeURIComponent`'s
/// alphabet.
pub(crate) fn encode(value: &str) -> String {
	percent_encode(value, b"-_.!~*'()")
}

/// Encodes an already-quoted metadata component as `URLSearchParams` does.
pub(crate) fn form_encode(value: &str) -> String {
	percent_encode(value, b"-_.*")
}

fn percent_encode(value: &str, safe: &[u8]) -> String {
	const HEX: &[u8; 16] = b"0123456789ABCDEF";
	let mut encoded = String::with_capacity(value.len());
	for byte in value.bytes() {
		if byte.is_ascii_alphanumeric() || safe.contains(&byte) {
			encoded.push(char::from(byte));
		} else {
			encoded.push('%');
			encoded.push(char::from(HEX[usize::from(byte >> 4)]));
			encoded.push(char::from(HEX[usize::from(byte & 15)]));
		}
	}
	encoded
}

#[cfg(test)]
mod tests {
	use std::{
		collections::BTreeMap,
		io::{self, BufRead, BufReader, Read, Write},
		net::{TcpListener, TcpStream},
		sync::atomic::{AtomicUsize, Ordering},
		thread::{self, JoinHandle},
		time::Instant,
	};

	use stencil_thread::{Builder, Qos};

	use super::*;

	const CREATED: &str = r#"{"sandboxID":"machine","templateID":"tern-default","clientID":"team","envdVersion":"0.4.0","envdAccessToken":"envd-secret","domain":null}"#;
	const SANDBOX: &str = r#"{"sandboxID":"machine","templateID":"tern-default","state":"running","metadata":{"tern":"1"},"startedAt":"2026-10-11T00:00:00Z","endAt":"2026-10-11T01:00:00Z","envdVersion":"0.4.0"}"#;

	struct Reply {
		status: u16,
		body:   Vec<u8>,
		drain:  bool,
	}

	impl Reply {
		fn new(status: u16, body: impl Into<Vec<u8>>) -> Self {
			Self { status, body: body.into(), drain: false }
		}
	}

	#[derive(Debug)]
	struct Request {
		method:    String,
		target:    String,
		headers:   BTreeMap<String, String>,
		body:      Vec<u8>,
		body_len:  usize,
		max_chunk: usize,
	}

	struct Fixture {
		url:    String,
		thread: JoinHandle<Vec<Request>>,
	}

	impl Fixture {
		fn new(replies: Vec<Reply>) -> Self {
			Self::with_progress(replies, None)
		}

		fn with_progress(replies: Vec<Reply>, received: Option<Arc<AtomicUsize>>) -> Self {
			let listener = TcpListener::bind("127.0.0.1:0").unwrap();
			listener.set_nonblocking(true).unwrap();
			let url = format!("http://{}", listener.local_addr().unwrap());
			let thread = Builder::new("test-http-fixture", Qos::User)
				.spawn(move || {
					let mut connections = Vec::new();
					for reply in replies {
						let deadline = Instant::now() + Duration::from_secs(20);
						let stream = loop {
							match listener.accept() {
								Ok((stream, _)) => break stream,
								Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
									assert!(
										Instant::now() < deadline,
										"HTTP fixture never received request"
									);
									thread::sleep(Duration::from_millis(1));
								},
								Err(error) => panic!("accept failed: {error}"),
							}
						};
						let received = received.clone();
						let connection = Builder::new("test-http-connection", Qos::User)
							.spawn(move || serve(stream, reply, received))
							.unwrap();
						connections.push(connection);
					}
					connections
						.into_iter()
						.map(|connection| connection.join().unwrap())
						.collect()
				})
				.unwrap();
			Self { url, thread }
		}

		fn config(&self, auth: Auth) -> Config {
			Config {
				api: format!("{}/api/e2b/", self.url),
				sandbox: Sandboxes::Base(format!("{}/sandbox/", self.url)),
				auth,
				timeout: Duration::from_secs(30),
			}
		}

		fn client(&self) -> Client {
			Client::new(self.config(Auth::ApiKey("api-secret".into())))
		}

		fn finish(self) -> Vec<Request> {
			self.thread.join().unwrap()
		}
	}

	fn serve(stream: TcpStream, reply: Reply, received: Option<Arc<AtomicUsize>>) -> Request {
		// On macOS an accepted socket can inherit the listener's nonblocking
		// mode. Each connection worker performs blocking, deadline-bound reads.
		stream.set_nonblocking(false).unwrap();
		stream
			.set_read_timeout(Some(Duration::from_secs(30)))
			.unwrap();
		stream
			.set_write_timeout(Some(Duration::from_secs(30)))
			.unwrap();
		let mut reader = BufReader::new(stream);
		let mut line = String::new();
		reader.read_line(&mut line).unwrap();
		let mut parts = line.split_whitespace();
		let method = parts.next().unwrap().to_owned();
		let target = parts.next().unwrap().to_owned();
		assert_eq!(parts.next(), Some("HTTP/1.1"));
		let mut headers = BTreeMap::new();
		loop {
			line.clear();
			assert!(reader.read_line(&mut line).unwrap() > 0);
			if line == "\r\n" {
				break;
			}
			let (name, value) = line.trim_end().split_once(':').unwrap();
			headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
		}
		if headers
			.get("expect")
			.is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
		{
			reader
				.get_mut()
				.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
				.unwrap();
		}
		let mut request =
			Request { method, target, headers, body: Vec::new(), body_len: 0, max_chunk: 0 };
		if request
			.headers
			.get("transfer-encoding")
			.is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
		{
			loop {
				line.clear();
				reader.read_line(&mut line).unwrap();
				let size = usize::from_str_radix(line.trim().split(';').next().unwrap(), 16).unwrap();
				if size == 0 {
					loop {
						line.clear();
						reader.read_line(&mut line).unwrap();
						if line == "\r\n" {
							break;
						}
					}
					break;
				}
				request.max_chunk = request.max_chunk.max(size);
				drain_body(&mut reader, size, &mut request, reply.drain, received.as_deref());
				let mut crlf = [0; 2];
				reader.read_exact(&mut crlf).unwrap();
				assert_eq!(crlf, *b"\r\n");
			}
		} else {
			let length = request
				.headers
				.get("content-length")
				.map_or_default(|value| value.parse::<usize>().unwrap());
			drain_body(&mut reader, length, &mut request, reply.drain, received.as_deref());
		}
		let reason = ureq::http::StatusCode::from_u16(reply.status)
			.unwrap()
			.canonical_reason()
			.unwrap_or("Unknown");
		let response = format!(
			"HTTP/1.1 {} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			reply.status,
			reply.body.len(),
		);
		reader.get_mut().write_all(response.as_bytes()).unwrap();
		reader.get_mut().write_all(&reply.body).unwrap();
		request
	}

	fn drain_body(
		reader: &mut impl Read,
		mut remaining: usize,
		request: &mut Request,
		drain: bool,
		received: Option<&AtomicUsize>,
	) {
		let mut chunk = [0_u8; 8192];
		while remaining > 0 {
			let n = remaining.min(chunk.len());
			reader.read_exact(&mut chunk[..n]).unwrap();
			if drain {
				assert!(chunk[..n].iter().all(|byte| *byte == 0xa5));
			} else {
				request.body.extend_from_slice(&chunk[..n]);
			}
			request.body_len += n;
			if let Some(received) = received {
				received.fetch_add(n, Ordering::Release);
			}
			remaining -= n;
		}
	}

	fn assert_request(request: &Request, method: &str, target: &str) {
		assert_eq!(request.method, method);
		assert_eq!(request.target, target);
	}

	fn json_body(request: &Request) -> serde_json::Value {
		serde_json::from_slice(&request.body).unwrap()
	}

	fn new_sandbox() -> NewSandbox {
		NewSandbox {
			template_id: "tern-default".into(),
			timeout_s:   3600,
			auto_pause:  true,
			metadata:    BTreeMap::from([("tern".into(), "1".into())]),
		}
	}

	#[test]
	fn lifecycle_operations_match_the_wire_contract() {
		let fixture = Fixture::new(vec![
			Reply::new(200, r#"{"templateID":"tern-default","public":false}"#),
			Reply::new(404, r#"{"code":404,"message":"missing"}"#),
			Reply::new(201, CREATED),
			Reply::new(200, format!("[{SANDBOX}]")),
			Reply::new(200, SANDBOX),
			Reply::new(204, ""),
			Reply::new(204, ""),
			Reply::new(200, CREATED),
			Reply::new(201, CREATED),
			Reply::new(204, ""),
			Reply::new(201, r#"{"snapshotID":"team/snapshot:v1","names":["team/snapshot:v1"]}"#),
			Reply::new(204, ""),
			Reply::new(200, "[]"),
		]);
		let client = fixture.client();
		assert!(client.template_exists("team/tern").unwrap());
		assert!(!client.template_exists("missing").unwrap());
		let created = client.create(&new_sandbox(), "handoff123").unwrap();
		assert_eq!(created.sandbox_id, "machine");
		assert_eq!(created.template_id, "tern-default");
		assert_eq!(created.client_id, "team");
		assert_eq!(created.envd_version, "0.4.0");
		assert_eq!(created.envd_access_token.as_deref(), Some("envd-secret"));
		assert_eq!(created.domain, None);
		let metadata =
			BTreeMap::from([("z".into(), "last".into()), ("a key".into(), "v&=雪".into())]);
		let listed = client
			.list(&metadata, &[State::Running, State::Paused])
			.unwrap();
		assert_eq!(listed.len(), 1);
		assert_eq!(listed[0].state, State::Running);
		assert_eq!(listed[0].metadata["tern"], "1");
		let sandbox = client.get("machine").unwrap();
		assert_eq!(sandbox, listed[0]);
		assert_eq!(sandbox.started_at, "2026-10-11T00:00:00Z");
		assert_eq!(sandbox.end_at, "2026-10-11T01:00:00Z");
		client.set_timeout("machine", 90).unwrap();
		client.pause("machine").unwrap();
		assert_eq!(client.connect("machine", 100).unwrap(), Connected::Running(created.clone()));
		assert_eq!(client.connect("machine", 200).unwrap(), Connected::Resumed(created));
		client.kill("machine").unwrap();
		let snapshot = client.snapshot("machine", "a \"snapshot\"").unwrap();
		assert_eq!(snapshot.snapshot_id, "team/snapshot:v1");
		assert_eq!(snapshot.names, ["team/snapshot:v1"]);
		client.delete_template("team/snapshot:v1").unwrap();
		assert!(client.list(&BTreeMap::new(), &[]).unwrap().is_empty());
		let requests = fixture.finish();
		let paths = [
			("GET", "/api/e2b/templates/aliases/team%2Ftern"),
			("GET", "/api/e2b/templates/aliases/missing"),
			("POST", "/api/e2b/v2/sandboxes"),
			(
				"GET",
				"/api/e2b/v2/sandboxes?metadata=a%252520key%3Dv%252526%25253D%2525E9%25259B%2525AA%\
				 26z%3Dlast&state=running,paused",
			),
			("GET", "/api/e2b/sandboxes/machine"),
			("POST", "/api/e2b/sandboxes/machine/timeout"),
			("POST", "/api/e2b/sandboxes/machine/pause"),
			("POST", "/api/e2b/v2/sandboxes/machine/connect"),
			("POST", "/api/e2b/v2/sandboxes/machine/connect"),
			("DELETE", "/api/e2b/sandboxes/machine"),
			("POST", "/api/e2b/sandboxes/machine/snapshots"),
			("DELETE", "/api/e2b/templates/team%2Fsnapshot%3Av1"),
			("GET", "/api/e2b/v2/sandboxes"),
		];
		assert_eq!(requests.len(), paths.len());
		for (request, (method, path)) in requests.iter().zip(paths) {
			assert_request(request, method, path);
			assert_eq!(request.headers["x-api-key"], "api-secret");
			assert_eq!(request.headers["accept"], "application/json");
			assert!(!request.headers.contains_key("authorization"));
			assert!(!request.headers.contains_key("x-access-token"));
			if method == "POST" {
				assert_eq!(request.headers["content-type"], "application/json");
			}
		}
		assert_eq!(requests[2].headers["idempotency-key"], "handoff123");
		assert_eq!(
			json_body(&requests[2]),
			serde_json::json!({
				"templateID": "tern-default", "timeout": 3600, "autoPause": true,
				"metadata": {"tern": "1"},
			})
		);
		for (index, seconds) in [(5, 90), (7, 100), (8, 200)] {
			assert_eq!(json_body(&requests[index]), serde_json::json!({"timeout": seconds}));
		}
		assert_eq!(json_body(&requests[10]), serde_json::json!({"name": "a \"snapshot\""}));
		for index in [0, 1, 3, 4, 6, 9, 11, 12] {
			assert!(requests[index].body.is_empty());
		}
		for (index, request) in requests.iter().enumerate() {
			if index != 2 {
				assert!(!request.headers.contains_key("idempotency-key"));
			}
		}
	}

	#[test]
	fn api_errors_preserve_status_envelopes_and_fallback_text() {
		let fixture = Fixture::new(vec![
			Reply::new(401, r#"{"code":401,"message":"bad token"}"#),
			Reply::new(404, r#"{"code":404,"message":"gone"}"#),
			Reply::new(409, r#"{"code":42,"message":"already paused"}"#),
			Reply::new(429, r#"{"code":9,"message":"machine cap"}"#),
			Reply::new(500, r#"{"code":78,"message":"provider broke"}"#),
			Reply::new(502, "proxy is offline"),
			Reply::new(403, r#"{"code":403,"message":"another team"}"#),
		]);
		let client = fixture.client();
		assert_eq!(client.get("machine"), Err(Error::Unauthorized));
		assert_eq!(client.get("machine"), Err(Error::NotFound));
		assert_eq!(client.pause("machine"), Err(Error::Conflict("already paused".into())));
		assert_eq!(client.create(&new_sandbox(), "key1"), Err(Error::Limit("machine cap".into())));
		assert_eq!(
			client.kill("machine"),
			Err(Error::Api { status: 500, code: 78, message: "provider broke".into() })
		);
		assert_eq!(
			client.get("machine"),
			Err(Error::Api { status: 502, code: 502, message: "Bad Gateway".into() })
		);
		assert_eq!(
			client.template_exists("private"),
			Err(Error::Api { status: 403, code: 403, message: "another team".into() })
		);
		assert_eq!(fixture.finish().len(), 7); // API keys are never refreshed or retried.
	}

	#[test]
	fn malformed_success_bodies_and_wrong_success_statuses_fail() {
		let fixture = Fixture::new(vec![
			Reply::new(200, "not json"),
			Reply::new(200, r#"{"state":"gone"}"#),
			Reply::new(200, "{}"),
			Reply::new(202, CREATED),
			Reply::new(200, ""),
			Reply::new(200, r#"{"templateID":"tern-default"}"#),
		]);
		let client = fixture.client();
		assert!(matches!(client.get("machine"), Err(Error::Malformed(_))));
		assert!(matches!(client.get("machine"), Err(Error::Malformed(_))));
		assert!(matches!(client.create(&new_sandbox(), "key"), Err(Error::Malformed(_))));
		assert!(matches!(client.connect("machine", 10), Err(Error::Malformed(_))));
		assert!(matches!(client.set_timeout("machine", 10), Err(Error::Malformed(_))));
		assert!(matches!(client.template_exists("tern"), Err(Error::Malformed(_))));
		assert_eq!(fixture.finish().len(), 6);
	}

	struct Tokens {
		calls: AtomicUsize,
	}

	impl TokenSource for Tokens {
		fn token(&self, refresh: bool) -> std::result::Result<String, String> {
			let call = self.calls.fetch_add(1, Ordering::SeqCst);
			assert_eq!(refresh, call == 1);
			Ok(if refresh { "fresh" } else { "expired" }.into())
		}
	}

	#[test]
	fn bearer_refresh_replays_body_and_idempotency_once() {
		let fixture = Fixture::new(vec![Reply::new(401, ""), Reply::new(201, CREATED)]);
		let tokens = Arc::new(Tokens { calls: AtomicUsize::new(0) });
		let client = Client::new(fixture.config(Auth::Bearer(tokens.clone())));
		client.create(&new_sandbox(), "retry123").unwrap();
		assert_eq!(tokens.calls.load(Ordering::SeqCst), 2);
		let requests = fixture.finish();
		assert_eq!(requests[0].headers["authorization"], "Bearer expired");
		assert_eq!(requests[1].headers["authorization"], "Bearer fresh");
		assert_eq!(requests[0].body, requests[1].body);
		for request in &requests {
			assert_request(request, "POST", "/api/e2b/v2/sandboxes");
			assert_eq!(request.headers["idempotency-key"], "retry123");
			assert!(!request.headers.contains_key("x-api-key"));
		}
	}

	#[test]
	fn second_bearer_401_is_final() {
		let fixture = Fixture::new(vec![Reply::new(401, ""), Reply::new(401, "")]);
		let tokens = Arc::new(Tokens { calls: AtomicUsize::new(0) });
		let client = Client::new(fixture.config(Auth::Bearer(tokens.clone())));
		assert_eq!(client.get("machine"), Err(Error::Unauthorized));
		assert_eq!(tokens.calls.load(Ordering::SeqCst), 2);
		assert_eq!(fixture.finish().len(), 2);
	}

	#[test]
	fn token_source_failure_is_not_an_http_request() {
		struct Failed;
		impl TokenSource for Failed {
			fn token(&self, _: bool) -> std::result::Result<String, String> {
				Err("signed out".into())
			}
		}
		let fixture = Fixture::new(vec![]);
		let client = Client::new(fixture.config(Auth::Bearer(Arc::new(Failed))));
		assert_eq!(client.get("machine"), Err(Error::Unreachable("signed out".into())));
		assert!(fixture.finish().is_empty());
	}

	#[test]
	fn envd_files_route_and_use_only_sandbox_credentials() {
		let bytes = vec![0, 1, 255, b'\n'];
		let fixture = Fixture::new(vec![
			Reply::new(200, ""),
			Reply::new(200, bytes.clone()),
			Reply::new(404, r#"{"code":404,"message":"no file"}"#),
			Reply::new(401, ""),
		]);
		let client = fixture.client();
		let sandbox = SandboxRef { id: "machine".into(), envd_token: "envd-secret".into() };
		client
			.write_file(&sandbox, "/home/user/a b&?.bin", bytes.as_slice())
			.unwrap();
		assert_eq!(client.read_file(&sandbox, "/home/user/a b&?.bin").unwrap(), Some(bytes.clone()));
		assert_eq!(client.read_file(&sandbox, "/missing").unwrap(), None);
		assert_eq!(client.read_file(&sandbox, "/private"), Err(Error::Unauthorized));
		let requests = fixture.finish();
		assert_request(
			&requests[0],
			"POST",
			"/sandbox/files?path=%2Fhome%2Fuser%2Fa%20b%26%3F.bin&username=user",
		);
		assert_request(
			&requests[1],
			"GET",
			"/sandbox/files?path=%2Fhome%2Fuser%2Fa%20b%26%3F.bin&username=user",
		);
		assert_request(&requests[2], "GET", "/sandbox/files?path=%2Fmissing&username=user");
		assert_request(&requests[3], "GET", "/sandbox/files?path=%2Fprivate&username=user");
		assert_eq!(requests[0].body, bytes);
		assert_eq!(requests[0].headers["content-type"], "application/octet-stream");
		for request in requests {
			assert_eq!(request.headers["x-access-token"], "envd-secret");
			assert_eq!(request.headers["e2b-sandbox-id"], "machine");
			assert_eq!(request.headers["e2b-sandbox-port"], "49983");
			assert!(!request.headers.contains_key("x-api-key"));
			assert!(!request.headers.contains_key("authorization"));
		}
	}

	#[test]
	fn keepalive_uses_scoped_token_for_only_its_two_routes() {
		let fixture = Fixture::new(vec![
			Reply::new(204, ""),
			Reply::new(200, SANDBOX),
			Reply::new(200, r#"{"state":"paused"}"#),
			Reply::new(401, ""),
			Reply::new(404, ""),
			Reply::new(200, r#"{"state":"invalid"}"#),
		]);
		let keeper = Keepalive::new(
			format!("{}/api/e2b/", fixture.url),
			"machine",
			"envd-secret",
			Duration::from_secs(30),
		);
		keeper.extend(900).unwrap();
		assert_eq!(keeper.state().unwrap(), State::Running);
		assert_eq!(keeper.state().unwrap(), State::Paused);
		assert_eq!(keeper.extend(900), Err(Error::Unauthorized));
		assert_eq!(keeper.state(), Err(Error::NotFound));
		assert!(matches!(keeper.state(), Err(Error::Malformed(_))));
		let requests = fixture.finish();
		assert_request(&requests[0], "POST", "/api/e2b/sandboxes/machine/timeout");
		assert_eq!(json_body(&requests[0]), serde_json::json!({"timeout": 900}));
		for (index, request) in requests.iter().enumerate() {
			assert_eq!(request.headers["x-access-token"], "envd-secret");
			assert!(!request.headers.contains_key("authorization"));
			assert!(!request.headers.contains_key("x-api-key"));
			assert!(!request.headers.contains_key("e2b-sandbox-id"));
			if index != 0 && index != 3 {
				assert_request(request, "GET", "/api/e2b/sandboxes/machine");
				assert!(request.body.is_empty());
			}
		}
	}

	#[test]
	fn upload_streams_sixty_four_mib_in_bounded_chunks() {
		const LENGTH: usize = 64 * 1024 * 1024;
		const CHUNK: usize = 1024 * 1024;
		const WINDOW: usize = 4 * CHUNK;
		struct Generated<'a> {
			remaining:               usize,
			calls:                   usize,
			saw_delivery_before_eof: bool,
			received:                &'a AtomicUsize,
		}
		impl Read for Generated<'_> {
			fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
				assert!(bytes.len() <= CHUNK, "client requested an unbounded upload buffer");
				// Bound read-ahead, allowing for ureq's buffer and the kernel
				// socket buffers. A client accumulating the entire body
				// before sending cannot pass this checkpoint: the
				// fixture must have received bytes before the reader
				// supplies the rest.
				let delivered = (LENGTH - self.remaining).saturating_sub(WINDOW);
				let deadline = Instant::now() + Duration::from_secs(10);
				while self.received.load(Ordering::Acquire) < delivered {
					assert!(
						Instant::now() < deadline,
						"client buffered the upload instead of sending it incrementally"
					);
					thread::sleep(Duration::from_millis(1));
				}
				if self.remaining > 0 && self.received.load(Ordering::Acquire) > 0 {
					self.saw_delivery_before_eof = true;
				}
				self.calls += 1;
				let n = bytes.len().min(self.remaining);
				bytes[..n].fill(0xa5);
				self.remaining -= n;
				Ok(n)
			}
		}
		let received = Arc::new(AtomicUsize::new(0));
		let fixture = Fixture::with_progress(
			vec![Reply { status: 200, body: Vec::new(), drain: true }],
			Some(received.clone()),
		);
		let client = fixture.client();
		let sandbox = SandboxRef { id: "machine".into(), envd_token: "envd-secret".into() };
		let mut generated = Generated {
			remaining:               LENGTH,
			calls:                   0,
			saw_delivery_before_eof: false,
			received:                &received,
		};
		client
			.write_file(&sandbox, "/home/user/large", &mut generated)
			.unwrap();
		assert_eq!(generated.remaining, 0);
		assert!(generated.calls >= LENGTH / CHUNK);
		assert!(generated.saw_delivery_before_eof);
		let requests = fixture.finish();
		assert_eq!(received.load(Ordering::Acquire), LENGTH);
		assert_eq!(requests[0].body_len, LENGTH);
		assert!(requests[0].body.is_empty()); // The fixture does not retain the upload either.
		assert!(requests[0].max_chunk > 0 && requests[0].max_chunk <= CHUNK);
		assert_eq!(requests[0].headers["transfer-encoding"], "chunked");
	}

	#[test]
	fn severed_connection_is_a_transport_error() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let endpoint = format!("http://{}", listener.local_addr().unwrap());
		let server = Builder::new("test-http-server", Qos::User)
			.spawn(move || {
				let (stream, _) = listener.accept().unwrap();
				stream
					.set_read_timeout(Some(Duration::from_secs(5)))
					.unwrap();
				let mut reader = BufReader::new(stream);
				let mut line = String::new();
				loop {
					line.clear();
					reader.read_line(&mut line).unwrap();
					if line == "\r\n" {
						break;
					}
				}
				reader.get_ref().shutdown(std::net::Shutdown::Both).unwrap();
			})
			.unwrap();
		let client = Client::new(Config {
			api:     endpoint.clone(),
			sandbox: Sandboxes::Base(endpoint),
			auth:    Auth::ApiKey("key".into()),
			timeout: Duration::from_secs(5),
		});
		assert!(matches!(client.get("machine"), Err(Error::Unreachable(_))));
		server.join().unwrap();
	}

	#[test]
	#[ignore = "requires a live E2B provider and credentials"]
	fn live_sandbox_file_roundtrip_and_keepalive() {
		let api = std::env::var("E2B_API_URL").expect("E2B_API_URL");
		let sandbox_url = std::env::var("E2B_SANDBOX_URL").expect("E2B_SANDBOX_URL");
		let key = std::env::var("E2B_API_KEY").expect("E2B_API_KEY");
		let template = std::env::var("E2B_TEMPLATE").expect("E2B_TEMPLATE");
		let client = Client::new(Config {
			api,
			sandbox: Sandboxes::Base(sandbox_url),
			auth: Auth::ApiKey(key),
			timeout: Duration::from_secs(120),
		});
		let nonce = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap()
			.as_nanos();
		let created = client
			.create(
				&NewSandbox {
					template_id: template,
					timeout_s:   300,
					auto_pause:  true,
					metadata:    BTreeMap::from([("tern-test".into(), "1".into())]),
				},
				&format!("terntest{nonce}"),
			)
			.unwrap();
		let exercise = || -> Result<()> {
			let sandbox = SandboxRef {
				id:         created.sandbox_id.clone(),
				envd_token: created
					.envd_access_token
					.clone()
					.ok_or_else(|| Error::Malformed("provider omitted envdAccessToken".into()))?,
			};
			let path = "/home/user/tern-e2b-test.txt";
			client.write_file(&sandbox, path, &b"tern live test\n"[..])?;
			assert_eq!(client.read_file(&sandbox, path)?, Some(b"tern live test\n".to_vec()));
			client.set_timeout(&created.sandbox_id, 600)
		};
		let outcome = exercise();
		let cleanup = client.kill(&created.sandbox_id);
		outcome.unwrap();
		cleanup.unwrap();
	}
}

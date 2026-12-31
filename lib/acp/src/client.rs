//! [`Client`]: an agent's [`Connection`] plus the [`Host`] that serves its
//! file and terminal requests, with what the agent says turned into
//! [`Event`]s for the chat.

use std::{
	fmt,
	path::PathBuf,
	process::{Command, ExitStatus},
};

use serde::{
	Deserialize as _, Serialize,
	de::{self, value::MapDeserializer},
};
use serde_json::{Value, json};
use stencil_thread::Wake;

use crate::{
	acp, ext,
	host::{Host, HostTools, TerminalView},
	rpc::{self, Connection, Incoming, RpcError, SpawnError, parse},
	traffic,
};

/// `session/request_permission`.
const PERMISSION: &str = acp::CLIENT_METHOD_NAMES.session_request_permission;
/// `elicitation/create`.
const ELICITATION: &str = acp::CLIENT_METHOD_NAMES.elicitation_create;
/// `session/update`.
const UPDATE: &str = acp::CLIENT_METHOD_NAMES.session_update;
/// `elicitation/complete`.
const ELICITATION_COMPLETE: &str = acp::CLIENT_METHOD_NAMES.elicitation_complete;
/// `$/cancel_request`.
const CANCEL_REQUEST: &str = acp::PROTOCOL_LEVEL_METHOD_NAMES.cancel_request;
/// `_auth/status_update`, both adapters' account status push.
const AUTH_STATUS: &str = "_auth/status_update";

/// What happened since the last [`Client::poll`].
#[derive(Clone, Debug)]
pub enum Event {
	/// The agent asks to go ahead with a tool call; answer with
	/// [`Client::respond`] and an `acp::RequestPermissionResponse`.
	Permission {
		/// The request's id, for the response.
		id:      Value,
		/// The tool call and the options to choose from.
		request: acp::RequestPermissionRequest,
	},
	/// The agent asks the user for input; answer with [`Client::respond`]
	/// and an `acp::CreateElicitationResponse`.
	Elicitation {
		/// The request's id, for the response.
		id:      Value,
		/// What it asks for.
		request: acp::CreateElicitationRequest,
	},
	/// A session update: message chunks, tool calls, the plan (and the
	/// unstable `plan_update` / `plan_removed`), modes, usage, notices,
	/// compaction, and the unstable subagent updates (`subagent_update`,
	/// `session_message`, `session_message_chunk`).
	Update(acp::SessionNotification),
	/// `elicitation/complete`: the URL flow `elicitation_id` finished.
	ElicitationComplete {
		/// The `elicitationId` of the URL elicitation.
		elicitation_id: String,
	},
	/// `$/cancel_request`: the agent withdrew its request `id` (an open
	/// elicitation or permission).
	CancelRequest {
		/// The withdrawn request's id.
		id: Value,
	},
	/// An agent request neither the host nor the events above serve
	/// (`cursor/ask_question`, `_qwencode/start_turn`, unknown methods). The
	/// app MUST answer it with [`Client::respond`]: an
	/// [`RpcError::METHOD_NOT_FOUND`] error when it doesn't know `method`,
	/// since the agent waits for the answer.
	Request {
		/// The request's id, for the response.
		id:     Value,
		/// Its method.
		method: String,
		/// Its params (`null` when it sent none).
		params: Value,
	},
	/// An agent notification other than `session/update` and the typed ones
	/// above (`cursor/update_todos`, `_qwencode/end_turn`, …); nothing to
	/// answer.
	Notification {
		/// Its method.
		method: String,
		/// Its params (`null` when it sent none).
		params: Value,
	},
	/// `_auth/status_update`.
	AuthStatus(ext::AuthStatus),
	/// `quota/status_update`: the account's new quota snapshot.
	QuotaStatus(ext::QuotaStatus),
	/// `subagent_spawned` / `subagent_state_update`; `session_id` is the
	/// owner (envelope) session.
	Subagent {
		/// The session that launched the subagent.
		session_id: acp::SessionId,
		/// What happened to it.
		update:     ext::Subagent,
	},
	/// `cursor_update`: a position `session_id` can be forked at.
	Cursor {
		/// The session it is in.
		session_id: acp::SessionId,
		/// The position.
		cursor:     ext::Cursor,
	},
	/// The answer to a [`Client::request`].
	Answer {
		/// The id [`Client::request`] returned.
		id:     u64,
		/// Its result, or the agent's error.
		result: Result<Value, RpcError>,
	},
	/// A terminal's output or exit changed: see [`Client::terminal`].
	Terminal {
		/// The terminal's id.
		id: String,
	},
	/// The agent exited (or closed its output); nothing more comes from it.
	Closed {
		/// How it exited, when that is known.
		status: Option<ExitStatus>,
		/// The last lines of its stderr.
		stderr: Vec<String>,
	},
}

/// A running agent: send it requests, and [`poll`](Self::poll) on every
/// wake for what it said.
pub struct Client {
	/// The JSON-RPC connection to the agent.
	conn:       Connection,
	/// Serves its `fs/*` and `terminal/*` requests.
	host:       Host,
	/// Whether `host` answers them or they are refused.
	host_tools: HostTools,
}

impl Client {
	/// Starts the agent `command` (from `launch::Spec::command`). Its
	/// terminals run in `cwd` unless it names another directory; `wake` is
	/// called from other threads whenever [`poll`](Self::poll) has something.
	pub fn spawn(command: Command, cwd: PathBuf, wake: Wake) -> Result<Self, SpawnError> {
		let conn = rpc::spawn(command, wake.clone())?;
		Ok(Self { conn, host: Host::new(cwd, wake), host_tools: HostTools::Served })
	}

	/// Whether the agent's `fs/*` and `terminal/*` requests are served or
	/// answered [`RpcError::METHOD_NOT_FOUND`]: refuse them when `initialize`
	/// didn't offer them. They are served until this says otherwise.
	pub const fn set_host_tools(&mut self, tools: HostTools) {
		self.host_tools = tools;
	}

	/// Sends request `method` (one of `acp::AGENT_METHOD_NAMES`) with
	/// `params`; its [`Event::Answer`] carries the returned id.
	pub fn request(&self, method: &str, params: &impl Serialize) -> u64 {
		self.conn.request(method, params)
	}

	/// Sends notification `method` (`session/cancel`) with `params`.
	pub fn notify(&self, method: &str, params: &impl Serialize) {
		self.conn.notify(method, params);
	}

	/// Withdraws our request `id` (`$/cancel_request`); its answer still
	/// arrives as an [`Event::Answer`], usually the error
	/// [`RpcError::REQUEST_CANCELLED`].
	pub fn cancel_request(&self, id: u64) {
		self
			.conn
			.notify(CANCEL_REQUEST, &json!({ "requestId": id }));
	}

	/// Closes the agent's stdin and waits up to [`rpc::GRACE`] for it to
	/// exit, then kills it, so the agent never outlives the caller.
	pub fn shutdown(self) {
		self.conn.shutdown();
	}

	/// Answers the agent's request `id` (from an [`Event::Permission`],
	/// [`Event::Elicitation`] or [`Event::Request`]) with `result`.
	pub fn respond(&self, id: Value, result: Result<Value, RpcError>) {
		self.conn.respond(id, result);
	}

	/// What happened since the last call, in order. Answers file and
	/// terminal requests on the way, and malformed permission and elicitation
	/// requests with an error.
	pub fn poll(&mut self) -> Vec<Event> {
		let mut events = Vec::new();
		for incoming in self.conn.take() {
			match incoming {
				Incoming::Request { id, method, params } => {
					if let Some(event) = self.serve(id, method, params) {
						events.push(event);
					}
				},
				Incoming::Notification { method, params } => {
					events.extend(notification(method, params));
				},
				Incoming::Response { id, result } => events.push(Event::Answer { id, result }),
				Incoming::Closed { status, stderr } => events.push(Event::Closed { status, stderr }),
			}
		}
		let (answers, changed) = self.host.poll();
		for (id, result) in answers {
			self.conn.respond(id, result);
		}
		events.extend(changed.into_iter().map(|id| Event::Terminal { id }));
		events
	}

	/// Terminal `id` as of the last [`poll`](Self::poll).
	pub fn terminal(&self, id: &str) -> Option<TerminalView<'_>> {
		self.host.terminal(id)
	}

	/// The last lines of the agent's stderr, oldest first.
	pub fn stderr_tail(&self) -> Vec<String> {
		self.conn.stderr_tail()
	}

	/// The recorded messages after number `after`, oldest first (of the last
	/// [`traffic::CAPACITY`] both ways, secrets redacted), and the number of
	/// the newest, for the next call. `after` 0 gets every kept message; so
	/// does one whose following messages were already dropped. Numbers count
	/// per client: a cursor from another one is meaningless here.
	pub fn traffic_since(&self, after: u64) -> (Vec<traffic::Message>, u64) {
		self.conn.traffic_since(after)
	}

	/// Wakes the caller (through the spawn's [`Wake`]) whenever a message is
	/// recorded, also ones that make no [`Event`] (served file and terminal
	/// requests, what we send), until the guard drops.
	pub fn watch_traffic(&self) -> traffic::Watch {
		self.conn.watch_traffic()
	}

	/// Where terminals run when the agent names no directory (a loaded
	/// session's cwd); terminals already running stay where they are.
	pub fn set_cwd(&mut self, cwd: PathBuf) {
		self.host.set_cwd(cwd);
	}

	/// Handles the agent's request `id`: the event for the chat to answer,
	/// or `None` once it is answered (or parked by the host).
	fn serve(&mut self, id: Value, method: String, params: Value) -> Option<Event> {
		match route(&method) {
			Route::Permission => match parse(params) {
				Ok(request) => return Some(Event::Permission { id, request }),
				Err(error) => self.conn.respond(id, Err(error)),
			},
			Route::Elicitation => match parse(params) {
				Ok(request) => return Some(Event::Elicitation { id, request }),
				Err(error) => self.conn.respond(id, Err(error)),
			},
			Route::Host => match self.host_tools {
				HostTools::Served => {
					if let Some(result) = self.host.request(&id, &method, params) {
						self.conn.respond(id, result);
					}
				},
				HostTools::Refused => {
					tracing::debug!(%method, "refused a host request this agent wasn't offered");
					let message = stencil_i18n::tr!("error.unsupported_agent", method = method.as_str());
					self
						.conn
						.respond(id, Err(RpcError::new(RpcError::METHOD_NOT_FOUND, message)));
				},
			},
			Route::App => {
				tracing::debug!(%method, "passed an agent request on to the app");
				return Some(Event::Request { id, method, params });
			},
		}
		None
	}
}

/// Who answers an agent request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
	/// The app, through [`Event::Permission`].
	Permission,
	/// The app, through [`Event::Elicitation`].
	Elicitation,
	/// The [`Host`] (`fs/*`, `terminal/*`).
	Host,
	/// The app, through [`Event::Request`].
	App,
}

/// Who answers the agent's request `method`.
fn route(method: &str) -> Route {
	match method {
		PERMISSION => Route::Permission,
		ELICITATION => Route::Elicitation,
		_ if Host::serves(method) => Route::Host,
		_ => Route::App,
	}
}

/// The event for notification `method`; `None` for malformed typed
/// notifications and updates that do not parse.
fn notification(method: String, params: Value) -> Option<Event> {
	match method.as_str() {
		UPDATE => update(&params),
		ELICITATION_COMPLETE => {
			let id = params.get("elicitationId").and_then(Value::as_str);
			if id.is_none() {
				tracing::debug!(%params, "dropped an elicitation/complete without an id");
			}
			Some(Event::ElicitationComplete { elicitation_id: id?.to_owned() })
		},
		CANCEL_REQUEST => match params.get("requestId") {
			Some(id) if !id.is_null() => Some(Event::CancelRequest { id: id.clone() }),
			_ => {
				tracing::debug!(%params, "dropped a $/cancel_request without a request id");
				None
			},
		},
		AUTH_STATUS => match params.get("authStatus").map(ext::AuthStatus::deserialize) {
			Some(Ok(status)) => Some(Event::AuthStatus(status)),
			Some(Err(error)) => {
				tracing::debug!(%error, "dropped an auth status that doesn't parse");
				None
			},
			None => {
				tracing::debug!("dropped an auth status update without authStatus");
				None
			},
		},
		ext::QUOTA_STATUS_UPDATE => {
			let status = ext::QuotaStatus::parse(&params);
			if status.is_none() {
				tracing::debug!(%params, "dropped a quota/status_update without pools");
			}
			Some(Event::QuotaStatus(status?))
		},
		_ => Some(Event::Notification { method, params }),
	}
}

/// The event for a `session/update`: adapter-private subagent updates (the
/// schema's own `subagent_update` has another tag) and session cursors first,
/// then the schema's; `None` for updates that do not parse.
fn update(params: &Value) -> Option<Event> {
	if let Some(update) = params.get("update")
		&& let Some(tag @ (ext::SUBAGENT_SPAWNED | ext::SUBAGENT_STATE | ext::CURSOR_UPDATE)) =
			update.get("sessionUpdate").and_then(Value::as_str)
	{
		let event = params
			.get("sessionId")
			.and_then(Value::as_str)
			.and_then(|session| {
				let session_id = acp::SessionId::new(session);
				if tag == ext::CURSOR_UPDATE {
					ext::Cursor::parse(update).map(|cursor| Event::Cursor { session_id, cursor })
				} else {
					ext::Subagent::parse(update).map(|update| Event::Subagent { session_id, update })
				}
			});
		if event.is_none() {
			tracing::debug!(tag, "dropped a session update Tern can't use");
		}
		return event;
	}
	match acp::SessionNotification::deserialize(params) {
		Ok(update) => Some(Event::Update(update)),
		Err(error) => {
			// Agents send updates newer than this schema: those are dropped
			// quietly.
			match params
				.pointer("/update/sessionUpdate")
				.and_then(Value::as_str)
			{
				Some(tag) if !known_update(tag) => {
					tracing::debug!(tag, "dropped a session update this client doesn't know");
				},
				tag => tracing::warn!(%error, ?tag, "dropped a session update that doesn't parse"),
			}
			None
		},
	}
}

/// Whether `tag` names an [`acp::SessionUpdate`] variant: deserializes just
/// the tag and sees whether serde reports it as an unknown variant.
fn known_update(tag: &str) -> bool {
	let fields = MapDeserializer::<_, Probe>::new(std::iter::once(("sessionUpdate", tag)));
	!matches!(acp::SessionUpdate::deserialize(fields), Err(Probe::UnknownVariant))
}

/// How a [`known_update`] probe fails.
#[derive(Debug)]
enum Probe {
	/// The tag names no variant.
	UnknownVariant,
	/// Anything else: the tag is known, its fields are missing.
	Other,
}

impl de::Error for Probe {
	fn custom<T: fmt::Display>(_: T) -> Self {
		Self::Other
	}

	fn unknown_variant(_: &str, _: &'static [&'static str]) -> Self {
		Self::UnknownVariant
	}
}

impl fmt::Display for Probe {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(match self {
			Self::UnknownVariant => "unknown variant",
			Self::Other => "invalid",
		})
	}
}

impl std::error::Error for Probe {}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn tells_new_update_kinds_from_known_ones() {
		assert!(known_update("agent_message_chunk"));
		assert!(known_update("tool_call_update"));
		assert!(known_update("plan_update"));
		assert!(known_update("subagent_update"));
		assert!(!known_update("no_such_update"));
		// The adapters' private subagent tags stay outside the schema.
		assert!(!known_update(ext::SUBAGENT_SPAWNED));
		assert!(!known_update(ext::SUBAGENT_STATE));
	}

	fn event(method: &str, params: Value) -> Option<Event> {
		notification(method.to_owned(), params)
	}

	#[test]
	fn routes_requests_the_host_does_not_serve_to_the_app() {
		assert_eq!(route("session/request_permission"), Route::Permission);
		assert_eq!(route("elicitation/create"), Route::Elicitation);
		assert_eq!(route("fs/read_text_file"), Route::Host);
		assert_eq!(route("terminal/create"), Route::Host);
		assert_eq!(route("cursor/ask_question"), Route::App);
		assert_eq!(route("cursor/create_plan"), Route::App);
		assert_eq!(route("_qwencode/start_turn"), Route::App);
		assert_eq!(route("no/such_method"), Route::App);
	}

	#[test]
	fn passes_untyped_notifications_to_the_app() {
		let todos = json!({ "toolCallId": "call_125", "merge": true,
			"todos": [{ "id": "1", "content": "Set up project structure", "status": "completed" }] });
		let passed = event("cursor/update_todos", todos.clone());
		assert!(matches!(passed, Some(Event::Notification { ref method, ref params })
			if method == "cursor/update_todos" && *params == todos));

		let turn = event(
			"_qwencode/end_turn",
			json!({ "sessionId": "s1", "reason": "end_turn", "source": "goal" }),
		);
		assert!(
			matches!(turn, Some(Event::Notification { ref method, .. }) if method == "_qwencode/end_turn")
		);

		let bare = event("_cognition.ai/mcp/serversChanged", Value::Null);
		assert!(matches!(bare, Some(Event::Notification { params: Value::Null, .. })));

		// The typed ones never fall through, even malformed.
		assert!(event("elicitation/complete", json!({})).is_none());
		assert!(event("$/cancel_request", json!({})).is_none());
		assert!(event("_auth/status_update", json!({})).is_none());
	}

	/// Polls `client` until `done` holds for what it said, for up to ten
	/// seconds.
	#[cfg(unix)]
	fn poll_until(client: &mut Client, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		let mut events = Vec::new();
		while !done(&events) {
			assert!(std::time::Instant::now() < deadline, "the agent never said it: {events:?}");
			events.extend(client.poll());
			std::thread::sleep(std::time::Duration::from_millis(10));
		}
		events
	}

	#[cfg(unix)]
	#[test]
	fn hands_vendor_requests_to_the_app_and_withdraws_ours() {
		// Asks a Cursor question and sends a todo update, then echoes the first
		// line it reads to stderr: an automatic METHOD_NOT_FOUND answer would
		// come before our `$/cancel_request`.
		let ask = r#"{"jsonrpc":"2.0","id":7,"method":"cursor/ask_question","params":{"toolCallId":"call_123","questions":[]}}"#;
		let todos = r#"{"jsonrpc":"2.0","method":"cursor/update_todos","params":{"toolCallId":"call_125","todos":[],"merge":false}}"#;
		let script = format!(
			"printf '%s\\n' '{ask}' '{todos}'; read line; echo \"$line\" >&2; exec cat >/dev/null"
		);
		let mut command = Command::new("sh");
		command.args(["-c", script.as_str()]);
		let mut client = Client::spawn(command, std::env::temp_dir(), Wake::Noop).unwrap();

		let events = poll_until(&mut client, |events| events.len() >= 2);
		assert!(matches!(&events[0], Event::Request { id, method, params }
			if *id == json!(7) && method == "cursor/ask_question"
				&& params["toolCallId"] == "call_123"));
		assert!(matches!(&events[1], Event::Notification { method, .. }
			if method == "cursor/update_todos"));

		client.cancel_request(3);
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		let said = loop {
			if let Some(line) = client.stderr_tail().into_iter().next() {
				break line;
			}
			assert!(std::time::Instant::now() < deadline, "the agent never echoed our line");
			std::thread::sleep(std::time::Duration::from_millis(10));
		};
		let (traffic, _) = client.traffic_since(0);
		client.shutdown();
		assert_eq!(
			serde_json::from_str::<Value>(&said).unwrap(),
			json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": 3 } })
		);
		let seen: Vec<_> = traffic
			.iter()
			.map(|message| (message.direction, message.method.as_deref(), message.id.clone()))
			.collect();
		assert_eq!(seen, [
			(traffic::Direction::In, Some("cursor/ask_question"), Some(json!(7))),
			(traffic::Direction::In, Some("cursor/update_todos"), None),
			(traffic::Direction::Out, Some("$/cancel_request"), None),
		]);
	}

	#[cfg(unix)]
	#[test]
	fn refused_host_tools_answer_method_not_found() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("notes.txt");
		std::fs::write(&file, "kept private").unwrap();
		let read = json!({ "jsonrpc": "2.0", "id": 5, "method": "fs/read_text_file",
			"params": { "sessionId": "s1", "path": file } });
		let script = format!("printf '%s\\n' '{read}'; exec cat >/dev/null");
		let mut command = Command::new("sh");
		command.args(["-c", script.as_str()]);
		let mut client = Client::spawn(command, dir.path().to_owned(), Wake::Noop).unwrap();
		client.set_host_tools(HostTools::Refused);

		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		let answer = loop {
			assert!(client.poll().is_empty(), "a refused host request reaches no event");
			let (traffic, _) = client.traffic_since(0);
			if let Some(answer) = traffic
				.into_iter()
				.find(|message| message.direction == traffic::Direction::Out)
			{
				break answer;
			}
			assert!(std::time::Instant::now() < deadline, "the request was never answered");
			std::thread::sleep(std::time::Duration::from_millis(10));
		};
		client.shutdown();
		assert_eq!((answer.id, answer.error), (Some(json!(5)), true));
		let answer: Value = serde_json::from_str(&answer.json).unwrap();
		assert_eq!(answer["error"]["code"], RpcError::METHOD_NOT_FOUND);
		assert_eq!(answer["error"]["message"], "Tern doesn't serve fs/read_text_file for this agent");
	}

	#[test]
	fn parses_elicitation_complete_and_cancel_request() {
		let done = event("elicitation/complete", json!({ "elicitationId": "mcp-oauth-6f0c" }));
		assert!(
			matches!(done, Some(Event::ElicitationComplete { elicitation_id }) if elicitation_id == "mcp-oauth-6f0c")
		);
		assert!(event("elicitation/complete", json!({})).is_none());

		let cancel = event("$/cancel_request", json!({ "requestId": 41 }));
		assert!(matches!(cancel, Some(Event::CancelRequest { id }) if id == json!(41)));
		assert!(event("$/cancel_request", json!({ "requestId": null })).is_none());
	}

	#[test]
	fn parses_auth_status_updates() {
		let status = event(
			"_auth/status_update",
			json!({ "authStatus": { "kind": "none", "label": "Not logged in" } }),
		);
		assert!(
			matches!(status, Some(Event::AuthStatus(status)) if status.kind == ext::AuthKind::None)
		);
		assert!(event("_auth/status_update", json!({ "authStatus": { "kind": "none" } })).is_none());
		assert!(event("_auth/status_update", json!({})).is_none());
	}

	#[test]
	fn parses_quota_status_updates() {
		let update = event(
			"quota/status_update",
			json!({ "pools": [{ "poolId": "plan", "meters": [{ "meterId": "five_hour", "usedPercent": 41 }] }] }),
		);
		assert!(
			matches!(update, Some(Event::QuotaStatus(status)) if status.pools[0].meters[0].used_percent == Some(41.0))
		);
		assert!(event("quota/status_update", json!({})).is_none());
	}

	#[test]
	fn routes_subagent_updates_to_their_owner() {
		let spawned = event(
			"session/update",
			json!({ "sessionId": "sess-P", "update": { "sessionUpdate": "subagent_spawned",
				"subagentSessionId": "a7f3c2", "name": "Find parser",
				"task": "Find the parser entry points", "prompt": "Find the parser entry points",
				"capabilities": {} } }),
		);
		let Some(Event::Subagent { session_id, update }) = spawned else {
			panic!("expected a subagent event");
		};
		assert_eq!(&*session_id.0, "sess-P");
		assert!(matches!(update, ext::Subagent::Spawned { ref id, ref prompt, .. }
			if id == "a7f3c2" && prompt.as_deref() == Some("Find the parser entry points")));

		let state = event(
			"session/update",
			json!({ "sessionId": "sess-P", "update": { "sessionUpdate": "subagent_state_update",
				"subagentSessionId": "a7f3c2", "state": "cancelled" } }),
		);
		assert!(matches!(
			state,
			Some(Event::Subagent {
				update: ext::Subagent::State { state: ext::SubagentState::Cancelled, .. },
				..
			})
		));

		let unknown = event(
			"session/update",
			json!({ "sessionId": "sess-P", "update": { "sessionUpdate": "subagent_state_update",
				"subagentSessionId": "a7f3c2", "state": "running" } }),
		);
		assert!(unknown.is_none());
	}

	#[test]
	fn cursors_arrive_only_where_a_fork_can_start() {
		let cursor = |capabilities: Value, anchor: Value| {
			let update = json!({ "sessionUpdate": "cursor_update", "cursorId": "before:7f",
				"capabilities": capabilities, "anchor": anchor });
			match event("session/update", json!({ "sessionId": "sess_01", "update": update })) {
				Some(Event::Cursor { session_id, cursor }) => {
					assert_eq!(&*session_id.0, "sess_01");
					Some(cursor)
				},
				None => None,
				_ => panic!("not a cursor"),
			}
		};
		let user = json!({ "type": "user_message", "messageId": "u2", "position": "before" });
		let call = json!({ "type": "tool_call", "toolCallId": "toolu_01", "position": "after" });
		for (anchor, at) in [
			(&user, ext::Anchor::BeforeUser("u2".to_owned())),
			(&call, ext::Anchor::AfterTool("toolu_01".to_owned())),
		] {
			let id = "before:7f".to_owned();
			let parsed = cursor(json!({ "fork": {}, "rewind": {} }), anchor.clone());
			assert_eq!(parsed, Some(ext::Cursor { id, at }));
		}
		// Withdrawn, no fork point, and a place that isn't known.
		assert_eq!(cursor(Value::Null, user.clone()), None);
		assert_eq!(cursor(json!({ "rewind": {} }), user), None);
		let plan = json!({ "type": "plan", "position": "after" });
		assert_eq!(cursor(json!({ "fork": {} }), plan), None);
	}

	#[test]
	fn notices_and_compaction_arrive_as_updates() {
		for update in [
			json!({ "sessionUpdate": "notice", "severity": "warning", "title": "Fast mode turned off",
				"description": "Fast mode is not available for this model." }),
			json!({ "sessionUpdate": "compaction_update", "compactionId": "cmp_01",
				"status": "in_progress" }),
			json!({ "sessionUpdate": "compaction_summary_chunk", "compactionId": "cmp_01",
				"content": { "type": "text", "text": "Goal: finish the parser." } }),
		] {
			let parsed = event("session/update", json!({ "sessionId": "sess_01", "update": update }));
			assert!(matches!(parsed, Some(Event::Update(_))), "{update}");
		}
	}

	#[test]
	fn plan_operations_arrive_as_updates() {
		let markdown = event(
			"session/update",
			json!({ "sessionId": "sess_01", "update": { "sessionUpdate": "plan_update",
				"plan": { "type": "markdown", "planId": "item_7", "content": "# Plan\n- step" } } }),
		);
		let Some(Event::Update(update)) = markdown else {
			panic!("expected an update");
		};
		let acp::SessionUpdate::PlanUpdate(plan) = update.update else {
			panic!("expected a plan_update");
		};
		assert!(matches!(&plan.plan, acp::PlanUpdateContent::Markdown(doc)
			if &*doc.plan_id.0 == "item_7" && doc.content == "# Plan\n- step"));

		for update in [
			json!({ "sessionUpdate": "plan_update", "plan": { "type": "items", "planId": "plan-1",
				"entries": [{ "content": "Write tests", "priority": "high", "status": "pending" }] } }),
			json!({ "sessionUpdate": "plan_update", "plan": { "type": "file", "planId": "plan-2",
				"uri": "file:///tmp/plan.md" } }),
			json!({ "sessionUpdate": "plan_removed", "planId": "plan-1" }),
		] {
			let parsed = event("session/update", json!({ "sessionId": "sess_01", "update": update }));
			assert!(matches!(parsed, Some(Event::Update(_))), "{update}");
		}
	}

	#[test]
	fn standard_subagent_updates_arrive_as_updates() {
		let spawned = event(
			"session/update",
			json!({ "sessionId": "P", "update": { "sessionUpdate": "subagent_update",
				"sessionId": "C1", "title": "Investigator", "capabilities": { "cancel": {} },
				"state": { "state": "running" } } }),
		);
		let Some(Event::Update(update)) = spawned else {
			panic!("expected an update");
		};
		assert_eq!(&*update.session_id.0, "P");
		let acp::SessionUpdate::SubagentUpdate(child) = update.update else {
			panic!("expected a subagent_update");
		};
		assert_eq!(&*child.session_id.0, "C1");

		for update in [
			json!({ "sessionUpdate": "subagent_update", "sessionId": "C1",
				"state": { "state": "idle", "stopReason": "end_turn" } }),
			json!({ "sessionUpdate": "session_message", "messageId": "m1", "senderSessionId": "P",
				"recipientSessionId": "C1", "content": [{ "type": "text", "text": "Look at rpc.rs" }] }),
			json!({ "sessionUpdate": "session_message_chunk", "messageId": "m2",
				"content": { "type": "text", "text": "Found it" } }),
		] {
			let parsed = event("session/update", json!({ "sessionId": "P", "update": update }));
			assert!(matches!(parsed, Some(Event::Update(_))), "{update}");
		}
	}
}

//! `tern.fetch(url, opts?, cb)`: one HTTP/1.1 request off the VM's thread
//! (on one of at most [`THREADS`] shared by every plugin, in turn when all
//! are busy), its whole response handed to `cb({status, headers, body,
//! error, timed_out})` through [`crate::vm::Vm::ready`] (after the VM's
//! wake).
//!
//! Every status is a response. A request that got no whole response (no
//! host, refused, TLS, the timeout, a body over 16 MiB) has `status` 0 and
//! `error` set; malformed URLs, methods and headers raise at the call. One
//! agent per VM keeps connections alive, checks certificates against the
//! platform's trust store and takes proxies from the environment.
//!
//! With `opts.stream` the thread hands the body over as it reads it
//! (`stream(chunk, head)` calls, the result's body empty and uncapped),
//! through a backlog ([`super::backlog`]) it stops reading at until the VM
//! catches up. A `stream` call returning `false`, or the VM's end, stops
//! the request.

use std::{
	cell::OnceCell,
	collections::VecDeque,
	io::{self, Read as _},
	rc::Rc,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use mlua::{Function, Lua, MultiValue, Table, Value};
use parking_lot::Mutex;
use stencil_thread::{Builder, Qos};
use ureq::{
	Agent, AsSendBody, Body,
	http::{HeaderMap, Request, Response, Uri},
};

use super::{
	Job, Outcome, Results,
	backlog::{Backlog, Held, PIECE},
};
use crate::vm::{Awaitable, Cap, Profile, Ready, State};

/// The hook every fetch callback runs as.
const HOOK: &str = "fetch";

/// Most response body bytes; a longer body fails the request.
const CAP: u64 = 16 << 20;

/// How long a whole request may take when `timeout_ms` doesn't say.
const TIMEOUT: Duration = Duration::from_secs(30);

/// `User-Agent` of requests whose `headers` don't set one.
const USER_AGENT: &str = "Tern";

/// Most bytes one read of a streamed body takes (a `stream` call's chunk).
const READ: usize = 64 << 10;

/// Most requests in flight at once, process-wide; later ones wait their
/// turn. Each holds a thread for up to its timeout (and the resolver starts
/// one more per lookup): a plugin firing requests without bound took every
/// thread the process may have, and each thread start after that failed.
const THREADS: usize = 16;

/// Requests waiting for a thread, and how many threads run requests.
static QUEUE: Mutex<(VecDeque<Job>, usize)> = Mutex::new((VecDeque::new(), 0));

/// A response that arrived whole (its body empty when streamed).
pub(super) struct Answer {
	/// Its status code.
	status:  u16,
	/// Its headers.
	headers: HeaderMap,
	/// Its body.
	body:    Vec<u8>,
}

/// Why a request got no whole response.
#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
	/// It failed: no host, refused, TLS, the timeout, a body over [`CAP`].
	#[error(transparent)]
	Http(#[from] ureq::Error),
	/// Its `stream` callback returned `false`, or its VM went.
	#[error("stopped")]
	Stopped,
}

/// What a streamed response said before its body.
pub(super) struct Head {
	/// Its status code.
	status:  u16,
	/// Its headers.
	headers: HeaderMap,
}

/// A piece of a streamed body on its way to the VM.
pub(super) struct Chunk {
	/// Its bytes.
	data:  Vec<u8>,
	/// Its share of the request's backlog, until it is dropped.
	_held: Held,
}

/// How a streamed request's thread and its VM steer each other.
#[derive(Default)]
struct Flow {
	/// The chunks waiting for the VM.
	backlog: Arc<Backlog>,
	/// Set when a `stream` call returned `false`, or the VM went.
	stopped: AtomicBool,
}

impl Flow {
	/// Whether the request was stopped.
	fn stopped(&self) -> bool {
		self.stopped.load(Ordering::Acquire)
	}

	/// Stops the request: its thread stops at its next read, or now when
	/// it waits for the VM.
	fn stop(&self) {
		self.stopped.store(true, Ordering::Release);
		self.backlog.wake();
	}
}

/// A streamed request as its VM keeps it until its result arrives.
pub struct Streaming {
	/// The `stream` callback, wrapped to see it return `false`
	/// ([`wrap`]).
	func:  Function,
	/// The owner's policy scope when it was registered.
	scope: u64,
	/// The `head` argument, once the status and headers arrived.
	head:  Option<Table>,
	/// Shared with the request's thread.
	flow:  Arc<Flow>,
}

impl Streaming {
	/// Stops the request: its VM is gone.
	pub(crate) fn stop(&self) {
		self.flow.stop();
	}
}

/// A request ready to send.
struct Outgoing {
	/// Method, URL and headers.
	head:    Request<()>,
	/// The body; `None` sends none at all.
	body:    Option<Vec<u8>>,
	/// `timeout_ms`; `None` keeps the agent's [`TIMEOUT`].
	timeout: Option<Duration>,
}

/// Installs `tern.fetch`.
pub(super) fn install(lua: &Lua, tern: &Table, state: &Rc<State>) -> mlua::Result<()> {
	let state = Rc::clone(state);
	let agent = OnceCell::new();
	tern.set(
		"fetch",
		lua.create_function(move |lua, (url, opts, cb): (String, Value, Option<Function>)| {
			let (opts, cb) = super::opts_and_callback(opts, cb)
				.ok_or_else(|| mlua::Error::runtime(stencil_i18n::tr!("fetch.arguments")))?;
			let stream = match &opts {
				Some(opts) => opts.get::<Option<Function>>("stream")?,
				None => None,
			};
			if stream.is_some() && state.profile == Profile::Carly {
				return Err(mlua::Error::runtime(stencil_i18n::tr!("fetch.carly_stream")));
			}
			state.check(Cap::Fetch)?;
			let out = outgoing(&url, opts.as_ref())?;
			let agent = agent.get_or_init(http_agent).clone();
			let value = if cb.is_none() {
				Some(super::awaitable::hold(lua, &state, HOOK)?)
			} else {
				None
			};
			let id = match &value {
				Some(value) => value.borrow::<Awaitable>()?.id,
				None => state.id(),
			};
			match stream {
				None => {
					super::off_thread(&state, start, id, cb, move |_| {
						Outcome::Fetch(send(&agent, out))
					})?;
				},
				Some(stream) => {
					let flow = Arc::new(Flow::default());
					let func = wrap(lua, stream, Arc::clone(&flow))?;
					let steer = Arc::clone(&flow);
					super::off_thread(&state, start, id, cb, move |results| {
						Outcome::Fetch(receive(&agent, out, results, &steer))
					})?;
					let scope = state.callback_scope.get();
					state
						.streams
						.borrow_mut()
						.insert(id, Streaming { func, scope, head: None, flow });
				},
			}
			Ok(value.map_or(Value::Nil, Value::UserData))
		})?,
	)
}

/// Runs `job` on a request thread: a new one while fewer than [`THREADS`]
/// run, else after the jobs queued before it, on the first thread free.
///
/// # Errors
/// When a new thread cannot be started.
fn start(job: Job) -> io::Result<()> {
	let mut queue = QUEUE.lock();
	if queue.1 == THREADS {
		queue.0.push_back(job);
		return Ok(());
	}
	queue.1 += 1;
	drop(queue);
	Builder::new("tern-plugin-fetch", Qos::User)
		.spawn(move || {
			let slot = Slot;
			let mut job = job;
			loop {
				job();
				let mut queue = QUEUE.lock();
				let Some(next) = queue.0.pop_front() else {
					// Under the lock that found the queue empty: a request queued
					// after it starts a thread of its own.
					queue.1 -= 1;
					std::mem::forget(slot);
					return;
				};
				drop(queue);
				job = next;
			}
		})
		.map(drop)
		.inspect_err(|_| QUEUE.lock().1 -= 1)
}

/// A request thread's place among the [`THREADS`]: given back when a request
/// panics and ends the thread.
struct Slot;

impl Drop for Slot {
	fn drop(&mut self) {
		QUEUE.lock().1 -= 1;
	}
}

/// The callback's argument for `response`.
pub(super) fn table(lua: &Lua, response: &Result<Answer, Error>) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	match response {
		Ok(answer) => {
			t.set("status", answer.status)?;
			t.set("headers", headers(lua, &answer.headers)?)?;
			t.set("body", lua.create_string(&answer.body)?)?;
			t.set("timed_out", false)?;
		},
		Err(error) => {
			t.set("status", 0)?;
			t.set("headers", lua.create_table()?)?;
			t.set("body", "")?;
			let message = match error {
				Error::Http(error) => error.to_string(),
				Error::Stopped => stencil_i18n::tr!("fetch.stopped").into_owned(),
			};
			t.set("error", message)?;
			t.set("timed_out", matches!(error, Error::Http(ureq::Error::Timeout(_))))?;
		},
	}
	Ok(t)
}

/// `headers` by lowercase name, a repeated header's values joined with
/// `", "`.
fn headers(lua: &Lua, headers: &HeaderMap) -> mlua::Result<Table> {
	let t = lua.create_table()?;
	let mut value = Vec::new();
	for name in headers.keys() {
		value.clear();
		for (i, v) in headers.get_all(name).iter().enumerate() {
			if i > 0 {
				value.extend_from_slice(b", ");
			}
			value.extend_from_slice(v.as_bytes());
		}
		t.set(name.as_str(), lua.create_string(&value)?)?;
	}
	Ok(t)
}

/// `stream` wrapped for the owner, which drops what a callback returns:
/// it stops the request when `stream` returns exactly `false`, and is not
/// called again after.
fn wrap(lua: &Lua, stream: Function, flow: Arc<Flow>) -> mlua::Result<Function> {
	lua.create_function(move |_, args: MultiValue| {
		if flow.stopped() {
			return Ok(());
		}
		if matches!(stream.call::<Value>(args)?, Value::Boolean(false)) {
			flow.stop();
		}
		Ok(())
	})
}

/// Keeps the `head` argument of streamed request `id`, its status and
/// headers.
pub(super) fn head(lua: &Lua, state: &State, id: u64, head: &Head) {
	let made = lua.create_table().and_then(|t| {
		t.set("status", head.status)?;
		t.set("headers", headers(lua, &head.headers)?)?;
		Ok(t)
	});
	match made {
		Ok(t) => {
			state
				.streams
				.borrow_mut()
				.entry(id)
				.and_modify(|stream| stream.head = Some(t));
		},
		Err(error) => {
			tracing::warn!(plugin = state.id, %error, "cannot hand a response's head to Lua");
		},
	}
}

/// The `stream` call for `chunk` of request `id`; none once the request
/// stopped.
pub(super) fn chunk(lua: &Lua, state: &State, id: u64, chunk: &Chunk) -> Option<Ready> {
	let streams = state.streams.borrow();
	let stream = streams.get(&id)?;
	if stream.flow.stopped() {
		return None;
	}
	let head = stream.head.clone()?;
	match lua.create_string(&chunk.data) {
		Ok(data) => Some(Ready {
			hook:  HOOK,
			scope: stream.scope,
			func:  stream.func.clone(),
			args:  vec![Value::String(data), Value::Table(head)],
		}),
		Err(error) => {
			tracing::warn!(plugin = state.id, %error, "cannot hand a response's body to Lua");
			None
		},
	}
}

/// Request `id`'s result, `response` unless its `stream` callback stopped
/// it; its stream, if any, is forgotten.
pub(super) fn end(
	state: &State,
	id: u64,
	response: Result<Answer, Error>,
) -> Result<Answer, Error> {
	let stream = state.streams.borrow_mut().remove(&id);
	match stream {
		Some(stream) if stream.flow.stopped() => Err(Error::Stopped),
		_ => response,
	}
}

/// The request `url` and `opts` describe.
///
/// # Errors
/// When `url` is not an absolute http(s) URL, the method, a header name or
/// value doesn't parse, or an option has the wrong type.
fn outgoing(url: &str, opts: Option<&Table>) -> mlua::Result<Outgoing> {
	let bad = |reason: &dyn std::fmt::Display| {
		mlua::Error::runtime(stencil_i18n::tr!("fetch.io", url = url, reason = reason.to_string()))
	};
	let uri: Uri = url.parse().map_err(|e| bad(&e))?;
	if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
		return Err(bad(&stencil_i18n::tr!("fetch.invalid_url")));
	}
	let mut head = Request::builder().uri(uri);
	let (mut body, mut timeout) = (None, None);
	if let Some(opts) = opts {
		if let Some(method) = opts.get::<Option<String>>("method")? {
			head = head.method(method.to_ascii_uppercase().as_str());
		}
		if let Some(headers) = opts.get::<Option<Table>>("headers")? {
			for pair in headers.pairs::<String, mlua::LuaString>() {
				let (name, value) = pair?;
				head = head.header(name, &*value.as_bytes());
			}
		}
		body = opts
			.get::<Option<mlua::LuaString>>("body")?
			.map(|b| b.as_bytes().to_vec());
		timeout = super::timeout(opts)?;
	}
	let head = head.body(()).map_err(|e| bad(&e))?;
	Ok(Outgoing { head, body, timeout })
}

/// Sends `out` and reads its whole response (at most [`CAP`] body bytes).
fn send(agent: &Agent, out: Outgoing) -> Result<Answer, Error> {
	let mut response = request(agent, out)?;
	let body = response.body_mut().with_config().limit(CAP).read_to_vec()?;
	let (parts, _) = response.into_parts();
	Ok(Answer { status: parts.status.as_u16(), headers: parts.headers, body })
}

/// Sends `out` and hands its status and headers, then its body as it reads
/// it, to the VM through `results`, waiting whenever the backlog is full;
/// the answer's body is empty. Stops when `flow` says so.
fn receive(agent: &Agent, out: Outgoing, results: &Results, flow: &Flow) -> Result<Answer, Error> {
	let mut response = request(agent, out)?;
	let status = response.status().as_u16();
	let headers = response.headers().clone();
	results.push(Outcome::Head(Head { status, headers: headers.clone() }));
	let mut reader = response.body_mut().as_reader();
	let mut buf = vec![0; READ];
	loop {
		if flow.stopped() {
			return Err(Error::Stopped);
		}
		let n = match reader.read(&mut buf) {
			Ok(0) => break,
			Ok(n) => n,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
			Err(error) => return Err(Error::Http(error.into())),
		};
		let held = flow
			.backlog
			.reserve_blocking(n + PIECE, || flow.stopped())
			.ok_or(Error::Stopped)?;
		results.push(Outcome::Chunk(Chunk { data: buf[..n].to_vec(), _held: held }));
	}
	Ok(Answer { status, headers, body: Vec::new() })
}

/// Sends `out`: the response, its body unread.
fn request(agent: &Agent, out: Outgoing) -> Result<Response<Body>, ureq::Error> {
	let Outgoing { head, body, timeout } = out;
	match body {
		Some(body) => run(agent, head.map(|()| body), timeout),
		None => run(agent, head, timeout),
	}
}

/// Runs `request` on `agent`, within `timeout` instead of the agent's when
/// given.
fn run<B: AsSendBody>(
	agent: &Agent,
	request: Request<B>,
	timeout: Option<Duration>,
) -> Result<Response<Body>, ureq::Error> {
	match timeout {
		Some(t) => agent.run(
			agent
				.configure_request(request)
				.timeout_global(Some(t))
				.build(),
		),
		None => agent.run(request),
	}
}

/// The agent of one VM's requests: rustls with the platform's trust store,
/// proxies from the environment, every status a response, any method,
/// [`TIMEOUT`] for each whole request and [`USER_AGENT`].
fn http_agent() -> Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(TIMEOUT))
		.http_status_as_error(false)
		.allow_non_standard_methods(true)
		.user_agent(USER_AGENT)
		.build();
	stencil_thread::ureq::agent(config)
}

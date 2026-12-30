//! `/api`: what `tern ls`, `tern split`, `tern wait` … do
//! ([`super::super::cli`]), as JSON requests over a WebSocket, on a [`Script`]
//! of the connection's own that reloads what runs before each request.
//!
//! A request is a text message `{"id":…,"method":…,"params":{…}}`; its
//! answer repeats the id: `{"id":…,"result":…}`, or
//! `{"id":…,"error":{"message":…,"kind":…}}` (`kind`: `invalid_request`,
//! `unknown_method`, `invalid_params`, `not_found`, `invalid_input`,
//! `timed_out` or `failed`). Blocks are named as on the command line — an
//! id (a number or a string), `@focused`, a title or a program name, as
//! `session/block` to look in one session — and sessions by id or name.
//!
//! | method | params | result |
//! |---|---|---|
//! | `ls` | | the sessions, tabs and blocks |
//! | `inspect` | | that, every pane and every client |
//! | `new_session` | `name`, launch | `{session, tab, block}` |
//! | `new_tab` | `session`?, launch | `{session, tab, block}` |
//! | `split` | `block`, `dir` (`right`/`down`), launch | `{session, tab, block}` |
//! | `run` | `block`, `command` | `{block}` |
//! | `move` | `block`, `to` (`below`/`above`/`left-of`/`right-of` with `target`, `tab` with `tab`, `new-tab`, `window` with `window` and optional `whole_tab`) | `{block}` |
//! | `rename` | `session` or `block` (its tab), `name` (a tab: `null` for its block's label) | `{session}` or `{block}` |
//! | `pip` | `block`, `over`? (its owner), `corner`? (`tl`/`tr`/`bl`/`br`) | `{block}` |
//! | `dock` | `block`, `side`? (`left`/`right`/`up`/`down`) | `{block}` |
//! | `focus`, `close` | `block` | `{block}` |
//! | `kill_session` | `session` | `{session}` |
//! | `wait` | `block`, `until`? (`exit`, `prompt`, `idle=MS`), `timeout`? (seconds) | `{block, status}` |
//! | `keep_open` | `block`, `on` | `{block}` |
//! | `send_keys` | `block`, `keys` (`["Ctrl+c", "Up"]`) | `{block}` |
//! | `send_text`, `paste` | `block`, `text` | `{block}` |
//! | `mouse` | `block`, `action` (`press`/`release`/`move`), `col`, `row`, `button`?, `mods`? | `{block}` |
//! | `capture` | `block`, `format`? (`text`/`html`/`ansi`), `scrollback`?, `surfaces`? | `{block, text}` |
//! | `process` | `block` | the program and the job in front |
//! | `events` | `filter`? (event names) | `null`, then `{"event":…}` messages |
//!
//! A launch is `command`? (a shell command line), `cwd`?, `keep_open`? and
//! `end_on_success`? (its program exiting with status 0 ends its session).
//! `wait` answers on a connection of its own, so requests after it are not
//! held up; `events` replaces the connection's earlier subscription. Socket
//! reads, writes and event delivery share the user I/O runtime; synchronous
//! script calls run on its blocking pool. Waiters own asynchronous daemon
//! connections, cancelled when their browser leaves or their timeout expires.

use std::{io, path::Path, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use stencil_term::{CaptureFormat, MouseAction, MouseButton};
use tokio::io::AsyncRead;

use super::ws::{self, Message, Reader, Writer};
use crate::{
	daemon::{
		script::{Launch, Move, Script},
		transport,
		wire::{self, ClientKind, Events, Reply, Request, Until},
	},
	layout::{Axis, Dir},
};

/// The daemon handshake budget, as for a native script connection.
const DAEMON_HANDSHAKE: Duration = Duration::from_secs(2);

/// Answers the requests `reader` brings on `writer` with `script` (its
/// daemon on `socket`) until the peer leaves.
///
/// # Errors
/// When the connection fails or the peer breaks the protocol.
pub(super) async fn serve(
	mut reader: Reader<impl AsyncRead + Unpin + Send>,
	writer: &Arc<Writer>,
	mut script: Script,
	socket: &Path,
) -> io::Result<()> {
	while let Some(message) = reader.receive().await? {
		let Message::Text(text) = message else {
			writer
				.close(ws::UNSUPPORTED, "requests are JSON text")
				.await;
			return Ok(());
		};
		let parsed = super::compute(move || serde_json::from_str::<Call>(&text)).await?;
		let call = match parsed {
			Ok(call) => call,
			Err(error) => {
				let fail = Fail::Request(format!("not a request: {error}"));
				writer.text(answer(&Value::Null, Err(fail))).await?;
				continue;
			},
		};
		if call.method == "wait" {
			wait(call, writer, socket).await;
			continue;
		}
		let output = Arc::clone(writer);
		let (next, response) = stencil_os::unblock(stencil_thread::Qos::User, move || {
			let result = script
				.reload()
				.map_err(Fail::Io)
				.and_then(|()| run(&mut script, &call.method, call.params, &output));
			(script, answer(&call.id, result))
		})
		.await?;
		script = next;
		writer.text(response).await?;
	}
	Ok(())
}

/// A request.
#[derive(Deserialize)]
struct Call {
	/// What the answer repeats.
	#[serde(default)]
	id:     Value,
	/// What to do.
	method: String,
	/// With what.
	#[serde(default)]
	params: Value,
}

/// Why a request failed.
#[derive(Debug)]
enum Fail {
	/// It is not a request.
	Request(String),
	/// No method has its name.
	Method(String),
	/// Its params do not fit its method.
	Params(String),
	/// It could not be done.
	Io(io::Error),
}

impl From<io::Error> for Fail {
	fn from(error: io::Error) -> Self {
		Self::Io(error)
	}
}

impl Fail {
	/// As the answer's `error`.
	fn to_json(&self) -> Value {
		let (kind, message) = match self {
			Self::Request(why) => ("invalid_request", why.clone()),
			Self::Method(name) => ("unknown_method", format!("no method is called `{name}`")),
			Self::Params(why) => ("invalid_params", why.clone()),
			Self::Io(error) => {
				let kind = match error.kind() {
					io::ErrorKind::NotFound => "not_found",
					io::ErrorKind::InvalidInput => "invalid_input",
					io::ErrorKind::TimedOut => "timed_out",
					_ => "failed",
				};
				(kind, error.to_string())
			},
		};
		json!({ "message": message, "kind": kind })
	}
}

/// The answer to request `id`.
fn answer(id: &Value, result: Result<Value, Fail>) -> String {
	match result {
		Ok(result) => json!({ "id": id, "result": result }),
		Err(fail) => json!({ "id": id, "error": fail.to_json() }),
	}
	.to_string()
}

/// A block or session: an id, or a name.
#[derive(Deserialize)]
#[serde(untagged)]
enum Name {
	/// By id.
	Id(u64),
	/// By name (or an id as text).
	Text(String),
}

impl Name {
	/// As the command line spells it.
	fn spec(&self) -> String {
		match self {
			Self::Id(id) => id.to_string(),
			Self::Text(text) => text.clone(),
		}
	}
}

/// `ls` and `inspect` take no params: `raw` must be null or an empty object.
fn no_params(raw: Value) -> Result<(), Fail> {
	let fields = params::<serde_json::Map<String, Value>>(raw)?;
	match fields.keys().next() {
		Some(key) => Err(Fail::Params(format!("unknown field `{key}`, there are no fields"))),
		None => Ok(()),
	}
}

/// A block alone.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlockParams {
	/// The block.
	block: Name,
}

/// `new_session`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewSessionParams {
	/// Its name.
	name:           String,
	/// What its block runs.
	command:        Option<String>,
	/// Where.
	cwd:            Option<String>,
	/// The block stays after its program exits.
	#[serde(default)]
	keep_open:      bool,
	/// Its program exiting with status 0 ends its session.
	#[serde(default)]
	end_on_success: bool,
}

/// `new_tab`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTabParams {
	/// Its session (default: the one shown).
	session:        Option<Name>,
	/// What its block runs.
	command:        Option<String>,
	/// Where.
	cwd:            Option<String>,
	/// The block stays after its program exits.
	#[serde(default)]
	keep_open:      bool,
	/// Its program exiting with status 0 ends its session.
	#[serde(default)]
	end_on_success: bool,
}

/// `split`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SplitParams {
	/// The block split.
	block:          Name,
	/// `right` or `down`.
	dir:            String,
	/// What the new block runs.
	command:        Option<String>,
	/// Where.
	cwd:            Option<String>,
	/// The block stays after its program exits.
	#[serde(default)]
	keep_open:      bool,
	/// Its program exiting with status 0 ends its session.
	#[serde(default)]
	end_on_success: bool,
}

/// `run`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunParams {
	/// The block.
	block:   Name,
	/// What it types, before Enter.
	command: String,
}

/// `move`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveParams {
	/// The block moved.
	block:     Name,
	/// `below`, `above`, `left-of`, `right-of`, `tab`, `new-tab` or
	/// `window`.
	to:        String,
	/// The block it goes beside.
	target:    Option<Name>,
	/// The tab it goes into (from 1).
	tab:       Option<usize>,
	/// The key of the window it goes to (`""`: the first).
	window:    Option<String>,
	/// Its whole tab goes to `window`.
	#[serde(default)]
	whole_tab: bool,
}

/// `pip`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PipParams {
	/// The block floated (or re-placed, when it floats already).
	block:  Name,
	/// The block it floats over (default: the one taking its place).
	over:   Option<Name>,
	/// `tl`, `tr`, `bl` or `br` (default: the corner nearest where it was).
	corner: Option<String>,
}

/// `dock`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DockParams {
	/// The picture in picture docked.
	block: Name,
	/// `left`, `right`, `up` or `down` beside its owner (default: back
	/// where it floated from).
	side:  Option<String>,
}

/// `rename`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameParams {
	/// The session renamed.
	session: Option<Name>,
	/// The block whose tab is renamed.
	block:   Option<Name>,
	/// The new name.
	name:    Option<String>,
}

/// `kill_session`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionParams {
	/// The session.
	session: Name,
}

/// `wait`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitParams {
	/// The block.
	block:   Name,
	/// `exit` (the default), `prompt` or `idle=MS`.
	until:   Option<String>,
	/// Seconds at most.
	timeout: Option<f64>,
}

/// `keep_open`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeepOpenParams {
	/// The block.
	block: Name,
	/// Keep it.
	on:    bool,
}

/// `send_keys`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeysParams {
	/// The block.
	block: Name,
	/// Combos pressed in order.
	keys:  Vec<String>,
}

/// `send_text` and `paste`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextParams {
	/// The block.
	block: Name,
	/// The text.
	text:  String,
}

/// `mouse`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseParams {
	/// The block.
	block:  Name,
	/// `press`, `release` or `move`.
	action: String,
	/// The cell's column.
	col:    u16,
	/// The cell's row.
	row:    u16,
	/// The button (default: left for a press or release, none for a move).
	button: Option<String>,
	/// Modifiers (`Ctrl+Shift`).
	mods:   Option<String>,
}

/// `capture`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureParams {
	/// The block.
	block:      Name,
	/// `text` (the default), `html` or `ansi`.
	format:     Option<String>,
	/// Under its scrollback.
	#[serde(default)]
	scrollback: bool,
	/// Include surface main-region text for text and HTML.
	#[serde(default)]
	surfaces:   bool,
}

/// `events`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsParams {
	/// The kinds heard (default: all).
	filter: Option<Vec<String>>,
}

/// Request params `value` as `T` (absent: none).
fn params<T: DeserializeOwned>(value: Value) -> Result<T, Fail> {
	let value = if value.is_null() {
		Value::Object(serde_json::Map::new())
	} else {
		value
	};
	serde_json::from_value(value).map_err(|e| Fail::Params(e.to_string()))
}

/// `value` as JSON.
fn to_json(value: &impl Serialize) -> Result<Value, Fail> {
	serde_json::to_value(value).map_err(|e| Fail::Io(io::Error::other(e)))
}

/// A block a request changed.
fn block_done(block: u64) -> Value {
	json!({ "block": block })
}

/// Runs request `method` with params `raw` on `script`; `events` feeds
/// `writer`.
fn run(script: &mut Script, method: &str, raw: Value, writer: &Arc<Writer>) -> Result<Value, Fail> {
	let _span = tracing::trace_span!("web_api_request").entered();
	match method {
		"ls" => {
			no_params(raw)?;
			to_json(&script.tree())
		},
		"inspect" => {
			no_params(raw)?;
			to_json(&script.inspect())
		},
		"new_session" => {
			let p: NewSessionParams = params(raw)?;
			let launch = Launch {
				command:        p.command,
				no_agent:       false,
				cwd:            p.cwd,
				keep_open:      p.keep_open,
				end_on_success: p.end_on_success,
			};
			to_json(&script.new_session(&p.name, &launch)?)
		},
		"new_tab" => {
			let p: NewTabParams = params(raw)?;
			let session = match p.session {
				Some(session) => script.session(&session.spec())?,
				None => script.shown_session()?,
			};
			let launch = Launch {
				command:        p.command,
				no_agent:       false,
				cwd:            p.cwd,
				keep_open:      p.keep_open,
				end_on_success: p.end_on_success,
			};
			to_json(&script.new_tab(session, &launch)?)
		},
		"split" => {
			let p: SplitParams = params(raw)?;
			let axis = match p.dir.as_str() {
				"right" => Axis::Row,
				"down" => Axis::Column,
				dir => return Err(Fail::Params(format!("a split goes right or down, not {dir}"))),
			};
			let block = script.resolve(&p.block.spec())?;
			let launch = Launch {
				command:        p.command,
				no_agent:       false,
				cwd:            p.cwd,
				keep_open:      p.keep_open,
				end_on_success: p.end_on_success,
			};
			to_json(&script.split(block, axis, &launch)?)
		},
		"run" => {
			let p: RunParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			script.run(block, &p.command)?;
			Ok(block_done(block))
		},
		"move" => {
			let p: MoveParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			let to = match (p.to.as_str(), p.target, p.tab, p.window) {
				("tab", None, Some(tab), None) if !p.whole_tab => Move::Tab(tab),
				("new-tab", None, None, None) if !p.whole_tab => Move::NewTab,
				("window", None, None, Some(key)) => Move::Window { key, tab: p.whole_tab },
				(side, Some(target), None, None) if !p.whole_tab => {
					let dir = match side {
						"below" => Dir::Down,
						"above" => Dir::Up,
						"left-of" => Dir::Left,
						"right-of" => Dir::Right,
						_ => {
							return Err(Fail::Params(format!(
								"a block goes below, above, left-of or right-of another, not {side}"
							)));
						},
					};
					Move::Beside(dir, script.resolve_near(&target.spec(), Some(block))?)
				},
				_ => {
					return Err(Fail::Params(String::from(
						"move takes `to` beside a `target`, `tab` with a `tab` number, `new-tab`, or \
						 `window` with a `window` key",
					)));
				},
			};
			script.move_block(block, to)?;
			Ok(block_done(block))
		},
		"rename" => {
			let p: RenameParams = params(raw)?;
			match (p.session, p.block) {
				(Some(session), None) => {
					let name = p
						.name
						.ok_or_else(|| Fail::Params(String::from("a session needs a `name`")))?;
					let session = script.session(&session.spec())?;
					script.rename_session(session, &name)?;
					Ok(json!({ "session": session }))
				},
				(None, Some(block)) => {
					let block = script.resolve(&block.spec())?;
					script.rename_tab(block, p.name.as_deref())?;
					Ok(block_done(block))
				},
				_ => Err(Fail::Params(String::from("rename takes a `session` or a `block`"))),
			}
		},
		"pip" => {
			let p: PipParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			let over = p
				.over
				.map(|o| script.resolve_near(&o.spec(), Some(block)))
				.transpose()?;
			let corner = p
				.corner
				.map(|c| {
					crate::layout::Corner::parse(&c)
						.ok_or_else(|| Fail::Params(format!("a corner is tl, tr, bl or br, not {c}")))
				})
				.transpose()?;
			script.pip(block, over, corner)?;
			Ok(block_done(block))
		},
		"dock" => {
			let p: DockParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			let side = p
				.side
				.map(|s| match s.as_str() {
					"left" => Ok(Dir::Left),
					"right" => Ok(Dir::Right),
					"up" => Ok(Dir::Up),
					"down" => Ok(Dir::Down),
					_ => Err(Fail::Params(format!("a side is left, right, up or down, not {s}"))),
				})
				.transpose()?;
			script.dock(block, side)?;
			Ok(block_done(block))
		},
		"focus" => {
			let p: BlockParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			script.focus(block)?;
			Ok(block_done(block))
		},
		"close" => {
			let p: BlockParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			script.close(block)?;
			Ok(block_done(block))
		},
		"kill_session" => {
			let p: SessionParams = params(raw)?;
			let session = script.session(&p.session.spec())?;
			script.kill_session(session)?;
			Ok(json!({ "session": session }))
		},
		"keep_open" => {
			let p: KeepOpenParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			script.keep_open(block, p.on)?;
			Ok(block_done(block))
		},
		"send_keys" => {
			let p: KeysParams = params(raw)?;
			if p.keys.is_empty() {
				return Err(Fail::Params(String::from("send_keys takes `keys`")));
			}
			let block = script.resolve(&p.block.spec())?;
			script.send_keys(block, &p.keys)?;
			Ok(block_done(block))
		},
		"send_text" | "paste" => {
			let p: TextParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			if method == "paste" {
				script.paste(block, &p.text)?;
			} else {
				script.type_text(block, &p.text)?;
			}
			Ok(block_done(block))
		},
		"mouse" => {
			let p: MouseParams = params(raw)?;
			let (action, button) = pointer(&p.action, p.button.as_deref())?;
			let mods = p.mods.unwrap_or_default();
			let mods =
				wire::parse_mods(&mods).ok_or_else(|| Fail::Params(format!("no modifiers {mods}")))?;
			let block = script.resolve(&p.block.spec())?;
			script.mouse(block, action, button, (p.col, p.row), mods)?;
			Ok(block_done(block))
		},
		"capture" => {
			let p: CaptureParams = params(raw)?;
			let format = match p.format.as_deref() {
				None | Some("text") => CaptureFormat::Text,
				Some("html") => CaptureFormat::Html,
				Some("ansi") => CaptureFormat::Ansi,
				Some(other) => {
					return Err(Fail::Params(format!("a capture is text, html or ansi, not {other}")));
				},
			};
			let block = script.resolve(&p.block.spec())?;
			let text = script.capture(block, format, stencil_term::Capture {
				scrollback: p.scrollback,
				surfaces:   p.surfaces,
			})?;
			Ok(json!({ "block": block, "text": text }))
		},
		"process" => {
			let p: BlockParams = params(raw)?;
			let block = script.resolve(&p.block.spec())?;
			to_json(&script.process(block)?)
		},
		"events" => {
			let p: EventsParams = params(raw)?;
			let events = match p.filter {
				None => Events::ALL,
				Some(names) => names.iter().try_fold(Events::NONE, |set, name| {
					Events::named(name)
						.map(|kind| set.with(kind))
						.ok_or_else(|| Fail::Params(format!("no event is called {name}")))
				})?,
			};
			let feed = script.events(events);
			// Subscribed once the daemon answers after it: nothing that
			// happens after this answer is missed.
			script.reload()?;
			let writer = Arc::clone(writer);
			stencil_os::io(stencil_thread::Qos::User).spawn(async move {
				loop {
					let event = tokio::select! {
						event = feed.recv_async() => match event {
							Some(event) => event,
							None => return,
						},
						() = writer.stopped() => return,
					};
					let Ok(Ok(text)) = super::compute(move || serde_json::to_string(&event)).await
					else {
						continue;
					};
					if writer.text(text).await.is_err() {
						return;
					}
				}
			});
			Ok(Value::Null)
		},
		other => Err(Fail::Method(other.to_owned())),
	}
}

/// The pointer event `action` with `button` names (the button defaults to
/// left for a press or release, none for a move).
fn pointer(action: &str, button: Option<&str>) -> Result<(MouseAction, Option<MouseButton>), Fail> {
	let action = wire::mouse_action_named(action)
		.ok_or_else(|| Fail::Params(format!("a mouse can press, release or move, not {action}")))?;
	let button = match button {
		None if action == MouseAction::Motion => None,
		None => Some(MouseButton::Left),
		Some(name) => Some(
			wire::mouse_button_named(name)
				.ok_or_else(|| Fail::Params(format!("no mouse button {name}")))?,
		),
	};
	Ok((action, button))
}

/// Answers `wait` request `call` on a connection of its own (so it holds
/// up no other request), once the block meets the condition.
async fn wait(call: Call, writer: &Arc<Writer>, socket: &Path) {
	let id = call.id;
	let parsed = params::<WaitParams>(call.params).and_then(|p| {
		let until = match p.until.as_deref() {
			None => Until::Exit,
			Some(word) => wire::until_named(word).ok_or_else(|| {
				Fail::Params(format!("`until` is exit, prompt or idle=MS, not {word}"))
			})?,
		};
		let timeout = p
			.timeout
			.map(|secs| {
				Duration::try_from_secs_f64(secs)
					.map_err(|_| Fail::Params(format!("`timeout` is seconds, not {secs}")))
			})
			.transpose()?;
		Ok((p.block.spec(), until, timeout))
	});
	let (block, until, timeout) = match parsed {
		Ok(parsed) => parsed,
		Err(fail) => {
			let _ = writer.text(answer(&id, Err(fail))).await;
			return;
		},
	};
	let socket = socket.to_owned();
	let reply_to = Arc::clone(writer);
	stencil_os::io(stencil_thread::Qos::User).spawn(async move {
		let preparing = stencil_os::unblock(stencil_thread::Qos::User, move || {
			let script = Script::connect_to(&socket)?;
			let block = script.resolve(&block)?;
			let stream = transport::connect(&socket)?;
			Ok::<_, io::Error>((block, stream))
		});
		let result = async {
			let (block, stream) = preparing.await??;
			wait_daemon(stream, block, until, timeout).await
		};
		let result = tokio::select! {
			result = result => result.map_err(Fail::Io),
			() = reply_to.stopped() => return,
		};
		let _ = reply_to.text(answer(&id, result)).await;
	});
}

/// Waits on an asynchronously owned daemon connection, dropped on cancellation.
async fn wait_daemon(
	stream: transport::Stream,
	block: u64,
	until: Until,
	timeout: Option<Duration>,
) -> io::Result<Value> {
	let mut stream = transport::into_async(stream)?;
	let hello = Request::Hello {
		version:  wire::VERSION,
		identity: None,
		kind:     ClientKind::Cli,
		window:   String::new(),
		fresh:    false,
		every:    false,
		native:   false,
	};
	let handshake = async {
		wire::write_frame_async(&mut stream, &hello.frame()?).await?;
		let first = wire::read_frame_async(&mut stream).await?;
		let reply = super::compute(move || Reply::decode(first.into()))
			.await?
			.map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
		let Reply::Welcome { panes, .. } = reply else {
			return Err(io::Error::new(
				io::ErrorKind::InvalidData,
				stencil_i18n::tr!("daemon.web_api.did_say_hello",).into_owned(),
			));
		};
		for _ in 0..panes {
			wire::read_frame_async(&mut stream).await?;
		}
		Ok::<_, io::Error>(())
	};
	tokio::time::timeout(DAEMON_HANDSHAKE, handshake)
		.await
		.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
	let waiting = async {
		wire::write_frame_async(&mut stream, &Request::Wait { id: 1, pane: block, until }.frame()?)
			.await?;
		loop {
			let payload = wire::read_frame_async(&mut stream).await.map_err(|_| {
				io::Error::new(
					io::ErrorKind::ConnectionAborted,
					stencil_i18n::tr!("daemon.web_api.session_went_away",).into_owned(),
				)
			})?;
			match super::compute(move || Reply::decode(payload.into())).await? {
				Ok(Reply::Waited { id: 1, status }) => {
					return Ok(json!({ "block": block, "status": status }));
				},
				Ok(Reply::Error { id: 1, error }) => return Err(io::Error::other(error)),
				_ => {},
			}
		}
	};
	match timeout {
		Some(timeout) => tokio::time::timeout(timeout, waiting)
			.await
			.map_err(|_| crate::daemon::client::wait_timed_out(block, until, timeout))?,
		None => waiting.await,
	}
}
